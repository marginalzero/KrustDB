//! Prepare the record and emit its bytes. The parent owns the journal,
//! namespace changes, synchronization and rollback of the complete request.
use super::{CHECKPOINT_BLOCK, SnapshotRecord, stream_flat_column};
#[cfg(test)]
use crate::fs::OpenMode;
use crate::{
    Column, Value, codec,
    fs::{self, Fd},
};
use std::io;
#[cfg(test)]
use std::path::Path;

/// A preflighted APPLY record. Keep the immutable columns shared until the
/// append finishes, even for mapped payloads and NaN bits.
pub(super) struct PreparedCommit(Body);

enum Body {
    Wire(Vec<u8>),
    Stream {
        parts: Vec<ColumnPart>,
        suffix: Vec<u8>,
        scratch: Vec<u8>,
        len: u64,
    },
}

/// Metadata up to the next payload, in mutation order.
struct ColumnPart {
    prefix: Vec<u8>,
    column: Column,
}

enum Assignment<'a> {
    Scalar,
    Fixed {
        args: &'a [Value],
        column: &'a Column,
        size: usize,
    },
}

impl<'a> Assignment<'a> {
    fn check(mutation: &'a Value) -> Option<Self> {
        let Value::List(args) = mutation else {
            return None;
        };
        let [Value::Symbol(set), Value::Symbol(name), value] = &args[..] else {
            return None;
        };
        if !set.eq_str("set") || name.as_bytes().contains(&0) || args.attr() != crate::Attr::None {
            return None;
        }
        /*
         * Fixed-width atoms encode their native bits. Symbols and enums
         * retain the full round-trip and domain checks.
         */
        if matches!(value.type_code(), -19..=-12 | -10..=-1) {
            return Some(Self::Scalar);
        }
        let Value::Vector(column) = value else {
            return None;
        };
        if column.attr() != crate::Attr::None || !matches!(column.type_code(), 1..=19) {
            return None;
        }
        let size = column
            .len()
            .checked_mul(codec::width(column.type_code() as u8)?)?;
        (size >= CHECKPOINT_BLOCK).then_some(Self::Fixed { args, column, size })
    }
}

impl PreparedCommit {
    pub(super) fn wire(bytes: Vec<u8>) -> Self {
        Self(Body::Wire(bytes))
    }

    /// Preflight every header and exact byte count before touching the log.
    /// The common scalar-only path does not allocate any stream metadata.
    pub(super) fn streamed(mutations: &[Value]) -> Option<Self> {
        let mut parts = Vec::new();
        let mut header = Vec::new();
        let mut len = 0usize;
        let mut start = 0;
        for (i, mutation) in mutations.iter().enumerate() {
            let Assignment::Fixed { args, column, size } = Assignment::check(mutation)? else {
                continue;
            };
            let mut prefix = if parts.is_empty() {
                SnapshotRecord::prefix(mutations.len())?
            } else {
                Vec::new()
            };
            for m in &mutations[start..i] {
                codec::encode_at(m, &mut prefix, 2, 3).ok()?;
            }
            codec::list_header(0, crate::Attr::None, 3, 3, &mut prefix).ok()?;
            for arg in &args[..2] {
                codec::encode_at(arg, &mut prefix, 3, 3).ok()?;
            }
            header.clear();
            codec::list_header(
                column.type_code() as u8,
                column.attr(),
                column.len() as u64,
                3,
                &mut header,
            )
            .ok()?;
            len = len
                .checked_add(prefix.len())?
                .checked_add(header.len())?
                .checked_add(size)?;
            parts.push(ColumnPart {
                prefix,
                column: column.clone(),
            });
            start = i + 1;
        }
        if parts.is_empty() {
            return None;
        }
        let mut suffix = Vec::new();
        for m in &mutations[start..] {
            codec::encode_at(m, &mut suffix, 2, 3).ok()?;
        }
        len = len.checked_add(suffix.len())?;
        let scratch = Vec::with_capacity(CHECKPOINT_BLOCK);
        Some(Self(Body::Stream {
            parts,
            suffix,
            scratch,
            len: len as u64,
        }))
    }

    pub(super) fn write(self, files: &mut dyn fs::FileSystem, fd: Fd) -> io::Result<u64> {
        match self.0 {
            Body::Wire(bytes) => {
                fs::write_all(files, fd, &bytes)?;
                Ok(bytes.len() as u64)
            }
            Body::Stream {
                parts,
                suffix,
                mut scratch,
                len,
            } => {
                for part in parts {
                    fs::write_all(files, fd, &part.prefix)?;
                    stream_flat_column(&part.column, &mut scratch, &mut |block| {
                        fs::write_all(files, fd, block)
                    })?;
                }
                fs::write_all(files, fd, &suffix)?;
                Ok(len)
            }
        }
    }
}

#[test]
fn streamed_metadata_requires_canonical_sets_and_large_vectors() {
    let set = |name: &[u8], value| {
        Value::List(
            vec![
                Value::Symbol("set".into()),
                Value::Symbol(crate::Sym::from_bytes(name)),
                value,
            ]
            .into(),
        )
    };
    let large = set(
        b"v",
        Value::Vector(Column::Floats(
            vec![f64::from_bits(0x7ff8_0000_0000_1234); 8192].into(),
        )),
    );
    let scalar = set(b".ns.\x80", Value::Long(i64::MIN));
    let other = set(
        b"t",
        Value::Vector(Column::Timestamps(vec![i64::MAX; 8193].into())),
    );
    for (count, values) in [
        (1, vec![scalar.clone(), large.clone()]),
        (1, vec![large.clone(), scalar.clone()]),
        (1, vec![scalar.clone(), large.clone(), scalar.clone()]),
        (1, vec![large.clone(), set(b"z", Value::Int(3))]),
        (
            2,
            vec![large.clone(), other.clone(), set(b"z", Value::Int(3))],
        ),
        (2, vec![large.clone(), large.clone()]),
        (
            2,
            vec![
                scalar.clone(),
                large.clone(),
                scalar.clone(),
                other.clone(),
                scalar.clone(),
            ],
        ),
        (3, vec![large.clone(), other.clone(), large.clone()]),
    ] {
        let Body::Stream {
            parts, suffix, len, ..
        } = PreparedCommit::streamed(&values).unwrap().0
        else {
            panic!("expected a streamed record")
        };
        assert_eq!(parts.len(), count);
        let mut prefix = vec![];
        for part in parts {
            prefix.extend_from_slice(&part.prefix);
            stream_flat_column(&part.column, &mut Vec::new(), &mut |block| {
                prefix.extend_from_slice(block);
                Ok(())
            })
            .unwrap();
        }
        prefix.extend_from_slice(&suffix);
        let mut reference = SnapshotRecord::prefix(values.len()).unwrap();
        for m in &values {
            codec::encode_at(m, &mut reference, 2, 3).unwrap();
        }
        assert_eq!(prefix, reference);
        assert_eq!(len, reference.len() as u64);
    }
    let small = set(b"s", Value::Vector(Column::Longs(vec![1; 8191].into())));
    for values in [
        vec![],
        vec![small.clone(), scalar.clone()],
        vec![scalar],
        vec![large.clone(), small, other.clone()],
        vec![
            large.clone(),
            other.clone(),
            set(b"bad\0name", Value::Long(1)),
        ],
        vec![
            large.clone(),
            other.clone(),
            set(b"z", Value::Symbol("a".into())),
        ],
        vec![
            large.clone(),
            other.clone(),
            set(
                b"s",
                Value::Vector(Column::Symbols(vec!["x".into(); 65536].into())),
            ),
        ],
        vec![
            large.clone(),
            other,
            set(
                b"s",
                Value::Vector(Column::Longs(vec![1; 8192].into()).with_attr(crate::Attr::Sorted)),
            ),
        ],
        vec![large.clone(), set(b"z", Value::Symbol("a".into()))],
        vec![large.clone(), set(b"z", Value::Unit)],
        vec![
            large.clone(),
            set(b"z", Value::List(vec![Value::Int(3)].into())),
        ],
        vec![large, set(b"bad\0name", Value::Long(1))],
    ] {
        assert!(PreparedCommit::streamed(&values).is_none());
    }
}

#[test]
fn streamed_columns_match_the_codec_across_types_and_block_boundaries() {
    let mut random = fastrand::Rng::with_seed(157);
    let mut mutations = Vec::new();
    for tag in [1, 2, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let w = codec::width(tag).unwrap();
        let mut bytes = vec![0; CHECKPOINT_BLOCK + w * random.usize(0..300)];
        random.fill(&mut bytes);
        if tag == 1 {
            for b in &mut bytes {
                *b &= 1;
            }
        }
        let column = codec::column_from(tag, &bytes, true).unwrap();
        let name = crate::Sym::from_bytes(&[b'.', b'n', b'.', 0x80 + tag]);
        mutations.push(Value::List(
            vec![
                Value::Symbol("set".into()),
                Value::Symbol(name),
                Value::Vector(column),
            ]
            .into(),
        ));
    }
    let mut reference = SnapshotRecord::prefix(mutations.len()).unwrap();
    for m in &mutations {
        codec::encode_at(m, &mut reference, 2, 3).unwrap();
    }
    let record = PreparedCommit::streamed(&mutations).unwrap();
    let mut files = fs::SimFs::default();
    let path = Path::new("/commit");
    let fd = fs::FileSystem::open(&mut files, path, OpenMode::CreateNew).unwrap();
    let written = record.write(&mut files, fd).unwrap();
    assert_eq!(written, reference.len() as u64);
    assert_eq!(files.contents(path).unwrap(), reference);
}

#[test]
fn the_writer_owns_its_input_and_leaves_sync_to_the_log() {
    use crate::{Items, fs::FileSystem};

    let mut original: Items<i64> = vec![3; 8193].into();
    let mut expected = SnapshotRecord::prefix(1).unwrap();
    let streamed = {
        let mutation = Value::List(
            vec![
                Value::Symbol("set".into()),
                Value::Symbol("v".into()),
                Value::Vector(Column::Longs(original.clone())),
            ]
            .into(),
        );
        codec::encode_at(&mutation, &mut expected, 2, 3).unwrap();
        PreparedCommit::streamed(&[mutation]).unwrap()
    };
    original.make_mut()[0] = 81;
    for record in [streamed, PreparedCommit::wire(expected.clone())] {
        let mut files = fs::SimFs::default();
        let path = Path::new("/commit");
        fs::publish(&mut files, path, b"start").unwrap();
        let fd = files.open(path, OpenMode::ReadWrite).unwrap();
        files.fail_next(fs::Fault::SyncFile);
        let written = record.write(&mut files, fd).unwrap();
        assert_eq!(written, expected.len() as u64);
        assert_eq!(
            files.contents(path).unwrap(),
            [b"start".as_slice(), &expected].concat()
        );
        assert!(files.sync_file(fd).is_err());
        files.crash();
        assert_eq!(files.contents(path).unwrap(), b"start");
    }
}

#[test]
fn fixed_atom_metadata_preserves_bits_and_byte_order_around_multiple_columns() {
    use crate::fs::FileSystem;

    let set = |name: &[u8], value| {
        Value::List(
            vec![
                Value::Symbol("set".into()),
                Value::Symbol(crate::Sym::from_bytes(name)),
                value,
            ]
            .into(),
        )
    };
    let mut random = fastrand::Rng::with_seed(34820);
    let mut mutations = Vec::new();
    for tag in [1, 2, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let w = codec::width(tag).unwrap();
        for n in 1..=4 {
            let mut raw = vec![0; w];
            match n {
                1 => random.fill(&mut raw),
                2 => raw.fill(0xff),
                3 => raw[w - 1] = 128,
                _ => {}
            }
            if tag == 1 {
                raw[0] &= 1;
            }
            let atom = codec::atom_from(tag, &raw, true).unwrap();
            mutations.push(set(&[b'm', 0x80 + tag, n], atom));
        }
        if tag == 4 || tag == 13 {
            mutations.push(set(
                &[b'v', 0x80 + tag],
                Value::Vector(Column::Longs(vec![9; 8193].into())),
            ));
        }
    }
    let mut expected = SnapshotRecord::prefix(mutations.len()).unwrap();
    for m in &mutations {
        codec::encode_at(m, &mut expected, 2, 3).unwrap();
    }
    let record = PreparedCommit::streamed(&mutations).expect("fixed metadata should stream");
    let mut files = fs::SimFs::default();
    let path = Path::new("/commit");
    let fd = files.open(path, OpenMode::CreateNew).unwrap();
    assert_eq!(record.write(&mut files, fd).unwrap(), expected.len() as u64);
    let bytes = files.contents(path).unwrap();
    assert_eq!(bytes, expected);
    let (Value::List(decoded), used) = codec::decode(&bytes, true).unwrap() else {
        panic!()
    };
    assert_eq!(used, bytes.len());
    assert!(decoded[1].identical(&Value::List(mutations.into())));
}
