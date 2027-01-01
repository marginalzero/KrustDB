//! Optional, query-independent equality indexes for immutable archives.
//! The column's codes keep the original row order. They identify equal
//! values exactly, but have no ordering meaning and contain no aggregates.

use super::{Archive, Batch, Numbers, Result, BLOCK_ROWS, codes::{Codes, DomainCoverage}, plan::{Field, Plan, Scalar, Test}};
use crate::{fs::{FileSystem, OpenMode, RealFs}, pool};
use sha2::{Digest, Sha256};
use std::{fs, io::{self, Write}, path::Path, sync::Arc};

const MAGIC: &[u8] = b"KrustIndex1\n";
pub(super) const IDS: u8 = 1;
pub(super) const GRAMS: u8 = 2;
pub(super) const BLOCKS: u8 = 4;
pub(super) const SORTED_TEXT: u8 = 8;
// The integer encoding can separate sparse exceptions from their
// positions. Text columns use this bit for ordered dictionaries.
pub(super) const EXCEPTIONS: u8 = SORTED_TEXT;
pub(super) const RUNS: u8 = 16;
// This flag applies to text. Numeric columns use the bit for runs.
pub(super) const OCCUPANCY: u8 = RUNS;
pub(super) const CLUSTERED: u8 = 32;
// Only text columns have dictionary offsets.
pub(super) const DELTAS: u8 = CLUSTERED;
pub(super) const GRAM_ENDS: u8 = 64;
// The column type disambiguates this bit. Only text has gram endpoints.
pub(super) const BLOOM: u8 = GRAM_ENDS;
const DENSE_IDS: u8 = 128;

pub(super) struct Index {
    pub(super) columns: Vec<u8>,
    pub(super) ranges: Vec<Vec<(i64, i64)>>,
}

impl Index {
    pub(super) fn open(root: &Path, manifest: &str, n: usize, parts: usize) -> Result<Option<Self>> {
        let data = match fs::read(root.join("scan/index")) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
        };
        let body = data.strip_prefix(MAGIC).ok_or("invalid scan index version")?;
        let size = n + n * parts * 16;
        if body.len() != size + 32 || Sha256::new().chain_update(manifest).chain_update(&body[..size])
            .finalize().as_slice() != &body[size..]
        {
            return Err("scan index does not match archive".into());
        }
        let columns = body[..n].to_vec();
        let ranges = body[n..size].chunks_exact(parts * 16).map(|column| {
            column.as_chunks::<16>().0.iter().map(|r| (
                i64::from_le_bytes(r[..8].try_into().unwrap()),
                i64::from_le_bytes(r[8..].try_into().unwrap()),
            )).collect()
        }).collect();
        Ok(Some(Self { columns, ranges }))
    }
}

// Zero padding preserves weak byte ordering. A prefix tie is inconclusive.
pub(super) fn text_prefix(s: &[u8]) -> i64 {
    if let Some(first) = s.first_chunk::<8>() { return i64::from_be_bytes(*first) ^ i64::MIN; }
    let mut bytes = [0; 8];
    bytes[..s.len()].copy_from_slice(s);
    i64::from_be_bytes(bytes) ^ i64::MIN
}

impl Archive {
    /// Build optional indexes before serving an immutable archive. Each
    /// column is processed independently. Do not modify or replace individual
    /// files in an archive. Reimport the directory to change its contents.
    pub fn build_index(root: &Path) -> Result<()> {
        let mut store = Self::open(root, 0)?;
        let dest = root.join("scan");
        if dest.try_exists().map_err(|e| e.to_string())? {
            return Err("archive already has a scan directory".into());
        }
        // Only publish the directory after every index has been written.
        let stage = root.join(".scan-building");
        fs::create_dir(&stage).map_err(|e| e.to_string())?;
        let result = store.write_index(&stage)
            .and_then(|()| fs::rename(&stage, &dest).map_err(|e| e.to_string()));
        if result.is_err() { let _ = fs::remove_dir_all(&stage); }
        result
    }

    fn write_index(&mut self, stage: &Path) -> Result<()> {
        let mut entries = vec![0u8; self.columns.len()];
        let mut ranges = Vec::new();
        let parts: Vec<_> = (0..self.rows.len()).collect();
        for (c, entry) in entries.iter_mut().enumerate() {
            let mut batches = self.batches();
            let text = self.columns[c].1;
            self.fetch(&mut batches, &[c], &parts)?;
            let mut sorted = text;
            for (lo, hi, ordered) in pool::collect_parallel(parts.len(), |i| {
                let page = batches[i].page(c);
                if let Some((lo, hi)) = page.bounds { return (lo, hi, false); }
                // The text path uses these bounds with a nonempty filter.
                // Unused dictionary entries can only widen the range.
                let dict = page.text.as_ref().unwrap();
                // Duplicate spellings may have different physical IDs,
                // so only strict byte order permits direct comparisons.
                let mut entries = (0..dict.len()).map(|id| dict.get(id));
                if entries.clone().is_sorted_by(|a, b| a < b) {
                    return match entries.find(|s| !s.is_empty()) {
                        Some(first) => (text_prefix(first), text_prefix(dict.get(dict.len() - 1)), true),
                        None => (i64::MAX, i64::MIN, true),
                    };
                }
                let (lo, hi) = entries.filter(|s| !s.is_empty()).map(text_prefix)
                    .fold((i64::MAX, i64::MIN), |(lo, hi), x| (lo.min(x), hi.max(x)));
                (lo, hi, false)
            }) {
                sorted &= ordered;
                ranges.extend_from_slice(&lo.to_le_bytes());
                ranges.extend_from_slice(&hi.to_le_bytes());
            }
            if sorted { *entry |= SORTED_TEXT; }
            if !text {
                *entry |= super::runs::build(stage, c, &batches).map_err(|e| e.to_string())?;
                // Avoid a second copy of narrow measures and nearly unique
                // keys. This sample only controls the choice of indexes.
                let mut samples = vec![0, parts.len() / 2, parts.len() - 1];
                samples.dedup();
                if samples.iter().all(|&p| matches!(batches[p].page(c).values, Numbers::Byte(_) | Numbers::Short(_))) {
                    continue;
                }
                if self.rows.iter().sum::<usize>() > 128 * BLOCK_ROWS {
                    let mut bytes = Vec::new();
                    for batch in &batches {
                        let page = batch.page(c);
                        let bounds = if page.blocks.is_empty() { page.bounds.as_slice() } else { &page.blocks };
                        for &(lo, hi) in bounds {
                            bytes.extend_from_slice(&lo.to_le_bytes());
                            bytes.extend_from_slice(&hi.to_le_bytes());
                        }
                    }
                    let frame = compress(&bytes).map_err(|e| e.to_string())?;
                    write_frames(&stage.join(format!("{c}.bounds")), b"LOW1", c, BLOCK_ROWS as u32,
                        (bytes.len() / 16) as u32, vec![frame]).map_err(|e| e.to_string())?;
                    *entry |= BLOCKS;
                }
                let mut sample = crate::fast_hash::FlatGroupTable::with_capacity(32_768);
                let mut n = 0;
                let mut distinct = 0;
                for p in samples {
                    let page = batches[p].page(c);
                    for i in 0..batches[p].len.min(32_768) {
                        n += 1;
                        distinct += usize::from(sample.insert_or_get(page.values.get(i) as u64).1);
                    }
                }
                if distinct * 2 > n || (n >= 32_768 && distinct * 4 > n) { continue; }
            }
            if text && super::grams::build(stage, c, &batches).map_err(|e| e.to_string())? {
                *entry |= GRAMS | GRAM_ENDS;
            }
            if text && super::offsets::build(stage, c, &batches).map_err(|e| e.to_string())? {
                *entry |= DELTAS;
            }
            let codes = if text {
                Codes::strings(&batches, c)
            } else {
                let Some(codes) = Codes::integers(&batches, c) else { continue; };
                codes
            };
            if !text && codes.len >= 1024
                && super::probe::build(stage, c, &self.rows, &batches).map_err(|e| e.to_string())?
            {
                *entry |= BLOOM;
            }
            drop(batches);
            if text && super::occupancy::build(stage, c, &codes).map_err(|e| e.to_string())? {
                *entry |= OCCUPANCY;
            }
            let path = stage.join(c.to_string());
            let dense = codes.covers_domain();
            let size = codes.save(&path, c, dense).map_err(|e| e.to_string())?;
            // Incompressible numeric IDs would nearly duplicate the source.
            if !text && size > self.rows.iter().sum::<usize>().max(4096) {
                fs::remove_file(path).map_err(|e| e.to_string())?;
            } else {
                *entry |= IDS;
                if dense { *entry |= DENSE_IDS; }
            }
        }
        entries.extend_from_slice(&ranges);
        let manifest = fs::read(self.root.join("columns")).map_err(|e| e.to_string())?;
        let digest = Sha256::new().chain_update(manifest).chain_update(&entries).finalize();
        let mut f = fs::File::create_new(stage.join("index")).map_err(|e| e.to_string())?;
        f.write_all(MAGIC).and_then(|_| f.write_all(&entries))
            .and_then(|_| f.write_all(&digest)).and_then(|_| f.sync_all()).map_err(|e| e.to_string())
    }

    /// Only replace expressions whose semantics depend on equality. The
    /// planner has already bound names, SQL types and output metadata.
    pub(super) fn indexed_keys(
        &mut self, plan: &mut Plan, batches: &mut [Batch], selected: &mut [Option<Vec<u32>>],
    ) -> Result<()> {
        if !plan.aggregate { return Ok(()); }
        let prefix = plan.prefix_key().filter(|_| self.rows.len() > 1);
        // A complete vector of leading equality codes can rule out
        // partitions of later keys even when those keys have no index.
        // Build only the leading column, and only if it fits the cache.
        let narrow = self.prefix_budget(plan, self.capacity + self.block_budget).is_some();
        if narrow && let Some(Scalar::Number(c, _)) = prefix
            && !self.codes.contains_key(c)
            && let Some(ids) = self.stream_integers(*c)?
        {
            let ids = Arc::new(ids);
            self.cache_codes(*c, &ids);
            for b in &mut *batches { b.codes[*c] = Some(ids.clone()); }
        }
        if self.index.is_none() && self.codes.is_empty() && !self.constrained { return Ok(()); }
        // Use precisely the same pruning proof as the predicate pass. Do
        // not open a large equality stream for a pruned date or tenant.
        let mut needed = vec![true; self.rows.len()];
        if let Some(index) = &self.index {
            for (c, t) in &plan.filters {
                if !self.columns[*c].1 {
                    for (keep, &bounds) in needed.iter_mut().zip(&index.ranges[*c]) {
                        *keep &= super::execute::range_test(bounds, t) != Some(false);
                    }
                }
            }
        }
        if !needed.iter().any(|&v| v) { return Ok(()); }
        let mut use_ids = vec![false; self.columns.len()];
        for (c, t) in &plan.filters {
            // A predicate on spelling length needs only a bit. The key
            // and measure passes below can still request complete IDs.
            if matches!(t, Test::Text(s, _) if s.is_empty()) && !self.has_occupancy(*c) {
                use_ids[*c] = true;
            }
        }
        for x in plan.keys.iter().chain(plan.fields.iter().filter_map(|f| match f {
            Field::Distinct(k) => Some(k), _ => None,
        })) {
            if let Scalar::Number(c, _) | Scalar::Text(c) | Scalar::Conditional(_, c) = x { use_ids[*c] = true; }
        }
        let mut raw = Vec::new();
        for (i, f) in plan.fields.iter().enumerate() {
            match f {
                Field::Key(Scalar::Number(..) | Scalar::Text(_) | Scalar::Conditional(..))
                    if !plan.order.iter().any(|&(j, _)| i == j) => {}
                Field::Distinct(Scalar::Number(..) | Scalar::Text(_)) => {}
                _ => if let Some(x) = f.input() { x.inputs(&mut raw); },
            }
        }
        for key in &plan.keys {
            match key {
                Scalar::Text(_) | Scalar::Number(..) => {}
                Scalar::Conditional(checks, _) => raw.extend(checks.iter().map(|p| p.0)),
                _ => key.inputs(&mut raw),
            }
        }
        for c in raw { use_ids[c] = false; }
        for (c, t) in &plan.filters {
            if !matches!(t, Test::Text(s, _) if s.is_empty()) { use_ids[*c] = false; }
        }
        if self.constrained && self.index.is_none() {
            self.prepare_equalities(plan, batches, &use_ids)?;
        }
        for (c, enabled) in use_ids.iter_mut().enumerate() {
            if !*enabled { continue; }
            *enabled = match &self.index {
                Some(index) => index.columns[c] & IDS != 0,
                None if batches[0].codes[c].is_some() => true,
                // A previous scan may already have canonicalized every
                // row of this column. Bind those immutable inputs before
                // fetching raw pages can evict them from a small cache.
                None => self.codes.get(&c).is_some_and(|(codes, _)| {
                    codes.complete()
                        && (0..self.rows.len()).any(|p| !self.pages.contains_key(&(p, c)))
                }),
            };
        }
        let cap = plan.skip.saturating_add(plan.take);
        let leading = match prefix.filter(|_| narrow || plan.keys.iter().all(|k| {
            matches!(k, Scalar::Number(c, _) | Scalar::Text(c) if use_ids[*c])
        })) {
            Some(Scalar::Number(c, _) | Scalar::Text(c)) if use_ids[*c] => Some(*c),
            _ => None,
        };
        // The first k distinct leading values guarantee at least k
        // tuples. Later rows outside those values cannot change their
        // weights. Never apply this argument to an ordered or filtered
        // result, where the first k groups need not be the winners.
        if let Some(c) = leading && cap <= 32 && self.has_filter(c)
            && let Some(values) = self.leading_values(c, cap)?
            && let Some(mask) = self.possible_parts(c, &values)?
        {
            if !mask[0] { return Err("inconsistent integer partition filter".into()); }
            for (p, keep) in mask.into_iter().enumerate() {
                if !keep {
                    selected[p] = Some(Vec::new());
                    needed[p] = false;
                }
            }
        }
        let others = (0..use_ids.len()).filter(|&c| use_ids[c] && Some(c) != leading);
        for c in leading.into_iter().chain(others) {
            self.tick = self.tick.wrapping_add(1);
            // Every source partition is nonempty. A vacant frame marks
            // a partition skipped by an earlier range predicate.
            let codes = if let Some(ids) = &batches[0].codes[c] {
                ids.clone()
            } else if let Some((codes, age)) = self.codes.get_mut(&c)
                && codes.covers(&needed)
            {
                *age = self.tick;
                codes.read()
            } else {
                let path = self.root.join("scan").join(c.to_string());
                let dense_domain = self.index.as_ref().is_some_and(|i| i.columns[c] & DENSE_IDS != 0);
                let codes = Arc::new(Codes::read(&path, c, &self.rows, &needed, dense_domain).map_err(|e| format!("{}: {e}", path.display()))?);
                self.cache_codes(c, &codes);
                codes
            };
            if leading == Some(c) && let Some(rows) = super::execute::prefix_matches(&codes, cap, &needed) {
                for (i, offsets) in rows.into_iter().enumerate() {
                    needed[i] = !offsets.is_empty();
                    selected[i] = Some(offsets);
                }
            }
            for b in batches.iter_mut() { b.codes[c] = Some(codes.clone()); }
        }
        for x in plan.keys.iter_mut().chain(plan.fields.iter_mut().filter_map(|f| match f {
            Field::Key(x) | Field::Distinct(x) => Some(x), _ => None,
        })) {
            match *x {
                Scalar::Number(c, delta) if use_ids[c] => *x = Scalar::Code(c, delta),
                Scalar::Text(c) if use_ids[c] => *x = Scalar::Code(c, 0),
                Scalar::Conditional(ref mut checks, c) if use_ids[c] => {
                    let ids = batches[0].codes[c].as_ref().unwrap();
                    let empty = ids.empty.unwrap_or(ids.len as u32);
                    *x = Scalar::ConditionalCode { checks: std::mem::take(checks), col: c, empty };
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub(super) fn invalid() -> io::Error { io::Error::new(io::ErrorKind::InvalidData, "invalid scan index") }

pub(super) fn compress(raw: &[u8]) -> io::Result<Vec<u8>> {
    let mut codec = zstd::bulk::Compressor::new(1)?;
    codec.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))?;
    codec.compress(raw)
}

// A small checked directory followed by individually checksummed frames.
// Column IDs, frame types, offsets and sizes never come from a SQL string.
pub(super) fn write_frames(path: &Path, tag: &[u8; 4], col: usize, a: u32, b: u32, frames: Vec<Vec<u8>>) -> io::Result<usize> {
    let mut header = tag.to_vec();
    for v in [col as u32, a, b] { header.extend_from_slice(&v.to_le_bytes()); }
    for frame in &frames {
        let len = u32::try_from(frame.len()).map_err(|_| invalid())?;
        header.extend_from_slice(&len.to_le_bytes());
    }
    let mut f = fs::File::create_new(path)?;
    f.write_all(&header)?;
    f.write_all(&Sha256::digest(&header))?;
    let mut size = header.len() + 32;
    for frame in frames {
        size += frame.len();
        f.write_all(&frame)?;
    }
    f.sync_all()?;
    Ok(size)
}

pub(super) fn frames<'a>(file: &'a [u8], tag: &[u8; 4], col: usize, n: usize) -> io::Result<(u32, u32, Vec<&'a [u8]>)> {
    let size = 16 + 4 * n;
    if file.len() < size + 32 || &file[..4] != tag
        || Sha256::digest(&file[..size]).as_slice() != &file[size..size + 32]
    {
        return Err(invalid());
    }
    let word = |start| u32::from_le_bytes(file[start..start + 4].try_into().unwrap());
    if word(4) as usize != col { return Err(invalid()); }
    let mut tail = &file[size + 32..];
    let mut frames = Vec::with_capacity(n);
    for i in 0..n {
        let (frame, rest) = tail.split_at_checked(word(16 + 4 * i) as usize).ok_or_else(invalid)?;
        frames.push(frame);
        tail = rest;
    }
    if !tail.is_empty() { return Err(invalid()); }
    Ok((word(8), word(12), frames))
}

fn read_exact_at(fs: &mut RealFs, fd: crate::fs::Fd, mut offset: u64, mut dst: &mut [u8]) -> io::Result<()> {
    while !dst.is_empty() {
        let n = fs.read_at(fd, offset, dst)?;
        if n == 0 { return Err(invalid()); }
        offset += n as u64;
        dst = &mut dst[n..];
    }
    Ok(())
}

/// Read only the verified directory header and selected frames via positional
/// I/O. Avoids loading unneeded frames on platforms without lazy `mmap`.
pub(super) fn read_selected_frames(path: &Path, tag: &[u8; 4], col: usize, n: usize, wanted: &[usize]) -> io::Result<(u32, u32, Vec<Vec<u8>>)> {
    let selected = select_frames(path, &[tag], col, n, wanted)?;
    Ok((selected.a, selected.b, selected.frames))
}

struct Selected {
    tag: [u8; 4],
    a: u32,
    b: u32,
    frames: Vec<Vec<u8>>,
}

fn select_frames(path: &Path, tags: &[&[u8; 4]], col: usize, n: usize, wanted: &[usize]) -> io::Result<Selected> {
    let size = 16 + 4 * n;
    let mut fs = RealFs::new();
    let fd = fs.open(path, OpenMode::Read)?;
    let result = (|| -> io::Result<Selected> {
        let total_len = fs.file_len(fd)?;
        let header_end = (size + 32) as u64;
        if total_len < header_end { return Err(invalid()); }
        let mut header = vec![0u8; size + 32];
        read_exact_at(&mut fs, fd, 0, &mut header)?;
        let tag = header.first_chunk::<4>().unwrap();
        if !tags.contains(&tag) || Sha256::digest(&header[..size]).as_slice() != &header[size..size + 32] {
            return Err(invalid());
        }
        let word = |start| u32::from_le_bytes(header[start..start + 4].try_into().unwrap());
        if word(4) as usize != col { return Err(invalid()); }
        let mut offsets = Vec::with_capacity(n + 1);
        let mut pos = header_end;
        offsets.push(pos);
        for i in 0..n {
            pos = pos.checked_add(u64::from(word(16 + 4 * i))).ok_or_else(invalid)?;
            offsets.push(pos);
        }
        if pos != total_len { return Err(invalid()); }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if wanted.len() > 1 {
            for &i in wanted {
                fs.advise_read(fd, offsets[i], (offsets[i + 1] - offsets[i]) as usize);
            }
        }
        let mut out = Vec::with_capacity(wanted.len());
        for &i in wanted {
            let start = offsets[i];
            let len = (offsets[i + 1] - start) as usize;
            let mut buf = vec![0u8; len];
            read_exact_at(&mut fs, fd, start, &mut buf)?;
            out.push(buf);
        }
        Ok(Selected { tag: *tag, a: word(8), b: word(12), frames: out })
    })();
    let close = fs.close(fd);
    let out = result?;
    close?;
    Ok(out)
}

impl Codes {
    fn save(&self, path: &Path, col: usize, dense: bool) -> io::Result<usize> {
        if dense && let Some(size) = super::ordinal::save(self, path, col)? {
            return Ok(size);
        }
        let data = pool::collect_parallel(self.ids.len(), |i| {
            let raw: Vec<u8> = self.ids[i].iter().flat_map(|v| v.to_le_bytes()).collect();
            compress(&raw)
        }).into_iter().collect::<io::Result<Vec<_>>>()?;
        write_frames(path, b"IDS1", col, self.len as u32, self.empty.unwrap_or(u32::MAX), data)
    }

    fn read(path: &Path, col: usize, rows: &[usize], needed: &[bool], dense_domain: bool) -> io::Result<Self> {
        let decode_frame = |frame: &[u8], count: usize, len: usize, ordinal: bool| -> io::Result<Vec<u32>> {
            if ordinal { return super::ordinal::read(frame, count, len); }
            let mut ids = vec![0u32; count];
            let n = std::mem::size_of_val(ids.as_slice());
            // SAFETY: a u32 has no padding, every bit pattern is valid, and
            // this exclusive byte slice only lives until the decode finishes.
            let dst = unsafe {
                std::slice::from_raw_parts_mut(ids.as_mut_ptr().cast::<u8>(), n)
            };
            if zstd::bulk::decompress_to_buffer(frame, dst)? != dst.len() { return Err(invalid()); }
            #[cfg(target_endian = "big")]
            for id in &mut ids { *id = u32::from_le(*id); }
            if ids.iter().copied().max().unwrap() as usize >= len { return Err(invalid()); }
            Ok(ids)
        };
        if !needed.iter().all(|&v| v) {
            let wanted: Vec<usize> = needed.iter().enumerate().filter_map(|(i, &k)| k.then_some(i)).collect();
            let Selected { tag, a: len, b: code, frames: raw_frames } =
                select_frames(path, &[b"IDS1", super::ordinal::VERSION], col, rows.len(), &wanted)?;
            let ordinal = &tag == super::ordinal::VERSION;
            let len = len as usize;
            let empty = (code != u32::MAX).then_some(code);
            if len == 0 || len > rows.iter().sum() || empty.is_some_and(|id| id as usize >= len) {
                return Err(invalid());
            }
            let decoded = pool::collect_parallel(wanted.len(), |idx| {
                decode_frame(&raw_frames[idx], rows[wanted[idx]], len, ordinal)
            }).into_iter().collect::<io::Result<Vec<_>>>()?;
            let mut ids = vec![Vec::new(); rows.len()];
            for (part, data) in wanted.into_iter().zip(decoded) { ids[part] = data; }
            return Ok(Self { ids, len, empty, coverage: DomainCoverage::Unknown });
        }
        let mut fs = RealFs::scan();
        let file = fs.map(path)?;
        let ordinal = file.bytes().starts_with(super::ordinal::VERSION);
        let tag = if ordinal { super::ordinal::VERSION } else { b"IDS1" };
        let (len, code, frames) = frames(file.bytes(), tag, col, rows.len())?;
        let len = len as usize;
        let empty = (code != u32::MAX).then_some(code);
        if len == 0 || len > rows.iter().sum() || empty.is_some_and(|id| id as usize >= len) {
            return Err(invalid());
        }
        let ids = pool::collect_parallel(rows.len(), |i| {
            decode_frame(frames[i], rows[i], len, ordinal)
        }).into_iter().collect::<io::Result<Vec<_>>>()?;
        let coverage = if dense_domain { DomainCoverage::DenseFromIndex } else { DomainCoverage::Unknown };
        Ok(Self { ids, len, empty, coverage })
    }
}
