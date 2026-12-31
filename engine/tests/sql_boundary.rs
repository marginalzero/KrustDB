#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session, Value,
    sql::{SqlErrorCode, SqlSession, SqlType, SqlValue},
};

fn load_sample_trades(db: &mut Database, q: &mut Session) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .expect("load sample trades");
}

#[test]
fn sql_literal_followed_by_q_expression() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();

    let res = db.evaluate_sql(&mut sql, "SELECT 1").expect("SQL SELECT 1");
    assert_eq!(res.fields.len(), 1);
    assert_eq!(res.fields[0].name, "expr_1");
    assert_eq!(res.fields[0].data_type, SqlType::Integer);
    assert!(!res.fields[0].nullable);
    assert_eq!(res.rows, vec![vec![SqlValue::Integer(1)]]);

    let q_val = db.evaluate(&mut q, "1+1").expect("q 1+1");
    assert_eq!(q_val, Value::Long(2));
}

#[test]
fn overlapping_select_uses_selected_language() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_sample_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades")
        .expect("register trades");

    let q_before = db.evaluate(&mut q, "select px from trades").expect("q select");
    let Value::Table(q_table) = q_before else {
        panic!("expected q table");
    };
    assert_eq!(q_table.columns().len(), 1);
    assert_eq!(q_table.columns()[0].0, "px");
    assert_eq!(q_table.columns()[0].1.type_code(), 7);
    assert_eq!(q_table.row_count(), 8);

    let sql_res = db
        .evaluate_sql(&mut sql, "select px from trades")
        .expect("sql select");
    assert_eq!(sql_res.fields.len(), 1);
    assert_eq!(sql_res.fields[0].name, "px");
    assert_eq!(sql_res.fields[0].data_type, SqlType::BigInt);
    assert!(sql_res.fields[0].nullable);
    assert_eq!(sql_res.rows.len(), 8);

    let mut actual: Vec<Option<i64>> = sql_res
        .rows
        .iter()
        .map(|row| match &row[0] {
            SqlValue::BigInt(v) => Some(*v),
            SqlValue::Null => None,
            other => panic!("unexpected cell {other:?}"),
        })
        .collect();
    actual.sort();
    let mut expected = vec![
        Some(100),
        Some(101),
        Some(103),
        Some(99),
        None,
        Some(200),
        Some(50),
        Some(102),
    ];
    expected.sort();
    assert_eq!(actual, expected);

    // q remains identical after SQL execution.
    let q_after = db.evaluate(&mut q, "select px from trades").expect("q select after");
    assert_eq!(Value::Table(q_table), q_after);
}

#[test]
fn subsequent_sql_sees_published_table_update() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "items:([]v:10 20 0N)")
        .expect("create items");
    db.register_sql_table(&mut sql, "items", "items")
        .expect("register items");

    let first = db.evaluate_sql(&mut sql, "SELECT v FROM items").expect("first read");
    assert_eq!(first.rows.len(), 3);
    assert_eq!(first.rows[2], vec![SqlValue::Null]);

    // Publish a new table snapshot on the q side.
    db.evaluate(&mut q, "items:([]v:10 20 30 40)")
        .expect("replace items");

    let second = db.evaluate_sql(&mut sql, "SELECT v FROM items").expect("second read");
    assert_eq!(
        second.rows,
        vec![
            vec![SqlValue::BigInt(10)],
            vec![SqlValue::BigInt(20)],
            vec![SqlValue::BigInt(30)],
            vec![SqlValue::BigInt(40)],
        ]
    );
}

#[test]
fn aliases_comments_bom_and_integer_bounds() {
    let db = Database::new();
    let mut sql = SqlSession::new();
    let res = db
        .evaluate_sql(
            &mut sql,
            "\u{feff}/* outer /* nested */ comment */ SELECT -2147483648 AS min_i, 2147483648 AS \"BigOne\", -9223372036854775808 min_b; -- trailing",
        )
        .expect("valid SQL with BOM, nested comment, aliases");
    assert_eq!(res.fields[0].name, "min_i");
    assert_eq!(res.fields[0].data_type, SqlType::Integer);
    assert_eq!(res.fields[1].name, "BigOne");
    assert_eq!(res.fields[1].data_type, SqlType::BigInt);
    assert_eq!(res.fields[2].name, "min_b");
    assert_eq!(res.fields[2].data_type, SqlType::BigInt);
    assert_eq!(
        res.rows,
        vec![vec![
            SqlValue::Integer(i32::MIN),
            SqlValue::BigInt(2_147_483_648),
            SqlValue::BigInt(i64::MIN),
        ]]
    );
}

#[test]
fn table_alias_qualifier_and_hidden_original_name() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_sample_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades")
        .expect("register trades");

    let ok = db
        .evaluate_sql(&mut sql, "SELECT t.px AS price FROM trades AS t")
        .expect("qualified via alias");
    assert_eq!(ok.fields[0].name, "price");
    assert_eq!(ok.rows.len(), 8);

    let err = db
        .evaluate_sql(&mut sql, "SELECT trades.px FROM trades t")
        .expect_err("original name hidden by alias");
    assert_eq!(err.code(), SqlErrorCode::UndefinedTable);
    assert_eq!(err.sqlstate(), "42P01");
}

#[test]
fn rejects_invalid_and_disabled_inputs_without_fallback() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_sample_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades")
        .expect("register trades");

    for bad in [
        "",
        "   ",
        ";",
        "SELECT 1;;",
        "SELECT 1; SELECT 2",
        "SELECT 1; /* c */ DROP TABLE trades",
        "SELECT 1 +",
        "SELECT 1 /* unclosed",
        "a:42",
        "exec px from trades",
        "\\d .foo",
    ] {
        let err = db
            .evaluate_sql(&mut sql, bad)
            .expect_err(&format!("expected 42601 for {bad:?}"));
        assert_eq!(err.sqlstate(), "42601", "wrong sqlstate for {bad:?}: {err}");
        assert!(err.location().is_some(), "missing location for {bad:?}");
    }

    let nul_err = db
        .evaluate_sql(&mut sql, "SELECT 1\0")
        .expect_err("embedded NUL");
    assert_eq!(nul_err.sqlstate(), "22021");

    let missing_tbl = db
        .evaluate_sql(&mut sql, "SELECT px FROM missing_table")
        .expect_err("missing table");
    assert_eq!(missing_tbl.sqlstate(), "42P01");

    let missing_col = db
        .evaluate_sql(&mut sql, "SELECT missing_col FROM trades")
        .expect_err("missing column");
    assert_eq!(missing_col.sqlstate(), "42703");

    for write_stmt in [
        "DELETE FROM trades",
        "UPDATE trades SET px=0",
        "INSERT INTO trades VALUES (1)",
        "DROP TABLE trades",
        "CREATE TABLE q(x INTEGER)",
        "BEGIN",
        "WITH w AS (SELECT 1) DELETE FROM trades",
    ] {
        let err = db
            .evaluate_sql(&mut sql, write_stmt)
            .expect_err(&format!("expected 0A000 for {write_stmt:?}"));
        assert_eq!(err.sqlstate(), "0A000", "wrong sqlstate for {write_stmt:?}: {err}");
    }

    // Verify no q global was created by `a:42` and both languages remain usable.
    assert!(db.global("a").is_none());
    assert_eq!(db.evaluate(&mut q, "count trades").expect("q count"), Value::Long(8));
    let recovered = db.evaluate_sql(&mut sql, "SELECT 7").expect("SQL recovery");
    assert_eq!(recovered.rows, vec![vec![SqlValue::Integer(7)]]);
}

#[test]
fn error_location_counts_utf8_chars_and_crlf() {
    let db = Database::new();
    let mut sql = SqlSession::new();
    let src = "/* é😀 */\r\nSELECT @";
    let err = db.evaluate_sql(&mut sql, src).expect_err("invalid char");
    assert_eq!(err.sqlstate(), "42601");
    let loc = err.location().expect("location");
    assert_eq!(loc.line, 2);
    assert_eq!(loc.column, 8);

    let qmark = db.evaluate_sql(&mut sql, "/* é😀 */\r\nSELECT ?").expect_err("? marker");
    assert_eq!(qmark.sqlstate(), "42P02");
    let qloc = qmark.location().expect("location");
    assert_eq!(qloc.line, 2);
    assert_eq!(qloc.column, 8);
}

#[test]
fn unregistered_q_globals_are_not_visible_in_sql() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "secret:([]x:1 2 3)").expect("create secret");
    let err = db
        .evaluate_sql(&mut sql, "SELECT x FROM secret")
        .expect_err("unregistered global must not be visible");
    assert_eq!(err.sqlstate(), "42P01");
}
