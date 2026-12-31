//! Ordering, searching and sets: grades and sorts, find, in, within, bin,
//! distinct, union, inter, except, group, cross, and random roll and deal.
use super::{
    as_long, atomic2, dict, domain, index::index, is_atom, items, length, list::{join, pick}, matches, num, position,
    rank_err, row_items, simple, table, type_err, Merge, Simple,
};
use crate::{
    Column, Table,
    error::{ErrorKind, QError},
    fast_hash::{FastHashMap, FastHashSet, FastHasher},
    items::Attr,
    pool,
    sym::{Sym, SymSpan},
    value::{Builtin, Value},
};
use std::{cmp::Ordering, hash::{Hash, Hasher}, sync::Arc};

/// A class of atom for ordering mixed lists: numbers and temporals by
/// value, then chars, symbols, guids, and anything else.
fn class(value: &Value) -> u8 {
    match value {
        Value::Char(_) => 1,
        Value::Symbol(_) | Value::Enum(..) => 2,
        Value::Guid(_) => 3,
        v if is_atom(v) => 0,
        _ => 4,
    }
}

/// The total order q sorts by: nulls first, atoms before lists, lists
/// item by item.
pub(crate) fn cmp(a: &Value, b: &Value) -> Ordering {
    // Widening preserves same-tag integer order, including each minimum null.
    match (a, b) {
        (Value::Long(x), Value::Long(y))
        | (Value::Timestamp(x), Value::Timestamp(y))
        | (Value::Timespan(x), Value::Timespan(y)) => return x.cmp(y),
        (Value::Int(x), Value::Int(y))
        | (Value::Month(x), Value::Month(y))
        | (Value::Date(x), Value::Date(y))
        | (Value::Minute(x), Value::Minute(y))
        | (Value::Second(x), Value::Second(y))
        | (Value::Time(x), Value::Time(y)) => return x.cmp(y),
        (Value::Short(x), Value::Short(y)) => return x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => return x.cmp(y),
        (Value::Byte(x), Value::Byte(y)) => return x.cmp(y),
        (Value::Float(x), Value::Float(y))
        | (Value::Datetime(x), Value::Datetime(y)) => return num::float_order_exact(*x, *y),
        (Value::Real(x), Value::Real(y)) => return num::float_order_exact(f64::from(*x), f64::from(*y)),
        _ => {}
    }
    let (la, lb) = (a.list_count(), b.list_count());
    match (la, lb) {
        (None, Some(_)) => return Ordering::Less,
        (Some(_), None) => return Ordering::Greater,
        (Some(_), Some(_)) => {
            let (x, y) = (items(a).unwrap_or_default(), items(b).unwrap_or_default());
            for (p, q) in x.iter().zip(&y) {
                let o = cmp(p, q);
                if o != Ordering::Equal {
                    return o;
                }
            }
            return x.len().cmp(&y.len());
        }
        (None, None) => {}
    }
    if let Value::Enum(d, i) = a && d.uses_ordinals() { return cmp(&d.resolve_value(*i), b); }
    if let Value::Enum(d, i) = b && d.uses_ordinals() { return cmp(a, &d.resolve_value(*i)); }
    let (ca, cb) = (class(a), class(b));
    if ca != cb {
        return ca.cmp(&cb);
    }
    match (a, b) {
        (Value::Symbol(x), Value::Symbol(y)) => x.cmp(y),
        (Value::Enum(d, i), Value::Enum(e, j)) => d.resolve(*i).cmp(&e.resolve(*j)),
        (Value::Symbol(x), Value::Enum(e, j)) => x.cmp(&e.resolve(*j)),
        (Value::Enum(d, i), Value::Symbol(y)) => d.resolve(*i).cmp(y),
        (Value::Guid(x), Value::Guid(y)) => x.cmp(y),
        (Value::Char(x), Value::Char(y)) => x.cmp(y),
        _ if ca == 0 => num::atom_order(a, b),
        _ => Ordering::Equal,
    }
}

#[cfg(test)]
fn numeric_order(a: &Value, b: &Value) -> Ordering {
    let (Some(x), Some(y)) = (Simple::of(a), Simple::of(b)) else { return Ordering::Equal };
    if !num::is_floaty(x.t()) && !num::is_floaty(y.t()) {
        return num::ints(&x.col).unwrap_or_default().first().cmp(&num::ints(&y.col).unwrap_or_default().first());
    }
    let (p, q) = (num::floats(&x.col).unwrap_or_default(), num::floats(&y.col).unwrap_or_default());
    num::float_order_exact(p.first().copied().unwrap_or(f64::NAN), q.first().copied().unwrap_or(f64::NAN))
}

/// Mixed atom lists are sorted by q datatype, then by value within a type.
pub(crate) fn mixed_order(a: &Value, b: &Value) -> Ordering {
    let (left, right) = (a.type_code(), b.type_code());
    if left < 0 && right < 0 && left != right { return right.cmp(&left); }
    cmp(a, b)
}

fn run_len<T>(values: &[T], ordered: impl Fn(&T, &T) -> bool) -> usize {
    debug_assert!(!values.is_empty());
    /*
     * Offset before splitting so no pair straddling a block is missed.
     * Compare a whole block without branches, then locate the first break.
     */
    let blocks = values[..values.len() - 1]
        .chunks(32)
        .zip(values[1..].chunks(32));
    let mut n = 1;
    for (left, right) in blocks {
        let pairs = left.iter().zip(right);
        if !pairs.clone().fold(true, |ok, (a, b)| ok & ordered(a, b)) {
            return n + pairs.take_while(|(a, b)| ordered(a, b)).count();
        }
        n += left.len();
    }
    n
}

fn run_grade<T: Ord>(values: &[T], desc: bool) -> Option<Vec<usize>> {
    let n = values.len();
    if n < 32 {
        return None;
    }
    // A reversed run must be strict so that equal rows keep their input order.
    let cmp = |a: &T, b: &T| if desc { b.cmp(a) } else { a.cmp(b) };
    let reverse = cmp(&values[0], &values[1]).is_gt();
    let ordered = |a: &T, b: &T| cmp(a, b).is_gt() == reverse;

    /*
     * Skip a key at a break only if its neighbours join in order.
     * Keep the first key after each skip to preserve the preceding join.
     * A fixed buffer bounds the work before falling back to a full sort.
     */
    let mut storage = [0; 64];
    // Amortize the scan on short vectors, allowing a few isolated late keys.
    let limit = (n / 256).clamp(4, storage.len());
    let skipped = &mut storage[..limit];
    let mut count = 0;
    let mut start = 0;
    while start < n {
        let split = start + run_len(&values[start..], ordered);
        if split == n {
            break;
        }
        let prev = split - 1;
        let row = if split + 1 == n || ordered(&values[prev], &values[split + 1]) {
            split
        } else if prev > start && ordered(&values[prev - 1], &values[split]) {
            prev
        } else {
            return None;
        };
        *skipped.get_mut(count)? = row;
        count += 1;
        start = row + 1;
    }

    if count == 0 {
        return Some(if reverse {
            (0..n).rev().collect()
        } else {
            (0..n).collect()
        });
    }
    let skipped = &mut skipped[..count];
    let mut rows = Vec::with_capacity(n);
    if reverse {
        let mut end = n;
        for &i in skipped.iter().rev() {
            rows.extend((i + 1..end).rev());
            end = i;
        }
        rows.extend((0..end).rev());
    } else {
        let mut next = 0;
        for &i in skipped.iter() {
            rows.extend(next..i);
            next = i + 1;
        }
        rows.extend(next..n);
    }

    /*
     * Merge from the back into the space reserved for the skipped rows.
     * Each retained row moves at most once. Original positions resolve ties.
     */
    let order = |&i: &usize, &j: &usize| cmp(&values[i], &values[j]).then(i.cmp(&j));
    skipped.sort_unstable_by(order);
    let mut end = rows.len();
    rows.resize(n, 0);
    for (k, i) in skipped.iter().enumerate().rev() {
        let at = rows[..end].partition_point(|j| order(j, i).is_lt());
        rows.copy_within(at..end, at + k + 1);
        rows[at + k] = *i;
        end = at;
    }
    Some(rows)
}

/// A stable sort permutation of a vector.
pub(crate) fn column_grade(c: &Column, desc: bool) -> Vec<usize> {
    use Column as C;
    let run = match c {
        C::Mixed(v) => return rows_grade(v, desc),
        C::NestedTable(t) => {
            let columns: Vec<_> = t.columns().iter().map(|(_, c)| c).collect();
            return table_grade(&columns, desc);
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => run_grade(v, desc),
        C::Ints(v) | C::Dates(v) | C::Minutes(v) | C::Months(v) | C::Seconds(v) | C::Times(v) => {
            run_grade(v, desc)
        }
        _ => None,
    };
    if let Some(rows) = run {
        return rows;
    }
    let n = c.len();
    let use_radix = n >= 4096 && n <= u32::MAX as usize;
    let use_radix_32 = use_radix && crate::memory::fits_scratch(n.saturating_mul(16));
    let use_radix_64 = use_radix && crate::memory::fits_scratch(n.saturating_mul(32));
    if let C::Symbols(v) = c
        && n >= 4096
        && let span = v.sym_span()
        && span.slots <= SYM_COUNTING_MAX_DOMAIN
        && can_count_syms(span, 0)
    {
        return counting_grade_syms(v, desc, span);
    }
    match c {
        C::Chars(v) | C::Bytes(v) if use_radix_32 => {
            return radix_grade_u32(n, |i| {
                let k = u32::from(v[i]);
                if desc { !k } else { k }
            });
        }
        C::Shorts(v) if use_radix_32 => {
            return radix_grade_u32(n, |i| i16_sort_key(v[i], desc));
        }
        C::Ints(v) | C::Dates(v) | C::Minutes(v) | C::Months(v) | C::Seconds(v) | C::Times(v)
            if use_radix_32 =>
        {
            return radix_grade_u32(n, |i| i32_sort_key(v[i], desc));
        }
        C::Reals(v) if use_radix_32 => {
            return radix_grade_u32(n, |i| real_sort_key(v[i], desc));
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) if use_radix_64 => {
            return radix_grade_u64(n, |i| i64_sort_key(v[i], desc));
        }
        C::Floats(v) | C::Datetimes(v) if use_radix_64 => {
            return radix_grade_u64(n, |i| float_sort_key(v[i], desc));
        }
        C::Enums(..) => return column_grade(&c.resolved(), desc),
        _ => {}
    }
    let mut rows: Vec<_> = (0..n).collect();
    sort_key(&mut rows, c, desc);
    rows
}

/// Order-preserving sort key for `f64` where ALL NaNs map to 0 and `-0.0`/`+0.0`
/// both map to `1 << 63` so LSB radix sort keeps exact q stability on ties.
#[inline(always)]
pub(crate) fn float_sort_key(f: f64, desc: bool) -> u64 {
    let k = if f.is_nan() {
        0
    } else if f == 0.0 {
        1u64 << 63
    } else {
        let b = f.to_bits();
        if (b >> 63) != 0 { !b } else { b | (1u64 << 63) }
    };
    if desc { !k } else { k }
}

#[inline(always)]
fn real_sort_key(f: f32, desc: bool) -> u32 {
    let k = if f.is_nan() {
        0
    } else if f == 0.0 {
        1u32 << 31
    } else {
        let b = f.to_bits();
        if (b >> 31) != 0 { !b } else { b | (1u32 << 31) }
    };
    if desc { !k } else { k }
}

#[inline(always)]
fn i64_sort_key(v: i64, desc: bool) -> u64 {
    let k = (v as u64) ^ (1u64 << 63);
    if desc { !k } else { k }
}

#[inline(always)]
fn i32_sort_key(v: i32, desc: bool) -> u32 {
    let k = (v as u32) ^ (1u32 << 31);
    if desc { !k } else { k }
}

#[inline(always)]
fn i16_sort_key(v: i16, desc: bool) -> u32 {
    let k = u32::from((v as u16) ^ (1u16 << 15));
    if desc { !k } else { k }
}

type SortPair = (u64, u32);

#[inline]
fn insertion_sort_u64(slice: &mut [SortPair]) {
    for i in 1..slice.len() {
        let cur = slice[i];
        let mut j = i;
        while j > 0 && slice[j - 1].0 > cur.0 {
            slice[j] = slice[j - 1];
            j -= 1;
        }
        slice[j] = cur;
    }
}

/// Zero-allocation stable bottom-up merge sort on L1-resident `(u64, u32)` slices
/// using the caller-provided disjoint `scratch` buffer, then writing sorted row
/// indices directly into `rows_out`.
fn stable_merge_sort_u64(
    src: &mut [SortPair],
    scratch: &mut [SortPair],
    rows_out: &mut [std::mem::MaybeUninit<usize>],
) {
    let n = src.len();
    const RUN: usize = 24;
    let mut start = 0;
    while start < n {
        let end = (start + RUN).min(n);
        insertion_sort_u64(&mut src[start..end]);
        start = end;
    }
    let mut width = RUN;
    let mut in_src = true;
    while width < n {
        let (from, to): (&[SortPair], &mut [SortPair]) = if in_src {
            (src, scratch)
        } else {
            (scratch, src)
        };
        let mut lo = 0;
        while lo < n {
            let mid = (lo + width).min(n);
            let hi = (lo + width * 2).min(n);
            if mid >= hi || from[mid - 1].0 <= from[mid].0 {
                to[lo..hi].copy_from_slice(&from[lo..hi]);
            } else {
                let (mut a, mut b, mut out) = (lo, mid, lo);
                while a < mid && b < hi {
                    if from[a].0 <= from[b].0 {
                        to[out] = from[a];
                        a += 1;
                    } else {
                        to[out] = from[b];
                        b += 1;
                    }
                    out += 1;
                }
                if a < mid {
                    to[out..hi].copy_from_slice(&from[a..mid]);
                } else if b < hi {
                    to[out..hi].copy_from_slice(&from[b..hi]);
                }
            }
            lo = hi;
        }
        in_src = !in_src;
        width <<= 1;
    }
    let final_slice = if in_src { &*src } else { &*scratch };
    for (dst, &(_, idx)) in rows_out.iter_mut().zip(final_slice.iter()) {
        dst.write(idx as usize);
    }
}

/// Zero-allocation recursive MSB-first radix sort inside an L1/L2-resident bucket.
/// Ping-pongs between `src` and `scratch` (same length) and writes final sorted row
/// indices directly into `rows_out`. Strictly stable and bounded to <= 8 recursion levels.
fn sort_bucket_msb_u64(
    src: &mut [(u64, u32)],
    scratch: &mut [(u64, u32)],
    rows_out: &mut [std::mem::MaybeUninit<usize>],
) {
    let len = src.len();
    if len <= 32 {
        insertion_sort_u64(src);
        for (dst, &(_, idx)) in rows_out.iter_mut().zip(src.iter()) {
            dst.write(idx as usize);
        }
        return;
    }
    if len <= 512 {
        stable_merge_sort_u64(src, scratch, rows_out);
        return;
    }
    let first = src[0].0;
    let mut xor_or = 0u64;
    for &(k, _) in &src[1..] {
        xor_or |= k ^ first;
    }
    if xor_or == 0 {
        for (dst, &(_, idx)) in rows_out.iter_mut().zip(src.iter()) {
            dst.write(idx as usize);
        }
        return;
    }
    let top_bit = 63 - xor_or.leading_zeros();
    let shift = top_bit.saturating_sub(7);
    let mut counts = [0usize; 256];
    for &(k, _) in src.iter() {
        counts[((k >> shift) & 0xff) as usize] += 1;
    }
    let mut offsets = [0usize; 256];
    let mut sum = 0usize;
    for b in 0..256 {
        offsets[b] = sum;
        sum += counts[b];
    }
    let mut cursor = offsets;
    for &pair in src.iter() {
        let b = ((pair.0 >> shift) & 0xff) as usize;
        let pos = cursor[b];
        cursor[b] = pos + 1;
        scratch[pos] = pair;
    }
    if shift == 0 {
        for (dst, &(_, idx)) in rows_out.iter_mut().zip(scratch.iter()) {
            dst.write(idx as usize);
        }
        return;
    }
    for b in 0..256 {
        let c = counts[b];
        if c == 0 {
            continue;
        }
        let s = offsets[b];
        let e = s + c;
        sort_bucket_msb_u64(&mut scratch[s..e], &mut src[s..e], &mut rows_out[s..e]);
    }
}

/// Stable parallel MSB-first hybrid radix sort on already-materialized `(u64, u32)`
/// pairs (`src` and `dst` of equal length `n`), writing sorted row indices to `rows`.
/// Performs a single full-array parallel MSB scatter on the top 8 varying bits, then
/// sorts each L1/L2-resident bucket independently with zero-allocation work-stealing.
fn parallel_msb_radix_u64(
    src: &mut [(u64, u32)],
    dst: &mut [std::mem::MaybeUninit<(u64, u32)>],
    rows: &mut [std::mem::MaybeUninit<usize>],
    n_threads: usize,
    precomputed: Option<(u32, Vec<[usize; 256]>)>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    let n = src.len();
    if n == 0 {
        return;
    }
    if n_threads <= 1 || n < 65_536 {
        let mut scratch = vec![(0u64, 0u32); n];
        sort_bucket_msb_u64(src, &mut scratch, rows);
        return;
    }

    let step = n.div_ceil(n_threads);
    let (shift, local_hists) = match precomputed {
        Some(pair) => pair,
        None => {
            let src_ref = &*src;
            let chunk_xors: Vec<(u64, u64)> = pool::collect_parallel(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                if start >= end {
                    return (0, 0);
                }
                let first = src_ref[start].0;
                let mut x = 0u64;
                for &(k, _) in &src_ref[start + 1..end] {
                    x |= k ^ first;
                }
                (first, x)
            });
            let first = src_ref[0].0;
            let mut xor_or = 0u64;
            for (tid, &(f, x)) in chunk_xors.iter().enumerate() {
                if tid * step < n {
                    xor_or |= x | (f ^ first);
                }
            }
            if xor_or == 0 {
                let rows_ptr = MutPtr(rows.as_mut_ptr());
                pool::for_each_task(n_threads, |tid| {
                    let start = (tid * step).min(n);
                    let end = (start + step).min(n);
                    let out = rows_ptr.ptr();
                    for (offset, &(_, idx)) in src_ref[start..end].iter().enumerate() {
                        unsafe { out.add(start + offset).write(std::mem::MaybeUninit::new(idx as usize)); }
                    }
                });
                return;
            }
            let top_bit = 63 - xor_or.leading_zeros();
            let shift = top_bit.saturating_sub(7);
            let hists = pool::collect_parallel(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                let mut h = [0usize; 256];
                for &(k, _) in &src_ref[start..end] {
                    h[((k >> shift) & 0xff) as usize] += 1;
                }
                h
            });
            (shift, hists)
        }
    };

    // Disjoint per-thread starting offsets preserve chunk order 0..n_threads (stable).
    let mut offsets = vec![[0usize; 256]; n_threads];
    let mut bucket_start = [0usize; 256];
    let mut bucket_len = [0usize; 256];
    let mut sum = 0usize;
    for b in 0..256 {
        bucket_start[b] = sum;
        for t in 0..n_threads {
            offsets[t][b] = sum;
            sum += local_hists[t][b];
        }
        bucket_len[b] = sum - bucket_start[b];
    }

    // Single parallel full-array MSB scatter `src -> dst` (writes every slot 0..n).
    {
        let src_ref = &*src;
        let dst_ptr = MutPtr(dst.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut off = offsets[tid];
            let out = dst_ptr.ptr();
            for &pair in &src_ref[start..end] {
                let b = ((pair.0 >> shift) & 0xff) as usize;
                let pos = off[b];
                off[b] = pos + 1;
                unsafe { out.add(pos).write(std::mem::MaybeUninit::new(pair)); }
            }
        });
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<(u64, u32)>(), n) };

    // If `shift == 0`, bits 0..8 were the last varying bits -> dst is fully sorted!
    if shift == 0 {
        let dst_ref = &*dst;
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let out = rows_ptr.ptr();
            for (offset, &(_, idx)) in dst_ref[start..end].iter().enumerate() {
                unsafe { out.add(start + offset).write(std::mem::MaybeUninit::new(idx as usize)); }
            }
        });
        return;
    }

    // Check for a heavily skewed single bucket (> n / 2) that warrants parallel recursion.
    let huge_bucket = bucket_len
        .iter()
        .position(|&len| len > n / 2 && len >= 131_072);

    // Process all non-huge buckets in parallel via lock-free dynamic work-stealing.
    let next_bucket = AtomicUsize::new(0);
    {
        let dst_ptr = MutPtr(dst.as_mut_ptr());
        let src_ptr = MutPtr(src.as_mut_ptr());
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |_| {
            loop {
                let b = next_bucket.fetch_add(1, Ordering::Relaxed);
                if b >= 256 {
                    break;
                }
                if Some(b) == huge_bucket {
                    continue;
                }
                let c = bucket_len[b];
                if c == 0 {
                    continue;
                }
                let s = bucket_start[b];
                unsafe {
                    let b_dst = std::slice::from_raw_parts_mut(dst_ptr.ptr().add(s), c);
                    let b_src = std::slice::from_raw_parts_mut(src_ptr.ptr().add(s), c);
                    let b_rows = std::slice::from_raw_parts_mut(rows_ptr.ptr().add(s), c);
                    sort_bucket_msb_u64(b_dst, b_src, b_rows);
                }
            }
        });
    }

    // Recurse in parallel on any single heavily skewed bucket (swapping `dst` as new `src`).
    if let Some(b) = huge_bucket {
        let s = bucket_start[b];
        let e = s + bucket_len[b];
        let src_uninit = unsafe {
            std::slice::from_raw_parts_mut(
                src[s..e].as_mut_ptr().cast::<std::mem::MaybeUninit<(u64, u32)>>(),
                e - s,
            )
        };
        parallel_msb_radix_u64(&mut dst[s..e], src_uninit, &mut rows[s..e], n_threads, None);
    }
}

/// Stable parallel MSB-first hybrid radix sort on `(u64, u32)` pairs over `0..n`
/// without pre-filling an identity permutation vector.
fn radix_grade_u64(n: usize, key_of: impl Fn(usize) -> u64 + Sync) -> Vec<usize> {
    if n <= 1 {
        return (0..n).collect();
    }
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    let first_sample = key_of(0);
    let mut sample_xor = 0u64;
    let stride = (n / 512).max(1);
    let mut si = stride;
    while si < n {
        sample_xor |= key_of(si) ^ first_sample;
        si += stride;
    }
    let pred_shift = if sample_xor == 0 {
        0u32
    } else {
        (63 - sample_xor.leading_zeros()).saturating_sub(7)
    };

    let mut src: Vec<(u64, u32)> = Vec::with_capacity(n);
    let src_ptr = MutPtr(src.as_mut_ptr());
    let step = n.div_ceil(n_threads);

    let pass0: Vec<(u64, u64, [usize; 256])> = pool::collect_parallel(n_threads, |tid| {
        let start = (tid * step).min(n);
        let end = (start + step).min(n);
        let mut h = [0usize; 256];
        if start >= end {
            return (0, 0, h);
        }
        let out = src_ptr.ptr();
        let k0 = key_of(start);
        unsafe { out.add(start).write((k0, start as u32)); }
        h[((k0 >> pred_shift) & 0xff) as usize] += 1;
        let mut x = 0u64;
        for r in start + 1..end {
            let k = key_of(r);
            unsafe { out.add(r).write((k, r as u32)); }
            x |= k ^ k0;
            h[((k >> pred_shift) & 0xff) as usize] += 1;
        }
        (k0, x, h)
    });
    unsafe { src.set_len(n); }

    let first_key = src[0].0;
    let mut xor_or = 0u64;
    for (tid, &(k0, x, _)) in pass0.iter().enumerate() {
        if tid * step < n {
            xor_or |= x | (k0 ^ first_key);
        }
    }
    let mut rows: Vec<usize> = Vec::with_capacity(n);
    if xor_or == 0 {
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let out = rows_ptr.ptr();
            for r in start..end {
                unsafe { out.add(r).write(r); }
            }
        });
        unsafe { rows.set_len(n); }
        return rows;
    }

    let exact_shift = (63 - xor_or.leading_zeros()).saturating_sub(7);
    let rows_spare = &mut rows.spare_capacity_mut()[..n];
    if n_threads == 1 {
        let mut dst: Vec<(u64, u32)> = vec![(0, 0); n];
        sort_bucket_msb_u64(&mut src, &mut dst, rows_spare);
    } else {
        let mut dst: Vec<(u64, u32)> = Vec::with_capacity(n);
        let dst_spare = &mut dst.spare_capacity_mut()[..n];
        if exact_shift == pred_shift {
            let hists: Vec<[usize; 256]> = pass0.into_iter().map(|(_, _, h)| h).collect();
            parallel_msb_radix_u64(&mut src, dst_spare, rows_spare, n_threads, Some((exact_shift, hists)));
        } else {
            parallel_msb_radix_u64(&mut src, dst_spare, rows_spare, n_threads, None);
        }
    }
    unsafe { rows.set_len(n); }
    rows
}

/// Stable parallel MSB-first hybrid radix sort on `(u64, u32)` pairs.
/// Uses sample-guided MSB bucketing in Pass 0 to avoid extra full-array DRAM
/// passes, then sorts each L1/L2-resident bucket independently in parallel.
fn radix_sort_u64(rows: &mut [usize], key_of: impl Fn(usize) -> u64 + Sync) {
    let n = rows.len();
    if n <= 1 {
        return;
    }
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    // Sample 512 strided keys to predict the top 8 varying bits for Pass 0 histogramming.
    let first_sample = key_of(rows[0]);
    let mut sample_xor = 0u64;
    let stride = (n / 512).max(1);
    let mut si = stride;
    while si < n {
        sample_xor |= key_of(rows[si]) ^ first_sample;
        si += stride;
    }
    let pred_shift = if sample_xor == 0 {
        0u32
    } else {
        (63 - sample_xor.leading_zeros()).saturating_sub(7)
    };

    let mut src: Vec<(u64, u32)> = Vec::with_capacity(n);
    let src_ptr = MutPtr(src.as_mut_ptr());
    let step = n.div_ceil(n_threads);

    // Pass 0: materialize `(key, row)` pairs, exact `xor_or`, and predicted MSB histogram.
    let pass0: Vec<(u64, u64, [usize; 256])> = {
        let rows_ref: &[usize] = rows;
        pool::collect_parallel(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut h = [0usize; 256];
            if start >= end {
                return (0, 0, h);
            }
            let out = src_ptr.ptr();
            let k0 = key_of(rows_ref[start]);
            unsafe { out.add(start).write((k0, rows_ref[start] as u32)); }
            h[((k0 >> pred_shift) & 0xff) as usize] += 1;
            let mut x = 0u64;
            for (offset, &r) in rows_ref[start + 1..end].iter().enumerate() {
                let k = key_of(r);
                unsafe { out.add(start + 1 + offset).write((k, r as u32)); }
                x |= k ^ k0;
                h[((k >> pred_shift) & 0xff) as usize] += 1;
            }
            (k0, x, h)
        })
    };
    unsafe { src.set_len(n); }

    let first_key = src[0].0;
    let mut xor_or = 0u64;
    for (tid, &(k0, x, _)) in pass0.iter().enumerate() {
        if tid * step < n {
            xor_or |= x | (k0 ^ first_key);
        }
    }
    if xor_or == 0 {
        // Every key is identical; `rows` is already in exact stable order.
        return;
    }

    let exact_shift = (63 - xor_or.leading_zeros()).saturating_sub(7);
    let rows_uninit = unsafe {
        std::slice::from_raw_parts_mut(rows.as_mut_ptr().cast::<std::mem::MaybeUninit<usize>>(), n)
    };

    if n_threads == 1 {
        let mut dst: Vec<(u64, u32)> = vec![(0, 0); n];
        sort_bucket_msb_u64(&mut src, &mut dst, rows_uninit);
    } else {
        let mut dst: Vec<(u64, u32)> = Vec::with_capacity(n);
        let dst_spare = &mut dst.spare_capacity_mut()[..n];
        if exact_shift == pred_shift {
            let hists: Vec<[usize; 256]> = pass0.into_iter().map(|(_, _, h)| h).collect();
            parallel_msb_radix_u64(&mut src, dst_spare, rows_uninit, n_threads, Some((exact_shift, hists)));
        } else {
            parallel_msb_radix_u64(&mut src, dst_spare, rows_uninit, n_threads, None);
        }
    }
}

type SortPair32 = (u32, u32);

#[inline]
fn insertion_sort_u32(slice: &mut [SortPair32]) {
    for i in 1..slice.len() {
        let cur = slice[i];
        let mut j = i;
        while j > 0 && slice[j - 1].0 > cur.0 {
            slice[j] = slice[j - 1];
            j -= 1;
        }
        slice[j] = cur;
    }
}

/// Zero-allocation stable bottom-up merge sort on L1-resident `(u32, u32)` slices.
fn stable_merge_sort_u32(
    src: &mut [SortPair32],
    scratch: &mut [SortPair32],
    rows_out: &mut [std::mem::MaybeUninit<usize>],
) {
    let n = src.len();
    const RUN: usize = 24;
    let mut start = 0;
    while start < n {
        let end = (start + RUN).min(n);
        insertion_sort_u32(&mut src[start..end]);
        start = end;
    }
    let mut width = RUN;
    let mut in_src = true;
    while width < n {
        let (from, to): (&[SortPair32], &mut [SortPair32]) = if in_src {
            (src, scratch)
        } else {
            (scratch, src)
        };
        let mut lo = 0;
        while lo < n {
            let mid = (lo + width).min(n);
            let hi = (lo + width * 2).min(n);
            if mid >= hi || from[mid - 1].0 <= from[mid].0 {
                to[lo..hi].copy_from_slice(&from[lo..hi]);
            } else {
                let (mut a, mut b, mut out) = (lo, mid, lo);
                while a < mid && b < hi {
                    if from[a].0 <= from[b].0 {
                        to[out] = from[a];
                        a += 1;
                    } else {
                        to[out] = from[b];
                        b += 1;
                    }
                    out += 1;
                }
                if a < mid {
                    to[out..hi].copy_from_slice(&from[a..mid]);
                } else if b < hi {
                    to[out..hi].copy_from_slice(&from[b..hi]);
                }
            }
            lo = hi;
        }
        in_src = !in_src;
        width <<= 1;
    }
    let final_slice = if in_src { &*src } else { &*scratch };
    for (dst, &(_, idx)) in rows_out.iter_mut().zip(final_slice.iter()) {
        dst.write(idx as usize);
    }
}

/// Zero-allocation, zero-branch L1/L2-resident radix sorter inside a `(u32, u32)` bucket.
/// After the top-level parallel MSB scatter splits keys into 256 L2-resident buckets,
/// at most 24 bits remain; 1 or 2 L1-histogram (<=11-bit) LSB passes sort each bucket
/// with zero branch mispredictions and write final row indices directly into `rows_out`.
fn sort_bucket_msb_u32(
    src: &mut [SortPair32],
    scratch: &mut [SortPair32],
    rows_out: &mut [std::mem::MaybeUninit<usize>],
) {
    let len = src.len();
    if len <= 32 {
        insertion_sort_u32(src);
        for (dst, &(_, idx)) in rows_out.iter_mut().zip(src.iter()) {
            dst.write(idx as usize);
        }
        return;
    }
    if len <= 512 {
        stable_merge_sort_u32(src, scratch, rows_out);
        return;
    }
    let first = src[0].0;
    let mut xor_or = 0u32;
    for &(k, _) in &src[1..] {
        xor_or |= k ^ first;
    }
    if xor_or == 0 {
        for (dst, &(_, idx)) in rows_out.iter_mut().zip(src.iter()) {
            dst.write(idx as usize);
        }
        return;
    }
    let low_bit = xor_or.trailing_zeros();
    let high_bit = 31 - xor_or.leading_zeros();
    let span = high_bit - low_bit + 1;

    if span <= 11 {
        let nb = 1usize << span;
        let mask = nb - 1;
        let mut counts = [0u32; 2048];
        for &(k, _) in src.iter() {
            counts[((k >> low_bit) as usize) & mask] += 1;
        }
        let mut sum = 0u32;
        for c in &mut counts[..nb] {
            let v = *c;
            *c = sum;
            sum += v;
        }
        for &(k, idx) in src.iter() {
            let b = ((k >> low_bit) as usize) & mask;
            let pos = counts[b] as usize;
            counts[b] = (pos + 1) as u32;
            rows_out[pos].write(idx as usize);
        }
        return;
    }

    if span <= 22 {
        let b0 = span / 2;
        let b1 = span - b0;
        let n0 = 1usize << b0;
        let n1 = 1usize << b1;
        let m0 = n0 - 1;
        let m1 = n1 - 1;
        let s0 = low_bit;
        let s1 = low_bit + b0;
        let mut c0 = [0u32; 2048];
        let mut c1 = [0u32; 2048];
        for &(k, _) in src.iter() {
            c0[((k >> s0) as usize) & m0] += 1;
            c1[((k >> s1) as usize) & m1] += 1;
        }
        let mut sum0 = 0u32;
        for c in &mut c0[..n0] {
            let v = *c;
            *c = sum0;
            sum0 += v;
        }
        let mut sum1 = 0u32;
        for c in &mut c1[..n1] {
            let v = *c;
            *c = sum1;
            sum1 += v;
        }
        for &pair in src.iter() {
            let b = ((pair.0 >> s0) as usize) & m0;
            let pos = c0[b] as usize;
            c0[b] = (pos + 1) as u32;
            scratch[pos] = pair;
        }
        for &(k, idx) in scratch.iter() {
            let b = ((k >> s1) as usize) & m1;
            let pos = c1[b] as usize;
            c1[b] = (pos + 1) as u32;
            rows_out[pos].write(idx as usize);
        }
        return;
    }

    // 23..=32 varying bits (e.g. single-threaded or unbucketed): 3-pass 11/11/10-bit LSB.
    let b0 = 11u32;
    let b1 = 11u32;
    let b2 = span - 22;
    let n0 = 1usize << b0;
    let n1 = 1usize << b1;
    let n2 = 1usize << b2;
    let m0 = n0 - 1;
    let m1 = n1 - 1;
    let m2 = n2 - 1;
    let s0 = low_bit;
    let s1 = low_bit + b0;
    let s2 = low_bit + b0 + b1;
    let mut c0 = [0u32; 2048];
    let mut c1 = [0u32; 2048];
    let mut c2 = [0u32; 1024];
    for &(k, _) in src.iter() {
        c0[((k >> s0) as usize) & m0] += 1;
        c1[((k >> s1) as usize) & m1] += 1;
        c2[((k >> s2) as usize) & m2] += 1;
    }
    let mut sum = 0u32;
    for c in &mut c0[..n0] {
        let v = *c;
        *c = sum;
        sum += v;
    }
    sum = 0;
    for c in &mut c1[..n1] {
        let v = *c;
        *c = sum;
        sum += v;
    }
    sum = 0;
    for c in &mut c2[..n2] {
        let v = *c;
        *c = sum;
        sum += v;
    }
    for &pair in src.iter() {
        let b = ((pair.0 >> s0) as usize) & m0;
        let pos = c0[b] as usize;
        c0[b] = (pos + 1) as u32;
        scratch[pos] = pair;
    }
    for &pair in scratch.iter() {
        let b = ((pair.0 >> s1) as usize) & m1;
        let pos = c1[b] as usize;
        c1[b] = (pos + 1) as u32;
        src[pos] = pair;
    }
    for &(k, idx) in src.iter() {
        let b = ((k >> s2) as usize) & m2;
        let pos = c2[b] as usize;
        c2[b] = (pos + 1) as u32;
        rows_out[pos].write(idx as usize);
    }
}

/// Stable parallel MSB-first hybrid radix sort on already-materialized `(u32, u32)` pairs.
fn parallel_msb_radix_u32(
    src: &mut [SortPair32],
    dst: &mut [std::mem::MaybeUninit<SortPair32>],
    rows: &mut [std::mem::MaybeUninit<usize>],
    n_threads: usize,
    precomputed: Option<(u32, Vec<[usize; 256]>)>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    let n = src.len();
    if n == 0 {
        return;
    }
    if n_threads <= 1 || n < 65_536 {
        let mut scratch = vec![(0u32, 0u32); n];
        sort_bucket_msb_u32(src, &mut scratch, rows);
        return;
    }

    let step = n.div_ceil(n_threads);
    let (shift, local_hists) = match precomputed {
        Some(pair) => pair,
        None => {
            let src_ref = &*src;
            let chunk_xors: Vec<(u32, u32)> = pool::collect_parallel(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                if start >= end {
                    return (0, 0);
                }
                let first = src_ref[start].0;
                let mut x = 0u32;
                for &(k, _) in &src_ref[start + 1..end] {
                    x |= k ^ first;
                }
                (first, x)
            });
            let first = src_ref[0].0;
            let mut xor_or = 0u32;
            for (tid, &(f, x)) in chunk_xors.iter().enumerate() {
                if tid * step < n {
                    xor_or |= x | (f ^ first);
                }
            }
            if xor_or == 0 {
                let rows_ptr = MutPtr(rows.as_mut_ptr());
                pool::for_each_task(n_threads, |tid| {
                    let start = (tid * step).min(n);
                    let end = (start + step).min(n);
                    let out = rows_ptr.ptr();
                    for (offset, &(_, idx)) in src_ref[start..end].iter().enumerate() {
                        unsafe { out.add(start + offset).write(std::mem::MaybeUninit::new(idx as usize)); }
                    }
                });
                return;
            }
            let top_bit = 31 - xor_or.leading_zeros();
            let shift = top_bit.saturating_sub(7);
            let hists = pool::collect_parallel(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                let mut h = [0usize; 256];
                for &(k, _) in &src_ref[start..end] {
                    h[((k >> shift) & 0xff) as usize] += 1;
                }
                h
            });
            (shift, hists)
        }
    };

    let mut offsets = vec![[0usize; 256]; n_threads];
    let mut bucket_start = [0usize; 256];
    let mut bucket_len = [0usize; 256];
    let mut sum = 0usize;
    for b in 0..256 {
        bucket_start[b] = sum;
        for t in 0..n_threads {
            offsets[t][b] = sum;
            sum += local_hists[t][b];
        }
        bucket_len[b] = sum - bucket_start[b];
    }

    {
        let src_ref = &*src;
        let dst_ptr = MutPtr(dst.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut off = offsets[tid];
            let out = dst_ptr.ptr();
            for &pair in &src_ref[start..end] {
                let b = ((pair.0 >> shift) & 0xff) as usize;
                let pos = off[b];
                off[b] = pos + 1;
                unsafe { out.add(pos).write(std::mem::MaybeUninit::new(pair)); }
            }
        });
    }
    let dst = unsafe { std::slice::from_raw_parts_mut(dst.as_mut_ptr().cast::<SortPair32>(), n) };

    if shift == 0 {
        let dst_ref = &*dst;
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let out = rows_ptr.ptr();
            for (offset, &(_, idx)) in dst_ref[start..end].iter().enumerate() {
                unsafe { out.add(start + offset).write(std::mem::MaybeUninit::new(idx as usize)); }
            }
        });
        return;
    }

    let huge_bucket = bucket_len
        .iter()
        .position(|&len| len > n / 2 && len >= 131_072);

    let next_bucket = AtomicUsize::new(0);
    {
        let dst_ptr = MutPtr(dst.as_mut_ptr());
        let src_ptr = MutPtr(src.as_mut_ptr());
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |_| {
            loop {
                let b = next_bucket.fetch_add(1, Ordering::Relaxed);
                if b >= 256 {
                    break;
                }
                if Some(b) == huge_bucket {
                    continue;
                }
                let c = bucket_len[b];
                if c == 0 {
                    continue;
                }
                let s = bucket_start[b];
                unsafe {
                    let b_dst = std::slice::from_raw_parts_mut(dst_ptr.ptr().add(s), c);
                    let b_src = std::slice::from_raw_parts_mut(src_ptr.ptr().add(s), c);
                    let b_rows = std::slice::from_raw_parts_mut(rows_ptr.ptr().add(s), c);
                    sort_bucket_msb_u32(b_dst, b_src, b_rows);
                }
            }
        });
    }

    if let Some(b) = huge_bucket {
        let s = bucket_start[b];
        let e = s + bucket_len[b];
        let src_uninit = unsafe {
            std::slice::from_raw_parts_mut(
                src[s..e].as_mut_ptr().cast::<std::mem::MaybeUninit<SortPair32>>(),
                e - s,
            )
        };
        parallel_msb_radix_u32(&mut dst[s..e], src_uninit, &mut rows[s..e], n_threads, None);
    }
}

/// Stable parallel MSB-first hybrid radix sort on `(u32, u32)` pairs over `0..n`
/// without pre-filling an identity permutation vector.
fn radix_grade_u32(n: usize, key_of: impl Fn(usize) -> u32 + Sync) -> Vec<usize> {
    if n <= 1 {
        return (0..n).collect();
    }
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    let first_sample = key_of(0);
    let mut sample_xor = 0u32;
    let stride = (n / 512).max(1);
    let mut si = stride;
    while si < n {
        sample_xor |= key_of(si) ^ first_sample;
        si += stride;
    }
    let pred_shift = if sample_xor == 0 {
        0u32
    } else {
        (31 - sample_xor.leading_zeros()).saturating_sub(7)
    };

    let mut src: Vec<SortPair32> = Vec::with_capacity(n);
    let src_ptr = MutPtr(src.as_mut_ptr());
    let step = n.div_ceil(n_threads);

    let pass0: Vec<(u32, u32, [usize; 256])> = pool::collect_parallel(n_threads, |tid| {
        let start = (tid * step).min(n);
        let end = (start + step).min(n);
        let mut h = [0usize; 256];
        if start >= end {
            return (0, 0, h);
        }
        let out = src_ptr.ptr();
        let k0 = key_of(start);
        unsafe { out.add(start).write((k0, start as u32)); }
        h[((k0 >> pred_shift) & 0xff) as usize] += 1;
        let mut x = 0u32;
        for r in start + 1..end {
            let k = key_of(r);
            unsafe { out.add(r).write((k, r as u32)); }
            x |= k ^ k0;
            h[((k >> pred_shift) & 0xff) as usize] += 1;
        }
        (k0, x, h)
    });
    unsafe { src.set_len(n); }

    let first_key = src[0].0;
    let mut xor_or = 0u32;
    for (tid, &(k0, x, _)) in pass0.iter().enumerate() {
        if tid * step < n {
            xor_or |= x | (k0 ^ first_key);
        }
    }
    let mut rows: Vec<usize> = Vec::with_capacity(n);
    if xor_or == 0 {
        let rows_ptr = MutPtr(rows.as_mut_ptr());
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let out = rows_ptr.ptr();
            for r in start..end {
                unsafe { out.add(r).write(r); }
            }
        });
        unsafe { rows.set_len(n); }
        return rows;
    }

    let exact_shift = (31 - xor_or.leading_zeros()).saturating_sub(7);
    let rows_spare = &mut rows.spare_capacity_mut()[..n];
    if n_threads == 1 {
        let mut dst: Vec<SortPair32> = vec![(0, 0); n];
        sort_bucket_msb_u32(&mut src, &mut dst, rows_spare);
    } else {
        let mut dst: Vec<SortPair32> = Vec::with_capacity(n);
        let dst_spare = &mut dst.spare_capacity_mut()[..n];
        if exact_shift == pred_shift {
            let hists: Vec<[usize; 256]> = pass0.into_iter().map(|(_, _, h)| h).collect();
            parallel_msb_radix_u32(&mut src, dst_spare, rows_spare, n_threads, Some((exact_shift, hists)));
        } else {
            parallel_msb_radix_u32(&mut src, dst_spare, rows_spare, n_threads, None);
        }
    }
    unsafe { rows.set_len(n); }
    rows
}

/// Stable parallel MSB-first hybrid radix sort on `(u32, u32)` pairs (8 bytes/entry).
fn radix_sort_u32(rows: &mut [usize], key_of: impl Fn(usize) -> u32 + Sync) {
    let n = rows.len();
    if n <= 1 {
        return;
    }
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };

    struct MutPtr<T>(*mut T);
    impl<T> MutPtr<T> {
        #[inline]
        fn ptr(&self) -> *mut T {
            self.0
        }
    }
    unsafe impl<T: Send> Send for MutPtr<T> {}
    unsafe impl<T: Send> Sync for MutPtr<T> {}

    let first_sample = key_of(rows[0]);
    let mut sample_xor = 0u32;
    let stride = (n / 512).max(1);
    let mut si = stride;
    while si < n {
        sample_xor |= key_of(rows[si]) ^ first_sample;
        si += stride;
    }
    let pred_shift = if sample_xor == 0 {
        0u32
    } else {
        (31 - sample_xor.leading_zeros()).saturating_sub(7)
    };

    let mut src: Vec<SortPair32> = Vec::with_capacity(n);
    let src_ptr = MutPtr(src.as_mut_ptr());
    let step = n.div_ceil(n_threads);

    let pass0: Vec<(u32, u32, [usize; 256])> = {
        let rows_ref: &[usize] = rows;
        pool::collect_parallel(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut h = [0usize; 256];
            if start >= end {
                return (0, 0, h);
            }
            let out = src_ptr.ptr();
            let k0 = key_of(rows_ref[start]);
            unsafe { out.add(start).write((k0, rows_ref[start] as u32)); }
            h[((k0 >> pred_shift) & 0xff) as usize] += 1;
            let mut x = 0u32;
            for (offset, &r) in rows_ref[start + 1..end].iter().enumerate() {
                let k = key_of(r);
                unsafe { out.add(start + 1 + offset).write((k, r as u32)); }
                x |= k ^ k0;
                h[((k >> pred_shift) & 0xff) as usize] += 1;
            }
            (k0, x, h)
        })
    };
    unsafe { src.set_len(n); }

    let first_key = src[0].0;
    let mut xor_or = 0u32;
    for (tid, &(k0, x, _)) in pass0.iter().enumerate() {
        if tid * step < n {
            xor_or |= x | (k0 ^ first_key);
        }
    }
    if xor_or == 0 {
        return;
    }

    let exact_shift = (31 - xor_or.leading_zeros()).saturating_sub(7);
    let rows_uninit = unsafe {
        std::slice::from_raw_parts_mut(rows.as_mut_ptr().cast::<std::mem::MaybeUninit<usize>>(), n)
    };

    if n_threads == 1 {
        let mut dst: Vec<SortPair32> = vec![(0, 0); n];
        sort_bucket_msb_u32(&mut src, &mut dst, rows_uninit);
    } else {
        let mut dst: Vec<SortPair32> = Vec::with_capacity(n);
        let dst_spare = &mut dst.spare_capacity_mut()[..n];
        if exact_shift == pred_shift {
            let hists: Vec<[usize; 256]> = pass0.into_iter().map(|(_, _, h)| h).collect();
            parallel_msb_radix_u32(&mut src, dst_spare, rows_uninit, n_threads, Some((exact_shift, hists)));
        } else {
            parallel_msb_radix_u32(&mut src, dst_spare, rows_uninit, n_threads, None);
        }
    }
}

const SYM_COUNTING_MAX_DOMAIN: usize = 8192;

fn can_count_syms(span: SymSpan, scratch_rows: usize) -> bool {
    let slots = span.slots * (3 * pool::query_threads(0) + 1);
    crate::memory::fits_scratch(slots.saturating_add(scratch_rows).saturating_mul(size_of::<usize>()))
}

/// Single-pass stable parallel counting sort directly from `v: &[Sym]` into a
/// newly allocated `Vec<usize>` permutation, skipping both `(0..n)` pre-fill and
/// intermediate `(key, row)` buffers.
fn counting_grade_syms(v: &[Sym], desc: bool, span: SymSpan) -> Vec<usize> {
    let n = v.len();
    let domain = span.slots;
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };
    let step = (n.div_ceil(n_threads) + 127) & !127;

    let local_hists: Vec<Vec<usize>> = pool::collect_parallel(n_threads, |tid| {
        let start = (tid * step).min(n);
        let end = (start + step).min(n);
        let mut h = vec![0usize; domain];
        for &s in &v[start..end] {
            h[span.slot(s) as usize] += 1;
        }
        h
    });

    let mut active = Vec::new();
    for id in 0..domain {
        if local_hists.iter().any(|h| h[id] != 0) {
            active.push(id as u32);
        }
    }
    if active.len() <= 1 {
        return (0..n).collect();
    }
    active.sort_unstable_by_key(|&a| span.symbol(a));
    if desc {
        active.reverse();
    }

    let mut offsets = vec![vec![0usize; domain]; n_threads];
    let mut sum = 0usize;
    for &id in &active {
        let id = id as usize;
        for t in 0..n_threads {
            offsets[t][id] = sum;
            sum += local_hists[t][id];
        }
    }

    struct MutPtr(*mut usize);
    impl MutPtr {
        #[inline]
        fn ptr(&self) -> *mut usize {
            self.0
        }
    }
    unsafe impl Send for MutPtr {}
    unsafe impl Sync for MutPtr {}

    let mut out: Vec<usize> = Vec::with_capacity(n);
    let out_ptr = MutPtr(out.as_mut_ptr());
    pool::for_each_task(n_threads, |tid| {
        let start = (tid * step).min(n);
        let end = (start + step).min(n);
        if start >= end {
            return;
        }
        let mut off = offsets[tid].clone();
        let dst = out_ptr.ptr();
        for (idx_off, &s) in v[start..end].iter().enumerate() {
            let id = span.slot(s) as usize;
            let pos = off[id];
            off[id] = pos + 1;
            unsafe { dst.add(pos).write(start + idx_off); }
        }
    });
    unsafe { out.set_len(n); }
    out
}

/// Single-pass stable parallel counting sort of an existing row permutation by `v: &[Sym]`.
fn counting_sort_syms(rows: &mut [usize], v: &[Sym], desc: bool, span: SymSpan) {
    let n = rows.len();
    let domain = span.slots;
    let threads = pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 65_536 {
        threads.min(n / 32_768).max(1)
    } else {
        1
    };
    let step = (n.div_ceil(n_threads) + 127) & !127;

    let local_hists: Vec<Vec<usize>> = {
        let rows_ref: &[usize] = rows;
        pool::collect_parallel(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut h = vec![0usize; domain];
            for &r in &rows_ref[start..end] {
                h[span.slot(v[r]) as usize] += 1;
            }
            h
        })
    };

    let mut active = Vec::new();
    for id in 0..domain {
        if local_hists.iter().any(|h| h[id] != 0) {
            active.push(id as u32);
        }
    }
    if active.len() <= 1 {
        return;
    }
    active.sort_unstable_by_key(|&a| span.symbol(a));
    if desc {
        active.reverse();
    }

    let mut offsets = vec![vec![0usize; domain]; n_threads];
    let mut sum = 0usize;
    for &id in &active {
        let id = id as usize;
        for t in 0..n_threads {
            offsets[t][id] = sum;
            sum += local_hists[t][id];
        }
    }

    struct MutPtr(*mut usize);
    impl MutPtr {
        #[inline]
        fn ptr(&self) -> *mut usize {
            self.0
        }
    }
    unsafe impl Send for MutPtr {}
    unsafe impl Sync for MutPtr {}

    let mut out: Vec<usize> = Vec::with_capacity(n);
    let out_ptr = MutPtr(out.as_mut_ptr());
    {
        let rows_ref: &[usize] = rows;
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            if start >= end {
                return;
            }
            let mut off = offsets[tid].clone();
            let dst = out_ptr.ptr();
            for &r in &rows_ref[start..end] {
                let id = span.slot(v[r]) as usize;
                let pos = off[id];
                off[id] = pos + 1;
                unsafe { dst.add(pos).write(r); }
            }
        });
    }
    unsafe { out.set_len(n); }
    rows.copy_from_slice(&out);
}

/// Stably order the current permutation by one key. For primitive keys,
/// ties in the comparator already mean equal ranks.
fn sort_key(rows: &mut [usize], column: &Column, desc: bool) {
    fn by<T>(rows: &mut [usize], xs: &[T], desc: bool, cmp: impl Fn(&T, &T) -> Ordering) {
        if desc {
            rows.sort_by(|&i, &j| cmp(&xs[j], &xs[i]));
        } else {
            rows.sort_by(|&i, &j| cmp(&xs[i], &xs[j]));
        }
    }

    let use_radix = rows.len() >= 4096 && column.len() <= u32::MAX as usize;
    let use_radix_32 = use_radix && crate::memory::fits_scratch(rows.len().saturating_mul(16));
    let use_radix_64 = use_radix && crate::memory::fits_scratch(rows.len().saturating_mul(32));
    use Column as C;
    match column {
        C::Bools(v) => by(rows, v, desc, Ord::cmp),
        C::Guids(v) => by(rows, v, desc, Ord::cmp),
        C::Chars(v) | C::Bytes(v) if use_radix_32 => {
            radix_sort_u32(rows, |i| {
                let k = u32::from(v[i]);
                if desc { !k } else { k }
            });
        }
        C::Chars(v) | C::Bytes(v) => by(rows, v, desc, Ord::cmp),
        C::Shorts(v) if use_radix_32 => radix_sort_u32(rows, |i| i16_sort_key(v[i], desc)),
        C::Shorts(v) => by(rows, v, desc, Ord::cmp),
        C::Ints(v) | C::Dates(v) | C::Minutes(v) | C::Months(v) | C::Seconds(v) | C::Times(v)
            if use_radix_32 =>
        {
            radix_sort_u32(rows, |i| i32_sort_key(v[i], desc));
        }
        C::Ints(v) | C::Dates(v) | C::Minutes(v) | C::Months(v) | C::Seconds(v) | C::Times(v) => {
            by(rows, v, desc, Ord::cmp)
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) if use_radix_64 => {
            radix_sort_u64(rows, |i| i64_sort_key(v[i], desc));
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => by(rows, v, desc, Ord::cmp),
        C::Symbols(v) if rows.len() >= 4096 => {
            let span = v.sym_span();
            if span.slots <= SYM_COUNTING_MAX_DOMAIN && can_count_syms(span, rows.len()) {
                return counting_sort_syms(rows, v, desc, span);
            }
            if !use_radix_32 || span.slots > 262_144 {
                return by(rows, v, desc, Ord::cmp);
            }
            // Rank distinct observed symbols once, then radix-sort 32-bit ranks in O(N).
            let domain = span.slots;
            let mut seen = vec![0u64; domain.div_ceil(64)];
            for &s in v.iter() {
                let id = span.slot(s) as usize;
                let w = id >> 6;
                let bit = 1u64 << (id & 63);
                if (seen[w] & bit) == 0 {
                    seen[w] |= bit;
                }
            }
            let mut active = Vec::new();
            for (w, &bits) in seen.iter().enumerate() {
                let mut m = bits;
                let base = w << 6;
                while m != 0 {
                    active.push((base + m.trailing_zeros() as usize) as u32);
                    m &= m - 1;
                }
            }
            active.sort_unstable_by_key(|&a| span.symbol(a));
            let mut rank = vec![0u32; domain];
            for (r, &id) in active.iter().enumerate() {
                rank[id as usize] = if desc { !(r as u32) } else { r as u32 };
            }
            radix_sort_u32(rows, |i| rank[span.slot(v[i]) as usize]);
        }
        C::Symbols(v) => by(rows, v, desc, Ord::cmp),
        C::Floats(v) | C::Datetimes(v) if use_radix_64 => {
            radix_sort_u64(rows, |i| float_sort_key(v[i], desc));
        }
        C::Floats(v) | C::Datetimes(v) => by(rows, v, desc, |&a, &b| num::float_order_exact(a, b)),
        C::Reals(v) if use_radix_32 => radix_sort_u32(rows, |i| real_sort_key(v[i], desc)),
        C::Reals(v) => by(rows, v, desc, |&a, &b| {
            num::float_order_exact(f64::from(a), f64::from(b))
        }),
        C::Enums(..) => sort_key(rows, &column.resolved(), desc),
        C::Mixed(_) | C::NestedTable(_) => by(rows, &compound_ranks(column), desc, Ord::cmp),
    }
}

/*
 * Seed both ends so an isolated inversion in an otherwise ordered run
 * does not make every successive row a candidate. The worst retained
 * position bounds the true prefix even while another batch is pending.
 */
#[inline(never)]
fn unordered_prefix(n: usize, k: usize, compare: impl Fn(&usize, &usize) -> Ordering) -> Vec<usize> {
    debug_assert!(k > 0 && k <= n / 8);
    let mut best = Vec::with_capacity(k * 2);
    best.extend(0..k);
    best.extend(n - k..n);
    let trim = |batch: &mut Vec<usize>| {
        let worst = *batch.select_nth_unstable_by(k - 1, &compare).1;
        batch.truncate(k);
        worst
    };
    let mut worst = trim(&mut best);
    for i in k..n - k {
        if compare(&i, &worst).is_lt() {
            best.push(i);
            if best.len() == k * 2 {
                worst = trim(&mut best);
            }
        }
    }
    best.sort_unstable_by(compare);
    best.truncate(k);
    best
}

#[derive(Clone, Copy)]
pub(crate) enum GradeLimit {
    First(usize),
    Last(usize),
}

impl GradeLimit {
    fn count(self) -> usize {
        match self {
            Self::First(k) | Self::Last(k) => k,
        }
    }
}

/// Stable first or last k positions without sorting the whole input. Merge each
/// batch of k positions into the best k so far by one linear selection.
/// Explicit ordinal ties make the result independent of partition swaps.
pub(crate) fn limited_grade(column: &Column, desc: bool, limit: GradeLimit) -> Option<Vec<usize>> {
    fn choose<T>(
        values: &[T],
        limit: GradeLimit,
        desc: bool,
        cmp: impl Fn(&T, &T) -> Ordering,
        sorted: impl Fn(bool) -> bool,
    ) -> Vec<usize> {
        let n = values.len();
        let k = limit.count();
        let tail = matches!(limit, GradeLimit::Last(_));
        let ordered = |a: &T, b: &T| if desc { cmp(b, a) } else { cmp(a, b) };
        let compare = |&i: &usize, &j: &usize| ordered(&values[i], &values[j]).then(i.cmp(&j));
        /*
         * Preserve the full grade's linear run detection without materializing
         * its permutation. In reverse runs, emit equal-key positions forwards.
         */
        if sorted(desc) {
            let first = if tail { n - k } else { 0 };
            return (first..first + k).collect();
        }
        if sorted(!desc) {
            /*
             * Reflect both the scan and the chosen rows for a suffix.
             * This keeps the last members of a run at the cutoff.
             */
            let at = |i| if tail { n - 1 - i } else { i };
            let mut best = Vec::with_capacity(k);
            let mut end = n;
            while best.len() < k {
                let mut start = end - 1;
                while start > 0 && cmp(&values[at(start - 1)], &values[at(end - 1)]).is_eq() {
                    start -= 1;
                }
                best.extend((start..end).take(k - best.len()).map(at));
                end = start;
            }
            if tail {
                best.reverse();
            }
            return best;
        }
        if tail {
            // Reverse the entire comparison, including the ordinal tie-break.
            let mut last = unordered_prefix(n, k, |i, j| compare(j, i));
            last.reverse();
            return last;
        }
        unordered_prefix(n, k, compare)
    }

    fn by_comparison<T>(
        values: &[T],
        limit: GradeLimit,
        desc: bool,
        cmp: impl Fn(&T, &T) -> Ordering,
    ) -> Vec<usize> {
        choose(values, limit, desc, &cmp, |rev| {
            values.is_sorted_by(|a, b| {
                if rev {
                    !cmp(a, b).is_lt()
                } else {
                    !cmp(a, b).is_gt()
                }
            })
        })
    }

    let n = column.len();
    if limit.count() == 0 || limit.count() > n / 8 {
        return None;
    }
    use Column as C;
    Some(match column {
        C::Bools(v) => by_comparison(v, limit, desc, Ord::cmp),
        C::Guids(v) => by_comparison(v, limit, desc, Ord::cmp),
        C::Chars(v) | C::Bytes(v) => by_comparison(v, limit, desc, Ord::cmp),
        C::Shorts(v) => by_comparison(v, limit, desc, Ord::cmp),
        C::Ints(v) | C::Dates(v) | C::Minutes(v) | C::Months(v) | C::Seconds(v) | C::Times(v) => {
            by_comparison(v, limit, desc, Ord::cmp)
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => {
            choose(v, limit, desc, Ord::cmp, |rev| {
                run_len(v, |a, b| if rev { a >= b } else { a <= b }) == n
            })
        }
        C::Symbols(v) => by_comparison(v, limit, desc, Ord::cmp),
        C::Enums(domain, ords) if !domain.uses_ordinals() => {
            by_comparison(ords, limit, desc, |&a, &b| domain.resolve(a).cmp(&domain.resolve(b)))
        }
        C::Floats(v) | C::Datetimes(v) => {
            by_comparison(v, limit, desc, |&a, &b| num::float_order_exact(a, b))
        }
        C::Reals(v) => by_comparison(v, limit, desc, |&a, &b| {
            num::float_order_exact(f64::from(a), f64::from(b))
        }),
        _ => return None,
    })
}

fn rows_grade(rows: &[Value], desc: bool) -> Vec<usize> {
    let mut perm: Vec<usize> = (0..rows.len()).collect();
    if desc { perm.sort_by(|&i, &j| mixed_order(&rows[j], &rows[i])) } else { perm.sort_by(|&i, &j| mixed_order(&rows[i], &rows[j])) }
    perm
}

fn table_grade(columns: &[&Column], desc: bool) -> Vec<usize> {
    let n = columns.first().map_or(0, |c| c.len());
    let mut perm: Vec<usize> = (0..n).collect();
    // Each stable sort preserves the order of the less significant keys.
    for column in columns.iter().rev() {
        sort_key(&mut perm, column, desc);
    }
    perm
}

/// Mixed and nested keys can compare equal without being identical items.
/// Preserve their dense ranks from the ascending grade in both directions.
fn compound_ranks(c: &Column) -> Vec<usize> {
    let perm = column_grade(c, false);
    let mut ranks = vec![0; c.len()];
    let mut rank = 0;
    for (k, &i) in perm.iter().enumerate() {
        if k > 0 && c.item(perm[k - 1]) != c.item(i) {
            rank += 1;
        }
        ranks[i] = rank;
    }
    ranks
}

/// Row positions, including for a dictionary. Keys can be arbitrary values
/// and must never be treated as offsets into either half of a dictionary.
pub(crate) fn grade_positions(x: &Value, desc: bool) -> Result<Vec<usize>, QError> {
    let values = match x {
        Value::Dict(d) => match d.values() {
            v @ (Value::Vector(_) | Value::List(_)) => v,
            _ => return Err(type_err()),
        },
        _ => x,
    };
    Ok(match values {
        Value::Vector(c) => column_grade(c, desc),
        Value::List(items) => {
            if let Some(first) = items.first()
                && items.iter().all(Value::is_atom)
                && items.iter().any(|v| class(v) != class(first))
            {
                return Err(type_err());
            }
            rows_grade(items, desc)
        }
        Value::Table(t) => {
            let columns: Vec<&Column> = t.columns().iter().map(|(_, c)| c).collect();
            table_grade(&columns, desc)
        }
        _ => return Err(rank_err()),
    })
}

/// Only `iasc` and `idesc` project the ordered positions onto dictionary keys.
pub(crate) fn grade(x: &Value, desc: bool) -> Result<Value, QError> {
    let perm = grade_positions(x, desc)?;
    if let Value::Dict(d) = x {
        return Ok(pick(d.keys(), &perm));
    }
    Ok(Value::Vector(Column::Longs(perm.into_iter().map(|i| i as i64).collect())))
}

fn perm_of(x: &Value, desc: bool) -> Result<Vec<usize>, QError> {
    if let Value::List(rows) = x { return Ok(rows_grade(rows, desc)); }
    grade_positions(x, desc)
}

/// `asc` and `desc`. An ascending vector gets the sorted attribute.
pub(crate) fn sort(x: &Value, desc: bool) -> Result<Value, QError> {
    match x {
        Value::Vector(c) => {
            let sorted = c.select_rows(&column_grade(c, desc));
            Ok(Value::Vector(if desc { sorted } else { sorted.with_attr(Attr::Sorted) }))
        }
        Value::List(_) => Ok(match pick(x, &perm_of(x, desc)?) {
            Value::List(items) if !desc => Value::List(items.with_attr(Attr::Sorted)),
            Value::Vector(c) if !desc => Value::Vector(c.with_attr(Attr::Sorted)),
            sorted => sorted,
        }),
        Value::Dict(d) if !d.is_keyed_table() => {
            let perm = perm_of(d.values(), desc)?;
            let values = match pick(d.values(), &perm) {
                Value::Vector(c) if !desc => Value::Vector(c.with_attr(Attr::Sorted)),
                v => v,
            };
            dict(pick(d.keys(), &perm), values)
        }
        Value::Table(t) => {
            let perm = perm_of(x, desc)?;
            let sorted = t.select_rows(&perm);
            if desc || sorted.columns().is_empty() {
                return Ok(Value::Table(Arc::new(sorted)));
            }
            let attr = if sorted.columns().len() == 1 { Attr::Sorted } else { Attr::Parted };
            let mut columns = sorted.columns().to_vec();
            if columns[0].1.has(attr) {
                columns[0].1 = columns[0].1.with_attr(attr);
            }
            Ok(Value::Table(Arc::new(Table::new(columns).map_err(|_| type_err())?.with_attr(Attr::Sorted))))
        }
        Value::Dict(d) => {
            let perm = perm_of(d.values(), desc)?;
            dict(pick(d.keys(), &perm), pick(d.values(), &perm))
        }
        _ => Err(rank_err()),
    }
}

/// Scatter the requested rank or bucket once into the original row order.
fn map_ranks(x: &Value, value: impl Fn(i64) -> i64) -> Result<Value, QError> {
    let perm = perm_of(x, false)?;
    let mut ranks = vec![0i64; perm.len()];
    for (r, &i) in perm.iter().enumerate() {
        ranks[i] = value(r as i64);
    }
    Ok(Value::Vector(Column::Longs(ranks.into())))
}

/// `rank`: each item's position in sorted order.
pub(crate) fn rank(x: &Value) -> Result<Value, QError> {
    map_ranks(x, std::convert::identity)
}

/// `n xrank y`: the bucket of each item when the sorted items fill `n`
/// buckets.
pub(crate) fn xrank(x: &Value, y: &Value) -> Result<Value, QError> {
    let n = as_long(x).ok_or_else(type_err)?;
    let count = y.list_count().ok_or_else(type_err)? as i64;
    map_ranks(y, |r| n.wrapping_mul(r).div_euclid(count.max(1)))
}

/// `` `c xasc t `` and `xdesc`: sort a table by the named columns.
pub(crate) fn xsort(x: &Value, y: &Value, desc: bool) -> Result<Value, QError> {
    let names: Vec<Sym> = match x {
        Value::Symbol(s) => vec![*s],
        Value::Vector(Column::Symbols(v)) => v.to_vec(),
        Value::List(v) if v.is_empty() => return Ok(y.clone()),
        _ => return Err(type_err()),
    };
    let (keys, t) = match y {
        Value::Table(t) => (None, Arc::clone(t)),
        Value::Dict(d) if d.is_keyed_table() => {
            let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
            let mut columns = k.columns().to_vec();
            columns.extend(v.columns().iter().cloned());
            (Some((Arc::clone(k), Arc::clone(v))), Arc::new(Table::new(columns).map_err(|_| type_err())?))
        }
        _ => return Err(type_err()),
    };
    // With no sort keys every row ties. Preserve the table and its attributes.
    if names.is_empty() {
        return Ok(y.clone());
    }
    let columns = names.iter().map(|n| t.column(&n.name_key()).map_err(|_| QError::with_text(ErrorKind::Other, n.to_string()))).collect::<Result<Vec<_>, _>>()?;
    let perm = table_grade(&columns, desc);
    let mark = |source: &Table| -> Result<Value, QError> {
        let mut out: Vec<(String, Value)> = Vec::new();
        for (n, c) in source.select_rows(&perm).columns() {
            let c = if !desc && n.as_str() == names[0].name_key().as_ref() && c.has(Attr::Sorted) { c.with_attr(Attr::Sorted) } else { c.clone() };
            out.push((n.clone(), Value::column(c)));
        }
        table(out)
    };
    match keys {
        None => mark(&t),
        Some((k, v)) => dict(mark(&k)?, mark(&v)?),
    }
}

fn int_family(t: i16) -> bool {
    matches!(t, 1 | 4 | 5 | 6 | 7)
}

/// Whether atoms or vectors of types `a` and `b` may be searched for one
/// another.
fn searchable(a: i16, b: i16) -> bool {
    a == b || (int_family(a) && int_family(b)) || (a == 20 && b == 11) || (a == 11 && b == 20)
}

/// A hashable form of an atom, equal for items `?` treats as equal.
#[derive(Clone, PartialEq, Eq, Hash)]
enum ExactFindKey {
    Int(i64),
    Float(u64),
    Sym(Sym),
    Guid([u8; 16]),
}

impl ExactFindKey {
    /*
     * Search first checks compatible type families, then compares widened
     * integer sentinels. Neither tolerant q match nor bitwise identity has
     * the right semantics for sorting and finding floating-point nulls.
     */
    fn float(f: f64) -> Self {
        Self::Float(if f.is_nan() { u64::MAX } else if f == 0.0 { 0 } else { f.to_bits() })
    }

    fn at(c: &Column, i: usize) -> Option<Self> {
        use Column as C;
        Some(match c {
            C::Bools(v) => Self::Int(i64::from(v[i])),
            C::Bytes(v) | C::Chars(v) => Self::Int(i64::from(v[i])),
            C::Shorts(v) => Self::Int(if v[i] == i16::MIN { i64::MIN } else { i64::from(v[i]) }),
            C::Ints(v) | C::Months(v) | C::Dates(v) | C::Minutes(v) | C::Seconds(v) | C::Times(v) =>
                Self::Int(if v[i] == i32::MIN { i64::MIN } else { i64::from(v[i]) }),
            C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => Self::Int(v[i]),
            C::Symbols(v) => Self::Sym(v[i]),
            C::Guids(v) => Self::Guid(v[i]),
            C::Reals(v) => Self::float(f64::from(v[i])),
            C::Floats(v) | C::Datetimes(v) => Self::float(v[i]),
            /*
             * Simple resolves domains before matching. Nested values use
             * their own comparison machinery.
             */
            C::Mixed(_) | C::NestedTable(_) | C::Enums(..) => return None,
        })
    }
}

fn hash_keys(s: &Simple) -> impl Iterator<Item = ExactFindKey> {
    (0..s.len()).filter_map(|i| ExactFindKey::at(&s.col, i))
}

/// Position of each item of `ys` in `xs`, or the count of `xs`.
fn find_simple(xs: &Simple, ys: &Simple) -> Result<Value, QError> {
    if !searchable(xs.t(), ys.t()) {
        return Err(type_err());
    }
    let wrap = |found: Vec<i64>| if ys.atom { Value::Long(found[0]) } else { Value::Vector(Column::Longs(found.into())) };
    if !xs.atom && xs.col.attr() == Attr::Sorted {
        /*
         * Search the column's own items when the types agree; otherwise
         * compare in a common representation.
         */
        if let Some(found) = sorted_find_borrowed(&xs.col, &ys.col) {
            return Ok(wrap(found));
        }
        if let Ok(keys) = num::comparable(xs, ys) {
            return Ok(wrap(sorted_find(&keys, ys.len())));
        }
    }
    /*
     * An index of each item's first position, kept with the column so
     * repeated lookups build it once.
     */
    let index: Arc<FirstPositions> = xs.col.cached(|| FirstPositions::of(xs));
    let found: Vec<i64> = hash_keys(ys).map(|k| index.positions.get(&k).copied().unwrap_or(index.count) as i64).collect();
    Ok(wrap(found))
}

/// Key pairs for which both q match and exact search use item equality.
fn same_exact_type(a: &Column, b: &Column) -> bool {
    a.type_code() == b.type_code() && matches!(a.type_code(), 1 | 2 | 4..=7 | 10..=14 | 16..=19)
}

/// Positional row matching ignores column names.
pub(super) fn exact_key_columns(keys: &Table, probes: &Table) -> bool {
    let a = keys.columns();
    let b = probes.columns();
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((_, x), (_, y))| same_exact_type(x, y))
}

/// Exact same-tag dictionary keys. Arithmetic probes a fixed pair of
/// indexes, while concatenation adds unseen destinations in input order.
pub(super) struct DictIndex<'a> {
    positions: FastHashMap<ExactFindKey, usize>,
    probes: &'a Column,
}

impl<'a> DictIndex<'a> {
    pub(super) fn new(keys: &Value, probes: &'a Value) -> Option<Self> {
        let (Value::Vector(a), Value::Vector(b)) = (keys, probes) else { return None };
        if !same_exact_type(a, b) {
            return None;
        }
        let mut positions = FastHashMap::default();
        for row in 0..a.len() {
            positions.entry(ExactFindKey::at(a, row)?).or_insert(row);
        }
        Some(Self { positions, probes: b })
    }

    pub(super) fn distinct(&self) -> usize { self.positions.len() }

    pub(super) fn probe(&self, row: usize) -> Option<usize> {
        self.positions.get(&ExactFindKey::at(self.probes, row)?).copied()
    }

    pub(super) fn probe_or_append(&mut self, row: usize, next: usize) -> Option<usize> {
        let key = ExactFindKey::at(self.probes, row).expect("exact primitive key");
        let at = *self.positions.entry(key).or_insert(next);
        (at != next).then_some(at)
    }
}

/// Direct-indexed lookup table for symbol columns (`u32::MAX` = absent).
struct SymFirstPositions(Vec<u32>);

impl SymFirstPositions {
    fn of(keys: &[Sym]) -> Self {
        let domain = Sym::max_id();
        let mut first = vec![u32::MAX; domain];
        for (i, &s) in keys.iter().enumerate() {
            let slot = &mut first[s.raw_id() as usize];
            if *slot == u32::MAX {
                *slot = i as u32;
            }
        }
        Self(first)
    }

    #[inline(always)]
    fn get(&self, s: Sym) -> Option<usize> {
        let pos = *self.0.get(s.raw_id() as usize)?;
        (pos != u32::MAX).then_some(pos as usize)
    }
}

// A compact dimension can be probed by direct addressing. Validate both
// extrema before subtracting them and retain the first duplicate, matching
// the hash path. Build only for joins large enough to amortize the scan.
fn dense_hits<T: Copy + Ord + Into<i64> + Sync>(keys: &[T], probes: &[T]) -> Option<Vec<Option<usize>>> {
    if probes.len() < 4096 || keys.len() > probes.len().saturating_mul(2) || keys.len() > u32::MAX as usize {
        return None;
    }
    let lo = keys.iter().copied().min()?.into();
    let hi = keys.iter().copied().max()?.into();
    if hi.abs_diff(lo) >= keys.len().saturating_mul(4).min(1 << 24) as u64 { return None; }
    let domain = (hi - lo) as usize + 1;
    if !crate::memory::fits_scratch(domain * size_of::<u32>()) { return None; }
    let mut index = vec![u32::MAX; domain];
    for (i, &value) in keys.iter().enumerate().rev() {
        index[(value.into() - lo) as usize] = i as u32;
    }
    let mut hits = vec![None; probes.len()];
    let workers = pool::query_threads(0).min(probes.len() / 32_768).max(1);
    pool::for_each_chunk_mut(&mut hits, workers, |start, out| {
        for (slot, &probe) in out.iter_mut().zip(&probes[start..]) {
            let id = probe.into().wrapping_sub(lo) as u64;
            if id < domain as u64 {
                let pos = index[id as usize];
                if pos != u32::MAX { *slot = Some(pos as usize); }
            }
        }
    });
    Some(hits)
}

/// Try a single exact key column. Prefer the column-owned index when admitted.
/// A declined cache must not force a single probe to materialize every key.
pub(super) fn exact_first_hits(keys: &Column, probes: &Column) -> Option<Vec<Option<usize>>> {
    if !same_exact_type(keys, probes) {
        return None;
    }
    if probes.is_empty() {
        return Some(Vec::new());
    }
    let hits = match (keys, probes) {
        (Column::Longs(k), Column::Longs(p)) => dense_hits(&k[..], &p[..]),
        (Column::Ints(k), Column::Ints(p)) => dense_hits(&k[..], &p[..]),
        (Column::Shorts(k), Column::Shorts(p)) => dense_hits(&k[..], &p[..]),
        (Column::Bytes(k), Column::Bytes(p)) => dense_hits(&k[..], &p[..]),
        _ => None,
    };
    if hits.is_some() { return hits; }
    // The persistent index has both a row cap and a per-entry workspace allowance.
    const MAX_CACHED_ROWS: usize = 1 << 20;
    let budget = crate::memory::index_budget();
    if keys.len() > MAX_CACHED_ROWS || (budget > 0 && keys.len() > budget / 128) {
        if probes.len() != 1 {
            return None;
        }
        let hit = match (keys, probes) {
            (Column::Longs(xs), Column::Longs(ys)) => xs.iter().position(|x| *x == ys[0]),
            (Column::Symbols(xs), Column::Symbols(ys)) => xs.iter().position(|x| *x == ys[0]),
            _ => (0..keys.len()).find(|&row| same_column_item_across(keys, row, probes, 0)),
        };
        return Some(vec![hit]);
    }
    if let (Column::Symbols(k_syms), Column::Symbols(p_syms)) = (keys, probes)
        && Sym::max_id() <= 262_144
        && k_syms.len() < u32::MAX as usize
    {
        let index = keys.cached(|| SymFirstPositions::of(k_syms));
        let threads = pool::query_threads(0);
        if threads > 1 && p_syms.len() >= 131_072 {
            let parts = pool::map_chunks(p_syms.len(), 64, 65_536, threads, |r| {
                p_syms[r].iter().map(|&s| index.get(s)).collect::<Vec<_>>()
            });
            let mut out = Vec::with_capacity(p_syms.len());
            for p in parts {
                out.extend_from_slice(&p);
            }
            return Some(out);
        }
        return Some(p_syms.iter().map(|&s| index.get(s)).collect());
    }
    let index = keys.cached(|| FirstPositions::of(&Simple { col: keys.clone(), atom: false }));
    Some((0..probes.len()).map(|r| {
        let key = ExactFindKey::at(probes, r).expect("exact primitive key");
        index.positions.get(&key).copied()
    }).collect())
}

/// The first position of each distinct item of a column.
struct FirstPositions {
    positions: FastHashMap<ExactFindKey, usize>,
    count: usize,
}

impl FirstPositions {
    fn of(xs: &Simple) -> Self {
        /*
         * Long, low-cardinality symbol columns can outlive the query.
         * Grow with observed distinct values rather than the row count.
         */
        let mut positions = FastHashMap::with_capacity_and_hasher(xs.len().min(64), Default::default());
        for (i, k) in hash_keys(xs).enumerate() {
            positions.entry(k).or_insert(i);
        }
        Self { positions, count: xs.len() }
    }
}

/// The first position of `y` among sorted `xs`, or their count.
fn first_sorted<T>(xs: &[T], y: &T, order: impl Fn(&T, &T) -> Ordering) -> i64 {
    let p = xs.partition_point(|x| order(x, y) == Ordering::Less);
    if p < xs.len() && order(&xs[p], y) == Ordering::Equal { p as i64 } else { xs.len() as i64 }
}

/// Binary search over a sorted column's own items for needles of the same
/// type, without copying the column.
fn sorted_find_borrowed(xs: &Column, ys: &Column) -> Option<Vec<i64>> {
    use Column as C;
    fn each<T>(xs: &[T], ys: &[T], order: impl Fn(&T, &T) -> Ordering + Copy) -> Option<Vec<i64>> {
        Some(ys.iter().map(|y| first_sorted(xs, y, order)).collect())
    }
    match (xs, ys) {
        (C::Longs(a), C::Longs(b)) | (C::Timestamps(a), C::Timestamps(b)) | (C::Timespans(a), C::Timespans(b)) => each(a, b, i64::cmp),
        (C::Ints(a), C::Ints(b)) | (C::Months(a), C::Months(b)) | (C::Dates(a), C::Dates(b)) | (C::Minutes(a), C::Minutes(b))
        | (C::Seconds(a), C::Seconds(b)) | (C::Times(a), C::Times(b)) => each(a, b, i32::cmp),
        (C::Shorts(a), C::Shorts(b)) => each(a, b, i16::cmp),
        (C::Bytes(a), C::Bytes(b)) | (C::Chars(a), C::Chars(b)) => each(a, b, u8::cmp),
        (C::Floats(a), C::Floats(b)) | (C::Datetimes(a), C::Datetimes(b)) => each(a, b, |p, q| num::float_order_exact(*p, *q)),
        (C::Reals(a), C::Reals(b)) => each(a, b, |p, q| num::float_order_exact(f64::from(*p), f64::from(*q))),
        (C::Symbols(a), C::Symbols(b)) => each(a, b, Sym::cmp),
        (C::Guids(a), C::Guids(b)) => each(a, b, <[u8; 16]>::cmp),
        _ => None,
    }
}

/// Find in sorted items by binary search over a common representation:
/// the first position of each sought item, or the count.
fn sorted_find(keys: &num::Keys, m: usize) -> Vec<i64> {
    (0..m).map(|i| match keys {
        num::Keys::Int(a, b) => first_sorted(a, &b[i], |p, q| p.cmp(q)),
        /*
         * Find is exact for floats, as q's is (`1.0 in 1.0+1e-15` is 0b):
         * only nulls equal nulls and the two zeros equal each other.
         */
        num::Keys::Float(a, b) => first_sorted(a, &b[i], |p, q| num::float_order_exact(*p, *q)),
        num::Keys::Sym(a, b) => first_sorted(a, &b[i], |p, q| p.cmp(q)),
        num::Keys::Guid(a, b) => first_sorted(a, &b[i], |p, q| p.cmp(q)),
    }).collect()
}

/// `x?y`: where `y` first occurs in `x`.
pub(crate) fn find(x: &Value, y: &Value) -> Result<Value, QError> {
    if let (Value::Vector(Column::Chars(hay)), Value::Char(needle)) = (x, y) {
        return Ok(Value::Long(
            memchr::memchr(*needle, hay).unwrap_or(hay.len()) as i64,
        ));
    }
    match x {
        Value::Vector(_) => match y {
            Value::List(items) if items.is_empty() => Ok(Value::Vector(Column::Longs(Default::default()))),
            Value::List(items) => Ok(Value::from_items(items.iter().map(|i| find(x, i)).collect::<Result<_, _>>()?)),
            Value::Vector(_) => find_simple(&simple(x)?, &simple(y)?),
            y if is_atom(y) => find_simple(&simple(x)?, &simple(y)?),
            _ => Err(type_err()),
        },
        Value::List(items) => Ok(Value::Long(position(items, y).unwrap_or(items.len()) as i64)),
        Value::Dict(d) if d.is_keyed_table() => {
            let Value::Table(values) = d.values() else { unreachable!() };
            let row = match y {
                Value::Dict(r) => super::items(r.values()).map(Value::from_items).ok_or_else(type_err)?,
                _ => return Err(type_err()),
            };
            let rows = row_items(values);
            let at = Value::Long(position(&rows, &row).unwrap_or(rows.len()) as i64);
            index(d.keys(), &at)
        }
        Value::Dict(d) => {
            let positions = find(d.values(), y)?;
            index(d.keys(), &positions)
        }
        Value::Table(t) => {
            if let Value::Table(other) = y {
                let found = table_positions(t, other)?.into_iter().map(|pos| pos.unwrap_or(t.row_count()) as i64).collect();
                return Ok(Value::Vector(Column::Longs(found)));
            }
            let rows = row_items(t);
            let row_of = |v: &Value| -> Result<Value, QError> {
                match v {
                    Value::Dict(r) => Ok(Value::from_items(super::items(r.values()).ok_or_else(type_err)?)),
                    _ => Err(type_err()),
                }
            };
            Ok(Value::Long(position(&rows, &row_of(y)?).unwrap_or(rows.len()) as i64))
        }
        _ => Err(type_err()),
    }
}

/// `x in y`.
pub(crate) fn in_(x: &Value, y: &Value) -> Result<Value, QError> {
    let y = match y {
        Value::Dict(d) => d.values().clone(),
        Value::Table(_) => return Err(if is_atom(x) { type_err() } else { length() }),
        y if is_atom(y) => Value::from_items(vec![y.clone()]),
        y => y.clone(),
    };
    if let (Value::List(keys), Value::List(probes)) = (&y, x)
        && let Some(mask) = short_string_members(probes, keys)
    {
        return Ok(Value::Vector(Column::Bools(mask.into())));
    }
    let count = y.list_count().unwrap_or(0) as i64;
    let member = |p: Value| -> Result<Value, QError> {
        Ok(match p {
            Value::Long(i) => Value::Bool(i < count),
            Value::Vector(Column::Longs(v)) => Value::Vector(Column::Bools(v.iter().map(|&i| i < count).collect())),
            _ => return Err(type_err()),
        })
    };
    match (&y, x) {
        (Value::List(items), Value::Vector(_)) if !items.is_empty() => Ok(Value::Bool(position(items, x).is_some())),
        (Value::List(keys), Value::List(probes))
            if probes.iter().all(|v| matches!(v, Value::Vector(_))) =>
        {
            Ok(Value::Vector(Column::Bools(
                list_members(probes, keys).into(),
            )))
        }
        (_, Value::List(items)) => {
            if items.is_empty() {
                return Ok(Value::Vector(Column::Bools(Default::default())));
            }
            Ok(Value::from_items(items.iter().map(|i| in_(i, &y)).collect::<Result<_, _>>()?))
        }
        (Value::List(items), _) => Ok(Value::Bool(position(items, x).is_some())),
        (Value::Vector(c), Value::Vector(_)) if c.attr() != Attr::Sorted => {
            let (haystack, probes) = (simple(&y)?, simple(x)?);
            if !searchable(haystack.t(), probes.t()) { return Err(type_err()); }
            let index = haystack.col.cached(|| FirstPositions::of(&haystack));
            let mask = hash_keys(&probes).map(|k| index.positions.contains_key(&k)).collect();
            Ok(Value::Vector(Column::Bools(mask)))
        }
        _ => member(find(&y, x)?),
    }
}

/// `x within (lo;hi)`.
pub(crate) fn within(x: &Value, y: &Value) -> Result<Value, QError> {
    let bounds = match y {
        Value::Vector(_) | Value::List(_) => items(y).expect("a list"),
        _ => return Err(type_err()),
    };
    let [lo, hi] = &bounds[..] else { return Err(length()) };
    let above = atomic2(lo, x, Merge::Compare(Builtin::LessEqual), &|a, b| num::compare(Builtin::LessEqual, a, b))?;
    let below = atomic2(x, hi, Merge::Compare(Builtin::LessEqual), &|a, b| num::compare(Builtin::LessEqual, a, b))?;
    atomic2(&above, &below, Merge::Keep(Builtin::And), &|a, b| num::min_max(Builtin::And, a, b))
}

/// `x bin y` and `x binr y`: for each `y`, the last index whose item is at
/// most `y` (or -1), or the first whose item is at least `y` (or count).
pub(crate) fn bin(x: &Value, y: &Value, right: bool) -> Result<Value, QError> {
    match x {
        Value::Dict(d) => {
            let positions = bin(d.values(), y, right)?;
            index(d.keys(), &positions)
        }
        Value::Table(t) => {
            /*
             * A row of dictionaries may itself form a table. Keep that
             * normalization for mixed and nested cells on either side.
             */
            if let Value::Table(probes) = y
                && t.columns()
                    .iter()
                    .chain(probes.columns())
                    .all(|(_, c)| !matches!(c, Column::Mixed(_) | Column::NestedTable(_)))
            {
                let compare = |i, j| {
                    for ((_, left), (_, right)) in t.columns().iter().zip(probes.columns()) {
                        let order = cmp(&left.item(i), &right.item(j));
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    t.columns().len().cmp(&probes.columns().len())
                };
                let found = (0..probes.row_count())
                    .map(|j| boundary(t.row_count(), right, |i| compare(i, j)))
                    .collect();
                return Ok(Value::Vector(Column::Longs(found)));
            }
            let rows = row_items(t);
            let Value::Table(other) = y else { return Err(type_err()) };
            let found: Vec<i64> = row_items(other).iter().map(|r| search(&rows, r, right)).collect();
            Ok(Value::Vector(Column::Longs(found.into())))
        }
        Value::Vector(Column::Longs(xs)) if matches!(y, Value::Long(_) | Value::Vector(Column::Longs(_))) => {
            let find = |q: &i64| {
                // Preserve the original midpoint sequence, even on unsorted inputs.
                boundary(xs.len(), right, |i| xs[i].cmp(q))
            };
            match y {
                Value::Long(q) => Ok(Value::Long(find(q))),
                Value::Vector(Column::Longs(q)) => Ok(Value::Vector(Column::Longs(q.iter().map(find).collect()))),
                _ => unreachable!(),
            }
        }
        Value::Vector(c) => {
            if let Some(s) = Simple::of(y)
                && !searchable(c.type_code(), s.t())
            {
                return Err(type_err());
            }
            let find = |v: &Value| boundary(c.len(), right, |i| cmp(&c.item(i), v));
            match y {
                Value::Vector(q) => Ok(Value::Vector(Column::Longs((0..q.len()).map(|i| find(&q.item(i))).collect()))),
                y if is_atom(y) => Ok(Value::Long(find(y))),
                _ => Err(type_err()),
            }
        }
        Value::List(rows) => Ok(Value::Long(search(rows, y, right))),
        _ => Err(type_err()),
    }
}

fn search(rows: &[Value], y: &Value, right: bool) -> i64 {
    boundary(rows.len(), right, |i| cmp(&rows[i], y))
}

fn boundary(len: usize, right: bool, compare: impl Fn(usize) -> Ordering) -> i64 {
    let (mut lo, mut hi) = (0usize, len);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let o = compare(mid);
        let go_right = if right { o == Ordering::Less } else { o != Ordering::Greater };
        if go_right { lo = mid + 1 } else { hi = mid }
    }
    if right { lo as i64 } else { lo as i64 - 1 }
}

fn hash_column_item<H: Hasher>(column: &Column, row: usize, state: &mut H) {
    match column {
        Column::Bools(v) => v[row].hash(state),
        Column::Guids(v) => v[row].hash(state),
        Column::Bytes(v) | Column::Chars(v) => v[row].hash(state),
        Column::Shorts(v) => v[row].hash(state),
        Column::Ints(v)
        | Column::Months(v)
        | Column::Dates(v)
        | Column::Minutes(v)
        | Column::Seconds(v)
        | Column::Times(v) => v[row].hash(state),
        Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => v[row].hash(state),
        Column::Reals(v) => {
            let f = v[row];
            (if f.is_nan() { u32::MAX } else if f == 0.0 { 0 } else { f.to_bits() }).hash(state);
        }
        Column::Floats(v) | Column::Datetimes(v) => {
            let f = v[row];
            (if f.is_nan() { u64::MAX } else if f == 0.0 { 0 } else { f.to_bits() }).hash(state);
        }
        Column::Symbols(v) => v[row].hash(state),
        Column::Enums(domain, v) if domain.uses_ordinals() => v[row].hash(state),
        Column::Enums(domain, v) => domain.resolve(v[row]).hash(state),
        Column::NestedTable(t) => {
            for (name, column) in t.columns() { name.hash(state); hash_column_item(column, row, state); }
        }
        Column::Mixed(v) => hash_value(&v[row], state),
    }
}

/// Legacy mixed-column bucket identity. This uses exact floating hashes,
/// so it cannot be used to accelerate general tolerant q match.
fn hash_value<H: Hasher>(value: &Value, state: &mut H) {
    value.type_code().hash(state);
    match value {
        Value::Vector(c) => (0..c.len()).for_each(|i| hash_column_item(c, i, state)),
        Value::List(items) => items.iter().for_each(|v| hash_value(v, state)),
        atom => if let Some(c) = Column::singleton(atom) { hash_column_item(&c, 0, state) },
    }
}

pub(crate) fn same_column_item_across(left: &Column, a: usize, right: &Column, b: usize) -> bool {
    compare_items(left, a, right, b)
}

pub(crate) fn same_column_item(column: &Column, a: usize, b: usize) -> bool {
    compare_items(column, a, column, b)
}

// Specialize the shared comparison when both rows come from one column.
#[inline(always)]
fn compare_items(left: &Column, a: usize, right: &Column, b: usize) -> bool {
    match (left, right) {
        (Column::Bools(x), Column::Bools(y)) => x[a] == y[b],
        (Column::Guids(x), Column::Guids(y)) => x[a] == y[b],
        (Column::Bytes(x), Column::Bytes(y)) | (Column::Chars(x), Column::Chars(y)) => x[a] == y[b],
        (Column::Shorts(x), Column::Shorts(y)) => x[a] == y[b],
        (Column::Ints(x), Column::Ints(y))
        | (Column::Months(x), Column::Months(y))
        | (Column::Dates(x), Column::Dates(y))
        | (Column::Minutes(x), Column::Minutes(y))
        | (Column::Seconds(x), Column::Seconds(y))
        | (Column::Times(x), Column::Times(y)) => x[a] == y[b],
        (Column::Longs(x), Column::Longs(y))
        | (Column::Timestamps(x), Column::Timestamps(y))
        | (Column::Timespans(x), Column::Timespans(y)) => x[a] == y[b],
        (Column::Reals(x), Column::Reals(y)) => num::float_order_exact(f64::from(x[a]), f64::from(y[b])) == Ordering::Equal,
        (Column::Floats(x), Column::Floats(y)) | (Column::Datetimes(x), Column::Datetimes(y)) => {
            num::float_order_exact(x[a], y[b]) == Ordering::Equal
        }
        (Column::Symbols(x), Column::Symbols(y)) => x[a] == y[b],
        (Column::Enums(dx, x), Column::Enums(dy, y)) => dx.resolve_value(x[a]) == dy.resolve_value(y[b]),
        (Column::Symbols(x), Column::Enums(dy, y)) => !dy.uses_ordinals() && x[a] == dy.resolve(y[b]),
        (Column::Enums(dx, x), Column::Symbols(y)) => !dx.uses_ordinals() && dx.resolve(x[a]) == y[b],
        (Column::NestedTable(x), Column::NestedTable(y)) => x.columns().len() == y.columns().len()
            && x.columns().iter().zip(y.columns()).all(|((xn, xc), (yn, yc))| xn == yn && same_column_item_across(xc, a, yc, b)),
        (Column::Mixed(x), Column::Mixed(y)) => matches(&x[a], &y[b]),
        _ => false,
    }
}

pub(crate) fn columns_compatible(a: &Column, b: &Column) -> bool {
    matches!(
        (a, b),
        (Column::Symbols(_), Column::Enums(..)) | (Column::Enums(..), Column::Symbols(_))
    ) || std::mem::discriminant(a) == std::mem::discriminant(b)
}

pub(crate) fn hash_table_row(columns: &[&Column], row: usize) -> u64 {
    let mut hasher = FastHasher::default();
    for column in columns {
        hash_column_item(column, row, &mut hasher);
    }
    hasher.finish()
}

pub(crate) fn same_table_row(columns: &[&Column], a: usize, b: usize) -> bool {
    columns.iter().all(|c| same_column_item(c, a, b))
}

pub(crate) fn same_table_row_across(left: &[&Column], lrow: usize, right: &[&Column], rrow: usize) -> bool {
    left.iter().zip(right).all(|(l, r)| same_column_item_across(l, lrow, r, rrow))
}

/// Keep the usual single candidate inline. Only two different keys
/// with the same hash need an overflow list, in first encounter order.
#[derive(Default)]
pub(crate) struct RowCandidates {
    first: FastHashMap<u64, usize>,
    collisions: FastHashMap<u64, Vec<usize>>,
}

impl RowCandidates {
    /// Return the earliest matching candidate, or store and return a fresh
    /// row or group number. Hash equality alone never implies a match.
    pub(crate) fn insert(
        &mut self,
        hash: u64,
        candidate: usize,
        equal: impl Fn(usize) -> bool,
    ) -> usize {
        use std::collections::hash_map::Entry;
        let first = match self.first.entry(hash) {
            Entry::Vacant(slot) => return *slot.insert(candidate),
            Entry::Occupied(slot) => *slot.get(),
        };
        if equal(first) {
            return first;
        }
        let more = self.collisions.entry(hash).or_default();
        if let Some(found) = more.iter().copied().find(|&at| equal(at)) {
            return found;
        }
        more.push(candidate);
        candidate
    }

    fn find(&self, hash: u64, equal: impl Fn(usize) -> bool) -> Option<usize> {
        let &first = self.first.get(&hash)?;
        if equal(first) { return Some(first); }
        self.collisions.get(&hash)?.iter().copied().find(|&at| equal(at))
    }
}

/// Group rows within a fixed set of key columns. Single numeric columns
/// can reuse exact search keys without a type tag.
pub(crate) struct GroupIndex<'a> {
    columns: &'a [&'a Column],
    candidates: RowCandidates,
}

impl<'a> GroupIndex<'a> {
    pub(crate) fn new(columns: &'a [&'a Column]) -> Self {
        Self {
            columns,
            candidates: RowCandidates::default(),
        }
    }

    fn other_key(&self, row: usize) -> u64 {
        if let [column] = self.columns
            && !matches!(column, Column::Guids(_))
        {
            match ExactFindKey::at(column, row) {
                Some(ExactFindKey::Int(i)) => return i as u64,
                Some(ExactFindKey::Float(bits)) => return bits,
                _ => {}
            }
        }
        hash_table_row(self.columns, row)
    }

    pub(crate) fn insert(
        &mut self,
        row: usize,
        next: usize,
        first: impl Fn(usize) -> usize,
    ) -> usize {
        /*
         * One numeric or symbol column can provide a map key directly.
         * Keep the representative check for every bucket and all types.
         */
        let key = match self.columns {
            [Column::Longs(values)] => values[row] as u64,
            [Column::Symbols(values)] => values[row].id() as u64,
            _ => self.other_key(row),
        };
        self.candidates
            .insert(key, next, |g| same_table_row(self.columns, first(g), row))
    }
}

/// Map each probe to the first matching row. Callers apply their own
/// shape and type rules before sharing the positional lookup. Keep all
/// distinct keys within a hash bucket and verify matches across columns.
pub(super) fn first_row_positions(
    keys: &[&Column], key_len: usize, probes: &[&Column], probe_len: usize,
) -> Vec<Option<usize>> {
    if let ([key], [probe]) = (keys, probes)
        && key.len() == key_len && probe.len() == probe_len
        && let Some(hits) = exact_first_hits(key, probe)
    {
        return hits;
    }
    let mut index = RowCandidates::default();
    index.first.reserve(key_len.min(64));
    for row in 0..key_len {
        index.insert(hash_table_row(keys, row), row, |first| same_table_row(keys, first, row));
    }
    (0..probe_len).map(|row| {
        index.find(hash_table_row(probes, row), |at| same_table_row_across(probes, row, keys, at))
    }).collect()
}

/// Group row indices `0..len` by equal rows across `cols`, preserving order of
/// first appearance. Returns `(representative_row, member_rows)` per group.
pub(crate) fn columns_groups(cols: &[&Column], len: usize) -> Vec<(usize, Vec<usize>)> {
    group_rows(cols, len, |i| i)
}

/// Share group discovery between qSQL indices and the signed indices
/// returned by q group, building each member list in its final type.
fn group_rows<T>(
    cols: &[&Column],
    len: usize,
    position: impl Fn(usize) -> T,
) -> Vec<(usize, Vec<T>)> {
    group_batches(cols, len, position, usize::MAX, |_, _| Ok(())).expect("infallible collection")
}

/// Drain full batches before growing a member list. The original
/// representative survives every drain. The caller consumes the final
/// suffix of each group in order of first appearance.
pub(crate) fn group_batches<T>(
    cols: &[&Column],
    len: usize,
    position: impl Fn(usize) -> T,
    limit: usize,
    mut drain: impl FnMut(usize, &[T]) -> Result<(), QError>,
) -> Result<Vec<(usize, Vec<T>)>, QError> {
    let mut index = GroupIndex::new(cols);
    let mut groups: Vec<(usize, Vec<T>)> = Vec::new();
    for row in 0..len {
        let g = index.insert(row, groups.len(), |g| groups[g].0);
        if g == groups.len() {
            groups.push((row, vec![position(row)]));
        } else {
            let (first, rows) = &mut groups[g];
            if rows.len() == limit {
                drain(*first, rows)?;
                rows.clear();
            }
            rows.push(position(row));
        }
    }
    Ok(groups)
}

/// Compare two rows across `cols` lexicographically using q's order.
pub(crate) fn cmp_table_rows(cols: &[&Column], a: usize, b: usize) -> Ordering {
    for col in cols {
        let o = cmp(&col.item(a), &col.item(b));
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

pub(crate) fn table_first_positions(t: &Table) -> Vec<usize> {
    let cols: Vec<&Column> = t.columns().iter().map(|(_, c)| c).collect();
    let mut index = RowCandidates::default();
    let mut kept = Vec::new();
    for row in 0..t.row_count() {
        let first = index.insert(hash_table_row(&cols, row), row, |first| {
            same_table_row(&cols, first, row)
        });
        if first == row {
            kept.push(row);
        }
    }
    kept
}

fn table_groups(t: &Table) -> Vec<(usize, Vec<i64>)> {
    let cols: Vec<&Column> = t.columns().iter().map(|(_, c)| c).collect();
    group_rows(&cols, t.row_count(), |i| i as i64)
}

fn string_index_fits(len: usize) -> bool {
    let budget = crate::memory::index_budget();
    len >= 32 && (budget == 0 || len <= budget / 128)
}

/// A list of strings has exact byte equality, independent of the inner
/// attributes. A single atom or other kind of list keeps the q match path.
fn string_keys(items: &[Value], max_width: usize) -> Option<impl Iterator<Item = &[u8]> + Clone> {
    if !items
        .iter()
        .all(|v| matches!(v, Value::Vector(Column::Chars(bytes)) if bytes.len() <= max_width))
    {
        return None;
    }
    Some(items.iter().map(|v| match v {
        Value::Vector(Column::Chars(bytes)) => &bytes[..],
        _ => unreachable!(),
    }))
}

/// Reconsider hashing as the number of groups doubles. Don't restart a
/// long scan for a few late arrivals. Bound the bytes hashed per key by
/// both the groups already seen and the number of rows left to search.
fn grouping_keys(
    items: &[Value],
    row: usize,
    groups: usize,
) -> Option<impl Iterator<Item = &[u8]>> {
    if groups < 8
        || !groups.is_power_of_two()
        || row / groups >= groups
        || !string_index_fits(items.len())
    {
        return None;
    }
    let remaining = items.len() - row;
    string_keys(items, groups.min(remaining / 4).saturating_mul(32))
}

fn unique_indices<K: Hash + Eq>(keys: impl Iterator<Item = K>) -> Vec<usize> {
    let mut seen = FastHashSet::default();
    keys.enumerate()
        .filter_map(|(i, k)| seen.insert(k).then_some(i))
        .collect()
}

// Within one integer type equality is exact, including the null and
// infinity bit patterns. Avoid constructing tagged search keys per row.
// A verified domain also lets the second pass end once all IDs occurred.
fn integer_first<T: Copy + Ord + Hash + Into<i64> + Sync>(xs: &[T]) -> Vec<usize> {
    let fallback = || unique_indices(xs.iter().copied());
    if xs.len() < 1024 { return fallback(); }
    let limit = (xs.len() / 2).min(1 << 20) as u64;
    let bounds = |vs: &[T]| (vs.iter().copied().min().unwrap().into(), vs.iter().copied().max().unwrap().into());
    let (lo, hi): (i64, i64) = bounds(&xs[..128]);
    if lo.abs_diff(hi) >= limit { return fallback(); }
    let (lo, hi) = pool::map_chunks(xs.len(), 64, 65_536, pool::query_threads(0), |r| bounds(&xs[r]))
        .into_iter().reduce(|(a, b), (x, y)| (a.min(x), b.max(y))).unwrap();
    if lo.abs_diff(hi) >= limit { return fallback(); }
    let domain = (hi - lo) as usize + 1;
    let words = domain.div_ceil(64);
    if !crate::memory::fits_scratch(words * size_of::<u64>()) { return fallback(); }
    let mut seen = vec![0u64; words];
    let mut kept = Vec::new();
    for (i, &v) in xs.iter().enumerate() {
        let id = (v.into() - lo) as usize;
        let word = &mut seen[id / 64];
        let bit = 1 << (id % 64);
        if *word & bit == 0 {
            *word |= bit;
            kept.push(i);
            if kept.len() == domain { break; }
        }
    }
    kept
}

/// Indices of the first occurrence of each distinct item.
fn first_positions(x: &Value) -> Result<Vec<usize>, QError> {
    match x {
        Value::Vector(Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs)) => Ok(integer_first(&xs[..])),
        Value::Vector(Column::Ints(xs) | Column::Dates(xs) | Column::Months(xs) | Column::Minutes(xs)
            | Column::Seconds(xs) | Column::Times(xs)) => Ok(integer_first(&xs[..])),
        Value::Vector(Column::Shorts(xs)) => Ok(integer_first(&xs[..])),
        Value::Vector(Column::Chars(xs) | Column::Bytes(xs)) => Ok(integer_first(&xs[..])),
        Value::Vector(Column::Bools(xs)) => Ok(integer_first(&xs[..])),
        Value::Vector(Column::Symbols(syms)) if Sym::max_id() <= 262_144 => {
            let domain = Sym::max_id();
            let words = domain.div_ceil(64);
            let threads = pool::query_threads(0);
            if threads > 1
                && syms.len() >= 131_072
                && crate::memory::fits_scratch(words.saturating_mul(8).saturating_mul(threads))
            {
                let parts = pool::map_chunks(syms.len(), 64, 65_536, threads, |r| {
                    let mut seen = vec![0u64; words];
                    let mut local = Vec::new();
                    for (offset, &s) in syms[r.clone()].iter().enumerate() {
                        let id = s.raw_id() as usize;
                        let w = id >> 6;
                        let bit = 1u64 << (id & 63);
                        if (seen[w] & bit) == 0 {
                            seen[w] |= bit;
                            local.push((r.start + offset, id));
                        }
                    }
                    local
                });
                let mut seen = vec![0u64; words];
                let mut kept = Vec::new();
                for local in parts {
                    for (pos, id) in local {
                        let w = id >> 6;
                        let bit = 1u64 << (id & 63);
                        if (seen[w] & bit) == 0 {
                            seen[w] |= bit;
                            kept.push(pos);
                        }
                    }
                }
                return Ok(kept);
            }
            let mut seen = vec![0u64; words];
            let mut kept = Vec::new();
            for (i, &s) in syms.iter().enumerate() {
                let id = s.raw_id() as usize;
                let w = id >> 6;
                let bit = 1u64 << (id & 63);
                if (seen[w] & bit) == 0 {
                    seen[w] |= bit;
                    kept.push(i);
                }
            }
            Ok(kept)
        }
        Value::Vector(_) => Ok(unique_indices(hash_keys(&simple(x)?))),
        Value::List(items) => {
            let mut kept: Vec<usize> = Vec::new();
            for (i, item) in items.iter().enumerate() {
                if !kept.iter().any(|&k| matches(&items[k], item)) {
                    kept.push(i);
                    if let Some(keys) = grouping_keys(items, i, kept.len()) {
                        return Ok(unique_indices(keys));
                    }
                }
            }
            Ok(kept)
        }
        Value::Table(t) => Ok(table_first_positions(t)),
        _ => Err(type_err()),
    }
}

/// `distinct`.
pub(crate) fn distinct(x: &Value) -> Result<Value, QError> {
    let kept = first_positions(x)?;
    Ok(match (x, pick(x, &kept)) {
        (Value::Vector(c), Value::Vector(d)) => {
            let attr = match c.attr() {
                Attr::Sorted => Attr::Sorted,
                Attr::Grouped | Attr::Unique => Attr::Unique,
                Attr::Parted | Attr::None => Attr::None,
            };
            Value::Vector(d.with_attr(attr))
        }
        (_, Value::List(items)) => Value::from_items(items.to_vec()),
        (_, v) => v,
    })
}

fn set_operand(x: &Value) -> Result<Value, QError> {
    match x {
        Value::Dict(d) if d.is_keyed_table() => Ok(d.values().clone()),
        Value::Dict(d) => Ok(d.values().clone()),
        x => Ok(x.clone()),
    }
}

/// `x union y`.
pub(crate) fn union(x: &Value, y: &Value) -> Result<Value, QError> {
    if matches!(x, Value::Dict(_)) || matches!(y, Value::Dict(_)) {
        return Err(type_err());
    }
    distinct(&join(x, y)?)
}

/// Row match compares positions, ignoring column names. Only dispatch to
/// exact row hashing where equal tags imply the same key relation. In
/// particular mixed values and floats require tolerant q match.
pub(super) fn table_positions(haystack: &Table, probes: &Table) -> Result<Vec<Option<usize>>, QError> {
    if exact_key_columns(haystack, probes) {
        let keys: Vec<_> = haystack.columns().iter().map(|(_, c)| c).collect();
        let wanted: Vec<_> = probes.columns().iter().map(|(_, c)| c).collect();
        return super::joins::match_first_positions(&wanted, probes.row_count(), &keys, haystack.row_count());
    }
    let rows = row_items(haystack);
    Ok(row_items(probes).iter().map(|r| position(&rows, r)).collect())
}

// A small set of short strings is common for categorical filters. Use
// exact bytes, with a direct lookup for one-byte spellings. If any probe
// has another type, defer to the usual nested and mixed-list semantics.
fn short_string_members(probes: &[Value], keys: &[Value]) -> Option<Vec<bool>> {
    if probes.len() < 1024 || !(1..=32).contains(&keys.len()) { return None; }
    let mut one = [false; 256];
    let mut other = FastHashSet::default();
    let mut lengths = 0u64;
    for bytes in string_keys(keys, 63)? {
        if let &[b] = bytes {
            one[b as usize] = true;
        } else {
            lengths |= 1 << bytes.len();
            other.insert(bytes);
        }
    }
    let threads = pool::query_threads(0);
    if !crate::memory::fits_scratch(probes.len()) { return None; }
    let mut parts = pool::map_chunks(probes.len(), 128, 16_384, threads, |r| {
        let mut mask = Vec::with_capacity(r.len());
        for v in &probes[r] {
            let Value::Vector(Column::Chars(bytes)) = v else { return None };
            let hit = match &bytes[..] {
                [b] => one[*b as usize],
                s => s.len() < 64 && lengths & (1 << s.len()) != 0 && other.contains(s),
            };
            mask.push(hit);
        }
        Some(mask)
    });
    if parts.len() == 1 { return parts.pop()?; }
    let mut mask = Vec::with_capacity(probes.len());
    for part in parts { mask.extend(part?); }
    Some(mask)
}

/// Borrow the original lists. For repeated searches, count the comparisons
/// already made so early hits don't pay to index the entire right operand.
fn list_members(probes: &[Value], keys: &[Value]) -> Vec<bool> {
    let mut mask = Vec::with_capacity(probes.len());
    let mut work = (keys.len() + probes.len()).saturating_mul(4);
    for probe in probes {
        let hit = position(keys, probe);
        mask.push(hit.is_some());
        work = work.saturating_sub(hit.unwrap_or(keys.len()));
        if work == 0 {
            break;
        }
    }
    let rest = &probes[mask.len()..];
    let width = rest.len().min(keys.len()).saturating_mul(8);
    if !rest.is_empty()
        && string_index_fits(probes.len().min(keys.len()))
        && let Some(needles) = string_keys(rest, width)
        && let Some(haystack) = string_keys(keys, width)
    {
        use std::collections::HashSet;
        if probes.len() < keys.len() {
            // Mark hits on the smaller side, then visit probes in order, including duplicates.
            let mut missing = needles.clone().collect::<HashSet<_>>();
            for key in haystack {
                if missing.remove(key) && missing.is_empty() {
                    break;
                }
            }
            mask.extend(needles.map(|bytes| !missing.contains(bytes)));
        } else {
            let index = haystack.collect::<HashSet<_>>();
            mask.extend(needles.map(|bytes| index.contains(bytes)));
        }
    } else {
        mask.extend(rest.iter().map(|p| position(keys, p).is_some()));
    }
    mask
}

/// Membership of each item of `x` in `y`.
fn members(x: &Value, y: &Value) -> Result<Vec<bool>, QError> {
    if let (Value::Table(a), Value::Table(b)) = (x, y) {
        return Ok(table_positions(b, a)?.into_iter().map(|r| r.is_some()).collect());
    }
    let y = if is_atom(y) { Value::from_items(vec![y.clone()]) } else { y.clone() };
    match (x, &y) {
        (Value::List(probes), Value::List(keys)) => {
            Ok(short_string_members(probes, keys).unwrap_or_else(|| list_members(probes, keys)))
        }
        (Value::Vector(_), Value::Vector(_)) => match in_(x, &y)? {
            Value::Vector(Column::Bools(v)) => Ok(v.to_vec()),
            _ => Err(type_err()),
        },
        (Value::Vector(_) | Value::List(_), _) => {
            let ys = items(&y).ok_or_else(type_err)?;
            Ok(items(x).expect("a list").iter().map(|i| position(&ys, i).is_some()).collect())
        }
        _ => Err(type_err()),
    }
}

fn keep(x: &Value, mask: &[bool], want: bool) -> Value {
    let rows: Vec<usize> = (0..mask.len()).filter(|&i| mask[i] == want).collect();
    match pick(x, &rows) {
        Value::List(items) => Value::from_items(items.to_vec()),
        Value::Vector(c) => Value::Vector(c.with_attr(Attr::None)),
        v => v,
    }
}

/// `x inter y`.
pub(crate) fn inter(x: &Value, y: &Value) -> Result<Value, QError> {
    let (x, y) = (set_operand(x)?, set_operand(y)?);
    if is_atom(&x) {
        return Err(type_err());
    }
    Ok(keep(&x, &members(&x, &y)?, true))
}

/// `x except y`.
pub(crate) fn except(x: &Value, y: &Value) -> Result<Value, QError> {
    let (x, y) = (set_operand(x)?, set_operand(y)?);
    if is_atom(&x) {
        return Err(type_err());
    }
    Ok(keep(&x, &members(&x, &y)?, false))
}

fn grouped_indices<K: Hash + Eq>(
    keys: impl Iterator<Item = K>,
    initial_capacity: usize,
) -> Vec<(usize, Vec<i64>)> {
    let mut groups = Vec::new();
    let mut slot = FastHashMap::default();
    for (i, k) in keys.enumerate() {
        let g = *slot.entry(k).or_insert_with(|| {
            groups.push((i, Vec::with_capacity(initial_capacity)));
            groups.len() - 1
        });
        groups[g].1.push(i as i64);
    }
    groups
}

/// Two-pass exact counting scatter for `group` on dense `Sym(u32)` columns:
/// zero hashing, zero `Vec` reallocations, and parallel counting + scatter on large scans.
fn group_syms_direct(syms: &[Sym]) -> Vec<(usize, Vec<i64>)> {
    let domain = Sym::max_id();
    let n = syms.len();
    let threads = pool::query_threads(0);
    if threads > 1
        && n >= 131_072
        && n < u32::MAX as usize
        && crate::memory::fits_scratch(domain.saturating_mul(16).saturating_mul(threads))
    {
        let n_threads = threads.min(n / 65_536).max(1);
        let step = n.div_ceil(n_threads);
        // Pass 1: parallel per-thread counts and earliest chunk positions via lock-free slots.
        let parts: Vec<(Vec<u32>, Vec<u32>)> = pool::collect_parallel(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut counts = vec![0u32; domain];
            let mut first = vec![u32::MAX; domain];
            for (offset, &s) in syms[start..end].iter().enumerate() {
                let id = s.raw_id() as usize;
                if counts[id] == 0 {
                    first[id] = (start + offset) as u32;
                }
                counts[id] += 1;
            }
            (counts, first)
        });

        // Merge counts and earliest positions in deterministic chunk order.
        let mut active: Vec<(u32, usize, usize)> = Vec::new(); // (first_pos, sym_id, total_count)
        let mut offsets: Vec<Vec<u32>> = vec![vec![0u32; domain]; n_threads];
        for id in 0..domain {
            let mut total = 0usize;
            let mut earliest = u32::MAX;
            for t in 0..n_threads {
                offsets[t][id] = total as u32;
                let c = parts[t].0[id] as usize;
                if c != 0 {
                    if earliest == u32::MAX {
                        earliest = parts[t].1[id];
                    }
                    total += c;
                }
            }
            if total != 0 {
                active.push((earliest, id, total));
            }
        }
        active.sort_unstable_by_key(|&(first_pos, _, _)| first_pos);

        struct MutPtr(*mut i64);
        impl MutPtr {
            #[inline]
            fn ptr(&self) -> *mut i64 {
                self.0
            }
        }
        unsafe impl Send for MutPtr {}
        unsafe impl Sync for MutPtr {}

        let mut groups: Vec<(usize, Vec<i64>)> = Vec::with_capacity(active.len());
        let mut base_ptrs: Vec<MutPtr> = (0..domain).map(|_| MutPtr(std::ptr::null_mut())).collect();
        for &(first_pos, id, total) in &active {
            let mut v = Vec::with_capacity(total);
            base_ptrs[id] = MutPtr(v.as_mut_ptr());
            groups.push((first_pos as usize, v));
        }

        // Pass 2: branchless parallel scatter into strictly disjoint ranges of each group's Vec.
        let base_ref: &[MutPtr] = &base_ptrs;
        let off_ref: &[Vec<u32>] = &offsets;
        pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let mut cursors: Vec<*mut i64> = (0..domain)
                .map(|id| {
                    let p = base_ref[id].ptr();
                    if p.is_null() {
                        p
                    } else {
                        unsafe { p.add(off_ref[tid][id] as usize) }
                    }
                })
                .collect();
            for (offset, &s) in syms[start..end].iter().enumerate() {
                let id = s.raw_id() as usize;
                let p = cursors[id];
                unsafe { p.write((start + offset) as i64); }
                cursors[id] = unsafe { p.add(1) };
            }
        });

        for ((_, v), &(_, _, total)) in groups.iter_mut().zip(&active) {
            // SAFETY: Every index `0..total` was initialized across the disjoint thread chunks.
            unsafe { v.set_len(total); }
        }
        return groups;
    }

    let mut sym_to_g = vec![u32::MAX; domain];
    let mut firsts: Vec<usize> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    for (i, &s) in syms.iter().enumerate() {
        let id = s.raw_id() as usize;
        let g = sym_to_g[id];
        if g == u32::MAX {
            let new_g = firsts.len() as u32;
            sym_to_g[id] = new_g;
            firsts.push(i);
            counts.push(1);
        } else {
            counts[g as usize] += 1;
        }
    }
    let mut groups: Vec<(usize, Vec<i64>)> = firsts
        .into_iter()
        .zip(counts)
        .map(|(f, c)| (f, Vec::with_capacity(c)))
        .collect();
    for (i, &s) in syms.iter().enumerate() {
        let g = sym_to_g[s.raw_id() as usize] as usize;
        groups[g].1.push(i as i64);
    }
    groups
}

fn list_groups(all: &[Value]) -> Vec<(usize, Vec<i64>)> {
    let mut groups: Vec<(usize, Vec<i64>)> = Vec::new();
    for (i, item) in all.iter().enumerate() {
        match groups
            .iter()
            .position(|(first, _)| matches(&all[*first], item))
        {
            Some(g) => groups[g].1.push(i as i64),
            None => {
                groups.push((i, vec![i as i64]));
                if let Some(keys) = grouping_keys(all, i, groups.len()) {
                    drop(groups);
                    // Keep the linear path's single slot for strings that occur only once.
                    return grouped_indices(keys, 1);
                }
            }
        }
    }
    groups
}

/// `.Q.fu` needs the group keys and the inverse mapping, never the list
/// of row positions per key that `group` returns. Assign IDs in encounter
/// order and preserve exactly the attribute visible to its one callback.
pub(crate) fn symbol_inverse(input: &Value) -> Option<(Value, Value)> {
    let Value::Vector(col @ Column::Symbols(xs)) = input else { return None };
    let span = SymSpan::for_column(xs);
    if span.slots > xs.len().saturating_mul(2).max(1024)
        || !crate::memory::fits_scratch(span.slots.saturating_mul(size_of::<u32>()))
    {
        return None;
    }
    let mut seen = vec![u32::MAX; span.slots];
    let mut keys = Vec::with_capacity(span.slots.min(xs.len()));
    let mut inverse = Vec::with_capacity(xs.len());
    for &sym in xs.iter() {
        let id = &mut seen[span.slot(sym) as usize];
        if *id == u32::MAX {
            *id = keys.len() as u32;
            keys.push(sym);
        }
        inverse.push(i64::from(*id));
    }
    let attr = if col.attr() == Attr::Grouped { Attr::Unique } else { Attr::None };
    let distinct = Column::Symbols(keys.into()).with_attr(attr);
    Some((Value::Vector(distinct), Value::Vector(Column::Longs(inverse.into()))))
}

/// `group`: each distinct item mapped to the indices where it occurs.
pub(crate) fn group(x: &Value) -> Result<Value, QError> {
    if let Value::Dict(d) = x {
        let Value::Dict(g) = group(d.values())? else { unreachable!() };
        let values = items(g.values()).expect("a list").iter().map(|positions| index(d.keys(), positions)).collect::<Result<Vec<_>, _>>()?;
        return dict(g.keys().clone(), Value::List(values.into()));
    }
    let groups = match x {
        Value::Vector(Column::Symbols(syms)) if Sym::max_id() <= 262_144 => group_syms_direct(syms),
        Value::Vector(_) => grouped_indices(hash_keys(&simple(x)?), 0),
        Value::Table(t) => table_groups(t),
        Value::List(all) => list_groups(all),
        _ => return Err(type_err()),
    };
    let firsts: Vec<usize> = groups.iter().map(|(f, _)| *f).collect();
    let keys = match pick(x, &firsts) {
        Value::Vector(c) => {
            let grouped = matches!(x, Value::Vector(v) if v.attr() == Attr::Grouped);
            Value::Vector(c.with_attr(if grouped { Attr::Unique } else { Attr::None }))
        }
        Value::List(items) => Value::from_items(items.to_vec()),
        v => v,
    };
    let values = Value::List(groups.into_iter().map(|(_, v)| Value::Vector(Column::Longs(v.into()))).collect());
    dict(keys, values)
}

/// `x cross y`: every item of `x` joined with every item of `y`.
pub(crate) fn cross(x: &Value, y: &Value) -> Result<Value, QError> {
    match (x, y) {
        (Value::Table(a), Value::Table(b)) => {
            let (n, m) = (a.row_count(), b.row_count());
            let left: Vec<usize> = (0..n).flat_map(|i| std::iter::repeat_n(i, m)).collect();
            let right: Vec<usize> = (0..n).flat_map(|_| 0..m).collect();
            let (l, r) = (a.select_rows(&left), b.select_rows(&right));
            let mut columns: Vec<(String, Value)> = l.columns().iter().map(|(n, c)| (n.clone(), Value::column(c.clone()))).collect();
            for (name, c) in r.columns() {
                match columns.iter_mut().find(|(n, _)| n == name) {
                    Some(slot) => slot.1 = Value::column(c.clone()),
                    None => columns.push((name.clone(), Value::column(c.clone()))),
                }
            }
            table(columns)
        }
        (Value::Dict(a), Value::Dict(b)) => dict(cross(a.keys(), b.keys())?, cross(a.values(), b.values())?),
        _ => {
            let xs = items(x).unwrap_or_else(|| vec![x.clone()]);
            let ys = items(y).unwrap_or_else(|| vec![y.clone()]);
            let pairs = xs.iter().flat_map(|p| ys.iter().map(move |q| join(p, q))).collect::<Result<Vec<_>, _>>()?;
            Ok(Value::List(pairs.into()))
        }
    }
}

/// `?[c;a;b]`: items of `a` where `c` is true, else of `b`.
pub(crate) fn vector_cond(c: &Value, a: &Value, b: &Value) -> Result<Value, QError> {
    if let Value::Bool(test)=c { return Ok(if *test {a}else{b}.clone()); }
    let Value::Vector(Column::Bools(mask)) = c else { return Err(type_err()) };
    if [a,b].iter().any(|v|v.list_count().is_some_and(|n|n!=mask.len())) {return Err(length());}
    let (ta,tb)=(a.type_code().abs(),b.type_code().abs());
    let numeric=|t:i16| matches!(t,1|4..=9);
    let promoted=ta.max(tb);
    let convert=|v:&Value,t:i16| {
        if t==promoted {Ok(v.clone())}else{super::cast::cast(&Value::Short(promoted),v)}
    };
    if ta!=tb && !(numeric(ta)&&numeric(tb)) {return Err(type_err());}
    let a=convert(a,ta)?;let b=convert(b,tb)?;
    if mask.is_empty() {
        return Ok(match (&a,&b) {
            (Value::Vector(c),_)|(_,Value::Vector(c))=>Value::column(c.clone()),
            (v,_) if v.is_atom()=>Value::column(Column::repeat(v,0).ok_or_else(type_err)?),
            _=>Value::List(Vec::new().into()),
        });
    }
    let mut out=Vec::with_capacity(mask.len());
    for (i,&test) in mask.iter().enumerate() {
        let v=if test {&a}else{&b};
        out.push(if v.list_count().is_some(){v.item(i).ok_or_else(type_err)?}else{v.clone()});
    }
    Ok(Value::from_items(out))
}

/// Each database owns the generator shared by its sessions.
#[derive(Clone, Copy)]
pub(crate) struct RandomState {
    pub(crate) seed: i64,
    words: [u32;2],
}

impl RandomState {
    pub(crate) fn new(seed: i64) -> Self {
        let mut state=Self { seed, words:[seed as u32;2] };
        for _ in 0..999 { state.word(); }
        state
    }

    fn word(&mut self) -> u32 {
        let [a,b]=&mut self.words;
        *a = 36969 * (*a & 65535) + (*a >> 16);
        *b = 18000 * (*b & 65535) + (*b >> 16);
        (*a << 16) | (*b & 65535)
    }

    pub(crate) fn snapshot(&self) -> [u8;16] {
        let mut bytes=[0;16];
        bytes[..4].copy_from_slice(&self.words[0].to_le_bytes());
        bytes[4..8].copy_from_slice(&self.words[1].to_le_bytes());
        bytes
    }

    pub(crate) fn restore(&mut self, bytes:[u8;16]) -> Result<(), QError> {
        let words=[u32::from_le_bytes(bytes[..4].try_into().unwrap()), u32::from_le_bytes(bytes[4..8].try_into().unwrap())];
        if words == [0;2] { return Err(domain()); }
        self.words=words;
        Ok(())
    }

    fn unit(&mut self) -> f64 { f64::from(self.word()) / 4294967296.0 }

    fn raw(&mut self, tag:u8, count:usize) -> Result<Column,QError> {
        let size=count.checked_mul(crate::codec::width(tag).ok_or_else(type_err)?).ok_or_else(super::limit)?;
        let mut bytes=Vec::new();
        bytes.try_reserve_exact(size).map_err(|_|super::limit())?;
        for _ in 0..size.div_ceil(16) {
            for _ in 0..4 {
                let word=self.word().to_le_bytes();
                bytes.extend_from_slice(&word[..(size-bytes.len()).min(4)]);
            }
        }
        if tag==1 { for v in &mut bytes { *v &= 1; } }
        crate::codec::column_from(tag,&bytes,true).ok_or_else(type_err)
    }
}

fn below(random: &mut RandomState, n: u64) -> Result<u64, QError> {
    if n > 1<<32 { return Ok((random.unit() * n as f64) as u64); }
    if n == 0 { return Ok(u64::from(random.word())); }
    let mask = n.next_power_of_two() - 1;
    /*
     * Brent cycle detection over *rejected* draws. Never advance the
     * generator speculatively or change the following successful word.
     */
    let mut checkpoint = random.words;
    let (mut width, mut left) = (1u64, 1u64);
    loop {
        let sample = u64::from(random.word()) & mask;
        if sample < n { return Ok(sample); }
        if random.words == checkpoint { return Err(domain()); }
        left -= 1;
        if left == 0 {
            checkpoint = random.words;
            width = width.saturating_mul(2);
            left = width;
        }
    }
}

#[test]
fn rejected_draws_preserve_progress_and_following_state() {
    let mut rng = RandomState::new(17);
    let mut reference = RandomState::new(17);
    for n in (1u64..=1025).chain([1 << 32]) {
        let mask = n.next_power_of_two() - 1;
        let expected = loop {
            let item = u64::from(reference.word()) & mask;
            if item < n { break item; }
        };
        assert_eq!(below(&mut rng, n).unwrap(), expected);
        assert_eq!(rng.snapshot(), reference.snapshot());
    }
    rng.words = [36969 * 65536 - 1, 18000 * 65536 - 1];
    let fixed = rng.snapshot();
    assert!(choose(&mut rng, 3, 1, false).is_err());
    assert!(choose(&mut rng, 3, 1, true).is_err());
    assert_eq!(rng.snapshot(), fixed);
    assert_eq!(below(&mut rng, 4).unwrap(), 3);
}

/// `n?x`: `n` random items (roll); `-n?x` distinct items (deal).
pub(crate) fn roll(random: &mut RandomState, x: &Value, y: &Value) -> Result<Value, QError> {
    let n = as_long(x).ok_or_else(type_err)?;
    let deal = n < 0;
    let population = match y {
        Value::Vector(c) => Some(c.len()),
        Value::List(items) => Some(items.len()),
        Value::Table(table) => Some(table.row_count()),
        _ => None,
    };
    let count = if n == i64::MIN {
        match (population, y) {
            (Some(len), _) => len,
            (_, Value::Long(upper)) => usize::try_from(*upper).map_err(|_| domain())?,
            _ => return Err(domain()),
        }
    } else {usize::try_from(n.unsigned_abs()).map_err(|_|super::limit())?};
    if count as u64 > 1<<40 { return Err(super::limit()); }
    if let Some(len) = population {
        if count == 0 { return Ok(pick(y, &[])); }
        if len == 0 {
            /*
             * q draws indices against the numeric bound, even for an empty
             * population. A zero bound uses full-width random longs. Gather
             * supplies the original column or row prototype for missing items.
             */
            let Value::Vector(Column::Longs(indices)) = roll(random, x, &Value::Long(0))? else { unreachable!() };
            return Ok(super::list::pick_or_null(y, &indices));
        }
        if deal && count > len {
            return Err(length());
        }
        let positions = choose(random, len as u64, count, deal)?;
        let rows: Vec<usize> = positions.into_iter().map(|p| p as usize).collect();
        return Ok(match pick(y, &rows) {
            Value::List(v) => Value::from_items(v.to_vec()),
            v => v,
        });
    }
    if deal && !matches!(y,Value::Long(_) | Value::Symbol(_) | Value::Guid(_)) { return Err(type_err()); }
    if deal && count as u64 > 1<<32 { return Err(length()); }
    if deal && matches!(y,Value::Long(v) if *v > 1<<32) { return Err(QError::new(ErrorKind::Nyi)); }
    let mut range = |limit: i64| -> Result<Vec<i64>, QError> {
        if limit < 0 { return Err(domain()); }
        if deal && limit != 0 && count as i64 > limit { return Err(length()); }
        Ok(choose(random, limit as u64, count, deal)?.into_iter().map(|v| v as i64).collect())
    };
    Ok(Value::Vector(match y {
        Value::Long(0) if !deal => random.raw(7,count)?,
        Value::Long(limit) => Column::Longs(range(*limit)?.into()),
        Value::Int(0) => random.raw(6,count)?,
        Value::Int(limit) => Column::Ints(range(i64::from(*limit))?.into_iter().map(|v| v as i32).collect()),
        Value::Short(0) => random.raw(5,count)?,
        Value::Short(limit) => Column::Shorts(range(i64::from(*limit))?.into_iter().map(|v| v as i16).collect()),
        Value::Byte(0) => random.raw(4,count)?,
        Value::Byte(b) => Column::Bytes(range(i64::from(*b))?.into_iter().map(|v| v as u8).collect()),
        Value::Bool(false) => random.raw(1,count)?,
        Value::Bool(true) => Column::Bools(range(1)?.into_iter().map(|_|false).collect()),
        Value::Char(b' ') => Column::Chars((0..count).map(|_| b'a' + (random.word()%26) as u8).collect()),
        Value::Char(_) => return Err(domain()),
        Value::Float(f) if *f >= 0.0 => Column::Floats((0..count).map(|_| random.unit()*f).collect()),
        Value::Real(f) if *f >= 0.0 => Column::Reals((0..count).map(|_| (random.unit()*f64::from(*f)) as f32).collect()),
        Value::Float(_) | Value::Real(_) => return Err(domain()),
        Value::Guid(g) if *g == [0;16] && deal => {
            let mut guids=vec![[0u8;16];count];
            getrandom::fill(guids.as_flattened_mut()).map_err(|_|domain())?;
            Column::Guids(guids.into())
        }
        Value::Guid(g) if *g == [0;16] => random.raw(2,count)?,
        Value::Guid(_) => return Err(domain()),
        Value::Symbol(s) => {
            let [digit @ b'1'..=b'8'] = s.as_bytes() else { return Err(domain()); };
            let width=usize::from(digit-b'0');
            let values=range(1i64 << (4*width))?;
            Column::Symbols(values.into_iter().map(|mut n| {
                let mut bytes=[0;8];
                for b in &mut bytes[..width] { *b=b'a'+(n & 15) as u8; n >>= 4; }
                Sym::from_bytes(&bytes[..width])
            }).collect())
        }
        Value::Date(d) => Column::Dates(range(if *d==0 { 1461 } else { i64::from(*d) })?.into_iter().map(|v| v as i32).collect()),
        Value::Month(d) => Column::Months(range(if *d==0 { 48 } else { i64::from(*d) })?.into_iter().map(|v| v as i32).collect()),
        Value::Minute(d) => Column::Minutes(range(if *d==0 { 1440 } else { i64::from(*d) })?.into_iter().map(|v| v as i32).collect()),
        Value::Second(d) => Column::Seconds(range(if *d==0 { 86400 } else { i64::from(*d) })?.into_iter().map(|v| v as i32).collect()),
        Value::Time(d) => Column::Times(range(if *d==0 { 86400000 } else { i64::from(*d) })?.into_iter().map(|v| v as i32).collect()),
        Value::Timespan(d) => Column::Timespans(range(if *d==0 { 86400000000000 } else { *d })?.into()),
        Value::Timestamp(d) => Column::Timestamps(range(if *d==0 { 126230400000000000 } else { *d })?.into()),
        _ => return Err(type_err()),
    }))
}

fn choose(random: &mut RandomState, limit: u64, count: usize, deal: bool) -> Result<Vec<u64>,QError> {
    if !deal {
        return (0..count).map(|_| below(random, limit)).collect();
    }
    if limit==0 || limit/8>count as u64 {
        let mut seen=std::collections::HashSet::with_capacity(count);
        let mut out=Vec::with_capacity(count);
        /*
         * A caller can restore a degenerate generator state through the S
         * command. Bound retries when it cannot supply enough distinct words.
         */
        let mut budget=count.saturating_mul(32).saturating_add(128);
        while out.len()<count {
            budget=budget.checked_sub(1).ok_or_else(domain)?;
            let sample=below(random,limit)?;
            if seen.insert(sample) { out.push(sample); }
        }
        return Ok(out);
    }
    let mut pool: Vec<u64> = (0..limit).collect();
    for i in 0..count {
        let j = i + below(random, (limit as usize - i) as u64)? as usize;
        pool.swap(i, j);
    }
    pool.truncate(count);
    Ok(pool)
}

#[cfg(test)]
mod exact_find_tests {
    use super::*;

    #[test]
    fn over_the_row_cap_only_single_exact_probes_scan() {
        let keys = Column::Bytes(vec![1; (1 << 20) + 1].into());
        let probes = |v: Vec<u8>| Column::Bytes(v.into());
        assert_eq!(exact_first_hits(&keys, &probes(vec![])), Some(vec![]));
        assert_eq!(
            exact_first_hits(&keys, &probes(vec![1])),
            Some(vec![Some(0)])
        );
        assert_eq!(exact_first_hits(&keys, &probes(vec![0])), Some(vec![None]));
        assert_eq!(exact_first_hits(&keys, &probes(vec![1, 0])), None);
        assert_eq!(
            exact_first_hits(&keys, &Column::Chars(vec![1].into())),
            None
        );
        let floats = Column::Floats(vec![1.0].into());
        assert_eq!(exact_first_hits(&floats, &floats), None);
    }

    #[test]
    fn repeated_keys_have_bounded_index_capacity_and_first_positions() {
        let v = Value::Vector(Column::Longs((0..100_000).map(|i| i % 4).collect()));
        let index = FirstPositions::of(&simple(&v).unwrap());
        assert_eq!(index.positions.len(), 4);
        assert!(index.positions.capacity() < 256);
        let probes = Value::Vector(Column::Ints(vec![3,4,0].into()));
        assert_eq!(find(&v,&probes).unwrap(), Value::Vector(Column::Longs(vec![3,100000,0].into())));
        assert_eq!(in_(&probes,&v).unwrap(), Value::Vector(Column::Bools(vec![true,false,true].into())));
    }
    #[test]
    fn search_match_and_identity_have_distinct_float_contracts() {
        let near = f64::from_bits(1.0f64.to_bits()+1);
        let values = [f64::NAN, -f64::NAN, -0.0, 0.0, 1.0, near, f64::INFINITY, f64::NEG_INFINITY];
        for a in values {
            for b in values {
                assert_eq!(ExactFindKey::float(a) == ExactFindKey::float(b),
                    num::float_order_exact(a,b).is_eq());
                assert_eq!(Value::Float(a).identical(&Value::Float(b)), a.to_bits() == b.to_bits());
            }
        }
        assert!(matches(&Value::Float(1.0), &Value::Float(near)));
        assert!(ExactFindKey::float(1.0) != ExactFindKey::float(near));
        let short = Column::Shorts(vec![i16::MIN, i16::MAX].into());
        let long = Column::Longs(vec![i64::MIN, i64::MAX].into());
        assert!(ExactFindKey::at(&short,0) == ExactFindKey::at(&long,0));
        assert!(ExactFindKey::at(&short,1) != ExactFindKey::at(&long,1));
    }
}

#[test]
fn direct_atom_order_matches_widening_for_random_bits_and_sentinels() {
    fn atoms(bits: u64) -> [Value; 13] {
        let n = bits as i32;
        [
            Value::Bool(bits & 1 != 0), Value::Byte(bits as u8), Value::Short(bits as i16),
            Value::Int(n), Value::Month(n), Value::Date(n), Value::Minute(n),
            Value::Second(n), Value::Time(n), Value::Long(bits as i64),
            Value::Float(f64::from_bits(bits)), Value::Datetime(f64::from_bits(bits)),
            Value::Real(f32::from_bits(bits as u32)),
        ]
    }
    let edges = [
        0, 1, u64::MAX, 1 << 15, 1 << 31, 1 << 63, 0x7fff, 0x7fff_ffff,
        f64::INFINITY.to_bits(), f64::NEG_INFINITY.to_bits(), f64::NAN.to_bits(),
        0xfff8_0000_0000_0023, 0x7fc0_0001, 0xff80_0000, 0x7f80_0000,
        1.0f64.to_bits(), 1.0f64.to_bits() + 1,
    ];
    let mut rng = fastrand::Rng::with_seed(40023);
    let pairs = edges.into_iter().flat_map(|x| edges.map(|y| (x, y)))
        .chain((0..1024).map(|_| (rng.u64(..), rng.u64(..))));
    for (x, y) in pairs {
        for (a, b) in atoms(x).iter().zip(atoms(y)) {
            assert_eq!(cmp(a, &b), numeric_order(a, &b), "{a:?} {b:?}");
        }
        let (a, b) = (Value::Int(x as i32), Value::Float(f64::from_bits(y)));
        assert_eq!(cmp(&a, &b), numeric_order(&a, &b));
    }
}

#[test]
fn cross_type_order_matches_column_widening_at_each_width() {
    let mut rng = fastrand::Rng::with_seed(10827);
    let mut values = vec![Value::Bool(false), Value::Bool(true), Value::Byte(u8::MAX)];
    for n in [
        i64::MIN,
        -i64::MAX,
        i32::MIN as i64,
        -i64::from(i32::MAX),
        i16::MIN as i64,
        -i64::from(i16::MAX),
        0,
        1,
        i16::MAX as i64,
        i32::MAX as i64,
        (1 << 53) - 1,
        1 << 53,
        (1 << 53) + 1,
        i64::MAX,
    ]
    .into_iter()
    .chain((0..8).map(|_| rng.i64(..)))
    {
        let m = n as i32;
        values.extend([
            Value::Short(n as i16),
            Value::Int(m),
            Value::Long(n),
            Value::Timestamp(n),
            Value::Timespan(n),
            Value::Month(m),
            Value::Date(m),
            Value::Minute(m),
            Value::Second(m),
            Value::Time(m),
            Value::Float(n as f64),
            Value::Real(f32::from_bits(n as u32)),
            Value::Datetime(f64::from_bits(n as u64)),
        ]);
    }
    for x in [f64::NAN, f64::NEG_INFINITY, -0.0, 0.0, f64::INFINITY] {
        values.extend([Value::Float(x), Value::Real(x as f32), Value::Datetime(x)]);
    }
    for a in &values {
        for b in &values {
            assert_eq!(cmp(a, b), numeric_order(a, b), "{a:?} {b:?}");
        }
    }
}

#[test]
fn table_bounds_match_materialized_rows_including_unsorted_inputs() {
    let mut rng = fastrand::Rng::with_seed(8321);
    for n in [0, 1, 2, 15, 16, 23, 129] {
        let keys = (0..n).map(|_| rng.i64(-4..=4)).collect::<Vec<_>>();
        let values = [f64::NAN, -0.0, 0.0, 1.0, f64::INFINITY, f64::NEG_INFINITY];
        let times = (0..n).map(|i| values[i % values.len()]).collect::<Vec<_>>();
        let columns = [
            ("k".into(), Column::Longs(keys.clone().into())),
            ("x".into(), Column::Floats(times.into())),
            (
                "z".into(),
                Column::Times(keys.iter().map(|&x| x as i32).collect()),
            ),
        ];
        let make = |cols: &[(String, Column)]| Arc::new(Table::new(cols.to_vec()).unwrap());
        for width in 1..=columns.len() {
            let left = make(&columns[..width]);
            let rows = row_items(&left);
            for other in [&columns[..], &columns[..1], &columns[1..], &columns[2..]] {
                let right = make(other);
                for lower in [false, true] {
                    let expected = row_items(&right)
                        .iter()
                        .map(|r| search(&rows, r, lower))
                        .collect();
                    let got = bin(
                        &Value::Table(left.clone()),
                        &Value::Table(right.clone()),
                        lower,
                    )
                    .unwrap();
                    assert_eq!(got, Value::Vector(Column::Longs(expected)));
                }
            }
        }
    }
}

#[test]
fn primitive_table_grades_match_stable_lexicographic_order() {
    let mut rng = fastrand::Rng::with_seed(329);
    for len in [0, 1, 5, 65, 257] {
        let ints = [i64::MIN, i64::MAX, i64::MIN + 1, 0, 1, -1, 42];
        let floats = [
            f64::NAN,
            -f64::NAN,
            0.0,
            -0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1.0,
        ];
        let symbols = [Sym::from_bytes(b"\xff"), Sym::new("x"), Sym::new("")];
        let mut columns: Vec<_> = [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19]
            .into_iter()
            .map(|t| num::column_i(t, (0..len).map(|_| ints[rng.usize(..ints.len())]).collect()))
            .collect();
        columns.extend([8, 9, 15].map(|t| {
            num::column_f(
                t,
                (0..len)
                    .map(|_| floats[rng.usize(..floats.len())])
                    .collect(),
            )
        }));
        columns.push(Column::Symbols(
            (0..len).map(|_| symbols[rng.usize(..3)]).collect(),
        ));
        columns.push(Column::Guids((0..len).map(|_| [rng.u8(..4); 16]).collect()));
        for (i, key) in columns.iter().enumerate() {
            let second = &columns[(i + 1) % columns.len()];
            for keys in [&[key][..], &[key, second][..]] {
                for desc in [false, true] {
                    let mut expected = (0..len).collect::<Vec<_>>();
                    expected.sort_by(|&a, &b| {
                        let order = cmp_table_rows(keys, a, b);
                        if desc { order.reverse() } else { order }
                    });
                    assert_eq!(table_grade(keys, desc), expected, "{keys:?}");
                    if keys.len() == 1 {
                        assert_eq!(column_grade(key, desc), expected);
                    }
                }
            }
        }
    }
}

#[test]
fn bounded_prefix_matches_stable_grade() {
    fn check(column: Column) {
        for desc in [false, true] {
            let full = column_grade(&column, desc);
            for k in [1, 2, 3, 5, 10, 15, 16, 17, full.len() / 8] {
                assert_eq!(
                    limited_grade(&column, desc, GradeLimit::First(k)).unwrap(),
                    full[..k],
                    "k={k} desc={desc}"
                );
                assert_eq!(
                    limited_grade(&column, desc, GradeLimit::Last(k)).unwrap(),
                    full[full.len() - k..],
                    "k={k} desc={desc}"
                );
            }
        }
    }
    /*
     * Repeat each short sequence to exercise the selection path even
     * for the largest limit. Include equal keys spanning the cutoff.
     */
    for mut pattern in 0..3_usize.pow(6) {
        let run = std::array::from_fn::<_, 6, _>(|_| {
            let key = [i64::MIN, 0, i64::MAX][pattern % 3];
            pattern /= 3;
            key
        });
        check(Column::Longs(run.into_iter().cycle().take(144).collect()));
    }
    let floats = [0.0, -0.0, f64::NAN, -7.0, 7.0, f64::INFINITY, f64::NEG_INFINITY];
    check(Column::Floats(floats.into_iter().cycle().take(257).collect()));
    let mut random = 17_u64;
    for len in [136, 137, 255, 1024, 4097] {
        let mut keys = (0..len).map(|_| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            (random >> 32) as i32
        }).collect::<Vec<_>>();
        check(Column::Ints(keys.clone().into()));
        check(Column::Longs((0..len as i64).map(|i| i.min(len as i64 - i)).collect()));
        keys.sort();
        keys.swap(0, 1);
        check(Column::Ints(keys.into()));
    }
}

#[test]
fn indexed_string_groups_keep_the_space_bound_of_linear_groups() {
    let ids = (0..257_i64)
        .chain((0..257).step_by(3))
        .chain(std::iter::repeat_n(7, 18));
    let numbers: Vec<_> = ids.clone().map(Value::Long).collect();
    let strings: Vec<_> = ids
        .map(|id| Value::Vector(Column::Chars(id.to_le_bytes().to_vec().into())))
        .collect();
    let linear = list_groups(&numbers);
    let indexed = list_groups(&strings);
    assert_eq!(indexed, linear);
    for ((first, rows), (_, control)) in indexed.iter().zip(&linear) {
        assert!(rows.capacity() <= control.capacity(), "first row {first}");
    }
}

#[test]
fn string_groups_use_raw_bytes_and_retain_the_first_value() {
    let mut rng = fastrand::Rng::with_seed(249);
    for len in [0, 1, 7, 15, 16, 17, 31, 32, 33, 513] {
        let mut raw = Vec::<Vec<u8>>::new();
        let mut positions = Vec::<Vec<i64>>::new();
        let mut keys = Vec::new();
        let mut values = Vec::new();
        for i in 0..len {
            let id = if i < 36 { i as u8 } else { rng.u8(0..83) };
            let bytes = match id {
                0 => Vec::new(),
                1 => vec![255],
                _ => vec![255, 0, id],
            };
            let attr = if i % 2 == 0 {
                Attr::Grouped
            } else {
                Attr::None
            };
            let value = Value::Vector(Column::Chars(bytes.clone().into()).with_attr(attr));
            if let Some(slot) = raw.iter().position(|key| key == &bytes) {
                positions[slot].push(i64::from(i));
            } else {
                keys.push(value.clone());
                raw.push(bytes);
                positions.push(vec![i64::from(i)]);
            }
            values.push(value);
        }
        let x = Value::List(values.into());
        let expected = Value::List(keys.into());
        let indices = Value::List(
            positions
                .into_iter()
                .map(|p| Value::Vector(Column::Longs(p.into())))
                .collect(),
        );
        assert!(distinct(&x).unwrap().identical(&expected));
        let Value::Dict(d) = group(&x).unwrap() else {
            panic!()
        };
        assert!(d.keys().identical(&expected));
        assert!(d.values().identical(&indices));
    }

    let mut values = (0..64)
        .map(|i| Value::Vector(Column::Chars(vec![i].into())))
        .collect::<Vec<_>>();
    values.extend([
        Value::Char(0),
        Value::Float(1.0),
        Value::Float(1.0 + f64::EPSILON),
    ]);
    let mixed = Value::List(values.into());
    assert_eq!(
        first_positions(&mixed).unwrap(),
        (0..66).collect::<Vec<_>>()
    );
    let Value::Dict(d) = group(&mixed).unwrap() else {
        panic!()
    };
    assert!(d.keys().identical(&distinct(&mixed).unwrap()));
}

#[test]
fn dense_first_hits_preserve_missing_values_and_first_duplicates() {
    let probes: Vec<_> = [i64::MIN, i64::MAX, -4, -3, -2, -1, 0, 1, 2, 3].into_iter().cycle().take(150_011).collect();
    for keys in [vec![-3, -2, 0, -2, 2], vec![i64::MIN, i64::MIN + 2], vec![i64::MAX]] {
        let hits = dense_hits(&keys, &probes).unwrap();
        assert!(hits.iter().zip(&probes).all(|(&hit, p)| hit == keys.iter().position(|k| k == p)));
    }
    assert!(dense_hits(&[i64::MIN, i64::MAX], &probes).is_none());

    // Similar-sized inputs use the same bounded direct lookup. Leave
    // holes, place the origin close to the minimum, and repeat keys.
    let keys: Vec<_> = (0..160_000).map(|i| i64::MIN + 2 * i).chain([i64::MIN, i64::MIN + 6]).collect();
    let probes: Vec<_> = (0..320_004).rev().map(|i| i64::MIN + i).collect();
    let hits = dense_hits(&keys, &probes).unwrap();
    for (i, hit) in hits.into_iter().rev().enumerate() {
        assert_eq!(hit, (i < 320_000 && i % 2 == 0).then_some(i / 2));
    }
}

#[test]
fn integer_first_positions_keep_source_order_for_dense_sparse_and_extreme_keys() {
    for len in [0, 1, 1023, 1024, 131_079] {
        let mut data: Vec<_> = (0..len).map(|i| i64::from((i * 53) % 103) - 54).collect();
        let reference = |values: &[i64]| {
            let value = Value::Vector(Column::Longs(values.to_vec().into()));
            unique_indices(hash_keys(&simple(&value).unwrap()))
        };
        assert_eq!(integer_first(&data), reference(&data));
        data.extend([i64::MIN, i64::MAX, i64::MIN + 1, i64::MAX, i64::MIN]);
        assert_eq!(integer_first(&data), reference(&data));
        let edge: Vec<_> = (0..len).map(|i| i64::MIN + i64::from(i % 7)).collect();
        assert_eq!(integer_first(&edge), reference(&edge));
    }
}

#[test]
fn short_string_membership_falls_back_for_a_late_mixed_probe() {
    let chars = |v: &[u8]| Value::Vector(Column::Chars(v.to_vec().into()));
    let keys = [chars(b""), chars(&[255]), chars(b"abc"), chars(&[1; 63]), chars(b"abc")];
    let values = [chars(b""), chars(b"abc"), chars(b"ab"), chars(&[255]), chars(&[1; 63]),
                  chars(&[1; 64]), chars(b"abc\0"), chars("é".as_bytes())];
    let mut probes: Vec<_> = values.iter().cycle().take(65_537).cloned().collect();
    let expected: Vec<_> = probes.iter().map(|p| position(&keys, p).is_some()).collect();
    assert_eq!(short_string_members(&probes, &keys).unwrap(), expected);
    probes.push(Value::Long(42));
    assert!(short_string_members(&probes, &keys).is_none());
    assert!(short_string_members(&probes, &[Value::Long(1)]).is_none());
}

#[test]
fn list_membership_preserves_probe_order_multiplicity_and_shape() {
    let strings = |ids: &[u8], attr| {
        Value::List(
            ids.iter()
                .map(|&id| {
                    let bytes = match id {
                        0 => Vec::new(),
                        1 => vec![255],
                        _ => vec![255, 0, id],
                    };
                    Value::Vector(Column::Chars(bytes.into()).with_attr(attr))
                })
                .collect(),
        )
    };
    let mut rng = fastrand::Rng::with_seed(596);
    for (n, m) in [
        (0, 3),
        (3, 1),
        (31, 32),
        (32, 33),
        (73, 512),
        (512, 97),
        (777, 1024),
    ] {
        let ids = (0..n).map(|_| rng.u8(0..128)).collect::<Vec<_>>();
        let keys = (0..m).map(|_| rng.u8(0..87)).collect::<Vec<_>>();
        let x = strings(&ids, Attr::Grouped);
        let y = strings(&keys, Attr::None);
        let mask = ids.iter().map(|id| keys.contains(id)).collect::<Vec<_>>();
        let expected = Value::Vector(Column::Bools(mask.clone().into()));
        assert!(in_(&x, &y).unwrap().identical(&expected));
        let d = dict(Value::Vector(Column::Longs((0..m).collect())), y.clone()).unwrap();
        assert!(in_(&x, &d).unwrap().identical(&expected));
        for (want, result) in [(true, inter(&x, &y)), (false, except(&x, &y))] {
            let kept = ids
                .iter()
                .zip(&mask)
                .filter_map(|(&id, &hit)| (hit == want).then_some(id))
                .collect::<Vec<_>>();
            assert!(result.unwrap().identical(&strings(&kept, Attr::Grouped)));
        }
    }

    let x = strings(&[0, 2, 1], Attr::None);
    let empty = Value::List(Default::default());
    let absent = Value::Vector(Column::Bools(vec![false; 3].into()));
    assert!(in_(&x, &empty).unwrap().identical(&absent));
    let chars = Value::Vector(Column::Chars(Default::default()));
    let Value::List(v) = in_(&x, &chars).unwrap() else {
        panic!()
    };
    assert_eq!(v.len(), 3);
    assert!(v[1].identical(&absent));
    let p = |value| Value::Vector(Column::Floats(vec![value].into()));
    let keys = Value::List(vec![p(1.0); 64].into());
    let probes = Value::List(vec![p(1.0 + f64::EPSILON); 128].into());
    assert!(
        in_(&probes, &keys)
            .unwrap()
            .identical(&Value::Vector(Column::Bools(vec![true; 128].into())))
    );
}

#[test]
fn single_column_groups_match_linear_identity_for_both_widths_and_special_values() {
    use crate::value::Domain;
    let mut rng = fastrand::Rng::with_seed(7418);
    let mut wide = vec![i64::MIN, i64::MAX, i64::MIN + 1, 0, 1 << 32, 1, -1];
    let mut narrow = vec![i32::MIN, i32::MAX, i32::MIN + 1, 0, 1 << 16, 1, -1];
    for _ in 0..32 {
        wide.push(rng.i64(..));
        narrow.push(rng.i32(..));
    }
    for _ in 0..1024 {
        let i = rng.usize(..wide.len());
        wide.push(wide[i]);
        narrow.push(narrow[i]);
    }
    let mut values = vec![
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::from_bits(0x7ff0_0000_0000_0001),
        f64::from_bits(u64::MAX),
        f64::INFINITY,
        f64::NEG_INFINITY,
        1.0,
        1.0 + f64::EPSILON,
    ];
    values.extend((0..48).map(|_| f64::from_bits(rng.u64(..))));
    let s = Sym::from_bytes(b"\xff");
    let domain = Arc::new(Domain::symbols("d".into(), vec![s, s]));
    for column in [
        Column::Longs(wide.clone().into()),
        Column::Timestamps(wide.clone().into()),
        Column::Timespans(wide.into()),
        Column::Ints(narrow.clone().into()),
        Column::Months(narrow.clone().into()),
        Column::Dates(narrow.clone().into()),
        Column::Minutes(narrow.clone().into()),
        Column::Seconds(narrow.clone().into()),
        Column::Times(narrow.into()),
        Column::Bools(vec![true, false, true].into()),
        Column::Bytes(vec![0, 1, 255, 0].into()),
        Column::Chars(vec![0, 32, 255, 0].into()),
        Column::Shorts(vec![i16::MIN, i16::MIN + 1, -1, 0, 1, i16::MAX, -1].into()),
        Column::Reals(values.iter().map(|&x| x as f32).collect::<Vec<_>>().into()),
        Column::Floats(values.clone().into()),
        Column::Datetimes(values.into()),
        Column::Symbols(vec![s, "".into(), "ab".into(), s, "a".into(), "".into()].into()),
        Column::Enums(domain, vec![0, 1, i32::MIN, 0].into()),
        Column::Guids(vec![[0; 16], [255; 16], [0; 16]].into()),
    ] {
        let keys = [&column];
        let mut index = GroupIndex::new(&keys);
        let mut first = Vec::new();
        for row in (0..column.len()).chain((0..column.len()).rev()) {
            let want = first
                .iter()
                .position(|&i| same_column_item(&column, i, row))
                .unwrap_or(first.len());
            let actual = index.insert(row, first.len(), |i| first[i]);
            assert_eq!(actual, want);
            if want == first.len() {
                first.push(row);
            }
        }
    }
}

#[test]
fn row_identity_uses_the_same_rules_with_shared_and_separate_columns() {
    use crate::value::Domain;
    let low = Sym::from_bytes(b"\xfe");
    let high = Sym::from_bytes(b"\xff");
    let words = [low, high, high, Sym::new(""), low];
    let ids = vec![0, 1, 1, i32::MIN, 0];
    let domain = Arc::new(Domain::symbols("s".into(), vec![low, high, high]));
    let columns = vec![
        Column::Longs(vec![0, 1 << 40, 1 << 40, i64::MIN, 0].into()),
        Column::Ints(ids.clone().into()),
        Column::Times(ids.clone().into()),
        Column::Timestamps(vec![0, 1, 1, i64::MIN, 0].into()),
        Column::Reals(vec![0.0, f32::NAN, -f32::NAN, f32::INFINITY, -0.0].into()),
        Column::Floats(vec![-0.0, 1.0, 1.0, 1.0 + f64::EPSILON, 0.0].into()),
        Column::Symbols(words.to_vec().into()),
        Column::Enums(domain, vec![0, 1, 2, i32::MIN, 0].into()),
        Column::Enums(Arc::new(Domain::ordinals("o".into())), ids.into()),
        Column::Mixed(words.map(Value::Symbol).to_vec().into()),
    ];
    let nested = Table::new(
        columns
            .iter()
            .enumerate()
            .map(|(i, c)| (format!("k{i}"), c.clone()))
            .collect(),
    )
    .unwrap();
    let keys = [0, 1, 1, 2, 0];
    for c in columns.iter().chain([&Column::NestedTable(nested.into())]) {
        let other = c.clone();
        for (i, &left) in keys.iter().enumerate() {
            for (j, &right) in keys.iter().enumerate() {
                assert_eq!(same_column_item(c, i, j), left == right, "{c:?}");
                assert_eq!(same_column_item_across(c, i, &other, j), left == right);
            }
        }
    }
    let mixed = Column::Mixed(vec![Value::Float(1.0), Value::Float(1.0 + f64::EPSILON)].into());
    assert!(same_column_item(&mixed, 0, 1));
}

#[test]
fn table_groups_match_first_encounter_order_and_original_members() {
    let mut rng = fastrand::Rng::with_seed(419);
    for len in [0, 1, 13, 64, 65, 4097] {
        let mut keys = Vec::new();
        let mut values = Vec::new();
        let mut model = Vec::<((i64, u8), usize, Vec<usize>)>::new();
        for row in 0..len {
            let key = rng.i64(-16..17);
            let class = rng.u8(0..4);
            let value = match class {
                0 if row % 2 == 0 => -0.0,
                0 => 0.0,
                1 => f64::from_bits(0x7ff8_0000_0000_0001 + row as u64),
                2 => f64::INFINITY,
                _ => -1.0,
            };
            keys.push(key);
            values.push(value);
            if let Some((_, _, members)) = model.iter_mut().find(|(k, _, _)| *k == (key, class)) {
                members.push(row);
            } else {
                model.push(((key, class), row, vec![row]));
            }
        }
        let t = Table::new(vec![
            ("k".into(), Column::Longs(keys.into())),
            ("v".into(), Column::Floats(values.into())),
        ])
        .unwrap();
        let cols = t.columns().iter().map(|(_, c)| c).collect::<Vec<_>>();
        let expected = model.iter().map(|(_, first, _)| *first).collect::<Vec<_>>();
        assert_eq!(table_first_positions(&t), expected);
        let groups = columns_groups(&cols, len);
        let q = table_groups(&t);
        assert_eq!(groups.len(), model.len());
        assert_eq!(q.len(), model.len());
        for (i, (_, first, members)) in model.into_iter().enumerate() {
            assert_eq!(q[i].0, first);
            assert!(q[i].1.iter().copied().eq(members.iter().map(|&r| r as i64)));
            assert_eq!(groups[i], (first, members));
        }
    }
}

#[test]
fn single_column_groups_preserve_representatives_across_multiple_drains() {
    let keys = [2, 0, 2, 1, 1, 2, 0, 0, 1, 2, 2];
    let longs = [i64::MIN, 0, 1 << 32];
    let symbols = [
        Sym::new(""),
        Sym::from_bytes(b"\xfe"),
        Sym::from_bytes(b"\xff"),
    ];
    for column in [
        Column::Longs(keys.map(|i| longs[i]).to_vec().into()),
        Column::Symbols(keys.map(|i| symbols[i]).to_vec().into()),
    ] {
        let mut drained = Vec::new();
        let rest = group_batches(
            &[&column],
            keys.len(),
            |row| row + 10,
            2,
            |first, rows| {
                drained.push((first, rows.to_vec()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            drained,
            [
                (0, vec![10, 12]),
                (1, vec![11, 16]),
                (3, vec![13, 14]),
                (0, vec![15, 19])
            ]
        );
        assert_eq!(rest, [(0, vec![20]), (1, vec![17]), (3, vec![18])]);
    }
}

#[test]
fn first_rows_compare_all_collisions_and_count_only_distinct_keys() {
    let keys = [0, 0, 4, 9, 4, 0, 1, 3, 1, 1, 5];
    let mut index = RowCandidates::default();
    for (row, key) in keys.iter().enumerate() {
        let first = index.insert(7, row, |first| keys[first] == *key);
        assert_eq!(first, keys.iter().position(|k| k == key).unwrap());
    }
    assert_eq!(index.first.len(), 1);
    assert_eq!(index.collisions[&7], [2, 3, 6, 7, 10]);
    for target in -1..=10 {
        assert_eq!(index.find(7, |i| keys[i] == target), keys.iter().position(|&k| k == target));
        assert_eq!(index.find(8, |_| true), None);
    }
}

#[test]
fn full_grades_keep_ordinals_across_runs_and_inversions() {
    fn check(keys: &[i64]) {
        for desc in [false, true] {
            let mut expected: Vec<_> = (0..keys.len()).collect();
            expected.sort_unstable_by(|&i, &j| {
                let by_key = keys[i].cmp(&keys[j]);
                let by_key = if desc { by_key.reverse() } else { by_key };
                by_key.then(i.cmp(&j))
            });
            for column in [
                Column::Longs(keys.iter().copied().collect()),
                Column::Timespans(keys.iter().copied().collect()),
                Column::Timestamps(keys.iter().copied().collect()),
            ] {
                assert_eq!(
                    column_grade(&column, desc),
                    expected,
                    "{keys:?}, desc={desc}"
                );
            }
        }
    }

    for (i, value) in [(0, 22), (1, 42), (32, 11), (55, 3), (64, 0)] {
        let mut keys: Vec<_> = (0..65).map(|j| j / 3).collect();
        keys[i] = value;
        for _ in 0..2 {
            check(&keys);
            let ints = Column::Ints(keys.iter().map(|&x| x as i32).collect());
            for desc in [false, true] {
                let mut expected: Vec<_> = (0..keys.len()).collect();
                expected.sort_by_key(|&j| if desc { -keys[j] } else { keys[j] });
                assert_eq!(column_grade(&ints, desc), expected);
            }
            keys.reverse();
        }
    }

    for n in [33, 64, 65, 129] {
        for count in 1..=6 {
            let mut keys: Vec<_> = (0..n as i64).collect();
            for i in 0..count {
                keys[(i + 1) * n / (count + 1)] = if i % 2 == 0 { 1 } else { i64::MAX };
            }
            check(&keys);
            keys.reverse();
            check(&keys);
        }
    }

    for (n, count) in [
        (512, 4),
        (512, 5),
        (2048, 8),
        (2048, 9),
        (16384, 63),
        (16384, 64),
        (16384, 65),
    ] {
        let mut keys: Vec<_> = (0..n as i64).collect();
        for i in 0..count {
            keys[(i + 1) * n / (count + 1)] = if i % 2 == 0 { 1 } else { n as i64 };
        }
        check(&keys);
        keys.reverse();
        check(&keys);
    }

    check(&[]);
    check(&[i64::MIN]);
    for n in [31, 32, 33, 63, 64, 65, 127, 128, 129, 257] {
        let mut keys: Vec<_> = (0..n as i64).collect();
        keys[0] = i64::MIN;
        keys[1] = i64::MIN + 1;
        keys[n - 1] = i64::MAX;
        check(&vec![i64::MIN; n]);
        for _ in 0..2 {
            check(&keys);
            for i in 1..n {
                let key = keys[i];
                keys[i] = keys[i - 1];
                check(&keys);
                keys[i] = key;
                keys.swap(i - 1, i);
                check(&keys);
                keys.swap(i - 1, i);
            }
            keys.reverse();
        }
    }
}

#[test]
fn grade_runs_cover_cross_block_pairs_and_preserve_reverse_ties() {
    fn check(column: Column) {
        let n = column.len();
        for desc in [false, true] {
            let full = column_grade(&column, desc);
            for k in [1, n / 8] {
                assert_eq!(
                    limited_grade(&column, desc, GradeLimit::First(k)).unwrap(),
                    full[..k]
                );
                assert_eq!(
                    limited_grade(&column, desc, GradeLimit::Last(k)).unwrap(),
                    full[n - k..]
                );
            }
        }
    }

    for n in [8, 31, 32, 33, 63, 64, 65, 66, 97, 257] {
        let mut keys: Vec<i64> = (0..n as i64).collect();
        keys[0] = i64::MIN;
        keys[n - 1] = i64::MAX;
        for _ in 0..2 {
            check(Column::Longs(keys.clone().into()));
            for i in 1..n {
                keys.swap(i - 1, i);
                check(Column::Longs(keys.clone().into()));
                keys.swap(i - 1, i);
            }
            keys.reverse();
        }
        let tied = (0..n).map(|i| (i / 35) as i64).collect::<Vec<_>>();
        check(Column::Timestamps(tied.iter().copied().collect()));
        check(Column::Timespans(tied.iter().rev().copied().collect()));
        check(Column::Bools((0..n).map(|i| i > 31).collect()));
        check(Column::Guids((0..n).map(|i| [i as u8; 16]).collect()));
        check(Column::Reals(
            [f32::NAN, -0.0, 0.0, f32::INFINITY]
                .into_iter()
                .cycle()
                .take(n)
                .collect(),
        ));
    }
}

#[test]
fn msb_parallel_radix_sort_u64_is_stable_across_uniform_constant_and_skewed_keys() {
    let mut rng = fastrand::Rng::with_seed(0x50a7_u64);
    let n = 150_000usize;
    let verify = |keys: &[u64]| {
        let mut rows: Vec<usize> = (0..keys.len()).collect();
        radix_sort_u64(&mut rows, |i| keys[i]);
        assert_eq!(rows.len(), keys.len());
        for w in rows.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(
                keys[a] < keys[b] || (keys[a] == keys[b] && a < b),
                "stability/order mismatch at ({a}, {b}): {} vs {}",
                keys[a],
                keys[b]
            );
        }
    };
    // Uniform narrow-exponent floats (like prices 100..110) with ties, NaNs, and +/-0.0.
    let floats: Vec<u64> = (0..n)
        .map(|i| {
            let f = match i % 997 {
                0 => f64::NAN,
                1 => -0.0,
                2 => 0.0,
                _ => 100.0 + (rng.u32(..10_000) as f64) * 0.001,
            };
            float_sort_key(f, false)
        })
        .collect();
    verify(&floats);
    // All equal keys.
    verify(&vec![42u64; n]);
    // Heavily skewed: 99.99% clustered in 10 bits + 1 huge outlier forcing parallel recursion.
    let mut skewed: Vec<u64> = (0..n).map(|_| u64::from(rng.u16(..1024))).collect();
    skewed[n / 3] = u64::MAX;
    verify(&skewed);
}

#[test]
fn msb_parallel_radix_sort_u32_and_sym_counting_sort_are_stable() {
    let mut rng = fastrand::Rng::with_seed(0x32b1_u64);
    let n = 150_000usize;
    let verify_u32 = |keys: &[u32]| {
        let mut rows: Vec<usize> = (0..keys.len()).collect();
        radix_sort_u32(&mut rows, |i| keys[i]);
        let direct = radix_grade_u32(keys.len(), |i| keys[i]);
        assert_eq!(rows, direct);
        for w in rows.windows(2) {
            let (a, b) = (w[0], w[1]);
            assert!(
                keys[a] < keys[b] || (keys[a] == keys[b] && a < b),
                "u32 stability/order mismatch at ({a}, {b}): {} vs {}",
                keys[a],
                keys[b]
            );
        }
    };
    let uniform: Vec<u32> = (0..n).map(|_| rng.u32(..)).collect();
    verify_u32(&uniform);
    verify_u32(&vec![7u32; n]);
    let mut skewed: Vec<u32> = (0..n).map(|_| u32::from(rng.u16(..512))).collect();
    skewed[n / 5] = u32::MAX;
    verify_u32(&skewed);

    // Parallel counting sort for low-cardinality symbols (asc + desc + permutation stability).
    let syms_pool: Vec<Sym> = (0..64).map(|i| Sym::new(&format!("csym_{i:02}"))).collect();
    let sym_vec: Vec<Sym> = (0..n).map(|_| syms_pool[rng.usize(..syms_pool.len())]).collect();
    for desc in [false, true] {
        let direct = counting_grade_syms(&sym_vec, desc, SymSpan::for_column(&sym_vec));
        let mut perm: Vec<usize> = (0..n).collect();
        counting_sort_syms(&mut perm, &sym_vec, desc, SymSpan::for_column(&sym_vec));
        assert_eq!(direct, perm);
        for w in direct.windows(2) {
            let (a, b) = (w[0], w[1]);
            let ord = if desc {
                sym_vec[b].cmp(&sym_vec[a])
            } else {
                sym_vec[a].cmp(&sym_vec[b])
            };
            assert!(
                ord == Ordering::Less || (ord == Ordering::Equal && a < b),
                "sym counting sort mismatch desc={desc} at ({a}, {b})"
            );
        }
    }
}
