//! Explicit, in-memory, SQL-owned tables. Each statement works on an unpublished
//! copy of the catalog. Only a validated catalog can replace the shared version.
//! A commit acknowledges visibility in this process, never persistence to disk.
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex},
};

use crate::Database;
use super::{
    SqlErrorCode as Code, SqlField, SqlResult, SqlSession, SqlValue as V,
    RegisteredEntry, RegisteredSource, NativeTable, key::{RowKey, SqlKey},
    lexer::TokenKind as K, parser::column_type, tokens::{Tokens, Result, error, quote, statement},
};

type Row = Vec<V>;

#[derive(Clone, Default)]
struct Catalog {
    tables: BTreeMap<String, Arc<Table>>,
    views: Vec<(String, String)>,
    indexes: BTreeMap<String, Index>,
}

#[derive(Clone)]
struct Index {
    table: String,
    columns: Vec<usize>,
    unique: bool,
}

#[derive(Clone, Default)]
struct Table {
    fields: Vec<SqlField>,
    defaults: Vec<Option<String>>,
    generated: Vec<Option<String>>,
    checks: Vec<String>,
    keys: Vec<Vec<usize>>,
    primary: Option<Vec<usize>>,
    references: Vec<ForeignKey>,
    rows: Vec<Row>,
}

#[derive(Clone)]
struct ForeignKey {
    columns: Vec<usize>,
    parent: String,
    target: Vec<String>,
    update_cascade: bool,
    delete_cascade: bool,
    deferred: bool,
}

#[derive(Debug)]
pub enum WriteOutcome {
    Rows(SqlResult),
    Command { affected: usize },
}

fn affected(affected: usize) -> WriteOutcome {
    WriteOutcome::Command { affected }
}

/// Connections from one store share an atomic catalog. Concurrent writers
/// validate the entire snapshot at commit, including reads of other tables.
#[derive(Clone, Default)]
pub struct WriteStore {
    head: Arc<Mutex<Arc<Catalog>>>,
    sources: SqlSession,
}

pub struct WriteSession {
    store: WriteStore,
    transaction: Option<Transaction>,
}

struct Transaction {
    base: Arc<Catalog>,
    current: Arc<Catalog>,
    savepoints: Vec<(String, Arc<Catalog>)>,
    read_only: bool,
}

impl WriteStore {
    /// Imported relations are read-only. Only CREATE TABLE creates writable data.
    pub fn new(sources: SqlSession) -> Self {
        Self { sources, ..Self::default() }
    }

    pub fn connect(&self) -> WriteSession {
        WriteSession { store: self.clone(), transaction: None }
    }

    fn snapshot(&self) -> Arc<Catalog> {
        self.head.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn publish(&self, base: &Arc<Catalog>, next: Arc<Catalog>) -> Result<()> {
        let mut head = self.head.lock().unwrap_or_else(|e| e.into_inner());
        if !Arc::ptr_eq(&head, base) {
            return Err(error(Code::SerializationFailure, "catalog changed since transaction began"));
        }
        *head = next;
        Ok(())
    }
}

impl WriteSession {
    pub fn execute(&mut self, db: &Database, source: &str, params: &[V]) -> Result<WriteOutcome> {
        let items = statement(source)?;
        let mut p = Tokens { source, items: &items };
        let base = self.transaction.as_ref().map(|t| t.current.clone()).unwrap_or_else(|| self.store.snapshot());
        if p.is("select") || p.is("values") || p.is("with") || p.is("explain") {
            let session = base.session(db, &self.store.sources)?;
            return db.evaluate_sql_params(&session, source, params).map(WriteOutcome::Rows);
        }
        if !params.is_empty() {
            return Err(error(Code::FeatureNotSupported, "parameters are only supported on queries"));
        }
        if p.eat("begin") || p.eat("start") {
            p.eat("transaction");
            let read_only = p.eat("read");
            if read_only { p.need("only")?; }
            p.finish()?;
            if self.transaction.is_some() {
                return Err(error(Code::InvalidTransaction, "transaction already active"));
            }
            self.transaction = Some(Transaction { base: base.clone(), current: base, savepoints: Vec::new(), read_only });
        } else if p.eat("commit") {
            p.finish()?;
            let tx = self.active()?;
            let original = tx.base.clone();
            if !Arc::ptr_eq(&original, &base) {
                base.validate(db, &self.store.sources, true)?;
                self.store.publish(&original, base)?;
            }
            self.transaction = None;
        } else if p.eat("savepoint") {
            let name = p.ident()?;
            p.finish()?;
            self.active()?.savepoints.push((name, base));
        } else if p.is("rollback") || p.is("release") {
            let release = p.eat("release");
            if !release {
                p.need("rollback")?;
                if !p.eat("to") {
                    p.finish()?;
                    self.active()?;
                    self.transaction = None;
                    return Ok(affected(0));
                }
            }
            p.eat("savepoint");
            let name = p.ident()?;
            p.finish()?;
            let tx = self.active()?;
            let index = tx.savepoints.iter().rposition(|(n, _)| n == &name)
                .ok_or_else(|| error(Code::InvalidSavepoint, "unknown savepoint"))?;
            if !release { tx.current = tx.savepoints[index].1.clone(); }
            tx.savepoints.truncate(index + usize::from(!release));
        } else {
            if self.transaction.as_ref().is_some_and(|tx| tx.read_only) {
                return Err(error(Code::ReadOnlySqlTransaction, "read-only transaction"));
            }
            let mut next = (*base).clone();
            let session = base.session(db, &self.store.sources)?;
            let outcome = next.apply(db, &session, p)?;
            next.validate(db, &self.store.sources, self.transaction.is_none())?;
            if let Some(tx) = &mut self.transaction {
                tx.current = Arc::new(next);
            } else {
                self.store.publish(&base, Arc::new(next))?;
            }
            return Ok(outcome);
        }
        Ok(affected(0))
    }

    fn active(&mut self) -> Result<&mut Transaction> {
        self.transaction.as_mut().ok_or_else(|| error(Code::InvalidTransaction, "no transaction in progress"))
    }
}

fn query(db: &Database, session: &SqlSession, sql: &str) -> Result<SqlResult> {
    db.evaluate_sql_params(session, sql, &[])
}

// Staged rows may still contain nulls in generated columns. Never expose this
// internal source through a connection until constraint validation succeeds.
fn mount(session: &mut SqlSession, name: &str, fields: &[SqlField], rows: Vec<Row>) {
    let table = NativeTable { fields: fields.to_vec(), rows };
    session.tables.insert(name.to_owned(), RegisteredEntry {
        source: RegisteredSource::Native(Arc::new(table)), policy: None,
    });
}

fn key(row: &Row, columns: &[usize]) -> Option<RowKey> {
    if columns.iter().any(|&i| row[i].is_null()) { return None; }
    Some(RowKey(columns.iter().map(|&i| SqlKey::from_value(&row[i])).collect()))
}

impl Table {
    fn column(&self, name: &str) -> Result<usize> {
        self.fields.iter().position(|f| f.name == name)
            .ok_or_else(|| error(Code::UndefinedColumn, format!("unknown column {name}")))
    }

    fn columns(&self, names: &[String]) -> Result<Vec<usize>> {
        let mut seen = HashSet::new();
        names.iter().map(|name| {
            if !seen.insert(name) { return Err(error(Code::DuplicateColumn, "duplicate column")); }
            self.column(name)
        }).collect()
    }

    fn add_column(&mut self, mut p: Tokens) -> Result<()> {
        let name = p.ident()?;
        if self.column(&name).is_ok() { return Err(error(Code::DuplicateColumn, "duplicate column")); }
        let ty = column_type(p.clause(&["not","null","primary","unique","default","generated","check","references"]).text())?;
        let i = self.fields.len();
        self.fields.push(SqlField::computed(name, ty, true));
        self.defaults.push(None);
        self.generated.push(None);
        while !p.empty() {
            if p.eat("not") {
                p.need("null")?;
                self.fields[i].nullable = false;
            } else if p.eat("primary") {
                p.need("key")?;
                self.set_primary(vec![i])?;
            } else if p.eat("unique") {
                self.keys.push(vec![i]);
            } else if p.eat("default") {
                let value = p.clause(&["not","primary","unique","check","references","generated"]);
                if value.empty() { return Err(p.syntax("expected default expression")); }
                self.defaults[i] = Some(value.text().to_owned());
            } else if p.eat("generated") {
                p.need("always")?;
                p.need("as")?;
                self.generated[i] = Some(p.group()?.text().to_owned());
                p.eat("stored");
            } else if p.eat("check") {
                self.checks.push(p.group()?.text().to_owned());
            } else if p.eat("references") {
                self.reference(vec![i], p)?;
                break;
            } else if !p.eat("null") {
                return Err(p.syntax("unsupported column constraint"));
            }
        }
        Ok(())
    }

    fn set_primary(&mut self, cols: Vec<usize>) -> Result<()> {
        if self.primary.is_some() { return Err(error(Code::SyntaxError, "multiple primary keys")); }
        for &i in &cols { self.fields[i].nullable = false; }
        self.primary = Some(cols.clone());
        self.keys.push(cols);
        Ok(())
    }

    fn reference(&mut self, columns: Vec<usize>, mut p: Tokens) -> Result<()> {
        let parent = p.ident()?;
        let target = p.names()?;
        if target.len() != columns.len() { return Err(p.syntax("foreign key width mismatch")); }
        let mut fk = ForeignKey { columns, parent, target, update_cascade: false, delete_cascade: false, deferred: false };
        while p.eat("on") {
            let flag = if p.eat("update") { &mut fk.update_cascade } else {
                p.need("delete")?;
                &mut fk.delete_cascade
            };
            *flag = p.eat("cascade");
            if !*flag { p.need("restrict")?; }
        }
        if p.eat("deferrable") && p.eat("initially") {
            fk.deferred = p.eat("deferred");
            if !fk.deferred { p.need("immediate")?; }
        }
        p.finish()?;
        self.references.push(fk);
        Ok(())
    }

    fn define(items: Tokens) -> Result<Self> {
        let mut table = Self::default();
        for mut item in items.list()? {
            if item.eat("primary") {
                item.need("key")?;
                table.set_primary(table.columns(&item.names()?)?)?;
            } else if item.eat("unique") {
                table.keys.push(table.columns(&item.names()?)?);
            } else if item.eat("foreign") {
                item.need("key")?;
                let cols = table.columns(&item.names()?)?;
                item.need("references")?;
                table.reference(cols, item)?;
                continue;
            } else if item.eat("check") {
                table.checks.push(item.group()?.text().to_owned());
            } else {
                table.add_column(item)?;
                continue;
            }
            item.finish()?;
        }
        Ok(table)
    }

    fn assignment_expr(&self, expr: Tokens, i: usize) -> Result<String> {
        let value = if expr.items.len() == 1 && expr.is("default") {
            self.defaults[i].as_deref().unwrap_or("NULL")
        } else {
            expr.text()
        };
        if value.eq_ignore_ascii_case("null") {
            Ok(format!("CAST(NULL AS {})", self.fields[i].data_type))
        } else if value.is_empty() {
            Err(expr.syntax("missing assignment expression"))
        } else {
            Ok(format!("({value})"))
        }
    }

    fn default_value(&self, db: &Database, i: usize) -> Result<V> {
        let Some(expr) = &self.defaults[i] else { return Ok(V::Null); };
        if expr.eq_ignore_ascii_case("null") { return Ok(V::Null); }
        let result = query(db, &SqlSession::new(), &format!("SELECT ({expr})"))?;
        result.rows[0][0].coerce_to(self.fields[i].data_type)
    }

    fn generate(&self, db: &Database, name: &str, rows: &mut [Row]) -> Result<()> {
        for (i, expr) in self.generated.iter().enumerate() {
            let Some(expr) = expr else { continue; };
            let mut s = SqlSession::new();
            mount(&mut s, name, &self.fields, rows.to_vec());
            let r = query(db, &s, &format!("SELECT ({expr}) FROM {}", quote(name)))?;
            if r.rows.len() != rows.len() { return Err(error(Code::GroupingError, "generated expression must be scalar")); }
            for (row, value) in rows.iter_mut().zip(r.rows) {
                row[i] = value[0].coerce_to(self.fields[i].data_type)?;
            }
        }
        Ok(())
    }

    fn check_unique(&self, cols: &[usize]) -> Result<()> {
        let mut keys = HashSet::new();
        for row in &self.rows {
            if let Some(k) = key(row, cols) && !keys.insert(k) {
                return Err(error(Code::UniqueViolation, "duplicate key"));
            }
        }
        Ok(())
    }
}

impl Catalog {
    fn table(&self, name: &str) -> Result<&Table> {
        self.tables.get(name).map(Arc::as_ref)
            .ok_or_else(|| error(Code::UndefinedTable, format!("unknown writable table {name}")))
    }

    fn session(&self, db: &Database, sources: &SqlSession) -> Result<SqlSession> {
        let mut session = sources.clone();
        for (name, table) in &self.tables {
            mount(&mut session, name, &table.fields, table.rows.clone());
        }
        for (name, sql) in &self.views {
            let result = query(db, &session, sql)?;
            session.register_native_table(name, result.fields, result.rows)?;
        }
        Ok(session)
    }

    fn validate(&self, db: &Database, sources: &SqlSession, commit: bool) -> Result<()> {
        let session = self.session(db, sources)?;
        for (name, t) in &self.tables {
            for row in &t.rows {
                for (v, f) in row.iter().zip(&t.fields) {
                    if v.is_null() && !f.nullable {
                        return Err(error(Code::NotNullViolation, format!("{} may not be null", f.name)));
                    }
                }
            }
            for cols in &t.keys { t.check_unique(cols)?; }
            for expr in &t.checks {
                let sql = format!("SELECT 1 FROM {} WHERE NOT ({expr}) LIMIT 1", quote(name));
                if !query(db, &session, &sql)?.rows.is_empty() {
                    return Err(error(Code::CheckViolation, "check constraint failed"));
                }
            }
            for fk in &t.references {
                // An empty child can outlive its parent. It cannot accept new
                // non-null references until the target exists again.
                if t.rows.is_empty() && !self.tables.contains_key(&fk.parent) { continue; }
                let parent = self.table(&fk.parent)?;
                let target = parent.columns(&fk.target)?;
                if !parent.keys.contains(&target) || target.iter().zip(&fk.columns)
                    .any(|(&a, &b)| parent.fields[a].data_type != t.fields[b].data_type) {
                    return Err(error(Code::ForeignKeyViolation, "incompatible referenced key"));
                }
                if !commit && fk.deferred { continue; }
                let keys: HashSet<_> = parent.rows.iter().filter_map(|r| key(r, &target)).collect();
                if t.rows.iter().filter_map(|r| key(r, &fk.columns)).any(|k| !keys.contains(&k)) {
                    return Err(error(Code::ForeignKeyViolation, "unmatched foreign key"));
                }
            }
        }
        for idx in self.indexes.values().filter(|idx| idx.unique) {
            self.table(&idx.table)?.check_unique(&idx.columns)?;
        }
        Ok(())
    }

    fn apply(&mut self, db: &Database, session: &SqlSession, mut p: Tokens) -> Result<WriteOutcome> {
        if p.eat("create") {
            if p.eat("table") {
                let optional = p.eat("if");
                if optional { p.need("not")?; p.need("exists")?; }
                let name = p.ident()?;
                if session.tables.contains_key(&name) {
                    if optional { return Ok(affected(0)); }
                    return Err(error(Code::DuplicateTable, "relation already exists"));
                }
                let t = if p.eat("as") {
                    let res = query(db, session, p.text())?;
                    let width = res.fields.len();
                    let mut seen = HashSet::new();
                    if res.fields.iter().any(|f| !seen.insert(&f.name)) {
                        return Err(error(Code::DuplicateColumn, "duplicate output name"));
                    }
                    Table {
                        fields: res.fields.into_iter().map(|f| SqlField::computed(f.name, f.data_type, true)).collect(),
                        rows: res.rows, defaults: vec![None; width], generated: vec![None; width],
                        ..Table::default()
                    }
                } else {
                    let t = Table::define(p.group()?)?;
                    p.finish()?;
                    for i in 0..t.fields.len() { t.default_value(db, i)?; }
                    t.generate(db, &name, &mut [])?;
                    for fk in &t.references {
                        if fk.parent != name { self.table(&fk.parent)?; }
                    }
                    t
                };
                self.tables.insert(name, Arc::new(t));
            } else if p.eat("view") {
                let name = p.ident()?;
                if session.tables.contains_key(&name) { return Err(error(Code::DuplicateTable, "relation exists")); }
                p.need("as")?;
                self.views.push((name, p.text().to_owned()));
            } else {
                let unique = p.eat("unique");
                p.need("index")?;
                let name = p.ident()?;
                if self.indexes.contains_key(&name) { return Err(error(Code::DuplicateTable, "index exists")); }
                p.need("on")?;
                let table = p.ident()?;
                let columns = self.table(&table)?.columns(&p.names()?)?;
                p.finish()?;
                self.indexes.insert(name, Index { table, columns, unique });
            }
        } else if p.eat("drop") {
            let kind = p.ident()?;
            let optional = p.eat("if");
            if optional { p.need("exists")?; }
            let name = p.ident()?;
            p.finish()?;
            let found = match kind.as_str() {
                "table" => {
                    self.indexes.retain(|_, idx| idx.table != name);
                    self.tables.remove(&name).is_some()
                }
                "view" => {
                    let n = self.views.len();
                    self.views.retain(|(k, _)| k != &name);
                    n != self.views.len()
                }
                "index" => self.indexes.remove(&name).is_some(),
                _ => return Err(p.syntax("expected table, view or index")),
            };
            if !found && !optional { return Err(error(Code::UndefinedTable, "object does not exist")); }
        } else if p.eat("alter") {
            p.need("table")?;
            let name = p.ident()?;
            let mut table = self.table(&name)?.clone();
            let mut new_name = name.clone();
            if p.eat("add") {
                p.eat("column");
                table.add_column(p)?;
                let value = table.default_value(db, table.fields.len()-1)?;
                for r in &mut table.rows { r.push(value.clone()); }
                let mut rows = std::mem::take(&mut table.rows);
                table.generate(db, &name, &mut rows)?;
                table.rows = rows;
            } else {
                p.need("rename")?;
                if p.eat("column") {
                    let old = p.ident()?;
                    let i = table.column(&old)?;
                    p.need("to")?;
                    let new = p.ident()?;
                    if table.column(&new).is_ok() { return Err(error(Code::DuplicateColumn, "column exists")); }
                    table.fields[i].name = new;
                } else {
                    p.need("to")?;
                    new_name = p.ident()?;
                    if session.tables.contains_key(&new_name) { return Err(error(Code::DuplicateTable, "relation exists")); }
                    for idx in self.indexes.values_mut().filter(|idx| idx.table == name) {
                        idx.table = new_name.clone();
                    }
                    if self.tables.values().any(|t| t.references.iter().any(|fk| fk.parent == name)) {
                        return Err(error(Code::DependentObjects, "referenced table"));
                    }
                }
                p.finish()?;
            }
            self.tables.remove(&name);
            self.tables.insert(new_name, Arc::new(table));
        } else {
            let op = p.ident()?;
            match op.as_str() {
                "insert" | "merge" => p.need("into")?,
                "delete" => p.need("from")?,
                "update" => {}
                "truncate" => { p.eat("table"); }
                _ => return Err(error(Code::FeatureNotSupported, "unsupported write statement")),
            }
            let name = p.ident()?;
            let mut t = self.table(&name)?.clone();
            let body = p.clause(&["returning"]);
            let mut changes = if op == "merge" {
                t.merge(db, session, &name, body)?
            } else if op == "insert" {
                t.insert(db, session, &name, body)?
            } else {
                t.modify(db, session, &name, body, &op)?
            };
            self.cascade(&name, &changes)?;
            self.tables.insert(name.clone(), Arc::new(t));
            if p.eat("returning") {
                let mut s = session.clone();
                let rows = changes.drain(..).map(|(old, new)| new.or(old).expect("changed row")).collect();
                mount(&mut s, &name, &self.table(&name)?.fields, rows);
                let sql = format!("SELECT {} FROM {}", p.text(), quote(&name));
                return query(db, &s, &sql).map(WriteOutcome::Rows);
            }
            return Ok(affected(changes.len()));
        }
        Ok(affected(0))
    }

    fn cascade(&mut self, parent: &str, changes: &[Change]) -> Result<()> {
        let target = self.table(parent)?.fields.clone();
        for t in self.tables.values_mut() {
            for fk in t.references.clone().into_iter().filter(|fk| fk.parent == parent) {
                if !fk.update_cascade && !fk.delete_cascade { continue; }
                let cols = fk.target.iter().map(|name| target.iter().position(|f| f.name == *name)
                    .ok_or_else(|| error(Code::UndefinedColumn, "referenced column missing"))).collect::<Result<Vec<_>>>()?;
                Arc::make_mut(t).rows.retain_mut(|row| {
                    let Some(k) = key(row, &fk.columns) else { return true; };
                    for (old, new) in changes {
                        if old.as_ref().and_then(|r| key(r, &cols)).as_ref() != Some(&k) { continue; }
                        let Some(new) = new else { return !fk.delete_cascade; };
                        if fk.update_cascade {
                            for (&i, &j) in fk.columns.iter().zip(&cols) { row[i] = new[j].clone(); }
                        }
                        break;
                    }
                    true
                });
            }
        }
        Ok(())
    }
}

type Change = (Option<Row>, Option<Row>);

impl Table {
    fn assignments(&self, p: Tokens) -> Result<Vec<(usize, String)>> {
        let mut assigned = HashSet::new();
        p.list()?.into_iter().map(|mut expr| {
            let i = self.column(&expr.ident()?)?;
            if self.generated[i].is_some() { return Err(expr.syntax("cannot assign generated column")); }
            if !assigned.insert(i) { return Err(error(Code::DuplicateColumn, "duplicate assignment")); }
            if !expr.take(K::Eq) || expr.empty() { return Err(expr.syntax("expected assignment")); }
            Ok((i, self.assignment_expr(expr, i)?))
        }).collect()
    }

    fn modify(&mut self, db: &Database, session: &SqlSession, name: &str, mut p: Tokens, op: &str) -> Result<Vec<Change>> {
        let assignments = if op == "update" {
            p.need("set")?;
            self.assignments(p.clause(&["where"]))?
        } else { Vec::new() };
        let predicate = if op != "truncate" && p.eat("where") {
            p.text()
        } else {
            p.finish()?;
            "TRUE"
        };
        // A private ordinal keeps duplicate rows distinct. Evaluate all assignments
        // together against the original image, and only for selected rows.
        let mut ordinal = "__write_ordinal".to_owned();
        while self.column(&ordinal).is_ok() { ordinal.push('_'); }
        let mut fields = self.fields.clone();
        fields.push(SqlField::computed(&ordinal, super::SqlType::BigInt, false));
        let mut input = self.rows.clone();
        for (i, r) in input.iter_mut().enumerate() { r.push(V::BigInt(i as i64)); }
        let mut s = session.clone();
        mount(&mut s, name, &fields, input);
        let mut sql = format!("SELECT {}", quote(&ordinal));
        for (_, expr) in &assignments { sql.push_str(&format!(", ({expr})")); }
        sql.push_str(&format!(" FROM {} WHERE ({predicate})", quote(name)));
        let selected = query(db, &s, &sql)?;
        let mut changed = Vec::new();
        let mut indices = Vec::new();
        let mut updated = Vec::new();
        for row in selected.rows {
            let V::BigInt(idx) = row[0] else { return Err(p.syntax("invalid row ordinal")); };
            let i = idx as usize;
            indices.push(i);
            if op == "update" {
                let mut new = self.rows[i].clone();
                for ((col, _), val) in assignments.iter().zip(&row[1..]) {
                    new[*col] = val.coerce_to(self.fields[*col].data_type)?;
                }
                updated.push(new);
            }
        }
        if op == "update" {
            self.generate(db, name, &mut updated)?;
            for (i, new) in indices.into_iter().zip(updated) {
                changed.push((Some(std::mem::replace(&mut self.rows[i], new.clone())), Some(new)));
            }
        } else {
            let selected: HashSet<_> = indices.into_iter().collect();
            let mut retained = Vec::new();
            for (i, row) in self.rows.drain(..).enumerate() {
                if selected.contains(&i) { changed.push((Some(row), None)); }
                else { retained.push(row); }
            }
            self.rows = retained;
        }
        Ok(changed)
    }

    fn insert(&mut self, db: &Database, session: &SqlSession, name: &str, mut p: Tokens) -> Result<Vec<Change>> {
        let cols = if p.items.first().is_some_and(|t| t.kind == K::LParen) {
            self.columns(&p.names()?)?
        } else {
            (0..self.fields.len()).filter(|&i| self.generated[i].is_none()).collect()
        };
        if cols.iter().any(|&i| self.generated[i].is_some()) {
            return Err(p.syntax("cannot assign a generated column"));
        }
        let mut source = p.until(|t| t.is_keyword("on") && p.items.windows(2)
            .any(|pair| pair[0].span == t.span && pair[1].is_keyword("conflict")));
        let mut target = None;
        let mut update = None;
        if p.eat("on") {
            p.need("conflict")?;
            let conflict_key = self.columns(&p.names()?)?;
            if !self.keys.contains(&conflict_key) { return Err(p.syntax("conflict target is not unique")); }
            target = Some(conflict_key);
            p.need("do")?;
            if p.eat("update") {
                p.need("set")?;
                let assignments = self.assignments(p.clause(&["where"]))?;
                let condition = if p.eat("where") { p.text() } else { "TRUE" };
                update = Some((assignments, condition));
            } else {
                p.need("nothing")?;
                p.finish()?;
            }
        }
        let mut rows = Vec::new();
        let mut template = vec![V::Null; self.fields.len()];
        for (i, v) in template.iter_mut().enumerate() {
            if !cols.contains(&i) { *v = self.default_value(db, i)?; }
        }
        if source.eat("values") {
            // Resolve each tuple independently so DEFAULT and untyped nulls
            // never participate in cross-row type inference.
            loop {
                let values = source.group()?.list()?;
                if values.len() != cols.len() { return Err(source.syntax("wrong number of values")); }
                let expressions = values.into_iter().zip(&cols)
                    .map(|(item, &i)| self.assignment_expr(item, i)).collect::<Result<Vec<_>>>()?;
                let result = query(db, session, &format!("SELECT {}", expressions.join(",")))?;
                let mut row = template.clone();
                for (&i, val) in cols.iter().zip(&result.rows[0]) {
                    row[i] = val.coerce_to(self.fields[i].data_type)?;
                }
                rows.push(row);
                if !source.take(K::Comma) { break; }
            }
            source.finish()?;
        } else {
            let result = query(db, session, source.text())?;
            if result.fields.len() != cols.len() { return Err(source.syntax("wrong number of columns")); }
            for values in result.rows {
                let mut row = template.clone();
                for (&i, val) in cols.iter().zip(values) {
                    row[i] = val.coerce_to(self.fields[i].data_type)?;
                }
                rows.push(row);
            }
        }
        self.generate(db, name, &mut rows)?;
        let mut changes = Vec::new();
        let mut touched = HashSet::new();
        for row in rows {
            let conflict = target.as_ref().and_then(|cols| {
                let k = key(&row, cols)?;
                self.rows.iter().position(|r| key(r, cols).as_ref() == Some(&k))
            });
            if let Some(i) = conflict {
                let Some((assignments, condition)) = &update else { continue; };
                let mut s = session.clone();
                mount(&mut s, name, &self.fields, vec![self.rows[i].clone()]);
                mount(&mut s, "excluded", &self.fields, vec![row]);
                let exprs = assignments.iter().map(|(_, e)| format!("({e})")).collect::<Vec<_>>();
                let sql = format!("SELECT {} FROM {} CROSS JOIN excluded WHERE ({condition})", exprs.join(","), quote(name));
                let result = query(db, &s, &sql)?;
                let Some(values) = result.rows.first() else { continue; };
                if !touched.insert(i) { return Err(error(Code::CardinalityViolation, "row affected twice")); }
                let mut new = self.rows[i].clone();
                for ((col, _), val) in assignments.iter().zip(values) {
                    new[*col] = val.coerce_to(self.fields[*col].data_type)?;
                }
                self.generate(db, name, std::slice::from_mut(&mut new))?;
                changes.push((Some(std::mem::replace(&mut self.rows[i], new.clone())), Some(new)));
            } else {
                touched.insert(self.rows.len());
                self.rows.push(row.clone());
                changes.push((None, Some(row)));
            }
        }
        Ok(changes)
    }
}

enum MergeAction {
    Update(Vec<(usize, String)>),
    Delete,
    Insert(Vec<(usize, String)>),
    Skip,
}

fn merge_alias(p: &mut Tokens, name: &str, next: &str) -> Result<String> {
    if p.is(next) { return Ok(name.to_owned()); }
    p.eat("as");
    p.ident()
}

impl Table {
    fn merge_action(&self, mut p: Tokens, matched: bool) -> Result<MergeAction> {
        if p.eat("do") {
            p.need("nothing")?;
            p.finish()?;
            return Ok(MergeAction::Skip);
        }
        if matched && p.eat("delete") {
            p.finish()?;
            return Ok(MergeAction::Delete);
        }
        if matched {
            p.need("update")?;
            p.need("set")?;
            return self.assignments(p).map(MergeAction::Update);
        }
        p.need("insert")?;
        let cols = if p.is("values") {
            (0..self.fields.len()).filter(|&i| self.generated[i].is_none()).collect()
        } else {
            self.columns(&p.names()?)?
        };
        p.need("values")?;
        let values = p.group()?.list()?;
        p.finish()?;
        if cols.len() != values.len() { return Err(p.syntax("MERGE insert width mismatch")); }
        let mut assignments = Vec::new();
        for (i, value) in cols.into_iter().zip(values) {
            if self.generated[i].is_some() { return Err(p.syntax("cannot assign generated column")); }
            assignments.push((i, self.assignment_expr(value, i)?));
        }
        Ok(MergeAction::Insert(assignments))
    }

    fn merge(&mut self, db: &Database, session: &SqlSession, name: &str, mut p: Tokens) -> Result<Vec<Change>> {
        let target = merge_alias(&mut p, name, "using")?;
        p.need("using")?;
        let source = p.ident()?;
        let alias = merge_alias(&mut p, &source, "on")?;
        if target == alias { return Err(error(Code::DuplicateAlias, "MERGE aliases must be distinct")); }
        p.need("on")?;
        let on = p.clause(&["when"]);
        let mut ordinal = "__merge_ordinal".to_owned();
        while self.column(&ordinal).is_ok() { ordinal.push('_'); }
        let row_id = format!("{}.{}", quote(&target), quote(&ordinal));
        let mut arms = Vec::new();
        let mut choice = String::from("CASE");
        while p.eat("when") {
            let matched = !p.eat("not");
            p.need("matched")?;
            let condition = if p.eat("and") { p.clause(&["then"]).text() } else { "TRUE" };
            p.need("then")?;
            let action = self.merge_action(p.clause(&["when"]), matched)?;
            let test = if matched { "IS NOT NULL" } else { "IS NULL" };
            choice.push_str(&format!(" WHEN {row_id} {test} AND ({condition}) THEN {}", arms.len()));
            arms.push(action);
        }
        p.finish()?;
        if arms.is_empty() { return Err(p.syntax("MERGE requires WHEN")); }
        choice.push_str(" ELSE -1 END");

        // Dispatch against a single before-image. CASE prevents evaluation of
        // assignments for an action that did not win its row.
        let mut sql = format!("SELECT {row_id}, {choice}");
        let mut offsets = Vec::new();
        let mut pos = 2;
        for (i, arm) in arms.iter().enumerate() {
            offsets.push(pos);
            if let MergeAction::Update(cols) | MergeAction::Insert(cols) = arm {
                for (_, expr) in cols {
                    sql.push_str(&format!(", CASE WHEN ({choice})={i} THEN ({expr}) END"));
                    pos += 1;
                }
            }
        }
        let mut scope = session.clone();
        let mut internal = "__merge_target".to_owned();
        while scope.tables.contains_key(&internal) { internal.push('_'); }
        let mut fields = self.fields.clone();
        fields.push(SqlField::computed(&ordinal, super::SqlType::BigInt, false));
        let mut rows = self.rows.clone();
        for (i,row) in rows.iter_mut().enumerate() { row.push(V::BigInt(i as i64)); }
        mount(&mut scope, &internal, &fields, rows);
        sql.push_str(&format!(" FROM {} AS {} LEFT JOIN {} AS {} ON ({})",
            quote(&source), quote(&alias), quote(&internal), quote(&target), on.text()));
        let actions = query(db, &scope, &sql)?;
        let mut touched = HashSet::new();
        let mut deleted = HashSet::new();
        let mut changes = Vec::new();
        for row in actions.rows {
            let V::Integer(idx) = row[1] else { return Err(p.syntax("invalid MERGE selector")); };
            if idx < 0 { continue; }
            let idx = idx as usize;
            if matches!(arms[idx], MergeAction::Skip) { continue; }
            let original = match row[0] {
                V::BigInt(i) => {
                    if !touched.insert(i) { return Err(error(Code::CardinalityViolation, "multiple matches for target")); }
                    Some(i as usize)
                }
                _ => None,
            };
            let old = original.map(|i| self.rows[i].clone());
            let mut new = old.clone().unwrap_or_else(|| vec![V::Null; self.fields.len()]);
            let assignments = match &arms[idx] {
                MergeAction::Delete => {
                    if let Some(i) = original { deleted.insert(i); }
                    changes.push((old,None));
                    continue;
                }
                MergeAction::Insert(cols) => {
                    for (i,v) in new.iter_mut().enumerate() {
                        if !cols.iter().any(|(c,_)| *c == i) { *v = self.default_value(db,i)?; }
                    }
                    cols
                }
                MergeAction::Update(cols) => cols,
                MergeAction::Skip => continue,
            };
            for ((i,_), v) in assignments.iter().zip(&row[offsets[idx]..]) {
                new[*i] = v.coerce_to(self.fields[*i].data_type)?;
            }
            self.generate(db, name, std::slice::from_mut(&mut new))?;
            if let Some(i) = original { self.rows[i] = new.clone(); } else { self.rows.push(new.clone()); }
            changes.push((old,Some(new)));
        }
        let mut i = 0;
        self.rows.retain(|_| {
            i += 1;
            !deleted.contains(&(i-1))
        });
        Ok(changes)
    }
}
