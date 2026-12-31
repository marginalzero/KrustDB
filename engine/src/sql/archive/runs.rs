//! Optional lossless input for integer columns with long runs. The last
//! row of each run is exclusive. Runs never cross a source partition.
use super::{Archive, Batch, Numbers, Result, index::{self, compress, frames, invalid, write_frames}};
use crate::pool;
use std::{fs, io, path::Path, sync::Arc};

#[derive(Clone, Copy)]
pub(super) struct Run {
    pub(super) end: u32,
    pub(super) value: i32,
}

pub(super) struct Runs {
    data: Vec<Run>,
    offsets: Vec<usize>,
}

fn encode<T: Copy + Eq + Into<i64>>(xs: &[T], limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut value = xs[0];
    for (i, &x) in xs.iter().enumerate().skip(1) {
        if value == x { continue; }
        if out.len() / 8 >= limit { return None; }
        out.extend_from_slice(&(i as u32).to_le_bytes());
        out.extend_from_slice(&(value.into() as i32).to_le_bytes());
        value = x;
    }
    out.extend_from_slice(&(xs.len() as u32).to_le_bytes());
    out.extend_from_slice(&(value.into() as i32).to_le_bytes());
    Some(out)
}

// For byte-valued columns, store three byte planes of run lengths
// followed by the values. The upper length bytes are usually zero and
// compress together. Each partition has at most one million rows.
fn byte_runs(part: &[u8]) -> Vec<u8> {
    let count = part.len() / 8;
    let mut bytes = vec![0; count * 4];
    let (low, rest) = bytes.split_at_mut(count);
    let (middle, rest) = rest.split_at_mut(count);
    let (high, values) = rest.split_at_mut(count);
    let mut start = 0;
    for (i, rec) in part.as_chunks::<8>().0.iter().enumerate() {
        let end = u32::from_le_bytes(rec[..4].try_into().unwrap());
        let [a, b, c, top] = (end - start).to_le_bytes();
        debug_assert_eq!(top, 0);
        low[i] = a;
        middle[i] = b;
        high[i] = c;
        values[i] = rec[4];
        start = end;
    }
    bytes
}

pub(super) fn build(dest: &Path, col: usize, batches: &[Batch]) -> io::Result<u8> {
    let rows: usize = batches.iter().map(|b| b.len).sum();
    if rows < 65_536 { return Ok(0); }
    let mut changes = 0;
    let mut sampled = 0;
    for b in batches {
        let page = b.page(col);
        let (lo, hi) = page.bounds.unwrap();
        if lo < i32::MIN as i64 || hi > i32::MAX as i64 { return Ok(0); }
        let n = b.len.min(4096);
        changes += 1 + (1..n).filter(|&i| page.values.get(i) != page.values.get(i - 1)).count();
        sampled += n;
    }
    if changes > sampled / 12 { return Ok(0); }
    // The sample is only a cost estimate. Check the actual number of
    // runs and bound temporary memory even for a badly skewed column.
    let limit = rows / 32;
    let emitted = std::sync::atomic::AtomicUsize::new(0);
    let parts = pool::collect_parallel(batches.len(), |p| {
        use std::sync::atomic::Ordering::Relaxed;
        let left = limit.checked_sub(emitted.load(Relaxed))?;
        if left == 0 { return None; }
        let values = &batches[p].page(col).values;
        let bytes = match values {
            Numbers::Byte(v) => encode(v, left),
            Numbers::Short(v) => encode(v, left),
            Numbers::Int(v) => encode(v, left),
            Numbers::Long(v) => encode(v, left),
        }?;
        let n = bytes.len() / 8;
        if emitted.fetch_add(n, Relaxed) + n > limit { return None; }
        Some(bytes)
    });
    let Some(parts) = parts.into_iter().collect::<Option<Vec<_>>>() else { return Ok(0) };
    let count = parts.iter().map(Vec::len).sum::<usize>() / 8;
    let compact = count >= 8192 && batches.iter().all(|b| {
        let (lo, hi) = b.page(col).bounds.unwrap();
        lo >= 0 && hi <= 255 && b.len < 1 << 24
    });
    let (tag, frames) = if compact {
        let frames = pool::collect_parallel(parts.len(), |i| compress(&byte_runs(&parts[i])));
        (b"RUN2", frames.into_iter().collect::<io::Result<Vec<_>>>()?)
    } else {
        (b"RUN1", vec![compress(&parts.concat())?])
    };
    let flag = if count <= rows / 512 { index::RUNS | index::CLUSTERED } else { index::RUNS };
    write_frames(&dest.join(format!("{col}.runs")), tag, col, rows as u32, count as u32, frames)?;
    Ok(flag)
}

impl Runs {
    fn read(path: &Path, col: usize, rows: &[usize], ranges: &[(i64, i64)]) -> io::Result<Self> {
        let file = fs::read(path)?;
        if file.starts_with(b"RUN2") {
            return Self::read_byte_runs(&file, col, rows, ranges);
        }
        let (total, n, parts) = frames(&file, b"RUN1", col, 1)?;
        if total as usize != rows.iter().sum::<usize>() || n < rows.len() as u32 || n > total / 32 {
            return Err(invalid());
        }
        let raw = zstd::bulk::decompress(parts[0], n as usize * 8)?;
        if raw.len() != n as usize * 8 { return Err(invalid()); }
        let mut records = raw.as_chunks::<8>().0.iter();
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut data = Vec::with_capacity(n as usize);
        for (&len, &(lo, hi)) in rows.iter().zip(ranges) {
            offsets.push(data.len());
            let mut start = 0;
            while start < len {
                let rec = records.next().ok_or_else(invalid)?;
                let end = u32::from_le_bytes(rec[..4].try_into().unwrap());
                let value = i32::from_le_bytes(rec[4..].try_into().unwrap());
                if end as usize <= start || end as usize > len || !(lo..=hi).contains(&i64::from(value)) {
                    return Err(invalid());
                }
                data.push(Run { end, value });
                start = end as usize;
            }
        }
        if records.next().is_some() { return Err(invalid()); }
        offsets.push(data.len());
        Ok(Self { data, offsets })
    }

    // A frame per partition lets workers decode directly into disjoint
    // slices. Bound every slice by the remaining validated record count.
    fn read_byte_runs(file: &[u8], col: usize, rows: &[usize], ranges: &[(i64, i64)]) -> io::Result<Self> {
        let (total, n, parts) = frames(file, b"RUN2", col, rows.len())?;
        if total as usize != rows.iter().sum::<usize>() || n < rows.len() as u32 || n > total / 32 {
            return Err(invalid());
        }
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut data = vec![Run { end: 0, value: 0 }; n as usize];
        let mut tail = data.as_mut_slice();
        let mut slices = Vec::with_capacity(rows.len());
        for (&len, frame) in rows.iter().zip(&parts) {
            let size = zstd::zstd_safe::get_frame_content_size(frame).ok().flatten().ok_or_else(invalid)?;
            if size == 0 || size % 4 != 0 || size / 4 > len as u64 { return Err(invalid()); }
            offsets.push(n as usize - tail.len());
            let (dst, rest) = tail.split_at_mut_checked((size / 4) as usize).ok_or_else(invalid)?;
            slices.push(std::sync::Mutex::new(dst));
            tail = rest;
        }
        if !tail.is_empty() { return Err(invalid()); }
        offsets.push(n as usize);
        let decoded = pool::collect_parallel(parts.len(), |p| {
            let mut dst = slices[p].lock().unwrap();
            let len = dst.len();
            let raw = zstd::bulk::decompress(parts[p], len * 4)?;
            if raw.len() != len * 4 { return Err(invalid()); }
            let (lo, hi) = ranges[p];
            let mut end = 0;
            for (i, run) in dst.iter_mut().enumerate() {
                let length = u32::from_le_bytes([raw[i], raw[len + i], raw[2 * len + i], 0]);
                let value = i32::from(raw[3 * len + i]);
                end += length;
                if length == 0 || end as usize > rows[p] || !(lo..=hi).contains(&i64::from(value)) {
                    return Err(invalid());
                }
                *run = Run { end, value };
            }
            if end as usize != rows[p] { return Err(invalid()); }
            Ok(())
        });
        decoded.into_iter().collect::<io::Result<()>>()?;
        Ok(Self { data, offsets })
    }

    pub(super) fn part(&self, p: usize) -> &[Run] {
        &self.data[self.offsets[p]..self.offsets[p + 1]]
    }

    // Balance by run count, not by original row count. One partition
    // may have most of the transitions in the entire column.
    pub(super) fn chunks(&self, parts: &[usize]) -> Vec<(usize, u32, &[Run])> {
        let mut chunks = Vec::new();
        for &p in parts {
            let mut start = 0;
            for chunk in self.part(p).chunks(8192) {
                chunks.push((p, start, chunk));
                start = chunk.last().unwrap().end;
            }
        }
        chunks
    }

    pub(super) fn size(&self) -> usize {
        self.data.capacity() * size_of::<Run>() + self.offsets.capacity() * size_of::<usize>()
    }
}

impl Archive {
    pub(super) fn read_runs(&mut self, col: usize) -> Result<Arc<Runs>> {
        self.tick = self.tick.wrapping_add(1);
        if let Some((runs, age)) = self.runs.get_mut(&col) {
            *age = self.tick;
            return Ok(runs.clone());
        }
        let path = self.root.join("scan").join(format!("{col}.runs"));
        let ranges = &self.index.as_ref().unwrap().ranges[col];
        let runs = Arc::new(Runs::read(&path, col, &self.rows, ranges).map_err(|e| format!("{}: {e}", path.display()))?);
        if self.reserve(runs.size()) { self.runs.insert(col, (runs.clone(), self.tick)); }
        Ok(runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_run_frames_reject_bad_lengths_values_and_surplus_records() {
        let dir = tempfile::tempdir().unwrap();
        let read = |file: &str, n: u32, a: &[u8], b: &[u8]| {
            let path = dir.path().join(file);
            write_frames(&path, b"RUN2", 2, 128, n, vec![compress(a).unwrap(), compress(b).unwrap()]).unwrap();
            Runs::read(&path, 2, &[64, 64], &[(1, 3), (4, 7)])
        };
        let a = [64, 0, 0, 2];
        let b = [64, 0, 0, 5];
        let valid = read("valid", 2, &a, &b).unwrap();
        assert_eq!(valid.part(0)[0].value, 2);
        assert_eq!(valid.part(1)[0].end, 64);
        assert!(read("zero", 2, &[0, 0, 0, 2], &b).is_err());
        assert!(read("too-long", 2, &a, &[64, 1, 0, 5]).is_err());
        assert!(read("too-short", 2, &a, &[63, 0, 0, 5]).is_err());
        assert!(read("value", 2, &a, &[64, 0, 0, 3]).is_err());
        assert!(read("alignment", 2, &a, &[64, 0, 0]).is_err());
        assert!(read("trailing", 3, &a, &b).is_err());
        assert!(read("excess", 2, &a, &[32, 32, 0, 0, 0, 0, 5, 6]).is_err());
    }
}
