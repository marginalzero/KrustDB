#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{SqlSession, SqlType, SqlValue, decimal::format_decimal},
};

fn load_trades(db: &mut Database, q: &mut Session) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .expect("load trades");
}

#[test]
fn three_valued_logic_and_qty_filter() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    // qty > 6: true 1,2,6,8; unknown 3
    let gt = db.evaluate_sql(&mut sql, "SELECT id FROM trades WHERE qty > 6").unwrap();
    assert_eq!(
        gt.rows.iter().map(|r| &r[0]).collect::<Vec<_>>(),
        vec![&SqlValue::BigInt(1), &SqlValue::BigInt(2), &SqlValue::BigInt(6), &SqlValue::BigInt(8)]
    );

    let unk = db.evaluate_sql(&mut sql, "SELECT id FROM trades WHERE (qty > 6) IS UNKNOWN").unwrap();
    assert_eq!(unk.rows, vec![vec![SqlValue::BigInt(3)]]);

    let taut = db.evaluate_sql(&mut sql, "SELECT id FROM trades WHERE qty > 6 OR qty <= 6").unwrap();
    assert_eq!(taut.rows.len(), 7);

    // Truth table checks
    let tt = db
        .evaluate_sql(
            &mut sql,
            "SELECT TRUE AND NULL, FALSE AND NULL, TRUE OR NULL, FALSE OR NULL, NULL IS DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM NULL",
        )
        .unwrap();
    assert_eq!(
        tt.rows[0],
        vec![
            SqlValue::Null,
            SqlValue::Boolean(false),
            SqlValue::Boolean(true),
            SqlValue::Null,
            SqlValue::Boolean(false),
            SqlValue::Boolean(true),
        ]
    );

    // BETWEEN and NOT BETWEEN
    let btw = db.evaluate_sql(&mut sql, "SELECT id FROM trades WHERE qty BETWEEN 5 AND 10").unwrap();
    assert_eq!(
        btw.rows,
        vec![
            vec![SqlValue::BigInt(1)],
            vec![SqlValue::BigInt(4)],
            vec![SqlValue::BigInt(5)],
            vec![SqlValue::BigInt(6)],
            vec![SqlValue::BigInt(8)],
        ]
    );
    let nbtw = db.evaluate_sql(&mut sql, "SELECT id FROM trades WHERE qty NOT BETWEEN 5 AND 10").unwrap();
    assert_eq!(nbtw.rows, vec![vec![SqlValue::BigInt(2)], vec![SqlValue::BigInt(7)]]);

    // IN / NOT IN with NULL
    let in_null = db.evaluate_sql(&mut sql, "SELECT 1 IN (1, NULL), 2 IN (1, NULL), 2 NOT IN (1, NULL)").unwrap();
    assert_eq!(
        in_null.rows[0],
        vec![SqlValue::Boolean(true), SqlValue::Null, SqlValue::Null]
    );
}

#[test]
fn exact_decimal_and_checked_integer_arithmetic() {
    let db = Database::new();
    let mut sql = SqlSession::new();

    let res = db
        .evaluate_sql(
            &mut sql,
            "SELECT 0.10 + 0.20, 1.20 * 3.40, 1.00 / 4.00, 1.0 / 3.0, 2.0 / 3.0, ROUND(1.005, 2), ROUND(-1.005, 2)",
        )
        .unwrap();
    // Bare 0.10 and 0.20 count significant whole digits -> DECIMAL(2,2); sum -> DECIMAL(3,2).
    assert_eq!(res.fields[0].data_type, SqlType::Decimal { precision: 3, scale: 2 });
    assert_eq!(res.fields[1].data_type, SqlType::Decimal { precision: 6, scale: 4 });
    // Explicit DECIMAL(3,2) operands per NUM-05:
    let num05 = db
        .evaluate_sql(
            &mut sql,
            "SELECT CAST('0.10' AS DECIMAL(3,2)) + CAST('0.20' AS DECIMAL(3,2)), CAST('1.20' AS DECIMAL(3,2)) * CAST('3.40' AS DECIMAL(3,2)), CAST('1.00' AS DECIMAL(3,2)) / CAST('4.00' AS DECIMAL(3,2))",
        )
        .unwrap();
    assert_eq!(num05.fields[0].data_type, SqlType::Decimal { precision: 4, scale: 2 });
    assert_eq!(num05.fields[1].data_type, SqlType::Decimal { precision: 6, scale: 4 });
    assert_eq!(num05.fields[2].data_type, SqlType::Decimal { precision: 9, scale: 6 });
    let formatted: Vec<String> = res.rows[0]
        .iter()
        .map(|v| match v {
            SqlValue::Decimal { coeff, scale } => format_decimal(*coeff, *scale),
            other => panic!("expected decimal, got {other:?}"),
        })
        .collect();
    assert_eq!(
        formatted,
        vec!["0.30", "4.0800", "0.250000", "0.333333", "0.666667", "1.01", "-1.01"]
    );

    // Full 64-bit computed BIGINT retains i64::MIN independently of validity.
    let min_b = db
        .evaluate_sql(&mut sql, "SELECT -9223372036854775807 - 1")
        .unwrap();
    assert_eq!(min_b.rows[0], vec![SqlValue::BigInt(i64::MIN)]);

    // Checked overflow and division by zero.
    let ovf = db.evaluate_sql(&mut sql, "SELECT 9223372036854775807 + 1").unwrap_err();
    assert_eq!(ovf.sqlstate(), "22003");
    let min_div = db.evaluate_sql(&mut sql, "SELECT -9223372036854775808 / -1").unwrap_err();
    assert_eq!(min_div.sqlstate(), "22003");
    let div0 = db.evaluate_sql(&mut sql, "SELECT 5 / 0").unwrap_err();
    assert_eq!(div0.sqlstate(), "22012");

    // Truncating integer division & remainder.
    let idiv = db.evaluate_sql(&mut sql, "SELECT -7 / 3, -7 % 3").unwrap();
    assert_eq!(idiv.rows[0], vec![SqlValue::Integer(-2), SqlValue::Integer(-1)]);
}

#[test]
fn values_case_coalesce_nullif_text_and_temporal() {
    let db = Database::new();
    let mut sql = SqlSession::new();

    // VALUES with mixed int widths and nulls
    let vals = db
        .evaluate_sql(&mut sql, "VALUES (1, 'a'), (2147483648, NULL)")
        .unwrap();
    assert_eq!(vals.fields[0].data_type, SqlType::BigInt);
    assert_eq!(vals.fields[1].data_type, SqlType::Varchar);
    assert!(vals.fields[1].nullable);
    assert_eq!(vals.rows.len(), 2);
    assert_eq!(vals.rows[0][0], SqlValue::BigInt(1));
    assert_eq!(vals.rows[1][1], SqlValue::Null);

    // Dead branch fault suppression in CASE and COALESCE
    let dead = db
        .evaluate_sql(
            &mut sql,
            "SELECT CASE WHEN 1=1 THEN 42 ELSE 1/0 END, COALESCE(7, 1/0), NULLIF(5, 5)",
        )
        .unwrap();
    assert_eq!(dead.rows[0], vec![SqlValue::Integer(42), SqlValue::Integer(7), SqlValue::Null]);

    // Text functions & LIKE ESCAPE
    let txt = db
        .evaluate_sql(
            &mut sql,
            "SELECT CHAR_LENGTH('Aé😀'), OCTET_LENGTH('Aé😀'), SUBSTRING('Aé😀', 2, 1), POSITION('😀' IN 'Aé😀'), 'a_b' LIKE 'a!_b' ESCAPE '!', 'hi' || NULL",
        )
        .unwrap();
    assert_eq!(
        txt.rows[0],
        vec![
            SqlValue::BigInt(3),
            SqlValue::BigInt(7),
            SqlValue::Varchar("é".into()),
            SqlValue::BigInt(3),
            SqlValue::Boolean(true),
            SqlValue::Null,
        ]
    );

    // Temporal leap years & nanosecond precision
    assert!(db.evaluate_sql(&mut sql, "SELECT DATE '2000-02-29', DATE '2024-02-29'").is_ok());
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT DATE '1900-02-29'").unwrap_err().sqlstate(), "22008");
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT DATE '2100-02-29'").unwrap_err().sqlstate(), "22008");

    let diff = db
        .evaluate_sql(
            &mut sql,
            "SELECT TIMESTAMPTZ '2000-01-01 00:00:00.000000001Z' - TIMESTAMPTZ '2000-01-01 00:00:00.000000000Z'",
        )
        .unwrap();
    assert_eq!(diff.rows[0], vec![SqlValue::IntervalDayTime(1)]);

    let ext = db
        .evaluate_sql(&mut sql, "SELECT EXTRACT(isodow FROM DATE '2021-01-01')")
        .unwrap();
    assert_eq!(ext.rows[0], vec![SqlValue::BigInt(5)]);
}
