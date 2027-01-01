//! Bounded ordered projections. Read promising blocks first. Stop only
//! when the best possible remaining key cannot improve the result.
use super::{Archive, Batch, Field, Plan, Result, Row, Scalar, Test, compare, row_order, take_best};
use crate::{pool, sql::archive::{BLOCK_ROWS, Numbers}};
use memchr::memmem::Finder;
use std::{cmp::Reverse, collections::BinaryHeap};

/// Start with the partitions whose leading order key could rank first.
/// After each wave the kth row proves which partitions can be discarded.
/// Keep equal bounds for secondary keys and for approximate text prefixes.
fn partitions(store: &mut Archive, plan: &Plan, batches: &mut [Batch], clustered: bool) -> Result<Option<Vec<Row>>> {
    let Some(&(field, desc)) = plan.order.first() else { return Ok(None); };
    let cap = plan.skip.saturating_add(plan.take);
    if batches.len() < 2 || !(1..=4096).contains(&cap) { return Ok(None); }
    let (c, text) = match plan.fields[field] {
        Field::Key(Scalar::Number(c, _)) => (c, false),
        Field::Key(Scalar::Text(c)) if plan.filters.iter().any(|(col, t)|
            c == *col && matches!(t, Test::Text(value, true) if value.is_empty())) => (c, true),
        _ => return Ok(None),
    };
    // A numeric sort normally reads its leading key first. Use the bounds
    // obtained from that read before opening large substring inputs.
    if !text && store.index.is_none() && store.statistics.is_none() && !store.ranges.contains_key(&c)
        && plan.filters.iter().any(|(_, t)| matches!(t, Test::Contains(..)))
        && store.rows.iter().sum::<usize>() > BLOCK_ROWS
    {
        let parts: Vec<_> = (0..batches.len()).collect();
        store.fetch(batches, &[c], &parts)?;
    }
    let Some(ranges) = store.column_ranges(c) else { return Ok(None); };
    let order = |v: i64| if desc { !v } else { v };
    let mut candidates: Vec<_> = ranges.iter().enumerate()
        .filter(|(_, (lo, hi))| lo <= hi)
        .map(|(p, &(lo, hi))| (order(if desc { hi } else { lo }), p)).collect();
    candidates.sort_unstable();
    let mut remaining = candidates.as_slice();
    let mut batch = if clustered { 1 } else { pool::query_threads(0).max(1) };
    let mut best = Vec::new();
    while !remaining.is_empty() {
        let (wave, rest) = remaining.split_at(batch.min(remaining.len()));
        let parts: Vec<_> = wave.iter().map(|&(_, p)| p).collect();
        // Retain the block-level priority queue for short ordered seeks.
        // A substring scan instead uses the dictionary's block filter.
        let ranked = if plan.filters.iter().any(|(_, t)| matches!(t, Test::Contains(..))) {
            None
        } else {
            subset(store, plan, batches, &parts)?
        };
        if let Some(ranked) = ranked {
            best.extend(ranked);
        } else {
            let jobs = super::prepare(store, plan, batches, parts, vec![None; batches.len()])?.jobs;
            best.extend(super::best_rows(plan, batches, &jobs));
        }
        let cmp = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
        take_best(&mut best, cap, cmp);
        best.sort_unstable_by(cmp);
        remaining = rest;
        if best.len() == cap {
            let worst = best[cap - 1];
            let page = batches[worst.part()].page(c);
            let key = order(if text {
                crate::sql::archive::index::text_prefix(page.string(worst.offset()))
            } else {
                page.values.get(worst.offset())
            });
            let n = remaining.partition_point(|&(bound, p)| {
                bound < key || (bound == key && (text || plan.order.len() > 1 || Row::new(p, 0) < worst))
            });
            remaining = &remaining[..n];
        }
        batch *= 2;
    }
    Ok(Some(best))
}

fn matches(batch: &Batch, i: usize, filters: &[(usize, Test)], finders: &[Option<Finder<'_>>]) -> bool {
    filters.iter().zip(finders).all(|((c, test), finder)| {
        let page = batch.page(*c);
        match test {
            Test::Compare(op, x) => compare(*op, page.values.get(i), *x),
            Test::In(values, neg) => values.contains(&page.values.get(i)) != *neg,
            Test::Text(s, neg) => (page.string(i) == s) != *neg,
            Test::Contains(_, neg) => finder.as_ref().unwrap().find(page.string(i)).is_some() != *neg,
        }
    })
}

pub(super) fn top(store: &mut Archive, plan: &Plan, batches: &mut [Batch]) -> Result<Option<Vec<Row>>> {
    // When numeric partitions are already separated in time or value,
    // one end partition often supplies the whole filtered page. Avoid
    // point probes first. If the filter is selective, partitions() expands
    // the search and still checks the exact boundary after each wave.
    let clustered = if let Some(&(field, _)) = plan.order.first()
        && let Field::Key(Scalar::Number(c, _)) = plan.fields[field]
        && store.rows.len() > 1 && plan.skip.saturating_add(plan.take) <= 128
        && !plan.filters.is_empty()
        && plan.filters.iter().all(|(_, t)| matches!(t, Test::Compare(..) | Test::In(..)))
        && let Some(bounds) = store.column_ranges(c)
    {
        bounds.windows(2).all(|w| w[0].1 < w[1].0) || bounds.windows(2).all(|w| w[0].0 > w[1].1)
    } else {
        false
    };
    if !clustered && let Some(rows) = seek(store, plan)? { return Ok(Some(rows)); }
    if let Some(rows) = partitions(store, plan, batches, clustered)? { return Ok(Some(rows)); }
    let parts: Vec<_> = (0..batches.len()).collect();
    subset(store, plan, batches, &parts)
}

// A strictly sorted dictionary gives exact order within this partition.
// Only its best k rows can win globally. Read the actual spellings for
// their cross-partition comparisons, preserving original row-order ties.
fn sorted_text(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], parts: &[usize], col: usize, desc: bool, cap: usize,
) -> Result<Vec<Row>> {
    let nonempty = !plan.filters.is_empty();
    store.fetch_view(batches, &[col], parts, true)?;
    let partial = pool::collect_parallel(parts.len(), |i| {
        let p = parts[i];
        let page = batches[p].page(col);
        let dict = page.text.as_ref().unwrap();
        let first = u32::from(nonempty && dict.offsets[1] == 0);
        let last = (dict.len() - 1) as u32;
        let mut best = Vec::with_capacity(cap * 2);
        // Both directions map eligible IDs into [0, len - first).
        // Excluded empty values rank outside it. A later equal ID
        // loses the row-order tie, so the same test covers both cases.
        let mut cutoff = dict.len() as u32 - first;
        let rank = |id: u32| if desc { last - id } else { id.wrapping_sub(first) };
        macro_rules! scan {
            ($v:expr) => {
                for (block, ids) in $v.chunks(64).enumerate() {
                    if cutoff == 0 { break; }
                    // Whole blocks often lie beyond the current page.
                    // Reduce the ranks first to skip their row-wise checks.
                    if ids.iter().fold(u32::MAX, |lo, &id| lo.min(rank(id as u32))) >= cutoff { continue; }
                    for (j, &id) in ids.iter().enumerate() {
                        let key = rank(id as u32);
                        if key >= cutoff { continue; }
                        best.push((key, Row::new(p, (block * 64 + j) as u32)));
                        if best.len() == 2 * cap {
                            cutoff = best.select_nth_unstable(cap - 1).1.0;
                            best.truncate(cap);
                        }
                    }
                }
            };
        }
        match &page.values {
            Numbers::Byte(v) => scan!(v),
            Numbers::Short(v) => scan!(v),
            Numbers::Int(v) => scan!(v),
            Numbers::Long(v) => scan!(v),
        }
        best.sort_unstable();
        best.truncate(cap);
        let projection = if best.is_empty() || dict.bytes.is_some() {
            None
        } else {
            let mut ids: Vec<_> = best.iter().map(|&(rank, _)| {
                (if desc { last - rank } else { rank + first }) as usize
            }).collect();
            if desc { ids.reverse(); }
            ids.dedup();
            Some(store.project_dictionary(p, col, page, &ids)?)
        };
        Ok::<_, String>((best, projection))
    });
    let mut best = Vec::new();
    for (&p, result) in parts.iter().zip(partial) {
        let (rows, projection) = result?;
        if let Some(page) = projection { batches[p].pages[col] = Some(std::sync::Arc::new(page)); }
        best.extend(rows.into_iter().map(|(_, row)| row));
    }
    let cmp = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
    take_best(&mut best, cap, cmp);
    best.sort_unstable_by(cmp);
    Ok(best)
}

fn subset(store: &mut Archive, plan: &Plan, batches: &mut [Batch], parts: &[usize]) -> Result<Option<Vec<Row>>> {
    let Some(&(field, desc)) = plan.order.first() else { return Ok(None) };
    let cap = plan.skip.saturating_add(plan.take);
    if !(1..=4096).contains(&cap) || store.rows.iter().sum::<usize>() <= BLOCK_ROWS {
        return Ok(None);
    }
    let c = match plan.fields[field] {
        Field::Key(Scalar::Text(c)) if plan.order.len() == 1 && cap <= 256
            && plan.filters.iter().all(|(i, t)| *i == c && matches!(t, Test::Text(..))) =>
        {
            if store.index.as_ref().is_some_and(|i| i.columns[c] & crate::sql::archive::index::SORTED_TEXT != 0)
                && plan.filters.iter().all(|(_, t)| matches!(t, Test::Text(s, true) if s.is_empty()))
            {
                return sorted_text(store, plan, batches, parts, c, desc, cap).map(Some);
            }
            store.fetch(batches, &[c], parts)?;
            return Ok(text(store, plan, batches, parts, c, desc, cap));
        }
        Field::Key(Scalar::Number(c, _)) => c,
        _ => return Ok(None),
    };
    store.fetch(batches, &[c], parts)?;
    // Complementing signed values reverses their order without negating
    // i64::MIN. A constant offset on the primary key cannot change the order.
    let order = |v: i64| if desc { !v } else { v };
    let mut starts = Vec::with_capacity(parts.iter().map(|&p| batches[p].len.div_ceil(BLOCK_ROWS)).sum());
    for &p in parts {
        let page = batches[p].page(c);
        let ranges = if page.blocks.is_empty() { page.bounds.as_slice() } else { &page.blocks };
        for (i, &(min, max)) in ranges.iter().enumerate() {
            let bound = order(if desc { max } else { min });
            starts.push(Reverse((bound, Row::new(p, (i * BLOCK_ROWS) as u32))));
        }
    }
    let mut queue = BinaryHeap::from(starts);
    let mut inputs: Vec<_> = plan.filters.iter().map(|(c, _)| *c).collect();
    for &(i, _) in &plan.order { plan.fields[i].input().unwrap().inputs(&mut inputs); }
    inputs.sort_unstable();
    inputs.dedup();
    let mut opened = vec![false; batches.len()];
    let finders: Vec<_> = plan.filters.iter().map(|(_, test)| {
        if let Test::Contains(needle, _) = test { Some(Finder::new(needle)) } else { None }
    }).collect();
    let mut best = Vec::with_capacity(cap * 2);
    let mut cutoff = None;
    // Many tied or overlapping ranges can defeat pruning. Fall back to
    // parallel filtering before the serial walk becomes a full scan.
    let budget = (queue.len() / 16).max(32);
    let mut visited = 0;
    while let Some(Reverse((bound, start))) = queue.pop() {
        if let Some((limit, worst)) = cutoff
            && (bound > limit || (bound == limit && plan.order.len() == 1 && start >= worst))
        {
            break;
        }
        if visited == budget { return Ok(None); }
        visited += 1;
        let p = start.part();
        if !opened[p] {
            store.fetch(batches, &inputs, &[p])?;
            opened[p] = true;
        }
        let b = &batches[p];
        let primary = &b.page(c).values;
        let cmp = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
        for i in start.offset()..(start.offset() + BLOCK_ROWS).min(b.len) {
            let row = Row::new(p, i as u32);
            if let Some((limit, worst)) = cutoff {
                let v = order(primary.get(i));
                if v > limit || (v == limit && !cmp(&row, &worst).is_lt()) { continue; }
            }
            if !matches(b, i, &plan.filters, &finders) { continue; }
            best.push(row);
            if best.len() == 2 * cap || (cutoff.is_none() && best.len() == cap) {
                let worst = *best.select_nth_unstable_by(cap - 1, cmp).1;
                best.truncate(cap);
                let key = batches[worst.part()].page(c).values.get(worst.offset());
                cutoff = Some((order(key), worst));
            }
        }
    }
    let cmp = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
    take_best(&mut best, cap, cmp);
    best.sort_unstable_by(cmp);
    Ok(Some(best))
}

/// Rank eligible dictionary values first. The kth such value is a safe
/// cutoff if it yields k actual rows. Collect all boundary ties by code
/// and compare their row positions, even for duplicate dictionary values.
fn text(
    store: &mut Archive, plan: &Plan, batches: &[Batch], parts: &[usize], col: usize, desc: bool, cap: usize,
) -> Option<Vec<Row>> {
    use crate::sql::archive::index::text_prefix;
    let keep = |bytes: &[u8]| plan.filters.iter().all(|(_, test)| {
        let Test::Text(value, neg) = test else { unreachable!() };
        (bytes == value) != *neg
    });
    let cmp = |a: &&[u8], b: &&[u8]| if desc { b.cmp(a) } else { a.cmp(b) };
    // One extra entry distinguishes a complete set of candidate IDs
    // from a cutoff that may have excluded duplicate spellings.
    let limit = cap + 1;
    let by_value = |a: &(usize, &[u8]), b: &(usize, &[u8])| cmp(&a.1, &b.1);
    let partial = pool::collect_parallel(parts.len(), |part| {
        let p = parts[part];
        let dict = batches[p].page(col).text.as_ref().unwrap();
        let mut candidates = Vec::with_capacity(limit * 2);
        let mut worst = None;
        let mut bounds = (i64::MAX, i64::MIN);
        for id in 0..dict.len() {
            let s = dict.get(id);
            // Bound all nonempty spellings before applying any filters.
            // Compare full strings on a prefix tie, including embedded zeros.
            let key = text_prefix(s);
            if !s.is_empty() {
                bounds.0 = bounds.0.min(key);
                bounds.1 = bounds.1.max(key);
            }
            if worst.is_some_and(|w| if desc { (key, s) <= w } else { (key, s) >= w }) { continue; }
            if !keep(s) { continue; }
            candidates.push((id, s));
            if candidates.len() == limit * 2 {
                let w = candidates.select_nth_unstable_by(limit - 1, by_value).1.1;
                worst = Some((text_prefix(w), w));
                candidates.truncate(limit);
            }
        }
        take_best(&mut candidates, limit, by_value);
        (candidates, bounds)
    });
    store.remember_ranges(col, parts, partial.iter().map(|p| p.1));
    let mut all: Vec<_> = partial.iter().flat_map(|p| &p.0).map(|&(_, s)| s).collect();
    if all.is_empty() { return Some(Vec::new()); }
    let k = cap.min(all.len()) - 1;
    let cutoff = *all.select_nth_unstable_by(k, cmp).1;
    let better = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
    let winners = pool::collect_parallel(parts.len(), |part| {
        let candidates = &partial[part].0;
        let eligible = |s: &&[u8]| !cmp(s, &cutoff).is_gt();
        let hits = candidates.iter().filter(|(_, s)| eligible(s)).count();
        if hits == 0 { return Vec::new(); }
        let p = parts[part];
        let page = batches[p].page(col);
        let dict = page.text.as_ref().unwrap();
        let mut flags = vec![false; dict.len()];
        if hits == limit {
            // A spelling tied at the boundary could occur under more
            // than one ID. Recheck all IDs to preserve source-row order.
            for (id, marked) in flags.iter_mut().enumerate() {
                let s = dict.get(id);
                *marked = eligible(&s) && keep(s);
            }
        } else {
            for &(id, s) in candidates {
                if eligible(&s) { flags[id] = true; }
            }
        }
        let mut best = Vec::with_capacity(cap * 2);
        let mut worst = None;
        let mut push = |i: usize| {
            let row = Row::new(p, i as u32);
            if worst.is_some_and(|w| !better(&row, &w).is_lt()) { return; }
            best.push(row);
            if best.len() == cap * 2 {
                worst = Some(*best.select_nth_unstable_by(cap - 1, better).1);
                best.truncate(cap);
            }
        };
        macro_rules! gather {
            ($xs:expr) => {
                for (i, &code) in $xs.iter().enumerate() {
                    if flags[code as usize] { push(i); }
                }
            };
        }
        match &page.values {
            Numbers::Byte(v) => gather!(v),
            Numbers::Short(v) => gather!(v),
            Numbers::Int(v) => gather!(v),
            Numbers::Long(v) => gather!(v),
        }
        take_best(&mut best, cap, better);
        best
    });
    let mut best: Vec<_> = winners.into_iter().flatten().collect();
    // Unused dictionary entries are legal. They can make the initial
    // cutoff too tight, in which case use the ordinary scan.
    if best.len() < cap && all.len() >= cap { return None; }
    take_best(&mut best, cap, better);
    best.sort_unstable_by(better);
    Some(best)
}

/// For a small ordered projection, probe the blocks with the best possible
/// order keys. Exclude the whole boundary tie. If fewer than k rows survive,
/// let the partition scan decide instead of guessing where the page ends.
fn seek(store: &Archive, plan: &Plan) -> Result<Option<Vec<Row>>> {
    use crate::sql::archive::index::{BLOCKS, frames};
    let Some(index) = &store.index else { return Ok(None); };
    let Some(&(key, desc)) = plan.order.first() else { return Ok(None); };
    let Field::Key(Scalar::Number(c, _)) = plan.fields[key] else { return Ok(None); };
    let cap = plan.skip.saturating_add(plan.take);
    if index.columns[c] & BLOCKS == 0 || !(1..=128).contains(&cap)
        || plan.filters.iter().any(|(_, t)| matches!(t, Test::Contains(..)))
        || plan.order.iter().any(|&(i, _)| !matches!(plan.fields[i], Field::Key(Scalar::Number(..) | Scalar::Text(_))))
    {
        return Ok(None);
    }
    let count: usize = store.rows.iter().map(|n| n.div_ceil(BLOCK_ROWS)).sum();
    const PROBES: usize = 128;
    if count <= PROBES { return Ok(None); }
    let file = std::fs::read(store.root.join("scan").join(format!("{c}.bounds"))).map_err(|e| e.to_string())?;
    let (size, n, frames) = frames(&file, b"LOW1", c, 1).map_err(|e| e.to_string())?;
    if size as usize != BLOCK_ROWS || n as usize != count { return Err("invalid block directory".into()); }
    let raw = zstd::bulk::decompress(frames[0], count * 16).map_err(|e| e.to_string())?;
    if raw.len() != count * 16 { return Err("truncated block bounds".into()); }
    let key = |v: i64| if desc { !v } else { v };
    let mut ranges = raw.as_chunks::<16>().0.iter();
    let mut blocks = Vec::with_capacity(count);
    for (p, &len) in store.rows.iter().enumerate() {
        for i in (0..len).step_by(BLOCK_ROWS) {
            let pair = ranges.next().unwrap();
            let bound = if desc { &pair[8..] } else { &pair[..8] };
            blocks.push((key(i64::from_le_bytes(bound.try_into().unwrap())), Row::new(p, i as u32)));
        }
    }
    let cutoff = blocks.select_nth_unstable(PROBES).1.0;
    blocks.truncate(PROBES);
    blocks.retain(|&(v, _)| v < cutoff);
    if blocks.is_empty() { return Ok(None); }
    // For a short page, try a smaller prefix first. A strict bound
    // excludes all blocks tied with the boundary. If a filter removes
    // too many rows, retry with the full probe budget.
    let early = (cap * 4).max(32);
    if store.rows.len() > 1 && early < blocks.len() {
        let first_bound = blocks.select_nth_unstable(early).1.0;
        let first = &mut blocks[..early];
        first.sort_unstable();
        let n = first.partition_point(|&(v, _)| v < first_bound);
        if n >= early / 2
            && let Some(rows) = probe(store, plan, c, desc, cap, &first[..n], first_bound)?
        {
            return Ok(Some(rows));
        }
    }
    probe(store, plan, c, desc, cap, &blocks, cutoff)
}

fn probe(
    store: &Archive, plan: &Plan, c: usize, desc: bool, cap: usize, blocks: &[(i64, Row)], cutoff: i64,
) -> Result<Option<Vec<Row>>> {
    use crate::sql::SqlValue;
    let key = |v: i64| if desc { !v } else { v };
    let mut candidates = Vec::new();
    let probes = pool::collect_parallel(blocks.len(), |i| {
        let start = blocks[i].1;
        let Some(values) = store.leading_block(start, c)? else { return Ok::<_, String>(None); };
        let hits = values.iter().enumerate().filter_map(|(j, &v)| {
            let k = key(v);
            (k < cutoff).then(|| (k, Row::new(start.part(), (start.offset() + j) as u32)))
        }).collect::<Vec<_>>();
        Ok(Some(hits))
    });
    for probe in probes {
        let Some(rows) = probe? else { return Ok(None); };
        candidates.extend(rows);
    }
    // A broad tie or a predicate with very low selectivity is cheaper to
    // resolve by scanning than by thousands of random payload lookups.
    if candidates.len() < cap { return Ok(None); }
    if candidates.len() > 512 {
        let bound = candidates.select_nth_unstable(512).1.0;
        candidates.truncate(512);
        candidates.retain(|&(v, _)| v < bound);
        if candidates.len() < cap { return Ok(None); }
    }
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Tie { Number(i64), Text(String) }
    let checked = pool::collect_parallel(candidates.len(), |i| {
        let (k, row) = candidates[i];
        for (col, test) in &plan.filters {
            if let Test::Text(s, neg) = test && s.is_empty()
                && let Some(empty) = store.empty_at(row, *col)?
            {
                if empty == *neg { return Ok::<_, String>(None); }
                continue;
            }
            let pass = match (store.gather(row, *col)?, test) {
                (SqlValue::BigInt(x), Test::Compare(op, v)) => compare(*op, x, *v),
                (SqlValue::BigInt(x), Test::In(list, neg)) => list.contains(&x) != *neg,
                (SqlValue::Varchar(s), Test::Text(t, neg)) => (s.as_bytes() == t) != *neg,
                _ => unreachable!("bound predicate types"),
            };
            if !pass { return Ok::<_, String>(None); }
        }
        Ok(Some((k, row)))
    });
    let mut hits = checked.into_iter().collect::<Result<Vec<_>>>()?.into_iter().flatten().collect::<Vec<_>>();
    if hits.len() < cap { return Ok(None); }
    hits.sort_unstable();
    if plan.order.len() == 1 {
        return Ok(Some(hits.into_iter().take(cap).map(|(_, row)| row).collect()));
    }
    // Secondary keys can matter only for equal primary values. Include
    // every row tied with the last requested one before fetching them.
    let last = hits[cap - 1].0;
    hits.truncate(hits.partition_point(|&(v, _)| v <= last));
    let ranked = pool::collect_parallel(hits.len(), |i| {
        let (k, row) = hits[i];
        let mut ties = Vec::new();
        if (i == 0 || hits[i - 1].0 != k) && (i + 1 == hits.len() || hits[i + 1].0 != k) {
            return Ok::<_, String>((k, ties, row));
        }
        for &(j, _) in &plan.order[1..] {
            let Field::Key(Scalar::Number(col, _) | Scalar::Text(col)) = plan.fields[j] else { unreachable!() };
            ties.push(match store.gather(row, col)? {
                SqlValue::BigInt(v) => Tie::Number(v),
                SqlValue::Varchar(v) => Tie::Text(v),
                _ => unreachable!("bound order key"),
            });
        }
        Ok((k, ties, row))
    });
    let mut hits = ranked.into_iter().collect::<Result<Vec<_>>>()?;
    hits.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            for ((x, y), &(_, rev)) in a.1.iter().zip(&b.1).zip(&plan.order[1..]) {
                let order = x.cmp(y);
                if !order.is_eq() { return if rev { order.reverse() } else { order }; }
            }
            a.2.cmp(&b.2)
        })
    });
    Ok(Some(hits.into_iter().take(cap).map(|(_, _, row)| row).collect()))
}
