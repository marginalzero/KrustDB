//! Delay gathering payloads for small pages of a pure filtered projection.
//! Keep the original ordinal until the final gather, including on sort ties.
use super::{QueryPlan, fused::Pred};
use crate::{Column, Table, memory, ops, pool};
use std::{cmp::Ordering, ops::Range};

const MAX_CANDIDATES: usize = 4096;

/// Keep at most 2k indices. Once k candidates are known, a row worse than
/// the cutoff cannot be in the global page, even while a batch is pending.
fn best(
    input: impl Iterator<Item = usize>,
    k: usize,
    compare: impl Fn(&usize, &usize) -> Ordering,
) -> Vec<usize> {
    let mut rows = Vec::with_capacity(2 * k);
    let mut cutoff = None;
    for i in input {
        if cutoff.is_some_and(|worst| !compare(&i, &worst).is_lt()) {
            continue;
        }
        rows.push(i);
        if rows.len() == 2 * k {
            cutoff = Some(*rows.select_nth_unstable_by(k - 1, &compare).1);
            rows.truncate(k);
        }
    }
    if rows.len() > k {
        rows.select_nth_unstable_by(k - 1, compare);
        rows.truncate(k);
    }
    rows
}

fn ordered(
    key: &Column,
    desc: bool,
    tail: bool,
    range: Range<usize>,
    k: usize,
    matches: impl Fn(usize) -> bool + Sync,
    threads: usize,
) -> Option<Vec<usize>> {
    let run = |order: &(dyn Fn(usize, usize) -> Ordering + Sync)| {
        let compare = |&i: &usize, &j: &usize| {
            let cmp = order(i, j);
            let cmp = if desc { cmp.reverse() } else { cmp };
            let stable = cmp.then(i.cmp(&j));
            if tail { stable.reverse() } else { stable }
        };
        let parts = pool::map_chunks(range.len(), 64, 65_536, threads, |r| {
            let rows = range.start + r.start..range.start + r.end;
            best(rows.filter(|&i| matches(i)), k, compare)
        });
        let mut rows = best(parts.into_iter().flatten(), k, compare);
        rows.sort_unstable_by(compare);
        if tail {
            rows.reverse();
        }
        rows
    };
    use Column as C;
    Some(match key {
        C::Longs(v) | C::Timespans(v) | C::Timestamps(v) => run(&|a, b| v[a].cmp(&v[b])),
        C::Ints(v) | C::Dates(v) | C::Months(v) | C::Minutes(v) | C::Seconds(v) | C::Times(v) => {
            run(&|a, b| v[a].cmp(&v[b]))
        }
        C::Floats(v) | C::Datetimes(v) => run(&|a, b| ops::num::float_order_exact(v[a], v[b])),
        C::Symbols(v) => run(&|a, b| v[a].cmp(&v[b])),
        C::Enums(domain, ords) if !domain.uses_ordinals() => {
            run(&|a, b| domain.resolve(ords[a]).cmp(&domain.resolve(ords[b])))
        }
        _ => return None,
    })
}

pub(super) fn positions(
    plan: &QueryPlan,
    table: &Table,
    projected: Option<&[(String, &Column)]>,
    preds: &[Pred<'_>],
    range: Range<usize>,
    threads: usize,
) -> Option<Vec<usize>> {
    let limit = plan.limit.as_ref()?;
    let flat = |c: &Column| !matches!(c, Column::Mixed(_) | Column::NestedTable(_));
    // Gathering a mixed column twice can change its type. Keep that path.
    let order = plan.order.as_ref();
    let key = if let Some(cols) = projected {
        if !cols.iter().all(|(_, c)| flat(c)) {
            return None;
        }
        order.and_then(|(_, name)| cols.iter().find(|(n, _)| n == name).map(|(_, c)| *c))
    } else {
        if !table.columns().iter().all(|(_, c)| flat(c)) {
            return None;
        }
        order.and_then(|(_, name)| table.column(name).ok())
    };
    let window = ops::list::sublist_range(limit, range.len()).ok()?;
    let tail = ops::as_long(limit).is_some_and(|n| n < 0);
    let offset = if tail { 0 } else { window.start };
    let k = offset + window.len();
    let matches = |i| preds.iter().all(|p| p.test(i));
    // On sparse inputs the vectorized block scanner is faster than a
    // row-at-a-time search. Use the general path when even the full
    // selection fits. A sample affects plan choice only, never membership.
    if !preds.is_empty() && range.len() > 65_536 && memory::index_budget() == 0 {
        let start = if tail { range.end - 512 } else { range.start };
        let hits = (start..start + 512).filter(|&i| matches(i)).take(9).count();
        if hits < 9 {
            return None;
        }
    }
    if let Some((asc, _)) = order {
        let key = key?;
        if k == 0 || k > MAX_CANDIDATES || !memory::fits_scratch(2 * k * (threads + 1) * size_of::<usize>()) {
            return None;
        }
        let mut rows = ordered(key, !*asc, tail, range, k, matches, threads)?;
        rows.drain(..offset.min(rows.len()));
        return Some(rows);
    }
    if window.len() > MAX_CANDIDATES {
        return None;
    }
    if tail {
        let mut rows: Vec<_> = range.rev().filter(|&i| matches(i)).take(k).collect();
        rows.reverse();
        Some(rows)
    } else {
        Some(range.filter(|&i| matches(i)).skip(offset).take(window.len()).collect())
    }
}
