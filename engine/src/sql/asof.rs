//! Native Profile T temporal as-of join engine and nanosecond time bucketing.

use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::atomic::Ordering as AtomicOrdering,
    time::Instant,
};

use crate::Database;

use super::{
    SqlExecOptions, SqlSession,
    error::{SqlError, SqlErrorCode, SqlErrorPhase},
    key::{SqlKey, sort_cmp},
    types::{SqlField, SqlResult, SqlType, SqlValue},
};

/// Temporal inequality direction for an as-of match (`right.time <op> left.time`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsofOp {
    /// Backward inclusive (`right.time <= left.time`).
    LtEq,
    /// Backward strict (`right.time < left.time`).
    Lt,
    /// Forward inclusive (`right.time >= left.time`).
    GtEq,
    /// Forward strict (`right.time > left.time`).
    Gt,
}

impl AsofOp {
    pub fn parse(s: &str) -> Result<Self, SqlError> {
        match s {
            "<=" => Ok(Self::LtEq),
            "<" => Ok(Self::Lt),
            ">=" => Ok(Self::GtEq),
            ">" => Ok(Self::Gt),
            other => Err(SqlError::new(
                SqlErrorCode::InvalidParameterValue,
                SqlErrorPhase::Bind,
                format!("unsupported asof operator '{other}'"),
            )),
        }
    }

    pub fn is_backward(self) -> bool {
        matches!(self, Self::LtEq | Self::Lt)
    }
}

/// Optional maximum age / distance bound in nanoseconds for an as-of join.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AsofTolerance {
    /// No tolerance limit.
    Unlimited,
    /// Explicit NULL tolerance (rejected with SQLSTATE `22023`).
    Null,
    /// Signed 128-bit nanosecond bound (validated against `[0, i64::MAX]`).
    Nanos(i128),
}

/// Native as-of join specification against two registered SQL relations.
#[derive(Clone, Debug)]
pub struct AsofRequest<'a> {
    pub left_table: &'a str,
    pub right_table: &'a str,
    pub key_col: &'a str,
    pub time_col: &'a str,
    pub tie_col: &'a str,
    pub operator: AsofOp,
    pub tolerance: AsofTolerance,
}

fn validate_tolerance(tol: AsofTolerance) -> Result<Option<i128>, SqlError> {
    match tol {
        AsofTolerance::Unlimited => Ok(None),
        AsofTolerance::Null => Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Execute,
            "asof tolerance_ns must not be NULL",
        )),
        AsofTolerance::Nanos(v) => {
            if v < i128::from(i64::MIN) || v > i128::from(i64::MAX) {
                return Err(SqlError::new(
                    SqlErrorCode::NumericValueOutOfRange,
                    SqlErrorPhase::Execute,
                    format!("asof tolerance_ns {v} out of signed 64-bit range"),
                ));
            }
            if v < 0 {
                return Err(SqlError::new(
                    SqlErrorCode::InvalidParameterValue,
                    SqlErrorPhase::Execute,
                    format!("asof tolerance_ns {v} must be non-negative"),
                ));
            }
            Ok(Some(v))
        }
    }
}

fn to_nanos(v: &SqlValue) -> Result<Option<i64>, SqlError> {
    match v {
        SqlValue::Null => Ok(None),
        SqlValue::SmallInt(n) => Ok(Some(i64::from(*n))),
        SqlValue::Integer(n) => Ok(Some(i64::from(*n))),
        SqlValue::BigInt(n) => Ok(Some(*n)),
        SqlValue::Timestamp(n) | SqlValue::TimestampTz(n) => Ok(Some(*n)),
        other => Err(SqlError::new(
            SqlErrorCode::DatatypeMismatch,
            SqlErrorPhase::Execute,
            format!("asof time column expects integer or timestamp, got {}", other.data_type()),
        )),
    }
}

fn check_options(options: &SqlExecOptions, rows: usize, width: usize) -> Result<(), SqlError> {
    if let Some(cancel) = &options.cancel
        && cancel.load(AtomicOrdering::Relaxed)
    {
        return Err(SqlError::new(
            SqlErrorCode::QueryCanceled,
            SqlErrorPhase::Execute,
            "canceling asof query due to user request",
        ));
    }
    if let Some(deadline) = options.deadline
        && Instant::now() >= deadline
    {
        return Err(SqlError::new(
            SqlErrorCode::QueryCanceled,
            SqlErrorPhase::Execute,
            "canceling asof query due to statement timeout",
        ));
    }
    if let Some(limit) = options.max_rows
        && rows > limit
    {
        return Err(SqlError::new(
            SqlErrorCode::InsufficientResources,
            SqlErrorPhase::Execute,
            format!("asof query exceeded maximum row limit ({limit})"),
        ));
    }
    if let Some(mem_limit) = options.max_memory_bytes {
        let approx = rows.saturating_mul(width.max(1)).saturating_mul(32);
        if approx > mem_limit {
            return Err(SqlError::new(
                SqlErrorCode::InsufficientResources,
                SqlErrorPhase::Execute,
                format!("asof query exceeded maximum memory limit ({mem_limit} bytes)"),
            ));
        }
    }
    Ok(())
}

/// Execute a deterministic temporal as-of join over pinned snapshots of `left_table` and `right_table`.
///
/// Matches non-null equality on `key_col`, applies `right.time <op> left.time`
/// (with optional `tolerance_ns` computed in 128-bit arithmetic to avoid signed
/// overflow), and breaks ties deterministically by greatest `(time, tie)` for
/// backward joins (`<=`, `<`) or smallest `(time, tie)` for forward joins (`>=`, `>`).
pub fn execute_asof(
    db: &Database,
    session: &SqlSession,
    req: &AsofRequest<'_>,
    options: &SqlExecOptions,
) -> Result<SqlResult, SqlError> {
    check_options(options, 0, 1)?;
    let tolerance = validate_tolerance(req.tolerance)?;

    let left_key = session.qualify_table_key(req.left_table);
    let right_key = session.qualify_table_key(req.right_table);

    let Some(left_snap) = session.snapshot_table(db, &left_key)? else {
        return Err(SqlError::new(
            SqlErrorCode::UndefinedTable,
            SqlErrorPhase::Bind,
            format!("relation '{left_key}' does not exist"),
        ));
    };
    let Some(right_snap) = session.snapshot_table(db, &right_key)? else {
        return Err(SqlError::new(
            SqlErrorCode::UndefinedTable,
            SqlErrorPhase::Bind,
            format!("relation '{right_key}' does not exist"),
        ));
    };

    let lschema = left_snap.schema()?;
    let rschema = right_snap.schema()?;

    let find_col = |schema: &[(String, SqlType, bool)], name: &str, tbl: &str| -> Result<usize, SqlError> {
        schema.iter().position(|(n, _, _)| n == name).ok_or_else(|| {
            SqlError::new(
                SqlErrorCode::UndefinedColumn,
                SqlErrorPhase::Bind,
                format!("column '{name}' does not exist in relation '{tbl}'"),
            )
        })
    };

    let l_id_idx = 0usize;
    if lschema.is_empty() {
        return Err(SqlError::new(
            SqlErrorCode::UndefinedColumn,
            SqlErrorPhase::Bind,
            format!("left relation '{left_key}' has no columns"),
        ));
    }
    let l_key_idx = find_col(&lschema, req.key_col, &left_key)?;
    let l_time_idx = find_col(&lschema, req.time_col, &left_key)?;

    let r_key_idx = find_col(&rschema, req.key_col, &right_key)?;
    let r_time_idx = find_col(&rschema, req.time_col, &right_key)?;
    let r_tie_idx = find_col(&rschema, req.tie_col, &right_key)?;

    let payload_indices: Vec<usize> = (0..rschema.len())
        .filter(|&i| i != r_key_idx && i != r_time_idx && i != r_tie_idx)
        .collect();

    let mut fields = Vec::with_capacity(4 + payload_indices.len());
    fields.push(SqlField::computed(&lschema[l_id_idx].0, lschema[l_id_idx].1, lschema[l_id_idx].2));
    fields.push(SqlField::computed(&lschema[l_time_idx].0, lschema[l_time_idx].1, lschema[l_time_idx].2));
    fields.push(SqlField::computed(&rschema[r_tie_idx].0, rschema[r_tie_idx].1, true));
    fields.push(SqlField::computed("quote_ts", rschema[r_time_idx].1, true));
    for &pi in &payload_indices {
        fields.push(SqlField::computed(&rschema[pi].0, rschema[pi].1, true));
    }

    // Index non-null right rows by key, then sort each bucket by `(ts, tie)` ascending.
    struct RightRec {
        ts: i64,
        ts_val: SqlValue,
        tie_val: SqlValue,
        payloads: Vec<SqlValue>,
    }

    let rcount = right_snap.row_count();
    check_options(options, rcount, rschema.len())?;
    let mut right_by_key: HashMap<SqlKey, Vec<RightRec>> = HashMap::new();
    for r in 0..rcount {
        if (r & 1023) == 0 {
            check_options(options, rcount, rschema.len())?;
        }
        let kval = right_snap.cell(r, r_key_idx)?;
        if kval.is_null() {
            continue;
        }
        let ts_val = right_snap.cell(r, r_time_idx)?;
        let Some(ts) = to_nanos(&ts_val)? else {
            continue;
        };
        let tie_val = right_snap.cell(r, r_tie_idx)?;
        let mut payloads = Vec::with_capacity(payload_indices.len());
        for &pi in &payload_indices {
            payloads.push(right_snap.cell(r, pi)?);
        }
        right_by_key
            .entry(SqlKey::from_value(&kval))
            .or_default()
            .push(RightRec { ts, ts_val, tie_val, payloads });
    }

    for bucket in right_by_key.values_mut() {
        bucket.sort_by(|a, b| {
            a.ts.cmp(&b.ts)
                .then_with(|| sort_cmp(&a.tie_val, &b.tie_val, false, Some(false)))
        });
    }

    let lcount = left_snap.row_count();
    check_options(options, lcount, fields.len())?;
    let mut out_rows: Vec<(SqlValue, Vec<SqlValue>)> = Vec::with_capacity(lcount);

    for r in 0..lcount {
        if (r & 1023) == 0 {
            check_options(options, lcount, fields.len())?;
        }
        let id_val = left_snap.cell(r, l_id_idx)?;
        let kval = left_snap.cell(r, l_key_idx)?;
        let ts_val = left_snap.cell(r, l_time_idx)?;
        let l_ts_opt = to_nanos(&ts_val)?;

        let matched: Option<&RightRec> = if kval.is_null() {
            None
        } else if let (Some(l_ts), Some(bucket)) = (l_ts_opt, right_by_key.get(&SqlKey::from_value(&kval))) {
            let pick = match req.operator {
                AsofOp::LtEq => {
                    // Greatest `(ts, tie)` with `r.ts <= l_ts` => last element with `ts <= l_ts`.
                    let pos = bucket.partition_point(|rec| rec.ts <= l_ts);
                    pos.checked_sub(1).map(|idx| &bucket[idx])
                }
                AsofOp::Lt => {
                    // Greatest `(ts, tie)` with `r.ts < l_ts` => last element with `ts < l_ts`.
                    let pos = bucket.partition_point(|rec| rec.ts < l_ts);
                    pos.checked_sub(1).map(|idx| &bucket[idx])
                }
                AsofOp::GtEq => {
                    // Smallest `(ts, tie)` with `r.ts >= l_ts` => first element with `ts >= l_ts`.
                    let pos = bucket.partition_point(|rec| rec.ts < l_ts);
                    bucket.get(pos)
                }
                AsofOp::Gt => {
                    // Smallest `(ts, tie)` with `r.ts > l_ts` => first element with `ts > l_ts`.
                    let pos = bucket.partition_point(|rec| rec.ts <= l_ts);
                    bucket.get(pos)
                }
            };
            pick.filter(|rec| match tolerance {
                None => true,
                Some(tol) => {
                    let delta = if req.operator.is_backward() {
                        i128::from(l_ts) - i128::from(rec.ts)
                    } else {
                        i128::from(rec.ts) - i128::from(l_ts)
                    };
                    delta >= 0 && delta <= tol
                }
            })
        } else {
            None
        };

        let mut row = Vec::with_capacity(fields.len());
        row.push(id_val.clone());
        row.push(ts_val);
        if let Some(m) = matched {
            row.push(m.tie_val.clone());
            row.push(m.ts_val.clone());
            row.extend(m.payloads.iter().cloned());
        } else {
            row.push(SqlValue::Null);
            row.push(SqlValue::Null);
            for _ in &payload_indices {
                row.push(SqlValue::Null);
            }
        }
        out_rows.push((id_val, row));
    }

    // Deterministic output ordered by left `id` ascending.
    out_rows.sort_by(|a, b| sort_cmp(&a.0, &b.0, false, Some(false)));
    let rows = out_rows.into_iter().map(|(_, r)| r).collect();
    Ok(SqlResult { fields, rows })
}

/// Nanosecond time bucketing using exact Euclidean floor division (handles negative timestamps cleanly).
///
/// Computes `origin + width * floor((ts - origin) / width)` in 128-bit arithmetic,
/// checking that `width > 0` (`22023`) and that the result fits in `i64` (`22003`).
pub fn time_bucket_ns(width: i64, ts: i64, origin: i64) -> Result<i64, SqlError> {
    if width <= 0 {
        return Err(SqlError::new(
            SqlErrorCode::InvalidParameterValue,
            SqlErrorPhase::Execute,
            format!("TIME_BUCKET width must be positive, got {width}"),
        ));
    }
    let w = i128::from(width);
    let o = i128::from(origin);
    let delta = i128::from(ts) - o;
    let bucket = o + w * delta.div_euclid(w);
    i64::try_from(bucket).map_err(|_| {
        SqlError::new(
            SqlErrorCode::NumericValueOutOfRange,
            SqlErrorPhase::Execute,
            "TIME_BUCKET result out of 64-bit range",
        )
    })
}

#[allow(dead_code)]
fn _assert_ordering_used(_: Ordering) {}
