//! Optional lossless input for integer columns with long runs. The last
//! row of each run is exclusive. Runs never cross a source partition.
use super::{Archive, Batch, Numbers, Result, index::{self, compress, frames, invalid, write_frames}};
use crate::{encoded::BlockKey, fs::{FileSystem, RealFs}, pool};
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
        lo >= 0 && hi <= 255 && b.len < 1 << 23
    });
    let mut flag = if count <= rows / 512 { index::RUNS | index::CLUSTERED } else { index::RUNS };
    let (tag, frames) = if compact && let Some(common) = common_byte(&parts, rows, count) {
        let result = pool::collect_parallel(parts.len(), |p| split_sparse(&parts[p], common));
        let (mut data, positions): (Vec<_>, Vec<_>) = result.into_iter().collect::<io::Result<Vec<_>>>()?.into_iter().unzip();
        data.extend(positions);
        flag |= index::EXCEPTIONS;
        (b"RUN3", data)
    } else if compact {
        let frames = pool::collect_parallel(parts.len(), |i| compress(&byte_runs(&parts[i])));
        (b"RUN2", frames.into_iter().collect::<io::Result<Vec<_>>>()?)
    } else {
        (b"RUN1", vec![compress(&parts.concat())?])
    };
    write_frames(&dest.join(format!("{col}.runs")), tag, col, rows as u32, count as u32, frames)?;
    Ok(flag)
}

// Use a sparse byte column only when its explicit values will take
// less space than one byte per run. The histogram is not persisted.
fn common_byte(parts: &[Vec<u8>], rows: usize, runs: usize) -> Option<u8> {
    let mut weights = [0usize; 256];
    for part in parts {
        let mut prev = 0;
        for rec in part.as_chunks::<8>().0 {
            let end = u32::from_le_bytes(rec[..4].try_into().unwrap());
            weights[rec[4] as usize] += (end - prev) as usize;
            prev = end;
        }
    }
    let (value, &weight) = weights.iter().enumerate().max_by_key(|(_, n)| *n)?;
    (rows - weight + 2 * parts.len() < runs).then_some(value as u8)
}

// Keep the first occurrence of the common byte and every other value
// in physical order. This preserves the order of first occurrences for
// grouped counts without reading any run positions. The header names
// the common byte. The high length bit marks runs of that byte.
fn split_sparse(part: &[u8], common: u8) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let n = part.len() / 8;
    let mut lengths = byte_runs(part);
    let mut values = vec![common];
    let mut seen = false;
    for i in 0..n {
        let value = lengths[3 * n + i];
        if value == common {
            if !seen { values.push(common); seen = true; }
            lengths[2 * n + i] |= 128;
        } else {
            let len = u32::from_le_bytes([lengths[i], lengths[n + i], lengths[2 * n + i], 0]);
            values.resize(values.len() + len as usize, value);
        }
    }
    Ok((compress(&values)?, compress(&lengths[..3 * n])?))
}

fn sparse_values(frame: &[u8], rows: usize, (lo, hi): (i64, i64)) -> io::Result<Vec<u8>> {
    let data = zstd::bulk::decompress(frame, rows + 1)?;
    let (&common, values) = data.split_first().ok_or_else(invalid)?;
    if values.is_empty() { return Err(invalid()); }
    let (min, max) = super::simd::minmax_u8(values);
    let marker = memchr::memchr(common, values);
    if i64::from(min) < lo || i64::from(max) > hi
        || (values.len() < rows && marker.is_none())
        || marker.is_some_and(|i| memchr::memchr(common, &values[i + 1..]).is_some())
    {
        return Err(invalid());
    }
    Ok(data)
}

impl Runs {
    fn read(path: &Path, col: usize, rows: &[usize], ranges: &[(i64, i64)]) -> io::Result<Self> {
        let file = fs::read(path)?;
        if file.starts_with(b"RUN2") || file.starts_with(b"RUN3") {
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
        let sparse = file.starts_with(b"RUN3");
        let (tag, width, extra) = if sparse { (b"RUN3", 3, rows.len()) } else { (b"RUN2", 4, 0) };
        let (total, n, all) = frames(file, tag, col, rows.len() + extra)?;
        let (values, parts) = all.split_at(extra);
        if total as usize != rows.iter().sum::<usize>() || n < rows.len() as u32 || n > total / 32 {
            return Err(invalid());
        }
        let mut offsets = Vec::with_capacity(rows.len() + 1);
        let mut data = vec![Run { end: 0, value: 0 }; n as usize];
        let mut tail = data.as_mut_slice();
        let mut slices = Vec::with_capacity(rows.len());
        for (&len, frame) in rows.iter().zip(parts) {
            let size = zstd::zstd_safe::get_frame_content_size(frame).ok().flatten().ok_or_else(invalid)?;
            if size == 0 || size % width != 0 || size / width > len as u64 { return Err(invalid()); }
            offsets.push(n as usize - tail.len());
            let (dst, rest) = tail.split_at_mut_checked((size / width) as usize).ok_or_else(invalid)?;
            slices.push(std::sync::Mutex::new(dst));
            tail = rest;
        }
        if !tail.is_empty() { return Err(invalid()); }
        offsets.push(n as usize);
        let decoded = pool::collect_parallel(parts.len(), |p| {
            let mut dst = slices[p].lock().unwrap();
            let len = dst.len();
            let size = len * width as usize;
            let raw = zstd::bulk::decompress(parts[p], size)?;
            if raw.len() != size { return Err(invalid()); }
            let (lo, hi) = ranges[p];
            let data = if sparse { sparse_values(values[p], rows[p], ranges[p])? } else { Vec::new() };
            let mut next = usize::from(sparse);
            let mut seen = false;
            let mut end = 0;
            for (i, run) in dst.iter_mut().enumerate() {
                let high = raw[2 * len + i];
                let length = u32::from_le_bytes([raw[i], raw[len + i], high & 127, 0]);
                if length == 0 || (!sparse && high >= 128) { return Err(invalid()); }
                let value = if !sparse {
                    raw[3 * len + i]
                } else if high >= 128 {
                    if !seen {
                        if data.get(next) != Some(&data[0]) { return Err(invalid()); }
                        seen = true;
                        next += 1;
                    }
                    data[0]
                } else {
                    let span = data.get(next..next + length as usize).ok_or_else(invalid)?;
                    if span[0] == data[0] || !span.iter().all(|&v| v == span[0]) { return Err(invalid()); }
                    next += span.len();
                    span[0]
                };
                let value = i32::from(value);
                end += length;
                if end as usize > rows[p] || !(lo..=hi).contains(&i64::from(value)) {
                    return Err(invalid());
                }
                *run = Run { end, value };
            }
            if end as usize != rows[p] || next != data.len() { return Err(invalid()); }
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
    pub(super) fn map_exceptions<T: Send>(
        &self, col: usize, parts: &[usize], reduce: impl Fn(usize, u8, &[u8], usize) -> T + Sync,
    ) -> Result<Vec<T>> {
        let path = self.root.join("scan").join(format!("{col}.runs"));
        // Only the initial value frames are needed. Eager read-ahead
        // for the whole file would also fetch every position frame.
        let mut fs = RealFs::new();
        let file = fs.map(&path).map_err(|e| e.to_string())?;
        let (total, runs, data) = frames(file.bytes(), b"RUN3", col, self.rows.len() * 2).map_err(|e| e.to_string())?;
        if total as usize != self.rows.iter().sum::<usize>() || (runs as usize) < self.rows.len() || runs > total / 32 {
            return Err(invalid().to_string());
        }
        let ranges = &self.index.as_ref().unwrap().ranges[col];
        // A small number of pages may contain most of the exceptions.
        // Claim the largest frames first. The reductions preserve the
        // source partition explicitly and never depend on task order.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut order = parts.to_vec();
        order.sort_unstable_by_key(|&p| std::cmp::Reverse(data[p].len()));
        let next = AtomicUsize::new(0);
        let hits = pool::collect_parallel(order.len(), |_| {
            let p = order[next.fetch_add(1, Ordering::Relaxed)];
            let key = BlockKey { path: path.clone(), version: 0, block: p };
            let (page, _) = self.blocks.get_or_decode(key, || sparse_values(data[p], self.rows[p], ranges[p]))?;
            let exceptions = &page[1..];
            Ok::<_, io::Error>(reduce(p, page[0], exceptions, self.rows[p] - exceptions.len()))
        });
        hits.into_iter().collect::<io::Result<_>>().map_err(|e| e.to_string())
    }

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

// Record the exclusive ends without testing for any particular value.
// Compare adjacent bytes in fixed-size groups, emitting only transitions.
fn byte_transitions(input: &[u8], limit: usize) -> Option<Vec<Run>> {
    let mut runs = Vec::new();
    let mut start = 0;
    while start + 32 < input.len() {
        let window = &input[start..=start + 32];
        let mut mask = 0u32;
        for j in 0..32 { mask |= u32::from(window[j] != window[j + 1]) << j; }
        while mask != 0 {
            let at = start + mask.trailing_zeros() as usize;
            runs.push(Run { end: at as u32 + 1, value: i32::from(input[at]) });
            mask &= mask - 1;
        }
        if runs.len() >= limit { return None; }
        start += 32;
    }
    for i in start..input.len() {
        if input.get(i + 1) != Some(&input[i]) {
            runs.push(Run { end: i as u32 + 1, value: i32::from(input[i]) });
        }
    }
    (runs.len() <= limit).then_some(runs)
}

impl Archive {
    /// For a highly compressible ordinary byte column, retain the complete
    /// physical runs instead of a dense page per partition. The file-size
    /// sample only controls dispatch. Every retained run comes from decoded
    /// input or a partition known to be constant.
    pub(super) fn byte_runs(&mut self, col: usize, parts: &[usize]) -> Result<Option<Arc<Runs>>> {
        if self.index.is_some() || self.constrained || parts.is_empty() { return Ok(None); }
        if let Some((runs, age)) = self.runs.get_mut(&col) {
            self.tick = self.tick.wrapping_add(1);
            *age = self.tick;
            return Ok(Some(runs.clone()));
        }
        let total: usize = self.rows.iter().sum();
        if total < 262_144 || self.capacity < total / 2 || parts.len() * 2 < self.rows.len()
            || parts.iter().any(|&p| self.pages.contains_key(&(p, col)))
        {
            return Ok(None);
        }
        let Some(stats) = &self.statistics else { return Ok(None); };
        let bounds = &stats[col].ranges;
        let mut active = vec![false; self.rows.len()];
        for &p in parts { active[p] = true; }
        if bounds.iter().enumerate().any(|(p, &(lo, hi))| lo < 0 || hi > 255 || (lo != hi && !active[p])) {
            return Ok(None);
        }
        let path = |p: usize| self.root.join(p.to_string()).join(col.to_string());
        for i in [0, parts.len() / 2, parts.len() - 1] {
            let p = parts[i];
            if !fs::metadata(path(p)).is_ok_and(|m| m.len() <= self.rows[p] as u64 / 32) {
                return Ok(None);
            }
        }
        use std::sync::atomic::{AtomicUsize, Ordering};
        let max_runs = total / 32;
        let emitted = AtomicUsize::new(0);
        let next = AtomicUsize::new(0);
        let workers = pool::query_threads(0).min(self.rows.len());
        let results = pool::collect_parallel(workers, |_| {
            let mut scratch = Arc::default();
            let mut found = Vec::new();
            loop {
                let p = next.fetch_add(1, Ordering::Relaxed);
                if p >= self.rows.len() { break; }
                let rows = self.rows[p];
                let (lo, hi) = bounds[p];
                let runs = if lo == hi {
                    vec![Run { end: rows as u32, value: lo as i32 }]
                } else {
                    let Some(limit) = max_runs.checked_sub(emitted.load(Ordering::Relaxed)) else { return Ok(None); };
                    let file = path(p);
                    let bytes = match crate::encoded::byte_buffer(&mut RealFs::scan(), &file, rows, &mut scratch)
                        .map_err(|e| format!("{}: {e}", file.display()))?
                    {
                        Some(x) => x,
                        None => {
                            let Numbers::Byte(x) = super::Page::numbers(&file, rows)? else { return Ok(None); };
                            x
                        }
                    };
                    let Some(records) = byte_transitions(&bytes, limit.min(rows.div_ceil(2))) else { return Ok(None); };
                    records
                };
                if emitted.fetch_add(runs.len(), Ordering::Relaxed) + runs.len() > max_runs { return Ok(None); }
                found.push((p, runs));
            }
            Ok::<_, String>(Some(found))
        });
        let results = results.into_iter().collect::<Result<Vec<_>>>()?;
        let Some(chunks) = results.into_iter().collect::<Option<Vec<_>>>() else { return Ok(None); };
        let mut pages: Vec<_> = chunks.into_iter().flatten().collect();
        pages.sort_unstable_by_key(|v| v.0);
        let mut data = Vec::with_capacity(emitted.load(Ordering::Relaxed));
        let mut offsets = Vec::with_capacity(pages.len() + 1);
        for (_, part) in pages {
            offsets.push(data.len());
            data.extend(part);
        }
        offsets.push(data.len());
        let runs = Arc::new(Runs { data, offsets });
        self.tick = self.tick.wrapping_add(1);
        if self.reserve(runs.size()) { self.runs.insert(col, (runs.clone(), self.tick)); }
        Ok(Some(runs))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_transitions_rebuild_the_column_across_lanes_and_tails() {
        for n in [1, 31, 32, 33, 64, 65, 66, 1025, 100_007] {
            for step in [1, 3, 32, 64, 327] {
                let data: Vec<_> = (0..n).map(|i| ((i / step) % 256) as u8).collect();
                let runs = byte_transitions(&data, n).unwrap();
                let mut at = 0;
                for run in &runs {
                    assert!(run.end as usize > at);
                    assert!(data[at..run.end as usize].iter().all(|&b| i32::from(b) == run.value));
                    at = run.end as usize;
                }
                assert_eq!(at, n);
                assert!(byte_transitions(&data, runs.len() - 1).is_none());
            }
        }
    }

    #[test]
    fn sparse_frames_keep_first_occurrences_and_reject_inconsistent_positions() {
        let dir = tempfile::tempdir().unwrap();
        let read = |file: &str, stream: &[u8], lengths: &[u8]| {
            let path = dir.path().join(file);
            let parts = vec![compress(stream).unwrap(), compress(lengths).unwrap()];
            write_frames(&path, b"RUN3", 0, 200, 4, parts).unwrap();
            Runs::read(&path, 0, &[200], &[(1, 4)])
        };
        let lengths = [2, 65, 1, 132, 0, 0, 0, 0, 0, 128, 0, 128];
        let stream = [3, 4, 4, 3, 1];
        let valid = read("valid", &stream, &lengths).unwrap();
        let runs: Vec<_> = valid.part(0).iter().map(|r| (r.end, r.value)).collect();
        assert_eq!(runs, [(2, 4), (67, 3), (68, 1), (200, 3)]);
        assert!(read("no-marker", &[3, 4, 4, 1], &lengths).is_err());
        assert!(read("two-markers", &[3, 4, 4, 3, 1, 3], &lengths).is_err());
        assert!(read("misplaced", &[3, 4, 4, 1, 3], &lengths).is_err());
        assert!(read("inconsistent", &[3, 4, 1, 3, 1], &lengths).is_err());
        assert!(read("extra", &[3, 4, 4, 3, 1, 1], &lengths).is_err());
        assert!(read("range", &[3, 4, 4, 3, 5], &lengths).is_err());
        let mut broken = lengths;
        broken[9] = 0;
        assert!(read("missing-run", &stream, &broken).is_err());
        let mut broken = lengths;
        broken[1] -= 1;
        assert!(read("short", &stream, &broken).is_err());
    }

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
