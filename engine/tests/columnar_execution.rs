//! Differential checks for the q columnar paths. The extra predicate uses
//! virtual i to keep the reference on the general evaluation path.
use krustdb_engine::{Builtin, Column, Database, Session, Sym, Table, Value};
use std::sync::Arc;

fn query(db: &mut Database, s: &mut Session, src: &str) -> Value {
    db.evaluate(s, src).unwrap_or_else(|e| panic!("{src}: {e}"))
}

fn bind(db: &mut Database, s: &mut Session, keys: Column, values: Vec<i64>) {
    let table = Table::new(vec![
        ("id".into(), keys), ("qty".into(), Column::Longs(values.into())),
    ]).unwrap();
    db.apply(s, &Value::Function(Builtin::Set), vec![
        Value::Symbol(Sym::new("t")), Value::Table(Arc::new(table)),
    ]).unwrap();
}

fn same(db: &mut Database, s: &mut Session, a: &str, b: &str) {
    let got = query(db, s, a);
    let expected = query(db, s, b);
    assert!(got.identical(&expected), "{a} differs from {b}");
}

#[test]
fn group_sum_and_count_handle_outliers_and_integer_edges() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 262_167;
    let values: Vec<_> = (0..n).map(|i| [i64::MIN, 7, i64::MAX, i64::MIN + 1, -2][i % 5]).collect();
    for base in [i64::MIN, -309, i64::MAX - 96] {
        let mut keys: Vec<_> = (0..n).map(|i| base + (i % 97) as i64).collect();
        for outlier in [false, true] {
            if outlier {
                keys[n - 1] = if base < 0 { i64::MAX } else { i64::MIN };
            }
            let col = Column::Longs(keys.clone().into());
            bind(&mut db, &mut s, col, values.clone());
            check_groups(&mut db, &mut s);
        }
    }
    let keys = Column::Ints((0..n).map(|i| i32::MIN + (i % 53) as i32).collect());
    bind(&mut db, &mut s, keys, values);
    check_groups(&mut db, &mut s);
}

fn check_groups(db: &mut Database, s: &mut Session) {
    // Two aggregates force the ordinary general group state. Check the key
    // table before projecting to keep its original sorted attributes.
    query(db, s, "both:select vol:sum qty,nr:count i by id from t");
    for (name, agg) in [("vol", "sum qty"), ("nr", "count i")] {
        query(db, s, &format!("one:select {name}:{agg} by id from t"));
        same(db, s, "key one", "key both");
        same(db, s, &format!("(value one)`{name}"), &format!("(value both)`{name}"));
    }
}

#[test]
fn equality_sum_covers_sparse_dense_and_null_payloads() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for n in [0usize, 1, 7, 8, 9, 16, 127, 262_157] {
        let values: Vec<i64> = (0..n).map(|i| [i64::MIN, i64::MAX, 5, -8][i % 4]).collect();
        for period in [1usize, 2, 101] {
            let keys = Column::Longs((0..n).map(|i| (i % period) as i64).collect());
            bind(&mut db, &mut s, keys, values.clone());
            for k in [0, 1, 100, 101] {
                let src = format!("exec sum qty from t where id={k}");
                same(&mut db, &mut s, &src, &format!("{src},(0*i)=0"));
            }
        }
    }
}

#[test]
fn repeated_scans_keep_full_width_semantics_across_edits() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 262_165;
    let values: Vec<_> = (0..n).map(|i| (i % 256) as i64).collect();
    let total = values.iter().sum::<i64>();
    let keys = Column::Longs((0..n).map(|i| (i % 100) as i64).collect());
    bind(&mut db, &mut s, keys, values.clone());
    for _ in 0..4 {
        assert_eq!(query(&mut db, &mut s, "exec sum qty from t"), Value::Long(total));
        assert_eq!(query(&mut db, &mut s, "sum t`qty"), Value::Long(total));
        for k in [-1, 0, 1, 99, 100, 256] {
            let expected: i64 = values.iter().enumerate()
                .filter(|(i, _)| (i % 100) as i64 == k).map(|(_, &v)| v).sum();
            assert_eq!(query(&mut db, &mut s, &format!("exec sum qty from t where id={k}")), Value::Long(expected));
        }
    }
    query(&mut db, &mut s, "old:t;t:update qty:1000000 from t where id=1");
    for _ in 0..3 {
        assert_eq!(query(&mut db, &mut s, "exec sum qty from old"), Value::Long(total));
        let updated = (1..n).step_by(100).count() as i64 * 1_000_000;
        assert_eq!(query(&mut db, &mut s, "exec sum qty from t where id=1"), Value::Long(updated));
    }
}

#[test]
fn scalar_bounds_follow_scope_and_change_on_every_invocation() {
    let (mut db, mut s) = (Database::new(), Session::default());
    query(&mut db, &mut s, "t:([]id:0N -1 0 1 2 2147483647 0W;qty:1 2 3 4 5 6 7);bound:1");
    for bound in ["0Ni", "0Wi", "-0Wi", "0i", "0h", "-1", "0W", "0N", "2"] {
        query(&mut db, &mut s, &format!("bound:{bound}"));
        for predicate in ["id>bound", "id<=bound", "bound=id", "id<>bound"] {
            for projection in ["id,qty", "sum qty", "sum qty by id"] {
                let src = format!("select {projection} from t where {predicate}");
                same(&mut db, &mut s, &src, &format!("{src},(0*i)=0"));
            }
        }
    }
    same(&mut db, &mut s, "{[bound] exec sum qty from t where id>bound}[0]", "exec sum qty from t where id>0");
    same(&mut db, &mut s, "{[id] exec sum qty from t where id>0}[100]", "exec sum qty from t where id>0");
    query(&mut db, &mut s, "bound:1;derived::bound+1");
    same(&mut db, &mut s, "exec sum qty from t where id>derived", "exec sum qty from t where id>2");
    query(&mut db, &mut s, "bound:-1");
    same(&mut db, &mut s, "exec sum qty from t where id>derived", "exec sum qty from t where id>0");
}

#[test]
fn filtered_pages_match_full_gathers_including_ties_and_attributes() {
    let (mut db, mut s) = (Database::new(), Session::default());
    query(&mut db, &mut s, "n:5003;t:([]id:til n;qty:n#0N 1 2 2 3 3 4;px:n#0n -0.0 0.0 0w -0w 3.0;s:n#`b`a`a`z);k:1!t");
    for (table, cols, order) in [
        ("t", "", ">qty"), ("k", "", "<qty"), ("t", "id,p:qty", "<p"),
        ("t", "id,px", ">px"), ("t", "id,s", "<s"), ("t", "id,qty", ""),
    ] {
        for lim in ["10", "7 23", "-12", "0", "0 0"] {
            for filter in ["qty>=1", "qty>7", "id<7"] {
                let spec = if order.is_empty() { lim.to_owned() } else { format!("{lim};{order}") };
                let sort = if order.is_empty() { String::new() } else { format!("[{order}]") };
                let body = format!("{cols} from {table} where {filter}");
                let actual = format!("select[{spec}] {body}");
                let expected = format!("{lim} sublist select{sort} {body}");
                same(&mut db, &mut s, &actual, &expected);
            }
        }
    }
    query(&mut db, &mut s, "t:([]id:`s#til 1000;a:1000#(1;2;`z))");
    same(&mut db, &mut s, "select[2] from t where id>=6", "2 sublist select from t where id>=6");
    same(&mut db, &mut s, "select[7] id from t where id>=6", "7 sublist select id from t where id>=6");
    assert!(db.evaluate(&mut s, "select[0;>missing] id from t where id>=6").is_err());
}

#[test]
fn filtered_top_pages_fit_under_a_small_workspace_cap() {
    for order in ["10", "10;>qty"] {
        let expr = format!("v:til 1000000;u:(v*48271) mod 1000;w:([]id:v;qty:u;a:v;b:u;c:v;d:u;e:v;f:u);count select[{order}] from w where qty>499");
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "32", "-e", &expr]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "10");
    }
}

#[test]
fn parallel_page_merges_use_the_source_order_for_equal_scores() {
    let (mut db, mut s) = (Database::new(), Session::default());
    query(&mut db, &mut s, "t:([]id:til 262167;qty:262167#1 0 1 1)");
    for (window, sort) in [("4 11", ">qty"), ("-17", "<qty")] {
        same(&mut db, &mut s, &format!("select[{window};{sort}] from t where qty>0"),
            &format!("{window} sublist select[{sort}] from t where qty>0"));
    }
}

#[test]
fn interval_fusion_respects_bounds_and_column_identity() {
    let (mut db, mut s) = (Database::new(), Session::default());
    query(&mut db, &mut s, "t:([]a:0N -0W -1 0 1 0W;b:0W 1 -1 0N 0 -0W;qty:1 2 4 8 16 32)");
    for filter in ["a within -0W 0W", "a within 1 -1", "a>=0N,a<=0W", "a>0W,a<0N",
                   "a<1,a>=-1", "a>0N,a<0W", "a>=0,b<=0", "a>-1,b<1"] {
        let src = format!("exec sum qty from t where {filter}");
        same(&mut db, &mut s, &src, &format!("{src},(0*i)=0"));
    }
}

#[test]
fn compact_groups_merge_rare_keys_and_fall_back_when_the_spill_fills() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 300_003;
    for extra in [1, 16, 17, 100] {
        let mut ids: Vec<_> = (0..n).map(|i| (i % 43) as i64).collect();
        for i in (0..n).step_by(4096) {
            ids[i] = i64::MIN;
            ids[i + 1] = i64::MAX;
        }
        for i in 0..extra {
            ids[n - 2 - i] = 100_000 + i as i64;
        }
        let vals = (0..n).map(|i| if i % 17 == 0 { i64::MIN } else { i as i64 }).collect();
        bind(&mut db, &mut s, Column::Longs(ids.into()), vals);
        check_groups(&mut db, &mut s);
    }
}

#[test]
fn sparse_sampling_is_only_a_strategy_hint() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for hits in [0, 8, 9, 256] {
        let n = 65_549;
        let mut keys = vec![1; n];
        keys[hits..256].fill(0);
        let mut values = vec![2; n];
        values[n - 1] = i64::MIN;
        bind(&mut db, &mut s, Column::Longs(keys.into()), values);
        assert_eq!(query(&mut db, &mut s, "exec sum qty from t where id=1"),
            Value::Long((n - 257 + hits) as i64 * 2));
    }
}

#[test]
fn packed_products_preserve_wrapping_null_and_tail_rules_in_either_order() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 262_167;
    let a: Vec<i64> = (0..n).map(|i| [0, 1, 2, 255, 3, 254][i % 6]).collect();
    let b: Vec<i64> = (0..n).map(|i| [i64::MIN, i64::MAX, 1 << 62, -5, -1][i % 5]).collect();
    let total = a.iter().zip(&b).fold(0i64, |sum, (&x, &y)| {
        let p = x.wrapping_mul(y);
        if y == i64::MIN || p == i64::MIN { sum } else { sum.wrapping_add(p) }
    });
    bind(&mut db, &mut s, Column::Longs(a.into()), b);
    for _ in 0..3 {
        for src in ["exec sum id*qty from t", "exec sum qty*id from t"] {
            assert_eq!(query(&mut db, &mut s, src), Value::Long(total));
        }
    }
}

#[test]
fn packed_sums_keep_zero_groups_and_byte_boundaries() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for n in [262_143, 262_144, 262_153, 1_048_579] {
        let keys: Vec<i64> = (0..n).map(|i| if i % 29 == 0 { 255 } else { (i % 3) as i64 }).collect();
        let values: Vec<i64> = keys.iter().map(|&key| if key == 255 { 0 } else { 255 }).collect();
        let mut groups = vec![0i64; 4];
        for (&k, &v) in keys.iter().zip(&values) {
            groups[if k == 255 { 3 } else { k as usize }] += v;
        }
        bind(&mut db, &mut s, Column::Longs(keys.into()), values);
        for _ in 0..4 {
            same(&mut db, &mut s, "(key select sum qty by id from t)`id", "`s#0 1 2 255");
            let got = query(&mut db, &mut s, "(value select sum qty by id from t)`qty");
            assert!(got.identical(&Value::Vector(Column::Longs(groups.clone().into()))));
            for k in [-1, 0, 1, 2, 254, 255, 256] {
                let expected = if (0..3).contains(&k) { groups[k as usize] } else { 0 };
                let q = format!("exec sum qty from t where id={k}");
                assert_eq!(query(&mut db, &mut s, &q), Value::Long(expected));
            }
        }
    }
}

#[test]
fn byte_products_preserve_tails_wide_fallback_and_copy_on_write() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 262_401;
    for last in [0, 255, 256, 65_536, -1, i64::MIN, i64::MAX, 1 << 62, 65_535] {
        let keys = vec![255i64; n];
        let mut prices = vec![if last == 255 { 255 } else { 65_535 }; n];
        prices[n - 1] = last;
        let sum = prices.iter().fold(0i64, |total, &x| {
            let p = x.wrapping_mul(255);
            total.wrapping_add(if p == i64::MIN { 0 } else { p })
        });
        bind(&mut db, &mut s, Column::Longs(keys.into()), prices);
        for _ in 0..3 {
            for q in ["exec sum qty*id from t", "exec sum id*qty from t"] {
                assert_eq!(query(&mut db, &mut s, q), Value::Long(sum), "{q}, last={last}");
            }
        }
    }
    query(&mut db, &mut s, "old:t;t:update qty:1 from t where id=255");
    for _ in 0..3 {
        assert_eq!(query(&mut db, &mut s, "exec sum id*qty from old"), Value::Long(255 * 65_535 * n as i64));
        assert_eq!(query(&mut db, &mut s, "exec sum id*qty from t"), Value::Long(255 * n as i64));
    }
}

#[test]
fn biased_scans_preserve_null_order_cancellation_and_mutation() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 262_163;
    let keys: Vec<_> = (0..n).map(|i| [i64::MIN, -127, -1, 0, 1, 127][i % 6]).collect();
    let mut values: Vec<_> = (0..n).map(|i| [i64::MIN, 127, -127, 0, -1, 1][i % 6]).collect();
    for last in [0, -128, 128, i64::MIN] {
        values[n - 1] = last;
        bind(&mut db, &mut s, Column::Longs(keys.clone().into()), values.clone());
        for _ in 0..3 {
            check_groups(&mut db, &mut s);
            for key in ["0N", "-128", "-127", "0", "127", "128"] {
                let src = format!("exec sum qty from t where id={key}");
                same(&mut db, &mut s, &src, &format!("{src},(0*i)=0"));
            }
            let total = values.iter().copied().filter(|&v| v != i64::MIN).sum::<i64>();
            assert_eq!(query(&mut db, &mut s, "sum t`qty"), Value::Long(total));
        }
        query(&mut db, &mut s, "old:t;t:update qty:1000 from t where id=-127");
        same(&mut db, &mut s, "sum t`qty", "exec sum qty from t where (0*i)=0");
        same(&mut db, &mut s, "sum old`qty", "exec sum qty from old where (0*i)=0");
    }
}

#[test]
fn large_domains_preserve_empty_bins_zeros_and_late_outliers() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let n = 524_303;
    for domain in [10_000, 100_000] {
        let mut keys: Vec<_> = (0..n).map(|i| (i % domain) as i64).collect();
        let qty: Vec<_> = (0..n).map(|i| (i % 10) as i64).collect();
        for last in [0, -1, 262_144, i64::MIN] {
            keys[n - 1] = last;
            bind(&mut db, &mut s, Column::Longs(keys.clone().into()), qty.clone());
            query(&mut db, &mut s, "select sum qty by id from t");
            check_groups(&mut db, &mut s);
        }
    }
    // Intern in reverse lexical order, retaining a gap and the null symbol.
    let symbols: Vec<_> = (0..500).rev().map(|i| Sym::new(&format!("k{i}"))).collect();
    let keys = (0..n).map(|i| if i % 37 == 0 { Sym::new("") } else { symbols[i % 249 * 2] });
    bind(&mut db, &mut s, Column::Symbols(keys.collect()), (0..n).map(|i| (i % 3) as i64).collect());
    query(&mut db, &mut s, "select sum qty by id from t");
    check_groups(&mut db, &mut s);
    same(&mut db, &mut s, "select sum qty by id from t where qty>0",
        "select sum qty by id from (select from t where qty>0)");
}

#[test]
fn symbol_sums_keep_zero_groups_across_workers_and_mixed_run_boundaries() {
    let (mut db, mut session) = (Database::new(), Session::default());
    let n = 524_317;
    let symbols: Vec<_> = (0..257).rev().map(|i| Sym::new(&format!("instrument{i}"))).collect();
    for clustered in [false, true] {
        let mut keys: Vec<_> = (0..n).map(|i| {
            let index = if clustered { i / 131 } else { i };
            symbols[2 * (index % 125)]
        }).collect();
        let mut qtys: Vec<i64> = (0..n).map(|i| [1, 0, i64::MIN, -1, 17][i % 5]).collect();
        // The first 32 keys remain identical in the clustered case. The
        // first 64-key block, later full blocks and final tail are mixed.
        for (i, key, value) in [
            (32, symbols[249], i64::MIN), (33, symbols[251], 0),
            (63, symbols[253], 9), (n - 1, symbols[253], -9),
            (64, symbols[255], i64::MAX), (65, symbols[255], 1),
            (129, Sym::new(""), -4), (n - 2, Sym::new(""), 4),
        ] {
            keys[i] = key;
            qtys[i] = value;
        }
        bind(&mut db, &mut session, Column::Symbols(keys.into()), qtys);
        for _ in 0..2 {
            check_groups(&mut db, &mut session);
        }
        same(&mut db, &mut session, "select sum qty by id from t where qty>0",
            "select sum qty by id from (select from t where qty>0)");
        // A new payload must be reduced afresh. A changed key must not
        // reuse the previous key order, even while an alias stays live.
        query(&mut db, &mut session, "old:t;t:update qty:qty+2 from t");
        check_groups(&mut db, &mut session);
        query(&mut db, &mut session, "t:update id:`newSymbol from t where i=64");
        check_groups(&mut db, &mut session);
        query(&mut db, &mut session, "t:old");
        check_groups(&mut db, &mut session);
    }
}
