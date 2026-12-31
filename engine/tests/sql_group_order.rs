#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{SqlField, SqlSession, SqlType, SqlValue, decimal::format_decimal},
};

fn load_trades(db: &mut Database, q: &mut Session) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .expect("load trades");
}

#[test]
fn aggregates_empty_sum_and_max_bigint_decimal_sum() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    // AGG-01, AGG-02
    let r = db
        .evaluate_sql(
            &mut sql,
            "SELECT COUNT(*), COUNT(sym), COUNT(DISTINCT sym), SUM(qty), MIN(qty), MAX(qty), AVG(qty), SUM(px), AVG(px) FROM trades",
        )
        .unwrap();
    assert_eq!(r.rows[0][0], SqlValue::BigInt(8));
    assert_eq!(r.rows[0][1], SqlValue::BigInt(7));
    assert_eq!(r.rows[0][2], SqlValue::BigInt(3));
    assert_eq!(r.rows[0][3], SqlValue::BigInt(61));
    assert_eq!(r.rows[0][4], SqlValue::Integer(3));
    assert_eq!(r.rows[0][5], SqlValue::Integer(20));
    let SqlValue::Decimal { coeff: qavg, scale: qs } = r.rows[0][6] else { panic!() };
    assert_eq!(format_decimal(qavg, qs), "8.714286");
    assert_eq!(r.rows[0][7], SqlValue::Decimal { coeff: 755, scale: 0 });
    let SqlValue::Decimal { coeff: pavg, scale: ps } = r.rows[0][8] else { panic!() };
    assert_eq!(format_decimal(pavg, ps), "107.857143");

    // Empty SUM returns typed NULL (not 0).
    let empty = db
        .evaluate_sql(&mut sql, "SELECT COUNT(*), SUM(qty), SUM(px), AVG(qty) FROM trades WHERE id < 0")
        .unwrap();
    assert_eq!(
        empty.rows[0],
        vec![SqlValue::BigInt(0), SqlValue::Null, SqlValue::Null, SqlValue::Null]
    );
    assert_eq!(empty.fields[1].data_type, SqlType::BigInt);
    assert_eq!(empty.fields[2].data_type, SqlType::Decimal { precision: 38, scale: 0 });

    // NUM-10: Two maximum BIGINTs sum to 18446744073709551614 in DECIMAL(38,0).
    let fields = vec![SqlField::computed("v", SqlType::BigInt, false)];
    let rows = vec![vec![SqlValue::BigInt(i64::MAX)], vec![SqlValue::BigInt(i64::MAX)]];
    sql.register_native_table("maxb", fields, rows).unwrap();
    let max_sum = db.evaluate_sql(&mut sql, "SELECT SUM(v) FROM maxb").unwrap();
    assert_eq!(max_sum.fields[0].data_type, SqlType::Decimal { precision: 38, scale: 0 });
    assert_eq!(
        max_sum.rows[0][0],
        SqlValue::Decimal { coeff: 18_446_744_073_709_551_614, scale: 0 }
    );
}

#[test]
fn group_by_having_filter_and_vwap() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    // GRP-01 + HAVING
    let grp = db
        .evaluate_sql(
            &mut sql,
            "SELECT sym, COUNT(*), SUM(qty) FROM trades GROUP BY sym HAVING SUM(qty) > 10 ORDER BY SUM(qty) DESC",
        )
        .unwrap();
    assert_eq!(
        grp.rows,
        vec![
            vec![SqlValue::Varchar("A".into()), SqlValue::BigInt(4), SqlValue::BigInt(40)],
            vec![SqlValue::Varchar("B".into()), SqlValue::BigInt(2), SqlValue::BigInt(11)],
        ]
    );

    // AGG-08: FILTER (WHERE ...)
    let filt = db
        .evaluate_sql(
            &mut sql,
            "SELECT COUNT(*) FILTER (WHERE side = 'B'), SUM(qty) FILTER (WHERE side = 'B'), SUM(qty) FILTER (WHERE side = 'S') FROM trades",
        )
        .unwrap();
    assert_eq!(
        filt.rows[0],
        vec![SqlValue::BigInt(5), SqlValue::BigInt(33), SqlValue::BigInt(28)]
    );

    // MKT-07: Exact notional 6,085 on valid priced weight 55 -> VWAP 110.636364
    let vwap = db
        .evaluate_sql(
            &mut sql,
            "SELECT SUM(px * qty), SUM(qty) FILTER (WHERE px IS NOT NULL), ROUND(SUM(px * qty) / SUM(qty) FILTER (WHERE px IS NOT NULL), 6) FROM trades",
        )
        .unwrap();
    assert_eq!(vwap.rows[0][0], SqlValue::Decimal { coeff: 6085, scale: 0 });
    assert_eq!(vwap.rows[0][1], SqlValue::BigInt(55));
    let SqlValue::Decimal { coeff, scale } = vwap.rows[0][2] else { panic!() };
    assert_eq!(format_decimal(coeff, scale), "110.636364");

    // Ungrouped column rejected with 42803
    let err = db.evaluate_sql(&mut sql, "SELECT sym, venue FROM trades GROUP BY sym").unwrap_err();
    assert_eq!(err.sqlstate(), "42803");
}

#[test]
fn ordering_null_placement_distinct_and_pagination_with_ties() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    // ORD-01: px ASC (NULLS LAST) & px DESC (NULLS FIRST)
    let asc = db.evaluate_sql(&mut sql, "SELECT id FROM trades ORDER BY px ASC").unwrap();
    let asc_ids: Vec<i64> = asc.rows.into_iter().map(|r| match r[0] { SqlValue::BigInt(n) => n, _ => panic!() }).collect();
    assert_eq!(asc_ids, vec![7, 4, 1, 2, 8, 3, 6, 5]);

    let desc = db.evaluate_sql(&mut sql, "SELECT id FROM trades ORDER BY px DESC").unwrap();
    let desc_ids: Vec<i64> = desc.rows.into_iter().map(|r| match r[0] { SqlValue::BigInt(n) => n, _ => panic!() }).collect();
    assert_eq!(desc_ids, vec![5, 6, 3, 8, 2, 1, 4, 7]);

    // ORD-02: sym ASC NULLS LAST, ts DESC, id ASC
    let multi = db.evaluate_sql(&mut sql, "SELECT id FROM trades ORDER BY sym ASC NULLS LAST, ts DESC, id ASC").unwrap();
    let multi_ids: Vec<i64> = multi.rows.into_iter().map(|r| match r[0] { SqlValue::BigInt(n) => n, _ => panic!() }).collect();
    assert_eq!(multi_ids, vec![8, 2, 3, 1, 5, 4, 6, 7]);

    // ORD-07: OFFSET 2 FETCH 3
    let page = db.evaluate_sql(&mut sql, "SELECT id FROM trades ORDER BY id ASC OFFSET 2 ROWS FETCH FIRST 3 ROWS ONLY").unwrap();
    let page_ids: Vec<i64> = page.rows.into_iter().map(|r| match r[0] { SqlValue::BigInt(n) => n, _ => panic!() }).collect();
    assert_eq!(page_ids, vec![3, 4, 5]);

    // ORD-11: FETCH FIRST 2 WITH TIES ordered by ts (IDs 2 and 3 tie at ts=0)
    let ties = db.evaluate_sql(&mut sql, "SELECT id FROM trades ORDER BY ts ASC FETCH FIRST 2 ROWS WITH TIES").unwrap();
    let ties_ids: Vec<i64> = ties.rows.into_iter().map(|r| match r[0] { SqlValue::BigInt(n) => n, _ => panic!() }).collect();
    assert_eq!(ties_ids, vec![1, 2, 3]);

    // REL-05: DISTINCT on (sym, venue) -> 6 pairs
    let dist = db.evaluate_sql(&mut sql, "SELECT DISTINCT sym, venue FROM trades").unwrap();
    assert_eq!(dist.rows.len(), 6);
}
