//! Immutable integer column statistics written by the importer. Every
//! numerical column has the same record in every source partition.
use super::Result;
use sha2::{Digest, Sha256};
use std::{fs, io, path::Path};

const MAGIC: &[u8] = b"KrustStats1\n";
const RECORD: usize = 32;

#[derive(Default)]
pub(super) struct Statistics {
    pub(super) ranges: Vec<(i64, i64)>,
    pub(super) sums: Vec<i128>,
}

pub(super) fn open(
    root: &Path, manifest: &[u8], columns: &[(String, bool)], rows: &[usize],
) -> Result<Option<Vec<Statistics>>> {
    let path = root.join("statistics");
    let count = columns.iter().filter(|(_, text)| !text).count();
    let size = MAGIC.len() + count * rows.len() * RECORD;
    match fs::metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
        Ok(m) if !m.is_file() || m.len() != (size + 32) as u64 => return Err("invalid statistics size".into()),
        Ok(_) => {}
    }
    let data = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (body, digest) = data.split_at_checked(size).ok_or("truncated statistics")?;
    if !body.starts_with(MAGIC) || Sha256::new().chain_update(manifest).chain_update(body).finalize().as_slice() != digest {
        return Err("statistics do not match archive".into());
    }
    let mut stats: Vec<_> = columns.iter().map(|(_, text)| {
        if *text { Statistics::default() }
        else { Statistics { ranges: Vec::with_capacity(rows.len()), sums: Vec::with_capacity(rows.len()) } }
    }).collect();
    let mut records = body[MAGIC.len()..].as_chunks::<RECORD>().0.iter();
    for &n in rows {
        for ((_, text), col) in columns.iter().zip(&mut stats) {
            if *text { continue; }
            let r = records.next().ok_or("missing statistics")?;
            let lo = i64::from_le_bytes(r[..8].try_into().unwrap());
            let hi = i64::from_le_bytes(r[8..16].try_into().unwrap());
            let sum = i128::from_le_bytes(r[16..].try_into().unwrap());
            // Both endpoints must occur. With at most a million values in
            // a partition these bounds fit even for the extreme i64 values.
            let rest = (n - 1) as i128;
            let min = i128::from(lo) * rest + i128::from(hi);
            let max = i128::from(hi) * rest + i128::from(lo);
            if lo > hi || !(min..=max).contains(&sum) {
                return Err("inconsistent integer column statistics".into());
            }
            col.ranges.push((lo, hi));
            col.sums.push(sum);
        }
    }
    Ok(Some(stats))
}
