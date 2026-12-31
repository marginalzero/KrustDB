//! Atomic publication of standalone q files with # and ## companions.
//!
//! A checksummed undo record covers each member before any rename. Cooperating
//! readers retry a changed root and recover any unfinished transaction under
//! the directory writer lock. Independent q processes can open a published
//! family when writers are quiescent.
use super::{Bindings, NestedImage, invalid};
use crate::{
    Column, Value,
    encoded::{self, Key, Options},
    fs::{self, DirFd, EntryStatus, FileSystem, OpenMode},
};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

const LOCK: &str = ".krustdb-object.lock";
const INTENT: &str = ".krustdb-object.intent";
const MAGIC: &[u8] = b"krustdb-object-undo-v1\n";
const LOCK_MAGIC: &[u8] = b"krustdb-object-lock-v1\n";

pub(crate) fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn member(root: &Path, index: usize) -> PathBuf {
    let mut name = root.as_os_str().to_os_string();
    for _ in 0..index {
        name.push("#");
    }
    name.into()
}

#[cfg(unix)]
fn name_bytes(name: &OsStr) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    name.as_bytes().to_vec()
}
#[cfg(unix)]
fn native_name(bytes: &[u8]) -> io::Result<OsString> {
    use std::os::unix::ffi::OsStringExt;
    Ok(OsString::from_vec(bytes.to_vec()))
}
#[cfg(windows)]
fn name_bytes(name: &OsStr) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    name.encode_wide().flat_map(u16::to_le_bytes).collect()
}
#[cfg(windows)]
fn native_name(bytes: &[u8]) -> io::Result<OsString> {
    use std::os::windows::ffi::OsStringExt;
    let (words, tail) = bytes.as_chunks::<2>();
    if !tail.is_empty() {
        return Err(invalid("invalid Windows object filename"));
    }
    Ok(OsString::from_wide(
        &words
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect::<Vec<_>>(),
    ))
}

fn status(files: &mut dyn FileSystem, path: &Path) -> io::Result<Option<EntryStatus>> {
    match files.entry_status(path) {
        Ok(kind) => Ok(Some(kind)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn marked(files: &mut dyn FileSystem, path: &Path, marker: &[u8]) -> io::Result<bool> {
    if status(files, path)? != Some(EntryStatus::File) {
        return Ok(false);
    }
    let fd = match files.open(path, OpenMode::Read) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    let matches = (|| {
        let mut bytes = vec![0; marker.len()];
        let mut used = 0;
        while used < bytes.len() {
            let n = files.read_at(fd, used as u64, &mut bytes[used..])?;
            if n == 0 {
                return Ok(false);
            }
            used += n;
        }
        Ok(bytes == marker)
    })();
    let closed = files.close(fd);
    matches.and_then(|found| closed.map(|()| found))
}

fn locked<T>(
    files: &mut dyn FileSystem,
    dir: &Path,
    operation: impl FnOnce(&mut dyn FileSystem, Option<DirFd>) -> io::Result<T>,
) -> io::Result<T> {
    let path = dir.join(LOCK);
    let fd = loop {
        match status(files, &path)? {
            None => match fs::create_marked_lock(files, &path, LOCK_MAGIC) {
                Ok(fd) => break fd,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            },
            Some(EntryStatus::File) => {
                let fd = match files.open(&path, OpenMode::Read) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    other => other?,
                };
                let verify = (|| {
                    files.lock(fd)?;
                    match files.fd_identity(fd) {
                        Err(e) if e.kind() == io::ErrorKind::Unsupported => (),
                        Err(e) => return Err(e),
                        Ok(held) => match files.identity(&path) {
                            Ok(current) if held == current => (),
                            Ok(_) => return Ok(false),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
                            Err(e) => return Err(e),
                        },
                    }
                    let mut buf = [0; LOCK_MAGIC.len() + 1];
                    let mut used = 0;
                    while used < buf.len() {
                        let n = files.read_at(fd, used as u64, &mut buf[used..])?;
                        if n == 0 {
                            break;
                        }
                        used += n;
                    }
                    if &buf[..used] != LOCK_MAGIC {
                        return Err(invalid("unrelated object lock file"));
                    }
                    Ok(true)
                })();
                if matches!(verify, Ok(true)) {
                    break fd;
                }
                files.close(fd)?;
                verify?;
            }
            Some(_) => return Err(invalid("unrelated object lock entry")),
        }
    };
    let pin = match files.open_dir(dir) {
        Ok(pin) => Some(pin),
        Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
        Err(e) => {
            files.close(fd)?;
            return Err(e);
        }
    };
    if let Some(pin) = pin {
        let same =
            (|| Ok::<_, io::Error>(files.identity_in_dir(pin, LOCK)? == files.fd_identity(fd)?))();
        if !matches!(same, Ok(true)) {
            let _ = files.close_dir(pin);
            let _ = files.close(fd);
            return Err(same
                .err()
                .unwrap_or_else(|| invalid("object directory changed during lock acquisition")));
        }
    }
    let result = operation(files, pin);
    if let Some(pin) = pin {
        if let (Ok(held), Ok(named)) = (files.fd_identity(fd), files.identity_in_dir(pin, LOCK))
            && held == named
        {
            let _ = files.remove_in_dir(pin, LOCK);
        }
        let _ = files.close_dir(pin);
        let _ = files.close(fd);
    } else {
        fs::release_path_lock(files, &path, fd);
    }
    result
}

fn present(files: &mut dyn FileSystem, path: &Path) -> io::Result<bool> {
    match status(files, path)? {
        None => Ok(false),
        Some(EntryStatus::File) => Ok(true),
        Some(_) => Err(invalid("object family member is not a regular file")),
    }
}

fn fingerprint(bytes: Option<&[u8]>) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update([u8::from(bytes.is_some())]);
    if let Some(data) = bytes {
        hash.update(data);
    }
    hash.finalize().into()
}

struct Entry<'a> {
    old: Option<&'a [u8]>,
    mode: Option<u32>,
    new_digest: [u8; 32],
}

#[cfg(test)]
fn journal(name: &OsStr, entries: &[Entry<'_>]) -> io::Result<Vec<u8>> {
    let name = name_bytes(name);
    let mut bytes = MAGIC.to_vec();
    bytes.extend(
        u32::try_from(name.len())
            .map_err(io::Error::other)?
            .to_le_bytes(),
    );
    bytes.extend(name);
    bytes.push(entries.len() as u8);
    for entry in entries {
        bytes.extend(entry.mode.unwrap_or(u32::MAX).to_le_bytes());
        bytes.extend(entry.new_digest);
        bytes.extend(entry.old.map_or(u64::MAX, |v| v.len() as u64).to_le_bytes());
        if let Some(data) = entry.old {
            bytes.extend(data);
        }
    }
    let seal = Sha256::digest(&bytes);
    bytes.extend(seal);
    Ok(bytes)
}

/// Preserve the v1 envelope byte for byte while copying one pinned member
/// at a time into the unpublished intent. No root or companion is changed
/// until the sealed intent and its directory have both been synced.
fn stream_intent(
    files: &mut dyn FileSystem,
    pin: Option<DirFd>,
    root: &Path,
    old: &[bool],
    modes: &[Option<u32>],
    next: &[Vec<u8>],
) -> io::Result<()> {
    let dir = parent(root);
    let name = name_bytes(
        root.file_name()
            .ok_or_else(|| invalid("missing object filename"))?,
    );
    let write = |files: &mut dyn FileSystem, out: fs::Fd| {
        let mut hash = Sha256::new();
        let mut emit = |files: &mut dyn FileSystem, bytes: &[u8]| {
            hash.update(bytes);
            fs::write_all(files, out, bytes)
        };
        let mut buf = MAGIC.to_vec();
        buf.extend(
            u32::try_from(name.len())
                .map_err(io::Error::other)?
                .to_le_bytes(),
        );
        buf.extend(name);
        buf.push(old.len() as u8);
        emit(files, &buf)?;
        for (i, &exists) in old.iter().enumerate() {
            buf.clear();
            buf.extend(modes[i].unwrap_or(u32::MAX).to_le_bytes());
            buf.extend(fingerprint(next.get(i).map(Vec::as_slice)));
            if !exists {
                buf.extend(u64::MAX.to_le_bytes());
                emit(files, &buf)?;
                continue;
            }
            let part = member(root, i);
            let fd = match pin {
                Some(dir) => {
                    files.open_in_dir_os(dir, part.file_name().unwrap(), OpenMode::Read)?
                }
                None => files.open(&part, OpenMode::Read)?,
            };
            let copied = (|| {
                let len = fs::descriptor_len(files, fd)?;
                buf.extend(len.to_le_bytes());
                emit(files, &buf)?;
                buf.resize((64 * 1024).min(len) as usize, 0);
                let mut at = 0;
                while at < len {
                    let want = (len - at).min(buf.len() as u64) as usize;
                    let n = files.read_at(fd, at, &mut buf[..want])?;
                    if n == 0 {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                    emit(files, &buf[..n])?;
                    at += n as u64;
                }
                Ok(())
            })();
            copied.and(files.close(fd))?;
        }
        check_parent(files, dir, pin)?;
        fs::write_all(files, out, &hash.finalize())
    };
    if let Some(dir) = pin {
        fs::publish_in_dir_using(files, dir, OsStr::new(INTENT), |files, out| {
            files.set_fd_permissions(out, 0o600)?;
            write(files, out)
        })
    } else {
        fs::publish_using(files, &dir.join(INTENT), Some(0o600), write)
    }
}

fn take<'a>(input: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    input
        .split_off(..n)
        .ok_or_else(|| invalid("incomplete object intent"))
}

fn parse(mut input: &[u8]) -> io::Result<(OsString, Vec<Entry<'_>>)> {
    let at = input
        .len()
        .checked_sub(32)
        .ok_or_else(|| invalid("incomplete object intent"))?;
    let (body, seal) = input.split_at(at);
    if Sha256::digest(body).as_slice() != seal {
        return Err(invalid("object intent checksum mismatch"));
    }
    input = body
        .strip_prefix(MAGIC)
        .ok_or_else(|| invalid("unrelated object intent file"))?;
    let size = u32::from_le_bytes(take(&mut input, 4)?.try_into().unwrap()) as usize;
    let name = native_name(take(&mut input, size)?)?;
    if Path::new(&name).file_name() != Some(&name) || reserved(&name) {
        return Err(invalid("invalid object intent filename"));
    }
    let count = take(&mut input, 1)?[0];
    if !(1..=3).contains(&count) {
        return Err(invalid("invalid object member count"));
    }
    let mut entries = Vec::new();
    for _ in 0..count {
        let mode = u32::from_le_bytes(take(&mut input, 4)?.try_into().unwrap());
        let new_digest = take(&mut input, 32)?.try_into().unwrap();
        let size = u64::from_le_bytes(take(&mut input, 8)?.try_into().unwrap());
        let old = if size == u64::MAX {
            None
        } else {
            Some(take(
                &mut input,
                usize::try_from(size).map_err(io::Error::other)?,
            )?)
        };
        entries.push(Entry {
            old,
            mode: (mode != u32::MAX).then_some(mode),
            new_digest,
        });
    }
    if !input.is_empty() {
        return Err(invalid("trailing object intent data"));
    }
    Ok((name, entries))
}

fn check_parent(files: &mut dyn FileSystem, dir: &Path, pin: Option<DirFd>) -> io::Result<()> {
    if let Some(pin) = pin
        && files.dir_identity(pin)? != files.identity(dir)?
    {
        return Err(invalid("object directory changed during publication"));
    }
    Ok(())
}

fn replace(
    files: &mut dyn FileSystem,
    pin: Option<DirFd>,
    path: &Path,
    data: Option<&[u8]>,
    mode: Option<u32>,
) -> io::Result<()> {
    if let Some(dir) = pin {
        let name = path
            .file_name()
            .ok_or_else(|| invalid("invalid object member"))?;
        if let Some(bytes) = data {
            return fs::publish_in_dir_using(files, dir, name, |files, fd| {
                if let Some(mode) = mode {
                    files.set_fd_permissions(fd, mode)?;
                }
                fs::write_all(files, fd, bytes)
            });
        }
        return match files.remove_in_dir_os(dir, name) {
            Ok(()) => files.sync_open_dir(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        };
    }
    match data {
        Some(bytes) => fs::publish_with_mode(files, path, bytes, mode),
        None => match files.remove(path) {
            Ok(()) => files.sync_dir(parent(path)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        },
    }
}

fn recover_locked(files: &mut dyn FileSystem, dir: &Path, pin: Option<DirFd>) -> io::Result<()> {
    let intent = dir.join(INTENT);
    if !marked(files, &intent, MAGIC)? {
        return Ok(());
    }
    /*
     * On mapping backends the sealed old ranges are borrowed through
     * rollback. Other backends retain their ordinary owned-region fallback.
     */
    let bytes = files.map(&intent)?;
    let (name, entries) = parse(bytes.bytes())?;
    let root = dir.join(name);
    let mut states = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let part = member(&root, i);
        let image = present(files, &part)?
            .then(|| files.map(&part))
            .transpose()?;
        let current = image.as_ref().map(|r| r.bytes());
        let new = fingerprint(current) == entry.new_digest;
        let old = current == entry.old;
        if !old && !new {
            return Err(invalid("object family changed outside the transaction"));
        }
        states.push((old, new));
    }
    check_parent(files, dir, pin)?;
    if !states.iter().all(|(_, new)| *new) {
        // Restore companions before making the old root visible again.
        for i in (0..entries.len()).rev() {
            if !states[i].0 {
                replace(
                    files,
                    pin,
                    &member(&root, i),
                    entries[i].old,
                    entries[i].mode,
                )?;
            }
        }
    }
    replace(files, pin, &intent, None, None)
}

pub(crate) fn recover(files: &mut dyn FileSystem, dir: &Path) -> io::Result<()> {
    if marked(files, &dir.join(INTENT), MAGIC)? || marked(files, &dir.join(LOCK), LOCK_MAGIC)? {
        locked(files, dir, |files, pin| recover_locked(files, dir, pin))?;
    }
    Ok(())
}

pub(crate) fn read<T>(
    files: &mut dyn FileSystem,
    path: &Path,
    mut load: impl FnMut(&mut dyn FileSystem) -> io::Result<T>,
) -> io::Result<T> {
    let dir = parent(path);
    recover(files, dir)?;
    let fd = files.open(path, OpenMode::Read)?;
    let identity = files.fd_identity(fd);
    if matches!(identity, Err(ref e) if e.kind() == io::ErrorKind::Unsupported) {
        files.close(fd)?;
        /*
         * Single-file reads already retain a coherent region. Without inode
         * identities use a locked snapshot for a family with companions.
         */
        if status(files, &member(path, 1))?.is_none() {
            return load(files);
        }
        return locked(files, dir, |files, pin| {
            recover_locked(files, dir, pin)?;
            load(files)
        });
    }
    let identity = match identity {
        Ok(identity) => identity,
        Err(e) => {
            files.close(fd)?;
            return Err(e);
        }
    };
    let result = load(files);
    let current = files.identity(path);
    files.close(fd)?;
    /*
     * Keep the first inode alive until after the second identity lookup:
     * even a burst of swaps cannot reuse that inode number during the read.
     */
    if current.is_ok_and(|id| id == identity) && !marked(files, &dir.join(INTENT), MAGIC)? {
        return result;
    }
    locked(files, dir, |files, pin| {
        recover_locked(files, dir, pin)?;
        load(files)
    })
}

/// A valid q root establishes ownership of its companion. A symbol dictionary
/// belongs to the graph only if resolving one of its cells actually used it.
fn companions(
    files: &mut dyn FileSystem,
    path: &Path,
    key: Option<&Key>,
    globals: Option<&Bindings>,
) -> io::Result<usize> {
    if status(files, path)? != Some(EntryStatus::File) {
        return Ok(0);
    }
    let (header, _) = encoded::read(files, path, key, 0, Some(16))?;
    if header.starts_with(&[0xfd, 0x20]) {
        let (tag, _) = encoded::read(files, path, key, 4082, Some(1))?;
        if tag == [77] {
            let mut used = false;
            super::load_with_catalog(files, path, key, None, globals, &mut used)?;
            return Ok(1 + usize::from(used));
        }
    }
    Ok(usize::from(
        matches!(header.as_slice(), [0xfe, 0x20, tag @ 78..=96, ..] if *tag != 88),
    ))
}

fn reserved(name: &OsStr) -> bool {
    name.to_str()
        .is_some_and(|s| s.eq_ignore_ascii_case(LOCK) || s.eq_ignore_ascii_case(INTENT))
}

fn declared_splayed_column(
    files: &mut dyn FileSystem,
    root: &Path,
    key: Option<&Key>,
) -> io::Result<bool> {
    let path = parent(root).join(".d");
    if status(files, &path)? != Some(EntryStatus::File) {
        return Ok(false);
    }
    let stored = super::decode_region(encoded::map(files, &path, key)?)?;
    let super::Stored::Value(Value::Vector(Column::Symbols(names))) = stored else {
        return Ok(false);
    };
    Ok(names.iter().any(|name| {
        crate::eval::column_component(&name.name_key())
            .ok()
            .as_deref()
            == root.file_name()
    }))
}

fn check_owner(
    files: &mut dyn FileSystem,
    path: &Path,
    key: Option<&Key>,
    globals: Option<&Bindings>,
) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| invalid("missing object filename"))?;
    if reserved(name) {
        return Err(invalid("reserved object transaction name"));
    }
    let bytes = name_bytes(name);
    let hash = name_bytes(OsStr::new("#"));
    let mut stem = bytes.as_slice();
    for depth in 1..=2 {
        let Some(prefix) = stem.strip_suffix(hash.as_slice()) else {
            break;
        };
        if prefix.is_empty() {
            break;
        }
        let root = path.with_file_name(native_name(prefix)?);
        /*
         * Direct physical writes inside a splayed schema keep their existing
         * behavior. The enclosing qSQL update checks the column generation.
         */
        if companions(files, &root, key, globals)? >= depth
            && !declared_splayed_column(files, &root, key)?
        {
            return Err(invalid("path belongs to an existing mapped object"));
        }
        stem = prefix;
    }
    Ok(())
}

pub(crate) fn write(
    files: &mut dyn FileSystem,
    path: &Path,
    value: &Value,
    options: Option<&Options>,
    key: Option<&Key>,
    mode: Option<u32>,
    globals: Option<&Bindings>,
) -> io::Result<()> {
    let image = match value {
        Value::List(items) | Value::Vector(Column::Mixed(items)) if !items.is_empty() => {
            super::nested_image(items, items.attr())
        }
        _ => None,
    };
    let encode = |bytes: Vec<u8>| match options {
        Some(opts) => encoded::encode(&bytes, opts, key),
        None => Ok(bytes),
    };
    let next = match image {
        Some(NestedImage {
            main,
            cells,
            symbols,
        }) => {
            let mut parts = vec![encode(main)?, encode(cells)?];
            if let Some(names) = symbols {
                parts.push(encode(names)?);
            }
            parts
        }
        None => vec![encode(super::encode(value)?)?],
    };
    publish(files, path, &next, key, mode, globals)
}

pub(crate) fn remove(
    files: &mut dyn FileSystem,
    path: &Path,
    key: Option<&Key>,
    globals: Option<&Bindings>,
) -> io::Result<()> {
    publish(files, path, &[], key, None, globals)
}

fn publish(
    files: &mut dyn FileSystem,
    path: &Path,
    next: &[Vec<u8>],
    key: Option<&Key>,
    mode: Option<u32>,
    globals: Option<&Bindings>,
) -> io::Result<()> {
    let dir = parent(path);
    path
        .file_name()
        .ok_or_else(|| invalid("missing object filename"))?;
    locked(files, dir, |files, pin| {
        recover_locked(files, dir, pin)?;
        check_owner(files, path, key, globals)?;
        let old_count = if status(files, &member(path, 1))?.is_some() || next.len() > 1 {
            companions(files, path, key, globals)? + 1
        } else {
            1
        };
        if old_count == 1 && next.len() <= 1 {
            check_parent(files, dir, pin)?;
            if next.is_empty() && status(files, path)?.is_none() {
                return Err(io::ErrorKind::NotFound.into());
            }
            return replace(files, pin, path, next.first().map(Vec::as_slice), mode);
        }
        let count = old_count.max(next.len());
        let mut old = Vec::with_capacity(count);
        let mut modes = Vec::with_capacity(count);
        for i in 0..count {
            let part = member(path, i);
            let exists = present(files, &part)?;
            if i >= old_count && exists {
                return Err(invalid("object companion already exists"));
            }
            modes.push(if exists {
                files.permissions(&part)?
            } else {
                None
            });
            old.push(exists);
        }
        let intent = dir.join(INTENT);
        if status(files, &intent)?.is_some() {
            return Err(invalid("unrelated object intent file"));
        }
        check_parent(files, dir, pin)?;
        stream_intent(files, pin, path, &old, &modes, next)?;
        for i in (0..count).rev() {
            let permission = if i == 0 {
                mode.or(modes[0])
            } else {
                modes[i].or(mode)
            };
            if let Err(error) = replace(
                files,
                pin,
                &member(path, i),
                next.get(i).map(Vec::as_slice),
                permission,
            ) {
                recover_locked(files, dir, pin)?;
                return Err(error);
            }
        }
        replace(files, pin, &intent, None, None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Sym,
        fs::{Fault, SimFs},
        storage::{load_value, load_value_in, save_value, save_value_in},
    };

    fn sample(n: i64) -> Value {
        Value::List(
            vec![
                Value::Long(n),
                Value::Symbol(Sym::new(&format!("row{n}"))),
                Value::Vector(Column::Longs(vec![n; 10].into())),
            ]
            .into(),
        )
    }

    #[test]
    fn concurrent_readers_observe_complete_q_files_and_retained_values() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("v");
        save_value(&file, &sample(0)).unwrap();
        let retained = load_value(&file).unwrap();
        std::thread::scope(|scope| {
            for id in 0..2 {
                let file = &file;
                scope.spawn(move || {
                    for i in 1..16 {
                        save_value(file, &sample(id * 16 + i)).unwrap();
                    }
                });
            }
            for _ in 0..2 {
                let file = &file;
                scope.spawn(move || {
                    for _ in 0..60 {
                        let value = load_value(file).unwrap();
                        let Value::List(items) = &value else {
                            panic!("expected list")
                        };
                        let Value::Long(id) = items[0] else {
                            panic!("expected row ID")
                        };
                        assert!(value.identical(&sample(id)));
                    }
                });
            }
        });
        assert!(retained.identical(&sample(0)));
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
    }

    #[test]
    fn closed_family_preserves_unrelated_siblings_and_refuses_companion_overwrite() {
        let mut disk = SimFs::default();
        let path = Path::new("/data");
        let side = member(path, 1);
        let names = member(path, 2);
        fs::publish(&mut disk, &side, b"external").unwrap();
        assert!(save_value_in(&mut disk, path, &sample(1)).is_err());
        assert_eq!(disk.contents(&side).unwrap(), b"external");
        assert!(disk.contents(path).is_none());
        disk.remove(&side).unwrap();
        save_value_in(&mut disk, path, &sample(1)).unwrap();
        assert!(save_value_in(&mut disk, &names, &Value::Long(9)).is_err());
        assert!(remove(&mut disk, &side, None, None).is_err());
        assert!(
            load_value_in(&mut disk, path)
                .unwrap()
                .identical(&sample(1))
        );
        save_value_in(&mut disk, path, &Value::Long(2)).unwrap();
        assert!(disk.contents(&side).is_none() && disk.contents(&names).is_none());
        fs::publish(&mut disk, &names, b"unrelated dictionary").unwrap();
        let pair = Value::List(vec![Value::Long(2), Value::Float(0.5)].into());
        save_value_in(&mut disk, path, &pair).unwrap();
        remove(&mut disk, path, None, None).unwrap();
        assert_eq!(disk.contents(&names).unwrap(), b"unrelated dictionary");
        assert!(disk.contents(path).is_none() && disk.contents(&side).is_none());
    }

    #[test]
    fn interrupted_companion_publication_recovers_after_crash() {
        for skip in 0..8 {
            for fault in [Fault::Rename, Fault::SyncDir, Fault::NoSpace { accept: 3 }] {
                let mut disk = SimFs::default();
                let path = Path::new("/events");
                let old = sample(10);
                let new = sample(20);
                save_value_in(&mut disk, path, &old).unwrap();
                disk.fail_nth(fault, skip);
                let result = save_value_in(&mut disk, path, &new);
                disk.crash();
                let value = load_value_in(&mut disk, path).unwrap();
                assert!(
                    value.identical(&new) || (result.is_err() && value.identical(&old)),
                    "{skip}: {result:?}"
                );
            }
        }
    }

    #[test]
    fn streamed_intent_matches_v1_with_large_missing_and_empty_members() {
        let mut disk = SimFs::default();
        let path = Path::new("/x");
        let old = vec![3; 200_001];
        fs::publish(&mut disk, path, &old).unwrap();
        fs::publish(&mut disk, &member(path, 1), &[]).unwrap();
        let next = [vec![4], vec![], vec![7]];
        let modes = [Some(0o644), Some(0o600), None];
        let entries = [Some(old.as_slice()), Some(&[][..]), None]
            .into_iter()
            .enumerate()
            .map(|(i, old)| Entry {
                old,
                mode: modes[i],
                new_digest: fingerprint(Some(&next[i])),
            })
            .collect::<Vec<_>>();
        stream_intent(&mut disk, None, path, &[true, true, false], &modes, &next).unwrap();
        assert_eq!(
            disk.contents(&parent(path).join(INTENT)).unwrap(),
            journal(OsStr::new("x"), &entries).unwrap()
        );
    }

    #[test]
    fn crash_mid_family_recovers_and_foreign_edits_are_never_undone() {
        let path = Path::new("/x");
        let dir = Path::new("/");
        let mut disk = SimFs::default();
        let old = sample(10);
        let new = sample(20);
        save_value_in(&mut disk, path, &old).unwrap();
        let Value::List(items) = &new else {
            unreachable!()
        };
        let image = super::super::nested_image(items, items.attr()).unwrap();
        let next = [image.main, image.cells, image.symbols.unwrap()];
        let originals: Vec<_> = (0..3)
            .map(|i| disk.contents(&member(path, i)).unwrap())
            .collect();
        let entries: Vec<_> = (0..3)
            .map(|i| Entry {
                old: Some(&originals[i]),
                mode: None,
                new_digest: fingerprint(Some(&next[i])),
            })
            .collect();
        let intent = dir.join(INTENT);
        fs::publish(
            &mut disk,
            &intent,
            &journal(OsStr::new("x"), &entries).unwrap(),
        )
        .unwrap();
        fs::publish(&mut disk, &member(path, 2), &next[2]).unwrap();
        disk.crash();
        assert!(load_value_in(&mut disk, path).unwrap().identical(&old));
        assert!(disk.contents(&intent).is_none());
        fs::publish(
            &mut disk,
            &intent,
            &journal(OsStr::new("x"), &entries).unwrap(),
        )
        .unwrap();
        fs::publish(&mut disk, &member(path, 2), b"unrelated edit").unwrap();
        disk.crash();
        assert!(load_value_in(&mut disk, path).is_err());
        assert_eq!(disk.contents(&member(path, 2)).unwrap(), b"unrelated edit");
        assert_eq!(disk.contents(path).unwrap(), originals[0]);
        assert!(disk.contents(&intent).is_some());
    }

    #[test]
    fn unrelated_metadata_names_are_preserved() {
        let mut disk = SimFs::default();
        let path = Path::new("/v");
        save_value_in(&mut disk, path, &Value::Long(7)).unwrap();
        let intent = Path::new("/").join(INTENT);
        fs::publish(&mut disk, &intent, b"external data").unwrap();
        assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(7));
        assert!(save_value_in(&mut disk, path, &sample(0)).is_err());
        assert_eq!(disk.contents(&intent).unwrap(), b"external data");
        assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(7));
    }

    #[cfg(unix)]
    #[test]
    fn pinned_replacement_and_cleanup_leave_rebound_paths_alone() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("live");
        let previous = temp.path().join("previous");
        std::fs::create_dir(&dir).unwrap();
        let mut files = crate::fs::RealFs::new();
        locked(&mut files, &dir, |files, pin| {
            assert!(pin.is_some());
            std::fs::rename(&dir, &previous)?;
            std::fs::create_dir(&dir)?;
            std::fs::write(dir.join(LOCK), b"new directory")?;
            std::fs::write(dir.join("data"), b"foreign")?;
            assert!(check_parent(files, &dir, pin).is_err());
            replace(files, pin, &dir.join("data"), Some(b"anchored"), None)?;
            // A caller can also rebind just the lock entry in the pinned directory.
            std::fs::rename(previous.join(LOCK), previous.join("moved-lock"))?;
            std::fs::write(previous.join(LOCK), b"new entry")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(previous.join("data")).unwrap(), b"anchored");
        assert_eq!(std::fs::read(dir.join("data")).unwrap(), b"foreign");
        assert_eq!(std::fs::read(dir.join(LOCK)).unwrap(), b"new directory");
        assert_eq!(std::fs::read(previous.join(LOCK)).unwrap(), b"new entry");
    }

    #[cfg(unix)]
    #[test]
    fn native_filenames_survive_restart_and_encrypted_companion_reads() {
        use crate::fs::RealFs;
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(OsStr::from_bytes(b"events-\xff"));
        let key = Key::from_bytes([31; 32]);
        let options = Options::from_q(17, 18, 6).unwrap().unwrap();
        let result = write(
            &mut RealFs::new(),
            &path,
            &sample(5),
            Some(&options),
            Some(&key),
            None,
            None,
        );
        let path = match result {
            Ok(()) => path,
            Err(e) if e.raw_os_error() == Some(libc::EILSEQ) => {
                assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
                let path = temp.path().join("événements");
                write(
                    &mut RealFs::new(),
                    &path,
                    &sample(5),
                    Some(&options),
                    Some(&key),
                    None,
                    None,
                )
                .unwrap();
                path
            }
            Err(e) => panic!("encrypted family write failed: {e}"),
        };
        assert!(load_value(&path).is_err());
        assert!(
            crate::storage::load_value_keyed(&mut RealFs::new(), &path, Some(&key))
                .unwrap()
                .identical(&sample(5))
        );
    }
}
