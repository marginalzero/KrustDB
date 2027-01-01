//! Canonicalize physical column values for equality. A code vector has
//! one entry per input row, in source order. It is independent of filters,
//! aggregate functions and the other columns in a query.
use super::{Archive, Batch, Numbers, Page, Result, plan::{Field, Plan, Scalar, Test}};
use crate::{fast_hash::{FastBuildHasher, FlatGroupTable, mix64}, pool};
use std::{hash::{BuildHasher, Hash}, sync::Arc};

/// Only the index builder may turn a dense mapping into persistent
/// cardinality metadata. Runtime codes remain inputs to a fresh count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DomainCoverage {
    Unknown,
    DenseByConstruction,
    DenseFromIndex,
}

pub(super) struct Codes {
    pub(super) ids: Vec<Vec<u32>>,
    pub(super) len: usize,
    pub(super) empty: Option<u32>,
    pub(super) coverage: DomainCoverage,
}

/// A compressed copy of the physical equality vector. Keep one presence
/// bit per row and the original code wherever it differs from the most
/// common code on a page. Every code can be recovered without filters.
pub(super) struct Exceptions {
    rows: usize,
    common: u32,
    mask: Vec<u64>,
    other: Vec<u32>,
}

impl Exceptions {
    fn candidate(xs: &[u32]) -> (u32, usize, usize) {
        let sample = || xs.iter().step_by(xs.len().div_ceil(256).max(1));
        let (mut key, mut vote) = (xs[0], 0);
        for &x in sample() {
            if vote == 0 { key = x; }
            if x == key { vote += 1; } else { vote -= 1; }
        }
        (key, sample().filter(|&&x| x == key).count(), sample().len())
    }

    fn pack(xs: &[u32], common: u32) -> Self {
        let mut mask = Vec::with_capacity(xs.len().div_ceil(64));
        let mut other = Vec::with_capacity(xs.len() / 8);
        let (full, tail) = xs.as_chunks::<64>();
        for chunk in full {
            let mut lo = 0u32;
            let mut hi = 0u32;
            for i in 0..32 {
                lo |= u32::from(chunk[i] != common) << i;
                hi |= u32::from(chunk[i + 32] != common) << i;
            }
            let mut word = u64::from(lo) | (u64::from(hi) << 32);
            mask.push(word);
            while word != 0 {
                other.push(chunk[word.trailing_zeros() as usize]);
                word &= word - 1;
            }
        }
        if !tail.is_empty() {
            let mut word = 0u64;
            for (i, &x) in tail.iter().enumerate() {
                if x != common {
                    word |= 1u64 << i;
                    other.push(x);
                }
            }
            mask.push(word);
        }
        other.shrink_to_fit();
        Self { rows: xs.len(), common, mask, other }
    }

    fn expand(&self) -> Vec<u32> {
        let mut out = vec![self.common; self.rows];
        let mut next = 0;
        for (i, &mask) in self.mask.iter().enumerate() {
            let mut word = mask;
            while word != 0 {
                out[64 * i + word.trailing_zeros() as usize] = self.other[next];
                next += 1;
                word &= word - 1;
            }
        }
        debug_assert_eq!(next, self.other.len());
        out
    }
}

pub(super) enum Cached {
    Direct(Arc<Codes>),
    Sparse { pages: Vec<Exceptions>, len: usize, empty: Option<u32>, coverage: DomainCoverage },
}

impl Cached {
    fn compress(codes: &Codes, budget: usize) -> Option<Self> {
        let bytes = codes.size();
        // Reserve space for the other uncompressed key. Only try a
        // sparse encoding when it could let both columns stay resident.
        let spare = budget.checked_sub(bytes)?;
        if bytes < 1 << 20 || spare >= bytes || spare < bytes / 32
            || codes.ids.iter().any(Vec::is_empty) || !crate::memory::fits_scratch(bytes)
        {
            return None;
        }
        let estimates: Vec<_> = codes.ids.iter().map(|xs| Exceptions::candidate(xs)).collect();
        let present: usize = estimates.iter().map(|x| x.1).sum();
        let total: usize = estimates.iter().map(|x| x.2).sum();
        if present * 3 <= total * 2 { return None; }
        let pages = pool::collect_parallel(codes.ids.len(), |i| Exceptions::pack(&codes.ids[i], estimates[i].0));
        let compressed = Self::Sparse { pages, len: codes.len, empty: codes.empty, coverage: codes.coverage };
        (compressed.size() <= spare).then_some(compressed)
    }

    pub(super) fn size(&self) -> usize {
        match self {
            Self::Direct(codes) => codes.size(),
            Self::Sparse { pages, .. } => pages.capacity() * size_of::<Exceptions>()
                + pages.iter().map(|p| p.mask.capacity() * 8 + p.other.capacity() * 4).sum::<usize>(),
        }
    }

    pub(super) fn complete(&self) -> bool {
        match self {
            Self::Direct(codes) => codes.ids.iter().all(|v| !v.is_empty()),
            Self::Sparse { .. } => true,
        }
    }

    pub(super) fn covers(&self, needed: &[bool]) -> bool {
        match self {
            Self::Direct(codes) => needed.iter().zip(&codes.ids).all(|(&want, page)| !want || !page.is_empty()),
            Self::Sparse { .. } => true,
        }
    }

    pub(super) fn read(&self) -> Arc<Codes> {
        match self {
            Self::Direct(codes) => codes.clone(),
            Self::Sparse { pages, len, empty, coverage } => {
                let ids = pool::collect_parallel(pages.len(), |i| pages[i].expand());
                Arc::new(Codes { ids, len: *len, empty: *empty, coverage: *coverage })
            }
        }
    }
}

#[cfg(test)]
#[test]
fn cached_code_masks_round_trip_repetition_partial_words_and_unused_ids() {
    let pages: Vec<_> = [1usize, 63, 64, 65, 1027, 300_007].iter().map(|&n| {
        (0..n).map(|i| if i % 7 == 3 { i as u32 + 500 } else { 191 }).collect::<Vec<u32>>()
    }).collect();
    let source = Codes { ids: pages, len: 400_000, empty: Some(9), coverage: DomainCoverage::Unknown };
    let budget = source.size() + source.size() / 4;
    let cache = Cached::compress(&source, budget).unwrap();
    assert!(cache.size() + source.size() <= budget);
    let copy = cache.read();
    assert_eq!(source.ids, copy.ids);
    assert_eq!(source.len, copy.len);
    assert_eq!(source.empty, copy.empty);
    assert_eq!(copy.coverage, DomainCoverage::Unknown);
    assert!(Cached::compress(&source, source.size()).is_none());
    assert!(Cached::compress(&source, 2 * source.size()).is_none());
    let mut partial = source;
    partial.ids[1].clear();
    assert!(Cached::compress(&partial, budget).is_none());
}

/// Translate partition-local dictionaries without sharing a mutable table
/// across workers. Partition by low hash bits, probe by higher bits and
/// compare actual keys on collisions. IDs are dense across all buckets.
fn unify<K: Eq + Hash>(sizes: &[usize], key: impl Fn(usize, usize) -> K + Sync) -> (Vec<Vec<u32>>, usize) {
    let n: usize = sizes.iter().sum();
    let slots = n.div_ceil(32_768).clamp(1, 512).next_power_of_two();
    let pages = pool::collect_parallel(sizes.len(), |p| {
        // The low bits already select the partition. Keep a 32-bit tag
        // beside the row ID. A tag hit always compares the original keys.
        let mut buckets: Vec<Vec<(u32, u32)>> = (0..slots)
            .map(|_| Vec::with_capacity(sizes[p] / slots)).collect();
        for i in 0..sizes[p] {
            let hash = mix64(FastBuildHasher.hash_one(key(p, i)));
            buckets[hash as usize & (slots - 1)].push(((hash >> 16) as u32, i as u32));
        }
        buckets
    });
    let mapped = pool::collect_parallel(slots, |slot| {
        let size: usize = pages.iter().map(|p| p[slot].len()).sum();
        let mut table = vec![u32::MAX; (2 * size).max(8).next_power_of_two()];
        let mut reps: Vec<(u32, u32, u32)> = Vec::with_capacity(size);
        let mut ids = Vec::with_capacity(size);
        let mut starts = Vec::with_capacity(sizes.len());
        for (p, page) in pages.iter().enumerate() {
            starts.push(ids.len());
            for &(hash, i) in &page[slot] {
                let mut pos = hash as usize & (table.len() - 1);
                loop {
                    let id = table[pos];
                    if id == u32::MAX {
                        table[pos] = reps.len() as u32;
                        ids.push(table[pos]);
                        reps.push((hash, p as u32, i));
                        break;
                    }
                    let (h, q, j) = reps[id as usize];
                    if h == hash && key(p, i as usize) == key(q as usize, j as usize) {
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

// Dispatch once per physical page and keep widening outside the
// dictionary implementation. All archive integer widths fit in i64.
fn map_codes(values: &Numbers, mut id: impl FnMut(i64) -> u32) -> Vec<u32> {
    match values {
        Numbers::Byte(xs) => xs.iter().map(|&x| id(i64::from(x))).collect(),
        Numbers::Short(xs) => xs.iter().map(|&x| id(i64::from(x))).collect(),
        Numbers::Int(xs) => xs.iter().map(|&x| id(i64::from(x))).collect(),
        Numbers::Long(xs) => xs.iter().copied().map(id).collect(),
    }
}

impl Codes {
    // An integer range can contain holes and a dictionary can contain
    // unused spellings. Certify a dense domain only from actual row IDs.
    pub(super) fn covers_domain(&self) -> bool {
        if self.coverage != DomainCoverage::Unknown { return true; }
        let mut bits = vec![0u64; self.len.div_ceil(64)];
        if !self.len.is_multiple_of(64) {
            *bits.last_mut().unwrap() |= u64::MAX << (self.len % 64);
        }
        for page in &self.ids {
            for &id in page { bits[id as usize / 64] |= 1u64 << (id % 64); }
            if bits.iter().all(|&word| word == u64::MAX) { return true; }
        }
        false
    }

    pub(super) fn size(&self) -> usize {
        self.ids.iter().map(|x| 4 * x.capacity()).sum()
    }

    fn dictionaries(batches: &[Batch], col: usize) -> (Vec<Vec<u32>>, usize, Option<u32>) {
        let dicts: Vec<_> = batches.iter().map(|b| b.page(col).text.as_ref().unwrap()).collect();
        let sizes: Vec<_> = dicts.iter().map(|d| d.len()).collect();
        let (maps, len) = unify(&sizes, |p, i| dicts[p].get(i));
        let empty = dicts.iter().zip(&maps).find_map(|(dict, map)| {
            dict.offsets.windows(2).position(|v| v[0] == v[1]).map(|i| map[i])
        });
        (maps, len, empty)
    }

    pub(super) fn strings(batches: &[Batch], col: usize) -> Self {
        let (maps, len, empty) = Self::dictionaries(batches, col);
        let ids = pool::collect_parallel(batches.len(), |i| {
            let page = batches[i].page(col);
            (0..batches[i].len).map(|j| maps[i][page.values.get(j) as usize]).collect()
        });
        Self { ids, len, empty, coverage: DomainCoverage::Unknown }
    }

    // Once the local dictionaries agree, release their bytes before
    // expanding any per-row IDs. Each worker releases the old vector as
    // soon as it has translated that partition.
    fn consume_strings(input: Vec<Batch>, col: usize) -> Self {
        let (maps, len, empty) = Self::dictionaries(&input, col);
        let mut pages: Vec<_> = input.into_iter().zip(maps).map(|(b, map)| {
            (Some(b.page(col).values.clone()), b.len, map)
        }).collect();
        pool::for_each_chunk_mut(&mut pages, pool::query_threads(0), |_, chunk| {
            for (values, rows, map) in chunk {
                let ids = values.take().unwrap();
                *map = (0..*rows).map(|i| map[ids.get(i) as usize]).collect();
            }
        });
        Self { ids: pages.into_iter().map(|(_, _, ids)| ids).collect(), len, empty, coverage: DomainCoverage::Unknown }
    }

    pub(super) fn integers(batches: &[Batch], col: usize) -> Option<Self> {
        // A narrow range already supplies collision-free IDs. Gaps are
        // harmless: consumers count only occupied entries. Bound the
        // domain so sparse raw values still use the compact hash mapping.
        let n = batches.iter().map(|b| b.len).sum::<usize>();
        if n >= 65_536 && let Some((lo, hi)) = batches.iter().filter_map(|b| b.page(col).bounds)
            .reduce(|(a, b), (x, y)| (a.min(x), b.max(y)))
            && hi.abs_diff(lo) < 8192
        {
            let ids = pool::collect_parallel(batches.len(), |p| {
                map_codes(&batches[p].page(col).values, |v| (v - lo) as u32)
            });
            return Some(Self { ids, len: (hi - lo) as usize + 1, empty: None, coverage: DomainCoverage::Unknown });
        }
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
            Self::local_integers(batches[i].page(col), batches[i].len)
        });
        Some(Self::merge_integers(local))
    }

    fn local_integers(page: &Page, rows: usize) -> (Vec<u64>, Vec<u32>) {
        let mut keys = Vec::new();
        if let Some((lo, hi)) = page.bounds
            && hi.abs_diff(lo) < (rows / 2).min(262_144) as u64
        {
            // Even when the global range is sparse, this partition
            // can use a bounded local integer-to-code table.
            let mut map = vec![u32::MAX; (hi - lo) as usize + 1];
            let ids = map_codes(&page.values, |x| {
                let id = &mut map[(x - lo) as usize];
                if *id == u32::MAX {
                    *id = keys.len() as u32;
                    keys.push(x as u64);
                }
                *id
            });
            return (keys, ids);
        }
        let mut table = FlatGroupTable::with_capacity((rows / 8).max(64));
        let ids = map_codes(&page.values, |x| {
            let key = x as u64;
            let (id, fresh) = table.insert_or_get(key);
            if fresh { keys.push(key); }
            id as u32
        });
        (keys, ids)
    }

    fn merge_integers(local: Vec<(Vec<u64>, Vec<u32>)>) -> Self {
        if local.len() == 1 {
            let (keys, ids) = local.into_iter().next().unwrap();
            return Self { ids: vec![ids], len: keys.len(), empty: None, coverage: DomainCoverage::DenseByConstruction };
        }
        let (keys, mut pages): (Vec<_>, Vec<_>) = local.into_iter().unzip();
        let sizes: Vec<_> = keys.iter().map(Vec::len).collect();
        let (maps, len) = unify(&sizes, |p, i| keys[p][i]);
        drop(keys);
        // Local IDs are private until publication. Reuse their buffers
        // instead of allocating a second row-sized vector for every page.
        pool::for_each_chunk_mut(&mut pages, pool::query_threads(0), |start, chunk| {
            for (ids, map) in chunk.iter_mut().zip(&maps[start..]) {
                for id in ids { *id = map[*id as usize]; }
            }
        });
        // Each key in the merged maps was inserted by a source row.
        Self { ids: pages, len, empty: None, coverage: DomainCoverage::DenseByConstruction }
    }
}

impl Archive {
    // Build local IDs while a single partition is in hand. Discard the
    // original integers before allocating global maps or reading the next
    // column. A sample can decline this strategy, never change equality.
    pub(super) fn stream_integers(&self, col: usize) -> Result<Option<Codes>> {
        let page = |p: usize| {
            let path = self.root.join(p.to_string()).join(col.to_string());
            Page::load(&path, self.rows[p], false, false)
        };
        let first = page(0)?;
        let rows = self.rows[0];
        if rows >= 32_768 {
            let mut sample = FlatGroupTable::with_capacity(32_768);
            let unique = (0..32_768).filter(|&i| sample.insert_or_get(first.values.get(i) as u64).1).count();
            if unique > 16_384 { return Ok(None); }
        }
        let local = pool::collect_parallel(self.rows.len(), |p| {
            if p == 0 { return Ok(Codes::local_integers(&first, rows)); }
            Ok(Codes::local_integers(&page(p)?, self.rows[p]))
        }).into_iter().collect::<Result<Vec<_>>>()?;
        drop(first);
        Ok(Some(Codes::merge_integers(local)))
    }

    // On a constrained reader, obtain equality-only inputs one at a
    // time. This avoids pinning every raw key during canonicalization.
    // Leave selective numeric predicates and deferred measures alone.
    pub(super) fn prepare_equalities(&mut self, plan: &Plan, batches: &mut [Batch], allowed: &[bool]) -> Result<()> {
        if self.rows.iter().sum::<usize>() < 65_536
            || !plan.filters.iter().all(|(_, t)| matches!(t, Test::Text(s, true) if s.is_empty()) || matches!(t, Test::Contains(..)))
        {
            return Ok(());
        }
        let mut cols = Vec::new();
        let selective = plan.filters.iter().any(|(_, t)| matches!(t, Test::Contains(..)));
        if !selective {
            for field in &plan.fields {
                if let Field::Distinct(Scalar::Number(c, _) | Scalar::Text(c)) = field {
                    cols.push(*c);
                }
            }
        }
        if !cols.is_empty() || plan.keys.len() == 1 || plan.keys.iter().any(|k| matches!(k, Scalar::Text(_))) {
            for key in &plan.keys {
                if let Scalar::Number(c, _) | Scalar::Text(c) = key { cols.push(*c); }
            }
        }
        for c in cols {
            if !allowed[c] || self.codes.contains_key(&c) || batches[0].codes[c].is_some() { continue; }
            let ids = if self.columns[c].1 {
                let mut input = self.batches();
                self.fetch(&mut input, &[c], &(0..batches.len()).collect::<Vec<_>>())?;
                Codes::consume_strings(input, c)
            } else {
                let Some(ids) = self.stream_integers(c)? else { continue; };
                ids
            };
            let ids = Arc::new(ids);
            self.cache_codes(c, &ids);
            for b in &mut *batches { b.codes[c] = Some(ids.clone()); }
        }
        Ok(())
    }

    // A pruned query may have read only some physical frames. Retain
    // those immutable inputs under the same budget as complete columns.
    // Replacement must retire the previous charge exactly once.
    pub(super) fn cache_codes(&mut self, col: usize, codes: &Arc<Codes>) {
        self.keep_codes(col, Cached::Direct(codes.clone()));
    }

    fn keep_codes(&mut self, col: usize, codes: Cached) {
        let bytes = codes.size();
        if bytes > self.capacity { return; }
        if let Some((old, _)) = self.codes.remove(&col) { self.used -= old.size(); }
        if self.reserve(bytes) {
            self.codes.insert(col, (codes, self.tick));
        }
    }

    pub(super) fn encode(&mut self, batches: &mut [Batch], col: usize, dense: bool, share: bool) {
        let codes = if let Some((codes, age)) = self.codes.get_mut(&col)
            && codes.complete()
        {
            *age = self.tick;
            codes.read()
        } else {
            // Never fetch pruned partitions or encode most of a column for
            // a selective scan. The general hash path handles sparse inputs.
            if !dense || batches.iter().any(|b| b.pages[col].as_ref().is_none_or(|p| p.window.is_some())) { return; }
            let codes = if self.columns[col].1 {
                Codes::strings(batches, col)
            } else {
                let Some(ids) = Codes::integers(batches, col) else { return };
                ids
            };
            let codes = Arc::new(codes);
            if share && let Some(compact) = Cached::compress(&codes, self.capacity) {
                self.keep_codes(col, compact);
            } else {
                self.cache_codes(col, &codes);
            }
            codes
        };
        for b in batches { b.codes[col] = Some(codes.clone()); }
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{Hash, Hasher};

    #[test]
    fn equal_tags_still_check_spelling_across_dictionaries() {
        #[derive(PartialEq, Eq)]
        struct Key(&'static str);
        impl Hash for Key {
            fn hash<H: Hasher>(&self, h: &mut H) { h.write_u8(1); }
        }
        let words = [["tea", "cat", "猫", ""], ["猫", "tea", "new", "cat"], ["", "", "new", "tea"]];
        let (maps, len) = super::unify(&[4, 4, 4], |p, i| Key(words[p][i]));
        assert_eq!(len, 5);
        for a in 0..12 {
            for b in 0..12 {
                assert_eq!(maps[a / 4][a % 4] == maps[b / 4][b % 4], words[a / 4][a % 4] == words[b / 4][b % 4]);
            }
        }
    }
}
