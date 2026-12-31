//! Bounded grouping for integer keys with a compact range. A small
//! spill map keeps isolated outliers from restarting the entire scan.
use super::grouped::GroupAgg;
use crate::{Column, memory, pool};
use std::collections::BTreeMap;

const SLOTS: usize = 1024;
const LANES: usize = 4;
const SPILL_KEYS: usize = 16;

#[derive(Clone, Copy, Default)]
struct Bucket {
    sum: i64,
    count: usize,
}

impl Bucket {
    fn merge(&mut self, other: Self) {
        self.sum = self.sum.wrapping_add(other.sum);
        self.count += other.count;
    }
}

#[cold]
fn spill(map: &mut BTreeMap<i64, Bucket>, key: i64) -> Option<&mut Bucket> {
    if map.len() >= SPILL_KEYS {
        return map.get_mut(&key);
    }
    Some(map.entry(key).or_default())
}

fn histogram<K: Copy + Into<i64> + Sync, V: Copy + Into<i64> + Sync>(
    keys: &[K],
    values: Option<&[V]>,
    threads: usize,
) -> Option<(Vec<i64>, Vec<i64>)> {
    let mut sample = [keys[0].into(), keys[keys.len() / 2].into(), keys[keys.len() - 1].into()];
    sample.sort_unstable();
    let origin = sample[1].saturating_sub(SLOTS as i64 / 2);
    let parts = pool::map_chunks(keys.len(), 64, 65_536, threads, |rows| {
        let mut bins = vec![[Bucket::default(); LANES]; SLOTS];
        let mut overflow = BTreeMap::new();
        // Independent lanes avoid a dependency chain for sorted or skewed
        // inputs. Test the entire distance before narrowing to a slot.
        for (i, &key) in keys[rows.clone()].iter().enumerate() {
            let key = key.into();
            let delta = key.wrapping_sub(origin) as u64;
            let slot = if delta < SLOTS as u64 {
                &mut bins[delta as usize][i % LANES]
            } else {
                spill(&mut overflow, key)?
            };
            slot.count += 1;
            if let Some(xs) = values {
                let value = xs[rows.start + i].into();
                slot.sum = slot.sum.wrapping_add(if value == i64::MIN { 0 } else { value });
            }
        }
        Some((bins, overflow))
    });

    let mut it = parts.into_iter();
    let (mut bins, mut overflow) = it.next()??;
    for part in it {
        let (other, extra) = part?;
        for (dst, src) in bins.iter_mut().zip(other) {
            for (lane, partial) in dst.iter_mut().zip(src) {
                lane.merge(partial);
            }
        }
        for (key, partial) in extra {
            overflow.entry(key).or_default().merge(partial);
        }
    }
    let mut groups = Vec::new();
    let mut result = Vec::new();
    let mut emit = |key, slot: Bucket| {
        groups.push(key);
        result.push(if values.is_some() { slot.sum } else { slot.count as i64 });
    };
    for (&key, &slot) in overflow.range(..origin) {
        emit(key, slot);
    }
    for (i, lanes) in bins.into_iter().enumerate() {
        let mut slot = Bucket::default();
        for lane in lanes { slot.merge(lane); }
        if slot.count != 0 {
            emit(origin.checked_add(i as i64)?, slot);
        }
    }
    for (&key, &slot) in overflow.range(origin..) {
        emit(key, slot);
    }
    Some((groups, result))
}

/// Group packed quantities over a wider integer domain. Every key is checked
/// before indexing, including keys after the sampled prefix.
fn wide_sum<K: Copy + Sync + Into<i64>, V: Copy + Sync + Into<u16>>(
    keys: &[K], values: &[V], threads: usize,
) -> Option<(Vec<i64>, Vec<i64>)> {
    let n = keys.len();
    if n < 262_144 {
        return None;
    }
    // Bound per-worker memory and skip sparse domains. The bit union is
    // an upper bound, not an assumed cardinality.
    if keys.iter().step_by(n / 64).any(|&k| k.into() as u64 >= 262_144) {
        return None;
    }
    let bits = pool::map_chunks(n, 128, 65_536, threads, |r| {
        keys[r].iter().fold(0u64, |bits, &k| bits | (k.into() as u64))
    }).into_iter().fold(0, |a, b| a | b);
    if bits >= 262_144 || bits >= (n / 4) as u64 {
        return None;
    }
    let domain = bits as usize + 1;
    let totals = dense_sums(keys, domain, values, threads)?;
    let mut groups = Vec::new();
    let mut result = Vec::new();
    for (key, total) in totals.into_iter().enumerate() {
        if total != 0 {
            groups.push(key as i64);
            result.push((total & !PRESENT) as i64);
        }
    }
    Some((groups, result))
}

const PRESENT: u64 = 1 << 63;

/// Each worker owns a contiguous array. A single bit preserves all-zero
/// groups without a second dependent read-modify-write to a presence map.
fn dense_sums<K: Copy + Sync + Into<i64>, V: Copy + Sync + Into<u16>>(
    keys: &[K], domain: usize, values: &[V], threads: usize,
) -> Option<Vec<u64>> {
    let n = keys.len();
    if n != values.len() || n as u64 > (PRESENT - 1) / u64::from(u16::MAX) {
        return None;
    }
    let workers = threads.min(n / 65_536).max(1);
    if !memory::fits_scratch(domain * size_of::<u64>() * workers) {
        return None;
    }
    let parts = pool::map_chunks(n, 128, 65_536, threads, |r| {
        let mut sums = vec![0u64; domain];
        for (&key, &v) in keys[r.clone()].iter().zip(&values[r]) {
            let slot = &mut sums[key.into() as usize];
            *slot = (*slot + u64::from(v.into())) | PRESENT;
        }
        sums
    });
    let mut parts = parts.into_iter();
    let mut totals = parts.next()?;
    for part in parts {
        for (total, slot) in totals.iter_mut().zip(part) {
            *total = (*total | (slot & PRESENT)) + (slot & !PRESENT);
        }
    }
    Some(totals)
}

pub(super) fn aggregate(keys: &Column, aggs: &[GroupAgg<'_>], threads: usize) -> Option<(Column, Column)> {
    let n = keys.len();
    if n < 16_384 || !matches!(keys, Column::Longs(_) | Column::Ints(_)) {
        return None;
    }
    let values = match aggs {
        [GroupAgg::SumLong(xs)] if xs.len() == n => Some(*xs),
        [GroupAgg::Count] => None,
        _ => return None,
    };
    let workers = threads.min((n / 65_536).max(1));
    // Leave room for the bounded per-worker and merged overflow maps.
    let scratch = size_of::<Bucket>() * SLOTS * LANES + SPILL_KEYS * 256;
    if !memory::fits_scratch(scratch * workers) {
        return None;
    }
    let (groups, result) = match keys {
        Column::Longs(xs) => {
            let packed = values.and_then(|qtys| {
                let bytes = xs.byte_scan(threads);
                let Some(scan) = qtys.byte_scan(threads) else {
                    // A failed byte encoding can still fit every quantity
                    // in a word. The packed input has no null sentinel.
                    if xs.is_mapped() { return None; }
                    let payload = qtys.narrow_words(threads)?;
                    if let Some(keys) = bytes.filter(|s| !s.biased) {
                        return wide_sum(keys.data, payload, threads);
                    }
                    if let Some(keys) = xs.narrow_words(threads) {
                        return wide_sum(keys, payload, threads);
                    }
                    return wide_sum(&xs[..], payload, threads);
                };
                let payload = scan.data;
                if let Some(keys) = bytes {
                    return Some(if scan.biased {
                        packed_sum_groups::<true>(keys, payload, threads)
                    } else {
                        packed_sum_groups::<false>(keys, payload, threads)
                    });
                }
                if scan.biased || xs.is_mapped() {
                    return None;
                }
                if let Some(words) = xs.narrow_words(threads) {
                    return wide_sum(words, payload, threads);
                }
                wide_sum(&xs[..], payload, threads)
            });
            let (g, v) = match packed {
                Some(out) => out,
                None => histogram(xs, values.map(|v| &v[..]), threads)?,
            };
            (Column::Longs(g.into()), v)
        }
        Column::Ints(xs) => {
            let (g, v) = histogram(xs, values.map(|v| &v[..]), threads)?;
            (Column::Ints(g.into_iter().map(|k| k as i32).collect()), v)
        }
        _ => return None,
    };
    Some((groups, Column::Longs(result.into())))
}

/// Eight independent histograms avoid write dependencies on skewed keys.
/// Each u64 holds a row count in its upper half and the sum in its lower
/// half. Even an all-zero group must emit a row. With at most 2^24 rows
/// per batch, neither field can overflow (255 * 2^24 < 2^32).
fn packed_sum_groups<const BIASED: bool>(scan: crate::items::ByteScan<'_>, values: &[u8], threads: usize) -> (Vec<i64>, Vec<i64>) {
    let keys = scan.data;
    let contribution = |v: u8| if BIASED && v == 0 { 128 } else { u64::from(v) };
    const DOMAIN: usize = 256;
    const STRIPES: usize = 8;
    const BATCH: usize = 1 << 24;
    const ROW: u64 = 1 << 32;
    debug_assert_eq!(keys.len(), values.len());
    let parts = pool::map_chunks(keys.len(), 128, 65_536, threads, |r| {
        let mut sums = [0i64; DOMAIN];
        let mut seen = [false; DOMAIN];
        for (ks, vs) in keys[r.clone()].chunks(BATCH).zip(values[r].chunks(BATCH)) {
            let mut bins = [[0u64; DOMAIN]; STRIPES];
            let (kb, kt) = ks.as_chunks::<STRIPES>();
            let (vb, vt) = vs.as_chunks::<STRIPES>();
            for (ids, qtys) in kb.iter().zip(vb) {
                for i in 0..STRIPES {
                    bins[i][usize::from(ids[i])] += ROW + contribution(qtys[i]);
                }
            }
            for (&k, &v) in kt.iter().zip(vt) {
                bins[0][usize::from(k)] += ROW + contribution(v);
            }
            for lane in &bins {
                for (k, &bin) in lane.iter().enumerate() {
                    let bias = if BIASED { 128 * (bin >> 32) as i64 } else { 0 };
                    sums[k] = sums[k].wrapping_add(i64::from(bin as u32) - bias);
                    seen[k] |= bin != 0;
                }
            }
        }
        (sums, seen)
    });

    let mut groups = Vec::new();
    let mut totals = Vec::new();
    for k in 0..DOMAIN {
        if parts.iter().any(|(_, seen)| seen[k]) {
            groups.push(scan.key(k as u8));
            totals.push(parts.iter().fold(0i64, |sum, (bins, _)| sum.wrapping_add(bins[k])));
        }
    }
    (groups, totals)
}

/// Dispatch the two widths independently, outside the worker loop.
pub(super) fn packed_equal(
    keys: &crate::Items<i64>, values: &crate::Items<i64>, target: i64, threads: usize,
) -> Option<Vec<(i64, bool)>> {
    fn scan<K: Copy + Eq + Sync>(
        keys: &[K], values: &crate::Items<i64>, target: Option<K>, threads: usize,
    ) -> Option<Vec<(i64, bool)>> {
        let Some(target) = target else { return Some(Vec::new()); };
        if let Some(xs) = values.byte_scan(threads) {
            return Some(pool::map_chunks(keys.len(), 128, 65_536, threads, |r| {
                packed_equal_sum(&keys[r.clone()], &xs.data[r], target, xs.biased)
            }));
        }
        let words = values.narrow_words(threads)?;
        Some(pool::map_chunks(keys.len(), 128, 65_536, threads, |r| {
            packed_equal_sum(&keys[r.clone()], &words[r], target, false)
        }))
    }
    if let Some(xs) = keys.byte_scan(threads) {
        scan(xs.data, values, xs.code(target), threads)
    } else {
        scan(keys.narrow_words(threads)?, values, u16::try_from(target).ok(), threads)
    }
}

/// A nonzero sum proves a match. For zero (including wraparound), check
/// the keys to distinguish a group of zeros from no matching rows.
fn packed_equal_sum<K: Copy + Eq, V: Copy + Into<u16>>(keys: &[K], values: &[V], target: K, biased: bool) -> (i64, bool) {
    debug_assert_eq!(keys.len(), values.len());
    let mut total = 0i64;
    for (xs, ys) in keys.chunks(65_536).zip(values.chunks(65_536)) {
        // At most 65,536 * 65,535 per block, even when all keys match.
        if biased {
            // Mask first so nonmatches and nulls both become encoded
            // zero. Widen unsigned bytes and subtract the bias once.
            let sum: u32 = xs.iter().zip(ys).map(|(&k, &v)| {
                let raw = u32::from(v.into()) & 0u32.wrapping_sub(u32::from(k == target));
                raw | (u32::from(raw == 0) << 7)
            }).sum();
            total = total.wrapping_add(i64::from(sum) - 128 * xs.len() as i64);
            continue;
        }
        let sum: u32 = xs.iter().zip(ys)
            .map(|(&k, &v)| u32::from(if k == target { v.into() } else { 0 }))
            .sum();
        total = total.wrapping_add(i64::from(sum));
    }
    (total, total != 0 || keys.contains(&target))
}

/// Skip value cache lines for sparse equalities. The match flag must
/// include all-null hits so partitioned aggregates retain their group.
pub(super) fn sparse_long_sum(keys: &[i64], values: &[i64], target: i64) -> (i64, bool) {
    let (blocks, tail) = keys.as_chunks::<16>();
    let (payload, rest) = values.as_chunks::<16>();
    let mut sum = 0i64;
    let mut matched = false;
    for (block, data) in blocks.iter().zip(payload) {
        let mut mask = 0u32;
        for (i, &key) in block.iter().enumerate() {
            mask |= u32::from(key == target) << i;
        }
        matched |= mask != 0;
        while mask != 0 {
            let value = data[mask.trailing_zeros() as usize];
            sum = sum.wrapping_add(if value == i64::MIN { 0 } else { value });
            mask &= mask - 1;
        }
    }
    for (&key, &value) in tail.iter().zip(rest) {
        if key == target {
            matched = true;
            if value != i64::MIN {
                sum = sum.wrapping_add(value);
            }
        }
    }
    (sum, matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_totals_keep_zero_groups_and_check_every_key() {
        let n = 262_147;
        let mut keys = vec![47i64; n];
        let mut values = vec![u16::MAX; n];
        keys[n - 1] = 40_025;
        values[n - 1] = 0;
        for threads in [1, 4] {
            let (ids, totals) = wide_sum(&keys, &values, threads).unwrap();
            assert_eq!(ids, [47, 40_025]);
            assert_eq!(totals, [(n as i64 - 1) * i64::from(u16::MAX), 0]);
        }
        for outlier in [i64::MIN, -1, 90_000, i64::MAX] {
            keys[n - 1] = outlier;
            assert!(wide_sum(&keys, &values, 4).is_none());
        }
    }

    #[test]
    fn packed_equality_tracks_zero_matches_and_tails() {
        for n in [0, 1, 7, 8, 9, 65_535, 65_536, 65_537, 131_075] {
            let keys = vec![255u8; n];
            let values = vec![0u8; n];
            let words = vec![u16::MAX; n];
            let total = n as i64 * i64::from(u16::MAX);
            assert_eq!(packed_equal_sum(&words, &words, u16::MAX, false), (total, n != 0));
            assert_eq!(packed_equal_sum(&keys, &words, 255, false), (total, n != 0));
            assert_eq!(packed_equal_sum(&words, &values, u16::MAX, true), (0, n != 0));
            assert_eq!(packed_equal_sum(&keys, &values, 0, false), (0, false));
            assert_eq!(packed_equal_sum(&keys, &values, 255, false), (0, n != 0));
            assert_eq!(packed_equal_sum(&keys, &keys, 255, false), (n as i64 * 255, n != 0));
            assert_eq!(packed_equal_sum(&keys, &values, 255, true), (0, n != 0));
            let ids: Vec<_> = (0..n).map(|i| (i % 7) as u8).collect();
            let payload: Vec<_> = (0..n).map(|i| i as u8).collect();
            let want = (0..n).filter(|&i| ids[i] == 0 && payload[i] != 0)
                .map(|i| i64::from(payload[i]) - 128).sum();
            assert_eq!(packed_equal_sum(&ids, &payload, 0, true), (want, n != 0));
        }
    }

    #[test]
    fn packed_groups_keep_count_and_sum_separate_across_batches() {
        // Exceed both one batch and the range of a single 32-bit sum.
        let n = (u32::MAX / 255) as usize + 9;
        let mut keys = vec![255u8; n];
        let mut values = vec![255u8; n];
        keys[n - 1] = 0;
        values[n - 1] = 0;
        for threads in [1, 4] {
            let (groups, sums) = packed_sum_groups::<false>(crate::items::ByteScan { data: &keys, biased: false }, &values, threads);
            assert_eq!(groups, [0, 255]);
            assert_eq!(sums, [0, (n as i64 - 1) * 255]);
        }
    }
}
