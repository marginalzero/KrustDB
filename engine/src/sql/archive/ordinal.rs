//! Sequential equality IDs for columns with repeated values. The first
//! run of a key allocates the next ID. A subsequent run names that ID
//! explicitly. Each frame can be decoded without its predecessors.
use super::{codes::Codes, index::{compress, invalid, write_frames}};
use crate::pool;
use std::{io, path::Path};

pub(super) const VERSION: &[u8; 4] = b"IDS2";

fn suitable(codes: &Codes) -> bool {
    // The relabeling table costs four bytes per distinct value. Avoid
    // it on small inputs, sparse domains and predominantly unique data.
    let n: usize = codes.ids.iter().map(Vec::len).sum();
    if n < 262_144 || !(64..=(1 << 25)).contains(&codes.len) || codes.len > n / 3 {
        return false;
    }
    let mut rows = 0;
    let mut runs = 0;
    for page in &codes.ids {
        let sample = &page[..page.len().min(4096)];
        rows += sample.len();
        runs += 1 + sample.windows(2).filter(|w| w[0] != w[1]).count();
    }
    // Extremely long runs already compress well as ordinary vectors.
    runs * 3 <= rows && runs * 128 >= rows && (codes.len >= 65_536 || runs * 16 <= rows)
}

pub(super) fn save(codes: &Codes, path: &Path, col: usize) -> io::Result<Option<usize>> {
    if !suitable(codes) { return Ok(None); }
    let mut names = vec![u32::MAX; codes.len];
    let mut starts = Vec::with_capacity(codes.ids.len());
    let mut next = 0;
    for page in &codes.ids {
        starts.push(next);
        let mut previous = u32::MAX;
        for &id in page {
            if id == previous { continue; }
            previous = id;
            let name = &mut names[id as usize];
            if *name == u32::MAX {
                *name = next;
                next += 1;
            }
        }
    }
    if next as usize != codes.len { return Ok(None); }
    let frames = pool::collect_parallel(codes.ids.len(), |p| {
        compress(&encode(&codes.ids[p], &names, starts[p]))
    }).into_iter().collect::<io::Result<Vec<_>>>()?;
    let empty = codes.empty.map_or(u32::MAX, |id| names[id as usize]);
    write_frames(path, VERSION, col, next, empty, frames).map(Some)
}

fn encode(ids: &[u32], names: &[u32], start: u32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(ids.len() / 2 + 12);
    bytes.extend_from_slice(&start.to_le_bytes());
    bytes.extend_from_slice(&[0; 4]);
    let mut literals = Vec::new();
    let mut next = start;
    for run in ids.chunk_by(|a, b| a == b) {
        let id = names[run[0] as usize];
        for part in run.chunks(127) {
            if id == next {
                bytes.push(128 | part.len() as u8);
                next += 1;
            } else {
                debug_assert!(id < next);
                bytes.push(part.len() as u8);
                literals.extend_from_slice(&id.to_le_bytes());
            }
        }
    }
    let steps = (bytes.len() - 8) as u32;
    bytes[4..8].copy_from_slice(&steps.to_le_bytes());
    bytes.extend(literals);
    // A sentinel permits a single lookahead on the final implicit run.
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

pub(super) fn read(frame: &[u8], count: usize, domain: usize) -> io::Result<Vec<u32>> {
    let raw = zstd::bulk::decompress(frame, count * 5 + 12)?;
    decode(&raw, count, domain as u32).ok_or_else(invalid)
}

fn decode(raw: &[u8], count: usize, domain: u32) -> Option<Vec<u32>> {
    let mut next = u32::from_le_bytes(raw.get(..4)?.try_into().ok()?);
    let n = u32::from_le_bytes(raw.get(4..8)?.try_into().ok()?) as usize;
    if domain == u32::MAX || next > domain || n > count { return None; }
    let (steps, tail) = raw[8..].split_at_checked(n)?;
    let (values, rem) = tail.as_chunks::<4>();
    if !rem.is_empty() || values.last() != Some(&[0; 4]) { return None; }
    // A fixed-size fill avoids a branch on every short length. Successive
    // writes cover any excess. Discard padding after checking the row count.
    let mut out = vec![0; count + 15];
    let mut pos = 0;
    let mut old = 0;
    for &step in steps {
        let len = usize::from(step & 127);
        let fresh = u32::from(step >> 7);
        let literal = u32::from_le_bytes(*values.get(old)?);
        let id = if fresh == 0 { literal } else { next };
        next += fresh;
        if len == 0 || id >= next || next > domain { return None; }
        old += 1 - fresh as usize;
        out.get_mut(pos..pos + 16)?.fill(id);
        if len > 16 { out.get_mut(pos + 16..pos + len)?.fill(id); }
        pos += len;
    }
    if pos != count || old + 1 != values.len() { return None; }
    out.truncate(count);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinal_frames_preserve_repeated_values_and_long_runs() {
        let mut ids = Vec::new();
        for len in [1, 2, 15, 16, 17, 127, 128, 129, 254, 255, 65_537] {
            ids.extend(std::iter::repeat_n(3, len));
            ids.extend([0, 1, 0, 2]);
        }
        let names = [2, 3, 4, 1];
        let raw = encode(&ids, &names, 2);
        let expected: Vec<_> = ids.iter().map(|&i| names[i as usize]).collect();
        assert_eq!(decode(&raw, ids.len(), 5).unwrap(), expected);
        assert!(decode(&raw, ids.len(), 4).is_none());
        assert!(decode(&raw, ids.len() - 1, 5).is_none());
        assert!(decode(&raw, ids.len() + 1, 5).is_none());
    }

    #[test]
    fn ordinal_frames_reject_invalid_lengths_literals_and_truncated_inputs() {
        let raw = encode(&[1, 1, 0, 1], &[1, 0], 0);
        assert_eq!(decode(&raw, 4, 2).unwrap(), [0, 0, 1, 0]);
        for i in 0..raw.len() { assert!(decode(&raw[..i], 4, 2).is_none()); }
        for (offset, value) in [(0, 3), (4, 5), (8, 128), (8, 255), (9, 0), (10, 129), (11, 2), (15, 1)] {
            let mut corrupt = raw.clone();
            corrupt[offset] = value;
            assert!(decode(&corrupt, 4, 2).is_none());
        }
        let mut extra = raw;
        extra.extend_from_slice(&[0; 4]);
        assert!(decode(&extra, 4, 2).is_none());
    }
}
