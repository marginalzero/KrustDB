//! SQL abstract syntax tree.

use super::{error::Span, types::SqlType};

/// Normalized SQL identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ident {
    pub value: String,
    pub quoted: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    Query(Query),
    Explain { analyze: bool, query: Query },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CteSearch {
    pub depth_first: bool,
    pub by_cols: Vec<Ident>,
    pub set_col: Ident,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CteCycle {
    pub cols: Vec<Ident>,
    pub set_col: Ident,
    pub using_col: Ident,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cte {
    pub name: Ident,
    pub col_aliases: Option<Vec<Ident>>,
    pub materialized: Option<bool>,
    pub query: Box<Query>,
    pub search: Option<CteSearch>,
    pub cycle: Option<CteCycle>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub with_recursive: bool,
    pub with: Vec<Cte>,
    pub body: SetExpr,
    pub order_by: Vec<OrderByItem>,
    pub offset: Option<Expr>,
    pub limit: Option<LimitClause>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOpKind {
    Union,
    Intersect,
    Except,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetExpr {
    Select(Box<SelectStmt>),
    Values(ValuesStmt),
    SetOp {
        op: SetOpKind,
        all: bool,
        left: Box<SetExpr>,
        right: Box<SetExpr>,
        span: Span,
    },
    Parenthesized(Box<Query>),
}

impl SetExpr {
    pub fn span(&self) -> Span {
        match self {
            Self::Select(s) => s.span,
            Self::Values(v) => v.span,
            Self::SetOp { span, .. } => *span,
            Self::Parenthesized(q) => q.span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValuesStmt {
    pub rows: Vec<Vec<Expr>>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderByItem {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitClause {
    pub count: Expr,
    pub with_ties: bool,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupByItem {
    Expr(Box<Expr>),
    Empty,
    GroupingSets(Vec<Vec<Expr>>),
    Rollup(Vec<Expr>),
    Cube(Vec<Expr>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectStmt {
    pub distinct: bool,
    pub projection: Vec<SelectItem>,
    pub from: Vec<FromItem>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<GroupByItem>,
    pub having: Option<Expr>,
    pub windows: Vec<WindowDef>,
    pub qualify: Option<Expr>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowDef {
    pub name: Ident,
    pub spec: WindowSpec,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameExclude {
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowFrame {
    pub units: FrameUnits,
    pub start: FrameBound,
    pub end: FrameBound,
    pub exclude: FrameExclude,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowSpec {
    pub base_name: Option<Ident>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByItem>,
    pub frame: Option<WindowFrame>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowRef {
    Named(Ident),
    Inline(WindowSpec),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectItem {
    Wildcard {
        qualifier: Option<Ident>,
        span: Span,
    },
    Expr {
        expr: Box<Expr>,
        alias: Option<Ident>,
        span: Span,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JoinCondition {
    None,
    Natural,
    On(Box<Expr>),
    Using(Vec<Ident>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSample {
    pub percent: Box<Expr>,
    pub repeatable: Option<Box<Expr>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchRecognizeMeasure {
    pub expr: Expr,
    pub alias: Ident,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchRecognizeSpec {
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderByItem>,
    pub measures: Vec<MatchRecognizeMeasure>,
    pub pattern: Vec<Ident>,
    pub defines: Vec<(Ident, Expr)>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FromItem {
    Table(TableRef),
    Derived {
        query: Box<Query>,
        lateral: bool,
        alias: Option<Ident>,
        col_aliases: Option<Vec<Ident>>,
        span: Span,
    },
    TableFunction {
        name: String,
        args: Vec<Expr>,
        with_ordinality: bool,
        alias: Option<Ident>,
        col_aliases: Option<Vec<Ident>>,
        span: Span,
    },
    MatchRecognize {
        source: Box<FromItem>,
        spec: MatchRecognizeSpec,
        alias: Option<Ident>,
        span: Span,
    },
    Join {
        left: Box<FromItem>,
        right: Box<FromItem>,
        kind: JoinKind,
        condition: JoinCondition,
        span: Span,
    },
}

impl FromItem {
    pub fn span(&self) -> Span {
        match self {
            Self::Table(t) => t.span,
            Self::Derived { span, .. }
            | Self::TableFunction { span, .. }
            | Self::MatchRecognize { span, .. }
            | Self::Join { span, .. } => *span,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRef {
    /// 1 to 3 name parts: `[table]`, `[schema, table]`, or `[catalog, schema, table]`.
    pub parts: Vec<Ident>,
    pub sample: Option<TableSample>,
    pub alias: Option<Ident>,
    pub col_aliases: Option<Vec<Ident>>,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Pos,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    IsDistinctFrom,
    IsNotDistinctFrom,
    And,
    Or,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TruthTest {
    True,
    False,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quantifier {
    Any,
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expr {
    IntLiteral { raw: String, negative: bool, span: Span },
    DecimalLiteral { raw: String, negative: bool, span: Span },
    FloatLiteral { raw: String, negative: bool, span: Span },
    StringLiteral { value: String, span: Span },
    HexLiteral { value: Vec<u8>, span: Span },
    BoolLiteral { value: bool, span: Span },
    NullLiteral { span: Span },
    Param { index: u32, span: Span },
    Column { parts: Vec<Ident>, span: Span },
    Row { items: Vec<Expr>, span: Span },
    Unary { op: UnaryOp, expr: Box<Expr>, span: Span },
    Binary { op: BinaryOp, left: Box<Expr>, right: Box<Expr>, span: Span },
    IsNull { expr: Box<Expr>, negated: bool, span: Span },
    IsTruth { expr: Box<Expr>, test: TruthTest, negated: bool, span: Span },
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool, span: Span },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool, span: Span },
    InSubquery { expr: Box<Expr>, query: Box<Query>, negated: bool, span: Span },
    QuantifiedCompare {
        op: BinaryOp,
        quantifier: Quantifier,
        expr: Box<Expr>,
        query: Box<Query>,
        span: Span,
    },
    Exists { query: Box<Query>, span: Span },
    Subquery { query: Box<Query>, span: Span },
    Like { expr: Box<Expr>, pattern: Box<Expr>, escape: Option<Box<Expr>>, negated: bool, span: Span },
    Cast { expr: Box<Expr>, target: SqlType, time_precision: Option<u8>, span: Span },
    IntervalLiteral { raw: String, unit: String, span: Span },
    AtTimeZone { expr: Box<Expr>, zone: Box<Expr>, span: Span },
    CurrentDate { span: Span },
    CurrentTimestamp { span: Span },
    WindowCall {
        name: String,
        star: bool,
        distinct: bool,
        ignore_nulls: bool,
        args: Vec<Expr>,
        filter: Option<Box<Expr>>,
        over: WindowRef,
        span: Span,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
        span: Span,
    },
    Coalesce { args: Vec<Expr>, span: Span },
    NullIf { left: Box<Expr>, right: Box<Expr>, span: Span },
    Extract { field: String, expr: Box<Expr>, span: Span },
    Aggregate {
        name: String,
        star: bool,
        distinct: bool,
        args: Vec<Expr>,
        order_by: Vec<OrderByItem>,
        within_group: Vec<OrderByItem>,
        filter: Option<Box<Expr>>,
        span: Span,
    },
    ArrayLiteral { items: Vec<Expr>, span: Span },
    Subscript { expr: Box<Expr>, index: Box<Expr>, span: Span },
    IsJson { expr: Box<Expr>, negated: bool, span: Span },
    JsonValue { doc: Box<Expr>, path: Box<Expr>, returning: SqlType, span: Span },
    Overlaps { left: Box<Expr>, right: Box<Expr>, span: Span },
    FunctionCall { name: String, args: Vec<Expr>, span: Span },
}

impl Expr {
    pub fn span(&self) -> Span {
        match self {
            Self::IntLiteral { span, .. }
            | Self::DecimalLiteral { span, .. }
            | Self::FloatLiteral { span, .. }
            | Self::StringLiteral { span, .. }
            | Self::HexLiteral { span, .. }
            | Self::BoolLiteral { span, .. }
            | Self::NullLiteral { span }
            | Self::Param { span, .. }
            | Self::Column { span, .. }
            | Self::Row { span, .. }
            | Self::Unary { span, .. }
            | Self::Binary { span, .. }
            | Self::IsNull { span, .. }
            | Self::IsTruth { span, .. }
            | Self::Between { span, .. }
            | Self::InList { span, .. }
            | Self::InSubquery { span, .. }
            | Self::QuantifiedCompare { span, .. }
            | Self::Exists { span, .. }
            | Self::Subquery { span, .. }
            | Self::Like { span, .. }
            | Self::Cast { span, .. }
            | Self::IntervalLiteral { span, .. }
            | Self::AtTimeZone { span, .. }
            | Self::CurrentDate { span }
            | Self::CurrentTimestamp { span }
            | Self::WindowCall { span, .. }
            | Self::Case { span, .. }
            | Self::Coalesce { span, .. }
            | Self::NullIf { span, .. }
            | Self::Extract { span, .. }
            | Self::Aggregate { span, .. }
            | Self::ArrayLiteral { span, .. }
            | Self::Subscript { span, .. }
            | Self::IsJson { span, .. }
            | Self::JsonValue { span, .. }
            | Self::Overlaps { span, .. }
            | Self::FunctionCall { span, .. } => *span,
        }
    }
}
