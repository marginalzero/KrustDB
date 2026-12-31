//! List construction and reshaping: enlist, join, take, drop, cut,
//! sublist, reverse, rotate, raze, flip, first, last, where, fills and
//! shifts, over vectors, general lists, dictionaries and tables.
use super::{
    as_long, as_longs, atom_is_null, dict, domain, is_atom, items, length, limit, matches, names_of, nyi, position,
    prototype, rank_err, table, type_err, wsfull,
};
use crate::{Column, Table, error::{ErrorKind, QError}, items::Attr, sym::Sym, value::{Dict, Value}};
use std::sync::Arc;

/// `enlist`: one item makes a one-item list; a dictionary with symbol keys
/// and atom values makes a one-row table.
pub(crate) fn enlist(mut args: Vec<Value>) -> Value {
    if args.len() != 1 {
        return Value::from_items(args);
    }
    let x = args.pop().expect("one");
    if let Value::Dict(d) = &x
        && let Value::Vector(Column::Symbols(names)) = d.keys()
        && let Some(values) = items(d.values())
        && values.iter().all(is_atom)
    {
        let columns = names.iter().zip(values).map(|(n, v)| (n.name_key().into_owned(), Value::Vector(Column::singleton(&v).expect("atom")))).collect();
        if let Ok(t) = table(columns) {
            return t;
        }
    }
    match Column::singleton(&x) {
        Some(c) => Value::Vector(c),
        None => Value::List(vec![x].into()),
    }
}

/// The items at `rows` of a list-like value. Positions must be in range.
pub(crate) fn pick(value: &Value, rows: &[usize]) -> Value {
    gather(value, rows.iter().copied())
}

fn gather(value: &Value, rows: impl ExactSizeIterator<Item = usize> + Clone) -> Value {
    match value {
        Value::Vector(c) => Value::column(c.gather(rows)),
        Value::List(items) => Value::List(rows.map(|i| items[i].clone()).collect()),
        Value::Table(t) => Value::Table(Arc::new(t.gather(rows))),
        Value::Dict(d) => Value::Dict(Arc::new(
            Dict::new(gather(d.keys(), rows.clone()), gather(d.values(), rows))
                .expect("same count"),
        )),
        other => other.clone(),
    }
}

/// The items at `rows`, with the null of the items' type for positions
/// out of range.
pub(crate) fn pick_or_null(value: &Value, rows: &[i64]) -> Value {
    let n = value.list_count().unwrap_or(0);
    if rows.iter().all(|&r| usize::try_from(r).is_ok_and(|i| i < n)) {
        return gather(value, rows.iter().map(|&r| r as usize));
    }
    /*
     * A missing row has a known representation for a primitive vector.
     * Keep enum/domain and heterogeneous reconstruction on the old path.
     */
    if let Value::Vector(c) = value && (1..=19).contains(&c.type_code()) {
        macro_rules! gather {
            ($($tag:ident => $null:expr),*) => {
                match c {
                    $(Column::$tag(xs) => {
                        let null = $null;
                        Column::$tag(rows.iter().map(|&r| usize::try_from(r).ok()
                            .and_then(|i| xs.get(i)).copied().unwrap_or(null)).collect())
                    }),*,
                    _ => unreachable!("checked primitive column"),
                }
            };
        }
        return Value::Vector(gather!(
            Bools => false, Guids => [0;16], Bytes => 0, Shorts => i16::MIN, Ints => i32::MIN,
            Longs => i64::MIN, Reals => f32::NAN, Floats => f64::NAN, Chars => b' ',
            Symbols => Sym::new(""), Timestamps => i64::MIN, Months => i32::MIN, Dates => i32::MIN,
            Datetimes => f64::NAN, Timespans => i64::MIN, Minutes => i32::MIN,
            Seconds => i32::MIN, Times => i32::MIN
        ));
    }
    let items: Vec<Value> = rows.iter().map(|&r| super::index::item_or_null(value, r)).collect();
    Value::from_items(items)
}

pub(crate) fn first(x: &Value) -> Value {
    match x {
        Value::Vector(c) if c.is_empty() => c.null_item(),
        Value::Vector(c) => c.item(0),
        Value::List(items) => items.first().cloned().unwrap_or_else(|| Value::List(Vec::new().into())),
        Value::Table(t) => Value::row(t, (t.row_count() > 0).then_some(0)),
        Value::Dict(d) => first(d.values()),
        other => other.clone(),
    }
}

pub(crate) fn last(x: &Value) -> Value {
    match x {
        Value::Vector(c) if c.is_empty() => c.null_item(),
        Value::Vector(c) => c.item(c.len() - 1),
        Value::List(items) => items.last().cloned().unwrap_or_else(|| Value::List(Vec::new().into())),
        Value::Table(t) => Value::row(t, t.row_count().checked_sub(1)),
        Value::Dict(d) => last(d.values()),
        other => other.clone(),
    }
}

/// Validate counts and output capacity before expanding the first run.
fn expand_counts<T: Copy + Into<i64>>(counts: &[T]) -> Result<Vec<i64>, QError> {
    let mut total = 0usize;
    let mut bits = 0i64;
    /*
     * A block of 256 signed counts fits in i128. Check the combined sign
     * bit at each boundary so positives cannot hide a negative count and
     * an invalid prefix never forces a scan of the remaining blocks.
     */
    for block in counts.chunks(256) {
        let mut sum = 0i128;
        for &v in block {
            let count = v.into();
            sum += i128::from(count);
            bits |= count;
        }
        if bits < 0 {
            return Err(limit());
        }
        let count = usize::try_from(sum).map_err(|_| limit())?;
        total = total.checked_add(count).ok_or_else(limit)?;
    }
    let mut out = Vec::new();
    if total == 0 {
        return Ok(out);
    }
    out.try_reserve_exact(total).map_err(|_| limit())?;
    // A total equal to the input length implies all ones only for binary counts.
    if bits == 1 && total == counts.len() {
        out.extend(0..total as i64);
        return Ok(out);
    }
    for (i, &n) in counts.iter().enumerate() {
        let n = n.into();
        if n != 0 {
            out.extend(std::iter::repeat_n(i as i64, n as usize));
        }
    }
    Ok(out)
}

/// `where`: the indices of true booleans, or each index repeated by its
/// count. A dictionary gives its keys.
pub(crate) fn where_(x: &Value) -> Result<Value, QError> {
    if let Value::Dict(d) = x {
        let positions = where_(d.values())?;
        return super::index::index(d.keys(), &positions);
    }
    let out = match x {
        Value::Vector(Column::Bools(v)) => super::mask::positions(v, |i| i as i64)?,
        Value::Vector(Column::Shorts(v)) => expand_counts(v)?,
        Value::Vector(Column::Ints(v)) => expand_counts(v)?,
        Value::Vector(Column::Longs(v)) => expand_counts(v)?,
        _ => return Err(type_err()),
    };
    Ok(Value::Vector(Column::Longs(out.into())))
}

pub(crate) fn reverse(x: &Value) -> Result<Value, QError> {
    let n = match x.list_count() {
        Some(n) => n,
        None => return Ok(x.clone()),
    };
    Ok(gather(x, (0..n).rev()))
}

/// `raze`: join the items of a list.
pub(crate) fn raze(x: &Value) -> Result<Value, QError> {
    match x {
        Value::List(items) => {
            let mut iter = items.iter();
            let Some(first) = iter.next() else { return Ok(Value::List(Vec::new().into())) };
            if let Some(column) = Column::concat_chunks(items).map_err(|_| limit())? {
                return Ok(Value::Vector(column));
            }
            if items.iter().all(|i| matches!(i, Value::Table(_))) {
                if let Ok(joined) = items[1..].iter().try_fold(first.clone(), |acc, item| join(&acc, item)) {
                    return Ok(joined);
                }
                let rows = items.iter().flat_map(|t| super::items(t).expect("a table")).collect();
                return Ok(Value::List(rows));
            }
            let mut acc = match first {
                Value::Vector(_) | Value::List(_) | Value::Dict(_) | Value::Table(_) => first.clone(),
                atom => enlist(vec![atom.clone()]),
            };
            for item in iter {
                acc = join(&acc, item)?;
            }
            Ok(acc)
        }
        Value::Dict(d) => raze(d.values()),
        Value::Vector(_) | Value::Table(_) => Ok(x.clone()),
        atom => Ok(enlist(vec![atom.clone()])),
    }
}

/// `flip`: transpose a list of lists; a dictionary of names to columns
/// becomes a table and back.
pub(crate) fn flip(x: &Value) -> Result<Value, QError> {
    match x {
        Value::Dict(d) if d.is_keyed_table() => Err(nyi()),
        Value::Dict(d) => {
            let Value::Vector(Column::Symbols(names)) = d.keys() else { return Err(nyi()) };
            let values = items(d.values()).ok_or_else(type_err)?;
            let height = values.iter().filter_map(Value::list_count).max();
            let Some(height) = height else { return Err(type_err()) };
            if values.iter().any(|v| v.list_count().is_some_and(|n| n != height)) {
                return Err(length());
            }
            let columns = names.iter().zip(values).map(|(n, v)| {
                let column = match v {
                    Value::Vector(c) => c,
                    Value::List(items) => Column::Mixed(items),
                    Value::Table(t) => Column::NestedTable(t),
                    atom => Column::repeat(&atom, height).ok_or_else(type_err)?,
                };
                Ok((n.name_key().into_owned(), column))
            }).collect::<Result<Vec<_>, QError>>()?;
            Table::with_any_names(columns).map(|t| Value::Table(Arc::new(t))).map_err(|_| length())
        }
        Value::Table(t) => {
            let columns = Value::List(t.columns().iter().map(|(_, c)| Value::column(c.clone())).collect());
            dict(names_of(t), columns)
        }
        Value::List(rows) => {
            if rows.is_empty() {
                return Ok(Value::List(Vec::new().into()));
            }
            let height = rows.iter().filter_map(Value::list_count).max().ok_or_else(rank_err)?;
            if rows.iter().any(|r| r.list_count().is_some_and(|n| n != height)) {
                return Err(length());
            }
            let columns = (0..height).map(|j| {
                Value::from_items(rows.iter().map(|r| r.item(j).unwrap_or_else(|| r.clone())).collect())
            }).collect();
            Ok(Value::List(columns))
        }
        _ => Err(rank_err()),
    }
}

/// `fills`: replace each null with the last non-null item before it.
pub(crate) fn fills(x: &Value) -> Result<Value, QError> {
    match x {
        Value::Vector(c) => {
            let mut out = c.clone();
            let mut last: Option<Value> = None;
            for i in 0..c.len() {
                let item = c.item(i);
                if atom_is_null(&item) {
                    if let Some(previous) = &last {
                        out.set(i, previous);
                    }
                } else {
                    last = Some(item);
                }
            }
            Ok(Value::Vector(out.with_attr(Attr::None)))
        }
        Value::List(items) => Err(if items.iter().all(is_atom) { type_err() } else { nyi() }),
        Value::Dict(d) => dict(d.keys().clone(), fills(d.values())?),
        Value::Table(t) => map_columns(t, fills),
        atom => Ok(atom.clone()),
    }
}

pub(crate) fn map_columns(t: &Table, f: impl Fn(&Value) -> Result<Value, QError>) -> Result<Value, QError> {
    let columns = t.columns().iter().map(|(n, c)| Ok((n.clone(), f(&Value::column(c.clone()))?))).collect::<Result<Vec<_>, QError>>()?;
    table(columns)
}

/// Shift items `n` places later (earlier for negative `n`), filling with
/// nulls: `prev`, `next`, `xprev`.
pub(crate) fn shift(x: &Value, n: i64) -> Result<Value, QError> {
    let get = |count: usize, i: usize| -> Option<usize> {
        let j = usize::try_from((i as i64).checked_sub(n)?).ok()?;
        (j < count).then_some(j)
    };
    match x {
        Value::Vector(c) => {
            let null = c.null_item();
            if let Some(shifted) = c.shifted(n, &null) {
                return Ok(Value::Vector(shifted));
            }
            let mut out = Column::repeat(&null, c.len()).expect("an atom");
            for i in 0..c.len() {
                if let Some(j) = get(c.len(), i) {
                    out.set(i, &c.item(j));
                }
            }
            Ok(Value::Vector(out))
        }
        Value::List(items) => {
            let fill = items.first().map(prototype).unwrap_or(Value::Unit);
            Ok(Value::from_items((0..items.len()).map(|i| get(items.len(), i).map_or_else(|| fill.clone(), |j| items[j].clone())).collect()))
        }
        Value::Dict(d) => dict(d.keys().clone(), shift(d.values(), n)?),
        Value::Table(t) => map_columns(t, |c| shift(c, n)),
        atom => Ok(atom.clone()),
    }
}

/// `key`: dictionary keys, a vector type name or enumeration domain, or `til n`.
pub(crate) fn key(x: &Value) -> Result<Value, QError> {
    match x {
        Value::Dict(d) => Ok(d.keys().clone()),
        Value::Enum(domain, _) | Value::Vector(Column::Enums(domain, _)) => Ok(Value::Symbol(domain.name)),
        Value::Vector(c) if c.type_code() != 0 => Ok(Value::Symbol(Sym::new(crate::value::type_name(c)))),
        Value::Long(_) | Value::Int(_) | Value::Short(_) => super::num::til(x),
        _ => Err(type_err()),
    }
}

/// Items of a list-like value for joining; an atom is one item.
fn join_items(value: &Value) -> Vec<Value> {
    match value {
        Value::Vector(_) | Value::List(_) | Value::Table(_) => items(value).expect("a list"),
        other => vec![other.clone()],
    }
}

/// `x,y`.
pub(crate) fn join(x: &Value, y: &Value) -> Result<Value, QError> {
    // An enumeration joined to plain symbols gives symbols.
    let is_enum = |v: &Value| matches!(v, Value::Enum(..) | Value::Vector(Column::Enums(..)));
    let is_symbol = |v: &Value| matches!(v, Value::Symbol(_) | Value::Vector(Column::Symbols(_)));
    if is_enum(x) && is_symbol(y) || is_symbol(x) && is_enum(y) {
        let resolve = |v: &Value| match v {
            Value::Enum(d, i) => d.resolve_value(*i),
            Value::Vector(c) => Value::Vector(c.resolved()),
            v => v.clone(),
        };
        return join(&resolve(x), &resolve(y));
    }
    let empty = |v: &Value| matches!(v, Value::List(items) if items.is_empty()) || matches!(v, Value::Vector(c) if c.is_empty());
    if empty(y) && !matches!(x, Value::Dict(_) | Value::Table(_)) && (matches!(y, Value::List(_)) || matches!(x, Value::Vector(_))) {
        return Ok(match x {
            Value::Vector(c) => Value::Vector(c.with_attr(Attr::None)),
            Value::List(_) => x.clone(),
            atom => enlist(vec![atom.clone()]),
        });
    }
    if matches!(x, Value::List(items) if items.is_empty()) && !matches!(y, Value::Dict(_) | Value::Table(_)) {
        return Ok(match y {
            Value::Vector(c) => Value::Vector(c.with_attr(Attr::None)),
            Value::List(_) => y.clone(),
            atom => enlist(vec![atom.clone()]),
        });
    }
    match (x, y) {
        (Value::Vector(a), Value::Vector(b)) => {
            let mut column = a.with_attr(Attr::None);
            if column.extend(b.with_attr(Attr::None)).is_ok() {
                return Ok(Value::Vector(column.with_attr(Attr::None)));
            }
        }
        (Value::Dict(a), Value::Dict(b)) if a.is_keyed_table() && b.is_keyed_table() => return upsert_keyed(a, b),
        (Value::Dict(a), _) if a.is_keyed_table() => return Err(type_err()),
        (Value::Dict(a), Value::Dict(b)) => {
            let (mut keys, mut values) = (items(a.keys()).ok_or_else(type_err)?, items(a.values()).ok_or_else(type_err)?);
            let mut index = super::order::DictIndex::new(a.keys(), b.keys());
            let incoming = items(b.keys()).ok_or_else(type_err)?.into_iter().zip(items(b.values()).ok_or_else(type_err)?);
            for (row, (k, v)) in incoming.enumerate() {
                let hit = match &mut index {
                    Some(idx) => idx.probe_or_append(row, keys.len()),
                    None => position(&keys, &k),
                };
                match hit {
                    Some(i) => values[i] = v,
                    None => {
                        keys.push(k);
                        values.push(v);
                    }
                }
            }
            return dict(Value::from_items(keys), Value::from_items(values));
        }
        (Value::Dict(_), _) | (_, Value::Dict(_)) if !matches!(x, Value::Table(_)) => return Err(type_err()),
        (Value::Table(a), Value::Table(b)) => return join_tables(a, b),
        (Value::Table(a), Value::Dict(d)) => {
            if let Ok(row) = enlist_row(d)
                && let Ok(joined) = join_tables(a, &row)
            {
                return Ok(joined);
            }
            let mut rows = items(x).expect("a table");
            rows.push(y.clone());
            return Ok(Value::List(rows.into()));
        }
        _ => {}
    }
    let mut all = join_items(x);
    all.extend(join_items(y));
    Ok(Value::from_items(all))
}

fn enlist_row(d: &Dict) -> Result<Table, QError> {
    match enlist(vec![Value::Dict(Arc::new(Dict::new(d.keys().clone(), d.values().clone()).map_err(QError::from_text)?))]) {
        Value::Table(t) => Ok(Arc::unwrap_or_clone(t)),
        _ => Err(type_err()),
    }
}

fn join_tables(a: &Table, b: &Table) -> Result<Value, QError> {
    if a.columns().len() != b.columns().len() {
        return Err(QError::with_text(ErrorKind::Other, "mismatch"));
    }
    let mut columns = Vec::with_capacity(a.columns().len());
    for (name, column) in a.columns() {
        let Some((_, other)) = b.columns().iter().find(|(n, _)| n == name) else {
            return Err(QError::with_text(ErrorKind::Other, "mismatch"));
        };
        let mut joined = column.with_attr(Attr::None);
        joined.extend(other.with_attr(Attr::None)).map_err(|_| type_err())?;
        columns.push((name.clone(), Value::column(joined.with_attr(Attr::None))));
    }
    table(columns)
}

fn upsert_keyed(a: &Dict, b: &Dict) -> Result<Value, QError> {
    let (Value::Table(ak), Value::Table(av)) = (a.keys(), a.values()) else { unreachable!() };
    let (Value::Table(bk), Value::Table(bv)) = (b.keys(), b.values()) else { unreachable!() };
    if ak.columns().len() != bk.columns().len() || av.columns().len() != bv.columns().len() {
        return Err(QError::with_text(ErrorKind::Other, "mismatch"));
    }
    let mut bk_reordered = Vec::with_capacity(ak.columns().len());
    for (name, acol) in ak.columns() {
        let bcol = bk.column(name).map_err(|_| QError::with_text(ErrorKind::Other, "mismatch"))?;
        if !super::order::columns_compatible(acol, bcol) {
            return Err(type_err());
        }
        bk_reordered.push(bcol);
    }
    let mut bv_reordered = Vec::with_capacity(av.columns().len());
    for (name, acol) in av.columns() {
        let bcol = bv.column(name).map_err(|_| QError::with_text(ErrorKind::Other, "mismatch"))?;
        if !matches!(acol, Column::Mixed(_)) && !matches!(bcol, Column::Mixed(_)) && !super::order::columns_compatible(acol, bcol) {
            return Err(type_err());
        }
        bv_reordered.push((name.clone(), bcol));
    }

    let ak_refs: Vec<&Column> = ak.columns().iter().map(|(_, c)| c).collect();
    let hits = super::joins::match_first_positions(&bk_reordered, bk.row_count(), &ak_refs, ak.row_count())?;

    let mut val_cols: Vec<(String, Column)> = av.columns().iter().map(|(n, c)| (n.clone(), c.with_attr(Attr::None))).collect();
    let mut fresh_b = Vec::new();
    for (j, found) in hits.into_iter().enumerate() {
        match found {
            Some(i) => {
                for ((_, dst), (_, src)) in val_cols.iter_mut().zip(&bv_reordered) {
                    let item = src.item(j);
                    if !dst.set(i, &item) {
                        let mut mixed: Vec<Value> = (0..dst.len()).map(|r| dst.item(r)).collect();
                        mixed[i] = item;
                        *dst = Column::from_values(mixed);
                    }
                }
            }
            None => fresh_b.push(j),
        }
    }

    let mut out_keys = Vec::with_capacity(ak.columns().len());
    for ((name, acol), bcol) in ak.columns().iter().zip(&bk_reordered) {
        let mut joined = acol.with_attr(Attr::None);
        joined.extend(bcol.select_rows(&fresh_b).with_attr(Attr::None)).map_err(|_| type_err())?;
        out_keys.push((name.clone(), joined));
    }
    let mut out_vals = Vec::with_capacity(val_cols.len());
    for ((name, mut dst), (_, bcol)) in val_cols.into_iter().zip(&bv_reordered) {
        let tail = bcol.select_rows(&fresh_b).with_attr(Attr::None);
        if dst.extend(tail.clone()).is_err() {
            let mut mixed: Vec<Value> = (0..dst.len()).map(|r| dst.item(r)).collect();
            for r in 0..tail.len() { mixed.push(tail.item(r)); }
            dst = Column::from_values(mixed);
        }
        out_vals.push((name, dst));
    }
    dict(
        Value::Table(Arc::new(Table::with_any_names(out_keys).map_err(|_| length())?)),
        Value::Table(Arc::new(Table::with_any_names(out_vals).map_err(|_| length())?)),
    )
}

fn count_arg(x: &Value) -> Result<i64, QError> {
    match x {
        Value::Bool(_) | Value::Byte(_) | Value::Short(_) | Value::Int(_) | Value::Long(_) => {
            let n = as_long(x).expect("integral");
            if n == i64::MIN { Err(type_err()) } else { Ok(n) }
        }
        _ => Err(type_err()),
    }
}

/// Select the same cyclic run from every column and both dictionary halves.
fn cyclic(value: &Value, start: usize, len: usize) -> Result<Value, QError> {
    Ok(match value {
        Value::Vector(c) => Value::column(c.cycled(start, len).map_err(|_| wsfull())?),
        Value::List(items) => Value::List(items.cycled(start, len).map_err(|_| wsfull())?.into()),
        Value::Table(t) => Value::Table(Arc::new(t.cycled(start, len).map_err(|_| wsfull())?)),
        Value::Dict(d) => dict(
            cyclic(d.keys(), start, len)?,
            cyclic(d.values(), start, len)?,
        )?,
        other => other.clone(),
    })
}

/// `x#y`.
pub(crate) fn take(x: &Value, y: &Value) -> Result<Value, QError> {
    match (x, y) {
        (Value::Symbol(letter), _) => return set_attr(letter, y),
        (Value::Vector(Column::Symbols(names)), Value::Dict(d)) if !d.is_keyed_table() => {
            let keys = items(d.keys()).ok_or_else(type_err)?;
            let values = items(d.values()).ok_or_else(type_err)?;
            let null = values.first().map(prototype).unwrap_or(Value::Unit);
            let picked = names.iter().map(|n| {
                position(&keys, &Value::Symbol(*n)).map_or_else(|| null.clone(), |i| values[i].clone())
            }).collect();
            return dict(Value::Vector(Column::Symbols(names.clone())), Value::from_items(picked));
        }
        (Value::Vector(Column::Symbols(names)), Value::Table(t)) => {
            let columns = names.iter().map(|n| {
                let key = n.name_key();
                t.column(&key).map(|c| (key.into_owned(), Value::column(c.clone()))).map_err(|_| QError::with_text(ErrorKind::Other, n.to_string()))
            }).collect::<Result<Vec<_>, _>>()?;
            return table(columns);
        }
        (Value::Table(keys), Value::Dict(d)) if d.is_keyed_table() => {
            let Value::Table(own) = d.keys() else { unreachable!() };
            let rows = super::order::table_positions(own, keys)?.into_iter().collect::<Option<Vec<_>>>().ok_or_else(type_err)?;
            return dict(pick(d.keys(), &rows), pick(d.values(), &rows));
        }
        (Value::Dict(_), Value::Dict(_)) => return Err(type_err()),
        (Value::Vector(Column::Longs(_) | Column::Ints(_) | Column::Shorts(_)), _) => {
            return reshape(&as_longs(x).expect("integral"), y);
        }
        _ => {}
    }
    let n = count_arg(x)?;
    let count = y.list_count();
    let wanted = usize::try_from(n.unsigned_abs()).ok().filter(|&w| w <= 1 << 32)
        .ok_or_else(wsfull)?;
    let Some(count) = count else {
        return match Column::repeat(y, wanted) {
            Some(c) => Ok(Value::Vector(c)),
            None => Ok(Value::List((vec![y.clone(); wanted]).into())),
        };
    };
    if count == 0 {
        return Ok(match y {
            Value::Vector(c) => Value::Vector(Column::repeat(&c.null_item(), wanted).expect("an atom")),
            Value::List(_) => Value::List(vec![Value::List(Vec::new().into()); wanted].into()),
            other => other.clone(),
        });
    }
    let start = if n < 0 { count - wanted % count } else { 0 };
    cyclic(y, start, wanted)
}

/// `` `s#x `` and the like set an attribute after checking the data has
/// the property; `` `#x `` removes it.
fn set_attr(letter: &Sym, y: &Value) -> Result<Value, QError> {
    let attr = letter.as_utf8().and_then(Attr::from_letter).ok_or_else(type_err)?;
    match y {
        Value::List(items) if attr != Attr::None => {
            if !crate::table::list_has(items, attr) {
                return Err(QError::with_text(ErrorKind::Domain, attr_fail(attr)));
            }
            Ok(Value::List(items.clone().with_attr(attr)))
        }
        Value::Vector(column) => {
            if !column.has(attr) {
                let text = if attr == Attr::Parted && !column.has(Attr::Unique) && column.has(Attr::Parted) { "p-fail" } else { attr_fail(attr) };
                return Err(QError::with_text(ErrorKind::Domain, text));
            }
            Ok(Value::Vector(column.with_attr(attr)))
        }
        Value::Table(t) if attr == Attr::Sorted => Ok(Value::Table(Arc::new(sorted_table(t)?))),
        Value::Table(t) if attr == Attr::None => Ok(Value::Table(Arc::new((**t).clone().with_attr(Attr::None)))),
        Value::Dict(d) if attr == Attr::Sorted => {
            let keys = match d.keys() {
                Value::Table(k) => Value::Table(Arc::new(sorted_table(k)?)),
                Value::Vector(k) if k.has(Attr::Sorted) => Value::Vector(k.with_attr(Attr::Sorted)),
                Value::Vector(_) => return Err(QError::with_text(ErrorKind::Domain, "s-fail")),
                _ => return Err(nyi()),
            };
            Ok(Value::Dict(Arc::new(Dict::new(keys, d.values().clone()).map_err(QError::from_text)?.with_attr(Attr::Sorted))))
        }
        Value::Dict(d) if attr == Attr::None => Ok(Value::Dict(Arc::new(Dict::new(d.keys().clone(), d.values().clone()).map_err(QError::from_text)?))),
        Value::List(_) if attr == Attr::None => Ok(y.clone()),
        Value::Dict(_) | Value::Table(_) => Err(type_err()),
        Value::List(_) => Err(nyi()),
        _ => Err(type_err()),
    }
}

/// A table marked sorted: its first column must ascend.
pub(crate) fn sorted_table(t: &Table) -> Result<Table, QError> {
    let Some((_, first)) = t.columns().first() else { return Err(type_err()) };
    if !first.has(Attr::Sorted) {
        return Err(QError::with_text(ErrorKind::Domain, "s-fail"));
    }
    let mut columns = t.columns().to_vec();
    columns[0].1 = first.with_attr(Attr::Sorted);
    Ok(Table::new(columns).map_err(|_| type_err())?.with_attr(Attr::Sorted))
}

fn attr_fail(attr: Attr) -> &'static str {
    match attr {
        Attr::Sorted => "s-fail",
        Attr::Unique | Attr::Parted => "u-fail",
        _ => "type",
    }
}

/// `2 3#x`: a nested list of the given shape, filled from `x` in order and
/// cycling. A null dimension takes what is left.
fn reshape(shape: &[i64], y: &Value) -> Result<Value, QError> {
    fn buffer<T>(size: usize) -> Result<Vec<T>, QError> {
        let mut v = Vec::new();
        v.try_reserve_exact(size).map_err(|_| wsfull())?;
        Ok(v)
    }

    // Only lists and vectors supply a sequence. Other values are one cell.
    let count = match y {
        Value::Vector(c) => c.len(),
        Value::List(items) => items.len(),
        _ => 1,
    };
    if shape.len() == 2 && (shape[0] == i64::MIN || shape[1] == i64::MIN) {
        /*
         * Inferred dimensions index the original source directly. Even the
         * single cell above has no row to pick in an empty table or dictionary.
         */
        let count = count.min(y.count());
        let (rows, width) = if shape[1] == i64::MIN {
            let rows = usize::try_from(shape[0]).map_err(|_| domain())?;
            (rows, count.checked_div(rows).ok_or_else(length)?)
        } else {
            let width = usize::try_from(shape[1]).map_err(|_| domain())?;
            if width == 0 {
                return Err(length());
            }
            (count.div_ceil(width), width)
        };
        let mut parts = buffer(rows)?;
        for row in 0..rows {
            let start = row * width;
            let end = if row + 1 == rows {
                count
            } else {
                start + width
            };
            parts.push(cyclic(y, start, end - start)?);
        }
        return Ok(Value::List(parts.into()));
    }
    if shape.iter().any(|&n| n < 0) {
        return Err(domain());
    }
    let dims: Vec<usize> = shape
        .iter()
        .map(|&n| usize::try_from(n).map_err(|_| wsfull()))
        .collect::<Result<_, _>>()?;
    let total = dims
        .iter()
        .try_fold(1usize, |n, &d| n.checked_mul(d))
        .ok_or_else(wsfull)?;
    if total > 0 && count == 0 && !matches!(y, Value::Vector(_)) {
        return Err(length());
    }
    if dims.first() == Some(&0) && dims.len() > 1 && dims[1..].iter().any(|&d| d > 0) {
        return Err(length());
    }

    fn build(dims: &[usize], offset: &mut usize, y: &Value, count: usize) -> Result<Value, QError> {
        let n = dims[0];
        if dims.len() == 1 && count != 0 {
            // Preserve the addressable row limit even for narrow elements.
            std::alloc::Layout::array::<usize>(n).map_err(|_| wsfull())?;
            let start = *offset % count;
            *offset += n;
            return cyclic(y, start, n);
        }
        let mut parts = buffer(n)?;
        if dims.len() == 1 {
            parts.resize_with(n, || prototype(y));
            return Ok(Value::from_items(parts));
        }
        for _ in 0..n {
            parts.push(build(&dims[1..], offset, y, count)?);
        }
        Ok(Value::List(parts.into()))
    }

    if dims.is_empty() {
        return Ok(Value::List(Vec::new().into()));
    }
    let source = match y {
        Value::Vector(_) | Value::List(_) => y.clone(),
        atom => Value::from_items(vec![atom.clone()]),
    };
    build(&dims, &mut 0, &source, count)
}

/// Cut a list at ascending indices; items before the first index are
/// dropped.
fn cut_at(positions: &[i64], y: &Value) -> Result<Value, QError> {
    let count = y.list_count().ok_or_else(type_err)? as i64;
    if positions.windows(2).any(|w| w[0] > w[1]) || positions.iter().any(|&p| p < 0 || p > count) {
        return Err(domain());
    }
    let parts = positions.iter().enumerate().map(|(i, &start)| {
        let end = positions.get(i + 1).copied().unwrap_or(count);
        slice(y, start as usize..end as usize)
    }).collect::<Result<Vec<_>, _>>()?;
    Ok(Value::List(parts.into()))
}

fn slice(y: &Value, range: std::ops::Range<usize>) -> Result<Value, QError> {
    match y {
        Value::Vector(c) if (1..=19).contains(&c.type_code()) => Ok(Value::Vector(c.simple_chunk(range))),
        Value::List(items) => Ok(Value::List(items.contiguous(range))),
        Value::Dict(d) => dict(slice(d.keys(), range.clone())?, slice(d.values(), range)?),
        y => cyclic(y, range.start, range.len()),
    }
}

/// `x _ y`.
pub(crate) fn drop(x: &Value, y: &Value) -> Result<Value, QError> {
    match (x, y) {
        // Remove a key from a dictionary, or columns from a table.
        (Value::Symbol(_) | Value::Vector(Column::Symbols(_)), Value::Dict(d)) if !d.is_keyed_table() => {
            let remove = items(x).unwrap_or_else(|| vec![x.clone()]);
            return remove_keys(d, &remove);
        }
        (Value::Dict(d), _) if !d.is_keyed_table() => {
            if !is_atom(y) {
                return Err(type_err());
            }
            return remove_keys(d, std::slice::from_ref(y));
        }
        (Value::Vector(Column::Symbols(names)), Value::Table(t)) => {
            let columns = t.columns().iter().filter(|(n, _)| !names.iter().any(|m| m.eq_str(n)))
                .map(|(n, c)| (n.clone(), Value::column(c.clone()))).collect();
            return table(columns);
        }
        (Value::Symbol(_), Value::Table(_)) => return Err(type_err()),
        (Value::Vector(_) | Value::List(_), _) if is_atom(y) => {
            // Remove one item by index.
            if !matches!(y, Value::Long(_) | Value::Int(_) | Value::Short(_)) {
                return Err(type_err());
            }
            let i = count_arg(y)?;
            let n = x.list_count().expect("a list");
            if i < 0 || i as usize >= n {
                return Ok(x.clone());
            }
            let rows = (0..n - 1).map(|r| r + usize::from(r >= i as usize));
            return Ok(gather(x, rows));
        }
        (Value::Vector(_), _) => return cut_at(&as_longs(x).ok_or_else(type_err)?, y),
        _ => {}
    }
    let n = count_arg(x)?;
    let count = y.list_count().ok_or_else(type_err)?;
    let k = (n.unsigned_abs() as usize).min(count);
    let keep = if n >= 0 { k..count } else { 0..count - k };
    if let Value::List(items) = y {
        return Ok(if k == 0 { y.clone() } else { Value::from_items(items[keep].to_vec()) });
    }
    slice(y, keep)
}

fn remove_keys(d: &Dict, remove: &[Value]) -> Result<Value, QError> {
    let keys = items(d.keys()).ok_or_else(type_err)?;
    if remove.iter().any(|k| !is_atom(k)) {
        return Err(type_err());
    }
    let rows: Vec<usize> = (0..keys.len()).filter(|&i| !remove.iter().any(|r| matches(r, &keys[i]))).collect();
    dict(pick(d.keys(), &rows), pick(d.values(), &rows))
}

/// `x cut y`.
pub(crate) fn cut(x: &Value, y: &Value) -> Result<Value, QError> {
    if let Value::Vector(_) = x {
        return cut_at(&as_longs(x).ok_or_else(type_err)?, y);
    }
    let n = count_arg(x)?;
    if n <= 0 {
        return Err(domain());
    }
    let count = y.list_count().ok_or_else(type_err)?;
    let starts: Vec<i64> = (0..count).step_by(n as usize).map(|s| s as i64).collect();
    cut_at(&starts, y)
}

/// `x sublist y`: the first or last `x` items without wrapping, or `n`
/// items from index `i` for `x` of `i n`.
pub(crate) fn sublist(x: &Value, y: &Value) -> Result<Value, QError> {
    let count = y.list_count().ok_or_else(type_err)?;
    slice(y, sublist_range(x, count)?)
}

/// The same clamped interval applies to a list and to a sorted row permutation.
pub(crate) fn sublist_range(x: &Value, count: usize) -> Result<std::ops::Range<usize>, QError> {
    Ok(match x {
        Value::Vector(_) => {
            let v = as_longs(x).ok_or_else(type_err)?;
            let [start, n] = v[..] else { return Err(length()) };
            if start == i64::MIN || n == i64::MIN { return Err(type_err()); }
            let start = (start.max(0) as usize).min(count);
            let end = start.saturating_add(n.max(0) as usize).min(count);
            start..end
        }
        _ => {
            let n = count_arg(x)?;
            let k = (n.unsigned_abs() as usize).min(count);
            if n >= 0 { 0..k } else { count - k..count }
        }
    })
}

/// `n rotate x`.
pub(crate) fn rotate(x: &Value, y: &Value) -> Result<Value, QError> {
    let n = count_arg(x)?;
    match y {
        Value::Dict(_) => return Err(type_err()),
        Value::Vector(_) | Value::List(_) | Value::Table(_) => {}
        _ => return Err(rank_err()),
    }
    let count = y.list_count().expect("a list");
    if count == 0 {
        return Ok(y.clone());
    }
    let start = n.rem_euclid(count as i64) as usize;
    cyclic(y, start, count)
}

/// `x!y`: a dictionary, or `n!table` keys a table on its first `n`
/// columns.
pub(crate) fn make_dict(x: &Value, y: &Value) -> Result<Value, QError> {
    if let (Some(n), Value::Table(t)) = (as_long(x), y) {
        if n == 0 {
            return Ok(y.clone());
        }
        let n = usize::try_from(n).ok().filter(|&n| n >= 1 && n < t.columns().len()).ok_or_else(length)?;
        let (keys, values) = t.columns().split_at(n);
        let keys = Table::new(keys.to_vec()).map_err(|_| type_err())?;
        let values = Table::new(values.to_vec()).map_err(|_| type_err())?;
        return dict(Value::Table(Arc::new(keys)), Value::Table(Arc::new(values)));
    }
    if let (Some(0), Value::Dict(d)) = (as_long(x), y)
        && d.is_keyed_table()
    {
        let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
        let columns = k.columns().iter().chain(v.columns()).map(|(n, c)| (n.clone(), Value::column(c.clone()))).collect();
        return table(columns);
    }
    dict(x.clone(), y.clone())
}

#[test]
fn shifts_preserve_stored_bits_and_fill_just_the_vacated_rows() {
    let domain = Arc::new(crate::Domain::symbols(
        "sym".into(),
        vec!["a".into(), "b".into()],
    ));
    let mut columns: Vec<_> = [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19]
        .into_iter()
        .map(|t| super::num::column_i(t, vec![i64::MIN, 0, 1, i64::MAX]))
        .collect();
    columns.extend([
        Column::Guids(vec![[0; 16], [1; 16], [255; 16]].into()),
        Column::Symbols(vec![Sym::from_bytes(b"\xff"), Sym::from_bytes(b"")].into()),
        Column::Reals(vec![-0.0, f32::from_bits(0xffc0_0007)].into()),
        Column::Floats(vec![0.0, -0.0, f64::NEG_INFINITY, -f64::NAN].into()),
        Column::Datetimes(vec![-0.0, f64::from_bits(0x7ff8_0000_0000_0001)].into()),
        Column::Enums(domain, vec![i32::MIN, 1, 0, 2].into()),
    ]);
    for column in columns {
        let null = column.null_item();
        for size in 0..=column.len() {
            let source = column
                .select_rows(&(0..size).collect::<Vec<_>>())
                .with_attr(Attr::Grouped);
            let input = Value::Vector(source.clone());
            for n in [i64::MIN + 1, -4, -2, -1, 0, 1, 2, 4, i64::MAX] {
                let mut expected = Column::repeat(&null, size).unwrap();
                for i in 0..size {
                    if let Ok(j) = usize::try_from(i as i128 - i128::from(n))
                        && j < size
                    {
                        assert!(expected.set(i, &source.item(j)));
                    }
                }
                let got = shift(&input, n).unwrap();
                assert!(
                    got.identical(&Value::Vector(expected)),
                    "{column:?} {size} {n}"
                );
                assert_eq!(super::attr_of(&input), Attr::Grouped);
            }
        }
    }
}

#[test]
fn primitive_raze_matches_join_with_shared_or_incompatible_chunks() {
    let mut columns: Vec<_> = [1, 4, 5, 6, 7, 10, 12, 13, 14, 16, 17, 18, 19]
        .into_iter()
        .map(|t| super::num::column_i(t, vec![i64::MIN, 0, 1, i64::MAX]))
        .collect();
    columns.extend([
        Column::Guids(vec![[0; 16], [255; 16]].into()),
        Column::Symbols(vec![Sym::from_bytes(b"\xff"), Sym::from_bytes(b"")].into()),
        Column::Reals(vec![-0.0, f32::from_bits(0xffc0_0007)].into()),
        Column::Datetimes(vec![-0.0, f64::from_bits(0x7ff8_0000_0000_0001)].into()),
    ]);
    for column in columns {
        let chunk = Value::Vector(column.with_attr(Attr::Grouped));
        let empty = Value::Vector(column.select_rows(&[]));
        let tail = Value::Vector(column.select_rows(&[1, 0, 1]));
        for parts in [
            vec![chunk.clone()],
            vec![chunk.clone(); 31],
            vec![chunk.clone(), tail.clone(), chunk.clone()],
            vec![empty.clone(), chunk.clone()],
            vec![chunk.clone(), empty, tail.clone()],
            vec![chunk.clone(), tail, Value::Long(42)],
        ] {
            let expected = parts[1..]
                .iter()
                .try_fold(parts[0].clone(), |v, x| join(&v, x))
                .unwrap();
            let result = raze(&Value::List(parts.into())).unwrap();
            assert!(result.identical(&expected), "{chunk}");
        }
        assert!(chunk.identical(&Value::Vector(column.with_attr(Attr::Grouped))));
    }
}

#[test]
fn long_raze_agrees_with_ordered_join() {
    for n in 2..40 {
        let chunks: Vec<_> = (0..n).map(|i| {
            let data: Vec<_> = (0..=i).map(|x| (x as i64).wrapping_add(i64::MAX)).collect();
            Value::Vector(Column::Longs(crate::Items::from(data).with_attr(Attr::Grouped)))
        }).collect();
        let wanted = chunks[1..].iter().try_fold(chunks[0].clone(), |acc, item| join(&acc,item)).unwrap();
        assert!(raze(&Value::List(chunks.into())).unwrap().identical(&wanted));
    }
}

#[test]
fn float_raze_agrees_with_join_for_aliases_empty_chunks_and_mixed_tails() {
    let nan = f64::from_bits(0xfff8_0000_0000_0017);
    let source = Column::Floats(vec![nan, -0.0, 0.0, f64::INFINITY].into()).with_attr(Attr::Grouped);
    let chunk = Value::Vector(source.clone());
    let empty = Value::Vector(Column::Floats(Default::default()));
    let longs = Value::Vector(Column::Longs(vec![1, 2].into()));
    for parts in [
        vec![chunk.clone()],
        vec![chunk.clone(); 64],
        vec![empty.clone(), chunk.clone()],
        vec![chunk.clone(), empty, chunk.clone()],
        vec![chunk.clone(), chunk.clone(), longs],
    ] {
        let expected = parts[1..].iter().try_fold(parts[0].clone(), |v, x| join(&v, x)).unwrap();
        let actual = raze(&Value::List(parts.into())).unwrap();
        assert!(actual.identical(&expected));
    }
    assert_eq!(source.attr(), Attr::Grouped);
    assert!(source.item(0).identical(&Value::Float(nan)));
    assert!(source.item(1).identical(&Value::Float(-0.0)));
}
