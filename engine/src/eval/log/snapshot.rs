//! Validate snapshot bodies and provide verified mutations for replay.
//! Log rotation, generation pairing and applying requests stay with the owner.
use super::{
    CHECKPOINT_BLOCK, DetailedInspection, LogCursor, LogInspection, ParsedMarker, SnapshotRecord,
    fill_at, has_log_header, lineage::MarkerHeader, log_error, marker_of, read_fd_prefix, sha256,
    validate_checkpoint_bytes,
};
#[cfg(test)]
use crate::{Column, fs::OpenMode};
use crate::{
    Items, QError, Sym, Value,
    codec::{self, fixed::FixedColumnSource},
    fs::{self, Fd},
};
use sha2::{Digest, Sha256};
use std::{io, num::NonZeroU32, path::Path};

/// A checksummed APPLY snapshot can be validated one binding at a time.
/// Retaining its verified lengths and hashes lets replay recheck every byte
/// on the same descriptor before evaluating it. Older encodings retain their
/// original interpretation, including multi-record checkpoints.
pub(super) enum SnapshotBody<S = Vec<VerifiedBinding>> {
    Legacy(Vec<u8>),
    Bindings { start: u64, entries: S },
}

/// A complete canonical header and a validated, nonempty payload.
/// A zero count cannot meet the block-size threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FixedPayload {
    tag: u8,
    count: NonZeroU32,
}

struct Blocks<'a, F> {
    count: usize,
    scratch: &'a mut [u8],
    read: F,
}

impl<F: FnMut(&mut [u8]) -> Result<(), QError>> FixedColumnSource for Blocks<'_, F> {
    type Error = QError;

    fn items<T, const N: usize>(mut self, from: impl Fn([u8; N]) -> T) -> Result<Items<T>, QError> {
        let mut values = Vec::new();
        values
            .try_reserve_exact(self.count)
            .map_err(|_| QError::with_text(crate::ErrorKind::Limit, "wsfull"))?;
        while values.len() < self.count {
            let count = (self.count - values.len()).min(self.scratch.len() / N);
            let block = &mut self.scratch[..count * N];
            (self.read)(block)?;
            values.extend(block.as_chunks::<N>().0.iter().copied().map(&from));
        }
        Ok(values.into())
    }
}

/// A binding verified by the complete snapshot scan. Only this module can
/// create a proof or decode from it. Check the same bytes again before replay.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct VerifiedBinding {
    len: usize,
    digest: [u8; 32],
    fixed: Option<FixedPayload>,
}

impl VerifiedBinding {
    pub(super) fn read(
        &self,
        files: &mut dyn fs::FileSystem,
        fd: Fd,
        start: u64,
        path: &Path,
        bytes: &mut Vec<u8>,
    ) -> Result<(Value, u64), QError> {
        if let Some(fixed) = self.fixed {
            let mutation = self.read_fixed(files, fd, start, path, fixed, bytes)?;
            return Ok((mutation, start + self.len as u64));
        }
        bytes.resize(self.len, 0);
        let read = fill_at(files, fd, start, bytes).map_err(|e| QError::os(&e))?;
        if read != self.len || sha256(bytes) != self.digest {
            return Err(log_error(path, "checkpoint: changed during replay".into()));
        }
        let (mutation, _) = codec::decode_at(bytes, true, 2)
            .map_err(|_| log_error(path, "checkpoint: invalid mutation".into()))?;
        Ok((mutation, start + self.len as u64))
    }

    /// Decode into private typed storage. The length and count come from
    /// the verified first pass. Do not intern a replacement name or expose
    /// any part of the mutation before rechecking the complete digest.
    fn read_fixed(
        &self,
        files: &mut dyn fs::FileSystem,
        fd: Fd,
        start: u64,
        path: &Path,
        fixed: FixedPayload,
        scratch: &mut Vec<u8>,
    ) -> Result<Value, QError> {
        let changed = || log_error(path, "checkpoint: changed during replay".into());
        let mut offset = start;
        let mut hash = Sha256::new();
        let mut read = |block: &mut [u8]| -> Result<(), QError> {
            if fill_at(files, fd, offset, block).map_err(|e| QError::os(&e))? != block.len() {
                return Err(changed());
            }
            hash.update(&*block);
            offset += block.len() as u64;
            Ok(())
        };
        let count = fixed.count.get() as usize;
        let width = codec::width(fixed.tag).ok_or_else(changed)?;
        let mut header = vec![0; self.len - count * width];
        read(&mut header)?;
        let binding = flat_binding(&header).ok_or_else(changed)?;
        if binding.len != self.len || binding.fixed != Some(fixed) {
            return Err(changed());
        }
        scratch.resize(CHECKPOINT_BLOCK, 0);
        let column = Blocks {
            count,
            scratch,
            read,
        }
        .column(fixed.tag)?
        .ok_or_else(changed)?;
        if hash.finalize()[..] != self.digest {
            return Err(changed());
        }
        Ok(Value::List(
            vec![
                Value::Symbol(Sym::from_bytes(b"set")),
                Value::Symbol(Sym::from_bytes(binding.name)),
                Value::Vector(column),
            ]
            .into(),
        ))
    }
}

/*
 * The whole-body checksum belongs to the scanner. Only replay needs
 * independent proofs, so its result carries a different type from metadata.
 */
trait BindingSink {
    type State: Default;
    fn update(state: &mut Self::State, block: &[u8]);
    fn finish(&mut self, len: usize, state: Self::State, fixed: Option<FixedPayload>);
}

struct Metadata;

impl BindingSink for Metadata {
    type State = ();
    fn update(_: &mut (), _: &[u8]) {}
    fn finish(&mut self, _: usize, _: (), _: Option<FixedPayload>) {}
}

impl BindingSink for Vec<VerifiedBinding> {
    type State = Sha256;
    fn update(state: &mut Sha256, block: &[u8]) {
        state.update(block);
    }
    fn finish(&mut self, len: usize, state: Sha256, fixed: Option<FixedPayload>) {
        self.push(VerifiedBinding {
            len,
            digest: state.finalize().into(),
            fixed,
        });
    }
}

struct FlatBinding<'a> {
    name: &'a [u8],
    len: usize,
    fixed: Option<FixedPayload>,
}

/// The matching codec::column_from arms accept every payload bit pattern.
/// Bool, enum and variable-width types must still pass the ordinary decoder.
fn flat_binding(input: &[u8]) -> Option<FlatBinding<'_>> {
    let name = input.strip_prefix(b"\x00\x00\x03\x00\x00\x00\xf5set\x00\xf5")?;
    let nul = name.iter().position(|&b| b == 0)?;
    let [tag @ 2..=19, 0, a, b, c, d, ..] = name[nul + 1..] else {
        return None;
    };
    let n = u32::from_le_bytes([a, b, c, d]);
    let size = (n as usize).checked_mul(codec::width(tag)?)?;
    if size < CHECKPOINT_BLOCK {
        return None;
    }
    let header = 12 + nul + 1 + 6;
    Some(FlatBinding {
        name: &name[..nul],
        len: header.checked_add(size)?,
        fixed: (header <= CHECKPOINT_BLOCK).then_some(FixedPayload {
            tag,
            count: NonZeroU32::new(n)?,
        }),
    })
}

impl LogCursor {
    fn refill_block(&mut self, files: &mut dyn fs::FileSystem) -> io::Result<()> {
        // Keep the initialized window. A refill must replace the entire requested range.
        let old = self.bytes.len() - self.at;
        self.bytes.copy_within(self.at.., 0);
        self.at = 0;
        let wanted = (self.end - self.next_read).min((CHECKPOINT_BLOCK - old) as u64) as usize;
        self.bytes.resize(old + wanted, 0);
        if fill_at(files, self.fd, self.next_read, &mut self.bytes[old..])? != wanted {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.next_read += wanted as u64;
        Ok(())
    }

    fn read_marker(
        mut self,
        files: &mut dyn fs::FileSystem,
    ) -> io::Result<Option<(ParsedMarker, u64)>> {
        if self.end <= self.offset {
            return Ok(None);
        }
        let remaining = self.end - self.offset;
        if remaining > CHECKPOINT_BLOCK as u64 {
            self.refill_block(files)?;
            if let Some(header) = MarkerHeader::parse(&self.bytes)
                && header.header_len as u64 + header.stored_bytes as u64 <= remaining
            {
                self.at = header.header_len;
                let end = self.offset + self.at as u64 + header.stored_bytes as u64;
                let marker = header.read(|mut out| {
                    while !out.is_empty() {
                        if self.at == self.bytes.len() {
                            self.refill_block(files)?;
                            if self.bytes.is_empty() {
                                return Err(io::ErrorKind::UnexpectedEof.into());
                            }
                        }
                        let n = out.len().min(self.bytes.len() - self.at);
                        out[..n].copy_from_slice(&self.bytes[self.at..self.at + n]);
                        self.at += n;
                        out = &mut out[n..];
                    }
                    Ok(())
                })?;
                /*
                 * The full decoder reads the byte column before interpreting
                 * its fields. A malformed field must not hide a later I/O error.
                 */
                while self.next_read < end {
                    self.at = self.bytes.len();
                    self.refill_block(files)?;
                }
                return Ok(marker.map(|m| (m, end)));
            }
        }
        // Release the encoded window before expanding a legacy marker.
        let value = self.next(files)?.ok().flatten();
        let start = self.offset;
        drop(self);
        Ok(value.as_ref().and_then(marker_of).map(|m| (m, start)))
    }

    /// Hash precisely the bytes we inspected, including the first header.
    /// Keep trailing bytes for the next decoder. Restore will re-check each
    /// individual digest before applying that binding.
    fn inspect_flat<S: BindingSink>(
        &mut self,
        files: &mut dyn fs::FileSystem,
        hash: &mut Sha256,
        entries: &mut S,
    ) -> io::Result<bool> {
        if self.end - self.offset < CHECKPOINT_BLOCK as u64 {
            return Ok(false);
        }
        if self.bytes.len() - self.at < 256 {
            self.refill_block(files)?;
        }
        let Some(FlatBinding {
            name,
            len: n,
            fixed,
        }) = flat_binding(&self.bytes[self.at..])
        else {
            return Ok(false);
        };
        // Preserve symbol interning order before moving to the next binding.
        Sym::from_bytes(b"set");
        Sym::from_bytes(name);
        if n as u64 > self.end - self.offset {
            return Ok(false);
        }
        let mut digest = S::State::default();
        let mut left = n;
        while left > 0 {
            if self.at == self.bytes.len() {
                self.refill_block(files)?;
            }
            let take = left.min(self.bytes.len() - self.at);
            let block = &self.bytes[self.at..self.at + take];
            S::update(&mut digest, block);
            hash.update(block);
            self.at += take;
            self.offset += take as u64;
            left -= take;
        }
        entries.finish(n, digest, fixed);
        Ok(true)
    }
}

#[test]
fn checkpoint_refills_keep_only_the_unread_suffix_and_complete_reads() {
    use fs::{Fault, FileSystem};
    let mut files = fs::SimFs::default();
    let path = Path::new("/blocks");
    let block = CHECKPOINT_BLOCK;
    let bytes: Vec<_> = (0..2 * block + 23).map(|i| (i % 251) as u8).collect();
    fs::publish(&mut files, path, &bytes).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    let end = bytes.len() as u64;
    for keep in [0, 1, 255] {
        let mut cursor = LogCursor::new(fd, 0, end);
        cursor.refill_block(&mut files).unwrap();
        assert!(cursor.bytes == bytes[..block]);
        cursor.at = block - keep;
        cursor.refill_block(&mut files).unwrap();
        assert_eq!(cursor.at, 0);
        assert!(cursor.bytes == bytes[block - keep..2 * block - keep]);
        cursor.at = block;
        cursor.refill_block(&mut files).unwrap();
        assert_eq!(cursor.next_read, end);
        assert_eq!(cursor.bytes, bytes[2 * block - keep..]);
        cursor.at = cursor.bytes.len();
        cursor.refill_block(&mut files).unwrap();
        assert!(cursor.bytes.is_empty());
    }
    let mut cursor = LogCursor::new(fd, block as u64, end + 1);
    cursor.refill_block(&mut files).unwrap();
    cursor.at = block;
    let error = cursor.refill_block(&mut files).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    assert_eq!(cursor.next_read, (2 * block) as u64);

    let mut cursor = LogCursor::new(fd, 0, end);
    cursor.refill_block(&mut files).unwrap();
    cursor.at = block - 1;
    files.fail_nth(Fault::Read, 0);
    let error = cursor.refill_block(&mut files).unwrap_err();
    assert!(error.to_string().contains("injected read failure"));
    assert_eq!(cursor.next_read, block as u64);
    files.close(fd).unwrap();
}

#[test]
fn large_checkpoint_proofs_cross_read_boundaries_without_hiding_io_errors() {
    use super::{GenerationRecord, checkpoint_header, write_lineage};
    use fs::{Fault, FileSystem};
    let path = Path::new("/proofs");
    let mut files = fs::SimFs::default();
    let body = SnapshotRecord::prefix(0).unwrap();
    let mut records = Vec::new();
    for (i, n) in [4083, 0, 4097, 8195].into_iter().enumerate() {
        records.push(GenerationRecord {
            id: [i as u8; 16],
            covered_len: i as u64,
            covered_hash: [42; 32],
            snapshot_hash: (i > 0).then(|| sha256(&body)),
            prefixes: (0..n as u128)
                .map(u128::to_be_bytes)
                .collect::<Vec<_>>()
                .into(),
        });
    }
    let mut bytes = checkpoint_header(4, [9; 16], [3; 16], &records).unwrap();
    let lineage = bytes.len() - 5;
    write_lineage(&records, |chunk| {
        bytes.extend_from_slice(chunk);
        Ok(())
    })
    .unwrap();
    let start = bytes.len();
    bytes.extend_from_slice(&body);
    fs::publish(&mut files, path, &bytes).unwrap();
    let fd = files.open(path, OpenMode::Read).unwrap();
    for end in [0, 7, 8] {
        assert!(
            LogCursor::new(fd, 8, end)
                .read_marker(&mut files)
                .unwrap()
                .is_none()
        );
    }
    files.close(fd).unwrap();
    let scan = |files: &mut fs::SimFs| {
        let fd = files.open(path, OpenMode::Read).unwrap();
        let result = inspect_snapshot(files, fd, path);
        files.close(fd).unwrap();
        result
    };
    for skip in 0..=4 {
        files.fail_nth(Fault::Read, skip);
        let Err(error) = scan(&mut files) else {
            panic!("ignored read failure {skip}");
        };
        assert!(
            error.to_string().contains("injected read failure"),
            "{error}"
        );
        files.clear_faults();
    }
    let version = bytes[lineage];
    bytes[lineage] = 7;
    files.overwrite(path, &bytes);
    files.fail_nth(Fault::Read, 2);
    let Err(error) = scan(&mut files) else {
        panic!("accepted unreadable marker");
    };
    assert!(
        error.to_string().contains("injected read failure"),
        "{error}"
    );
    files.clear_faults();
    bytes[lineage] = version;
    for attr in [0, 1] {
        bytes[lineage - 5] = attr;
        files.overwrite(path, &bytes);
        let (inspection, _) = scan(&mut files).unwrap();
        assert_eq!(inspection.history().unwrap(), &records[..]);
        assert_eq!(inspection.body_start, start);
    }
    bytes[lineage - 5] = 0;
    for (at, value) in [(lineage, 7), (lineage + 5 + 56, 2), (start - 1, 0)] {
        let before = bytes[at];
        bytes[at] = value;
        files.overwrite(path, &bytes);
        if at == start - 1 {
            /*
             * The body digest covers the commit. Prefixes retain their bytes
             * and are matched separately when proving a backup boundary.
             */
            let (inspection, _) = scan(&mut files).unwrap();
            assert_ne!(inspection.history().unwrap(), &records[..]);
        } else {
            assert!(scan(&mut files).is_err());
        }
        bytes[at] = before;
    }
}

#[test]
fn flat_scan_matches_codec_across_block_boundaries() {
    let value = Value::List(
        vec![
            Value::Symbol(crate::Sym::from_bytes(b"set")),
            Value::Symbol(crate::Sym::from_bytes(b"x")),
            Value::Vector(Column::Longs(vec![i64::MIN; 30000].into())),
        ]
        .into(),
    );
    let mut bytes = vec![];
    codec::encode(&value, &mut bytes).unwrap();
    let mut files = fs::SimFs::default();
    let path = Path::new("/scan");
    fs::publish(&mut files, path, &bytes.repeat(2)).unwrap();
    let fd = fs::FileSystem::open(&mut files, path, OpenMode::Read).unwrap();
    let mut cursor = LogCursor::new(fd, 0, 2 * bytes.len() as u64);
    let mut hash = Sha256::new();
    for _ in 0..2 {
        let mut proofs = Vec::new();
        assert!(
            cursor
                .inspect_flat(&mut files, &mut hash, &mut proofs)
                .unwrap()
        );
        assert_eq!(
            proofs.pop(),
            Some(VerifiedBinding {
                len: bytes.len(),
                fixed: Some(FixedPayload {
                    tag: 7,
                    count: NonZeroU32::new(30000).unwrap()
                }),
                digest: sha256(&bytes)
            })
        );
        assert!(cursor.bytes.len() <= CHECKPOINT_BLOCK);
    }
    assert_eq!(&hash.finalize()[..], &sha256(&bytes.repeat(2)));
    bytes[14] = 1;
    assert!(flat_binding(&bytes).is_none());
}

pub(super) fn inspect_snapshot(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
) -> Result<(DetailedInspection, SnapshotBody), QError> {
    scan(files, fd, path, Vec::new())
}

fn scan<S: BindingSink>(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
    mut entries: S,
) -> Result<(DetailedInspection, SnapshotBody<S>), QError> {
    let bad = || log_error(path, "checkpoint: damaged".into());
    let io_err = |e| QError::os(&e).in_frame(path.display().to_string());
    let end = fs::descriptor_len(files, fd).map_err(io_err)?;
    if !has_log_header(&read_fd_prefix(files, fd, 8).map_err(io_err)?) {
        return Err(log_error(path, "log: invalid header".into()));
    }
    let (marker, body_start) = LogCursor::new(fd, 8, end)
        .read_marker(files)
        .map_err(io_err)?
        .ok_or_else(bad)?;
    let prefix = SnapshotRecord::prefix(0).expect("canonical APPLY prefix");
    let count_at = prefix.len() - 4;
    let mut actual = vec![0; prefix.len()];
    let lineage = marker.lineage.as_ref().and_then(|l| l.records.last());
    if let Some(expected) = lineage.and_then(|r| r.snapshot_hash)
        && fill_at(files, fd, body_start, &mut actual).map_err(io_err)? == actual.len()
        && actual[..count_at] == prefix[..count_at]
    {
        if marker.generation == 0 || lineage.map(|r| r.id) != marker.checkpoint {
            return Err(bad());
        }
        let count = u32::from_le_bytes(actual[count_at..].try_into().expect("count")) as usize;
        let mut hash = Sha256::new();
        hash.update(&actual);
        let start = body_start + actual.len() as u64;
        let mut cursor = LogCursor::new(fd, start, end);
        for _ in 0..count {
            if cursor
                .inspect_flat(files, &mut hash, &mut entries)
                .map_err(io_err)?
            {
                continue;
            }
            let at = cursor.offset;
            cursor
                .next_at_depth(files, 2)
                .map_err(io_err)?
                .ok()
                .flatten()
                .ok_or_else(bad)?;
            let n = usize::try_from(cursor.offset - at).map_err(|_| bad())?;
            let bytes = &cursor.bytes[cursor.at - n..cursor.at];
            hash.update(bytes);
            let mut digest = S::State::default();
            S::update(&mut digest, bytes);
            entries.finish(n, digest, None);
        }
        let digest: [u8; 32] = hash.finalize().into();
        if cursor.offset != end || digest != expected {
            return Err(log_error(
                path,
                "checkpoint: snapshot checksum mismatch".into(),
            ));
        }
        let info = LogInspection {
            records: 1,
            valid_end: end,
            len: end,
            generation: marker.generation,
            database: marker.database,
            damage: None,
        };
        return Ok((
            DetailedInspection {
                info,
                body_start: usize::try_from(body_start).map_err(|_| bad())?,
                checkpoint: marker.checkpoint,
                lineage: marker.lineage,
            },
            SnapshotBody::Bindings { start, entries },
        ));
    }
    let bytes = read_fd_prefix(files, fd, end).map_err(io_err)?;
    if bytes.len() as u64 != end {
        return Err(bad());
    }
    let inspection = validate_checkpoint_bytes(&bytes)
        .map_err(|why| log_error(path, format!("checkpoint: {why}")))?;
    Ok((inspection, SnapshotBody::Legacy(bytes)))
}

pub(super) fn checkpoint_metadata(
    files: &mut dyn fs::FileSystem,
    fd: Fd,
    path: &Path,
) -> Result<(DetailedInspection, [u8; 32]), QError> {
    let (inspection, body) = scan(files, fd, path, Metadata)?;
    let hash = match body {
        SnapshotBody::Legacy(bytes) => sha256(&bytes[inspection.body_start..]),
        SnapshotBody::Bindings { .. } => inspection
            .history()
            .and_then(|rows| rows.last())
            .and_then(|r| r.snapshot_hash)
            .expect("verified snapshot"),
    };
    Ok((inspection, hash))
}

#[test]
fn proof_revalidates_exact_bytes_and_length_before_returning_a_mutation() {
    let path = Path::new("/scan");
    let mut files = fs::SimFs::default();
    let mut bytes = vec![];
    let value = Value::List(
        vec![
            Value::Symbol("set".into()),
            Value::Symbol("payload".into()),
            Value::Vector(Column::Longs(vec![i64::MAX; 8193].into())),
        ]
        .into(),
    );
    codec::encode(&value, &mut bytes).unwrap();
    fs::publish(&mut files, path, &bytes).unwrap();
    let fd = fs::FileSystem::open(&mut files, path, OpenMode::Read).unwrap();
    let mut cursor = LogCursor::new(fd, 0, bytes.len() as u64);
    let mut proofs = Vec::new();
    assert!(
        cursor
            .inspect_flat(&mut files, &mut Sha256::new(), &mut proofs)
            .unwrap()
    );
    let proof = proofs.pop().unwrap();
    let mut scratch = vec![];
    assert_eq!(
        proof.read(&mut files, fd, 0, path, &mut scratch).unwrap(),
        (value, bytes.len() as u64)
    );
    assert!(scratch.len() <= CHECKPOINT_BLOCK);
    assert_eq!(
        proof.fixed,
        Some(FixedPayload {
            tag: 7,
            count: NonZeroU32::new(8193).unwrap()
        })
    );
    for at in [0, 12, 20, 21, 22, 27, bytes.len() - 1] {
        bytes[at] ^= 1;
        files.overwrite(path, &bytes);
        let error = proof
            .read(&mut files, fd, 0, path, &mut scratch)
            .unwrap_err();
        assert!(error.text().contains("changed during replay"));
        bytes[at] ^= 1;
    }
    files.overwrite(path, &bytes[..bytes.len() - 1]);
    let error = proof
        .read(&mut files, fd, 0, path, &mut scratch)
        .unwrap_err();
    assert!(error.text().contains("changed during replay"));
}

#[test]
fn metadata_and_replay_verify_the_same_complete_snapshot() {
    use crate::{Database, LogSync, Session, TestHost, fs::FileSystem};
    struct Bytes(usize);
    impl BindingSink for Bytes {
        type State = usize;
        fn update(count: &mut usize, block: &[u8]) {
            *count += block.len();
        }
        fn finish(&mut self, len: usize, count: usize, _: Option<FixedPayload>) {
            assert_eq!(count, len);
            self.0 += count;
        }
    }

    let mut host = TestHost::default();
    let mut db = Database::with_host(Box::new(host.clone()));
    let log = Path::new("/scan");
    db.open_log(log, LogSync::Durable).unwrap();
    db.evaluate(&mut Session::default(), "a:1;b:til 20000;c:`foo")
        .unwrap();
    db.checkpoint().unwrap();
    let path = &super::checkpoint_path(log);
    let fd = host.fs.open(path, OpenMode::Read).unwrap();
    let mut bytes = host.fs.contents(path).unwrap();
    let (meta, hash) = checkpoint_metadata(&mut host.fs, fd, path).unwrap();
    assert_eq!(hash, sha256(&bytes[meta.body_start..]));
    let (_, SnapshotBody::Bindings { start, entries }) =
        scan(&mut host.fs, fd, path, Bytes(0)).unwrap()
    else {
        panic!("expected a checksummed snapshot")
    };
    assert_eq!(entries.0, bytes.len() - start as usize);
    let (_, SnapshotBody::Bindings { entries, .. }) =
        inspect_snapshot(&mut host.fs, fd, path).unwrap()
    else {
        panic!("expected binding proofs")
    };
    assert_eq!(
        entries.iter().map(|b| b.len).sum::<usize>(),
        bytes.len() - start as usize
    );
    for position in [start as usize + 8, bytes.len() / 2, bytes.len() - 1] {
        bytes[position] ^= 1;
        host.fs.overwrite(path, &bytes);
        assert!(checkpoint_metadata(&mut host.fs, fd, path).is_err());
        assert!(inspect_snapshot(&mut host.fs, fd, path).is_err());
        bytes[position] ^= 1;
    }
}

#[test]
fn typed_proofs_require_a_plain_large_vector_and_preserve_its_tag() {
    for column in [
        Column::Longs(vec![1; 8191].into()),
        Column::Floats(vec![1.0; 8192].into()),
        Column::Bools(vec![true; 65536].into()),
        Column::Longs(vec![1; 8192].into()).with_attr(crate::Attr::Sorted),
    ] {
        let expected = matches!(column, Column::Floats(_)).then_some(FixedPayload {
            tag: 9,
            count: NonZeroU32::new(8192).unwrap(),
        });
        let mutation = Value::List(
            vec![
                Value::Symbol("set".into()),
                Value::Symbol("x".into()),
                Value::Vector(column),
            ]
            .into(),
        );
        let mut bytes = vec![];
        codec::encode(&mutation, &mut bytes).unwrap();
        assert_eq!(flat_binding(&bytes).and_then(|f| f.fixed), expected);
    }
}

#[test]
fn verified_flat_columns_restore_exact_bits_with_bounded_scratch() {
    let path = Path::new("/scan");
    let mut random = fastrand::Rng::with_seed(152);
    for tag in [2, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let width = codec::width(tag).unwrap();
        for size in [CHECKPOINT_BLOCK, 2 * CHECKPOINT_BLOCK + 3 * width] {
            let mut payload = vec![0; size];
            random.fill(&mut payload);
            payload[0..8].copy_from_slice(&0xfff8_0000_1234_5678u64.to_le_bytes());
            payload[8..16].copy_from_slice(&(-0.0f64).to_le_bytes());
            let column = codec::column_from(tag, &payload, true).unwrap();
            let mutation = Value::List(
                vec![
                    Value::Symbol("set".into()),
                    Value::Symbol(Sym::from_bytes(b"v\xfe")),
                    Value::Vector(column),
                ]
                .into(),
            );
            let mut bytes = vec![17; 13];
            let start = bytes.len() as u64;
            codec::encode(&mutation, &mut bytes).unwrap();
            let end = bytes.len() as u64;
            let mut files = fs::SimFs::default();
            fs::publish(&mut files, path, &bytes).unwrap();
            let fd = fs::FileSystem::open(&mut files, path, OpenMode::Read).unwrap();
            let mut cursor = LogCursor::new(fd, start, end);
            let mut proofs = Vec::new();
            assert!(
                cursor
                    .inspect_flat(&mut files, &mut Sha256::new(), &mut proofs)
                    .unwrap()
            );
            let proof = proofs.pop().unwrap();
            let mut scratch = vec![];
            let (decoded, next) = proof
                .read(&mut files, fd, start, path, &mut scratch)
                .unwrap();
            assert_eq!(next, end);
            let mut encoded = vec![];
            codec::encode(&decoded, &mut encoded).unwrap();
            assert_eq!(&encoded, &bytes[start as usize..], "tag {tag}");
            assert!(
                scratch.len() <= CHECKPOINT_BLOCK,
                "tag {tag} used {}",
                scratch.len()
            );
            files.fail_nth(fs::Fault::Read, 1);
            let err = proof
                .read(&mut files, fd, start, path, &mut scratch)
                .unwrap_err();
            assert!(err.text().contains("read"), "{err:?}");
            let data = bytes.len() - size;
            for at in [
                start as usize + 12,
                data - 6,
                data - 5,
                data - 4,
                data,
                data + size / 2,
                bytes.len() - 1,
            ] {
                bytes[at] ^= 1;
                files.overwrite(path, &bytes);
                let error = proof
                    .read(&mut files, fd, start, path, &mut scratch)
                    .unwrap_err();
                assert!(error.text().contains("changed during replay"));
                bytes[at] ^= 1;
            }
            files.overwrite(path, &bytes[..bytes.len() - 1]);
            let error = proof
                .read(&mut files, fd, start, path, &mut scratch)
                .unwrap_err();
            assert!(error.text().contains("changed during replay"));
        }
    }
}

#[test]
fn direct_restore_bounds_the_header_and_checks_the_complete_field() {
    for size in [CHECKPOINT_BLOCK - 1, CHECKPOINT_BLOCK, CHECKPOINT_BLOCK + 1] {
        let mut header = b"\0\0\x03\0\0\0\xf5set\0\xf5".to_vec();
        header.resize(size - 7, b'a');
        header.extend([0, 7, 0]);
        header.extend(8192u32.to_le_bytes());
        assert_eq!(header.len(), size);
        assert!(flat_binding(&header[..size - 1]).is_none());
        let binding = flat_binding(&header).unwrap();
        assert_eq!(binding.len, size + CHECKPOINT_BLOCK);
        assert_eq!(binding.name.len(), size - 19);
        assert_eq!(binding.fixed.is_some(), size <= CHECKPOINT_BLOCK);
        header[size - 5] = crate::Attr::Sorted.code();
        assert!(flat_binding(&header).is_none());
    }
}
