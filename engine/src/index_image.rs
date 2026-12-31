//! The index image q writes after the items of a unique, parted or grouped
//! column file, so the attribute's lookup structure maps with the column.
//! It is built from q's cell hash and a linear-probing bucket table; all
//! words are little-endian.
use std::{collections::HashMap, io};

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// A 32-bit word sign-extended to 64 bits.
fn signed(word: u32) -> u64 {
    i64::from(word as i32) as u64
}

fn guid_hash(a: u64, b: u64) -> u64 {
    let mix = |n: u64| {
        let n = (n ^ (n >> 23)).wrapping_mul(0x2127_599b_f432_5c37);
        n ^ (n >> 47)
    };
    const M: u64 = 0x8803_55f2_1e6d_1965;
    ((mix(a) ^ M).wrapping_mul(M) ^ mix(b)).wrapping_mul(M)
}

/// q's hash of one fixed-width item of type `tag`. Float zeroes and nulls
/// hash to zero.
pub(crate) fn item_hash(tag: u8, item: &[u8]) -> u64 {
    match item.len() {
        1 => u64::from(item[0]),
        2 => i64::from(i16::from_le_bytes([item[0], item[1]])) as u64,
        4 => {
            let bits = u32::from_le_bytes(item.try_into().expect("four bytes"));
            let f = f32::from_bits(bits);
            if tag == 8 && (f.is_nan() || f == 0.0) { 0 } else { signed(bits) }
        }
        8 => {
            let bits = u64::from_le_bytes(item.try_into().expect("eight bytes"));
            let f = f64::from_bits(bits);
            if matches!(tag, 9 | 15) && (f.is_nan() || f == 0.0) { 0 } else { signed((bits ^ (bits >> 32)) as u32) }
        }
        _ => {
            let a = u64::from_le_bytes(item[..8].try_into().expect("eight bytes"));
            let b = u64::from_le_bytes(item[8..16].try_into().expect("eight bytes"));
            guid_hash(a, b)
        }
    }
}

fn words(out: &mut Vec<u8>, values: impl IntoIterator<Item = i64>) {
    for value in values {
        out.extend(value.to_le_bytes());
    }
}

fn header(out: &mut Vec<u8>, tag: u8, attr: u8, internal_refs: u32, n: usize) {
    out.extend([0, 0, tag, attr]);
    out.extend(internal_refs.to_le_bytes());
    out.extend((n as u64).to_le_bytes());
}

fn buckets(out: &mut Vec<u8>, size: usize, hashes: &[u64]) {
    let mut table = vec![-1i64; size];
    /*
     * Build successor links only on long clusters. Each link skips only
     * occupied slots, including across wraparound. Empty slots are roots.
     */
    let mut skip: Option<Vec<usize>> = None;
    for (i, &hash) in hashes.iter().enumerate() {
        let mut pos = (hash.wrapping_mul(2_654_435_761) >> 11) as usize & (size - 1);
        if skip.is_none() {
            for _ in 0..64 {
                if table[pos] == -1 { break; }
                pos = (pos + 1) & (size - 1);
            }
            if table[pos] != -1 {
                skip = Some(table.iter().enumerate().map(|(j, &entry)| {
                    if entry == -1 { j } else { (j + 1) & (size - 1) }
                }).collect());
            }
        }
        if let Some(next) = &mut skip {
            while next[pos] != pos {
                next[pos] = next[next[pos]];
                pos = next[pos];
            }
            next[pos] = (pos + 1) & (size - 1);
        }
        table[pos] = i as i64;
    }
    words(out, table);
}

/// Items, an optional enumeration slot, padding to the table's capacity,
/// then the bucket table.
fn unique(out: &mut Vec<u8>, data: &[u8], width: usize, slot: Option<i64>, hashes: &[u64]) -> io::Result<()> {
    let n = hashes.len();
    let capacity = n.max(8 / width).max(1).checked_next_power_of_two().ok_or_else(|| invalid("unique image too large"))?;
    let size = capacity.checked_mul(2).ok_or_else(|| invalid("unique image too large"))?;
    out.extend_from_slice(data);
    if let Some(slot) = slot {
        out.extend(slot.to_le_bytes());
    }
    out.resize(out.len() + (capacity - n) * width, 0);
    buckets(out, size, hashes);
    Ok(())
}

/// Append the payload and index image of a column with attribute `attr`
/// (2 unique, 3 parted, 4 grouped). `slot` is present for enumerations.
pub(crate) fn write(out: &mut Vec<u8>, tag: u8, data: &[u8], width: usize, slot: Option<i64>, attr: u8) -> io::Result<()> {
    if !data.len().is_multiple_of(width) || !(2..=4).contains(&attr) {
        return Err(invalid("invalid index payload"));
    }
    let count = data.len() / width;
    let mut hashes = Vec::new();
    if attr == 2 {
        let mut seen = std::collections::HashSet::with_capacity(count);
        for item in data.chunks_exact(width) {
            if !seen.insert(item) { return Err(invalid("attribute precondition failed")); }
            hashes.push(item_hash(tag, item));
        }
        drop(seen);
        return unique(out, data, width, slot, &hashes);
    }
    let mut known: HashMap<&[u8], usize> = HashMap::new();
    let mut first = Vec::new();
    /*
     * Parted runs need only their starting offsets. Row positions are
     * serialized only for grouped columns.
     */
    let mut groups: Vec<Vec<i64>> = Vec::new();
    for (i, item) in data.chunks_exact(width).enumerate() {
        let group = match known.get(item) {
            Some(&j) => {
                if attr == 3 && j + 1 != first.len() {
                    return Err(invalid("attribute precondition failed"));
                }
                j
            }
            None => {
                let j = first.len();
                first.push(i);
                hashes.push(item_hash(tag, item));
                known.insert(item, j);
                if attr == 4 { groups.push(Vec::new()); }
                j
            }
        };
        if attr == 4 { groups[group].push(i as i64); }
    }
    drop(known);
    out.extend_from_slice(data);
    if let Some(slot) = slot {
        out.extend(slot.to_le_bytes());
    }
    out.resize(out.len() + (8 - (data.len() & 7)) % 8, 0);
    let keys: Vec<u8> = first.iter().flat_map(|&i| data[i * width..(i + 1) * width].iter().copied()).collect();
    header(out, tag, 2, u32::from(attr == 4), first.len());
    unique(out, &keys, width, slot, &hashes)?;
    header(out, 7, 0, 0, first.len() + 1);
    if attr == 3 {
        words(out, first.into_iter().chain([count]).map(|n| n as i64));
        return Ok(());
    }
    out.extend(0i64.to_le_bytes());
    let mut end = 0i64;
    for group in &groups {
        end += group.len() as i64;
        out.extend(end.to_le_bytes());
    }
    if attr == 4 {
        header(out, 7, 0, 0, count);
        words(out, groups.into_iter().flatten());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_follow_q() {
        // Ints sign-extend; float zero and null hash to zero.
        assert_eq!(item_hash(6, &(-1i32).to_le_bytes()), u64::MAX);
        assert_eq!(item_hash(9, &0f64.to_le_bytes()), 0);
        assert_eq!(item_hash(9, &f64::NAN.to_le_bytes()), 0);
    }

    #[test]
    fn a_parted_image_records_groups_and_rejects_scattered_items() {
        let data: Vec<u8> = [1i64, 1, 2].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut out = Vec::new();
        write(&mut out, 7, &data, 8, None, 3).unwrap();
        /*
         * Items, the key header (type 7, two keys), the keys and buckets,
         * then the group offsets 0 2 3.
         */
        assert_eq!(&out[..24], &data[..]);
        assert_eq!(&out[24..40], &[0, 0, 7, 2, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        let tail: Vec<i64> = out[out.len() - 24..].chunks(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect();
        assert_eq!(tail, [0, 2, 3]);
        let scattered: Vec<u8> = [1i64, 2, 1].iter().flat_map(|v| v.to_le_bytes()).collect();
        assert!(write(&mut Vec::new(), 7, &scattered, 8, None, 3).is_err());
    }
}

#[test]
fn clusters_preserve_q_probe_order() {
    for seed in 0..40u64 {
        let mut reference = vec![-1i64; 1024];
        let hashes: Vec<u64> = (0..500).map(|i| if i % 4 == 0 { seed + i } else { seed }).collect();
        for (i, &h) in hashes.iter().enumerate() {
            let mut j = (h.wrapping_mul(2_654_435_761) >> 11) as usize & 1023;
            while reference[j] != -1 { j = (j+1) & 1023; }
            reference[j] = i as i64;
        }
        let mut actual = Vec::new();
        buckets(&mut actual, 1024, &hashes);
        assert_eq!(actual, reference.into_iter().flat_map(i64::to_le_bytes).collect::<Vec<_>>());
    }
}

#[test]
fn parted_offsets_cover_empty_and_repeated_runs_without_positions() {
    for (data, offsets) in [(&[][..], &[0i64][..]), (&[3,3,7,9,9,9], &[0,2,3,6])] {
        let mut bytes = vec![];
        write(&mut bytes, 4, data, 1, None, 3).unwrap();
        let ends: Vec<_> = offsets.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert!(bytes.ends_with(&ends));
    }
    assert!(write(&mut vec![], 4, &[4,3,4], 1, None, 2).is_err());
}
