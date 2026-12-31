//! Archive scans with AArch64 NEON and runtime-dispatched x86-64 AVX2
//! kernels. All entry points also support portable scalar execution.
use crate::sql::ast::BinaryOp;

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2() -> bool {
    std::is_x86_feature_detected!("avx2")
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn has_avx2_popcnt() -> bool {
    std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("popcnt")
}

/// Emit (start, length) for each run of equal pairs. Treat the first
/// row of each worker slice as a new run, including at a shared key.
pub(super) fn pair_runs(a: &[u32], b: &[u32], emit: impl FnMut(usize, usize)) {
    #[cfg(target_arch = "x86_64")]
    if has_avx2() {
        // SAFETY: the current CPU supports the requested instructions.
        return unsafe { x86::pair_runs(a, b, emit) };
    }
    scan_pairs(a, b, emit)
}

#[inline(always)]
fn scan_pairs(a: &[u32], b: &[u32], mut emit: impl FnMut(usize, usize)) {
    assert_eq!(a.len(), b.len());
    if a.is_empty() { return; }
    let mut start = 0;
    // Fixed-width comparisons lower to vector instructions. Only the
    // rows following a change need to touch the scatter buffers.
    let mut i = 0;
    while i + 32 < a.len() {
        let (x, y) = (&a[i..=i + 32], &b[i..=i + 32]);
        let mut mask = 0u32;
        for k in 0..32 {
            let change = (x[k] ^ x[k + 1]) | (y[k] ^ y[k + 1]);
            mask |= u32::from(change != 0) << k;
        }
        while mask != 0 {
            let end = i + mask.trailing_zeros() as usize + 1;
            emit(start, end - start);
            start = end;
            mask &= mask - 1;
        }
        i += 32;
    }
    for k in i + 1..a.len() {
        if (a[k], b[k]) != (a[k - 1], b[k - 1]) {
            emit(start, k - start);
            start = k;
        }
    }
    emit(start, a.len() - start);
}

// --- Single-pass min/max over nonempty numeric slices ---

pub(super) fn minmax_u8(xs: &[u8]) -> (u8, u8) {
    debug_assert!(!xs.is_empty());
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::minmax_u8(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 64 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::minmax_u8(xs) };
    }
    scalar_minmax(xs)
}

pub(super) fn minmax_i16(xs: &[i16]) -> (i16, i16) {
    debug_assert!(!xs.is_empty());
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::minmax_i16(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 32 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::minmax_i16(xs) };
    }
    scalar_minmax(xs)
}

pub(super) fn minmax_i32(xs: &[i32]) -> (i32, i32) {
    debug_assert!(!xs.is_empty());
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::minmax_i32(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::minmax_i32(xs) };
    }
    scalar_minmax(xs)
}

pub(super) fn minmax_i64(xs: &[i64]) -> (i64, i64) {
    debug_assert!(!xs.is_empty());
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::minmax_i64(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::minmax_i64(xs) };
    }
    scalar_minmax(xs)
}

#[inline]
fn scalar_minmax<T: Copy + Ord>(xs: &[T]) -> (T, T) {
    // Independent reductions let LLVM vectorize both loops on AArch64.
    (xs.iter().copied().min().unwrap(), xs.iter().copied().max().unwrap())
}

// --- Widening numeric sums ---

pub(super) fn sum_u8(xs: &[u8]) -> i64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::sum_u8(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 64 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::sum_u8(xs) };
    }
    xs.iter().map(|&v| i64::from(v)).sum()
}

pub(super) fn sum_i16(xs: &[i16]) -> i64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::sum_i16(xs) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 32 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::sum_i16(xs) };
    }
    xs.iter().map(|&v| i64::from(v)).sum()
}

pub(super) fn sum_i32(xs: &[i32]) -> i64 {
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::sum_i32(xs) };
    }
    xs.iter().map(|&v| i64::from(v)).sum()
}

// Split a signed value into a signed high half and an unsigned low
// half so each independent sum can vectorize without a carry chain.
// Both halves fit in 64 bits even for a full chunk of extreme inputs.
pub(super) fn sum_i64(xs: &[i64]) -> i128 {
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 32 && has_avx2() {
        // SAFETY: AVX2 availability was checked above.
        return unsafe { x86::sum_i64(xs) };
    }
    sum_halves(xs)
}

#[inline(always)]
fn sum_halves(xs: &[i64]) -> i128 {
    let mut total = 0i128;
    for page in xs.chunks(1 << 30) {
        let (mut low, mut high) = (0u64, 0i64);
        for &x in page {
            low += u64::from(x as u32);
            high += x >> 32;
        }
        total += (i128::from(high) << 32) + i128::from(low);
    }
    total
}

// --- Bitset union popcount for exact distinct ---

pub(super) fn or_popcount_bitsets(bits: &[Vec<u64>]) -> i64 {
    if bits.is_empty() { return 0; }
    let words = bits[0].len();
    assert!(bits.iter().all(|b| b.len() == words), "bitsets must have equal lengths");
    // Split the output by word position. Each worker owns a disjoint
    // range of the union, so the final reduction just adds counts.
    let workers = (words.saturating_mul(bits.len()) >> 17).min(32).min(crate::pool::query_threads(0));
    if workers >= 2 {
        return crate::pool::map_chunks(words, 64, 1024, workers, |range| {
            let pages: Vec<_> = bits.iter().map(|page| &page[range.clone()]).collect();
            union(&pages)
        }).into_iter().sum();
    }
    union(&bits.iter().map(Vec::as_slice).collect::<Vec<_>>())
}

fn union(bits: &[&[u64]]) -> i64 {
    let words = bits[0].len();
    assert!(bits.iter().all(|b| b.len() == words), "bitsets must have equal lengths");
    #[cfg(target_arch = "x86_64")]
    if words >= 8 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::or_popcount_bitsets(bits, words) };
    }
    // Fold consecutive words of each worker's page into a small local
    // block. Each source is linear and the final population count can vectorize.
    let mut total = 0;
    for start in (0..words).step_by(64) {
        let end = words.min(start + 64);
        let mut block = [0u64; 64];
        for page in bits {
            for (a, &v) in block.iter_mut().zip(&page[start..end]) { *a |= v; }
        }
        total += block.into_iter().map(|x| i64::from(x.count_ones())).sum::<i64>();
    }
    total
}

// --- Constant-outcome check when an i64 bound falls outside a narrow type ---

#[inline]
fn narrow_bounds_check(op: BinaryOp, v: i64, min: i64, max: i64) -> Option<bool> {
    if v < min {
        return Some(matches!(op, BinaryOp::NotEq | BinaryOp::Gt | BinaryOp::GtEq));
    }
    if v > max {
        return Some(matches!(op, BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq));
    }
    None
}

// --- Direct predicate counting ---

pub(super) fn count_cmp_u8(xs: &[u8], op: BinaryOp, v: i64) -> usize {
    if let Some(all) = narrow_bounds_check(op, v, 0, u8::MAX as i64) {
        return if all { xs.len() } else { 0 };
    }
    let bound = v as u8;
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::count_cmp_u8(xs, op, bound) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 64 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::count_cmp_u8(xs, op, bound) };
    }
    scalar_count_cmp(xs, op, bound)
}

pub(super) fn count_cmp_i16(xs: &[i16], op: BinaryOp, v: i64) -> usize {
    if let Some(all) = narrow_bounds_check(op, v, i64::from(i16::MIN), i64::from(i16::MAX)) {
        return if all { xs.len() } else { 0 };
    }
    let bound = v as i16;
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 64 {
        // SAFETY: NEON is enabled for this target.
        return unsafe { neon::count_cmp_i16(xs, op, bound) };
    }
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 32 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::count_cmp_i16(xs, op, bound) };
    }
    scalar_count_cmp(xs, op, bound)
}

pub(super) fn count_cmp_i32(xs: &[i32], op: BinaryOp, v: i64) -> usize {
    if let Some(all) = narrow_bounds_check(op, v, i64::from(i32::MIN), i64::from(i32::MAX)) {
        return if all { xs.len() } else { 0 };
    }
    let bound = v as i32;
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::count_cmp_i32(xs, op, bound) };
    }
    scalar_count_cmp(xs, op, bound)
}

pub(super) fn count_cmp_i64(xs: &[i64], op: BinaryOp, v: i64) -> usize {
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::count_cmp_i64(xs, op, v) };
    }
    scalar_count_cmp(xs, op, v)
}

#[inline]
fn scalar_count_cmp<T: Copy + Ord>(xs: &[T], op: BinaryOp, v: T) -> usize {
    macro_rules! count {
        ($op:tt) => { xs.iter().map(|&x| u32::from(x $op v)).sum::<u32>() as usize };
    }
    match op {
        BinaryOp::Eq => count!(==),
        BinaryOp::NotEq => count!(!=),
        BinaryOp::Lt => count!(<),
        BinaryOp::LtEq => count!(<=),
        BinaryOp::Gt => count!(>),
        BinaryOp::GtEq => count!(>=),
        _ => unreachable!(),
    }
}

// --- Dense block filtering (writes matching row indices `base + i` into `out`) ---

pub(super) fn filter_cmp_u8(xs: &[u8], base: u32, op: BinaryOp, v: i64, out: &mut [u32]) -> usize {
    assert!(out.len() >= xs.len(), "filter output must hold every input row");
    if let Some(all) = narrow_bounds_check(op, v, 0, u8::MAX as i64) {
        if !all { return 0; }
        for (i, dst) in out[..xs.len()].iter_mut().enumerate() { *dst = base + i as u32; }
        return xs.len();
    }
    let bound = v as u8;
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 64 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::filter_cmp_u8(xs, base, op, bound, out) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 32 {
        // SAFETY: compiled only for targets with NEON enabled.
        return unsafe { neon::filter_cmp_u8(xs, base, op, bound, out) };
    }
    scalar_filter_cmp(xs, base, op, bound, out)
}

pub(super) fn filter_cmp_i16(xs: &[i16], base: u32, op: BinaryOp, v: i64, out: &mut [u32]) -> usize {
    assert!(out.len() >= xs.len(), "filter output must hold every input row");
    if let Some(all) = narrow_bounds_check(op, v, i64::from(i16::MIN), i64::from(i16::MAX)) {
        if !all { return 0; }
        for (i, dst) in out[..xs.len()].iter_mut().enumerate() { *dst = base + i as u32; }
        return xs.len();
    }
    let bound = v as i16;
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 32 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::filter_cmp_i16(xs, base, op, bound, out) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 32 {
        // SAFETY: compiled only for targets with NEON enabled.
        return unsafe { neon::filter_cmp_i16(xs, base, op, bound, out) };
    }
    scalar_filter_cmp(xs, base, op, bound, out)
}

pub(super) fn filter_cmp_i32(xs: &[i32], base: u32, op: BinaryOp, v: i64, out: &mut [u32]) -> usize {
    assert!(out.len() >= xs.len(), "filter output must hold every input row");
    if let Some(all) = narrow_bounds_check(op, v, i64::from(i32::MIN), i64::from(i32::MAX)) {
        if !all { return 0; }
        for (i, dst) in out[..xs.len()].iter_mut().enumerate() { *dst = base + i as u32; }
        return xs.len();
    }
    let bound = v as i32;
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::filter_cmp_i32(xs, base, op, bound, out) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 32 {
        // SAFETY: compiled only for targets with NEON enabled.
        return unsafe { neon::filter_cmp_i32(xs, base, op, bound, out) };
    }
    scalar_filter_cmp(xs, base, op, bound, out)
}

pub(super) fn filter_cmp_u32_eq(xs: &[u32], base: u32, target: u32, negated: bool, out: &mut [u32]) -> usize {
    assert!(out.len() >= xs.len(), "filter output must hold every input row");
    let op = if negated { BinaryOp::NotEq } else { BinaryOp::Eq };
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above; u32 and i32 have identical equality semantics.
        let signed = unsafe { std::slice::from_raw_parts(xs.as_ptr().cast::<i32>(), xs.len()) };
        return unsafe { x86::filter_cmp_i32(signed, base, op, target as i32, out) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 32 {
        // SAFETY: compiled only for targets with NEON enabled.
        return unsafe { neon::filter_cmp_u32(xs, base, op, target, out) };
    }
    scalar_filter_cmp(xs, base, op, target, out)
}

pub(super) fn filter_cmp_i64(xs: &[i64], base: u32, op: BinaryOp, v: i64, out: &mut [u32]) -> usize {
    assert!(out.len() >= xs.len(), "filter output must hold every input row");
    #[cfg(target_arch = "x86_64")]
    if xs.len() >= 16 && has_avx2_popcnt() {
        // SAFETY: AVX2 and POPCNT availability were checked above.
        return unsafe { x86::filter_cmp_i64(xs, base, op, v, out) };
    }
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    if xs.len() >= 32 {
        // SAFETY: compiled only for targets with NEON enabled.
        return unsafe { neon::filter_cmp_i64(xs, base, op, v, out) };
    }
    scalar_filter_cmp(xs, base, op, v, out)
}

#[inline]
fn scalar_filter_cmp<T: Copy + Ord>(xs: &[T], base: u32, op: BinaryOp, v: T, out: &mut [u32]) -> usize {
    macro_rules! scan {
        ($op:tt) => {{
            let mut n = 0;
            for (i, &x) in xs.iter().enumerate() {
                out[n] = base + i as u32;
                n += usize::from(x $op v);
            }
            n
        }};
    }
    match op {
        BinaryOp::Eq => scan!(==),
        BinaryOp::NotEq => scan!(!=),
        BinaryOp::Lt => scan!(<),
        BinaryOp::LtEq => scan!(<=),
        BinaryOp::Gt => scan!(>),
        BinaryOp::GtEq => scan!(>=),
        _ => unreachable!(),
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon;

// Expand a comparison mask to stable, zero-based offsets. Each group
// consumes eight input rows, so the caller can always write eight slots
// and reuse the tail for the next group.
#[cfg(any(target_arch = "x86_64", all(target_arch = "aarch64", target_feature = "neon")))]
static LANES: [[u8; 8]; 256] = {
    let mut table = [[0u8; 8]; 256];
    let mut mask = 0;
    while mask < 256 {
        let mut k = 0;
        let mut bit = 0;
        while bit < 8 {
            if mask & (1 << bit) != 0 {
                table[mask][k] = bit;
                k += 1;
            }
            bit += 1;
        }
        mask += 1;
    }
    table
};

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{BinaryOp, scalar_count_cmp, scalar_filter_cmp};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub(super) fn pair_runs(a: &[u32], b: &[u32], emit: impl FnMut(usize, usize)) {
        super::scan_pairs(a, b, emit);
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn minmax_u8(xs: &[u8]) -> (u8, u8) {
        let mut ptr = xs.as_ptr();
        let chunks = xs.len() / 32;
        let mut vmin = unsafe { _mm256_loadu_si256(ptr.cast()) };
        let mut vmax = vmin;
        for _ in 1..chunks {
            ptr = unsafe { ptr.add(32) };
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            vmin = _mm256_min_epu8(vmin, v);
            vmax = _mm256_max_epu8(vmax, v);
        }
        let mut min_buf = [0u8; 32];
        let mut max_buf = [0u8; 32];
        unsafe {
            _mm256_storeu_si256(min_buf.as_mut_ptr().cast(), vmin);
            _mm256_storeu_si256(max_buf.as_mut_ptr().cast(), vmax);
        }
        let mut lo = min_buf[0];
        let mut hi = max_buf[0];
        for i in 1..32 {
            if min_buf[i] < lo { lo = min_buf[i]; }
            if max_buf[i] > hi { hi = max_buf[i]; }
        }
        for &v in &xs[chunks * 32..] {
            if v < lo { lo = v; }
            if v > hi { hi = v; }
        }
        (lo, hi)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn minmax_i16(xs: &[i16]) -> (i16, i16) {
        let mut ptr = xs.as_ptr();
        let chunks = xs.len() / 16;
        let mut vmin = unsafe { _mm256_loadu_si256(ptr.cast()) };
        let mut vmax = vmin;
        for _ in 1..chunks {
            ptr = unsafe { ptr.add(16) };
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            vmin = _mm256_min_epi16(vmin, v);
            vmax = _mm256_max_epi16(vmax, v);
        }
        let mut min_buf = [0i16; 16];
        let mut max_buf = [0i16; 16];
        unsafe {
            _mm256_storeu_si256(min_buf.as_mut_ptr().cast(), vmin);
            _mm256_storeu_si256(max_buf.as_mut_ptr().cast(), vmax);
        }
        let mut lo = min_buf[0];
        let mut hi = max_buf[0];
        for i in 1..16 {
            if min_buf[i] < lo { lo = min_buf[i]; }
            if max_buf[i] > hi { hi = max_buf[i]; }
        }
        for &v in &xs[chunks * 16..] {
            if v < lo { lo = v; }
            if v > hi { hi = v; }
        }
        (lo, hi)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn minmax_i32(xs: &[i32]) -> (i32, i32) {
        let mut ptr = xs.as_ptr();
        let chunks = xs.len() / 8;
        let mut vmin = unsafe { _mm256_loadu_si256(ptr.cast()) };
        let mut vmax = vmin;
        for _ in 1..chunks {
            ptr = unsafe { ptr.add(8) };
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            vmin = _mm256_min_epi32(vmin, v);
            vmax = _mm256_max_epi32(vmax, v);
        }
        let mut min_buf = [0i32; 8];
        let mut max_buf = [0i32; 8];
        unsafe {
            _mm256_storeu_si256(min_buf.as_mut_ptr().cast(), vmin);
            _mm256_storeu_si256(max_buf.as_mut_ptr().cast(), vmax);
        }
        let mut lo = min_buf[0];
        let mut hi = max_buf[0];
        for i in 1..8 {
            if min_buf[i] < lo { lo = min_buf[i]; }
            if max_buf[i] > hi { hi = max_buf[i]; }
        }
        for &v in &xs[chunks * 8..] {
            if v < lo { lo = v; }
            if v > hi { hi = v; }
        }
        (lo, hi)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn minmax_i64(xs: &[i64]) -> (i64, i64) {
        let mut ptr = xs.as_ptr();
        let chunks = xs.len() / 4;
        let mut vmin = unsafe { _mm256_loadu_si256(ptr.cast()) };
        let mut vmax = vmin;
        for _ in 1..chunks {
            ptr = unsafe { ptr.add(4) };
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let gt_max = _mm256_cmpgt_epi64(v, vmax);
            vmax = _mm256_blendv_epi8(vmax, v, gt_max);
            let lt_min = _mm256_cmpgt_epi64(vmin, v);
            vmin = _mm256_blendv_epi8(vmin, v, lt_min);
        }
        let mut min_buf = [0i64; 4];
        let mut max_buf = [0i64; 4];
        unsafe {
            _mm256_storeu_si256(min_buf.as_mut_ptr().cast(), vmin);
            _mm256_storeu_si256(max_buf.as_mut_ptr().cast(), vmax);
        }
        let mut lo = min_buf[0];
        let mut hi = max_buf[0];
        for i in 1..4 {
            if min_buf[i] < lo { lo = min_buf[i]; }
            if max_buf[i] > hi { hi = max_buf[i]; }
        }
        for &v in &xs[chunks * 4..] {
            if v < lo { lo = v; }
            if v > hi { hi = v; }
        }
        (lo, hi)
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn sum_u8(xs: &[u8]) -> i64 {
        let zero = _mm256_setzero_si256();
        let mut acc0 = zero;
        let mut acc1 = zero;
        let chunks = xs.len() / 64;
        let mut ptr = xs.as_ptr();
        for _ in 0..chunks {
            let v0 = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let v1 = unsafe { _mm256_loadu_si256(ptr.add(32).cast()) };
            acc0 = _mm256_add_epi64(acc0, _mm256_sad_epu8(v0, zero));
            acc1 = _mm256_add_epi64(acc1, _mm256_sad_epu8(v1, zero));
            ptr = unsafe { ptr.add(64) };
        }
        acc0 = _mm256_add_epi64(acc0, acc1);
        let mut buf = [0u64; 4];
        unsafe { _mm256_storeu_si256(buf.as_mut_ptr().cast(), acc0); }
        let mut total = (buf[0] + buf[1] + buf[2] + buf[3]) as i64;
        for &v in &xs[chunks * 64..] {
            total += i64::from(v);
        }
        total
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn sum_i16(xs: &[i16]) -> i64 {
        let ones = _mm256_set1_epi16(1);
        let mut acc64 = _mm256_setzero_si256();
        let mut offset = 0;
        // 128 vectors * 2 * 32768 = 8,388,608 << i32::MAX, so i32 lanes cannot overflow.
        while offset + 16 <= xs.len() {
            let vecs = ((xs.len() - offset) / 16).min(128);
            let mut acc32 = _mm256_setzero_si256();
            let mut ptr = unsafe { xs.as_ptr().add(offset) };
            for _ in 0..vecs {
                let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
                acc32 = _mm256_add_epi32(acc32, _mm256_madd_epi16(v, ones));
                ptr = unsafe { ptr.add(16) };
            }
            let lo = _mm256_cvtepi32_epi64(_mm256_castsi256_si128(acc32));
            let hi = _mm256_cvtepi32_epi64(_mm256_extracti128_si256(acc32, 1));
            acc64 = _mm256_add_epi64(acc64, _mm256_add_epi64(lo, hi));
            offset += vecs * 16;
        }
        let mut buf = [0i64; 4];
        unsafe { _mm256_storeu_si256(buf.as_mut_ptr().cast(), acc64); }
        let mut total = buf[0] + buf[1] + buf[2] + buf[3];
        for &v in &xs[offset..] {
            total += i64::from(v);
        }
        total
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn sum_i32(xs: &[i32]) -> i64 {
        let mut acc0 = _mm256_setzero_si256();
        let mut acc1 = _mm256_setzero_si256();
        let chunks = xs.len() / 8;
        let mut ptr = xs.as_ptr();
        for _ in 0..chunks {
            let lo = unsafe { _mm_loadu_si128(ptr.cast()) };
            let hi = unsafe { _mm_loadu_si128(ptr.add(4).cast()) };
            acc0 = _mm256_add_epi64(acc0, _mm256_cvtepi32_epi64(lo));
            acc1 = _mm256_add_epi64(acc1, _mm256_cvtepi32_epi64(hi));
            ptr = unsafe { ptr.add(8) };
        }
        acc0 = _mm256_add_epi64(acc0, acc1);
        let mut buf = [0i64; 4];
        unsafe { _mm256_storeu_si256(buf.as_mut_ptr().cast(), acc0); }
        let mut total = buf[0] + buf[1] + buf[2] + buf[3];
        for &v in &xs[chunks * 8..] {
            total += i64::from(v);
        }
        total
    }

    // Inline the independent high/low reductions under AVX2 so the
    // portable executable can still use full-width integer operations.
    #[target_feature(enable = "avx2")]
    pub(super) fn sum_i64(xs: &[i64]) -> i128 { super::sum_halves(xs) }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn or_popcount_bitsets(bits: &[&[u64]], words: usize) -> i64 {
        let mut total = 0i64;
        let mut buf = [0u64; 4];
        // Read a full run of cache lines before moving to the next
        // worker's bitset. All pages have exactly `words` entries.
        for off in (0..words / 32 * 32).step_by(32) {
            let mut acc = [_mm256_setzero_si256(); 8];
            for b in bits {
                for (j, a) in acc.iter_mut().enumerate() {
                    // SAFETY: each 32-word chunk has eight full vectors.
                    let v = unsafe { _mm256_loadu_si256(b.as_ptr().add(off + j * 4).cast()) };
                    *a = _mm256_or_si256(*a, v);
                }
            }
            for v in acc {
                // SAFETY: buf has room for exactly one unaligned vector.
                unsafe { _mm256_storeu_si256(buf.as_mut_ptr().cast(), v); }
                total += i64::from(buf[0].count_ones() + buf[1].count_ones() + buf[2].count_ones() + buf[3].count_ones());
            }
        }
        for i in words / 32 * 32..words {
            let word = bits.iter().fold(0u64, |acc, b| acc | b[i]);
            total += i64::from(word.count_ones());
        }
        total
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn count_cmp_u8(xs: &[u8], op: BinaryOp, bound: u8) -> usize {
        let chunks = xs.len() / 32;
        let mut ptr = xs.as_ptr();
        let mut count = 0usize;
        match op {
            BinaryOp::Eq | BinaryOp::NotEq => {
                let vb = _mm256_set1_epi8(bound as i8);
                let invert = matches!(op, BinaryOp::NotEq);
                for _ in 0..chunks {
                    let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
                    let mut m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vb)) as u32;
                    if invert { m = !m; }
                    count += m.count_ones() as usize;
                    ptr = unsafe { ptr.add(32) };
                }
            }
            BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::Lt | BinaryOp::GtEq => {
                let bias = _mm256_set1_epi8(-128i8);
                let vb = _mm256_set1_epi8((bound ^ 0x80) as i8);
                let flip = matches!(op, BinaryOp::Lt | BinaryOp::GtEq);
                let invert = matches!(op, BinaryOp::LtEq | BinaryOp::GtEq);
                for _ in 0..chunks {
                    let v = _mm256_xor_si256(unsafe { _mm256_loadu_si256(ptr.cast()) }, bias);
                    let cmp = if flip { _mm256_cmpgt_epi8(vb, v) } else { _mm256_cmpgt_epi8(v, vb) };
                    let mut m = _mm256_movemask_epi8(cmp) as u32;
                    if invert { m = !m; }
                    count += m.count_ones() as usize;
                    ptr = unsafe { ptr.add(32) };
                }
            }
            _ => unreachable!(),
        }
        count + scalar_count_cmp(&xs[chunks * 32..], op, bound)
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn count_cmp_i16(xs: &[i16], op: BinaryOp, bound: i16) -> usize {
        let chunks = xs.len() / 16;
        let mut ptr = xs.as_ptr();
        let vb = _mm256_set1_epi16(bound);
        let mut count = 0usize;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi16(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi16(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi16(vb, v),
                _ => unreachable!(),
            };
            let mut m = _mm256_movemask_epi8(cmp) as u32;
            if invert { m = !m; }
            count += (m.count_ones() >> 1) as usize;
            ptr = unsafe { ptr.add(16) };
        }
        count + scalar_count_cmp(&xs[chunks * 16..], op, bound)
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn count_cmp_i32(xs: &[i32], op: BinaryOp, bound: i32) -> usize {
        let chunks = xs.len() / 8;
        let mut ptr = xs.as_ptr();
        let vb = _mm256_set1_epi32(bound);
        let mut count = 0usize;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi32(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi32(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi32(vb, v),
                _ => unreachable!(),
            };
            let mut m = _mm256_movemask_ps(_mm256_castsi256_ps(cmp)) as u32;
            if invert { m = (!m) & 0xff; }
            count += m.count_ones() as usize;
            ptr = unsafe { ptr.add(8) };
        }
        count + scalar_count_cmp(&xs[chunks * 8..], op, bound)
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn count_cmp_i64(xs: &[i64], op: BinaryOp, bound: i64) -> usize {
        let chunks = xs.len() / 4;
        let mut ptr = xs.as_ptr();
        let vb = _mm256_set1_epi64x(bound);
        let mut count = 0usize;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi64(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi64(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi64(vb, v),
                _ => unreachable!(),
            };
            let mut m = _mm256_movemask_pd(_mm256_castsi256_pd(cmp)) as u32;
            if invert { m = (!m) & 0xf; }
            count += m.count_ones() as usize;
            ptr = unsafe { ptr.add(4) };
        }
        count + scalar_count_cmp(&xs[chunks * 4..], op, bound)
    }

    // SAFETY: the caller checked AVX2 and POPCNT and reserved an output lane for
    // every input. Only the prefix of each store is committed. The next
    // store can overwrite its unused tail without crossing the end.
    #[inline]
    #[target_feature(enable = "avx2,popcnt")]
    unsafe fn emit_mask8(mask: u8, start: u32, dst: *mut u32, n: &mut usize) {
        // SAFETY: each lookup row holds exactly eight byte offsets.
        let offsets = unsafe { _mm_loadl_epi64(super::LANES[mask as usize].as_ptr().cast()) };
        let packed = _mm256_add_epi32(_mm256_set1_epi32(start as i32), _mm256_cvtepu8_epi32(offsets));
        unsafe { _mm256_storeu_si256(dst.add(*n).cast(), packed); }
        *n += mask.count_ones() as usize;
    }

    #[inline]
    #[target_feature(enable = "avx2,popcnt")]
    unsafe fn emit_mask32(mask: u32, start: u32, dst: *mut u32, n: &mut usize) {
        if mask == 0 { return; }
        for i in [0, 8, 16, 24] {
            // SAFETY: at most eight lanes per submask, 32 in total.
            unsafe { emit_mask8((mask >> i) as u8, start + i, dst, n); }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,popcnt")]
    unsafe fn emit_mask4(mask: u32, start: u32, dst: *mut u32, n: &mut usize) {
        if mask == 0 { return; }
        // SAFETY: a four-bit mask uses the first four offsets only.
        let offsets = unsafe { _mm_loadl_epi64(super::LANES[mask as usize].as_ptr().cast()) };
        let packed = _mm_add_epi32(_mm_set1_epi32(start as i32), _mm_cvtepu8_epi32(offsets));
        unsafe { _mm_storeu_si128(dst.add(*n).cast(), packed); }
        *n += mask.count_ones() as usize;
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn filter_cmp_u8(xs: &[u8], base: u32, op: BinaryOp, bound: u8, out: &mut [u32]) -> usize {
        let chunks = xs.len() / 32;
        let mut ptr = xs.as_ptr();
        let dst = out.as_mut_ptr();
        let mut n = 0usize;
        let mut start = base;
        match op {
            BinaryOp::Eq | BinaryOp::NotEq => {
                let vb = _mm256_set1_epi8(bound as i8);
                let invert = matches!(op, BinaryOp::NotEq);
                for _ in 0..chunks {
                    let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
                    let mut m = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, vb)) as u32;
                    if invert { m = !m; }
                    unsafe { emit_mask32(m, start, dst, &mut n); }
                    ptr = unsafe { ptr.add(32) };
                    start += 32;
                }
            }
            BinaryOp::Gt | BinaryOp::LtEq | BinaryOp::Lt | BinaryOp::GtEq => {
                let bias = _mm256_set1_epi8(-128i8);
                let vb = _mm256_set1_epi8((bound ^ 0x80) as i8);
                let flip = matches!(op, BinaryOp::Lt | BinaryOp::GtEq);
                let invert = matches!(op, BinaryOp::LtEq | BinaryOp::GtEq);
                for _ in 0..chunks {
                    let v = _mm256_xor_si256(unsafe { _mm256_loadu_si256(ptr.cast()) }, bias);
                    let cmp = if flip { _mm256_cmpgt_epi8(vb, v) } else { _mm256_cmpgt_epi8(v, vb) };
                    let mut m = _mm256_movemask_epi8(cmp) as u32;
                    if invert { m = !m; }
                    unsafe { emit_mask32(m, start, dst, &mut n); }
                    ptr = unsafe { ptr.add(32) };
                    start += 32;
                }
            }
            _ => unreachable!(),
        }
        n + scalar_filter_cmp(&xs[chunks * 32..], start, op, bound, &mut out[n..])
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn filter_cmp_i16(xs: &[i16], base: u32, op: BinaryOp, bound: i16, out: &mut [u32]) -> usize {
        let chunks = xs.len() / 16;
        let mut ptr = xs.as_ptr();
        let dst = out.as_mut_ptr();
        let vb = _mm256_set1_epi16(bound);
        let mut n = 0usize;
        let mut start = base;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi16(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi16(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi16(vb, v),
                _ => unreachable!(),
            };
            // Each comparison is either zero or -1. Saturating the
            // halves to bytes produces one mask bit per input, in order.
            let bytes = _mm_packs_epi16(_mm256_castsi256_si128(cmp), _mm256_extracti128_si256::<1>(cmp));
            let mut m = _mm_movemask_epi8(bytes) as u16;
            if invert { m = !m; }
            if m != 0 {
                // SAFETY: two groups of eight for sixteen input lanes.
                unsafe {
                    emit_mask8(m as u8, start, dst, &mut n);
                    emit_mask8((m >> 8) as u8, start + 8, dst, &mut n);
                }
            }
            ptr = unsafe { ptr.add(16) };
            start += 16;
        }
        n + scalar_filter_cmp(&xs[chunks * 16..], start, op, bound, &mut out[n..])
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn filter_cmp_i32(xs: &[i32], base: u32, op: BinaryOp, bound: i32, out: &mut [u32]) -> usize {
        let chunks = xs.len() / 8;
        let mut ptr = xs.as_ptr();
        let dst = out.as_mut_ptr();
        let vb = _mm256_set1_epi32(bound);
        let mut n = 0usize;
        let mut start = base;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi32(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi32(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi32(vb, v),
                _ => unreachable!(),
            };
            let mut m = _mm256_movemask_ps(_mm256_castsi256_ps(cmp)) as u32;
            if invert { m = (!m) & 0xff; }
            unsafe { emit_mask8(m as u8, start, dst, &mut n); }
            ptr = unsafe { ptr.add(8) };
            start += 8;
        }
        n + scalar_filter_cmp(&xs[chunks * 8..], start, op, bound, &mut out[n..])
    }

    #[target_feature(enable = "avx2,popcnt")]
    pub(super) unsafe fn filter_cmp_i64(xs: &[i64], base: u32, op: BinaryOp, bound: i64, out: &mut [u32]) -> usize {
        let chunks = xs.len() / 4;
        let mut ptr = xs.as_ptr();
        let dst = out.as_mut_ptr();
        let vb = _mm256_set1_epi64x(bound);
        let mut n = 0usize;
        let mut start = base;
        let invert = matches!(op, BinaryOp::NotEq | BinaryOp::LtEq | BinaryOp::GtEq);
        for _ in 0..chunks {
            let v = unsafe { _mm256_loadu_si256(ptr.cast()) };
            let cmp = match op {
                BinaryOp::Eq | BinaryOp::NotEq => _mm256_cmpeq_epi64(v, vb),
                BinaryOp::Gt | BinaryOp::LtEq => _mm256_cmpgt_epi64(v, vb),
                BinaryOp::Lt | BinaryOp::GtEq => _mm256_cmpgt_epi64(vb, v),
                _ => unreachable!(),
            };
            let mut m = _mm256_movemask_pd(_mm256_castsi256_pd(cmp)) as u32;
            if invert { m = (!m) & 0xf; }
            unsafe { emit_mask4(m, start, dst, &mut n); }
            ptr = unsafe { ptr.add(4) };
            start += 4;
        }
        n + scalar_filter_cmp(&xs[chunks * 4..], start, op, bound, &mut out[n..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_runs_preserve_one_copy_across_lane_and_slice_boundaries() {
        let a: Vec<_> = (0..267u32).map(|i| i / 31).collect();
        for width in [1, 2, 7, 16, 31, 32, 33, 64, 257, 512] {
            let b: Vec<_> = (0..267u32).map(|i| u32::MAX - i / width).collect();
            for start in [0, 1, 7] {
                for len in 0..=257 {
                    let x = &a[start..start + len];
                    let y = &b[start..start + len];
                    let values: Vec<_> = x.iter().copied().zip(y.iter().copied()).collect();
                    let mut base = 0;
                    let want: Vec<_> = values.chunk_by(|a, b| a == b).map(|run| {
                        let start = base;
                        base += run.len();
                        (start, run.len())
                    }).collect();
                    let mut got = Vec::new();
                    pair_runs(x, y, |at, n| got.push((at, n)));
                    assert_eq!(got, want);
                    got.clear();
                    scan_pairs(x, y, |at, n| got.push((at, n)));
                    assert_eq!(got, want);
                }
            }
        }
    }

    const OPS: [BinaryOp; 6] = [
        BinaryOp::Eq, BinaryOp::NotEq, BinaryOp::Lt, BinaryOp::LtEq, BinaryOp::Gt, BinaryOp::GtEq,
    ];

    #[test]
    fn minmax_and_sum_match_scalar_across_lengths_and_extremes() {
        for len in [1usize, 3, 15, 16, 17, 31, 32, 33, 63, 64, 65, 257, 1024, 1027] {
            let u8s: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) % 256) as u8).collect();
            assert_eq!(minmax_u8(&u8s), scalar_minmax(&u8s));
            assert_eq!(sum_u8(&u8s), u8s.iter().map(|&v| i64::from(v)).sum::<i64>());

            let i16s: Vec<i16> = (0..len).map(|i| {
                if i == len / 2 { i16::MIN } else if i == len - 1 { i16::MAX } else { ((i * 197) as i16).wrapping_sub(12000) }
            }).collect();
            assert_eq!(minmax_i16(&i16s), scalar_minmax(&i16s));
            assert_eq!(sum_i16(&i16s), i16s.iter().map(|&v| i64::from(v)).sum::<i64>());

            let i32s: Vec<i32> = (0..len).map(|i| {
                if i == 0 { i32::MIN } else if i == len / 2 { i32::MAX } else { (i as i32).wrapping_mul(100_003) - 50_000_000 }
            }).collect();
            assert_eq!(minmax_i32(&i32s), scalar_minmax(&i32s));
            assert_eq!(sum_i32(&i32s), i32s.iter().map(|&v| i64::from(v)).sum::<i64>());

            let i64s: Vec<i64> = (0..len).map(|i| {
                if i == 0 { i64::MIN } else if i == len - 1 { i64::MAX } else { (i as i64).wrapping_mul(1_000_000_007) - 50_000_000_000 }
            }).collect();
            assert_eq!(minmax_i64(&i64s), scalar_minmax(&i64s));
        }
    }

    #[test]
    fn widening_sums_and_counts_cross_accumulator_boundaries() {
        for len in [0, 1, 15, 16, 63, 64, 127, 8191, 8192, 8193, 16_320, 16_321, 1_000_000, 2_097_137] {
            let bytes = vec![u8::MAX; len];
            assert_eq!(sum_u8(&bytes), 255 * len as i64);
            assert_eq!(count_cmp_u8(&bytes, BinaryOp::Eq, 255), len);
            assert_eq!(count_cmp_u8(&bytes, BinaryOp::NotEq, 255), 0);
            for v in [i16::MAX, i16::MIN] {
                let shorts = vec![v; len];
                assert_eq!(sum_i16(&shorts), i64::from(v) * len as i64);
                assert_eq!(count_cmp_i16(&shorts, BinaryOp::Eq, i64::from(v)), len);
            }
        }
        let extremes = [i64::MIN, -1, 0, 1, i64::MAX, 0xffff_ffff, -0x1_0000_0001];
        for len in [0, 1, 7, 15, 64, 65, 1023, 65_537, 1_000_000] {
            let input: Vec<_> = extremes.iter().copied().cycle().take(len).collect();
            assert_eq!(sum_i64(&input), input.iter().copied().map(i128::from).sum::<i128>());
        }
    }

    #[test]
    fn selection_preserves_unsigned_codes_all_masks_and_tail_guards() {
        for mask in 0..256 {
            let mut ids = [u32::MAX; 40];
            for (i, id) in ids.iter_mut().enumerate() {
                if mask & (1 << (i % 8)) != 0 { *id = 0x8000_0001; }
            }
            for neg in [false, true] {
                let input = &ids[1..38];
                let mut out = [12345u32; 41];
                let count = filter_cmp_u32_eq(input, 101, 0x8000_0001, neg, &mut out[2..39]);
                let expected: Vec<_> = input.iter().enumerate().filter_map(|(i, &v)| {
                    ((v == 0x8000_0001) != neg).then_some(101 + i as u32)
                }).collect();
                assert_eq!(&out[2..2 + count], expected);
                assert_eq!(&out[..2], &[12345; 2]);
                assert_eq!(&out[39..], &[12345; 2]);
            }
        }
    }

    #[test]
    fn count_and_filter_match_scalar_for_all_types_and_bounds() {
        for len in [1, 7, 15, 16, 31, 32, 33, 64, 65, 1024, 1031] {
            let mut out = vec![0u32; len];
            let mut want = vec![0u32; len];

            let u8s: Vec<u8> = (0..len).map(|i| ((i * 53) % 256) as u8).collect();
            for op in OPS {
                for b in [-1i64, 0, 1, 127, 128, 255, 256] {
                    let expected_c = u8s.iter().filter(|&&x| super::super::execute::compare_test(op, i64::from(x), b)).count();
                    assert_eq!(count_cmp_u8(&u8s, op, b), expected_c);
                    let n = filter_cmp_u8(&u8s, 100, op, b, &mut out);
                    let mut wn = 0;
                    for (i, &x) in u8s.iter().enumerate() {
                        if super::super::execute::compare_test(op, i64::from(x), b) {
                            want[wn] = 100 + i as u32;
                            wn += 1;
                        }
                    }
                    assert_eq!(&out[..n], &want[..wn]);
                }
            }

            let i16s: Vec<i16> = (0..len).map(|i| ((i * 331) as i16).wrapping_sub(16000)).collect();
            for op in OPS {
                for b in [i64::from(i16::MIN) - 1, i64::from(i16::MIN), -1, 0, 1000, i64::from(i16::MAX), i64::from(i16::MAX) + 1] {
                    let expected_c = i16s.iter().filter(|&&x| super::super::execute::compare_test(op, i64::from(x), b)).count();
                    assert_eq!(count_cmp_i16(&i16s, op, b), expected_c);
                    let n = filter_cmp_i16(&i16s, 200, op, b, &mut out);
                    let mut wn = 0;
                    for (i, &x) in i16s.iter().enumerate() {
                        if super::super::execute::compare_test(op, i64::from(x), b) {
                            want[wn] = 200 + i as u32;
                            wn += 1;
                        }
                    }
                    assert_eq!(&out[..n], &want[..wn]);
                }
            }

            let i32s: Vec<i32> = (0..len).map(|i| (i as i32).wrapping_mul(1_000_003) - 50_000_000).collect();
            for op in OPS {
                for b in [i64::from(i32::MIN) - 1, i64::from(i32::MIN), 0, i64::from(i32s[len / 2]), i64::from(i32::MAX), i64::from(i32::MAX) + 1] {
                    let expected_c = i32s.iter().filter(|&&x| super::super::execute::compare_test(op, i64::from(x), b)).count();
                    assert_eq!(count_cmp_i32(&i32s, op, b), expected_c);
                    let n = filter_cmp_i32(&i32s, 300, op, b, &mut out);
                    let mut wn = 0;
                    for (i, &x) in i32s.iter().enumerate() {
                        if super::super::execute::compare_test(op, i64::from(x), b) {
                            want[wn] = 300 + i as u32;
                            wn += 1;
                        }
                    }
                    assert_eq!(&out[..n], &want[..wn]);
                }
            }

            let i64s: Vec<i64> = (0..len).map(|i| (i as i64).wrapping_mul(1_000_000_007) - 5_000_000_000).collect();
            for op in OPS {
                for b in [i64::MIN, -1, 0, i64s[len / 2], i64::MAX] {
                    let expected_c = i64s.iter().filter(|&&x| super::super::execute::compare_test(op, x, b)).count();
                    assert_eq!(count_cmp_i64(&i64s, op, b), expected_c);
                    let n = filter_cmp_i64(&i64s, 400, op, b, &mut out);
                    let mut wn = 0;
                    for (i, &x) in i64s.iter().enumerate() {
                        if super::super::execute::compare_test(op, x, b) {
                            want[wn] = 400 + i as u32;
                            wn += 1;
                        }
                    }
                    assert_eq!(&out[..n], &want[..wn]);
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "filter output must hold every input row")]
    fn filter_rejects_a_short_output_before_dispatch() {
        filter_cmp_u8(&[9; 64], 0, BinaryOp::Eq, 9, &mut [0; 63]);
    }

    #[test]
    #[should_panic(expected = "bitsets must have equal lengths")]
    fn bitsets_reject_mismatched_word_counts_before_dispatch() {
        or_popcount_bitsets(&[vec![0; 8], vec![0; 7]]);
    }

    #[test]
    fn large_unions_count_each_word_once_with_uneven_tails() {
        for n in [7, 67, 193] {
            let words = 41_031;
            let mut expected = vec![0u64; words];
            let bits = (0..n).map(|p| {
                let mut page = vec![0u64; words];
                for j in (p..words).step_by(29) {
                    page[j] = 1u64 << ((j + 11 * p) % 64);
                    expected[j] |= page[j];
                }
                page
            }).collect::<Vec<_>>();
            let total: i64 = expected.iter().map(|v| i64::from(v.count_ones())).sum();
            assert_eq!(or_popcount_bitsets(&bits), total);
        }
    }

    #[test]
    fn or_popcount_matches_scalar() {
        for words in [0, 1, 3, 4, 5, 7, 8, 9, 31, 32, 33, 129] {
            let bits: Vec<Vec<u64>> = (0..4).map(|t| {
                (0..words).map(|w| (w as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (t as u64 * 0x5555_5555_5555_5555)).collect()
            }).collect();
            let expected: i64 = (0..words).map(|i| i64::from(bits.iter().fold(0u64, |a, b| a | b[i]).count_ones())).sum();
            assert_eq!(or_popcount_bitsets(&bits), expected);
        }
    }
}
