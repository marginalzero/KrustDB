//! SQL executor over pinned statement snapshots.

mod equality;
mod scan;

use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::atomic::Ordering as AtomicOrdering,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use super::{
    SqlExecOptions,
    ast::{BinaryOp, Expr, FrameExclude, FrameUnits, JoinKind, Quantifier, SetOpKind, TruthTest, UnaryOp},
    binder::{
        AggKind, BoundAggregate, BoundExpr, BoundFrameBound, BoundFrom, BoundJoinCond, BoundLimit,
        BoundMatchRecognize, BoundOrderBy, BoundQuery, BoundRecursiveCte, BoundSelect,
        BoundSetExpr, BoundStatement, BoundValues, BoundWindow, BoundWindowKind,
        StatementSnapshots,
    },
    decimal,
    error::{SqlError, SqlErrorCode, SqlErrorPhase},
    json,
    key::{RowKey, SqlKey, sort_cmp},
    scalar,
    types::{SqlField, SqlResult, SqlType, SqlValue},
    tz,
};

#[derive(Clone, Copy)]
struct ExecGuard<'a> {
    options: &'a SqlExecOptions,
}

impl<'a> ExecGuard<'a> {
    fn check(&self) -> Result<(), SqlError> {
        if let Some(cancel) = &self.options.cancel
            && cancel.load(AtomicOrdering::Relaxed)
        {
            return Err(SqlError::new(
                SqlErrorCode::QueryCanceled,
                SqlErrorPhase::Execute,
                "canceling statement due to user request",
            ));
        }
        if let Some(deadline) = self.options.deadline
            && Instant::now() >= deadline
        {
            return Err(SqlError::new(
                SqlErrorCode::QueryCanceled,
                SqlErrorPhase::Execute,
                "canceling statement due to statement timeout",
            ));
        }
        Ok(())
    }

    fn check_rows(&self, rows: usize, width: usize) -> Result<(), SqlError> {
        self.check()?;
        if let Some(limit) = self.options.max_rows
            && rows > limit
        {
            return Err(SqlError::new(
                SqlErrorCode::InsufficientResources,
                SqlErrorPhase::Execute,
                format!("query exceeded maximum row limit ({limit})"),
            ));
        }
        if let Some(mem_limit) = self.options.max_memory_bytes {
            let approx = rows.saturating_mul(width.max(1)).saturating_mul(32);
            if approx > mem_limit {
                return Err(SqlError::new(
                    SqlErrorCode::InsufficientResources,
                    SqlErrorPhase::Execute,
                    format!("query exceeded maximum memory limit ({mem_limit} bytes)"),
                ));
            }
        }
        Ok(())
    }
}

pub fn execute_statement_top(
    stmt: &BoundStatement,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    options: &SqlExecOptions,
) -> Result<SqlResult, SqlError> {
    let guard = ExecGuard { options };
    guard.check()?;
    match stmt {
        BoundStatement::Query(query) => {
            execute_query_top_guarded(query, snapshots, params, guard)
        }
        BoundStatement::Explain { analyze, query, .. } => {
            let bound_params = bind_params(&query.param_types, params)?;
            let metrics = if *analyze {
                let start = Instant::now();
                let res = execute_query_top_guarded(query, snapshots, &bound_params, guard)?;
                Some((res.rows.len(), start.elapsed().as_micros()))
            } else {
                None
            };
            Ok(format_explain_plan(query, metrics))
        }
    }
}

pub fn execute_query_top(
    query: &BoundQuery,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
) -> Result<SqlResult, SqlError> {
    let defaults = SqlExecOptions::default();
    execute_query_top_guarded(query, snapshots, params, ExecGuard { options: &defaults })
}

fn execute_query_top_guarded(
    query: &BoundQuery,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    guard: ExecGuard<'_>,
) -> Result<SqlResult, SqlError> {
    guard.check()?;
    let bound_params = bind_params(&query.param_types, params)?;
    let cte_env: HashMap<String, Vec<Vec<SqlValue>>> = HashMap::new();
    let clock_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    execute_query(query, snapshots, &bound_params, &[], &cte_env, clock_ns, guard)
}

fn format_explain_plan(query: &BoundQuery, analyze: Option<(usize, u128)>) -> SqlResult {
    let mut lines = Vec::new();
    let schema: Vec<String> = query
        .fields
        .iter()
        .map(|f| format!("{}:{}", f.name, f.data_type))
        .collect();
    if let Some((actual_rows, elapsed_us)) = analyze {
        lines.push(format!(
            "ExplainAnalyze [actual_rows={actual_rows}, elapsed_us={elapsed_us}] -> ({})",
            schema.join(", ")
        ));
    } else {
        lines.push(format!("Explain [read-only] -> ({})", schema.join(", ")));
    }
    describe_query(query, 1, &mut lines);
    SqlResult {
        fields: vec![SqlField::computed("plan", SqlType::Varchar, false)],
        rows: lines.into_iter().map(|s| vec![SqlValue::Varchar(s)]).collect(),
    }
}

fn describe_query(query: &BoundQuery, indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    if !query.with.is_empty() {
        for cte in &query.with {
            out.push(format!("{pad}CTE {}", cte.name));
            describe_query(&cte.query, indent + 1, out);
        }
    }
    if query.limit.is_some() || query.offset.is_some() {
        out.push(format!("{pad}LimitOffset"));
    }
    if !query.order_by.is_empty() {
        out.push(format!("{pad}Sort (keys={})", query.order_by.len()));
    }
    describe_set_expr(&query.body, indent, out);
}

fn describe_set_expr(body: &BoundSetExpr, indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    match body {
        BoundSetExpr::Select(sel) => {
            if sel.limit.is_some() || sel.offset.is_some() {
                out.push(format!("{pad}LimitOffset"));
            }
            if !sel.order_by.is_empty() {
                out.push(format!("{pad}Sort (keys={})", sel.order_by.len()));
            }
            if sel.distinct {
                out.push(format!("{pad}Distinct"));
            }
            out.push(format!("{pad}Project (cols={})", sel.projection.len()));
            if !sel.windows.is_empty() {
                out.push(format!("{pad}  Window (funcs={})", sel.windows.len()));
            }
            if sel.is_grouped {
                out.push(format!(
                    "{pad}  Aggregate (groups={}, aggs={})",
                    sel.group_by.len(),
                    sel.aggregates.len()
                ));
            }
            if sel.where_clause.is_some() {
                out.push(format!("{pad}  Filter"));
            }
            if let Some(from) = &sel.from {
                describe_from(from, indent + 1, out);
            } else {
                out.push(format!("{pad}  SingleRow"));
            }
        }
        BoundSetExpr::Values(v) => {
            out.push(format!("{pad}Values (rows={}, cols={})", v.rows.len(), v.fields.len()));
        }
        BoundSetExpr::SetOp { op, all, left, right, .. } => {
            out.push(format!(
                "{pad}SetOp ({:?}{})",
                op,
                if *all { " ALL" } else { " DISTINCT" }
            ));
            describe_set_expr(left, indent + 1, out);
            describe_set_expr(right, indent + 1, out);
        }
        BoundSetExpr::Parenthesized(q) => describe_query(q, indent, out),
    }
}

fn describe_from(from: &BoundFrom, indent: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(indent);
    match from {
        BoundFrom::BaseTable { table_key, col_count, .. } => {
            out.push(format!("{pad}Scan {table_key} (cols={col_count})"));
        }
        BoundFrom::CteRef { name, col_count } => {
            out.push(format!("{pad}CteScan {name} (cols={col_count})"));
        }
        BoundFrom::Derived { query, .. } => {
            out.push(format!("{pad}SubqueryScan"));
            describe_query(query, indent + 1, out);
        }
        BoundFrom::TableFunction { name, col_count, .. } => {
            out.push(format!("{pad}TableFunction {name} (cols={col_count})"));
        }
        BoundFrom::MatchRecognize { source, .. } => {
            out.push(format!("{pad}MatchRecognize"));
            describe_from(source, indent + 1, out);
        }
        BoundFrom::Join { left, right, kind, .. } => {
            out.push(format!("{pad}Join ({kind:?})"));
            describe_from(left, indent + 1, out);
            describe_from(right, indent + 1, out);
        }
    }
}

fn bind_params(expected: &[SqlType], provided: &[SqlValue]) -> Result<Vec<SqlValue>, SqlError> {
    if provided.len() < expected.len() {
        return Err(SqlError::new(
            SqlErrorCode::UndefinedParameter,
            SqlErrorPhase::Execute,
            format!("expected {} parameter(s), got {}", expected.len(), provided.len()),
        ));
    }
    if provided.len() > expected.len() {
        return Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Execute,
            format!("expected {} parameter(s), got {}", expected.len(), provided.len()),
        ));
    }
    let mut out = Vec::with_capacity(provided.len());
    for (i, (val, ty)) in provided.iter().zip(expected.iter()).enumerate() {
        out.push(val.coerce_to(*ty).map_err(|e| {
            SqlError::new(
                e.code(),
                SqlErrorPhase::Execute,
                format!("parameter ${}: {}", i + 1, e.message()),
            )
        })?);
    }
    Ok(out)
}

#[derive(Clone, Debug)]
struct OuterRow<'a> {
    row: Option<&'a [SqlValue]>,
    group_keys: Option<&'a [SqlValue]>,
}

struct EvalCtx<'a> {
    snapshots: &'a StatementSnapshots,
    cte_env: &'a HashMap<String, Vec<Vec<SqlValue>>>,
    outer_frames: &'a [OuterRow<'a>],
    row: Option<&'a [SqlValue]>,
    params: &'a [SqlValue],
    group_keys: Option<&'a [SqlValue]>,
    agg_values: Option<&'a [SqlValue]>,
    win_values: Option<&'a [SqlValue]>,
    proj_values: Option<&'a [SqlValue]>,
    clock_ns: i64,
    guard: ExecGuard<'a>,
}

impl<'a> EvalCtx<'a> {
    fn for_row(
        snapshots: &'a StatementSnapshots,
        cte_env: &'a HashMap<String, Vec<Vec<SqlValue>>>,
        outer_frames: &'a [OuterRow<'a>],
        row: Option<&'a [SqlValue]>,
        params: &'a [SqlValue],
        clock_ns: i64,
        guard: ExecGuard<'a>,
    ) -> Self {
        Self {
            snapshots,
            cte_env,
            outer_frames,
            row,
            params,
            group_keys: None,
            agg_values: None,
            win_values: None,
            proj_values: None,
            clock_ns,
            guard,
        }
    }

    fn push_outer(&'a self) -> Vec<OuterRow<'a>> {
        let mut next = self.outer_frames.to_vec();
        next.push(OuterRow { row: self.row, group_keys: self.group_keys });
        next
    }
}

fn execute_query(
    query: &BoundQuery,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    parent_ctes: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<SqlResult, SqlError> {
    guard.check()?;
    let mut cte_env = parent_ctes.clone();
    for cte in &query.with {
        let rows = if let Some(rec) = &cte.recursive {
            execute_recursive_cte(&cte.name, rec, snapshots, params, outer_frames, &cte_env, clock_ns, guard)?
        } else {
            execute_query(&cte.query, snapshots, params, outer_frames, &cte_env, clock_ns, guard)?.rows
        };
        guard.check_rows(rows.len(), cte.fields.len())?;
        cte_env.insert(cte.name.clone(), rows);
    }

    let mut result = execute_set_expr(&query.body, snapshots, params, outer_frames, &cte_env, clock_ns, guard)?;

    if !query.order_by.is_empty() || query.offset.is_some() || query.limit.is_some() {
        let mut entries: Vec<(Vec<SqlValue>, Vec<SqlValue>)> = Vec::with_capacity(result.rows.len());
        for row in result.rows {
            guard.check()?;
            let ctx = EvalCtx {
                snapshots,
                cte_env: &cte_env,
                outer_frames,
                row: None,
                params,
                group_keys: None,
                agg_values: None,
                win_values: None,
                proj_values: Some(&row),
                clock_ns,
                guard,
            };
            let mut skeys = Vec::with_capacity(query.order_by.len());
            for o in &query.order_by {
                skeys.push(eval_expr(&o.expr, &ctx)?);
            }
            entries.push((row, skeys));
        }
        result.rows = apply_order_and_pagination(
            entries,
            &query.order_by,
            query.offset.as_ref(),
            query.limit.as_ref(),
            snapshots,
            &cte_env,
            outer_frames,
            params,
            clock_ns,
            guard,
        )?;
    }

    guard.check_rows(result.rows.len(), result.fields.len())?;
    Ok(result)
}

fn execute_set_expr(
    body: &BoundSetExpr,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<SqlResult, SqlError> {
    guard.check()?;
    match body {
        BoundSetExpr::Select(select) => {
            execute_select(select, snapshots, params, outer_frames, cte_env, clock_ns, guard)
        }
        BoundSetExpr::Values(values) => {
            execute_values(values, snapshots, params, outer_frames, cte_env, clock_ns, guard)
        }
        BoundSetExpr::Parenthesized(q) => {
            execute_query(q, snapshots, params, outer_frames, cte_env, clock_ns, guard)
        }
        BoundSetExpr::SetOp { op, all, left, right, col_types, fields } => {
            let lres = execute_set_expr(left, snapshots, params, outer_frames, cte_env, clock_ns, guard)?;
            let rres = execute_set_expr(right, snapshots, params, outer_frames, cte_env, clock_ns, guard)?;
            let lrows = coerce_rows(lres.rows, col_types)?;
            let rrows = coerce_rows(rres.rows, col_types)?;

            let rows = match (op, *all) {
                (SetOpKind::Union, true) => {
                    let mut out = lrows;
                    out.extend(rrows);
                    out
                }
                (SetOpKind::Union, false) => {
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrows.into_iter().chain(rrows) {
                        if seen.insert(RowKey::from_values(&r)) {
                            out.push(r);
                        }
                    }
                    out
                }
                (SetOpKind::Intersect, false) => {
                    let right_set: HashSet<RowKey> =
                        rrows.iter().map(|r| RowKey::from_values(r)).collect();
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrows {
                        let k = RowKey::from_values(&r);
                        if right_set.contains(&k) && seen.insert(k) {
                            out.push(r);
                        }
                    }
                    out
                }
                (SetOpKind::Intersect, true) => {
                    let mut right_counts: HashMap<RowKey, usize> = HashMap::new();
                    for r in &rrows {
                        *right_counts.entry(RowKey::from_values(r)).or_insert(0) += 1;
                    }
                    let mut out = Vec::new();
                    for r in lrows {
                        let k = RowKey::from_values(&r);
                        if let Some(c) = right_counts.get_mut(&k)
                            && *c > 0
                        {
                            *c -= 1;
                            out.push(r);
                        }
                    }
                    out
                }
                (SetOpKind::Except, false) => {
                    let right_set: HashSet<RowKey> =
                        rrows.iter().map(|r| RowKey::from_values(r)).collect();
                    let mut seen = HashSet::new();
                    let mut out = Vec::new();
                    for r in lrows {
                        let k = RowKey::from_values(&r);
                        if !right_set.contains(&k) && seen.insert(k) {
                            out.push(r);
                        }
                    }
                    out
                }
                (SetOpKind::Except, true) => {
                    let mut right_counts: HashMap<RowKey, usize> = HashMap::new();
                    for r in &rrows {
                        *right_counts.entry(RowKey::from_values(r)).or_insert(0) += 1;
                    }
                    let mut out = Vec::new();
                    for r in lrows {
                        let k = RowKey::from_values(&r);
                        if let Some(c) = right_counts.get_mut(&k)
                            && *c > 0
                        {
                            *c -= 1;
                        } else {
                            out.push(r);
                        }
                    }
                    out
                }
            };
            Ok(SqlResult { fields: fields.clone(), rows })
        }
    }
}

fn coerce_rows(rows: Vec<Vec<SqlValue>>, col_types: &[SqlType]) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut crow = Vec::with_capacity(row.len());
        for (v, ty) in row.into_iter().zip(col_types) {
            if v.is_null() || *ty == SqlType::Null {
                crow.push(v);
            } else {
                crow.push(v.coerce_to(*ty)?);
            }
        }
        out.push(crow);
    }
    Ok(out)
}

fn execute_values(
    values: &BoundValues,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<SqlResult, SqlError> {
    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, None, params, clock_ns, guard);
    let mut rows = Vec::with_capacity(values.rows.len());
    for raw_row in &values.rows {
        guard.check()?;
        let mut row = Vec::with_capacity(raw_row.len());
        for (expr, target) in raw_row.iter().zip(&values.col_types) {
            let v = eval_expr(expr, &ctx)?;
            row.push(if *target == SqlType::Null { v } else { v.coerce_to(*target)? });
        }
        rows.push(row);
    }
    guard.check_rows(rows.len(), values.fields.len())?;
    Ok(SqlResult { fields: values.fields.clone(), rows })
}

fn eval_from(
    from: &BoundFrom,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    guard.check()?;
    match from {
        BoundFrom::BaseTable { table_key, col_count, sample } => {
            let snap = snapshots.get(table_key).expect("base table snapshotted");
            let rc = snap.row_count();
            guard.check_rows(rc, *col_count)?;
            let sample_params = match sample {
                Some((pct_expr, seed_expr)) => {
                    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, None, params, clock_ns, guard);
                    let pct = to_f64(&eval_expr(pct_expr, &ctx)?)?;
                    if !(0.0..=100.0).contains(&pct) {
                        return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "TABLESAMPLE percentage must be between 0 and 100"));
                    }
                    let seed = match seed_expr {
                        Some(se) => to_i64(&eval_expr(se, &ctx)?)? as u64,
                        None => 0x9e37_79b9_7f4a_7c15,
                    };
                    Some((pct, seed))
                }
                None => None,
            };
            let mut rng = sample_params.map_or(0u64, |(_, s)| s ^ 0x517c_c1b7_2722_0a95);
            let mut rows = Vec::with_capacity(rc);
            for r in 0..rc {
                if (r & 1023) == 0 {
                    guard.check()?;
                }
                if let Some((pct, _)) = sample_params {
                    if pct <= 0.0 {
                        continue;
                    }
                    if pct < 100.0 {
                        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        let u = ((rng >> 11) as f64) / ((1u64 << 53) as f64) * 100.0;
                        if u >= pct {
                            continue;
                        }
                    }
                }
                let mut row = Vec::with_capacity(*col_count);
                for c in 0..*col_count {
                    row.push(snap.cell(r, c)?);
                }
                rows.push(row);
            }
            Ok(rows)
        }
        BoundFrom::CteRef { name, .. } => Ok(cte_env.get(name).expect("CTE materialized").clone()),
        BoundFrom::Derived { query, lateral, .. } => {
            let frames = if *lateral { outer_frames } else { &[] };
            let res = execute_query(query, snapshots, params, frames, cte_env, clock_ns, guard)?;
            Ok(res.rows)
        }
        BoundFrom::TableFunction { name, args, with_ordinality, .. } => {
            let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, None, params, clock_ns, guard);
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_expr(a, &ctx)?);
            }
            match name.as_str() {
                "generate_series" => {
                    if vals.iter().any(SqlValue::is_null) {
                        return Ok(Vec::new());
                    }
                    let start = to_i64(&vals[0])?;
                    let stop = to_i64(&vals[1])?;
                    let step = if vals.len() == 3 { to_i64(&vals[2])? } else { 1 };
                    if step == 0 {
                        return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "generate_series step cannot be zero"));
                    }
                    let mut rows = Vec::new();
                    let mut cur = start;
                    let mut ord = 1i64;
                    while (step > 0 && cur <= stop) || (step < 0 && cur >= stop) {
                        guard.check()?;
                        let mut row = vec![SqlValue::BigInt(cur)];
                        if *with_ordinality {
                            row.push(SqlValue::BigInt(ord));
                        }
                        rows.push(row);
                        guard.check_rows(rows.len(), if *with_ordinality { 2 } else { 1 })?;
                        ord += 1;
                        match cur.checked_add(step) {
                            Some(n) => cur = n,
                            None => break,
                        }
                    }
                    Ok(rows)
                }
                "unnest" => {
                    let SqlValue::Array(items) = &vals[0] else {
                        return Ok(Vec::new());
                    };
                    guard.check_rows(items.len(), if *with_ordinality { 2 } else { 1 })?;
                    let mut rows = Vec::with_capacity(items.len());
                    for (idx, item) in items.iter().enumerate() {
                        let mut row = vec![item.clone()];
                        if *with_ordinality {
                            row.push(SqlValue::BigInt((idx + 1) as i64));
                        }
                        rows.push(row);
                    }
                    Ok(rows)
                }
                _ => Err(SqlError::new(SqlErrorCode::FeatureNotSupported, SqlErrorPhase::Execute, format!("unsupported table function '{name}'"))),
            }
        }
        BoundFrom::MatchRecognize { source, spec } => {
            let src_rows = eval_from(source, snapshots, params, outer_frames, cte_env, clock_ns, guard)?;
            execute_match_recognize(&src_rows, spec, snapshots, params, outer_frames, cte_env, clock_ns, guard)
        }
        BoundFrom::Join { left, right, kind, left_width, right_width, condition } => {
            let lrows = eval_from(left, snapshots, params, outer_frames, cte_env, clock_ns, guard)?;
            if let BoundFrom::Derived { query, lateral: true, .. } = right.as_ref() {
                return execute_lateral_join(
                    &lrows,
                    query,
                    *kind,
                    *left_width,
                    *right_width,
                    condition,
                    snapshots,
                    params,
                    outer_frames,
                    cte_env,
                    clock_ns,
                    guard,
                );
            }
            let rrows = eval_from(right, snapshots, params, outer_frames, cte_env, clock_ns, guard)?;
            execute_join(
                &lrows,
                &rrows,
                *kind,
                *left_width,
                *right_width,
                condition,
                snapshots,
                params,
                outer_frames,
                cte_env,
                clock_ns,
                guard,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_lateral_join(
    lrows: &[Vec<SqlValue>],
    right_query: &BoundQuery,
    kind: JoinKind,
    lw: usize,
    rw: usize,
    condition: &BoundJoinCond,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    let mut out = Vec::new();
    for lr in lrows {
        guard.check()?;
        let mut next_outer = outer_frames.to_vec();
        next_outer.push(OuterRow { row: Some(lr.as_slice()), group_keys: None });
        let rres = execute_query(right_query, snapshots, params, &next_outer, cte_env, clock_ns, guard)?;
        let mut matched_any = false;
        for rr in &rres.rows {
            let mut combined = Vec::with_capacity(lw + rw);
            combined.extend_from_slice(lr);
            combined.extend_from_slice(rr);
            let ok = match condition {
                BoundJoinCond::None => true,
                BoundJoinCond::On(expr) => {
                    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(&combined), params, clock_ns, guard);
                    matches!(eval_expr(expr, &ctx)?, SqlValue::Boolean(true))
                }
                BoundJoinCond::Using(_) => true,
            };
            if ok {
                matched_any = true;
                out.push(combined);
                guard.check_rows(out.len(), lw + rw)?;
            }
        }
        if !matched_any && matches!(kind, JoinKind::Left | JoinKind::Full) {
            let mut combined = Vec::with_capacity(lw + rw);
            combined.extend_from_slice(lr);
            combined.resize(lw + rw, SqlValue::Null);
            out.push(combined);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn execute_join(
    lrows: &[Vec<SqlValue>],
    rrows: &[Vec<SqlValue>],
    kind: JoinKind,
    lw: usize,
    rw: usize,
    condition: &BoundJoinCond,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    let using_len = match condition {
        BoundJoinCond::Using(pairs) => pairs.len(),
        _ => 0,
    };
    let mut out = Vec::new();
    let mut right_matched = matches!(kind, JoinKind::Right | JoinKind::Full).then(|| vec![false; rrows.len()]);

    let build_row = |l: Option<&[SqlValue]>, r: Option<&[SqlValue]>| -> Result<Vec<SqlValue>, SqlError> {
        let mut combined = Vec::with_capacity(lw + rw + using_len);
        match l {
            Some(lr) => combined.extend_from_slice(lr),
            None => combined.resize(lw, SqlValue::Null),
        }
        match r {
            Some(rr) => combined.extend_from_slice(rr),
            None => combined.resize(lw + rw, SqlValue::Null),
        }
        if let BoundJoinCond::Using(pairs) = condition {
            for &(lo, ro, common_ty) in pairs {
                let lv = &combined[lo];
                let rv = &combined[lw + ro];
                let merged = if !lv.is_null() {
                    lv.coerce_to(common_ty)?
                } else if !rv.is_null() {
                    rv.coerce_to(common_ty)?
                } else {
                    SqlValue::Null
                };
                combined.push(merged);
            }
        }
        Ok(combined)
    };

    let columns = equality::Columns::extract(condition, lw);
    let index = equality::Index::build(lrows, rrows, columns.as_ref(), guard)?;
    for lr in lrows {
        guard.check()?;
        let mut l_matched = false;
        let first = match &index {
            Some(index) => index.first(lr),
            None => (!rrows.is_empty()).then_some(0),
        };
        let candidates = std::iter::successors(first, |&i| match &index {
            Some(index) => index.next(i),
            None => (i + 1 < rrows.len()).then_some(i + 1),
        });
        for ri in candidates {
            let rr = &rrows[ri];
            let mut evaluated = None;
            let matched = index.is_some() || match condition {
                BoundJoinCond::None => true,
                BoundJoinCond::On(expr) => {
                    let combined = build_row(Some(lr), Some(rr))?;
                    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(&combined), params, clock_ns, guard);
                    let ok = matches!(eval_expr(expr, &ctx)?, SqlValue::Boolean(true));
                    evaluated = Some(combined);
                    ok
                }
                BoundJoinCond::Using(pairs) => {
                    let mut all_eq = true;
                    for &(lo, ro, common_ty) in pairs {
                        let lv = &lr[lo];
                        let rv = &rr[ro];
                        if lv.is_null() || rv.is_null() || compare_values(lv, rv, Some(common_ty))? != Ordering::Equal {
                            all_eq = false;
                            break;
                        }
                    }
                    all_eq
                }
            };
            if matched {
                l_matched = true;
                if let Some(flags) = &mut right_matched { flags[ri] = true; }
                out.push(match evaluated {
                    Some(row) => row,
                    None => build_row(Some(lr), Some(rr))?,
                });
                guard.check_rows(out.len(), lw + rw + using_len)?;
            }
        }
        if !l_matched && matches!(kind, JoinKind::Left | JoinKind::Full) {
            out.push(build_row(Some(lr), None)?);
            guard.check_rows(out.len(), lw + rw + using_len)?;
        }
    }

    if let Some(right_matched) = right_matched {
        for (ri, rr) in rrows.iter().enumerate() {
            if !right_matched[ri] {
                out.push(build_row(None, Some(rr))?);
                guard.check_rows(out.len(), lw + rw + using_len)?;
            }
        }
    }

    Ok(out)
}

struct AggState {
    kind: AggKind,
    distinct: bool,
    seen: HashSet<SqlKey>,
    count: i64,
    sum_i64: i64,
    sum_i128: i128,
    sum_f64: f64,
    f64_vals: Vec<f64>,
    pair_vals: Vec<(f64, f64)>,
    str_items: Vec<(String, Vec<SqlValue>)>,
    delim: Option<String>,
    ordered_vals: Vec<SqlValue>,
    target_val: Option<SqlValue>,
    order_meta: Vec<(bool, Option<bool>)>,
    has_value: bool,
    ext: Option<SqlValue>,
    arg_type: SqlType,
    out_type: SqlType,
}

impl AggState {
    fn new(spec: &BoundAggregate) -> Self {
        let meta_src = if !spec.within_group.is_empty() { &spec.within_group } else { &spec.order_by };
        let order_meta = meta_src.iter().map(|o| (o.desc, o.nulls_first)).collect();
        Self {
            kind: spec.kind,
            distinct: spec.distinct,
            seen: HashSet::new(),
            count: 0,
            sum_i64: 0,
            sum_i128: 0,
            sum_f64: 0.0,
            f64_vals: Vec::new(),
            pair_vals: Vec::new(),
            str_items: Vec::new(),
            delim: None,
            ordered_vals: Vec::new(),
            target_val: None,
            order_meta,
            has_value: false,
            ext: None,
            arg_type: spec.arg_type,
            out_type: spec.data_type,
        }
    }

    fn feed_with_ctx(&mut self, spec: &BoundAggregate, ctx: &EvalCtx<'_>) -> Result<(), SqlError> {
        match self.kind {
            AggKind::RegrSlope | AggKind::RegrIntercept => {
                let y = eval_expr(spec.arg.as_ref().unwrap(), ctx)?;
                let x = eval_expr(spec.extra_arg.as_ref().unwrap(), ctx)?;
                if !y.is_null() && !x.is_null() {
                    self.pair_vals.push((to_f64(&x)?, to_f64(&y)?));
                    self.has_value = true;
                }
                Ok(())
            }
            AggKind::StringAgg => {
                let v = eval_expr(spec.arg.as_ref().unwrap(), ctx)?;
                let d = eval_expr(spec.extra_arg.as_ref().unwrap(), ctx)?;
                if !v.is_null() {
                    let SqlValue::Varchar(s) = scalar::explicit_cast(&v, SqlType::Varchar)? else {
                        return Err(type_err("STRING_AGG expects text"));
                    };
                    if let SqlValue::Varchar(sep) = d {
                        self.delim = Some(sep);
                    }
                    let mut okeys = Vec::with_capacity(spec.order_by.len());
                    for o in &spec.order_by {
                        okeys.push(eval_expr(&o.expr, ctx)?);
                    }
                    self.str_items.push((s, okeys));
                    self.has_value = true;
                }
                Ok(())
            }
            AggKind::PercentileDisc | AggKind::HypotheticalRank => {
                if self.target_val.is_none() {
                    self.target_val = Some(eval_expr(spec.arg.as_ref().unwrap(), ctx)?);
                }
                let v = eval_expr(&spec.within_group[0].expr, ctx)?;
                if !v.is_null() {
                    self.ordered_vals.push(v);
                    self.has_value = true;
                }
                Ok(())
            }
            _ => match &spec.arg {
                None => self.feed(SqlValue::Null),
                Some(arg) => self.feed(eval_expr(arg, ctx)?),
            },
        }
    }

    fn feed(&mut self, value: SqlValue) -> Result<(), SqlError> {
        if self.kind == AggKind::CountStar {
            self.count = self.count.checked_add(1).ok_or_else(overflow)?;
            return Ok(());
        }
        if value.is_null() {
            return Ok(());
        }
        if self.distinct {
            let key = SqlKey::from_value(&value);
            if !self.seen.insert(key) {
                return Ok(());
            }
        }
        self.count = self.count.checked_add(1).ok_or_else(overflow)?;
        self.has_value = true;
        match self.kind {
            AggKind::CountStar | AggKind::Count => {}
            AggKind::Sum | AggKind::Avg => match self.arg_type {
                SqlType::SmallInt | SqlType::Integer => {
                    let v = to_i64(&value)?;
                    if self.kind == AggKind::Sum {
                        self.sum_i64 = self.sum_i64.checked_add(v).ok_or_else(overflow)?;
                    } else {
                        self.sum_i128 = self.sum_i128.checked_add(i128::from(v)).ok_or_else(overflow)?;
                    }
                }
                SqlType::BigInt => {
                    self.sum_i128 = self.sum_i128.checked_add(i128::from(to_i64(&value)?)).ok_or_else(overflow)?;
                }
                SqlType::Decimal { .. } => {
                    let (coeff, _) = to_decimal(&value)?;
                    self.sum_i128 = self.sum_i128.checked_add(coeff).ok_or_else(overflow)?;
                }
                SqlType::Real | SqlType::Double => {
                    self.sum_f64 += to_f64(&value)?;
                }
                _ => {}
            },
            AggKind::VarSamp | AggKind::VarPop | AggKind::StddevSamp | AggKind::StddevPop => {
                self.f64_vals.push(to_f64(&value)?);
            }
            AggKind::Min => match &self.ext {
                None => self.ext = Some(value),
                Some(cur) => {
                    if compare_values(&value, cur, None)? == Ordering::Less {
                        self.ext = Some(value);
                    }
                }
            },
            AggKind::Max => match &self.ext {
                None => self.ext = Some(value),
                Some(cur) => {
                    if compare_values(&value, cur, None)? == Ordering::Greater {
                        self.ext = Some(value);
                    }
                }
            },
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self) -> Result<SqlValue, SqlError> {
        match self.kind {
            AggKind::CountStar | AggKind::Count => Ok(SqlValue::BigInt(self.count)),
            AggKind::Min | AggKind::Max => Ok(self.ext.unwrap_or(SqlValue::Null)),
            AggKind::Sum => {
                if !self.has_value { return Ok(SqlValue::Null); }
                match self.out_type {
                    SqlType::BigInt => Ok(SqlValue::BigInt(self.sum_i64)),
                    SqlType::Decimal { scale, .. } => {
                        if self.sum_i128.unsigned_abs() > decimal::MAX_COEFF as u128 { return Err(overflow()); }
                        Ok(SqlValue::Decimal { coeff: self.sum_i128, scale })
                    }
                    SqlType::Double => Ok(SqlValue::Double(self.sum_f64)),
                    _ => Ok(SqlValue::Null),
                }
            }
            AggKind::Avg => {
                if !self.has_value { return Ok(SqlValue::Null); }
                match self.out_type {
                    SqlType::Decimal { scale, .. } => {
                        let arg_scale = match self.arg_type { SqlType::Decimal { scale: s, .. } => s, _ => 0 };
                        let coeff = decimal::div(self.sum_i128, arg_scale, i128::from(self.count), 0, scale)?;
                        Ok(SqlValue::Decimal { coeff, scale })
                    }
                    SqlType::Double => Ok(SqlValue::Double(self.sum_f64 / (self.count as f64))),
                    _ => Ok(SqlValue::Null),
                }
            }
            AggKind::VarSamp | AggKind::VarPop | AggKind::StddevSamp | AggKind::StddevPop => {
                let n = self.f64_vals.len();
                let is_sample = matches!(self.kind, AggKind::VarSamp | AggKind::StddevSamp);
                if n == 0 || (is_sample && n < 2) {
                    return Ok(SqlValue::Null);
                }
                let mean = self.f64_vals.iter().sum::<f64>() / (n as f64);
                let ss: f64 = self.f64_vals.iter().map(|v| (v - mean) * (v - mean)).sum();
                let denom = if is_sample { (n - 1) as f64 } else { n as f64 };
                let var = ss / denom;
                let res = if matches!(self.kind, AggKind::StddevSamp | AggKind::StddevPop) {
                    var.sqrt()
                } else {
                    var
                };
                Ok(SqlValue::Double(res))
            }
            AggKind::RegrSlope | AggKind::RegrIntercept => {
                let n = self.pair_vals.len();
                if n < 2 {
                    return Ok(SqlValue::Null);
                }
                let mx = self.pair_vals.iter().map(|(x, _)| *x).sum::<f64>() / (n as f64);
                let my = self.pair_vals.iter().map(|(_, y)| *y).sum::<f64>() / (n as f64);
                let sxx: f64 = self.pair_vals.iter().map(|(x, _)| (x - mx) * (x - mx)).sum();
                if sxx == 0.0 {
                    return Ok(SqlValue::Null);
                }
                let sxy: f64 = self.pair_vals.iter().map(|(x, y)| (x - mx) * (y - my)).sum();
                let slope = sxy / sxx;
                if self.kind == AggKind::RegrSlope {
                    Ok(SqlValue::Double(slope))
                } else {
                    Ok(SqlValue::Double(my - slope * mx))
                }
            }
            AggKind::StringAgg => {
                if !self.has_value {
                    return Ok(SqlValue::Null);
                }
                if !self.order_meta.is_empty() {
                    let meta = &self.order_meta;
                    self.str_items.sort_by(|a, b| {
                        for (i, &(desc, nf)) in meta.iter().enumerate() {
                            let ord = sort_cmp(&a.1[i], &b.1[i], desc, nf);
                            if ord != Ordering::Equal {
                                return ord;
                            }
                        }
                        Ordering::Equal
                    });
                }
                let sep = self.delim.as_deref().unwrap_or("");
                let joined = self.str_items.into_iter().map(|(s, _)| s).collect::<Vec<_>>().join(sep);
                Ok(SqlValue::Varchar(joined))
            }
            AggKind::PercentileDisc => {
                if !self.has_value {
                    return Ok(SqlValue::Null);
                }
                let p = to_f64(self.target_val.as_ref().unwrap())?;
                if !(0.0..=1.0).contains(&p) {
                    return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "percentile must be between 0 and 1"));
                }
                let (desc, nf) = self.order_meta.first().copied().unwrap_or((false, None));
                self.ordered_vals.sort_by(|a, b| sort_cmp(a, b, desc, nf));
                let idx = if p == 0.0 {
                    0
                } else {
                    ((p * self.ordered_vals.len() as f64).ceil() as usize).saturating_sub(1).min(self.ordered_vals.len() - 1)
                };
                Ok(self.ordered_vals[idx].clone())
            }
            AggKind::HypotheticalRank => {
                let Some(target) = self.target_val else {
                    return Ok(SqlValue::BigInt(1));
                };
                let (desc, nf) = self.order_meta.first().copied().unwrap_or((false, None));
                let mut before = 0i64;
                for v in &self.ordered_vals {
                    if sort_cmp(v, &target, desc, nf) == Ordering::Less {
                        before += 1;
                    }
                }
                Ok(SqlValue::BigInt(before + 1))
            }
        }
    }
}

enum StageRow<'a> {
    Raw(&'a [SqlValue]),
    Grouped { gkeys: Vec<SqlValue>, aggs: Vec<SqlValue> },
}

fn execute_select(
    select: &BoundSelect,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<SqlResult, SqlError> {
    guard.check()?;
    if let Some(result) = scan::execute(select, snapshots, params, guard)? {
        return Ok(result);
    }
    let source_rows: Vec<Vec<SqlValue>> = match &select.from {
        Some(from) => eval_from(from, snapshots, params, outer_frames, cte_env, clock_ns, guard)?,
        None => vec![Vec::new()],
    };

    let mut passing_rows: Vec<&[SqlValue]> = Vec::new();
    for (idx, row) in source_rows.iter().enumerate() {
        if (idx & 1023) == 0 {
            guard.check()?;
        }
        if let Some(pred) = &select.where_clause {
            let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(row), params, clock_ns, guard);
            match eval_expr(pred, &ctx)? {
                SqlValue::Boolean(true) => {}
                SqlValue::Boolean(false) | SqlValue::Null => continue,
                other => return Err(type_err(format!("WHERE predicate evaluated to non-boolean {}", other.data_type()))),
            }
        }
        passing_rows.push(row);
    }

    // Build post-WHERE / post-GROUP+HAVING rows before window evaluation.
    let mut stage_rows: Vec<StageRow<'_>> = Vec::new();
    if select.is_grouped {
        let mut groups: Vec<(Vec<SqlValue>, Vec<AggState>)> = Vec::new();
        let active_sets: Vec<Vec<usize>> = if select.grouping_sets.is_empty() {
            vec![(0..select.group_by.len()).collect()]
        } else {
            select.grouping_sets.clone()
        };

        for gset in &active_sets {
            if gset.is_empty() {
                let states: Vec<AggState> = select.aggregates.iter().map(AggState::new).collect();
                let base_idx = groups.len();
                groups.push((vec![SqlValue::Null; select.group_by.len()], states));
                for &row in &passing_rows {
                    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(row), params, clock_ns, guard);
                    feed_aggregates(&select.aggregates, &mut groups[base_idx].1, &ctx)?;
                }
            } else {
                let mut set_map: HashMap<RowKey, usize> = HashMap::new();
                for &row in &passing_rows {
                    let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(row), params, clock_ns, guard);
                    let mut full_keys = vec![SqlValue::Null; select.group_by.len()];
                    let mut subset_keys = Vec::with_capacity(gset.len());
                    for &gidx in gset {
                        let v = eval_expr(&select.group_by[gidx], &ctx)?;
                        subset_keys.push(v.clone());
                        full_keys[gidx] = v;
                    }
                    let rk = RowKey::from_values(&subset_keys);
                    let gi = match set_map.get(&rk) {
                        Some(&i) => i,
                        None => {
                            let i = groups.len();
                            let states: Vec<AggState> = select.aggregates.iter().map(AggState::new).collect();
                            groups.push((full_keys, states));
                            set_map.insert(rk, i);
                            i
                        }
                    };
                    feed_aggregates(&select.aggregates, &mut groups[gi].1, &ctx)?;
                }
            }
        }

        for (gkeys, states) in groups {
            let mut aggs = Vec::with_capacity(states.len());
            for s in states { aggs.push(s.finish()?); }
            if let Some(having) = &select.having {
                let hctx = EvalCtx {
                    snapshots,
                    cte_env,
                    outer_frames,
                    row: None,
                    params,
                    group_keys: Some(&gkeys),
                    agg_values: Some(&aggs),
                    win_values: None,
                    proj_values: None,
                    clock_ns,
                    guard,
                };
                match eval_expr(having, &hctx)? {
                    SqlValue::Boolean(true) => {}
                    SqlValue::Boolean(false) | SqlValue::Null => continue,
                    other => return Err(type_err(format!("HAVING must be BOOLEAN, not {}", other.data_type()))),
                }
            }
            stage_rows.push(StageRow::Grouped { gkeys, aggs });
        }
    } else {
        for &src_row in &passing_rows {
            stage_rows.push(StageRow::Raw(src_row));
        }
    }

    // Evaluate all window functions over stage_rows -> win_matrix[row_idx][win_idx].
    let win_matrix = if select.windows.is_empty() {
        Vec::new()
    } else {
        eval_windows(&select.windows, &stage_rows, snapshots, cte_env, outer_frames, params, clock_ns, guard)?
    };

    let mut entries: Vec<(Vec<SqlValue>, Vec<SqlValue>)> = Vec::with_capacity(stage_rows.len());
    for (idx, srow) in stage_rows.iter().enumerate() {
        if (idx & 1023) == 0 {
            guard.check()?;
        }
        let wins = if win_matrix.is_empty() { None } else { Some(win_matrix[idx].as_slice()) };
        let (raw_row, gkeys, aggs) = match srow {
            StageRow::Raw(r) => (Some(*r), None, None),
            StageRow::Grouped { gkeys, aggs } => (None, Some(gkeys.as_slice()), Some(aggs.as_slice())),
        };
        let pctx = EvalCtx {
            snapshots,
            cte_env,
            outer_frames,
            row: raw_row,
            params,
            group_keys: gkeys,
            agg_values: aggs,
            win_values: wins,
            proj_values: None,
            clock_ns,
            guard,
        };
        if let Some(qpred) = &select.qualify {
            match eval_expr(qpred, &pctx)? {
                SqlValue::Boolean(true) => {}
                SqlValue::Boolean(false) | SqlValue::Null => continue,
                other => return Err(type_err(format!("QUALIFY must be BOOLEAN, not {}", other.data_type()))),
            }
        }
        let mut row = Vec::with_capacity(select.projection.len());
        for p in &select.projection { row.push(eval_expr(p, &pctx)?); }
        let sctx = EvalCtx {
            snapshots,
            cte_env,
            outer_frames,
            row: raw_row,
            params,
            group_keys: gkeys,
            agg_values: aggs,
            win_values: wins,
            proj_values: Some(&row),
            clock_ns,
            guard,
        };
        let mut skeys = Vec::with_capacity(select.order_by.len());
        for o in &select.order_by { skeys.push(eval_expr(&o.expr, &sctx)?); }
        entries.push((row, skeys));
    }

    if select.distinct {
        let mut seen = HashSet::new();
        entries.retain(|(row, _)| seen.insert(RowKey::from_values(row)));
    }

    let rows = apply_order_and_pagination(
        entries,
        &select.order_by,
        select.offset.as_ref(),
        select.limit.as_ref(),
        snapshots,
        cte_env,
        outer_frames,
        params,
        clock_ns,
        guard,
    )?;

    guard.check_rows(rows.len(), select.fields.len())?;
    Ok(SqlResult { fields: select.fields.clone(), rows })
}

#[allow(clippy::too_many_arguments)]
fn eval_windows(
    windows: &[BoundWindow],
    stage_rows: &[StageRow<'_>],
    snapshots: &StatementSnapshots,
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    outer_frames: &[OuterRow<'_>],
    params: &[SqlValue],
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    guard.check()?;
    let n_rows = stage_rows.len();
    let mut matrix = vec![vec![SqlValue::Null; windows.len()]; n_rows];

    let make_ctx = |idx: usize| -> EvalCtx<'_> {
        let (raw_row, gkeys, aggs) = match &stage_rows[idx] {
            StageRow::Raw(r) => (Some(*r), None, None),
            StageRow::Grouped { gkeys, aggs } => (None, Some(gkeys.as_slice()), Some(aggs.as_slice())),
        };
        EvalCtx {
            snapshots,
            cte_env,
            outer_frames,
            row: raw_row,
            params,
            group_keys: gkeys,
            agg_values: aggs,
            win_values: None,
            proj_values: None,
            clock_ns,
            guard,
        }
    };

    for (widx, win) in windows.iter().enumerate() {
        // Group row indices by PARTITION BY key.
        let mut parts: Vec<Vec<usize>> = Vec::new();
        let mut part_map: HashMap<RowKey, usize> = HashMap::new();
        for ridx in 0..n_rows {
            let ctx = make_ctx(ridx);
            let mut pkeys = Vec::with_capacity(win.partition_by.len());
            for pe in &win.partition_by {
                pkeys.push(eval_expr(pe, &ctx)?);
            }
            let rk = RowKey::from_values(&pkeys);
            if let Some(&p) = part_map.get(&rk) {
                parts[p].push(ridx);
            } else {
                let p = parts.len();
                part_map.insert(rk, p);
                parts.push(vec![ridx]);
            }
        }

        for part in parts {
            // Compute ORDER BY keys for each row in partition and sort stably.
            let mut keyed: Vec<(usize, Vec<SqlValue>)> = Vec::with_capacity(part.len());
            for &ridx in &part {
                let ctx = make_ctx(ridx);
                let mut okeys = Vec::with_capacity(win.order_by.len());
                for o in &win.order_by {
                    okeys.push(eval_expr(&o.expr, &ctx)?);
                }
                keyed.push((ridx, okeys));
            }
            if !win.order_by.is_empty() {
                keyed.sort_by(|a, b| {
                    for (i, item) in win.order_by.iter().enumerate() {
                        let ord = sort_cmp(&a.1[i], &b.1[i], item.desc, item.nulls_first);
                        if ord != Ordering::Equal { return ord; }
                    }
                    Ordering::Equal
                });
            }

            let plen = keyed.len();
            // Compute peer group boundaries: peer_start[i]..=peer_end[i] (inclusive).
            let mut peer_start = vec![0usize; plen];
            let mut peer_end = vec![0usize; plen];
            let mut group_id = vec![0usize; plen];
            let mut group_ranges: Vec<(usize, usize)> = Vec::new();
            let mut cur_start = 0usize;
            for i in 0..plen {
                let is_peer = i > 0
                    && (win.order_by.is_empty()
                        || keyed[i].1.iter().zip(keyed[i - 1].1.iter()).enumerate().all(|(k, (a, b))| {
                            sort_cmp(a, b, win.order_by[k].desc, win.order_by[k].nulls_first) == Ordering::Equal
                        }));
                if i > 0 && !is_peer {
                    let gid = group_ranges.len();
                    group_ranges.push((cur_start, i - 1));
                    for j in cur_start..i {
                        peer_start[j] = cur_start;
                        peer_end[j] = i - 1;
                        group_id[j] = gid;
                    }
                    cur_start = i;
                }
            }
            if plen > 0 {
                let gid = group_ranges.len();
                group_ranges.push((cur_start, plen - 1));
                for j in cur_start..plen {
                    peer_start[j] = cur_start;
                    peer_end[j] = plen - 1;
                    group_id[j] = gid;
                }
            }

            for pos in 0..plen {
                let ridx = keyed[pos].0;
                let ctx = make_ctx(ridx);
                let val = match &win.kind {
                    BoundWindowKind::RowNumber => SqlValue::BigInt((pos + 1) as i64),
                    BoundWindowKind::Rank => SqlValue::BigInt((peer_start[pos] + 1) as i64),
                    BoundWindowKind::DenseRank => SqlValue::BigInt((group_id[pos] + 1) as i64),
                    BoundWindowKind::PercentRank => {
                        if plen <= 1 {
                            SqlValue::Double(0.0)
                        } else {
                            SqlValue::Double((peer_start[pos] as f64) / ((plen - 1) as f64))
                        }
                    }
                    BoundWindowKind::CumeDist => {
                        SqlValue::Double(((peer_end[pos] + 1) as f64) / (plen as f64))
                    }
                    BoundWindowKind::Ntile(n_expr) => {
                        let nv = eval_expr(n_expr, &ctx)?;
                        if nv.is_null() {
                            return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "NTILE argument cannot be NULL"));
                        }
                        let buckets = to_i64(&nv)?;
                        if buckets <= 0 {
                            return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "NTILE argument must be positive"));
                        }
                        let b = buckets as usize;
                        let base = plen / b;
                        let rem = plen % b;
                        let bucket = if pos < rem * (base + 1) {
                            pos / (base + 1) + 1
                        } else {
                            rem + (pos - rem * (base + 1)) / base.max(1) + 1
                        };
                        SqlValue::BigInt(bucket as i64)
                    }
                    BoundWindowKind::Lag { in_frame, expr, offset, default, ignore_nulls } => {
                        let off = match offset {
                            Some(oe) => {
                                let ov = eval_expr(oe, &ctx)?;
                                if ov.is_null() { return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "LAG offset cannot be NULL")); }
                                let n = to_i64(&ov)?;
                                if n < 0 { return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "LAG offset cannot be negative")); }
                                n as usize
                            }
                            None => 1,
                        };
                        let members = if *in_frame {
                            Some(frame_members(&win.frame, &win.order_by, &keyed, pos, &peer_start, &peer_end, &group_id, &group_ranges, &ctx)?)
                        } else { None };
                        let eligible = |i: usize| members.as_ref().is_none_or(|m| m.contains(&i));
                        let found = if !*ignore_nulls {
                            if pos >= off && eligible(pos - off) {
                                Some(eval_expr(expr, &make_ctx(keyed[pos - off].0))?)
                            } else {
                                None
                            }
                        } else if off == 0 {
                            Some(eval_expr(expr, &ctx)?)
                        } else {
                            let mut rem = off;
                            let mut picked = None;
                            let mut j = pos;
                            while j > 0 {
                                j -= 1;
                                if !eligible(j) { continue; }
                                let v = eval_expr(expr, &make_ctx(keyed[j].0))?;
                                if !v.is_null() {
                                    rem -= 1;
                                    if rem == 0 {
                                        picked = Some(v);
                                        break;
                                    }
                                }
                            }
                            picked
                        };
                        match found {
                            Some(v) => v,
                            None => if let Some(def) = default {
                                coerce_nullable(eval_expr(def, &ctx)?, win.data_type)?
                            } else {
                                SqlValue::Null
                            },
                        }
                    }
                    BoundWindowKind::Lead { expr, offset, default, ignore_nulls } => {
                        let off = match offset {
                            Some(oe) => {
                                let ov = eval_expr(oe, &ctx)?;
                                if ov.is_null() { return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "LEAD offset cannot be NULL")); }
                                let n = to_i64(&ov)?;
                                if n < 0 { return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "LEAD offset cannot be negative")); }
                                n as usize
                            }
                            None => 1,
                        };
                        let found = if !*ignore_nulls {
                            if pos + off < plen {
                                Some(eval_expr(expr, &make_ctx(keyed[pos + off].0))?)
                            } else {
                                None
                            }
                        } else if off == 0 {
                            Some(eval_expr(expr, &ctx)?)
                        } else {
                            let mut rem = off;
                            let mut picked = None;
                            for (index, _) in keyed.iter().skip(pos + 1) {
                                let v = eval_expr(expr, &make_ctx(*index))?;
                                if !v.is_null() {
                                    rem -= 1;
                                    if rem == 0 {
                                        picked = Some(v);
                                        break;
                                    }
                                }
                            }
                            picked
                        };
                        match found {
                            Some(v) => v,
                            None => if let Some(def) = default {
                                coerce_nullable(eval_expr(def, &ctx)?, win.data_type)?
                            } else {
                                SqlValue::Null
                            },
                        }
                    }
                    BoundWindowKind::FirstValue(expr) | BoundWindowKind::LastValue(expr)
                    | BoundWindowKind::NthValue { expr, .. } => {
                        let mut remaining = if let BoundWindowKind::NthValue { n, .. } = &win.kind {
                            let nv = eval_expr(n, &ctx)?;
                            if nv.is_null() {
                                0
                            } else {
                                let k = to_i64(&nv)?;
                                if k <= 0 {
                                    return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "NTH_VALUE index must be positive"));
                                }
                                k
                            }
                        } else { 1 };
                        let mut members = frame_members(&win.frame, &win.order_by, &keyed, pos, &peer_start, &peer_end, &group_id, &group_ranges, &ctx)?;
                        if matches!(&win.kind, BoundWindowKind::LastValue(_)) { members.reverse(); }
                        let mut result = SqlValue::Null;
                        for mpos in members {
                            if remaining == 0 { break; }
                            let v = eval_expr(expr, &make_ctx(keyed[mpos].0))?;
                            if win.ignore_nulls && v.is_null() { continue; }
                            remaining -= 1;
                            if remaining == 0 { result = v; }
                        }
                        result
                    }
                    BoundWindowKind::Aggregate(agg_spec) => {
                        let members = frame_members(&win.frame, &win.order_by, &keyed, pos, &peer_start, &peer_end, &group_id, &group_ranges, &ctx)?;
                        let mut state = AggState::new(agg_spec);
                        for mpos in members {
                            let mctx = make_ctx(keyed[mpos].0);
                            if let Some(filter) = &agg_spec.filter {
                                match eval_expr(filter, &mctx)? {
                                    SqlValue::Boolean(true) => {}
                                    SqlValue::Boolean(false) | SqlValue::Null => continue,
                                    other => return Err(type_err(format!("FILTER must be BOOLEAN, not {}", other.data_type()))),
                                }
                            }
                            match &agg_spec.arg {
                                None => state.feed(SqlValue::Null)?,
                                Some(arg) => state.feed(eval_expr(arg, &mctx)?)?,
                            }
                        }
                        state.finish()?
                    }
                };
                matrix[ridx][widx] = val;
            }
        }
    }

    Ok(matrix)
}

#[allow(clippy::too_many_arguments)]
fn frame_members(
    frame: &super::binder::BoundWindowFrame,
    order_by: &[BoundOrderBy],
    keyed: &[(usize, Vec<SqlValue>)],
    pos: usize,
    peer_start: &[usize],
    peer_end: &[usize],
    group_id: &[usize],
    group_ranges: &[(usize, usize)],
    ctx: &EvalCtx<'_>,
) -> Result<Vec<usize>, SqlError> {
    let plen = keyed.len();
    let (lo, hi): (usize, isize) = match frame.units {
        FrameUnits::Rows => {
            let start = match &frame.start {
                BoundFrameBound::UnboundedPreceding => 0isize,
                BoundFrameBound::CurrentRow => pos as isize,
                BoundFrameBound::Preceding(e) => pos as isize - eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::Following(e) => pos as isize + eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::UnboundedFollowing => plen as isize,
            };
            let end = match &frame.end {
                BoundFrameBound::UnboundedPreceding => -1isize,
                BoundFrameBound::CurrentRow => pos as isize,
                BoundFrameBound::Preceding(e) => pos as isize - eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::Following(e) => pos as isize + eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::UnboundedFollowing => (plen as isize) - 1,
            };
            (start.max(0) as usize, end.min((plen as isize) - 1))
        }
        FrameUnits::Groups => {
            let gid = group_id[pos] as isize;
            let ng = group_ranges.len() as isize;
            let start_g = match &frame.start {
                BoundFrameBound::UnboundedPreceding => 0,
                BoundFrameBound::CurrentRow => gid,
                BoundFrameBound::Preceding(e) => gid - eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::Following(e) => gid + eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::UnboundedFollowing => ng,
            };
            let end_g = match &frame.end {
                BoundFrameBound::UnboundedPreceding => -1,
                BoundFrameBound::CurrentRow => gid,
                BoundFrameBound::Preceding(e) => gid - eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::Following(e) => gid + eval_frame_offset_i64(e, ctx)? as isize,
                BoundFrameBound::UnboundedFollowing => ng - 1,
            };
            if start_g > end_g || end_g < 0 || start_g >= ng {
                return Ok(Vec::new());
            }
            let sg = start_g.max(0) as usize;
            let eg = end_g.min(ng - 1) as usize;
            (group_ranges[sg].0, group_ranges[eg].1 as isize)
        }
        FrameUnits::Range => {
            let mut out = Vec::new();

            let cur_val = keyed[pos].1.first();
            for (j, (_, keys)) in keyed.iter().enumerate() {
                let in_start = match &frame.start {
                    BoundFrameBound::UnboundedPreceding => true,
                    BoundFrameBound::CurrentRow => j >= peer_start[pos],
                    BoundFrameBound::UnboundedFollowing => false,
                    BoundFrameBound::Preceding(e) => {
                        let off = eval_expr(e, ctx)?;
                        range_check_bound(&keys[0], cur_val.unwrap(), &off, &order_by[0], true, true)?
                    }
                    BoundFrameBound::Following(e) => {
                        let off = eval_expr(e, ctx)?;
                        range_check_bound(&keys[0], cur_val.unwrap(), &off, &order_by[0], false, true)?
                    }
                };
                if !in_start { continue; }
                let in_end = match &frame.end {
                    BoundFrameBound::UnboundedFollowing => true,
                    BoundFrameBound::CurrentRow => j <= peer_end[pos],
                    BoundFrameBound::UnboundedPreceding => false,
                    BoundFrameBound::Preceding(e) => {
                        let off = eval_expr(e, ctx)?;
                        range_check_bound(&keys[0], cur_val.unwrap(), &off, &order_by[0], true, false)?
                    }
                    BoundFrameBound::Following(e) => {
                        let off = eval_expr(e, ctx)?;
                        range_check_bound(&keys[0], cur_val.unwrap(), &off, &order_by[0], false, false)?
                    }
                };
                if in_end && !is_excluded(j, pos, peer_start[pos], peer_end[pos], frame.exclude) {
                    out.push(j);
                }
            }
            return Ok(out);
        }
    };

    if hi < 0 || (lo as isize) > hi {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for j in lo..=(hi as usize) {
        if !is_excluded(j, pos, peer_start[pos], peer_end[pos], frame.exclude) {
            out.push(j);
        }
    }
    Ok(out)
}

fn is_excluded(j: usize, pos: usize, pstart: usize, pend: usize, exclude: FrameExclude) -> bool {
    match exclude {
        FrameExclude::NoOthers => false,
        FrameExclude::CurrentRow => j == pos,
        FrameExclude::Group => j >= pstart && j <= pend,
        FrameExclude::Ties => j >= pstart && j <= pend && j != pos,
    }
}

fn eval_frame_offset_i64(expr: &BoundExpr, ctx: &EvalCtx<'_>) -> Result<i64, SqlError> {
    let v = eval_expr(expr, ctx)?;
    if v.is_null() {
        return Err(SqlError::new(SqlErrorCode::WindowingError, SqlErrorPhase::Execute, "frame offset cannot be NULL"));
    }
    let n = to_i64(&v)?;
    if n < 0 {
        return Err(SqlError::new(SqlErrorCode::WindowingError, SqlErrorPhase::Execute, "frame offset cannot be negative"));
    }
    Ok(n)
}

/// Check if candidate `cand` satisfies a RANGE bound relative to `cur` and `offset`.
/// `is_preceding`: true for `offset PRECEDING`, false for `offset FOLLOWING`.
/// `is_start`: true for start bound, false for end bound.
fn range_check_bound(
    cand: &SqlValue,
    cur: &SqlValue,
    offset: &SqlValue,
    order: &BoundOrderBy,
    is_preceding: bool,
    is_start: bool,
) -> Result<bool, SqlError> {
    if offset.is_null() {
        return Err(SqlError::new(SqlErrorCode::WindowingError, SqlErrorPhase::Execute, "RANGE offset cannot be NULL"));
    }
    // Check negative offset at runtime.
    let neg = match offset {
        SqlValue::SmallInt(n) => *n < 0,
        SqlValue::Integer(n) => *n < 0,
        SqlValue::BigInt(n) => *n < 0,
        SqlValue::Decimal { coeff, .. } => *coeff < 0,
        SqlValue::Real(f) => *f < 0.0,
        SqlValue::Double(f) => *f < 0.0,
        SqlValue::IntervalDayTime(ns) => *ns < 0,
        SqlValue::IntervalMonth(m) => *m < 0,
        _ => false,
    };
    if neg {
        return Err(SqlError::new(SqlErrorCode::WindowingError, SqlErrorPhase::Execute, "RANGE offset cannot be negative"));
    }
    let desc = order.desc;
    if cur.is_null() || cand.is_null() {
        // A finite displacement never crosses the NULL peer group. For a
        // one-sided frame, preserve all rows on the unbounded side.
        let ord = sort_cmp(cand, cur, desc, order.nulls_first);
        return Ok(if is_start { !ord.is_lt() } else { !ord.is_gt() });
    }
    // In ASC: PRECEDING = cur - offset, FOLLOWING = cur + offset.
    // In DESC: PRECEDING = cur + offset, FOLLOWING = cur - offset.
    let add_op = if is_preceding ^ desc { BinaryOp::Sub } else { BinaryOp::Add };
    let out_ty = cur.data_type();
    let boundary = eval_arith(add_op, cur, offset, out_ty)?;
    let ord = compare_values(cand, &boundary, Some(out_ty))?;
    // For start bound: in ASC want cand >= boundary; in DESC want cand <= boundary.
    // For end bound:   in ASC want cand <= boundary; in DESC want cand >= boundary.
    let want_ge = is_start ^ desc;
    Ok(if want_ge { ord != Ordering::Less } else { ord != Ordering::Greater })
}

#[allow(clippy::too_many_arguments)]
fn apply_order_and_pagination(
    mut entries: Vec<(Vec<SqlValue>, Vec<SqlValue>)>,
    order_by: &[BoundOrderBy],
    offset: Option<&BoundExpr>,
    limit: Option<&BoundLimit>,
    snapshots: &StatementSnapshots,
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    outer_frames: &[OuterRow<'_>],
    params: &[SqlValue],
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    guard.check()?;
    if !order_by.is_empty() {
        entries.sort_by(|a, b| {
            for (i, item) in order_by.iter().enumerate() {
                let ord = sort_cmp(&a.1[i], &b.1[i], item.desc, item.nulls_first);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            Ordering::Equal
        });
    }

    let mut start = 0usize;
    if let Some(off_expr) = offset {
        let off_ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, None, params, clock_ns, guard);
        let off_val = eval_expr(off_expr, &off_ctx)?;
        start = eval_nonneg_count(&off_val, "OFFSET")?;
    }
    let start_clamped = start.min(entries.len());
    let mut end = entries.len();
    if let Some(lim) = limit {
        let lim_ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, None, params, clock_ns, guard);
        let lim_val = eval_expr(&lim.count, &lim_ctx)?;
        let count = eval_nonneg_count(&lim_val, "LIMIT/FETCH")?;
        let mut stop = start_clamped.saturating_add(count).min(entries.len());
        if lim.with_ties && stop > start_clamped && stop < entries.len() {
            let boundary = &entries[stop - 1].1;
            while stop < entries.len()
                && boundary
                    .iter()
                    .zip(entries[stop].1.iter())
                    .enumerate()
                    .all(|(i, (x, y))| sort_cmp(x, y, order_by[i].desc, order_by[i].nulls_first) == Ordering::Equal)
            {
                stop += 1;
            }
        }
        end = stop;
    }

    Ok(entries
        .into_iter()
        .skip(start_clamped)
        .take(end.saturating_sub(start_clamped))
        .map(|(r, _)| r)
        .collect())
}

fn eval_nonneg_count(val: &SqlValue, clause: &str) -> Result<usize, SqlError> {
    if val.is_null() {
        return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, format!("{clause} count must not be NULL")));
    }
    let n = to_i64(val)?;
    if n < 0 {
        return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, format!("{clause} count must not be negative")));
    }
    usize::try_from(n).map_err(|_| overflow())
}

fn feed_aggregates(specs: &[BoundAggregate], states: &mut [AggState], ctx: &EvalCtx<'_>) -> Result<(), SqlError> {
    for (spec, state) in specs.iter().zip(states.iter_mut()) {
        if let Some(filter) = &spec.filter {
            match eval_expr(filter, ctx)? {
                SqlValue::Boolean(true) => {}
                SqlValue::Boolean(false) | SqlValue::Null => continue,
                other => return Err(type_err(format!("FILTER must be BOOLEAN, not {}", other.data_type()))),
            }
        }
        state.feed_with_ctx(spec, ctx)?;
    }
    Ok(())
}

/// Evaluate a 3VL row equality test between `lhs` and `rhs`.
/// Definite inequality in any field produces `Some(false)`; otherwise any NULL pair yields `None`.
fn compare_row_eq(
    lhs: &[SqlValue],
    rhs: &[SqlValue],
    cmp_types: &[Option<SqlType>],
) -> Result<Option<bool>, SqlError> {
    let mut saw_unknown = false;
    for ((a, b), &ty) in lhs.iter().zip(rhs.iter()).zip(cmp_types.iter()) {
        if a.is_null() || b.is_null() {
            saw_unknown = true;
        } else if compare_values(a, b, ty)? != Ordering::Equal {
            return Ok(Some(false));
        }
    }
    Ok(if saw_unknown { None } else { Some(true) })
}

fn eval_expr(expr: &BoundExpr, ctx: &EvalCtx<'_>) -> Result<SqlValue, SqlError> {
    match expr {
        BoundExpr::Literal { value, .. } => Ok(value.clone()),
        BoundExpr::ColumnRef { ordinal, .. } => Ok(ctx.row.expect("row context")[*ordinal].clone()),
        BoundExpr::OuterRef { depth, ordinal, .. } => {
            let idx = ctx.outer_frames.len() - 1 - *depth;
            Ok(ctx.outer_frames[idx].row.expect("outer row")[*ordinal].clone())
        }
        BoundExpr::OuterGroupKeyRef { depth, index, .. } => {
            let idx = ctx.outer_frames.len() - 1 - *depth;
            Ok(ctx.outer_frames[idx].group_keys.expect("outer group keys")[*index].clone())
        }
        BoundExpr::GroupKeyRef { index, .. } => Ok(ctx.group_keys.expect("group key context")[*index].clone()),
        BoundExpr::AggregateRef { index, .. } => Ok(ctx.agg_values.expect("aggregate context")[*index].clone()),
        BoundExpr::WindowRef { index, .. } => Ok(ctx.win_values.expect("window context")[*index].clone()),
        BoundExpr::ProjectionRef { index, .. } => Ok(ctx.proj_values.expect("projection context")[*index].clone()),
        BoundExpr::CurrentDate => Ok(SqlValue::Date(ctx.clock_ns.div_euclid(86_400_000_000_000) as i32)),
        BoundExpr::CurrentTimestamp => Ok(SqlValue::TimestampTz(ctx.clock_ns)),
        BoundExpr::AtTimeZone { expr, zone, .. } => {
            let v = eval_expr(expr, ctx)?;
            let z = eval_expr(zone, ctx)?;
            if v.is_null() || z.is_null() {
                return Ok(SqlValue::Null);
            }
            let SqlValue::Varchar(zname) = z else {
                return Err(type_err("AT TIME ZONE expects VARCHAR zone"));
            };
            match v {
                SqlValue::Timestamp(local_ns) => tz::local_to_utc_ns(local_ns, &zname).map(SqlValue::TimestampTz),
                SqlValue::TimestampTz(utc_ns) => tz::utc_to_local_ns(utc_ns, &zname).map(SqlValue::Timestamp),
                other => Err(type_err(format!("AT TIME ZONE unsupported on {}", other.data_type()))),
            }
        }
        BoundExpr::Param { index, .. } => Ok(ctx.params[*index].clone()),
        BoundExpr::Row { .. } => Err(type_err("row value cannot be evaluated as a scalar")),
        BoundExpr::Exists { query } => {
            let next_outer = ctx.push_outer();
            let res = execute_query(query, ctx.snapshots, ctx.params, &next_outer, ctx.cte_env, ctx.clock_ns, ctx.guard)?;
            Ok(SqlValue::Boolean(!res.rows.is_empty()))
        }
        BoundExpr::ScalarSubquery { query, .. } => {
            let next_outer = ctx.push_outer();
            let res = execute_query(query, ctx.snapshots, ctx.params, &next_outer, ctx.cte_env, ctx.clock_ns, ctx.guard)?;
            match res.rows.len() {
                0 => Ok(SqlValue::Null),
                1 => Ok(res.rows[0][0].clone()),
                _ => Err(SqlError::new(
                    SqlErrorCode::CardinalityViolation,
                    SqlErrorPhase::Execute,
                    "scalar subquery returned more than one row",
                )),
            }
        }
        BoundExpr::InSubquery { expr, query, negated, compare_types } => {
            let lhs_vals: Vec<SqlValue> = match expr.as_ref() {
                BoundExpr::Row { items } => items.iter().map(|i| eval_expr(i, ctx)).collect::<Result<_, _>>()?,
                other => vec![eval_expr(other, ctx)?],
            };
            let next_outer = ctx.push_outer();
            let res = execute_query(query, ctx.snapshots, ctx.params, &next_outer, ctx.cte_env, ctx.clock_ns, ctx.guard)?;
            let mut found_true = false;
            let mut saw_unknown = false;
            for r in &res.rows {
                match compare_row_eq(&lhs_vals, r, compare_types)? {
                    Some(true) => {
                        found_true = true;
                        break;
                    }
                    None => saw_unknown = true,
                    Some(false) => {}
                }
            }
            let matched = if found_true { Some(true) } else if saw_unknown { None } else { Some(false) };
            Ok(opt_bool_to_val(if *negated { three_valued_not(matched) } else { matched }))
        }
        BoundExpr::QuantifiedCompare { op, quantifier, expr, query, compare_type } => {
            let lv = eval_expr(expr, ctx)?;
            let next_outer = ctx.push_outer();
            let res = execute_query(query, ctx.snapshots, ctx.params, &next_outer, ctx.cte_env, ctx.clock_ns, ctx.guard)?;
            if res.rows.is_empty() {
                return Ok(SqlValue::Boolean(*quantifier == Quantifier::All));
            }
            let mut saw_null = false;
            for r in &res.rows {
                let rv = &r[0];
                let cmp = if lv.is_null() || rv.is_null() {
                    None
                } else {
                    let ord = compare_values(&lv, rv, *compare_type)?;
                    Some(match op {
                        BinaryOp::Eq => ord == Ordering::Equal,
                        BinaryOp::NotEq => ord != Ordering::Equal,
                        BinaryOp::Lt => ord == Ordering::Less,
                        BinaryOp::LtEq => ord != Ordering::Greater,
                        BinaryOp::Gt => ord == Ordering::Greater,
                        BinaryOp::GtEq => ord != Ordering::Less,
                        _ => unreachable!(),
                    })
                };
                match (quantifier, cmp) {
                    (Quantifier::Any, Some(true)) => return Ok(SqlValue::Boolean(true)),
                    (Quantifier::All, Some(false)) => return Ok(SqlValue::Boolean(false)),
                    (_, None) => saw_null = true,
                    _ => {}
                }
            }
            if saw_null {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Boolean(*quantifier == Quantifier::All))
            }
        }
        BoundExpr::IsNull { expr, negated } => {
            let is_null = eval_expr(expr, ctx)?.is_null();
            Ok(SqlValue::Boolean(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::IsTruth { expr, test, negated } => {
            let val = eval_expr(expr, ctx)?;
            let matched = match (test, val) {
                (TruthTest::True, SqlValue::Boolean(true)) => true,
                (TruthTest::False, SqlValue::Boolean(false)) => true,
                (TruthTest::Unknown, SqlValue::Null) => true,
                (_, SqlValue::Boolean(_)) | (_, SqlValue::Null) => false,
                (_, other) => return Err(type_err(format!("expected BOOLEAN, got {}", other.data_type()))),
            };
            Ok(SqlValue::Boolean(if *negated { !matched } else { matched }))
        }
        BoundExpr::ArrayLiteral { items, elem_type } => {
            let target = elem_type.to_sql_type();
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                let v = eval_expr(it, ctx)?;
                out.push(if v.is_null() || target == SqlType::Null { v } else { v.coerce_to(target)? });
            }
            Ok(SqlValue::Array(out))
        }
        BoundExpr::Subscript { expr, index, .. } => {
            let arr = eval_expr(expr, ctx)?;
            let idx = eval_expr(index, ctx)?;
            if arr.is_null() || idx.is_null() {
                return Ok(SqlValue::Null);
            }
            let SqlValue::Array(items) = arr else {
                return Err(type_err("subscript requires ARRAY"));
            };
            let i = to_i64(&idx)?;
            if i >= 1 && (i as usize) <= items.len() {
                Ok(items[(i - 1) as usize].clone())
            } else {
                Ok(SqlValue::Null)
            }
        }
        BoundExpr::IsJson { expr, negated } => {
            let v = eval_expr(expr, ctx)?;
            if v.is_null() {
                return Ok(SqlValue::Null);
            }
            let SqlValue::Varchar(s) = v else {
                return Err(type_err("IS JSON requires VARCHAR"));
            };
            let valid = json::is_valid_json(&s);
            Ok(SqlValue::Boolean(if *negated { !valid } else { valid }))
        }
        BoundExpr::JsonValue { doc, path, returning } => {
            let dv = eval_expr(doc, ctx)?;
            let pv = eval_expr(path, ctx)?;
            if dv.is_null() || pv.is_null() {
                return Ok(SqlValue::Null);
            }
            let (SqlValue::Varchar(dstr), SqlValue::Varchar(pstr)) = (dv, pv) else {
                return Err(type_err("JSON_VALUE expects VARCHAR doc and path"));
            };
            let parsed = json::parse_json(&dstr).map_err(|e| {
                SqlError::new(SqlErrorCode::InvalidTextRepresentation, SqlErrorPhase::Execute, e)
            })?;
            let Some(found) = json::eval_json_path(&parsed, &pstr)? else {
                return Ok(SqlValue::Null);
            };
            json_val_to_sql(found, *returning)
        }
        BoundExpr::Overlaps { left, right } => {
            let (BoundExpr::Row { items: litems }, BoundExpr::Row { items: ritems }) = (left.as_ref(), right.as_ref()) else {
                return Err(type_err("OVERLAPS requires two 2-element row constructors"));
            };
            if litems.len() != 2 || ritems.len() != 2 {
                return Err(type_err("OVERLAPS requires 2-element intervals"));
            }
            let (l1, l2) = (eval_expr(&litems[0], ctx)?, eval_expr(&litems[1], ctx)?);
            let (r1, r2) = (eval_expr(&ritems[0], ctx)?, eval_expr(&ritems[1], ctx)?);
            eval_overlaps(&l1, &l2, &r1, &r2)
        }
        BoundExpr::Between { expr, low, high, negated, compare_type } => {
            let e = eval_expr(expr, ctx)?;
            let l = eval_expr(low, ctx)?;
            let h = eval_expr(high, ctx)?;
            let ge_low = cmp_three_valued(&e, &l, *compare_type, Ordering::Greater, true)?;
            let le_high = cmp_three_valued(&e, &h, *compare_type, Ordering::Less, true)?;
            let inside = three_valued_and(ge_low, le_high);
            Ok(opt_bool_to_val(if *negated { three_valued_not(inside) } else { inside }))
        }
        BoundExpr::InList { expr, list, negated, compare_type } => {
            let e = eval_expr(expr, ctx)?;
            let mut found_true = false;
            let mut saw_null = false;
            for item in list {
                let v = eval_expr(item, ctx)?;
                if e.is_null() || v.is_null() {
                    saw_null = true;
                } else if compare_values(&e, &v, *compare_type)? == Ordering::Equal {
                    found_true = true;
                    break;
                }
            }
            let res = if found_true { Some(true) } else if saw_null { None } else { Some(false) };
            Ok(opt_bool_to_val(if *negated { three_valued_not(res) } else { res }))
        }
        BoundExpr::Like { expr, pattern, escape, negated } => {
            let e = eval_expr(expr, ctx)?;
            let p = eval_expr(pattern, ctx)?;
            let esc = match escape {
                Some(x) => {
                    let v = eval_expr(x, ctx)?;
                    if v.is_null() { return Ok(SqlValue::Null); }
                    let SqlValue::Varchar(s) = v else { return Err(type_err("ESCAPE must be VARCHAR")); };
                    Some(s)
                }
                None => None,
            };
            if e.is_null() || p.is_null() { return Ok(SqlValue::Null); }
            let (SqlValue::Varchar(text), SqlValue::Varchar(pat)) = (e, p) else { return Err(type_err("LIKE requires VARCHAR operands")); };
            let m = scalar::sql_like(&text, &pat, esc.as_deref())?;
            Ok(SqlValue::Boolean(if *negated { !m } else { m }))
        }
        BoundExpr::Cast { expr, target, time_precision } => {
            scalar::explicit_cast_with_precision(&eval_expr(expr, ctx)?, *target, *time_precision)
        }
        BoundExpr::Case { operand, whens, else_expr, data_type, cmp_type } => {
            let op_val = match operand { Some(op) => Some(eval_expr(op, ctx)?), None => None };
            for (cond, result) in whens {
                let matched = match &op_val {
                    Some(ov) => {
                        let wv = eval_expr(cond, ctx)?;
                        !ov.is_null() && !wv.is_null() && compare_values(ov, &wv, *cmp_type)? == Ordering::Equal
                    }
                    None => matches!(eval_expr(cond, ctx)?, SqlValue::Boolean(true)),
                };
                if matched {
                    return coerce_nullable(eval_expr(result, ctx)?, *data_type);
                }
            }
            match else_expr {
                Some(e) => coerce_nullable(eval_expr(e, ctx)?, *data_type),
                None => Ok(SqlValue::Null),
            }
        }
        BoundExpr::Coalesce { args, data_type } => {
            for a in args {
                let v = eval_expr(a, ctx)?;
                if !v.is_null() { return coerce_nullable(v, *data_type); }
            }
            Ok(SqlValue::Null)
        }
        BoundExpr::NullIf { left, right, compare_type, .. } => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            if !l.is_null() && !r.is_null() && compare_values(&l, &r, *compare_type)? == Ordering::Equal {
                Ok(SqlValue::Null)
            } else {
                Ok(l)
            }
        }
        BoundExpr::Extract { field, expr } => scalar::extract_field(field, &eval_expr(expr, ctx)?),
        BoundExpr::FunctionCall { name, args, data_type } => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args { vals.push(eval_expr(a, ctx)?); }
            eval_function(name, &vals, *data_type)
        }
        BoundExpr::Unary { op, expr, data_type } => {
            let val = eval_expr(expr, ctx)?;
            if val.is_null() { return Ok(SqlValue::Null); }
            match op {
                UnaryOp::Not => match val {
                    SqlValue::Boolean(b) => Ok(SqlValue::Boolean(!b)),
                    other => Err(type_err(format!("cannot apply NOT to {}", other.data_type()))),
                },
                UnaryOp::Pos => val.coerce_to(*data_type),
                UnaryOp::Neg => match val {
                    SqlValue::SmallInt(v) => Ok(SqlValue::Integer(-i32::from(v))),
                    SqlValue::Integer(v) => v.checked_neg().map(SqlValue::Integer).ok_or_else(overflow),
                    SqlValue::BigInt(v) => v.checked_neg().map(SqlValue::BigInt).ok_or_else(overflow),
                    SqlValue::Decimal { coeff, scale } => coeff.checked_neg().map(|c| SqlValue::Decimal { coeff: c, scale }).ok_or_else(overflow),
                    SqlValue::Real(v) => Ok(SqlValue::Real(-v)),
                    SqlValue::Double(v) => Ok(SqlValue::Double(-v)),
                    other => Err(type_err(format!("cannot negate {}", other.data_type()))),
                },
            }
        }
        BoundExpr::Binary { op, left, right, data_type, compare_type } => {
            // Row-to-row comparison (EXP-11, EXP-12)
            if let (BoundExpr::Row { items: li }, BoundExpr::Row { items: ri }) = (left.as_ref(), right.as_ref()) {
                let lvals: Vec<SqlValue> = li.iter().map(|i| eval_expr(i, ctx)).collect::<Result<_, _>>()?;
                let rvals: Vec<SqlValue> = ri.iter().map(|i| eval_expr(i, ctx)).collect::<Result<_, _>>()?;
                let cmp_types: Vec<Option<SqlType>> = li.iter().zip(ri.iter()).map(|(a, b)| a.data_type().common_type(b.data_type())).collect();
                return eval_row_binary(*op, &lvals, &rvals, &cmp_types);
            }
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            match op {
                BinaryOp::And => Ok(opt_bool_to_val(three_valued_and(val_to_opt_bool(&l)?, val_to_opt_bool(&r)?))),
                BinaryOp::Or => Ok(opt_bool_to_val(three_valued_or(val_to_opt_bool(&l)?, val_to_opt_bool(&r)?))),
                BinaryOp::IsDistinctFrom => {
                    let distinct = match (l.is_null(), r.is_null()) {
                        (true, true) => false,
                        (true, false) | (false, true) => true,
                        (false, false) => compare_values(&l, &r, *compare_type)? != Ordering::Equal,
                    };
                    Ok(SqlValue::Boolean(distinct))
                }
                BinaryOp::IsNotDistinctFrom => {
                    let same = match (l.is_null(), r.is_null()) {
                        (true, true) => true,
                        (true, false) | (false, true) => false,
                        (false, false) => compare_values(&l, &r, *compare_type)? == Ordering::Equal,
                    };
                    Ok(SqlValue::Boolean(same))
                }
                BinaryOp::Concat => {
                    if l.is_null() || r.is_null() { return Ok(SqlValue::Null); }
                    match (l, r) {
                        (SqlValue::Varchar(mut a), SqlValue::Varchar(b)) => { a.push_str(&b); Ok(SqlValue::Varchar(a)) }
                        (SqlValue::Varbinary(mut a), SqlValue::Varbinary(b)) => { a.extend_from_slice(&b); Ok(SqlValue::Varbinary(a)) }
                        _ => Err(type_err("incompatible operands for ||")),
                    }
                }
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                    if l.is_null() || r.is_null() { return Ok(SqlValue::Null); }
                    eval_arith(*op, &l, &r, *data_type)
                }
                BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
                    if l.is_null() || r.is_null() { return Ok(SqlValue::Null); }
                    let ord = compare_values(&l, &r, *compare_type)?;
                    let matched = match op {
                        BinaryOp::Eq => ord == Ordering::Equal,
                        BinaryOp::NotEq => ord != Ordering::Equal,
                        BinaryOp::Lt => ord == Ordering::Less,
                        BinaryOp::LtEq => ord != Ordering::Greater,
                        BinaryOp::Gt => ord == Ordering::Greater,
                        BinaryOp::GtEq => ord != Ordering::Less,
                        _ => unreachable!(),
                    };
                    Ok(SqlValue::Boolean(matched))
                }
            }
        }
    }
}

fn eval_row_binary(
    op: BinaryOp,
    lvals: &[SqlValue],
    rvals: &[SqlValue],
    cmp_types: &[Option<SqlType>],
) -> Result<SqlValue, SqlError> {
    match op {
        BinaryOp::Eq => Ok(opt_bool_to_val(compare_row_eq(lvals, rvals, cmp_types)?)),
        BinaryOp::NotEq => Ok(opt_bool_to_val(three_valued_not(compare_row_eq(lvals, rvals, cmp_types)?))),
        BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq => {
            for ((a, b), &ty) in lvals.iter().zip(rvals.iter()).zip(cmp_types.iter()) {
                if a.is_null() || b.is_null() {
                    return Ok(SqlValue::Null);
                }
                let ord = compare_values(a, b, ty)?;
                if ord != Ordering::Equal {
                    return Ok(SqlValue::Boolean(match op {
                        BinaryOp::Lt | BinaryOp::LtEq => ord == Ordering::Less,
                        BinaryOp::Gt | BinaryOp::GtEq => ord == Ordering::Greater,
                        _ => unreachable!(),
                    }));
                }
            }
            Ok(SqlValue::Boolean(matches!(op, BinaryOp::LtEq | BinaryOp::GtEq)))
        }
        _ => Err(type_err("unsupported operator on row values")),
    }
}

fn eval_arith(op: BinaryOp, left: &SqlValue, right: &SqlValue, out_ty: SqlType) -> Result<SqlValue, SqlError> {
    if op == BinaryOp::Sub && out_ty == SqlType::IntervalDayTime {
        let a = match left { SqlValue::Timestamp(n) | SqlValue::TimestampTz(n) => *n, _ => return Err(type_err("expected timestamp")) };
        let b = match right { SqlValue::Timestamp(n) | SqlValue::TimestampTz(n) => *n, _ => return Err(type_err("expected timestamp")) };
        return a.checked_sub(b).map(SqlValue::IntervalDayTime).ok_or_else(|| {
            SqlError::new(SqlErrorCode::DatetimeFieldOverflow, SqlErrorPhase::Execute, "timestamp difference overflow")
        });
    }
    if matches!(op, BinaryOp::Add | BinaryOp::Sub)
        && matches!(right, SqlValue::IntervalMonth(_) | SqlValue::IntervalDayTime(_))
    {
        let sign = if op == BinaryOp::Add { 1i64 } else { -1i64 };
        match (left, right) {
            (SqlValue::Date(d), SqlValue::IntervalMonth(m)) => {
                let delta = if op == BinaryOp::Add { *m } else { m.checked_neg().ok_or_else(dt_overflow)? };
                return scalar::add_months_to_date(*d, delta).map(SqlValue::Date);
            }
            (SqlValue::Date(d), SqlValue::IntervalDayTime(ns)) => {
                let base = i64::from(*d).checked_mul(86_400_000_000_000).ok_or_else(dt_overflow)?;
                let delta = ns.checked_mul(sign).ok_or_else(dt_overflow)?;
                let sum = base.checked_add(delta).ok_or_else(dt_overflow)?;
                return Ok(SqlValue::Timestamp(sum));
            }
            (SqlValue::Timestamp(t), SqlValue::IntervalDayTime(ns)) => {
                let delta = ns.checked_mul(sign).ok_or_else(dt_overflow)?;
                let sum = t.checked_add(delta).ok_or_else(dt_overflow)?;
                return Ok(SqlValue::Timestamp(sum));
            }
            (SqlValue::TimestampTz(t), SqlValue::IntervalDayTime(ns)) => {
                let delta = ns.checked_mul(sign).ok_or_else(dt_overflow)?;
                let sum = t.checked_add(delta).ok_or_else(dt_overflow)?;
                return Ok(SqlValue::TimestampTz(sum));
            }
            (SqlValue::Timestamp(t), SqlValue::IntervalMonth(m)) => {
                let days = t.div_euclid(86_400_000_000_000) as i32;
                let tod = t.rem_euclid(86_400_000_000_000);
                let delta = if op == BinaryOp::Add { *m } else { m.checked_neg().ok_or_else(dt_overflow)? };
                let nd = scalar::add_months_to_date(days, delta)?;
                let res = i64::from(nd).checked_mul(86_400_000_000_000).and_then(|v| v.checked_add(tod)).ok_or_else(dt_overflow)?;
                return Ok(SqlValue::Timestamp(res));
            }
            (SqlValue::TimestampTz(t), SqlValue::IntervalMonth(m)) => {
                let days = t.div_euclid(86_400_000_000_000) as i32;
                let tod = t.rem_euclid(86_400_000_000_000);
                let delta = if op == BinaryOp::Add { *m } else { m.checked_neg().ok_or_else(dt_overflow)? };
                let nd = scalar::add_months_to_date(days, delta)?;
                let res = i64::from(nd).checked_mul(86_400_000_000_000).and_then(|v| v.checked_add(tod)).ok_or_else(dt_overflow)?;
                return Ok(SqlValue::TimestampTz(res));
            }
            _ => {}
        }
    }
    match out_ty {
        SqlType::Integer => {
            let (a, b) = (to_i32(left)?, to_i32(right)?);
            let res = match op {
                BinaryOp::Add => a.checked_add(b).ok_or_else(overflow)?,
                BinaryOp::Sub => a.checked_sub(b).ok_or_else(overflow)?,
                BinaryOp::Mul => a.checked_mul(b).ok_or_else(overflow)?,
                BinaryOp::Div => if b == 0 { return Err(div_zero()); } else { a.checked_div(b).ok_or_else(overflow)? },
                BinaryOp::Mod => if b == 0 { return Err(div_zero()); } else { a.checked_rem(b).ok_or_else(overflow)? },
                _ => unreachable!(),
            };
            Ok(SqlValue::Integer(res))
        }
        SqlType::BigInt => {
            let (a, b) = (to_i64(left)?, to_i64(right)?);
            let res = match op {
                BinaryOp::Add => a.checked_add(b).ok_or_else(overflow)?,
                BinaryOp::Sub => a.checked_sub(b).ok_or_else(overflow)?,
                BinaryOp::Mul => a.checked_mul(b).ok_or_else(overflow)?,
                BinaryOp::Div => if b == 0 { return Err(div_zero()); } else { a.checked_div(b).ok_or_else(overflow)? },
                BinaryOp::Mod => if b == 0 { return Err(div_zero()); } else { a.checked_rem(b).ok_or_else(overflow)? },
                _ => unreachable!(),
            };
            Ok(SqlValue::BigInt(res))
        }
        SqlType::Decimal { scale, .. } => {
            let ((a, sa), (b, sb)) = (to_decimal(left)?, to_decimal(right)?);
            let coeff = match op {
                BinaryOp::Add => decimal::add(a, sa, b, sb, scale)?,
                BinaryOp::Sub => decimal::sub(a, sa, b, sb, scale)?,
                BinaryOp::Mul => decimal::mul(a, sa, b, sb, scale)?,
                BinaryOp::Div => decimal::div(a, sa, b, sb, scale)?,
                BinaryOp::Mod => {
                    if b == 0 { return Err(div_zero()); }
                    decimal::rescale(a, sa, scale)?.checked_rem(decimal::rescale(b, sb, scale)?).ok_or_else(overflow)?
                }
                _ => unreachable!(),
            };
            Ok(SqlValue::Decimal { coeff, scale })
        }
        SqlType::Real => {
            let (a, b) = (to_f64(left)? as f32, to_f64(right)? as f32);
            let res = match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => if b == 0.0 { return Err(div_zero()); } else { a / b },
                BinaryOp::Mod => if b == 0.0 { return Err(div_zero()); } else { a % b },
                _ => unreachable!(),
            };
            if res.is_nan() { return Err(overflow()); }
            Ok(SqlValue::Real(res))
        }
        SqlType::Double => {
            let (a, b) = (to_f64(left)?, to_f64(right)?);
            let res = match op {
                BinaryOp::Add => a + b,
                BinaryOp::Sub => a - b,
                BinaryOp::Mul => a * b,
                BinaryOp::Div => if b == 0.0 { return Err(div_zero()); } else { a / b },
                BinaryOp::Mod => if b == 0.0 { return Err(div_zero()); } else { a % b },
                _ => unreachable!(),
            };
            if res.is_nan() { return Err(overflow()); }
            Ok(SqlValue::Double(res))
        }
        other => Err(type_err(format!("unsupported arithmetic result type {other}"))),
    }
}

fn eval_function(name: &str, args: &[SqlValue], out_ty: SqlType) -> Result<SqlValue, SqlError> {
    if name == "concat" {
        let mut out = String::new();
        for a in args {
            if !a.is_null()
                && let SqlValue::Varchar(text) = scalar::explicit_cast(a, SqlType::Varchar)?
            {
                out.push_str(&text);
            }
        }
        return Ok(SqlValue::Varchar(out));
    }
    if args.iter().any(SqlValue::is_null) { return Ok(SqlValue::Null); }
    match name {
        "abs" => match &args[0] {
            SqlValue::SmallInt(v) => v.checked_abs().map(SqlValue::SmallInt).ok_or_else(overflow),
            SqlValue::Integer(v) => v.checked_abs().map(SqlValue::Integer).ok_or_else(overflow),
            SqlValue::BigInt(v) => v.checked_abs().map(SqlValue::BigInt).ok_or_else(overflow),
            SqlValue::Decimal { coeff, scale } => coeff.checked_abs().map(|c| SqlValue::Decimal { coeff: c, scale: *scale }).ok_or_else(overflow),
            SqlValue::Real(v) => Ok(SqlValue::Real(v.abs())),
            SqlValue::Double(v) => Ok(SqlValue::Double(v.abs())),
            _ => Err(type_err("invalid ABS argument")),
        },
        "sign" => match &args[0] {
            SqlValue::SmallInt(v) => Ok(SqlValue::Integer(i32::from(v.signum()))),
            SqlValue::Integer(v) => Ok(SqlValue::Integer(v.signum())),
            SqlValue::BigInt(v) => Ok(SqlValue::BigInt(v.signum())),
            SqlValue::Decimal { coeff, .. } => Ok(SqlValue::Decimal { coeff: coeff.signum(), scale: 0 }),
            SqlValue::Real(v) => Ok(SqlValue::Real(if *v == 0.0 { 0.0 } else { v.signum() })),
            SqlValue::Double(v) => Ok(SqlValue::Double(if *v == 0.0 { 0.0 } else { v.signum() })),
            _ => Err(type_err("invalid SIGN argument")),
        },
        "floor" => match &args[0] {
            SqlValue::SmallInt(v) => Ok(SqlValue::Integer(i32::from(*v))),
            SqlValue::Integer(v) => Ok(SqlValue::Integer(*v)),
            SqlValue::BigInt(v) => Ok(SqlValue::BigInt(*v)),
            SqlValue::Decimal { coeff, scale } => {
                let d = decimal::pow10(*scale).ok_or_else(overflow)?;
                Ok(SqlValue::Decimal { coeff: coeff.div_euclid(d), scale: 0 })
            }
            SqlValue::Real(v) => Ok(SqlValue::Real(v.floor())),
            SqlValue::Double(v) => Ok(SqlValue::Double(v.floor())),
            _ => Err(type_err("invalid FLOOR argument")),
        },
        "ceil" | "ceiling" => match &args[0] {
            SqlValue::SmallInt(v) => Ok(SqlValue::Integer(i32::from(*v))),
            SqlValue::Integer(v) => Ok(SqlValue::Integer(*v)),
            SqlValue::BigInt(v) => Ok(SqlValue::BigInt(*v)),
            SqlValue::Decimal { coeff, scale } => {
                let d = decimal::pow10(*scale).ok_or_else(overflow)?;
                let q = coeff.div_euclid(d);
                let r = coeff.rem_euclid(d);
                Ok(SqlValue::Decimal { coeff: if r > 0 { q + 1 } else { q }, scale: 0 })
            }
            SqlValue::Real(v) => Ok(SqlValue::Real(v.ceil())),
            SqlValue::Double(v) => Ok(SqlValue::Double(v.ceil())),
            _ => Err(type_err("invalid CEIL argument")),
        },
        "round" => {
            let places = if args.len() == 2 { to_i64(&args[1])? } else { 0 };
            match &args[0] {
                SqlValue::Decimal { coeff, scale } => {
                    let target = places.clamp(0, 38) as u8;
                    Ok(SqlValue::Decimal { coeff: decimal::rescale(*coeff, *scale, target)?, scale: target })
                }
                SqlValue::Double(v) => {
                    let factor = 10f64.powi(places as i32);
                    Ok(SqlValue::Double((v * factor).round() / factor))
                }
                other => Ok(other.clone()),
            }
        }
        "sqrt" => { let v = to_f64(&args[0])?; if v < 0.0 { return Err(overflow()); } Ok(SqlValue::Double(v.sqrt())) }
        "exp" => { let v = to_f64(&args[0])?.exp(); if !v.is_finite() { return Err(overflow()); } Ok(SqlValue::Double(v)) }
        "ln" => { let v = to_f64(&args[0])?; if v <= 0.0 { return Err(overflow()); } Ok(SqlValue::Double(v.ln())) }
        "log10" => { let v = to_f64(&args[0])?; if v <= 0.0 { return Err(overflow()); } Ok(SqlValue::Double(v.log10())) }
        "power" | "pow" => { let r = to_f64(&args[0])?.powf(to_f64(&args[1])?); if r.is_nan() { return Err(overflow()); } Ok(SqlValue::Double(r)) }
        "length" | "char_length" | "character_length" => match &args[0] {
            SqlValue::Varchar(s) => Ok(SqlValue::BigInt(s.chars().count() as i64)),
            SqlValue::Varbinary(b) => Ok(SqlValue::BigInt(b.len() as i64)),
            _ => Err(type_err("invalid LENGTH")),
        },
        "octet_length" => match &args[0] {
            SqlValue::Varchar(s) => Ok(SqlValue::BigInt(s.len() as i64)),
            SqlValue::Varbinary(b) => Ok(SqlValue::BigInt(b.len() as i64)),
            _ => Err(type_err("invalid OCTET_LENGTH")),
        },
        "upper" => match &args[0] { SqlValue::Varchar(s) => Ok(SqlValue::Varchar(s.to_uppercase())), _ => Err(type_err("invalid UPPER")) },
        "lower" => match &args[0] { SqlValue::Varchar(s) => Ok(SqlValue::Varchar(s.to_lowercase())), _ => Err(type_err("invalid LOWER")) },
        "trim" => match &args[0] { SqlValue::Varchar(s) => Ok(SqlValue::Varchar(s.trim_matches(' ').to_owned())), _ => Err(type_err("invalid TRIM")) },
        "ltrim" => match &args[0] { SqlValue::Varchar(s) => Ok(SqlValue::Varchar(s.trim_start_matches(' ').to_owned())), _ => Err(type_err("invalid LTRIM")) },
        "rtrim" => match &args[0] { SqlValue::Varchar(s) => Ok(SqlValue::Varchar(s.trim_end_matches(' ').to_owned())), _ => Err(type_err("invalid RTRIM")) },
        "substring" | "substr" => {
            let SqlValue::Varchar(s) = &args[0] else { return Err(type_err("SUBSTRING expects VARCHAR")); };
            let start = to_i64(&args[1])?;
            let chars: Vec<char> = s.chars().collect();
            let begin = (start - 1).max(0) as usize;
            let end = if args.len() == 3 {
                let len = to_i64(&args[2])?;
                if len < 0 { return Err(SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Execute, "negative substring length")); }
                ((start - 1).saturating_add(len).max(0) as usize).min(chars.len())
            } else { chars.len() };
            if begin >= end || begin >= chars.len() { Ok(SqlValue::Varchar(String::new())) } else { Ok(SqlValue::Varchar(chars[begin..end].iter().collect())) }
        }
        "position" | "strpos" => {
            let (SqlValue::Varchar(needle), SqlValue::Varchar(haystack)) = (&args[0], &args[1]) else { return Err(type_err("POSITION expects VARCHAR")); };
            if needle.is_empty() { return Ok(SqlValue::BigInt(1)); }
            match haystack.find(needle.as_str()) {
                Some(byte_pos) => Ok(SqlValue::BigInt(haystack[..byte_pos].chars().count() as i64 + 1)),
                None => Ok(SqlValue::BigInt(0)),
            }
        }
        "replace" => {
            let (SqlValue::Varchar(s), SqlValue::Varchar(from), SqlValue::Varchar(to)) = (&args[0], &args[1], &args[2]) else { return Err(type_err("REPLACE expects VARCHAR")); };
            Ok(SqlValue::Varchar(s.replace(from.as_str(), to.as_str())))
        }
        "regexp_like" => {
            let (SqlValue::Varchar(s), SqlValue::Varchar(pat)) = (&args[0], &args[1]) else {
                return Err(type_err("REGEXP_LIKE expects VARCHAR"));
            };
            json::regexp_like(s, pat).map(SqlValue::Boolean)
        }
        "date_trunc" => {
            let SqlValue::Varchar(unit) = &args[0] else { return Err(type_err("DATE_TRUNC unit must be VARCHAR")); };
            scalar::date_trunc(&unit.to_ascii_lowercase(), &args[1])
        }
        "time_bucket" => {
            let w = to_i64(&args[0])?;
            let (ts, is_ts, is_tstz) = match &args[1] {
                SqlValue::Timestamp(n) => (*n, true, false),
                SqlValue::TimestampTz(n) => (*n, false, true),
                other => (to_i64(other)?, false, false),
            };
            let origin = if args.len() == 3 {
                match &args[2] {
                    SqlValue::Timestamp(n) | SqlValue::TimestampTz(n) => *n,
                    other => to_i64(other)?,
                }
            } else {
                0
            };
            let b = super::asof::time_bucket_ns(w, ts, origin)?;
            if is_ts {
                Ok(SqlValue::Timestamp(b))
            } else if is_tstz {
                Ok(SqlValue::TimestampTz(b))
            } else {
                Ok(SqlValue::BigInt(b))
            }
        }
        _ => Err(SqlError::new(SqlErrorCode::UndefinedFunction, SqlErrorPhase::Execute, format!("function '{name}' returning {out_ty} not implemented"))),
    }
}

pub fn compare_values(left: &SqlValue, right: &SqlValue, compare_type: Option<SqlType>) -> Result<Ordering, SqlError> {
    if let (SqlValue::Decimal { coeff: a, scale: sa }, SqlValue::Decimal { coeff: b, scale: sb }) = (left, right) {
        return Ok(decimal::cmp_decimal(*a, *sa, *b, *sb));
    }
    let (l, r) = match compare_type {
        Some(ty) => (left.coerce_to(ty)?, right.coerce_to(ty)?),
        None => (left.clone(), right.clone()),
    };
    match (l, r) {
        (SqlValue::Boolean(a), SqlValue::Boolean(b)) => Ok(a.cmp(&b)),
        (SqlValue::SmallInt(a), SqlValue::SmallInt(b)) => Ok(a.cmp(&b)),
        (SqlValue::Integer(a), SqlValue::Integer(b)) => Ok(a.cmp(&b)),
        (SqlValue::BigInt(a), SqlValue::BigInt(b)) => Ok(a.cmp(&b)),
        (SqlValue::Decimal { coeff: a, scale: sa }, SqlValue::Decimal { coeff: b, scale: sb }) => Ok(decimal::cmp_decimal(a, sa, b, sb)),
        (SqlValue::Real(a), SqlValue::Real(b)) => a.partial_cmp(&b).ok_or_else(|| type_err("cannot order NaN REAL value")),
        (SqlValue::Double(a), SqlValue::Double(b)) => a.partial_cmp(&b).ok_or_else(|| type_err("cannot order NaN DOUBLE value")),
        (SqlValue::Varchar(a), SqlValue::Varchar(b)) => Ok(a.as_bytes().cmp(b.as_bytes())),
        (SqlValue::Varbinary(a), SqlValue::Varbinary(b)) => Ok(a.cmp(&b)),
        (SqlValue::Date(a), SqlValue::Date(b)) => Ok(a.cmp(&b)),
        (SqlValue::Time(a), SqlValue::Time(b)) => Ok(a.cmp(&b)),
        (SqlValue::Timestamp(a), SqlValue::Timestamp(b)) => Ok(a.cmp(&b)),
        (SqlValue::TimestampTz(a), SqlValue::TimestampTz(b)) => Ok(a.cmp(&b)),
        (SqlValue::IntervalMonth(a), SqlValue::IntervalMonth(b)) => Ok(a.cmp(&b)),
        (SqlValue::IntervalDayTime(a), SqlValue::IntervalDayTime(b)) => Ok(a.cmp(&b)),
        (a, b) => Err(type_err(format!("cannot compare {} and {}", a.data_type(), b.data_type()))),
    }
}

fn coerce_nullable(v: SqlValue, target: SqlType) -> Result<SqlValue, SqlError> {
    if v.is_null() || target == SqlType::Null { Ok(v) } else { v.coerce_to(target) }
}
fn val_to_opt_bool(v: &SqlValue) -> Result<Option<bool>, SqlError> {
    match v { SqlValue::Boolean(b) => Ok(Some(*b)), SqlValue::Null => Ok(None), other => Err(type_err(format!("expected BOOLEAN, got {}", other.data_type()))) }
}
fn opt_bool_to_val(v: Option<bool>) -> SqlValue { match v { Some(b) => SqlValue::Boolean(b), None => SqlValue::Null } }
fn three_valued_not(v: Option<bool>) -> Option<bool> { v.map(|b| !b) }
fn three_valued_and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) { (Some(false), _) | (_, Some(false)) => Some(false), (Some(true), Some(true)) => Some(true), _ => None }
}
fn three_valued_or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) { (Some(true), _) | (_, Some(true)) => Some(true), (Some(false), Some(false)) => Some(false), _ => None }
}
fn cmp_three_valued(a: &SqlValue, b: &SqlValue, cmp_ty: Option<SqlType>, want: Ordering, or_equal: bool) -> Result<Option<bool>, SqlError> {
    if a.is_null() || b.is_null() { return Ok(None); }
    let ord = compare_values(a, b, cmp_ty)?;
    Ok(Some(ord == want || (or_equal && ord == Ordering::Equal)))
}
fn to_i32(v: &SqlValue) -> Result<i32, SqlError> {
    match v { SqlValue::SmallInt(n) => Ok(i32::from(*n)), SqlValue::Integer(n) => Ok(*n), other => Err(type_err(format!("expected INTEGER, got {}", other.data_type()))) }
}
fn to_i64(v: &SqlValue) -> Result<i64, SqlError> {
    match v { SqlValue::SmallInt(n) => Ok(i64::from(*n)), SqlValue::Integer(n) => Ok(i64::from(*n)), SqlValue::BigInt(n) => Ok(*n), other => Err(type_err(format!("expected BIGINT, got {}", other.data_type()))) }
}
fn to_decimal(v: &SqlValue) -> Result<(i128, u8), SqlError> {
    match v {
        SqlValue::SmallInt(n) => Ok((i128::from(*n), 0)),
        SqlValue::Integer(n) => Ok((i128::from(*n), 0)),
        SqlValue::BigInt(n) => Ok((i128::from(*n), 0)),
        SqlValue::Decimal { coeff, scale } => Ok((*coeff, *scale)),
        other => Err(type_err(format!("expected DECIMAL, got {}", other.data_type()))),
    }
}
fn to_f64(v: &SqlValue) -> Result<f64, SqlError> {
    match v {
        SqlValue::SmallInt(n) => Ok(f64::from(*n)),
        SqlValue::Integer(n) => Ok(f64::from(*n)),
        SqlValue::BigInt(n) => Ok(*n as f64),
        SqlValue::Real(n) => Ok(f64::from(*n)),
        SqlValue::Double(n) => Ok(*n),
        SqlValue::Decimal { coeff, scale } => decimal::format_decimal(*coeff, *scale).parse().map_err(|_| overflow()),
        other => Err(type_err(format!("expected numeric value, got {}", other.data_type()))),
    }
}
fn dt_overflow() -> SqlError { SqlError::new(SqlErrorCode::DatetimeFieldOverflow, SqlErrorPhase::Execute, "datetime field overflow") }
fn overflow() -> SqlError { SqlError::new(SqlErrorCode::NumericValueOutOfRange, SqlErrorPhase::Execute, "numeric value out of range") }
fn div_zero() -> SqlError { SqlError::new(SqlErrorCode::DivisionByZero, SqlErrorPhase::Execute, "division by zero") }
fn type_err(msg: impl Into<String>) -> SqlError { SqlError::new(SqlErrorCode::DatatypeMismatch, SqlErrorPhase::Execute, msg) }

#[allow(clippy::too_many_arguments)]
fn execute_recursive_cte(
    name: &str,
    rec: &BoundRecursiveCte,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    parent_ctes: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    const MAX_REC_ITERS: usize = 10_000;
    let base_res = execute_set_expr(&rec.base, snapshots, params, outer_frames, parent_ctes, clock_ns, guard)?;
    let base_rows = coerce_rows(base_res.rows, &rec.col_types)?;

    // Special SEARCH / CYCLE mode: tracks path ancestors and DFS/BFS visit order.
    if rec.search_depth_first.is_some() || !rec.cycle_ordinals.is_empty() {
        let depth_first = rec.search_depth_first.unwrap_or(false);
        let cycle_key = |row: &[SqlValue]| -> RowKey {
            RowKey::from_values(&rec.cycle_ordinals.iter().map(|&i| row[i].clone()).collect::<Vec<_>>())
        };
        let format_path = |path: &[Vec<SqlValue>]| -> String {
            path.iter()
                .map(|r| {
                    rec.cycle_ordinals
                        .iter()
                        .map(|&i| format!("{:?}", r[i]))
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .collect::<Vec<_>>()
                .join("->")
        };

        // Work items: `(row, ancestor_cycle_keys, ancestor_rows)`
        type WorkItem = (Vec<SqlValue>, Vec<RowKey>, Vec<Vec<SqlValue>>);
        let mut frontier: Vec<WorkItem> = Vec::new();
        for r in base_rows {
            let ck = cycle_key(&r);
            frontier.push((r.clone(), vec![ck], vec![r]));
        }
        if depth_first {
            frontier.reverse();
        }

        let mut output: Vec<Vec<SqlValue>> = Vec::new();
        let mut visit_seq = 0i64;
        let mut iters = 0usize;
        while let Some((row, ancestors, path_rows)) = if depth_first { frontier.pop() } else { if frontier.is_empty() { None } else { Some(frontier.remove(0)) } } {
            guard.check()?;
            iters += 1;
            if iters > MAX_REC_ITERS {
                return Err(SqlError::new(SqlErrorCode::ProgramLimitExceeded, SqlErrorPhase::Execute, "recursive CTE exceeded maximum iterations"));
            }
            visit_seq += 1;
            let is_cycle = !rec.cycle_ordinals.is_empty()
                && ancestors.len() > 1
                && ancestors[..ancestors.len() - 1].contains(ancestors.last().unwrap());
            let mut out_row = row.clone();
            if rec.search_depth_first.is_some() {
                out_row.push(SqlValue::BigInt(visit_seq));
            }
            if !rec.cycle_ordinals.is_empty() {
                out_row.push(SqlValue::Boolean(is_cycle));
                out_row.push(SqlValue::Varchar(format_path(&path_rows)));
            }
            guard.check_rows(output.len() + 1, out_row.len())?;
            output.push(out_row);

            if is_cycle {
                continue;
            }
            let mut step_ctes = parent_ctes.clone();
            step_ctes.insert(name.to_owned(), vec![row]);
            let step_res = execute_set_expr(&rec.step, snapshots, params, outer_frames, &step_ctes, clock_ns, guard)?;
            let mut children = coerce_rows(step_res.rows, &rec.col_types)?;
            if !rec.search_by_ordinals.is_empty() {
                let by = &rec.search_by_ordinals;
                children.sort_by(|a, b| {
                    for &ord in by {
                        let o = sort_cmp(&a[ord], &b[ord], false, None);
                        if o != Ordering::Equal {
                            return o;
                        }
                    }
                    Ordering::Equal
                });
            }
            if depth_first {
                children.reverse();
            }
            for child in children {
                let mut next_anc = ancestors.clone();
                next_anc.push(cycle_key(&child));
                let mut next_path = path_rows.clone();
                next_path.push(child.clone());
                frontier.push((child, next_anc, next_path));
            }
        }
        return Ok(output);
    }

    // Standard fixpoint iteration (`UNION` distinct or `UNION ALL`).
    let mut seen: HashSet<RowKey> = HashSet::new();
    let mut total: Vec<Vec<SqlValue>> = Vec::new();
    let mut working: Vec<Vec<SqlValue>> = Vec::new();
    for r in base_rows {
        if rec.all || seen.insert(RowKey::from_values(&r)) {
            total.push(r.clone());
            working.push(r);
        }
    }
    let mut iters = 0usize;
    while !working.is_empty() {
        guard.check()?;
        iters += 1;
        if iters > MAX_REC_ITERS {
            return Err(SqlError::new(SqlErrorCode::ProgramLimitExceeded, SqlErrorPhase::Execute, "recursive CTE exceeded maximum iterations"));
        }
        let mut step_ctes = parent_ctes.clone();
        step_ctes.insert(name.to_owned(), working);
        let step_res = execute_set_expr(&rec.step, snapshots, params, outer_frames, &step_ctes, clock_ns, guard)?;
        let step_rows = coerce_rows(step_res.rows, &rec.col_types)?;
        let mut next_working = Vec::new();
        for r in step_rows {
            if rec.all || seen.insert(RowKey::from_values(&r)) {
                total.push(r.clone());
                next_working.push(r);
                guard.check_rows(total.len(), rec.col_types.len())?;
            }
        }
        working = next_working;
    }
    Ok(total)
}

fn json_val_to_sql(val: &json::JsonVal, target: SqlType) -> Result<SqlValue, SqlError> {
    match (val, target) {
        (json::JsonVal::Null, _) => Ok(SqlValue::Null),
        (json::JsonVal::Bool(b), SqlType::Boolean) => Ok(SqlValue::Boolean(*b)),
        (json::JsonVal::Int(n), SqlType::SmallInt) => i16::try_from(*n).map(SqlValue::SmallInt).map_err(|_| overflow()),
        (json::JsonVal::Int(n), SqlType::Integer) => i32::try_from(*n).map(SqlValue::Integer).map_err(|_| overflow()),
        (json::JsonVal::Int(n), SqlType::BigInt) => i64::try_from(*n).map(SqlValue::BigInt).map_err(|_| overflow()),
        (json::JsonVal::Int(n), SqlType::Double) => Ok(SqlValue::Double(*n as f64)),
        (json::JsonVal::Float(f), SqlType::Double) => Ok(SqlValue::Double(*f)),
        (json::JsonVal::String(s), ty) if ty.is_varchar() => Ok(SqlValue::Varchar(s.clone())),
        (other, ty) if ty.is_varchar() => Ok(SqlValue::Varchar(other.to_json_string())),
        (json::JsonVal::String(s), ty) => scalar::explicit_cast(&SqlValue::Varchar(s.clone()), ty),
        _ => Err(type_err(format!("cannot convert JSON value to {target}"))),
    }
}

fn eval_overlaps(l1: &SqlValue, l2: &SqlValue, r1: &SqlValue, r2: &SqlValue) -> Result<SqlValue, SqlError> {
    let to_pt = |v: &SqlValue| -> Result<Option<i64>, SqlError> {
        match v {
            SqlValue::Null => Ok(None),
            SqlValue::Date(d) => Ok(Some(i64::from(*d) * 86_400_000_000_000)),
            SqlValue::Timestamp(ns) | SqlValue::TimestampTz(ns) | SqlValue::Time(ns) => Ok(Some(*ns)),
            _ => Err(type_err("OVERLAPS requires temporal endpoints")),
        }
    };
    let resolve_end = |start: Option<i64>, end: &SqlValue| -> Result<Option<i64>, SqlError> {
        match end {
            SqlValue::IntervalDayTime(dur) => Ok(start.and_then(|s| s.checked_add(*dur))),
            _ => to_pt(end),
        }
    };
    let (Some(a1), Some(a2), Some(b1), Some(b2)) = (
        to_pt(l1)?,
        resolve_end(to_pt(l1)?, l2)?,
        to_pt(r1)?,
        resolve_end(to_pt(r1)?, r2)?,
    ) else {
        return Ok(SqlValue::Null);
    };
    let (s1, e1) = if a1 <= a2 { (a1, a2) } else { (a2, a1) };
    let (s2, e2) = if b1 <= b2 { (b1, b2) } else { (b2, b1) };
    let overlaps = if s1 == e1 && s2 == e2 {
        s1 == s2
    } else if s1 == e1 {
        s1 >= s2 && s1 < e2
    } else if s2 == e2 {
        s2 >= s1 && s2 < e1
    } else {
        s1 < e2 && s2 < e1
    };
    Ok(SqlValue::Boolean(overlaps))
}

#[allow(clippy::too_many_arguments)]
fn execute_match_recognize(
    src_rows: &[Vec<SqlValue>],
    spec: &BoundMatchRecognize,
    snapshots: &StatementSnapshots,
    params: &[SqlValue],
    outer_frames: &[OuterRow<'_>],
    cte_env: &HashMap<String, Vec<Vec<SqlValue>>>,
    clock_ns: i64,
    guard: ExecGuard<'_>,
) -> Result<Vec<Vec<SqlValue>>, SqlError> {
    // Partition rows and sort each partition by ORDER BY.
    let mut parts: Vec<Vec<usize>> = Vec::new();
    let mut part_map: HashMap<RowKey, usize> = HashMap::new();
    for (ridx, row) in src_rows.iter().enumerate() {
        let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(row), params, clock_ns, guard);
        let mut pkeys = Vec::with_capacity(spec.partition_by.len());
        for pe in &spec.partition_by {
            pkeys.push(eval_expr(pe, &ctx)?);
        }
        let rk = RowKey::from_values(&pkeys);
        if let Some(&p) = part_map.get(&rk) {
            parts[p].push(ridx);
        } else {
            let p = parts.len();
            part_map.insert(rk, p);
            parts.push(vec![ridx]);
        }
    }

    let col_map: HashMap<&str, usize> = spec
        .source_cols
        .iter()
        .enumerate()
        .map(|(i, (n, _))| (n.as_str(), i))
        .collect();
    let define_map: HashMap<&str, &Expr> = spec.defines.iter().map(|(k, e)| (k.as_str(), e)).collect();

    let mut out_rows = Vec::new();
    for part in parts {
        let mut ordered: Vec<(usize, Vec<SqlValue>)> = Vec::with_capacity(part.len());
        for &ridx in &part {
            let ctx = EvalCtx::for_row(snapshots, cte_env, outer_frames, Some(&src_rows[ridx]), params, clock_ns, guard);
            let mut okeys = Vec::with_capacity(spec.order_by.len());
            for o in &spec.order_by {
                okeys.push(eval_expr(&o.expr, &ctx)?);
            }
            ordered.push((ridx, okeys));
        }
        if !spec.order_by.is_empty() {
            ordered.sort_by(|a, b| {
                for (i, item) in spec.order_by.iter().enumerate() {
                    let ord = sort_cmp(&a.1[i], &b.1[i], item.desc, item.nulls_first);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
        }

        let pat_len = spec.pattern.len();
        if pat_len == 0 {
            continue;
        }
        let mut pos = 0usize;
        while pos + pat_len <= ordered.len() {
            let mut matched = true;
            let mut var_rows: HashMap<&str, Vec<usize>> = HashMap::new();
            for (k, var) in spec.pattern.iter().enumerate() {
                let row_idx = pos + k;
                if let Some(pred) = define_map.get(var.as_str()) {
                    let ok = eval_mr_expr(pred, &ordered, src_rows, &col_map, row_idx, &var_rows)?;
                    if !matches!(ok, SqlValue::Boolean(true)) {
                        matched = false;
                        break;
                    }
                }
                var_rows.entry(var.as_str()).or_default().push(row_idx);
            }
            if matched {
                let mut mrow = Vec::with_capacity(spec.measures.len());
                for (_, mexpr) in &spec.measures {
                    mrow.push(eval_mr_expr(mexpr, &ordered, src_rows, &col_map, pos + pat_len - 1, &var_rows)?);
                }
                out_rows.push(mrow);
                pos += pat_len;
            } else {
                pos += 1;
            }
        }
    }
    Ok(out_rows)
}

fn eval_mr_expr(
    expr: &Expr,
    ordered: &[(usize, Vec<SqlValue>)],
    src_rows: &[Vec<SqlValue>],
    col_map: &HashMap<&str, usize>,
    cur_pos: usize,
    var_rows: &HashMap<&str, Vec<usize>>,
) -> Result<SqlValue, SqlError> {
    match expr {
        Expr::Column { parts, .. } => {
            let col_name = parts.last().unwrap().value.as_str();
            let &cidx = col_map.get(col_name).ok_or_else(|| type_err(format!("unknown column '{col_name}'")))?;
            Ok(src_rows[ordered[cur_pos].0][cidx].clone())
        }
        Expr::FunctionCall { name, args, .. } => match name.as_str() {
            "prev" => {
                if cur_pos == 0 {
                    return Ok(SqlValue::Null);
                }
                eval_mr_expr(&args[0], ordered, src_rows, col_map, cur_pos - 1, var_rows)
            }
            "first" | "last" => {
                if let Expr::Column { parts, .. } = &args[0] {
                    let col_name = parts.last().unwrap().value.as_str();
                    let &cidx = col_map.get(col_name).ok_or_else(|| type_err(format!("unknown column '{col_name}'")))?;
                    let target_pos = if parts.len() == 2 {
                        let var = parts[0].value.as_str();
                        let list = var_rows.get(var).map(Vec::as_slice).unwrap_or(&[]);
                        if name == "first" { list.first().copied() } else { list.last().copied() }
                    } else {
                        Some(cur_pos)
                    };
                    return Ok(match target_pos {
                        Some(p) => src_rows[ordered[p].0][cidx].clone(),
                        None => SqlValue::Null,
                    });
                }
                Ok(SqlValue::Null)
            }
            _ => Err(type_err(format!("unsupported MATCH_RECOGNIZE function '{name}'"))),
        },
        Expr::Binary { op, left, right, .. } => {
            let lv = eval_mr_expr(left, ordered, src_rows, col_map, cur_pos, var_rows)?;
            let rv = eval_mr_expr(right, ordered, src_rows, col_map, cur_pos, var_rows)?;
            if lv.is_null() || rv.is_null() {
                return Ok(SqlValue::Null);
            }
            let ord = compare_values(&lv, &rv, None)?;
            Ok(SqlValue::Boolean(match op {
                BinaryOp::Eq => ord == Ordering::Equal,
                BinaryOp::NotEq => ord != Ordering::Equal,
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::LtEq => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                BinaryOp::GtEq => ord != Ordering::Less,
                _ => return Err(type_err("unsupported MATCH_RECOGNIZE binary operator")),
            }))
        }
        Expr::IntLiteral { raw, negative, .. } => {
            let s = if *negative { format!("-{raw}") } else { raw.clone() };
            Ok(SqlValue::BigInt(s.parse().map_err(|_| overflow())?))
        }
        _ => Err(type_err("unsupported MATCH_RECOGNIZE expression")),
    }
}
