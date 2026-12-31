//! Convert a Boolean mask to ascending row positions.
use crate::error::QError;

/// Ordered offsets of the set bits in a byte. Only the first popcount
/// entries belong to the result.
/// Align each word so a lookup cannot straddle a page boundary.
#[repr(align(8))]
struct Offsets([u8; 8]);

static OFFSETS: [Offsets; 256] = {
    let mut offsets = [const { Offsets([0; 8]) }; 256];
    let mut mask = 1;
    while mask < 256 {
        let mut at = 0;
        let mut bit = 0;
        while bit < 8 {
            if mask & (1 << bit) != 0 {
                offsets[mask].0[at] = bit;
                at += 1;
            }
            bit += 1;
        }
        mask += 1;
    }
    offsets
};

pub(crate) fn positions<T: Copy + Default>(
    mask: &[bool],
    index: impl Fn(usize) -> T,
) -> Result<Vec<T>, QError> {
    collect::<true, _>(mask, count_true(mask), index)
}

/// A full match needs no index when the consumer can gather a range.
pub(crate) fn selection(mask: &[bool]) -> Result<Option<Vec<usize>>, QError> {
    let count = count_true(mask);
    if count == mask.len() {
        return Ok(None);
    }
    collect::<true, _>(mask, count, |i| i).map(Some)
}

/// Keep the rows where a delete predicate is false. An absent index
/// denotes the full range, which still needs an explicit gather.
pub(crate) fn retained<T: Copy + Default>(
    mask: &[bool],
    index: impl Fn(usize) -> T,
) -> Result<Option<Vec<T>>, QError> {
    let removed = count_true(mask);
    if removed == 0 {
        return Ok(None);
    }
    collect::<false, _>(mask, mask.len() - removed, index).map(Some)
}

fn count_true(mask: &[bool]) -> usize {
    let (words, tail) = mask.as_chunks::<8>();
    words
        .iter()
        .map(|&word| u64::from_ne_bytes(word.map(u8::from)).count_ones() as usize)
        .sum::<usize>()
        + tail.iter().filter(|&&b| b).count()
}

fn collect<const WANTED: bool, T: Copy + Default>(
    mask: &[bool],
    count: usize,
    index: impl Fn(usize) -> T,
) -> Result<Vec<T>, QError> {
    let (words, tail) = mask.as_chunks::<8>();
    let flip = if WANTED { 0 } else { 0x0101_0101_0101_0101 };
    let mut out = Vec::new();
    if count == 0 {
        return Ok(out);
    }
    let dense = count != mask.len() && mask.len() >= 8 && count > mask.len() / 16;
    let capacity = if dense { count + 8 } else { count };
    out.try_reserve_exact(capacity)
        .map_err(|_| super::limit())?;
    if count == mask.len() {
        out.extend((0..count).map(index));
        return Ok(out);
    }

    if dense {
        /*
         * Write one full batch and advance only by its population. The
         * next batch overwrites any padding, even after the last match.
         */
        out.resize(capacity, T::default());
        let mut next = 0;
        for (i, &word) in words.iter().enumerate() {
            let bits = u64::from_le_bytes(word.map(u8::from)) ^ flip;
            /*
             * Each byte is 0 or 1. The high byte of this product contains
             * the eight flags in order, without carries between bytes.
             */
            let key = (bits.wrapping_mul(0x0102_0408_1020_4080) >> 56) as u8;
            let batch = OFFSETS[key as usize].0.map(|j| index(i * 8 + j as usize));
            out[next..next + 8].copy_from_slice(&batch);
            next += key.count_ones() as usize;
        }
        out.truncate(next);
    } else {
        for (i, &word) in words.iter().enumerate() {
            let mut bits = u64::from_le_bytes(word.map(u8::from)) ^ flip;
            while bits != 0 {
                out.push(index(i * 8 + bits.trailing_zeros() as usize / 8));
                bits &= bits - 1;
            }
        }
    }
    for (i, &keep) in tail.iter().enumerate() {
        if keep == WANTED {
            out.push(index(words.len() * 8 + i));
        }
    }
    debug_assert_eq!(out.len(), count);
    Ok(out)
}

#[test]
fn each_offset_row_is_an_aligned_word() {
    for row in &OFFSETS {
        assert_eq!(size_of_val(row), 8);
        assert!(align_of_val(row) >= 8);
    }
}

#[test]
fn every_word_in_order_at_either_density_and_with_partial_tails() {
    for bits in 0u8..=255 {
        for n in 0..8 {
            for gap in [0, 256] {
                let mut mask = vec![false; gap];
                mask.extend((0..8).map(|i| bits & (1 << i) != 0));
                mask.extend([false; 8]);
                mask.extend((0..n).map(|i| i % 2 == 0));
                let expected = (0..mask.len()).filter(|&i| mask[i]).collect::<Vec<_>>();
                assert_eq!(positions(&mask, |i| i).unwrap(), expected);
                assert_eq!(
                    selection(&mask).unwrap().as_ref(),
                    (expected.len() != mask.len()).then_some(&expected)
                );
                let inverted = mask.iter().map(|b| !b).collect::<Vec<_>>();
                let kept = retained(&inverted, |i| i).unwrap();
                assert_eq!(kept, Some(expected));
                let remaining = (0..mask.len())
                    .filter(|&i| !mask[i])
                    .map(|i| i as u32)
                    .collect::<Vec<_>>();
                assert_eq!(
                    retained(&mask, |i| i as u32).unwrap(),
                    mask.contains(&true).then_some(remaining)
                );
            }
        }
    }
}
