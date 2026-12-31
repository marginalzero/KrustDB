use krustdb_engine::{Database, Session, Value};

#[test]
fn exact_table_find_preserves_first_occurrence_names_and_left_duplicates() {
    let mut db = Database::new();
    let mut session = Session::default();
    db.evaluate(&mut session, "t:([]a:1 2 2 2;b:`a`b`b`c);u:([]x:2 3 2 2;y:`b`b`b`c)").unwrap();
    for expr in [
        "(t?u)~1 4 1 3",
        "((u inter t)`x)~2 2 2",
        "((u except t)`x)~enlist 3",
        "(([]x:1 2)?([]y:1 2i))~2 2",
        "(([]x:1.0 2.0)?([]y:1.0000000000000002 2.0))~0 1",
        "(([]x:til 10000)?([]y:reverse til 10000))~reverse til 10000",
    ] {
        assert_eq!(db.evaluate(&mut session, expr).unwrap(), Value::Bool(true), "{expr}");
    }
}

#[test]
fn table_bounds_fit_without_building_all_row_values() {
    let setup = "x:til 65536;t:([]a:x div 4;t:`timestamp$x div 2);\
                 p:0 1 4 5 65535;u:([]s:p div 4;v:`timestamp$p div 2);";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "8", "-e", &format!("{setup}(t bin u),t binr u")])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "1 1 5 5 65535 0 0 4 4 65534"
    );
}

#[test]
fn keyed_generations_share_payload_until_mutated_without_changing_logical_aliases() {
    let mut db = Database::new();
    let mut s = Session::default();
    db.evaluate(&mut s, "k:([id:1 2 2]v:10 20 30);m:k upsert ([id:enlist 2]v:enlist 99)").unwrap();
    let old = db.evaluate(&mut s, "(key k)`id").unwrap();
    let new = db.evaluate(&mut s, "(key m)`id").unwrap();
    let Value::Vector(krustdb_engine::Column::Longs(a)) = old else { panic!() };
    let Value::Vector(krustdb_engine::Column::Longs(b)) = new else { panic!() };
    assert_eq!(a.as_ptr(), b.as_ptr());
    for expr in [
        "(k[2]`v)~20", "(m[2]`v)~99",
        "m:m upsert ([id:enlist 3]v:enlist 7);(m[3]`v)~7",
        "(k[3]`v)~0N",
    ] {
        assert_eq!(db.evaluate(&mut s, expr).unwrap(), Value::Bool(true), "{expr}");
    }
}

#[test]
fn dictionary_alignment_keeps_distinct_arithmetic_and_concatenation_policies() {
    let mut db = Database::new();
    let mut s = Session::default();
    for expr in [
        "((1 2!10 20)-(2 3!3 4))~1 2 3!10 17 -4",
        "((1 2!10 20),(2 3 3!5 6 7))~1 2 3!10 5 7",
        "((1 2!10 20)+(2 2 3!5 6 7))~1 2 3!10 25 7",
        "x:til 10000;(sum value (x!x)+(reverse[x]!x))~99990000",
    ] {
        assert_eq!(db.evaluate(&mut s, expr).unwrap(), Value::Bool(true), "{expr}");
    }
    assert!(db.evaluate(&mut s, "(1 1!1 2)+(2 3!4 5)").is_err());
}
