//! Ordered row selections, branchless SIMD reductions, fused arithmetic
//! reductions (`sum(a * b)`, `wsum`, `wavg`), and parallel chunked kernels.
use crate::{ops::{agg::FloatSums, num}, pool};

/// Ordered row selection. `All` denotes an unfiltered input. `FullMatch`
/// has the same ordinals, but a filter can change column attributes.
#[derive(Clone, Copy)]
pub(crate) enum Rows<'a> {
    All(usize),
    FullMatch(usize),
    Selected(&'a [usize]),
}

impl Rows<'_> {
    pub(crate) fn source_row(self, i: usize) -> usize {
        debug_assert!(i < self.len());
        match self {
            Self::All(_) | Self::FullMatch(_) => i,
            Self::Selected(rows) => rows[i],
        }
    }

    pub(crate) fn len(self) -> usize {
        match self {
            Self::All(n) | Self::FullMatch(n) => n,
            Self::Selected(rows) => rows.len(),
        }
    }
}

/// Branchless 8-lane SIMD sum of `i64` skipping `i64::MIN`.
#[inline]
pub(crate) fn sum_long_chunk(xs: &[i64]) -> i64 {
    let mut acc = [0i64; 8];
    let (chunks, tail) = xs.as_chunks::<8>();
    for chunk in chunks {
        for i in 0..8 {
            let v = chunk[i];
            acc[i] = acc[i].wrapping_add(if v == i64::MIN { 0 } else { v });
        }
    }
    let mut total = acc.into_iter().fold(0i64, i64::wrapping_add);
    for &v in tail {
        if v != i64::MIN {
            total = total.wrapping_add(v);
        }
    }
    total
}

/// Parallel branchless `sum` of `i64` (100% bit-identical to sequential).
pub(crate) fn sum_long_parallel(xs: &[i64], threads: usize) -> i64 {
    if threads <= 1 || xs.len() < 131_072 {
        return sum_long_chunk(xs);
    }
    let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| sum_long_chunk(&xs[r]));
    parts.into_iter().fold(0i64, i64::wrapping_add)
}

/// A losslessly packed scan still reads and sums every value. The original
/// long slice remains authoritative for wide values and cold inputs.
pub(crate) fn sum_long_column(xs: &crate::Items<i64>, threads: usize) -> i64 {
    if let Some(scan) = xs.byte_scan(threads) {
        if scan.biased {
            sum_packed::<_, true>(scan.data, threads)
        } else {
            sum_packed::<_, false>(scan.data, threads)
        }
    } else if let Some(words) = xs.narrow_words(threads) {
        sum_packed::<_, false>(words, threads)
    } else {
        sum_long_parallel(xs, threads)
    }
}

fn sum_packed<T: Copy + Sync + Into<u16>, const BIASED: bool>(values: &[T], threads: usize) -> i64 {
    let parts = pool::map_chunks(values.len(), 128, 65_536, threads, |r| {
        // A bounded chunk fits in u32 even for all 65,535s.
        values[r].chunks(65_536).map(|chunk| {
            if BIASED {
                // A null contributes exactly the bias before correction.
                let raw: u32 = chunk.iter().map(|&x| match x.into() { 0 => 128, v => u32::from(v) }).sum();
                i64::from(raw) - 128 * chunk.len() as i64
            } else {
                i64::from(chunk.iter().map(|&x| u32::from(x.into())).sum::<u32>())
            }
        }).fold(0i64, i64::wrapping_add)
    });
    parts.into_iter().fold(0i64, i64::wrapping_add)
}

pub(crate) fn sum_long(xs: &[i64], rows: Rows<'_>) -> i64 {
    match rows {
        Rows::All(n) | Rows::FullMatch(n) => sum_long_parallel(&xs[..n], pool::query_threads(0)),
        Rows::Selected(indices) => {
            let mut acc = [0i64; 4];
            let (chunks, tail) = indices.as_chunks::<4>();
            for chunk in chunks {
                for i in 0..4 {
                    let v = xs[chunk[i]];
                    acc[i] = acc[i].wrapping_add(if v == i64::MIN { 0 } else { v });
                }
            }
            let mut total = acc.into_iter().fold(0i64, i64::wrapping_add);
            for &idx in tail {
                let v = xs[idx];
                if v != i64::MIN {
                    total = total.wrapping_add(v);
                }
            }
            total
        }
    }
}

/// Preserve q's eight independent running sums. Combining chunk totals
/// reassociates additions even when every chunk is a multiple of eight.
/// Count lanes after skipping nulls, including across block boundaries.
pub(crate) fn sum_float_ordered(xs: &[f64]) -> FloatSums {
    let mut acc = [0.0f64; 8];
    let mut n = 0usize;
    let (chunks, tail) = xs.as_chunks::<8>();
    for chunk in chunks {
        if chunk.iter().fold(true, |ok, &x| ok & !x.is_nan()) {
            if n & 7 == 0 {
                for i in 0..8 {
                    acc[i] += chunk[i];
                }
            } else {
                for i in 0..8 {
                    acc[(n + i) & 7] += chunk[i];
                }
            }
            n += 8;
        } else {
            for &x in chunk {
                if !x.is_nan() {
                    acc[n & 7] += x;
                    n += 1;
                }
            }
        }
    }
    for &x in tail {
        if !x.is_nan() {
            acc[n & 7] += x;
            n += 1;
        }
    }
    FloatSums::from_lanes([acc], n)
}

/// Fused 8-lane SIMD `sum(fs * ls)` or `wsum(ls, fs)` with zero intermediate
/// allocations. When `skip_derived_nan` is true (`sum px*qty`), derived NaNs
/// (e.g. `inf * 0`) are skipped as `sum` does; when false (`wsum`), any pair
/// of non-null inputs contributes its product (even if `inf * 0 = NaN`).
pub(crate) fn sum_mul_float_long_chunk(fs: &[f64], ls: &[i64], skip_derived_nan: bool) -> FloatSums {
    debug_assert_eq!(fs.len(), ls.len());
    let mut acc = [0.0f64; 8];
    let mut n = 0usize;
    let (f_chunks, f_tail) = fs.as_chunks::<8>();
    let (l_chunks, l_tail) = ls.as_chunks::<8>();
    for (fc, lc) in f_chunks.iter().zip(l_chunks) {
        let f_ok = fc.iter().fold(true, |ok, &x| ok & x.is_finite());
        let l_ok = lc.iter().fold(true, |ok, &x| ok & num::is_ordinary_i64(x));
        if f_ok && l_ok {
            if n & 7 == 0 {
                for i in 0..8 {
                    acc[i] += fc[i] * (lc[i] as f64);
                }
            } else {
                for i in 0..8 {
                    acc[(n + i) & 7] += fc[i] * (lc[i] as f64);
                }
            }
            n += 8;
        } else {
            for i in 0..8 {
                let f = fc[i];
                let l = num::as_float(lc[i], i64::MIN, i64::MAX);
                if f.is_nan() || l.is_nan() {
                    continue;
                }
                let prod = f * l;
                if skip_derived_nan && prod.is_nan() {
                    continue;
                }
                acc[n & 7] += prod;
                n += 1;
            }
        }
    }
    for (&f, &raw_l) in f_tail.iter().zip(l_tail) {
        let l = num::as_float(raw_l, i64::MIN, i64::MAX);
        if f.is_nan() || l.is_nan() {
            continue;
        }
        let prod = f * l;
        if skip_derived_nan && prod.is_nan() {
            continue;
        }
        acc[n & 7] += prod;
        n += 1;
    }
    FloatSums::from_lanes([acc], n)
}

pub(crate) fn sum_mul_float_long(fs: &[f64], ls: &[i64], skip_derived_nan: bool, threads: usize) -> FloatSums {
    if threads <= 1 || fs.len() < 131_072 {
        return sum_mul_float_long_chunk(fs, ls, skip_derived_nan);
    }
    let parts = pool::map_chunks(fs.len(), 8, 65_536, threads, |r| {
        sum_mul_float_long_chunk(&fs[r.clone()], &ls[r], skip_derived_nan)
    });
    let mut iter = parts.into_iter();
    let mut total = iter.next().unwrap_or_default();
    for p in iter {
        total.combine(p);
    }
    total
}

/// Fused 8-lane SIMD `sum(a * b)` or `wsum(a, b)` for two `f64` slices.
pub(crate) fn sum_mul_float_float_chunk(a: &[f64], b: &[f64], skip_derived_nan: bool) -> FloatSums {
    debug_assert_eq!(a.len(), b.len());
    let mut acc = [0.0f64; 8];
    let mut n = 0usize;
    let (a_chunks, a_tail) = a.as_chunks::<8>();
    let (b_chunks, b_tail) = b.as_chunks::<8>();
    for (ac, bc) in a_chunks.iter().zip(b_chunks) {
        let a_ok = ac.iter().fold(true, |ok, &x| ok & x.is_finite());
        let b_ok = bc.iter().fold(true, |ok, &x| ok & x.is_finite());
        if a_ok && b_ok {
            if n & 7 == 0 {
                for i in 0..8 {
                    acc[i] += ac[i] * bc[i];
                }
            } else {
                for i in 0..8 {
                    acc[(n + i) & 7] += ac[i] * bc[i];
                }
            }
            n += 8;
        } else {
            for i in 0..8 {
                let x = ac[i];
                let y = bc[i];
                if x.is_nan() || y.is_nan() {
                    continue;
                }
                let prod = x * y;
                if skip_derived_nan && prod.is_nan() {
                    continue;
                }
                acc[n & 7] += prod;
                n += 1;
            }
        }
    }
    for (&x, &y) in a_tail.iter().zip(b_tail) {
        if x.is_nan() || y.is_nan() {
            continue;
        }
        let prod = x * y;
        if skip_derived_nan && prod.is_nan() {
            continue;
        }
        acc[n & 7] += prod;
        n += 1;
    }
    FloatSums::from_lanes([acc], n)
}

pub(crate) fn sum_mul_float_float(a: &[f64], b: &[f64], skip_derived_nan: bool, threads: usize) -> FloatSums {
    if threads <= 1 || a.len() < 131_072 {
        return sum_mul_float_float_chunk(a, b, skip_derived_nan);
    }
    let parts = pool::map_chunks(a.len(), 8, 65_536, threads, |r| {
        sum_mul_float_float_chunk(&a[r.clone()], &b[r], skip_derived_nan)
    });
    let mut iter = parts.into_iter();
    let mut total = iter.next().unwrap_or_default();
    for p in iter {
        total.combine(p);
    }
    total
}

/// Both operands were losslessly checked before packing. At most
/// 256 * 255 * 65,535 per block, which fits in u32.
pub(crate) fn packed_product<T: Copy + Into<u16> + Sync>(a: &[u8], b: &[T], threads: usize) -> i64 {
    debug_assert_eq!(a.len(), b.len());
    let parts = pool::map_chunks(a.len(), 128, 65_536, threads, |r| {
        let mut total = 0i64;
        for (xs, ys) in a[r.clone()].chunks(256).zip(b[r].chunks(256)) {
            let sum = xs.iter().zip(ys).map(|(&x, &y)| u32::from(x) * u32::from(y.into())).sum::<u32>();
            total = total.wrapping_add(i64::from(sum));
        }
        total
    });
    parts.into_iter().fold(0i64, i64::wrapping_add)
}

/// Fused 8-lane SIMD `sum(a * b)` for long columns, including a packed operand (wrapping, skipping `i64::MIN`).
fn sum_mul_long_long_chunk<T: Copy + Into<i64>>(a: &[T], b: &[i64]) -> i64 {
    debug_assert_eq!(a.len(), b.len());
    let mut acc = [0i64; 8];
    let (a_chunks, a_tail) = a.as_chunks::<8>();
    let (b_chunks, b_tail) = b.as_chunks::<8>();
    for (ac, bc) in a_chunks.iter().zip(b_chunks) {
        for i in 0..8 {
            let x = ac[i].into();
            let y = bc[i];
            let p = if x == i64::MIN || y == i64::MIN { 0 } else { x.wrapping_mul(y) };
            acc[i] = acc[i].wrapping_add(if p == i64::MIN { 0 } else { p });
        }
    }
    let mut total = acc.into_iter().fold(0i64, i64::wrapping_add);
    for (&x, &y) in a_tail.iter().zip(b_tail) {
        let x = x.into();
        if x != i64::MIN && y != i64::MIN {
            let p = x.wrapping_mul(y);
            if p != i64::MIN {
                total = total.wrapping_add(p);
            }
        }
    }
    total
}

pub(crate) fn sum_mul_long_long<T: Copy + Into<i64> + Sync>(a: &[T], b: &[i64], threads: usize) -> i64 {
    if threads <= 1 || a.len() < 131_072 {
        return sum_mul_long_long_chunk(a, b);
    }
    let parts = pool::map_chunks(a.len(), 8, 65_536, threads, |r| {
        sum_mul_long_long_chunk(&a[r.clone()], &b[r])
    });
    parts.into_iter().fold(0i64, i64::wrapping_add)
}

/// Fused 8-lane SIMD `wavg(weights, values)` for `(Long, Float)`.
pub(crate) fn wavg_long_float_chunk(ws: &[i64], vs: &[f64]) -> FloatSums<2> {
    let mut wv = [0.0f64; 8];
    let mut ww = [0.0f64; 8];
    let mut n = 0usize;
    let (w_chunks, w_tail) = ws.as_chunks::<8>();
    let (v_chunks, v_tail) = vs.as_chunks::<8>();
    for (wc, vc) in w_chunks.iter().zip(v_chunks) {
        let w_ok = wc.iter().fold(true, |ok, &x| ok & num::is_ordinary_i64(x));
        let v_ok = vc.iter().fold(true, |ok, &x| ok & x.is_finite());
        if w_ok && v_ok {
            if n & 7 == 0 {
                for i in 0..8 {
                    let w = wc[i] as f64;
                    wv[i] += w * vc[i];
                    ww[i] += w;
                }
            } else {
                for i in 0..8 {
                    let w = wc[i] as f64;
                    let lane = (n + i) & 7;
                    wv[lane] += w * vc[i];
                    ww[lane] += w;
                }
            }
            n += 8;
        } else {
            for i in 0..8 {
                let w = num::as_float(wc[i], i64::MIN, i64::MAX);
                let v = vc[i];
                if !w.is_nan() && !v.is_nan() {
                    let lane = n & 7;
                    wv[lane] += w * v;
                    ww[lane] += w;
                    n += 1;
                }
            }
        }
    }
    for (&raw_w, &v) in w_tail.iter().zip(v_tail) {
        let w = num::as_float(raw_w, i64::MIN, i64::MAX);
        if !w.is_nan() && !v.is_nan() {
            let lane = n & 7;
            wv[lane] += w * v;
            ww[lane] += w;
            n += 1;
        }
    }
    FloatSums::from_lanes([wv, ww], n)
}

pub(crate) fn wavg_long_float(ws: &[i64], vs: &[f64], threads: usize) -> FloatSums<2> {
    if threads <= 1 || ws.len() < 131_072 {
        return wavg_long_float_chunk(ws, vs);
    }
    let parts = pool::map_chunks(ws.len(), 8, 65_536, threads, |r| {
        wavg_long_float_chunk(&ws[r.clone()], &vs[r])
    });
    let mut iter = parts.into_iter();
    let mut total = iter.next().unwrap_or_default();
    for p in iter {
        total.combine(p);
    }
    total
}

/// Order-preserving bijection from `f64` to `u64` (NaNs -> 0, matching q's nulls-first order).
#[inline(always)]
pub(crate) fn float_to_ord_u64(f: f64) -> u64 {
    if f.is_nan() {
        0
    } else {
        let b = f.to_bits();
        if (b >> 63) != 0 { !b } else { b | (1u64 << 63) }
    }
}

#[inline(always)]
pub(crate) fn ord_u64_to_float(k: u64) -> f64 {
    if k == 0 {
        f64::NAN
    } else if (k >> 63) == 0 {
        f64::from_bits(!k)
    } else {
        f64::from_bits(k & !(1u64 << 63))
    }
}

/// Integer order is monotone under q's conversion to floats, including
/// null and both infinities. Count a window around a sampled center and
/// prove that it contains both middle ranks before converting them.
pub(crate) fn compact_median<T: Copy + Sync + Into<i64>>(
    xs: &[T], null: T, inf: T, threads: usize,
) -> Option<f64> {
    const WIDTH: usize = 4096;
    let n = xs.len();
    if n < 16_384 { return None; }
    let workers = threads.min(n / 65_536).max(1);
    if !crate::memory::fits_scratch(workers * WIDTH * size_of::<usize>()) { return None; }
    let mut sample = [0i64; 64];
    for (i, x) in sample.iter_mut().enumerate() { *x = xs[i * (n / 64)].into(); }
    let center = *sample.select_nth_unstable(32).1;
    let origin = center.saturating_sub(WIDTH as i64 / 2);
    let offset = |x: i64| x.wrapping_sub(origin) as u64;
    if sample.iter().filter(|&&v| offset(v) < WIDTH as u64).count() < 32 { return None; }

    let parts = pool::map_chunks(n, 64, 65_536, threads, |rows| {
        let mut counts = vec![0usize; WIDTH];
        let mut below = 0;
        for &x in &xs[rows] {
            let value = x.into();
            let i = offset(value);
            if i < WIDTH as u64 {
                counts[i as usize] += 1;
            } else {
                below += usize::from(value < origin);
            }
        }
        (below, counts)
    });
    let mut iter = parts.into_iter();
    let (mut below, mut counts) = iter.next()?;
    for (less, page) in iter {
        below += less;
        for (total, count) in counts.iter_mut().zip(page) { *total += count; }
    }
    let low = (n - 1) / 2;
    let high = n / 2;
    if below > low { return None; }
    let mut first = None;
    for (i, count) in counts.into_iter().enumerate() {
        if count == 0 { continue; }
        below += count;
        if below > low {
            let value = num::as_float(origin.checked_add(i as i64)?, null.into(), inf.into());
            if below > high {
                return Some(num::canonical(first.map_or(value, |a: f64| (a + value) / 2.0)));
            }
            first = Some(value);
        }
    }
    None
}

/// Parallel 11-bit histogram radix-select for exact median of a native `f64`
/// slice in O(N) time without copying or sorting the 80 MB input buffer.
pub(crate) fn median_f64_slice(xs: &[f64], threads: usize) -> f64 {
    let n = xs.len();
    if n == 0 {
        return f64::NAN;
    }
    if n <= 4096 {
        let mut v = xs.to_vec();
        let mid = n / 2;
        let (lo_slice, &mut hi, _) = v.select_nth_unstable_by(mid, |a, b| num::float_order_exact(*a, *b));
        if n % 2 == 1 {
            return num::canonical(hi);
        }
        let lo = lo_slice
            .iter()
            .copied()
            .max_by(|a, b| num::float_order_exact(*a, *b))
            .unwrap();
        return num::canonical((lo + hi) / 2.0);
    }

    // Find both target ranks (for odd n, both equal n/2; for even n, n/2 - 1 and n/2).
    let target_lo = (n - 1) / 2;
    let target_hi = n / 2;
    let (k_lo, k_hi) = radix_select_pair(xs, target_lo, target_hi, threads);
    let a = ord_u64_to_float(k_lo);
    let b = ord_u64_to_float(k_hi);
    if n % 2 == 1 {
        num::canonical(b)
    } else {
        num::canonical((a + b) / 2.0)
    }
}

fn radix_select_pair(xs: &[f64], target_lo: usize, target_hi: usize, threads: usize) -> (u64, u64) {
    const BITS: u32 = 11;
    const BUCKETS: usize = 1 << BITS; // 2048 -> 16 KiB histogram (L1-resident)
    const MASK: u64 = (BUCKETS - 1) as u64;

    // Pass 1: parallel histogram on top 11 bits directly from read-only `&[f64]`.
    let shift0 = 64 - BITS; // 53
    let hist = if threads > 1 && xs.len() >= 131_072 {
        let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| {
            let mut h = vec![0usize; BUCKETS];
            for &f in &xs[r] {
                h[(float_to_ord_u64(f) >> shift0) as usize] += 1;
            }
            h
        });
        let mut iter = parts.into_iter();
        let mut merged = iter.next().unwrap();
        for p in iter {
            for (dst, src) in merged.iter_mut().zip(p) {
                *dst += src;
            }
        }
        merged
    } else {
        let mut h = vec![0usize; BUCKETS];
        for &f in xs {
            h[(float_to_ord_u64(f) >> shift0) as usize] += 1;
        }
        h
    };

    let mut acc = 0usize;
    let mut b_lo = 0usize;
    let mut offset_lo = 0usize;
    let mut b_hi = 0usize;
    let mut offset_hi = 0usize;
    let mut found_lo = false;
    for (b, &cnt) in hist.iter().enumerate() {
        if !found_lo && acc + cnt > target_lo {
            b_lo = b;
            offset_lo = target_lo - acc;
            found_lo = true;
        }
        if acc + cnt > target_hi {
            b_hi = b;
            offset_hi = target_hi - acc;
            break;
        }
        acc += cnt;
    }

    if b_lo != b_hi {
        // target_lo is the maximum element in bucket b_lo; target_hi is the minimum in bucket b_hi.
        let mut max_lo = 0u64;
        let mut min_hi = u64::MAX;
        let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| {
            let mut ml = 0u64;
            let mut mh = u64::MAX;
            for &f in &xs[r] {
                let k = float_to_ord_u64(f);
                let b = (k >> shift0) as usize;
                if b == b_lo && k > ml {
                    ml = k;
                } else if b == b_hi && k < mh {
                    mh = k;
                }
            }
            (ml, mh)
        });
        for (ml, mh) in parts {
            if ml > max_lo { max_lo = ml; }
            if mh < min_hi { min_hi = mh; }
        }
        return (max_lo, min_hi);
    }

    // Both ranks lie in bucket b_lo. If bucket is small enough, collect directly;
    // otherwise do one more read-only 11-bit histogram pass on bits 42..53!
    let bucket_count = hist[b_lo];
    let mut shift = shift0;
    let mut prefix_val = (b_lo as u64) << shift0;
    let mut prefix_mask = MASK << shift0;
    let mut rem_lo = offset_lo;
    let mut rem_hi = offset_hi;
    let mut cand_count = bucket_count;

    // Narrow directly from read-only `&[f64]` while candidate count is large (> 256K).
    while cand_count > 262_144 && shift >= BITS {
        let next_shift = shift - BITS;
        let hist2 = if threads > 1 && xs.len() >= 131_072 {
            let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| {
                let mut h = vec![0usize; BUCKETS];
                for &f in &xs[r] {
                    let k = float_to_ord_u64(f);
                    if (k & prefix_mask) == prefix_val {
                        h[((k >> next_shift) & MASK) as usize] += 1;
                    }
                }
                h
            });
            let mut iter = parts.into_iter();
            let mut merged = iter.next().unwrap();
            for p in iter {
                for (dst, src) in merged.iter_mut().zip(p) {
                    *dst += src;
                }
            }
            merged
        } else {
            let mut h = vec![0usize; BUCKETS];
            for &f in xs {
                let k = float_to_ord_u64(f);
                if (k & prefix_mask) == prefix_val {
                    h[((k >> next_shift) & MASK) as usize] += 1;
                }
            }
            h
        };
        let mut a = 0usize;
        let mut bl = 0usize;
        let mut ol = 0usize;
        let mut bh = 0usize;
        let mut oh = 0usize;
        let mut fl = false;
        for (b, &cnt) in hist2.iter().enumerate() {
            if !fl && a + cnt > rem_lo {
                bl = b;
                ol = rem_lo - a;
                fl = true;
            }
            if a + cnt > rem_hi {
                bh = b;
                oh = rem_hi - a;
                break;
            }
            a += cnt;
        }
        if bl != bh {
            let p_lo = prefix_val | ((bl as u64) << next_shift);
            let p_hi = prefix_val | ((bh as u64) << next_shift);
            let m2 = prefix_mask | (MASK << next_shift);
            let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| {
                let mut ml = 0u64;
                let mut mh = u64::MAX;
                for &f in &xs[r] {
                    let k = float_to_ord_u64(f);
                    let masked = k & m2;
                    if masked == p_lo && k > ml { ml = k; }
                    else if masked == p_hi && k < mh { mh = k; }
                }
                (ml, mh)
            });
            let (mut max_lo, mut min_hi) = (0u64, u64::MAX);
            for (ml, mh) in parts {
                if ml > max_lo { max_lo = ml; }
                if mh < min_hi { min_hi = mh; }
            }
            return (max_lo, min_hi);
        }
        prefix_val |= (bl as u64) << next_shift;
        prefix_mask |= MASK << next_shift;
        shift = next_shift;
        rem_lo = ol;
        rem_hi = oh;
        cand_count = hist2[bl];
    }

    if shift == 0 {
        return (prefix_val, prefix_val);
    }

    // Collect the small candidate slice in parallel and finish with O(M) select_nth_unstable.
    let mut cands: Vec<u64> = if threads > 1 && xs.len() >= 131_072 {
        let parts = pool::map_chunks(xs.len(), 8, 65_536, threads, |r| {
            let mut local = Vec::new();
            for &f in &xs[r] {
                let k = float_to_ord_u64(f);
                if (k & prefix_mask) == prefix_val {
                    local.push(k);
                }
            }
            local
        });
        let total_c: usize = parts.iter().map(Vec::len).sum();
        let mut all = Vec::with_capacity(total_c);
        for p in parts {
            all.extend_from_slice(&p);
        }
        all
    } else {
        let mut all = Vec::with_capacity(cand_count);
        for &f in xs {
            let k = float_to_ord_u64(f);
            if (k & prefix_mask) == prefix_val {
                all.push(k);
            }
        }
        all
    };

    let (left_part, &mut hi_val, _) = cands.select_nth_unstable(rem_hi);
    if rem_lo == rem_hi {
        (hi_val, hi_val)
    } else {
        let lo_val = left_part.iter().copied().max().unwrap();
        (lo_val, hi_val)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_totals_widen_each_full_word_block() {
        for n in [0, 1, 65_535, 65_536, 65_537, 262_147] {
            let words = vec![u16::MAX; n];
            for workers in [1, 4] {
                assert_eq!(sum_packed::<_, false>(&words, workers), n as i64 * i64::from(u16::MAX));
            }
        }
        assert_eq!(sum_packed::<_, true>(&[0u8, 128, 255, 2], 1), 1);
    }

    #[test]
    fn compact_integer_medians_count_outliers_and_preserve_float_conversion() {
        let mut rng = fastrand::Rng::with_seed(9137);
        for n in [16_384, 16_385, 262_147, 262_148] {
            let mut xs: Vec<i64> = (0..n).map(|_| rng.i64(-383..804)).collect();
            for (i, x) in xs.iter_mut().enumerate() {
                if i % 17 == 0 { *x = i64::MIN; }
                if i % 43 == 0 { *x = i64::MAX; }
                if i % 101 == 0 { *x = -i64::MAX; }
            }
            let mut ordered: Vec<_> = xs.iter().map(|&x| num::as_float(x, i64::MIN, i64::MAX)).collect();
            ordered.sort_unstable_by(|a, b| num::float_order_exact(*a, *b));
            let expected = (ordered[(n - 1) / 2] + ordered[n / 2]) / 2.0;
            for workers in [1, 4] {
                assert_eq!(compact_median(&xs, i64::MIN, i64::MAX, workers), Some(expected));
            }
        }
        for value in [i32::MIN, i32::MAX, -i32::MAX, -252, 0] {
            let xs = vec![value; 32_768];
            let got = compact_median(&xs, i32::MIN, i32::MAX, 4).unwrap();
            assert_eq!(got.to_bits(), num::canonical(num::as_float(value, i32::MIN, i32::MAX)).to_bits());
        }
        let mut xs = vec![4i64; 32_768];
        xs[..16_384].fill(1);
        assert_eq!(compact_median(&xs, i64::MIN, i64::MAX, 4), Some(2.5));
        xs[..16_384].fill(i64::MIN);
        assert_eq!(compact_median(&xs, i64::MIN, i64::MAX, 4), None);
        xs.fill(i64::MAX);
        for x in xs.iter_mut().step_by(512) { *x = 0; }
        assert_eq!(compact_median(&xs, i64::MIN, i64::MAX, 4), None);
    }

    #[test]
    fn sum_skips_null_inputs_but_includes_wrapped_totals() {
        let xs = [i64::MAX, i64::MIN, 1, 2];
        assert_eq!(sum_long(&xs, Rows::All(xs.len())), i64::MIN + 2);
        assert_eq!(sum_long(&xs, Rows::Selected(&[1, 2, 1, 2])), 2);
        assert_eq!(sum_long(&xs, Rows::Selected(&[])), 0);
        assert_eq!(sum_long(&[], Rows::All(0)), 0);
    }

    #[test]
    fn radix_median_matches_sort_on_uniform_skewed_and_special_floats() {
        let mut rng = fastrand::Rng::with_seed(9001);
        for n in [1, 2, 3, 4096, 4097, 200_000, 200_001] {
            let mut xs: Vec<f64> = (0..n).map(|_| 100.0 + rng.f64() * 10.0).collect();
            if n > 10 {
                xs[0] = f64::NAN;
                xs[1] = f64::NEG_INFINITY;
                xs[2] = f64::INFINITY;
            }
            let got = median_f64_slice(&xs, 4);
            xs.sort_by(|a, b| num::float_order_exact(*a, *b));
            let want = if n % 2 == 1 { xs[n / 2] } else { (xs[n / 2 - 1] + xs[n / 2]) / 2.0 };
            assert_eq!(got.to_bits(), num::canonical(want).to_bits(), "n={n}");
        }
        // All-identical case (tests shift == 0 termination).
        let constant = vec![42.5; 300_000];
        assert_eq!(median_f64_slice(&constant, 4), 42.5);
    }
}
