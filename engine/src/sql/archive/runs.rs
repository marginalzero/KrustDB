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
    let raw = parts.concat();
    let count = raw.len() / 8;
    let packed = compress(&raw)?;
    let flag = if count <= rows / 512 { index::RUNS | index::CLUSTERED } else { index::RUNS };
    write_frames(&dest.join(format!("{col}.runs")), b"RUN1", col, rows as u32, count as u32, vec![packed])?;
    Ok(flag)
}

impl Runs {
    fn read(path: &Path, col: usize, rows: &[usize], ranges: &[(i64, i64)]) -> io::Result<Self> {
        let file = fs::read(path)?;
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
