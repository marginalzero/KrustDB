//! Writing historical data: splayed tables,
//! partitions (`.Q.dpft` and its variants, `.Q.chk`), appends and amendments
//! to splayed tables, and recovery of interrupted table replacements.
//!
//! # Publication and external-reader visibility contract
//!
//! A symbol domain grows only by appending, under an exclusive lock on its
//! file, and is synced before any column that refers to it is written.
//!
//! Every splayed or partitioned table write (`set`, `upsert`, `.Q.dpft`, and
//! column amendment `@[`:t/;`col;...]`) is serialized per table through an
//! exclusive lock on its sibling `.krustdb-table.<name>.lock`, stages the
//! complete new table (all columns, `.d`, and for updates any unrelated files
//! or directories inside the table) in a hidden sibling directory
//! `.krustdb-table.<name>.staged`, and publishes it as a whole directory. A
//! brand-new table moves into place in one rename; replacing an existing table
//! records a durable sibling intent `.krustdb-table.<name>.intent`, moves the
//! old directory to `.krustdb-table.<name>.old`, moves
//! `.krustdb-table.<name>.staged` into `<name>`, syncs the parent directory,
//! and cleans up `.krustdb-table.<name>.old` and
//! `.krustdb-table.<name>.intent`.
//!
//! On backends with directory identity support, KrustDB keeps a descriptor to
//! the starting directory while reading a part. It retries the complete read
//! if the pathname now names a different generation, and reports contention
//! if it exhausts its retries.
//!
//! External readers opening individual column paths can straddle a replacement
//! and combine two generations even when every open succeeds. They need to
//! coordinate the entire read with publication or verify the pinned directory
//! identity after reading and retry the entire read on a change. The table
//! path can also be absent between renames until publication or recovery.
use super::{Database, Session, disk::{Domains, os_error, read_manifest}, domain, files::Encoding, type_error};
use crate::{
    Column, Table, Value,
    disk::PartitionKind,
    error::{ErrorKind, QError},
    fs::{self, EntryStatus, Fd, FileId, FileKind, OpenMode},
    items::Attr,
    ops, storage,
    sym::Sym,
};
use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// Legacy intent file of an in-place splayed append (still recovered on open/read).
const APPEND_INTENT: &str = ".append";

/// Prefix for KrustDB-owned table publication artifacts (locks, intents, staged/old dirs).
const TABLE_ARTIFACT_PREFIX: &str = ".krustdb-table.";
/// Magic payload stored inside KrustDB-owned table lock files.
const TABLE_LOCK_MAGIC: &[u8] = b"krustdb-table-lock-v1\n";
/// Header line stored inside KrustDB-owned splayed replacement intent files.
const TABLE_INTENT_HEADER: &str = "krustdb-splayed-intent-v1";
/// Header line stored inside KrustDB-owned splayed creation intent files.
const TABLE_CREATE_INTENT_HEADER: &str = "krustdb-splayed-create-v1";
/// Header line stored inside KrustDB-owned sibling staging ownership files.
const TABLE_STAGING_HEADER: &str = "krustdb-splayed-staging-v1";

/// Key identifying one table lock held by a `Database`, used for re-entrant
/// same-table mutations within one transaction.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum TableLockKey {
    /// Identity (`FileId`) of the OS lock file itself, unifying case-insensitive
    /// and symlink aliases that map to the same lock inode.
    File(FileId),
    /// Fallback when the filesystem backend has no inode identity.
    Path(PathBuf, String),
}

/// Re-entrancy depth and publication generation counter for an active table lock.
#[derive(Clone, Copy, Debug)]
pub(super) struct ActiveTableLock {
    depth: usize,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IntentFormat {
    ModernReplace,
    ModernCreate,
    Legacy,
}

/// Where a legacy append staged the new version of a column.
fn staged_column(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".{name}.new"))
}

fn parent_dir(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

fn table_parts(target: &Path) -> Result<(PathBuf, String), QError> {
    let clean = super::files::trim_trailing_slashes(target);
    let parent = parent_dir(&clean).to_owned();
    let raw_name = clean.file_name().ok_or_else(type_error)?;
    let name = raw_name.to_str().ok_or_else(domain)?;
    if name.is_empty() || name == "." || name == ".." {
        return Err(type_error());
    }
    Ok((parent, name.to_owned()))
}

fn lock_file(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!("{TABLE_ARTIFACT_PREFIX}{name}.lock"))
}

fn staged_dir(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!("{TABLE_ARTIFACT_PREFIX}{name}.staged"))
}

fn staging_file(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!("{TABLE_ARTIFACT_PREFIX}{name}.staging"))
}

fn old_dir(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!("{TABLE_ARTIFACT_PREFIX}{name}.old"))
}

fn intent_file(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!("{TABLE_ARTIFACT_PREFIX}{name}.intent"))
}

fn modern_intent_bytes(name: &str) -> Vec<u8> {
    format!("{TABLE_INTENT_HEADER}\n{name}\n{TABLE_ARTIFACT_PREFIX}{name}.old\n{TABLE_ARTIFACT_PREFIX}{name}.staged\n").into_bytes()
}

fn modern_create_intent_bytes(name: &str) -> Vec<u8> {
    format!("{TABLE_CREATE_INTENT_HEADER}\n{name}\n{TABLE_ARTIFACT_PREFIX}{name}.staged\n").into_bytes()
}

fn modern_staging_bytes(name: &str) -> Vec<u8> {
    format!("{TABLE_STAGING_HEADER}\n{name}\n{TABLE_ARTIFACT_PREFIX}{name}.staged\n").into_bytes()
}

fn legacy_staged_dir(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!(".{name}.staged"))
}

fn legacy_old_dir(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!(".{name}.old"))
}

fn legacy_intent_file(parent: &Path, name: &str) -> PathBuf {
    parent.join(format!(".{name}.intent"))
}

fn legacy_intent_bytes(name: &str) -> Vec<u8> {
    format!("{name}\n.{name}.old\n.{name}.staged\n").into_bytes()
}

fn read_owned_intent(files: &mut dyn fs::FileSystem, parent: &Path, name: &str) -> Option<IntentFormat> {
    let modern = intent_file(parent, name);
    if matches!(files.entry_status(&modern), Ok(EntryStatus::File))
        && let Ok(bytes) = fs::read_file(files, &modern)
    {
        if bytes == modern_intent_bytes(name) {
            return Some(IntentFormat::ModernReplace);
        }
        if bytes == modern_create_intent_bytes(name) {
            return Some(IntentFormat::ModernCreate);
        }
    }
    let legacy = legacy_intent_file(parent, name);
    if matches!(files.entry_status(&legacy), Ok(EntryStatus::File))
        && fs::read_file(files, &legacy).is_ok_and(|b| b == legacy_intent_bytes(name))
    {
        return Some(IntentFormat::Legacy);
    }
    None
}

/// Whether a complete sibling staging ownership record exists for `name`.
/// Partial or empty files never prove ownership.
fn read_owned_staging(files: &mut dyn fs::FileSystem, parent: &Path, name: &str) -> bool {
    let path = staging_file(parent, name);
    matches!(files.entry_status(&path), Ok(EntryStatus::File))
        && fs::read_file(files, &path).is_ok_and(|b| b == modern_staging_bytes(name))
}

fn cleanup_owned_staging(files: &mut dyn fs::FileSystem, parent: &Path, name: &str) {
    if read_owned_staging(files, parent, name) {
        let staged = staged_dir(parent, name);
        if files.entry_status(&staged).is_ok() {
            let _ = fs::remove_dir_all(files, &staged);
        }
        let _ = files.remove(&staging_file(parent, name));
        let _ = files.sync_dir(parent);
    }
}

fn read_owned_lock(files: &mut dyn fs::FileSystem, fd: Fd) -> io::Result<bool> {
    let mut buf = [0; TABLE_LOCK_MAGIC.len() + 1];
    let mut used = 0;
    while used < buf.len() {
        let n = files.read_at(fd, used as u64, &mut buf[used..])?;
        if n == 0 { break; }
        used += n;
    }
    Ok(&buf[..used] == TABLE_LOCK_MAGIC)
}

/// A table lock may disappear between listing, opening, and locking. Opening
/// an existing lock must never create a new unmarked inode in its place.
fn lock_existing(files: &mut dyn fs::FileSystem, path: &Path, wait: bool) -> io::Result<Fd> {
    let fd = files.open(path, OpenMode::Read)?;
    let result = if wait { files.lock(fd) } else { files.try_lock(fd) };
    let result = result.and_then(|()| match (files.identity(path), files.fd_identity(fd)) {
        (Ok(a), Ok(b)) if a == b => Ok(()),
        (Ok(_), Ok(_)) => Err(io::ErrorKind::NotFound.into()),
        (Err(e), _) | (_, Err(e)) if e.kind() == io::ErrorKind::Unsupported => Ok(()),
        (Err(e), _) | (_, Err(e)) => Err(e),
    });
    if let Err(error) = result {
        let _ = files.close(fd);
        return Err(error);
    }
    Ok(fd)
}

/// Whether `dir/.append` is a valid legacy in-place append intent naming only
/// manifest columns of `dir`.
fn read_legacy_append_columns(files: &mut dyn fs::FileSystem, dir: &Path) -> Option<Vec<String>> {
    let intent = dir.join(APPEND_INTENT);
    if !files.stat(&intent).is_ok_and(|m| m.kind == FileKind::File) {
        return None;
    }
    let bytes = fs::read_file(files, &intent).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let manifest = read_manifest(files, dir).ok()?;
    let cols: Vec<String> = text.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
    if cols.is_empty() || !cols.iter().all(|c| manifest.iter().any(|m| m == c)) {
        return None;
    }
    Some(cols)
}

/// Acquire an exclusive lock on `lock`, proving that an already-existing file
/// at `lock` belongs to KrustDB before locking or unlinking it. On collision
/// with unrelated data, preserves the file untouched and returns an error.
fn acquire_owned_table_lock(files: &mut dyn fs::FileSystem, lock: &Path) -> Result<Fd, QError> {
    loop {
        match files.entry_status(lock) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                match fs::create_marked_lock(files, lock, TABLE_LOCK_MAGIC) {
                    Ok(fd) => return Ok(fd),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(os_error(lock, &e)),
                }
            }
            Ok(EntryStatus::File) => {
                let fd = match lock_existing(files, lock, true) {
                    Ok(fd) => fd,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(os_error(lock, &e)),
                };
                match read_owned_lock(files, fd) {
                    Ok(true) => return Ok(fd),
                    Ok(false) => {}
                    Err(e) => {
                        let _ = files.close(fd);
                        return Err(os_error(lock, &e));
                    }
                }
                // Release without unlinking so unrelated data is never disturbed.
                let _ = files.close(fd);
                return Err(QError::with_text(
                    ErrorKind::Domain,
                    format!("table lock path holds unrelated data: {}", lock.display()),
                ));
            }
            Ok(_) => return Err(QError::with_text(
                ErrorKind::Domain, format!("table lock path holds unrelated data: {}", lock.display()),
            )),
            Err(e) => return Err(os_error(lock, &e)),
        }
    }
}

fn init_staged_dir(
    files: &mut dyn fs::FileSystem,
    parent: &Path,
    name: &str,
    dir_mode: Option<u32>,
) -> Result<(), QError> {
    let staged = staged_dir(parent, name);
    let staging = staging_file(parent, name);
    let has_owned_staging = read_owned_staging(files, parent, name);
    if files.entry_status(&staging).is_ok() && !has_owned_staging {
        return Err(QError::with_text(
            ErrorKind::Domain,
            format!("table staging marker path holds unrelated data: {}", staging.display()),
        ));
    }
    if files.entry_status(&staged).is_ok() {
        if has_owned_staging {
            fs::remove_dir_all(files, &staged).map_err(|e| os_error(&staged, &e))?;
        } else {
            return Err(QError::with_text(
                ErrorKind::Domain,
                format!("table staging path holds unrelated data: {}", staged.display()),
            ));
        }
    }
    if !has_owned_staging {
        let fd = files.open(&staging, OpenMode::CreateNew).map_err(|e| os_error(&staging, &e))?;
        let written = fs::write_all(files, fd, &modern_staging_bytes(name))
            .and_then(|()| files.sync_file(fd));
        let closed = files.close(fd);
        if let Err(e) = written.and(closed).and_then(|()| files.sync_dir(parent)) {
            let _ = files.remove(&staging);
            return Err(os_error(&staging, &e));
        }
    }
    if let Err(e) = fs::create_dir_all(files, &staged) {
        let _ = files.remove(&staging);
        let _ = files.sync_dir(parent);
        return Err(os_error(&staged, &e));
    }
    if let Some(mode) = dir_mode {
        // Keep restrictive directory modes private while staging (retaining owner rwx).
        if let Err(e) = files.set_permissions(&staged, (mode & 0o777) | 0o700) {
            cleanup_owned_staging(files, parent, name);
            return Err(os_error(&staged, &e));
        }
    }
    Ok(())
}

/// A replacement gets its schema from the supplied table. An append uses
/// the stored manifest and retains the encoding of each existing column.
enum SplayedWrite<'a> {
    Set(&'a Encoding),
    Append(&'a crate::disk::DiskTable),
}

fn write_flat_payload(files: &mut dyn fs::FileSystem, fd: Fd, col: &Column, width: usize) -> io::Result<()> {
    let count = (64 * 1024) / width;
    let mut buffer = Vec::new();
    for start in (0..col.len()).step_by(count) {
        buffer.clear();
        crate::codec::append_payload_range(col, start..col.len().min(start + count), &mut buffer)
            .ok_or_else(|| io::Error::other("column exceeds memory limit"))?;
        fs::write_all(files, fd, &buffer)?;
    }
    Ok(())
}

/*
 * The caller holds the table lock. Only canonical, plain, fixed-width
 * columns with no attribute index can retain the complete original bytes.
 */
fn stage_flat_append(files: &mut dyn fs::FileSystem, source: &Path, path: &Path,
    old: &Column, incoming: &Column, width: usize, mode: Option<u32>) -> io::Result<()> {
    let mut header = [0; 16];
    header[..3].copy_from_slice(&[0xfe, 0x20, old.type_code() as u8]);
    let length = old.len().checked_mul(width).and_then(|n| n.checked_add(16))
        .ok_or_else(|| io::Error::other("column size overflow"))?;
    if length >= 65536 && let Some(mode) = mode && mode & 0o600 == 0o600 {
        let src = files.open(source, OpenMode::Read)?;
        let cloned = (|| {
            let mut observed = [0; 16];
            if files.read_at(src, 0, &mut observed)? != 16 || observed != header ||
                !matches!(files.file_len(src), Ok(len) if len == length as u64) {
                return Ok(false);
            }
            let dir = match files.open_dir(path.parent().expect("staged parent")) {
                Ok(dir) => dir,
                Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(false),
                Err(e) => return Err(e),
            };
            let result = fs::stage_clone(files, src, dir, path.file_name().expect("column"), |files, fd| {
                if files.fd_identity(src)? != files.identity(source)? || files.file_len(fd)? != length as u64 {
                    return Err(io::Error::other("splayed table changed during append"));
                }
                write_flat_payload(files, fd, incoming, width)?;
                files.set_fd_permissions(fd, mode)
            });
            let close = files.close_dir(dir);
            let cloned = result?;
            close?;
            Ok(cloned)
        })();
        let closed = files.close(src);
        let cloned = cloned?;
        closed?;
        if cloned { return Ok(()); }
    }
    fs::replace_using(files, path, mode, |files, fd| {
        fs::write_all(files, fd, &header)?;
        write_flat_payload(files, fd, old, width)?;
        write_flat_payload(files, fd, incoming, width)
    }).map(drop)
}

/*
 * Only manifest members in a locked table can take this path. Preserve
 * symlinks, companions and unrelated entries with the ordinary copier.
 */
fn copy_manifest_column(files: &mut dyn fs::FileSystem, src: &Path, dst: &Path) -> Result<(), QError> {
    if files.entry_status(src).map_err(|e| os_error(src, &e))? == EntryStatus::File
        && let Some(mode) = files.permissions(src).map_err(|e| os_error(src, &e))?
        && mode & 0o7600 == 0o600
    {
        let len = files.stat(src).map_err(|e| os_error(src, &e))?.len;
        if len >= 65536 && clone_column(files, src, dst, mode, len).map_err(|e| os_error(dst, &e))? {
            return Ok(());
        }
    }
    copy_entry(files, src, dst)
}

fn clone_column(files: &mut dyn fs::FileSystem, src: &Path, dst: &Path, mode: u32, len: u64) -> io::Result<bool> {
    let parent = dst.parent().expect("private staging directory");
    let id = match files.identity(src) {
        Ok(id) => id,
        Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(false),
        Err(e) => return Err(e),
    };
    let source = files.open(src, OpenMode::Read)?;
    let result = (|| {
        let dir = match files.open_dir(parent) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(false),
            Err(e) => return Err(e),
        };
        let result = fs::stage_data_clone(files, source, dir, dst.file_name().expect("column"), |files, fd| {
            if files.fd_identity(source)? != id || files.identity(src)? != id || files.fd_identity(fd)? == id
                || files.file_len(source)? != len || files.file_len(fd)? != len
                || files.dir_identity(dir)? != files.identity(parent)?
                || files.entry_status(src)? != EntryStatus::File
                || files.permissions(src)? != Some(mode)
            {
                return Err(io::Error::other("splayed column changed during clone"));
            }
            files.set_fd_permissions(fd, mode)
        });
        let closed = files.close_dir(dir);
        let cloned = result?;
        closed?;
        Ok(cloned)
    })();
    let closed = files.close(source);
    let cloned = result?;
    closed?;
    Ok(cloned)
}

fn copy_entry(files: &mut dyn fs::FileSystem, src: &Path, dst: &Path) -> Result<(), QError> {
    match files.entry_status(src).map_err(|e| os_error(src, &e))? {
        EntryStatus::Directory => copy_dir_tree(files, src, dst),
        EntryStatus::File => {
            let mode = files.permissions(src).map_err(|e| os_error(src, &e))?;
            fs::replace_using(files, dst, mode, |files, output| {
                let input = files.open(src, fs::OpenMode::Read)?;
                let copied = (|| {
                    let mut buffer = vec![0; 64 * 1024];
                    let mut at = 0;
                    loop {
                        let n = files.read_at(input, at, &mut buffer)?;
                        if n == 0 { return Ok(()); }
                        fs::write_all(files, output, &buffer[..n])?;
                        at += n as u64;
                    }
                })();
                copied.and(files.close(input))
            }).map(drop).map_err(|e| os_error(dst, &e))
        }
        EntryStatus::Symlink(link_target) => {
            files.create_symlink(&link_target, dst).map_err(|e| os_error(dst, &e))
        }
        EntryStatus::Unsupported => Err(QError::with_text(
            ErrorKind::Domain,
            format!("cannot preserve special filesystem entry: {}", src.display()),
        )),
    }
}

fn copy_dir_tree(files: &mut dyn fs::FileSystem, src: &Path, dst: &Path) -> Result<(), QError> {
    let dir_mode = files.permissions(src).map_err(|e| os_error(src, &e))?;
    fs::create_dir_all(files, dst).map_err(|e| os_error(dst, &e))?;
    if let Some(mode) = dir_mode {
        files.set_permissions(dst, (mode & 0o777) | 0o700).map_err(|e| os_error(dst, &e))?;
    }
    for entry in files.list_os(src).map_err(|e| os_error(src, &e))? {
        copy_entry(files, &src.join(&entry), &dst.join(&entry))?;
    }
    files.sync_dir(dst).map_err(|e| os_error(dst, &e))?;
    if let Some(mode) = dir_mode {
        files.set_permissions(dst, mode).map_err(|e| os_error(dst, &e))?;
    }
    Ok(())
}

fn write_staged_manifest<'a>(
    files: &mut dyn fs::FileSystem,
    dir: &Path,
    names: impl Iterator<Item = &'a str>,
    mode: Option<u32>,
) -> Result<(), QError> {
    let manifest = dir.join(".d");
    // Let the staging filesystem resolve aliases such as ".D" on a case-insensitive volume.
    ensure_staged_slot_free(files, &manifest)?;
    let value = Value::Vector(Column::Symbols(names.map(Sym::from_name_key).collect()));
    let bytes = storage::encode(&value).map_err(|e| os_error(&manifest, &e))?;
    fs::replace_using(files, &manifest, mode, |files, fd| fs::write_all(files, fd, &bytes)).map(drop).map_err(|e| os_error(&manifest, &e))
}

/// Reject staging a file when another column, companion, or manifest entry
/// already occupies the same physical path (including case-insensitive aliases).
fn ensure_staged_slot_free(files: &mut dyn fs::FileSystem, path: &Path) -> Result<(), QError> {
    match files.entry_status(path) {
        Ok(_) => Err(domain()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(os_error(path, &e)),
    }
}

/// Verify before publishing that the existing generation's directory tree can
/// be recursively removed once moved aside to `.old`. Symlinks are removed as
/// entries and never traversed.
fn verify_removable_tree(files: &mut dyn fs::FileSystem, dir: &Path) -> Result<(), QError> {
    if !matches!(files.entry_status(dir).map_err(|e| os_error(dir, &e))?, EntryStatus::Directory) {
        return Ok(());
    }
    let entries = files.list_os(dir).map_err(|e| os_error(dir, &e))?;
    if !entries.is_empty() && !files.can_remove_dir_contents(dir).map_err(|e| os_error(dir, &e))? {
        return Err(os_error(dir, &io::ErrorKind::PermissionDenied.into()));
    }
    for entry in entries {
        let child = dir.join(&entry);
        if matches!(files.entry_status(&child).map_err(|e| os_error(&child, &e))?, EntryStatus::Directory) {
            verify_removable_tree(files, &child)?;
        }
    }
    Ok(())
}

fn copy_extra_entries(
    files: &mut dyn fs::FileSystem,
    target: &Path,
    staged: &Path,
    skip: &HashSet<OsString>,
) -> Result<(), QError> {
    for entry in files.list_os(target).map_err(|e| os_error(target, &e))? {
        if skip.contains(&entry) {
            continue;
        }
        copy_entry(files, &target.join(&entry), &staged.join(&entry))?;
    }
    Ok(())
}

fn name_error(name: &str) -> QError {
    QError::with_text(ErrorKind::Other, name)
}

/// The file stores only the name and indices. An explicit ordinal can have
/// no local spelling, but any spelling we do have must survive the write.
fn preserves_enum_indices(
    source: &crate::Domain,
    current: &crate::Domain,
    indices: &[i32],
) -> bool {
    if !super::disk::valid_enum_indices(current, indices) {
        return false;
    }
    if std::ptr::eq(source, current) || source.symbols.is_empty() {
        return true;
    }
    indices.iter().all(|&i| {
        i == i32::MIN
            || source
                .symbols
                .get(i as usize)
                .is_none_or(|s| *s == current.symbols[i as usize])
    })
}

impl Database {
    fn table_lock_key(&mut self, parent: &Path, name: &str) -> Option<TableLockKey> {
        let lock = lock_file(parent, name);
        match self.host.files().identity(&lock) {
            Ok(id) => Some(TableLockKey::File(id)),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => {
                let canon = self.host.files().canonical(parent).unwrap_or_else(|_| parent.to_owned());
                Some(TableLockKey::Path(canon, name.to_owned()))
            }
            Err(_) => None,
        }
    }

    fn table_lock_generation(&mut self, parent: &Path, name: &str) -> Option<u64> {
        let key = self.table_lock_key(parent, name)?;
        self.active_table_locks.get(&key).map(|lock| lock.generation)
    }

    fn bump_table_lock_generation(&mut self, parent: &Path, name: &str) {
        if let Some(key) = self.table_lock_key(parent, name)
            && let Some(lock) = self.active_table_locks.get_mut(&key)
        {
            lock.generation = lock.generation.wrapping_add(1);
        }
    }

    /// Run `f` holding the per-table exclusive lock `parent/.krustdb-table.<name>.lock`.
    /// Re-entrant for the same `Database` keyed by the OS lock inode so nested
    /// same-table mutations (including symlink and case-insensitive aliases)
    /// run under the outer lock instead of deadlocking.
    fn with_table_lock<R>(
        &mut self,
        target: &Path,
        create_parent: bool,
        f: impl FnOnce(&mut Self, &Path, &str) -> Result<R, QError>,
    ) -> Result<R, QError> {
        let (parent, name) = table_parts(target)?;
        if create_parent {
            self.host
                .files()
                .prepare_write_dir(&parent, true)
                .map_err(|e| os_error(&parent, &e))?;
        } else if self.host.files().stat(&parent).is_err() {
            return Err(os_error(target, &io::ErrorKind::NotFound.into()));
        }
        let lock = lock_file(&parent, &name);
        let existing_key = self.table_lock_key(&parent, &name);
        if let Some(ref key) = existing_key
            && let Some(active) = self.active_table_locks.get_mut(key)
        {
            active.depth += 1;
            let result = f(self, &parent, &name);
            if let Some(active) = self.active_table_locks.get_mut(key) {
                active.depth -= 1;
            }
            return result;
        }
        let fd = acquire_owned_table_lock(self.host.files(), &lock)?;
        let key = match self.host.files().fd_identity(fd) {
            Ok(id) => TableLockKey::File(id),
            Err(_) => {
                let canon = self.host.files().canonical(&parent).unwrap_or_else(|_| parent.clone());
                TableLockKey::Path(canon, name.clone())
            }
        };
        self.active_table_locks.insert(key.clone(), ActiveTableLock { depth: 1, generation: 0 });
        let result = f(self, &parent, &name);
        self.active_table_locks.remove(&key);
        fs::release_path_lock(self.host.files(), &lock, fd);
        result
    }

    fn column_companions(&mut self, path: &Path) -> Result<usize, QError> {
        let (files, key) = (self.host.files(), self.master_key.as_ref());
        let (header, _) = crate::encoded::read(files, path, key, 0, Some(16))
            .map_err(|e| os_error(path, &e))?;
        if header.starts_with(&[0xfd, 0x20]) {
            let (tag, _) = crate::encoded::read(files, path, key, 4082, Some(1)).map_err(|e| os_error(path, &e))?;
            if tag != [77] { return Ok(0); }
            let mut dictionary = path.as_os_str().to_owned();
            dictionary.push("##");
            if let Err(e) = files.entry_status(Path::new(&dictionary)) {
                if e.kind() == io::ErrorKind::NotFound { return Ok(1); }
                return Err(os_error(Path::new(&dictionary), &e));
            }
            let mut used = false;
            storage::load_with_catalog(files, path, key, None, Some(&self.globals), &mut used).map_err(|e| os_error(path, &e))?;
            return Ok(1 + usize::from(used));
        }
        Ok(usize::from(matches!(header.as_slice(), [0xfe, 0x20, tag @ 78..=96, ..] if *tag != 88)))
    }

    fn existing_table_owned_entries(
        &mut self,
        target: &Path,
        manifest_names: &[String],
    ) -> Result<(HashSet<OsString>, HashMap<String, usize>), QError> {
        let mut owned = HashSet::from([OsString::from(".d")]);
        let mut companions = HashMap::new();
        for name in manifest_names {
            let file = super::files::column_component(name)?;
            let count = self.column_companions(&target.join(&file))?;
            for entry in std::iter::once(file.clone()).chain(companion_names(&file, count)) {
                if !owned.insert(entry) { return Err(domain()); }
            }
            companions.insert(name.clone(), count);
        }
        Ok((owned, companions))
    }

    /// Reject publication when a new column file (or a newly required `<col>#`
    /// nested companion) would overwrite an unrelated entry already in `target`.
    fn check_new_entry_collisions(
        &mut self,
        target: &Path,
        old_owned: &HashSet<OsString>,
        new_owned: &HashSet<OsString>,
    ) -> Result<(), QError> {
        for entry in new_owned {
            if !old_owned.contains(entry) && self.host.files().entry_status(&target.join(entry)).is_ok() {
                return Err(QError::with_text(
                    ErrorKind::Domain,
                    format!("domain: column path collides with existing entry: {}", target.join(entry).display()),
                ));
            }
        }
        Ok(())
    }

    /// Write every column file (encoded as `encoding` says) and `.d` into an
    /// already-prepared staging directory `dir`, preserving column and manifest
    /// permissions when provided.
    fn write_splayed_contents(
        &mut self,
        dir: &Path,
        table: &Table,
        write: &SplayedWrite<'_>,
        modes: Option<&HashMap<OsString, u32>>,
        manifest_mode: Option<u32>,
    ) -> Result<Option<QError>, QError> {
        let names: Vec<_> = match write {
            SplayedWrite::Set(_) => table.columns().iter().map(|(name, _)| name.as_str()).collect(),
            SplayedWrite::Append(stored) => stored.columns.iter().map(String::as_str).collect(),
        };
        let mut domains = Domains::new();
        let mut old_count = None;
        let mut rejected_at = None;
        for (index, &name) in names.iter().enumerate() {
            let incoming = table.column(name).map_err(|_| QError::new(ErrorKind::Length))?;
            let appended;
            let file_encoding;
            let (column, encoding) = match write {
                SplayedWrite::Set(encoding) => (incoming, *encoding),
                SplayedWrite::Append(stored) => {
                    let crate::disk::Layout::Splayed { dir: source, .. } = &stored.layout else { unreachable!() };
                    if matches!(incoming, Column::Symbols(_)) {
                        if !self.q41_partial_upsert || index == 0 { return Err(type_error()); }
                        rejected_at = Some(index);
                        break;
                    }
                    let existing = self.read_column(&stored.root, source, name, &mut domains)?;
                    if !self.q41_partial_upsert && old_count.replace(existing.len()).is_some_and(|count| count != existing.len()) {
                        return Err(QError::new(ErrorKind::Length));
                    }
                    let file = super::files::column_component(name)?;
                    let path = source.join(&file);
                    let mut retained_options = None;
                    if existing.attr() == Attr::None && existing.same_type(incoming)
                        && !matches!(existing, Column::Bools(_) | Column::Enums(..))
                        && let Some(width) = crate::codec::width(existing.type_code() as u8)
                    {
                        let Some(options) = self.existing_file_options(&path)? else {
                            let dst = dir.join(&file);
                            let mode = modes.and_then(|m| m.get(&file)).copied();
                            ensure_staged_slot_free(self.host.files(), &dst)?;
                            stage_flat_append(self.host.files(), &path, &dst, &existing, incoming, width, mode)
                                .map_err(|e| os_error(&dst, &e))?;
                            continue;
                        };
                        retained_options = Some(options);
                    }
                    let attr = existing.attr();
                    let mut joined = existing.with_attr(Attr::None);
                    drop(existing);
                    if let Err(error) = joined.extend(incoming.clone()) {
                        if !self.q41_partial_upsert || index == 0 { return Err(type_error()); }
                        if error == crate::table::TableError::Capacity { return Err(super::table_error(error)); }
                        rejected_at = Some(index);
                        break;
                    }
                    appended = if attr != Attr::None && joined.has(attr) { joined.with_attr(attr) } else { joined };
                    file_encoding = Encoding::All(match retained_options {
                        Some(options) => Some(options),
                        None => self.existing_file_options(&path)?,
                    });
                    (&appended, &file_encoding)
                }
            };
            let file_name = super::files::column_component(name)?;
            let path = dir.join(&file_name);
            let options = self.options_for(encoding, Some(name), &path.display().to_string())?;
            let mode = modes.and_then(|m| m.get(&file_name)).copied();
            if let Column::Mixed(items) = column && !items.is_empty() {
                let image = storage::nested_image(items, items.attr()).ok_or_else(type_error)?;
                ensure_staged_slot_free(self.host.files(), &path)?;
                for (entry, bytes) in companion_names(&file_name, 2).zip(std::iter::once(&image.cells).chain(image.symbols.iter())) {
                    let companion = dir.join(&entry);
                    ensure_staged_slot_free(self.host.files(), &companion)?;
                    let options = self.options_for(encoding, Some(name), &companion.display().to_string())?;
                    let mode = modes.and_then(|m| m.get(&entry)).copied();
                    self.stage_bytes(&companion, bytes, options, mode)?;
                }
                self.stage_bytes(&path, &image.main, options, mode)?;
                continue;
            }
            ensure_staged_slot_free(self.host.files(), &path)?;
            self.stage_object(&path, &Value::column(column.clone()), options, mode)?;
        }
        /*
         * A type rejection leaves the rejected column and its successors byte-exact,
         * including their mapped companions. Filesystem failures abort staging.
         */
        if let (Some(index), SplayedWrite::Append(stored)) = (rejected_at, write) {
            let crate::disk::Layout::Splayed { dir: source, .. } = &stored.layout else { unreachable!() };
            for &name in &names[index..] {
                let file = super::files::column_component(name)?;
                let count = self.column_companions(&source.join(&file))?;
                for entry in std::iter::once(file.clone()).chain(companion_names(&file, count)) {
                    let dst = dir.join(&entry);
                    ensure_staged_slot_free(self.host.files(), &dst)?;
                    copy_entry(self.host.files(), &source.join(entry), &dst)?;
                }
            }
        }
        write_staged_manifest(self.host.files(), dir, names.into_iter(), manifest_mode)?;
        Ok(rejected_at.map(|_| type_error()))
    }

    /// Publish an already-populated hidden staging directory
    /// `.krustdb-table.<name>.staged` (backed by `.krustdb-table.<name>.staging`)
    /// into `parent/<name>` under the table lock. Refuses on any collision with
    /// unowned `.intent` or `.old` entries without disturbing them.
    fn publish_staged_locked(&mut self, parent: &Path, name: &str) -> Result<(), QError> {
        let target = parent.join(name);
        let staged = staged_dir(parent, name);
        let old = old_dir(parent, name);
        let intent = intent_file(parent, name);
        let files = self.host.files();
        let target_exists = files.stat(&target).is_ok();
        // Refuse collisions with unrelated entries before mutating anything.
        if files.entry_status(&intent).is_ok() && read_owned_intent(files, parent, name).is_none() {
            cleanup_owned_staging(files, parent, name);
            return Err(QError::with_text(
                ErrorKind::Domain,
                format!("table intent path holds unrelated data: {}", intent.display()),
            ));
        }
        if target_exists && files.entry_status(&old).is_ok() {
            cleanup_owned_staging(files, parent, name);
            return Err(QError::with_text(
                ErrorKind::Domain,
                format!("table backup path holds unrelated data: {}", old.display()),
            ));
        }
        if target_exists && let Err(err) = verify_removable_tree(files, &target) {
            cleanup_owned_staging(files, parent, name);
            return Err(err);
        }
        let target_mode = if target_exists {
            files.permissions(&target).ok().flatten()
        } else {
            None
        };
        let (intent_format, intent_payload) = if target_exists {
            (IntentFormat::ModernReplace, modern_intent_bytes(name))
        } else {
            (IntentFormat::ModernCreate, modern_create_intent_bytes(name))
        };
        if let Err(e) = fs::publish(files, &intent, &intent_payload) {
            if files.entry_status(&intent).is_err() {
                cleanup_owned_staging(files, parent, name);
            }
            return Err(os_error(&intent, &e));
        }
        if target_exists && let Err(e) = files.rename(&target, &old) {
            let _ = files.remove(&intent);
            cleanup_owned_staging(files, parent, name);
            return Err(os_error(&target, &e));
        }
        if let Some(mode) = target_mode {
            files.set_permissions(&staged, mode).map_err(|e| os_error(&staged, &e))?;
        }
        files.rename(&staged, &target).map_err(|e| os_error(&target, &e))?;
        files.sync_dir(parent).map_err(|e| os_error(parent, &e))?;
        self.finish_replacement(parent, name, intent_format)?;
        self.bump_table_lock_generation(parent, name);
        Ok(())
    }

    /// Stage `table` in a hidden sibling directory and atomically publish it
    /// into `parent/<name>` while holding the table lock. An append preserves
    /// unrelated files, symlinks, subdirectories and their permissions.
    fn stage_and_publish_locked(
        &mut self,
        parent: &Path,
        name: &str,
        table: &Table,
        write: SplayedWrite<'_>,
    ) -> Result<(), QError> {
        let target = parent.join(name);
        let staged = staged_dir(parent, name);
        let target_is_dir = self.host.files().stat(&target).is_ok_and(|m| m.kind == FileKind::Directory);
        let old_owned = match &write {
            SplayedWrite::Append(stored) => Some(self.existing_table_owned_entries(&target, &stored.columns)?.0),
            SplayedWrite::Set(_) => {
                planned_table_owned_entries(table)?;
                None
            }
        };
        let (col_modes, manifest_mode, target_mode) = if let Some(owned) = &old_owned {
            let mut modes = HashMap::new();
            for entry in owned {
                if entry == ".d" {
                    continue;
                }
                if let Ok(Some(mode)) = self.host.files().permissions(&target.join(entry)) {
                    modes.insert(entry.clone(), mode);
                }
            }
            let manifest_mode = self.host.files().permissions(&target.join(".d")).ok().flatten();
            let target_mode = self.host.files().permissions(&target).ok().flatten();
            (Some(modes), manifest_mode, target_mode)
        } else {
            let target_mode = if target_is_dir {
                self.host.files().permissions(&target).ok().flatten()
            } else {
                None
            };
            (None, None, target_mode)
        };
        init_staged_dir(self.host.files(), parent, name, target_mode)?;
        let stage_result = (|| -> Result<Option<QError>, QError> {
            let rejected = self.write_splayed_contents(&staged, table, &write, col_modes.as_ref(), manifest_mode)?;
            if let Some(old_owned) = &old_owned {
                let staged_entries = self.host.files().list_os(&staged).map_err(|e| os_error(&staged, &e))?;
                let new_owned: HashSet<_> = staged_entries.into_iter().collect();
                self.check_new_entry_collisions(&target, old_owned, &new_owned)?;
                let skip = old_owned.union(&new_owned).cloned().collect();
                copy_extra_entries(self.host.files(), &target, &staged, &skip)?;
            }
            /*
             * All private payloads are individually synced. Flush the complete
             * namespace, including extras and .d, before writing the intent.
             */
            self.host.files().sync_dir(&staged).map_err(|e| os_error(&staged, &e))?;
            Ok(rejected)
        })();
        let rejected = stage_result.inspect_err(|_| cleanup_owned_staging(self.host.files(), parent, name))?;
        self.publish_staged_locked(parent, name)?;
        rejected.map_or(Ok(()), Err)
    }

    /// Write a table splayed in `dir`: stage every column and `.d` in a
    /// hidden sibling directory and publish the whole directory atomically.
    /// Symbol columns must be enumerated first.
    pub(super) fn write_splayed(&mut self, dir: &Path, table: &Value, encoding: &Encoding) -> Result<(), QError> {
        let Value::Table(table) = table else { return Err(type_error()) };
        if table.columns().iter().any(|(_, c)| matches!(c, Column::Symbols(_))) {
            return Err(type_error());
        }
        self.with_table_lock(dir, true, |db, parent, name| {
            db.recover_table_locked(parent, name)?;
            db.stage_and_publish_locked(parent, name, table, SplayedWrite::Set(encoding))
        })
    }

    /// `` `:dir/ upsert t ``: append rows to every column of a splayed
    /// table. Symbols must be enumerated with the table's domain.
    ///
    /// Serialized per table across processes under `.krustdb-table.<name>.lock`,
    /// staged into a hidden sibling directory preserving each column's encoding
    /// and any unrelated files or directories inside the table, and published
    /// as a whole directory through a durable intent so readers never see mixed
    /// columns and concurrent appends never lose rows.
    pub(super) fn append_splayed(&mut self, dir: &Path, rows: &Value) -> Result<(), QError> {
        let Value::Table(rows) = rows else { return Err(type_error()) };
        self.with_table_lock(dir, false, |db, parent, name| {
            let target = parent.join(name);
            db.recover_table_locked(parent, name)?;
            let Value::Disk(current) = db.splayed_unlocked(&target, super::files::path_symbol(&target, true))? else { unreachable!() };
            db.stage_and_publish_locked(parent, name, rows, SplayedWrite::Append(&current))
        })
    }

    /// Whether `dir` currently has a pending table replacement or legacy
    /// append intent that requires recovery.
    pub(super) fn has_pending_recovery(&mut self, dir: &Path) -> bool {
        let files = self.host.files();
        if read_legacy_append_columns(files, dir).is_some() {
            return true;
        }
        if let Ok((parent, name)) = table_parts(dir) {
            return read_owned_intent(files, &parent, &name).is_some();
        }
        false
    }

    /// Recover any interrupted replacement or legacy append on `dir` if an
    /// intent is present. Acquires the table lock so recovery never races
    /// with a live writer.
    pub(super) fn recover_table_if_needed(&mut self, dir: &Path) -> Result<(), QError> {
        if !self.has_pending_recovery(dir) {
            return Ok(());
        }
        self.with_table_lock(dir, false, |db, parent, name| db.recover_table_locked(parent, name))
    }

    /// Recover a single splayed table while holding its lock.
    fn recover_table_locked(&mut self, parent: &Path, name: &str) -> Result<(), QError> {
        let target = parent.join(name);
        let staged = staged_dir(parent, name);
        let files = self.host.files();
        if let Some(format) = read_owned_intent(files, parent, name) {
            let (fmt_staged, fmt_old) = match format {
                IntentFormat::ModernReplace => (staged_dir(parent, name), Some(old_dir(parent, name))),
                IntentFormat::ModernCreate => (staged_dir(parent, name), None),
                IntentFormat::Legacy => (legacy_staged_dir(parent, name), Some(legacy_old_dir(parent, name))),
            };
            if files.stat(&target).is_err() {
                if files.stat(&fmt_staged).is_ok() {
                    files.rename(&fmt_staged, &target).map_err(|e| os_error(&target, &e))?;
                    files.sync_dir(parent).map_err(|e| os_error(parent, &e))?;
                } else if let Some(ref old) = fmt_old
                    && files.stat(old).is_ok()
                {
                    files.rename(old, &target).map_err(|e| os_error(&target, &e))?;
                    files.sync_dir(parent).map_err(|e| os_error(parent, &e))?;
                }
            }
            if files.entry_status(&fmt_staged).is_ok() {
                fs::remove_dir_all(files, &fmt_staged).map_err(|e| os_error(&fmt_staged, &e))?;
            }
            self.finish_replacement(parent, name, format)?;
        } else if read_owned_staging(files, parent, name) {
            if files.entry_status(&staged).is_ok() {
                fs::remove_dir_all(files, &staged).map_err(|e| os_error(&staged, &e))?;
            }
            let staging = staging_file(parent, name);
            match files.remove(&staging) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(os_error(&staging, &e)),
            }
            files.sync_dir(parent).map_err(|e| os_error(parent, &e))?;
        }
        self.finish_append(&target)?;
        Ok(())
    }

    /// Finish a legacy in-place append to `dir` that committed `.append` but
    /// did not complete: move each staged column listed in `.append` into place,
    /// then drop the intent. Unrelated `.append` or `.*.new` files are untouched.
    pub(super) fn finish_append(&mut self, dir: &Path) -> Result<(), QError> {
        let files = self.host.files();
        let Some(columns) = read_legacy_append_columns(files, dir) else {
            return Ok(());
        };
        let intent = dir.join(APPEND_INTENT);
        for name in columns {
            let staged = staged_column(dir, &name);
            match files.rename(&staged, &dir.join(&name)) {
                Ok(()) => {}
                // Moved by an earlier attempt.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(os_error(&staged, &e)),
            }
        }
        files.sync_dir(dir).map_err(|e| os_error(dir, &e))?;
        match files.remove(&intent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(os_error(&intent, &e)),
        }
        files.sync_dir(dir).map_err(|e| os_error(dir, &e))
    }

    pub(super) fn rollover_tables(&mut self, port: &Value, root: &Path, partition: &Value, field: Sym) -> Result<Value, QError> {
        self.check_file_access()?;
        self.check_binding_write()?;
        PartitionKind::directory(partition).ok_or_else(type_error)?;
        let mut tables = Vec::new();
        for name in self.members(".") {
            match self.globals.get(&name) {
                Some(Value::Table(table)) => {
                    if name == "sym" { return Err(domain()); }
                    table.column(&field.name_key()).map_err(|_| name_error(&field.to_str_lossy()))?;
                    let revision = self.binding_revision(&name);
                    tables.push((name, revision, table.select_rows(&[]), table.row_count() == 0));
                }
                Some(Value::Dict(d)) if d.is_keyed_table() => return Err(type_error()),
                _ => {}
            }
        }
        let current = |db: &Self| {
            tables
                .iter()
                .all(|(name, rev, _, _)| db.binding_revision(name) == *rev)
        };
        let handle = self.hopen(port)?;
        let Value::Int(id) = handle else { unreachable!() };
        let result = (|| {
            // Accepting the connection and waiting for its reply can both dispatch callbacks.
            if !current(self) { return Err(QError::from_text("conflict")); }
            let mut root_session = Session::default();
            for (name, _, _, empty) in &tables {
                let symbol = Sym::from_name_key(name);
                if *empty {
                    let target = self.partition_target(root, partition, symbol)?.join(".d");
                    match self.host.files().stat(&target) {
                        Ok(_) => continue,
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => return Err(os_error(&target, &err)),
                    }
                }
                self.write_partition(&mut root_session, root, partition, Some(field), symbol, "sym")?;
            }
            self.call(id, Value::Vector(Column::Chars(b"\\l .".to_vec().into())), true)
        })();
        let closed = self.hclose(&handle);
        result?;
        closed?;
        if !current(self) { return Err(QError::from_text("conflict")); }
        for (name, _, empty, _) in tables {
            self.bind(name, Value::Table(Arc::new(empty)))?;
        }
        Ok(Value::Unit)
    }

    /// `.Q.dpft` and its variants: write table `name` as partition `value`
    /// of `root`, enumerating symbols against `domain`. With a field, rows
    /// are sorted by it, it moves first and is marked parted.
    pub(super) fn write_partition(&mut self, session: &mut Session, root: &Path, value: &Value, field: Option<Sym>, name: Sym, domain: &str) -> Result<PathBuf, QError> {
        self.check_file_access()?;
        let target = self.partition_target(root, value, name)?;
        let name_str = name.name_key();
        let source = match self.globals.get(name_str.as_ref()) {
            Some(Value::Table(t)) => Arc::clone(t),
            Some(_) => return Err(type_error()),
            None => return Err(name_error(&name_str)),
        };
        // Enumerate in the table's own order, then sort.
        let Value::Table(enumerated) = self.enumerate_table(session, root, domain, &Value::Table(Arc::clone(&source)))? else { unreachable!() };
        let mut table = (*enumerated).clone();
        if let Some(field) = field {
            let field_key = field.name_key();
            if table.column(&field_key).is_err() {
                return Err(name_error(&field.to_str_lossy()));
            }
            let sorted = ops::dyad(crate::Builtin::Xasc, &Value::Symbol(field), &Value::Table(Arc::new(table)))?;
            let Value::Table(sorted) = sorted else { unreachable!() };
            let mut columns: Vec<(String, Column)> = sorted.columns().to_vec();
            let at = columns.iter().position(|(n, _)| n.as_str() == field_key.as_ref()).expect("present");
            let (key, column) = columns.remove(at);
            let parted = if column.has(Attr::Parted) { column.with_attr(Attr::Parted) } else { column };
            columns.insert(0, (key, parted));
            table = Table::new(columns).map_err(|_| type_error())?;
        }
        self.publish_partition_table(&target, &Value::Table(Arc::new(table)))?;
        /*
         * Sorting an already ordered field promotes the source column's
         * metadata too. Keep unsorted input rows in their original order.
         */
        if let Some(field) = field
            && matches!(self.globals.get(name_str.as_ref()), Some(Value::Table(current)) if Arc::ptr_eq(current, &source))
            && let Some(updated) = super::mark_table_col_sorted(&source, &field.name_key())
        {
            self.bind(name_str.into_owned(), Value::Table(Arc::new(updated)))?;
        }
        Ok(target)
    }

    pub(super) fn publish_import(&mut self, session: &mut Session, root: &Path, target: &Path, table: Table) -> Result<(), QError> {
        self.with_table_lock(target, true, |db, parent, name| {
            db.recover_table_locked(parent, name)?;
            let target = parent.join(name);
            let existing = match db.host.files().stat(&target) {
                Ok(_) => true,
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(os_error(&target, &e)),
            };
            let rows = db.enumerate_table(session, root, "sym", &Value::Table(Arc::new(table)))?;
            if existing { db.append_splayed(&target, &rows) } else { db.publish_partition_table(&target, &rows) }
        })
    }

    /// Stage a partition table in a hidden sibling, then rename it into
    /// place; replacing an existing one goes through a durable intent.
    pub(super) fn publish_partition_table(&mut self, target: &Path, table: &Value) -> Result<(), QError> {
        self.write_splayed(target, table, &Encoding::Default)
    }

    /// Remove the old generation (when owned by the intent), the intent, and
    /// any complete sibling staging ownership record once the new table is in place.
    fn finish_replacement(&mut self, parent: &Path, name: &str, format: IntentFormat) -> Result<(), QError> {
        let files = self.host.files();
        let (old, intent, modern) = match format {
            IntentFormat::ModernReplace => (Some(old_dir(parent, name)), intent_file(parent, name), true),
            IntentFormat::ModernCreate => (None, intent_file(parent, name), true),
            IntentFormat::Legacy => (Some(legacy_old_dir(parent, name)), legacy_intent_file(parent, name), false),
        };
        if let Some(old) = old
            && files.entry_status(&old).is_ok()
        {
            fs::remove_dir_all(files, &old).map_err(|e| os_error(&old, &e))?;
        }
        match files.remove(&intent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(os_error(&intent, &e)),
        }
        if modern && read_owned_staging(files, parent, name) {
            let staging = staging_file(parent, name);
            match files.remove(&staging) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(os_error(&staging, &e)),
            }
        }
        files.sync_dir(parent).map_err(|e| os_error(parent, &e))
    }

    /// Complete every interrupted table replacement and clean up abandoned
    /// engine-owned staging directories or idle lock files directly inside `dir`.
    /// Unrelated or ambiguous hidden files and directories are left untouched.
    pub(super) fn recover_dir_tables(&mut self, dir: &Path) -> Result<(), QError> {
        storage::family::recover(self.host.files(), dir).map_err(|e| os_error(dir, &e))?;
        let Ok(names) = self.host.files().list(dir) else { return Ok(()) };
        let mut tables: Vec<String> = Vec::new();
        for hidden in &names {
            if let Some(rest) = hidden.strip_prefix(TABLE_ARTIFACT_PREFIX) {
                if let Some(table) = rest.strip_suffix(".intent")
                    && !table.is_empty()
                    && matches!(
                        read_owned_intent(self.host.files(), dir, table),
                        Some(IntentFormat::ModernReplace | IntentFormat::ModernCreate)
                    )
                    && !tables.iter().any(|t| t == table)
                {
                    tables.push(table.to_owned());
                } else if let Some(table) = rest.strip_suffix(".staging")
                    && !table.is_empty()
                    && read_owned_staging(self.host.files(), dir, table)
                    && !tables.iter().any(|t| t == table)
                {
                    tables.push(table.to_owned());
                }
            } else if let Some(table) = hidden.strip_prefix('.').and_then(|n| n.strip_suffix(".intent"))
                && !table.is_empty()
                && read_owned_intent(self.host.files(), dir, table) == Some(IntentFormat::Legacy)
                && !tables.iter().any(|t| t == table)
            {
                tables.push(table.to_owned());
            }
        }
        let recovered = !tables.is_empty();
        for table in tables {
            let target = dir.join(&table);
            self.with_table_lock(&target, false, |db, parent, name| db.recover_table_locked(parent, name))?;
        }
        /*
         * A clean pass has not renamed anything. Reuse its candidate names
         * only for this best-effort sweep. Lock identity and ownership are
         * always checked against the live entry, including after a rebind.
         */
        let names = if recovered {
            let Ok(refreshed) = self.host.files().list(dir) else { return Ok(()) };
            refreshed
        } else { names };
        for hidden in names {
            if let Some(table) = hidden.strip_prefix(TABLE_ARTIFACT_PREFIX).and_then(|n| n.strip_suffix(".lock"))
                && !table.is_empty()
            {
                let lock = dir.join(&hidden);
                if matches!(self.host.files().entry_status(&lock), Ok(EntryStatus::File))
                    && let Ok(fd) = lock_existing(self.host.files(), &lock, false)
                {
                    let owned = read_owned_lock(self.host.files(), fd).unwrap_or(false);
                    if owned {
                        fs::release_path_lock(self.host.files(), &lock, fd);
                    } else {
                        let _ = self.host.files().close(fd);
                    }
                }
            }
        }
        Ok(())
    }

    /// Finish every committed legacy append under a database root: in its
    /// splayed tables and in each partition's tables.
    pub(super) fn finish_appends_under(&mut self, root: &Path, segments: &[PathBuf]) -> Result<(), QError> {
        let mut tables = Vec::new();
        let files = self.host.files();
        let root_names = files.list(root).ok();
        for name in root_names.iter().flatten() {
            let dir = root.join(name);
            if !name.starts_with('.') && PartitionKind::parse(name).is_none() && read_legacy_append_columns(files, &dir).is_some() {
                tables.push(dir);
            }
        }
        for segment in segments {
            // No recovery runs until the complete legacy append scan ends.
            let separate;
            let entries = if segment == root && let Some(entries) = &root_names {
                entries
            } else {
                separate = files.list(segment).unwrap_or_default();
                &separate
            };
            for partition in entries {
                if PartitionKind::parse(partition).is_none() {
                    continue;
                }
                let dir = segment.join(partition);
                for table in files.list(&dir).unwrap_or_default() {
                    let table = dir.join(table);
                    if read_legacy_append_columns(files, &table).is_some() {
                        tables.push(table);
                    }
                }
            }
        }
        for table in tables {
            self.recover_table_if_needed(&table)?;
        }
        Ok(())
    }

    /// Complete every interrupted replacement under a segment root: move a
    /// staged generation into a vacant name, or keep the one in place, then
    /// drop the leftovers. Staged directories without an intent are
    /// abandoned writes and are removed.
    pub(super) fn recover_partitions(&mut self, segment: &Path) -> Result<(), QError> {
        let Ok(entries) = self.host.files().list(segment) else { return Ok(()) };
        for entry in entries {
            if PartitionKind::parse(&entry).is_none() {
                continue;
            }
            let dir = segment.join(&entry);
            self.recover_dir_tables(&dir)?;
        }
        Ok(())
    }

    /// `.Q.chk`: give every partition each partitioned table, writing an
    /// empty table with the latest schema where one is missing. Returns,
    /// for each table, the partitions it filled.
    pub(super) fn check_partitions(&mut self, root: &Path) -> Result<Value, QError> {
        self.check_file_access()?;
        let mut partitions = Vec::new();
        for segment in self.segment_dirs(root)? {
            for name in self.host.files().list(&segment).map_err(|e| os_error(&segment, &e))? {
                if let Some((_, value)) = PartitionKind::parse(&name) {
                    let dir = segment.join(name);
                    if self.host.files().stat(&dir).map_err(|e| os_error(&dir, &e))?.kind == FileKind::Directory {
                        partitions.push((super::disk::partition_order(&value), dir));
                    }
                }
            }
        }
        partitions.sort_by_key(|(value, _)| *value);
        let mut latest: std::collections::BTreeMap<String, PathBuf> = std::collections::BTreeMap::new();
        for (_, dir) in &partitions {
            for table in self.host.files().list(dir).map_err(|e| os_error(dir, &e))? {
                if !table.starts_with('.') && self.host.files().stat(&dir.join(&table).join(".d")).is_ok() {
                    let path = dir.join(&table);
                    latest.insert(table, path);
                }
            }
        }
        let mut filled = Vec::new();
        for (table, source) in latest {
            let columns = read_manifest(self.host.files(), &source)?;
            let mut domains = Domains::new();
            let empty = columns.iter().map(|c| Ok((c.clone(), self.read_column(root, &source, c, &mut domains)?.select_rows(&[])))).collect::<Result<Vec<_>, QError>>()?;
            let empty = Value::Table(Arc::new(Table::new(empty).map_err(|_| type_error())?));
            let mut written = Vec::new();
            for (_, partition) in &partitions {
                let target = partition.join(&table);
                match self.host.files().stat(&target) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {},
                    Err(e) => return Err(os_error(&target, &e)),
                }
                self.with_table_lock(&target, true, |db, parent, name| {
                    db.recover_table_locked(parent, name)?;
                    match db.host.files().stat(&target) {
                        Ok(_) => Ok(()),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            let Value::Table(t) = &empty else { unreachable!() };
                            db.stage_and_publish_locked(parent, name, t, SplayedWrite::Set(&Encoding::Default))?;
                            let Value::Symbol(path) = super::files::file_symbol(partition, false) else { unreachable!() };
                            written.push(path);
                            Ok(())
                        }
                        Err(e) => Err(os_error(&target, &e)),
                    }
                })?;
            }
            filled.push(Value::Vector(Column::Symbols(written.into())));
        }
        Ok(Value::List(filled.into()))
    }

    /// A table column uses the domain above the table, even when a sibling
    /// has that name. A standalone file can have its domain beside it.
    fn is_manifest_column(&mut self, path: &Path) -> Result<bool, QError> {
        let Some(file) = path.file_name() else {
            return Ok(false);
        };
        let dir = parent_dir(path);
        let manifest = dir.join(".d");
        if let Err(error) = self.host.files().stat(&manifest) {
            return if error.kind() == io::ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(os_error(&manifest, &error))
            };
        }
        let files = self.host.files();
        let names = super::disk::manifest_symbols(files, dir)?;
        if names.contains(&super::files::os_name_to_sym(file)) {
            return Ok(true);
        }
        /*
         * A case-insensitive volume can open a listed column under a
         * different spelling. Resolve it without interning another name.
         * A separate symlink to the column keeps its own lookup context.
         */
        let resolved = match files.canonical(path) {
            Ok(resolved) => resolved,
            Err(e) if e.kind() == io::ErrorKind::Unsupported => return Ok(false),
            Err(e) => return Err(os_error(path, &e)),
        };
        let Some(actual) = resolved.file_name().filter(|&name| name != file) else {
            return Ok(false);
        };
        if !names
            .iter()
            .any(|name| name.as_bytes() == actual.as_encoded_bytes())
        {
            return Ok(false);
        }
        Ok(matches!(
            files.entry_status(path).map_err(|e| os_error(path, &e))?,
            EntryStatus::File
        ))
    }

    fn file_domain(
        &mut self,
        path: &Path,
        name: &str,
        previous: Option<&Arc<crate::Domain>>,
    ) -> Result<Arc<crate::Domain>, QError> {
        let component = super::files::column_component(name)?;
        for root in path.ancestors().skip(1) {
            if root.as_os_str().is_empty() {
                break;
            }
            let local = path.parent() == Some(root);
            if local && path.file_name() == Some(component.as_os_str()) {
                continue;
            }
            let candidate = root.join(&component);
            match self.host.files().stat(&candidate) {
                Ok(meta) if meta.kind == FileKind::File => {}
                Ok(_) => continue,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(os_error(&candidate, &error)),
            }
            if local && self.is_manifest_column(path)? {
                continue;
            }
            return self.read_domain(root, name, previous);
        }
        self.read_domain(Path::new("."), name, previous)
    }

    /// Load the value of a file that may be an enumerated column, finding
    /// its domain in a directory above it.
    pub(super) fn load_enumerated(&mut self, path: &Path) -> Result<Value, QError> {
        match storage::load_object(self.host.files(), path, self.master_key.as_ref(), Some(&self.globals)).map_err(|e| os_error(path, &e))? {
            storage::Stored::Value(value) => Ok(value),
            storage::Stored::Enumerated { domain, indices } => {
                let shared = self.file_domain(path, &domain, None)?;
                Ok(Value::Vector(Column::Enums(shared, indices)))
            }
        }
    }

    /// `` @[`:dir/;`col;f] ``, `` @[`:dir/;`col;f;y] `` and
    /// `` .[`:file;();f;y] ``: amend a file, or one column of a splayed
    /// table, leaving `.d` unchanged even for a new file. Splayed column
    /// amendments publish a whole new table directory under the table lock,
    /// preserving all unrelated files and subdirectories inside the table.
    pub(super) fn amend_file(&mut self, session: &mut Session, path: &Path, column: Option<&Value>, f: &Value, y: Option<&Value>) -> Result<Value, QError> {
        self.check_file_access()?;
        let splayed = super::files::path_ends_with_slash(path);
        let base = super::files::trim_trailing_slashes(path);
        let column_name = match column {
            Some(Value::Symbol(name)) if splayed || self.host.files().stat(&base).is_ok_and(|m| m.kind == FileKind::Directory) => Some(*name),
            Some(_) => return Err(type_error()),
            None => None,
        };
        if let Some(name) = column_name {
            self.with_table_lock(&base, false, |db, parent, table_name| {
                let target = parent.join(table_name);
                db.recover_table_locked(parent, table_name)?;
                let col_key = name.name_key();
                let col_file = super::files::column_component(&col_key)?;
                let file = target.join(&col_file);
                let initial_names = read_manifest(db.host.files(), &target)?;
                let initially_in_manifest = initial_names.iter().any(|n| n.as_str() == col_key.as_ref());
                if !initially_in_manifest && db.host.files().entry_status(&file).is_ok() {
                    return Err(QError::with_text(
                        ErrorKind::Domain,
                        format!("domain: column path collides with existing entry: {}", file.display()),
                    ));
                }
                let current = if initially_in_manifest && db.host.files().stat(&file).is_ok() {
                    Some(db.load_enumerated(&file)?)
                } else {
                    None
                };
                let start_gen = db.table_lock_generation(parent, table_name);
                let start_id = db.host.files().identity(&target).ok();
                let updated = match (f, current, y) {
                    (Value::Function(crate::Builtin::Assign), _, Some(y)) => y.clone(),
                    (f, Some(old), Some(y)) => db.apply_value(session, f, vec![old, y.clone()])?,
                    (f, Some(old), None) => db.apply_value(session, f, vec![old])?,
                    (_, None, _) => return Err(os_error(&file, &io::ErrorKind::NotFound.into())),
                };
                if matches!(updated, Value::Vector(Column::Symbols(_))) {
                    return Err(type_error());
                }
                /*
                 * Re-read options, permissions and manifest after evaluating `f`
                 * so nested same-table amendments are preserved in the published generation.
                 */
                let names = read_manifest(db.host.files(), &target)?;
                let col_in_manifest = names.iter().any(|n| n.as_str() == col_key.as_ref());
                if !col_in_manifest && db.host.files().entry_status(&file).is_ok() {
                    return Err(QError::with_text(
                        ErrorKind::Domain,
                        format!("domain: column path collides with existing entry: {}", file.display()),
                    ));
                }
                let old_companions = if col_in_manifest { db.column_companions(&file)? } else { 0 };
                let options = db.options_kept(&file)?;
                let amended_mode = db.host.files().permissions(&file).ok().flatten();
                let target_mode = db.host.files().permissions(&target).ok().flatten();
                /*
                 * If a nested mutation replaced this table during `f` (e.g. a nested
                 * upsert), refuse to publish a mismatched column length.
                 */
                if (db.table_lock_generation(parent, table_name) != start_gen
                    || db.host.files().identity(&target).ok() != start_id)
                    && let Some(updated_len) = updated.list_count()
                {
                    let mut check_domains = Domains::new();
                    for existing_col in &names {
                        if existing_col.as_str() == col_key.as_ref() {
                            continue;
                        }
                        let col = db.read_column(parent, &target, existing_col, &mut check_domains)?;
                        if col.len() != updated_len {
                            return Err(QError::new(ErrorKind::Length));
                        }
                    }
                }
                if col_in_manifest && let Value::Vector(Column::Enums(source, indices)) = &updated {
                    let stale = || {
                        QError::with_text(
                            ErrorKind::Domain,
                            "splayed column domain changed during amendment",
                        )
                    };
                    let current = db
                        .file_domain(&file, &source.name.name_key(), Some(source))
                        .map_err(|_| stale())?;
                    if !preserves_enum_indices(source, &current, indices) {
                        return Err(stale());
                    }
                }
                let staged = staged_dir(parent, table_name);
                init_staged_dir(db.host.files(), parent, table_name, target_mode)?;
                let stage_result = (|| -> Result<(), QError> {
                    let mut skip: HashSet<OsString> = HashSet::with_capacity(names.len() + 3);
                    skip.insert(col_file.clone());
                    skip.extend(companion_names(&col_file, old_companions));
                    // Copy unchanged manifest columns verbatim, preserving encoding, symlinks, and mode.
                    for existing_col in &names {
                        if existing_col.as_str() == col_key.as_ref() {
                            continue;
                        }
                        let existing_file = super::files::column_component(existing_col)?;
                        let dst = staged.join(&existing_file);
                        ensure_staged_slot_free(db.host.files(), &dst)?;
                        copy_manifest_column(db.host.files(), &target.join(&existing_file), &dst)?;
                        skip.insert(existing_file);
                    }
                    // Preserve any unrelated files, symlinks, and nested subdirectories (with permissions).
                    copy_extra_entries(db.host.files(), &target, &staged, &skip)?;
                    let amended_dst = staged.join(&col_file);
                    ensure_staged_slot_free(db.host.files(), &amended_dst)?;
                    db.stage_object(&amended_dst, &updated, options, amended_mode)?;
                    db.host.files().sync_dir(&staged).map_err(|e| os_error(&staged, &e))
                })();
                if let Err(err) = stage_result {
                    cleanup_owned_staging(db.host.files(), parent, table_name);
                    return Err(err);
                }
                db.publish_staged_locked(parent, table_name)
            })?;
            return Ok(super::files::file_symbol(&base, true));
        }

        let file = base;
        let exists = self.host.files().stat(&file).is_ok();
        let file_mode = if exists { self.host.files().permissions(&file).ok().flatten() } else { None };
        let current = if exists { Some(self.load_enumerated(&file)?) } else { None };
        let updated = match (f, current, y) {
            (Value::Function(crate::Builtin::Assign), _, Some(y)) => y.clone(),
            (f, Some(old), Some(y)) => self.apply_value(session, f, vec![old, y.clone()])?,
            (f, Some(old), None) => self.apply_value(session, f, vec![old])?,
            (_, None, _) => return Err(os_error(&file, &io::ErrorKind::NotFound.into())),
        };
        let options = self.options_kept(&file)?;
        storage::family::write(self.host.files(), &file, &updated, options.as_ref(), self.master_key.as_ref(), file_mode, Some(&self.globals))
            .map_err(|e| os_error(&file, &e))?;
        Ok(super::files::file_symbol(&file, splayed))
    }

    /// Execute an `update` query against a splayed table on disk, rewriting
    /// only the changed or newly added columns through staged publication.
    pub(super) fn update_splayed(
        &mut self,
        session: &mut Session,
        plan: &super::query::QueryPlan,
        dir: &Path,
    ) -> Result<(), QError> {
        self.with_table_lock(dir, false, |db, parent, table_name| {
            let target = parent.join(table_name);
            db.recover_table_locked(parent, table_name)?;
            let manifest_names = read_manifest(db.host.files(), &target)?;
            let mut domains = super::disk::Domains::new();
            let mut existing_cols = Vec::with_capacity(manifest_names.len());
            for name in &manifest_names {
                let col = db.read_column(parent, &target, name, &mut domains)?;
                existing_cols.push((name.clone(), col));
            }
            let existing = Table::new(existing_cols).map_err(|_| type_error())?;
            let (old_owned, old_nested) = db.existing_table_owned_entries(&target, &manifest_names)?;
            let start_gen = db.table_lock_generation(parent, table_name);
            let start_id = db.host.files().identity(&target).ok();
            let mut start_cols = Vec::with_capacity(manifest_names.len());
            for name in &manifest_names {
                let file = super::files::column_component(name)?;
                let ids = column_identities(db.host.files(), &target, &file, old_nested[name]);
                start_cols.push((name, file, ids));
            }
            let updated = db.update_table(session, plan, &existing)?;

            let changed_names: HashSet<String> = plan.columns.iter()
                .map(|(n, _)| n.clone().unwrap_or_else(|| "x".into()))
                .collect();
            /*
             * Reject a stale outer update if a callback mutated ANY part of this
             * table while evaluating the update clauses (including direct writes
             * to columns named in the update, which would otherwise overwrite
             * unselected rows on a filtered update).
             */
            let stale =
                || QError::with_text(ErrorKind::Domain, "splayed table changed during update");
            let current_manifest = read_manifest(db.host.files(), &target)?;
            if db.table_lock_generation(parent, table_name) != start_gen
                || db.host.files().identity(&target).ok() != start_id
                || current_manifest != manifest_names
            {
                return Err(stale());
            }
            for (col_name, file_name, ids) in &start_cols {
                let count = db
                    .column_companions(&target.join(file_name))
                    .map_err(|_| stale())?;
                if column_identities(db.host.files(), &target, file_name, count) != *ids {
                    return Err(stale());
                }
                let current_col = db
                    .read_column(parent, &target, col_name, &mut domains)
                    .map_err(|_| stale())?;
                let original_col = existing.column(col_name).map_err(|_| type_error())?;
                if current_col.len() != updated.row_count()
                    || !current_col.same_type(original_col)
                    || current_col != *original_col
                {
                    return Err(stale());
                }
            }
            for (col_name, col) in updated.columns() {
                if changed_names.contains(col_name) && matches!(col, Column::Symbols(_)) {
                    return Err(type_error());
                }
            }
            /*
             * Column checks above use the original domains. A callback can
             * replace the domain file or global without touching the table.
             * Appends are safe only if all previous ordinals keep their meaning.
             */
            for (name, original) in &mut domains {
                let current = db
                    .read_domain(parent, name, Some(original))
                    .map_err(|_| stale())?;
                if !Arc::ptr_eq(&current, original)
                    && !current.symbols.starts_with(&original.symbols)
                {
                    return Err(stale());
                }
                *original = current;
            }
            /*
             * New columns and unfiltered replacements can carry a different
             * domain even when the original files are completely unchanged.
             */
            for (name, column) in updated.columns() {
                let Column::Enums(source, indices) = column else {
                    continue;
                };
                if !changed_names.contains(name) {
                    continue;
                }
                let key = source.name.name_key();
                let current = if let Some(found) = domains.get(key.as_ref()) {
                    found
                } else {
                    let loaded = db
                        .read_domain(parent, &key, Some(source))
                        .map_err(|_| stale())?;
                    domains.entry(key.into_owned()).or_insert(loaded)
                };
                if !preserves_enum_indices(source, current, indices) {
                    return Err(stale());
                }
            }
            let new_owned = planned_table_owned_entries(&updated)?;
            db.check_new_entry_collisions(&target, &old_owned, &new_owned)?;

            let manifest_mode = db.host.files().permissions(&target.join(".d")).ok().flatten();
            let target_mode = db.host.files().permissions(&target).ok().flatten();
            let staged = staged_dir(parent, table_name);
            init_staged_dir(db.host.files(), parent, table_name, target_mode)?;

            let stage_result = (|| -> Result<(), QError> {
                let skip: HashSet<OsString> = old_owned.union(&new_owned).cloned().collect();

                /*
                 * Copy unchanged columns (and their nested `#` companion only when
                 * the existing column actually uses one) verbatim.
                 */
                for col_name in &manifest_names {
                    if changed_names.contains(col_name) {
                        continue;
                    }
                    let file_name = super::files::column_component(col_name)?;
                    let dst = staged.join(&file_name);
                    ensure_staged_slot_free(db.host.files(), &dst)?;
                    copy_manifest_column(db.host.files(), &target.join(&file_name), &dst)?;
                    for comp in companion_names(&file_name, old_nested[col_name]) {
                        let comp_dst = staged.join(&comp);
                        ensure_staged_slot_free(db.host.files(), &comp_dst)?;
                        copy_entry(db.host.files(), &target.join(&comp), &comp_dst)?;
                    }
                }

                // Write only changed or added columns, preserving existing encodings and modes.
                for (col_name, column) in updated.columns() {
                    if !changed_names.contains(col_name) {
                        continue;
                    }
                    let file_name = super::files::column_component(col_name)?;
                    let src_path = target.join(&file_name);
                    let dst_path = staged.join(&file_name);
                    let options = if old_owned.contains(&file_name) {
                        db.options_kept(&src_path)?
                    } else {
                        None
                    };
                    let mode = if old_owned.contains(&file_name) {
                        db.host.files().permissions(&src_path).ok().flatten()
                    } else {
                        None
                    };
                    if let Column::Mixed(items) = column && !items.is_empty() {
                        let image = storage::nested_image(items, items.attr()).ok_or_else(type_error)?;
                        ensure_staged_slot_free(db.host.files(), &dst_path)?;
                        for (entry, bytes) in companion_names(&file_name, 2).zip(std::iter::once(&image.cells).chain(image.symbols.iter())) {
                            let src = target.join(&entry);
                            let dst = staged.join(&entry);
                            ensure_staged_slot_free(db.host.files(), &dst)?;
                            let (options, mode) = if old_owned.contains(&entry) {
                                (db.options_kept(&src)?, db.host.files().permissions(&src).ok().flatten())
                            } else { (None, None) };
                            db.stage_bytes(&dst, bytes, options, mode)?;
                        }
                        db.stage_bytes(&dst_path, &image.main, options, mode)?;
                    } else {
                        ensure_staged_slot_free(db.host.files(), &dst_path)?;
                        db.stage_object(&dst_path, &Value::column(column.clone()), options, mode)?;
                    }
                }

                // Preserve any unrelated files, symlinks, and subdirectories.
                copy_extra_entries(db.host.files(), &target, &staged, &skip)?;
                write_staged_manifest(
                    db.host.files(),
                    &staged,
                    updated.columns().iter().map(|(n, _)| n.as_str()),
                    manifest_mode,
                )?;
                db.host.files().sync_dir(&staged).map_err(|e| os_error(&staged, &e))
            })();
            if let Err(err) = stage_result {
                cleanup_owned_staging(db.host.files(), parent, table_name);
                return Err(err);
            }
            db.publish_staged_locked(parent, table_name)
        })
    }
}

fn companion_names(name: &OsStr, count: usize) -> impl Iterator<Item = OsString> {
    let mut next = name.to_owned();
    (0..count).map(move |_| { next.push("#"); next.clone() })
}

fn column_identities(fs: &mut dyn fs::FileSystem, dir: &Path, name: &OsStr, count: usize) -> Vec<Option<FileId>> {
    std::iter::once(name.to_owned()).chain(companion_names(name, count))
        .map(|entry| fs.identity(&dir.join(entry)).ok()).collect()
}

fn planned_table_owned_entries(table: &Table) -> Result<HashSet<OsString>, QError> {
    let mut owned = HashSet::with_capacity(table.columns().len() * 2 + 1);
    owned.insert(OsString::from(".d"));
    for (col_name, column) in table.columns() {
        let file_name = super::files::column_component(col_name)?;
        if !owned.insert(file_name.clone()) {
            return Err(QError::with_text(
                ErrorKind::Domain,
                format!("domain: duplicate physical column path: {}", Path::new(&file_name).display()),
            ));
        }
        if let Column::Mixed(items) = column && !items.is_empty() {
            for comp in companion_names(&file_name, 1 + usize::from(storage::uses_mapped_symbols(items))) {
                if !owned.insert(comp.clone()) {
                    return Err(QError::with_text(
                        ErrorKind::Domain,
                        format!("domain: column companion path collides with another column: {}", Path::new(&comp).display()),
                    ));
                }
            }
        }
    }
    Ok(owned)
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use crate::fs::{FileSystem, SimFs};

    #[test]
    fn released_table_lock_cannot_be_recreated_by_a_stale_opener_or_sweeper() {
        let path = Path::new("/.krustdb-table.t.lock");
        let mut files = SimFs::new();
        let writer = acquire_owned_table_lock(&mut files, path).unwrap();
        let mut reader = files.clone();
        assert_eq!(reader.entry_status(path).unwrap(), EntryStatus::File);
        assert!(fs::read_file(&mut reader, path).unwrap() == TABLE_LOCK_MAGIC);
        assert_eq!(lock_existing(&mut reader, path, false).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        fs::release_path_lock(&mut files, path, writer);
        for wait in [true, false] {
            assert_eq!(lock_existing(&mut reader, path, wait).unwrap_err().kind(), io::ErrorKind::NotFound);
            assert_eq!(reader.entry_status(path).unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        let next = acquire_owned_table_lock(&mut reader, path).unwrap();
        fs::release_path_lock(&mut reader, path, next);
        assert!(files.list(Path::new("/")).unwrap().is_empty());
    }
}

#[test]
fn flat_append_preserves_old_mappings_and_exact_native_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("old");
    let dst = temp.path().join("new");
    let mut files = fs::RealFs::new();
    let mut words = (0..100_000i64).collect::<Vec<_>>();
    let old = Column::Longs(words.clone().into());
    let bytes = storage::encode(&Value::column(old.clone())).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    let tail = Column::Longs(vec![i64::MIN, 42].into());
    stage_flat_append(&mut files, &path, &dst, &old, &tail, 8, Some(0o600)).unwrap();
    words.extend([i64::MIN, 42]);
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert_eq!(std::fs::read(dst).unwrap(), storage::encode(&Value::column(Column::Longs(words.into()))).unwrap());
}


#[test]
fn fallback_and_manifest_defer_only_the_private_directory_barrier() {
    use crate::fs::{FileSystem, Fault, SimFs};
    let mut files = SimFs::default();
    let dir = Path::new("/hidden");
    files.create_dir(dir);
    let src = Path::new("/original");
    let dst = dir.join("x");
    let old = Column::Longs(vec![7; 10_000].into());
    let mut expected = storage::encode(&Value::column(old.clone())).unwrap();
    fs::publish(&mut files, src, &expected).unwrap();
    let tail = Column::Longs(vec![100].into());
    files.fail_next(Fault::SyncDir);
    stage_flat_append(&mut files, src, &dst, &old, &tail, 8, Some(0o600)).unwrap();
    write_staged_manifest(&mut files, dir, ["x"].into_iter(), None).unwrap();
    expected.extend(100i64.to_le_bytes());
    assert_eq!(files.contents(&dst).unwrap(), expected);
    assert!(files.sync_dir(dir).is_err());
    files.fail_next(Fault::SyncFile);
    assert!(stage_flat_append(&mut files, src, &dir.join("y"), &old, &tail, 8, None).is_err());
    assert!(files.contents(&dir.join("y")).is_none());
}

#[test]
fn clean_hdb_reuses_names_only_within_each_phase() {
    let host = crate::TestHost::default();
    let dir = Path::new("/hdb");
    host.fs.create_dir(dir);
    let mut db = Database::with_host(Box::new(host.clone()));
    db.open_database(dir).unwrap();
    // Partition recovery, root recovery, legacy append probe, discovery.
    assert_eq!(host.fs.list_count(), 4);
    fs::publish(&mut host.fs.clone(), &dir.join("x"), &storage::encode(&Value::Long(42)).unwrap()).unwrap();
    db.open_database(dir).unwrap();
    assert_eq!(db.evaluate(&mut crate::Session::default(), "x").unwrap(), Value::Long(42));
}

#[cfg(unix)]
#[test]
fn unchanged_manifest_members_keep_modes_and_old_readers_independent() {
    use std::{fs as native, io::Read, os::unix::fs::{MetadataExt, PermissionsExt, symlink}};
    let temp = tempfile::tempdir().unwrap();
    let mut files = fs::RealFs::new();
    let src = temp.path().join("x");
    let old = vec![3; 65537];
    native::write(&src, &old).unwrap();
    for mode in [0o640, 0o440] {
        native::set_permissions(&src, native::Permissions::from_mode(mode)).unwrap();
        let mut reader = native::File::open(&src).unwrap();
        let dst = temp.path().join(format!("copy-{mode}"));
        copy_manifest_column(&mut files, &src, &dst).unwrap();
        let metadata = native::metadata(&dst).unwrap();
        assert_ne!(metadata.ino(), reader.metadata().unwrap().ino());
        assert_eq!(metadata.mode() & 0o7777, mode);
        assert_eq!(native::read(&dst).unwrap(), old);
        native::set_permissions(&dst, native::Permissions::from_mode(0o600)).unwrap();
        native::write(&dst, b"changed").unwrap();
        let mut retained = Vec::new();
        reader.read_to_end(&mut retained).unwrap();
        assert_eq!(retained, old);
    }
    let link = temp.path().join("link");
    let copied = temp.path().join("link2");
    symlink("x", &link).unwrap();
    copy_manifest_column(&mut files, &link, &copied).unwrap();
    assert_eq!(native::read_link(copied).unwrap(), Path::new("x"));
}

#[cfg(target_os = "macos")]
#[test]
fn unrelated_extended_attributes_stay_on_the_old_generation() {
    let root = tempfile::tempdir().unwrap();
    let src = root.path().join("x");
    let dst = root.path().join("copy");
    std::fs::write(&src, vec![7; 65536]).unwrap();
    let attr = "org.krustdb.test";
    let set = std::process::Command::new("/usr/bin/xattr").args(["-w", attr, "original"]).arg(&src).output().unwrap();
    assert!(set.status.success(), "{set:?}");
    let mut files = fs::RealFs::new();
    copy_manifest_column(&mut files, &src, &dst).unwrap();
    assert_eq!(std::fs::read(&src).unwrap(), std::fs::read(&dst).unwrap());
    let get = |path| std::process::Command::new("/usr/bin/xattr").args(["-p", attr]).arg(path).output().unwrap();
    assert_eq!(get(&src).stdout, b"original\n");
    assert!(!get(&dst).status.success());
}
