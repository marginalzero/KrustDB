//! High-performance 2-tier parallel vectorized grouped aggregation engine:
//! - Tier 1: Direct array indexing (zero hashing, L1-cache-resident) for compact
//!   `Sym(u32)`, `Enum`, `Bool`, `Byte`/`Char`, and dense integer/temporal keys.
//! - Tier 2: Open-addressing `FlatGroupTable<u64|u128>` with packed multi-column
//!   keys and 2048-row vectorized block execution (zero per-row enum dispatch).
mod packed_sort;

use super::{
    Database, QueryPlan, Session, apply_sort_and_limit, build_sorted_key_side, check_dup_col_group,
    fused::{CmpOp, Pred, narrow_parted, order_active_preds},
    sorted_key_side, table_error,
};
use crate::{
    Builtin, Column, Table, Value,
    error::QError,
    fast_hash::{FlatGroupTable, FlatKey},
    ops::{
        self,
        agg::{FloatSums, VarState},
        num,
        reduce::float_to_ord_u64,
    },
    parse::{Expr, Node, QueryVerb},
    pool,
    sym::{Sym, SymSpan},
    value::Domain,
};
use std::sync::Arc;

pub(in crate::eval) const DIRECT_SYM_LIMIT: usize = 262_144;
const DIRECT_INT_LIMIT: usize = 65_536;
pub(in crate::eval) const BLOCK: usize = 2048;

/// Compact per-group distinct-value set (zero heap allocation for <= 1 distinct value,
/// inline linear search for tiny groups, promotes to `FastHashSet` for large groups).
#[derive(Clone, Default)]
pub(in crate::eval) enum DistinctU64 {
    #[default]
    Empty,
    One(u64),
    Small(Vec<u64>),
    Large(crate::fast_hash::FastHashSet<u64>),
}

impl DistinctU64 {
    #[inline]
    fn insert(&mut self, v: u64) {
        match self {
            Self::Empty => *self = Self::One(v),
            Self::One(a) => {
                if *a != v {
                    *self = Self::Small(vec![*a, v]);
                }
            }
            Self::Small(vec) => {
                if !vec.contains(&v) {
                    if vec.len() < 12 {
                        vec.push(v);
                    } else {
                        let mut set = crate::fast_hash::FastHashSet::default();
                        set.reserve(32);
                        for &x in vec.iter() {
                            set.insert(x);
                        }
                        set.insert(v);
                        *self = Self::Large(set);
                    }
                }
            }
            Self::Large(set) => {
                set.insert(v);
            }
        }
    }

    fn combine(&mut self, other: Self) {
        match other {
            Self::Empty => {}
            Self::One(v) => self.insert(v),
            Self::Small(vec) => {
                for v in vec {
                    self.insert(v);
                }
            }
            Self::Large(mut other_set) => {
                match std::mem::take(self) {
                    Self::Empty => *self = Self::Large(other_set),
                    Self::One(v) => {
                        other_set.insert(v);
                        *self = Self::Large(other_set);
                    }
                    Self::Small(vec) => {
                        other_set.reserve(vec.len());
                        for v in vec {
                            other_set.insert(v);
                        }
                        *self = Self::Large(other_set);
                    }
                    Self::Large(mut self_set) => {
                        if self_set.len() < other_set.len() {
                            other_set.reserve(self_set.len());
                            other_set.extend(self_set);
                            *self = Self::Large(other_set);
                        } else {
                            self_set.reserve(other_set.len());
                            self_set.extend(other_set);
                            *self = Self::Large(self_set);
                        }
                    }
                }
            }
        }
    }

    fn combine_ref(&mut self, other: &Self) {
        match other {
            Self::Empty => {}
            Self::One(v) => self.insert(*v),
            Self::Small(vec) => {
                for &v in vec {
                    self.insert(v);
                }
            }
            Self::Large(other_set) => {
                for &v in other_set {
                    self.insert(v);
                }
            }
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Small(v) => v.len(),
            Self::Large(s) => s.len(),
        }
    }
}

/// Parallel-combinable Chan's online Pearson correlation state (`x cor y` / `(x cor y) xexp 2`).
#[derive(Clone, Default)]
pub(in crate::eval) struct CorState {
    n: f64,
    mx: f64,
    my: f64,
    m2x: f64,
    m2y: f64,
    cxy: f64,
}

impl CorState {
    #[inline]
    fn push(&mut self, x: f64, y: f64) {
        if x.is_nan() || y.is_nan() {
            return;
        }
        if !x.is_finite() || !y.is_finite() {
            self.n += 1.0;
            self.cxy = f64::NAN;
            return;
        }
        let n1 = self.n + 1.0;
        let dx = x - self.mx;
        let dy = y - self.my;
        let mx1 = self.mx + dx / n1;
        let my1 = self.my + dy / n1;
        self.m2x += dx * (x - mx1);
        self.m2y += dy * (y - my1);
        self.cxy += dx * (y - my1);
        self.mx = mx1;
        self.my = my1;
        self.n = n1;
    }

    #[inline]
    fn combine(&mut self, other: &Self) {
        if other.n == 0.0 {
            return;
        }
        if self.n == 0.0 {
            *self = other.clone();
            return;
        }
        if !self.cxy.is_finite() || !other.cxy.is_finite() {
            self.n += other.n;
            self.cxy = f64::NAN;
            return;
        }
        let n = self.n + other.n;
        let dx = other.mx - self.mx;
        let dy = other.my - self.my;
        let w = (self.n * other.n) / n;
        self.mx += dx * (other.n / n);
        self.my += dy * (other.n / n);
        self.m2x += other.m2x + dx * dx * w;
        self.m2y += other.m2y + dy * dy * w;
        self.cxy += other.cxy + dx * dy * w;
        self.n = n;
    }

    #[inline]
    fn finish(&self, squared: bool) -> f64 {
        if self.n < 2.0 || !self.cxy.is_finite() || self.m2x <= 0.0 || self.m2y <= 0.0 {
            return f64::NAN;
        }
        let r = self.cxy / (self.m2x * self.m2y).sqrt();
        num::canonical(if squared { r * r } else { r })
    }
}

pub(in crate::eval) enum GroupAgg<'a> {
    Count,
    SumLong(&'a crate::Items<i64>),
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
    SumMulLongLong(&'a [i64], &'a [i64]),
    WavgLongFloat(&'a [i64], &'a [f64]),
    WavgLongLong(&'a [i64], &'a [i64]),
    WsumLongLong(&'a [i64], &'a [i64]),
    VarFloat(&'a [f64], bool, bool),
    VarLong(&'a [i64], bool, bool),
    MedFloat(&'a [f64], bool),
    CorLongLong(&'a [i64], &'a [i64], bool),
    CorFloatFloat(&'a [f64], &'a [f64], bool),
    CountDistinctLong(&'a [i64]),
    CountDistinctInt(&'a [i32]),
    CountDistinctSym(&'a [Sym]),
    First(&'a Column),
    Last(&'a Column),
}

// The generic long-pair fold is ordered. Preserve its exact floating
// point rounding by never merging independently rounded worker partials.
fn group_threads(aggs: &[GroupAgg<'_>], limit: usize) -> usize {
    if aggs.iter().any(|a| matches!(a, GroupAgg::WavgLongLong(..) | GroupAgg::WsumLongLong(..))) {
        1
    } else {
        pool::query_threads(limit)
    }
}

// A worker may reduce a whole group independently without changing
// floating-point addition order. Limit the number of runs so shuffled
// input can fall through after inspecting only a short prefix.
fn ordered_runs(keys: &Column, aggs: &[GroupAgg<'_>], workers: usize) -> Option<(Vec<usize>, Vec<Column>)> {
    use std::{collections::BTreeMap, ops::Range};
    fn spans<T: Ord + Copy>(keys: &[T]) -> Option<Vec<Vec<Range<usize>>>> {
        let max_runs = keys.len().div_ceil(BLOCK).min(4096);
        let mut groups = BTreeMap::<T, Vec<Range<usize>>>::new();
        let mut start = 0;
        for (i, run) in keys.chunk_by(|a, b| a == b).enumerate() {
            if i == max_runs { return None; }
            groups.entry(run[0]).or_default().push(start..start + run.len());
            start += run.len();
        }
        Some(groups.into_values().collect())
    }

    if keys.len() < 65_536 { return None; }
    let groups = match keys {
        Column::Symbols(v) => spans(&v[..])?,
        Column::Longs(v) => spans(&v[..])?,
        Column::Ints(v) => spans(&v[..])?,
        _ => return None,
    };
    let bytes = aggs.iter().map(AggBuf::slot_bytes).fold(0usize, usize::saturating_add);
    if !crate::memory::fits_scratch(bytes.saturating_mul(groups.len()).saturating_mul(2)) { return None; }
    let partial = pool::map_chunks(groups.len(), 1, 1, workers, |range| {
        let mut buffers: Vec<_> = aggs.iter().map(|spec| AggBuf::new_sized(spec, range.len())).collect();
        let mut ids = [0; BLOCK];
        for (slot, runs) in groups[range].iter().enumerate() {
            ids.fill(slot as u32);
            for run in runs {
                for start in (run.clone()).step_by(BLOCK) {
                    let n = (run.end - start).min(BLOCK);
                    for (buf, spec) in buffers.iter_mut().zip(aggs) {
                        buf.update_block_contig(spec, &ids[..n], start);
                    }
                }
            }
        }
        buffers
    });
    let mut iter = partial.into_iter();
    let mut buffers = iter.next()?;
    for part in iter {
        for (buf, other) in buffers.iter_mut().zip(part) { buf.append_disjoint(other); }
    }
    let order: Vec<_> = (0..groups.len()).collect();
    let columns = buffers.into_iter().zip(aggs).map(|(buf, agg)| buf.finish(agg, &order)).collect();
    let reps = groups.iter().map(|runs| runs[0].start).collect();
    Some((reps, columns))
}

fn weighted_block<const N: usize>(
    out: &mut [FloatSums<N>], gids: &[u32], weights: &[i64], values: &[i64], terms: impl Fn(f64, f64) -> [f64; N],
) {
    // Contiguous groups can feed the vector reduction directly. Other
    // layouts update a single state for each row without gathering inputs.
    if let Some(&g) = gids.first() && gids.iter().all(|&id| id == g) {
        out[g as usize].add_long_pairs(weights, values, terms);
    } else {
        for ((&g, &w), &v) in gids.iter().zip(weights).zip(values) {
            out[g as usize].push_long_pair(w, v, &terms);
        }
    }
}

/// Compact per-column state vector indexed by dense group ID `0..num_groups`.
pub(in crate::eval) enum AggBuf {
    Count(Vec<i64>),
    SumLong(Vec<i64>),
    SumInt(Vec<i64>),
    SumFloat(Vec<FloatSums<1>>),
    Avg(Vec<FloatSums<1>>),
    MinLong(Vec<(i64, bool)>),
    MaxLong(Vec<(i64, bool)>),
    MinFloat(Vec<(f64, bool)>),
    MaxFloat(Vec<(f64, bool)>),
    Wavg(Vec<FloatSums<2>>),
    Var(Vec<VarState>, bool, bool),
    MedFloat(Vec<Vec<f64>>),
    Cor(Vec<CorState>, bool),
    Distinct(Vec<DistinctU64>),
    First(Vec<u32>),
    Last(Vec<u32>),
}

const NO_ROW: u32 = u32::MAX;

impl AggBuf {
    pub(in crate::eval) fn slot_bytes(spec: &GroupAgg<'_>) -> usize {
        match spec {
            GroupAgg::Count | GroupAgg::SumLong(_) | GroupAgg::SumInt(_) | GroupAgg::SumMulLongLong(..) => 8,
            GroupAgg::SumFloat(_) | GroupAgg::SumMulFloatLong(..) | GroupAgg::SumMulFloatFloat(..)
            | GroupAgg::AvgFloat(_) | GroupAgg::AvgLong(_) | GroupAgg::WsumLongLong(..) => size_of::<FloatSums<1>>(),
            GroupAgg::WavgLongFloat(..) | GroupAgg::WavgLongLong(..) => size_of::<FloatSums<2>>(),
            GroupAgg::VarFloat(..) | GroupAgg::VarLong(..) => size_of::<VarState>(),
            GroupAgg::MedFloat(..) => size_of::<Vec<f64>>(),
            GroupAgg::CorLongLong(..) | GroupAgg::CorFloatFloat(..) => size_of::<CorState>(),
            GroupAgg::CountDistinctLong(_)
            | GroupAgg::CountDistinctInt(_)
            | GroupAgg::CountDistinctSym(_) => size_of::<DistinctU64>(),
            GroupAgg::MinLong(_) | GroupAgg::MaxLong(_) | GroupAgg::MinFloat(_) | GroupAgg::MaxFloat(_) => 16,
            GroupAgg::First(_) | GroupAgg::Last(_) => 4,
        }
    }

    pub(in crate::eval) fn new_sized(spec: &GroupAgg<'_>, size: usize) -> Self {
        match spec {
            GroupAgg::Count => Self::Count(vec![0; size]),
            GroupAgg::SumLong(_) | GroupAgg::SumMulLongLong(..) => Self::SumLong(vec![0; size]),
            GroupAgg::SumInt(_) => Self::SumInt(vec![0; size]),
            GroupAgg::SumFloat(_)
            | GroupAgg::SumMulFloatLong(..)
            | GroupAgg::SumMulFloatFloat(..) | GroupAgg::WsumLongLong(..) => Self::SumFloat(vec![FloatSums::default(); size]),
            GroupAgg::AvgFloat(_) | GroupAgg::AvgLong(_) => Self::Avg(vec![FloatSums::default(); size]),
            GroupAgg::MinLong(_) => Self::MinLong(vec![(i64::MAX, false); size]),
            GroupAgg::MaxLong(_) => Self::MaxLong(vec![(i64::MIN + 1, false); size]),
            GroupAgg::MinFloat(_) => Self::MinFloat(vec![(f64::INFINITY, false); size]),
            GroupAgg::MaxFloat(_) => Self::MaxFloat(vec![(f64::NEG_INFINITY, false); size]),
            GroupAgg::WavgLongFloat(..) | GroupAgg::WavgLongLong(..) => Self::Wavg(vec![FloatSums::default(); size]),
            GroupAgg::VarFloat(_, sample, sqrt) | GroupAgg::VarLong(_, sample, sqrt) => {
                Self::Var(vec![VarState::default(); size], *sample, *sqrt)
            }
            GroupAgg::MedFloat(..) => Self::MedFloat(vec![Vec::new(); size]),
            GroupAgg::CorLongLong(_, _, sq) | GroupAgg::CorFloatFloat(_, _, sq) => {
                Self::Cor(vec![CorState::default(); size], *sq)
            }
            GroupAgg::CountDistinctLong(_)
            | GroupAgg::CountDistinctInt(_)
            | GroupAgg::CountDistinctSym(_) => Self::Distinct(vec![DistinctU64::Empty; size]),
            GroupAgg::First(_) => Self::First(vec![NO_ROW; size]),
            GroupAgg::Last(_) => Self::Last(vec![NO_ROW; size]),
        }
    }

    pub(in crate::eval) fn ensure_len(&mut self, len: usize) {
        match self {
            Self::Count(v) | Self::SumLong(v) | Self::SumInt(v) => {
                if v.len() < len { v.resize(len, 0); }
            }
            Self::SumFloat(v) | Self::Avg(v) => {
                if v.len() < len { v.resize(len, FloatSums::default()); }
            }
            Self::MinLong(v) => {
                if v.len() < len { v.resize(len, (i64::MAX, false)); }
            }
            Self::MaxLong(v) => {
                if v.len() < len { v.resize(len, (i64::MIN + 1, false)); }
            }
            Self::MinFloat(v) => {
                if v.len() < len { v.resize(len, (f64::INFINITY, false)); }
            }
            Self::MaxFloat(v) => {
                if v.len() < len { v.resize(len, (f64::NEG_INFINITY, false)); }
            }
            Self::Wavg(v) => {
                if v.len() < len { v.resize(len, FloatSums::default()); }
            }
            Self::Var(v, ..) => {
                if v.len() < len { v.resize(len, VarState::default()); }
            }
            Self::MedFloat(v) => {
                if v.len() < len { v.resize_with(len, Vec::new); }
            }
            Self::Cor(v, _) => {
                if v.len() < len { v.resize(len, CorState::default()); }
            }
            Self::Distinct(v) => {
                if v.len() < len { v.resize(len, DistinctU64::Empty); }
            }
            Self::First(v) | Self::Last(v) => {
                if v.len() < len { v.resize(len, NO_ROW); }
            }
        }
    }

    /// Update one monomorphic block of up to 2048 rows (`gids[k]` -> source row `base + k`
    /// or `rows[base + k]`) with zero per-row enum dispatch.
    pub(in crate::eval) fn update_block_contig(&mut self, spec: &GroupAgg<'_>, gids: &[u32], base: usize) {
        match (self, spec) {
            (Self::Count(out), GroupAgg::Count) => {
                for &g in gids {
                    out[g as usize] += 1;
                }
            }
            (Self::SumLong(out), GroupAgg::SumLong(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    let add = if v == i64::MIN { 0 } else { v };
                    let slot = &mut out[g as usize];
                    *slot = slot.wrapping_add(add);
                }
            }
            (Self::SumInt(out), GroupAgg::SumInt(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    if v != i32::MIN {
                        let slot = &mut out[g as usize];
                        *slot = slot.wrapping_add(i64::from(v));
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumFloat(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    if !f.is_nan() {
                        out[g as usize].push([f]);
                    }
                }
            }
            (Self::Avg(out), GroupAgg::AvgFloat(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    if !f.is_nan() {
                        out[g as usize].push([f]);
                    }
                }
            }
            (Self::Avg(out), GroupAgg::AvgLong(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    if num::is_ordinary_i64(v) {
                        out[g as usize].push([v as f64]);
                    } else if v != i64::MIN {
                        out[g as usize].push([num::as_float(v, i64::MIN, i64::MAX)]);
                    }
                }
            }
            (Self::MinLong(out), GroupAgg::MinLong(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    if v != i64::MIN {
                        let slot = &mut out[g as usize];
                        if !slot.1 || v < slot.0 {
                            *slot = (v, true);
                        }
                    }
                }
            }
            (Self::MaxLong(out), GroupAgg::MaxLong(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    if v != i64::MIN {
                        let slot = &mut out[g as usize];
                        if !slot.1 || v > slot.0 {
                            *slot = (v, true);
                        }
                    }
                }
            }
            (Self::MinFloat(out), GroupAgg::MinFloat(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    if !f.is_nan() {
                        let slot = &mut out[g as usize];
                        if !slot.1 || f < slot.0 {
                            *slot = (f, true);
                        }
                    }
                }
            }
            (Self::MaxFloat(out), GroupAgg::MaxFloat(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    if !f.is_nan() {
                        let slot = &mut out[g as usize];
                        if !slot.1 || f > slot.0 {
                            *slot = (f, true);
                        }
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumMulFloatLong(fs, ls, skip_nan)) => {
                let fslice = &fs[base..base + gids.len()];
                let lslice = &ls[base..base + gids.len()];
                for i in 0..gids.len() {
                    let f = fslice[i];
                    let l = lslice[i];
                    let g = gids[i] as usize;
                    if f.is_finite() && num::is_ordinary_i64(l) {
                        out[g].push([f * (l as f64)]);
                    } else {
                        let lf = num::as_float(l, i64::MIN, i64::MAX);
                        if !f.is_nan() && !lf.is_nan() {
                            let p = f * lf;
                            if !(*skip_nan && p.is_nan()) {
                                out[g].push([p]);
                            }
                        }
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumMulFloatFloat(a, b, skip_nan)) => {
                let aslice = &a[base..base + gids.len()];
                let bslice = &b[base..base + gids.len()];
                for i in 0..gids.len() {
                    let x = aslice[i];
                    let y = bslice[i];
                    let g = gids[i] as usize;
                    if x.is_finite() && y.is_finite() {
                        out[g].push([x * y]);
                    } else if !x.is_nan() && !y.is_nan() {
                        let p = x * y;
                        if !(*skip_nan && p.is_nan()) {
                            out[g].push([p]);
                        }
                    }
                }
            }
            (Self::SumLong(out), GroupAgg::SumMulLongLong(a, b)) => {
                let aslice = &a[base..base + gids.len()];
                let bslice = &b[base..base + gids.len()];
                for i in 0..gids.len() {
                    let x = aslice[i];
                    let y = bslice[i];
                    if x != i64::MIN && y != i64::MIN {
                        let p = x.wrapping_mul(y);
                        if p != i64::MIN {
                            let slot = &mut out[gids[i] as usize];
                            *slot = slot.wrapping_add(p);
                        }
                    }
                }
            }
            (Self::Wavg(out), GroupAgg::WavgLongLong(ws, vs)) => {
                let end = base + gids.len();
                weighted_block(out, gids, &ws[base..end], &vs[base..end], |w, v| [w * v, w]);
            }
            (Self::SumFloat(out), GroupAgg::WsumLongLong(ws, vs)) => {
                let end = base + gids.len();
                weighted_block(out, gids, &ws[base..end], &vs[base..end], |w, v| [w * v]);
            }
            (Self::Wavg(out), GroupAgg::WavgLongFloat(ws, vs)) => {
                let wslice = &ws[base..base + gids.len()];
                let vslice = &vs[base..base + gids.len()];
                for i in 0..gids.len() {
                    let w = wslice[i];
                    let v = vslice[i];
                    let g = gids[i] as usize;
                    if num::is_ordinary_i64(w) && v.is_finite() {
                        let wf = w as f64;
                        out[g].push([wf * v, wf]);
                    } else {
                        let wf = num::as_float(w, i64::MIN, i64::MAX);
                        if !wf.is_nan() && !v.is_nan() {
                            out[g].push([wf * v, wf]);
                        }
                    }
                }
            }
            (Self::Var(out, ..), GroupAgg::VarFloat(xs, ..)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    out[g as usize].push(f);
                }
            }
            (Self::Var(out, ..), GroupAgg::VarLong(xs, ..)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    if num::is_ordinary_i64(v) {
                        out[g as usize].push(v as f64);
                    } else {
                        out[g as usize].push(num::as_float(v, i64::MIN, i64::MAX));
                    }
                }
            }
            (Self::MedFloat(out), GroupAgg::MedFloat(xs, skip_nulls)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &f) in gids.iter().zip(slice) {
                    if !skip_nulls || !f.is_nan() { out[g as usize].push(f); }
                }
            }
            (Self::Cor(out, _), GroupAgg::CorLongLong(xs, ys, _)) => {
                let xslice = &xs[base..base + gids.len()];
                let yslice = &ys[base..base + gids.len()];
                for i in 0..gids.len() {
                    let x = xslice[i];
                    let y = yslice[i];
                    if x != i64::MIN && y != i64::MIN {
                        let xf = if num::is_ordinary_i64(x) {
                            x as f64
                        } else {
                            num::as_float(x, i64::MIN, i64::MAX)
                        };
                        let yf = if num::is_ordinary_i64(y) {
                            y as f64
                        } else {
                            num::as_float(y, i64::MIN, i64::MAX)
                        };
                        out[gids[i] as usize].push(xf, yf);
                    }
                }
            }
            (Self::Cor(out, _), GroupAgg::CorFloatFloat(xs, ys, _)) => {
                let xslice = &xs[base..base + gids.len()];
                let yslice = &ys[base..base + gids.len()];
                for i in 0..gids.len() {
                    out[gids[i] as usize].push(xslice[i], yslice[i]);
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctLong(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    out[g as usize].insert(v as u64);
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctInt(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &v) in gids.iter().zip(slice) {
                    out[g as usize].insert(u64::from(v as u32));
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctSym(xs)) => {
                let slice = &xs[base..base + gids.len()];
                for (&g, &s) in gids.iter().zip(slice) {
                    out[g as usize].insert(u64::from(s.raw_id()));
                }
            }
            (Self::First(out), GroupAgg::First(_)) => {
                for (k, &g) in gids.iter().enumerate() {
                    let slot = &mut out[g as usize];
                    if *slot == NO_ROW {
                        *slot = (base + k) as u32;
                    }
                }
            }
            (Self::Last(out), GroupAgg::Last(_)) => {
                for (k, &g) in gids.iter().enumerate() {
                    out[g as usize] = (base + k) as u32;
                }
            }
            _ => unreachable!(),
        }
    }

    pub(in crate::eval) fn update_block_indexed(&mut self, spec: &GroupAgg<'_>, gids: &[u32], rows: &[usize]) {
        match (self, spec) {
            (Self::Count(out), GroupAgg::Count) => {
                for &g in gids {
                    out[g as usize] += 1;
                }
            }
            (Self::SumLong(out), GroupAgg::SumLong(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let v = xs[r];
                    if v != i64::MIN {
                        let slot = &mut out[g as usize];
                        *slot = slot.wrapping_add(v);
                    }
                }
            }
            (Self::SumInt(out), GroupAgg::SumInt(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let v = xs[r];
                    if v != i32::MIN {
                        let slot = &mut out[g as usize];
                        *slot = slot.wrapping_add(i64::from(v));
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumFloat(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = xs[r];
                    if !f.is_nan() {
                        out[g as usize].push([f]);
                    }
                }
            }
            (Self::Avg(out), GroupAgg::AvgFloat(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = xs[r];
                    if !f.is_nan() {
                        out[g as usize].push([f]);
                    }
                }
            }
            (Self::Avg(out), GroupAgg::AvgLong(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let v = xs[r];
                    if v != i64::MIN {
                        out[g as usize].push([num::as_float(v, i64::MIN, i64::MAX)]);
                    }
                }
            }
            (Self::MinLong(out), GroupAgg::MinLong(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let v = xs[r];
                    if v != i64::MIN {
                        let slot = &mut out[g as usize];
                        if !slot.1 || v < slot.0 {
                            *slot = (v, true);
                        }
                    }
                }
            }
            (Self::MaxLong(out), GroupAgg::MaxLong(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let v = xs[r];
                    if v != i64::MIN {
                        let slot = &mut out[g as usize];
                        if !slot.1 || v > slot.0 {
                            *slot = (v, true);
                        }
                    }
                }
            }
            (Self::MinFloat(out), GroupAgg::MinFloat(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = xs[r];
                    if !f.is_nan() {
                        let slot = &mut out[g as usize];
                        if !slot.1 || f < slot.0 {
                            *slot = (f, true);
                        }
                    }
                }
            }
            (Self::MaxFloat(out), GroupAgg::MaxFloat(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = xs[r];
                    if !f.is_nan() {
                        let slot = &mut out[g as usize];
                        if !slot.1 || f > slot.0 {
                            *slot = (f, true);
                        }
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumMulFloatLong(fs, ls, skip_nan)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = fs[r];
                    let l = num::as_float(ls[r], i64::MIN, i64::MAX);
                    if !f.is_nan() && !l.is_nan() {
                        let p = f * l;
                        if !(*skip_nan && p.is_nan()) {
                            out[g as usize].push([p]);
                        }
                    }
                }
            }
            (Self::SumFloat(out), GroupAgg::SumMulFloatFloat(a, b, skip_nan)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let x = a[r];
                    let y = b[r];
                    if !x.is_nan() && !y.is_nan() {
                        let p = x * y;
                        if !(*skip_nan && p.is_nan()) {
                            out[g as usize].push([p]);
                        }
                    }
                }
            }
            (Self::SumLong(out), GroupAgg::SumMulLongLong(a, b)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let x = a[r];
                    let y = b[r];
                    if x != i64::MIN && y != i64::MIN {
                        let p = x.wrapping_mul(y);
                        if p != i64::MIN {
                            let slot = &mut out[g as usize];
                            *slot = slot.wrapping_add(p);
                        }
                    }
                }
            }
            (Self::Wavg(out), GroupAgg::WavgLongLong(ws, vs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].push_long_pair(ws[r], vs[r], |w, v| [w * v, w]);
                }
            }
            (Self::SumFloat(out), GroupAgg::WsumLongLong(ws, vs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].push_long_pair(ws[r], vs[r], |w, v| [w * v]);
                }
            }
            (Self::Wavg(out), GroupAgg::WavgLongFloat(ws, vs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let w = num::as_float(ws[r], i64::MIN, i64::MAX);
                    let v = vs[r];
                    if !w.is_nan() && !v.is_nan() {
                        out[g as usize].push([w * v, w]);
                    }
                }
            }
            (Self::Var(out, ..), GroupAgg::VarFloat(xs, ..)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].push(xs[r]);
                }
            }
            (Self::Var(out, ..), GroupAgg::VarLong(xs, ..)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].push(num::as_float(xs[r], i64::MIN, i64::MAX));
                }
            }
            (Self::MedFloat(out), GroupAgg::MedFloat(xs, skip_nulls)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let f = xs[r];
                    if !skip_nulls || !f.is_nan() { out[g as usize].push(f); }
                }
            }
            (Self::Cor(out, _), GroupAgg::CorLongLong(xs, ys, _)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let x = xs[r];
                    let y = ys[r];
                    if x != i64::MIN && y != i64::MIN {
                        out[g as usize].push(
                            num::as_float(x, i64::MIN, i64::MAX),
                            num::as_float(y, i64::MIN, i64::MAX),
                        );
                    }
                }
            }
            (Self::Cor(out, _), GroupAgg::CorFloatFloat(xs, ys, _)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].push(xs[r], ys[r]);
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctLong(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].insert(xs[r] as u64);
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctInt(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].insert(u64::from(xs[r] as u32));
                }
            }
            (Self::Distinct(out), GroupAgg::CountDistinctSym(xs)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize].insert(u64::from(xs[r].raw_id()));
                }
            }
            (Self::First(out), GroupAgg::First(_)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    let slot = &mut out[g as usize];
                    if *slot == NO_ROW {
                        *slot = r as u32;
                    }
                }
            }
            (Self::Last(out), GroupAgg::Last(_)) => {
                for (&g, &r) in gids.iter().zip(rows) {
                    out[g as usize] = r as u32;
                }
            }
            _ => unreachable!(),
        }
    }

    /// Merge `other[src_g]` into `self[dst_g]` (in deterministic chunk order).
    #[inline]
    fn merge_slot(&mut self, dst_g: usize, other: &Self, src_g: usize) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => a[dst_g] += b[src_g],
            (Self::SumLong(a), Self::SumLong(b)) | (Self::SumInt(a), Self::SumInt(b)) => {
                a[dst_g] = a[dst_g].wrapping_add(b[src_g]);
            }
            (Self::SumFloat(a), Self::SumFloat(b)) | (Self::Avg(a), Self::Avg(b)) => {
                a[dst_g].combine(b[src_g].clone());
            }
            (Self::MinLong(a), Self::MinLong(b)) => {
                if b[src_g].1 && (!a[dst_g].1 || b[src_g].0 < a[dst_g].0) {
                    a[dst_g] = b[src_g];
                }
            }
            (Self::MaxLong(a), Self::MaxLong(b)) => {
                if b[src_g].1 && (!a[dst_g].1 || b[src_g].0 > a[dst_g].0) {
                    a[dst_g] = b[src_g];
                }
            }
            (Self::MinFloat(a), Self::MinFloat(b)) => {
                if b[src_g].1 && (!a[dst_g].1 || b[src_g].0 < a[dst_g].0) {
                    a[dst_g] = b[src_g];
                }
            }
            (Self::MaxFloat(a), Self::MaxFloat(b)) => {
                if b[src_g].1 && (!a[dst_g].1 || b[src_g].0 > a[dst_g].0) {
                    a[dst_g] = b[src_g];
                }
            }
            (Self::Wavg(a), Self::Wavg(b)) => {
                a[dst_g].combine(b[src_g].clone());
            }
            (Self::Var(a, ..), Self::Var(b, ..)) => {
                a[dst_g].combine(b[src_g].clone());
            }
            (Self::MedFloat(a), Self::MedFloat(b)) => {
                a[dst_g].extend_from_slice(&b[src_g]);
            }
            (Self::Cor(a, _), Self::Cor(b, _)) => {
                a[dst_g].combine(&b[src_g]);
            }
            (Self::Distinct(a), Self::Distinct(b)) => {
                a[dst_g].combine_ref(&b[src_g]);
            }
            (Self::First(a), Self::First(b)) => {
                if a[dst_g] == NO_ROW {
                    a[dst_g] = b[src_g];
                }
            }
            (Self::Last(a), Self::Last(b)) => {
                if b[src_g] != NO_ROW {
                    a[dst_g] = b[src_g];
                }
            }
            _ => unreachable!(),
        }
    }

    pub(in crate::eval) fn merge_direct(&mut self, other: Self) {
        match (self, other) {
            (Self::Count(a), Self::Count(b)) => {
                for (x, y) in a.iter_mut().zip(b) { *x += y; }
            }
            (Self::SumLong(a), Self::SumLong(b)) | (Self::SumInt(a), Self::SumInt(b)) => {
                for (x, y) in a.iter_mut().zip(b) { *x = x.wrapping_add(y); }
            }
            (Self::SumFloat(a), Self::SumFloat(b)) | (Self::Avg(a), Self::Avg(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if !y.is_empty() { x.combine(y); }
                }
            }
            (Self::MinLong(a), Self::MinLong(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y.1 && (!x.1 || y.0 < x.0) { *x = y; }
                }
            }
            (Self::MaxLong(a), Self::MaxLong(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y.1 && (!x.1 || y.0 > x.0) { *x = y; }
                }
            }
            (Self::MinFloat(a), Self::MinFloat(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y.1 && (!x.1 || y.0 < x.0) { *x = y; }
                }
            }
            (Self::MaxFloat(a), Self::MaxFloat(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y.1 && (!x.1 || y.0 > x.0) { *x = y; }
                }
            }
            (Self::Wavg(a), Self::Wavg(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if !y.is_empty() { x.combine(y); }
                }
            }
            (Self::Var(a, ..), Self::Var(b, ..)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if !y.is_empty() { x.combine(y); }
                }
            }
            (Self::MedFloat(a), Self::MedFloat(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if !y.is_empty() { x.extend(y); }
                }
            }
            (Self::Cor(a, _), Self::Cor(b, _)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y.n > 0.0 { x.combine(&y); }
                }
            }
            (Self::Distinct(a), Self::Distinct(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    x.combine(y);
                }
            }
            (Self::First(a), Self::First(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if *x == NO_ROW { *x = y; }
                }
            }
            (Self::Last(a), Self::Last(b)) => {
                for (x, y) in a.iter_mut().zip(b) {
                    if y != NO_ROW { *x = y; }
                }
            }
            _ => unreachable!(),
        }
    }

    /// Append another `AggBuf` whose groups are strictly disjoint from `self`.
    fn append_disjoint(&mut self, other: Self) {
        match (self, other) {
            (Self::Count(a), Self::Count(b))
            | (Self::SumLong(a), Self::SumLong(b))
            | (Self::SumInt(a), Self::SumInt(b)) => a.extend(b),
            (Self::SumFloat(a), Self::SumFloat(b)) | (Self::Avg(a), Self::Avg(b)) => a.extend(b),
            (Self::MinLong(a), Self::MinLong(b)) | (Self::MaxLong(a), Self::MaxLong(b)) => {
                a.extend(b);
            }
            (Self::MinFloat(a), Self::MinFloat(b)) | (Self::MaxFloat(a), Self::MaxFloat(b)) => {
                a.extend(b);
            }
            (Self::Wavg(a), Self::Wavg(b)) => a.extend(b),
            (Self::Var(a, ..), Self::Var(b, ..)) => a.extend(b),
            (Self::MedFloat(a), Self::MedFloat(b)) => a.extend(b),
            (Self::Cor(a, _), Self::Cor(b, _)) => a.extend(b),
            (Self::Distinct(a), Self::Distinct(b)) => a.extend(b),
            (Self::First(a), Self::First(b)) | (Self::Last(a), Self::Last(b)) => a.extend(b),
            _ => unreachable!(),
        }
    }

    pub(in crate::eval) fn finish(self, spec: &GroupAgg<'_>, order: &[usize]) -> Column {
        match (self, spec) {
            (Self::First(v), GroupAgg::First(col)) | (Self::Last(v), GroupAgg::Last(col)) => {
                let rows: Vec<usize> = order.iter().map(|&g| v[g] as usize).collect();
                col.select_rows(&rows)
            }
            (other, _) => other.finish_value_only(order),
        }
    }

    pub(in crate::eval) fn finish_value_only(self, order: &[usize]) -> Column {
        match self {
            Self::Count(v) | Self::SumLong(v) => {
                Column::Longs(order.iter().map(|&g| v[g]).collect())
            }
            Self::SumInt(v) => {
                let vals = order.iter().map(|&g| v[g]).collect();
                num::column_i(6, vals)
            }
            Self::SumFloat(v) => {
                Column::Floats(order.iter().map(|&g| num::canonical(v[g].clone().finish().0)).collect())
            }
            Self::Avg(v) => Column::Floats(
                order
                    .iter()
                    .map(|&g| {
                        let (sum, n) = v[g].clone().finish();
                        if n == 0 { f64::NAN } else { num::canonical(sum / n as f64) }
                    })
                    .collect(),
            ),
            Self::MinLong(v) => {
                Column::Longs(order.iter().map(|&g| if v[g].1 { v[g].0 } else { i64::MAX }).collect())
            }
            Self::MaxLong(v) => {
                Column::Longs(order.iter().map(|&g| if v[g].1 { v[g].0 } else { i64::MIN + 1 }).collect())
            }
            Self::MinFloat(v) => Column::Floats(
                order
                    .iter()
                    .map(|&g| num::canonical(if v[g].1 { v[g].0 } else { f64::INFINITY }))
                    .collect(),
            ),
            Self::MaxFloat(v) => Column::Floats(
                order
                    .iter()
                    .map(|&g| num::canonical(if v[g].1 { v[g].0 } else { f64::NEG_INFINITY }))
                    .collect(),
            ),
            Self::Wavg(v) => Column::Floats(
                order
                    .iter()
                    .map(|&g| {
                        let ([total, weight], _) = v[g].clone().totals();
                        num::canonical(total / weight)
                    })
                    .collect(),
            ),
            Self::Var(v, sample, sqrt) => Column::Floats(
                order
                    .iter()
                    .map(|&g| v[g].finish(sample, sqrt))
                    .collect(),
            ),
            Self::MedFloat(mut v) => {
                let mut ordered: Vec<Vec<f64>> =
                    order.iter().map(|&g| std::mem::take(&mut v[g])).collect();
                let threads = pool::query_threads(0);
                let median_vec = |xs: &mut [f64]| -> f64 {
                    let n = xs.len();
                    if n == 0 {
                        return f64::NAN;
                    }
                    let mid = n / 2;
                    let (left, &mut hi, _) =
                        xs.select_nth_unstable_by(mid, |a, b| num::float_order_exact(*a, *b));
                    let m = if n % 2 == 1 {
                        hi
                    } else {
                        let lo = left
                            .iter()
                            .copied()
                            .max_by(|a, b| num::float_order_exact(*a, *b))
                            .unwrap();
                        (lo + hi) / 2.0
                    };
                    num::canonical(m)
                };
                if threads > 1 && ordered.len() >= 512 {
                    let ptr = ordered.as_mut_ptr() as usize;
                    let len = ordered.len();
                    let parts = pool::map_chunks(len, 64, 256, threads, |r| {
                        // SAFETY: `map_chunks` hands disjoint ranges `r` within `0..len`.
                        let slice = unsafe {
                            std::slice::from_raw_parts_mut((ptr as *mut Vec<f64>).add(r.start), r.len())
                        };
                        slice.iter_mut().map(|g| median_vec(g)).collect::<Vec<f64>>()
                    });
                    let mut out = Vec::with_capacity(len);
                    for p in parts {
                        out.extend(p);
                    }
                    Column::Floats(out.into())
                } else {
                    Column::Floats(ordered.iter_mut().map(|g| median_vec(g)).collect())
                }
            }
            Self::Cor(v, squared) => {
                Column::Floats(order.iter().map(|&g| v[g].finish(squared)).collect())
            }
            Self::Distinct(v) => {
                Column::Longs(order.iter().map(|&g| v[g].len() as i64).collect())
            }
            Self::First(_) | Self::Last(_) => unreachable!(),
        }
    }
}

/// Extract active indices from a bitset in ascending ID order.
pub(in crate::eval) fn active_ids(seen: &[u64]) -> Vec<usize> {
    let mut ids = Vec::new();
    for (w, &bits) in seen.iter().enumerate() {
        let mut m = bits;
        let base = w << 6;
        while m != 0 {
            ids.push(base + m.trailing_zeros() as usize);
            m &= m - 1;
        }
    }
    ids
}

#[inline(always)]
pub(in crate::eval) fn mark_seen(seen: &mut [u64], idx: usize) {
    let w = idx >> 6;
    let bit = 1u64 << (idx & 63);
    if (seen[w] & bit) == 0 {
        seen[w] |= bit;
    }
}

/// Whether `domain` is symbol-backed, compact, has no empty symbol, and has no
/// duplicate symbol spellings so ordinals `0..len` map 1-to-1 to distinct
/// non-empty symbols (with slot `0` reserved for `i32::MIN` / out-of-range).
pub(in crate::eval) fn enum_domain_is_direct(domain: &Domain) -> bool {
    if domain.uses_ordinals() || domain.symbols.len() + 1 > DIRECT_SYM_LIMIT {
        return false;
    }
    let n = domain.symbols.len();
    if n == 0 {
        return true;
    }
    let max_id = Sym::max_id();
    if max_id <= DIRECT_SYM_LIMIT {
        let mut seen = vec![0u64; max_id.div_ceil(64)];
        for &s in &domain.symbols {
            if s.is_empty() {
                return false;
            }
            let id = s.raw_id() as usize;
            let w = id >> 6;
            let bit = 1u64 << (id & 63);
            if (seen[w] & bit) != 0 {
                return false;
            }
            seen[w] |= bit;
        }
        true
    } else {
        let mut ids: Vec<u32> = Vec::with_capacity(n);
        for &s in &domain.symbols {
            if s.is_empty() {
                return false;
            }
            ids.push(s.raw_id());
        }
        ids.sort_unstable();
        ids.windows(2).all(|w| w[0] != w[1])
    }
}

#[inline(always)]
pub(in crate::eval) fn enum_slot_sym(domain: &Domain, slot: usize) -> Sym {
    if slot == 0 {
        Sym::new("")
    } else {
        domain.symbols[slot - 1]
    }
}

/// Dedicated ultra-fast parallel path for `select sum qty by enum_sym`.
pub(in crate::eval) fn run_direct_enum_sum_long_parts(
    ords: &[i32],
    qtys: &[i64],
    rows: Option<&[usize]>,
    len: usize,
    domain_slots: usize,
    threads: usize,
) -> (Vec<i64>, Vec<u64>) {
    let words = domain_slots.div_ceil(64);
    let limit = (domain_slots - 1) as u32;
    let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
        let mut sums = vec![0i64; domain_slots];
        let mut seen = vec![0u64; words];
        match rows {
            None => {
                for (&o, &q) in ords[r.clone()].iter().zip(&qtys[r]) {
                    let u = o as u32;
                    let idx = if u < limit { (u + 1) as usize } else { 0 };
                    mark_seen(&mut seen, idx);
                    let add = if q == i64::MIN { 0 } else { q };
                    sums[idx] = sums[idx].wrapping_add(add);
                }
            }
            Some(remapped) => {
                for (&o, &orig) in ords[r.clone()].iter().zip(&remapped[r]) {
                    let u = o as u32;
                    let idx = if u < limit { (u + 1) as usize } else { 0 };
                    mark_seen(&mut seen, idx);
                    let q = qtys[orig];
                    let add = if q == i64::MIN { 0 } else { q };
                    sums[idx] = sums[idx].wrapping_add(add);
                }
            }
        }
        (sums, seen)
    });
    let mut iter = parts.into_iter();
    let (mut sums, mut seen) = iter.next().unwrap();
    for (s, b) in iter {
        for (dst, src) in sums.iter_mut().zip(s) {
            *dst = dst.wrapping_add(src);
        }
        for (dst, src) in seen.iter_mut().zip(b) {
            *dst |= src;
        }
    }
    (sums, seen)
}

/// Replay the lexical key order of an unchanged symbol column. The
/// quantities can be completely different on each call.
fn sum_known_symbols<T: Copy + Into<i64> + Sync>(
    syms: &[Sym], span: SymSpan, qtys: &[T], order: &[Sym], threads: usize,
) -> (Vec<Sym>, Vec<i64>) {
    let parts = pool::map_chunks(syms.len(), 64, 65_536, threads, |r| {
        let mut sums = vec![0i64; span.slots];
        let keys = &syms[r.clone()];
        let values = &qtys[r];
        if span.slots <= 64 {
            // Independent lanes for repeated updates to just a few keys.
            let mut lanes = [[0i64; 64]; 4];
            for (i, (&s, &q)) in keys.iter().zip(values).enumerate() {
                let sum = &mut lanes[i % 4][span.slot(s) as usize];
                let q = q.into();
                *sum = sum.wrapping_add(if q == i64::MIN { 0 } else { q });
            }
            for lane in &lanes {
                for (dst, &src) in sums.iter_mut().zip(lane) {
                    *dst = dst.wrapping_add(src);
                }
            }
        } else {
            for (&s, &q) in keys.iter().zip(values) {
                let sum = &mut sums[span.slot(s) as usize];
                let q = q.into();
                *sum = sum.wrapping_add(if q == i64::MIN { 0 } else { q });
            }
        }
        sums
    });
    let mut parts = parts.into_iter();
    let mut sums = parts.next().unwrap();
    for part in parts {
        for (dst, src) in sums.iter_mut().zip(part) {
            *dst = dst.wrapping_add(src);
        }
    }
    let out = order.iter().map(|&s| sums[span.slot(s) as usize]).collect();
    (order.to_vec(), out)
}

/// Single `sum` over a directly indexable symbol key.
fn run_direct_sym_sum_long(
    symbols: &crate::Items<Sym>,
    span: SymSpan,
    qtys: &crate::Items<i64>,
    rows: Option<&[usize]>,
    len: usize,
    threads: usize,
) -> (Vec<Sym>, Vec<i64>) {
    let syms = &symbols[..];
    let domain = span.slots;
    // Sampling only chooses the loop. Check every key before reducing
    // an entire run, even on columns with a parted attribute.
    let runs = rows.is_none() && len >= 1024 && syms[..32].iter().all(|&s| s == syms[0]);
    let reusable = rows.is_none() && !runs && domain <= len / 4
        && len == syms.len() && len == qtys.len();
    if reusable && let Some(order) = symbols.symbol_order() {
        let span = if order.len() <= 64 { SymSpan::for_column(order) } else { span };
        return match qtys.existing_unsigned_scan() {
            Some(bytes) => sum_known_symbols(syms, span, bytes, order, threads),
            None => sum_known_symbols(syms, span, &qtys[..], order, threads),
        };
    }
    let qtys = &qtys[..];
    let words = domain.div_ceil(64);
    let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
        let mut sums = vec![0i64; domain];
        let mut seen = vec![0u64; words];
        if runs {
            for (keys, values) in syms[r.clone()].chunks(64).zip(qtys[r].chunks(64)) {
                let first = keys[0];
                if keys.iter().fold(0, |bits, s| bits | (s.raw_id() ^ first.raw_id())) == 0 {
                    let id = span.slot(first) as usize;
                    mark_seen(&mut seen, id);
                    sums[id] = sums[id].wrapping_add(ops::reduce::sum_long_chunk(values));
                } else {
                    for (&s, &q) in keys.iter().zip(values) {
                        let id = span.slot(s) as usize;
                        mark_seen(&mut seen, id);
                        sums[id] = sums[id].wrapping_add(if q == i64::MIN { 0 } else { q });
                    }
                }
            }
            return (sums, seen);
        }
        // A single register can track presence for tiny symbol domains.
        // This removes a dependent bitset lookup on every input row.
        if rows.is_none() && words == 1 {
            let mut mask = 0u64;
            for (&sym, &qty) in syms[r.clone()].iter().zip(&qtys[r]) {
                let id = span.slot(sym) as usize;
                mask |= 1u64 << id;
                sums[id] = sums[id].wrapping_add(if qty == i64::MIN { 0 } else { qty });
            }
            seen[0] = mask;
            return (sums, seen);
        }
        match rows {
            None => {
                for (&s, &q) in syms[r.clone()].iter().zip(&qtys[r]) {
                    let idx = span.slot(s) as usize;
                    mark_seen(&mut seen, idx);
                    let add = if q == i64::MIN { 0 } else { q };
                    sums[idx] = sums[idx].wrapping_add(add);
                }
            }
            Some(remapped) => {
                for (&s, &orig) in syms[r.clone()].iter().zip(&remapped[r]) {
                    let idx = span.slot(s) as usize;
                    mark_seen(&mut seen, idx);
                    let q = qtys[orig];
                    let add = if q == i64::MIN { 0 } else { q };
                    sums[idx] = sums[idx].wrapping_add(add);
                }
            }
        }
        (sums, seen)
    });
    let mut iter = parts.into_iter();
    let (mut sums, mut seen) = iter.next().unwrap();
    for (s, b) in iter {
        for (dst, src) in sums.iter_mut().zip(s) {
            *dst = dst.wrapping_add(src);
        }
        for (dst, src) in seen.iter_mut().zip(b) {
            *dst |= src;
        }
    }
    let mut ids = active_ids(&seen);
    ids.sort_unstable_by_key(|&a| span.symbol(a as u32));
    let out_syms: Vec<Sym> = ids.iter().map(|&id| span.symbol(id as u32)).collect();
    let out_sums: Vec<i64> = ids.iter().map(|&id| sums[id]).collect();
    if reusable {
        symbols.remember_symbol_order(&out_syms);
    }
    (out_syms, out_sums)
}

/// Dedicated ultra-fast parallel path for `select avg px by sym`.
fn run_direct_sym_avg_float(
    syms: &[Sym],
    span: SymSpan,
    px: &[f64],
    rows: Option<&[usize]>,
    len: usize,
    threads: usize,
) -> (Vec<Sym>, Vec<f64>) {
    let domain = span.slots;
    let words = domain.div_ceil(64);
    let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
        let mut stats = vec![FloatSums::<1>::default(); domain];
        let mut seen = vec![0u64; words];
        match rows {
            None => {
                for (&s, &f) in syms[r.clone()].iter().zip(&px[r]) {
                    let idx = span.slot(s) as usize;
                    mark_seen(&mut seen, idx);
                    if !f.is_nan() {
                        stats[idx].push([f]);
                    }
                }
            }
            Some(remapped) => {
                for (&s, &orig) in syms[r.clone()].iter().zip(&remapped[r]) {
                    let idx = span.slot(s) as usize;
                    mark_seen(&mut seen, idx);
                    let f = px[orig];
                    if !f.is_nan() {
                        stats[idx].push([f]);
                    }
                }
            }
        }
        (stats, seen)
    });
    let mut iter = parts.into_iter();
    let (mut stats, mut seen) = iter.next().unwrap();
    for (st, b) in iter {
        for (dst, src) in stats.iter_mut().zip(st) {
            if !src.is_empty() {
                dst.combine(src);
            }
        }
        for (dst, src) in seen.iter_mut().zip(b) {
            *dst |= src;
        }
    }
    let mut ids = active_ids(&seen);
    ids.sort_unstable_by_key(|&a| span.symbol(a as u32));
    let out_syms: Vec<Sym> = ids.iter().map(|&id| span.symbol(id as u32)).collect();
    let out_avg: Vec<f64> = ids
        .iter()
        .map(|&id| {
            let (s, n) = stats[id].clone().finish();
            if n == 0 { f64::NAN } else { num::canonical(s / n as f64) }
        })
        .collect();
    (out_syms, out_avg)
}

/// Direct-indexed key extractor for Tier 1 (compact domains).
pub(in crate::eval) enum DirectKey<'a> {
    Sym(&'a [Sym], SymSpan),
    Enum(&'a Arc<Domain>, &'a [i32], usize),
    Bool(&'a [bool]),
    Byte(&'a [u8]),
    DenseInt(&'a [i32], i32, usize),
    DenseLong(&'a [i64], i64, usize),
}

impl<'a> DirectKey<'a> {
    pub(in crate::eval) fn try_from(col: &'a Column) -> Option<Self> {
        match col {
            Column::Symbols(xs) => {
                let span = xs.sym_span();
                (span.slots <= DIRECT_SYM_LIMIT).then_some(Self::Sym(xs, span))
            }
            Column::Enums(domain, ords) if enum_domain_is_direct(domain) => {
                Some(Self::Enum(domain, ords, domain.symbols.len() + 1))
            }
            Column::Bools(xs) => Some(Self::Bool(xs)),
            Column::Bytes(xs) | Column::Chars(xs) => Some(Self::Byte(xs)),
            Column::Ints(xs)
            | Column::Dates(xs)
            | Column::Months(xs)
            | Column::Minutes(xs)
            | Column::Seconds(xs)
            | Column::Times(xs) => {
                if xs.len() < 256 {
                    return None;
                }
                let (mut lo, mut hi) = (i32::MAX, i32::MIN);
                for &v in xs.iter() {
                    if v != i32::MIN {
                        if v < lo { lo = v; }
                        if v > hi { hi = v; }
                    }
                }
                if lo > hi {
                    return Some(Self::DenseInt(xs, 0, 1));
                }
                let span = (i64::from(hi) - i64::from(lo) + 2) as usize;
                (span <= DIRECT_INT_LIMIT).then_some(Self::DenseInt(xs, lo, span))
            }
            Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs) => {
                if xs.len() < 256 {
                    return None;
                }
                let threads = pool::query_threads(0);
                let (lo, hi) = if threads > 1 && xs.len() >= 131_072 {
                    let parts = pool::map_chunks(xs.len(), 64, 65_536, threads, |r| {
                        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                        for &v in &xs[r] {
                            if v != i64::MIN {
                                if v < lo { lo = v; }
                                if v > hi { hi = v; }
                            }
                        }
                        (lo, hi)
                    });
                    parts.into_iter().fold((i64::MAX, i64::MIN), |(l0, h0), (l1, h1)| (l0.min(l1), h0.max(h1)))
                } else {
                    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                    for &v in xs.iter() {
                        if v != i64::MIN {
                            if v < lo { lo = v; }
                            if v > hi { hi = v; }
                        }
                    }
                    (lo, hi)
                };
                if lo > hi {
                    return Some(Self::DenseLong(xs, 0, 1));
                }
                let span = hi.checked_sub(lo)?.checked_add(2)?;
                usize::try_from(span)
                    .ok()
                    .filter(|&s| s <= DIRECT_INT_LIMIT)
                    .map(|s| Self::DenseLong(xs, lo, s))
            }
            _ => None,
        }
    }

    pub(in crate::eval) fn domain(&self) -> usize {
        match *self {
            Self::Sym(_, span) => span.slots,
            Self::Enum(_, _, d) | Self::DenseInt(_, _, d) | Self::DenseLong(_, _, d) => d,
            Self::Bool(_) => 2,
            Self::Byte(_) => 256,
        }
    }

    pub(in crate::eval) fn fill_block(&self, base: usize, gids: &mut [u32], seen: &mut [u64]) {
        let len = gids.len();
        match *self {
            Self::Sym(xs, span) if seen.len() == 1 => {
                let mut mask = seen[0];
                for (dst, &s) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = span.slot(s);
                    mask |= 1u64 << *dst;
                }
                seen[0] = mask;
            }
            Self::Sym(xs, span) => {
                for (dst, &s) in gids.iter_mut().zip(&xs[base..base + len]) {
                    let id = span.slot(s);
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
            Self::Enum(_, ords, dom) => {
                let limit = (dom - 1) as u32;
                for (dst, &o) in gids.iter_mut().zip(&ords[base..base + len]) {
                    let u = o as u32;
                    let id = if u < limit { u + 1 } else { 0 };
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
            Self::Bool(xs) => {
                for (dst, &b) in gids.iter_mut().zip(&xs[base..base + len]) {
                    let id = u32::from(b);
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
            Self::Byte(xs) => {
                for (dst, &b) in gids.iter_mut().zip(&xs[base..base + len]) {
                    let id = u32::from(b);
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
            Self::DenseInt(xs, lo, _) => {
                for (dst, &v) in gids.iter_mut().zip(&xs[base..base + len]) {
                    let id = if v == i32::MIN { 0 } else { (i64::from(v) - i64::from(lo) + 1) as u32 };
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
            Self::DenseLong(xs, lo, _) => {
                for (dst, &v) in gids.iter_mut().zip(&xs[base..base + len]) {
                    let id = if v == i64::MIN { 0 } else { (v - lo + 1) as u32 };
                    *dst = id;
                    mark_seen(seen, id as usize);
                }
            }
        }
    }

    pub(in crate::eval) fn fill_ids_only(&self, base: usize, gids: &mut [u32]) {
        let len = gids.len();
        match *self {
            Self::Sym(xs, span) => {
                for (dst, &s) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = span.slot(s);
                }
            }
            Self::Enum(_, ords, dom) => {
                let limit = (dom - 1) as u32;
                for (dst, &o) in gids.iter_mut().zip(&ords[base..base + len]) {
                    let u = o as u32;
                    *dst = if u < limit { u + 1 } else { 0 };
                }
            }
            Self::Bool(xs) => {
                for (dst, &b) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = u32::from(b);
                }
            }
            Self::Byte(xs) => {
                for (dst, &b) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = u32::from(b);
                }
            }
            Self::DenseInt(xs, lo, _) => {
                for (dst, &v) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = if v == i32::MIN { 0 } else { (i64::from(v) - i64::from(lo) + 1) as u32 };
                }
            }
            Self::DenseLong(xs, lo, _) => {
                for (dst, &v) in gids.iter_mut().zip(&xs[base..base + len]) {
                    *dst = if v == i64::MIN { 0 } else { (v - lo + 1) as u32 };
                }
            }
        }
    }

    /// Rank table mapping direct ID -> dense ascending q-order rank.
    /// Non-symbol keys are already ordered by their direct ID (`None` = identity).
    fn sym_rank_table(&self, active_sub_ids: &[u32]) -> Option<Vec<u32>> {
        match *self {
            Self::Sym(_, span) => {
                let domain = span.slots;
                let mut uniq = active_sub_ids.to_vec();
                uniq.sort_unstable();
                uniq.dedup();
                uniq.sort_unstable_by_key(|&a| span.symbol(a));
                let mut rank = vec![0u32; domain];
                for (r, &id) in uniq.iter().enumerate() {
                    rank[id as usize] = r as u32;
                }
                Some(rank)
            }
            Self::Enum(domain, _, slots) => {
                let mut uniq = active_sub_ids.to_vec();
                uniq.sort_unstable();
                uniq.dedup();
                uniq.sort_unstable_by(|&a, &b| {
                    enum_slot_sym(domain, a as usize).cmp(&enum_slot_sym(domain, b as usize))
                });
                let mut rank = vec![0u32; slots];
                for (r, &id) in uniq.iter().enumerate() {
                    rank[id as usize] = r as u32;
                }
                Some(rank)
            }
            _ => None,
        }
    }

    pub(in crate::eval) fn materialize_from_ids(&self, orig_col: &Column, ids: &[usize]) -> Column {
        match *self {
            Self::Sym(_, span) => Column::Symbols(ids.iter().map(|&id| span.symbol(id as u32)).collect()),
            Self::Enum(domain, _, _) => Column::Enums(
                Arc::clone(domain),
                ids.iter()
                    .map(|&id| if id == 0 { i32::MIN } else { (id - 1) as i32 })
                    .collect(),
            ),
            Self::Bool(_) => Column::Bools(ids.iter().map(|&id| id != 0).collect()),
            Self::Byte(_) => {
                let vals: Vec<u8> = ids.iter().map(|&id| id as u8).collect();
                match orig_col {
                    Column::Chars(_) => Column::Chars(vals.into()),
                    _ => Column::Bytes(vals.into()),
                }
            }
            Self::DenseInt(_, lo, _) => {
                let vals: Vec<i64> = ids
                    .iter()
                    .map(|&id| if id == 0 { i64::MIN } else { i64::from(lo) + (id as i64 - 1) })
                    .collect();
                num::column_i(orig_col.type_code(), vals)
            }
            Self::DenseLong(_, lo, _) => {
                let vals: Vec<i64> = ids
                    .iter()
                    .map(|&id| if id == 0 { i64::MIN } else { lo + (id as i64 - 1) })
                    .collect();
                num::column_i(orig_col.type_code(), vals)
            }
        }
    }

    pub(in crate::eval) fn build_sorted_ids_and_col(&self, orig_col: &Column, seen: &[u64]) -> (Vec<usize>, Column) {
        let mut ids = active_ids(seen);
        match *self {
            Self::Sym(_, span) => {
                ids.sort_unstable_by_key(|&a| span.symbol(a as u32));
            }
            Self::Enum(domain, _, _) => {
                ids.sort_unstable_by(|&a, &b| {
                    enum_slot_sym(domain, a).cmp(&enum_slot_sym(domain, b))
                });
            }
            _ => {}
        }
        let col = self.materialize_from_ids(orig_col, &ids);
        (ids, col)
    }
}

/// Extract a single exact 64-bit key representation for Tier 2 `FlatGroupTable`.
enum Key64<'a> {
    Sym(&'a [Sym]),
    EnumSym(&'a [Sym], &'a [i32], u32),
    Long(&'a [i64]),
    Int(&'a [i32]),
    Short(&'a [i16]),
    Byte(&'a [u8]),
    Bool(&'a [bool]),
    Float(&'a [f64]),
    Real(&'a [f32]),
}

impl<'a> Key64<'a> {
    fn from_col(c: &'a Column) -> Option<Self> {
        Some(match c {
            Column::Symbols(v) => Self::Sym(v),
            Column::Enums(domain, ords) if !domain.uses_ordinals() => {
                Self::EnumSym(&domain.symbols, ords, Sym::new("").raw_id())
            }
            Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => Self::Long(v),
            Column::Ints(v)
            | Column::Months(v)
            | Column::Dates(v)
            | Column::Minutes(v)
            | Column::Seconds(v)
            | Column::Times(v) => Self::Int(v),
            Column::Shorts(v) => Self::Short(v),
            Column::Bytes(v) | Column::Chars(v) => Self::Byte(v),
            Column::Bools(v) => Self::Bool(v),
            Column::Floats(v) | Column::Datetimes(v) => Self::Float(v),
            Column::Reals(v) => Self::Real(v),
            _ => return None,
        })
    }

    fn fits_u32(&self) -> bool {
        matches!(
            self,
            Self::Sym(_)
                | Self::EnumSym(..)
                | Self::Int(_)
                | Self::Short(_)
                | Self::Byte(_)
                | Self::Bool(_)
                | Self::Real(_)
        )
    }

    #[inline(always)]
    fn at_u64(&self, row: usize) -> u64 {
        match *self {
            Self::Sym(v) => u64::from(v[row].raw_id()),
            Self::EnumSym(syms, ords, empty_id) => {
                let u = ords[row] as u32 as usize;
                u64::from(if u < syms.len() { syms[u].raw_id() } else { empty_id })
            }
            Self::Long(v) => v[row] as u64,
            Self::Int(v) => v[row] as u32 as u64,
            Self::Short(v) => v[row] as u16 as u64,
            Self::Byte(v) => u64::from(v[row]),
            Self::Bool(v) => u64::from(v[row]),
            Self::Float(v) => {
                let f = v[row];
                if f.is_nan() { u64::MAX } else if f == 0.0 { 0 } else { float_to_ord_u64(f) }
            }
            Self::Real(v) => {
                let f = v[row];
                if f.is_nan() { u64::from(u32::MAX) } else if f == 0.0 { 0 } else { u64::from(f.to_bits()) }
            }
        }
    }
}

/// Packs one 64-bit key or two 32-bit keys into a single `u64` word.
enum WordPack<'a> {
    Single(Key64<'a>),
    Pair(Key64<'a>, Key64<'a>),
}

impl<'a> WordPack<'a> {
    #[inline(always)]
    fn at(&self, row: usize) -> u64 {
        match self {
            Self::Single(k) => k.at_u64(row),
            Self::Pair(a, b) => (a.at_u64(row) << 32) | (b.at_u64(row) & 0xffff_ffff),
        }
    }
}

fn pack_key_words<'a>(by_cols: &'a [(String, Column)]) -> Option<Vec<WordPack<'a>>> {
    let mut words = Vec::with_capacity(4);
    let mut pending_u32: Option<Key64<'a>> = None;
    for (_, col) in by_cols {
        let k = Key64::from_col(col)?;
        if k.fits_u32() {
            if let Some(prev) = pending_u32.take() {
                words.push(WordPack::Pair(prev, k));
            } else {
                pending_u32 = Some(k);
            }
        } else {
            words.push(WordPack::Single(k));
        }
    }
    if let Some(prev) = pending_u32 {
        words.push(WordPack::Single(prev));
    }
    (1..=4).contains(&words.len()).then_some(words)
}

/// Parallel Tier 2 flat-hash grouped aggregation for packed keys (`u64`, `u128`,
/// `[u64; 3]`, `[u64; 4]`). Automatically switches to lock-free hash-partitioned
/// parallel aggregation on high-cardinality inputs to eliminate sequential merge.
fn run_flat_hash<K: FlatKey + Send + Sync>(
    len: usize,
    rows: Option<&[usize]>,
    aggs: &[GroupAgg<'_>],
    threads: usize,
    key_at: impl Fn(usize) -> K + Sync,
) -> (Vec<usize>, Vec<AggBuf>) {
    if threads > 1
        && len >= 65_536
        && len <= u32::MAX as usize
        && crate::memory::fits_scratch(len.saturating_mul(size_of::<(K, u32)>() + 8))
    {
        let sample_n = len.min(2048);
        let mut sample_tbl = FlatGroupTable::<K>::with_capacity(256);
        let mut sample_groups = 0usize;
        for i in 0..sample_n {
            if sample_tbl.insert_or_get(key_at(i)).1 {
                sample_groups += 1;
            }
        }
        if sample_groups >= 128 {
            return run_flat_hash_partitioned(len, rows, aggs, threads, sample_groups, &key_at);
        }
    }
    run_flat_hash_merge(len, rows, aggs, threads, key_at)
}

/// Hash-partitioned parallel Tier 2 aggregation: scatters `(key, local_row)` into
/// `P` disjoint hash partitions in row order, then aggregates each partition
/// independently in parallel with zero cross-partition merge.
fn run_flat_hash_partitioned<K: FlatKey + Send + Sync>(
    len: usize,
    rows: Option<&[usize]>,
    aggs: &[GroupAgg<'_>],
    threads: usize,
    sample_groups: usize,
    key_at: &(impl Fn(usize) -> K + Sync),
) -> (Vec<usize>, Vec<AggBuf>) {
    let p_count = (threads * 4).clamp(8, 64).next_power_of_two();
    let p_bits = p_count.trailing_zeros();
    let shift = 64 - p_bits;

    // Pass 1: parallel scatter in strictly ascending row order per thread.
    let thread_buckets: Vec<Vec<Vec<(K, u32)>>> = pool::map_chunks(len, 64, 32_768, threads, |r| {
        let est_per_b = (r.len() / p_count).saturating_add(16);
        let mut buckets: Vec<Vec<(K, u32)>> =
            (0..p_count).map(|_| Vec::with_capacity(est_per_b)).collect();
        for local in r {
            let key = key_at(local);
            let h = key.flat_hash64();
            let p = (h >> shift) as usize;
            buckets[p].push((key, local as u32));
        }
        buckets
    });

    // Pass 2: each partition aggregates its strictly disjoint keys in parallel,
    // visiting thread chunks in ascending order so First/Last/FloatSums order is exact.
    let est_total_groups = if sample_groups >= 1800 {
        len
    } else {
        (len * sample_groups / 2048).max(p_count * 16)
    };
    let est_per_part = (est_total_groups / p_count).max(64);
    let buckets_ref = &thread_buckets;
    let part_results: Vec<(Vec<usize>, Vec<AggBuf>)> = pool::collect_parallel(p_count, |p| {
        let mut table = FlatGroupTable::<K>::with_capacity(est_per_part);
        let mut reps: Vec<usize> = Vec::with_capacity(est_per_part);
        let mut bufs: Vec<AggBuf> = aggs.iter().map(|a| AggBuf::new_sized(a, 0)).collect();
        let mut gids = [0u32; BLOCK];
        let mut src_rows = [0usize; BLOCK];
        for tb in buckets_ref {
            let items = &tb[p];
            let mut pos = 0;
            while pos < items.len() {
                let b_len = (items.len() - pos).min(BLOCK);
                let slice = &items[pos..pos + b_len];
                for k in 0..b_len {
                    let (key, local_u32) = slice[k];
                    let local = local_u32 as usize;
                    let (g, is_new) = table.insert_or_get(key);
                    if is_new {
                        reps.push(local);
                    }
                    gids[k] = g as u32;
                    src_rows[k] = match rows {
                        None => local,
                        Some(remapped) => remapped[local],
                    };
                }
                let ng = reps.len();
                for (buf, spec) in bufs.iter_mut().zip(aggs) {
                    buf.ensure_len(ng);
                    buf.update_block_indexed(spec, &gids[..b_len], &src_rows[..b_len]);
                }
                pos += b_len;
            }
        }
        (reps, bufs)
    });

    let total_groups: usize = part_results.iter().map(|(r, _)| r.len()).sum();
    let mut all_reps = Vec::with_capacity(total_groups);
    let mut iter = part_results.into_iter();
    let (first_reps, mut all_bufs) = iter.next().unwrap();
    all_reps.extend(first_reps);
    for (reps, bufs) in iter {
        all_reps.extend(reps);
        for (dst, src) in all_bufs.iter_mut().zip(bufs) {
            dst.append_disjoint(src);
        }
    }
    (all_reps, all_bufs)
}

fn run_flat_hash_merge<K: FlatKey + Send>(
    len: usize,
    rows: Option<&[usize]>,
    aggs: &[GroupAgg<'_>],
    threads: usize,
    key_at: impl Fn(usize) -> K + Sync,
) -> (Vec<usize>, Vec<AggBuf>) {
    let parts = pool::map_chunks(len, 64, 65_536, threads, |r| {
        let mut table = FlatGroupTable::<K>::with_capacity(64);
        let mut reps: Vec<usize> = Vec::with_capacity(64);
        let mut keys_list: Vec<K> = Vec::with_capacity(64);
        let mut bufs: Vec<AggBuf> = aggs.iter().map(|a| AggBuf::new_sized(a, 0)).collect();
        let mut gids = [0u32; BLOCK];
        let mut pos = r.start;
        while pos < r.end {
            let b_len = (r.end - pos).min(BLOCK);
            for (k, slot) in gids[..b_len].iter_mut().enumerate() {
                let local = pos + k;
                let key = key_at(local);
                let (g, is_new) = table.insert_or_get(key);
                if is_new {
                    reps.push(local);
                    keys_list.push(key);
                }
                *slot = g as u32;
            }
            let ng = reps.len();
            for (buf, spec) in bufs.iter_mut().zip(aggs) {
                buf.ensure_len(ng);
                match rows {
                    None => buf.update_block_contig(spec, &gids[..b_len], pos),
                    Some(remapped) => {
                        buf.update_block_indexed(spec, &gids[..b_len], &remapped[pos..pos + b_len]);
                    }
                }
            }
            pos += b_len;
        }
        (table, reps, keys_list, bufs)
    });

    let mut iter = parts.into_iter();
    let (mut master_table, mut master_reps, _, mut master_bufs) = iter.next().unwrap();
    for (_, reps, keys_list, bufs) in iter {
        let n_local = reps.len();
        let mut remap = Vec::with_capacity(n_local);
        for (i, &key) in keys_list.iter().enumerate() {
            let (dst_g, is_new) = master_table.insert_or_get(key);
            if is_new {
                master_reps.push(reps[i]);
            }
            remap.push(dst_g);
        }
        let ng = master_reps.len();
        for (dst_buf, src_buf) in master_bufs.iter_mut().zip(&bufs) {
            dst_buf.ensure_len(ng);
            for (src_g, &dst_g) in remap.iter().enumerate() {
                dst_buf.merge_slot(dst_g, src_buf, src_g);
            }
        }
    }
    (master_reps, master_bufs)
}

fn rank_sym_keys(reps: &[usize], sym_at: impl Fn(usize) -> Sym) -> Vec<u64> {
    let domain = Sym::max_id();
    if domain <= 1_048_576 {
        let mut seen = vec![0u64; domain.div_ceil(64)];
        let mut uniq = Vec::new();
        for &r in reps {
            let s = sym_at(r);
            let id = s.raw_id() as usize;
            let w = id >> 6;
            let bit = 1u64 << (id & 63);
            if (seen[w] & bit) == 0 {
                seen[w] |= bit;
                uniq.push(s);
            }
        }
        uniq.sort_unstable();
        let mut rank = vec![0u32; domain];
        for (rk, &s) in uniq.iter().enumerate() {
            rank[s.raw_id() as usize] = rk as u32;
        }
        reps.iter().map(|&r| u64::from(rank[sym_at(r).raw_id() as usize])).collect()
    } else {
        let mut uniq_set = crate::fast_hash::FastHashSet::default();
        let mut uniq = Vec::new();
        for &r in reps {
            let s = sym_at(r);
            if uniq_set.insert(s.raw_id()) {
                uniq.push(s);
            }
        }
        uniq.sort_unstable();
        let mut map = crate::fast_hash::FastHashMap::default();
        map.reserve(uniq.len());
        for (rk, &s) in uniq.iter().enumerate() {
            map.insert(s.raw_id(), rk as u32);
        }
        reps.iter().map(|&r| u64::from(map[&sym_at(r).raw_id()])).collect()
    }
}

/// Parallel sample sort for unboxed order-key tuples when group count is large.
fn parallel_sample_sort<F>(order: &mut [usize], threads: usize, cmp_fn: F)
where
    F: Fn(usize, usize) -> std::cmp::Ordering + Sync,
{
    let n = order.len();
    if threads <= 1 || n < 32_768 {
        order.sort_unstable_by(|&a, &b| cmp_fn(a, b));
        return;
    }
    let target_buckets = (threads * 4).clamp(8, 64);
    let sample_n = (target_buckets * 16).min(n);
    let step = n / sample_n;
    let mut samples: Vec<usize> = (0..sample_n).map(|i| order[i * step]).collect();
    samples.sort_unstable_by(|&a, &b| cmp_fn(a, b));

    let mut splitters = Vec::with_capacity(target_buckets - 1);
    for b in 1..target_buckets {
        let cand = samples[b * sample_n / target_buckets];
        if splitters.last().is_none_or(|&prev| cmp_fn(prev, cand) == std::cmp::Ordering::Less) {
            splitters.push(cand);
        }
    }
    if splitters.is_empty() {
        order.sort_unstable_by(|&a, &b| cmp_fn(a, b));
        return;
    }
    let p_count = splitters.len() + 1;
    let split_ref = &splitters;
    let cmp_ref = &cmp_fn;
    let order_ref: &[usize] = order;

    let scattered: Vec<Vec<Vec<usize>>> = pool::map_chunks(n, 64, 16_384, threads, |r| {
        let est = (r.len() / p_count).saturating_add(16);
        let mut buckets: Vec<Vec<usize>> = (0..p_count).map(|_| Vec::with_capacity(est)).collect();
        for &g in &order_ref[r] {
            let b = split_ref.partition_point(|&sp| cmp_ref(sp, g) == std::cmp::Ordering::Less);
            buckets[b].push(g);
        }
        buckets
    });

    let scattered_ref = &scattered;
    let sorted_buckets: Vec<Vec<usize>> = pool::collect_parallel(p_count, |b| {
        let total: usize = scattered_ref.iter().map(|t| t[b].len()).sum();
        let mut buf = Vec::with_capacity(total);
        for t in scattered_ref {
            buf.extend_from_slice(&t[b]);
        }
        buf.sort_unstable_by(|&a, &b| cmp_ref(a, b));
        buf
    });

    let mut pos = 0;
    for bucket in sorted_buckets {
        let len = bucket.len();
        order[pos..pos + len].copy_from_slice(&bucket);
        pos += len;
    }
}

/// Fast unboxed group-key ordering for Tier 2 (ranks observed symbols/enums once,
/// converts primitives directly to order-preserving `u64` keys, and uses parallel
/// sample sort for high-cardinality group outputs).
fn sort_tier2_groups(order: &mut [usize], by_cols: &[(String, Column)], reps: &[usize], threads: usize) {
    fn col_order_keys(col: &Column, reps: &[usize]) -> Option<Vec<u64>> {
        match col {
            Column::Symbols(xs) => Some(rank_sym_keys(reps, |r| xs[r])),
            Column::Enums(domain, ords) if !domain.uses_ordinals() => {
                let syms = &domain.symbols;
                let empty = Sym::new("");
                Some(rank_sym_keys(reps, |r| {
                    let u = ords[r] as u32 as usize;
                    if u < syms.len() { syms[u] } else { empty }
                }))
            }
            Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs) => {
                Some(reps.iter().map(|&r| (xs[r] as u64) ^ (1u64 << 63)).collect())
            }
            Column::Ints(xs)
            | Column::Months(xs)
            | Column::Dates(xs)
            | Column::Minutes(xs)
            | Column::Seconds(xs)
            | Column::Times(xs) => {
                Some(reps.iter().map(|&r| u64::from((xs[r] as u32) ^ (1u32 << 31))).collect())
            }
            Column::Shorts(xs) => {
                Some(reps.iter().map(|&r| u64::from((xs[r] as u16) ^ (1u16 << 15))).collect())
            }
            Column::Bytes(xs) | Column::Chars(xs) => Some(reps.iter().map(|&r| u64::from(xs[r])).collect()),
            Column::Bools(xs) => Some(reps.iter().map(|&r| u64::from(xs[r])).collect()),
            Column::Floats(xs) | Column::Datetimes(xs) => {
                Some(reps.iter().map(|&r| float_to_ord_u64(xs[r])).collect())
            }
            Column::Reals(xs) => {
                Some(reps.iter().map(|&r| float_to_ord_u64(f64::from(xs[r]))).collect())
            }
            _ => None,
        }
    }

    let mut all_keys: Vec<Vec<u64>> = Vec::with_capacity(by_cols.len());
    let mut all_ok = true;
    for (_, c) in by_cols {
        if let Some(k) = col_order_keys(c, reps) {
            all_keys.push(k);
        } else {
            all_ok = false;
            break;
        }
    }
    if all_ok {
        match all_keys.as_slice() {
            [k0] => {
                parallel_sample_sort(order, threads, |a, b| k0[a].cmp(&k0[b]));
                return;
            }
            [k0, k1] => {
                parallel_sample_sort(order, threads, |a, b| {
                    k0[a].cmp(&k0[b]).then_with(|| k1[a].cmp(&k1[b]))
                });
                return;
            }
            [k0, k1, k2] => {
                parallel_sample_sort(order, threads, |a, b| {
                    k0[a]
                        .cmp(&k0[b])
                        .then_with(|| k1[a].cmp(&k1[b]))
                        .then_with(|| k2[a].cmp(&k2[b]))
                });
                return;
            }
            keys => {
                parallel_sample_sort(order, threads, |a, b| {
                    for k in keys {
                        let o = k[a].cmp(&k[b]);
                        if o != std::cmp::Ordering::Equal {
                            return o;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
                return;
            }
        }
    }
    let key_refs: Vec<&Column> = by_cols.iter().map(|(_, c)| c).collect();
    order.sort_by(|&a, &b| ops::order::cmp_table_rows(&key_refs, reps[a], reps[b]));
}

impl Database {
    /// Zero-`Vec<bool>`, zero-index-buffer fused filtered + grouped Tier 1 executor
    /// for in-memory `select <aggs> by <key> from t where <fused_preds>`.
    pub(in crate::eval) fn try_fused_filtered_grouped(
        &self,
        session: &Session,
        plan: &QueryPlan,
        table: &Table,
    ) -> Result<Option<Value>, QError> {
        if !self.allow_direct_inputs()
            || !plan.has_by()
            || plan.filters.is_empty()
            || plan.columns.is_empty()
            || plan.distinct
            || !matches!(plan.verb, QueryVerb::Select | QueryVerb::Exec)
        {
            return Ok(None);
        }
        let [(by_alias, by_node)] = plan.by.as_slice() else {
            return Ok(None);
        };
        let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
        let find_all = |node: &Node| -> Option<&Column> {
            let Expr::Name(name) = &node.expr else { return None };
            if name == "i" || name.contains('.') {
                return None;
            }
            table.columns().iter().rev().find(|(n, _)| n == name).map(|(_, c)| c)
        };
        let find_agg_col = |node: &Node| -> Option<&Column> {
            let c = find_all(node)?;
            (!matches!(c, Column::Mixed(_) | Column::Enums(..) | Column::NestedTable(_)))
                .then_some(c)
        };

        let Some(by_col) = find_all(by_node) else {
            return Ok(None);
        };
        let Some(dkey) = DirectKey::try_from(by_col) else {
            return Ok(None);
        };

        let mut preds = Vec::with_capacity(plan.filters.len());
        for filter in &plan.filters {
            let Some(p) = self.parse_fused_pred(session, filter, &schema, &find_all) else {
                return Ok(None);
            };
            preds.push(p);
        }

        let mut aggs = Vec::with_capacity(plan.columns.len());
        for (_, node) in &plan.columns {
            let Some(agg) = self.parse_group_agg(session, node, &schema, &find_agg_col, true) else {
                return Ok(None);
            };
            aggs.push(agg);
        }
        if table.row_count() >= NO_ROW as usize
            && aggs
                .iter()
                .any(|a| matches!(a, GroupAgg::First(_) | GroupAgg::Last(_)))
        {
            return Ok(None);
        }

        let key_name = by_alias.clone().unwrap_or_else(|| "x".into());
        if plan.verb == QueryVerb::Select {
            let col_names: Vec<String> = plan
                .columns
                .iter()
                .map(|(n, _)| n.clone().unwrap_or_else(|| "x".into()))
                .collect();
            check_dup_col_group(std::slice::from_ref(&key_name), &col_names)?;
        }

        let domain = dkey.domain();
        let words = domain.div_ceil(64);
        let threads = group_threads(&aggs, self.worker_limit);
        let bytes_per_thread: usize = aggs
            .iter()
            .map(|a| domain.saturating_mul(AggBuf::slot_bytes(a)))
            .fold(words * 8, usize::saturating_add);
        let direct_threads =
            if crate::memory::fits_scratch(bytes_per_thread.saturating_mul(threads)) {
                threads
            } else if crate::memory::fits_scratch(bytes_per_thread) {
                1
            } else {
                return Ok(None);
            };

        let mut range = 0..table.row_count();
        let mut active_preds = Vec::with_capacity(preds.len());
        for pred in preds {
            if !pred.narrow_sorted(&mut range) {
                active_preds.push(pred);
            }
        }
        narrow_parted(&mut active_preds, &mut range);
        order_active_preds(&mut active_preds);
        if range.is_empty() {
            return Ok(None);
        }

        // Branchless-compacted fused filtered Tier 1 direct-indexed path (1..N aggs, 0..N preds).
        // Compacting passing row indices in 2048-row L1 blocks avoids both branch
        // mispredictions and touching key/value columns for filtered-out rows.
        let base = range.start;
        let parts = pool::map_chunks(range.len(), 64, 65_536, direct_threads, |r| {
            let mut seen = vec![0u64; words];
            let mut bufs: Vec<AggBuf> = aggs
                .iter()
                .map(|a| AggBuf::new_sized(a, domain))
                .collect();
            let mut gids = [0u32; BLOCK];
            let mut row_buf = [0usize; BLOCK + 1];
            let start = base + r.start;
            let end = base + r.end;
            if active_preds.is_empty() {
                let mut pos = start;
                while pos < end {
                    let b_len = (end - pos).min(BLOCK);
                    dkey.fill_block(pos, &mut gids[..b_len], &mut seen);
                    for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                        buf.update_block_contig(spec, &gids[..b_len], pos);
                    }
                    pos += b_len;
                }
            } else {
                let flush_block = |n: usize,
                                   row_buf: &[usize],
                                   gids: &mut [u32],
                                   seen: &mut [u64],
                                   bufs: &mut [AggBuf]| {
                    match dkey {
                        DirectKey::Sym(xs, span) => {
                            for k in 0..n {
                                let id = span.slot(xs[row_buf[k]]);
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                        DirectKey::Enum(_, ords, dom) => {
                            let limit = (dom - 1) as u32;
                            for k in 0..n {
                                let u = ords[row_buf[k]] as u32;
                                let id = if u < limit { u + 1 } else { 0 };
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                        DirectKey::Bool(xs) => {
                            for k in 0..n {
                                let id = u32::from(xs[row_buf[k]]);
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                        DirectKey::Byte(xs) => {
                            for k in 0..n {
                                let id = u32::from(xs[row_buf[k]]);
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                        DirectKey::DenseInt(xs, lo, _) => {
                            for k in 0..n {
                                let v = xs[row_buf[k]];
                                let id = if v == i32::MIN {
                                    0
                                } else {
                                    (i64::from(v) - i64::from(lo) + 1) as u32
                                };
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                        DirectKey::DenseLong(xs, lo, _) => {
                            for k in 0..n {
                                let v = xs[row_buf[k]];
                                let id = if v == i64::MIN { 0 } else { (v - lo + 1) as u32 };
                                gids[k] = id;
                                mark_seen(seen, id as usize);
                            }
                        }
                    }
                    for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                        buf.update_block_indexed(spec, &gids[..n], &row_buf[..n]);
                    }
                };

                if let [Pred::Long(p_col, op, bound, _)] = active_preds.as_slice() {
                    macro_rules! scan_long {
                        ($cmp:expr) => {{
                            let mut pos = start;
                            while pos < end {
                                let b_end = (pos + BLOCK).min(end);
                                let mut n = 0usize;
                                for (off, &v) in p_col[pos..b_end].iter().enumerate() {
                                    row_buf[n] = pos + off;
                                    n += usize::from($cmp(v, *bound));
                                }
                                if n > 0 {
                                    flush_block(n, &row_buf[..n], &mut gids, &mut seen, &mut bufs);
                                }
                                pos = b_end;
                            }
                        }};
                    }
                    match op {
                        CmpOp::Eq => scan_long!(|a, b| a == b),
                        CmpOp::Ne => scan_long!(|a, b| a != b),
                        CmpOp::Lt => scan_long!(|a, b| a < b),
                        CmpOp::Le => scan_long!(|a, b| a <= b),
                        CmpOp::Gt => scan_long!(|a, b| a > b),
                        CmpOp::Ge => scan_long!(|a, b| a >= b),
                    }
                } else {
                    let mut pos = start;
                    while pos < end {
                        let b_end = (pos + BLOCK).min(end);
                        let mut n = 0usize;
                        for row in pos..b_end {
                            row_buf[n] = row;
                            n += usize::from(active_preds.iter().all(|p| p.test(row)));
                        }
                        if n > 0 {
                            flush_block(n, &row_buf[..n], &mut gids, &mut seen, &mut bufs);
                        }
                        pos = b_end;
                    }
                }
            }
            (seen, bufs)
        });
        let mut iter = parts.into_iter();
        let (mut seen, mut bufs) = iter.next().unwrap();
        for (b, other_bufs) in iter {
            for (dst, src) in seen.iter_mut().zip(b) {
                *dst |= src;
            }
            for (dst_buf, src_buf) in bufs.iter_mut().zip(other_bufs) {
                dst_buf.merge_direct(src_buf);
            }
        }
        if seen.iter().all(|&w| w == 0) {
            return Ok(None);
        }
        let (order, sorted_key_col) = dkey.build_sorted_ids_and_col(by_col, &seen);
        let key_side = sorted_key_side(vec![(key_name, sorted_key_col)], plan.by_as_dict)?;
        let out_cols: Vec<Column> = bufs
            .into_iter()
            .zip(&aggs)
            .map(|(buf, spec)| buf.finish(spec, &order))
            .collect();
        let out = Self::finish_grouped_output(plan, key_side, out_cols)?;
        apply_sort_and_limit(out, plan.order.as_ref(), plan.limit.as_ref()).map(Some)
    }

    /// Vectorized 2-tier parallel grouped aggregation for pure direct & binary
    /// expressions (including `sum px*qty by sym` and multi-column `by`).
    pub(in crate::eval) fn try_vectorized_grouped(
        &self,
        session: &Session,
        plan: &QueryPlan,
        table: &Table,
        by_cols: &[(String, Column)],
        rows: Option<&[usize]>,
        len: usize,
    ) -> Result<Option<Value>, QError> {
        if !self.allow_direct_inputs() || plan.columns.is_empty() {
            return Ok(None);
        }
        let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
        let find_col = |node: &Node| -> Option<&Column> {
            let Expr::Name(name) = &node.expr else { return None };
            if name == "i" || name.contains('.') {
                return None;
            }
            let (_, c) = table.columns().iter().rev().find(|(n, _)| n == name)?;
            (!matches!(c, Column::Mixed(_) | Column::Enums(..) | Column::NestedTable(_)))
                .then_some(c)
        };
        if let ([(name, key)], [(_, expr)]) = (by_cols, plan.columns.as_slice())
            && let Some((width, arg)) = super::topk::recognize(self, session, &schema, expr)
            && let Some(Column::Floats(xs)) = find_col(arg)
            && let Some((keys, result)) = super::topk::aggregate(key, xs, rows, width, pool::query_threads(self.worker_limit))
        {
            let grouped = sorted_key_side(vec![(name.clone(), keys)], plan.by_as_dict)?;
            return Self::finish_grouped_output(plan, grouped, vec![result]).map(Some);
        }
        let mut aggs = Vec::with_capacity(plan.columns.len());
        for (_, node) in &plan.columns {
            let Some(agg) = self.parse_group_agg(session, node, &schema, &find_col, true) else {
                return Ok(None);
            };
            aggs.push(agg);
        }
        // First/Last store `u32` row ordinals; guard against >4B rows.
        if table.row_count() >= NO_ROW as usize
            && aggs
                .iter()
                .any(|a| matches!(a, GroupAgg::First(_) | GroupAgg::Last(_)))
        {
            return Ok(None);
        }

        let threads = group_threads(&aggs, self.worker_limit);
        if rows.is_none()
            && let [(_, key)] = by_cols
            && aggs.iter().any(|a| matches!(a, GroupAgg::WavgLongLong(..) | GroupAgg::WsumLongLong(..)))
            && let Some((reps, output)) = ordered_runs(key, &aggs, pool::query_threads(self.worker_limit))
        {
            let key_side = build_sorted_key_side(by_cols, &reps, plan.by_as_dict)?;
            return Self::finish_grouped_output(plan, key_side, output).map(Some);
        }

        if rows.is_none()
            && let [(name, key)] = by_cols
            && let Some((groups, result)) = super::compact::aggregate(key, &aggs, threads)
        {
            let key_side = sorted_key_side(vec![(name.clone(), groups)], plan.by_as_dict)?;
            return Self::finish_grouped_output(plan, key_side, vec![result]).map(Some);
        }

        // --- TIER 1: Single compact key column -> Direct Array Indexing ---
        if let [(key_name, key_col)] = by_cols
            && let Some(dkey) = DirectKey::try_from(key_col)
        {
            let domain = dkey.domain();
            let bytes_per_thread: usize = aggs
                .iter()
                .map(|a| domain.saturating_mul(AggBuf::slot_bytes(a)))
                .fold(domain.div_ceil(64) * 8, usize::saturating_add);
            let direct_threads = if crate::memory::fits_scratch(bytes_per_thread.saturating_mul(threads)) {
                threads
            } else if crate::memory::fits_scratch(bytes_per_thread) {
                1
            } else {
                0
            };
            if direct_threads > 0 {
                // Dedicated zero-overhead fast paths for the two hottest 1-agg symbol queries.
                if let (DirectKey::Sym(_, span), Column::Symbols(syms), [GroupAgg::SumLong(qtys)]) =
                    (&dkey, key_col, aggs.as_slice())
                {
                    let (out_syms, out_sums) = run_direct_sym_sum_long(syms, *span, qtys, rows, len, direct_threads);
                    let key_side = sorted_key_side(
                        vec![(key_name.clone(), Column::Symbols(out_syms.into()))],
                        plan.by_as_dict,
                    )?;
                    let val_col = Column::Longs(out_sums.into());
                    return Self::finish_grouped_output(plan, key_side, vec![val_col]).map(Some);
                }
                if let (DirectKey::Enum(domain, ords, dom), [GroupAgg::SumLong(qtys)]) =
                    (&dkey, aggs.as_slice())
                {
                    let (sums, seen) = run_direct_enum_sum_long_parts(
                        ords,
                        qtys,
                        rows,
                        len,
                        *dom,
                        direct_threads,
                    );
                    let mut ids = active_ids(&seen);
                    ids.sort_unstable_by(|&a, &b| {
                        enum_slot_sym(domain, a).cmp(&enum_slot_sym(domain, b))
                    });
                    let out_ords: Vec<i32> = ids
                        .iter()
                        .map(|&id| if id == 0 { i32::MIN } else { (id - 1) as i32 })
                        .collect();
                    let out_sums: Vec<i64> = ids.iter().map(|&id| sums[id]).collect();
                    let key_side = sorted_key_side(
                        vec![(
                            key_name.clone(),
                            Column::Enums(Arc::clone(domain), out_ords.into()),
                        )],
                        plan.by_as_dict,
                    )?;
                    let val_col = Column::Longs(out_sums.into());
                    return Self::finish_grouped_output(plan, key_side, vec![val_col]).map(Some);
                }
                if let (DirectKey::Sym(syms, span), [GroupAgg::AvgFloat(px)]) = (&dkey, aggs.as_slice()) {
                    let (out_syms, out_avg) = run_direct_sym_avg_float(syms, *span, px, rows, len, direct_threads);
                    let key_side = sorted_key_side(
                        vec![(key_name.clone(), Column::Symbols(out_syms.into()))],
                        plan.by_as_dict,
                    )?;
                    let val_col = Column::Floats(out_avg.into());
                    return Self::finish_grouped_output(plan, key_side, vec![val_col]).map(Some);
                }

                // General 2048-row vectorized block direct-indexed path (1..N aggregates).
                let words = domain.div_ceil(64);
                let parts = pool::map_chunks(len, 64, 65_536, direct_threads, |r| {
                    let mut seen = vec![0u64; words];
                    let mut bufs: Vec<AggBuf> = aggs
                        .iter()
                        .map(|a| AggBuf::new_sized(a, domain))
                        .collect();
                    let mut gids = [0u32; BLOCK];
                    let mut pos = r.start;
                    while pos < r.end {
                        let b_len = (r.end - pos).min(BLOCK);
                        dkey.fill_block(pos, &mut gids[..b_len], &mut seen);
                        for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                            match rows {
                                None => buf.update_block_contig(spec, &gids[..b_len], pos),
                                Some(remapped) => {
                                    buf.update_block_indexed(
                                        spec,
                                        &gids[..b_len],
                                        &remapped[pos..pos + b_len],
                                    );
                                }
                            }
                        }
                        pos += b_len;
                    }
                    (seen, bufs)
                });
                let mut iter = parts.into_iter();
                let (mut seen, mut bufs) = iter.next().unwrap();
                for (b, other_bufs) in iter {
                    for (dst, src) in seen.iter_mut().zip(b) {
                        *dst |= src;
                    }
                    for (dst_buf, src_buf) in bufs.iter_mut().zip(other_bufs) {
                        dst_buf.merge_direct(src_buf);
                    }
                }
                let (order, sorted_key_col) = dkey.build_sorted_ids_and_col(key_col, &seen);
                let key_side = sorted_key_side(
                    vec![(key_name.clone(), sorted_key_col)],
                    plan.by_as_dict,
                )?;
                let out_cols: Vec<Column> = bufs
                    .into_iter()
                    .zip(&aggs)
                    .map(|(buf, spec)| buf.finish(spec, &order))
                    .collect();
                return Self::finish_grouped_output(plan, key_side, out_cols).map(Some);
            }
        }

        // --- TIER 1B: 2-Column Composite Compact Keys -> Zero-Hash Direct Indexing ---
        if let [(n0, c0), (n1, c1)] = by_cols
            && let (Some(d0), Some(d1)) = (DirectKey::try_from(c0), DirectKey::try_from(c1))
            && let Some(domain) = d0.domain().checked_mul(d1.domain())
            && domain <= DIRECT_SYM_LIMIT
        {
            let bytes_per_thread: usize = aggs
                .iter()
                .map(|a| domain.saturating_mul(AggBuf::slot_bytes(a)))
                .fold(domain.div_ceil(64) * 8, usize::saturating_add);
            let direct_threads =
                if crate::memory::fits_scratch(bytes_per_thread.saturating_mul(threads)) {
                    threads
                } else if crate::memory::fits_scratch(bytes_per_thread) {
                    1
                } else {
                    0
                };
            if direct_threads > 0 {
                let d1_dom = d1.domain() as u32;
                let words = domain.div_ceil(64);
                let parts = pool::map_chunks(len, 64, 65_536, direct_threads, |r| {
                    let mut seen = vec![0u64; words];
                    let mut bufs: Vec<AggBuf> = aggs
                        .iter()
                        .map(|a| AggBuf::new_sized(a, domain))
                        .collect();
                    let mut g0 = [0u32; BLOCK];
                    let mut g1 = [0u32; BLOCK];
                    let mut gids = [0u32; BLOCK];
                    let mut pos = r.start;
                    while pos < r.end {
                        let b_len = (r.end - pos).min(BLOCK);
                        d0.fill_ids_only(pos, &mut g0[..b_len]);
                        d1.fill_ids_only(pos, &mut g1[..b_len]);
                        for k in 0..b_len {
                            let cid = g0[k] * d1_dom + g1[k];
                            gids[k] = cid;
                            mark_seen(&mut seen, cid as usize);
                        }
                        for (buf, spec) in bufs.iter_mut().zip(&aggs) {
                            match rows {
                                None => buf.update_block_contig(spec, &gids[..b_len], pos),
                                Some(remapped) => {
                                    buf.update_block_indexed(
                                        spec,
                                        &gids[..b_len],
                                        &remapped[pos..pos + b_len],
                                    );
                                }
                            }
                        }
                        pos += b_len;
                    }
                    (seen, bufs)
                });
                let mut iter = parts.into_iter();
                let (mut seen, mut bufs) = iter.next().unwrap();
                for (b, other_bufs) in iter {
                    for (dst, src) in seen.iter_mut().zip(b) {
                        *dst |= src;
                    }
                    for (dst_buf, src_buf) in bufs.iter_mut().zip(other_bufs) {
                        dst_buf.merge_direct(src_buf);
                    }
                }
                let active = active_ids(&seen);
                let d1_usize = d1.domain();
                let sub0: Vec<u32> = active.iter().map(|&cid| (cid / d1_usize) as u32).collect();
                let sub1: Vec<u32> = active.iter().map(|&cid| (cid % d1_usize) as u32).collect();
                let rank0 = d0.sym_rank_table(&sub0);
                let rank1 = d1.sym_rank_table(&sub1);
                let mut keyed: Vec<(u64, usize)> = active
                    .iter()
                    .enumerate()
                    .map(|(i, &cid)| {
                        let k0 = match &rank0 {
                            Some(rt) => u64::from(rt[sub0[i] as usize]),
                            None => u64::from(sub0[i]),
                        };
                        let k1 = match &rank1 {
                            Some(rt) => u64::from(rt[sub1[i] as usize]),
                            None => u64::from(sub1[i]),
                        };
                        ((k0 << 32) | k1, cid)
                    })
                    .collect();
                keyed.sort_unstable_by_key(|&(k, _)| k);
                let order: Vec<usize> = keyed.iter().map(|&(_, cid)| cid).collect();
                let ids0: Vec<usize> = order.iter().map(|&cid| cid / d1_usize).collect();
                let ids1: Vec<usize> = order.iter().map(|&cid| cid % d1_usize).collect();
                let col0 = d0.materialize_from_ids(c0, &ids0);
                let col1 = d1.materialize_from_ids(c1, &ids1);
                let key_side = sorted_key_side(
                    vec![(n0.clone(), col0), (n1.clone(), col1)],
                    plan.by_as_dict,
                )?;
                let out_cols: Vec<Column> = bufs
                    .into_iter()
                    .zip(&aggs)
                    .map(|(buf, spec)| buf.finish(spec, &order))
                    .collect();
                return Self::finish_grouped_output(plan, key_side, out_cols).map(Some);
            }
        }

        if let Some((reps, output)) = packed_sort::aggregate(by_cols, &aggs, rows, len, threads) {
            let key_side = build_sorted_key_side(by_cols, &reps, plan.by_as_dict)?;
            return Self::finish_grouped_output(plan, key_side, output).map(Some);
        }

        // --- TIER 2: Packed 64..256-bit Flat Open-Addressing Hash Table (1..8 keys) ---
        let Some(words) = pack_key_words(by_cols) else {
            return Ok(None);
        };
        let (reps, bufs) = match words.as_slice() {
            [w0] => run_flat_hash(len, rows, &aggs, threads, |r| w0.at(r)),
            [w0, w1] => run_flat_hash(len, rows, &aggs, threads, |r| {
                (u128::from(w0.at(r)) << 64) | u128::from(w1.at(r))
            }),
            [w0, w1, w2] => run_flat_hash(len, rows, &aggs, threads, |r| {
                [w0.at(r), w1.at(r), w2.at(r)]
            }),
            [w0, w1, w2, w3] => run_flat_hash(len, rows, &aggs, threads, |r| {
                [w0.at(r), w1.at(r), w2.at(r), w3.at(r)]
            }),
            _ => return Ok(None),
        };

        let mut order: Vec<usize> = (0..reps.len()).collect();
        sort_tier2_groups(&mut order, by_cols, &reps, threads);
        let sorted_reps: Vec<usize> = order.iter().map(|&g| reps[g]).collect();
        let key_side = build_sorted_key_side(by_cols, &sorted_reps, plan.by_as_dict)?;
        let out_cols: Vec<Column> = bufs
            .into_iter()
            .zip(&aggs)
            .map(|(buf, spec)| buf.finish(spec, &order))
            .collect();
        Self::finish_grouped_output(plan, key_side, out_cols).map(Some)
    }

    fn finish_grouped_output(
        plan: &QueryPlan,
        key_side: Value,
        out_cols: Vec<Column>,
    ) -> Result<Value, QError> {
        if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && out_cols.len() == 1 {
            return ops::dict(
                key_side,
                Value::column(out_cols.into_iter().next().expect("one")),
            );
        }
        let val_cols: Vec<(String, Column)> = plan
            .columns
            .iter()
            .zip(out_cols)
            .map(|((name, _), col)| (name.clone().unwrap_or_else(|| "x".into()), col))
            .collect();
        let val_table =
            Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(table_error)?));
        ops::dict(key_side, val_table)
    }

    pub(in crate::eval) fn parse_group_agg<'a>(
        &self,
        session: &Session,
        node: &Node,
        schema: &[String],
        find_col: &impl Fn(&Node) -> Option<&'a Column>,
        ordered: bool,
    ) -> Option<GroupAgg<'a>> {
        let Expr::Apply(callable, args) = &node.expr else {
            return None;
        };
        let b = self.resolve_unshadowed_builtin(session, callable, schema)?;
        match (b, args.as_slice()) {
            (Builtin::Count, [arg]) => {
                if matches!(&arg.expr, Expr::Name(n) if n == "i") || find_col(arg).is_some() {
                    return Some(GroupAgg::Count);
                }
                let Expr::Apply(inner_op, inner_args) = &arg.expr else {
                    return None;
                };
                if self.resolve_unshadowed_builtin(session, inner_op, schema)
                    != Some(Builtin::Distinct)
                {
                    return None;
                }
                let [col_node] = inner_args.as_slice() else {
                    return None;
                };
                match find_col(col_node)? {
                    Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs) => {
                        Some(GroupAgg::CountDistinctLong(xs))
                    }
                    Column::Ints(xs)
                    | Column::Months(xs)
                    | Column::Dates(xs)
                    | Column::Minutes(xs)
                    | Column::Seconds(xs)
                    | Column::Times(xs) => Some(GroupAgg::CountDistinctInt(xs)),
                    Column::Symbols(xs) => Some(GroupAgg::CountDistinctSym(xs)),
                    _ => None,
                }
            }
            (Builtin::Sum, [arg]) => {
                if let Some(col) = find_col(arg) {
                    return match col {
                        Column::Longs(xs) => Some(GroupAgg::SumLong(xs)),
                        Column::Ints(xs) => Some(GroupAgg::SumInt(xs)),
                        Column::Floats(xs) => Some(GroupAgg::SumFloat(xs)),
                        _ => None,
                    };
                }
                let Expr::Apply(inner_op, inner_args) = &arg.expr else {
                    return None;
                };
                if self.resolve_unshadowed_builtin(session, inner_op, schema)
                    != Some(Builtin::Multiply)
                {
                    return None;
                }
                let [lhs, rhs] = inner_args.as_slice() else {
                    return None;
                };
                match (find_col(lhs)?, find_col(rhs)?) {
                    (Column::Floats(fs), Column::Longs(ls)) => {
                        Some(GroupAgg::SumMulFloatLong(fs, ls, true))
                    }
                    (Column::Longs(ls), Column::Floats(fs)) => {
                        Some(GroupAgg::SumMulFloatLong(fs, ls, true))
                    }
                    (Column::Floats(a), Column::Floats(b)) => {
                        Some(GroupAgg::SumMulFloatFloat(a, b, true))
                    }
                    (Column::Longs(a), Column::Longs(b)) => Some(GroupAgg::SumMulLongLong(a, b)),
                    _ => None,
                }
            }
            (Builtin::Wsum, [w, v]) => match (find_col(w)?, find_col(v)?) {
                (Column::Longs(ws), Column::Longs(vs)) if ordered => Some(GroupAgg::WsumLongLong(ws, vs)),
                (Column::Longs(ls), Column::Floats(fs)) => {
                    Some(GroupAgg::SumMulFloatLong(fs, ls, false))
                }
                (Column::Floats(fs), Column::Longs(ls)) => {
                    Some(GroupAgg::SumMulFloatLong(fs, ls, false))
                }
                (Column::Floats(a), Column::Floats(b)) => {
                    Some(GroupAgg::SumMulFloatFloat(a, b, false))
                }
                _ => None,
            },
            (Builtin::Wavg, [w, v]) => match (find_col(w)?, find_col(v)?) {
                (Column::Longs(ws), Column::Longs(vs)) if ordered => Some(GroupAgg::WavgLongLong(ws, vs)),
                (Column::Longs(ws), Column::Floats(vs)) => Some(GroupAgg::WavgLongFloat(ws, vs)),
                _ => None,
            },
            (Builtin::Avg, [arg]) => match find_col(arg)? {
                Column::Floats(xs) => Some(GroupAgg::AvgFloat(xs)),
                Column::Longs(xs) => Some(GroupAgg::AvgLong(xs)),
                _ => None,
            },
            (Builtin::Min, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(GroupAgg::MinLong(xs)),
                Column::Floats(xs) => Some(GroupAgg::MinFloat(xs)),
                _ => None,
            },
            (Builtin::Max, [arg]) => match find_col(arg)? {
                Column::Longs(xs) => Some(GroupAgg::MaxLong(xs)),
                Column::Floats(xs) => Some(GroupAgg::MaxFloat(xs)),
                _ => None,
            },
            (Builtin::Var | Builtin::Svar | Builtin::Dev | Builtin::Sdev, [arg]) => {
                let sample = matches!(b, Builtin::Svar | Builtin::Sdev);
                let sqrt = matches!(b, Builtin::Dev | Builtin::Sdev);
                match find_col(arg)? {
                    Column::Floats(xs) => Some(GroupAgg::VarFloat(xs, sample, sqrt)),
                    Column::Longs(xs) => Some(GroupAgg::VarLong(xs, sample, sqrt)),
                    _ => None,
                }
            }
            (Builtin::Med, [arg]) => {
                if let Some(Column::Floats(xs)) = find_col(arg) {
                    return Some(GroupAgg::MedFloat(xs, false));
                }
                // For `med x where not null x`, omit nulls only from this
                // aggregate. Keep the group even when every value is null.
                let Expr::Apply(input, indices) = &arg.expr else { return None; };
                let [selection] = indices.as_slice() else { return None; };
                let mut node = selection;
                for expected in [Builtin::Where, Builtin::Not, Builtin::Null] {
                    let Expr::Apply(function, operands) = &node.expr else { return None; };
                    if self.resolve_unshadowed_builtin(session, function, schema)? != expected { return None; }
                    let [operand] = operands.as_slice() else { return None; };
                    node = operand;
                }
                let col = find_col(input)?;
                if !std::ptr::eq(col, find_col(node)?) { return None; }
                let Column::Floats(xs) = col else { return None; };
                Some(GroupAgg::MedFloat(xs, true))
            }
            (Builtin::Cor, [lhs, rhs]) => match (find_col(lhs)?, find_col(rhs)?) {
                (Column::Longs(a), Column::Longs(b)) => Some(GroupAgg::CorLongLong(a, b, false)),
                (Column::Floats(a), Column::Floats(b)) => Some(GroupAgg::CorFloatFloat(a, b, false)),
                _ => None,
            },
            (Builtin::Xexp, [lhs, rhs]) => {
                let is_two = matches!(
                    &rhs.expr,
                    Expr::Lit(Value::Long(2)) | Expr::Lit(Value::Int(2))
                ) || matches!(&rhs.expr, Expr::Lit(Value::Float(f)) if *f == 2.0);
                if !is_two {
                    return None;
                }
                let Expr::Apply(inner_op, inner_args) = &lhs.expr else {
                    return None;
                };
                if self.resolve_unshadowed_builtin(session, inner_op, schema) != Some(Builtin::Cor) {
                    return None;
                }
                let [a, b] = inner_args.as_slice() else {
                    return None;
                };
                match (find_col(a)?, find_col(b)?) {
                    (Column::Longs(x), Column::Longs(y)) => Some(GroupAgg::CorLongLong(x, y, true)),
                    (Column::Floats(x), Column::Floats(y)) => Some(GroupAgg::CorFloatFloat(x, y, true)),
                    _ => None,
                }
            }
            (Builtin::First, [arg]) => Some(GroupAgg::First(find_col(arg)?)),
            (Builtin::Last, [arg]) => Some(GroupAgg::Last(find_col(arg)?)),
            _ => None,
        }
    }
}
