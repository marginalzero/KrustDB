//! A single exact equality can skip the Cartesian product. Keep the
//! ordinary executor for casts, mixed comparisons, NaNs and residuals.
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
        V::SmallInt(n) => Key::Number(i64::from(*n)),
        V::Integer(n) | V::Date(n) => Key::Number(i64::from(*n)),
        V::BigInt(n) | V::Time(n) | V::Timestamp(n) | V::TimestampTz(n) => Key::Number(*n),
        V::Varchar(s) => Key::Bytes(s.as_bytes()),
        V::Varbinary(b) => Key::Bytes(b),
        _ => return None,
    })
}

fn columns(condition: &BoundJoinCond, width: usize) -> Option<(usize, usize, SqlType, bool)> {
    match condition {
        BoundJoinCond::Using(pairs) => {
            let &[(left, right, ty)] = pairs.as_slice() else { return None };
            Some((left, right, ty, false))
        }
        BoundJoinCond::On(BoundExpr::Binary {
            op: op @ (BinaryOp::Eq | BinaryOp::IsNotDistinctFrom), left, right, compare_type: Some(ty), ..
        }) => {
            let BoundExpr::ColumnRef { ordinal: a, .. } = left.as_ref() else { return None };
            let BoundExpr::ColumnRef { ordinal: b, .. } = right.as_ref() else { return None };
            let (a, b) = (*a.min(b), *a.max(b));
            if a >= width || b < width {
                return None;
            }
            Some((a, b - width, *ty, *op == BinaryOp::IsNotDistinctFrom))
        }
        _ => None,
    }
}

pub(super) struct Index<'a> {
    left: usize,
    heads: HashMap<Key<'a>, usize>,
    next: Vec<usize>,
}

impl<'a> Index<'a> {
    pub(super) fn build(
        left: &[Vec<SqlValue>],
        right: &'a [Vec<SqlValue>],
        width: usize,
        condition: &BoundJoinCond,
        guard: ExecGuard<'_>,
    ) -> Result<Option<Self>, SqlError> {
        let Some((lo, ro, ty, null_safe)) = columns(condition, width) else {
            return Ok(None);
        };
        let bytes = right.len().saturating_mul(4 * size_of::<(Key<'_>, usize)>());
        if left.len().saturating_mul(right.len()) < 64
            || guard.options.max_memory_bytes.is_some_and(|limit| bytes > limit)
            || !crate::memory::fits_scratch(bytes)
        {
            return Ok(None);
        }

        // Validate the actual cells too. Native inputs and USING can
        // require conversions even when an expression names a column.
        for (i, row) in left.iter().enumerate() {
            if i & 1023 == 0 { guard.check()?; }
            let v = &row[lo];
            if !v.is_null() && (v.data_type() != ty || key(v).is_none()) {
                return Ok(None);
            }
        }
        let mut heads = HashMap::with_capacity(right.len());
        let mut next = vec![usize::MAX; right.len()];
        // Reverse insertion yields original right-input order, including
        // duplicate matches, without allocating a Vec per distinct key.
        for (i, row) in right.iter().enumerate().rev() {
            if i & 1023 == 0 { guard.check()?; }
            let v = &row[ro];
            if v.is_null() {
                if !null_safe { continue; }
            } else if v.data_type() != ty {
                return Ok(None);
            }
            let Some(k) = key(v) else { return Ok(None) };
            if let Some(previous) = heads.insert(k, i) {
                next[i] = previous;
            }
        }
        Ok(Some(Self { left: lo, heads, next }))
    }

    pub(super) fn first(&self, row: &[SqlValue]) -> Option<usize> {
        self.heads.get(&key(&row[self.left])?).copied()
    }

    pub(super) fn next(&self, i: usize) -> Option<usize> {
        let next = self.next[i];
        (next != usize::MAX).then_some(next)
    }
}
