//! Explicit, opt-in, read-only native SQL frontend for KrustDB.
//!
//! Enabled via the `sql` Cargo feature. Preserves existing q, k and qSQL
//! evaluation paths, parser modes, CLI behavior and IPC handling unchanged.

pub mod archive;
pub mod asof;
pub mod ast;
pub mod binder;
pub mod clickhouse;
pub mod decimal;
pub mod error;
pub mod exec;
pub mod json;
pub mod key;
pub mod lexer;
pub mod parser;
pub mod scalar;
mod tokens;
pub mod write;
pub mod types;
pub mod tz;

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use crate::Database;

pub use asof::{AsofOp, AsofRequest, AsofTolerance, time_bucket_ns};
pub use binder::PreparedStatement;
pub use error::{Location, Span, SqlError, SqlErrorCode, SqlErrorPhase};
pub use types::{
    NativeTable, Q_EPOCH_DAYS, Q_EPOCH_NANOS, SqlField, SqlResult, SqlType, SqlValue,
    TableSnapshot, map_q_cell, map_q_column_type, validate_q_table,
};

/// Row- and column-level authorization policy enforced on a registered relation.
#[derive(Clone, Debug, Default)]
pub struct TablePolicy {
    /// If `Some`, only these normalized column names are visible to the principal.
    /// Querying any other column on the underlying table returns SQLSTATE `42501`.
    pub allowed_columns: Option<Vec<String>>,
    /// Optional SQL predicate (e.g., `"venue = 'X'"`) transparently enforced on
    /// every scan of the relation, including joins, CTEs, subqueries, and windows.
    pub row_filter: Option<String>,
    /// If true, the principal may inspect metadata (`INFORMATION_SCHEMA` and
    /// `describe_sql_table`) but reading rows or running `EXPLAIN` fails with `42501`.
    pub metadata_only: bool,
}

/// Execution limits and cooperative cancellation controls for SQL queries.
#[derive(Clone, Debug, Default)]
pub struct SqlExecOptions {
    /// Cooperative cancellation flag; when set to `true`, fails with `57014`.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Wall-clock deadline; once reached, fails with `57014`.
    pub deadline: Option<Instant>,
    /// Maximum number of intermediate/output rows allowed per operator (`53000`).
    pub max_rows: Option<usize>,
    /// Approximate memory cap in bytes for buffered rows (`53000`).
    pub max_memory_bytes: Option<usize>,
}

#[derive(Clone, Debug)]
enum RegisteredSource {
    QGlobal { name: String, aliases: Option<Vec<String>> },
    Native(Arc<NativeTable>),
}

#[derive(Clone, Debug)]
struct RegisteredEntry {
    source: RegisteredSource,
    policy: Option<TablePolicy>,
}

/// Isolated session state for native SQL requests.
///
/// Separate from q's `Session`: SQL queries never read or modify q globals
/// directly unless a relation has been explicitly registered here.
#[derive(Clone, Debug, Default)]
pub struct SqlSession {
    default_schema: Option<String>,
    /// Maps normalized SQL table key (`table` or `schema.table`) -> entry.
    tables: BTreeMap<String, RegisteredEntry>,
    /// Explicitly denied table keys (return `42501` instead of `42P01`).
    denied_tables: BTreeSet<String>,
    /// Default execution limits and cancellation options for this session.
    exec_options: SqlExecOptions,
}

type ColumnSchema = Vec<(String, SqlType, bool)>;

impl SqlSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set or clear the active schema used to qualify unqualified table names.
    pub fn set_schema(&mut self, schema: Option<&str>) {
        self.default_schema = schema.map(str::to_owned);
    }

    pub fn schema(&self) -> Option<&str> {
        self.default_schema.as_deref()
    }

    /// Configure execution limits / cancellation controls for this session.
    pub fn set_exec_options(&mut self, options: SqlExecOptions) {
        self.exec_options = options;
    }

    pub fn exec_options(&self) -> &SqlExecOptions {
        &self.exec_options
    }

    /// Explicitly deny access to `sql_name` (raises `42501` and hides it from catalog views).
    pub fn deny_table(&mut self, sql_name: &str) {
        self.denied_tables.insert(sql_name.to_owned());
    }

    /// Remove an explicit denial for `sql_name`.
    pub fn allow_table(&mut self, sql_name: &str) -> bool {
        self.denied_tables.remove(sql_name)
    }

    /// Attach or replace a row/column authorization policy on a registered table.
    pub fn set_table_policy(
        &mut self,
        sql_name: &str,
        policy: Option<TablePolicy>,
    ) -> Result<(), SqlError> {
        let Some(entry) = self.tables.get_mut(sql_name) else {
            return Err(SqlError::new(
                SqlErrorCode::UndefinedTable,
                SqlErrorPhase::Catalog,
                format!("relation '{sql_name}' is not registered"),
            ));
        };
        entry.policy = policy;
        Ok(())
    }

    /// Qualify an unqualified table name against the session's active schema.
    pub fn qualify_table_key(&self, table_name: &str) -> String {
        match &self.default_schema {
            Some(schema) => format!("{schema}.{table_name}"),
            None => table_name.to_owned(),
        }
    }

    /// Register an owned native SQL table with independent validity channel.
    pub fn register_native_table(
        &mut self,
        sql_name: &str,
        fields: Vec<SqlField>,
        rows: Vec<Vec<SqlValue>>,
    ) -> Result<(), SqlError> {
        self.register_native_table_with_policy(sql_name, fields, rows, None)
    }

    /// Register an owned native SQL table with an optional authorization policy.
    pub fn register_native_table_with_policy(
        &mut self,
        sql_name: &str,
        fields: Vec<SqlField>,
        rows: Vec<Vec<SqlValue>>,
        policy: Option<TablePolicy>,
    ) -> Result<(), SqlError> {
        if sql_name.is_empty() {
            return Err(SqlError::new(
                SqlErrorCode::SyntaxError,
                SqlErrorPhase::Catalog,
                "SQL table name cannot be empty",
            ));
        }
        let mut seen = HashSet::with_capacity(fields.len());
        for f in &fields {
            if !seen.insert(f.name.as_str()) {
                return Err(SqlError::new(
                    SqlErrorCode::DuplicateAlias,
                    SqlErrorPhase::Catalog,
                    format!("duplicate column name '{}'", f.name),
                ));
            }
        }
        let width = fields.len();
        for row in &rows {
            if row.len() != width {
                return Err(SqlError::new(
                    SqlErrorCode::DatatypeMismatch,
                    SqlErrorPhase::Catalog,
                    format!("row width {} does not match schema width {width}", row.len()),
                ));
            }
            for (val, field) in row.iter().zip(&fields) {
                if val.is_null() {
                    if !field.nullable {
                        return Err(SqlError::new(
                            SqlErrorCode::DatatypeMismatch,
                            SqlErrorPhase::Catalog,
                            format!("NULL value in non-null column '{}'", field.name),
                        ));
                    }
                } else if val.data_type() != field.data_type {
                    return Err(SqlError::new(
                        SqlErrorCode::DatatypeMismatch,
                        SqlErrorPhase::Catalog,
                        format!(
                            "value type {} does not match column '{}' type {}",
                            val.data_type(),
                            field.name,
                            field.data_type
                        ),
                    ));
                }
            }
        }
        self.tables.insert(
            sql_name.to_owned(),
            RegisteredEntry {
                source: RegisteredSource::Native(Arc::new(NativeTable { fields, rows })),
                policy,
            },
        );
        Ok(())
    }

    /// Look up the backing q global name for a normalized SQL table key.
    pub fn resolve_table(&self, sql_name: &str) -> Option<&str> {
        if self.denied_tables.contains(sql_name) {
            return None;
        }
        match &self.tables.get(sql_name)?.source {
            RegisteredSource::QGlobal { name, .. } => Some(name.as_str()),
            RegisteredSource::Native(_) => None,
        }
    }

    /// Return the set of columns that exist on `table_key` but are denied by its policy.
    pub(crate) fn denied_columns(
        &self,
        db: &Database,
        table_key: &str,
    ) -> Result<HashSet<String>, SqlError> {
        let Some(entry) = self.tables.get(table_key) else {
            return Ok(HashSet::new());
        };
        let Some(pol) = &entry.policy else {
            return Ok(HashSet::new());
        };
        let Some(allowed) = &pol.allowed_columns else {
            return Ok(HashSet::new());
        };
        let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();
        let Some(raw) = self.raw_snapshot(db, &entry.source)? else {
            return Ok(HashSet::new());
        };
        let schema = raw.schema()?;
        Ok(schema
            .into_iter()
            .filter_map(|(name, _, _)| (!allowed_set.contains(name.as_str())).then_some(name))
            .collect())
    }

    fn raw_snapshot(
        &self,
        db: &Database,
        source: &RegisteredSource,
    ) -> Result<Option<TableSnapshot>, SqlError> {
        match source {
            RegisteredSource::QGlobal { name, aliases } => {
                let Some(val) = db.global(name) else {
                    return Ok(None);
                };
                TableSnapshot::from_q_value_with_db(db, val, aliases.clone()).map(Some)
            }
            RegisteredSource::Native(table) => Ok(Some(TableSnapshot::Native(Arc::clone(table)))),
        }
    }

    /// Capture a single immutable snapshot of a registered relation (or virtual catalog view).
    pub(crate) fn snapshot_table(
        &self,
        db: &Database,
        table_key: &str,
    ) -> Result<Option<TableSnapshot>, SqlError> {
        self.snapshot_table_mode(db, table_key, true)
    }

    /// Capture schema-only snapshot (skips scanning row filters; used by `EXPLAIN` without `ANALYZE`).
    pub(crate) fn snapshot_table_schema_only(
        &self,
        db: &Database,
        table_key: &str,
    ) -> Result<Option<TableSnapshot>, SqlError> {
        self.snapshot_table_mode(db, table_key, false)
    }

    fn snapshot_table_mode(
        &self,
        db: &Database,
        table_key: &str,
        for_data: bool,
    ) -> Result<Option<TableSnapshot>, SqlError> {
        if self.denied_tables.contains(table_key) {
            return Err(SqlError::new(
                SqlErrorCode::PermissionDenied,
                SqlErrorPhase::Catalog,
                format!("permission denied for relation '{table_key}'"),
            ));
        }
        if table_key == "information_schema.tables" {
            return Ok(Some(self.build_info_schema_tables()));
        }
        if table_key == "information_schema.columns" {
            return self.build_info_schema_columns(db).map(Some);
        }
        if table_key == "information_schema.table_constraints" {
            return Ok(Some(self.build_info_schema_table_constraints()));
        }
        let Some(entry) = self.tables.get(table_key) else {
            return Ok(None);
        };
        if let Some(pol) = &entry.policy
            && pol.metadata_only
        {
            return Err(SqlError::new(
                SqlErrorCode::PermissionDenied,
                SqlErrorPhase::Catalog,
                format!("permission denied for relation '{table_key}'"),
            ));
        }
        let Some(base_snap) = self.raw_snapshot(db, &entry.source)? else {
            return Ok(None);
        };
        let Some(pol) = &entry.policy else {
            return Ok(Some(base_snap));
        };
        apply_table_policy(db, table_key, base_snap, pol, for_data).map(Some)
    }

    /// Capture metadata schema for `describe_sql_table` / `INFORMATION_SCHEMA` (allows `metadata_only`).
    fn describe_entry_schema(
        &self,
        db: &Database,
        table_key: &str,
    ) -> Result<Option<ColumnSchema>, SqlError> {
        if self.denied_tables.contains(table_key) {
            return Err(SqlError::new(
                SqlErrorCode::PermissionDenied,
                SqlErrorPhase::Catalog,
                format!("permission denied for relation '{table_key}'"),
            ));
        }
        let Some(entry) = self.tables.get(table_key) else {
            return Ok(None);
        };
        let Some(base_snap) = self.raw_snapshot(db, &entry.source)? else {
            return Ok(None);
        };
        let mut schema = base_snap.schema()?;
        if let Some(pol) = &entry.policy
            && let Some(allowed) = &pol.allowed_columns
        {
            let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();
            schema.retain(|(name, _, _)| allowed_set.contains(name.as_str()));
        }
        Ok(Some(schema))
    }

    fn build_info_schema_tables(&self) -> TableSnapshot {
        let fields = vec![
            SqlField::computed("table_catalog", SqlType::Varchar, false),
            SqlField::computed("table_schema", SqlType::Varchar, false),
            SqlField::computed("table_name", SqlType::Varchar, false),
            SqlField::computed("table_type", SqlType::Varchar, false),
        ];
        let mut rows = Vec::new();
        for key in self.tables.keys() {
            if self.denied_tables.contains(key) {
                continue;
            }
            let (schema_name, table_name) = split_schema_table(key);
            rows.push(vec![
                SqlValue::Varchar("krustdb".to_owned()),
                SqlValue::Varchar(schema_name.to_owned()),
                SqlValue::Varchar(table_name.to_owned()),
                SqlValue::Varchar("BASE TABLE".to_owned()),
            ]);
        }
        TableSnapshot::Native(Arc::new(NativeTable { fields, rows }))
    }

    fn build_info_schema_columns(&self, db: &Database) -> Result<TableSnapshot, SqlError> {
        let fields = vec![
            SqlField::computed("table_catalog", SqlType::Varchar, false),
            SqlField::computed("table_schema", SqlType::Varchar, false),
            SqlField::computed("table_name", SqlType::Varchar, false),
            SqlField::computed("column_name", SqlType::Varchar, false),
            SqlField::computed("ordinal_position", SqlType::Integer, false),
            SqlField::computed("is_nullable", SqlType::Varchar, false),
            SqlField::computed("data_type", SqlType::Varchar, false),
        ];
        let mut rows = Vec::new();
        for key in self.tables.keys() {
            if self.denied_tables.contains(key) {
                continue;
            }
            let Some(schema) = self.describe_entry_schema(db, key)? else {
                continue;
            };
            let (schema_name, table_name) = split_schema_table(key);
            for (idx, (col_name, col_ty, nullable)) in schema.into_iter().enumerate() {
                rows.push(vec![
                    SqlValue::Varchar("krustdb".to_owned()),
                    SqlValue::Varchar(schema_name.to_owned()),
                    SqlValue::Varchar(table_name.to_owned()),
                    SqlValue::Varchar(col_name),
                    SqlValue::Integer((idx + 1) as i32),
                    SqlValue::Varchar(if nullable { "YES" } else { "NO" }.to_owned()),
                    SqlValue::Varchar(col_ty.name()),
                ]);
            }
        }
        Ok(TableSnapshot::Native(Arc::new(NativeTable { fields, rows })))
    }

    fn build_info_schema_table_constraints(&self) -> TableSnapshot {
        let fields = vec![
            SqlField::computed("constraint_catalog", SqlType::Varchar, false),
            SqlField::computed("constraint_schema", SqlType::Varchar, false),
            SqlField::computed("constraint_name", SqlType::Varchar, false),
            SqlField::computed("table_catalog", SqlType::Varchar, false),
            SqlField::computed("table_schema", SqlType::Varchar, false),
            SqlField::computed("table_name", SqlType::Varchar, false),
            SqlField::computed("constraint_type", SqlType::Varchar, false),
        ];
        TableSnapshot::Native(Arc::new(NativeTable { fields, rows: Vec::new() }))
    }

    /// List registered SQL table names in sorted order (excluding explicitly denied tables).
    pub fn registered_tables(&self) -> Vec<&str> {
        self.tables
            .keys()
            .filter(|k| !self.denied_tables.contains(k.as_str()))
            .map(String::as_str)
            .collect()
    }

    /// Remove a registered SQL table mapping from this session.
    pub fn unregister_table(&mut self, sql_name: &str) -> bool {
        self.tables.remove(sql_name).is_some()
    }
}

fn split_schema_table(key: &str) -> (&str, &str) {
    match key.rsplit_once('.') {
        Some((s, t)) => (s, t),
        None => ("public", key),
    }
}

fn apply_table_policy(
    db: &Database,
    table_key: &str,
    base_snap: TableSnapshot,
    policy: &TablePolicy,
    for_data: bool,
) -> Result<TableSnapshot, SqlError> {
    let base_schema = base_snap.schema()?;
    let keep_indices: Vec<usize> = match &policy.allowed_columns {
        Some(allowed) => {
            let allowed_set: HashSet<&str> = allowed.iter().map(String::as_str).collect();
            base_schema
                .iter()
                .enumerate()
                .filter_map(|(i, (name, _, _))| allowed_set.contains(name.as_str()).then_some(i))
                .collect()
        }
        None => (0..base_schema.len()).collect(),
    };

    let fields: Vec<SqlField> = keep_indices
        .iter()
        .map(|&i| {
            let (ref name, ty, nullable) = base_schema[i];
            SqlField {
                name: name.clone(),
                data_type: ty,
                nullable,
                origin_table: Some(table_key.to_owned()),
                origin_column: Some(name.clone()),
            }
        })
        .collect();

    if !for_data {
        return Ok(TableSnapshot::Native(Arc::new(NativeTable {
            fields,
            rows: Vec::new(),
        })));
    }

    let raw_rows: Vec<Vec<SqlValue>> = if let Some(filter_sql) = &policy.row_filter {
        // Materialize base snapshot into a clean native table and evaluate the policy predicate
        // using the full underlying schema (even if filter columns are not in allowed_columns).
        let full_fields: Vec<SqlField> = base_schema
            .iter()
            .map(|(name, ty, nullable)| SqlField::computed(name.clone(), *ty, *nullable))
            .collect();
        let rc = base_snap.row_count();
        let cc = full_fields.len();
        let mut full_rows = Vec::with_capacity(rc);
        for r in 0..rc {
            let mut row = Vec::with_capacity(cc);
            for c in 0..cc {
                row.push(base_snap.cell(r, c)?);
            }
            full_rows.push(row);
        }
        let mut policy_session = SqlSession::new();
        policy_session.register_native_table("__policy_target", full_fields, full_rows)?;
        let query_sql = format!("SELECT * FROM __policy_target WHERE ({filter_sql})");
        let parsed = parser::parse_statement(&query_sql)?;
        let (bound, snaps) = binder::bind_statement(db, &policy_session, &query_sql, parsed)?;
        let res = exec::execute_statement_top(&bound, &snaps, &[], &SqlExecOptions::default())?;
        res.rows
    } else {
        let rc = base_snap.row_count();
        let cc = base_schema.len();
        let mut out = Vec::with_capacity(rc);
        for r in 0..rc {
            let mut row = Vec::with_capacity(cc);
            for c in 0..cc {
                row.push(base_snap.cell(r, c)?);
            }
            out.push(row);
        }
        out
    };

    let projected_rows: Vec<Vec<SqlValue>> = if policy.allowed_columns.is_some() {
        raw_rows
            .into_iter()
            .map(|row| keep_indices.iter().map(|&i| row[i].clone()).collect())
            .collect()
    } else {
        raw_rows
    };

    Ok(TableSnapshot::Native(Arc::new(NativeTable {
        fields,
        rows: projected_rows,
    })))
}

impl Database {
    /// Register an existing in-memory, keyed, splayed, partitioned, or mapped q
    /// table for read-only SQL access.
    pub fn register_sql_table(
        &self,
        session: &mut SqlSession,
        sql_name: &str,
        q_global_name: &str,
    ) -> Result<(), SqlError> {
        self.register_sql_table_inner(session, sql_name, q_global_name, None, None)
    }

    /// Register a q table with an explicit row/column authorization policy.
    pub fn register_sql_table_with_policy(
        &self,
        session: &mut SqlSession,
        sql_name: &str,
        q_global_name: &str,
        policy: TablePolicy,
    ) -> Result<(), SqlError> {
        self.register_sql_table_inner(session, sql_name, q_global_name, None, Some(policy))
    }

    /// Register a q table with explicit unique column aliases (required when
    /// a q table contains duplicate physical column names).
    pub fn register_sql_table_with_aliases(
        &self,
        session: &mut SqlSession,
        sql_name: &str,
        q_global_name: &str,
        aliases: Vec<String>,
    ) -> Result<(), SqlError> {
        self.register_sql_table_inner(session, sql_name, q_global_name, Some(aliases), None)
    }

    fn register_sql_table_inner(
        &self,
        session: &mut SqlSession,
        sql_name: &str,
        q_global_name: &str,
        aliases: Option<Vec<String>>,
        policy: Option<TablePolicy>,
    ) -> Result<(), SqlError> {
        if sql_name.is_empty() {
            return Err(SqlError::new(
                SqlErrorCode::SyntaxError,
                SqlErrorPhase::Catalog,
                "SQL table name cannot be empty",
            ));
        }
        let Some(value) = self.global(q_global_name) else {
            return Err(SqlError::new(
                SqlErrorCode::UndefinedTable,
                SqlErrorPhase::Catalog,
                format!("q global '{q_global_name}' does not exist"),
            ));
        };
        let _ = TableSnapshot::from_q_value_with_db(self, value, aliases.clone())?;
        session.tables.insert(
            sql_name.to_owned(),
            RegisteredEntry {
                source: RegisteredSource::QGlobal {
                    name: q_global_name.to_owned(),
                    aliases,
                },
                policy,
            },
        );
        Ok(())
    }

    /// Describe the exposed ordered fields of a registered SQL table.
    pub fn describe_sql_table(
        &self,
        session: &SqlSession,
        sql_name: &str,
    ) -> Result<Vec<SqlField>, SqlError> {
        let Some(schema) = session.describe_entry_schema(self, sql_name)? else {
            return Err(SqlError::new(
                SqlErrorCode::UndefinedTable,
                SqlErrorPhase::Catalog,
                format!("relation '{sql_name}' does not exist"),
            ));
        };
        Ok(schema
            .into_iter()
            .map(|(name, data_type, nullable)| SqlField {
                name,
                data_type,
                nullable,
                origin_table: Some(sql_name.to_owned()),
                origin_column: None,
            })
            .collect())
    }

    /// Prepare a read-only SQL statement without scanning rows.
    ///
    /// Rejects disabled mutations with `0A000`, missing/ambiguous names with
    /// `42P01`/`42703`/`42702`, permission violations with `42501`, and invalid
    /// or indeterminate parameters with `42P02`/`42P18`/`42804`.
    pub fn prepare_sql(
        &self,
        session: &SqlSession,
        sql: &str,
    ) -> Result<PreparedStatement, SqlError> {
        let parsed = parser::parse_statement(sql)?;
        let (bound, snapshots) = binder::bind_statement_schema_only(self, session, sql, parsed)?;
        // A prepared ordinal is meaningful only for its original visible
        // schema. Keep the signature without retaining data or permissions.
        let mut schemas = BTreeMap::new();
        for (name, snapshot) in snapshots {
            schemas.insert(name, snapshot.schema()?);
        }
        Ok(PreparedStatement { bound, schemas })
    }

    /// Execute a prepared read-only statement with positional `$1..$n` parameters.
    pub fn execute_prepared(
        &self,
        session: &SqlSession,
        prepared: &PreparedStatement,
        params: &[SqlValue],
    ) -> Result<SqlResult, SqlError> {
        self.execute_prepared_with_options(session, prepared, params, &session.exec_options)
    }

    /// Execute a prepared read-only statement with explicit execution limits / cancellation.
    pub fn execute_prepared_with_options(
        &self,
        session: &SqlSession,
        prepared: &PreparedStatement,
        params: &[SqlValue],
        options: &SqlExecOptions,
    ) -> Result<SqlResult, SqlError> {
        let snaps = binder::validate_prepared_snapshot(self, session, prepared)?;
        exec::execute_statement_top(&prepared.bound, &snaps, params, options)
    }

    /// Evaluate a single read-only SQL statement against `self`.
    ///
    /// Borrows `&self` immutably, guaranteeing SQL evaluation cannot mutate
    /// database globals, namespaces or q session state. Never falls back to q.
    pub fn evaluate_sql(&self, session: &mut SqlSession, sql: &str) -> Result<SqlResult, SqlError> {
        let options = session.exec_options.clone();
        self.evaluate_sql_with_options(session, sql, &options)
    }

    /// Evaluate a single read-only SQL statement with explicit execution limits / cancellation.
    pub fn evaluate_sql_with_options(
        &self,
        session: &SqlSession,
        sql: &str,
        options: &SqlExecOptions,
    ) -> Result<SqlResult, SqlError> {
        self.evaluate_sql_params_with_options(session, sql, &[], options)
    }

    /// Evaluate a single read-only SQL statement with positional `$1..$n` parameters.
    pub fn evaluate_sql_params(
        &self,
        session: &SqlSession,
        sql: &str,
        params: &[SqlValue],
    ) -> Result<SqlResult, SqlError> {
        self.evaluate_sql_params_with_options(session, sql, params, &session.exec_options)
    }

    /// Evaluate a single read-only SQL statement with positional parameters and execution limits.
    pub fn evaluate_sql_params_with_options(
        &self,
        session: &SqlSession,
        sql: &str,
        params: &[SqlValue],
        options: &SqlExecOptions,
    ) -> Result<SqlResult, SqlError> {
        let parsed = parser::parse_statement(sql)?;
        let (bound, snaps) = binder::bind_statement(self, session, sql, parsed)?;
        exec::execute_statement_top(&bound, &snaps, params, options)
    }

    /// Execute a Profile T deterministic temporal as-of join against registered SQL relations.
    pub fn execute_sql_asof(
        &self,
        session: &SqlSession,
        request: &AsofRequest<'_>,
    ) -> Result<SqlResult, SqlError> {
        asof::execute_asof(self, session, request, &session.exec_options)
    }

    /// Execute a Profile T temporal as-of join with explicit execution limits / cancellation.
    pub fn execute_sql_asof_with_options(
        &self,
        session: &SqlSession,
        request: &AsofRequest<'_>,
        options: &SqlExecOptions,
    ) -> Result<SqlResult, SqlError> {
        asof::execute_asof(self, session, request, options)
    }
}
