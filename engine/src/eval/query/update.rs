//! Assemble grouped results and apply each update phrase to the working table.

use super::{
    Builtin, Database, Expr, Node, QError, Selection, Session, mentions_column, ops, table_error,
    type_error,
};
use crate::{Column, Table, Value};
use std::{collections::BTreeSet, sync::Arc};

/// Only an unfiltered replacement can change an existing column's type.
/// Filters retain distinct rows in input order, so a complete nonempty
/// simple vector needs neither scatter nor padding.
pub(super) fn assign(
    table: Table,
    name: String,
    incoming: Column,
    selection: Option<&mut Selection>,
) -> Result<Table, QError> {
    let len = table.row_count();
    let full_vector = len != 0 && incoming.len() == len && matches!(incoming.type_code(), 1..=19);
    let mut columns = table.into_columns();
    let existing = columns.iter_mut().find(|(n, _)| *n == name);
    match (existing, selection) {
        (Some((_, col)), None) => *col = incoming,
        (Some((_, col)), Some(_)) if full_vector && col.same_type(&incoming) => {
            // A filtered write clears attributes and owns its logical references.
            *col = incoming.gather_all();
        }
        (Some((_, col)), Some(rows)) => {
            apply_partial_update(col, rows.materialize(), &incoming)?;
        }
        (None, Some(rows)) if !full_vector => {
            let selected = rows.materialize();
            let padded = build_null_filled_column(&incoming, len, selected)?;
            let col = if selected.len() == len && len != 0 {
                incoming
            } else {
                padded
            };
            columns.push((name, col));
        }
        (None, _) => columns.push((name, incoming)),
    }
    Table::with_any_names(columns).map_err(table_error)
}

/// Mutate `existing` at `selected` indices using values from `incoming`.
/// Rejects type mismatches on partial updates (`14:140`).
fn apply_partial_update(
    existing: &mut Column,
    selected: &[usize],
    incoming: &Column,
) -> Result<(), QError> {
    if let Column::Enums(domain, values) = existing {
        let resolved = incoming.resolved();
        let Column::Symbols(syms) = resolved else {
            return Err(type_error());
        };
        let indices = ops::tables::enum_indices(domain, &syms)?;
        values.set_rows(selected, &indices);
    } else if !existing.set_rows(selected, incoming) {
        return Err(type_error());
    }
    Ok(())
}

/// Build a new column of length `total_rows` filled with `incoming.null_item()`
/// outside `selected`, and populated from `incoming` at `selected`.
fn build_null_filled_column(
    incoming: &Column,
    total_rows: usize,
    selected: &[usize],
) -> Result<Column, QError> {
    let null = incoming.null_item();
    let mut col = match incoming {
        Column::Mixed(_) => Column::Mixed(vec![null; total_rows].into()),
        Column::NestedTable(t) => {
            let fields = t
                .columns()
                .iter()
                .map(|(name, child)| {
                    let empty = child.select_rows(&[]);
                    Ok((
                        name.clone(),
                        build_null_filled_column(&empty, total_rows, &[])?,
                    ))
                })
                .collect::<Result<Vec<_>, QError>>()?;
            Column::NestedTable(Arc::new(
                Table::with_any_names(fields).map_err(table_error)?,
            ))
        }
        _ => Column::repeat(&null, total_rows).ok_or_else(type_error)?,
    };
    if !col.set_rows(selected, incoming) {
        return Err(type_error());
    }
    Ok(col)
}

/// Nonempty groups partition all selected rows. Each callback runs once,
/// and no intermediate value escapes before all positions are written.
pub(super) struct GroupedOutput {
    len: usize,
    column: Option<Column>,
}

impl GroupedOutput {
    pub(super) fn new(
        len: usize,
        db: &Database,
        session: &Session,
        table: &Table,
        needed: &BTreeSet<String>,
        node: &Node,
    ) -> Self {
        /*
         * For callbacks and mixed inputs a late type change is normal.
         * Start general to avoid holding both full outputs during conversion.
         */
        let general = || Self {
            len,
            column: Some(Column::Mixed(vec![Value::Unit; len].into())),
        };
        let mut schema = Vec::new();
        for (name, column) in table.columns() {
            if mentions_column(needed, name) {
                if matches!(column, Column::Mixed(_) | Column::NestedTable(_)) {
                    return general();
                }
                schema.push(name.clone());
            }
        }
        let rowwise = |expr| {
            db.rowwise_expr_info(session, expr, &schema, false)
                .is_some()
        };
        let reverse = matches!(&node.expr, Expr::Apply(f, args)
            if db.resolve_unshadowed_builtin(session, f, &schema) == Some(Builtin::Reverse)
                && matches!(args.as_slice(), [arg] if rowwise(arg)));
        if rowwise(node)
            || reverse
            || db
                .recognize_fast_agg(session, node, &schema, false)
                .is_some()
        {
            Self { len, column: None }
        } else {
            general()
        }
    }

    pub(super) fn write(&mut self, rows: &[usize], values: &Column) {
        let dst = self.column.get_or_insert_with(|| match values {
            Column::Mixed(_) | Column::NestedTable(_) => {
                Column::Mixed(vec![Value::Unit; self.len].into())
            }
            _ => Column::repeat(&values.item(0), self.len).expect("an atomic column"),
        });
        if dst.set_rows(rows, values) {
            return;
        }

        /*
         * A later group can change type or enum domain. Expand the prior
         * output once, without re-evaluating any group or coercing its atoms.
         */
        let mut cells: Vec<_> = (0..self.len).map(|i| dst.item(i)).collect();
        for (i, &row) in rows.iter().enumerate() {
            cells[row] = values.item(i);
        }
        *dst = Column::Mixed(cells.into());
    }

    pub(super) fn finish(self) -> Column {
        match self.column.expect("a nonempty selection has a group") {
            Column::Mixed(cells) => Column::from_values(cells.into_vec()),
            column => column,
        }
    }
}

#[test]
fn widening_an_already_started_result_preserves_exact_values() {
    let mut output = GroupedOutput {
        len: 5,
        column: None,
    };
    let nan = f64::from_bits(0x7ff8_0000_0000_0001);
    output.write(&[0, 3], &Column::Floats(vec![nan, -0.0].into()));
    output.write(&[1, 4], &Column::Ints(vec![3, -6].into()));
    output.write(&[2], &Column::Bools(vec![true].into()));
    let Column::Mixed(cells) = output.finish() else {
        panic!()
    };
    let [
        Value::Float(a),
        Value::Int(3),
        Value::Bool(true),
        Value::Float(b),
        Value::Int(-6),
    ] = &cells[..]
    else {
        panic!()
    };
    assert_eq!(a.to_bits(), nan.to_bits());
    assert_eq!(b.to_bits(), (-0.0f64).to_bits());
}
