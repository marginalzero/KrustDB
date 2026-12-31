use krustdb_engine::{Database, Session, Value};

#[test]
fn repeated_table_edits_are_ordered_and_failed_edits_leave_aliases_unchanged() {
    let mut db = Database::new();
    let mut s = Session::default();
    db.evaluate(&mut s, "t:([]a:0 1 2;b:3 4 5);u:t").unwrap();
    let result = db.evaluate(&mut s, "(.[t;(1 0 1;`b);+;3 4 5]`b)~7 12 5").unwrap();
    assert_eq!(result, Value::Bool(true));
    assert!(db.evaluate(&mut s, ".[t;(1 9;`b);:;3 4]").is_err());
    assert_eq!(db.evaluate(&mut s, "(t~u)&(t`b)~3 4 5").unwrap(), Value::Bool(true));
}
