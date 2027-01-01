//! Point reads for a short list of winning rows. Each file is opened
//! lazily on its first block miss. Keep its directory and current block
//! while gathering this column, even with the retained cache disabled.
use super::{Archive, Batch, Field, Page, Result, Row, Scalar, SqlValue, pool};
use crate::{
    encoded::{BlockCache, BlockKey, LogicalContents, ReadStats},
    fs::{Fd, FileSystem, OpenMode, RealFs},
};
use std::{borrow::Cow, path::PathBuf, sync::Arc};

struct Vector<'a> {
    cache: &'a BlockCache,
    path: PathBuf,
    unit: usize,
    source: Option<(RealFs, Fd, LogicalContents)>,
    last: Option<(usize, Arc<[u8]>)>,
    frame: Option<(usize, Vec<u8>)>,
    rows: Option<usize>,
}

impl<'a> Vector<'a> {
    fn new(cache: &'a BlockCache, path: PathBuf) -> Self {
        let unit = if path.extension().is_some_and(|ext| ext == "str") { 1 << 14 } else { 1 << 16 };
        Self { cache, path, unit, source: None, last: None, frame: None, rows: None }
    }

    fn block(&mut self, block: usize) -> Result<&[u8]> {
        if self.last.as_ref().is_none_or(|(i, _)| block != *i) {
            // Version zero is reserved for the archive's immutable logical
            // blocks, independent of the physical codec and block size.
            let key = BlockKey { path: self.path.clone(), version: 0, block };
            let (bytes, _) = self.cache.get_or_decode(key, || {
                if self.source.is_none() {
                    let mut fs = RealFs::new();
                    let fd = fs.open(&self.path, OpenMode::Read)?;
                    let len = fs.file_len(fd)?;
                    let view = LogicalContents::open(&mut fs, fd, len, None, &mut ReadStats::default())?;
                    self.source = Some((fs, fd, view));
                }
                let (fs, fd, view) = self.source.as_mut().unwrap();
                let bytes = view.read_unit(fs, *fd, &self.path, block, self.unit, &mut self.frame)?;
                if block == 0 && let Some(rows) = self.rows
                    && let [0xfe, 0x20, tag @ 4..=7, 0, ..] = bytes[..]
                    && view.len != (16 + (rows << (tag - 4))) as u64
                {
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid physical row count"));
                }
                Ok(bytes)
            }).map_err(|e| format!("{}: {e}", self.path.display()))?;
            self.last = Some((block, bytes));
        }
        Ok(&self.last.as_ref().unwrap().1)
    }

    fn read(&mut self, at: usize, n: usize) -> Result<Cow<'_, [u8]>> {
        let unit = self.unit;
        let end = at.checked_add(n).ok_or("invalid projection range")?;
        if n == 0 { return Ok(Cow::Borrowed(&[])); }
        if at / unit == (end - 1) / unit {
            let bytes = self.block(at / unit)?;
            let start = at % unit;
            return Ok(Cow::Borrowed(bytes.get(start..start + n).ok_or("truncated projection vector")?));
        }
        let mut out = Vec::with_capacity(n.min(unit));
        for block in at / unit..end.div_ceil(unit) {
            let base = block * unit;
            let span = at.saturating_sub(base)..(end - base).min(unit);
            out.extend_from_slice(self.block(block)?.get(span).ok_or("truncated projection vector")?);
        }
        Ok(Cow::Owned(out))
    }

    fn width(&mut self) -> Result<Option<usize>> {
        Ok(match self.read(0, 4)?[..] {
            [0xfe, 0x20, tag @ 4..=7, 0] => Some(1 << (tag - 4)),
            _ => None,
        })
    }
}

fn number(cell: &[u8]) -> i64 {
    match cell.len() {
        1 => i64::from(cell[0]),
        2 => i64::from(i16::from_le_bytes(cell.try_into().unwrap())),
        4 => i64::from(i32::from_le_bytes(cell.try_into().unwrap())),
        8 => i64::from_le_bytes(cell.try_into().unwrap()),
        _ => unreachable!(),
    }
}

impl Page {
    /// Keep the original row numbers while reading only the blocks
    /// overlapping a clustered selection. Charge the entire allocation
    /// to the page cache, including unused space outside the window.
    pub(in crate::sql::archive) fn window(
        path: &std::path::Path, rows: usize, window: std::ops::Range<usize>, bounds: (i64, i64),
    ) -> Result<Self> {
        let cache = BlockCache::new(0);
        let mut reader = Vector::new(&cache, path.to_owned());
        reader.rows = Some(rows);
        let Some(width @ (2 | 4 | 8)) = reader.width()? else {
            return Self::load(path, rows, false, false);
        };
        let start = 16 + window.start * width;
        let len = window.len() * width;
        if cfg!(target_endian = "little")
            && let Some((fs, fd, view)) = &mut reader.source
            && let Some(data) = view.read_window(fs, *fd, start..start + len).map_err(|e| e.to_string())?
        {
            let bytes = Arc::new(data);
            let values = match width {
                2 => super::Numbers::Short(crate::Items::mapped(bytes, 16, rows)),
                4 => super::Numbers::Int(crate::Items::mapped(bytes, 16, rows)),
                _ => super::Numbers::Long(crate::Items::mapped(bytes, 16, rows)),
            };
            return Ok(Self { values, text: None, bounds: Some(bounds), blocks: Vec::new(), window: Some(window) });
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some((fs, fd, view)) = &mut reader.source {
            view.prefetch(&cache, fs, *fd, path, std::iter::once(start..start + len))
                .map_err(|e| e.to_string())?;
        }
        let bytes = reader.read(start, len)?;
        macro_rules! decode {
            ($ty:ty, $variant:ident) => {{
                let mut column = vec![0; rows];
                for (x, &raw) in column[window.clone()].iter_mut().zip(bytes.as_chunks().0) {
                    *x = <$ty>::from_le_bytes(raw);
                }
                super::Numbers::$variant(column.into())
            }};
        }
        let values = match width {
            2 => decode!(i16, Short),
            4 => decode!(i32, Int),
            _ => decode!(i64, Long),
        };
        Ok(Self { values, text: None, bounds: Some(bounds), blocks: Vec::new(), window: Some(window) })
    }
}

impl Archive {
    // An index has already validated all the dictionary boundaries.
    // A nonzero ID in a strictly ordered dictionary cannot be empty.
    // Other IDs only need two adjacent offsets, never the text payload.
    pub(super) fn empty_at(&self, row: Row, col: usize) -> Result<Option<bool>> {
        let Some(index) = &self.index else { return Ok(None); };
        let path = self.root.join(row.part().to_string()).join(col.to_string());
        let mut values = Vector::new(&self.blocks, path);
        values.rows = Some(self.rows[row.part()]);
        let Some(w) = values.width()? else { return Ok(None); };
        let id = number(&values.read(16 + row.offset() * w, w)?);
        if !(0..self.rows[row.part()] as i64).contains(&id) { return Err("invalid dictionary index".into()); }
        if id > 0 && index.columns[col] & super::super::index::SORTED_TEXT != 0 { return Ok(Some(false)); }
        let mut offsets = Vector::new(&self.blocks, values.path.with_extension("off"));
        if offsets.width()? != Some(4) { return Ok(None); }
        let span = offsets.read(16 + 4 * id as usize, 8)?;
        Ok(Some(span[..4] == span[4..]))
    }

    pub(in crate::sql::archive) fn leading_values(&self, col: usize, cap: usize) -> Result<Option<Vec<i64>>> {
        let mut keys = Vec::with_capacity(cap);
        for start in (0..self.rows[0].min(4096)).step_by(super::BLOCK_ROWS) {
            let Some(values) = self.leading_block(Row::new(0, start as u32), col)? else { return Ok(None); };
            for value in values {
                if !keys.contains(&value) {
                    keys.push(value);
                    if keys.len() == cap { return Ok(Some(keys)); }
                }
            }
        }
        Ok(None)
    }

    pub(super) fn leading_block(&self, row: Row, col: usize) -> Result<Option<Vec<i64>>> {
        let cache = &self.blocks;
        let path = self.root.join(row.part().to_string()).join(col.to_string());
        let mut vector = Vector::new(cache, path);
        vector.rows = Some(self.rows[row.part()]);
        let Some(w) = vector.width()? else { return Ok(None); };
        let n = super::BLOCK_ROWS.min(self.rows[row.part()] - row.offset());
        let bytes = vector.read(16 + row.offset() * w, n * w)?;
        Ok(Some(bytes.chunks_exact(w).map(number).collect()))
    }

    // The code and offsets are already resident. Keep a query-local
    // projection of the chosen sorted IDs, with an empty span elsewhere.
    pub(super) fn project_dictionary(&self, p: usize, c: usize, page: &Page, ids: &[usize]) -> Result<Page> {
        let cache = &self.blocks;
        let path = self.root.join(p.to_string()).join(c.to_string());
        let mut data = Vector::new(cache, path.with_extension("str"));
        if data.width()? != Some(1) { return Page::load(&path, self.rows[p], true, false); }
        let dict = page.text.as_ref().unwrap();
        let mut offsets = vec![0i32; dict.len() + 1];
        let mut bytes = Vec::new();
        let mut filled = 0;
        for &id in ids {
            let start = dict.offsets[id] as usize;
            let len = dict.offsets[id + 1] as usize - start;
            offsets[filled..=id].fill(bytes.len() as i32);
            bytes.extend_from_slice(&data.read(16 + start, len)?);
            filled = id + 1;
        }
        offsets[filled..].fill(bytes.len() as i32);
        let text = super::super::Dictionary { offsets: offsets.into(), bytes: Some(bytes.into()) };
        Ok(Page { values: page.values.clone(), text: Some(text), bounds: None, blocks: Vec::new(), window: None })
    }

    pub(super) fn project(&self, p: usize, c: usize, offsets: impl Iterator<Item = usize>, out: &mut Vec<SqlValue>) -> Result<()> {
        let text = self.columns[c].1;
        // Equal integer bounds prove a constant. Text bounds describe
        // nonempty prefixes, so only the empty-range sentinel is exact.
        let bounds = self.index.as_ref().map(|i| i.ranges[c][p]).or_else(|| {
            self.statistics.as_ref().and_then(|s| s[c].ranges.get(p).copied())
        });
        if let Some((lo, hi)) = bounds {
            if !text && lo == hi {
                out.extend(offsets.map(|_| SqlValue::BigInt(lo)));
                return Ok(());
            }
            if text && (lo, hi) == (i64::MAX, i64::MIN) {
                out.extend(offsets.map(|_| SqlValue::Varchar(String::new())));
                return Ok(());
            }
        }
        fn from_page(page: &Page, offsets: impl Iterator<Item = usize>, out: &mut Vec<SqlValue>) {
            for i in offsets {
                out.push(if page.text.is_some() {
                    SqlValue::Varchar(std::str::from_utf8(page.string(i)).unwrap().to_owned())
                } else {
                    SqlValue::BigInt(page.values.get(i))
                });
            }
        }
        // A preceding query can leave a complete column in the page
        // cache even when the current sort has not fetched it. A window
        // or an offsets-only dictionary is not a complete projection.
        if let Some((page, _)) = self.pages.get(&(p, c)) && page.window.is_none()
            && page.text.as_ref().is_none_or(|dict| dict.bytes.is_some())
        {
            from_page(page, offsets, out);
            return Ok(());
        }
        let path = self.root.join(p.to_string()).join(c.to_string());
        let cache = &self.blocks;
        let mut values = Vector::new(cache, path);
        values.rows = Some(self.rows[p]);
        let mut dict = text.then(|| (
            Vector::new(cache, values.path.with_extension("off")),
            Vector::new(cache, values.path.with_extension("str")),
        ));
        let mut width = values.width()?;
        // The index builder validated each dictionary payload. A page
        // of empty strings needs only the ID and offset vectors.
        let mut check_payload = self.index.is_some();
        if let Some((off, data)) = &mut dict && width.is_some()
            && (off.width()? != Some(4) || (!check_payload && data.width()? != Some(1)))
        {
            width = None;
        }
        let Some(w) = width else {
            let page = Page::load(&values.path, self.rows[p], text, false)?;
            from_page(&page, offsets, out);
            return Ok(());
        };
        let mut offsets = offsets;
        while let Some(i) = offsets.next() {
            let value = number(&values.read(16 + i * w, w)?);
            let Some((off, data)) = &mut dict else {
                out.push(SqlValue::BigInt(value));
                continue;
            };
            if !(0..self.rows[p] as i64).contains(&value) { return Err("invalid dictionary index".into()); }
            let span = off.read(16 + 4 * value as usize, 8)?;
            let start = i32::from_le_bytes(span[..4].try_into().unwrap());
            let end = i32::from_le_bytes(span[4..].try_into().unwrap());
            if start < 0 || end < start { return Err("invalid dictionary offsets".into()); }
            if end == start {
                out.push(SqlValue::Varchar(String::new()));
                continue;
            }
            if check_payload {
                if data.width()? != Some(1) {
                    let page = Page::load(&values.path, self.rows[p], text, false)?;
                    from_page(&page, std::iter::once(i).chain(offsets), out);
                    return Ok(());
                }
                check_payload = false;
            }
            let bytes = data.read(16 + start as usize, (end - start) as usize)?;
            out.push(SqlValue::Varchar(String::from_utf8(bytes.into_owned()).map_err(|_| "invalid dictionary UTF-8")?));
        }
        Ok(())
    }

    pub(super) fn gather(&self, row: Row, c: usize) -> Result<SqlValue> {
        let mut result = Vec::with_capacity(1);
        self.project(row.part(), c, std::iter::once(row.offset()), &mut result)?;
        Ok(result.pop().unwrap())
    }
}

// The small row permutation is shared by all projections. Within one
// column, read each partition in physical order, then restore SQL order.
pub(super) fn columns(
    store: &Archive, batches: &[Batch], fields: &[Field], rows: &[Row],
) -> Result<Vec<Vec<SqlValue>>> {
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_unstable_by_key(|&i| rows[i]);
    let columns = pool::collect_parallel(fields.len(), |i| {
        let x = fields[i].input().unwrap();
        let &(Scalar::Number(c, _) | Scalar::Text(c)) = x else { unreachable!() };
        let mut values = Vec::with_capacity(rows.len());
        for group in order.chunk_by(|&a, &b| rows[a].part() == rows[b].part()) {
            let p = rows[group[0]].part();
            if batches[p].pages[c].is_some() {
                for &i in group { values.push(x.at(batches, rows[i]).output()?); }
            } else {
                store.project(p, c, group.iter().map(|&i| rows[i].offset()), &mut values)?;
            }
        }
        Ok::<_, String>(values)
    });
    let mut result: Vec<_> = rows.iter().map(|_| Vec::with_capacity(fields.len())).collect();
    for column in columns {
        for (&i, value) in order.iter().zip(column?) { result[i].push(value); }
    }
    Ok(result)
}
