//! Section 2 (Engine) acceptance tests through the library and the CLI.
use krustdb_engine::{
    Builtin, Column, Database, ErrorKind, Origin, RequestContext, Session, Table, Value,
    storage::save_value,
};
use std::{fs, path::Path, process::{Command, Output}, sync::Arc};

const TRADE: &str = "trade:([]sym:`A`B`A;px:10 20 30;qty:2 3 4)";
const QUERY: &str = "exec sum px*qty from trade where sym=`A";

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> ErrorKind {
    db.evaluate(session, source).expect_err(source).kind()
}

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_krustdb")).args(args).current_dir(dir).output().unwrap()
}

fn table(db: &Database, name: &str) -> Arc<Table> {
    match db.global(name) {
        Some(Value::Table(t)) => Arc::clone(t),
        other => panic!("{name} is {other:?}"),
    }
}

#[test]
fn bindings_persist_within_a_session() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "x:40");
    assert_eq!(eval(&mut db, &mut s, "x+2"), Value::Long(42));
}

#[test]
fn a_fresh_process_has_a_fresh_namespace() {
    let dir = tempfile::tempdir().unwrap();
    assert!(cli(dir.path(), &["-e", "x:40"]).status.success());
    let fresh = cli(dir.path(), &["-e", "x+2"]);
    assert!(!fresh.status.success());
    assert_eq!(fresh.stderr, b"'x\n");
}

#[test]
fn the_trade_calculation_is_a_long_atom() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, TRADE);
    assert_eq!(eval(&mut db, &mut s, QUERY), Value::Long(140));
    let selected = eval(&mut db, &mut s, "select px, qty from trade where sym=`A");
    let expected = Table::new(vec![
        ("px".into(), Column::Longs(vec![10, 30].into())),
        ("qty".into(), Column::Longs(vec![2, 4].into())),
    ]).unwrap();
    assert_eq!(selected, Value::Table(Arc::new(expected)));
    // An empty selection keeps column types; its sum is long zero.
    assert_eq!(eval(&mut db, &mut s, "exec sum px*qty from trade where sym=`Z"), Value::Long(0));
}

#[test]
fn a_bad_last_column_leaves_the_table_unchanged() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, TRADE);
    let before = table(&db, "trade");
    assert_eq!(error(&mut db, &mut s, "`trade insert (`C;40;`bad)"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "`trade insert (`C;40)"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "`trade insert (`C`D;40 50;5)"), ErrorKind::Length);
    assert_eq!(*table(&db, "trade"), *before);
    assert_eq!(eval(&mut db, &mut s, "count trade"), Value::Long(3));
}

#[test]
fn a_retained_table_keeps_its_contents_after_an_insert() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, TRADE);
    let reader = table(&db, "trade");
    assert_eq!(eval(&mut db, &mut s, "`trade insert (`A;50;6)"), Value::Vector(Column::Longs(vec![3].into())));
    assert_eq!(reader.row_count(), 3);
    assert_eq!(table(&db, "trade").row_count(), 4);
    assert_eq!(eval(&mut db, &mut s, QUERY), Value::Long(440));
    // Another binding to the old value is a reader too.
    eval(&mut db, &mut s, "old:trade");
    eval(&mut db, &mut s, "`trade insert (`B`B;1 2;3 4)");
    assert_eq!(eval(&mut db, &mut s, "count old"), Value::Long(4));
    assert_eq!(eval(&mut db, &mut s, "count trade"), Value::Long(6));
}

/// A generated sequence of inserts, replacements and failed inserts leaves
/// the engine and a row model identical after each operation.
#[test]
fn seeded_mutations_agree_with_a_row_model() {
    for seed in 0..16 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let (mut db, mut s) = (Database::new(), Session::default());
        eval(&mut db, &mut s, "t:([]sym:`symbol$();px:`long$();qty:`long$())");
        let mut rows: Vec<(String, i64, i64)> = Vec::new();
        for step in 0..60 {
            let sym = ["A", "B", "C"][rng.usize(0..3)].to_owned();
            let (px, qty) = (rng.i64(-50..=50), rng.i64(-9..=9));
            match rng.usize(0..6) {
                0 => {
                    let source = format!("`t insert (`{sym};{px};`wrong)");
                    assert_eq!(error(&mut db, &mut s, &source), ErrorKind::Type, "seed {seed} step {step}");
                }
                1 => {
                    let source = format!("t:select from t where sym=`{sym}");
                    eval(&mut db, &mut s, &source);
                    rows.retain(|r| r.0 == sym);
                }
                _ => {
                    let source = format!("`t insert (`{sym};{px};{qty})");
                    let index = rows.len() as i64;
                    assert_eq!(eval(&mut db, &mut s, &source), Value::Vector(Column::Longs(vec![index].into())));
                    rows.push((sym, px, qty));
                }
            }
            let expected = Table::new(vec![
                ("sym".into(), Column::Symbols(rows.iter().map(|r| r.0.as_str().into()).collect())),
                ("px".into(), Column::Longs(rows.iter().map(|r| r.1).collect())),
                ("qty".into(), Column::Longs(rows.iter().map(|r| r.2).collect())),
            ]).unwrap();
            assert_eq!(*table(&db, "t"), expected, "seed {seed} step {step}");
            let want: i64 = rows.iter().filter(|r| r.0 == "A").map(|r| r.1 * r.2).sum();
            assert_eq!(eval(&mut db, &mut s, "exec sum px*qty from t where sym=`A"), Value::Long(want));
        }
    }
}

#[test]
fn nested_requests_see_their_own_handle_and_restore_the_outer_one() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let client = RequestContext::remote(7, "alice".into(), None);
    db.with_context(client.clone(), |db| {
        assert_eq!(eval(db, &mut s, "0 \".z.w\""), Value::Int(0));
        assert_eq!(eval(db, &mut s, ".z.w"), Value::Int(7));
        assert_eq!(error(db, &mut s, "0 \"1+`a\""), ErrorKind::Type);
        assert_eq!(eval(db, &mut s, "(.z.w;.z.u)"), Value::List((vec![Value::Int(7), Value::Symbol("alice".into())]).into()));
        // A nested request keeps the remote file-access policy.
        assert_eq!(error(db, &mut s, "0 \"get `:anything\""), ErrorKind::Access);
        assert_eq!(db.context(), client);
    });
    assert_eq!(db.context().origin, Origin::Local);
    assert_eq!(eval(&mut db, &mut s, ".z.w"), Value::Int(0));
}

#[test]
fn apply_checks_rank_and_shares_the_evaluator() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, TRADE);
    let sum = Value::Function(Builtin::Sum);
    let px = eval(&mut db, &mut s, "px:exec px from trade");
    assert_eq!(db.apply(&mut s, &sum, vec![px.clone()]), Ok(Value::Long(60)));
    assert_eq!(db.apply(&mut s, &sum, vec![px.clone(), px]).unwrap_err().kind(), ErrorKind::Rank);
    let source = Value::Vector(Column::Chars(QUERY.bytes().collect()));
    assert_eq!(db.apply(&mut s, &Value::Long(0), vec![source]), Ok(Value::Long(140)));
    assert_eq!(db.apply(&mut s, &Value::Long(3), vec![Value::Long(1)]).unwrap_err().kind(), ErrorKind::Domain);
    assert_eq!(eval(&mut db, &mut s, "sum[1 2 3]"), Value::Long(6));
    assert_eq!(error(&mut db, &mut s, "sum:1"), ErrorKind::Assign);
}

#[test]
fn errors_carry_a_category_position_and_frame() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let parse = db.evaluate(&mut s, "1+(2;3").unwrap_err();
    // q names what it could not read: here the `(` left open.
    assert_eq!((parse.kind(), parse.text(), parse.position()), (ErrorKind::Parse, "(", Some(2)));
    let name = db.evaluate(&mut s, "missing+1").unwrap_err();
    assert_eq!((name.kind(), name.text()), (ErrorKind::Name, "missing"));

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("bad.q");
    fs::write(&script, "a:1\n/ comment\nb:a+`x\n").unwrap();
    let error = db.load_script(&mut s, &script).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Type);
    assert_eq!(error.frame(), Some(format!("{}:3", script.display()).as_str()));
    assert_eq!(eval(&mut db, &mut s, "a"), Value::Long(1));
}

#[test]
fn sessions_scope_the_current_namespace() {
    let mut db = Database::new();
    let (mut first, mut second) = (Session::default(), Session::default());
    eval(&mut db, &mut first, "\\d .stats");
    eval(&mut db, &mut first, "x:5");
    assert_eq!(eval(&mut db, &mut first, "\\d"), Value::Symbol(".stats".into()));
    assert_eq!(eval(&mut db, &mut second, "\\d"), Value::Symbol(".".into()));
    assert_eq!(eval(&mut db, &mut second, ".stats.x"), Value::Long(5));
    assert_eq!(error(&mut db, &mut second, "x"), ErrorKind::Name);
    assert_eq!(db.global(".stats.x"), Some(&Value::Long(5)));
}

#[test]
fn open_database_publishes_every_file_or_none() {
    let dir = tempfile::tempdir().unwrap();
    save_value(&dir.path().join("prices"), &Value::Vector(Column::Longs(vec![4, 5].into()))).unwrap();
    save_value(&dir.path().join("limit"), &Value::Long(9)).unwrap();
    let (mut db, mut s) = (Database::new(), Session::default());
    let catalog = db.open_database(dir.path()).unwrap();
    assert_eq!(catalog.names, ["limit", "prices"]);
    assert_eq!(eval(&mut db, &mut s, "limit+prices"), Value::Vector(Column::Longs(vec![13, 14].into())));
    assert_eq!(db.roots(), [dir.path().to_owned()]);

    fs::write(dir.path().join("broken"), [1, 2, 3]).unwrap();
    save_value(&dir.path().join("prices"), &Value::Long(0)).unwrap();
    let mut fresh = Database::new();
    assert_eq!(fresh.open_database(dir.path()).unwrap_err().kind(), ErrorKind::Os);
    assert_eq!(fresh.global("limit"), None);
    // Remote requests may not open databases.
    let denied = fresh.with_context(RequestContext::remote(4, "u".into(), None), |db| {
        db.evaluate(&mut s, &format!("\\l {}", dir.path().display()))
    });
    assert_eq!(denied.unwrap_err().kind(), ErrorKind::Access);
}

#[test]
fn cli_and_script_give_the_same_typed_result() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("setup.q"), format!("/ trade fixture\n{TRADE}\n")).unwrap();
    let direct = cli(dir.path(), &["-e", &format!("{TRADE};{QUERY}")]);
    let scripted = cli(dir.path(), &["setup.q", "-e", QUERY]);
    for output in [&direct, &scripted] {
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(output.stdout, b"140\n");
    }
    let missing = cli(dir.path(), &["absent.q", "-e", "1"]);
    assert!(!missing.status.success());
}

#[test]
fn single_long_keys_survive_cache_refusal_in_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    for (query, expected) in [
        ("x:til 65536;r:([k:x mod 4]v:x);(r[3]`v;r[4]`v;r[0]`v)", "3 0N 0"),
        ("x:til 65536;x[0]:0N;r:([k:x]v:til 65536);(r[0N]`v;r[65535]`v;r[65536]`v)", "0 65535 0N"),
    ] {
        let out = cli(dir.path(), &["-w", "8", "-e", query]);
        assert!(out.status.success(), "{query}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn exact_keys_return_the_first_hit_without_an_admitted_cache() {
    let dir = tempfile::tempdir().unwrap();
    for (query, expected) in [
        (
            "r:([k:`int$til 65536]v:til 65536);(r[65535i]`v;r[65536i]`v;first (([]k:enlist 65535i) lj r)`v)",
            "65535 0N 65535",
        ),
        (
            "r:([k:65536#`time$0N 2 3 2 1]v:til 65536);(r[00:00:00.002]`v;r[0Nt]`v;r[00:00:00.004]`v)",
            "1 0 0N",
        ),
        (
            "r:([k:65536#``b`c`b`a]v:til 65536);(r[`b]`v;r[`]`v;r[`d]`v)",
            "1 0 0N",
        ),
        (
            r#"g:"G"$"01234567-89ab-cdef-0123-456789abcdef";r:([k:65536#(0Ng;g)]v:til 65536);(r[g]`v;r[0Ng]`v)"#,
            "1 0",
        ),
    ] {
        for limit in ["8", "0"] {
            let out = cli(dir.path(), &["-w", limit, "-e", query]);
            assert!(
                out.status.success(),
                "{query}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
        }
    }
}

#[test]
fn truth_reductions_fit_without_a_widened_copy() {
    let dir = tempfile::tempdir().unwrap();
    for (query, expected) in [("any 1000000#0b", "0b"), ("all 1000000#0Ni", "1b")] {
        let out = cli(dir.path(), &["-w", "8", "-e", query]);
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn raze_shared_chunks_fits_in_a_single_output_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let query = "k:`int$til 65536;v:16#enlist k;r:raze v;(count r;last r)";
    let out = cli(dir.path(), &["-w", "8", "-e", query]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap().trim(),
        "1048576\n65535i"
    );
}

#[test]
fn integer_reductions_borrow_mapped_inputs_under_a_workspace_limit() {
    let dir = tempfile::tempdir().unwrap();
    let input = Value::Vector(Column::Ints(vec![1; 1_500_000].into()));
    save_value(&dir.path().join("v"), &input).unwrap();
    for (expr, expected) in [
        ("sum x", "1500000i"),
        ("prd x", "1i"),
        ("min x", "1i"),
        ("max x", "1i"),
    ] {
        let query = format!("x:get `:v;{expr}");
        let out = cli(dir.path(), &["-w", "8", "-e", &query]);
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn moments_and_real_reductions_fit_a_small_mapped_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("v");
    for (col, verbs) in [
        (
            Column::Longs(vec![1; 1_500_000].into()),
            &["avg", "var", "sdev"][..],
        ),
        (
            Column::Reals(vec![1.0; 1_500_000].into()),
            &["avg", "var", "sum", "min", "max", "prd"][..],
        ),
    ] {
        save_value(&file, &Value::Vector(col)).unwrap();
        for &verb in verbs {
            let query = format!("x:get `:v;`long${verb} x");
            let out = cli(dir.path(), &["-w", "8", "-e", &query]);
            assert!(
                out.status.success(),
                "{query}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let expected = match verb {
                "var" | "sdev" => "0",
                "sum" => "1500000",
                _ => "1",
            };
            assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
        }
    }
}

#[test]
fn paired_reductions_fit_a_small_workspace_with_mapped_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let prices = Value::Vector(Column::Floats((0..1_000_000).map(f64::from).collect()));
    let weights = Value::Vector(Column::Ints(vec![1; 1_000_000].into()));
    save_value(&dir.path().join("p"), &prices).unwrap();
    save_value(&dir.path().join("w"), &weights).unwrap();
    for (expr, expected) in [
        ("w wavg p", "499999.5"),
        ("`long$w wsum p", "499999500000"),
        ("w cov p", "0f"),
        ("w scov p", "0f"),
        ("p cor p", "1f"),
    ] {
        let query = format!("p:get `:p;w:get `:w;{expr}");
        let out = cli(dir.path(), &["-w", "8", "-e", &query]);
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn mapped_indices_and_reverse_need_only_the_gathered_output() {
    let dir = tempfile::tempdir().unwrap();
    let input = Value::Vector(Column::Longs((0..1_000_000).collect()));
    save_value(&dir.path().join("v"), &input).unwrap();
    for (query, expected) in [
        ("x:get `:v;sum x[x]", "499999500000"),
        ("x:get `:v;t:([]a:x);sum (t x)`a", "499999500000"),
        ("x:get `:v;first reverse x", "999999"),
    ] {
        let out = cli(dir.path(), &["-w", "12", "-e", query]);
        assert!(
            out.status.success(),
            "{query}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), expected);
    }
}

#[test]
fn a_small_reshape_of_a_mapped_vector_fits_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let input = Value::Vector(Column::Longs((0..262144).collect()));
    save_value(&dir.path().join("v"), &input).unwrap();
    let out = cli(dir.path(), &["-w", "8", "-e", "last last 2 3#get `:v"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"5\n");
}

#[test]
fn grading_a_mapped_table_needs_no_rank_column() {
    let dir = tempfile::tempdir().unwrap();
    let input = Value::Vector(Column::Longs((0..524288).rev().collect()));
    save_value(&dir.path().join("keys"), &input).unwrap();
    let out = cli(
        dir.path(),
        &["-w", "16", "-e", "last (`k xasc ([]k:get `:keys))`k"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"524287\n");
}

#[test]
#[cfg(unix)]
fn retired_names_fit_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let query = r#"n:0;do[58000;system "x tmpabcdefghijklmnopqrstuvwxy01234",string n;n+:1];n"#;
    let result = cli(dir.path(), &["-w", "8", "-e", query]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, b"58000\n");
}

#[test]
fn revision_occupancy_tracks_distinct_names_without_retiring_their_history() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let initial = db.revision_pressure();
    assert_eq!(db.revision_occupancy().0, initial.0);
    for (expr, added, retired) in [
        (r"\x absent", 1, 1),
        (r"\x absent", 1, 1),
        ("absent:1", 1, 0),
        ("absent:2", 1, 0),
        ("watcher::absent+1", 2, 0),
        ("watcher", 2, 0),
        (r"\x watcher", 2, 1),
        (".ns.a:10", 3, 1),
        (r"\x .ns.a", 3, 2),
    ] {
        eval(&mut db, &mut s, expr);
        let (names, capacity) = db.revision_occupancy();
        let exact = db.revision_pressure();
        assert_eq!(names, initial.0 + added, "{expr}");
        assert_eq!(names, exact.0);
        assert_eq!(exact.2, initial.2 + retired, "{expr}");
        assert!(capacity >= names);
        assert_eq!(db.revision_occupancy(), (names, capacity));
    }
}

#[test]
fn repeated_composite_keys_fit_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let query = "k:131072#0 1 2 3;r:([a:k;b:k]v:k);l:([]a:1 2 1;b:1 3 1);(l lj r)`v";
    let out = cli(dir.path(), &["-w", "8", "-e", query]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "1 0N 1");
}
