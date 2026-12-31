//! Feature-gated (`--features sql`) JSON-line protocol adapter and one-shot
//! `--sql` CLI entry point for KrustDB's native read-only SQL engine.

use std::{
    collections::HashMap,
    error::Error,
    io::{self, BufRead, Write},
    process::ExitCode,
};

use krustdb_engine::{
    Database, FilePolicy, SystemHost,
    sql::{
        clickhouse::{ClickHouseSession, Block},
        write::{WriteStore, WriteOutcome},
        AsofOp, AsofRequest, AsofTolerance, PreparedStatement, SqlError, SqlErrorCode,
        SqlErrorPhase, SqlField, SqlResult, SqlSession, SqlType, SqlValue, decimal, scalar,
    },
};

pub fn run_one_shot(query: &str) -> Result<ExitCode, Box<dyn Error>> {
    let db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
    let mut session = SqlSession::new();
    match db.evaluate_sql(&mut session, query) {
        Ok(res) => {
            let mut out = String::from("{");
            write_result_json(&mut out, &res)?;
            out.push('}');
            writeln!(io::stdout().lock(), "{out}")?;
            Ok(ExitCode::SUCCESS)
        }
        Err(e) => {
            eprintln!("{e}");
            Ok(ExitCode::FAILURE)
        }
    }
}

pub fn serve_archive(root: &std::path::Path) -> Result<ExitCode, Box<dyn Error>> {
    use krustdb_engine::sql::archive::Archive;
    let capacity = std::env::var("KRUSTDB_COLUMN_CACHE_BYTES").ok()
        .map(|s| s.parse::<usize>()).transpose()?.unwrap_or(512 << 20);
    let memory = std::env::var("KRUSTDB_COLUMN_MEMORY_BYTES").ok()
        .map(|s| s.parse::<usize>()).transpose()?.unwrap_or(usize::MAX);
    let mut archive = Archive::open_with_memory_target(root, capacity, memory)?;
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let line = line?;
        let mut reply = String::from("{");
        match archive.query(&line) {
            Ok(result) => write_result_json(&mut reply, &result)?,
            Err(e) => reply.push_str(&format!("\"error\":{}", json_string(&e))),
        }
        reply.push('}');
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(ExitCode::SUCCESS)
}

pub fn serve_stdio() -> Result<ExitCode, Box<dyn Error>> {
    let db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
    let mut session = SqlSession::new();
    let mut writer = None;
    let mut dialect: Option<ClickHouseSession> = None;
    let mut prepared: HashMap<String, PreparedStatement> = HashMap::new();
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();

    for line_res in stdin.lock().lines() {
        let line = line_res?;
        if line.is_empty() {
            continue;
        }
        let req = match parse_json(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("invalid JSON request: {e}");
                return Ok(ExitCode::FAILURE);
            }
        };
        let Some(obj) = req.as_object() else {
            eprintln!("expected JSON object request");
            return Ok(ExitCode::FAILURE);
        };
        let Some(id) = obj.get("id").and_then(Json::as_i128) else {
            eprintln!("missing integer request id");
            return Ok(ExitCode::FAILURE);
        };
        let Some(action) = obj.get("action").and_then(Json::as_str) else {
            eprintln!("missing action");
            return Ok(ExitCode::FAILURE);
        };

        let mut reply = String::new();
        match action {
            "open" => {
                let profile = obj.get("profile").and_then(Json::as_str).unwrap_or("R");
                if !matches!(profile, "R" | "T" | "X" | "C" | "W") {
                    write_error_reply(&mut reply, id, &SqlError::new(SqlErrorCode::FeatureNotSupported,
                        SqlErrorPhase::Execute, "unknown SQL profile"));
                    writeln!(stdout, "{reply}")?;
                    stdout.flush()?;
                    continue;
                }
                session = SqlSession::new();
                prepared.clear();
                writer = None;
                dialect = None;
                if profile == "C" {
                    match open_clickhouse(&db, obj) {
                        Ok(c) => dialect = Some(c),
                        Err(e) => {
                            write_error_reply(&mut reply, id, &e);
                            writeln!(stdout, "{reply}")?;
                            stdout.flush()?;
                            continue;
                        }
                    }
                }
                if let Some(fixtures) = obj.get("fixtures").and_then(Json::as_object)
                    && let Some(tables) = fixtures.get("tables").and_then(Json::as_array)
                    && let Err(e) = load_fixture_tables(&mut session, tables)
                {
                    write_error_reply(&mut reply, id, &e);
                    writeln!(stdout, "{reply}")?;
                    stdout.flush()?;
                    continue;
                }
                if profile == "W" {
                    writer = Some(WriteStore::new(session.clone()).connect());
                }
                reply.push_str(&format!(
                    "{{\"id\":{id},\"status\":\"ready\",\"profile\":{}}}",
                    json_string(profile)
                ));
            }
            "query" if dialect.is_some() => {
                let sql = obj.get("sql").and_then(Json::as_str).unwrap_or("");
                let result = dialect.as_ref().unwrap().query(&db, sql)
                    .and_then(|block| clickhouse_reply(id, block));
                match result {
                    Ok(json) => reply = json,
                    Err(e) => write_error_reply(&mut reply, id, &e),
                }
            }
            "query" => {
                let sql = obj.get("sql").and_then(Json::as_str).unwrap_or("");
                let params_json = obj.get("params").and_then(Json::as_array);
                match decode_params(params_json).and_then(|p| match &mut writer {
                    Some(w) => w.execute(&db, sql, &p),
                    None => db.evaluate_sql_params(&session, sql, &p).map(WriteOutcome::Rows),
                }) {
                    Ok(WriteOutcome::Rows(res)) => write_complete_reply(&mut reply, id, &res)?,
                    Ok(WriteOutcome::Command { affected }) => {
                        reply.push_str(&format!("{{\"id\":{id},\"status\":\"complete\",\"affected\":{affected}}}"));
                    }
                    Err(e) => write_error_reply(&mut reply, id, &e),
                }
            }
            "prepare" | "execute" if writer.is_some() || dialect.is_some() => {
                write_error_reply(&mut reply, id, &SqlError::new(SqlErrorCode::FeatureNotSupported,
                    SqlErrorPhase::Execute, "prepared requests require a read-only SQL session"));
            }
            "prepare" => {
                let name = obj.get("name").and_then(Json::as_str).unwrap_or("");
                let sql = obj.get("sql").and_then(Json::as_str).unwrap_or("");
                match db.prepare_sql(&session, sql) {
                    Ok(stmt) => {
                        reply.push_str(&format!("{{\"id\":{id},\"status\":\"prepared\",\"columns\":"));
                        write_columns_json(&mut reply, stmt.fields());
                        reply.push('}');
                        prepared.insert(name.to_owned(), stmt);
                    }
                    Err(e) => write_error_reply(&mut reply, id, &e),
                }
            }
            "execute" => {
                let name = obj.get("name").and_then(Json::as_str).unwrap_or("");
                let params_json = obj.get("params").and_then(Json::as_array);
                let result = match prepared.get(name) {
                    Some(stmt) => decode_params(params_json)
                        .and_then(|p| db.execute_prepared(&session, stmt, &p)),
                    None => Err(SqlError::new(
                        SqlErrorCode::InvalidParameterValue,
                        SqlErrorPhase::Execute,
                        format!("unknown prepared statement '{name}'"),
                    )),
                };
                match result {
                    Ok(res) => write_complete_reply(&mut reply, id, &res)?,
                    Err(e) => write_error_reply(&mut reply, id, &e),
                }
            }
            "asof" => {
                let result = execute_asof_request(&db, &session, obj);
                match result {
                    Ok(res) => write_complete_reply(&mut reply, id, &res)?,
                    Err(e) => write_error_reply(&mut reply, id, &e),
                }
            }
            "close" => {
                writeln!(stdout, "{{\"id\":{id},\"status\":\"closed\"}}")?;
                stdout.flush()?;
                return Ok(ExitCode::SUCCESS);
            }
            other => {
                let err = SqlError::new(
                    SqlErrorCode::FeatureNotSupported,
                    SqlErrorPhase::Execute,
                    format!("unsupported adapter action '{other}'"),
                );
                write_error_reply(&mut reply, id, &err);
            }
        }
        writeln!(stdout, "{reply}")?;
        stdout.flush()?;
    }
    Ok(ExitCode::SUCCESS)
}

fn execute_asof_request(
    db: &Database,
    session: &SqlSession,
    obj: &HashMap<String, Json>,
) -> Result<SqlResult, SqlError> {
    let left = obj.get("left").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'left'")
    })?;
    let right = obj.get("right").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'right'")
    })?;
    let key = obj.get("key").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'key'")
    })?;
    let time = obj.get("time").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'time'")
    })?;
    let tie = obj.get("tie").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'tie'")
    })?;
    let op_str = obj.get("operator").and_then(Json::as_str).ok_or_else(|| {
        SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Bind, "missing 'operator'")
    })?;
    let operator = AsofOp::parse(op_str)?;
    let tolerance = match obj.get("tolerance_ns") {
        None => AsofTolerance::Unlimited,
        Some(Json::Null) => AsofTolerance::Null,
        Some(Json::Int(v)) => AsofTolerance::Nanos(*v),
        Some(_) => {
            return Err(SqlError::new(
                SqlErrorCode::InvalidParameterValue,
                SqlErrorPhase::Execute,
                "tolerance_ns must be an integer",
            ));
        }
    };
    db.execute_sql_asof(
        session,
        &AsofRequest {
            left_table: left,
            right_table: right,
            key_col: key,
            time_col: time,
            tie_col: tie,
            operator,
            tolerance,
        },
    )
}

fn load_fixture_tables(session: &mut SqlSession, tables: &[Json]) -> Result<(), SqlError> {
    for entry in tables {
        let Some(obj) = entry.as_object() else {
            return Err(SqlError::new(
                SqlErrorCode::InvalidParameterValue,
                SqlErrorPhase::Catalog,
                "fixture table entry must be object",
            ));
        };
        let name = obj.get("name").and_then(Json::as_str).ok_or_else(|| {
            SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Catalog, "missing table name")
        })?;
        let ddl = obj.get("ddl").and_then(Json::as_str).ok_or_else(|| {
            SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Catalog, "missing table ddl")
        })?;
        let raw_rows = obj.get("rows").and_then(Json::as_array).ok_or_else(|| {
            SqlError::new(SqlErrorCode::InvalidParameterValue, SqlErrorPhase::Catalog, "missing table rows")
        })?;
        let fields = parse_create_table_ddl(ddl)?;
        let mut rows = Vec::with_capacity(raw_rows.len());
        for raw_row in raw_rows {
            let Some(cells) = raw_row.as_array() else {
                return Err(SqlError::new(
                    SqlErrorCode::InvalidParameterValue,
                    SqlErrorPhase::Catalog,
                    "fixture row must be array",
                ));
            };
            let mut row = Vec::with_capacity(fields.len());
            for (cell, field) in cells.iter().zip(&fields) {
                row.push(json_to_typed_sql_value(cell, field.data_type)?);
            }
            rows.push(row);
        }
        session.register_native_table(name, fields, rows)?;
    }
    Ok(())
}

/// Parse fixture DDL of the form `CREATE TABLE name ("col" TYPE [NOT NULL], ...)`.
fn parse_create_table_ddl(ddl: &str) -> Result<Vec<SqlField>, SqlError> {
    let open = ddl.find('(').ok_or_else(|| {
        SqlError::new(SqlErrorCode::SyntaxError, SqlErrorPhase::Catalog, "malformed CREATE TABLE DDL")
    })?;
    let close = ddl.rfind(')').ok_or_else(|| {
        SqlError::new(SqlErrorCode::SyntaxError, SqlErrorPhase::Catalog, "malformed CREATE TABLE DDL")
    })?;
    let inner = ddl.get(open + 1..close).ok_or_else(|| {
        SqlError::new(SqlErrorCode::SyntaxError, SqlErrorPhase::Catalog, "malformed CREATE TABLE DDL")
    })?;
    let bytes = inner.as_bytes();
    let mut i = 0;
    let mut fields = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let col_name = if bytes[i] == b'"' {
            i += 1;
            let mut s = String::new();
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        s.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else {
                    let ch = inner[i..].chars().next().unwrap();
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            s
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            inner[start..i].to_ascii_lowercase()
        };

        // Read type spec and optional NOT NULL up to next top-level comma.
        let rest_start = i;
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => break,
                _ => {}
            }
            i += 1;
        }
        let spec = inner[rest_start..i].trim();
        let upper = spec.to_ascii_uppercase();
        let not_null = upper.contains("NOT NULL");
        let type_token = upper
            .split("NOT NULL")
            .next()
            .unwrap_or("")
            .trim();
        let data_type = match type_token {
            "BOOLEAN" | "BOOL" => SqlType::Boolean,
            "SMALLINT" => SqlType::SmallInt,
            "INTEGER" | "INT" => SqlType::Integer,
            "BIGINT" => SqlType::BigInt,
            "REAL" => SqlType::Real,
            "DOUBLE" | "DOUBLE PRECISION" => SqlType::Double,
            "VARCHAR" | "TEXT" => SqlType::Varchar,
            "VARBINARY" | "BLOB" => SqlType::Varbinary,
            "DATE" => SqlType::Date,
            "TIME" | "TIME(9)" => SqlType::Time,
            "TIMESTAMP" | "TIMESTAMP(9)" => SqlType::Timestamp,
            "TIMESTAMPTZ" | "TIMESTAMPTZ(9)" | "TIMESTAMP WITH TIME ZONE" => SqlType::TimestampTz,
            other => {
                return Err(SqlError::new(
                    SqlErrorCode::FeatureNotSupported,
                    SqlErrorPhase::Catalog,
                    format!("unsupported fixture DDL column type '{other}'"),
                ));
            }
        };
        fields.push(SqlField::computed(col_name, data_type, !not_null));
    }
    Ok(fields)
}

fn json_to_typed_sql_value(v: &Json, ty: SqlType) -> Result<SqlValue, SqlError> {
    match (v, ty) {
        (Json::Null, _) => Ok(SqlValue::Null),
        (Json::Bool(b), SqlType::Boolean) => Ok(SqlValue::Boolean(*b)),
        (Json::Int(n), SqlType::SmallInt) => i16::try_from(*n).map(SqlValue::SmallInt).map_err(|_| range_err()),
        (Json::Int(n), SqlType::Integer) => i32::try_from(*n).map(SqlValue::Integer).map_err(|_| range_err()),
        (Json::Int(n), SqlType::BigInt) => i64::try_from(*n).map(SqlValue::BigInt).map_err(|_| range_err()),
        (Json::Float(f), SqlType::Double) => Ok(SqlValue::Double(*f)),
        (Json::Int(n), SqlType::Double) => Ok(SqlValue::Double(*n as f64)),
        (Json::String(s), SqlType::Varchar) => Ok(SqlValue::Varchar(s.clone())),
        (Json::Object(map), SqlType::Varbinary) => {
            if let Some(Json::String(hex)) = map.get("hex") {
                decode_hex(hex).map(SqlValue::Varbinary)
            } else {
                Err(SqlError::new(SqlErrorCode::DatatypeMismatch, SqlErrorPhase::Catalog, "invalid binary fixture"))
            }
        }
        _ => Err(SqlError::new(
            SqlErrorCode::DatatypeMismatch,
            SqlErrorPhase::Catalog,
            format!("cannot load fixture value into column type {ty}"),
        )),
    }
}

fn decode_params(params: Option<&Vec<Json>>) -> Result<Vec<SqlValue>, SqlError> {
    let Some(list) = params else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        match item {
            Json::Null => out.push(SqlValue::Null),
            Json::Bool(b) => out.push(SqlValue::Boolean(*b)),
            Json::Int(n) => {
                if let Ok(v) = i64::try_from(*n) {
                    out.push(SqlValue::BigInt(v));
                } else {
                    return Err(range_err());
                }
            }
            Json::Float(f) => out.push(SqlValue::Double(*f)),
            Json::String(s) => out.push(SqlValue::Varchar(s.clone())),
            Json::Object(map) if map.len() == 1 && map.contains_key("hex") => {
                let Json::String(hex) = &map["hex"] else {
                    return Err(SqlError::new(
                        SqlErrorCode::DatatypeMismatch,
                        SqlErrorPhase::Execute,
                        "binary parameter hex field must be string",
                    ));
                };
                out.push(SqlValue::Varbinary(decode_hex(hex)?));
            }
            Json::Array(_) | Json::Object(_) => {
                return Err(SqlError::new(
                    SqlErrorCode::DatatypeMismatch,
                    SqlErrorPhase::Execute,
                    "composite JSON parameter cannot bind to scalar SQL parameter",
                ));
            }
        }
    }
    Ok(out)
}

fn decode_hex(s: &str) -> Result<Vec<u8>, SqlError> {
    if !s.len().is_multiple_of(2) {
        return Err(SqlError::new(
            SqlErrorCode::InvalidTextRepresentation,
            SqlErrorPhase::Execute,
            "odd-length hex string",
        ));
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, SqlError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(SqlError::new(
            SqlErrorCode::InvalidTextRepresentation,
            SqlErrorPhase::Execute,
            "invalid hex digit",
        )),
    }
}

fn range_err() -> SqlError {
    SqlError::new(
        SqlErrorCode::NumericValueOutOfRange,
        SqlErrorPhase::Execute,
        "integer parameter out of range",
    )
}

fn write_error_reply(out: &mut String, id: i128, err: &SqlError) {
    out.push_str(&format!(
        "{{\"id\":{id},\"status\":\"error\",\"sqlstate\":{},\"message\":{}}}",
        json_string(err.sqlstate()),
        json_string(err.message()),
    ));
}

fn write_complete_reply(out: &mut String, id: i128, res: &SqlResult) -> Result<(), SqlError> {
    let mut body = String::new();
    write_result_json(&mut body, res)?;
    out.push_str(&format!("{{\"id\":{id},\"status\":\"complete\","));
    // body is `"columns":...,"rows":...`
    out.push_str(&body);
    out.push('}');
    Ok(())
}

fn write_result_json(out: &mut String, res: &SqlResult) -> Result<(), SqlError> {
    out.push_str("\"columns\":");
    write_columns_json(out, &res.fields);
    out.push_str(",\"rows\":[");
    for (r_idx, row) in res.rows.iter().enumerate() {
        if r_idx > 0 {
            out.push(',');
        }
        out.push('[');
        for (c_idx, val) in row.iter().enumerate() {
            if c_idx > 0 {
                out.push(',');
            }
            write_sql_value_json(out, val)?;
        }
        out.push(']');
    }
    out.push(']');
    Ok(())
}

fn write_columns_json(out: &mut String, fields: &[SqlField]) {
    out.push('[');
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            "{{\"name\":{},\"type\":{},\"nullable\":{}}}",
            json_string(&f.name),
            json_string(&f.data_type.name()),
            if f.nullable { "true" } else { "false" }
        ));
    }
    out.push(']');
}

fn write_sql_value_json(out: &mut String, val: &SqlValue) -> Result<(), SqlError> {
    match val {
        SqlValue::Null => out.push_str("null"),
        SqlValue::Boolean(b) => out.push_str(if *b { "true" } else { "false" }),
        SqlValue::SmallInt(v) => out.push_str(&v.to_string()),
        SqlValue::Integer(v) => out.push_str(&v.to_string()),
        SqlValue::BigInt(v) => out.push_str(&v.to_string()),
        SqlValue::Decimal { coeff, scale } => {
            out.push_str(&json_string(&decimal::format_decimal(*coeff, *scale)));
        }
        SqlValue::Real(v) => {
            if !v.is_finite() {
                return Err(SqlError::new(
                    SqlErrorCode::NumericValueOutOfRange,
                    SqlErrorPhase::Execute,
                    "non-finite REAL result cannot be serialized in JSON",
                ));
            }
            out.push_str(&format_json_f64(f64::from(*v)));
        }
        SqlValue::Double(v) => {
            if !v.is_finite() {
                return Err(SqlError::new(
                    SqlErrorCode::NumericValueOutOfRange,
                    SqlErrorPhase::Execute,
                    "non-finite DOUBLE result cannot be serialized in JSON",
                ));
            }
            out.push_str(&format_json_f64(*v));
        }
        SqlValue::Varchar(s) => out.push_str(&json_string(s)),
        SqlValue::Varbinary(bytes) => {
            out.push_str("{\"hex\":\"");
            for &b in bytes {
                use std::fmt::Write as _;
                let _ = write!(out, "{b:02x}");
            }
            out.push_str("\"}");
        }
        SqlValue::Date(d) => out.push_str(&json_string(&scalar::format_date(*d))),
        SqlValue::Time(ns) => out.push_str(&json_string(&scalar::format_time(*ns))),
        SqlValue::Timestamp(ns) => {
            out.push_str(&json_string(&scalar::format_timestamp_ns(*ns, false)));
        }
        SqlValue::TimestampTz(ns) => {
            out.push_str(&json_string(&scalar::format_timestamp_ns(*ns, true)));
        }
        SqlValue::IntervalMonth(m) => out.push_str(&m.to_string()),
        SqlValue::IntervalDayTime(ns) => out.push_str(&ns.to_string()),
        SqlValue::Array(items) => {
            out.push('[');
            for (i, it) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_sql_value_json(out, it)?;
            }
            out.push(']');
        }
    }
    Ok(())
}

fn format_json_f64(v: f64) -> String {
    if v == 0.0 && v.is_sign_negative() {
        return "-0.0".to_owned();
    }
    let s = format!("{v:?}");
    s
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// --- Minimal zero-dependency RFC 8259 JSON parser (preserving i128 integers) ---

#[derive(Debug)]
enum Json {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    String(String),
    Array(Vec<Json>),
    Object(HashMap<String, Json>),
}

impl Json {
    fn as_object(&self) -> Option<&HashMap<String, Json>> {
        match self {
            Self::Object(m) => Some(m),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&Vec<Json>> {
        match self {
            Self::Array(a) => Some(a),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i128(&self) -> Option<i128> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }
}

fn parse_json(input: &str) -> Result<Json, String> {
    use krustdb_engine::sql::json::{self, JsonVal};

    fn convert(v: JsonVal) -> Result<Json, String> {
        Ok(match v {
            JsonVal::Null => Json::Null,
            JsonVal::Bool(b) => Json::Bool(b),
            JsonVal::Int(n) => Json::Int(n),
            JsonVal::Float(n) => Json::Float(n),
            JsonVal::String(s) => Json::String(s),
            JsonVal::Array(items) => Json::Array(items.into_iter().map(convert).collect::<Result<_,_>>()?),
            JsonVal::Object(fields) => {
                let mut out = HashMap::with_capacity(fields.len());
                for (name, value) in fields {
                    if out.insert(name, convert(value)?).is_some() {
                        return Err("duplicate request key".into());
                    }
                }
                Json::Object(out)
            }
        })
    }
    convert(json::parse_json(input)?)
}

fn open_clickhouse(db: &Database, obj: &HashMap<String, Json>) -> Result<ClickHouseSession, SqlError> {
    let mut c = ClickHouseSession::default();
    if let Some(fixtures) = obj.get("fixtures").and_then(Json::as_object) {
        if let Some(settings) = fixtures.get("settings").and_then(Json::as_object) {
            for (name, v) in settings { c.setting(name, v.as_i128().ok_or_else(range_err)?)?; }
        }
        if let Some(params) = fixtures.get("parameters").and_then(Json::as_object) {
            for (name, v) in params {
                let n = v.as_i128().ok_or_else(range_err)?;
                c.bind(name, SqlValue::Decimal { coeff: n, scale: 0 });
            }
        }
        if let Some(sql) = fixtures.get("sql").and_then(Json::as_str) {
            c.initialize(db, sql)?;
        }
    }
    Ok(c)
}

fn clickhouse_reply(id: i128, block: Block) -> Result<String, SqlError> {
    let mut out = format!("{{\"id\":{id},\"status\":\"complete\",\"columns\":[");
    for (i, col) in block.columns.iter().enumerate() {
        if i != 0 { out.push(','); }
        out.push_str(&format!("{{\"name\":{},\"type\":{},\"nullable\":{}}}",
            json_string(&col.name), json_string(&col.type_name), col.nullable()));
    }
    out.push_str("],\"rows\":[");
    for (i, row) in block.rows.iter().enumerate() {
        if i != 0 { out.push(','); }
        out.push('[');
        for (j, v) in row.iter().enumerate() {
            if j != 0 { out.push(','); }
            if let SqlValue::Decimal { coeff, scale: 0 } = v && block.columns[j].type_name.contains("UInt64") {
                out.push_str(&coeff.to_string());
            } else {
                write_sql_value_json(&mut out, v)?;
            }
        }
        out.push(']');
    }
    out.push_str("]}");
    Ok(out)
}
