//! Table shape verbs (`meta`, `keys`, `xkey`, `xcol`, `xcols`) and q's
//! rules for fitting inserted or upserted rows to a table's columns.
use super::{dict, length, type_err};
use crate::{
    Column, Table,
    error::{ErrorKind, QError},
    sym::Sym,
    value::{Dict, Value},
};
use std::sync::Arc;

fn other(text: &str) -> QError {
    QError::with_text(ErrorKind::Other, text)
}

fn mismatch() -> QError {
    other("mismatch")
}

/// The type letter of a vector type, as `meta` and `.Q.ty` show it.
fn letter(code: i16) -> u8 {
    const LETTERS: &[u8; 20] = b" bg xhijefcspmdznuvt";
    match code {
        20..=76 => b's',
        0..=19 => LETTERS[code as usize],
        _ => b' ',
    }
}

/// `meta`'s type letter for a column: a vector's own letter; for a general
/// column the upper-case letter of its first item's type, or a space when
/// that item is not a vector.
pub(crate) fn column_letter(column: &Column) -> u8 {
    match column {
        Column::Mixed(items) => match items.first() {
            Some(Value::Vector(c)) => letter(c.type_code()).to_ascii_uppercase(),
            _ => b' ',
        },
        column => letter(column.type_code()),
    }
}

/// A simple table's columns, or a keyed table's key and value columns
/// together with the number of key columns.
pub(super) fn columns_of(x: &Value) -> Result<(Vec<(String, Column)>, usize), QError> {
    match x {
        Value::Table(t) => Ok((t.columns().to_vec(), 0)),
        Value::Dict(d) if d.is_keyed_table() => Ok(dict_columns(d)),
        _ => Err(type_err()),
    }
}

/// A keyed table's key and value columns, and the number of key columns.
fn dict_columns(d: &Dict) -> (Vec<(String, Column)>, usize) {
    let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!("a keyed table") };
    (k.columns().iter().chain(v.columns()).cloned().collect(), k.columns().len())
}

fn simple(columns: Vec<(String, Column)>) -> Result<Value, QError> {
    Table::new(columns).map(|t| Value::Table(Arc::new(t))).map_err(|_| length())
}

/// A table keyed by its first `keys` columns; simple when `keys` is 0.
fn keyed(mut columns: Vec<(String, Column)>, keys: usize) -> Result<Value, QError> {
    if keys == 0 {
        return simple(columns);
    }
    let values = columns.split_off(keys);
    dict(simple(columns)?, simple(values)?)
}

/// `meta`: a keyed table of column name to type letter, foreign key and
/// attribute.
pub(crate) fn meta(x: &Value) -> Result<Value, QError> {
    meta_with_foreign(x, |_| false, false)
}

pub(crate) fn meta_with_foreign(x: &Value, is_keyed: impl FnMut(Sym) -> bool, foreign_only: bool) -> Result<Value, QError> {
    let (columns, _) = columns_of(x)?;
    column_metadata(&columns, is_keyed, foreign_only)
}

pub(crate) fn column_metadata(columns: &[(String, Column)], mut is_keyed: impl FnMut(Sym) -> bool, foreign_only: bool) -> Result<Value, QError> {
    let (mut names, mut foreign) = (Vec::new(), Vec::new());
    let (mut letters, mut attrs) = (Vec::new(), Vec::new());
    for (name, column) in columns {
        let target = match column {
            Column::Enums(domain, _) if is_keyed(domain.name) => Some(domain.name),
            _ => None,
        };
        if !foreign_only || target.is_some() {
            names.push(Sym::from_name_key(name));
            foreign.push(target.unwrap_or_else(|| Sym::new("")));
            if !foreign_only {
                letters.push(column_letter(column));
                attrs.push(Sym::new(column.attr().letter()));
            }
        }
    }
    if foreign_only { return dict(super::symbols(names), super::symbols(foreign)); }
    let keys = simple(vec![("c".into(), Column::Symbols(names.into()))])?;
    let values = simple(vec![
        ("t".into(), Column::Chars(letters.into())),
        ("f".into(), Column::Symbols(foreign.into())),
        ("a".into(), Column::Symbols(attrs.into())),
    ])?;
    dict(keys, values)
}

/// Extend the left table's schema, taking each missing column's type from
/// the right table. The order and contents of the left columns are preserved.
pub(crate) fn append_null_columns(left: &Value, right: &Value) -> Result<Value, QError> {
    let (Value::Table(left), Value::Table(right)) = (left, right) else { return Err(type_err()); };
    let mut columns = left.columns().to_vec();
    for (name, column) in right.columns() {
        if left.column(name).is_err() {
            let item = column.null_item();
            let added = if column.type_code() == 0 { Column::Mixed(vec![item; left.row_count()].into()) }
                else { Column::repeat(&item, left.row_count()).ok_or_else(type_err)? };
            columns.push((name.clone(), added));
        }
    }
    Ok(Value::Table(Arc::new(Table::with_any_names(columns).map_err(|_| length())?)))
}

/// `keys`: the key column names of a keyed table; none for a simple one.
pub(crate) fn keys(x: &Value) -> Result<Value, QError> {
    let (columns, keys) = columns_of(x)?;
    Ok(Value::Vector(Column::Symbols(columns[..keys].iter().map(|(n, _)| Sym::from_name_key(n)).collect())))
}

/// Column names given as a symbol, a symbol vector or an empty list.
fn names(x: &Value) -> Result<Vec<String>, QError> {
    match x {
        Value::Symbol(s) => Ok(vec![s.name_key().into_owned()]),
        Value::Vector(Column::Symbols(v)) => Ok(v.iter().map(|s| s.name_key().into_owned()).collect()),
        Value::List(items) if items.is_empty() => Ok(Vec::new()),
        _ => Err(type_err()),
    }
}

/// `x xkey t`: key `t` by the columns `x`, in that order.
pub(crate) fn xkey(x: &Value, t: &Value) -> Result<Value, QError> {
    let wanted = names(x)?;
    let (mut columns, _) = columns_of(t)?;
    let mut keyed_columns = Vec::with_capacity(wanted.len());
    for name in &wanted {
        let at = columns.iter().position(|(n, _)| n == name).ok_or_else(|| other(&Sym::from_name_key(name).to_str_lossy()))?;
        keyed_columns.push(columns.remove(at));
    }
    let keys = keyed_columns.len();
    keyed_columns.extend(columns);
    keyed(keyed_columns, keys)
}

/// `x xcol t`: rename the first columns, or rename by a dictionary.
pub(crate) fn xcol(x: &Value, t: &Value) -> Result<Value, QError> {
    let (mut columns, keys) = columns_of(t)?;
    match x {
        Value::Dict(d) => {
            let (from, to) = (names(d.keys())?, names(d.values())?);
            if from.len() != to.len() {
                return Err(length());
            }
            for (name, _) in &mut columns {
                if let Some(i) = from.iter().position(|f| f == name) {
                    *name = to[i].clone();
                }
            }
        }
        x => {
            let to = names(x)?;
            if to.len() > columns.len() {
                return Err(length());
            }
            for ((name, _), new) in columns.iter_mut().zip(to) {
                *name = new;
            }
        }
    }
    keyed(columns, keys)
}

/// `x xcols t`: move the columns `x` to the front.
pub(crate) fn xcols(x: &Value, t: &Value) -> Result<Value, QError> {
    let wanted = names(x)?;
    let (mut columns, keys) = columns_of(t)?;
    if keys > 0 {
        return Err(length());
    }
    let mut front = Vec::with_capacity(columns.len());
    for name in &wanted {
        let at = columns.iter().position(|(n, _)| n == name).ok_or_else(|| other(&Sym::from_name_key(name).to_str_lossy()))?;
        front.push(columns.remove(at));
    }
    front.extend(columns);
    simple(front)
}

/// Whether `x` is a value one row contributes to a typed column: an atom.
fn is_atom(x: &Value) -> bool {
    x.is_atom()
}

/// Convert an incoming column to the type of the column it extends, as
/// q's insert does: integers widen or narrow to a numeric column, symbols
/// enumerate against an enumerated column's domain.
fn convert(existing: &Column, incoming: Column) -> Result<Column, QError> {
    use Column as C;
    if std::mem::discriminant(existing) == std::mem::discriminant(&incoming) {
        return match (existing, incoming) {
            (C::Enums(d, _), C::Enums(e, v)) if d != &e => {
                let symbols: Vec<Sym> = v.iter().map(|&i| e.resolve(i)).collect();
                enumerate(d, &symbols)
            }
            (_, incoming) => Ok(incoming),
        };
    }
    let integral = |c: &Column| matches!(c, C::Shorts(_) | C::Ints(_) | C::Longs(_));
    let target = match existing {
        C::Shorts(_) => b'h',
        C::Ints(_) => b'i',
        C::Longs(_) => b'j',
        C::Reals(_) => b'e',
        C::Floats(_) => b'f',
        C::Enums(domain, _) => {
            let C::Symbols(symbols) = incoming else { return Err(type_err()) };
            return enumerate(domain, &symbols);
        }
        _ => return Err(type_err()),
    };
    if !(integral(&incoming) || matches!(incoming, C::Reals(_)) && target == b'f') {
        return Err(type_err());
    }
    let cast = super::dyad(crate::value::Builtin::Cast, &Value::Char(target), &Value::Vector(incoming))?;
    match cast {
        Value::Vector(column) => Ok(column),
        _ => Err(type_err()),
    }
}

fn enumerate(domain: &Arc<crate::value::Domain>, symbols: &[Sym]) -> Result<Column, QError> {
    Ok(Column::Enums(Arc::clone(domain), enum_indices(domain, symbols)?.into()))
}

/// Table insert and qSQL update both reserve the null index for the empty
/// symbol. Locate each remaining byte-exact symbol at its first domain position.
pub(crate) fn enum_indices(domain: &crate::Domain, symbols: &[Sym]) -> Result<Vec<i32>, QError> {
    domain.symbol_indices(symbols, crate::value::EmptySymbol::Null)
}

/// The incoming values for one column, fitted to it: `n` rows, one value
/// each when `single`.
fn fit(existing: &Column, empty: bool, value: Value, n: usize, single: bool, mode: WriteMode) -> Result<Column, QError> {
    if let Column::Mixed(_) = existing {
        if single {
            return Ok(match Column::singleton(&value) {
                Some(column) if empty => column,
                _ => Column::Mixed(vec![value].into()),
            });
        }
        let items = super::items(&value).filter(|items| items.len() == n).ok_or_else(length)?;
        return Ok(if empty { Column::from_values(items) } else { Column::Mixed(items.into()) });
    }
    let incoming = if single {
        Column::singleton(&value).ok_or_else(type_err)?
    } else {
        let column = Column::of_list(value).ok_or_else(length)?;
        if column.len() != n {
            return Err(length());
        }
        match column {
            Column::Mixed(items) => Column::from_atoms(&items).ok_or_else(type_err)?,
            column => column,
        }
    };
    if mode == WriteMode::Append && existing.type_code() != incoming.type_code() {
        return match (existing, incoming) {
            (Column::Enums(domain, _), Column::Symbols(values)) => enumerate(domain, &values),
            (Column::Symbols(_), Column::Enums(domain, indices)) => Ok(Column::Symbols(
                indices.iter().map(|i| domain.resolve(*i)).collect())),
            _ => Err(type_err()),
        };
    }
    convert(existing, incoming)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode { Append, Upsert }

/// Fit a row or batch to the columns of `target`, giving a table of new
/// rows with `target`'s column names and order. `target` has a row count
/// of `rows`; an empty general column takes the type of what arrives.
///
/// A row is a list with one item per column, an atom for a one-column
/// table, or a dictionary from column names. A batch is a table, or a list
/// whose items are lists of the same length. Columns a dictionary or table
/// leaves out are filled with nulls; columns it adds are a `'mismatch`.
pub(crate) fn conform(target: &[(String, Column)], rows: usize, incoming: Value) -> Result<Table, QError> {
    conform_given(target, rows, incoming, WriteMode::Upsert).map(|(table, _)| table)
}

/// [`conform`], with which columns the incoming rows gave values for.
fn conform_given(target: &[(String, Column)], rows: usize, incoming: Value, mode: WriteMode) -> Result<(Table, Vec<bool>), QError> {
    let width = target.len();
    let by_name = |names: Vec<String>, values: Vec<Value>| -> Result<Vec<Option<Value>>, QError> {
        let mut slots = vec![None; width];
        for (name, value) in names.into_iter().zip(values) {
            let at = target.iter().position(|(n, _)| *n == name).ok_or_else(mismatch)?;
            slots[at] = Some(value);
        }
        Ok(slots)
    };
    let slots: Vec<Option<Value>> = match incoming {
        Value::Table(t) => by_name(
            t.columns().iter().map(|(n, _)| n.clone()).collect(),
            t.columns().iter().map(|(_, c)| Value::column(c.clone())).collect(),
        )?,
        Value::Dict(d) if d.is_keyed_table() => {
            let (columns, _) = dict_columns(&d);
            by_name(columns.iter().map(|(n, _)| n.clone()).collect(), columns.into_iter().map(|(_, c)| Value::column(c)).collect())?
        }
        Value::Dict(d) => {
            let names = names(d.keys())?;
            let values = super::items(d.values()).ok_or_else(type_err)?;
            if names.len() != values.len() {
                return Err(length());
            }
            by_name(names, values)?
        }
        row => {
            let items = match row.list_count() {
                Some(n) if n == width && !(width == 1 && matches!(row, Value::List(_)) && n != 1) => {
                    super::items(&row).expect("a list")
                }
                _ if width == 1 => vec![row],
                _ => return Err(length()),
            };
            items.into_iter().map(Some).collect()
        }
    };
    /*
     * One row when the typed columns get atoms; otherwise as many rows as
     * their lists hold. General columns take any value for one row.
     */
    let typed: Vec<&Value> = target.iter().zip(&slots)
        .filter(|((_, c), _)| !matches!(c, Column::Mixed(_)))
        .filter_map(|(_, v)| v.as_ref()).collect();
    let present: Vec<&Value> = slots.iter().flatten().collect();
    let single = if typed.is_empty() { present.is_empty() || present.iter().any(|v| is_atom(v)) } else { typed.iter().all(|v| is_atom(v)) };
    let n = if single { 1 } else {
        typed.iter().chain(&present).find_map(|v| v.list_count()).unwrap_or(1)
    };
    let given: Vec<bool> = slots.iter().map(Option::is_some).collect();
    let columns = target.iter().zip(slots).map(|((name, existing), value)| {
        let column = match value {
            Some(value) => fit(existing, rows == 0, value, n, single, mode)?,
            None => Column::repeat(&existing.null_item(), n).unwrap_or_else(|| Column::Mixed(vec![existing.null_item(); n].into())),
        };
        Ok((name.clone(), column))
    }).collect::<Result<Vec<_>, QError>>()?;
    Ok((Table::new(columns).map_err(|_| length())?, given))
}

/// Append `batch` to columns that it was conformed to. An empty general
/// column takes the batch's type.
pub(crate) fn appended(target: &[(String, Column)], batch: Table) -> Result<Vec<(String, Column)>, QError> {
    target.iter().zip(batch.columns()).map(|((name, existing), (_, incoming))| {
        let column = match existing {
            Column::Mixed(items) if items.is_empty() => incoming.clone(),
            Column::Mixed(_) => {
                let mut joined = existing.clone();
                let incoming = match incoming {
                    Column::Mixed(items) => Column::Mixed(items.clone()),
                    typed => Column::Mixed((0..typed.len()).map(|i| typed.item(i)).collect()),
                };
                joined.extend(incoming).map_err(|_| type_err())?;
                joined
            }
            _ => {
                let mut joined = existing.clone();
                joined.extend(incoming.clone()).map_err(|_| type_err())?;
                joined
            }
        };
        Ok((name.clone(), column))
    }).collect()
}

/// The row positions of each key of `incoming` in `keys`, using a column-wise
/// hash index so keyed `upsert` and `insert` scale linearly with key count.
fn key_positions(keys: &Table, incoming: &Table) -> Vec<Option<usize>> {
    let kcols: Vec<&Column> = keys.columns().iter().map(|(_, c)| c).collect();
    let icols: Vec<&Column> = incoming.columns().iter().map(|(_, c)| c).collect();
    if kcols.len() != icols.len() {
        return vec![None; incoming.row_count()];
    }
    super::order::first_row_positions(&kcols, keys.row_count(), &icols, incoming.row_count())
}

/// Append assignment consumes positional batches as records. The shared
/// upsert normalizer expects columns, so transpose only explicit row lists.
pub(crate) fn append_records(target: &Value, mut data: Value) -> Result<Value, QError> {
    let columns = match target {
        Value::Table(t) => std::borrow::Cow::Borrowed(t.columns()),
        Value::Dict(d) if d.is_keyed_table() => std::borrow::Cow::Owned(dict_columns(d).0),
        _ => return Err(type_err()),
    };
    if let Value::Enum(domain, index) = &data
        && let [(name, Column::Longs(_))] = &columns[..]
        && domain.name.name_key().as_ref() == name {
        data = Value::Long(if *index == i32::MIN { i64::MIN } else { i64::from(*index) });
    }
    if let Value::List(records) = &data && !records.is_empty()
        && records.iter().all(|row| matches!(row, Value::List(_) | Value::Vector(_))
            && row.list_count() == Some(columns.len()))
    {
        let mut transposed: Vec<_> = (0..columns.len()).map(|_| Vec::with_capacity(records.len())).collect();
        for row in records.iter() {
            for (i, column) in transposed.iter_mut().enumerate() {
                column.push(row.item(i).ok_or_else(length)?);
            }
        }
        let batch = columns.iter().zip(transposed).map(|((name, _), items)| {
            (name.clone(), Column::from_values(items))
        }).collect();
        data = simple(batch)?;
    }
    match target {
        Value::Table(t) => {
            let (batch, _) = conform_given(t.columns(), t.row_count(), data, WriteMode::Append)?;
            simple(appended(t.columns(), batch)?)
        }
        Value::Dict(d) if d.is_keyed_table() => upsert_keyed(d, data, WriteMode::Append),
        _ => Err(type_err()),
    }
}

/// `t upsert rows` on a table value: append to a simple table; on a keyed
/// table, replace rows whose key exists and append the others.
pub(crate) fn upsert(t: &Value, incoming: Value) -> Result<Value, QError> {
    match t {
        Value::Dict(d) if d.attr() == crate::Attr::Sorted => Err(QError::from_text("step")),
        Value::Table(table) => {
            let batch = conform(table.columns(), table.row_count(), incoming)?;
            simple(appended(table.columns(), batch)?)
        }
        Value::Dict(d) if d.is_keyed_table() => upsert_keyed(d, incoming, WriteMode::Upsert),
        _ => Err(type_err()),
    }
}

fn upsert_keyed(d: &Dict, incoming: Value, mode: WriteMode) -> Result<Value, QError> {
    let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
    let (columns, keys) = dict_columns(d);
    let (batch, given) = conform_given(&columns, k.row_count(), incoming, mode)?;
    let (batch_keys, batch_values) = split(&batch, keys)?;
    let positions = key_positions(k, &batch_keys);
    let mut values: Vec<(String, Column)> = v.columns().to_vec();
    let mut fresh = Vec::new();
    for (row, at) in positions.iter().enumerate() {
        match at {
            Some(at) => {
                // Columns the rows leave out keep their values.
                let replaced = values.iter_mut().zip(batch_values.columns()).zip(&given[keys..]).filter(|(_, g)| **g);
                for (((_, column), (_, new)), _) in replaced {
                    let item = new.item(row);
                    if !column.set(*at, &item) {
                        let mut items: Vec<Value> = (0..column.len()).map(|i| column.item(i)).collect();
                        items[*at] = item;
                        *column = Column::from_values(items);
                    }
                }
            }
            None => fresh.push(row),
        }
    }
    if fresh.is_empty() {
        let unchanged = |columns: &[(String, Column)], incoming: &Table| {
            columns.iter().zip(incoming.columns()).map(|((name, existing), (_, add))| {
                if !existing.same_type(add) { return None; }
                Some((name.clone(), existing.fork_unattributed()?))
            }).collect::<Option<Vec<_>>>()
        };
        if let (Some(new_keys), Some(unchanged_values)) =
            (unchanged(k.columns(), &batch_keys), unchanged(&values, &batch_values))
        {
            return dict(simple(new_keys)?, simple(unchanged_values)?);
        }
    }
    let added = batch.select_rows(&fresh);
    let (added_keys, added_values) = split(&added, keys)?;
    let new_keys = appended(k.columns(), added_keys)?;
    let new_values = appended(&values, added_values)?;
    values = new_values;
    dict(simple(new_keys)?, simple(values)?)
}

/// A table's first `keys` columns and the rest, as two tables.
pub(crate) fn split(table: &Table, keys: usize) -> Result<(Table, Table), QError> {
    let mut columns = table.columns().to_vec();
    let values = columns.split_off(keys);
    Ok((Table::new(columns).map_err(|_| length())?, Table::new(values).map_err(|_| length())?))
}

/// `insert` into a keyed table: no incoming key may exist already.
pub(crate) fn insert_keyed(d: &Dict, incoming: Value) -> Result<(Value, usize, usize), QError> {
    let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
    let (columns, keys) = dict_columns(d);
    let batch = conform(&columns, k.row_count(), incoming)?;
    let (batch_keys, batch_values) = split(&batch, keys)?;
    if key_positions(k, &batch_keys).iter().any(Option::is_some) {
        return Err(other("insert"));
    }
    let start = k.row_count();
    let added = batch.row_count();
    let value = dict(simple(appended(k.columns(), batch_keys)?)?, simple(appended(v.columns(), batch_values)?)?)?;
    Ok((value, start, added))
}

/// `delimiter 0: table`: a header line of column names, then one line per
/// row. Nulls are empty and dates use dashes. A column of anything but
/// atoms or strings is a `'type`.
pub(crate) fn prepare_text(delimiter: &Value, t: &Value) -> Result<Value, QError> {
    let separator: Vec<u8> = match delimiter {
        Value::Char(c) => vec![*c],
        Value::Vector(Column::Chars(c)) => c.to_vec(),
        _ => return Err(type_err()),
    };
    let (columns, _) = match t {
        Value::Table(_) => columns_of(t)?,
        Value::Dict(d) if d.is_keyed_table() => dict_columns(d),
        _ => return Err(type_err()),
    };
    let cell = |column: &Column, row: usize| -> Result<Vec<u8>, QError> {
        let item = column.item(row);
        match &item {
            Value::Vector(Column::Chars(text)) => return Ok(text.to_vec()),
            Value::Char(c) if !matches!(column, Column::Mixed(_)) => return Ok(vec![*c]),
            item if !item.is_atom() || matches!(column, Column::Mixed(_)) => return Err(type_err()),
            _ => {}
        }
        if super::atom_is_null(&item) {
            return Ok(Vec::new());
        }
        let text = crate::value::atom_body(&item);
        Ok(match item {
            Value::Date(_) | Value::Month(_) | Value::Timestamp(_) | Value::Datetime(_) => {
                let date_end = text.find(['D', 'T']).unwrap_or(text.len());
                text[..date_end].replace('.', "-").into_bytes().into_iter().chain(text[date_end..].bytes()).collect()
            }
            _ => text.into_bytes(),
        })
    };
    let rows = columns.first().map_or(0, |(_, c)| c.len());
    let mut lines = Vec::with_capacity(rows + 1);
    lines.push(columns.iter().map(|(n, _)| Sym::from_name_key(n).as_bytes().to_vec()).collect::<Vec<_>>().join(&separator[..]));
    for row in 0..rows {
        let cells = columns.iter().map(|(_, c)| cell(c, row)).collect::<Result<Vec<_>, _>>()?;
        lines.push(cells.join(&separator[..]));
    }
    Ok(Value::List(lines.into_iter().map(|l| Value::Vector(Column::Chars(l.into()))).collect()))
}

/// `cols xgroup t`: group rows of `t` by columns `cols` in first-occurrence
/// order, returning a keyed table whose non-key columns hold per-group lists.
pub(crate) fn xgroup(x: &Value, t: &Value) -> Result<Value, QError> {
    let wanted = names(x)?;
    if wanted.is_empty() {
        return Err(length());
    }
    let (columns, _) = columns_of(t)?;
    let table = Table::with_any_names(columns).map_err(|_| length())?;
    let mut key_cols = Vec::with_capacity(wanted.len());
    for name in &wanted {
        let col = table.column(name).map_err(|_| other(&Sym::from_name_key(name).to_str_lossy()))?;
        key_cols.push((name.clone(), col));
    }
    let key_refs: Vec<&Column> = key_cols.iter().map(|(_, c)| *c).collect();
    let groups = super::order::columns_groups(&key_refs, table.row_count());
    let reps: Vec<usize> = groups.iter().map(|(rep, _)| *rep).collect();
    let out_keys: Vec<(String, Column)> = key_cols.iter()
        .map(|(n, c)| (n.clone(), c.select_rows(&reps)))
        .collect();
    let mut out_vals: Vec<(String, Column)> = Vec::new();
    for (name, col) in table.columns() {
        if wanted.contains(name) {
            continue;
        }
        let grouped_items: Vec<Value> = groups.iter()
            .map(|(_, members)| Value::column(col.select_rows(members)))
            .collect();
        out_vals.push((name.clone(), Column::Mixed(grouped_items.into())));
    }
    if out_vals.is_empty() {
        return Err(length());
    }
    dict(
        Value::Table(Arc::new(Table::with_any_names(out_keys).map_err(|_| length())?)),
        Value::Table(Arc::new(Table::with_any_names(out_vals).map_err(|_| length())?)),
    )
}

/// `ungroup t`: flatten nested list columns of a simple or keyed table,
/// repeating atom cells to match each row's list length.
pub(crate) fn ungroup(x: &Value) -> Result<Value, QError> {
    let (columns, _) = columns_of(x)?;
    let rows = columns.first().map_or(0, |(_, c)| c.len());
    let mut widths: Vec<usize> = Vec::with_capacity(rows);
    for r in 0..rows {
        let mut width: Option<usize> = None;
        for (_, col) in &columns {
            if let Column::Mixed(items) = col
                && let Some(n) = items[r].list_count()
            {
                match width {
                    None => width = Some(n),
                    Some(prev) if prev == n => {}
                    Some(_) => return Err(length()),
                }
            }
        }
        widths.push(width.unwrap_or(1));
    }
    let total: usize = widths.iter().sum();
    let mut out_cols = Vec::with_capacity(columns.len());
    for (name, col) in columns {
        let new_col = match col {
            Column::Mixed(items) => {
                if total == 0 {
                    // Preserve empty typed vector prototype if all rows held typed vectors of one type.
                    let proto = items.first().and_then(|v| match v {
                        Value::Vector(c) => Some(c.select_rows(&[])),
                        _ => None,
                    });
                    proto.unwrap_or_else(|| Column::Mixed(Vec::new().into()))
                } else {
                    let mut flat = Vec::with_capacity(total);
                    for (r, &k) in widths.iter().enumerate() {
                        match &items[r] {
                            Value::Vector(c) => {
                                for j in 0..c.len() { flat.push(c.item(j)); }
                            }
                            Value::List(sub) => {
                                flat.extend(sub.iter().cloned());
                            }
                            atom => {
                                for _ in 0..k { flat.push(atom.clone()); }
                            }
                        }
                    }
                    Column::from_values(flat)
                }
            }
            typed => {
                let mut indices = Vec::with_capacity(total);
                for (r, &k) in widths.iter().enumerate() {
                    for _ in 0..k { indices.push(r); }
                }
                typed.select_rows(&indices)
            }
        };
        out_cols.push((name, new_col));
    }
    Ok(Value::Table(Arc::new(Table::with_any_names(out_cols).map_err(|_| length())?)))
}
