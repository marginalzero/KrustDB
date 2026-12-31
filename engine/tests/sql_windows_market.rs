#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{SqlSession, SqlValue, scalar::format_timestamp_ns},
};

fn setup_fixtures(db: &mut Database, q: &mut Session, sql: &mut SqlSession) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .unwrap();
    db.evaluate(q, "wn:([]id:1 2 3 4 5i;k:1 2 2 4 5i;v:10 20 30 0N 50i)").unwrap();
    db.evaluate(q, "dim:([]sym:`A`B`D;sector:`Tech`Tech`Other)").unwrap();
    for name in ["trades", "wn", "dim"] {
        db.register_sql_table(sql, name, name).unwrap();
    }
}

#[test]
fn window_ranking_offsets_frames_and_exclusions() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    setup_fixtures(&mut db, &mut q, &mut sql);

    let col = |res: krustdb_engine::sql::SqlResult| -> Vec<SqlValue> {
        res.rows.into_iter().map(|mut r| r.remove(0)).collect()
    };

    // WIN-01..04
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT ROW_NUMBER() OVER (ORDER BY k, id) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(1), SqlValue::BigInt(2), SqlValue::BigInt(3), SqlValue::BigInt(4), SqlValue::BigInt(5)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT RANK() OVER (ORDER BY k) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(1), SqlValue::BigInt(2), SqlValue::BigInt(2), SqlValue::BigInt(4), SqlValue::BigInt(5)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT DENSE_RANK() OVER (ORDER BY k) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(1), SqlValue::BigInt(2), SqlValue::BigInt(2), SqlValue::BigInt(3), SqlValue::BigInt(4)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT PERCENT_RANK() OVER (ORDER BY k) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::Double(0.0), SqlValue::Double(0.25), SqlValue::Double(0.25), SqlValue::Double(0.75), SqlValue::Double(1.0)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT CUME_DIST() OVER (ORDER BY k) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::Double(0.2), SqlValue::Double(0.6), SqlValue::Double(0.6), SqlValue::Double(0.8), SqlValue::Double(1.0)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT NTILE(3) OVER (ORDER BY k, id) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(1), SqlValue::BigInt(1), SqlValue::BigInt(2), SqlValue::BigInt(2), SqlValue::BigInt(3)]
    );

    // WIN-05, WIN-06: LAG / LEAD
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT LAG(v, 1, -1) OVER (ORDER BY k, id) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::Integer(-1), SqlValue::Integer(10), SqlValue::Integer(20), SqlValue::Integer(30), SqlValue::Null]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT LEAD(v, 1, -1) OVER (ORDER BY k, id) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::Integer(20), SqlValue::Integer(30), SqlValue::Null, SqlValue::Integer(50), SqlValue::Integer(-1)]
    );

    // WIN-07..14: FIRST/LAST/NTH, RANGE peers vs ROWS, DESC RANGE, GROUPS, EXCLUDE
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT NTH_VALUE(v, 2) OVER (ORDER BY k, id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::Integer(20); 5]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(10), SqlValue::BigInt(60), SqlValue::BigInt(60), SqlValue::BigInt(60), SqlValue::BigInt(110)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k, id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(30), SqlValue::BigInt(60), SqlValue::BigInt(50), SqlValue::BigInt(80), SqlValue::BigInt(50)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k RANGE 1 PRECEDING) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(10), SqlValue::BigInt(60), SqlValue::BigInt(60), SqlValue::Null, SqlValue::BigInt(50)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k DESC RANGE 1 PRECEDING) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(60), SqlValue::BigInt(50), SqlValue::BigInt(50), SqlValue::BigInt(50), SqlValue::BigInt(50)]
    );
    assert_eq!(
        col(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k GROUPS 1 PRECEDING) FROM wn ORDER BY id").unwrap()),
        vec![SqlValue::BigInt(10), SqlValue::BigInt(60), SqlValue::BigInt(60), SqlValue::BigInt(50), SqlValue::BigInt(50)]
    );

    // FRM-02: EXCLUDE CURRENT ROW / GROUP / TIES / NO OTHERS on id=2
    for (mode, want) in [("CURRENT ROW", 90), ("GROUP", 60), ("TIES", 80), ("NO OTHERS", 110)] {
        let sql_text = format!(
            "SELECT total FROM (SELECT id, SUM(v) OVER (ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE {mode}) AS total FROM wn) s WHERE id = 2"
        );
        let r = db.evaluate_sql(&mut sql, &sql_text).unwrap();
        assert_eq!(r.rows, vec![vec![SqlValue::BigInt(want)]], "EXCLUDE {mode}");
    }

    // WIN-16, WIN-18, WIN-19, REL-16: partitions, grouped aggregates + window, named WINDOW
    let w_grouped = db
        .evaluate_sql(
            &mut sql,
            "SELECT DISTINCT t.sym, SUM(qty) AS volume, RANK() OVER (ORDER BY SUM(qty) DESC) AS pos FROM trades t LEFT JOIN dim d ON t.sym = d.sym WHERE t.sym IS NOT NULL GROUP BY t.sym HAVING SUM(qty) > 8 ORDER BY volume DESC LIMIT 1 OFFSET 1",
        )
        .unwrap();
    assert_eq!(w_grouped.rows, vec![vec![SqlValue::Varchar("B".into()), SqlValue::BigInt(11), SqlValue::BigInt(2)]]);

    let named = db
        .evaluate_sql(&mut sql, "SELECT ROW_NUMBER() OVER w, SUM(v) OVER w FROM wn WINDOW w AS (ORDER BY k, id) ORDER BY id")
        .unwrap();
    assert_eq!(named.rows[2], vec![SqlValue::BigInt(3), SqlValue::BigInt(60)]);

    // WIN-20, WIN-21, WIN-22: 42P20 misuse / negative offset / multi-key RANGE
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT id FROM wn WHERE ROW_NUMBER() OVER () = 1").unwrap_err().sqlstate(), "42P20");
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY id ROWS -1 PRECEDING) FROM wn").unwrap_err().sqlstate(), "42P20");
    assert_eq!(db.evaluate_sql(&mut sql, "SELECT SUM(v) OVER (ORDER BY k, id RANGE 1 PRECEDING) FROM wn").unwrap_err().sqlstate(), "42P20");
}

#[test]
fn temporal_calendar_timezones_and_intervals() {
    let db = Database::new();
    let mut sql = SqlSession::new();

    // TIM-04: narrowing precision loss rejected with 22008
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT CAST(TIMESTAMP '2000-01-01 00:00:00.000000001' AS TIMESTAMP(6))")
            .unwrap_err()
            .sqlstate(),
        "22008"
    );

    // TIM-08 & TIM-09: calendar month clamping vs 30 days
    let feb23 = db.evaluate_sql(&mut sql, "SELECT CAST(DATE '2023-01-31' + INTERVAL '1' MONTH AS VARCHAR)").unwrap();
    assert_eq!(feb23.rows[0][0], SqlValue::Varchar("2023-02-28".into()));
    let feb24 = db.evaluate_sql(&mut sql, "SELECT CAST(DATE '2024-01-31' + INTERVAL '1' MONTH AS VARCHAR)").unwrap();
    assert_eq!(feb24.rows[0][0], SqlValue::Varchar("2024-02-29".into()));
    let cmp = db
        .evaluate_sql(&mut sql, "SELECT (DATE '2024-02-01' + INTERVAL '1' MONTH) = (DATE '2024-02-01' + INTERVAL '30' DAY)")
        .unwrap();
    assert_eq!(cmp.rows[0][0], SqlValue::Boolean(false));

    // TIM-10: ISOYEAR & WEEK for 2021-01-01 -> (2020, 53)
    let iso = db
        .evaluate_sql(&mut sql, "SELECT EXTRACT(ISOYEAR FROM DATE '2021-01-01'), EXTRACT(WEEK FROM DATE '2021-01-01')")
        .unwrap();
    assert_eq!(iso.rows[0], vec![SqlValue::BigInt(2020), SqlValue::BigInt(53)]);

    // TIM-17: statement-stable clock
    let clk = db
        .evaluate_sql(&mut sql, "SELECT CURRENT_DATE = (SELECT CURRENT_DATE), CURRENT_TIMESTAMP = CURRENT_TIMESTAMP")
        .unwrap();
    assert_eq!(clk.rows[0], vec![SqlValue::Boolean(true), SqlValue::Boolean(true)]);

    // CAL-01..07: Europe/Paris DST gap/fold, 23h/25h days, Asia/Kathmandu +05:45, unknown zone
    let eq_tz = db
        .evaluate_sql(&mut sql, "SELECT TIMESTAMP WITH TIME ZONE '2024-01-01 01:00:00+01:00' = TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00+00:00'")
        .unwrap();
    assert_eq!(eq_tz.rows[0][0], SqlValue::Boolean(true));

    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT TIMESTAMP '2024-03-31 02:30:00' AT TIME ZONE 'Europe/Paris'")
            .unwrap_err()
            .sqlstate(),
        "22008"
    );
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT TIMESTAMP '2024-10-27 02:30:00' AT TIME ZONE 'Europe/Paris'")
            .unwrap_err()
            .sqlstate(),
        "22008"
    );
    for (day, hours) in [("03-31", 23i64), ("10-27", 25i64)] {
        let q = format!(
            "SELECT EXTRACT(EPOCH FROM (((TIMESTAMP '2024-{day} 00:00:00' + INTERVAL '1' DAY) AT TIME ZONE 'Europe/Paris') - (TIMESTAMP '2024-{day} 00:00:00' AT TIME ZONE 'Europe/Paris'))) / 3600"
        );
        let r = db.evaluate_sql(&mut sql, &q).unwrap();
        assert_eq!(r.rows[0][0], SqlValue::BigInt(hours));
    }
    let ktm = db
        .evaluate_sql(&mut sql, "SELECT TIMESTAMP WITH TIME ZONE '2024-01-01 00:00:00+00:00' AT TIME ZONE 'Asia/Kathmandu'")
        .unwrap();
    let SqlValue::Timestamp(ns) = ktm.rows[0][0] else { panic!() };
    assert_eq!(format_timestamp_ns(ns, false), "2024-01-01 05:45:00.000000000");

    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT TIMESTAMP '2024-01-01 00:00:00' AT TIME ZONE 'No/Such_Zone'")
            .unwrap_err()
            .sqlstate(),
        "22023"
    );
}

#[test]
fn range_offsets_preserve_the_unbounded_side_of_null_peers() {
    let db = Database::new();
    let mut session = SqlSession::new();
    let sql = "WITH x(id,k) AS (VALUES (1,NULL),(2,3),(3,NULL),(4,8))
        SELECT id,
            COUNT(*) OVER (ORDER BY k NULLS FIRST RANGE BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING),
            COUNT(*) OVER (ORDER BY k DESC NULLS LAST RANGE BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING),
            COUNT(*) OVER (ORDER BY k NULLS LAST RANGE BETWEEN 1 PRECEDING AND 1 FOLLOWING)
        FROM x ORDER BY id";
    let result = db.evaluate_sql(&mut session, sql).unwrap();
    use SqlValue::{BigInt, Integer};
    assert_eq!(result.rows, vec![
        vec![Integer(1), BigInt(2), BigInt(2), BigInt(2)],
        vec![Integer(2), BigInt(2), BigInt(2), BigInt(1)],
        vec![Integer(3), BigInt(2), BigInt(2), BigInt(2)],
        vec![Integer(4), BigInt(3), BigInt(3), BigInt(1)],
    ]);
}

#[test]
fn typed_values_have_independent_validity() {
    let db = Database::new();
    let mut session = SqlSession::new();
    let result = db.evaluate_sql(&mut session,
        "VALUES (1, CAST(NULL AS INTEGER), NULLIF(2,2)), (2, 3, 4)").unwrap();
    assert_eq!(result.fields.iter().map(|f| f.nullable).collect::<Vec<_>>(), [false,true,true]);
    assert_eq!(result.rows[0], vec![SqlValue::Integer(1), SqlValue::Null, SqlValue::Null]);
}
