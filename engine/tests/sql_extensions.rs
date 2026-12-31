#![cfg(feature = "sql")]

use krustdb_engine::{Database, sql::{SqlSession, SqlValue::*, SqlErrorCode, SqlExecOptions}};

#[test]
fn recursive_union_eliminates_revisits_and_honors_limits() {
    let db = Database::new();
    let mut session = SqlSession::new();
    let sql = "WITH RECURSIVE walk(n) AS (VALUES(2) UNION SELECT (n+2)%6 FROM walk)
               SELECT n FROM walk ORDER BY n";
    assert_eq!(db.evaluate_sql(&mut session, sql).unwrap().rows,
        vec![vec![Integer(0)], vec![Integer(2)], vec![Integer(4)]]);
    session.set_exec_options(SqlExecOptions { max_rows: Some(2), ..Default::default() });
    assert_eq!(db.evaluate_sql(&mut session, sql).unwrap_err().code(), SqlErrorCode::InsufficientResources);
}

#[test]
fn lateral_and_qualify_keep_unmatched_rows() {
    let db = Database::new();
    let mut session = SqlSession::new();
    let result = db.evaluate_sql(&mut session, "
        WITH tasks(n) AS (VALUES (2),(4)), events(n,v) AS (VALUES (2,3),(2,7))
        SELECT t.n, x.v FROM tasks t LEFT JOIN LATERAL
            (SELECT v FROM events e WHERE e.n=t.n) x ON TRUE
        QUALIFY ROW_NUMBER() OVER (PARTITION BY t.n ORDER BY v DESC)=1 ORDER BY t.n").unwrap();
    assert_eq!(result.rows, vec![vec![Integer(2), Integer(7)], vec![Integer(4), Null]]);
}

#[test]
fn arrays_json_and_grouping_limits() {
    let db = Database::new();
    let mut session = SqlSession::new();
    assert_eq!(db.evaluate_sql(&mut session,
        r#"SELECT x, i FROM UNNEST(ARRAY[JSON_VALUE('{"x":17}', '$.x' RETURNING INTEGER), NULL])
           WITH ORDINALITY AS vals(x,i) ORDER BY i"#).unwrap().rows,
        vec![vec![Integer(17), BigInt(1)], vec![Null, BigInt(2)]]);
    let keys = vec!["n"; 70].join(",");
    let sql = format!("SELECT COUNT(*) FROM (VALUES (1)) t(n) GROUP BY CUBE({keys})");
    assert_eq!(db.evaluate_sql(&mut session, &sql).unwrap_err().code(), SqlErrorCode::ProgramLimitExceeded);
    assert!(db.evaluate_sql(&mut session, "SELECT * FROM generate_series(1,3,0)").is_err());
}

#[test]
fn ordinary_union_in_recursive_scope_and_null_skipping_frames() {
    let db = Database::new();
    let mut s = SqlSession::new();
    let rows = db.evaluate_sql(&mut s, "
        WITH RECURSIVE stream(k,v) AS (VALUES (1,NULL),(2,6) UNION ALL VALUES (3,7),(4,NULL))
        SELECT FIRST_VALUE(v) IGNORE NULLS OVER w, LAST_VALUE(v) IGNORE NULLS OVER w,
               NTH_VALUE(v,2) IGNORE NULLS OVER w, FIRST_VALUE(v) RESPECT NULLS OVER w
        FROM stream WINDOW w AS (ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)
        ORDER BY k").unwrap().rows;
    assert_eq!(rows,vec![vec![Integer(6),Integer(7),Integer(7),Null];4]);
}
