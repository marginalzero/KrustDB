//! Bounded GROUP BY plans. Delay measures that cannot affect the winners.
use super::{Archive, Batch, Cell, Entry, Field, Groups, Metric, Numbers, Packed, Partitioned, Piece, Plan, Result, Row, Scalar, SqlValue, Stored, Tagged, Winner, Work, codes, compare, dense, partition, pool, reduce, take_best};
use crate::fast_hash::{FastHashMap, mix64};

pub(super) fn just_counts(plan: &Plan) -> bool {
    plan.fields.iter().all(|f| matches!(f, Field::Count | Field::Key(_)))
}

/// With no ORDER BY or HAVING, first appearance determines the requested
/// groups. Once this prefix is known, only these groups need to be counted.
pub(super) fn prefix<'a>(keys: &[Scalar], plan: &Plan, batches: &'a [Batch], jobs: &[Work]) -> Option<Vec<Winner<'a>>> {
    let cap = plan.skip.saturating_add(plan.take);
    if !(1..=128).contains(&cap) || !plan.order.is_empty() || plan.having.is_some() || !just_counts(plan) {
        return None;
    }
    let packed = Packed::build(keys, batches)?;
    let (Piece::Code(first), _) = packed.0.first()? else { return None };
    const WIDTH: usize = 8192;
    let bucket = |code: u32| code as usize & (WIDTH - 1);
    let mut allowed = vec![false; WIDTH];
    let mut groups = FastHashMap::default();
    let mut entries = Vec::new();
    for row in jobs.iter().flat_map(Work::iter).take(4096) {
        let k = packed.get(batches, row);
        if let std::collections::hash_map::Entry::Vacant(e) = groups.entry(k) {
            allowed[bucket(first.ids[row.part()][row.offset()])] = true;
            e.insert(entries.len());
            entries.push(Entry { hash: mix64(k), row, weight: 0 });
            if entries.len() == cap { break; }
        }
    }
    if entries.len() != cap { return None; }
    let partial = pool::collect_parallel(jobs.len(), |i| {
        let mut counts = vec![0u32; cap];
        let j = &jobs[i];
        let page = &first.ids[j.part];
        j.visit_matches(page, |code| allowed[bucket(code)], |row, _| {
            if let Some(&id) = groups.get(&packed.get(batches, row)) { counts[id] += 1; }
        });
        counts
    });
    for counts in partial {
        for (e, n) in entries.iter_mut().zip(counts) { e.weight += n; }
    }
    Some(reduce(plan, batches, entries.into_iter(), cap, true))
}

/// On nearly unique numeric keys, only a small fraction of rows need a
/// full group record. A bit set twice means "possibly repeated". Refine
/// those rows with exact key comparisons. Rows seen once in a bucket are
/// guaranteed singletons, so only the first k can win a count tie.
fn mostly_unique(plan: &Plan, batches: &[Batch], parts: &Partitioned<impl Stored>, slot: usize, cap: usize) -> Option<Vec<Entry>> {
    let n = parts.len(slot);
    if !(8192..=524_288).contains(&n) || parts.exact || !plan.keys.iter().all(|key| matches!(key, Scalar::Number(..) | Scalar::Code(..))) {
        return None;
    }
    // The partitioner uses low bits. The next bits address a bounded
    // bitmap, trading up to 1 MiB per worker for fewer false repetitions.
    let workers = parts.slots.min(pool::query_threads(0));
    let preferred = (n / 2).next_power_of_two().min(65_536);
    let words = if crate::memory::fits_scratch(preferred * size_of::<(u64, u64)>() * workers) {
        preferred
    } else {
        // A smaller filter is still exact and avoids a full group table.
        (n / 8).next_power_of_two()
    };
    let mut flags = vec![(0u64, 0u64); words];
    let bucket = |hash: u64| ((hash >> 22) as usize & (words - 1), 1u64 << ((hash >> 16) & 63));
    let mut duplicates = 0;
    for e in parts.entries(slot) {
        let (i, bit) = bucket(e.hash);
        let (seen, repeated) = &mut flags[i];
        duplicates += usize::from(*seen & bit != 0);
        if duplicates > n / 8 { return None; }
        *repeated |= *seen & bit;
        *seen |= bit;
    }
    let mut groups = Groups::new(duplicates * 2);
    let mut singles = Vec::with_capacity(cap);
    for e in parts.entries(slot) {
        let (i, bit) = bucket(e.hash);
        if flags[i].1 & bit != 0 {
            groups.insert(e, &plan.keys, batches);
        } else if singles.len() < cap {
            // Raw numeric rows arrive in source order with unit weight.
            singles.push(e);
        }
    }
    groups.groups.extend(singles);
    Some(groups.groups)
}

/// Use an eight-byte scratch record for pairs too wide to encode
/// exactly. The normal reducer will check raw values on every tag hit.
pub(super) fn wide_pairs<'a>(
    keys: &[Scalar], store: &mut Archive, plan: &Plan, batches: &'a mut [Batch], jobs: &[Work],
    deferred: &[usize], sizes: &[bool],
) -> Result<Option<Vec<Winner<'a>>>> {
    let [a, b] = keys else { return Ok(None) };
    if !keys.iter().all(|k| matches!(k, Scalar::Number(..) | Scalar::Code(..))) { return Ok(None); }
    let &[(idx, _)] = plan.order.as_slice() else { return Ok(None) };
    if plan.fields[idx] != Field::Count || !(1..=16_384).contains(&plan.skip.saturating_add(plan.take))
        || Packed::build(keys, batches).is_some()
    {
        return Ok(None);
    }
    let rows = jobs.iter().map(|j| j.range.len()).sum::<usize>();
    // Small filtered inputs can still have thousands of distinct pairs.
    // Give those reductions enough independent buckets for the pool,
    // without multiplying the fan-out for large unfiltered scans.
    let target = pool::query_threads(0).saturating_mul(4).min(rows / 4096);
    let slots = rows.div_ceil(65_536).max(target).clamp(1, 1024).next_power_of_two();
    // A wide pair can hold 16 bytes of keys and eight bytes of temporary
    // row references per row. For short pages under memory pressure, pay
    // for more passes instead of keeping every reference at once.
    let cap = plan.skip + plan.take;
    let parts = if Archive::needs_bounded_scan(rows, store.memory_target) && cap <= 128 {
        bounded_pairs([a, b], plan, batches, jobs, slots.max(2), cap)
    } else {
        pair_pages([a, b], batches, jobs, slots, 0, slots)
    };
    counts(store, plan, batches, &parts, deferred, sizes)
}

fn pair_pages(
    [a, b]: [&Scalar; 2], batches: &[Batch], jobs: &[Work], slots: usize, start: usize, width: usize,
) -> Partitioned<Tagged> {
    let mask = slots - 1;
    let pages = pool::collect_parallel(jobs.len(), |p| {
        let job = &jobs[p];
        let batch = &batches[job.part];
        let cap = job.range.len().div_ceil(slots);
        let mut parts: Vec<Vec<Tagged>> = (0..width).map(|_| Vec::with_capacity(cap + cap / 8)).collect();
        enum Slice<'b> {
            Byte(&'b [u8]),
            Short(&'b [i16]),
            Int(&'b [i32]),
            Long(&'b [i64]),
            Code(&'b [u32]),
        }
        let slice = |key: &Scalar| match *key {
            Scalar::Number(c, _) => match &batch.page(c).values {
                Numbers::Byte(v) => Slice::Byte(v),
                Numbers::Short(v) => Slice::Short(v),
                Numbers::Int(v) => Slice::Int(v),
                Numbers::Long(v) => Slice::Long(v),
            },
            Scalar::Code(c, _) => Slice::Code(&batch.codes[c].as_ref().unwrap().ids[job.part]),
            _ => unreachable!(),
        };
        #[inline(always)]
        fn scatter<FA: Fn(usize) -> u64, FB: Fn(usize) -> u64>(
            job: &Work, mask: usize, start: usize, parts: &mut [Vec<Tagged>], fa: FA, fb: FB,
        ) {
            let part = job.part;
            if parts.len() != mask + 1 {
                for row in job.iter() {
                    let i = row.offset();
                    let hash = crate::fast_hash::mix128((fa(i) as u128) << 64 | fb(i) as u128);
                    if let Some(page) = parts.get_mut((hash as usize & mask).wrapping_sub(start)) {
                        page.push(Tagged((hash >> 16) as u32, row));
                    }
                }
                return;
            }
            if let Some(rows) = &job.rows {
                for &off in &rows[job.range.clone()] {
                    let i = off as usize;
                    let hash = crate::fast_hash::mix128((fa(i) as u128) << 64 | fb(i) as u128);
                    parts[hash as usize & mask].push(Tagged((hash >> 16) as u32, Row::new(part, off)));
                }
            } else {
                for i in job.range.clone() {
                    let hash = crate::fast_hash::mix128((fa(i) as u128) << 64 | fb(i) as u128);
                    parts[hash as usize & mask].push(Tagged((hash >> 16) as u32, Row::new(part, i as u32)));
                }
            }
        }
        macro_rules! dispatch_b {
            ($fa:expr, $sb:expr) => {
                match $sb {
                    Slice::Byte(v) => scatter(job, mask, start, &mut parts, $fa, |i| u64::from(v[i])),
                    Slice::Short(v) => scatter(job, mask, start, &mut parts, $fa, |i| i64::from(v[i]) as u64),
                    Slice::Int(v) => scatter(job, mask, start, &mut parts, $fa, |i| i64::from(v[i]) as u64),
                    Slice::Long(v) => scatter(job, mask, start, &mut parts, $fa, |i| v[i] as u64),
                    Slice::Code(v) => scatter(job, mask, start, &mut parts, $fa, |i| u64::from(v[i])),
                }
            };
        }
        let (sa, sb) = (slice(a), slice(b));
        match sa {
            Slice::Byte(v) => dispatch_b!(|i| u64::from(v[i]), sb),
            Slice::Short(v) => dispatch_b!(|i| i64::from(v[i]) as u64, sb),
            Slice::Int(v) => dispatch_b!(|i| i64::from(v[i]) as u64, sb),
            Slice::Long(v) => dispatch_b!(|i| v[i] as u64, sb),
            Slice::Code(v) => dispatch_b!(|i| u64::from(v[i]), sb),
        }
        parts
    });
    Partitioned { slots: width, pages, exact: false }
}

// Equal pairs always occupy the same slot and therefore the same pass.
// A global top-k entry must be in its pass's top k. Keep the entire
// originating slot, including ties and collisions, for the normal exact
// reduction and measure replay. Apply OFFSET only after the global merge.
fn bounded_pairs(
    [a, b]: [&Scalar; 2], plan: &Plan, batches: &[Batch], jobs: &[Work], slots: usize, cap: usize,
) -> Partitioned<Tagged> {
    let width = slots / 2;
    let desc = plan.order[0].1;
    let mut retained = vec![vec![Vec::new(); slots]; jobs.len()];
    for start in (0..slots).step_by(width) {
        let mut pass = pair_pages([a, b], batches, jobs, slots, start, width);
        let best = best_counts(plan, batches, &pass, desc, cap, 0);
        let mut keep = vec![false; width];
        for e in best { keep[e.hash as usize & (width - 1)] = true; }
        for (input, output) in pass.pages.iter_mut().zip(&mut retained) {
            for (i, bucket) in input.iter_mut().enumerate() {
                if keep[i] { output[start + i] = std::mem::take(bucket); }
            }
        }
    }
    Partitioned { slots, pages: retained, exact: false }
}

fn can_gather_deferred(store: &Archive, plan: &Plan, deferred: &[usize]) -> bool {
    if store.index.is_none() || deferred.iter().any(|&c| store.columns[c].1) {
        return false;
    }
    for f in &plan.fields {
        if matches!(f, Field::Key(_) | Field::Count) { continue; }
        let Some(input) = f.input() else { continue };
        let mut cols = Vec::new();
        input.inputs(&mut cols);
        if cols.iter().any(|c| deferred.contains(c)) && !matches!(input, Scalar::Number(..)) {
            return false;
        }
    }
    true
}

/// Inline open-addressing table for exact 64-bit packed keys. Stores key,
/// representative row and count in one 16-byte slot to avoid chasing a
/// secondary vector on every probe.
fn exact_groups(parts: &Partitioned<impl Stored>, slot: usize) -> Vec<Entry> {
    let n = parts.len(slot);
    if n == 0 { return Vec::new(); }
    // Start closer to the observed partition size to avoid redistributing
    // a full table. Keep the smaller start for constrained workspaces.
    let workers = parts.slots.min(pool::query_threads(0));
    let limit = if crate::memory::fits_scratch(workers * (1 << 20)) { 65_536 } else { 16_384 };
    let mut cap = n.clamp(128, limit).next_power_of_two();
    let mut table = vec![Entry { hash: 0, row: Row::default(), weight: 0 }; cap];
    let mut mask = cap - 1;
    let mut used = 0usize;
    let mut grow_at = (cap * 5) / 8;
    for e in parts.entries(slot) {
        if used >= grow_at {
            cap *= 2;
            mask = cap - 1;
            grow_at = (cap * 5) / 8;
            let mut next = vec![Entry { hash: 0, row: Row::default(), weight: 0 }; cap];
            for g in table {
                if g.weight != 0 {
                    let mut pos = (g.hash >> 16) as usize & mask;
                    while next[pos].weight != 0 { pos = (pos + 1) & mask; }
                    next[pos] = g;
                }
            }
            table = next;
        }
        let mut pos = (e.hash >> 16) as usize & mask;
        loop {
            let g = &mut table[pos];
            if g.weight == 0 {
                *g = e;
                used += 1;
                break;
            }
            if g.hash == e.hash {
                g.weight += e.weight;
                g.row = g.row.min(e.row);
                break;
            }
            pos = (pos + 1) & mask;
        }
    }
    table.retain(|g| g.weight != 0);
    table
}

/// Select the globally best prefix, breaking count ties in input order.
/// Only final plans drop OFFSET here. The narrow-plan proof needs the whole prefix.
fn best_counts(
    plan: &Plan, batches: &[Batch], parts: &Partitioned<impl Stored>, desc: bool, cap: usize, skip: usize,
) -> Vec<Entry> {
    let cmp = |a: &Entry, b: &Entry| {
        let c = a.weight.cmp(&b.weight);
        (if desc { c.reverse() } else { c }).then(a.row.cmp(&b.row))
    };
    let partial = pool::collect_parallel(parts.slots, |slot| {
        let mut best = if parts.exact {
            exact_groups(parts, slot)
        } else {
            mostly_unique(plan, batches, parts, slot, cap).unwrap_or_else(|| {
                let mut groups = Groups::new(parts.len(slot));
                for e in parts.entries(slot) { groups.insert(e, &plan.keys[..], batches); }
                groups.groups
            })
        };
        if let Some((op, n)) = plan.having { best.retain(|e| compare(op, i64::from(e.weight), n)); }
        take_best(&mut best, cap, cmp);
        // Do not keep the capacity of an entire partition for a short list.
        best.shrink_to_fit();
        best
    });
    let mut best: Vec<_> = partial.into_iter().flatten().collect();
    take_best(&mut best, cap, cmp);
    if skip >= best.len() { return Vec::new(); }
    if skip > 0 {
        best.select_nth_unstable_by(skip, cmp);
        best.drain(..skip);
    }
    best
}

// A large winning group can cover every row. Keep only representatives and
// replay matching entries from their original partitions without copying them.
struct Replay {
    singles: Vec<Entry>,
    lookup: FastHashMap<u64, Vec<Row>>,
    slots: Vec<usize>,
}

impl Replay {
    fn new(best: Vec<Entry>, slots: usize) -> Self {
        let mut lookup: FastHashMap<u64, Vec<Row>> = FastHashMap::default();
        let mut rescan = vec![false; slots];
        for e in best.iter().filter(|e| e.weight > 1) {
            rescan[e.hash as usize & (slots - 1)] = true;
            lookup.entry(e.hash).or_default().push(e.row);
        }
        let singles = best.into_iter().filter(|e| e.weight == 1).collect();
        let slots = (0..slots).filter(|&s| rescan[s]).collect();
        Self { singles, lookup, slots }
    }

    fn entries<'a>(&'a self, plan: &'a Plan, batches: &'a [Batch], parts: &'a Partitioned<impl Stored>)
        -> impl Iterator<Item = Entry> + 'a
    {
        let others = self.slots.iter().flat_map(|&s| parts.entries(s)).filter(|e| {
            self.lookup.get(&e.hash).is_some_and(|candidates| parts.exact || candidates.iter().any(|&row| {
                plan.keys.iter().all(|k| k.at(batches, row) == k.at(batches, e.row))
            }))
        });
        self.singles.iter().copied().chain(others)
    }
}

/// Rank by COUNT, then read only the measures contributing to this page.
pub(super) fn counts<'a>(
    store: &mut Archive, plan: &Plan, batches: &'a mut [Batch], parts: &Partitioned<impl Stored>,
    deferred: &[usize], sizes: &[bool],
) -> Result<Option<Vec<Winner<'a>>>> {
    let cap = plan.skip.saturating_add(plan.take);
    let &[(idx, desc)] = plan.order.as_slice() else { return Ok(None) };
    if plan.fields[idx] != Field::Count || !(1..=16_384).contains(&cap) { return Ok(None); }
    let best = best_counts(plan, batches, parts, desc, cap, plan.skip);
    let n = best.len();
    if just_counts(plan) || n == 0 {
        return Ok(Some(reduce(plan, batches, best.into_iter(), n, parts.exact)));
    }
    let rows = best.iter().map(|e| e.weight as usize).sum::<usize>();
    let replay = Replay::new(best, parts.slots);
    if !deferred.is_empty() {
        if rows <= 32 && can_gather_deferred(store, plan, deferred) {
            let mut requests = Vec::with_capacity(rows * deferred.len());
            for e in replay.entries(plan, batches, parts) {
                for &c in deferred {
                    if batches[e.row.part()].pages[c].is_none() {
                        requests.push((e.row, c));
                    }
                }
            }
            let fetched = pool::collect_parallel(requests.len(), |i| {
                let (row, c) = requests[i];
                match store.gather(row, c)? {
                    SqlValue::BigInt(v) => Ok(((row, c), v)),
                    _ => Err("expected numeric gathered measure".into()),
                }
            }).into_iter().collect::<Result<Vec<_>>>()?;
            let gathered: FastHashMap<(Row, usize), i64> = fetched.into_iter().collect();
            let values = super::reduce_with(plan, batches, replay.entries(plan, batches, parts), n, parts.exact, |input, row| {
                if let Scalar::Number(c, delta) = *input && batches[row.part()].pages[c].is_none() {
                    Cell::Number(i128::from(gathered[&(row, c)]) + i128::from(delta))
                } else {
                    input.at(batches, row)
                }
            });
            return Ok(Some(values));
        }
        let mut seen = vec![false; batches.len()];
        let mut needed = Vec::new();
        for e in replay.entries(plan, batches, parts) {
            let p = e.row.part();
            if !seen[p] {
                seen[p] = true;
                needed.push(p);
                if needed.len() == batches.len() { break; }
            }
        }
        needed.sort_unstable();
        for &c in deferred {
            if sizes[c] { store.fetch_view(batches, &[c], &needed, true)?; }
        }
        store.fetch(batches, deferred, &needed)?;
    }
    Ok(Some(reduce(plan, batches, replay.entries(plan, batches, parts), n, parts.exact)))
}

fn packed_width(rows: usize) -> usize {
    rows.div_ceil(20).clamp(131_072, 4_194_304).next_power_of_two()
}

// A component can be frequent while each combination is rare. For
// wider packed keys count buckets of the complete tuple instead. A byte
// per bucket bounds the working set. Every saturated bucket must survive
// the cutoff, so an omitted bucket's byte is always its exact row count.
fn packed_candidates(packed: &Packed<'_>, batches: &[Batch], jobs: &[Work], n: usize) -> Option<(Vec<Work>, u32)> {
    let width = packed_width(n);
    let threads = pool::query_threads(0).min(jobs.len()).min((64 << 20) / width);
    let bytes = width.saturating_mul(threads);
    if !crate::memory::fits_scratch(bytes) { return None; }
    let shift = 64 - width.ilog2();
    let bucket = |key: u64| (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> shift) as usize;
    let partial = pool::collect_parallel(threads, |t| {
        let mut counts = vec![0u8; width];
        for job in jobs[t..].iter().step_by(threads) {
            packed.visit(batches, job, |_, key| {
                let count = &mut counts[bucket(key)];
                *count = count.saturating_add(1);
            });
        }
        counts
    });
    let mut iter = partial.into_iter();
    let mut counts = iter.next()?;
    for page in iter {
        for (a, &b) in counts.iter_mut().zip(&page) { *a = a.saturating_add(b); }
    }

    let mut histogram = [0usize; 256];
    for &count in &counts { histogram[count as usize] += 1; }
    let mut keep = 0;
    let cutoff = (2..=255).rev().find(|&i| {
        keep += histogram[i];
        keep >= width / 256
    })? as u8;
    let selected = pool::collect_parallel(jobs.len(), |i| {
        let job = &jobs[i];
        let mut rows = Vec::with_capacity(job.range.len() / 64);
        packed.visit(batches, job, |row, key| {
            if counts[bucket(key)] >= cutoff { rows.push(row.offset() as u32); }
        });
        Work { part: job.part, range: 0..rows.len(), rows: Some(std::sync::Arc::new(rows)) }
    });
    Some((selected, u32::from(cutoff - 1)))
}

fn component_candidates(ids: &super::Codes, jobs: &[Work], n: usize, k: usize, by_distinct: bool) -> Option<(Vec<Work>, u32)> {
    let width = (n / 64).clamp(65_536, 1_048_576).next_power_of_two();
    let keep = if by_distinct { (k * 8).max(64) } else { width / 128 };
    let (order, threshold) = dense::candidates(ids, jobs, width, keep, k)?;
    let mut allowed = vec![false; width];
    for i in order { allowed[i] = true; }
    let subset = pool::collect_parallel(jobs.len(), |i| {
        let j = &jobs[i];
        let page = &ids.ids[j.part];
        let mut rows = Vec::with_capacity(j.range.len() / 64);
        j.visit_matches(page, |code| allowed[code as usize & (width - 1)], |row, _| {
            rows.push(row.offset() as u32);
        });
        Work { part: j.part, range: 0..rows.len(), rows: Some(std::sync::Arc::new(rows)) }
    });
    Some((subset, threshold))
}

/// Reduce the rows retained for later measure replay. Every tuple hashes
/// to a single component bucket. If the kth exact count is strictly above
/// the largest omitted bucket, no winner or boundary tie can be missing.
/// Keep individual rows so sums and averages see every contributing value.
pub(super) fn replay_candidates(
    keys: &[Scalar], plan: &Plan, batches: &[Batch], jobs: &[Work],
) -> Option<Partitioned> {
    let &[(index, true)] = plan.order.as_slice() else { return None; };
    let k = plan.skip.saturating_add(plan.take);
    if keys.len() < 2 || plan.fields[index] != Field::Count || plan.having.is_some()
        || !(1..=64).contains(&k) || !keys.iter().all(|x| matches!(x, Scalar::Code(..) | Scalar::Number(..)))
    {
        return None;
    }
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    if n < 1_000_000 { return None; }
    let (subset, threshold) = match keys.iter().filter_map(|key| codes(key, batches)).max_by_key(|c| c.len) {
        Some(ids) if ids.len >= 65_536 => component_candidates(ids, jobs, n, k, false)?,
        None if keys.len() == 2 => {
            // A raw pair may fit exactly in a single word. Its full
            // histogram obeys the same upper bound as a component.
            let packed = Packed::build(keys, batches)?;
            if packed.1 < 16 { return None; }
            packed_candidates(&packed, batches, jobs, n)?
        }
        _ => return None,
    };
    if subset.iter().map(|j| j.range.len()).sum::<usize>() > n / 2 { return None; }
    let parts = partition(keys, batches, &subset, None, false);
    let best = best_counts(plan, batches, &parts, true, k, 0);
    (best.len() == k && best.iter().all(|e| e.weight > threshold)).then_some(parts)
}

/// Neither the frequency of a compound key nor the distinct count in a
/// group can exceed the frequency of a component. Rank only promising
/// buckets, but fall back if any omitted bucket could tie the last winner.
pub(super) fn narrow<'a>(keys: &[Scalar], plan: &Plan, batches: &'a [Batch], jobs: &[Work]) -> Option<Vec<Winner<'a>>> {
    let &[(index, true)] = plan.order.as_slice() else { return None };
    let k = plan.skip.saturating_add(plan.take);
    let by_distinct = matches!(plan.fields[index], Field::Distinct(_)) && keys.len() == 1;
    let by_frequency = keys.len() >= 2 && plan.fields[index] == Field::Count && just_counts(plan);
    if !(by_frequency || by_distinct) || plan.having.is_some() || !(1..=64).contains(&k) {
        return None;
    }
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    let ids = keys.iter().filter_map(|key| codes(key, batches)).max_by_key(|c| c.len)?;
    if n < 1_000_000 || ids.len < 65_536 { return None; }
    let verify = |(subset, threshold): (Vec<Work>, u32)| {
        if subset.iter().map(|j| j.range.len()).sum::<usize>() > n / 2 { return None; }
        let parts = partition(keys, batches, &subset, None, by_frequency);
        let best = if by_distinct {
            let winners = pool::collect_parallel(parts.slots, |slot| {
                reduce(plan, batches, parts.entries(slot), parts.len(slot), parts.exact)
            });
            let mut best: Vec<_> = winners.into_iter().flatten().collect();
            take_best(&mut best, k, |a, b| {
                b.values[index].compare(a.values[index]).then(a.row.cmp(&b.row))
            });
            best
        } else {
            let entries = best_counts(plan, batches, &parts, true, k, 0);
            reduce(plan, batches, entries.into_iter(), k, parts.exact)
        };
        (best.len() == k && best.iter().all(|row| {
            matches!(row.values[index], Metric::Cell(Cell::Number(n)) if n > i128::from(threshold))
        })).then_some(best)
    };
    if by_frequency && keys.len() >= 3 && let Some(packed) = Packed::build(keys, batches) {
        // Once the full-key histogram exceeds a MiB per worker, first
        // try the cheaper single-column scan. Highly skewed groups can
        // already be proved there. Inconclusive bounds never drop ties.
        if packed_width(n) > 1 << 20
            && let Some(best) = component_candidates(ids, jobs, n, k, false).and_then(verify)
        {
            return Some(best);
        }
        packed_candidates(&packed, batches, jobs, n).and_then(verify)
    } else {
        component_candidates(ids, jobs, n, k, by_distinct).and_then(verify)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{Codes, DomainCoverage};
    use std::sync::Arc;

    #[test]
    fn packed_cutoff_keeps_saturated_buckets_and_all_occurrences_of_possible_winners() {
        let values: Vec<u32> = (0..32_768).map(|i| if i < 800 { 0 } else { i / 4 }).collect();
        let codes = Codes { ids: vec![values], len: 8192, empty: None, coverage: DomainCoverage::DenseByConstruction };
        let packed = Packed(vec![(Piece::Code(&codes), 0), (Piece::Code(&codes), 13)], 26);
        let rows: Vec<u32> = (16_384..32_768).step_by(2).collect();
        let jobs = [
            Work { part: 0, range: 0..16_384, rows: None },
            Work { part: 0, range: 0..rows.len(), rows: Some(Arc::new(rows)) },
        ];
        let count = |jobs: &[Work]| {
            let mut bins = vec![0u32; codes.len];
            for row in jobs.iter().flat_map(Work::iter) { bins[codes.ids[0][row.offset()] as usize] += 1; }
            bins
        };
        let (subset, threshold) = packed_candidates(&packed, &[], &jobs, 24_576).unwrap();
        let all = count(&jobs);
        let kept = count(&subset);
        assert_eq!(kept[0], 800);
        assert!(kept.iter().skip(200).any(|&n| n == 0));
        for (n, got) in all.into_iter().zip(kept) {
            assert!(n == got || (n <= threshold && got == 0));
        }
    }
}
