//! Direct reads of pinned q columns for simple SQL aggregates and pages.
//! All other shapes, including policy-materialized relations, stay on the
//! general executor. SQL sentinels and widening rules differ from q's.
use super::{
    AggKind, AggState, BinaryOp, BoundExpr, BoundFrom, BoundSelect, ExecGuard,
    SqlError, SqlResult, SqlType, SqlValue, StatementSnapshots, overflow,
};
use crate::{Column, Table, sql::types::TableSnapshot};
use std::collections::BinaryHeap;

fn integer(expr: &BoundExpr, params: &[SqlValue]) -> Option<i64> {
    let value = match expr {
        BoundExpr::Literal { value, .. } => value,
        BoundExpr::Param { index, .. } => params.get(*index)?,
        _ => return None,
    };
    match value {
        SqlValue::SmallInt(v) => Some(i64::from(*v)),
        SqlValue::Integer(v) => Some(i64::from(*v)),
        SqlValue::BigInt(v) => Some(*v),
        _ => None,
    }
}

fn longs<'a>(table: &'a Table, expr: &BoundExpr) -> Option<&'a [i64]> {
    let BoundExpr::ColumnRef { ordinal, data_type: SqlType::BigInt } = expr else { return None };
    let Column::Longs(values) = &table.columns().get(*ordinal)?.1 else { return None };
    Some(values)
}

struct Filter<'a> {
    column: &'a [i64],
    op: BinaryOp,
    bound: i64,
}

impl Filter<'_> {
    fn test(&self, i: usize) -> bool {
        let v = self.column[i];
        v != i64::MIN && match self.op {
            BinaryOp::Eq => v == self.bound,
            BinaryOp::NotEq => v != self.bound,
            BinaryOp::Lt => v < self.bound,
            BinaryOp::LtEq => v <= self.bound,
            BinaryOp::Gt => v > self.bound,
            BinaryOp::GtEq => v >= self.bound,
            _ => unreachable!(),
        }
    }
}

enum Plan<'a> {
    Aggregate { values: Option<&'a [i64]> },
    Page { columns: Vec<usize>, order: Option<Sort<'a>>, skip: usize, take: usize },
}

struct Sort<'a> {
    key: &'a [i64],
    descending: bool,
    nulls_first: bool,
}

fn plan<'a>(s: &BoundSelect, table: &'a Table, params: &[SqlValue]) -> Option<Plan<'a>> {
    if s.distinct || !s.windows.is_empty() || s.qualify.is_some() || s.having.is_some()
        || !s.group_by.is_empty() || !s.grouping_sets.is_empty()
    {
        return None;
    }
    if s.is_grouped {
        let [spec] = s.aggregates.as_slice() else { return None };
        if !matches!(s.projection.as_slice(), [BoundExpr::AggregateRef { index: 0, .. }])
            || spec.distinct || spec.filter.is_some() || !spec.order_by.is_empty()
            || !spec.within_group.is_empty() || !s.order_by.is_empty()
            || s.limit.is_some() || s.offset.is_some()
        {
            return None;
        }
        let values = match spec.kind {
            AggKind::Sum | AggKind::Count => Some(longs(table, spec.arg.as_ref()?)?),
            AggKind::CountStar => None,
            _ => return None,
        };
        return Some(Plan::Aggregate { values });
    }
    let limit = s.limit.as_ref()?;
    if limit.with_ties { return None; }
    let take = usize::try_from(integer(&limit.count, params)?).ok()?;
    let skip = match &s.offset {
        Some(e) => usize::try_from(integer(e, params)?).ok()?,
        None => 0,
    };
    let k = skip.checked_add(take)?;
    if k > 4096 || !crate::memory::fits_scratch(k * size_of::<(bool, i64, usize)>()) {
        return None;
    }
    let columns = s.projection.iter().map(|expr| match expr {
        BoundExpr::ColumnRef { ordinal, .. } => Some(*ordinal),
        _ => None,
    }).collect::<Option<Vec<_>>>()?;
    let order = match s.order_by.as_slice() {
        [] => None,
        [order] => {
            let expr = match &order.expr {
                BoundExpr::ProjectionRef { index, .. } => s.projection.get(*index)?,
                expr => expr,
            };
            Some(Sort {
                key: longs(table, expr)?,
                descending: order.desc,
                nulls_first: order.nulls_first.unwrap_or(order.desc),
            })
        }
        _ => return None,
    };
    Some(Plan::Page { columns, order, skip, take })
}

/// The general scan maps every cell before WHERE, including unprojected
/// columns. If a conversion can fail, let it report the first error in
/// the original row order. No text is allocated during this check.
fn valid_columns(table: &Table, guard: ExecGuard<'_>) -> Result<bool, SqlError> {
    for (_, col) in table.columns() {
        macro_rules! check {
            ($xs:expr, $invalid:expr) => {
                for chunk in $xs.chunks(16_384) {
                    guard.check()?;
                    if chunk.iter().any($invalid) { return Ok(false); }
                }
            };
        }
        match col {
            Column::Longs(v) => { check!(v, |&x| x == i64::MAX || x == i64::MIN + 1); }
            Column::Ints(v) => { check!(v, |&x| x == i32::MAX || x == i32::MIN + 1); }
            Column::Shorts(v) => { check!(v, |&x| x == i16::MAX || x == i16::MIN + 1); }
            Column::Symbols(v) => { check!(v, |s| s.as_utf8().is_none()); }
            Column::Bools(_) | Column::Bytes(_) | Column::Reals(_) | Column::Floats(_) => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

pub(super) fn execute(
    s: &BoundSelect,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    guard: ExecGuard<'_>,
) -> Result<Option<SqlResult>, SqlError> {
    let Some(BoundFrom::BaseTable { table_key, col_count, sample: None }) = &s.from else {
        return Ok(None);
    };
    let Some(snapshot @ TableSnapshot::QTable { table, .. }) = snapshots.get(table_key) else {
        return Ok(None);
    };
    let Some(plan) = plan(s, table, params) else { return Ok(None) };
    let predicate = match &s.where_clause {
        None => None,
        Some(BoundExpr::Binary { op, left, right, compare_type: Some(SqlType::BigInt), .. })
            if matches!(op, BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq) =>
        {
            let Some(column) = longs(table, left) else { return Ok(None) };
            let Some(bound) = integer(right, params) else { return Ok(None) };
            Some(Filter { column, op: *op, bound })
        }
        _ => return Ok(None),
    };
    let n = table.row_count();
    guard.check_rows(n, *col_count)?;
    if !valid_columns(table, guard)? {
        return Ok(None);
    }
    let passes = |i| predicate.as_ref().is_none_or(|p| p.test(i));
    let rows = match plan {
        Plan::Aggregate { values } => {
            let mut state = AggState::new(&s.aggregates[0]);
            for i in 0..n {
                if i & 1023 == 0 { guard.check()?; }
                if !passes(i) { continue; }
                if let Some(v) = values {
                    if v[i] == i64::MIN { continue; }
                    if state.kind == AggKind::Sum {
                        state.sum_i128 = state.sum_i128.checked_add(i128::from(v[i])).ok_or_else(overflow)?;
                        state.has_value = true;
                    }
                }
                state.count = state.count.checked_add(1).ok_or_else(overflow)?;
            }
            vec![vec![state.finish()?]]
        }
        Plan::Page { columns, order, skip, take } => {
            let k = skip + take;
            let mut heap = BinaryHeap::new();
            let mut positions = Vec::new();
            if take > 0 {
                for i in 0..n {
                    if i & 1023 == 0 { guard.check()?; }
                    if !passes(i) { continue; }
                    if let Some(sort) = &order {
                        let x = sort.key[i];
                        let last = (x == i64::MIN) != sort.nulls_first;
                        let entry = (last, if sort.descending { !x } else { x }, i);
                        if heap.len() < k {
                            heap.push(entry);
                        } else if let Some(mut worst) = heap.peek_mut() && entry < *worst {
                            *worst = entry;
                        }
                    } else {
                        positions.push(i);
                        if positions.len() == k { break; }
                    }
                }
            }
            positions.extend(heap.into_sorted_vec().into_iter().map(|(_, _, i)| i));
            positions.into_iter().skip(skip).map(|i| {
                guard.check()?;
                columns.iter().map(|&c| snapshot.cell(i, c)).collect::<Result<Vec<_>, _>>()
            }).collect::<Result<Vec<_>, _>>()?
        }
    };
    guard.check_rows(rows.len(), s.fields.len())?;
    Ok(Some(SqlResult { fields: s.fields.clone(), rows }))
}
