//! Partial reductions for text keys derived from one dictionary. Transform
//! each live dictionary entry once, then merge by actual bytes.
use super::{Batch, BinaryOp, Cell, Field, Metric, Plan, Row, Scalar, Winner, Work, compare, frequencies, host, pool};
use crate::fast_hash::{FastHashMap, FastHashSet};

#[derive(Clone, Copy)]
struct Summary<'a> {
    first: Row,
    count: u32,
    bytes: u64,
    min: &'a [u8],
    max: &'a [u8],
}

impl Summary<'_> {
    fn combine(&mut self, other: Self, min: bool, max: bool) {
        self.first = self.first.min(other.first);
        self.count += other.count;
        self.bytes += other.bytes;
        if min { self.min = self.min.min(other.min); }
        if max { self.max = self.max.max(other.max); }
    }
}

type Groups<'a> = FastHashMap<&'a [u8], Summary<'a>>;

fn merge<'a>(parts: Vec<Groups<'a>>, plan: &Plan, min: bool, max: bool) -> Vec<Summary<'a>> {
    // If no partial count reaches ceil(required / parts), the total cannot
    // reach required either. Probe all parts for each qualifying candidate,
    // including partial counts below the cutoff. This remains exact.
    let required = match plan.having {
        Some((BinaryOp::Gt, n)) => n.saturating_add(1),
        Some((BinaryOp::GtEq | BinaryOp::Eq, n)) => n,
        _ => 0,
    };
    let mut groups = Groups::default();
    if required > parts.len() as i64 {
        let cutoff = (required as u64).div_ceil(parts.len() as u64);
        let mut candidates = FastHashSet::default();
        for part in &parts {
            for (&key, g) in part {
                if u64::from(g.count) >= cutoff { candidates.insert(key); }
            }
        }
        let entries: usize = parts.iter().map(Groups::len).sum();
        if candidates.len().saturating_mul(parts.len()) <= entries {
            return candidates.into_iter().map(|key| {
                parts.iter().filter_map(|p| p.get(key).copied()).reduce(|mut a, b| {
                    a.combine(b, min, max);
                    a
                }).expect("candidate has at least one partial")
            }).collect();
        }
    }
    groups.reserve(parts.iter().map(Groups::len).max().unwrap_or(0));
    for part in parts {
        for (k, g) in part {
            groups.entry(k).and_modify(|a| a.combine(g, min, max)).or_insert(g);
        }
    }
    groups.into_values().collect()
}

pub(super) fn grouped<'a>(key: &Scalar, plan: &Plan, batches: &'a [Batch], jobs: &[Work]) -> Option<Vec<Winner<'a>>> {
    let (Scalar::Host(col) | Scalar::Text(col)) = key else { return None };
    let mut min = false;
    let mut max = false;
    for field in &plan.fields {
        match field {
            Field::Count | Field::Key(_) => {}
            Field::Avg(Scalar::Length(c)) | Field::Sum(Scalar::Length(c)) if col == c => {}
            Field::Min(Scalar::Text(c)) if col == c => min = true,
            Field::Max(Scalar::Text(c)) if col == c => max = true,
            _ => return None,
        }
    }
    if jobs.is_empty() || jobs.iter().any(|j| batches[j.part].page(*col).text.as_ref().unwrap().len() > j.range.len() * 2) {
        return None;
    }
    let nonempty = plan.filters.iter().any(|(c, t)| c == col && matches!(t, super::Test::Text(s, true) if s.is_empty()));
    let partial = pool::collect_parallel(jobs.len(), |i| {
        let j = &jobs[i];
        let page = batches[j.part].page(*col);
        let dict = page.text.as_ref().unwrap();
        let data = dict.bytes.as_deref().unwrap();
        let offsets = &dict.offsets[..];
        let mut groups = Groups::default();
        groups.reserve((dict.len() / 8).min(32_768));
        // Sorted local dictionaries place entries with the same host next to
        // each other. Coalesce adjacent identical keys before hashing.
        let mut pending: Option<(&[u8], Summary<'_>)> = None;
        let by_host = matches!(key, Scalar::Host(_));
        let mut lines = memchr::memchr_iter(b'\n', if by_host { data } else { &[] });
        let mut next = lines.next().unwrap_or(usize::MAX);
        let mut previous: Option<(&[u8], &[u8])> = None;
        for (id, (count, first)) in frequencies(page, j).into_iter().enumerate() {
            if count == 0 { continue; }
            let v = &data[offsets[id] as usize..offsets[id + 1] as usize];
            if nonempty && v.is_empty() { continue; }
            // The prefix includes the first path separator, so matching
            // it proves authority equality even on unsorted dictionaries.
            let k = if !by_host {
                v
            } else if next < offsets[id + 1] as usize {
                while next < offsets[id + 1] as usize { next = lines.next().unwrap_or(usize::MAX); }
                host(v)
            } else if let Some((name, prefix)) = previous && v.starts_with(prefix) {
                name
            } else {
                previous = crate::ops::text::url_authority(v);
                previous.map_or(v, |(name, _)| name)
            };
            // Each string has i32 offsets, and the archive has < 2^32 rows.
            let g = Summary { first, count, bytes: v.len() as u64 * u64::from(count), min: v, max: v };
            if let Some((pk, pg)) = &mut pending {
                if *pk == k {
                    pg.combine(g, min, max);
                    continue;
                }
                let (old_k, old_g) = pending.replace((k, g)).unwrap();
                groups.entry(old_k).and_modify(|a| a.combine(old_g, min, max)).or_insert(old_g);
            } else {
                pending = Some((k, g));
            }
        }
        if let Some((k, g)) = pending {
            groups.entry(k).and_modify(|a| a.combine(g, min, max)).or_insert(g);
        }
        groups
    });
    let groups = merge(partial, plan, min, max);
    Some(groups.into_iter().filter(|g| {
        plan.having.is_none_or(|(op, n)| compare(op, i64::from(g.count), n))
    }).map(|g| {
        let values = plan.fields.iter().map(|field| match field {
            Field::Key(x) => Metric::Cell(x.at(batches, g.first)),
            Field::Count => Metric::Cell(Cell::Number(i128::from(g.count))),
            Field::Avg(_) => Metric::Mean(g.bytes as f64 / f64::from(g.count)),
            Field::Sum(_) => Metric::Cell(Cell::Number(i128::from(g.bytes))),
            Field::Min(_) => Metric::Cell(Cell::Text(g.min)),
            Field::Max(_) => Metric::Cell(Cell::Text(g.max)),
            _ => unreachable!(),
        }).collect();
        Winner { row: g.first, values }
    }).collect())
}
