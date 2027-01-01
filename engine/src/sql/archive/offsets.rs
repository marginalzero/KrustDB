//! Delta-compressed copies of dictionary offsets. Readers that need
//! only offsets can open one file across all partitions. The original
//! q vectors remain available for random lookups and full dictionaries.
use super::{Batch, Dictionary, Page, Result, index::{compress, frames, invalid, write_frames}};
use crate::pool;
use std::{io, path::Path};

const VERSION: &[u8; 4] = b"OFF1";

pub(super) fn build(dir: &Path, col: usize, batches: &[Batch]) -> io::Result<bool> {
    let dict = |b: usize| batches[b].page(col).text.as_ref().unwrap();
    let entries: usize = (0..batches.len()).map(|i| dict(i).len()).sum();
    let rows: usize = batches.iter().map(|b| b.len).sum();
    if entries < 262_144 || entries < rows / 32 { return Ok(false); }
    let data = pool::collect_parallel(batches.len(), |i| {
        compress(&encode(&dict(i).offsets))
    }).into_iter().collect::<io::Result<Vec<_>>>()?;
    write_frames(&dir.join(format!("{col}.offsets")), VERSION, col, rows as u32, entries as u32, data)?;
    Ok(true)
}

fn encode(offsets: &[i32]) -> Vec<u8> {
    let n = offsets.len() - 1;
    let mut bytes = vec![0; 8 + n];
    bytes[..4].copy_from_slice(&(n as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&offsets[n].to_le_bytes());
    for (i, pair) in offsets.windows(2).enumerate() {
        let delta = pair[1] - pair[0];
        bytes[8 + i] = delta.min(255) as u8;
        if delta >= 255 { bytes.extend_from_slice(&delta.to_le_bytes()); }
    }
    bytes
}

fn decode(bytes: &[u8], rows: usize) -> Option<Vec<i32>> {
    let n = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let size = i32::from_le_bytes(bytes.get(4..8)?.try_into().ok()?);
    if n == 0 || n > rows || size < 0 { return None; }
    let (deltas, extra) = bytes[8..].split_at_checked(n)?;
    let (long, rem) = extra.as_chunks::<4>();
    if !rem.is_empty() { return None; }
    let mut large = long.iter();
    let mut offsets = Vec::with_capacity(n + 1);
    let mut offset = 0i32;
    offsets.push(0);
    for &byte in deltas {
        let delta = if byte == 255 {
            let value = i32::from_le_bytes(*large.next()?);
            if value < 255 { return None; }
            value
        } else { i32::from(byte) };
        offset = offset.checked_add(delta)?;
        offsets.push(offset);
    }
    (offset == size && large.next().is_none()).then_some(offsets)
}

pub(super) fn parts<'a>(input: &'a [u8], col: usize, rows: &[usize]) -> io::Result<Vec<&'a [u8]>> {
    let (total, entries, parts) = frames(input, VERSION, col, rows.len())?;
    if total as usize != rows.iter().sum::<usize>() || entries > total || (entries as usize) < rows.len() {
        return Err(invalid());
    }
    Ok(parts)
}

pub(super) fn page(path: &Path, rows: usize, frame: &[u8]) -> Result<Page> {
    let values = Page::numbers(path, rows)?;
    let raw = zstd::bulk::decompress(frame, rows * 5 + 8).map_err(|e| e.to_string())?;
    let offsets = decode(&raw, rows).ok_or("invalid dictionary offset frame")?;
    if !values.valid_ids(offsets.len() - 1) { return Err("inconsistent dictionary".into()); }
    Ok(Page::from_validated(values, Some(Dictionary { offsets: offsets.into(), bytes: None })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delta_offsets_round_trip_empty_short_and_large_entries() {
        let source = [0, 0, 1, 255, 510, 766, 20_000, 20_000, i32::MAX];
        let data = encode(&source);
        assert_eq!(decode(&data, 8).unwrap(), source);
        assert!(decode(&data, 7).is_none());
        for end in 0..data.len() { assert!(decode(&data[..end], 8).is_none()); }
        for (pos, new) in [(4, 0), (8, 255), (9, 3), (16, 254), (19, 128)] {
            let mut broken = data.clone();
            broken[pos] = new;
            assert!(decode(&broken, 8).is_none());
        }
        let mut extra = data;
        extra.extend_from_slice(&[0; 4]);
        assert!(decode(&extra, 8).is_none());
    }
}
