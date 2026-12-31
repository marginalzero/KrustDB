//! Collision-free canonical keys and total ordering for GROUP BY, DISTINCT,
//! joins, set operations, and window partitions.

use std::{
    cmp::Ordering,
    hash::{Hash, Hasher},
};

use super::{decimal, types::SqlValue};

/// Hashable, exact equality wrapper for a single `SqlValue`.
///
/// - `Null == Null` (for grouping, DISTINCT, and set algebra).
/// - `-0.0 == +0.0` (canonicalized to `+0.0`).
/// - Decimals normalized to minimal integer/fractional form so `1.0 == 1.00`.
/// - Integers preserve all 64 bits (no float conversion).
/// - Text/binary compared by exact bytes (embedded NULs never collide).
#[derive(Clone, Debug)]
pub enum SqlKey {
    Null,
    Boolean(bool),
    ExactInt(i128),
    Decimal { coeff: i128, scale: u8 },
    FloatBits(u64),
    Varchar(String),
    Varbinary(Vec<u8>),
    Date(i32),
    Time(i64),
    Timestamp(i64),
    IntervalMonth(i32),
    IntervalDayTime(i64),
    Array(Vec<SqlKey>),
}

impl SqlKey {
    pub fn from_value(v: &SqlValue) -> Self {
        match v {
            SqlValue::Null => Self::Null,
            SqlValue::Boolean(b) => Self::Boolean(*b),
            SqlValue::SmallInt(n) => Self::ExactInt(i128::from(*n)),
            SqlValue::Integer(n) => Self::ExactInt(i128::from(*n)),
            SqlValue::BigInt(n) => Self::ExactInt(i128::from(*n)),
            SqlValue::Decimal { coeff, scale } => {
                let mut c = *coeff;
                let mut s = *scale;
                if c == 0 {
                    return Self::ExactInt(0);
                }
                while s > 0 && c % 10 == 0 {
                    c /= 10;
                    s -= 1;
                }
                if s == 0 {
                    Self::ExactInt(c)
                } else {
                    Self::Decimal { coeff: c, scale: s }
                }
            }
            SqlValue::Real(f) => Self::FloatBits(canonical_f64_bits(f64::from(*f))),
            SqlValue::Double(f) => Self::FloatBits(canonical_f64_bits(*f)),
            SqlValue::Varchar(s) => Self::Varchar(s.clone()),
            SqlValue::Varbinary(b) => Self::Varbinary(b.clone()),
            SqlValue::Date(d) => Self::Date(*d),
            SqlValue::Time(t) => Self::Time(*t),
            SqlValue::Timestamp(ns) | SqlValue::TimestampTz(ns) => Self::Timestamp(*ns),
            SqlValue::IntervalMonth(m) => Self::IntervalMonth(*m),
            SqlValue::IntervalDayTime(ns) => Self::IntervalDayTime(*ns),
            SqlValue::Array(items) => Self::Array(items.iter().map(Self::from_value).collect()),
        }
    }
}

fn canonical_f64_bits(f: f64) -> u64 {
    if f == 0.0 {
        0.0f64.to_bits()
    } else if f.is_nan() {
        f64::NAN.to_bits()
    } else {
        f.to_bits()
    }
}

impl PartialEq for SqlKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Boolean(a), Self::Boolean(b)) => a == b,
            (Self::ExactInt(a), Self::ExactInt(b)) => a == b,
            (Self::Decimal { coeff: a, scale: sa }, Self::Decimal { coeff: b, scale: sb }) => {
                decimal::cmp_decimal(*a, *sa, *b, *sb) == Ordering::Equal
            }
            (Self::ExactInt(a), Self::Decimal { coeff: b, scale: sb })
            | (Self::Decimal { coeff: b, scale: sb }, Self::ExactInt(a)) => {
                decimal::cmp_decimal(*a, 0, *b, *sb) == Ordering::Equal
            }
            (Self::FloatBits(a), Self::FloatBits(b)) => a == b,
            (Self::Varchar(a), Self::Varchar(b)) => a.as_bytes() == b.as_bytes(),
            (Self::Varbinary(a), Self::Varbinary(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::Time(a), Self::Time(b)) => a == b,
            (Self::Timestamp(a), Self::Timestamp(b)) => a == b,
            (Self::IntervalMonth(a), Self::IntervalMonth(b)) => a == b,
            (Self::IntervalDayTime(a), Self::IntervalDayTime(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for SqlKey {}

impl Hash for SqlKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Null => 0u8.hash(state),
            Self::Boolean(b) => { 1u8.hash(state); b.hash(state); }
            Self::ExactInt(n) => { 2u8.hash(state); n.hash(state); }
            Self::Decimal { coeff, scale } => {
                // Canonical form guarantees exact ints have scale 0 and trailing zeros stripped.
                3u8.hash(state);
                coeff.hash(state);
                scale.hash(state);
            }
            Self::FloatBits(b) => { 4u8.hash(state); b.hash(state); }
            Self::Varchar(s) => { 5u8.hash(state); s.as_bytes().hash(state); }
            Self::Varbinary(b) => { 6u8.hash(state); b.hash(state); }
            Self::Date(d) => { 7u8.hash(state); d.hash(state); }
            Self::Time(t) => { 8u8.hash(state); t.hash(state); }
            Self::Timestamp(ns) => { 9u8.hash(state); ns.hash(state); }
            Self::IntervalMonth(m) => { 10u8.hash(state); m.hash(state); }
            Self::IntervalDayTime(ns) => { 11u8.hash(state); ns.hash(state); }
            Self::Array(items) => { 12u8.hash(state); items.hash(state); }
        }
    }
}

/// Tuple of `SqlKey` values for multi-column grouping, DISTINCT, and joins.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RowKey(pub Vec<SqlKey>);

impl RowKey {
    pub fn from_values(vals: &[SqlValue]) -> Self {
        Self(vals.iter().map(SqlKey::from_value).collect())
    }
}

/// Compare two `SqlValue`s for sorting with explicit direction and NULL placement.
///
/// Default R rules: `ASC` -> `NULLS LAST`, `DESC` -> `NULLS FIRST`.
pub fn sort_cmp(
    a: &SqlValue,
    b: &SqlValue,
    desc: bool,
    nulls_first: Option<bool>,
) -> Ordering {
    let nf = nulls_first.unwrap_or(desc);
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => if nf { Ordering::Less } else { Ordering::Greater },
        (false, true) => if nf { Ordering::Greater } else { Ordering::Less },
        (false, false) => {
            let ord = super::exec::compare_values(a, b, None).unwrap_or(Ordering::Equal);
            if desc { ord.reverse() } else { ord }
        }
    }
}
