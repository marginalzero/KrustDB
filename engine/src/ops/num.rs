//! Numeric kernels on atoms and vectors: type promotion, arithmetic
//! (including temporal arithmetic), comparison, min/max, fill and the
//! unary math functions.
use super::{Simple, domain, length, nyi, type_err};
use crate::{Column, Value, error::QError, value::{Builtin, days_from_civil, NANOS_PER_DAY}};

/// Comparison tolerance: two floats are equal when they differ by at most
/// this fraction of the larger magnitude.
pub(crate) const TOLERANCE: f64 = 1.0 / 8_796_093_022_208.0; // 2^-43

pub(crate) fn is_int(t: i16) -> bool {
    matches!(t, 1 | 4 | 5 | 6 | 7)
}

pub(crate) fn is_num(t: i16) -> bool {
    matches!(t, 1 | 4..=9)
}

pub(crate) fn is_point(t: i16) -> bool {
    matches!(t, 12..=15)
}

pub(crate) fn is_span(t: i16) -> bool {
    matches!(t, 16..=19)
}

pub(crate) fn is_temporal(t: i16) -> bool {
    matches!(t, 12..=19)
}

/// Types whose items are stored as floats.
pub(crate) fn is_floaty(t: i16) -> bool {
    matches!(t, 8 | 9 | 15)
}

/// Integers, temporals and chars widened to longs: a narrower null
/// becomes the long null, other values (infinities included) keep their
/// value. `None` for floats, symbols and guids.
pub(crate) fn ints(column: &Column) -> Option<Vec<i64>> {
    fn wide<T: Copy + Into<i64> + PartialEq>(v: &[T], null: T) -> Vec<i64> {
        v.iter().map(|&n| if n == null { i64::MIN } else { n.into() }).collect()
    }
    Some(match column {
        Column::Bools(v) => v.iter().map(|&b| i64::from(b)).collect(),
        Column::Bytes(v) | Column::Chars(v) => v.iter().map(|&b| i64::from(b)).collect(),
        Column::Shorts(v) => wide(v, i16::MIN),
        Column::Ints(v) | Column::Months(v) | Column::Dates(v) | Column::Minutes(v) | Column::Seconds(v) | Column::Times(v) => {
            wide(v, i32::MIN)
        }
        Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => v.to_vec(),
        _ => return None,
    })
}

/// A validated, borrowed numeric input. Even an empty symbol column
/// must report a type error before the caller starts iterating.
#[derive(Clone, Copy)]
pub(crate) enum FloatSlice<'a> {
    Bool(&'a [bool]),
    Byte(&'a [u8]),
    Short(&'a [i16]),
    Int(&'a [i32]),
    Long(&'a [i64]),
    Real(&'a [f32]),
    Float(&'a [f64]),
}

impl<'a> FloatSlice<'a> {
    // Let single-row consumers dispatch just once on the source column.
    #[inline(always)]
    pub(crate) fn new(column: &'a Column) -> Option<Self> {
        Some(match column {
            Column::Bools(v) => Self::Bool(v),
            Column::Bytes(v) | Column::Chars(v) => Self::Byte(v),
            Column::Shorts(v) => Self::Short(v),
            Column::Ints(v)
            | Column::Months(v)
            | Column::Dates(v)
            | Column::Minutes(v)
            | Column::Seconds(v)
            | Column::Times(v) => Self::Int(v),
            Column::Longs(v) | Column::Timestamps(v) | Column::Timespans(v) => Self::Long(v),
            Column::Reals(v) => Self::Real(v),
            Column::Floats(v) | Column::Datetimes(v) => Self::Float(v),
            _ => return None,
        })
    }

    #[inline]
    pub(crate) fn at(self, row: usize) -> f64 {
        match self {
            Self::Bool(v) => f64::from(u8::from(v[row])),
            Self::Byte(v) => f64::from(v[row]),
            Self::Short(v) => short_float(v[row]),
            Self::Int(v) => int_float(v[row]),
            Self::Long(v) => long_float(v[row]),
            Self::Real(v) => f64::from(v[row]),
            Self::Float(v) => v[row],
        }
    }

    /// Borrow native doubles, otherwise widen one contiguous block.
    pub(crate) fn block<'b>(self, start: usize, atom: bool, out: &'b mut [f64]) -> &'b [f64]
    where
        'a: 'b,
    {
        fn fill<T: Copy>(out: &mut [f64], input: &[T], map: impl Fn(T) -> f64) {
            for (dest, &value) in out.iter_mut().zip(input) {
                *dest = map(value);
            }
        }
        if atom {
            out.fill(self.at(0));
            return out;
        }
        let range = start..start + out.len();
        match self {
            Self::Bool(v) => fill(out, &v[range], |b| f64::from(u8::from(b))),
            Self::Byte(v) => fill(out, &v[range], f64::from),
            Self::Short(v) => fill(out, &v[range], short_float),
            Self::Int(v) => fill(out, &v[range], int_float),
            Self::Long(v) => fill(out, &v[range], long_float),
            Self::Real(v) => fill(out, &v[range], f64::from),
            Self::Float(v) => return &v[range],
        }
        out
    }
}

fn short_float(n: i16) -> f64 {
    as_float(n, i16::MIN, i16::MAX)
}

fn int_float(n: i32) -> f64 {
    as_float(n, i32::MIN, i32::MAX)
}

fn long_float(n: i64) -> f64 {
    as_float(n, i64::MIN, i64::MAX)
}

pub(crate) fn as_float<T: Into<i64>>(n: T, null: T, inf: T) -> f64 {
    let n = n.into();
    let inf = inf.into();
    if n == null.into() {
        f64::NAN
    } else if n == inf {
        f64::INFINITY
    } else if n == -inf {
        f64::NEG_INFINITY
    } else {
        n as f64
    }
}

/// Any numeric, temporal or char column as floats: nulls become NaN and
/// each type's infinities become the float infinities.
pub(crate) fn floats(column: &Column) -> Option<Vec<f64>> {
    use FloatSlice as F;
    Some(match FloatSlice::new(column)? {
        F::Bool(v) => v.iter().map(|&b| f64::from(u8::from(b))).collect(),
        F::Byte(v) => v.iter().map(|&b| f64::from(b)).collect(),
        F::Short(v) => v.iter().copied().map(short_float).collect(),
        F::Int(v) => v.iter().copied().map(int_float).collect(),
        F::Long(v) => v.iter().copied().map(long_float).collect(),
        F::Real(v) => v.iter().map(|&f| f64::from(f)).collect(),
        F::Float(v) => v.to_vec(),
    })
}

/// q's float null is the positive quiet NaN; results are normalized to it.
pub(crate) fn canonical(f: f64) -> f64 {
    if f.is_nan() { f64::NAN } else { f }
}

fn narrow32(n: i64) -> i32 {
    match n {
        i64::MIN => i32::MIN,
        i64::MAX => i32::MAX,
        n if n == i64::MIN + 1 => i32::MIN + 1,
        n => n as i32,
    }
}

fn narrow16(n: i64) -> i16 {
    match n {
        i64::MIN => i16::MIN,
        i64::MAX => i16::MAX,
        n if n == i64::MIN + 1 => i16::MIN + 1,
        n => n as i16,
    }
}

/// The scalar equivalent of `column_i`, including wrapping and sentinel
/// narrowing. Keep the integer-to-real conversion direct to avoid rounding twice.
pub(crate) fn atom_i(t: i16, n: i64) -> Value {
    match t {
        1 => Value::Bool(n != 0),
        4 => Value::Byte(n as u8),
        5 => Value::Short(narrow16(n)),
        6 => Value::Int(narrow32(n)),
        8 => Value::Real(if n == i64::MIN { f32::NAN } else { n as f32 }),
        9 => Value::Float(if n == i64::MIN { f64::NAN } else { n as f64 }),
        10 => Value::Char(n as u8),
        12 => Value::Timestamp(n),
        13 => Value::Month(narrow32(n)),
        14 => Value::Date(narrow32(n)),
        15 => Value::Datetime(if n == i64::MIN { f64::NAN } else { n as f64 }),
        16 => Value::Timespan(n),
        17 => Value::Minute(narrow32(n)),
        18 => Value::Second(narrow32(n)),
        19 => Value::Time(narrow32(n)),
        _ => Value::Long(n),
    }
}

/// A column of type `t` from long values: nulls and infinities map to the
/// type's own, other values wrap to its width.
pub(crate) fn column_i(t: i16, v: Vec<i64>) -> Column {
    let i32s = |v: Vec<i64>| v.into_iter().map(narrow32).collect();
    match t {
        1 => Column::Bools(v.into_iter().map(|n| n != 0).collect()),
        4 => Column::Bytes(v.into_iter().map(|n| n as u8).collect()),
        5 => Column::Shorts(v.into_iter().map(narrow16).collect()),
        6 => Column::Ints(i32s(v)),
        10 => Column::Chars(v.into_iter().map(|n| n as u8).collect()),
        12 => Column::Timestamps(v.into()),
        13 => Column::Months(i32s(v)),
        14 => Column::Dates(i32s(v)),
        15 => Column::Datetimes(v.into_iter().map(|n| if n == i64::MIN { f64::NAN } else { n as f64 }).collect()),
        16 => Column::Timespans(v.into()),
        17 => Column::Minutes(i32s(v)),
        18 => Column::Seconds(i32s(v)),
        19 => Column::Times(i32s(v)),
        8 => Column::Reals(v.into_iter().map(|n| if n == i64::MIN { f32::NAN } else { n as f32 }).collect()),
        9 => Column::Floats(v.into_iter().map(|n| if n == i64::MIN { f64::NAN } else { n as f64 }).collect()),
        _ => Column::Longs(v.into()),
    }
}

/// A float to a long as q converts it: NaN is null, out of range saturates.
pub(crate) fn f2i(f: f64) -> i64 {
    if f.is_nan() { i64::MIN } else if f >= i64::MAX as f64 { i64::MAX } else if f <= -(i64::MAX as f64) { i64::MIN } else { f as i64 }
}

fn as_real(f: f64) -> f32 {
    if f.is_nan() { f32::NAN } else { f as f32 }
}

fn rounded_int(f: f64) -> i64 {
    if f == f64::INFINITY {
        i64::MAX
    } else if f == f64::NEG_INFINITY {
        i64::MIN + 1
    } else {
        f2i(f.round())
    }
}

/// The scalar equivalent of `column_f`.
pub(crate) fn atom_f(t: i16, f: f64) -> Value {
    match t {
        8 => Value::Real(as_real(f)),
        15 => Value::Datetime(canonical(f)),
        9 => Value::Float(canonical(f)),
        t => atom_i(t, rounded_int(f)),
    }
}

/// A column of type `t` from floats.
pub(crate) fn column_f(t: i16, v: Vec<f64>) -> Column {
    match t {
        8 => Column::Reals(v.into_iter().map(as_real).collect()),
        15 => Column::Datetimes(v.into_iter().map(canonical).collect()),
        9 => Column::Floats(v.into_iter().map(canonical).collect()),
        t => column_i(t, v.into_iter().map(rounded_int).collect()),
    }
}

/// Nanoseconds in one unit of a span type.
fn span_unit(t: i16) -> i64 {
    match t {
        17 => 60_000_000_000,
        18 => 1_000_000_000,
        19 => 1_000_000,
        _ => 1,
    }
}

fn months_to_days(m: i64) -> i64 {
    days_from_civil(2000 + m.div_euclid(12), m.rem_euclid(12) + 1, 1)
}

/// Scale a long keeping null and infinities.
fn scale(n: i64, by: i64) -> i64 {
    match n {
        i64::MIN | i64::MAX => n,
        n if n == i64::MIN + 1 => n,
        n => n.wrapping_mul(by),
    }
}

/// A temporal column as nanoseconds: points since 2000.01.01, spans as
/// durations.
pub(crate) fn to_nanos(column: &Column) -> Option<Vec<i64>> {
    let t = column.type_code();
    if t == 15 {
        let Column::Datetimes(v) = column else { unreachable!() };
        return Some(v.iter().map(|&f| {
            if f.is_nan() { return i64::MIN; }
            let micros = (f * 86_400_000_000.0).round() as i64;
            micros.checked_mul(1000).unwrap_or(if f > 0.0 { i64::MAX } else { i64::MIN + 1 })
        }).collect());
    }
    let v = ints(column)?;
    Some(match t {
        12 | 16 => v,
        13 => v.into_iter().map(|m| if m == i64::MIN || m == i64::MAX || m == i64::MIN + 1 || m.abs() > i64::from(i32::MAX) {
            scale(m, 1)
        } else {
            months_to_days(m) * NANOS_PER_DAY
        }).collect(),
        14 => v.into_iter().map(|d| scale(d, NANOS_PER_DAY)).collect(),
        17..=19 => v.into_iter().map(|n| scale(n, span_unit(t))).collect(),
        _ => return None,
    })
}

/// Broadcast an atom over a vector: the result length and whether both
/// operands were atoms.
pub(crate) fn conform(x: &Simple, y: &Simple) -> Result<(usize, bool), QError> {
    match (x.atom, y.atom) {
        (true, true) => Ok((1, true)),
        (false, true) => Ok((x.len(), false)),
        (true, false) => Ok((y.len(), false)),
        (false, false) if x.len() == y.len() => Ok((x.len(), false)),
        _ => Err(length()),
    }
}

#[inline]
pub(crate) fn at<T: Copy>(v: &[T], atom: bool, i: usize) -> T {
    if atom { v[0] } else { v[i] }
}

/// Wrap a computed column as an atom or a vector.
pub(crate) fn finish(column: Column, atom: bool) -> Value {
    if atom { column.item(0) } else { Value::Vector(column) }
}

/// How a binary arithmetic operation computes and what type it returns.
#[derive(Clone, Copy, Debug)]
struct Plan {
    result: i16,
    float: bool,
    /// Convert both temporal operands to nanoseconds first.
    nanos: bool,
    /// Multiply span operands to this span type's unit.
    span: Option<i16>,
}

impl Plan {
    fn int(result: i16) -> Self {
        Self { result, float: false, nanos: false, span: None }
    }
    fn float(result: i16) -> Self {
        Self { result, float: true, nanos: false, span: None }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Int,
    Float,
    Point,
    Span,
    Other,
}

fn kind(t: i16) -> Kind {
    match t {
        1 | 4..=7 => Kind::Int,
        8 | 9 => Kind::Float,
        12..=15 => Kind::Point,
        16..=19 => Kind::Span,
        _ => Kind::Other,
    }
}

fn numeric_result(tx: i16, ty: i16) -> Plan {
    if tx == 9 || ty == 9 { Plan::float(9) } else if tx == 8 || ty == 8 { Plan::float(8) } else if tx == 7 || ty == 7 { Plan::int(7) } else { Plan::int(6) }
}

/// The finer of two span types: timespan, then time, second, minute.
fn finer(a: i16, b: i16) -> i16 {
    let order = |t: i16| match t { 16 => 0, 19 => 1, 18 => 2, _ => 3 };
    if order(a) <= order(b) { a } else { b }
}

fn plan(op: Builtin, tx: i16, ty: i16) -> Result<Plan, QError> {
    use Kind::*;
    let (kx, ky) = (kind(tx), kind(ty));
    if kx == Other || ky == Other {
        return Err(type_err());
    }
    if op == Builtin::Divide {
        return Ok(Plan::float(9));
    }
    let temporal_with_number = |t: i16, k: Kind| -> Plan {
        match (t, k) {
            (15, _) => Plan::float(15),
            (14, Float) => Plan::float(15),
            (_, Float) => Plan::float(9),
            _ => Plan::int(t),
        }
    };
    Ok(match (kx, ky) {
        (Int | Float, Int | Float) => numeric_result(tx, ty),
        (Point | Span, Int | Float) if op == Builtin::Multiply => if ky == Float { Plan::float(9) } else { temporal_with_number(tx, ky) },
        (Int | Float, Point | Span) if op == Builtin::Multiply => if kx == Float { Plan::float(9) } else { temporal_with_number(ty, kx) },
        (Point | Span, Point | Span) if op == Builtin::Multiply => return Err(type_err()),
        (Point | Span, Int | Float) => temporal_with_number(tx, ky),
        (Int | Float, Point | Span) => temporal_with_number(ty, kx),
        (Point, Span) | (Span, Point) => Plan { result: 12, float: false, nanos: true, span: None },
        (Span, Span) if tx == ty => Plan::int(tx),
        (Span, Span) => Plan { result: finer(tx, ty), float: false, nanos: false, span: Some(finer(tx, ty)) },
        (Point, Point) if tx == ty => match tx {
            15 => Plan::float(9),
            12 => Plan::int(16),
            _ => Plan::int(6),
        },
        (Point, Point) => return Err(type_err()),
        _ => return Err(type_err()),
    })
}

pub(crate) fn long_op(op: Builtin, x: i64, y: i64) -> i64 {
    if x == i64::MIN || y == i64::MIN {
        return i64::MIN;
    }
    match op {
        Builtin::Add => x.wrapping_add(y),
        Builtin::Subtract => x.wrapping_sub(y),
        _ => x.wrapping_mul(y),
    }
}

pub(crate) fn float_op(op: Builtin, x: f64, y: f64) -> f64 {
    /*
     * q subtracts by adding the negation, so a null on the right comes out
     * with its sign flipped.
     */
    if op == Builtin::Subtract && y.is_nan() && !x.is_nan() {
        return -f64::NAN;
    }
    canonical(match op {
        Builtin::Add => x + y,
        Builtin::Subtract => x - y,
        Builtin::Multiply => x * y,
        _ => x / y,
    })
}

fn float_atom(v: &Value) -> f64 {
    match v {
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Byte(n) => f64::from(*n),
        Value::Short(n) => short_float(*n),
        Value::Int(n)
        | Value::Month(n)
        | Value::Date(n)
        | Value::Minute(n)
        | Value::Second(n)
        | Value::Time(n) => int_float(*n),
        Value::Long(n) | Value::Timestamp(n) | Value::Timespan(n) => long_float(*n),
        Value::Real(x) => f64::from(*x),
        Value::Float(x) | Value::Datetime(x) => *x,
        _ => f64::NAN,
    }
}

/// Use the column promotion plan without constructing singleton buffers.
pub(super) fn scalar_arith(op: Builtin, x: &Value, y: &Value) -> Option<Value> {
    let (tx, ty) = (-x.type_code(), -y.type_code());
    if !is_num(tx) || !is_num(ty) {
        return None;
    }
    let p = plan(op, tx, ty).ok()?;
    if p.float {
        let value = float_op(op, float_atom(x), float_atom(y));
        /*
         * Float subtraction may return a negative null. Only Real
         * results pass through the narrowing conversion.
         */
        Some(if p.result == 9 {
            Value::Float(value)
        } else {
            atom_f(p.result, value)
        })
    } else {
        Some(atom_i(
            p.result,
            long_op(op, super::as_long(x)?, super::as_long(y)?),
        ))
    }
}

/// Read neighboring values directly so each subtraction is independent.
fn deltas_from_slice<T: Copy + Default>(xs: &[T], subtract: impl Fn(T, T) -> T) -> Vec<T> {
    let mut out = Vec::with_capacity(xs.len());
    if let Some((&first, tail)) = xs.split_first() {
        out.push(subtract(first, T::default()));
        out.extend(tail.iter().zip(xs).map(|(&x, &y)| subtract(x, y)));
    }
    out
}

/// When widening was necessary, reuse that buffer for the differences.
fn deltas_in_place<T: Copy + Default>(mut xs: Vec<T>, subtract: impl Fn(T, T) -> T) -> Vec<T> {
    let mut previous = T::default();
    for x in &mut xs {
        let next = *x;
        *x = subtract(next, previous);
        previous = next;
    }
    xs
}

/// Float results keep the sign of a right-hand null after subtraction.
fn arithmetic_floats(result: i16, values: Vec<f64>) -> Column {
    match result {
        9 => Column::Floats(values.into()),
        t => column_f(t, values),
    }
}

/// Subtract the preceding item, starting with the column's zero. Use
/// the same promotion and null rules as a subtraction of two columns.
pub(super) fn deltas(column: &Column) -> Option<Column> {
    let t = column.type_code();
    let p = plan(Builtin::Subtract, t, t).ok()?;
    if p.float {
        let sub = |x, y| float_op(Builtin::Subtract, x, y);
        let values = match column {
            Column::Floats(xs) | Column::Datetimes(xs) => deltas_from_slice(xs, sub),
            _ => deltas_in_place(floats(column)?, sub),
        };
        Some(arithmetic_floats(p.result, values))
    } else {
        let sub = |x, y| long_op(Builtin::Subtract, x, y);
        let values = match column {
            Column::Longs(xs) | Column::Timestamps(xs) | Column::Timespans(xs) => {
                deltas_from_slice(xs, sub)
            }
            _ => deltas_in_place(ints(column)?, sub),
        };
        Some(column_i(p.result, values))
    }
}

#[inline(always)]
pub(crate) fn is_ordinary_i64(n: i64) -> bool {
    (n as u64).wrapping_sub((i64::MIN + 2) as u64) < (u64::MAX - 2)
}

#[inline(always)]
pub(crate) fn is_ordinary_i32(n: i32) -> bool {
    (n as u32).wrapping_sub((i32::MIN + 2) as u32) < (u32::MAX - 2)
}

#[inline(always)]
fn long_float_fast(n: i64) -> f64 {
    if is_ordinary_i64(n) { n as f64 } else { long_float(n) }
}

#[inline(always)]
fn int_float_fast(n: i32) -> f64 {
    if is_ordinary_i32(n) { f64::from(n) } else { int_float(n) }
}

fn arith_longs(op: Builtin, a: &[i64], a_atom: bool, b: &[i64], b_atom: bool, len: usize) -> Vec<i64> {
    macro_rules! run {
        ($f:expr) => {
            match (a_atom, b_atom) {
                (false, false) => a.iter().zip(b).map(|(&x, &y)| $f(x, y)).collect(),
                (false, true) => {
                    let y = b[0];
                    if y == i64::MIN { vec![i64::MIN; len] } else { a.iter().map(|&x| $f(x, y)).collect() }
                }
                (true, false) => {
                    let x = a[0];
                    if x == i64::MIN { vec![i64::MIN; len] } else { b.iter().map(|&y| $f(x, y)).collect() }
                }
                (true, true) => vec![$f(a[0], b[0])],
            }
        };
    }
    match op {
        Builtin::Add => run!(|x: i64, y: i64| if x == i64::MIN || y == i64::MIN { i64::MIN } else { x.wrapping_add(y) }),
        Builtin::Subtract => run!(|x: i64, y: i64| if x == i64::MIN || y == i64::MIN { i64::MIN } else { x.wrapping_sub(y) }),
        _ => run!(|x: i64, y: i64| if x == i64::MIN || y == i64::MIN { i64::MIN } else { x.wrapping_mul(y) }),
    }
}

fn arith_floats(op: Builtin, a: &[f64], a_atom: bool, b: &[f64], b_atom: bool) -> Vec<f64> {
    macro_rules! run {
        ($f:expr) => {
            match (a_atom, b_atom) {
                (false, false) => a.iter().zip(b).map(|(&x, &y)| $f(x, y)).collect(),
                (false, true) => {
                    let y = b[0];
                    a.iter().map(|&x| $f(x, y)).collect()
                }
                (true, false) => {
                    let x = a[0];
                    b.iter().map(|&y| $f(x, y)).collect()
                }
                (true, true) => vec![$f(a[0], b[0])],
            }
        };
    }
    match op {
        Builtin::Add => run!(|x: f64, y: f64| canonical(x + y)),
        Builtin::Multiply => run!(|x: f64, y: f64| canonical(x * y)),
        Builtin::Divide => run!(|x: f64, y: f64| canonical(x / y)),
        _ => run!(|x: f64, y: f64| float_op(Builtin::Subtract, x, y)),
    }
}

fn arith_float_long(op: Builtin, fs: &[f64], f_atom: bool, ls: &[i64], l_atom: bool, swap: bool) -> Vec<f64> {
    let apply = |a: f64, b: f64| match op {
        Builtin::Add => canonical(a + b),
        Builtin::Multiply => canonical(a * b),
        Builtin::Divide => canonical(a / b),
        _ => float_op(Builtin::Subtract, a, b),
    };
    let pair = |f: f64, l: f64| if swap { apply(l, f) } else { apply(f, l) };
    match (f_atom, l_atom) {
        (false, false) => {
            let mut out = Vec::with_capacity(fs.len());
            let (f_chunks, f_tail) = fs.as_chunks::<8>();
            let (l_chunks, l_tail) = ls.as_chunks::<8>();
            for (fc, lc) in f_chunks.iter().zip(l_chunks) {
                if lc.iter().fold(true, |ok, &v| ok & is_ordinary_i64(v)) {
                    let mut buf = [0.0; 8];
                    for i in 0..8 {
                        buf[i] = pair(fc[i], lc[i] as f64);
                    }
                    out.extend_from_slice(&buf);
                } else {
                    for i in 0..8 {
                        out.push(pair(fc[i], long_float(lc[i])));
                    }
                }
            }
            for (&f, &l) in f_tail.iter().zip(l_tail) {
                out.push(pair(f, long_float_fast(l)));
            }
            out
        }
        (false, true) => {
            let l = long_float(ls[0]);
            fs.iter().map(|&f| pair(f, l)).collect()
        }
        (true, false) => {
            let f = fs[0];
            ls.iter().map(|&l| pair(f, long_float_fast(l))).collect()
        }
        (true, true) => vec![pair(fs[0], long_float(ls[0]))],
    }
}

fn arith_float_int(op: Builtin, fs: &[f64], f_atom: bool, is: &[i32], i_atom: bool, swap: bool) -> Vec<f64> {
    let apply = |a: f64, b: f64| match op {
        Builtin::Add => canonical(a + b),
        Builtin::Multiply => canonical(a * b),
        Builtin::Divide => canonical(a / b),
        _ => float_op(Builtin::Subtract, a, b),
    };
    let pair = |f: f64, v: f64| if swap { apply(v, f) } else { apply(f, v) };
    match (f_atom, i_atom) {
        (false, false) => fs.iter().zip(is).map(|(&f, &v)| pair(f, int_float_fast(v))).collect(),
        (false, true) => {
            let v = int_float(is[0]);
            fs.iter().map(|&f| pair(f, v)).collect()
        }
        (true, false) => {
            let f = fs[0];
            is.iter().map(|&v| pair(f, int_float_fast(v))).collect()
        }
        (true, true) => vec![pair(fs[0], int_float(is[0]))],
    }
}

/// `+ - * %` on atoms and vectors.
pub(crate) fn arith(op: Builtin, x: &Simple, y: &Simple) -> Result<Value, QError> {
    let (tx, ty) = (x.t(), y.t());
    let p = plan(op, tx, ty)?;
    let (len, atom) = conform(x, y)?;
    let column = if let (Column::Longs(a), Column::Longs(b)) = (&x.col, &y.col)
        && !p.float && p.result == 7
    {
        if atom { return Ok(Value::Long(long_op(op, a[0], b[0]))); }
        Column::Longs(arith_longs(op, a, x.atom, b, y.atom, len).into())
    } else if let (Column::Floats(a), Column::Floats(b)) = (&x.col, &y.col)
        && p.float && p.result == 9
    {
        if atom { return Ok(Value::Float(float_op(op, a[0], b[0]))); }
        Column::Floats(arith_floats(op, a, x.atom, b, y.atom).into())
    } else if let (Column::Floats(a), Column::Longs(b)) = (&x.col, &y.col)
        && p.float && p.result == 9
    {
        if atom { return Ok(Value::Float(float_op(op, a[0], long_float(b[0])))); }
        Column::Floats(arith_float_long(op, a, x.atom, b, y.atom, false).into())
    } else if let (Column::Longs(a), Column::Floats(b)) = (&x.col, &y.col)
        && p.float && p.result == 9
    {
        if atom { return Ok(Value::Float(float_op(op, long_float(a[0]), b[0]))); }
        Column::Floats(arith_float_long(op, b, y.atom, a, x.atom, true).into())
    } else if let (Column::Floats(a), Column::Ints(b)) = (&x.col, &y.col)
        && p.float && p.result == 9
    {
        if atom { return Ok(Value::Float(float_op(op, a[0], int_float(b[0])))); }
        Column::Floats(arith_float_int(op, a, x.atom, b, y.atom, false).into())
    } else if let (Column::Ints(a), Column::Floats(b)) = (&x.col, &y.col)
        && p.float && p.result == 9
    {
        if atom { return Ok(Value::Float(float_op(op, int_float(a[0]), b[0]))); }
        Column::Floats(arith_float_int(op, b, y.atom, a, x.atom, true).into())
    } else if p.float {
        // Datetime arithmetic with a timespan-like operand is in days.
        let (a, b) = (floats(&x.col).ok_or_else(type_err)?, floats(&y.col).ok_or_else(type_err)?);
        let v: Vec<f64> = (0..len).map(|i| float_op(op, at(&a, x.atom, i), at(&b, y.atom, i))).collect();
        arithmetic_floats(p.result, v)
    } else {
        let convert = |s: &Simple| -> Result<Vec<i64>, QError> {
            if p.nanos && is_temporal(s.t()) {
                to_nanos(&s.col).ok_or_else(type_err)
            } else if let Some(span) = p.span {
                let v = ints(&s.col).ok_or_else(type_err)?;
                let factor = span_unit(s.t()) / span_unit(span);
                Ok(v.into_iter().map(|n| scale(n, factor)).collect())
            } else {
                ints(&s.col).ok_or_else(type_err)
            }
        };
        let (a, b) = (convert(x)?, convert(y)?);
        column_i(p.result, (0..len).map(|i| long_op(op, at(&a, x.atom, i), at(&b, y.atom, i))).collect())
    };
    Ok(finish(column, atom))
}

/// Keep the same three operations and intermediate sentinels as q mod.
pub(super) fn long_mod(x: &Simple, y: &Simple) -> Result<Value, QError> {
    let (Column::Longs(a), Column::Longs(b)) = (&x.col, &y.col) else { return Err(type_err()); };
    let (len, atom) = conform(x, y)?;
    if !x.atom && y.atom && b[0] > 0 {
        let q = b[0];
        let safe_neg = i64::MIN.saturating_add(q);
        let fallback = |p: i64| {
            long_op(Builtin::Subtract, p, long_op(Builtin::Multiply, q, long_div(p, q)))
        };
        let out: Vec<i64> = if (q & (q - 1)) == 0 {
            let mask = q - 1;
            a.iter()
                .map(|&p| {
                    if p >= 0 || p > safe_neg {
                        p & mask
                    } else {
                        fallback(p)
                    }
                })
                .collect()
        } else {
            a.iter()
                .map(|&p| {
                    if p >= 0 {
                        p % q
                    } else if p > safe_neg {
                        p.rem_euclid(q)
                    } else {
                        fallback(p)
                    }
                })
                .collect()
        };
        return Ok(Value::Vector(Column::Longs(out.into())));
    }
    let compute = |i| {
        let (p, q) = (at(a, x.atom, i), at(b, y.atom, i));
        long_op(Builtin::Subtract, p, long_op(Builtin::Multiply, q, long_div(p, q)))
    };
    if atom { return Ok(Value::Long(compute(0))); }
    Ok(Value::Vector(Column::Longs((0..len).map(compute).collect())))
}

/// Floor division of longs: a zero divisor gives 0W for a positive
/// dividend and null otherwise.
fn long_div(x: i64, y: i64) -> i64 {
    if x == i64::MIN || y == i64::MIN {
        return i64::MIN;
    }
    if y == 0 {
        return if x > 0 { i64::MAX } else { i64::MIN };
    }
    if x == i64::MIN + 1 && y == -1 {
        return i64::MAX;
    }
    x.div_euclid(y) - i64::from(y < 0 && x.rem_euclid(y) != 0)
}

/// `div`: floor division. Integers stay integral; a float dividend gives
/// a float.
pub(crate) fn div(x: &Simple, y: &Simple) -> Result<Value, QError> {
    let (tx, ty) = (x.t(), y.t());
    let (kx, ky) = (kind(tx), kind(ty));
    if kx == Kind::Other || ky == Kind::Other {
        return Err(type_err());
    }
    let result = match (kx, ky) {
        (Kind::Float, _) => 9,
        (Kind::Int, Kind::Int) => if tx == 7 || ty == 7 { 7 } else { 6 },
        (Kind::Int, Kind::Float) => 7,
        (Kind::Point | Kind::Span, Kind::Int | Kind::Float) => tx,
        (Kind::Point | Kind::Span, Kind::Point | Kind::Span) if tx == ty => tx,
        (Kind::Int, Kind::Point | Kind::Span) => 7,
        _ => return Err(type_err()),
    };
    let (len, atom) = conform(x, y)?;
    let column = if kx == Kind::Float || ky == Kind::Float || tx == 15 || ty == 15 {
        let (a, b) = (floats(&x.col).ok_or_else(type_err)?, floats(&y.col).ok_or_else(type_err)?);
        let q: Vec<f64> = (0..len).map(|i| {
            let (p, q) = (at(&a, x.atom, i), at(&b, y.atom, i));
            if p.is_nan() || q.is_nan() { f64::NAN } else { f2i((p / q).floor()) as f64 }
        }).collect();
        if is_floaty(result) { column_f(result, q) } else { column_i(result, q.into_iter().map(|f| if f.is_nan() { i64::MIN } else { f as i64 }).collect()) }
    } else {
        let (a, b) = (ints(&x.col).ok_or_else(type_err)?, ints(&y.col).ok_or_else(type_err)?);
        column_i(result, (0..len).map(|i| long_div(at(&a, x.atom, i), at(&b, y.atom, i))).collect())
    };
    Ok(finish(column, atom))
}

/// Whether two floats are equal within q's comparison tolerance.
pub(crate) fn tolerant_eq(a: f64, b: f64) -> bool {
    if a.is_nan() || b.is_nan() {
        return a.is_nan() && b.is_nan();
    }
    if a == b {
        return true;
    }
    if a.is_infinite() || b.is_infinite() {
        return false;
    }
    if a.abs() < f64::MIN_POSITIVE && b.abs() < f64::MIN_POSITIVE {
        return true;
    }
    (a - b).abs() <= TOLERANCE * a.abs().max(b.abs())
}

/// Tolerant float order: nulls first, then by value.
pub(crate) fn float_order(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ if tolerant_eq(a, b) => Ordering::Equal,
        _ => a.partial_cmp(&b).expect("not NaN"),
    }
}

/// Order of floats without tolerance, for sorting.
pub(crate) fn float_order_exact(a: f64, b: f64) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        _ => a.partial_cmp(&b).expect("not NaN"),
    }
}

/// Apply the same conversions as `ints` and `floats` to two numeric or
/// temporal atoms. Narrow infinities keep their integer magnitude unless
/// a floating operand requires conversion.
pub(super) fn atom_order(a: &Value, b: &Value) -> std::cmp::Ordering {
    fn integer(v: &Value) -> Option<i64> {
        match v {
            Value::Timestamp(n) | Value::Timespan(n) => Some(*n),
            Value::Month(n)
            | Value::Date(n)
            | Value::Minute(n)
            | Value::Second(n)
            | Value::Time(n) => Some(if *n == i32::MIN {
                i64::MIN
            } else {
                i64::from(*n)
            }),
            _ => super::as_long(v),
        }
    }

    if is_floaty(-a.type_code()) || is_floaty(-b.type_code()) {
        float_order_exact(float_atom(a), float_atom(b))
    } else {
        integer(a).cmp(&integer(b))
    }
}

/// The items of two comparable operands in one representation.
pub(crate) enum Keys {
    Int(Vec<i64>, Vec<i64>),
    Float(Vec<f64>, Vec<f64>),
    Sym(Vec<crate::sym::Sym>, Vec<crate::sym::Sym>),
    Guid(Vec<[u8; 16]>, Vec<[u8; 16]>),
}

/// Convert two operands for comparison: numbers, chars and temporals
/// compare by value (temporals of different types in a common unit);
/// symbols with symbols; guids with guids.
pub(crate) fn comparable(x: &Simple, y: &Simple) -> Result<Keys, QError> {
    let (tx, ty) = (x.t(), y.t());
    match (&x.col, &y.col) {
        (Column::Symbols(a), Column::Symbols(b)) => return Ok(Keys::Sym(a.to_vec(), b.to_vec())),
        (Column::Guids(a), Column::Guids(b)) => return Ok(Keys::Guid(a.to_vec(), b.to_vec())),
        (Column::Symbols(_) | Column::Guids(_), _) | (_, Column::Symbols(_) | Column::Guids(_)) => return Err(type_err()),
        _ => {}
    }
    let numberish = |t: i16| is_num(t) || is_temporal(t) || t == 10;
    if !numberish(tx) || !numberish(ty) {
        return Err(type_err());
    }
    if is_temporal(tx) && is_temporal(ty) && tx != ty && (is_point(tx) == is_point(ty)) {
        if !(tx == 15 || ty == 15) || (tx == 12 || ty == 12 || is_span(tx)) {
            let (a, b) = (to_nanos(&x.col).ok_or_else(type_err)?, to_nanos(&y.col).ok_or_else(type_err)?);
            return Ok(Keys::Int(a, b));
        }
        // Datetime with date or month: compare in days.
        let days = |s: &Simple| -> Vec<f64> {
            match s.t() {
                13 => ints(&s.col).unwrap().into_iter().map(|m| if m == i64::MIN { f64::NAN } else { months_to_days(m) as f64 }).collect(),
                _ => floats(&s.col).unwrap(),
            }
        };
        return Ok(Keys::Float(days(x), days(y)));
    }
    if is_floaty(tx) || is_floaty(ty) {
        return Ok(Keys::Float(floats(&x.col).ok_or_else(type_err)?, floats(&y.col).ok_or_else(type_err)?));
    }
    Ok(Keys::Int(ints(&x.col).ok_or_else(type_err)?, ints(&y.col).ok_or_else(type_err)?))
}

fn relation(op: Builtin, o: std::cmp::Ordering) -> bool {
    use std::cmp::Ordering;
    match op {
        Builtin::Equal => o == Ordering::Equal,
        Builtin::NotEqual => o != Ordering::Equal,
        Builtin::Less => o == Ordering::Less,
        Builtin::Greater => o == Ordering::Greater,
        Builtin::LessEqual => o != Ordering::Greater,
        _ => o != Ordering::Less,
    }
}

pub(super) fn scalar_compare(op: Builtin, x: &Value, y: &Value) -> Option<Value> {
    let order = match (x, y) {
        (Value::Char(a), Value::Char(b)) => a.cmp(b),
        (Value::Symbol(a), Value::Symbol(b)) => a.cmp(b),
        (Value::Guid(a), Value::Guid(b)) => a.cmp(b),
        _ => {
            let (tx, ty) = (-x.type_code(), -y.type_code());
            // Different temporal units may require conversion by comparable.
            if !(is_num(tx) && is_num(ty) || tx == ty && is_temporal(tx)) {
                return None;
            }
            if is_floaty(tx) || is_floaty(ty) {
                float_order(float_atom(x), float_atom(y))
            } else {
                atom_order(x, y)
            }
        }
    };
    Some(Value::Bool(relation(op, order)))
}

fn compare_pred<T: Copy>(
    x: &Simple,
    y: &Simple,
    a: &[T],
    b: &[T],
    pred: impl Fn(T, T) -> bool,
) -> Result<Value, QError> {
    conform(x, y)?;
    let flags = match (x.atom, y.atom) {
        (true, true) => return Ok(Value::Bool(pred(a[0], b[0]))),
        (true, false) => {
            let p = a[0];
            b.iter().map(|&q| pred(p, q)).collect()
        }
        (false, true) => {
            let q = b[0];
            a.iter().map(|&p| pred(p, q)).collect()
        }
        (false, false) => a.iter().zip(b).map(|(&p, &q)| pred(p, q)).collect(),
    };
    Ok(Value::Vector(Column::Bools(flags)))
}

/// Hoist comparison operator outside the tight slice loop so LLVM vectorizes
/// integer, byte, temporal, and symbol-ID comparisons directly into SIMD.
fn compare_ord<T: Copy + Ord>(
    op: Builtin,
    x: &Simple,
    y: &Simple,
    a: &[T],
    b: &[T],
) -> Result<Value, QError> {
    match op {
        Builtin::Equal => compare_pred(x, y, a, b, |p, q| p == q),
        Builtin::NotEqual => compare_pred(x, y, a, b, |p, q| p != q),
        Builtin::Less => compare_pred(x, y, a, b, |p, q| p < q),
        Builtin::LessEqual => compare_pred(x, y, a, b, |p, q| p <= q),
        Builtin::Greater => compare_pred(x, y, a, b, |p, q| p > q),
        _ => compare_pred(x, y, a, b, |p, q| p >= q),
    }
}

fn compare_symbols(
    op: Builtin,
    x: &Simple,
    y: &Simple,
    a: &[crate::sym::Sym],
    b: &[crate::sym::Sym],
) -> Result<Value, QError> {
    match op {
        // Symbols are process-wide interned u32 IDs: equality never needs byte comparison.
        Builtin::Equal => compare_pred(x, y, a, b, |p, q| p.raw_id() == q.raw_id()),
        Builtin::NotEqual => compare_pred(x, y, a, b, |p, q| p.raw_id() != q.raw_id()),
        _ => compare_ord(op, x, y, a, b),
    }
}

fn compare_slices<T>(
    op: Builtin,
    x: &Simple,
    y: &Simple,
    a: &[T],
    b: &[T],
    order: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Result<Value, QError> {
    conform(x, y)?;
    let test = |p: &T, q: &T| relation(op, order(p, q));
    let flags = match (x.atom, y.atom) {
        (true, true) => return Ok(Value::Bool(test(&a[0], &b[0]))),
        (true, false) => b.iter().map(|q| test(&a[0], q)).collect(),
        (false, true) => a.iter().map(|p| test(p, &b[0])).collect(),
        (false, false) => a.iter().zip(b).map(|(p, q)| test(p, q)).collect(),
    };
    Ok(Value::Vector(Column::Bools(flags)))
}

#[inline(always)]
fn is_fast_f64(x: f64) -> bool {
    let mag = x.to_bits() & 0x7fff_ffff_ffff_ffff;
    mag == 0 || ((mag >> 52).wrapping_sub(0x040) <= (0x7df - 0x040))
}

/// Branchless SIMD-friendly tolerant float comparison for finite normal ranges,
/// falling back to exact `float_order` per 64-element block on NaN/Inf/extreme exponents.
fn compare_f64_pair_slice(op: Builtin, a: &[f64], b: &[f64], out: &mut [bool]) {
    let n = a.len();
    let mut i = 0;
    while i + 64 <= n {
        let ab = &a[i..i + 64];
        let bb = &b[i..i + 64];
        let ob = &mut out[i..i + 64];
        let mut fast = true;
        for k in 0..64 {
            fast &= is_fast_f64(ab[k]) & is_fast_f64(bb[k]);
        }
        if fast {
            match op {
                Builtin::Greater => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (p - q) > TOLERANCE * p.abs().max(q.abs());
                    }
                }
                Builtin::Less => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (q - p) > TOLERANCE * p.abs().max(q.abs());
                    }
                }
                Builtin::GreaterEqual => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (q - p) <= TOLERANCE * p.abs().max(q.abs());
                    }
                }
                Builtin::LessEqual => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (p - q) <= TOLERANCE * p.abs().max(q.abs());
                    }
                }
                Builtin::Equal => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (p - q).abs() <= TOLERANCE * p.abs().max(q.abs());
                    }
                }
                Builtin::NotEqual => {
                    for k in 0..64 {
                        let (p, q) = (ab[k], bb[k]);
                        ob[k] = (p - q).abs() > TOLERANCE * p.abs().max(q.abs());
                    }
                }
                _ => {
                    for k in 0..64 {
                        ob[k] = relation(op, float_order(ab[k], bb[k]));
                    }
                }
            }
        } else {
            for k in 0..64 {
                ob[k] = relation(op, float_order(ab[k], bb[k]));
            }
        }
        i += 64;
    }
    while i < n {
        out[i] = relation(op, float_order(a[i], b[i]));
        i += 1;
    }
}

fn compare_f64_scalar_slice(op: Builtin, a: &[f64], q: f64, out: &mut [bool]) {
    let n = a.len();
    if !is_fast_f64(q) {
        for i in 0..n {
            out[i] = relation(op, float_order(a[i], q));
        }
        return;
    }
    let qa = q.abs();
    let mut i = 0;
    while i + 64 <= n {
        let ab = &a[i..i + 64];
        let ob = &mut out[i..i + 64];
        let mut fast = true;
        for &x in ab {
            fast &= is_fast_f64(x);
        }
        if fast {
            match op {
                Builtin::Greater => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (p - q) > TOLERANCE * p.abs().max(qa);
                    }
                }
                Builtin::Less => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (q - p) > TOLERANCE * p.abs().max(qa);
                    }
                }
                Builtin::GreaterEqual => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (q - p) <= TOLERANCE * p.abs().max(qa);
                    }
                }
                Builtin::LessEqual => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (p - q) <= TOLERANCE * p.abs().max(qa);
                    }
                }
                Builtin::Equal => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (p - q).abs() <= TOLERANCE * p.abs().max(qa);
                    }
                }
                Builtin::NotEqual => {
                    for k in 0..64 {
                        let p = ab[k];
                        ob[k] = (p - q).abs() > TOLERANCE * p.abs().max(qa);
                    }
                }
                _ => {
                    for k in 0..64 {
                        ob[k] = relation(op, float_order(ab[k], q));
                    }
                }
            }
        } else {
            for k in 0..64 {
                ob[k] = relation(op, float_order(ab[k], q));
            }
        }
        i += 64;
    }
    while i < n {
        out[i] = relation(op, float_order(a[i], q));
        i += 1;
    }
}

fn flip_cmp(op: Builtin) -> Builtin {
    match op {
        Builtin::Less => Builtin::Greater,
        Builtin::Greater => Builtin::Less,
        Builtin::LessEqual => Builtin::GreaterEqual,
        Builtin::GreaterEqual => Builtin::LessEqual,
        other => other,
    }
}

fn compare_float_slices(
    op: Builtin,
    x: &Simple,
    y: &Simple,
    a: &[f64],
    b: &[f64],
) -> Result<Value, QError> {
    let (len, _) = conform(x, y)?;
    if x.atom && y.atom {
        return Ok(Value::Bool(relation(op, float_order(a[0], b[0]))));
    }
    let threads = crate::pool::query_threads(0);
    let mut out = vec![false; len];
    if threads > 1 && len >= 131_072 {
        struct MutBool(*mut bool);
        impl MutBool {
            #[inline]
            fn ptr(&self) -> *mut bool {
                self.0
            }
        }
        unsafe impl Send for MutBool {}
        unsafe impl Sync for MutBool {}

        let dst = MutBool(out.as_mut_ptr());
        let n_threads = threads.min(len / 65_536).max(1);
        // Align chunk boundaries to 128 bytes to eliminate boundary false sharing on `Vec<bool>`.
        let step = (len.div_ceil(n_threads) + 127) & !127;
        crate::pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(len);
            let end = (start + step).min(len);
            if start >= end {
                return;
            }
            // SAFETY: Workers touch strictly disjoint ranges within `out[0..len]`.
            let slice = unsafe { std::slice::from_raw_parts_mut(dst.ptr().add(start), end - start) };
            match (x.atom, y.atom) {
                (false, false) => compare_f64_pair_slice(op, &a[start..end], &b[start..end], slice),
                (false, true) => compare_f64_scalar_slice(op, &a[start..end], b[0], slice),
                (true, false) => compare_f64_scalar_slice(flip_cmp(op), &b[start..end], a[0], slice),
                (true, true) => unreachable!(),
            }
        });
    } else {
        match (x.atom, y.atom) {
            (false, false) => compare_f64_pair_slice(op, a, b, &mut out),
            (false, true) => compare_f64_scalar_slice(op, a, b[0], &mut out),
            (true, false) => compare_f64_scalar_slice(flip_cmp(op), b, a[0], &mut out),
            (true, true) => unreachable!(),
        }
    }
    Ok(Value::Vector(Column::Bools(out.into())))
}

/// `= <> < > <= >=` on atoms and vectors.
pub(crate) fn compare(op: Builtin, x: &Simple, y: &Simple) -> Result<Value, QError> {
    use Column as C;
    /*
     * Equal tags share units, and widening preserves the order of every
     * integer value, including the minimum null. Compare those slices in place.
     */
    match (&x.col, &y.col) {
        (C::Bools(a), C::Bools(b)) => compare_ord(op, x, y, a, b),
        (C::Bytes(a), C::Bytes(b)) | (C::Chars(a), C::Chars(b)) => {
            compare_ord(op, x, y, a, b)
        }
        (C::Guids(a), C::Guids(b)) => compare_ord(op, x, y, a, b),
        (C::Symbols(a), C::Symbols(b)) => compare_symbols(op, x, y, a, b),
        (C::Shorts(a), C::Shorts(b)) => compare_ord(op, x, y, a, b),
        (C::Ints(a), C::Ints(b))
        | (C::Months(a), C::Months(b))
        | (C::Dates(a), C::Dates(b))
        | (C::Minutes(a), C::Minutes(b))
        | (C::Seconds(a), C::Seconds(b))
        | (C::Times(a), C::Times(b)) => compare_ord(op, x, y, a, b),
        (C::Longs(a), C::Longs(b))
        | (C::Timestamps(a), C::Timestamps(b))
        | (C::Timespans(a), C::Timespans(b)) => compare_ord(op, x, y, a, b),
        (C::Reals(a), C::Reals(b)) => compare_slices(op, x, y, a, b, |&p, &q| {
            float_order(f64::from(p), f64::from(q))
        }),
        (C::Floats(a), C::Floats(b)) | (C::Datetimes(a), C::Datetimes(b)) => {
            compare_float_slices(op, x, y, a, b)
        }
        _ => match &comparable(x, y)? {
            Keys::Int(a, b) => compare_ord(op, x, y, a, b),
            Keys::Float(a, b) => compare_float_slices(op, x, y, a, b),
            Keys::Sym(a, b) => compare_symbols(op, x, y, a, b),
            Keys::Guid(a, b) => compare_ord(op, x, y, a, b),
        },
    }
}

/// The wider of two types for `& | ^`: boolean, byte, short, int, long,
/// real, float.
fn wider(tx: i16, ty: i16) -> i16 {
    let order = |t: i16| match t { 1 => 0, 4 => 1, 5 => 2, 6 => 3, 7 => 4, 8 => 5, 9 => 6, _ => 7 };
    if order(tx) >= order(ty) { tx } else { ty }
}

/// `&` and `|`: the lesser or greater item. Nulls are the least.
pub(crate) fn min_max(op: Builtin, x: &Simple, y: &Simple) -> Result<Value, QError> {
    let (tx, ty) = (x.t(), y.t());
    let result = if tx == ty {
        tx
    } else if is_num(tx) && is_num(ty) {
        wider(tx, ty)
    } else if (is_num(tx) || is_temporal(tx)) && (is_num(ty) || is_temporal(ty)) {
        if is_temporal(tx) { tx } else { ty }
    } else {
        return Err(type_err());
    };
    if matches!(result, 2 | 11) || !(is_num(result) || is_temporal(result) || result == 10) {
        return Err(type_err());
    }
    let (len, atom) = conform(x, y)?;
    let less = op == Builtin::And;
    let column = if is_floaty(tx) || is_floaty(ty) {
        let (a, b) = (floats(&x.col).ok_or_else(type_err)?, floats(&y.col).ok_or_else(type_err)?);
        let v = (0..len).map(|i| {
            let (p, q) = (at(&a, x.atom, i), at(&b, y.atom, i));
            let first = float_order_exact(p, q) != std::cmp::Ordering::Greater;
            if first == less { p } else { q }
        }).collect();
        column_f(result, v)
    } else {
        let (a, b) = (ints(&x.col).ok_or_else(type_err)?, ints(&y.col).ok_or_else(type_err)?);
        column_i(result, (0..len).map(|i| {
            let (p, q) = (at(&a, x.atom, i), at(&b, y.atom, i));
            if less { p.min(q) } else { p.max(q) }
        }).collect())
    };
    Ok(finish(column, atom))
}

/// `x^y`: `y` with its nulls replaced by `x`.
pub(crate) fn fill(x: &Simple, y: &Simple) -> Result<Value, QError> {
    let (tx, ty) = (x.t(), y.t());
    let result = if tx == ty {
        ty
    } else if is_num(tx) && is_num(ty) {
        if x.atom && !y.atom && !is_floaty(tx) { ty } else { wider(tx, ty) }
    } else if (is_num(tx) || is_temporal(tx)) && (is_num(ty) || is_temporal(ty)) {
        ty
    } else {
        return Err(type_err());
    };
    let (len, atom) = conform(x, y)?;
    let column = match (&x.col, &y.col) {
        (Column::Symbols(a), Column::Symbols(b)) => {
            Column::Symbols((0..len).map(|i| { let q = at(b, y.atom, i); if q.is_null() { at(a, x.atom, i) } else { q } }).collect())
        }
        (Column::Guids(a), Column::Guids(b)) => {
            Column::Guids((0..len).map(|i| { let q = at(b, y.atom, i); if q == [0; 16] { at(a, x.atom, i) } else { q } }).collect())
        }
        (Column::Chars(a), Column::Chars(b)) => {
            Column::Chars((0..len).map(|i| { let q = at(b, y.atom, i); if q == b' ' { at(a, x.atom, i) } else { q } }).collect())
        }
        _ if is_floaty(result) || is_floaty(ty) => {
            let (a, b) = (floats(&x.col).ok_or_else(type_err)?, floats(&y.col).ok_or_else(type_err)?);
            column_f(result, (0..len).map(|i| { let q = at(&b, y.atom, i); if q.is_nan() { at(&a, x.atom, i) } else { q } }).collect())
        }
        _ => {
            let (a, b) = (ints(&x.col).ok_or_else(type_err)?, ints(&y.col).ok_or_else(type_err)?);
            column_i(result, (0..len).map(|i| { let q = at(&b, y.atom, i); if q == i64::MIN { at(&a, x.atom, i) } else { q } }).collect())
        }
    };
    Ok(finish(column, atom))
}

/// Unary arithmetic and math on one atom or vector.
pub(crate) fn unary(op: Builtin, x: &Simple) -> Result<Value, QError> {
    let t = x.t();
    let column = match op {
        Builtin::Neg | Builtin::Abs => {
            if !(is_num(t) || is_temporal(t) || t == 10) {
                return Err(type_err());
            }
            let result = match t { 1 | 4 | 10 => 6, t => t };
            if is_floaty(t) {
                let v = floats(&x.col).unwrap();
                column_f(result, v.into_iter().map(|f| if op == Builtin::Neg { -f } else { f.abs() }).collect())
            } else {
                let v = ints(&x.col).unwrap();
                column_i(result, v.into_iter().map(|n| match n {
                    i64::MIN => n,
                    n if op == Builtin::Neg => n.wrapping_neg(),
                    n => n.wrapping_abs(),
                }).collect())
            }
        }
        Builtin::Signum => {
            if !(is_num(t) || is_temporal(t) || t == 10) {
                return Err(type_err());
            }
            let signs: Vec<i64> = if is_floaty(t) {
                floats(&x.col).unwrap().into_iter().map(|f| if f.is_nan() || f < 0.0 { -1 } else { i64::from(f > 0.0) }).collect()
            } else {
                ints(&x.col).unwrap().into_iter().map(|n| n.signum()).collect()
            };
            column_i(6, signs)
        }
        Builtin::Reciprocal | Builtin::Sqrt | Builtin::Exp | Builtin::Log | Builtin::Sin | Builtin::Cos | Builtin::Tan
        | Builtin::Asin | Builtin::Acos | Builtin::Atan => {
            if !(is_num(t) || is_temporal(t) || (t == 10 && op == Builtin::Reciprocal)) {
                return Err(type_err());
            }
            let f: fn(f64) -> f64 = match op {
                Builtin::Reciprocal => |x| 1.0 / x,
                Builtin::Sqrt => f64::sqrt,
                Builtin::Exp => |x| { let e = x.exp(); if e != 0.0 && e.abs() < f64::MIN_POSITIVE { 0.0 } else { e } },
                Builtin::Log => f64::ln,
                Builtin::Sin => f64::sin,
                Builtin::Cos => f64::cos,
                Builtin::Tan => f64::tan,
                Builtin::Asin => f64::asin,
                Builtin::Acos => f64::acos,
                _ => f64::atan,
            };
            column_f(9, floats(&x.col).ok_or_else(type_err)?.into_iter().map(f).collect())
        }
        Builtin::Floor | Builtin::Ceiling => match &x.col {
            Column::Chars(v) if op == Builtin::Floor => Column::Chars(v.iter().map(u8::to_ascii_lowercase).collect()),
            Column::Symbols(v) if op == Builtin::Floor => {
                Column::Symbols(v.iter().map(|s| crate::sym::Sym::from_bytes(&s.as_bytes().to_ascii_lowercase())).collect())
            }
            Column::Chars(_) => {
                // ceiling is neg floor neg: chars become ints.
                column_i(6, ints(&x.col).unwrap())
            }
            Column::Floats(_) | Column::Reals(_) => {
                let v = floats(&x.col).unwrap();
                column_i(7, v.into_iter().map(|f| {
                    if f.is_nan() { return i64::MIN; }
                    if op == Builtin::Floor { f2i(f.floor()) } else {
                        let n = f2i((-f).floor());
                        if n == i64::MIN { n } else { n.wrapping_neg() }
                    }
                }).collect())
            }
            Column::Shorts(_) | Column::Ints(_) | Column::Longs(_) => x.col.clone(),
            Column::Datetimes(_) => return Err(QError::with_text(crate::error::ErrorKind::Type, "use \"d\"$")),
            _ => return Err(type_err()),
        },
        Builtin::Not => {
            let v: Vec<bool> = match &x.col {
                Column::Symbols(_) => return Err(nyi()),
                Column::Guids(v) => v.iter().map(|g| *g == [0; 16]).collect(),
                c if is_floaty(t) => floats(c).unwrap().into_iter().map(|f| f == 0.0).collect(),
                c => ints(c).ok_or_else(type_err)?.into_iter().map(|n| n == 0).collect(),
            };
            Column::Bools(v.into())
        }
        _ => return Err(nyi()),
    };
    Ok(finish(column, x.atom))
}

/// `x xexp y`: `x` to the power `y`. Non-finite operands give null.
pub(crate) fn xexp(x: &Simple, y: &Simple) -> Result<Value, QError> {
    binary_float(x, y, |a, b| if !a.is_finite() || !b.is_finite() { f64::NAN } else { a.powf(b) })
}

/// `x xlog y`: the base-`x` logarithm of `y`.
pub(crate) fn xlog(x: &Simple, y: &Simple) -> Result<Value, QError> {
    binary_float(x, y, |a, b| b.ln() / a.ln())
}

fn binary_float(x: &Simple, y: &Simple, f: impl Fn(f64, f64) -> f64) -> Result<Value, QError> {
    if !(is_num(x.t()) || is_temporal(x.t())) || !(is_num(y.t()) || is_temporal(y.t())) {
        return Err(type_err());
    }
    let (len, atom) = conform(x, y)?;
    let (a, b) = (floats(&x.col).unwrap(), floats(&y.col).unwrap());
    Ok(finish(column_f(9, (0..len).map(|i| f(at(&a, x.atom, i), at(&b, y.atom, i))).collect()), atom))
}

/// `til n`.
pub(crate) fn til(x: &Value) -> Result<Value, QError> {
    if matches!(x, Value::Symbol(_)) {
        return Ok(Value::List(Vec::new().into()));
    }
    let n = super::as_long(x).ok_or_else(type_err)?;
    if n < 0 {
        return Err(domain());
    }
    if n >= 1 << 40 {
        return Err(super::limit());
    }
    let len = usize::try_from(n).map_err(|_| super::wsfull())?;
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| super::wsfull())?;
    out.extend(0..n);
    Ok(Value::Vector(Column::Longs(out.into())))
}

/// `x xbar y` with a float operand: `x` times the tolerant floor of `y%x`,
/// so `0.1 xbar 0.3` is `0.3` and not `0.2`.
pub(crate) fn xbar_float(x: &Simple, y: &Simple) -> Result<Value, QError> {
    if !is_num(x.t()) || !(is_num(y.t()) || is_temporal(y.t())) {
        return Err(type_err());
    }
    binary_float(x, y, |a, b| {
        let r = b / a;
        let n = r.round();
        let q = if tolerant_eq(r, n) { n } else { r.floor() };
        a * q
    })
}

#[test]
fn numeric_atoms_match_singleton_columns_bit_for_bit() {
    let ints = [
        i64::MIN,
        i64::MIN + 1,
        i32::MIN as i64,
        -32769,
        -1,
        0,
        1,
        255,
        256,
        32767,
        32768,
        i32::MAX as i64 + 1,
        i64::MAX,
    ];
    let floats = [
        f64::from_bits(0xfff8_0000_1234_5678),
        f64::NEG_INFINITY,
        -2.5,
        -0.0,
        0.0,
        1.5,
        f64::from_bits(1),
        f64::MAX,
        f64::INFINITY,
    ];
    let mut rng = fastrand::Rng::with_seed(0x1a71);
    for t in 0..=20 {
        for n in ints.into_iter().chain((0..256).map(|_| rng.i64(..))) {
            let want = column_i(t, vec![n]).item(0);
            assert!(atom_i(t, n).identical(&want), "{t} {n}");
        }
        for f in floats
            .into_iter()
            .chain((0..256).map(|_| f64::from_bits(rng.u64(..))))
        {
            let want = column_f(t, vec![f]).item(0);
            assert!(atom_f(t, f).identical(&want), "{t} {f:?}");
        }
    }
}

#[test]
fn fused_mod_keeps_intermediate_nulls_and_negative_floor() {
    let values = [i64::MIN, i64::MIN + 1, -3, -1, 0, 1, 2, i64::MAX];
    let x = Value::Vector(Column::Longs(values.to_vec().into()));
    for q in values {
        let y = Value::Long(q);
        let d = super::dyad(Builtin::Div, &x, &y).unwrap();
        let p = super::dyad(Builtin::Multiply, &y, &d).unwrap();
        assert_eq!(super::dyad(Builtin::Mod, &x, &y), super::dyad(Builtin::Subtract, &x, &p));
    }
}
