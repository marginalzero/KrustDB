//! Relational and temporal joins: `lj`, `ljf`, `ij`, `ijf`, `pj`, `uj`, `ej`,
//! `aj`, `aj0`, `asof`, `wj`, and `wj1`.
mod ordered;
mod positions;
use super::{atom_is_null, dict, dyad, items, length, order, type_err};
use crate::{
    Column, Table,
    error::{ErrorKind, QError},
    items::Attr,
    sym::Sym,
    value::{Builtin, Value},
};
use positions::Positions;
use std::{
    cmp::Ordering,
    collections::HashMap,
    sync::Arc,
};

fn missing_col(name: &str) -> QError {
    QError::with_text(ErrorKind::Other, Sym::from_name_key(name).to_str_lossy().into_owned())
}

type NamedCols = Vec<(String, Column)>;

fn unkey(x: &Value) -> Result<(usize, NamedCols), QError> {
    match x {
        Value::Table(t) => Ok((0, t.columns().to_vec())),
        Value::Dict(d) if d.is_keyed_table() => {
            let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
            let mut cols = k.columns().to_vec();
            cols.extend(v.columns().iter().cloned());
            Ok((k.columns().len(), cols))
        }
        _ => Err(type_err()),
    }
}

fn rekey(cols: Vec<(String, Column)>, key_count: usize) -> Result<Value, QError> {
    if key_count == 0 {
        return Ok(Value::Table(Arc::new(Table::with_any_names(cols).map_err(|_| length())?)));
    }
    let mut keys = cols;
    let vals = keys.split_off(key_count);
    dict(
        Value::Table(Arc::new(Table::with_any_names(keys).map_err(|_| length())?)),
        Value::Table(Arc::new(Table::with_any_names(vals).map_err(|_| length())?)),
    )
}

fn keyed_parts(x: &Value) -> Result<(&Table, &Table), QError> {
    let Value::Dict(d) = x else { return Err(type_err()) };
    if !d.is_keyed_table() {
        return Err(type_err());
    }
    let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
    Ok((k, v))
}

fn col_names(x: &Value) -> Result<Vec<String>, QError> {
    match x {
        Value::Symbol(s) => Ok(vec![s.name_key().into_owned()]),
        Value::Vector(Column::Symbols(v)) => Ok(v.iter().map(|s| s.name_key().into_owned()).collect()),
        _ => Err(type_err()),
    }
}

fn is_null_for_fill(col: &Column, row: usize) -> bool {
    match col {
        Column::Mixed(items) => match &items[row] {
            Value::List(l) => l.is_empty(),
            atom if atom.is_atom() => atom_is_null(atom),
            _ => false,
        },
        _ => atom_is_null(&col.item(row)),
    }
}

/// Build a hash index over `right_keys` mapping each key row to its first index
/// in `right_keys`, then look up each row of `left_keys`.
pub(crate) fn match_first_positions(left_keys: &[&Column], left_len: usize, right_keys: &[&Column], right_len: usize) -> Result<Vec<Option<usize>>, QError> {
    for (l, r) in left_keys.iter().zip(right_keys) {
        if !order::columns_compatible(l, r) {
            return Err(type_err());
        }
    }
    Ok(order::first_row_positions(right_keys, right_len, left_keys, left_len))
}

/// Build a hash index mapping each distinct key row of `right_keys` to ALL its
/// row indices (in right-table order).
fn index_all_positions(right_keys: &[&Column], right_len: usize) -> HashMap<u64, Vec<Vec<usize>>> {
    let mut index: HashMap<u64, Vec<Vec<usize>>> = HashMap::with_capacity(right_len);
    for r in 0..right_len {
        let h = order::hash_table_row(right_keys, r);
        let groups = index.entry(h).or_default();
        if let Some(group) = groups.iter_mut().find(|g| order::same_table_row(right_keys, g[0], r)) {
            group.push(r);
        } else {
            groups.push(vec![r]);
        }
    }
    index
}

fn lookup_all<'a>(
    index: &'a HashMap<u64, Vec<Vec<usize>>>,
    left_keys: &[&Column],
    lrow: usize,
    right_keys: &[&Column],
) -> &'a [usize] {
    let h = order::hash_table_row(left_keys, lrow);
    index.get(&h)
        .and_then(|groups| groups.iter().find(|g| order::same_table_row_across(left_keys, lrow, right_keys, g[0])))
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// Combine an existing left column with a right column for matched rows.
fn merge_column_lj(
    lcol: &Column,
    rcol: &Column,
    matches: &[Option<usize>],
    overwrite_nulls: bool,
) -> Result<Column, QError> {
    if !matches!(lcol, Column::Mixed(_)) && !matches!(rcol, Column::Mixed(_)) && !order::columns_compatible(lcol, rcol) {
        return Err(type_err());
    }
    // If both are Enum with different domains, or Symbol + Enum, resolve to Symbols.
    let mut out = match (lcol, rcol) {
        (Column::Enums(dl, _), Column::Enums(dr, _)) if dl != dr => lcol.resolved(),
        (Column::Enums(..), Column::Symbols(_)) | (Column::Symbols(_), Column::Enums(..)) => lcol.resolved(),
        (Column::Mixed(_), _) => lcol.with_attr(Attr::None),
        (_, Column::Mixed(_)) => Column::Mixed((0..lcol.len()).map(|i| lcol.item(i)).collect()),
        _ => lcol.with_attr(Attr::None),
    };
    let r_resolved = match (&out, rcol) {
        (Column::Symbols(_), Column::Enums(..)) => Some(rcol.resolved()),
        _ => None,
    };
    let rsrc = r_resolved.as_ref().unwrap_or(rcol);
    fn merge_typed<T: Copy + Send + Sync>(
        dst: &mut [T],
        src: &[T],
        matches: &[Option<usize>],
        overwrite_nulls: bool,
        is_null: impl Fn(T) -> bool + Sync,
    ) {
        if overwrite_nulls {
            for (slot, &m) in dst.iter_mut().zip(matches) {
                if let Some(r) = m {
                    *slot = src[r];
                }
            }
        } else {
            for (slot, &m) in dst.iter_mut().zip(matches) {
                if let Some(r) = m {
                    let v = src[r];
                    if !is_null(v) {
                        *slot = v;
                    }
                }
            }
        }
    }
    macro_rules! fast_merge {
        ($($tag:ident => $null:expr),* $(,)?) => {
            match (&mut out, rsrc) {
                $((Column::$tag(dst), Column::$tag(src)) => {
                    merge_typed(dst.make_mut(), src, matches, overwrite_nulls, $null);
                    return Ok(out);
                })*
                _ => {}
            }
        };
    }
    fast_merge! {
        Bools => |_| false,
        Bytes => |_| false,
        Chars => |c| c == b' ',
        Shorts => |n| n == i16::MIN,
        Ints => |n| n == i32::MIN,
        Months => |n| n == i32::MIN,
        Dates => |n| n == i32::MIN,
        Minutes => |n| n == i32::MIN,
        Seconds => |n| n == i32::MIN,
        Times => |n| n == i32::MIN,
        Longs => |n| n == i64::MIN,
        Timestamps => |n| n == i64::MIN,
        Timespans => |n| n == i64::MIN,
        Reals => |f: f32| f.is_nan(),
        Floats => |f: f64| f.is_nan(),
        Datetimes => |f: f64| f.is_nan(),
        Symbols => |s: Sym| s.is_null(),
        Guids => |g| g == [0; 16],
    }
    for (row, matched) in matches.iter().enumerate() {
        let Some(r) = matched else { continue };
        if !overwrite_nulls && is_null_for_fill(rsrc, *r) {
            continue;
        }
        let item = rsrc.item(*r);
        if !out.set(row, &item) {
            return Err(type_err());
        }
    }
    Ok(out)
}

/// Build a new column from `rcol` indexed by `matches`, filling `None` with `rcol.null_item()`.
fn pick_column_nullable(rcol: &Column, matches: &[Option<usize>]) -> Result<Column, QError> {
    fn gather_nullable<T: Copy + Send + Sync>(
        src: &[T],
        matches: &[Option<usize>],
        null: T,
    ) -> crate::Items<T> {
        let len = matches.len();
        let threads = crate::pool::query_threads(0);
        if threads <= 1 || len < 131_072 {
            return matches
                .iter()
                .map(|&m| match m {
                    Some(r) => src[r],
                    None => null,
                })
                .collect();
        }
        struct MutPtr<T>(*mut T);
        impl<T> MutPtr<T> {
            #[inline]
            fn ptr(&self) -> *mut T {
                self.0
            }
        }
        unsafe impl<T: Send> Send for MutPtr<T> {}
        unsafe impl<T: Send> Sync for MutPtr<T> {}
        let mut out: Vec<T> = Vec::with_capacity(len);
        let dst = MutPtr(out.as_mut_ptr());
        let n_threads = threads.min(len / 65_536).max(1);
        let step = (len.div_ceil(n_threads) + 127) & !127;
        crate::pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(len);
            let end = (start + step).min(len);
            let base = dst.ptr();
            for (offset, &m) in matches[start..end].iter().enumerate() {
                let v = match m {
                    Some(r) => src[r],
                    None => null,
                };
                unsafe { base.add(start + offset).write(v); }
            }
        });
        unsafe { out.set_len(len); }
        out.into()
    }

    macro_rules! fast_pick {
        ($($tag:ident => $null:expr),* $(,)?) => {
            match rcol {
                $(Column::$tag(src) => return Ok(Column::$tag(gather_nullable(src, matches, $null))),)*
                Column::Enums(domain, src) => {
                    return Ok(Column::Enums(
                        Arc::clone(domain),
                        gather_nullable(src, matches, i32::MIN),
                    ));
                }
                _ => {}
            }
        };
    }
    fast_pick! {
        Bools => false,
        Guids => [0; 16],
        Bytes => 0,
        Shorts => i16::MIN,
        Ints => i32::MIN,
        Longs => i64::MIN,
        Reals => f32::NAN,
        Floats => f64::NAN,
        Chars => b' ',
        Symbols => Sym::new(""),
        Timestamps => i64::MIN,
        Months => i32::MIN,
        Dates => i32::MIN,
        Datetimes => f64::NAN,
        Timespans => i64::MIN,
        Minutes => i32::MIN,
        Seconds => i32::MIN,
        Times => i32::MIN,
    }
    let null = rcol.null_item();
    let mut out = match rcol {
        Column::Mixed(_) => Column::Mixed(vec![null; matches.len()].into()),
        _ => Column::repeat(&null, matches.len()).ok_or_else(type_err)?,
    };
    for (row, matched) in matches.iter().enumerate() {
        if let Some(r) = matched {
            let item = rcol.item(*r);
            if !out.set(row, &item) {
                return Err(type_err());
            }
        }
    }
    Ok(out)
}

fn zero_atom_for(col: &Column) -> Result<Value, QError> {
    Ok(match col {
        Column::Bools(_) => Value::Bool(false),
        Column::Bytes(_) => Value::Byte(0),
        Column::Shorts(_) => Value::Short(0),
        Column::Ints(_) => Value::Int(0),
        Column::Longs(_) => Value::Long(0),
        Column::Reals(_) => Value::Real(0.0),
        Column::Floats(_) => Value::Float(0.0),
        Column::Timestamps(_) => Value::Timestamp(0),
        Column::Months(_) => Value::Month(0),
        Column::Dates(_) => Value::Date(0),
        Column::Datetimes(_) => Value::Datetime(0.0),
        Column::Timespans(_) => Value::Timespan(0),
        Column::Minutes(_) => Value::Minute(0),
        Column::Seconds(_) => Value::Second(0),
        Column::Times(_) => Value::Time(0),
        _ => return Err(type_err()),
    })
}

/// Fused direct-indexed single-symbol-key left join avoiding `Vec<Option<usize>>`.
fn pick_column_by_sym(
    rcol: &Column,
    l_syms: &[Sym],
    sym_to_right: &[u32],
) -> Option<Column> {
    fn gather_by_sym<T: Copy + Send + Sync>(
        src: &[T],
        l_syms: &[Sym],
        sym_to_right: &[u32],
        null: T,
    ) -> crate::Items<T> {
        let len = l_syms.len();
        let threads = crate::pool::query_threads(0);
        if threads <= 1 || len < 131_072 {
            return l_syms
                .iter()
                .map(|&s| {
                    let r = sym_to_right[s.raw_id() as usize];
                    if r != u32::MAX { src[r as usize] } else { null }
                })
                .collect();
        }
        struct MutPtr<T>(*mut T);
        impl<T> MutPtr<T> {
            #[inline]
            fn ptr(&self) -> *mut T {
                self.0
            }
        }
        unsafe impl<T: Send> Send for MutPtr<T> {}
        unsafe impl<T: Send> Sync for MutPtr<T> {}
        let mut out: Vec<T> = Vec::with_capacity(len);
        let dst = MutPtr(out.as_mut_ptr());
        let n_threads = threads.min(len / 65_536).max(1);
        let step = (len.div_ceil(n_threads) + 127) & !127;
        crate::pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(len);
            let end = (start + step).min(len);
            let base = dst.ptr();
            for i in start..end {
                let r = sym_to_right[l_syms[i].raw_id() as usize];
                let v = if r != u32::MAX { src[r as usize] } else { null };
                unsafe { base.add(i).write(v); }
            }
        });
        unsafe { out.set_len(len); }
        out.into()
    }

    macro_rules! fast_sym_pick {
        ($($tag:ident => $null:expr),* $(,)?) => {
            match rcol {
                $(Column::$tag(src) => Some(Column::$tag(gather_by_sym(src, l_syms, sym_to_right, $null))),)*
                Column::Enums(domain, src) => Some(Column::Enums(
                    Arc::clone(domain),
                    gather_by_sym(src, l_syms, sym_to_right, i32::MIN),
                )),
                _ => None,
            }
        };
    }
    fast_sym_pick! {
        Bools => false,
        Guids => [0; 16],
        Bytes => 0,
        Shorts => i16::MIN,
        Ints => i32::MIN,
        Longs => i64::MIN,
        Reals => f32::NAN,
        Floats => f64::NAN,
        Chars => b' ',
        Symbols => Sym::new(""),
        Timestamps => i64::MIN,
        Months => i32::MIN,
        Dates => i32::MIN,
        Datetimes => f64::NAN,
        Timespans => i64::MIN,
        Minutes => i32::MIN,
        Seconds => i32::MIN,
        Times => i32::MIN,
    }
}

fn merge_column_by_sym(
    lcol: &Column,
    rcol: &Column,
    l_syms: &[Sym],
    sym_to_right: &[u32],
    overwrite_nulls: bool,
) -> Option<Column> {
    if lcol.type_code() != rcol.type_code() {
        return None;
    }
    fn merge_typed<T: Copy + Send + Sync>(
        dst: &mut [T],
        src: &[T],
        l_syms: &[Sym],
        sym_to_right: &[u32],
        overwrite_nulls: bool,
        is_null: impl Fn(T) -> bool + Sync,
    ) {
        let len = dst.len();
        let threads = crate::pool::query_threads(0);
        if threads <= 1 || len < 131_072 {
            if overwrite_nulls {
                for (slot, &s) in dst.iter_mut().zip(l_syms) {
                    let r = sym_to_right[s.raw_id() as usize];
                    if r != u32::MAX {
                        *slot = src[r as usize];
                    }
                }
            } else {
                for (slot, &s) in dst.iter_mut().zip(l_syms) {
                    let r = sym_to_right[s.raw_id() as usize];
                    if r != u32::MAX {
                        let v = src[r as usize];
                        if !is_null(v) {
                            *slot = v;
                        }
                    }
                }
            }
            return;
        }
        struct MutPtr<T>(*mut T);
        impl<T> MutPtr<T> {
            #[inline]
            fn ptr(&self) -> *mut T {
                self.0
            }
        }
        unsafe impl<T: Send> Send for MutPtr<T> {}
        unsafe impl<T: Send> Sync for MutPtr<T> {}
        let base = MutPtr(dst.as_mut_ptr());
        let n_threads = threads.min(len / 65_536).max(1);
        let step = (len.div_ceil(n_threads) + 127) & !127;
        crate::pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(len);
            let end = (start + step).min(len);
            let p = base.ptr();
            if overwrite_nulls {
                for i in start..end {
                    let r = sym_to_right[l_syms[i].raw_id() as usize];
                    if r != u32::MAX {
                        unsafe { *p.add(i) = src[r as usize]; }
                    }
                }
            } else {
                for i in start..end {
                    let r = sym_to_right[l_syms[i].raw_id() as usize];
                    if r != u32::MAX {
                        let v = src[r as usize];
                        if !is_null(v) {
                            unsafe { *p.add(i) = v; }
                        }
                    }
                }
            }
        });
    }

    let mut out = lcol.clone().with_attr(Attr::None);
    macro_rules! fast_sym_merge {
        ($($tag:ident => $null:expr),* $(,)?) => {
            match (&mut out, rcol) {
                $((Column::$tag(dst), Column::$tag(src)) => {
                    merge_typed(dst.make_mut(), src, l_syms, sym_to_right, overwrite_nulls, $null);
                    return Some(out);
                })*
                _ => None,
            }
        };
    }
    fast_sym_merge! {
        Bools => |_| false,
        Bytes => |_| false,
        Chars => |c| c == b' ',
        Shorts => |n| n == i16::MIN,
        Ints => |n| n == i32::MIN,
        Months => |n| n == i32::MIN,
        Dates => |n| n == i32::MIN,
        Minutes => |n| n == i32::MIN,
        Seconds => |n| n == i32::MIN,
        Times => |n| n == i32::MIN,
        Longs => |n| n == i64::MIN,
        Timestamps => |n| n == i64::MIN,
        Timespans => |n| n == i64::MIN,
        Reals => |f: f32| f.is_nan(),
        Floats => |f: f64| f.is_nan(),
        Datetimes => |f: f64| f.is_nan(),
        Symbols => |s: Sym| s.is_null(),
        Guids => |g| g == [0; 16],
    }
}

/// `t lj kt` (`overwrite_nulls = true`, kdb+ 3.0+) and `t ljf kt` (`overwrite_nulls = false`).
pub(crate) fn left_join(left: &Value, right: &Value, overwrite_nulls: bool) -> Result<Value, QError> {
    let (key_count, mut lcols) = unkey(left)?;
    let (rk, rv) = keyed_parts(right)?;
    let ltable = Table::with_any_names(lcols.clone()).map_err(|_| length())?;
    let mut left_key_cols = Vec::with_capacity(rk.columns().len());
    let mut right_key_cols = Vec::with_capacity(rk.columns().len());
    for (name, rcol) in rk.columns() {
        let lcol = ltable.column(name).map_err(|_| missing_col(name))?;
        left_key_cols.push(lcol);
        right_key_cols.push(rcol);
    }

    // Zero-allocation fused single-symbol-key fast path: skips building the
    // `Vec<Option<usize>>` match table (160 MB at 10M rows) and gathers right
    // columns directly in parallel through an L1-resident `sym_to_right` table.
    if let ([Column::Symbols(l_syms)], [Column::Symbols(r_syms)]) =
        (left_key_cols.as_slice(), right_key_cols.as_slice())
        && Sym::max_id() <= 262_144
        && r_syms.len() < u32::MAX as usize
    {
        let domain = Sym::max_id();
        let mut sym_to_right = vec![u32::MAX; domain];
        for (i, &s) in r_syms.iter().enumerate() {
            let slot = &mut sym_to_right[s.raw_id() as usize];
            if *slot == u32::MAX {
                *slot = i as u32;
            }
        }
        let mut can_fuse = true;
        for (name, rcol) in rv.columns() {
            let supported = match lcols.iter().find(|(n, _)| n == name) {
                Some((_, existing)) => {
                    existing.type_code() == rcol.type_code()
                        && !matches!(rcol, Column::Mixed(_) | Column::NestedTable(_) | Column::Enums(..))
                }
                None => !matches!(rcol, Column::Mixed(_) | Column::NestedTable(_)),
            };
            if !supported {
                can_fuse = false;
                break;
            }
        }
        if can_fuse {
            for (name, rcol) in rv.columns() {
                if let Some((_, existing)) = lcols.iter_mut().find(|(n, _)| n == name) {
                    *existing = merge_column_by_sym(
                        existing,
                        rcol,
                        l_syms,
                        &sym_to_right,
                        overwrite_nulls,
                    )
                    .expect("checked");
                } else {
                    let col = pick_column_by_sym(rcol, l_syms, &sym_to_right).expect("checked");
                    lcols.push((name.clone(), col));
                }
            }
            return rekey(lcols, key_count);
        }
    }

    let matches = match_first_positions(&left_key_cols, ltable.row_count(), &right_key_cols, rk.row_count())?;
    for (name, rcol) in rv.columns() {
        if let Some((_, existing)) = lcols.iter_mut().find(|(n, _)| n == name) {
            *existing = merge_column_lj(existing, rcol, &matches, overwrite_nulls)?;
        } else {
            lcols.push((name.clone(), pick_column_nullable(rcol, &matches)?));
        }
    }
    rekey(lcols, key_count)
}

/// `t ij kt` (`overwrite_nulls = true`, kdb+ 3.0+) and `t ijf kt` (`overwrite_nulls = false`).
pub(crate) fn inner_join(left: &Value, right: &Value, overwrite_nulls: bool) -> Result<Value, QError> {
    let (key_count, lcols) = unkey(left)?;
    let (rk, rv) = keyed_parts(right)?;
    let ltable = Table::with_any_names(lcols).map_err(|_| length())?;
    let mut left_key_cols = Vec::with_capacity(rk.columns().len());
    let mut right_key_cols = Vec::with_capacity(rk.columns().len());
    for (name, rcol) in rk.columns() {
        let lcol = ltable.column(name).map_err(|_| missing_col(name))?;
        left_key_cols.push(lcol);
        right_key_cols.push(rcol);
    }
    let matches = match_first_positions(&left_key_cols, ltable.row_count(), &right_key_cols, rk.row_count())?;
    // Inner joins have no missing right rows. Build the two gather
    // vectors once, regardless of the number of columns in the result.
    let mut kept_left = Vec::new();
    let mut kept_right = Vec::new();
    for (l, m) in matches.into_iter().enumerate() {
        if let Some(r) = m {
            kept_left.push(l);
            kept_right.push(r);
        }
    }
    let mut out_cols: Vec<(String, Column)> = ltable.select_rows(&kept_left).columns().to_vec();
    let mut replacements = None;
    for (name, rcol) in rv.columns() {
        if let Some((_, existing)) = out_cols.iter_mut().find(|(n, _)| n == name) {
            let matches = replacements.get_or_insert_with(|| kept_right.iter().copied().map(Some).collect::<Vec<_>>());
            *existing = merge_column_lj(existing, rcol, matches, overwrite_nulls)?;
        } else {
            out_cols.push((name.clone(), rcol.select_rows(&kept_right)));
        }
    }
    rekey(out_cols, key_count)
}

/// `t pj kt`: plus join, adding numeric value columns with nulls treated as 0.
pub(crate) fn plus_join(left: &Value, right: &Value) -> Result<Value, QError> {
    let (key_count, mut lcols) = unkey(left)?;
    let (rk, rv) = keyed_parts(right)?;
    let ltable = Table::with_any_names(lcols.clone()).map_err(|_| length())?;
    let mut left_key_cols = Vec::with_capacity(rk.columns().len());
    let mut right_key_cols = Vec::with_capacity(rk.columns().len());
    for (name, rcol) in rk.columns() {
        let lcol = ltable.column(name).map_err(|_| missing_col(name))?;
        left_key_cols.push(lcol);
        right_key_cols.push(rcol);
    }
    let matches = match_first_positions(&left_key_cols, ltable.row_count(), &right_key_cols, rk.row_count())?;
    for (name, rcol) in rv.columns() {
        let zero = zero_atom_for(rcol)?;
        if let Some((_, existing)) = lcols.iter_mut().find(|(n, _)| n == name) {
            let _ = zero_atom_for(existing)?;
            let mut items = Vec::with_capacity(matches.len());
            for (row, matched) in matches.iter().enumerate() {
                let lv = existing.item(row);
                let r_val = match matched {
                    Some(r) => {
                        let rv_item = rcol.item(*r);
                        if atom_is_null(&rv_item) { zero.clone() } else { rv_item }
                    }
                    None => zero.clone(),
                };
                items.push(dyad(Builtin::Add, &lv, &r_val)?);
            }
            *existing = if items.is_empty() {
                let proto = dyad(Builtin::Add, &zero_atom_for(existing)?, &zero)?;
                Column::repeat(&proto, 0).ok_or_else(type_err)?
            } else {
                Column::from_values(items)
            };
        } else {
            let mut out = Column::repeat(&zero, matches.len()).ok_or_else(type_err)?;
            for (row, matched) in matches.iter().enumerate() {
                if let Some(r) = matched {
                    let rv_item = rcol.item(*r);
                    if !atom_is_null(&rv_item) {
                        out.set(row, &rv_item);
                    }
                }
            }
            lcols.push((name.clone(), out));
        }
    }
    rekey(lcols, key_count)
}

fn concat_columns_uj(a: &Column, b: &Column) -> Column {
    if a.is_empty() && b.is_empty() {
        return a.with_attr(Attr::None);
    }
    if matches!(a, Column::Mixed(_)) && a.is_empty() {
        return b.with_attr(Attr::None);
    }
    if matches!(b, Column::Mixed(_)) && b.is_empty() {
        return a.with_attr(Attr::None);
    }
    if order::columns_compatible(a, b) {
        let mut base = match (a, b) {
            (Column::Enums(da, _), Column::Enums(db, _)) if da != db => a.resolved(),
            (Column::Enums(..), Column::Symbols(_)) | (Column::Symbols(_), Column::Enums(..)) => a.resolved(),
            _ => a.with_attr(Attr::None),
        };
        let other = match (&base, b) {
            (Column::Symbols(_), Column::Enums(..)) => b.resolved(),
            _ => b.with_attr(Attr::None),
        };
        if base.extend(other).is_ok() {
            return base.with_attr(Attr::None);
        }
    }
    let mut mixed = Vec::with_capacity(a.len() + b.len());
    for i in 0..a.len() { mixed.push(a.item(i)); }
    for i in 0..b.len() { mixed.push(b.item(i)); }
    Column::Mixed(mixed.into())
}

fn pad_column_nulls(col: &Column, count: usize) -> Result<Column, QError> {
    let null = col.null_item();
    match col {
        Column::Mixed(_) => Ok(Column::Mixed(vec![null; count].into())),
        _ => Column::repeat(&null, count).ok_or_else(type_err),
    }
}

/// `t1 uj t2` (`overwrite_nulls = true`) and `t1 ujf t2` (`overwrite_nulls = false`):
/// union join on two simple tables or two keyed tables.
pub(crate) fn union_join(left: &Value, right: &Value, overwrite_nulls: bool) -> Result<Value, QError> {
    match (left, right) {
        (Value::Table(a), Value::Table(b)) => {
            let mut names: Vec<String> = a.columns().iter().map(|(n, _)| n.clone()).collect();
            for (n, _) in b.columns() {
                if !names.contains(n) {
                    names.push(n.clone());
                }
            }
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let col = match (a.column(&name).ok(), b.column(&name).ok()) {
                    (Some(ca), Some(cb)) => concat_columns_uj(ca, cb),
                    (Some(ca), None) => {
                        let pad = pad_column_nulls(ca, b.row_count())?;
                        concat_columns_uj(ca, &pad)
                    }
                    (None, Some(cb)) => {
                        let pad = pad_column_nulls(cb, a.row_count())?;
                        concat_columns_uj(&pad, cb)
                    }
                    (None, None) => unreachable!(),
                };
                out.push((name, col));
            }
            Ok(Value::Table(Arc::new(Table::with_any_names(out).map_err(|_| length())?)))
        }
        (Value::Dict(a), Value::Dict(b)) if a.is_keyed_table() && b.is_keyed_table() => {
            let (Value::Table(ak), Value::Table(av)) = (a.keys(), a.values()) else { unreachable!() };
            let (Value::Table(bk), Value::Table(bv)) = (b.keys(), b.values()) else { unreachable!() };
            /*
             * Key columns unioned in order; if key schemas match (the common case),
             * match rows by key and merge value columns.
             */
            if ak.columns().len() != bk.columns().len()
                || !ak.columns().iter().all(|(n, _)| bk.column(n).is_ok())
            {
                // Different key schemas: union key columns as simple tables and value columns as simple tables.
                let Value::Table(k) = union_join(&Value::Table(Arc::clone(ak)), &Value::Table(Arc::clone(bk)), overwrite_nulls)? else { unreachable!() };
                let Value::Table(v) = union_join(&Value::Table(Arc::clone(av)), &Value::Table(Arc::clone(bv)), overwrite_nulls)? else { unreachable!() };
                return dict(Value::Table(k), Value::Table(v));
            }
            let ak_refs: Vec<&Column> = ak.columns().iter().map(|(_, c)| c).collect();
            let bk_refs: Vec<&Column> = ak.columns().iter()
                .map(|(n, _)| bk.column(n).expect("checked"))
                .collect();
            let matches = match_first_positions(&bk_refs, bk.row_count(), &ak_refs, ak.row_count())?;

            let mut val_names: Vec<String> = av.columns().iter().map(|(n, _)| n.clone()).collect();
            for (n, _) in bv.columns() {
                if !val_names.contains(n) {
                    val_names.push(n.clone());
                }
            }

            /*
             * Assign each row of `b` its destination row in the merged table:
             * an existing row in `a`, or a deduplicated new row appended after `a`.
             */
            let a_len = ak.row_count();
            let mut fresh_b: Vec<usize> = Vec::new();
            let mut fresh_index: HashMap<u64, Vec<(usize, usize)>> = HashMap::new();
            let mut b_targets: Vec<usize> = Vec::with_capacity(bk.row_count());
            for (bi, m) in matches.iter().enumerate() {
                if let Some(ai) = m {
                    b_targets.push(*ai);
                } else {
                    let h = order::hash_table_row(&bk_refs, bi);
                    let bucket = fresh_index.entry(h).or_default();
                    if let Some(&(_, dst)) = bucket.iter().find(|&&(first_bi, _)| order::same_table_row(&bk_refs, first_bi, bi)) {
                        b_targets.push(dst);
                    } else {
                        let dst = a_len + fresh_b.len();
                        fresh_b.push(bi);
                        bucket.push((bi, dst));
                        b_targets.push(dst);
                    }
                }
            }
            let total_rows = a_len + fresh_b.len();

            // Build combined key table: `ak` rows + unique unmatched `bk` rows.
            let mut key_cols = Vec::with_capacity(ak.columns().len());
            for (name, acol) in ak.columns() {
                let bcol = bk.column(name).expect("checked").select_rows(&fresh_b);
                key_cols.push((name.clone(), concat_columns_uj(acol, &bcol)));
            }

            /*
             * Build combined value columns: update matched rows (including right nulls)
             * and populate unique appended rows.
             */
            let mut val_cols = Vec::with_capacity(val_names.len());
            for name in val_names {
                let col = match (av.column(&name).ok(), bv.column(&name).ok()) {
                    (Some(ca), Some(cb)) => {
                        let compatible = order::columns_compatible(ca, cb) || matches!(ca, Column::Mixed(_)) || matches!(cb, Column::Mixed(_));
                        let mut base = if compatible {
                            match (ca, cb) {
                                (Column::Enums(da, _), Column::Enums(db, _)) if da != db => ca.resolved(),
                                (Column::Enums(..), Column::Symbols(_)) | (Column::Symbols(_), Column::Enums(..)) => ca.resolved(),
                                (Column::Mixed(_), _) => ca.with_attr(Attr::None),
                                (_, Column::Mixed(_)) => Column::Mixed((0..ca.len()).map(|i| ca.item(i)).collect()),
                                _ => ca.with_attr(Attr::None),
                            }
                        } else {
                            Column::Mixed((0..ca.len()).map(|i| ca.item(i)).collect())
                        };
                        let pad = pad_column_nulls(&base, fresh_b.len())?;
                        base = concat_columns_uj(&base, &pad);
                        let cb_resolved = match (&base, cb) {
                            (Column::Symbols(_), Column::Enums(..)) => Some(cb.resolved()),
                            _ => None,
                        };
                        let rsrc = cb_resolved.as_ref().unwrap_or(cb);
                        for (bi, &dst) in b_targets.iter().enumerate() {
                            if !overwrite_nulls && dst < a_len && is_null_for_fill(rsrc, bi) {
                                continue;
                            }
                            let item = rsrc.item(bi);
                            if !base.set(dst, &item) {
                                let mut mixed: Vec<Value> = (0..base.len()).map(|i| base.item(i)).collect();
                                mixed[dst] = item;
                                base = Column::Mixed(mixed.into());
                            }
                        }
                        base
                    }
                    (Some(ca), None) => {
                        let pad = pad_column_nulls(ca, fresh_b.len())?;
                        concat_columns_uj(ca, &pad)
                    }
                    (None, Some(cb)) => {
                        let mut out = pad_column_nulls(cb, total_rows)?;
                        for (bi, &dst) in b_targets.iter().enumerate() {
                            let item = cb.item(bi);
                            if !out.set(dst, &item) {
                                let mut mixed: Vec<Value> = (0..out.len()).map(|i| out.item(i)).collect();
                                mixed[dst] = item;
                                out = Column::Mixed(mixed.into());
                            }
                        }
                        out
                    }
                    (None, None) => unreachable!(),
                };
                val_cols.push((name, col));
            }
            dict(
                Value::Table(Arc::new(Table::with_any_names(key_cols).map_err(|_| length())?)),
                Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(|_| length())?)),
            )
        }
        _ => Err(type_err()),
    }
}

/// `ej[c; t1; t2]`: equijoin on columns `c`, preserving `t1`'s row order.
pub(crate) fn equi_join(cols: &Value, left: &Value, right: &Value) -> Result<Value, QError> {
    let join_cols = col_names(cols)?;
    let (_, lcols) = unkey(left)?;
    let (_, rcols) = unkey(right)?;
    let ltable = Table::with_any_names(lcols).map_err(|_| length())?;
    let rtable = Table::with_any_names(rcols).map_err(|_| length())?;

    let mut l_keys = Vec::with_capacity(join_cols.len());
    let mut r_keys = Vec::with_capacity(join_cols.len());
    for name in &join_cols {
        let lc = ltable.column(name).map_err(|_| missing_col(name))?;
        let rc = rtable.column(name).map_err(|_| missing_col(name))?;
        if !order::columns_compatible(lc, rc) {
            return Err(type_err());
        }
        l_keys.push(lc);
        r_keys.push(rc);
    }

    enum Index<'a> {
        Long(&'a [i64], positions::ExactPositions<i64>),
        Rows(HashMap<u64, Vec<Vec<usize>>>),
    }
    let index = match (&l_keys[..], &r_keys[..]) {
        ([Column::Longs(left)], [Column::Longs(right)]) => Index::Long(
            left,
            positions::ExactPositions::build(left, right, Default::default())?,
        ),
        _ => Index::Rows(index_all_positions(&r_keys, rtable.row_count())),
    };
    let hits = |l: usize| match &index {
        Index::Long(left, index) => index.get(left[l]),
        Index::Rows(index) => Positions::Selected(lookup_all(index, &l_keys, l, &r_keys)),
    };
    /*
     * Resolve replacements before allocating. Right non-key columns replace
     * the first matching output slot, including repeated right names.
     */
    let mut fields: Vec<_> = ltable.columns().iter().map(|(n,c)| (n,c,false)).collect();
    for (name, c) in rtable.columns() {
        if join_cols.contains(name) { continue; }
        if let Some(slot) = fields.iter_mut().find(|(n,_,_)| *n == name) {
            *slot = (name, c, true);
        } else {
            fields.push((name, c, true));
        }
    }
    /*
     * Mixed selection can narrow according to all matches, not a local batch.
     * Keep the ordinary whole-column gather for these and nested schemas.
     */
    if fields.iter().all(|(_,c,_)| !matches!(c, Column::Mixed(_) | Column::NestedTable(_))) {
        const BATCH: usize = 2048;
        let count = (0..ltable.row_count()).try_fold(0usize, |n, l| n.checked_add(hits(l).len()))
            .ok_or_else(super::limit)?;
        // Position pairs and one gathered column coexist with the output.
        let widths = fields.iter().map(|(_, c, _)| match c {
            Column::Symbols(_) => size_of::<crate::Sym>(),
            Column::Enums(..) => size_of::<i32>(),
            _ => crate::codec::width(c.type_code() as u8).expect("fixed-width field"),
        });
        let _reservation = crate::memory::JoinReservation::new(count, BATCH, widths)
            .ok_or_else(super::limit)?;
        let mut output = Vec::with_capacity(fields.len());
        for (name, src, _) in &fields {
            let mut column = src.select_rows(&[]);
            column.try_reserve(count).map_err(|_| super::limit())?;
            output.push(((*name).clone(), column));
        }
        let mut left = Vec::with_capacity(count.min(BATCH));
        let mut right = Vec::with_capacity(count.min(BATCH));
        let mut flush = |left: &[usize], right: &[usize]| -> Result<(), QError> {
            for ((_, dst), (_, src, use_right)) in output.iter_mut().zip(&fields) {
                let rows = if *use_right { right } else { left };
                dst.extend(src.select_rows(rows)).map_err(|_| type_err())?;
            }
            Ok(())
        };
        for l in 0..ltable.row_count() {
            for r in hits(l).iter() {
                left.push(l);
                right.push(r);
                if left.len() == BATCH {
                    flush(&left, &right)?;
                    left.clear();
                    right.clear();
                }
            }
        }
        if !left.is_empty() { flush(&left, &right)?; }
        return Ok(Value::Table(Arc::new(Table::with_any_names(output).map_err(|_| length())?)));
    }
    let mut out_l = Vec::new();
    let mut out_r = Vec::new();
    for l in 0..ltable.row_count() {
        let rows = hits(l);
        out_l.try_reserve(rows.len()).map_err(|_| super::limit())?;
        out_r.try_reserve(rows.len()).map_err(|_| super::limit())?;
        out_l.extend(std::iter::repeat_n(l, rows.len()));
        out_r.extend(rows.iter());
    }

    let mut out_cols: Vec<(String, Column)> = ltable.select_rows(&out_l).columns().to_vec();
    for (name, rcol) in rtable.columns() {
        if join_cols.contains(name) {
            continue;
        }
        let picked = rcol.select_rows(&out_r);
        if let Some((_, existing)) = out_cols.iter_mut().find(|(n, _)| n == name) {
            *existing = picked;
        } else {
            out_cols.push((name.clone(), picked));
        }
    }
    Ok(Value::Table(Arc::new(Table::with_any_names(out_cols).map_err(|_| length())?)))
}

/// Keep the same midpoint sequence even when the caller supplied unsorted times.
/// Branchless update compiles to `csel` / `cmov` with zero branch mispredictions.
#[inline(always)]
fn time_bound(len: usize, before: impl Fn(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let go_right = before(mid);
        lo = if go_right { mid + 1 } else { lo };
        hi = if go_right { hi } else { mid };
    }
    lo
}

/// Pair one probe with the right column, preserving exact temporal tags.
enum TimeProbe<'a> {
    Wide(&'a [i64], i64),
    Narrow(&'a [i32], i32),
    Other(&'a Column, Value),
}

impl<'a> TimeProbe<'a> {
    fn new(right: &'a Column, targets: &Column, row: usize) -> Self {
        match (right, targets) {
            (Column::Longs(xs), Column::Longs(ts))
            | (Column::Timestamps(xs), Column::Timestamps(ts))
            | (Column::Timespans(xs), Column::Timespans(ts)) => Self::Wide(xs, ts[row]),
            (Column::Ints(xs), Column::Ints(ts))
            | (Column::Months(xs), Column::Months(ts))
            | (Column::Dates(xs), Column::Dates(ts))
            | (Column::Minutes(xs), Column::Minutes(ts))
            | (Column::Seconds(xs), Column::Seconds(ts))
            | (Column::Times(xs), Column::Times(ts)) => Self::Narrow(xs, ts[row]),
            _ => Self::Other(right, targets.item(row)),
        }
    }

    fn after(&self, end: &Self) -> bool {
        match (self, end) {
            (Self::Wide(_, a), Self::Wide(_, b)) => a > b,
            (Self::Narrow(_, a), Self::Narrow(_, b)) => a > b,
            (Self::Other(_, a), Self::Other(_, b)) => order::cmp(a, b) == Ordering::Greater,
            _ => unreachable!("both endpoints were checked against the same time column"),
        }
    }

    fn partition(&self, group: Positions<'_>, before: impl Fn(Ordering) -> bool) -> usize {
        fn search(group: Positions<'_>, before: impl Fn(usize) -> bool) -> usize {
            match group {
                Positions::Run(run) if run.start == 0 => time_bound(run.len(), before),
                Positions::Run(run) => time_bound(run.len(), |i| before(run.start + i)),
                Positions::Selected(rows) => time_bound(rows.len(), |i| before(rows[i])),
            }
        }

        match self {
            Self::Wide(xs, t) => search(group, |i| before(xs[i].cmp(t))),
            Self::Narrow(xs, t) => search(group, |i| before(xs[i].cmp(t))),
            Self::Other(xs, t) => search(group, |i| before(order::cmp(&xs.item(i), t))),
        }
    }

    /// First group position at or after the probe.
    fn lower_bound(&self, group: Positions<'_>) -> usize {
        self.partition(group, |order| order == Ordering::Less)
    }

    /// First group position strictly after the probe.
    fn upper_bound(&self, group: Positions<'_>) -> usize {
        self.partition(group, |order| order != Ordering::Greater)
    }

    /// Rightmost observation at or before the probe, in right-table coordinates.
    fn asof(&self, group: Positions<'_>) -> Option<usize> {
        self.upper_bound(group).checked_sub(1).map(|i| group.source_row(i))
    }
}

fn find_asof_matches(
    join_cols: &[String],
    ltable: &Table,
    rtable: &Table,
) -> Result<Vec<Option<usize>>, QError> {
    let Some((time_name, eq_names)) = join_cols.split_last() else {
        return Err(length());
    };
    let l_time = ltable.column(time_name).map_err(|_| missing_col(time_name))?;
    let r_time = rtable.column(time_name).map_err(|_| missing_col(time_name))?;
    if !order::columns_compatible(l_time, r_time) {
        return Err(type_err());
    }
    let mut l_eq = Vec::with_capacity(eq_names.len());
    let mut r_eq = Vec::with_capacity(eq_names.len());
    for name in eq_names {
        let lc = ltable.column(name).map_err(|_| missing_col(name))?;
        let rc = rtable.column(name).map_err(|_| missing_col(name))?;
        if !order::columns_compatible(lc, rc) {
            return Err(type_err());
        }
        l_eq.push(lc);
        r_eq.push(rc);
    }

    let n = ltable.row_count();
    let threads = crate::pool::query_threads(0);
    if let Some(keys) = match (l_eq.as_slice(), r_eq.as_slice()) {
        ([], []) => Some(None),
        ([Column::Symbols(l)], [Column::Symbols(r)]) => Some(Some((&l[..], &r[..]))),
        _ => None,
    } {
        let merged = match (l_time, r_time) {
            (Column::Longs(l), Column::Longs(r))
            | (Column::Timestamps(l), Column::Timestamps(r))
            | (Column::Timespans(l), Column::Timespans(r)) => ordered::merge(&l[..], &r[..], keys, threads),
            (Column::Ints(l), Column::Ints(r)) | (Column::Months(l), Column::Months(r))
            | (Column::Dates(l), Column::Dates(r)) | (Column::Minutes(l), Column::Minutes(r))
            | (Column::Seconds(l), Column::Seconds(r)) | (Column::Times(l), Column::Times(r)) => {
                ordered::merge(&l[..], &r[..], keys, threads)
            }
            _ => None,
        };
        if let Some(hits) = merged { return Ok(hits); }
    }
    if eq_names.is_empty() {
        let all = 0..rtable.row_count();
        if threads > 1 && n >= 16_384 {
            struct MutPtr(*mut Option<usize>);
            impl MutPtr {
                #[inline]
                fn ptr(&self) -> *mut Option<usize> {
                    self.0
                }
            }
            unsafe impl Send for MutPtr {}
            unsafe impl Sync for MutPtr {}
            let mut matches: Vec<Option<usize>> = Vec::with_capacity(n);
            let dst = MutPtr(matches.as_mut_ptr());
            let n_threads = threads.min(n / 8_192).max(1);
            let step = (n.div_ceil(n_threads) + 127) & !127;
            crate::pool::for_each_task(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                let base = dst.ptr();
                for l in start..end {
                    let hit = TimeProbe::new(r_time, l_time, l).asof(Positions::Run(&all));
                    unsafe { base.add(l).write(hit); }
                }
            });
            unsafe { matches.set_len(n); }
            return Ok(matches);
        }
        let mut matches = Vec::with_capacity(n);
        for l in 0..n {
            matches.push(TimeProbe::new(r_time, l_time, l).asof(Positions::Run(&all)));
        }
        return Ok(matches);
    }

    let index = positions::TemporalGroups::build(&l_eq, &r_eq, rtable.row_count())?;
    if let positions::TemporalGroups::SymbolParted(_, ranges) = &index
        && let Some(groups) = ranges.as_ref()
        && let ([Column::Symbols(ls)], [Column::Symbols(rs)]) = (l_eq.as_slice(), r_eq.as_slice())
        && let (Column::Longs(left), Column::Longs(right))
            | (Column::Timestamps(left), Column::Timestamps(right))
            | (Column::Timespans(left), Column::Timespans(right)) = (l_time, r_time)
        && let Some(hits) = ordered::parted(left, right, ls, rs, groups, threads)
    {
        return Ok(hits);
    }
    // Several trades can share an instrument and timestamp. Reuse only
    // exact adjacent probes, including misses. Each chunk starts uncached.
    // Sample only to choose the loop. Unique timestamps otherwise pay for
    // an extra comparison at every row. All reused probes are checked again.
    let probes = match (l_eq.as_slice(), l_time) {
        ([Column::Symbols(syms)], Column::Longs(ts) | Column::Timestamps(ts) | Column::Timespans(ts))
            if n >= 128 && (1..128).filter(|&i| ts[i] == ts[i - 1] && syms[i] == syms[i - 1]).count() >= 16 =>
        {
            Some((syms, ts))
        }
        _ => None,
    };
    let lookup = |l| TimeProbe::new(r_time, l_time, l).asof(index.get(l));
    let repeated = |rows: std::ops::Range<usize>| probes.map(|(syms, ts)| {
        let mut previous = None;
        let mut hit = None;
        rows.map(move |l| {
            let key = (syms[l], ts[l]);
            if previous != Some(key) {
                hit = lookup(l);
                previous = Some(key);
            }
            hit
        })
    });
    if threads > 1 && n >= 16_384 {
        struct MutPtr(*mut Option<usize>);
        impl MutPtr {
            #[inline]
            fn ptr(&self) -> *mut Option<usize> {
                self.0
            }
        }
        unsafe impl Send for MutPtr {}
        unsafe impl Sync for MutPtr {}
        let mut matches: Vec<Option<usize>> = Vec::with_capacity(n);
        let dst = MutPtr(matches.as_mut_ptr());
        let n_threads = threads.min(n / 8_192).max(1);
        let step = (n.div_ceil(n_threads) + 127) & !127;
        crate::pool::for_each_task(n_threads, |tid| {
            let start = (tid * step).min(n);
            let end = (start + step).min(n);
            let base = dst.ptr();
            // The worker owns this disjoint range and writes every slot.
            if let Some(hits) = repeated(start..end) {
                for (l, hit) in (start..end).zip(hits) {
                    unsafe { base.add(l).write(hit); }
                }
            } else {
                for l in start..end {
                    unsafe { base.add(l).write(lookup(l)); }
                }
            }
        });
        unsafe { matches.set_len(n); }
        return Ok(matches);
    }
    if let Some(hits) = repeated(0..n) {
        Ok(hits.collect())
    } else {
        Ok((0..n).map(lookup).collect())
    }
}

/// `aj[c; t1; t2]` (`keep_left_time = true, fill_only = false`),
/// `aj0[c; t1; t2]` (`keep_left_time = false, fill_only = false`), and
/// `ajf` and `ajf0` fill overlapping data columns when the right value is null.
/// Returns the joined table together with the time column name when a
/// time-only `aj`/`ajf` verified and promoted an unmarked sorted left time
/// column to `Attr::Sorted`, so the evaluator can update the left binding
/// under pure value semantics.
pub(crate) fn asof_join(
    cols: &Value,
    left: &Value,
    right: &Value,
    keep_left_time: bool,
    fill_only: bool,
) -> Result<(Value, Option<String>), QError> {
    asof_tables(cols, left, right, keep_left_time, fill_only, false)
}

/// The five-argument .Q helper works on table values directly. When a probe
/// has no match its existing fields survive, including a requested actual time.
pub(crate) fn asof_table_helper(args: &[Value]) -> Result<Value, QError> {
    let [fill, boundary, cols, left, right] = args else { return Err(QError::new(ErrorKind::Rank)) };
    let fill = match super::as_long(fill) {
        Some(0) => false,
        Some(1) => true,
        _ => return Err(type_err()),
    };
    let boundary = super::as_long(boundary).ok_or_else(type_err)? != 0;
    Ok(asof_tables(cols, left, right, boundary, fill, true)?.0)
}

fn asof_tables(
    cols: &Value, left: &Value, right: &Value, keep_left_time: bool,
    fill_only: bool, preserve_unmatched: bool,
) -> Result<(Value, Option<String>), QError> {
    let join_cols = col_names(cols)?;
    let (key_count, mut lcols) = unkey(left)?;
    let (_, rcols) = unkey(right)?;
    let ltable = Table::with_any_names(lcols.clone()).map_err(|_| length())?;
    let rtable = Table::with_any_names(rcols).map_err(|_| length())?;
    let matches = find_asof_matches(&join_cols, &ltable, &rtable)?;
    let (time_name, eq_names) = join_cols.split_last().expect("nonempty");

    let preserve_existing = preserve_unmatched && matches.iter().any(Option::is_none);
    let should_mark_sorted = keep_left_time
        && eq_names.is_empty()
        && lcols
            .iter()
            .find(|(n, _)| n == time_name)
            .is_some_and(|(_, tcol)| tcol.attr() == Attr::None && tcol.has(Attr::Sorted));

    for (name, rcol) in rtable.columns() {
        if eq_names.contains(name) || (keep_left_time && name == time_name) {
            continue;
        }
        if let Some((_, existing)) = lcols.iter_mut().find(|(n, _)| n == name) {
            if preserve_existing || (fill_only && name != time_name) {
                let overwrite_nulls = !fill_only || name == time_name;
                *existing = merge_column_lj(existing, rcol, &matches, overwrite_nulls)?;
            } else {
                *existing = pick_column_nullable(rcol, &matches)?;
            }
        } else {
            lcols.push((name.clone(), pick_column_nullable(rcol, &matches)?));
        }
    }
    if should_mark_sorted
        && let Some((_, tcol)) = lcols.iter_mut().find(|(n, _)| n == time_name)
    {
        *tcol = tcol.with_attr(Attr::Sorted);
    }
    let result = rekey(lcols, key_count)?;
    Ok((result, should_mark_sorted.then(|| time_name.to_owned())))
}

/// `t asof d`: as-of lookup for one dictionary probe or a table of probes.
pub(crate) fn asof_probe(table: &Value, probe: &Value) -> Result<Value, QError> {
    let (_, rcols) = unkey(table)?;
    let rtable = Table::with_any_names(rcols).map_err(|_| length())?;

    let (probe_table, single_dict) = match probe {
        Value::Dict(d) if !d.is_keyed_table() => {
            let Value::Vector(Column::Symbols(names)) = d.keys() else { return Err(type_err()) };
            let vals = items(d.values()).ok_or_else(type_err)?;
            if names.len() != vals.len() {
                return Err(length());
            }
            let cols: Vec<(String, Column)> = names.iter().zip(vals).map(|(n, v)| {
                let col = Column::singleton(&v).unwrap_or_else(|| Column::Mixed(vec![v].into()));
                Ok((n.name_key().into_owned(), col))
            }).collect::<Result<Vec<_>, QError>>()?;
            (Table::with_any_names(cols).map_err(|_| length())?, true)
        }
        Value::Table(t) => ((**t).clone(), false),
        Value::Dict(d) if d.is_keyed_table() => {
            let (_, cols) = unkey(probe)?;
            (Table::with_any_names(cols).map_err(|_| length())?, false)
        }
        _ => return Err(type_err()),
    };

    let join_cols: Vec<String> = probe_table.columns().iter().map(|(n, _)| n.clone()).collect();
    let matches = find_asof_matches(&join_cols, &probe_table, &rtable)?;

    let mut out_cols: Vec<(String, Column)> = Vec::new();
    for (name, rcol) in rtable.columns() {
        if join_cols.contains(name) {
            continue;
        }
        out_cols.push((name.clone(), pick_column_nullable(rcol, &matches)?));
    }
    let out_table = Table::with_any_names(out_cols).map_err(|_| length())?;
    if single_dict {
        Ok(Value::row(&out_table, Some(0)))
    } else {
        Ok(Value::Table(Arc::new(out_table)))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WindowBounds {
    /// Include every observation equal to the start, including tied rows.
    Inclusive,
    /// Offsets from the last observation at or before each probe. The
    /// resulting lower bound is inclusive and the upper bound exclusive.
    Offsets(i64, i64),
}

impl WindowBounds {
    pub(crate) fn offsets(value: &Value) -> Result<Self, QError> {
        if let Some(both) = super::as_long(value) {
            return Ok(Self::Offsets(both, both));
        }
        let pair = super::as_longs(value).ok_or_else(type_err)?;
        let [lo, hi] = pair.as_slice() else { return Err(length()) };
        Ok(Self::Offsets(*lo, *hi))
    }
}

fn shifted_bound(after: usize, offset: i64, size: usize) -> usize {
    (after as i128 - 1 + i128::from(offset)).clamp(0, size as i128) as usize
}

/// Local positions within one equality group. A decreasing bound starts
/// a fresh scan. For advancing bounds each candidate enters and leaves once.
#[derive(Default)]
struct WindowExtreme {
    lo: usize,
    hi: usize,
    candidates: std::collections::VecDeque<usize>,
}

impl WindowExtreme {
    fn best<T: Copy + PartialOrd>(
        &mut self,
        group: Positions<'_>,
        window: std::ops::Range<usize>,
        values: &[T],
        greatest: bool,
        null: impl Fn(T) -> bool,
    ) -> Option<usize> {
        let (lo, hi) = (window.start, window.end);
        if lo < self.lo || hi < self.hi {
            self.candidates.clear();
            self.hi = lo;
        }
        while self.candidates.front().is_some_and(|&i| i < lo) {
            self.candidates.pop_front();
        }
        for i in self.hi.max(lo)..hi {
            let item = values[group.source_row(i)];
            if null(item) { continue; }
            // Keep the first equal value, including opposite signed zeros.
            while self.candidates.back().is_some_and(|&j| {
                let previous = values[group.source_row(j)];
                if greatest { item > previous } else { item < previous }
            }) {
                self.candidates.pop_back();
            }
            self.candidates.push_back(i);
        }
        self.lo = lo;
        self.hi = hi;
        self.candidates.front().map(|&i| group.source_row(i))
    }
}

/// Aggregate each window using binary searches within its equality group.
pub(crate) fn window_join(
    windows: &Value,
    cols: &Value,
    left: &Value,
    spec: &Value,
    bounds: WindowBounds,
    mut apply: impl FnMut(&Value, Vec<Value>) -> Result<Value, QError>,
) -> Result<Value, QError> {
    let join_cols = col_names(cols)?;
    let Some((time_name, eq_names)) = join_cols.split_last() else { return Err(length()) };
    let (key_count, mut lcols) = unkey(left)?;
    let ltable = Table::with_any_names(lcols.clone()).map_err(|_| length())?;
    let n = ltable.row_count();

    let Value::List(w_pair) = windows else { return Err(type_err()) };
    if w_pair.len() != 2 {
        return Err(length());
    }
    let starts = Column::of_list(w_pair[0].clone()).ok_or_else(type_err)?;
    let ends = Column::of_list(w_pair[1].clone()).ok_or_else(type_err)?;
    if starts.len() != n || ends.len() != n {
        return Err(length());
    }

    let Value::List(spec_items) = spec else { return Err(type_err()) };
    if spec_items.is_empty() {
        return Err(length());
    }
    let (_, rcols) = unkey(&spec_items[0])?;
    let rtable = Table::with_any_names(rcols).map_err(|_| length())?;

    let r_time = rtable.column(time_name).map_err(|_| missing_col(time_name))?;
    if !order::columns_compatible(&starts, r_time) || !order::columns_compatible(&ends, r_time) {
        return Err(type_err());
    }
    let mut l_eq = Vec::with_capacity(eq_names.len());
    let mut r_eq = Vec::with_capacity(eq_names.len());
    for name in eq_names {
        let lc = ltable.column(name).map_err(|_| missing_col(name))?;
        let rc = rtable.column(name).map_err(|_| missing_col(name))?;
        if !order::columns_compatible(lc, rc) {
            return Err(type_err());
        }
        l_eq.push(lc);
        r_eq.push(rc);
    }

    // Parse aggregation specs `(agg_fn; col1; ...)`.
    let mut aggs = Vec::with_capacity(spec_items.len() - 1);
    for entry in &spec_items[1..] {
        let Value::List(parts) = entry else { return Err(type_err()) };
        if parts.len() < 2 {
            return Err(length());
        }
        let func = parts[0].clone();
        let mut arg_cols = Vec::with_capacity(parts.len() - 1);
        for p in &parts[1..] {
            let Value::Symbol(s) = p else { return Err(type_err()) };
            let name = s.name_key().into_owned();
            let column = rtable.column(&name).map_err(|_| type_err())?;
            arg_cols.push((name, column));
        }
        aggs.push((func, arg_cols));
    }

    let index = if eq_names.is_empty() {
        None
    } else {
        Some(positions::TemporalGroups::build(&l_eq, &r_eq, rtable.row_count())?)
    };

    if n > 0
        && let Some(fast_cols) =
            try_fast_window_join(n, &starts, &ends, r_time, rtable.row_count(), index.as_ref(), bounds, &aggs)
    {
        let orig_left_len = lcols.len();
        for ((_, arg_cols), col) in aggs.into_iter().zip(fast_cols) {
            let target_name = arg_cols[0].0.clone();
            if let Some((_, existing)) =
                lcols[..orig_left_len].iter_mut().find(|(name, _)| name == &target_name)
            {
                *existing = col;
            } else {
                lcols.push((target_name, col));
            }
        }
        return rekey(lcols, key_count);
    }

    let all = 0..rtable.row_count();
    let mut extrema: HashMap<(usize, usize), WindowExtreme> = HashMap::new();
    let mut agg_results: Vec<Vec<Value>> = vec![Vec::with_capacity(n); aggs.len()];
    for i in 0..n {
        let group = match &index {
            Some(index) => index.get(i),
            None => Positions::Run(&all),
        };
        let start = TimeProbe::new(r_time, &starts, i);
        let stop = TimeProbe::new(r_time, &ends, i);
        let window = if start.after(&stop) {
            0..0
        } else {
            let end = stop.upper_bound(group);
            let (lo, hi) = match bounds {
                WindowBounds::Inclusive => (start.lower_bound(group), end),
                WindowBounds::Offsets(left, right) => (
                    shifted_bound(start.upper_bound(group), left, group.len()),
                    shifted_bound(end, right, group.len()),
                ),
            };
            lo.min(hi)..hi
        };

        for (k, (func, arg_cols)) in aggs.iter().enumerate() {
            /*
             * Keep evaluator dispatch for builtins too. Empty windows retain
             * the column prototype and all callback paths get the full data.
             */
            let best;
            let single = if !window.is_empty()
                && let Value::Function(op @ (Builtin::Min | Builtin::Max)) = func
                && let [(_, column)] = arg_cols.as_slice()
                && matches!(column, Column::Longs(_) | Column::Floats(_))
            {
                let state = extrema.entry((k, group.source_row(0))).or_default();
                let greatest = *op == Builtin::Max;
                best = match column {
                    Column::Longs(xs) => state.best(group, window.clone(), xs, greatest, |v| v == i64::MIN),
                    Column::Floats(xs) => state.best(group, window.clone(), xs, greatest, f64::is_nan),
                    _ => unreachable!(),
                };
                Some(best.as_slice())
            } else {
                None
            };
            let args = arg_cols
                .iter()
                .map(|(_, col)| {
                    let values = match (single, group) {
                        (Some(rows), _) => col.select_rows(rows),
                        (None, Positions::Selected(rows)) => col.select_rows(&rows[window.clone()]),
                        (None, Positions::Run(run)) => {
                            col.gather(run.start + window.start..run.start + window.end)
                        }
                    };
                    Value::column(values)
                })
                .collect();
            let val = apply(func, args)?;
            agg_results[k].push(val);
        }
    }

    let orig_left_len = lcols.len();
    for ((_, arg_cols), values) in aggs.into_iter().zip(agg_results) {
        let target_name = arg_cols[0].0.clone();
        let col = if values.is_empty() {
            arg_cols[0].1.select_rows(&[])
        } else {
            Column::from_values(values)
        };
        if let Some((_, existing)) = lcols[..orig_left_len].iter_mut().find(|(n, _)| n == &target_name) {
            *existing = col;
        } else {
            lcols.push((target_name, col));
        }
    }
    rekey(lcols, key_count)
}

#[derive(Clone, Copy)]
enum FastWjAgg<'a> {
    MinFloat(&'a [f64]),
    MaxFloat(&'a [f64]),
    SumFloat(&'a [f64]),
    AvgFloat(&'a [f64]),
    FirstFloat(&'a [f64]),
    LastFloat(&'a [f64]),
    MinLong(&'a [i64]),
    MaxLong(&'a [i64]),
    SumLong(&'a [i64]),
    AvgLong(&'a [i64]),
    FirstLong(&'a [i64]),
    LastLong(&'a [i64]),
    MinInt(&'a [i32]),
    MaxInt(&'a [i32]),
    FirstInt(&'a [i32]),
    LastInt(&'a [i32]),
    Count,
}

enum FastWjOut {
    Floats(Vec<f64>),
    Longs(Vec<i64>),
    Ints(Vec<i32>),
}

impl FastWjOut {
    fn with_capacity(spec: FastWjAgg<'_>, n: usize) -> Self {
        match spec {
            FastWjAgg::MinFloat(_)
            | FastWjAgg::MaxFloat(_)
            | FastWjAgg::SumFloat(_)
            | FastWjAgg::AvgFloat(_)
            | FastWjAgg::FirstFloat(_)
            | FastWjAgg::LastFloat(_)
            | FastWjAgg::AvgLong(_) => Self::Floats(Vec::with_capacity(n)),
            FastWjAgg::MinLong(_)
            | FastWjAgg::MaxLong(_)
            | FastWjAgg::SumLong(_)
            | FastWjAgg::FirstLong(_)
            | FastWjAgg::LastLong(_)
            | FastWjAgg::Count => Self::Longs(Vec::with_capacity(n)),
            FastWjAgg::MinInt(_)
            | FastWjAgg::MaxInt(_)
            | FastWjAgg::FirstInt(_)
            | FastWjAgg::LastInt(_) => Self::Ints(Vec::with_capacity(n)),
        }
    }

    unsafe fn set_len_and_into_column(self, n: usize) -> Column {
        match self {
            Self::Floats(mut v) => {
                unsafe { v.set_len(n); }
                Column::Floats(v.into())
            }
            Self::Longs(mut v) => {
                unsafe { v.set_len(n); }
                Column::Longs(v.into())
            }
            Self::Ints(mut v) => {
                unsafe { v.set_len(n); }
                Column::Ints(v.into())
            }
        }
    }
}

#[derive(Clone, Copy)]
enum FastWjOutPtr {
    Floats(*mut f64),
    Longs(*mut i64),
    Ints(*mut i32),
}

unsafe impl Send for FastWjOutPtr {}
unsafe impl Sync for FastWjOutPtr {}

#[inline]
fn wj_sum_floats(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[f64]) -> f64 {
    if window.is_empty() {
        return 0.0;
    }
    let mut lanes = [0.0f64; 8];
    let mut c = 0usize;
    match group {
        Positions::Run(run) => {
            for &f in &xs[run.start + window.start..run.start + window.end] {
                if !f.is_nan() {
                    lanes[c & 7] += f;
                    c += 1;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let f = xs[r];
                if !f.is_nan() {
                    lanes[c & 7] += f;
                    c += 1;
                }
            }
        }
    }
    super::num::canonical(lanes.into_iter().fold(0.0, |s, a| s + a))
}

#[inline]
fn wj_avg_floats(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[f64]) -> f64 {
    if window.is_empty() {
        return f64::NAN;
    }
    let mut lanes = [0.0f64; 8];
    let mut c = 0usize;
    match group {
        Positions::Run(run) => {
            for &f in &xs[run.start + window.start..run.start + window.end] {
                if !f.is_nan() {
                    lanes[c & 7] += f;
                    c += 1;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let f = xs[r];
                if !f.is_nan() {
                    lanes[c & 7] += f;
                    c += 1;
                }
            }
        }
    }
    if c == 0 {
        f64::NAN
    } else {
        super::num::canonical(lanes.into_iter().fold(0.0, |s, a| s + a) / c as f64)
    }
}

#[inline]
fn wj_min_floats(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[f64]) -> f64 {
    let mut best = f64::INFINITY;
    let mut found = false;
    match group {
        Positions::Run(run) => {
            for &f in &xs[run.start + window.start..run.start + window.end] {
                if !f.is_nan() && (!found || f < best) {
                    best = f;
                    found = true;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let f = xs[r];
                if !f.is_nan() && (!found || f < best) {
                    best = f;
                    found = true;
                }
            }
        }
    }
    best
}

#[inline]
fn wj_max_floats(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[f64]) -> f64 {
    let mut best = f64::NEG_INFINITY;
    let mut found = false;
    match group {
        Positions::Run(run) => {
            for &f in &xs[run.start + window.start..run.start + window.end] {
                if !f.is_nan() && (!found || f > best) {
                    best = f;
                    found = true;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let f = xs[r];
                if !f.is_nan() && (!found || f > best) {
                    best = f;
                    found = true;
                }
            }
        }
    }
    best
}

#[inline]
fn wj_min_longs(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i64]) -> i64 {
    let mut best = i64::MAX;
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i64::MIN && v < best {
                    best = v;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i64::MIN && v < best {
                    best = v;
                }
            }
        }
    }
    best
}

#[inline]
fn wj_max_longs(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i64]) -> i64 {
    let mut best = i64::MIN + 1;
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i64::MIN && v > best {
                    best = v;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i64::MIN && v > best {
                    best = v;
                }
            }
        }
    }
    best
}

#[inline]
fn wj_sum_longs(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i64]) -> i64 {
    let mut acc = 0i64;
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i64::MIN {
                    acc = acc.wrapping_add(v);
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i64::MIN {
                    acc = acc.wrapping_add(v);
                }
            }
        }
    }
    acc
}

#[inline]
fn wj_avg_longs(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i64]) -> f64 {
    if window.is_empty() {
        return f64::NAN;
    }
    let mut lanes = [0.0f64; 8];
    let mut c = 0usize;
    let to_f64 = |v: i64| -> f64 {
        if v == i64::MAX {
            f64::INFINITY
        } else if v == i64::MIN + 1 {
            f64::NEG_INFINITY
        } else {
            v as f64
        }
    };
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i64::MIN {
                    lanes[c & 7] += to_f64(v);
                    c += 1;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i64::MIN {
                    lanes[c & 7] += to_f64(v);
                    c += 1;
                }
            }
        }
    }
    if c == 0 {
        f64::NAN
    } else {
        super::num::canonical(lanes.into_iter().fold(0.0, |s, a| s + a) / c as f64)
    }
}

#[inline]
fn wj_min_ints(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i32]) -> i32 {
    let mut best = i32::MAX;
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i32::MIN && v < best {
                    best = v;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i32::MIN && v < best {
                    best = v;
                }
            }
        }
    }
    best
}

#[inline]
fn wj_max_ints(group: Positions<'_>, window: std::ops::Range<usize>, xs: &[i32]) -> i32 {
    let mut best = i32::MIN + 1;
    match group {
        Positions::Run(run) => {
            for &v in &xs[run.start + window.start..run.start + window.end] {
                if v != i32::MIN && v > best {
                    best = v;
                }
            }
        }
        Positions::Selected(rows) => {
            for &r in &rows[window] {
                let v = xs[r];
                if v != i32::MIN && v > best {
                    best = v;
                }
            }
        }
    }
    best
}

/// Parallel zero-allocation fast path for `wj`/`wj1` when every aggregation is a
/// single-column primitive builtin (`min`, `max`, `sum`, `avg`, `first`, `last`, `count`).
#[allow(clippy::too_many_arguments)]
fn try_fast_window_join(
    n: usize,
    starts: &Column,
    ends: &Column,
    r_time: &Column,
    right_len: usize,
    index: Option<&positions::TemporalGroups<'_>>,
    bounds: WindowBounds,
    aggs: &[(Value, Vec<(String, &Column)>)],
) -> Option<Vec<Column>> {
    let mut specs = Vec::with_capacity(aggs.len());
    for (func, arg_cols) in aggs {
        let Value::Function(op) = func else { return None };
        let [(_, col)] = arg_cols.as_slice() else { return None };
        let spec = match (op, *col) {
            (Builtin::Count, _) => FastWjAgg::Count,
            (Builtin::Min, Column::Floats(xs)) => FastWjAgg::MinFloat(xs),
            (Builtin::Max, Column::Floats(xs)) => FastWjAgg::MaxFloat(xs),
            (Builtin::Sum, Column::Floats(xs)) => FastWjAgg::SumFloat(xs),
            (Builtin::Avg, Column::Floats(xs)) => FastWjAgg::AvgFloat(xs),
            (Builtin::First, Column::Floats(xs)) => FastWjAgg::FirstFloat(xs),
            (Builtin::Last, Column::Floats(xs)) => FastWjAgg::LastFloat(xs),
            (Builtin::Min, Column::Longs(xs)) => FastWjAgg::MinLong(xs),
            (Builtin::Max, Column::Longs(xs)) => FastWjAgg::MaxLong(xs),
            (Builtin::Sum, Column::Longs(xs)) => FastWjAgg::SumLong(xs),
            (Builtin::Avg, Column::Longs(xs)) => FastWjAgg::AvgLong(xs),
            (Builtin::First, Column::Longs(xs)) => FastWjAgg::FirstLong(xs),
            (Builtin::Last, Column::Longs(xs)) => FastWjAgg::LastLong(xs),
            (Builtin::Min, Column::Ints(xs)) => FastWjAgg::MinInt(xs),
            (Builtin::Max, Column::Ints(xs)) => FastWjAgg::MaxInt(xs),
            (Builtin::First, Column::Ints(xs)) => FastWjAgg::FirstInt(xs),
            (Builtin::Last, Column::Ints(xs)) => FastWjAgg::LastInt(xs),
            _ => return None,
        };
        specs.push(spec);
    }

    let mut outs: Vec<FastWjOut> = specs
        .iter()
        .map(|&spec| FastWjOut::with_capacity(spec, n))
        .collect();
    let ptrs: Vec<FastWjOutPtr> = outs
        .iter_mut()
        .map(|out| match out {
            FastWjOut::Floats(v) => FastWjOutPtr::Floats(v.as_mut_ptr()),
            FastWjOut::Longs(v) => FastWjOutPtr::Longs(v.as_mut_ptr()),
            FastWjOut::Ints(v) => FastWjOutPtr::Ints(v.as_mut_ptr()),
        })
        .collect();

    let all = 0..right_len;
    let threads = crate::pool::query_threads(0);
    let n_threads = if threads > 1 && n >= 4_096 {
        threads.min(n / 2_048).max(1)
    } else {
        1
    };
    let step = (n.div_ceil(n_threads) + 127) & !127;

    let run_range = |start_row: usize, end_row: usize| {
        let mut extrema: crate::fast_hash::FastHashMap<(usize, usize), WindowExtreme> =
            crate::fast_hash::FastHashMap::default();
        for i in start_row..end_row {
            let group = match index {
                Some(idx) => idx.get(i),
                None => Positions::Run(&all),
            };
            let start = TimeProbe::new(r_time, starts, i);
            let stop = TimeProbe::new(r_time, ends, i);
            let window = if start.after(&stop) {
                0..0
            } else {
                let end = stop.upper_bound(group);
                let (lo, hi) = match bounds {
                    WindowBounds::Inclusive => (start.lower_bound(group), end),
                    WindowBounds::Offsets(left, right) => (
                        shifted_bound(start.upper_bound(group), left, group.len()),
                        shifted_bound(end, right, group.len()),
                    ),
                };
                lo.min(hi)..hi
            };

            for (k, (&spec, &dst)) in specs.iter().zip(&ptrs).enumerate() {
                match (spec, dst) {
                    (FastWjAgg::MinFloat(xs), FastWjOutPtr::Floats(p)) => {
                        let v = if window.len() > 64 {
                            let state = extrema.entry((k, group.source_row(0))).or_default();
                            state
                                .best(group, window.clone(), xs, false, f64::is_nan)
                                .map_or(f64::INFINITY, |r| xs[r])
                        } else {
                            wj_min_floats(group, window.clone(), xs)
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::MaxFloat(xs), FastWjOutPtr::Floats(p)) => {
                        let v = if window.len() > 64 {
                            let state = extrema.entry((k, group.source_row(0))).or_default();
                            state
                                .best(group, window.clone(), xs, true, f64::is_nan)
                                .map_or(f64::NEG_INFINITY, |r| xs[r])
                        } else {
                            wj_max_floats(group, window.clone(), xs)
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::SumFloat(xs), FastWjOutPtr::Floats(p)) => {
                        unsafe { p.add(i).write(wj_sum_floats(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::AvgFloat(xs), FastWjOutPtr::Floats(p)) => {
                        unsafe { p.add(i).write(wj_avg_floats(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::FirstFloat(xs), FastWjOutPtr::Floats(p)) => {
                        let v = if window.is_empty() {
                            f64::NAN
                        } else {
                            xs[group.source_row(window.start)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::LastFloat(xs), FastWjOutPtr::Floats(p)) => {
                        let v = if window.is_empty() {
                            f64::NAN
                        } else {
                            xs[group.source_row(window.end - 1)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::MinLong(xs), FastWjOutPtr::Longs(p)) => {
                        let v = if window.len() > 64 {
                            let state = extrema.entry((k, group.source_row(0))).or_default();
                            state
                                .best(group, window.clone(), xs, false, |x| x == i64::MIN)
                                .map_or(i64::MAX, |r| xs[r])
                        } else {
                            wj_min_longs(group, window.clone(), xs)
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::MaxLong(xs), FastWjOutPtr::Longs(p)) => {
                        let v = if window.len() > 64 {
                            let state = extrema.entry((k, group.source_row(0))).or_default();
                            state
                                .best(group, window.clone(), xs, true, |x| x == i64::MIN)
                                .map_or(i64::MIN + 1, |r| xs[r])
                        } else {
                            wj_max_longs(group, window.clone(), xs)
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::SumLong(xs), FastWjOutPtr::Longs(p)) => {
                        unsafe { p.add(i).write(wj_sum_longs(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::AvgLong(xs), FastWjOutPtr::Floats(p)) => {
                        unsafe { p.add(i).write(wj_avg_longs(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::FirstLong(xs), FastWjOutPtr::Longs(p)) => {
                        let v = if window.is_empty() {
                            i64::MIN
                        } else {
                            xs[group.source_row(window.start)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::LastLong(xs), FastWjOutPtr::Longs(p)) => {
                        let v = if window.is_empty() {
                            i64::MIN
                        } else {
                            xs[group.source_row(window.end - 1)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::MinInt(xs), FastWjOutPtr::Ints(p)) => {
                        unsafe { p.add(i).write(wj_min_ints(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::MaxInt(xs), FastWjOutPtr::Ints(p)) => {
                        unsafe { p.add(i).write(wj_max_ints(group, window.clone(), xs)); }
                    }
                    (FastWjAgg::FirstInt(xs), FastWjOutPtr::Ints(p)) => {
                        let v = if window.is_empty() {
                            i32::MIN
                        } else {
                            xs[group.source_row(window.start)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::LastInt(xs), FastWjOutPtr::Ints(p)) => {
                        let v = if window.is_empty() {
                            i32::MIN
                        } else {
                            xs[group.source_row(window.end - 1)]
                        };
                        unsafe { p.add(i).write(v); }
                    }
                    (FastWjAgg::Count, FastWjOutPtr::Longs(p)) => {
                        unsafe { p.add(i).write(window.len() as i64); }
                    }
                    _ => unreachable!(),
                }
            }
        }
    };

    if n_threads <= 1 {
        run_range(0, n);
    } else {
        crate::pool::for_each_task(n_threads, |tid| {
            let s = (tid * step).min(n);
            let e = (s + step).min(n);
            if s < e {
                run_range(s, e);
            }
        });
    }

    Some(
        outs.into_iter()
            .map(|out| unsafe { out.set_len_and_into_column(n) })
            .collect(),
    )
}

#[cfg(test)]
mod time_search_tests {
    use super::*;

    #[test]
    fn window_bounds_use_the_atom_order_for_every_midpoint() {
        let longs = [i64::MIN, i64::MIN + 1, -1, 0, 0, 1, i64::MAX, i64::MAX];
        let ints = [i32::MIN, i32::MIN + 1, -1, 0, 0, 1, i32::MAX, i32::MAX];
        let floats = [f64::NAN, f64::NEG_INFINITY, -1.0, -0.0, 0.0, 1.0, f64::INFINITY, f64::INFINITY];
        for times in [
            Column::Longs(longs.to_vec().into()),
            Column::Timestamps(longs.to_vec().into()),
            Column::Timespans(longs.to_vec().into()),
            Column::Ints(ints.to_vec().into()),
            Column::Months(ints.to_vec().into()),
            Column::Dates(ints.to_vec().into()),
            Column::Minutes(ints.to_vec().into()),
            Column::Seconds(ints.to_vec().into()),
            Column::Times(ints.to_vec().into()),
            Column::Floats(floats.to_vec().into()),
            Column::Datetimes(floats.to_vec().into()),
        ] {
            for n in 0..=times.len() {
                let shuffled: Vec<_> = (0..n).map(|i| (3 * i + n) % times.len()).collect();
                for group in [
                    Positions::Run(&(0..n)),
                    Positions::Run(&(times.len() - n..times.len())),
                    Positions::Selected(&shuffled),
                ] {
                    for i in 0..times.len() {
                        let t = times.item(i);
                        let compare = |j| order::cmp(&times.item(group.source_row(j)), &t);
                        let lower = time_bound(n, |j| compare(j) == Ordering::Less);
                        let upper = time_bound(n, |j| compare(j) != Ordering::Greater);
                        let probe = TimeProbe::new(&times, &times, i);
                        assert_eq!(probe.lower_bound(group), lower);
                        assert_eq!(probe.upper_bound(group), upper);
                        for j in 0..times.len() {
                            let end = TimeProbe::new(&times, &times, j);
                            assert_eq!(probe.after(&end), order::cmp(&t, &times.item(j)).is_gt());
                        }
                    }
                }
            }
        }
    }
}
