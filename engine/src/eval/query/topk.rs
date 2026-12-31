//! Bounded descending selections per compact key. Each worker keeps a
//! short stable list. Merging chunks in source order preserves equal values.
use super::{Builtin, Column, Database, Expr, Node, Session, Value, grouped::{BLOCK, DirectKey, mark_seen}};
use crate::{memory, ops::order::float_sort_key, pool};

struct Best {
    width: usize,
    sizes: Vec<u8>,
    data: Vec<f64>,
}

impl Best {
    fn new(groups: usize, width: usize) -> Self {
        Self { width, sizes: vec![0; groups], data: vec![0.0; groups * width] }
    }

    #[inline]
    fn push(&mut self, group: usize, value: f64) {
        let start = group * self.width;
        let slots = &mut self.data[start..start + self.width];
        let n = usize::from(self.sizes[group]);
        // The list is descending with NaNs last. A tie, including
        // either sign of zero, keeps the earlier input.
        if n == self.width && (value <= slots[n - 1] || value.is_nan()) { return; }
        let key = float_sort_key(value, true);
        let mut pos = n.min(self.width - 1);
        while pos > 0 && key < float_sort_key(slots[pos - 1], true) {
            slots[pos] = slots[pos - 1];
            pos -= 1;
        }
        slots[pos] = value;
        if n < self.width { self.sizes[group] += 1; }
    }

    fn group(&self, i: usize) -> &[f64] {
        let start = i * self.width;
        &self.data[start..start + usize::from(self.sizes[i])]
    }
}

fn args<'a>(db: &Database, session: &Session, schema: &[String], node: &'a Node, op: Builtin) -> Option<&'a [Node]> {
    let Expr::Apply(head, arguments) = &node.expr else { return None };
    (db.resolve_unshadowed_builtin(session, head, schema)? == op).then_some(arguments)
}

/// Recognize only (k & count x) # desc x. A plain k # desc x can pad
/// short groups, so that expression must go through the usual evaluator.
pub(super) fn recognize<'a>(db: &Database, session: &Session, schema: &[String], node: &'a Node) -> Option<(usize, &'a Node)> {
    let [bound, sorted] = args(db, session, schema, node, Builtin::Take)? else { return None };
    let [k, count] = args(db, session, schema, bound, Builtin::And)? else { return None };
    let [counted] = args(db, session, schema, count, Builtin::Count)? else { return None };
    let [input] = args(db, session, schema, sorted, Builtin::Desc)? else { return None };
    let (Expr::Name(a), Expr::Name(b)) = (&counted.expr, &input.expr) else { return None };
    let Expr::Lit(Value::Long(k)) = k.expr else { return None };
    (a == b && (1..=16).contains(&k)).then_some((k as usize, input))
}

pub(super) fn aggregate(key: &Column, values: &[f64], rows: Option<&[usize]>, width: usize, threads: usize) -> Option<(Column, Column)> {
    let direct = DirectKey::try_from(key)?;
    let size = direct.domain();
    let len = key.len();
    if len < 256 || size > len { return None; }
    let bytes = size.checked_mul(width * size_of::<f64>() + 1)?;
    let tasks = threads.min((len / 65_536).max(1));
    let threads = if memory::fits_scratch(bytes.saturating_mul(tasks)) { tasks }
        else if memory::fits_scratch(bytes) { 1 } else { return None };
    let chunks = pool::map_chunks(len, BLOCK, 65_536, threads, |range| {
        let mut best = Best::new(size, width);
        let mut ids = [0u32; BLOCK];
        for start in (range.start..range.end).step_by(BLOCK) {
            let n = BLOCK.min(range.end - start);
            direct.fill_ids_only(start, &mut ids[..n]);
            for (i, &id) in ids[..n].iter().enumerate() {
                let row = rows.map_or(start + i, |indices| indices[start + i]);
                best.push(id as usize, values[row]);
            }
        }
        best
    });
    let mut chunks = chunks.into_iter();
    let mut best = chunks.next()?;
    for chunk in chunks {
        for i in 0..size {
            for &x in chunk.group(i) { best.push(i, x); }
        }
    }
    let mut seen = vec![0; size.div_ceil(64)];
    for (i, &n) in best.sizes.iter().enumerate() {
        if n > 0 { mark_seen(&mut seen, i); }
    }
    let (order, keys) = direct.build_sorted_ids_and_col(key, &seen);
    let result = order.into_iter().map(|i| {
        Value::Vector(Column::Floats(best.group(i).to_vec().into()))
    }).collect();
    Some((keys, Column::Mixed(result)))
}
