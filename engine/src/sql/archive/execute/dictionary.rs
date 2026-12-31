//! Partial reductions for text keys derived from one dictionary. Transform
//! each live dictionary entry once, then merge by actual bytes.
use super::{Archive, Batch, BinaryOp, Cell, Field, Metric, Page, Plan, Result, Row, Scalar, Test, Winner, Work, compare, frequencies, host, pool};
use super::super::Dictionary;
use crate::fast_hash::{FastHashMap, FastHashSet};
use std::sync::{Arc, Mutex};

fn selected_ids(page: &Page, rows: &[u32]) -> Vec<usize> {
    let mut ids: Vec<_> = rows.iter().map(|&r| page.values.get(r as usize) as usize).collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

// Keep a sparse dictionary only in the current query. Reuse the row
// codes and replace unreferenced spellings with zero-length spans.
fn selected_text(page: &Page, rows: &[u32]) -> Dictionary {
    let dict = page.text.as_ref().unwrap();
    let ids = selected_ids(page, rows);
    let mut offsets = vec![0; dict.len() + 1];
    let mut bytes = Vec::new();
    let mut next = 0;
    for id in ids {
        offsets[next..=id].fill(bytes.len() as i32);
        next = id + 1;
        bytes.extend_from_slice(dict.get(id));
    }
    offsets[next..].fill(bytes.len() as i32);
    Dictionary { offsets: offsets.into(), bytes: Some(bytes.into()) }
}

/// Bound the number of unindexed text pages held simultaneously by
/// the executor. Fully validate each page before filtering. Group and
/// distinct keys need complete inputs for reusable equality encoding.
pub(super) fn stream_filter(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], live: &mut Vec<usize>,
    selected: &mut [Option<Vec<u32>>], col: usize, test: &Test,
) -> Result<bool> {
    // This estimate chooses between two exact scan strategies. Actual
    // page sizes, including dictionaries, govern cache admission below.
    const ESTIMATED_BYTES_PER_ROW: usize = 32;
    let width = pool::query_threads(0);
    if live.len() <= width || !plan.aggregate || store.index.is_some()
        || plan.filters.iter().filter(|(c, _)| *c == col).count() != 1
    {
        return Ok(false);
    }
    // The preceding filter already paid to load its inputs. A second
    // large dictionary used by only a few rows should not evict them.
    let estimate = live.iter().map(|&p| batches[p].len).sum::<usize>().saturating_mul(ESTIMATED_BYTES_PER_ROW);
    let sparse = matches!(test, Test::Contains(..)) && estimate > store.capacity / 2
        && live.iter().all(|&p| selected[p].as_ref().is_some_and(|v| v.len() <= batches[p].len / 1024));
    if !sparse && estimate <= store.capacity { return Ok(false); }
    let mut inputs = Vec::new();
    for key in &plan.keys { key.inputs(&mut inputs); }
    if inputs.contains(&col) { return Ok(false); }
    let mut bytes = false;
    let mut lengths = false;
    for f in &plan.fields {
        let Some(x) = f.input() else { continue; };
        inputs.clear();
        x.inputs(&mut inputs);
        if !inputs.contains(&col) { continue; }
        if matches!(f, Field::Distinct(_)) { return Ok(false); }
        if matches!(x, Scalar::Length(_)) { lengths = true; } else { bytes = true; }
    }
    // For a scan larger than the page budget, read each missing page
    // on the worker that will use it and drop it there. Avoid displacing
    // other cached inputs with a sequence of one-use dictionaries.
    use std::sync::atomic::{AtomicUsize, Ordering};
    store.tick = store.tick.wrapping_add(1);
    let allowance = store.capacity / live.len() / if sparse { 4 } else { 1 };
    let previous: Vec<_> = live.iter().map(|&p| {
        let cached = store.cached_page((p, col), false, None);
        (cached, Mutex::new(selected[p].take()))
    }).collect();
    let read = |j: usize, buffer: &mut Arc<Vec<u8>>| {
        let p = live[j];
        let len = batches[p].len;
        let before = previous[j].1.lock().unwrap().take();
        let mut partial = false;
        let page = match &previous[j].0 {
            Some(page) => page.clone(),
            None if sparse && store.validated_text[col] => {
                // A previous complete read checked all offsets and UTF-8.
                // Read the distinct requested spellings in physical order,
                // without admitting a partial dictionary into the cache.
                let path = store.root.join(p.to_string()).join(col.to_string());
                let page = Page::load(&path, len, true, true)?;
                let ids = selected_ids(&page, before.as_deref().unwrap());
                partial = true;
                Arc::new(store.project_dictionary(p, col, &page, &ids)?)
            }
            None => {
                let path = store.root.join(p.to_string()).join(col.to_string());
                Arc::new(Page::load_with_buffer(&path, len, true, false, Some((buffer, allowance)))?)
            }
        };
        let rows = match super::constant_test(&page, test) {
            Some(true) => before,
            Some(false) => Some(Vec::new()),
            None => Some(super::select(&page, len, before, test)),
        };
        // Retain small complete dictionaries if the budget permits.
        // Recycled buffers and projected dictionaries never enter the cache.
        if !partial && previous[j].0.is_none() && page.size() <= allowance {
            return Ok::<_, String>((p, rows, Some(page), true));
        }
        if (!bytes && !lengths) || rows.as_ref().is_some_and(Vec::is_empty) {
            return Ok((p, rows, None, false));
        }
        let text = if !bytes {
            Dictionary { offsets: page.text.as_ref().unwrap().offsets.clone(), bytes: None }
        } else if store.constrained && let Some(ids) = &rows && let Some(compact) = page.sparse_text(len, ids) {
            return Ok((p, rows, Some(Arc::new(compact)), false));
        } else if partial {
            return Ok((p, rows, Some(page), false));
        } else if let Some(ids) = &rows && ids.len() < len / 16 {
            selected_text(&page, ids)
        } else {
            return Ok((p, rows, Some(page), false));
        };
        let projected = Page {
            values: page.values.clone(), text: Some(text), bounds: None, blocks: Vec::new(), window: None,
        };
        Ok((p, rows, Some(Arc::new(projected)), false))
    };
    let next = AtomicUsize::new(0);
    let parts = pool::collect_parallel(width, |_| {
        let mut buffer = Arc::default();
        let mut pages = Vec::new();
        loop {
            let j = next.fetch_add(1, Ordering::Relaxed);
            if j >= live.len() { break; }
            pages.push(read(j, &mut buffer)?);
        }
        Ok::<_, String>(pages)
    });
    let mut pages: Vec<_> = parts.into_iter().collect::<Result<Vec<_>>>()?.into_iter().flatten().collect();
    pages.sort_unstable_by_key(|entry| entry.0);
    // As in fetch_inputs, partial scans and failed reads confer no
    // validity. A zero cache budget always requires a full validation.
    if store.capacity > 0 && live.iter().copied().eq(0..batches.len()) {
        store.validated_text[col] = true;
    }
    for (p, rows, data, admit) in pages {
        if admit && let Some(page) = &data && store.reserve(page.size()) {
            store.pages.insert((p, col), (page.clone(), store.tick));
        }
        selected[p] = rows;
        batches[p].pages[col] = data;
    }
    live.retain(|&p| selected[p].as_ref().is_none_or(|r| !r.is_empty()));
    Ok(true)
}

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

pub(super) fn grouped<'a>(
    store: &Archive, key: &Scalar, plan: &Plan, batches: &'a [Batch], jobs: &[Work],
) -> Option<Vec<Winner<'a>>> {
    let (Scalar::Host(col) | Scalar::Text(col)) = key else { return None };
    let sorted = store.index.as_ref().is_some_and(|index| index.columns[*col] & super::super::index::SORTED_TEXT != 0);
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
                if std::ptr::eq(*pk, k) || *pk == k {
                    // Within a sorted run the first and last live IDs are
                    // exact extrema. Separate runs still merge by bytes.
                    if sorted {
                        pg.combine(g, false, false);
                        pg.max = v;
                    } else {
                        pg.combine(g, min, max);
                    }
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
