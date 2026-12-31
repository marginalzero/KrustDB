//! Tables with general columns: strings, lists and mixed items, their
//! shape verbs, q's insert and upsert rules, attributes on general lists,
//! and enumerations as values.
mod qpath;

use krustdb_engine::{
    Column, Database, ErrorKind, FilePolicy, LogSync, Session, TestHost, Value, codec, items::Attr,
};
use std::path::Path;

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn error_text(db: &mut Database, session: &mut Session, source: &str) -> String {
    db.evaluate(session, source).expect_err(source).text().to_owned()
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> ErrorKind {
    db.evaluate(session, source).expect_err(source).kind()
}

fn fresh() -> (TestHost, Database, Session) {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let db = Database::with_host(Box::new(host.clone()));
    (host, db, Session::default())
}

/// `x~y` evaluated in q.
fn same(db: &mut Database, s: &mut Session, x: &str, y: &str) {
    assert_eq!(eval(db, s, &format!("({x})~{y}")), Value::Bool(true), "{x} ~ {y}");
}

const NESTED: &str = "t:([]s:`a`b;str:(\"ab\";\"cdef\");n:(1 2;3 4 5);m:(`x;1))";

#[test]
fn a_table_holds_strings_lists_and_mixed_items() {
    let (_h, mut db, mut s) = fresh();
    eval(&mut db, &mut s, NESTED);
    same(&mut db, &mut s, "t`str", "(\"ab\";\"cdef\")");
    same(&mut db, &mut s, "exec n from t where s=`b", "enlist 3 4 5");
    same(&mut db, &mut s, "t 1", "`s`str`n`m!(`b;\"cdef\";3 4 5;1)");
    same(&mut db, &mut s, "count select from t where 2<count each str", "1");
    same(&mut db, &mut s, "flip `a`b!(1 2;(3;`x))", "([]a:1 2;b:(3;`x))");
    same(&mut db, &mut s, "cols flip (`a`a)!(1 2;3 4)", "`a`a");
    same(&mut db, &mut s, "cols flip (`$\"a b\";`c)!(1 2;3 4)", "(`$\"a b\";`c)");
    same(&mut db, &mut s, "(`a`b!(1;\"x\");`a`b!(2;\"yy\"))", "([]a:1 2;b:(\"x\";\"yy\"))");
    // Taken out of a table, a general column is a general list.
    assert_eq!(eval(&mut db, &mut s, "type t`m"), Value::Short(0));
    // Sorting a general column uses q's order across types.
    same(&mut db, &mut s, "exec a from `a xasc ([]a:(\"b\";\"a\";\"ab\"))", "(\"a\";\"b\";\"ab\")");
}

#[test]
fn meta_shows_nested_types_and_attributes() {
    let (_h, mut db, mut s) = fresh();
    for (source, letters) in [
        ("([]a:(1 2;3 4);b:(\"ab\";\"cd\");c:(`a;1))", "\"JC \""),
        ("0#([]a:(1 2;3 4))", "enlist \" \""),
        ("([]a:1 2;b:1 2i;c:\"ab\";d:`a`b)", "\"jics\""),
        ("([k:1 2]v:3 4)", "\"jj\""),
    ] {
        same(&mut db, &mut s, &format!("exec t from 0!meta {source}"), letters);
    }
    same(&mut db, &mut s, "exec a from 0!meta ([]a:`s#1 2;b:`g#3 4)", "`s`g");
    same(&mut db, &mut s, "keys ([k:`x`y]v:1 2)", "enlist `k");
    same(&mut db, &mut s, "keys ([]a:1 2)", "`symbol$()");
    assert_eq!(error(&mut db, &mut s, "meta `a`b!1 2"), ErrorKind::Type);
}

#[test]
fn shape_verbs_key_rename_and_reorder_columns() {
    let (_h, mut db, mut s) = fresh();
    same(&mut db, &mut s, "`a`b xkey ([]a:1 2;b:3 4;c:5 6)", "([a:1 2;b:3 4]c:5 6)");
    same(&mut db, &mut s, "() xkey ([k:`x`y]v:1 2)", "([]k:`x`y;v:1 2)");
    assert_eq!(error_text(&mut db, &mut s, "`c xkey ([]a:1 2;b:3 4)"), "c");
    same(&mut db, &mut s, "`x xcol ([]a:1 2;b:3 4)", "([]x:1 2;b:3 4)");
    same(&mut db, &mut s, "(enlist[`b]!enlist`q) xcol ([]a:1 2;b:3 4)", "([]a:1 2;q:3 4)");
    same(&mut db, &mut s, "`x`y xcol ([k:1 2]v:3 4)", "([x:1 2]y:3 4)");
    assert_eq!(error(&mut db, &mut s, "`x`y`z xcol ([]a:1 2;b:3 4)"), ErrorKind::Length);
    same(&mut db, &mut s, "`c`a xcols ([]a:1 2;b:3 4;c:5 6)", "([]c:5 6;a:1 2;b:3 4)");
    assert_eq!(error_text(&mut db, &mut s, "`x xcols ([]a:1 2)"), "x");
}

#[test]
fn insert_follows_q_typing_rules_and_rejects_whole_batches() {
    let (_h, mut db, mut s) = fresh();
    // Rows by name in any order; a batch table with missing columns.
    eval(&mut db, &mut s, "t:([]a:1 2;b:`x`y)");
    eval(&mut db, &mut s, "`t insert `b`a!(`z;3)");
    same(&mut db, &mut s, "t", "([]a:1 2 3;b:`x`y`z)");
    eval(&mut db, &mut s, "`t insert ([]a:enlist 4)");
    same(&mut db, &mut s, "t", "([]a:1 2 3 4;b:`x`y`z`)");
    // An int widens into a long column.
    same(&mut db, &mut s, "`t insert (5i;`w)", "enlist 4");
    let before = eval(&mut db, &mut s, "t");
    assert_eq!(error(&mut db, &mut s, "`t insert (6;7)"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "`t insert (6 7;`v)"), ErrorKind::Length);
    assert_eq!(error_text(&mut db, &mut s, "`t insert `a`c!(6;7)"), "mismatch");
    assert_eq!(eval(&mut db, &mut s, "t"), before);
    // Empty general columns take the type of the first insert.
    eval(&mut db, &mut s, "e:([]a:();b:())");
    eval(&mut db, &mut s, "`e insert (1;\"ab\")");
    same(&mut db, &mut s, "exec t from 0!meta e", "\"jC\"");
    eval(&mut db, &mut s, "f:([]a:();b:())");
    eval(&mut db, &mut s, "`f insert (1 2;(\"ab\";\"c\"))");
    same(&mut db, &mut s, "f", "([]a:1 2;b:(\"ab\";\"c\"))");
    // A nested column takes a list as one item.
    eval(&mut db, &mut s, "n:([]k:1 2;v:(\"ab\";\"cd\"))");
    eval(&mut db, &mut s, "`n insert (3;\"efg\")");
    same(&mut db, &mut s, "n`v", "(\"ab\";\"cd\";\"efg\")");
    // Keyed tables refuse existing keys.
    eval(&mut db, &mut s, "kt:([k:`x`y]v:1 2)");
    same(&mut db, &mut s, "`kt insert (`z;3)", "enlist 2");
    assert_eq!(error_text(&mut db, &mut s, "`kt insert (`x;9)"), "insert");
    same(&mut db, &mut s, "kt", "([k:`x`y`z]v:1 2 3)");
}

#[test]
fn upsert_appends_to_simple_tables_and_replaces_keyed_rows() {
    let (_h, mut db, mut s) = fresh();
    same(&mut db, &mut s, "([]a:1 2) upsert 3", "([]a:1 2 3)");
    same(&mut db, &mut s, "([]a:1 2;b:`x`y) upsert (3;`z)", "([]a:1 2 3;b:`x`y`z)");
    assert_eq!(error_text(&mut db, &mut s, "([]a:1 2) upsert ([]b:enlist 3)"), "mismatch");
    same(&mut db, &mut s, "([k:`x`y]v:1 2) upsert (`x;10)", "([k:`x`y]v:10 2)");
    same(&mut db, &mut s, "([k:`x`y]v:1 2;w:3 4) upsert ([k:enlist`z]v:enlist 20)", "([k:`x`y`z]v:1 2 20;w:3 4 0N)");
    eval(&mut db, &mut s, "kt:([k:`x`y]v:1 2)");
    eval(&mut db, &mut s, "`kt upsert ([]k:`y`z;v:20 30)");
    same(&mut db, &mut s, "kt", "([k:`x`y`z]v:1 20 30)");
}

#[test]
fn general_lists_carry_attributes() {
    let (_h, mut db, mut s) = fresh();
    for (source, attr) in [("`s#(1;`a)", "`s"), ("`u#(1 2;3 4)", "`u"), ("asc (3;1;`a)", "`s"), ("asc (1 2;1;0 5)", "`s")] {
        same(&mut db, &mut s, &format!("attr {source}"), attr);
    }
    same(&mut db, &mut s, "asc (`b;1;\"a\";2.5)", "`s#(1;2.5;\"a\";`b)");
    assert_eq!(error_text(&mut db, &mut s, "`s#(`a;1)"), "s-fail");
    assert_eq!(error_text(&mut db, &mut s, "`u#(1 2;1 2)"), "u-fail");
    // A change clears the attribute.
    eval(&mut db, &mut s, "x:`s#(1;`a)");
    eval(&mut db, &mut s, "x[0]:`z");
    same(&mut db, &mut s, "attr x", "`");
    // The attribute survives serialization.
    same(&mut db, &mut s, "attr -9!-8!`s#(1;2 3)", "`s");
}

#[test]
fn enumerations_are_values() {
    let (_h, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "sym:`a`b`c; e:`sym$`b`a");
    for (source, expected) in [
        ("\"j\"$e", "1 0"),
        ("`long$e", "1 0"),
        ("value e", "`b`a"),
        ("key e", "`sym"),
        ("e,`c", "`b`a`c"),
        ("value `sym!0 1", "`a`b"),
        ("type `sym!0 1", "20h"),
        ("value `sym?`d", "`d"),
        ("sym", "`a`b`c`d"),
    ] {
        same(&mut db, &mut s, source, expected);
    }
    assert_eq!(error_text(&mut db, &mut s, "e[0]:`zz"), "cast");
    assert_eq!(error(&mut db, &mut s, "e like \"a\""), ErrorKind::Type);
}

#[test]
fn nested_tables_round_trip_through_ipc_and_serialization() {
    let (_h, mut db, mut s) = fresh();
    eval(&mut db, &mut s, NESTED);
    let t = eval(&mut db, &mut s, "t");
    let mut bytes = Vec::new();
    codec::encode(&t, &mut bytes).unwrap();
    let (back, _) = codec::decode(&bytes, true).unwrap();
    assert!(back.identical(&t));
    same(&mut db, &mut s, "-9!-8!t", "t");
    same(&mut db, &mut s, "meta -9!-8!t", "meta t");
    same(&mut db, &mut s, "-9!-8!([k:(\"a\";\"bc\")]v:(1;`x))", "([k:(\"a\";\"bc\")]v:(1;`x))");
}

#[test]
fn nested_columns_are_splayed_in_q_4_1_layout() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:.Q.en[`:/db;([]s:`a`b;str:(\"ab\";\"cdef\");n:(1 2;3 4 5))]");
    eval(&mut db, &mut s, "`:/db/t/ set t");
    same(&mut db, &mut s, "get `:/db/t/", "t");
    same(&mut db, &mut s, "meta get `:/db/t/", "meta t");
    same(&mut db, &mut s, "key `:/db/t", "`s#`$(\".d\";\"n\";\"n#\";\"s\";\"str\";\"str#\")");
    let main = host.fs.contents(Path::new("/db/t/str")).unwrap();
    assert_eq!(&main[4080..4084], &[0xfd,1,77,0]);
    assert_eq!(&main[4096..4104], &(1u64 << 56).to_le_bytes());
    assert_eq!(&main[4104..], &((1u64 << 56) + 4).to_le_bytes());
    let data = host.fs.contents(Path::new("/db/t/str#")).unwrap();
    assert_eq!(&data[4096..], b"\x89\x02ab\x89\x04cdef");
    // Appends extend the offsets and the data together.
    eval(&mut db, &mut s, "`:/db/t/ upsert .Q.en[`:/db;([]s:enlist`c;str:enlist\"xyz\";n:enlist 9 9)]");
    same(&mut db, &mut s, "exec str from get `:/db/t/", "(\"ab\";\"cdef\";\"xyz\")");
    same(&mut db, &mut s, "exec n from get `:/db/t/", "(1 2;3 4 5;9 9)");
    eval(&mut db, &mut s, "`:/db/m/ set ([]m:(1;2 3;til 100))");
    same(&mut db, &mut s, "get `:/db/m/", "([]m:(1;2 3;til 100))");
    same(&mut db, &mut s, "count get `:/db/m/", "3");
}

#[test]
fn nested_tables_survive_the_log_and_a_restart() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    db.open_log(Path::new("/nested.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "t:([]a:();b:())");
    eval(&mut db, &mut s, "`t insert (1;\"ab\")");
    eval(&mut db, &mut s, "`t insert (2;\"cde\")");
    eval(&mut db, &mut s, "kt:([k:(\"x\";\"yz\")]v:(1;`a))");
    let before = (eval(&mut db, &mut s, "t"), eval(&mut db, &mut s, "kt"));
    drop(db);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    db.open_log(Path::new("/nested.log"), LogSync::Durable).unwrap();
    assert!(eval(&mut db, &mut s, "t").identical(&before.0));
    assert!(eval(&mut db, &mut s, "kt").identical(&before.1));
    same(&mut db, &mut s, "exec t from 0!meta t", "\"jC\"");
}

#[test]
fn a_general_column_value_never_escapes_as_a_vector() {
    let (_h, mut db, mut s) = fresh();
    eval(&mut db, &mut s, NESTED);
    for source in ["t`m", "exec m from t", "first flip t`m`n", "value flip t", "(0!t)`str"] {
        let value = eval(&mut db, &mut s, source);
        let escaped = |v: &Value| matches!(v, Value::Vector(Column::Mixed(_)));
        let inner = match &value {
            Value::List(items) => items.iter().any(escaped),
            other => escaped(other),
        };
        assert!(!escaped(&value) && !inner, "{source}");
    }
    let Value::List(items) = eval(&mut db, &mut s, "`s#(1;`a)") else { panic!("a list") };
    assert_eq!(items.attr(), Attr::Sorted);
}

#[test]
fn older_flat_nested_columns_can_be_reopened_and_republished() {
    use krustdb_engine::fs::publish;
    let (host, mut db, mut s) = fresh();
    eval(&mut db,&mut s,r#"`:/legacy/ set ([]str:("aa";"bbb"))"#);
    let mut legacy = vec![0xfe, 0x20, 87, 0];
    legacy.resize(16, 0);
    legacy.extend(2u64.to_le_bytes());
    legacy.extend(5u64.to_le_bytes());
    let mut files = host.fs.clone();
    publish(&mut files, Path::new("/legacy/str"), &legacy).unwrap();
    publish(&mut files, Path::new("/legacy/str#"), b"aabbb").unwrap();
    same(&mut db,&mut s,"exec str from get `:/legacy/",r#"("aa";"bbb")"#);
    eval(&mut db,&mut s,r#"`:/legacy/ upsert ([]str:enlist "cccc")"#);
    same(&mut db,&mut s,"exec str from get `:/legacy/",r#"("aa";"bbb";"cccc")"#);
    assert_eq!(files.contents(Path::new("/legacy/str")).unwrap()[4082],77);
}

#[test]
fn mapped_symbol_cells_resolve_bytes_from_their_own_companion() {
    use krustdb_engine::{fs::publish, storage::load_stored_in, storage::Stored, Sym};
    let (host, _, _) = fresh();
    let mut fs = host.fs.clone();
    let mut root = vec![0;4096];
    root[..2].copy_from_slice(&[0xfd,0x20]);
    root[4080..4084].copy_from_slice(&[0xfd,1,77,0]);
    let mut side = root.clone();
    side[4081..4084].copy_from_slice(&[0,4,0]);
    // Compact symbol atom and vector, followed by a full symbol vector.
    for reference in [1u64<<56,(1u64<<56)+5,(3u64<<56)+16] { root.extend(reference.to_le_bytes()); }
    side.push(116); side.extend(1i32.to_le_bytes());
    side.extend([138,2]); side.extend(0i32.to_le_bytes()); side.extend(i32::MIN.to_le_bytes());
    side.resize(4096+16,0);
    side.extend([0xfb,0,20,0,1,0,0,0]); side.extend(2u64.to_le_bytes());
    for x in [1i64,0,-1] { side.extend(x.to_le_bytes()); }
    let names = [255,1,11,0,0,0,0,0,128,0,255,0];
    for (path, data) in [("/m",root.as_slice()),("/m#",side.as_slice()),("/m##",&names)] {
        publish(&mut fs,Path::new(path),data).unwrap();
    }
    let Stored::Value(Value::List(values)) = load_stored_in(&mut fs,Path::new("/m")).unwrap() else { panic!("mapped symbols") };
    let (a,b) = (Sym::from_bytes(&[128]),Sym::from_bytes(&[255]));
    assert_eq!(values[0],Value::Symbol(b));
    assert_eq!(values[1],Value::Vector(Column::Symbols(vec![a,Sym::new("")].into())));
    assert_eq!(values[2],Value::Vector(Column::Symbols(vec![b,a].into())));
    side[4097..4101].copy_from_slice(&2i32.to_le_bytes());
    publish(&mut fs,Path::new("/m#"),&side).unwrap();
    assert!(load_stored_in(&mut fs,Path::new("/m")).is_err());
}

#[test]
fn splayed_publication_owns_only_referenced_symbol_dictionaries() {
    use krustdb_engine::fs::publish;
    let (host, mut db, mut s) = fresh();
    let mut fs = host.fs.clone();
    eval(&mut db, &mut s, "t:([]a:1 2 3;v:(`a;1;30#`b`a));`:/t/ set t");
    same(&mut db, &mut s, "get `:/t/", "t");
    let dict = Path::new("/t/v##");
    assert_eq!(&fs.contents(dict).unwrap()[8..], b"a\0b\0");
    eval(&mut db, &mut s, "update a:a+1 from `:/t/");
    same(&mut db, &mut s, "exec v from get `:/t/", "t`v");
    eval(&mut db, &mut s, "`:/t/ upsert ([]a:enlist 5;v:enlist `c`d)");
    same(&mut db, &mut s, "last exec v from get `:/t/", "`c`d");
    assert_eq!(&fs.contents(dict).unwrap()[8..], b"a\0b\0c\0d\0");
    eval(&mut db, &mut s, "update v:(1;2 3;4;5) from `:/t/");
    assert!(fs.contents(dict).is_none());
    publish(&mut fs, dict, b"unrelated").unwrap();
    eval(&mut db, &mut s, "update a:a+1 from `:/t/");
    assert_eq!(error(&mut db, &mut s, "update v:(`z;2 3;4;5) from `:/t/"), ErrorKind::Domain);
    assert_eq!(fs.contents(dict).unwrap(), b"unrelated");
    same(&mut db, &mut s, "exec v from get `:/t/", "(1;2 3;4;5)");
}

#[test]
fn stepped_dictionaries_preserve_keys_and_use_the_last_matching_boundary() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d:`s#1 3 5!`a`b`c");
    for mutation in ["d[2]:`x", "`d upsert (enlist 6)!enlist `x"] {
        assert_eq!(error_text(&mut db, &mut s, mutation), "step");
        same(&mut db, &mut s, "key d", "`s#1 3 5");
    }
    eval(&mut db, &mut s, "t:`s#([k:1 3 3 5]v:`a`b`c`d)");
    same(&mut db, &mut s, "(t 4)`v", "`c");
    same(&mut db, &mut s, "exec v from t ([]k:0 3 6)", "``c`d");
    eval(&mut db, &mut s, "t:`s#([a:`x`x`y;b:1 3 5]v:10 30 50)");
    same(&mut db, &mut s, "(t (`x;2))`v", "10");
    same(&mut db, &mut s, "(t (`y;2))`v", "0N");
}

#[test]
fn splayed_containers_round_trip_tables_dicts_and_shared_nested_symbols() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "inner:([]v:1 2;s:`cat`dog);d:`a`b!(42;inner);t:([]m:(inner;d;(d;inner;::)))");
    eval(&mut db, &mut s, "`:/db/t/ set t");
    same(&mut db, &mut s, "get `:/db/t/", "t");
    let file = host.fs.contents(Path::new("/db/t/m#")).unwrap();
    assert_eq!(&file[4096..4100], &[0xfb, 0, 98, 0]);
    assert!(host.fs.contents(Path::new("/db/t/m##")).is_some());
    eval(&mut db, &mut s, "`:/db/t/ upsert ([]m:enlist d)");
    same(&mut db, &mut s, "last exec m from get `:/db/t/", "d");
}

#[test]
fn mapped_function_values_keep_namespaces_projection_slots_and_adverbs() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "system\"d .calc\"");
    eval(&mut db, &mut s, "offset:5;f:{x+offset}");
    eval(&mut db, &mut s, "system\"d .\"");
    eval(&mut db, &mut s, "t:([]m:(.calc.f;{x+y}[2;];+/));`:/functions/ set t");
    eval(&mut db, &mut s, "fs:exec m from get `:/functions/");
    for (q, n) in [("(fs 0) 37", 42), ("(fs 1) 40", 42), ("(fs 2) 12 30", 42)] {
        assert_eq!(eval(&mut db, &mut s, q), Value::Long(n), "{q}");
    }
}

#[test]
fn mapped_enum_cells_restore_ordinals_and_the_correct_domain_after_restart() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/d1 set d1:`red`blue;`:/db/d2 set d2:`cyan`green");
    eval(&mut db, &mut s, "v:`d1$`blue`red;w:`d2$`green`cyan;t:([]m:(v 0;v;16#w;w 1));`:/db/t/ set t");
    let dict = host.fs.contents(Path::new("/db/t/m##")).unwrap();
    assert_eq!(krustdb_engine::storage::decode(&dict).unwrap(), Value::Vector(Column::Symbols(vec!["d1".into(),"d2".into()].into())));
    let mut db = Database::with_host(Box::new(host));
    for q in ["m:exec m from get `:/db/t/;`blue~value m 0", "`blue`red~value m 1", "(16#`green`cyan)~value m 2", "`cyan~value m 3"] {
        assert_eq!(eval(&mut db, &mut s, q), Value::Bool(true), "{q}");
    }
}

#[test]
fn adjacent_mapped_cells_with_different_nested_list_attributes_stay_distinct() {
    let (host, mut writer, mut session) = fresh();
    eval(&mut writer, &mut session,
        "plain:(1;`s);ordered:`s#plain;`:/db/t/ set ([]v:(plain;ordered;ordered;plain))");
    drop(writer);
    let mut reader = Database::with_host(Box::new(host));
    same(&mut reader, &mut session, "attr each (get `:/db/t/)`v", "``s`s`");
}

#[test]
fn large_anymap_numeric_rows_survive_publication_and_keep_float_bits() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    let mut s = Session::default();
    let table = qpath::symbol(dir.path(), "/t/");
    eval(&mut db, &mut s, &format!("{table} set ([]v:(til 20003;12;`a))"));
    let last = eval(&mut db, &mut s, &format!("first (get {table})`v"));
    let Value::Vector(Column::Longs(longs)) = last else { panic!("expected longs") };
    #[cfg(target_endian = "little")]
    assert!(longs.is_mapped());
    eval(&mut db, &mut s, &format!("{table} set ([]v:(10000#-0.0;1))"));
    assert_eq!(longs[20002], 20002);
    let Value::Vector(Column::Floats(floats)) = eval(&mut db, &mut s,
        &format!("first (get {table})`v")) else { panic!("expected floats") };
    assert!(floats.iter().all(|v| v.to_bits() == (-0.0f64).to_bits()));
}
