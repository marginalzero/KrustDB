//! Direct-address reductions over canonical codes. One writer per range
//! avoids atomic counters. Discard all scratch, including counts, on return.
use super::{Scalar, Packed, Piece, Batch, Cell, Codes, Field, Metric, Numbers, Plan, Row, Winner, Work, codes, compare, compare_by, pool, simd, take_best};
use crate::fast_hash::FlatGroupTable;

#[cfg(test)]
thread_local! {
    pub(super) static DISTINCT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn distinct(ids: &Codes, jobs: &[Work]) -> i64 {
    #[cfg(test)]
    DISTINCT_SCANS.set(DISTINCT_SCANS.get() + 1);
    let words = ids.len.div_ceil(64);
    let rows: usize = jobs.iter().map(|job| job.range.len()).sum();
    // Avoid creating a large private bitmap for every hardware thread
    // when that would cost more than half the input code stream.
    let useful = rows.div_ceil(words.max(1) * 4).max(1);
    let tasks = jobs.len().min(pool::query_threads(0)).min(useful);
    if tasks == 0 { return 0; }
    let bits = pool::collect_parallel(tasks, |t| {
        let mut bits = vec![0u64; words];
        for job in jobs[t..].iter().step_by(tasks) {
            let page = &ids.ids[job.part];
            if job.rows.is_none() && job.range.len() >= 1024 {
                let codes = &page[job.range.clone()];
                if codes[..129].windows(2).filter(|pair| pair[0] != pair[1]).count() < 64 {
                    simd::pair_runs(codes, codes, |start, _| {
                        let id = codes[start] as usize;
                        bits[id / 64] |= 1 << (id % 64);
                    });
                    continue;
                }
            }
            job.visit_codes(page, |_, code| {
                let id = code as usize;
                bits[id / 64] |= 1 << (id % 64);
            });
        }
        bits
    });
    simd::or_popcount_bitsets(&bits)
}

#[derive(Default, Clone, Copy)]
struct Bin {
    count: u32,
    first: Row,
}

impl Bin {
    fn add(&mut self, row: Row) {
        if self.count == 0 { self.first = row; }
        self.count += 1;
    }

    fn merge(&mut self, other: Self) {
        if other.count != 0 && (self.count == 0 || other.first < self.first) { self.first = other.first; }
        self.count += other.count;
    }
}

enum Reduction<'a> {
    Count,
    Key,
    // This key is the only grouping dimension. Its positive step makes
    // the bin index an exact order key even if some bins are empty.
    Ordered(i128, i128),
    RunKey(&'a [i64], i64),
    Sum(Vec<i128>),
    Distinct(&'a Codes, FlatGroupTable<u64>, Vec<u32>),
}

fn byte_bins(part: usize, values: &[u8]) -> Vec<Bin> {
    let mut stripes = [[0u32; 256]; 4];
    for (i, &value) in values.iter().enumerate() {
        stripes[i & 3][value as usize] += 1;
    }
    let mut bins = vec![Bin::default(); 256];
    let mut distinct = 0;
    for (id, bin) in bins.iter_mut().enumerate() {
        let total = stripes[0][id] + stripes[1][id] + stripes[2][id] + stripes[3][id];
        bin.count = total;
        distinct += usize::from(total != 0);
    }
    // For a small alphabet the first few bytes usually establish most
    // ties. Bound repeated searches by switching to a linear scan.
    if distinct <= 32 {
        for (id, bin) in bins.iter_mut().enumerate() {
            if bin.count == 0 { continue; }
            let i = memchr::memchr(id as u8, values).unwrap();
            bin.first = Row::new(part, i as u32);
        }
    } else {
        let mut seen = [false; 256];
        for (i, &v) in values.iter().enumerate() {
            let id = v as usize;
            if seen[id] { continue; }
            seen[id] = true;
            bins[id].first = Row::new(part, i as u32);
            distinct -= 1;
            if distinct == 0 { break; }
        }
    }
    bins
}

/// For a filter and grouping over the same byte column, consume each
/// vector of matching offsets immediately. No full selection or global
/// equality codes are needed. Keep the first input row for tied counts.
pub(super) fn filtered_counts<'a>(
    store: &mut super::Archive, plan: &Plan, batches: &'a mut [Batch],
) -> super::Result<Option<Vec<Winner<'a>>>> {
    let [(col, super::Test::Compare(op, bound))] = &plan.filters[..] else { return Ok(None); };
    if !matches!(&plan.keys[..], [Scalar::Number(c, _)] if c == col)
        || !super::rank::just_counts(plan)
    {
        return Ok(None);
    }
    let mut live: Vec<_> = (0..batches.len()).collect();
    if let Some(bounds) = store.column_ranges(*col) {
        live.retain(|&p| super::range_test(bounds[p], &plan.filters[0].1) != Some(false));
        if live.iter().any(|&p| bounds[p].0 < 0 || bounds[p].1 > 255) { return Ok(None); }
    }
    if live.is_empty() { return Ok(Some(Vec::new())); }
    let supported = live.len() * 2 >= batches.len()
        && plan.fields.iter().all(|f| matches!(f, Field::Count) || matches!(f, Field::Key(Scalar::Number(c, 0)) if c == col));
    let learned = if supported { store.byte_runs(*col, &live)? } else { None };
    let flags = store.index.as_ref().map_or(0, |i| i.columns[*col]);
    if supported && (learned.is_some() || flags & super::super::index::RUNS != 0) {
        let counts = if flags & super::super::index::EXCEPTIONS != 0 {
            store.map_exceptions(*col, &live, |part, common, values, implicit| {
                // The byte key comes from the bin itself. These offsets
                // are only tie breakers, never used to fetch a row.
                let mut bins = byte_bins(part, values);
                bins[common as usize].count += implicit as u32;
                bins
            })?
        } else {
            let runs = match learned { Some(runs) => runs, None => store.read_runs(*col)? };
            let chunks = runs.chunks(&live);
            pool::collect_parallel(chunks.len(), |i| {
                let (part, mut start, data) = chunks[i];
                let mut bins = vec![Bin::default(); 256];
                // Values were checked against this partition's byte bounds.
                for run in data {
                    let bin = &mut bins[run.value as usize];
                    if bin.count == 0 { bin.first = Row::new(part, start); }
                    bin.count += run.end - start;
                    start = run.end;
                }
                bins
            })
        };
        let mut bins = vec![Bin::default(); 256];
        for partial in counts {
            for (b, p) in bins.iter_mut().zip(partial) { b.merge(p); }
        }
        // Every row in a bin shares the predicate's only input.
        for (value, bin) in bins.iter_mut().enumerate() {
            if !compare(*op, value as i64, *bound) { bin.count = 0; }
        }
        let state: Vec<_> = plan.fields.iter().map(|f| {
            if matches!(f, Field::Count) { Reduction::Count } else { Reduction::Ordered(0, 1) }
        }).collect();
        return Ok(Some(finish(plan, batches, &bins, &state)));
    }
    store.fetch(batches, &[*col], &live)?;
    let workers = pool::query_threads(0);
    let mut jobs = Vec::new();
    for &p in &live {
        if !matches!(batches[p].page(*col).values, Numbers::Byte(_)) { return Ok(None); }
        super::split_jobs(&mut jobs, p, batches[p].len, None, live.len(), workers);
    }
    let tasks = jobs.len().min(workers);
    let counts = pool::collect_parallel(tasks, |t| {
        // Stripe hot counters to avoid dependencies on skewed columns.
        let mut stripes = vec![[Bin::default(); 4]; 256];
        let mut hits = [0; super::BLOCK_ROWS];
        for job in jobs[t..].iter().step_by(tasks) {
            let page = batches[job.part].page(*col);
            let Numbers::Byte(xs) = &page.values else { unreachable!() };
            let mut pos = job.range.start;
            while pos < job.range.end {
                let start = pos;
                let block = start / super::BLOCK_ROWS;
                pos = ((block + 1) * super::BLOCK_ROWS).min(job.range.end);
                let (lo, hi) = page.blocks.get(block).copied().or(page.bounds).unwrap();
                let keep = super::range_test((lo, hi), &plan.filters[0].1);
                if keep == Some(false) { continue; }
                let data = &xs[start..pos];
                if lo == hi {
                    stripes[lo as usize][0].merge(Bin {
                        first: Row::new(job.part, start as u32),
                        count: data.len() as u32,
                    });
                } else if *op == super::BinaryOp::Eq || (hi == lo + 1 && keep.is_none()) {
                    // An undecided comparison over two adjacent values
                    // accepts just one of them. Counting needs no offsets.
                    let key = if *op == super::BinaryOp::Eq {
                        *bound
                    } else if compare(*op, lo, *bound) { lo } else { hi };
                    let n = simd::count_cmp_u8(data, super::BinaryOp::Eq, key);
                    if n == 0 { continue; }
                    let bin = &mut stripes[key as usize][0];
                    if bin.count == 0 {
                        let offset = memchr::memchr(key as u8, data).unwrap();
                        bin.first = Row::new(job.part, (start + offset) as u32);
                    }
                    bin.count += n as u32;
                } else if keep == Some(true) {
                    for (i, &key) in data.iter().enumerate() {
                        stripes[key as usize][i % 4].add(Row::new(job.part, (start + i) as u32));
                    }
                } else {
                    let n = simd::filter_cmp_u8(data, start as u32, *op, *bound, &mut hits);
                    for (i, &off) in hits[..n].iter().enumerate() {
                        stripes[xs[off as usize] as usize][i % 4].add(Row::new(job.part, off));
                    }
                }
            }
        }
        stripes.into_iter().map(|[mut a, b, c, d]| {
            a.merge(b);
            a.merge(c);
            a.merge(d);
            a
        }).collect::<Vec<_>>()
    });
    let mut bins = vec![Bin::default(); 256];
    for partial in counts {
        for (b, p) in bins.iter_mut().zip(partial) { b.merge(p); }
    }
    let state: Vec<_> = plan.fields.iter().map(|f| {
        if matches!(f, Field::Count) { Reduction::Count } else { Reduction::Key }
    }).collect();
    Ok(Some(finish(plan, batches, &bins, &state)))
}

fn finish<'a>(plan: &Plan, batches: &'a [Batch], bins: &[Bin], state: &[Reduction<'_>]) -> Vec<Winner<'a>> {
    let value = |id: usize, i: usize| {
        let b = bins[id];
        let f = &plan.fields[i];
        let cell = match &state[i] {
            Reduction::Count => Cell::Number(i128::from(b.count)),
            Reduction::Ordered(base, step) => Cell::Number(base + id as i128 * step),
            Reduction::RunKey(keys, delta) => Cell::Number(i128::from(keys[id]) + i128::from(*delta)),
            Reduction::Key => f.input().unwrap().at(batches, b.first),
            Reduction::Sum(sums) if matches!(f, Field::Avg(_)) => {
                return Metric::Mean(sums[id] as f64 / f64::from(b.count));
            }
            Reduction::Sum(sums) => Cell::Number(sums[id]),
            Reduction::Distinct(_, _, counts) => Cell::Number(i128::from(counts[id])),
        };
        Metric::Cell(cell)
    };
    let selected = (0..bins.len()).filter(|&i| {
        bins[i].count != 0 && plan.having.is_none_or(|(op, v)| compare(op, i64::from(bins[i].count), v))
    });
    let k = plan.skip.saturating_add(plan.take);
    let ids = if let Some(&(i, desc)) = plan.order.first() && matches!(state[i], Reduction::Ordered(..)) {
        if desc { selected.rev().take(k).collect() } else { selected.take(k).collect() }
    } else if let &[(i, desc)] = plan.order.as_slice() && matches!(plan.fields[i], Field::Count)
        && (1..=4096).contains(&k)
    {
        // Bound temporary storage and bypass dynamic field lookup for
        // the common top-k frequency query.
        let cmp = |&a: &usize, &b: &usize| {
            let c = bins[a].count.cmp(&bins[b].count);
            (if desc { c.reverse() } else { c }).then(bins[a].first.cmp(&bins[b].first))
        };
        let mut ids = Vec::with_capacity(k * 2);
        let mut worst = None;
        for id in selected {
            if worst.is_some_and(|w| !cmp(&id, &w).is_lt()) { continue; }
            ids.push(id);
            if ids.len() == 2 * k {
                worst = Some(*ids.select_nth_unstable_by(k - 1, cmp).1);
                ids.truncate(k);
            }
        }
        take_best(&mut ids, k, cmp);
        ids
    } else {
        let mut ids: Vec<_> = selected.collect();
        take_best(&mut ids, k, |&a, &b| {
            compare_by(plan, |i| value(a, i).compare(value(b, i)), bins[a].first, bins[b].first)
        });
        ids
    };
    ids.into_iter().map(|id| Winner {
        row: bins[id].first,
        values: (0..state.len()).map(|i| value(id, i)).collect(),
    }).collect()
}

#[derive(Clone, Copy)]
enum PairKeys<'a> {
    Single(&'a Codes),
    Compound(&'a Packed<'a>, &'a [Batch]),
}

impl PairKeys<'_> {
    fn visit(self, j: &Work, emit: impl FnMut(Row, u32)) {
        match self {
            Self::Single(ids) => j.visit_codes(&ids.ids[j.part], emit),
            Self::Compound(packed, batches) => for_each_packed_pair(packed, batches, j, emit),
        }
    }
}

fn pairs_by_codes(groups: usize, distinct: &Codes, jobs: &[Work], ids: &Codes) -> Vec<u32> {
    pairs::<false>(groups, distinct, jobs, PairKeys::Single(ids)).1
}

// Sequential IDs let us send a short range to the same writer before
// switching streams. Sampling selects a layout, never an equality rule.
fn sequential(distinct: &Codes, jobs: &[Work]) -> bool {
    if distinct.len < 1 << 20 || jobs.iter().any(|j| j.rows.is_some()) { return false; }
    let mut changes = 0;
    let mut adjacent = 0;
    for j in jobs.iter().step_by(jobs.len().div_ceil(8).max(1)) {
        for w in distinct.ids[j.part][j.range.clone()].windows(2).take(1024) {
            changes += usize::from(w[0] != w[1]);
            adjacent += usize::from(w[1] == w[0].wrapping_add(1));
        }
    }
    changes >= 64 && adjacent * 3 > changes
}

/// Partition by the distinct ID so each pair has only one writer. The
/// slot bits are implicit. Widen when the remaining ID and group bits
/// cannot fit together in a single word.
fn pairs<const TRACK: bool>(
    groups: usize, distinct: &Codes, jobs: &[Work], keys: PairKeys<'_>,
) -> (Vec<Bin>, Vec<u32>) {
    let bits = groups.next_power_of_two().ilog2();
    // Keep the first-group table near 128 KiB per slot on x86. Larger
    // tables avoid excessive scatter on the AArch64 direct-code path.
    let width = if cfg!(target_arch = "x86_64") || (TRACK && matches!(keys, PairKeys::Compound(..))) { 32_768 } else { 262_144 };
    let pages = distinct.len.div_ceil(width).max(pool::query_threads(0)).clamp(1, 256);
    let needed = (distinct.len as u64).div_ceil(1u64 << (32 - bits)) as usize;
    if needed <= 256 && bits <= 24 && sequential(distinct, jobs) {
        packed_pairs::<u32, TRACK, 8>(groups, distinct, jobs, keys, pages.max(needed).next_power_of_two(), |k| k as u32)
    } else if needed <= 256 {
        packed_pairs::<u32, TRACK, 0>(groups, distinct, jobs, keys, pages.max(needed).next_power_of_two(), |k| k as u32)
    } else {
        packed_pairs::<u64, TRACK, 0>(groups, distinct, jobs, keys, pages.next_power_of_two(), |k| k)
    }
}

fn packed_pairs<T: Copy + Into<u64> + Send + Sync, const TRACK: bool, const LOW: u32>(
    groups: usize, distinct: &Codes, jobs: &[Work], keys: PairKeys<'_>,
    slots: usize, pack: impl Fn(u64) -> T + Sync,
) -> (Vec<Bin>, Vec<u32>) {
    let threads = pool::query_threads(0).min(slots);
    let chunks = if cfg!(target_arch = "x86_64") || TRACK {
        pool::query_threads(0).min(jobs.len())
    } else {
        jobs.len()
    };
    let shift = slots.trailing_zeros();
    let mask = slots - 1;
    let bits = groups.next_power_of_two().ilog2();
    let low = (1u32 << LOW) - 1;
    let scattered = pool::collect_parallel(chunks, |t| {
        let total: usize = jobs[t..].iter().step_by(chunks).map(|j| j.range.len()).sum();
        let cap = total.div_ceil(slots);
        let mut parts: Vec<Vec<T>> = (0..slots).map(|_| Vec::with_capacity(cap + cap / 8)).collect();
        let mut bins = if TRACK { vec![Bin::default(); groups] } else { Vec::new() };
        for j in jobs[t..].iter().step_by(chunks) {
            let d = &distinct.ids[j.part];
            let mut scatter = |group: u32, id: u32| {
                // Delete just the slot bits. Preserve the low bits so
                // adjacent codes stay adjacent inside the selected slot.
                let local = ((id >> shift) & !low) | (id & low);
                let key = (u64::from(local) << bits) | u64::from(group);
                parts[(id >> LOW) as usize & mask].push(pack(key));
            };
            if j.rows.is_none() && j.range.len() >= 1024 && let PairKeys::Single(ids) = keys {
                let a = &ids.ids[j.part][j.range.clone()];
                let b = &d[j.range.clone()];
                // A mask is profitable when most rows repeat. Sampling
                // affects only dispatch, never which pairs are retained.
                let changes = (1..=128).filter(|&i| (a[i], b[i]) != (a[i - 1], b[i - 1])).count();
                if changes < 64 {
                    simd::pair_runs(a, b, |start, n| {
                        let group = a[start];
                        if TRACK {
                            let bin = &mut bins[group as usize];
                            if bin.count == 0 { bin.first = Row::new(j.part, (j.range.start + start) as u32); }
                            bin.count += n as u32;
                        }
                        scatter(group, b[start]);
                    });
                    continue;
                }
            }
            let mut previous = None;
            keys.visit(j, |row, group| {
                // Preserve all group weights. Repeated (group, distinct ID)
                // pairs, however, only need one entry in the scatter buffer.
                if TRACK { bins[group as usize].add(row); }
                let id = d[row.offset()];
                if previous == Some((group, id)) { return; }
                previous = Some((group, id));
                scatter(group, id);
            });
        }
        (bins, parts)
    });
    let mut bins = if TRACK { vec![Bin::default(); groups] } else { Vec::new() };
    let mut parts = Vec::with_capacity(scattered.len());
    for (local, page) in scattered {
        if TRACK {
            for (b, x) in bins.iter_mut().zip(local) { b.merge(x); }
        }
        parts.push(page);
    }
    let mask = (1u64 << bits) - 1;
    let partial = pool::collect_parallel(threads, |t| {
        let mut counts = vec![0u32; groups];
        let mut first = vec![u32::MAX; distinct.len.div_ceil(slots).next_multiple_of(1 << LOW)];
        for slot in (t..slots).step_by(threads) {
            first.fill(u32::MAX);
            let mut more = FlatGroupTable::with_capacity(256);
            for part in &parts {
                for &key in &part[slot] {
                    let key = key.into();
                    let id = (key & mask) as u32;
                    let previous = &mut first[(key >> bits) as usize];
                    if *previous == u32::MAX {
                        *previous = id;
                        counts[id as usize] += 1;
                    } else if *previous != id {
                        counts[id as usize] += u32::from(more.insert_or_get(key).1);
                    }
                }
            }
        }
        counts
    });
    let mut total = vec![0u32; groups];
    for v in partial {
        for (t, c) in total.iter_mut().zip(v) { *t += c; }
    }
    (bins, total)
}

#[cfg(test)]
#[test]
fn distinct_slot_bits_preserve_pairs_in_a_partial_final_stripe() {
    let domain = 65_553;
    let values = (0..domain).chain((0..domain).rev()).chain(0..4097).map(|i| i as u32).collect();
    let ids = Codes { ids: vec![values], len: domain, empty: None, coverage: super::DomainCoverage::DenseByConstruction };
    let keys = (0..ids.ids[0].len()).map(|i| ((i / 13) % 179) as u32).collect();
    let groups = Codes { ids: vec![keys], len: 179, empty: None, coverage: super::DomainCoverage::DenseByConstruction };
    let jobs = [Work { part: 0, rows: None, range: 0..ids.ids[0].len() }];
    let keys = PairKeys::Single(&groups);
    for slots in [4, 16, 128, 256] {
        let (bins, counts) = packed_pairs::<u32, true, 0>(179, &ids, &jobs, keys, slots, |k| k as u32);
        let (other, result) = packed_pairs::<u32, true, 8>(179, &ids, &jobs, keys, slots, |k| k as u32);
        assert_eq!(result, counts);
        for (a, b) in bins.iter().zip(other) {
            assert_eq!(a.count, b.count);
            assert!(a.first == b.first);
        }
    }
}

fn for_each_packed_pair(
    packed: &Packed<'_>, batches: &[Batch], j: &Work, mut emit: impl FnMut(Row, u32),
) {
    if let [(p0, 0), (p1, shift1)] = packed.0.as_slice() {
        let part = j.part;
        let shift1 = *shift1;
        enum Col<'a> {
            Code(&'a [u32]),
            Byte(&'a [u8], i64),
            Short(&'a [i16], i64),
            Int(&'a [i32], i64),
            Long(&'a [i64], i64),
        }
        fn resolve<'b>(p: &'b Piece<'b>, batches: &'b [Batch], part: usize) -> Option<Col<'b>> {
            match p {
                Piece::Code(ids) => Some(Col::Code(&ids.ids[part])),
                Piece::Raw(c, lo) => Some(match &batches[part].page(*c).values {
                    Numbers::Byte(xs) => Col::Byte(xs, *lo),
                    Numbers::Short(xs) => Col::Short(xs, *lo),
                    Numbers::Int(xs) => Col::Int(xs, *lo),
                    Numbers::Long(xs) => Col::Long(xs, *lo),
                }),
                _ => None,
            }
        }
        if let (Some(c0), Some(c1)) = (resolve(p0, batches, part), resolve(p1, batches, part)) {
            macro_rules! run_two {
                ($e0:expr, $e1:expr) => {{
                    if let Some(rows) = &j.rows {
                        for &off in &rows[j.range.clone()] {
                            let i = off as usize;
                            emit(Row::new(part, off), ($e0)(i) | (($e1)(i) << shift1));
                        }
                    } else {
                        for i in j.range.clone() {
                            emit(Row::new(part, i as u32), ($e0)(i) | (($e1)(i) << shift1));
                        }
                    }
                    return;
                }};
            }
            match (c0, c1) {
                (Col::Byte(a, lo0), Col::Code(b)) => run_two!(|i: usize| i64::from(a[i]).abs_diff(lo0) as u32, |i: usize| b[i]),
                (Col::Code(a), Col::Byte(b, lo1)) => run_two!(|i: usize| a[i], |i: usize| i64::from(b[i]).abs_diff(lo1) as u32),
                (Col::Code(a), Col::Code(b)) => run_two!(|i: usize| a[i], |i: usize| b[i]),
                (Col::Short(a, lo0), Col::Code(b)) => run_two!(|i: usize| i64::from(a[i]).abs_diff(lo0) as u32, |i: usize| b[i]),
                (Col::Code(a), Col::Short(b, lo1)) => run_two!(|i: usize| a[i], |i: usize| i64::from(b[i]).abs_diff(lo1) as u32),
                (Col::Byte(a, lo0), Col::Byte(b, lo1)) => run_two!(|i: usize| i64::from(a[i]).abs_diff(lo0) as u32, |i: usize| i64::from(b[i]).abs_diff(lo1) as u32),
                (Col::Int(a, lo0), Col::Code(b)) => run_two!(|i: usize| i64::from(a[i]).abs_diff(lo0) as u32, |i: usize| b[i]),
                (Col::Code(a), Col::Int(b, lo1)) => run_two!(|i: usize| a[i], |i: usize| i64::from(b[i]).abs_diff(lo1) as u32),
                (Col::Long(a, lo0), Col::Code(b)) => run_two!(|i: usize| a[i].abs_diff(lo0) as u32, |i: usize| b[i]),
                (Col::Code(a), Col::Long(b, lo1)) => run_two!(|i: usize| a[i], |i: usize| b[i].abs_diff(lo1) as u32),
                _ => {}
            }
        }
    }
    for row in j.iter() {
        emit(row, packed.get(batches, row) as u32);
    }
}

fn sums(key: &Scalar, ids: &Codes, jobs: &[Work], batches: &[Batch]) -> Vec<i128> {
    let threads = pool::query_threads(0).min(jobs.len());
    let partial = pool::collect_parallel(threads, |t| {
        let mut totals = vec![0i128; ids.len];
        for j in jobs[t..].iter().step_by(threads) {
            let part = &batches[j.part];
            let groups = &ids.ids[j.part];
            macro_rules! accumulate {
                ($value:expr) => {
                    for row in j.iter() {
                        totals[groups[row.offset()] as usize] += ($value)(row);
                    }
                };
            }
            match key {
                Scalar::Number(c, delta) => {
                    let xs = &part.page(*c).values;
                    accumulate!(|row: Row| i128::from(xs.get(row.offset())) + i128::from(*delta));
                }
                Scalar::Length(c) => {
                    let page = part.page(*c);
                    let off = &page.text.as_ref().unwrap().offsets;
                    accumulate!(|row: Row| {
                        let code = page.values.get(row.offset()) as usize;
                        i128::from(off[code + 1] - off[code])
                    });
                }
                _ => accumulate!(|row| key.at(batches, row).number()),
            }
        }
        totals
    });
    let mut total = vec![0i128; ids.len];
    for v in partial {
        for (t, c) in total.iter_mut().zip(v) { *t += c; }
    }
    total
}

/// A coarse histogram gives a rigorous upper bound on the count of every
/// key in each bucket. Count candidate keys exactly and require the kth
/// count to beat *every* omitted bucket, including ties. Uniform data or
/// an inconclusive bound falls through to normal exhaustive grouping.
pub(super) fn candidates(ids: &Codes, jobs: &[Work], width: usize, keep: usize, k: usize) -> Option<(Vec<usize>, u32)> {
    let threads = pool::query_threads(0).min(jobs.len());
    let partial = pool::collect_parallel(threads, |t| {
        let mut bins = vec![0u32; width];
        for j in jobs[t..].iter().step_by(threads) {
            let page = &ids.ids[j.part];
            j.visit_codes(page, |_, code| bins[code as usize & (width - 1)] += 1);
        }
        bins
    });
    let mut iter = partial.into_iter();
    let mut counts = iter.next()?;
    for page in iter {
        for (n, &c) in counts.iter_mut().zip(&page) { *n += c; }
    }
    // Select on contiguous counts. A bucket tied at the cutoff cannot
    // supply a winner under the strict proof, so omit all such ties.
    let threshold = *counts.clone().select_nth_unstable(width - keep - 1).1;
    let mut order = Vec::with_capacity(keep);
    for (i, &c) in counts.iter().enumerate() {
        if c > threshold { order.push(i); }
    }
    (order.len() >= k).then_some((order, threshold))
}

fn frequent<'a>(plan: &Plan, batches: &'a [Batch], jobs: &[Work], ids: &Codes, n: usize) -> Option<Vec<Winner<'a>>> {
    let &[(index, true)] = plan.order.as_slice() else { return None };
    let k = plan.skip.saturating_add(plan.take);
    if plan.fields[index] != Field::Count || plan.having.is_some() || !(1..=64).contains(&k)
        || n < 2_000_000 || ids.len < 262_144
    {
        return None;
    }
    let width = (n / 192).clamp(16_384, 262_144).next_power_of_two();
    let threads = pool::query_threads(0).min(jobs.len());
    let keep = (k * 8).max(64);
    let (order, threshold) = candidates(ids, jobs, width, keep, k)?;
    let stride = ids.len.div_ceil(width);
    let len = order.len() * stride;
    if len.saturating_mul(threads) > 4_194_304 { return None; }
    // Probe a small table before the much wider exact bucket map.
    // Both widths are powers of two and the histogram is at least
    // twice as wide, so this prefilter can only add false positives.
    const WIDTH: usize = 8192;
    let mut base = vec![u32::MAX; width];
    let mut allowed = vec![false; WIDTH];
    for (i, &b) in order.iter().enumerate() {
        base[b] = (i * stride) as u32;
        allowed[b & (WIDTH - 1)] = true;
    }
    let partial = pool::collect_parallel(threads, |t| {
        let mut bins = vec![Bin::default(); len];
        for j in jobs[t..].iter().step_by(threads) {
            let page = &ids.ids[j.part];
            j.visit_matches(page, |id| allowed[id as usize & (WIDTH - 1)], |row, id| {
                let id = id as usize;
                let start = base[id & (width - 1)];
                if start != u32::MAX { bins[start as usize + id / width].add(row); }
            });
        }
        bins
    });
    let mut bins = vec![Bin::default(); len];
    for partial in partial {
        for (b, p) in bins.iter_mut().zip(partial) { b.merge(p); }
    }
    if bins.iter().filter(|b| b.count > threshold).take(k).count() != k { return None; }
    let state: Vec<_> = plan.fields.iter().map(|f| {
        if f == &Field::Count { Reduction::Count } else { Reduction::Key }
    }).collect();
    Some(finish(plan, batches, &bins, &state))
}

/// A few small categorical columns often fit in a single narrow ID. Use
/// the same exact pair reduction without a hash table of composite groups.
pub(super) fn compound_distinct<'a>(keys: &[Scalar], plan: &Plan, batches: &'a [Batch], jobs: &[Work]) -> Option<Vec<Winner<'a>>> {
    if keys.len() < 2 || jobs.is_empty() || !plan.fields.iter().any(|f| matches!(f, Field::Distinct(_))) {
        return None;
    }
    let packed = Packed::build(keys, batches)?;
    if packed.1 > 16 { return None; }
    let size: usize = 1 << packed.1;
    distinct_groups(plan, batches, jobs, size, PairKeys::Compound(&packed, batches))
}

fn distinct_groups<'a>(
    plan: &Plan, batches: &'a [Batch], jobs: &[Work], size: usize, domain: PairKeys<'_>,
) -> Option<Vec<Winner<'a>>> {
    let mut distinct_fields = Vec::new();
    for (i, field) in plan.fields.iter().enumerate() {
        match field {
            Field::Key(_) | Field::Count => {}
            Field::Distinct(key) => distinct_fields.push((i, codes(key, batches)?)),
            _ => return None,
        }
    }
    // Count the groups and record their first rows while scattering
    // the first distinct measure. Further measures need only the IDs.
    let &(_, first) = distinct_fields.first()?;
    let (bins, first_counts) = pairs::<true>(size, first, jobs, domain);
    let mut distinct_counts = vec![first_counts];
    for &(_, other) in &distinct_fields[1..] {
        distinct_counts.push(pairs::<false>(size, other, jobs, domain).1);
    }
    let mut distinct_iter = distinct_counts.into_iter();
    let state: Vec<_> = plan.fields.iter().map(|field| match field {
        Field::Key(_) => Reduction::Key,
        Field::Count => Reduction::Count,
        Field::Distinct(key) => {
            Reduction::Distinct(codes(key, batches).unwrap(), FlatGroupTable::with_capacity(0), distinct_iter.next().unwrap())
        }
        _ => unreachable!(),
    }).collect();
    Some(finish(plan, batches, &bins, &state))
}

/// Time buckets often cover only a few hours or days. Derive the range
/// from live pages and reduce into a bounded array, including before 1970.
pub(super) fn time_counts<'a>(key: &Scalar, plan: &Plan, batches: &'a [Batch], jobs: &[Work]) -> Option<Vec<Winner<'a>>> {
    let (Scalar::Minute(c) | Scalar::TruncateMinute(c)) = key else { return None };
    if jobs.is_empty() || !plan.fields.iter().all(|f| matches!(f, Field::Key(_) | Field::Count)) {
        return None;
    }
    let hour = matches!(key, Scalar::Minute(_));
    let (lo, hi) = if hour { (0, 59) } else {
        let (min, max) = jobs.iter().filter_map(|j| batches[j.part].page(*c).bounds)
            .reduce(|(a, b), (x, y)| (a.min(x), b.max(y)))?;
        (min.div_euclid(60), max.div_euclid(60))
    };
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    if hi.abs_diff(lo) >= n.clamp(60, 65_536) as u64 { return None; }
    let len = (hi - lo + 1) as usize;
    let threads = pool::query_threads(0).min(jobs.len());
    fn add<T: Copy + Into<i64>>(xs: &[T], job: &Work, bins: &mut [Bin], hour: bool, lo: i64) {
        let mut visit = |offset: u32| {
            let minute = xs[offset as usize].into().div_euclid(60);
            let id = if hour { minute.rem_euclid(60) } else { minute - lo };
            bins[id as usize].add(Row::new(job.part, offset));
        };
        if let Some(rows) = &job.rows {
            for &i in &rows[job.range.clone()] { visit(i); }
        } else {
            for i in job.range.clone() { visit(i as u32); }
        }
    }
    let partial = pool::collect_parallel(threads, |t| {
        let mut bins = vec![Bin::default(); len];
        for j in jobs[t..].iter().step_by(threads) {
            match &batches[j.part].page(*c).values {
                Numbers::Byte(v) => add(&v[..], j, &mut bins, hour, lo),
                Numbers::Short(v) => add(&v[..], j, &mut bins, hour, lo),
                Numbers::Int(v) => add(&v[..], j, &mut bins, hour, lo),
                Numbers::Long(v) => add(&v[..], j, &mut bins, hour, lo),
            }
        }
        bins
    });
    let mut bins = vec![Bin::default(); len];
    for partial in partial {
        for (b, p) in bins.iter_mut().zip(partial) { b.merge(p); }
    }
    let step = if hour { 1 } else { 60 };
    let state: Vec<_> = plan.fields.iter().map(|f| {
        if f == &Field::Count { Reduction::Count }
        else if f.input() == Some(key) { Reduction::Ordered(i128::from(lo) * step, step) }
        else { Reduction::Key }
    }).collect();
    Some(finish(plan, batches, &bins, &state))
}

// Many repeated IDs share a dictionary. Use one compact lookup per
// row when the selected ranges justify building a temporary table.
// Check all high bits before using any narrowed value.
fn narrow_lengths(offsets: &[i32], rows: usize) -> Option<Vec<u16>> {
    if rows < 16_384 || offsets.len() > rows / 2 || !crate::memory::fits_scratch(offsets.len() * 2) {
        return None;
    }
    let mut used = 0u32;
    let table: Vec<_> = offsets.windows(2).map(|w| {
        let n = (w[1] - w[0]) as u32;
        used |= n;
        n as u16
    }).collect();
    (used <= u16::MAX as u32).then_some(table)
}

#[cfg(test)]
#[test]
fn compact_lengths_require_complete_precision_and_sufficient_coverage() {
    assert_eq!(narrow_lengths(&[0, 0, 65_535, 65_538], 16_384).unwrap(), [0, 65_535, 3]);
    assert!(narrow_lengths(&[0, 99, 65_635, 65_636], 16_384).is_none());
    assert!(narrow_lengths(&[0, i32::MAX], 16_384).is_none());
    assert!(narrow_lengths(&[0, 0, 12], 128).is_none());
    assert!(narrow_lengths(&vec![0; 8193], 16_384).is_none());
}

// Long runs of identical integer keys need only one counter update per
// run. Fold the optional empty-string test into the length reduction.
pub(super) fn run_lengths<'a>(
    store: &mut super::Archive, plan: &Plan, batches: &'a mut [Batch],
) -> super::Result<Option<Vec<Winner<'a>>>> {
    let [Scalar::Number(key, _)] = &plan.keys[..] else { return Ok(None); };
    if store.rows.iter().sum::<usize>() < 65_536 { return Ok(None); }
    let mut column = None;
    for field in &plan.fields {
        match field {
            Field::Key(_) | Field::Count => {}
            Field::Avg(Scalar::Length(c)) | Field::Sum(Scalar::Length(c)) if column.is_none() => column = Some(*c),
            _ => return Ok(None),
        }
    }
    let Some(col) = column else { return Ok(None); };
    let skip_empty = match &plan.filters[..] {
        [] => false,
        [(c, super::Test::Text(s, true))] if *c == col && s.is_empty() => true,
        _ => return Ok(None),
    };
    let parts: Vec<_> = (0..batches.len()).collect();
    let mut jobs = Vec::new();
    let threads = pool::query_threads(0);
    for (p, b) in batches.iter().enumerate() {
        super::split_jobs(&mut jobs, p, b.len, None, batches.len(), threads);
    }
    // Bound the scratch arrays even when many small partitions are
    // present. Shuffled columns fall through to ordinary grouping.
    let cap = 65_536 / jobs.len();
    let limit = |n: usize| n.div_ceil(512).max(4).min(cap);
    let capacity: usize = jobs.iter().map(|j| limit(j.range.len())).sum();
    if !crate::memory::fits_scratch(capacity * 128) { return Ok(None); }
    let compressed = store.index.as_ref().is_some_and(|idx| idx.columns[*key] & super::super::index::CLUSTERED != 0);
    let ranges = if compressed {
        let input = store.read_runs(*key)?;
        pool::collect_parallel(jobs.len(), |i| {
            let job = &jobs[i];
            let data = input.part(job.part);
            let mut start = job.range.start;
            let first = data.partition_point(|run| run.end as usize <= start);
            let mut runs = Vec::new();
            for r in &data[first..] {
                if start == job.range.end { break; }
                if runs.len() == cap { return None; }
                let end = (r.end as usize).min(job.range.end);
                runs.push((i64::from(r.value), start..end));
                start = end;
            }
            Some(runs)
        })
    } else {
        store.fetch(batches, &[*key], &parts)?;
        pool::collect_parallel(jobs.len(), |i| {
            let job = &jobs[i];
            let page = batches[job.part].page(*key);
            let mut runs = Vec::<(i64, std::ops::Range<usize>)>::new();
            let limit = limit(job.range.len());
            let mut push = |key: i64, start: usize, end: usize| {
                if let Some((last, span)) = runs.last_mut() && *last == key {
                    span.end = end;
                } else {
                    if runs.len() == limit { return None; }
                    runs.push((key, start..end));
                }
                Some(())
            };
            let mut start = job.range.start;
            while start < job.range.end {
                let block = start / super::BLOCK_ROWS;
                let end = ((block + 1) * super::BLOCK_ROWS).min(job.range.end);
                // An equal block minimum and maximum prove the whole run.
                if let Some(&(lo, hi)) = page.blocks.get(block) && lo == hi {
                    push(lo, start, end)?;
                    start = end;
                } else {
                    while start < end {
                        let key = page.values.get(start);
                        let first = start;
                        start += 1;
                        while start < end && page.values.get(start) == key { start += 1; }
                        push(key, first, start)?;
                    }
                }
            }
            Some(runs)
        })
    };
    let Some(mut ranges) = ranges.into_iter().collect::<Option<Vec<_>>>() else { return Ok(None); };
    // Removing empty spellings can only decrease a count. Add up all
    // runs of each key across jobs before discarding any of its rows.
    let threshold = match plan.having {
        Some((super::BinaryOp::Gt, n)) => n.saturating_add(1),
        Some((super::BinaryOp::GtEq | super::BinaryOp::Eq, n)) => n,
        _ => 0,
    };
    let mut parts = parts;
    // A first ordinary offset scan validates the entire column for
    // later reads. Preserve that benefit when retention is enabled.
    if threshold > 1 && (store.index.is_some() || store.validated_text[col] || store.capacity == 0) {
        let mut upper = crate::fast_hash::FastHashMap::<i64, i64>::default();
        for (key, range) in ranges.iter().flatten() {
            *upper.entry(*key).or_default() += range.len() as i64;
        }
        parts.clear();
        for (runs, job) in ranges.iter_mut().zip(&jobs) {
            runs.retain(|(k, _)| upper[k] >= threshold);
            if !runs.is_empty() && parts.last() != Some(&job.part) { parts.push(job.part); }
        }
        if parts.is_empty() { return Ok(Some(Vec::new())); }
    }
    store.fetch_view(batches, &[col], &parts, true)?;
    let summaries = pool::collect_parallel(jobs.len(), |i| {
        if ranges[i].is_empty() { return Vec::new(); }
        let p = jobs[i].part;
        let page = batches[p].page(col);
        let off = &page.text.as_ref().unwrap().offsets[..];
        let widths = narrow_lengths(off, ranges[i].iter().map(|(_, r)| r.len()).sum());
        fn fold<T: Copy + Into<i64>>(
            ids: &[T], lookup: impl Fn(usize) -> i32, skip_empty: bool, part: usize, start: usize,
        ) -> (Bin, i64) {
            let len = |v: T| lookup(v.into() as usize);
            let mut sum = 0i64;
            let mut count = 0u32;
            for &v in ids {
                let n = len(v);
                count += u32::from(!skip_empty || n > 0);
                sum += i64::from(n);
            }
            let first = if skip_empty && count > 0 { ids.iter().position(|&v| len(v) > 0).unwrap() } else { 0 };
            (Bin { first: Row::new(part, (start + first) as u32), count }, sum)
        }
        ranges[i].iter().map(|(key, range)| {
            macro_rules! scan {
                ($xs:expr) => {{
                    let ids = &$xs[range.clone()];
                    if let Some(w) = widths.as_deref() {
                        fold(ids, |id| i32::from(w[id]), skip_empty, p, range.start)
                    } else {
                        fold(ids, |id| off[id + 1] - off[id], skip_empty, p, range.start)
                    }
                }};
            }
            let (bin, sum) = match &page.values {
                Numbers::Byte(xs) => scan!(xs),
                Numbers::Short(xs) => scan!(xs),
                Numbers::Int(xs) => scan!(xs),
                Numbers::Long(xs) => scan!(xs),
            };
            (*key, bin, sum)
        }).collect::<Vec<_>>()
    });
    let mut ids = FlatGroupTable::with_capacity(256);
    let mut keys = Vec::new();
    let mut bins = Vec::new();
    let mut sums = Vec::new();
    for (key, bin, sum) in summaries.into_iter().flatten() {
        if bin.count == 0 { continue; }
        let (id, fresh) = ids.insert_or_get(key as u64);
        if fresh {
            keys.push(key);
            bins.push(Bin::default());
            sums.push(0i128);
        }
        bins[id].merge(bin);
        sums[id] += i128::from(sum);
    }
    let state: Vec<_> = plan.fields.iter().map(|f| match f {
        Field::Count => Reduction::Count,
        Field::Key(Scalar::Number(_, delta)) => Reduction::RunKey(&keys, *delta),
        Field::Key(_) => Reduction::Key,
        _ => Reduction::Sum(std::mem::take(&mut sums)),
    }).collect();
    Ok(Some(finish(plan, batches, &bins, &state)))
}

// Accumulate short measures alongside the count. Every dictionary
// offset fits in a signed 32-bit integer and there are fewer than 2^32
// rows, so even the sum of all lengths fits in a signed 64-bit integer.
fn lengths<'a>(plan: &Plan, batches: &'a [Batch], jobs: &[Work], ids: &Codes, column: usize) -> Vec<Winner<'a>> {
    let threads = pool::query_threads(0).min(jobs.len());
    let counts = pool::collect_parallel(threads, |t| {
        let mut bins = vec![(Bin::default(), 0i64); ids.len];
        for job in jobs[t..].iter().step_by(threads) {
            let groups = &ids.ids[job.part];
            let page = batches[job.part].page(column);
            let off = &page.text.as_ref().unwrap().offsets[..];
            macro_rules! scan {
                ($v:expr) => {{
                    let ids = &$v[..];
                    job.visit_codes(groups, |row, group| {
                        let code = ids[row.offset()] as usize;
                        let (bin, sum) = &mut bins[group as usize];
                        bin.add(row);
                        *sum += i64::from(off[code + 1] - off[code]);
                    });
                }};
            }
            match &page.values {
                Numbers::Byte(v) => scan!(v),
                Numbers::Short(v) => scan!(v),
                Numbers::Int(v) => scan!(v),
                Numbers::Long(v) => scan!(v),
            }
        }
        bins
    });
    let mut bins = vec![Bin::default(); ids.len];
    let mut sums = vec![0i128; ids.len];
    for partial in counts {
        for (i, (b, n)) in partial.into_iter().enumerate() {
            bins[i].merge(b);
            sums[i] += i128::from(n);
        }
    }
    let state: Vec<_> = plan.fields.iter().map(|f| match f {
        Field::Count => Reduction::Count,
        Field::Key(_) => Reduction::Key,
        _ => Reduction::Sum(std::mem::take(&mut sums)),
    }).collect();
    finish(plan, batches, &bins, &state)
}

/// A pair of narrow integer measures and the group count fit together
/// in L2 for small domains. Fewer than 2^32 signed 32-bit inputs cannot
/// overflow i64. Apply offsets after reduction in the wider accumulator.
fn paired_totals<'a>(plan: &Plan, batches: &'a [Batch], jobs: &[Work], ids: &Codes) -> Option<Vec<Winner<'a>>> {
    let mut measures = plan.fields.iter().filter_map(|f| match f {
        Field::Sum(x) | Field::Avg(x) => Some(x),
        _ => None,
    });
    let Scalar::Number(a, da) = *measures.next()? else { return None };
    let Scalar::Number(b, db) = *measures.next()? else { return None };
    if measures.next().is_some() || jobs.iter().any(|j| {
        [a, b].iter().any(|&c| matches!(batches[j.part].page(c).values, super::Numbers::Long(_)))
    }) {
        return None;
    }
    let threads = pool::query_threads(0).min(jobs.len());
    // Adjacent equal groups serialize additions through a single bin.
    // For clustered inputs, stripe each bin across four independent
    // accumulators. The sample controls storage only, never row selection.
    let striped = ids.len <= 8192
        && crate::memory::fits_scratch(ids.len * threads * 4 * size_of::<(Bin, i64, i64)>())
        && jobs.iter().all(|j| j.rows.is_none() && j.range.len() >= 1024)
        && jobs.iter().map(|j| {
            let sample = &ids.ids[j.part][j.range.start..=j.range.start + 128];
            sample.windows(2).filter(|pair| pair[0] == pair[1]).count()
        }).sum::<usize>() > 64 * jobs.len();
    let lanes = if striped { 4 } else { 1 };
    let partial = pool::collect_parallel(threads, |t| {
        let mut bins = vec![(Bin::default(), 0i64, 0i64); ids.len * lanes];
        for j in jobs[t..].iter().step_by(threads) {
            // The guard above excludes 64-bit inputs. Dispatch both
            // physical widths once per job so all inputs are slices.
            fn add<A: Copy + Into<i64>, B: Copy + Into<i64>>(
                j: &Work, codes: &[u32], bins: &mut [(Bin, i64, i64)], a: &[A], b: &[B], striped: bool,
            ) {
                let mut update = |row: Row, slot: usize| {
                    let i = row.offset();
                    let (bin, left, right) = &mut bins[slot];
                    bin.add(row);
                    *left += a[i].into();
                    *right += b[i].into();
                };
                if striped {
                    j.visit_codes(codes, |row, group| update(row, group as usize * 4 + (row.offset() & 3)));
                } else {
                    j.visit_codes(codes, |row, group| update(row, group as usize));
                }
            }
            let codes = &ids.ids[j.part];
            let x = &batches[j.part].page(a).values;
            let y = &batches[j.part].page(b).values;
            macro_rules! second {
                ($a:expr) => {
                    match y {
                        Numbers::Byte(v) => add(j, codes, &mut bins, &$a[..], &v[..], striped),
                        Numbers::Short(v) => add(j, codes, &mut bins, &$a[..], &v[..], striped),
                        Numbers::Int(v) => add(j, codes, &mut bins, &$a[..], &v[..], striped),
                        Numbers::Long(_) => unreachable!(),
                    }
                };
            }
            match x {
                Numbers::Byte(v) => second!(v),
                Numbers::Short(v) => second!(v),
                Numbers::Int(v) => second!(v),
                Numbers::Long(_) => unreachable!(),
            }
        }
        bins
    });
    let mut bins = vec![Bin::default(); ids.len];
    let mut left = vec![0i128; ids.len];
    let mut right = vec![0i128; ids.len];
    for part in partial {
        for (i, (bin, x, y)) in part.into_iter().enumerate() {
            let i = i / lanes;
            bins[i].merge(bin);
            left[i] += i128::from(x) + i128::from(bin.count) * i128::from(da);
            right[i] += i128::from(y) + i128::from(bin.count) * i128::from(db);
        }
    }
    let mut totals = [left, right].into_iter();
    let mut state = Vec::with_capacity(plan.fields.len());
    for f in &plan.fields {
        state.push(match f {
            Field::Key(_) => Reduction::Key,
            Field::Count => Reduction::Count,
            Field::Sum(_) | Field::Avg(_) => Reduction::Sum(totals.next()?),
            Field::Distinct(x) => {
                let other = codes(x, batches)?;
                let counts = pairs_by_codes(ids.len, other, jobs, ids);
                Reduction::Distinct(other, FlatGroupTable::with_capacity(0), counts)
            }
            _ => return None,
        });
    }
    Some(finish(plan, batches, &bins, &state))
}

pub(super) fn grouped<'a>(plan: &Plan, batches: &'a [Batch], jobs: &[Work], ids: &Codes) -> Option<Vec<Vec<Winner<'a>>>> {
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    if n == 0 || n * 3 < ids.len { return None; }
    let mut active = Vec::new();
    for (i, f) in plan.fields.iter().enumerate() {
        match f {
            Field::Key(_) | Field::Count => {}
            Field::Min(_) | Field::Max(_) => return None,
            Field::Distinct(x) if codes(x, batches).is_none() => return None,
            _ => active.push((i, f.input().unwrap())),
        }
    }
    let threads = pool::query_threads(0).min(jobs.len());
    if active.is_empty() && let Some(top) = frequent(plan, batches, jobs, ids, n) {
        return Some(vec![top]);
    }
    let private = if active.is_empty() { 512 * 1024 } else { 32 * 1024 / active.len() };
    if ids.len <= private {
        if !active.is_empty() && active.iter().all(|(i, _)| matches!(plan.fields[*i], Field::Distinct(_))) {
            return distinct_groups(plan, batches, jobs, ids.len, PairKeys::Single(ids)).map(|rows| vec![rows]);
        }
        if active.len() >= 2 && let Some(rows) = paired_totals(plan, batches, jobs, ids) {
            return Some(vec![rows]);
        }
        if let [(i, Scalar::Length(c))] = active.as_slice()
            && matches!(plan.fields[*i], Field::Sum(_) | Field::Avg(_))
        {
            return Some(vec![lengths(plan, batches, jobs, ids, *c)]);
        }
        // Small domains fit in worker-private arrays. Merge disjoint
        // stripes of the arrays, preserving first-row tie breaking.
        let counts = pool::collect_parallel(threads, |t| {
            let mut bins = vec![Bin::default(); ids.len];
            for job in jobs[t..].iter().step_by(threads) {
                let page = &ids.ids[job.part];
                job.visit_codes(page, |row, code| bins[code as usize].add(row));
            }
            bins
        });
        let state: Vec<_> = plan.fields.iter().map(|f| match f {
            Field::Count => Reduction::Count,
            Field::Key(_) => Reduction::Key,
            Field::Distinct(x) => {
                let other = codes(x, batches).unwrap();
                Reduction::Distinct(other, FlatGroupTable::with_capacity(0), pairs_by_codes(ids.len, other, jobs, ids))
            }
            _ => Reduction::Sum(sums(f.input().unwrap(), ids, jobs, batches)),
        }).collect();
        if !active.is_empty() {
            let mut bins = vec![Bin::default(); ids.len];
            for partial in counts {
                for (b, p) in bins.iter_mut().zip(partial) {
                    b.merge(p);
                }
            }
            return Some(vec![finish(plan, batches, &bins, &state)]);
        }
        return Some(pool::map_chunks(ids.len, 128, 4096, threads, |range| {
            let mut bins = vec![Bin::default(); range.len()];
            for partial in &counts {
                for (b, p) in bins.iter_mut().zip(&partial[range.clone()]) {
                    b.merge(*p);
                }
            }
            finish(plan, batches, &bins, &state)
        }));
    }

    // Carry the local ID with the row. Re-reading codes from scattered
    // rows during reduction would evict the direct-address array.
    let slots = n.div_ceil(65_536).clamp(1, 256).next_power_of_two().min(ids.len.next_power_of_two());
    let shift = slots.trailing_zeros();
    let parts = pool::collect_parallel(jobs.len(), |i| {
        let job = &jobs[i];
        let page = &ids.ids[job.part];
        let size = job.range.len().div_ceil(slots);
        let mut parts: Vec<Vec<(Row, u32)>> = (0..slots).map(|_| Vec::with_capacity(size + size / 8)).collect();
        job.visit_codes(page, |row, code| {
            let k = code as usize;
            parts[k & (slots - 1)].push((row, (k >> shift) as u32));
        });
        parts
    });
    let len = ids.len.div_ceil(slots);
    Some(pool::collect_parallel(slots, |slot| {
        let mut bins = vec![Bin::default(); len];
        let mut state: Vec<_> = plan.fields.iter().map(|f| match f {
            Field::Count => Reduction::Count,
            Field::Key(_) => Reduction::Key,
            Field::Distinct(x) => Reduction::Distinct(codes(x, batches).unwrap(),
                FlatGroupTable::with_capacity((n / slots / 8).clamp(64, 65_536)), vec![0; len]),
            _ => Reduction::Sum(vec![0; len]),
        }).collect();
        for page in &parts {
            for &(row, id) in &page[slot] {
                let id = id as usize;
                bins[id].add(row);
                for &(i, x) in &active {
                    match &mut state[i] {
                        Reduction::Sum(sums) => sums[id] += x.at(batches, row).number(),
                        Reduction::Distinct(other, seen, counts) => {
                            let value = other.ids[row.part()][row.offset()];
                            let key = (id as u64) << 32 | u64::from(value);
                            counts[id] += u32::from(seen.insert_or_get(key).1);
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        finish(plan, batches, &bins, &state)
    }))
}
