#![cfg(feature = "sql")]

use krustdb_engine::{
    Database, Session,
    sql::{SqlField, SqlSession, SqlType, SqlValue},
};

fn load_trades(db: &mut Database, q: &mut Session) {
    db.evaluate(
        q,
        "trades:([]id:1 2 3 4 5 6 7 8;sym:`A`A`A`B`B`C``A;ts:`timestamp$-1 0 0 1 1000000000 59999999999 60000000000 60000000001;px:100 101 103 99 0N 200 50 102;qty:10 20 0N 5 6 7 3 10i;side:`B`S`B`S`B`B`S`B;venue:`X`X`Y`X`Y`X`Y`Y)",
    )
    .expect("load trades");
}

#[test]
fn prepare_bind_and_reuse_trade_filter() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades")
        .expect("register trades");

    let stmt = db
        .prepare_sql(&sql, "SELECT id FROM trades WHERE sym = $1 AND qty >= $2")
        .expect("prepare");
    assert_eq!(stmt.param_types(), &[SqlType::Varchar, SqlType::Integer]);
    assert_eq!(stmt.fields().len(), 1);
    assert_eq!(stmt.fields()[0].name, "id");
    assert_eq!(stmt.fields()[0].data_type, SqlType::BigInt);

    let extract_ids = |res: krustdb_engine::sql::SqlResult| -> Vec<i64> {
        res.rows
            .into_iter()
            .map(|r| match r[0] {
                SqlValue::BigInt(v) => v,
                ref other => panic!("unexpected {other:?}"),
            })
            .collect()
    };

    let r1 = db
        .execute_prepared(&sql, &stmt, &[SqlValue::Varchar("A".into()), SqlValue::Integer(10)])
        .expect("A/10");
    assert_eq!(extract_ids(r1), vec![1, 2, 8]);

    let r2 = db
        .execute_prepared(&sql, &stmt, &[SqlValue::Varchar("B".into()), SqlValue::Integer(6)])
        .expect("B/6");
    assert_eq!(extract_ids(r2), vec![5]);

    let r3 = db
        .execute_prepared(&sql, &stmt, &[SqlValue::Varchar("A".into()), SqlValue::Integer(10)])
        .expect("A/10 again");
    assert_eq!(extract_ids(r3), vec![1, 2, 8]);

    // All-null binding preserves prepared schema and returns zero rows.
    let r_null = db
        .execute_prepared(&sql, &stmt, &[SqlValue::Null, SqlValue::Null])
        .expect("null params");
    assert_eq!(r_null.fields, stmt.fields());
    assert!(r_null.rows.is_empty());
}

#[test]
fn star_expansion_duplicate_labels_and_physical_i() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "odd:([]i:99 98;sum:3 4)")
        .expect("create odd");
    db.register_sql_table(&mut sql, "odd", "odd")
        .expect("register odd");

    let all = db.evaluate_sql(&mut sql, "SELECT * FROM odd").expect("star");
    assert_eq!(all.fields.len(), 2);
    assert_eq!(all.fields[0].name, "i");
    assert_eq!(all.fields[1].name, "sum");
    assert_eq!(
        all.rows,
        vec![
            vec![SqlValue::BigInt(99), SqlValue::BigInt(3)],
            vec![SqlValue::BigInt(98), SqlValue::BigInt(4)],
        ]
    );

    let dup = db
        .evaluate_sql(&mut sql, "SELECT odd.i, odd.i FROM odd WHERE i = 99")
        .expect("duplicate output labels");
    assert_eq!(dup.fields.len(), 2);
    assert_eq!(dup.fields[0].name, "i");
    assert_eq!(dup.fields[1].name, "i");
    assert_eq!(dup.rows, vec![vec![SqlValue::BigInt(99), SqlValue::BigInt(99)]]);

    let renamed = db
        .evaluate_sql(&mut sql, "SELECT o.a, o.b FROM odd AS o(a, b) WHERE a = 98")
        .expect("derived column aliases");
    assert_eq!(renamed.rows, vec![vec![SqlValue::BigInt(98), SqlValue::BigInt(4)]]);
}

#[test]
fn keyed_table_flattens_keys_before_values() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "kt:([id:1 2 3] v:10 20 30)")
        .expect("keyed table");
    db.register_sql_table(&mut sql, "kt", "kt")
        .expect("register keyed");

    let desc = db.describe_sql_table(&sql, "kt").expect("describe");
    assert_eq!(desc.len(), 2);
    assert_eq!(desc[0].name, "id");
    assert_eq!(desc[1].name, "v");

    let res = db
        .evaluate_sql(&mut sql, "SELECT * FROM kt WHERE id = 2")
        .expect("query keyed");
    assert_eq!(res.rows, vec![vec![SqlValue::BigInt(2), SqlValue::BigInt(20)]]);
}

#[test]
fn schema_isolation_and_parameter_validation() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "s1:([]m:1 2);s2:([]m:99 100)").expect("tables");
    db.register_sql_table(&mut sql, "alpha.t", "s1").expect("alpha.t");
    db.register_sql_table(&mut sql, "beta.t", "s2").expect("beta.t");

    sql.set_schema(Some("alpha"));
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT m FROM t").expect("alpha").rows[0],
        vec![SqlValue::BigInt(1)]
    );
    assert_eq!(
        db.evaluate_sql(&mut sql, "SELECT m FROM beta.t").expect("beta").rows[0],
        vec![SqlValue::BigInt(99)]
    );

    // Parameter errors
    load_trades(&mut db, &mut q);
    db.register_sql_table(&mut sql, "trades", "trades").expect("trades");
    sql.set_schema(None);

    let zero = db.prepare_sql(&sql, "SELECT id FROM trades WHERE id = $0").expect_err("$0");
    assert_eq!(zero.sqlstate(), "42P02");

    let gap = db.prepare_sql(&sql, "SELECT id FROM trades WHERE id = $2").expect_err("gap");
    assert_eq!(gap.sqlstate(), "42P02");

    let indet = db.prepare_sql(&sql, "SELECT $1").expect_err("indeterminate");
    assert_eq!(indet.sqlstate(), "42P18");

    let conflict = db
        .prepare_sql(&sql, "SELECT id FROM trades WHERE sym = $1 AND qty = $1")
        .expect_err("type conflict");
    assert_eq!(conflict.sqlstate(), "42804");

    let write_prep = db.prepare_sql(&sql, "DELETE FROM trades").expect_err("prepare write");
    assert_eq!(write_prep.sqlstate(), "0A000");
}

#[test]
fn prepared_statement_detects_schema_drift() {
    let mut db = Database::new();
    let mut q = Session::default();
    let mut sql = SqlSession::new();
    db.evaluate(&mut q, "drift:([]x:1 2 3)").expect("init");
    db.register_sql_table(&mut sql, "drift", "drift").expect("reg");

    let stmt = db.prepare_sql(&sql, "SELECT x FROM drift").expect("prepare");
    // Replace with incompatible column type (symbols instead of longs).
    db.evaluate(&mut q, "drift:([]x:`a`b`c)").expect("replace");

    let err = db
        .execute_prepared(&sql, &stmt, &[])
        .expect_err("schema drift must fail");
    assert_eq!(err.sqlstate(), "42804");
}

#[test]
fn native_table_preserves_independent_validity() {
    let db = Database::new();
    let mut sql = SqlSession::new();
    let fields = vec![
        SqlField::computed("id", SqlType::BigInt, false),
        SqlField::computed("s", SqlType::Varchar, true),
        SqlField::computed("b", SqlType::Boolean, true),
    ];
    let rows = vec![
        vec![SqlValue::BigInt(i64::MIN), SqlValue::Varchar("".into()), SqlValue::Null],
        vec![SqlValue::BigInt(i64::MAX), SqlValue::Null, SqlValue::Boolean(false)],
    ];
    sql.register_native_table("native_t", fields, rows)
        .expect("register native");

    let res = db.evaluate_sql(&mut sql, "SELECT * FROM native_t WHERE s IS NULL").expect("query");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][0], SqlValue::BigInt(i64::MAX));
    assert_eq!(res.rows[0][2], SqlValue::Boolean(false));

    let empty_str = db
        .evaluate_sql(&mut sql, "SELECT * FROM native_t WHERE s = ''")
        .expect("empty string distinct from null");
    assert_eq!(empty_str.rows.len(), 1);
    assert_eq!(empty_str.rows[0][0], SqlValue::BigInt(i64::MIN));
}

#[test]
fn prepared_ordinals_require_stable_names_and_nullability() {
    let db = Database::new();
    let mut session = SqlSession::new();
    let publish = |session: &mut SqlSession, first: &str, second: &str, nullable| {
        let fields = vec![SqlField::computed(first, SqlType::Integer, nullable),
                          SqlField::computed(second, SqlType::Integer, false)];
        session.register_native_table("measurements", fields, vec![vec![SqlValue::Integer(4), SqlValue::Integer(8)]]).unwrap();
    };
    publish(&mut session, "a", "b", false);
    let stmt = db.prepare_sql(&session, "SELECT a FROM measurements").unwrap();
    for (first, second, nullable) in [("b", "a", false), ("a", "b", true)] {
        publish(&mut session, first, second, nullable);
        assert_eq!(db.execute_prepared(&session, &stmt, &[]).unwrap_err().sqlstate(), "42804");
    }
    publish(&mut session, "a", "b", false);
    assert_eq!(db.execute_prepared(&session, &stmt, &[]).unwrap().rows, [[SqlValue::Integer(4)]]);
}
