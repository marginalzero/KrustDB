//! File verbs: object files (`set`, `get`, `save`, `load`), raw and line
//! reads (`read1`, `read0`), writes (`0:`, `1:`), file handles, paths
//! (`hsym`, `hcount`, `hdel`, `key`), the shell and the working directory.
//! Every path goes through the host's filesystem, so registered virtual
//! filesystems serve the same verbs as local files.
use super::{Database, Session, domain, type_error};
use crate::{
    Column, Value,
    codec,
    error::{ErrorKind, QError},
    fs::{self, FileKind, FileSystem, OpenMode},
    items::Attr,
    ops, storage,
    sym::Sym,
};
use crate::encoded::{self, Options};
use std::{ffi::OsStr, io, path::{Path, PathBuf}};

pub(super) struct FileHandle {
    pub fd: fs::Fd,
    stream_offset: Option<u64>,
}

enum ReadTarget {
    Object,
    Directory,
    Splayed(PathBuf),
}

/*
 * A closed file and a closed IPC socket report different errors. Retain
 * exactly the file IDs. One complete page needs no per-ID storage.
 */
#[derive(Default)]
pub(super) struct ClosedFiles(std::collections::HashMap<i32, Page>);

enum Page {
    Sparse(Vec<u16>),
    Dense(Box<[u64; 64]>, usize),
    Full,
}

impl ClosedFiles {
    fn insert(&mut self, id: i32) {
        let page = self.0.entry(id >> 12).or_insert_with(|| Page::Sparse(Vec::new()));
        let index = (id & 4095) as usize;
        if let Page::Sparse(ids) = page {
            let Err(at) = ids.binary_search(&(index as u16)) else { return };
            if ids.len() < 256 {
                ids.insert(at, index as u16);
                return;
            }
            let mut bits = Box::new([0u64; 64]);
            for &i in ids.iter() {
                bits[i as usize / 64] |= 1 << (i % 64);
            }
            *page = Page::Dense(bits, 256);
        }
        if let Page::Dense(bits, count) = page {
            let bit = 1 << (index % 64);
            if bits[index / 64] & bit == 0 {
                bits[index / 64] |= bit;
                *count += 1;
                if *count == 4096 { *page = Page::Full; }
            }
        }
    }

    fn contains(&self, id: i32) -> bool {
        let index = (id & 4095) as usize;
        match self.0.get(&(id >> 12)) {
            None => false,
            Some(Page::Sparse(ids)) => ids.binary_search(&(index as u16)).is_ok(),
            Some(Page::Dense(bits, _)) => bits[index / 64] & (1 << (index % 64)) != 0,
            Some(Page::Full) => true,
        }
    }
}

#[test]
fn closed_file_pages_keep_holes_and_collapse_complete_pages() {
    let mut ids = ClosedFiles::default();
    for id in (4..8192).rev().filter(|n| n % 17 != 0) { ids.insert(id); }
    for id in 0..9000 {
        assert_eq!(ids.contains(id), (4..8192).contains(&id) && id % 17 != 0);
    }
    for id in 4096..8192 { ids.insert(id); }
    ids.insert(i32::MAX);
    assert!(matches!(ids.0[&1], Page::Full));
    assert!(ids.contains(i32::MAX) && !ids.contains(i32::MAX - 1));
}

/// How `set` encodes the files it writes.
pub(crate) enum Encoding {
    /// As `.z.zd` says, plain when it is not assigned.
    Default,
    /// The same for every file; `None` is plain.
    All(Option<Options>),
    /// Per column of a splayed table, `default` for columns not named.
    Columns { named: std::collections::HashMap<String, Option<Options>>, default: Option<Options> },
}

/// `-35!`, `.Q.gz`: `(level;data)` gzips, `data` alone gunzips. Text stays
/// text and bytes stay bytes.
fn gzip_verb(x: &Value) -> Result<Value, QError> {
    let bytes = |v: &Value| match v {
        Value::Vector(Column::Chars(c)) => Ok((c.to_vec(), true)),
        Value::Vector(Column::Bytes(b)) => Ok((b.to_vec(), false)),
        Value::Char(c) => Ok((vec![*c], true)),
        _ => Err(type_error()),
    };
    let ((out, text), level) = match x {
        Value::List(items) if items.len() == 2 => {
            let level = ops::as_long(&items[0]).and_then(|l| u32::try_from(l).ok()).filter(|l| *l <= 9).ok_or_else(domain)?;
            (bytes(&items[1])?, Some(level))
        }
        x => (bytes(x)?, None),
    };
    let result = match level {
        Some(level) => encoded::gzip(&out, level).map_err(|e| QError::os(&e))?,
        None if out.is_empty() => return Err(QError::new(ErrorKind::Length)),
        None => encoded::gunzip(&out).map_err(|_| domain())?,
    };
    Ok(Value::Vector(if text { Column::Chars(result.into()) } else { Column::Bytes(result.into()) }))
}

/// q's compression parameters, `(logical block size; algorithm; level)`,
/// as ints, longs or a general list of them.
pub(crate) fn parse_options(value: &Value, path: &str) -> Result<Option<Options>, QError> {
    let numbers: Vec<i64> = match value {
        Value::Vector(column) => (0..column.len()).map(|i| ops::as_long(&column.item(i))).collect::<Option<_>>().ok_or_else(type_error)?,
        Value::List(items) => items.iter().map(ops::as_long).collect::<Option<_>>().ok_or_else(type_error)?,
        _ => return Err(type_error()),
    };
    let [size, algorithm, level] = numbers[..] else { return Err(QError::new(ErrorKind::Length)) };
    // q names the file it was about to write, which ends in `$`.
    Options::from_q(size, algorithm, level).map_err(|text| QError::with_text(ErrorKind::Other, format!("{text} for {path}$")))
}

/// The target of `set` with encoding options: the file symbol and how to
/// encode it.
pub(crate) fn encoding_target(items: &[Value]) -> Result<(Sym, Encoding), QError> {
    let Some(Value::Symbol(target)) = items.first() else { return Err(type_error()) };
    if !target.starts_with_byte(b':') {
        return Err(type_error());
    }
    let path = file_path(&Value::Symbol(*target))?;
    let shown = trim_trailing_slashes(&path).to_string_lossy().into_owned();
    let encoding = match &items[1..] {
        [Value::Dict(dict)] => {
            let Value::Vector(Column::Symbols(names)) = dict.keys() else { return Err(type_error()) };
            let mut named = std::collections::HashMap::new();
            let mut default = None;
            for (i, name) in names.iter().enumerate() {
                let options = parse_options(&dict.values().item(i).ok_or_else(type_error)?, &format!("{shown}/{name}"))?;
                if name.is_null() { default = options; } else { named.insert(name.name_key().into_owned(), options); }
            }
            Encoding::Columns { named, default }
        }
        rest => Encoding::All(parse_options(&Value::List(rest.to_vec().into()), &shown)?),
    };
    Ok((*target, encoding))
}

/// q's error for a failed file operation: the path, then the C library's
/// message.
pub(crate) fn os_error(path: &str, error: &io::Error) -> QError {
    if let Some(defect) = crate::encoded::defect_of(error) {
        return QError::with_text(ErrorKind::Os, format!("{path}: {defect}"));
    }
    match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::Unsupported => QError::os(error),
        _ => QError::with_text(ErrorKind::Os, format!("{path}. OS reports: {}", fs::os_message(error))),
    }
}

pub(crate) fn os_error_path(path: &Path, error: &io::Error) -> QError {
    os_error(&path.to_string_lossy(), error)
}

/// Convert raw symbol path bytes into a native `PathBuf`, keeping exact Unix
/// pathname bytes and rejecting empty paths, embedded NUL bytes, or non-UTF-8
/// paths on platforms whose path API requires UTF-8.
pub(crate) fn path_from_bytes(bytes: &[u8]) -> Result<PathBuf, QError> {
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(domain());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).map(PathBuf::from).map_err(|_| domain())
    }
}

/// Convert a table column name (`Sym::name_key` encoding) into a single
/// path component using its raw symbol bytes.
pub(crate) fn column_component(name: &str) -> Result<std::ffi::OsString, QError> {
    let bytes = Sym::from_name_key(name).as_bytes();
    if bytes.is_empty() || matches!(bytes, b"." | b".." | b".d") || bytes.contains(&0) || bytes.contains(&b'/') {
        return Err(domain());
    }
    Ok(path_from_bytes(bytes)?.into_os_string())
}

pub(crate) fn path_ends_with_slash(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().ends_with(b"/")
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().ends_with('/')
    }
}

pub(crate) fn trim_trailing_slashes(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        let trimmed = bytes.strip_suffix(b"/").map(|_| {
            let end = bytes.iter().rposition(|&b| b != b'/').map_or(0, |i| i + 1);
            if end == 0 && !bytes.is_empty() { b"/".as_slice() } else { &bytes[..end] }
        }).unwrap_or(bytes);
        PathBuf::from(OsStr::from_bytes(trimmed))
    }
    #[cfg(not(unix))]
    {
        let text = path.to_string_lossy();
        let trimmed = text.trim_end_matches('/');
        if trimmed.is_empty() && !text.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(trimmed)
        }
    }
}

/// Build a file symbol (`:path` or `:path/`) preserving exact raw bytes on Unix.
pub(crate) fn file_symbol(path: &Path, trailing: bool) -> Value {
    Value::Symbol(path_symbol(path, trailing))
}

pub(crate) fn path_symbol(path: &Path, trailing: bool) -> Sym {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let raw = path.as_os_str().as_bytes();
        let mut bytes = Vec::with_capacity(raw.len() + 2);
        bytes.push(b':');
        bytes.extend_from_slice(raw);
        if trailing && !raw.ends_with(b"/") {
            bytes.push(b'/');
        }
        Sym::from_bytes(&bytes)
    }
    #[cfg(not(unix))]
    {
        let text = path.to_string_lossy();
        Sym::new(&format!(":{text}{}", if trailing && !text.ends_with('/') { "/" } else { "" }))
    }
}

pub(super) fn os_name_to_sym(name: &OsStr) -> Sym {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Sym::from_bytes(name.as_bytes())
    }
    #[cfg(not(unix))]
    {
        Sym::new(&name.to_string_lossy())
    }
}

fn os_name_starts_with_dot(name: &OsStr) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().starts_with(b".")
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().starts_with('.')
    }
}

/// The path of a file symbol such as `` `:tmp/x ``.
pub(crate) fn file_path(value: &Value) -> Result<PathBuf, QError> {
    match value {
        Value::Symbol(s) => match s.as_bytes().strip_prefix(b":") {
            Some(path) => path_from_bytes(path),
            None => Err(type_error()),
        },
        _ => Err(type_error()),
    }
}

fn chars(bytes: Vec<u8>) -> Value {
    Value::Vector(Column::Chars(bytes.into()))
}

/// Split text into lines on `\n`, dropping a `\r` before it and the empty
/// piece after a final newline.
fn lines(bytes: &[u8]) -> Value {
    if bytes.is_empty() {
        return Value::List(Vec::new().into());
    }
    let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let items = body.split(|&b| b == b'\n').map(|line| chars(line.strip_suffix(b"\r").unwrap_or(line).to_vec())).collect();
    Value::List(items)
}

/// The bytes `1:` and a file handle write for a value: a string's chars,
/// a vector's raw items.
fn raw_bytes(value: &Value) -> Result<Vec<u8>, QError> {
    match value {
        Value::Vector(column) => codec::payload(&column.resolved()).ok_or_else(type_error),
        Value::Char(c) | Value::Byte(c) => Ok(vec![*c]),
        Value::Symbol(s) => Ok(s.as_bytes().to_vec()),
        Value::List(items) => items.iter().map(raw_bytes).collect::<Result<Vec<_>, _>>().map(|parts| parts.concat()),
        atom => Column::singleton(atom).and_then(|c| codec::payload(&c.resolved())).ok_or_else(type_error),
    }
}

/// What `h x` appends to a file: a general list as log records, one per
/// item (`` h enlist (`upd;`t;x) `` appends one record), as q's log files
/// hold them; anything else as its raw items (`h 1 2 3` writes three longs).
fn handle_bytes(value: &Value) -> Result<Vec<u8>, QError> {
    let Value::List(items) = value else { return raw_bytes(value) };
    let mut out = Vec::new();
    for item in items {
        codec::encode(item, &mut out).map_err(|_| type_error())?;
    }
    Ok(out)
}

/// The lines `0:` and a negative handle write: a string or a list of
/// strings, each ended by a newline.
pub(super) fn line_bytes(value: &Value) -> Result<Vec<u8>, QError> {
    let mut out = Vec::new();
    let mut line = |text: &Value| -> Result<(), QError> {
        match text {
            Value::Vector(Column::Chars(v)) => out.extend_from_slice(v),
            Value::Char(c) => out.push(*c),
            Value::List(items) if items.is_empty() => {}
            _ => return Err(type_error()),
        }
        out.push(b'\n');
        Ok(())
    };
    match value {
        Value::List(items) => items.iter().try_for_each(&mut line)?,
        text => line(text)?,
    }
    Ok(out)
}

/// A file and an optional byte range, as `read0` and `read1` take them:
/// `` `:f ``, `` (`:f;offset) `` or `` (`:f;offset;length) ``.
fn file_range(target: &Value) -> Result<(PathBuf, u64, Option<u64>), QError> {
    match target {
        Value::List(items) if !items.is_empty() => {
            let path = file_path(&items[0])?;
            let number = |v: &Value| ops::as_long(v).filter(|&n| n >= 0).map(|n| n as u64).ok_or_else(type_error);
            let offset = items.get(1).map(number).transpose()?.unwrap_or(0);
            let length = items.get(2).map(number).transpose()?;
            if items.len() > 3 {
                return Err(QError::new(ErrorKind::Rank));
            }
            Ok((path, offset, length))
        }
        target => Ok((file_path(target)?, 0, None)),
    }
}

/// Read up to `length` logical bytes at `offset`, or to the end: an
/// encoded file decodes only the blocks the range covers.
fn read_range(files: &mut dyn FileSystem, path: &Path, key: Option<&crate::encoded::Key>, offset: u64, length: Option<u64>) -> io::Result<Vec<u8>> {
    crate::encoded::read(files, path, key, offset, length).map(|(bytes, _)| bytes)
}

/// The names q's system commands use; others go to the shell.
const COMMANDS: [&str; 30] = [
    "a", "b", "B", "c", "C", "cd", "d", "e", "E", "f", "g", "l", "o", "p", "P", "r", "s", "S", "t", "T", "ts", "u",
    "U", "v", "w", "W", "x", "z", "1", "2",
];

pub(crate) fn is_q_command(name: &str) -> bool {
    COMMANDS.contains(&name) || name.starts_with("t:") || name.starts_with("ts:")
}

impl Database {
    /// Route paths starting with `prefix`, such as `mem://`, to a virtual
    /// filesystem. Every file verb then reaches it.
    pub fn mount(&mut self, prefix: &str, backend: Box<dyn FileSystem>) -> io::Result<()> {
        self.host.mount(prefix, backend)
    }

    /// Stop routing `prefix`. Files open on it stay usable until closed.
    pub fn unmount(&mut self, prefix: &str) -> io::Result<()> {
        self.host.unmount(prefix)
    }

    /// `` `:path set x ``: publish the value's file, creating missing
    /// directories, encoded as `.z.zd` says.
    pub(super) fn save_file(&mut self, path: &Path, value: &Value) -> Result<(), QError> {
        self.save_file_with(path, value, &Encoding::Default)
    }

    /// `set` with an encoding: `` (`:path;17;2;6) set x `` compresses, and
    /// a splayed table can take a dictionary of options per column.
    pub(super) fn save_file_with(&mut self, path: &Path, value: &Value, encoding: &Encoding) -> Result<(), QError> {
        self.check_file_access()?;
        if path_ends_with_slash(path) {
            return self.write_splayed(&trim_trailing_slashes(path), value, encoding);
        }
        if matches!(encoding, Encoding::Columns { .. }) {
            return Err(type_error());
        }
        fs::prepare_file_parent(self.host.files(), path).map_err(|e| os_error_path(path, &e))?;
        let options = self.options_for(encoding, None, &path.to_string_lossy())?;
        self.save_object(path, value, options)
    }

    /// Publish one object file, plain or encoded.
    pub(super) fn save_object(&mut self, path: &Path, value: &Value, options: Option<Options>) -> Result<(), QError> {
        storage::family::write(self.host.files(), path, value, options.as_ref(), self.master_key.as_ref(), None, Some(&self.globals))
            .map_err(|e| os_error_path(path, &e))
    }

    /// Stage a private object file, plain or encoded, preserving `mode` when given.
    pub(super) fn stage_object(
        &mut self,
        path: &Path,
        value: &Value,
        options: Option<Options>,
        mode: Option<u32>,
    ) -> Result<(), QError> {
        let bytes = storage::encode(value).map_err(|e| os_error(&path.display().to_string(), &e))?;
        self.stage_bytes(path, &bytes, options, mode)
    }

    /// Stage a private file. The caller must sync the staging directory. Encode with `options` when given.
    pub(super) fn stage_bytes(
        &mut self,
        path: &Path,
        bytes: &[u8],
        options: Option<Options>,
        mode: Option<u32>,
    ) -> Result<(), QError> {
        let image;
        let bytes = if let Some(options) = options {
            image = encoded::encode(bytes, &options, self.master_key.as_ref())
                .map_err(|e| os_error(&path.display().to_string(), &e))?;
            image.as_slice()
        } else { bytes };
        fs::replace_using(self.host.files(), path, mode, |files, fd| fs::write_all(files, fd, bytes))
            .map(drop).map_err(|e| os_error(&path.display().to_string(), &e))
    }

    /// The options a file is written with: `column`'s entry of a
    /// per-column encoding, the encoding's own, or `.z.zd`.
    pub(super) fn options_for(&self, encoding: &Encoding, column: Option<&str>, path: &str) -> Result<Option<Options>, QError> {
        let shown = path.trim_start_matches(':').trim_end_matches('/');
        match encoding {
            Encoding::Default => match self.globals.get(".z.zd") {
                Some(zd) => parse_options(zd, shown),
                None => Ok(None),
            },
            Encoding::All(options) => Ok(*options),
            Encoding::Columns { named, default } => Ok(column.and_then(|c| named.get(c).copied()).unwrap_or(*default)),
        }
    }

    /// `-19!`, `-21!`, `-35!` and `-36!`.
    pub(super) fn encoded_internal(&mut self, n: i64, x: Value) -> Result<Value, QError> {
        if n == -35 {
            return gzip_verb(&x);
        }
        self.check_file_access()?;
        match n {
            // `` -36!(`:key;"password") ``: unwrap and keep the master key.
            -36 => {
                let Value::List(items) = &x else { return Err(type_error()) };
                let [file, password] = &items[..] else { return Err(QError::new(ErrorKind::Length)) };
                let path = file_path(file)?;
                let password = match password {
                    Value::Vector(Column::Chars(text)) => text.to_vec(),
                    Value::Char(c) => vec![*c],
                    _ => return Err(type_error()),
                };
                let bytes = fs::read_file(self.host.files(), &path).map_err(|e| os_error_path(&path, &e))?;
                self.master_key = Some(encoded::Key::from_key_file(&bytes, &password).map_err(|e| os_error_path(&path, &e))?);
                Ok(Value::Unit)
            }
            /*
             * `` -21!`:file ``: an encoded file's statistics, or an empty
             * dictionary for a plain one.
             */
            -21 => {
                let path = file_path(&x)?;
                let stats = encoded::stats(self.host.files(), &path, self.master_key.as_ref()).map_err(|e| os_error_path(&path, &e))?;
                let Some(s) = stats else { return ops::dict(ops::symbols(std::iter::empty()), Value::List(Vec::new().into())) };
                let names = ["compressedLength", "uncompressedLength", "algorithm", "logicalBlockSize", "zipLevel"];
                let values = vec![
                    Value::Long(s.compressed as i64), Value::Long(s.uncompressed as i64),
                    Value::Int(s.algorithm), Value::Int(s.block_log), Value::Int(s.level),
                ];
                ops::dict(ops::symbols(names.iter().map(|n| Sym::new(n))), Value::List(values.into()))
            }
            /*
             * `` -19!(`:src;`:dst;17;2;6) ``: write `dst` as `src`'s logical
             * bytes, encoded; algorithm 0 writes them plain.
             */
            _ => {
                let Value::List(items) = &x else { return Err(type_error()) };
                let [source, target, rest @ ..] = &items[..] else { return Err(QError::new(ErrorKind::Length)) };
                let (source, target_path) = (file_path(source)?, file_path(target)?);
                let options = parse_options(&Value::List(rest.to_vec().into()), &target_path.to_string_lossy())?;
                let key = self.master_key.clone();
                let files = self.host.files();
                let logical = encoded::map(files, &source, key.as_ref()).map_err(|e| os_error_path(&source, &e))?;
                fs::prepare_file_parent(files, &target_path)
                    .map_err(|e| os_error_path(&target_path, &e))?;
                match options {
                    None => fs::publish(files, &target_path, logical.bytes()),
                    Some(options) => encoded::write(files, &target_path, logical.bytes(), &options, key.as_ref()),
                }
                .map_err(|e| os_error_path(&target_path, &e))?;
                Ok(target.clone())
            }
        }
    }

    /// The encoding an existing file keeps when it is rewritten in place
    /// (an append or amend): its own, or for a new file `.z.zd`.
    pub(super) fn options_kept(&mut self, path: &Path) -> Result<Option<Options>, QError> {
        match self.host.files().stat(path) {
            Ok(_) => self.existing_file_options(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.options_for(&Encoding::Default, None, &path.display().to_string()),
            Err(e) => Err(os_error_path(path, &e)),
        }
    }

    pub(super) fn existing_file_options(&mut self, path: &Path) -> Result<Option<Options>, QError> {
        let stats = encoded::stats(self.host.files(), path, self.master_key.as_ref()).map_err(|e| os_error_path(path, &e))?;
        Ok(stats.and_then(|s| s.options()))
    }

    /// A directory replacement can hide the target, its manifest or the
    /// path used to anchor a relative name. By the time the lookup returns
    /// the writer may already have removed the intent.
    fn read_target(
        &mut self,
        path: &Path,
        target: &Path,
        splayed: bool,
    ) -> Result<ReadTarget, QError> {
        let inspect = |db: &mut Self| {
            let files = db.host.files();
            if files.stat(target).map_err(|e| (path, e))?.kind != FileKind::Directory {
                return Ok(ReadTarget::Object);
            }
            if !splayed && files.stat(&target.join(".d")).is_err() {
                return Ok(ReadTarget::Directory);
            }
            super::disk::anchored_directory(files, target)
                .map(ReadTarget::Splayed)
                .map_err(|e| (target, e))
        };
        match inspect(self) {
            Ok(ReadTarget::Directory) => {}
            Ok(found) => return Ok(found),
            Err((p, e)) if e.kind() != io::ErrorKind::NotFound => return Err(os_error_path(p, &e)),
            Err(_) => {}
        }
        self.with_consistent_part(target, |db| {
            inspect(db).map_err(|(p, e)| os_error_path(p, &e))
        })
    }

    /// `` get `:path ``: a file's value, or for a directory a dictionary of
    /// its entries.
    pub(super) fn load_file(&mut self, path: &Path) -> Result<Value, QError> {
        self.check_file_access()?;
        let splayed = path_ends_with_slash(path);
        let target = trim_trailing_slashes(path);
        if splayed || self.has_pending_recovery(&target) {
            self.recover_table_if_needed(&target)?;
        }
        storage::family::recover(self.host.files(), storage::family::parent(&target)).map_err(|e| os_error_path(path, &e))?;
        match self.read_target(path, &target, splayed)? {
            ReadTarget::Object => self.load_enumerated(&target),
            ReadTarget::Splayed(dir) => {
                let source = path_symbol(&target, true);
                self.with_consistent_part(&dir, |db| db.splayed_unlocked(&dir, source))
            }
            ReadTarget::Directory => {
                storage::family::recover(self.host.files(), &target)
                    .map_err(|e| os_error_path(path, &e))?;
                let names = self
                    .host
                    .files()
                    .list_os(&target)
                    .map_err(|e| os_error_path(path, &e))?;
                let names: Vec<_> = names
                    .into_iter()
                    .filter(|n| !os_name_starts_with_dot(n))
                    .collect();
                let values = names
                    .iter()
                    .map(|n| self.load_file(&target.join(n)))
                    .collect::<Result<Vec<_>, _>>()?;
                ops::dict(
                    ops::symbols(names.iter().map(|n| os_name_to_sym(n))),
                    Value::from_items(values),
                )
            }
        }
    }

    /// `read1`: bytes of a file, or of a range of it.
    pub(super) fn read1(&mut self, target: &Value) -> Result<Value, QError> {
        let request = match target {
            Value::Vector(_) | Value::List(_) if target.count() == 2 => {
                let first = target.item(0).and_then(|v| ops::as_long(&v));
                first.map(|h| (h, target.item(1).and_then(|v| ops::as_long(&v))))
            }
            atom => ops::as_long(atom).map(|h| (h, Some(65536))),
        };
        if let Some((number, size)) = request {
            self.check_file_access()?;
            let number = i32::try_from(number).map_err(|_| type_error())?;
            let size = usize::try_from(size.ok_or_else(type_error)?).map_err(|_| domain())?;
            let handle = self.file_handles.get_mut(&number).ok_or_else(type_error)?;
            let offset = handle.stream_offset.as_mut().ok_or_else(type_error)?;
            // One blocking read can legally return fewer bytes than requested.
            let mut chunk = vec![0; size.min(1024 * 1024)];
            let n = self.host.files().read_next(handle.fd, *offset, &mut chunk).map_err(|e| QError::os(&e))?;
            if n > chunk.len() { return Err(domain()); }
            *offset = offset.checked_add(n as u64).ok_or_else(ops::limit)?;
            chunk.truncate(n);
            return Ok(Value::Vector(Column::Bytes(chunk.into())));
        }
        let mut bytes = Vec::new();
        self.visit_file_bytes(target, |chunk| { bytes.extend_from_slice(chunk); Ok(()) })?;
        Ok(Value::Vector(Column::Bytes(bytes.into())))
    }

    pub(super) fn visit_file_bytes(&mut self, target: &Value, mut emit: impl FnMut(&[u8]) -> Result<(), QError>) -> Result<(), QError> {
        self.check_file_access()?;
        let (path, offset, length) = file_range(target)?;
        crate::encoded::visit_with(crate::encoded::cache(), self.host.files(), &path,
            self.master_key.as_ref(), offset, length, |chunk| emit(chunk).map_err(io::Error::other))
            .map(|_| ()).map_err(|e| e.get_ref().and_then(|e| e.downcast_ref::<QError>())
                .cloned().unwrap_or_else(|| os_error_path(&path, &e)))
    }

    pub(super) fn file_line_chunks(&mut self, session:&mut Session, f:&Value, source:&Value, size:i64)->Result<Value,QError> {
        self.check_file_access()?;
        if size<=0 {return Err(domain());}
        let (path,offset,length)=file_range(source)?;
        let fd=self.host.files().open(&path,OpenMode::Read).map_err(|e|os_error_path(&path,&e))?;
        let result=(|| {
            let fs=self.host.files();
            let physical=match fs.file_len(fd) {
                Err(e) if e.kind()==io::ErrorKind::Unsupported=>fs.stat(&path).map(|s|s.len),
                r=>r,
            }.map_err(|e|os_error_path(&path,&e))?;
            let mut stats=encoded::ReadStats::default();
            let contents=encoded::LogicalContents::open(fs,fd,physical,self.master_key.as_ref(),&mut stats).map_err(|e|os_error_path(&path,&e))?;
            let start=offset.min(contents.len);
            let end=length.map_or(contents.len,|n|start.saturating_add(n).min(contents.len));
            let mut at=start;
            let mut pending=Vec::new();
            while at<end {
                let n=(size as u64).min(end-at);
                let old=pending.len();
                contents.visit(encoded::cache(),self.host.files(),fd,&path,at,Some(n),&mut |chunk|{
                    pending.try_reserve(chunk.len()).map_err(io::Error::other)?;
                    pending.extend_from_slice(chunk);Ok(())
                },&mut stats).map_err(|e|os_error_path(&path,&e))?;
                at+=n;
                let cut=if at==end {pending.len()}else{pending[old..].iter().rposition(|b|*b==b'\n').map_or(0,|i|old+i+1)};
                if cut>0 {
                    self.apply_value(session,f,vec![lines(&pending[..cut])])?;
                    pending.drain(..cut);
                }
            }
            Ok(Value::Long((end-start) as i64))
        })();
        let closed=self.host.files().close(fd).map_err(|e|os_error_path(&path,&e));
        result.and_then(|v|closed.map(|()|v))
    }

    /// Deliver complete records without seeking or using a FIFO's reported length.
    pub(super) fn pipe_line_chunks(&mut self, session: &mut Session, f: &Value, source: &Value, size: i64) -> Result<Value, QError> {
        self.check_file_access()?;
        let size = usize::try_from(size).ok().filter(|n| *n > 0).ok_or_else(domain)?;
        let path = file_path(source)?;
        let fd = self.host.files().open(&path, OpenMode::Read).map_err(|e| os_error_path(&path, &e))?;
        let result = (|| {
            let mut chunk = vec![0; size.min(131000)];
            let mut pending = Vec::new();
            let mut consumed = 0u64;
            loop {
                let read = self.host.files().read_next(fd, consumed, &mut chunk).map_err(|e| os_error_path(&path, &e))?;
                if read == 0 { break; }
                let bytes = chunk.get(..read).ok_or_else(domain)?;
                consumed = consumed.checked_add(read as u64).ok_or_else(ops::limit)?;
                let begin = pending.len();
                pending.try_reserve(read).map_err(|_| ops::limit())?;
                pending.extend_from_slice(bytes);
                if let Some(last) = bytes.iter().rposition(|b| *b == b'\n') {
                    let end = begin + last + 1;
                    self.apply_value(session, f, vec![lines(&pending[..end])])?;
                    pending.drain(..end);
                }
            }
            if !pending.is_empty() { self.apply_value(session, f, vec![lines(&pending)])?; }
            Ok(Value::Unit)
        })();
        let closed = self.host.files().close(fd).map_err(|e| os_error_path(&path, &e));
        result.and_then(|v| closed.map(|()| v))
    }

    /// `read0`: lines of a file, or of a range of it.
    pub(super) fn read0(&mut self, target: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let (path, offset, length) = file_range(target)?;
        let bytes = read_range(self.host.files(), &path, self.master_key.as_ref(), offset, length).map_err(|e| os_error_path(&path, &e))?;
        Ok(lines(&bytes))
    }

    /// `hcount`: a file's size in bytes; its logical size when encoded.
    pub(super) fn hcount(&mut self, target: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let path = file_path(target)?;
        let files = self.host.files();
        if files.stat(&path).map_err(|e| os_error_path(&path, &e))?.kind == FileKind::Directory {
            return Ok(Value::Long(0));
        }
        let len = crate::encoded::logical_len(files, &path, self.master_key.as_ref()).map_err(|e| os_error_path(&path, &e))?;
        i64::try_from(len).map(Value::Long).map_err(|_| QError::new(ErrorKind::Limit))
    }

    /// `hdel`: remove a file or an empty directory.
    pub(super) fn hdel(&mut self, target: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let path = file_path(target)?;
        let files = self.host.files();
        storage::family::recover(files, storage::family::parent(&path)).map_err(|e| os_error_path(&path, &e))?;
        let meta = files.stat(&path).map_err(|e| os_error_path(&path, &e))?;
        let removed = match meta.kind {
            FileKind::Directory => files.remove_dir(&path),
            FileKind::File => storage::family::remove(files, &path, self.master_key.as_ref(), Some(&self.globals)),
        };
        removed.map_err(|e| os_error_path(&path, &e))?;
        Ok(target.clone())
    }

    /// `` key `:path ``: a directory's sorted entries, the file itself, or
    /// an empty list when nothing is there.
    pub(super) fn key_path(&mut self, target: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let path = file_path(target)?;
        storage::family::recover(self.host.files(), storage::family::parent(&path)).map_err(|e| os_error_path(&path, &e))?;
        match self.host.files().stat(&path) {
            Err(_) => Ok(Value::List(Vec::new().into())),
            Ok(meta) if meta.kind == FileKind::File => Ok(target.clone()),
            Ok(_) => {
                storage::family::recover(self.host.files(), &path).map_err(|e| os_error_path(&path, &e))?;
                let names = self.host.files().list_os(&path).map_err(|e| os_error_path(&path, &e))?;
                let names: Column = Column::Symbols(names.iter().map(|n| os_name_to_sym(n)).collect());
                Ok(Value::Vector(names.with_attr(Attr::Sorted)))
            }
        }
    }

    /// `` `:f 0: lines ``: write text lines; `` `:f 1: data ``: write raw
    /// bytes. Both replace the file and return its name.
    pub(super) fn write_file(&mut self, target: &Value, data: &Value, text: bool) -> Result<Value, QError> {
        self.check_file_access()?;
        let path = file_path(target)?;
        let bytes = if text { line_bytes(data)? } else { raw_bytes(data)? };
        fs::prepare_file_parent(self.host.files(), &path).map_err(|e| os_error_path(&path, &e))?;
        fs::publish(self.host.files(), &path, &bytes).map_err(|e| os_error_path(&path, &e))?;
        Ok(file_symbol(&path, false))
    }

    /// `` hopen `:path ``: a handle that appends to a file.
    pub(super) fn open_file_handle(&mut self, path: &Path, stream: bool) -> Result<Value, QError> {
        self.check_file_access()?;
        if !stream && let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(self.host.files(), parent);
        }
        let mode = if stream { OpenMode::Read } else { OpenMode::ReadWrite };
        let fd = self.host.files().open(path, mode).map_err(|e| {
            let prefix = if stream { ":fifo://" } else { ":" };
            os_error(&format!("{prefix}{}", path.display()), &e)
        })?;
        let handle = self.hub.allocate().map_err(|_| {
            let _ = self.host.files().close(fd);
            ops::limit()
        })?;
        self.file_handles.insert(handle, FileHandle { fd, stream_offset: stream.then_some(0) });
        Ok(Value::Int(handle))
    }

    /// Write through a file handle: raw for `h x`, lines for `neg[h] x`.
    /// `None` when `handle` is not a file handle.
    pub(super) fn write_handle(&mut self, handle: i64, value: &Value) -> Option<Result<Value, QError>> {
        let number = i32::try_from(handle.unsigned_abs()).ok()?;
        let Some(file) = self.file_handles.get(&number) else {
            return self.closed_handles.contains(number).then(|| {
                Err(QError::with_text(ErrorKind::Os, format!("Cannot write to handle {number}. OS reports: Bad file descriptor")))
            });
        };
        if file.stream_offset.is_some() {
            return Some(Err(QError::with_text(ErrorKind::Os, format!("Cannot write to handle {number}. OS reports: Bad file descriptor"))));
        }
        let fd = file.fd;
        let bytes = if handle < 0 { line_bytes(value) } else { handle_bytes(value) };
        Some(bytes.and_then(|bytes| {
            fs::write_all(self.host.files(), fd, &bytes).map_err(|e| os_error(&number.to_string(), &e))?;
            Ok(Value::Int(handle as i32))
        }))
    }

    /// Close a file handle; `None` when `handle` is not one.
    pub(super) fn close_file_handle(&mut self, handle: i32) -> Option<Result<Value, QError>> {
        let fd = self.file_handles.remove(&handle)?.fd;
        self.closed_handles.insert(handle);
        Some(self.host.files().close(fd).map(|()| Value::Unit).map_err(|e| QError::os(&e)))
    }

    pub(super) fn write_marqdown(&mut self, value: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let Value::Symbol(name) = value else { return Err(type_error()); };
        let base = column_component(&name.name_key())?;
        let mut source = base.clone();
        source.push(".txt");
        let source = Path::new("src").join(source);
        let files = self.host.files();
        let data = fs::read_file(files, &source).map_err(|e| os_error_path(&source, &e))?;
        let [frames, navigation, content] = crate::ops::markup::marqdown(name.as_bytes(), &data);
        let dir = Path::new("a");
        files
            .prepare_write_dir(dir, true)
            .map_err(|e| os_error_path(dir, &e))?;
        let mut object = base;
        object.push(".htm");
        let mut nav = std::ffi::OsString::from("_");
        nav.push(&object);
        for (path, image) in [(dir.join(&object), content), (dir.join(nav), navigation), (PathBuf::from(object), frames)] {
            fs::publish(files, &path, &image).map_err(|e| os_error_path(&path, &e))?;
        }
        Ok(Value::Unit)
    }

    pub(super) fn splayed_global(&mut self, session:&mut Session, op:crate::Builtin, root:Option<&Value>, name:&Value) -> Result<Value,QError> {
        self.check_file_access()?;
        let Value::Symbol(sym)=name else {return Err(type_error());};
        let raw=sym.as_bytes();
        let relative=path_from_bytes(raw)?;
        if raw.starts_with(b":") || relative.components().count()!=1 || !matches!(relative.components().next(),Some(std::path::Component::Normal(_))) {
            return Err(domain());
        }
        let root=root.map(file_path).transpose()?.unwrap_or_else(|| PathBuf::from("."));
        let target=root.join(&relative);
        let key=sym.name_key();
        if op==crate::Builtin::Rload {
            let value=self.load_file(&target)?;
            let table=self.materialize(session,value)?;
            if !matches!(table,Value::Table(_)) {return Err(type_error());}
            self.assign_global(session,&key,table)?;
            return Ok(name.clone());
        }
        let mut table=self.lookup_global(session,&key)?;
        if op==crate::Builtin::Dsave {
            table=self.enumerate_table(session,&root,"sym",&table)?;
            if let Value::Table(t)=&table {
                let mut columns=t.columns().to_vec();
                if let Some((_,first))=columns.first_mut()
                    && first.attr()==crate::Attr::Sorted {
                    *first=first.clone().with_attr(crate::Attr::Parted);
                }
                table=Value::Table(std::sync::Arc::new(crate::Table::new(columns).map_err(|_| type_error())?));
            }
        }
        self.write_splayed(&target,&table,&Encoding::Default)?;
        if op==crate::Builtin::Dsave {Ok(name.clone())} else {Ok(file_symbol(&relative,true))}
    }

    /// `save` and `load`: a global to or from the file named after it.
    pub(super) fn save_global(&mut self, session: &mut Session, name: &Value) -> Result<Value, QError> {
        let Value::Symbol(name) = name else { return Err(type_error()) };
        let raw = name.as_bytes();
        if let Some(rest) = raw.strip_prefix(b":") {
            let path = path_from_bytes(rest)?;
            let global_bytes = rest.rsplit(|&b| b == b'/').next().unwrap_or(rest);
            if let Some(dot) = global_bytes.iter().rposition(|&b| b == b'.') {
                self.check_file_access()?;
                let (stem,suffix)=global_bytes.split_at(dot);
                let key=Sym::from_bytes(stem).name_key();
                let table=self.lookup_global(session,&key)?;
                let formats=self.lookup_global(session,".h.tx")?;
                let ext=Value::Symbol(Sym::from_bytes(&suffix[1..]));
                let formatter=self.apply_value(session,&formats,vec![ext])?;
                if matches!(formatter,Value::Unit) {return Err(QError::new(ErrorKind::Nyi));}
                let rows=self.apply_value(session,&formatter,vec![table])?;
                return self.write_file(&Value::Symbol(*name),&rows,true);
            }
            let global_key = Sym::from_bytes(global_bytes).name_key();
            let value = self.lookup_global(session, &global_key)?;
            self.save_file(&path, &value)?;
            return Ok(file_symbol(&path, false));
        }
        let path = path_from_bytes(raw)?;
        let value = self.lookup_global(session, &name.name_key())?;
        self.save_file(&path, &value)?;
        Ok(file_symbol(&path, false))
    }

    pub(super) fn load_global(&mut self, session: &mut Session, name: &Value) -> Result<Value, QError> {
        let Value::Symbol(name) = name else { return Err(type_error()) };
        let raw = name.as_bytes();
        let rest = raw.strip_prefix(b":").unwrap_or(raw);
        let path = path_from_bytes(rest)?;
        let value = self.load_file(&path)?;
        let global_bytes = rest.rsplit(|&b| b == b'/').next().unwrap_or(rest);
        let global_sym = Sym::from_bytes(global_bytes);
        self.assign_global(session, &global_sym.name_key(), value)?;
        Ok(Value::Symbol(global_sym))
    }

    pub(super) fn environment_variable(&mut self, args: &[Value]) -> Result<Value, QError> {
        self.check_file_access()?;
        let Value::Symbol(name) = &args[0] else {return Err(type_error());};
        if name.as_bytes().contains(&b'=') {return Err(domain());}
        let key = path_from_bytes(name.as_bytes())?.into_os_string();
        if let Some(value) = args.get(1) {
            let Value::Vector(Column::Chars(bytes)) = value else {return Err(type_error());};
            let text = if bytes.is_empty() {std::ffi::OsString::new()} else {path_from_bytes(bytes)?.into_os_string()};
            self.environment.insert(key, text);
            Ok(Value::Unit)
        } else {
            let v = self.environment.get(&key).cloned().or_else(|| self.host.getenv(&key)).unwrap_or_default();
            #[cfg(unix)]
            let bytes = {use std::os::unix::ffi::OsStringExt; v.into_vec()};
            #[cfg(not(unix))]
            let bytes = v.to_string_lossy().as_bytes().to_vec();
            Ok(chars(bytes))
        }
    }

    /// Run a shell command; its output lines.
    pub(super) fn shell(&mut self, command: &str) -> Result<Value, QError> {
        self.check_file_access()?;
        let output = self.host.shell_with_environment(command, &self.environment).map_err(|e| {
            if e.get_ref().is_some_and(|source| source.is::<crate::host::CommandFailure>()) {
                QError::from_text("os")
            } else {
                QError::with_text(ErrorKind::Os, format!("os. {}", fs::os_message(&e)))
            }
        })?;
        Ok(lines(&output))
    }

    /// `\cd`: show or change the working directory.
    pub(super) fn change_dir(&mut self, argument: &str) -> Result<Value, QError> {
        self.check_file_access()?;
        if argument.is_empty() {
            let dir = self.host.current_dir().map_err(|e| QError::os(&e))?;
            return Ok(chars(dir.to_string_lossy().into_owned().into_bytes()));
        }
        self.host.set_current_dir(&PathBuf::from(argument)).map_err(|e| os_error(argument, &e))?;
        Ok(Value::Unit)
    }
}
