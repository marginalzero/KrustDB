//! Descriptor-based filesystem access with a real backend and a simulated one.
//!
//! The simulated backend tracks the contents and directory entries that have
//! been synced separately from the visible ones, so a test can "crash" the
//! disk and observe what a durable publication actually guarantees.
#[cfg(unix)]
pub mod c_vfs;
#[cfg(windows)]
mod windows;
use crate::items::Region;
#[cfg(unix)]
use std::{collections::HashSet, ffi::CString};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    hash::{Hash, Hasher},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, atomic::{AtomicU64, Ordering}},
};

/// An open file descriptor issued by one `FileSystem`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Fd(u64);

/// An open directory handle issued by one `FileSystem`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DirFd(u64);

/// Stable identity of a file or directory within its filesystem backend.
/// Two paths resolving to the same underlying object (including through
/// symlinks, `..` segments or hard links) produce the same `FileId`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FileId {
    pub backend: u64,
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenMode {
    Read,
    /// Create a file that must not already exist, for writing.
    CreateNew,
    /// Open a file for reading and appending, creating it if it is missing.
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    File,
    Directory,
}

/// Non-following entry status used to preserve symlinks and refuse special
/// filesystem entries without flattening or recursing through links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryStatus {
    File,
    Directory,
    Symlink(PathBuf),
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    pub kind: FileKind,
    pub len: u64,
}

pub trait FileSystem: Send {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd>;
    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
    /// Read the next bytes on a freshly opened, exclusively consumed descriptor.
    /// Positional backends receive the number of bytes already consumed.
    fn read_next(&mut self, fd: Fd, consumed: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_at(fd, consumed, buf)
    }
    /// Append to a file opened for writing. May write fewer bytes than given.
    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize>;
    /// Cut a file opened for writing to `len` bytes.
    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()>;
    fn sync_file(&mut self, fd: Fd) -> io::Result<()>;
    fn close(&mut self, fd: Fd) -> io::Result<()>;
    fn stat(&mut self, path: &Path) -> io::Result<Metadata>;
    /// Entry names in a directory, sorted.
    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>>;
    /// Entry names in a directory as raw OS names, sorted.
    fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> {
        Ok(self.list(dir)?.into_iter().map(OsString::from).collect())
    }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove(&mut self, path: &Path) -> io::Result<()>;
    /// Create one directory; its parent must exist.
    fn create_dir(&mut self, path: &Path) -> io::Result<()>;
    /// Create a directory and any missing ancestors within this backend.
    fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        default_create_dir_all(self, path)
    }
    /// Prepare a directory for publication. Sync the entry of each directory
    /// that could be new. Known existing directories must already be durable.
    /// With `required` false, defer creation errors to the eventual file open.
    /// A failed directory sync always stops the write.
    fn prepare_write_dir(&mut self, path: &Path, required: bool) -> io::Result<()> {
        let create = |fs: &mut Self, dir: &Path| match fs.create_dir_all(dir) {
            Ok(()) => Ok(true),
            Err(error) if required => Err(error),
            Err(_) => Ok(false),
        };
        let mut missing = Vec::new();
        for dir in path.ancestors() {
            if dir.as_os_str().is_empty() {
                break;
            }
            match self.stat(dir) {
                Ok(meta) if meta.kind == FileKind::Directory => break,
                Ok(_) => return create(self, path).map(drop),
                /*
                 * A failed lookup can still be followed by a successful
                 * mkdir. Keep its barrier even if the lookup was transient.
                 */
                Err(_) if dir.parent().is_some() => missing.push(dir),
                Err(_) => break, // A filesystem root has no parent entry to create.
            }
        }
        for dir in missing.into_iter().rev() {
            if !create(self, dir)? {
                break;
            }
            let parent = dir
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            if let Err(error) = self.sync_dir(parent) {
                /*
                 * Leave the directory in place. A concurrent writer may already use it.
                 * Retry a transient failure but still report the original error.
                 */
                let _ = self.sync_dir(parent);
                return Err(error);
            }
        }
        Ok(())
    }
    /// Remove an empty directory.
    fn remove_dir(&mut self, path: &Path) -> io::Result<()>;
    /// Make the directory's current entries durable.
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()>;

    /// Hold an exclusive lock on an open file until it is closed, waiting
    /// for other processes to release theirs. A single-process filesystem
    /// needs no lock.
    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        let _ = fd;
        Ok(())
    }

    /// Atomically move a file to a vacant destination, refusing a collision.
    fn rename_new(&mut self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Acquire an exclusive lock without waiting; fails with
    /// `ErrorKind::WouldBlock` when another descriptor already holds it.
    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        let _ = fd;
        Ok(())
    }

    /// Return a usable path independent of later working-directory changes.
    /// Keep the final filename, whose identity is checked separately.
    fn anchored_path(&mut self, path: &Path) -> io::Result<PathBuf> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.canonical(parent)?.join(name))
    }

    /// Reject a writable log symlink: its companion files would be opened
    /// under a different name from the target's log family.
    fn validate_log_path(&mut self, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Where a path really leads, the same for every spelling of one file or
    /// directory: `.` and `..` resolved and symbolic links followed. Fails
    /// when the path does not exist.
    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_owned())
    }

    /// Where `path` leads now, or where it would lead after creating missing
    /// normal directory components. Fails on any canonicalization error other
    /// than a genuinely missing tail component.
    fn canonical_planned(&mut self, path: &Path) -> io::Result<PathBuf> {
        default_canonical_planned(self, path)
    }

    /// Stable filesystem identity of an existing file or directory at `path`.
    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Byte length of the open file, including after a rename.
    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        let _ = fd;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Optional size estimate for buffering a whole-file read. Only opt in
    /// when observing the length requires no application callbacks.
    fn read_size_hint(&mut self, _fd: Fd) -> Option<u64> {
        None
    }

    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        let _ = fd;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Create an independent private clone at a previously absent name.
    /// Unsupported backends leave the name untouched and return None.
    fn clone_new_in_dir(&mut self, _src: Fd, _dir: DirFd, _name: &OsStr) -> io::Result<Option<Fd>> {
        Ok(None)
    }

    /// Like `clone_new_in_dir`, but only when the result can stand in for
    /// writing the data to a fresh file. The caller sets its final mode.
    fn clone_data_in_dir(&mut self, _src: Fd, _dir: DirFd, _name: &OsStr) -> io::Result<Option<Fd>> {
        Ok(None)
    }

    /// Open an existing directory so later operations can stay pinned to that
    /// directory inode even if paths change concurrently.
    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        let _ = path;
        Err(io::ErrorKind::Unsupported.into())
    }

    fn close_dir(&mut self, dir: DirFd) -> io::Result<()> {
        let _ = dir;
        Err(io::ErrorKind::Unsupported.into())
    }

    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        let _ = dir;
        Err(io::ErrorKind::Unsupported.into())
    }

    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        let _ = (dir, name, mode);
        Err(io::ErrorKind::Unsupported.into())
    }

    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir(dir, name.to_str().ok_or(io::ErrorKind::InvalidInput)?, mode)
    }

    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        let _ = (dir, name);
        Err(io::ErrorKind::Unsupported.into())
    }

    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        self.stat_in_dir(dir, name.to_str().ok_or(io::ErrorKind::InvalidInput)?)
    }

    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        let _ = (dir, name);
        Err(io::ErrorKind::Unsupported.into())
    }

    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        self.identity_in_dir(dir, name.to_str().ok_or(io::ErrorKind::InvalidInput)?)
    }

    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        let _ = (dir, from, to);
        Err(io::ErrorKind::Unsupported.into())
    }

    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        self.rename_in_dir(dir, from.to_str().ok_or(io::ErrorKind::InvalidInput)?, to.to_str().ok_or(io::ErrorKind::InvalidInput)?)
    }

    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        let _ = (dir, name);
        Err(io::ErrorKind::Unsupported.into())
    }

    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        self.remove_in_dir(dir, name.to_str().ok_or(io::ErrorKind::InvalidInput)?)
    }

    /// Set Unix permissions on the actual open file before publishing its name.
    fn set_fd_permissions(&mut self, _fd: Fd, _mode: u32) -> io::Result<()> { Ok(()) }

    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        let _ = dir;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// A stamp identifying the contents of an open file: it changes when
    /// the file is written or replaced, so caches keyed by it never serve
    /// another version's bytes. 0 means unknown, and nothing is cached.
    fn version(&mut self, fd: Fd) -> io::Result<u64> {
        let _ = fd;
        Ok(0)
    }

    /// Non-following status of `path`: distinguishes regular files, directories,
    /// symbolic links (returning their raw link target), and unsupported OS entries.
    fn entry_status(&mut self, path: &Path) -> io::Result<EntryStatus> {
        Ok(match self.stat(path)?.kind {
            FileKind::File => EntryStatus::File,
            FileKind::Directory => EntryStatus::Directory,
        })
    }

    /// Create a symbolic link at `link` pointing to `target`, when supported.
    fn create_symlink(&mut self, target: &Path, link: &Path) -> io::Result<()> {
        let _ = (target, link);
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Unix permission mode bits (`st_mode & 0o7777`), when supported.
    fn permissions(&mut self, path: &Path) -> io::Result<Option<u32>> {
        let _ = path;
        Ok(None)
    }

    /// Set Unix permission mode bits on `path`, when supported.
    fn set_permissions(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        let _ = (path, mode);
        Ok(())
    }

    /// Whether this process can remove entries inside directory `path`
    /// (directly, or by relaxing permissions when it owns the directory).
    fn can_remove_dir_contents(&mut self, path: &Path) -> io::Result<bool> {
        let _ = path;
        Ok(true)
    }

    /// The whole file as a region that stays readable while it is held,
    /// even after the file is closed, replaced or removed. This default
    /// reads the file into memory.
    fn map(&mut self, path: &Path) -> io::Result<Arc<dyn Region>> {
        let fd = self.open(path, OpenMode::Read)?;
        let read = read_fd(self, fd);
        self.close(fd)?;
        read.map(|bytes| Arc::new(bytes) as Arc<dyn Region>)
    }
}

fn unknown_descriptor() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "unknown file descriptor")
}

fn validate_entry_name(name: impl AsRef<OsStr>) -> io::Result<()> {
    let name = name.as_ref();
    let bytes = name.as_encoded_bytes();
    if name.is_empty() || name == "." || name == ".." || bytes.contains(&b'/') || bytes.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid directory entry name"));
    }
    Ok(())
}

/// Resolve `path` component by component so existing prefixes (including
/// symlinks) are canonicalized by the backend while missing normal components
/// cancel with trailing `..` segments without creating directories first.
pub(crate) fn default_canonical_planned<F: FileSystem + ?Sized>(fs: &mut F, path: &Path) -> io::Result<PathBuf> {
    match fs.canonical(path) {
        Ok(canon) => return Ok(canon),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        Err(_) => {}
    }
    let mut existing = PathBuf::new();
    let mut missing: Vec<OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                existing = PathBuf::from(prefix.as_os_str());
                missing.clear();
            }
            Component::RootDir => {
                existing.push(Path::new("/"));
                existing = fs.canonical(&existing)?;
                missing.clear();
            }
            Component::CurDir => {
                if existing.as_os_str().is_empty() {
                    existing = fs.canonical(Path::new("."))?;
                }
            }
            Component::Normal(name) => {
                if existing.as_os_str().is_empty() {
                    existing = fs.canonical(Path::new("."))?;
                }
                if missing.is_empty() {
                    let candidate = existing.join(name);
                    match fs.canonical(&candidate) {
                        Ok(canon) => existing = canon,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push(name.to_owned()),
                        Err(e) => return Err(e),
                    }
                } else {
                    missing.push(name.to_owned());
                }
            }
            Component::ParentDir => {
                if existing.as_os_str().is_empty() {
                    existing = fs.canonical(Path::new("."))?;
                }
                if missing.pop().is_none() {
                    existing = fs.canonical(&existing.join(".."))?;
                }
            }
        }
    }
    if existing.as_os_str().is_empty() {
        existing = fs.canonical(Path::new("."))?;
    }
    for part in missing {
        existing.push(part);
    }
    Ok(existing)
}

/// Read a whole file through an open directory handle.
pub fn read_in_dir(fs: &mut dyn FileSystem, dir: DirFd, name: &str) -> io::Result<Vec<u8>> {
    let fd = fs.open_in_dir(dir, name, OpenMode::Read)?;
    read_and_close(fs, fd)
}

fn temp_prefix(name: &OsStr) -> &str {
    name.to_str()
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
        .unwrap_or("file")
}

fn create_temp_in_dir(fs: &mut dyn FileSystem, dir: DirFd, name: &str) -> io::Result<(String, Fd)> {
    loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = format!(".{name}.{}.{n}.tmp", std::process::id());
        match fs.open_in_dir(dir, &temp, OpenMode::CreateNew) {
            Ok(fd) => return Ok((temp, fd)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Replace one file inside an already-opened directory handle: write and sync
/// a temporary sibling, rename it over `name`, then sync the directory.
pub fn publish_in_dir(fs: &mut dyn FileSystem, dir: DirFd, name: &str, bytes: &[u8]) -> io::Result<()> {
    publish_in_dir_using(fs, dir, OsStr::new(name), |files, fd| write_all(files, fd, bytes))
}

pub(crate) fn publish_in_dir_using(fs: &mut dyn FileSystem, dir: DirFd, name: &OsStr,
    write: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<()> {
    validate_entry_name(name)?;
    let (temp, fd) = create_temp_in_dir(fs, dir, temp_prefix(name))?;
    let written = write(fs, fd).and_then(|()| fs.sync_file(fd));
    let closed = fs.close(fd);
    if let Err(err) = written.and(closed).and_then(|()| fs.rename_in_dir_os(dir, OsStr::new(&temp), name)) {
        let _ = fs.remove_in_dir(dir, &temp);
        return Err(err);
    }
    fs.sync_open_dir(dir).map_err(|err| io::Error::new(
        err.kind(), format!("file was published but directory sync failed: {err}"),
    ))
}

/// Publish an independently writable, descriptor-pinned copy. The source
/// can never be a hard link to the new generation. Unsupported is the
/// only result that allows a fallback to ordinary streamed publication.
pub(crate) fn publish_clone(files: &mut dyn FileSystem, src: Fd, dir: DirFd, name: &OsStr,
    finish: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<bool> {
    if !stage_clone(files, src, dir, name, finish)? { return Ok(false); }
    files.sync_open_dir(dir)?;
    Ok(true)
}

/// As for replace_using, the owner of the private generation must sync
/// its directory before publishing any intent referencing the result.
pub(crate) fn stage_clone(files: &mut dyn FileSystem, src: Fd, dir: DirFd, name: &OsStr,
    finish: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<bool> {
    stage_clone_using(files, dir, name, |fs, tmp| fs.clone_new_in_dir(src, dir, tmp), finish)
}

pub(crate) fn stage_data_clone(files: &mut dyn FileSystem, src: Fd, dir: DirFd, name: &OsStr,
    finish: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<bool> {
    stage_clone_using(files, dir, name, |fs, tmp| fs.clone_data_in_dir(src, dir, tmp), finish)
}

fn stage_clone_using(files: &mut dyn FileSystem, dir: DirFd, name: &OsStr,
    mut create: impl FnMut(&mut dyn FileSystem, &OsStr) -> io::Result<Option<Fd>>,
    finish: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<bool> {
    validate_entry_name(name)?;
    let (temp, fd) = loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = format!(".{}.{}.{n}.tmp", temp_prefix(name), std::process::id());
        match create(files, OsStr::new(&temp)) {
            Ok(Some(fd)) => break (temp, fd),
            Ok(None) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = finish(files, fd).and_then(|()| files.sync_file(fd));
    let closed = files.close(fd);
    if let Err(e) = written.and(closed).and_then(|()| files.rename_in_dir_os(dir, OsStr::new(&temp), name)) {
        let _ = files.remove_in_dir(dir, &temp);
        return Err(e);
    }
    Ok(true)
}

#[test]
fn private_clone_publication_propagates_failures_and_removes_temporaries() {
    let mut files = SimFs::default();
    let path = Path::new("/stage");
    files.create_dir(path);
    let dir = files.open_dir(path).unwrap();
    let dst = OsStr::new("column");
    for fault in [Fault::SyncFile, Fault::Rename, Fault::NoSpace { accept: 2 }] {
        files.fail_next(fault);
        let result = stage_clone_using(&mut files, dir, dst,
            |fs, tmp| fs.open_in_dir_os(dir, tmp, OpenMode::CreateNew).map(Some),
            |fs, fd| write_all(fs, fd, b"data"));
        assert!(result.is_err());
        assert!(files.list(path).unwrap().is_empty());
    }
    assert!(!stage_clone_using(&mut files, dir, dst, |_, _| Ok(None), |_, _| unreachable!()).unwrap());
    let error = stage_clone_using(&mut files, dir, dst,
        |_, _| Err(io::ErrorKind::StorageFull.into()), |_, _| unreachable!()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::StorageFull);
    assert!(files.list(path).unwrap().is_empty());
}

/// Acquire an exclusive blocking lock on `path`, verifying that the locked
/// inode is still linked at `path` so unlinking a released lock cannot race.
pub fn acquire_path_lock(fs: &mut dyn FileSystem, path: &Path) -> io::Result<Fd> {
    lock_current_path(fs, path, false)
}

/// Nonblocking counterpart to [`acquire_path_lock`].
pub fn try_acquire_path_lock(fs: &mut dyn FileSystem, path: &Path) -> io::Result<Fd> {
    lock_current_path(fs, path, true)
}

fn lock_current_path(fs: &mut dyn FileSystem, path: &Path, nonblocking: bool) -> io::Result<Fd> {
    loop {
        let fd = fs.open(path, OpenMode::ReadWrite)?;
        let locked = if nonblocking { fs.try_lock(fd) } else { fs.lock(fd) };
        let current = locked.and_then(|()| {
            let named = match fs.identity(path) {
                Ok(id) => id,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(true),
                Err(e) => return Err(e),
            };
            match fs.fd_identity(fd) {
                Ok(id) => Ok(id == named),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => Ok(true),
                Err(e) => Err(e),
            }
        });
        match current {
            Ok(true) => return Ok(fd),
            // The name changed while waiting. Retry against its new owner.
            Ok(false) => fs.close(fd)?,
            Err(e) => { let _ = fs.close(fd); return Err(e); }
        }
    }
}

/// Release a transient lock obtained with [`acquire_path_lock`], unlinking its
/// file before releasing the lock descriptor.
pub fn release_path_lock(fs: &mut dyn FileSystem, path: &Path, fd: Fd) {
    let _ = fs.remove(path);
    let _ = fs.close(fd);
}

/// Read a whole file through descriptor operations.
pub fn read_file(fs: &mut dyn FileSystem, path: &Path) -> io::Result<Vec<u8>> {
    let fd = fs.open(path, OpenMode::Read)?;
    read_and_close(fs, fd)
}

/// Read from offset zero through EOF. The caller retains the descriptor
/// and any lock on it, including when a read fails.
pub(crate) fn read_fd<F: FileSystem + ?Sized>(fs: &mut F, fd: Fd) -> io::Result<Vec<u8>> {
    let hint = fs.read_size_hint(fd).and_then(|n| usize::try_from(n).ok());
    read_with_hint(fs, fd, hint.unwrap_or(usize::MAX))
}

fn read_with_hint<F: FileSystem + ?Sized>(fs: &mut F, fd: Fd, hint: usize) -> io::Result<Vec<u8>> {
    const CHUNK: usize = 64 * 1024;
    let mut out = Vec::new();
    let mut buf = vec![0; hint.clamp(64, CHUNK)];
    loop {
        let n = fs.read_at(fd, out.len() as u64, &mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        /*
         * The size can change. Use it to cap a growth step only when
         * this read would otherwise double the allocation past the hint.
         */
        if out.capacity() - out.len() < n
            && out.len() + n <= hint
            && hint < out.capacity().saturating_mul(2)
        {
            out.reserve_exact(hint - out.len());
        }
        out.extend_from_slice(&buf[..n]);
        if buf.len() < CHUNK && out.len() > hint {
            buf.resize(CHUNK, 0);
        }
    }
}

fn read_and_close(fs: &mut dyn FileSystem, fd: Fd) -> io::Result<Vec<u8>> {
    let result = read_fd(fs, fd);
    let closed = fs.close(fd);
    let bytes = result?;
    closed?;
    Ok(bytes)
}

#[test]
fn size_hints_neither_end_a_read_nor_authorize_an_unbounded_reservation() {
    let mut files = SimFs::new();
    let path = Path::new("/data");
    let payload: Vec<u8> = (0..160001).map(|i| (i % 251) as u8).collect();
    publish(&mut files, path, &payload).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    for hint in [0, 1, 120, 65537, payload.len(), 1 << 29, usize::MAX] {
        let bytes = read_with_hint(&mut files, fd, hint).unwrap();
        assert_eq!(bytes, payload);
        assert!(bytes.capacity() <= payload.len() * 2);
        files.fail_nth(Fault::Read, 1);
        assert!(read_with_hint(&mut files, fd, hint).is_err());
    }
    files.close(fd).unwrap();
}

#[test]
fn reading_just_past_a_chunk_does_not_double_retained_space() {
    let mut files = SimFs::new();
    let path = Path::new("/data");
    for len in [65537, 131073, 1048577] {
        let payload = vec![0x7f; len];
        publish(&mut files, path, &payload).unwrap();
        let bytes = read_file(&mut files, path).unwrap();
        assert_eq!(bytes, payload);
        assert!(bytes.capacity() < len + 4096);
    }
}

#[test]
fn whole_file_reads_close_on_success_and_after_a_partial_read_error() {
    let mut files = SimFs::new();
    let root = Path::new("/data");
    let path = root.join("file");
    files.create_dir(root);
    let dir = files.open_dir(root).unwrap();
    for len in [0, 1, 4095, 4096, 4097, 65535, 65536, 65537, 150001] {
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        publish(&mut files, &path, &payload).unwrap();
        for route in 0..3 {
            let read = |files: &mut SimFs| match route {
                0 => read_file(files, &path),
                1 => read_in_dir(files, dir, "file"),
                _ => files.map(&path).map(|region| region.bytes().to_vec()),
            };
            for skip in 0..=usize::from(len != 0) {
                files.fail_nth(Fault::Read, skip);
                assert!(read(&mut files).is_err());
                assert!(files.state().open.is_empty());
            }
            assert_eq!(read(&mut files).unwrap(), payload);
            assert!(files.state().open.is_empty());
        }
    }
    files.close_dir(dir).unwrap();
}

/// Append all of `bytes`.
pub fn write_all(fs: &mut dyn FileSystem, fd: Fd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match fs.write(fd, bytes)? {
            0 => return Err(io::ErrorKind::WriteZero.into()),
            n => bytes = &bytes[n..],
        }
    }
    Ok(())
}

fn default_create_dir_all<F: FileSystem + ?Sized>(fs: &mut F, path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() || fs.stat(path).is_ok_and(|m| m.kind == FileKind::Directory) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        default_create_dir_all(fs, parent)?;
    }
    match fs.create_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// Backends with only positional reads can still report the length of the
/// pinned file. Avoid a pathname stat because the name can be republished.
pub(crate) fn descriptor_len(files: &mut dyn FileSystem, fd: Fd) -> io::Result<u64> {
    match files.file_len(fd) {
        Err(e) if e.kind() == io::ErrorKind::Unsupported => {}
        result => return result,
    }
    let mut byte = [0];
    let mut low = 0;
    let mut high = 1u64;
    while files.read_at(fd, high, &mut byte)? != 0 {
        low = high.checked_add(1).ok_or(io::ErrorKind::InvalidData)?;
        high = high.saturating_mul(2);
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if files.read_at(fd, middle, &mut byte)? == 0 {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(low)
}

/// Create a directory and any missing ancestors.
pub fn create_dir_all(fs: &mut dyn FileSystem, path: &Path) -> io::Result<()> {
    fs.create_dir_all(path)
}

/// File verbs report open errors against the requested file, even if a
/// parent could not be created.
pub(crate) fn prepare_file_parent(fs: &mut dyn FileSystem, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs.prepare_write_dir(parent, false)?;
    }
    Ok(())
}

/// Remove a directory and everything in it without following symbolic links.
pub fn remove_dir_all(fs: &mut dyn FileSystem, path: &Path) -> io::Result<()> {
    if matches!(fs.entry_status(path)?, EntryStatus::Directory)
        && let Some(mode) = fs.permissions(path)?
        && (mode & 0o700) != 0o700
    {
        /*
         * Relax owner rwx on owned staging/backup directories before removing
         * their contents; ignore EPERM here so a non-owned writable directory
         * still proceeds and any real refusal surfaces from list/remove below.
         */
        let _ = fs.set_permissions(path, (mode & 0o7777) | 0o700);
    }
    for name in fs.list_os(path)? {
        let child = path.join(&name);
        match fs.entry_status(&child)? {
            EntryStatus::Directory => remove_dir_all(fs, &child)?,
            EntryStatus::File | EntryStatus::Symlink(_) | EntryStatus::Unsupported => fs.remove(&child)?,
        }
    }
    fs.remove_dir(path)
}

/// The C library's text for an error, as q reports it after `OS reports:`.
pub fn os_message(error: &io::Error) -> String {
    use io::ErrorKind::*;
    if error.raw_os_error().is_some() {
        let text = error.to_string();
        return match text.find(" (os error") {
            Some(end) => text[..end].to_owned(),
            None => text,
        };
    }
    match error.kind() {
        NotFound => "No such file or directory".into(),
        AlreadyExists => "File exists".into(),
        PermissionDenied => "Permission denied".into(),
        DirectoryNotEmpty => "Directory not empty".into(),
        StorageFull => "No space left on device".into(),
        IsADirectory => "Is a directory".into(),
        NotADirectory => "Not a directory".into(),
        _ => error.to_string(),
    }
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_temp(fs: &mut dyn FileSystem, parent: &Path, name: &str) -> io::Result<(PathBuf, Fd)> {
    loop {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        // Hidden names are skipped when a directory is opened as a database.
        let temp = parent.join(format!(".{name}.{}.{n}.tmp", std::process::id()));
        match fs.open(&temp, OpenMode::CreateNew) {
            Ok(fd) => return Ok((temp, fd)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Make a fully initialized, already locked marker visible without replacing
/// an existing entry. Custom single-process backends can omit exclusive rename.
pub(crate) fn create_marked_lock(fs: &mut dyn FileSystem, path: &Path, marker: &[u8]) -> io::Result<Fd> {
    let (temp, fd) = create_temp(fs, &parent_of(path), "krustdb-lock")?;
    let initialize = |fs: &mut dyn FileSystem, fd| {
        fs.lock(fd)?;
        write_all(fs, fd, marker)?;
        fs.sync_file(fd)
    };
    let result = initialize(fs, fd).and_then(|()| fs.rename_new(&temp, path));
    match result {
        Ok(()) => Ok(fd),
        Err(error) => {
            let _ = fs.remove(&temp);
            let _ = fs.close(fd);
            if error.kind() != io::ErrorKind::Unsupported {
                return Err(error);
            }
            let fd = fs.open(path, OpenMode::CreateNew)?;
            if let Err(error) = initialize(fs, fd) {
                release_path_lock(fs, path, fd);
                return Err(error);
            }
            Ok(fd)
        }
    }
}

/// Replace one file: write and sync a temporary sibling, rename it over the
/// old name, then sync the parent directory. A failure before the rename
/// leaves the old file in place and removes the temporary file. A failure
/// of the final directory sync leaves the durability of the new name unknown.
pub fn publish(fs: &mut dyn FileSystem, path: &Path, bytes: &[u8]) -> io::Result<()> {
    publish_with_mode(fs, path, bytes, None)
}

/// Like [`publish`], additionally preserving `mode` (Unix permission bits) on
/// the temporary sibling before it becomes visible at `path`.
pub fn publish_with_mode(fs: &mut dyn FileSystem, path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    publish_using(fs, path, mode, |files, fd| write_all(files, fd, bytes))
}

pub(crate) fn publish_using(fs: &mut dyn FileSystem, path: &Path, mode: Option<u32>,
    write: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<()> {
    let parent = replace_using(fs, path, mode, write)?;
    fs.sync_dir(parent).map_err(|err| io::Error::new(
        err.kind(), format!("file was published but directory sync failed: {err}"),
    ))
}

/// Stage, fsync and rename one file. The caller must sync the returned
/// parent before acknowledging the replacement or retiring its predecessor.
pub(crate) fn replace_using<'a>(fs: &mut dyn FileSystem, path: &'a Path, mode: Option<u32>,
    write: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<()>) -> io::Result<&'a Path> {
    let raw_name = path.file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    #[cfg(unix)]
    if let Err(e) = fs.stat(path)
        && e.raw_os_error() == Some(libc::EILSEQ)
    {
        return Err(e);
    }
    let name = temp_prefix(raw_name);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let (temp, fd) = create_temp(fs, parent, name)?;
    let written = (|| -> io::Result<()> {
        if let Some(m) = mode {
            /*
             * Tighten permissions before writing sensitive bytes while keeping
             * owner-write access until the final mode is applied.
             */
            fs.set_permissions(&temp, (m & 0o777) | 0o200)?;
        }
        write(fs, fd)?;
        fs.sync_file(fd)?;
        if let Some(m) = mode {
            fs.set_permissions(&temp, m)?;
        }
        Ok(())
    })();
    let closed = fs.close(fd);
    if let Err(err) = written.and(closed).and_then(|()| fs.rename(&temp, path)) {
        // A failed cleanup leaves a hidden temporary file; the old file is intact either way.
        let _ = fs.remove(&temp);
        return Err(err);
    }
    Ok(parent)
}

/// The local operating-system filesystem. Relative paths resolve against
/// the process's working directory.
#[derive(Default)]
pub struct RealFs {
    open: HashMap<u64, File>,
    #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
    scan: bool,
    #[cfg(any(unix, windows))]
    dirs: HashMap<u64, File>,
    #[cfg(unix)]
    locked: HashSet<u64>,
    next: u64,
}

impl RealFs {
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumer will read the entire mapped file during this operation.
    #[cfg(feature = "sql")]
    pub(crate) fn scan() -> Self {
        Self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            scan: true,
            ..Self::default()
        }
    }

    fn file(&mut self, fd: Fd) -> io::Result<&mut File> {
        self.open.get_mut(&fd.0).ok_or_else(unknown_descriptor)
    }

    // A hint for sparse reads on a descriptor already opened by this scan.
    #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn advise_read(&mut self, fd: Fd, offset: u64, len: usize) {
        if let Ok(file) = self.file(fd) { Self::read_ahead(file, offset, len); }
    }

    /// Give the OS a bounded head start on an input already selected by
    /// a scan. Opening and validating the real input is still mandatory.
    #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn advise_file(path: &Path) {
        if let Ok(file) = File::open(path) && let Ok(meta) = file.metadata()
            && meta.len() >= 64 << 10
        {
            Self::read_ahead(&file, 0, meta.len().min(16 << 20) as usize);
        }
    }

    // Read-ahead is advisory. The real read and all its integrity checks
    // still run, even on filesystems that do not support this hint.
    #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
    fn read_ahead(file: &File, offset: u64, len: usize) {
        use std::os::fd::AsRawFd;
        if len == 0 { return; }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: the descriptor remains open. No pointers are passed.
            unsafe {
                libc::posix_fadvise(file.as_raw_fd(), offset as _, len as _, libc::POSIX_FADV_WILLNEED);
            }
        }
        #[cfg(target_os = "macos")]
        if let (Ok(ra_offset), Ok(ra_count)) = (i64::try_from(offset), i32::try_from(len)) {
            let advice = libc::radvisory { ra_offset, ra_count };
            // SAFETY: F_RDADVISE copies the range while both it and
            // the descriptor are live.
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_RDADVISE, &raw const advice); }
        }
    }

    #[cfg(any(unix, windows))]
    fn dir_file(&mut self, dir: DirFd) -> io::Result<&mut File> {
        self.dirs.get_mut(&dir.0).ok_or_else(unknown_descriptor)
    }

    #[cfg(unix)]
    fn stat_at(&mut self, dir: DirFd, name: &OsStr) -> io::Result<libc::stat> {
        use std::os::fd::AsRawFd;
        let name = cstring_name(name)?;
        let fd = self.dir_file(dir)?.as_raw_fd();
        let mut st = std::mem::MaybeUninit::zeroed();
        // SAFETY: the directory stays open, name is NUL-terminated and st is writable.
        if unsafe { libc::fstatat(fd, name.as_ptr(), st.as_mut_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstatat initialized the result in the zeroed buffer.
        Ok(unsafe { st.assume_init() })
    }
}

#[cfg(unix)]
fn cstring_path(path: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(path.as_os_str().as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

#[cfg(unix)]
fn cstring_name(name: impl AsRef<OsStr>) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    let name = name.as_ref();
    validate_entry_name(name)?;
    CString::new(name.as_bytes()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "name contains NUL"))
}

#[cfg(unix)]
fn unix_file_id(meta: &fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId { backend: 0, dev: meta.dev(), ino: meta.ino() }
}

fn retry<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/*
 * fclonefileat copies extended attributes. Decline files with metadata
 * a streamed copy would drop. The system provenance tag is harmless only
 * when it already matches the freshly created private directory.
 */
#[cfg(target_os = "macos")]
fn plain_clone_metadata(fs: &RealFs, fd: Fd, dir: DirFd) -> io::Result<bool> {
    let file = fs.open.get(&fd.0).ok_or_else(unknown_descriptor)?;
    let parent = fs.dirs.get(&dir.0).ok_or_else(unknown_descriptor)?;
    use std::os::{fd::AsRawFd, macos::fs::MetadataExt};
    fn provenance(file: &File) -> Option<([u8; 64], usize)> {
        let mut keys = [0u8; 64];
        // SAFETY: the file stays open and the writable array spans the requested size.
        let n = unsafe { libc::flistxattr(file.as_raw_fd(), keys.as_mut_ptr().cast(), keys.len(), 0) };
        let keys = keys.get(..usize::try_from(n).ok()?)?;
        if keys.is_empty() { return Some(([0; 64], 0)); }
        let key = c"com.apple.provenance";
        if keys != key.to_bytes_with_nul() { return None; }
        let mut bytes = [0u8; 64];
        // SAFETY: valid descriptor, NUL-terminated key and live output buffer.
        let size = unsafe { libc::fgetxattr(file.as_raw_fd(), key.as_ptr(), bytes.as_mut_ptr().cast(), bytes.len(), 0, 0) };
        (size > 0 && size as usize <= bytes.len()).then_some((bytes, size as usize))
    }
    Ok(file.metadata()?.st_flags() == 0 &&
        provenance(file).is_some_and(|p| provenance(parent).as_ref() == Some(&p)))
}

impl FileSystem for RealFs {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> {
        let file = match mode {
            OpenMode::Read => File::open(path)?,
            OpenMode::CreateNew => OpenOptions::new().write(true).create_new(true).open(path)?,
            OpenMode::ReadWrite => OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?,
        };
        self.next += 1;
        self.open.insert(self.next, file);
        Ok(Fd(self.next))
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn clone_new_in_dir(&mut self, src: Fd, dir: DirFd, name: &OsStr) -> io::Result<Option<Fd>> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let name = cstring_name(name)?;
        let parent = self.dir_file(dir)?.as_raw_fd();
        let source = self.file(src)?;
        if !source.metadata()?.is_file() { return Ok(None); }
        let source = source.as_raw_fd();
        let unsupported = |e: &io::Error| matches!(e.raw_os_error(),
            Some(libc::EXDEV | libc::ENOTSUP | libc::ENOTTY | libc::ENOSYS | libc::EINVAL));
        #[cfg(target_os = "macos")]
        let raw = {
            const CLONE_NOOWNERCOPY: u32 = 2;
            // SAFETY: pinned open file/directory, checked NUL-terminated leaf name.
            if unsafe { libc::fclonefileat(source, parent, name.as_ptr(), CLONE_NOOWNERCOPY) } != 0 {
                let err = io::Error::last_os_error();
                return if unsupported(&err) { Ok(None) } else { Err(err) };
            }
            // SAFETY: as above. Never create a replacement if the clone vanished.
            let fd = unsafe { libc::openat(parent, name.as_ptr(), libc::O_RDWR | libc::O_NOFOLLOW | libc::O_CLOEXEC) };
            if fd < 0 {
                let err = io::Error::last_os_error();
                // SAFETY: remove only the private name created above.
                unsafe { libc::unlinkat(parent, name.as_ptr(), 0); }
                return Err(err);
            }
            fd
        };
        #[cfg(target_os = "linux")]
        let raw = {
            // SAFETY: pinned directory and validated single-component name.
            let fd = unsafe { libc::openat(parent, name.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC, 0o600 as libc::c_uint) };
            if fd < 0 { return Err(io::Error::last_os_error()); }
            // SAFETY: both descriptors remain open across the ioctl.
            if unsafe { libc::ioctl(fd, libc::FICLONE, source) } != 0 {
                let err = io::Error::last_os_error();
                // SAFETY: fd and its private name were created above.
                unsafe { libc::close(fd); }
                if unsafe { libc::unlinkat(parent, name.as_ptr(), 0) } != 0 { return Err(io::Error::last_os_error()); }
                return if unsupported(&err) { Ok(None) } else { Err(err) };
            }
            fd
        };
        self.next += 1;
        // SAFETY: the successful exclusive create or reopen returned an owned descriptor.
        self.open.insert(self.next, unsafe { File::from_raw_fd(raw) });
        Ok(Some(Fd(self.next)))
    }

    #[cfg(target_os = "linux")]
    fn clone_data_in_dir(&mut self, src: Fd, dir: DirFd, name: &OsStr) -> io::Result<Option<Fd>> {
        // FICLONE copies only data into a freshly created destination.
        self.clone_new_in_dir(src, dir, name)
    }

    #[cfg(target_os = "macos")]
    fn clone_data_in_dir(&mut self, src: Fd, dir: DirFd, name: &OsStr) -> io::Result<Option<Fd>> {
        use std::{fs::FileTimes, os::macos::fs::FileTimesExt, time::SystemTime};
        if !plain_clone_metadata(self, src, dir)? { return Ok(None); }
        let Some(fd) = self.clone_new_in_dir(src, dir, name)? else { return Ok(None) };
        let now = SystemTime::now();
        let times = FileTimes::new().set_created(now).set_modified(now).set_accessed(now);
        let prepare = (|| {
            if !plain_clone_metadata(self, fd, dir)? {
                return Err(io::Error::other("column metadata changed during clone"));
            }
            self.file(fd)?.set_times(times)
        })();
        if let Err(error) = prepare {
            let _ = self.close(fd);
            let _ = self.remove_in_dir_os(dir, name);
            return Err(error);
        }
        Ok(Some(fd))
    }

    fn rename_new(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        #[cfg(any(target_vendor = "apple", target_os = "linux"))]
        {
            let from = cstring_path(from)?;
            let to = cstring_path(to)?;
            #[cfg(target_vendor = "apple")]
            let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
            #[cfg(target_os = "linux")]
            let status = unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, from.as_ptr(),
                libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
            if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            #[link(name = "kernel32")]
            unsafe extern "system" { fn MoveFileW(from: *const u16, to: *const u16) -> i32; }
            let wide = |p: &Path| -> io::Result<Vec<u16>> {
                let mut name: Vec<_> = p.as_os_str().encode_wide().collect();
                if name.contains(&0) { return Err(io::ErrorKind::InvalidInput.into()); }
                name.push(0);
                Ok(name)
            };
            let (from, to) = (wide(from)?, wide(to)?);
            if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
        }
        #[cfg(not(any(target_vendor = "apple", target_os = "linux", windows)))]
        {
            fs::hard_link(from, to)?;
            if let Err(error) = fs::remove_file(from) {
                let _ = fs::remove_file(to);
                return Err(error);
            }
            Ok(())
        }
    }

    fn read_next(&mut self, fd: Fd, _consumed: u64, buf: &mut [u8]) -> io::Result<usize> {
        let file = self.file(fd)?;
        retry(|| file.read(buf))
    }

    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let file = self.file(fd)?;
        file.seek(SeekFrom::Start(offset))?;
        retry(|| file.read(buf))
    }

    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize> {
        let file = self.file(fd)?;
        file.seek(SeekFrom::End(0))?;
        retry(|| file.write(bytes))
    }

    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> {
        self.file(fd)?.set_len(len)
    }

    fn version(&mut self, fd: Fd) -> io::Result<u64> {
        let meta = self.file(fd)?.metadata()?;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()).hash(&mut hasher);
        }
        #[cfg(not(unix))]
        (meta.len(), meta.modified().ok()).hash(&mut hasher);
        Ok(hasher.finish() | 1)
    }

    fn sync_file(&mut self, fd: Fd) -> io::Result<()> {
        self.file(fd)?.sync_all()
    }

    fn close(&mut self, fd: Fd) -> io::Result<()> {
        let file = self.open.remove(&fd.0).ok_or_else(unknown_descriptor)?;
        #[cfg(unix)]
        if self.locked.remove(&fd.0) {
            use std::os::fd::AsRawFd;
            let raw = file.as_raw_fd();
            /*
             * Explicitly unlock before closing so a concurrent fork() in the
             * same process cannot briefly keep the flock alive until execve().
             */
            let _ = retry(|| if unsafe { libc::flock(raw, libc::LOCK_UN) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) });
        }
        drop(file);
        Ok(())
    }

    fn validate_log_path(&mut self, path: &Path) -> io::Result<()> {
        let meta = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "open a writable log by its target filename"));
        }
        Ok(())
    }

    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }

    fn canonical_planned(&mut self, path: &Path) -> io::Result<PathBuf> {
        match fs::canonicalize(path) {
            Ok(canon) => return Ok(canon),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            Err(_) => {}
        }
        let mut existing = PathBuf::new();
        let mut missing: Vec<OsString> = Vec::new();
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => {
                    existing = PathBuf::from(prefix.as_os_str());
                    missing.clear();
                }
                Component::RootDir => {
                    existing.push(Path::new("/"));
                    existing = fs::canonicalize(&existing)?;
                    missing.clear();
                }
                Component::CurDir => {
                    if existing.as_os_str().is_empty() {
                        existing = fs::canonicalize(".")?;
                    }
                }
                Component::Normal(name) => {
                    if existing.as_os_str().is_empty() {
                        existing = fs::canonicalize(".")?;
                    }
                    if missing.is_empty() {
                        let candidate = existing.join(name);
                        match fs::canonicalize(&candidate) {
                            Ok(canon) => existing = canon,
                            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                if fs::symlink_metadata(&candidate).is_ok() {
                                    return Err(e);
                                }
                                missing.push(name.to_owned());
                            }
                            Err(e) => return Err(e),
                        }
                    } else {
                        missing.push(name.to_owned());
                    }
                }
                Component::ParentDir => {
                    if existing.as_os_str().is_empty() {
                        existing = fs::canonicalize(".")?;
                    }
                    if missing.pop().is_none() {
                        existing = fs::canonicalize(existing.join(".."))?;
                    }
                }
            }
        }
        if existing.as_os_str().is_empty() {
            existing = fs::canonicalize(".")?;
        }
        for part in missing {
            existing.push(part);
        }
        Ok(existing)
    }

    #[cfg(unix)]
    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        Ok(unix_file_id(&fs::metadata(path)?))
    }

    #[cfg(windows)]
    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        windows::file_id(&windows::metadata_handle(path)?)
    }

    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        Ok(self.file(fd)?.metadata()?.len())
    }

    fn read_size_hint(&mut self, fd: Fd) -> Option<u64> {
        self.file_len(fd).ok()
    }

    #[cfg(windows)]
    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        windows::file_id(self.file(fd)?)
    }

    #[cfg(unix)]
    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        Ok(unix_file_id(&self.file(fd)?.metadata()?))
    }

    #[cfg(unix)]
    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        use std::os::fd::FromRawFd;
        let cpath = cstring_path(path)?;
        let raw = retry(|| {
            // SAFETY: cpath is a valid NUL-terminated path; O_DIRECTORY ensures a directory fd.
            let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
            if fd >= 0 { Ok(fd) } else { Err(io::Error::last_os_error()) }
        })?;
        // SAFETY: `raw` is a newly opened descriptor owned exclusively by this File.
        let file = unsafe { File::from_raw_fd(raw) };
        self.next += 1;
        self.dirs.insert(self.next, file);
        Ok(DirFd(self.next))
    }

    #[cfg(windows)]
    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        let file = windows::directory(path)?;
        self.next += 1;
        self.dirs.insert(self.next, file);
        Ok(DirFd(self.next))
    }

    #[cfg(windows)]
    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        windows::file_id(self.dir_file(dir)?)
    }

    #[cfg(windows)]
    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir_os(dir, OsStr::new(name), mode)
    }

    #[cfg(windows)]
    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        let file = windows::open(self.dir_file(dir)?, name, mode)?;
        self.next += 1;
        self.open.insert(self.next, file);
        Ok(Fd(self.next))
    }

    #[cfg(windows)]
    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        self.stat_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(windows)]
    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        windows::stat(self.dir_file(dir)?, name)
    }

    #[cfg(windows)]
    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        self.identity_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(windows)]
    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        windows::child_id(self.dir_file(dir)?, name)
    }

    #[cfg(windows)]
    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        self.rename_in_dir_os(dir, OsStr::new(from), OsStr::new(to))
    }

    #[cfg(windows)]
    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        windows::rename(self.dir_file(dir)?, from, to)
    }

    #[cfg(windows)]
    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        self.remove_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(windows)]
    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        windows::remove(self.dir_file(dir)?, name)
    }

    #[cfg(windows)]
    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        windows::sync_dir(self.dir_file(dir)?)
    }

    #[cfg(any(unix, windows))]
    fn close_dir(&mut self, dir: DirFd) -> io::Result<()> {
        self.dirs.remove(&dir.0).map(drop).ok_or_else(unknown_descriptor)
    }

    #[cfg(unix)]
    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        Ok(unix_file_id(&self.dir_file(dir)?.metadata()?))
    }

    #[cfg(unix)]
    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir_os(dir, OsStr::new(name), mode)
    }

    #[cfg(unix)]
    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let cname = cstring_name(name)?;
        let dir_raw = self.dir_file(dir)?.as_raw_fd();
        let flags = match mode {
            OpenMode::Read => libc::O_RDONLY | libc::O_CLOEXEC,
            OpenMode::CreateNew => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            OpenMode::ReadWrite => libc::O_RDWR | libc::O_CREAT | libc::O_CLOEXEC,
        };
        let raw = retry(|| {
            // SAFETY: dir_raw is an open directory fd owned by RealFs; cname is NUL-terminated.
            let fd = unsafe { libc::openat(dir_raw, cname.as_ptr(), flags, 0o666 as libc::c_uint) };
            if fd >= 0 { Ok(fd) } else { Err(io::Error::last_os_error()) }
        })?;
        // SAFETY: `raw` is a newly opened descriptor owned exclusively by this File.
        let file = unsafe { File::from_raw_fd(raw) };
        self.next += 1;
        self.open.insert(self.next, file);
        Ok(Fd(self.next))
    }

    #[cfg(unix)]
    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        self.stat_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(unix)]
    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        let st = self.stat_at(dir, name)?;
        let kind = if (st.st_mode & libc::S_IFMT) == libc::S_IFDIR { FileKind::Directory } else { FileKind::File };
        Ok(Metadata { kind, len: st.st_size.max(0) as u64 })
    }

    #[cfg(unix)]
    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        self.identity_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(unix)]
    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        let st = self.stat_at(dir, name)?;
        // The native widths and signedness vary across Unix targets.
        Ok(FileId { backend: 0, dev: st.st_dev as _, ino: st.st_ino as _ })
    }

    #[cfg(unix)]
    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        self.rename_in_dir_os(dir, OsStr::new(from), OsStr::new(to))
    }

    #[cfg(unix)]
    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let cfrom = cstring_name(from)?;
        let cto = cstring_name(to)?;
        let dir_raw = self.dir_file(dir)?.as_raw_fd();
        // SAFETY: dir_raw is open and both names are NUL-terminated.
        if unsafe { libc::renameat(dir_raw, cfrom.as_ptr(), dir_raw, cto.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(unix)]
    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        self.remove_in_dir_os(dir, OsStr::new(name))
    }

    #[cfg(unix)]
    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let cname = cstring_name(name)?;
        let dir_raw = self.dir_file(dir)?.as_raw_fd();
        // SAFETY: dir_raw is open and cname is NUL-terminated.
        if unsafe { libc::unlinkat(dir_raw, cname.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    #[cfg(unix)]
    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        self.dir_file(dir)?.sync_all()
    }

    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        let meta = fs::metadata(path)?;
        let kind = if meta.is_dir() { FileKind::Directory } else { FileKind::File };
        Ok(Metadata { kind, len: meta.len() })
    }

    fn entry_status(&mut self, path: &Path) -> io::Result<EntryStatus> {
        let meta = fs::symlink_metadata(path)?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            Ok(EntryStatus::Symlink(fs::read_link(path)?))
        } else if ft.is_file() {
            Ok(EntryStatus::File)
        } else if ft.is_dir() {
            Ok(EntryStatus::Directory)
        } else {
            Ok(EntryStatus::Unsupported)
        }
    }

    #[cfg(unix)]
    fn create_symlink(&mut self, target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(unix)]
    fn permissions(&mut self, path: &Path) -> io::Result<Option<u32>> {
        use std::os::unix::fs::PermissionsExt;
        Ok(Some(fs::metadata(path)?.permissions().mode() & 0o7777))
    }

    #[cfg(unix)]
    fn set_fd_permissions(&mut self, fd: Fd, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        self.file(fd)?.set_permissions(fs::Permissions::from_mode(mode & 0o7777))
    }

    #[cfg(unix)]
    fn set_permissions(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    #[cfg(unix)]
    fn can_remove_dir_contents(&mut self, path: &Path) -> io::Result<bool> {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let meta = fs::symlink_metadata(path)?;
        #[cfg(target_os = "macos")]
        {
            use std::os::macos::fs::MetadataExt as MacMetadataExt;
            const UF_IMMUTABLE: u32 = 0x0000_0002;
            const SF_IMMUTABLE: u32 = 0x0002_0000;
            if (meta.st_flags() & (UF_IMMUTABLE | SF_IMMUTABLE)) != 0 {
                return Ok(false);
            }
        }
        let euid = unsafe { libc::geteuid() };
        if euid == 0 || meta.uid() == euid {
            return Ok(true);
        }
        if (meta.mode() & 0o1000) != 0 {
            return Ok(false);
        }
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
        Ok(unsafe { libc::access(cpath.as_ptr(), libc::W_OK | libc::X_OK) } == 0)
    }

    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> {
        let mut names = fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> {
        let mut names = fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        fs::create_dir(path)
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    #[cfg(windows)]
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        windows::sync_dir(&windows::directory(dir)?)
    }

    #[cfg(not(windows))]
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        File::open(dir)?.sync_all()
    }

    #[cfg(unix)]
    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let raw = self.file(fd)?.as_raw_fd();
        // SAFETY: an open descriptor this filesystem owns; released on close.
        retry(|| if unsafe { libc::flock(raw, libc::LOCK_EX) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) })?;
        self.locked.insert(fd.0);
        Ok(())
    }

    #[cfg(unix)]
    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let raw = self.file(fd)?.as_raw_fd();
        // SAFETY: an open descriptor this filesystem owns; released on close.
        retry(|| if unsafe { libc::flock(raw, libc::LOCK_EX | libc::LOCK_NB) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) })?;
        self.locked.insert(fd.0);
        Ok(())
    }

    #[cfg(windows)]
    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        self.file(fd)?.lock()
    }

    #[cfg(windows)]
    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        self.file(fd)?.try_lock().map_err(io::Error::from)
    }

    /// Map the file read-only. The descriptor closes at once; the mapping
    /// lasts until the last view of it is dropped.
    #[cfg(unix)]
    fn map(&mut self, path: &Path) -> io::Result<Arc<dyn Region>> {
        use std::os::fd::AsRawFd;
        let file = File::open(path)?;
        let len = usize::try_from(file.metadata()?.len()).map_err(io::Error::other)?;
        if len == 0 {
            return Ok(Arc::new(Vec::<u8>::new()));
        }
        if len > isize::MAX as usize {
            return Err(io::Error::other("mapped file exceeds slice limit"));
        }
        #[cfg(all(feature = "sql", any(target_os = "linux", target_os = "macos")))]
        if self.scan && len >= 64 << 10 {
            Self::read_ahead(&file, 0, len);
        }
        /*
         * SAFETY: a private read-only mapping of an open descriptor; the
         * result is checked before use.
         */
        let address = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if address == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if address.is_null() {
            // SAFETY: mmap succeeded but a null base cannot back a slice.
            unsafe { libc::munmap(address, len) };
            return Err(io::Error::other("invalid mapping address"));
        }
        crate::memory::MAPPED.fetch_add(len as u64, Ordering::Relaxed);
        Ok(Arc::new(Mapping { address: address.cast(), len }))
    }
}

/// A read-only memory mapping, unmapped when dropped.
#[cfg(unix)]
struct Mapping {
    address: *const u8,
    len: usize,
}

// SAFETY: the mapping is read-only and owned by this value alone.
#[cfg(unix)]
unsafe impl Send for Mapping {}
#[cfg(unix)]
unsafe impl Sync for Mapping {}

#[cfg(unix)]
/*
 * SAFETY: the mapping has a fixed extent, is read-only and unmaps
 * only at last release. Published generations are replaced by rename.
 */
unsafe impl Region for Mapping {
    fn bytes(&self) -> &[u8] {
        // SAFETY: `len` bytes stay mapped at `address` until drop.
        unsafe { std::slice::from_raw_parts(self.address, self.len) }
    }
}

#[cfg(unix)]
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the region mmap returned.
        unsafe { libc::munmap(self.address.cast_mut().cast(), self.len) };
        crate::memory::MAPPED.fetch_sub(self.len as u64, Ordering::Relaxed);
    }
}

/// A one-shot failure for the next matching simulated operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Simulate a missing name between two directory renames.
    #[cfg(test)]
    MissingStat(&'static str),
    #[cfg(test)]
    MissingCanonical(&'static str),
    /// Store `accept` bytes of the next write, then fail it.
    Write { accept: usize },
    /// Store `accept` bytes of the next write, then report a full disk.
    NoSpace { accept: usize },
    /// Fail an identity lookup after the OS lock has been acquired.
    PathIdentity,
    DescriptorIdentity,
    /// Fail the next read.
    Read,
    Truncate,
    SyncFile,
    Rename,
    /// Fail a no-replace rename before it publishes the file.
    RenameNew,
    Remove,
    SyncDir,
}

#[derive(Default)]
struct Inode {
    data: Vec<u8>,
    /// Contents as of the last file sync.
    durable: Option<Vec<u8>>,
    version: u64,
}

impl Inode {
    fn edit(&mut self) -> &mut Vec<u8> {
        self.version = 0;
        &mut self.data
    }

    #[allow(deprecated, reason = "fetch_update also supports the Rust 1.91 Docker build")]
    fn version(&mut self) -> u64 {
        /*
         * A shared block cache can outlive a disk. Allocate a stamp lazily
         * across simulated disks, using even numbers to avoid RealFs stamps.
         * Exhaustion disables caching instead of reusing a stamp.
         */
        static NEXT: AtomicU64 = AtomicU64::new(2);
        if self.version == 0 {
            self.version = NEXT
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(2))
                .unwrap_or_default();
        }
        self.version
    }
}

struct OpenFile {
    inode: usize,
    writable: bool,
}

#[derive(Default)]
struct SimState {
    #[cfg(test)]
    list_count: usize,
    inodes: Vec<Inode>,
    entries: BTreeMap<PathBuf, usize>,
    /// Directory entries as of each directory's last sync.
    durable_entries: BTreeMap<PathBuf, usize>,
    /// Directories are created by test setup and are always durable. Each
    /// directory keeps a stable numeric identity across renames.
    dirs: BTreeMap<PathBuf, u64>,
    next_dir_id: u64,
    open: HashMap<u64, OpenFile>,
    open_dirs: HashMap<u64, u64>,
    locks: HashMap<usize, u64>,
    next_fd: u64,
    /// Pending faults, each with how many matching operations to let
    /// through first.
    faults: Vec<(Fault, usize)>,
    /// Every path opened, in order.
    opened: Vec<PathBuf>,
}

impl SimState {
    fn take_fault(&mut self, matches: impl Fn(&Fault) -> bool) -> Option<Fault> {
        let index = self.faults.iter().position(|(f, _)| matches(f))?;
        if self.faults[index].1 > 0 {
            self.faults[index].1 -= 1;
            return None;
        }
        Some(self.faults.remove(index).0)
    }

    fn require_dir(&self, dir: &Path) -> io::Result<()> {
        if self.dirs.contains_key(dir) { Ok(()) } else { Err(io::ErrorKind::NotFound.into()) }
    }

    fn insert_dir(&mut self, path: PathBuf) -> u64 {
        if let Some(&id) = self.dirs.get(&path) {
            return id;
        }
        self.next_dir_id += 1;
        let id = self.next_dir_id;
        self.dirs.insert(path, id);
        id
    }

    fn dir_id(&self, dir: DirFd) -> io::Result<u64> {
        self.open_dirs.get(&dir.0).copied().ok_or_else(unknown_descriptor)
    }

    fn dir_path(&self, dir: DirFd) -> io::Result<PathBuf> {
        let id = self.dir_id(dir)?;
        self.dirs.iter().find_map(|(path, &d)| (d == id).then(|| path.clone())).ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn open_file(&self, fd: Fd) -> io::Result<&OpenFile> {
        self.open.get(&fd.0).ok_or_else(unknown_descriptor)
    }
}

fn injected(operation: &str) -> io::Error {
    io::Error::other(format!("injected {operation} failure"))
}

/// Resolve against `/`, which is the simulated working directory.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => { out.pop(); }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent().map_or_else(|| PathBuf::from("/"), Path::to_owned)
}

struct SimInner {
    state: Mutex<SimState>,
    unlocked: Condvar,
}

/// An in-memory disk. Clones share the same disk, so a test can keep one
/// clone to inject faults, simulate a crash and inspect contents.
#[derive(Clone)]
pub struct SimFs(Arc<SimInner>);

impl Default for SimFs {
    fn default() -> Self {
        let mut state = SimState::default();
        state.insert_dir(PathBuf::from("/"));
        Self(Arc::new(SimInner { state: Mutex::new(state), unlocked: Condvar::new() }))
    }
}

impl SimFs {
    #[cfg(test)]
    pub(crate) fn list_count(&self) -> usize { self.state().list_count }
    pub fn new() -> Self {
        Self::default()
    }

    fn backend_id(&self) -> u64 {
        Arc::as_ptr(&self.0) as u64
    }

    fn state(&self) -> MutexGuard<'_, SimState> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Create a directory and its ancestors.
    pub fn create_dir(&self, path: &Path) {
        let mut state = self.state();
        let mut dir = normalize(path);
        loop {
            state.insert_dir(dir.clone());
            if !dir.pop() { break; }
        }
    }

    /// Fail the next operation that matches `fault`.
    pub fn fail_next(&self, fault: Fault) {
        self.state().faults.push((fault, 0));
    }

    /// Fail the matching operation after letting `skip` of them succeed.
    pub fn fail_nth(&self, fault: Fault, skip: usize) {
        self.state().faults.push((fault, skip));
    }

    /// Drop faults that have not fired yet.
    pub fn clear_faults(&self) {
        self.state().faults.clear();
    }

    /// Simulate power loss and restart: unsynced contents and unsynced
    /// directory entries are lost, and every descriptor is closed.
    pub fn crash(&self) {
        let mut state = self.state();
        state.entries = state.durable_entries.clone();
        for inode in &mut state.inodes {
            *inode.edit() = inode.durable.clone().unwrap_or_default();
        }
        state.open.clear();
        state.open_dirs.clear();
        state.locks.clear();
        self.0.unlocked.notify_all();
    }

    /// Paths opened since the last call, in order.
    pub fn take_opened(&self) -> Vec<PathBuf> {
        std::mem::take(&mut self.state().opened)
    }

    /// Replace a file's visible contents directly, as an outside writer or
    /// disk corruption might. The change is not durable.
    pub fn overwrite(&self, path: &Path, bytes: &[u8]) {
        let mut state = self.state();
        let inode = *state.entries.get(&normalize(path)).expect("file exists");
        *state.inodes[inode].edit() = bytes.to_vec();
    }

    /// The visible contents of a file.
    pub fn contents(&self, path: &Path) -> Option<Vec<u8>> {
        let state = self.state();
        state.entries.get(&normalize(path)).map(|&inode| state.inodes[inode].data.clone())
    }
}

impl FileSystem for SimFs {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> {
        let path = normalize(path);
        let mut state = self.state();
        let inode = match mode {
            OpenMode::Read => match state.entries.get(&path) {
                Some(&inode) => inode,
                None if state.dirs.contains_key(&path) => return Err(io::ErrorKind::IsADirectory.into()),
                None => return Err(io::ErrorKind::NotFound.into()),
            },
            OpenMode::CreateNew | OpenMode::ReadWrite => {
                if state.dirs.contains_key(&path) {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                match state.entries.get(&path) {
                    Some(_) if mode == OpenMode::CreateNew => return Err(io::ErrorKind::AlreadyExists.into()),
                    Some(&inode) => inode,
                    None => {
                        state.require_dir(&parent_of(&path))?;
                        state.inodes.push(Inode::default());
                        let inode = state.inodes.len() - 1;
                        state.entries.insert(path.clone(), inode);
                        inode
                    }
                }
            }
        };
        state.opened.push(path);
        state.next_fd += 1;
        let fd = state.next_fd;
        state.open.insert(fd, OpenFile { inode, writable: mode != OpenMode::Read });
        Ok(Fd(fd))
    }

    fn rename_new(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (normalize(from), normalize(to));
        let mut state = self.state();
        if state.take_fault(|f| *f == Fault::RenameNew).is_some() { return Err(injected("rename")); }
        state.require_dir(&parent_of(&to))?;
        if state.entries.contains_key(&to) || state.dirs.contains_key(&to) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let inode = state.entries.remove(&from).ok_or(io::ErrorKind::NotFound)?;
        state.entries.insert(to, inode);
        Ok(())
    }

    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.state();
        state.open_file(fd)?;
        if state.take_fault(|f| *f == Fault::Read).is_some() {
            return Err(injected("read"));
        }
        let data = &state.inodes[state.open_file(fd)?.inode].data;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(data.len());
        let n = buf.len().min(data.len() - start);
        buf[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }

    fn version(&mut self, fd: Fd) -> io::Result<u64> {
        let mut state = self.state();
        let inode = state.open_file(fd)?.inode;
        Ok(state.inodes[inode].version())
    }

    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.state();
        let file = state.open_file(fd)?;
        if !file.writable { return Err(io::ErrorKind::PermissionDenied.into()); }
        let inode = file.inode;
        let fault = state.take_fault(|f| matches!(f, Fault::Write { .. } | Fault::NoSpace { .. }));
        let data = state.inodes[inode].edit();
        match fault {
            Some(Fault::Write { accept }) => {
                data.extend_from_slice(&bytes[..accept.min(bytes.len())]);
                return Err(injected("write"));
            }
            Some(Fault::NoSpace { accept }) => {
                data.extend_from_slice(&bytes[..accept.min(bytes.len())]);
                return Err(io::ErrorKind::StorageFull.into());
            }
            _ => {}
        }
        data.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> {
        let mut state = self.state();
        let file = state.open_file(fd)?;
        if !file.writable { return Err(io::ErrorKind::PermissionDenied.into()); }
        let inode = file.inode;
        if state.take_fault(|f| *f == Fault::Truncate).is_some() { return Err(injected("truncate")); }
        state.inodes[inode]
            .edit()
            .truncate(usize::try_from(len).unwrap_or(usize::MAX));
        Ok(())
    }

    fn sync_file(&mut self, fd: Fd) -> io::Result<()> {
        let mut state = self.state();
        let inode = state.open_file(fd)?.inode;
        if state.take_fault(|f| *f == Fault::SyncFile).is_some() { return Err(injected("file sync")); }
        let node = &mut state.inodes[inode];
        node.durable = Some(node.data.clone());
        Ok(())
    }

    fn close(&mut self, fd: Fd) -> io::Result<()> {
        let mut state = self.state();
        let file = state.open.remove(&fd.0).ok_or_else(unknown_descriptor)?;
        if state.locks.get(&file.inode) == Some(&fd.0) {
            state.locks.remove(&file.inode);
            self.0.unlocked.notify_all();
        }
        Ok(())
    }

    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        let mut state = self.state();
        let inode = state.open_file(fd)?.inode;
        while let Some(&holder) = state.locks.get(&inode) {
            if holder == fd.0 {
                return Ok(());
            }
            state = self.0.unlocked.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        state.locks.insert(inode, fd.0);
        Ok(())
    }

    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        let mut state = self.state();
        let inode = state.open_file(fd)?.inode;
        match state.locks.get(&inode) {
            Some(&holder) if holder != fd.0 => Err(io::ErrorKind::WouldBlock.into()),
            _ => {
                state.locks.insert(inode, fd.0);
                Ok(())
            }
        }
    }

    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        let path = normalize(path);
        #[cfg(test)]
        if self
            .state()
            .take_fault(|f| matches!(f, Fault::MissingCanonical(p) if path == Path::new(p)))
            .is_some()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        let state = self.state();
        if state.dirs.contains_key(&path) || state.entries.contains_key(&path) { Ok(path) } else { Err(io::ErrorKind::NotFound.into()) }
    }

    fn canonical_planned(&mut self, path: &Path) -> io::Result<PathBuf> {
        let norm = normalize(path);
        let state = self.state();
        // Check that no existing ancestor component is a regular file.
        let mut ancestor = PathBuf::from("/");
        for component in norm.components() {
            if let Component::Normal(name) = component {
                let next = ancestor.join(name);
                if state.entries.contains_key(&next) && next != norm {
                    return Err(io::ErrorKind::NotADirectory.into());
                }
                ancestor = next;
            }
        }
        Ok(norm)
    }

    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        let path = normalize(path);
        let mut state = self.state();
        if state.take_fault(|f| *f == Fault::PathIdentity).is_some() { return Err(injected("identity")); }
        if let Some(&dir_id) = state.dirs.get(&path) {
            return Ok(FileId { backend: self.backend_id(), dev: 0, ino: dir_id });
        }
        let inode = *state.entries.get(&path).ok_or(io::ErrorKind::NotFound)?;
        Ok(FileId { backend: self.backend_id(), dev: 0, ino: (inode as u64) | (1 << 63) })
    }

    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        let state = self.state();
        Ok(state.inodes[state.open_file(fd)?.inode].data.len() as u64)
    }

    fn read_size_hint(&mut self, fd: Fd) -> Option<u64> {
        self.file_len(fd).ok()
    }

    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        let mut state = self.state();
        if state.take_fault(|f| *f == Fault::DescriptorIdentity).is_some() { return Err(injected("identity")); }
        let inode = state.open_file(fd)?.inode;
        Ok(FileId { backend: self.backend_id(), dev: 0, ino: (inode as u64) | (1 << 63) })
    }

    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        let path = normalize(path);
        let mut state = self.state();
        let Some(&dir_id) = state.dirs.get(&path) else {
            return Err(if state.entries.contains_key(&path) { io::ErrorKind::NotADirectory } else { io::ErrorKind::NotFound }.into());
        };
        state.next_fd += 1;
        let fd = state.next_fd;
        state.open_dirs.insert(fd, dir_id);
        Ok(DirFd(fd))
    }

    fn close_dir(&mut self, dir: DirFd) -> io::Result<()> {
        self.state().open_dirs.remove(&dir.0).map(drop).ok_or_else(unknown_descriptor)
    }

    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        let dir_id = self.state().dir_id(dir)?;
        Ok(FileId { backend: self.backend_id(), dev: 0, ino: dir_id })
    }

    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir_os(dir, OsStr::new(name), mode)
    }

    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        validate_entry_name(name)?;
        let path = self.state().dir_path(dir)?.join(name);
        self.open(&path, mode)
    }

    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        self.stat_in_dir_os(dir, OsStr::new(name))
    }

    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        validate_entry_name(name)?;
        let path = self.state().dir_path(dir)?.join(name);
        self.stat(&path)
    }

    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        self.identity_in_dir_os(dir, OsStr::new(name))
    }

    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        validate_entry_name(name)?;
        let path = self.state().dir_path(dir)?.join(name);
        self.identity(&path)
    }

    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        self.rename_in_dir_os(dir, OsStr::new(from), OsStr::new(to))
    }

    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        validate_entry_name(from)?;
        validate_entry_name(to)?;
        let base = self.state().dir_path(dir)?;
        self.rename(&base.join(from), &base.join(to))
    }

    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        self.remove_in_dir_os(dir, OsStr::new(name))
    }

    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        validate_entry_name(name)?;
        let path = self.state().dir_path(dir)?.join(name);
        self.remove(&path)
    }

    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        let path = self.state().dir_path(dir)?;
        self.sync_dir(&path)
    }

    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        let path = normalize(path);
        #[cfg(test)]
        if self
            .state()
            .take_fault(|f| matches!(f, Fault::MissingStat(p) if path == Path::new(p)))
            .is_some()
        {
            return Err(io::ErrorKind::NotFound.into());
        }
        let state = self.state();
        if state.dirs.contains_key(&path) {
            return Ok(Metadata { kind: FileKind::Directory, len: 0 });
        }
        let inode = *state.entries.get(&path).ok_or(io::ErrorKind::NotFound)?;
        Ok(Metadata { kind: FileKind::File, len: state.inodes[inode].data.len() as u64 })
    }

    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> {
        #[cfg(test)]
        { self.state().list_count += 1; }
        let dir = normalize(dir);
        let state = self.state();
        state.require_dir(&dir)?;
        let names: BTreeSet<String> = state.entries.keys().chain(state.dirs.keys())
            .filter(|p| p.parent() == Some(dir.as_path()))
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        Ok(names.into_iter().collect())
    }

    fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> {
        let dir = normalize(dir);
        let state = self.state();
        state.require_dir(&dir)?;
        let names: BTreeSet<OsString> = state.entries.keys().chain(state.dirs.keys())
            .filter(|p| p.parent() == Some(dir.as_path()))
            .filter_map(|p| p.file_name().map(|n| n.to_os_string()))
            .collect();
        Ok(names.into_iter().collect())
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (normalize(from), normalize(to));
        let mut state = self.state();
        if state.take_fault(|f| *f == Fault::Rename).is_some() { return Err(injected("rename")); }
        state.require_dir(&parent_of(&to))?;
        if state.dirs.contains_key(&from) {
            /*
             * A directory moves with everything in it, onto a vacant or
             * empty directory name.
             */
            if state.entries.contains_key(&to) || state.entries.keys().chain(state.dirs.keys()).any(|p| p.parent() == Some(to.as_path())) {
                return Err(io::ErrorKind::DirectoryNotEmpty.into());
            }
            let moved = |p: &Path| to.join(p.strip_prefix(&from).expect("under the directory"));
            let dirs: Vec<(PathBuf, u64)> = state.dirs.iter().filter(|(d, _)| d.starts_with(&from)).map(|(d, &id)| (d.clone(), id)).collect();
            for (dir, id) in dirs {
                state.dirs.remove(&dir);
                let target = moved(&dir);
                state.dirs.insert(target, id);
            }
            let files: Vec<(PathBuf, usize)> = state.entries.iter().filter(|(p, _)| p.starts_with(&from)).map(|(p, &i)| (p.clone(), i)).collect();
            for (path, inode) in files {
                state.entries.remove(&path);
                state.entries.insert(moved(&path), inode);
            }
            let durable: Vec<(PathBuf, usize)> = state.durable_entries.iter().filter(|(p, _)| p.starts_with(&from)).map(|(p, &i)| (p.clone(), i)).collect();
            for (path, inode) in durable {
                state.durable_entries.remove(&path);
                state.durable_entries.insert(moved(&path), inode);
            }
            return Ok(());
        }
        let inode = state.entries.remove(&from).ok_or(io::ErrorKind::NotFound)?;
        state.entries.insert(to, inode);
        Ok(())
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        let path = normalize(path);
        let mut state = self.state();
        if state.take_fault(|f| *f == Fault::Remove).is_some() { return Err(injected("remove")); }
        state.entries.remove(&path).map(drop).ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        let path = normalize(path);
        let mut state = self.state();
        if state.dirs.contains_key(&path) || state.entries.contains_key(&path) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        state.require_dir(&parent_of(&path))?;
        state.insert_dir(path);
        Ok(())
    }

    fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        let norm = normalize(path);
        let mut state = self.state();
        let mut chain = Vec::new();
        let mut cur = norm;
        loop {
            if state.entries.contains_key(&cur) {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            if state.dirs.contains_key(&cur) {
                break;
            }
            chain.push(cur.clone());
            if !cur.pop() {
                break;
            }
        }
        for dir in chain.into_iter().rev() {
            state.insert_dir(dir);
        }
        Ok(())
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        let path = normalize(path);
        let mut state = self.state();
        if !state.dirs.contains_key(&path) {
            return Err(if state.entries.contains_key(&path) { io::ErrorKind::NotADirectory } else { io::ErrorKind::NotFound }.into());
        }
        let occupied = state.entries.keys().chain(state.dirs.keys()).any(|p| p.parent() == Some(path.as_path()));
        if occupied {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        state.dirs.remove(&path);
        state.durable_entries.retain(|p, _| p.parent() != Some(path.as_path()));
        Ok(())
    }

    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        let dir = normalize(dir);
        let mut state = self.state();
        state.require_dir(&dir)?;
        if state.take_fault(|f| *f == Fault::SyncDir).is_some() { return Err(injected("directory sync")); }
        state.durable_entries.retain(|path, _| path.parent() != Some(dir.as_path()));
        let current: Vec<_> = state.entries.iter()
            .filter(|(path, _)| path.parent() == Some(dir.as_path()))
            .map(|(path, &inode)| (path.clone(), inode))
            .collect();
        state.durable_entries.extend(current);
        Ok(())
    }
}

/// Injects one-shot faults into any filesystem, so a test can make the real
/// disk fail the way the simulated one does.
pub struct Faulty<F> {
    inner: F,
    faults: Arc<Mutex<Vec<Fault>>>,
}

impl<F: FileSystem> Faulty<F> {
    pub fn new(inner: F) -> Self {
        Self { inner, faults: Arc::default() }
    }

    /// Fail the next operation that matches `fault`.
    pub fn fail_next(&self, fault: Fault) {
        self.faults.lock().unwrap_or_else(PoisonError::into_inner).push(fault);
    }

    fn take(&self, matches: impl Fn(&Fault) -> bool) -> Option<Fault> {
        let mut faults = self.faults.lock().unwrap_or_else(PoisonError::into_inner);
        let index = faults.iter().position(matches)?;
        Some(faults.remove(index))
    }

    pub fn into_inner(self) -> F {
        self.inner
    }
}

impl<F: FileSystem> FileSystem for Faulty<F> {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> {
        self.inner.open(path, mode)
    }

    fn read_next(&mut self, fd: Fd, consumed: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.take(|f| *f == Fault::Read).is_some() { return Err(injected("read")); }
        self.inner.read_next(fd, consumed, buf)
    }

    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if self.take(|f| *f == Fault::Read).is_some() { return Err(injected("read")); }
        self.inner.read_at(fd, offset, buf)
    }

    fn version(&mut self, fd: Fd) -> io::Result<u64> {
        self.inner.version(fd)
    }

    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize> {
        match self.take(|f| matches!(f, Fault::Write { .. } | Fault::NoSpace { .. })) {
            Some(Fault::Write { accept }) => {
                write_all(&mut self.inner, fd, &bytes[..accept.min(bytes.len())])?;
                Err(injected("write"))
            }
            Some(Fault::NoSpace { accept }) => {
                write_all(&mut self.inner, fd, &bytes[..accept.min(bytes.len())])?;
                Err(io::ErrorKind::StorageFull.into())
            }
            _ => self.inner.write(fd, bytes),
        }
    }

    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> {
        if self.take(|f| *f == Fault::Truncate).is_some() { return Err(injected("truncate")); }
        self.inner.truncate(fd, len)
    }

    fn sync_file(&mut self, fd: Fd) -> io::Result<()> {
        if self.take(|f| *f == Fault::SyncFile).is_some() { return Err(injected("file sync")); }
        self.inner.sync_file(fd)
    }

    fn close(&mut self, fd: Fd) -> io::Result<()> {
        self.inner.close(fd)
    }

    fn anchored_path(&mut self, path: &Path) -> io::Result<PathBuf> {
        self.inner.anchored_path(path)
    }

    fn validate_log_path(&mut self, path: &Path) -> io::Result<()> {
        self.inner.validate_log_path(path)
    }

    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        self.inner.canonical(path)
    }

    fn canonical_planned(&mut self, path: &Path) -> io::Result<PathBuf> {
        self.inner.canonical_planned(path)
    }

    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        if self.take(|f| *f == Fault::PathIdentity).is_some() { return Err(injected("identity")); }
        self.inner.identity(path)
    }

    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        self.inner.file_len(fd)
    }

    fn read_size_hint(&mut self, fd: Fd) -> Option<u64> {
        self.inner.read_size_hint(fd)
    }

    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        if self.take(|f| *f == Fault::DescriptorIdentity).is_some() { return Err(injected("identity")); }
        self.inner.fd_identity(fd)
    }

    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        self.inner.open_dir(path)
    }

    fn close_dir(&mut self, dir: DirFd) -> io::Result<()> {
        self.inner.close_dir(dir)
    }

    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        self.inner.dir_identity(dir)
    }

    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir_os(dir, OsStr::new(name), mode)
    }

    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        self.inner.open_in_dir_os(dir, name, mode)
    }

    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        self.stat_in_dir_os(dir, OsStr::new(name))
    }

    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        self.inner.stat_in_dir_os(dir, name)
    }

    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        self.identity_in_dir_os(dir, OsStr::new(name))
    }

    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        self.inner.identity_in_dir_os(dir, name)
    }

    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        self.rename_in_dir_os(dir, OsStr::new(from), OsStr::new(to))
    }

    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        if self.take(|f| *f == Fault::Rename).is_some() { return Err(injected("rename")); }
        self.inner.rename_in_dir_os(dir, from, to)
    }

    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        self.remove_in_dir_os(dir, OsStr::new(name))
    }

    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        if self.take(|f| *f == Fault::Remove).is_some() { return Err(injected("remove")); }
        self.inner.remove_in_dir_os(dir, name)
    }

    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        if self.take(|f| *f == Fault::SyncDir).is_some() { return Err(injected("directory sync")); }
        self.inner.sync_open_dir(dir)
    }

    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        self.inner.stat(path)
    }

    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> {
        self.inner.list(dir)
    }

    fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> {
        self.inner.list_os(dir)
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        if self.take(|f| *f == Fault::Rename).is_some() { return Err(injected("rename")); }
        self.inner.rename(from, to)
    }

    fn rename_new(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        if self.take(|f| *f == Fault::RenameNew).is_some() { return Err(injected("rename")); }
        self.inner.rename_new(from, to)
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        if self.take(|f| *f == Fault::Remove).is_some() { return Err(injected("remove")); }
        self.inner.remove(path)
    }

    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        self.inner.create_dir(path)
    }

    fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }

    fn prepare_write_dir(&mut self, path: &Path, required: bool) -> io::Result<()> {
        self.inner.prepare_write_dir(path, required)
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        self.inner.remove_dir(path)
    }

    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        if self.take(|f| *f == Fault::SyncDir).is_some() { return Err(injected("directory sync")); }
        self.inner.sync_dir(dir)
    }

    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        self.inner.lock(fd)
    }

    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        self.inner.try_lock(fd)
    }

    fn permissions(&mut self, path: &Path) -> io::Result<Option<u32>> {
        self.inner.permissions(path)
    }

    fn set_fd_permissions(&mut self, fd: Fd, mode: u32) -> io::Result<()> {
        self.inner.set_fd_permissions(fd, mode)
    }

    fn set_permissions(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        self.inner.set_permissions(path, mode)
    }

    fn can_remove_dir_contents(&mut self, path: &Path) -> io::Result<bool> {
        self.inner.can_remove_dir_contents(path)
    }

    fn entry_status(&mut self, path: &Path) -> io::Result<EntryStatus> {
        self.inner.entry_status(path)
    }

    fn create_symlink(&mut self, target: &Path, link: &Path) -> io::Result<()> {
        self.inner.create_symlink(target, link)
    }

    fn map(&mut self, path: &Path) -> io::Result<Arc<dyn Region>> {
        self.inner.map(path)
    }
}

/// A virtual filesystem registered for a path prefix. Open files hold it,
/// so it lives until its last file closes even after it is unmounted.
pub type Backend = Arc<Mutex<Box<dyn FileSystem>>>;

fn locked(backend: &Backend) -> MutexGuard<'_, Box<dyn FileSystem>> {
    backend.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Routes paths that start with a registered prefix, such as `mem://`, to
/// that prefix's backend, and every other path to the base filesystem.
/// Prefixes match in registration order. Descriptors are issued here and
/// remember their backend, so each closes there exactly once.
pub struct Mounts<B> {
    base: B,
    mounts: Vec<(String, Backend)>,
    open: HashMap<u64, (Option<Backend>, Fd)>,
    open_dirs: HashMap<u64, (Option<Backend>, DirFd)>,
    next: u64,
    /// The directory relative paths resolve against; the process's when
    /// unset.
    cwd: Option<PathBuf>,
}

impl<B: Clone> Clone for Mounts<B> {
    /// A clone shares the backends; its descriptors are its own.
    fn clone(&self) -> Self {
        Self { base: self.base.clone(), mounts: self.mounts.clone(), open: HashMap::new(), open_dirs: HashMap::new(), next: self.next, cwd: self.cwd.clone() }
    }
}

impl<B: FileSystem> Mounts<B> {
    pub fn new(base: B) -> Self {
        Self { base, mounts: Vec::new(), open: HashMap::new(), open_dirs: HashMap::new(), next: 0, cwd: None }
    }

    pub fn base(&mut self) -> &mut B {
        &mut self.base
    }

    /// Register `backend` for paths starting with `prefix`.
    pub fn mount(&mut self, prefix: &str, backend: Box<dyn FileSystem>) -> io::Result<()> {
        if prefix.is_empty() || self.mounts.iter().any(|(p, _)| p == prefix) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("{prefix} is already mounted")));
        }
        self.mounts.push((prefix.to_owned(), Arc::new(Mutex::new(backend))));
        Ok(())
    }

    /// Stop routing `prefix`. Files already open on it stay usable.
    pub fn unmount(&mut self, prefix: &str) -> io::Result<()> {
        let index = self.mounts.iter().position(|(p, _)| p == prefix).ok_or(io::ErrorKind::NotFound)?;
        self.mounts.remove(index);
        Ok(())
    }

    /// Resolve relative paths against `dir` instead of the process's
    /// working directory.
    pub fn set_cwd(&mut self, dir: PathBuf) {
        self.cwd = Some(dir);
    }

    /// Return to resolving relative paths against the base filesystem's
    /// working directory.
    pub fn clear_cwd(&mut self) {
        self.cwd = None;
    }

    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    fn route(&self, path: &Path) -> Option<Backend> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bytes = path.as_os_str().as_bytes();
            self.mounts.iter().find(|(prefix, _)| bytes.starts_with(prefix.as_bytes())).map(|(_, b)| Arc::clone(b))
        }
        #[cfg(not(unix))]
        {
            let text = path.to_string_lossy();
            self.mounts.iter().find(|(prefix, _)| text.starts_with(prefix.as_str())).map(|(_, b)| Arc::clone(b))
        }
    }

    fn resolve(&self, path: &Path) -> PathBuf {
        match &self.cwd {
            Some(cwd) if path.is_relative() && self.route(path).is_none() => cwd.join(path),
            _ => path.to_owned(),
        }
    }

    fn by_path<T>(&mut self, path: &Path, f: impl FnOnce(&mut dyn FileSystem, &Path) -> io::Result<T>) -> io::Result<T> {
        let path = self.resolve(path);
        match self.route(&path) {
            Some(backend) => f(locked(&backend).as_mut(), &path),
            None => f(&mut self.base, &path),
        }
    }

    fn by_fd<T>(&mut self, fd: Fd, f: impl FnOnce(&mut dyn FileSystem, Fd) -> io::Result<T>) -> io::Result<T> {
        let (backend, inner) = self.open.get(&fd.0).ok_or_else(unknown_descriptor)?;
        match backend {
            Some(backend) => f(locked(backend).as_mut(), *inner),
            None => {
                let inner = *inner;
                f(&mut self.base, inner)
            }
        }
    }

    fn by_dir<T>(&mut self, dir: DirFd, f: impl FnOnce(&mut dyn FileSystem, DirFd) -> io::Result<T>) -> io::Result<T> {
        let (backend, inner) = self.open_dirs.get(&dir.0).ok_or_else(unknown_descriptor)?;
        match backend {
            Some(backend) => f(locked(backend).as_mut(), *inner),
            None => {
                let inner = *inner;
                f(&mut self.base, inner)
            }
        }
    }

    fn clone_on_base(&mut self, src: Fd, dir: DirFd,
        create: impl FnOnce(&mut B, Fd, DirFd) -> io::Result<Option<Fd>>) -> io::Result<Option<Fd>> {
        let (Some((None, source)), Some((None, parent))) =
            (self.open.get(&src.0), self.open_dirs.get(&dir.0)) else { return Ok(None) };
        let Some(inner) = create(&mut self.base, *source, *parent)? else { return Ok(None) };
        self.next += 1;
        self.open.insert(self.next, (None, inner));
        Ok(Some(Fd(self.next)))
    }

    fn tag_mounted(backend: &Backend, path: PathBuf) -> PathBuf {
        PathBuf::from(format!("mount:{:x}:{}", Arc::as_ptr(backend) as usize, path.display()))
    }
}

impl<B: FileSystem> FileSystem for Mounts<B> {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> {
        let path = self.resolve(path);
        let backend = self.route(&path);
        let inner = match &backend {
            Some(backend) => locked(backend).open(&path, mode)?,
            None => self.base.open(&path, mode)?,
        };
        self.next += 1;
        self.open.insert(self.next, (backend, inner));
        Ok(Fd(self.next))
    }

    fn read_next(&mut self, fd: Fd, consumed: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.by_fd(fd, |fs, fd| fs.read_next(fd, consumed, buf))
    }

    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.by_fd(fd, |fs, fd| fs.read_at(fd, offset, buf))
    }

    fn version(&mut self, fd: Fd) -> io::Result<u64> {
        self.by_fd(fd, |fs, fd| fs.version(fd))
    }

    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize> {
        self.by_fd(fd, |fs, fd| fs.write(fd, bytes))
    }

    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> {
        self.by_fd(fd, |fs, fd| fs.truncate(fd, len))
    }

    fn sync_file(&mut self, fd: Fd) -> io::Result<()> {
        self.by_fd(fd, |fs, fd| fs.sync_file(fd))
    }

    fn close(&mut self, fd: Fd) -> io::Result<()> {
        /*
         * Forget the descriptor first, so a second close cannot reach the
         * backend.
         */
        let (backend, inner) = self.open.remove(&fd.0).ok_or_else(unknown_descriptor)?;
        match backend {
            Some(backend) => locked(&backend).close(inner),
            None => self.base.close(inner),
        }
    }

    fn anchored_path(&mut self, path: &Path) -> io::Result<PathBuf> {
        let path = self.resolve(path);
        if self.route(&path).is_some() {
            Ok(path)
        } else {
            self.base.anchored_path(&path)
        }
    }

    fn validate_log_path(&mut self, path: &Path) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.validate_log_path(path))
    }

    fn canonical(&mut self, path: &Path) -> io::Result<PathBuf> {
        let path = self.resolve(path);
        match self.route(&path) {
            Some(backend) => locked(&backend).canonical(&path).map(|p| Self::tag_mounted(&backend, p)),
            None => self.base.canonical(&path),
        }
    }

    fn canonical_planned(&mut self, path: &Path) -> io::Result<PathBuf> {
        let path = self.resolve(path);
        match self.route(&path) {
            Some(backend) => locked(&backend).canonical_planned(&path).map(|p| Self::tag_mounted(&backend, p)),
            None => self.base.canonical_planned(&path),
        }
    }

    fn identity(&mut self, path: &Path) -> io::Result<FileId> {
        self.by_path(path, |fs, path| fs.identity(path))
    }

    fn file_len(&mut self, fd: Fd) -> io::Result<u64> {
        self.by_fd(fd, |fs, fd| fs.file_len(fd))
    }

    fn read_size_hint(&mut self, fd: Fd) -> Option<u64> {
        self.by_fd(fd, |fs, fd| Ok(fs.read_size_hint(fd)))
            .ok()
            .flatten()
    }

    fn fd_identity(&mut self, fd: Fd) -> io::Result<FileId> {
        self.by_fd(fd, |fs, fd| fs.fd_identity(fd))
    }

    fn clone_new_in_dir(&mut self, src: Fd, dir: DirFd, name: &OsStr) -> io::Result<Option<Fd>> {
        self.clone_on_base(src, dir, |fs, fd, parent| fs.clone_new_in_dir(fd, parent, name))
    }

    fn clone_data_in_dir(&mut self, src: Fd, dir: DirFd, name: &OsStr) -> io::Result<Option<Fd>> {
        self.clone_on_base(src, dir, |fs, fd, parent| fs.clone_data_in_dir(fd, parent, name))
    }

    fn open_dir(&mut self, path: &Path) -> io::Result<DirFd> {
        let path = self.resolve(path);
        let backend = self.route(&path);
        let inner = match &backend {
            Some(backend) => locked(backend).open_dir(&path)?,
            None => self.base.open_dir(&path)?,
        };
        self.next += 1;
        self.open_dirs.insert(self.next, (backend, inner));
        Ok(DirFd(self.next))
    }

    fn close_dir(&mut self, dir: DirFd) -> io::Result<()> {
        let (backend, inner) = self.open_dirs.remove(&dir.0).ok_or_else(unknown_descriptor)?;
        match backend {
            Some(backend) => locked(&backend).close_dir(inner),
            None => self.base.close_dir(inner),
        }
    }

    fn dir_identity(&mut self, dir: DirFd) -> io::Result<FileId> {
        self.by_dir(dir, |fs, dir| fs.dir_identity(dir))
    }

    fn open_in_dir(&mut self, dir: DirFd, name: &str, mode: OpenMode) -> io::Result<Fd> {
        self.open_in_dir_os(dir, OsStr::new(name), mode)
    }

    fn open_in_dir_os(&mut self, dir: DirFd, name: &OsStr, mode: OpenMode) -> io::Result<Fd> {
        let (backend, inner_dir) = self.open_dirs.get(&dir.0).cloned().ok_or_else(unknown_descriptor)?;
        let inner = match &backend {
            Some(backend) => locked(backend).open_in_dir_os(inner_dir, name, mode)?,
            None => self.base.open_in_dir_os(inner_dir, name, mode)?,
        };
        self.next += 1;
        self.open.insert(self.next, (backend, inner));
        Ok(Fd(self.next))
    }

    fn stat_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<Metadata> {
        self.stat_in_dir_os(dir, OsStr::new(name))
    }

    fn stat_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<Metadata> {
        self.by_dir(dir, |fs, dir| fs.stat_in_dir_os(dir, name))
    }

    fn identity_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<FileId> {
        self.identity_in_dir_os(dir, OsStr::new(name))
    }

    fn identity_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<FileId> {
        self.by_dir(dir, |fs, dir| fs.identity_in_dir_os(dir, name))
    }

    fn rename_in_dir(&mut self, dir: DirFd, from: &str, to: &str) -> io::Result<()> {
        self.rename_in_dir_os(dir, OsStr::new(from), OsStr::new(to))
    }

    fn rename_in_dir_os(&mut self, dir: DirFd, from: &OsStr, to: &OsStr) -> io::Result<()> {
        self.by_dir(dir, |fs, dir| fs.rename_in_dir_os(dir, from, to))
    }

    fn remove_in_dir(&mut self, dir: DirFd, name: &str) -> io::Result<()> {
        self.remove_in_dir_os(dir, OsStr::new(name))
    }

    fn remove_in_dir_os(&mut self, dir: DirFd, name: &OsStr) -> io::Result<()> {
        self.by_dir(dir, |fs, dir| fs.remove_in_dir_os(dir, name))
    }

    fn sync_open_dir(&mut self, dir: DirFd) -> io::Result<()> {
        self.by_dir(dir, |fs, dir| fs.sync_open_dir(dir))
    }

    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        self.by_path(path, |fs, path| fs.stat(path))
    }

    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> {
        self.by_path(dir, |fs, dir| fs.list(dir))
    }

    fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> {
        self.by_path(dir, |fs, dir| fs.list_os(dir))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (self.resolve(from), self.resolve(to));
        match (self.route(&from), self.route(&to)) {
            (None, None) => self.base.rename(&from, &to),
            (Some(a), Some(b)) if Arc::ptr_eq(&a, &b) => locked(&a).rename(&from, &to),
            _ => Err(io::ErrorKind::CrossesDevices.into()),
        }
    }

    fn rename_new(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (self.resolve(from), self.resolve(to));
        match (self.route(&from), self.route(&to)) {
            (None, None) => self.base.rename_new(&from, &to),
            (Some(a), Some(b)) if Arc::ptr_eq(&a, &b) => locked(&a).rename_new(&from, &to),
            _ => Err(io::ErrorKind::CrossesDevices.into()),
        }
    }

    fn remove(&mut self, path: &Path) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.remove(path))
    }

    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.create_dir(path))
    }

    fn create_dir_all(&mut self, path: &Path) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.create_dir_all(path))
    }

    fn prepare_write_dir(&mut self, path: &Path, required: bool) -> io::Result<()> {
        // Resolve once. An ancestor can be shorter than the mount prefix.
        self.by_path(path, |fs, path| fs.prepare_write_dir(path, required))
    }

    fn remove_dir(&mut self, path: &Path) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.remove_dir(path))
    }

    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> {
        self.by_path(dir, |fs, dir| fs.sync_dir(dir))
    }

    fn lock(&mut self, fd: Fd) -> io::Result<()> {
        self.by_fd(fd, |fs, fd| fs.lock(fd))
    }

    fn try_lock(&mut self, fd: Fd) -> io::Result<()> {
        self.by_fd(fd, |fs, fd| fs.try_lock(fd))
    }

    fn permissions(&mut self, path: &Path) -> io::Result<Option<u32>> {
        self.by_path(path, |fs, path| fs.permissions(path))
    }

    fn set_fd_permissions(&mut self, fd: Fd, mode: u32) -> io::Result<()> {
        self.by_fd(fd, |fs, fd| fs.set_fd_permissions(fd, mode))
    }

    fn set_permissions(&mut self, path: &Path, mode: u32) -> io::Result<()> {
        self.by_path(path, |fs, path| fs.set_permissions(path, mode))
    }

    fn can_remove_dir_contents(&mut self, path: &Path) -> io::Result<bool> {
        self.by_path(path, |fs, path| fs.can_remove_dir_contents(path))
    }

    fn entry_status(&mut self, path: &Path) -> io::Result<EntryStatus> {
        self.by_path(path, |fs, path| fs.entry_status(path))
    }

    fn create_symlink(&mut self, target: &Path, link: &Path) -> io::Result<()> {
        // Keep `target` verbatim so relative symlink targets remain relative.
        self.by_path(link, |fs, link| fs.create_symlink(target, link))
    }

    fn map(&mut self, path: &Path) -> io::Result<Arc<dyn Region>> {
        self.by_path(path, |fs, path| fs.map(path))
    }
}
