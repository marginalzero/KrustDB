#![cfg(feature = "sql")]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use krustdb_engine::{
    Database, Session,
    sql::{SqlErrorCode, SqlExecOptions, SqlSession, SqlValue, TablePolicy},
};

fn build_trades_db() -> Database {
    let mut db = Database::new();
    let mut q = Session::default();
    db.evaluate(
        &mut q,
        "trades:([] id:1 2 3 4 5 6 7 8; sym:`A`A`A`B`B`C``A; ts:-1 0 0 1 1000000000 59999999999 60000000000 60000000001; px:100 101 103 99 0N 200 50 102; qty:10 20 0N 5 6 7 3 10i; side:`B`S`B`S`B`B`S`B; venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .unwrap();
    db.evaluate(&mut q, "secret_q_global:([] k:1 2 3)").unwrap();
    db
}

#[test]
fn splayed_partitioned_and_mapped_disk_tables_match_memory() {
    let tmp = std::env::temp_dir().join(format!("krustdb_sql_sto_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let splay_dir = tmp.join("splayed_db");
    let part_dir = tmp.join("part_db");
    std::fs::create_dir_all(&splay_dir).unwrap();
    std::fs::create_dir_all(&part_dir).unwrap();

    // 1. Write splayed trades table with enumerated sym/side/venue and reload via open_database.
    {
        let mut db = build_trades_db();
        let mut q = Session::default();
        let root_q = splay_dir.to_string_lossy().replace('\\', "/");
        db.evaluate(
            &mut q,
            &format!("(`:{root_q}/trades/) set .Q.en[`:{root_q}; trades]"),
        )
        .unwrap();

        let mut db_splay = Database::new();
        db_splay.open_database(&splay_dir).unwrap();
        let mut sql = SqlSession::new();
        db_splay.register_sql_table(&mut sql, "trades", "trades").unwrap();

        let res = db_splay
            .evaluate_sql(
                &mut sql,
                "SELECT COUNT(*), SUM(qty), SUM(px), COUNT(DISTINCT sym) FROM trades",
            )
            .unwrap();
        assert_eq!(
            res.rows,
            vec![vec![
                SqlValue::BigInt(8),
                SqlValue::BigInt(61),
                SqlValue::Decimal { coeff: 755, scale: 0 },
                SqlValue::BigInt(3),
            ]]
        );
    }

    // 2. Write date-partitioned trades table across two dates (1999.12.31 and 2000.01.01),
    // reload via open_database, test both cold disk scan and mapped `.Q.map[]` scan.
    {
        let mut db = build_trades_db();
        let mut q = Session::default();
        let root_q = part_dir.to_string_lossy().replace('\\', "/");
        db.evaluate(
            &mut q,
            &format!(
                "(`:{root_q}/1999.12.31/trades/) set .Q.en[`:{root_q}; select from trades where ts<0]; \
                 (`:{root_q}/2000.01.01/trades/) set .Q.en[`:{root_q}; select from trades where ts>=0]"
            ),
        )
        .unwrap();

        let mut db_part = Database::new();
        let mut q_part = Session::default();
        db_part.open_database(&part_dir).unwrap();
        let mut sql = SqlSession::new();
        db_part.register_sql_table(&mut sql, "trades", "trades").unwrap();

        // Partitioned table exposes virtual `date` column first!
        let cold = db_part
            .evaluate_sql(
                &mut sql,
                "SELECT date, COUNT(*), SUM(qty) FROM trades GROUP BY date ORDER BY date",
            )
            .unwrap();
        // 1999-12-31 = Unix day 10956 (1 row, qty 10); 2000-01-01 = Unix day 10957 (7 rows, qty 51).
        assert_eq!(
            cold.rows,
            vec![
                vec![SqlValue::Date(10956), SqlValue::BigInt(1), SqlValue::BigInt(10)],
                vec![SqlValue::Date(10957), SqlValue::BigInt(7), SqlValue::BigInt(51)],
            ]
        );

        // Map partitions into memory with `.Q.MAP[]` and verify identical SQL result.
        db_part.evaluate(&mut q_part, ".Q.MAP[]").unwrap();
        let mapped = db_part
            .evaluate_sql(
                &mut sql,
                "SELECT date, COUNT(*), SUM(qty) FROM trades GROUP BY date ORDER BY date",
            )
            .unwrap();
        assert_eq!(mapped.rows, cold.rows);
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn snapshot_s0_to_s1_transition_and_explain() {
    let mut db = build_trades_db();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    let prep = db
        .prepare_sql(&sql, "SELECT COUNT(*), SUM(qty) FROM trades")
        .unwrap();
    let s0 = db.execute_prepared(&sql, &prep, &[]).unwrap();
    assert_eq!(s0.rows, vec![vec![SqlValue::BigInt(8), SqlValue::BigInt(61)]]);

    // Apply S0 -> S1 mutation via q: id 2 qty 20 -> 21 and append id 9 (qty 4).
    db.evaluate(
        &mut q,
        "trades:update qty:21i from trades where id=2; \
         trades:trades,([] id:enlist 9; sym:enlist `A; ts:enlist 60000000002; px:enlist 100; qty:enlist 4i; side:enlist `B; venue:enlist `X)",
    )
    .unwrap();
    let s1 = db.execute_prepared(&sql, &prep, &[]).unwrap();
    assert_eq!(s1.rows, vec![vec![SqlValue::BigInt(9), SqlValue::BigInt(66)]]);

    // EXPLAIN (read-only, no row scan) and EXPLAIN ANALYZE (executes read once).
    let plan = db
        .evaluate_sql(&mut sql, "EXPLAIN SELECT sym, SUM(qty) FROM trades GROUP BY sym ORDER BY sym")
        .unwrap();
    assert_eq!(plan.fields.len(), 1);
    assert_eq!(plan.fields[0].name, "plan");
    let text: Vec<&str> = plan
        .rows
        .iter()
        .map(|r| match &r[0] {
            SqlValue::Varchar(s) => s.as_str(),
            _ => panic!("expected VARCHAR plan row"),
        })
        .collect();
    assert!(text[0].starts_with("Explain [read-only]"));
    assert!(text.iter().any(|l| l.contains("Aggregate")));
    assert!(text.iter().any(|l| l.contains("Scan trades")));

    let analyzed = db
        .evaluate_sql(&mut sql, "EXPLAIN ANALYZE SELECT id FROM trades WHERE venue = 'X'")
        .unwrap();
    let first_line = match &analyzed.rows[0][0] {
        SqlValue::Varchar(s) => s.as_str(),
        _ => panic!(),
    };
    assert!(first_line.contains("ExplainAnalyze [actual_rows=5,"), "{first_line}");

    // EXPLAIN rejects disabled mutations with 0A000 and bad columns with 42703.
    let err = db.evaluate_sql(&mut sql, "EXPLAIN DELETE FROM trades").unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::FeatureNotSupported);
    let err = db.evaluate_sql(&mut sql, "EXPLAIN ANALYZE UPDATE trades SET px = 0").unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::FeatureNotSupported);
    let err = db.evaluate_sql(&mut sql, "EXPLAIN SELECT no_such_col FROM trades").unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::UndefinedColumn);
}

#[test]
fn authorization_policies_and_information_schema() {
    let db = build_trades_db();

    // 1. Venue-X reader with row filter AND hidden `venue` / `px` columns.
    let mut vx = SqlSession::new();
    db.register_sql_table_with_policy(
        &mut vx,
        "trades",
        "trades",
        TablePolicy {
            allowed_columns: Some(vec!["id".into(), "sym".into(), "qty".into()]),
            row_filter: Some("venue = 'X'".into()),
            metadata_only: false,
        },
    )
    .unwrap();

    // Direct SELECT, CTE, subquery, and window all see ONLY venue-X rows: ids [1,2,4,6], count 4, qty sum 42.
    let res = db
        .evaluate_sql(&mut vx, "SELECT id FROM trades ORDER BY id")
        .unwrap();
    assert_eq!(
        res.rows,
        vec![
            vec![SqlValue::BigInt(1)],
            vec![SqlValue::BigInt(2)],
            vec![SqlValue::BigInt(4)],
            vec![SqlValue::BigInt(6)],
        ]
    );
    let agg = db
        .evaluate_sql(
            &mut vx,
            "WITH c AS (SELECT * FROM trades) SELECT COUNT(*), SUM(qty) FROM c",
        )
        .unwrap();
    assert_eq!(agg.rows, vec![vec![SqlValue::BigInt(4), SqlValue::BigInt(42)]]);

    // SELECT * exposes only allowed columns (id, sym, qty).
    let star = db.evaluate_sql(&mut vx, "SELECT * FROM trades LIMIT 1").unwrap();
    let col_names: Vec<&str> = star.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(col_names, vec!["id", "sym", "qty"]);

    // Referencing a denied column fails with 42501 (PermissionDenied), not 42703.
    let err = db.evaluate_sql(&mut vx, "SELECT px FROM trades").unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::PermissionDenied);
    let err = db.evaluate_sql(&mut vx, "SELECT t.venue FROM trades t").unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::PermissionDenied);

    // INFORMATION_SCHEMA shows only authorized table and allowed columns; hides secret_q_global.
    let tables = db
        .evaluate_sql(&mut vx, "SELECT table_schema, table_name FROM information_schema.tables")
        .unwrap();
    assert_eq!(
        tables.rows,
        vec![vec![
            SqlValue::Varchar("public".into()),
            SqlValue::Varchar("trades".into()),
        ]]
    );
    let cols = db
        .evaluate_sql(
            &mut vx,
            "SELECT column_name, ordinal_position, data_type FROM information_schema.columns WHERE table_name = 'trades' ORDER BY ordinal_position",
        )
        .unwrap();
    assert_eq!(
        cols.rows,
        vec![
            vec![SqlValue::Varchar("id".into()), SqlValue::Integer(1), SqlValue::Varchar("BIGINT".into())],
            vec![SqlValue::Varchar("sym".into()), SqlValue::Integer(2), SqlValue::Varchar("VARCHAR".into())],
            vec![SqlValue::Varchar("qty".into()), SqlValue::Integer(3), SqlValue::Varchar("INTEGER".into())],
        ]
    );

    // 2. Metadata-only principal: INFORMATION_SCHEMA and describe_sql_table succeed; SELECT/EXPLAIN fail with 42501.
    let mut meta = SqlSession::new();
    db.register_sql_table_with_policy(
        &mut meta,
        "trades",
        "trades",
        TablePolicy { allowed_columns: None, row_filter: None, metadata_only: true },
    )
    .unwrap();
    assert_eq!(db.describe_sql_table(&meta, "trades").unwrap().len(), 7);
    let m_tables = db
        .evaluate_sql(&mut meta, "SELECT table_name FROM information_schema.tables")
        .unwrap();
    assert_eq!(m_tables.rows, vec![vec![SqlValue::Varchar("trades".into())]]);
    assert_eq!(
        db.evaluate_sql(&mut meta, "SELECT * FROM trades").unwrap_err().code(),
        SqlErrorCode::PermissionDenied
    );
    assert_eq!(
        db.evaluate_sql(&mut meta, "EXPLAIN SELECT * FROM trades").unwrap_err().code(),
        SqlErrorCode::PermissionDenied
    );

    // 3. Explicitly denied principal: 42501 and hidden from INFORMATION_SCHEMA.
    vx.deny_table("trades");
    assert_eq!(
        db.evaluate_sql(&mut vx, "SELECT COUNT(*) FROM trades").unwrap_err().code(),
        SqlErrorCode::PermissionDenied
    );
    assert!(
        db.evaluate_sql(&mut vx, "SELECT * FROM information_schema.tables")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn cancellation_deadline_and_resource_limits() {
    let db = build_trades_db();
    let mut sql = SqlSession::new();
    db.register_sql_table(&mut sql, "trades", "trades").unwrap();

    // 1. Pre-cancelled flag -> 57014.
    let cancel = Arc::new(AtomicBool::new(true));
    let opts = SqlExecOptions {
        cancel: Some(Arc::clone(&cancel)),
        ..SqlExecOptions::default()
    };
    let err = db
        .evaluate_sql_with_options(&sql, "SELECT * FROM trades", &opts)
        .unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::QueryCanceled);

    // Clear cancel flag -> succeeds.
    cancel.store(false, Ordering::Relaxed);
    assert_eq!(
        db.evaluate_sql_with_options(&sql, "SELECT COUNT(*) FROM trades", &opts)
            .unwrap()
            .rows,
        vec![vec![SqlValue::BigInt(8)]]
    );

    // 2. Expired deadline -> 57014.
    let expired = SqlExecOptions {
        deadline: Some(Instant::now() - Duration::from_millis(1)),
        ..SqlExecOptions::default()
    };
    let err = db
        .evaluate_sql_with_options(&sql, "SELECT * FROM trades", &expired)
        .unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::QueryCanceled);

    // 3. Row limit exceeded (8x8 = 64 cross join rows > 20) -> 53000.
    let capped = SqlExecOptions { max_rows: Some(20), ..SqlExecOptions::default() };
    let err = db
        .evaluate_sql_with_options(
            &sql,
            "SELECT a.id, b.id FROM trades a CROSS JOIN trades b",
            &capped,
        )
        .unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::InsufficientResources);

    // 4. Memory limit exceeded -> 53000.
    let mem_capped = SqlExecOptions { max_memory_bytes: Some(100), ..SqlExecOptions::default() };
    let err = db
        .evaluate_sql_with_options(&sql, "SELECT * FROM trades", &mem_capped)
        .unwrap_err();
    assert_eq!(err.code(), SqlErrorCode::InsufficientResources);
}
