//! Bounded reads for private metadata files.

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _};
use std::path::Path;

/// Why a bounded regular-file read was rejected.
#[derive(Debug, thiserror::Error)]
pub(crate) enum BoundedFileError {
    #[error("path does not name a regular file")]
    NotRegularFile,
    #[error("file exceeds the configured size limit")]
    TooLarge,
    #[error("file is not owned by the current user")]
    NotOwned,
    #[error("file read failed: {0}")]
    Io(#[source] io::Error),
}

/// Tighten an opened, owned metadata file to mode 0600 when required.
pub(crate) fn tighten_owned_file_mode_with<F>(
    metadata: &fs::Metadata,
    require_owned_0600: bool,
    set_mode: F,
) -> io::Result<()>
where
    F: FnOnce() -> io::Result<()>,
{
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if require_owned_0600 && metadata.permissions().mode() & 0o777 != 0o600 {
            set_mode()?;
        }
    }
    #[cfg(not(unix))]
    let _ = (metadata, require_owned_0600, set_mode);
    Ok(())
}

/// Tighten an opened descriptor. The descriptor, not a re-resolved path,
/// identifies the file whose permissions are changed.
pub(crate) fn tighten_owned_file_mode(
    file: &std::fs::File,
    metadata: &fs::Metadata,
    require_owned_0600: bool,
) -> io::Result<()> {
    #[cfg(unix)]
    {
        tighten_owned_file_mode_with(metadata, require_owned_0600, || {
            rustix::fs::fchmod(file, rustix::fs::Mode::from_raw_mode(0o600))
                .map_err(io::Error::from)
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (file, metadata, require_owned_0600);
        Ok(())
    }
}

/// Read a regular file without following symlinks or allowing an unbounded read.
///
/// The path is checked before opening to reject special files cheaply. The open
/// uses O_NOFOLLOW | O_NONBLOCK, and the opened descriptor is checked again to
/// close replacement races (including FIFO replacement). Reading is limited to
/// one byte beyond the limit so concurrent file growth is detected.
pub(crate) fn read_regular_file_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedFileError> {
    read_bounded_inner(path, max_bytes, false)
}

/// [`read_regular_file_bounded`] plus a current-uid requirement, checked
/// before open and again on the opened descriptor, and `0600` tightening
/// applied to the opened file (mode is enforced by tightening, not by
/// rejecting a loose-but-owned file). For private metadata records whose
/// contents authorize cleanup or adoption.
pub(crate) fn read_owned_regular_file_bounded(
    path: &Path,
    max_bytes: usize,
) -> Result<Vec<u8>, BoundedFileError> {
    read_bounded_inner(path, max_bytes, true)
}

/// Open a regular file for reading without following symlinks and without
/// blocking on a special file swapped into the path.
///
/// `O_NONBLOCK` is essential: opening a FIFO without it blocks until a writer
/// appears, so a staged path replaced by a FIFO after the plan was written
/// would wedge a blocking-pool worker instead of failing the regular-file
/// check below.
pub(crate) fn open_regular_file_no_follow(path: &Path) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path does not name a regular file",
        ));
    }
    Ok(file)
}

/// Async wrapper around [`open_regular_file_no_follow`] for tokio callers.
pub(crate) async fn open_regular_file_no_follow_async(
    path: &Path,
) -> io::Result<tokio::fs::File> {
    let path = path.to_path_buf();
    let file = tokio::task::spawn_blocking(move || open_regular_file_no_follow(&path))
        .await
        .map_err(io::Error::other)??;
    Ok(tokio::fs::File::from_std(file))
}

fn read_bounded_inner(
    path: &Path,
    max_bytes: usize,
    require_owned_0600: bool,
) -> Result<Vec<u8>, BoundedFileError> {
    fn check_owned(
        metadata: &fs::Metadata,
        require_owned_0600: bool,
    ) -> Result<(), BoundedFileError> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        #[cfg(unix)]
        if require_owned_0600 && metadata.uid() != crate::download_net::current_uid() {
            return Err(BoundedFileError::NotOwned);
        }
        #[cfg(not(unix))]
        let _ = (metadata, require_owned_0600);
        Ok(())
    }

    let max_bytes = u64::try_from(max_bytes).map_err(|_| BoundedFileError::TooLarge)?;
    let path_metadata = fs::symlink_metadata(path).map_err(BoundedFileError::Io)?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return Err(BoundedFileError::NotRegularFile);
    }
    check_owned(&path_metadata, require_owned_0600)?;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NOCTTY | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|source| {
        #[cfg(unix)]
        let is_symlink = source.raw_os_error() == Some(libc::ELOOP);
        #[cfg(not(unix))]
        let is_symlink = false;

        if is_symlink {
            BoundedFileError::NotRegularFile
        } else {
            BoundedFileError::Io(source)
        }
    })?;

    let metadata = file.metadata().map_err(BoundedFileError::Io)?;
    if !metadata.file_type().is_file() {
        return Err(BoundedFileError::NotRegularFile);
    }
    check_owned(&metadata, require_owned_0600)?;
    // Tightening failure is fatal on purpose (#1577): a filesystem that
    // refuses fchmod (vfat/exFAT, some FUSE mounts) cannot hold private
    // metadata at 0600, so restore treats the record as unreadable rather
    // than trusting a loose file.
    tighten_owned_file_mode(&file, &metadata, require_owned_0600).map_err(BoundedFileError::Io)?;
    if metadata.len() > max_bytes {
        return Err(BoundedFileError::TooLarge);
    }

    let capacity = usize::try_from(metadata.len()).map_err(|_| BoundedFileError::TooLarge)?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(BoundedFileError::Io)?;
    if u64::try_from(bytes.len()).map_err(|_| BoundedFileError::TooLarge)? > max_bytes {
        return Err(BoundedFileError::TooLarge);
    }

    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_owned_error_names_only_the_uid_requirement() {
        // Ownership is the uid check; the 0600 mode is tightened after the
        // open, not a precondition, so the message must not claim both.
        assert_eq!(
            BoundedFileError::NotOwned.to_string(),
            "file is not owned by the current user"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_owner_only_mode_tightening_is_reported_to_the_caller() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("marker.json");
        fs::write(&path, b"{}").expect("write marker");
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("make marker loose");
        let metadata = fs::metadata(&path).expect("inspect marker");

        let result = tighten_owned_file_mode_with(&metadata, true, || {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "injected fchmod failure",
            ))
        });

        assert!(
            matches!(result, Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied),
            "a failed permission-tightening operation must not be ignored"
        );
    }

    #[test]
    fn reads_a_regular_file_within_the_limit() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("marker.json");
        fs::write(&path, b"ok").expect("write marker");

        assert_eq!(
            read_regular_file_bounded(&path, 32)
                .expect("read marker")
                .as_slice(),
            b"ok"
        );
    }

    #[test]
    fn rejects_a_file_over_the_limit() {
        let directory = tempfile::tempdir().expect("create test directory");
        let path = directory.path().join("marker.json");
        fs::write(&path, b"12345").expect("write marker");

        assert!(matches!(
            read_regular_file_bounded(&path, 4),
            Err(BoundedFileError::TooLarge)
        ));
    }

    #[test]
    fn rejects_directories() {
        let directory = tempfile::tempdir().expect("create test directory");

        assert!(matches!(
            read_regular_file_bounded(directory.path(), 32),
            Err(BoundedFileError::NotRegularFile)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks() {
        let directory = tempfile::tempdir().expect("create test directory");
        let target = directory.path().join("target.json");
        let link = directory.path().join("marker.json");
        fs::write(&target, b"{}").expect("write target");
        std::os::unix::fs::symlink(&target, &link).expect("create symlink");

        assert!(matches!(
            read_regular_file_bounded(&link, 32),
            Err(BoundedFileError::NotRegularFile)
        ));
    }
}
