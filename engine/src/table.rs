use crate::{Value, items::{Attr, Items}, sym::Sym, value::Domain};
use std::collections::TryReserveError;
use std::{collections::HashSet, fmt, mem, sync::Arc};

/// A typed, homogeneous column: one variant per q vector type. Atoms of the
/// same type collapse into one of these.
#[derive(Clone, Debug)]
pub enum Column {
    Bools(Items<bool>),
    Guids(Items<[u8; 16]>),
    Bytes(Items<u8>),
    Shorts(Items<i16>),
    Ints(Items<i32>),
    Longs(Items<i64>),
    Reals(Items<f32>),
    Floats(Items<f64>),
    Chars(Items<u8>),
    Symbols(Items<Sym>),
    /// Nanoseconds since 2000-01-01.
    Timestamps(Items<i64>),
    /// Months since January 2000.
    Months(Items<i32>),
    /// Days since 2000-01-01.
    Dates(Items<i32>),
    /// Fractional days since 2000-01-01.
    Datetimes(Items<f64>),
    /// Nanoseconds.
    Timespans(Items<i64>),
    Minutes(Items<i32>),
    Seconds(Items<i32>),
    /// Milliseconds.
    Times(Items<i32>),
    /// Indices into a symbol domain.
    Enums(Arc<Domain>, Items<i32>),
    /// Any items: strings, lists of differing types and lengths, mixed
    /// atoms. Only a table holds one; taken out of a table it is a general
    /// list (see `Value::column`).
    Mixed(Items<Value>),
    /// A table of row dictionaries, retaining its schema even when empty.
    NestedTable(Arc<Table>),
}

/// Evaluate `$body` with `$v` bound to the payload, whatever the variant.
macro_rules! each {
    ($column:expr, $v:ident => $body:expr, $t:pat => $table:expr) => {
        match $column {
            Column::Bools($v) => $body,
            Column::Guids($v) => $body,
            Column::Bytes($v) => $body,
            Column::Shorts($v) => $body,
            Column::Ints($v) => $body,
            Column::Longs($v) => $body,
            Column::Reals($v) => $body,
            Column::Floats($v) => $body,
            Column::Chars($v) => $body,
            Column::Symbols($v) => $body,
            Column::Timestamps($v) => $body,
            Column::Months($v) => $body,
            Column::Dates($v) => $body,
            Column::Datetimes($v) => $body,
            Column::Timespans($v) => $body,
            Column::Minutes($v) => $body,
            Column::Seconds($v) => $body,
            Column::Times($v) => $body,
            Column::Enums(_, $v) => $body,
            Column::Mixed($v) => $body,
            Column::NestedTable($t) => $table,
        }
    };
}

/// Build the same variant from `$body`, computed from the payload `$v`.
macro_rules! map_same {
    ($column:expr, $v:ident => $body:expr, $t:pat => $table:expr) => {
        match $column {
            Column::Bools($v) => Column::Bools($body),
            Column::Guids($v) => Column::Guids($body),
            Column::Bytes($v) => Column::Bytes($body),
            Column::Shorts($v) => Column::Shorts($body),
            Column::Ints($v) => Column::Ints($body),
            Column::Longs($v) => Column::Longs($body),
            Column::Reals($v) => Column::Reals($body),
            Column::Floats($v) => Column::Floats($body),
            Column::Chars($v) => Column::Chars($body),
            Column::Symbols($v) => Column::Symbols($body),
            Column::Timestamps($v) => Column::Timestamps($body),
            Column::Months($v) => Column::Months($body),
            Column::Dates($v) => Column::Dates($body),
            Column::Datetimes($v) => Column::Datetimes($body),
            Column::Timespans($v) => Column::Timespans($body),
            Column::Minutes($v) => Column::Minutes($body),
            Column::Seconds($v) => Column::Seconds($body),
            Column::Times($v) => Column::Times($body),
            Column::Enums(domain, $v) => Column::Enums(Arc::clone(domain), $body),
            Column::Mixed($v) => Column::Mixed($body),
            Column::NestedTable($t) => Column::NestedTable($table),
        }
    };
}

/// Pairs each column variant with its atom variant.
macro_rules! atoms {
    ($m:ident) => {
        $m! {
            Bools Bool, Guids Guid, Bytes Byte, Shorts Short, Ints Int, Longs Long, Reals Real, Floats Float,
            Chars Char, Symbols Symbol, Timestamps Timestamp, Months Month, Dates Date, Datetimes Datetime,
            Timespans Timespan, Minutes Minute, Seconds Second, Times Time
        }
    };
}

/// An item as an ordered, hashable key, for checking attributes. Nulls
/// order first, floats by value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key {
    Int(i64),
    /// A float's order-preserving bit pattern.
    Float(u64),
    Text(Sym),
    Bytes([u8; 16]),
}

impl Key {
    fn float(f: f64) -> Self {
        if f.is_nan() {
            return Self::Float(0);
        }
        let bits = if f == 0.0 { 0 } else { f.to_bits() };
        Self::Float(if bits >> 63 == 1 { !bits } else { bits | 1 << 63 })
    }

    fn of(value: &Value) -> Self {
        match value {
            Value::Bool(b) => Self::Int(i64::from(*b)),
            Value::Byte(b) | Value::Char(b) => Self::Int(i64::from(*b)),
            Value::Short(n) => Self::Int(i64::from(*n)),
            Value::Int(n) | Value::Month(n) | Value::Date(n) | Value::Minute(n) | Value::Second(n) | Value::Time(n) => {
                Self::Int(i64::from(*n))
            }
            Value::Long(n) | Value::Timestamp(n) | Value::Timespan(n) => Self::Int(*n),
            Value::Real(f) => Self::float(f64::from(*f)),
            Value::Float(f) | Value::Datetime(f) => Self::float(*f),
            Value::Symbol(s) => Self::Text(*s),
            Value::Enum(d, i) => Self::of(&d.resolve_value(*i)),
            Value::Guid(g) => Self::Bytes(*g),
            _ => Self::Int(0),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableError {
    DuplicateColumn(String),
    MissingColumn(String),
    Length,
    Schema,
    Type,
    Capacity,
}

impl fmt::Display for TableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateColumn(name) => write!(f, "duplicate column {name}"),
            Self::MissingColumn(name) => write!(f, "missing column {name}"),
            Self::Length => f.write_str("columns have different lengths"),
            Self::Schema => f.write_str("batch has a different ordered schema"),
            Self::Type => f.write_str("column has the wrong type"),
            Self::Capacity => f.write_str("batch exceeds available capacity"),
        }
    }
}

impl std::error::Error for TableError {}

/// Floats compare by bit pattern, so a null equals itself.
fn same_bits<T: Copy, B: PartialEq>(a: &[T], b: &[T], bits: impl Fn(T) -> B) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(&x, &y)| bits(x) == bits(y))
}

impl PartialEq for Column {
    fn eq(&self, other: &Self) -> bool {
        self.attr() == other.attr() && self.same_contents(other)
    }
}

impl Column {
    /// Exact contents, ignoring only the outer attribute. A nested column
    /// keeps its inner schema and attributes. Floating payloads compare by bits.
    pub(crate) fn same_contents(&self, other: &Self) -> bool {
        use Column::*;
        match (self, other) {
            (Reals(a), Reals(b)) => same_bits(a, b, f32::to_bits),
            (Floats(a), Floats(b)) | (Datetimes(a), Datetimes(b)) => same_bits(a, b, f64::to_bits),
            (Enums(d, a), Enums(e, b)) => d == e && **a == **b,
            (Bools(a), Bools(b)) => **a == **b,
            (Guids(a), Guids(b)) => **a == **b,
            (Bytes(a), Bytes(b)) | (Chars(a), Chars(b)) => **a == **b,
            (Shorts(a), Shorts(b)) => **a == **b,
            (Ints(a), Ints(b))
            | (Months(a), Months(b))
            | (Dates(a), Dates(b))
            | (Minutes(a), Minutes(b))
            | (Seconds(a), Seconds(b))
            | (Times(a), Times(b)) => **a == **b,
            (Longs(a), Longs(b))
            | (Timestamps(a), Timestamps(b))
            | (Timespans(a), Timespans(b)) => **a == **b,
            (Symbols(a), Symbols(b)) => **a == **b,
            (NestedTable(a), NestedTable(b)) => a.columns() == b.columns(),
            (Mixed(a), Mixed(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.identical(y))
            }
            _ => false,
        }
    }
}

impl Eq for Column {}

impl Column {
    /// True for a fixed-width result with no mapped backing and no
    /// aliases. A caller owning this column can export it after releasing
    /// evaluator state without changing observable q reference counts.
    pub fn independent_payload(&self) -> bool {
        matches!(self.type_code(), 1 | 2 | 4..=10 | 12..=19)
            && each!(self, items => !items.is_mapped() && items.owners() == 1, _ => false)
    }

    pub(crate) fn owners(&self) -> usize { each!(self, items => items.owners(), t => Arc::strong_count(t)) }

    pub(crate) fn touch_mapped(&self) {
        match self {
            Column::Mixed(items) => items.iter().for_each(Value::touch_mapped),
            column => each!(column, items => items.touch_mapped(), t => t.columns.iter().for_each(|(_, c)| c.touch_mapped())),
        }
    }

    pub fn len(&self) -> usize {
        each!(self, v => v.len(), t => t.row_count())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The q type number of this vector.
    pub fn type_code(&self) -> i16 {
        match self {
            Self::Bools(_) => 1,
            Self::Guids(_) => 2,
            Self::Bytes(_) => 4,
            Self::Shorts(_) => 5,
            Self::Ints(_) => 6,
            Self::Longs(_) => 7,
            Self::Reals(_) => 8,
            Self::Floats(_) => 9,
            Self::Chars(_) => 10,
            Self::Symbols(_) => 11,
            Self::Timestamps(_) => 12,
            Self::Months(_) => 13,
            Self::Dates(_) => 14,
            Self::Datetimes(_) => 15,
            Self::Timespans(_) => 16,
            Self::Minutes(_) => 17,
            Self::Seconds(_) => 18,
            Self::Times(_) => 19,
            Self::Enums(..) => 20,
            Self::Mixed(_) => 0,
            Self::NestedTable(_) => 98,
        }
    }

    /// The atom at `index`, which must be in range.
    pub fn item(&self, index: usize) -> Value {
        macro_rules! item {
            ($($column:ident $atom:ident),*) => {
                match self {
                    $(Self::$column(v) => Value::$atom(v[index]),)*
                    Self::Enums(domain, v) => Value::Enum(Arc::clone(domain), v[index]),
                    Self::Mixed(v) => v[index].clone(),
                    Self::NestedTable(t) => Value::row(t, Some(index)),
                }
            };
        }
        atoms!(item)
    }

    /// The null of this column's type, as returned for an index out of range.
    pub fn null_item(&self) -> Value {
        match self {
            Self::Bools(_) => Value::Bool(false),
            Self::Guids(_) => Value::Guid([0; 16]),
            Self::Bytes(_) => Value::Byte(0),
            Self::Shorts(_) => Value::Short(i16::MIN),
            Self::Ints(_) => Value::Int(i32::MIN),
            Self::Longs(_) => Value::Long(i64::MIN),
            Self::Reals(_) => Value::Real(f32::NAN),
            Self::Floats(_) => Value::Float(f64::NAN),
            Self::Chars(_) => Value::Char(b' '),
            Self::Symbols(_) => Value::Symbol(Sym::new("")),
            Self::Timestamps(_) => Value::Timestamp(i64::MIN),
            Self::Months(_) => Value::Month(i32::MIN),
            Self::Dates(_) => Value::Date(i32::MIN),
            Self::Datetimes(_) => Value::Datetime(f64::NAN),
            Self::Timespans(_) => Value::Timespan(i64::MIN),
            Self::Minutes(_) => Value::Minute(i32::MIN),
            Self::Seconds(_) => Value::Second(i32::MIN),
            Self::Times(_) => Value::Time(i32::MIN),
            Self::Enums(domain, _) => Value::Enum(Arc::clone(domain), i32::MIN),
            Self::NestedTable(t) => Value::row(t, None),
            Self::Mixed(v) => crate::ops::index::item_or_null(&Value::List(v.clone()), -1),
        }
    }

    /// Repeat an atom `count` times, or `None` when the value is not an atom.
    pub fn repeat(atom: &Value, count: usize) -> Option<Self> {
        macro_rules! repeat {
            ($($column:ident $atom:ident),*) => {
                Some(match atom {
                    $(Value::$atom(x) => Self::$column(vec![*x; count].into()),)*
                    Value::Enum(domain, i) => Self::Enums(Arc::clone(domain), vec![*i; count].into()),
                    _ => return None,
                })
            };
        }
        atoms!(repeat)
    }

    /// Copy the retained slice of a flat column and pad the vacated end.
    pub(crate) fn shifted(&self, n: i64, fill: &Value) -> Option<Self> {
        fn copy<T: Copy>(src: &[T], fill: T, n: i64) -> Items<T> {
            let gap = n.unsigned_abs().min(src.len() as u64) as usize;
            let mut out = Vec::with_capacity(src.len());
            if n < 0 {
                out.extend_from_slice(&src[gap..]);
                out.resize(src.len(), fill);
            } else {
                out.resize(gap, fill);
                out.extend_from_slice(&src[..src.len() - gap]);
            }
            out.into()
        }
        macro_rules! shift {
            ($($column:ident $atom:ident),*) => {
                Some(match (self, fill) {
                    $((Self::$column(src), Value::$atom(x)) => Self::$column(copy(src, *x, n)),)*
                    (Self::Enums(d, src), Value::Enum(e, i)) if d == e => Self::Enums(Arc::clone(d), copy(src, *i, n)),
                    _ => return None,
                })
            };
        }
        atoms!(shift)
    }

    /// Share a flat, owned payload under an independent logical reference
    /// count. Mixed cells can hold observable aliases. A mapped source and
    /// a column with attributes still need the caller's normal conversion.
    pub(crate) fn fork_unattributed(&self) -> Option<Self> {
        if self.attr() != Attr::None || matches!(self, Self::Mixed(_)) || each!(self, v => v.is_mapped(), _ => true) {
            return None;
        }
        Some(map_same!(self, v => v.fork_result(), t => Arc::clone(t)))
    }

    pub(crate) fn gather_all(&self) -> Self {
        self.fork_unattributed()
            .unwrap_or_else(|| self.gather(0..self.len()))
    }

    /// A table column from a list: a vector as it is, a general list as a
    /// general column. `None` for anything else.
    pub fn of_list(value: Value) -> Option<Self> {
        match value {
            Value::Vector(column) => Some(column),
            Value::List(items) => Some(Self::Mixed(items)),
            Value::Table(t) => Some(Self::NestedTable(t)),
            _ => None,
        }
    }

    /// A column of these items: typed when they are atoms of one type,
    /// general otherwise.
    pub fn from_values(items: Vec<Value>) -> Self {
        Self::from_atoms(&items).unwrap_or_else(|| Self::Mixed(items.into()))
    }

    /// A column holding one atom.
    pub fn singleton(atom: &Value) -> Option<Self> {
        Self::repeat(atom, 1)
    }

    /// A column of atoms that all have this one type, or `None`.
    pub fn from_atoms(items: &[Value]) -> Option<Self> {
        macro_rules! collect {
            ($($column:ident $atom:ident),*) => {
                Some(match items.first()? {
                    $(Value::$atom(_) => {
                        if !items.iter().all(|v| matches!(v, Value::$atom(_))) {
                            return None;
                        }
                        Self::$column(items.iter().map(|item| match item {
                            Value::$atom(x) => *x,
                            _ => unreachable!(),
                        }).collect())
                    },)*
                    Value::Enum(domain, _) => {
                        let mut out = Vec::new();
                        for item in items {
                            let Value::Enum(d, i) = item else { return None };
                            if d != domain { return None; }
                            out.push(*i);
                        }
                        Self::Enums(Arc::clone(domain), out.into())
                    }
                    _ => return None,
                })
            }
        }
        atoms!(collect)
    }

    /// Append an atom of the same type.
    pub(crate) fn push(&mut self, atom: &Value) -> Option<()> {
        macro_rules! push {
            ($($column:ident $atom:ident),*) => {
                match (self, atom) {
                    $((Self::$column(v), Value::$atom(x)) => v.make_mut().push(*x),)*
                    (Self::Enums(d, v), Value::Enum(e, i)) if d == e => v.make_mut().push(*i),
                    (Self::Mixed(v), item) => v.make_mut().push(item.clone()),
                    (Self::NestedTable(t), row) => *t = Arc::new(t.with_row(row, None)?),
                    _ => return None,
                }
            };
        }
        atoms!(push);
        Some(())
    }

    /// Replace item `index` with an atom of the same type, copying the
    /// items first if they are shared. False when the types differ.
    pub(crate) fn set(&mut self, index: usize, atom: &Value) -> bool {
        macro_rules! set {
            ($($column:ident $atom:ident),*) => {
                match (self, atom) {
                    $((Self::$column(v), Value::$atom(x)) => v.make_mut()[index] = *x,)*
                    (Self::Enums(d, v), Value::Enum(e, i)) if d == e => v.make_mut()[index] = *i,
                    (Self::Mixed(v), item) => v.make_mut()[index] = item.clone(),
                    (Self::NestedTable(t), row) => {
                        /*
                         * Validate the entire incoming child row before
                         * detaching any payload. A late mismatch must not
                         * leave a partial edit visible to a fallback caller.
                         */
                        if index >= t.row_count() || !t.accepts_row(row) { return false; }
                        let Value::Dict(d) = row else { unreachable!() };
                        let child = Arc::make_mut(t);
                        for (i, (_, column)) in child.columns.iter_mut().enumerate() {
                            let item = d.values().item(i).expect("row prevalidated");
                            assert!(column.set(index, &item));
                        }
                        child.attr = Attr::None;
                    }
                    _ => return false,
                }
            };
        }
        atoms!(set);
        true
    }

    /// Install one value per selected row, detaching a shared buffer only
    /// on the first write. Nested rows still require schema validation.
    pub(crate) fn set_rows(&mut self, rows: &[usize], incoming: &Self) -> bool {
        macro_rules! assign {
            ($($column:ident $atom:ident),*) => {
                match (self, incoming) {
                    $((Self::$column(dst), Self::$column(src)) => dst.set_rows(rows, src),)*
                    (Self::Enums(d, dst), Self::Enums(e, src)) if d == e => dst.set_rows(rows, src),
                    (Self::Mixed(dst), src) => {
                        if !rows.is_empty() {
                            let out = dst.make_mut();
                            for (i, &row) in rows.iter().enumerate() {
                                out[row] = src.item(i);
                            }
                        }
                    }
                    (dst @ Self::NestedTable(_), Self::NestedTable(_)) => {
                        return rows.iter().enumerate().all(|(i, &row)| dst.set(row, &incoming.item(i)));
                    }
                    _ => return false,
                }
            };
        }
        atoms!(assign);
        true
    }

    /// Contiguous gather for validated simple-vector slices and .Q.fc chunks.
    pub(crate) fn simple_chunk(&self, range: std::ops::Range<usize>) -> Self {
        assert!((1..=19).contains(&self.type_code()));
        map_same!(self, v => v.contiguous(range), table => table.clone())
    }

    /// Keep the given rows, in order. Selecting homogeneous atoms out of a
    /// general column collapses to a typed vector, matching q.
    pub fn select_rows(&self, rows: &[usize]) -> Self {
        fn gather_copy<T: Copy + Send + Sync>(src: &[T], rows: &[usize]) -> Items<T> {
            let len = rows.len();
            let threads = crate::pool::query_threads(0);
            if threads <= 1 || len < 65_536 {
                return rows.iter().map(|&i| src[i]).collect();
            }
            struct MutPtr<T>(*mut T);
            impl<T> MutPtr<T> {
                #[inline]
                fn ptr(&self) -> *mut T {
                    self.0
                }
            }
            // SAFETY: Parallel workers write strictly disjoint index ranges.
            unsafe impl<T: Send> Send for MutPtr<T> {}
            unsafe impl<T: Send> Sync for MutPtr<T> {}

            let mut out: Vec<T> = Vec::with_capacity(len);
            let dst = MutPtr(out.as_mut_ptr());
            let n_threads = threads.min(len / 32_768).max(1);
            let step = (len.div_ceil(n_threads) + 127) & !127;
            crate::pool::for_each_task(n_threads, |tid| {
                let start = (tid * step).min(len);
                let end = (start + step).min(len);
                let base = dst.ptr();
                for i in start..end {
                    let val = src[rows[i]];
                    unsafe { base.add(i).write(val); }
                }
            });
            // SAFETY: Every element in `0..len` was initialized above.
            unsafe { out.set_len(len); }
            out.into()
        }

        if rows.len() >= 65_536 {
            return match self {
                Self::Bools(v) => Self::Bools(gather_copy(v, rows)),
                Self::Guids(v) => Self::Guids(gather_copy(v, rows)),
                Self::Bytes(v) => Self::Bytes(gather_copy(v, rows)),
                Self::Shorts(v) => Self::Shorts(gather_copy(v, rows)),
                Self::Ints(v) => Self::Ints(gather_copy(v, rows)),
                Self::Longs(v) => Self::Longs(gather_copy(v, rows)),
                Self::Reals(v) => Self::Reals(gather_copy(v, rows)),
                Self::Floats(v) => Self::Floats(gather_copy(v, rows)),
                Self::Chars(v) => Self::Chars(gather_copy(v, rows)),
                Self::Symbols(v) => Self::Symbols(gather_copy(v, rows)),
                Self::Timestamps(v) => Self::Timestamps(gather_copy(v, rows)),
                Self::Months(v) => Self::Months(gather_copy(v, rows)),
                Self::Dates(v) => Self::Dates(gather_copy(v, rows)),
                Self::Datetimes(v) => Self::Datetimes(gather_copy(v, rows)),
                Self::Timespans(v) => Self::Timespans(gather_copy(v, rows)),
                Self::Minutes(v) => Self::Minutes(gather_copy(v, rows)),
                Self::Seconds(v) => Self::Seconds(gather_copy(v, rows)),
                Self::Times(v) => Self::Times(gather_copy(v, rows)),
                Self::Enums(d, v) => Self::Enums(Arc::clone(d), gather_copy(v, rows)),
                _ => self.gather(rows.iter().copied()),
            };
        }
        self.gather(rows.iter().copied())
    }

    /// Keep a typed, independent selection even when the source is mapped.
    pub(crate) fn gather(&self, rows: impl ExactSizeIterator<Item = usize> + Clone) -> Self {
        if let Self::Mixed(v) = self {
            return if rows.len() == 0 {
                Self::Mixed(Vec::new().into())
            } else {
                Self::from_values(rows.map(|i| v[i].clone()).collect())
            };
        }
        #[allow(clippy::clone_on_copy)]
        let column = map_same!(self, v => rows.map(|i| v[i].clone()).collect(), t => Arc::new(t.gather(rows)));
        column
    }

    /// Like gather, clear attributes and collapse homogeneous mixed cells.
    pub(crate) fn cycled(&self, start: usize, len: usize) -> Result<Self, TryReserveError> {
        if let Self::Mixed(v) = self {
            return Ok(Self::from_values(v.cycled(start, len)?));
        }
        Ok(map_same!(self, v => v.cycled(start, len)?.into(), t => Arc::new(t.cycled(start, len)?)))
    }

    fn supports_sorted_proof(&self) -> bool {
        /*
         * Domain changes can change enumeration order without changing
         * ordinal bytes. Only retain proofs for primitive flat buffers.
         */
        !matches!(self, Self::Enums(..) | Self::Mixed(_) | Self::NestedTable(_))
    }

    fn sorted_checked(&self) -> bool {
        self.supports_sorted_proof() && each!(self, v => v.sorted_checked(), _ => false)
    }

    fn retain_sorted_proof(&mut self) {
        each!(self, v => v.retain_sorted_proof(), _ => unreachable!())
    }

    /// Reserve room for more items. The data, and so the attribute, is
    /// unchanged.
    pub(crate) fn try_reserve(&mut self, additional: usize) -> Result<(), TableError> {
        let attr = self.attr();
        let checked = self.sorted_checked();
        let reserved = each!(&mut *self, v => v.make_mut().try_reserve(additional).map_err(|_| TableError::Capacity),
            t => Arc::make_mut(t).columns.iter_mut().try_for_each(|(_, c)| c.try_reserve(additional)));
        *self = self.with_attr(attr);
        if checked { self.retain_sorted_proof(); }
        reserved
    }

    fn truncate(&mut self, len: usize) {
        each!(self, v => v.make_mut().truncate(len), t => Arc::make_mut(t).truncate(len))
    }

    /// Join nonempty primitive chunks, dropping attributes as an ordinary
    /// pairwise join would. Singletons, empties and domains need the caller's
    /// usual aliasing and type resolution rules.
    pub(crate) fn concat_chunks(items: &[Value]) -> Result<Option<Self>, TableError> {
        fn flatten<T: Copy>(
            items: &[Value],
            chunk: impl Fn(&Value) -> Option<&[T]>,
        ) -> Result<Option<Vec<T>>, TableError> {
            let mut total = 0usize;
            for item in items {
                let Some(xs) = chunk(item).filter(|xs| !xs.is_empty()) else {
                    return Ok(None);
                };
                total = total.checked_add(xs.len()).ok_or(TableError::Capacity)?;
            }
            let mut out = Vec::new();
            out.try_reserve_exact(total)
                .map_err(|_| TableError::Capacity)?;
            for item in items {
                out.extend_from_slice(chunk(item).expect("validated chunk"));
            }
            Ok(Some(out))
        }

        let [Value::Vector(first), _, ..] = items else {
            return Ok(None);
        };
        macro_rules! concat {
            ($($column:ident $atom:ident),*) => {
                match first {
                    $(Self::$column(_) => flatten(items, |v| match v {
                        Value::Vector(Self::$column(xs)) => Some(&xs[..]),
                        _ => None,
                    })?.map(|v| Self::$column(v.into())),)*
                    _ => None,
                }
            };
        }
        Ok(atoms!(concat))
    }

    /// Append a column of the same type and, for enumerations, domain. The
    /// attribute stays only if the combined items still have it.
    pub(crate) fn extend(&mut self, other: Self) -> Result<(), TableError> {
        let attr = self.attr();
        let prefix = if attr == Attr::Sorted && self.sorted_checked() { self.len() } else { 0 };
        macro_rules! extend {
            ($($column:ident $atom:ident),*) => {
                match (&mut *self, other) {
                    $((Self::$column(v), Self::$column(o)) => v.make_mut().extend_from_slice(&o),)*
                    (Self::Enums(d, v), Self::Enums(e, o)) if *d == e => v.make_mut().extend_from_slice(&o),
                    (Self::NestedTable(t), Self::NestedTable(incoming)) => {
                        t.check_append_schema(&incoming)?;
                        let target = Arc::make_mut(t);
                        target.attr = Attr::None;
                        for ((_, col), (_, other)) in target.columns.iter_mut().zip(incoming.columns.iter()) {
                            col.extend(other.clone())?;
                        }
                    }
                    (Self::Mixed(v), Self::Mixed(o)) => v.make_mut().extend_from_slice(&o),
                    _ => return Err(TableError::Type),
                }
            };
        }
        atoms!(extend);
        if attr == Attr::Sorted && self.supports_sorted_proof() {
            /*
             * Validate the boundary as well as the new suffix. The first
             * extension of an untrusted sorted column scans the full input.
             */
            if (prefix.saturating_sub(1)..self.len()).map(|i| Key::of(&self.item(i))).is_sorted() {
                *self = self.with_attr(attr);
                self.retain_sorted_proof();
            }
        } else if self.has(attr) {
            *self = self.with_attr(attr);
        }
        Ok(())
    }

    pub fn attr(&self) -> Attr {
        each!(self, v => v.attr(), t => t.attr())
    }

    /// An index derived from this column's items, built on first use and
    /// kept until the items change.
    pub(crate) fn cached<I: std::any::Any + Send + Sync>(&self, build: impl FnOnce() -> I) -> Arc<I> {
        each!(self, v => v.cached(build), _ => Arc::new(build()))
    }

    /// The same items with `attr`. Callers check `has` first.
    pub fn with_attr(&self, attr: Attr) -> Self {
        map_same!(self, v => v.clone().with_attr(attr), t => if t.attr() == attr { t.clone() } else { Arc::new((**t).clone().with_attr(attr)) })
    }

    /// Whether the items have the property `attr` promises: ascending for
    /// `s#` (nulls first), distinct for `u#`, equal items adjacent for `p#`.
    pub fn has(&self, attr: Attr) -> bool {
        if let Self::Mixed(items) = self {
            return list_has(items, attr);
        }
        if matches!(self, Self::NestedTable(_)) {
            if matches!(attr, Attr::None | Attr::Grouped) { return true; }
            return list_has(&(0..self.len()).map(|i| self.item(i)).collect::<Vec<_>>(), attr);
        }
        let mut keys = (0..self.len()).map(|i| Key::of(&self.item(i)));
        match attr {
            Attr::None | Attr::Grouped => true,
            Attr::Sorted => keys.is_sorted(),
            Attr::Unique => {
                let mut seen = HashSet::new();
                keys.all(|key| seen.insert(key))
            }
            Attr::Parted => {
                let mut seen = HashSet::new();
                let mut previous = None;
                keys.all(|key| previous.replace(key) == Some(key) || seen.insert(key))
            }
        }
    }

    /// Enumerations resolved to the symbols they stand for; other columns
    /// unchanged.
    pub fn resolved(&self) -> Self {
        match self {
            Self::Enums(domain, indices) if domain.uses_ordinals() => {
                Self::Longs(indices.iter().map(|&i| if i == i32::MIN { i64::MIN } else { i64::from(i) }).collect::<Items<_>>().with_attr(indices.attr()))
            }
            Self::Enums(domain, indices) => {
                Self::Symbols(indices.iter().map(|&i| domain.resolve(i)).collect::<Items<_>>().with_attr(indices.attr()))
            }
            column => column.clone(),
        }
    }

    /// Whether two columns can share a table column: the same type, and for
    /// enumerations the same domain.
    pub(crate) fn same_type(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::NestedTable(t), Self::NestedTable(u)) => t.check_append_schema(u).is_ok(),
            (Self::Enums(d, _), Self::Enums(e, _)) => d == e,
            _ => mem::discriminant(self) == mem::discriminant(other),
        }
    }
}

/// `Column::has` for general items, in q's order across types.
pub(crate) fn list_has(items: &[Value], attr: Attr) -> bool {
    use std::cmp::Ordering;
    let cmp = crate::ops::order::cmp;
    let same = |a: &Value, b: &Value| cmp(a, b) == Ordering::Equal && a.type_code() == b.type_code();
    let unique = |mut values: Vec<&Value>| {
        /*
         * The value order equates some atoms with different type tags.
         * Include the tag to keep equal values of the same type adjacent.
         */
        values.sort_unstable_by(|a, b| cmp(a, b).then_with(|| a.type_code().cmp(&b.type_code())));
        values.windows(2).all(|w| !same(w[0], w[1]))
    };
    match attr {
        Attr::None | Attr::Grouped => true,
        Attr::Sorted => items.windows(2).all(|w| crate::ops::order::mixed_order(&w[0], &w[1]) != Ordering::Greater),
        Attr::Unique => unique(items.iter().collect()),
        Attr::Parted => unique(items.iter().enumerate()
            .filter(|&(i, v)| i == 0 || !same(&items[i - 1], v)).map(|(_, v)| v).collect()),
    }
}

/// Columns stay in schema order. All columns have the same length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    columns: Vec<(String, Column)>,
    /// `s#` on a table: its rows ascend.
    attr: Attr,
}

impl Table {
    pub fn new(columns: Vec<(String, Column)>) -> Result<Self, TableError> {
        let count = columns.first().map_or(0, |(_, c)| c.len());
        let mut names = HashSet::new();
        for (name, col) in &columns {
            if !names.insert(name.as_str()) {
                return Err(TableError::DuplicateColumn(name.clone()));
            }
            if col.len() != count {
                return Err(TableError::Length);
            }
        }
        Ok(Self { columns, attr: Attr::None })
    }

    /// A table whose column names may repeat, as `flip` allows. Lookup by
    /// name finds the first.
    pub fn with_any_names(columns: Vec<(String, Column)>) -> Result<Self, TableError> {
        let count = columns.first().map_or(0, |(_, c)| c.len());
        if columns.iter().any(|(_, c)| c.len() != count) {
            return Err(TableError::Length);
        }
        Ok(Self { columns, attr: Attr::None })
    }

    pub fn attr(&self) -> Attr {
        self.attr
    }

    /// The same table with an attribute. Callers check that it holds.
    pub fn with_attr(mut self, attr: Attr) -> Self {
        self.attr = attr;
        self
    }

    pub fn columns(&self) -> &[(String, Column)] {
        &self.columns
    }

    pub fn row_count(&self) -> usize {
        self.columns.first().map_or(0, |(_, col)| col.len())
    }

    pub(crate) fn into_columns(self) -> Vec<(String, Column)> {
        self.columns
    }

    fn accepts_row(&self, row: &Value) -> bool {
        let Value::Dict(d) = row else { return false };
        let Value::Vector(Column::Symbols(keys)) = d.keys() else { return false };
        keys.len() == self.columns.len() && keys.iter().zip(&self.columns).enumerate().all(|(i,(key,(name,c)))| {
            if key.name_key() != name.as_str() { return false; }
            let Some(v) = d.values().item(i) else { return false };
            match (c, &v) {
                (Column::NestedTable(t), v) => t.accepts_row(v),
                (Column::Mixed(_), _) => true,
                (Column::Enums(a, _), Value::Enum(b, _)) => a == b,
                (c, v) => v.is_atom() && v.type_code() == -c.type_code(),
            }
        })
    }

    fn with_row(&self, row: &Value, index: Option<usize>) -> Option<Self> {
        let Value::Dict(dict) = row else { return None };
        let Value::Vector(Column::Symbols(keys)) = dict.keys() else { return None };
        if keys.len() != self.columns.len() || index.is_some_and(|i| i >= self.row_count()) { return None; }
        let mut result = self.clone();
        for ((key, (name, column)), i) in keys.iter().zip(&mut result.columns).zip(0..) {
            if key.name_key() != name.as_str() { return None; }
            let item = dict.values().item(i)?;
            match index {
                Some(index) if !column.set(index, &item) => return None,
                Some(_) => (),
                None => column.push(&item)?,
            }
        }
        result.attr = Attr::None;
        Some(result)
    }

    pub fn column(&self, name: &str) -> Result<&Column, TableError> {
        self.columns.iter().find(|(n, _)| n == name).map(|(_, c)| c)
            .ok_or_else(|| TableError::MissingColumn(name.into()))
    }

    pub(crate) fn check_append_schema(&self, batch: &Table) -> Result<(), TableError> {
        if self.columns.len() != batch.columns.len() {
            return Err(TableError::Schema);
        }
        for ((name, col), (incoming_name, incoming)) in self.columns.iter().zip(&batch.columns) {
            if name != incoming_name || !col.same_type(incoming) {
                return Err(TableError::Schema);
            }
        }
        Ok(())
    }

    /// Append a batch with the same ordered schema. All fallible checks
    /// and reservations complete before any row becomes visible.
    pub fn append(&mut self, batch: Table) -> Result<(), TableError> {
        self.check_append_schema(&batch)?;
        let additional = batch.row_count();
        for (_, col) in &mut self.columns {
            col.try_reserve(additional)?;
        }
        self.attr = Attr::None;
        for ((_, col), (_, incoming)) in self.columns.iter_mut().zip(batch.columns) {
            col.extend(incoming).expect("batch schema was validated");
        }
        Ok(())
    }

    /// Preorder snapshot. No allocation for ordinary unmarked tables.
    pub(crate) fn append_attributes(&self) -> Vec<Attr> {
        fn collect(t: &Table, out: &mut Vec<Attr>) {
            out.push(t.attr);
            for (_, c) in &t.columns {
                match c {
                    Column::NestedTable(child) => collect(child, out),
                    _ => out.push(c.attr()),
                }
            }
        }
        let mut out = Vec::new();
        if self.attr != Attr::None || self.columns.iter().any(|(_, c)| {
            c.attr() != Attr::None || matches!(c, Column::NestedTable(_))
        }) {
            collect(self, &mut out);
        }
        out
    }

    pub(crate) fn restore_attributes(&mut self, attrs: Vec<Attr>) {
        fn restore(t: &mut Table, attrs: &mut impl Iterator<Item=Attr>) {
            t.attr = attrs.next().expect("saved table attribute");
            for (_, c) in &mut t.columns {
                match c {
                    Column::NestedTable(child) => restore(Arc::make_mut(child), attrs),
                    _ => *c = c.with_attr(attrs.next().expect("saved column attribute")),
                }
            }
        }
        if !attrs.is_empty() {
            restore(self, &mut attrs.into_iter());
        }
    }

    /// Drop rows from the end, keeping the first `rows`.
    pub(crate) fn truncate(&mut self, rows: usize) {
        for (_, column) in &mut self.columns {
            column.truncate(rows);
        }
    }

    /// Keep the given rows, in order, retaining column order and empty column types.
    pub fn select_rows(&self, rows: &[usize]) -> Self {
        let columns = self
            .columns
            .iter()
            .map(|(n, col)| (n.clone(), col.select_rows(rows)))
            .collect();
        Self { columns, attr: Attr::None }
    }

    pub(crate) fn gather(&self, rows: impl ExactSizeIterator<Item = usize> + Clone) -> Self {
        let columns = self.columns.iter().map(|(n, col)| (n.clone(), col.gather(rows.clone()))).collect();
        Self { columns, attr: Attr::None }
    }

    pub(crate) fn gather_all(&self) -> Self {
        let columns = self
            .columns
            .iter()
            .map(|(n, c)| (n.clone(), c.gather_all()))
            .collect();
        Self {
            columns,
            attr: Attr::None,
        }
    }

    pub(crate) fn cycled(&self, start: usize, len: usize) -> Result<Self, TryReserveError> {
        let mut columns = Vec::with_capacity(self.columns.len());
        for (name, col) in &self.columns {
            columns.push((name.clone(), col.cycled(start, len)?));
        }
        Ok(Self {
            columns,
            attr: Attr::None,
        })
    }

    /// Select by symbol equality, retaining column order and empty column types.
    pub fn select_symbol(&self, name: &str, symbol: &str) -> Result<Self, TableError> {
        let Column::Symbols(symbols) = self.column(name)?.resolved() else { return Err(TableError::Type) };
        let rows: Vec<_> = symbols.iter().enumerate()
            .filter_map(|(i, s)| s.eq_str(symbol).then_some(i)).collect();
        Ok(self.select_rows(&rows))
    }

    /// q long products wrap to 64 bits. A null operand produces a null
    /// product, and sum skips null products (including the null bit pattern).
    pub fn sum_product(&self, left: &str, right: &str) -> Result<Value, TableError> {
        let (Column::Longs(x), Column::Longs(y)) = (self.column(left)?, self.column(right)?) else {
            return Err(TableError::Type);
        };
        let sum = x.iter().zip(y)
            .filter(|(a, b)| **a != i64::MIN && **b != i64::MIN)
            .map(|(a, b)| a.wrapping_mul(*b))
            .filter(|&p| p != i64::MIN)
            .fold(0i64, i64::wrapping_add);
        Ok(Value::Long(sum))
    }

    /// The row at `index` as column values, or nulls when out of range.
    pub fn row(&self, index: Option<usize>) -> Vec<Value> {
        self.columns.iter().map(|(_, c)| match index {
            Some(i) if i < c.len() => c.item(i),
            _ => c.null_item(),
        }).collect()
    }
}

#[test]
fn whole_selection_copies_mappings_and_invalidates_forked_indexes_on_write() {
    let mapped = Items::<u8>::mapped(Arc::new(vec![3u8, 1, 2]), 1, 2);
    let Column::Bytes(copy) = Column::Bytes(mapped).gather_all() else {
        panic!()
    };
    assert_eq!(&*copy, &[1, 2]);
    assert!(!copy.is_mapped());
    let sorted = Column::Bytes(copy).with_attr(Attr::Sorted);
    assert_eq!(sorted.gather_all().attr(), Attr::None);
    let mixed = Column::Mixed(vec![Value::Long(1), Value::Long(2)].into());
    assert!(matches!(mixed.gather_all(), Column::Longs(_)));

    let parent = Column::Bytes(vec![1, 2].into());
    let Column::Bytes(original) = &parent else {
        panic!()
    };
    let cached = original.cached(|| 7usize);
    let mut child = parent.gather_all();
    assert!(child.set(0, &Value::Byte(4)));
    let Column::Bytes(updated) = child else {
        panic!()
    };
    assert_eq!(&*updated, &[4, 2]);
    assert_eq!(&**original, &[1, 2]);
    assert!(Arc::ptr_eq(&cached, &original.cached(|| 9usize)));
    assert_eq!(*updated.cached(|| 9usize), 9);
}

#[cfg(test)]
mod sorted_append_tests {
    use super::*;
    #[test]
    fn only_a_checked_immutable_prefix_can_skip_revalidation() {
        let longs = |v: Vec<i64>| Column::Longs(v.into());
        let mut bad = longs(vec![2,1]).with_attr(Attr::Sorted);
        bad.extend(longs(vec![3])).unwrap();
        assert_eq!(bad.attr(), Attr::None);
        let mut c = longs(vec![1,2]).with_attr(Attr::Sorted);
        c.extend(longs(vec![2,3])).unwrap();
        assert!(c.sorted_checked());
        let alias = c.clone();
        c.try_reserve(10).unwrap();
        assert!(c.sorted_checked());
        c.extend(longs(vec![2,4])).unwrap();
        assert_eq!(c.attr(), Attr::None);
        assert!(alias.sorted_checked());
        let Column::Longs(mut v) = alias else { unreachable!() };
        v.make_mut()[0] = 9;
        let mut c = Column::Longs(v).with_attr(Attr::Sorted);
        c.extend(longs(vec![10])).unwrap();
        assert_eq!(c.attr(), Attr::None);
    }
}
