//! Packed dictionary occupancy. One bit per row tells whether its
//! spelling occupies any bytes. The complete dictionary and code vector
//! remain available for grouping, projection and arbitrary comparisons.
use super::{Archive, Result, codes::Codes, index::{self, frames, compress, invalid, write_frames}};
use crate::{encoded::BlockKey, fs::{FileSystem, RealFs}, pool};
use std::{io, path::Path};

pub(super) fn build(root: &Path, col: usize, codes: &Codes) -> io::Result<bool> {
    let Some(empty) = codes.empty else { return Ok(false); };
    let n: usize = codes.ids.iter().map(Vec::len).sum();
    if n < 262_144 || codes.len < 1024 { return Ok(false); }
    let frames = pool::collect_parallel(codes.ids.len(), |p| {
        let ids = &codes.ids[p];
        let mut data = Vec::with_capacity(ids.len().div_ceil(64) * 8);
        for block in ids.chunks(64) {
            let mut word = 0u64;
            for (i, &id) in block.iter().enumerate() {
                word |= u64::from(id != empty) << i;
            }
            data.extend_from_slice(&word.to_le_bytes());
        }
        compress(&data)
    }).into_iter().collect::<io::Result<Vec<_>>>()?;
    write_frames(&root.join(format!("{col}.occupancy")), b"OCC1", col, n as u32, empty, frames)?;
    Ok(true)
}

impl Archive {
    pub(super) fn has_occupancy(&self, col: usize) -> bool {
        self.columns[col].1 && self.index.as_ref().is_some_and(|index| index.columns[col] & index::OCCUPANCY != 0)
    }

    pub(super) fn occupied_rows(
        &self, col: usize, nonempty: bool, live: &[usize], selected: &mut [Option<Vec<u32>>],
    ) -> Result<()> {
        let path = self.root.join("scan").join(format!("{col}.occupancy"));
        let mut fs = RealFs::scan();
        let file = fs.map(&path).map_err(|e| e.to_string())?;
        let (total, empty, data) = frames(file.bytes(), b"OCC1", col, self.rows.len()).map_err(|e| e.to_string())?;
        if total as usize != self.rows.iter().sum::<usize>() || empty >= total {
            return Err("invalid dictionary occupancy".into());
        }
        let output = pool::collect_parallel(live.len(), |i| {
            let p = live[i];
            let rows = self.rows[p];
            let size = rows.div_ceil(64) * 8;
            let key = BlockKey { path: path.clone(), version: 0, block: p };
            let (bits, _) = self.blocks.get_or_decode(key, || {
                let bytes = zstd::bulk::decompress(data[p], size)?;
                if bytes.len() != size { return Err(invalid()); }
                if !rows.is_multiple_of(64) && u64::from_le_bytes(bytes[size - 8..].try_into().unwrap()) >> (rows % 64) != 0 {
                    return Err(invalid());
                }
                Ok(bytes)
            })?;
            if let Some(before) = &selected[p] {
                return Ok::<_, io::Error>(before.iter().copied().filter(|&v| {
                    (bits[v as usize / 8] & (1 << (v % 8)) != 0) == nonempty
                }).collect::<Vec<_>>());
            }
            let mut out = Vec::new();
            for (k, b) in bits.as_chunks::<8>().0.iter().enumerate() {
                let mut word = u64::from_le_bytes(*b);
                if !nonempty {
                    word = !word;
                    if rows - k * 64 < 64 { word &= (1u64 << (rows - k * 64)) - 1; }
                }
                while word != 0 {
                    out.push((k * 64) as u32 + word.trailing_zeros());
                    word &= word - 1;
                }
            }
            Ok(out)
        });
        for (&p, result) in live.iter().zip(output) {
            selected[p] = Some(result.map_err(|e| format!("{}: {e}", path.display()))?);
        }
        Ok(())
    }
}
