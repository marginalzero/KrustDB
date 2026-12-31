#![cfg(feature = "sql")]

use krustdb_engine::{Database, Session, sql::{SqlSession, SqlValue::*, clickhouse::ClickHouseSession}};

#[test]
fn aliases_parameters_and_integer_widths_are_native() {
    let db = Database::new();
    let mut ch = ClickHouseSession::default();
    ch.bind("seq", BigInt(99));
    let block = ch.query(&db, "SELECT a+1 AS b, 8 AS a, b+1 AS c, {seq:UInt64} AS d").unwrap();
    assert_eq!(block.rows, vec![vec![BigInt(9), BigInt(8), BigInt(10), BigInt(99)]]);
    assert_eq!(block.columns.iter().map(|f| f.type_name.as_str()).collect::<Vec<_>>(), ["UInt16","UInt8","UInt32","UInt64"]);
    assert!(ch.query(&db, "SELECT missing AS a").is_err());
    assert!(ch.query(&db, "SELECT 1 SETTINGS unknown_setting=1").is_err());
    assert!(ch.query(&db, "SELECT 1; SELECT 2").is_err());
    assert!(ch.query(&db, "DROP TABLE any_table").is_err());
}

#[test]
fn settings_are_local_and_any_preserves_one_match() {
    let db = Database::new();
    let mut ch = ClickHouseSession::default();
    ch.initialize(&db, "CREATE TABLE a(k Int32) ENGINE=Memory; INSERT INTO a VALUES(5),(6);
        CREATE TABLE b(k Int32,n Int32) ENGINE=Memory; INSERT INTO b VALUES(6,3),(6,9)").unwrap();
    let sql = "SELECT b.n AS n FROM a LEFT ANY JOIN b ON a.k=b.k ORDER BY a.k";
    let padded = ch.query(&db, sql).unwrap();
    assert_eq!(padded.rows, vec![vec![Integer(0)],vec![Integer(3)]]);
    let nullable = ch.query(&db, &format!("{sql} SETTINGS join_use_nulls=1")).unwrap();
    assert_eq!(nullable.rows[0], vec![Null]);
    assert_eq!(nullable.columns[0].type_name, "Nullable(Int32)");
    assert_eq!(ch.query(&db,sql).unwrap().rows, padded.rows);
}

#[test]
fn q_publication_and_denials_are_rechecked() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "bins:([]n:2 4 7i)").unwrap();
    db.register_sql_table(&mut sql, "bins", "bins").unwrap();
    let ch = ClickHouseSession::default();
    let run = |db: &Database, sql: &SqlSession| ch.query_registered(db, sql, &["bins"], "SELECT sumIf(n,n>2) AS s FROM bins");
    assert_eq!(run(&db,&sql).unwrap().rows[0], vec![BigInt(11)]);
    db.evaluate(&mut q, "bins:([]n:7 9i)").unwrap();
    assert_eq!(run(&db,&sql).unwrap().rows[0], vec![BigInt(16)]);
    sql.deny_table("bins");
    assert_eq!(run(&db,&sql).unwrap_err().sqlstate(), "42501");
    assert!(ch.query(&db,"SELECT n FROM bins").is_err());
}

#[test]
fn arrays_aggregate_states_and_block_views() {
    let db = Database::new();
    let mut ch = ClickHouseSession::default();
    ch.initialize(&db,"CREATE TABLE input(n UInt32) ENGINE=Memory;
        CREATE TABLE amounts(n UInt64) ENGINE=Memory;
        CREATE MATERIALIZED VIEW per_insert TO amounts AS SELECT sum(n) AS n FROM input;
        INSERT INTO input VALUES(5),(1); INSERT INTO input VALUES(2)").unwrap();
    assert_eq!(ch.query(&db, "SELECT n FROM amounts ORDER BY n").unwrap().rows,
        vec![vec![BigInt(2)], vec![BigInt(6)]]);
    assert_eq!(ch.query(&db, "SELECT arraySum(arrayMap(y->y+2,[4,6])) AS s").unwrap().rows[0], vec![BigInt(14)]);
    assert_eq!(ch.query(&db, "SELECT sumMerge(s) AS s FROM (SELECT sumState(n) AS s FROM input GROUP BY n)").unwrap().rows[0], vec![BigInt(8)]);
    assert!(ch.query(&db, "SELECT sumMerge(n) FROM input").is_err());
}
