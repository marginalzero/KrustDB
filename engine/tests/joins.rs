//! Relational and temporal joins (`lj`, `ljf`, `ij`, `ijf`, `pj`, `uj`, `ej`,
//! `aj`, `aj0`, `asof`, `wj`, `wj1`) and table `,` / keyed upsert.
//!
//! Includes trade and quote fixtures, edge-case coverage (nulls, composite keys,
//! nested columns, enums, keyed left tables, error paths), and seeded
//! nested-loop reference model checks over randomly generated tables.
use krustdb_engine::{
    Column, Database, ErrorKind, FilePolicy, LogSync, Session, TestHost, Value,
    fs::{Fault, FileSystem},
};
use std::path::Path;

fn fresh() -> (Database, Session) {
    (Database::with_host(Box::new(TestHost::default())), Session::default())
}

fn eval(db: &mut Database, s: &mut Session, src: &str) -> Value {
    db.evaluate(s, src).unwrap_or_else(|e| panic!("{src}: '{e}"))
}

fn same(db: &mut Database, s: &mut Session, lhs: &str, rhs: &str) {
    let l = eval(db, s, lhs);
    let r = eval(db, s, rhs);
    assert!(l.identical(&r), "{lhs}\n  got : {l:?}\n  want: {r:?} (from {rhs})");
}

fn err_text(db: &mut Database, s: &mut Session, src: &str) -> String {
    db.evaluate(s, src).unwrap_err().text().to_owned()
}

fn err_kind(db: &mut Database, s: &mut Session, src: &str) -> ErrorKind {
    db.evaluate(s, src).unwrap_err().kind()
}

/// Deterministic splitmix64 PRNG for seeded model tests.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn usize(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }
}

fn sym_lit(i: usize) -> &'static str {
    match i {
        0 => "`a",
        1 => "`b",
        2 => "`c",
        3 => "`d",
        _ => "`",
    }
}

fn long_lit(v: i64) -> String {
    if v == i64::MIN { "0N".into() } else { v.to_string() }
}

fn syms_vec_q(xs: &[usize]) -> String {
    if xs.is_empty() {
        "`symbol$()".into()
    } else if xs.len() == 1 {
        format!("enlist {}", sym_lit(xs[0]))
    } else {
        xs.iter().map(|&i| sym_lit(i)).collect::<Vec<_>>().join("")
    }
}

fn longs_vec_q(xs: &[i64]) -> String {
    if xs.is_empty() {
        "`long$()".into()
    } else if xs.len() == 1 {
        format!("enlist {}", long_lit(xs[0]))
    } else {
        xs.iter().map(|&v| long_lit(v)).collect::<Vec<_>>().join(" ")
    }
}

#[test]
fn left_and_asof_joins_preserve_order_and_choose_the_last_eligible_quote() {
    let (mut db, mut s) = fresh();
    // The missing C gets a typed null and the second A repeats its match.
    eval(&mut db, &mut s, "l:([]sym:`A`B`C`A)");
    eval(&mut db, &mut s, "r:([sym:`A`B]v:10 20)");
    same(&mut db, &mut s, "l lj r", "([]sym:`A`B`C`A;v:10 20 0N 10)");

    // Missing key, repeated left keys, composite right key, and matching row with null payload.
    eval(&mut db, &mut s, "t1:([]k1:`a`b`a`c;k2:1 2 1 3;v:100 200 300 400)");
    eval(&mut db, &mut s, "kt:([k1:`a`b;k2:1 2]v:0N 20;w:10 0N)");
    // kdb+ 4.1: `lj` overwrites with matched right nulls; `ljf` preserves left on right nulls.
    same(&mut db, &mut s, "t1 lj kt", "([]k1:`a`b`a`c;k2:1 2 1 3;v:0N 20 0N 400;w:10 0N 10 0N)");
    same(&mut db, &mut s, "t1 ljf kt", "([]k1:`a`b`a`c;k2:1 2 1 3;v:100 20 300 400;w:10 0N 10 0N)");

    // Cover trades before the first quote, on a quote, between quotes and at a tie.
    eval(&mut db, &mut s, "tr:([]sym:`A`A`A`A`B;time:09:00 10:00 10:30 11:00 10:00;sz:1 2 3 4 5)");
    eval(&mut db, &mut s, "q:([]sym:`A`A`A`A`B;time:10:00 11:00 11:00 12:00 09:30;px:100 110 111 120 50)");
    same(
        &mut db,
        &mut s,
        "aj[`sym`time;tr;q]",
        "([]sym:`A`A`A`A`B;time:09:00 10:00 10:30 11:00 10:00;sz:1 2 3 4 5;px:0N 100 100 111 50)",
    );
    same(
        &mut db,
        &mut s,
        "aj0[`sym`time;tr;q]",
        "([]sym:`A`A`A`A`B;time:0Nu,10:00 10:00 11:00 09:30;sz:1 2 3 4 5;px:0N 100 100 111 50)",
    );
}

#[test]
fn left_inner_plus_union_and_equi_joins_edge_cases() {
    let (mut db, mut s) = fresh();

    // Keyed left side stays keyed in lj/ljf/ij/ijf/pj/aj/aj0.
    eval(&mut db, &mut s, "kl:([id:1 2 3]k:`a`b`c;v:10 20 30)");
    eval(&mut db, &mut s, "kr:([k:`a`b]v:100 0N;w:(1 2;enlist 3))");
    same(&mut db, &mut s, "kl lj kr", "([id:1 2 3]k:`a`b`c;v:100 0N 30;w:(1 2;enlist 3;`long$()))");
    same(&mut db, &mut s, "kl ljf kr", "([id:1 2 3]k:`a`b`c;v:100 20 30;w:(1 2;enlist 3;`long$()))");
    same(&mut db, &mut s, "kl ij kr", "([id:1 2]k:`a`b;v:100 0N;w:(1 2;enlist 3))");
    same(&mut db, &mut s, "kl ijf kr", "([id:1 2]k:`a`b;v:100 20;w:(1 2;enlist 3))");

    // Nested string column null-fills with empty string on unmatched rows.
    eval(&mut db, &mut s, "s1:([]k:`a`b); s2:([k:enlist`a]txt:enlist \"hi\")");
    same(&mut db, &mut s, "s1 lj s2", "([]k:`a`b;txt:(\"hi\";\"\"))");

    // Errors: non-keyed right is 'type, missing key col reports its name.
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2) lj ([]a:1 2;b:3 4)"), ErrorKind::Type);
    assert_eq!(err_text(&mut db, &mut s, "([]a:1 2) lj ([j:1 2]b:3 4)"), "j");
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2) ij ([]a:1 2;b:3 4)"), ErrorKind::Type);
    assert_eq!(err_text(&mut db, &mut s, "([]a:1 2) ij ([j:1 2]b:3 4)"), "j");

    // Plus join (`pj`): adds numeric cols, treats right nulls/misses as 0, preserves left nulls.
    eval(&mut db, &mut s, "p1:([]a:1 2 3 4;b:`x`y`z`w;c:10 20 30 0N)");
    eval(&mut db, &mut s, "p2:([a:1 3 4;b:`x`z`w]c:1 0N 5;d:100 200 0N)");
    same(&mut db, &mut s, "p1 pj p2", "([]a:1 2 3 4;b:`x`y`z`w;c:11 20 30 0N;d:100 0 200 0)");
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2;s:`x`y) pj ([a:1 2]s:`m`n)"), ErrorKind::Type);

    // Union join (`uj`): simple + simple, differing column types become general list.
    eval(&mut db, &mut s, "u1:([]a:1 2;b:`x`y)");
    eval(&mut db, &mut s, "u2:([]b:`z`w;c:10.0 20.0)");
    same(&mut db, &mut s, "u1 uj u2", "([]a:1 2 0N 0N;b:`x`y`z`w;c:0n 0n 10.0 20.0)");
    same(&mut db, &mut s, "([]a:1 2) uj ([]a:`x`y)", "([]a:(1;2;`x;`y))");

    /*
     * Union join (`uj`): keyed + keyed merges by key, overwrites matched (including nulls),
     * deduplicates new keys in right, and rejects keyed + simple.
     */
    eval(&mut db, &mut s, "uk1:([k:`a`b]v:1 2;w:10 20)");
    eval(&mut db, &mut s, "uk2:([k:`b`c`c]v:0N 3 30;z:100 200 300)");
    same(&mut db, &mut s, "uk1 uj uk2", "([k:`a`b`c]v:1 0N 30;w:10 20 0N;z:0N 100 300)");
    same(&mut db, &mut s, "uk1 ujf uk2", "([k:`a`b`c]v:1 2 30;w:10 20 0N;z:0N 100 300)");
    same(&mut db, &mut s, "([k:`x`y]v:1 2)^([k:`y`z]w:5 6)", "([k:`x`y`z]v:1 2 0N;w:0N 5 6)");
    assert_eq!(err_kind(&mut db, &mut s, "u1 uj uk1"), ErrorKind::Type);
    assert_eq!(err_kind(&mut db, &mut s, "uk1 uj u1"), ErrorKind::Type);

    // Equijoin (`ej`): Cartesian product in t1's order, composite keys, shared col overwrite.
    eval(&mut db, &mut s, "e1:([]k:`a`b`a;x:1 2 3;shared:10 20 30)");
    eval(&mut db, &mut s, "e2:([]k:`a`a`c;y:100 200 300;shared:91 92 93)");
    same(
        &mut db,
        &mut s,
        "ej[`k;e1;e2]",
        "([]k:`a`a`a`a;x:1 1 3 3;shared:91 92 91 92;y:100 200 100 200)",
    );
    assert_eq!(err_text(&mut db, &mut s, "ej[`missing;e1;e2]"), "missing");

    // `,` on simple tables and keyed tables.
    same(&mut db, &mut s, "([]a:1 2;b:(\"xx\";\"yy\")),([]a:enlist 3;b:enlist \"zz\")", "([]a:1 2 3;b:(\"xx\";\"yy\";\"zz\"))");
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2;b:(\"x\";\"yy\")),([]a:enlist 3;b:enlist \"z\")"), ErrorKind::Type);
    same(&mut db, &mut s, "([k:`a`b]v:1 2),([k:`b`c]v:20 30)", "([k:`a`b`c]v:1 20 30)");
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2),([]a:`x`y)"), ErrorKind::Type);
}

#[test]
fn asof_probe_and_window_joins_cover_all_forms() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "q:([]sym:`a`a`a`b;time:10 20 30 15;bid:1.0 2.0 3.0 9.0;ask:1.5 2.5 3.5 9.5)");

    // `asof` with a single dictionary probe returns a dictionary.
    same(&mut db, &mut s, "q asof `sym`time!(`a;25)", "`bid`ask!2.0 2.5");
    same(&mut db, &mut s, "q asof `sym`time!(`a;5)", "`bid`ask!0n 0n");
    // `asof` with a table of probes returns a table of non-join columns.
    same(&mut db, &mut s, "q asof ([]sym:`a`a`b;time:5 20 20)", "([]bid:0n 2.0 9.0;ask:0n 2.5 9.5)");

    // `aj` with a single time column (no equality columns).
    eval(&mut db, &mut s, "t1:([]time:5 10 25); t2:([]time:10 20;v:100 200)");
    same(&mut db, &mut s, "aj[`time;t1;t2]", "([]time:`s#5 10 25;v:0N 100 200)");
    // `ajf` preserves left column values when right matched value is null.
    eval(&mut db, &mut s, "tl:([]sym:`a`a;time:10 20;px:1 2f); qr:([]sym:`a`a;time:5 20;px:9 0n)");
    same(&mut db, &mut s, "aj[`sym`time;tl;qr]", "([]sym:`a`a;time:10 20;px:9 0n)");
    same(&mut db, &mut s, "ajf[`sym`time;tl;qr]", "([]sym:`a`a;time:10 20;px:9 2f)");

    // `wj` vs `wj1`: prevailing quote vs strict window `[start, end]`.
    eval(&mut db, &mut s, "tr:([]sym:`a`a`b;time:10 25 20)");
    eval(&mut db, &mut s, "qt:([]sym:`a`a`a`a`b;time:5 10 15 30 10;bid:10 20 30 40 50;ask:11 21 31 41 51;sz:1 2 3 4 5)");
    eval(&mut db, &mut s, "w:-2 5+\\:tr`time");
    /*
     * Row 0: sym=`a, window [8, 15]. Prevailing <=8 is time=5 (bid 10), plus 10 (20), 15 (30).
     *        wj1 has only 10 (20), 15 (30).
     * Row 1: sym=`a, window [23, 30]. Prevailing <=23 is time=15 (bid 30), plus 30 (40).
     *        wj1 has only 30 (40).
     * Row 2: sym=`b, window [18, 25]. Prevailing <=18 is time=10 (bid 50).
     *        wj1 has empty window -> min 0W, max -0W, :: `long$().
     */
    same(
        &mut db,
        &mut s,
        "wj[w;`sym`time;tr;(qt;(max;`bid);(min;`ask))]",
        "([]sym:`a`a`b;time:10 25 20;bid:30 40 50;ask:11 31 51)",
    );
    same(
        &mut db,
        &mut s,
        "wj1[w;`sym`time;tr;(qt;(max;`bid);(min;`ask))]",
        "([]sym:`a`a`b;time:10 25 20;bid:30 40 -0W;ask:21 41 0W)",
    );
    // Identity `::` captures raw lists per window, and multi-column aggregate `wavg` works.
    same(
        &mut db,
        &mut s,
        "wj[w;`sym`time;tr;(qt;(::;`bid))]",
        "([]sym:`a`a`b;time:10 25 20;bid:(10 20 30;30 40;enlist 50))",
    );
    same(
        &mut db,
        &mut s,
        "wj1[w;`sym`time;tr;(qt;(::;`bid))]",
        "([]sym:`a`a`b;time:10 25 20;bid:(20 30;enlist 40;`long$()))",
    );
    same(
        &mut db,
        &mut s,
        "wj1[w;`sym`time;tr;(qt;(wavg;`sz;`bid))]",
        "([]sym:`a`a`b;time:10 25 20;sz:(26.0;40.0;0n))",
    );
    // Multiple aggregates over the same column append both columns (allowing repeated column names).
    same(
        &mut db,
        &mut s,
        "cols wj[w;`sym`time;tr;(qt;(max;`bid);(count;`bid))]",
        "`sym`time`bid`bid",
    );
    assert_eq!(err_kind(&mut db, &mut s, "wj[w;`sym`time;tr;(qt;(max;`zz))]"), ErrorKind::Type);
}

#[test]
fn asof_join_sequence_establishes_and_propagates_sorted_time_attribute() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "trades:([]s:`a`b`a`b;t:09:30 09:31 09:32 09:35;px:10 20 11 21)");
    eval(&mut db, &mut s, "quotes:([]s:`a`b`a`b`a;t:09:29 09:30 09:31 09:33 09:34;bid:9.5 19.5 10.5 20.5 10.8)");

    // Before the time-only join, neither `trades` nor `aj[`s`t; ...]` carries `s#` on `t`.
    same(&mut db, &mut s, "attr trades`t", "`");
    same(&mut db, &mut s, "attr (aj[`s`t;trades;quotes])`t", "`");
    same(&mut db, &mut s, "attr (aj0[`s`t;trades;quotes])`t", "`");

    // The time-only join establishes `s#` on `trades` `t` (visible via `attr` and `-8!`).
    same(
        &mut db,
        &mut s,
        "aj[`t;trades;quotes]",
        "([]s:`b`a`a`a;t:`s#09:30 09:31 09:32 09:35;px:10 20 11 21;bid:19.5 10.5 10.5 10.8)",
    );
    same(&mut db, &mut s, "attr trades`t", "`s");

    // Subsequent multi-column joins against `trades` inherit `s#` on `t`, matching q on wire & attr.
    for expr in [
        "aj[`s`t;trades;0#quotes]",
        "aj[`s`t;trades;update `g#s from quotes]",
        "aj[`s`t;trades;update `p#s from `s xasc quotes]",
        "aj[`s`t;trades;([]s:`a`a;t:09:31 09:29;bid:1 2f)]",
        "aj[`s`t;trades;([]s:`a`a`a;t:09:30 09:30 09:30;bid:1 2 3f)]",
        "aj[`s`t;trades;([]s:`a`b;t:09:30 09:31;px:99 98)]",
        "aj[`s`t;trades;([]s:`a`b;t:09:30 09:31;bid:0n 1)]",
        "ajf[`s`t;trades;([]s:`a`a;t:09:29 09:30;bid:5 0n)]",
    ] {
        same(&mut db, &mut s, &format!("attr ({expr})`t"), "`s");
    }
    same(
        &mut db,
        &mut s,
        "-8!(aj[`s`t;trades;0#quotes])`t",
        "-8!`s#09:30 09:31 09:32 09:35",
    );

    // `0#trades` and fresh un-attributed table literals do NOT acquire `s#`.
    same(&mut db, &mut s, "attr (aj[`s`t;0#trades;quotes])`t", "`");
    same(&mut db, &mut s, "attr (aj[`s`t;([]s:`a`a;t:09:28 09:40);quotes])`t", "`");

    // Unsorted time column passed to time-only `aj` succeeds without setting `s#`.
    eval(&mut db, &mut s, "unsorted:([]s:`a`b;t:09:35 09:30;px:1 2)");
    same(&mut db, &mut s, "attr (aj[`t;unsorted;quotes])`t", "`");
    same(&mut db, &mut s, "attr unsorted`t", "`");
}

#[test]
fn durable_replay_preserves_sorted_attribute_established_by_time_only_aj() {
    let mut host = TestHost::new(FilePolicy::AllOrigins);
    let log_path = Path::new("/aj.log");

    let before_attr;
    let before_join;
    {
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut s = Session::default();
        db.open_log(log_path, LogSync::Durable).unwrap();

        eval(&mut db, &mut s, "trades:([]s:`a`b`a`b;t:09:30 09:31 09:32 09:35;px:10 20 11 21)");
        eval(&mut db, &mut s, "quotes:([]s:`a`b`a`b`a;t:09:29 09:30 09:31 09:33 09:34;bid:9.5 19.5 10.5 20.5 10.8)");
        same(&mut db, &mut s, "attr trades`t", "`");
        let len_before = host.fs.stat(log_path).unwrap().len;

        // A failing request after time-only `aj` rolls back the `s#` promotion cleanly.
        assert_eq!(err_text(&mut db, &mut s, "aj[`t;trades;quotes]; 'boom"), "boom");
        same(&mut db, &mut s, "attr trades`t", "`");
        assert_eq!(host.fs.stat(log_path).unwrap().len, len_before);

        // A disk fault while logging the time-only `aj` also rolls back `s#`.
        host.fs.fail_nth(Fault::Write { accept: 0 }, 0);
        assert!(db.evaluate(&mut s, "aj[`t;trades;quotes]").is_err());
        host.fs.clear_faults();
        same(&mut db, &mut s, "attr trades`t", "`");

        // Successful time-only `aj` marks `trades` `t` with `s#` AND appends to the log.
        eval(&mut db, &mut s, "aj[`t;trades;quotes]");
        before_attr = eval(&mut db, &mut s, "attr trades`t");
        assert_eq!(before_attr, eval(&mut db, &mut s, "`s"));
        let len_after_mark = host.fs.stat(log_path).unwrap().len;
        assert!(len_after_mark > len_before, "durable log must record the `s#` mutation");

        // Re-running time-only `aj` when already `s#` (or on an ephemeral table) does not grow the log.
        eval(&mut db, &mut s, "aj[`t;trades;quotes]");
        eval(&mut db, &mut s, "aj[`t;([]s:`a`b;t:09:30 09:31);quotes]");
        assert_eq!(host.fs.stat(log_path).unwrap().len, len_after_mark);

        before_join = eval(&mut db, &mut s, "aj[`s`t;trades;0#quotes]");
    }

    // Reopen a fresh database from the durable log and compare `attr` and join result.
    let mut reopened = Database::with_host(Box::new(host));
    let mut rs = Session::default();
    reopened.open_log(log_path, LogSync::Durable).unwrap();
    let after_attr = eval(&mut reopened, &mut rs, "attr trades`t");
    let after_join = eval(&mut reopened, &mut rs, "aj[`s`t;trades;0#quotes]");
    assert!(after_attr.identical(&before_attr), "attr mismatch after replay: got {after_attr:?}, want {before_attr:?}");
    assert!(after_join.identical(&before_join), "join mismatch after replay: got {after_join:?}, want {before_join:?}");
}

#[test]
fn failed_ajf_does_not_mark_left_time_live_or_after_restart() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let log_path = Path::new("/aj-failed.log");

    {
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut s = Session::default();
        db.open_log(log_path, LogSync::Durable).unwrap();

        eval(&mut db, &mut s, "tv:09:30 09:31 09:32 09:35");
        eval(&mut db, &mut s, "trades:([]s:`a`b`a`b; t:tv; px:10 20 11 21)");
        eval(&mut db, &mut s, "holder:([]m:(tv; enlist 1))");
        eval(&mut db, &mut s, "badq:([]t:09:29 09:30; px:`a`b)");
        eval(&mut db, &mut s, "quotes:([]s:`a`b`a`b`a; t:09:29 09:30 09:31 09:33 09:34; bid:9.5 19.5 10.5 20.5 10.8)");

        assert_eq!(err_kind(&mut db, &mut s, "ajf[`t;trades;badq]"), ErrorKind::Type);
        same(&mut db, &mut s, "attr trades`t", "`");
        same(&mut db, &mut s, "attr first holder`m", "`");
        same(&mut db, &mut s, "attr tv", "`");

        // Protected evaluation catches `'type` and returns normally; `trades` must remain unmarked.
        same(&mut db, &mut s, ".[ajf; (`t; trades; badq); {x}]", "\"type\"");
        same(&mut db, &mut s, "attr trades`t", "`");
        same(&mut db, &mut s, "attr first holder`m", "`");
        same(&mut db, &mut s, "attr tv", "`");

        /*
         * Rebinding `trades` while evaluating `args[0]` (after `args[1]` was already read)
         * must not mark the newly rebound table.
         */
        eval(&mut db, &mut s, "aj[{trades::([]s:`c`d; t:10:00 10:01; px:1 2); `t}[]; trades; quotes]");
        same(&mut db, &mut s, "attr trades`t", "`");
    }

    let mut reopened = Database::with_host(Box::new(host));
    let mut rs = Session::default();
    reopened.open_log(log_path, LogSync::Durable).unwrap();
    same(&mut reopened, &mut rs, "attr trades`t", "`");
    same(&mut reopened, &mut rs, "attr first holder`m", "`");
    same(&mut reopened, &mut rs, "attr tv", "`");
}

#[test]
fn time_only_aj_is_invariant_to_restart_before_or_after_join() {
    let setup = [
        "tv:09:30 09:31 09:32 09:35",
        "trades:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "holder:([]m:(tv; enlist 1))",
        "kholder:([k:`x`y] m:(tv; enlist 2))",
        "kt:([s:`a`b`c`d] t:tv; px:10 20 11 21)",
        ".ns.trades:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "tr_alias:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "other:tr_alias",
        "tr_self:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "tr_call:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "tr_del:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "tr_ins:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "tr_unrelated:([]s:`a`b`a`b; t:tv; px:10 20 11 21)",
        "quotes:([]s:`a`b`a`b`a; t:09:29 09:30 09:31 09:33 09:34; bid:9.5 19.5 10.5 20.5 10.8)",
        "v::attr trades`t",
    ];
    let joins = [
        "aj[`t; trades; quotes]",
        "aj[`t; kt; quotes]",
        "eval parse \"aj[`t; .ns.trades; quotes]\"",
        /*
         * Reassigning the left table binding to an alias (which shares an Arc
         * before restart and does not after restart) must behave identically.
         */
        "aj[{tr_alias::other; `t}[]; tr_alias; quotes]",
        "aj[{tr_self::tr_self; `t}[]; tr_self; quotes]",
        "({tr_call::other; aj}[])[`t; tr_call; quotes]",
        "aj[{delete tr_del from `.; tr_del::other; `t}[]; tr_del; quotes]",
        "aj[{`tr_ins insert (`c; 09:36; 30); `t}[]; tr_ins; quotes]",
        // Writing an unrelated global while evaluating `args[0]` still marks `tr_unrelated`.
        "aj[{side_effect::1; `t}[]; tr_unrelated; quotes]",
    ];
    let probes = [
        "attr trades`t",
        "attr first holder`m",
        "attr first (value kholder)`m",
        "attr tv",
        "attr (value kt)`t",
        "attr .ns.trades`t",
        "attr tr_alias`t",
        "attr other`t",
        "attr tr_self`t",
        "attr tr_call`t",
        "attr tr_del`t",
        "attr tr_ins`t",
        "attr tr_unrelated`t",
        "v",
        "trades",
        "holder",
        "kholder",
        "tv",
        "kt",
        ".ns.trades",
        "tr_alias",
        "tr_ins",
        "tr_unrelated",
        "aj[`s`t; trades; 0#quotes]",
    ];

    let run = |restart_before: bool, restart_after: bool| -> Vec<Value> {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let log_path = Path::new("/aj-invariant.log");
        let open = |h: &TestHost| {
            let mut db = Database::with_host(Box::new(h.clone()));
            db.open_log(log_path, LogSync::Durable).unwrap();
            db
        };

        let mut db = open(&host);
        let mut s = Session::default();
        for stmt in setup {
            eval(&mut db, &mut s, stmt);
        }
        // Populate the view cache before the join so we also verify invalidation.
        same(&mut db, &mut s, "v", "`");

        if restart_before {
            drop(db);
            db = open(&host);
            s = Session::default();
        }
        for stmt in joins {
            eval(&mut db, &mut s, stmt);
        }
        if restart_after {
            drop(db);
            db = open(&host);
            s = Session::default();
        }

        /*
         * Expected attributes: only untouched joined left tables acquire `s#`,
         * while aliased nested columns, standalone vectors, and reassigned
         * left bindings stay unmarked.
         */
        same(&mut db, &mut s, "attr trades`t", "`s");
        same(&mut db, &mut s, "attr first holder`m", "`");
        same(&mut db, &mut s, "attr first (value kholder)`m", "`");
        same(&mut db, &mut s, "attr tv", "`");
        same(&mut db, &mut s, "attr (value kt)`t", "`s");
        same(&mut db, &mut s, "attr .ns.trades`t", "`s");
        same(&mut db, &mut s, "attr tr_alias`t", "`");
        same(&mut db, &mut s, "attr other`t", "`");
        same(&mut db, &mut s, "attr tr_self`t", "`");
        same(&mut db, &mut s, "attr tr_call`t", "`");
        same(&mut db, &mut s, "attr tr_del`t", "`");
        same(&mut db, &mut s, "attr tr_ins`t", "`");
        same(&mut db, &mut s, "attr tr_unrelated`t", "`s");
        same(&mut db, &mut s, "v", "`s");

        // Lambda locals mark only the local binding and detect local rewrites too.
        eval(&mut db, &mut s, "local_src:([]s:`a`b; t:09:30 09:31; px:1 2)");
        same(
            &mut db,
            &mut s,
            "{[tr] r:aj[`t; tr; quotes]; (attr tr`t; attr r`t)}[local_src]",
            "`s`s",
        );
        same(
            &mut db,
            &mut s,
            "{[tr; alt] r:aj[(tr:alt; `t)[1]; tr; quotes]; (attr tr`t; attr r`t)}[local_src; local_src]",
            "``s",
        );
        same(&mut db, &mut s, "attr local_src`t", "`");

        probes.iter().map(|expr| eval(&mut db, &mut s, expr)).collect()
    };

    let live = run(false, false);
    let after = run(false, true);
    let before = run(true, false);
    let both = run(true, true);

    for (label, observed) in [("restart-after", &after), ("restart-before", &before), ("restart-both", &both)] {
        for (probe, (want, got)) in probes.iter().zip(live.iter().zip(observed.iter())) {
            assert!(
                got.identical(want),
                "{label} diverged from live on `{probe}`: got {got:?}, want {want:?}"
            );
        }
    }
}

#[test]
fn seeded_nested_loop_model_matches_lj_ljf_ij_ijf_pj_uj_ej() {
    let mut rng = Rng(0x5eed_cafe_1234_5678);
    let (mut db, mut s) = fresh();

    for trial in 0..25 {
        let ln = 3 + rng.usize(10);
        let rn = 2 + rng.usize(8);
        let mut l_k1 = Vec::with_capacity(ln);
        let mut l_k2 = Vec::with_capacity(ln);
        let mut l_v = Vec::with_capacity(ln);
        for _ in 0..ln {
            l_k1.push(rng.usize(5)); // includes null sym (4)
            l_k2.push(if rng.usize(5) == 0 { i64::MIN } else { rng.usize(3) as i64 });
            l_v.push(if rng.usize(5) == 0 { i64::MIN } else { (rng.usize(20) as i64) - 5 });
        }
        // Build right table with unique composite keys for keyed joins, plus a duplicate-key table for `ej`.
        let mut r_k1 = Vec::new();
        let mut r_k2 = Vec::new();
        let mut r_v = Vec::new();
        let mut r_w = Vec::new();
        for _ in 0..rn {
            let k1 = rng.usize(5);
            let k2 = if rng.usize(5) == 0 { i64::MIN } else { rng.usize(3) as i64 };
            if r_k1.iter().zip(&r_k2).any(|(&a, &b)| a == k1 && b == k2) {
                continue;
            }
            r_k1.push(k1);
            r_k2.push(k2);
            r_v.push(if rng.usize(4) == 0 { i64::MIN } else { (rng.usize(20) as i64) - 5 });
            r_w.push(if rng.usize(4) == 0 { i64::MIN } else { (rng.usize(50) as i64) + 10 });
        }

        eval(
            &mut db,
            &mut s,
            &format!("t1:([]k1:{};k2:{};v:{})", syms_vec_q(&l_k1), longs_vec_q(&l_k2), longs_vec_q(&l_v)),
        );
        eval(
            &mut db,
            &mut s,
            &format!(
                "kt:([k1:{};k2:{}]v:{};w:{})",
                syms_vec_q(&r_k1),
                longs_vec_q(&r_k2),
                longs_vec_q(&r_v),
                longs_vec_q(&r_w)
            ),
        );

        // Nested-loop oracle for lj, ljf, ij, ijf, pj.
        let mut lj_v = Vec::new();
        let mut lj_w = Vec::new();
        let mut ljf_v = Vec::new();
        let mut pj_v = Vec::new();
        let mut pj_w = Vec::new();
        let mut ij_k1 = Vec::new();
        let mut ij_k2 = Vec::new();
        let mut ij_v = Vec::new();
        let mut ijf_v = Vec::new();
        let mut ij_w = Vec::new();
        for i in 0..ln {
            let found = (0..r_k1.len()).find(|&j| r_k1[j] == l_k1[i] && r_k2[j] == l_k2[i]);
            match found {
                Some(j) => {
                    lj_v.push(r_v[j]);
                    lj_w.push(r_w[j]);
                    ljf_v.push(if r_v[j] == i64::MIN { l_v[i] } else { r_v[j] });
                    let add_r = if r_v[j] == i64::MIN { 0 } else { r_v[j] };
                    pj_v.push(if l_v[i] == i64::MIN { i64::MIN } else { l_v[i] + add_r });
                    pj_w.push(if r_w[j] == i64::MIN { 0 } else { r_w[j] });
                    ij_k1.push(l_k1[i]);
                    ij_k2.push(l_k2[i]);
                    ij_v.push(r_v[j]);
                    ijf_v.push(if r_v[j] == i64::MIN { l_v[i] } else { r_v[j] });
                    ij_w.push(r_w[j]);
                }
                None => {
                    lj_v.push(l_v[i]);
                    lj_w.push(i64::MIN);
                    ljf_v.push(l_v[i]);
                    pj_v.push(l_v[i]);
                    pj_w.push(0);
                }
            }
        }
        same(
            &mut db,
            &mut s,
            "t1 lj kt",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&l_k1),
                longs_vec_q(&l_k2),
                longs_vec_q(&lj_v),
                longs_vec_q(&lj_w)
            ),
        );
        same(
            &mut db,
            &mut s,
            "t1 ljf kt",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&l_k1),
                longs_vec_q(&l_k2),
                longs_vec_q(&ljf_v),
                longs_vec_q(&lj_w)
            ),
        );
        same(
            &mut db,
            &mut s,
            "t1 ij kt",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&ij_k1),
                longs_vec_q(&ij_k2),
                longs_vec_q(&ij_v),
                longs_vec_q(&ij_w)
            ),
        );
        same(
            &mut db,
            &mut s,
            "t1 ijf kt",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&ij_k1),
                longs_vec_q(&ij_k2),
                longs_vec_q(&ijf_v),
                longs_vec_q(&ij_w)
            ),
        );
        same(
            &mut db,
            &mut s,
            "t1 pj kt",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&l_k1),
                longs_vec_q(&l_k2),
                longs_vec_q(&pj_v),
                longs_vec_q(&pj_w)
            ),
        );

        // Nested-loop oracle for `ej` (with duplicate right keys).
        let mut er_k1 = Vec::with_capacity(rn);
        let mut er_w = Vec::with_capacity(rn);
        for _ in 0..rn {
            er_k1.push(rng.usize(5));
            er_w.push(rng.usize(30) as i64);
        }
        eval(&mut db, &mut s, &format!("t2:([]k1:{};w:{})", syms_vec_q(&er_k1), longs_vec_q(&er_w)));
        let (mut ek1, mut ek2, mut ev, mut ew) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for i in 0..ln {
            for j in 0..rn {
                if l_k1[i] == er_k1[j] {
                    ek1.push(l_k1[i]);
                    ek2.push(l_k2[i]);
                    ev.push(l_v[i]);
                    ew.push(er_w[j]);
                }
            }
        }
        same(
            &mut db,
            &mut s,
            "ej[`k1;t1;t2]",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&ek1),
                longs_vec_q(&ek2),
                longs_vec_q(&ev),
                longs_vec_q(&ew)
            ),
        );

        // Nested-loop oracle for simple `uj`.
        let mut uk1 = l_k1.clone();
        uk1.extend_from_slice(&er_k1);
        let mut uk2 = l_k2.clone();
        uk2.extend(std::iter::repeat_n(i64::MIN, rn));
        let mut uv = l_v.clone();
        uv.extend(std::iter::repeat_n(i64::MIN, rn));
        let mut uw = vec![i64::MIN; ln];
        uw.extend_from_slice(&er_w);
        same(
            &mut db,
            &mut s,
            "t1 uj t2",
            &format!(
                "([]k1:{};k2:{};v:{};w:{})",
                syms_vec_q(&uk1),
                longs_vec_q(&uk2),
                longs_vec_q(&uv),
                longs_vec_q(&uw)
            ),
        );

        let _ = trial;
    }
}

#[test]
fn seeded_nested_loop_model_matches_aj_aj0_asof_wj_wj1() {
    let mut rng = Rng(0x1234_abcd_ef01_9988);
    let (mut db, mut s) = fresh();

    for _trial in 0..25 {
        let ln = 2 + rng.usize(10);
        let rn = 1 + rng.usize(12);
        let mut l_sym = Vec::with_capacity(ln);
        let mut l_t = Vec::with_capacity(ln);
        for _ in 0..ln {
            l_sym.push(rng.usize(4));
            l_t.push(rng.usize(30) as i64);
        }
        // Generate right rows sorted per-sym by time (including tied timestamps).
        let mut r_rows: Vec<(usize, i64, i64)> = (0..rn)
            .map(|_| (rng.usize(4), rng.usize(30) as i64, (rng.usize(40) as i64) - 10))
            .collect();
        // Sort by (time) globally so within every sym group timestamps are ascending.
        r_rows.sort_by_key(|r| r.1);
        let r_sym: Vec<usize> = r_rows.iter().map(|r| r.0).collect();
        let r_t: Vec<i64> = r_rows.iter().map(|r| r.1).collect();
        let r_px: Vec<i64> = r_rows.iter().map(|r| r.2).collect();

        eval(&mut db, &mut s, &format!("tr:([]sym:{};time:{})", syms_vec_q(&l_sym), longs_vec_q(&l_t)));
        eval(
            &mut db,
            &mut s,
            &format!("qt:([]sym:{};time:{};px:{})", syms_vec_q(&r_sym), longs_vec_q(&r_t), longs_vec_q(&r_px)),
        );

        // Nested-loop oracle for `aj`, `aj0`, `asof`.
        let mut aj_px = Vec::with_capacity(ln);
        let mut aj0_t = Vec::with_capacity(ln);
        for i in 0..ln {
            let best = (0..rn)
                .rfind(|&j| r_sym[j] == l_sym[i] && r_t[j] <= l_t[i]);
            match best {
                Some(j) => {
                    aj_px.push(r_px[j]);
                    aj0_t.push(r_t[j]);
                }
                None => {
                    aj_px.push(i64::MIN);
                    aj0_t.push(i64::MIN);
                }
            }
        }
        same(
            &mut db,
            &mut s,
            "aj[`sym`time;tr;qt]",
            &format!("([]sym:{};time:{};px:{})", syms_vec_q(&l_sym), longs_vec_q(&l_t), longs_vec_q(&aj_px)),
        );
        same(
            &mut db,
            &mut s,
            "aj0[`sym`time;tr;qt]",
            &format!("([]sym:{};time:{};px:{})", syms_vec_q(&l_sym), longs_vec_q(&aj0_t), longs_vec_q(&aj_px)),
        );
        same(&mut db, &mut s, "qt asof tr", &format!("([]px:{})", longs_vec_q(&aj_px)));

        // Nested-loop oracle for `wj` and `wj1` with windows [t-3, t+4].
        let starts: Vec<i64> = l_t.iter().map(|&t| t - 3).collect();
        let ends: Vec<i64> = l_t.iter().map(|&t| t + 4).collect();
        eval(&mut db, &mut s, &format!("w:({};{})", longs_vec_q(&starts), longs_vec_q(&ends)));

        let mut wj_sums = Vec::with_capacity(ln);
        let mut wj1_sums = Vec::with_capacity(ln);
        for i in 0..ln {
            let grp: Vec<usize> = (0..rn).filter(|&j| r_sym[j] == l_sym[i]).collect();
            let s_val = starts[i];
            let e_val = ends[i];
            // wj1: all rows with s_val <= r_t <= e_val
            let s1: i64 = grp.iter().filter(|&&j| r_t[j] >= s_val && r_t[j] <= e_val).map(|&j| r_px[j]).sum();
            wj1_sums.push(s1);
            // wj: prevailing (last row <= s_val) plus all rows strictly in (s_val, e_val]
            let prev = grp.iter().copied().rfind(|&j| r_t[j] <= s_val);
            let mut s0: i64 = prev.map_or(0, |j| r_px[j]);
            s0 += grp.iter().filter(|&&j| r_t[j] > s_val && r_t[j] <= e_val).map(|&j| r_px[j]).sum::<i64>();
            wj_sums.push(s0);
        }
        same(
            &mut db,
            &mut s,
            "wj[w;`sym`time;tr;(qt;(sum;`px))]",
            &format!("([]sym:{};time:{};px:{})", syms_vec_q(&l_sym), longs_vec_q(&l_t), longs_vec_q(&wj_sums)),
        );
        same(
            &mut db,
            &mut s,
            "wj1[w;`sym`time;tr;(qt;(sum;`px))]",
            &format!("([]sym:{};time:{};px:{})", syms_vec_q(&l_sym), longs_vec_q(&l_t), longs_vec_q(&wj1_sums)),
        );
    }
}

#[test]
fn enum_columns_join_across_domains_and_with_symbols() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d1:`a`b`c; d2:`b`c`a");
    eval(&mut db, &mut s, "t1:([]s:`d1$`a`b`c;x:1 2 3)");
    eval(&mut db, &mut s, "k2:([s:`d2$`b`c]y:20 30)");
    same(&mut db, &mut s, "t1 lj k2", "([]s:`d1$`a`b`c;x:1 2 3;y:0N 20 30)");
    // Enum value column joined with another domain resolves to symbols.
    eval(&mut db, &mut s, "t3:([]k:1 2;s:`d1$`a`b); k4:([k:enlist 2]s:enlist `d2$`c)");
    let res = eval(&mut db, &mut s, "t3 lj k4");
    let Value::Table(t) = res else { panic!() };
    assert!(matches!(t.column("s").unwrap(), Column::Symbols(_)));
    same(&mut db, &mut s, "t3 lj k4", "([]k:1 2;s:`a`c)");
}

#[test]
fn ajf0_returns_the_actual_quote_time_and_fills_nullable_payloads() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "tr:([]sym:`a`a`a`z;t:3 10 18 20;px:7 8 9 10)");
    eval(&mut db, &mut s, "qt:([]sym:`a`a`a;t:5 15 15;px:1 2 0N;qty:10 20 30)");
    same(&mut db, &mut s, "ajf0[`sym`t;tr;qt]",
         "([]sym:`a`a`a`z;t:0N 5 15 0N;px:7 1 9 10;qty:0N 10 30 0N)");
    same(&mut db, &mut s, ".q.ajf0[`sym`t;0#tr;qt]",
         "0#([]sym:`a`a;t:1 2;px:3 4;qty:5 6)");
    same(&mut db, &mut s, "tr`t", "3 10 18 20");
}

#[test]
fn left_join_is_a_first_class_projection() {
    let mut db = krustdb_engine::Database::new();
    let mut session = krustdb_engine::Session::default();
    for (source, expected) in [
        ("type[lj]", "104h"),
        ("count value[.q.lj]", "2"),
        ("type[lj[([]k:1 2)]]", "104h"),
        ("l:([]k:1 2);r:([k:1 2]v:10 20);(l lj r)~lj[l][r]", "1b"),
    ] {
        assert_eq!(db.evaluate(&mut session, source).unwrap().to_string(), expected, "{source}");
    }
}

#[test]
fn named_temporal_joins_replace_the_table_after_all_aggregates_succeed() {
    let (mut db, mut s) = (Database::new(), Session::default());
    eval(&mut db, &mut s, "base:([]sym:`a`a;time:2 4);qts:([]sym:`a`a;time:1 3;px:11 33);w:(1 3;2 4)");
    for function in ["aj", "aj0", "ajf", "ajf0", "wj", "wj1"] {
        eval(&mut db, &mut s, ".desk.t:base");
        let call = match function {
            "wj" | "wj1" => format!("{function}[w;`sym`time;TARGET;(qts;(max;`px))]"),
            _ => format!("{function}[`sym`time;TARGET;qts]"),
        };
        let expected = eval(&mut db, &mut s, &call.replace("TARGET", "base"));
        eval(&mut db, &mut s, &call.replace("TARGET", "`.desk.t"));
        assert!(expected.identical(&eval(&mut db, &mut s, ".desk.t")), "{function}");
    }
    eval(&mut db, &mut s, ".desk.t:base");
    assert!(db.evaluate(&mut s, "wj[w;`sym`time;`.desk.t;(qts;(max;`px);(min;`missing))]").is_err());
    same(&mut db, &mut s, ".desk.t", "base");
}

#[test]
fn five_argument_asof_helper_handles_fill_time_and_unmatched_rows() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "l:([]s:`a`a`z;t:3 10 5;v:7 8 9)");
    eval(&mut db, &mut s, "r:([]s:`a`a;t:2 6;v:10 0N;q:20 30)");
    same(&mut db, &mut s, "type .Q.ajf0", "100h");
    for (fill, values) in [(0, "10 0N 9"), (1, "10 8 9")] {
        for (boundary, times) in [(0, "2 6 5"), (1, "3 10 5")] {
            let query = format!(".Q.ajf0[{fill};{boundary};`s`t;l;r]");
            same(&mut db, &mut s, &query, &format!("([]s:`a`a`z;t:{times};v:{values};q:20 30 0N)"));
        }
    }
    eval(&mut db, &mut s, "copy:-9!-8!.Q.ajf0");
    same(&mut db, &mut s, "copy[1;1;`s`t;l;r]", ".Q.ajf0[1;1;`s`t;l;r]");
    eval(&mut db, &mut s, "f:.Q.ajf0[1;0;`s`t;;]");
    same(&mut db, &mut s, "f[0#l;r]", "0#([]s:enlist `a;t:enlist 1;v:enlist 2;q:enlist 3)");
    same(&mut db, &mut s, "f[l;0#r]", "([]s:`a`a`z;t:3 10 5;v:7 8 9;q:3#0N)");
    assert!(db.evaluate(&mut s, ".Q.ajf0[0;1;`s`t;`l;r]").is_err());
    same(&mut db, &mut s, "l`v", "7 8 9");
}

#[test]
fn ww_uses_offsets_within_groups_and_aggregates_empty_windows() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "l:([]s:`a`a`b`c;t:6 9 2 0)");
    eval(&mut db, &mut s, "r:([]s:`a`a`a`a`b;t:2 4 4 8 2;v:1 10 100 1000 7)");
    eval(&mut db, &mut s, "w:(4 5 0 0;8 9 3 0)");
    eval(&mut db, &mut s, "spec:(r;(sum;`v))");
    same(&mut db, &mut s, ".q.ww[0 1;w;`s`t;l;spec]", "wj[w;`s`t;l;spec]");
    same(&mut db, &mut s, "(ww[0 1;w;`s`t;l;spec])`v", "1100 1100 7 0");
    same(&mut db, &mut s, "(ww[1;w;`s`t;l;spec])`v", "1000 1000 7 0");
    same(&mut db, &mut s, "(ww[0;w;`s`t;l;spec])`v", "100 100 0 0");
    same(&mut db, &mut s, "ww[1;w-1 0;`s`t;l;spec]", "wj1[w;`s`t;l;spec]");
    eval(&mut db, &mut s, "copy:-9!-8!.q.ww");
    same(&mut db, &mut s, "copy[1;w;`s`t;l;spec]", "ww[1;w;`s`t;l;spec]");
    assert_eq!(err_kind(&mut db, &mut s, "ww[0 1 1;w;`s`t;l;spec]"), ErrorKind::Length);
    assert_eq!(err_kind(&mut db, &mut s, "ww[`x;w;`s`t;l;spec]"), ErrorKind::Type);
}

#[test]
fn equijoin_crosses_batch_boundaries_in_left_then_right_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]k:1 2 1;p:4 5 6;r:7 8 9);u:([]k:2051#1;r:til 2051)");
    same(&mut db, &mut s, "ej[`k;t;u]", "([]k:4102#1;p:(2051#4),2051#6;r:4102#til 2051)");
    same(&mut db, &mut s, "ej[`k;t;0#u]", "0#t");
}

#[test]
fn overlapping_windows_match_callbacks_after_reversals_and_signed_zero_ties() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "r:([]t:til 7;p:0n -0.0 0.0 0n -1 3 2;v:0N 1 4 3 3 2 0N);l:([]t:til 7);w:(0 1 2 4 0 2 6;2 3 5 6 0 4 5)");
    for op in ["wj1", "wj"] {
        same(&mut db, &mut s, &format!("{op}[w;`t;l;(r;(max;`p);(min;`v))]"),
            &format!("{op}[w;`t;l;(r;({{max x}};`p);({{min x}};`v))]"));
    }
}

#[test]
fn asof_without_groups_uses_rightmost_tie_and_preserves_midpoints() {
    let (mut db, mut s) = fresh();
    for suffix in ["", "i"] {
        eval(&mut db, &mut s, &format!(
            "p:([]time:0 1 2 3 4{suffix});q:([]time:1 2 2 4{suffix};v:11 22 33 44)"
        ));
        same(&mut db, &mut s, "q asof p", "([]v:0N 11 33 33 44)");
        same(&mut db, &mut s, "(0#q) asof p", "([]v:5#0N)");
        same(&mut db, &mut s, "q asof 0#p", "([]v:0#0N)");
        // Unsorted inputs preserve the existing binary-search decisions.
        eval(&mut db, &mut s, &format!("q:([]time:4 2 1 3{suffix};v:44 22 11 33)"));
        same(&mut db, &mut s, "q asof p", "([]v:0N 11 11 33 33)");
    }
}

#[test]
fn long_equijoin_keeps_singletons_repetitions_and_replacement_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "l:([]k:0N 0W 1 -0W 0N;p:til 5;v:5#0)");
    eval(&mut db, &mut s, "r:([]k:0N 1 0N 1 -0W;v:til 5);alias:r");
    same(&mut db, &mut s, "ej[`k;l;r]", "([]k:0N 0N 1 1 -0W 0N 0N;p:0 0 2 2 3 4 4;v:0 2 1 3 4 0 2)");
    same(&mut db, &mut s, "r", "alias");
    eval(&mut db, &mut s, "n:([]k:1 0N 1;v:(1 2;3 4 5;6 7))");
    same(&mut db, &mut s, "(ej[`k;l;n])`v", "(3 4 5;1 2;6 7;3 4 5)");
    for count in [0, 2047, 2048, 2049, 6149] {
        eval(&mut db, &mut s, &format!("r:([]k:{count}#1;v:til {count})"));
        same(&mut db, &mut s, "(ej[`k;l;r])`v", &format!("til {count}"));
    }
    assert_eq!(err_kind(&mut db, &mut s, "ej[`k;0#l;([]k:1 2i)]"), ErrorKind::Type);
}

#[test]
fn joins_and_writes_agree_on_the_first_duplicate_composite_key() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "r:([a:1 1 1 2;b:`x`x`y`x]v:10 11 12 13)");
    same(&mut db, &mut s,
        "([]a:1 1 2 4;b:`x`y`x`z) lj r",
        "([]a:1 1 2 4;b:`x`y`x`z;v:10 12 13 0N)");
    same(&mut db, &mut s,
        "r upsert ([]a:1 1 4;b:`x`x`z;v:40 41 90)",
        "([a:1 1 1 2 4;b:`x`x`y`x`z]v:41 11 12 13 90)");
    assert_eq!(err_kind(&mut db, &mut s, "([]a:1 2;b:3 4) lj r"), ErrorKind::Type);
    same(&mut db, &mut s, "(value r)`v", "10 11 12 13");
}

#[test]
fn long_temporal_groups_keep_ties_disjoint_runs_and_window_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "r:([]k:1 0N 1 1 0N 1 0W;t:1 1 2 2 3 4 0;v:10 20 30 40 50 60 70)");
    eval(&mut db, &mut s, "l:([]k:1 0N 1 0W 42 1;t:2 3 0 9 10 5);old:r");
    same(&mut db, &mut s, "(aj[`k`t;l;r])`v", "40 50 0N 70 0N 60");
    same(&mut db, &mut s, "(r asof l)`v", "40 50 0N 70 0N 60");
    same(&mut db, &mut s, "(aj[`k`t;l;0#r])`v", "6#0N");
    eval(&mut db, &mut s, "w:(1 2 0 0 0 3;l`t)");
    same(&mut db, &mut s, "(wj1[w;`k`t;l;(r;(sum;`v))])`v", "80 50 0 70 0 60");
    eval(&mut db, &mut s, "rr:update g:0 from r;ll:update g:0 from l");
    for join in ["wj", "wj1"] {
        let single = format!("({join}[w;`k`t;l;(r;(::;`v))])`v");
        let composite = format!("({join}[w;`k`g`t;ll;(rr;(::;`v))])`v");
        same(&mut db, &mut s, &single, &composite);
    }
    eval(&mut db, &mut s, "r:update v:99 from r where i=3");
    same(&mut db, &mut s, "(aj[`k`t;l;r])`v", "99 50 0N 70 0N 60");
    same(&mut db, &mut s, "(aj[`k`t;l;old])`v", "40 50 0N 70 0N 60");
}

#[test]
fn matching_temporal_int_and_symbol_keys_agree_with_composite_groups() {
    let (mut db, mut s) = fresh();
    for tag in [
        "long", "timestamp", "timespan", "int", "month", "date", "minute", "second", "time", "symbol",
    ] {
        let keys = if tag == "symbol" {
            "`a``b`a``b`c`a".to_owned()
        } else {
            format!("`{tag}$1 0N 2 1 0N 2 3 1")
        };
        eval(&mut db, &mut s, &format!(
            "x:til 8;k:{keys};r:([]k:k;g:8#0;t:x div 2;v:x);l:reverse delete v from r;w:(0*l`t;l`t)"
        ));
        for f in ["aj", "aj0", "ajf", "ajf0"] {
            let one = format!("{f}[`k`t;l;r]");
            let two = format!("{f}[`k`g`t;l;r]");
            same(&mut db, &mut s, &one, &two);
        }
        for f in ["wj", "wj1"] {
            let one = format!("{f}[w;`k`t;l;(r;(::;`v))]");
            let two = format!("{f}[w;`k`g`t;l;(r;(::;`v))]");
            same(&mut db, &mut s, &one, &two);
        }
        same(&mut db, &mut s, "ej[`k;l;r]", "ej[`k`g;l;r]");
    }
}

#[test]
fn time_only_windows_match_one_group_for_callbacks_and_typed_windows() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "l:([]t:3 0 1 4 2 0 5;g:7#0);w:(1 0 3 2 4 -1 0;3 0 1 4 4 0 5)");
    for times in ["0 1 1 2 2 4", "1 4 1 0 2 5"] {
        eval(&mut db, &mut s, &format!(
            "r:([]t:{times};g:6#0;v:0N 1 2 3 4 0N;p:0n -0.0 0.0 1.0 -2.0 0n;s:`a`b`c`d`e`f;m:(1;2;3;`a;4;5))"
        ));
        for source in ["r", "0#r"] {
            eval(&mut db, &mut s, &format!("q:{source}"));
            for function in ["wj1[", "wj[", "ww[-2 2;"] {
                for spec in [
                    "(sum;`v);(max;`p);(::;`s)",
                    "(min;`v);({(type x;attr x;x)};`m)",
                    "({[v;p](v;p)};`v;`p)",
                ] {
                    let direct = format!("{function}w;`t;l;(q;{spec})]");
                    let grouped = format!("{function}w;`g`t;l;(q;{spec})]");
                    same(&mut db, &mut s, &direct, &grouped);
                }
            }
        }
    }
}

#[test]
fn small_join_probes_fit_with_many_unrelated_right_keys() {
    let setup = "x:til 262144;q:([]s:x;t:x;v:x);\
                 l:([]s:262143 0 42 100 0N 900000;t:6#262144);";
    for (query, expected) in [
        ("sum (aj[`s`t;l;q])`v", "262285"),
        ("w:(6#0;l`t);sum (wj1[w;`s`t;l;(q;(sum;`v))])`v", "262285"),
        ("count ej[`s;l;q]", "4"),
        ("count ej[`s;0#l;q]", "0"),
        ("sum (ej[`s;1#l;q])`v", "262143"),
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "8", "-e", &format!("{setup}{query}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn temporal_symbol_groups_fit_with_many_distinct_quotes() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };
    let save = "`:s set `$string til 131072;count get `:s";
    assert_eq!(run(&["-e", save]).trim(), "131072");
    // Nine probes exercise the full index even for a small left table.
    let setup = "s:get `:s;x:til count s;q:([]s:s;tm:x;v:x);l:9#q;";
    for query in [
        "sum (aj[`s`tm;reverse l;q])`v",
        "sum (wj1[(9#0;l`tm);`s`tm;l;(q;(max;`v))])`v",
    ] {
        let response = run(&["-w", "22", "-e", &format!("{setup}{query}")]);
        assert_eq!(response.trim(), "36");
    }
}

#[test]
#[cfg(unix)]
fn grouped_joins_fit_with_long_runs_of_mapped_quotes() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let saved = run(&["-e", "x:til 1048576;`:book/ set ([]s:x div 256;t:x;v:x)"]);
    assert!(saved.status.success(), "{saved:?}");
    for (query, expected) in [
        ("sum (aj[`s`t;l;q])`v", "1573500"),
        ("w:(p-3;p);sum (wj1[w;`s`t;l;(q;(max;`v))])`v", "1573500"),
        ("count ej[`s;([]s:-1 -2 -3);q]", "0"),
    ] {
        let source = format!(
            "q:([]s:get `:book/s;t:get `:book/t;v:get `:book/v);\
             p:0 127 255 256 524287 1048575;l:([]s:(q`s)p;t:p);{query}"
        );
        let output = run(&["-w", "8", "-e", &source]);
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[cfg(unix)]
fn check_quote_workspace(save: &str, queries: [(usize, &str); 2]) {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(run(&["-e", save]).trim(), "42");
    for (count, join) in queries {
        let step = 1048576 / count;
        let source = format!(
            "q:([]s:get `:book/s;t:get `:book/t;v:get `:book/v);\
             p:{step}*til {count};l:([]s:(q`s)p;t:p);sum ({join})`v"
        );
        let expected = step * (count - 1) * count / 2;
        assert_eq!(
            run(&["-w", "10", "-e", &source]).trim(),
            expected.to_string()
        );
    }
}

#[test]
#[cfg(unix)]
fn disjoint_quote_runs_fit_the_workspace_for_a_frequent_key() {
    // Both the restricted probe set and the full index encounter a gap after seven rows.
    let save = "x:til 1048576;g:(x mod 256)*0=x mod 7;`:book/ set ([]s:g;t:x;v:x);42";
    check_quote_workspace(
        save,
        [
            (4, "aj[`s`t;l;q]"),
            (16, "wj1[(p-3;p);`s`t;l;(q;(max;`v))]"),
        ],
    );
}

#[test]
#[cfg(unix)]
fn adjacent_enum_aliases_preserve_the_disjoint_join_workspace() {
    // Two adjacent runs of seven and six indices name the same instrument on read.
    let save = "x:til 1048576;d:`A`B`Z;g:1048576#0 0 0 0 0 0 0 1 1 1 1 1 1 2 2;\
                s:`d$d[g];`:book/ set ([]s:s;t:x;v:x);`:d set `A`A`Z;42";
    check_quote_workspace(
        save,
        [
            (4, "wj1[(p-3;p);`s`t;l;(q;(max;`v))]"),
            (16, "aj[`s`t;l;q]"),
        ],
    );
}

#[test]
fn time_only_windows_fit_without_allocating_all_right_ordinals() {
    for aggregate in ["sum", "max", "{sum x}"] {
        let q = format!(
            "x:til 1048576;r:([]t:x;v:x);l:([]t:enlist 1000000);w:(l`t;l`t);sum (wj1[w;`t;l;(r;({aggregate};`v))])`v"
        );
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "16", "-e", &q])
            .output()
            .unwrap();
        assert!(output.status.success(), "{aggregate} {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1000000");
    }
}

#[test]
fn adjacent_asof_probes_require_the_entire_key_and_time() {
    let (mut db, mut s) = fresh();
    for n in [11, 33_013] {
        eval(&mut db, &mut s, &format!(
            "tr:([]sym:{n}#`a`a`b`b`a`a`c`c`a`a`a;time:{n}#1 1 1 1 4 4 4 4 0 0 1)"
        ));
        for attr in ["", "`p#"] {
            eval(&mut db, &mut s, &format!("q:([]sym:{attr}`a`a`a`b;time:1 1 3 1;px:1 2 3 4)"));
            same(&mut db, &mut s, "(aj[`sym`time;tr;q])`px", &format!("{n}#2 2 4 4 3 3 0N 0N 0N 0N 2"));
            same(&mut db, &mut s, "(aj0[`sym`time;tr;q])`time", &format!("{n}#1 1 1 1 3 3 0N 0N 0N 0N 1"));
        }
    }
    eval(&mut db, &mut s, "tr:([]sym:`a`a;venue:`x`y;time:2 2);q:update px:7 8 from tr");
    same(&mut db, &mut s, "(aj[`sym`venue`time;tr;q])`px", "7 8");
}
