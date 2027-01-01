//! Evaluate pure integer expressions in tiles before an ordered mean.
//! Only one final vector crosses tile boundaries. The original scalar
//! arithmetic defines wrapping, nulls and conversion at a division.
use super::{Builtin, Column, Expr, Node, Value, fused::Pred};
use crate::{memory, ops::{num, reduce}, pool};
use std::ops::Range;

const BLOCK: usize = 512;
const MAX_STEPS: usize = 8;

#[derive(Clone, Copy)]
enum Input<'a> {
    Column(&'a [i64]),
    Temp(usize),
}

impl Input<'_> {
    fn read<'a>(&'a self, scratch: &'a [[i64; BLOCK]], start: usize, len: usize) -> &'a [i64] {
        match self {
            Self::Column(xs) => &xs[start..start + len],
            Self::Temp(i) => &scratch[*i][..len],
        }
    }
}

struct Step<'a> {
    op: Builtin,
    left: Input<'a>,
    right: Input<'a>,
}

fn compile<'a>(
    node: &Node, depth: usize, steps: &mut Vec<Step<'a>>,
    resolve: &impl Fn(&Node) -> Option<Builtin>, column: &impl Fn(&Node) -> Option<&'a Column>,
) -> Option<Input<'a>> {
    if let Some(Column::Longs(xs)) = column(node) { return Some(Input::Column(xs)); }
    if depth == MAX_STEPS { return None; }
    let Expr::Apply(f, args) = &node.expr else { return None; };
    let [a, b] = args.as_slice() else { return None; };
    let op = resolve(f)?;
    if !matches!(op, Builtin::Add | Builtin::Subtract | Builtin::Multiply) { return None; }
    let left = compile(a, depth + 1, steps, resolve, column)?;
    let right = compile(b, depth + 1, steps, resolve, column)?;
    let id = steps.len();
    if id == MAX_STEPS { return None; }
    steps.push(Step { op, left, right });
    Some(Input::Temp(id))
}

fn calculate(steps: &[Step<'_>], scratch: &mut [[i64; BLOCK]], start: usize, n: usize) {
    for (i, step) in steps.iter().enumerate() {
        let (ready, tail) = scratch.split_at_mut(i);
        let a = step.left.read(ready, start, n);
        let b = step.right.read(ready, start, n);
        let out = &mut tail[0][..n];
        match step.op {
            Builtin::Add => for j in 0..n { out[j] = num::long_op(Builtin::Add, a[j], b[j]); },
            Builtin::Subtract => for j in 0..n { out[j] = num::long_op(Builtin::Subtract, a[j], b[j]); },
            Builtin::Multiply => for j in 0..n { out[j] = num::long_op(Builtin::Multiply, a[j], b[j]); },
            _ => unreachable!(),
        }
    }
}

#[inline]
fn widen(v: i64) -> f64 {
    if num::is_ordinary_i64(v) { v as f64 } else { num::as_float(v, i64::MIN, i64::MAX) }
}

pub(super) struct Average<'a> {
    steps: Vec<Step<'a>>,
    left: Input<'a>,
    right: Option<Input<'a>>,
}

pub(super) fn plan<'a>(
    node: &Node, resolve: impl Fn(&Node) -> Option<Builtin>, column: impl Fn(&Node) -> Option<&'a Column>,
) -> Option<Average<'a>> {
    let Expr::Apply(f, args) = &node.expr else { return None; };
    let [expr] = args.as_slice() else { return None; };
    if resolve(f)? != Builtin::Avg { return None; }
    let Expr::Apply(head, operands) = &expr.expr else { return None; };
    let mut steps = Vec::new();
    let (left, right) = if resolve(head)? == Builtin::Divide {
        let [a, b] = operands.as_slice() else { return None; };
        (compile(a, 0, &mut steps, &resolve, &column)?, Some(compile(b, 0, &mut steps, &resolve, &column)?))
    } else {
        (compile(expr, 0, &mut steps, &resolve, &column)?, None)
    };

    Some(Average { steps, left, right })
}

pub(super) fn execute(
    expression: Average<'_>, predicates: &[Pred<'_>], rows: Range<usize>, threads: usize,
) -> Option<Value> {
    if rows.len() < 16_384 { return None; }
    let Average { steps, left, right } = expression;
    // Sparse selections are cheaper to gather first. Sampling only
    // chooses a strategy and never substitutes for testing each row.
    let keep = |i| predicates.iter().all(|p| p.test(i));
    if !predicates.is_empty() && rows.clone().take(512).filter(|&i| keep(i)).count() < 128 {
        return None;
    }
    let workers = threads.min(rows.len() / 65_536).max(1);
    let bytes = workers.checked_mul(steps.len() * size_of::<[i64; BLOCK]>())?;
    if !memory::fits_scratch(rows.len().checked_mul(8)?.checked_add(bytes)?) { return None; }
    let mut values = vec![0.0; rows.len()];
    pool::for_each_chunk_mut(&mut values, workers, |base, dst| {
        let mut scratch = vec![[0i64; BLOCK]; steps.len()];
        for (i, out) in dst.chunks_mut(BLOCK).enumerate() {
            let start = rows.start + base + i * BLOCK;
            let n = out.len();
            calculate(&steps, &mut scratch, start, n);
            let a = left.read(&scratch, start, n);
            if let Some(input) = right {
                let b = input.read(&scratch, start, n);
                for j in 0..n { out[j] = widen(a[j]) / widen(b[j]); }
            } else {
                for j in 0..n { out[j] = widen(a[j]); }
            }
            // A filtered row consumes no lane, just like a null float.
            for p in predicates {
                for (j, x) in out.iter_mut().enumerate() {
                    if !p.test(start + j) { *x = f64::NAN; }
                }
            }
        }
    });
    // Combining worker totals would change the order of float addition.
    let (total, count) = reduce::sum_float_ordered(&values).finish();
    Some(Value::Float(if count == 0 { f64::NAN } else { num::canonical(total / count as f64) }))
}
