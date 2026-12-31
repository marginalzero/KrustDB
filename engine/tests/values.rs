//! Section 3: values, symbols and memory ownership.
mod qpath;

use krustdb_engine::{
    Column, Database, DisplayOptions, ErrorKind, Session, Sym, TestHost, Value,
    fs::publish,
    render,
};
use std::path::Path;

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> ErrorKind {
    db.evaluate(session, source).expect_err(source).kind()
}

fn fresh() -> (Database, Session) {
    (Database::with_host(Box::new(TestHost::default())), Session::default())
}

#[test]
fn every_value_reports_its_type_number() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("type 1", "-7h"), ("type ()", "0h"), ("type `long$()", "7h"), ("type 1 2", "7h"), ("type 1b", "-1h"),
        ("type 0x2a", "-4h"), ("type 5h", "-5h"), ("type 5i", "-6h"), ("type 1.5e", "-8h"), ("type 1.5", "-9h"),
        ("type \"a\"", "-10h"), ("type \"ab\"", "10h"), ("type `a", "-11h"), ("type 2026.12.01D10:00", "-12h"),
        ("type 2026.12m", "-13h"), ("type 2026.12.01", "-14h"), ("type 2026.12.01T10:00:00.000", "-15h"),
        ("type 0D01:00:00.000000000", "-16h"), ("type 10:00", "-17h"), ("type 10:00:00", "-18h"),
        ("type 10:00:00.000", "-19h"), ("type 0Ng", "-2h"), ("type (1;`a)", "0h"), ("type ([]a:1 2)", "98h"),
        ("type `a`b!1 2", "99h"), ("type ([k:1 2] v:3 4)", "99h"), ("type {x}", "100h"), ("type sum", "101h"),
        ("type (+)", "102h"), ("type (::)", "101h"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
}

#[test]
fn literals_display_as_q_writes_them() {
    let (mut db, mut s) = fresh();
    for source in [
        "1b", "101b", "0x2a", "0x0102", "5h", "1 2 3h", "0Nh", "0Wh", "-0Wh", "5i", "0Ni", "42", "0N", "-0W", "1.5e",
        "2e", "1 2.5e", "1.5", "2f", "1 2.5", "1 2f", "0n", "0w", "-0w", "1e+10", "\"a\"", "\"ab\"", "`a", "`a`b",
        "2026.12.01D10:30:00.000000000", "0Np", "2026.12m", "2026.11 2026.12m", "0Nm", "2026.12.01", "0Nd",
        "2026.12.01T10:30:00.000", "0Nz", "1D02:03:04.000000005", "-0D01:00:00.000000000", "0Nn", "10:30", "0Nu",
        "10:30:15", "0Nv", "10:30:15.250", "0Nt", "10:00 11:00", "`short$()", "`date$()",
        "`timestamp$()", "`guid$()",
    ] {
        assert_eq!(shown(&mut db, &mut s, source), source, "{source}");
    }
    assert_eq!(shown(&mut db, &mut s, "0Ng"), "00000000-0000-0000-0000-000000000000");
    assert_eq!(shown(&mut db, &mut s, "enlist 5h"), ",5h");
    assert_eq!(shown(&mut db, &mut s, "enlist 2026.12.01"), ",2026.12.01");
    assert_eq!(shown(&mut db, &mut s, "1.0"), "1f");
    assert_eq!(shown(&mut db, &mut s, "1e5"), "100000f");
    assert_eq!(shown(&mut db, &mut s, "123456789.0"), "1.234568e+08");
}

#[test]
fn float_display_follows_the_precision_setting() {
    let third = Value::Float(1.0 / 3.0);
    let with = |precision| DisplayOptions { precision, ..DisplayOptions::default() };
    assert_eq!(render(&third, &with(7)), "0.3333333");
    assert_eq!(render(&third, &with(3)), "0.333");
    assert_eq!(render(&third, &with(0)), "0.33333333333333331");
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "\\P 3");
    assert_eq!(render(&eval(&mut db, &mut s, "0.33333333333333331"), &s.display()), "0.333");
}

#[test]
fn integer_families_share_null_and_infinity_conventions() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, "0N 0W -0Wh"), Value::Vector(Column::Shorts(vec![i16::MIN, i16::MAX, i16::MIN + 1].into())));
    assert_eq!(eval(&mut db, &mut s, "0N 0W -0Wi"), Value::Vector(Column::Ints(vec![i32::MIN, i32::MAX, i32::MIN + 1].into())));
    assert_eq!(eval(&mut db, &mut s, "0N 0W -0W"), Value::Vector(Column::Longs(vec![i64::MIN, i64::MAX, i64::MIN + 1].into())));
    /*
     * Booleans have no null; numeric nulls, the empty symbol, the space and
     * the generic null each are one.
     */
    for (source, expected) in [
        ("null 0b", false), ("null 0N", true), ("null 0Nh", true), ("null 0n", true), ("null `", true),
        ("null `a", false), ("null \" \"", true), ("null (::)", true), ("null 0Nd", true), ("null 0Ng", true),
        ("null 0x00", false), ("null 0", false),
    ] {
        assert_eq!(eval(&mut db, &mut s, source), Value::Bool(expected), "{source}");
    }
    assert_eq!(shown(&mut db, &mut s, "null 1 0N 3"), "010b");
    assert_eq!(shown(&mut db, &mut s, "null (1;`;\"a\")"), "010b");
}

#[test]
fn symbols_are_interned_once_per_process() {
    let (mut db, mut s) = fresh();
    let (Value::Symbol(a), Value::Symbol(b)) = (eval(&mut db, &mut s, "`A"), eval(&mut db, &mut s, "one:`A")) else { panic!() };
    assert_eq!(a.id(), b.id());
    assert_eq!(a.id(), Sym::new("A").id());
    assert_ne!(a.id(), Sym::new("B").id());
}

#[test]
fn two_domains_resolve_the_same_index_differently() {
    let host = TestHost::default();
    let mut disk = host.fs.clone();
    let symbols = |name: &str| [&[0xff, 1, 11, 0, 1, 0, 0, 0][..], name.as_bytes(), &[0]].concat();
    let manifest = [&[0xff, 1, 11, 0, 1, 0, 0, 0][..], b"s\0"].concat();
    let mut column = vec![0xfe, b's', b'y', b'm', 0, 0, 0, 0, 0xfd, 0, 20, 0, 0, 0, 0, 0];
    column.extend(1u64.to_le_bytes());
    column.extend(0i32.to_le_bytes());
    for (root, spelling) in [("/one", "X"), ("/two", "Y")] {
        host.fs.create_dir(&Path::new(root).join("t"));
        publish(&mut disk, &Path::new(root).join("sym"), &symbols(spelling)).unwrap();
        publish(&mut disk, &Path::new(root).join("t/.d"), &manifest).unwrap();
        publish(&mut disk, &Path::new(root).join("t/s"), &column).unwrap();
    }
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\l /one");
    eval(&mut db, &mut s, "firsts:exec s from t");
    eval(&mut db, &mut s, "\\l /two");
    eval(&mut db, &mut s, "second:exec s from t");
    assert_eq!(shown(&mut db, &mut s, "firsts"), "`sym$,`X");
    assert_eq!(shown(&mut db, &mut s, "second"), "`sym$,`Y");
    let one = |b| Value::Vector(Column::Bools(vec![b].into()));
    assert_eq!(eval(&mut db, &mut s, "(firsts=`X;second=`X)"), Value::List((vec![one(true), one(false)]).into()));

    // A column already read stays readable after its file is replaced.
    publish(&mut disk, Path::new("/two/t/s"), &[0xfe, 0x20, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    assert_eq!(shown(&mut db, &mut s, "second"), "`sym$,`Y");
}

#[test]
fn changing_an_alias_leaves_the_original() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]x:1 2)");
    eval(&mut db, &mut s, "u:t");
    eval(&mut db, &mut s, "`u insert 3");
    assert_eq!(shown(&mut db, &mut s, "(count t;count u)"), "2 3");
    let original = eval(&mut db, &mut s, "v:10 20");
    let Value::Vector(Column::Longs(mut copy)) = original.clone() else { panic!() };
    copy.make_mut()[0] = 99;
    assert_eq!(eval(&mut db, &mut s, "v"), original);
}

#[test]
fn dictionaries_keep_order_and_duplicate_keys() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d:`a`b`a!1 2 3");
    assert_eq!(eval(&mut db, &mut s, "d`a"), Value::Long(1));
    assert_eq!(shown(&mut db, &mut s, "d`c"), "0N");
    assert_eq!(shown(&mut db, &mut s, "d`b`a"), "2 1");
    assert_eq!(shown(&mut db, &mut s, "key d"), "`a`b`a");
    assert_eq!(shown(&mut db, &mut s, "value d"), "1 2 3");
    assert_eq!(eval(&mut db, &mut s, "count d"), Value::Long(3));
    assert_eq!(shown(&mut db, &mut s, "d"), "a| 1\nb| 2\na| 3");
    assert_eq!(shown(&mut db, &mut s, "`x`yy!(1.5;`s)"), "x | 1.5\nyy| `s");
    assert_eq!(error(&mut db, &mut s, "`a`b!1 2 3"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "1!2"), ErrorKind::Type);
}

#[test]
fn tables_and_keyed_tables_index_by_row_column_and_key() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]sym:`A`B;px:10 20)");
    assert_eq!(shown(&mut db, &mut s, "t 1"), "sym| `B\npx | 20");
    assert_eq!(shown(&mut db, &mut s, "t`px"), "10 20");
    assert_eq!(shown(&mut db, &mut s, "type flip t"), "99h");
    assert_eq!(shown(&mut db, &mut s, "(flip t)`px"), "10 20");
    assert_eq!(eval(&mut db, &mut s, "flip flip t"), eval(&mut db, &mut s, "t"));
    eval(&mut db, &mut s, "kt:([sym:`A`B] px:10 20)");
    assert_eq!(shown(&mut db, &mut s, "kt"), "sym| px\n---| --\nA  | 10\nB  | 20");
    assert_eq!(shown(&mut db, &mut s, "kt`B"), "px| 20");
    assert_eq!(shown(&mut db, &mut s, "kt`Z"), "px|");
    assert_eq!(eval(&mut db, &mut s, "1!t"), eval(&mut db, &mut s, "kt"));
    // Cells pad to the column width, as q prints them.
    assert_eq!(shown(&mut db, &mut s, "key kt"), "sym\n---\nA  \nB  ");
    assert_eq!(error(&mut db, &mut s, "([k:1 2] v:1 2 3)"), ErrorKind::Length);
}

#[test]
fn vectors_and_lists_index_with_nulls_out_of_range() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "v:10 20 30");
    assert_eq!(eval(&mut db, &mut s, "v 1"), Value::Long(20));
    assert_eq!(shown(&mut db, &mut s, "v 5"), "0N");
    assert_eq!(shown(&mut db, &mut s, "v 0 2 9"), "10 30 0N");
    assert_eq!(shown(&mut db, &mut s, "v[1]"), "20");
    assert_eq!(shown(&mut db, &mut s, "(2026.12.01 2026.12.02) 1"), "2026.12.02");
    assert_eq!(shown(&mut db, &mut s, "(1;`a;\"b\") 1"), "`a");
    assert_eq!(error(&mut db, &mut s, "v`a"), ErrorKind::Type);
}

#[test]
fn numbers_widen_and_nulls_compare_lowest() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("1h+1h", "2i"), ("1h+1i", "2i"), ("1h+1", "2"), ("1+1.5", "2.5"), ("1.5e + 1", "2.5e"), ("1.5e + 1.5", "3f"), ("1.5e+1", "15f"),
        ("1b+1b", "2i"), ("0x01+1", "2"), ("2*3.5e", "7e"), ("0Nh+1h", "0Ni"), ("1 2h+1", "2 3"),
        ("1.5>1", "1b"), ("0n<1", "1b"), ("0n=0n", "1b"), ("1h=1", "1b"), ("2026.12.01<2026.12.02", "1b"),
        ("10:00>09:59", "1b"), ("\"a\"<\"b\"", "1b"), ("sum 1 2 3h", "6i"), ("sum 1.5 0n 2", "3.5"), ("sum 101b", "2i"),
        ("neg 1.5", "-1.5"), ("neg 3h", "-3h"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    // NaN results are q's one float null, whatever the CPU makes.
    for source in ["0w-0w", "0w*0", "-0w+0w", "sum 0w -0w", "neg 0n", "0We-0We"] {
        let bits = match eval(&mut db, &mut s, source) {
            Value::Float(f) => f.to_bits(),
            Value::Real(f) => u64::from(f.to_bits()) << 32,
            other => panic!("{source}: {other:?}"),
        };
        assert!(bits == f64::NAN.to_bits() || bits == u64::from(f32::NAN.to_bits()) << 32, "{source}: {bits:#x}");
    }
    // A date and a month compare as the month's first day.
    assert_eq!(shown(&mut db, &mut s, "2026.12.01=2026.12m"), "1b");
    assert_eq!(shown(&mut db, &mut s, "2026.12.01+1"), "2026.12.02");
    assert_eq!(error(&mut db, &mut s, "`a<1"), ErrorKind::Type);
}

#[test]
fn every_vector_type_survives_a_file_and_the_wire() {
    let (mut db, mut s) = fresh();
    for source in [
        "101b", "0x0102", "1 2h", "1 2i", "1 2", "1.5 2e", "1.5 2", "\"ab\"", "`a`b", "2026.12.01D10:00 2026.12.02D11:00",
        "2026.11 2026.12m", "2026.12.01 2026.12.02", "2026.12.01T10:00:00.000 2026.12.01T11:00:00.000",
        "0D01:00:00.000000000 0D02:00:00.000000000", "10:00 11:00", "10:00:00 11:00:00", "10:00:00.000 11:00:00.000",
    ] {
        let value = eval(&mut db, &mut s, source);
        eval(&mut db, &mut s, &format!("`:/saved set {source}"));
        assert_eq!(eval(&mut db, &mut s, "get `:/saved"), value, "{source} through a file");
        let mut bytes = Vec::new();
        krustdb_engine::codec::encode(&value, &mut bytes).unwrap();
        assert_eq!(krustdb_engine::codec::decode_message(&bytes, true), Ok(Ok(value)), "{source} through IPC");
    }
}

#[test]
fn attributes_are_checked_kept_and_reported() {
    use krustdb_engine::Attr;
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "`s#1 2 3"), "`s#1 2 3");
    assert_eq!(shown(&mut db, &mut s, "attr `u#`a`b"), "`u");
    assert_eq!(shown(&mut db, &mut s, "attr 1 2 3"), "`");
    for (source, failure) in [("`s#3 1", "s-fail"), ("`u#1 1", "u-fail"), ("`p#1 2 1", "u-fail")] {
        assert_eq!(db.evaluate(&mut s, source).unwrap_err().text(), failure);
    }
    assert_eq!(shown(&mut db, &mut s, "`g#1 2 1"), "`g#1 2 1");
    assert_eq!(shown(&mut db, &mut s, "`#`s#1 2"), "1 2");
    assert_eq!(shown(&mut db, &mut s, "`s#0n 1 2"), "`s#0n 1 2", "nulls sort first");

    // An append keeps the attribute only while the data still has it.
    eval(&mut db, &mut s, "t:([]a:`s#1 2)");
    eval(&mut db, &mut s, "`t insert 3");
    assert_eq!(shown(&mut db, &mut s, "attr t`a"), "`s");
    eval(&mut db, &mut s, "`t insert 0");
    assert_eq!(shown(&mut db, &mut s, "attr t`a"), "`");
    // Changing an item clears it.
    eval(&mut db, &mut s, "v:`s#1 2 3");
    eval(&mut db, &mut s, "v[0]:0");
    assert_eq!(shown(&mut db, &mut s, "attr v"), "`");

    // Attributes cross the wire and survive a sorted file.
    let sorted = eval(&mut db, &mut s, "`s#10 20");
    let mut bytes = Vec::new();
    krustdb_engine::codec::encode(&sorted, &mut bytes).unwrap();
    assert_eq!(&bytes[..2], [7, Attr::Sorted.code()]);
    assert_eq!(krustdb_engine::codec::decode_message(&bytes, true), Ok(Ok(sorted.clone())));
    eval(&mut db, &mut s, "`:/sorted set `s#10 20");
    assert_eq!(eval(&mut db, &mut s, "get `:/sorted"), sorted);
    /*
     * Unique, parted and grouped files carry q's index image and reload
     * with their attribute.
     */
    eval(&mut db, &mut s, "`:/unique set `u#10 20");
    assert_eq!(shown(&mut db, &mut s, "attr get `:/unique"), "`u");
    assert_eq!(shown(&mut db, &mut s, "get `:/unique"), "`u#10 20");
}

#[test]
fn a_unique_file_states_its_count_and_its_index_is_skipped() {
    let host = TestHost::default();
    let mut file = vec![0xfe, 0x20, 7, 2, 0, 0, 0, 0];
    file.extend(2u64.to_le_bytes());
    file.extend(5i64.to_le_bytes());
    file.extend(9i64.to_le_bytes());
    file.extend([0xaa; 40]); // an index image, rebuilt rather than read
    publish(&mut host.fs.clone(), Path::new("/u"), &file).unwrap();
    let (mut db, mut s) = (Database::with_host(Box::new(host)), Session::default());
    assert_eq!(shown(&mut db, &mut s, "get `:/u"), "`u#5 9");
}

#[test]
fn temporary_file_symbols_preserve_path_bytes_and_suffixes() {
    let (mut db, mut s) = fresh();
    for path in ["plain.dir", "a-b c", "café", "a\"b", "c:\\tmp", "a\nb"] {
        for suffix in ["", "/", "/x", "/x#"] {
            let source = qpath::symbol(Path::new(path), suffix);
            let expect = format!(":{path}{suffix}");
            assert_eq!(
                eval(&mut db, &mut s, &source),
                Value::Symbol(Sym::new(&expect))
            );
        }
    }
}

#[test]
fn a_loaded_column_is_a_view_that_outlives_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prices");
    let (mut db, mut s) = (Database::new(), Session::default());
    let file = qpath::symbol(&path, "");
    eval(&mut db, &mut s, &format!("{file} set 1 2 3"));
    let loaded = eval(&mut db, &mut s, &format!("prices:get {file}"));
    let Value::Vector(Column::Longs(items)) = &loaded else { panic!("{loaded:?}") };
    assert!(items.is_mapped(), "a flat file is mapped, not copied");
    // The descriptor is closed and the file removed; the view stays readable.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(shown(&mut db, &mut s, "prices"), "1 2 3");
    // Changing a copy copies the items first.
    eval(&mut db, &mut s, "copy:prices");
    eval(&mut db, &mut s, "copy[0]:9");
    assert_eq!(shown(&mut db, &mut s, "(prices;copy)"), "1 2 3\n9 2 3");
}

#[test]
fn changing_an_alias_by_index_leaves_the_original() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "a:1 2 3");
    eval(&mut db, &mut s, "b:a");
    eval(&mut db, &mut s, "b[0]:9");
    assert_eq!(shown(&mut db, &mut s, "(a;b)"), "1 2 3\n9 2 3");
    // A bad selector or value changes nothing.
    assert_eq!(error(&mut db, &mut s, "b[5]:1"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "b[0]:1.5"), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "b"), "9 2 3");
    eval(&mut db, &mut s, "d:`a`b!1 2");
    eval(&mut db, &mut s, "d[`c]:3");
    eval(&mut db, &mut s, "d[`a]:0");
    assert_eq!(shown(&mut db, &mut s, "d"), "a| 0\nb| 2\nc| 3");
}

#[test]
fn every_function_family_has_its_type_and_wire_form() {
    let (mut db, mut s) = fresh();
    for (source, code, shown_as) in [
        ("{x}", 100, "{x}"), ("neg", 101, "-:"), ("(+)", 102, "+"), ("(/)", 103, "/"), ("{x+y}[;1]", 104, "{x+y}[;1]"),
        ("'[neg;sum]", 105, "'[-:;sum]"), ("+'", 106, "+'"), ("+/", 107, "+/"), ("+\\", 108, "+\\"), ("-':", 109, "-':"),
        ("+/:", 110, "+/:"), ("+\\:", 111, "+\\:"),
    ] {
        let value = eval(&mut db, &mut s, source);
        assert_eq!(value.type_code(), code, "{source}");
        assert_eq!(value.to_string(), shown_as, "{source}");
        let mut bytes = Vec::new();
        krustdb_engine::codec::encode(&value, &mut bytes).unwrap();
        assert_eq!(bytes[0], code as u8, "{source}");
        let Ok(Ok(decoded)) = krustdb_engine::codec::decode_message(&bytes, true) else { panic!("{source}") };
        assert_eq!(decoded.to_string(), shown_as, "{source} after the wire");
    }
    // The hole in a projection is its own value: generic-null type, null.
    assert_eq!(shown(&mut db, &mut s, "value {x+y}[;1]"), "{x+y}\n::\n1");
    assert_eq!(shown(&mut db, &mut s, "type (value {x+y}[;1]) 1"), "101h");
    assert_eq!(shown(&mut db, &mut s, "null (value {x+y}[;1]) 1"), "1b");
}

#[test]
fn projections_and_iterators_apply() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "f:{[a;b] a-b}");
    for (source, expected) in [
        ("f[10;3]", "7"), ("f[;3] 10", "7"), ("f[10] 3", "7"), ("{x+y+z}[1;;3][2]", "6"), ("(1+) 5", "6"),
        ("(+/) 1 2 3", "6"), ("+\\ 1 2 3", "1 3 6"), ("10 +/ 1 2 3", "16"), ("{x*2}/[3;1]", "8"), ("{x*2}\\[3;1]", "1 2 4 8"),
        ("{x<100}{x*2}/1", "128"), ("-': 1 4 9", "1 3 5"), ("1 2 +/: 10 20", "11 12\n21 22"), ("count each (1 2;3 4 5)", "2 3"),
        ("{x,y}'[1 2;3 4]", "1 3\n2 4"), ("'[neg;sum] 1 2 3", "-6"), ("{x+y} over 1 2 3", "6"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    assert_eq!(error(&mut db, &mut s, "{x+y}'[1 2;3 4 5]"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "f[1;2;3]"), ErrorKind::Rank);
}

#[test]
fn signed_float_casts_and_text_integer_boundaries() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, r#""j"$-2.5 -0.5 0.5 2.5"#),
        Value::Vector(Column::Longs(vec![-3,-1,1,3].into())));
    assert_eq!(eval(&mut db, &mut s, r#""J"$"-9223372036854775808""#), Value::Long(i64::MIN));
    assert_eq!(eval(&mut db, &mut s, "sum null 0x0001ff"), Value::Int(0));
}

#[test]
fn q_casts_terminate_symbols_and_wire_errors_never_leave_trailing_bytes() {
    let (mut db, mut s) = fresh();
    for (expr, bytes) in [
        (r#"`$"a\000b""#, &b"a"[..]),
        (r#"`$"\000a""#, &b""[..]),
        (r#"`$"c"$0xff0080"#, &[0xff][..]),
    ] {
        assert_eq!(eval(&mut db, &mut s, expr), Value::Symbol(Sym::from_bytes(bytes)));
    }
    let raw = Sym::from_bytes(b"one\0two");
    let values = [Value::Symbol(raw), Value::Vector(Column::Symbols(vec![raw].into()))];
    for value in values {
        let mut dest = vec![17, 26];
        assert_eq!(krustdb_engine::codec::encode(&value, &mut dest), Err("type"));
        assert_eq!(dest, [17, 26]);
        assert!(krustdb_engine::storage::encode(&value).is_err());
    }
    assert_eq!(krustdb_engine::codec::encode_error("type\0suffix"), b"\x80type\0");
}

#[test]
fn function_images_expose_code_names_stack_positions_and_verbatim_source() {
    let (mut db, mut s) = fresh();
    let value = eval(&mut db, &mut s, "value {x+y}");
    let Value::List(slots) = value else { panic!("function slots"); };
    assert_eq!(slots.len(), 9);
    assert_eq!(slots[0], Value::Vector(Column::Bytes(vec![0x62,0x61,0x41,0,3].into())));
    assert_eq!(slots[4], Value::Vector(Column::Longs(vec![9,7,8,6,6].into())));
    assert_eq!(shown(&mut db,&mut s,"(value {[a;b] l:1;a+b+c})2"),",`l");
    assert_eq!(shown(&mut db,&mut s,"(value {[a;b] a+b+c})3"),"``c");
    assert_eq!(shown(&mut db,&mut s,"value count"),"13");
    assert_eq!(shown(&mut db,&mut s,"value (::)"),"0");
}

#[test]
fn function_slot_limits_count_unique_constants_locals_and_globals() {
    let (mut db, mut s) = fresh();
    let body = |kind, n| (0..n).map(|i| match kind {
        'l' => format!("a{i}:1"), 'g' => format!("g{i}"), _ => format!("{}", i+2)
    }).collect::<Vec<_>>().join(";");
    for (kind, max, expected) in [('l', 110, "locals"), ('g', 110, "globals"), ('k', 239, "limit")] {
        assert!(db.evaluate(&mut s, &format!("{{{}}}", body(kind,max))).is_ok());
        assert_eq!(db.evaluate(&mut s, &format!("{{{}}}", body(kind,max+1))).unwrap_err().text(), expected);
    }
    assert!(db.evaluate(&mut s, &format!("{{{}}}", vec!["x+42";300].join(";"))).is_ok());
    assert_eq!(db.evaluate(&mut s, &format!("{{{};{}}}",body('g',10),body('k',230))).unwrap_err().text(),"limit");
}

#[test]
fn function_origin_belongs_to_defining_script_and_survives_nested_calls() {
    let host = TestHost::default();
    let mut files = host.fs.clone();
    publish(&mut files, Path::new("/outer.q"), b"/ comment\nfactory:{[x] {x+1}}\n\\l /inner.q\nafter:{y}\n").unwrap();
    publish(&mut files, Path::new("/inner.q"), b"\n\ninner:{x}\n").unwrap();
    let mut db = Database::with_host(Box::new(host));
    let mut session = Session::default();
    db.load_script(&mut session, Path::new("/outer.q")).unwrap();
    for (expression, path, line) in [("factory[0]", "/outer.q", 2), ("inner", "/inner.q", 3),
                                     ("after", "/outer.q", 4), ("{x}", "", 0)] {
        let Value::List(slots) = eval(&mut db, &mut session, &format!("value {expression}")) else { panic!("function slots") };
        assert_eq!(slots[slots.len()-3], Value::Vector(Column::Chars(path.as_bytes().to_vec().into())));
        assert_eq!(slots[slots.len()-2], Value::Long(line));
    }
}

#[test]
fn script_decoder_and_loader_share_record_boundaries_and_comments() {
    let host = TestHost::default();
    let bytes = b"#!/usr/bin/env krustdb\r\n/\r\nfail\r\n\\\r\n/ comment\r\nf:{x+\r\n 2}\r\nanswer:f 40\r\n\\\r\nforbidden:1\r\n";
    publish(&mut host.fs.clone(), Path::new("/script.q"), bytes).unwrap();
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    db.load_script(&mut s, Path::new("/script.q")).unwrap();
    assert_eq!(eval(&mut db,&mut s,"answer"), Value::Long(42));
    assert!(db.evaluate(&mut s,"forbidden").is_err());
    assert_eq!(shown(&mut db,&mut s,r#"first -39!("a";" b";"";"c")"#),"1 4");
    let Value::List(v) = eval(&mut db,&mut s,"-39!0xff0a31") else { panic!("script records") };
    assert_eq!(v[1], Value::List(vec![Value::Vector(Column::Chars(vec![255].into())),Value::Vector(Column::Chars(vec![b'1'].into()))].into()));
    assert_eq!(error(&mut db,&mut s,r#"-39!("a";1)"#),ErrorKind::Type);
}

#[test]
fn serialized_q_values_validate_headers_boolean_payloads_and_error_boundaries() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db,&mut s,"-9!-8!101b"), Value::Vector(Column::Bools(vec![true,false,true].into())));
    for body in ["0x", "0x010000000a000000ff02", "0x0100000009000000ff01", "0x010000000e000000807479706500", "0x010000000f00000080747970650011"] {
        let err = db.evaluate(&mut s,&format!("-9!{body}")).unwrap_err();
        let wanted = if body == "0x010000000e000000807479706500" { "type" } else { "badmsg" };
        assert_eq!(err.text(),wanted);
    }
}

#[test]
fn script_grouping_projection_keeps_its_public_wire_image() {
    let (mut db, mut s) = fresh();
    let value = eval(&mut db, &mut s, ".Q.ld");
    let mut image = Vec::new();
    krustdb_engine::codec::encode(&value, &mut image).unwrap();
    assert_eq!(image, [104,2,0,0,0,102,16,249,217,255,255,255,255,255,255,255]);
    assert_eq!(shown(&mut db, &mut s, r#"first .Q.ld ("x";" y";"z")"#), "1 3");
}

#[test]
fn md5_selects_character_escape_or_vector_digest_by_q_type() {
    let (mut db, mut s) = fresh();
    for (q, bytes) in [(r#"md5 "a""#, b"\\141".as_slice()), (r#"-15!"c"$0xff"#, b"\\/77")] {
        assert_eq!(eval(&mut db, &mut s, q), Value::Vector(Column::Chars(bytes.to_vec().into())));
    }
    assert_eq!(eval(&mut db, &mut s,r#"md5 enlist "a""#), eval(&mut db, &mut s,"md5 enlist 0x61"));
}

#[test]
fn enum_source_uses_the_current_domain_and_keeps_unresolved_ordinals() {
    let (mut db, mut s) = fresh();
    let mut check = |source, expected: &[u8]| {
        assert_eq!(eval(&mut db, &mut s, source), Value::Vector(Column::Chars(expected.to_vec().into())));
    };
    check("-3!`missing!1", b"`missing!1");
    check("sym:`a`b; e:`sym!1 0; t:([]v:e); sym:`x`y; -3!t", b"+(,`v)!,`sym$`y`x");
    check("-3!`sym!1 5", b"`sym$`y`");
    check("delete sym from `.; -3!e", b"`sym!1 0");
    check("-3!enlist first e", b"`sym!,1");
}

#[test]
fn compound_foreign_key_casts_share_first_row_ordinals_with_qsql() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "s:([a:`p`p`p`q;b:1 1 2 1]v:10 20 30 40)");
    assert_eq!(shown(&mut db, &mut s, "-3!`s$(`p;1)"), "\"`s!0\"");
    eval(&mut db, &mut s, "f:`s$([]b:1 2 1;a:`q`p`p); t:([]f:f)");
    assert_eq!(shown(&mut db, &mut s, "exec f.v from t"), "40 30 10");
    assert_eq!(db.evaluate(&mut s, "`s$(`q;2)").unwrap_err().to_string(), "cast");
    assert_eq!(db.evaluate(&mut s, "`s$enlist `q").unwrap_err().to_string(), "length");
}

#[test]
fn memory_introspection_counts_shared_columns_and_prefaults_mapped_views() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, "-16!1 2 3"), Value::Int(1));
    assert_eq!(eval(&mut db, &mut s, "a:1 2 3; -16!a"), Value::Int(2));
    assert_eq!(eval(&mut db, &mut s, "a:1 2 3;b:a;-16!a"), Value::Int(3));
    assert_eq!(eval(&mut db, &mut s, "-120!a"), Value::Long(0));
    eval(&mut db, &mut s, "`:mapped set til 3000; t:([]v:get `:mapped)");
    assert_eq!(eval(&mut db, &mut s, "t~-23!t"), Value::Bool(true));
    assert_eq!(eval(&mut db, &mut s, "sum exec v from t"), Value::Long(4498500));
}

#[test]
fn enum_slot_availability_tracks_successful_domain_creation() {
    let (mut db, mut s) = fresh();
    for expr in ["-10!20h", "-10!\"j\"", "-10!\"*\"", "-10!76h"] {
        assert_eq!(eval(&mut db, &mut s, expr), Value::Bool(true), "{expr}");
    }
    eval(&mut db, &mut s, "domain:`one`two");
    assert!(db.evaluate(&mut s, "`domain$`missing").is_err());
    assert_eq!(eval(&mut db, &mut s, "-10!20h"), Value::Bool(true));
    eval(&mut db, &mut s, "`domain$`one");
    assert_eq!(eval(&mut db, &mut s, "-10!20h"), Value::Bool(false));
    assert_eq!(eval(&mut db, &mut s, "-10!21h"), Value::Bool(true));
}

#[test]
fn runtime_license_metadata_is_an_empty_general_list() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, ".z.l"), Value::List(Default::default()));
}
