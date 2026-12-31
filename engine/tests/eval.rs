use krustdb_engine::{Column, Database, ErrorKind, Session, Value};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

#[test]
fn atom_singleton_and_empty_vectors_are_distinct() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (source, expected) in [
        ("42", Value::Long(42)),
        ("enlist 42", Value::Vector(Column::Longs(vec![42].into()))),
        ("`long$()", Value::Vector(Column::Longs(vec![].into()))),
        ("`A`B", Value::Vector(Column::Symbols(vec!["A".into(), "B".into()].into()))),
    ] {
        assert_eq!(eval(&mut db, &mut s, source), expected);
    }
}

#[test]
fn a_failed_assignment_preserves_the_previous_binding() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "x:4 5");
    assert_eq!(db.evaluate(&mut s, "x:1 2 3+x").unwrap_err().kind(), ErrorKind::Length);
    assert_eq!(eval(&mut db, &mut s, "x+1"), Value::Vector(Column::Longs(vec![5, 6].into())));
    assert_eq!(eval(&mut db, &mut s, "0N+1"), Value::Long(i64::MIN));
}
