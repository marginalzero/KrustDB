//! AArch64 reductions and stable row selection.
use super::{BinaryOp, LANES, scalar_filter_cmp};
use std::arch::aarch64::*;

// Four independent chains hide addition latency. Each u16 lane sees
// at most 128 pairs of bytes. Each i32 lane sees 32768 signed pairs
// at most, whose minimum possible total is exactly i32::MIN.
macro_rules! sum {
    ($name:ident, $t:ty, $lanes:literal, $step:expr, $zero:ident, $load:ident, $add:ident, $reduce:ident) => {
        #[target_feature(enable = "neon")]
        pub(super) fn $name(xs: &[$t]) -> i64 {
            let mut total = 0i64;
            for page in xs.chunks($step) {
                let mut acc = [$zero(0); 4];
                let (blocks, tail) = page.as_chunks::<{4 * $lanes}>();
                for block in blocks {
                    for (i, part) in acc.iter_mut().enumerate() {
                        // SAFETY: the block holds four full vectors.
                        *part = $add(*part, unsafe { $load(block.as_ptr().add(i * $lanes)) });
                    }
                }
                for part in acc { total += $reduce(part) as i64; }
                total += tail.iter().map(|&x| i64::from(x)).sum::<i64>();
            }
            total
        }
    };
}

sum!(sum_u8, u8, 16, 8192, vdupq_n_u16, vld1q_u8, vpadalq_u8, vaddlvq_u16);
sum!(sum_i16, i16, 8, 1 << 20, vdupq_n_s32, vld1q_s16, vpadalq_s16, vaddlvq_s32);

macro_rules! minmax {
    ($name:ident, $t:ty, $lanes:literal, $dup:ident, $load:ident, $min:ident, $max:ident, $lo:ident, $hi:ident) => {
        #[target_feature(enable = "neon")]
        pub(super) fn $name(xs: &[$t]) -> ($t, $t) {
            let mut low = [$dup(<$t>::MAX); 4];
            let mut high = [$dup(<$t>::MIN); 4];
            let (blocks, tail) = xs.as_chunks::<{4 * $lanes}>();
            for block in blocks {
                for i in 0..4 {
                    // SAFETY: the block holds four full vectors.
                    let x = unsafe { $load(block.as_ptr().add(i * $lanes)) };
                    low[i] = $min(low[i], x);
                    high[i] = $max(high[i], x);
                }
            }
            let mut lo = $lo($min($min(low[0], low[1]), $min(low[2], low[3])));
            let mut hi = $hi($max($max(high[0], high[1]), $max(high[2], high[3])));
            for &v in tail { lo = lo.min(v); hi = hi.max(v); }
            (lo, hi)
        }
    };
}

minmax!(minmax_u8, u8, 16, vdupq_n_u8, vld1q_u8, vminq_u8, vmaxq_u8, vminvq_u8, vmaxvq_u8);
minmax!(minmax_i16, i16, 8, vdupq_n_s16, vld1q_s16, vminq_s16, vmaxq_s16, vminvq_s16, vmaxvq_s16);
minmax!(minmax_i32, i32, 4, vdupq_n_s32, vld1q_s32, vminq_s32, vmaxq_s32, vminvq_s32, vmaxvq_s32);

#[target_feature(enable = "neon")]
pub(super) fn minmax_i64(xs: &[i64]) -> (i64, i64) {
    let mut low = [vdupq_n_s64(i64::MAX); 4];
    let mut high = [vdupq_n_s64(i64::MIN); 4];
    let (blocks, tail) = xs.as_chunks::<8>();
    for block in blocks {
        for i in 0..4 {
            // SAFETY: four pairs in an eight-element block.
            let x = unsafe { vld1q_s64(block.as_ptr().add(2 * i)) };
            low[i] = vbslq_s64(vcltq_s64(x, low[i]), x, low[i]);
            high[i] = vbslq_s64(vcgtq_s64(x, high[i]), x, high[i]);
        }
    }
    let mut lo = i64::MAX;
    let mut hi = i64::MIN;
    for i in 0..4 {
        lo = lo.min(vgetq_lane_s64::<0>(low[i])).min(vgetq_lane_s64::<1>(low[i]));
        hi = hi.max(vgetq_lane_s64::<0>(high[i])).max(vgetq_lane_s64::<1>(high[i]));
    }
    for &v in tail { lo = lo.min(v); hi = hi.max(v); }
    (lo, hi)
}

// A true comparison produces all ones. Subtract to increment one
// lane and reduce before any u8 or u16 counter could wrap.
macro_rules! count {
    ($name:ident, $t:ty, $lanes:literal, $step:expr, $load:ident, $dup:ident, $eq:ident, $lt:ident, $le:ident,
        $zero:ident, $sub:ident, $reduce:ident) => {
        #[target_feature(enable = "neon")]
        pub(super) fn $name(xs: &[$t], op: BinaryOp, v: $t) -> usize {
            let bound = $dup(v);
            let mut n = 0usize;
            for page in xs.chunks($step) {
                let (blocks, tail) = page.as_chunks::<{4 * $lanes}>();
                let mut acc = [$zero(0); 4];
                for block in blocks {
                    for (i, part) in acc.iter_mut().enumerate() {
                        // SAFETY: the block holds four full vectors.
                        let x = unsafe { $load(block.as_ptr().add(i * $lanes)) };
                        let flags = match op {
                            BinaryOp::Eq | BinaryOp::NotEq => $eq(x, bound),
                            BinaryOp::Lt => $lt(x, bound),
                            BinaryOp::LtEq => $le(x, bound),
                            BinaryOp::Gt => $lt(bound, x),
                            BinaryOp::GtEq => $le(bound, x),
                            _ => unreachable!(),
                        };
                        *part = $sub(*part, flags);
                    }
                }
                for c in acc { n += $reduce(c) as usize; }
                let cmp = if op == BinaryOp::NotEq { BinaryOp::Eq } else { op };
                n += super::scalar_count_cmp(tail, cmp, v);
            }
            if op == BinaryOp::NotEq { xs.len() - n } else { n }
        }
    };
}

count!(count_cmp_u8, u8, 16, 255 * 64, vld1q_u8, vdupq_n_u8, vceqq_u8, vcltq_u8, vcleq_u8,
    vdupq_n_u8, vsubq_u8, vaddlvq_u8);
count!(count_cmp_i16, i16, 8, 65535 * 32, vld1q_s16, vdupq_n_s16, vceqq_s16, vcltq_s16, vcleq_s16,
    vdupq_n_u16, vsubq_u16, vaddlvq_u16);

// SAFETY: requires NEON and at least eight writable elements at out + n.
#[inline(always)]
unsafe fn emit(mask: u8, start: u32, out: *mut u32, n: &mut usize) {
    // SAFETY: the table row has eight bytes. The caller reserves
    // one output per input and only calls this on complete blocks.
    unsafe {
        let lanes = vmovl_u8(vld1_u8(LANES[mask as usize].as_ptr()));
        let base = vdupq_n_u32(start);
        vst1q_u32(out.add(*n), vaddq_u32(base, vmovl_u16(vget_low_u16(lanes))));
        vst1q_u32(out.add(*n + 4), vaddq_u32(base, vmovl_high_u16(lanes)));
    }
    *n += mask.count_ones() as usize;
}

#[target_feature(enable = "neon")]
#[inline]
fn filter<T: Copy + Ord>(
    xs: &[T], base: u32, op: BinaryOp, v: T, out: &mut [u32], compare: impl Fn(&[T; 16]) -> uint8x16_t,
) -> usize {
    assert!(out.len() >= xs.len());
    let (chunks, tail) = xs.as_chunks::<16>();
    let weights = [1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128];
    // SAFETY: the constant contains 16 bytes.
    let weights = unsafe { vld1q_u8(weights.as_ptr()) };
    let mut n = 0;
    let mut start = base;
    for chunk in chunks {
        let hits = vandq_u8(compare(chunk), weights);
        let lo = vaddv_u8(vget_low_u8(hits));
        let hi = vaddv_u8(vget_high_u8(hits));
        // SAFETY: at most 16 outputs per chunk. The next write
        // starts no later than the corresponding input position.
        unsafe {
            emit(lo, start, out.as_mut_ptr(), &mut n);
            emit(hi, start + 8, out.as_mut_ptr(), &mut n);
        }
        start += 16;
    }
    n + scalar_filter_cmp(tail, start, op, v, &mut out[n..])
}

macro_rules! filter_type {
    ($name:ident, $t:ty, $load:ident, $dup:ident, $eq:ident, $lt:ident, $le:ident, $pack:ident) => {
        #[target_feature(enable = "neon")]
        pub(super) fn $name(xs: &[$t], base: u32, op: BinaryOp, v: $t, out: &mut [u32]) -> usize {
            let bound = $dup(v);
            filter(xs, base, op, v, out, |chunk| {
                let cmp = |i: usize| {
                    // SAFETY: the packer below issues only whole
                    // vector loads within this 16-element chunk.
                    let x = unsafe { $load(chunk[i..i + 16 / size_of::<$t>()].as_ptr()) };
                    match op {
                        BinaryOp::Eq | BinaryOp::NotEq => $eq(x, bound),
                        BinaryOp::Lt => $lt(x, bound),
                        BinaryOp::LtEq => $le(x, bound),
                        BinaryOp::Gt => $lt(bound, x),
                        BinaryOp::GtEq => $le(bound, x),
                        _ => unreachable!(),
                    }
                };
                let flags = $pack(cmp);
                if op == BinaryOp::NotEq { vmvnq_u8(flags) } else { flags }
            })
        }
    };
}

#[target_feature(enable = "neon")]
#[inline]
fn bytes(f: impl Fn(usize) -> uint8x16_t) -> uint8x16_t { f(0) }

#[target_feature(enable = "neon")]
#[inline]
fn shorts(f: impl Fn(usize) -> uint16x8_t) -> uint8x16_t {
    vmovn_high_u16(vmovn_u16(f(0)), f(8))
}

#[target_feature(enable = "neon")]
#[inline]
fn ints(f: impl Fn(usize) -> uint32x4_t) -> uint8x16_t {
    shorts(|i| vmovn_high_u32(vmovn_u32(f(i)), f(i + 4)))
}

#[target_feature(enable = "neon")]
#[inline]
fn longs(f: impl Fn(usize) -> uint64x2_t) -> uint8x16_t {
    ints(|i| vmovn_high_u64(vmovn_u64(f(i)), f(i + 2)))
}

filter_type!(filter_cmp_u8, u8, vld1q_u8, vdupq_n_u8, vceqq_u8, vcltq_u8, vcleq_u8, bytes);
filter_type!(filter_cmp_i16, i16, vld1q_s16, vdupq_n_s16, vceqq_s16, vcltq_s16, vcleq_s16, shorts);
filter_type!(filter_cmp_i32, i32, vld1q_s32, vdupq_n_s32, vceqq_s32, vcltq_s32, vcleq_s32, ints);
filter_type!(filter_cmp_u32, u32, vld1q_u32, vdupq_n_u32, vceqq_u32, vcltq_u32, vcleq_u32, ints);
filter_type!(filter_cmp_i64, i64, vld1q_s64, vdupq_n_s64, vceqq_s64, vcltq_s64, vcleq_s64, longs);
