//! Zero-allocation, branchless SIMD, multi-core fused filter + expression +
//! ungrouped aggregate executor for pure in-memory qSQL queries.
use super::{Database, QueryPlan, Session, apply_sort_and_limit, mentions_column, rekey_table, table_error};
use crate::{
    Builtin, Column, Table, Value,
    error::QError,
    items::Attr,
    ops::{
        agg::{FloatSums, VarState},
        num, reduce,
    },
    parse::{self, Expr, Node, QueryVerb},
    pool,
    sym::Sym,
};
use std::{
    collections::BTreeSet,
    ops::Range,
};

#[derive(Clone, Copy)]
pub(in crate::eval) enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn from_builtin(b: Builtin) -> Option<Self> {
        Some(match b {
            Builtin::Equal => Self::Eq,
            Builtin::NotEqual => Self::Ne,
            Builtin::Less => Self::Lt,
            Builtin::LessEqual => Self::Le,
            Builtin::Greater => Self::Gt,
            Builtin::GreaterEqual => Self::Ge,
            _ => return None,
        })
    }

    fn flip(self) -> Self {
        match self {
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
        }
    }

    #[inline(always)]
    fn eval_i64(self, a: i64, b: i64) -> bool {
        match self {
            Self::Eq => a == b,
            Self::Ne => a != b,
            Self::Lt => a < b,
            Self::Le => a <= b,
            Self::Gt => a > b,
            Self::Ge => a >= b,
        }
    }

    #[inline(always)]
    fn eval_i32(self, a: i32, b: i32) -> bool {
        match self {
            Self::Eq => a == b,
            Self::Ne => a != b,
            Self::Lt => a < b,
            Self::Le => a <= b,
            Self::Gt => a > b,
            Self::Ge => a >= b,
        }
    }

    #[inline(always)]
    fn eval_float(self, a: f64, b: f64) -> bool {
        // Share null ordering and relative tolerance with ordinary comparisons.
        let order = num::float_order(a, b);
        match self {
            Self::Lt => order.is_lt(),
            Self::Le => order.is_le(),
            Self::Gt => order.is_gt(),
            Self::Ge => order.is_ge(),
            Self::Eq => order.is_eq(),
            Self::Ne => order.is_ne(),
        }
    }
}

pub(in crate::eval) enum Pred<'a> {
    Never,
    Always,
    SymEq(&'a crate::Items<Sym>, u32, Attr),
    SymNe(&'a [Sym], u32),
    EnumEmpty(&'a [i32], u32, u32, bool),
    Long(&'a crate::Items<i64>, CmpOp, i64, Attr),
    Int(&'a [i32], CmpOp, i32, Attr),
    Float(&'a [f64], CmpOp, f64),
    LongWithin(&'a [i64], i64, i64, Attr),
    IntWithin(&'a [i32], i32, i32, Attr),
    IntIn(&'a [i32], [i32; 8], u8),
    LongIn(&'a [i64], [i64; 8], u8),
}

impl Pred<'_> {
    #[inline(always)]
    pub(in crate::eval) fn test(&self, row: usize) -> bool {
        match *self {
            Self::Never => false,
            Self::Always => true,
            Self::SymEq(xs, target, _) => xs[row].raw_id() == target,
            Self::SymNe(xs, target) => xs[row].raw_id() != target,
            Self::EnumEmpty(ords, dom_len, empty_ord, is_ne) => {
                let u = ords[row] as u32;
                let is_empty = u >= dom_len || u == empty_ord;
                is_empty ^ is_ne
            }
            Self::Long(xs, op, bound, _) => op.eval_i64(xs[row], bound),
            Self::Int(xs, op, bound, _) => op.eval_i32(xs[row], bound),
            Self::Float(xs, op, bound) => op.eval_float(xs[row], bound),
            Self::LongWithin(xs, lo, hi, _) => xs[row] >= lo && xs[row] <= hi,
            Self::IntWithin(xs, lo, hi, _) => xs[row] >= lo && xs[row] <= hi,
            Self::IntIn(xs, vals, len) => vals[..usize::from(len)].contains(&xs[row]),
            Self::LongIn(xs, vals, len) => vals[..usize::from(len)].contains(&xs[row]),
        }
    }

    /// Estimated evaluation priority (lower runs first to short-circuit cheaper
    /// and more selective predicates before wider scans).
    #[inline]
    fn selectivity_rank(&self) -> u8 {
        match *self {
            Self::Never => 0,
            Self::Long(_, CmpOp::Eq, _, _)
            | Self::Int(_, CmpOp::Eq, _, _)
            | Self::SymEq(..) => 1,
            Self::IntIn(..) | Self::LongIn(..) => 2,
            Self::LongWithin(..) | Self::IntWithin(..) => 3,
            Self::Long(_, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, _, _)
            | Self::Int(_, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, _, _) => 4,
            Self::EnumEmpty(_, _, _, false) => 4,
            Self::EnumEmpty(_, _, _, true)
            | Self::SymNe(..)
            | Self::Long(_, CmpOp::Ne, _, _)
            | Self::Int(_, CmpOp::Ne, _, _) => 5,
            Self::Float(..) => 6,
            Self::Always => 7,
        }
    }

    /// Narrow `range` using O(log N) binary search when the predicate column is `s#`.
    /// Returns `true` if the predicate is completely satisfied on the narrowed range.
    pub(in crate::eval) fn narrow_sorted(&self, range: &mut Range<usize>) -> bool {
        match *self {
            Self::Never => {
                range.start = 0;
                range.end = 0;
                true
            }
            Self::Always => true,
            Self::Long(xs, op, bound, Attr::Sorted) => {
                let s = &xs[range.clone()];
                match op {
                    CmpOp::Eq => {
                        let lo = s.partition_point(|&v| v < bound);
                        let hi = s.partition_point(|&v| v <= bound);
                        range.end = range.start + hi;
                        range.start += lo;
                        true
                    }
                    CmpOp::Lt => {
                        range.end = range.start + s.partition_point(|&v| v < bound);
                        true
                    }
                    CmpOp::Le => {
                        range.end = range.start + s.partition_point(|&v| v <= bound);
                        true
                    }
                    CmpOp::Gt => {
                        range.start += s.partition_point(|&v| v <= bound);
                        true
                    }
                    CmpOp::Ge => {
                        range.start += s.partition_point(|&v| v < bound);
                        true
                    }
                    CmpOp::Ne => false,
                }
            }
            Self::Int(xs, op, bound, Attr::Sorted) => {
                let s = &xs[range.clone()];
                match op {
                    CmpOp::Eq => {
                        let lo = s.partition_point(|&v| v < bound);
                        let hi = s.partition_point(|&v| v <= bound);
                        range.end = range.start + hi;
                        range.start += lo;
                        true
                    }
                    CmpOp::Lt => {
                        range.end = range.start + s.partition_point(|&v| v < bound);
                        true
                    }
                    CmpOp::Le => {
                        range.end = range.start + s.partition_point(|&v| v <= bound);
                        true
                    }
                    CmpOp::Gt => {
                        range.start += s.partition_point(|&v| v <= bound);
                        true
                    }
                    CmpOp::Ge => {
                        range.start += s.partition_point(|&v| v < bound);
                        true
                    }
                    CmpOp::Ne => false,
                }
            }
            Self::SymEq(xs, target, Attr::Sorted) => {
                let target_sym = Sym::from_raw(target);
                let s = &xs[range.clone()];
                let lo = s.partition_point(|&v| v < target_sym);
                let hi = s.partition_point(|&v| v <= target_sym);
                range.end = range.start + hi;
                range.start += lo;
                true
            }
            Self::LongWithin(xs, lo_b, hi_b, Attr::Sorted) => {
                let s = &xs[range.clone()];
                let lo = s.partition_point(|&v| v < lo_b);
                let hi = s.partition_point(|&v| v <= hi_b);
                if lo > hi {
                    range.start = 0;
                    range.end = 0;
                } else {
                    range.end = range.start + hi;
                    range.start += lo;
                }
                true
            }
            Self::IntWithin(xs, lo_b, hi_b, Attr::Sorted) => {
                let s = &xs[range.clone()];
                let lo = s.partition_point(|&v| v < lo_b);
                let hi = s.partition_point(|&v| v <= hi_b);
                if lo > hi {
                    range.start = 0;
                    range.end = 0;
                } else {
                    range.end = range.start + hi;
                    range.start += lo;
                }
                true
            }
            _ => false,
        }
    }
}

pub(in crate::eval) enum AggSpec<'a> {
    Count,
    SumLong(&'a crate::Items<i64>),
    SumLongOffset(&'a crate::Items<i64>, i64),
    SumInt(&'a [i32]),
    SumFloat(&'a [f64]),
    AvgFloat(&'a [f64]),
    AvgLong(&'a [i64]),
    MinLong(&'a [i64]),
    MaxLong(&'a [i64]),
    MinFloat(&'a [f64]),
    MaxFloat(&'a [f64]),
    SumMulFloatLong(&'a [f64], &'a [i64], bool),
    SumMulFloatFloat(&'a [f64], &'a [f64], bool),
    SumMulLongLong(&'a crate::Items<i64>, &'a crate::Items<i64>),
    WavgLongFloat(&'a [i64], &'a [f64]),
    VarFloat(&'a [f64], bool, bool),
    VarLong(&'a [i64], bool, bool),
    LastLong(&'a [i64]),
    FirstLong(&'a [i64]),
}

#[derive(Clone)]
pub(in crate::eval) enum Partial {
    Count(i64),
    SumLong(i64),
    SumInt(i64),
    SumFloat(FloatSums),
    Avg(FloatSums),
    MinLong(Option<i64>),
    MaxLong(Option<i64>),
    MinFloat(Option<f64>),
    MaxFloat(Option<f64>),
    Wavg(FloatSums<2>),
    Var(VarState, bool, bool),
    FirstLong(Option<i64>),
    LastLong(Option<i64>),
}

impl Partial {
    pub(in crate::eval) fn empty(spec: &AggSpec<'_>) -> Self {
        match spec {
            AggSpec::Count => Self::Count(0),
            AggSpec::SumLong(_) | AggSpec::SumLongOffset(..) | AggSpec::SumMulLongLong(..) => {
                Self::SumLong(0)
            }
            AggSpec::SumInt(_) => Self::SumInt(0),
            AggSpec::SumFloat(_) | AggSpec::SumMulFloatLong(..) | AggSpec::SumMulFloatFloat(..) => {
                Self::SumFloat(FloatSums::default())
            }
            AggSpec::AvgFloat(_) | AggSpec::AvgLong(_) => Self::Avg(FloatSums::default()),
            AggSpec::MinLong(_) => Self::MinLong(None),
            AggSpec::MaxLong(_) => Self::MaxLong(None),
            AggSpec::MinFloat(_) => Self::MinFloat(None),
            AggSpec::MaxFloat(_) => Self::MaxFloat(None),
            AggSpec::WavgLongFloat(..) => Self::Wavg(FloatSums::default()),
            AggSpec::VarFloat(_, sample, sqrt) | AggSpec::VarLong(_, sample, sqrt) => {
                Self::Var(VarState::default(), *sample, *sqrt)
            }
            AggSpec::FirstLong(_) => Self::FirstLong(None),
            AggSpec::LastLong(_) => Self::LastLong(None),
        }
    }

    #[inline(always)]
    pub(in crate::eval) fn push(&mut self, spec: &AggSpec<'_>, row: usize) {
        match (self, spec) {
            (Self::Count(n), AggSpec::Count) => *n += 1,
            (Self::SumLong(t), AggSpec::SumLong(xs)) => {
                let v = xs[row];
                if v != i64::MIN {
                    *t = t.wrapping_add(v);
                }
            }
            (Self::SumLong(t), AggSpec::SumLongOffset(xs, k)) => {
                let v = xs[row];
                if v != i64::MIN {
                    let s = v.wrapping_add(*k);
                    if s != i64::MIN {
                        *t = t.wrapping_add(s);
                    }
                }
            }
            (Self::SumInt(t), AggSpec::SumInt(xs)) => {
                let v = xs[row];
                if v != i32::MIN {
                    *t = t.wrapping_add(i64::from(v));
                }
            }
            (Self::SumFloat(s), AggSpec::SumFloat(xs)) | (Self::Avg(s), AggSpec::AvgFloat(xs)) => {
                let f = xs[row];
                if !f.is_nan() {
                    s.push([f]);
                }
            }
            (Self::Avg(s), AggSpec::AvgLong(xs)) => {
                let f = num::as_float(xs[row], i64::MIN, i64::MAX);
                if !f.is_nan() {
                    s.push([f]);
                }
            }
            (Self::MinLong(b), AggSpec::MinLong(xs)) => {
                let v = xs[row];
                if v != i64::MIN {
                    *b = Some(b.map_or(v, |cur| cur.min(v)));
                }
            }
            (Self::MaxLong(b), AggSpec::MaxLong(xs)) => {
                let v = xs[row];
                if v != i64::MIN {
                    *b = Some(b.map_or(v, |cur| cur.max(v)));
                }
            }
            (Self::MinFloat(b), AggSpec::MinFloat(xs)) => {
                let f = xs[row];
                if !f.is_nan() && b.is_none_or(|cur| f < cur) {
                    *b = Some(f);
                }
            }
            (Self::MaxFloat(b), AggSpec::MaxFloat(xs)) => {
                let f = xs[row];
                if !f.is_nan() && b.is_none_or(|cur| f > cur) {
                    *b = Some(f);
                }
            }
            (Self::SumFloat(s), AggSpec::SumMulFloatLong(fs, ls, skip_nan)) => {
                let f = fs[row];
                let l = num::as_float(ls[row], i64::MIN, i64::MAX);
                if !f.is_nan() && !l.is_nan() {
                    let p = f * l;
                    if !(*skip_nan && p.is_nan()) {
                        s.push([p]);
                    }
                }
            }
            (Self::SumFloat(s), AggSpec::SumMulFloatFloat(a, b, skip_nan)) => {
                let x = a[row];
                let y = b[row];
                if !x.is_nan() && !y.is_nan() {
                    let p = x * y;
                    if !(*skip_nan && p.is_nan()) {
                        s.push([p]);
                    }
                }
            }
            (Self::SumLong(t), AggSpec::SumMulLongLong(a, b)) => {
                let x = a[row];
                let y = b[row];
                if x != i64::MIN && y != i64::MIN {
                    let p = x.wrapping_mul(y);
                    if p != i64::MIN {
                        *t = t.wrapping_add(p);
                    }
                }
            }
            (Self::Wavg(s), AggSpec::WavgLongFloat(ws, vs)) => {
                let w = num::as_float(ws[row], i64::MIN, i64::MAX);
                let v = vs[row];
                if !w.is_nan() && !v.is_nan() {
                    s.push([w * v, w]);
                }
            }
            (Self::Var(v, ..), AggSpec::VarFloat(xs, ..)) => v.push(xs[row]),
            (Self::Var(v, ..), AggSpec::VarLong(xs, ..)) => {
                v.push(num::as_float(xs[row], i64::MIN, i64::MAX));
            }
            (Self::FirstLong(b), AggSpec::FirstLong(xs)) => {
                if b.is_none() {
                    *b = Some(xs[row]);
                }
            }
            (Self::LastLong(b), AggSpec::LastLong(xs)) => {
                *b = Some(xs[row]);
            }
            _ => unreachable!(),
        }
    }

    pub(in crate::eval) fn combine(&mut self, other: Self) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => *a += b,
            (Self::SumLong(a), Self::SumLong(b)) | (Self::SumInt(a), Self::SumInt(b)) => {
                *a = a.wrapping_add(b)
            }
            (Self::SumFloat(a), Self::SumFloat(b)) | (Self::Avg(a), Self::Avg(b)) => a.combine(b),
            (Self::Wavg(a), Self::Wavg(b)) => a.combine(b),
            (Self::Var(a, ..), Self::Var(b, ..)) => a.combine(b),
            (Self::MinLong(a), Self::MinLong(b)) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (x, None) | (None, x) => x,
                };
            }
            (Self::MaxLong(a), Self::MaxLong(b)) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (x, None) | (None, x) => x,
                };
            }
            (Self::MinFloat(a), Self::MinFloat(b)) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(if y < x { y } else { x }),
                    (x, None) | (None, x) => x,
                };
            }
            (Self::MaxFloat(a), Self::MaxFloat(b)) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(if y > x { y } else { x }),
                    (x, None) | (None, x) => x,
                };
            }
            (Self::FirstLong(a), Self::FirstLong(b)) => {
                if a.is_none() {
                    *a = b;
                }
            }
            (Self::LastLong(a), Self::LastLong(b)) => {
                if b.is_some() {
                    *a = b;
                }
            }
            _ => unreachable!(),
        }
    }

    pub(in crate::eval) fn finish(self) -> Value {
        match self {
            Self::Count(n) | Self::SumLong(n) => Value::Long(n),
            Self::SumInt(n) => num::atom_i(6, n),
            Self::SumFloat(s) => Value::Float(num::canonical(s.finish().0)),
            Self::Avg(s) => {
                let (total, n) = s.finish();
                Value::Float(if n == 0 { f64::NAN } else { num::canonical(total / n as f64) })
            }
            Self::MinLong(v) => Value::Long(v.unwrap_or(i64::MAX)),
            Self::MaxLong(v) => Value::Long(v.unwrap_or(i64::MIN + 1)),
            Self::MinFloat(v) => Value::Float(num::canonical(v.unwrap_or(f64::INFINITY))),
            Self::MaxFloat(v) => Value::Float(num::canonical(v.unwrap_or(f64::NEG_INFINITY))),
            Self::Wavg(s) => {
                let ([total, weight], _) = s.totals();
                Value::Float(num::canonical(total / weight))
            }
            Self::Var(v, sample, sqrt) => Value::Float(v.finish(sample, sqrt)),
            Self::FirstLong(v) | Self::LastLong(v) => Value::Long(v.unwrap_or(i64::MIN)),
        }
    }
}

/// Fast path for `sum(qty)` where `sym == target`: uses 16-row (1 cache line)
/// SIMD block skipping + bitmask extraction so non-matching rows never fault
/// `qty` cache lines and matching rows have zero branch mispredictions.
fn sym_eq_sum_long_chunk(syms: &[Sym], qtys: &[i64], target: u32) -> (i64, bool) {
    let mut total = 0i64;
    let mut matched = false;
    let (s_blocks, s_tail) = syms.as_chunks::<16>();
    let (q_blocks, q_tail) = qtys.as_chunks::<16>();
    for (sb, qb) in s_blocks.iter().zip(q_blocks) {
        // Pure SIMD OR-reduction over one 64-byte cache line (16 Sym u32s).
        let mut any = 0u32;
        for &s in sb {
            any |= u32::from(s.raw_id() == target);
        }
        if any == 0 {
            continue;
        }
        matched = true;
        // Build 16-bit match mask branchlessly and only load matching `qty` elements.
        let mut mask = 0u32;
        for (i, &s) in sb.iter().enumerate() {
            mask |= u32::from(s.raw_id() == target) << i;
        }
        while mask != 0 {
            let k = mask.trailing_zeros() as usize;
            let v = qb[k];
            if v != i64::MIN {
                total = total.wrapping_add(v);
            }
            mask &= mask - 1;
        }
    }
    for (&s, &q) in s_tail.iter().zip(q_tail) {
        if s.raw_id() == target {
            matched = true;
            if q != i64::MIN {
                total = total.wrapping_add(q);
            }
        }
    }
    (total, matched)
}

/// Fast path for `sum(qty)` where `int_or_enum_ord == target`: identical 16-row
/// (1 cache line) SIMD block skipping + bitmask extraction on `&[i32]`.
fn int_eq_sum_long_chunk(vals: &[i32], qtys: &[i64], target: i32) -> (i64, bool) {
    let mut total = 0i64;
    let mut matched = false;
    let (v_blocks, v_tail) = vals.as_chunks::<16>();
    let (q_blocks, q_tail) = qtys.as_chunks::<16>();
    for (vb, qb) in v_blocks.iter().zip(q_blocks) {
        let mut any = 0u32;
        for &v in vb {
            any |= u32::from(v == target);
        }
        if any == 0 {
            continue;
        }
        matched = true;
        let mut mask = 0u32;
        for (i, &v) in vb.iter().enumerate() {
            mask |= u32::from(v == target) << i;
        }
        while mask != 0 {
            let k = mask.trailing_zeros() as usize;
            let q = qb[k];
            if q != i64::MIN {
                total = total.wrapping_add(q);
            }
            mask &= mask - 1;
        }
    }
    for (&v, &q) in v_tail.iter().zip(q_tail) {
        if v == target {
            matched = true;
            if q != i64::MIN {
                total = total.wrapping_add(q);
            }
        }
    }
    (total, matched)
}

/// Branchless SIMD filtered `sum(values)` where `predicate <op> bound`.
fn long_cmp_sum_long_chunk(preds: &[i64], values: &[i64], op: CmpOp, bound: i64) -> (i64, bool) {
    macro_rules! run {
        ($cmp:expr) => {{
            let mut acc = [0i64; 8];
            let mut any = 0u64;
            let (p_chunks, p_tail) = preds.as_chunks::<8>();
            let (v_chunks, v_tail) = values.as_chunks::<8>();
            for (pc, vc) in p_chunks.iter().zip(v_chunks) {
                for i in 0..8 {
                    let hit = $cmp(pc[i], bound);
                    any |= u64::from(hit);
                    let v = vc[i];
                    let keep = hit & (v != i64::MIN);
                    acc[i] = acc[i].wrapping_add(if keep { v } else { 0 });
                }
            }
            let mut total = acc.into_iter().fold(0i64, i64::wrapping_add);
            for (&p, &v) in p_tail.iter().zip(v_tail) {
                if $cmp(p, bound) {
                    any = 1;
                    if v != i64::MIN {
                        total = total.wrapping_add(v);
                    }
                }
            }
            (total, any != 0)
        }};
    }
    match op {
        CmpOp::Eq => run!(|a, b| a == b),
        CmpOp::Ne => run!(|a, b| a != b),
        CmpOp::Lt => run!(|a, b| a < b),
        CmpOp::Le => run!(|a, b| a <= b),
        CmpOp::Gt => run!(|a, b| a > b),
        CmpOp::Ge => run!(|a, b| a >= b),
    }
}

fn eval_unfiltered_partial(spec: &AggSpec<'_>, range: Range<usize>, threads: usize) -> Partial {
    let len = range.len();
    match *spec {
        AggSpec::Count => Partial::Count(len as i64),
        AggSpec::SumLong(xs) if len == xs.len() => Partial::SumLong(reduce::sum_long_column(xs, threads)),
        AggSpec::SumLong(xs) => Partial::SumLong(reduce::sum_long_parallel(&xs[range], threads)),
        AggSpec::SumFloat(xs) => Partial::SumFloat(reduce::sum_float_ordered(&xs[range])),
        AggSpec::AvgFloat(xs) => Partial::Avg(reduce::sum_float_ordered(&xs[range])),
        AggSpec::SumMulFloatLong(fs, ls, skip_nan) => {
            Partial::SumFloat(reduce::sum_mul_float_long(&fs[range.clone()], &ls[range], skip_nan, threads))
        }
        AggSpec::SumMulFloatFloat(a, b, skip_nan) => {
            Partial::SumFloat(reduce::sum_mul_float_float(&a[range.clone()], &b[range], skip_nan, threads))
        }
        AggSpec::SumMulLongLong(a, b) => {
            let total = if len == a.len() && len == b.len() {
                match (a.narrow_scan(threads), b.narrow_scan(threads)) {
                    (Some(x), Some(y)) => reduce::packed_product(x, y, threads),
                    (Some(x), None) => match b.narrow_words(threads) {
                        Some(y) => reduce::packed_product(x, y, threads),
                        None => reduce::sum_mul_long_long(x, b, threads),
                    },
                    (None, Some(y)) => match a.narrow_words(threads) {
                        Some(x) => reduce::packed_product(y, x, threads),
                        None => reduce::sum_mul_long_long(y, a, threads),
                    },
                    _ => reduce::sum_mul_long_long(&a[..], b, threads),
                }
            } else {
                reduce::sum_mul_long_long(&a[range.clone()], &b[range], threads)
            };
            Partial::SumLong(total)
        }
        AggSpec::WavgLongFloat(ws, vs) => {
            Partial::Wavg(reduce::wavg_long_float(&ws[range.clone()], &vs[range], threads))
        }
        AggSpec::VarFloat(xs, sample, sqrt) => Partial::Var(
            crate::ops::agg::VarState::from_float_slice_parallel(&xs[range], threads),
            sample,
            sqrt,
        ),
        AggSpec::VarLong(xs, sample, sqrt) => Partial::Var(
            crate::ops::agg::VarState::from_long_slice_parallel(&xs[range], threads),
            sample,
            sqrt,
        ),
        AggSpec::FirstLong(xs) => Partial::FirstLong((len > 0).then(|| xs[range.start])),
        AggSpec::LastLong(xs) => Partial::LastLong((len > 0).then(|| xs[range.end - 1])),
        _ => {
            let parts = pool::map_chunks(len, 8, 65_536, threads, |r| {
                let mut p = Partial::empty(spec);
                let base = range.start;
                for i in r {
                    p.push(spec, base + i);
                }
                p
            });
            let mut iter = parts.into_iter();
            let mut acc = iter.next().unwrap_or_else(|| Partial::empty(spec));
            for p in iter {
                acc.combine(p);
            }
            acc
        }
    }
}

/// A range expressed with two comparisons is equivalent to an inclusive
/// interval only if both comparisons read the exact same column.
fn long_interval<'a>(preds: &[Pred<'a>]) -> Option<(&'a [i64], i64, i64)> {
    let (xs, lower, upper) = match preds {
        [Pred::LongWithin(xs, lo, hi, _)] => return Some((xs, *lo, *hi)),
        [Pred::Long(xs, a, x, _), Pred::Long(ys, b, y, _)] if std::ptr::eq(*xs, *ys) => {
            if matches!(a, CmpOp::Gt | CmpOp::Ge) {
                (*xs, (a, x), (b, y))
            } else {
                (*xs, (b, y), (a, x))
            }
        }
        _ => return None,
    };
    let lo = match lower {
        (CmpOp::Gt, n) => n.checked_add(1)?,
        (CmpOp::Ge, n) => *n,
        _ => return None,
    };
    let hi = match upper {
        (CmpOp::Lt, n) => n.checked_sub(1)?,
        (CmpOp::Le, n) => *n,
        _ => return None,
    };
    Some((xs, lo, hi))
}

type LongSumStats = (i64, i64, i64, i64);

/// Compute `(wrapping_sum, non_null_count, min_non_null, max_non_null)` of a
/// slice of `i64` in one parallel SIMD-friendly pass. Shared across multiple
/// `sum(col + k)` projections on the same column (e.g. ClickBench Q30).
fn long_sum_count_bounds(xs: &[i64], threads: usize) -> LongSumStats {
    let parts = pool::map_chunks(xs.len(), 64, 65_536, threads, |r| {
        let mut sum = 0i64;
        let mut cnt = 0i64;
        let mut lo = i64::MAX;
        let mut hi = i64::MIN + 1;
        for &v in &xs[r] {
            if v != i64::MIN {
                sum = sum.wrapping_add(v);
                cnt += 1;
                if v < lo {
                    lo = v;
                }
                if v > hi {
                    hi = v;
                }
            }
        }
        (sum, cnt, lo, hi)
    });
    parts.into_iter().fold(
        (0i64, 0i64, i64::MAX, i64::MIN + 1),
        |(s0, c0, l0, h0), (s1, c1, l1, h1)| (s0.wrapping_add(s1), c0 + c1, l0.min(l1), h0.max(h1)),
    )
}

#[inline]
fn eval_sum_long_offset_from_stats(
    xs: &[i64],
    k: i64,
    stats: LongSumStats,
    threads: usize,
) -> i64 {
    let (sum, cnt, lo, hi) = stats;
    if cnt == 0 {
        return 0;
    }
    if k == 0 {
        return sum;
    }
    if lo.checked_add(k).is_some_and(|v| v != i64::MIN)
        && hi.checked_add(k).is_some_and(|v| v != i64::MIN)
    {
        return sum.wrapping_add(k.wrapping_mul(cnt));
    }
    // Slow exact fallback when extreme values can wrap into `0N` (`i64::MIN`).
    let parts = pool::map_chunks(xs.len(), 64, 65_536, threads, |r| {
        let mut acc = 0i64;
        for &v in &xs[r] {
            if v != i64::MIN {
                let s = v.wrapping_add(k);
                if s != i64::MIN {
                    acc = acc.wrapping_add(s);
                }
            }
        }
        acc
    });
    parts.into_iter().fold(0i64, i64::wrapping_add)
}

/// Evaluate fused predicates + aggregates on `range`, returning partial states
/// (combinable across partitions in catalog order) and whether at least one row
/// matched all predicates.
pub(in crate::eval) fn eval_fused_partials(
    active_preds: &[Pred<'_>],
    specs: &[AggSpec<'_>],
    range: Range<usize>,
    threads: usize,
) -> (Vec<Partial>, bool) {
    let len = range.len();
    if len == 0 {
        return (specs.iter().map(Partial::empty).collect(), false);
    }
    if active_preds.is_empty() {
        let has_offset = specs.iter().any(|s| matches!(s, AggSpec::SumLongOffset(..)));
        let mut shared_long_stats: Vec<(usize, usize, LongSumStats)> = Vec::new();
        let partials = specs
            .iter()
            .map(|spec| {
                if has_offset {
                    match *spec {
                        AggSpec::SumLong(xs) => {
                            let slice = &xs[range.clone()];
                            let key = (slice.as_ptr() as usize, slice.len());
                            let stats = if let Some(&(_, _, st)) =
                                shared_long_stats.iter().find(|&&(p, l, _)| p == key.0 && l == key.1)
                            {
                                st
                            } else {
                                let st = long_sum_count_bounds(slice, threads);
                                shared_long_stats.push((key.0, key.1, st));
                                st
                            };
                            return Partial::SumLong(stats.0);
                        }
                        AggSpec::SumLongOffset(xs, k) => {
                            let slice = &xs[range.clone()];
                            let key = (slice.as_ptr() as usize, slice.len());
                            let stats = if let Some(&(_, _, st)) =
                                shared_long_stats.iter().find(|&&(p, l, _)| p == key.0 && l == key.1)
                            {
                                st
                            } else {
                                let st = long_sum_count_bounds(slice, threads);
                                shared_long_stats.push((key.0, key.1, st));
                                st
                            };
                            return Partial::SumLong(eval_sum_long_offset_from_stats(
                                slice, k, stats, threads,
                            ));
                        }
                        _ => {}
                    }
                }
                eval_unfiltered_partial(spec, range.clone(), threads)
            })
            .collect();
        return (partials, true);
    }
    if let [AggSpec::SumLong(values)] = specs
        && let Some((keys, lo, hi)) = long_interval(active_preds)
    {
        if lo > hi {
            return (vec![Partial::SumLong(0)], false);
        }
        let span = hi.wrapping_sub(lo) as u64;
        let parts = pool::map_chunks(len, 8, 65_536, threads, |r| {
            let rows = range.start + r.start..range.start + r.end;
            let mut hit = 0u64;
            let mut sum = 0i64;
            for (&x, &v) in keys[rows.clone()].iter().zip(&values[rows]) {
                let pass = (x.wrapping_sub(lo) as u64) <= span;
                hit |= u64::from(pass);
                sum = sum.wrapping_add(if pass & (v != i64::MIN) { v } else { 0 });
            }
            (sum, hit != 0)
        });
        let (sum, hit) = parts.into_iter().fold((0i64, false), |(a, m), (b, n)| (a.wrapping_add(b), m | n));
        return (vec![Partial::SumLong(sum)], hit);
    }
    if let ([pred], [spec]) = (active_preds, specs) {
        let (partial, matched) = match (pred, spec) {
            (Pred::SymEq(syms, target, _), AggSpec::SumLong(qtys)) => {
                let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let s = range.start + r.start;
                    let e = range.start + r.end;
                    sym_eq_sum_long_chunk(&syms[s..e], &qtys[s..e], *target)
                });
                let (sum, hit) = parts
                    .into_iter()
                    .fold((0i64, false), |(acc, m), (v, h)| (acc.wrapping_add(v), m | h));
                (Partial::SumLong(sum), hit)
            }
            (Pred::Int(vals, CmpOp::Eq, target, _), AggSpec::SumLong(qtys)) => {
                let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let s = range.start + r.start;
                    let e = range.start + r.end;
                    int_eq_sum_long_chunk(&vals[s..e], &qtys[s..e], *target)
                });
                let (sum, hit) = parts
                    .into_iter()
                    .fold((0i64, false), |(acc, m), (v, h)| (acc.wrapping_add(v), m | h));
                (Partial::SumLong(sum), hit)
            }
            (Pred::Long(p_col, op, bound, _), AggSpec::SumLong(v_col)) => {
                let parts = if let CmpOp::Eq = op
                    && len == p_col.len() && len == v_col.len()
                    && let Some(parts) = super::compact::packed_equal(p_col, v_col, *bound, threads)
                {
                    parts
                } else {
                    pool::map_chunks(len, 8, 65_536, threads, |r| {
                        let s = range.start + r.start;
                        let e = range.start + r.end;
                        let keys = &p_col[s..e];
                        let values = &v_col[s..e];
                        if matches!(op, CmpOp::Eq) && keys.len() >= 4096
                            && keys[..256].iter().filter(|&&k| k == *bound).count() <= 8
                        {
                            super::compact::sparse_long_sum(keys, values, *bound)
                        } else {
                            long_cmp_sum_long_chunk(keys, values, *op, *bound)
                        }
                    })
                };
                let (sum, hit) = parts
                    .into_iter()
                    .fold((0i64, false), |(acc, m), (v, h)| (acc.wrapping_add(v), m | h));
                (Partial::SumLong(sum), hit)
            }
            (Pred::Long(p_col, op, bound, _), AggSpec::LastLong(v_col)) => {
                let idx = p_col[range.clone()]
                    .iter()
                    .rposition(|&y| op.eval_i64(y, *bound));
                (Partial::LastLong(idx.map(|i| v_col[range.start + i])), idx.is_some())
            }
            (Pred::SymEq(syms, target, _), AggSpec::LastLong(v_col)) => {
                let idx = syms[range.clone()]
                    .iter()
                    .rposition(|&s| s.raw_id() == *target);
                (Partial::LastLong(idx.map(|i| v_col[range.start + i])), idx.is_some())
            }
            (Pred::Int(vals, CmpOp::Eq, target, _), AggSpec::LastLong(v_col)) => {
                let idx = vals[range.clone()].iter().rposition(|&v| v == *target);
                (Partial::LastLong(idx.map(|i| v_col[range.start + i])), idx.is_some())
            }
            (Pred::SymEq(syms, target, _), _) => {
                let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let mut partial = Partial::empty(spec);
                    let mut matched = false;
                    let mut pos = range.start + r.start;
                    let end = range.start + r.end;
                    while pos + 64 <= end {
                        let sb = &syms[pos..pos + 64];
                        let mut any = 0u32;
                        for &s in sb {
                            any |= u32::from(s.raw_id() == *target);
                        }
                        if any != 0 {
                            matched = true;
                            for (i, &s) in sb.iter().enumerate() {
                                if s.raw_id() == *target {
                                    partial.push(spec, pos + i);
                                }
                            }
                        }
                        pos += 64;
                    }
                    while pos < end {
                        if syms[pos].raw_id() == *target {
                            matched = true;
                            partial.push(spec, pos);
                        }
                        pos += 1;
                    }
                    (partial, matched)
                });
                let mut iter = parts.into_iter();
                let (mut acc, mut hit) = iter.next().unwrap_or_else(|| (Partial::empty(spec), false));
                for (p, h) in iter {
                    acc.combine(p);
                    hit |= h;
                }
                (acc, hit)
            }
            (Pred::Int(vals, CmpOp::Eq, target, _), _) => {
                let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let mut partial = Partial::empty(spec);
                    let mut matched = false;
                    let mut pos = range.start + r.start;
                    let end = range.start + r.end;
                    while pos + 64 <= end {
                        let vb = &vals[pos..pos + 64];
                        let mut any = 0u32;
                        for &v in vb {
                            any |= u32::from(v == *target);
                        }
                        if any != 0 {
                            matched = true;
                            for (i, &v) in vb.iter().enumerate() {
                                if v == *target {
                                    partial.push(spec, pos + i);
                                }
                            }
                        }
                        pos += 64;
                    }
                    while pos < end {
                        if vals[pos] == *target {
                            matched = true;
                            partial.push(spec, pos);
                        }
                        pos += 1;
                    }
                    (partial, matched)
                });
                let mut iter = parts.into_iter();
                let (mut acc, mut hit) = iter.next().unwrap_or_else(|| (Partial::empty(spec), false));
                for (p, h) in iter {
                    acc.combine(p);
                    hit |= h;
                }
                (acc, hit)
            }
            _ => {
                let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let mut partial = Partial::empty(spec);
                    let mut matched = false;
                    let base = range.start;
                    for i in r {
                        let row = base + i;
                        if pred.test(row) {
                            matched = true;
                            partial.push(spec, row);
                        }
                    }
                    (partial, matched)
                });
                let mut iter = parts.into_iter();
                let (mut acc, mut hit) = iter.next().unwrap_or_else(|| (Partial::empty(spec), false));
                for (p, h) in iter {
                    acc.combine(p);
                    hit |= h;
                }
                (acc, hit)
            }
        };
        return (vec![partial], matched);
    }

    // Multiple predicates and/or multiple aggregates in one parallel pass.
    let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
        let mut partials: Vec<Partial> = specs.iter().map(Partial::empty).collect();
        let mut matched = false;
        let base = range.start;
        for i in r {
            let row = base + i;
            if active_preds.iter().all(|p| p.test(row)) {
                matched = true;
                for (partial, spec) in partials.iter_mut().zip(specs) {
                    partial.push(spec, row);
                }
            }
        }
        (partials, matched)
    });
    let mut iter = parts.into_iter();
    let (mut acc, mut hit) = iter
        .next()
        .unwrap_or_else(|| (specs.iter().map(Partial::empty).collect(), false));
    for (chunk, h) in iter {
        hit |= h;
        for (dst, src) in acc.iter_mut().zip(chunk) {
            dst.combine(src);
        }
    }
    (acc, hit)
}

impl Database {
    /// Execute pure ungrouped `exec` / `select` queries (with or without `where`
    /// predicates and binary expressions like `sum px*qty`) in one zero-allocation
    /// parallel vectorized pass.
    pub(in crate::eval) fn try_fused_ungrouped(
        &self,
        session: &Session,
        plan: &QueryPlan,
        table: &Table,
    ) -> Option<Result<Value, QError>> {
        if !self.allow_direct_inputs()
            || plan.has_by()
            || plan.distinct
            || plan.order.is_some()
            || plan.limit.is_some()
            || plan.columns.is_empty()
            || !matches!(plan.verb, QueryVerb::Exec | QueryVerb::Select)
        {
            return None;
        }
        let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
        let find_col = |node: &Node| -> Option<&Column> {
            let Expr::Name(name) = &node.expr else { return None };
            if name == "i" || name.contains('.') {
                return None;
            }
            // query_scope inserts in schema order, so the last duplicate wins.
            table.columns().iter().rev().find(|(n, _)| n == name).map(|(_, c)| c)
        };

        // Parse every filter predicate.
        let mut preds = Vec::with_capacity(plan.filters.len());
        for filter in &plan.filters {
            let pred = self.parse_fused_pred(session, filter, &schema, &find_col)?;
            preds.push(pred);
        }

        // Parse every output aggregate expression.
        let mut specs = Vec::with_capacity(plan.columns.len());
        let mut average = None;
        for (_, node) in &plan.columns {
            if let Some(spec) = self.parse_fused_agg(session, node, &schema, &find_col) {
                specs.push(spec);
            } else if plan.columns.len() == 1 && table.row_count() >= 16_384 {
                let resolve = |f: &Node| self.resolve_unshadowed_builtin(session, f, &schema);
                average = Some(super::arithmetic::plan(node, resolve, find_col)?);
            } else {
                return None;
            }
        }

        let total_rows = table.row_count();
        let mut range = 0..total_rows;

        // Narrow range using `s#` attributes if present.
        let mut active_preds = Vec::with_capacity(preds.len());
        for pred in preds {
            if !pred.narrow_sorted(&mut range) {
                active_preds.push(pred);
            }
        }

        // Check `p#` attribute on a single remaining `SymEq` predicate.
        narrow_parted(&mut active_preds, &mut range);
        order_active_preds(&mut active_preds);

        let threads = pool::query_threads(self.worker_limit);
        let values: Vec<Value> = if let Some(expr) = average {
            vec![super::arithmetic::execute(expr, &active_preds, range, threads)?]
        } else {
            let (partials, _) = eval_fused_partials(&active_preds, &specs, range, threads);
            partials.into_iter().map(Partial::finish).collect()
        };

        let evaluated: Vec<(Option<String>, Value)> = plan
            .columns
            .iter()
            .zip(values)
            .map(|((name, _), v)| (name.clone(), v))
            .collect();
        let mut names = BTreeSet::new();
        for (_, node) in &plan.columns {
            names.extend(parse::names_in(node));
        }
        let references_column =
            names.contains("i") || table.columns().iter().any(|(n, _)| mentions_column(&names, n));
        Some(Self::project_ungrouped(plan, evaluated, references_column))
    }

    /// Zero-`Vec<bool>` parallel SIMD filtered row extraction for pure non-aggregated
    /// `select [cols] from t where <fused_preds>`. Collects matching row indices
    /// directly in parallel chunks (16-row cache-line SIMD skip on symbol/enum/int
    /// equality, `s#`/`p#` range narrowing) and gathers only projected columns.
    pub(in crate::eval) fn try_fused_filtered_select(
        &self,
        session: &Session,
        plan: &QueryPlan,
        table: &Table,
        key_count: usize,
    ) -> Option<Result<Value, QError>> {
        if !self.allow_direct_inputs()
            || plan.has_by()
            || plan.filters.is_empty()
            || plan.distinct
            || plan.verb != QueryVerb::Select
        {
            return None;
        }
        let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
        let find_col = |node: &Node| -> Option<&Column> {
            let Expr::Name(name) = &node.expr else { return None };
            if name == "i" || name.contains('.') {
                return None;
            }
            table.columns().iter().rev().find(|(n, _)| n == name).map(|(_, c)| c)
        };

        // Ensure every projection phrase (if any) is a direct column reference.
        let projected: Option<Vec<(String, &Column)>> = if plan.columns.is_empty() {
            None
        } else {
            let mut cols = Vec::with_capacity(plan.columns.len());
            for (alias, node) in &plan.columns {
                let col = find_col(node)?;
                let name = alias.clone().unwrap_or_else(|| "x".into());
                cols.push((name, col));
            }
            Some(cols)
        };

        // Parse every filter predicate.
        let mut preds = Vec::with_capacity(plan.filters.len());
        for filter in &plan.filters {
            preds.push(self.parse_row_pred(session, filter, &schema, &find_col)?);
        }

        let total_rows = table.row_count();
        let mut range = 0..total_rows;
        let mut active_preds = Vec::with_capacity(preds.len());
        for pred in preds {
            if !pred.narrow_sorted(&mut range) {
                active_preds.push(pred);
            }
        }

        // Check `p#` attribute on a single remaining `SymEq` predicate.
        narrow_parted(&mut active_preds, &mut range);
        order_active_preds(&mut active_preds);

        let threads = pool::query_threads(self.worker_limit);
        let page = super::page::positions(plan, table, projected.as_deref(), &active_preds, range.clone(), threads);
        let limited = page.is_some();
        let selected_table = if !limited && active_preds.is_empty() {
            // Contiguous range slice: zero index vector allocation!
            match projected {
                None => table.gather(range),
                Some(cols) => {
                    let out_cols: Vec<(String, Column)> = cols
                        .into_iter()
                        .map(|(n, c)| (n, c.gather(range.clone())))
                        .collect();
                    match Table::with_any_names(out_cols) {
                        Ok(t) => t,
                        Err(e) => return Some(Err(table_error(e))),
                    }
                }
            }
        } else {
            let rows = page.unwrap_or_else(|| collect_matching_rows(&active_preds, range, threads));
            match projected {
                None => table.select_rows(&rows),
                Some(cols) => {
                    let out_cols: Vec<(String, Column)> = cols
                        .into_iter()
                        .map(|(n, c)| (n, c.select_rows(&rows)))
                        .collect();
                    match Table::with_any_names(out_cols) {
                        Ok(t) => t,
                        Err(e) => return Some(Err(table_error(e))),
                    }
                }
            }
        };

        let result_val = if plan.columns.is_empty() {
            match rekey_table(selected_table, key_count) {
                Ok(v) => v,
                Err(e) => return Some(Err(e)),
            }
        } else {
            Value::Table(std::sync::Arc::new(selected_table))
        };
        if limited {
            return Some(Ok(result_val));
        }
        Some(apply_sort_and_limit(
            result_val,
            plan.order.as_ref(),
            plan.limit.as_ref(),
        ))
    }

    /// Read a plain scalar from this invocation only. Nothing resolved here
    /// may execute a view, shadow a column, or escape into the parse cache.
    fn scan_bound<'a>(&'a self, session: &Session, node: &'a Node, schema: &[String]) -> Option<&'a Value> {
        match &node.expr {
            Expr::Lit(value) => Some(value),
            Expr::Name(name) if name != "i" && !name.contains('.')
                && !schema.contains(name) && self.is_pure_scalar_var(session, name) =>
            {
                if let Some(frame) = self.frames.last() {
                    if frame.columns.is_some() {
                        return None;
                    }
                    if frame.lambda.as_ref().is_some_and(|l| l.locals.contains(name)) {
                        return frame.vars.get(name);
                    }
                }
                if crate::parse::keyword_function(name).is_some() || name == "csv" {
                    return None;
                }
                self.globals.get(&session.qualify(name))
            }
            _ => None,
        }
    }

    // Recognize non-null row selections without allocating a bitmap and
    // its negation. Keep aggregate selection and its reduction order intact.
    pub(super) fn parse_row_pred<'a>(
        &self, session: &Session, filter: &Node, schema: &[String],
        find_col: &impl Fn(&Node) -> Option<&'a Column>,
    ) -> Option<Pred<'a>> {
        if let Some(pred) = self.parse_fused_pred(session, filter, schema, find_col) {
            return Some(pred);
        }
        match find_col(self.non_null_input(session, schema, filter)?)? {
            Column::Longs(xs) => Some(Pred::Long(xs, CmpOp::Ne, i64::MIN, xs.attr())),
            Column::Ints(xs) => Some(Pred::Int(xs, CmpOp::Ne, i32::MIN, xs.attr())),
            Column::Symbols(xs) => Some(Pred::SymNe(xs, 0)),
            Column::Floats(xs) => Some(Pred::Float(xs, CmpOp::Ne, f64::NAN)),
            _ => None,
        }
    }

    pub(in crate::eval) fn parse_fused_pred<'a>(
        &self,
        session: &Session,
        filter: &Node,
        schema: &[String],
        find_col: &impl Fn(&Node) -> Option<&'a Column>,
    ) -> Option<Pred<'a>> {
        let Expr::Apply(op_node, args) = &filter.expr else {
            return None;
        };
        let b = self.resolve_unshadowed_builtin(session, op_node, schema)?;
        let [lhs, rhs] = args.as_slice() else {
            return None;
        };
        if b == Builtin::In {
            let col = find_col(lhs)?;
            let Expr::Lit(Value::Vector(rhs_col)) = &rhs.expr else {
                return None;
            };
            if rhs_col.is_empty() || rhs_col.len() > 8 {
                return None;
            }
            return match (col, rhs_col) {
                (
                    Column::Ints(xs)
                    | Column::Dates(xs)
                    | Column::Months(xs)
                    | Column::Minutes(xs)
                    | Column::Seconds(xs)
                    | Column::Times(xs),
                    Column::Ints(vs),
                ) if col.type_code() == 6 => {
                    let mut buf = [0i32; 8];
                    buf[..vs.len()].copy_from_slice(vs);
                    Some(Pred::IntIn(xs, buf, vs.len() as u8))
                }
                (Column::Longs(xs), Column::Longs(vs)) => {
                    let mut buf = [0i64; 8];
                    buf[..vs.len()].copy_from_slice(vs);
                    Some(Pred::LongIn(xs, buf, vs.len() as u8))
                }
                _ => None,
            };
        }
        if b == Builtin::Within {
            let col = find_col(lhs)?;
            let bounds = match &rhs.expr {
                Expr::Lit(Value::Vector(c)) if c.len() == 2 => (c.item(0), c.item(1)),
                Expr::List(items) if items.len() == 2 => {
                    let (Expr::Lit(a), Expr::Lit(b)) = (&items[0].expr, &items[1].expr) else {
                        return None;
                    };
                    (a.clone(), b.clone())
                }
                _ => return None,
            };
            return match (col, bounds) {
                (
                    Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs),
                    (Value::Long(lo), Value::Long(hi)),
                ) if col.type_code() == 7 => Some(Pred::LongWithin(xs, lo, hi, xs.attr())),
                (
                    Column::Timestamps(xs),
                    (Value::Timestamp(lo), Value::Timestamp(hi)),
                ) => Some(Pred::LongWithin(xs, lo, hi, xs.attr())),
                (Column::Dates(xs), (Value::Date(lo), Value::Date(hi))) => {
                    Some(Pred::IntWithin(xs, lo, hi, xs.attr()))
                }
                (Column::Ints(xs), (Value::Int(lo), Value::Int(hi))) => {
                    Some(Pred::IntWithin(xs, lo, hi, xs.attr()))
                }
                _ => None,
            };
        }
        let cmp = CmpOp::from_builtin(b)?;
        let (col, cmp, lit) = if let Some(c) = find_col(lhs) {
            (c, cmp, self.scan_bound(session, rhs, schema)?)
        } else {
            let c = find_col(rhs)?;
            (c, cmp.flip(), self.scan_bound(session, lhs, schema)?)
        };
        match (col, lit) {
            (Column::Symbols(xs), Value::Symbol(s)) => match cmp {
                CmpOp::Eq => Some(Pred::SymEq(xs, s.raw_id(), xs.attr())),
                CmpOp::Ne => Some(Pred::SymNe(xs, s.raw_id())),
                _ => None,
            },
            (Column::Enums(domain, ords), Value::Symbol(s))
                if !domain.uses_ordinals() && matches!(cmp, CmpOp::Eq | CmpOp::Ne) =>
            {
                let mut found: Option<usize> = None;
                for (i, &sym) in domain.symbols.iter().enumerate() {
                    if sym == *s {
                        if found.is_some() {
                            return None;
                        }
                        found = Some(i);
                    }
                }
                if s.is_empty() {
                    let dom_len = u32::try_from(domain.symbols.len()).ok()?;
                    let empty_ord = match found {
                        Some(idx) => u32::try_from(idx).ok()?,
                        None => u32::MAX,
                    };
                    Some(Pred::EnumEmpty(
                        ords,
                        dom_len,
                        empty_ord,
                        matches!(cmp, CmpOp::Ne),
                    ))
                } else {
                    match found {
                        None => Some(if matches!(cmp, CmpOp::Eq) {
                            Pred::Never
                        } else {
                            Pred::Always
                        }),
                        Some(idx) => i32::try_from(idx)
                            .ok()
                            .map(|ord| Pred::Int(ords, cmp, ord, Attr::None)),
                    }
                }
            }
            (Column::Longs(xs), v) => Some(Pred::Long(xs, cmp, crate::ops::as_long(v)?, xs.attr())),
            (Column::Timestamps(xs), Value::Timestamp(v)) => {
                Some(Pred::Long(xs, cmp, *v, xs.attr()))
            }
            (Column::Timespans(xs), Value::Timespan(v)) => {
                Some(Pred::Long(xs, cmp, *v, xs.attr()))
            }
            (Column::Ints(xs), Value::Int(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Dates(xs), Value::Date(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Months(xs), Value::Month(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Minutes(xs), Value::Minute(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Seconds(xs), Value::Second(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Times(xs), Value::Time(v)) => Some(Pred::Int(xs, cmp, *v, xs.attr())),
            (Column::Floats(xs), Value::Float(v)) if !v.is_nan() => {
                Some(Pred::Float(xs, cmp, *v))
            }
            _ => None,
        }
    }

    pub(in crate::eval) fn parse_fused_agg<'a>(
        &self,
        session: &Session,
        node: &Node,
        schema: &[String],
        find_col: &impl Fn(&Node) -> Option<&'a Column>,
    ) -> Option<AggSpec<'a>> {
        let Expr::Apply(callable, args) = &node.expr else {
            return None;
        };
        let b = self.resolve_unshadowed_builtin(session, callable, schema)?;
        match (b, args.as_slice()) {
            (Builtin::Count, [arg]) => {
                if matches!(&arg.expr, Expr::Name(n) if n == "i") || find_col(arg).is_some() {
                    Some(AggSpec::Count)
                } else {
                    None
                }
            }
            (Builtin::Sum, [arg]) => {
                if let Some(col) = find_col(arg) {
                    return match col {
                        Column::Longs(xs) => Some(AggSpec::SumLong(xs)),
                        Column::Ints(xs) => Some(AggSpec::SumInt(xs)),
                        Column::Floats(xs) => Some(AggSpec::SumFloat(xs)),
                        _ => None,
                    };
                }
                // Fused `sum (a * b)` (e.g. `sum px * qty`) and `sum (col +/- const)` (e.g. ClickBench Q30).
                let Expr::Apply(inner_op, inner_args) = &arg.expr else {
                    return None;
                };
                let inner_b = self.resolve_unshadowed_builtin(session, inner_op, schema)?;
                let [lhs, rhs] = inner_args.as_slice() else {
                    return None;
                };
                if matches!(inner_b, Builtin::Add | Builtin::Subtract) {
                    let scalar_long = |node: &Node| -> Option<i64> {
                        let v = self.scan_bound(session, node, schema)?;
                        let k = crate::ops::as_long(v)?;
                        (k != i64::MIN).then_some(k)
                    };
                    if let (Some(Column::Longs(xs)), Some(k)) = (find_col(lhs), scalar_long(rhs)) {
                        let offset = if inner_b == Builtin::Add { k } else { k.checked_neg()? };
                        return Some(AggSpec::SumLongOffset(xs, offset));
                    }
                    if inner_b == Builtin::Add
                        && let (Some(k), Some(Column::Longs(xs))) = (scalar_long(lhs), find_col(rhs))
                    {
                        return Some(AggSpec::SumLongOffset(xs, k));
                    }
                    return None;
                }
                if inner_b != Builtin::Multiply {
                    return None;
                }
                match (find_col(lhs)?, find_col(rhs)?) {
                    (Column::Floats(fs), Column::Longs(ls)) => {
                        Some(AggSpec::SumMulFloatLong(fs, ls, true))
                    }
                    (Column::Longs(ls), Column::Floats(fs)) => {
                        Some(AggSpec::SumMulFloatLong(fs, ls, true))
                    }
                    (Column::Floats(a), Column::Floats(b)) => {
                        Some(AggSpec::SumMulFloatFloat(a, b, true))
                    }
                    (Column::Longs(a), Column::Longs(b)) => Some(AggSpec::SumMulLongLong(a, b)),
                    _ => None,
                }
            }
            (Builtin::Wsum, [w, v]) => match (find_col(w)?, find_col(v)?) {
                (Column::Longs(ls), Column::Floats(fs)) => {
                    Some(AggSpec::SumMulFloatLong(fs, ls, false))
                }
                (Column::Floats(fs), Column::Longs(ls)) => {
                    Some(AggSpec::SumMulFloatLong(fs, ls, false))
                }
                (Column::Floats(a), Column::Floats(b)) => {
                    Some(AggSpec::SumMulFloatFloat(a, b, false))
                }
                _ => None,
            },
            (Builtin::Wavg, [w, v]) => match (find_col(w)?, find_col(v)?) {
                (Column::Longs(ws), Column::Floats(vs)) => Some(AggSpec::WavgLongFloat(ws, vs)),
                _ => None,
            },
            (Builtin::Avg, [arg]) => match find_col(arg)? {
                Column::Floats(xs) => Some(AggSpec::AvgFloat(xs)),
                Column::Longs(xs) => Some(AggSpec::AvgLong(xs)),
                _ => None,
            },
            (Builtin::Min, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(AggSpec::MinLong(xs)),
                Column::Floats(xs) => Some(AggSpec::MinFloat(xs)),
                _ => None,
            },
            (Builtin::Max, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(AggSpec::MaxLong(xs)),
                Column::Floats(xs) => Some(AggSpec::MaxFloat(xs)),
                _ => None,
            },
            (Builtin::Var | Builtin::Svar | Builtin::Dev | Builtin::Sdev, [arg]) => {
                let sample = matches!(b, Builtin::Svar | Builtin::Sdev);
                let sqrt = matches!(b, Builtin::Dev | Builtin::Sdev);
                match find_col(arg)? {
                    Column::Floats(xs) => Some(AggSpec::VarFloat(xs, sample, sqrt)),
                    Column::Longs(xs) => Some(AggSpec::VarLong(xs, sample, sqrt)),
                    _ => None,
                }
            }
            (Builtin::First, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(AggSpec::FirstLong(xs)),
                _ => None,
            },
            (Builtin::Last, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(AggSpec::LastLong(xs)),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Narrow `range` using a cached run-range map on the `p#` column itself
/// when a single remaining `SymEq(..., Attr::Parted)` predicate is active.
pub(in crate::eval) fn narrow_parted(active_preds: &mut Vec<Pred<'_>>, range: &mut Range<usize>) {
    if active_preds.len() == 1
        && let Pred::SymEq(syms, target, Attr::Parted) = active_preds[0]
    {
        let index = syms.cached(|| {
            let mut map = crate::fast_hash::FastHashMap::<u32, Range<usize>>::default();
            let mut i = 0;
            while i < syms.len() {
                let id = syms[i].raw_id();
                let start = i;
                i += 1;
                while i < syms.len() && syms[i].raw_id() == id {
                    i += 1;
                }
                map.insert(id, start..i);
            }
            map
        });
        if let Some(run) = index.get(&target) {
            let s = run.start.max(range.start);
            let e = run.end.min(range.end);
            *range = if s <= e { s..e } else { 0..0 };
        } else {
            *range = 0..0;
        }
        active_preds.clear();
    }
}

/// Reorder active predicates so cheap/selective equality checks run first.
pub(in crate::eval) fn order_active_preds(active_preds: &mut [Pred<'_>]) {
    if active_preds.len() > 1 {
        active_preds.sort_by_key(Pred::selectivity_rank);
    }
}

/// Parallel zero-`Vec<bool>` matching row-index collector using 16-row SIMD
/// block skipping on equality predicates and parallel chunk merging.
pub(in crate::eval) fn collect_matching_rows(
    preds: &[Pred<'_>],
    range: Range<usize>,
    threads: usize,
) -> Vec<usize> {
    let len = range.len();
    if len == 0 {
        return Vec::new();
    }
    let chunks: Vec<Vec<usize>> = if let [pred] = preds {
        match *pred {
            Pred::SymEq(syms, target, _) => pool::map_chunks(len, 64, 65_536, threads, |r| {
                let mut out = Vec::new();
                let mut pos = range.start + r.start;
                let end = range.start + r.end;
                while pos + 16 <= end {
                    let sb = &syms[pos..pos + 16];
                    let mut any = 0u32;
                    for &s in sb {
                        any |= u32::from(s.raw_id() == target);
                    }
                    if any != 0 {
                        let mut mask = 0u32;
                        for (i, &s) in sb.iter().enumerate() {
                            mask |= u32::from(s.raw_id() == target) << i;
                        }
                        while mask != 0 {
                            let k = mask.trailing_zeros() as usize;
                            out.push(pos + k);
                            mask &= mask - 1;
                        }
                    }
                    pos += 16;
                }
                while pos < end {
                    if syms[pos].raw_id() == target {
                        out.push(pos);
                    }
                    pos += 1;
                }
                out
            }),
            Pred::Int(vals, CmpOp::Eq, target, _) => {
                pool::map_chunks(len, 64, 65_536, threads, |r| {
                    let mut out = Vec::new();
                    let mut pos = range.start + r.start;
                    let end = range.start + r.end;
                    while pos + 16 <= end {
                        let vb = &vals[pos..pos + 16];
                        let mut any = 0u32;
                        for &v in vb {
                            any |= u32::from(v == target);
                        }
                        if any != 0 {
                            let mut mask = 0u32;
                            for (i, &v) in vb.iter().enumerate() {
                                mask |= u32::from(v == target) << i;
                            }
                            while mask != 0 {
                                let k = mask.trailing_zeros() as usize;
                                out.push(pos + k);
                                mask &= mask - 1;
                            }
                        }
                        pos += 16;
                    }
                    while pos < end {
                        if vals[pos] == target {
                            out.push(pos);
                        }
                        pos += 1;
                    }
                    out
                })
            }
            Pred::Long(xs, op, bound, _) => pool::map_chunks(len, 64, 65_536, threads, |r| {
                let mut out = Vec::new();
                let start = range.start + r.start;
                let end = range.start + r.end;
                let mut buf = [0usize; 1025];
                macro_rules! scan {
                    ($cmp:expr) => {{
                        let mut pos = start;
                        while pos < end {
                            let b_end = (pos + 1024).min(end);
                            let mut n = 0usize;
                            for (offset, &v) in xs[pos..b_end].iter().enumerate() {
                                buf[n] = pos + offset;
                                n += usize::from($cmp(v, bound));
                            }
                            out.extend_from_slice(&buf[..n]);
                            pos = b_end;
                        }
                    }};
                }
                match op {
                    CmpOp::Eq => scan!(|a, b| a == b),
                    CmpOp::Ne => scan!(|a, b| a != b),
                    CmpOp::Lt => scan!(|a, b| a < b),
                    CmpOp::Le => scan!(|a, b| a <= b),
                    CmpOp::Gt => scan!(|a, b| a > b),
                    CmpOp::Ge => scan!(|a, b| a >= b),
                }
                out
            }),
            _ => pool::map_chunks(len, 64, 65_536, threads, |r| {
                let mut out = Vec::new();
                let base = range.start;
                let mut buf = [0usize; 1025];
                let mut pos = base + r.start;
                let end = base + r.end;
                while pos < end {
                    let b_end = (pos + 1024).min(end);
                    let mut n = 0usize;
                    for row in pos..b_end {
                        buf[n] = row;
                        n += usize::from(pred.test(row));
                    }
                    out.extend_from_slice(&buf[..n]);
                    pos = b_end;
                }
                out
            }),
        }
    } else if let [Pred::Long(xs, CmpOp::Eq, target, _), rest @ ..] = preds {
        pool::map_chunks(len, 64, 65_536, threads, |r| {
            let mut out = Vec::new();
            let mut pos = range.start + r.start;
            let end = range.start + r.end;
            while pos + 16 <= end {
                let xb = &xs[pos..pos + 16];
                let mut any = 0u32;
                for &v in xb {
                    any |= u32::from(v == *target);
                }
                if any != 0 {
                    for (i, &v) in xb.iter().enumerate() {
                        let row = pos + i;
                        if v == *target && rest.iter().all(|p| p.test(row)) {
                            out.push(row);
                        }
                    }
                }
                pos += 16;
            }
            while pos < end {
                if xs[pos] == *target && rest.iter().all(|p| p.test(pos)) {
                    out.push(pos);
                }
                pos += 1;
            }
            out
        })
    } else {
        pool::map_chunks(len, 64, 65_536, threads, |r| {
            let mut out = Vec::new();
            let base = range.start;
            let mut buf = [0usize; 1025];
            let mut pos = base + r.start;
            let end = base + r.end;
            while pos < end {
                let b_end = (pos + 1024).min(end);
                let mut n = 0usize;
                for row in pos..b_end {
                    buf[n] = row;
                    n += usize::from(preds.iter().all(|p| p.test(row)));
                }
                out.extend_from_slice(&buf[..n]);
                pos = b_end;
            }
            out
        })
    };

    if chunks.len() == 1 {
        return chunks.into_iter().next().unwrap();
    }
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut rows = Vec::with_capacity(total);
    for chunk in chunks {
        rows.extend_from_slice(&chunk);
    }
    rows
}
