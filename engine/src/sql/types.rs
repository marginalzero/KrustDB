//! SQL logical types, independent validity values, native/q table snapshots,
//! and q analytical mapping.

use std::{fmt, sync::Arc};

use crate::{Column, Dict, Table, Value};

use super::error::{SqlError, SqlErrorCode, SqlErrorPhase};

/// Copyable scalar element type descriptor for `SqlType::Array`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScalarType {
    Null,
    Boolean,
    SmallInt,
    Integer,
    BigInt,
    Decimal { precision: u8, scale: u8 },
    Real,
    Double,
    Varchar,
    VarcharBounded(u32),
    Char(u32),
    Varbinary,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    IntervalMonth,
    IntervalDayTime,
}

impl ScalarType {
    pub fn to_sql_type(self) -> SqlType {
        match self {
            Self::Null => SqlType::Null,
            Self::Boolean => SqlType::Boolean,
            Self::SmallInt => SqlType::SmallInt,
            Self::Integer => SqlType::Integer,
            Self::BigInt => SqlType::BigInt,
            Self::Decimal { precision, scale } => SqlType::Decimal { precision, scale },
            Self::Real => SqlType::Real,
            Self::Double => SqlType::Double,
            Self::Varchar => SqlType::Varchar,
            Self::VarcharBounded(n) => SqlType::VarcharBounded(n),
            Self::Char(n) => SqlType::Char(n),
            Self::Varbinary => SqlType::Varbinary,
            Self::Date => SqlType::Date,
            Self::Time => SqlType::Time,
            Self::Timestamp => SqlType::Timestamp,
            Self::TimestampTz => SqlType::TimestampTz,
            Self::IntervalMonth => SqlType::IntervalMonth,
            Self::IntervalDayTime => SqlType::IntervalDayTime,
        }
    }

    pub fn from_sql_type(ty: SqlType) -> Self {
        match ty {
            SqlType::Null => Self::Null,
            SqlType::Boolean => Self::Boolean,
            SqlType::SmallInt => Self::SmallInt,
            SqlType::Integer => Self::Integer,
            SqlType::BigInt => Self::BigInt,
            SqlType::Decimal { precision, scale } => Self::Decimal { precision, scale },
            SqlType::Real => Self::Real,
            SqlType::Double => Self::Double,
            SqlType::Varchar => Self::Varchar,
            SqlType::VarcharBounded(n) => Self::VarcharBounded(n),
            SqlType::Char(n) => Self::Char(n),
            SqlType::Varbinary => Self::Varbinary,
            SqlType::Date => Self::Date,
            SqlType::Time => Self::Time,
            SqlType::Timestamp => Self::Timestamp,
            SqlType::TimestampTz => Self::TimestampTz,
            SqlType::IntervalMonth => Self::IntervalMonth,
            SqlType::IntervalDayTime => Self::IntervalDayTime,
            SqlType::Array(inner) => inner,
        }
    }
}

/// Logical SQL types for profile R, T, X, and W.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SqlType {
    Null,
    Boolean,
    SmallInt,
    Integer,
    BigInt,
    Decimal { precision: u8, scale: u8 },
    Real,
    Double,
    Varchar,
    VarcharBounded(u32),
    Char(u32),
    Varbinary,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    IntervalMonth,
    IntervalDayTime,
    Array(ScalarType),
}

impl SqlType {
    /// Canonical type name used by metadata and diagnostics.
    pub fn name(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Boolean => "BOOLEAN".to_owned(),
            Self::SmallInt => "SMALLINT".to_owned(),
            Self::Integer => "INTEGER".to_owned(),
            Self::BigInt => "BIGINT".to_owned(),
            Self::Decimal { precision, scale } => format!("DECIMAL({precision},{scale})"),
            Self::Real => "REAL".to_owned(),
            Self::Double => "DOUBLE".to_owned(),
            Self::Varchar => "VARCHAR".to_owned(),
            Self::VarcharBounded(n) => format!("VARCHAR({n})"),
            Self::Char(n) => format!("CHAR({n})"),
            Self::Varbinary => "VARBINARY".to_owned(),
            Self::Date => "DATE".to_owned(),
            Self::Time => "TIME(9)".to_owned(),
            Self::Timestamp => "TIMESTAMP(9)".to_owned(),
            Self::TimestampTz => "TIMESTAMPTZ(9)".to_owned(),
            Self::IntervalMonth => "INTERVAL MONTH".to_owned(),
            Self::IntervalDayTime => "INTERVAL DAY TO SECOND".to_owned(),
            Self::Array(elem) => format!("{}[]", elem.to_sql_type().name()),
        }
    }

    pub fn is_integer(self) -> bool {
        matches!(self, Self::SmallInt | Self::Integer | Self::BigInt)
    }

    pub fn is_varchar(self) -> bool {
        matches!(self, Self::Varchar | Self::VarcharBounded(_) | Self::Char(_))
    }

    pub fn is_exact_numeric(self) -> bool {
        self.is_integer() || matches!(self, Self::Decimal { .. })
    }

    pub fn is_numeric(self) -> bool {
        self.is_exact_numeric() || matches!(self, Self::Real | Self::Double)
    }

    /// Decimal precision digit capacity for exact integers (`5`, `10`, `19`).
    pub fn decimal_capacity(self) -> Option<(u8, u8)> {
        match self {
            Self::SmallInt => Some((5, 0)),
            Self::Integer => Some((10, 0)),
            Self::BigInt => Some((19, 0)),
            Self::Decimal { precision, scale } => Some((precision, scale)),
            _ => None,
        }
    }

    /// True if `other` is strictly compatible for common-type derivation under R rules
    /// (no implicit text<->number, bool<->int, or lossy int<->real mixing).
    pub fn common_type(self, other: Self) -> Option<Self> {
        use SqlType::*;
        if self == other {
            return Some(self);
        }
        match (self, other) {
            (Null, t) | (t, Null) => Some(t),
            (SmallInt, Integer) | (Integer, SmallInt) => Some(Integer),
            (SmallInt, BigInt) | (BigInt, SmallInt) | (Integer, BigInt) | (BigInt, Integer) => {
                Some(BigInt)
            }
            (Decimal { .. }, b) | (b, Decimal { .. }) if b.is_exact_numeric() => {
                let (p1, s1) = self.decimal_capacity()?;
                let (p2, s2) = b.decimal_capacity()?;
                let int_cap = (p1 - s1).max(p2 - s2);
                let scale = s1.max(s2);
                let precision = int_cap.checked_add(scale)?;
                if precision > 38 {
                    return None;
                }
                Some(Decimal { precision: precision.max(1), scale })
            }
            (Real, Double) | (Double, Real) => Some(Double),
            (SmallInt, Real) | (Real, SmallInt) => Some(Real),
            (SmallInt, Double) | (Double, SmallInt) | (Integer, Double) | (Double, Integer) => {
                Some(Double)
            }
            (Timestamp, TimestampTz) | (TimestampTz, Timestamp) => Some(TimestampTz),
            (Date, Timestamp) | (Timestamp, Date) => Some(Timestamp),
            (Date, TimestampTz) | (TimestampTz, Date) => Some(TimestampTz),
            (Varchar, VarcharBounded(_)) | (VarcharBounded(_), Varchar) => Some(Varchar),
            (VarcharBounded(a), VarcharBounded(b)) => Some(VarcharBounded(a.max(b))),
            (Char(a), Char(b)) => Some(Char(a.max(b))),
            (Char(_), Varchar | VarcharBounded(_)) | (Varchar | VarcharBounded(_), Char(_)) => Some(Varchar),
            (Array(a), Array(b)) => a.to_sql_type().common_type(b.to_sql_type()).map(|t| Array(ScalarType::from_sql_type(t))),
            _ => None,
        }
    }
}

impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// Ordered output column metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlField {
    pub name: String,
    pub data_type: SqlType,
    pub nullable: bool,
    pub origin_table: Option<String>,
    pub origin_column: Option<String>,
}

impl SqlField {
    pub fn computed(name: impl Into<String>, data_type: SqlType, nullable: bool) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable,
            origin_table: None,
            origin_column: None,
        }
    }
}

/// SQL scalar value with validity represented independently of payload bits.
#[derive(Clone, Debug)]
pub enum SqlValue {
    Null,
    Boolean(bool),
    SmallInt(i16),
    Integer(i32),
    BigInt(i64),
    /// Exact decimal coefficient (`value = coeff / 10^scale`), max 38 digits.
    Decimal { coeff: i128, scale: u8 },
    Real(f32),
    Double(f64),
    Varchar(String),
    Varbinary(Vec<u8>),
    /// Days since 1970-01-01 (Unix epoch).
    Date(i32),
    /// Nanoseconds since midnight `[0, 86_400_000_000_000)`.
    Time(i64),
    /// Local civil nanoseconds since 1970-01-01 00:00:00.
    Timestamp(i64),
    /// UTC instant nanoseconds since 1970-01-01 00:00:00 UTC.
    TimestampTz(i64),
    /// Signed month offset.
    IntervalMonth(i32),
    /// Signed duration in nanoseconds.
    IntervalDayTime(i64),
    /// Homogeneous SQL array (elements may be `SqlValue::Null`).
    Array(Vec<SqlValue>),
}

impl SqlValue {
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn data_type(&self) -> SqlType {
        match self {
            Self::Null => SqlType::Null,
            Self::Boolean(_) => SqlType::Boolean,
            Self::SmallInt(_) => SqlType::SmallInt,
            Self::Integer(_) => SqlType::Integer,
            Self::BigInt(_) => SqlType::BigInt,
            Self::Decimal { scale, .. } => SqlType::Decimal { precision: 38, scale: *scale },
            Self::Real(_) => SqlType::Real,
            Self::Double(_) => SqlType::Double,
            Self::Varchar(_) => SqlType::Varchar,
            Self::Varbinary(_) => SqlType::Varbinary,
            Self::Date(_) => SqlType::Date,
            Self::Time(_) => SqlType::Time,
            Self::Timestamp(_) => SqlType::Timestamp,
            Self::TimestampTz(_) => SqlType::TimestampTz,
            Self::IntervalMonth(_) => SqlType::IntervalMonth,
            Self::IntervalDayTime(_) => SqlType::IntervalDayTime,
            Self::Array(items) => {
                let elem = items
                    .iter()
                    .find(|v| !v.is_null())
                    .map_or(ScalarType::Null, |v| ScalarType::from_sql_type(v.data_type()));
                SqlType::Array(elem)
            }
        }
    }

    /// Strictly coerce a bound parameter or literal value to `target`.
    pub fn coerce_to(&self, target: SqlType) -> Result<Self, SqlError> {
        if self.is_null() {
            return Ok(Self::Null);
        }
        if self.data_type() == target {
            return Ok(self.clone());
        }
        match (self, target) {
            (Self::Decimal { coeff, scale: from_s }, SqlType::Decimal { precision, scale: to_s }) => {
                let c = super::decimal::rescale(*coeff, *from_s, to_s)?;
                let c = super::decimal::check_precision(c, precision)?;
                return Ok(Self::Decimal { coeff: c, scale: to_s });
            }
            (Self::SmallInt(v), SqlType::Decimal { precision, scale }) => {
                let c = super::decimal::rescale(i128::from(*v), 0, scale)?;
                let c = super::decimal::check_precision(c, precision)?;
                return Ok(Self::Decimal { coeff: c, scale });
            }
            (Self::Integer(v), SqlType::Decimal { precision, scale }) => {
                let c = super::decimal::rescale(i128::from(*v), 0, scale)?;
                let c = super::decimal::check_precision(c, precision)?;
                return Ok(Self::Decimal { coeff: c, scale });
            }
            (Self::BigInt(v), SqlType::Decimal { precision, scale }) => {
                let c = super::decimal::rescale(i128::from(*v), 0, scale)?;
                let c = super::decimal::check_precision(c, precision)?;
                return Ok(Self::Decimal { coeff: c, scale });
            }
            (Self::Timestamp(ns), SqlType::TimestampTz) => return Ok(Self::TimestampTz(*ns)),
            (Self::TimestampTz(ns), SqlType::Timestamp) => return Ok(Self::Timestamp(*ns)),
            (Self::Date(d), SqlType::Timestamp) => return Ok(Self::Timestamp(i64::from(*d) * 86_400_000_000_000)),
            (Self::Date(d), SqlType::TimestampTz) => return Ok(Self::TimestampTz(i64::from(*d) * 86_400_000_000_000)),
            (Self::Varchar(s), SqlType::Varchar) => return Ok(Self::Varchar(s.clone())),
            (Self::Varchar(s), SqlType::VarcharBounded(max_len)) => {
                if s.chars().count() > max_len as usize {
                    return Err(SqlError::new(
                        SqlErrorCode::StringDataRightTruncation,
                        SqlErrorPhase::Execute,
                        format!("value too long for type VARCHAR({max_len})"),
                    ));
                }
                return Ok(Self::Varchar(s.clone()));
            }
            (Self::Varchar(s), SqlType::Char(len)) => {
                let trimmed = s.trim_end_matches(' ');
                if trimmed.chars().count() > len as usize {
                    return Err(SqlError::new(
                        SqlErrorCode::StringDataRightTruncation,
                        SqlErrorPhase::Execute,
                        format!("value too long for type CHAR({len})"),
                    ));
                }
                let mut padded = trimmed.to_owned();
                for _ in trimmed.chars().count()..(len as usize) {
                    padded.push(' ');
                }
                return Ok(Self::Varchar(padded));
            }
            (Self::Array(items), SqlType::Array(elem)) => {
                let elem_ty = elem.to_sql_type();
                let mut out = Vec::with_capacity(items.len());
                for it in items {
                    out.push(if it.is_null() || elem_ty == SqlType::Null {
                        it.clone()
                    } else {
                        it.coerce_to(elem_ty)?
                    });
                }
                return Ok(Self::Array(out));
            }
            _ => {}
        }
        match (self, target) {
            (Self::SmallInt(v), SqlType::Integer) => Ok(Self::Integer(i32::from(*v))),
            (Self::SmallInt(v), SqlType::BigInt) => Ok(Self::BigInt(i64::from(*v))),
            (Self::Integer(v), SqlType::BigInt) => Ok(Self::BigInt(i64::from(*v))),
            (Self::SmallInt(v), SqlType::Real) => Ok(Self::Real(f32::from(*v))),
            (Self::SmallInt(v), SqlType::Double) => Ok(Self::Double(f64::from(*v))),
            (Self::Integer(v), SqlType::Double) => Ok(Self::Double(f64::from(*v))),
            (Self::Real(v), SqlType::Double) => Ok(Self::Double(f64::from(*v))),
            (Self::BigInt(v), SqlType::Integer) => i32::try_from(*v)
                .map(Self::Integer)
                .map_err(|_| SqlError::new(
                    SqlErrorCode::NumericValueOutOfRange,
                    SqlErrorPhase::Execute,
                    format!("parameter value {v} out of range for INTEGER"),
                )),
            (Self::BigInt(v), SqlType::SmallInt) => {
                i16::try_from(*v)
                    .map(Self::SmallInt)
                    .map_err(|_| SqlError::new(
                        SqlErrorCode::NumericValueOutOfRange,
                        SqlErrorPhase::Execute,
                        format!("parameter value {v} out of range for SMALLINT"),
                    ))
            }
            (Self::Integer(v), SqlType::SmallInt) => i16::try_from(*v)
                .map(Self::SmallInt)
                .map_err(|_| SqlError::new(
                    SqlErrorCode::NumericValueOutOfRange,
                    SqlErrorPhase::Execute,
                    format!("parameter value {v} out of range for SMALLINT"),
                )),
            _ => Err(SqlError::new(
                SqlErrorCode::DatatypeMismatch,
                SqlErrorPhase::Execute,
                format!("cannot bind {} value as {}", self.data_type(), target),
            )),
        }
    }
}

impl PartialEq for SqlValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::SmallInt(a), Self::SmallInt(b)) => a == b,
            (Self::Integer(a), Self::Integer(b)) => a == b,
            (Self::BigInt(a), Self::BigInt(b)) => a == b,
            (Self::Decimal { coeff: a, scale: sa }, Self::Decimal { coeff: b, scale: sb }) => {
                a == b && sa == sb
            }
            (Self::Real(a), Self::Real(b)) => a.to_bits() == b.to_bits(),
            (Self::Double(a), Self::Double(b)) => a.to_bits() == b.to_bits(),
            (Self::Varchar(a), Self::Varchar(b)) => a == b,
            (Self::Varbinary(a), Self::Varbinary(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::Time(a), Self::Time(b)) => a == b,
            (Self::Timestamp(a), Self::Timestamp(b)) => a == b,
            (Self::TimestampTz(a), Self::TimestampTz(b)) => a == b,
            (Self::IntervalMonth(a), Self::IntervalMonth(b)) => a == b,
            (Self::IntervalDayTime(a), Self::IntervalDayTime(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SqlValue {}

/// Completed SQL query result with ordered field descriptions and positional rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlResult {
    pub fields: Vec<SqlField>,
    pub rows: Vec<Vec<SqlValue>>,
}

impl SqlResult {
    pub fn column_count(&self) -> usize {
        self.fields.len()
    }

    pub fn row_count(&self) -> usize {
        self.rows.len()
    }
}

/// Owned native SQL table with independent validity channel.
#[derive(Clone, Debug)]
pub struct NativeTable {
    pub fields: Vec<SqlField>,
    pub rows: Vec<Vec<SqlValue>>,
}

/// Pinned snapshot of a registered relation for a single statement execution.
#[derive(Clone, Debug)]
pub enum TableSnapshot {
    /// Flat q table (optionally with explicit column aliases).
    QTable { table: Arc<Table>, aliases: Option<Vec<String>> },
    /// Flattened keyed q table (key columns followed by value columns).
    QKeyed { dict: Arc<Dict>, aliases: Option<Vec<String>> },
    /// Native SQL table with independent validity.
    Native(Arc<NativeTable>),
}

impl TableSnapshot {
    pub fn from_q_value_with_db(
        db: &crate::Database,
        value: &Value,
        aliases: Option<Vec<String>>,
    ) -> Result<Self, SqlError> {
        if let Value::Disk(disk_table) = value {
            let materialized = db.snapshot_disk_table(disk_table).map_err(|e| {
                SqlError::new(
                    SqlErrorCode::InternalError,
                    SqlErrorPhase::Catalog,
                    format!("failed to read disk table '{}': {e}", disk_table.name),
                )
            })?;
            validate_q_table_names(&materialized, aliases.as_deref())?;
            return Ok(Self::QTable { table: Arc::new(materialized), aliases });
        }
        Self::from_q_value(value, aliases)
    }

    pub fn from_q_value(
        value: &Value,
        aliases: Option<Vec<String>>,
    ) -> Result<Self, SqlError> {
        match value {
            Value::Table(t) => {
                validate_q_table_names(t, aliases.as_deref())?;
                Ok(Self::QTable { table: Arc::clone(t), aliases })
            }
            Value::Dict(d) if d.is_keyed_table() => {
                let (Value::Table(keys), Value::Table(vals)) = (d.keys(), d.values()) else {
                    unreachable!()
                };
                if keys.row_count() != vals.row_count() {
                    return Err(SqlError::new(
                        SqlErrorCode::InternalError,
                        SqlErrorPhase::Catalog,
                        "keyed table key and value row counts differ",
                    ));
                }
                let total = keys.columns().len() + vals.columns().len();
                if let Some(a) = aliases.as_deref() {
                    validate_aliases_against_names(
                        keys.columns()
                            .iter()
                            .chain(vals.columns().iter())
                            .map(|(n, _)| n.as_str()),
                        total,
                        Some(a),
                    )?;
                } else {
                    validate_aliases_against_names(
                        keys.columns()
                            .iter()
                            .chain(vals.columns().iter())
                            .map(|(n, _)| n.as_str()),
                        total,
                        None,
                    )?;
                }
                Ok(Self::QKeyed { dict: Arc::clone(d), aliases })
            }
            _ => Err(SqlError::new(
                SqlErrorCode::DatatypeMismatch,
                SqlErrorPhase::Catalog,
                "registered source is not a table or keyed table",
            )),
        }
    }

    pub fn row_count(&self) -> usize {
        match self {
            Self::QTable { table, .. } => table.row_count(),
            Self::QKeyed { dict, .. } => {
                let Value::Table(keys) = dict.keys() else { unreachable!() };
                keys.row_count()
            }
            Self::Native(t) => t.rows.len(),
        }
    }

    /// Exposed schema `(name, type, nullable)` in ordinal order.
    pub fn schema(&self) -> Result<Vec<(String, SqlType, bool)>, SqlError> {
        match self {
            Self::QTable { table, aliases } => {
                let mut out = Vec::with_capacity(table.columns().len());
                for (i, (raw_name, col)) in table.columns().iter().enumerate() {
                    let name = aliases
                        .as_ref()
                        .map_or_else(|| raw_name.clone(), |a| a[i].clone());
                    let ty = map_q_column_type(col)?;
                    let nullable = !matches!(col, Column::Bools(_) | Column::Bytes(_));
                    out.push((name, ty, nullable));
                }
                Ok(out)
            }
            Self::QKeyed { dict, aliases } => {
                let (Value::Table(keys), Value::Table(vals)) = (dict.keys(), dict.values()) else {
                    unreachable!()
                };
                let mut out = Vec::with_capacity(keys.columns().len() + vals.columns().len());
                for (i, (raw_name, col)) in keys
                    .columns()
                    .iter()
                    .chain(vals.columns().iter())
                    .enumerate()
                {
                    let name = aliases
                        .as_ref()
                        .map_or_else(|| raw_name.clone(), |a| a[i].clone());
                    let ty = map_q_column_type(col)?;
                    let nullable = !matches!(col, Column::Bools(_) | Column::Bytes(_));
                    out.push((name, ty, nullable));
                }
                Ok(out)
            }
            Self::Native(t) => Ok(t
                .fields
                .iter()
                .map(|f| (f.name.clone(), f.data_type, f.nullable))
                .collect()),
        }
    }

    pub fn cell(&self, row: usize, col: usize) -> Result<SqlValue, SqlError> {
        match self {
            Self::QTable { table, .. } => map_q_cell(&table.columns()[col].1, row),
            Self::QKeyed { dict, .. } => {
                let (Value::Table(keys), Value::Table(vals)) = (dict.keys(), dict.values()) else {
                    unreachable!()
                };
                let klen = keys.columns().len();
                if col < klen {
                    map_q_cell(&keys.columns()[col].1, row)
                } else {
                    map_q_cell(&vals.columns()[col - klen].1, row)
                }
            }
            Self::Native(t) => Ok(t.rows[row][col].clone()),
        }
    }
}

/// q epoch offset from Unix epoch (2000-01-01 00:00:00 UTC) in days and nanoseconds.
pub const Q_EPOCH_DAYS: i32 = 10_957;
pub const Q_EPOCH_NANOS: i64 = 946_684_800_000_000_000;

/// Map a q `Column` type to its analytical SQL logical type.
pub fn map_q_column_type(column: &Column) -> Result<SqlType, SqlError> {
    match column {
        Column::Bools(_) => Ok(SqlType::Boolean),
        Column::Bytes(_) => Ok(SqlType::SmallInt),
        Column::Shorts(_) => Ok(SqlType::SmallInt),
        Column::Ints(_) => Ok(SqlType::Integer),
        Column::Longs(_) => Ok(SqlType::BigInt),
        Column::Reals(_) => Ok(SqlType::Real),
        Column::Floats(_) => Ok(SqlType::Double),
        Column::Symbols(_) => Ok(SqlType::Varchar),
        Column::Enums(domain, _) => {
            if domain.uses_ordinals() {
                Ok(SqlType::BigInt)
            } else {
                Ok(SqlType::Varchar)
            }
        }
        Column::Timestamps(_) => Ok(SqlType::TimestampTz),
        Column::Dates(_) => Ok(SqlType::Date),
        Column::Timespans(_) => Ok(SqlType::IntervalDayTime),
        Column::Minutes(_) | Column::Seconds(_) | Column::Times(_) => Ok(SqlType::Time),
        Column::Guids(_) => Ok(SqlType::Varbinary),
        Column::Chars(_) => Ok(SqlType::Varbinary),
        Column::Months(_) => Ok(SqlType::IntervalMonth),
        Column::Datetimes(_) => Err(SqlError::new(
            SqlErrorCode::FeatureNotSupported,
            SqlErrorPhase::Bind,
            "q floating datetime column requires explicit conversion policy",
        )),
        Column::Mixed(_) | Column::NestedTable(_) => Err(SqlError::new(
            SqlErrorCode::FeatureNotSupported,
            SqlErrorPhase::Bind,
            "unsupported nested or mixed q column type",
        )),
    }
}

/// Extract a single cell from a q `Column` under analytical SQL mapping rules.
///
/// Sentinels map to `SqlValue::Null`. Integer infinity encodings are rejected
/// with `22003` rather than silently leaking as ordinary finite integers.
pub fn map_q_cell(column: &Column, row: usize) -> Result<SqlValue, SqlError> {
    match column {
        Column::Bools(items) => Ok(SqlValue::Boolean(items[row])),
        Column::Bytes(items) => Ok(SqlValue::SmallInt(i16::from(items[row]))),
        Column::Shorts(items) => match items[row] {
            i16::MIN => Ok(SqlValue::Null),
            v if v == i16::MIN + 1 || v == i16::MAX => Err(range_err("q short infinity sentinel")),
            v => Ok(SqlValue::SmallInt(v)),
        },
        Column::Ints(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q int infinity sentinel")),
            v => Ok(SqlValue::Integer(v)),
        },
        Column::Longs(items) => match items[row] {
            i64::MIN => Ok(SqlValue::Null),
            v if v == i64::MIN + 1 || v == i64::MAX => Err(range_err("q long infinity sentinel")),
            v => Ok(SqlValue::BigInt(v)),
        },
        Column::Reals(items) => {
            let v = items[row];
            if v.is_nan() {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Real(v))
            }
        }
        Column::Floats(items) => {
            let v = items[row];
            if v.is_nan() {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Double(v))
            }
        }
        Column::Symbols(items) => {
            let sym = items[row];
            if sym.is_null() {
                Ok(SqlValue::Null)
            } else {
                let text = sym.as_utf8().ok_or_else(|| {
                    SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Execute,
                        "symbol contains invalid UTF-8 bytes",
                    )
                })?;
                Ok(SqlValue::Varchar(text.to_owned()))
            }
        }
        Column::Enums(domain, items) => {
            let idx = items[row];
            if idx == i32::MIN {
                return Ok(SqlValue::Null);
            }
            if domain.uses_ordinals() {
                return Ok(SqlValue::BigInt(i64::from(idx)));
            }
            if idx < 0 {
                return Err(range_err("negative enum index"));
            }
            let sym = domain.resolve(idx);
            if sym.is_null() {
                Ok(SqlValue::Null)
            } else {
                let text = sym.as_utf8().ok_or_else(|| {
                    SqlError::new(
                        SqlErrorCode::InvalidCharacterValue,
                        SqlErrorPhase::Execute,
                        "enum symbol contains invalid UTF-8 bytes",
                    )
                })?;
                Ok(SqlValue::Varchar(text.to_owned()))
            }
        }
        Column::Timestamps(items) => match items[row] {
            i64::MIN => Ok(SqlValue::Null),
            v if v == i64::MIN + 1 || v == i64::MAX => Err(range_err("q timestamp infinity sentinel")),
            v => v
                .checked_add(Q_EPOCH_NANOS)
                .map(SqlValue::TimestampTz)
                .ok_or_else(|| range_err("q timestamp outside Unix nanosecond range")),
        },
        Column::Dates(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q date infinity sentinel")),
            v => v
                .checked_add(Q_EPOCH_DAYS)
                .map(SqlValue::Date)
                .ok_or_else(|| range_err("q date outside range")),
        },
        Column::Timespans(items) => match items[row] {
            i64::MIN => Ok(SqlValue::Null),
            v if v == i64::MIN + 1 || v == i64::MAX => Err(range_err("q timespan infinity sentinel")),
            v => Ok(SqlValue::IntervalDayTime(v)),
        },
        Column::Minutes(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q minute infinity sentinel")),
            v if !(0..1440).contains(&v) => Err(range_err("q minute outside day")),
            v => Ok(SqlValue::Time(i64::from(v) * 60_000_000_000)),
        },
        Column::Seconds(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q second infinity sentinel")),
            v if !(0..86_400).contains(&v) => Err(range_err("q second outside day")),
            v => Ok(SqlValue::Time(i64::from(v) * 1_000_000_000)),
        },
        Column::Times(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q time infinity sentinel")),
            v if !(0..86_400_000).contains(&v) => Err(range_err("q time outside day")),
            v => Ok(SqlValue::Time(i64::from(v) * 1_000_000)),
        },
        Column::Guids(items) => {
            let g = items[row];
            if g == [0; 16] {
                Ok(SqlValue::Null)
            } else {
                Ok(SqlValue::Varbinary(g.to_vec()))
            }
        }
        Column::Chars(items) => Ok(SqlValue::Varbinary(vec![items[row]])),
        Column::Months(items) => match items[row] {
            i32::MIN => Ok(SqlValue::Null),
            v if v == i32::MIN + 1 || v == i32::MAX => Err(range_err("q month infinity sentinel")),
            v => Ok(SqlValue::IntervalMonth(v)),
        },
        Column::Datetimes(_) | Column::Mixed(_) | Column::NestedTable(_) => Err(SqlError::new(
            SqlErrorCode::FeatureNotSupported,
            SqlErrorPhase::Execute,
            "unsupported q column type",
        )),
    }
}

fn range_err(msg: &str) -> SqlError {
    SqlError::new(SqlErrorCode::NumericValueOutOfRange, SqlErrorPhase::Execute, msg)
}

/// Validate that a q `Table` has unique column names before exposing it to SQL.
pub fn validate_q_table(table: &Table) -> Result<(), SqlError> {
    validate_q_table_names(table, None)
}

fn validate_q_table_names(table: &Table, aliases: Option<&[String]>) -> Result<(), SqlError> {
    validate_aliases_against_names(
        table.columns().iter().map(|(n, _)| n.as_str()),
        table.columns().len(),
        aliases,
    )
}

fn validate_aliases_against_names<'a>(
    raw_names: impl Iterator<Item = &'a str>,
    count: usize,
    aliases: Option<&[String]>,
) -> Result<(), SqlError> {
    let mut seen = std::collections::HashSet::with_capacity(count);
    if let Some(aliases) = aliases {
        if aliases.len() != count {
            return Err(SqlError::new(
                SqlErrorCode::SyntaxError,
                SqlErrorPhase::Catalog,
                format!("expected {count} column aliases, got {}", aliases.len()),
            ));
        }
        for name in aliases {
            if !seen.insert(name.as_str()) {
                return Err(SqlError::new(
                    SqlErrorCode::DuplicateAlias,
                    SqlErrorPhase::Catalog,
                    format!("duplicate column alias '{name}'"),
                ));
            }
        }
    } else {
        for name in raw_names {
            if !seen.insert(name) {
                return Err(SqlError::new(
                    SqlErrorCode::AmbiguousColumn,
                    SqlErrorPhase::Catalog,
                    format!("q table has duplicate column name '{name}'"),
                ));
            }
        }
    }
    Ok(())
}
