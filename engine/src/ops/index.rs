//! Indexing at depth and amending: `x@i`, `x . i`, `x[i;j]` with elided
//! indices, and the data side of `@[x;i;f;y]` and `.[x;i;f;y]`.
use super::{as_long, dict, is_atom, items, length, num, position, prototype, row_items, table, type_err};
use crate::{Column, error::QError, items::Attr, sym::Sym, value::Value};
use std::{borrow::Cow, sync::Arc};

/// Integral positions of an index atom or vector; `None` for other types.
fn positions(at: &Value) -> Option<Cow<'_, [i64]>> {
    match at {
        Value::Vector(Column::Longs(rows)) => Some(Cow::Borrowed(rows)),
        Value::Long(row) => Some(Cow::Borrowed(std::slice::from_ref(row))),
        Value::Vector(
            c @ (Column::Ints(_)
            | Column::Shorts(_)
            | Column::Bools(_)
            | Column::Bytes(_)
            | Column::Chars(_)),
        ) => num::ints(c).map(Cow::Owned),
        // A character indexes by its code: `"abc" "b"` is out of range.
        Value::Char(c) => Some(Cow::Owned(vec![i64::from(*c)])),
        atom => as_long(atom).map(|n| Cow::Owned(vec![n])),
    }
}

/// A missing cell in a nested list retains the shape of the first cell.
/// Flat columns become typed empties, while each field of a mixed cell
/// supplies its own prototype for subsequent indices.
fn missing_cell(cell: &Value) -> Value {
    match cell {
        Value::List(items) => Value::List(items.iter().map(missing_cell).collect()),
        Value::Table(t) => Value::Table(Arc::new(t.select_rows(&[]))),
        Value::Dict(d) => {
            if matches!(d.values(), Value::List(_)) {
                dict(d.keys().clone(), missing_cell(d.values())).expect("one prototype per key")
            } else {
                super::list::pick(cell, &[])
            }
        }
        value => prototype(value),
    }
}

/// The item at a position, or the null of the list's items when out of
/// range.
pub(crate) fn item_or_null(list: &Value, i: i64) -> Value {
    if let Ok(i) = usize::try_from(i)
        && let Some(item) = list.item(i)
    {
        return item;
    }
    match list {
        Value::Vector(c) => c.null_item(),
        Value::Table(t) => Value::row(t, None),
        Value::List(items) => items.first().map(missing_cell).unwrap_or(Value::List(Vec::new().into())),
        _ => Value::Unit,
    }
}

/// Index one level: a position in a list or table, a key in a
/// dictionary, a column of a table. A list of indices gives a list.
pub(crate) fn index(target: &Value, at: &Value) -> Result<Value, QError> {
    if matches!(at, Value::Unit) {
        return Ok(target.clone());
    }
    match target {
        Value::Dict(d) if d.is_keyed_table() => keyed_lookup(d, at),
        Value::Dict(d) => {
            if let Value::List(indices) = at {
                return Ok(Value::from_items(indices.iter().map(|i| index(target, i)).collect::<Result<_, _>>()?));
            }
            let keys = d.keys();
            /*
             * A sorted dictionary is a step function: the value of the last
             * key at or below.
             */
            if d.attr() == Attr::Sorted && matches!(keys, Value::Vector(_)) {
                let found = super::order::bin(keys, at, false)?;
                let found = positions(&found).ok_or_else(type_err)?;
                let picked = super::list::pick_or_null(d.values(), &found);
                return Ok(if at.list_count().is_some() { picked } else { picked.item(0).unwrap_or(picked) });
            }
            if let Value::Vector(_) = at
                && !matches!(keys, Value::List(_))
            {
                // Step dictionaries look up the last key at or below.
                let found = super::order::find(keys, at)?;
                let found = positions(&found).ok_or_else(type_err)?;
                return Ok(super::list::pick_or_null(d.values(), &found));
            }
            let i = match keys {
                Value::Vector(_) => match super::order::find(keys, at) {
                    Ok(Value::Long(i)) => i,
                    Ok(_) => return Err(type_err()),
                    Err(e) => return Err(e),
                },
                Value::List(items) => position(items, at).unwrap_or(items.len()) as i64,
                Value::Table(_) => return Err(type_err()),
                _ => return Err(type_err()),
            };
            Ok(item_or_null(d.values(), i))
        }
        Value::Table(t) => match at {
            Value::Symbol(name) => Ok(t.column(&name.name_key()).map(|c| Value::column(c.clone())).unwrap_or_else(|_| Value::Vector(Column::Longs(Default::default())))),
            Value::Vector(Column::Symbols(names)) => {
                let columns = names.iter().map(|n| {
                    t.column(&n.name_key()).map(|c| Value::column(c.clone())).map_err(|_| QError::name(&n.to_str_lossy()))
                }).collect::<Result<_, _>>()?;
                Ok(Value::List(columns))
            }
            Value::List(indices) => Ok(Value::from_items(indices.iter().map(|i| index(target, i)).collect::<Result<_, _>>()?)),
            Value::Vector(_) => {
                let rows = positions(at).ok_or_else(type_err)?;
                if !rows.iter().all(|&r| usize::try_from(r).is_ok_and(|i| i < t.row_count())) {
                    let picked: Vec<Value> = rows.iter().map(|&r| item_or_null(target, r)).collect();
                    return super::table_from_rows(&t.columns().iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(), &picked);
                }
                Ok(Value::Table(Arc::new(
                    t.gather(rows.iter().map(|&r| r as usize)),
                )))
            }
            atom => {
                let r = as_long(atom).ok_or_else(type_err)?;
                Ok(item_or_null(target, r))
            }
        },
        Value::Vector(_) | Value::List(_) => match at {
            Value::List(indices) => {
                if indices.is_empty() {
                    return Ok(Value::List(Vec::new().into()));
                }
                Ok(Value::from_items(indices.iter().map(|i| index(target, i)).collect::<Result<_, _>>()?))
            }
            Value::Dict(d) => dict(d.keys().clone(), index(target, d.values())?),
            Value::Vector(_) => {
                let rows = positions(at).ok_or_else(type_err)?;
                Ok(super::list::pick_or_null(target, &rows))
            }
            Value::Char(c) => Ok(item_or_null(target, i64::from(*c))),
            atom => Ok(item_or_null(target, as_long(atom).ok_or_else(type_err)?)),
        },
        _ => Err(type_err()),
    }
}

/// A stepped table matches the leading key fields and selects the last
/// row whose final key is at most the requested value.
fn step_position(keys: &crate::Table, key: &Value) -> Result<Option<usize>, QError> {
    let parts = items(key).ok_or_else(type_err)?;
    let columns = keys.columns();
    if parts.len() != columns.len() || parts.is_empty() { return Err(length()); }
    for ((_, column), part) in columns.iter().zip(&parts) {
        let t = Column::singleton(part).ok_or_else(type_err)?.resolved().type_code();
        if t != column.type_code() && !(num::is_int(t) && num::is_int(column.type_code()))
            && !(t == 11 && column.type_code() == 20) { return Err(type_err()); }
    }
    let mut lo = 0;
    let mut hi = keys.row_count();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let order = columns.iter().zip(&parts).map(|((_, c), k)| super::order::cmp(&c.item(mid), k))
            .find(|o| !o.is_eq()).unwrap_or(std::cmp::Ordering::Equal);
        if order.is_gt() { hi = mid; } else { lo = mid + 1; }
    }
    Ok(lo.checked_sub(1).filter(|&r| columns.iter().zip(&parts).take(parts.len() - 1)
        .all(|((_, c), k)| super::order::cmp(&c.item(r), k).is_eq())))
}

/// Look a key up in a keyed table: a key row as an atom, list or
/// dictionary, or a table of keys.
fn keyed_lookup(d: &crate::value::Dict, at: &Value) -> Result<Value, QError> {
    let (Value::Table(keys), Value::Table(values)) = (d.keys(), d.values()) else { unreachable!() };
    if d.attr() != Attr::Sorted && let Value::Table(probe) = at
        && probe.row_count() > 0
        && super::order::exact_key_columns(keys, probe)
        && values.columns().iter().all(|(_, v)| (1..=19).contains(&v.type_code()))
    {
        let haystack: Vec<_> = keys.columns().iter().map(|(_, c)| c).collect();
        let needles: Vec<_> = probe.columns().iter().map(|(_, c)| c).collect();
        let hits = super::joins::match_first_positions(&needles, probe.row_count(), &haystack, keys.row_count())?;
        /*
         * Negative positions select the column's typed null. Construct each
         * result column directly; misses never allocate a temporary row dictionary.
         */
        let positions: Vec<_> = hits.into_iter().map(|r| r.map_or(-1, |r| r as i64)).collect();
        let columns = values.columns().iter().map(|(name, col)| {
            let input = Value::Vector(col.with_attr(crate::Attr::None));
            (name.clone(), super::list::pick_or_null(&input, &positions))
        }).collect();
        return super::table(columns);
    }
    let stepped = d.attr() == Attr::Sorted;
    if !stepped && let [(_, column)] = keys.columns()
        && let Some(probe) = Column::singleton(at)
        && let Some(hits) = super::order::exact_first_hits(column, &probe)
    {
        return Ok(Value::row(values, hits[0]));
    }
    let rows = if stepped { Vec::new() } else { row_items(keys) };
    let width = keys.columns().len();
    let row_of = |key: &Value| -> Result<Option<usize>, QError> {
        let key = match key {
            Value::Dict(r) => Value::from_items(items(r.values()).ok_or_else(type_err)?),
            atom if is_atom(atom) => {
                if width != 1 { return Err(length()); }
                let (_, column) = &keys.columns()[0];
                let wanted = Column::singleton(atom).expect("atom").resolved().type_code();
                if wanted != column.resolved().type_code() && !(num::is_int(wanted) && num::is_int(column.type_code())) {
                    return Err(type_err());
                }
                Value::from_items(vec![atom.clone()])
            }
            list => {
                if list.count() != width { return Err(length()); }
                list.clone()
            }
        };
        if stepped { step_position(keys, &key) } else { Ok(position(&rows, &key)) }
    };
    match at {
        // Several compound keys: a table of their rows.
        Value::List(many) if width > 1 && many.iter().all(|k| k.list_count() == Some(width)) => {
            let found = many.iter().map(|k| Ok(Value::row(values, row_of(k)?))).collect::<Result<Vec<_>, QError>>()?;
            super::table_from_rows(&values.columns().iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(), &found)
        }
        Value::Table(wanted) => {
            let found = row_items(wanted).iter().map(|k| Ok(Value::row(values, row_of(k)?))).collect::<Result<Vec<_>, QError>>()?;
            super::table_from_rows(&values.columns().iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(), &found)
        }
        key => Ok(Value::row(values, row_of(key)?)),
    }
}

/// `x[i;j;...]`: index by `i`, then each selected item by the rest. An
/// elided index (`::`) selects every item.
pub(crate) fn depth_index(target: &Value, indices: &[Value]) -> Result<Value, QError> {
    let [at, rest @ ..] = indices else { return Ok(target.clone()) };
    if rest.is_empty() {
        return index(target, at);
    }
    if let Value::Table(_) = target {
        if matches!(at, Value::Symbol(_) | Value::Vector(Column::Symbols(_))) {
            return Err(type_err());
        }
        // Every row: index the columns.
        if matches!(at, Value::Unit) {
            return depth_index(&super::list::flip(target)?, rest);
        }
    }
    if matches!(at, Value::Unit) {
        return match target {
            Value::Dict(d) => {
                let values = items(d.values()).ok_or_else(type_err)?;
                let results = values.iter().map(|v| depth_index(v, rest)).collect::<Result<_, _>>()?;
                dict(d.keys().clone(), Value::from_items(results))
            }
            _ => {
                let all = items(target).ok_or_else(type_err)?;
                Ok(Value::from_items(all.iter().map(|v| depth_index(v, rest)).collect::<Result<_, _>>()?))
            }
        };
    }
    let selected = index(target, at)?;
    if matches!(at, Value::List(_)) && !matches!(target, Value::Dict(_)) {
        return Err(type_err());
    }
    if at.list_count().is_some() && !matches!(target, Value::Dict(d) if d.is_keyed_table()) {
        let all = items(&selected).ok_or_else(type_err)?;
        let results = all.iter().map(|v| depth_index(v, rest)).collect::<Result<_, _>>()?;
        return Ok(Value::from_items(results));
    }
    if is_atom(&selected) || matches!(selected, Value::Unit) {
        return Err(type_err());
    }
    depth_index(&selected, rest)
}

/// Store `value` at `i` in a vector, converting integers between widths.
/// Keeps a grouped attribute; other attributes are dropped.
fn set_vector_item(column: &mut Column, i: usize, value: &Value) -> Result<(), QError> {
    let attr = column.attr();
    if let (Column::Enums(domain, ordinals), Value::Symbol(symbol)) = (&mut *column, value) {
        let ordinal = domain.ordinal(*symbol)?;
        ordinals.make_mut()[i] = ordinal;
    } else if !column.set(i, value) {
        let t = column.type_code();
        if t == 1 || !num::is_int(t) { return Err(type_err()); }
        let n = as_long(value).ok_or_else(type_err)?;
        if !column.set(i, &num::atom_i(t, n)) {
            return Err(type_err());
        }
    }
    *column = column.with_attr(if attr == Attr::Grouped { Attr::Grouped } else { Attr::None });
    Ok(())
}

/// The new item for one position: the function applied to the old item
/// (`None` for a missing dictionary key) and the matching item of `y`.
pub(crate) type Update<'a> = &'a mut dyn FnMut(Option<Value>, Option<Value>) -> Result<Value, QError>;

/// The `y` item that goes with position `k` of `n` indices.
fn y_item(y: Option<&Value>, k: usize, n: usize) -> Result<Option<Value>, QError> {
    match y {
        None => Ok(None),
        Some(y) => match y.list_count() {
            Some(c) if !matches!(y, Value::Dict(_) | Value::Table(_)) => {
                if c != n { return Err(length()); }
                Ok(y.item(k))
            }
            _ => Ok(Some(y.clone())),
        },
    }
}

/// Amend a keyed table at a key: the value row is updated, or a new key
/// row added.
fn amend_keyed(d: &crate::value::Dict, at: &Value, rest: &[Value], y: Option<&Value>, f: Update) -> Result<Value, QError> {
    let (Value::Table(keys), Value::Table(values)) = (d.keys(), d.values()) else { unreachable!() };
    let names: Vec<String> = values.columns().iter().map(|(n, _)| n.clone()).collect();
    let key_names: Vec<String> = keys.columns().iter().map(|(n, _)| n.clone()).collect();
    let key = match at {
        Value::Dict(r) => Value::from_items(items(r.values()).ok_or_else(type_err)?),
        atom if is_atom(atom) => Value::from_items(vec![atom.clone()]),
        list => list.clone(),
    };
    if key.count() != key_names.len() {
        return Err(length());
    }
    let rows = row_items(keys);
    let position = position(&rows, &key);
    let old = position.map(|r| Value::row(values, Some(r)));
    let new = match old {
        Some(old) => amend(old, rest, y, f)?,
        None if rest.is_empty() => f(None, y.cloned())?,
        None => return Err(length()),
    };
    // An atom stands for the row of a one-column value table.
    let new = match new {
        Value::Dict(_) => new,
        atom if names.len() == 1 => dict(super::symbols([crate::sym::Sym::from_name_key(&names[0])]), super::list::enlist(vec![atom]))?,
        _ => return Err(type_err()),
    };
    let mut value_rows: Vec<Value> = (0..values.row_count()).map(|r| Value::row(values, Some(r))).collect();
    let mut key_rows: Vec<Value> = (0..keys.row_count()).map(|r| Value::row(keys, Some(r))).collect();
    match position {
        Some(r) => value_rows[r] = new,
        None => {
            let key_items = items(&key).ok_or_else(type_err)?;
            key_rows.push(dict(super::symbols(key_names.iter().map(|n| crate::sym::Sym::from_name_key(n))), Value::from_items(key_items))?);
            value_rows.push(new);
        }
    }
    dict(super::table_from_rows(&key_names, &key_rows)?, super::table_from_rows(&names, &value_rows)?)
}

/// Amend `x` at a path of indices, one per depth.
pub(crate) fn amend(x: Value, path: &[Value], y: Option<&Value>, f: Update) -> Result<Value, QError> {
    let [at, rest @ ..] = path else { return f(Some(x), y.cloned()) };
    if matches!(&x, Value::Dict(d) if d.attr() == Attr::Sorted) { return Err(QError::from_text("step")); }
    // Every item.
    if matches!(at, Value::Unit) {
        let all = match &x {
            Value::Dict(d) => d.keys().clone(),
            Value::Table(t) if rest.is_empty() => super::names_of(t),
            _ => Value::Vector(Column::Longs((0..x.list_count().ok_or_else(type_err)? as i64).collect())),
        };
        let mut new_path = vec![all];
        new_path.extend_from_slice(rest);
        return amend(x, &new_path, y, f);
    }
    // A compound key of a keyed table is one index.
    if let Value::Dict(d) = &x
        && d.is_keyed_table()
        && let Value::Table(keys) = d.keys()
        && keys.columns().len() > 1
        && at.list_count() == Some(keys.columns().len())
    {
        return amend_keyed(d, at, rest, y, f);
    }
    // Several indices at this depth: each in turn, with its own `y` item.
    let many = match at {
        Value::Vector(Column::Symbols(_)) if matches!(x, Value::Table(_)) && rest.is_empty() => {
            Some(items(at).expect("a list"))
        }
        Value::Vector(_) | Value::List(_) => Some(items(at).expect("a list")),
        _ => None,
    };
    if let Some(indices) = many {
        let mut x = x;
        let n = indices.len();
        for (k, i) in indices.iter().enumerate() {
            let yk = y_item(y, k, n)?;
            let mut p = vec![i.clone()];
            p.extend_from_slice(rest);
            x = amend(x, &p, yk.as_ref(), f)?;
        }
        return Ok(x);
    }
    match x {
        Value::Vector(mut column) => {
            let i = as_long(at).ok_or_else(type_err)?;
            let i = usize::try_from(i).ok().filter(|&i| i < column.len()).ok_or_else(length)?;
            let new = amend(column.item(i), rest, y, f)?;
            if !is_atom(&new) {
                return Err(type_err());
            }
            set_vector_item(&mut column, i, &new)?;
            Ok(Value::Vector(column))
        }
        Value::List(mut list) => {
            let i = as_long(at).ok_or_else(type_err)?;
            let i = usize::try_from(i).ok().filter(|&i| i < list.len()).ok_or_else(length)?;
            let slot = &mut list.make_mut()[i];
            let old = std::mem::replace(slot, Value::Unit);
            *slot = amend(old, rest, y, f)?;
            Ok(Value::List(list))
        }
        Value::Dict(d) if d.is_keyed_table() => amend_keyed(&d, at, rest, y, f),
        Value::Dict(d) if !d.is_keyed_table() => {
            let (keys, values) = (d.keys().clone(), d.values().clone());
            let key_items = items(&keys).ok_or_else(type_err)?;
            match position(&key_items, at) {
                Some(p) => {
                    let mut list = items(&values).ok_or_else(type_err)?;
                    let old = std::mem::replace(&mut list[p], Value::Unit);
                    let new = amend(old, rest, y, f)?;
                    let values = match values {
                        Value::Vector(mut c) => {
                            if set_vector_item(&mut c, p, &new).is_ok() { Value::Vector(c) } else {
                                list[p] = new;
                                Value::List(list.into())
                            }
                        }
                        _ => {
                            list[p] = new;
                            Value::List(list.into())
                        }
                    };
                    dict(keys, values)
                }
                None => {
                    if !rest.is_empty() {
                        return Err(length());
                    }
                    let new = f(None, y.cloned())?;
                    let keys = super::list::join(&keys, &Value::from_items(vec![at.clone()]))?;
                    let values = super::list::join(&values, &super::list::enlist(vec![new]))?;
                    dict(keys, values)
                }
            }
        }
        Value::Table(t) => {
            match at {
                Value::Symbol(name) => {
                    if !rest.is_empty() {
                        return Err(type_err());
                    }
                    let key = name.name_key();
                    let old = t.column(&key).ok().map(|c| Value::column(c.clone()));
                    let new = match old {
                        Some(old) => amend(old, rest, y, f)?,
                        None => f(None, y.cloned())?,
                    };
                    let new = match new {
                        Value::Vector(c) => c,
                        atom if is_atom(&atom) => Column::repeat(&atom, t.row_count()).expect("atom"),
                        _ => return Err(type_err()),
                    };
                    if new.len() != t.row_count() {
                        return Err(length());
                    }
                    let mut columns: Vec<(String, Value)> = t.columns().iter().map(|(n, c)| (n.clone(), Value::column(c.clone()))).collect();
                    match columns.iter_mut().find(|(n, _)| n == key.as_ref()) {
                        Some(slot) => slot.1 = Value::Vector(new),
                        None => columns.push((key.into_owned(), Value::Vector(new))),
                    }
                    table(columns)
                }
                atom => {
                    let r = as_long(atom).ok_or_else(type_err)?;
                    let r = usize::try_from(r).ok().filter(|&r| r < t.row_count()).ok_or_else(length)?;
                    let new = amend(Value::row(&t, Some(r)), rest, y, f)?;
                    let Value::Dict(row) = new else { return Err(type_err()) };
                    let names: Vec<Sym> = t.columns().iter().map(|(n, _)| Sym::from_name_key(n)).collect();
                    let row_keys = items(row.keys()).ok_or_else(type_err)?;
                    let row_values = items(row.values()).ok_or_else(type_err)?;
                    let mut columns: Vec<(String, Value)> = Vec::new();
                    /*
                     * The callback has returned, so consume this intermediate
                     * table. Subsequent ordered edits normally own the result.
                     * An external alias still forces the original COW detach.
                     */
                    let owned = Arc::unwrap_or_clone(t).into_columns();
                    for (name, (_, mut column)) in names.iter().zip(owned) {
                        if let Some(p) = position(&row_keys, &Value::Symbol(*name)) {
                            set_vector_item(&mut column, r, &row_values[p])?;
                        }
                        columns.push((name.name_key().into_owned(), Value::Vector(column)));
                    }
                    table(columns)
                }
            }
        }
        _ => Err(type_err()),
    }
}
