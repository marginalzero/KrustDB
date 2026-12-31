//! Ordered aggregate states shared by grouped qSQL and disk scans.
use super::type_error;
use crate::{
    Column, Value,
    error::QError,
    ops::{self, agg::FloatSums},
};

/// An aggregate used in grouped in-memory queries and
/// streaming partitioned HDB scans.
#[derive(Clone, Copy, Debug)]
pub(super) enum FastAggKind {
    Count,
    Sum,
    Prd,
    Min,
    Max,
    Avg,
    First,
    Last,
    Wsum,
    Wavg,
}

/// Only the constructor chooses a representation. The query planner owns
/// expressions, the disk scanner owns partition order, and neither constructs
/// or mutates a partial result directly.
#[derive(Clone, Debug)]
pub(super) struct AggState(State);

#[derive(Clone, Debug)]
enum State {
    Count(i64),
    SumInt {
        out_type: i16,
        total: i64,
    },
    SumFloat {
        out_type: i16,
        sums: FloatSums,
    },
    PrdInt {
        out_type: i16,
        prod: i64,
    },
    PrdFloat {
        out_type: i16,
        prod: f64,
    },
    MinInt {
        out_type: i16,
        best: Option<i64>,
    },
    MaxInt {
        out_type: i16,
        best: Option<i64>,
    },
    MinFloat {
        out_type: i16,
        best: Option<f64>,
    },
    MaxFloat {
        out_type: i16,
        best: Option<f64>,
    },
    Avg(FloatSums),
    First {
        null_proto: Value,
        val: Option<Value>,
    },
    Last {
        null_proto: Value,
        val: Option<Value>,
    },
    Wsum(FloatSums),
    Wavg(FloatSums<2>),
}

fn extreme_value(t: i16, greatest: bool) -> Value {
    ops::agg::extreme(t, greatest).expect("validated type in AggState::new")
}

fn column_int_at(col: &Column, row: usize) -> Option<i64> {
    Some(match col {
        Column::Bools(v) => i64::from(v[row]),
        Column::Bytes(v) | Column::Chars(v) => i64::from(v[row]),
        Column::Shorts(v) => {
            if v[row] == i16::MIN {
                i64::MIN
            } else {
                i64::from(v[row])
            }
        }
        Column::Ints(v)
        | Column::Months(v)
        | Column::Dates(v)
        | Column::Minutes(v)
        | Column::Seconds(v)
        | Column::Times(v) => {
            if v[row] == i32::MIN {
                i64::MIN
            } else {
                i64::from(v[row])
            }
        }
        Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => v[row],
        _ => return None,
    })
}

fn column_float_at(col: &Column, row: usize) -> Option<f64> {
    Some(ops::num::FloatSlice::new(col)?.at(row))
}

/// Direct Long reductions keep one native word per group. Choose the
/// identity once, including q's result for a group of only nulls.
pub(super) struct LongGroups<'a> {
    source: &'a [i64],
    values: Vec<i64>,
    identity: i64,
    combine: fn(i64, i64) -> i64,
}

impl<'a> LongGroups<'a> {
    pub(super) fn new(kind: FastAggKind, column: &'a Column) -> Option<Self> {
        let Column::Longs(source) = column else {
            return None;
        };
        let (identity, combine): (i64, fn(i64, i64) -> i64) = match kind {
            FastAggKind::Prd => (1, i64::wrapping_mul),
            FastAggKind::Min | FastAggKind::Max => {
                let greatest = matches!(kind, FastAggKind::Max);
                let Value::Long(identity) = extreme_value(column.type_code(), greatest) else {
                    return None;
                };
                (identity, if greatest { i64::max } else { i64::min })
            }
            _ => return None,
        };
        Some(Self {
            source,
            values: Vec::new(),
            identity,
            combine,
        })
    }

    pub(super) fn push(&mut self, group: usize, row: usize) {
        if group == self.values.len() {
            self.values.push(self.identity);
        }
        let x = self.source[row];
        if x != i64::MIN {
            self.values[group] = (self.combine)(self.values[group], x);
        }
    }

    pub(super) fn finish(self, order: &[usize]) -> Column {
        Column::Longs(order.iter().map(|&g| self.values[g]).collect())
    }
}

impl AggState {
    pub(super) fn new(kind: FastAggKind, col: &Column, col2: Option<&Column>) -> Option<Self> {
        let t = col.type_code();
        let state = match kind {
            FastAggKind::Count => State::Count(0),
            FastAggKind::Sum => {
                let out_type = ops::agg::sum_type(t).ok()?;
                if ops::num::is_floaty(t) {
                    State::SumFloat {
                        out_type,
                        sums: FloatSums::default(),
                    }
                } else {
                    State::SumInt { out_type, total: 0 }
                }
            }
            FastAggKind::Prd => {
                let out_type = ops::agg::product_type(t).ok()?;
                if ops::num::is_floaty(t) {
                    State::PrdFloat {
                        out_type,
                        prod: 1.0,
                    }
                } else {
                    State::PrdInt { out_type, prod: 1 }
                }
            }
            FastAggKind::Min | FastAggKind::Max => {
                // Nested tables are aggregated column by column by the evaluator.
                ops::num::FloatSlice::new(col)?;
                match (matches!(kind, FastAggKind::Max), ops::num::is_floaty(t)) {
                    (false, false) => State::MinInt {
                        out_type: t,
                        best: None,
                    },
                    (true, false) => State::MaxInt {
                        out_type: t,
                        best: None,
                    },
                    (false, true) => State::MinFloat {
                        out_type: t,
                        best: None,
                    },
                    (true, true) => State::MaxFloat {
                        out_type: t,
                        best: None,
                    },
                }
            }
            FastAggKind::Avg => {
                ops::num::FloatSlice::new(col)?;
                State::Avg(FloatSums::default())
            }
            FastAggKind::First => State::First {
                null_proto: col.null_item(),
                val: None,
            },
            FastAggKind::Last => State::Last {
                null_proto: col.null_item(),
                val: None,
            },
            FastAggKind::Wsum | FastAggKind::Wavg => {
                let c2 = col2?;
                if t == 10 || c2.type_code() == 10 {
                    return None;
                }
                ops::num::FloatSlice::new(col)?;
                ops::num::FloatSlice::new(c2)?;
                if matches!(kind, FastAggKind::Wsum) {
                    State::Wsum(FloatSums::default())
                } else {
                    State::Wavg(FloatSums::default())
                }
            }
        };
        Some(Self(state))
    }

    pub(super) fn push(
        &mut self,
        col: &Column,
        col2: Option<&Column>,
        row: usize,
    ) -> Result<(), QError> {
        match &mut self.0 {
            State::Count(n) => *n += 1,
            State::SumInt { total, .. } => {
                let v = column_int_at(col, row).ok_or_else(type_error)?;
                if v != i64::MIN {
                    *total = total.wrapping_add(v);
                }
            }
            State::SumFloat { sums, .. } | State::Avg(sums) => {
                let f = column_float_at(col, row).ok_or_else(type_error)?;
                if !f.is_nan() {
                    sums.push([f]);
                }
            }
            State::PrdInt { prod, .. } => {
                let v = column_int_at(col, row).ok_or_else(type_error)?;
                if v != i64::MIN {
                    *prod = prod.wrapping_mul(v);
                }
            }
            State::PrdFloat { prod, .. } => {
                let f = column_float_at(col, row).ok_or_else(type_error)?;
                if !f.is_nan() {
                    *prod *= f;
                }
            }
            State::MinInt { best, .. } => {
                let v = column_int_at(col, row).ok_or_else(type_error)?;
                if v != i64::MIN {
                    *best = Some(match *best {
                        None => v,
                        Some(b) => b.min(v),
                    });
                }
            }
            State::MaxInt { best, .. } => {
                let v = column_int_at(col, row).ok_or_else(type_error)?;
                if v != i64::MIN {
                    *best = Some(match *best {
                        None => v,
                        Some(b) => b.max(v),
                    });
                }
            }
            State::MinFloat { best, .. } => {
                let f = column_float_at(col, row).ok_or_else(type_error)?;
                if !f.is_nan() {
                    *best = Some(match *best {
                        None => f,
                        Some(b) if f < b => f,
                        Some(b) => b,
                    });
                }
            }
            State::MaxFloat { best, .. } => {
                let f = column_float_at(col, row).ok_or_else(type_error)?;
                if !f.is_nan() {
                    *best = Some(match *best {
                        None => f,
                        Some(b) if f > b => f,
                        Some(b) => b,
                    });
                }
            }
            State::First { val, .. } => {
                if val.is_none() {
                    *val = Some(col.item(row));
                }
            }
            State::Last { val, .. } => {
                *val = Some(col.item(row));
            }
            State::Wsum(sums) => {
                let w = column_float_at(col, row).ok_or_else(type_error)?;
                let v = col2
                    .and_then(|c| column_float_at(c, row))
                    .ok_or_else(type_error)?;
                if !w.is_nan() && !v.is_nan() {
                    sums.push([w * v]);
                }
            }
            State::Wavg(sums) => {
                let w = column_float_at(col, row).ok_or_else(type_error)?;
                let v = col2
                    .and_then(|c| column_float_at(c, row))
                    .ok_or_else(type_error)?;
                if !w.is_nan() && !v.is_nan() {
                    sums.push([w * v, w]);
                }
            }
        }
        Ok(())
    }

    pub(super) fn push_rows(
        &mut self,
        a: &Column,
        b: Option<&Column>,
        rows: ops::reduce::Rows<'_>,
    ) -> Result<(), QError> {
        use ops::reduce::Rows;
        if rows.len() == 0 {
            return Ok(());
        }
        match &mut self.0 {
            State::Count(n) => {
                *n += rows.len() as i64;
                return Ok(());
            }
            State::First { .. } => return self.push(a, b, rows.source_row(0)),
            State::Last { .. } => return self.push(a, b, rows.source_row(rows.len() - 1)),
            _ => {}
        }
        if let (State::SumInt { total, .. }, Column::Longs(xs)) = (&mut self.0, a) {
            *total = total.wrapping_add(ops::reduce::sum_long(xs, rows));
            return Ok(());
        }
        /*
         * A whole-column sum starts at lane zero. A second nonempty
         * batch must continue the existing lane cycle without regrouping.
         */
        if matches!(rows, Rows::All(n) if n == a.len()) {
            match &mut self.0 {
                State::SumFloat { sums, .. } | State::Avg(sums) if sums.is_empty() => {
                    *sums = FloatSums::from_column(a)?;
                    return Ok(());
                }
                State::PrdFloat { prod, .. } => return ops::agg::multiply_floats(prod, a),
                State::Wsum(sums) => {
                    return sums.add_pairs(a, b.ok_or_else(type_error)?, |x, y| [x * y]);
                }
                State::Wavg(sums) => {
                    return sums.add_pairs(a, b.ok_or_else(type_error)?, |x, y| [x * y, x]);
                }
                _ => {}
            }
        }
        match rows {
            Rows::All(n) | Rows::FullMatch(n) => (0..n).try_for_each(|i| self.push(a, b, i)),
            Rows::Selected(indices) => indices.iter().try_for_each(|&i| self.push(a, b, i)),
        }
    }

    /// Merge one partial in catalog order. Floating lanes depend on the
    /// preceding valid count, so arbitrary tree reduction is incorrect.
    pub(super) fn combine(&mut self, other: Self) {
        match (&mut self.0, other.0) {
            (State::Count(a), State::Count(b)) => *a += b,
            (State::SumInt { total: a, .. }, State::SumInt { total: b, .. }) => {
                *a = a.wrapping_add(b)
            }
            (State::SumFloat { sums: a, .. }, State::SumFloat { sums: b, .. })
            | (State::Avg(a), State::Avg(b))
            | (State::Wsum(a), State::Wsum(b)) => a.combine(b),
            (State::Wavg(a), State::Wavg(b)) => a.combine(b),
            (State::PrdInt { prod: a, .. }, State::PrdInt { prod: b, .. }) => {
                *a = a.wrapping_mul(b)
            }
            (State::PrdFloat { prod: a, .. }, State::PrdFloat { prod: b, .. }) => *a *= b,
            (State::MinInt { best: a, .. }, State::MinInt { best: b, .. }) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(x.min(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    _ => None,
                };
            }
            (State::MaxInt { best: a, .. }, State::MaxInt { best: b, .. }) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(x.max(y)),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    _ => None,
                };
            }
            (State::MinFloat { best: a, .. }, State::MinFloat { best: b, .. }) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(if y < x { y } else { x }),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    _ => None,
                };
            }
            (State::MaxFloat { best: a, .. }, State::MaxFloat { best: b, .. }) => {
                *a = match (*a, b) {
                    (Some(x), Some(y)) => Some(if y > x { y } else { x }),
                    (Some(x), None) | (None, Some(x)) => Some(x),
                    _ => None,
                };
            }
            (State::First { val: a, .. }, State::First { val: b, .. }) => {
                if a.is_none() {
                    *a = b;
                }
            }
            (State::Last { val: a, .. }, State::Last { val: b @ Some(_), .. }) => {
                *a = b;
            }
            _ => {}
        }
    }

    pub(super) fn finish(self) -> Value {
        match self.0 {
            State::Count(n) => Value::Long(n),
            State::SumInt {
                out_type, total, ..
            } => ops::num::atom_i(out_type, total),
            State::SumFloat { out_type, sums } => ops::num::atom_f(out_type, sums.finish().0),
            State::PrdInt { out_type, prod, .. } => ops::num::atom_i(out_type, prod),
            State::PrdFloat { out_type, prod } => ops::num::atom_f(out_type, prod),
            State::MinInt { out_type, best, .. } => best.map_or_else(
                || extreme_value(out_type, false),
                |v| ops::num::atom_i(out_type, v),
            ),
            State::MaxInt { out_type, best, .. } => best.map_or_else(
                || extreme_value(out_type, true),
                |v| ops::num::atom_i(out_type, v),
            ),
            State::MinFloat { out_type, best } => best.map_or_else(
                || extreme_value(out_type, false),
                |v| ops::num::atom_f(out_type, v),
            ),
            State::MaxFloat { out_type, best } => best.map_or_else(
                || extreme_value(out_type, true),
                |v| ops::num::atom_f(out_type, v),
            ),
            State::Avg(sums) => {
                let (total, n) = sums.finish();
                Value::Float(if n == 0 {
                    f64::NAN
                } else {
                    ops::num::canonical(total / n as f64)
                })
            }
            State::First { null_proto, val } | State::Last { null_proto, val } => {
                val.unwrap_or(null_proto)
            }
            State::Wsum(sums) => Value::Float(ops::num::canonical(sums.finish().0)),
            State::Wavg(sums) => {
                let ([total, weight], _) = sums.totals();
                Value::Float(ops::num::canonical(total / weight))
            }
        }
    }
}

/// A partial sum or product may wrap to the null bit pattern. It is still
/// a total, so it must participate in the next merge without another null test.
struct IntegerTotals {
    out_type: i16,
    values: Vec<i64>,
}

impl IntegerTotals {
    fn new(partial: &AggState) -> Option<Self> {
        let out_type = match partial.0 {
            State::Count(_) => 7,
            State::SumInt { out_type, .. } | State::PrdInt { out_type, .. } => out_type,
            _ => return None,
        };
        Some(Self {
            out_type,
            values: Vec::new(),
        })
    }

    fn merge(&mut self, group: usize, partial: AggState) {
        let previous = self.values.get(group).copied();
        let value = match partial.0 {
            State::Count(n) => previous.unwrap_or(0) + n,
            State::SumInt { total, .. } => previous.unwrap_or(0).wrapping_add(total),
            State::PrdInt { prod, .. } => previous.unwrap_or(1).wrapping_mul(prod),
            _ => unreachable!("partition aggregate types are fixed by the template"),
        };
        if group == self.values.len() {
            self.values.push(value);
        } else {
            self.values[group] = value;
        }
    }

    fn finish(self, order: &[usize]) -> Value {
        let values = order.iter().map(|&g| self.values[g]).collect();
        Value::column(ops::num::column_i(self.out_type, values))
    }
}

/// Accumulated physical partitions, in order of first key encounter.
#[derive(Default)]
pub(super) struct PartitionResults {
    rows: Vec<Vec<AggState>>,
    totals: Vec<IntegerTotals>,
}

impl PartitionResults {
    /// A whole part starts with an identity, even for the first label.
    pub(super) fn whole(
        &mut self,
        new: bool,
        template: &[AggState],
        inputs: &[(Column, Option<Column>)],
        len: usize,
    ) -> Result<(), QError> {
        if new {
            self.rows.push(template.to_vec());
        }
        let row = self.rows.last_mut().expect("group exists");
        for ((target, init), (a, b)) in row.iter_mut().zip(template).zip(inputs) {
            let mut partial = init.clone();
            partial.push_rows(a, b.as_ref(), ops::reduce::Rows::All(len))?;
            target.combine(partial);
        }
        Ok(())
    }

    /// A keyed group takes its first physical partial as-is.
    pub(super) fn merge(&mut self, group: usize, partial: &mut Vec<AggState>) {
        // Only use the compact layout when it can represent every column.
        if self.rows.is_empty() && self.totals.is_empty() {
            self.totals = partial
                .iter()
                .map(IntegerTotals::new)
                .collect::<Option<_>>()
                .unwrap_or_default();
        }
        if !self.totals.is_empty() {
            for (dst, src) in self.totals.iter_mut().zip(partial.drain(..)) {
                dst.merge(group, src);
            }
            return;
        }
        if group == self.rows.len() {
            self.rows.push(std::mem::take(partial));
        } else {
            for (dst, src) in self.rows[group].iter_mut().zip(partial.drain(..)) {
                dst.combine(src);
            }
        }
    }

    pub(super) fn finish_one(mut self) -> impl Iterator<Item = Value> {
        self.rows
            .pop()
            .expect("one row")
            .into_iter()
            .map(AggState::finish)
    }

    pub(super) fn finish_groups(mut self, order: Vec<usize>) -> Vec<Value> {
        if !self.totals.is_empty() {
            return self
                .totals
                .into_iter()
                .map(|column| column.finish(&order))
                .collect();
        }
        // Reserve one value per group. Additional columns grow as states are released.
        let mut columns = vec![Vec::new(); self.rows[0].len()];
        if let Some(first) = columns.first_mut() {
            first.reserve_exact(order.len());
        }
        for group in order {
            let row = std::mem::take(&mut self.rows[group]);
            for (column, state) in columns.iter_mut().zip(row) {
                column.push(state.finish());
            }
        }
        drop(self);
        columns.into_iter().map(Value::from_items).collect()
    }
}

// A compact key can accumulate integer totals and the first/last row
// of each group directly. Local IDs never cross a partition boundary.
// Emit ordinary AggStates in encounter order for the catalog merger.
fn direct_partials(
    key: &Column, len: usize, inputs: &[(Column, Option<Column>)], template: &[AggState],
    threads: usize, emit: &mut impl FnMut(usize, &mut Vec<AggState>),
) -> Result<bool, QError> {
    use super::query::grouped::{BLOCK, DirectKey};
    #[derive(Clone, Copy)]
    struct Group {
        first: usize,
        last: usize,
        count: i64,
    }
    if len < 16_384 || key.len() != len { return Ok(false); }
    let mut measures = Vec::new();
    for (state, (column, _)) in template.iter().zip(inputs) {
        match (&state.0, column) {
            (State::Count(_) | State::First { .. } | State::Last { .. }, _) => {}
            (State::SumInt { .. }, Column::Longs(xs)) if xs.len() == len => measures.push(&xs[..]),
            _ => return Ok(false),
        }
    }
    let Some(key) = DirectKey::try_from(key) else { return Ok(false) };
    let domain = key.domain();
    let workers = threads.min(len / 65_536).max(1);
    let slot = size_of::<Group>() + measures.len() * size_of::<i64>() + size_of::<usize>();
    if domain > len / 4 || !crate::memory::fits_scratch(domain.saturating_mul(slot).saturating_mul(workers)) {
        return Ok(false);
    }
    let parts = crate::pool::map_chunks(len, BLOCK, 65_536, workers, |range| {
        let mut groups = vec![Group { first: usize::MAX, last: 0, count: 0 }; domain];
        let mut sums = vec![vec![0i64; domain]; measures.len()];
        let mut ids = [0u32; BLOCK];
        for start in (range.clone()).step_by(BLOCK) {
            let n = (range.end - start).min(BLOCK);
            let ids = &mut ids[..n];
            key.fill_ids_only(start, ids);
            for (i, &id) in ids.iter().enumerate() {
                let group = &mut groups[id as usize];
                group.first = group.first.min(start + i);
                group.last = start + i;
                group.count += 1;
            }
            for (values, totals) in measures.iter().zip(&mut sums) {
                for (&id, &value) in ids.iter().zip(&values[start..start + n]) {
                    if value != i64::MIN {
                        let total = &mut totals[id as usize];
                        *total = total.wrapping_add(value);
                    }
                }
            }
        }
        (groups, sums)
    });
    let mut parts = parts.into_iter();
    let (mut groups, mut sums) = parts.next().unwrap();
    for (other, partials) in parts {
        for (a, b) in groups.iter_mut().zip(other) {
            if b.count == 0 { continue; }
            a.first = a.first.min(b.first);
            a.last = b.last;
            a.count += b.count;
        }
        for (totals, partial) in sums.iter_mut().zip(partials) {
            for (a, &b) in totals.iter_mut().zip(&partial) { *a = a.wrapping_add(b); }
        }
    }
    let mut active: Vec<_> = (0..domain).filter(|&i| groups[i].count != 0).collect();
    active.sort_unstable_by_key(|&i| groups[i].first);
    let mut states = Vec::new();
    for id in active {
        let group = groups[id];
        let mut totals = sums.iter();
        states.clear();
        states.extend_from_slice(template);
        for (state, (column, _)) in states.iter_mut().zip(inputs) {
            match &mut state.0 {
                State::Count(n) => *n += group.count,
                State::SumInt { total, .. } => *total = total.wrapping_add(totals.next().unwrap()[id]),
                State::First { .. } => state.push(column, None, group.first)?,
                State::Last { .. } => state.push(column, None, group.last)?,
                _ => unreachable!(),
            }
        }
        emit(group.first, &mut states);
    }
    Ok(true)
}

/// Keep one ordered aggregate state per large group in this part. Small
/// groups pay only for their rows until the final pass. A batch continues
/// the same state, so it introduces no new floating-point combine boundary.
pub(super) fn grouped_states(
    keys: &[&Column],
    len: usize,
    inputs: &[(Column, Option<Column>)],
    template: &[AggState],
    threads: usize,
    mut emit: impl FnMut(usize, &mut Vec<AggState>),
) -> Result<(), QError> {
    use ops::reduce::Rows;
    use std::collections::HashMap;
    if let [key] = keys && direct_partials(key, len, inputs, template, threads, &mut emit)? {
        return Ok(());
    }
    let push = |states: &mut [AggState], rows: &[usize], tail: bool| -> Result<(), QError> {
        for (state, (a, b)) in states.iter_mut().zip(inputs) {
            // A nonempty suffix always remains. Only it can contain the final cell.
            if !tail && matches!(state.0, State::Last { .. }) {
                continue;
            }
            state.push_rows(a, b.as_ref(), Rows::Selected(rows))?;
        }
        Ok(())
    };
    // Let the avoided growth cover the partial state, even in wide projections.
    let words = std::mem::size_of_val(template) / size_of::<usize>();
    let limit = words.max(256).next_power_of_two();
    let mut pending = HashMap::new();
    let groups = ops::order::group_batches(
        keys,
        len,
        |i| i,
        limit,
        |rep, rows| {
            let states = pending.entry(rep).or_insert_with(|| template.to_vec());
            push(states, rows, false)
        },
    )?;
    // A new global key takes ownership. A merge leaves the buffer for the next key.
    let mut states = Vec::new();
    for (rep, members) in groups {
        if let Some(batched) = pending.remove(&rep) {
            states = batched;
        } else {
            states.clear();
            states.reserve_exact(template.len());
            states.extend_from_slice(template);
        }
        push(&mut states, &members, true)?;
        emit(rep, &mut states);
    }
    Ok(())
}

#[test]
fn direct_partition_groups_preserve_first_last_order_nulls_and_wrapped_totals() {
    let n = 196_673;
    let raw: Vec<_> = [3, i64::MIN, 1, 3, -2, 1, 0].into_iter().cycle().take(n).collect();
    let keys = Column::Longs(raw.clone().into());
    let amounts = Column::Longs([i64::MAX, 1, 0, i64::MIN, 2, -3, 1 << 62].into_iter().cycle().take(n).collect());
    let seq = Column::Longs((0..n as i64).collect());
    let inputs = vec![
        (amounts.clone(), None), (amounts, None), (seq.clone(), None),
        (seq.clone(), None), (seq, None),
    ];
    let template: Vec<_> = [FastAggKind::Count, FastAggKind::Sum, FastAggKind::Sum, FastAggKind::First, FastAggKind::Last]
        .into_iter().zip(&inputs).map(|(kind, (col, _))| AggState::new(kind, col, None).unwrap()).collect();
    let mut expected: Vec<(usize, Vec<AggState>)> = Vec::new();
    for (i, key) in raw.iter().enumerate() {
        let id = expected.iter().position(|(rep, _)| raw[*rep] == *key).unwrap_or_else(|| {
            expected.push((i, template.clone()));
            expected.len() - 1
        });
        for (state, (col, _)) in expected[id].1.iter_mut().zip(&inputs) {
            state.push(col, None, i).unwrap();
        }
    }
    for threads in [1, 4] {
        let mut pos = 0;
        let ok = direct_partials(&keys, n, &inputs, &template, threads, &mut |rep, states| {
            assert_eq!(rep, expected[pos].0);
            assert_eq!(states.len(), template.len());
            for (got, want) in states.drain(..).zip(&expected[pos].1) {
                assert!(got.finish().identical(&want.clone().finish()));
            }
            pos += 1;
        }).unwrap();
        assert!(ok);
        assert_eq!(pos, expected.len());
    }
}

#[test]
fn partition_integer_columns_keep_full_partials_until_projection() {
    let order = [2, 0, 1];
    for tag in [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19] {
        let c = ops::num::column_i(
            tag,
            vec![i64::MAX, 1, i64::MIN, 2, i64::MIN + 1, -3, 0, 1 << 62, 2],
        );
        let template: Vec<_> = [FastAggKind::Sum, FastAggKind::Prd, FastAggKind::Count]
            .into_iter()
            .filter_map(|kind| AggState::new(kind, &c, None))
            .collect();
        let mut groups = PartitionResults::default();
        let mut reference = vec![template.clone(); 3];
        for (group, rows) in [
            (0, &[0, 1][..]),
            (1, &[7, 8]),
            (2, &[2]),
            (1, &[5]),
            (0, &[3]),
            (2, &[4, 6]),
            (1, &[2]),
        ] {
            let mut partial = template.clone();
            for (dst, state) in reference[group].iter_mut().zip(&mut partial) {
                state
                    .push_rows(&c, None, ops::reduce::Rows::Selected(rows))
                    .unwrap();
                dst.combine(state.clone());
            }
            groups.merge(group, &mut partial);
            assert!(partial.is_empty());
        }
        let columns = groups.finish_groups(order.to_vec());
        assert_eq!(columns.len(), template.len());
        for (i, column) in columns.iter().enumerate() {
            let expected = Value::from_items(
                order
                    .iter()
                    .map(|&g| reference[g][i].clone().finish())
                    .collect(),
            );
            assert!(column.identical(&expected), "tag {tag}, aggregate {i}");
        }
    }
}

#[test]
fn partition_results_finish_once_in_key_order() {
    let c = Column::Longs(vec![7, -3, 0, i64::MIN, 4].into());
    let mut groups = PartitionResults::default();
    for (group, row) in [(0, 0), (1, 1), (2, 2), (0, 3), (1, 4)] {
        let mut partial: Vec<_> = [
            FastAggKind::Count,
            FastAggKind::Sum,
            FastAggKind::First,
            FastAggKind::Last,
        ]
        .into_iter()
        .map(|kind| {
            let mut state = AggState::new(kind, &c, None).unwrap();
            state.push(&c, None, row).unwrap();
            state
        })
        .collect();
        groups.merge(group, &mut partial);
        assert!(partial.is_empty());
    }
    let columns = groups.finish_groups(vec![2, 0, 1]);
    let expected = [[1, 2, 2], [0, 7, 1], [0, 7, -3], [0, i64::MIN, 4]];
    assert_eq!(columns.len(), expected.len());
    for (column, values) in columns.iter().zip(expected) {
        assert!(column.identical(&Value::column(Column::Longs(values.to_vec().into()))));
    }
}

#[test]
fn aggregate_batches_preserve_selected_order_types_and_sentinels() {
    use crate::{Builtin, ops::reduce::Rows};
    let order = [4, 2, 1, 0, 0, 2, 4, 5, 6, 3, 5, 0, 1];
    let extremes = [i64::MAX, i64::MIN + 1, i64::MIN, 0, -3, 2, 7];
    for t in [1, 4, 5, 6, 7, 8, 9, 10, 12, 13, 14, 15, 16, 17, 18, 19] {
        let c = if ops::num::is_floaty(t) {
            ops::num::column_f(t, vec![1e16, -1e16, f64::NAN, -0.0, 0.0, 1.0, 0.1])
        } else {
            ops::num::column_i(t, extremes.to_vec())
        };
        for indices in [&order[..], &order[..0], &order[1..7]] {
            let input = Value::Vector(c.select_rows(indices));
            for (kind, op) in [
                (FastAggKind::Sum, Builtin::Sum),
                (FastAggKind::Prd, Builtin::Prd),
                (FastAggKind::Min, Builtin::Min),
                (FastAggKind::Max, Builtin::Max),
                (FastAggKind::Avg, Builtin::Avg),
            ] {
                let reference = ops::agg::aggregate(op, &input);
                let Some(mut state) = AggState::new(kind, &c, None) else {
                    assert!(reference.is_err(), "{kind:?} {t}");
                    continue;
                };
                for part in indices.chunks(3) {
                    state.push_rows(&c, None, Rows::Selected(part)).unwrap();
                }
                assert!(
                    state.finish().identical(&reference.unwrap()),
                    "{kind:?} {t} {indices:?}"
                );
            }
            for kind in [FastAggKind::First, FastAggKind::Last, FastAggKind::Count] {
                let mut state = AggState::new(kind, &c, None).unwrap();
                for part in indices.chunks(3) {
                    state.push_rows(&c, None, Rows::Selected(part)).unwrap();
                    state.push_rows(&c, None, Rows::Selected(&[])).unwrap();
                }
                let expected = match kind {
                    FastAggKind::Count => Value::Long(indices.len() as i64),
                    FastAggKind::First => indices
                        .first()
                        .map_or_else(|| c.null_item(), |&i| c.item(i)),
                    FastAggKind::Last => {
                        indices.last().map_or_else(|| c.null_item(), |&i| c.item(i))
                    }
                    _ => unreachable!(),
                };
                assert!(
                    state.finish().identical(&expected),
                    "{kind:?} {t} {indices:?}"
                );
            }
        }
    }
}

#[test]
fn aggregate_count_accepts_an_empty_prototype_for_virtual_rows() {
    use crate::ops::reduce::Rows;
    let c = Column::Longs(Default::default());
    let mut count = AggState::new(FastAggKind::Count, &c, None).unwrap();
    count.push_rows(&c, None, Rows::All(17)).unwrap();
    count.push_rows(&c, None, Rows::Selected(&[4, 6])).unwrap();
    assert_eq!(count.finish(), Value::Long(19));
}

#[test]
fn first_and_last_keep_whole_cells_across_empty_batches_and_partials() {
    use crate::ops::reduce::Rows;
    let c = Column::Mixed(
        vec![
            Value::Vector(Column::Longs(vec![1, 2].into())),
            Value::Long(9),
            Value::Long(i64::MIN),
            Value::Vector(Column::Ints(vec![3, 5].into())),
        ]
        .into(),
    );
    for (kind, expected) in [(FastAggKind::First, 2), (FastAggKind::Last, 3)] {
        let empty = AggState::new(kind, &c, None).unwrap();
        let mut result = empty.clone();
        let mut batch = empty.clone();
        for rows in [
            Rows::All(0),
            Rows::Selected(&[2, 0, 3, 2, 1]),
            Rows::All(c.len()),
            Rows::FullMatch(c.len()),
            Rows::Selected(&[1, 3, 0, 3]),
            Rows::Selected(&[]),
        ] {
            let mut partial = empty.clone();
            partial.push_rows(&c, None, rows).unwrap();
            result.combine(partial);
            batch.push_rows(&c, None, rows).unwrap();
        }
        for state in [result, batch] {
            assert!(state.finish().identical(&c.item(expected)));
        }
        assert!(empty.finish().identical(&c.null_item()));
    }
}

#[test]
fn full_float_batches_and_partial_merges_follow_the_scalar_lane_order() {
    use crate::ops::reduce::Rows;
    let mut random = fastrand::Rng::with_seed(618);
    let inputs = [
        0.0,
        -0.0,
        f64::NAN,
        1.0,
        -1.0,
        1e16,
        -1e16,
        1e-16,
        0.1,
        123.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for kind in [
        FastAggKind::Sum,
        FastAggKind::Avg,
        FastAggKind::Wavg,
        FastAggKind::Wsum,
        FastAggKind::Prd,
    ] {
        for tag in [6, 7, 8, 9] {
            for mode in 0..3 {
                let mut generated = |n: usize| {
                    let xs: Vec<_> = (0..n)
                        .map(|i| match mode {
                            0 => [1e16, 0.0, -1e16, 1.0, 0.0, 0.0, 0.0, 0.0][i % 8],
                            1 => inputs[random.usize(..10)],
                            _ => inputs[random.usize(..inputs.len())],
                        })
                        .collect();
                    ops::num::column_f(tag, xs)
                };
                let prototype = generated(0);
                let empty = AggState::new(kind, &prototype, Some(&prototype)).unwrap();
                let mut by_row = empty.clone();
                let mut by_batch = empty.clone();
                let mut parts = empty.clone();
                let mut reference = empty.clone();
                for n in [1, 16, 0, 7, 9, 127, 128, 129, 517] {
                    let (x, y) = (generated(n), generated(n));
                    let mut scalar = empty.clone();
                    let mut batch = empty.clone();
                    for i in 0..n {
                        scalar.push(&x, Some(&y), i).unwrap();
                        by_row.push(&x, Some(&y), i).unwrap();
                    }
                    batch.push_rows(&x, Some(&y), Rows::All(n)).unwrap();
                    by_batch.push_rows(&x, Some(&y), Rows::All(n)).unwrap();
                    let bits = |s: &AggState| match s.clone().finish() {
                        Value::Float(x) => x.to_bits(),
                        Value::Real(x) => u64::from(x.to_bits()),
                        Value::Long(x) => x as u64,
                        Value::Int(x) => x as u64,
                        x => panic!("{x:?}"),
                    };
                    assert_eq!(bits(&batch), bits(&scalar), "{kind:?} {tag} {mode} {n}");
                    assert_eq!(bits(&by_batch), bits(&by_row), "{kind:?} {tag} {mode} {n}");
                    parts.combine(batch);
                    reference.combine(scalar);
                    assert_eq!(bits(&parts), bits(&reference), "{kind:?} {tag} {mode} {n}");
                }
            }
        }
    }
}
