//! Comprehensive qSQL test suite: `select`, `exec`, `update`, `delete`,
//! functional `?[...]` / `![...]`, grouping, four-part combinable aggregates,
//! `fby`, `xgroup`, `ungroup`, `parse`/`eval` agreement, partitioned HDB
//! streaming aggregation + column-open pruning, splayed `update` fault sweep,
//! seeded row-by-row model checks, and ratio-guarded scaling checks.
mod qpath;

use krustdb_engine::{
    Column, Database, ErrorKind, FilePolicy, LogSync, Session, SystemHost, TestHost, Value,
    fs::{Fault, publish},
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Instant,
};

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

fn source_form(db: &mut Database, s: &mut Session, expr: &str) -> String {
    match eval(db, s, &format!("-3!{expr}")) {
        Value::Vector(Column::Chars(b)) => String::from_utf8(b.to_vec()).unwrap(),
        other => panic!("{expr}: expected chars from -3!, got {other:?}"),
    }
}

fn err_text(db: &mut Database, s: &mut Session, src: &str) -> String {
    db.evaluate(s, src).unwrap_err().text().to_owned()
}

fn err_kind(db: &mut Database, s: &mut Session, src: &str) -> ErrorKind {
    db.evaluate(s, src).unwrap_err().kind()
}

#[test]
fn non_null_selection_preserves_types_and_resolves_only_plain_columns() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "n:150011;t:([]a:n#0N 1 0W -0W 3;b:n#\"i\"$0N 0 3 4;c:n#`cat``dog;d:n#0n 0w -0w -0.0 1);valid:{not null x}");
    for col in ["a", "b", "c", "d"] {
        same(&mut db, &mut s,
            &format!("select from t where not null {col}"),
            &format!("select from t where valid {col}"));
        same(&mut db, &mut s,
            &format!("select a,c from t where not null {col},b>1"),
            &format!("select a,c from t where valid {col},b>1"));
        same(&mut db, &mut s,
            &format!("exec i from t where not null {col}"),
            &format!("exec i from t where valid {col}"));
    }
    same(&mut db, &mut s,
        "select c from t where not null a+d",
        "select c from t where valid a+d");
}

#[test]
fn grouped_median_omits_nulls_only_for_its_own_explicit_mask() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]g:0 0 0 1 1 1 2 2;x:0n 6 2 0n 0n 0n 0n 7;y:1 0n 3 3 4 5 0n 0n)");
    same(&mut db, &mut s,
        "0!select m:med x where not null x,o:med x,c:count i by g from t",
        "([]g:`s#0 1 2;m:4 0n 7;o:2 0n 0n;c:3 3 2)");
    same(&mut db, &mut s,
        "0!select m:med x where not null x,o:med x,c:count i by g from t where y>0",
        "([]g:`s#0 1;m:2 0n;o:0n 0n;c:2 3)");
    same(&mut db, &mut s,
        "0!select b:med x where not null y by g from t",
        "([]g:`s#0 1 2;b:0n 0n 0n)");
}

#[test]
fn computed_means_preserve_integer_arithmetic_and_filtered_float_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "n:til 262147;a:3+n mod 51;b:1+n mod 13;c:9089123456789+n mod 804;d:4+n mod 19");
    eval(&mut db, &mut s, "b[where 0=n mod 97]:0N;g:(`a`b`a`c)n mod 4;t:([]g:g;a:a;b:b;c:c;d:d)");
    for expr in ["c*d", "a-b", "(a*b)+c*d", "c%a", "((a*b)+c*d)%b+d"] {
        same(&mut db, &mut s, &format!("exec avg {expr} from t"), &format!("avg {expr}"));
        // Compare to materialized columns so the reference shares no
        // expression kernel or predicate evaluation with the aggregate.
        eval(&mut db, &mut s, &format!("v:{expr}"));
        same(&mut db, &mut s, &format!("exec avg {expr} from t where g=`a"), "avg v where g=`a");
        same(&mut db, &mut s, &format!("exec avg {expr} from t where a>8,d<17"), "avg v where (a>8)&d<17");
    }
    eval(&mut db, &mut s, "a:(0N 0W -0W 0 1 3 -3 9223372036854775806)n mod 8;t:([]a:a;b:b;c:c)");
    for expr in ["a*b", "(a+b)%c", "c%a", "a-a"] {
        same(&mut db, &mut s, &format!("exec avg {expr} from t"), &format!("avg {expr}"));
    }
    same(&mut db, &mut s, "select z:avg a*b from t where b>900", "([]z:enlist 0n)");
}

#[test]
fn grouping_filters_shapes_and_functional_equivalence() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "trade:([]sym:`B`A`A;px:20 10 30;qty:3 2 4)");

    /*
     * Grouping quantities by symbol gives A=6 and B=3, with key table sorted (`s#`)
     * and checked key/value table types.
     */
    let grouped = eval(&mut db, &mut s, "select sum qty by sym from trade");
    let Value::Dict(d) = &grouped else { panic!("expected keyed table, got {grouped:?}") };
    assert!(d.is_keyed_table());
    let (Value::Table(kt), Value::Table(vt)) = (d.keys(), d.values()) else { unreachable!() };
    assert_eq!(kt.attr(), krustdb_engine::Attr::Sorted);
    assert_eq!(kt.columns()[0].0, "sym");
    assert!(matches!(kt.columns()[0].1, Column::Symbols(_)));
    assert_eq!(vt.columns()[0].0, "qty");
    assert!(matches!(vt.columns()[0].1, Column::Longs(_)));
    same(&mut db, &mut s, "attr key select sum qty by sym from trade", "`s");
    same(&mut db, &mut s, "0!select sum qty by sym from trade", "([]sym:`s#`A`B;qty:6 3)");
    assert_eq!(
        source_form(&mut db, &mut s, "select sum qty by sym from trade"),
        "(`s#+(,`sym)!,`s#`A`B)!+(,`qty)!,6 3"
    );

    // Two successive filters using virtual `i` track original source positions.
    eval(&mut db, &mut s, "t:([]s:`a`b`c`d`e;p:10 25 15 30 5)");
    same(&mut db, &mut s, "select i, s from t where p>10, i>1", "([]x:2 3;s:`c`d)");
    same(&mut db, &mut s, "select i from t where i>0, i<4, p>=15", "([]x:1 2 3)");

    // Omitted select phrase in grouped query keeps last row of each group.
    same(&mut db, &mut s, "0!select by sym from trade", "([]sym:`s#`A`B;px:30 20;qty:4 3)");

    /*
     * Scalar projection: constant atom without column reference -> `'rank`;
     * atom alongside vector broadcasts; aggregate over column gives 1-row table.
     */
    assert_eq!(err_kind(&mut db, &mut s, "select a:1 from t"), ErrorKind::Rank);
    same(&mut db, &mut s, "select a:1, p from t where i<2", "([]a:1 1;p:10 25)");
    same(&mut db, &mut s, "select sum p from t", "([]p:enlist 85)");
    same(&mut db, &mut s, "select count i from t", "([]x:enlist 5)");

    // Typed empty grouped result preserves key and value column types and `s#`.
    assert_eq!(
        source_form(&mut db, &mut s, "select count i by s from t where p>999"),
        "(`s#+(,`s)!,`symbol$())!+(,`x)!,`long$()"
    );
    assert_eq!(
        source_form(&mut db, &mut s, "select avg p by s from t where p>999"),
        "(`s#+(,`s)!,`symbol$())!+(,`p)!,`float$()"
    );

    // Limit and sort after grouping.
    same(&mut db, &mut s, "0!select[1] sum qty by sym from trade", "([]sym:enlist`A;qty:enlist 6)");
    same(&mut db, &mut s, "0!select[1;<qty] sum qty by sym from trade", "([]sym:enlist`B;qty:enlist 3)");

    // Enum-domain column in grouping and filtering.
    eval(&mut db, &mut s, "dom:`B`A; et:([]sym:`dom$`B`A`A;qty:3 2 4)");
    same(&mut db, &mut s, "0!select sum qty by sym from et", "([]sym:`s#`dom$`A`B;qty:6 3)");

    // Functional `?[trade;();0b;()]` returns original table; textual & functional agree.
    same(&mut db, &mut s, "?[trade;();0b;()]", "trade");
    same(&mut db, &mut s, "?[trade;enlist (>;`px;15);0b;`sym`qty!`sym`qty]", "select sym, qty from trade where px>15");
    same(
        &mut db,
        &mut s,
        "?[trade;();(enlist `sym)!enlist `sym;(enlist `qty)!enlist (sum;`qty)]",
        "select sum qty by sym from trade",
    );
}

// ---- C.1: naming, limits, sort, distinct, keyed sources, dicts -------------

#[test]
fn select_naming_limits_sort_distinct_and_keyed_sources() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]s:`b`a`b`a`c;p:20 10 20 30 15;z:5 2 5 1 4)");

    // Implicit naming & disambiguation.
    same(&mut db, &mut s, "cols select p+1, 2*p, deltas z, i, 1+2, p>15, z wavg p from t", "`p`x`z`x1`x2`x3`p1");
    same(&mut db, &mut s, "cols select sum p, avg p, max p from t", "`p`p1`p2");
    same(&mut db, &mut s, "cols select (p;z) from t", "enlist `p");
    same(&mut db, &mut s, "select sum each n from ([]n:(1 2;3;4 5 6))", "([]n:3 3 15)");
    same(&mut db, &mut s, "![t;();0b;`$()]", "0#t");
    assert_eq!(err_kind(&mut db, &mut s, "![t;();0b;()]"), ErrorKind::Type);
    assert_eq!(err_kind(&mut db, &mut s, "update from t"), ErrorKind::Type);
    assert_eq!(err_kind(&mut db, &mut s, "delete s,p,z from t"), ErrorKind::Rank);
    same(&mut db, &mut s, "select from `a`b!1 2", "`a`b!1 2");
    assert_eq!(err_text(&mut db, &mut s, "select sum z by z from t"), "dup names for cols/groups z");
    assert_eq!(err_text(&mut db, &mut s, "select sum z by 2 xbar z from t"), "dup names for cols/groups z");
    same(&mut db, &mut s, "0!select sum p by 2 xbar z from t", "([]z:`s#0 2 4;p:30 10 55)");
    same(&mut db, &mut s, "0!select sum z by z>2 from t", "([]x:`s#01b;z:3 14)");

    // Row limits & sorting (`select[n]`, `[-n]`, `[start count]`, `[<col]`, `[>col]`, `[;<col]`, `[n;<col]`).
    same(&mut db, &mut s, "select[2] s, p from t", "([]s:`b`a;p:20 10)");
    same(&mut db, &mut s, "select[-2] s, p from t", "([]s:`a`c;p:30 15)");
    same(&mut db, &mut s, "select[1 2] s, p from t", "([]s:`a`b;p:10 20)");
    same(&mut db, &mut s, "select[<z] z from t", "([]z:1 2 4 5 5)");
    same(&mut db, &mut s, "select[;<z] z from t", "([]z:1 2 4 5 5)");
    // `select[<z]` grades without attaching `s#` to column `z`.
    same(&mut db, &mut s, "attr (select[<z] z from t)`z", "`");
    same(&mut db, &mut s, "select[2;<z] s, z from t", "([]s:`a`a;z:1 2)");
    same(&mut db, &mut s, "select[2;>p] s, p from t", "([]s:`a`b;p:30 20)");
    // Functional 5-arg and 6-arg `?`.
    same(&mut db, &mut s, "?[t;();0b;`s`z!`s`z;2;(iasc;`z)]", "select[2;<z] s, z from t");
    same(&mut db, &mut s, "?[t;();0b;`s`p!`s`p;2;(>;`p)]", "select[2;>p] s, p from t");
    same(&mut db, &mut s, "?[t;();0b;();1 2]", "select[1 2] from t");

    // `select distinct` (without `by`) vs `distinct` function per group (with `by`).
    same(&mut db, &mut s, "select distinct from t", "([]s:`b`a`a`c;p:20 10 30 15;z:5 2 1 4)");
    same(&mut db, &mut s, "select distinct s, p from t", "([]s:`b`a`a`c;p:20 10 30 15)");
    same(&mut db, &mut s, "?[t;();1b;`s`p!`s`p]", "select distinct s, p from t");
    same(&mut db, &mut s, "0!select distinct p by s from t", "([]s:`s#`a`b`c;p:(10 30;enlist 20;enlist 15))");

    // Keyed table sources.
    eval(&mut db, &mut s, "kt:([k:`a`b`c]p:10 20 30;z:1 2 3)");
    same(&mut db, &mut s, "select from kt", "kt");
    same(&mut db, &mut s, "select from kt where p>15", "([k:`b`c]p:20 30;z:2 3)");
    same(&mut db, &mut s, "select p from kt", "([]p:10 20 30)");
    same(&mut db, &mut s, "exec p from kt", "10 20 30");
    same(&mut db, &mut s, "exec from kt", "`k`p`z!(`c;30;3)");
    same(&mut db, &mut s, "delete from kt where p=20", "([k:`a`c]p:10 30;z:1 3)");
    same(&mut db, &mut s, "delete z from kt", "([k:`a`b`c]p:10 20 30)");
    same(&mut db, &mut s, "delete k from kt", "([]p:10 20 30;z:1 2 3)");

    // Dictionary `delete`.
    eval(&mut db, &mut s, "d:`a`b`c!1 2 3");
    same(&mut db, &mut s, "delete b from d", "`a`c!1 3");
    same(&mut db, &mut s, "delete a, c from `d", "`d");
    same(&mut db, &mut s, "d", "(enlist`b)!enlist 2");

    // `like` with a char atom on a symbol column errors with `'type`, while a string pattern works.
    assert_eq!(err_kind(&mut db, &mut s, "select from t where s like \"a\""), ErrorKind::Type);
    same(&mut db, &mut s, "select s from t where s like \"a*\"", "([]s:`a`a)");
}

// ---- C.2: fast aggregates, exec shapes, fby, xgroup, ungroup ---------------

#[test]
fn integer_weighted_groups_preserve_nulls_infinities_and_lane_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]g:`a`b`a`b`c`c`d`e`f`f;w:1 0N 2 0N 1 -1 0W 0 0 1;v:9007199254740993 4 0N 7 3 6 0 0W -0W 5)");
    for filter in ["", " where w>0", " where v<8"] {
        let direct = format!("select a:w wavg v,b:w wsum v,n:count i by g from t{filter}");
        let reference = format!("select a:{{x wavg y}}[w;v],b:{{x wsum y}}[w;v],n:count i by g from t{filter}");
        same(&mut db, &mut s, &direct, &reference);
    }
    // Cross the parallel scan threshold with repeated groups, 8-row
    // tails and large cancellation terms that are sensitive to regrouping.
    eval(&mut db, &mut s, "n:til 131089;t:([]g:n div 20000;k:n mod 3;s:`c`a`b (n div 20000) mod 3;w:131089#1 2 3 4 0N 6 7 8 9;v:131089#9007199254740993 13 -9007199254740993 7 8 2 0N)");
    for key in ["g", "k", "g,k", "s"] {
        for filter in ["", " where w>2"] {
            let direct = format!("-8!select a:w wavg v,b:w wsum v by {key} from t{filter}");
            let reference = format!("-8!select a:{{x wavg y}}[w;v],b:{{x wsum y}}[w;v] by {key} from t{filter}");
            same(&mut db, &mut s, &direct, &reference);
        }
    }
    same(&mut db, &mut s, "-8!select a:w wavg v,z:w wsum v,f:first v,l:last v,n:count i by s from t",
        "-8!select a:{x wavg y}[w;v],z:{x wsum y}[w;v],f:first v,l:last v,n:count i by s from t");
}

#[test]
fn grouping_fast_aggs_exec_fby_xgroup_and_ungroup() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]s:`b`a`b`a`a`c;k:1 1 1 2 1 1;p:10 20 0N 30 40 50;f:1.5 2.5 0n 3.5 4.5 5.5;w:2 1 3 2 4 1)",
    );

    // Every four-part combinable aggregate matches a non-fast lambda wrapper identically.
    same(
        &mut db,
        &mut s,
        "select c:count p, sp:sum p, sf:sum f, pp:prd p, pf:prd f, mnp:min p, mxp:max p, mnf:min f, mxf:max f, ap:avg p, af:avg f, fp:first p, lp:last p, ws:w wsum f, wa:w wavg f by s from t",
        "select c:{count x}p, sp:{sum x}p, sf:{sum x}f, pp:{prd x}p, pf:{prd x}f, mnp:{min x}p, mxp:{max x}p, mnf:{min x}f, mxf:{max x}f, ap:{avg x}p, af:{avg x}f, fp:{first x}p, lp:{last x}p, ws:{x wsum y}[w;f], wa:{x wavg y}[w;f] by s from t",
    );

    // Constant scalar arguments inside grouped aggregates must NOT broadcast to group length.
    same(&mut db, &mut s, "0!select a:sum 10, b:count 10 by s from t", "([]s:`s#`a`b`c;a:10 10 10;b:1 1 1)");

    // `exec` shapes (ungrouped & grouped).
    same(&mut db, &mut s, "exec p from t where s=`c", "enlist 50");
    same(&mut db, &mut s, "exec q:p*2 from t where s=`c", "(enlist`q)!enlist enlist 100");
    same(&mut db, &mut s, "exec s, p from t where i<2", "`s`p!(`b`a;10 20)");
    same(&mut db, &mut s, "exec sum p by s from t", "(`s#`a`b`c)!90 10 50");
    same(&mut db, &mut s, "attr key exec sum p by s from t", "`s");
    same(&mut db, &mut s, "exec p by s from t", "(`s#`a`b`c)!(20 30 40;10 0N;enlist 50)");
    same(&mut db, &mut s, "exec q:sum p by s from t", "(`s#`a`b`c)!([]q:90 10 50)");
    same(&mut db, &mut s, "value exec sum p by s, k from t", "60 30 10 50");
    same(&mut db, &mut s, "attr key exec sum p by s, k from t", "`s");

    // `fby` with single column, table of columns, and user lambda.
    eval(&mut db, &mut s, "ft:([]s:`a`a`a`b`b;p:10 30 20 5 25)");
    same(&mut db, &mut s, "select from ft where p=(max;p) fby s", "([]s:`a`b;p:30 25)");
    same(&mut db, &mut s, "select from ft where p=(max;p) fby ([]s;hi:p>15)", "([]s:`a`a`b`b;p:10 30 5 25)");
    same(&mut db, &mut s, "select from ft where p=({min x};p) fby s", "([]s:`a`b;p:10 5)");
    same(&mut db, &mut s, "select from ft where p>999, p=(max;p) fby s", "([]s:`symbol$();p:`long$())");

    // `xgroup` (preserves first-occurrence order) and `ungroup` (reverses it).
    eval(&mut db, &mut s, "xt:([]s:`b`a`b`c;p:1 2 3 4;q:(\"x\";\"y\";\"z\";\"w\"))");
    same(
        &mut db,
        &mut s,
        "`s xgroup xt",
        "([s:`b`a`c]p:(1 3;enlist 2;enlist 4);q:((\"x\";\"z\");enlist \"y\";enlist \"w\"))",
    );
    same(&mut db, &mut s, "ungroup `s xgroup xt", "([]s:`b`b`a`c;p:1 3 2 4;q:(\"x\";\"z\";\"y\";\"w\"))");
    // `ungroup` on simple table with mixed atom + list columns.
    same(&mut db, &mut s, "ungroup ([]a:`x`y;b:(1 2;3 4 5))", "([]a:`x`x`y`y`y;b:1 2 3 4 5)");
    assert_eq!(err_kind(&mut db, &mut s, "ungroup ([]a:(1 2;enlist 3);b:(enlist 4;5 6))"), ErrorKind::Length);
}

// ---- C.3: update, delete, functional `![...]`, named, durable, splayed -----

#[test]
fn numeric_grouped_updates_fit_without_materializing_an_atom_per_row() {
    let query = "x:til 524288;t:([]a:x;g:x mod 32);sum (update r:reverse a by g from t)`r";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "24", "-e", query])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"137438691328\n");
}

#[test]
fn variable_group_types_need_no_second_full_result() {
    let query = "x:til 131072;t:([]a:x;g:x mod 32);f:{$[31=first x;`late;reverse x]};u:update r:f a by g from t;r:u`r;((r 0)~131040)&((r 31)~`late)";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "11", "-e", query])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"1b\n");
}

#[test]
fn late_group_type_changes_keep_earlier_values_and_evaluate_once() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:10 20 30 40 50 60;g:2 0 2 3 0 3);dom:`a`b;other:`a`b",
    );
    for (early, late, expected) in [
        ("reverse x", "`late", "(30;50;10;`late;20;`late)"),
        ("reverse x", "(2;3.5)", "(30;50;10;2;20;3.5)"),
        ("`dom$`a", "`dom$`b", "`dom$`a`a`a`b`a`b"),
        (
            "`dom$`a",
            "`other$`b",
            "(`dom$`a;`dom$`a;`dom$`a;`other$`b;`dom$`a;`other$`b)",
        ),
    ] {
        let body = format!("f:{{seen,:first x;$[first[x]=40;{late};{early}]}}");
        eval(
            &mut db,
            &mut s,
            &format!("seen:();{body};u:update r:f a by g from t"),
        );
        same(&mut db, &mut s, "seen", "10 20 40");
        same(&mut db, &mut s, "u`r", expected);
    }
    let query = "f:{$[first[x]=40;enlist 1;reverse x]};update r:f a by g from `t";
    assert_eq!(err_kind(&mut db, &mut s, query), ErrorKind::Length);
    same(&mut db, &mut s, "cols t", "`a`g");
}

#[test]
fn callback_groups_do_not_need_the_aggregate_row_index() {
    let query =
        "x:til 524288;t:([]a:x;g:x mod 32);f:{sum x};sum (value select r:f a by g from t)`r";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "15", "-e", query])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"137438691328\n");
}

#[test]
fn grouped_phrases_can_alternate_callbacks_and_aggregates() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:10 20 30 40 50 60;g:2 0 2 3 0 3);seen:();f:{seen,:first x;last x}",
    );
    eval(
        &mut db,
        &mut s,
        "u:select x:f a,y:sum a+1,z:f i,w:sum a by g from t where i>0",
    );
    same(&mut db, &mut s, "seen", "20 30 40 1 2 3");
    same(
        &mut db,
        &mut s,
        "value u",
        "([]x:50 30 60;y:72 31 102;z:4 2 5;w:70 30 100)",
    );
}

#[test]
fn grouped_updates_keep_original_row_numbers_and_first_group_order() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:10 20 30 40 50 60;g:2 0 2 3 0 3);f:{[x;y]seen,:enlist y;reverse x}",
    );
    for (filter, groups, values) in [
        ("", "(0 2;1 4;3 5)", "31 51 11 61 21 41"),
        (" where 011111b", "(1 4;enlist 2;3 5)", "0N 51 31 61 21 41"),
        (
            " where i<>1,i<>2",
            "(enlist 0;3 5;enlist 4)",
            "11 0N 0N 61 51 41",
        ),
        (" where 0b", "enlist 0#0", "6#0N"),
    ] {
        eval(
            &mut db,
            &mut s,
            &format!("seen:();u:update z:f[a;i],k:z+1 by g from t{filter}"),
        );
        same(&mut db, &mut s, "seen", groups);
        same(&mut db, &mut s, "u`k", values);
    }
    eval(
        &mut db,
        &mut s,
        "seen:();u:exec f[a;i] by g from t where i<>1,i<>2",
    );
    same(&mut db, &mut s, "seen", "(enlist 4;enlist 0;3 5)");
    same(&mut db, &mut s, "value u", "(enlist 50;enlist 10;60 40)");
}

#[test]
fn sequential_updates_observe_prior_columns_and_preserve_aliases() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "x:1 2 3 4;t:([]a:x;b:x;keep:1010b);alias:t;seen:();f:{seen,:enlist (-16!x;-16!t`a);x}",
    );
    eval(
        &mut db,
        &mut s,
        "u:update a:f reverse a,b:f a+1,c:f b+1 from t where keep",
    );
    same(&mut db, &mut s, "seen", "(2 5i;2 4i;2 3i)");
    same(
        &mut db,
        &mut s,
        "u",
        "([]a:3 2 1 4;b:4 2 2 4;keep:1010b;c:5 0N 3 0N)",
    );
    same(
        &mut db,
        &mut s,
        "(-16!u`a;-16!u`b;-16!u`c;-16!x)",
        "1 1 1 3i",
    );
    assert_eq!(
        err_kind(
            &mut db,
            &mut s,
            "update a:reverse a,b:1i from `t where keep"
        ),
        ErrorKind::Type
    );
    same(
        &mut db,
        &mut s,
        "alias",
        "([]a:1 2 3 4;b:1 2 3 4;keep:1010b)",
    );
    same(&mut db, &mut s, "t", "alias");
}

#[test]
fn all_matching_updates_fit_without_a_redundant_payload() {
    for column in ["a", "z"] {
        let query = format!("t:([]a:til 1048576);sum (update {column}:1 from t where 1b)`{column}");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "28", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{column}: {output:?}");
        assert_eq!(output.stdout, b"1048576\n");
    }
}

#[test]
fn all_matching_updates_still_apply_partial_replacement_rules() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]a:til 5);y:reverse t`a");
    for filter in ["1b", "11111b", "a>=0,i<5"] {
        eval(
            &mut db,
            &mut s,
            &format!("u:update a:y from t where {filter}"),
        );
        same(&mut db, &mut s, "(-16!y;-16!u`a;-16!t`a)", "1 1 1i");
        eval(&mut db, &mut s, "update a:9 from `u where i=0");
        same(&mut db, &mut s, "u`a", "9 3 2 1 0");
        same(&mut db, &mut s, "y", "4 3 2 1 0");
        same(&mut db, &mut s, "t`a", "til 5");
        eval(
            &mut db,
            &mut s,
            &format!("u:update a:`s#a,z:`s#a from t where {filter}"),
        );
        same(&mut db, &mut s, "(attr u`a;attr u`z)", "``s");
        assert_eq!(
            err_kind(
                &mut db,
                &mut s,
                &format!("update a:2i from t where {filter}")
            ),
            ErrorKind::Type
        );
    }
}

#[test]
fn closed_domain_casts_and_assignments_keep_their_empty_symbol_rules() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d:`A`B`A`");
    for copies in [1, 2, 3, 32] {
        let n = 4 * copies;
        eval(
            &mut db,
            &mut s,
            &format!("v:{n}#`A``B`A;t:([]e:{n}#`d$`B)"),
        );
        same(&mut db, &mut s, "`long$`d$v", &format!("{n}#0 3 1 0"));
        same(
            &mut db,
            &mut s,
            "`long$(update e:v from t where 1b)`e",
            &format!("{n}#0 0N 1 0"),
        );
    }
    eval(&mut db, &mut s, "d:`A`B`A");
    assert_eq!(err_text(&mut db, &mut s, "`d$`A``B"), "cast");
    assert_eq!(err_text(&mut db, &mut s, "`d$`A`X"), "cast");
}

#[test]
fn closed_domain_probes_fit_without_indexing_every_spelling() {
    for (expr, expected) in [
        ("count `d$0#`", "0"),
        ("`long$`d$`A`B`A", "0 1 0"),
        ("sum `long$`d$9#`A`B", "4"),
        (
            "t:([]e:32#`d$`A);sum `long$(update e:32#`B`A from t where 1b)`e",
            "16",
        ),
        (
            "t:([]e:3#`d$`A);`long$(update e:`A`B`A from t where 1b)`e",
            "0 1 0",
        ),
    ] {
        let query = format!("d:160000#`A`B`A;{expr}");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "8", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn filtered_updates_preserve_aliases_and_validate_each_replacement() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "domain:`a`b`c;t:([]k:`s#til 6;p:0 1 2 3 4 5f;e:`domain$6#`a`b;keep:101001b);old:t",
    );
    same(
        &mut db,
        &mut s,
        "attr (update k:9 from t where i<0)`k",
        "`s",
    );
    assert_eq!(
        err_kind(&mut db, &mut s, "update k:9i from t where i<0"),
        ErrorKind::Type
    );
    assert_eq!(
        err_text(
            &mut db,
            &mut s,
            "update k:9,e:`c`b`absent from `t where keep"
        ),
        "cast"
    );
    same(&mut db, &mut s, "t", "old");
    eval(
        &mut db,
        &mut s,
        "update k:reverse k,p:-0.0 0n 0w,e:`c``a,z:k+1 from `t where keep",
    );
    same(&mut db, &mut s, "t`k", "5 1 2 3 4 0");
    same(&mut db, &mut s, "t`p", "-0.0 1 0n 3 4 0w");
    let Value::Vector(Column::Enums(domain, ordinals)) = eval(&mut db, &mut s, "t`e") else {
        panic!("lost enum domain")
    };
    assert_eq!(domain.name.as_bytes(), b"domain");
    assert_eq!(&*ordinals, &[2, 1, i32::MIN, 1, 0, 0]);
    same(&mut db, &mut s, "t`z", "6 0N 3 0N 0N 1");
    same(&mut db, &mut s, "attr t`k", "`");
    same(&mut db, &mut s, "old`k", "`s#til 6");
    same(&mut db, &mut s, "old`p", "0 1 2 3 4 5f");
    same(&mut db, &mut s, "old`e", "`domain$6#`a`b");
}

#[test]
fn update_delete_attributes_named_targets_and_durable_replay() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]s:`a`b`a`b;p:10 20 30 40)");

    // Sequential update phrases (later column references earlier newly computed column).
    same(&mut db, &mut s, "update c:p*2, d:c+1 from t", "([]s:`a`b`a`b;p:10 20 30 40;c:20 40 60 80;d:21 41 61 81)");

    // Partial update with `where`: existing column, new column (null-filled), type check.
    same(&mut db, &mut s, "update p:p*10 from t where s=`a", "([]s:`a`b`a`b;p:100 20 300 40)");
    same(&mut db, &mut s, "update tag:99 from t where s=`b", "([]s:`a`b`a`b;p:10 20 30 40;tag:0N 99 0N 99)");
    assert_eq!(err_kind(&mut db, &mut s, "update p:1.5 from t where s=`a"), ErrorKind::Type);
    assert_eq!(err_kind(&mut db, &mut s, "update p:1.5 from t where p>999"), ErrorKind::Type);
    // Full-table replacement may change type.
    same(&mut db, &mut s, "update p:p*1.5 from t", "([]s:`a`b`a`b;p:15.0 30.0 45.0 60.0)");

    // `update i:5` writes a real column; query expressions keep the row ordinal.
    same(&mut db, &mut s, "update i:5, nexti:i+1 from t", "([]s:`a`b`a`b;p:10 20 30 40;i:5 5 5 5;nexti:1 2 3 4)");

    // Grouped `update ... by` (textual & functional `![...]`).
    same(&mut db, &mut s, "update cs:sums p, cs2:cs*2 by s from t", "([]s:`a`b`a`b;p:10 20 30 40;cs:10 20 40 60;cs2:20 40 80 120)");
    same(
        &mut db,
        &mut s,
        "![t;();(enlist`s)!enlist`s;(enlist`cs)!enlist(sums;`p)]",
        "update cs:sums p by s from t",
    );

    // Attributes: unchanged column keeps `s#`, modified column drops `s#`, `update `s#a` sets `s#`.
    eval(&mut db, &mut s, "st:([]a:`s#1 2 3;b:30 10 20)");
    same(&mut db, &mut s, "attr (update b:b*2 from st)`a", "`s");
    same(&mut db, &mut s, "attr (update a:99 from st where i=1)`a", "`");
    same(&mut db, &mut s, "attr (update `s#a from ([]a:1 2 3))`a", "`s");
    assert_eq!(err_text(&mut db, &mut s, "update `s#b from st"), "s-fail");

    // Named targets mutate global in place, return symbol, leave global intact on error.
    same(&mut db, &mut s, "update p:p+1 from `t", "`t");
    same(&mut db, &mut s, "t`p", "11 21 31 41");
    assert_eq!(err_kind(&mut db, &mut s, "update p:1.5 from `t where s=`a"), ErrorKind::Type);
    same(&mut db, &mut s, "t`p", "11 21 31 41");
    assert_eq!(err_kind(&mut db, &mut s, "update p:1 from `missing"), ErrorKind::Type);
    same(&mut db, &mut s, "delete from `t where s=`b", "`t");
    same(&mut db, &mut s, "t", "([]s:`a`a;p:11 31)");

    // Namespace delete (`delete a from `.ns` and `![`.ns;();0b;enlist`a]`).
    eval(&mut db, &mut s, ".ns.a:1; .ns.b:2; .ns.c:3");
    same(&mut db, &mut s, "![`.ns;();0b;enlist `a]", "`.ns");
    same(&mut db, &mut s, "delete b from `.ns", "`.ns");
    same(&mut db, &mut s, "key `.ns", "``c");

    // Durable log replay of named `update` and `delete`.
    let host = TestHost::new(FilePolicy::AllOrigins);
    {
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut s = Session::default();
        db.open_log(Path::new("/main.log"), LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "tbl:([]s:`a`b`a;p:1 2 3)");
        eval(&mut db, &mut s, "update p:p*10, cs:sums p by s from `tbl");
        eval(&mut db, &mut s, "delete from `tbl where s=`b");
    }
    {
        let mut reopened = Database::with_host(Box::new(host.clone()));
        let mut s = Session::default();
        reopened.open_log(Path::new("/main.log"), LogSync::Durable).unwrap();
        same(&mut reopened, &mut s, "tbl", "([]s:`a`a;p:10 30;cs:10 40)");
    }
}

#[test]
fn splayed_update_rewrites_changed_columns_and_survives_fault_sweep() {
    let faults = [
        Fault::Write { accept: 3 },
        Fault::NoSpace { accept: 0 },
        Fault::SyncFile,
        Fault::Rename,
        Fault::Remove,
        Fault::SyncDir,
    ];
    for (fault, crash) in faults.into_iter().flat_map(|f| [(f, false), (f, true)]) {
        for nth in 0..10 {
            let host = TestHost::new(FilePolicy::AllOrigins);
            let mut db = Database::with_host(Box::new(host.clone()));
            let mut s = Session::default();
            eval(&mut db, &mut s, "`:t/ set ([]a:1 2 3;b:10 20 30;c:(\"xx\";\"yy\";\"zz\"))");
            host.fs.fail_nth(fault, nth);
            let updated = db.evaluate(&mut s, "update a:a*10, d:b+1 from `:t/").is_ok();
            host.fs.clear_faults();
            drop(db);
            if crash {
                host.fs.crash();
            }
            let context = format!("{fault:?} at {nth}, crash {crash}, updated {updated}");
            let check = "{[t](t~([]a:1 2 3;b:10 20 30;c:(\"xx\";\"yy\";\"zz\"));t~([]a:10 20 30;b:10 20 30;c:(\"xx\";\"yy\";\"zz\");d:11 21 31))} select from get `:t/";
            let mut reader = Database::with_host(Box::new(host.clone()));
            let mut rs = Session::default();
            let states = eval(&mut reader, &mut rs, check).to_string();
            if updated {
                assert_eq!(states, "01b", "{context}");
            } else {
                assert!(states == "10b" || states == "01b", "{context}: {states}");
            }
            // Subsequent read is stable and accepts a further splayed update.
            assert_eq!(eval(&mut reader, &mut rs, check).to_string(), states, "{context}: second read");
            eval(&mut reader, &mut rs, "update b:b+1 from `:t/");
            same(&mut reader, &mut rs, "exec b from get `:t/", "11 21 31");
        }
    }
}

// ---- C.5: parse trees & eval parse agreement -------------------------------

#[test]
fn parse_trees_and_eval_parse_agree_for_every_query_form() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]s:`b`a`b`a`c;p:20 10 20 30 15;z:5 2 5 1 4)");
    eval(&mut db, &mut s, "kt:([k:`a`b`c]p:10 20 30;z:1 2 3)");
    eval(&mut db, &mut s, "d:`a`b`c!1 2 3");

    /*
     * Verify specific parse tree structures (C.5).
     * `delete from t where p>15` keeps `symbol$() for empty delete columns.
     */
    let del_tree = eval(&mut db, &mut s, "parse \"delete from t where p>15\"");
    let Value::List(parts) = del_tree else { panic!() };
    assert_eq!(parts.len(), 5);
    assert!(matches!(&parts[4], Value::Vector(Column::Symbols(v)) if v.is_empty()));

    // `parse "select[2;<z] from t"` produces a 6-arg `?` tree.
    let lim_tree = eval(&mut db, &mut s, "parse \"select[2;<z] from t\"");
    let Value::List(parts) = lim_tree else { panic!() };
    assert_eq!(parts.len(), 7); // `?`, `t, (), 0b, (), 2, (iasc;`z)

    // `eval parse q` must match direct evaluation of `q` across all query forms.
    let queries = [
        "select from t",
        "select s, p from t",
        "select a:p*2, z+1 from t where p>10, i>0",
        "select distinct from t",
        "select distinct s, p from t",
        "select[2] from t",
        "select[-2] s, p from t",
        "select[1 2] from t",
        "select[<z] from t",
        "select[>p] from t",
        "select[;<z] from t",
        "select[2;<z] s, z from t",
        "select sum p by s from t",
        "select sum p, avg z by s from t where p>10",
        "select by s from t",
        "select distinct p by s from t",
        "select sum p by 2 xbar z from t",
        "select from t where p=(max;p) fby s",
        "select from t where p=(max;p) fby ([]s;hi:p>15)",
        "exec from t",
        "exec p from t",
        "exec q:p*2 from t",
        "exec s, p from t",
        "exec sum p by s from t",
        "exec p by s from t",
        "exec q:sum p by s from t",
        "exec sum p by s:s from t",
        "select from kt",
        "select p from kt where p>10",
        "exec p from kt",
        "update p:p*2, d:p+1 from t",
        "update p:p*10 from t where s=`a",
        "update tag:99 from t where s=`b",
        "update cs:sums z by s from t",
        "delete from t where p>15",
        "delete z from t",
        "delete s, z from t",
        "delete b from d",
        "delete from kt where p=20",
    ];
    for q in queries {
        let escaped = q.replace('"', "\\\"");
        same(&mut db, &mut s, &format!("eval parse \"{escaped}\""), q);
    }
}

// ---- Partitioned streaming aggregates & open counts (Decision C-1) ---------

fn symbols_img(names: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0xff, 1, 11, 0];
    bytes.extend((names.len() as u32).to_le_bytes());
    for name in names {
        bytes.extend(name.as_bytes());
        bytes.push(0);
    }
    bytes
}

fn longs_img(values: &[i64]) -> Vec<u8> {
    let mut bytes = vec![0xfe, 0x20, 7, 0];
    bytes.extend([0; 12]);
    for v in values { bytes.extend(v.to_le_bytes()); }
    bytes
}

fn floats_img(values: &[f64]) -> Vec<u8> {
    let mut bytes = vec![0xfe, 0x20, 9, 0];
    bytes.extend([0; 12]);
    for v in values { bytes.extend(v.to_le_bytes()); }
    bytes
}

fn enum_img(indices: &[i32]) -> Vec<u8> {
    let mut bytes = vec![0xfe, b's', b'y', b'm', 0, 0, 0, 0, 0xfd, 0, 20, 0, 0, 0, 0, 0];
    bytes.extend((indices.len() as u64).to_le_bytes());
    for i in indices { bytes.extend(i.to_le_bytes()); }
    bytes
}

fn write_img(host: &TestHost, path: &str, bytes: &[u8]) {
    let path = Path::new(path);
    host.fs.create_dir(path.parent().unwrap());
    publish(&mut host.fs.clone(), path, bytes).unwrap();
}

#[test]
fn partitioned_aggregates_combine_across_unequal_partitions_and_preserve_open_counts() {
    let host = TestHost::default();
    write_img(&host, "/hdb/sym", &symbols_img(&["A", "B", "C"]));
    // Three unequally sized date partitions: 5 rows, 1 row, 3 rows (9 rows total).
    type Part<'a> = (&'a str, &'a [i32], &'a [i64], &'a [f64]);
    let parts: &[Part<'_>] = &[
        ("2026.12.01", &[0, 1, 0, 2, 1], &[10, 20, 30, 40, 50], &[1.25, 2.5, 3.75, 4.0, 5.5]),
        ("2026.12.02", &[0], &[100], &[10.0]),
        ("2026.12.03", &[1, 2, 0], &[60, 70, 80], &[6.5, 7.25, 8.0]),
    ];
    for &(day, sym, qty, px) in parts {
        let dir = format!("/hdb/{day}/trade");
        write_img(&host, &format!("{dir}/.d"), &symbols_img(&["sym", "qty", "px"]));
        write_img(&host, &format!("{dir}/sym"), &enum_img(sym));
        write_img(&host, &format!("{dir}/qty"), &longs_img(qty));
        write_img(&host, &format!("{dir}/px"), &floats_img(px));
    }

    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\l /hdb");
    // Materialize full in-memory copy as the reference oracle.
    eval(&mut db, &mut s, "mem:select from trade");
    host.fs.take_opened();

    // Ungrouped and grouped streaming four-part aggregates match the in-memory table identically.
    for q in [
        "select sum qty, avg qty, count i, min qty, max qty, first qty, last qty, qty wsum px, qty wavg px from SRC",
        "select sum qty, avg qty, count i, min px, max px, first px, last px, qty wsum px, qty wavg px by sym from SRC",
        "select sum qty, avg px, count i by date from SRC",
        "exec avg qty from SRC",
        "exec sum qty by sym from SRC",
        // Non-fast aggregate (`med`) falls back cleanly and matches too.
        "select med px by sym from SRC",
        // Count-only query with empty requested column set.
        "select count i from SRC",
        "select count i from SRC where date=2026.12.02",
        // Scalar atom inside aggregate on partitioned table must not broadcast.
        "select sum 10 by sym from SRC",
        // Empty match across all partitions retains types and `s#`.
        "select sum qty, avg px by sym from SRC where date=2027.01.01",
    ] {
        let disk_q = q.replace("SRC", "trade");
        let mem_q = q.replace("SRC", "mem");
        same(&mut db, &mut s, &disk_q, &mem_q);
    }

    /*
     * Cross-partition regrouping preserves the enum key table attribute, while
     * the enum column itself loses its per-partition sorting annotation.
     */
    eval(&mut db, &mut s, "g:select sum qty, avg px by sym from trade where qty>25");
    same(&mut db, &mut s, "value g", "value select sum qty, avg px by sym from mem where qty>25");
    same(&mut db, &mut s, "attr key g", "`s");
    same(&mut db, &mut s, "attr (key g)`sym", "`");
    same(&mut db, &mut s, "value (key g)`sym", "`A`B`C");

    // Verify partition pruning and column pruning open counts on grouped streaming query.
    host.fs.take_opened();
    same(
        &mut db,
        &mut s,
        "select sum qty, avg qty by sym from trade where date=2026.12.03",
        "select sum qty, avg qty by sym from mem where date=2026.12.03",
    );
    let mut opened = host.fs.take_opened();
    opened.sort();
    assert_eq!(
        opened,
        [
            PathBuf::from("/hdb/2026.12.03/trade/qty"),
            PathBuf::from("/hdb/2026.12.03/trade/sym"),
            PathBuf::from("/hdb/sym"),
        ],
        "only day-3 sym and qty (plus domain) should be opened"
    );

    // Count-only partitioned query opens only the first column header of the matching partition.
    host.fs.take_opened();
    same(&mut db, &mut s, "select count i from trade where date=2026.12.01", "([]x:enlist 5)");
    let opened = host.fs.take_opened();
    assert!(!opened.is_empty());
    assert!(
        opened.iter().all(|p| p == Path::new("/hdb/2026.12.01/trade/sym")),
        "count-only query must prune other partitions and not open non-first columns: {opened:?}"
    );
}

// ---- Seeded row-by-row model for `select ... where ... by` -----------------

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

#[test]
fn seeded_row_by_row_model_matches_select_where_by() {
    let mut rng = Rng(0x2026_1209_cafe_babe);
    let (mut db, mut s) = fresh();
    let syms = ["`a", "`b", "`c", "`d"];

    for _trial in 0..20 {
        let n = 4 + rng.usize(16);
        let mut k = Vec::with_capacity(n);
        let mut v = Vec::with_capacity(n);
        let mut tag = Vec::with_capacity(n);
        for _ in 0..n {
            k.push(rng.usize(4));
            v.push(if rng.usize(5) == 0 { i64::MIN } else { (rng.usize(30) as i64) - 10 });
            tag.push(format!("\"t{}\"", rng.usize(5)));
        }
        let k_q = k.iter().map(|&i| syms[i]).collect::<String>();
        let v_q = v.iter().map(|&x| if x == i64::MIN { "0N".into() } else { x.to_string() }).collect::<Vec<_>>().join(" ");
        let tag_q = format!("({})", tag.join(";"));
        eval(&mut db, &mut s, &format!("t:([]k:{k_q};v:{v_q};tag:{tag_q})"));

        // Plain row-by-row model for `select c:count v, sm:sum v, mn:min v, mx:max v, f:first tag, l:last tag by k from t where v>0`.
        let mut groups: BTreeMap<usize, Vec<(i64, &str)>> = BTreeMap::new();
        for i in 0..n {
            // Note: in q, `0N > 0` is false because `0N = i64::MIN`.
            if v[i] > 0 {
                groups.entry(k[i]).or_default().push((v[i], &tag[i]));
            }
        }
        let got = eval(&mut db, &mut s, "select c:count v, sm:sum v, mn:min v, mx:max v, f:first tag, l:last tag by k from t where v>0");
        if groups.is_empty() {
            assert_eq!(
                source_form(&mut db, &mut s, "select c:count v, sm:sum v by k from t where v>0"),
                "(`s#+(,`k)!,`symbol$())!+`c`sm!(`long$();`long$())"
            );
            continue;
        }
        let gk: String = if groups.len() == 1 {
            format!("enlist {}", syms[*groups.keys().next().unwrap()])
        } else {
            groups.keys().map(|&i| syms[i]).collect::<String>()
        };
        let fmt_longs = |xs: &[i64]| {
            if xs.len() == 1 { format!("enlist {}", xs[0]) } else { xs.iter().map(i64::to_string).collect::<Vec<_>>().join(" ") }
        };
        let fmt_strs = |xs: &[&str]| {
            if xs.len() == 1 { format!("enlist {}", xs[0]) } else { format!("({})", xs.join(";")) }
        };
        let cs: Vec<i64> = groups.values().map(|g| g.len() as i64).collect();
        let sms: Vec<i64> = groups.values().map(|g| g.iter().map(|r| r.0).sum()).collect();
        let mns: Vec<i64> = groups.values().map(|g| g.iter().map(|r| r.0).min().unwrap()).collect();
        let mxs: Vec<i64> = groups.values().map(|g| g.iter().map(|r| r.0).max().unwrap()).collect();
        let fs: Vec<&str> = groups.values().map(|g| g.first().unwrap().1).collect();
        let ls: Vec<&str> = groups.values().map(|g| g.last().unwrap().1).collect();

        let expected = eval(
            &mut db,
            &mut s,
            &format!(
                "(`s#([]k:{gk}))!([]c:{};sm:{};mn:{};mx:{};f:{};l:{})",
                fmt_longs(&cs),
                fmt_longs(&sms),
                fmt_longs(&mns),
                fmt_longs(&mxs),
                fmt_strs(&fs),
                fmt_strs(&ls),
            ),
        );
        // Key table has `s#` and single key column has `s#`; compare unkeyed values and `attr key`.
        let got_unkeyed = eval(&mut db, &mut s, "0!select c:count v, sm:sum v, mn:min v, mx:max v, f:first tag, l:last tag by k from t where v>0");
        let exp_unkeyed = eval(&mut db, &mut s, &format!("([]k:`s#{gk};c:{};sm:{};mn:{};mx:{};f:{};l:{})", fmt_longs(&cs), fmt_longs(&sms), fmt_longs(&mns), fmt_longs(&mxs), fmt_strs(&fs), fmt_strs(&ls)));
        assert!(got_unkeyed.identical(&exp_unkeyed), "got {got_unkeyed:?} vs {exp_unkeyed:?}");
        let Value::Dict(d) = got else { panic!() };
        let Value::Table(kt) = d.keys() else { panic!() };
        assert_eq!(kt.attr(), krustdb_engine::Attr::Sorted);
        let _ = expected;
    }
}

// ---- Decision C-3: ratio-guarded scaling checks ----------------------------

#[test]
fn growth_benchmarks_guard_hash_grouping_upsert_and_lj_against_quadratic_regression() {
    let (mut db, mut s) = fresh();
    let measure = |db: &mut Database, s: &mut Session, n: usize| -> (u128, u128, u128, u128) {
        eval(db, s, &format!("ks:til {n}; vals:2*ks; t:([]k:ks,ks;v:vals,vals); kt:([k:ks]w:vals); kt2:([k:ks+{n}]w:vals)"));

        let t0 = Instant::now();
        let g = eval(db, s, "count group t`k");
        let d_group = t0.elapsed().as_micros().max(1);
        assert_eq!(g, Value::Long(n as i64));

        let t1 = Instant::now();
        let sb = eval(db, s, "count select sum v by k from t");
        let d_select_by = t1.elapsed().as_micros().max(1);
        assert_eq!(sb, Value::Long(n as i64));

        let t2 = Instant::now();
        let up = eval(db, s, "count kt upsert kt2");
        let d_upsert = t2.elapsed().as_micros().max(1);
        assert_eq!(up, Value::Long((2 * n) as i64));

        let t3 = Instant::now();
        let lj = eval(db, s, "count t lj kt");
        let d_lj = t3.elapsed().as_micros().max(1);
        assert_eq!(lj, Value::Long((2 * n) as i64));

        (d_group, d_select_by, d_upsert, d_lj)
    };

    // Warm up once, then compare N=1,024 vs N=16,384 (16x input jump; quadratic would be ~256x).
    let _ = measure(&mut db, &mut s, 512);
    let (g_sm, sb_sm, up_sm, lj_sm) = measure(&mut db, &mut s, 1_024);
    let (g_lg, sb_lg, up_lg, lj_lg) = measure(&mut db, &mut s, 16_384);

    for (name, small, large) in [
        ("group", g_sm, g_lg),
        ("select_by", sb_sm, sb_lg),
        ("keyed_upsert", up_sm, up_lg),
        ("lj", lj_sm, lj_lg),
    ] {
        let ratio = large as f64 / small as f64;
        /*
         * 16x growth is ~16x–22x for O(N) / O(N log N) and ~256x for O(N^2).
         * Use generous 90x ceiling to avoid CI jitter while still catching any quadratic regression.
         */
        assert!(
            ratio < 90.0,
            "{name} scaling regression: 1024 took {small}us, 16384 took {large}us (ratio {ratio:.1}x)"
        );
    }
}

// ---- Merge-review correctness regressions ----------------------------------

#[test]
fn splayed_update_rejects_nested_same_table_mutation_without_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let t_path = dir.path().join("t");
    let u_path = dir.path().join("u");
    let root = qpath::symbol(dir.path(), "");
    let t = qpath::symbol(&t_path, "/");
    let u = qpath::symbol(&u_path, "/");
    let column_x = qpath::symbol(&t_path, "/x");
    let sidecar = qpath::symbol(&t_path, "/c#");

    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut s = Session::default();

    /*
     * Exact review repro: nested upsert during splayed `update` must reject
     * the stale outer update and leave `:t/` readable with the appended row.
     */
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20)"));
    eval(&mut db, &mut s, &format!("f:{{{t} upsert ([]x:enlist 30); x}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update y:f x from {t}")), ErrorKind::Domain);
    let mut fresh_db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut fresh_s = Session::default();
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {t}"), "([]x:10 20 30)");

    // Nested in-place splayed `update` on the same table is also rejected.
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20)"));
    eval(&mut db, &mut s, &format!("f2:{{update x:100 200 from {t}; x}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update y:f2 x from {t}")), ErrorKind::Domain);
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {t}"), "([]x:100 200)");

    // Direct column-file rewrite bypassing the table lock is also rejected.
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20)"));
    eval(&mut db, &mut s, &format!("f3:{{{column_x} set 10 20 30; x}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update y:f3 x from {t}")), ErrorKind::Domain);
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {t}"), "([]x:10 20 30)");

    /*
     * Filtered update whose callback writes directly to the updated column `x`
     * must be rejected so unselected rows' concurrent writes are never discarded.
     */
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20)"));
    eval(&mut db, &mut s, &format!("f3b:{{{column_x} set 100 200; x+1}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update x:f3b x from {t} where i=0")), ErrorKind::Domain);
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {t}"), "([]x:100 200)");

    // Direct rewrite of a nested column's `#` companion during a filtered update is also rejected.
    eval(&mut db, &mut s, &format!("{t} set ([]c:(\"aa\";\"bb\"))"));
    eval(&mut db, &mut s, &format!("f3c:{{{sidecar} set \"XXYY\"; enlist \"zz\"}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update c:f3c c from {t} where i=0")), ErrorKind::Domain);

    // Nested upsert inside `@[`:t/;`x;...]` refuses to publish mismatched column lengths.
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20; z:1 2)"));
    eval(&mut db, &mut s, &format!("f4:{{{t} upsert ([]x:enlist 30; z:enlist 3); x+1}}"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("@[{t};`x;f4]")), ErrorKind::Length);
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {t}"), "([]x:10 20 30; z:1 2 3)");

    // Mutating an UNRELATED splayed table (even sharing a `sym` domain) still succeeds.
    eval(&mut db, &mut s, &format!("{t} set .Q.en[{root}; ([]s:`a`b; x:10 20)]"));
    eval(&mut db, &mut s, &format!("{u} set .Q.en[{root}; ([]s:`a`b; v:1 2)]"));
    eval(&mut db, &mut s, &format!("g:{{{u} upsert .Q.en[{root}; ([]s:enlist `c; v:enlist 3)]; x*2}}"));
    eval(&mut db, &mut s, &format!("update y:g x from {t}"));
    same(&mut fresh_db, &mut fresh_s, &format!("exec y from get {t}"), "20 40");
    same(&mut fresh_db, &mut fresh_s, &format!("exec v from get {u}"), "1 2 3");
}

#[test]
fn partitioned_non_elementwise_by_clause_matches_lambda_and_memory() {
    let host = TestHost::default();
    write_img(&host, "/hdb/2026.12.01/t/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.01/t/x", &longs_img(&[1, 2]));
    write_img(&host, "/hdb/2026.12.02/t/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.02/t/x", &longs_img(&[3, 4]));

    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\l /hdb");
    eval(&mut db, &mut s, "mem:select from t");
    eval(&mut db, &mut s, "f:{sum x}");

    /*
     * Exact review repro: `g:x>avg x` must evaluate `avg x` across the whole table (2.5),
     * yielding totals 3 (1+2) and 7 (3+4) rather than per-partition totals 4 and 6.
     */
    same(&mut db, &mut s, "select s:sum x by g:x>avg x from t", "select s:f x by g:x>avg x from t");
    same(&mut db, &mut s, "select s:sum x by g:x>avg x from t", "select s:sum x by g:x>avg x from mem");
    same(&mut db, &mut s, "exec s from select s:sum x by g:x>avg x from t", "3 7");

    // Other non-elementwise `by` clauses also match lambda wrapper and memory.
    for q in [
        "select s:sum x by g:x=max x from SRC",
        "select s:sum x by g:x=(max;x) fby date from SRC",
        "select s:sum x by g:sums x>3 from SRC",
        "select s:sum x by g:x+1 from SRC",
    ] {
        same(&mut db, &mut s, &q.replace("SRC", "t"), &q.replace("SRC", "mem"));
    }

    // Side-effecting `where` mutating a global scalar referenced in `select` matches non-streaming.
    eval(&mut db, &mut s, "k:0; a:exec sum x+k from t where {k+:1; x>0} x");
    eval(&mut db, &mut s, "k:0; b:exec f x+k from t where {k+:1; x>0} x");
    same(&mut db, &mut s, "a", "b");
}

#[test]
fn partitioned_type_mismatch_across_partitions_raises_type_error() {
    let host = TestHost::default();
    write_img(&host, "/hdb/sym", &symbols_img(&["a", "b"]));
    write_img(&host, "/hdb/2026.12.01/t/.d", &symbols_img(&["s", "x", "v"]));
    write_img(&host, "/hdb/2026.12.01/t/s", &enum_img(&[0, 1]));
    write_img(&host, "/hdb/2026.12.01/t/x", &longs_img(&[1, 2]));
    write_img(&host, "/hdb/2026.12.01/t/v", &longs_img(&[10, 20]));

    write_img(&host, "/hdb/2026.12.02/t/.d", &symbols_img(&["s", "x", "v"]));
    write_img(&host, "/hdb/2026.12.02/t/s", &enum_img(&[0, 1]));
    write_img(&host, "/hdb/2026.12.02/t/x", &floats_img(&[3.0, 4.0]));
    write_img(&host, "/hdb/2026.12.02/t/v", &longs_img(&[30, 40]));

    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\l /hdb");

    // Full scan and every streaming aggregate touching mismatched column `x` must raise `'type`.
    for q in [
        "select from t",
        "exec sum x from t",
        "select sum x by s from t",
        "exec count x from t",
        "exec avg x from t",
        "exec min x from t",
        "exec max x from t",
        "exec first x from t",
        "exec last x from t",
        "select sum v by g:x from t",
    ] {
        assert_eq!(err_kind(&mut db, &mut s, q), ErrorKind::Type, "expected 'type for: {q}");
    }

    // Queries pruned to a single consistent partition still succeed.
    same(&mut db, &mut s, "exec sum x from t where date=2026.12.01", "3");
    same(&mut db, &mut s, "exec sum x from t where date=2026.12.02", "7.0");
}

#[test]
fn partitioned_streaming_fallback_evaluates_where_predicate_once_per_partition() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, "`:/hdb/2026.12.01/t/ set .Q.en[`:/hdb; ([]sym:`a`b; x:1 2; m:(1 10; 2 20))]");
    eval(&mut db, &mut s, "`:/hdb/2026.12.02/t/ set .Q.en[`:/hdb; ([]sym:`b`a; x:3 4; m:(3 30; 4 40))]");
    eval(&mut db, &mut s, "\\l /hdb");
    eval(&mut db, &mut s, "mem:select from t");
    eval(&mut db, &mut s, "f:{c+:1; x>0}");

    // Streaming query runs `f` once per partition (2 times).
    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec count x from t where f x", "4");
    same(&mut db, &mut s, "c", "2");

    /*
     * Exact review repro: scalar argument `count 10` is rejected statically
     * before running predicates, so `f` runs 2 times (never 3).
     */
    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec count 10 from t where f x", "1");
    same(&mut db, &mut s, "c", "2");

    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec sum 10 from t where f x", "10");
    same(&mut db, &mut s, "c", "2");

    /*
     * Runtime fallback on a nested list column (`Column::Mixed`, unsupported by
     * `AggState::new` for `sum`) reuses the already-filtered first partition
     * and never re-evaluates `f` on partition 1.
     */
    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec sum m from t where f x", "exec sum m from mem where x>0");
    same(&mut db, &mut s, "exec sum m from mem where x>0", "10 100");
    same(&mut db, &mut s, "c", "2");

    // Runtime fallback that errors in general evaluation (`min` on enum) also runs `f` once per partition.
    eval(&mut db, &mut s, "c:0");
    assert_eq!(err_kind(&mut db, &mut s, "exec min sym from t where f x"), ErrorKind::Type);
    same(&mut db, &mut s, "c", "2");

    // Runtime fallback when partition 1 filters to 0 rows and partition 2 triggers fallback.
    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec sum m from t where {c+:1; x>2} x", "exec sum m from mem where x>2");
    same(&mut db, &mut s, "c", "2");

    // Runtime fallback preserves virtual `i` from the carried first partition.
    eval(&mut db, &mut s, "c:0");
    same(&mut db, &mut s, "exec idx:first i, tot:sum m from t where {c+:1; x>1} x", "`idx`tot!(1; 9 90)");
    same(&mut db, &mut s, "c", "2");
}

#[test]
fn filtered_splayed_and_partitioned_tables_preserve_virtual_row_index_i() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();

    // Exact review repro on a splayed table (`x: 10 20 30`).
    eval(&mut db, &mut s, "`:t/ set .Q.en[`:.; ([]s:`a`b`a; x:10 20 30)]");
    eval(&mut db, &mut s, "st:get `:t/");
    eval(&mut db, &mut s, "mem:select from st");

    for q in [
        "exec i from SRC where x>10",
        "select idx:i, x from SRC where x>10",
        "select first i, last i, sum i, count i by s from SRC where x>10",
        "select i by s from SRC where x>10",
        "select count x by idx:i from SRC where x>10",
        "exec i from SRC where x>10, i>1",
        "exec i from SRC where x>100",
        "select[>x] idx:i, x from SRC where x>10",
    ] {
        same(&mut db, &mut s, &q.replace("SRC", "st"), &q.replace("SRC", "mem"));
    }
    same(&mut db, &mut s, "exec i from st where x>10", "1 2");

    // Selecting all columns preserves a physical i; the expression i gives row ordinals.
    eval(&mut db, &mut s, "`:ti/ set ([]i:100 200 300; x:10 20 30)");
    same(&mut db, &mut s, "exec i from (get `:ti/) where x>10", "1 2");
    same(&mut db, &mut s, "select from (get `:ti/) where i>0", "([]i:200 300;x:20 30)");
    same(&mut db, &mut s, "select i from ([]i:5 6)", "([]x:0 1)");

    /*
     * Partitioned table preserves partition-local original row indices,
     * agreeing between streaming aggregates and non-streaming evaluation.
     */
    write_img(&host, "/hdb/2026.12.01/p/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.01/p/x", &longs_img(&[10, 20, 30]));
    write_img(&host, "/hdb/2026.12.02/p/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.02/p/x", &longs_img(&[5, 25]));
    eval(&mut db, &mut s, "\\l /hdb");
    eval(&mut db, &mut s, "f:{sum x}");

    same(&mut db, &mut s, "exec i from p where x>10", "1 2 1");
    same(&mut db, &mut s, "exec sum i from p where x>10", "4");
    same(&mut db, &mut s, "exec sum i from p where x>10", "exec f i from p where x>10");
    same(&mut db, &mut s, "select s:sum x by idx:i from p where x>10", "select s:f x by idx:i from p where x>10");
}

#[test]
fn direct_enum_reads_distinguish_a_column_spelling_from_a_separate_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = qpath::symbol(dir.path(), "");
    let table = dir.path().join("t");
    let t = qpath::symbol(&table, "/");
    let local = qpath::symbol(&table, "/sym");
    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
    let mut s = Session::default();
    eval(
        &mut db,
        &mut s,
        &format!("{t} set .Q.en[{root};([]x:`a`b`b;v:1 2 3)];{local} set `b`a"),
    );
    let read = |name: &str| format!("value get {}", qpath::symbol(&table.join(name), ""));
    same(&mut db, &mut s, &read("x"), "`a`b`b");

    // An unlisted entry has its own lookup context even if it shares the column's bytes.
    #[cfg(unix)]
    {
        std::fs::hard_link(table.join("x"), table.join("other")).unwrap();
        std::os::unix::fs::symlink("x", table.join("link")).unwrap();
        for name in ["other", "link"] {
            same(&mut db, &mut s, &read(name), "`b`a`a");
        }
    }

    if table.join("X").exists() {
        same(
            &mut db,
            &mut s,
            &read("X"),
            &format!("value exec x from {t}"),
        );
    } else {
        std::fs::copy(table.join("x"), table.join("X")).unwrap();
        same(&mut db, &mut s, &read("X"), "`b`a`a");
    }
}

#[test]
fn splayed_update_and_upsert_preserve_unrelated_hash_entries_and_reject_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let t_path = dir.path().join("t");
    let t = qpath::symbol(&t_path, "/");

    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut s = Session::default();

    // Adding a scalar column `y` preserves unrelated `t/y##/manifest` and `t/y#/note`.
    eval(&mut db, &mut s, &format!("{t} set ([]x:10 20)"));
    std::fs::create_dir_all(t_path.join("y##")).unwrap();
    std::fs::write(t_path.join("y##/manifest"), b"keep-double-hash").unwrap();
    std::fs::create_dir_all(t_path.join("y#")).unwrap();
    std::fs::write(t_path.join("y#/note"), b"keep-single-hash").unwrap();

    eval(&mut db, &mut s, &format!("update y:x+1 from {t}"));
    same(&mut db, &mut s, &format!("select from get {t}"), "([]x:10 20; y:11 21)");
    assert_eq!(std::fs::read(t_path.join("y##/manifest")).unwrap(), b"keep-double-hash");
    assert_eq!(std::fs::read(t_path.join("y#/note")).unwrap(), b"keep-single-hash");

    // Upserting into the table also preserves unrelated `y##` and `y#` entries.
    eval(&mut db, &mut s, &format!("{t} upsert ([]x:enlist 30; y:enlist 31)"));
    same(&mut db, &mut s, &format!("select from get {t}"), "([]x:10 20 30; y:11 21 31)");
    assert_eq!(std::fs::read(t_path.join("y##/manifest")).unwrap(), b"keep-double-hash");
    assert_eq!(std::fs::read(t_path.join("y#/note")).unwrap(), b"keep-single-hash");

    // Converting scalar `y` to a nested column collides with unrelated `t/y#` -> rejected.
    assert_eq!(
        err_kind(&mut db, &mut s, &format!("update y:(\"aa\";\"bb\";\"cc\") from {t}")),
        ErrorKind::Domain
    );
    assert_eq!(std::fs::read(t_path.join("y#/note")).unwrap(), b"keep-single-hash");
    same(&mut db, &mut s, &format!("exec y from get {t}"), "11 21 31");

    // Adding a new scalar column whose path collides with an unrelated directory `t/z` -> rejected.
    std::fs::create_dir_all(t_path.join("z")).unwrap();
    std::fs::write(t_path.join("z/keep"), b"unrelated-dir").unwrap();
    assert_eq!(err_kind(&mut db, &mut s, &format!("update z:x*2 from {t}")), ErrorKind::Domain);
    assert_eq!(std::fs::read(t_path.join("z/keep")).unwrap(), b"unrelated-dir");
    // Column amendment `@[` also refuses to clobber unrelated `t/z`.
    assert_eq!(err_kind(&mut db, &mut s, &format!("@[{t};`z;:;1 2 3]")), ErrorKind::Domain);
    assert_eq!(std::fs::read(t_path.join("z/keep")).unwrap(), b"unrelated-dir");

    // Adding a new nested column whose companion `t/w#` collides with an unrelated directory -> rejected.
    std::fs::create_dir_all(t_path.join("w#")).unwrap();
    std::fs::write(t_path.join("w#/keep"), b"unrelated-comp").unwrap();
    assert_eq!(
        err_kind(&mut db, &mut s, &format!("update w:(\"aa\";\"bb\";\"cc\") from {t}")),
        ErrorKind::Domain
    );
    assert_eq!(std::fs::read(t_path.join("w#/keep")).unwrap(), b"unrelated-comp");

    /*
     * Replacing a genuinely nested column `c` with a scalar column removes owned `c#`
     * while preserving unrelated `c##/manifest`.
     */
    let c_path = dir.path().join("tc");
    let tc = qpath::symbol(&c_path, "/");
    eval(&mut db, &mut s, &format!("{tc} set ([]c:(\"aa\";\"bb\"))"));
    assert!(c_path.join("c#").exists());
    std::fs::create_dir_all(c_path.join("c##")).unwrap();
    std::fs::write(c_path.join("c##/manifest"), b"keep-c-double-hash").unwrap();
    eval(&mut db, &mut s, &format!("update c:1 2 from {tc}"));
    same(&mut db, &mut s, &format!("select from get {tc}"), "([]c:1 2)");
    assert!(!c_path.join("c#").exists(), "stale owned nested companion should be dropped");
    assert_eq!(std::fs::read(c_path.join("c##/manifest")).unwrap(), b"keep-c-double-hash");

    /*
     * Exact review repro: a table with columns `x` and `x#` must reject updating `x`
     * to a nested column whose companion `x#` would overwrite column `x#`.
     */
    let dup_path = dir.path().join("tdup");
    let td = qpath::symbol(&dup_path, "/");
    eval(&mut db, &mut s, &format!("{td} set flip (`x;`$\"x#\")!(1 2; 90 91)"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update x:(\"aa\";\"bb\") from {td}")), ErrorKind::Domain);
    let mut fresh_db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut fresh_s = Session::default();
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {td}"), "flip (`x;`$\"x#\")!(1 2; 90 91)");

    // Reverse column order (`x#` before `x`) is also rejected.
    let dup2_path = dir.path().join("tdup2");
    let td2 = qpath::symbol(&dup2_path, "/");
    eval(&mut db, &mut s, &format!("{td2} set flip (`$\"x#\";`x)!(90 91; 1 2)"));
    assert_eq!(err_kind(&mut db, &mut s, &format!("update x:(\"aa\";\"bb\") from {td2}")), ErrorKind::Domain);
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {td2}"), "flip (`$\"x#\";`x)!(90 91; 1 2)");

    // Creating a new splayed table with colliding `x` (nested) + `x#` is rejected.
    let dup3_path = dir.path().join("tdup3");
    let td3 = qpath::symbol(&dup3_path, "/");
    assert_eq!(
        err_kind(&mut db, &mut s, &format!("{td3} set flip (`x;`$\"x#\")!((\"aa\";\"bb\"); 90 91)")),
        ErrorKind::Domain
    );
    assert!(!dup3_path.exists());

    // Functional `update` adding column `x#` to a table whose `x` is already nested is rejected.
    let dup4_path = dir.path().join("tdup4");
    let td4 = qpath::symbol(&dup4_path, "/");
    eval(&mut db, &mut s, &format!("{td4} set ([]x:(\"aa\";\"bb\"))"));
    assert_eq!(
        err_kind(&mut db, &mut s, &format!("![{td4}; (); 0b; (enlist `$\"x#\")!enlist 90 91]")),
        ErrorKind::Domain
    );
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {td4}"), "([]x:(\"aa\";\"bb\"))");

    /*
     * Upserting a non-empty nested row into an initially empty `Mixed` column `x`
     * alongside column `x#` is also rejected without damaging the table.
     */
    let dup5_path = dir.path().join("tdup5");
    let td5 = qpath::symbol(&dup5_path, "/");
    eval(&mut db, &mut s, &format!("{td5} set flip (`x;`$\"x#\")!((); `long$())"));
    assert_eq!(
        err_kind(&mut db, &mut s, &format!("{td5} upsert flip (`x;`$\"x#\")!(enlist \"aa\"; enlist 90)")),
        ErrorKind::Domain
    );
    same(&mut fresh_db, &mut fresh_s, &format!("select from get {td5}"), "flip (`x;`$\"x#\")!((); `long$())");

    // On case-insensitive filesystems (e.g. macOS APFS), `x` (nested) vs `X#` is also rejected.
    let probe_path = dir.path().join("case_probe");
    std::fs::write(&probe_path, b"x").unwrap();
    if dir.path().join("CASE_PROBE").exists() {
        let ci_path = dir.path().join("tci");
        let tci = qpath::symbol(&ci_path, "/");
        eval(&mut db, &mut s, &format!("{tci} set flip (`x;`$\"X#\")!(1 2; 90 91)"));
        assert_eq!(err_kind(&mut db, &mut s, &format!("update x:(\"aa\";\"bb\") from {tci}")), ErrorKind::Domain);
        same(&mut fresh_db, &mut fresh_s, &format!("select from get {tci}"), "flip (`x;`$\"X#\")!(1 2; 90 91)");
    }
}

#[test]
fn delete_on_namespace_qualified_tables_and_dicts_removes_columns_and_keys() {
    let (mut db, mut s) = fresh();

    // Functional and textual `delete` on namespace-qualified tables remove columns.
    eval(&mut db, &mut s, ".ns.t:([]x:1 2; y:3 4)");
    same(&mut db, &mut s, "![`.ns.t; (); 0b; enlist `y]", "`.ns.t");
    same(&mut db, &mut s, "cols .ns.t", "enlist `x");
    same(&mut db, &mut s, ".ns.t", "([]x:1 2)");

    eval(&mut db, &mut s, ".ns.t2:([]x:1 2; y:3 4; z:5 6)");
    same(&mut db, &mut s, "delete y from `.ns.t2", "`.ns.t2");
    same(&mut db, &mut s, "cols .ns.t2", "`x`z");

    // Functional and textual `delete` on namespace-qualified dictionaries remove keys.
    eval(&mut db, &mut s, ".ns.d:`a`b`c!1 2 3");
    same(&mut db, &mut s, "![`.ns.d; (); 0b; enlist `b]", "`.ns.d");
    same(&mut db, &mut s, ".ns.d", "`a`c!1 3");
    same(&mut db, &mut s, "delete a from `.ns.d", "`.ns.d");
    same(&mut db, &mut s, ".ns.d", "(enlist `c)!enlist 3");

    // Namespace variable deletion still works on `.ns` and `.`.
    eval(&mut db, &mut s, ".ns.v1:10; .ns.v2:20");
    same(&mut db, &mut s, "delete v1 from `.ns", "`.ns");
    same(&mut db, &mut s, "![`.ns; (); 0b; enlist `v2]", "`.ns");
    assert_eq!(err_kind(&mut db, &mut s, ".ns.v1"), ErrorKind::Name);
    assert_eq!(err_kind(&mut db, &mut s, ".ns.v2"), ErrorKind::Name);

    // Non-table / non-dict dotted binding signals `'type` instead of acting as a namespace.
    eval(&mut db, &mut s, ".ns.n:42");
    assert_eq!(err_kind(&mut db, &mut s, "delete a from `.ns.n"), ErrorKind::Type);
    assert_eq!(err_kind(&mut db, &mut s, "![`.ns.n; (); 0b; enlist `a]"), ErrorKind::Type);
}

#[test]
fn grouped_fast_aggregates_match_ordinary_aggregates_on_overflow_and_signed_zero() {
    let (mut db, mut s) = fresh();

    // Int `prd` overflow to `i64::MIN` narrows to `0Ni` (not `0i`), matching `{prd x}`.
    eval(&mut db, &mut s, "ti:([]g:1 1 1; x:2097152 2097152 2097152i)");
    same(&mut db, &mut s, "select prd x by g from ti", "select {prd x}x by g from ti");
    same(&mut db, &mut s, "exec prd x from ti", "0Ni");
    same(&mut db, &mut s, "value exec prd x by g from ti", "enlist 0Ni");

    // Float `min` and `max` preserve `-0.0` vs `+0.0` (visible via `1%` -> `-0w` vs `0w`).
    eval(&mut db, &mut s, "tf:([]g:`a`a`b`b; x:-0.0 0.0 0.0 -0.0)");
    same(&mut db, &mut s, "1%exec min x by g from tf", "1%exec {min x}x by g from tf");
    same(&mut db, &mut s, "1%exec max x by g from tf", "1%exec {max x}x by g from tf");
    same(&mut db, &mut s, "value 1%exec min x by g from tf", "-0w 0w");
    same(&mut db, &mut s, "value 1%exec max x by g from tf", "-0w 0w");

    // Real (`e`) signed zero also matches lambda form.
    eval(&mut db, &mut s, "te:([]g:`a`a`b`b; x:-0.0 0.0 0.0 -0.0e)");
    same(&mut db, &mut s, "1%exec min x by g from te", "1%exec {min x}x by g from te");
    same(&mut db, &mut s, "1%exec max x by g from te", "1%exec {max x}x by g from te");

    // Partitioned float sum aligns 8-lane accumulators with global row order.
    let host = TestHost::default();
    write_img(&host, "/hdb/2026.12.01/t/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.01/t/x", &floats_img(&[1e16, 1.0]));
    write_img(&host, "/hdb/2026.12.02/t/.d", &symbols_img(&["x"]));
    write_img(&host, "/hdb/2026.12.02/t/x", &floats_img(&[-1e16, 1.0]));
    let mut hdb = Database::with_host(Box::new(host));
    let mut hs = Session::default();
    eval(&mut hdb, &mut hs, "\\l /hdb");
    eval(&mut hdb, &mut hs, "mem:select from t");
    same(&mut hdb, &mut hs, "exec sum x from t", "exec sum x from mem");
}

#[test]
fn partitioned_first_and_last_project_whole_list_cells() {
    let (mut db, mut s) = fresh();
    for expr in [
        "`:/hdb/2026.01.01/t/ set ([]n:(1 2;3 4 5);d:([]a:1 2);g:1 2)",
        "`:/hdb/2026.01.02/t/ set ([]n:(6 7;8 9 10);d:([]a:3 4);g:1 2)",
        "\\l /hdb",
        "mem:select from t",
    ] {
        eval(&mut db, &mut s, expr);
    }
    for q in [
        "select first n from SRC",
        "select last n from SRC",
        "select first n,c:count i from SRC",
        "select[1] last n from SRC",
        "select first n by g from SRC",
        "select first n from SRC where g=2",
        "exec first n from SRC",
        "exec a:first n,b:last n from SRC",
    ] {
        same(
            &mut db,
            &mut s,
            &q.replace("SRC", "t"),
            &q.replace("SRC", "mem"),
        );
    }
    for (q, kind) in [
        ("select x:first n,y:last n from SRC", ErrorKind::Length),
        ("select first d from SRC", ErrorKind::Rank),
        ("select last d from SRC", ErrorKind::Rank),
    ] {
        for src in ["mem", "t"] {
            assert_eq!(err_kind(&mut db, &mut s, &q.replace("SRC", src)), kind);
        }
    }
}

#[test]
fn nested_table_aggregates_use_the_same_fallback_on_disk_as_in_memory() {
    let (mut db, mut s) = fresh();
    for expr in [
        "`:/hdb/2026.01.01/t/ set ([]n:([]a:1 2;b:3 4);g:1 2)",
        "`:/hdb/2026.01.02/t/ set ([]n:([]a:3 4;b:2 1);g:1 2)",
        "\\l /hdb",
        "mem:select from t",
    ] {
        eval(&mut db, &mut s, expr);
    }
    for op in ["min", "max", "avg", "sum", "prd"] {
        for clause in [
            "from SRC",
            "by g from SRC",
            "from SRC where g=1",
            "from SRC where g=2",
        ] {
            let query = format!("exec {op} n {clause}");
            same(
                &mut db,
                &mut s,
                &query.replace("SRC", "t"),
                &query.replace("SRC", "mem"),
            );
        }
    }
    for query in [
        "select avg n from SRC",
        "exec g wavg n from SRC",
        "exec n wsum g from SRC",
    ] {
        let expected = err_text(&mut db, &mut s, &query.replace("SRC", "mem"));
        assert_eq!(
            err_text(&mut db, &mut s, &query.replace("SRC", "t")),
            expected
        );
    }
}

#[test]
fn namespace_delete_preserves_cached_dependent_view() {
    let (mut db, mut s) = fresh();
    for stmt in ["vy:2", "vx::vy+100", "vz::vx*10"] {
        eval(&mut db, &mut s, stmt);
    }
    same(&mut db, &mut s, "vz", "1020");
    eval(&mut db, &mut s, "delete vx from `.");
    assert_eq!(err_text(&mut db, &mut s, "vx"), "vx");
    same(&mut db, &mut s, "vz", "1020");
}

#[test]
fn ft_applies_the_callback_once_and_restores_the_key_width() {
    let mut db = krustdb_engine::Database::new();
    let mut session = krustdb_engine::Session::default();
    let value = db.evaluate(&mut session,"n:0;t:([k:1 2 3]a:3 2 1);r:.Q.ft[{n+::1;select from x where a>1};t];(n=1)&r~([k:1 2]a:3 2)").unwrap();
    assert_eq!(value,krustdb_engine::Value::Bool(true));
    assert_eq!(db.evaluate(&mut session,".Q.ft[{update b:a*2 from x};([]a:1 2)]~([]a:1 2;b:2 4)").unwrap(),krustdb_engine::Value::Bool(true));
}

#[test]
fn symbol_foreign_keys_follow_the_current_keyed_table_and_survive_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("fk.log");
    let mut db = Database::new();
    let mut s = Session::default();
    db.open_log(&log, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "s:([k:`a`b`c]v:10 20 30);t:([]f:`s$`c`a`c)");
    same(&mut db, &mut s, "exec f.v from t", "30 10 30");
    same(&mut db, &mut s, ".Q.fk t`f", "`s");
    same(&mut db, &mut s, ".Q.fk t", "`");
    same(&mut db, &mut s, "fkeys t", "(enlist `f)!enlist `s");
    eval(&mut db, &mut s, "s:([k:`a`b`c]v:1 2 3)");
    same(&mut db, &mut s, "exec f.v from t where f=`c", "3 3");
    assert_eq!(db.evaluate(&mut s, "`t insert `missing").unwrap_err().text(), "cast");
    eval(&mut db, &mut s, r#"system"l""#);
    drop(db);
    let mut restored = Database::new();
    restored.open_log(&log, LogSync::Durable).unwrap();
    same(&mut restored, &mut s, "exec f.v from t", "3 1 3");
}

#[test]
fn urlhost_handles_symbol_domains_and_path_boundaries() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, r#"urls:`$("https://www.one/a";"http://two/";"https://www.one/b";"http:///";"not a URL";"http://one";"http://www./path";"http://two/a\nb";"")"#);
    same(&mut db, &mut s, ".krustdb.urlhost urls",
         r#"`$("one";"two";"one";"http:///";"not a URL";"http://one";"www.";"http://two/a\nb";"")"#);
    same(&mut db, &mut s, ".krustdb.urlhost urls 0", "`one");
    same(&mut db, &mut s, r#".krustdb.urlhost "http://www.example.test/abc""#, r#""example.test""#);
    same(&mut db, &mut s, ".krustdb.urlhost 0#urls", "0#urls");
    same(&mut db, &mut s, ".krustdb.urlhost 9001#urls", "9001#.krustdb.urlhost urls");
    assert_eq!(err_kind(&mut db, &mut s, ".krustdb.urlhost 42"), ErrorKind::Type);
}

#[test]
fn apply_on_unique_symbols_preserves_callback_input_and_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "calls:0;seen:();f:{calls::calls+1;seen::x;til count x}");
    same(&mut db, &mut s, ".Q.fu[f;`z`a`z``a`m]", "0 1 0 2 1 3");
    same(&mut db, &mut s, "(calls;seen)", "(1;`z`a``m)");
    same(&mut db, &mut s, ".Q.fu[f;`g#`b`a`b]", "0 1 0");
    same(&mut db, &mut s, "attr seen", "`u");
    same(&mut db, &mut s, ".Q.fu[f;0#`a`b]", "0#0j");
    same(&mut db, &mut s, "calls", "3");
    same(&mut db, &mut s, "type seen", "11h");
}

#[test]
fn q_vector_and_schema_helpers_preserve_order_types_and_callback_count() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "calls:0;f:{calls::calls+1;x+count x}");
    same(&mut db, &mut s, ".Q.fu[f;3 1 3 2 1]", "6 4 6 5 4");
    same(&mut db, &mut s, "calls", "1");
    db.configure_workers(3).unwrap();
    same(&mut db, &mut s, ".Q.fc[{x*2};til 7]", "2*til 7");
    eval(&mut db, &mut s, "v:`s#til 11");
    same(&mut db, &mut s, ".Q.fc[{x};v]", "til 11");
    same(&mut db, &mut s, "attr v", "`s");
    same(&mut db, &mut s, ".Q.fc[{x};`a`b`c`d`a]", "`a`b`c`d`a");
    same(&mut db, &mut s, ".Q.fc[{x*2};`long$()]", "`long$()");
    same(&mut db, &mut s, ".Q.ff[([]a:1 2);([]a:3 4 5;b:`k`l`m)]", "([]a:1 2;b:2#`)");
}

#[test]
fn append_assignment_fits_records_and_batches_to_the_target_table() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (setup, expected) in [
        ("t:([]a:1 2 3);t,:`a!4;t", "([]a:1 2 3 4)"),
        ("t:([]a:1 2;b:3 4);t,:5 6;t,:(7 8;9 10);t", "([]a:1 2 5 7 9;b:3 4 6 8 10)"),
        ("t:([]a:1 2;b:3 4);t,:([]b:6 7);t", "([]a:1 2 0N 0N;b:3 4 6 7)"),
        ("t:([k:enlist `a]v:enlist 1);t,:((`a;2);(`b;3));t", "([k:`a`b]v:2 3)"),
    ] {
        let got = db.evaluate(&mut s, setup).unwrap();
        assert_eq!(got, db.evaluate(&mut s, expected).unwrap(), "{setup}");
    }
    db.evaluate(&mut s, "t:([]a:1 2i;b:3 4f)").unwrap();
    assert_eq!(db.evaluate(&mut s, "t,:([]a:5 6f;b:7 8i)").unwrap_err().text(), "type");
    assert_eq!(db.evaluate(&mut s, "count t").unwrap(), Value::Long(2));
    assert_ne!(db.evaluate(&mut s, "type (([]a:1 2),`a!3)").unwrap(), Value::Short(98));
}

#[test]
fn update_projection_heads_are_evaluated_as_query_data() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]n:(1 2;3;4 5 6))");
    for query in [
        "update n:n,'0 from t",
        "eval parse \"update n:n,'0 from t\"",
        r#"![`t;();0b;(enlist `x)!enlist ("'";0)]"#,
    ] {
        assert_eq!(err_kind(&mut db, &mut s, query), ErrorKind::Type, "{query}");
        same(&mut db, &mut s, "t", "([]n:(1 2;3;4 5 6))");
    }
    eval(&mut db, &mut s, "f:{'x}");
    assert_eq!(db.evaluate(&mut s, "update x:f[`bad] from t").unwrap_err().to_string(), "bad");
    assert_eq!(db.evaluate(&mut s, "'0").unwrap_err().to_string(), "stype");
    same(&mut db, &mut s, "exec (n,'0) from t", "(1 2 0;3 0;4 5 6 0)");
}

#[test]
fn direct_partition_inputs_retain_order_prototypes_and_fallback_rows() {
    let host = TestHost::default();
    for date in ["2026.12.01", "2026.12.02"] {
        let path = format!("/hdb/{date}/t");
        write_img(&host, &format!("{path}/.d"), &symbols_img(&["x", "s"]));
        write_img(&host, &format!("{path}/x"), &longs_img(&[1, i64::MIN, 3]));
        write_img(&host, &format!("{path}/s"), &symbols_img(&["a", "b", "c"]));
    }
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\l /hdb");
    same(&mut db, &mut s, "exec sum x from t", "8");
    same(&mut db, &mut s, "exec count i from t", "6");
    same(&mut db, &mut s, "exec sum x from t where x>1", "6");
    same(&mut db, &mut s, "exec x wavg x from t", "2.5");
    // Unsupported symbol minimum falls back even after direct count i.
    assert_eq!(err_kind(&mut db, &mut s, "exec n:count i,m:min s from t"), ErrorKind::Type);
}

#[test]
fn delete_evaluates_each_filter_in_an_explicit_selection() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "c:0;t:([]a:`s#10 20 30 40;m:1011b;i:4 3 2 1)",
    );
    same(&mut db, &mut s, "delete from t where `s=attr a", "t[til 4]");
    same(&mut db, &mut s, "attr (delete from t where 0b)`a", "`");
    same(&mut db, &mut s, "delete from t where 1b", "0#t");
    same(&mut db, &mut s, "delete from t where m,i<3", "t[1 3]");
    same(
        &mut db,
        &mut s,
        "delete from t where 0b,{c+:1;x>0} a",
        "t[til 4]",
    );
    same(&mut db, &mut s, "c", "1");
    same(
        &mut db,
        &mut s,
        "kt:`a xkey t;delete from kt where {c+:1;x} m,{c+:1;x>0} i",
        "`a xkey t[0 1]",
    );
    same(&mut db, &mut s, "c", "3");
    same(
        &mut db,
        &mut s,
        "delete from t where 1111b,{c+:1;1b} a",
        "0#t",
    );
    same(&mut db, &mut s, "c", "4");
    for (pred, kind) in [
        ("101b", ErrorKind::Length),
        ("1111b,10b", ErrorKind::Length),
        ("0b,01b", ErrorKind::Length),
        ("0b,42", ErrorKind::Type),
        ("1", ErrorKind::Type),
    ] {
        assert_eq!(
            err_kind(&mut db, &mut s, &format!("delete from `t where {pred}")),
            kind
        );
        same(&mut db, &mut s, "t`a", "`s#10 20 30 40");
    }
}

#[test]
fn delete_predicates_fit_without_indexing_every_input_row() {
    for (pattern, predicate, expected) in [
        ("1b", "1b", "0"),
        ("1b", "0b", "1048576"),
        ("1b", "a", "0"),
        ("1b", "a,1b", "0"),
        ("1b", "1b,a,a", "0"),
        ("0b", "a", "1048576"),
        ("11111110b", "a", "131072"),
        ("01b", "a", "524288"),
        ("10000000b", "a", "917504"),
    ] {
        let query = format!("t:([]a:1048576#{pattern});count delete from t where {predicate}");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "8", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn unchanged_delete_results_separate_reference_counts_and_writes() {
    let (mut db, mut s) = fresh();
    for predicate in ["0b", "00000b", "0=count a", "0b,a>0"] {
        eval(
            &mut db,
            &mut s,
            &format!("t:([]a:til 5);u:delete from t where {predicate}"),
        );
        same(&mut db, &mut s, "(-16!t`a;-16!u`a)", "1 1i");
        same(&mut db, &mut s, "count delete from t where 1=-16!a", "0");
        let Value::Vector(Column::Longs(x)) = eval(&mut db, &mut s, "t`a") else {
            panic!()
        };
        let Value::Vector(Column::Longs(y)) = eval(&mut db, &mut s, "u`a") else {
            panic!()
        };
        assert_eq!(x.as_ptr(), y.as_ptr(), "{predicate}");
        eval(&mut db, &mut s, "u[0;`a]:55;t[1;`a]:44");
        same(&mut db, &mut s, "t`a", "0 44 2 3 4");
        same(&mut db, &mut s, "u`a", "55 1 2 3 4");
        assert_eq!(&*x, &[0, 1, 2, 3, 4]);
        assert_eq!(&*y, &[0, 1, 2, 3, 4]);
    }
}

#[test]
fn delete_whole_columns_fit_when_a_second_payload_would_exhaust_the_workspace() {
    for (predicate, expected) in [("1<count a", "0"), ("0=count a", "655360")] {
        let query = format!("t:([]a:til 655360);count delete from t where {predicate}");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "8", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn direct_filter_consumers_and_ordered_delete_preserve_selection_semantics() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]p:0N 1 4 0W 1;v:1 2 0N 5 6)");
    for compare in ["=", "<>", "<=", ">=", "<", ">"] {
        same(&mut db, &mut s, &format!("exec sum p from t where v{compare}2"),
            &format!("sum exec p from t where v{compare}2"));
    }
    for bound in ["v>7", "v=1", "v<5", "v>0N"] {
        same(&mut db, &mut s, &format!("exec last p from t where {bound}"),
            &format!("last exec p from t where {bound}"));
    }
    same(&mut db, &mut s, "exec from t where v<5", "t[2]");
    same(&mut db, &mut s, "exec from t where v>7", "t[9]");
    same(&mut db, &mut s, "delete from t where v>1,i<4", "t[0 2 4]");
    same(&mut db, &mut s, "delete from t", "0#t");
    same(&mut db, &mut s, "exec sum i from t where v>1", "8");
}

#[test]
fn streaming_direct_groups_agree_with_expression_fallback_and_survivor_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]s:`b`a`b`a`c`b;p:5 0N 0W 1 4 2;w:2 3 1 0 2 4)");
    same(&mut db, &mut s,
        "select n:count i,a:sum p,f:first p,l:last p,r:w wavg p by s from t where w>0",
        "select n:count i,a:sum 0+p,f:first p,l:last p,r:w wavg p by s from t where w>0");
    same(&mut db, &mut s, "exec sum p by s from t", "exec sum 0+p by s from t");
    same(&mut db, &mut s, "select by s from t", "select p:last p,w:last w by s from t");
}

#[test]
fn positive_prefix_grade_keeps_stable_ties_and_keyed_rows() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]a:til 103;b:103#0.0 -0.0 0n 2.0 1.0);u:`a xkey t");
    eval(&mut db, &mut s, "v:([]a:til 103;b:(til 103) div 10)");
    for sort in ["<b", ">b", "<a", ">a"] {
        same(&mut db, &mut s, &format!("select[7;{sort}] from v"),
            &format!("7 sublist select[{sort}] from v"));
    }
    for col in ["<b", ">b", ">a"] {
        for table in ["t", "u"] {
            same(&mut db, &mut s, &format!("select[7;{col}] from {table}"),
                &format!("7 sublist select[{col}] from {table}"));
        }
    }
}

#[test]
fn prepared_scope_dependencies_rebind_after_replacement_and_keep_virtual_indices() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]d:2001.02.03 2002.02.03;v:11 22)");
    same(&mut db, &mut s, "select y:d.year,n:i from t where v>15", "([]y:enlist 2002i;n:enlist 1)");
    same(&mut db, &mut s, "select first v,x:1 from t", "([]v:enlist 11;x:enlist 1)");
    assert_eq!(err_kind(&mut db, &mut s, "select x:1 from t"), ErrorKind::Rank);
    eval(&mut db, &mut s, "t:([]v:9 7;d:1998.05.01 1999.05.01)");
    same(&mut db, &mut s, "exec first d.year from t", "1998i");
}

#[test]
fn qsql_sort_uses_one_positional_permutation() {
    let query = "t:([]a:til 262144);u:select[>a] from t;(count u;first u`a;last u`a)";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "8", "-e", query])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"262144 262143 0\n");
}

#[test]
fn ordered_queries_use_grade_type_checks_and_stable_keyed_positions() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([id:`c`a`b`d]x:(\"bb\";\"aa\";\"aa\";\"cc\"))",
    );
    same(
        &mut db,
        &mut s,
        "exec id from select[<x] from t",
        "`a`b`c`d",
    );
    assert_eq!(
        err_kind(&mut db, &mut s, "select[<x] from ([]x:(1;`b))"),
        ErrorKind::Type
    );
}

#[test]
fn early_ordered_pages_fit_without_a_full_permutation() {
    for (query, expected) in [
        (
            "a:(select[15 10;>a] from t)`a;(first a;last a)",
            "1048560 1048551",
        ),
        ("count select[0 10;<a] from t", "10"),
        ("count select[0;>a] from t", "0"),
        ("count select[1048577 1;<a] from t", "0"),
    ] {
        let query = format!("t:([]a:til 1048576);{query}");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "12", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn late_ordered_pages_fit_without_a_full_permutation() {
    for (limit, expected) in [
        ("-10;>a", "9 8 7 6 5 4 3 2 1 0"),
        ("-3;<a", "1048573 1048574 1048575"),
        ("1048556 9;>a", "19 18 17 16 15 14 13 12 11"),
    ] {
        let query = format!("t:([]a:til 1048576);(select[{limit}] from t)`a");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "12", "-e", &query])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), expected);
    }
}

#[test]
fn ordered_tails_preserve_ties_across_the_selection_cutoff() {
    let (mut db, mut s) = fresh();
    for n in [79, 80, 81, 1024] {
        eval(
            &mut db,
            &mut s,
            &format!("r:til {n};t:([id:r]a:r mod 7;f:{n}#0n 0.0 -0.0 1.0;s:{n}#`z`b`a)"),
        );
        for by in ["<a", ">a", "<f", ">f", "<s", ">s"] {
            for limit in ["-1", "-9", "-10", "-11", "-16"] {
                same(
                    &mut db,
                    &mut s,
                    &format!("select[{limit};{by}] from t"),
                    &format!("{limit} sublist select[{by}] from t"),
                );
            }
            let page = format!("{} 5", n - 10);
            same(
                &mut db,
                &mut s,
                &format!("select[{page};{by}] from t"),
                &format!("{page} sublist select[{by}] from t"),
            );
        }
    }
}

#[test]
fn narrow_windows_of_wide_ordered_results_only_copy_requested_rows() {
    let setup = "x:til 262144;t:([]a:x;b:x;c:x;d:x;e:x;f:x);";
    for (query, expected) in [
        ("(select[-10;>a] from t)`f", "9 8 7 6 5 4 3 2 1 0"),
        ("t:`f xkey t;(key select[-3;>a] from t)`f", "2 1 0"),
        (
            "u:(select[512 32;>a] from t)`e;(count u;first u;last u)",
            "32 261631 261600",
        ),
        ("type (select[0;<a] from t)`c", "7h"),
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
fn ordered_windows_match_sublist_for_keyed_and_unkeyed_results() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "d:`b`a;t:([]a:`s#til 25;x:25#0n 0.0 -0.0 1.0;v:`d$25#`a`b);u:`a xkey t",
    );
    for src in ["t", "u"] {
        for limit in ["-3i", "2 -1", "-3 4", "0 0", "7 13", "24 4", "30 2", "0W"] {
            for sort in ["<x", ">x", "<v", ">a"] {
                same(
                    &mut db,
                    &mut s,
                    &format!("select[{limit};{sort}] from {src}"),
                    &format!("{limit} sublist select[{sort}] from {src}"),
                );
            }
        }
    }
    assert_eq!(
        err_text(&mut db, &mut s, "select[1 0N;<missing] from t"),
        "missing"
    );
    assert_eq!(
        err_kind(&mut db, &mut s, "select[1 0N;<x] from t"),
        ErrorKind::Type
    );
}

#[test]
fn full_grade_prefix_matches_sort_then_sublist_across_the_selection_cutoff() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "t:([]a:`s#til 25;b:25#0.0 -0.0 0n 2.0 1.0;s:25#`z`a`b);u:`a xkey t");
    eval(&mut db, &mut s, "v:([]a:til 25;b:25#(0;1;`z;0;2))");
    for k in -2..=26 {
        for (table, order) in [("t", "<b"), ("t", ">b"), ("t", "<s"), ("u", ">b"), ("v", "<a")] {
            same(&mut db, &mut s, &format!("select[{k};{order}] from {table}"),
                &format!("{k} sublist select[{order}] from {table}"));
        }
        same(&mut db, &mut s, &format!("?[t;();0b;();{k};(iasc;`b)]"),
            &format!("{k} sublist select[<b] from t"));
    }
    same(&mut db, &mut s, "attr (select[4;>b] from t)`a", "`");
    same(&mut db, &mut s, "select[3 4;>b] from t", "3 4 sublist select[>b] from t");
    let err = db.evaluate(&mut s, "select[4;>absent] from t").unwrap_err();
    assert_eq!(err.to_string(), "absent");
}

#[test]
fn full_mask_updates_only_build_indices_for_columns_that_need_them() {
    let setup = "t:([]a:til 1048576;m:1048576#1b)";
    for query in [
        "sum (update a:1 from t where m)`a",
        "sum (update y:1 from t where 1b,m)`y",
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "20", "-e", &format!("{setup};{query}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(output.stdout, b"1048576\n");
    }
}

#[test]
fn full_mask_updates_rebind_enums_before_subsequent_phrases() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "dom:`A`B`C;other:`C`A`B;v:`other$`C`A`B`A;t:([]e:`dom$`B`B`A`C;p:1 2 3 4;keep:1111b)",
    );
    eval(
        &mut db,
        &mut s,
        "u:update e:v,p:p+1,r:p+1 from t where keep",
    );
    same(&mut db, &mut s, "key u`e", "`dom");
    same(&mut db, &mut s, "`long$u`e", "2 0 1 0");
    same(&mut db, &mut s, "u`r", "3 4 5 6");
    assert_eq!(
        err_text(&mut db, &mut s, "update p:9,e:`C`B`A`X from `t where keep"),
        "cast"
    );
    same(&mut db, &mut s, "`long$t`e", "1 1 0 2");
    same(&mut db, &mut s, "t`p", "1 2 3 4");
}

#[test]
fn all_matching_groups_keep_filter_semantics_without_a_row_list() {
    let query = "t:([]a:til 1048576;m:1048576#1b;g:1048576#0 1 2 3);sum (value select y:sum a by g from t where m)`y";
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "22", "-e", query])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"549755289600\n");

    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:10 20 30 40;g:`s#0 0 1 1);seen:();f:{seen,:attr x;x}",
    );
    eval(
        &mut db,
        &mut s,
        "u:select y:sum a,j:last i by k:f g from t where 1111b",
    );
    same(&mut db, &mut s, "seen", "enlist `");
    same(&mut db, &mut s, "value u", "([]y:30 70;j:1 3)");
}

#[test]
fn full_predicates_need_neither_an_identity_list_nor_a_second_owned_payload() {
    let setup = "t:([]a:til 1048576;m:1048576#1b)";
    for query in [
        "sum exec a from t where m",
        "sum (select from t where 1b)`a",
        "sum (select a from t where 1b,m,1b)`a",
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "12", "-e", &format!("{setup};{query}")])
            .output()
            .unwrap();
        assert!(output.status.success(), "{query}: {output:?}");
        assert_eq!(output.stdout, b"549755289600\n");
    }
}

#[test]
fn matching_every_row_still_gathers_before_the_next_filter() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:`s#10 20 30 40;b:2 4 6 8);seen:();f:{seen,:attr x;x>10}",
    );
    for keep in ["1b", "1111b", "1b,1111b"] {
        let expr = format!("seen:();u:select a,b,j:i from t where {keep},f a");
        eval(&mut db, &mut s, &expr);
        same(&mut db, &mut s, "seen", "enlist `");
        same(&mut db, &mut s, "u", "([]a:20 30 40;b:4 6 8;j:1 2 3)");
        eval(&mut db, &mut s, &format!("v:select from t where {keep}"));
        same(&mut db, &mut s, "attr v`a", "`");
        same(&mut db, &mut s, "(-16!t`b;-16!v`b)", "1 1i");
        eval(&mut db, &mut s, "update b:0 from `v where i<1");
        same(&mut db, &mut s, "t`b", "2 4 6 8");
    }
}

#[test]
fn first_mask_retains_explicit_selection_semantics_and_filter_order() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "c:0;t:([]x:`s#10 20 30 40;m:1011b)");
    same(&mut db, &mut s, "exec attr x from t", "`s");
    for mask in ["1b", "1111b", "0b", "0000b"] {
        same(
            &mut db,
            &mut s,
            &format!("exec attr x from t where {mask}"),
            "`",
        );
    }
    same(
        &mut db,
        &mut s,
        "exec i from t where {c+:1;x} m,{c+:1;x>0} i",
        "2 3",
    );
    same(&mut db, &mut s, "c", "2");
    same(
        &mut db,
        &mut s,
        "exec i from t where 0b,{c+:1;x>0} x",
        "`long$()",
    );
    same(&mut db, &mut s, "c", "3");
    same(
        &mut db,
        &mut s,
        "(update x:x+i from t where {c+:1;x} m,{c+:1;x>0} i)`x",
        "10 20 32 43",
    );
    same(&mut db, &mut s, "c", "5");
    same(&mut db, &mut s, "?[t;enlist (=;`m;1b);();`i]", "0 2 3");
    for op in ["exec i", "select x", "update x:x+1"] {
        for (mask, kind) in [
            ("01b", ErrorKind::Length),
            ("0b,1", ErrorKind::Type),
            ("m,1011b", ErrorKind::Length),
            ("m,42", ErrorKind::Type),
        ] {
            assert_eq!(
                err_kind(&mut db, &mut s, &format!("{op} from t where {mask}")),
                kind
            );
        }
    }
}

#[test]
fn direct_groups_keep_both_endpoints_for_scattered_filtered_rows() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]a:3 1 3 2 1 3 2 2 1;b:0 1 1 1 1 1 1 0 1;v:til 9)",
    );
    for (select, expected) in [
        ("f:first v", "1 3 2"),
        ("f:last v", "8 6 5"),
        ("f:sum v", "13 9 7"),
        ("f:count i", "3 2 2"),
    ] {
        let query = format!("(value select {select} by a from t where b=1)`f");
        same(&mut db, &mut s, &query, expected);
    }
    same(
        &mut db,
        &mut s,
        "select by a from t where b=1",
        "select b:last b,v:last v by a from t where b=1",
    );
    same(
        &mut db,
        &mut s,
        "select f:first v,l:last v,n:count v,s:sum v by a,b from t",
        "select f:first v,l:last v,n:count v,s:sum 0+v by a,b from t",
    );
}

#[test]
fn filtered_single_key_folds_and_callbacks_keep_sorted_keys_and_member_order() {
    let (mut db, mut s) = fresh();
    for (keys, sorted) in [
        (
            "4294967296 0N 0 4294967296 0 0N 4294967296 0W -0W 0",
            "`s#0N -0W 0 4294967296 0W",
        ),
        ("`z``bb`z`bb``z`zz`a`bb", "`s#``a`bb`z`zz"),
    ] {
        eval(&mut db, &mut s, &format!("t:([]g:{keys};v:til 10)"));
        eval(
            &mut db,
            &mut s,
            "r:select f:first v,l:last v,s:sum v by g from t where i>0",
        );
        same(&mut db, &mut s, "(key r)`g", sorted);
        same(&mut db, &mut s, "(value r)`f", "1 8 2 3 7");
        same(&mut db, &mut s, "(value r)`l", "5 8 9 6 7");
        same(&mut db, &mut s, "(value r)`s", "6 8 15 9 7");
        eval(&mut db, &mut s, "seen:0#0 1;f:{seen,:first x;sum x}");
        same(
            &mut db,
            &mut s,
            "select f:first v,l:last v,s:f v by g from t where i>0",
            "r",
        );
        same(&mut db, &mut s, "seen", "1 8 2 3 7");
    }
}

#[test]
fn direct_long_groups_match_ordered_folds_for_nulls_infinities_and_overflow() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "t:([]g:0 1 2 3 4 0 1 2 3 4 1 1;v:0N 0W -0W 0W 0 0N 1 -1 0W 0N 2 0N)",
    );
    for op in ["sum", "prd", "min", "max"] {
        let query = format!("(value select a:{op} v by g from t)`a");
        let expected = format!("({op} 0N 0N;{op} 0W 1 2 0N;{op} -0W -1;{op} 0W 0W;{op} 0 0N)");
        same(&mut db, &mut s, &query, &expected);
    }
    let mut rng = fastrand::Rng::with_seed(77351);
    let alphabet = ["0N", "0W", "-0W", "0", "1", "-1", "3", "10000007"];
    for n in [2, 8, 63, 128, 513] {
        let field = (0..n)
            .map(|_| alphabet[rng.usize(..alphabet.len())])
            .collect::<Vec<_>>()
            .join(" ");
        let keys = (0..n)
            .map(|_| rng.u8(0..17).to_string())
            .collect::<Vec<_>>()
            .join(" ");
        eval(&mut db, &mut s, &format!("t:([]g:{keys};v:{field})"));
        same(
            &mut db,
            &mut s,
            "select s:sum v,p:prd v,l:min v,h:max v by g from t where i>0",
            "select s:sum v,p:prd 0+v,l:min v,h:max v by g from t where i>0",
        );
    }
}

#[test]
fn direct_long_groups_store_one_integer_per_result() {
    let dir = tempfile::tempdir().unwrap();
    let query = "x:til 32768;t:([]g:x;v:x);r:value select l:min v,h:max v,p:prd v,s:sum v by g from t;(sum r`l;sum r`h;sum r`p;sum r`s)";
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path())
        .args(["-w", "8", "-e", query])
        .output()
        .unwrap();
    assert!(result.status.success(), "{query}: {result:?}");
    assert_eq!(result.stdout, b"536854528 536854528 536854528 536854528\n");
}

#[test]
fn many_distinct_direct_groups_fit_without_a_vector_per_hash() {
    let dir = tempfile::tempdir().unwrap();
    for expr in ["sum v", "first v", "f:first v,l:last v"] {
        let query = format!("x:til 65536;t:([]a:x;v:x;p:`float$x);count select {expr} by a from t");
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(["-w", "8", "-e", &query])
            .output()
            .unwrap();
        assert!(result.status.success(), "{query}: {result:?}");
        assert_eq!(result.stdout, b"65536\n", "{query}");
    }
}

#[test]
fn table_buckets_scale_with_distinct_keys_in_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    for (n, expression) in [
        (1000000, "count distinct t"),
        (1000000, "count select distinct a,b from t"),
        (131072, "count group t"),
        (131072, "count select b by a from t"),
    ] {
        let query = format!("x:{n}#10b;t:([]a:x;b:x);{expression}");
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(["-w", "8", "-e", &query])
            .output()
            .unwrap();
        assert!(result.status.success(), "{query}: {result:?}");
        assert_eq!(result.stdout, b"2\n", "{query}");
    }
}

#[test]
fn sparse_projection_uses_a_workspace_smaller_than_all_row_positions() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let result = run(&[
        "-w",
        "8",
        "-e",
        "x:11b,999998#0b;t:([]a:x;m:x);sum (select a from t where m)`a",
    ]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"2i\n");
    #[cfg(unix)]
    {
        let created = run(&["-e", "`:x set til 1000000"]);
        assert!(created.status.success(), "{created:?}");
        let mapped = run(&[
            "-w",
            "8",
            "-e",
            "x:get `:x;t:([]a:x;m:x<2);sum (select a from t where m)`a",
        ]);
        assert!(mapped.status.success(), "{mapped:?}");
        assert_eq!(mapped.stdout, b"1\n");
    }
}

#[test]
fn compact_descending_groups_keep_short_lists_ties_and_filtered_positions() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, r#"n:150001;t:([] g:"i"$(til n)mod 11;v:n#0n 1 -0.0 5 12 12 0w -0w;keep:n#11010b);f:{[y;k](k&count y)#desc y}"#);
    for k in [1, 2, 5, 16, 17] {
        for filter in ["", " where not null v", " where keep", " where i<3"] {
            same(&mut db, &mut s,
                &format!("select b:({k}&count v)#desc v by g from t{filter}"),
                &format!("select b:f[v;{k}] by g from t{filter}"));
        }
    }
    eval(&mut db, &mut s, "u:([]g:300#`b`a`a;v:300#0n 0.0 -0.0)");
    same(&mut db, &mut s, "exec (3&count v)#desc v by g from u", "exec f[v;3] by g from u");
    same(&mut db, &mut s, "select b:(4&count v)#desc v by g from u where i<3",
        "select b:f[v;4] by g from u where i<3");
    // A plain take pads short groups and cannot use bounded selection.
    same(&mut db, &mut s, "select b:4#desc v by g from u where i<3",
        "select b:{4#desc x} v by g from u where i<3");
}
