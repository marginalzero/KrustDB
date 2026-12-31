#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{SqlSession, SqlValue},
};

fn setup_fixtures(db: &mut Database, q: &mut Session, sql: &mut SqlSession) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .unwrap();
    db.evaluate(q, "l:([]l:1 2 3 4 5i;k:`a`a`b``c)").unwrap();
    db.evaluate(q, "rr:([]r:10 11 12 13 14i;k:`a`a`b``d;v:7 0N 9 8 0i)").unwrap();
    db.evaluate(q, "u:([]x:1 1 2 0N 0Ni)").unwrap();
    db.evaluate(q, "v:([]x:1 3 0Ni)").unwrap();
    db.evaluate(q, "dim:([]sym:`A`B`D;sector:`Tech`Tech`Other)").unwrap();
    db.evaluate(q, "e:0#trades").unwrap();
    for name in ["trades", "l", "rr", "u", "v", "dim", "e"] {
        db.register_sql_table(sql, name, name).unwrap();
    }
}

#[test]
fn joins_inner_outer_null_safe_using_and_scope() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    setup_fixtures(&mut db, &mut q, &mut sql);

    // JON-01..04: 5 inner, 7 left, 7 right, 9 full
    let inner = db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l INNER JOIN rr ON l.k = rr.k").unwrap();
    assert_eq!(inner.rows.len(), 5);

    let left = db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l LEFT JOIN rr ON l.k = rr.k").unwrap();
    assert_eq!(left.rows.len(), 7);
    assert!(left.fields[1].nullable);

    let right = db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l RIGHT JOIN rr ON l.k = rr.k").unwrap();
    assert_eq!(right.rows.len(), 7);
    assert!(right.fields[0].nullable);

    let full = db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l FULL JOIN rr ON l.k = rr.k").unwrap();
    assert_eq!(full.rows.len(), 9);

    // JON-05: IS NOT DISTINCT FROM -> 6 inner, 8 full
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l INNER JOIN rr ON l.k IS NOT DISTINCT FROM rr.k").unwrap().rows.len(),
        6
    );
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l FULL JOIN rr ON l.k IS NOT DISTINCT FROM rr.k").unwrap().rows.len(),
        8
    );

    // JON-06: CROSS JOIN -> 25
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT l, r FROM l CROSS JOIN rr").unwrap().rows.len(), 25);

    // JON-08: ON vs WHERE on LEFT JOIN
    let on_res = db
        .evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l LEFT JOIN rr ON l.k = rr.k AND v = 7 ORDER BY l.l, rr.r")
        .unwrap();
    assert_eq!(on_res.rows.len(), 5);
    assert_eq!(on_res.rows[0], vec![SqlValue::Integer(1), SqlValue::Integer(10)]);
    assert_eq!(on_res.rows[2], vec![SqlValue::Integer(3), SqlValue::Null]);

    let where_res = db
        .evaluate_sql(&mut sql, "SELECT l.l, rr.r FROM l LEFT JOIN rr ON l.k = rr.k WHERE v = 7 ORDER BY l.l, rr.r")
        .unwrap();
    assert_eq!(where_res.rows.len(), 2);

    // JON-11: FULL JOIN USING(k) merges k and retains unmatched right 'd'
    let using_res = db
        .evaluate_sql(&mut sql, "SELECT * FROM l FULL JOIN rr USING(k)")
        .unwrap();
    assert_eq!(using_res.fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["k", "l", "r", "v"]);
    assert_eq!(using_res.rows.len(), 9);
    assert!(using_res.rows.iter().any(|r| r[0] == SqlValue::Varchar("d".into()) && r[1] == SqlValue::Null));

    // JON-25: comma-product vs explicit JOIN scope barrier
    let scope_err = db
        .evaluate_sql(&mut sql, "SELECT * FROM l a, rr b JOIN l c ON a.k = c.k")
        .unwrap_err();
    assert_eq!(scope_err.sqlstate(), "42P01");

    // BND-07 & BND-08: duplicate alias & ambiguous column
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT 1 FROM l a CROSS JOIN rr a").unwrap_err().sqlstate(),
        "42712"
    );
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT k FROM l JOIN rr ON l.k = rr.k").unwrap_err().sqlstate(),
        "42702"
    );
}

#[test]
fn set_operations_precedence_and_multiplicities() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    setup_fixtures(&mut db, &mut q, &mut sql);

    // SET-01..04
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u UNION ALL SELECT x FROM v").unwrap().rows.len(), 8);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u UNION SELECT x FROM v").unwrap().rows.len(), 4);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u INTERSECT SELECT x FROM v").unwrap().rows.len(), 2);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u INTERSECT ALL (SELECT x FROM v UNION ALL SELECT x FROM v)").unwrap().rows.len(), 4);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u EXCEPT SELECT x FROM v").unwrap().rows, vec![vec![SqlValue::Integer(2)]]);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT x FROM u EXCEPT ALL SELECT x FROM v").unwrap().rows.len(), 3);

    // SET-07: INTERSECT binds tighter than UNION
    let prec = db.evaluate_sql(&mut sql, "SELECT 1 UNION SELECT 2 INTERSECT SELECT 2 ORDER BY 1").unwrap();
    assert_eq!(prec.rows, vec![vec![SqlValue::Integer(1)], vec![SqlValue::Integer(2)]]);

    let paren = db.evaluate_sql(&mut sql, "(SELECT 1 UNION SELECT 2) INTERSECT SELECT 2").unwrap();
    assert_eq!(paren.rows, vec![vec![SqlValue::Integer(2)]]);

    // SET-12: outer ORDER BY uses left branch label, rejects right-only label
    let lbl = db.evaluate_sql(&mut sql, "SELECT 2 AS a UNION SELECT 1 AS b ORDER BY a").unwrap();
    assert_eq!(lbl.rows, vec![vec![SqlValue::Integer(1)], vec![SqlValue::Integer(2)]]);
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT 2 AS a UNION SELECT 1 AS b ORDER BY b").unwrap_err().sqlstate(),
        "42703"
    );
}

#[test]
fn subqueries_correlation_quantifiers_and_ctes() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    setup_fixtures(&mut db, &mut q, &mut sql);

    // SUB-01 & SUB-02: scalar cardinality & width
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT (SELECT id FROM e)").unwrap().rows, vec![vec![SqlValue::Null]]);
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT (SELECT x FROM u WHERE x = 1)").unwrap_err().sqlstate(), "21000");
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT (SELECT id, px FROM e)").unwrap_err().sqlstate(), "42601");

    // SUB-03, SUB-04, SUB-06: correlated count, sum, ordered limit 1
    let ccount = db.evaluate_sql(&mut sql, "SELECT (SELECT COUNT(*) FROM rr WHERE rr.k = l.k) FROM l ORDER BY l.l").unwrap();
    assert_eq!(
        ccount.rows,
        vec![
            vec![SqlValue::BigInt(2)],
            vec![SqlValue::BigInt(2)],
            vec![SqlValue::BigInt(1)],
            vec![SqlValue::BigInt(0)],
            vec![SqlValue::BigInt(0)],
        ]
    );
    let ctop = db.evaluate_sql(&mut sql, "SELECT (SELECT r FROM rr WHERE rr.k = l.k ORDER BY r DESC LIMIT 1) FROM l ORDER BY l.l").unwrap();
    assert_eq!(
        ctop.rows,
        vec![
            vec![SqlValue::Integer(11)],
            vec![SqlValue::Integer(11)],
            vec![SqlValue::Integer(12)],
            vec![SqlValue::Null],
            vec![SqlValue::Null],
        ]
    );

    // SUB-07, SUB-08, SUB-09: EXISTS vs NOT IN with NULL
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT l FROM l WHERE NOT EXISTS (SELECT 1 FROM rr WHERE rr.k = l.k) ORDER BY l").unwrap().rows, vec![vec![SqlValue::Integer(4)], vec![SqlValue::Integer(5)]]);
    assert!(db.evaluate_sql(&mut sql, "SELECT l FROM l WHERE k NOT IN (SELECT k FROM rr)").unwrap().rows.is_empty());
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT l FROM l WHERE k NOT IN (SELECT k FROM rr WHERE k IS NOT NULL)").unwrap().rows, vec![vec![SqlValue::Integer(5)]]);

    // SUB-10: ANY / ALL with NULL
    let q1 = db.evaluate_sql(&mut sql, "WITH t(x) AS (VALUES (1), (NULL)) SELECT 2 > ANY (SELECT x FROM t), 2 > ALL (SELECT x FROM t)").unwrap();
    assert_eq!(q1.rows[0], vec![SqlValue::Boolean(true), SqlValue::Null]);
    let q3 = db.evaluate_sql(&mut sql, "WITH t(x) AS (VALUES (3), (NULL)) SELECT 2 > ANY (SELECT x FROM t), 2 > ALL (SELECT x FROM t)").unwrap();
    assert_eq!(q3.rows[0], vec![SqlValue::Null, SqlValue::Boolean(false)]);

    // SUB-11: multi-column tuple IN with NULL
    let tup = db.evaluate_sql(&mut sql, "SELECT (1, NULL) IN (VALUES (2, NULL)), (1, NULL) IN (VALUES (1, 5))").unwrap();
    assert_eq!(tup.rows[0], vec![SqlValue::Boolean(false), SqlValue::Null]);

    // SUB-13 & SUB-14: nested correlation & grouped outer HAVING correlation
    let nested = db.evaluate_sql(&mut sql, "SELECT l FROM l WHERE EXISTS (SELECT 1 FROM rr WHERE EXISTS (SELECT 1 FROM u WHERE rr.k = l.k AND x = l.l)) ORDER BY l").unwrap();
    assert_eq!(nested.rows, vec![vec![SqlValue::Integer(1)], vec![SqlValue::Integer(2)]]);
    let grp_corr = db.evaluate_sql(&mut sql, "SELECT k FROM l GROUP BY k HAVING (SELECT COUNT(*) FROM rr WHERE rr.k = l.k) > 1").unwrap();
    assert_eq!(grp_corr.rows, vec![vec![SqlValue::Varchar("a".into())]]);

    // CTE-02, CTE-03, CTE-04, CTE-05, CTE-07
    let cte_chain = db
        .evaluate_sql(
            &mut sql,
            "WITH s AS (SELECT * FROM trades WHERE sym IS NOT NULL), t AS (SELECT sym, SUM(qty) AS total FROM s GROUP BY sym) SELECT * FROM t WHERE total > 10 ORDER BY sym",
        )
        .unwrap();
    assert_eq!(
        cte_chain.rows,
        vec![
            vec![SqlValue::Varchar("A".into()), SqlValue::BigInt(40)],
            vec![SqlValue::Varchar("B".into()), SqlValue::BigInt(11)],
        ]
    );
    let cte_self = db
        .evaluate_sql(&mut sql, "WITH a AS (SELECT id FROM trades WHERE sym = 'A') SELECT x.id, y.id FROM a x JOIN a y ON x.id < y.id ORDER BY 1, 2")
        .unwrap();
    assert_eq!(cte_self.rows.len(), 6);
    assert_eq!(db.evaluate_sql(&mut sql, "WITH a AS (SELECT 1), a AS (SELECT 2) SELECT * FROM a").unwrap_err().sqlstate(), "42712");
    assert_eq!(db.evaluate_sql(&mut sql, "WITH a AS (SELECT * FROM a) SELECT * FROM a").unwrap_err().sqlstate(), "42P01");
    assert_eq!(db.evaluate_sql(&mut sql, "WITH a AS (SELECT missing FROM e) SELECT 1").unwrap_err().sqlstate(), "42703");
}
