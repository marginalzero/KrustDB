//! Array kernels for q's primitives: the semantics the evaluator, queries
//! and joins share. Functions here are pure; primitives that apply user
//! functions or touch the database live in the evaluator.
pub(crate) mod agg;
pub(crate) mod cast;
pub(crate) mod index;
pub(crate) mod joins;
pub(crate) mod json;
pub(crate) mod linalg;
pub(crate) mod list;
pub(crate) mod markup;
pub(crate) mod mask;
pub(crate) mod num;
pub(crate) mod order;
pub(crate) mod reduce;
pub(crate) mod tables;
pub(crate) mod text;
pub(crate) mod q_helpers;

use crate::{
    Column, Table,
    error::{ErrorKind, QError},
    items::Attr,
    sym::Sym,
    value::{Builtin, Dict, Value},
};
use std::sync::Arc;

pub(crate) fn type_err() -> QError {
    QError::new(ErrorKind::Type)
}

pub(crate) fn length() -> QError {
    QError::new(ErrorKind::Length)
}

pub(crate) fn domain() -> QError {
    QError::new(ErrorKind::Domain)
}

pub(crate) fn nyi() -> QError {
    QError::new(ErrorKind::Nyi)
}

pub(crate) fn rank_err() -> QError {
    QError::new(ErrorKind::Rank)
}

pub(crate) fn limit() -> QError {
    QError::new(ErrorKind::Limit)
}

fn wsfull() -> QError {
    QError::with_text(ErrorKind::Limit, "wsfull")
}

/// An atom or a vector as a column, with enumerations resolved to the
/// symbols they stand for.
pub(crate) struct Simple {
    pub col: Column,
    pub atom: bool,
}

impl Simple {
    pub fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Vector(column) => Some(Self { col: column.resolved(), atom: false }),
            atom => Column::singleton(atom).map(|c| Self { col: c.resolved(), atom: true }),
        }
    }

    pub fn t(&self) -> i16 {
        self.col.type_code()
    }

    pub fn len(&self) -> usize {
        self.col.len()
    }
}

pub(crate) fn simple(value: &Value) -> Result<Simple, QError> {
    Simple::of(value).ok_or_else(type_err)
}

pub(crate) fn dict(keys: Value, values: Value) -> Result<Value, QError> {
    Dict::new(keys, values).map(|d| Value::Dict(Arc::new(d))).map_err(QError::from_text)
}

pub(crate) fn symbols(names: impl IntoIterator<Item = Sym>) -> Value {
    Value::Vector(Column::Symbols(names.into_iter().collect()))
}

/// Build a table from named columns. Each value must be a vector of the
/// table's height.
pub(crate) fn table(columns: Vec<(String, Value)>) -> Result<Value, QError> {
    let columns = columns.into_iter().map(|(name, value)| match value {
        Value::Vector(c) => Ok((name, c)),
        Value::List(items) => Ok((name, Column::Mixed(items))),
        Value::Table(t) => Ok((name, Column::NestedTable(t))),
        _ => Err(type_err()),
    }).collect::<Result<Vec<_>, _>>()?;
    Table::new(columns).map(|t| Value::Table(Arc::new(t))).map_err(|e| match e {
        crate::TableError::Length => length(),
        crate::TableError::DuplicateColumn(_) => nyi(),
        _ => type_err(),
    })
}

/// The column names of a table as a symbol vector.
pub(crate) fn names_of(t: &Table) -> Value {
    symbols(t.columns().iter().map(|(n, _)| Sym::from_name_key(n)))
}

/// The items of a list-like value: vector atoms, list items, table rows,
/// dictionary values. `None` for an atom.
pub(crate) fn items(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::Vector(c) => Some((0..c.len()).map(|i| c.item(i)).collect()),
        Value::List(items) => Some(items.clone().to_vec()),
        Value::Table(t) => Some((0..t.row_count()).map(|i| Value::row(t, Some(i))).collect()),
        Value::Dict(d) => items(d.values()),
        _ => None,
    }
}

/// Whether a value is an atom of a simple type.
pub(crate) fn is_atom(value: &Value) -> bool {
    value.is_atom()
}

/// A long atom or the integral value of a boolean, byte, short or int.
pub(crate) fn as_long(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Byte(n) => Some(i64::from(*n)),
        Value::Short(n) => Some(if *n == i16::MIN { i64::MIN } else { i64::from(*n) }),
        Value::Int(n) => Some(if *n == i32::MIN { i64::MIN } else { i64::from(*n) }),
        Value::Long(n) => Some(*n),
        _ => None,
    }
}

/// Integral items of an atom or vector as longs.
pub(crate) fn as_longs(value: &Value) -> Option<Vec<i64>> {
    match value {
        Value::Vector(c @ (Column::Bools(_) | Column::Bytes(_) | Column::Shorts(_) | Column::Ints(_) | Column::Longs(_))) => num::ints(c),
        atom => as_long(atom).map(|n| vec![n]),
    }
}

/// The null of an atom's type, or the empty list of a list's type: what
/// q fills shifted positions with.
pub(crate) fn prototype(value: &Value) -> Value {
    match value {
        Value::Vector(c) => Value::Vector(Column::repeat(&c.null_item(), 0).expect("an atom")),
        Value::List(_) => Value::List(Vec::new().into()),
        atom => match Column::singleton(atom) {
            Some(c) => c.null_item(),
            None => Value::Unit,
        },
    }
}

/// The atom `n` (0 or 1) in the type of `like`, for seeding `-':` and
/// `%':`. A list gets the atom.
pub(crate) fn zero_like(like: &Value, n: i64) -> Value {
    num::atom_i(-like.type_code(), n)
}

/// Whether an atom is the null of its type. Booleans are never null.
pub(crate) fn atom_is_null(value: &Value) -> bool {
    match value {
        Value::Unit | Value::Hole => true,
        Value::Bool(_) | Value::Byte(_) => false,
        Value::Guid(g) => *g == [0; 16],
        Value::Short(n) => *n == i16::MIN,
        Value::Int(n) | Value::Month(n) | Value::Date(n) | Value::Minute(n) | Value::Second(n) | Value::Time(n) => *n == i32::MIN,
        Value::Long(n) | Value::Timestamp(n) | Value::Timespan(n) => *n == i64::MIN,
        Value::Real(f) => f.is_nan(),
        Value::Float(f) | Value::Datetime(f) => f.is_nan(),
        Value::Char(c) => *c == b' ',
        Value::Symbol(s) => s.is_null(),
        Value::Enum(domain, i) => atom_is_null(&domain.resolve_value(*i)),
        _ => false,
    }
}

/// `x~y`: same type, shape and items. Attributes are ignored and floats
/// compare within tolerance.
pub(crate) fn matches(x: &Value, y: &Value) -> bool {
    match (x, y) {
        (Value::Vector(a), Value::Vector(b)) => columns_match(a, b),
        (Value::List(a), Value::List(b)) => a.len() == b.len() && a.iter().zip(b).all(|(p, q)| matches(p, q)),
        (Value::Dict(a), Value::Dict(b)) => matches(a.keys(), b.keys()) && matches(a.values(), b.values()),
        (Value::Table(a), Value::Table(b)) => {
            a.columns().len() == b.columns().len()
                && a.columns().iter().zip(b.columns()).all(|((n, c), (m, d))| n == m && columns_match(c, d))
        }
        (Value::Float(a), Value::Float(b)) | (Value::Datetime(a), Value::Datetime(b)) => num::tolerant_eq(*a, *b),
        (Value::Real(a), Value::Real(b)) => num::tolerant_eq(f64::from(*a), f64::from(*b)),
        (Value::Lambda(a), Value::Lambda(b)) => a.source() == b.source() && a.namespace == b.namespace,
        (Value::Projection(a), Value::Projection(b)) => {
            matches(&a.function, &b.function)
                && a.args.len() == b.args.len()
                && a.args.iter().zip(&b.args).all(|(p, q)| match (p, q) {
                    (Some(p), Some(q)) => matches(p, q),
                    (None, None) => true,
                    _ => false,
                })
        }
        (Value::Composition(a), Value::Composition(b)) => a.len() == b.len() && a.iter().zip(b.iter()).all(|(p, q)| matches(p, q)),
        (Value::Derived(a, f), Value::Derived(b, g)) => a == b && matches(f, g),
        _ => x == y,
    }
}

fn columns_match(a: &Column, b: &Column) -> bool {
    match (a, b) {
        (Column::Floats(p), Column::Floats(q)) | (Column::Datetimes(p), Column::Datetimes(q)) => {
            p.len() == q.len()
                && p.iter()
                    .zip(q.iter())
                    .all(|(&x, &y)| num::tolerant_eq(x, y))
        }
        (Column::Reals(p), Column::Reals(q)) => {
            p.len() == q.len()
                && p.iter()
                    .zip(q.iter())
                    .all(|(&x, &y)| num::tolerant_eq(f64::from(x), f64::from(y)))
        }
        _ => a.same_contents(b),
    }
}

/// How the items of two dictionaries combine when a key is on one side.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Merge {
    /// Keep the item; `-` negates an item found only on the right.
    Keep(Builtin),
    /// Compare with the null of the item's type.
    Compare(Builtin),
}

type Kernel<'a> = &'a dyn Fn(&Simple, &Simple) -> Result<Value, QError>;

/// Apply an atomic binary kernel with q's shape rules: atoms extend over
/// lists, lists pair item by item, dictionaries align by key, tables by
/// column name and keyed tables by key row.
pub(crate) fn atomic2(x: &Value, y: &Value, merge: Merge, f: Kernel) -> Result<Value, QError> {
    match (x, y) {
        (Value::Lambda(_), Value::Lambda(_)) if matches!(merge, Merge::Compare(Builtin::Equal | Builtin::NotEqual)) => {
            Ok(Value::Bool(matches(x, y) == (merge == Merge::Compare(Builtin::Equal))))
        }
        (Value::Dict(a), Value::Dict(b)) if a.is_keyed_table() && b.is_keyed_table() => keyed_merge(a, b, merge, f),
        (Value::Dict(a), Value::Dict(_)) if a.is_keyed_table() => Err(type_err()),
        (Value::Dict(_), Value::Dict(b)) if b.is_keyed_table() => Err(type_err()),
        (Value::Dict(a), _) if a.is_keyed_table() => dict(a.keys().clone(), atomic2(a.values(), y, merge, f)?),
        (_, Value::Dict(b)) if b.is_keyed_table() => dict(b.keys().clone(), atomic2(x, b.values(), merge, f)?),
        (Value::Dict(a), Value::Dict(b)) => dict_merge(a, b, merge, f),
        (Value::Dict(_), Value::Table(_)) | (Value::Table(_), Value::Dict(_)) => Err(nyi()),
        (Value::Dict(a), _) => dict(a.keys().clone(), atomic2(a.values(), y, merge, f)?),
        (_, Value::Dict(b)) => dict(b.keys().clone(), atomic2(x, b.values(), merge, f)?),
        (Value::Table(a), Value::Table(b)) => table_merge(a, b, merge, f),
        (Value::Table(a), other) if is_atom(other) => {
            let columns = a.columns().iter()
                .map(|(n, c)| Ok((n.clone(), atomic2(&Value::column(c.clone()), other, merge, f)?)))
                .collect::<Result<Vec<_>, QError>>()?;
            table(columns)
        }
        (other, Value::Table(b)) if is_atom(other) => {
            let columns = b.columns().iter()
                .map(|(n, c)| Ok((n.clone(), atomic2(other, &Value::column(c.clone()), merge, f)?)))
                .collect::<Result<Vec<_>, QError>>()?;
            table(columns)
        }
        (Value::Table(_), _) | (_, Value::Table(_)) => Err(nyi()),
        (Value::List(a), _) => {
            let results = match y {
                Value::List(_) | Value::Vector(_) => {
                    let b = items(y).expect("a list");
                    if a.len() != b.len() {
                        return Err(length());
                    }
                    a.iter().zip(&b).map(|(p, q)| atomic2(p, q, merge, f)).collect::<Result<Vec<_>, _>>()?
                }
                _ => a.iter().map(|p| atomic2(p, y, merge, f)).collect::<Result<Vec<_>, _>>()?,
            };
            Ok(Value::from_items(results))
        }
        (_, Value::List(b)) => {
            let results = match x {
                Value::Vector(_) => {
                    let a = items(x).expect("a list");
                    if a.len() != b.len() {
                        return Err(length());
                    }
                    a.iter().zip(b).map(|(p, q)| atomic2(p, q, merge, f)).collect::<Result<Vec<_>, _>>()?
                }
                _ => b.iter().map(|q| atomic2(x, q, merge, f)).collect::<Result<Vec<_>, _>>()?,
            };
            Ok(Value::from_items(results))
        }
        _ => f(&simple(x)?, &simple(y)?),
    }
}

fn negate(value: &Value) -> Result<Value, QError> {
    atomic1(value, &|s| num::unary(Builtin::Neg, s))
}

fn one_sided(value: &Value, left: bool, merge: Merge, f: Kernel) -> Result<Value, QError> {
    match merge {
        Merge::Keep(Builtin::Subtract) if !left => negate(value),
        Merge::Keep(_) => Ok(value.clone()),
        Merge::Compare(_) => {
            let null = prototype(value);
            if left { atomic2(value, &null, merge, f) } else { atomic2(&null, value, merge, f) }
        }
    }
}

/// Position of `key` among the items of `keys`, by match.
pub(crate) fn position(keys: &[Value], key: &Value) -> Option<usize> {
    keys.iter().position(|k| matches(k, key))
}

fn dict_merge(a: &Dict, b: &Dict, merge: Merge, f: Kernel) -> Result<Value, QError> {
    if matches(a.keys(), b.keys()) {
        return dict(a.keys().clone(), atomic2(a.values(), b.values(), merge, f)?);
    }
    let (ak, av) = (items(a.keys()).ok_or_else(type_err)?, items(a.values()).ok_or_else(type_err)?);
    let (bk, bv) = (items(b.keys()).ok_or_else(type_err)?, items(b.values()).ok_or_else(type_err)?);
    let left = order::DictIndex::new(a.keys(), b.keys());
    let duplicates = match &left {
        Some(index) => index.distinct() != ak.len(),
        None => (1..ak.len()).any(|i| position(&ak[..i], &ak[i]).is_some()),
    };
    if duplicates {
        return Err(type_err());
    }
    let mut keys = Vec::with_capacity(ak.len() + bk.len());
    let mut values = Vec::with_capacity(ak.len() + bk.len());
    let right = order::DictIndex::new(b.keys(), a.keys());
    for (i, (k, v)) in ak.iter().zip(&av).enumerate() {
        keys.push(k.clone());
        let hit = right.as_ref().map_or_else(|| position(&bk, k), |idx| idx.probe(i));
        values.push(match hit {
            Some(j) => atomic2(v, &bv[j], merge, f)?,
            None => one_sided(v, true, merge, f)?,
        });
    }
    for (i, (k, v)) in bk.iter().zip(&bv).enumerate() {
        if left.as_ref().map_or_else(|| position(&ak, k), |idx| idx.probe(i)).is_none() {
            keys.push(k.clone());
            values.push(one_sided(v, false, merge, f)?);
        }
    }
    dict(join_keys(a.keys(), keys), Value::from_items(values))
}

/// Rebuild a key list in the type of the original keys where possible.
fn join_keys(_original: &Value, keys: Vec<Value>) -> Value {
    Value::from_items(keys)
}

fn table_merge(a: &Table, b: &Table, merge: Merge, f: Kernel) -> Result<Value, QError> {
    if a.row_count() != b.row_count() {
        return Err(length());
    }
    let mut columns = Vec::new();
    for (name, column) in a.columns() {
        let x = Value::column(column.clone());
        let value = match b.columns().iter().find(|(n, _)| n == name) {
            Some((_, other)) => atomic2(&x, &Value::column(other.clone()), merge, f)?,
            None => one_sided(&x, true, merge, f)?,
        };
        columns.push((name.clone(), value));
    }
    for (name, column) in b.columns() {
        if !a.columns().iter().any(|(n, _)| n == name) {
            columns.push((name.clone(), one_sided(&Value::column(column.clone()), false, merge, f)?));
        }
    }
    table(columns)
}

/// Rows of a table as lists of their items, for comparing keys.
pub(crate) fn row_items(t: &Table) -> Vec<Value> {
    (0..t.row_count()).map(|r| Value::from_items(t.row(Some(r)))).collect()
}

/// Build a table from row dictionaries that share column names.
pub(crate) fn table_from_rows(names: &[String], rows: &[Value]) -> Result<Value, QError> {
    let mut columns: Vec<Vec<Value>> = vec![Vec::with_capacity(rows.len()); names.len()];
    for row in rows {
        let Value::Dict(d) = row else { return Err(type_err()) };
        let values = items(d.values()).ok_or_else(type_err)?;
        if values.len() != names.len() {
            return Err(length());
        }
        for (column, value) in columns.iter_mut().zip(values) {
            column.push(value);
        }
    }
    table(names.iter().cloned().zip(columns.into_iter().map(Value::from_items)).collect())
}

fn keyed_merge(a: &Dict, b: &Dict, merge: Merge, f: Kernel) -> Result<Value, QError> {
    let (Value::Table(ak), Value::Table(av)) = (a.keys(), a.values()) else { unreachable!() };
    let (Value::Table(bk), Value::Table(bv)) = (b.keys(), b.values()) else { unreachable!() };
    let left_hits = order::table_positions(bk, ak)?;
    let right_hits = order::table_positions(ak, bk)?;
    let mut names: Vec<String> = av.columns().iter().map(|(n, _)| n.clone()).collect();
    for (n, _) in bv.columns() {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    let mut key_rows = Vec::new();
    let mut value_rows = Vec::new();
    for (i, hit) in left_hits.into_iter().enumerate() {
        key_rows.push(Value::row(ak, Some(i)));
        let row = Value::row(av, Some(i));
        value_rows.push(match hit {
            Some(j) => atomic2(&row, &Value::row(bv, Some(j)), merge, f)?,
            None => one_sided(&row, true, merge, f)?,
        });
    }
    for (j, hit) in right_hits.into_iter().enumerate() {
        if hit.is_none() {
            key_rows.push(Value::row(bk, Some(j)));
            value_rows.push(one_sided(&Value::row(bv, Some(j)), false, merge, f)?);
        }
    }
    let key_names: Vec<String> = ak.columns().iter().map(|(n, _)| n.clone()).collect();
    let nulls: Vec<Value> = names.iter().map(|n| {
        av.column(n).or_else(|_| bv.column(n)).expect("present").null_item()
    }).collect();
    let mut val_cols: Vec<Vec<Value>> = vec![Vec::with_capacity(value_rows.len()); names.len()];
    for row in &value_rows {
        let Value::Dict(d) = row else { return Err(type_err()) };
        let Value::Vector(Column::Symbols(rkeys)) = d.keys() else { return Err(type_err()) };
        let rvals = items(d.values()).ok_or_else(type_err)?;
        for (c_idx, name) in names.iter().enumerate() {
            let cell = rkeys.iter().position(|k| k.name_key().as_ref() == name.as_str())
                .map_or_else(|| nulls[c_idx].clone(), |p| rvals[p].clone());
            val_cols[c_idx].push(cell);
        }
    }
    let vals_table = table(names.into_iter().zip(val_cols.into_iter().map(Value::from_items)).collect())?;
    dict(table_from_rows(&key_names, &key_rows)?, vals_table)
}

/// Apply a unary atomic kernel through lists, dictionaries and tables.
pub(crate) fn atomic1(x: &Value, f: &dyn Fn(&Simple) -> Result<Value, QError>) -> Result<Value, QError> {
    match x {
        Value::List(items) => Ok(Value::from_items(items.iter().map(|i| atomic1(i, f)).collect::<Result<_, _>>()?)),
        Value::Dict(d) => dict(d.keys().clone(), atomic1(d.values(), f)?),
        Value::Table(t) => {
            let columns = t.columns().iter()
                .map(|(n, c)| Ok((n.clone(), atomic1(&Value::column(c.clone()), f)?)))
                .collect::<Result<Vec<_>, QError>>()?;
            table(columns)
        }
        _ => f(&simple(x)?),
    }
}

/// Unary primitives with no access to the database.
pub(crate) fn monad(op: Builtin, x: &Value) -> Result<Value, QError> {
    use Builtin as B;
    match op {
        B::Neg | B::Abs | B::Signum | B::Reciprocal | B::Sqrt | B::Exp | B::Log | B::Sin | B::Cos | B::Tan | B::Asin
        | B::Acos | B::Atan | B::Floor | B::Ceiling | B::Not => atomic1(x, &|s| num::unary(op, s)),
        B::Til => num::til(x),
        B::Null => null(x),
        B::Type => Ok(Value::Short(x.type_code())),
        B::Count => Ok(Value::Long(x.count() as i64)),
        B::Enlist | B::EnlistMono => Ok(list::enlist(vec![x.clone()])),
        B::Flip => list::flip(x),
        B::First => Ok(list::first(x)),
        B::Last => Ok(list::last(x)),
        B::Where => list::where_(x),
        B::Reverse => list::reverse(x),
        B::Raze => list::raze(x),
        B::Fills => list::fills(x),
        B::Prev => list::shift(x, 1),
        B::Next => list::shift(x, -1),
        B::Key => list::key(x),
        B::Group => order::group(x),
        B::Iasc | B::Idesc => order::grade(x, op == B::Idesc),
        B::Asc | B::Desc => order::sort(x, op == B::Desc),
        B::Rank => order::rank(x),
        B::Distinct => order::distinct(x),
        B::Sum | B::Prd | B::Min | B::Max | B::Avg | B::Med | B::Var | B::Svar | B::Dev | B::Sdev | B::Any | B::All => {
            agg::aggregate(op, x)
        }
        B::Sums | B::Prds | B::Maxs | B::Mins | B::Avgs | B::Deltas | B::Ratios | B::Differ => agg::running(op, x),
        B::Inv => linalg::inv(x),
        B::String => cast::string(x),
        B::Attr => Ok(Value::Symbol(Sym::new(attr_of(x).letter()))),
        B::Meta => tables::meta(x),
        B::Upper | B::Lower => text::case(x, op == B::Upper),
        B::Trim => text::trim(x, true, true),
        B::Ltrim => text::trim(x, true, false),
        B::Rtrim => text::trim(x, false, true),
        B::Md5 => text::md5(x),
        B::QSha1 => text::sha1(x),
        B::Keys => tables::keys(x),
        B::Ungroup => tables::ungroup(x),
        B::Cols => match x {
            Value::Table(t) => Ok(names_of(t)),
            Value::Dict(d) if d.is_keyed_table() => {
                let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
                Ok(symbols(k.columns().iter().chain(v.columns()).map(|(n, _)| Sym::from_name_key(n))))
            }
            _ => Err(type_err()),
        },
        _ => Err(nyi()),
    }
}

pub(crate) fn attr_of(x: &Value) -> Attr {
    match x {
        Value::Vector(c) => c.attr(),
        Value::List(items) => items.attr(),
        Value::Table(t) => t.attr(),
        Value::Dict(d) => d.attr(),
        _ => Attr::None,
    }
}

/// Binary primitives with no access to the database.
pub(crate) fn dyad(op: Builtin, x: &Value, y: &Value) -> Result<Value, QError> {
    use Builtin as B;
    if let (B::Add | B::Subtract | B::Multiply, Value::Long(a), Value::Long(b)) = (op, x, y) {
        return Ok(Value::Long(num::long_op(op, *a, *b)));
    }
    match op {
        B::Add | B::Subtract | B::Multiply | B::Divide => {
            if let Some(value) = num::scalar_arith(op, x, y) {
                return Ok(value);
            }
            atomic2(x, y, Merge::Keep(op), &|a, b| num::arith(op, a, b))
        }
        B::Equal | B::Less | B::Greater | B::LessEqual | B::GreaterEqual | B::NotEqual => {
            if let (Value::Unit, Value::Unit) = (x, y) {
                return Ok(Value::Bool(op == B::Equal || op == B::LessEqual || op == B::GreaterEqual));
            }
            if let Some(value) = num::scalar_compare(op, x, y) {
                return Ok(value);
            }
            atomic2(x, y, Merge::Compare(op), &|a, b| num::compare(op, a, b))
        }
        B::And | B::Or => atomic2(x, y, Merge::Keep(op), &|a, b| num::min_max(op, a, b)),
        B::Fill => atomic2(x, y, Merge::Keep(op), &|a, b| num::fill(a, b)),
        B::Match => Ok(Value::Bool(matches(x, y))),
        B::Xkey => tables::xkey(x, y),
        B::Vs => text::vs(x, y),
        B::QAddmonths => cast::add_months(x, y),
        B::Sv => text::sv(x, y),
        B::Xcol => tables::xcol(x, y),
        B::Xcols => tables::xcols(x, y),
        B::Xgroup => tables::xgroup(x, y),
        B::Lj => joins::left_join(x, y, true),
        B::Ljf => joins::left_join(x, y, false),
        B::Ij => joins::inner_join(x, y, true),
        B::Ijf => joins::inner_join(x, y, false),
        B::Pj => joins::plus_join(x, y),
        B::Uj => joins::union_join(x, y, true),
        B::Ujf => joins::union_join(x, y, false),
        B::Asof => joins::asof_probe(x, y),
        B::Div => atomic2(x, y, Merge::Keep(op), &num::div),
        B::Mod if matches!(x, Value::Long(_) | Value::Vector(Column::Longs(_)))
            && matches!(y, Value::Long(_) | Value::Vector(Column::Longs(_))) =>
        {
            num::long_mod(&simple(x)?, &simple(y)?)
        }
        B::Mod => {
            let quotient = dyad(B::Div, x, y)?;
            let product = dyad(B::Multiply, y, &quotient)?;
            dyad(B::Subtract, x, &product)
        }
        B::Xbar => {
            let x = match x {
                Value::Timespan(n) => Value::Long(*n),
                Value::Vector(Column::Timespans(v)) => Value::Vector(Column::Longs(v.clone())),
                x => x.clone(),
            };
            if matches!(&x, Value::Float(_) | Value::Real(_) | Value::Vector(Column::Floats(_) | Column::Reals(_)))
                || matches!(y, Value::Float(_) | Value::Real(_) | Value::Vector(Column::Floats(_) | Column::Reals(_)))
            {
                return atomic2(&x, y, Merge::Keep(op), &num::xbar_float);
            }
            let quotient = dyad(B::Div, y, &x)?;
            dyad(B::Multiply, &x, &quotient)
        }
        B::Xexp => atomic2(x, y, Merge::Keep(op), &num::xexp),
        B::Xlog => atomic2(x, y, Merge::Keep(op), &num::xlog),
        B::Join => list::join(x, y),
        B::Take => list::take(x, y),
        B::Drop => list::drop(x, y),
        B::Dict => list::make_dict(x, y),
        B::Cut => list::cut(x, y),
        B::Sublist => list::sublist(x, y),
        B::Rotate => list::rotate(x, y),
        B::Xprev => {
            let n = as_long(x).filter(|&n| n != i64::MIN).ok_or_else(type_err)?;
            list::shift(y, n)
        }
        B::Find => order::find(x, y),
        B::In => order::in_(x, y),
        B::Within => order::within(x, y),
        B::Bin | B::Binr => order::bin(x, y, op == B::Binr),
        B::Union => order::union(x, y),
        B::Inter => order::inter(x, y),
        B::Except => order::except(x, y),
        B::Cross => order::cross(x, y),
        B::Xrank => order::xrank(x, y),
        B::Xasc | B::Xdesc => order::xsort(x, y, op == B::Xdesc),
        B::Wsum | B::Wavg | B::Cov | B::Scov | B::Cor => agg::pairwise(op, x, y),
        B::Msum | B::Mavg | B::Mmax | B::Mmin | B::Mcount | B::Mdev => agg::moving(op, x, y),
        B::Ema => agg::ema(x, y),
        B::Mmu => linalg::mmu(x, y),
        B::Lsq => linalg::lsq(x, y),
        B::Cast => cast::cast(x, y),
        B::Like => text::like(x, y),
        B::Ss => text::ss(x, y),
        _ => Err(nyi()),
    }
}

/// Apply the scalar null rules to typed storage, before any numeric
/// conversion or enum widening. A space is null only in a character column.
fn null_mask(column: &Column) -> crate::Items<bool> {
    use Column as C;
    match column {
        C::Bools(_) | C::Bytes(_) => vec![false; column.len()].into(),
        C::Guids(v) => v.iter().map(|&g| g == [0; 16]).collect(),
        C::Shorts(v) => v.iter().map(|&n| n == i16::MIN).collect(),
        C::Ints(v) | C::Months(v) | C::Dates(v) | C::Minutes(v) | C::Seconds(v) | C::Times(v) => {
            v.iter().map(|&n| n == i32::MIN).collect()
        }
        C::Longs(v) | C::Timestamps(v) | C::Timespans(v) => {
            v.iter().map(|&n| n == i64::MIN).collect()
        }
        C::Reals(v) => v.iter().map(|f| f.is_nan()).collect(),
        C::Floats(v) | C::Datetimes(v) => v.iter().map(|f| f.is_nan()).collect(),
        C::Chars(v) => v.iter().map(|&b| b == b' ').collect(),
        C::Symbols(v) => v.iter().map(|s| s.is_null()).collect(),
        C::Enums(d, v) if d.uses_ordinals() => v.iter().map(|&n| n == i32::MIN).collect(),
        C::Enums(d, v) => v.iter().map(|&n| d.resolve(n).is_null()).collect(),
        C::Mixed(v) => v.iter().map(atom_is_null).collect(),
        C::NestedTable(_) => (0..column.len())
            .map(|i| atom_is_null(&column.item(i)))
            .collect(),
    }
}

/// `null`: item by item for lists, values of dictionaries.
pub(crate) fn null(value: &Value) -> Result<Value, QError> {
    Ok(match value {
        Value::Vector(column) => Value::Vector(Column::Bools(null_mask(column))),
        Value::List(items) => Value::from_items(items.iter().map(null).collect::<Result<_, _>>()?),
        Value::Dict(d) => dict(d.keys().clone(), null(d.values())?)?,
        Value::Table(t) => {
            let columns = t.columns().iter().map(|(n, c)| Ok((n.clone(), null(&Value::column(c.clone()))?))).collect::<Result<Vec<_>, QError>>()?;
            table(columns)?
        }
        Value::Disk(_) | Value::Function(_) | Value::Lambda(_) => return Err(type_err()),
        atom => Value::Bool(atom_is_null(atom)),
    })
}

#[test]
fn vector_nulls_follow_scalar_nulls_in_each_storage_type() {
    use crate::value::Domain;
    let names = vec![Sym::new("x"), Sym::new(""), Sym::from_bytes(&[0xfe])];
    let named = Domain::symbols(Sym::new("d"), names.clone());
    let ordinals = Domain::ordinals(Sym::new("o"));
    let indices = crate::Items::from(vec![0, 1, 2, i32::MIN, -1, 3]);
    let ints = crate::Items::from(vec![0, 1, i32::MIN, i32::MAX, -i32::MAX]);
    let long = crate::Items::from(vec![0, 1, i64::MIN, i64::MAX, -i64::MAX]);
    let real = crate::Items::from(vec![
        0.0,
        -0.0,
        f64::INFINITY,
        f64::NAN,
        f64::from_bits(0xfff0_0000_0000_0001),
    ]);
    for column in [
        Column::Bools(vec![true, false].into()),
        Column::Guids(vec![[0; 16], [1; 16]].into()),
        Column::Bytes(vec![0, 32, 255].into()),
        Column::Chars(vec![0, 32, 255].into()),
        Column::Shorts(vec![0, i16::MIN, i16::MAX, -i16::MAX].into()),
        Column::Ints(ints.clone()),
        Column::Months(ints.clone()),
        Column::Dates(ints.clone()),
        Column::Minutes(ints.clone()),
        Column::Seconds(ints.clone()),
        Column::Times(ints),
        Column::Longs(long.clone()),
        Column::Timespans(long.clone()),
        Column::Timestamps(long),
        Column::Reals(vec![f32::NAN, -f32::NAN, -0.0, f32::NEG_INFINITY].into()),
        Column::Floats(real.clone()),
        Column::Datetimes(real),
        Column::Symbols(names.into()),
        Column::Enums(Arc::new(named), indices.clone()),
        Column::Enums(Arc::new(ordinals), indices),
    ] {
        for input in [column.select_rows(&[]), column.with_attr(Attr::Grouped)] {
            let expected: Vec<_> = (0..input.len())
                .map(|i| atom_is_null(&input.item(i)))
                .collect();
            let Value::Vector(actual) = null(&Value::Vector(input)).unwrap() else {
                panic!()
            };
            assert_eq!(actual.attr(), Attr::None);
            assert_eq!(actual, Column::Bools(expected.into()));
        }
    }
}

#[test]
fn column_match_ignores_only_outer_attributes_and_keeps_float_tolerance() {
    use crate::value::Domain;
    let domain = |s| Arc::new(Domain::symbols(Sym::new(s), vec![Sym::new("x")]));
    let nested =
        |column| Column::NestedTable(Arc::new(Table::new(vec![("a".into(), column)]).unwrap()));
    let longs = Column::Longs(vec![1, 2].into());
    let enums = Column::Enums(domain("a"), vec![0, i32::MIN].into());
    let attrs = [
        Attr::None,
        Attr::Sorted,
        Attr::Unique,
        Attr::Parted,
        Attr::Grouped,
    ];
    for column in [
        longs.clone(),
        enums.clone(),
        Column::Ints(vec![1, 2].into()),
        Column::Bools(vec![false, true].into()),
        Column::Bytes(vec![0, 255].into()),
        Column::Chars(vec![0, 255].into()),
        Column::Symbols(vec![Sym::new(""), Sym::from_bytes(&[255])].into()),
        Column::Mixed(vec![Value::Int(1), Value::Long(2)].into()),
        Column::Floats(vec![0.0, 1.0].into()),
        Column::Reals(vec![0.0, 1.0].into()),
        Column::Datetimes(vec![0.0, 1.0].into()),
        nested(longs.clone()),
    ] {
        for a in attrs {
            for b in attrs {
                let x = column.with_attr(a);
                let y = column.with_attr(b);
                assert!(columns_match(&x, &y));
                assert_eq!(x == y, a == b);
                assert!(!columns_match(&x, &y.select_rows(&[0])));
                assert!(!columns_match(&x, &y.select_rows(&[1, 0])));
            }
        }
    }
    assert!(!columns_match(
        &enums,
        &Column::Enums(domain("b"), vec![0, i32::MIN].into())
    ));
    assert!(!columns_match(
        &nested(longs.clone()),
        &nested(longs.with_attr(Attr::Sorted))
    ));
    let x = Column::Floats(vec![-0.0, f64::NAN, 1.0].into());
    let y = Column::Floats(
        vec![
            0.0,
            f64::from_bits(0x7ff8_0000_0000_0042),
            1.0 + f64::EPSILON,
        ]
        .into(),
    );
    assert_ne!(x, y);
    assert!(columns_match(&x, &y));
    assert!(!columns_match(
        &x,
        &Column::Floats(vec![0.0, f64::NAN, 1.1].into())
    ));
    let bytes = Column::Bytes(vec![0, 255].into());
    assert!(!columns_match(&bytes, &Column::Chars(vec![0, 255].into())));
}

#[test]
fn scalar_predicates_use_column_tolerance_and_symbol_byte_order() {
    let mut values = vec![
        Value::Bool(false),
        Value::Bool(true),
        Value::Byte(255),
        Value::Char(0),
        Value::Char(32),
        Value::Char(255),
        Value::Symbol(Sym::from_bytes(b"")),
        Value::Symbol(Sym::from_bytes(b"ab")),
        Value::Symbol(Sym::from_bytes(&[0x80, 0xff])),
        Value::Guid([0; 16]),
        Value::Guid([0xff; 16]),
    ];
    for x in [
        0.0,
        -0.0,
        f64::from_bits(1),
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
        1.0,
        1.0 + num::TOLERANCE,
        1.0 + 2.0 * num::TOLERANCE,
    ] {
        values.extend([Value::Float(x), Value::Real(x as f32), Value::Datetime(x)]);
    }
    let mut rng = fastrand::Rng::with_seed(789);
    for n in [
        i64::MIN,
        i64::MAX,
        -i64::MAX,
        i32::MIN as i64,
        i32::MAX as i64,
        i16::MIN as i64,
        i16::MAX as i64,
        0,
        1,
        (1 << 53) + 1,
    ]
    .into_iter()
    .chain((0..8).map(|_| rng.i64(..)))
    {
        values.extend([
            Value::Long(n),
            Value::Int(n as i32),
            Value::Short(n as i16),
            Value::Timestamp(n),
            Value::Time(n as i32),
        ]);
    }
    for a in &values {
        for b in &values {
            let (left, right) = (simple(a).unwrap(), simple(b).unwrap());
            for op in [
                Builtin::Equal,
                Builtin::NotEqual,
                Builtin::Less,
                Builtin::Greater,
                Builtin::LessEqual,
                Builtin::GreaterEqual,
            ] {
                let expected = num::compare(op, &left, &right).map_err(|e| e.text().to_owned());
                let actual = dyad(op, a, b).map_err(|e| e.text().to_owned());
                assert_eq!(actual, expected, "{a:?} {op:?} {b:?}");
            }
        }
    }
}

#[test]
fn numeric_atom_arithmetic_matches_column_types_and_bits() {
    fn atoms(bits: u64) -> [Value; 7] {
        [
            Value::Bool(bits & 1 != 0),
            Value::Byte(bits as u8),
            Value::Short(bits as i16),
            Value::Int(bits as i32),
            Value::Long(bits as i64),
            Value::Real(f32::from_bits(bits as u32)),
            Value::Float(f64::from_bits(bits)),
        ]
    }
    let edges = [
        0,
        1,
        u64::MAX,
        1 << 15,
        1 << 31,
        1 << 63,
        i16::MAX as u64,
        i32::MAX as u64,
        i64::MAX as u64,
        (1 << 63) + 1,
        (1 << 53) + 1,
        0x8001,
        0x8000_0001,
        0x7f80_0000,
        0xff80_0000,
        0xffc0_0001,
        0x3f80_0000,
        1.0f64.to_bits(),
        f64::INFINITY.to_bits(),
        f64::NEG_INFINITY.to_bits(),
        f64::NAN.to_bits(),
        0xfff8_0000_0000_0023,
    ];
    let mut rng = fastrand::Rng::with_seed(152);
    let pairs = edges
        .into_iter()
        .flat_map(|x| edges.map(|y| (x, y)))
        .chain((0..256).map(|_| (rng.u64(..), rng.u64(..))));
    for (a, b) in pairs {
        for x in atoms(a) {
            for y in atoms(b) {
                let (left, right) = (simple(&x).unwrap(), simple(&y).unwrap());
                for op in [
                    Builtin::Add,
                    Builtin::Subtract,
                    Builtin::Multiply,
                    Builtin::Divide,
                ] {
                    let expected = num::arith(op, &left, &right).unwrap();
                    let value = dyad(op, &x, &y).unwrap();
                    assert_eq!(value.type_code(), expected.type_code());
                    assert!(value.identical(&expected), "{x:?} {op:?} {y:?}");
                }
            }
        }
    }
}

#[test]
fn scalar_long_arithmetic_matches_column_dispatch() {
    let edge = [i64::MIN, i64::MIN + 1, -3, -1, 0, 1, 3, i64::MAX - 1, i64::MAX];
    for op in [Builtin::Add, Builtin::Subtract, Builtin::Multiply, Builtin::Divide] {
        for a in edge {
            for y in edge.map(Value::Long).into_iter().chain([Value::Int(1), Value::Float(-0.0)]) {
                let x = Value::Long(a);
                let reference = num::arith(op, &simple(&x).unwrap(), &simple(&y).unwrap()).unwrap();
                assert!(dyad(op, &x, &y).unwrap().identical(&reference), "{op:?} {x:?} {y:?}");
            }
        }
    }
}
