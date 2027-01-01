//! A block filter for literal substring scans. A set bit is only a reason
//! to read text. A clear bit proves absence for every value starting in
//! that block. All candidates are checked against the original bytes.
use super::{Archive, Batch, Dictionary, Numbers, Page, Result, index::{compress, invalid, read_selected_frames, write_frames}, plan::{Field, Plan}};
use crate::{encoded::{BlockCache, LogicalContents, ReadStats}, fs::{FileSystem, OpenMode, RealFs}, pool};
use memchr::memmem::Finder;
use std::{io, path::Path, sync::Arc};

const HEADER: usize = 16; // fixed-width q byte vector
const UNIT: usize = 16 * 1024;
const SLOTS: usize = 16 * 1024;
const BAND: usize = 8;

#[inline]
fn bucket(x: &[u8]) -> usize {
    let v = u32::from_le_bytes([x[0], x[1], x[2], 0]);
    (v.wrapping_mul(2_654_435_761) >> (32 - SLOTS.ilog2())) as usize
}

fn words(dict: &Dictionary) -> usize {
    // A final empty spelling can start exactly on the next block boundary.
    (HEADER + *dict.offsets.last().unwrap() as usize + 1).div_ceil(UNIT * 64)
}

fn block(dict: &Dictionary, id: usize) -> usize {
    (HEADER + dict.offsets[id] as usize) / UNIT
}

fn end_block(dict: &Dictionary, id: usize) -> usize {
    (HEADER + dict.offsets[id + 1] as usize - 1) / UNIT
}

pub(super) fn build(dest: &Path, col: usize, batches: &[Batch]) -> io::Result<bool> {
    let dicts: Vec<_> = batches.iter().map(|b| b.page(col).text.as_ref().unwrap()).collect();
    let bytes: usize = dicts.iter().map(|d| *d.offsets.last().unwrap() as usize).sum();
    let width: usize = dicts.iter().map(|d| words(d)).sum();
    // Avoid a poorly filled bitmap or an excessive transpose buffer.
    if bytes < 4 << 20 || width > (1 << 30) / (8 * SLOTS) || bytes / width < UNIT * 16 {
        return Ok(false);
    }
    let pages = pool::collect_parallel(dicts.len(), |i| {
        let dict = dicts[i];
        let mut page = vec![0u64; SLOTS * words(dict)];
        for id in 0..dict.len() {
            let group = block(dict, id);
            let base = group / 64 * SLOTS;
            let flag = 1u64 << (group % 64);
            // Every trigram of a spanning spelling must be present at
            // both endpoints. The number of intervening blocks is immaterial.
            let end = end_block(dict, id);
            let value = dict.get(id);
            if end == group {
                for tri in value.windows(3) { page[base + bucket(tri)] |= flag; }
            } else {
                let end_base = end / 64 * SLOTS;
                let end_flag = 1u64 << (end % 64);
                for tri in value.windows(3) {
                    let slot = bucket(tri);
                    page[base + slot] |= flag;
                    page[end_base + slot] |= end_flag;
                }
            }
        }
        page
    });
    // Transpose so probing a needle reads a few contiguous stripes rather
    // than a random word from each block. Each stripe is independently coded.
    let mut data = pool::collect_parallel(SLOTS / BAND, |i| {
        let mut stripe = Vec::with_capacity(width * BAND * 8);
        for page in &pages {
            for group in page.as_chunks::<SLOTS>().0 {
                for value in &group[i * BAND..(i + 1) * BAND] {
                    stripe.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        compress(&stripe)
    }).into_iter().collect::<io::Result<Vec<_>>>()?;
    let sizes: Vec<u8> = dicts.iter().flat_map(|d| (words(d) as u32).to_le_bytes()).collect();
    data.push(compress(&sizes)?);
    write_frames(&dest.join(format!("{col}.grams")), b"TRI1", col, UNIT as u32, width as u32, data)?;
    Ok(true)
}

fn candidates(root: &Path, col: usize, parts: usize, needle: &[u8]) -> io::Result<Vec<Vec<u64>>> {
    let mut hashes: Vec<_> = needle.windows(3).take(16).map(bucket).collect();
    hashes.sort_unstable();
    hashes.dedup();
    let bands: Vec<&[usize]> = hashes.chunk_by(|a, b| a / BAND == b / BAND).collect();
    let mut wanted: Vec<usize> = bands.iter().map(|b| b[0] / BAND).collect();
    wanted.push(SLOTS / BAND);
    let path = root.join("scan").join(format!("{col}.grams"));
    let (unit, width, data) = read_selected_frames(&path, b"TRI1", col, SLOTS / BAND + 1, &wanted)?;
    let width = width as usize;
    if unit as usize != UNIT || width < parts || width > (1 << 30) / (8 * SLOTS) { return Err(invalid()); }
    let sizes = zstd::bulk::decompress(data.last().unwrap(), parts * 4)?;
    if sizes.len() != parts * 4 { return Err(invalid()); }
    let mut bits = vec![u64::MAX; width];
    for (band, frame) in bands.into_iter().zip(&data[..data.len() - 1]) {
        let size = width * BAND * 8;
        let buf = zstd::bulk::decompress(frame, size)?;
        if buf.len() != size { return Err(invalid()); }
        for (out, group) in bits.iter_mut().zip(buf.as_chunks::<{ 8 * BAND }>().0) {
            for &hash in band {
                let start = (hash % BAND) * 8;
                *out &= u64::from_le_bytes(group[start..start + 8].try_into().unwrap());
            }
        }
    }
    let mut tail = bits.as_slice();
    let mut masks = Vec::with_capacity(parts);
    for &chunk in sizes.as_chunks::<4>().0 {
        let n = u32::from_le_bytes(chunk) as usize;
        let (mask, rest) = tail.split_at_checked(n).ok_or_else(invalid)?;
        if n == 0 { return Err(invalid()); }
        masks.push(mask.to_vec());
        tail = rest;
    }
    if !tail.is_empty() { return Err(invalid()); }
    Ok(masks)
}

pub(super) fn eligible(store: &Archive, plan: &Plan, col: usize) -> bool {
    if !store.index.as_ref().is_some_and(|i| i.columns[col] & super::index::GRAMS != 0) { return false; }
    // Projected fragments contain only the selected values. Never let
    // canonicalization turn one of them into a reusable equality index.
    let mut inputs = Vec::new();
    for key in &plan.keys { key.inputs(&mut inputs); }
    for f in &plan.fields {
        if let Field::Distinct(x) = f { x.inputs(&mut inputs); }
    }
    !inputs.contains(&col) && plan.filters.iter().filter(|(c, _)| *c == col).count() == 1
}

pub(super) fn apply(store: &mut Archive, plan: &Plan, batches: &mut [Batch], live: &mut Vec<usize>,
    selected: &mut [Option<Vec<u32>>], col: usize, (needle, neg): (&[u8], bool)) -> Result<()> {
    let masks = if neg {
        None
    } else {
        let bits = candidates(&store.root, col, batches.len(), needle).map_err(|e| e.to_string())?;
        live.retain(|&p| bits[p].iter().any(|&v| v != 0));
        Some(bits)
    };
    store.fetch_view(batches, &[col], live, true)?;
    let cache = &store.blocks;
    let finder = Finder::new(needle);
    let mut inputs = Vec::new();
    for x in plan.fields.iter().filter_map(Field::input) { x.inputs(&mut inputs); }
    let project = inputs.contains(&col);
    let endpoints = store.index.as_ref().is_some_and(|i| i.columns[col] & super::index::GRAM_ENDS != 0);
    let output = pool::collect_parallel(live.len(), |i| {
        let p = live[i];
        let b = &batches[p];
        let page = b.page(col);
        let dict = page.text.as_ref().unwrap();
        let mut bits = if let Some(bits) = &masks {
            if bits[p].len() != words(dict) { return Err(invalid()); }
            bits[p].clone()
        } else {
            vec![u64::MAX; words(dict)]
        };
        // Keep the original membership proof. A preceding predicate
        // restricts where values start, not where their final bytes lie.
        let ends = masks.as_ref().filter(|_| endpoints).map(|m| m[p].as_slice());
        let mut sparse = Vec::new();
        if let Some(rows) = &selected[p] && rows.len() <= b.len / 256 {
            for &r in rows {
                let id = page.values.get(r as usize) as usize;
                let k = block(dict, id);
                if bits[k / 64] & (1 << (k % 64)) != 0 && possible_end(dict, id, ends) { sparse.push(id); }
            }
            sparse.sort_unstable();
            sparse.dedup();
            bits.clear();
        } else if let Some(rows) = &selected[p] && rows.len() < b.len / 16 {
            let mut touched = vec![0u64; bits.len()];
            for &r in rows {
                let k = block(dict, page.values.get(r as usize) as usize);
                touched[k / 64] |= 1 << (k % 64);
            }
            for (word, keep) in bits.iter_mut().zip(touched) { *word &= keep; }
        }
        let path = store.root.join(p.to_string()).join(format!("{col}.str"));
        let masks = Probes { starts: &bits, sparse: &sparse, ends };
        let (keep, projection) = matching(page, masks, &finder, neg, &path, cache, project)?;
        let hits = select_rows(page, &keep, selected[p].as_deref());
        let projection = if store.constrained {
            projection.map(|page| page.sparse_text(b.len, &hits).unwrap_or(page))
        } else { projection };
        Ok((hits, projection))
    });
    for (&p, result) in live.iter().zip(output) {
        let (rows, page) = result.map_err(|e| e.to_string())?;
        selected[p] = Some(rows);
        if let Some(page) = page { batches[p].pages[col] = Some(Arc::new(page)); }
    }
    live.retain(|&p| !selected[p].as_ref().unwrap().is_empty());
    Ok(())
}

pub(super) fn select_rows(page: &Page, keep: &[bool], selected: Option<&[u32]>) -> Vec<u32> {
    macro_rules! scan {
        ($ids:expr) => {{
            let ids = &$ids[..];
            let mut hits = Vec::new();
            if let Some(rows) = selected {
                for &i in rows {
                    if keep[ids[i as usize] as usize] { hits.push(i); }
                }
            } else {
                for (i, &id) in ids.iter().enumerate() {
                    if keep[id as usize] { hits.push(i as u32); }
                }
            }
            hits
        }};
    }
    match &page.values {
        Numbers::Byte(ids) => scan!(ids),
        Numbers::Short(ids) => scan!(ids),
        Numbers::Int(ids) => scan!(ids),
        Numbers::Long(ids) => scan!(ids),
    }
}

pub(super) fn matching_ids(buf: &[u8], bounds: &[i32], finder: &Finder<'_>, mut accept: impl FnMut(usize)) {
    // Search the contiguous bytes once. Locate the spelling
    // containing the start of each hit and reject matches
    // crossing its end. Resume exactly at that end so even a
    // rejected match cannot hide an overlapping valid one.
    if finder.needle().is_empty() {
        for i in 0..bounds.len() - 1 { accept(i); }
        return;
    }
    let base = bounds[0] as usize;
    let mut cursor = 0;
    let mut i = 0;
    while let Some(pos) = finder.find(&buf[cursor..]) {
        let at = cursor + pos;
        if bounds[i + 1] as usize <= base + at {
            i += bounds[i + 1..].partition_point(|&v| v as usize <= base + at);
        }
        cursor = bounds[i + 1] as usize - base;
        if at + finder.needle().len() <= cursor { accept(i); }
        if cursor == buf.len() { break; }
        i += 1;
    }
}

struct Probes<'a> {
    starts: &'a [u64],
    sparse: &'a [usize],
    ends: Option<&'a [u64]>,
}

fn possible_end(dict: &Dictionary, id: usize, ends: Option<&[u64]>) -> bool {
    let Some(bits) = ends else { return true; };
    let k = end_block(dict, id);
    bits[k / 64] & (1 << (k % 64)) != 0
}

// Read complete dictionary entries within selected blocks. Retain the
// original IDs so the row vector stays shared. No query-specific selection
// or text fragments are stored in the archive cache.
fn matching(page: &Page, probes: Probes<'_>, finder: &Finder<'_>, neg: bool,
    path: &Path, cache: &BlockCache, project: bool) -> io::Result<(Vec<bool>, Option<Page>)> {
    let dict = page.text.as_ref().unwrap();
    let mut keep = vec![false; dict.len()];
    let mut offsets = if project { vec![0i32; dict.len() + 1] } else { Vec::new() };
    let mut bytes = Vec::new();
    let mut filled = 0;
    let mut fs = RealFs::new();
    let fd = fs.open(path, OpenMode::Read)?;
    let result = (|| -> io::Result<()> {
        let len = fs.file_len(fd)?;
        let mut stats = ReadStats::default();
        let contents = LogicalContents::open_archive(&mut fs, fd, len, &mut stats)?;
        if contents.len != HEADER as u64 + *dict.offsets.last().unwrap() as u64 { return Err(invalid()); }
        let starts = &dict.offsets[..dict.len()];
        let mut buf = Vec::new();
        // With very selective preceding filters, read only the exact
        // spellings they reference. Both paths visit IDs in ascending order.
        let mut ranges: Vec<_> = probes.sparse.iter().map(|&id| (id, id + 1)).collect();
        for (word, &mask) in probes.starts.iter().enumerate() {
            let mut remaining = mask;
            while remaining != 0 {
                let index = 64 * word + remaining.trailing_zeros() as usize;
                remaining &= remaining - 1;
                let start = index * UNIT;
                let lo = starts.partition_point(|&n| (n as usize) + HEADER < start);
                let mut hi = starts.partition_point(|&n| (n as usize) + HEADER < start + UNIT);
                if lo == hi { continue; }
                // Only the last entry starting here can reach a later
                // block. Rejecting it avoids an otherwise unrelated read.
                if !possible_end(dict, hi - 1, probes.ends) {
                    hi -= 1;
                    if lo == hi { continue; }
                }
                // Adjacent probes otherwise copy and search each span
                // separately, often hitting the same compression frame.
                // Keep each joined buffer bounded even on dense matches.
                if let Some((first, last)) = ranges.last_mut()
                    && *last == lo && dict.offsets[hi] - dict.offsets[*first] <= 256 << 10
                {
                    *last = hi;
                } else {
                    ranges.push((lo, hi));
                }
            }
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        contents.prefetch(cache, &mut fs, fd, path, ranges.iter().map(|&(lo, hi)| {
            HEADER + dict.offsets[lo] as usize..HEADER + dict.offsets[hi] as usize
        }))?;
        for (lo, hi) in ranges {
            let base = dict.offsets[lo] as usize;
            let n = dict.offsets[hi] as usize - base;
            buf.clear();
            contents.visit(cache, &mut fs, fd, path, (base + HEADER) as u64, Some(n as u64),
                &mut |chunk| { buf.extend_from_slice(chunk); Ok(()) }, &mut stats)?;
            if buf.len() != n { return Err(invalid()); }
            let bounds = &dict.offsets[lo..=hi];
            let mut accept = |i: usize| {
                keep[lo + i] = true;
                if project {
                    let s = &buf[bounds[i] as usize - base..bounds[i + 1] as usize - base];
                    offsets[filled..=lo + i].fill(bytes.len() as i32);
                    filled = lo + i + 1;
                    bytes.extend_from_slice(s);
                }
            };
            if neg {
                for (i, pair) in bounds.windows(2).enumerate() {
                    let s = &buf[pair[0] as usize - base..pair[1] as usize - base];
                    if finder.find(s).is_none() { accept(i); }
                }
            } else {
                matching_ids(&buf, bounds, finder, accept);
            }
        }
        Ok(())
    })();
    let close = fs.close(fd);
    result?;
    close?;
    if !project { return Ok((keep, None)); }
    offsets[filled..].fill(bytes.len() as i32);
    let text = Dictionary { offsets: offsets.into(), bytes: Some(bytes.into()) };
    Ok((keep, Some(Page { values: page.values.clone(), text: Some(text), bounds: None, blocks: Vec::new(), window: None })))
}
