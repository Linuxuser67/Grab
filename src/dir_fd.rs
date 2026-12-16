//! Shared no-follow directory descriptor opening for Unix filesystem guards.

/// Open the final path component as a directory without following a symlink.
///
/// Callers retain responsibility for validating ownership, permissions, and
/// any leaf-specific invariants after opening the descriptor.
#[cfg(unix)]
pub(crate) fn open_dir_nofollow(path: &std::path::Path) -> std::io::Result<std::os::fd::OwnedFd> {
    rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)
}

/// Open a directory child relative to an already-open parent without following a symlink.
#[cfg(unix)]
pub(crate) fn openat_dir_nofollow(
    parent: &std::os::fd::OwnedFd,
    name: &std::ffi::CStr,
) -> std::io::Result<std::os::fd::OwnedFd> {
    rustix::fs::openat(
        parent,
        name,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::CLOEXEC
            | rustix::fs::OFlags::NOFOLLOW,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)
}

#[cfg(all(test, unix))]
mod tests {
    use super::{open_dir_nofollow, openat_dir_nofollow};

    #[test]
    fn no_follow_directory_open_rejects_a_symlink_leaf() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("create fixture directory");
        let target = directory.path().join("target");
        let link = directory.path().join("link");
        std::fs::create_dir(&target).expect("create target directory");
        symlink(&target, &link).expect("create directory symlink");

        assert!(
            open_dir_nofollow(&link).is_err(),
            "the shared directory opener must not follow a symlink leaf"
        );
        assert!(
            open_dir_nofollow(&target).is_ok(),
            "the shared directory opener must accept a real directory"
        );
    }

    #[test]
    fn no_follow_relative_directory_open_rejects_a_symlink_child() {
        use std::ffi::CString;
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("create fixture directory");
        let target = directory.path().join("target");
        let link = directory.path().join("link");
        std::fs::create_dir(&target).expect("create target directory");
        symlink(&target, &link).expect("create directory symlink");
        let parent = open_dir_nofollow(directory.path()).expect("open parent directory");

        let target_name = CString::new("target").expect("static name has no NUL");
        let link_name = CString::new("link").expect("static name has no NUL");
        assert!(
            openat_dir_nofollow(&parent, target_name.as_c_str()).is_ok(),
            "the relative opener must accept a real directory child"
        );
        assert!(
            openat_dir_nofollow(&parent, link_name.as_c_str()).is_err(),
            "the relative opener must not follow a symlink child"
        );
    }
}
