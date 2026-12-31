//! Size, encode and validate the ancestor proofs in a checkpoint marker.
use super::{
    CHECKPOINT_BLOCK, CHECKPOINT_MARKER, CheckpointId, DatabaseId, GenerationRecord, HEADER,
    PrefixDigest, marker_lambda,
};
use crate::{QError, Value, codec};
use std::io;

/// Binary version byte for serialized checkpoint lineage payloads.
const LINEAGE_VERSION_V1: u8 = 1;
const LINEAGE_VERSION: u8 = 2;

const HEADER_BYTES: usize = 1 + 4; // Version and record count.
const PREFIX_BYTES: usize = size_of::<PrefixDigest>();
const V1_FIELDS: usize = 16 + 8 + 32 + 4; // ID, length, covered hash, prefix count.
const V2_FIELDS: usize = V1_FIELDS + 1; // Snapshot hash presence flag.
const WITH_SNAPSHOT: usize = V2_FIELDS + 32;
const MAX_LINEAGE_BYTES: usize = i32::MAX as usize;

fn lineage_entry_size(has_snapshot: bool, prefixes: usize) -> Option<usize> {
    let fixed = if has_snapshot {
        WITH_SNAPSHOT
    } else {
        V2_FIELDS
    };
    prefixes.checked_mul(PREFIX_BYTES)?.checked_add(fixed)
}

/*
 * The lineage is a capability-3 byte column. Check its representable
 * length before allocating a marker or starting publication.
 */
fn lineage_size(records: impl Iterator<Item = (bool, usize)>) -> Option<usize> {
    let mut total = HEADER_BYTES;
    for (has_snapshot, count) in records {
        total = total.checked_add(lineage_entry_size(has_snapshot, count)?)?;
        if total > MAX_LINEAGE_BYTES {
            return None;
        }
    }
    Some(total)
}

fn encoded_size(records: &[GenerationRecord]) -> Option<usize> {
    lineage_size(
        records
            .iter()
            .map(|r| (r.snapshot_hash.is_some(), r.prefixes.len())),
    )
}

/// Space occupied by the ancestor proofs in a verified checkpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineageUsage {
    /// The checkpoint generation. A legacy history may start after generation zero.
    pub generation: u64,
    pub generations_retained: usize,
    /// Length of the byte column as stored, including its version and count.
    pub stored_bytes: usize,
    /// Space left after encoding those proofs in the current writer format.
    /// Zero if converting a legacy history would already exhaust the limit.
    pub remaining_bytes: usize,
    pub latest_prefixes: usize,
    /// Cost of another generation with the latest retained prefix count.
    pub next_bytes_at_latest_count: usize,
}

#[derive(Clone, Debug)]
pub(super) struct DecodedLineage {
    pub(super) records: Vec<GenerationRecord>,
    stored_bytes: usize,
}

impl DecodedLineage {
    pub(super) fn from_bytes(raw: &[u8], generation: u64) -> Option<Self> {
        Some(Self {
            records: decode_lineage(raw, generation)?,
            stored_bytes: raw.len(),
        })
    }

    pub(super) fn usage(&self, generation: u64) -> LineageUsage {
        let size = encoded_size(&self.records);
        let latest_prefixes = self.records.last().map_or(0, |r| r.prefixes.len());
        LineageUsage {
            generation,
            generations_retained: self.records.len(),
            stored_bytes: self.stored_bytes,
            remaining_bytes: size.map_or(0, |n| MAX_LINEAGE_BYTES - n),
            latest_prefixes,
            next_bytes_at_latest_count: lineage_entry_size(true, latest_prefixes)
                .expect("prefixes fit in the decoded byte column"),
        }
    }
}

pub(super) fn checkpoint_header(
    generation: u64,
    database: DatabaseId,
    checkpoint: CheckpointId,
    lineage: &[GenerationRecord],
) -> Result<Vec<u8>, QError> {
    let length = encoded_size(lineage).ok_or_else(crate::ops::limit)?;
    let mut out = HEADER.to_vec();
    let attr = crate::Attr::None;
    codec::list_header(0, attr, 5, 3, &mut out).map_err(QError::from_text)?;
    for item in [
        marker_lambda(CHECKPOINT_MARKER),
        Value::Long(generation as i64),
        Value::Guid(database),
        Value::Guid(checkpoint),
    ] {
        codec::encode_at(&item, &mut out, 1, 3).map_err(QError::from_text)?;
    }
    codec::list_header(4, attr, length as u64, 3, &mut out).map_err(QError::from_text)?;
    out.push(LINEAGE_VERSION);
    out.extend((lineage.len() as u32).to_le_bytes());
    Ok(out)
}

pub(super) fn write_lineage(
    lineage: &[GenerationRecord],
    mut emit: impl FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut out = Vec::with_capacity(CHECKPOINT_BLOCK);
    for rec in lineage {
        if out.len() + WITH_SNAPSHOT > CHECKPOINT_BLOCK {
            emit(&out)?;
            out.clear();
        }
        out.extend_from_slice(&rec.id);
        out.extend(rec.covered_len.to_le_bytes());
        out.extend_from_slice(&rec.covered_hash);
        match rec.snapshot_hash {
            Some(hash) => {
                out.push(1);
                out.extend_from_slice(&hash);
            }
            None => out.push(0),
        }
        out.extend((rec.prefixes.len() as u32).to_le_bytes());
        let mut prefixes = rec.prefixes.as_ref();
        while !prefixes.is_empty() {
            let room = (CHECKPOINT_BLOCK - out.len()) / PREFIX_BYTES;
            let (block, rest) = prefixes.split_at(room.min(prefixes.len()));
            out.extend_from_slice(block.as_flattened());
            if !rest.is_empty() {
                emit(&out)?;
                out.clear();
            }
            prefixes = rest;
        }
    }
    if !out.is_empty() {
        emit(&out)?;
    }
    Ok(())
}

fn decode_lineage(mut bytes: &[u8], generation: u64) -> Option<Vec<GenerationRecord>> {
    use std::io::Read;
    let read = Reader {
        left: bytes.len(),
        fill: |out: &mut [u8]| bytes.read_exact(out),
    };
    read.decode(generation).ok()
}

enum Failure {
    Malformed,
    Read(io::Error),
}

/// Decode exactly one declared byte vector. Check all counts against
/// this boundary before allocating, including when a snapshot follows it.
struct Reader<F> {
    left: usize,
    fill: F,
}

impl<F: FnMut(&mut [u8]) -> io::Result<()>> Reader<F> {
    fn bytes(&mut self, out: &mut [u8]) -> Result<(), Failure> {
        self.left = self.left.checked_sub(out.len()).ok_or(Failure::Malformed)?;
        (self.fill)(out).map_err(Failure::Read)
    }

    fn field<const N: usize>(&mut self) -> Result<[u8; N], Failure> {
        let mut out = [0; N];
        self.bytes(&mut out)?;
        Ok(out)
    }

    fn decode(mut self, generation: u64) -> Result<Vec<GenerationRecord>, Failure> {
        use Failure::Malformed;
        let [version] = self.field()?;
        let minimum_record = match version {
            LINEAGE_VERSION_V1 => V1_FIELDS,
            LINEAGE_VERSION => V2_FIELDS,
            _ => return Err(Malformed),
        };
        let count = u32::from_le_bytes(self.field()?) as usize;
        if count as u64 > generation || count > self.left / minimum_record {
            return Err(Malformed);
        }
        let mut records = Vec::new();
        records.try_reserve_exact(count).map_err(|_| Malformed)?;
        for _ in 0..count {
            let id = self.field()?;
            let covered_len = u64::from_le_bytes(self.field()?);
            let covered_hash = self.field()?;
            let snapshot_hash = if version == LINEAGE_VERSION {
                match self.field()? {
                    [0] => None,
                    [1] => Some(self.field()?),
                    _ => return Err(Malformed),
                }
            } else {
                None
            };
            let count = u32::from_le_bytes(self.field()?) as usize;
            if count > self.left / PREFIX_BYTES {
                return Err(Malformed);
            }
            let mut prefixes = Vec::new();
            prefixes.try_reserve_exact(count).map_err(|_| Malformed)?;
            prefixes.resize(count, [0; PREFIX_BYTES]);
            self.bytes(prefixes.as_flattened_mut())?;
            records.push(GenerationRecord {
                id,
                covered_len,
                covered_hash,
                snapshot_hash,
                prefixes: prefixes.into(),
            });
        }
        if self.left != 0 {
            return Err(Malformed);
        }
        Ok(records)
    }
}

/// The first four items are ordinary IPC values. Only the final byte vector
/// needs special handling to avoid buffering the entire history.
pub(super) struct MarkerHeader {
    fields: super::ParsedMarker,
    pub(super) header_len: usize,
    pub(super) stored_bytes: usize,
}

impl MarkerHeader {
    pub(super) fn parse(block: &[u8]) -> Option<Self> {
        let mut input = block.strip_prefix(&[0, 0, 5, 0, 0, 0])?;
        let mut item = |tag| {
            if input.first().copied()? != tag {
                return None;
            }
            let (value, n) = codec::decode_at(input, true, 1).ok()?;
            input = &input[n..];
            Some(value)
        };
        let fields =
            super::checkpoint_fields(&[item(100)?, item(0xf9)?, item(0xfe)?, item(0xfe)?])?;
        let length = input.strip_prefix(&[4, 0])?;
        let stored_bytes = u32::from_le_bytes(length.get(..4)?.try_into().ok()?) as usize;
        Some(Self {
            fields,
            header_len: block.len() - length.len() + 4,
            stored_bytes,
        })
    }

    pub(super) fn read(
        self,
        fill: impl FnMut(&mut [u8]) -> io::Result<()>,
    ) -> io::Result<Option<super::ParsedMarker>> {
        let reader = Reader {
            left: self.stored_bytes,
            fill,
        };
        match reader.decode(self.fields.generation) {
            Ok(records) => Ok(Some(super::ParsedMarker {
                lineage: Some(DecodedLineage {
                    records,
                    stored_bytes: self.stored_bytes,
                }),
                ..self.fields
            })),
            Err(Failure::Malformed) => Ok(None),
            Err(Failure::Read(error)) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{marker_of, prefix_digest, sha256};
    use super::*;
    use crate::Column;
    use std::sync::Arc;

    #[test]
    fn backup_rechecks_the_whole_marker_and_accepts_older_encodings() {
        let history = [GenerationRecord {
            id: [3; 16],
            covered_len: 20,
            covered_hash: [4; 32],
            snapshot_hash: None,
            prefixes: vec![[6; 16]; 8193].into(),
        }];
        let mut bytes = checkpoint_header(1, [1; 16], [3; 16], &history).unwrap();
        let version = bytes.len() - HEADER_BYTES;
        write_lineage(&history, |block| {
            bytes.extend_from_slice(block);
            Ok(())
        })
        .unwrap();
        let inspection = super::super::inspect_detailed(&bytes);
        assert_eq!(inspection.history().unwrap(), history);
        assert!(inspection.matches_source_marker(&bytes));
        for offset in [
            0,
            version - 7,
            version - 4,
            version,
            version + 1,
            version + HEADER_BYTES,
            CHECKPOINT_BLOCK,
            bytes.len() - 1,
        ] {
            bytes[offset] ^= 1;
            assert!(!inspection.matches_source_marker(&bytes), "{offset}");
            bytes[offset] ^= 1;
        }
        for end in [0, 7, version, CHECKPOINT_BLOCK, bytes.len() - 1] {
            assert!(!inspection.matches_source_marker(&bytes[..end]));
        }
        bytes.push(0);
        assert!(!inspection.matches_source_marker(&bytes));
        bytes.pop();

        bytes[version - 5] = 1;
        assert!(inspection.matches_source_marker(&bytes));
        bytes[version - 5] = 0;
        bytes[version] = LINEAGE_VERSION_V1;
        bytes.remove(version + HEADER_BYTES + 16 + 8 + 32);
        let length = (bytes.len() - version) as u32;
        bytes[version - 4..version].copy_from_slice(&length.to_le_bytes());
        let legacy = super::super::inspect_detailed(&bytes);
        assert_eq!(legacy.history().unwrap(), history);
        assert!(legacy.matches_source_marker(&bytes));
        bytes[CHECKPOINT_BLOCK] ^= 1;
        assert!(!legacy.matches_source_marker(&bytes));
    }

    #[test]
    fn lineage_stream_has_checked_lengths_and_keeps_v1_and_v2_proofs() {
        assert_eq!(lineage_size(std::iter::once((true, usize::MAX))), None);
        assert_eq!(lineage_size(std::iter::repeat_n((true, 4097), 32714)), None);
        assert_eq!(
            lineage_size(std::iter::repeat_n((true, 4097), 32713)),
            Some(5 + 32713 * 65645)
        );
        let entry = GenerationRecord {
            id: [3; 16],
            covered_len: 402,
            covered_hash: [4; 32],
            snapshot_hash: Some([9; 32]),
            prefixes: vec![[6; 16]; 4097].into(),
        };
        let entries = [
            GenerationRecord {
                snapshot_hash: None,
                ..entry.clone()
            },
            entry,
        ];
        assert!(Arc::ptr_eq(&entries[0].prefixes, &entries[1].prefixes));
        let mut bytes = checkpoint_header(2, [1; 16], [3; 16], &entries).unwrap();
        let start = bytes.len() - 5;
        write_lineage(&entries, |block| {
            assert!(block.len() <= CHECKPOINT_BLOCK);
            bytes.extend_from_slice(block);
            Ok(())
        })
        .unwrap();
        assert_eq!(bytes.len() - start, 5 + 61 + 93 + 2 * 4097 * 16);
        let (value, used) = codec::decode(&bytes[8..], true).unwrap();
        assert_eq!(used + 8, bytes.len());
        let lineage = marker_of(&value).unwrap().lineage.unwrap();
        assert_eq!(lineage.records, entries);
        let usage = lineage.usage(2);
        assert_eq!(usage.stored_bytes, bytes.len() - start);
        assert_eq!(
            usage.remaining_bytes,
            MAX_LINEAGE_BYTES - usage.stored_bytes
        );
        assert_eq!(usage.next_bytes_at_latest_count, 65645);
        assert_eq!(
            usage.remaining_bytes / usage.next_bytes_at_latest_count,
            32711
        );
    }

    #[test]
    fn legacy_lineage_counts_the_version_flag_added_on_rewrite() {
        let mut raw = vec![LINEAGE_VERSION_V1];
        raw.extend(1u32.to_le_bytes());
        raw.extend([3; 16]);
        raw.extend(0u64.to_le_bytes());
        raw.extend(sha256(&[]));
        raw.extend(1u32.to_le_bytes());
        raw.extend(prefix_digest(&[]));
        let marker = Value::List(
            vec![
                marker_lambda(CHECKPOINT_MARKER),
                Value::Long(1),
                Value::Guid([1; 16]),
                Value::Guid([3; 16]),
                Value::Vector(Column::Bytes(raw.into())),
            ]
            .into(),
        );
        let usage = marker_of(&marker).unwrap().lineage.unwrap().usage(1);
        assert_eq!(usage.stored_bytes, 5 + 60 + 16);
        assert_eq!(
            usage.remaining_bytes,
            MAX_LINEAGE_BYTES - usage.stored_bytes - 1
        );
        assert_eq!(usage.latest_prefixes, 1);
        assert_eq!(usage.next_bytes_at_latest_count, 93 + 16);
    }

    #[test]
    fn lineage_requires_exact_fields_and_keeps_prefix_order() {
        let mut encoded = vec![2, 1, 0, 0, 0];
        encoded.extend([17; 16]);
        encoded.extend([1, 2, 3, 4, 5, 6, 7, 8]);
        encoded.extend([34; 32]);
        let flag = encoded.len();
        encoded.push(1);
        encoded.extend([51; 32]);
        let count = encoded.len();
        encoded.extend([3, 0, 0, 0]);
        encoded.extend([68; 16]);
        encoded.extend([17; 16]);
        encoded.extend([68; 16]);
        let entries = decode_lineage(&encoded, 9).unwrap();
        assert_eq!(
            entries,
            [GenerationRecord {
                id: [17; 16],
                covered_len: 0x0807_0605_0403_0201,
                covered_hash: [34; 32],
                snapshot_hash: Some([51; 32]),
                prefixes: vec![[68; 16], [17; 16], [68; 16]].into(),
            }]
        );
        let header = checkpoint_header(9, [12; 16], [17; 16], &entries).unwrap();
        let mut again = header[header.len() - 5..].to_vec();
        write_lineage(&entries, |block| {
            again.extend_from_slice(block);
            Ok(())
        })
        .unwrap();
        assert_eq!(encoded, again);
        for end in 0..encoded.len() {
            assert!(decode_lineage(&encoded[..end], 9).is_none(), "{end}");
        }
        assert!(decode_lineage(&encoded, 0).is_none());
        for (offset, bad) in [(0, 3), (1, 4), (flag, 2), (count, 2), (count + 3, 255)] {
            let mut damaged = encoded.clone();
            damaged[offset] = bad;
            assert!(decode_lineage(&damaged, 9).is_none(), "{offset}");
        }
        encoded.push(0);
        assert!(decode_lineage(&encoded, 9).is_none());
    }

    #[test]
    fn lineage_keeps_whole_prefixes_at_write_boundaries() {
        let entry = |count: usize, snapshot_hash| GenerationRecord {
            id: [1; 16],
            covered_len: 0,
            covered_hash: [2; 32],
            snapshot_hash,
            prefixes: (0..count)
                .map(|n| (n as u128).to_le_bytes())
                .collect::<Vec<_>>()
                .into(),
        };
        let records = [
            entry(4093, None),
            entry(8192, Some([4; 32])),
            entry(0, None),
        ];
        let mut bytes = vec![LINEAGE_VERSION, 3, 0, 0, 0];
        let mut lengths = Vec::new();
        write_lineage(&records, |block| {
            lengths.push(block.len());
            bytes.extend_from_slice(block);
            Ok(())
        })
        .unwrap();
        assert_eq!(lengths, [65533, 65533, 65536, 173]);
        assert_eq!(decode_lineage(&bytes, 3).unwrap(), records);
    }

    #[test]
    fn lineage_stops_emitting_after_the_first_failed_block() {
        let entry = GenerationRecord {
            id: [1; 16],
            covered_len: 0,
            covered_hash: [2; 32],
            snapshot_hash: None,
            prefixes: vec![[3; 16]; 4097].into(),
        };
        let mut blocks = 0;
        let err = write_lineage(&[entry.clone(), entry.clone(), entry], |block| {
            assert!(!block.is_empty() && block.len() <= CHECKPOINT_BLOCK);
            blocks += 1;
            if blocks == 2 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
        assert_eq!(blocks, 2);
    }
}
