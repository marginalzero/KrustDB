#![cfg(feature = "sql")]

use krustdb_engine::{Database, Session, sql::{SqlExecOptions, SqlSession, SqlValue}};

fn fixture() -> (Database, SqlSession) {
    let (mut db, mut q, mut sql) = (Database::new(), Session::default(), SqlSession::new());
    db.evaluate(&mut q, "a:([]idx:til 71;k:71#0N 0 1 3 5;s:71#`x``y);b:([]rid:til 43;k:43#3 1 1 2 0N;s:43#``z`x)").unwrap();
    for name in ["a", "b"] {
        db.register_sql_table(&mut sql, name, name).unwrap();
    }
    (db, sql)
}

#[test]
fn equality_indexes_preserve_duplicate_order_nulls_and_outer_rows() {
    let (db, mut sql) = fixture();
    for kind in ["INNER", "LEFT", "RIGHT", "FULL"] {
        for condition in [
            "a.k=b.k", "b.k=a.k", "a.s=b.s", "a.k IS NOT DISTINCT FROM b.k",
            "a.k=b.k AND b.s=a.s", "b.k IS NOT DISTINCT FROM a.k AND a.s=b.s",
            "a.k=b.k AND (b.s IS NOT DISTINCT FROM a.s AND b.k=a.k)",
            "a.s IS NOT DISTINCT FROM b.s AND b.k IS NOT DISTINCT FROM a.k",
        ] {
            let query = format!("SELECT a.idx,b.rid FROM a {kind} JOIN b ON {condition}");
            let result = db.evaluate_sql(&mut sql, &query).unwrap();
            let reference = db.evaluate_sql(&mut sql, &format!("{query} AND TRUE")).unwrap();
            assert_eq!(result, reference, "{query}");
        }
        let using = db.evaluate_sql(&mut sql, &format!("SELECT k,a.idx,b.rid FROM a {kind} JOIN b USING(k)")).unwrap();
        let reference = db.evaluate_sql(&mut sql, &format!(
            "SELECT COALESCE(a.k,b.k),a.idx,b.rid FROM a {kind} JOIN b ON a.k=b.k AND TRUE"
        )).unwrap();
        assert_eq!(using.rows, reference.rows, "{kind}");
        let pair = db.evaluate_sql(&mut sql, &format!("SELECT k,s,a.idx,b.rid FROM a {kind} JOIN b USING(k,s)")).unwrap();
        let reference = db.evaluate_sql(&mut sql, &format!(
            "SELECT COALESCE(a.k,b.k),COALESCE(a.s,b.s),a.idx,b.rid FROM a {kind} JOIN b ON a.k=b.k AND b.s=a.s AND TRUE"
        )).unwrap();
        assert_eq!(pair.rows, reference.rows, "{kind} USING(k,s)");
    }
}

#[test]
fn equality_indexes_handle_disjoint_ranges_and_sparse_integer_extremes() {
    let (db, mut sql) = fixture();
    for (a, b) in [
        ("idx-40", "rid-45"),
        ("idx-1", "rid+1000"),
        ("CASE WHEN idx=0 THEN 9223372036854775807 ELSE -idx END", "-rid"),
        ("CASE WHEN idx<4 THEN NULL ELSE idx%3 END", "CASE WHEN rid<5 THEN NULL ELSE rid%3 END"),
    ] {
        for op in ["=", "IS NOT DISTINCT FROM"] {
            let query = format!(
                "SELECT l.idx,r.rid FROM (SELECT idx,{a} AS x FROM a) l FULL JOIN (SELECT rid,{b} AS x FROM b) r ON l.x {op} r.x"
            );
            let reference = db.evaluate_sql(&mut sql, &format!("{query} AND TRUE")).unwrap();
            assert_eq!(db.evaluate_sql(&mut sql, &query).unwrap(), reference, "{query}");
        }
    }
}

#[test]
fn joins_still_enforce_output_limits_and_residual_predicates() {
    let (db, sql) = fixture();
    let opts = SqlExecOptions { max_rows: Some(100), ..Default::default() };
    for query in ["SELECT * FROM a JOIN b USING(k)", "SELECT * FROM a FULL JOIN b ON a.idx=b.rid+100",
                  "SELECT * FROM a FULL JOIN b ON a.k=b.k AND a.s=b.s", "SELECT * FROM a FULL JOIN b USING(s,k)"] {
        let err = db.evaluate_sql_with_options(&sql, query, &opts).unwrap_err();
        assert_eq!(err.sqlstate(), "53000");
    }
    let result = db.evaluate_sql_with_options(&sql,
        "SELECT a.idx FROM a JOIN b ON a.k=b.k AND a.idx=2 AND b.rid=1", &opts).unwrap();
    assert_eq!(result.rows, vec![vec![SqlValue::BigInt(2)]]);
}

#[test]
fn direct_aggregates_and_pages_match_buffered_execution() {
    let (db, mut sql) = fixture();
    for agg in ["SUM(k)", "COUNT(k)", "COUNT(*)", "SUM(idx)"] {
        for test in ["idx>40", "k=0", "k<1", "k<>3", "idx<0", "k>=1"] {
            let src = format!("SELECT {agg} FROM a WHERE {test}");
            assert_eq!(db.evaluate_sql(&mut sql, &src).unwrap(),
                db.evaluate_sql(&mut sql, &format!("{src} AND TRUE")).unwrap(), "{src}");
        }
    }
    for order in ["", "ORDER BY k", "ORDER BY k DESC", "ORDER BY k NULLS FIRST",
                  "ORDER BY k DESC NULLS LAST", "ORDER BY 2 DESC", "ORDER BY idx"] {
        for window in ["LIMIT 0", "LIMIT 3", "LIMIT 15 OFFSET 7", "LIMIT 2 OFFSET 71"] {
            let suffix = format!("{order} {window}");
            let src = format!("SELECT idx,k,s FROM a WHERE idx>3 {suffix}");
            let reference = format!("SELECT idx,k,s FROM a WHERE idx>3 AND TRUE {suffix}");
            assert_eq!(db.evaluate_sql(&mut sql, &src).unwrap(),
                db.evaluate_sql(&mut sql, &reference).unwrap(), "{src}");
        }
    }
    let sum = db.prepare_sql(&sql, "SELECT SUM(k) FROM a WHERE idx > $1").unwrap();
    for x in [1, 55, 1000] {
        let bound = [SqlValue::BigInt(x)];
        let result = db.execute_prepared(&sql, &sum, &bound).unwrap();
        let reference = db.evaluate_sql(&mut sql, &format!("SELECT SUM(k) FROM a WHERE idx>{x} AND TRUE")).unwrap();
        assert_eq!(result, reference);
    }
}

#[test]
fn columnar_scan_preserves_errors_limits_and_decimal_width() {
    let (mut db, mut q, mut sql) = (Database::new(), Session::default(), SqlSession::new());
    db.evaluate(&mut q, "t:([]id:1 2 3;v:9223372036854775806 9223372036854775806 0N)").unwrap();
    db.register_sql_table(&mut sql, "t", "t").unwrap();
    let result = db.evaluate_sql(&mut sql, "SELECT SUM(v) FROM t").unwrap();
    assert_eq!(result.rows[0][0], SqlValue::Decimal { coeff: 18446744073709551612, scale: 0 });
    let opts = SqlExecOptions { max_rows: Some(2), ..Default::default() };
    for src in ["SELECT COUNT(*) FROM t", "SELECT id FROM t ORDER BY id LIMIT 1"] {
        let err = db.evaluate_sql_with_options(&sql, src, &opts).unwrap_err();
        assert_eq!(err.sqlstate(), "53000");
    }
    let page = db.prepare_sql(&sql, "SELECT id FROM t LIMIT 1").unwrap();
    db.evaluate(&mut q, "t:([]id:1 2 3;v:1 2 0W)").unwrap();
    assert_eq!(db.execute_prepared(&sql, &page, &[]).unwrap_err().sqlstate(), "22003");
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT COUNT(*) FROM t").unwrap_err().sqlstate(), "22003");
}
