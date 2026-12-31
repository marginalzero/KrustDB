//! Bounded text grouping for readers that cannot hold a complete wide
//! dictionary column and the equality tables for all its spellings.
use super::{Archive, BinaryOp, Cell, Field, Metric, Page, Plan, Result, Row, Scalar, SqlValue, Test, Winner, Work, compare, frequencies, host, output_groups, pool};
use crate::fast_hash::FastHashMap;
use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};

struct Input {
    col: usize,
    by_host: bool,
    skip_empty: bool,
    min: bool,
    max: bool,
}

#[derive(Default)]
struct Group {
    count: u32,
    first: Row,
    bytes: u64,
    min: Vec<u8>,
    max: Vec<u8>,
}

impl Group {
    fn add(&mut self, count: u32, first: Row, bytes: u64, lo: &[u8], hi: &[u8], input: &Input) {
        if input.min && (self.count == 0 || lo < self.min.as_slice()) { lo.clone_into(&mut self.min); }
        if input.max && (self.count == 0 || hi > self.max.as_slice()) { hi.clone_into(&mut self.max); }
        if self.count == 0 || first < self.first { self.first = first; }
        self.count += count;
        self.bytes += bytes;
    }
}

impl Input {
    fn workers(store: &Archive) -> usize {
        pool::query_threads(0).min(store.rows.len()).min((store.memory_target >> 29).max(1))
    }

    // Read and release each page on its worker. A complete resident page
    // can be reused, but a projected dictionary cannot replace the input.
    fn scan<T: Send>(
        &self, store: &Archive, init: impl Fn() -> T + Sync,
        visit: impl Fn(&mut T, &[u8], &[u8], u32, Row) + Sync,
    ) -> Result<Vec<T>> {
        let workers = Self::workers(store);
        let next = AtomicUsize::new(0);
        pool::collect_parallel(workers, |_| {
            let mut local = init();
            loop {
                let part = next.fetch_add(1, Ordering::Relaxed);
                if part >= store.rows.len() { break; }
                let rows = store.rows[part];
                let loaded;
                let page = if let Some((cached, _)) = store.pages.get(&(part, self.col))
                    && cached.text.as_ref().is_some_and(|d| d.bytes.is_some())
                {
                    &**cached
                } else {
                    let path = store.root.join(part.to_string()).join(self.col.to_string());
                    // Allocate each payload at its actual size. Repeatedly
                    // growing a large buffer can strand allocator pages.
                    let mut buffer = Arc::default();
                    loaded = Page::load_with_buffer(&path, rows, true, false, Some((&mut buffer, 0)))?;
                    &loaded
                };
                let dict = page.text.as_ref().unwrap();
                let job = Work { part, rows: None, range: 0..rows };
                for (id, (count, first)) in frequencies(page, &job).into_iter().enumerate() {
                    if count == 0 { continue; }
                    let raw = dict.get(id);
                    if self.skip_empty && raw.is_empty() { continue; }
                    let key = if self.by_host { host(raw) } else { raw };
                    visit(&mut local, key, raw, count, first);
                }
            }
            Ok(local)
        }).into_iter().collect()
    }
}

type Groups = FastHashMap<Vec<u8>, Group>;

// A tag can reject a group but cannot prove equality. For an untransformed
// dictionary key, a local spelling is fully represented by its first row
// and frequency. Refine the coarse bounds with more hash bits before
// fetching any strings. Fall back to scanning if either list gets large.
#[derive(Clone, Copy)]
struct Mark {
    tag: u32,
    count: u32,
    row: Row,
}

fn candidate_spellings(
    parts: Vec<Option<Vec<Mark>>>, upper: &[u32], cutoff: u32, top: usize,
) -> Option<(Vec<Mark>, u32)> {
    let mut hot = Vec::new();
    for page in parts {
        for m in page? {
            if upper[m.tag as usize & (upper.len() - 1)] < cutoff { continue; }
            if hot.len() == 65_536 { return None; }
            hot.push(m);
        }
    }
    let mut weights = FastHashMap::<u32, u32>::default();
    for m in &hot { *weights.entry(m.tag).or_default() += m.count; }
    // For a count-ranked page, first try the highest tag totals. These
    // are upper bounds. Only the full strings below can prove a cutoff.
    let threshold = if top > 0 && weights.len() > top {
        let mut totals: Vec<_> = weights.values().copied().collect();
        (*totals.select_nth_unstable(weights.len() - top).1).max(cutoff)
    } else { cutoff };
    hot.retain(|m| weights[&m.tag] >= threshold);
    (hot.len() <= 4096).then_some((hot, threshold))
}

fn gather_groups(store: &Archive, input: &Input, mut marks: Vec<Mark>) -> Result<Groups> {
    // Keep the directory and current block while reading all candidate
    // spellings from a given partition, including with caching disabled.
    marks.sort_unstable_by_key(|m| m.row);
    let parts: Vec<_> = marks.chunk_by(|a, b| a.row.part() == b.row.part()).collect();
    let chunks = pool::collect_parallel(parts.len(), |i| {
        let mut keys = Vec::with_capacity(parts[i].len());
        let p = parts[i][0].row.part();
        store.project(p, input.col, parts[i].iter().map(|m| m.row.offset()), &mut keys)?;
        Ok(keys)
    }).into_iter().collect::<Result<Vec<_>>>()?;
    let mut groups = Groups::default();
    for (m, value) in marks.iter().zip(chunks.into_iter().flatten()) {
        let SqlValue::Varchar(text) = value else { return Err("expected text key".into()) };
        let key = text.as_bytes();
        let group = if let Some(g) = groups.get_mut(key) { g } else { groups.entry(key.to_vec()).or_default() };
        group.add(m.count, m.row, key.len() as u64 * u64::from(m.count), key, key, input);
    }
    Ok(groups)
}

pub(super) fn text_groups(store: &mut Archive, plan: &Plan) -> Result<Option<Vec<Vec<SqlValue>>>> {
    if !plan.aggregate { return Ok(None); }
    let mut keys = plan.keys.iter().filter(|k| !matches!(k, Scalar::Literal(_)));
    let Some(key @ (Scalar::Text(c) | Scalar::Host(c))) = keys.next() else { return Ok(None); };
    if keys.next().is_some() { return Ok(None); }
    let col = *c;
    let by_host = matches!(key, Scalar::Host(_));
    if !by_host && (store.index.is_some() || store.codes.contains_key(&col)) { return Ok(None); }
    // The estimate decides only whether to trade a second scan for memory.
    // Ordinary archived text can require both the strings and an ID map.
    let rows = store.rows.iter().sum::<usize>();
    if rows.saturating_mul(64) <= store.memory_target { return Ok(None); }
    let mut input = Input { col, by_host, skip_empty: !plan.filters.is_empty(), min: false, max: false };
    if !plan.filters.iter().all(|(c, t)| *c == col && matches!(t, Test::Text(v, true) if v.is_empty())) {
        return Ok(None);
    }
    for field in &plan.fields {
        match field {
            Field::Count | Field::Key(Scalar::Literal(_)) => {}
            Field::Key(k) if k == key => {}
            Field::Avg(Scalar::Length(c)) | Field::Sum(Scalar::Length(c)) if *c == col => {}
            Field::Min(Scalar::Text(c)) if *c == col => input.min = true,
            Field::Max(Scalar::Text(c)) if *c == col => input.max = true,
            _ => return Ok(None),
        }
    }
    let cap = plan.take.saturating_add(plan.skip);
    let required = match plan.having {
        Some((BinaryOp::Gt, n)) => n.saturating_add(1),
        Some((BinaryOp::GtEq | BinaryOp::Eq, n)) => n,
        None if (1..=4096).contains(&cap)
            && plan.order.first().is_some_and(|&(i, desc)| desc && plan.fields[i] == Field::Count) => 0,
        _ => return Ok(None),
    };
    if plan.having.is_some() && required <= 1 { return Ok(None); }
    if required > rows as i64 { return Ok(Some(Vec::new())); }
    // A long column of short, repeated strings can still have a small
    // dictionary. Keep the ordinary scan when its files are small.
    let mut physical = 0u64;
    for part in 0..store.rows.len() {
        let path = store.root.join(part.to_string()).join(format!("{col}.str"));
        let Ok(meta) = std::fs::metadata(path) else { break; };
        physical = physical.saturating_add(meta.len());
        if physical > (store.memory_target / 8) as u64 { break; }
    }
    if physical <= (store.memory_target / 8) as u64 { return Ok(None); }
    let width = rows.div_ceil(128).clamp(4096, 262_144).next_power_of_two();
    let bucket = |key: &[u8]| Cell::Text(key).hash64() as usize & (width - 1);
    // Every key in a bucket has at most its total weight. At least one
    // key has the weight of the largest single local spelling, or more.
    // Distinct buckets witness distinct keys even on hash collisions.
    let workers = Input::workers(store);
    let limit = (store.memory_target / 4 / workers / size_of::<Mark>()).min(rows.div_ceil(workers));
    let make = || {
        let mut marks = Vec::new();
        let keep = !by_host && limit >= 1024 && marks.try_reserve_exact(limit).is_ok();
        (vec![(0u32, 0u32); width], keep.then_some(marks))
    };
    let parts = input.scan(store, make, |(bins, marks), key, _, n, row| {
        let tag = Cell::Text(key).hash64() as u32;
        let b = &mut bins[tag as usize & (width - 1)];
        b.0 += n;
        b.1 = b.1.max(n);
        if let Some(list) = marks {
            if list.len() == limit { *marks = None; }
            else { list.push(Mark { tag, count: n, row }); }
        }
    })?;
    let mut upper = vec![0u32; width];
    let mut lower = vec![0u32; width];
    let mut retained = Vec::with_capacity(parts.len());
    for (bins, marks) in parts {
        retained.push(marks);
        for (slot, (total, largest)) in bins.into_iter().enumerate() {
            upper[slot] += total;
            lower[slot] = lower[slot].max(largest);
        }
    }
    let cutoff = if plan.having.is_some() {
        required.max(0) as u32
    } else {
        *lower.select_nth_unstable(width - cap).1
    };
    // An inconclusive bound is not a reason to discard a spelling.
    if cutoff <= 1 { return Ok(None); }
    if upper.iter().all(|&n| n < cutoff) { return Ok(Some(Vec::new())); }
    let top = if plan.having.is_none() { cap } else { 0 };
    let selected = if let Some((marks, threshold)) = candidate_spellings(retained, &upper, cutoff, top) {
        let groups = gather_groups(store, &input, marks)?;
        // A collision can inflate a tag total. All excluded groups are
        // strictly lighter than threshold. If too few exact groups reach
        // it, recompute from the original, conservative bucket bounds.
        let proved = threshold == cutoff || groups.values().filter(|g| g.count >= threshold).count() >= top;
        proved.then_some(groups)
    } else { None };
    let merged = if let Some(groups) = selected { groups } else {
        let parts = input.scan(store, Groups::default, |groups, key, raw, n, row| {
            if upper[bucket(key)] < cutoff { return; }
            let group = if let Some(g) = groups.get_mut(key) { g } else { groups.entry(key.to_vec()).or_default() };
            group.add(n, row, raw.len() as u64 * u64::from(n), raw, raw, &input);
        })?;
        let mut merged = Groups::default();
        for part in parts {
            for (key, g) in part {
                merged.entry(key).or_default().add(g.count, g.first, g.bytes, &g.min, &g.max, &input);
            }
        }
        merged
    };
    let winners = merged.iter().filter(|(_, g)| {
        plan.having.is_none_or(|(op, n)| compare(op, i64::from(g.count), n))
    }).map(|(key, g)| {
        let values = plan.fields.iter().map(|field| match field {
            Field::Key(Scalar::Literal(n)) => Metric::Cell(Cell::Number(i128::from(*n))),
            Field::Key(_) => Metric::Cell(Cell::Text(key)),
            Field::Count => Metric::Cell(Cell::Number(i128::from(g.count))),
            Field::Avg(_) => Metric::Mean(g.bytes as f64 / f64::from(g.count)),
            Field::Sum(_) => Metric::Cell(Cell::Number(i128::from(g.bytes))),
            Field::Min(_) => Metric::Cell(Cell::Text(&g.min)),
            Field::Max(_) => Metric::Cell(Cell::Text(&g.max)),
            _ => unreachable!(),
        }).collect();
        Winner { row: g.first, values }
    }).collect();
    output_groups(store, plan, vec![winners], plan.skip).map(Some)
}
