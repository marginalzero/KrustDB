//! Clause scopes and result rows over one consistent physical part.
use super::{
    ActiveFilter, Database, DiskTable, Rows, Selection, Session, filter_rows, table_error,
};
use crate::{
    Builtin, Column, Table, Value,
    error::{ErrorKind, QError},
    items::Attr,
    parse::{Expr, Node},
};
use std::collections::HashMap;

/// A partition label is virtual. Its physical columns have already been
/// read together, including any domains needed to resolve enumerations.
pub(super) struct Part<'a> {
    pub(super) stored: &'a HashMap<String, Column>,
    pub(super) height: usize,
    pub(super) label: Option<(&'a str, &'a Value)>,
    pub(super) partial: bool,
}

enum Whole {
    Retain,
    Gather,
}

impl Part<'_> {
    /// Only an unfiltered part can preserve its physical attributes.
    pub(super) fn selection<'r>(&self, selected: Option<&'r Selection>) -> Rows<'r> {
        match selected {
            None => Rows::All(self.height),
            Some(Selection::Full(n)) => Rows::FullMatch(*n),
            Some(Selection::Indices(rows)) => Rows::Selected(rows),
        }
    }

    /// A q-compatible partial append can leave shorter siblings. The
    /// last surviving ordinal bounds every gather in an ordered selection.
    fn validate(&self, names: &[String], rows: Rows<'_>) -> Result<(), QError> {
        if self.partial && rows.len() != 0 {
            let last = rows.source_row(rows.len() - 1);
            if names
                .iter()
                .any(|name| self.stored.get(name).is_some_and(|c| last >= c.len()))
            {
                return Err(QError::new(ErrorKind::Length));
            }
        }
        Ok(())
    }

    fn column(&self, name: &str, rows: Rows<'_>, whole: Whole) -> Column {
        if let Some((field, value)) = self.label
            && name == field
        {
            return DiskTable::partition_column(value, rows.len());
        }
        match rows {
            Rows::All(n) => match whole {
                Whole::Retain => self.stored[name].clone(),
                Whole::Gather => self.stored[name].gather(0..n),
            },
            Rows::FullMatch(n) => self.stored[name].gather(0..n),
            Rows::Selected(indices) => self.stored[name].select_rows(indices),
        }
    }

    /// Keep whole stored columns intact. Even a filter that keeps every row
    /// must follow the ordinary gather path for attributes and mixed cells.
    pub(super) fn table(&self, wanted: &[String], rows: Rows<'_>) -> Result<Table, QError> {
        self.validate(wanted, rows)?;
        let columns = wanted
            .iter()
            .map(|name| (name.clone(), self.column(name, rows, Whole::Retain)))
            .collect();
        Table::new(columns).map_err(table_error)
    }

    /// Bind only referenced columns and any unshadowed virtual ordinal.
    pub(super) fn scope(
        &self,
        needed: &[String],
        rows: Rows<'_>,
        uses_i: bool,
    ) -> Result<HashMap<String, Value>, QError> {
        self.validate(needed, rows)?;
        let mut scope: HashMap<_, _> = needed
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    Value::column(self.column(name, rows, Whole::Gather)),
                )
            })
            .collect();
        if uses_i {
            let mut ordinals = Vec::with_capacity(rows.len());
            extend_ordinals(&mut ordinals, rows);
            scope.insert("i".into(), Value::Vector(Column::Longs(ordinals.into())));
        }
        Ok(scope)
    }

    /// Callers prove that only plain whole fields are read and no user
    /// function can observe the shared storage or its reference count.
    pub(super) fn direct_scope(&self, needed: &[String]) -> HashMap<String, Value> {
        needed
            .iter()
            .map(|name| {
                let column = self.stored[name].with_attr(Attr::None);
                (name.clone(), Value::column(column))
            })
            .collect()
    }

    /// Only these fields can bypass an identity gather. Keep virtual
    /// columns, nested cells, mixed collapse and enum resolution in scope.
    pub(super) fn plain_field(&self, name: &str) -> Option<&Column> {
        if name == "i" || name.contains('.') || self.label.is_some_and(|(field, _)| field == name) {
            return None;
        }
        self.stored.get(name).filter(|column| {
            column.len() == self.height
                && !matches!(
                    column,
                    Column::Mixed(_) | Column::Enums(..) | Column::NestedTable(_)
                )
        })
    }

    fn direct_filter(
        &self,
        db: &Database,
        session: &Session,
        filter: &Node,
        needed: &[String],
    ) -> bool {
        let [name] = needed else { return false };
        let Some(column) = self.plain_field(name) else {
            return false;
        };
        if !db.allow_direct_inputs() {
            return false;
        }
        let field = |node: &Node| matches!(&node.expr, Expr::Name(n) if n == name);
        if field(filter) {
            return matches!(column, Column::Bools(_));
        }
        let Expr::Apply(call, args) = &filter.expr else {
            return false;
        };
        let [left, right] = args.as_slice() else {
            return false;
        };
        let literal = |node: &Node| matches!(&node.expr, Expr::Lit(v) if v.is_atom());
        ((field(left) && literal(right)) || (literal(left) && field(right)))
            && matches!(
                db.resolve_unshadowed_builtin(session, call, needed),
                Some(
                    Builtin::Equal
                        | Builtin::NotEqual
                        | Builtin::Less
                        | Builtin::LessEqual
                        | Builtin::Greater
                        | Builtin::GreaterEqual
                )
            )
    }

    /// An empty intermediate selection ends a disk scan of this part.
    pub(super) fn filtered(
        &self,
        db: &mut Database,
        session: &mut Session,
        filters: &[ActiveFilter<'_>],
    ) -> Result<Option<Selection>, QError> {
        let mut current = None;
        for (filter, needed, uses_i) in filters {
            let rows = self.selection(current.as_ref());
            let scope = if matches!(rows, Rows::All(_) | Rows::FullMatch(_))
                && !*uses_i
                && self.direct_filter(db, session, filter, needed)
            {
                self.direct_scope(needed)
            } else {
                self.scope(needed, rows, *uses_i)?
            };
            let keep = db.with_columns(scope, |db| db.eval(session, filter))?;
            let next = filter_rows(current, self.height, keep)?;
            if next.len() == 0 {
                return Ok(Some(next));
            }
            current = Some(next);
        }
        Ok(current)
    }
}

/// Virtual `i` is local to a physical part, including equal labels in different segments.
pub(super) fn extend_ordinals(out: &mut Vec<i64>, rows: Rows<'_>) {
    match rows {
        Rows::All(n) | Rows::FullMatch(n) => out.extend((0..n).map(|i| i as i64)),
        Rows::Selected(indices) => out.extend(indices.iter().map(|&i| i as i64)),
    }
}
