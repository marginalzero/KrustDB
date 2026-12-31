//! Canonicalize physical column values for equality. A code vector has
//! one entry per input row, in source order. It is independent of filters,
//! aggregate functions and the other columns in a query.
use super::{Archive, Batch, Numbers};
use crate::{fast_hash::{FastBuildHasher, FlatGroupTable, mix64}, pool};
use std::{hash::{BuildHasher, Hash}, sync::Arc};

pub(super) struct Codes {
    pub(super) ids: Vec<Vec<u32>>,
    pub(super) len: usize,
    pub(super) empty: Option<u32>,
}

/// Translate partition-local dictionaries without sharing a mutable table
/// across workers. Partition by low hash bits, probe by higher bits and
/// compare actual keys on collisions. IDs are dense across all buckets.
fn unify<K: Eq + Hash>(sizes: &[usize], key: impl Fn(usize, usize) -> K + Sync) -> (Vec<Vec<u32>>, usize) {
    let n: usize = sizes.iter().sum();
    let slots = n.div_ceil(32_768).clamp(1, 512).next_power_of_two();
    let pages = pool::collect_parallel(sizes.len(), |p| {
        let mut buckets: Vec<Vec<(u64, u32)>> = (0..slots)
            .map(|_| Vec::with_capacity(sizes[p] / slots)).collect();
        for i in 0..sizes[p] {
            let hash = mix64(FastBuildHasher.hash_one(key(p, i)));
            buckets[hash as usize & (slots - 1)].push((hash, i as u32));
        }
        buckets
    });
    let mapped = pool::collect_parallel(slots, |slot| {
        let size: usize = pages.iter().map(|p| p[slot].len()).sum();
        let mut table = vec![u32::MAX; (2 * size).max(8).next_power_of_two()];
        let mut reps: Vec<(u64, usize, u32)> = Vec::with_capacity(size);
        let mut ids = Vec::with_capacity(size);
        let mut starts = Vec::with_capacity(sizes.len());
        for (p, page) in pages.iter().enumerate() {
            starts.push(ids.len());
            for &(hash, i) in &page[slot] {
                let mut pos = (hash >> 16) as usize & (table.len() - 1);
                loop {
                    let id = table[pos];
                    if id == u32::MAX {
                        table[pos] = reps.len() as u32;
                        ids.push(table[pos]);
                        reps.push((hash, p, i));
                        break;
                    }
                    let (h, q, j) = reps[id as usize];
                    if h == hash && key(p, i as usize) == key(q, j as usize) {
                        ids.push(id);
                        break;
                    }
                    pos = (pos + 1) & (table.len() - 1);
                }
            }
        }
        (ids, starts, reps.len())
    });
    let total = mapped.iter().map(|v| v.2).sum();
    let maps = pool::collect_parallel(sizes.len(), |p| {
        let mut map = vec![0u32; sizes[p]];
        let mut base = 0;
        for ((ids, starts, len), bucket) in mapped.iter().zip(&pages[p]) {
            for ((_, i), id) in bucket.iter().zip(&ids[starts[p]..]) {
                map[*i as usize] = base + id;
            }
            base += *len as u32;
        }
        map
    });
    (maps, total)
}

impl Codes {
    pub(super) fn size(&self) -> usize {
        self.ids.iter().map(|x| 4 * x.capacity()).sum()
    }

    pub(super) fn strings(batches: &[Batch], col: usize) -> Self {
        let dicts: Vec<_> = batches.iter().map(|b| b.page(col).text.as_ref().unwrap()).collect();
        let sizes: Vec<_> = dicts.iter().map(|d| d.len()).collect();
        let (maps, len) = unify(&sizes, |p, i| dicts[p].get(i));
        let empty = dicts.iter().zip(&maps).find_map(|(dict, map)| {
            dict.offsets.windows(2).position(|v| v[0] == v[1]).map(|i| map[i])
        });
        let ids = pool::collect_parallel(batches.len(), |i| {
            let page = batches[i].page(col);
            (0..batches[i].len).map(|j| maps[i][page.values.get(j) as usize]).collect()
        });
        Self { ids, len, empty }
    }

    pub(super) fn integers(batches: &[Batch], col: usize) -> Option<Self> {
        // Keep nearly unique wide keys in their native representation.
        // This is only a cost estimate. Every encoded key is compared in full.
        let first = &batches[0];
        if first.len >= 32_768 {
            let values = &first.page(col).values;
            let mut sample = FlatGroupTable::with_capacity(32_768);
            let unique = (0..32_768).filter(|&i| sample.insert_or_get(values.get(i) as u64).1).count();
            if unique > 32_000 { return None; }
        }
        let local = pool::collect_parallel(batches.len(), |i| {
            let batch = &batches[i];
            let mut keys = Vec::new();
            let mut table = FlatGroupTable::with_capacity((batch.len / 8).max(64));
            let page = batch.page(col);
            let mut ids = Vec::with_capacity(batch.len);
            macro_rules! encode {
                ($xs:expr) => {
                    for &v in $xs.iter() {
                        let key = v as u64;
                        let (id, fresh) = table.insert_or_get(key);
                        if fresh { keys.push(key); }
                        ids.push(id as u32);
                    }
                };
            }
            match &page.values {
                Numbers::Byte(xs) => encode!(xs),
                Numbers::Short(xs) => encode!(xs),
                Numbers::Int(xs) => encode!(xs),
                Numbers::Long(xs) => encode!(xs),
            }
            (keys, ids)
        });
        if local.len() == 1 {
            let (keys, ids) = local.into_iter().next().unwrap();
            return Some(Self { ids: vec![ids], len: keys.len(), empty: None });
        }
        let (keys, pages): (Vec<_>, Vec<_>) = local.into_iter().unzip();
        let sizes: Vec<_> = keys.iter().map(Vec::len).collect();
        let (maps, len) = unify(&sizes, |p, i| keys[p][i]);
        let ids = pool::collect_parallel(pages.len(), |p| {
            let map = &maps[p];
            pages[p].iter().map(|&id| map[id as usize]).collect()
        });
        Some(Self { ids, len, empty: None })
    }
}

impl Archive {
    // A pruned query may have read only some physical frames. Retain
    // those immutable inputs under the same budget as complete columns.
    // Replacement must retire the previous charge exactly once.
    pub(super) fn cache_codes(&mut self, col: usize, codes: &Arc<Codes>) {
        let bytes = codes.size();
        if bytes > self.capacity { return; }
        if let Some((old, _)) = self.codes.remove(&col) { self.used -= old.size(); }
        if self.reserve(bytes) {
            self.codes.insert(col, (codes.clone(), self.tick));
        }
    }

    pub(super) fn encode(&mut self, batches: &mut [Batch], col: usize, dense: bool) {
        let codes = if let Some((codes, age)) = self.codes.get_mut(&col)
            && codes.ids.iter().all(|page| !page.is_empty())
        {
            *age = self.tick;
            Arc::clone(codes)
        } else {
            // Never fetch pruned partitions or encode most of a column for
            // a selective scan. The general hash path handles sparse inputs.
            if !dense || batches.iter().any(|b| b.pages[col].is_none()) { return; }
            let codes = if self.columns[col].1 {
                Codes::strings(batches, col)
            } else {
                let Some(ids) = Codes::integers(batches, col) else { return };
                ids
            };
            let codes = Arc::new(codes);
            self.cache_codes(col, &codes);
            codes
        };
        for b in batches { b.codes[col] = Some(codes.clone()); }
    }
}
