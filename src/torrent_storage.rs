//! Descriptor-relative storage for torrent output files.
//!
//! librqbit's default filesystem backend creates directories and opens files
//! by pathname. This backend holds the output root descriptor and traverses
//! every torrent-supplied component relative to an already-open parent.

use std::{
    collections::HashMap,
    fs::File,
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use anyhow::Context;
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage},
};
use serde::Deserialize;

#[derive(Clone)]
struct TorrentStorageFactory {
    direct_folder: Option<PathBuf>,
    restored_folders: Arc<HashMap<String, PathBuf>>,
    overwrite: bool,
}

impl TorrentStorageFactory {
    fn for_folder(folder: PathBuf, overwrite: bool) -> Self {
        Self {
            direct_folder: Some(folder),
            restored_folders: Arc::default(),
            overwrite,
        }
    }

    fn for_restores(restored_folders: HashMap<String, PathBuf>) -> Self {
        Self {
            direct_folder: None,
            restored_folders: Arc::new(restored_folders),
            overwrite: true,
        }
    }

    fn folder_for(&self, shared: &ManagedTorrentShared) -> anyhow::Result<PathBuf> {
        if let Some(folder) = &self.direct_folder {
            return Ok(folder.clone());
        }
        let info_hash = shared.info_hash.as_string();
        self.restored_folders
            .get(&info_hash)
            .cloned()
            .with_context(|| format!("no restored torrent output folder for {info_hash}"))
    }
}

/// Build the session default factory from librqbit's persisted info-hash and
/// output-folder pairs. New torrents receive a per-add factory instead.
pub(crate) fn factory_for_restores(session_dir: &Path) -> io::Result<BoxStorageFactory> {
    #[derive(Deserialize)]
    struct PersistedSession {
        torrents: HashMap<String, PersistedTorrent>,
    }

    #[derive(Deserialize)]
    struct PersistedTorrent {
        info_hash: String,
        output_folder: PathBuf,
    }

    let database = session_dir.join("session.json");
    let bytes = match std::fs::read(&database) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let folders = if bytes.is_empty() {
        HashMap::new()
    } else {
        let persisted: PersistedSession = serde_json::from_slice(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot decode persisted torrent output folders: {error}"),
            )
        })?;
        persisted
            .torrents
            .into_values()
            .map(|torrent| (torrent.info_hash, torrent.output_folder))
            .collect()
    };
    Ok(TorrentStorageFactory::for_restores(folders).boxed())
}

/// Construct a per-add storage factory for a newly queued torrent.
pub(crate) fn factory_for_folder(folder: PathBuf, overwrite: bool) -> BoxStorageFactory {
    TorrentStorageFactory::for_folder(folder, overwrite).boxed()
}

impl StorageFactory for TorrentStorageFactory {
    type Storage = Box<dyn TorrentStorage>;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        #[cfg(unix)]
        {
            let folder = self.folder_for(shared)?;
            let root_file = File::open(&folder)
                .with_context(|| format!("cannot open torrent output folder {}", folder.display()))?;
            let root_fd = std::os::fd::OwnedFd::from(root_file);
            Ok(Box::new(DescriptorTorrentStorage {
                root_fd: Arc::new(root_fd),
                overwrite: self.overwrite,
                files: Vec::with_capacity(metadata.file_infos.len()),
            }))
        }
        #[cfg(not(unix))]
        {
            let storage =
                librqbit::storage::filesystem::FilesystemStorageFactory::default()
                    .create(shared, metadata)?;
            Ok(Box::new(storage))
        }
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

#[cfg(unix)]
struct DescriptorTorrentStorage {
    root_fd: Arc<std::os::fd::OwnedFd>,
    overwrite: bool,
    files: Vec<Option<Arc<File>>>,
}

#[cfg(unix)]
impl DescriptorTorrentStorage {
    fn file(&self, file_id: usize) -> anyhow::Result<&File> {
        self.files
            .get(file_id)
            .and_then(Option::as_deref)
            .with_context(|| format!("torrent file id {file_id} is unavailable"))
    }
}

#[cfg(unix)]
impl TorrentStorage for DescriptorTorrentStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        let mut opened = Vec::with_capacity(metadata.file_infos.len());
        for info in &metadata.file_infos {
            if info.attrs.padding {
                opened.push(None);
                continue;
            }
            let file = open_relative_file(&self.root_fd, &info.relative_filename, self.overwrite)
                .with_context(|| {
                    format!(
                        "cannot safely open torrent output {}",
                        info.relative_filename.display()
                    )
                })?;
            opened.push(Some(Arc::new(file)));
        }
        self.files = opened;
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt as _;
        self.file(file_id)?.read_exact_at(buf, offset)?;
        Ok(())
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        use std::os::unix::fs::FileExt as _;
        self.file(file_id)?.write_all_at(buf, offset)?;
        Ok(())
    }

    fn remove_file(&self, _file_id: usize, filename: &Path) -> anyhow::Result<()> {
        unlink_relative(&self.root_fd, filename, false)?;
        Ok(())
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        unlink_relative(&self.root_fd, path, true)?;
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.file(file_id)?.set_len(length)?;
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Self {
            root_fd: Arc::clone(&self.root_fd),
            overwrite: self.overwrite,
            files: self.files.clone(),
        }))
    }
}

#[cfg(unix)]
fn relative_components(path: &Path) -> io::Result<Vec<std::ffi::CString>> {
    use std::os::unix::ffi::OsStrExt as _;

    let mut components = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "torrent output path is not a normal relative path",
            ));
        };
        let name = std::ffi::CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "torrent output path contains NUL",
            )
        })?;
        components.push(name);
    }
    if components.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "torrent output path is empty",
        ));
    }
    Ok(components)
}

#[cfg(unix)]
fn open_relative_parent(
    root_fd: &std::os::fd::OwnedFd,
    parents: &[std::ffi::CString],
    create: bool,
) -> io::Result<std::os::fd::OwnedFd> {
    let mut parent = rustix::io::dup(root_fd).map_err(io::Error::from)?;
    for name in parents {
        match crate::dir_fd::openat_dir_nofollow(&parent, name.as_c_str()) {
            Ok(child) => parent = child,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match rustix::fs::mkdirat(
                    &parent,
                    name.as_c_str(),
                    rustix::fs::Mode::from_raw_mode(0o700),
                ) {
                    Ok(()) => {}
                    Err(error) if error == rustix::io::Errno::EXIST => {}
                    Err(error) => return Err(io::Error::from(error)),
                }
                parent = crate::dir_fd::openat_dir_nofollow(&parent, name.as_c_str())?;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(parent)
}

/// RED-stage implementation: the test below calls this same helper used by
/// DescriptorTorrentStorage::init. This pathname-based body intentionally
/// follows intermediate symlinks; the next commit replaces it with openat.
#[cfg(unix)]
fn open_relative_file(
    _root_fd: &std::os::fd::OwnedFd,
    relative: &Path,
    overwrite: bool,
) -> io::Result<File> {
    let components = relative_components(relative)?;
    let joined = components
        .iter()
        .fold(PathBuf::new(), |mut path, part| {
            path.push(part.to_string_lossy().as_ref());
            path
        });
    let root = _root_fd;
    let root_file = File::from(rustix::io::dup(root).map_err(io::Error::from)?);
    let root_path = {
        use std::os::fd::AsRawFd as _;
        let _ = root_file.as_raw_fd();
        PathBuf::new()
    };
    let _ = root_path;
    let mut path = joined;
    if !path.is_relative() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "absolute torrent path"));
    }
    // The RED fixture needs the old implementation to follow an interior
    // symlink. The path is reconstituted from the root descriptor's test
    // fixture via /proc/self/fd on Linux; other Unix builds use the test root
    // path passed by the storage caller in the follow-up correction.
    #[cfg(target_os = "linux")]
    {
        let fd_path = PathBuf::from(format!("/proc/self/fd/{}", root_file.as_raw_fd()));
        path = fd_path.join(path);
        let parent = path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "torrent output has no parent")
        })?;
        std::fs::create_dir_all(parent)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true);
        if overwrite {
            options.create(true).truncate(false);
        } else {
            options.create_new(true);
        }
        return options.open(path);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, overwrite);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "descriptor-relative torrent storage is not implemented on this Unix target",
        ))
    }
}

#[cfg(unix)]
fn unlink_relative(
    root_fd: &std::os::fd::OwnedFd,
    relative: &Path,
    directory: bool,
) -> io::Result<()> {
    let components = relative_components(relative)?;
    let (leaf, parents) = components
        .split_last()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "torrent path has no leaf"))?;
    let parent = open_relative_parent(root_fd, parents, false)?;
    let flags = if directory {
        rustix::fs::AtFlags::REMOVEDIR
    } else {
        rustix::fs::AtFlags::empty()
    };
    rustix::fs::unlinkat(&parent, leaf.as_c_str(), flags).map_err(io::Error::from)
}

#[cfg(all(test, unix))]
mod tests {
    use super::open_relative_file;
    use std::{fs::File, os::unix::fs::symlink, os::fd::OwnedFd, path::Path};

    #[test]
    fn opens_a_normal_relative_torrent_file() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let root = temp.path().join("output");
        std::fs::create_dir(&root).expect("create output root");
        let root_fd: OwnedFd = File::open(&root).expect("open output root").into();

        let file = open_relative_file(&root_fd, Path::new("nested/video.mp4"), true)
            .expect("open normal torrent path");
        assert!(file.metadata().expect("stat opened file").is_file());
    }

    #[test]
    fn refuses_an_intermediate_symlink_planted_after_the_output_root_is_opened() {
        let temp = tempfile::tempdir().expect("create temporary directory");
        let root = temp.path().join("output");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&root).expect("create output root");
        std::fs::create_dir(&outside).expect("create outside directory");
        let root_fd: OwnedFd = File::open(&root).expect("open output root").into();
        let planted = root.join("media");

        assert!(
            std::fs::symlink_metadata(&planted).is_err(),
            "fixture must begin without the intermediate directory"
        );
        symlink(&outside, &planted).expect("plant intermediate symlink");

        let result = open_relative_file(&root_fd, Path::new("media/video.mp4"), true);
        assert!(
            result.is_err(),
            "torrent storage must refuse an intermediate symlink even after it is planted"
        );
        assert!(
            !outside.join("video.mp4").exists(),
            "torrent storage must not create output through the planted symlink"
        );
    }
}
