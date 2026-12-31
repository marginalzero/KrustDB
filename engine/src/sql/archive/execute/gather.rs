//! Point reads for a short list of winning rows. Keep input blocks, not
//! per-query scalar results, within the same budget as the text scanner.
use super::{Archive, Page, Result, Row, SqlValue};
use crate::{encoded::{self, BlockCache, BlockKey}, fs::RealFs};
use std::path::Path;

fn read(cache: &BlockCache, path: &Path, at: usize, n: usize) -> Result<Vec<u8>> {
    // Logical blocks are independent of the source codec or block size.
    // This handle owns an immutable archive. Version zero is disjoint
    // from the nonzero physical file versions used by encoded::visit.
    let unit = if path.extension().is_some_and(|ext| ext == "str") { 1 << 14 } else { 1 << 16 };
    let end = at.checked_add(n).ok_or("invalid projection range")?;
    let mut out = Vec::new();
    for block in at / unit..end.div_ceil(unit) {
        let base = block * unit;
        let key = BlockKey { path: path.to_owned(), version: 0, block };
        let (bytes, _) = cache.get_or_decode(key, || {
            let (bytes, _) = encoded::read_with(&BlockCache::new(0), &mut RealFs::new(), path, None,
                base as u64, Some(unit as u64))?;
            Ok(bytes)
        }).map_err(|e| format!("{}: {e}", path.display()))?;
        let span = at.saturating_sub(base)..(end - base).min(unit);
        out.extend_from_slice(bytes.get(span).ok_or("truncated projection vector")?);
    }
    Ok(out)
}

fn width(cache: &BlockCache, path: &Path) -> Result<Option<usize>> {
    Ok(match read(cache, path, 0, 4)?[..] {
        [0xfe, 0x20, tag @ 4..=7, 0] => Some(1 << (tag - 4)),
        _ => None,
    })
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

impl Archive {
    pub(super) fn leading_block(&self, row: Row, col: usize) -> Result<Option<Vec<i64>>> {
        let cache = &self.index.as_ref().unwrap().blocks;
        let path = self.root.join(row.part().to_string()).join(col.to_string());
        let Some(w) = width(cache, &path)? else { return Ok(None); };
        let n = super::BLOCK_ROWS.min(self.rows[row.part()] - row.offset());
        let bytes = read(cache, &path, 16 + row.offset() * w, n * w)?;
        Ok(Some(bytes.chunks_exact(w).map(number).collect()))
    }

    pub(super) fn gather(&self, row: Row, c: usize) -> Result<SqlValue> {
        let p = row.part();
        let i = row.offset();
        let text = self.columns[c].1;
        let path = self.root.join(p.to_string()).join(c.to_string());
        let cache = &self.index.as_ref().expect("indexed projection").blocks;
        let full = || {
            let page = Page::load(&path, self.rows[p], text, false)?;
            if text {
                Ok(SqlValue::Varchar(std::str::from_utf8(page.string(i)).unwrap().to_owned()))
            } else {
                Ok(SqlValue::BigInt(page.values.get(i)))
            }
        };
        let Some(w) = width(cache, &path)? else { return full(); };
        let value = number(&read(cache, &path, 16 + i * w, w)?);
        if !text { return Ok(SqlValue::BigInt(value)); }
        if !(0..self.rows[p] as i64).contains(&value) { return Err("invalid dictionary index".into()); }
        let off = path.with_extension("off");
        let data = path.with_extension("str");
        if read(cache, &off, 0, 4)? != [0xfe, 0x20, 6, 0] || read(cache, &data, 0, 4)? != [0xfe, 0x20, 4, 0] {
            return full();
        }
        let offsets = read(cache, &off, 16 + 4 * value as usize, 8)?;
        let start = i32::from_le_bytes(offsets[..4].try_into().unwrap());
        let end = i32::from_le_bytes(offsets[4..].try_into().unwrap());
        if start < 0 || end < start { return Err("invalid dictionary offsets".into()); }
        let bytes = read(cache, &data, 16 + start as usize, (end - start) as usize)?;
        Ok(SqlValue::Varchar(String::from_utf8(bytes).map_err(|_| "invalid dictionary UTF-8")?))
    }
}
