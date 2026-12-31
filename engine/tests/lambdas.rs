//! User-defined functions: parameters, locals, return, namespaces, and their
//! use from views, queries and `value`.
use krustdb_engine::{Column, Database, ErrorKind, Session, Value, codec};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> (ErrorKind, String) {
    let e = db.evaluate(session, source).expect_err(source);
    (e.kind(), e.text().to_owned())
}

fn longs(values: &[i64]) -> Value {
    Value::Vector(Column::Longs(values.to_vec().into()))
}

#[test]
fn parameters_locals_and_return() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "f:{[a;b] c:a-b; c*2}");
    assert_eq!(eval(&mut db, &mut s, "f[10;3]"), Value::Long(14));
    // `c` was local to the call.
    assert_eq!(error(&mut db, &mut s, "c"), (ErrorKind::Name, "c".into()));
    eval(&mut db, &mut s, "g:{x+y}");
    assert_eq!(eval(&mut db, &mut s, "g[1;2]"), Value::Long(3));
    assert_eq!(error(&mut db, &mut s, "g[1;2;3]").0, ErrorKind::Rank);
    assert_eq!(eval(&mut db, &mut s, "{:x*2; x*3}[5]"), Value::Long(10));
    assert_eq!(eval(&mut db, &mut s, "{x;}[1]"), Value::Unit);
    assert_eq!(eval(&mut db, &mut s, "{x}[]"), Value::Unit);
    assert_eq!(eval(&mut db, &mut s, "{[a] a+1} 41"), Value::Long(42));
    // A local read before it is assigned is an error, not the global.
    eval(&mut db, &mut s, "late:7");
    assert_eq!(error(&mut db, &mut s, "{late+1; late:2}[0]"), (ErrorKind::Name, "late".into()));
}

#[test]
fn globals_are_read_and_written_explicitly() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "k:{a::x; a+1}");
    assert_eq!(eval(&mut db, &mut s, "k 5"), Value::Long(6));
    assert_eq!(eval(&mut db, &mut s, "a"), Value::Long(5));
    assert!(!db.is_view("a"));
    // A lambda does not see its caller's locals.
    assert_eq!(error(&mut db, &mut s, "{[b] {b}[]}[1]"), (ErrorKind::Name, "b".into()));
    eval(&mut db, &mut s, "r:{r x}");
    assert_eq!(error(&mut db, &mut s, "r 1").0, ErrorKind::Stack);
    // The engine keeps working after the overflow.
    assert_eq!(eval(&mut db, &mut s, "k 1"), Value::Long(2));
}

#[test]
fn a_lambda_resolves_globals_in_its_defining_namespace() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "\\d .m");
    eval(&mut db, &mut s, "base:1");
    eval(&mut db, &mut s, "f:{x+base}");
    eval(&mut db, &mut s, "\\d .");
    eval(&mut db, &mut s, "base:100");
    assert_eq!(eval(&mut db, &mut s, ".m.f 1"), Value::Long(2));
    assert_eq!(s.namespace(), ".");
}

#[test]
fn lambdas_show_their_source_and_cross_the_wire() {
    let (mut db, mut s) = (Database::new(), Session::default());
    assert_eq!(eval(&mut db, &mut s, "{x+y}").to_string(), "{x+y}");
    assert_eq!(eval(&mut db, &mut s, "k){#x}").to_string(), "k){#x}");
    let f = eval(&mut db, &mut s, "{[a;b] a*b}");
    let mut bytes = Vec::new();
    codec::encode(&f, &mut bytes).unwrap();
    let Ok(Ok(decoded)) = codec::decode_message(&bytes, true) else { panic!() };
    assert_eq!(db.apply(&mut s, &decoded, vec![Value::Long(6), Value::Long(7)]), Ok(Value::Long(42)));
}

#[test]
fn value_and_neg() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "x:5");
    assert_eq!(eval(&mut db, &mut s, "value \"1+2\""), Value::Long(3));
    assert_eq!(eval(&mut db, &mut s, "value `x"), Value::Long(5));
    assert_eq!(eval(&mut db, &mut s, "value (+;1;2)"), Value::Long(3));
    eval(&mut db, &mut s, "add:{x+y}");
    assert_eq!(eval(&mut db, &mut s, "value (`add;3;4)"), Value::Long(7));
    assert_eq!(eval(&mut db, &mut s, "neg 1 0N 3"), longs(&[-1, i64::MIN, -3]));
    assert_eq!(eval(&mut db, &mut s, "neg 2i"), Value::Int(-2));
}

#[test]
fn lambdas_work_in_queries_and_views() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "t:([]sym:`A`B`A;px:10 20 30)");
    eval(&mut db, &mut s, "big:{x>15}");
    assert_eq!(eval(&mut db, &mut s, "exec px from t where big px"), longs(&[20, 30]));
    // A global read inside a lambda that a view calls is a dependency.
    eval(&mut db, &mut s, "scale:{x*k}");
    eval(&mut db, &mut s, "k:2");
    eval(&mut db, &mut s, "v::scale 3");
    assert_eq!(eval(&mut db, &mut s, "v"), Value::Long(6));
    eval(&mut db, &mut s, "k:5");
    assert_eq!(eval(&mut db, &mut s, "v"), Value::Long(15));
}

#[test]
fn failed_match_publishes_no_captures_and_partial_application_defers_filters() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db,&mut s,"a:11;b:12");
    assert_eq!(error(&mut db,&mut s,"(a;b:`f):1 2").0, ErrorKind::Type);
    assert_eq!(eval(&mut db,&mut s,"a,b"), longs(&[11,12]));
    eval(&mut db,&mut s,"calls:0;p:{[a:{calls+:1;x+10};b]a+b}[1;]");
    assert_eq!(eval(&mut db,&mut s,"calls"),Value::Long(0));
    assert_eq!(eval(&mut db,&mut s,"p 2"),Value::Long(13));
    assert_eq!(eval(&mut db,&mut s,"calls"),Value::Long(1));
}

#[test]
fn each_reuses_only_temporary_vm_storage() {
    use krustdb_engine::{Database, Session};
    let mut db = Database::new();
    let mut s = Session::default();
    for (q, expected) in [
        ("{a:x+1;a+x} each 1 2 3", "3 5 7"),
        ("{$[x=2;:42;x]} each 1 2 3", "1 42 3"),
        ("{x+1} each 0N 1 2", "0N 2 3"),
        ("{$[x=3;2.5;x]} each 1 2 3 4", "(1;2;2.5;4)"),
    ] {
        let v = db.evaluate(&mut s, q).unwrap();
        assert!(v.identical(&db.evaluate(&mut s, expected).unwrap()), "{q}");
    }
}
