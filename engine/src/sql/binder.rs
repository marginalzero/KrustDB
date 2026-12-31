//! Binder: resolves identifiers, joins, USING merges, derived tables, CTEs,
//! set operations, scalar/exists/IN/quantified/correlated subqueries, exact
//! decimal/numeric/common types, aggregates, GROUP BY, HAVING, ORDER BY,
//! pagination, and `$1..$n` parameter inference.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::Database;

use super::{
    SqlSession,
    ast::{
        BinaryOp, Expr, FrameBound, FrameExclude, FrameUnits, FromItem, GroupByItem, JoinCondition,
        JoinKind, LimitClause, OrderByItem, Quantifier, Query, SelectItem, SelectStmt, SetExpr,
        SetOpKind, Statement, TruthTest, UnaryOp, ValuesStmt, WindowDef, WindowRef, WindowSpec,
    },
    decimal,
    error::{Span, SqlError, SqlErrorCode, SqlErrorPhase},
    scalar,
    types::{ScalarType, SqlField, SqlType, SqlValue, TableSnapshot},
};

/// All base-table snapshots pinned once per statement execution.
pub type StatementSnapshots = HashMap<String, TableSnapshot>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggKind {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
    VarSamp,
    VarPop,
    StddevSamp,
    StddevPop,
    RegrSlope,
    RegrIntercept,
    StringAgg,
    PercentileDisc,
    HypotheticalRank,
}

#[derive(Clone, Debug)]
pub struct BoundAggregate {
    pub kind: AggKind,
    pub distinct: bool,
    pub arg: Option<BoundExpr>,
    pub extra_arg: Option<BoundExpr>,
    pub arg_type: SqlType,
    pub order_by: Vec<BoundOrderBy>,
    pub within_group: Vec<BoundOrderBy>,
    pub filter: Option<BoundExpr>,
    pub data_type: SqlType,
}

#[derive(Clone, Debug)]
pub struct BoundOrderBy {
    pub expr: BoundExpr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct BoundLimit {
    pub count: BoundExpr,
    pub with_ties: bool,
}

#[derive(Clone, Debug)]
pub struct BoundRecursiveCte {
    pub base: Box<BoundSetExpr>,
    pub step: Box<BoundSetExpr>,
    pub all: bool,
    pub col_types: Vec<SqlType>,
    pub search_depth_first: Option<bool>,
    pub search_by_ordinals: Vec<usize>,
    pub cycle_ordinals: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct BoundCte {
    pub name: String,
    pub query: Box<BoundQuery>,
    pub recursive: Option<BoundRecursiveCte>,
    pub fields: Vec<SqlField>,
}

#[derive(Clone, Debug)]
pub struct BoundQuery {
    pub with: Vec<BoundCte>,
    pub body: BoundSetExpr,
    pub order_by: Vec<BoundOrderBy>,
    pub offset: Option<BoundExpr>,
    pub limit: Option<BoundLimit>,
    pub fields: Vec<SqlField>,
    pub param_types: Vec<SqlType>,
    pub base_tables: BTreeMap<String, Vec<SqlType>>,
}

#[derive(Clone, Debug)]
pub enum BoundSetExpr {
    Select(Box<BoundSelect>),
    Values(BoundValues),
    SetOp {
        op: SetOpKind,
        all: bool,
        left: Box<BoundSetExpr>,
        right: Box<BoundSetExpr>,
        col_types: Vec<SqlType>,
        fields: Vec<SqlField>,
    },
    Parenthesized(Box<BoundQuery>),
}

impl BoundSetExpr {
    pub fn fields(&self) -> &[SqlField] {
        match self {
            Self::Select(s) => &s.fields,
            Self::Values(v) => &v.fields,
            Self::SetOp { fields, .. } => fields,
            Self::Parenthesized(q) => &q.fields,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BoundValues {
    pub rows: Vec<Vec<BoundExpr>>,
    pub fields: Vec<SqlField>,
    pub col_types: Vec<SqlType>,
}

#[derive(Clone, Debug)]
pub struct BoundMatchRecognize {
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<BoundOrderBy>,
    pub pattern: Vec<String>,
    pub defines: Vec<(String, Expr)>,
    pub measures: Vec<(String, Expr)>,
    pub source_cols: Vec<(String, SqlType)>,
    pub fields: Vec<SqlField>,
}

#[derive(Clone, Debug)]
pub enum BoundFrom {
    BaseTable {
        table_key: String,
        col_count: usize,
        sample: Option<(BoundExpr, Option<BoundExpr>)>,
    },
    CteRef { name: String, col_count: usize },
    Derived { query: Box<BoundQuery>, lateral: bool, col_count: usize },
    TableFunction {
        name: String,
        args: Vec<BoundExpr>,
        with_ordinality: bool,
        col_count: usize,
    },
    MatchRecognize {
        source: Box<BoundFrom>,
        spec: BoundMatchRecognize,
    },
    Join {
        left: Box<BoundFrom>,
        right: Box<BoundFrom>,
        kind: JoinKind,
        left_width: usize,
        right_width: usize,
        condition: BoundJoinCond,
    },
}

#[derive(Clone, Debug)]
pub enum BoundJoinCond {
    None,
    On(BoundExpr),
    /// Pairs of `(left_ordinal, right_ordinal, common_type)` for USING equality + merged slots.
    Using(Vec<(usize, usize, SqlType)>),
}

#[derive(Clone, Debug)]
pub enum BoundWindowKind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile(BoundExpr),
    Lag { in_frame: bool, expr: BoundExpr, offset: Option<BoundExpr>, default: Option<BoundExpr>, ignore_nulls: bool },
    Lead { expr: BoundExpr, offset: Option<BoundExpr>, default: Option<BoundExpr>, ignore_nulls: bool },
    FirstValue(BoundExpr),
    LastValue(BoundExpr),
    NthValue { expr: BoundExpr, n: BoundExpr },
    Aggregate(BoundAggregate),
}

#[derive(Clone, Debug)]
pub enum BoundFrameBound {
    UnboundedPreceding,
    Preceding(BoundExpr),
    CurrentRow,
    Following(BoundExpr),
    UnboundedFollowing,
}

#[derive(Clone, Debug)]
pub struct BoundWindowFrame {
    pub units: FrameUnits,
    pub start: BoundFrameBound,
    pub end: BoundFrameBound,
    pub exclude: FrameExclude,
}

#[derive(Clone, Debug)]
pub struct BoundWindow {
    pub ignore_nulls: bool,
    pub kind: BoundWindowKind,
    pub partition_by: Vec<BoundExpr>,
    pub order_by: Vec<BoundOrderBy>,
    pub frame: BoundWindowFrame,
    pub data_type: SqlType,
}

#[derive(Clone, Debug)]
pub struct BoundSelect {
    pub distinct: bool,
    pub from: Option<BoundFrom>,
    pub projection: Vec<BoundExpr>,
    pub where_clause: Option<BoundExpr>,
    pub group_by: Vec<BoundExpr>,
    pub grouping_sets: Vec<Vec<usize>>,
    pub aggregates: Vec<BoundAggregate>,
    pub windows: Vec<BoundWindow>,
    pub having: Option<BoundExpr>,
    pub qualify: Option<BoundExpr>,
    pub order_by: Vec<BoundOrderBy>,
    pub offset: Option<BoundExpr>,
    pub limit: Option<BoundLimit>,
    pub is_grouped: bool,
    pub fields: Vec<SqlField>,
}

#[derive(Clone, Debug)]
pub enum BoundExpr {
    Literal { value: SqlValue, data_type: SqlType },
    ColumnRef { ordinal: usize, data_type: SqlType },
    OuterRef { depth: usize, ordinal: usize, data_type: SqlType },
    OuterGroupKeyRef { depth: usize, index: usize, data_type: SqlType },
    GroupKeyRef { index: usize, data_type: SqlType },
    AggregateRef { index: usize, data_type: SqlType },
    WindowRef { index: usize, data_type: SqlType },
    ProjectionRef { index: usize, data_type: SqlType },
    Param { index: usize, data_type: SqlType },
    Row { items: Vec<BoundExpr> },
    Unary { op: UnaryOp, expr: Box<BoundExpr>, data_type: SqlType },
    Binary {
        op: BinaryOp,
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
        data_type: SqlType,
        compare_type: Option<SqlType>,
    },
    IsNull { expr: Box<BoundExpr>, negated: bool },
    IsTruth { expr: Box<BoundExpr>, test: TruthTest, negated: bool },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
        compare_type: Option<SqlType>,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
        compare_type: Option<SqlType>,
    },
    InSubquery {
        expr: Box<BoundExpr>,
        query: Box<BoundQuery>,
        negated: bool,
        compare_types: Vec<Option<SqlType>>,
    },
    QuantifiedCompare {
        op: BinaryOp,
        quantifier: Quantifier,
        expr: Box<BoundExpr>,
        query: Box<BoundQuery>,
        compare_type: Option<SqlType>,
    },
    Exists { query: Box<BoundQuery> },
    ScalarSubquery { query: Box<BoundQuery>, data_type: SqlType },
    Like {
        expr: Box<BoundExpr>,
        pattern: Box<BoundExpr>,
        escape: Option<Box<BoundExpr>>,
        negated: bool,
    },
    Cast { expr: Box<BoundExpr>, target: SqlType, time_precision: Option<u8> },
    AtTimeZone { expr: Box<BoundExpr>, zone: Box<BoundExpr>, data_type: SqlType },
    CurrentDate,
    CurrentTimestamp,
    Case {
        operand: Option<Box<BoundExpr>>,
        whens: Vec<(BoundExpr, BoundExpr)>,
        else_expr: Option<Box<BoundExpr>>,
        data_type: SqlType,
        cmp_type: Option<SqlType>,
    },
    Coalesce { args: Vec<BoundExpr>, data_type: SqlType },
    NullIf {
        left: Box<BoundExpr>,
        right: Box<BoundExpr>,
        data_type: SqlType,
        compare_type: Option<SqlType>,
    },
    Extract { field: String, expr: Box<BoundExpr> },
    ArrayLiteral { items: Vec<BoundExpr>, elem_type: ScalarType },
    Subscript { expr: Box<BoundExpr>, index: Box<BoundExpr>, data_type: SqlType },
    IsJson { expr: Box<BoundExpr>, negated: bool },
    JsonValue { doc: Box<BoundExpr>, path: Box<BoundExpr>, returning: SqlType },
    Overlaps { left: Box<BoundExpr>, right: Box<BoundExpr> },
    FunctionCall { name: String, args: Vec<BoundExpr>, data_type: SqlType },
}

impl PartialEq for BoundExpr {
    fn eq(&self, other: &Self) -> bool {
        use BoundExpr::*;
        match (self, other) {
            (Literal { value: a, data_type: ta }, Literal { value: b, data_type: tb }) => a == b && ta == tb,
            (ColumnRef { ordinal: a, .. }, ColumnRef { ordinal: b, .. }) => a == b,
            (OuterRef { depth: da, ordinal: oa, .. }, OuterRef { depth: db, ordinal: ob, .. }) => da == db && oa == ob,
            (OuterGroupKeyRef { depth: da, index: ia, .. }, OuterGroupKeyRef { depth: db, index: ib, .. }) => da == db && ia == ib,
            (GroupKeyRef { index: a, .. }, GroupKeyRef { index: b, .. }) => a == b,
            (AggregateRef { index: a, .. }, AggregateRef { index: b, .. }) => a == b,
            (WindowRef { index: a, .. }, WindowRef { index: b, .. }) => a == b,
            (ProjectionRef { index: a, .. }, ProjectionRef { index: b, .. }) => a == b,
            (Param { index: a, .. }, Param { index: b, .. }) => a == b,
            (Row { items: a }, Row { items: b }) => a == b,
            (Unary { op: oa, expr: ea, .. }, Unary { op: ob, expr: eb, .. }) => oa == ob && ea == eb,
            (Binary { op: oa, left: la, right: ra, .. }, Binary { op: ob, left: lb, right: rb, .. }) => {
                oa == ob && la == lb && ra == rb
            }
            (IsNull { expr: a, negated: na }, IsNull { expr: b, negated: nb }) => a == b && na == nb,
            (IsTruth { expr: a, test: ta, negated: na }, IsTruth { expr: b, test: tb, negated: nb }) => {
                a == b && ta == tb && na == nb
            }
            (Between { expr: ea, low: la, high: ha, negated: na, .. }, Between { expr: eb, low: lb, high: hb, negated: nb, .. }) => {
                ea == eb && la == lb && ha == hb && na == nb
            }
            (InList { expr: ea, list: la, negated: na, .. }, InList { expr: eb, list: lb, negated: nb, .. }) => {
                ea == eb && la == lb && na == nb
            }
            (Like { expr: ea, pattern: pa, escape: xa, negated: na }, Like { expr: eb, pattern: pb, escape: xb, negated: nb }) => {
                ea == eb && pa == pb && xa == xb && na == nb
            }
            (Cast { expr: ea, target: ta, time_precision: pa }, Cast { expr: eb, target: tb, time_precision: pb }) => ea == eb && ta == tb && pa == pb,
            (AtTimeZone { expr: ea, zone: za, .. }, AtTimeZone { expr: eb, zone: zb, .. }) => ea == eb && za == zb,
            (CurrentDate, CurrentDate) | (CurrentTimestamp, CurrentTimestamp) => true,
            (Case { operand: oa, whens: wa, else_expr: ea, .. }, Case { operand: ob, whens: wb, else_expr: eb, .. }) => {
                oa == ob && wa == wb && ea == eb
            }
            (Coalesce { args: a, .. }, Coalesce { args: b, .. }) => a == b,
            (NullIf { left: la, right: ra, .. }, NullIf { left: lb, right: rb, .. }) => la == lb && ra == rb,
            (Extract { field: fa, expr: ea }, Extract { field: fb, expr: eb }) => fa == fb && ea == eb,
            (FunctionCall { name: na, args: aa, .. }, FunctionCall { name: nb, args: ab, .. }) => na == nb && aa == ab,
            _ => false,
        }
    }
}

impl BoundExpr {
    pub fn data_type(&self) -> SqlType {
        match self {
            Self::Literal { data_type, .. }
            | Self::ColumnRef { data_type, .. }
            | Self::OuterRef { data_type, .. }
            | Self::OuterGroupKeyRef { data_type, .. }
            | Self::GroupKeyRef { data_type, .. }
            | Self::AggregateRef { data_type, .. }
            | Self::WindowRef { data_type, .. }
            | Self::ProjectionRef { data_type, .. }
            | Self::Param { data_type, .. }
            | Self::Unary { data_type, .. }
            | Self::Binary { data_type, .. }
            | Self::ScalarSubquery { data_type, .. }
            | Self::AtTimeZone { data_type, .. }
            | Self::Case { data_type, .. }
            | Self::Coalesce { data_type, .. }
            | Self::NullIf { data_type, .. }
            | Self::Subscript { data_type, .. }
            | Self::FunctionCall { data_type, .. } => *data_type,
            Self::ArrayLiteral { elem_type, .. } => SqlType::Array(*elem_type),
            Self::JsonValue { returning, .. } => *returning,
            Self::CurrentDate => SqlType::Date,
            Self::CurrentTimestamp => SqlType::TimestampTz,
            Self::Row { .. } => SqlType::Null,
            Self::IsNull { .. }
            | Self::IsTruth { .. }
            | Self::IsJson { .. }
            | Self::Overlaps { .. }
            | Self::Between { .. }
            | Self::InList { .. }
            | Self::InSubquery { .. }
            | Self::QuantifiedCompare { .. }
            | Self::Exists { .. }
            | Self::Like { .. } => SqlType::Boolean,
            Self::Cast { target, .. } => *target,
            Self::Extract { .. } => SqlType::BigInt,
        }
    }
}

/// Bound top-level statement (`SELECT`/`VALUES`/CTEs or `EXPLAIN [ANALYZE]`).
#[derive(Clone, Debug)]
pub enum BoundStatement {
    Query(BoundQuery),
    Explain {
        analyze: bool,
        query: BoundQuery,
        fields: Vec<SqlField>,
    },
}

impl BoundStatement {
    pub fn fields(&self) -> &[SqlField] {
        match self {
            Self::Query(q) => &q.fields,
            Self::Explain { fields, .. } => fields,
        }
    }

    pub fn param_types(&self) -> &[SqlType] {
        match self {
            Self::Query(q) | Self::Explain { query: q, .. } => &q.param_types,
        }
    }

    pub fn base_tables(&self) -> &BTreeMap<String, Vec<SqlType>> {
        match self {
            Self::Query(q) | Self::Explain { query: q, .. } => &q.base_tables,
        }
    }

    pub fn needs_data_scan(&self) -> bool {
        !matches!(self, Self::Explain { analyze: false, .. })
    }
}

/// Prepared read-only SQL statement preserving output schema, parameter types,
/// and expected base-table signatures for drift detection.
#[derive(Clone, Debug)]
pub struct PreparedStatement {
    pub(crate) bound: BoundStatement,
    pub(crate) schemas: BTreeMap<String, super::ColumnSchema>,
}

impl PreparedStatement {
    pub fn fields(&self) -> &[SqlField] {
        self.bound.fields()
    }

    pub fn param_types(&self) -> &[SqlType] {
        self.bound.param_types()
    }
}

/// Column slot inside a `FROM` scope.
#[derive(Clone, Debug)]
struct ScopeCol {
    name: String,
    data_type: SqlType,
    nullable: bool,
    qualifier: Option<String>,
    origin_table: Option<String>,
    origin_column: Option<String>,
    visible_unqualified: bool,
    visible_in_star: bool,
}

#[derive(Clone, Debug, Default)]
struct FromScope {
    cols: Vec<ScopeCol>,
    star_order: Vec<usize>,
    aliases: Vec<String>,
    denied_by_alias: HashMap<String, HashSet<String>>,
}

impl FromScope {
    fn from_fields(alias: String, fields: &[SqlField]) -> Self {
        Self::from_fields_with_denied(alias, fields, HashSet::new())
    }

    fn from_fields_with_denied(alias: String, fields: &[SqlField], denied: HashSet<String>) -> Self {
        let mut cols = Vec::with_capacity(fields.len());
        let mut star_order = Vec::with_capacity(fields.len());
        for (i, f) in fields.iter().enumerate() {
            cols.push(ScopeCol {
                name: f.name.clone(),
                data_type: f.data_type,
                nullable: f.nullable,
                qualifier: Some(alias.clone()),
                origin_table: f.origin_table.clone().or_else(|| Some(alias.clone())),
                origin_column: f.origin_column.clone().or_else(|| Some(f.name.clone())),
                visible_unqualified: true,
                visible_in_star: true,
            });
            star_order.push(i);
        }
        let mut denied_by_alias = HashMap::new();
        if !denied.is_empty() {
            denied_by_alias.insert(alias.clone(), denied);
        }
        Self { cols, star_order, aliases: vec![alias], denied_by_alias }
    }

    fn has_alias(&self, alias: &str) -> bool {
        self.aliases.iter().any(|a| a == alias)
    }

    fn resolve_unqualified(&self, col_name: &str) -> Result<Option<usize>, SqlErrorCode> {
        let matches: Vec<usize> = self
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| c.visible_unqualified && c.name == col_name)
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [] => {
                if self.denied_by_alias.values().any(|s| s.contains(col_name)) {
                    Err(SqlErrorCode::PermissionDenied)
                } else {
                    Ok(None)
                }
            }
            [only] => Ok(Some(*only)),
            _ => Err(SqlErrorCode::AmbiguousColumn),
        }
    }

    fn resolve_qualified(&self, qual: &str, col_name: &str) -> Result<Option<usize>, SqlErrorCode> {
        if !self.has_alias(qual) {
            return Ok(None);
        }
        let matches: Vec<usize> = self
            .cols
            .iter()
            .enumerate()
            .filter(|(_, c)| c.qualifier.as_deref() == Some(qual) && c.name == col_name)
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [] => {
                if self.denied_by_alias.get(qual).is_some_and(|s| s.contains(col_name)) {
                    Err(SqlErrorCode::PermissionDenied)
                } else {
                    Err(SqlErrorCode::UndefinedColumn)
                }
            }
            [only] => Ok(Some(*only)),
            _ => Err(SqlErrorCode::AmbiguousColumn),
        }
    }
}

#[derive(Clone, Debug)]
struct CteBinding {
    name: String,
    fields: Vec<SqlField>,
}

/// Shared state across a single top-level statement bind (params, snapshots, schemas).
struct BindState<'a> {
    db: &'a Database,
    session: &'a SqlSession,
    source_sql: &'a str,
    params: BTreeMap<u32, (Option<SqlType>, Span)>,
    snapshots: StatementSnapshots,
    base_tables: BTreeMap<String, Vec<SqlType>>,
    schema_only: bool,
}

impl<'a> BindState<'a> {
    fn err(&self, code: SqlErrorCode, msg: impl Into<String>, span: Span) -> SqlError {
        SqlError::new(code, SqlErrorPhase::Bind, msg).at(span, self.source_sql)
    }

    fn record_param(&mut self, index: u32, span: Span, expected: Option<SqlType>) -> Result<(), SqlError> {
        if index == 0 {
            return Err(self.err(
                SqlErrorCode::UndefinedParameter,
                "parameter index must be >= 1",
                span,
            ));
        }
        let prev_ty = self.params.entry(index).or_insert((None, span)).0;
        if let Some(ty) = expected {
            let next_ty = match prev_ty {
                None => ty,
                Some(prev) => prev.common_type(ty).ok_or_else(|| {
                    self.err(
                        SqlErrorCode::DatatypeMismatch,
                        format!("parameter ${index} used with incompatible types {prev} and {ty}"),
                        span,
                    )
                })?,
            };
            self.params.get_mut(&index).unwrap().0 = Some(next_ty);
        }
        Ok(())
    }

    fn finalize_params(&self) -> Result<Vec<SqlType>, SqlError> {
        let count = self.params.len();
        let mut out = Vec::with_capacity(count);
        for expected_idx in 1..=(count as u32) {
            let Some((ty_opt, span)) = self.params.get(&expected_idx) else {
                return Err(SqlError::new(
                    SqlErrorCode::UndefinedParameter,
                    SqlErrorPhase::Bind,
                    format!("missing parameter ${expected_idx} in dense parameter sequence"),
                ));
            };
            let Some(ty) = ty_opt else {
                return Err(self.err(
                    SqlErrorCode::IndeterminateDatatype,
                    format!("could not determine data type of parameter ${expected_idx}"),
                    *span,
                ));
            };
            out.push(*ty);
        }
        Ok(out)
    }

    fn load_base_table(&mut self, key: &str, span: Span) -> Result<Vec<SqlField>, SqlError> {
        if !self.snapshots.contains_key(key) {
            let snap_opt = if self.schema_only {
                self.session.snapshot_table_schema_only(self.db, key)?
            } else {
                self.session.snapshot_table(self.db, key)?
            };
            let Some(snap) = snap_opt else {
                return Err(self.err(
                    SqlErrorCode::UndefinedTable,
                    format!("relation '{key}' does not exist"),
                    span,
                ));
            };
            let schema = snap.schema().map_err(|e| e.at(span, self.source_sql))?;
            let types: Vec<SqlType> = schema.iter().map(|(_, ty, _)| *ty).collect();
            self.base_tables.insert(key.to_owned(), types);
            self.snapshots.insert(key.to_owned(), snap);
        }
        let snap = self.snapshots.get(key).unwrap();
        let schema = snap.schema().map_err(|e| e.at(span, self.source_sql))?;
        Ok(schema
            .into_iter()
            .map(|(name, data_type, nullable)| SqlField {
                name: name.clone(),
                data_type,
                nullable,
                origin_table: Some(key.to_owned()),
                origin_column: Some(name),
            })
            .collect())
    }
}

pub fn bind_statement(
    db: &Database,
    session: &SqlSession,
    source_sql: &str,
    stmt: Statement,
) -> Result<(BoundStatement, StatementSnapshots), SqlError> {
    let schema_only = matches!(stmt, Statement::Explain { analyze: false, .. });
    bind_statement_inner(db, session, source_sql, stmt, schema_only)
}

pub fn bind_statement_schema_only(
    db: &Database,
    session: &SqlSession,
    source_sql: &str,
    stmt: Statement,
) -> Result<(BoundStatement, StatementSnapshots), SqlError> {
    bind_statement_inner(db, session, source_sql, stmt, true)
}

fn bind_statement_inner(
    db: &Database,
    session: &SqlSession,
    source_sql: &str,
    stmt: Statement,
    schema_only: bool,
) -> Result<(BoundStatement, StatementSnapshots), SqlError> {
    let (explain_analyze, query) = match stmt {
        Statement::Query(q) => (None, q),
        Statement::Explain { analyze, query } => (Some(analyze), query),
    };
    let mut state = BindState {
        db,
        session,
        source_sql,
        params: BTreeMap::new(),
        snapshots: HashMap::new(),
        base_tables: BTreeMap::new(),
        schema_only,
    };
    let mut bound = bind_query(&mut state, query, &[], &[], &[])?;
    let param_types = state.finalize_params()?;
    fill_query_params(&mut bound, &param_types);
    for field in &bound.fields {
        if field.data_type == SqlType::Null {
            return Err(SqlError::new(
                SqlErrorCode::IndeterminateDatatype,
                SqlErrorPhase::Bind,
                format!("could not determine data type of output column '{}'", field.name),
            ));
        }
    }
    bound.param_types = param_types;
    bound.base_tables = state.base_tables;
    let bound_stmt = match explain_analyze {
        None => BoundStatement::Query(bound),
        Some(analyze) => BoundStatement::Explain {
            analyze,
            query: bound,
            fields: vec![SqlField::computed("plan", SqlType::Varchar, false)],
        },
    };
    Ok((bound_stmt, state.snapshots))
}

// WITH RECURSIVE also permits ordinary UNION ALL terms. Only iterate
// the right arm when its source tree actually reads the working table.
fn reads_working_table(body: &SetExpr, name: &str) -> bool {
    fn reads(item: &FromItem, name: &str) -> bool {
        match item {
            FromItem::Table(t) => t.parts.len() == 1 && t.parts[0].value == name,
            FromItem::Join { left, right, .. } => reads(left, name) || reads(right, name),
            FromItem::Derived { query, .. } => reads_working_table(&query.body, name),
            FromItem::MatchRecognize { source, .. } => reads(source, name),
            FromItem::TableFunction { .. } => false,
        }
    }
    match body {
        SetExpr::Select(s) => s.from.iter().any(|item| reads(item, name)),
        SetExpr::Values(_) => false,
        SetExpr::SetOp { left, right, .. } => reads_working_table(left, name) || reads_working_table(right, name),
        SetExpr::Parenthesized(query) => reads_working_table(&query.body, name),
    }
}

fn bind_query(
    state: &mut BindState<'_>,
    query: Query,
    outer_scopes: &[FromScope],
    outer_ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<BoundQuery, SqlError> {
    let mut ctes = outer_ctes.to_vec();
    let mut bound_ctes = Vec::with_capacity(query.with.len());
    let mut local_cte_names = HashSet::new();

    for cte in query.with {
        if !local_cte_names.insert(cte.name.value.clone()) {
            return Err(state.err(
                SqlErrorCode::DuplicateAlias,
                format!("duplicate WITH query name '{}'", cte.name.value),
                cte.name.span,
            ));
        }

        let is_rec_union = query.with_recursive
            && matches!(&cte.query.body, SetExpr::SetOp { op: SetOpKind::Union, right, .. }
                if reads_working_table(right, &cte.name.value));

        if is_rec_union {
            let SetExpr::SetOp { all, left, right, span: union_span, .. } = cte.query.body else {
                unreachable!()
            };
            let base_bound = bind_set_expr(state, *left, outer_scopes, &ctes, in_progress_ctes)?;
            let mut fields = base_bound.fields().to_vec();
            if let Some(col_aliases) = cte.col_aliases {
                if col_aliases.len() != fields.len() {
                    return Err(state.err(
                        SqlErrorCode::SyntaxError,
                        format!(
                            "WITH query '{}' has {} columns but {} column aliases specified",
                            cte.name.value,
                            fields.len(),
                            col_aliases.len()
                        ),
                        cte.span,
                    ));
                }
                let mut seen = HashSet::new();
                for (alias, field) in col_aliases.into_iter().zip(fields.iter_mut()) {
                    if !seen.insert(alias.value.clone()) {
                        return Err(state.err(
                            SqlErrorCode::DuplicateAlias,
                            format!("duplicate column alias '{}'", alias.value),
                            alias.span,
                        ));
                    }
                    field.name = alias.value;
                }
            }
            let mut rec_ctes = ctes.clone();
            rec_ctes.push(CteBinding { name: cte.name.value.clone(), fields: fields.clone() });
            let step_bound = bind_set_expr(state, *right, outer_scopes, &rec_ctes, in_progress_ctes)?;
            let step_fields = step_bound.fields();
            if step_fields.len() != fields.len() {
                return Err(state.err(
                    SqlErrorCode::SyntaxError,
                    format!(
                        "recursive query '{}' must have the same number of result columns ({} vs {})",
                        cte.name.value,
                        fields.len(),
                        step_fields.len()
                    ),
                    union_span,
                ));
            }
            let mut col_types = Vec::with_capacity(fields.len());
            for (bf, sf) in fields.iter_mut().zip(step_fields.iter()) {
                let common = bf.data_type.common_type(sf.data_type).ok_or_else(|| {
                    state.err(
                        SqlErrorCode::DatatypeMismatch,
                        format!("recursive CTE column '{}' incompatible types {} and {}", bf.name, bf.data_type, sf.data_type),
                        union_span,
                    )
                })?;
                bf.data_type = common;
                bf.nullable = bf.nullable || sf.nullable;
                col_types.push(common);
            }

            let mut search_depth_first = None;
            let mut search_by_ordinals = Vec::new();
            let mut cycle_ordinals = Vec::new();
            if let Some(search) = cte.search {
                search_depth_first = Some(search.depth_first);
                for col in &search.by_cols {
                    let ord = fields[..col_types.len()].iter().position(|f| f.name == col.value).ok_or_else(|| {
                        state.err(SqlErrorCode::UndefinedColumn, format!("SEARCH column '{}' not found", col.value), col.span)
                    })?;
                    search_by_ordinals.push(ord);
                }
                fields.push(SqlField::computed(search.set_col.value, SqlType::BigInt, false));
            }
            if let Some(cycle) = cte.cycle {
                for col in &cycle.cols {
                    let ord = fields[..col_types.len()].iter().position(|f| f.name == col.value).ok_or_else(|| {
                        state.err(SqlErrorCode::UndefinedColumn, format!("CYCLE column '{}' not found", col.value), col.span)
                    })?;
                    cycle_ordinals.push(ord);
                }
                fields.push(SqlField::computed(cycle.set_col.value, SqlType::Boolean, false));
                fields.push(SqlField::computed(cycle.using_col.value, SqlType::Varchar, false));
            }

            let dummy_query = BoundQuery {
                with: Vec::new(),
                body: BoundSetExpr::Values(BoundValues { rows: Vec::new(), fields: fields.clone(), col_types: col_types.clone() }),
                order_by: Vec::new(),
                offset: None,
                limit: None,
                fields: fields.clone(),
                param_types: Vec::new(),
                base_tables: BTreeMap::new(),
            };
            ctes.push(CteBinding { name: cte.name.value.clone(), fields: fields.clone() });
            bound_ctes.push(BoundCte {
                name: cte.name.value,
                query: Box::new(dummy_query),
                recursive: Some(BoundRecursiveCte {
                    base: Box::new(base_bound),
                    step: Box::new(step_bound),
                    all,
                    col_types,
                    search_depth_first,
                    search_by_ordinals,
                    cycle_ordinals,
                }),
                fields,
            });
            continue;
        }

        let mut next_in_progress = in_progress_ctes.to_vec();
        next_in_progress.push(cte.name.value.clone());

        let bq = bind_query(state, *cte.query, outer_scopes, &ctes, &next_in_progress)?;
        let mut fields = bq.fields.clone();
        if let Some(col_aliases) = cte.col_aliases {
            if col_aliases.len() != fields.len() {
                return Err(state.err(
                    SqlErrorCode::SyntaxError,
                    format!(
                        "WITH query '{}' has {} columns but {} column aliases specified",
                        cte.name.value,
                        fields.len(),
                        col_aliases.len()
                    ),
                    cte.span,
                ));
            }
            let mut seen = HashSet::new();
            for (alias, field) in col_aliases.into_iter().zip(fields.iter_mut()) {
                if !seen.insert(alias.value.clone()) {
                    return Err(state.err(
                        SqlErrorCode::DuplicateAlias,
                        format!("duplicate column alias '{}'", alias.value),
                        alias.span,
                    ));
                }
                field.name = alias.value;
            }
        }
        ctes.push(CteBinding { name: cte.name.value.clone(), fields: fields.clone() });
        bound_ctes.push(BoundCte { name: cte.name.value, query: Box::new(bq), recursive: None, fields });
    }

    // If body is a direct SelectStmt, bind ORDER BY / OFFSET / LIMIT with full select scope.
    if let SetExpr::Select(select) = query.body {
        let bound_select = bind_select(
            state,
            *select,
            query.order_by,
            query.offset,
            query.limit,
            outer_scopes,
            &ctes,
            in_progress_ctes,
        )?;
        let fields = bound_select.fields.clone();
        return Ok(BoundQuery {
            with: bound_ctes,
            body: BoundSetExpr::Select(Box::new(bound_select)),
            order_by: Vec::new(),
            offset: None,
            limit: None,
            fields,
            param_types: Vec::new(),
            base_tables: BTreeMap::new(),
        });
    }

    let body = bind_set_expr(state, query.body, outer_scopes, &ctes, in_progress_ctes)?;
    let fields = body.fields().to_vec();

    // Bind outer ORDER BY against body's output columns (labels + 1-based ordinals only).
    let mut order_by = Vec::with_capacity(query.order_by.len());
    for item in query.order_by {
        let be = bind_set_order_expr(state, item.expr, &fields, item.span)?;
        order_by.push(BoundOrderBy { expr: be, desc: item.desc, nulls_first: item.nulls_first });
    }

    let mut expr_binder = ExprBinder {
        state,
        local_scope: None,
        outer_scopes,
        ctes: &ctes,
        in_progress_ctes,
        aggregates: Vec::new(),
        windows: Vec::new(),
        named_windows: &[],
        allow_aggregates: false,
        allow_windows: false,
        in_aggregate_arg: false,
    };
    let offset = match query.offset {
        Some(e) => Some(expr_binder.bind_expr(e, Some(SqlType::BigInt))?),
        None => None,
    };
    let limit = match query.limit {
        Some(lim) => {
            if lim.with_ties && order_by.is_empty() {
                return Err(expr_binder.state.err(
                    SqlErrorCode::SyntaxError,
                    "FETCH ... WITH TIES requires an ORDER BY clause",
                    lim.span,
                ));
            }
            Some(BoundLimit {
                count: expr_binder.bind_expr(lim.count, Some(SqlType::BigInt))?,
                with_ties: lim.with_ties,
            })
        }
        None => None,
    };

    Ok(BoundQuery {
        with: bound_ctes,
        body,
        order_by,
        offset,
        limit,
        fields,
        param_types: Vec::new(),
        base_tables: BTreeMap::new(),
    })
}

fn bind_set_order_expr(
    state: &BindState<'_>,
    expr: Expr,
    fields: &[SqlField],
    span: Span,
) -> Result<BoundExpr, SqlError> {
    if let Expr::IntLiteral { raw, negative: false, span } = &expr {
        let ord: usize = raw.parse().map_err(|_| {
            state.err(SqlErrorCode::InvalidParameterValue, "invalid ORDER BY ordinal", *span)
        })?;
        if ord == 0 || ord > fields.len() {
            return Err(state.err(
                SqlErrorCode::InvalidParameterValue,
                format!("ORDER BY position {ord} is not in select list"),
                *span,
            ));
        }
        return Ok(BoundExpr::ProjectionRef { index: ord - 1, data_type: fields[ord - 1].data_type });
    }
    if let Expr::Column { parts, span } = &expr
        && parts.len() == 1
    {
        let name = &parts[0].value;
        let matches: Vec<usize> = fields
            .iter()
            .enumerate()
            .filter(|(_, f)| &f.name == name)
            .map(|(i, _)| i)
            .collect();
        return match matches.as_slice() {
            [idx] => Ok(BoundExpr::ProjectionRef { index: *idx, data_type: fields[*idx].data_type }),
            [] => Err(state.err(
                SqlErrorCode::UndefinedColumn,
                format!("column '{name}' does not exist in set operation output"),
                *span,
            )),
            _ => Err(state.err(
                SqlErrorCode::AmbiguousColumn,
                format!("ORDER BY '{name}' is ambiguous"),
                *span,
            )),
        };
    }
    Err(state.err(
        SqlErrorCode::UndefinedColumn,
        "ORDER BY on set operation must reference an output column name or ordinal",
        span,
    ))
}

fn bind_set_expr(
    state: &mut BindState<'_>,
    expr: SetExpr,
    outer_scopes: &[FromScope],
    ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<BoundSetExpr, SqlError> {
    match expr {
        SetExpr::Select(s) => Ok(BoundSetExpr::Select(Box::new(bind_select(
            state,
            *s,
            Vec::new(),
            None,
            None,
            outer_scopes,
            ctes,
            in_progress_ctes,
        )?))),
        SetExpr::Values(v) => Ok(BoundSetExpr::Values(bind_values(
            state,
            v,
            outer_scopes,
            ctes,
            in_progress_ctes,
        )?)),
        SetExpr::Parenthesized(q) => Ok(BoundSetExpr::Parenthesized(Box::new(bind_query(
            state,
            *q,
            outer_scopes,
            ctes,
            in_progress_ctes,
        )?))),
        SetExpr::SetOp { op, all, left, right, span } => {
            let bl = bind_set_expr(state, *left, outer_scopes, ctes, in_progress_ctes)?;
            let br = bind_set_expr(state, *right, outer_scopes, ctes, in_progress_ctes)?;
            let lf = bl.fields();
            let rf = br.fields();
            if lf.len() != rf.len() {
                return Err(state.err(
                    SqlErrorCode::SyntaxError,
                    format!("each set query must have the same number of columns ({} vs {})", lf.len(), rf.len()),
                    span,
                ));
            }
            let mut col_types = Vec::with_capacity(lf.len());
            let mut fields = Vec::with_capacity(lf.len());
            for (i, (a, b)) in lf.iter().zip(rf.iter()).enumerate() {
                let common = a.data_type.common_type(b.data_type).ok_or_else(|| {
                    state.err(
                        SqlErrorCode::DatatypeMismatch,
                        format!(
                            "set operation column {} has incompatible types {} and {}",
                            i + 1,
                            a.data_type,
                            b.data_type
                        ),
                        span,
                    )
                })?;
                col_types.push(common);
                fields.push(SqlField {
                    name: a.name.clone(),
                    data_type: common,
                    nullable: a.nullable || b.nullable,
                    origin_table: None,
                    origin_column: None,
                });
            }
            Ok(BoundSetExpr::SetOp {
                op,
                all,
                left: Box::new(bl),
                right: Box::new(br),
                col_types,
                fields,
            })
        }
    }
}

fn bind_values(
    state: &mut BindState<'_>,
    stmt: ValuesStmt,
    outer_scopes: &[FromScope],
    ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<BoundValues, SqlError> {
    let width = stmt.rows[0].len();
    let mut binder = ExprBinder {
        state,
        local_scope: None,
        outer_scopes,
        ctes,
        in_progress_ctes,
        aggregates: Vec::new(),
        windows: Vec::new(),
        named_windows: &[],
        allow_aggregates: false,
        allow_windows: false,
        in_aggregate_arg: false,
    };
    let mut bound_rows = Vec::with_capacity(stmt.rows.len());
    let mut col_types: Vec<Option<SqlType>> = vec![None; width];
    let mut col_nullable = vec![false; width];

    for row in stmt.rows {
        if row.len() != width {
            return Err(binder.state.err(
                SqlErrorCode::SyntaxError,
                format!("VALUES rows must all have length {width}, got {}", row.len()),
                stmt.span,
            ));
        }
        let mut brow = Vec::with_capacity(width);
        for (i, expr) in row.into_iter().enumerate() {
            let espan = expr.span();
            let be = binder.bind_expr(expr, None)?;
            let ty = be.data_type();
            // A typed expression can still evaluate to NULL, including
            // CAST(NULL AS ...), NULLIF and later parameter bindings.
            col_nullable[i] |= match &be {
                BoundExpr::Literal { value, .. } => value.is_null(),
                BoundExpr::IsNull { .. } | BoundExpr::IsTruth { .. } | BoundExpr::Exists { .. } => false,
                _ => true,
            };
            if ty != SqlType::Null {
                col_types[i] = match col_types[i] {
                    None => Some(ty),
                    Some(prev) => Some(prev.common_type(ty).ok_or_else(|| {
                        binder.state.err(
                            SqlErrorCode::DatatypeMismatch,
                            format!("VALUES column {} has incompatible types {prev} and {ty}", i + 1),
                            espan,
                        )
                    })?),
                };
            }
            brow.push(be);
        }
        bound_rows.push(brow);
    }

    let resolved_types: Vec<SqlType> = col_types.into_iter().map(|t| t.unwrap_or(SqlType::Null)).collect();
    let fields = resolved_types
        .iter()
        .enumerate()
        .map(|(i, ty)| SqlField::computed(format!("expr_{}", i + 1), *ty, col_nullable[i]))
        .collect();
    Ok(BoundValues { rows: bound_rows, fields, col_types: resolved_types })
}

fn bind_from_list(
    state: &mut BindState<'_>,
    items: Vec<FromItem>,
    ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<(Option<BoundFrom>, FromScope), SqlError> {
    if items.is_empty() {
        return Ok((None, FromScope::default()));
    }
    let mut iter = items.into_iter();
    let (mut cur_from, mut cur_scope) = bind_from_item(state, iter.next().unwrap(), &[], ctes, in_progress_ctes)?;
    for next in iter {
        let span = next.span();
        let is_lateral = matches!(&next, FromItem::Derived { lateral: true, .. });
        let lateral_outer = if is_lateral { std::slice::from_ref(&cur_scope) } else { &[] };
        let (r_from, r_scope) = bind_from_item(state, next, lateral_outer, ctes, in_progress_ctes)?;
        let lw = cur_scope.cols.len();
        let rw = r_scope.cols.len();
        cur_scope = merge_scopes(state, cur_scope, r_scope, JoinKind::Cross, &[], span)?;
        cur_from = BoundFrom::Join {
            left: Box::new(cur_from),
            right: Box::new(r_from),
            kind: JoinKind::Cross,
            left_width: lw,
            right_width: rw,
            condition: BoundJoinCond::None,
        };
    }
    Ok((Some(cur_from), cur_scope))
}

fn bind_from_item(
    state: &mut BindState<'_>,
    item: FromItem,
    lateral_scopes: &[FromScope],
    ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<(BoundFrom, FromScope), SqlError> {
    match item {
        FromItem::Table(tref) => {
            let last_span = tref.parts.last().unwrap().span;
            let bound_sample = match tref.sample {
                Some(ts) => {
                    let mut eb = ExprBinder {
                        state,
                        local_scope: None,
                        outer_scopes: &[],
                        ctes,
                        in_progress_ctes,
                        aggregates: Vec::new(),
                        windows: Vec::new(),
                        named_windows: &[],
                        allow_aggregates: false,
                        allow_windows: false,
                        in_aggregate_arg: false,
                    };
                    let pct = eb.bind_expr(*ts.percent, None)?;
                    let rep = match ts.repeatable {
                        Some(r) => Some(eb.bind_expr(*r, Some(SqlType::BigInt))?),
                        None => None,
                    };
                    Some((pct, rep))
                }
                None => None,
            };
            let (bound_from, mut fields) = if tref.parts.len() == 1 {
                let raw_name = &tref.parts[0].value;
                // Check CTE shadowing first (only for unqualified table references).
                if let Some(cte) = ctes.iter().rev().find(|c| &c.name == raw_name) {
                    (
                        BoundFrom::CteRef { name: cte.name.clone(), col_count: cte.fields.len() },
                        cte.fields.clone(),
                    )
                } else if in_progress_ctes.iter().any(|n| n == raw_name) {
                    return Err(state.err(
                        SqlErrorCode::UndefinedTable,
                        format!("circular reference to CTE '{raw_name}' without RECURSIVE"),
                        last_span,
                    ));
                } else {
                    let key = state.session.qualify_table_key(raw_name);
                    let f = state.load_base_table(&key, last_span)?;
                    (BoundFrom::BaseTable { table_key: key, col_count: f.len(), sample: bound_sample }, f)
                }
            } else {
                let key = match tref.parts.as_slice() {
                    [schema, table] => format!("{}.{}", schema.value, table.value),
                    [cat, schema, table] => format!("{}.{}.{}", cat.value, schema.value, table.value),
                    _ => unreachable!(),
                };
                let f = state.load_base_table(&key, last_span)?;
                (BoundFrom::BaseTable { table_key: key, col_count: f.len(), sample: bound_sample }, f)
            };

            if let Some(col_aliases) = tref.col_aliases {
                apply_column_aliases(state, &mut fields, col_aliases, tref.span)?;
            }
            let exposed = tref
                .alias
                .map_or_else(|| tref.parts.last().unwrap().value.clone(), |a| a.value);
            let denied = match &bound_from {
                BoundFrom::BaseTable { table_key, .. } => {
                    state.session.denied_columns(state.db, table_key)?
                }
                _ => HashSet::new(),
            };
            let scope = FromScope::from_fields_with_denied(exposed, &fields, denied);
            Ok((bound_from, scope))
        }
        FromItem::Derived { query, lateral, alias, col_aliases, span } => {
            let outer = if lateral { lateral_scopes } else { &[] };
            let bq = bind_query(state, *query, outer, ctes, in_progress_ctes)?;
            let mut fields = bq.fields.clone();
            if let Some(ca) = col_aliases {
                apply_column_aliases(state, &mut fields, ca, span)?;
            }
            let exposed = alias.map_or_else(|| "__derived".to_owned(), |a| a.value);
            let col_count = fields.len();
            let scope = FromScope::from_fields(exposed, &fields);
            Ok((BoundFrom::Derived { query: Box::new(bq), lateral, col_count }, scope))
        }
        FromItem::TableFunction { name, args, with_ordinality, alias, col_aliases, span } => {
            let mut bargs = Vec::with_capacity(args.len());
            {
                let mut eb = ExprBinder {
                    state,
                    local_scope: None,
                    outer_scopes: lateral_scopes,
                    ctes,
                    in_progress_ctes,
                    aggregates: Vec::new(),
                    windows: Vec::new(),
                    named_windows: &[],
                    allow_aggregates: false,
                    allow_windows: false,
                    in_aggregate_arg: false,
                };
                for a in args {
                    bargs.push(eb.bind_expr(a, None)?);
                }
            }
            let mut fields = match name.as_str() {
                "generate_series" => {
                    if !(2..=3).contains(&bargs.len()) {
                        return Err(state.err(SqlErrorCode::UndefinedFunction, "generate_series expects 2 or 3 arguments", span));
                    }
                    vec![SqlField::computed("generate_series", SqlType::BigInt, false)]
                }
                "unnest" => {
                    if bargs.len() != 1 {
                        return Err(state.err(SqlErrorCode::UndefinedFunction, "UNNEST expects 1 argument", span));
                    }
                    let elem_ty = match bargs[0].data_type() {
                        SqlType::Array(elem) => elem.to_sql_type(),
                        other => return Err(state.err(SqlErrorCode::DatatypeMismatch, format!("UNNEST expects ARRAY, got {other}"), span)),
                    };
                    vec![SqlField::computed("unnest", elem_ty, true)]
                }
                _ => return Err(state.err(SqlErrorCode::FeatureNotSupported, format!("table function '{name}' is not supported"), span)),
            };
            if with_ordinality {
                fields.push(SqlField::computed("ordinality", SqlType::BigInt, false));
            }
            if let Some(ca) = col_aliases {
                apply_column_aliases(state, &mut fields, ca, span)?;
            }
            let exposed = alias.map_or_else(|| name.clone(), |a| a.value);
            let col_count = fields.len();
            let scope = FromScope::from_fields(exposed, &fields);
            Ok((BoundFrom::TableFunction { name, args: bargs, with_ordinality, col_count }, scope))
        }
        FromItem::MatchRecognize { source, spec, alias, span: _ } => {
            let (src_from, src_scope) = bind_from_item(state, *source, lateral_scopes, ctes, in_progress_ctes)?;
            let source_cols: Vec<(String, SqlType)> = src_scope.cols.iter().map(|c| (c.name.clone(), c.data_type)).collect();
            let mut eb = ExprBinder {
                state,
                local_scope: Some(&src_scope),
                outer_scopes: &[],
                ctes,
                in_progress_ctes,
                aggregates: Vec::new(),
                windows: Vec::new(),
                named_windows: &[],
                allow_aggregates: false,
                allow_windows: false,
                in_aggregate_arg: false,
            };
            let mut partition_by = Vec::new();
            for p in spec.partition_by {
                partition_by.push(eb.bind_expr(p, None)?);
            }
            let mut order_by = Vec::new();
            for o in spec.order_by {
                let be = eb.bind_expr(o.expr, None)?;
                order_by.push(BoundOrderBy { expr: be, desc: o.desc, nulls_first: o.nulls_first });
            }
            let mut fields = Vec::with_capacity(spec.measures.len());
            let mut measures = Vec::with_capacity(spec.measures.len());
            for m in spec.measures {
                // Infer measure type from referenced source column (e.g., FIRST(a.t) -> type of `t`).
                let ty = infer_mr_measure_type(&m.expr, &source_cols).unwrap_or(SqlType::BigInt);
                fields.push(SqlField::computed(m.alias.value.clone(), ty, true));
                measures.push((m.alias.value, m.expr));
            }
            let pattern: Vec<String> = spec.pattern.into_iter().map(|id| id.value).collect();
            let defines: Vec<(String, Expr)> = spec.defines.into_iter().map(|(id, e)| (id.value, e)).collect();
            let exposed = alias.map_or_else(|| "__mr".to_owned(), |a| a.value);
            let scope = FromScope::from_fields(exposed, &fields);
            Ok((
                BoundFrom::MatchRecognize {
                    source: Box::new(src_from),
                    spec: BoundMatchRecognize { partition_by, order_by, pattern, defines, measures, source_cols, fields },
                },
                scope,
            ))
        }
        FromItem::Join { left, right, kind, condition, span } => {
            let (l_from, l_scope) = bind_from_item(state, *left, lateral_scopes, ctes, in_progress_ctes)?;
            let is_lateral = matches!(&*right, FromItem::Derived { lateral: true, .. });
            let right_outer = if is_lateral { std::slice::from_ref(&l_scope) } else { lateral_scopes };
            let (r_from, r_scope) = bind_from_item(state, *right, right_outer, ctes, in_progress_ctes)?;
            let lw = l_scope.cols.len();
            let rw = r_scope.cols.len();

            match condition {
                JoinCondition::None => {
                    let scope = merge_scopes(state, l_scope, r_scope, kind, &[], span)?;
                    Ok((
                        BoundFrom::Join {
                            left: Box::new(l_from),
                            right: Box::new(r_from),
                            kind,
                            left_width: lw,
                            right_width: rw,
                            condition: BoundJoinCond::None,
                        },
                        scope,
                    ))
                }
                JoinCondition::Natural => {
                    let mut pairs = Vec::new();
                    let mut seen = HashSet::new();
                    for (l_ord, lc) in l_scope.cols.iter().enumerate() {
                        if !lc.visible_unqualified || !seen.insert(lc.name.clone()) {
                            continue;
                        }
                        if let Ok(Some(r_ord)) = r_scope.resolve_unqualified(&lc.name) {
                            let common = lc.data_type.common_type(r_scope.cols[r_ord].data_type).ok_or_else(|| {
                                state.err(
                                    SqlErrorCode::DatatypeMismatch,
                                    format!("NATURAL JOIN column '{}' incompatible types", lc.name),
                                    span,
                                )
                            })?;
                            pairs.push((l_ord, r_ord, common));
                        }
                    }
                    let cond = if pairs.is_empty() { BoundJoinCond::None } else { BoundJoinCond::Using(pairs.clone()) };
                    let scope = merge_scopes(state, l_scope, r_scope, kind, &pairs, span)?;
                    Ok((
                        BoundFrom::Join {
                            left: Box::new(l_from),
                            right: Box::new(r_from),
                            kind,
                            left_width: lw,
                            right_width: rw,
                            condition: cond,
                        },
                        scope,
                    ))
                }
                JoinCondition::On(expr) => {
                    let on_span = expr.span();
                    let scope = merge_scopes(state, l_scope, r_scope, kind, &[], span)?;
                    let mut binder = ExprBinder {
                        state,
                        local_scope: Some(&scope),
                        outer_scopes: &[],
                        ctes,
                        in_progress_ctes,
                        aggregates: Vec::new(),
                        windows: Vec::new(),
                        named_windows: &[],
                        allow_aggregates: false,
                        allow_windows: false,
                        in_aggregate_arg: false,
                    };
                    let cond = binder.bind_expr(*expr, Some(SqlType::Boolean))?;
                    let cty = cond.data_type();
                    if cty != SqlType::Boolean && cty != SqlType::Null {
                        return Err(binder.state.err(
                            SqlErrorCode::DatatypeMismatch,
                            format!("JOIN ON predicate must be BOOLEAN, not {cty}"),
                            on_span,
                        ));
                    }
                    Ok((
                        BoundFrom::Join {
                            left: Box::new(l_from),
                            right: Box::new(r_from),
                            kind,
                            left_width: lw,
                            right_width: rw,
                            condition: BoundJoinCond::On(cond),
                        },
                        scope,
                    ))
                }
                JoinCondition::Using(idents) => {
                    let mut seen_names = HashSet::new();
                    let mut pairs = Vec::with_capacity(idents.len());
                    for id in idents {
                        if !seen_names.insert(id.value.clone()) {
                            return Err(state.err(
                                SqlErrorCode::DuplicateAlias,
                                format!("column '{}' appears more than once in USING", id.value),
                                id.span,
                            ));
                        }
                        let l_ord = match l_scope.resolve_unqualified(&id.value) {
                            Ok(Some(o)) => o,
                            Ok(None) => {
                                return Err(state.err(
                                    SqlErrorCode::UndefinedColumn,
                                    format!("column '{}' specified in USING does not exist on left side", id.value),
                                    id.span,
                                ));
                            }
                            Err(code) => {
                                return Err(state.err(
                                    code,
                                    format!("column '{}' specified in USING is ambiguous on left side", id.value),
                                    id.span,
                                ));
                            }
                        };
                        let r_ord = match r_scope.resolve_unqualified(&id.value) {
                            Ok(Some(o)) => o,
                            Ok(None) => {
                                return Err(state.err(
                                    SqlErrorCode::UndefinedColumn,
                                    format!("column '{}' specified in USING does not exist on right side", id.value),
                                    id.span,
                                ));
                            }
                            Err(code) => {
                                return Err(state.err(
                                    code,
                                    format!("column '{}' specified in USING is ambiguous on right side", id.value),
                                    id.span,
                                ));
                            }
                        };
                        let lt = l_scope.cols[l_ord].data_type;
                        let rt = r_scope.cols[r_ord].data_type;
                        let common = lt.common_type(rt).ok_or_else(|| {
                            state.err(
                                SqlErrorCode::DatatypeMismatch,
                                format!("USING column '{}' has incompatible types {lt} and {rt}", id.value),
                                id.span,
                            )
                        })?;
                        pairs.push((l_ord, r_ord, common));
                    }
                    let scope = merge_scopes(state, l_scope, r_scope, kind, &pairs, span)?;
                    Ok((
                        BoundFrom::Join {
                            left: Box::new(l_from),
                            right: Box::new(r_from),
                            kind,
                            left_width: lw,
                            right_width: rw,
                            condition: BoundJoinCond::Using(pairs),
                        },
                        scope,
                    ))
                }
            }
        }
    }
}

fn merge_scopes(
    state: &BindState<'_>,
    left: FromScope,
    right: FromScope,
    kind: JoinKind,
    using_pairs: &[(usize, usize, SqlType)],
    span: Span,
) -> Result<FromScope, SqlError> {
    for a in &right.aliases {
        if a != "__derived" && left.aliases.contains(a) {
            return Err(state.err(
                SqlErrorCode::DuplicateAlias,
                format!("table name '{a}' specified more than once"),
                span,
            ));
        }
    }
    let lw = left.cols.len();
    let left_nullable = matches!(kind, JoinKind::Right | JoinKind::Full);
    let right_nullable = matches!(kind, JoinKind::Left | JoinKind::Full);

    let using_left: HashSet<usize> = using_pairs.iter().map(|(l, _, _)| *l).collect();
    let using_right: HashSet<usize> = using_pairs.iter().map(|(_, r, _)| *r).collect();

    let mut cols = Vec::with_capacity(lw + right.cols.len() + using_pairs.len());
    for (i, mut c) in left.cols.into_iter().enumerate() {
        if left_nullable { c.nullable = true; }
        if using_left.contains(&i) {
            c.visible_unqualified = false;
            c.visible_in_star = false;
        }
        cols.push(c);
    }
    for (i, mut c) in right.cols.into_iter().enumerate() {
        if right_nullable { c.nullable = true; }
        if using_right.contains(&i) {
            c.visible_unqualified = false;
            c.visible_in_star = false;
        }
        cols.push(c);
    }

    let mut star_order = Vec::with_capacity(cols.len() + using_pairs.len());
    for &(l_ord, r_ord, common_ty) in using_pairs {
        let merged_ord = cols.len();
        let name = cols[l_ord].name.clone();
        let nullable = match kind {
            JoinKind::Inner | JoinKind::Cross => cols[l_ord].nullable && cols[lw + r_ord].nullable,
            JoinKind::Left => cols[l_ord].nullable,
            JoinKind::Right => cols[lw + r_ord].nullable,
            JoinKind::Full => cols[l_ord].nullable || cols[lw + r_ord].nullable,
        };
        cols.push(ScopeCol {
            name,
            data_type: common_ty,
            nullable,
            qualifier: None,
            origin_table: None,
            origin_column: None,
            visible_unqualified: true,
            visible_in_star: true,
        });
        star_order.push(merged_ord);
    }
    for ord in left.star_order {
        if cols[ord].visible_in_star {
            star_order.push(ord);
        }
    }
    for ord in right.star_order {
        let shifted = lw + ord;
        if cols[shifted].visible_in_star {
            star_order.push(shifted);
        }
    }

    let mut aliases = left.aliases;
    aliases.extend(right.aliases);
    let mut denied_by_alias = left.denied_by_alias;
    for (k, v) in right.denied_by_alias {
        denied_by_alias.entry(k).or_default().extend(v);
    }

    Ok(FromScope { cols, star_order, aliases, denied_by_alias })
}

fn apply_column_aliases(
    state: &BindState<'_>,
    fields: &mut [SqlField],
    aliases: Vec<super::ast::Ident>,
    span: Span,
) -> Result<(), SqlError> {
    if aliases.len() != fields.len() {
        return Err(state.err(
            SqlErrorCode::SyntaxError,
            format!("table has {} columns available but {} column aliases specified", fields.len(), aliases.len()),
            span,
        ));
    }
    let mut seen = HashSet::new();
    for (alias, field) in aliases.into_iter().zip(fields.iter_mut()) {
        if !seen.insert(alias.value.clone()) {
            return Err(state.err(
                SqlErrorCode::DuplicateAlias,
                format!("duplicate column alias '{}'", alias.value),
                alias.span,
            ));
        }
        field.name = alias.value;
    }
    Ok(())
}

struct ExprBinder<'a, 'b> {
    state: &'a mut BindState<'b>,
    local_scope: Option<&'a FromScope>,
    outer_scopes: &'a [FromScope],
    ctes: &'a [CteBinding],
    in_progress_ctes: &'a [String],
    aggregates: Vec<BoundAggregate>,
    windows: Vec<BoundWindow>,
    named_windows: &'a [WindowDef],
    allow_aggregates: bool,
    allow_windows: bool,
    in_aggregate_arg: bool,
}

impl<'a, 'b> ExprBinder<'a, 'b> {
    fn child_outer_scopes(&self) -> Vec<FromScope> {
        let mut next = self.outer_scopes.to_vec();
        if let Some(local) = self.local_scope {
            next.push(local.clone());
        } else {
            next.push(FromScope::default());
        }
        next
    }

    fn bind_expr(&mut self, expr: Expr, expected: Option<SqlType>) -> Result<BoundExpr, SqlError> {
        match expr {
            Expr::IntLiteral { raw, negative, span } => {
                let (value, data_type) = classify_int_literal(&raw, negative, span, self.state.source_sql)?;
                Ok(BoundExpr::Literal { value, data_type })
            }
            Expr::DecimalLiteral { raw, negative, span } => {
                let (coeff, precision, scale) = decimal::parse_decimal_literal(&raw, negative)
                    .map_err(|e| e.at(span, self.state.source_sql))?;
                Ok(BoundExpr::Literal {
                    value: SqlValue::Decimal { coeff, scale },
                    data_type: SqlType::Decimal { precision, scale },
                })
            }
            Expr::FloatLiteral { raw, negative, span } => {
                let text = if negative { format!("-{raw}") } else { raw };
                let f: f64 = text.parse().map_err(|_| {
                    self.state.err(SqlErrorCode::NumericValueOutOfRange, format!("float literal '{text}' out of range"), span)
                })?;
                if f.is_nan() {
                    return Err(self.state.err(SqlErrorCode::NumericValueOutOfRange, "NaN float literal not permitted in R", span));
                }
                Ok(BoundExpr::Literal { value: SqlValue::Double(f), data_type: SqlType::Double })
            }
            Expr::StringLiteral { value, .. } => Ok(BoundExpr::Literal { value: SqlValue::Varchar(value), data_type: SqlType::Varchar }),
            Expr::HexLiteral { value, .. } => Ok(BoundExpr::Literal { value: SqlValue::Varbinary(value), data_type: SqlType::Varbinary }),
            Expr::BoolLiteral { value, .. } => Ok(BoundExpr::Literal { value: SqlValue::Boolean(value), data_type: SqlType::Boolean }),
            Expr::NullLiteral { .. } => Ok(BoundExpr::Literal { value: SqlValue::Null, data_type: SqlType::Null }),
            Expr::Param { index, span } => {
                self.state.record_param(index, span, expected)?;
                let resolved = self
                    .state
                    .params
                    .get(&index)
                    .and_then(|(t, _)| *t)
                    .or(expected)
                    .unwrap_or(SqlType::Null);
                Ok(BoundExpr::Param { index: (index - 1) as usize, data_type: resolved })
            }
            Expr::Row { items, .. } => {
                let mut bitems = Vec::with_capacity(items.len());
                for it in items {
                    bitems.push(self.bind_expr(it, None)?);
                }
                Ok(BoundExpr::Row { items: bitems })
            }
            Expr::Column { parts, span } => self.resolve_column(&parts, span),
            Expr::Exists { query, .. } => {
                let next_outer = self.child_outer_scopes();
                let bq = bind_query(self.state, *query, &next_outer, self.ctes, self.in_progress_ctes)?;
                Ok(BoundExpr::Exists { query: Box::new(bq) })
            }
            Expr::Subquery { query, span } => {
                let next_outer = self.child_outer_scopes();
                let bq = bind_query(self.state, *query, &next_outer, self.ctes, self.in_progress_ctes)?;
                if bq.fields.len() != 1 {
                    return Err(self.state.err(
                        SqlErrorCode::SyntaxError,
                        format!("scalar subquery must return only one column, got {}", bq.fields.len()),
                        span,
                    ));
                }
                let data_type = bq.fields[0].data_type;
                Ok(BoundExpr::ScalarSubquery { query: Box::new(bq), data_type })
            }
            Expr::InSubquery { expr, query, negated, span } => {
                let lhs = self.bind_expr(*expr, None)?;
                let next_outer = self.child_outer_scopes();
                let bq = bind_query(self.state, *query, &next_outer, self.ctes, self.in_progress_ctes)?;
                let lhs_types: Vec<SqlType> = match &lhs {
                    BoundExpr::Row { items } => items.iter().map(BoundExpr::data_type).collect(),
                    other => vec![other.data_type()],
                };
                if lhs_types.len() != bq.fields.len() {
                    return Err(self.state.err(
                        SqlErrorCode::SyntaxError,
                        format!("subquery has {} columns, expected {}", bq.fields.len(), lhs_types.len()),
                        span,
                    ));
                }
                let mut compare_types = Vec::with_capacity(lhs_types.len());
                for (lt, rf) in lhs_types.iter().zip(bq.fields.iter()) {
                    compare_types.push(self.unify_types(&[*lt, rf.data_type], span, "IN subquery")?);
                }
                Ok(BoundExpr::InSubquery {
                    expr: Box::new(lhs),
                    query: Box::new(bq),
                    negated,
                    compare_types,
                })
            }
            Expr::QuantifiedCompare { op, quantifier, expr, query, span } => {
                let lhs = self.bind_expr(*expr, None)?;
                let next_outer = self.child_outer_scopes();
                let bq = bind_query(self.state, *query, &next_outer, self.ctes, self.in_progress_ctes)?;
                if bq.fields.len() != 1 {
                    return Err(self.state.err(
                        SqlErrorCode::SyntaxError,
                        format!("quantified subquery must return 1 column, got {}", bq.fields.len()),
                        span,
                    ));
                }
                let compare_type = self.unify_types(&[lhs.data_type(), bq.fields[0].data_type], span, "quantified comparison")?;
                Ok(BoundExpr::QuantifiedCompare {
                    op,
                    quantifier,
                    expr: Box::new(lhs),
                    query: Box::new(bq),
                    compare_type,
                })
            }
            Expr::Aggregate { name, star, distinct, args, order_by, within_group, filter, span } => {
                if !self.allow_aggregates {
                    return Err(self.state.err(
                        SqlErrorCode::GroupingError,
                        format!("aggregate function '{name}' is not allowed in this clause"),
                        span,
                    ));
                }
                if self.in_aggregate_arg {
                    return Err(self.state.err(
                        SqlErrorCode::GroupingError,
                        "aggregate function calls cannot be nested",
                        span,
                    ));
                }
                let prev_in = self.in_aggregate_arg;
                self.in_aggregate_arg = true;
                let mut bound_order_by = Vec::with_capacity(order_by.len());
                for o in order_by {
                    let be = self.bind_expr(o.expr, None)?;
                    bound_order_by.push(BoundOrderBy { expr: be, desc: o.desc, nulls_first: o.nulls_first });
                }
                let mut bound_within = Vec::with_capacity(within_group.len());
                for o in within_group {
                    let be = self.bind_expr(o.expr, None)?;
                    bound_within.push(BoundOrderBy { expr: be, desc: o.desc, nulls_first: o.nulls_first });
                }
                let mut extra_arg = None;
                let (kind, bound_arg, arg_type) = if star {
                    if name != "count" {
                        self.in_aggregate_arg = prev_in;
                        return Err(self.state.err(SqlErrorCode::SyntaxError, "only COUNT(*) is permitted", span));
                    }
                    (AggKind::CountStar, None, SqlType::Null)
                } else {
                    match name.as_str() {
                        "regr_slope" | "regr_intercept" | "string_agg" => {
                            if args.len() != 2 {
                                self.in_aggregate_arg = prev_in;
                                return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("aggregate '{name}' expects 2 arguments"), span));
                            }
                            let mut it = args.into_iter();
                            let a1 = self.bind_expr(it.next().unwrap(), None)?;
                            let a2 = self.bind_expr(it.next().unwrap(), None)?;
                            let ty = a1.data_type();
                            extra_arg = Some(a2);
                            let k = match name.as_str() {
                                "regr_slope" => AggKind::RegrSlope,
                                "regr_intercept" => AggKind::RegrIntercept,
                                _ => AggKind::StringAgg,
                            };
                            (k, Some(a1), ty)
                        }
                        "percentile_disc" => {
                            if args.len() != 1 || bound_within.len() != 1 {
                                self.in_aggregate_arg = prev_in;
                                return Err(self.state.err(SqlErrorCode::SyntaxError, "PERCENTILE_DISC expects 1 argument and WITHIN GROUP (ORDER BY expr)", span));
                            }
                            let p = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                            let ty = bound_within[0].expr.data_type();
                            (AggKind::PercentileDisc, Some(p), ty)
                        }
                        "rank" if !bound_within.is_empty() => {
                            if args.len() != 1 || bound_within.len() != 1 {
                                self.in_aggregate_arg = prev_in;
                                return Err(self.state.err(SqlErrorCode::SyntaxError, "hypothetical RANK expects 1 argument and 1 ORDER BY item", span));
                            }
                            let v = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                            (AggKind::HypotheticalRank, Some(v), SqlType::BigInt)
                        }
                        _ => {
                            if args.len() != 1 {
                                self.in_aggregate_arg = prev_in;
                                return Err(self.state.err(
                                    SqlErrorCode::UndefinedFunction,
                                    format!("aggregate '{name}' expects 1 argument, got {}", args.len()),
                                    span,
                                ));
                            }
                            let ba = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                            let ty = ba.data_type();
                            let kind = match name.as_str() {
                                "count" => AggKind::Count,
                                "sum" => AggKind::Sum,
                                "avg" => AggKind::Avg,
                                "min" => AggKind::Min,
                                "max" => AggKind::Max,
                                "var_samp" => AggKind::VarSamp,
                                "var_pop" => AggKind::VarPop,
                                "stddev_samp" => AggKind::StddevSamp,
                                "stddev_pop" => AggKind::StddevPop,
                                _ => {
                                    self.in_aggregate_arg = prev_in;
                                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("unknown aggregate '{name}'"), span));
                                }
                            };
                            (kind, Some(ba), ty)
                        }
                    }
                };
                let bound_filter = match filter {
                    Some(f) => {
                        let fspan = f.span();
                        let bf = self.bind_expr(*f, Some(SqlType::Boolean))?;
                        let fty = bf.data_type();
                        if fty != SqlType::Boolean && fty != SqlType::Null {
                            self.in_aggregate_arg = prev_in;
                            return Err(self.state.err(
                                SqlErrorCode::DatatypeMismatch,
                                format!("FILTER predicate must be BOOLEAN, not {fty}"),
                                fspan,
                            ));
                        }
                        Some(bf)
                    }
                    None => None,
                };
                self.in_aggregate_arg = prev_in;
                let data_type = match (kind, arg_type) {
                    (AggKind::CountStar | AggKind::Count | AggKind::HypotheticalRank, _) => SqlType::BigInt,
                    (AggKind::Sum, SqlType::SmallInt | SqlType::Integer) => SqlType::BigInt,
                    (AggKind::Sum, SqlType::BigInt) => SqlType::Decimal { precision: 38, scale: 0 },
                    (AggKind::Sum, SqlType::Decimal { scale, .. }) => SqlType::Decimal { precision: 38, scale },
                    (AggKind::Sum, SqlType::Real | SqlType::Double) => SqlType::Double,
                    (AggKind::Sum, SqlType::Null) => SqlType::Null,
                    (AggKind::Avg, SqlType::SmallInt | SqlType::Integer | SqlType::BigInt) => SqlType::Decimal { precision: 38, scale: 6 },
                    (AggKind::Avg, SqlType::Decimal { scale, .. }) => SqlType::Decimal { precision: 38, scale: scale.max(6) },
                    (AggKind::Avg, SqlType::Real | SqlType::Double) => SqlType::Double,
                    (AggKind::Avg, SqlType::Null) => SqlType::Null,
                    (AggKind::VarSamp | AggKind::VarPop | AggKind::StddevSamp | AggKind::StddevPop | AggKind::RegrSlope | AggKind::RegrIntercept, _) => SqlType::Double,
                    (AggKind::StringAgg, _) => SqlType::Varchar,
                    (AggKind::Min | AggKind::Max | AggKind::PercentileDisc, t) => t,
                    _ => {
                        return Err(self.state.err(
                            SqlErrorCode::UndefinedFunction,
                            format!("aggregate '{name}' does not support type {arg_type}"),
                            span,
                        ));
                    }
                };
                let index = self.aggregates.len();
                self.aggregates.push(BoundAggregate {
                    kind,
                    distinct,
                    arg: bound_arg,
                    extra_arg,
                    arg_type,
                    order_by: bound_order_by,
                    within_group: bound_within,
                    filter: bound_filter,
                    data_type,
                });
                Ok(BoundExpr::AggregateRef { index, data_type })
            }
            Expr::Unary { op, expr, span } => match op {
                UnaryOp::Not => {
                    let inner = self.bind_expr(*expr, Some(SqlType::Boolean))?;
                    let ty = inner.data_type();
                    if ty != SqlType::Boolean && ty != SqlType::Null {
                        return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("argument of NOT must be type BOOLEAN, not {ty}"), span));
                    }
                    Ok(BoundExpr::Unary { op, expr: Box::new(inner), data_type: SqlType::Boolean })
                }
                UnaryOp::Neg | UnaryOp::Pos => {
                    let inner = self.bind_expr(*expr, expected)?;
                    let ty = inner.data_type();
                    if !ty.is_numeric() && ty != SqlType::Null {
                        return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("unary operator requires numeric operand, not {ty}"), span));
                    }
                    let result_ty = match ty { SqlType::SmallInt => SqlType::Integer, other => other };
                    Ok(BoundExpr::Unary { op, expr: Box::new(inner), data_type: result_ty })
                }
            },
            Expr::IsNull { expr, negated, .. } => Ok(BoundExpr::IsNull { expr: Box::new(self.bind_expr(*expr, None)?), negated }),
            Expr::IsTruth { expr, test, negated, span } => {
                let inner = self.bind_expr(*expr, Some(SqlType::Boolean))?;
                let ty = inner.data_type();
                if ty != SqlType::Boolean && ty != SqlType::Null {
                    return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("IS TRUE/FALSE/UNKNOWN requires BOOLEAN, not {ty}"), span));
                }
                Ok(BoundExpr::IsTruth { expr: Box::new(inner), test, negated })
            }
            Expr::Between { expr, low, high, negated, span } => {
                let e = self.bind_expr(*expr, None)?;
                let l = self.bind_expr(*low, None)?;
                let h = self.bind_expr(*high, None)?;
                let compare_type = self.unify_types(&[e.data_type(), l.data_type(), h.data_type()], span, "BETWEEN")?;
                Ok(BoundExpr::Between { expr: Box::new(e), low: Box::new(l), high: Box::new(h), negated, compare_type })
            }
            Expr::InList { expr, list, negated, span } => {
                let e = self.bind_expr(*expr, None)?;
                let ety = e.data_type();
                let hint = (ety != SqlType::Null).then_some(ety);
                let mut bound_list = Vec::with_capacity(list.len());
                let mut types = vec![ety];
                for item in list {
                    let b = self.bind_expr(item, hint)?;
                    types.push(b.data_type());
                    bound_list.push(b);
                }
                let compare_type = self.unify_types(&types, span, "IN")?;
                Ok(BoundExpr::InList { expr: Box::new(e), list: bound_list, negated, compare_type })
            }
            Expr::Like { expr, pattern, escape, negated, span } => {
                let e = self.bind_expr(*expr, Some(SqlType::Varchar))?;
                let p = self.bind_expr(*pattern, Some(SqlType::Varchar))?;
                let esc = match escape {
                    Some(x) => Some(Box::new(self.bind_expr(*x, Some(SqlType::Varchar))?)),
                    None => None,
                };
                for ty in [e.data_type(), p.data_type()] {
                    if !ty.is_varchar() && ty != SqlType::Null {
                        return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("LIKE requires VARCHAR operands, not {ty}"), span));
                    }
                }
                Ok(BoundExpr::Like { expr: Box::new(e), pattern: Box::new(p), escape: esc, negated })
            }
            Expr::Cast { expr, target, time_precision, span } => {
                let bound = self.bind_expr(*expr, Some(target))?;
                if !scalar::is_cast_allowed(bound.data_type(), target) {
                    return Err(self.state.err(
                        SqlErrorCode::DatatypeMismatch,
                        format!("cannot cast {} to {target}", bound.data_type()),
                        span,
                    ));
                }
                Ok(BoundExpr::Cast { expr: Box::new(bound), target, time_precision })
            }
            Expr::IntervalLiteral { raw, unit, span } => {
                let val = scalar::parse_interval(&raw, &unit).map_err(|e| e.at(span, self.state.source_sql))?;
                let data_type = val.data_type();
                Ok(BoundExpr::Literal { value: val, data_type })
            }
            Expr::CurrentDate { .. } => Ok(BoundExpr::CurrentDate),
            Expr::CurrentTimestamp { .. } => Ok(BoundExpr::CurrentTimestamp),
            Expr::AtTimeZone { expr, zone, span } => {
                let e = self.bind_expr(*expr, None)?;
                let z = self.bind_expr(*zone, Some(SqlType::Varchar))?;
                let zty = z.data_type();
                if zty != SqlType::Varchar && zty != SqlType::Null {
                    return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("AT TIME ZONE requires VARCHAR zone, not {zty}"), span));
                }
                let data_type = match e.data_type() {
                    SqlType::Timestamp => SqlType::TimestampTz,
                    SqlType::TimestampTz => SqlType::Timestamp,
                    SqlType::Null => SqlType::TimestampTz,
                    other => {
                        return Err(self.state.err(
                            SqlErrorCode::DatatypeMismatch,
                            format!("AT TIME ZONE requires TIMESTAMP or TIMESTAMPTZ, not {other}"),
                            span,
                        ));
                    }
                };
                Ok(BoundExpr::AtTimeZone { expr: Box::new(e), zone: Box::new(z), data_type })
            }
            Expr::WindowCall { name, star, distinct, ignore_nulls, args, filter, over, span } => {
                self.bind_window_call(name, star, distinct, ignore_nulls, args, filter, over, span)
            }
            Expr::Case { operand, whens, else_expr, span } => {
                let bound_op = match operand {
                    Some(op) => Some(Box::new(self.bind_expr(*op, None)?)),
                    None => None,
                };
                let mut cmp_types = Vec::new();
                if let Some(op) = &bound_op { cmp_types.push(op.data_type()); }
                let mut bound_whens = Vec::with_capacity(whens.len());
                let mut result_types = Vec::with_capacity(whens.len() + 1);
                for (w, t) in whens {
                    let bw = if bound_op.is_some() {
                        self.bind_expr(w, None)?
                    } else {
                        let wspan = w.span();
                        let bw = self.bind_expr(w, Some(SqlType::Boolean))?;
                        let wty = bw.data_type();
                        if wty != SqlType::Boolean && wty != SqlType::Null {
                            return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("CASE WHEN condition must be BOOLEAN, not {wty}"), wspan));
                        }
                        bw
                    };
                    if bound_op.is_some() { cmp_types.push(bw.data_type()); }
                    let bt = self.bind_expr(t, expected)?;
                    result_types.push(bt.data_type());
                    bound_whens.push((bw, bt));
                }
                let bound_else = match else_expr {
                    Some(e) => {
                        let be = self.bind_expr(*e, expected)?;
                        result_types.push(be.data_type());
                        Some(Box::new(be))
                    }
                    None => None,
                };
                let cmp_type = if bound_op.is_some() { self.unify_types(&cmp_types, span, "CASE")? } else { None };
                let data_type = self.unify_types(&result_types, span, "CASE")?.unwrap_or(SqlType::Null);
                Ok(BoundExpr::Case { operand: bound_op, whens: bound_whens, else_expr: bound_else, data_type, cmp_type })
            }
            Expr::Coalesce { args, span } => {
                let mut bound_args = Vec::with_capacity(args.len());
                let mut types = Vec::with_capacity(args.len());
                for a in args {
                    let ba = self.bind_expr(a, expected)?;
                    types.push(ba.data_type());
                    bound_args.push(ba);
                }
                let data_type = self.unify_types(&types, span, "COALESCE")?.unwrap_or(SqlType::Null);
                Ok(BoundExpr::Coalesce { args: bound_args, data_type })
            }
            Expr::NullIf { left, right, span } => {
                let l = self.bind_expr(*left, expected)?;
                let r = self.bind_expr(*right, None)?;
                let lty = l.data_type();
                let rty = r.data_type();
                let compare_type = self.unify_types(&[lty, rty], span, "NULLIF")?;
                let data_type = if lty == SqlType::Null {
                    compare_type.unwrap_or(SqlType::Null)
                } else {
                    lty
                };
                Ok(BoundExpr::NullIf { left: Box::new(l), right: Box::new(r), data_type, compare_type })
            }
            Expr::Extract { field, expr, .. } => Ok(BoundExpr::Extract { field, expr: Box::new(self.bind_expr(*expr, None)?) }),
            Expr::ArrayLiteral { items, span } => {
                let mut bitems = Vec::with_capacity(items.len());
                let mut types = Vec::with_capacity(items.len());
                for it in items {
                    let b = self.bind_expr(it, None)?;
                    types.push(b.data_type());
                    bitems.push(b);
                }
                let elem_ty = self.unify_types(&types, span, "ARRAY")?.unwrap_or(SqlType::Null);
                Ok(BoundExpr::ArrayLiteral { items: bitems, elem_type: ScalarType::from_sql_type(elem_ty) })
            }
            Expr::Subscript { expr, index, span } => {
                let arr = self.bind_expr(*expr, None)?;
                let idx = self.bind_expr(*index, Some(SqlType::BigInt))?;
                let elem_ty = match arr.data_type() {
                    SqlType::Array(elem) => elem.to_sql_type(),
                    other => return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("cannot subscript {other}"), span)),
                };
                Ok(BoundExpr::Subscript { expr: Box::new(arr), index: Box::new(idx), data_type: elem_ty })
            }
            Expr::IsJson { expr, negated, .. } => {
                let inner = self.bind_expr(*expr, Some(SqlType::Varchar))?;
                Ok(BoundExpr::IsJson { expr: Box::new(inner), negated })
            }
            Expr::JsonValue { doc, path, returning, .. } => {
                let bdoc = self.bind_expr(*doc, Some(SqlType::Varchar))?;
                let bpath = self.bind_expr(*path, Some(SqlType::Varchar))?;
                Ok(BoundExpr::JsonValue { doc: Box::new(bdoc), path: Box::new(bpath), returning })
            }
            Expr::Overlaps { left, right, .. } => {
                let bl = self.bind_expr(*left, None)?;
                let br = self.bind_expr(*right, None)?;
                Ok(BoundExpr::Overlaps { left: Box::new(bl), right: Box::new(br) })
            }
            Expr::FunctionCall { name, args, span } => self.bind_function(name, args, span),
            Expr::Binary { op, left, right, span } => self.bind_binary(op, *left, *right, span),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_window_call(
        &mut self,
        name: String,
        star: bool,
        distinct: bool,
        ignore_nulls: bool,
        args: Vec<Expr>,
        filter: Option<Box<Expr>>,
        over: WindowRef,
        span: Span,
    ) -> Result<BoundExpr, SqlError> {
        if !self.allow_windows {
            return Err(self.state.err(
                SqlErrorCode::WindowingError,
                format!("window function '{name}' is not allowed in this clause"),
                span,
            ));
        }
        // Prevent nested window calls inside window arguments or spec.
        let prev_allow = self.allow_windows;
        self.allow_windows = false;

        let spec = self.resolve_window_ref(over, span)?;
        let mut partition_by = Vec::with_capacity(spec.partition_by.len());
        for p in spec.partition_by {
            partition_by.push(self.bind_expr(p, None)?);
        }
        let mut order_by = Vec::with_capacity(spec.order_by.len());
        for o in spec.order_by {
            let be = self.bind_expr(o.expr, None)?;
            order_by.push(BoundOrderBy { expr: be, desc: o.desc, nulls_first: o.nulls_first });
        }

        let frame = match spec.frame {
            Some(f) => {
                let start = self.bind_frame_bound(f.start, f.units, order_by.len(), f.span)?;
                let end = self.bind_frame_bound(f.end, f.units, order_by.len(), f.span)?;
                validate_frame_bounds(&start, &end, f.span, self.state.source_sql)?;
                BoundWindowFrame { units: f.units, start, end, exclude: f.exclude }
            }
            None => {
                if order_by.is_empty() {
                    BoundWindowFrame {
                        units: FrameUnits::Rows,
                        start: BoundFrameBound::UnboundedPreceding,
                        end: BoundFrameBound::UnboundedFollowing,
                        exclude: FrameExclude::NoOthers,
                    }
                } else {
                    BoundWindowFrame {
                        units: FrameUnits::Range,
                        start: BoundFrameBound::UnboundedPreceding,
                        end: BoundFrameBound::CurrentRow,
                        exclude: FrameExclude::NoOthers,
                    }
                }
            }
        };

        let (kind, data_type) = match name.as_str() {
            "row_number" => {
                if !args.is_empty() || star {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "ROW_NUMBER() takes 0 arguments", span));
                }
                (BoundWindowKind::RowNumber, SqlType::BigInt)
            }
            "rank" => {
                if !args.is_empty() || star {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "RANK() takes 0 arguments", span));
                }
                (BoundWindowKind::Rank, SqlType::BigInt)
            }
            "dense_rank" => {
                if !args.is_empty() || star {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "DENSE_RANK() takes 0 arguments", span));
                }
                (BoundWindowKind::DenseRank, SqlType::BigInt)
            }
            "percent_rank" => {
                if !args.is_empty() || star {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "PERCENT_RANK() takes 0 arguments", span));
                }
                (BoundWindowKind::PercentRank, SqlType::Double)
            }
            "cume_dist" => {
                if !args.is_empty() || star {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "CUME_DIST() takes 0 arguments", span));
                }
                (BoundWindowKind::CumeDist, SqlType::Double)
            }
            "ntile" => {
                if args.len() != 1 {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "NTILE expects 1 argument", span));
                }
                let n = self.bind_expr(args.into_iter().next().unwrap(), Some(SqlType::BigInt))?;
                (BoundWindowKind::Ntile(n), SqlType::BigInt)
            }
            "lag" | "laginframe" | "lead" => {
                if !(1..=3).contains(&args.len()) {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("{name} expects 1..=3 arguments"), span));
                }
                let mut it = args.into_iter();
                let expr = self.bind_expr(it.next().unwrap(), None)?;
                let mut data_type = expr.data_type();
                let offset = match it.next() {
                    Some(e) => Some(self.bind_expr(e, Some(SqlType::BigInt))?),
                    None => None,
                };
                let default = match it.next() {
                    Some(e) => {
                        let d = self.bind_expr(e, (data_type != SqlType::Null).then_some(data_type))?;
                        data_type = self.unify_types(&[data_type, d.data_type()], span, &name)?.unwrap_or(SqlType::Null);
                        Some(d)
                    }
                    None => None,
                };
                let k = if name != "lead" {
                    BoundWindowKind::Lag { in_frame: name == "laginframe", expr, offset, default, ignore_nulls }
                } else {
                    BoundWindowKind::Lead { expr, offset, default, ignore_nulls }
                };
                (k, data_type)
            }
            "first_value" => {
                if args.len() != 1 {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "FIRST_VALUE expects 1 argument", span));
                }
                let expr = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                let ty = expr.data_type();
                (BoundWindowKind::FirstValue(expr), ty)
            }
            "last_value" => {
                if args.len() != 1 {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "LAST_VALUE expects 1 argument", span));
                }
                let expr = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                let ty = expr.data_type();
                (BoundWindowKind::LastValue(expr), ty)
            }
            "nth_value" => {
                if args.len() != 2 {
                    self.allow_windows = prev_allow;
                    return Err(self.state.err(SqlErrorCode::UndefinedFunction, "NTH_VALUE expects 2 arguments", span));
                }
                let mut it = args.into_iter();
                let expr = self.bind_expr(it.next().unwrap(), None)?;
                let n = self.bind_expr(it.next().unwrap(), Some(SqlType::BigInt))?;
                let ty = expr.data_type();
                (BoundWindowKind::NthValue { expr, n }, ty)
            }
            "count" | "sum" | "avg" | "min" | "max" => {
                let (agg_kind, bound_arg, arg_type) = if star {
                    (AggKind::CountStar, None, SqlType::Null)
                } else {
                    if args.len() != 1 {
                        self.allow_windows = prev_allow;
                        return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("window '{name}' expects 1 argument"), span));
                    }
                    let ba = self.bind_expr(args.into_iter().next().unwrap(), None)?;
                    let ty = ba.data_type();
                    let k = match name.as_str() {
                        "count" => AggKind::Count,
                        "sum" => AggKind::Sum,
                        "avg" => AggKind::Avg,
                        "min" => AggKind::Min,
                        "max" => AggKind::Max,
                        _ => unreachable!(),
                    };
                    (k, Some(ba), ty)
                };
                let bound_filter = match filter {
                    Some(f) => {
                        let bf = self.bind_expr(*f, Some(SqlType::Boolean))?;
                        Some(bf)
                    }
                    None => None,
                };
                let data_type = match (agg_kind, arg_type) {
                    (AggKind::CountStar | AggKind::Count, _) => SqlType::BigInt,
                    (AggKind::Sum, SqlType::SmallInt | SqlType::Integer) => SqlType::BigInt,
                    (AggKind::Sum, SqlType::BigInt) => SqlType::Decimal { precision: 38, scale: 0 },
                    (AggKind::Sum, SqlType::Decimal { scale, .. }) => SqlType::Decimal { precision: 38, scale },
                    (AggKind::Sum, SqlType::Real | SqlType::Double) => SqlType::Double,
                    (AggKind::Sum, SqlType::Null) => SqlType::Null,
                    (AggKind::Avg, SqlType::SmallInt | SqlType::Integer | SqlType::BigInt) => SqlType::Decimal { precision: 38, scale: 6 },
                    (AggKind::Avg, SqlType::Decimal { scale, .. }) => SqlType::Decimal { precision: 38, scale: scale.max(6) },
                    (AggKind::Avg, SqlType::Real | SqlType::Double) => SqlType::Double,
                    (AggKind::Avg, SqlType::Null) => SqlType::Null,
                    (AggKind::Min | AggKind::Max, t) => t,
                    _ => {
                        self.allow_windows = prev_allow;
                        return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("window '{name}' does not support {arg_type}"), span));
                    }
                };
                (
                    BoundWindowKind::Aggregate(BoundAggregate {
                        kind: agg_kind,
                        distinct,
                        arg: bound_arg,
                        extra_arg: None,
                        arg_type,
                        order_by: Vec::new(),
                        within_group: Vec::new(),
                        filter: bound_filter,
                        data_type,
                    }),
                    data_type,
                )
            }
            _ => {
                self.allow_windows = prev_allow;
                return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("unknown window function '{name}'"), span));
            }
        };

        self.allow_windows = prev_allow;
        let index = self.windows.len();
        self.windows.push(BoundWindow { ignore_nulls, kind, partition_by, order_by, frame, data_type });
        Ok(BoundExpr::WindowRef { index, data_type })
    }

    fn resolve_window_ref(&self, wref: WindowRef, span: Span) -> Result<WindowSpec, SqlError> {
        let mut spec = match wref {
            WindowRef::Inline(s) => s,
            WindowRef::Named(ident) => self
                .named_windows
                .iter()
                .find(|w| w.name.value == ident.value)
                .map(|w| w.spec.clone())
                .ok_or_else(|| self.state.err(SqlErrorCode::WindowingError, format!("window '{}' does not exist", ident.value), ident.span))?,
        };
        let mut visited = HashSet::new();
        while let Some(base_ident) = spec.base_name.take() {
            if !visited.insert(base_ident.value.clone()) {
                return Err(self.state.err(SqlErrorCode::WindowingError, "cyclic window inheritance", span));
            }
            let base = self
                .named_windows
                .iter()
                .find(|w| w.name.value == base_ident.value)
                .ok_or_else(|| self.state.err(SqlErrorCode::WindowingError, format!("window '{}' does not exist", base_ident.value), base_ident.span))?;
            if !spec.partition_by.is_empty() && !base.spec.partition_by.is_empty() {
                return Err(self.state.err(SqlErrorCode::WindowingError, "cannot override PARTITION BY of inherited window", span));
            }
            if !spec.order_by.is_empty() && !base.spec.order_by.is_empty() {
                return Err(self.state.err(SqlErrorCode::WindowingError, "cannot override ORDER BY of inherited window", span));
            }
            if base.spec.frame.is_some() {
                return Err(self.state.err(SqlErrorCode::WindowingError, "cannot inherit from a window with a frame clause", span));
            }
            if spec.partition_by.is_empty() { spec.partition_by = base.spec.partition_by.clone(); }
            if spec.order_by.is_empty() { spec.order_by = base.spec.order_by.clone(); }
            spec.base_name = base.spec.base_name.clone();
        }
        Ok(spec)
    }

    fn bind_frame_bound(
        &mut self,
        bound: FrameBound,
        units: FrameUnits,
        order_len: usize,
        span: Span,
    ) -> Result<BoundFrameBound, SqlError> {
        match bound {
            FrameBound::UnboundedPreceding => Ok(BoundFrameBound::UnboundedPreceding),
            FrameBound::CurrentRow => Ok(BoundFrameBound::CurrentRow),
            FrameBound::UnboundedFollowing => Ok(BoundFrameBound::UnboundedFollowing),
            FrameBound::Preceding(e) => {
                if units == FrameUnits::Range && order_len != 1 {
                    return Err(self.state.err(SqlErrorCode::WindowingError, "RANGE with offset requires exactly one ORDER BY expression", span));
                }
                if units == FrameUnits::Groups && order_len == 0 {
                    return Err(self.state.err(SqlErrorCode::WindowingError, "GROUPS frame requires ORDER BY", span));
                }
                let be = self.bind_expr(*e, None)?;
                check_nonneg_literal_offset(&be, span, self.state.source_sql)?;
                Ok(BoundFrameBound::Preceding(be))
            }
            FrameBound::Following(e) => {
                if units == FrameUnits::Range && order_len != 1 {
                    return Err(self.state.err(SqlErrorCode::WindowingError, "RANGE with offset requires exactly one ORDER BY expression", span));
                }
                if units == FrameUnits::Groups && order_len == 0 {
                    return Err(self.state.err(SqlErrorCode::WindowingError, "GROUPS frame requires ORDER BY", span));
                }
                let be = self.bind_expr(*e, None)?;
                check_nonneg_literal_offset(&be, span, self.state.source_sql)?;
                Ok(BoundFrameBound::Following(be))
            }
        }
    }

    fn resolve_column(&self, parts: &[super::ast::Ident], span: Span) -> Result<BoundExpr, SqlError> {
        let (qualifier, col_ident) = match parts {
            [col] => (None, col),
            [q, col] => (Some(q), col),
            _ => {
                return Err(self.state.err(
                    SqlErrorCode::UndefinedColumn,
                    "unsupported column qualification depth",
                    span,
                ));
            }
        };

        // 1. Local scope
        if let Some(local) = self.local_scope {
            match qualifier {
                Some(q) => match local.resolve_qualified(&q.value, &col_ident.value) {
                    Ok(Some(ordinal)) => {
                        return Ok(BoundExpr::ColumnRef { ordinal, data_type: local.cols[ordinal].data_type });
                    }
                    Ok(None) => {
                        // Qualifier not present locally; search outer scopes below.
                    }
                    Err(code) => {
                        return Err(self.state.err(
                            code,
                            format!("column '{}.{}' error", q.value, col_ident.value),
                            span,
                        ));
                    }
                },
                None => match local.resolve_unqualified(&col_ident.value) {
                    Ok(Some(ordinal)) => {
                        return Ok(BoundExpr::ColumnRef { ordinal, data_type: local.cols[ordinal].data_type });
                    }
                    Ok(None) => {}
                    Err(code) => {
                        return Err(self.state.err(
                            code,
                            format!("column reference '{}' is ambiguous", col_ident.value),
                            span,
                        ));
                    }
                },
            }
        }

        // 2. Enclosing outer scopes (innermost first -> depth = 0, 1, ...)
        for (depth, outer) in self.outer_scopes.iter().rev().enumerate() {
            match qualifier {
                Some(q) => match outer.resolve_qualified(&q.value, &col_ident.value) {
                    Ok(Some(ordinal)) => {
                        return Ok(BoundExpr::OuterRef {
                            depth,
                            ordinal,
                            data_type: outer.cols[ordinal].data_type,
                        });
                    }
                    Ok(None) => {}
                    Err(code) => {
                        return Err(self.state.err(
                            code,
                            format!("column '{}.{}' error", q.value, col_ident.value),
                            span,
                        ));
                    }
                },
                None => match outer.resolve_unqualified(&col_ident.value) {
                    Ok(Some(ordinal)) => {
                        return Ok(BoundExpr::OuterRef {
                            depth,
                            ordinal,
                            data_type: outer.cols[ordinal].data_type,
                        });
                    }
                    Ok(None) => {}
                    Err(code) => {
                        return Err(self.state.err(
                            code,
                            format!("column reference '{}' is ambiguous", col_ident.value),
                            span,
                        ));
                    }
                },
            }
        }

        if let Some(q) = qualifier {
            Err(self.state.err(
                SqlErrorCode::UndefinedTable,
                format!("missing FROM-clause entry for table '{}'", q.value),
                q.span,
            ))
        } else {
            Err(self.state.err(
                SqlErrorCode::UndefinedColumn,
                format!("column '{}' does not exist", col_ident.value),
                span,
            ))
        }
    }

    fn bind_function(&mut self, name: String, args: Vec<Expr>, span: Span) -> Result<BoundExpr, SqlError> {
        let mut bargs = Vec::with_capacity(args.len());
        for a in args {
            bargs.push(self.bind_expr(a, None)?);
        }
        let arg_types: Vec<SqlType> = bargs.iter().map(BoundExpr::data_type).collect();
        let data_type = match (name.as_str(), arg_types.as_slice()) {
            ("abs", [t]) if t.is_numeric() || *t == SqlType::Null => *t,
            ("floor" | "ceil" | "ceiling" | "sign", [t]) if t.is_numeric() || *t == SqlType::Null => match *t {
                SqlType::Decimal { precision, scale } => SqlType::Decimal { precision: precision.saturating_sub(scale).max(1), scale: 0 },
                SqlType::SmallInt | SqlType::Integer => SqlType::Integer,
                other => other,
            },
            ("round", [t]) if t.is_numeric() || *t == SqlType::Null => *t,
            ("round", [t, s]) if (t.is_numeric() || *t == SqlType::Null) && (s.is_integer() || *s == SqlType::Null) => match *t {
                SqlType::Decimal { precision, .. } => {
                    let scale = if let BoundExpr::Literal { value: SqlValue::Integer(n), .. } = &bargs[1] { (*n).clamp(0, 38) as u8 } else { 0 };
                    SqlType::Decimal { precision: precision.max(scale.max(1)), scale }
                }
                other => other,
            },
            ("sqrt" | "exp" | "ln" | "log10", [t]) if t.is_numeric() || *t == SqlType::Null => SqlType::Double,
            ("power" | "pow", [a, b]) if (a.is_numeric() || *a == SqlType::Null) && (b.is_numeric() || *b == SqlType::Null) => SqlType::Double,
            ("length" | "char_length" | "character_length" | "octet_length", [t]) if t.is_varchar() || matches!(*t, SqlType::Varbinary | SqlType::Null) => SqlType::BigInt,
            ("upper" | "lower" | "trim" | "ltrim" | "rtrim", [t]) if t.is_varchar() || *t == SqlType::Null => SqlType::Varchar,
            ("substring" | "substr", [s, start]) if (s.is_varchar() || *s == SqlType::Null) && (start.is_integer() || *start == SqlType::Null) => SqlType::Varchar,
            ("substring" | "substr", [s, start, len]) if (s.is_varchar() || *s == SqlType::Null) && (start.is_integer() || *start == SqlType::Null) && (len.is_integer() || *len == SqlType::Null) => SqlType::Varchar,
            ("position" | "strpos", [a, b]) if (a.is_varchar() || *a == SqlType::Null) && (b.is_varchar() || *b == SqlType::Null) => SqlType::BigInt,
            ("replace", [a, b, c]) if (a.is_varchar() || *a == SqlType::Null) && (b.is_varchar() || *b == SqlType::Null) && (c.is_varchar() || *c == SqlType::Null) => SqlType::Varchar,
            ("regexp_like", [a, b]) if (a.is_varchar() || *a == SqlType::Null) && (b.is_varchar() || *b == SqlType::Null) => SqlType::Boolean,
            ("concat", _) => SqlType::Varchar,
            ("date_trunc", [u, t]) if (u.is_varchar() || *u == SqlType::Null) && matches!(*t, SqlType::Timestamp | SqlType::TimestampTz | SqlType::Date | SqlType::Null) => {
                if *t == SqlType::TimestampTz { SqlType::TimestampTz } else { SqlType::Timestamp }
            }
            ("time_bucket", [w, t]) if (w.is_integer() || *w == SqlType::Null) && (t.is_integer() || matches!(*t, SqlType::Timestamp | SqlType::TimestampTz | SqlType::Null)) => {
                if matches!(*t, SqlType::Timestamp | SqlType::TimestampTz) { *t } else { SqlType::BigInt }
            }
            ("time_bucket", [w, t, o]) if (w.is_integer() || *w == SqlType::Null) && (t.is_integer() || matches!(*t, SqlType::Timestamp | SqlType::TimestampTz | SqlType::Null)) && (o.is_integer() || matches!(*o, SqlType::Timestamp | SqlType::TimestampTz | SqlType::Null)) => {
                if matches!(*t, SqlType::Timestamp | SqlType::TimestampTz) { *t } else { SqlType::BigInt }
            }
            _ => return Err(self.state.err(SqlErrorCode::UndefinedFunction, format!("function '{name}' with matching signature does not exist"), span)),
        };
        Ok(BoundExpr::FunctionCall { name, args: bargs, data_type })
    }

    fn bind_binary(&mut self, op: BinaryOp, left: Expr, right: Expr, span: Span) -> Result<BoundExpr, SqlError> {
        match op {
            BinaryOp::And | BinaryOp::Or => {
                let l = self.bind_expr(left, Some(SqlType::Boolean))?;
                let r = self.bind_expr(right, Some(SqlType::Boolean))?;
                for (side, ty) in [("left", l.data_type()), ("right", r.data_type())] {
                    if ty != SqlType::Boolean && ty != SqlType::Null {
                        return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("{side} operand of logical operator must be BOOLEAN, not {ty}"), span));
                    }
                }
                Ok(BoundExpr::Binary { op, left: Box::new(l), right: Box::new(r), data_type: SqlType::Boolean, compare_type: None })
            }
            BinaryOp::Concat => {
                let l = self.bind_expr(left, Some(SqlType::Varchar))?;
                let r = self.bind_expr(right, Some(SqlType::Varchar))?;
                let (lty, rty) = (l.data_type(), r.data_type());
                let data_type = match (lty, rty) {
                    (SqlType::Varbinary, SqlType::Varbinary) => SqlType::Varbinary,
                    (SqlType::VarcharBounded(a), SqlType::VarcharBounded(b)) => {
                        SqlType::VarcharBounded(a.saturating_add(b))
                    }
                    (a, b) if (a.is_varchar() || a == SqlType::Null) && (b.is_varchar() || b == SqlType::Null) => {
                        SqlType::Varchar
                    }
                    _ => return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("cannot concatenate {lty} and {rty}"), span)),
                };
                Ok(BoundExpr::Binary { op, left: Box::new(l), right: Box::new(r), data_type, compare_type: None })
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Mod => {
                let (l, r) = match (&left, &right) {
                    (Expr::Param { .. }, Expr::Param { .. }) => (self.bind_expr(left, None)?, self.bind_expr(right, None)?),
                    (Expr::Param { .. }, _) => {
                        let r = self.bind_expr(right, None)?;
                        let rty = r.data_type();
                        let l = self.bind_expr(left, (rty != SqlType::Null).then_some(rty))?;
                        (l, r)
                    }
                    (_, Expr::Param { .. }) => {
                        let l = self.bind_expr(left, None)?;
                        let lty = l.data_type();
                        let r = self.bind_expr(right, (lty != SqlType::Null).then_some(lty))?;
                        (l, r)
                    }
                    _ => (self.bind_expr(left, None)?, self.bind_expr(right, None)?),
                };
                let data_type = self.derive_arith_type(op, l.data_type(), r.data_type(), span)?;
                Ok(BoundExpr::Binary { op, left: Box::new(l), right: Box::new(r), data_type, compare_type: None })
            }
            BinaryOp::Eq | BinaryOp::NotEq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq | BinaryOp::IsDistinctFrom | BinaryOp::IsNotDistinctFrom => {
                let (mut l, mut r) = match (&left, &right) {
                    (Expr::Param { .. }, Expr::Param { .. }) => (self.bind_expr(left, None)?, self.bind_expr(right, None)?),
                    (Expr::Param { .. }, _) => {
                        let r = self.bind_expr(right, None)?;
                        let rty = r.data_type();
                        let l = self.bind_expr(left, (rty != SqlType::Null).then_some(rty))?;
                        (l, r)
                    }
                    (_, Expr::Param { .. }) => {
                        let l = self.bind_expr(left, None)?;
                        let lty = l.data_type();
                        let r = self.bind_expr(right, (lty != SqlType::Null).then_some(lty))?;
                        (l, r)
                    }
                    _ => (self.bind_expr(left, None)?, self.bind_expr(right, None)?),
                };
                // Row-value comparison checks elementwise widths & types.
                if let (BoundExpr::Row { items: li }, BoundExpr::Row { items: ri }) = (&l, &r) {
                    if li.len() != ri.len() {
                        return Err(self.state.err(SqlErrorCode::SyntaxError, "cannot compare rows of different widths", span));
                    }
                    for (a, b) in li.iter().zip(ri.iter()) {
                        self.unify_types(&[a.data_type(), b.data_type()], span, "row comparison")?;
                    }
                    return Ok(BoundExpr::Binary { op, left: Box::new(l), right: Box::new(r), data_type: SqlType::Boolean, compare_type: None });
                }
                let compare_type = self.unify_types(&[l.data_type(), r.data_type()], span, "comparison")?;
                if let Some(common) = compare_type {
                    if let BoundExpr::Param { data_type, .. } = &mut l { *data_type = common; }
                    if let BoundExpr::Param { data_type, .. } = &mut r { *data_type = common; }
                }
                Ok(BoundExpr::Binary { op, left: Box::new(l), right: Box::new(r), data_type: SqlType::Boolean, compare_type })
            }
        }
    }

    fn derive_arith_type(&self, op: BinaryOp, lty: SqlType, rty: SqlType, span: Span) -> Result<SqlType, SqlError> {
        use SqlType::*;
        if lty == Null || rty == Null { return Ok(if lty != Null { lty } else { rty }); }
        if op == BinaryOp::Sub && matches!((lty, rty), (Timestamp, Timestamp) | (TimestampTz, TimestampTz) | (Timestamp, TimestampTz) | (TimestampTz, Timestamp)) {
            return Ok(IntervalDayTime);
        }
        if matches!(op, BinaryOp::Add | BinaryOp::Sub)
            && matches!(lty, Date | Timestamp | TimestampTz)
            && matches!(rty, IntervalMonth | IntervalDayTime)
        {
            return Ok(match (lty, rty) {
                (Date, IntervalMonth) => Date,
                (Date, IntervalDayTime) => Timestamp,
                (Timestamp, _) => Timestamp,
                (TimestampTz, _) => TimestampTz,
                _ => unreachable!(),
            });
        }
        if !lty.is_numeric() || !rty.is_numeric() {
            return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("arithmetic operator requires numeric operands, got {lty} and {rty}"), span));
        }
        if lty.is_integer() && rty.is_integer() {
            return Ok(match (lty, rty) { (BigInt, _) | (_, BigInt) => BigInt, _ => Integer });
        }
        if matches!(lty, Decimal { .. }) || matches!(rty, Decimal { .. }) {
            let Some((p1, s1)) = lty.decimal_capacity() else {
                return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("cannot mix {lty} and {rty} without explicit cast"), span));
            };
            let Some((p2, s2)) = rty.decimal_capacity() else {
                return Err(self.state.err(SqlErrorCode::DatatypeMismatch, format!("cannot mix {lty} and {rty} without explicit cast"), span));
            };
            let (precision, scale) = match op {
                BinaryOp::Add | BinaryOp::Sub => decimal::add_type(p1, s1, p2, s2),
                BinaryOp::Mul => decimal::mul_type(p1, s1, p2, s2).map_err(|e| e.at(span, self.state.source_sql))?,
                BinaryOp::Div => decimal::div_type(p1, s1, p2, s2).map_err(|e| e.at(span, self.state.source_sql))?,
                BinaryOp::Mod => (p1.max(p2), s1.max(s2)),
                _ => unreachable!(),
            };
            return Ok(Decimal { precision, scale });
        }
        lty.common_type(rty).ok_or_else(|| self.state.err(SqlErrorCode::DatatypeMismatch, format!("cannot mix {lty} and {rty} without explicit cast"), span))
    }

    fn unify_types(&self, types: &[SqlType], span: Span, ctx: &str) -> Result<Option<SqlType>, SqlError> {
        let mut acc: Option<SqlType> = None;
        for &t in types {
            if t == SqlType::Null { continue; }
            acc = match acc {
                None => Some(t),
                Some(prev) => Some(prev.common_type(t).ok_or_else(|| {
                    self.state.err(SqlErrorCode::DatatypeMismatch, format!("incompatible types {prev} and {t} in {ctx}"), span)
                })?),
            };
        }
        Ok(acc)
    }
}

#[allow(clippy::too_many_arguments)]
fn bind_select(
    state: &mut BindState<'_>,
    stmt: SelectStmt,
    order_items: Vec<OrderByItem>,
    offset_expr: Option<Expr>,
    limit_clause: Option<LimitClause>,
    outer_scopes: &[FromScope],
    ctes: &[CteBinding],
    in_progress_ctes: &[String],
) -> Result<BoundSelect, SqlError> {
    let (from, scope) = bind_from_list(state, stmt.from, ctes, in_progress_ctes)?;
    let has_from = from.is_some();

    let mut binder = ExprBinder {
        state,
        local_scope: has_from.then_some(&scope),
        outer_scopes,
        ctes,
        in_progress_ctes,
        aggregates: Vec::new(),
        windows: Vec::new(),
        named_windows: &stmt.windows,
        allow_aggregates: true,
        allow_windows: true,
        in_aggregate_arg: false,
    };

    let mut projection = Vec::new();
    let mut fields = Vec::new();
    let mut expr_idx = 0usize;

    for item in stmt.projection {
        match item {
            SelectItem::Wildcard { qualifier, span } => {
                if !has_from {
                    return Err(binder.state.err(SqlErrorCode::UndefinedTable, "SELECT * with no tables specified is not valid", span));
                }
                match qualifier {
                    None => {
                        for &ord in &scope.star_order {
                            let c = &scope.cols[ord];
                            projection.push(BoundExpr::ColumnRef { ordinal: ord, data_type: c.data_type });
                            fields.push(SqlField {
                                name: c.name.clone(),
                                data_type: c.data_type,
                                nullable: c.nullable,
                                origin_table: c.origin_table.clone(),
                                origin_column: c.origin_column.clone(),
                            });
                            expr_idx += 1;
                        }
                    }
                    Some(q) => {
                        if !scope.has_alias(&q.value) {
                            return Err(binder.state.err(
                                SqlErrorCode::UndefinedTable,
                                format!("missing FROM-clause entry for table '{}'", q.value),
                                q.span,
                            ));
                        }
                        for (ord, c) in scope.cols.iter().enumerate() {
                            if c.qualifier.as_deref() == Some(q.value.as_str()) {
                                projection.push(BoundExpr::ColumnRef { ordinal: ord, data_type: c.data_type });
                                fields.push(SqlField {
                                    name: c.name.clone(),
                                    data_type: c.data_type,
                                    nullable: c.nullable,
                                    origin_table: c.origin_table.clone(),
                                    origin_column: c.origin_column.clone(),
                                });
                                expr_idx += 1;
                            }
                        }
                    }
                }
            }
            SelectItem::Expr { expr, alias, .. } => {
                expr_idx += 1;
                let bound = binder.bind_expr(*expr, None)?;
                let (data_type, nullable, origin_table, origin_column, default_name) = match &bound {
                    BoundExpr::ColumnRef { ordinal, data_type } => {
                        let c = &scope.cols[*ordinal];
                        (*data_type, c.nullable, c.origin_table.clone(), c.origin_column.clone(), c.name.clone())
                    }
                    BoundExpr::Literal { value: SqlValue::Null, .. } => (SqlType::Null, true, None, None, format!("expr_{expr_idx}")),
                    BoundExpr::Literal { data_type, .. } => (*data_type, false, None, None, format!("expr_{expr_idx}")),
                    BoundExpr::Param { data_type, .. } => (*data_type, true, None, None, format!("expr_{expr_idx}")),
                    BoundExpr::AggregateRef { index, data_type } => {
                        let nullable = !matches!(binder.aggregates[*index].kind, AggKind::CountStar | AggKind::Count);
                        (*data_type, nullable, None, None, format!("expr_{expr_idx}"))
                    }
                    BoundExpr::WindowRef { index, data_type } => {
                        let nullable = !matches!(
                            binder.windows[*index].kind,
                            BoundWindowKind::RowNumber
                                | BoundWindowKind::Rank
                                | BoundWindowKind::DenseRank
                                | BoundWindowKind::PercentRank
                                | BoundWindowKind::CumeDist
                                | BoundWindowKind::Ntile(_)
                                | BoundWindowKind::Aggregate(BoundAggregate { kind: AggKind::CountStar | AggKind::Count, .. })
                        );
                        (*data_type, nullable, None, None, format!("expr_{expr_idx}"))
                    }
                    BoundExpr::IsNull { .. } | BoundExpr::IsTruth { .. } | BoundExpr::Exists { .. } => {
                        (SqlType::Boolean, false, None, None, format!("expr_{expr_idx}"))
                    }
                    other => (other.data_type(), true, None, None, format!("expr_{expr_idx}")),
                };
                let label = alias.map_or(default_name, |a| a.value);
                projection.push(bound);
                fields.push(SqlField { name: label, data_type, nullable, origin_table, origin_column });
            }
        }
    }

    // WHERE forbids aggregates and window functions.
    binder.allow_aggregates = false;
    binder.allow_windows = false;
    let where_clause = match stmt.where_clause {
        Some(expr) => {
            let span = expr.span();
            let bound = binder.bind_expr(expr, Some(SqlType::Boolean))?;
            let ty = bound.data_type();
            if ty != SqlType::Boolean && ty != SqlType::Null {
                return Err(binder.state.err(SqlErrorCode::DatatypeMismatch, format!("argument of WHERE must be type BOOLEAN, not {ty}"), span));
            }
            Some(bound)
        }
        None => None,
    };

    // GROUP BY forbids aggregates; supports expressions, ordinals, (), GROUPING SETS, ROLLUP, CUBE.
    let mut group_by: Vec<BoundExpr> = Vec::new();
    let mut grouping_sets: Vec<Vec<usize>> = Vec::new();
    let has_group_by = !stmt.group_by.is_empty();
    let mut bind_group_expr = |binder: &mut ExprBinder<'_, '_>, gexpr: Expr| -> Result<usize, SqlError> {
        let be = if let Expr::IntLiteral { raw, negative: false, span } = &gexpr {
            let ord: usize = raw.parse().map_err(|_| {
                binder.state.err(SqlErrorCode::InvalidParameterValue, "invalid GROUP BY ordinal", *span)
            })?;
            if ord == 0 || ord > projection.len() {
                return Err(binder.state.err(SqlErrorCode::InvalidParameterValue, format!("GROUP BY position {ord} is not in select list"), *span));
            }
            let target = projection[ord - 1].clone();
            if contains_aggregate(&target) {
                return Err(binder.state.err(SqlErrorCode::GroupingError, "aggregate functions are not allowed in GROUP BY", *span));
            }
            target
        } else {
            binder.bind_expr(gexpr, None)?
        };
        if let Some(pos) = group_by.iter().position(|existing| existing == &be) {
            Ok(pos)
        } else {
            let pos = group_by.len();
            group_by.push(be);
            Ok(pos)
        }
    };
    if has_group_by {
        let mut factor_sets: Vec<Vec<Vec<usize>>> = Vec::new();
        for gitem in stmt.group_by {
            match gitem {
                GroupByItem::Expr(e) => {
                    let idx = bind_group_expr(&mut binder, *e)?;
                    factor_sets.push(vec![vec![idx]]);
                }
                GroupByItem::Empty => {
                    factor_sets.push(vec![Vec::new()]);
                }
                GroupByItem::GroupingSets(sets) => {
                    let mut out = Vec::with_capacity(sets.len());
                    for s in sets {
                        let mut idxs = Vec::with_capacity(s.len());
                        for e in s {
                            idxs.push(bind_group_expr(&mut binder, e)?);
                        }
                        out.push(idxs);
                    }
                    factor_sets.push(out);
                }
                GroupByItem::Rollup(elems) => {
                    let mut idxs = Vec::with_capacity(elems.len());
                    for e in elems {
                        idxs.push(bind_group_expr(&mut binder, e)?);
                    }
                    let mut out = Vec::with_capacity(idxs.len() + 1);
                    for len in (0..=idxs.len()).rev() {
                        out.push(idxs[..len].to_vec());
                    }
                    factor_sets.push(out);
                }
                GroupByItem::Cube(elems) => {
                    let mut idxs = Vec::with_capacity(elems.len());
                    for e in elems {
                        idxs.push(bind_group_expr(&mut binder, e)?);
                    }
                    let n = idxs.len();
                    if n > 12 {
                        return Err(binder.state.err(SqlErrorCode::ProgramLimitExceeded, "CUBE exceeds 4096 grouping sets", stmt.span));
                    }
                    let mut out = Vec::with_capacity(1usize << n);
                    for mask in 0..(1usize << n) {
                        let mut sub = Vec::new();
                        for (bit, &idx) in idxs.iter().enumerate() {
                            if (mask & (1usize << bit)) != 0 {
                                sub.push(idx);
                            }
                        }
                        out.push(sub);
                    }
                    factor_sets.push(out);
                }
            }
        }
        // Cartesian product of factor_sets into grouping_sets.
        grouping_sets.push(Vec::new());
        for factor in factor_sets {
            if grouping_sets.len().saturating_mul(factor.len()) > 4096 {
                return Err(binder.state.err(SqlErrorCode::ProgramLimitExceeded, "too many grouping sets", stmt.span));
            }
            let mut next = Vec::with_capacity(grouping_sets.len() * factor.len());
            for cur in &grouping_sets {
                for add in &factor {
                    let mut merged = cur.clone();
                    for &idx in add {
                        if !merged.contains(&idx) {
                            merged.push(idx);
                        }
                    }
                    next.push(merged);
                }
            }
            grouping_sets = next;
        }
    }

    // HAVING allows aggregates (still forbids windows).
    binder.allow_aggregates = true;
    binder.allow_windows = false;
    let mut having = match stmt.having {
        Some(expr) => {
            let span = expr.span();
            let bound = binder.bind_expr(expr, Some(SqlType::Boolean))?;
            let ty = bound.data_type();
            if ty != SqlType::Boolean && ty != SqlType::Null {
                return Err(binder.state.err(SqlErrorCode::DatatypeMismatch, format!("argument of HAVING must be type BOOLEAN, not {ty}"), span));
            }
            Some(bound)
        }
        None => None,
    };

    // QUALIFY allows both aggregates and window functions!
    binder.allow_windows = true;
    let mut qualify = match stmt.qualify {
        Some(expr) => {
            let span = expr.span();
            let bound = binder.bind_expr(expr, Some(SqlType::Boolean))?;
            let ty = bound.data_type();
            if ty != SqlType::Boolean && ty != SqlType::Null {
                return Err(binder.state.err(SqlErrorCode::DatatypeMismatch, format!("argument of QUALIFY must be type BOOLEAN, not {ty}"), span));
            }
            Some(bound)
        }
        None => None,
    };

    let is_grouped = has_group_by || !binder.aggregates.is_empty() || having.is_some();

    let col_name_lookup = |ord: usize| -> String {
        scope.cols.get(ord).map_or_else(|| format!("#{ord}"), |c| c.name.clone())
    };
    if is_grouped {
        let mut rewritten_proj = Vec::with_capacity(projection.len());
        for p in projection {
            rewritten_proj.push(rewrite_grouped_expr(p, &group_by, col_name_lookup)?);
        }
        projection = rewritten_proj;
        if let Some(h) = having {
            having = Some(rewrite_grouped_expr(h, &group_by, col_name_lookup)?);
        }
        if let Some(q) = qualify {
            qualify = Some(rewrite_grouped_expr(q, &group_by, col_name_lookup)?);
        }
        for w in &mut binder.windows {
            rewrite_grouped_window(w, &group_by, col_name_lookup)?;
        }
    }

    // ORDER BY allows windows too.
    binder.allow_windows = true;
    let mut order_by = Vec::with_capacity(order_items.len());
    for item in order_items {
        let be = if let Expr::IntLiteral { raw, negative: false, span } = &item.expr {
            let ord: usize = raw.parse().map_err(|_| {
                binder.state.err(SqlErrorCode::InvalidParameterValue, "invalid ORDER BY ordinal", *span)
            })?;
            if ord == 0 || ord > projection.len() {
                return Err(binder.state.err(SqlErrorCode::InvalidParameterValue, format!("ORDER BY position {ord} is not in select list"), *span));
            }
            BoundExpr::ProjectionRef { index: ord - 1, data_type: fields[ord - 1].data_type }
        } else if let Expr::Column { parts, span } = &item.expr
            && parts.len() == 1
        {
            let name = &parts[0].value;
            let alias_matches: Vec<usize> = fields.iter().enumerate().filter(|(_, f)| &f.name == name).map(|(i, _)| i).collect();
            if alias_matches.len() > 1 {
                return Err(binder.state.err(SqlErrorCode::AmbiguousColumn, format!("ORDER BY '{name}' is ambiguous"), *span));
            } else if alias_matches.len() == 1 {
                let idx = alias_matches[0];
                BoundExpr::ProjectionRef { index: idx, data_type: fields[idx].data_type }
            } else {
                let bound = binder.bind_expr(item.expr, None)?;
                if is_grouped { rewrite_grouped_expr(bound, &group_by, col_name_lookup)? } else { bound }
            }
        } else {
            let bound = binder.bind_expr(item.expr, None)?;
            if is_grouped { rewrite_grouped_expr(bound, &group_by, col_name_lookup)? } else { bound }
        };
        if stmt.distinct && !matches!(be, BoundExpr::ProjectionRef { .. }) {
            let is_projected = projection.iter().any(|p| p == &be);
            if !is_projected {
                return Err(binder.state.err(
                    SqlErrorCode::GroupingError,
                    "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                    item.span,
                ));
            }
        }
        order_by.push(BoundOrderBy { expr: be, desc: item.desc, nulls_first: item.nulls_first });
    }

    binder.allow_aggregates = false;
    binder.allow_windows = false;
    let offset = match offset_expr {
        Some(expr) => {
            let span = expr.span();
            let be = binder.bind_expr(expr, Some(SqlType::BigInt)).map_err(|e| {
                if e.code() == SqlErrorCode::NumericValueOutOfRange {
                    SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, e.message())
                } else { e }
            })?;
            let ty = be.data_type();
            if !ty.is_integer() && ty != SqlType::Null {
                return Err(binder.state.err(SqlErrorCode::InvalidParameterValue, format!("OFFSET must be an integer, not {ty}"), span));
            }
            Some(be)
        }
        None => None,
    };
    let limit = match limit_clause {
        Some(lim) => {
            if lim.with_ties && order_by.is_empty() {
                return Err(binder.state.err(SqlErrorCode::SyntaxError, "FETCH ... WITH TIES requires an ORDER BY clause", lim.span));
            }
            let cspan = lim.count.span();
            let count = binder.bind_expr(lim.count, Some(SqlType::BigInt)).map_err(|e| {
                if e.code() == SqlErrorCode::NumericValueOutOfRange {
                    SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, e.message())
                } else { e }
            })?;
            let ty = count.data_type();
            if !ty.is_integer() && ty != SqlType::Null {
                return Err(binder.state.err(SqlErrorCode::InvalidParameterValue, format!("LIMIT/FETCH must be an integer, not {ty}"), cspan));
            }
            Some(BoundLimit { count, with_ties: lim.with_ties })
        }
        None => None,
    };

    let aggregates = binder.aggregates;
    let windows = binder.windows;
    Ok(BoundSelect {
        distinct: stmt.distinct,
        from,
        projection,
        where_clause,
        group_by,
        grouping_sets,
        aggregates,
        windows,
        having,
        qualify,
        order_by,
        offset,
        limit,
        is_grouped,
        fields,
    })
}

fn rewrite_grouped_expr(
    expr: BoundExpr,
    group_keys: &[BoundExpr],
    col_name_lookup: impl Fn(usize) -> String + Copy,
) -> Result<BoundExpr, SqlError> {
    if let Some(pos) = group_keys.iter().position(|gk| gk == &expr) {
        let data_type = expr.data_type();
        return Ok(BoundExpr::GroupKeyRef { index: pos, data_type });
    }
    match expr {
        BoundExpr::AggregateRef { .. }
        | BoundExpr::WindowRef { .. }
        | BoundExpr::GroupKeyRef { .. }
        | BoundExpr::ProjectionRef { .. }
        | BoundExpr::OuterRef { .. }
        | BoundExpr::OuterGroupKeyRef { .. }
        | BoundExpr::Literal { .. }
        | BoundExpr::CurrentDate
        | BoundExpr::CurrentTimestamp
        | BoundExpr::Param { .. } => Ok(expr),
        BoundExpr::ColumnRef { ordinal, .. } => Err(SqlError::new(
            SqlErrorCode::GroupingError,
            SqlErrorPhase::Bind,
            format!(
                "column '{}' must appear in the GROUP BY clause or be used in an aggregate function",
                col_name_lookup(ordinal)
            ),
        )),
        BoundExpr::Row { items } => Ok(BoundExpr::Row {
            items: items.into_iter().map(|i| rewrite_grouped_expr(i, group_keys, col_name_lookup)).collect::<Result<_, _>>()?,
        }),
        BoundExpr::Exists { mut query } => {
            rewrite_query_outer_refs(&mut query, 0, group_keys, col_name_lookup)?;
            Ok(BoundExpr::Exists { query })
        }
        BoundExpr::ScalarSubquery { mut query, data_type } => {
            rewrite_query_outer_refs(&mut query, 0, group_keys, col_name_lookup)?;
            Ok(BoundExpr::ScalarSubquery { query, data_type })
        }
        BoundExpr::InSubquery { expr, mut query, negated, compare_types } => {
            let e = rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?;
            rewrite_query_outer_refs(&mut query, 0, group_keys, col_name_lookup)?;
            Ok(BoundExpr::InSubquery { expr: Box::new(e), query, negated, compare_types })
        }
        BoundExpr::QuantifiedCompare { op, quantifier, expr, mut query, compare_type } => {
            let e = rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?;
            rewrite_query_outer_refs(&mut query, 0, group_keys, col_name_lookup)?;
            Ok(BoundExpr::QuantifiedCompare { op, quantifier, expr: Box::new(e), query, compare_type })
        }
        BoundExpr::Unary { op, expr, data_type } => Ok(BoundExpr::Unary {
            op,
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            data_type,
        }),
        BoundExpr::Binary { op, left, right, data_type, compare_type } => Ok(BoundExpr::Binary {
            op,
            left: Box::new(rewrite_grouped_expr(*left, group_keys, col_name_lookup)?),
            right: Box::new(rewrite_grouped_expr(*right, group_keys, col_name_lookup)?),
            data_type,
            compare_type,
        }),
        BoundExpr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            negated,
        }),
        BoundExpr::IsTruth { expr, test, negated } => Ok(BoundExpr::IsTruth {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            test,
            negated,
        }),
        BoundExpr::Between { expr, low, high, negated, compare_type } => Ok(BoundExpr::Between {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            low: Box::new(rewrite_grouped_expr(*low, group_keys, col_name_lookup)?),
            high: Box::new(rewrite_grouped_expr(*high, group_keys, col_name_lookup)?),
            negated,
            compare_type,
        }),
        BoundExpr::InList { expr, list, negated, compare_type } => Ok(BoundExpr::InList {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            list: list.into_iter().map(|i| rewrite_grouped_expr(i, group_keys, col_name_lookup)).collect::<Result<_, _>>()?,
            negated,
            compare_type,
        }),
        BoundExpr::Like { expr, pattern, escape, negated } => Ok(BoundExpr::Like {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            pattern: Box::new(rewrite_grouped_expr(*pattern, group_keys, col_name_lookup)?),
            escape: match escape { Some(x) => Some(Box::new(rewrite_grouped_expr(*x, group_keys, col_name_lookup)?)), None => None },
            negated,
        }),
        BoundExpr::Cast { expr, target, time_precision } => Ok(BoundExpr::Cast {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            target,
            time_precision,
        }),
        BoundExpr::AtTimeZone { expr, zone, data_type } => Ok(BoundExpr::AtTimeZone {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            zone: Box::new(rewrite_grouped_expr(*zone, group_keys, col_name_lookup)?),
            data_type,
        }),
        BoundExpr::Case { operand, whens, else_expr, data_type, cmp_type } => {
            let op = match operand { Some(x) => Some(Box::new(rewrite_grouped_expr(*x, group_keys, col_name_lookup)?)), None => None };
            let mut bw = Vec::with_capacity(whens.len());
            for (w, t) in whens {
                bw.push((rewrite_grouped_expr(w, group_keys, col_name_lookup)?, rewrite_grouped_expr(t, group_keys, col_name_lookup)?));
            }
            let be = match else_expr { Some(x) => Some(Box::new(rewrite_grouped_expr(*x, group_keys, col_name_lookup)?)), None => None };
            Ok(BoundExpr::Case { operand: op, whens: bw, else_expr: be, data_type, cmp_type })
        }
        BoundExpr::Coalesce { args, data_type } => Ok(BoundExpr::Coalesce {
            args: args.into_iter().map(|a| rewrite_grouped_expr(a, group_keys, col_name_lookup)).collect::<Result<_, _>>()?,
            data_type,
        }),
        BoundExpr::NullIf { left, right, data_type, compare_type } => Ok(BoundExpr::NullIf {
            left: Box::new(rewrite_grouped_expr(*left, group_keys, col_name_lookup)?),
            right: Box::new(rewrite_grouped_expr(*right, group_keys, col_name_lookup)?),
            data_type,
            compare_type,
        }),
        BoundExpr::Extract { field, expr } => Ok(BoundExpr::Extract {
            field,
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
        }),
        BoundExpr::ArrayLiteral { items, elem_type } => Ok(BoundExpr::ArrayLiteral {
            items: items.into_iter().map(|i| rewrite_grouped_expr(i, group_keys, col_name_lookup)).collect::<Result<_, _>>()?,
            elem_type,
        }),
        BoundExpr::Subscript { expr, index, data_type } => Ok(BoundExpr::Subscript {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            index: Box::new(rewrite_grouped_expr(*index, group_keys, col_name_lookup)?),
            data_type,
        }),
        BoundExpr::IsJson { expr, negated } => Ok(BoundExpr::IsJson {
            expr: Box::new(rewrite_grouped_expr(*expr, group_keys, col_name_lookup)?),
            negated,
        }),
        BoundExpr::JsonValue { doc, path, returning } => Ok(BoundExpr::JsonValue {
            doc: Box::new(rewrite_grouped_expr(*doc, group_keys, col_name_lookup)?),
            path: Box::new(rewrite_grouped_expr(*path, group_keys, col_name_lookup)?),
            returning,
        }),
        BoundExpr::Overlaps { left, right } => Ok(BoundExpr::Overlaps {
            left: Box::new(rewrite_grouped_expr(*left, group_keys, col_name_lookup)?),
            right: Box::new(rewrite_grouped_expr(*right, group_keys, col_name_lookup)?),
        }),
        BoundExpr::FunctionCall { name, args, data_type } => Ok(BoundExpr::FunctionCall {
            name,
            args: args.into_iter().map(|a| rewrite_grouped_expr(a, group_keys, col_name_lookup)).collect::<Result<_, _>>()?,
            data_type,
        }),
    }
}

fn rewrite_grouped_window(
    w: &mut BoundWindow,
    group_keys: &[BoundExpr],
    col_name_lookup: impl Fn(usize) -> String + Copy,
) -> Result<(), SqlError> {
    for p in &mut w.partition_by {
        let taken = std::mem::replace(p, BoundExpr::CurrentDate);
        *p = rewrite_grouped_expr(taken, group_keys, col_name_lookup)?;
    }
    for o in &mut w.order_by {
        let taken = std::mem::replace(&mut o.expr, BoundExpr::CurrentDate);
        o.expr = rewrite_grouped_expr(taken, group_keys, col_name_lookup)?;
    }
    match &mut w.kind {
        BoundWindowKind::Ntile(e) | BoundWindowKind::FirstValue(e) | BoundWindowKind::LastValue(e) => {
            let taken = std::mem::replace(e, BoundExpr::CurrentDate);
            *e = rewrite_grouped_expr(taken, group_keys, col_name_lookup)?;
        }
        BoundWindowKind::Lag { expr, offset, default, .. } | BoundWindowKind::Lead { expr, offset, default, .. } => {
            let taken = std::mem::replace(expr, BoundExpr::CurrentDate);
            *expr = rewrite_grouped_expr(taken, group_keys, col_name_lookup)?;
            if let Some(o) = offset {
                let t = std::mem::replace(o, BoundExpr::CurrentDate);
                *o = rewrite_grouped_expr(t, group_keys, col_name_lookup)?;
            }
            if let Some(d) = default {
                let t = std::mem::replace(d, BoundExpr::CurrentDate);
                *d = rewrite_grouped_expr(t, group_keys, col_name_lookup)?;
            }
        }
        BoundWindowKind::NthValue { expr, n } => {
            let t1 = std::mem::replace(expr, BoundExpr::CurrentDate);
            *expr = rewrite_grouped_expr(t1, group_keys, col_name_lookup)?;
            let t2 = std::mem::replace(n, BoundExpr::CurrentDate);
            *n = rewrite_grouped_expr(t2, group_keys, col_name_lookup)?;
        }
        BoundWindowKind::Aggregate(a) => {
            if let Some(arg) = &mut a.arg {
                let t = std::mem::replace(arg, BoundExpr::CurrentDate);
                *arg = rewrite_grouped_expr(t, group_keys, col_name_lookup)?;
            }
            if let Some(f) = &mut a.filter {
                let t = std::mem::replace(f, BoundExpr::CurrentDate);
                *f = rewrite_grouped_expr(t, group_keys, col_name_lookup)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn check_nonneg_literal_offset(expr: &BoundExpr, span: Span, source_sql: &str) -> Result<(), SqlError> {
    if let BoundExpr::Literal { value, .. } = expr {
        let bad = match value {
            SqlValue::Null => true,
            SqlValue::SmallInt(n) => *n < 0,
            SqlValue::Integer(n) => *n < 0,
            SqlValue::BigInt(n) => *n < 0,
            SqlValue::Decimal { coeff, .. } => *coeff < 0,
            SqlValue::Real(f) => *f < 0.0 || f.is_nan(),
            SqlValue::Double(f) => *f < 0.0 || f.is_nan(),
            SqlValue::IntervalDayTime(ns) => *ns < 0,
            SqlValue::IntervalMonth(m) => *m < 0,
            _ => false,
        };
        if bad {
            return Err(SqlError::new(
                SqlErrorCode::WindowingError,
                SqlErrorPhase::Bind,
                "frame offset must not be negative or NULL",
            )
            .at(span, source_sql));
        }
    }
    Ok(())
}

fn validate_frame_bounds(
    start: &BoundFrameBound,
    end: &BoundFrameBound,
    span: Span,
    source_sql: &str,
) -> Result<(), SqlError> {
    use BoundFrameBound::*;
    let invalid = matches!(start, UnboundedFollowing)
        || matches!(end, UnboundedPreceding)
        || matches!((start, end), (CurrentRow, Preceding(_)) | (Following(_), Preceding(_) | CurrentRow));
    if invalid {
        return Err(SqlError::new(
            SqlErrorCode::WindowingError,
            SqlErrorPhase::Bind,
            "invalid window frame start/end ordering",
        )
        .at(span, source_sql));
    }
    Ok(())
}

fn rewrite_query_outer_refs(
    query: &mut BoundQuery,
    target_depth: usize,
    group_keys: &[BoundExpr],
    col_name_lookup: impl Fn(usize) -> String + Copy,
) -> Result<(), SqlError> {
    for cte in &mut query.with {
        rewrite_query_outer_refs(&mut cte.query, target_depth, group_keys, col_name_lookup)?;
    }
    rewrite_set_expr_outer_refs(&mut query.body, target_depth, group_keys, col_name_lookup)?;
    for o in &mut query.order_by {
        rewrite_expr_outer_refs(&mut o.expr, target_depth, group_keys, col_name_lookup)?;
    }
    Ok(())
}

fn rewrite_set_expr_outer_refs(
    body: &mut BoundSetExpr,
    target_depth: usize,
    group_keys: &[BoundExpr],
    col_name_lookup: impl Fn(usize) -> String + Copy,
) -> Result<(), SqlError> {
    match body {
        BoundSetExpr::Select(s) => {
            for p in &mut s.projection { rewrite_expr_outer_refs(p, target_depth, group_keys, col_name_lookup)?; }
            if let Some(w) = &mut s.where_clause { rewrite_expr_outer_refs(w, target_depth, group_keys, col_name_lookup)?; }
            for g in &mut s.group_by { rewrite_expr_outer_refs(g, target_depth, group_keys, col_name_lookup)?; }
            for a in &mut s.aggregates {
                if let Some(arg) = &mut a.arg { rewrite_expr_outer_refs(arg, target_depth, group_keys, col_name_lookup)?; }
                if let Some(f) = &mut a.filter { rewrite_expr_outer_refs(f, target_depth, group_keys, col_name_lookup)?; }
            }
            if let Some(q) = &mut s.qualify { rewrite_expr_outer_refs(q, target_depth, group_keys, col_name_lookup)?; }
            if let Some(h) = &mut s.having { rewrite_expr_outer_refs(h, target_depth, group_keys, col_name_lookup)?; }
            for o in &mut s.order_by { rewrite_expr_outer_refs(&mut o.expr, target_depth, group_keys, col_name_lookup)?; }
        }
        BoundSetExpr::Values(v) => {
            for row in &mut v.rows {
                for cell in row { rewrite_expr_outer_refs(cell, target_depth, group_keys, col_name_lookup)?; }
            }
        }
        BoundSetExpr::SetOp { left, right, .. } => {
            rewrite_set_expr_outer_refs(left, target_depth, group_keys, col_name_lookup)?;
            rewrite_set_expr_outer_refs(right, target_depth, group_keys, col_name_lookup)?;
        }
        BoundSetExpr::Parenthesized(q) => rewrite_query_outer_refs(q, target_depth, group_keys, col_name_lookup)?,
    }
    Ok(())
}

fn rewrite_expr_outer_refs(
    expr: &mut BoundExpr,
    target_depth: usize,
    group_keys: &[BoundExpr],
    col_name_lookup: impl Fn(usize) -> String + Copy,
) -> Result<(), SqlError> {
    match expr {
        BoundExpr::OuterRef { depth, ordinal, data_type } if *depth == target_depth => {
            let probe = BoundExpr::ColumnRef { ordinal: *ordinal, data_type: *data_type };
            if let Some(gidx) = group_keys.iter().position(|gk| gk == &probe) {
                *expr = BoundExpr::OuterGroupKeyRef { depth: *depth, index: gidx, data_type: *data_type };
                return Ok(());
            }
            return Err(SqlError::new(
                SqlErrorCode::GroupingError,
                SqlErrorPhase::Bind,
                format!("outer column '{}' must appear in GROUP BY clause", col_name_lookup(*ordinal)),
            ));
        }
        BoundExpr::Exists { query } | BoundExpr::ScalarSubquery { query, .. } => {
            rewrite_query_outer_refs(query, target_depth + 1, group_keys, col_name_lookup)?;
        }
        BoundExpr::InSubquery { expr, query, .. } | BoundExpr::QuantifiedCompare { expr, query, .. } => {
            rewrite_expr_outer_refs(expr, target_depth, group_keys, col_name_lookup)?;
            rewrite_query_outer_refs(query, target_depth + 1, group_keys, col_name_lookup)?;
        }
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } | BoundExpr::IsTruth { expr, .. } | BoundExpr::Cast { expr, .. } | BoundExpr::Extract { expr, .. } => {
            rewrite_expr_outer_refs(expr, target_depth, group_keys, col_name_lookup)?;
        }
        BoundExpr::Binary { left, right, .. }
        | BoundExpr::NullIf { left, right, .. }
        | BoundExpr::AtTimeZone { expr: left, zone: right, .. } => {
            rewrite_expr_outer_refs(left, target_depth, group_keys, col_name_lookup)?;
            rewrite_expr_outer_refs(right, target_depth, group_keys, col_name_lookup)?;
        }
        BoundExpr::Between { expr, low, high, .. } => {
            rewrite_expr_outer_refs(expr, target_depth, group_keys, col_name_lookup)?;
            rewrite_expr_outer_refs(low, target_depth, group_keys, col_name_lookup)?;
            rewrite_expr_outer_refs(high, target_depth, group_keys, col_name_lookup)?;
        }
        BoundExpr::InList { expr, list, .. } => {
            rewrite_expr_outer_refs(expr, target_depth, group_keys, col_name_lookup)?;
            for i in list { rewrite_expr_outer_refs(i, target_depth, group_keys, col_name_lookup)?; }
        }
        BoundExpr::Like { expr, pattern, escape, .. } => {
            rewrite_expr_outer_refs(expr, target_depth, group_keys, col_name_lookup)?;
            rewrite_expr_outer_refs(pattern, target_depth, group_keys, col_name_lookup)?;
            if let Some(esc) = escape { rewrite_expr_outer_refs(esc, target_depth, group_keys, col_name_lookup)?; }
        }
        BoundExpr::Case { operand, whens, else_expr, .. } => {
            if let Some(op) = operand { rewrite_expr_outer_refs(op, target_depth, group_keys, col_name_lookup)?; }
            for (w, t) in whens {
                rewrite_expr_outer_refs(w, target_depth, group_keys, col_name_lookup)?;
                rewrite_expr_outer_refs(t, target_depth, group_keys, col_name_lookup)?;
            }
            if let Some(e) = else_expr { rewrite_expr_outer_refs(e, target_depth, group_keys, col_name_lookup)?; }
        }
        BoundExpr::Row { items } | BoundExpr::Coalesce { args: items, .. } | BoundExpr::FunctionCall { args: items, .. } => {
            for i in items { rewrite_expr_outer_refs(i, target_depth, group_keys, col_name_lookup)?; }
        }
        _ => {}
    }
    Ok(())
}

fn contains_aggregate(expr: &BoundExpr) -> bool {
    match expr {
        BoundExpr::AggregateRef { .. } => true,
        BoundExpr::Unary { expr, .. } | BoundExpr::IsNull { expr, .. } | BoundExpr::IsTruth { expr, .. } | BoundExpr::Cast { expr, .. } | BoundExpr::Extract { expr, .. } => contains_aggregate(expr),
        BoundExpr::Binary { left, right, .. } | BoundExpr::NullIf { left, right, .. } => contains_aggregate(left) || contains_aggregate(right),
        BoundExpr::Between { expr, low, high, .. } => contains_aggregate(expr) || contains_aggregate(low) || contains_aggregate(high),
        BoundExpr::InList { expr, list, .. } => contains_aggregate(expr) || list.iter().any(contains_aggregate),
        BoundExpr::Like { expr, pattern, escape, .. } => contains_aggregate(expr) || contains_aggregate(pattern) || escape.as_deref().is_some_and(contains_aggregate),
        BoundExpr::Case { operand, whens, else_expr, .. } => operand.as_deref().is_some_and(contains_aggregate) || whens.iter().any(|(w, t)| contains_aggregate(w) || contains_aggregate(t)) || else_expr.as_deref().is_some_and(contains_aggregate),
        BoundExpr::Row { items } | BoundExpr::Coalesce { args: items, .. } | BoundExpr::FunctionCall { args: items, .. } => items.iter().any(contains_aggregate),
        _ => false,
    }
}

fn fill_query_params(query: &mut BoundQuery, param_types: &[SqlType]) {
    for cte in &mut query.with {
        fill_query_params(&mut cte.query, param_types);
        if let Some(rec) = &mut cte.recursive {
            fill_set_expr_params(&mut rec.base, param_types);
            fill_set_expr_params(&mut rec.step, param_types);
        }
    }
    fill_set_expr_params(&mut query.body, param_types);
    for o in &mut query.order_by { fill_param_types(&mut o.expr, param_types); }
    if let Some(off) = &mut query.offset { fill_param_types(off, param_types); }
    if let Some(lim) = &mut query.limit { fill_param_types(&mut lim.count, param_types); }
}

fn fill_set_expr_params(body: &mut BoundSetExpr, param_types: &[SqlType]) {
    match body {
        BoundSetExpr::Select(s) => {
            if let Some(from) = &mut s.from { fill_from_params(from, param_types); }
            for (p, field) in s.projection.iter_mut().zip(s.fields.iter_mut()) {
                fill_param_types(p, param_types);
                if field.data_type == SqlType::Null { field.data_type = p.data_type(); }
            }
            if let Some(w) = &mut s.where_clause { fill_param_types(w, param_types); }
            for g in &mut s.group_by { fill_param_types(g, param_types); }
            for a in &mut s.aggregates {
                if let Some(arg) = &mut a.arg { fill_param_types(arg, param_types); }
                if let Some(f) = &mut a.filter { fill_param_types(f, param_types); }
            }
            if let Some(q) = &mut s.qualify { fill_param_types(q, param_types); }
            if let Some(h) = &mut s.having { fill_param_types(h, param_types); }
            for o in &mut s.order_by { fill_param_types(&mut o.expr, param_types); }
            if let Some(off) = &mut s.offset { fill_param_types(off, param_types); }
            if let Some(lim) = &mut s.limit { fill_param_types(&mut lim.count, param_types); }
        }
        BoundSetExpr::Values(v) => {
            for row in &mut v.rows {
                for cell in row { fill_param_types(cell, param_types); }
            }
        }
        BoundSetExpr::SetOp { left, right, .. } => {
            fill_set_expr_params(left, param_types);
            fill_set_expr_params(right, param_types);
        }
        BoundSetExpr::Parenthesized(q) => fill_query_params(q, param_types),
    }
}

fn fill_from_params(from: &mut BoundFrom, param_types: &[SqlType]) {
    match from {
        BoundFrom::Derived { query, .. } => fill_query_params(query, param_types),
        BoundFrom::Join { left, right, condition, .. } => {
            fill_from_params(left, param_types);
            fill_from_params(right, param_types);
            if let BoundJoinCond::On(e) = condition { fill_param_types(e, param_types); }
        }
        BoundFrom::TableFunction { args, .. } => {
            for arg in args { fill_param_types(arg, param_types); }
        }
        BoundFrom::MatchRecognize { source, spec } => {
            fill_from_params(source, param_types);
            for p in &mut spec.partition_by { fill_param_types(p, param_types); }
            for o in &mut spec.order_by { fill_param_types(&mut o.expr, param_types); }
        }
        BoundFrom::BaseTable { sample: Some((pct, seed)), .. } => {
            fill_param_types(pct, param_types);
            if let Some(seed) = seed { fill_param_types(seed, param_types); }
        }
        BoundFrom::BaseTable { .. } | BoundFrom::CteRef { .. } => {}
    }
}

fn fill_param_types(expr: &mut BoundExpr, param_types: &[SqlType]) {
    match expr {
        BoundExpr::Param { index, data_type } => *data_type = param_types[*index],
        BoundExpr::Unary { expr, data_type, .. } => {
            fill_param_types(expr, param_types);
            if *data_type == SqlType::Null { *data_type = expr.data_type(); }
        }
        BoundExpr::Binary { left, right, data_type, compare_type, .. } => {
            fill_param_types(left, param_types);
            fill_param_types(right, param_types);
            if *data_type == SqlType::Null {
                *data_type = left.data_type().common_type(right.data_type()).unwrap_or(SqlType::Null);
            }
            if compare_type.is_none() && let BoundExpr::Param { index, .. } = &**left {
                *compare_type = Some(param_types[*index]);
            }
        }
        BoundExpr::Exists { query } | BoundExpr::ScalarSubquery { query, .. } => fill_query_params(query, param_types),
        BoundExpr::InSubquery { expr, query, .. } | BoundExpr::QuantifiedCompare { expr, query, .. } => {
            fill_param_types(expr, param_types);
            fill_query_params(query, param_types);
        }
        BoundExpr::IsNull { expr, .. } | BoundExpr::IsTruth { expr, .. } | BoundExpr::Cast { expr, .. } | BoundExpr::Extract { expr, .. } => fill_param_types(expr, param_types),
        BoundExpr::Between { expr, low, high, .. } => {
            fill_param_types(expr, param_types);
            fill_param_types(low, param_types);
            fill_param_types(high, param_types);
        }
        BoundExpr::InList { expr, list, .. } => {
            fill_param_types(expr, param_types);
            for item in list { fill_param_types(item, param_types); }
        }
        BoundExpr::Like { expr, pattern, escape, .. } => {
            fill_param_types(expr, param_types);
            fill_param_types(pattern, param_types);
            if let Some(esc) = escape { fill_param_types(esc, param_types); }
        }
        BoundExpr::Case { operand, whens, else_expr, .. } => {
            if let Some(op) = operand { fill_param_types(op, param_types); }
            for (w, t) in whens { fill_param_types(w, param_types); fill_param_types(t, param_types); }
            if let Some(e) = else_expr { fill_param_types(e, param_types); }
        }
        BoundExpr::Row { items } | BoundExpr::Coalesce { args: items, .. } | BoundExpr::FunctionCall { args: items, .. } => {
            for a in items { fill_param_types(a, param_types); }
        }
        BoundExpr::NullIf { left, right, .. } | BoundExpr::AtTimeZone { expr: left, zone: right, .. } => {
            fill_param_types(left, param_types);
            fill_param_types(right, param_types);
        }
        _ => {}
    }
}

/// Re-resolve and validate all base-table snapshots referenced by a prepared statement.
pub fn validate_prepared_snapshot(
    db: &Database,
    session: &SqlSession,
    prepared: &PreparedStatement,
) -> Result<StatementSnapshots, SqlError> {
    let base_tables = &prepared.schemas;
    let needs_data = prepared.bound.needs_data_scan();
    let mut snapshots = HashMap::with_capacity(base_tables.len());
    for (table_key, expected_schema) in base_tables {
        let snap_opt = if needs_data {
            session.snapshot_table(db, table_key)?
        } else {
            session.snapshot_table_schema_only(db, table_key)?
        };
        let Some(snap) = snap_opt else {
            return Err(SqlError::new(
                SqlErrorCode::UndefinedTable,
                SqlErrorPhase::Prepare,
                format!("relation '{table_key}' no longer exists"),
            ));
        };
        let actual_schema = snap.schema()?;
        if &actual_schema != expected_schema {
            return Err(SqlError::new(
                SqlErrorCode::DatatypeMismatch,
                SqlErrorPhase::Prepare,
                format!("schema changed for relation '{table_key}'"),
            ));
        }
        snapshots.insert(table_key.clone(), snap);
    }
    Ok(snapshots)
}

fn infer_mr_measure_type(expr: &Expr, source_cols: &[(String, SqlType)]) -> Option<SqlType> {
    match expr {
        Expr::FunctionCall { args, .. } => args.first().and_then(|a| infer_mr_measure_type(a, source_cols)),
        Expr::Column { parts, .. } => {
            let col_name = parts.last()?.value.as_str();
            source_cols.iter().find(|(n, _)| n == col_name).map(|(_, t)| *t)
        }
        _ => None,
    }
}

fn classify_int_literal(
    raw: &str,
    negative: bool,
    span: Span,
    source_sql: &str,
) -> Result<(SqlValue, SqlType), SqlError> {
    let text = if negative { format!("-{raw}") } else { raw.to_owned() };
    if let Ok(v) = text.parse::<i32>() {
        return Ok((SqlValue::Integer(v), SqlType::Integer));
    }
    if let Ok(v) = text.parse::<i64>() {
        return Ok((SqlValue::BigInt(v), SqlType::BigInt));
    }
    let (coeff, precision, scale) =
        decimal::parse_decimal_literal(raw, negative).map_err(|e| e.at(span, source_sql))?;
    Ok((SqlValue::Decimal { coeff, scale }, SqlType::Decimal { precision, scale }))
}
