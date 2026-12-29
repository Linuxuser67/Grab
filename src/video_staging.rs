//! Video staging/parts/manifest/resume scratch dirs and templates.
//! Consumed by the runner/engine through the `video` facade.
//!
//! # Ownership invariant
//!
//! Destination-side yt-dlp files are deleted only when a state manifest records
//! their exact name or owned prefix. Native HLS/DASH resource directories live
//! under the XDG state root and carry a marker bound to the queue ID and
//! canonical destination. Filename patterns alone never authorize deletion.

use crate::video_prefs::subtitle_content_languages;
use crate::video_tools::VideoError;
use gettextrs::gettext;
use std::path::{Component, Path, PathBuf};

/// Shared root for tiny, single-use engine scratch.
///
/// Cookie dumps and probe output stay under the runtime directory. Ordinary
/// yt-dlp parts stage beside the destination; native HLS/DASH segments use the
/// persistent XDG state directory so large streams never depend on tmpfs.
pub fn staging_root() -> PathBuf {
    std::env::temp_dir().join("grab-video")
}

/// Root for persistent per-item bookkeeping (resume manifests). This is
/// application state, not user content: it survives restarts but is not a
/// download. Debug-only `GRAB_STATE_DIR` seam: tests can point it at a scratch
/// dir; release builds always use the real location.
fn state_root() -> PathBuf {
    if let Some(dir) = debug_dir_override("GRAB_STATE_DIR") {
        return dir;
    }
    #[cfg(test)]
    {
        test_root("state")
    }
    #[cfg(not(test))]
    {
        xdg_dir("XDG_STATE_HOME")
            .unwrap_or_else(|| glib::home_dir().join(".local/state"))
            .join("grab")
    }
}

/// Root for single-use private scratch (probe info JSON holding signed URLs).
/// Ephemeral under `$XDG_RUNTIME_DIR`; when the session provides none, the
/// state root keeps it private and the startup sweep reclaims it.
fn runtime_root() -> PathBuf {
    if let Some(dir) = debug_dir_override("GRAB_RUNTIME_DIR") {
        return dir;
    }
    #[cfg(test)]
    {
        test_root("runtime")
    }
    #[cfg(not(test))]
    {
        match xdg_dir("XDG_RUNTIME_DIR") {
            Some(dir) => dir.join("grab"),
            None => state_root().join("run"),
        }
    }
}

/// Single-use probe JSON paths in the private scratch root. Private because
/// they can carry signed media URLs and request headers; single-use because a
/// resumed attempt resolves fresh.
pub(crate) fn info_json_path(item_id: u64) -> PathBuf {
    runtime_root().join(format!("info-{item_id}.json"))
}

pub(crate) fn live_info_json_path(item_id: u64) -> PathBuf {
    runtime_root().join(format!("live-{item_id}.json"))
}

/// An absolute XDG base dir, or `None` when unset or relative (the spec says
/// relative paths must be ignored).
#[cfg(not(test))]
fn xdg_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

#[cfg(debug_assertions)]
fn debug_dir_override(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(not(debug_assertions))]
fn debug_dir_override(_var: &str) -> Option<PathBuf> {
    None
}

/// One scratch root per test process. Tests run serially but their temp dirs
/// differ; the shared root keeps them off the developer's real state dirs.
#[cfg(test)]
fn test_root(kind: &str) -> PathBuf {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let root = std::env::temp_dir().join(format!("grab-test-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    })
    .join(kind)
}

/// Destination-side staging used by the existing yt-dlp download path.
///
/// Native HLS/DASH resources use `manifest_staging_root` instead, because
/// they are large, resumable application state rather than user download files.
#[derive(Debug, Clone)]
pub struct StagingLocation {
    pub dir: PathBuf,
    pub root: PathBuf,
}

/// Resolve the existing yt-dlp staging location to the destination directory.
///
/// Native HLS/DASH staging is separate and lives under the XDG state directory.
pub fn staging_location(dest_dir: &Path, _item_id: u64) -> StagingLocation {
    StagingLocation {
        dir: dest_dir.to_path_buf(),
        root: dest_dir.to_path_buf(),
    }
}

/// Resolve the staging location from a full destination *file* path (its
/// parent anchors the staging dir).
pub fn staging_location_for_dest(dest: &Path, item_id: u64) -> StagingLocation {
    match dest.parent() {
        Some(dir) => staging_location(dir, item_id),
        None => StagingLocation {
            dir: PathBuf::new(),
            root: PathBuf::new(),
        },
    }
}

/// Media extensions Grab writes (shared by the id-in-name matcher and the
/// legacy staging-suffix allowlist).
const MEDIA_EXTS: &[&str] = &[
    "mp4", "webm", "mkv", "m4a", "mp3", "ogg", "wav", "flac", "opus",
];

/// Whether `file_name` is a Grab staging file for `item_id` under the
/// id-in-name scheme: `{stem}.{id}.{ext}[.part|.ytdl]` or the deduped
/// `{stem}.{id}-{n}.{ext}[.part|.ytdl]`.
///
/// The id must be followed by a known media extension (optionally plus a
/// yt-dlp sidecar suffix). Pattern-based deletion only ever touches
/// `.part`/`.ytdl` sidecars — never a bare media file — so a user file like
/// `my.backup.4.mp4` can never be deleted via this matcher.
pub(crate) fn staging_name_matches_id(file_name: &str, item_id: u64) -> bool {
    // Strip yt-dlp sidecar suffixes first.
    let mut base = file_name;
    if let Some(s) = base.strip_suffix(".part") {
        base = s;
    } else if let Some(s) = base.strip_suffix(".ytdl") {
        base = s;
    }
    // Must end with .{media-ext}.
    let Some(dot) = base.rfind('.') else {
        return false;
    };
    if !MEDIA_EXTS.iter().any(|e| *e == &base[dot + 1..]) {
        return false;
    }
    let stem_with_id = &base[..dot];
    // Exact: {stem}.{id}
    let id_str = item_id.to_string();
    if stem_with_id
        .rfind('.')
        .map(|p| &stem_with_id[p + 1..])
        .is_some_and(|tail| tail == id_str)
    {
        return true;
    }
    // Deduped: {stem}.{id}-{n}
    let prefix = format!(".{id_str}-");
    if let Some(pos) = stem_with_id.rfind(&prefix) {
        let after = &stem_with_id[pos + prefix.len()..];
        return !after.is_empty() && after.chars().all(|c| c.is_ascii_digit());
    }
    false
}

/// In-memory check for staging files associated with an item id, using an
/// already-complete destination listing made off the GTK thread.
pub(crate) fn staging_occupied_in(names: &[String], item_id: u64) -> bool {
    // Id-in-name scheme: the file itself carries the id, so a lost manifest
    // cannot orphan the id into reuse.
    // Namespaced patterns: grab-{id}- prefix, .{id}.live. and .{id}.hls.
    // The bare .{id}. pattern is deliberately NOT checked: it false-positives
    // on user files like linux-5.4.0.tar.gz.
    let manifest = format!(".{item_id}.manifest.json");
    let prefix = format!("grab-{item_id}-");
    let live_pattern = format!(".{item_id}.live.");
    let hls_pattern = format!(".{item_id}.hls.");
    names.iter().any(|n| {
        n == &manifest
            || staging_name_matches_id(n, item_id)
            || n.starts_with(&prefix)
            || n.contains(&live_pattern)
            || n.contains(&hls_pattern)
    })
}

/// Create a staging dir under an explicit root, verifying it stays there (a
/// pre-planted symlink must not redirect parts).
pub fn ensure_staging_dir_in(root: &Path, dir: &Path) -> Result<PathBuf, VideoError> {
    // Refuse a symlinked root before creating anything through it: the
    // containment check below canonicalizes the root, which would otherwise
    // validate a link pointing anywhere.
    if !staging_root_is_real(root) {
        return Err(VideoError::staging(gettext(
            "staging root is not a real directory",
        )));
    }
    // Leaf-first: a planted symlink at the leaf is refused before the old
    // create_dir_all-then-verify ran. A same-root sibling link even passed
    // the containment check below (it canonicalizes inside the root), so
    // parts landed cross-item; other links were rejected, but only after the
    // filesystem had already been touched through the link.
    ensure_real_staging_leaf(dir)?;
    guarded_staging_dir(root, dir)
        .ok_or_else(|| VideoError::staging(gettext("staging directory escaped its root")))
}

/// Create a single directory with owner-only permissions (0700).
#[cfg(unix)]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

/// Non-Unix fallback: no permission bits to set.
#[cfg(not(unix))]
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

/// Create a private bookkeeping dir and any missing ancestors with owner-only
/// permissions (0700). A symlinked leaf is refused, never followed: these dirs
/// hold manifests and probe JSONs.
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut missing = Vec::new();
    let mut current = dir;
    while std::fs::symlink_metadata(current).is_err() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        current = parent;
    }
    for path in missing.iter().rev() {
        match create_private_dir(path) {
            Ok(()) => {}
            // Lost a race for the name: the check below validates the winner.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            // A pre-existing dir must be ours and owner-only, mirroring the
            // caption workspace and DASH-merge root checks: refuse foreign
            // ownership, tighten loose modes created by older versions.
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
                if meta.uid() != crate::download_net::current_uid() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "bookkeeping directory is not owned by the current user",
                    ));
                }
                if meta.permissions().mode() & 0o777 != 0o700 {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
                }
            }
            Ok(())
        }
        _ => Err(std::io::Error::other(
            "bookkeeping directory is not a real directory",
        )),
    }
}

/// The leaf must be a real directory, never a symlink: build the parent
/// chain, then create the leaf atomically, so a pre-planted link is refused
/// up front and a link racing for the name can't be followed into place.
/// Used for staging dirs and for Grab's private bookkeeping dirs; names are
/// item ids, so unlike shareable folders there is nothing to dedupe to —
/// refusing loudly is the safe behavior.
pub(crate) fn ensure_real_staging_leaf(dir: &Path) -> Result<(), VideoError> {
    let refused = || VideoError::staging(gettext("staging directory is not a real directory"));
    match std::fs::symlink_metadata(dir) {
        // `symlink_metadata` doesn't follow the final component, so a link
        // reads as a link even when its target is a dir.
        Ok(md) if md.file_type().is_symlink() => Err(refused()),
        Ok(md) if !md.file_type().is_dir() => Err(refused()),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent).map_err(VideoError::staging)?;
            }
            // Owner-only leaf: staging can hold private info-JSON temp files.
            // Only the leaf gets the mode — never the shared parent above.
            match create_private_dir(dir) {
                Ok(()) => Ok(()),
                // Lost a race for the name: whoever won must still be a real
                // dir — a link that appeared in the gap is refused.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    match std::fs::symlink_metadata(dir) {
                        Ok(md) if md.file_type().is_dir() => Ok(()),
                        _ => Err(refused()),
                    }
                }
                Err(e) => Err(VideoError::staging(e)),
            }
        }
        Err(e) => Err(VideoError::staging(e)),
    }
}

/// A real staging root owned by the current uid. A missing root is
/// fine (nothing to sweep); a foreign-owned root is not trusted with
/// deletions. Loose-but-owned legacy roots still sweep: manifest
/// contents are uid-gated in `read_manifest_file` before any deletion.
fn staging_root_is_owned(root: &Path) -> bool {
    match std::fs::symlink_metadata(root) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                meta.uid() == crate::download_net::current_uid()
            }
            #[cfg(not(unix))]
            {
                true
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// The staging root itself must be a real directory. Canonicalizing a symlinked
/// root would make the containment check self-validating (the link target
/// trivially starts with itself), so a planted `.grab-video` link could divert
/// staging writes — and, worse, orphan-sweep deletions — anywhere.
fn staging_root_is_real(root: &Path) -> bool {
    match std::fs::symlink_metadata(root) {
        // symlink_metadata does not follow the final component, so a symlink
        // reports is_dir() == false here.
        Ok(meta) => meta.file_type().is_dir(),
        // A missing root is fine: create_dir_all builds it as a real dir.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Canonicalize `dir`, returning it only if it stays under `root` (a planted
/// symlink that escapes refuses instead of diverting the removal).
fn guarded_staging_dir(root: &Path, dir: &Path) -> Option<PathBuf> {
    if !staging_root_is_real(root) {
        return None;
    }
    let (Ok(canon), Ok(root)) = (std::fs::canonicalize(dir), std::fs::canonicalize(root)) else {
        return None;
    };
    canon.starts_with(&root).then_some(canon)
}

/// Remove a staging dir, guarded to stay under the staging root (never user data).
/// Test-only: production cleans through [`clean_staging_in`] with the resolved root.
#[cfg(test)]
pub fn clean_staging(dir: &Path) {
    clean_staging_in(&staging_root(), dir);
}

/// Persistent, private root for bulky native HLS/DASH resources.
///
/// Parts must survive pauses and restarts, so they belong under the app's
/// XDG state directory rather than the download directory or tmpfs.
fn manifest_staging_root() -> PathBuf {
    state_root().join("video").join("staging")
}

fn manifest_staging_name(item_id: u64, destination_key: &str) -> String {
    format!("{item_id}-{destination_key}")
}

fn manifest_staging_owner_v2(item_id: u64, destination_key: &str, dest_dir: &Path) -> String {
    format!(
        "grab-manifest-v2\n{item_id}\n{destination_key}\n{}\n",
        dest_dir.display()
    )
}

fn write_manifest_staging_owner(
    dir: &Path,
    item_id: u64,
    destination_key: &str,
    dest_dir: &Path,
) -> Result<(), VideoError> {
    let marker = dir.join(".grab-manifest-owner");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(marker).map_err(VideoError::staging)?;
    use std::io::Write as _;
    file.write_all(manifest_staging_owner_v2(item_id, destination_key, dest_dir).as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(VideoError::staging)
}

/// Current-uid ownership for a staging dir and its marker file.
/// Foreign-owned dirs/markers are refused; loose-but-owned legacy
/// dirs are accepted (migration recreates/tightens), mirroring the
/// queue-restore ownership gate — a planted record is foreign-owned.
fn staging_dir_and_marker_are_owned(
    dir_metadata: &std::fs::Metadata,
    marker_metadata: &std::fs::Metadata,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        dir_metadata.uid() == crate::download_net::current_uid()
            && marker_metadata.uid() == crate::download_net::current_uid()
    }
    #[cfg(not(unix))]
    {
        let _ = (dir_metadata, marker_metadata);
        true
    }
}

/// Cap for owner-marker text: one marker carries a single destination
/// path, so anything larger is planted debris, not a marker.
const MAX_OWNER_MARKER_BYTES: usize = 64 * 1024;

/// Read an owner marker through the bounded regular-file reader:
/// `O_NOFOLLOW|O_NONBLOCK` open with the regular-file check on the
/// opened descriptor, so a FIFO/device/symlink marker can neither
/// block the caller nor load unbounded into memory.
/// Read an owner marker through the bounded owned-file reader: the open is
/// `O_NOFOLLOW|O_NONBLOCK` and the current-uid and regular-file checks run on
/// the opened descriptor, so a marker swapped after the directory check can
/// neither block the caller nor supply foreign contents.
fn read_owner_marker_text(marker: &Path) -> Option<String> {
    let bytes =
        crate::bounded_file::read_owned_regular_file_bounded(marker, MAX_OWNER_MARKER_BYTES)
            .ok()?;
    String::from_utf8(bytes).ok()
}

/// Verify both the item identity and destination binding before adopting or
/// deleting a stage. Version 1 markers remain readable for upgrade migration.
fn manifest_staging_is_owned(
    dir: &Path,
    root: &Path,
    item_id: u64,
    destination_key: &str,
    dest_dir: Option<&Path>,
) -> bool {
    if !staging_root_is_real(root) {
        return false;
    }
    let marker = dir.join(".grab-manifest-owner");
    let (Ok(dir_metadata), Ok(marker_metadata), Some(owner)) = (
        std::fs::symlink_metadata(dir),
        std::fs::symlink_metadata(&marker),
        read_owner_marker_text(&marker),
    ) else {
        return false;
    };
    if dir_metadata.file_type().is_symlink()
        || !dir_metadata.is_dir()
        || marker_metadata.file_type().is_symlink()
        || !marker_metadata.is_file()
        || !staging_dir_and_marker_are_owned(&dir_metadata, &marker_metadata)
    {
        return false;
    }
    let Some(canonical_root) = std::fs::canonicalize(root).ok() else {
        return false;
    };
    let Some(canonical_dir) = std::fs::canonicalize(dir).ok() else {
        return false;
    };
    if canonical_dir.parent() != Some(canonical_root.as_path()) {
        return false;
    }

    let v2_prefix = format!("grab-manifest-v2\n{item_id}\n{destination_key}\n");
    if let Some(marker_dest) = owner
        .strip_prefix(&v2_prefix)
        .and_then(|value| value.strip_suffix('\n'))
    {
        let path = Path::new(marker_dest);
        return path.is_absolute()
            && dest_key(path) == destination_key
            && dest_dir.is_none_or(|dest| marker_dest == dest.to_string_lossy());
    }

    // Legacy markers used the canonical destination path after this prefix.
    // Strip the fixed header instead of splitting on newlines: valid Unix
    // paths may themselves contain newline characters.
    let v1_prefix = format!("grab-manifest-v1\n{item_id}\n");
    let Some(marker_dest) = owner.strip_prefix(&v1_prefix) else {
        return false;
    };
    Path::new(marker_dest).is_absolute()
        && dest_key(Path::new(marker_dest)) == destination_key
        && dest_dir.is_none_or(|dest| marker_dest == dest.to_string_lossy())
}

/// Copy legacy staging contents only when rename cannot cross filesystems.
/// The owner marker is recreated at the target; symlinks and special files
/// are rejected rather than followed.
fn copy_manifest_staging_contents(source: &Path, target: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".grab-manifest-owner" {
            continue;
        }
        let source_path = entry.path();
        let target_path = target.join(&name);
        let metadata = std::fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() {
            return Err(std::io::Error::other(
                "legacy manifest staging contains a symbolic link",
            ));
        }
        if metadata.is_dir() {
            create_private_dir(&target_path)?;
            copy_manifest_staging_contents(&source_path, &target_path)?;
        } else if metadata.is_file() {
            let mut input_options = std::fs::OpenOptions::new();
            input_options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                input_options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut input = input_options.open(&source_path)?;
            if !input.metadata()?.is_file() {
                return Err(std::io::Error::other(
                    "legacy manifest staging entry changed during migration",
                ));
            }
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut output = options.open(&target_path)?;
            std::io::copy(&mut input, &mut output)?;
            output.sync_all()?;
        } else {
            return Err(std::io::Error::other(
                "legacy manifest staging contains an unsupported file type",
            ));
        }
    }
    Ok(())
}

fn legacy_manifest_staging_is_owned(dest_dir: &Path, item_id: u64, dir: &Path) -> bool {
    let marker = dir.join(".grab-manifest-owner");
    let expected = format!("grab-manifest-v1\n{item_id}\n{}", dest_dir.display());
    let (Ok(dir_metadata), Ok(marker_metadata), Some(owner)) = (
        std::fs::symlink_metadata(dir),
        std::fs::symlink_metadata(&marker),
        read_owner_marker_text(&marker),
    ) else {
        return false;
    };
    !dir_metadata.file_type().is_symlink()
        && dir_metadata.is_dir()
        && !marker_metadata.file_type().is_symlink()
        && marker_metadata.is_file()
        && staging_dir_and_marker_are_owned(&dir_metadata, &marker_metadata)
        && owner == expected
        && std::fs::canonicalize(dir)
            .ok()
            .is_some_and(|canonical| canonical.parent() == Some(dest_dir))
}

fn migrate_legacy_manifest_staging(
    dest_dir: &Path,
    item_id: u64,
    destination_key: &str,
    target: &Path,
) -> Result<bool, VideoError> {
    let legacy = dest_dir.join(format!(".grab-manifest-{item_id}"));
    match std::fs::symlink_metadata(&legacy) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(VideoError::staging(error)),
        Ok(_) => {}
    }
    if !legacy_manifest_staging_is_owned(dest_dir, item_id, &legacy) {
        return Err(VideoError::staging(
            "legacy manifest staging directory has no valid ownership marker",
        ));
    }

    match rustix::fs::renameat_with(
        rustix::fs::CWD,
        &legacy,
        rustix::fs::CWD,
        target,
        rustix::fs::RenameFlags::NOREPLACE,
    ) {
        Ok(()) => return Ok(true),
        Err(error) if error == rustix::io::Errno::XDEV => {}
        Err(error) => {
            return Err(VideoError::staging(std::io::Error::from_raw_os_error(
                error.raw_os_error(),
            )));
        }
    }

    create_manifest_staging_directory(target, item_id, destination_key, dest_dir)?;
    if let Err(error) = copy_manifest_staging_contents(&legacy, target) {
        let _ = std::fs::remove_dir_all(target);
        return Err(VideoError::staging(error));
    }
    // Remove the old copy only after every staged file has been copied and
    // flushed successfully. On failure the original resumable data survives.
    if !legacy_manifest_staging_is_owned(dest_dir, item_id, &legacy) {
        let _ = std::fs::remove_dir_all(target);
        return Err(VideoError::staging(
            "legacy manifest staging ownership changed during migration",
        ));
    }
    std::fs::remove_dir_all(&legacy).map_err(VideoError::staging)?;
    Ok(true)
}

fn create_manifest_staging_directory(
    dir: &Path,
    item_id: u64,
    destination_key: &str,
    dest_dir: &Path,
) -> Result<(), VideoError> {
    ensure_real_staging_leaf(dir)?;
    if let Err(error) = write_manifest_staging_owner(dir, item_id, destination_key, dest_dir) {
        // The directory was created by this call; never leave an unowned leaf
        // that would prevent the next attempt from resuming.
        let _ = std::fs::remove_dir_all(dir);
        return Err(error);
    }
    Ok(())
}

/// Prepare a private, item-scoped staging directory in the app's XDG state
/// directory. Existing destination-side staging is migrated before new work.
pub(crate) fn ensure_manifest_staging_dir(
    dest_dir: &Path,
    item_id: u64,
) -> Result<PathBuf, VideoError> {
    let dest_dir = std::fs::canonicalize(dest_dir).map_err(VideoError::staging)?;
    let destination_key = dest_key(&dest_dir);
    let app_state_root = state_root();
    let video_root = app_state_root.join("video");
    if !staging_root_is_real(&app_state_root) || !staging_root_is_real(&video_root) {
        return Err(VideoError::staging(
            "application video state root is not a real directory",
        ));
    }
    let root = manifest_staging_root();
    ensure_private_dir(&root).map_err(VideoError::staging)?;
    let dir = root.join(manifest_staging_name(item_id, &destination_key));

    match std::fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !migrate_legacy_manifest_staging(&dest_dir, item_id, &destination_key, &dir)? {
                create_manifest_staging_directory(&dir, item_id, &destination_key, &dest_dir)?;
            }
        }
        Err(error) => return Err(VideoError::staging(error)),
    }
    if !manifest_staging_is_owned(&dir, &root, item_id, &destination_key, Some(&dest_dir)) {
        return Err(VideoError::staging(
            "manifest staging directory belongs to another attempt",
        ));
    }
    Ok(dir)
}

const CAPTION_TEMP_PREFIX: &str = ".grab-caption-stage-";
const CAPTION_TEMP_OWNER: &str = ".grab-caption-owner";
const CAPTION_TEMP_FILE: &str = "caption.part";
static NEXT_CAPTION_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn caption_temp_dir_name(item_id: u64, pid: u32, sequence: u64) -> String {
    format!("{CAPTION_TEMP_PREFIX}{item_id}-{pid}-{sequence}")
}

fn parse_caption_temp_dir_name(name: &str) -> Option<(u64, u32, u64)> {
    let rest = name.strip_prefix(CAPTION_TEMP_PREFIX)?;
    let mut fields = rest.split('-');
    let item_id = fields.next()?.parse().ok()?;
    let pid = fields.next()?.parse::<u32>().ok()?;
    if pid == 0 || pid > i32::MAX as u32 {
        return None;
    }
    let sequence = fields.next()?.parse().ok()?;
    fields.next().is_none().then_some((item_id, pid, sequence))
}

/// Read the PID namespace identity for this process. A missing /proc entry
/// disables stale-workspace reclamation rather than guessing across namespaces.
#[cfg(target_os = "linux")]
fn current_pid_namespace() -> Option<String> {
    std::fs::read_link("/proc/self/ns/pid")
        .ok()
        .map(|namespace| namespace.to_string_lossy().into_owned())
        .filter(|namespace| !namespace.is_empty() && !namespace.chars().any(char::is_control))
}

#[cfg(not(target_os = "linux"))]
fn current_pid_namespace() -> Option<String> {
    Some("unsupported".to_string())
}

fn caption_temp_owner_contents(
    item_id: u64,
    pid: u32,
    sequence: u64,
    pid_namespace: &str,
    dest_dir: &Path,
) -> String {
    format!(
        "grab-caption-v2\n{item_id}\n{pid}\n{sequence}\n{pid_namespace}\n{}\n{}\n",
        dest_key(dest_dir),
        dest_dir.display()
    )
}

fn caption_temp_owner_namespace(owner: &str) -> Option<&str> {
    let rest = owner.strip_prefix("grab-caption-v2\n")?;
    let mut fields = rest.splitn(6, '\n');
    fields.next()?;
    fields.next()?;
    fields.next()?;
    fields
        .next()
        .filter(|namespace| !namespace.is_empty() && !namespace.chars().any(char::is_control))
}

/// Create a private temporary directory beside the media, on the same
/// filesystem as its eventual caption sidecar. The marker binds it to one
/// queue item, process, sequence, and canonical destination.
pub(crate) fn create_caption_temp_dir(dest_dir: &Path, item_id: u64) -> Result<PathBuf, String> {
    let dest_dir = std::fs::canonicalize(dest_dir)
        .map_err(|error| format!("Could not resolve caption destination: {error}"))?;
    if !std::fs::symlink_metadata(&dest_dir).is_ok_and(|metadata| metadata.is_dir()) {
        return Err("caption destination is not a real directory".to_string());
    }

    let pid = std::process::id();
    let pid_namespace = current_pid_namespace().unwrap_or_else(|| "unknown".to_string());
    for _ in 0..100 {
        let sequence =
            NEXT_CAPTION_TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = dest_dir.join(caption_temp_dir_name(item_id, pid, sequence));
        match create_private_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Could not create private caption staging directory: {error}"
                ));
            }
        }

        let marker = dir.join(CAPTION_TEMP_OWNER);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let write_result = options.open(&marker).and_then(|mut file| {
            use std::io::Write as _;
            file.write_all(
                caption_temp_owner_contents(item_id, pid, sequence, &pid_namespace, &dest_dir)
                    .as_bytes(),
            )?;
            file.sync_all()
        });
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_dir(&dir);
            return Err(format!(
                "Could not write caption staging ownership marker: {error}"
            ));
        }

        if !caption_temp_workspace_is_owned(&dest_dir, &dir, item_id, pid, sequence)
            || !caption_temp_workspace_contents_are_safe(&dir)
        {
            let _ = std::fs::remove_file(&marker);
            let _ = std::fs::remove_dir(&dir);
            return Err("caption staging ownership validation failed".to_string());
        }
        return Ok(dir);
    }

    Err("could not allocate a unique caption staging directory".to_string())
}

fn caption_temp_workspace_is_owned(
    dest_dir: &Path,
    dir: &Path,
    item_id: u64,
    pid: u32,
    sequence: u64,
) -> bool {
    let (Ok(dest_dir), Ok(dir_metadata), Ok(marker_metadata), Ok(owner)) = (
        std::fs::canonicalize(dest_dir),
        std::fs::symlink_metadata(dir),
        std::fs::symlink_metadata(dir.join(CAPTION_TEMP_OWNER)),
        std::fs::read_to_string(dir.join(CAPTION_TEMP_OWNER)),
    ) else {
        return false;
    };
    if !dir_metadata.is_dir()
        || dir_metadata.file_type().is_symlink()
        || !marker_metadata.file_type().is_file()
        || marker_metadata.file_type().is_symlink()
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        if dir_metadata.uid() != crate::download_net::current_uid()
            || dir_metadata.permissions().mode() & 0o777 != 0o700
            || marker_metadata.uid() != crate::download_net::current_uid()
            || marker_metadata.permissions().mode() & 0o777 != 0o600
        {
            return false;
        }
    }

    let (Some(name), Ok(canonical_dir)) = (
        dir.file_name().and_then(std::ffi::OsStr::to_str),
        std::fs::canonicalize(dir),
    ) else {
        return false;
    };
    if parse_caption_temp_dir_name(name) != Some((item_id, pid, sequence))
        || canonical_dir.parent() != Some(dest_dir.as_path())
    {
        return false;
    }

    let Some(rest) = owner.strip_prefix("grab-caption-v2\n") else {
        return false;
    };
    let mut fields = rest.splitn(6, '\n');
    let marker_id = fields.next().and_then(|field| field.parse::<u64>().ok());
    let marker_pid = fields.next().and_then(|field| field.parse::<u32>().ok());
    let marker_sequence = fields.next().and_then(|field| field.parse::<u64>().ok());
    let marker_namespace = fields.next();
    let marker_key = fields.next();
    let marker_dest = fields.next().and_then(|field| field.strip_suffix('\n'));
    marker_id == Some(item_id)
        && marker_pid == Some(pid)
        && marker_sequence == Some(sequence)
        && marker_namespace.is_some_and(|namespace| {
            !namespace.is_empty() && !namespace.chars().any(char::is_control)
        })
        && marker_key == Some(dest_key(&dest_dir).as_str())
        && marker_dest == Some(dest_dir.to_string_lossy().as_ref())
}

fn caption_temp_workspace_contents_are_safe(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        if name != CAPTION_TEMP_OWNER && name != CAPTION_TEMP_FILE {
            return false;
        }
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            return false;
        };
        if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.uid() != crate::download_net::current_uid() {
                return false;
            }
        }
    }
    true
}

/// Remove a caption workspace only when its marker still binds it to this
/// item and destination and every child is one of the two expected regular
/// files. Unknown files and symlinks keep the directory intact.
pub(crate) fn clean_caption_temp_dir(dest_dir: &Path, dir: &Path, item_id: u64) {
    let Some((marker_id, pid, sequence)) = dir
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .and_then(parse_caption_temp_dir_name)
    else {
        return;
    };
    if marker_id != item_id
        || !caption_temp_workspace_is_owned(dest_dir, dir, item_id, pid, sequence)
        || !caption_temp_workspace_contents_are_safe(dir)
    {
        return;
    }
    let temporary = dir.join(CAPTION_TEMP_FILE);
    if temporary.exists() && std::fs::remove_file(&temporary).is_err() {
        return;
    }
    if std::fs::remove_file(dir.join(CAPTION_TEMP_OWNER)).is_ok() {
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(target_os = "linux")]
fn sweep_stale_caption_temp_dirs(dest_dir: &Path) {
    let proc_root = Path::new("/proc");
    let pid_namespace = current_pid_namespace();
    sweep_caption_temp_dirs_with(dest_dir, pid_namespace.as_deref(), |pid| {
        proc_root.join(pid.to_string()).is_dir()
            || crate::video_spawn::process_group_has_live_members(pid as libc::pid_t)
    });
}

#[cfg(not(target_os = "linux"))]
fn sweep_stale_caption_temp_dirs(_dest_dir: &Path) {}

fn sweep_caption_temp_dirs_with(
    dest_dir: &Path,
    current_namespace: Option<&str>,
    process_is_live: impl Fn(u32) -> bool,
) {
    // Without a reliable namespace identity, never infer liveness from a PID
    // that may belong to another namespace sharing this destination.
    let Some(current_namespace) = current_namespace else {
        return;
    };
    let Ok(dest_dir) = std::fs::canonicalize(dest_dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&dest_dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Some((item_id, pid, sequence)) = entry
            .file_name()
            .to_str()
            .and_then(parse_caption_temp_dir_name)
        else {
            continue;
        };
        let Some(owner) = read_owner_marker_text(&entry.path().join(CAPTION_TEMP_OWNER)) else {
            continue;
        };
        if caption_temp_owner_namespace(&owner) != Some(current_namespace)
            || process_is_live(pid)
            || !caption_temp_workspace_is_owned(&dest_dir, &entry.path(), item_id, pid, sequence)
            || !caption_temp_workspace_contents_are_safe(&entry.path())
        {
            continue;
        }
        let dir = entry.path();
        let temporary = dir.join(CAPTION_TEMP_FILE);
        if temporary.exists() && std::fs::remove_file(&temporary).is_err() {
            continue;
        }
        if std::fs::remove_file(dir.join(CAPTION_TEMP_OWNER)).is_ok() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn clean_legacy_manifest_staging_files(dest_dir: &Path, item_id: u64) {
    let dir = dest_dir.join(format!(".grab-manifest-{item_id}"));
    if legacy_manifest_staging_is_owned(dest_dir, item_id, &dir) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Resolve this row's validated native-manifest staging directory for teardown.
///
/// The caller must remove planned destination parts while this directory still
/// contains their ownership records, then call `clean_staging_files`.
///
/// # Errors
///
/// Returns an error if the destination or staging ownership cannot be verified.
pub(crate) fn manifest_staging_dir_for_cleanup(
    dest_dir: &Path,
    item_id: u64,
) -> Result<Option<PathBuf>, String> {
    let root = manifest_staging_root();
    manifest_staging_dir_for_cleanup_in(dest_dir, item_id, &root)
}

fn manifest_staging_dir_for_cleanup_in(
    dest_dir: &Path,
    item_id: u64,
    root: &Path,
) -> Result<Option<PathBuf>, String> {
    let canonical_dest_dir = std::fs::canonicalize(dest_dir)
        .map_err(|error| format!("Could not resolve native manifest destination: {error}"))?;
    let destination_key = dest_key(&canonical_dest_dir);
    let dir = root.join(manifest_staging_name(item_id, &destination_key));
    match std::fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "Could not inspect native manifest staging: {error}"
            ));
        }
        Ok(_) => {}
    }
    if !manifest_staging_is_owned(
        &dir,
        root,
        item_id,
        &destination_key,
        Some(&canonical_dest_dir),
    ) {
        return Err(
            "Native manifest staging ownership could not be verified; files were preserved"
                .to_string(),
        );
    }
    let canonical_dir = guarded_staging_dir(root, &dir).ok_or_else(|| {
        "Native manifest staging directory escaped its trusted root; files were preserved"
            .to_string()
    })?;
    Ok(Some(canonical_dir))
}

/// Remove only a native-manifest staging directory carrying this row's marker.
/// The new state-dir path and the legacy destination-side path are both handled
/// so row removal also reclaims staging created by the previous release.
pub(crate) fn clean_manifest_staging_files(dest_dir: &Path, item_id: u64) {
    let Ok(dest_dir) = std::fs::canonicalize(dest_dir) else {
        return;
    };
    let destination_key = dest_key(&dest_dir);
    let root = manifest_staging_root();
    let dir = root.join(manifest_staging_name(item_id, &destination_key));
    if manifest_staging_is_owned(&dir, &root, item_id, &destination_key, Some(&dest_dir))
        && let Ok(canonical_dir) = std::fs::canonicalize(&dir)
        && let Ok(canonical_root) = std::fs::canonicalize(&root)
        && canonical_dir.parent() == Some(canonical_root.as_path())
    {
        let _ = std::fs::remove_dir_all(canonical_dir);
    }
    clean_legacy_manifest_staging_files(&dest_dir, item_id);
}

/// Remove Grab staging files for an item in the destination dir.
/// Manifest ownership is the sole destructive authority: only the exact
/// filenames recorded in the manifest (`staging_name`) and files under its
/// recorded `staging_prefix` are deleted. A manifest that records no ownership
/// is left alone.
pub fn clean_staging_files(dest_dir: &Path, item_id: u64) {
    remove_manifest_owned_files(dest_dir, item_id);
    clean_manifest_staging_files(dest_dir, item_id);
}

/// Remove a staging dir, guarded to stay under an explicit root (never user data).
/// Test-only: production uses `clean_staging_files` with the item's prefix.
#[cfg(test)]
pub(crate) fn clean_staging_in(root: &Path, dir: &Path) {
    if let Some(canon) = guarded_staging_dir(root, dir) {
        let _ = std::fs::remove_dir_all(canon);
    }
    drop_empty_staging_root(root);
}

/// Drop the staging root when the last item dir is gone. `remove_dir` only
/// succeeds on an empty dir, so a sibling item still staging (or a kept
/// recording) keeps the root; a planted symlink at the root is refused by
/// the guards, never followed.
/// Test-only: production never removes dest dirs.
#[cfg(test)]
pub(crate) fn drop_empty_staging_root(root: &Path) {
    // Same guards as the item-dir removal above: refuse a symlinked root
    // before canonicalizing (canonicalizing the link would make the
    // containment check self-validating), then remove through the canonical
    // path so a link swapped in mid-call cannot divert the removal.
    if !staging_root_is_real(root) {
        return;
    }
    let Some(canon) = guarded_staging_dir(root, root) else {
        return;
    };
    let _ = std::fs::remove_dir(canon);
}

fn dash_merge_temp_root() -> PathBuf {
    state_root().join("video").join("dash-merge")
}

/// Ensure the app-owned, private directory used for intermediate DASH merges.
pub(crate) fn ensure_dash_merge_temp_root() -> std::io::Result<PathBuf> {
    let root = dash_merge_temp_root();
    ensure_private_dir(&root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let metadata = std::fs::symlink_metadata(&root)?;
        if metadata.uid() != crate::download_net::current_uid()
            || metadata.permissions().mode() & 0o777 != 0o700
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "DASH merge root is not an owner-only directory",
            ));
        }
    }
    Ok(root)
}

/// Reclaim crash-left private DASH merge workspaces belonging to dead Grab processes.
/// Deletion requires an exact generated name, a private directory owned by this uid,
/// a dead Linux PID, and only the expected regular merge output (or no contents).
#[cfg(target_os = "linux")]
fn sweep_stale_dash_merge_directories(root_dir: &Path) {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let current_uid = crate::download_net::current_uid();
    let Ok(root_metadata) = std::fs::symlink_metadata(root_dir) else {
        return;
    };
    if !root_metadata.file_type().is_dir()
        || root_metadata.uid() != current_uid
        || root_metadata.permissions().mode() & 0o777 != 0o700
    {
        return;
    }
    let proc_root = Path::new("/proc");
    if !proc_root.is_dir() {
        return;
    }
    let Ok(root) = std::fs::canonicalize(root_dir) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };

    for entry in entries.filter_map(Result::ok) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(pid) = dash_merge_directory_pid(&name) else {
            continue;
        };
        // A live or reused PID, or any surviving member of its process group,
        // makes cleanup unsafe. The leader may have exited before its descendants.
        if proc_root.join(pid.to_string()).is_dir()
            || crate::video_spawn::process_group_has_live_members(pid as libc::pid_t)
        {
            continue;
        }

        let path = entry.path();
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.file_type().is_dir()
            || metadata.uid() != current_uid
            || metadata.permissions().mode() & 0o777 != 0o700
        {
            continue;
        }
        let Ok(directory) = std::fs::canonicalize(&path) else {
            continue;
        };
        if directory.parent() != Some(root.as_path()) {
            continue;
        }

        // Only the exact output file created by DashMergeTempDir is expected.
        // Unknown entries and symlinks are evidence against deleting the dir.
        let Ok(children) = std::fs::read_dir(&directory) else {
            continue;
        };
        let safe_contents = children.filter_map(Result::ok).all(|child| {
            if child.file_name().to_string_lossy() != "merged.tmp" {
                return false;
            }
            let Ok(file_metadata) = std::fs::symlink_metadata(child.path()) else {
                return false;
            };
            file_metadata.file_type().is_file() && file_metadata.uid() == current_uid
        });
        if safe_contents {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn sweep_stale_dash_merge_directories(_root_dir: &Path) {}

/// Parse `.grab-dash-merge-<pid>-<sequence>` without accepting path-like suffixes.
#[cfg(target_os = "linux")]
fn dash_merge_directory_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(".grab-dash-merge-")?;
    let (pid, sequence) = rest.split_once('-')?;
    if pid.is_empty()
        || sequence.is_empty()
        || !pid.bytes().all(|byte| byte.is_ascii_digit())
        || !sequence.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    pid.parse().ok()
}
/// Startup sweep for manifests that older versions left in the destination
/// dir (canonical + legacy names). New manifests live in the state dir and are
/// handled by [`sweep_state_staging`]. A missing dest dir is a no-op.
///
/// Also removes the previous versions' single-use probe JSONs
/// (`.grab-info-*` / `.grab-live-*`): they are never reused across restarts.
///
/// Legacy manifests are no longer parsed: the sweep deletes the bookkeeping
/// files themselves, plus anything a *state* manifest for the same row still
/// proves ownership of (`staging_name` / `staging_prefix`). A manifest that
/// records no ownership is left alone. A user's own files are never touched:
/// without a manifest, everything is preserved.
pub fn sweep_dest_staging(dest_dir: &Path, keep: &std::collections::HashSet<u64>) {
    // Reclaim only private caption workspaces whose process has exited and
    // whose marker proves ownership of this exact destination.
    sweep_stale_caption_temp_dirs(dest_dir);

    // Manifest-driven cleanup: the ONLY destructive authority for staging
    // files is the manifest's `staging_name` / `staging_prefix`. Scan for
    // manifest files, extract orphan IDs, delete exactly what each manifest owns.
    let Ok(entries) = std::fs::read_dir(dest_dir) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let name = entry.file_name();
        let name_str = name.to_str().unwrap_or("");
        // Native manifest resources are scoped to a queue id and carry an
        // explicit ownership marker. A Done/removed row no longer owns them.
        if let Some(id) = name_str
            .strip_prefix(".grab-manifest-")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|id| name_str == format!(".grab-manifest-{id}"))
        {
            if !keep.contains(&id) {
                clean_manifest_staging_files(dest_dir, id);
            }
            continue;
        }
        // Legacy destination-side probe names have no ownership marker.
        // Leave them untouched: filename patterns alone cannot authorize deletion.
        // Find manifest files: .{id}.manifest.json (canonical) or legacy.
        let id = if let Some(id_str) = name_str
            .strip_prefix('.')
            .and_then(|s| s.strip_suffix(".manifest.json"))
        {
            id_str.parse::<u64>().ok()
        } else if let Some(rest) = name_str
            .strip_prefix(".grab-")
            .and_then(|s| s.strip_suffix("-manifest.json"))
        {
            rest.parse::<u64>().ok()
        } else if let Some(rest) = name_str.strip_prefix("grab-").and_then(|s| {
            // Handle "grab-{id}-manifest.json" and "grab-{id}-.manifest.json"
            s.strip_suffix("-manifest.json")
                .or_else(|| s.strip_suffix("-.manifest.json"))
        }) {
            // Remove trailing dash if present (from "grab-{id}-.manifest.json")
            rest.strip_suffix('-').unwrap_or(rest).parse::<u64>().ok()
        } else {
            None
        };
        let Some(id) = id else { continue };
        if keep.contains(&id) {
            continue;
        }
        // Manifest exists = proof we created this. Delete exactly the files
        // it recorded, then the manifest itself.
        remove_manifest_owned_files(dest_dir, id);
    }
}

/// Startup sweep for state-dir manifests: reclaim every manifest whose
/// `(destination, id)` no longer has a queue row. `keep` carries the raw queue
/// dest strings; keys are normalized here so a trailing slash cannot hide a
/// live row. Also clears stale runtime scratch.
pub fn sweep_state_staging(keep: &std::collections::HashSet<(String, u64)>) {
    sweep_state_staging_in(&state_root(), &runtime_root(), keep);
}

fn sweep_state_staging_in(
    state_root: &Path,
    runtime_root: &Path,
    keep: &std::collections::HashSet<(String, u64)>,
) {
    // These roots are app-owned. Refuse symlinked, loose, or foreign-owned
    // leaves before read_dir or deletion: filename patterns in a
    // redirected or planted directory are not authority.
    if !staging_root_is_owned(state_root) {
        return;
    }
    let video_root = state_root.join("video");
    if staging_root_is_owned(&video_root) {
        // Merge workspaces are app-owned state, not destination-side user files,
        // so sweep them even when the originating queue row was removed before exit.
        sweep_stale_dash_merge_directories(&video_root.join("dash-merge"));
        let keep: std::collections::HashSet<(String, u64)> = keep
            .iter()
            .map(|(dest, id)| (dest_key(Path::new(dest)), *id))
            .collect();
        if let Ok(entries) = std::fs::read_dir(&video_root) {
            for entry in entries.filter_map(|e| e.ok()) {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                // An interrupted atomic write leaves this temp, never a truncated
                // manifest. No writer runs during startup, so it is always debris.
                if name.ends_with(".tmp") {
                    let _ = std::fs::remove_file(entry.path());
                    continue;
                }
                let Some(id) = state_manifest_id(&name) else {
                    continue;
                };
                let Some(manifest) = read_manifest_file(&entry.path()) else {
                    // Unreadable manifest: keep it while any queued row still
                    // claims the id, or a crash mid-write would drop resume state.
                    if !keep.iter().any(|(_, kid)| *kid == id) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                    continue;
                };
                let Some(dest) = manifest.dest_dir.as_deref() else {
                    // No destination recorded = no file it could prove ownership
                    // of. State manifests always record one; drop the stray unless
                    // a queued row still claims the id.
                    if !keep.iter().any(|(_, kid)| *kid == id) {
                        let _ = std::fs::remove_file(entry.path());
                    }
                    continue;
                };
                if keep.contains(&(dest_key(dest), id)) {
                    continue;
                }
                // Act on the manifest we opened: its recorded destination may no
                // longer hash to the path in its own filename (moved/symlink).
                let Some(ownership) = manifest_ownership_of(&manifest) else {
                    continue;
                };
                remove_owned_files(dest, &ownership);
                let _ = std::fs::remove_file(entry.path());
                remove_manifest_files(dest, id);
            }
        }
        sweep_manifest_staging_directories(&video_root.join("staging"), &keep);
    }
    sweep_private_temps(runtime_root);
}

/// Reclaim orphan native-manifest stage directories from the XDG state root.
/// Only a real child directory with a valid owner marker is eligible.
fn sweep_manifest_staging_directories(
    root: &Path,
    keep: &std::collections::HashSet<(String, u64)>,
) {
    if !staging_root_is_real(root) {
        return;
    }
    let (Ok(canonical_root), Ok(entries)) = (std::fs::canonicalize(root), std::fs::read_dir(root))
    else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some((id, key)) = name.split_once('-') else {
            continue;
        };
        let (Ok(item_id), true) = (
            id.parse::<u64>(),
            key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()),
        ) else {
            continue;
        };
        if keep.contains(&(key.to_string(), item_id)) {
            continue;
        }
        let dir = entry.path();
        if !manifest_staging_is_owned(&dir, root, item_id, key, None) {
            continue;
        }
        let Ok(canonical_dir) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if canonical_dir.parent() == Some(canonical_root.as_path()) {
            let _ = std::fs::remove_dir_all(canonical_dir);
        }
    }
}

/// `{id}-{key}.manifest.json` -> id.
fn state_manifest_id(name: &str) -> Option<u64> {
    let (id, key) = name.strip_suffix(".manifest.json")?.split_once('-')?;
    if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    id.parse().ok()
}

/// Startup: all scratch JSON is per-attempt and never reused across a process.
fn sweep_private_temps(root: &Path) {
    if !staging_root_is_real(root) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if is_private_temp_name(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// `info-{id}.json` / `live-{id}.json` in the private scratch root.
fn is_private_temp_name(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    let rest = name
        .strip_prefix("info-")
        .or_else(|| name.strip_prefix("live-"));
    rest.and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Sidecar recording completed parts, so a retry can skip straight to the merge.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct VideoManifest {
    pub(crate) page_url: String,
    pub(crate) quality: String,
    pub(crate) video_format_id: Option<String>,
    pub(crate) video_ext: String,
    pub(crate) audio_format_id: String,
    pub(crate) audio_ext: String,
    /// Final output size once the file has been renamed into place.
    /// Lets a retry after a crash adopt the finished file without any work.
    pub(crate) final_bytes: Option<u64>,
    /// Staging basename (e.g., "My Video.4.mp4").
    /// Exact name for cleanup; the id is also baked into the filename itself
    /// so the file stays attributable if the manifest is lost.
    pub(crate) staging_name: Option<String>,
    /// Ownership prefix for paths that stage many files (unified downloads):
    /// e.g., "My Video.4.". Any file in the dest dir starting with this
    /// (except `final.*`) is owned. Recorded in the manifest, so the
    /// pattern is manifest-anchored, not inferred.
    #[serde(default)]
    pub(crate) staging_prefix: Option<String>,
    /// Destination directory this attempt writes into. The state-dir filename
    /// already carries a hash of it; recording it lets the startup sweep find
    /// the files without reversing the hash. Absent in older manifests (which
    /// still live inside the destination and need no lookup).
    #[serde(default)]
    pub(crate) dest_dir: Option<PathBuf>,
}

impl VideoManifest {
    /// Whether the sidecar describes this exact attempt (anything else means re-download).
    fn matches(
        &self,
        page_url: &str,
        quality: &str,
        video: Option<(&str, &str)>,
        audio: (&str, &str),
    ) -> bool {
        self.page_url == page_url
            && self.quality == quality
            && self.audio_format_id == audio.0
            && self.audio_ext == audio.1
            && match (video, &self.video_format_id) {
                (Some((id, ext)), Some(mid)) => id == mid && ext == self.video_ext,
                (None, None) => self.video_ext.is_empty(),
                _ => false,
            }
    }
}

/// Stem shared by the dest-dir part names (`<stem>.<kind>.<ext>`).
fn dest_part_stem(dest: &Path) -> String {
    dest.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".to_string())
}

/// Dest-dir part names (`<stem>.<kind>.<ext>`): deterministic across attempts; feed yt-dlp via `ytdlp_output_template`.
pub(crate) fn dest_part_path(dest: &Path, kind: &str, ext: &str) -> PathBuf {
    let dir = dest.parent().unwrap_or_else(|| Path::new(""));
    dir.join(format!("{}.{kind}.{ext}", dest_part_stem(dest)))
}

/// Item-scoped HLS part namespace (`<stem>.<item_id>`).
///
/// HLS staging shares the user's destination directory, so a namespace
/// without the queue id let one row's manifest sweep delete another row's
/// parts (same stem, different extension) or a user file shaped like HLS
/// scratch.
fn hls_namespace(dest: &Path, item_id: u64) -> String {
    format!("{}.{item_id}", dest_part_stem(dest))
}

/// Ownership prefix for HLS parts (`<stem>.<item_id>.hls.`), matching every
/// item-scoped HLS part name (media, `.part`, subtitles).
pub(crate) fn hls_staging_prefix(dest: &Path, item_id: u64) -> String {
    format!("{}.hls.", hls_namespace(dest, item_id))
}

/// Destination-shaped path whose stem is the item-scoped HLS namespace.
///
/// The HLS argv and discovery helpers only read the stem of the path they are
/// given, so the runner passes this instead of the real destination. No file
/// is ever created at this exact name.
pub(crate) fn hls_part_dest(dest: &Path, item_id: u64) -> PathBuf {
    let dir = dest.parent().unwrap_or_else(|| Path::new(""));
    dir.join(format!("{}.hls", hls_namespace(dest, item_id)))
}

/// Whether this row's existing manifest still owns pre-upgrade HLS parts
/// under the shared `<stem>.hls.` prefix.
///
/// The manifest is the only ownership proof for those files. An attempt that
/// rewrites it with the item-scoped prefix must reclaim them first, or they
/// become unreclaimable.
pub(crate) fn hls_manifest_has_legacy_prefix(dest_dir: &Path, item_id: u64, dest: &Path) -> bool {
    read_manifest(dest_dir, item_id)
        .and_then(|manifest| manifest.staging_prefix)
        .is_some_and(|prefix| prefix == format!("{}.hls.", dest_part_stem(dest)))
}

/// Render a literal path as a yt-dlp `-o` template: every `%` is doubled except the trailing `%(ext)s` field.
pub(crate) fn ytdlp_output_template(path: &Path) -> String {
    let s = path.to_string_lossy();
    match s.strip_suffix("%(ext)s") {
        Some(stem) => format!("{}%(ext)s", stem.replace('%', "%%")),
        None => s.replace('%', "%%"),
    }
}

/// Grab-namespaced part infixes (the only names `clean_dest_parts` touches).
const PART_KINDS: &[&str] = &["video.", "audio.", "hls.", "live.", "live-"];

/// Reserve a row-namespaced remux slot via an atomic `.lease` sidecar.
pub(crate) fn reserve_remux_temp(
    staging: &Path,
    item_id: u64,
    ext: &str,
) -> Result<PathBuf, VideoError> {
    let taken = dir_file_names(staging);
    for n in 1..=9999u32 {
        let name = format!("final.{item_id}.{n}.{ext}");
        let partial = format!("{name}.part");
        if taken
            .iter()
            .any(|t| t == &name || t == &format!("{name}.lease") || t == &partial)
        {
            continue;
        }
        let lease = staging.join(format!("{name}.lease"));
        match std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&lease)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                if let Err(e) = file.write_all(b"grab-remux-lease-v1\n") {
                    let _ = std::fs::remove_file(&lease);
                    return Err(VideoError::staging(e.to_string()));
                }
                // The scan is only an optimization; don't claim a path if a
                // part appeared before the lease was created.
                if staging.join(&partial).exists() {
                    let _ = std::fs::remove_file(&lease);
                    continue;
                }
                return Ok(staging.join(name));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(VideoError::staging(e.to_string())),
        }
    }
    Err(VideoError::staging("no free remux slot"))
}

/// Drop the lease from `reserve_remux_temp` without blocking an async worker.
pub(crate) async fn release_remux_lease(temp: &Path) {
    let mut lease = temp.as_os_str().to_os_string();
    lease.push(".lease");
    let _ = tokio::fs::remove_file(PathBuf::from(lease)).await;
}

/// Suffix of `file_name` past a `<stem>.` prefix, if any. Pure.
fn strip_stem_suffix<'a>(file_name: &'a str, stem: &str) -> Option<&'a str> {
    file_name
        .strip_prefix(stem)
        .and_then(|r| r.strip_prefix('.'))
}

pub(crate) fn is_grab_part(file_name: &str, stem: &str) -> bool {
    let Some(remainder) = strip_stem_suffix(file_name, stem) else {
        return false;
    };
    // Standard kinds: video., audio., plus the legacy hls./live. names.
    if PART_KINDS.iter().any(|k| remainder.starts_with(k)) {
        return true;
    }
    // ID-namespaced live ({id}.live., e.g. "1.live.mp4.part") and item-scoped
    // HLS ({id}.hls., e.g. "1.hls.mp4").
    // The bare {id}. pattern is NOT checked here: it false-positives on user
    // files like Movie.2024.mp4. Pattern-based deletion of id-in-name files
    // is unsafe (no marker); the ID allocator only checks these patterns
    // conservatively.
    if let Some(dot_pos) = remainder.find('.') {
        let (id_part, rest) = remainder.split_at(dot_pos);
        if !id_part.is_empty()
            && id_part.chars().all(|c| c.is_ascii_digit())
            && (rest.starts_with(".live.") || rest.starts_with(".hls."))
        {
            return true;
        }
    }
    false
}

/// File names directly inside `dir`, preserving read errors for callers that
/// must not allocate identifiers from an incomplete directory snapshot.
/// A not-yet-created destination is equivalent to an empty directory.
pub(crate) fn try_dir_file_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    entries
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect()
}

/// Best-effort file listing for cleanup and display paths that can tolerate a
/// missing or unreadable directory.
pub(crate) fn dir_file_names(dir: &Path) -> Vec<String> {
    try_dir_file_names(dir).unwrap_or_default()
}

/// Reclaim this row's interrupted remuxes only. Remux temp files share the
/// destination directory with user data and other rows, so a global
/// `final.*.part` sweep could delete an active neighbor's output or a user file.
pub fn sweep_partial_remuxes(staging: &Path, item_id: u64) {
    let prefix = format!("final.{item_id}.");
    for name in dir_file_names(staging) {
        let Some(base) = name
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".part"))
        else {
            continue;
        };
        let Some((n, ext)) = base.split_once('.') else {
            continue;
        };
        if n.is_empty()
            || !n.bytes().all(|b| b.is_ascii_digit())
            || ext.is_empty()
            || ext.contains('.')
        {
            continue;
        }
        let lease_name = format!("{prefix}{n}.{ext}.lease");
        let lease = staging.join(&lease_name);
        // No matching lease means we have no positive evidence that the file
        // was Grab's remux scratch. Preserve it rather than guessing.
        if std::fs::symlink_metadata(&lease).is_ok_and(|m| m.file_type().is_file()) {
            let _ = std::fs::remove_file(staging.join(&name));
            let _ = std::fs::remove_file(lease);
        }
    }
}

/// Remove a leg's staging scratch, preserving completed recordings (do not delete the user's only copy).
/// Only touches this item's files; never the dest dir itself or other files.
///
/// Ownership comes from the manifest's `staging_name` (exact) and
/// `staging_prefix` (manifest-recorded prefix). `final.*` is always preserved.
pub fn sweep_staging_preserving_recordings(staging: &Path, item_id: u64) {
    // Manifest ownership is the SOLE destructive authority for staging files.
    // Delete exactly the files the manifest owns, except `final.*` (completed
    // recordings that may be the user's only copy).
    let Some(ownership) = manifest_ownership(staging, item_id) else {
        // No ownership recorded. A valid manifest is left alone (it is the
        // only proof of ownership); missing/corrupt sidecars are removed.
        if read_manifest(staging, item_id).is_none() {
            remove_manifest_files(staging, item_id);
        }
        return;
    };
    for name in owned_file_names(staging, &ownership) {
        // Preserve completed recordings: they may be the user's only copy.
        if name.starts_with("final.") {
            continue;
        }
        let path = staging.join(&name);
        // Basename only; never allow manifest data to escape staging.
        if path.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
    // Remove the manifest itself plus the item's single-use probe temps.
    remove_manifest_files(staging, item_id);
    // Never remove_dir: staging is the user's dest dir, not a dedicated subfolder.
}

/// Whether `stem` already hosts Grab part files or subtitle sidecars (intake treats it as taken).
pub(crate) fn stem_reserved_in(names: &[String], stem: &str) -> bool {
    if stem.is_empty() {
        return false;
    }
    names.iter().any(|n| is_grab_part(n, stem)) || stem_has_subtitle_sidecar(names, stem)
}

/// Whether `stem` hosts a subtitle sidecar for any offered language (kept out of `is_grab_part` so removal never sweeps sidecars).
fn stem_has_subtitle_sidecar(names: &[String], stem: &str) -> bool {
    if stem.is_empty() {
        return false;
    }
    names.iter().any(|n| {
        strip_stem_suffix(n, stem)
            .and_then(|suffix| {
                suffix
                    .strip_suffix(".srt")
                    .or_else(|| suffix.strip_suffix(&format!(".{FMP4_SUBTITLE_SIDECAR_EXTENSION}")))
            })
            .is_some_and(|lang| subtitle_content_languages().any(|l| l == lang))
    })
}

pub(crate) const FMP4_SUBTITLE_SIDECAR_EXTENSION: &str = "fmp4.mp4";

pub(crate) fn sidecar_path_for(output: &Path, lang: &str) -> PathBuf {
    sidecar_path_for_extension(output, lang, "srt")
}

/// Build a sidecar path for a subtitle format that must retain its source container.
pub(crate) fn sidecar_path_for_extension(output: &Path, lang: &str, extension: &str) -> PathBuf {
    let stem = output
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".to_string());
    output
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!("{stem}.{lang}.{extension}"))
}

/// Best-effort sidecar collection (never fails the download; never clobbers an existing file).
pub(crate) fn collect_sidecar(src: &Path, dest: &Path, lang: &str) {
    collect_sidecar_with_extension(src, dest, lang, "srt");
}

/// Collect a sidecar without converting its source container.
pub(crate) fn collect_sidecar_with_extension(src: &Path, dest: &Path, lang: &str, extension: &str) {
    if !src.exists() {
        return;
    }
    let dst = sidecar_path_for_extension(dest, lang, extension);
    // Never clobber a foreign sidecar that arrived mid-download; ours stays sweepable beside the part file.
    if let Err(e) = crate::file_names::rename_noreplace(src, &dst) {
        tracing::warn!(
            src = %src.display(),
            dst = %dst.display(),
            error = %e,
            "subtitle sidecar left beside the part file"
        );
    }
}

/// Stable identifier for a destination directory: FNV-1a 64 over the resolved
/// absolute path (canonical when it exists, lexical otherwise). Two
/// destinations that reuse an item id get distinct manifests, and a restart
/// that spells the same path differently — a symlinked Downloads dir, a
/// trailing slash, `.`/`..` segments — still finds the same one.
pub(crate) fn dest_key(dest: &Path) -> String {
    let normalized = std::fs::canonicalize(dest).unwrap_or_else(|_| lexical_absolute(dest));
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in normalized.to_string_lossy().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Absolute path with `.` dropped and `..` resolved lexically. No filesystem
/// access: the key must stay stable for a destination that does not exist yet.
fn lexical_absolute(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Persistent manifest location: `$XDG_STATE_HOME/grab/video/{id}-{key}.json`.
/// The key scopes it to one destination dir, so an id reused elsewhere never
/// adopts this row's parts.
pub(crate) fn manifest_path(dest_dir: &Path, item_id: u64) -> PathBuf {
    state_root()
        .join("video")
        .join(format!("{item_id}-{}.manifest.json", dest_key(dest_dir)))
}

/// Previous manifest names, all inside the destination dir: the canonical
/// pre-migration name first, then three older variants. They are never read;
/// the startup sweep deletes the files by name so the dest dir stops
/// collecting Grab bookkeeping.
fn legacy_manifest_paths(dest_dir: &Path, item_id: u64) -> [PathBuf; 4] {
    [
        dest_dir.join(format!(".{item_id}.manifest.json")),
        dest_dir.join(format!(".grab-{item_id}-manifest.json")),
        dest_dir.join(format!("grab-{item_id}-.manifest.json")),
        dest_dir.join(format!("grab-{item_id}-manifest.json")),
    ]
}

/// Ownership proof from a manifest: exact staging names and/or a recorded prefix.
/// Both are manifest-anchored (written by the runner), never inferred.
struct ManifestOwnership {
    /// Exact basenames: `staging_name` plus its `.part`/`.ytdl` sidecars.
    exact: Vec<String>,
    /// Prefix (e.g., `"My Video.4."`); any file in the dir starting with it
    /// (except `final.*`) is owned.
    prefix: Option<String>,
}

fn manifest_ownership(dest_dir: &Path, item_id: u64) -> Option<ManifestOwnership> {
    manifest_ownership_of(&read_manifest(dest_dir, item_id)?)
}

/// Ownership fields of one already-parsed manifest.
fn manifest_ownership_of(m: &VideoManifest) -> Option<ManifestOwnership> {
    let mut exact = Vec::new();
    if let Some(base) = &m.staging_name {
        exact.push(base.clone());
        exact.push(format!("{base}.part"));
        exact.push(format!("{base}.ytdl"));
    }
    // An empty or dot prefix would make the ownership sweep treat every
    // (dot)file in the destination as owned: it establishes nothing.
    let prefix = m
        .staging_prefix
        .clone()
        .filter(|p| !p.is_empty() && p != ".");
    if exact.is_empty() && prefix.is_none() {
        return None;
    }
    Some(ManifestOwnership { exact, prefix })
}

/// All owned basenames: exact names plus prefix matches (excluding `final.*`).
/// Confined to `dest_dir`; symlinks are not followed (only the dir's own
/// entries are considered).
fn owned_file_names(dest_dir: &Path, ownership: &ManifestOwnership) -> Vec<String> {
    let mut names = ownership.exact.clone();
    // Thumbnail sidecars from --embed-thumbnail derive from the recorded
    // staging names (same stem, image extension, optional .part): a
    // cancelled/failed attempt leaves them beside the part file, and the
    // unified prefix sweep does not cover split rows' exact-only records.
    let thumbnail_stems: Vec<String> = ownership
        .exact
        .iter()
        .filter(|name| !name.ends_with(".part") && !name.ends_with(".ytdl"))
        .filter_map(|name| name.rsplit_once('.').map(|(stem, _)| stem.to_string()))
        .collect();
    if !thumbnail_stems.is_empty()
        && let Ok(entries) = std::fs::read_dir(dest_dir)
    {
        for entry in entries.filter_map(|e| e.ok()) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let base = name
                .strip_suffix(".part")
                .or_else(|| name.strip_suffix(".ytdl"))
                .unwrap_or(&name);
            let is_thumbnail = thumbnail_stems.iter().any(|stem| {
                ["webp", "jpg", "jpeg", "png"].iter().any(|ext| {
                    base.strip_prefix(stem.as_str())
                        .is_some_and(|rest| rest == format!(".{ext}"))
                })
            });
            if is_thumbnail && !names.iter().any(|n| n == &name) {
                names.push(name);
            }
        }
    }
    if let (Some(prefix), Ok(entries)) = (&ownership.prefix, std::fs::read_dir(dest_dir)) {
        for entry in entries.filter_map(|e| e.ok()) {
            // Only regular files; never follow symlinks out of the dir.
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with(prefix.as_str())
                && !name.starts_with("final.")
                && !names.iter().any(|n| n == name)
            {
                names.push(name.to_string());
            }
        }
    }
    names
}

/// Delete the manifest sidecar files (canonical + legacy names), the item's
/// single-use probe JSONs, and the old dest-dir info JSONs. Every path here is
/// Grab-created bookkeeping, never user content.
fn remove_manifest_files(dest_dir: &Path, item_id: u64) {
    let _ = std::fs::remove_file(manifest_path(dest_dir, item_id));
    for path in legacy_manifest_paths(dest_dir, item_id) {
        let _ = std::fs::remove_file(path);
    }
    remove_private_temps(item_id);
    let _ = std::fs::remove_file(dest_dir.join(format!(".grab-info-{item_id}.json")));
    let _ = std::fs::remove_file(dest_dir.join(format!(".grab-live-{item_id}.json")));
}

/// Remove the item's single-use probe JSONs from the private scratch root.
pub(crate) fn remove_private_temps(item_id: u64) {
    let _ = std::fs::remove_file(info_json_path(item_id));
    let _ = std::fs::remove_file(live_info_json_path(item_id));
}

/// Delete exactly the files a manifest owns. The manifest's `staging_name`
/// and `staging_prefix` are the only proof of ownership.
///
/// A manifest that exists but records no ownership is left alone: it is the
/// only proof of ownership, and deleting it would make its files unreclaimable.
/// A missing or corrupt manifest still has its sidecar files removed (they are
/// ours), but nothing else is touched.
fn remove_manifest_owned_files(dest_dir: &Path, item_id: u64) {
    let Some(ownership) = manifest_ownership(dest_dir, item_id) else {
        // No ownership recorded. If a manifest file exists and is valid, leave
        // it alone. If it's missing/corrupt, remove the sidecars (ours).
        if read_manifest(dest_dir, item_id).is_none() {
            remove_manifest_files(dest_dir, item_id);
        }
        return;
    };
    remove_owned_files(dest_dir, &ownership);
    remove_manifest_files(dest_dir, item_id);
}

/// Delete exactly the files a manifest's ownership fields name.
fn remove_owned_files(dest_dir: &Path, ownership: &ManifestOwnership) {
    // Read owned names BEFORE deleting the manifest.
    let names = owned_file_names(dest_dir, ownership);
    for name in names {
        let path = dest_dir.join(&name);
        // Basename only; never allow manifest data to escape dest_dir.
        if path.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

/// Read the state-dir manifest for this destination. Manifest files left in
/// the destination dir by older versions are not read: the startup sweep
/// removes them (and their probe JSONs) by name.
pub(crate) fn read_manifest(dest_dir: &Path, item_id: u64) -> Option<VideoManifest> {
    let manifest = read_manifest_file(&manifest_path(dest_dir, item_id))?;
    // The filename carries only a hash of the destination: it is routing,
    // not authority. A recorded destination must match this destination
    // exactly; legacy manifests without one still load because the file
    // itself is ownership-gated (current uid, tightened 0600) inside the
    // private state root — a hash collision can only ever adopt this
    // user's own manifest, never a planted one.
    match &manifest.dest_dir {
        Some(recorded) if !same_destination(recorded, dest_dir) => None,
        _ => Some(manifest),
    }
}

fn same_destination(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Parse one manifest file. Corrupt or unreadable sidecars read as absent.
fn read_manifest_file(path: &Path) -> Option<VideoManifest> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.uid() != crate::download_net::current_uid() {
            return None;
        }
        crate::bounded_file::tighten_owned_file_mode(&file, &metadata, true).ok()?;
    }
    let mut text = String::new();
    use std::io::Read as _;
    file.read_to_string(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).map(|m| m.len()).ok()
}

/// Write `bytes` to `path` with owner-only permissions (0600), without
/// blocking the async executor.
///
/// The manifests and probe info-JSON temp files can hold signed media URLs
/// and request headers, so they must not be world-readable. The bytes go to a
/// sibling temp first and are renamed into place: an interrupted write leaves
/// the previous file intact. `mode(0o600)` only applies at creation, so the
/// temp is removed first (previous crash debris) and opened with `create_new`:
/// the state dir can sit below a shared folder, and anything planted at the
/// temp path — a symlink, most importantly — must fail the open, not be
/// followed or truncated. Flushes before renaming: `write_all` only queues
/// into tokio's buffer, and a reader right after must see the whole thing.
#[cfg(unix)]
pub(crate) async fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let owned_path = path.to_path_buf();
    let owned_bytes = bytes.to_vec();
    // The write itself is dirfd-bound and synchronous; keep it off the
    // executor threads.
    let joined = tokio::task::spawn_blocking(move || {
        write_private_blocking(parent.as_deref(), &owned_path, &owned_bytes)
    })
    .await;
    match joined {
        Ok(result) => result,
        Err(error) => Err(std::io::Error::other(format!(
            "private file write task failed: {error}"
        ))),
    }
}

/// Dirfd-bound body of [`write_private`]: the parent is opened
/// `O_NOFOLLOW|O_DIRECTORY`, verified (real directory, current uid) and
/// `fchmod`ed to 0700 on the descriptor, and the temp create/write/rename
/// all happen relative to that descriptor — a parent component swapped
/// after the pathname checks cannot redirect the write.
#[cfg(unix)]
fn write_private_blocking(parent: Option<&Path>, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;

    let dir_fd = match parent {
        Some(parent) => {
            ensure_private_dir(parent)?;
            open_private_dir_fd(parent)?
        }
        // A bare filename has no directory to bind to; refuse instead of
        // opening (and fchmodding) the process working directory.
        None => {
            return Err(std::io::Error::other(
                "private file path has no parent directory",
            ));
        }
    };
    let temp = private_temp_path(path);
    let (Some(tmp_os), Some(name_os)) = (temp.file_name(), path.file_name()) else {
        return Err(std::io::Error::other("private file path has no file name"));
    };
    let (Ok(tmp_c), Ok(name_c)) = (
        std::ffi::CString::new(tmp_os.as_bytes()),
        std::ffi::CString::new(name_os.as_bytes()),
    ) else {
        return Err(std::io::Error::other(
            "private file name contains a NUL byte",
        ));
    };
    // Crash debris at the temp name goes first; the exclusive create below
    // still refuses anything that appears afterwards.
    let _ = rustix::fs::unlinkat(&dir_fd, &tmp_c, rustix::fs::AtFlags::empty());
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
    let mut file = std::fs::File::from(fd);
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    rustix::fs::renameat(&dir_fd, &tmp_c, &dir_fd, &name_c)?;
    let _ = rustix::fs::fsync(&dir_fd);
    Ok(())
}

/// Open a private directory as a descriptor and verify/tighten it on the
/// descriptor itself: real directory, current-uid owned, 0700.
#[cfg(unix)]
fn open_private_dir_fd(parent: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    let fd = crate::dir_fd::open_dir_nofollow(parent)?;
    let stat = rustix::fs::fstat(&fd)?;
    if !rustix::fs::FileType::from_raw_mode(stat.st_mode).is_dir()
        || stat.st_uid != crate::download_net::current_uid()
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bookkeeping directory is not owned by the current user",
        ));
    }
    if stat.st_mode & 0o777 != 0o700 {
        rustix::fs::fchmod(&fd, rustix::fs::Mode::from_raw_mode(0o700))?;
    }
    Ok(fd)
}

/// Sibling path for an atomic write, e.g. `info-1.json.tmp`.
fn private_temp_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Open `path` exclusively for writing with owner-only permissions: if
/// anything — a regular file, a symlink — is present, the open fails instead
/// of truncating it or following it. Split out so tests can pin the
/// exclusive open directly; `write_private`'s remove→open gap is closed by
/// it.
#[cfg(all(test, unix))]
async fn open_new_private(path: &Path) -> std::io::Result<tokio::fs::File> {
    tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
}

/// Non-Unix fallback: no permission bits to set, but the same exclusive
/// temp-then-rename shape as Unix (never truncate or follow a symlink at
/// the target path).
#[cfg(not(unix))]
pub(crate) async fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    let temp = private_temp_path(path);
    let _ = tokio::fs::remove_file(&temp).await;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&temp, path).await
}

/// Allocated bytes on disk (`None` off-Unix: callers treat that as dense).
#[cfg(unix)]
fn allocated_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path).map(|m| m.blocks() * 512).ok()
}

#[cfg(not(unix))]
fn allocated_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Whether a part file is a sparse shell (full apparent size, almost nothing on disk): never adopt it.
pub(crate) fn is_sparse_shell(path: &Path) -> bool {
    match (file_len(path), allocated_bytes(path)) {
        (Some(len), Some(allocated)) => len > 0 && allocated < len,
        _ => false,
    }
}

/// Upper bound for a sane unified temp: planned total + 10% estimate wobble + 8 MiB post-merge overhead. Pure.
pub(crate) fn unified_temp_limit(total: u64) -> u64 {
    total
        .saturating_add(total / 10)
        .saturating_add(8 * 1024 * 1024)
}

/// What the next attempt should do, decided from the sidecar and disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResumePlan {
    /// Finished file already in place (adopt it).
    Finished,
    /// Temp incomplete or absent: re-spawn and let yt-dlp resume its own `.part` shell.
    Resume,
    /// (Re)download everything, wiping staging first.
    Fresh,
}

/// Inputs for [`resume_plan`], bundled so the signature stays small.
pub(crate) struct ResumeQuery<'a> {
    pub manifest: Option<&'a VideoManifest>,
    pub dest: &'a Path,
    pub staging: &'a Path,
    /// This attempt's staging ownership prefix (`{stem}.{item_id}.`), used when
    /// the manifest predates `staging_prefix`.
    pub staging_prefix: &'a str,
    pub page_url: &'a str,
    pub quality: &'a str,
    pub video: Option<(&'a str, &'a str)>,
    pub audio: (&'a str, &'a str),
    /// Freshly selected combined total (`None` = unknown: oversize undetectable, bytes reusable).
    pub total: Option<u64>,
}

pub(crate) fn resume_plan(q: &ResumeQuery) -> ResumePlan {
    let Some(m) = q.manifest else {
        return ResumePlan::Fresh;
    };
    if !m.matches(q.page_url, q.quality, q.video, q.audio) {
        return ResumePlan::Fresh;
    }
    if let Some(final_bytes) = m.final_bytes
        && std::fs::symlink_metadata(q.dest)
            .is_ok_and(|metadata| metadata.file_type().is_file() && metadata.len() == final_bytes)
    {
        return ResumePlan::Finished;
    }
    // Oversize temps and sparse shells wipe and restart; anything else lets yt-dlp resume or download fresh.
    // Scope the scan to this attempt's prefix: staging is the user's destination dir.
    let prefix = m.staging_prefix.as_deref().unwrap_or(q.staging_prefix);
    if let Some(temp) = discover_unified_output(q.staging, prefix, None) {
        let len = file_len(&temp);
        if q.total
            .is_some_and(|t| len.is_some_and(|n| n > unified_temp_limit(t)))
            || is_sparse_shell(&temp)
        {
            return ResumePlan::Fresh;
        }
    }
    ResumePlan::Resume
}
/// Whether a staging filename may be the unified download's claimed output (never fragments, `.part` shells, sidecars, or metadata).
/// The template is `{stem}.{id}.%(ext)s`, so the output is a media file; the
/// staging dir is the dest dir itself, so non-media files (photos, documents)
/// must never be claimed.
pub(crate) fn unified_candidate(file_name: &str) -> bool {
    let ext = Path::new(file_name).extension().and_then(|e| e.to_str());
    // Media containers yt-dlp can produce. Anything else (jpg, webp, json,
    // srt, part shells, temp files) is never the claimed output.
    const UNIFIED_MEDIA_EXTS: &[&str] = &[
        "mp4", "webm", "mkv", "mka", "ts", "m4a", "mp3", "ogg", "wav", "flac", "opus", "avi",
        "mov", "m4v", "aac", "weba", "flv", "f4v", "ogv", "wmv", "3gp", "3g2",
    ];
    ext.is_some_and(|e| UNIFIED_MEDIA_EXTS.iter().any(|m| m.eq_ignore_ascii_case(e)))
        && !file_name.starts_with('.')
        && !is_ytdlp_fragment(file_name)
}

/// yt-dlp's own merge temp names (`<stem>.f<id>.<ext>`): never the claimed output. Pure.
pub(crate) fn is_ytdlp_fragment(file_name: &str) -> bool {
    let Some(dot_f) = file_name.find(".f") else {
        return false;
    };
    let after_f = &file_name[dot_f + 2..];
    let digits = after_f.len()
        - after_f
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    digits > 0 && after_f[digits..].starts_with('.')
}

/// Whether `file_name` is a media output this attempt owns: the staging prefix
/// is the ownership proof (staging is the user's destination directory).
fn owned_unified_candidate(file_name: &str, staging_prefix: &str) -> bool {
    file_name.starts_with(staging_prefix) && unified_candidate(file_name)
}

/// Locate the unified download's output in staging: `after_move` print when
/// trustworthy, else the largest media file under this attempt's
/// `staging_prefix`. Staging is the user's destination directory, so the
/// prefix is the ownership proof: a media file without it is never claimed.
pub(crate) fn discover_unified_output(
    staging: &Path,
    staging_prefix: &str,
    after_move: Option<&str>,
) -> Option<PathBuf> {
    if let Some(path) = after_move
        // Inspect the supplied path before canonicalize: canonicalize follows
        // symlinks, which would otherwise turn a planted link into a regular
        // file candidate.
        && let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_file()
        && let Ok(canonical_staging) = std::fs::canonicalize(staging)
        && let Ok(canonical) = std::fs::canonicalize(path)
        // after_move must identify a direct child produced by this attempt,
        // not a nested file that happens to carry the expected prefix.
        && canonical.parent() == Some(canonical_staging.as_path())
        && let Some(name) = canonical.file_name().and_then(|n| n.to_str())
        && owned_unified_candidate(name, staging_prefix)
    {
        return Some(canonical);
    }
    std::fs::read_dir(staging)
        .ok()?
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            if !metadata.file_type().is_file() {
                return None;
            }
            let name = path.file_name()?.to_str()?;
            owned_unified_candidate(name, staging_prefix).then_some((path, metadata.len()))
        })
        .max_by_key(|(_, size)| *size)
        .map(|(path, _)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Unique scratch dir per test (never a shared staging parent).
    fn unique_dir(tag: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::SeqCst);
        // Nanos timestamp: the counter resets and PIDs recycle across runs,
        // so neither alone guarantees uniqueness if a previous run left its dir behind.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "grab-staging-{tag}-{}-{n}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn caption_temp_workspace_is_private_and_normal_cleanup_removes_only_owned_files() {
        let dest = unique_dir("caption-temp-clean");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let workspace = create_caption_temp_dir(&dest, 8_000_031).expect("caption temp workspace");
        std::fs::write(workspace.join(CAPTION_TEMP_FILE), b"partial").expect("partial caption");
        let user_lookalike = dest.join(".grab-caption-91-0.part");
        std::fs::write(&user_lookalike, b"user data").expect("legacy lookalike");
        assert!(workspace.join(CAPTION_TEMP_OWNER).is_file());

        clean_caption_temp_dir(&dest, &workspace, 8_000_031);

        assert!(!workspace.exists(), "owner-marked workspace is removed");
        assert_eq!(std::fs::read(user_lookalike).unwrap(), b"user data");
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn caption_temp_startup_sweep_reclaims_dead_owner_dirs_and_preserves_live_or_unowned() {
        let dest = unique_dir("caption-temp-sweep");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let current = create_caption_temp_dir(&dest, 8_000_032).expect("workspace to mark dead");
        let (_, _, dead_sequence) =
            parse_caption_temp_dir_name(current.file_name().unwrap().to_str().unwrap()).unwrap();
        let dead_pid = 2_000_000_000;
        let dead = dest.join(caption_temp_dir_name(8_000_032, dead_pid, dead_sequence));
        std::fs::rename(&current, &dead).expect("mark the workspace as owned by a dead pid");
        let canonical_dest = std::fs::canonicalize(&dest).unwrap();
        let pid_namespace = current_pid_namespace().unwrap_or_else(|| "unknown".to_string());
        std::fs::write(
            dead.join(CAPTION_TEMP_OWNER),
            caption_temp_owner_contents(
                8_000_032,
                dead_pid,
                dead_sequence,
                &pid_namespace,
                &canonical_dest,
            ),
        )
        .expect("rewrite the owner marker");
        std::fs::write(dead.join(CAPTION_TEMP_FILE), b"partial").expect("partial file");
        let live = create_caption_temp_dir(&dest, 8_000_033).expect("live workspace");
        std::fs::write(live.join(CAPTION_TEMP_FILE), b"partial").expect("partial file");
        let unknown = create_caption_temp_dir(&dest, 8_000_034).expect("unknown workspace");
        std::fs::write(unknown.join("user-file"), b"preserve").expect("unknown child");
        let unowned = dest.join(format!("{CAPTION_TEMP_PREFIX}8000035-999999999-1"));
        std::fs::create_dir(&unowned).expect("unowned lookalike directory");
        std::fs::write(unowned.join(CAPTION_TEMP_FILE), b"preserve").expect("unowned file");

        sweep_caption_temp_dirs_with(&dest, Some(&pid_namespace), |pid| pid == std::process::id());

        assert!(!dead.exists(), "dead process workspace is reclaimed");
        assert!(live.exists(), "live process workspace is preserved");
        assert!(unknown.exists(), "unexpected child prevents cleanup");
        assert!(unowned.exists(), "missing owner marker prevents cleanup");
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn caption_temp_sweep_preserves_workspaces_from_another_pid_namespace() {
        let dest = unique_dir("caption-temp-other-namespace");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let workspace =
            create_caption_temp_dir(&dest, 8_000_036).expect("create foreign-namespace workspace");
        std::fs::write(workspace.join(CAPTION_TEMP_FILE), b"partial")
            .expect("write partial caption");
        let (_, pid, sequence) =
            parse_caption_temp_dir_name(workspace.file_name().unwrap().to_str().unwrap())
                .expect("workspace identity");
        let canonical_dest = std::fs::canonicalize(&dest).expect("canonical destination");
        std::fs::write(
            workspace.join(CAPTION_TEMP_OWNER),
            caption_temp_owner_contents(
                8_000_036,
                pid,
                sequence,
                "pid:[different-namespace]",
                &canonical_dest,
            ),
        )
        .expect("write foreign namespace marker");

        sweep_caption_temp_dirs_with(&dest, Some("pid:[current-namespace]"), |_| false);

        assert!(
            workspace.exists(),
            "a workspace from another PID namespace must not be reclaimed"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_sweep_preserves_dash_merge_dir_while_a_child_process_group_survives() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::CommandExt as _;
        use std::process::Stdio;

        let root = ensure_dash_merge_temp_root().expect("create private merge root");
        let mut command = std::process::Command::new("sh");
        command
            .args(["-c", "sleep 30 & exit 0"])
            .process_group(0)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = command.spawn().expect("spawn process-group leader");
        let pgid = child.id();
        child.wait().expect("reap process-group leader");
        assert!(
            crate::video_spawn::process_group_has_live_members(pgid as libc::pid_t),
            "the background descendant must outlive its process-group leader"
        );

        let sequence = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        let directory = root.join(format!(".grab-dash-merge-{pgid}-{sequence}"));
        std::fs::create_dir(&directory).expect("create merge scratch");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
            .expect("make scratch private");
        std::fs::write(directory.join("merged.tmp"), b"partial merge").expect("write merge output");

        sweep_stale_dash_merge_directories(&root);
        assert!(
            directory.exists(),
            "a surviving descendant keeps its leader's merge scratch"
        );

        // SAFETY: pgid is the process group created by this test.
        let signal_result = unsafe { libc::kill(-(pgid as i32), libc::SIGKILL) };
        assert_eq!(signal_result, 0, "terminate the test process group");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::video_spawn::process_group_has_live_members(pgid as libc::pid_t)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        sweep_stale_dash_merge_directories(&root);
        assert!(
            !directory.exists(),
            "merge scratch is reclaimed once the surviving group exits"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn startup_sweep_reclaims_only_private_dash_merge_dirs_from_dead_pids() {
        use std::os::unix::fs::PermissionsExt as _;

        let dest = ensure_dash_merge_temp_root().expect("create private merge root");
        let stale = dest.join(format!(".grab-dash-merge-{}-7", u32::MAX));
        std::fs::create_dir(&stale).expect("create stale merge directory");
        std::fs::write(stale.join("merged.tmp"), b"partial merge").expect("write stale output");
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o700))
            .expect("make private merge directory");

        let active = dest.join(format!(".grab-dash-merge-{}-8", std::process::id()));
        std::fs::create_dir(&active).expect("create active merge directory");
        std::fs::write(active.join("merged.tmp"), b"active merge").expect("write active output");
        std::fs::set_permissions(&active, std::fs::Permissions::from_mode(0o700))
            .expect("make active merge directory private");

        let unexpected = dest.join(format!(".grab-dash-merge-{}-9", u32::MAX));
        std::fs::create_dir(&unexpected).expect("create unexpected merge directory");
        std::fs::write(unexpected.join("keep.txt"), b"user file").expect("write unexpected file");
        std::fs::set_permissions(&unexpected, std::fs::Permissions::from_mode(0o700))
            .expect("make unexpected directory private");

        sweep_state_staging(&std::collections::HashSet::new());

        assert!(!stale.exists(), "dead process workspace is reclaimed");
        assert!(active.exists(), "live process workspace is preserved");
        assert!(
            unexpected.join("keep.txt").exists(),
            "unknown contents are preserved"
        );
        let _ = std::fs::remove_dir_all(&active);
        let _ = std::fs::remove_dir_all(&unexpected);
    }
    #[test]
    #[cfg(unix)]
    fn fifo_owner_marker_does_not_block_ownership_check() {
        let dest = unique_dir("fifo-owner-marker");
        let legacy = dest.join(".grab-manifest-77");
        std::fs::create_dir_all(&legacy).unwrap();
        let marker = legacy.join(".grab-manifest-owner");
        let status = std::process::Command::new("mkfifo")
            .arg(&marker)
            .status()
            .expect("mkfifo available");
        assert!(status.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let (dest_c, legacy_c) = (dest.clone(), legacy.clone());
        std::thread::spawn(move || {
            let _ = tx.send(legacy_manifest_staging_is_owned(&dest_c, 77, &legacy_c));
        });
        let owned = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("ownership check must not block reading a FIFO marker");
        assert!(!owned);
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn native_manifest_staging_is_private_and_owned_cleanup_is_exact() {
        let dest = unique_dir("native-manifest-owned");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let id = 8_000_021;
        let stage = ensure_manifest_staging_dir(&dest, id).expect("private manifest staging");
        let marker = stage.join(".grab-manifest-owner");
        assert!(marker.is_file());
        assert!(
            stage.starts_with(manifest_staging_root()),
            "bulk manifest resources belong under the app's XDG state directory"
        );
        assert!(
            !stage.starts_with(&dest),
            "download directories must contain no native staging directory"
        );
        std::fs::write(stage.join("video-segment.bin"), b"segment").expect("staged segment");

        clean_manifest_staging_files(&dest, id);
        assert!(!stage.exists(), "only the marker-owned stage is removed");
        assert!(
            dest.is_dir(),
            "the user's destination directory is preserved"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn startup_sweep_keeps_live_manifest_staging_and_reclaims_orphans() {
        let dest = unique_dir("native-manifest-sweep");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let live_id = 8_000_023;
        let orphan_id = 8_000_024;
        let live = ensure_manifest_staging_dir(&dest, live_id).expect("live stage");
        let orphan = ensure_manifest_staging_dir(&dest, orphan_id).expect("orphan stage");
        std::fs::write(live.join("segment.bin"), b"live").expect("live resource");
        std::fs::write(orphan.join("segment.bin"), b"orphan").expect("orphan resource");

        let keep =
            std::collections::HashSet::from([(dest.to_string_lossy().into_owned(), live_id)]);
        sweep_state_staging(&keep);

        assert!(
            live.join("segment.bin").is_file(),
            "queued row keeps its state-dir stage"
        );
        assert!(
            !orphan.exists(),
            "unreferenced marker-owned state-dir stage is reclaimed"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn legacy_native_manifest_stage_is_moved_out_of_the_download_directory() {
        let dest = unique_dir("native-manifest-legacy-migration");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let id = 8_000_025;
        let legacy = dest.join(format!(".grab-manifest-{id}"));
        create_private_dir(&legacy).expect("legacy stage directory");
        std::fs::write(
            legacy.join(".grab-manifest-owner"),
            format!("grab-manifest-v1\n{id}\n{}", dest.display()),
        )
        .expect("legacy owner marker");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                legacy.join(".grab-manifest-owner"),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("legacy marker mode");
        }
        std::fs::create_dir(legacy.join("video")).expect("legacy video directory");
        std::fs::write(legacy.join("video/segment.bin"), b"resume me").expect("legacy segment");

        let migrated =
            ensure_manifest_staging_dir(&dest, id).expect("migrate legacy resumable parts");

        assert!(!legacy.exists(), "old destination-side stage is removed");
        assert!(migrated.starts_with(manifest_staging_root()));
        assert!(!migrated.starts_with(&dest));
        assert_eq!(
            std::fs::read(migrated.join("video/segment.bin")).expect("migrated segment"),
            b"resume me"
        );
        clean_manifest_staging_files(&dest, id);
        assert!(!migrated.exists(), "new state-dir stage is owner-cleaned");
        let _ = std::fs::remove_dir_all(&dest);
    }

    #[test]
    fn legacy_stage_copy_rejects_symlinks_and_preserves_source() {
        let source = unique_dir("legacy-stage-copy-source");
        let target = unique_dir("legacy-stage-copy-target");
        std::fs::create_dir_all(&source).expect("legacy source");
        std::fs::create_dir_all(&target).expect("state target");
        std::fs::write(source.join(".grab-manifest-owner"), b"legacy marker")
            .expect("legacy marker");
        std::fs::write(source.join("segment.bin"), b"segment").expect("legacy segment");
        copy_manifest_staging_contents(&source, &target).expect("copy regular staging files");
        assert_eq!(
            std::fs::read(target.join("segment.bin")).expect("copied segment"),
            b"segment"
        );
        assert!(!target.join(".grab-manifest-owner").exists());

        #[cfg(unix)]
        {
            let symlink_source = unique_dir("legacy-stage-symlink-source");
            let symlink_target = unique_dir("legacy-stage-symlink-target");
            std::fs::create_dir_all(&symlink_source).expect("symlink source");
            std::fs::create_dir_all(&symlink_target).expect("symlink target");
            let victim = symlink_source.join("victim");
            std::fs::write(&victim, b"keep").expect("symlink victim");
            std::os::unix::fs::symlink(&victim, symlink_source.join("unsafe-link"))
                .expect("symlink source file");
            assert!(
                copy_manifest_staging_contents(&symlink_source, &symlink_target).is_err(),
                "symbolic links are not migrated"
            );
            assert_eq!(std::fs::read(victim).expect("victim remains"), b"keep");
            let _ = std::fs::remove_dir_all(symlink_source);
            let _ = std::fs::remove_dir_all(symlink_target);
        }
        let _ = std::fs::remove_dir_all(source);
        let _ = std::fs::remove_dir_all(target);
    }

    #[test]
    fn native_manifest_cleanup_preserves_unmarked_user_directory() {
        let dest = unique_dir("native-manifest-unmarked");
        std::fs::create_dir_all(&dest).expect("destination directory");
        let id = 8_000_022;
        let stage = dest.join(format!(".grab-manifest-{id}"));
        std::fs::create_dir(&stage).expect("user directory");
        let user_file = stage.join("notes.txt");
        std::fs::write(&user_file, b"user data").expect("user file");

        assert!(
            ensure_manifest_staging_dir(&dest, id).is_err(),
            "an existing unmarked directory must not be adopted"
        );
        clean_manifest_staging_files(&dest, id);
        assert_eq!(
            std::fs::read(&user_file).expect("user data remains"),
            b"user data"
        );
        let _ = std::fs::remove_dir_all(&dest);
    }

    fn test_manifest(staging_name: &str, dest_dir: Option<PathBuf>) -> VideoManifest {
        VideoManifest {
            page_url: "https://example.com".to_string(),
            quality: "1080p".to_string(),
            video_format_id: None,
            video_ext: "mp4".to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: Some(staging_name.to_string()),
            staging_prefix: None,
            dest_dir,
        }
    }

    fn write_state_manifest(dir: &Path, id: u64, manifest: &VideoManifest) {
        let path = manifest_path(dir, id);
        ensure_private_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string(manifest).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn ensure_private_dir_tightens_loose_existing_dir() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = unique_dir("private-dir-mode");
        let dir = root.join("loose");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "a pre-existing loose dir is tightened to owner-only"
        );
        // Foreign-owned dirs cannot be simulated portably; the uid check
        // mirrors the caption/DASH-merge siblings.
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn manifest_ownership_rejects_empty_staging_prefix() {
        let mut manifest = test_manifest("video.1.mp4", None);
        manifest.staging_name = None;
        manifest.staging_prefix = Some(String::new());
        assert!(
            manifest_ownership_of(&manifest).is_none(),
            "empty prefix owns nothing"
        );
        manifest.staging_prefix = Some(".".to_string());
        assert!(
            manifest_ownership_of(&manifest).is_none(),
            "dot prefix owns nothing"
        );
        manifest.staging_prefix = Some("video.1.".to_string());
        assert!(
            manifest_ownership_of(&manifest).is_some(),
            "a real prefix still establishes ownership"
        );
    }

    #[test]
    fn read_manifest_rejects_manifest_recorded_for_another_destination() {
        let root = unique_dir("manifest-dest-mismatch");
        let dest = root.join("a");
        let other = root.join("b");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        let foreign = test_manifest("video.1.mp4", Some(other.clone()));
        write_state_manifest(&dest, 41, &foreign);
        assert!(
            read_manifest(&dest, 41).is_none(),
            "a manifest recorded for another destination must not be adopted"
        );

        let own = test_manifest("video.1.mp4", Some(dest.clone()));
        write_state_manifest(&dest, 42, &own);
        assert!(
            read_manifest(&dest, 42).is_some(),
            "a manifest recorded for this destination still loads"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn read_manifest_tightens_loose_owned_manifest_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = unique_dir("manifest-loose-file");
        let dest = root.join("a");
        std::fs::create_dir_all(&dest).unwrap();
        let own = test_manifest("video.1.mp4", Some(dest.clone()));
        write_state_manifest(&dest, 43, &own);
        let path = manifest_path(&dest, 43);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            read_manifest(&dest, 43).is_some(),
            "a loose but owned manifest loads (legacy installs)"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "the owned loose manifest is tightened to owner-only on read"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn read_manifest_accepts_legacy_manifest_without_recorded_destination() {
        // Legacy manifests predate the recorded destination; they load
        // only through the ownership-gated reader (uid-verified file in
        // the private state root), so the filename hash is routing, not
        // trust — a planted record cannot pass the ownership gate.
        use std::os::unix::fs::PermissionsExt as _;
        let root = unique_dir("manifest-no-dest");
        let dest = root.join("a");
        std::fs::create_dir_all(&dest).unwrap();
        let legacy = test_manifest("video.1.mp4", None);
        write_state_manifest(&dest, 44, &legacy);
        std::fs::set_permissions(
            manifest_path(&dest, 44),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(
            read_manifest(&dest, 44).is_some(),
            "a legacy manifest without a recorded destination still loads when ownership-checked"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn loose_owned_staging_dirs_are_owned() {
        // Ownership (current uid) is the adoption gate; loose modes on
        // owned legacy dirs are tightened by migration/creation paths,
        // while foreign-owned records are refused by the uid check.
        let root = unique_dir("staging-loose-owned");
        let dest = root.join("dest");
        let legacy = dest.join(".grab-manifest-45");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(
            legacy.join(".grab-manifest-owner"),
            format!("grab-manifest-v1\n45\n{}", dest.display()),
        )
        .unwrap();
        assert!(
            legacy_manifest_staging_is_owned(&dest, 45, &legacy),
            "a loose but owned legacy staging dir is owned"
        );

        let state_root = root.join("state");
        let stage = state_root.join("stage");
        std::fs::create_dir_all(&stage).unwrap();
        std::fs::write(
            stage.join(".grab-manifest-owner"),
            manifest_staging_owner_v2(46, &dest_key(&dest), &dest),
        )
        .unwrap();
        assert!(
            manifest_staging_is_owned(&stage, &state_root, 46, &dest_key(&dest), Some(&dest)),
            "a loose but owned manifest staging dir is owned"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Regression: info-JSON temp files must be owner-only (0600), even
    /// when a wider-mode file from a crashed run is already in place.
    #[tokio::test]
    #[cfg(unix)]
    async fn write_private_sets_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = unique_dir("write-private");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".grab-info-1.json");
        // Crash debris with 0644 permissions must not keep its mode.
        std::fs::write(&path, b"stale").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_private(&path, b"{\"signed\":\"url\"}").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"signed\":\"url\"}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "info-JSON temp file must be owner-only");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A bare filename has no parent directory to bind the write to;
    /// `write_private_blocking(None, ..)` must fail closed instead of
    /// opening and `fchmod`ing the process working directory.
    #[cfg(unix)]
    #[test]
    fn write_private_without_parent_directory_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let bare = Path::new("grab-write-private-no-parent.json");
        let cwd = Path::new(".");
        let cwd_mode = std::fs::metadata(cwd)
            .expect("inspect cwd")
            .permissions()
            .mode()
            & 0o777;
        let result = write_private_blocking(None, bare, b"{}");
        // Pre-fix the call writes the bare file and chmods the cwd;
        // undo both so the regression assertion leaves no trace.
        let _ = std::fs::remove_file(bare);
        let _ = std::fs::set_permissions(cwd, std::fs::Permissions::from_mode(cwd_mode));
        assert!(
            result.is_err(),
            "a parentless private write must fail instead of binding to \".\""
        );
    }

    /// A symlink planted at the temp-file path must never be followed: the
    /// write replaces the link itself, and the file it pointed at is left
    /// untouched. The exclusive open itself is pinned by
    /// `open_new_private_refuses_existing_paths`.
    #[tokio::test]
    #[cfg(unix)]
    async fn write_private_never_follows_a_symlink() {
        let dir = unique_dir("write-private-symlink");
        std::fs::create_dir_all(&dir).unwrap();
        let victim = dir.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let path = dir.join(".grab-info-2.json");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        write_private(&path, b"{\"signed\":\"url\"}").await.unwrap();
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"keep",
            "symlink target must stay untouched"
        );
        let meta = std::fs::symlink_metadata(&path).unwrap();
        assert!(!meta.file_type().is_symlink(), "path must be a fresh file");
        assert_eq!(std::fs::read(&path).unwrap(), b"{\"signed\":\"url\"}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Pins the exclusive open itself: an entry already at the path — a
    /// regular file or a symlink — must fail the open (`AlreadyExists`), not
    /// be truncated or followed. This is the check that fails if
    /// `create_new` is ever watered down; the remove→open race window itself
    /// is not deterministic from a test.
    #[tokio::test]
    #[cfg(unix)]
    async fn open_new_private_refuses_existing_paths() {
        let dir = unique_dir("open-new-private");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("exists");
        std::fs::write(&file, b"old").unwrap();
        let err = open_new_private(&file).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            b"old",
            "existing bytes stay untouched"
        );
        // A symlink fails the same way; its target is never opened.
        let victim = dir.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(open_new_private(&link).await.is_err());
        assert_eq!(
            std::fs::read(&victim).unwrap(),
            b"keep",
            "symlink target stays untouched"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn success_path_leaves_no_bookkeeping_in_the_dest_dir() {
        // The runner's success tail: sweep the item's manifest-owned files and
        // its state-dir manifest. The dest dir itself is never removed.
        let staging = unique_dir("success-root");
        std::fs::create_dir_all(&staging).unwrap();
        let manifest = test_manifest("Title.42.mp4", Some(staging.clone()));
        std::fs::write(
            manifest_path(&staging, 42),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                manifest_path(&staging, 42),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        std::fs::write(staging.join("Title.42.mp4.part"), b"scratch").unwrap();
        std::fs::write(staging.join("unrelated.txt"), b"keep").unwrap();
        sweep_staging_preserving_recordings(&staging, 42);
        assert!(
            !staging.join("Title.42.mp4.part").exists(),
            "item staging file is swept on success"
        );
        assert!(
            read_manifest(&staging, 42).is_none(),
            "state-dir manifest is swept on success"
        );
        assert!(staging.exists(), "dest dir is never removed");
        assert!(
            staging.join("unrelated.txt").exists(),
            "unrelated files are never touched"
        );
        let json: Vec<String> = dir_file_names(&staging)
            .into_iter()
            .filter(|n| n.ends_with(".json"))
            .collect();
        assert!(json.is_empty(), "JSON left in the dest dir: {json:?}");
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn success_path_keeps_root_while_recording_remains() {
        // `final.*` preservation: the recording stays, manifest-owned scratch is swept.
        // The dest dir itself is never removed.
        let staging = unique_dir("success-keep");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::write(staging.join("final.recording.mp4"), b"only copy").unwrap();
        // Create manifest owning the staging file.
        let manifest = VideoManifest {
            page_url: "https://example.com".to_string(),
            quality: "1080p".to_string(),
            video_format_id: None,
            video_ext: "mp4".to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: Some("Title.44.mp4".to_string()),
            staging_prefix: None,
            dest_dir: None,
        };
        write_state_manifest(&staging, 44, &manifest);
        std::fs::write(staging.join("Title.44.mp4.part"), b"scratch").unwrap();
        sweep_staging_preserving_recordings(&staging, 44);
        assert!(
            staging.join("final.recording.mp4").exists(),
            "completed recording is preserved"
        );
        assert!(
            !staging.join("Title.44.mp4.part").exists(),
            "scratch is swept around the recording"
        );
        assert!(staging.exists(), "dest dir is never removed");
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn sweep_preserving_recordings_rejects_non_staging_files() {
        // Critical: files without manifests must survive the sweep.
        // Under manifest-only cleanup, only manifest-owned files are deleted.
        let staging = unique_dir("allowlist-reject");
        std::fs::create_dir_all(&staging).unwrap();
        // Legacy manifest (must be deleted - it's a manifest file)
        std::fs::write(staging.join("grab-42-.manifest.json"), b"{}").unwrap();
        // Part file WITHOUT manifest (must survive - no proof of ownership)
        std::fs::write(staging.join("grab-42-video.f137.mp4.part"), b"part").unwrap();
        // User files (must survive)
        std::fs::write(staging.join("grab-42-notes.txt"), b"user notes").unwrap();
        std::fs::write(staging.join("grab-42-export.zip"), b"user export").unwrap();
        // Bare file without prefix (must survive)
        std::fs::write(staging.join("video.mp4"), b"user video").unwrap();

        sweep_staging_preserving_recordings(&staging, 42);

        assert!(
            !staging.join("grab-42-.manifest.json").exists(),
            "staging manifest must be swept"
        );
        assert!(
            staging.join("grab-42-video.f137.mp4.part").exists(),
            "part file without manifest must survive (no ownership proof)"
        );
        assert!(
            staging.join("grab-42-notes.txt").exists(),
            "user's grab-42-notes.txt must survive the sweep"
        );
        assert!(
            staging.join("grab-42-export.zip").exists(),
            "user's grab-42-export.zip must survive the sweep"
        );
        assert!(
            staging.join("video.mp4").exists(),
            "bare video.mp4 must survive the sweep"
        );
        let _ = std::fs::remove_dir_all(&staging);
    }

    #[test]
    fn sweep_dest_staging_rejects_non_staging_files() {
        // Same allowlist pin for the orphan sweep: only known patterns go,
        // user files with the prefix survive.
        let dest_dir = unique_dir("dest-allowlist-reject");
        std::fs::create_dir_all(&dest_dir).unwrap();
        let mut keep = std::collections::HashSet::new();
        keep.insert(99u64); // live row
        // Orphan staging files (id 42 not in keep, must be deleted)
        std::fs::write(dest_dir.join("grab-42-.manifest.json"), b"{}").unwrap();
        // User files with matching prefix (must survive)
        std::fs::write(dest_dir.join("grab-42-notes.txt"), b"user notes").unwrap();
        // Live row's files (must survive)
        std::fs::write(dest_dir.join("grab-99-.manifest.json"), b"{}").unwrap();

        sweep_dest_staging(&dest_dir, &keep);

        assert!(
            !dest_dir.join("grab-42-.manifest.json").exists(),
            "orphan staging manifest must be swept"
        );
        assert!(
            dest_dir.join("grab-42-notes.txt").exists(),
            "user's grab-42-notes.txt must survive the orphan sweep"
        );
        assert!(
            dest_dir.join("grab-99-.manifest.json").exists(),
            "live row's files must survive"
        );
        let _ = std::fs::remove_dir_all(&dest_dir);
    }

    #[test]
    fn ensure_staging_dir_in_rejects_symlinked_dest_dir() {
        // Critical: if the dest dir is a symlink, ensure must error rather
        // than allow writes through the link to an arbitrary target.
        let base = unique_dir("symlink-dest");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        let link = base.join("link-dest");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let res = ensure_staging_dir_in(&link, &link);
        assert!(
            res.is_err(),
            "symlinked dest dir must be refused, not followed"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sweep_dest_staging_leaves_symlink_target_alone() {
        // Critical: sweep must not follow symlinks in the dest dir to delete
        // the target's files.
        let base = unique_dir("sweep-symlink");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("grab-42-.manifest.json"), b"{}").unwrap();
        let dest_dir = base.join("dest");
        std::fs::create_dir_all(&dest_dir).unwrap();
        std::os::unix::fs::symlink(&target, dest_dir.join("link")).unwrap();
        // A real orphan staging file in dest_dir (should be swept)
        std::fs::write(dest_dir.join("grab-42-.manifest.json"), b"{}").unwrap();

        let keep = std::collections::HashSet::new();
        sweep_dest_staging(&dest_dir, &keep);

        assert!(
            !dest_dir.join("grab-42-.manifest.json").exists(),
            "orphan staging file in dest dir must be swept"
        );
        assert!(
            target.join("grab-42-.manifest.json").exists(),
            "symlink target's files must survive the sweep"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn drop_empty_staging_root_removes_empty_root() {
        let base = unique_dir("drop-empty");
        let root = base.join(".grab-video");
        std::fs::create_dir_all(&root).unwrap();
        drop_empty_staging_root(&root);
        assert!(!root.exists(), "empty root is dropped");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn drop_empty_staging_root_keeps_root_with_live_sibling() {
        // A sibling item still staging (e.g. another playlist item
        // mid-download) keeps the root: remove_dir only succeeds when empty.
        let base = unique_dir("drop-sibling");
        let root = base.join(".grab-video");
        let sibling = root.join("43");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("chunk.part"), b"in-flight").unwrap();
        drop_empty_staging_root(&root);
        assert!(root.exists(), "root with a live sibling item is kept");
        assert!(
            sibling.join("chunk.part").exists(),
            "sibling scratch is untouched"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn drop_empty_staging_root_ignores_missing_root() {
        let base = unique_dir("drop-missing");
        // Never created: must be a no-op, never an error or a panic.
        drop_empty_staging_root(&base.join(".grab-video"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn drop_empty_staging_root_refuses_symlink_root() {
        // A planted symlink at the root is refused by the guards, never
        // followed: the link and its target stay untouched.
        let base = unique_dir("drop-symlink");
        std::fs::create_dir_all(&base).unwrap();
        let target = base.join("real-target");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("precious"), b"do not touch").unwrap();
        let link = base.join(".grab-video");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        drop_empty_staging_root(&link);
        assert!(link.is_symlink(), "planted symlink root is refused");
        assert_eq!(
            std::fs::read(target.join("precious")).unwrap(),
            b"do not touch",
            "link target is untouched"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn staging_name_matches_id_accepts_own_files() {
        // Own files under the id-in-name scheme must match.
        assert!(staging_name_matches_id("Title.4.mp4", 4));
        assert!(staging_name_matches_id("Title.4.mp4.part", 4));
        assert!(staging_name_matches_id("Title.4.mp4.ytdl", 4));
        assert!(staging_name_matches_id("Title.4-1.mp4", 4));
        assert!(staging_name_matches_id("Title.4-1.mp4.part", 4));
        assert!(staging_name_matches_id("My Video.42.webm.part", 42));
        // Other ids must not match.
        assert!(!staging_name_matches_id("Title.4.mp4", 5));
        assert!(!staging_name_matches_id("Title.4.mp4.part", 44));
    }

    #[test]
    fn staging_name_matches_id_rejects_user_files() {
        // User files must never match, even with tricky names.
        // Note: `my.backup.4.mp4` DOES match id 4 by pattern (the id is the
        // last dot-component), but that's safe: pattern-based deletion only
        // ever touches `.part`/`.ytdl` sidecars, never a bare media file.
        assert!(!staging_name_matches_id("linux-5.4.0.tar.gz", 4));
        assert!(!staging_name_matches_id("Title.mp4", 4));
        assert!(!staging_name_matches_id("Title.mp4.part", 4));
        assert!(!staging_name_matches_id("grab-4-notes.txt", 4));
        assert!(!staging_name_matches_id("4.mp4", 4));
    }

    #[test]
    fn manifest_loss_still_occupies_id_via_filename() {
        // Blocker 1: a lost manifest must not orphan the id into reuse.
        // The id-in-name scheme keeps the file attributable.
        let dir = unique_dir("manifest-loss-occupancy");
        std::fs::create_dir_all(&dir).unwrap();
        // Simulate a crashed capture: id-in-name files, no manifest.
        std::fs::write(dir.join("Title.7.mp4.part"), b"partial").unwrap();
        std::fs::write(dir.join("Title.7.mp4.ytdl"), b"state").unwrap();
        // No manifest written.

        assert!(
            staging_occupied_in(&dir_file_names(&dir), 7),
            "id 7 must stay occupied via id-in-name even with no manifest"
        );
        assert!(
            !staging_occupied_in(&dir_file_names(&dir), 8),
            "unrelated id 8 must not be occupied"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_occupied_in_uses_a_prelisted_directory() {
        let names = vec![
            "Title.7.mp4.part".to_string(),
            ".9.manifest.json".to_string(),
            "grab-11-notes.txt".to_string(),
            "Title.13.live.mp4".to_string(),
            "Title.15.hls.mp4".to_string(),
        ];
        assert!(staging_occupied_in(&names, 7));
        assert!(staging_occupied_in(&names, 9));
        assert!(staging_occupied_in(&names, 11));
        assert!(staging_occupied_in(&names, 13));
        assert!(staging_occupied_in(&names, 15));
        assert!(!staging_occupied_in(&names, 8));
    }

    #[test]
    fn try_dir_file_names_distinguishes_missing_from_unreadable() {
        let base = unique_dir("try-dir-file-names");
        assert!(try_dir_file_names(&base).unwrap().is_empty());

        let file = base.with_extension("not-a-directory");
        std::fs::write(&file, b"not a directory").unwrap();
        assert!(try_dir_file_names(&file).is_err());

        let _ = std::fs::remove_file(file);
    }

    #[test]
    fn manifest_loss_sweep_reclaims_sidecars_preserves_base() {
        // Without a manifest, id-in-name sidecars are NOT swept by pattern:
        // without a marker, `Title.7.mp4.part` is indistinguishable from a
        // user's own file. Deletion requires the manifest's exact name.
        // ID reuse is still prevented by the allocator's `staging_occupied_in` check.
        let dir = unique_dir("manifest-loss-sweep");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Title.7.mp4.part"), b"partial").unwrap();
        std::fs::write(dir.join("Title.7.mp4.ytdl"), b"state").unwrap();
        std::fs::write(dir.join("Title.7.mp4"), b"maybe-a-recording").unwrap();
        std::fs::write(dir.join("user-video.mp4"), b"user file").unwrap();
        // No manifest.

        sweep_staging_preserving_recordings(&dir, 7);

        assert!(
            dir.join("Title.7.mp4.part").exists(),
            "ambiguous id-in-name .part must NOT be pattern-deleted"
        );
        assert!(
            dir.join("Title.7.mp4.ytdl").exists(),
            "ambiguous id-in-name .ytdl must NOT be pattern-deleted"
        );
        assert!(
            dir.join("Title.7.mp4").exists(),
            "bare media file must be preserved without a manifest to confirm it"
        );
        assert!(
            dir.join("user-video.mp4").exists(),
            "user file must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_manifest_files_still_attributable() {
        // A corrupt manifest reads as None; the id-in-name fallback must
        // still attribute the files so they are not orphaned.
        let dir = unique_dir("corrupt-manifest");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".7.manifest.json"), b"not valid json{{").unwrap();
        std::fs::write(dir.join("Title.7.mp4.part"), b"partial").unwrap();

        assert!(
            read_manifest(&dir, 7).is_none(),
            "corrupt manifest must read as None"
        );
        assert!(
            staging_occupied_in(&dir_file_names(&dir), 7),
            "id 7 must stay occupied via id-in-name despite corrupt manifest"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_rows_same_stem_get_distinct_files() {
        // Blocker 3: two live rows with the same stem must not collide.
        // The id in the name keeps them distinct.
        let dir = unique_dir("two-rows-same-stem");
        std::fs::create_dir_all(&dir).unwrap();
        // Simulate two claimed staging files for different ids, same stem.
        std::fs::write(dir.join("Title.4.mp4.part"), b"row4").unwrap();
        std::fs::write(dir.join("Title.9.mp4.part"), b"row9").unwrap();

        assert!(
            staging_occupied_in(&dir_file_names(&dir), 4),
            "id 4 occupied"
        );
        assert!(
            staging_occupied_in(&dir_file_names(&dir), 9),
            "id 9 occupied"
        );

        // Without a manifest, the sweep must NOT pattern-delete: Title.4.mp4.part
        // is indistinguishable from a user's own file. Deletion requires the
        // manifest's exact name.
        sweep_staging_preserving_recordings(&dir, 4);
        assert!(
            dir.join("Title.4.mp4.part").exists(),
            "row 4's part must survive without a manifest to confirm it"
        );
        assert!(
            dir.join("Title.9.mp4.part").exists(),
            "row 9's sibling part must survive row 4's sweep"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn orphan_sweep_attributes_via_id_in_name() {
        // Orphan id-in-name files are NOT swept by pattern: without a marker,
        // Title.11.mp4.part is indistinguishable from a user's own file.
        // sweep_dest_staging only removes legacy marked patterns.
        let dir = unique_dir("orphan-id-in-name");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Title.11.mp4.part"), b"orphan").unwrap();
        std::fs::write(dir.join("Title.12.mp4.part"), b"live").unwrap();
        let mut keep = std::collections::HashSet::new();
        keep.insert(12u64);

        sweep_dest_staging(&dir, &keep);

        assert!(
            dir.join("Title.11.mp4.part").exists(),
            "orphan id 11's part must survive: no marker, no deletion"
        );
        assert!(
            dir.join("Title.12.mp4.part").exists(),
            "live id 12's part must survive"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_dest_staging_preserves_user_live_file() {
        // A user's own MyRecording.42.live.mp4 must survive sweep_dest_staging.
        // No manifest = no proof of ownership = preserve.
        let dir = unique_dir("user-live");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("MyRecording.42.live.mp4"), b"user recording").unwrap();

        sweep_dest_staging(&dir, &std::collections::HashSet::new());

        assert!(
            dir.join("MyRecording.42.live.mp4").exists(),
            "user .live. file must be preserved"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_dest_staging_preserves_manifest_less_part_file() {
        // Title.42.mp4.part with NO manifest must survive. This is the most
        // important regression: filename alone is not ownership proof.
        let dir = unique_dir("no-manifest-part");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Title.42.mp4.part"), b"user data").unwrap();

        sweep_dest_staging(&dir, &std::collections::HashSet::new());

        assert!(
            dir.join("Title.42.mp4.part").exists(),
            "manifest-less part file must be preserved"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_sweep_removes_manifest_owned_file() {
        // With a state manifest recording staging_name, the exact files are
        // removed.
        let dir = unique_dir("manifest-owned");
        std::fs::create_dir_all(&dir).unwrap();

        let manifest = VideoManifest {
            page_url: "https://example.com".to_string(),
            quality: "1080p".to_string(),
            video_format_id: None,
            video_ext: "mp4".to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: Some("Title.42.mp4".to_string()),
            staging_prefix: None,
            dest_dir: Some(dir.clone()),
        };
        write_state_manifest(&dir, 42, &manifest);
        std::fs::write(dir.join("Title.42.mp4.part"), b"staging").unwrap();

        sweep_state_staging(&std::collections::HashSet::new());

        assert!(
            !dir.join("Title.42.mp4.part").exists(),
            "manifest-owned file should be removed"
        );
        assert!(
            read_manifest(&dir, 42).is_none(),
            "manifest should be removed after cleanup"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefix_owned_files_are_reclaimed() {
        // A manifest recording staging_prefix owns every file under it
        // (except final.*): the unified path's parts, ytdl, and fragments.
        let dir = unique_dir("prefix-owned");
        std::fs::create_dir_all(&dir).unwrap();

        let manifest = VideoManifest {
            page_url: "https://example.com".to_string(),
            quality: "1080p".to_string(),
            video_format_id: None,
            video_ext: "mp4".to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: None,
            staging_prefix: Some("My Video.42.".to_string()),
            dest_dir: Some(dir.clone()),
        };
        write_state_manifest(&dir, 42, &manifest);
        std::fs::write(dir.join("My Video.42.f137.mp4.part"), b"part").unwrap();
        std::fs::write(dir.join("My Video.42.f251.webm.part"), b"part").unwrap();
        std::fs::write(dir.join("My Video.42.mp4.ytdl"), b"meta").unwrap();
        // A recording another leg owns must survive.
        std::fs::write(dir.join("final.recording.mp4"), b"keep").unwrap();
        // A user file that merely shares a word must survive.
        std::fs::write(dir.join("My Video.1080p.srt"), b"keep").unwrap();

        remove_manifest_owned_files(&dir, 42);

        assert!(
            !dir.join("My Video.42.f137.mp4.part").exists(),
            "prefix-owned part must go"
        );
        assert!(
            !dir.join("My Video.42.f251.webm.part").exists(),
            "prefix-owned part must go"
        );
        assert!(
            !dir.join("My Video.42.mp4.ytdl").exists(),
            "prefix-owned sidecar must go"
        );
        assert!(
            dir.join("final.recording.mp4").exists(),
            "another leg's recording must survive"
        );
        assert!(
            dir.join("My Video.1080p.srt").exists(),
            "user file outside the prefix must survive"
        );
        assert!(
            read_manifest(&dir, 42).is_none(),
            "manifest goes after its files"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_without_ownership_survives_sweep() {
        // A valid manifest that records neither staging_name nor
        // staging_prefix is left alone: it is the only proof of ownership,
        // and deleting it would make its files permanently unreclaimable.
        let dir = unique_dir("manifest-no-ownership");
        std::fs::create_dir_all(&dir).unwrap();

        let manifest = VideoManifest {
            page_url: "https://example.com".to_string(),
            quality: "1080p".to_string(),
            video_format_id: None,
            video_ext: "mp4".to_string(),
            audio_format_id: String::new(),
            audio_ext: String::new(),
            final_bytes: None,
            staging_name: None,
            staging_prefix: None,
            dest_dir: Some(dir.clone()),
        };
        write_state_manifest(&dir, 42, &manifest);
        std::fs::write(dir.join("orphan.mp4.part"), b"scratch").unwrap();

        remove_manifest_owned_files(&dir, 42);

        assert!(
            read_manifest(&dir, 42).is_some(),
            "manifest without ownership must survive the sweep"
        );
        assert!(
            dir.join("orphan.mp4.part").exists(),
            "files without ownership proof must survive"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unified_template_never_equals_dest() {
        // Staging is the dest dir itself: if the template could equal
        // `dest`, the claim rename would target the file onto itself and
        // fail with "file exists" after a successful download. The item id
        // in the template keeps them distinct.
        let staging = unique_dir("template-dest");
        std::fs::create_dir_all(&staging).unwrap();
        let dest = staging.join("My Video.mp4");
        let template = crate::video_argv::unified_output_template(&staging, &dest, 42);
        // yt-dlp substitutes %(ext)s; simulate the mp4 case.
        let produced = staging.join("My Video.42.mp4");
        assert_ne!(
            produced, dest,
            "template output must never equal the destination path"
        );
        assert!(
            template
                .to_str()
                .unwrap()
                .starts_with(staging.to_str().unwrap()),
            "template stays in the staging dir"
        );

        let _ = std::fs::remove_dir_all(&staging);
    }

    /// Fresh profiles have no `grab/video` chain: `write_private` builds it
    /// owner-only, and every dir it creates is 0700.
    #[tokio::test]
    #[cfg(unix)]
    async fn write_private_creates_private_parent_chain() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = unique_dir("write-parent");
        let path = root.join("grab/video/x.json");
        write_private(&path, b"{}").await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{}");
        for dir in [&root, &root.join("grab"), &root.join("grab/video")] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "{} must be owner-only", dir.display());
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A symlinked parent must be refused outright: nothing may be created
    /// through the link. (The swap-after-check race itself is not
    /// deterministic from a test; the dirfd-bound write in `write_private`
    /// is what closes it, and this pins the refusal half.)
    #[tokio::test]
    #[cfg(unix)]
    async fn write_private_refuses_symlinked_parent_dir() {
        let root = unique_dir("write-symlink-parent");
        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = link.join("x.json");

        let result = write_private(&path, b"{}").await;
        assert!(
            result.is_err(),
            "writing through a symlinked parent must fail closed"
        );
        assert!(
            !real.join("x.json").exists(),
            "no file may be created through the planted link"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An item id reused in a second destination must not read the first
    /// destination's manifest: the file name carries a destination key.
    #[test]
    fn manifest_is_scoped_to_its_destination() {
        let dest_a = unique_dir("manifest-scope-a");
        let dest_b = unique_dir("manifest-scope-b");
        std::fs::create_dir_all(&dest_a).unwrap();
        std::fs::create_dir_all(&dest_b).unwrap();
        let id = 8_000_001u64;
        let path = manifest_path(&dest_a, id);
        let manifest = test_manifest("v.8000001.mp4", Some(dest_a.clone()));
        std::fs::write(&path, serde_json::to_string(&manifest).unwrap()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        assert_eq!(read_manifest(&dest_a, id).as_ref(), Some(&manifest));
        assert!(
            read_manifest(&dest_b, id).is_none(),
            "an id reused in another destination must not adopt this manifest"
        );
        assert_ne!(manifest_path(&dest_a, id), manifest_path(&dest_b, id));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dest_a);
        let _ = std::fs::remove_dir_all(&dest_b);
    }

    #[cfg(unix)]
    #[test]
    fn state_sweep_refuses_a_symlinked_video_root() {
        let state = unique_dir("state-sweep-video-link-state");
        let outside = unique_dir("state-sweep-video-link-outside");
        let runtime = unique_dir("state-sweep-video-link-runtime");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();
        let sentinel = outside.join("orphan.tmp");
        std::fs::write(&sentinel, b"outside user data").unwrap();
        std::os::unix::fs::symlink(&outside, state.join("video")).unwrap();

        sweep_state_staging_in(&state, &runtime, &std::collections::HashSet::new());

        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"outside user data",
            "a symlinked app state parent must never redirect the orphan sweep"
        );
        let _ = std::fs::remove_file(state.join("video"));
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&runtime);
    }

    #[cfg(unix)]
    #[test]
    fn state_sweep_refuses_a_symlinked_runtime_root() {
        let state = unique_dir("state-sweep-runtime-link-state");
        let outside = unique_dir("state-sweep-runtime-link-outside");
        let runtime_link = unique_dir("state-sweep-runtime-link");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("info-8000099.json");
        std::fs::write(&sentinel, b"user-owned").unwrap();
        std::os::unix::fs::symlink(&outside, &runtime_link).unwrap();

        sweep_state_staging_in(&state, &runtime_link, &std::collections::HashSet::new());

        assert_eq!(
            std::fs::read(&sentinel).unwrap(),
            b"user-owned",
            "a symlinked runtime root must not authorize temp cleanup"
        );
        let _ = std::fs::remove_file(&runtime_link);
        let _ = std::fs::remove_dir_all(&state);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[cfg(unix)]
    #[test]
    fn read_manifest_file_refuses_a_symlink() {
        let dir = unique_dir("read-manifest-link");
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.json");
        let link = dir.join("8-0123456789abcdef.manifest.json");
        std::fs::write(
            &target,
            serde_json::to_string(&test_manifest("owned.mp4", Some(dir.clone()))).unwrap(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(
            read_manifest_file(&link).is_none(),
            "state manifest reads must not follow symlink entries"
        );
        let _ = std::fs::remove_file(link);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Startup reclaims state manifests whose `(destination, id)` is gone,
    /// deleting exactly the files that manifest owns, and clears stale probe
    /// temps while it is there.
    #[test]
    fn state_sweep_reclaims_orphans_and_keeps_live_rows() {
        let live = unique_dir("state-sweep-live");
        let orphan = unique_dir("state-sweep-orphan");
        std::fs::create_dir_all(&live).unwrap();
        std::fs::create_dir_all(&orphan).unwrap();
        let live_id = 8_000_002u64;
        let orphan_id = 8_000_003u64;
        for (dir, id) in [(&live, live_id), (&orphan, orphan_id)] {
            let name = format!("v.{id}.mp4");
            std::fs::write(dir.join(format!("{name}.part")), b"scratch").unwrap();
            let manifest = test_manifest(&name, Some(dir.clone()));
            std::fs::write(
                manifest_path(dir, id),
                serde_json::to_string(&manifest).unwrap(),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(
                    manifest_path(dir, id),
                    std::fs::Permissions::from_mode(0o600),
                )
                .unwrap();
            }
        }
        let stale_temp = info_json_path(orphan_id);
        let stale_live_temp = live_info_json_path(orphan_id);
        ensure_private_dir(stale_temp.parent().unwrap()).unwrap();
        std::fs::write(&stale_temp, b"{}").unwrap();
        std::fs::write(&stale_live_temp, b"{}").unwrap();

        let keep =
            std::collections::HashSet::from([(live.to_string_lossy().into_owned(), live_id)]);
        sweep_state_staging(&keep);

        assert!(
            read_manifest(&live, live_id).is_some(),
            "a queued row keeps its resume manifest"
        );
        assert!(live.join(format!("v.{live_id}.mp4.part")).exists());
        assert!(
            read_manifest(&orphan, orphan_id).is_none(),
            "orphan state manifest is reclaimed"
        );
        assert!(
            !orphan.join(format!("v.{orphan_id}.mp4.part")).exists(),
            "the orphan manifest's owned part is reclaimed"
        );
        assert!(!stale_temp.exists(), "startup clears stale probe temps");
        assert!(
            !stale_live_temp.exists(),
            "startup clears stale live-capture info JSON"
        );

        let _ = std::fs::remove_file(manifest_path(&live, live_id));
        let _ = std::fs::remove_dir_all(&live);
        let _ = std::fs::remove_dir_all(&orphan);
    }

    /// A crash mid-write can leave an unreadable manifest for a queued row.
    /// The sweep must not delete it: the row still needs to resume (or at
    /// least keep its parts reclaimable) despite the bad sidecar.
    #[test]
    fn state_sweep_keeps_a_queued_rows_unreadable_manifest() {
        let dir = unique_dir("state-sweep-corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let id = 8_000_005u64;
        let path = manifest_path(&dir, id);
        ensure_private_dir(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{truncated").unwrap();
        let keep = std::collections::HashSet::from([(dir.to_string_lossy().into_owned(), id)]);

        sweep_state_staging(&keep);
        assert!(
            path.exists(),
            "a queued row keeps its manifest even when unreadable"
        );

        sweep_state_staging(&std::collections::HashSet::new());
        assert!(
            !path.exists(),
            "an orphaned unreadable manifest is reclaimed"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_cleanup_resolves_only_a_staging_dir_owned_by_the_row() {
        let dest_dir = unique_dir("manifest-resolve-dest");
        let root = unique_dir("manifest-resolve-state");
        std::fs::create_dir_all(&dest_dir).expect("create destination directory");
        ensure_private_dir(&root).expect("create private staging root");
        let id = 8_000_006u64;
        let canonical_dest_dir =
            std::fs::canonicalize(&dest_dir).expect("canonicalize destination directory");
        let destination_key = dest_key(&canonical_dest_dir);
        let staging = root.join(manifest_staging_name(id, &destination_key));
        create_manifest_staging_directory(&staging, id, &destination_key, &canonical_dest_dir)
            .expect("create owned native staging directory");

        assert_eq!(
            manifest_staging_dir_for_cleanup_in(&dest_dir, id, &root)
                .expect("resolve owned staging directory"),
            Some(std::fs::canonicalize(&staging).expect("canonicalize staging directory"))
        );
        assert_eq!(
            manifest_staging_dir_for_cleanup_in(&dest_dir, id + 1, &root)
                .expect("missing staging directory is not an error"),
            None
        );

        let _ = std::fs::remove_dir_all(&dest_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn manifest_cleanup_refuses_staging_with_a_foreign_owner_marker() {
        let dest_dir = unique_dir("manifest-resolve-foreign-dest");
        let root = unique_dir("manifest-resolve-foreign-state");
        std::fs::create_dir_all(&dest_dir).expect("create destination directory");
        ensure_private_dir(&root).expect("create private staging root");
        let id = 8_000_007u64;
        let canonical_dest_dir =
            std::fs::canonicalize(&dest_dir).expect("canonicalize destination directory");
        let destination_key = dest_key(&canonical_dest_dir);
        let staging = root.join(manifest_staging_name(id, &destination_key));
        create_manifest_staging_directory(&staging, id, &destination_key, &canonical_dest_dir)
            .expect("create owned native staging directory");
        std::fs::write(
            staging.join(".grab-manifest-owner"),
            format!(
                "grab-manifest-v2\n{}\n{}\n{}\n",
                id + 1,
                destination_key,
                canonical_dest_dir.display()
            ),
        )
        .expect("replace staging owner marker");

        let error = manifest_staging_dir_for_cleanup_in(&dest_dir, id, &root)
            .expect_err("foreign staging ownership must be rejected");
        assert!(
            error.contains("ownership"),
            "unexpected staging ownership error: {error}"
        );
        assert!(staging.exists(), "foreign staging must be preserved");

        let _ = std::fs::remove_dir_all(&dest_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_staging_files_removes_thumbnail_sidecars_of_owned_staging_name() {
        // --embed-thumbnail downloads a thumbnail beside the part file;
        // a cancelled/failed attempt leaves it behind unless cleanup
        // derives it from the manifest-recorded staging name.
        let dir = unique_dir("clean-thumb");
        std::fs::create_dir_all(&dir).unwrap();
        let id = 8_000_014u64;
        let name = format!("v.{id}.mp4");
        for file in [
            format!("v.{id}.webp"),
            format!("v.{id}.png"),
            format!("v.{id}.jpg.part"),
            format!("other.{id}.webp"),
            "keep.txt".to_string(),
        ] {
            std::fs::write(dir.join(&file), b"scratch").unwrap();
        }
        let manifest = test_manifest(&name, Some(dir.clone()));
        std::fs::write(
            manifest_path(&dir, id),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                manifest_path(&dir, id),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }

        clean_staging_files(&dir, id);

        for gone in [
            format!("v.{id}.webp"),
            format!("v.{id}.png"),
            format!("v.{id}.jpg.part"),
        ] {
            assert!(!dir.join(&gone).exists(), "{gone} must be swept");
        }
        assert!(
            dir.join(format!("other.{id}.webp")).exists(),
            "thumbnail-shaped files of other stems stay"
        );
        assert!(dir.join("keep.txt").exists(), "user files stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Discarding a row removes its state manifest and both probe temps,
    /// including the old dest-dir names from pre-migration versions.
    #[test]
    fn clean_staging_files_removes_state_and_probe_temps() {
        let dir = unique_dir("clean-state");
        std::fs::create_dir_all(&dir).unwrap();
        let id = 8_000_004u64;
        let name = format!("v.{id}.mp4");
        std::fs::write(dir.join(format!("{name}.part")), b"scratch").unwrap();
        std::fs::write(dir.join("keep.txt"), b"user").unwrap();
        // This matched the old destination-stem cleanup pattern but is not
        // recorded by the row's manifest and therefore belongs to the user.
        std::fs::write(dir.join("v.video.notes"), b"user part-like filename").unwrap();
        let manifest = test_manifest(&name, Some(dir.clone()));
        std::fs::write(
            manifest_path(&dir, id),
            serde_json::to_string(&manifest).unwrap(),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                manifest_path(&dir, id),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        ensure_private_dir(&runtime_root()).unwrap();
        let info = info_json_path(id);
        let live = live_info_json_path(id);
        std::fs::write(&info, b"{}").unwrap();
        std::fs::write(&live, b"{}").unwrap();
        let legacy_info = dir.join(format!(".grab-info-{id}.json"));
        let legacy_live = dir.join(format!(".grab-live-{id}.json"));
        std::fs::write(&legacy_info, b"{}").unwrap();
        std::fs::write(&legacy_live, b"{}").unwrap();

        clean_staging_files(&dir, id);

        assert!(!dir.join(format!("{name}.part")).exists());
        assert!(read_manifest(&dir, id).is_none(), "state manifest must go");
        assert!(!info.exists(), "runtime probe temp must go with the row");
        assert!(!live.exists(), "runtime live temp must go with the row");
        assert!(!legacy_info.exists(), "old dest-dir info JSON must go");
        assert!(!legacy_live.exists(), "old dest-dir live JSON must go");
        assert!(dir.join("keep.txt").exists(), "user files stay");
        assert!(
            dir.join("v.video.notes").exists(),
            "unowned files resembling legacy parts must survive row cleanup"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn destination_sweep_preserves_unowned_legacy_probe_names() {
        let dir = unique_dir("legacy-probe-preserved");
        std::fs::create_dir_all(&dir).expect("create destination directory");
        let id = 8_000_101u64;
        let info = dir.join(format!(".grab-info-{id}.json"));
        let live = dir.join(format!(".grab-live-{id}.json"));
        std::fs::write(&info, b"user-owned info").expect("write legacy info name");
        std::fs::write(&live, b"user-owned live").expect("write legacy live name");

        sweep_dest_staging(&dir, &std::collections::HashSet::new());

        assert_eq!(
            std::fs::read(&info).expect("read preserved info"),
            b"user-owned info"
        );
        assert_eq!(
            std::fs::read(&live).expect("read preserved live"),
            b"user-owned live"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn fmp4_subtitle_sidecars_keep_their_container_and_reserve_the_video_stem() {
        let destination = Path::new("/downloads/film.mp4");
        let sidecar =
            sidecar_path_for_extension(destination, "en", FMP4_SUBTITLE_SIDECAR_EXTENSION);
        assert_eq!(sidecar, PathBuf::from("/downloads/film.en.fmp4.mp4"));
        assert!(
            stem_reserved_in(&["film.en.fmp4.mp4".to_string()], "film"),
            "an existing fMP4 subtitle sidecar must reserve the destination stem"
        );
        assert!(
            !stem_reserved_in(&["film.en.mp4".to_string()], "film"),
            "an unrelated MP4 must not be treated as a subtitle sidecar"
        );
    }
}
