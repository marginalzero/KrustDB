#![cfg(feature = "sql")]

use krustdb_engine::{Database, sql::{SqlSession, SqlErrorCode, SqlValue::*, write::{WriteOutcome, WriteStore, WriteSession}}};

fn rows(db: &Database, w: &mut WriteSession, sql: &str) -> Vec<Vec<krustdb_engine::sql::SqlValue>> {
    let WriteOutcome::Rows(result) = w.execute(db, sql, &[]).unwrap() else { panic!("expected rows") };
    result.rows
}

#[test]
fn publication_is_atomic_and_stale_writers_conflict() {
    let db = Database::new();
    let store = WriteStore::default();
    let (mut a, mut b) = (store.connect(), store.connect());
    let read = "SELECT n FROM stock";
    a.execute(&db, "CREATE TABLE stock(n INTEGER CHECK(n>0))", &[]).unwrap();
    a.execute(&db, "INSERT INTO stock VALUES(8)", &[]).unwrap();
    a.execute(&db, "BEGIN", &[]).unwrap();
    a.execute(&db, "UPDATE stock SET n=n-3", &[]).unwrap();
    assert_eq!(rows(&db, &mut b, read), vec![vec![Integer(8)]]);
    assert_eq!(rows(&db, &mut a, read), vec![vec![Integer(5)]]);
    b.execute(&db, "UPDATE stock SET n=n+1", &[]).unwrap();
    assert_eq!(a.execute(&db, "COMMIT", &[]).unwrap_err().sqlstate(), "40001");
    a.execute(&db, "ROLLBACK", &[]).unwrap();
    assert_eq!(rows(&db, &mut a, read), vec![vec![Integer(9)]]);
    assert!(a.execute(&db, "INSERT INTO stock VALUES (2),(3),(0)", &[]).is_err());
    assert_eq!(rows(&db, &mut a, read), vec![vec![Integer(9)]]);
}

#[test]
fn deferred_checks_and_savepoints_include_ddl() {
    let db = Database::new();
    let mut w = WriteStore::default().connect();
    for sql in ["CREATE TABLE team(id INTEGER PRIMARY KEY)",
        "CREATE TABLE player(team_id INTEGER REFERENCES team(id) DEFERRABLE INITIALLY DEFERRED)",
        "BEGIN", "INSERT INTO player VALUES (4)", "SAVEPOINT t", "CREATE TABLE scratch(x INTEGER)",
        "ROLLBACK TO t"] {
        w.execute(&db, sql, &[]).unwrap();
    }
    assert_eq!(w.execute(&db, "SELECT * FROM scratch", &[]).unwrap_err().sqlstate(), "42P01");
    assert_eq!(w.execute(&db, "COMMIT", &[]).unwrap_err().sqlstate(), "23503");
    w.execute(&db, "INSERT INTO team VALUES(4)", &[]).unwrap();
    w.execute(&db, "COMMIT", &[]).unwrap();
    assert_eq!(rows(&db, &mut w, "SELECT team_id FROM player"), vec![vec![Integer(4)]]);
}

#[test]
fn imported_sources_cannot_be_mutated() {
    let db = Database::new();
    let mut session = SqlSession::new();
    session.register_native_table("shared", vec![krustdb_engine::sql::SqlField::computed(
        "n", krustdb_engine::sql::SqlType::Integer, false)], vec![vec![Integer(5)]]).unwrap();
    let mut w = WriteStore::new(session.clone()).connect();
    for sql in ["DELETE FROM shared", "DROP TABLE shared", "CREATE TABLE shared(x INTEGER)",
        "CREATE TABLE other(x INTEGER); DELETE FROM shared"] {
        assert!(w.execute(&db, sql, &[]).is_err());
    }
    assert_eq!(rows(&db, &mut w, "SELECT n FROM shared"), vec![vec![Integer(5)]]);
    assert_eq!(db.evaluate_sql(&mut session, "UPDATE shared SET n=0").unwrap_err().code(), SqlErrorCode::FeatureNotSupported);
}

#[test]
fn upsert_returning_and_stored_columns_follow_new_images() {
    let db = Database::new();
    let mut w = WriteStore::default().connect();
    w.execute(&db, "CREATE TABLE bins(k INTEGER UNIQUE, n INTEGER DEFAULT 4, twice INTEGER GENERATED ALWAYS AS (n*2) STORED)", &[]).unwrap();
    w.execute(&db, "INSERT INTO bins VALUES (1,DEFAULT)", &[]).unwrap();
    assert_eq!(rows(&db, &mut w, "INSERT INTO bins VALUES (1,7) ON CONFLICT(k) DO UPDATE SET n=excluded.n RETURNING twice"), vec![vec![Integer(14)]]);
    assert_eq!(rows(&db, &mut w, "DELETE FROM bins RETURNING n,twice"), vec![vec![Integer(7),Integer(14)]]);
}

#[test]
fn merge_dispatches_once_and_rolls_back_multiple_matches() {
    let db = Database::new();
    let mut w = WriteStore::default().connect();
    for sql in ["CREATE TABLE dest(k INTEGER PRIMARY KEY, n INTEGER)", "CREATE TABLE incoming(k INTEGER, n INTEGER)",
        "INSERT INTO dest VALUES (1,5),(2,9)", "INSERT INTO incoming VALUES (2,0),(1,4),(3,8)"] {
        w.execute(&db, sql, &[]).unwrap();
    }
    let merge = "MERGE INTO dest AS d USING incoming s ON d.k=s.k
        WHEN MATCHED AND s.n=0 THEN DELETE
        WHEN MATCHED THEN UPDATE SET n=d.n+s.n
        WHEN NOT MATCHED THEN INSERT(k,n) VALUES(s.k,s.n)";
    assert!(matches!(w.execute(&db, merge, &[]).unwrap(), WriteOutcome::Command { affected: 3 }));
    let expected = vec![vec![Integer(1),Integer(9)],vec![Integer(3),Integer(8)]];
    assert_eq!(rows(&db,&mut w,"SELECT * FROM dest ORDER BY k"), expected);
    w.execute(&db,"INSERT INTO incoming VALUES (1,7)",&[]).unwrap();
    assert_eq!(w.execute(&db,merge,&[]).unwrap_err().sqlstate(),"21000");
    assert_eq!(rows(&db,&mut w,"SELECT * FROM dest ORDER BY k"), expected);
}
