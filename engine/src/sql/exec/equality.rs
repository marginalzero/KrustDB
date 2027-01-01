//! Exact column equalities can skip the Cartesian product. Keep the
//! ordinary executor for casts, mixed comparisons, NaNs and residuals.
use std::hash::{Hash, Hasher};
use super::{BinaryOp, BoundExpr, BoundJoinCond, ExecGuard, HashMap, SqlError, SqlType, SqlValue};

#[derive(PartialEq, Eq, Hash)]
enum Key<'a> {
    Number(i64),
    Bytes(&'a [u8]),
    Null,
}

fn key(value: &SqlValue) -> Option<Key<'_>> {
    use SqlValue as V;
    Some(match value {
        V::Null => Key::Null,
        V::Boolean(b) => Key::Number(i64::from(*b)),
        V::SmallInt(n) => Key::Number(i64::from(*n)),
        V::Integer(n) | V::Date(n) | V::IntervalMonth(n) => Key::Number(i64::from(*n)),
        V::BigInt(n) | V::Time(n) | V::Timestamp(n) | V::TimestampTz(n) | V::IntervalDayTime(n) => Key::Number(*n),
        V::Varchar(s) => Key::Bytes(s.as_bytes()),
        V::Varbinary(b) => Key::Bytes(b),
        _ => return None,
    })
}

struct Column {
    ordinal: usize,
    ty: SqlType,
    null_safe: bool,
}

#[derive(Default)]
pub(super) struct Columns {
    left: Vec<Column>,
    right: Vec<Column>,
}

impl Columns {
    pub(super) fn extract(condition: &BoundJoinCond, width: usize) -> Option<Self> {
        let mut out = Self::default();
        let mut push = |left, right, ty, null_safe| {
            out.left.push(Column { ordinal: left, ty, null_safe });
            out.right.push(Column { ordinal: right, ty, null_safe });
        };
        match condition {
            BoundJoinCond::Using(pairs) => {
                for &(left, right, ty) in pairs {
                    push(left, right, ty, false);
                }
            }
            BoundJoinCond::On(expr) => {
                let mut pending = vec![expr];
                while let Some(next) = pending.pop() {
                    let BoundExpr::Binary { op, left, right, compare_type, .. } = next else { return None };
                    if *op == BinaryOp::And {
                        pending.push(right);
                        pending.push(left);
                        continue;
                    }
                    if !matches!(op, BinaryOp::Eq | BinaryOp::IsNotDistinctFrom) { return None; }
                    let BoundExpr::ColumnRef { ordinal: a, .. } = left.as_ref() else { return None };
                    let BoundExpr::ColumnRef { ordinal: b, .. } = right.as_ref() else { return None };
                    let (a, b) = (*a.min(b), *a.max(b));
                    if a >= width || b < width { return None; }
                    push(a, b - width, (*compare_type)?, *op == BinaryOp::IsNotDistinctFrom);
                }
            }
            BoundJoinCond::None => return None,
        }
        (!out.left.is_empty()).then_some(out)
    }
}

// Each side borrows its own projection of a row. No text copies or heap
// allocations per tuple, even when the join has many key columns.
struct Tuple<'a> {
    row: &'a [SqlValue],
    columns: &'a [Column],
}

impl Tuple<'_> {
    fn valid(&self) -> bool {
        self.columns.iter().all(|c| {
            let v = &self.row[c.ordinal];
            v.is_null() || (v.data_type() == c.ty && key(v).is_some())
        })
    }

    fn values(&self) -> impl Iterator<Item = Key<'_>> {
        self.columns.iter().map(|c| key(&self.row[c.ordinal]).expect("validated equality column"))
    }
}

impl Hash for Tuple<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for v in self.values() { v.hash(state); }
    }
}

impl PartialEq for Tuple<'_> {
    fn eq(&self, other: &Self) -> bool { self.values().eq(other.values()) }
}

impl Eq for Tuple<'_> {}

enum Heads<'a> {
    Dense(usize, i64, Vec<usize>),
    Single(usize, HashMap<Key<'a>, usize>),
    Compound(&'a [Column], HashMap<Tuple<'a>, usize>),
}

// The last slot is reserved for a null-safe match. An out-of-range
// right key cannot match any left row, but still participates in outer joins.
fn slot(k: Key<'_>, lo: i64, len: usize) -> Option<usize> {
    match k {
        Key::Null => Some(len - 1),
        Key::Number(n) => {
            let i = usize::try_from(n.checked_sub(lo)?).ok()?;
            (i < len - 1).then_some(i)
        }
        Key::Bytes(_) => None,
    }
}

pub(super) struct Index<'a> {
    heads: Heads<'a>,
    next: Vec<usize>,
}

impl<'a> Index<'a> {
    fn single(
        left: &[Vec<SqlValue>], right: &'a [Vec<SqlValue>], l: &Column, r: &Column, guard: ExecGuard<'_>,
    ) -> Result<Option<Self>, SqlError> {
        let (mut lo, mut hi) = (i64::MAX, i64::MIN);
        for (i, row) in left.iter().enumerate() {
            if i & 1023 == 0 { guard.check()?; }
            let v = &row[l.ordinal];
            if !v.is_null() && v.data_type() != l.ty { return Ok(None); }
            let Some(k) = key(v) else { return Ok(None) };
            if let Key::Number(n) = k { lo = lo.min(n); hi = hi.max(n); }
        }
        let mut heads = if lo <= hi && hi.abs_diff(lo) < right.len() as u64 * 2 {
            Heads::Dense(l.ordinal, lo, vec![usize::MAX; hi.abs_diff(lo) as usize + 2])
        } else {
            Heads::Single(l.ordinal, HashMap::with_capacity(right.len()))
        };
        let mut next = vec![usize::MAX; right.len()];
        for (i, row) in right.iter().enumerate().rev() {
            if i & 1023 == 0 { guard.check()?; }
            let v = &row[r.ordinal];
            if v.is_null() {
                if !r.null_safe { continue; }
            } else if v.data_type() != r.ty {
                return Ok(None);
            }
            let Some(k) = key(v) else { return Ok(None) };
            match &mut heads {
                Heads::Dense(_, lo, table) => {
                    if let Some(p) = slot(k, *lo, table.len()) {
                        next[i] = std::mem::replace(&mut table[p], i);
                    }
                }
                Heads::Single(_, map) => next[i] = map.insert(k, i).unwrap_or(usize::MAX),
                Heads::Compound(..) => unreachable!(),
            }
        }
        Ok(Some(Self { heads, next }))
    }

    pub(super) fn build(
        left: &[Vec<SqlValue>],
        right: &'a [Vec<SqlValue>],
        columns: Option<&'a Columns>,
        guard: ExecGuard<'_>,
    ) -> Result<Option<Self>, SqlError> {
        let Some(columns) = columns else { return Ok(None) };
        let entry_size = if columns.left.len() == 1 { size_of::<(Key<'_>, usize)>() } else { size_of::<(Tuple<'_>, usize)>() };
        let bytes = right.len().saturating_mul(4 * entry_size);
        if left.len().saturating_mul(right.len()) < 64
            || guard.options.max_memory_bytes.is_some_and(|limit| bytes > limit)
            || !crate::memory::fits_scratch(bytes)
        {
            return Ok(None);
        }

        if let ([l], [r]) = (&columns.left[..], &columns.right[..]) {
            return Self::single(left, right, l, r, guard);
        }

        // Native inputs and USING may require conversions even when
        // the expression names a column. Validate every component.
        for (i, row) in left.iter().enumerate() {
            if i & 1023 == 0 { guard.check()?; }
            let tuple = Tuple { row, columns: &columns.left };
            if !tuple.valid() { return Ok(None); }
        }
        let mut heads = HashMap::with_capacity(right.len());
        let mut next = vec![usize::MAX; right.len()];
        // Reverse insertion preserves right-input order within duplicates.
        // Omitting ordinary NULLs on this side also rules out left NULL
        // matches at probe time. Null-safe components retain a distinct key.
        for (i, row) in right.iter().enumerate().rev() {
            if i & 1023 == 0 { guard.check()?; }
            let tuple = Tuple { row, columns: &columns.right };
            if !tuple.valid() { return Ok(None); }
            if columns.right.iter().any(|c| !c.null_safe && row[c.ordinal].is_null()) { continue; }
            if let Some(previous) = heads.insert(tuple, i) {
                next[i] = previous;
            }
        }
        Ok(Some(Self { heads: Heads::Compound(&columns.left, heads), next }))
    }

    pub(super) fn first(&self, row: &[SqlValue]) -> Option<usize> {
        match &self.heads {
            Heads::Dense(c, lo, table) => {
                let i = table[slot(key(&row[*c])?, *lo, table.len())?];
                (i != usize::MAX).then_some(i)
            }
            Heads::Single(c, map) => map.get(&key(&row[*c])?).copied(),
            Heads::Compound(columns, map) => map.get(&Tuple { row, columns }).copied(),
        }
    }

    pub(super) fn next(&self, i: usize) -> Option<usize> {
        let next = self.next[i];
        (next != usize::MAX).then_some(next)
    }
}
