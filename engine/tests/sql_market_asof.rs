#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{AsofOp, AsofRequest, AsofTolerance, SqlErrorCode, SqlSession, SqlType, SqlValue},
};

fn build_market_db() -> (Database, SqlSession) {
    let mut db = Database::new();
    let mut q = Session::default();
    db.evaluate(
        &mut q,
        "trades:([] id:1 2 3 4 5 6 7 8; sym:`A`A`A`B`B`C``A; ts:-1 0 0 1 1000000000 59999999999 60000000000 60000000001; px:100 101 103 99 0N 200 50 102; qty:10 20 0N 5 6 7 3 10i; side:`B`S`B`S`B`B`S`B; venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .unwrap();
    db.evaluate(
        &mut q,
        "quotes:([] qid:11 12 13 14 15 16 17; sym:`A`A`A`A`B`C`; ts:-2 0 0 60000000000 2 60000000000 0; bid:98 99 100 105 97 199 88)",
    )
    .unwrap();
    let mut sql = SqlSession::new();
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();
    db.register_sql_table(&mut sql, "quotes", "quotes").unwrap();
    (db, sql)
}

fn qids(res: &krustdb_engine::sql::SqlResult) -> Vec<Option<i64>> {
    res.rows
        .iter()
        .map(|r| match r[2] {
            SqlValue::BigInt(v) => Some(v),
            SqlValue::Null => None,
            ref other => panic!("unexpected qid value {other:?}"),
        })
        .collect()
}

#[test]
fn native_asof_all_four_directions_and_tie_breakers() {
    let (db, sql) = build_market_db();

    let cases = [
        (AsofOp::LtEq, vec![Some(11), Some(13), Some(13), None, Some(15), None, None, Some(14)]),
        (AsofOp::Lt, vec![Some(11), Some(11), Some(11), None, Some(15), None, None, Some(14)]),
        (AsofOp::GtEq, vec![Some(12), Some(12), Some(12), Some(15), None, Some(16), None, None]),
        (AsofOp::Gt, vec![Some(12), Some(14), Some(14), Some(15), None, Some(16), None, None]),
    ];

    for (op, expected_qids) in cases {
        let req = AsofRequest {
            left_table: "trades",
            right_table: "quotes",
            key_col: "sym",
            time_col: "ts",
            tie_col: "qid",
            operator: op,
            tolerance: AsofTolerance::Unlimited,
        };
        let res = db.execute_sql_asof(&sql, &req).unwrap();
        let names: Vec<&str> = res.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["id", "ts", "qid", "quote_ts", "bid"]);
        let types: Vec<SqlType> = res.fields.iter().map(|f| f.data_type).collect();
        assert_eq!(types, vec![SqlType::BigInt; 5]);
        assert_eq!(qids(&res), expected_qids, "op={op:?}");
    }
}

#[test]
fn native_asof_tolerance_bounds_and_validation() {
    let (db, sql) = build_market_db();

    let bounded_cases = [
        (0i128, vec![None, Some(13), Some(13), None, None, None, None, None]),
        (1, vec![Some(11), Some(13), Some(13), None, None, None, None, Some(14)]),
        (999_999_997, vec![Some(11), Some(13), Some(13), None, None, None, None, Some(14)]),
        (999_999_998, vec![Some(11), Some(13), Some(13), None, Some(15), None, None, Some(14)]),
        (i128::from(i64::MAX), vec![Some(11), Some(13), Some(13), None, Some(15), None, None, Some(14)]),
    ];
    for (age, expected) in bounded_cases {
        let req = AsofRequest {
            left_table: "trades",
            right_table: "quotes",
            key_col: "sym",
            time_col: "ts",
            tie_col: "qid",
            operator: AsofOp::LtEq,
            tolerance: AsofTolerance::Nanos(age),
        };
        let res = db.execute_sql_asof(&sql, &req).unwrap();
        assert_eq!(qids(&res), expected, "age={age}");
    }

    // Invalid tolerances: -1 and NULL -> 22023; < i64::MIN or > i64::MAX -> 22003.
    for (tol, expected_code) in [
        (AsofTolerance::Nanos(-1), SqlErrorCode::InvalidParameterValue),
        (AsofTolerance::Null, SqlErrorCode::InvalidParameterValue),
        (AsofTolerance::Nanos(i128::from(i64::MIN) - 1), SqlErrorCode::NumericValueOutOfRange),
        (AsofTolerance::Nanos(i128::from(i64::MAX) + 1), SqlErrorCode::NumericValueOutOfRange),
    ] {
        let req = AsofRequest {
            left_table: "trades",
            right_table: "quotes",
            key_col: "sym",
            time_col: "ts",
            tie_col: "qid",
            operator: AsofOp::LtEq,
            tolerance: tol,
        };
        let err = db.execute_sql_asof(&sql, &req).unwrap_err();
        assert_eq!(err.code(), expected_code, "tol={tol:?}");
    }
}

#[test]
fn time_bucket_euclidean_floor_and_origin() {
    let (db, mut sql) = build_market_db();

    // MKT-01: 1-minute bars over trades including negative timestamp ts = -1 -> bucket -60_000_000_000.
    let bars = db
        .evaluate_sql(
            &mut sql,
            "SELECT TIME_BUCKET(60000000000, ts) AS bucket, SUM(qty) FROM trades GROUP BY 1 ORDER BY 1",
        )
        .unwrap();
    assert_eq!(
        bars.rows,
        vec![
            vec![SqlValue::BigInt(-60_000_000_000), SqlValue::BigInt(10)],
            vec![SqlValue::BigInt(0), SqlValue::BigInt(38)],
            vec![SqlValue::BigInt(60_000_000_000), SqlValue::BigInt(13)],
        ]
    );

    // MKT-03: custom origin = 5, width = 10 over (-6, -5, 4, 5, 14, 15).
    let origin = db
        .evaluate_sql(
            &mut sql,
            "WITH v(x) AS (VALUES (-6),(-5),(4),(5),(14),(15)) SELECT TIME_BUCKET(10, x, 5) FROM v ORDER BY x",
        )
        .unwrap();
    assert_eq!(
        origin.rows,
        vec![
            vec![SqlValue::BigInt(-15)],
            vec![SqlValue::BigInt(-5)],
            vec![SqlValue::BigInt(-5)],
            vec![SqlValue::BigInt(5)],
            vec![SqlValue::BigInt(5)],
            vec![SqlValue::BigInt(15)],
        ]
    );

    // Non-positive width rejected with 22023.
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT TIME_BUCKET(0, 10)").unwrap_err().code(),
        SqlErrorCode::InvalidParameterValue
    );
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT TIME_BUCKET(-10, 10)").unwrap_err().code(),
        SqlErrorCode::InvalidParameterValue
    );
}
