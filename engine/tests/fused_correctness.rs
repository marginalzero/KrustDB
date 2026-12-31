//! Run the same predicates through projection, aggregation and grouping.
//! An expression involving the virtual row number forces general evaluation.
use krustdb_engine::{Attr, Builtin, Column, Database, Items, Session, Sym, Table, TestHost, Value};
use std::sync::Arc;

fn eval(db: &mut Database, s: &mut Session, q: &str) -> Value {
    db.evaluate(s, q).unwrap_or_else(|e| panic!("{q}: {e}"))
}

fn bind(db: &mut Database, s: &mut Session, t: Table) {
    db.apply(s, &Value::Function(Builtin::Set), vec![Value::Symbol(Sym::new("t")), Value::Table(Arc::new(t))]).unwrap();
}

fn check_filter(db: &mut Database, s: &mut Session, select: &str, filter: &str) {
    let q = format!("select {select} from t where {filter}");
    let got = eval(db, s, &q);
    let reference = eval(db, s, &format!("{q},(0*i)=0"));
    assert!(got.identical(&reference), "{q}: {got:?} vs {reference:?}");
}

#[test]
fn parted_index_belongs_to_the_remaining_predicate() {
    // The two parted columns disagree about both the presence and the
    // positions of matching keys. Keep the table alive across queries.
    for select in ["v", "sum v", "sum v by g"] {
        for n in [1, 8] {
            let (mut db, mut session) = (Database::with_host(Box::new(TestHost::default())), Session::default());
            let symbols = |keys: &[&str], attr| {
                let xs: Vec<_> = keys[..n].iter().map(|s| Sym::new(s)).collect();
                Column::Symbols(Items::from(xs).with_attr(attr))
            };
            let t = Table::new(vec![
                ("s1".into(), symbols(&["", "", "", "", "", "", "z", "z"], Attr::Sorted)),
                ("s2".into(), symbols(&["", "", "a", "a", "a", "a", "b", "b"], Attr::Parted)),
                ("s3".into(), symbols(&["a", "a", "a", "", "", "", "", ""], Attr::Parted)),
                ("g".into(), Column::Longs((0..n as i64).map(|i| i % 2).collect::<Vec<_>>().into())),
                ("v".into(), Column::Longs((1..=n as i64).collect::<Vec<_>>().into())),
            ]).unwrap();
            bind(&mut db, &mut session, t);
            for predicate in ["s1=`,s2=`", "s1=`,s3=`a", "s1=`,s3=`", "s1=`,s2=`a", "s1=`z,s3=`", "s1=`,s3=`missing"] {
                check_filter(&mut db, &mut session, select, predicate);
            }
        }
    }
}

#[test]
fn float_ordering_agrees_at_both_edges_of_tolerance() {
    let (mut db, mut s) = (Database::with_host(Box::new(TestHost::default())), Session::default());
    let eps = 2.0_f64.powi(-43);
    let numbers = [f64::NAN, f64::NEG_INFINITY, -1.0 - eps, -1.0 + eps, -0.0, 0.0,
        1.0 - 2.0 * eps, 1.0 - eps, 0.9999999999999, 1.0, 1.0 + eps, 1.0 + 2.0 * eps, f64::INFINITY];
    let t = Table::new(vec![
        ("f".into(), Column::Floats(numbers.to_vec().into())),
        ("g".into(), Column::Longs(vec![1; numbers.len()].into())),
        ("v".into(), Column::Longs((0..numbers.len() as i64).collect::<Vec<_>>().into())),
    ]).unwrap();
    bind(&mut db, &mut s, t);
    for op in ["<", "<=", ">", ">=", "=", "<>"] {
        for bound in ["1.0f", "-1.0f", "0.0f"] {
            for projection in ["v", "sum v", "sum v by g"] {
                for filter in [format!("f{op}{bound}"), format!("{bound}{op}f")] {
                    check_filter(&mut db, &mut s, projection, &filter);
                }
            }
        }
    }
}

fn expect_float(db: &mut Database, s: &mut Session, q: &str, expected: f64) {
    let Value::Float(got) = eval(db, s, q) else { panic!("expected float from {q}") };
    if expected.is_nan() {
        assert!(got.is_nan(), "{q}: {got:?}");
    } else if expected.is_finite() && expected != 0.0 {
        assert!((got / expected - 1.0).abs() < 1e-12, "{q}: {got:?} vs {expected:?}");
    } else {
        assert_eq!(got.to_bits(), expected.to_bits(), "{q}: {got:?} vs {expected:?}");
    }
}

#[test]
fn variance_preserves_q_overflow_and_infinite_deviations() {
    // Values checked with q 4.1 (2026.10.23). Overflow of a shifted square
    // need not imply overflow of the centered sum of squares.
    let (mut db, mut s) = (Database::with_host(Box::new(TestHost::default())), Session::default());
    let inf = f64::INFINITY;
    let null = f64::NAN;
    for (xs, population, sample) in [
        ("0.0 1e200", inf, inf), ("0.0 1.5e154", 5.625e307, 1.125e308),
        ("0.0 2e154", inf, inf), ("1e308 1e308", inf, inf),
        ("0.0 1e154 -1e154", inf, inf), ("0n 0n", null, null),
        ("enlist 0w", 0.0, null), ("enlist 0W", 0.0, null), ("0n 0w", 0.0, null),
        ("0w 0w", 0.0, 0.0), ("0w -0w 1.0", 0.0, 0.0), ("0w 1.0", inf, inf),
        ("131072#0w", 0.0, 0.0), ("0w,131071#0n", 0.0, null),
        ("(131071#1.0),1e200", inf, inf), ("1e200,131071#1.0", inf, inf),
    ] {
        eval(&mut db, &mut s, &format!("xs:{xs};t:([]x:xs;g:(count xs)#`a)"));
        for (op, want) in [("var", population), ("svar", sample), ("dev", population.sqrt()), ("sdev", sample.sqrt())] {
            for expr in [format!("{op} xs"), format!("exec {op} x from t"), format!("first exec {op} x by g from t")] {
                expect_float(&mut db, &mut s, &format!("xs:{xs};{expr}"), want);
            }
        }
    }
}

#[test]
fn partition_variance_combines_scaled_and_ordinary_chunks() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_str().unwrap();
    let (mut db, mut s) = (Database::new(), Session::default());
    for (day, value) in [(1, "0.0"), (2, "1e200")] {
        eval(&mut db, &mut s, &format!("part_t:([]sym:enlist `a;x:enlist {value});.Q.dpft[`:{path};2026.01.0{day};`sym;`part_t]"));
    }
    eval(&mut db, &mut s, &format!("\\l {path}"));
    for op in ["var", "svar", "dev", "sdev"] {
        for query in [format!("exec {op} x from part_t"), format!("first exec {op} x by sym from part_t")] {
            expect_float(&mut db, &mut s, &query, f64::INFINITY);
        }
    }
}

#[test]
fn large_float_sums_keep_the_eight_lane_order_through_nulls() {
    let (mut db, mut s) = (Database::with_host(Box::new(TestHost::default())), Session::default());
    for n in [131_071, 131_072, 131_073, 1_000_000] {
        for skip in [false, true] {
            let mut values = vec![0.1_f64; n];
            if skip {
                values[7] = f64::NAN;
                values[65_535] = f64::NAN;
                values[65_536] = f64::NAN;
            }
            let mut lanes = [0.0; 8];
            for (i, x) in values.iter().filter(|x| !x.is_nan()).enumerate() {
                lanes[i % 8] += x;
            }
            let sum = lanes.into_iter().fold(0.0_f64, |a, b| a + b);
            let t = Table::new(vec![("x".into(), Column::Floats(values.into()))]).unwrap();
            bind(&mut db, &mut s, t);
            for query in ["sum t`x", "exec sum x from t"] {
                let Value::Float(got) = eval(&mut db, &mut s, query) else { panic!("expected float") };
                assert_eq!(got.to_bits(), sum.to_bits(), "{query}, n={n}, skip={skip}");
            }
        }
    }
}
