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

/// A preceding selective predicate can leave just a few rows per page.
/// Validate the full dictionary once, preserving a compact input map
/// for future probes. Only the current query sees the partial payload.
pub(super) fn sparse_nonempty(
    store: &mut Archive, plan: &Plan, batches: &mut [Batch], live: &mut Vec<usize>,
    selected: &mut [Option<Vec<u32>>], col: usize,
) -> Result<bool> {
    use super::super::tiles::SparseCodes;
    if live.is_empty() || !plan.aggregate || !plan.keys.contains(&Scalar::Text(col))
        || plan.filters.iter().filter(|(c, _)| *c == col).count() != 1
        || !live.iter().all(|&p| selected[p].as_ref().is_some_and(|r| r.len() <= batches[p].len / 64))
    {
        return Ok(false);
    }
    store.tick = store.tick.wrapping_add(1);
    // Size individual maps for skew, with the total still charged to
    // the ordinary input cache.
    let budget = (store.capacity / batches.len()).saturating_mul(2);
    let cached: Vec<_> = live.iter().map(|&p| (store.cached_page((p, col), false, None), store.sparse_codes((p, col)))).collect();
    let results = pool::collect_parallel(live.len(), |i| {
        let p = live[i];
        let len = batches[p].len;
        let mut rows = selected[p].as_ref().unwrap().clone();
        if let Some(map) = &cached[i].1 {
            let page = map.select(len, &mut rows);
            if rows.is_empty() { return Ok::<_, String>((rows, None, None)); }
            let ids = selected_ids(&page, &rows);
            let projected = store.project_dictionary(p, col, &page, &ids)?;
            return Ok((rows, Some(Arc::new(projected)), None));
        }
        let page = match &cached[i].0 {
            Some(page) => page.clone(),
            None => {
                let path = store.root.join(p.to_string()).join(col.to_string());
                Arc::new(Page::load(&path, len, true, false)?)
            }
        };
        let input = if cached[i].0.is_none() { SparseCodes::build(&page, len, budget) } else { None };
        rows.retain(|&i| page.length(i as usize) != 0);
        let view = if rows.is_empty() { None } else { Some(Arc::new(page.sparse_text(len, &rows).unwrap())) };
        Ok((rows, view, input))
    });
    for (&p, result) in live.iter().zip(results) {
        let (rows, view, input) = result?;
        if let Some(codes) = input { store.cache_sparse((p, col), codes); }
        selected[p] = Some(rows);
        batches[p].pages[col] = view;
    }
    live.retain(|&p| batches[p].pages[col].is_some());
    Ok(true)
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
    let probe = match test {
        Test::Contains(needle, false) if store.tiled_probe(needle) => Some(needle),
        _ => None,
    };
    if ((live.len() <= width || !plan.aggregate) && probe.is_none()) || store.index.is_some()
        || plan.filters.iter().filter(|(c, _)| *c == col).count() != 1
    {
        return Ok(false);
    }
    // The preceding filter already paid to load its inputs. A second
    // large dictionary used by only a few rows should not evict them.
    let estimate = live.iter().map(|&p| batches[p].len).sum::<usize>().saturating_mul(ESTIMATED_BYTES_PER_ROW);
    let sparse = matches!(test, Test::Contains(..)) && estimate > store.capacity / 2
        && live.iter().all(|&p| selected[p].as_ref().is_some_and(|v| v.len() <= batches[p].len / 1024));
    if !sparse && estimate <= store.capacity && probe.is_none() { return Ok(false); }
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
    use super::super::tiles::SparseCodes;
    enum Admission { Skip, Full, Tiles([u8; 3]), Sparse(SparseCodes) }
    let directory = !store.constrained && !bytes && !lengths && !plan.keys.is_empty()
        && matches!(test, Test::Text(s, true) if s.is_empty())
        && store.capacity >= store.rows.iter().sum::<usize>()
        && live.iter().all(|&p| selected[p].is_none());
    let parts = if probe.is_some() { batches.len() } else { live.len() };
    let allowance = store.capacity / parts / if sparse { 4 } else { 1 };
    let previous: Vec<_> = live.iter().map(|&p| {
        let cached = store.cached_page((p, col), false, None)
            .or_else(|| probe.and_then(|s| store.tile_input((p, col), s)));
        let codes = if directory { store.sparse_codes((p, col)) } else { None };
        (cached, Mutex::new(selected[p].take()), codes)
    }).collect();
    let read = |j: usize, buffer: &mut Arc<Vec<u8>>| {
        let p = live[j];
        // Overlap physical reads with validation and matching. Stay one
        // worker wave ahead and never queue a page served by the cache.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if probe.is_some() && !sparse {
            let step = width.min(8);
            let queue = |i: usize| {
                if let Some(&part) = live.get(i) && previous[i].0.is_none() {
                    let path = store.root.join(part.to_string()).join(col.to_string());
                    crate::fs::RealFs::advise_file(&path);
                    crate::fs::RealFs::advise_file(&path.with_extension("off"));
                    crate::fs::RealFs::advise_file(&path.with_extension("str"));
                }
            };
            if j < step { queue(j); }
            queue(j + step);
        }
        let len = batches[p].len;
        let before = previous[j].1.lock().unwrap().take();
        if let Some(codes) = &previous[j].2 {
            return Ok::<_, String>((p, Some(codes.nonempty()), None, Admission::Skip));
        }
        let mut partial = false;
        let page = match &previous[j].0 {
            Some(page) => page.clone(),
            None if sparse && (store.validated_text[col] || store.validated_parts[col].get(p) == Some(&true)) => {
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
        if directory && previous[j].0.is_none()
            && let Some(codes) = SparseCodes::build(&page, len, allowance.saturating_mul(2))
        {
            return Ok((p, Some(codes.nonempty()), None, Admission::Sparse(codes)));
        }
        let tiles = probe.filter(|_| previous[j].0.is_none() && !partial && !sparse && page.size() > allowance)
            .and_then(|s| super::super::tiles::collect(&page, len, s, allowance.saturating_mul(2)));
        let (page, gram) = match tiles {
            Some((gram, input)) => (Arc::new(input), Some(gram)),
            None => (page, None),
        };
        let rows = match super::constant_test(&page, test) {
            Some(true) => before,
            Some(false) => Some(Vec::new()),
            None => Some(super::select(&page, len, before, test)),
        };
        // Retain small complete dictionaries if the budget permits.
        // Recycled buffers and projected dictionaries never enter the cache.
        if let Some(gram) = gram {
            return Ok::<_, String>((p, rows, Some(page), Admission::Tiles(gram)));
        }
        if probe.is_some() && previous[j].0.is_some() {
            return Ok((p, rows, Some(page), Admission::Skip));
        }
        if !partial && previous[j].0.is_none() && page.size() <= allowance {
            return Ok((p, rows, Some(page), Admission::Full));
        }
        if (!bytes && !lengths) || rows.as_ref().is_some_and(Vec::is_empty) {
            return Ok((p, rows, None, Admission::Skip));
        }
        let text = if !bytes {
            Dictionary { offsets: page.text.as_ref().unwrap().offsets.clone(), bytes: None }
        } else if store.constrained && let Some(ids) = &rows && let Some(compact) = page.sparse_text(len, ids) {
            return Ok((p, rows, Some(Arc::new(compact)), Admission::Skip));
        } else if partial {
            return Ok((p, rows, Some(page), Admission::Skip));
        } else if let Some(ids) = &rows && ids.len() < len / 16 {
            selected_text(&page, ids)
        } else {
            return Ok((p, rows, Some(page), Admission::Skip));
        };
        let projected = Page {
            values: page.values.clone(), text: Some(text), bounds: None, blocks: Vec::new(), window: None,
        };
        Ok((p, rows, Some(Arc::new(projected)), Admission::Skip))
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
    // Only mark pages after the entire read succeeded. A later sparse
    // scan may touch a different subset, including unvalidated pages.
    // A zero cache budget always requires a full validation.
    if store.capacity > 0 && live.iter().copied().eq(0..batches.len()) {
        store.validated_text[col] = true;
    } else if sparse && store.capacity > 0 && !store.validated_text[col] {
        store.validated_parts[col].resize(batches.len(), false);
        for &p in &*live { store.validated_parts[col][p] = true; }
    }
    for (p, rows, data, admit) in pages {
        match (admit, &data) {
            (Admission::Full, Some(page)) if store.reserve(page.size()) => {
                store.pages.insert((p, col), (page.clone(), store.tick));
            }
            (Admission::Tiles(gram), Some(page)) => store.cache_tiles((p, col), gram, page.clone()),
            (Admission::Sparse(codes), _) => store.cache_sparse((p, col), codes),
            _ => {}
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
