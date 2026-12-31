//! Explicit ClickHouse migration dialect. Relations and aggregate states live
//! in process. No external service, file lookup or implicit q evaluation.
mod expr;
mod functions;
mod select;

use std::collections::{HashMap, HashSet};
use crate::Database;
use super::{
    SqlErrorCode as Code, SqlValue as V, SqlType, SqlField, SqlSession,
    lexer::{TokenKind as K, tokenize_dialect},
    tokens::{Result, Tokens, error},
    key::{SqlKey, RowKey, sort_cmp},
};

type Row = Vec<V>;
const MAX_ROWS: usize = 1_000_000;

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    qualifier: String,
}

impl Column {
    pub fn nullable(&self) -> bool { self.type_name.contains("Nullable(") }

    fn new(name: impl Into<String>, ty: impl Into<String>) -> Self {
        Self { name: name.into(), type_name: ty.into(), qualifier: String::new() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Block {
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
}

impl Block {
    fn index(&self, name: &str, table: Option<&str>) -> Result<usize> {
        let mut matches = self.columns.iter().enumerate()
            .filter(|(_, c)| c.name == name && table.is_none_or(|q| q == c.qualifier));
        let Some((i, _)) = matches.next() else {
            return Err(error(Code::UndefinedColumn, format!("unknown column {name}")));
        };
        if matches.next().is_some() { return Err(error(Code::AmbiguousColumn, "ambiguous column")); }
        Ok(i)
    }

    fn singleton() -> Self { Self { columns: vec![], rows: vec![vec![]] } }

    fn numbers(count: usize) -> Result<Self> {
        if count > MAX_ROWS { return Err(error(Code::ProgramLimitExceeded, "numbers exceeds row limit")); }
        Ok(Self {
            columns: vec![Column::new("number", "UInt64")],
            rows: (0..count).map(|i| vec![V::BigInt(i as i64)]).collect(),
        })
    }
}

#[derive(Clone, Default)]
struct Table {
    block: Block,
    replace: Option<(usize, usize)>,
}

#[derive(Clone)]
struct Capture {
    target: String,
    source: String,
    query: String,
}

#[derive(Clone, Default)]
pub struct ClickHouseSession {
    tables: HashMap<String, Table>,
    captures: Vec<Capture>,
    parameters: HashMap<String, V>,
    join_use_nulls: bool,
    transform_null_in: bool,
}

fn unsupported(message: &str) -> super::SqlError { error(Code::FeatureNotSupported, message) }
fn bad(message: &str) -> super::SqlError { error(Code::InvalidParameterValue, message) }

fn native_type(ty: &str) -> Result<SqlType> {
    match inner(ty) {
        "String" => Ok(SqlType::Varchar),
        "Int8" | "Int16" | "Int32" | "UInt8" | "UInt16" => Ok(SqlType::Integer),
        "Int64" | "UInt32" | "UInt64" => Ok(SqlType::BigInt),
        "Float64" => Ok(SqlType::Double),
        _ => Err(unsupported("unsupported column type")),
    }
}

fn inner(ty: &str) -> &str {
    ty.strip_prefix("Nullable(").and_then(|t| t.strip_suffix(')')).unwrap_or(ty)
}

fn default_value(ty: &str) -> V {
    match ty {
        "String" => V::Varchar(String::new()),
        "Float64" => V::Double(0.0),
        "UInt32" | "UInt64" | "Int64" => V::BigInt(0),
        _ if ty.starts_with("Nullable(") => V::Null,
        _ => V::Integer(0),
    }
}

impl ClickHouseSession {
    pub fn bind(&mut self, name: &str, value: V) {
        self.parameters.insert(name.to_owned(), value);
    }

    pub fn setting(&mut self, name: &str, value: i128) -> Result<()> {
        match (name, value) {
            ("join_use_nulls", 0 | 1) => self.join_use_nulls = value == 1,
            ("transform_null_in", 0 | 1) => self.transform_null_in = value == 1,
            ("max_threads", 1) => {}
            _ => return Err(unsupported("unsupported ClickHouse setting or value")),
        }
        Ok(())
    }

    /// Trusted bootstrap only. Publish all DDL and insert blocks together.
    pub fn initialize(&mut self, db: &Database, source: &str) -> Result<()> {
        let mut next = self.clone();
        let items = tokenize_dialect(source, true)?;
        for part in items[..items.len()-1].split(|t| t.kind == K::Semicolon) {
            if part.is_empty() { continue; }
            let mut p = Tokens { source, items: part };
            if p.eat("create") {
                if p.eat("materialized") {
                    p.need("view")?;
                    p.ident()?;
                    p.need("to")?;
                    let target = p.ident()?;
                    p.need("as")?;
                    let query = p.text().to_owned();
                    p.clause(&["from"]);
                    p.need("from")?;
                    let source = p.ident()?;
                    if source == target || !next.tables.contains_key(&source) || !next.tables.contains_key(&target) {
                        return Err(error(Code::UndefinedTable, "invalid materialized view source or target"));
                    }
                    next.captures.push(Capture { source, target, query });
                } else {
                    p.need("table")?;
                    let name = p.ident()?;
                    if next.tables.contains_key(&name) { return Err(error(Code::DuplicateTable, "duplicate table")); }
                    let mut t = Table::default();
                    for mut def in p.group()?.list()? {
                        let name = def.ident()?;
                        let ty = def.text();
                        native_type(ty)?;
                        t.block.columns.push(Column::new(name, ty));
                    }
                    p.need("engine")?;
                    p.take(K::Eq);
                    let engine = p.ident()?;
                    let version = match engine.as_str() {
                        "replacingmergetree" => {
                            let mut version = p.group()?;
                            let i = t.block.index(&version.ident()?, None)?;
                            version.finish()?;
                            Some(i)
                        }
                        "memory" | "mergetree" => None,
                        _ => return Err(unsupported("unsupported table engine")),
                    };
                    if p.eat("order") {
                        p.need("by")?;
                        let key = t.block.index(&p.ident()?, None)?;
                        t.replace = version.map(|v| (key, v));
                    }
                    if p.eat("sample") {
                        p.need("by")?;
                        t.block.index(&p.ident()?, None)?;
                    }
                    p.finish()?;
                    next.tables.insert(name, t);
                }
            } else if p.eat("insert") {
                p.need("into")?;
                let name = p.ident()?;
                let rows = if p.is("values") {
                    db.evaluate_sql(&mut SqlSession::new(), p.text())?.rows
                } else {
                    next.select(db, p)?.rows
                };
                let batch = next.append(&name, rows)?;
                for view in next.captures.clone().into_iter().filter(|v| v.source == name) {
                    let mut scope = next.clone();
                    scope.tables.insert(name.clone(), Table { block: batch.clone(), replace: None });
                    next.append(&view.target, scope.query(db, &view.query)?.rows)?;
                }
            } else { return Err(unsupported("unsupported bootstrap statement")); }
        }
        *self = next;
        Ok(())
    }

    fn append(&mut self, name: &str, mut rows: Vec<Row>) -> Result<Block> {
        let table = &mut self.tables.get_mut(name)
            .ok_or_else(|| error(Code::UndefinedTable, "unknown insert target"))?.block;
        if rows.len() + table.rows.len() > MAX_ROWS { return Err(error(Code::ProgramLimitExceeded, "table too large")); }
        for row in &mut rows {
            if row.len() != table.columns.len() { return Err(bad("insert width mismatch")); }
            for (v, c) in row.iter_mut().zip(&table.columns) {
                if v.is_null() && !c.nullable() { return Err(error(Code::NotNullViolation, "null value")); }
                *v = v.coerce_to(native_type(&c.type_name)?)?;
                if inner(&c.type_name).starts_with("UInt") && !v.is_null() {
                    functions::cast_integer(v, inner(&c.type_name))?;
                }
            }
        }
        table.rows.extend(rows.iter().cloned());
        Ok(Block { columns: table.columns.clone(), rows })
    }

    pub fn query(&self, db: &Database, source: &str) -> Result<Block> {
        let mut items = tokenize_dialect(source, true)?;
        items.pop();
        if items.last().is_some_and(|t| t.kind == K::Semicolon) { items.pop(); }
        let mut depth = 0i32;
        for t in &items {
            match t.kind {
                K::LParen | K::LBracket => depth += 1,
                K::RParen | K::RBracket => depth -= 1,
                K::Semicolon => return Err(error(Code::SyntaxError, "multiple statements")),
                _ => {}
            }
            if !(0..=48).contains(&depth) { return Err(bad("invalid nesting depth")); }
        }
        if depth != 0 || items.len() > 4096 { return Err(bad("unbalanced or oversized query")); }
        let mut p = Tokens { source, items: &items };
        let body = p.clause(&["settings"]);
        if p.eat("settings") {
            let mut scope = self.clone();
            for mut setting in p.list()? {
                let name = setting.ident()?;
                if !setting.take(K::Eq) { return Err(setting.syntax("expected setting value")); }
                scope.setting(&name, setting.text().parse().map_err(|_| bad("invalid setting"))?)?;
            }
            scope.select(db, body)
        } else {
            self.select(db, body)
        }
    }
}

impl ClickHouseSession {
    /// Select explicitly registered KrustDB relations for one dialect query.
    /// Re-resolve policies and q snapshots on each call. Nothing from the
    /// caller's catalog is installed in the persistent migration session.
    pub fn query_registered(&self, db: &Database, sql: &SqlSession, names: &[&str], query: &str) -> Result<Block> {
        let mut scope = self.clone();
        for &name in names {
            if scope.tables.contains_key(name) { return Err(error(Code::DuplicateTable, name)); }
            let snapshot = sql.snapshot_table(db, name)?.ok_or_else(|| error(Code::UndefinedTable, name))?;
            if snapshot.row_count() > sql.exec_options().max_rows.unwrap_or(MAX_ROWS).min(MAX_ROWS) {
                return Err(error(Code::InsufficientResources, "relation exceeds row limit"));
            }
            let mut columns = Vec::new();
            for (field, ty, nullable) in snapshot.schema()? {
                let ty = match ty {
                    SqlType::SmallInt => "Int16",
                    SqlType::Integer => "Int32",
                    SqlType::BigInt => "Int64",
                    SqlType::Double => "Float64",
                    SqlType::Varchar | SqlType::VarcharBounded(_) => "String",
                    _ => return Err(unsupported("unmapped registered column type")),
                };
                columns.push(Column::new(field, if nullable { format!("Nullable({ty})") } else { ty.into() }));
            }
            let mut rows = Vec::with_capacity(snapshot.row_count());
            for i in 0..snapshot.row_count() {
                rows.push((0..columns.len()).map(|j| snapshot.cell(i,j)).collect::<Result<_>>()?);
            }
            scope.tables.insert(name.into(), Table { block: Block { columns, rows }, replace: None });
        }
        scope.query(db, query)
    }
}
