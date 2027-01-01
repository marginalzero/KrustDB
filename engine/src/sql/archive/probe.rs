//! Optional partition Bloom filters for broad, repeated integer keys.
//! A clear bit excludes a partition. Every surviving row is still
//! compared with the original integer, including on a hash collision.
use super::{Archive, Batch, Numbers, Page, Result, index::{self, compress, invalid, read_selected_frames, write_frames}};
use crate::pool;
use std::{io, path::Path};

const STRIPES: usize = 4096;
const VERSION: &[u8; 4] = b"BLM1";

// This mixing function and bit layout are part of the on-disk format.
// A key addresses one 64-bit word and sets four positions within it.
#[inline]
fn signature(value: i64, width: usize) -> (usize, u64) {
    let hash = crate::fast_hash::mix64(value as u64);
    let bit = |at: u32| 1u64 << ((hash >> at) & 63);
    (hash as usize & (width - 1), bit(16) | bit(22) | bit(28) | bit(34))
}

fn words(rows: &[usize]) -> Option<usize> {
    let n: usize = rows.iter().sum();
    if rows.len() < 4 || n < 262_144 { return None; }
    let width = (rows.iter().max()?.next_power_of_two() / 16).max(STRIPES);
    let bytes = width.checked_mul(rows.len())?.checked_mul(8)?;
    (bytes <= n && bytes <= 256 << 20).then_some(width)
}

fn fill(out: &mut [u64], values: &Numbers) {
    let mut visit = |value| {
        let (i, mask) = signature(value, out.len());
        out[i] |= mask;
    };
    macro_rules! scan {
        ($xs:expr) => {{
            for group in $xs.chunks(8) {
                let first = group[0];
                visit(i64::from(first));
                if group.iter().all(|&x| x == first) { continue; }
                for &x in &group[1..] {
                    if x != first { visit(i64::from(x)); }
                }
            }
        }};
    }
    match values {
        Numbers::Byte(xs) => scan!(xs),
        Numbers::Short(xs) => scan!(xs),
        Numbers::Int(xs) => scan!(xs),
        Numbers::Long(xs) => scan!(xs),
    }
}

pub(super) fn build(root: &Path, col: usize, rows: &[usize], batches: &[Batch]) -> io::Result<bool> {
    let Some(width) = words(rows) else { return Ok(false); };
    if !batches.iter().any(|b| matches!(b.page(col).values, Numbers::Long(_))) { return Ok(false); }
    let masks = pool::collect_parallel(batches.len(), |p| {
        let mut mask = vec![0u64; width];
        fill(&mut mask, &batches[p].page(col).values);
        mask
    });
    // Keep neighboring words together across partitions. A lookup
    // reads only one independently checksummed stripe per distinct key.
    let band = width / STRIPES;
    let frames = pool::collect_parallel(STRIPES, |i| {
        let mut data = Vec::with_capacity(band * masks.len() * 8);
        for part in &masks {
            for word in &part[i * band..(i + 1) * band] { data.extend_from_slice(&word.to_le_bytes()); }
        }
        compress(&data)
    }).into_iter().collect::<io::Result<Vec<_>>>()?;
    write_frames(&root.join(format!("{col}.bloom")), VERSION, col, rows.len() as u32, width as u32, frames)?;
    Ok(true)
}

fn probe(root: &Path, col: usize, rows: &[usize], values: &[i64]) -> io::Result<Vec<bool>> {
    let width = words(rows).ok_or_else(invalid)?;
    let band = width / STRIPES;
    let mut points: Vec<_> = values.iter().map(|&x| signature(x, width)).collect();
    points.sort_unstable();
    let groups: Vec<_> = points.chunk_by(|a, b| a.0 / band == b.0 / band).collect();
    let wanted: Vec<_> = groups.iter().map(|g| g[0].0 / band).collect();
    let path = root.join("scan").join(format!("{col}.bloom"));
    let (parts, stored, frames) = read_selected_frames(&path, VERSION, col, STRIPES, &wanted)?;
    if parts as usize != rows.len() || stored as usize != width { return Err(invalid()); }
    let mut live = vec![false; rows.len()];
    let size = rows.len() * band * 8;
    for (group, frame) in groups.iter().zip(&frames) {
        let data = zstd::bulk::decompress(frame, size)?;
        if data.len() != size { return Err(invalid()); }
        for (needed, part) in live.iter_mut().zip(data.chunks_exact(band * 8)) {
            *needed |= group.iter().any(|&(word, mask)| {
                let pos = (word % band) * 8;
                u64::from_le_bytes(part[pos..pos + 8].try_into().unwrap()) & mask == mask
            });
        }
    }
    Ok(live)
}

// The ordinary reader has no on-disk filter. On broad integer probes
// it can keep at most one column's sketches, charged to the same cache
// as decoded inputs. An absent page mask can never exclude a row.
pub(super) struct Cached {
    col: usize,
    pages: Vec<Vec<u64>>,
}

impl Cached {
    pub(super) fn size(&self) -> usize {
        self.pages.capacity() * size_of::<Vec<u64>>()
            + self.pages.iter().map(|p| p.capacity() * 8).sum::<usize>()
    }
}

impl Archive {
    pub(super) fn has_filter(&self, col: usize) -> bool {
        if self.columns[col].1 { return false; }
        if let Some(index) = &self.index { return index.columns[col] & index::BLOOM != 0; }
        if self.constrained { return false; }
        let Some(stats) = &self.statistics else { return false; };
        let Some(width) = words(&self.rows) else { return false; };
        width * self.rows.len() * 8 <= self.capacity / 4
            && stats[col].ranges.iter().any(|&(lo, hi)| hi.abs_diff(lo) > u64::from(u32::MAX))
    }

    pub(super) fn possible_parts(&mut self, col: usize, values: &[i64]) -> Result<Option<Vec<bool>>> {
        if !(1..=32).contains(&values.len()) || !self.has_filter(col) { return Ok(None); }
        if self.index.is_some() {
            return probe(&self.root, col, &self.rows, values).map(Some)
                .map_err(|e| format!("integer partition filter: {e}"));
        }
        let width = words(&self.rows).unwrap();
        let points: Vec<_> = values.iter().map(|&x| signature(x, width)).collect();
        let possible = |page: &[u64]| page.is_empty() || points.iter().any(|&(word, mask)| page[word] & mask == mask);
        if self.probe.as_ref().is_none_or(|cached| cached.col != col) {
            let bounds = &self.statistics.as_ref().unwrap()[col].ranges;
            let overlap = |p: usize| {
                let (lo, hi) = bounds[p];
                lo != hi && values.iter().any(|x| (lo..=hi).contains(x))
            };
            if (0..self.rows.len()).filter(|&p| overlap(p)).count() < self.rows.len().div_ceil(2) {
                return Ok(None);
            }
            // Recycle the decoded integers on each worker. The mask does
            // not need a second pass computing per-block min/max pairs.
            use std::sync::atomic::{AtomicUsize, Ordering};
            use crate::fs::RealFs;
            let next = AtomicUsize::new(0);
            // The caller will immediately fetch possible pages. Keep
            // some complete inputs while they are in hand, bounding
            // temporary ownership even when every partition survives.
            let held = AtomicUsize::new(0);
            let largest = self.rows.iter().copied().max().unwrap();
            let limit = (self.capacity / 4).min(128 << 20) / (largest * 8 + largest.div_ceil(super::BLOCK_ROWS) * 16);
            let workers = pool::query_threads(0).min(self.rows.len());
            let chunks = pool::collect_parallel(workers, |_| {
                let mut scratch = std::sync::Arc::default();
                let mut found = Vec::new();
                loop {
                    let p = next.fetch_add(1, Ordering::Relaxed);
                    if p >= self.rows.len() { break; }
                    if !overlap(p) { continue; }
                    let mut loaded = None;
                    let values = match self.pages.get(&(p, col)) {
                        Some((page, _)) if page.window.is_none() => &page.values,
                        _ => {
                            let path = self.root.join(p.to_string()).join(col.to_string());
                            let rows = self.rows[p];
                            let buf = crate::encoded::long_buffer(&mut RealFs::scan(), &path, rows, &mut scratch)
                                .map_err(|e| format!("{}: {e}", path.display()))?;
                            loaded.insert(match buf {
                                Some(xs) => Numbers::Long(xs),
                                None => Page::load(&path, rows, false, false)?.values,
                            })
                        }
                    };
                    let mut bits = vec![0; width];
                    fill(&mut bits, values);
                    let keep = loaded.filter(|v| {
                        scratch.capacity() <= v.size() + 16 && possible(&bits)
                            && held.fetch_add(1, Ordering::Relaxed) < limit
                    }).map(|v| Page::from_validated(v, None));
                    found.push((p, bits, keep));
                }
                Ok::<_, String>(found)
            });
            let mut pages = vec![Vec::new(); self.rows.len()];
            self.tick = self.tick.wrapping_add(1);
            for chunk in chunks {
                for (p, bits, input) in chunk? {
                    pages[p] = bits;
                    if let Some(page) = input && !self.pages.contains_key(&(p, col)) && self.reserve(page.size()) {
                        self.pages.insert((p, col), (std::sync::Arc::new(page), self.tick));
                    }
                }
            }
            let next = Cached { col, pages };
            if let Some(old) = self.probe.take() { self.used -= old.size(); }
            if !self.reserve(next.size()) { return Ok(None); }
            self.probe = Some(next);
        }
        let cached = self.probe.as_ref().unwrap();
        Ok(Some(cached.pages.iter().map(|page| possible(page)).collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_signatures_are_stable_and_never_confirm_a_value() {
        let width = STRIPES;
        let mut page = vec![0; width];
        let values = Numbers::Long((0..65_536).map(|i| i64::from(i) * 20_000_000_003).collect());
        fill(&mut page, &values);
        for i in 0..65_536 {
            let (pos, mask) = signature(values.get(i), width);
            assert_eq!(page[pos] & mask, mask);
        }
        assert!((1..10_000).any(|n| {
            let (pos, mask) = signature(-n, width);
            page[pos] & mask == mask
        }));
        assert_eq!(signature(0, width), (0, 1));
        assert_eq!(signature(-1, width), (3451, 0x8000_0000_0000_8800));
    }
}
