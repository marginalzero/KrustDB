//! Section 10: namespaces, function application and iteration.
use krustdb_engine::{Column, Database, ErrorKind, Session, TestHost, Value, set_stack_budget};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> ErrorKind {
    db.evaluate(session, source).expect_err(source).kind()
}

fn error_text(db: &mut Database, session: &mut Session, source: &str) -> String {
    db.evaluate(session, source).expect_err(source).text().to_owned()
}

fn fresh() -> (Database, Session) {
    (Database::with_host(Box::new(TestHost::default())), Session::default())
}

fn check(db: &mut Database, session: &mut Session, cases: &[(&str, &str)]) {
    for (source, expected) in cases {
        assert_eq!(shown(db, session, source), *expected, "{source}");
    }
}

#[test]
fn application_projects_until_every_argument_is_supplied() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "f:{[a;b]a-b}");
    eval(&mut db, &mut s, "g:{[a;b;c]a-b*c}");
    check(&mut db, &mut s, &[
        ("f[10;3]", "7"),
        ("f[;3] 10", "7"),
        ("f[;3][10]", "7"),
        // Two holes filled across separate calls, in order.
        ("g[;2;][10][3]", "4"),
        ("g[;;3][10][2]", "4"),
        ("g[10][2][3]", "4"),
        ("type g[;2;]", "104h"),
        // A collection applied to an index looks it up.
        ("(10 20 30) 1", "20"),
        ("(`a`b!1 2) `b", "2"),
        ("(([]a:1 2;b:3 4) 1)~`a`b!2 4", "1b"),
        // A repeated parameter binds its first argument.
        ("{[a;a] a}[1;2]", "1"),
    ]);
    assert_eq!(error(&mut db, &mut s, "f[1;2;3]"), ErrorKind::Rank);
    assert_eq!(error(&mut db, &mut s, "{x}[1;2]"), ErrorKind::Rank);
    assert_eq!(error_text(&mut db, &mut s, "value \"{[a;b;c;d;e;f;g;h;i] i}\""), "params");
}

#[test]
fn lambdas_reach_themselves_and_recurse_deeply() {
    // The CLI evaluates on a thread with a large stack; tests do the same.
    let worker = std::thread::Builder::new().stack_size(256 << 20).spawn(|| {
        set_stack_budget(128 << 20);
        let (mut db, mut s) = fresh();
        check(&mut db, &mut s, &[
            ("{$[x<2;x;x*.z.s x-1]}[5]", "120"),
            ("{$[x<2;x;.z.s[x-1]+.z.s[x-2]]}[10]", "55"),
            ("{.z.s}[]~{.z.s}[]", "1b"),
            ("f:{$[x=0;0;1+f x-1]}; f 1000", "1000"),
            // Unbounded recursion stops with 'stack, which a trap catches.
            ("@[{.z.s x-1};0;{x}]", "\"stack\""),
        ]);
        assert_eq!(error(&mut db, &mut s, ".z.s"), ErrorKind::Nyi);
    }).unwrap();
    worker.join().unwrap();
}

#[test]
fn iterators_keep_rank_shape_and_termination() {
    let (mut db, mut s) = fresh();
    check(&mut db, &mut s, &[
        ("+/[1 2 3]", "6"),
        ("t:+/[1 2 3]; type t", "-7h"),
        ("+\\[1 2 3]", "1 3 6"),
        ("t:+\\[1 2 3]; type t", "7h"),
        // A seed is folded in first.
        ("10+/1 2 3", "16"),
        ("10+\\1 2 3", "11 13 16"),
        // Folding an atom gives the atom; a dictionary keeps its keys.
        ("(+\\)5", "5"),
        ("(+/)`a`b!1 2", "3"),
        ("(+\\)`a`b!1 2", "a| 1\nb| 3"),
        // Counted, predicate-controlled and converging iteration all stop.
        ("3 {x*2}/1", "8"),
        ("3 {x*2}\\1", "1 2 4 8"),
        ("{x<100} {x*2}/1", "128"),
        ("{x div 2}\\[100]", "100 50 25 12 6 3 1 0"),
        ("0 {x*2}/5", "5"),
        // Three-argument folds take their lists in step; atoms repeat.
        ("{x+y*z}/[0;1 2;3 4]", "11"),
        ("{x+y*z}\\[0;1 2;3 4]", "3 11"),
        ("{x+y*z}/[0;1 2;3]", "9"),
        // Each, each-left, each-right, each-prior and each-parallel.
        ("{x+y}'[1 2;10 20]", "11 22"),
        ("(1 2,\\:3 4)~(1 3 4;2 3 4)", "1b"),
        ("(1 2,/:3 4)~(1 2 3;1 2 4)", "1b"),
        ("-':[1 4 9 16]", "1 3 5 7"),
        ("{x+y}':[1 2 3]", "0N 3 5"),
        ("max':[1 3 2]", "1 3 2"),
        ("{x*2} peach 1 2 3", "2 4 6"),
        ("(sum each) (1 2;3 4)", "3 7"),
        ("(+/) each (1 2;3 4)", "3 7"),
        // The case iterator picks each item from the argument it names.
        ("0 1 0'[1 2 3;10 20 30]", "1 20 3"),
        ("0 1 0'[`a`b`c;`x`y`z]", "`a`y`c"),
        /*
         * Too few arguments for the function's rank project the derived
         * function instead of running it.
         */
        ("{x+y}'[1 2]", "{x+y}'[1 2]"),
        ("{x+y+z}/[1 2 3]", "{x+y+z}/[1 2 3]"),
        ("{x+y}/:[1 2]", "{x+y}/:[1 2]"),
        ("{x+y}'[1 2][10 20]", "11 22"),
        /*
         * Typed empties.
         * An empty general list shows nothing on the console, as in q.
         */
        ("{x+1}'[`long$()]", ""),
        ("-':[`long$()]", "`long$()"),
        ("+/[`long$()]", "0"),
    ]);
    for (source, kind) in [
        ("{x+y}'[1 2;1 2 3]", ErrorKind::Length),
        ("{x+y*z}/[0;1 2;3 4 5]", ErrorKind::Length),
        ("0 2'[1 2;10 20]", ErrorKind::Length),
        ("0 1'[1;10]", ErrorKind::Type),
        ("{x+y} peach (1 2;3 4)", ErrorKind::Length),
    ] {
        assert_eq!(error(&mut db, &mut s, source), kind, "{source}");
    }
}

#[test]
fn views_recompute_through_two_levels_without_changing_retained_results() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "b::a+1");
    eval(&mut db, &mut s, "c::b*10");
    eval(&mut db, &mut s, "a:1");
    assert_eq!(eval(&mut db, &mut s, "c"), Value::Long(20));
    eval(&mut db, &mut s, "kept:c");
    eval(&mut db, &mut s, "a:2");
    assert_eq!(eval(&mut db, &mut s, "c"), Value::Long(30));
    // Replacing a binding does not reach a result already taken.
    assert_eq!(eval(&mut db, &mut s, "kept"), Value::Long(20));
    check(&mut db, &mut s, &[(".z.b`a", ",`b"), (".z.b`b", ",`c"), ("`b in views[]", "1b")]);
    // At the top level a definition takes the rest of the line.
    assert_eq!(eval(&mut db, &mut s, "v::w+1; w:5; 0"), Value::Unit);
    assert_eq!(error_text(&mut db, &mut s, "v"), "w");
    // Inside a lambda `::` assigns: the global, or a local of that name.
    check(&mut db, &mut s, &[("f:{g::7}; f[]; g", "7"), ("{a:1; a::5; a}[]", "5")]);
}

#[test]
fn named_amends_apply_in_order_and_fail_atomically() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "a:0 0 0");
    // Repeated indices apply in the order given.
    eval(&mut db, &mut s, "@[`a;0 0 1;+;1 2 3]");
    assert_eq!(shown(&mut db, &mut s, "a"), "3 3 0");
    eval(&mut db, &mut s, "a[0 0]:7 8");
    assert_eq!(shown(&mut db, &mut s, "a"), "8 3 0");
    // A bad selector anywhere leaves the binding as it was.
    assert!(db.evaluate(&mut s, "@[`a;0 1 `x;:;9]").is_err());
    assert!(db.evaluate(&mut s, "a[0 1 2 `x]:9").is_err());
    assert!(db.evaluate(&mut s, ".[`a;(0;1);:;9]").is_err());
    assert_eq!(shown(&mut db, &mut s, "a"), "8 3 0");
    // A trapped failure leaves the outer request's state alone.
    check(&mut db, &mut s, &[
        ("x:1; r:@[{'`boom};::;{x}]; (x;r)~(1;\"boom\")", "1b"),
        ("@[{@[`a;10;:;0]};::;{`caught}]; a", "8 3 0"),
    ]);
}

#[test]
fn namespaces_read_as_dictionaries_in_definition_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "\\d .nsa");
    eval(&mut db, &mut s, "x1:42");
    eval(&mut db, &mut s, "\\d .");
    eval(&mut db, &mut s, ".nsc.d.e:1");
    eval(&mut db, &mut s, ".nsc.b:2");
    check(&mut db, &mut s, &[
        ("key `.nsa", "``x1"),
        ("(value `.nsa)~``x1!(::;42)", "1b"),
        ("key `.nsc", "``d`b"),
        (".nsc.d~``e!(::;1)", "1b"),
        ("type .nsc", "99h"),
        ("key `.", "`symbol$()"),
        ("key `", "`q`Q`h`j`o`nsa`nsc"),
        ("@[`.;`gx;:;5]; gx", "5"),
        (".[`.;enlist`gy;:;6]; gy", "6"),
        ("key `.", "`gx`gy"),
        ("(get `.)~`gx`gy!5 6", "1b"),
    ]);
    // A name at one level cannot also be a namespace.
    eval(&mut db, &mut s, ".a.b:1");
    assert_eq!(error_text(&mut db, &mut s, ".a.b.c:2"), ".a.b.c");
    // An undotted name belongs to the lambda's namespace, never the root.
    eval(&mut db, &mut s, "\\d .ns2");
    eval(&mut db, &mut s, "g:{gv}");
    eval(&mut db, &mut s, "\\d .");
    eval(&mut db, &mut s, "gv:7");
    assert_eq!(error_text(&mut db, &mut s, ".ns2.g[]"), "gv");
    eval(&mut db, &mut s, ".ns2.gv:8");
    assert_eq!(eval(&mut db, &mut s, ".ns2.g[]"), Value::Long(8));
}

#[test]
fn reserved_words_and_the_q_namespace() {
    let (mut db, mut s) = fresh();
    for word in ["if", "do", "while", "sum", "each"] {
        assert_eq!(error(&mut db, &mut s, &format!("{word}:1")), ErrorKind::Assign, "{word}");
    }
    assert_eq!(error_text(&mut db, &mut s, "select:1"), "from");
    // `.q` takes new names, but they do not become keywords.
    assert_eq!(error_text(&mut db, &mut s, ".q.foo:{x+1}; foo 1"), "foo");
    assert_eq!(eval(&mut db, &mut s, ".q.foo 1"), Value::Long(2));
}

#[test]
fn value_set_callback_sees_root_assignments_once() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "seen:()");
    // The handler's own assignment to `seen` does not call it again.
    eval(&mut db, &mut s, ".z.vs:{seen,:enlist(x;y)}");
    eval(&mut db, &mut s, "a:1 2 3");
    eval(&mut db, &mut s, "a[1]:20");
    eval(&mut db, &mut s, ".ns.b:1");
    eval(&mut db, &mut s, "{c:1; d::2}[]");
    assert_eq!(shown(&mut db, &mut s, "seen~((`a;());(`a;1);(`d;()))"), "1b");
    assert_eq!(shown(&mut db, &mut s, "a"), "1 20 3");
}

#[test]
fn nested_traps_preserve_the_innermost_source_and_handler_recovery() {
    let mut db = krustdb_engine::Database::new();
    let mut session = db.console_session();
    let result = db.evaluate(&mut session, "r:.Q.trp[{{x+1}x};`a;{y}];(count r;last 3#first r)").unwrap();
    assert_eq!(result.to_string(), "2 2");
    assert_eq!(db.evaluate(&mut session, ".Q.trp[{x+1};42;{x}]").unwrap(), krustdb_engine::Value::Long(43));
}

#[test]
fn nested_filtered_assignment_returns_the_transformed_subject_to_its_caller() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "r:(a:{2*x};b):1 3;r"), "2 3");
    assert_eq!(shown(&mut db, &mut s, "r:([a:c:{2*x}]):`a`b!3 5;r"), "a| 6\nb| 5");
    assert_eq!(shown(&mut db, &mut s, "(a;c)"), "2 6");
}

#[test]
fn debugger_edits_are_atomic_and_retired_frames_are_rejected() {
    use std::sync::{Arc, Mutex};
    let (mut db, mut s) = fresh();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let observations = Arc::clone(&seen);
    db.set_debugger(move |frame| {
        if frame.source() == "{a:x;a+1}" && frame.locals().contains_key("a") {
            assert!(frame.offset() >= "{a:x;".len());
            assert!(frame.edit(&[("a", Value::Long(9)), ("missing", Value::Long(3))]).is_err());
            assert_eq!(frame.locals()["a"], Value::Long(2));
            frame.edit(&[("a", Value::Long(41))]).unwrap();
        }
        observations.lock().unwrap().push(frame.id());
    });
    assert_eq!(eval(&mut db, &mut s, "{a:x;a+1} 2"), Value::Long(42));
    assert_eq!(eval(&mut db, &mut s, "{x+1} 2"), Value::Long(3));
    let ids = seen.lock().unwrap();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    for &id in ids.iter() {
        assert_eq!(db.debug_local(id, "x").unwrap_err().kind(), ErrorKind::Index);
    }
    db.clear_debugger();
}

#[test]
fn secondary_callbacks_cannot_publish_globals_and_unwind_after_errors() {
    use krustdb_engine::{Database, Session, Value};
    let (mut db, mut s) = (Database::new(), Session::default());
    db.configure_workers(2).unwrap();
    db.evaluate(&mut s, "g:42;t:([]a:enlist 0)").unwrap();
    for expr in ["{g::x} peach 1 2", "{`g set x} peach 1 2",
        "{`t insert enlist x} peach 1 2", "{system \"x g\"} peach 1 2",
        "{{g::x} peach 3 4} peach 1 2"] {
        assert_eq!(db.evaluate(&mut s,expr).unwrap_err().text(), "noupdate", "{expr}");
        assert_eq!(db.evaluate(&mut s, "g+count t").unwrap(), Value::Long(43));
    }
    assert_eq!(db.evaluate(&mut s,"{a:x+g;a} peach 1 2").unwrap().to_string(), "43 44");
    db.evaluate(&mut s, "g:100").unwrap();
    db.configure_workers(0).unwrap();
    db.evaluate(&mut s,"{g::x} peach 1 2").unwrap();
    assert_eq!(db.evaluate(&mut s,"g").unwrap(), Value::Long(2));
}

#[test]
fn secondary_workers_capture_each_invocations_namespace_and_observe_rebinding() {
    let (mut db, mut s) = (Database::new(), Session::default());
    db.configure_workers(3).unwrap();
    db.evaluate(&mut s, "g:500;system\"d .worker\"").unwrap();
    db.evaluate(&mut s, "g:10;inc:{x+1};job:{inc[x]+g}").unwrap();
    db.evaluate(&mut s, "system\"d .\"").unwrap();
    db.evaluate(&mut s, "v::.worker.g*10").unwrap();
    for (q, result) in [
        (".worker.job peach 1 4 2", "12 15 13"),
        (".worker.g:20;.worker.inc:{x*2};.worker.job peach 1 4 2", "22 28 24"),
        ("{v+x} peach 1 2", "201 202"),
    ] {
        assert_eq!(db.evaluate(&mut s, q).unwrap().to_string(), result, "{q}");
    }
    assert!(db.evaluate(&mut s, "{y:g;g:x;y} peach 1 2").is_err());
}

#[test]
fn each_index_checks_shape_and_indexes_nested_rows() {
    let (mut db,mut s) = fresh();
    assert_eq!(error(&mut db,&mut s,"1 2 3@'0"),ErrorKind::Type);
    assert_eq!(error(&mut db,&mut s,"1 2 3@'0 1"),ErrorKind::Length);
    assert_eq!(shown(&mut db,&mut s,"(1 2;3 4)@'0 1"),"1 4");
}

#[test]
fn composition_projections_fill_elided_functions_after_wire_round_trip() {
    let (mut db, mut s) = fresh();
    eval(&mut db,&mut s,"compose:-9!-8!('[;])");
    assert_eq!(shown(&mut db,&mut s,"type compose"),"104h");
    assert_eq!(eval(&mut db,&mut s,"compose[neg;abs] -4"),Value::Long(-4));
    assert_eq!(eval(&mut db,&mut s,"('[neg;])[abs] -3"),Value::Long(-3));
}

#[test]
fn console_prints_composed_verbs_in_application_order() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (source, expected) in [(".Q.s ('[neg;abs])", "-abs\n"), (".Q.s ('[abs;sqrt])", "abs sqrt\n")] {
        assert_eq!(eval(&mut db, &mut s, source), Value::Vector(Column::Chars(expected.as_bytes().to_vec().into())));
    }
}

#[test]
fn count_distinguishes_unsupported_dyadic_application_from_rank_errors() {
    let (mut db, mut s) = (Database::new(), Session::default());
    assert_eq!(eval(&mut db, &mut s, "count[1 2 3]"), Value::Long(3));
    for (source, kind) in [("count[1 2 3;4]", ErrorKind::Nyi),
        ("count[1;2;3]", ErrorKind::Rank), ("sum[1;2]", ErrorKind::Rank)] {
        assert_eq!(db.evaluate(&mut s, source).unwrap_err().kind(), kind);
    }
}

#[test]
fn dynamic_q_assignment_respects_the_reserved_window_helper() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, r#"system"d .nsv";value "f:{value \"ww:7\"}";system"d ." "#);
    assert_eq!(db.evaluate(&mut s, ".nsv.f[]").unwrap_err().kind(), ErrorKind::Assign);
    assert!(db.evaluate(&mut s, ".nsv.ww").is_err());
    assert_eq!(eval(&mut db, &mut s, "k)ww:42;ww"), Value::Long(42));
}

#[test]
fn single_letter_language_handlers_receive_source_without_q_parsing() {
    let (mut db, mut s) = (Database::new(), Session::default());
    assert_eq!(db.evaluate(&mut s, r#""a" "b""#).unwrap_err().text(), ".a.e");
    eval(&mut db, &mut s, ".H.e:{x}");
    assert_eq!(eval(&mut db, &mut s, "H)not q syntax ["), eval(&mut db, &mut s, r#""not q syntax [""#));
    assert_eq!(eval(&mut db, &mut s, r#""H" "abc""#), eval(&mut db, &mut s, r#""abc""#));
    assert_eq!(eval(&mut db, &mut s, r#""q" "6*7""#), Value::Long(42));
    assert_eq!(eval(&mut db, &mut s, "q)6*7"), Value::Long(42));
}

#[test]
fn language_dispatch_rejects_nonfunctions_before_applying_them() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, r#".H.e:"H""#);
    assert_eq!(db.evaluate(&mut s, "H)abc").unwrap_err().text(), "type");
    eval(&mut db, &mut s, r#".H.e:"G";.G.e:"H""#);
    assert_eq!(db.evaluate(&mut s, r#""H" "abc""#).unwrap_err().text(), "type");
    eval(&mut db, &mut s, ".H.e:count");
    assert_eq!(eval(&mut db, &mut s, "H)abc"), Value::Long(3));
}

#[test]
fn public_profiler_function_round_trips_as_q_composed_primitives() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let function = eval(&mut db, &mut s, ".Q.prf0");
    let mut bytes = Vec::new();
    krustdb_engine::codec::encode(&function, &mut bytes).unwrap();
    let expected = "690200000065016902000000680200000066100b00060000006e616d650066696c65006c696e6500636f6c007465787400706f73006902000000650368020000006610f9dbffffffffffffff";
    assert_eq!(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>(), expected);
    assert_eq!(eval(&mut db, &mut s, "cols .Q.prf0 .z.i"), eval(&mut db, &mut s, "`name`file`line`col`text`pos"));
}

#[test]
fn scalar_peach_preserves_captures_and_nulls_across_the_inline_cutoff() {
    let (mut db, mut s) = fresh();
    for workers in [1, 4] {
        db.configure_workers(workers).unwrap();
        for n in [2, 1024, 1025] {
            eval(&mut db, &mut s, &format!("v:{n}#1 0N 0W -0W 4;g:2"));
            let expected = eval(&mut db, &mut s, "g+v");
            let result = eval(&mut db, &mut s, "{x+g} peach v");
            assert!(result.identical(&expected));
            assert_eq!(error_text(&mut db, &mut s, "{g::x} peach v"), "noupdate");
            assert_eq!(eval(&mut db, &mut s, "g"), Value::Long(2));
        }
    }
}

#[test]
fn wide_pattern_capture_uses_first_occurrence() {
    use krustdb_engine::{Database, Session, Value};
    let names = (0..32).map(|i| format!("`k{}", i % 16)).collect::<String>();
    let slots = (0..8).map(|i| format!("k{i}:v{i}")).collect::<Vec<_>>().join(";");
    let q = format!("([{slots}]):{names}!til 32;v0+v7");
    assert_eq!(Database::new().evaluate(&mut Session::default(), &q).unwrap(), Value::Long(7));
}

#[test]
fn worker_stack_does_not_leak_early_returns_or_local_values() {
    let mut db = Database::new();
    let mut session = Session::default();
    for workers in [1, 4] {
        db.configure_workers(workers).unwrap();
        for n in [1024, 1025, 8193] {
            for body in ["a:x+1;if[x<513;:a];a*2", "do[2;if[x<500;:x]];x+2", "{x+1}[x]*x"] {
                let expr = format!("v:til {n};f:{{{body}}};(f peach v)~f each v");
                assert_eq!(db.evaluate(&mut session, &expr).unwrap(), Value::Bool(true), "{expr}");
            }
        }
        let failure = "{if[x=4095;'`late];x+1} peach til 4096";
        assert_eq!(db.evaluate(&mut session, failure).unwrap_err().text(), "late");
        assert_eq!(db.evaluate(&mut session, "sum {x+1} peach 1 2").unwrap(), Value::Long(5));
    }
}

#[test]
fn unary_long_maps_observe_ordered_operands_and_preserve_each_fallbacks() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "v:0N -0W 0W -1 0 1 9223372036854775806 4611686018427387904",
    );
    for (body, vector) in [
        ("x+1", "v+1"),
        ("x-1", "v-1"),
        ("7-x", "7-v"),
        ("x-x", "v-v"),
        ("x*x", "v*v"),
        ("x*0N", "v*0N"),
        ("0W+x", "0W+v"),
        ("x%1", "v%1"),
        ("x+1.0", "v+1.0"),
        ("(x+1)*0", "(v+1)*0"),
    ] {
        let expected = eval(&mut db, &mut s, vector);
        for workers in [0, 1, 4] {
            db.configure_workers(workers).unwrap();
            for verb in ["each", "peach"] {
                let source = format!("{{{body}}} {verb} v");
                assert!(
                    eval(&mut db, &mut s, &source).identical(&expected),
                    "{source}"
                );
            }
        }
    }
    assert_eq!(
        eval(&mut db, &mut s, "type {x+1} each 0#v"),
        Value::Short(0)
    );
    assert_eq!(shown(&mut db, &mut s, "attr {x+1} each `s#1 2 3"), "`");
    assert_eq!(
        shown(&mut db, &mut s, "cnt:0;{cnt+:1;x+1} each 1 2 3;cnt"),
        "3"
    );
}

#[test]
fn long_worker_results_keep_type_and_ordinal_with_captures_and_promotions() {
    let (mut db, mut s) = fresh();
    for workers in [1, 4] {
        db.configure_workers(workers).unwrap();
        for n in [0, 1, 2, 1023, 1024, 1025, 4097] {
            eval(&mut db, &mut s, &format!("v:{n}#1 0N 0W -0W 4611686018427387904;w:v;g:2"));
            for body in ["x", "0-x", "x*g+x", "x+1.0", "x%2", "x=1", "$[x=0W;1.0;x]"] {
                let f = format!("{{{body}}}");
                let result = eval(&mut db, &mut s, &format!("{f} peach v"));
                let ordered = eval(&mut db, &mut s, &format!("{f} each v"));
                assert!(result.identical(&ordered), "{f} on {n} rows with {workers} workers");
            }
            assert_eq!(eval(&mut db, &mut s, "v~w"), Value::Bool(true));
        }
        eval(&mut db, &mut s, "g:1.5");
        assert!(eval(&mut db, &mut s, "{x+g} peach v").identical(&eval(&mut db, &mut s, "{x+g} each v")));
        let mixed = "v:til 1025;f:{$[x=1024;`a;x]};(f peach v)~f each v";
        assert_eq!(eval(&mut db, &mut s, mixed), Value::Bool(true));
    }
}
