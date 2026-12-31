//! Logged database mode.
//!
//! The log is a q log file: the eight-byte header of an empty general list,
//! then one encoded record per request that changed state. A record is what
//! the request committed, not the request itself: a function-and-argument
//! record that applies `set`, `insert` and deletions with the values the
//! request produced. Replaying it reads no clock and runs no handler, so it
//! recovers exactly the acknowledged state. A request whose changes such a
//! record cannot hold (a view definition, a database open, a value with no
//! wire form) is logged as its source text, or for an applied function as
//! the function and its arguments, and is evaluated again on replay; older
//! logs hold only such records. On open, every complete record is replayed;
//! an incomplete final record is cut off. While the log is open, a
//! top-level request that changes state is appended (and synced, in durable
//! mode) before its result is returned. If the request fails, or its record
//! cannot be written, its changes are undone.
//!
//! Ownership of a log family is held through an exclusive lock on a stable
//! companion file (`.<log>.lock`) that survives checkpoints and rotations, so
//! two writers cannot concurrently open the same log.
//!
//! `\l` checkpoints: it writes every global in observable definition order as
//! one exact commit record into `<log>.checkpoint`, itself a q log, then
//! replaces the log with a new generation. Both files begin with a generation
//! marker, a record that does nothing when replayed. The marker names the
//! database GUID, and from generation 1 onwards also records the checkpoint
//! ID and ancestor lineage so checkpoints, logs and backups never mix
//! databases, diverge across branches or overwrite newer histories.
mod append;
mod lineage;
mod snapshot;
use append::PreparedCommit;
pub use lineage::LineageUsage;
use lineage::{DecodedLineage, checkpoint_header, write_lineage};
use snapshot::{SnapshotBody, checkpoint_metadata, inspect_snapshot};
use super::{Catalog, Database, Session, View};
use crate::{
    Column, Value, codec,
    error::{ErrorKind, QError},
    fs::{self, DirFd, Fd, FileId, OpenMode},
    parse::Mode,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The function a commit record applies to its list of mutations: each
/// mutation is a function name and its arguments. q's `-11!` replays it too.
const APPLY: &str = "{{.[x 0;1_x]}each x}";

/// The prefix and shared values of one q APPLY record. Checkpoint encoding
/// holds at most one encoded mutation at a time. The second pass verifies
/// the exact bytes as it writes them into the unpublished temporary file.
struct SnapshotRecord {
    prefix: Vec<u8>,
    mutations: Vec<Value>,
    digest: [u8; 32],
}

const CHECKPOINT_BLOCK: usize = 64 * 1024;

/// Encode NUL-terminated q symbol names, including names longer than a block.
/// An individual name cannot contain NUL in the public wire representation.
fn stream_names(names: impl IntoIterator<Item = crate::Sym>, bytes: &mut Vec<u8>,
    emit: &mut impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    for name in names {
        let value = name.as_bytes();
        if value.contains(&0) { return Err(io::Error::other("type")); }
        if value.len() >= CHECKPOINT_BLOCK - bytes.len() {
            if !bytes.is_empty() { emit(bytes)?; bytes.clear(); }
            let (chunks, rest) = value.as_chunks::<CHECKPOINT_BLOCK>();
            for chunk in chunks { emit(chunk)?; }
            bytes.extend_from_slice(rest);
        } else {
            bytes.extend_from_slice(value);
        }
        bytes.push(0);
    }
    if !bytes.is_empty() { emit(bytes)?; bytes.clear(); }
    Ok(())
}

/// A capped size estimate suffices to select the bounded writer.
fn flat_payload_size(column: &Column) -> Option<usize> {
    match column {
        Column::Enums(..) => None,
        Column::Symbols(names) => {
            if names.len() >= CHECKPOINT_BLOCK { return Some(CHECKPOINT_BLOCK); }
            let mut size = 0usize;
            for name in names {
                size = size.saturating_add(name.as_bytes().len()).saturating_add(1);
                if size >= CHECKPOINT_BLOCK { break; }
            }
            Some(size)
        }
        c => Some(c.len().saturating_mul(codec::width(c.type_code() as u8)?)),
    }
}

fn ragged_payload_size(items: &crate::items::Items<Value>) -> Option<usize> {
    if items.attr() != crate::Attr::None { return None; }
    let mut size = 0usize;
    for value in items {
        let Value::Vector(child) = value else { return None };
        size = size.saturating_add(6).saturating_add(flat_payload_size(child)?);
    }
    Some(size)
}

fn stream_flat_column(column: &Column, bytes: &mut Vec<u8>,
    emit: &mut impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    bytes.clear();
    codec::list_header(column.type_code() as u8, column.attr(), column.len() as u64, 3, bytes)
        .map_err(io::Error::other)?;
    if let Column::Symbols(names) = column {
        return stream_names(names.iter().copied(), bytes, emit);
    }
    emit(bytes)?;
    let width = codec::width(column.type_code() as u8).ok_or_else(|| io::Error::other("invalid checkpoint column"))?;
    let count = CHECKPOINT_BLOCK / width;
    for first in (0..column.len()).step_by(count) {
        bytes.clear();
        codec::append_payload_range(column, first..(first + count).min(column.len()), bytes)
            .ok_or_else(|| io::Error::other("cannot encode checkpoint column"))?;
        emit(bytes)?;
    }
    Ok(())
}

fn stream_ragged(items: &crate::items::Items<Value>, scratch: &mut Vec<u8>,
    emit: &mut impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    // Pack short rows together so each cell does not become a filesystem write.
    let mut packed = Vec::with_capacity(CHECKPOINT_BLOCK);
    codec::list_header(0, items.attr(), items.len() as u64, 3, &mut packed).map_err(io::Error::other)?;
    for item in items {
        let Value::Vector(column) = item else { return Err(io::Error::other("invalid nested column")); };
        stream_flat_column(column, scratch, &mut |block| {
            if packed.len() + block.len() > CHECKPOINT_BLOCK {
                if !packed.is_empty() { emit(&packed)?; packed.clear(); }
                if block.len() == CHECKPOINT_BLOCK { return emit(block); }
            }
            packed.extend_from_slice(block);
            Ok(())
        })?;
    }
    if !packed.is_empty() { emit(&packed)?; }
    Ok(())
}

impl SnapshotRecord {
    fn prefix(count: usize) -> Option<Vec<u8>> {
        let syntax = crate::parse::parse_lambda(APPLY, Mode::Q).ok()?;
        let function = Value::Lambda(Arc::new(crate::value::Lambda { syntax, namespace: ".".into() }));
        let attr = crate::items::Attr::None;
        let mut bytes = Vec::new();
        codec::list_header(0, attr, 2, 3, &mut bytes).ok()?;
        codec::encode_at(&function, &mut bytes, 1, 3).ok()?;
        codec::list_header(0, attr, count as u64, 3, &mut bytes).ok()?;
        Some(bytes)
    }

    /// Stream only values with a lossless, known IPC representation. An enum,
    /// callable or an attributed mixed list takes the round-trip validation path.
    fn stream_column_set(
        mutation: &Value, bytes: &mut Vec<u8>, mut emit: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<bool> {
        let Value::List(args) = mutation else { return Ok(false) };
        let [Value::Symbol(set), Value::Symbol(_), payload] = &args[..] else { return Ok(false) };
        if !set.eq_str("set") { return Ok(false); }
        let fields = match payload {
            Value::Vector(c) if flat_payload_size(c).is_some_and(|n| n >= CHECKPOINT_BLOCK) => None,
            Value::List(items) if ragged_payload_size(items).is_some_and(|n| n >= CHECKPOINT_BLOCK) => None,
            Value::Table(t) => {
                let mut size = 0usize;
                let mut seen = HashSet::new();
                for (name, c) in t.columns() {
                    let len = match c {
                        Column::Mixed(items) => ragged_payload_size(items),
                        c => flat_payload_size(c),
                    };
                    let Some(len) = len else { return Ok(false) };
                    if !seen.insert(name) { return Ok(false); }
                    size = size.saturating_add(len);
                }
                if size < CHECKPOINT_BLOCK { return Ok(false); }
                Some(t)
            }
            _ => return Ok(false),
        };
        let error = io::Error::other;
        bytes.clear();
        codec::list_header(0, args.attr(), 3, 3, bytes).map_err(error)?;
        for arg in &args[..2] {
            let Value::Symbol(name) = arg else { unreachable!() };
            bytes.push((-11i8) as u8);
            stream_names([*name], bytes, &mut emit)?;
        }
        if let Some(table) = fields {
            bytes.extend([98, table.attr().code(), 99]);
            codec::list_header(11, crate::Attr::None, table.columns().len() as u64, 3, bytes).map_err(error)?;
            stream_names(table.columns().iter().map(|(name, _)| crate::Sym::from_name_key(name)), bytes, &mut emit)?;
            codec::list_header(0, crate::Attr::None, table.columns().len() as u64, 3, bytes).map_err(error)?;
        }
        if !bytes.is_empty() { emit(bytes)?; }
        match payload {
            Value::Vector(c) => stream_flat_column(c, bytes, &mut emit)?,
            Value::List(items) => stream_ragged(items, bytes, &mut emit)?,
            Value::Table(t) => {
                for (_, column) in t.columns() {
                    if let Column::Mixed(items) = column {
                        stream_ragged(items, bytes, &mut emit)?;
                    } else {
                        stream_flat_column(column, bytes, &mut emit)?;
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(true)
    }

    fn write(&self, files: &mut dyn fs::FileSystem, fd: Fd) -> io::Result<()> {
        fs::write_all(files, fd, &self.prefix)?;
        let mut hash = Sha256::new();
        hash.update(&self.prefix);
        let mut bytes = Vec::new();
        for mutation in &self.mutations {
            if Self::stream_column_set(mutation, &mut bytes, |block| {
                hash.update(block);
                fs::write_all(files, fd, block)
            })? { continue; }
            bytes.clear();
            codec::encode_at(mutation, &mut bytes, 2, 3).map_err(io::Error::other)?;
            hash.update(&bytes);
            fs::write_all(files, fd, &bytes)?;
        }
        let written: [u8; 32] = hash.finalize().into();
        if written != self.digest { return Err(io::Error::other("checkpoint changed during encoding")); }
        Ok(())
    }
}

/// The header of an empty log: an empty general list.
const HEADER: [u8; 8] = [0xff, 1, 0, 0, 0, 0, 0, 0];

/// The generation-0 marker: applied to the generation and database GUID, it
/// does nothing, under q's `-11!` too.
const MARKER: &str = "{[generation;database]}";

/// The log marker for generation 1+: binds the log to its checkpoint ID.
const LOG_MARKER: &str = "{[generation;database;checkpoint]}";

/// The checkpoint marker for generation 1+: carries the checkpoint ID and
/// full ancestor lineage across checkpoints.
const CHECKPOINT_MARKER: &str = "{[generation;database;checkpoint;lineage]}";

/// The marker of logs written before markers named their database.
const UNNAMED_MARKER: &str = "{[generation]}";

/// Maximum number of record-boundary prefix digests recorded verbatim in one
/// generation's lineage entry before falling back to backup-point digests.
const MAX_RECORD_PREFIXES: usize = 4096;

/// Magic header and fixed length of one durable backup-point ledger entry.
const BACKUP_LEDGER_MAGIC: &[u8; 8] = b"KDBBKP01";
const BACKUP_LEDGER_RECORD_LEN: usize = 81;

/// A database's identity: a random GUID chosen when its log is created.
pub(super) type DatabaseId = [u8; 16];
type CheckpointId = [u8; 16];
type PrefixDigest = [u8; 16];

/// History summary of one completed generation transition (`g - 1` -> `g`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct GenerationRecord {
    id: CheckpointId,
    covered_len: u64,
    covered_hash: [u8; 32],
    /// SHA-256 of the checkpoint's encoded snapshot commit record (v2+).
    snapshot_hash: Option<[u8; 32]>,
    prefixes: Arc<[PrefixDigest]>,
}

fn new_random_id() -> Result<[u8; 16], QError> {
    let mut id = [0u8; 16];
    getrandom::fill(&mut id).map_err(|e| QError::with_text(ErrorKind::Os, format!("log: no randomness for an id: {e}")))?;
    Ok(id)
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn prefix_digest(bytes: &[u8]) -> PrefixDigest {
    let full = sha256(bytes);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

/// Seal one generation from its pinned descriptor. Only the current record,
/// the small-generation prefix table and actual backup points stay resident.
fn seal_generation(files: &mut dyn fs::FileSystem, log: &Log, id: CheckpointId, snapshot_hash: [u8;32]) -> Result<GenerationRecord, QError> {
    let bad = || log_error(&log.path, "checkpoint: acknowledged log is damaged or its marker changed".into());
    let io_err = |e: io::Error| QError::os(&e).in_frame(log.path.display().to_string());
    if !has_log_header(&read_fd_prefix(files, log.fd, 8).map_err(io_err)?) { return Err(bad()); }
    let mut cursor = LogCursor::new(log.fd, 8, log.end);
    let marker = cursor.next(files).map_err(io_err)?.ok().flatten().and_then(|v| marker_of(&v)).ok_or_else(bad)?;
    if marker.database != Some(log.database) || marker.generation != log.generation || marker.checkpoint != log.checkpoint {
        return Err(bad());
    }
    let body_start = cursor.offset;
    let mut hash = Sha256::new();
    let empty = prefix_digest(&[]);
    let mut boundaries = vec![empty];
    let mut verified = Vec::new();
    let mut count = 0;
    loop {
        let start = cursor.offset;
        match cursor.next(files).map_err(io_err)? {
            Ok(Some(_)) => {
                let size = (cursor.offset - start) as usize;
                hash.update(&cursor.bytes[cursor.at - size..cursor.at]);
                count += 1;
                if count <= MAX_RECORD_PREFIXES || !log.backed_up_prefixes.is_empty() {
                    let prefix: PrefixDigest = hash.clone().finalize()[..16].try_into().expect("SHA256 prefix");
                    if count <= MAX_RECORD_PREFIXES { boundaries.push(prefix); }
                    if log.backed_up_prefixes.contains(&prefix) { verified.push(prefix); }
                }
            }
            Ok(None) if cursor.offset == log.end => break,
            _ => return Err(bad()),
        }
    }
    let covered_hash: [u8; 32] = hash.finalize().into();
    if count > MAX_RECORD_PREFIXES {
        boundaries.truncate(1);
        boundaries.push(covered_hash[..16].try_into().expect("SHA256 prefix"));
        boundaries.extend(verified);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    Ok(GenerationRecord { id, covered_len: cursor.offset - body_start, covered_hash, snapshot_hash: Some(snapshot_hash), prefixes: boundaries.into() })
}

fn marker_lambda(source: &str) -> Value {
    let syntax = crate::parse::parse_lambda(source, Mode::Q).expect("the marker parses");
    Value::Lambda(Arc::new(crate::value::Lambda { syntax, namespace: ".".into() }))
}

fn marker(generation: u64, database: DatabaseId, checkpoint: Option<CheckpointId>) -> Value {
    if let Some(ckpt) = checkpoint {
        return Value::List((vec![
            marker_lambda(LOG_MARKER),
            Value::Long(generation as i64),
            Value::Guid(database),
            Value::Guid(ckpt),
        ]).into());
    }
    Value::List((vec![marker_lambda(MARKER), Value::Long(generation as i64), Value::Guid(database)]).into())
}

#[derive(Clone, Debug)]
struct ParsedMarker {
    generation: u64,
    database: Option<DatabaseId>,
    checkpoint: Option<CheckpointId>,
    lineage: Option<DecodedLineage>,
}

fn checkpoint_fields(items: &[Value]) -> Option<ParsedMarker> {
    let [
        Value::Lambda(f),
        Value::Long(n),
        Value::Guid(db),
        Value::Guid(ckpt),
    ] = items
    else {
        return None;
    };
    if f.syntax.source != CHECKPOINT_MARKER {
        return None;
    }
    Some(ParsedMarker {
        generation: u64::try_from(*n).ok()?,
        database: Some(*db),
        checkpoint: Some(*ckpt),
        lineage: None,
    })
}

/// The generation a marker record names, its database GUID, and optional
/// checkpoint ID and ancestor lineage.
fn marker_of(record: &Value) -> Option<ParsedMarker> {
    let Value::List(items) = record else { return None };
    match &items[..] {
        [head @ .., Value::Vector(Column::Bytes(raw))] => {
            let mut fields = checkpoint_fields(head)?;
            fields.lineage = Some(DecodedLineage::from_bytes(raw, fields.generation)?);
            Some(fields)
        }
        [Value::Lambda(f), Value::Long(n), Value::Guid(db), Value::Guid(ckpt)]
            if f.syntax.source == LOG_MARKER =>
        {
            let generation = u64::try_from(*n).ok()?;
            Some(ParsedMarker { generation, database: Some(*db), checkpoint: Some(*ckpt), lineage: None })
        }
        [Value::Lambda(f), Value::Long(n), Value::Guid(db)]
            if f.syntax.source == MARKER =>
        {
            let generation = u64::try_from(*n).ok()?;
            Some(ParsedMarker { generation, database: Some(*db), checkpoint: None, lineage: None })
        }
        [Value::Lambda(f), Value::Long(n)]
            if f.syntax.source == UNNAMED_MARKER =>
        {
            let generation = u64::try_from(*n).ok()?;
            Some(ParsedMarker { generation, database: None, checkpoint: None, lineage: None })
        }
        _ => None,
    }
}

/// A log holding only the marker of `generation` for `database`.
fn fresh_log(generation: u64, database: DatabaseId, checkpoint: Option<CheckpointId>) -> Vec<u8> {
    let mut bytes = HEADER.to_vec();
    codec::encode(&marker(generation, database, checkpoint), &mut bytes).expect("a marker encodes");
    bytes
}

/// Where the checkpoint of the log at `path` lives.
pub fn checkpoint_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".checkpoint");
    path.with_file_name(name)
}

/// Stable companion lock file for the log family at `path`. Never replaced
/// during checkpoints or rotations.
fn lock_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".lock");
    path.with_file_name(name)
}

/// Companion append-only ledger recording verified backup-point prefix digests
/// for the current generation so backups taken before a restart stay
/// refreshable after a large generation checkpoints.
fn backup_points_path(path: &Path) -> PathBuf {
    let mut name = OsString::from(".");
    name.push(path.file_name().unwrap_or_default());
    name.push(".backups");
    path.with_file_name(name)
}

/// Encode one fixed-size backup-point ledger record with a truncated, unkeyed
/// SHA-256 integrity checksum to detect torn or corrupted entries.
fn encode_backup_point(
    database: DatabaseId,
    generation: u64,
    checkpoint: Option<CheckpointId>,
    digest: PrefixDigest,
) -> [u8; BACKUP_LEDGER_RECORD_LEN] {
    let mut rec = [0u8; BACKUP_LEDGER_RECORD_LEN];
    rec[0..8].copy_from_slice(BACKUP_LEDGER_MAGIC);
    rec[8..24].copy_from_slice(&database);
    rec[24..32].copy_from_slice(&generation.to_le_bytes());
    if let Some(ckpt) = checkpoint {
        rec[32] = 1;
        rec[33..49].copy_from_slice(&ckpt);
    }
    rec[49..65].copy_from_slice(&digest);
    let checksum = prefix_digest(&rec[0..65]);
    rec[65..81].copy_from_slice(&checksum);
    rec
}

fn decode_backup_point(rec: &[u8]) -> Option<(DatabaseId, u64, Option<CheckpointId>, PrefixDigest)> {
    if rec.len() != BACKUP_LEDGER_RECORD_LEN || &rec[0..8] != BACKUP_LEDGER_MAGIC {
        return None;
    }
    if prefix_digest(&rec[0..65]) != rec[65..81] {
        return None;
    }
    let database: DatabaseId = rec[8..24].try_into().ok()?;
    let generation = u64::from_le_bytes(rec[24..32].try_into().ok()?);
    let checkpoint = match rec[32] {
        0 => None,
        1 => Some(rec[33..49].try_into().ok()?),
        _ => return None,
    };
    let digest: PrefixDigest = rec[49..65].try_into().ok()?;
    Some((database, generation, checkpoint, digest))
}

/// Whether `bytes` demonstrably came from a KrustDB backup-point ledger rather
/// than an unrelated file sharing the same hidden path.
fn is_owned_backup_ledger(bytes: &[u8]) -> bool {
    if bytes.len() >= BACKUP_LEDGER_RECORD_LEN {
        decode_backup_point(&bytes[..BACKUP_LEDGER_RECORD_LEN]).is_some()
    } else {
        bytes.starts_with(BACKUP_LEDGER_MAGIC)
    }
}

/// Fill through short positional reads. EOF leaves the partial final record visible.
fn fill_at(files: &mut dyn fs::FileSystem, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let end = (filled + 64 * 1024).min(buf.len());
        let n = files.read_at(fd, offset + filled as u64, &mut buf[filled..end])?;
        if n == 0 { break; }
        filled += n;
    }
    Ok(filled)
}

fn owned_ledger_fd(files: &mut dyn fs::FileSystem, fd: Fd) -> io::Result<bool> {
    let mut buf = [0; BACKUP_LEDGER_RECORD_LEN];
    let len = fill_at(files, fd, 0, &mut buf)?;
    Ok(is_owned_backup_ledger(&buf[..len]))
}

fn owned_ledger_path(files: &mut dyn fs::FileSystem, path: &Path) -> io::Result<bool> {
    let fd = files.open(path, OpenMode::Read)?;
    let owned = owned_ledger_fd(files, fd);
    let closed = files.close(fd);
    owned.and_then(|v| closed.map(|()| v))
}

fn remove_owned_backup_ledger(files: &mut dyn fs::FileSystem, log_path: &Path) {
    let path = backup_points_path(log_path);
    if files.stat(&path).is_ok_and(|m| m.kind == fs::FileKind::File)
        && owned_ledger_path(files, &path).unwrap_or(false)
    {
        let _ = files.remove(&path);
    }
}

fn load_backup_points(
    files: &mut dyn fs::FileSystem,
    log_path: &Path,
    database: DatabaseId,
    generation: u64,
    checkpoint: Option<CheckpointId>,
) -> io::Result<HashSet<PrefixDigest>> {
    let path = backup_points_path(log_path);
    match files.stat(&path) {
        Ok(meta) if meta.kind == fs::FileKind::File => {}
        Ok(_) => return Ok(HashSet::new()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(e) => return Err(e),
    }
    let fd = files.open(&path, OpenMode::Read)?;
    let mut prefixes = HashSet::new();
    let mut valid = 0u64;
    let mut torn = false;
    let scan = (|| -> io::Result<bool> {
        if !owned_ledger_fd(files, fd)? { return Ok(false); }
        let mut buf = [0; BACKUP_LEDGER_RECORD_LEN * 256];
        loop {
            let n = fill_at(files, fd, valid, &mut buf)?;
            for chunk in buf[..n].as_chunks::<BACKUP_LEDGER_RECORD_LEN>().0 {
                let Some((db, rec_gen, ckpt, digest)) = decode_backup_point(chunk) else {
                    torn = true;
                    return Ok(true);
                };
                valid += BACKUP_LEDGER_RECORD_LEN as u64;
                if db == database && rec_gen == generation && ckpt == checkpoint { prefixes.insert(digest); }
            }
            if n < buf.len() {
                torn = !n.is_multiple_of(BACKUP_LEDGER_RECORD_LEN);
                return Ok(true);
            }
        }
    })();
    let closed = files.close(fd);
    let owned = scan?;
    closed?;
    if owned && prefixes.is_empty() {
        files.remove(&path)?;
    } else if owned && torn {
        let fd = files.open(&path, OpenMode::ReadWrite)?;
        let repaired = files.truncate(fd, valid).and_then(|()| files.sync_file(fd));
        let closed = files.close(fd);
        repaired?;
        closed?;
    }
    Ok(prefixes)
}

fn append_backup_point(
    files: &mut dyn fs::FileSystem,
    log_path: &Path,
    live_dir: &Path,
    database: DatabaseId,
    generation: u64,
    checkpoint: Option<CheckpointId>,
    digest: PrefixDigest,
) -> io::Result<()> {
    let path = backup_points_path(log_path);
    let existed = match files.stat(&path) {
        Ok(meta) => {
            if meta.kind != fs::FileKind::File {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "backup ledger path holds unrelated data"));
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e),
    };
    let fd = files.open(&path, if existed { OpenMode::ReadWrite } else { OpenMode::CreateNew })?;
    let rec = encode_backup_point(database, generation, checkpoint, digest);
    let mut rollback_len = None;
    let res = (|| -> io::Result<()> {
        let start_len = if existed {
            if !owned_ledger_fd(files, fd)? {
                return Err(io::Error::new(io::ErrorKind::AlreadyExists, "backup ledger path holds unrelated data"));
            }
            fs::descriptor_len(files, fd)?
        } else { 0 };
        let aligned_len = start_len - (start_len % BACKUP_LEDGER_RECORD_LEN as u64);
        rollback_len = Some(aligned_len);
        if aligned_len < start_len {
            files.truncate(fd, aligned_len)?;
        }
        fs::write_all(files, fd, &rec)?;
        files.sync_file(fd)
    })();
    if res.is_err() && let Some(len) = rollback_len {
        let _ = files.truncate(fd, len);
    }
    let closed = files.close(fd);
    if !existed && res.is_err() { let _ = files.remove(&path); }
    res?;
    closed?;
    // A previous attempt may have synced the record but failed its directory sync.
    files.sync_dir(live_dir)
}

/// Keep the data inode locked too: different hard links have different
/// companion paths. On rotation the original inode stays locked until its
/// replacement has been opened and locked.
fn open_locked_data(files: &mut dyn fs::FileSystem, path: &Path) -> Result<Fd, QError> {
    let fd = files.open(path, OpenMode::ReadWrite).map_err(|e| log_error(path, format!("log: {e}")))?;
    if let Err(e) = files.try_lock(fd) {
        let _ = files.close(fd);
        return Err(log_error(path, if e.kind() == io::ErrorKind::WouldBlock {
            "log: already open by another writer".into()
        } else { format!("log: {e}") }));
    }
    Ok(fd)
}

fn lock_existing_data(files: &mut dyn fs::FileSystem, path: &Path) -> Result<Option<Fd>, QError> {
    files.validate_log_path(path).map_err(|e| log_error(path, format!("log: {e}")))?;
    match files.stat(path) {
        Ok(_) => open_locked_data(files, path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(log_error(path, format!("log: {e}"))),
    }
}

/// How a log's bytes stop being records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogDamage {
    /// The last record ends past the end of the file: a write that did not
    /// finish.
    Incomplete { offset: u64 },
    /// Bytes that are not a record, followed or not by more.
    Corrupt { offset: u64 },
}

/// What a log holds, read without replaying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogInspection {
    /// Complete records, not counting a generation marker.
    pub records: u64,
    /// The end of the last complete record: where a repair truncates.
    pub valid_end: u64,
    pub len: u64,
    /// The log's generation: 0 before the first checkpoint.
    pub generation: u64,
    /// The database the log's marker names; `None` for logs written before
    /// markers named one.
    pub database: Option<[u8; 16]>,
    pub damage: Option<LogDamage>,
}

struct DetailedInspection {
    info: LogInspection,
    body_start: usize,
    checkpoint: Option<CheckpointId>,
    lineage: Option<DecodedLineage>,
}

impl DetailedInspection {
    fn history(&self) -> Option<&[GenerationRecord]> {
        self.lineage.as_ref().map(|l| l.records.as_slice())
    }

    fn matches_source_marker(&self, bytes: &[u8]) -> bool {
        /*
         * The current header fixes the version, byte length and record count.
         * Compare the remaining bytes with the writer's exact encoding instead
         * of constructing a second copy of the history.
         */
        if bytes.len() > CHECKPOINT_BLOCK
            && let (Some(database), Some(id), Some(history)) =
                (self.info.database, self.checkpoint, self.history())
            && let Ok(header) = checkpoint_header(self.info.generation, database, id, history)
            && let Some(mut rest) = bytes.strip_prefix(header.as_slice())
        {
            let compared = write_lineage(history, |block| {
                rest = rest.strip_prefix(block).ok_or(io::ErrorKind::InvalidData)?;
                Ok(())
            });
            return compared.is_ok() && rest.is_empty();
        }

        // Older markers and alternate IPC encodings require semantic comparison.
        has_log_header(bytes)
            && codec::decode(&bytes[8..], true)
                .ok()
                .filter(|(_, n)| *n + 8 == bytes.len())
                .and_then(|(v, _)| marker_of(&v))
                .is_some_and(|m| {
                    m.database == self.info.database
                        && m.generation == self.info.generation
                        && m.checkpoint == self.checkpoint
                        && m.lineage.as_ref().map(|l| l.records.as_slice()) == self.history()
                })
    }
}

/// The record at `offset`, or how the bytes there are damaged.
///
/// Damage that reads as an unfinished record is only an incomplete final
/// record if nothing after it is: a write cut short leaves no records
/// behind it, but a damaged length or type inside the log does. If whole
/// records run from some later offset to the end of the file, the damage
/// is corruption, which must not be cut off as if it were a torn write.
fn record_at(bytes: &[u8], offset: usize) -> Result<(Value, usize), LogDamage> {
    match codec::decode(&bytes[offset..], true) {
        Ok(found) => Ok(found),
        Err(codec::DecodeError::Truncated) if !records_follow(bytes, offset + 1) => Err(LogDamage::Incomplete { offset: offset as u64 }),
        Err(_) => Err(LogDamage::Corrupt { offset: offset as u64 }),
    }
}

/// Whether, from some offset at or after `from`, whole records run exactly
/// to the end of `bytes`.
fn records_follow(bytes: &[u8], from: usize) -> bool {
    /*
     * Every complete suffix has a last record. Testing candidates against the
     * end directly avoids decoding the same chain of records for each start.
     */
    let mut terminator_seen = false;
    (from..bytes.len()).rev().any(|start| {
        let suffix = &bytes[start..];
        /*
         * An IPC symbol atom requires a trailing NUL. Avoid rescanning an
         * unterminated tail on every candidate. Keep full decode otherwise.
         */
        if suffix[0] == 0xf5 && !terminator_seen { return false; }
        terminator_seen |= suffix[0] == 0;
        matches!(codec::decode(suffix, true), Ok((_, used)) if used == suffix.len())
    })
}

fn has_log_header(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && bytes[..3] == HEADER[..3]
}

/// Read a log's records without replaying them, including marker lineage.
fn inspect_detailed(bytes: &[u8]) -> DetailedInspection {
    let mut offset = 8;
    let mut body_start = 8;
    let mut records = 0;
    let mut generation = 0;
    let mut database = None;
    let mut checkpoint = None;
    let mut lineage = None;
    let mut damage = None;
    while offset < bytes.len() {
        match record_at(bytes, offset) {
            Ok((record, used)) => {
                if offset == 8 && let Some(parsed) = marker_of(&record) {
                    generation = parsed.generation;
                    database = parsed.database;
                    checkpoint = parsed.checkpoint;
                    lineage = parsed.lineage;
                    body_start = offset + used;
                } else {
                    records += 1;
                }
                offset += used;
            }
            Err(found) => {
                damage = Some(found);
                break;
            }
        }
    }
    DetailedInspection {
        info: LogInspection { records, valid_end: offset as u64, len: bytes.len() as u64, generation, database, damage },
        body_start,
        checkpoint,
        lineage,
    }
}

/// A q log has self-delimiting values. Keep unread bytes across records and
/// grow the window only when the current record spans multiple reads.
struct LogCursor {
    fd: Fd,
    end: u64,
    next_read: u64,
    offset: u64,
    bytes: Vec<u8>,
    at: usize,
}

impl LogCursor {
    fn new(fd: Fd, offset: u64, end: u64) -> Self {
        Self {
            fd,
            end,
            next_read: offset,
            offset,
            bytes: Vec::new(),
            at: 0,
        }
    }

    fn next(
        &mut self,
        files: &mut dyn fs::FileSystem,
    ) -> io::Result<Result<Option<Value>, LogDamage>> {
        self.next_at_depth(files, 0)
    }

    fn next_at_depth(&mut self, files: &mut dyn fs::FileSystem, depth: usize) -> io::Result<Result<Option<Value>, LogDamage>> {
        const CHUNK: usize = 64 * 1024;
        loop {
            if self.at < self.bytes.len() {
                match codec::decode_at(&self.bytes[self.at..], true, depth) {
                    Ok((value, used)) => {
                        self.at += used;
                        self.offset += used as u64;
                        return Ok(Ok(Some(value)));
                    }
                    Err(codec::DecodeError::Truncated) if self.next_read < self.end => {}
                    Err(codec::DecodeError::Truncated)
                        if depth != 0 || !records_follow(&self.bytes, self.at + 1) =>
                    {
                        return Ok(Err(LogDamage::Incomplete {
                            offset: self.offset,
                        }));
                    }
                    Err(_) => {
                        return Ok(Err(LogDamage::Corrupt {
                            offset: self.offset,
                        }));
                    }
                }
            } else if self.next_read == self.end {
                return Ok(Ok(None));
            }
            self.bytes.drain(..self.at);
            self.at = 0;
            let old = self.bytes.len();
            let remaining = self.end - self.next_read;
            let wanted = remaining.min(old.max(CHUNK) as u64) as usize;
            // The final fill cannot use spare capacity from another doubling.
            if wanted as u64 == remaining {
                self.bytes.try_reserve_exact(wanted)
            } else {
                self.bytes.try_reserve(wanted)
            }
            .map_err(io::Error::other)?;
            self.bytes.resize(old + wanted, 0);
            let mut fill = old;
            while fill < self.bytes.len() {
                let end = (fill + CHUNK).min(self.bytes.len());
                let n = files.read_at(self.fd, self.next_read, &mut self.bytes[fill..end])?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.next_read += n as u64;
                fill += n;
            }
        }
    }
}

fn inspect_fd_detailed(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
) -> Result<DetailedInspection, QError> {
    let len = fs::descriptor_len(files, fd).map_err(|e| QError::os(&e).in_frame(path.display().to_string()))?;
    inspect_fd_until(files, fd, path, len, None)
}

#[derive(Default)]
struct JournalHashes {
    marker: Sha256,
    body: Sha256,
}

fn inspect_fd_until(files: &mut dyn fs::FileSystem, fd: Fd, path: &Path, len: u64,
    mut hashes: Option<&mut JournalHashes>) -> Result<DetailedInspection, QError> {
    let io_err = |e: io::Error| QError::os(&e).in_frame(path.display().to_string());
    let header = read_fd_prefix(files, fd, 8).map_err(io_err)?;
    if let Some(h) = hashes.as_deref_mut() { h.marker.update(&header); }
    if !has_log_header(&header) {
        return Err(log_error(path, "log: invalid header".into()));
    }
    let mut cursor = LogCursor::new(fd, 8, len);
    let mut info = LogInspection {
        records: 0,
        valid_end: 8,
        len,
        generation: 0,
        database: None,
        damage: None,
    };
    let mut body_start = 8;
    let mut checkpoint = None;
    let mut lineage = None;
    loop {
        match cursor.next(files).map_err(io_err)? {
            Ok(Some(v)) => {
                if info.valid_end == 8
                    && let Some(m) = marker_of(&v)
                {
                    info.generation = m.generation;
                    info.database = m.database;
                    checkpoint = m.checkpoint;
                    lineage = m.lineage;
                    body_start = usize::try_from(cursor.offset)
                        .map_err(|_| log_error(path, "log: marker too large".into()))?;
                } else {
                    info.records += 1;
                }
                if let Some(h) = hashes.as_deref_mut() {
                    let bytes = (cursor.offset - info.valid_end) as usize;
                    let raw = &cursor.bytes[cursor.at - bytes..cursor.at];
                    if info.records == 0 { h.marker.update(raw); } else { h.body.update(raw); }
                }
                info.valid_end = cursor.offset;
            }
            Ok(None) => break,
            Err(damage) => {
                info.damage = Some(damage);
                break;
            }
        }
    }
    Ok(DetailedInspection {
        info,
        body_start,
        checkpoint,
        lineage,
    })
}

fn inspect_fd(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
) -> Result<LogInspection, QError> {
    Ok(inspect_fd_detailed(files, fd, path)?.info)
}

fn read_fd_prefix(files: &mut dyn fs::FileSystem, fd: Fd, len: u64) -> io::Result<Vec<u8>> {
    let target = usize::try_from(len).unwrap_or(usize::MAX);
    let mut out = Vec::new();
    while out.len() < target {
        let start = out.len();
        let wanted = (target - start).min(start.max(CHECKPOINT_BLOCK));
        out.try_reserve_exact(wanted).map_err(io::Error::other)?;
        out.resize(start + wanted, 0);
        let n = fill_at(files, fd, start as u64, &mut out[start..])?;
        if n < wanted {
            out.truncate(start + n);
            break;
        }
    }
    Ok(out)
}

/// When an appended record is synced to the disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogSync {
    /// Written before the reply; a crash can lose recent records (q `-l`).
    Buffered,
    /// Synced before the reply (q `-L`).
    Durable,
}

/// What opening a log found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogReport {
    /// Log records replayed after the checkpoint.
    pub records: u64,
    /// Bytes of an incomplete final record that were cut off.
    pub truncated_bytes: u64,
    /// The log generation now open: 0 before the first checkpoint.
    pub generation: u64,
    /// Records the checkpoint replayed (one commit record, when present).
    pub checkpoint_records: u64,
    /// The log was a generation the checkpoint already covers, left by a
    /// checkpoint interrupted before it replaced the log; it was replaced.
    pub rotated: bool,
}

pub(super) struct Log {
    path: PathBuf,
    pub(super) fd: Fd,
    pub(super) lock_fd: Fd,
    sync: LogSync,
    /// The end of the last complete record.
    end: u64,
    /// The namespace replay will be in after the last record.
    namespace: String,
    /// The generation of the log file: checkpoints so far.
    generation: u64,
    /// A write failed and the tail could not be restored. No further
    /// changes are accepted until the process restarts.
    failed: bool,
    /// The database's identity, named by every marker written for it.
    database: DatabaseId,
    /// The checkpoint ID paired with this generation (`Some` for generation >= 1).
    checkpoint: Option<CheckpointId>,
    /// Ancestor checkpoint records for generations `1..=generation`.
    lineage: Vec<GenerationRecord>,
    /// Prefix digests of backups taken during the current generation, retained
    /// so backups remain verifiable even after a very large generation checkpoints.
    backed_up_prefixes: HashSet<PrefixDigest>,
}

/// How to undo one change made by a logged request.
pub(super) enum Undo {
    /// Restore the previous variable, view, and birth order of a name.
    Binding { key: String, global: Option<Value>, view: Option<Box<View>>, born: Option<u64>, upsert: Option<Box<Value>> },
    /// Cut an appended table back to its earlier row count.
    Rows { key: String, rows: usize, attrs: Vec<crate::Attr> },
    /// Restore the opened roots and published generation.
    Catalog { roots: Vec<PathBuf>, published: Option<Arc<Catalog>> },
}

/// Snapshot of database state modified during log replay, so a rejected or
/// failing `open_log` leaves the caller's instance untouched.
pub(super) struct DatabaseSnapshot {
    utc_offset: Option<i32>,
    client_timeout: i32,
    client_error_mode: i32,
    week_start: i32,
    http_size: [i32; 2],
    environment: std::collections::BTreeMap<OsString, OsString>,
    timer_ms: i32,
    timer_due: std::time::Duration,
    named_enum_used: bool,
    random: crate::ops::order::RandomState,
    globals: HashMap<String, Value>,
    views: BTreeMap<String, View>,
    changes: u64,
    binding_revs: super::BindingRevisions,
    roots: Vec<PathBuf>,
    published: Option<Arc<Catalog>>,
    born: BTreeMap<String, u64>,
    births: u64,
    master_key: Option<crate::encoded::Key>,
}

fn log_error(path: &Path, text: String) -> QError {
    QError::with_text(ErrorKind::Os, text).in_frame(path.display().to_string())
}

/// Bind, or append, a value after a function restores its enumerations.
const SET_RESTORED: &str = "{[k;f;v] k set f v}";
const INSERT_RESTORED: &str = "{[k;f;v] k insert f v}";

/// Collect all enumeration domain names referenced anywhere inside `value`.
fn collect_domains(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::Enum(domain, _) | Value::Vector(Column::Enums(domain, _)) => {
            out.insert(domain.name.name_key().into_owned());
        }
        Value::List(items) => {
            for item in items {
                collect_domains(item, out);
            }
        }
        Value::Table(table) => {
            for (_, items) in table.columns() {
                collect_domains(&Value::column(items.clone()), out);
            }
        }
        Value::Dict(dict) => {
            collect_domains(dict.keys(), out);
            collect_domains(dict.values(), out);
        }
        _ => {}
    }
}

/// A q function rebuilding each enumerated value from its recorded ordinals.
fn restorer(value: &Value) -> Result<Option<String>, ()> {
    fn name(s: &str) -> Result<&str, ()> {
        let mut chars = s.chars();
        let ok = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '.')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        if ok { Ok(s) } else { Err(()) }
    }
    let enumerate = |domain: &crate::value::Domain, attr: crate::Attr| {
        let domain_name = domain.name.as_utf8().ok_or(())?;
        let prefix = if attr == crate::Attr::None { String::new() } else { format!("`{}#", attr.letter()) };
        Ok(format!("{{{prefix}`{}!x}}", name(domain_name)?))
    };
    match value {
        Value::Enum(domain, _) => enumerate(domain, crate::Attr::None).map(Some),
        Value::Vector(Column::Enums(domain, items)) => enumerate(domain, items.attr()).map(Some),
        Value::List(items) => {
            let mut body = "x".to_owned();
            for (i, item) in items.iter().enumerate() {
                if let Some(f) = restorer(item)? {
                    body = format!("@[{body};{i};{f}]");
                }
            }
            Ok((body != "x").then(|| format!("{{{body}}}")))
        }
        Value::Table(table) => {
            let mut body = "x".to_owned();
            for (column, items) in table.columns() {
                if let Some(f) = restorer(&Value::column(items.clone()))? {
                    body = format!("@[{body};`{};{f}]", name(column)?);
                }
            }
            Ok((body != "x").then(|| format!("{{{body}}}")))
        }
        Value::Dict(dict) => {
            let (keys, values) = (restorer(dict.keys())?, restorer(dict.values())?);
            if keys.is_none() && values.is_none() {
                return Ok(None);
            }
            let keys = keys.map_or("key x".to_owned(), |f| format!("{f}[key x]"));
            let values = values.map_or("value x".to_owned(), |f| format!("{f}[value x]"));
            Ok(Some(format!("{{({keys})!{values}}}")))
        }
        _ => Ok(None),
    }
}

/// The ordinary q IPC encoding resolves enums to symbols, which loses
/// duplicate, unresolved and compound-key ordinals. Keep the integer backing
/// buffer in the log. The accompanying q lambda restores the named domain.
fn ordinal_payload(value: &Value) -> Option<Value> {
    Some(match value {
        Value::Enum(_, i) => Value::Int(*i),
        Value::Vector(Column::Enums(_, indices)) => Value::Vector(Column::Ints(indices.clone())),
        Value::List(items) => {
            let payload: crate::items::Items<_> = items.iter().map(ordinal_payload).collect::<Option<Vec<_>>>()?.into();
            Value::List(payload.with_attr(items.attr()))
        }
        Value::Dict(d) => Value::Dict(Arc::new(crate::value::Dict::new(ordinal_payload(d.keys())?, ordinal_payload(d.values())?).ok()?.with_attr(d.attr()))),
        Value::Table(t) => {
            let cols = t.columns().iter().map(|(name, col)| {
                let value = ordinal_payload(&Value::column(col.clone()))?;
                Some((name.clone(), Column::of_list(value)?))
            }).collect::<Option<Vec<_>>>()?;
            Value::Table(Arc::new(crate::Table::with_any_names(cols).ok()?.with_attr(t.attr())))
        }
        other => other.clone(),
    })
}

/// What replaying a log found.
struct Replayed {
    records: u64,
    /// The end of the last complete record.
    end: u64,
    namespace: String,
    generation: u64,
}

/// A checkpoint upgraded from the legacy format only knows the suffix of
/// generation transitions written since upgrade. Index by absolute generation.
fn transition(lineage: &[GenerationRecord], generation: u64, covered: u64) -> Option<&GenerationRecord> {
    let first = generation.checked_sub(lineage.len() as u64)?;
    lineage.get(usize::try_from(covered.checked_sub(first)?).ok()?)
}

/// Verify that a checkpoint file holds a valid header, positive generation,
/// zero damage, and an intact snapshot commit record (matching the v2
/// snapshot checksum when present).
fn validate_checkpoint_bytes(bytes: &[u8]) -> Result<DetailedInspection, &'static str> {
    if !has_log_header(bytes) {
        return Err("invalid header");
    }
    let insp = inspect_detailed(bytes);
    if insp.info.damage.is_some() || insp.info.valid_end != bytes.len() as u64 || insp.info.generation == 0 {
        return Err("damaged");
    }
    if insp.info.records == 0 {
        return Err("missing snapshot record");
    }
    if let Some(lineage) = insp.history() {
        if insp.info.records != 1 || lineage.is_empty() || lineage.last().map(|r| r.id) != insp.checkpoint {
            return Err("damaged");
        }
        let body = &bytes[insp.body_start..insp.info.valid_end as usize];
        if body.is_empty() {
            return Err("missing snapshot record");
        }
        if let Some(expected_hash) = lineage.last().and_then(|r| r.snapshot_hash)
            && sha256(body) != expected_hash
        {
            return Err("snapshot checksum mismatch");
        }
    }
    Ok(insp)
}

/// Verify the acknowledged prefix of an older generation before rotating it.
fn verify_covered_log_fd(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
    log_insp: &DetailedInspection,
    closed: &GenerationRecord,
) -> Result<(), QError> {
    let start = log_insp.body_start as u64;
    let end = log_insp.info.valid_end;
    let len = end - start;
    if len > closed.covered_len {
        return Err(log_error(
            path,
            "log: it contains writes not covered by its checkpoint".into(),
        ));
    }
    if len != 0 {
        let hash = transfer_range(files, fd, start, end, None).map_err(|e| QError::os(&e))?;
        let matched = if len == closed.covered_len {
            hash == closed.covered_hash
        } else {
            closed.prefixes.iter().any(|h| h[..] == hash[..16])
        };
        if !matched {
            return Err(log_error(
                path,
                "log: its checkpoint belongs to a different branch".into(),
            ));
        }
    }
    Ok(())
}

/// Hash an exact descriptor range, optionally copying it into an unpublished file.
fn transfer_range(files: &mut dyn fs::FileSystem, fd: Fd, mut at: u64, end: u64, dest: Option<Fd>) -> io::Result<[u8;32]> {
    let mut buffer = vec![0u8;64 * 1024];
    let mut hasher = Sha256::new();
    while at < end {
        let want = (end - at).min(buffer.len() as u64) as usize;
        let n = files.read_at(fd, at, &mut buffer[..want])?;
        if n == 0 { return Err(io::ErrorKind::UnexpectedEof.into()); }
        hasher.update(&buffer[..n]);
        if let Some(out) = dest { fs::write_all(files, out, &buffer[..n])?; }
        at += n as u64;
    }
    Ok(hasher.finalize().into())
}

struct BackupJournal {
    fd: Fd,
    start: u64,
    end: u64,
    marker_hash: [u8;32],
    body_hash: [u8;32],
}

impl BackupJournal {
    fn copy(&self, files: &mut dyn fs::FileSystem, out: Fd) -> io::Result<()> {
        if transfer_range(files, self.fd, 0, self.start, Some(out))? != self.marker_hash ||
            transfer_range(files, self.fd, self.start, self.end, Some(out))? != self.body_hash {
            return Err(io::Error::other("backup: source journal changed during transfer"));
        }
        Ok(())
    }
}

fn prefix_matches(files: &mut dyn fs::FileSystem, fd: Fd, expected: &[u8]) -> io::Result<bool> {
    let mut buffer = vec![0; expected.len().min(CHECKPOINT_BLOCK)];
    let mut matches = true;
    for (index, block) in expected.chunks(CHECKPOINT_BLOCK).enumerate() {
        let offset = (index * CHECKPOINT_BLOCK) as u64;
        let bytes = &mut buffer[..block.len()];
        if fill_at(files, fd, offset, bytes)? != block.len() {
            return Ok(false);
        }
        // A later read error still takes precedence over a mismatch.
        matches &= bytes == block;
    }
    Ok(matches)
}

struct BackupCheckpoint {
    fd: Fd,
    header: Vec<u8>,
    start: u64,
    end: u64,
    body_hash: [u8; 32],
}

impl BackupCheckpoint {
    /// The destination is locked and already passed lineage validation.
    /// Clone only an identical generation. Check both the source and the actual
    /// unpublished clone, so a change between inspection and cloning fails closed.
    fn publish(&self, files: &mut dyn fs::FileSystem, dir: DirFd, name: &OsStr,
        unchanged: bool) -> io::Result<()> {
        if unchanged && self.end - self.start >= CHECKPOINT_BLOCK as u64 {
            let old = files.open_in_dir_os(dir, name, OpenMode::Read)?;
            let result = (|| {
                let start = self.header.len() as u64;
                let end = start.checked_add(self.end - self.start).ok_or(io::ErrorKind::InvalidData)?;
                if fs::descriptor_len(files, old)? != end || !prefix_matches(files, old, &self.header)? {
                    return Ok(false);
                }
                fs::publish_clone(files, old, dir, name, |files, out| {
                    if fs::descriptor_len(files, out)? != end
                        || !prefix_matches(files, out, &self.header)?
                        || transfer_range(files, out, start, end, None)? != self.body_hash
                        || files.fd_identity(old)? != files.identity_in_dir_os(dir, name)?
                    {
                        return Err(io::Error::other("backup: destination checkpoint changed during transfer"));
                    }
                    if transfer_range(files, self.fd, self.start, self.end, None)? != self.body_hash {
                        return Err(io::Error::other("backup: source checkpoint changed during transfer"));
                    }
                    Ok(())
                })
            })();
            let closed = files.close(old);
            let cloned = result?;
            closed?;
            if cloned { return Ok(()); }
        }
        fs::publish_in_dir_using(files, dir, name, |files, out| self.copy(files, out))
    }

    fn copy(&self, files: &mut dyn fs::FileSystem, out: Fd) -> io::Result<()> {
        fs::write_all(files, out, &self.header)?;
        if transfer_range(files, self.fd, self.start, self.end, Some(out))? != self.body_hash {
            return Err(io::Error::other("backup: source checkpoint changed during transfer"));
        }
        Ok(())
    }
}

fn inspect_backup_checkpoint(files: &mut dyn fs::FileSystem, opened: io::Result<Fd>, path: &Path)
    -> Result<Option<(DetailedInspection, [u8; 32])>, QError> {
    let fd = match opened {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(QError::os(&e).in_frame(path.display().to_string())),
    };
    let found = checkpoint_metadata(files, fd, path);
    let closed = files.close(fd).map_err(|e| QError::os(&e));
    found.and_then(|value| closed.map(|()| Some(value)))
}

fn inspect_backup_journal(files: &mut dyn fs::FileSystem, opened: io::Result<Fd>, path: &Path)
    -> Result<Option<(DetailedInspection,[u8;32])>, QError> {
    let fd = match opened {
        Ok(fd) => fd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(QError::os(&e).in_frame(path.display().to_string())),
    };
    let result = (|| {
        let len = fs::descriptor_len(files, fd).map_err(|e| QError::os(&e).in_frame(path.display().to_string()))?;
        let mut hashes = JournalHashes::default();
        let d = inspect_fd_until(files,fd,path,len,Some(&mut hashes))?;
        if d.info.damage.is_some() { return Err(log_error(path,"backup: damaged backup log".into())); }
        Ok(Some((d,hashes.body.finalize().into())))
    })();
    let closed = files.close(fd).map_err(|e| QError::os(&e));
    result.and_then(|r| closed.map(|()| r))
}

/// Validate that a backup destination (if populated) holds an identical copy
/// or a verified ancestor of the source database, refusing shorter, longer or
/// divergent histories before anything in the destination is touched.
#[allow(clippy::too_many_arguments)]
fn verify_backup_target(
    files: &mut dyn fs::FileSystem,
    target_dir: &Path,
    target_checkpoint: &Path,
    target_log: &Path,
    src_database: DatabaseId,
    src_generation: u64,
    src_checkpoint_id: Option<CheckpointId>,
    src_lineage: &[GenerationRecord],
    src_checkpoint: Option<&BackupCheckpoint>,
    source: &BackupJournal,
    dest_checkpoint: Option<(DetailedInspection, [u8; 32])>,
    dest_log: Option<(DetailedInspection, [u8;32])>,
) -> Result<(), QError> {
    let refuse = |target: &Path, why: &str| {
        QError::with_text(ErrorKind::Domain, format!("backup: {why}")).in_frame(target.display().to_string())
    };
    let dest_ckpt = match dest_checkpoint {
        Some((d, digest)) => {
            if d.info.database != Some(src_database) {
                return Err(refuse(target_checkpoint, "it holds another database's log; back up into an empty directory"));
            }
            if d.info.generation > src_generation {
                return Err(refuse(target_checkpoint, "it holds a newer backup of this database"));
            }
            if let Some(d_lineage) = d.history() {
                let first = d.info.generation.checked_sub(d_lineage.len() as u64);
                let matches = first.is_some_and(|first| !d_lineage.is_empty()
                    && d_lineage.last().map(|r| r.id) == d.checkpoint
                    && d_lineage.iter().enumerate().all(|(i, r)| {
                        transition(src_lineage, src_generation, first + i as u64) == Some(r)
                    }));
                if !matches {
                    return Err(refuse(target_checkpoint, "it holds a divergent backup history of this database"));
                }
            } else if d.info.generation == src_generation {
                // Legacy checkpoint without lineage: only accept identical checkpoint payload.
                let same_payload = src_checkpoint.is_some_and(|src| src.body_hash == digest);
                if !same_payload {
                    return Err(refuse(target_checkpoint, "it holds a divergent backup history of this database"));
                }
            } else {
                return Err(refuse(target_checkpoint, "it holds an unverifiable backup history of this database"));
            }
            Some(d)
        }
        None => None,
    };

    if let Some((d, hash)) = dest_log {
        if d.info.database != Some(src_database) {
            return Err(refuse(target_log, "it holds another database's log; back up into an empty directory"));
        }
        if d.info.damage.is_some() {
            return Err(refuse(target_log, "it holds a damaged backup log"));
        }
        if d.info.generation > 0 {
            let Some(ckpt) = &dest_ckpt else {
                return Err(refuse(target_log, "it holds a newer backup of this database"));
            };
            if d.info.generation > ckpt.info.generation {
                return Err(refuse(target_log, "it holds a damaged backup whose log is newer than its checkpoint"));
            }
            if d.info.generation == ckpt.info.generation
                && let (Some(a), Some(b)) = (d.checkpoint, ckpt.checkpoint)
                && a != b
            {
                return Err(refuse(target_log, "it holds a divergent backup history of this database"));
            }
        }
        if d.info.generation > src_generation {
            return Err(refuse(target_log, "it holds a newer backup of this database"));
        }
        let d_len = d.info.valid_end - d.body_start as u64;
        if d.info.generation == src_generation {
            if src_generation > 0
                && (d.checkpoint.is_some() || src_checkpoint_id.is_some())
                && d.checkpoint != src_checkpoint_id
            {
                return Err(refuse(target_log, "it holds a divergent backup history of this database"));
            }
            if d_len > source.end - source.start {
                return Err(refuse(target_log, "it holds a newer backup of this database"));
            }
            let prefix = if d_len == source.end - source.start { source.body_hash } else {
                transfer_range(files,source.fd,source.start,source.start + d_len,None).map_err(|e| QError::os(&e))?
            };
            if prefix != hash {
                return Err(refuse(target_log, "it holds a divergent backup history of this database"));
            }
        } else {
            let g_l = d.info.generation;
            let Some(closed) = transition(src_lineage, src_generation, g_l) else {
                return Err(refuse(target_dir, "it holds an unverifiable backup history of this database"));
            };
            if g_l > 0 && d.checkpoint != transition(src_lineage, src_generation, g_l - 1).map(|r| r.id) {
                return Err(refuse(target_log, "it holds a divergent backup history of this database"));
            }
            if d_len != 0 {
                if d_len > closed.covered_len {
                    return Err(refuse(target_log, "it holds a newer backup of this database"));
                }
                if d_len == closed.covered_len {
                    if hash != closed.covered_hash {
                        return Err(refuse(target_log, "it holds a divergent backup history of this database"));
                    }
                } else {
                    let digest: PrefixDigest = hash[..16].try_into().expect("SHA256 prefix");
                    if !closed.prefixes.contains(&digest) {
                        return Err(refuse(target_log, "it holds a divergent backup history of this database"));
                    }
                }
            }
        }
    }
    Ok(())
}

impl Database {
    pub(super) fn journal(&mut self, undo: Undo) {
        if let Some(journal) = &mut self.journal {
            journal.push(undo);
        }
    }

    pub(super) fn snapshot_state(&self) -> DatabaseSnapshot {
        DatabaseSnapshot {
            utc_offset: self.utc_offset,
            client_timeout: self.client_timeout,
            client_error_mode: self.client_error_mode,
            week_start: self.week_start,
            http_size: self.http_size,
            environment: self.environment.clone(),
            timer_ms: self.timer_ms,
            timer_due: self.timer_due,
            named_enum_used: self.named_enum_used,
            random: self.random,
            globals: self.globals.clone(),
            views: self.views.clone(),
            changes: self.changes,
            binding_revs: self.binding_revs.clone(),
            roots: self.roots.clone(),
            published: self.published.clone(),
            born: self.born.clone(),
            births: self.births,
            master_key: self.master_key.clone(),
        }
    }

    pub(super) fn restore_state(&mut self, snapshot: DatabaseSnapshot) {
        self.utc_offset = snapshot.utc_offset;
        self.client_timeout = snapshot.client_timeout;
        self.client_error_mode = snapshot.client_error_mode;
        self.week_start = snapshot.week_start;
        self.http_size = snapshot.http_size;
        self.environment = snapshot.environment;
        self.timer_ms = snapshot.timer_ms;
        self.timer_due = snapshot.timer_due;
        self.named_enum_used = snapshot.named_enum_used;
        self.random = snapshot.random;
        self.globals = snapshot.globals;
        self.views = snapshot.views;
        self.changes = snapshot.changes;
        self.binding_revs = snapshot.binding_revs;
        self.roots = snapshot.roots;
        self.published = snapshot.published;
        self.born = snapshot.born;
        self.births = snapshot.births;
        self.master_key = snapshot.master_key;
    }

    /// Open the log at `path`, creating it if missing, and replay it after
    /// its checkpoint, if one exists. Requests that change state are logged
    /// from then on.
    ///
    /// Acquires an exclusive writer lock on `.<log>.lock` before touching the
    /// database, validates headers and generation pairing before replaying,
    /// and rolls back all in-memory mutations if any step fails.
    pub fn open_log(&mut self, path: &Path, sync: LogSync) -> Result<LogReport, QError> {
        self.open_log_mode(path, sync, true)
    }

    /// Open a stopped database for maintenance. A missing source is an error.
    pub fn open_existing_log(&mut self, path: &Path, sync: LogSync) -> Result<LogReport, QError> {
        self.open_log_mode(path, sync, false)
    }

    fn open_log_mode(&mut self, path: &Path, sync: LogSync, create: bool) -> Result<LogReport, QError> {
        self.check_file_access()?;
        if self.log.is_some() {
            return Err(QError::with_text(ErrorKind::Domain, "log already open"));
        }
        let anchored = self.host.files().anchored_path(path).map_err(|e| log_error(path, format!("log: {e}")))?;
        let path = anchored.as_path();
        if !create { self.host.files().stat(path).map_err(|e| log_error(path, format!("log: {e}")))?; }
        let lp = lock_path(path);
        let lock_fd = {
            let files = self.host.files();
            let fd = files.open(&lp, OpenMode::ReadWrite).map_err(|e| log_error(path, format!("log: {e}")))?;
            match files.try_lock(fd) {
                Ok(()) => fd,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = files.close(fd);
                    return Err(log_error(path, "log: already open by another writer".into()));
                }
                Err(e) => {
                    let _ = files.close(fd);
                    return Err(log_error(path, format!("log: {e}")));
                }
            }
        };
        let parent_gc = self.staged_gc;
        self.staged_gc = Some(parent_gc.flatten());
        let snapshot = self.snapshot_state();
        let isolated_cwd = self.host.isolate_current_dir();
        let saved_cwd = if isolated_cwd { None } else { self.host.current_dir().ok() };
        // Local debugger edits apply to new requests only. Recovery replays committed history.
        let debugger = self.debugger.take();
        let result = lock_existing_data(self.host.files(), path).and_then(|mut data| {
            if !create && data.is_none() { return Err(log_error(path, "log: source disappeared".into())); }
            let opened = self.open_log_locked(path, sync, lock_fd, &mut data);
            if let Some(fd) = data { let _ = self.host.files().close(fd); }
            opened
        });
        self.debugger = debugger;
        let result = match result {
            Ok(report) => match self.host.commit_current_dir() {
                Ok(()) => Ok(report),
                Err(e) => {
                    if let Some(log) = self.log.take() {
                        let _ = self.host.files().close(log.fd);
                    }
                    Err(log_error(path, format!("log: {e}")))
                }
            },
            Err(err) => Err(err),
        };
        if result.is_err() {
            if isolated_cwd {
                self.host.rollback_current_dir();
            } else if let Some(dir) = saved_cwd {
                let _ = self.host.set_current_dir(&dir);
            }
            self.restore_state(snapshot);
            let _ = self.host.files().close(lock_fd);
        }
        self.finish_gc_settings(parent_gc, result.is_ok());
        result
    }

    fn open_log_locked(&mut self, path: &Path, sync: LogSync, lock_fd: Fd, existing_fd: &mut Option<Fd>) -> Result<LogReport, QError> {
        let mut report = LogReport::default();
        let checkpoint = checkpoint_path(path);
        let existing_insp = existing_fd.map(|fd| inspect_fd_detailed(self.host.files(),fd,path)).transpose()?;
        if let Some(LogDamage::Corrupt {offset}) = existing_insp.as_ref().and_then(|i|i.info.damage.as_ref()) {
            return Err(log_error(path, format!("log: corrupt record at offset {offset}")));
        }

        let ckpt_insp = match self.host.files().open(&checkpoint, OpenMode::Read) {
            Ok(fd) => {
                let found = self.restore_checkpoint_pair(path, &checkpoint, fd, *existing_fd, existing_insp.as_ref());
                let close = self.host.files().close(fd).map_err(|e| QError::os(&e));
                Some(found.and_then(|value| close.map(|()| value))?)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.check_generation_pair(path, None, *existing_fd, existing_insp.as_ref())?;
                None
            }
            Err(e) => return Err(QError::os(&e).in_frame(checkpoint.display().to_string())),
        };
        let checkpoint_id = ckpt_insp.as_ref().and_then(|c| c.info.database);
        let log_id = existing_insp.as_ref().and_then(|c| c.info.database);
        let ckpt_uuid = ckpt_insp.as_ref().and_then(|c| c.checkpoint);
        let mut ckpt_lineage = Vec::new();
        if let Some(checkpoint) = ckpt_insp {
            report.generation = checkpoint.info.generation;
            report.checkpoint_records = checkpoint.info.records;
            ckpt_lineage = checkpoint.lineage.map(|l| l.records).unwrap_or_default();
        }
        let database = match checkpoint_id.or(log_id) {
            Some(id) => id,
            None => new_random_id()?,
        };

        // Replay active log when it belongs to the current generation.
        let needs_rotation = existing_insp.as_ref().is_some_and(|l| l.info.generation < report.generation);
        let unnamed = existing_insp.as_ref().is_some_and(|_| !needs_rotation && log_id.is_none());
        let mut legacy_hash = unnamed.then(Sha256::new);
        let (replayed, bytes_len) = match (&existing_insp, needs_rotation) {
            (Some(inspection), false) => {
                let replayed = self.replay_fd(path, existing_fd.expect("locked generation"), inspection, legacy_hash.as_mut())?;
                (replayed, inspection.info.len)
            }
            _ => {
                let fresh = fresh_log(report.generation, database, ckpt_uuid);
                let len = fresh.len() as u64;
                (Replayed { records: 0, end: len, namespace: ".".into(), generation: report.generation }, len)
            }
        };

        /*
         * Replay succeeded; now persist any needed rotation, initial creation,
         * database-ID remarking or torn-tail truncation.
         */
        let files = self.host.files();
        let mut end = replayed.end;
        report.records = replayed.records;
        report.truncated_bytes = bytes_len - replayed.end;

        let backed_up_prefixes = if needs_rotation { HashSet::new() } else {
            load_backup_points(files, path, database, report.generation, ckpt_uuid)
                .map_err(|e| QError::os(&e).in_frame(backup_points_path(path).display().to_string()))?
        };
        /*
         * A previous process may have returned a directory-sync error after
         * renaming the checkpoint or journal. Make the visible pair durable
         * before rotating the journal or accepting writes to its inode.
         */
        if existing_insp.is_some() || report.generation > 0 {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
            files.sync_dir(parent).map_err(|e| log_error(path, format!("log: {e}")))?;
        }
        if let Some(inspection) = existing_insp {
            if needs_rotation {
                report.rotated = true;
                let fresh = fresh_log(report.generation, database, ckpt_uuid);
                fs::publish(files, path, &fresh).map_err(|e| log_error(path, format!("log: {e}")))?;
                end = fresh.len() as u64;
            } else if let Some(hash) = legacy_hash {
                let source = existing_fd.expect("locked legacy generation");
                let header = fresh_log(replayed.generation, database, ckpt_uuid);
                let start = inspection.body_start as u64;
                let expected: [u8;32] = hash.finalize().into();
                let mode = files.permissions(path).map_err(|e| QError::os(&e))?;
                fs::publish_using(files, path, mode, |files, out| {
                    fs::write_all(files, out, &header)?;
                    if transfer_range(files, source, start, replayed.end, Some(out))? != expected
                        || fs::descriptor_len(files, source)? != bytes_len {
                        return Err(io::Error::other("legacy journal changed during migration"));
                    }
                    Ok(())
                }).map_err(|e| log_error(path, format!("log: {e}")))?;
                end = header.len() as u64 + (replayed.end - start);
            }
        } else {
            let fresh = fresh_log(report.generation, database, ckpt_uuid);
            fs::publish(files, path, &fresh).map_err(|e| log_error(path, format!("log: {e}")))?;
            end = fresh.len() as u64;
        }

        let fd = if needs_rotation || unnamed || existing_fd.is_none() {
            open_locked_data(files, path)?
        } else {
            existing_fd.take().expect("existing locked log")
        };
        if !unnamed
            && report.truncated_bytes > 0
            && let Err(e) = files.truncate(fd, end).and_then(|()| files.sync_file(fd))
        {
            let _ = files.close(fd);
            return Err(QError::os(&e));
        }
        if needs_rotation { remove_owned_backup_ledger(files, path); }
        self.log = Some(Log {
            path: path.to_owned(),
            fd,
            lock_fd,
            sync,
            end,
            namespace: replayed.namespace,
            generation: report.generation,
            failed: false,
            database,
            checkpoint: ckpt_uuid,
            lineage: ckpt_lineage,
            backed_up_prefixes,
        });
        Ok(report)
    }

    fn check_generation_pair(&mut self, path: &Path, ckpt_insp: Option<&DetailedInspection>,
        existing_fd: Option<Fd>, existing_insp: Option<&DetailedInspection>) -> Result<(), QError> {
        let checkpoint_id = ckpt_insp.and_then(|c| c.info.database);
        let log_id = existing_insp.and_then(|l| l.info.database);
        if let (Some(a), Some(b)) = (checkpoint_id, log_id)
            && a != b
        {
            return Err(log_error(path, "log: its checkpoint belongs to a different database".into()));
        }
        let ckpt_gen = ckpt_insp.map_or(0, |c| c.info.generation);
        let ckpt_uuid = ckpt_insp.and_then(|c| c.checkpoint);

        if let Some(log_insp) = existing_insp {
            if log_insp.info.generation > ckpt_gen {
                return Err(log_error(path, format!(
                    "log: generation {} is newer than its checkpoint's ({}); the checkpoint is missing or older than the log",
                    log_insp.info.generation, ckpt_gen,
                )));
            }
            if log_insp.info.generation == ckpt_gen && ckpt_gen > 0 {
                if let (Some(a), Some(b)) = (ckpt_uuid, log_insp.checkpoint)
                    && a != b
                {
                    return Err(log_error(path, "log: its checkpoint belongs to a different branch".into()));
                }
            } else if log_insp.info.generation < ckpt_gen
                && let Some(lineage) = ckpt_insp.and_then(DetailedInspection::history)
            {
                let g_l = log_insp.info.generation;
                let Some(closed) = transition(lineage, ckpt_gen, g_l) else {
                    return Err(log_error(path, "log: its checkpoint belongs to a different branch".into()));
                };
                if g_l > 0
                    && transition(lineage, ckpt_gen, g_l - 1).map(|r| r.id) != log_insp.checkpoint
                {
                    return Err(log_error(path, "log: its checkpoint belongs to a different branch".into()));
                }
                verify_covered_log_fd(self.host.files(),existing_fd.expect("locked generation"),path,log_insp,closed)?;
            }
        }

        Ok(())
    }

    fn restore_checkpoint_pair(&mut self, path: &Path, checkpoint: &Path, fd: Fd,
        existing_fd: Option<Fd>, existing: Option<&DetailedInspection>) -> Result<DetailedInspection, QError> {
        let (inspection, body) = inspect_snapshot(self.host.files(), fd, checkpoint)?;
        self.check_generation_pair(path, Some(&inspection), existing_fd, existing)?;
        match body {
            SnapshotBody::Legacy(bytes) => {
                let replayed = self.replay(checkpoint, &bytes)?;
                if replayed.end != inspection.info.valid_end || replayed.records != inspection.info.records {
                    return Err(log_error(checkpoint, format!("checkpoint: damaged at offset {}", replayed.end)));
                }
            }
            SnapshotBody::Bindings { mut start, entries } => {
                let syntax = crate::parse::parse_lambda(APPLY, Mode::Q)?;
                let apply = Value::Lambda(Arc::new(crate::value::Lambda { syntax, namespace: ".".into() }));
                let mut session = Session::default();
                let mut bytes = Vec::new();
                for entry in entries {
                    let (mutation, next) = entry.read(self.host.files(), fd, start, checkpoint, &mut bytes)?;
                    let record = Value::List(vec![apply.clone(), Value::List(vec![mutation].into())].into());
                    self.replay_record(checkpoint, &mut session, start, record)?;
                    start = next;
                }
            }
        }
        Ok(inspection)
    }

    /// Replay every complete record, after a leading generation marker. A
    /// record that is not one stops replay with its offset, as does one that
    /// fails; the bytes are left as they are. An incomplete final record
    /// ends replay, and the caller cuts it off. The log is not open yet, so
    /// replayed requests are not logged again.
    fn replay(&mut self, path: &Path, bytes: &[u8]) -> Result<Replayed, QError> {
        let _scope = crate::sym::scope(crate::sym::Source::Replay);
        if !has_log_header(bytes) {
            return Err(log_error(path, "log: invalid header".into()));
        }
        let mut session = Session::default();
        let mut offset = 8;
        let (mut records, mut generation) = (0, 0);
        while offset < bytes.len() {
            let (record, used) = match record_at(bytes, offset) {
                Ok(found) => found,
                Err(LogDamage::Incomplete { .. }) => break,
                Err(LogDamage::Corrupt { offset }) => {
                    return Err(log_error(path, format!("log: corrupt record at offset {offset}")));
                }
            };
            if offset == 8 && let Some(parsed) = marker_of(&record) {
                generation = parsed.generation;
                offset += used;
                continue;
            }
            self.replay_record(path,&mut session,offset as u64,record)?;
            offset += used;
            records += 1;
        }
        Ok(Replayed { records, end: offset as u64, namespace: session.namespace, generation })
    }

    fn replay_fd(
        &mut self,
        path: &Path,
        fd: Fd,
        inspection: &DetailedInspection,
        mut body_hash: Option<&mut Sha256>,
    ) -> Result<Replayed, QError> {
        let mut session = Session::default();
        let _scope = crate::sym::scope(crate::sym::Source::Replay);
        let mut cursor =
            LogCursor::new(fd, inspection.body_start as u64, inspection.info.valid_end);
        let mut records = 0;
        loop {
            let offset = cursor.offset;
            match cursor.next(self.host.files()).map_err(|e| QError::os(&e))? {
                Ok(Some(record)) => {
                    if let Some(hash) = body_hash.as_deref_mut() {
                        let used = (cursor.offset - offset) as usize;
                        hash.update(&cursor.bytes[cursor.at - used..cursor.at]);
                    }
                    self.replay_record(path, &mut session, offset, record)?;
                    records += 1;
                }
                Ok(None) => break,
                Err(_) => {
                    return Err(log_error(
                        path,
                        format!("log: changed during replay at offset {offset}"),
                    ));
                }
            }
        }
        if records != inspection.info.records {
            return Err(log_error(path, "log: changed during replay".into()));
        }
        Ok(Replayed {
            end: cursor.offset,
            records,
            generation: inspection.info.generation,
            namespace: session.namespace,
        })
    }

    fn replay_record(
        &mut self,
        path: &Path,
        session: &mut Session,
        offset: u64,
        record: Value,
    ) -> Result<(), QError> {
        let result = match record {
            Value::Vector(Column::Chars(text)) => {
                let text = String::from_utf8_lossy(&text).into_owned();
                self.evaluate(session, &text)
            }
            Value::List(mut items) if !items.is_empty() => {
                let callable = match items.make_mut().remove(0) {
                    Value::Symbol(name) => self.evaluate(session, &name.to_string()),
                    callable => Ok(callable),
                };
                callable.and_then(|callable| self.apply(session, &callable, items.to_vec()))
            }
            _ => Err(QError::new(ErrorKind::Type)),
        };
        if let Err(error) = result {
            return Err(QError::with_text(
                error.kind(),
                format!("log: replay failed at offset {offset}: '{error}"),
            )
            .in_frame(path.display().to_string()));
        }
        Ok(())
    }

    /// Recreate a pending textual definition in its original parsing mode and
    /// namespace. Reading the view here could execute application code.
    fn pending_view_mutation(key: &str, view: &View) -> Option<Value> {
        let session = Session { namespace: view.namespace.clone(), mode: view.mode, ..Session::default() };
        let mut static_dependencies = Default::default();
        super::collect_dependencies(&view.node, &session, &mut static_dependencies);
        if view.cached.is_some() || view.dependencies != static_dependencies { return None; }
        let name = if view.namespace == "." { key } else {
            key.strip_prefix(&view.namespace)?.strip_prefix('.')?
        };
        let mode = if view.mode == Mode::K { "k)" } else { "q)" };
        let definition = format!("{mode}{name}::{}", view.source.as_ref()?);
        let text = |s: String| Value::Vector(Column::Chars(s.into_bytes().into()));
        let restore = marker_lambda("{[ns;src]system ns;value src}");
        Some(Value::List(vec![restore, text(format!("d {}", view.namespace)), text(definition)].into()))
    }

    /// Build a single checkpoint commit record that restores all globals with
    /// their exact values, enumerations and observable first-definition order.
    fn checkpoint_record(&mut self) -> Option<SnapshotRecord> {
        let mut keys: Vec<String> = self.globals.keys().chain(self.views.keys()).cloned().collect();
        keys.sort_by(|a, b| {
            let ba = self.born.get(a).copied().unwrap_or(u64::MAX);
            let bb = self.born.get(b).copied().unwrap_or(u64::MAX);
            ba.cmp(&bb).then_with(|| a.cmp(b))
        });
        let symbol = |s: &str| Value::Symbol(crate::sym::Sym::from_name_key(s));
        let lambda = |text: &str| {
            let syntax = crate::parse::parse_lambda(text, Mode::Q).ok()?;
            Some(Value::Lambda(Arc::new(crate::value::Lambda { syntax, namespace: ".".into() })))
        };
        let mut defined: HashSet<String> = HashSet::with_capacity(keys.len());
        let mut mutations = Vec::with_capacity(keys.len());
        let mut deferred = Vec::new();
        let mut restored_indices = Vec::new();

        for key in keys {
            if let Some(view) = self.views.get(&key) {
                mutations.push(Self::pending_view_mutation(&key, view)?);
                continue;
            }
            let value = self.globals.get(&key)?.clone();
            match restorer(&value).ok()? {
                None => {
                    mutations.push(Value::List((vec![symbol("set"), symbol(&key), value]).into()));
                    defined.insert(key);
                }
                Some(f) => {
                    let mut domains = HashSet::new();
                    collect_domains(&value, &mut domains);
                    let mutation = Value::List((vec![lambda(SET_RESTORED)?, symbol(&key), lambda(&f)?, value]).into());
                    if domains.iter().all(|d| defined.contains(d)) {
                        restored_indices.push(mutations.len());
                        mutations.push(mutation);
                        defined.insert(key);
                    } else {
                        /*
                         * Reserve the exact definition slot before later globals,
                         * then populate the enumerated value once its domain exists.
                         */
                        mutations.push(Value::List((vec![symbol("set"), symbol(&key), Value::Unit]).into()));
                        deferred.push(mutation);
                    }
                }
            }
        }
        for mutation in deferred {
            restored_indices.push(mutations.len());
            mutations.push(mutation);
        }
        // Preserve the on-disk general list [APPLY; mutations] byte for byte.
        let prefix = SnapshotRecord::prefix(mutations.len())?;
        let mut hash = Sha256::new();
        hash.update(&prefix);
        let mut bytes = Vec::new();
        let mut session = Session::default();
        for (i, mutation) in mutations.iter_mut().enumerate() {
            let restore = restored_indices.binary_search(&i).is_ok();
            if !restore && SnapshotRecord::stream_column_set(mutation, &mut bytes, |block| {
                hash.update(block);
                Ok(())
            }).ok()? { continue; }
            let original = mutation.clone();
            if restore {
                let Value::List(args) = mutation else { return None };
                let payload = args.make_mut().get_mut(3)?;
                *payload = ordinal_payload(payload)?;
            }
            bytes.clear();
            codec::encode_at(mutation, &mut bytes, 2, 3).ok()?;
            let (mut decoded, used) = codec::decode(&bytes, true).ok()?;
            if restore {
                let Value::List(args) = &mut decoded else { return None };
                let [_, _, function, payload] = args.make_mut().as_mut_slice() else { return None };
                let value = std::mem::replace(payload, Value::Unit);
                *payload = self.apply_value(&mut session, function, vec![value]).ok()?;
            }
            if used != bytes.len() || !decoded.identical(&original) { return None; }
            hash.update(&bytes);
        }
        Some(SnapshotRecord { prefix, mutations, digest: hash.finalize().into() })
    }

    fn checked_log_record(&mut self, record: Value, restored: &[usize], session: &mut Session) -> Option<Vec<u8>> {
        fn arguments(value: &mut Value, i: usize) -> Option<&mut [Value]> {
            let Value::List(parts) = value else { return None };
            let Value::List(mutations) = parts.make_mut().get_mut(1)? else { return None };
            let Value::List(items) = mutations.make_mut().get_mut(i)? else { return None };
            Some(items.make_mut().as_mut_slice())
        }
        let mut wire_record = record.clone();
        for &i in restored {
            let [_, _, _, value] = arguments(&mut wire_record, i)? else { return None };
            *value = ordinal_payload(value)?;
        }
        let mut bytes = Vec::new();
        codec::encode(&wire_record, &mut bytes).ok()?;
        let (mut decoded, used) = codec::decode(&bytes, true).ok()?;
        if used != bytes.len() { return None; }
        for &i in restored {
            let [_, _, f, value] = arguments(&mut decoded, i)? else { return None };
            let payload = std::mem::replace(value, Value::Unit);
            *value = self.apply_value(session, f, vec![payload]).ok()?;
        }
        decoded.identical(&record).then_some(bytes)
    }

    /// `\l` in a logged process: checkpoint. Every global goes into one
    /// exact commit record in `<log>.checkpoint`, after the marker of the
    /// next generation; then the log is replaced by that generation, empty.
    /// An opened catalog or a view whose state cannot be represented exactly
    /// causes the checkpoint to fail before publication.
    pub(super) fn checkpoint(&mut self) -> Result<Value, QError> {
        // As in q, `\l` alone means nothing without a log.
        let Some(log) = &self.log else { return Err(QError::new(ErrorKind::Nyi)) };
        if log.failed {
            return Err(log_error(&log.path, "log: an earlier write failed; restart to recover".into()));
        }
        let (path, generation, database) = (log.path.clone(), log.generation + 1, log.database);
        let old_lineage = log.lineage.clone();
        if !self.roots.is_empty() || self.globals.values().any(|v| matches!(v, Value::Disk(_))) {
            return Err(QError::with_text(ErrorKind::Nyi, "checkpoint: an opened database has no log form"));
        }
        let snapshot = self.checkpoint_record()
            .ok_or_else(|| QError::with_text(ErrorKind::Type, "checkpoint: a value has no exact log form"))?;
        let ckpt_id = new_random_id()?;
        let mut new_lineage = old_lineage;
        let log = self.log.as_ref().expect("checkpoint has an active log");
        new_lineage.push(seal_generation(self.host.files(), log, ckpt_id, snapshot.digest)?);

        let marker = checkpoint_header(generation, database, ckpt_id, &new_lineage)?;
        let target = checkpoint_path(&path);
        let files = self.host.files();
        let parent = fs::replace_using(files, &target, None, |files, fd| {
            fs::write_all(files, fd, &marker)?;
            write_lineage(&new_lineage, |chunk| fs::write_all(files, fd, chunk))?;
            snapshot.write(files, fd)
        }).map_err(|e| log_error(&target, format!("checkpoint: {e}")))?;
        /*
         * The rename is visible. Even when its durability is unknown, the
         * old journal cannot accept another acknowledged write.
         */
        if let Err(e) = files.sync_dir(parent) {
            self.log.as_mut().expect("logging").failed = true;
            return Err(log_error(&target, format!("checkpoint: {e}")));
        }
        /*
         * Records appended to the covered log now would be skipped on
         * restart: if it cannot be replaced, stop logging until a restart
         * finishes the replacement.
         */
        if let Err(error) = self.rotate_log(generation, ckpt_id, new_lineage) {
            self.log.as_mut().expect("logging").failed = true;
            return Err(error);
        }
        Ok(Value::Unit)
    }

    fn rotate_log(&mut self, generation: u64, checkpoint: CheckpointId, lineage: Vec<GenerationRecord>) -> Result<(), QError> {
        let log = self.log.as_ref().expect("logging");
        let (path, old, database) = (log.path.clone(), log.fd, log.database);
        let fresh = fresh_log(generation, database, Some(checkpoint));
        let files = self.host.files();
        fs::publish(files, &path, &fresh).map_err(|e| log_error(&path, format!("log: {e}")))?;
        let fd = open_locked_data(files, &path)?;
        let _ = files.close(old);
        remove_owned_backup_ledger(files, &path);
        let log = self.log.as_mut().expect("logging");
        log.fd = fd;
        log.end = fresh.len() as u64;
        log.generation = generation;
        log.namespace = ".".into();
        log.checkpoint = Some(checkpoint);
        log.lineage = lineage;
        log.backed_up_prefixes.clear();
        Ok(())
    }

    /// Verify the checkpoint of `log` without replay, recovery or a writer lock.
    /// Returns `None` for an absent checkpoint or an older one without lineage.
    /// The active journal and any unsealed backup points are excluded.
    pub fn inspect_lineage(&mut self, log: &Path) -> Result<Option<LineageUsage>, QError> {
        self.check_file_access()?;
        let path = checkpoint_path(log);
        let files = self.host.files();
        let opened = files.open(&path, OpenMode::Read);
        let Some((inspection, _)) = inspect_backup_checkpoint(files, opened, &path)? else {
            return Ok(None);
        };
        Ok(inspection.lineage.map(|history| history.usage(inspection.info.generation)))
    }

    /// Read the log at `path` without replaying it: its records, the end of
    /// the last complete one, and any damage after it.
    pub fn inspect_log(&mut self, path: &Path) -> Result<LogInspection, QError> {
        self.check_file_access()?;
        let files=self.host.files();
        let fd=files.open(path,OpenMode::Read).map_err(|e|QError::os(&e).in_frame(path.display().to_string()))?;
        let result=inspect_fd(files,fd,path);
        let close=files.close(fd).map_err(|e|QError::os(&e));
        result.and_then(|found|close.map(|()|found))
    }

    /// Cut a damaged log back to its last complete record, dropping the
    /// damage and everything after it. Returns what the log held before.
    /// Startup never does this by itself for damage other than an
    /// incomplete final record.
    pub fn repair_log(&mut self, path: &Path) -> Result<LogInspection, QError> {
        self.check_file_access()?;
        if self.log.as_ref().is_some_and(|log| log.path == path) {
            return Err(QError::with_text(ErrorKind::Domain, "log: cannot repair the open log"));
        }
        let lp = lock_path(path);
        let lock_fd = {
            let files = self.host.files();
            let fd = files.open(&lp, OpenMode::ReadWrite).map_err(|e| log_error(path, format!("log: {e}")))?;
            match files.try_lock(fd) {
                Ok(()) => fd,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = files.close(fd);
                    return Err(QError::with_text(ErrorKind::Domain, "log: cannot repair a log open by another writer"));
                }
                Err(e) => {
                    let _ = files.close(fd);
                    return Err(log_error(path, format!("log: {e}")));
                }
            }
        };
        let result = lock_existing_data(self.host.files(), path).and_then(|fd| {
            let fd = fd.ok_or_else(|| QError::os(&io::ErrorKind::NotFound.into()))?;
            let result = inspect_fd(self.host.files(),fd,path).and_then(|found| {
                if found.damage.is_some() {
                    let files = self.host.files();
                    files.truncate(fd, found.valid_end).and_then(|()| files.sync_file(fd))
                        .map_err(|e| log_error(path, format!("log: {e}")))?;
                }
                Ok(found)
            });
            let closed = self.host.files().close(fd).map_err(|e| log_error(path, format!("log: {e}")));
            result.and_then(|found| closed.map(|()| found))
        });
        let _ = self.host.files().close(lock_fd);
        result
    }

    /// Copy the open log's checkpoint and the log as acknowledged so far
    /// into `dir`, under the same names, so that opening the copy rebuilds
    /// this state. Returns the files written.
    ///
    /// The destination's canonical identity is established before creating
    /// directories or touching files, and held stable via an open directory
    /// handle where the backend supports it. A destination is refused before
    /// anything in it changes when it aliases the live log under any spelling,
    /// is held by another active writer, belongs to another database, or holds
    /// a newer or divergent history of this database.
    pub fn backup_log(&mut self, dir: &Path) -> Result<Vec<PathBuf>, QError> {
        self.check_file_access()?;
        let Some(log) = &self.log else { return Err(QError::with_text(ErrorKind::Domain, "log: no log is open")) };
        if log.failed {
            return Err(log_error(&log.path, "log: an earlier write failed; restart to recover".into()));
        }
        let source_fd = if log.generation > 0 {
            let path = checkpoint_path(&log.path);
            Some(self.host.files().open(&path, OpenMode::Read).map_err(|e| {
                if e.kind() == io::ErrorKind::NotFound { log_error(&path, "backup: source checkpoint is missing".into()) }
                else { QError::os(&e).in_frame(path.display().to_string()) }
            })?)
        } else { None };
        let result = self.backup_open_family(dir, source_fd);
        if let Some(fd) = source_fd {
            let closed = self.host.files().close(fd).map_err(|e| QError::os(&e));
            return result.and_then(|value| closed.map(|()| value));
        }
        result
    }

    fn backup_open_family(&mut self, dir: &Path, source_fd: Option<Fd>) -> Result<Vec<PathBuf>, QError> {
        let log = self.log.as_ref().expect("backup has an open log");
        let path = log.path.clone();
        let live_fd = log.fd;
        let end = log.end;
        let generation = log.generation;
        let database = log.database;
        let src_checkpoint_id = log.checkpoint;
        let src_lineage = log.lineage.clone();
        let already_recorded_backup = &log.backed_up_prefixes;

        let log_name = path.file_name().ok_or_else(|| log_error(&path, "log: path has no file name".into()))?;
        let checkpoint = checkpoint_path(&path);
        let lock = lock_path(&path);
        let ckpt_name = checkpoint.file_name().expect("checkpoint companion");
        let lock_name = lock.file_name().expect("lock companion");
        let target_log = dir.join(log_name);
        let target_checkpoint = dir.join(ckpt_name);
        let refuse = |target: &Path, why: &str| {
            QError::with_text(ErrorKind::Domain, format!("backup: {why}")).in_frame(target.display().to_string())
        };
        let live_dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));

        /*
         * Establish live identity and pre-create planned destination identity.
         * A canonicalization failure never authorizes publication.
         */
        let (live_dir_canon, live_dir_id, live_log_id, live_ckpt_id) = {
            let files = self.host.files();
            let live_dir_canon = files.canonical(live_dir).map_err(|e| QError::os(&e).in_frame(live_dir.display().to_string()))?;
            let planned_dir = files.canonical_planned(dir).map_err(|e| QError::os(&e).in_frame(dir.display().to_string()))?;
            if planned_dir == live_dir_canon {
                return Err(refuse(dir, "the destination is the live log's directory"));
            }
            let live_dir_id = files.identity(live_dir).ok();
            let live_log_id = files.fd_identity(live_fd).ok().or_else(|| files.identity(&path).ok());
            let live_ckpt_id = files.identity(&checkpoint).ok();
            (live_dir_canon, live_dir_id, live_log_id, live_ckpt_id)
        };

        /*
         * Read and strictly validate the source checkpoint (required for any
         * positive generation) and acknowledged log bytes BEFORE creating or
         * touching the destination.
         */
        let source_checkpoint = if let Some(fd) = source_fd {
            let (insp, body_hash) = checkpoint_metadata(self.host.files(), fd, &checkpoint)
                .map_err(|e| log_error(&checkpoint, format!("backup: source checkpoint is damaged ({e})")))?;
            if insp.info.generation != generation {
                return Err(log_error(&checkpoint, "backup: source checkpoint generation does not match the open log".into()));
            }
            if let Some(ckpt_db) = insp.info.database
                && ckpt_db != database
            {
                return Err(log_error(&checkpoint, "backup: source checkpoint belongs to a different database".into()));
            }
            if insp.checkpoint != src_checkpoint_id {
                return Err(log_error(&checkpoint, "backup: source checkpoint does not match the open log".into()));
            }
            if let Some(lin) = insp.history()
                && !src_lineage.is_empty()
                && lin != src_lineage.as_slice()
            {
                return Err(log_error(&checkpoint, "backup: source checkpoint lineage does not match the open log".into()));
            }
            let header = if insp.info.database.is_none() {
                let mut bytes = HEADER.to_vec();
                codec::encode(&marker(generation, database, insp.checkpoint), &mut bytes).expect("checkpoint marker");
                bytes
            } else {
                let bytes = read_fd_prefix(self.host.files(), fd, insp.body_start as u64).map_err(|e| QError::os(&e))?;
                if !insp.matches_source_marker(&bytes) {
                    return Err(log_error(
                        &checkpoint,
                        "backup: source marker changed".into(),
                    ));
                }
                bytes
            };
            Some(BackupCheckpoint { fd, header, start: insp.body_start as u64, end: insp.info.valid_end, body_hash })
        } else {
            None
        };
        let mut hashes = JournalHashes::default();
        let src_insp = inspect_fd_until(self.host.files(), live_fd, &path, end, Some(&mut hashes))?;
        if src_insp.info.damage.is_some() || src_insp.info.valid_end != end ||
            src_insp.info.database != Some(database) || src_insp.info.generation != generation ||
            src_insp.checkpoint != src_checkpoint_id {
            return Err(log_error(&path, "backup: acknowledged source log is damaged or belongs to a different generation".into()));
        }
        let start = src_insp.body_start as u64;
        let source = BackupJournal { fd: live_fd, start, end,
            marker_hash: hashes.marker.finalize().into(), body_hash: hashes.body.finalize().into() };
        let src_body_digest: PrefixDigest = source.body_hash[..16].try_into().expect("SHA256 prefix");
        let need_ledger_record = start < end && !already_recorded_backup.contains(&src_body_digest);
        if need_ledger_record {
            let bp = backup_points_path(&path);
            if let Ok(meta) = self.host.files().stat(&bp) {
                let owned = meta.kind == fs::FileKind::File
                    && owned_ledger_path(self.host.files(), &bp).map_err(|e| QError::os(&e).in_frame(bp.display().to_string()))?;
                if !owned {
                    return Err(log_error(&bp, "backup: backup ledger path holds unrelated data".into()));
                }
            }
        }

        // Create destination directory if missing, then re-canonicalize and pin it.
        self.host
            .files()
            .prepare_write_dir(dir, true)
            .map_err(|e| QError::os(&e).in_frame(dir.display().to_string()))?;
        let dest_dir_canon = self.host.files().canonical(dir).map_err(|e| QError::os(&e).in_frame(dir.display().to_string()))?;
        if dest_dir_canon == live_dir_canon {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }

        let pinned = match self.host.files().open_dir(dir) {
            Ok(dir_fd) => Some(dir_fd),
            Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
            Err(e) => return Err(QError::os(&e).in_frame(dir.display().to_string())),
        };

        let mut recorded_ledger = false;
        let result = match pinned {
            Some(dir_fd) => {
                let res = self.backup_into_pinned_dir(
                    dir,
                    dir_fd,
                    &path,
                    live_dir,
                    log_name,
                    ckpt_name,
                    lock_name,
                    &target_checkpoint,
                    &target_log,
                    live_dir_id,
                    live_log_id,
                    live_ckpt_id,
                    database,
                    generation,
                    src_checkpoint_id,
                    &src_lineage,
                    source_checkpoint.as_ref(),
                    &source,
                    src_body_digest,
                    need_ledger_record,
                    &mut recorded_ledger,
                );
                let _ = self.host.files().close_dir(dir_fd);
                res
            }
            None => self.backup_into_path_dir(
                dir,
                &path,
                live_dir,
                &target_checkpoint,
                &target_log,
                &dir.join(lock_name),
                live_dir_id,
                live_log_id,
                live_ckpt_id,
                database,
                generation,
                src_checkpoint_id,
                &src_lineage,
                source_checkpoint.as_ref(),
                &source,
                src_body_digest,
                need_ledger_record,
                &mut recorded_ledger,
            ),
        };
        if (result.is_ok() || recorded_ledger) && let Some(log) = &mut self.log {
            log.backed_up_prefixes.insert(src_body_digest);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn backup_into_pinned_dir(
        &mut self,
        dir: &Path,
        dir_fd: DirFd,
        live_path: &Path,
        live_dir: &Path,
        log_name: &OsStr,
        ckpt_name: &OsStr,
        lock_name: &OsStr,
        target_checkpoint: &Path,
        target_log: &Path,
        live_dir_id: Option<FileId>,
        live_log_id: Option<FileId>,
        live_ckpt_id: Option<FileId>,
        database: DatabaseId,
        generation: u64,
        src_checkpoint_id: Option<CheckpointId>,
        src_lineage: &[GenerationRecord],
        source_checkpoint: Option<&BackupCheckpoint>,
        source: &BackupJournal,
        src_body_digest: PrefixDigest,
        need_ledger_record: bool,
        recorded_ledger: &mut bool,
    ) -> Result<Vec<PathBuf>, QError> {
        let refuse = |target: &Path, why: &str| {
            QError::with_text(ErrorKind::Domain, format!("backup: {why}")).in_frame(target.display().to_string())
        };
        let files = self.host.files();
        if let (Some(live_id), Ok(dest_id)) = (live_dir_id, files.dir_identity(dir_fd))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }
        if let (Some(live_id), Ok(dest_id)) = (live_log_id, files.identity_in_dir_os(dir_fd, log_name))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }
        if let (Some(live_id), Ok(dest_id)) = (live_ckpt_id, files.identity_in_dir_os(dir_fd, ckpt_name))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }

        /*
         * If the destination already has a lock file, verify no writer holds it
         * before inspecting or modifying anything.
         */
        let mut dest_lock: Option<Fd> = None;
        if files.stat_in_dir_os(dir_fd, lock_name).is_ok() {
            let fd = files.open_in_dir_os(dir_fd, lock_name, OpenMode::ReadWrite)
                .map_err(|e| QError::os(&e).in_frame(dir.display().to_string()))?;
            if let Err(e) = files.try_lock(fd) {
                let _ = files.close(fd);
                if e.kind() == io::ErrorKind::WouldBlock {
                    return Err(refuse(dir, "the destination log is open by another writer"));
                }
                return Err(QError::os(&e).in_frame(dir.display().to_string()));
            }
            dest_lock = Some(fd);
        }

        let finish = (|| -> Result<Vec<PathBuf>, QError> {
            let read_checkpoint = |files: &mut dyn fs::FileSystem| {
                let opened = files.open_in_dir_os(dir_fd, ckpt_name, OpenMode::Read);
                inspect_backup_checkpoint(files, opened, target_checkpoint)
            };
            let dest_ckpt = read_checkpoint(files)?;
            let same_body = |dest: &Option<(DetailedInspection, [u8;32])>| dest.as_ref()
                .zip(source_checkpoint).is_some_and(|((_, hash), src)| hash == &src.body_hash);
            let mut unchanged = same_body(&dest_ckpt);
            let opened = files.open_in_dir_os(dir_fd, log_name, OpenMode::Read);
            let dest_log = inspect_backup_journal(files, opened, target_log)?;
            verify_backup_target(
                files,
                dir,
                target_checkpoint,
                target_log,
                database,
                generation,
                src_checkpoint_id,
                src_lineage,
                source_checkpoint,
                source,
                dest_ckpt,
                dest_log,
            )?;

            if dest_lock.is_none() {
                let fd = files.open_in_dir_os(dir_fd, lock_name, OpenMode::ReadWrite)
                    .map_err(|e| QError::os(&e).in_frame(dir.display().to_string()))?;
                if let Err(e) = files.try_lock(fd) {
                    let _ = files.close(fd);
                    if e.kind() == io::ErrorKind::WouldBlock {
                        return Err(refuse(dir, "the destination log is open by another writer"));
                    }
                    return Err(QError::os(&e).in_frame(dir.display().to_string()));
                }
                dest_lock = Some(fd);
                /*
                 * Re-read and re-validate after acquiring lock in case a concurrent
                 * backup or writer modified the destination before we locked it.
                 */
                let dest_ckpt = read_checkpoint(files)?;
                unchanged = same_body(&dest_ckpt);
                let opened = files.open_in_dir_os(dir_fd, log_name, OpenMode::Read);
                let dest_log = inspect_backup_journal(files, opened, target_log)?;
                verify_backup_target(
                    files,
                    dir,
                    target_checkpoint,
                    target_log,
                    database,
                    generation,
                    src_checkpoint_id,
                    src_lineage,
                    source_checkpoint,
                    source,
                    dest_ckpt,
                    dest_log,
                )?;
            }

            if need_ledger_record {
                append_backup_point(files, live_path, live_dir, database, generation, src_checkpoint_id, src_body_digest)
                    .map_err(|e| QError::os(&e).in_frame(backup_points_path(live_path).display().to_string()))?;
                *recorded_ledger = true;
            }

            let mut written = Vec::new();
            if let Some(checkpoint) = source_checkpoint {
                checkpoint.publish(files, dir_fd, ckpt_name, unchanged)
                    .map_err(|e| QError::os(&e).in_frame(target_checkpoint.display().to_string()))?;
                written.push(target_checkpoint.to_owned());
            }
            fs::publish_in_dir_using(files, dir_fd, log_name, |files, out| source.copy(files, out))
                .map_err(|e| QError::os(&e).in_frame(target_log.display().to_string()))?;
            written.push(target_log.to_owned());
            Ok(written)
        })();
        if let Some(fd) = dest_lock {
            let _ = files.close(fd);
        }
        finish
    }

    #[allow(clippy::too_many_arguments)]
    fn backup_into_path_dir(
        &mut self,
        dir: &Path,
        live_path: &Path,
        live_dir: &Path,
        target_checkpoint: &Path,
        target_log: &Path,
        target_lock: &Path,
        live_dir_id: Option<FileId>,
        live_log_id: Option<FileId>,
        live_ckpt_id: Option<FileId>,
        database: DatabaseId,
        generation: u64,
        src_checkpoint_id: Option<CheckpointId>,
        src_lineage: &[GenerationRecord],
        source_checkpoint: Option<&BackupCheckpoint>,
        source: &BackupJournal,
        src_body_digest: PrefixDigest,
        need_ledger_record: bool,
        recorded_ledger: &mut bool,
    ) -> Result<Vec<PathBuf>, QError> {
        let refuse = |target: &Path, why: &str| {
            QError::with_text(ErrorKind::Domain, format!("backup: {why}")).in_frame(target.display().to_string())
        };
        let files = self.host.files();
        if let (Some(live_id), Ok(dest_id)) = (live_dir_id, files.identity(dir))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }
        if let (Some(live_id), Ok(dest_id)) = (live_log_id, files.identity(target_log))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }
        if let (Some(live_id), Ok(dest_id)) = (live_ckpt_id, files.identity(target_checkpoint))
            && live_id == dest_id
        {
            return Err(refuse(dir, "the destination is the live log's directory"));
        }
        let validate = |files: &mut dyn fs::FileSystem| {
            let opened = files.open(target_checkpoint, OpenMode::Read);
            let dest_ckpt = inspect_backup_checkpoint(files, opened, target_checkpoint)?;
            let opened = files.open(target_log, OpenMode::Read);
            let dest_log = inspect_backup_journal(files, opened, target_log)?;
            verify_backup_target(
                files,
                dir,
                target_checkpoint,
                target_log,
                database,
                generation,
                src_checkpoint_id,
                src_lineage,
                source_checkpoint,
                source,
                dest_ckpt,
                dest_log,
            )
        };
        /*
         * Refusing a divergent destination must leave its directory untouched.
         * Validate again under the same companion lock used by open_log.
         */
        validate(files)?;
        let fd = files.open(target_lock, OpenMode::ReadWrite).map_err(|e| QError::os(&e))?;
        if let Err(e) = files.try_lock(fd) {
            let _ = files.close(fd);
            return Err(if e.kind() == io::ErrorKind::WouldBlock {
                refuse(dir, "the destination log is open by another writer")
            } else { QError::os(&e) });
        }
        let result = (|| {
            validate(files)?;
            if need_ledger_record {
                append_backup_point(files, live_path, live_dir, database, generation, src_checkpoint_id, src_body_digest)
                    .map_err(|e| QError::os(&e).in_frame(backup_points_path(live_path).display().to_string()))?;
                *recorded_ledger = true;
            }
            let mut written = Vec::new();
            if let Some(checkpoint) = source_checkpoint {
                fs::publish_using(files, target_checkpoint, None, |files, out| checkpoint.copy(files, out))
                    .map_err(|e| QError::os(&e).in_frame(target_checkpoint.display().to_string()))?;
                written.push(target_checkpoint.to_owned());
            }
            fs::publish_using(files, target_log, None, |files, out| source.copy(files, out))
                .map_err(|e| QError::os(&e).in_frame(target_log.display().to_string()))?;
            written.push(target_log.to_owned());
            Ok(written)
        })();
        let _ = files.close(fd);
        result
    }

    /// `-11!`: replay a log file's records in this session, as q's `value`
    /// would (`` -11!`:f ``, or the first `n` with `` -11!(n;`:f) ``);
    /// `` -11!(-1;`:f) `` counts them and `` -11!(-2;`:f) `` checks them,
    /// giving the count, or the count and the length of the valid part when
    /// the last record is incomplete.
    pub(super) fn replay_file(&mut self, session: &mut Session, argument: &Value) -> Result<Value, QError> {
        self.check_file_access()?;
        let (limit, target) = match argument {
            Value::List(items) if items.len() == 2 => (Some(crate::ops::as_long(&items[0]).ok_or_else(|| QError::new(ErrorKind::Type))?), &items[1]),
            target => (None, target),
        };
        let path = super::files::file_path(target)?;
        let os_error = |e| super::files::os_error_path(&path, &e);
        let fd = self.host.files().open(&path, OpenMode::Read).map_err(os_error)?;
        let result = (|| {
            let files = self.host.files();
            if !has_log_header(&read_fd_prefix(files, fd, 8).map_err(os_error)?) {
                return Err(QError::new(ErrorKind::Type));
            }
            if limit.is_some_and(|n| n < -2) { return Err(QError::new(ErrorKind::Domain)); }
            let len = fs::descriptor_len(files, fd).map_err(os_error)?;
            let inspect = matches!(limit, Some(-2 | -1));
            let mut cursor = LogCursor::new(fd, 8, len);
            let mut count = 0i64;
            while inspect || limit.is_none_or(|n| count < n) {
                match cursor.next(self.host.files()).map_err(os_error)? {
                    Ok(Some(record)) => {
                        if !inspect {
                            if let Some(handler) = self.globals.get(".z.ps").cloned() {
                                self.apply_value(session, &handler, vec![record])?;
                            } else {
                                self.value_of(session, record)?;
                            }
                        }
                        count += 1;
                    }
                    Ok(None) => break,
                    Err(_) if limit == Some(-1) => break,
                    Err(LogDamage::Incomplete { offset }) if len - offset >= 6 => {
                        if limit == Some(-2) {
                            return Ok(Value::Vector(Column::Longs(vec![count, offset as i64].into())));
                        }
                        return Err(QError::from_text("badtail"));
                    }
                    Err(_) => return Err(QError::new(ErrorKind::Type)),
                }
            }
            Ok(Value::Long(count))
        })();
        let closed = self.host.files().close(fd).map_err(os_error);
        result.and_then(|value| closed.map(|()| value))
    }

    /// Append the record of a request that changed state. The request began
    /// in `start`: its namespace and language mode.
    pub(super) fn append_log(
        &mut self, start: &(String, Mode), journal: &[Undo], fallback: impl FnOnce() -> Option<Value>,
    ) -> Result<(), QError> {
        if let Some(log) = self.log.as_ref().filter(|log| log.failed) {
            return Err(log_error(&log.path, "log: an earlier write failed; restart to recover".into()));
        }
        let (namespace, mode) = start;
        let commit = if let Some(verified) = self.commit_record(start, journal) {
            verified
        } else {
            let record = fallback().ok_or_else(|| QError::with_text(ErrorKind::Type, "log: changes made by .z.pg or .z.ps have no log form"))?;
            let record = match record {
                Value::Vector(Column::Chars(text)) if *mode == Mode::K && !text.starts_with(b"k)") && !text.starts_with(b"q)") => {
                    Value::Vector(Column::Chars(([b"k)".as_slice(), &text].concat()).into()))
                }
                record => record,
            };
            let mut bytes = Vec::new();
            codec::encode(&record, &mut bytes)
                .map_err(|_| QError::with_text(ErrorKind::Type, "log: this request has no log form"))?;
            PreparedCommit::wire(bytes)
        };
        let log = self.log.as_ref().expect("logging");
        let mut prefix = Vec::new();
        if *namespace != log.namespace {
            let switch = format!("\\d {namespace}");
            codec::encode(&Value::Vector(Column::Chars(switch.into_bytes().into())), &mut prefix).expect("a string encodes");
        }
        let (fd, sync, end) = (log.fd, log.sync, log.end);
        let files = self.host.files();
        let written = fs::write_all(files, fd, &prefix)
            .and_then(|()| commit.write(files, fd))
            .and_then(|len| {
                if sync == LogSync::Durable { files.sync_file(fd)?; }
                Ok(len)
            });
        let log = self.log.as_mut().expect("logging");
        match written {
            Ok(len) => {
                log.end += prefix.len() as u64 + len;
                log.namespace = namespace.clone();
                Ok(())
            }
            Err(error) => {
                // Restore the previous end so no partial record remains.
                let restored = self.host.files().truncate(fd, end).and_then(|()| self.host.files().sync_file(fd));
                let log = self.log.as_mut().expect("logging");
                log.failed = restored.is_err();
                Err(log_error(&log.path, format!("log: {error}")))
            }
        }
    }

    /// The record of what a request committed: for each name it changed, in
    /// the order it first changed them, the final value (or its deletion),
    /// or for a table that only grew, the appended rows. `None` when the
    /// request changed something such a record cannot hold.
    ///
    /// An enumeration travels on the wire as the symbols it stands for, so
    /// its mutation carries a q function that enumerates them again
    /// against the domain (`{`sym$x}`, `@[x;`col;{`sym$x}]`, ...). Such
    /// mutations come last, after any change to the domains themselves.
    /// The record is used only when decoding it, and running those
    /// functions now, gives exactly the committed values.
    fn commit_record(&mut self, start: &(String, Mode), journal: &[Undo]) -> Option<PreparedCommit> {
        let mut order: Vec<&str> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut grown: HashMap<&str, usize> = HashMap::new();
        let mut initial_born: HashMap<&str, Option<u64>> = HashMap::new();
        let mut has_upsert = false;
        for undo in journal {
            let key = match undo {
                Undo::Binding { key, view, born, upsert, .. } => {
                    has_upsert |= upsert.is_some();
                    if view.is_some() || self.views.contains_key(key) {
                        return None;
                    }
                    initial_born.entry(key.as_str()).or_insert(*born);
                    key.as_str()
                }
                Undo::Rows { key, rows, .. } => {
                    grown.entry(key.as_str()).and_modify(|r| *r = (*r).min(*rows)).or_insert(*rows);
                    key.as_str()
                }
                Undo::Catalog { .. } => return None,
            };
            if seen.insert(key) {
                order.push(key);
            }
        }
        let symbol = |s: &str| Value::Symbol(crate::sym::Sym::from_name_key(s));
        let lambda = |text: &str| {
            let syntax = crate::parse::parse_lambda(text, Mode::Q).ok()?;
            Some(Value::Lambda(Arc::new(crate::value::Lambda { syntax, namespace: ".".into() })))
        };
        let delete_cmd = |key: &str| -> Value {
            let (namespace, name) = match key.strip_prefix('.').and_then(|k| k.rsplit_once('.')) {
                Some((ns, name)) => (format!(".{ns}"), name),
                None => (".".to_owned(), key),
            };
            let text = format!("delete {name} from `{namespace}");
            Value::List((vec![symbol("value"), Value::Vector(Column::Chars(text.into_bytes().into()))]).into())
        };
        let (mut plain, mut restored) = (Vec::with_capacity(order.len()), Vec::new());
        // Replay one accepted batch per independent root binding. With
        // unique names, journal and order have identical positions. Multiple
        // edits of one name, namespace changes, enums and table replacement
        // retain the full-state path. Keep all mutations in one APPLY record.
        let deltas = has_upsert && start.0 == "." && start.1 == Mode::Q
            && order.len() == journal.len()
            && (journal.len() == 1 || journal.iter().all(|entry| {
                let Undo::Binding { key, global, upsert, .. } = entry else { return false };
                if key.contains('.') { return false; }
                if upsert.is_some() {
                    let Some(Value::Dict(d)) = global else { return false };
                    [d.keys(), d.values()].iter().all(|side| {
                        matches!(side, Value::Table(t) if t.columns().iter().all(|(_, c)| (1..=19).contains(&c.type_code())))
                    })
                } else {
                    self.globals.get(key).is_some_and(|value| (-19..=-1).contains(&value.type_code()))
                }
            }));
        for (i, key) in order.into_iter().enumerate() {
            let delta = match &journal[i] {
                Undo::Binding { upsert, .. } if deltas => upsert.as_deref(),
                _ => None,
            };
            let (verb, restore, value) = match (self.globals.get(key), grown.get(key), delta) {
                (Some(Value::Dict(_)), _, Some(rows)) => {
                    ("upsert", "{[k;f;v] k upsert f v}", rows.clone())
                }
                (Some(Value::Table(table)), Some(&start), _) if !initial_born.contains_key(key) => {
                    let rows: Vec<usize> = (start..table.row_count()).collect();
                    ("insert", INSERT_RESTORED, Value::Table(Arc::new(table.select_rows(&rows))))
                }
                (Some(value), _, _) => {
                    /*
                     * If a previously existing name was deleted and rebound in
                     * the same request, emit the deletion first so its birth
                     * order moves to the end on replay too.
                     */
                    if let Some(Some(prev)) = initial_born.get(key)
                        && self.born.get(key).copied() != Some(*prev)
                    {
                        plain.push(delete_cmd(key));
                    }
                    ("set", SET_RESTORED, value.clone())
                }
                (None, _, _) => {
                    plain.push(delete_cmd(key));
                    continue;
                }
            };
            match restorer(&value).ok()? {
                None => plain.push(Value::List((vec![symbol(verb), symbol(key), value]).into())),
                Some(f) => restored.push(Value::List((vec![lambda(restore)?, symbol(key), lambda(&f)?, value]).into())),
            }
        }
        let indices: Vec<_> = (plain.len()..plain.len() + restored.len()).collect();
        plain.append(&mut restored);
        if let Some(commit) = PreparedCommit::streamed(&plain) {
            return Some(commit);
        }
        let record = Value::List(vec![lambda(APPLY)?, Value::List(plain.into())].into());
        let mut session = Session { namespace: start.0.clone(), ..Session::default() };
        self.checked_log_record(record, &indices, &mut session).map(PreparedCommit::wire)
    }

    /// Undo a logged request's changes, newest first.
    pub(super) fn rollback(&mut self, journal: Vec<Undo>) {
        for undo in journal.into_iter().rev() {
            match undo {
                Undo::Binding { key, global, view, born, .. } => {
                    match global {
                        Some(value) => { self.globals.insert(key.clone(), value); }
                        None => { self.globals.remove(&key); }
                    }
                    match view {
                        Some(view) => { self.views.insert(key.clone(), *view); }
                        None => { self.views.remove(&key); }
                    }
                    match born {
                        Some(b) => { self.born.insert(key.clone(), b); }
                        None => { self.born.remove(&key); }
                    }
                    self.changed(&key);
                }
                Undo::Rows { key, rows, attrs } => {
                    if let Some(Value::Table(table)) = self.globals.get_mut(&key) {
                        let table = Arc::make_mut(table);
                        table.truncate(rows);
                        table.restore_attributes(attrs);
                    }
                    self.changed(&key);
                }
                Undo::Catalog { roots, published } => {
                    self.roots = roots;
                    self.published = published;
                }
            }
        }
    }
}

#[test]
fn covered_ranges_exclude_the_marker_and_check_the_last_chunk() {
    use crate::fs::{Fault, FileSystem, SimFs};

    let mut files = SimFs::default();
    let path = Path::new("/data.log");
    let mut log = fresh_log(1, [1; 16], Some([2; 16]));
    let start = log.len();
    let first = Value::Vector(Column::Bytes(vec![42; 65_536].into()));
    codec::encode(&first, &mut log).unwrap();
    let prefix = inspect_detailed(&log);
    let digest = sha256(&log[start..]);
    codec::encode(&Value::Long(9), &mut log).unwrap();
    let full = inspect_detailed(&log);
    let closed = GenerationRecord {
        id: [3; 16],
        covered_len: (log.len() - start) as u64,
        covered_hash: sha256(&log[start..]),
        snapshot_hash: None,
        prefixes: Arc::new([digest[..16].try_into().unwrap()]),
    };

    fs::publish(&mut files, path, &log).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    files.fail_nth(Fault::Read, 1);
    let err = verify_covered_log_fd(&mut files, fd, path, &full, &closed).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Os);
    verify_covered_log_fd(&mut files, fd, path, &full, &closed).unwrap();
    files.close(fd).unwrap();

    *log.last_mut().unwrap() ^= 1;
    fs::publish(&mut files, path, &log).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    verify_covered_log_fd(&mut files, fd, path, &prefix, &closed).unwrap();
    let err = verify_covered_log_fd(&mut files, fd, path, &full, &closed).unwrap_err();
    assert!(err.text().contains("different branch"));
    files.close(fd).unwrap();
    assert_eq!(files.contents(path).unwrap(), log);

    log.pop();
    fs::publish(&mut files, path, &log).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    let err = verify_covered_log_fd(&mut files, fd, path, &full, &closed).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Os);
    files.close(fd).unwrap();
}

#[cfg(test)]
mod backup_ledger_tests {
    use super::*;
    use crate::fs::{Fault, SimFs};

    #[test]
    fn ledger_recovers_partial_batches_and_preserves_input_on_read_failure() {
        let mut files = SimFs::default();
        let log = Path::new("/data.log");
        let ledger = backup_points_path(log);
        let db = [7; 16];
        let first = encode_backup_point(db, 0, None, [1; 16]);
        let last = encode_backup_point(db, 0, None, [2; 16]);
        let mut bytes = first.repeat(600);
        bytes.extend(last);
        bytes.extend(&first[..40]);
        fs::publish(&mut files, &ledger, &bytes).unwrap();
        files.fail_nth(Fault::Read, 3);
        assert!(load_backup_points(&mut files, log, db, 0, None).is_err());
        assert_eq!(files.contents(&ledger).unwrap(), bytes);
        assert_eq!(load_backup_points(&mut files, log, db, 0, None).unwrap(), HashSet::from([[1; 16], [2; 16]]));
        assert_eq!(files.contents(&ledger).unwrap(), bytes[..bytes.len()-40]);
    }

    #[test]
    fn first_failed_backup_ledger_write_is_retryable() {
        let mut files = SimFs::default();
        let log = Path::new("/data.log");
        let root = Path::new("/");
        files.fail_nth(Fault::Write { accept: 4 }, 0);
        assert!(append_backup_point(&mut files, log, root, [7;16], 0, None, [1;16]).is_err());
        append_backup_point(&mut files, log, root, [7;16], 0, None, [2;16]).unwrap();
        files.crash();
        assert_eq!(load_backup_points(&mut files, log, [7;16], 0, None).unwrap(), HashSet::from([[2;16]]));
    }
}

#[cfg(test)]
mod snapshot_chunks {
    use super::*;
    use crate::{Attr, Sym, Table};

    #[test]
    fn ragged_rows_pack_small_cells_and_fall_back_before_writing_an_unsupported_child() {
        let row = Value::Vector(Column::Longs(vec![1, 2].into()));
        let mut items = vec![row; 8_000];
        items.push(Value::Vector(Column::Symbols(vec![Sym::from_bytes(&[0x80])].into())));
        let rows: crate::items::Items<_> = items.clone().into();
        let table = Table::new(vec![("cells".into(), Column::Mixed(rows.clone()))]).unwrap();
        let set = |payload| Value::List(vec![Value::Symbol("set".into()), Value::Symbol("x".into()), payload].into());
        for mutation in [set(Value::List(rows)), set(Value::Table(Arc::new(table)))] {
            let mut wire = Vec::new();
            codec::encode_at(&mutation, &mut wire, 2, 3).unwrap();
            let mut actual = Vec::new();
            let mut blocks = 0;
            assert!(SnapshotRecord::stream_column_set(&mutation, &mut Vec::new(), |part| {
                assert!(part.len() <= CHECKPOINT_BLOCK);
                blocks += 1;
                actual.extend_from_slice(part);
                Ok(())
            }).unwrap());
            assert!(blocks < 16);
            assert_eq!(actual, wire);
            assert!(codec::decode(&actual, true).unwrap().0.identical(&mutation));
        }
        items.push(Value::Unit);
        assert!(!SnapshotRecord::stream_column_set(&set(Value::List(items.into())), &mut Vec::new(),
            |_| panic!("ineligible shape emitted a prefix")).unwrap());
    }

    #[test]
    fn unrepresentable_symbol_keeps_the_last_checkpoint_and_live_log() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("live");
        let checkpoint = directory.path().join("live.checkpoint");
        let mut db = Database::new();
        let mut session = Session::default();
        db.open_log(&path, super::LogSync::Durable).unwrap();
        db.evaluate(&mut session, "answer:42").unwrap();
        db.evaluate(&mut session, r"\l").unwrap();
        let before = (std::fs::read(&path).unwrap(), std::fs::read(&checkpoint).unwrap());
        let mut names = vec![Sym::new("x"); CHECKPOINT_BLOCK];
        names.push(Sym::from_bytes(b"bad\0name"));
        db.bind("bad".to_string(), Value::Vector(Column::Symbols(names.into()))).unwrap();
        assert!(db.evaluate(&mut session, r"\l").is_err());
        assert_eq!(before, (std::fs::read(&path).unwrap(), std::fs::read(&checkpoint).unwrap()));
        drop(db);
        let mut reopened = Database::new();
        reopened.open_log(&path, super::LogSync::Durable).unwrap();
        assert_eq!(reopened.evaluate(&mut session, "answer").unwrap(), Value::Long(42));
    }

    #[test]
    fn large_vectors_and_tables_stream_identical_q_bytes_in_bounded_blocks() {
        let longs = Column::Longs((0..32_771_i64).collect());
        let floats = Column::Floats(vec![f64::from_bits(0x7ff8_0000_0000_0005); longs.len()].into());
        let table = Table::new(vec![("a".into(), longs.clone().with_attr(Attr::Sorted)), ("b".into(), floats)]).unwrap();
        let huge = Sym::from_bytes(&vec![0xff; CHECKPOINT_BLOCK * 2 + 17]);
        let symbols = Column::Symbols(vec![huge, Sym::new(""), Sym::from_bytes(&[0x80])].into());
        let schema = Table::new(vec![(huge.name_key().into_owned(), symbols.clone())]).unwrap();
        for payload in [Value::Vector(longs), Value::Table(Arc::new(table)),
            Value::Vector(symbols), Value::Table(Arc::new(schema))] {
            let mutation = Value::List(vec![Value::Symbol(Sym::new("set")), Value::Symbol(Sym::new("big")), payload].into());
            let mut expected = Vec::new();
            codec::encode_at(&mutation, &mut expected, 2, 3).unwrap();
            let mut actual = Vec::new();
            let mut scratch = Vec::new();
            assert!(SnapshotRecord::stream_column_set(&mutation, &mut scratch, |part| {
                assert!(part.len() <= 64 * 1024);
                actual.extend_from_slice(part);
                Ok(())
            }).unwrap());
            assert_eq!(actual, expected);
            let mut remaining = 2;
            assert!(SnapshotRecord::stream_column_set(&mutation, &mut scratch, |_| {
                remaining -= 1;
                if remaining == 0 { Err(io::Error::other("write failed")) } else { Ok(()) }
            }).is_err());
        }
    }
}

#[test]
fn suffix_filter_matches_full_decode() {
    for n in 1..96 {
        for tail in [&[][..], &[0], &[0, 1], &[0xf9, 0, 1, 2, 3, 4, 5, 6, 7], &[0xf5, 65, 0]] {
            let mut bytes = vec![0xf5; n];
            bytes.extend_from_slice(tail);
            let before = (0..bytes.len()).rev().any(|i| {
                matches!(codec::decode(&bytes[i..], true), Ok((_, k)) if k == bytes.len()-i)
            });
            assert_eq!(records_follow(&bytes, 0), before);
        }
    }
}

#[test]
fn descriptor_prefixes_stop_at_exact_boundaries_and_partial_eof() {
    use crate::fs::{Fault, FileSystem, SimFs};

    let mut files = SimFs::default();
    let path = Path::new("/prefix");
    let block = CHECKPOINT_BLOCK;
    let bytes: Vec<_> = (0..16 * block + 1).map(|i| (i ^ (i >> 8)) as u8).collect();
    fs::publish(&mut files, path, &bytes).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    for n in [
        0,
        8,
        block - 1,
        block,
        block + 1,
        2 * block + 1,
        4 * block + 1,
        bytes.len(),
    ] {
        let out = read_fd_prefix(&mut files, fd, n as u64).unwrap();
        assert_eq!(out.as_slice(), &bytes[..n]);
        assert!(
            out.capacity() <= n,
            "requested {n} bytes, reserved {}",
            out.capacity()
        );
    }
    files.fail_nth(Fault::Read, 1);
    assert!(read_fd_prefix(&mut files, fd, (block + 1) as u64).is_err());
    for n in [bytes.len() as u64 + 1, u64::MAX] {
        assert_eq!(read_fd_prefix(&mut files, fd, n).unwrap(), bytes);
    }
    files.close(fd).unwrap();
}

#[test]
fn backup_header_comparison_covers_each_block_and_reports_late_read_errors() {
    use crate::fs::{Fault, FileSystem, SimFs};

    let path = Path::new("/backup");
    let mut files = SimFs::default();
    let block = CHECKPOINT_BLOCK;
    let mut header: Vec<_> = (0..2 * block + 3).map(|i| (i / block) as u8).collect();
    fs::publish(&mut files, path, &header).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    for n in [0, 8, block, block + 1, header.len()] {
        assert!(prefix_matches(&mut files, fd, &header[..n]).unwrap());
    }
    for offset in [0, block - 1, block, block + 1, header.len() - 1] {
        header[offset] ^= 1;
        assert!(!prefix_matches(&mut files, fd, &header).unwrap());
        header[offset] ^= 1;
    }
    header.push(0);
    assert!(!prefix_matches(&mut files, fd, &header).unwrap());
    header.pop();
    header[0] ^= 1;
    files.fail_nth(Fault::Read, 2);
    assert!(prefix_matches(&mut files, fd, &header).is_err());
    files.close(fd).unwrap();
}

#[test]
fn refreshed_checkpoint_is_a_private_verified_copy() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let name = OsStr::new("backup");
    let source = dir.join("source");
    let target = dir.join(name);
    let mut bytes = vec![0x41; CHECKPOINT_BLOCK * 2];
    std::fs::write(&source, &bytes).unwrap();
    std::fs::write(&target, &bytes).unwrap();
    let files: &mut dyn fs::FileSystem = &mut fs::RealFs::new();
    let fd = files.open(&source, OpenMode::Read).unwrap();
    let pin = files.open_dir(dir).unwrap();
    let snapshot = BackupCheckpoint { fd, header: bytes[..8].to_vec(), start: 8,
        end: bytes.len() as u64, body_hash: sha256(&bytes[8..]) };
    let old = std::fs::File::open(&target).unwrap();
    snapshot.publish(files, pin, name, true).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), bytes);
    drop(old);
    bytes[1000] ^= 1;
    std::fs::write(&source, &bytes).unwrap();
    assert!(snapshot.publish(files, pin, name, true).is_err());
    assert_ne!(std::fs::read(&target).unwrap(), bytes);
    files.close(fd).unwrap();
    files.close_dir(pin).unwrap();
}

#[cfg(test)]
mod ordered_groups;
