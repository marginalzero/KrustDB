mod dense;
mod dictionary;
mod gather;
mod limited;
mod rank;
mod ordered;

use super::{Archive, Batch, BLOCK_ROWS, Numbers, Page, Result, codes::{Codes, DomainCoverage}, plan::{Field, Plan, Scalar, Test}, simd};
use crate::{
    fast_hash::{FastHashSet, FastHasher, FlatGroupTable, mix64},
    ops::text::url_host_bytes as host,
    pool,
    sql::{SqlResult, SqlValue, ast::BinaryOp},
};
use std::{cmp::Ordering, hash::Hasher, ops::Range, sync::Arc};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Row(u32);

impl Row {
    // Archive::open caps the input at 4096 parts of one million rows.
    fn new(part: usize, offset: u32) -> Self {
        Self(((part as u32) << 20) | offset)
    }

    fn part(self) -> usize { (self.0 >> 20) as usize }
    fn offset(self) -> usize { (self.0 & 0x000f_ffff) as usize }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Cell<'a> {
    Number(i128),
    Text(&'a [u8]),
}

impl Cell<'_> {
    fn number(self) -> i128 {
        let Self::Number(v) = self else { unreachable!("numeric operand bound at plan time") };
        v
    }

    fn output(self) -> Result<SqlValue> {
        Ok(match self {
            Self::Number(n) => SqlValue::BigInt(i64::try_from(n).map_err(|_| "BIGINT overflow")?),
            Self::Text(text) => SqlValue::Varchar(std::str::from_utf8(text).map_err(|_| "invalid text")?.to_owned()),
        })
    }

    fn hash64(self) -> u64 {
        match self {
            Self::Number(n) => mix64(n as u64),
            Self::Text(text) => {
                let mut hasher = FastHasher::default();
                hasher.write(text);
                mix64(hasher.finish() ^ text.len() as u64)
            }
        }
    }
}

impl Page {
    #[inline]
    fn length(&self, i: usize) -> usize {
        let id = self.values.get(i) as usize;
        let offsets = &self.text.as_ref().unwrap().offsets;
        (offsets[id + 1] - offsets[id]) as usize
    }

    #[inline]
    fn string(&self, i: usize) -> &[u8] {
        self.text.as_ref().unwrap().get(self.values.get(i) as usize)
    }
}

// An empty ELSE branch and an actual empty string are the same key.
// When the source dictionary has no empty value, one extra ID suffices.
#[inline]
fn conditional_id(ids: &Codes, checks: &[(usize, i64)], batch: &Batch, row: Row) -> u32 {
    if checks.iter().all(|&(c, v)| batch.page(c).values.get(row.offset()) == v) {
        ids.ids[row.part()][row.offset()]
    } else {
        ids.empty.unwrap_or(ids.len as u32)
    }
}

impl Scalar {
    #[inline]
    fn at<'a>(&self, parts: &'a [Batch], row: Row) -> Cell<'a> {
        let part = &parts[row.part()];
        let i = row.offset();
        let num = |c| part.page(c).values.get(i);
        match self {
            Self::Code(c, _) => Cell::Number(i128::from(part.codes[*c].as_ref().unwrap().ids[row.part()][i])),
            Self::ConditionalCode { checks, col: c, .. } => {
                let ids = part.codes[*c].as_ref().unwrap();
                Cell::Number(i128::from(conditional_id(ids, checks, part, row)))
            }
            Self::Literal(v) => Cell::Number(i128::from(*v)),
            Self::Number(c, delta) => Cell::Number(i128::from(num(*c)) + i128::from(*delta)),
            Self::Text(c) => Cell::Text(part.page(*c).string(i)),
            Self::Length(c) => Cell::Number(part.page(*c).length(i) as i128),
            Self::Minute(c) => Cell::Number(num(*c).div_euclid(60).rem_euclid(60) as i128),
            Self::TruncateMinute(c) => Cell::Number(i128::from(num(*c).div_euclid(60)) * 60),
            Self::Host(c) => Cell::Text(host(part.page(*c).string(i))),
            Self::Conditional(checks, c) => {
                Cell::Text(if checks.iter().all(|&(k, v)| num(k) == v) { part.page(*c).string(i) } else { b"" })
            }
        }
    }
}

fn compare(op: BinaryOp, x: i64, y: i64) -> bool {
    match op {
        BinaryOp::Eq => x == y,
        BinaryOp::NotEq => x != y,
        BinaryOp::Lt => x < y,
        BinaryOp::LtEq => x <= y,
        BinaryOp::Gt => x > y,
        BinaryOp::GtEq => x >= y,
        _ => unreachable!("comparison validated by binder"),
    }
}

#[cfg(test)]
pub(super) fn compare_test(op: BinaryOp, x: i64, y: i64) -> bool {
    compare(op, x, y)
}

/// Keep the scalar dispatch outside the innermost numeric predicate loop.
/// Each range owns its output, and the pool returns ranges in row order.
fn filter(len: usize, rows: Option<Vec<u32>>, keep: impl Fn(usize) -> bool + Sync) -> Vec<u32> {
    filter_blocks(len, rows, None, keep)
}

fn filter_blocks(len: usize, rows: Option<Vec<u32>>, bounds: Option<(&Page, &Test)>, keep: impl Fn(usize) -> bool + Sync) -> Vec<u32> {
    // A retained selection no longer occupies consecutive physical blocks.
    let bounds = bounds.filter(|(page, _)| rows.is_none() && !page.blocks.is_empty());
    let size = rows.as_ref().map_or(len, Vec::len);
    if size < 131_072 && let Some(mut rows) = rows {
        let mut n = 0;
        for i in 0..rows.len() {
            let id = rows[i];
            rows[n] = id;
            n += usize::from(keep(id as usize));
        }
        rows.truncate(n);
        return rows;
    }
    let mut pieces = pool::map_chunks(size, BLOCK_ROWS, 16_384, pool::query_threads(0), |range| {
        let mut out = Vec::new();
        let mut buffer = [0u32; BLOCK_ROWS];
        for begin in (range.start..range.end).step_by(BLOCK_ROWS) {
            let end = (begin + BLOCK_ROWS).min(range.end);
            if let Some((page, test)) = bounds
                && let Some(all) = range_test(page.blocks[begin / BLOCK_ROWS], test)
            {
                if all { out.extend(begin as u32..end as u32); }
                continue;
            }
            let mut n = 0;
            for i in begin..end {
                let id = rows.as_ref().map_or(i as u32, |r| r[i]);
                buffer[n] = id;
                n += usize::from(keep(id as usize));
            }
            out.extend_from_slice(&buffer[..n]);
        }
        out
    });
    if pieces.len() == 1 { return pieces.pop().unwrap(); }
    let mut rows = Vec::with_capacity(pieces.iter().map(Vec::len).sum());
    for p in pieces { rows.extend_from_slice(&p); }
    rows
}

fn filter_dense(len: usize, bounds: Option<(&Page, &Test)>, scan_block: impl Fn(Range<usize>, &mut [u32]) -> usize + Sync) -> Vec<u32> {
    let bounds = bounds.filter(|(page, _)| !page.blocks.is_empty());
    let mut pieces = pool::map_chunks(len, BLOCK_ROWS, 16_384, pool::query_threads(0), |range| {
        let mut out = Vec::new();
        let mut buffer = [0u32; BLOCK_ROWS];
        for begin in (range.start..range.end).step_by(BLOCK_ROWS) {
            let end = (begin + BLOCK_ROWS).min(range.end);
            if let Some((page, test)) = bounds
                && let Some(all) = range_test(page.blocks[begin / BLOCK_ROWS], test)
            {
                if all { out.extend(begin as u32..end as u32); }
                continue;
            }
            let n = scan_block(begin..end, &mut buffer);
            out.extend_from_slice(&buffer[..n]);
        }
        out
    });
    if pieces.len() == 1 { return pieces.pop().unwrap(); }
    let mut rows = Vec::with_capacity(pieces.iter().map(Vec::len).sum());
    for p in pieces { rows.extend_from_slice(&p); }
    rows
}

fn select(page: &Page, len: usize, rows: Option<Vec<u32>>, test: &Test) -> Vec<u32> {
    fn numeric<T: Copy + Into<i64> + Sync>(xs: &[T], rows: Option<Vec<u32>>, page: &Page, op: BinaryOp, bound: i64) -> Vec<u32> {
        let test = Test::Compare(op, bound);
        // Keep the comparison outside the loop, even on the retained-row path.
        macro_rules! scan {
            ($op:tt) => { filter_blocks(xs.len(), rows, Some((page, &test)), |i| xs[i].into() $op bound) };
        }
        match op {
            BinaryOp::Eq => scan!(==),
            BinaryOp::NotEq => scan!(!=),
            BinaryOp::Lt => scan!(<),
            BinaryOp::LtEq => scan!(<=),
            BinaryOp::Gt => scan!(>),
            BinaryOp::GtEq => scan!(>=),
            _ => unreachable!(),
        }
    }
    let xs = &page.values;
    // A selection is strictly increasing. Matching endpoints and length
    // prove that it is contiguous, so the next comparison can still use
    // the same vectorized scan as an unfiltered input.
    if let Test::Compare(op, v) = test {
        let span = match &rows {
            None => Some(0..len),
            Some(r) if r.len() >= 8192 && (r[r.len() - 1] - r[0]) as usize + 1 == r.len() => {
                Some(r[0] as usize..r[0] as usize + r.len())
            }
            _ => None,
        };
        if let Some(span) = span {
            let bounds = (span.start == 0).then_some((page, test));
            return filter_dense(span.len(), bounds, |r, out| {
                let at = span.start + r.start;
                let range = at..span.start + r.end;
                match xs {
                    Numbers::Byte(a) => simd::filter_cmp_u8(&a[range], at as u32, *op, *v, out),
                    Numbers::Short(a) => simd::filter_cmp_i16(&a[range], at as u32, *op, *v, out),
                    Numbers::Int(a) => simd::filter_cmp_i32(&a[range], at as u32, *op, *v, out),
                    Numbers::Long(a) => simd::filter_cmp_i64(&a[range], at as u32, *op, *v, out),
                }
            });
        }
    }
    match test {
        Test::Compare(op, v) => match xs {
            Numbers::Byte(a) => numeric(&a[..], rows, page, *op, *v),
            Numbers::Short(a) => numeric(&a[..], rows, page, *op, *v),
            Numbers::Int(a) => numeric(&a[..], rows, page, *op, *v),
            Numbers::Long(a) => numeric(&a[..], rows, page, *op, *v),
        },
        Test::In(values, neg) => {
            let bounds = Some((page, test));
            if let [a, b] = values.as_slice() {
                macro_rules! scan {
                    ($xs:expr) => { filter_blocks(len, rows, bounds, |i| {
                        let v = i64::from($xs[i]);
                        ((v == *a) | (v == *b)) != *neg
                    }) };
                }
                return match xs {
                    Numbers::Byte(v) => scan!(v),
                    Numbers::Short(v) => scan!(v),
                    Numbers::Int(v) => scan!(v),
                    Numbers::Long(v) => scan!(v),
                };
            }
            filter_blocks(len, rows, bounds, |i| values.contains(&xs.get(i)) != *neg)
        }
        Test::Text(value, neg) if value.is_empty() => {
            let dict = page.text.as_ref().unwrap();
            let mut codes = dict.offsets.windows(2).enumerate().filter(|(_, w)| w[0] == w[1]);
            let empty = codes.next().map(|(i, _)| i);
            if codes.next().is_some() {
                return filter(len, rows, |i| (page.length(i) == 0) != *neg);
            }
            if let Some(id) = empty {
                select(page, len, rows, &Test::Compare(if *neg { BinaryOp::NotEq } else { BinaryOp::Eq }, id as i64))
            } else if *neg {
                rows.unwrap_or_else(|| (0..len as u32).collect())
            } else {
                Vec::new()
            }
        }
        Test::Text(value, neg) => filter(len, rows, |i| (page.string(i) == value) != *neg),
        Test::Contains(value, neg) => {
            let finder = memchr::memmem::Finder::new(value);
            let dict = page.text.as_ref().unwrap();
            if rows.as_ref().is_some_and(|r| r.len() < dict.len() / 32) {
                return filter(len, rows, |i| finder.find(page.string(i)).is_some() != *neg);
            }
            let bytes = dict.bytes.as_deref().unwrap();
            let mut chunks = pool::map_chunks(dict.len(), 128, 4096, pool::query_threads(0), |range| {
                let mut flags = vec![*neg; range.len()];
                let bounds = &dict.offsets[range.start..=range.end];
                let span = bounds[0] as usize..bounds[range.len()] as usize;
                super::grams::matching_ids(&bytes[span], bounds, &finder, |i| flags[i] = !*neg);
                flags
            });
            let flags = if chunks.len() == 1 { chunks.pop().unwrap() } else { chunks.concat() };
            super::grams::select_rows(page, &flags, rows.as_deref())
        }
    }
}

struct Work {
    part: usize,
    rows: Option<Arc<Vec<u32>>>,
    range: Range<usize>,
}

impl Work {
    fn iter(&self) -> impl Iterator<Item = Row> + '_ {
        self.range.clone().map(|i| Row::new(self.part, self.rows.as_ref().map_or(i as u32, |v| v[i])))
    }

    // Keep dense scans on contiguous slices and resolve sparse offsets
    // only when a predicate actually selected a subset of this page.
    #[inline]
    fn visit_codes(&self, page: &[u32], mut emit: impl FnMut(Row, u32)) {
        if let Some(rows) = &self.rows {
            for &off in &rows[self.range.clone()] { emit(Row::new(self.part, off), page[off as usize]); }
        } else {
            for (i, &code) in page[self.range.clone()].iter().enumerate() {
                emit(Row::new(self.part, (self.range.start + i) as u32), code);
            }
        }
    }

    // Issue independent bucket probes in groups of eight. Unset bits
    // need no full-key lookup. Emit matches in the original input order.
    #[inline]
    fn visit_matches(&self, page: &[u32], keep: impl Fn(u32) -> bool, mut emit: impl FnMut(Row, u32)) {
        if self.rows.is_some() {
            self.visit_codes(page, |row, code| {
                if keep(code) { emit(row, code); }
            });
            return;
        }
        let (blocks, tail) = page[self.range.clone()].as_chunks::<8>();
        for (block, codes) in blocks.iter().enumerate() {
            let mut mask = 0u32;
            for (lane, &code) in codes.iter().enumerate() {
                mask |= u32::from(keep(code)) << lane;
            }
            while mask != 0 {
                let lane = mask.trailing_zeros();
                let offset = (self.range.start + 8 * block) as u32 + lane;
                emit(Row::new(self.part, offset), codes[lane as usize]);
                mask &= mask - 1;
            }
        }
        for (i, &code) in tail.iter().enumerate() {
            if keep(code) {
                emit(Row::new(self.part, (self.range.end - tail.len() + i) as u32), code);
            }
        }
    }
}

// None means this predicate needs to inspect rows. Range metadata is
// sufficient when a whole page passes or fails a comparison.
fn constant_test(page: &Page, test: &Test) -> Option<bool> {
    if let Test::Text(needle, negated) = test
        && needle.is_empty()
        && let Some(dictionary) = &page.text
        && !dictionary.offsets.windows(2).any(|pair| pair[0] == pair[1])
    {
        return Some(*negated);
    }
    range_test(page.bounds?, test)
}

pub(super) fn range_test((lo, hi): (i64, i64), test: &Test) -> Option<bool> {
    match test {
        Test::Compare(op @ (BinaryOp::Eq | BinaryOp::NotEq), v) => {
            if lo == hi || !(lo..=hi).contains(v) { Some(compare(*op, lo, *v)) } else { None }
        }
        Test::Compare(op, v) => {
            let first = compare(*op, lo, *v);
            (first == compare(*op, hi, *v)).then_some(first)
        }
        Test::In(values, neg) if lo == hi => Some(values.contains(&lo) != *neg),
        Test::In(values, neg) if values.iter().all(|v| !(lo..=hi).contains(v)) => Some(*neg),
        _ => None,
    }
}

// Split the worker budget across active partitions. Splitting every
// partition by the entire pool would multiply task and hash-bucket counts.
fn job_step(rows: usize, parts: usize, workers: usize) -> usize {
    let pieces = workers.div_ceil(parts).max(1);
    rows.div_ceil(pieces).max(8192)
}

fn split_jobs(jobs: &mut Vec<Work>, part: usize, len: usize, selected: Option<Vec<u32>>, parts: usize, workers: usize) {
    let rows = selected.map(Arc::new);
    let n = rows.as_ref().map_or(len, |r| r.len());
    let step = job_step(n, parts, workers);
    for start in (0..n).step_by(step) {
        jobs.push(Work { part, rows: rows.clone(), range: start..(start + step).min(n) });
    }
}

struct Prepared {
    jobs: Vec<Work>,
    live: Vec<usize>,
    deferred: Vec<usize>,
    sizes: Vec<bool>,
}

/// With no ordering or filters the first k distinct values of a
/// component guarantee at least k distinct tuples. All rows of each
/// winning tuple therefore have one of those component IDs. This can
/// exclude entire frames of the remaining keys before we decode them.
pub(super) fn prefix_matches(ids: &Codes, cap: usize, needed: &[bool]) -> Option<Vec<Vec<u32>>> {
    if ids.len < 65_536 { return None; }
    const WIDTH: usize = 8192;
    let slot = |code: u32| code as usize & (WIDTH - 1);
    let mut keys = vec![u32::MAX; WIDTH];
    let mut seen = 0;
    for &code in ids.ids.iter().flatten().take(4096) {
        let key = &mut keys[slot(code)];
        if *key == code { continue; }
        if *key != u32::MAX { return None; }
        *key = code;
        seen += 1;
        if seen == cap { break; }
    }
    if seen < cap { return None; }
    let keep = |code| keys[slot(code)] == code;
    pool::collect_parallel(ids.ids.len(), |part| {
        if !needed[part] { return Some(Vec::new()); }
        let page = &ids.ids[part];
        let job = Work { part, rows: None, range: 0..page.len() };
        let limit = page.len().div_ceil(128).max(cap);
        let mut rows = Vec::new();
        job.visit_matches(page, keep, |row, _| {
            if rows.len() <= limit { rows.push(row.offset() as u32); }
        });
        (rows.len() <= limit).then_some(rows)
    }).into_iter().collect()
}

fn can_defer_measures(plan: &Plan) -> bool {
    let cap = plan.skip.saturating_add(plan.take);
    plan.aggregate && !plan.keys.is_empty()
        && matches!(plan.order.as_slice(), &[(idx, _)] if plan.fields[idx] == Field::Count)
        && (1..=16_384).contains(&cap)
        && !plan.fields.iter().all(|f| matches!(f, Field::Count | Field::Key(_)))
}

// A short prefix of integer values bounds the possible winning tuples.
// On an ordinary archive, recheck the raw integers on just the surviving
// pages before opening any of the remaining grouping inputs.
fn raw_prefix(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], selected: &mut [Option<Vec<u32>>],
) -> Result<bool> {
    let Some(Scalar::Number(col, _)) = plan.prefix_key() else { return Ok(false); };
    let cap = plan.skip + plan.take;
    if cap > 32 || !store.has_filter(*col) { return Ok(false); }
    let Some(keys) = store.leading_values(*col, cap)? else { return Ok(false); };
    let Some(mask) = store.possible_parts(*col, &keys)? else { return Ok(false); };
    let parts: Vec<_> = (0..mask.len()).filter(|&p| mask[p]).collect();
    if !mask[0] || parts.len() * 2 > mask.len() { return Ok(false); }
    store.fetch(batches, &[*col], &parts)?;
    let hits = pool::collect_parallel(parts.len(), |i| {
        let b = &batches[parts[i]];
        let mut rows = Vec::new();
        for &v in &keys {
            let found = select(b.page(*col), b.len, None, &Test::Compare(BinaryOp::Eq, v));
            if rows.len() + found.len() > (b.len / 128).max(cap) { return None; }
            rows.extend(found);
        }
        rows.sort_unstable();
        Some(rows)
    });
    if hits.iter().any(Option::is_none) { return Ok(false); }
    for slot in &mut *selected { *slot = Some(Vec::new()); }
    for (p, rows) in parts.into_iter().zip(hits) { selected[p] = rows; }
    Ok(true)
}

fn prepare(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], mut live: Vec<usize>,
    mut selected: Vec<Option<Vec<u32>>>,
) -> Result<Prepared> {
    live.retain(|&p| selected[p].as_ref().is_none_or(|rows| !rows.is_empty()));
    // Byte lengths and empty-string checks need only the adjacent offsets.
    // An unindexed reader validates the bytes before retaining this view.
    let mut sizes = vec![false; store.columns.len()];
    if plan.aggregate {
        for x in plan.fields.iter().filter_map(Field::input).chain(&plan.keys) {
            if let Scalar::Length(c) = x { sizes[*c] = true; }
        }
        for x in plan.fields.iter().filter_map(Field::input).chain(&plan.keys) {
            if let Scalar::Text(c) | Scalar::Host(c) | Scalar::Conditional(_, c) = x { sizes[*c] = false; }
        }
        for (c, t) in &plan.filters {
            if !matches!(t, Test::Text(s, _) if s.is_empty()) { sizes[*c] = false; }
        }
    }
    // Prune whole partitions with every available bound before choosing
    // the first input to read. A selective equality on a wide column
    // should not force I/O outside a narrower date or tenant range.
    if plan.filters.len() > 1 {
        for (c, test) in &plan.filters {
            if !store.columns[*c].1 && let Some(bounds) = store.column_ranges(*c) {
                live.retain(|&p| range_test(bounds[p], test) != Some(false));
            }
        }
    }
    let mut filters: Vec<_> = plan.filters.iter().collect();
    let clustered = plan.aggregate && live.len() < batches.len();
    let workers = pool::query_threads(0);
    let probe = filters.iter().any(|(_, t)| matches!(t, Test::Contains(s, false) if store.tiled_probe(s)));
    let mut projected_keys = Vec::new();
    filters.sort_by_key(|&(c, test)| {
        match test {
            Test::Compare(BinaryOp::Eq, v) if clustered && i32::try_from(*v).is_ok()
                && store.index.as_ref().is_some_and(|index| index.ranges[*c].iter().any(|&bounds| range_test(bounds, test) == Some(false))) => 0,
            Test::Compare(BinaryOp::Eq, v) if live.len() <= workers && i32::try_from(*v).is_err() => 1,
            Test::Contains(s, false) if store.tiled_probe(s) => 3,
            Test::Text(s, true) if probe && s.is_empty() => 4,
            Test::Contains(_, false) => 4,
            Test::Contains(_, true) => 5,
            _ if store.columns[*c].1 => 3,
            _ => 2,
        }
    });
    for &(col, ref test) in filters {
        if let Test::Contains(needle, neg) = test && needle.len() >= 3
            && super::grams::eligible(store, plan, col)
            && (!neg || live.iter().all(|&p| selected[p].as_ref().is_some_and(|r| r.len() < batches[p].len / 16)))
        {
            super::grams::apply(store, plan, batches, &mut live, &mut selected, col, (needle, *neg))?;
            continue;
        }
        if let Test::Text(value, neg) = test && value.is_empty()
            && let Some(ids) = &batches[0].codes[col]
        {
            if let Some(empty) = ids.empty {
                let jobs: Vec<_> = live.iter().map(|&i| std::sync::Mutex::new(selected[i].take())).collect();
                let hits = pool::collect_parallel(live.len(), |j| {
                    let p = live[j];
                    let prev = jobs[j].lock().unwrap().take();
                    if prev.is_none() {
                        let col_ids = &ids.ids[p];
                        filter_dense(batches[p].len, None, |r, out| {
                            simd::filter_cmp_u32_eq(&col_ids[r.clone()], r.start as u32, empty, *neg, out)
                        })
                    } else {
                        filter(batches[p].len, prev, |i| (ids.ids[p][i] == empty) != *neg)
                    }
                });
                for (&p, rows) in live.iter().zip(hits) { selected[p] = Some(rows); }
                live.retain(|&p| !selected[p].as_ref().unwrap().is_empty());
            } else if !*neg {
                live.clear();
            }
            continue;
        }
        if probe && matches!(test, Test::Text(s, true) if s.is_empty())
            && dictionary::sparse_nonempty(store, plan, batches, &mut live, &mut selected, col)?
        {
            projected_keys.push(col);
            continue;
        }
        if let Test::Text(value, neg) = test && value.is_empty() && store.has_occupancy(col) {
            store.occupied_rows(col, *neg, &live, &mut selected)?;
            live.retain(|&p| !selected[p].as_ref().unwrap().is_empty());
            continue;
        }
        if store.columns[col].1 && !sizes[col]
            && dictionary::stream_filter(store, plan, batches, &mut live, &mut selected, col, test)?
        {
            continue;
        }
        let mut scan = Vec::new();
        if live.len() >= 2 && (store.index.is_some() || plan.filters.len() == 1) {
            let keys: &[i64] = match test {
                Test::Compare(BinaryOp::Eq, v) => std::slice::from_ref(v),
                Test::In(values, false) => values,
                _ => &[],
            };
            if !keys.is_empty() && let Some(mask) = store.possible_parts(col, keys)? {
                live.retain(|&p| mask[p]);
            }
        }
        if !store.columns[col].1 && let Some(bounds) = store.column_ranges(col) {
            live.retain(|&p| match range_test(bounds[p], test) {
                Some(keep) => keep,
                None => { scan.push(p); true }
            });
            if !scan.is_empty() && let Test::Compare(op, bound) = test
                && store.index.as_ref().is_some_and(|i| i.columns[col] & super::index::CLUSTERED != 0)
            {
                let runs = store.read_runs(col)?;
                for &p in &scan {
                    let mut out = Vec::new();
                    let mut previous = selected[p].as_deref();
                    let mut start = 0;
                    for run in runs.part(p) {
                        let keep = compare(*op, i64::from(run.value), *bound);
                        if let Some(rows) = previous {
                            let n = rows.partition_point(|&row| row < run.end);
                            if keep { out.extend_from_slice(&rows[..n]); }
                            previous = Some(&rows[n..]);
                        } else if keep {
                            out.extend(start..run.end);
                        }
                        start = run.end;
                    }
                    selected[p] = Some(out);
                }
                live.retain(|&p| selected[p].as_ref().is_none_or(|r| !r.is_empty()));
                continue;
            }
            store.fetch_inputs(batches, &[col], &scan, false, clustered.then_some(&selected))?;
        } else {
            store.fetch_view(batches, &[col], &live, sizes[col])?;
            live.retain(|&p| match constant_test(batches[p].page(col), test) {
                Some(keep) => keep,
                None => { scan.push(p); true }
            });
        }
        let hits = if let [p] = scan.as_slice() {
            let b = &batches[*p];
            vec![select(b.page(col), b.len, selected[*p].take(), test)]
        } else {
            let jobs: Vec<_> = scan.iter().map(|&i| std::sync::Mutex::new(selected[i].take())).collect();
            pool::collect_parallel(scan.len(), |j| {
                let b = &batches[scan[j]];
                select(b.page(col), b.len, jobs[j].lock().unwrap().take(), test)
            })
        };
        for (&p, rows) in scan.iter().zip(hits) { selected[p] = Some(rows); }
        live.retain(|&p| selected[p].as_ref().is_none_or(|r| !r.is_empty()));
    }

    // After filtering, row offsets suffice for predicate-only inputs.
    // Release the query's references before loading the grouping keys.
    // The normal input cache can still retain complete pages and codes.
    if store.constrained && !plan.filters.is_empty() {
        let mut required = Vec::new();
        for x in plan.keys.iter().chain(plan.fields.iter().filter_map(Field::input)) {
            x.inputs(&mut required);
        }
        for &(c, _) in &plan.filters {
            if required.contains(&c) { continue; }
            for batch in &mut *batches {
                batch.pages[c] = None;
                batch.codes[c] = None;
            }
        }
    }
    let mut key_inputs = Vec::new();
    // Codes are logical inputs for grouping, but their physical data has
    // already been loaded. Do not hide them from repeated_input below.
    for expr in &plan.keys {
        expr.physical_inputs(&mut key_inputs);
    }
    // Statistics apply only when every row of each surviving partition
    // qualifies. A partial selection still needs the original input.
    let whole_parts = plan.keys.is_empty() && (store.index.is_some() || store.statistics.is_some())
        && live.iter().all(|&p| selected[p].is_none());
    let mut measure_inputs = Vec::new();
    for (i, f) in plan.fields.iter().enumerate() {
        if whole_parts && matches!(f, Field::Min(Scalar::Number(..)) | Field::Max(Scalar::Number(..))) {
            continue;
        }
        if whole_parts && store.statistics.is_some()
            && matches!(f, Field::Sum(Scalar::Number(..)) | Field::Avg(Scalar::Number(..)))
        {
            continue;
        }
        if (plan.aggregate || plan.order.iter().any(|&(index, _)| index == i))
            && let Some(x) = f.input()
        {
            if plan.aggregate && !matches!(f, Field::Key(_)) {
                x.physical_inputs(&mut measure_inputs);
            } else {
                x.physical_inputs(&mut key_inputs);
            }
        }
    }
    key_inputs.sort_unstable();
    key_inputs.dedup();
    measure_inputs.sort_unstable();
    measure_inputs.dedup();
    measure_inputs.retain(|c| !key_inputs.contains(c));
    let deferred = if can_defer_measures(plan) && !measure_inputs.is_empty() {
        measure_inputs.retain(|&c| live.iter().any(|&p| batches[p].pages[c].is_none()));
        measure_inputs
    } else {
        key_inputs.extend(measure_inputs);
        key_inputs.sort_unstable();
        key_inputs.dedup();
        Vec::new()
    };
    for &c in &key_inputs {
        if sizes[c] { store.fetch_view(batches, &[c], &live, true)?; }
    }
    store.fetch_inputs(batches, &key_inputs, &live, false, clustered.then_some(&selected))?;
    let mut jobs = Vec::new();
    let parts = live.len();
    let workers = pool::query_threads(0);
    for &p in &live {
        split_jobs(&mut jobs, p, batches[p].len, selected[p].take(), parts, workers);
    }
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    // The count-ranked pair reducer can hash both raw integers and read
    // just the winning measures. For selective scans avoid constructing
    // two full-column ID maps when the cache cannot retain both. These
    // maps would also have to encode every row excluded by the filter.
    let total = store.rows.iter().sum::<usize>();
    let raw_pair = store.index.is_none()
        && matches!(&plan.keys[..], [Scalar::Number(a, _), Scalar::Number(b, _)] if a != b)
        && can_defer_measures(plan) && !plan.fields.iter().any(|f| matches!(f, Field::Distinct(_)))
        && (total.saturating_mul(64) > store.memory_target
            || (n <= total / 4 && total.saturating_mul(8) > store.capacity));
    if n > 0 && !raw_pair {
        // A moderately selective scan can still group millions of rows.
        // Choose the dense path from the current query's coverage so warm
        // repeats need no unrelated query to populate their input codes.
        let dense = n >= total.div_ceil(20);
        // When the grouping needs a dictionary plus another complete
        // key, a sparse code vector can avoid rebuilding one on each
        // scan. Retain only the original column identities.
        let share = store.index.is_none() && !store.constrained
            && plan.keys.iter().any(|k| matches!(k, Scalar::Text(_)))
            && plan.keys.iter().all(|k| matches!(k, Scalar::Text(_) | Scalar::Number(..)))
            && (plan.fields.iter().any(|f| matches!(f, Field::Distinct(_))) || plan.keys.iter().any(|key| {
                // A small integer domain often fits directly beside a
                // dictionary. Avoid a second encoding pass in that case.
                matches!(key, Scalar::Number(c, _) if batches.iter().any(|b|
                    b.pages[*c].as_ref().is_some_and(|page| matches!(page.values, Numbers::Long(_) | Numbers::Int(_)))))
            }));
        let mut encoded = Vec::new();
        for x in plan.keys.iter().chain(plan.fields.iter().filter_map(|f| {
            if let Field::Distinct(x) = f { Some(x) } else { None }
        })) {
            if let Scalar::Number(c, _) | Scalar::Text(c) | Scalar::Conditional(_, c) = x
                && !encoded.contains(c) && !projected_keys.contains(c)
            {
                // A small string dictionary can be translated cheaply even
                // when a predicate rejects most rows (e.g. empty labels).
                let categorical = store.columns[*c].1 && batches.iter().all(|b| {
                    b.pages[*c].as_ref().and_then(|p| p.text.as_ref()).is_some_and(|d| d.len() <= 256)
                });
                store.encode(batches, *c, dense || categorical, share);
                encoded.push(*c);
            }
        }
    }
    Ok(Prepared { jobs, live, deferred, sizes })
}

fn take_best<T>(rows: &mut Vec<T>, k: usize, cmp: impl Fn(&T, &T) -> Ordering) {
    if k < rows.len() {
        rows.select_nth_unstable_by(k, cmp);
        rows.truncate(k);
    }
}

fn row_order(plan: &Plan, batches: &[Batch], a: Row, b: Row) -> Ordering {
    for &(i, desc) in &plan.order {
        let expr = plan.fields[i].input().unwrap();
        let cmp = expr.at(batches, a).cmp(&expr.at(batches, b));
        if cmp != Ordering::Equal { return if desc { cmp.reverse() } else { cmp }; }
    }
    a.cmp(&b)
}

fn best_rows(plan: &Plan, batches: &[Batch], jobs: &[Work]) -> Vec<Row> {
    let cap = plan.skip.saturating_add(plan.take);
    let compare = |&a: &Row, &b: &Row| row_order(plan, batches, a, b);
    if plan.order.is_empty() {
        jobs.iter().flat_map(Work::iter).take(cap).collect::<Vec<_>>()
    } else {
        let partial = pool::collect_parallel(jobs.len(), |i| {
            let mut rows = Vec::new();
            let mut worst = None;
            for row in jobs[i].iter() {
                if worst.is_some_and(|w| !compare(&row, &w).is_lt()) { continue; }
                rows.push(row);
                if rows.len() == cap.saturating_mul(2) && cap > 0 {
                    worst = Some(*rows.select_nth_unstable_by(cap - 1, compare).1);
                    rows.truncate(cap);
                }
            }
            take_best(&mut rows, cap, compare);
            rows
        });
        let mut rows: Vec<_> = partial.into_iter().flatten().collect();
        take_best(&mut rows, cap, compare);
        rows.sort_unstable_by(compare);
        rows
    }
}

fn materialize(store: &mut Archive, plan: &Plan, batches: &mut [Batch], mut best: Vec<Row>) -> Result<Vec<Vec<SqlValue>>> {
    best.drain(..plan.skip.min(best.len()));
    let visible = &plan.fields[..plan.metadata.len()];
    if (store.index.is_some() || plan.take <= 32) && best.len() <= 32
        && visible.iter().all(|f| matches!(f, Field::Key(Scalar::Number(_, 0) | Scalar::Text(_))))
    {
        if visible.len() >= best.len().min(pool::query_threads(0)).max(2) {
            return gather::columns(store, batches, visible, &best);
        }
        return pool::collect_parallel(best.len(), |i| {
            let r = best[i];
            visible.iter().map(|f| {
                let x = f.input().unwrap();
                let &(Scalar::Number(c, _) | Scalar::Text(c)) = x else { unreachable!() };
                if batches[r.part()].pages[c].is_some() {
                    x.at(batches, r).output()
                } else {
                    store.gather(r, c)
                }
            }).collect::<Result<Vec<_>>>()
        }).into_iter().collect();
    }
    let mut parts: Vec<_> = best.iter().map(|r| r.part()).collect();
    parts.sort_unstable();
    parts.dedup();
    let mut fields = Vec::new();
    for f in &plan.fields[..plan.metadata.len()] { f.input().unwrap().inputs(&mut fields); }
    fields.sort_unstable();
    fields.dedup();
    store.fetch(batches, &fields, &parts)?;
    best.into_iter().map(|r| plan.fields[..plan.metadata.len()].iter()
        .map(|f| f.input().unwrap().at(batches, r).output()).collect()).collect()
}

fn sum_page(values: &Numbers, rows: Range<usize>) -> i128 {
    match values {
        Numbers::Byte(xs) => i128::from(simd::sum_u8(&xs[rows])),
        Numbers::Short(xs) => i128::from(simd::sum_i16(&xs[rows])),
        Numbers::Int(xs) => i128::from(simd::sum_i32(&xs[rows])),
        Numbers::Long(xs) => simd::sum_i64(&xs[rows]),
    }
}

fn sum(n: usize, total: i128, avg: bool) -> SqlValue {
    if n == 0 { SqlValue::Null }
    else if avg { SqlValue::Double(total as f64 / n as f64) }
    else { SqlValue::Decimal { coeff: total, scale: 0 } }
}

/// Unfiltered sums over columns with additive constants share the input
/// reduction. The archive's cardinality bound makes all sums fit in i128.
fn aggregate(store: &Archive, plan: &Plan, batches: &[Batch], jobs: &[Work]) -> Result<Vec<Vec<SqlValue>>> {
    let n = jobs.iter().map(|j| j.range.len()).sum::<usize>();
    if plan.having.is_some_and(|(op, v)| !compare(op, n as i64, v)) || plan.skip != 0 || plan.take == 0 {
        return Ok(Vec::new());
    }
    let mut totals = std::collections::HashMap::new();
    let whole_parts = jobs.iter().all(|job| job.rows.is_none());
    let mut values = Vec::new();
    for f in &plan.fields[..plan.metadata.len()] {
        let value = match f {
            Field::Count => SqlValue::BigInt(n as i64),
            Field::Sum(Scalar::Number(c, delta)) | Field::Avg(Scalar::Number(c, delta)) => {
                let total = totals.entry(*c).or_insert_with(|| {
                    if whole_parts && let Some(stats) = &store.statistics {
                        // Split jobs from the same partition must contribute
                        // its column total once, regardless of worker count.
                        return jobs.iter().filter(|j| j.range.start == 0).map(|j| stats[*c].sums[j.part]).sum::<i128>();
                    }
                    pool::collect_parallel(jobs.len(), |i| {
                        let j = &jobs[i];
                        let xs = &batches[j.part].page(*c).values;
                        if j.rows.is_none() {
                            sum_page(xs, j.range.clone())
                        } else {
                            j.iter().map(|row| i128::from(xs.get(row.offset()))).sum()
                        }
                    }).into_iter().sum::<i128>()
                });
                sum(n, *total + n as i128 * i128::from(*delta), matches!(f, Field::Avg(_)))
            }
            Field::Sum(x) | Field::Avg(x) => {
                let total = pool::collect_parallel(jobs.len(), |i| {
                    jobs[i].iter().map(|row| x.at(batches, row).number()).sum::<i128>()
                }).into_iter().sum();
                sum(n, total, matches!(f, Field::Avg(_)))
            }
            Field::Min(Scalar::Number(c, delta)) | Field::Max(Scalar::Number(c, delta))
                if whole_parts =>
            {
                // Read each partition's range once even if the scheduler
                // split it into several jobs. Older archives can still
                // compute the exact bounds during decoding.
                let ranges = jobs.iter().filter(|job| job.range.start == 0)
                    .map(|job| match (&store.index, &store.statistics) {
                        (Some(index), _) => index.ranges[*c][job.part],
                        (_, Some(stats)) => stats[*c].ranges[job.part],
                        _ => batches[job.part].page(*c).bounds.expect("numeric page"),
                    });
                let value = if matches!(f, Field::Min(_)) {
                    ranges.map(|(lo, _)| lo).min()
                } else {
                    ranges.map(|(_, hi)| hi).max()
                };
                match value {
                    Some(v) => SqlValue::BigInt(v.checked_add(*delta).ok_or("BIGINT overflow")?),
                    None => SqlValue::Null,
                }
            }
            Field::Min(x) | Field::Max(x) => {
                let choose = |a: Cell<'_>, b: Cell<'_>| if matches!(f, Field::Min(_)) { a < b } else { a > b };
                let parts = pool::collect_parallel(jobs.len(), |i| jobs[i].iter()
                    .map(|r| x.at(batches, r)).reduce(|a, b| if choose(a, b) { a } else { b }));
                match parts.into_iter().flatten().reduce(|a, b| if choose(a, b) { a } else { b }) {
                    Some(v) => v.output()?,
                    None => SqlValue::Null,
                }
            }
            Field::Distinct(x) => {
                // Only a complete, load-time index can answer from its
                // domain size. Recount runtime IDs even on a cache hit.
                let count = if plan.filters.is_empty() && let Some(ids) = codes(x, batches)
                    && ids.coverage == DomainCoverage::DenseFromIndex && n == store.rows.iter().sum::<usize>()
                {
                    ids.len as i64
                } else {
                    distinct(x, batches, jobs)
                };
                SqlValue::BigInt(count)
            }
            Field::Key(Scalar::Literal(v)) => SqlValue::BigInt(*v),
            _ => unreachable!(),
        };
        values.push(value);
    }
    Ok(vec![values])
}

#[derive(Clone, Copy)]
struct Entry {
    hash: u64,
    row: Row,
    weight: u32,
}

// For raw numeric pairs the hash is only a probe hint. Unit weights
// and the partition bits are implicit. Keep just the row and a tag, then
// compare both original input values on a match. Encoded keys that rely
// on full 64-bit equality and dictionary weights retain their full entry.
trait Stored: Copy + Sync {
    fn expand(self, slot: usize) -> Entry;
}

impl Stored for Entry {
    fn expand(self, _: usize) -> Entry { self }
}

#[derive(Clone, Copy)]
struct Tagged(u32, Row);

impl Stored for Tagged {
    fn expand(self, slot: usize) -> Entry {
        Entry { hash: (u64::from(self.0) << 16) | slot as u64, row: self.1, weight: 1 }
    }
}

struct Partitioned<T = Entry> {
    slots: usize,
    exact: bool,
    pages: Vec<Vec<Vec<T>>>,
}

impl<T: Stored> Partitioned<T> {
    fn entries(&self, slot: usize) -> impl Iterator<Item = Entry> + '_ {
        self.pages.iter().flat_map(move |p| p[slot].iter().map(move |e| e.expand(slot)))
    }

    fn len(&self, slot: usize) -> usize {
        self.pages.iter().map(|p| p[slot].len()).sum()
    }
}

/// When every aggregate sees the same dictionary input, repeated codes
/// represent equivalent rows. Only one representative needs to be hashed,
/// e.g. when grouping by a substring and averaging the original length.
fn repeated_input(plan: &Plan) -> Option<usize> {
    let mut ids = Vec::new();
    for x in plan.keys.iter().chain(plan.fields.iter().filter_map(Field::input)) {
        x.inputs(&mut ids);
    }
    let c = *ids.first()?;
    (ids.iter().all(|&i| i == c) && plan.keys.iter().any(Scalar::text)).then_some(c)
}

fn frequencies(page: &Page, job: &Work) -> Vec<(u32, Row)> {
    let mut bins = vec![(0u32, Row::default()); page.text.as_ref().unwrap().len()];
    let part = job.part;
    // Visit the input backwards. Each update replaces the representative,
    // so the last write is the first input row for this spelling. This
    // avoids an unpredictable first-occurrence branch on large dictionaries.
    macro_rules! scan {
        ($items:expr) => {{
            let xs = &$items[..];
            if let Some(rows) = &job.rows {
                for &off in rows[job.range.clone()].iter().rev() {
                    let bin = &mut bins[xs[off as usize] as usize];
                    *bin = (bin.0 + 1, Row::new(part, off));
                }
            } else {
                for (i, &code) in xs[job.range.clone()].iter().enumerate().rev() {
                    let bin = &mut bins[code as usize];
                    *bin = (bin.0 + 1, Row::new(part, (job.range.start + i) as u32));
                }
            }
        }};
    }
    match &page.values {
        Numbers::Byte(xs) => scan!(xs),
        Numbers::Short(xs) => scan!(xs),
        Numbers::Int(xs) => scan!(xs),
        Numbers::Long(xs) => scan!(xs),
    }
    bins
}

fn codes<'a>(x: &Scalar, batches: &'a [Batch]) -> Option<&'a Codes> {
    match x {
        Scalar::Number(c, _) | Scalar::Text(c) | Scalar::Code(c, _) => batches[0].codes[*c].as_deref(),
        _ => None,
    }
}

enum Piece<'a> {
    Code(&'a Codes),
    Raw(usize, i64),
    Conditional(&'a Codes, &'a [(usize, i64)]),
    Minute(usize),
}

/// Pack compact integer domains into one collision-free key whenever
/// possible. Every member retains enough bits for its entire domain.
struct Packed<'a>(Vec<(Piece<'a>, u32)>, u32);

impl<'a> Packed<'a> {
    fn build(keys: &'a [Scalar], batches: &'a [Batch]) -> Option<Self> {
        let mut bits = 0;
        let mut pieces = Vec::new();
        for key in keys {
            let (piece, width) = if let Scalar::Minute(c) = key {
                (Piece::Minute(*c), 6)
            } else if let Scalar::Conditional(tests, c) | Scalar::ConditionalCode { checks: tests, col: c, .. } = key {
                let ids = batches[0].codes[*c].as_deref()?;
                (Piece::Conditional(ids, tests), ids.len.max(1).ilog2() + 1)
            } else {
                if let Some(ids) = codes(key, batches) {
                    (Piece::Code(ids), (ids.len.saturating_sub(1)).max(1).ilog2() + 1)
                } else if let Scalar::Number(c, _) = key {
                    let (lo, hi) = batches.iter().filter_map(|b| b.pages[*c].as_ref()?.bounds)
                        .reduce(|(a, b), (x, y)| (a.min(x), b.max(y)))?;
                    (Piece::Raw(*c, lo), hi.abs_diff(lo).max(1).ilog2() + 1)
                } else {
                    return None;
                }
            };
            if bits + width > 64 { return None; }
            pieces.push((piece, bits));
            bits += width;
        }
        Some(Self(pieces, bits))
    }

    #[inline]
    fn get(&self, batches: &[Batch], row: Row) -> u64 {
        let mut out = 0;
        for (piece, shift) in &self.0 {
            let v = match piece {
                Piece::Code(ids) => ids.ids[row.part()][row.offset()] as u64,
                Piece::Raw(c, lo) => batches[row.part()].page(*c).values.get(row.offset()).abs_diff(*lo),
                Piece::Conditional(ids, tests) => u64::from(conditional_id(ids, tests, &batches[row.part()], row)),
                Piece::Minute(c) => batches[row.part()].page(*c).values.get(row.offset())
                    .div_euclid(60).rem_euclid(60) as u64,
            };
            out |= v << shift;
        }
        out
    }

    // Share the hot encoders between partitioning and frequency sketches.
    // Hoist type and sign tests out of the row loop.
    fn visit(&self, batches: &[Batch], j: &Work, mut emit: impl FnMut(Row, u64)) {
        let part = j.part;
        macro_rules! visit {
            ($key:expr) => {{
                if let Some(rows) = &j.rows {
                    for &i in &rows[j.range.clone()] { emit(Row::new(part, i), ($key)(i as usize)); }
                } else {
                    for i in j.range.clone() { emit(Row::new(part, i as u32), ($key)(i)); }
                }
                return;
            }};
        }
        match self.0.as_slice() {
            [(Piece::Code(c0), 0), (Piece::Code(c1), s1)] => {
                let (a, b) = (&c0.ids[part][..], &c1.ids[part][..]);
                visit!(|i: usize| u64::from(a[i]) | (u64::from(b[i]) << s1));
            }
            [(Piece::Raw(c0, lo0), 0), (Piece::Raw(c1, lo1), s1)] => {
                let left = &batches[part].page(*c0).values;
                let right = &batches[part].page(*c1).values;
                macro_rules! pair {
                    ($a:expr, $b:expr) => {{
                        let (a, b) = (&$a[..], &$b[..]);
                        visit!(|i: usize| i64::from(a[i]).abs_diff(*lo0) | (i64::from(b[i]).abs_diff(*lo1) << s1));
                    }};
                }
                macro_rules! second {
                    ($a:expr) => {
                        match right {
                            Numbers::Byte(b) => pair!($a, b),
                            Numbers::Short(b) => pair!($a, b),
                            Numbers::Int(b) => pair!($a, b),
                            Numbers::Long(_) => {}
                        }
                    };
                }
                match left {
                    Numbers::Byte(a) => second!(a),
                    Numbers::Short(a) => second!(a),
                    Numbers::Int(a) => second!(a),
                    Numbers::Long(_) => {}
                }
            }
            [(Piece::Code(c0), 0), (Piece::Minute(mc), s1), (Piece::Code(c2), s2)] => {
                let (a, b) = (&c0.ids[part][..], &c2.ids[part][..]);
                let mp = batches[part].page(*mc);
                let nonneg = mp.bounds.is_some_and(|(lo, _)| lo >= 0);
                macro_rules! run_min {
                    ($minute:expr) => {
                        visit!(|i: usize| u64::from(a[i]) | (($minute)(i) << s1) | (u64::from(b[i]) << s2))
                    };
                }
                match &mp.values {
                    Numbers::Int(ts) if nonneg => {
                        let ts = &ts[..];
                        run_min!(|i: usize| u64::from(((ts[i] as u32) % 3600) / 60));
                    }
                    Numbers::Int(ts) => run_min!(|i: usize| i64::from(ts[i]).div_euclid(60).rem_euclid(60) as u64),
                    Numbers::Long(ts) if nonneg => run_min!(|i: usize| ((ts[i] as u64) % 3600) / 60),
                    Numbers::Long(ts) => run_min!(|i: usize| ts[i].div_euclid(60).rem_euclid(60) as u64),
                    _ => {}
                }
            }
            _ => {}
        }
        for row in j.iter() { emit(row, self.get(batches, row)); }
    }
}

/// Keep the first row of a run for stable tie-breaking. Only count-only
/// plans can fold adjacent equal keys without inspecting any payloads.
fn scatter_packed(packed: &Packed<'_>, batches: &[Batch], j: &Work, counts_only: bool, parts: &mut [Vec<Entry>]) {
    let mask = parts.len() - 1;
    let mut emit = |k, row, weight| {
        let hash = mix64(k);
        parts[hash as usize & mask].push(Entry { hash, row, weight });
    };
    if !counts_only {
        packed.visit(batches, j, |row, k| emit(k, row, 1));
        return;
    }
    let mut pending = None;
    packed.visit(batches, j, |row, k| {
        if let Some((prev, first, n)) = &mut pending {
            if k == *prev {
                *n += 1;
                return;
            }
            emit(*prev, *first, *n);
        }
        pending = Some((k, row, 1));
    });
    if let Some((k, first, n)) = pending { emit(k, first, n); }
}

fn partition(keys: &[Scalar], batches: &[Batch], jobs: &[Work], repeated: Option<usize>, counts_only: bool) -> Partitioned {
    let rows = jobs.iter().map(|j| j.range.len()).sum::<usize>();
    let packed = Packed::build(keys, batches);
    let slots = rows.div_ceil(if packed.is_some() { 32_768 } else { 65_536 }).clamp(1, 1024).next_power_of_two();
    let mask = slots - 1;
    let pages = pool::collect_parallel(jobs.len(), |i| {
        let j = &jobs[i];
        let reserve = if repeated.is_some() { 0 } else { j.range.len().div_ceil(slots) };
        let mut parts: Vec<Vec<Entry>> = (0..slots).map(|_| Vec::with_capacity(reserve + reserve / 8)).collect();
        if repeated.is_none() && let Some(packed) = &packed {
            scatter_packed(packed, batches, j, counts_only, &mut parts);
            return parts;
        }
        let pair = match keys {
            [Scalar::Number(a, _), Scalar::Number(b, _)] if packed.is_none() => {
                let batch = &batches[j.part];
                Some((&batch.page(*a).values, &batch.page(*b).values))
            }
            _ => None,
        };
        let mut emit = |row: Row, weight| {
            let hash = if let Some(packed) = &packed {
                // mix64 is a permutation of u64, so full hash equality
                // implies full key equality only on this path.
                mix64(packed.get(batches, row))
            } else if let Some((a, b)) = pair {
                let i = row.offset();
                crate::fast_hash::mix128((a.get(i) as u64 as u128) << 64 | b.get(i) as u64 as u128)
            } else {
                let mut hash = 0u64;
                for key in keys {
                    hash = hash.rotate_left(19).wrapping_mul(0x517c_c1b7_2722_0a95)
                        ^ key.at(batches, row).hash64();
                }
                hash
            };
            parts[hash as usize & mask].push(Entry { hash, row, weight });
        };
        if let Some(c) = repeated
            && let page = batches[j.part].page(c)
            && page.text.as_ref().unwrap().len() <= j.range.len() * 2
        {
            for (count, row) in frequencies(page, j) {
                if count > 0 { emit(row, count); }
            }
        } else {
            for row in j.iter() { emit(row, 1); }
        }
        parts
    });
    Partitioned { slots, pages, exact: packed.is_some() }
}

fn distinct(key: &Scalar, batches: &[Batch], jobs: &[Work]) -> i64 {
    if let Some(ids) = codes(key, batches) {
        return dense::distinct(ids, jobs);
    }
    if let Scalar::Number(c, _) = key {
        // Partition by a mixed prefix but retain the complete integer key.
        let n = jobs.iter().map(|j| j.range.len()).sum::<usize>();
        let slots = n.div_ceil(65_536).clamp(1, 512).next_power_of_two();
        let pages = pool::collect_parallel(jobs.len(), |i| {
            let job = &jobs[i];
            let values = &batches[job.part].page(*c).values;
            let size = job.range.len().div_ceil(slots);
            let mut buckets: Vec<Vec<u64>> = (0..slots).map(|_| Vec::with_capacity(size + size / 8)).collect();
            for row in job.iter() {
                let k = values.get(row.offset()) as u64;
                buckets[(mix64(k) >> 32) as usize & (slots - 1)].push(k);
            }
            buckets
        });
        return pool::collect_parallel(slots, |i| {
            // Use different hash bits for partitioning and table probing.
            let mut seen = crate::fast_hash::FlatGroupTable::<u64>::with_capacity((n / slots / 8).clamp(64, 65_536));
            let mut count = 0;
            for page in &pages {
                for &k in &page[i] { count += i64::from(seen.insert_or_get(k).1); }
            }
            count
        }).into_iter().sum();
    }
    let repeated = match key { Scalar::Text(c) | Scalar::Host(c) => Some(*c), _ => None };
    let parts = partition(std::slice::from_ref(key), batches, jobs, repeated, true);
    pool::collect_parallel(parts.slots, |i| {
        let mut seen = FastHashSet::default();
        for entry in parts.entries(i) { seen.insert(key.at(batches, entry.row)); }
        seen.len() as i64
    }).into_iter().sum()
}

/// Slots contain group IDs only. Hash matches always compare actual keys,
/// including string bytes from different partition-local dictionaries.
struct Groups {
    slots: Vec<u32>,
    groups: Vec<Entry>,
}

impl Groups {
    fn new(n: usize) -> Self {
        let initial = n.clamp(128, 262_144).next_power_of_two();
        Self { slots: vec![u32::MAX; 2 * initial], groups: Vec::with_capacity(initial) }
    }

    fn insert(&mut self, entry: Entry, keys: &[Scalar], batches: &[Batch]) -> usize {
        if self.groups.len() * 4 >= self.slots.len() * 3 {
            let mut new = vec![u32::MAX; self.slots.len() * 2];
            let mask = new.len() - 1;
            for (id, g) in self.groups.iter().enumerate() {
                let mut pos = (g.hash >> 16) as usize & mask;
                while new[pos] != u32::MAX { pos = (pos + 1) & mask; }
                new[pos] = id as u32;
            }
            self.slots = new;
        }
        let mask = self.slots.len() - 1;
        let mut pos = (entry.hash >> 16) as usize & mask;
        loop {
            let id = self.slots[pos];
            if id == u32::MAX {
                let id = self.groups.len();
                self.slots[pos] = id as u32;
                self.groups.push(entry);
                return id;
            }
            let g = &mut self.groups[id as usize];
            if g.hash == entry.hash && keys.iter().all(|k| k.at(batches, g.row) == k.at(batches, entry.row)) {
                g.weight += entry.weight;
                g.row = g.row.min(entry.row);
                return id as usize;
            }
            pos = (pos + 1) & mask;
        }
    }
}

enum State<'a> {
    Key,
    Count,
    Distinct(FastHashSet<(usize, Cell<'a>)>, Vec<i64>),
    IntegerDistinct(FlatGroupTable<u128>, Vec<i64>),
    Total(Vec<i128>),
    Extreme(Vec<Row>),
}

#[derive(Clone, Copy)]
enum Metric<'a> {
    Cell(Cell<'a>),
    Mean(f64),
}

impl Metric<'_> {
    fn compare(self, other: Self) -> Ordering {
        match (self, other) {
            (Self::Cell(a), Self::Cell(b)) => a.cmp(&b),
            (Self::Mean(a), Self::Mean(b)) => a.total_cmp(&b),
            _ => unreachable!("one type per output field"),
        }
    }

    fn output(self, field: &Field) -> Result<SqlValue> {
        match self {
            Self::Cell(Cell::Number(n)) if matches!(field, Field::Sum(_)) => Ok(sum(1, n, false)),
            Self::Cell(v) => v.output(),
            Self::Mean(v) => Ok(SqlValue::Double(v)),
        }
    }
}

struct Winner<'a> {
    row: Row,
    values: Vec<Metric<'a>>,
}

fn compare_by(plan: &Plan, mut field: impl FnMut(usize) -> Ordering, a: Row, b: Row) -> Ordering {
    for &(col, desc) in &plan.order {
        let cmp = field(col);
        if cmp != Ordering::Equal { return if desc { cmp.reverse() } else { cmp }; }
    }
    a.cmp(&b)
}

fn reduce<'a>(plan: &Plan, batches: &'a [Batch], entries: impl Iterator<Item = Entry>, n: usize, exact: bool) -> Vec<Winner<'a>> {
    reduce_with(plan, batches, entries, n, exact, |x, row| x.at(batches, row))
}

// Point reads and full pages share the same accumulator and output semantics.
fn reduce_with<'a>(
    plan: &Plan, batches: &'a [Batch], entries: impl Iterator<Item = Entry>, n: usize, exact: bool,
    value_at: impl Fn(&Scalar, Row) -> Cell<'a>,
) -> Vec<Winner<'a>> {
    if n == 0 { return Vec::new(); }
    let mut groups = Groups::new(n);
    let mut states: Vec<_> = plan.fields.iter().map(|f| match f {
        Field::Key(_) => State::Key,
        Field::Count => State::Count,
        Field::Distinct(Scalar::Number(_, _) | Scalar::Code(..)) => State::IntegerDistinct(FlatGroupTable::with_capacity((n / 4).clamp(64, 65_536)), Vec::new()),
        Field::Distinct(_) => State::Distinct(FastHashSet::default(), Vec::new()),
        Field::Sum(_) | Field::Avg(_) => State::Total(Vec::new()),
        Field::Min(_) | Field::Max(_) => State::Extreme(Vec::new()),
    }).collect();
    let active: Vec<_> = plan.fields.iter().enumerate()
        .filter(|(_, f)| !matches!(f, Field::Key(_) | Field::Count)).collect();
    for e in entries {
        let id = groups.insert(e, if exact { &[] } else { &plan.keys }, batches);
        for &(i, f) in &active {
            let input = f.input().unwrap();
            let x = value_at(input, e.row);
            match &mut states[i] {
                State::Total(values) => {
                    if id == values.len() { values.push(0); }
                    values[id] += x.number() * i128::from(e.weight);
                }
                State::Distinct(seen, counts) => {
                    if id == counts.len() { counts.push(0); }
                    counts[id] += i64::from(seen.insert((id, x)));
                }
                State::IntegerDistinct(seen, counts) => {
                    if id == counts.len() { counts.push(0); }
                    // Addition by a fixed offset is injective modulo 2^64.
                    let pair = (id as u128) << 64 | u128::from(x.number() as u64);
                    counts[id] += i64::from(seen.insert_or_get(pair).1);
                }
                State::Extreme(rows) => {
                    if id == rows.len() {
                        rows.push(e.row);
                    } else {
                        let old = value_at(input, rows[id]);
                        if if matches!(f, Field::Min(_)) { x < old } else { x > old } {
                            rows[id] = e.row;
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    let values = |id: usize, i: usize| {
        let g = &groups.groups[id];
        let f = &plan.fields[i];
        let cell = match &states[i] {
            State::Key => f.input().unwrap().at(batches, g.row),
            State::Count => Cell::Number(g.weight as i128),
            State::Total(v) if matches!(f, Field::Avg(_)) => return Metric::Mean(v[id] as f64 / g.weight as f64),
            State::Total(v) => Cell::Number(v[id]),
            State::Distinct(_, v) | State::IntegerDistinct(_, v) => Cell::Number(v[id] as i128),
            State::Extreme(rows) => value_at(f.input().unwrap(), rows[id]),
        };
        Metric::Cell(cell)
    };
    let mut ids: Vec<_> = (0..groups.groups.len()).filter(|&i| {
        plan.having.is_none_or(|(op, v)| compare(op, groups.groups[i].weight as i64, v))
    }).collect();
    take_best(&mut ids, plan.skip.saturating_add(plan.take), |&a, &b| {
        compare_by(plan, |i| values(a, i).compare(values(b, i)), groups.groups[a].row, groups.groups[b].row)
    });
    ids.into_iter().map(|id| Winner {
        row: groups.groups[id].row,
        values: (0..plan.fields.len()).map(|i| values(id, i)).collect(),
    }).collect()
}

fn ensure_measures(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], jobs: &[Work],
    live: &[usize], deferred: &mut Vec<usize>, sizes: &[bool],
) -> Result<()> {
    if deferred.is_empty() { return Ok(()); }
    for &c in deferred.iter() {
        if sizes[c] { store.fetch_view(batches, &[c], live, true)?; }
    }
    store.fetch(batches, deferred, live)?;
    let n: usize = jobs.iter().map(|j| j.range.len()).sum();
    if n > 0 {
        let dense = n >= store.rows.iter().sum::<usize>().div_ceil(20);
        for f in &plan.fields {
            if let Field::Distinct(Scalar::Number(c, _) | Scalar::Text(c) | Scalar::Conditional(_, c)) = f
                && deferred.contains(c)
            {
                let categorical = store.columns[*c].1 && batches.iter().all(|b| {
                    b.pages[*c].as_ref().and_then(|p| p.text.as_ref()).is_some_and(|d| d.len() <= 256)
                });
                store.encode(batches, *c, dense || categorical, false);
            }
        }
    }
    deferred.clear();
    Ok(())
}

fn grouped(store: &mut Archive, plan: &Plan, batches: &mut [Batch], prep: Prepared) -> Result<Vec<Vec<SqlValue>>> {
    let Prepared { jobs, live, mut deferred, sizes } = prep;
    // If a base column is a group key, adding a constant to that same
    // column cannot refine the grouping. Keep the expressions for output.
    let mut keys = Vec::new();
    for key in &plan.keys {
        if matches!(key, Scalar::Literal(_)) { continue; }
        if let Scalar::Number(i, _) | Scalar::Code(i, _) = key
            && keys.iter().any(|k| matches!(k, Scalar::Number(j, _) | Scalar::Code(j, _) if i == j))
        {
            continue;
        }
        keys.push(key.clone());
    }
    // Count-ranked pages can apply OFFSET before reading measures. Other
    // plans still need a global merge before dropping the skipped groups.
    let mut skip = plan.skip;
    let winners = if let Some(prefix) = rank::prefix(&keys, plan, batches, &jobs) {
        vec![prefix]
    } else if let Some(top) = rank::narrow(&keys, plan, batches, &jobs) {
        vec![top]
    } else if let Some(rows) = rank::wide_pairs(&keys, store, plan, batches, &jobs, &deferred, &sizes)? {
        skip = 0;
        vec![rows]
    } else if keys.len() >= 2 && plan.fields.iter().any(|f| matches!(f, Field::Distinct(_)))
        && { ensure_measures(store, plan, batches, &jobs, &live, &mut deferred, &sizes)?; true }
        && let Some(rows) = dense::compound_distinct(&keys, plan, batches, &jobs)
    {
        vec![rows]
    } else if let [key] = keys.as_slice()
        && let Some(rows) = dense::time_counts(key, plan, batches, &jobs)
    {
        vec![rows]
    } else if let [key] = keys.as_slice()
        && codes(key, batches).is_some()
        && { ensure_measures(store, plan, batches, &jobs, &live, &mut deferred, &sizes)?; true }
        && let Some(ids) = codes(key, batches)
        && let Some(rows) = dense::grouped(plan, batches, &jobs, ids)
    {
        rows
    } else if let [key] = keys.as_slice()
        && matches!(key, Scalar::Host(_) | Scalar::Text(_))
        && { ensure_measures(store, plan, batches, &jobs, &live, &mut deferred, &sizes)?; true }
        && let Some(rows) = dictionary::grouped(store, key, plan, batches, &jobs)
    {
        vec![rows]
    } else {
        let candidates = if deferred.is_empty() { None } else { rank::replay_candidates(&keys, plan, batches, &jobs) };
        let parts = candidates.unwrap_or_else(|| partition(&keys, batches, &jobs, repeated_input(plan), rank::just_counts(plan)));
        if let Some(top) = rank::counts(store, plan, batches, &parts, &deferred, &sizes)? {
            skip = 0;
            vec![top]
        } else {
            ensure_measures(store, plan, batches, &jobs, &live, &mut deferred, &sizes)?;
            pool::collect_parallel(parts.slots, |slot| {
                reduce(plan, batches, parts.entries(slot), parts.len(slot), parts.exact)
            })
        }
    };
    output_groups(store, plan, winners, skip)
}

fn output_groups(store: &mut Archive, plan: &Plan, winners: Vec<Vec<Winner<'_>>>, skip: usize) -> Result<Vec<Vec<SqlValue>>> {
    let mut rows: Vec<_> = winners.into_iter().flatten().collect();
    let cmp = |a: &Winner<'_>, b: &Winner<'_>| {
        compare_by(plan, |i| a.values[i].compare(b.values[i]), a.row, b.row)
    };
    take_best(&mut rows, skip.saturating_add(plan.take), cmp);
    rows.sort_unstable_by(cmp);
    let mut projected = Vec::new();
    let mut fields: Vec<_> = plan.fields[..plan.metadata.len()].iter().filter_map(|f| match f {
        Field::Key(Scalar::Code(c, _) | Scalar::ConditionalCode { col: c, .. }) => Some(*c), _ => None,
    }).collect();
    if !fields.is_empty() && rows.len().saturating_sub(skip) > 32 {
        fields.sort_unstable();
        fields.dedup();
        let mut parts: Vec<_> = rows.iter().skip(skip).map(|r| r.row.part()).collect();
        parts.sort_unstable();
        parts.dedup();
        projected = store.batches();
        store.fetch(&mut projected, &fields, &parts)?;
    }
    rows.into_iter().skip(skip).map(|r| {
        r.values.into_iter().zip(&plan.fields).take(plan.metadata.len()).map(|(v, f)| {
            let (c, delta) = match f {
                Field::Key(Scalar::Code(c, delta)) => (*c, *delta),
                Field::Key(Scalar::ConditionalCode { col, empty, .. }) => {
                    if matches!(v, Metric::Cell(Cell::Number(id)) if id == i128::from(*empty)) {
                        return Ok(SqlValue::Varchar(String::new()));
                    }
                    (*col, 0)
                }
                _ => return v.output(f),
            };
            if projected.is_empty() {
                return match store.gather(r.row, c)? {
                    SqlValue::BigInt(v) => v.checked_add(delta).map(SqlValue::BigInt).ok_or("BIGINT overflow".into()),
                    value => Ok(value),
                };
            }
            let x = if store.columns[c].1 { Scalar::Text(c) } else { Scalar::Number(c, delta) };
            x.at(&projected, r.row).output()
        }).collect()
    }).collect()
}

/// Count a single numeric predicate directly. Building a list of matching
/// row IDs would add a store for each input even though no column is gathered.
fn count_comparison(page: &Page, range: Range<usize>, op: BinaryOp, v: i64) -> usize {
    if let Some(all) = constant_test(page, &Test::Compare(op, v)) {
        return if all { range.len() } else { 0 };
    }
    if let Numbers::Byte(xs) = &page.values && matches!(op, BinaryOp::Eq | BinaryOp::NotEq)
        && !page.blocks.is_empty()
    {
        // Combine neighboring undecided blocks into one vector scan.
        // Constant blocks and disjoint ranges need no payload access.
        let mut count = 0;
        let mut pending = range.start;
        let first = range.start / BLOCK_ROWS;
        let blocks = &page.blocks[first..range.end.div_ceil(BLOCK_ROWS)];
        for (at, &(lo, hi)) in blocks.iter().enumerate() {
            if lo != hi && (lo..=hi).contains(&v) { continue; }
            let i = first + at;
            let start = (i * BLOCK_ROWS).max(range.start);
            if start > pending {
                count += simd::count_cmp_u8(&xs[pending..start], BinaryOp::Eq, v);
            }
            pending = ((i + 1) * BLOCK_ROWS).min(range.end);
            if lo == v { count += pending - start; }
        }
        if pending < range.end {
            count += simd::count_cmp_u8(&xs[pending..range.end], BinaryOp::Eq, v);
        }
        return if op == BinaryOp::Eq { count } else { range.len() - count };
    }
    let scan = |r: Range<usize>| match &page.values {
        Numbers::Byte(xs) => simd::count_cmp_u8(&xs[r], op, v),
        Numbers::Short(xs) => simd::count_cmp_i16(&xs[r], op, v),
        Numbers::Int(xs) => simd::count_cmp_i32(&xs[r], op, v),
        Numbers::Long(xs) => simd::count_cmp_i64(&xs[r], op, v),
    };
    if page.blocks.is_empty() { return scan(range); }
    let test = Test::Compare(op, v);
    (range.start..range.end).step_by(BLOCK_ROWS).map(|start| {
        let end = (start + BLOCK_ROWS).min(range.end);
        match range_test(page.blocks[start / BLOCK_ROWS], &test) {
            Some(true) => end - start,
            Some(false) => 0,
            None => scan(start..end),
        }
    }).sum()
}

fn count_only(store: &mut Archive, plan: &Plan, batches: &mut [Batch]) -> Result<Option<Vec<Vec<SqlValue>>>> {
    let [(c, test @ Test::Compare(op, v))] = plan.filters.as_slice() else { return Ok(None) };
    if !plan.keys.is_empty() || !plan.fields.iter().all(|f| matches!(f, Field::Count)) {
        return Ok(None);
    }
    // A partition entirely on either side of the predicate contributes
    // its manifest length or zero. Only ambiguous ranges need a scan.
    let mut scan: Vec<_> = (0..batches.len()).collect();
    let mut known = 0;
    if *op == BinaryOp::Eq && let Some(mask) = store.possible_parts(*c, std::slice::from_ref(v))? {
        scan.retain(|&p| mask[p]);
    }
    if let Some(bounds) = store.column_ranges(*c) {
        scan.retain(|&p| match range_test(bounds[p], test) {
            Some(true) => { known += batches[p].len; false }
            Some(false) => false,
            None => true,
        });
    }
    let use_runs = scan.len() * 2 >= batches.len()
        && store.index.as_ref().is_some_and(|i| i.columns[*c] & super::index::RUNS != 0);
    let learned = store.byte_runs(*c, &scan)?;
    if !use_runs && learned.is_none() { store.fetch(batches, &[*c], &scan)?; }
    let matched: usize = if use_runs && store.index.as_ref().unwrap().columns[*c] & super::index::EXCEPTIONS != 0 {
        store.map_exceptions(*c, &scan, |_, common, values, implicit| {
            let hits = simd::count_cmp_u8(values, *op, *v);
            if compare(*op, i64::from(common), *v) { hits + implicit } else { hits }
        })?.into_iter().sum()
    } else if use_runs || learned.is_some() {
        let runs = match learned { Some(runs) => runs, None => store.read_runs(*c)? };
        let chunks = runs.chunks(&scan);
        pool::collect_parallel(chunks.len(), |i| {
            let (_, mut start, data) = chunks[i];
            if matches!(op, BinaryOp::Eq | BinaryOp::NotEq) && let Ok(value) = i32::try_from(*v) {
                // Adjacent exclusive ends give independent lengths. Keep
                // the comparison fixed so the dense loop can vectorize.
                let mut hits = if data[0].value == value { data[0].end - start } else { 0 };
                for pair in data.windows(2) {
                    hits += if pair[1].value == value { pair[1].end - pair[0].end } else { 0 };
                }
                return (if *op == BinaryOp::Eq { hits } else { data.last().unwrap().end - start - hits }) as usize;
            }
            let mut n = 0;
            for r in data {
                if compare(*op, i64::from(r.value), *v) { n += r.end - start; }
                start = r.end;
            }
            n as usize
        }).into_iter().sum()
    } else if let [p] = scan.as_slice() {
        let b = &batches[*p];
        pool::map_chunks(b.len, BLOCK_ROWS, 65_536, pool::query_threads(0), |range| {
            count_comparison(b.page(*c), range, *op, *v)
        }).into_iter().sum()
    } else {
        pool::collect_parallel(scan.len(), |i| {
            let b = &batches[scan[i]];
            count_comparison(b.page(*c), 0..b.len, *op, *v)
        }).into_iter().sum()
    };
    let n = known + matched;
    let rows = if plan.skip != 0 || plan.having.is_some_and(|(op, v)| !compare(op, n as i64, v)) {
        Vec::new()
    } else {
        vec![vec![SqlValue::BigInt(n as i64); plan.metadata.len()]]
    };
    Ok(Some(rows))
}

pub(super) fn query(store: &mut Archive, plan: &mut Plan) -> Result<SqlResult> {
    if plan.take == 0 { return Ok(SqlResult { fields: plan.metadata.clone(), rows: Vec::new() }); }
    // When every input comes from the manifest or complete partition
    // statistics, the reducer needs one extent per partition and no
    // page or equality-code slots. Keep its HAVING and overflow checks.
    if plan.aggregate && plan.keys.is_empty() && plan.filters.is_empty()
        && plan.fields.iter().all(|f| match f {
            Field::Count | Field::Key(Scalar::Literal(_)) => true,
            Field::Sum(Scalar::Number(..)) | Field::Avg(Scalar::Number(..)) => store.statistics.is_some(),
            Field::Min(Scalar::Number(..)) | Field::Max(Scalar::Number(..)) => store.index.is_some() || store.statistics.is_some(),
            _ => false,
        })
    {
        let jobs: Vec<_> = store.rows.iter().enumerate().map(|(part, &len)| {
            Work { part, rows: None, range: 0..len }
        }).collect();
        let rows = aggregate(store, plan, &[], &jobs)?;
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    let mut batches = store.batches();
    if let Some(rows) = limited::text_groups(store, plan)? {
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    if let Some(rows) = count_only(store, plan, &mut batches)? {
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    if let Some(groups) = dense::filtered_counts(store, plan, &mut batches)? {
        let rows = output_groups(store, plan, vec![groups], plan.skip)?;
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    if let Some(groups) = dense::run_lengths(store, plan, &mut batches)? {
        let rows = output_groups(store, plan, vec![groups], plan.skip)?;
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    if !plan.aggregate && let Some(best) = ordered::top(store, plan, &mut batches)? {
        let rows = materialize(store, plan, &mut batches, best)?;
        return Ok(SqlResult { fields: plan.metadata.clone(), rows });
    }
    // An empty-string predicate on a transformed dictionary key can
    // be applied once per spelling, after counting the raw IDs. If the
    // reduction is unsupported, prepare the ordinary filtered scan.
    if let [key @ Scalar::Host(c)] = &plan.keys[..]
        && let [(col, Test::Text(value, true))] = &plan.filters[..]
        && c == col && value.is_empty()
    {
        let parts: Vec<_> = (0..batches.len()).collect();
        store.fetch(&mut batches, &[*c], &parts)?;
        let mut jobs = Vec::new();
        let workers = pool::query_threads(0);
        for (part, batch) in batches.iter().enumerate() {
            split_jobs(&mut jobs, part, batch.len, None, batches.len(), workers);
        }
        if let Some(rows) = dictionary::grouped(store, key, plan, &batches, &jobs) {
            let rows = output_groups(store, plan, vec![rows], plan.skip)?;
            return Ok(SqlResult { fields: plan.metadata.clone(), rows });
        }
    }
    let mut selected = vec![None; batches.len()];
    if store.index.is_some() || !raw_prefix(store, plan, &mut batches, &mut selected)? {
        store.indexed_keys(plan, &mut batches, &mut selected)?;
    }
    let prep = prepare(store, plan, &mut batches, (0..store.rows.len()).collect(), selected)?;
    let rows = if !plan.aggregate {
        let best = best_rows(plan, &batches, &prep.jobs);
        materialize(store, plan, &mut batches, best)?
    } else if plan.keys.is_empty() {
        aggregate(store, plan, &batches, &prep.jobs)?
    } else {
        grouped(store, plan, &mut batches, prep)?
    };
    Ok(SqlResult { fields: plan.metadata.clone(), rows })
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_distinct_scans_runtime_codes_but_can_use_a_complete_dense_index() {
        use super::{Archive, SqlValue::BigInt, dense::DISTINCT_SCANS};
        use crate::{Column, Value, storage};
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("columns"), "KrustColumns1 events\n40000 40000\nvisitor long\n").unwrap();
        for part in 0..2 {
            let path = root.join(part.to_string());
            fs::create_dir(&path).unwrap();
            // Wide, repeated values force canonicalization with a dense
            // domain. Only the index built during load can certify a count.
            let values = (0..40_000).map(|i| i64::from(i % 400 + part * 100) * 1_000_000).collect();
            fs::write(path.join("0"), storage::encode(&Value::Vector(Column::Longs(values))).unwrap()).unwrap();
        }
        let sql = "SELECT COUNT(DISTINCT visitor) FROM events";
        for indexed in [false, true] {
            if indexed { Archive::build_index(root).unwrap(); }
            let mut db = Archive::open(root, 400_000).unwrap();
            DISTINCT_SCANS.set(0);
            for pass in 1..=3 {
                assert_eq!(db.query(sql).unwrap().rows, vec![vec![BigInt(500)]]);
                assert!(db.codes.contains_key(&0));
                assert_eq!(DISTINCT_SCANS.get(), if indexed { 0 } else { pass });
            }
        }
    }

    #[test]
    fn byte_counts_merge_ambiguous_blocks_and_clip_both_ends() {
        use super::{BinaryOp, Numbers, Page, count_comparison, BLOCK_ROWS};
        let mut data = vec![7u8; 9 * BLOCK_ROWS + 47];
        for (i, byte) in data.iter_mut().enumerate() {
            if matches!(i / BLOCK_ROWS, 1 | 2 | 3 | 5 | 8 | 9) {
                *byte = (i % 13) as u8;
            } else if i / BLOCK_ROWS == 4 {
                *byte = 0;
            }
        }
        let page = Page::from_validated(Numbers::Byte(data.clone().into()), None);
        for range in [0..data.len(), 77..data.len() - 10, 1021..2177, (8 * BLOCK_ROWS)..data.len(), 2..2] {
            for v in [-1i64, 0, 1, 7, 12, 13, 255, 256] {
                let count = data[range.clone()].iter().filter(|&&b| i64::from(b) == v).count();
                assert_eq!(count_comparison(&page, range.clone(), BinaryOp::Eq, v), count);
                assert_eq!(count_comparison(&page, range.clone(), BinaryOp::NotEq, v), range.len() - count);
            }
        }
    }

    use super::{Arc, Batch, Groups, Numbers, Page, Partitioned, Row, Scalar, Tagged, Work, job_step};

    #[test]
    fn sparse_projection_relabels_only_selected_rows_and_checks_id_width() {
        let n = 32_768 * 16;
        let offsets = (0..=32_768).map(|i| i * 2).collect::<Vec<i32>>();
        let bytes = (0..32_768).flat_map(|i| [b'A' + (i % 26) as u8, b'a' + (i / 26 % 26) as u8]).collect::<Vec<_>>();
        let text = super::super::Dictionary { offsets: offsets.into(), bytes: Some(bytes.into()) };
        let ids = (0..n).map(|i| (i / 16) as i32).collect::<Vec<_>>();
        let page = Page { values: Numbers::Int(ids.into()), text: Some(text), bounds: None, blocks: vec![], window: None };
        for count in [0, 1, 255, 256, 32_767, 32_768] {
            let rows: Vec<_> = (0..count).map(|i| i * 16 + 15).collect();
            if count == 32_768 {
                assert!(page.sparse_text(n, &rows).is_none());
                continue;
            }
            let projected = page.sparse_text(n, &rows).unwrap();
            assert_eq!(matches!(projected.values, Numbers::Byte(_)), count <= 255);
            for i in rows {
                assert_eq!(projected.string(i as usize), page.string(i as usize));
                assert_eq!(projected.string(i as usize - 1), b"");
            }
        }
    }

    #[test]
    fn dictionary_frequencies_preserve_first_rows_in_selected_ranges() {
        let ids = [2u8, 0, 1, 2, 1, 1, 0, 0, 2, 1];
        for values in [
            Numbers::Byte(ids.to_vec().into()),
            Numbers::Short(ids.map(i16::from).to_vec().into()),
            Numbers::Int(ids.map(i32::from).to_vec().into()),
            Numbers::Long(ids.map(i64::from).to_vec().into()),
        ] {
            let dict = crate::sql::archive::Dictionary { offsets: vec![0, 1, 2, 3, 4].into(), bytes: None };
            let page = Page { values, text: Some(dict), bounds: None, blocks: vec![], window: None };
            for rows in [None, Some(Arc::new(vec![0, 1, 3, 4, 6, 7, 9]))] {
                for range in [0..0, 1..5, 3..7] {
                    let job = Work { part: 12, rows: rows.clone(), range };
                    let counts = super::frequencies(&page, &job);
                    for (id, &(count, first)) in counts.iter().enumerate() {
                        let mut matches = job.iter().filter(|r| ids[r.offset()] as usize == id);
                        let row = matches.next();
                        assert_eq!(count as usize, usize::from(row.is_some()) + matches.count());
                        assert_eq!(first, row.unwrap_or_default());
                    }
                }
            }
        }
    }

    #[test]
    fn candidate_masks_keep_offsets_for_subranges_and_filtered_rows() {
        let page: Vec<u32> = (0..256).map(|i| (i * 131) % 97).collect();
        let selection: Arc<Vec<u32>> = Arc::new((0..256).step_by(3).collect());
        for rows in [None, Some(selection)] {
            for n in 0..81 {
                let job = Work { part: 7, rows: rows.clone(), range: 3..3 + n };
                for bound in [0, 9, 65, 97] {
                    let mut expected = Vec::new();
                    job.visit_codes(&page, |r, c| if c < bound { expected.push((r, c)); });
                    let mut actual = Vec::new();
                    job.visit_matches(&page, |c| c < bound, |r, c| actual.push((r, c)));
                    assert_eq!(actual, expected);
                }
            }
        }
    }

    #[test]
    fn identical_tags_still_compare_both_raw_columns() {
        let page = |xs: Vec<i64>| Some(Arc::new(Page {
            values: Numbers::Long(xs.into()), text: None, bounds: None, blocks: vec![], window: None,
        }));
        let batches = [Batch {
            len: 4, pages: vec![page(vec![1, 1, 2, 1]), page(vec![7, 8, 7, 7])], codes: vec![None; 2],
        }];
        let keys = [Scalar::Number(0, 0), Scalar::Number(1, -1)];
        let bucket = (0..4).map(|i| Tagged(73, Row::new(0, i))).collect();
        let parts = Partitioned { slots: 2, pages: vec![vec![vec![], bucket]], exact: false };
        let mut groups = Groups::new(parts.len(1));
        for entry in parts.entries(1) {
            assert_eq!(entry.hash as usize & (parts.slots - 1), 1);
            groups.insert(entry, &keys, &batches);
        }
        let result: Vec<_> = groups.groups.iter().map(|g| (g.row.offset(), g.weight)).collect();
        assert_eq!(result, [(0, 2), (1, 1), (2, 1)]);
    }

    #[test]
    fn large_pools_share_the_split_budget_between_partitions() {
        for (parts, workers, expected) in [(100, 192, 200), (100, 4, 100), (1, 4, 4), (3, 10, 12)] {
            let tasks = (0..parts).map(|p| {
                let rows: usize = if p == 99 { 997_497 } else { 1_000_000 };
                rows.div_ceil(job_step(rows, parts, workers))
            }).sum::<usize>();
            assert_eq!(tasks, expected);
        }
        assert_eq!(job_step(5, 1, 192), 8192);
    }
}
