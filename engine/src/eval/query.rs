//! Unified qSQL planner and executor: `select`, `exec`, `update`, `delete`,
//! functional `?[t;c;b;a;n;g]` and `![t;c;b;a]`, grouped four-part aggregates,
//! `fby`, and splayed `update`.
mod arithmetic;
mod compact;
mod page;
mod topk;
pub(super) mod fused;
pub(super) mod grouped;
mod update;

use super::{
    aggregate::{AggState, FastAggKind, LongGroups},
    Database, Locals, Selection, Session, builtin, files, filter_rows, table_error, type_error,
};
use crate::{
    Column, Table, Value, ops,
    error::{ErrorKind, QError},
    items::Attr,
    parse::{self, Expr, Node, Query, QueryVerb},
    sym::Sym,
    value::{Builtin, Dict},
};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    sync::Arc,
};

/// Shared query plan built from textual `select`/`exec`/`update`/`delete`,
/// functional `?[t;c;b;a;n;g]`, and functional `![t;c;b;a]`.
#[derive(Clone, Debug)]
pub(super) struct QueryPlan {
    pub(super) verb: QueryVerb,
    pub(super) distinct: bool,
    pub(super) limit: Option<Value>,
    pub(super) order: Option<(bool, String)>,
    /// `(resolved_name, expr)` for `select`/`update` or dict-shaped `exec`,
    /// or `(None, expr)` for single unnamed `exec`.
    pub(super) columns: Vec<(Option<String>, Node)>,
    pub(super) columns_as_dict: bool,
    pub(super) by: Vec<(Option<String>, Node)>,
    pub(super) by_as_dict: bool,
    pub(super) filters: Vec<Node>,
    pub(super) delete_cols: Vec<String>,
}

impl QueryPlan {
    pub(super) fn from_ast(db: &mut Database, session: &mut Session, query: &Query) -> Result<Self, QError> {
        let limit = match &query.limit {
            Some(node) => Some(db.eval(session, node)?),
            None => None,
        };
        let delete_cols = if query.verb == QueryVerb::Delete {
            query.columns.iter().map(|(explicit, node)| {
                explicit.clone().or_else(|| match &node.expr {
                    Expr::Name(n) => Some(n.clone()),
                    _ => None,
                }).unwrap_or_default()
            }).collect()
        } else {
            Vec::new()
        };
        let columns_as_dict = match query.verb {
            QueryVerb::Select | QueryVerb::Update => !query.columns.is_empty(),
            QueryVerb::Exec => query.columns.len() > 1 || query.columns.first().is_some_and(|(n, _)| n.is_some()),
            QueryVerb::Delete => false,
        };
        let by_as_dict = match query.verb {
            QueryVerb::Select | QueryVerb::Update => !query.by.is_empty(),
            QueryVerb::Exec => query.by.len() > 1 || query.by.first().is_some_and(|(n, _)| n.is_some()),
            QueryVerb::Delete => false,
        };
        let columns = if columns_as_dict {
            let names = parse::resolve_query_names(&query.columns);
            names.into_iter().zip(query.columns.iter().map(|(_, n)| n.clone())).map(|(n, e)| (Some(n), e)).collect()
        } else {
            query.columns.clone()
        };
        let by = if by_as_dict {
            let names = parse::resolve_query_names(&query.by);
            names.into_iter().zip(query.by.iter().map(|(_, n)| n.clone())).map(|(n, e)| (Some(n), e)).collect()
        } else {
            query.by.clone()
        };
        Ok(Self {
            verb: query.verb,
            distinct: query.distinct,
            limit,
            order: query.order.clone(),
            columns,
            columns_as_dict,
            by,
            by_as_dict,
            filters: query.filters.clone(),
            delete_cols,
        })
    }

    pub(super) fn has_by(&self) -> bool {
        !self.by.is_empty()
    }
}

fn parse_filters(filters: Value) -> Result<Vec<Node>, QError> {
    match filters {
        Value::List(items) => items.iter().map(parse::from_tree).collect(),
        Value::Vector(column) if column.is_empty() => Ok(Vec::new()),
        _ => Err(type_error()),
    }
}

fn parse_dict_phrases(dict: &Dict) -> Result<Vec<(Option<String>, Node)>, QError> {
    let Value::Vector(Column::Symbols(names)) = dict.keys() else { return Err(type_error()) };
    let mut out = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() {
        let tree = dict.values().item(i).ok_or_else(type_error)?;
        let node = parse::query_phrase(parse::from_tree(&tree)?);
        out.push((Some(name.name_key().into_owned()), node));
    }
    Ok(out)
}

fn parse_order_arg(g: Value) -> Result<Option<(bool, String)>, QError> {
    let Value::List(items) = g else { return Err(type_error()) };
    if items.is_empty() {
        return Ok(None);
    }
    if items.len() != 2 {
        return Err(type_error());
    }
    let dir_of = |v: &Value| -> Option<bool> {
        match v {
            Value::Function(Builtin::Less | Builtin::Iasc | Builtin::Asc) => Some(true),
            Value::Function(Builtin::Greater | Builtin::Idesc | Builtin::Desc) => Some(false),
            _ => None,
        }
    };
    let col_of = |v: &Value| -> Option<String> {
        match v {
            Value::Symbol(s) => Some(s.name_key().into_owned()),
            Value::Vector(Column::Symbols(s)) if s.len() == 1 => Some(s[0].name_key().into_owned()),
            _ => None,
        }
    };
    if let (Some(asc), Some(col)) = (dir_of(&items[0]), col_of(&items[1])) {
        return Ok(Some((asc, col)));
    }
    if let (Some(col), Some(asc)) = (col_of(&items[0]), dir_of(&items[1])) {
        return Ok(Some((asc, col)));
    }
    Err(type_error())
}

#[derive(Clone, Debug)]
pub(super) enum FastAggInput {
    Unary(Node),
    Binary(Node, Node),
}

#[derive(Clone, Debug)]
pub(super) struct FastAggSpec {
    pub(super) kind: FastAggKind,
    pub(super) input: FastAggInput,
}

/// Whether `node` is a literal 1-to-1 elementwise cast target (numeric, char,
/// temporal, or identity `*`/`0h`), excluding text parsing (`"I"`), char-to-sym
/// collapse (`"s"`/`\``), padding (`5$`), domain enumeration (`` `sym$ ``), and
/// float matrix multiply.
fn is_safe_elementwise_cast_target(node: &Node) -> bool {
    match &node.expr {
        Expr::Lit(Value::Char(c)) => matches!(
            c,
            b'*' | b'b' | b'x' | b'h' | b'i' | b'j' | b'e' | b'f' | b'c' | b'p' | b'm' | b'd' | b'z' | b'n' | b'u' | b'v' | b't'
        ),
        Expr::Lit(Value::Short(n)) => matches!(n, 0 | 1 | 4..=10 | 12..=19),
        Expr::Lit(Value::Symbol(s)) => s.as_utf8().is_some_and(|n| {
            matches!(
                n,
                "boolean"
                    | "byte"
                    | "short"
                    | "int"
                    | "long"
                    | "real"
                    | "float"
                    | "char"
                    | "timestamp"
                    | "month"
                    | "date"
                    | "datetime"
                    | "timespan"
                    | "minute"
                    | "second"
                    | "time"
            )
        }),
        _ => false,
    }
}

/// Bind columns and the reserved row ordinal `i`, sliced to `rows`. When
/// `virtual_i` is provided (from a pre-filtered disk scan), virtual `i` carries
/// those original row positions instead of renumbering from `0`.
pub(super) fn query_scope(
    table: &Table,
    names: &BTreeSet<String>,
    rows: Option<&[usize]>,
    row_count: usize,
    virtual_i: Option<&[i64]>,
) -> Locals {
    bind_query_columns(
        table,
        names,
        || match (virtual_i, rows) {
            (Some(vi), Some(rows)) => rows.iter().map(|&r| vi[r]).collect(),
            (Some(vi), None) => vi.to_vec(),
            (None, Some(rows)) => rows.iter().map(|&r| r as i64).collect(),
            (None, None) => (0..row_count as i64).collect(),
        },
        |c| match rows {
            None => c.clone(),
            Some(rows) => c.select_rows(rows),
        },
    )
}

fn filtered_scope(
    table: &Table,
    names: &BTreeSet<String>,
    selected: Option<&Selection>,
    total_rows: usize,
    virtual_i: Option<&[i64]>,
) -> Locals {
    match selected {
        None => query_scope(table, names, None, total_rows, virtual_i),
        Some(Selection::Indices(rows)) => {
            query_scope(table, names, Some(rows), total_rows, virtual_i)
        }
        Some(Selection::Full(n)) => bind_query_columns(
            table,
            names,
            || virtual_i.map_or_else(|| (0..*n as i64).collect(), |vi| vi[..*n].to_vec()),
            Column::gather_all,
        ),
    }
}

/// Callbacks need group members. Only aggregates that scan the filtered
/// input in row order also need the inverse mapping.
struct GroupedRows {
    groups: Vec<(usize, Vec<usize>)>,
    filtered_len: usize,
    inverse: Option<Vec<usize>>,
}

impl GroupedRows {
    fn row_to_group(&mut self) -> &[usize] {
        self.inverse.get_or_insert_with(|| {
            let mut index = vec![0; self.filtered_len];
            for (g, (_, members)) in self.groups.iter().enumerate() {
                for &local in members {
                    index[local] = g;
                }
            }
            index
        })
    }
}

/// A group contains positions in the filtered input. Map them back to
/// table rows while gathering each column. Only i needs the disk ordinals.
fn group_scope(
    table: &Table,
    names: &BTreeSet<String>,
    rows: Option<&[usize]>,
    members: &[usize],
    virtual_i: Option<&[i64]>,
) -> Locals {
    let positions = members.iter().map(|&m| rows.map_or(m, |r| r[m]));
    bind_query_columns(
        table,
        names,
        || {
            positions
                .clone()
                .map(|r| virtual_i.map_or(r as i64, |vi| vi[r]))
                .collect()
        },
        |c| c.gather(positions.clone()),
    )
}

fn bind_query_columns(
    table: &Table,
    names: &BTreeSet<String>,
    ordinals: impl FnOnce() -> Vec<i64>,
    select: impl Fn(&Column) -> Column,
) -> Locals {
    let mut scope: Locals = HashMap::new();
    if names.contains("i") {
        scope.insert("i".into(), Value::Vector(Column::Longs(ordinals().into())));
    }
    for (n, c) in table.columns() {
        if n != "i" && mentions_column(names, n) {
            scope.insert(n.clone(), Value::column(select(c)));
        }
    }
    scope
}

pub(super) fn mentions_column(names: &BTreeSet<String>, column: &str) -> bool {
    names.contains(column) || names.iter().any(|name| name.strip_prefix(column).is_some_and(|rest| rest.starts_with('.')))
}

fn unkey_source(source: Value) -> Result<(Arc<Table>, usize), QError> {
    match source {
        Value::Table(t) => Ok((t, 0)),
        Value::Dict(d) if d.is_keyed_table() => {
            let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
            let key_count = k.columns().len();
            let mut cols = k.columns().to_vec();
            cols.extend(v.columns().iter().cloned());
            Ok((Arc::new(Table::with_any_names(cols).map_err(table_error)?), key_count))
        }
        _ => Err(type_error()),
    }
}

fn rekey_table(table: Table, key_count: usize) -> Result<Value, QError> {
    if key_count == 0 {
        return Ok(Value::Table(Arc::new(table)));
    }
    let mut cols = table.columns().to_vec();
    let vals = cols.split_off(key_count);
    let kt = Value::Table(Arc::new(Table::with_any_names(cols).map_err(table_error)?));
    let vt = Value::Table(Arc::new(Table::with_any_names(vals).map_err(table_error)?));
    ops::dict(kt, vt)
}

pub(super) fn value_to_column(value: Value, expected_len: usize) -> Result<Column, QError> {
    if value.is_atom() { return Column::repeat(&value, expected_len).ok_or_else(type_error); }
    let column = Column::of_list(value).ok_or_else(type_error)?;
    if column.len() != expected_len { return Err(QError::new(ErrorKind::Length)); }
    Ok(column)
}

/// Apply sort (`select[<col]` / `select[>col]`) and limit (`select[n]` / `[-n]` / `[start count]`).
/// Sorting grades the target column with `iasc`/`idesc` without attaching `` `s# ``.
pub(super) fn apply_sort_and_limit(mut value: Value, order: Option<&(bool, String)>, limit: Option<&Value>) -> Result<Value, QError> {
    if let Some((asc, col)) = order {
        let col_val = match &value {
            Value::Table(t) => t.column(col)
                .map(|c| Value::column(c.clone()))
                .map_err(|_| QError::with_text(ErrorKind::Other, Sym::from_name_key(col).to_str_lossy().into_owned()))?,
            Value::Dict(d) if d.is_keyed_table() => {
                let (Value::Table(k), Value::Table(v)) = (d.keys(), d.values()) else { unreachable!() };
                k.column(col).or_else(|_| v.column(col))
                    .map(|c| Value::column(c.clone()))
                    .map_err(|_| QError::with_text(ErrorKind::Other, Sym::from_name_key(col).to_str_lossy().into_owned()))?
            }
            _ => return Err(type_error()),
        };
        let flat = |table: &Table| table.columns().iter()
            .all(|(_,c)| !matches!(c, Column::Mixed(_) | Column::NestedTable(_)));
        if let Some(limit) = limit
            && let Value::Vector(column) = &col_val
            && match &value {
                Value::Table(t) => flat(t),
                Value::Dict(d) => matches!((d.keys(),d.values()), (Value::Table(k),Value::Table(v)) if flat(k) && flat(v)),
                _ => false,
            }
        {
            let window = ops::list::sublist_range(limit, column.len());
            if let Ok(range) = &window {
                // Enum grading can resolve a missing ordinal to the null symbol.
                if range.is_empty() && !matches!(column, Column::Enums(..)) {
                    return Ok(ops::list::pick(&value, &[]));
                }
                use ops::order::GradeLimit;
                let tail = column.len() - range.start;
                let (bound, offset) = if range.end <= tail {
                    (GradeLimit::First(range.end), range.start)
                } else {
                    (GradeLimit::Last(tail), 0)
                };
                if let Some(rows) = ops::order::limited_grade(column, !*asc, bound) {
                    return Ok(ops::list::pick(&value, &rows[offset..offset + range.len()]));
                }
            }
            /*
             * A single gather preserves every flat column's type. Mixed
             * cells can change type during the intermediate full gather.
             */
            let rows = ops::order::column_grade(column, !*asc);
            return Ok(ops::list::pick(&value, &rows[window?]));
        }
        let rows = ops::order::grade_positions(&col_val, !*asc)?;
        value = ops::list::pick(&value, &rows);
    }
    if let Some(lim) = limit {
        // `0W` (i64::MAX) means unlimited.
        if !matches!(lim, Value::Long(i64::MAX)) {
            value = ops::dyad(Builtin::Sublist, lim, &value)?;
        }
    }
    Ok(value)
}

pub(super) fn check_dup_col_group(by_names: &[String], col_names: &[String]) -> Result<(), QError> {
    for col in col_names {
        if by_names.iter().any(|b| b == col) {
            return Err(QError::with_text(
                ErrorKind::Other,
                format!("dup names for cols/groups {}", Sym::from_name_key(col).to_str_lossy()),
            ));
        }
    }
    Ok(())
}

impl Database {
    fn is_local_or_column(&self, name: &str, schema: &[String]) -> bool {
        if schema.iter().any(|c| c == name) {
            return true;
        }
        self.frames
            .last()
            .and_then(|f| f.lambda.as_ref())
            .is_some_and(|syntax| syntax.locals.contains(name))
    }

    pub(super) fn resolve_unshadowed_builtin(&self, session: &Session, node: &Node, schema: &[String]) -> Option<Builtin> {
        match &node.expr {
            Expr::Lit(Value::Function(b)) => Some(*b),
            Expr::Name(name) if !self.is_local_or_column(name, schema) => {
                if name.starts_with(".q.") && self.resolve(session, name).is_some() { None } else { builtin(session.mode, name) }
            },
            _ => None,
        }
    }

    fn non_null_input<'a>(&self, session: &Session, schema: &[String], node: &'a Node) -> Option<&'a Node> {
        let mut arg = node;
        for expected in [Builtin::Not, Builtin::Null] {
            let Expr::Apply(function, operands) = &arg.expr else { return None; };
            if self.resolve_unshadowed_builtin(session, function, schema)? != expected { return None; }
            let [operand] = operands.as_slice() else { return None; };
            arg = operand;
        }
        Some(arg)
    }

    fn is_defined_non_column_name(&self, session: &Session, name: &str) -> bool {
        if name.starts_with(".z.") || name == ".Q.pn" || name == ".Q.gz" {
            return true;
        }
        if builtin(session.mode, name).is_some() {
            return true;
        }
        if self.frames.last().and_then(|f| f.lambda.as_ref()).is_some_and(|s| s.locals.contains(name)) {
            return true;
        }
        self.resolve(session, name).is_some()
    }

    fn is_pure_scalar_var(&self, session: &Session, name: &str) -> bool {
        if name.starts_with(".z.") || name == ".Q.pn" || name == ".Q.gz" {
            return false;
        }
        if (name == "csv" || name == ".q.csv") && !self.globals.contains_key("csv") {
            return true;
        }
        if builtin(session.mode, name).is_some() {
            return false;
        }
        if let Some(frame) = self.frames.last()
            && let Some(syntax) = &frame.lambda
            && syntax.locals.contains(name)
        {
            return frame.vars.get(name).is_some_and(Value::is_atom);
        }
        let Some(key) = self.resolve(session, name) else {
            return false;
        };
        if self.views.contains_key(&key) {
            return false;
        }
        self.globals.get(&key).is_some_and(Value::is_atom)
    }

    /// Whether `node` is a strictly row-wise elementwise expression that
    /// produces identical per-row values whether evaluated on each partition
    /// or group independently or once over the whole table.
    ///
    /// Returns `Some(true)` if it is elementwise and references at least one
    /// column of `schema` (or virtual `i`), `Some(false)` if it is a pure
    /// scalar constant, or `None` if it may depend on cross-row context,
    /// non-scalar constants, views, or user callables.
    pub(super) fn rowwise_expr_info(
        &self,
        session: &Session,
        node: &Node,
        schema: &[String],
        allow_globals: bool,
    ) -> Option<bool> {
        match &node.expr {
            Expr::Lit(v) => v.is_atom().then_some(false),
            Expr::Name(name) => {
                if schema.iter().any(|c| c == name) || name == "i" {
                    return Some(true);
                }
                if let Some((prefix, _)) = name.rsplit_once('.')
                    && !name.starts_with('.')
                    && schema.iter().any(|c| c == prefix)
                    && !self.is_defined_non_column_name(session, name)
                {
                    return Some(true);
                }
                if allow_globals && self.is_pure_scalar_var(session, name) {
                    return Some(false);
                }
                None
            }
            Expr::Apply(callable, args) => {
                let b = self.resolve_unshadowed_builtin(session, callable, schema)?;
                match (b, args.as_slice()) {
                    (
                        Builtin::Not
                        | Builtin::Neg
                        | Builtin::Null
                        | Builtin::Abs
                        | Builtin::Floor
                        | Builtin::Ceiling
                        | Builtin::Signum
                        | Builtin::Reciprocal
                        | Builtin::Sqrt
                        | Builtin::Log
                        | Builtin::Exp
                        | Builtin::Sin
                        | Builtin::Asin
                        | Builtin::Cos
                        | Builtin::Acos
                        | Builtin::Tan
                        | Builtin::Atan,
                        [arg],
                    ) => self.rowwise_expr_info(session, arg, schema, allow_globals),
                    (
                        Builtin::Add
                        | Builtin::Subtract
                        | Builtin::Multiply
                        | Builtin::Divide
                        | Builtin::Div
                        | Builtin::Mod
                        | Builtin::And
                        | Builtin::Or
                        | Builtin::Fill
                        | Builtin::Equal
                        | Builtin::NotEqual
                        | Builtin::Less
                        | Builtin::LessEqual
                        | Builtin::Greater
                        | Builtin::GreaterEqual
                        | Builtin::Xbar
                        | Builtin::Xexp
                        | Builtin::Xlog,
                        [lhs, rhs],
                    ) => {
                        let l = self.rowwise_expr_info(session, lhs, schema, allow_globals)?;
                        let r = self.rowwise_expr_info(session, rhs, schema, allow_globals)?;
                        Some(l || r)
                    }
                    (Builtin::Cast, [lhs, rhs]) if is_safe_elementwise_cast_target(lhs) => {
                        self.rowwise_expr_info(session, rhs, schema, allow_globals)
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Recognize a combinable four-part aggregate whose argument(s) are strictly
    /// row-wise expressions referencing at least one column (or virtual `i`).
    pub(super) fn recognize_fast_agg(
        &self,
        session: &Session,
        node: &Node,
        schema: &[String],
        allow_globals: bool,
    ) -> Option<FastAggSpec> {
        let Expr::Apply(callable, args) = &node.expr else { return None };
        let b = self.resolve_unshadowed_builtin(session, callable, schema)?;
        let is_col_expr = |arg: &Node| self.rowwise_expr_info(session, arg, schema, allow_globals) == Some(true);
        match (b, args.as_slice()) {
            (Builtin::Count, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Count, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Sum, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Sum, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Prd, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Prd, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Min, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Min, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Max, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Max, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Avg, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Avg, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::First, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::First, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Last, [arg]) if is_col_expr(arg) => Some(FastAggSpec { kind: FastAggKind::Last, input: FastAggInput::Unary(arg.clone()) }),
            (Builtin::Wsum, [w, v]) if is_col_expr(w) && is_col_expr(v) => {
                Some(FastAggSpec { kind: FastAggKind::Wsum, input: FastAggInput::Binary(w.clone(), v.clone()) })
            }
            (Builtin::Wavg, [w, v]) if is_col_expr(w) && is_col_expr(v) => {
                Some(FastAggSpec { kind: FastAggKind::Wavg, input: FastAggInput::Binary(w.clone(), v.clone()) })
            }
            _ => None,
        }
    }

    /// Entry point for textual `select`/`exec`/`update`/`delete`.
    pub(super) fn query(&mut self, session: &mut Session, query: &Query) -> Result<Value, QError> {
        let plan = QueryPlan::from_ast(self, session, query)?;
        let source_val = self.eval(session, &query.source)?;
        self.execute_plan(session, &plan, source_val)
    }

    /// Entry point for functional `?[t;c;b;a]`, `?[t;c;b;a;n]`, `?[t;c;b;a;n;g]`.
    pub(super) fn functional_select(&mut self, session: &mut Session, mut args: Vec<Value>) -> Result<Value, QError> {
        let order = if args.len() == 6 {
            parse_order_arg(args.pop().unwrap())?
        } else {
            None
        };
        let limit = if args.len() == 5 {
            Some(args.pop().unwrap())
        } else {
            None
        };
        let (a, b, c, source) = (
            args.pop().expect("4"),
            args.pop().expect("3"),
            args.pop().expect("2"),
            args.pop().expect("1"),
        );
        let filters = parse_filters(c)?;
        let (verb, distinct, by, by_as_dict) = match b {
            Value::Bool(false) => (QueryVerb::Select, false, Vec::new(), false),
            Value::Bool(true) => (QueryVerb::Select, true, Vec::new(), false),
            Value::List(items) if items.is_empty() => (QueryVerb::Exec, false, Vec::new(), false),
            Value::Dict(d) => {
                let by = parse_dict_phrases(&d)?;
                /*
                 * `?[t;c;by_dict;a]` is `select ... by` when `a` is a dict or `()`,
                 * and `exec ... by` when `a` is a single expression tree.
                 */
                let verb = if matches!(&a, Value::Dict(_)) || matches!(&a, Value::List(items) if items.is_empty()) {
                    QueryVerb::Select
                } else {
                    QueryVerb::Exec
                };
                (verb, false, by, true)
            }
            by_tree => {
                // Single unnamed `by` tree (`exec ... by s`) -> always `exec`.
                let node = parse::query_phrase(parse::from_tree(&by_tree)?);
                (QueryVerb::Exec, false, vec![(None, node)], false)
            }
        };
        let (columns, columns_as_dict) = match a {
            Value::List(items) if items.is_empty() => (Vec::new(), false),
            Value::Dict(d) => (parse_dict_phrases(&d)?, true),
            tree if verb == QueryVerb::Exec => (vec![(None, parse::query_phrase(parse::from_tree(&tree)?))], false),
            _ => return Err(type_error()),
        };
        let plan = QueryPlan {
            verb,
            distinct,
            limit,
            order,
            columns,
            columns_as_dict,
            by,
            by_as_dict,
            filters,
            delete_cols: Vec::new(),
        };
        self.execute_plan(session, &plan, source)
    }

    /// Entry point for functional `![t;c;b;a]` (`update` and `delete`).
    pub(super) fn functional_modify(&mut self, session: &mut Session, mut args: Vec<Value>) -> Result<Value, QError> {
        let (a, b, c, source) = (
            args.pop().expect("4"),
            args.pop().expect("3"),
            args.pop().expect("2"),
            args.pop().expect("1"),
        );
        let filters = parse_filters(c)?;
        let (by, by_as_dict) = match b {
            Value::Bool(_) => (Vec::new(), false),
            Value::Dict(d) => (parse_dict_phrases(&d)?, true),
            _ => return Err(type_error()),
        };
        match a {
            Value::Dict(d) => {
                let columns = parse_dict_phrases(&d)?;
                let plan = QueryPlan {
                    verb: QueryVerb::Update,
                    distinct: false,
                    limit: None,
                    order: None,
                    columns,
                    columns_as_dict: true,
                    by,
                    by_as_dict,
                    filters,
                    delete_cols: Vec::new(),
                };
                self.execute_plan(session, &plan, source)
            }
            Value::Symbol(col) => {
                if !by.is_empty() || !filters.is_empty() {
                    return Err(QError::new(ErrorKind::Nyi));
                }
                let plan = QueryPlan {
                    verb: QueryVerb::Delete,
                    distinct: false,
                    limit: None,
                    order: None,
                    columns: Vec::new(),
                    columns_as_dict: false,
                    by: Vec::new(),
                    by_as_dict: false,
                    filters: Vec::new(),
                    delete_cols: vec![col.name_key().into_owned()],
                };
                self.execute_plan(session, &plan, source)
            }
            Value::Vector(Column::Symbols(cols)) => {
                if !by.is_empty() {
                    return Err(type_error());
                }
                let delete_cols: Vec<String> = cols.iter().map(|s| s.name_key().into_owned()).collect();
                if !delete_cols.is_empty() && !filters.is_empty() {
                    return Err(QError::new(ErrorKind::Nyi));
                }
                let plan = QueryPlan {
                    verb: QueryVerb::Delete,
                    distinct: false,
                    limit: None,
                    order: None,
                    columns: Vec::new(),
                    columns_as_dict: false,
                    by: Vec::new(),
                    by_as_dict: false,
                    filters,
                    delete_cols,
                };
                self.execute_plan(session, &plan, source)
            }
            _ => Err(type_error()),
        }
    }

    pub(super) fn execute_plan(&mut self, session: &mut Session, plan: &QueryPlan, source: Value) -> Result<Value, QError> {
        match plan.verb {
            QueryVerb::Delete => self.execute_delete(session, plan, source),
            QueryVerb::Update => self.execute_update(session, plan, source),
            QueryVerb::Select | QueryVerb::Exec => {
                let resolved = match source {
                    Value::Symbol(name) if name.starts_with_byte(b':') => {
                        let path = files::file_path(&Value::Symbol(name))?;
                        self.load_file(&path)?
                    }
                    Value::Symbol(name) => self.lookup_global(session, &name.name_key())?,
                    other => other,
                };
                match resolved {
                    Value::Disk(table) => self.disk_query_plan(session, plan, table),
                    other => self.query_in_memory(session, plan, other),
                }
            }
        }
    }

    /// Execute `select` or `exec` against an in-memory simple or keyed table,
    /// or a plain `select from d` on a dictionary.
    pub(super) fn query_in_memory(&mut self, session: &mut Session, plan: &QueryPlan, source: Value) -> Result<Value, QError> {
        if let Value::Dict(ref d) = source
            && !d.is_keyed_table()
            && plan.verb == QueryVerb::Select
            && plan.columns.is_empty()
            && plan.filters.is_empty()
            && !plan.has_by()
            && !plan.distinct
            && plan.limit.is_none()
            && plan.order.is_none()
        {
            return Ok(source);
        }
        let (table, key_count) = unkey_source(source)?;
        self.query_table_with_count(session, plan, table, key_count, None, None)
    }

    /// Keep ordinary scope construction when evaluation can be inspected
    /// or interrupted. Callers must also prove the expression is pure.
    pub(super) fn allow_direct_inputs(&self) -> bool {
        !self.restricted_eval
            && !self.profiling()
            && self.debugger.is_none()
            && !self.tracing
            && self.execution_deadline.is_none()
            && self.evaluating.is_empty()
    }

    /*
     * Restrict fusion to a complete pure expression. Any additional
     * expression could observe a skipped scope, name lookup or callback.
     */
    fn filtered_long_aggregate(&self, session: &Session, plan: &QueryPlan, table: &Table) -> Option<Value> {
        if plan.verb != QueryVerb::Exec || plan.columns_as_dict || plan.has_by()
            || !self.allow_direct_inputs()
        {
            return None;
        }
        let [(_, agg)] = plan.columns.as_slice() else { return None };
        let [filter] = plan.filters.as_slice() else { return None };
        let Expr::Apply(callable, args) = &agg.expr else { return None };
        let [term] = args.as_slice() else { return None };
        let Expr::Apply(compare, operands) = &filter.expr else { return None };
        let [field, literal] = operands.as_slice() else { return None };
        let Expr::Lit(Value::Long(bound)) = literal.expr else { return None };
        let schema: Vec<_> = table.columns().iter().map(|(name,_)| name.clone()).collect();
        let op = self.resolve_unshadowed_builtin(session, callable, &schema)?;
        if !matches!(op, Builtin::Sum | Builtin::Last) { return None; }
        let test: fn(i64, i64) -> bool = match self.resolve_unshadowed_builtin(session, compare, &schema)? {
            Builtin::Greater => |a,b| a > b, Builtin::GreaterEqual => |a,b| a >= b,
            Builtin::Less => |a,b| a < b, Builtin::LessEqual => |a,b| a <= b,
            Builtin::Equal => |a,b| a == b, Builtin::NotEqual => |a,b| a != b,
            _ => return None,
        };
        let longs = |arg: &Node| {
            let Expr::Name(name) = &arg.expr else { return None };
            if name == "i" || name.contains('.') { return None; }
            // query_scope inserts in schema order, so the last duplicate wins.
            let (_, Column::Longs(xs)) = table.columns().iter().rev().find(|(n,_)| n == name)? else { return None };
            Some(xs)
        };
        let (values, predicate) = (longs(term)?, longs(field)?);
        if op == Builtin::Last {
            /*
             * Both inputs are immutable columns. Stop at the first qualifying
             * row from the right, including when its value is itself null.
             */
            let index = predicate.iter().rposition(|&y| test(y, bound));
            return Some(Value::Long(index.map_or(i64::MIN, |i| values[i])));
        }
        let total = values.iter().zip(predicate).filter_map(|(&x,&y)| {
            (test(y, bound) && x != i64::MIN).then_some(x)
        }).fold(0, i64::wrapping_add);
        Some(Value::Long(total))
    }

    fn filtered_rows(
        &mut self,
        session: &mut Session,
        filters: &[Node],
        table: &Table,
        total_rows: usize,
        virtual_i: Option<&[i64]>,
        mut rows: Option<Selection>,
    ) -> Result<Option<Selection>, QError> {
        let mut start_idx = 0usize;
        if rows.is_none()
            && virtual_i.is_none()
            && total_rows == table.row_count()
            && self.allow_direct_inputs()
            && !filters.is_empty()
        {
            let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
            let find_col = |node: &Node| -> Option<&Column> {
                let Expr::Name(name) = &node.expr else { return None };
                if name == "i" || name.contains('.') {
                    return None;
                }
                table.columns().iter().rev().find(|(n, _)| n == name).map(|(_, c)| c)
            };
            let mut preds = Vec::with_capacity(filters.len());
            for filter in filters {
                if let Some(p) = self.parse_row_pred(session, filter, &schema, &find_col) {
                    preds.push(p);
                } else {
                    break;
                }
            }
            if !preds.is_empty() {
                start_idx = preds.len();
                let mut range = 0..total_rows;
                let mut active = Vec::with_capacity(preds.len());
                for pred in preds {
                    if !pred.narrow_sorted(&mut range) {
                        active.push(pred);
                    }
                }
                fused::narrow_parted(&mut active, &mut range);
                fused::order_active_preds(&mut active);
                if active.is_empty() {
                    rows = Some(if range.start == 0 && range.end == total_rows {
                        Selection::Full(total_rows)
                    } else {
                        Selection::Indices(range.collect())
                    });
                } else {
                    let threads = crate::pool::query_threads(self.worker_limit);
                    let matched = fused::collect_matching_rows(&active, range, threads);
                    rows = Some(Selection::Indices(matched));
                }
            }
        }
        for filter in &filters[start_idx..] {
            let scope = filtered_scope(
                table,
                &parse::names_in(filter),
                rows.as_ref(),
                total_rows,
                virtual_i,
            );
            let keep = self.with_columns(scope, |db| db.eval(session, filter))?;
            rows = Some(filter_rows(rows, total_rows, keep)?);
        }
        Ok(rows)
    }

    /// Core in-memory `select`/`exec` executor. `override_rows` is `Some(n)` only
    /// when a disk query projected zero real columns (e.g. `select count i from hdb`)
    /// so `i` still reflects the surviving row count `n`. `virtual_i` carries the
    /// original row indices surviving a disk `where` clause so projections see
    /// the unrenumbered positions.
    pub(super) fn query_table_with_count(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: Arc<Table>,
        key_count: usize,
        override_rows: Option<usize>,
        virtual_i: Option<&[i64]>,
    ) -> Result<Value, QError> {
        if override_rows.is_none() && virtual_i.is_none() {
            if let Some(result) = self.try_fused_ungrouped(session, plan, &table) {
                return result;
            }
            if let Some(result) = self.try_fused_filtered_grouped(session, plan, &table)? {
                return Ok(result);
            }
            if let Some(result) = self.try_fused_filtered_select(session, plan, &table, key_count) {
                return result;
            }
        }
        if let Some(result) = self.filtered_long_aggregate(session, plan, &table) { return Ok(result); }
        let total_rows = override_rows.unwrap_or_else(|| table.row_count());
        let rows =
            self.filtered_rows(session, &plan.filters, &table, total_rows, virtual_i, None)?;
        if plan.has_by() {
            let result =
                self.query_grouped(session, plan, &table, rows.as_ref(), total_rows, virtual_i)?;
            return apply_sort_and_limit(result, plan.order.as_ref(), plan.limit.as_ref());
        }

        // Plain `select from t` / `exec from t` (no columns, no `by`).
        if plan.columns.is_empty() {
            if plan.verb == QueryVerb::Exec
                && table.columns().iter().all(|(_,c)| !matches!(c, Column::Mixed(_) | Column::NestedTable(_)))
            {
                let last = match &rows {
                    Some(Selection::Indices(rows)) => rows.last().copied(),
                    Some(Selection::Full(n)) => n.checked_sub(1),
                    None => table.row_count().checked_sub(1),
                };
                return Ok(Value::row(&table, last));
            }
            let selected = match &rows {
                None => (*table).clone(),
                Some(Selection::Indices(r)) => table.select_rows(r),
                Some(Selection::Full(_)) => table.gather_all(),
            };
            if plan.verb == QueryVerb::Exec {
                let row = if selected.row_count() == 0 {
                    Value::row(&selected, None)
                } else {
                    Value::row(&selected, Some(selected.row_count() - 1))
                };
                return Ok(row);
            }
            let mut result = if plan.distinct {
                let kept = ops::order::table_first_positions(&selected);
                rekey_table(selected.select_rows(&kept), key_count)?
            } else {
                rekey_table(selected, key_count)?
            };
            result = apply_sort_and_limit(result, plan.order.as_ref(), plan.limit.as_ref())?;
            return Ok(result);
        }

        // Ungrouped `select` / `exec` with phrases.
        let mut names = BTreeSet::new();
        for (_, node) in &plan.columns {
            names.extend(parse::names_in(node));
        }
        let scope = filtered_scope(&table, &names, rows.as_ref(), total_rows, virtual_i);
        /*
         * Rank depends on whether *any* phrase references a field. This
         * is the same union of names that was used to construct the scope.
         */
        let references_column = names.contains("i") || table.columns().iter().any(|(n,_)| mentions_column(&names,n));
        let evaluated: Vec<(Option<String>, Value)> = self.with_columns(scope, |db| {
            plan.columns.iter().map(|(name, node)| {
                let val = db.eval(session, node)?;
                Ok((name.clone(), val))
            }).collect::<Result<Vec<_>, QError>>()
        })?;
        Self::project_ungrouped(plan, evaluated, references_column)
    }

    /// Apply the same rank, broadcasting and result shape rules to ordinary
    /// phrases and to completed streaming aggregates.
    pub(super) fn project_ungrouped(
        plan: &QueryPlan,
        evaluated: Vec<(Option<String>, Value)>,
        references_column: bool,
    ) -> Result<Value, QError> {
        if plan.verb == QueryVerb::Exec {
            if !plan.columns_as_dict && evaluated.len() == 1 {
                return Ok(evaluated.into_iter().next().expect("one").1);
            }
            let keys = ops::symbols(evaluated.iter().map(|(n, _)| Sym::from_name_key(n.as_deref().unwrap_or("x"))));
            let vals = Value::from_items(evaluated.into_iter().map(|(_, v)| v).collect());
            return ops::dict(keys, vals);
        }

        /*
         * `select` with phrases: if every phrase evaluated to an atom, require at
         * least one phrase to reference a table column or virtual `i` (otherwise
         * `select a:1 from t` signals `'rank`).
         */
        let all_atoms = evaluated.iter().all(|(_, v)| v.is_atom());
        if all_atoms {
            if !references_column {
                return Err(QError::new(ErrorKind::Rank));
            }
            let cols: Vec<(String, Column)> = evaluated.into_iter().map(|(name, val)| {
                let col = Column::singleton(&val).ok_or_else(type_error)?;
                Ok((name.unwrap_or_else(|| "x".into()), col))
            }).collect::<Result<Vec<_>, QError>>()?;
            let mut result = Value::Table(Arc::new(Table::with_any_names(cols).map_err(table_error)?));
            if plan.distinct {
                result = ops::order::distinct(&result)?;
            }
            return apply_sort_and_limit(result, plan.order.as_ref(), plan.limit.as_ref());
        }

        // At least one phrase is a vector/list; atoms broadcast to its length.
        let target_len = evaluated.iter().find_map(|(_, v)| match v {
            Value::Vector(c) => Some(c.len()),
            Value::List(items) => Some(items.len()),
            Value::Table(t) => Some(t.row_count()),
            _ => None,
        }).ok_or_else(|| QError::new(ErrorKind::Rank))?;
        let cols: Vec<(String, Column)> = evaluated.into_iter().map(|(name, val)| {
            let col = value_to_column(val, target_len)?;
            Ok((name.unwrap_or_else(|| "x".into()), col))
        }).collect::<Result<Vec<_>, QError>>()?;
        let mut table_out = Table::with_any_names(cols).map_err(table_error)?;
        if plan.distinct {
            let kept = ops::order::table_first_positions(&table_out);
            table_out = table_out.select_rows(&kept);
        }
        apply_sort_and_limit(Value::Table(Arc::new(table_out)), plan.order.as_ref(), plan.limit.as_ref())
    }

    /// Execute grouped `select ... by ...` or `exec ... by ...` in memory.
    fn query_grouped(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: &Table,
        selection: Option<&Selection>,
        total_rows: usize,
        virtual_i: Option<&[i64]>,
    ) -> Result<Value, QError> {
        let filtered_len = selection.map_or(total_rows, Selection::len);
        let rows = selection.and_then(Selection::remapping);
        // Evaluate `by` key expressions on the filtered rows.
        let mut by_names_needed = BTreeSet::new();
        for (_, node) in &plan.by {
            by_names_needed.extend(parse::names_in(node));
        }
        let by_scope = filtered_scope(table, &by_names_needed, selection, total_rows, virtual_i);
        let by_cols: Vec<(String, Column)> = self.with_columns(by_scope, |db| {
            plan.by.iter().map(|(name, node)| {
                let val = db.eval(session, node)?;
                let col = value_to_column(val, filtered_len)?;
                Ok((name.clone().unwrap_or_else(|| "x".into()), col))
            }).collect::<Result<Vec<_>, QError>>()
        })?;
        let by_col_names: Vec<String> = by_cols.iter().map(|(n, _)| n.clone()).collect();

        // Check for key/value column name collisions on `select ... by`.
        if plan.verb == QueryVerb::Select && !plan.columns.is_empty() {
            let col_names: Vec<String> = plan.columns.iter().map(|(n, _)| n.clone().unwrap_or_else(|| "x".into())).collect();
            check_dup_col_group(&by_col_names, &col_names)?;
        }

        // Empty grouped result keeps key and value types.
        if filtered_len == 0 {
            return self.empty_grouped_result(session, plan, table, by_cols, total_rows);
        }

        // Vectorized direct-indexed / packed flat-hash parallel grouping fast path.
        if let Some(result) = self.try_vectorized_grouped(session, plan, table, &by_cols, rows, filtered_len)? {
            return Ok(result);
        }
        // Hash-group filtered rows and sort groups lexicographically by key row.
        let key_refs: Vec<&Column> = by_cols.iter().map(|(_, c)| c).collect();
        if let Some(result) = self.stream_direct_groups(session, plan, table, &by_cols, rows, filtered_len)? {
            return Ok(result);
        }
        let mut groups = ops::order::columns_groups(&key_refs, filtered_len);
        groups.sort_by(|a, b| ops::order::cmp_table_rows(&key_refs, a.0, b.0));

        // Build sorted key side (`s#`).
        let rep_rows: Vec<usize> = groups.iter().map(|(rep, _)| *rep).collect();
        let key_side = build_sorted_key_side(&by_cols, &rep_rows, plan.by_as_dict)?;

        /*
         * Empty `columns` (`select by s from t` / `exec by s from t`): last row per group
         * for all non-key columns of `table`.
         */
        if plan.columns.is_empty() {
            let last_rows: Vec<usize> = groups.iter().map(|(_, members)| {
                let local = *members.last().expect("nonempty group");
                rows.map_or(local, |r| r[local])
            }).collect();
            let mut value_cols: Vec<(String, Column)> = table.columns().iter()
                .filter(|(n, _)| !by_col_names.contains(n))
                .map(|(n, c)| (n.clone(), c.select_rows(&last_rows)))
                .collect();
            if value_cols.is_empty() {
                // Edge case: every column of `t` appeared in `by`.
                for (n, c) in table.columns() {
                    value_cols.push((n.clone(), c.select_rows(&last_rows)));
                }
            }
            let val_table = Value::Table(Arc::new(Table::with_any_names(value_cols).map_err(table_error)?));
            return ops::dict(key_side, val_table);
        }

        let mut grouped = GroupedRows {
            groups,
            filtered_len,
            inverse: None,
        };

        let schema: Vec<String> = table.columns().iter().map(|(n, _)| n.clone()).collect();
        let mut evaluated_cols: Vec<(String, Value)> = Vec::with_capacity(plan.columns.len());
        for (name, node) in &plan.columns {
            let col_name = name.clone().unwrap_or_else(|| "x".into());
            // Try the single-pass four-part aggregate path first.
            if let Some(val) = self.try_fast_grouped_agg(
                session,
                table,
                &schema,
                selection,
                total_rows,
                &mut grouped,
                virtual_i,
                node,
            )? {
                evaluated_cols.push((col_name, val));
                continue;
            }
            // General per-group evaluation.
            let needed = parse::names_in(node);
            let mut per_group = Vec::with_capacity(grouped.groups.len());
            for (_, members) in &grouped.groups {
                let scope = group_scope(table, &needed, rows, members, virtual_i);
                let val = self.with_columns(scope, |db| db.eval(session, node))?;
                per_group.push(val);
            }
            evaluated_cols.push((col_name, Value::from_items(per_group)));
        }

        if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && evaluated_cols.len() == 1 {
            return ops::dict(key_side, evaluated_cols.into_iter().next().expect("one").1);
        }

        let val_cols: Vec<(String, Column)> = evaluated_cols.into_iter().map(|(n, v)| {
            let col = Column::of_list(v).ok_or_else(type_error)?;
            Ok((n, col))
        }).collect::<Result<Vec<_>, QError>>()?;
        let val_table = Value::Table(Arc::new(Table::with_any_names(val_cols).map_err(table_error)?));
        ops::dict(key_side, val_table)
    }

    /// Consume pure, direct table fields while discovering groups. Decide
    /// eligibility for the whole projection before scanning a single value.
    /// Computed inputs and callbacks keep the original phrase-major path.
    fn stream_direct_groups(
        &self, session: &Session, plan: &QueryPlan, table: &Table,
        by_cols: &[(String, Column)], rows: Option<&[usize]>, len: usize,
    ) -> Result<Option<Value>, QError> {
        if !self.allow_direct_inputs() {
            return Ok(None);
        }
        enum Fold<'a> {
            Count(Vec<i64>),
            Sum(&'a [i64], Vec<i64>),
            Long(LongGroups<'a>),
            First(&'a Column),
            Last(&'a Column),
            Ordered(&'a Column, Option<&'a Column>, Box<AggState>, Vec<AggState>),
        }
        let schema: Vec<_> = table.columns().iter().map(|(n,_)| n.clone()).collect();
        let direct = |node: &Node| {
            let Expr::Name(name) = &node.expr else { return None };
            if name == "i" || name.contains('.') { return None; }
            let (_,c) = table.columns().iter().rev().find(|(n,_)| n == name)?;
            (!matches!(c, Column::Mixed(_) | Column::Enums(..) | Column::NestedTable(_))).then_some(c)
        };
        let build = |node: &Node| {
            let spec = self.recognize_fast_agg(session, node, &schema, false)?;
            let (a,b) = match &spec.input {
                FastAggInput::Unary(arg) => {
                    if matches!(spec.kind, FastAggKind::Count) && matches!(&arg.expr, Expr::Name(n) if n == "i") {
                        return Some(Fold::Count(Vec::new()));
                    }
                    (direct(arg)?, None)
                }
                FastAggInput::Binary(x,y) => (direct(x)?, Some(direct(y)?)),
            };
            Some(match (spec.kind, a) {
                (FastAggKind::Count, _) => Fold::Count(Vec::new()),
                (FastAggKind::Sum, Column::Longs(xs)) => Fold::Sum(xs, Vec::new()),
                (FastAggKind::First, _) => Fold::First(a),
                (FastAggKind::Last, _) => Fold::Last(a),
                _ => match LongGroups::new(spec.kind, a) {
                    Some(groups) => Fold::Long(groups),
                    None => {
                        Fold::Ordered(a, b, Box::new(AggState::new(spec.kind, a, b)?), Vec::new())
                    }
                },
            })
        };
        let Some(mut folds) = plan.columns.iter().map(|(_,node)| build(node)).collect::<Option<Vec<_>>>() else {
            return Ok(None);
        };
        let keys: Vec<_> = by_cols.iter().map(|(_,c)| c).collect();
        let mut buckets = ops::order::GroupIndex::new(&keys);
        let track_last = folds.is_empty() || folds.iter().any(|fold| matches!(fold, Fold::Last(_)));
        let mut first = Vec::new();
        let mut last = Vec::new();
        let original = |i: usize| rows.map_or(i, |r| r[i]);
        for local in 0..len {
            let g = buckets.insert(local, first.len(), |g| first[g]);
            let new = g == first.len();
            let row = original(local);
            if new {
                first.push(local);
                if track_last {
                    last.push(row);
                }
            } else if track_last {
                last[g] = row;
            }
            for fold in &mut folds {
                match fold {
                    Fold::Count(v) => {
                        if new {
                            v.push(0);
                        }
                        v[g] += 1;
                    }
                    Fold::Sum(xs,v) => {
                        if new {
                            v.push(0);
                        }
                        if xs[row] != i64::MIN { v[g] = v[g].wrapping_add(xs[row]); }
                    }
                    Fold::Long(groups) => groups.push(g, row),
                    Fold::Ordered(a,b,init,v) => {
                        if new {
                            v.push((**init).clone());
                        }
                        v[g].push(a, *b, row)?;
                    }
                    Fold::First(_) | Fold::Last(_) => (),
                }
            }
        }
        drop(buckets);
        let mut order: Vec<_> = (0..first.len()).collect();
        order.sort_by(|&a,&b| ops::order::cmp_table_rows(&keys, first[a], first[b]));
        let reps: Vec<_> = order.iter().map(|&g| first[g]).collect();
        let key_side = build_sorted_key_side(by_cols, &reps, plan.by_as_dict)?;
        let first_rows = std::cell::LazyCell::new(|| reps.iter().copied().map(original).collect::<Vec<_>>());
        let last_rows = std::cell::LazyCell::new(|| order.iter().map(|&g| last[g]).collect::<Vec<_>>());
        let mut output = Vec::new();
        if folds.is_empty() {
            let selected = &*last_rows;
            let nonkey = |name: &str| !by_cols.iter().any(|(n,_)| n == name);
            let all = !table.columns().iter().any(|(name,_)| nonkey(name));
            for (name, c) in table.columns() {
                if all || nonkey(name) { output.push((name.clone(), c.select_rows(selected))); }
            }
        }
        for ((name,_), fold) in plan.columns.iter().zip(folds) {
            let column = match fold {
                Fold::Count(v) | Fold::Sum(_,v) => Column::Longs(order.iter().map(|&g| v[g]).collect()),
                Fold::Long(groups) => groups.finish(&order),
                Fold::First(c) => c.select_rows(&first_rows),
                Fold::Last(c) => c.select_rows(&last_rows),
                Fold::Ordered(_,_,_,states) => Column::from_values(order.iter().map(|&g| states[g].clone().finish()).collect()),
            };
            if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && plan.columns.len() == 1 {
                return ops::dict(key_side, Value::column(column)).map(Some);
            }
            output.push((name.clone().unwrap_or_else(|| "x".into()), column));
        }
        let value = Value::Table(Arc::new(Table::with_any_names(output).map_err(table_error)?));
        ops::dict(key_side,value).map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fast_grouped_agg(
        &mut self,
        session: &mut Session,
        table: &Table,
        schema: &[String],
        selection: Option<&Selection>,
        total_rows: usize,
        grouped: &mut GroupedRows,
        virtual_i: Option<&[i64]>,
        node: &Node,
    ) -> Result<Option<Value>, QError> {
        let Some(spec) = self.recognize_fast_agg(session, node, schema, true) else { return Ok(None) };
        let filtered_len = grouped.filtered_len;
        let as_exact_col = |v: Value| -> Option<Column> {
            match v {
                Value::Vector(c) if c.len() == filtered_len => Some(c),
                Value::List(items) if items.len() == filtered_len => Some(Column::Mixed(items)),
                _ => None,
            }
        };
        let (col1, col2) = match &spec.input {
            FastAggInput::Unary(arg) => {
                let scope = filtered_scope(
                    table,
                    &parse::names_in(arg),
                    selection,
                    total_rows,
                    virtual_i,
                );
                let v = self.with_columns(scope, |db| db.eval(session, arg))?;
                let Some(c) = as_exact_col(v) else { return Ok(None) };
                (c, None)
            }
            FastAggInput::Binary(w, v) => {
                let mut names = parse::names_in(w);
                names.extend(parse::names_in(v));
                let scope = filtered_scope(table, &names, selection, total_rows, virtual_i);
                let (vw, vv) = self.with_columns(scope, |db| Ok((db.eval(session, w)?, db.eval(session, v)?)))?;
                let (Some(cw), Some(cv)) = (as_exact_col(vw), as_exact_col(vv)) else {
                    return Ok(None);
                };
                (cw, Some(cv))
            }
        };
        let Some(init) = AggState::new(spec.kind, &col1, col2.as_ref()) else {
            return Ok(None);
        };
        let mut states = vec![init; grouped.groups.len()];
        for (local, &g) in grouped.row_to_group().iter().enumerate() {
            states[g].push(&col1, col2.as_ref(), local)?;
        }
        let finished: Vec<Value> = states.into_iter().map(AggState::finish).collect();
        Ok(Some(Value::from_items(finished)))
    }

    fn empty_grouped_result(
        &mut self,
        session: &mut Session,
        plan: &QueryPlan,
        table: &Table,
        by_cols: Vec<(String, Column)>,
        total_rows: usize,
    ) -> Result<Value, QError> {
        let by_col_names: Vec<String> = by_cols.iter().map(|(n, _)| n.clone()).collect();
        let key_side = build_sorted_key_side(&by_cols, &[], plan.by_as_dict)?;
        if plan.columns.is_empty() {
            let mut value_cols: Vec<(String, Column)> = table.columns().iter()
                .filter(|(n, _)| !by_col_names.contains(n))
                .map(|(n, c)| (n.clone(), c.select_rows(&[])))
                .collect();
            if value_cols.is_empty() {
                for (n, c) in table.columns() {
                    value_cols.push((n.clone(), c.select_rows(&[])));
                }
            }
            let val_table = Value::Table(Arc::new(Table::with_any_names(value_cols).map_err(table_error)?));
            return ops::dict(key_side, val_table);
        }
        let mut out_cols: Vec<(String, Column)> = Vec::with_capacity(plan.columns.len());
        let mut single_val: Option<Value> = None;
        for (name, node) in &plan.columns {
            let scope = query_scope(table, &parse::names_in(node), Some(&[]), total_rows, None);
            let sample = self.with_columns(scope, |db| db.eval(session, node));
            let col = match sample {
                Ok(v) if v.is_atom() => Column::repeat(&v, 0).unwrap_or_else(|| Column::Mixed(Vec::new().into())),
                _ => Column::Mixed(Vec::new().into()),
            };
            if plan.verb == QueryVerb::Exec && !plan.columns_as_dict && plan.columns.len() == 1 {
                single_val = Some(Value::column(col));
            } else {
                out_cols.push((name.clone().unwrap_or_else(|| "x".into()), col));
            }
        }
        if let Some(v) = single_val {
            return ops::dict(key_side, v);
        }
        let val_table = Value::Table(Arc::new(Table::with_any_names(out_cols).map_err(table_error)?));
        ops::dict(key_side, val_table)
    }

    /// Execute `update` (textual and functional `![t;c;b;a]`), including named
    /// globals, keyed tables, grouped `update ... by`, and splayed tables.
    fn execute_update(&mut self, session: &mut Session, plan: &QueryPlan, source: Value) -> Result<Value, QError> {
        if plan.columns.is_empty() {
            return Err(type_error());
        }
        let (target_name, resolved) = match source {
            Value::Symbol(path) if path.starts_with_byte(b':') => {
                let dir = files::file_path(&Value::Symbol(path))?;
                self.check_file_access()?;
                self.update_splayed(session, plan, &files::trim_trailing_slashes(&dir))?;
                return Ok(Value::Symbol(path));
            }
            Value::Symbol(name) => {
                let key = name.name_key();
                // Missing named target in `update ... from `missing` signals `'type`.
                let val = self.lookup_global(session, &key).map_err(|_| type_error())?;
                (Some(name), val)
            }
            other => (None, other),
        };
        if let Value::Disk(disk_table) = resolved {
            let crate::disk::Layout::Splayed { dir, .. } = &disk_table.layout else {
                return Err(QError::with_text(ErrorKind::Other, "par"));
            };
            self.check_file_access()?;
            self.update_splayed(session, plan, dir)?;
            return Ok(match target_name {
                Some(name) => Value::Symbol(name),
                None => Value::Disk(disk_table),
            });
        }

        let (table, key_count) = unkey_source(resolved)?;
        let updated = self.update_table(session, plan, &table)?;
        let result = rekey_table(updated, key_count)?;
        match target_name {
            Some(name) => {
                self.assign_global(session, &name.name_key(), result)?;
                Ok(Value::Symbol(name))
            }
            None => Ok(result),
        }
    }

    /// Compute the updated `Table` for an `update` plan. Phrases evaluate
    /// sequentially left-to-right so later columns can reference earlier ones.
    pub(super) fn update_table(&mut self, session: &mut Session, plan: &QueryPlan, table: &Table) -> Result<Table, QError> {
        let total_rows = table.row_count();
        let mut rows = self.filtered_rows(session, &plan.filters, table, total_rows, None, None)?;
        let filtered_len = rows.as_ref().map_or(total_rows, Selection::len);

        // Precompute groups once against the original table when `by` is present.
        let groups: Option<Vec<(usize, Vec<usize>)>> = if plan.has_by() {
            let mut by_needed = BTreeSet::new();
            for (_, node) in &plan.by {
                by_needed.extend(parse::names_in(node));
            }
            let by_scope = filtered_scope(table, &by_needed, rows.as_ref(), total_rows, None);
            let by_cols: Vec<Column> = self.with_columns(by_scope, |db| {
                plan.by.iter().map(|(_, node)| {
                    let val = db.eval(session, node)?;
                    value_to_column(val, filtered_len)
                }).collect::<Result<Vec<_>, QError>>()
            })?;
            if filtered_len == 0 {
                Some(Vec::new())
            } else {
                let key_refs: Vec<&Column> = by_cols.iter().collect();
                Some(ops::order::columns_groups(&key_refs, filtered_len))
            }
        } else {
            None
        };

        let mut working = table.clone();
        for (name, node) in &plan.columns {
            let col_name = name.clone().unwrap_or_else(|| "x".into());
            let incoming = if let Some(ref groups) = groups {
                self.eval_one_grouped_update(session, &working, rows.as_ref(), groups, node)?
            } else {
                let scope = filtered_scope(
                    &working,
                    &parse::names_in(node),
                    rows.as_ref(),
                    total_rows,
                    None,
                );
                let val = self.with_columns(scope, |db| db.eval(session, node))?;
                value_to_column(val, filtered_len)?
            };
            working = update::assign(working, col_name, incoming, rows.as_mut())?;
        }
        Ok(working)
    }

    fn eval_one_grouped_update(
        &mut self,
        session: &mut Session,
        table: &Table,
        selection: Option<&Selection>,
        groups: &[(usize, Vec<usize>)],
        node: &Node,
    ) -> Result<Column, QError> {
        let total_rows = table.row_count();
        let filtered_len = selection.map_or(total_rows, Selection::len);
        let rows = selection.and_then(Selection::remapping);
        let needed = parse::names_in(node);
        if filtered_len == 0 {
            let scope = query_scope(table, &needed, Some(&[]), total_rows, None);
            return Ok(match self.with_columns(scope, |db| db.eval(session, node)) {
                Ok(v) if v.is_atom() => Column::repeat(&v, 0).unwrap_or_else(|| Column::Mixed(Vec::new().into())),
                Ok(Value::Vector(c)) => c.select_rows(&[]),
                _ => Column::Mixed(Vec::new().into()),
            });
        }
        let mut scattered =
            update::GroupedOutput::new(filtered_len, self, session, table, &needed, node);
        for (_, members) in groups {
            let scope = group_scope(table, &needed, rows, members, None);
            let val = self.with_columns(scope, |db| db.eval(session, node))?;
            let col = value_to_column(val, members.len())?;
            scattered.write(members, &col);
        }
        Ok(scattered.finish())
    }

    /// Execute `delete` (textual and functional `![t;c;0b;cols]`): namespaces,
    /// dictionaries, simple tables, keyed tables, and named globals.
    fn execute_delete(&mut self, session: &mut Session, plan: &QueryPlan, source: Value) -> Result<Value, QError> {
        /*
         * `delete a from `.`` or `![`.ns; (); 0b; enlist `a]`.
         * Only treat a dotted symbol as a namespace when it is `.` or does not
         * name an existing global or view binding (such as `.ns.t` or `.ns.d`).
         */
        if let Value::Symbol(namespace) = &source
            && namespace.starts_with_byte(b'.')
            && !plan.delete_cols.is_empty()
            && plan.filters.is_empty()
        {
            let ns_key = namespace.name_key();
            let is_existing_binding = ns_key != "."
                && (self.globals.contains_key(ns_key.as_ref()) || self.views.contains_key(ns_key.as_ref()));
            if !is_existing_binding {
                self.check_binding_write()?;
                let namespace = *namespace;
                for name in &plan.delete_cols {
                    let key = if namespace.eq_str(".") { name.clone() } else { format!("{}.{name}", namespace.name_key()) };
                    let global = self.globals.remove(&key);
                    let view = self.views.remove(&key);
                    let born = self.born.remove(&key);
                    if global.is_some() || view.is_some() {
                        self.journal(super::Undo::Binding { key: key.clone(), global, view: view.map(Box::new), born, upsert: None });
                        self.bump_binding_rev(&key);
                    }
                }
                return Ok(Value::Symbol(namespace));
            }
        }

        let (target_name, resolved) = match source {
            Value::Symbol(name) => {
                let key = name.name_key();
                let val = self.lookup_global(session, &key).map_err(|_| type_error())?;
                (Some(name), val)
            }
            other => (None, other),
        };

        if matches!(&resolved, Value::Disk(table) if table.field().is_some()) {
            return Err(QError::with_text(ErrorKind::Other, "par"));
        }

        // `delete k1, k2 from dict` on a non-keyed dictionary.
        if let Value::Dict(d) = &resolved && !d.is_keyed_table() {
            if !plan.filters.is_empty() {
                return Err(type_error());
            }
            let Value::Vector(Column::Symbols(keys)) = d.keys() else { return Err(type_error()) };
            let drop_set: HashSet<Sym> = plan.delete_cols.iter().map(|n| Sym::from_name_key(n)).collect();
            let keep_idx: Vec<usize> = keys.iter().enumerate()
                .filter_map(|(i, k)| (!drop_set.contains(k)).then_some(i))
                .collect();
            let new_keys = Value::Vector(Column::Symbols(keep_idx.iter().map(|&i| keys[i]).collect()));
            let new_vals = ops::list::pick(d.values(), &keep_idx);
            let result = ops::dict(new_keys, new_vals)?;
            return match target_name {
                Some(name) => {
                    self.assign_global(session, &name.name_key(), result)?;
                    Ok(Value::Symbol(name))
                }
                None => Ok(result),
            };
        }

        let (table, key_count) = unkey_source(resolved)?;
        let result = if plan.delete_cols.is_empty() {
            rekey_table(self.delete_rows(session, &table, &plan.filters)?, key_count)?
        } else {
            let mut new_key_count = key_count;
            let mut kept_cols = Vec::with_capacity(table.columns().len());
            for (idx, (n, c)) in table.columns().iter().enumerate() {
                if plan.delete_cols.contains(n) {
                    if idx < key_count {
                        new_key_count -= 1;
                    }
                } else {
                    kept_cols.push((n.clone(), c.clone()));
                }
            }
            if kept_cols.is_empty() {
                return Err(QError::new(ErrorKind::Rank));
            }
            let out = Table::with_any_names(kept_cols).map_err(table_error)?;
            rekey_table(out, new_key_count)?
        };

        match target_name {
            Some(name) => {
                self.assign_global(session, &name.name_key(), result)?;
                Ok(Value::Symbol(name))
            }
            None => Ok(result),
        }
    }

    fn delete_rows(
        &mut self,
        session: &mut Session,
        table: &Table,
        filters: &[Node],
    ) -> Result<Table, QError> {
        let Some((first, rest)) = filters.split_first() else {
            return Ok(table.gather(0..0));
        };
        let n = table.row_count();
        /*
         * Delete exposes an explicit selection even to its first predicate.
         * Gathering clears attributes and normalizes mixed cells.
         */
        let scope = bind_query_columns(
            table,
            &parse::names_in(first),
            || (0..n as i64).collect(),
            Column::gather_all,
        );
        let remove = self.with_columns(scope, |db| db.eval(session, first))?;
        if rest.is_empty() {
            match &remove {
                Value::Bool(true) => return Ok(table.gather(0..0)),
                Value::Bool(false) => return Ok(table.gather_all()),
                Value::Vector(Column::Bools(mask)) if mask.len() == n => {
                    if u32::try_from(n).is_ok() {
                        let kept = ops::mask::retained(mask, |i| i as u32)?;
                        return Ok(match kept {
                            None => table.gather_all(),
                            Some(rows) => table.gather(rows.iter().map(|&i| i as usize)),
                        });
                    }
                    return Ok(match ops::mask::retained(mask, |i| i)? {
                        None => table.gather_all(),
                        Some(rows) => table.select_rows(&rows),
                    });
                }
                _ => {}
            }
        }

        let first = filter_rows(None, n, remove)?;
        let selected = self
            .filtered_rows(session, rest, table, n, None, Some(first))?
            .expect("an explicit first selection");
        if selected.len() == 0 {
            return Ok(table.gather_all());
        }
        let Selection::Indices(rows) = selected else {
            return Ok(table.gather(0..0));
        };
        // Filters preserve order and cannot duplicate positions.
        let mut kept = Vec::with_capacity(n - rows.len());
        let mut next = 0;
        for excluded in rows {
            kept.extend(next..excluded);
            next = excluded + 1;
        }
        kept.extend(next..n);
        Ok(table.select_rows(&kept))
    }

    /// `(agg; data) fby keys`: group `data` by `keys`, apply `agg` to each group,
    /// and broadcast each group's result back to every row in that group.
    pub(super) fn eval_fby(&mut self, session: &mut Session, left: Value, right: Value) -> Result<Value, QError> {
        let Value::List(pair) = left else { return Err(type_error()) };
        if pair.len() != 2 {
            return Err(QError::new(ErrorKind::Length));
        }
        let (func, data) = (&pair[0], &pair[1]);
        let n = data.list_count().ok_or_else(type_error)?;
        let right_n = right.list_count().ok_or_else(type_error)?;
        if n != right_n {
            return Err(QError::new(ErrorKind::Length));
        }
        if n == 0 {
            let sample = self.apply_value(session, func, vec![data.clone()]);
            return Ok(match sample {
                Ok(v) if v.is_atom() => Column::repeat(&v, 0).map(Value::Vector).unwrap_or_else(|| Value::List(Vec::new().into())),
                _ => Value::List(Vec::new().into()),
            });
        }
        if let Some(fast) = self.try_fast_fby(func, data, &right) {
            return Ok(fast);
        }
        let groups: Vec<(usize, Vec<usize>)> = match &right {
            Value::Table(t) => {
                let refs: Vec<&Column> = t.columns().iter().map(|(_, c)| c).collect();
                ops::order::columns_groups(&refs, n)
            }
            Value::Vector(c) => ops::order::columns_groups(&[c], n),
            Value::List(items) => {
                let col = Column::Mixed(items.clone());
                ops::order::columns_groups(&[&col], n)
            }
            _ => return Err(type_error()),
        };
        let mut out = vec![Value::Unit; n];
        for (_, members) in groups {
            let slice = ops::list::pick(data, &members);
            let res = self.apply_value(session, func, vec![slice])?;
            for &pos in &members {
                out[pos] = res.clone();
            }
        }
        Ok(Value::from_items(out))
    }

    /// Single-pass direct-indexed parallel fast path for common `(agg; col) fby sym`
    /// and `(agg; col) fby enum_sym`, with parallel broadcast back to row order.
    fn try_fast_fby(&self, func: &Value, data: &Value, right: &Value) -> Option<Value> {
        enum FbyKeys<'a> {
            Sym(&'a [Sym]),
            Enum(&'a [i32], Vec<u32>),
        }
        impl FbyKeys<'_> {
            #[inline(always)]
            fn len(&self) -> usize {
                match self {
                    Self::Sym(s) => s.len(),
                    Self::Enum(o, _) => o.len(),
                }
            }
            #[inline(always)]
            fn id_at(&self, i: usize) -> usize {
                match self {
                    Self::Sym(s) => s[i].raw_id() as usize,
                    Self::Enum(o, map) => map.get(o[i] as usize).copied().unwrap_or(0) as usize,
                }
            }
        }

        fn broadcast<T: Copy + Send + Sync>(keys: &FbyKeys<'_>, lut: &[T], threads: usize) -> Vec<T> {
            let n = keys.len();
            if threads <= 1 || n < 131_072 {
                let mut out = Vec::with_capacity(n);
                match keys {
                    FbyKeys::Sym(syms) => {
                        out.extend(syms.iter().map(|&s| lut[s.raw_id() as usize]));
                    }
                    FbyKeys::Enum(ords, map) => {
                        out.extend(
                            ords.iter()
                                .map(|&o| lut[map.get(o as usize).copied().unwrap_or(0) as usize]),
                        );
                    }
                }
                return out;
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

            let mut out: Vec<T> = Vec::with_capacity(n);
            let dst = MutPtr(out.as_mut_ptr());
            let n_threads = threads.min(n / 65_536).max(1);
            let step = (n.div_ceil(n_threads) + 127) & !127;
            crate::pool::for_each_task(n_threads, |tid| {
                let start = (tid * step).min(n);
                let end = (start + step).min(n);
                let base = dst.ptr();
                match keys {
                    FbyKeys::Sym(syms) => {
                        for (off, &s) in syms[start..end].iter().enumerate() {
                            unsafe { base.add(start + off).write(lut[s.raw_id() as usize]); }
                        }
                    }
                    FbyKeys::Enum(ords, map) => {
                        for (off, &o) in ords[start..end].iter().enumerate() {
                            let id = map.get(o as usize).copied().unwrap_or(0) as usize;
                            unsafe { base.add(start + off).write(lut[id]); }
                        }
                    }
                }
            });
            unsafe { out.set_len(n); }
            out
        }

        let Value::Function(op) = func else { return None };
        let keys = match right {
            Value::Vector(Column::Symbols(syms)) => FbyKeys::Sym(syms),
            Value::Vector(Column::Enums(domain, ords)) if !domain.uses_ordinals() => {
                if domain.symbols.len() > 262_144 {
                    return None;
                }
                let map: Vec<u32> = domain.symbols.iter().map(|s| s.raw_id()).collect();
                FbyKeys::Enum(ords, map)
            }
            _ => return None,
        };
        let domain = Sym::max_id();
        let n = keys.len();
        if domain > 262_144 || n < 256 {
            return None;
        }
        let threads = crate::pool::query_threads(self.worker_limit);
        match (op, data) {
            (Builtin::Avg, Value::Vector(Column::Floats(xs))) => {
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut stats = vec![(0.0f64, 0u64); domain];
                    for i in r {
                        let f = xs[i];
                        if !f.is_nan() {
                            let slot = &mut stats[keys.id_at(i)];
                            slot.0 += f;
                            slot.1 += 1;
                        }
                    }
                    stats
                });
                let mut iter = parts.into_iter();
                let mut stats = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in stats.iter_mut().zip(p) {
                        dst.0 += src.0;
                        dst.1 += src.1;
                    }
                }
                let avgs: Vec<f64> = stats
                    .into_iter()
                    .map(|(s, c)| if c == 0 { f64::NAN } else { ops::num::canonical(s / c as f64) })
                    .collect();
                Some(Value::Vector(Column::Floats(broadcast(&keys, &avgs, threads).into())))
            }
            (Builtin::Avg, Value::Vector(Column::Longs(xs))) => {
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut stats = vec![(0.0f64, 0u64); domain];
                    for i in r {
                        let v = xs[i];
                        if v != i64::MIN {
                            let f = if v == i64::MAX {
                                f64::INFINITY
                            } else if v == i64::MIN + 1 {
                                f64::NEG_INFINITY
                            } else {
                                v as f64
                            };
                            let slot = &mut stats[keys.id_at(i)];
                            slot.0 += f;
                            slot.1 += 1;
                        }
                    }
                    stats
                });
                let mut iter = parts.into_iter();
                let mut stats = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in stats.iter_mut().zip(p) {
                        dst.0 += src.0;
                        dst.1 += src.1;
                    }
                }
                let avgs: Vec<f64> = stats
                    .into_iter()
                    .map(|(s, c)| if c == 0 { f64::NAN } else { ops::num::canonical(s / c as f64) })
                    .collect();
                Some(Value::Vector(Column::Floats(broadcast(&keys, &avgs, threads).into())))
            }
            (Builtin::Sum, Value::Vector(Column::Longs(xs))) => {
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut sums = vec![0i64; domain];
                    for i in r {
                        let v = xs[i];
                        if v != i64::MIN {
                            let slot = &mut sums[keys.id_at(i)];
                            *slot = slot.wrapping_add(v);
                        }
                    }
                    sums
                });
                let mut iter = parts.into_iter();
                let mut sums = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in sums.iter_mut().zip(p) {
                        *dst = dst.wrapping_add(src);
                    }
                }
                Some(Value::Vector(Column::Longs(broadcast(&keys, &sums, threads).into())))
            }
            (Builtin::Sum, Value::Vector(Column::Floats(xs))) => {
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut sums = vec![0.0f64; domain];
                    for i in r {
                        let f = xs[i];
                        if !f.is_nan() {
                            sums[keys.id_at(i)] += f;
                        }
                    }
                    sums
                });
                let mut iter = parts.into_iter();
                let mut sums = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in sums.iter_mut().zip(p) {
                        *dst += src;
                    }
                }
                for v in &mut sums {
                    *v = ops::num::canonical(*v);
                }
                Some(Value::Vector(Column::Floats(broadcast(&keys, &sums, threads).into())))
            }
            (Builtin::Min | Builtin::Max, Value::Vector(Column::Floats(xs))) => {
                let greatest = *op == Builtin::Max;
                let init = if greatest { f64::NEG_INFINITY } else { f64::INFINITY };
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut best = vec![(init, false); domain];
                    for i in r {
                        let f = xs[i];
                        if !f.is_nan() {
                            let slot = &mut best[keys.id_at(i)];
                            if !slot.1 || (if greatest { f > slot.0 } else { f < slot.0 }) {
                                *slot = (f, true);
                            }
                        }
                    }
                    best
                });
                let mut iter = parts.into_iter();
                let mut best = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in best.iter_mut().zip(p) {
                        if src.1 && (!dst.1 || (if greatest { src.0 > dst.0 } else { src.0 < dst.0 })) {
                            *dst = src;
                        }
                    }
                }
                let lut: Vec<f64> = best.into_iter().map(|(v, _)| ops::num::canonical(v)).collect();
                Some(Value::Vector(Column::Floats(broadcast(&keys, &lut, threads).into())))
            }
            (Builtin::Min | Builtin::Max, Value::Vector(Column::Longs(xs))) => {
                let greatest = *op == Builtin::Max;
                let init = if greatest { i64::MIN + 1 } else { i64::MAX };
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut best = vec![init; domain];
                    for i in r {
                        let v = xs[i];
                        if v != i64::MIN {
                            let slot = &mut best[keys.id_at(i)];
                            if if greatest { v > *slot } else { v < *slot } {
                                *slot = v;
                            }
                        }
                    }
                    best
                });
                let mut iter = parts.into_iter();
                let mut best = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in best.iter_mut().zip(p) {
                        if if greatest { src > *dst } else { src < *dst } {
                            *dst = src;
                        }
                    }
                }
                Some(Value::Vector(Column::Longs(broadcast(&keys, &best, threads).into())))
            }
            (Builtin::Count, _) => {
                let parts = crate::pool::map_chunks(n, 128, 65_536, threads, |r| {
                    let mut counts = vec![0i64; domain];
                    for i in r {
                        counts[keys.id_at(i)] += 1;
                    }
                    counts
                });
                let mut iter = parts.into_iter();
                let mut counts = iter.next().unwrap();
                for p in iter {
                    for (dst, src) in counts.iter_mut().zip(p) {
                        *dst += src;
                    }
                }
                Some(Value::Vector(Column::Longs(broadcast(&keys, &counts, threads).into())))
            }
            _ => None,
        }
    }
}

/// Build the sorted key side of a grouped query result (`s#`).
/// Single non-empty key columns carry `` `s# ``; multi-column non-empty keys
/// carry `` `p# `` on the first column (matching q's sorted key tables).
pub(super) fn build_sorted_key_side(
    by_cols: &[(String, Column)],
    rep_rows: &[usize],
    as_dict: bool,
) -> Result<Value, QError> {
    let cols = by_cols.iter().map(|(n, c)| (n.clone(), c.select_rows(rep_rows))).collect();
    sorted_key_side(cols, as_dict)
}

pub(super) fn sorted_key_side(mut cols: Vec<(String, Column)>, as_dict: bool) -> Result<Value, QError> {
    if !as_dict && cols.len() == 1 {
        return Ok(Value::column(cols[0].1.with_attr(Attr::Sorted)));
    }
    let ncols = cols.len();
    if let Some((_, first)) = cols.first_mut() && !first.is_empty() {
        let attr = if ncols == 1 { Attr::Sorted } else { Attr::Parted };
        if first.has(attr) {
            *first = first.with_attr(attr);
        }
    }
    Ok(Value::Table(Arc::new(Table::with_any_names(cols).map_err(table_error)?.with_attr(Attr::Sorted))))
}
