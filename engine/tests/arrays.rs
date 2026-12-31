//! Section 4: array operations and column indexes.
use krustdb_engine::{Column, Database, ErrorKind, Session, TestHost, Value};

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

fn floats(value: Value) -> Vec<f64> {
    match value {
        Value::Vector(Column::Floats(v)) => v.to_vec(),
        Value::Float(f) => vec![f],
        other => panic!("not floats: {other}"),
    }
}

fn close(a: f64, b: f64) -> bool {
    (a.is_nan() && b.is_nan()) || a == b || (a - b).abs() <= 1e-12 * a.abs().max(b.abs()).max(1.0)
}

#[test]
fn promotion_nulls_conformability_and_reductions() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("1h+1h", "2i"), ("type 1h+1h", "-6h"), ("0N+1", "0N"), ("type 0N+1", "-7h"), ("sum 1 0N 3", "4"),
        ("type sum 1 0N 3", "-7h"), ("avg 1 0N 3", "2f"), ("type avg 1 0N 3", "-9h"), ("1b+1b", "2i"),
        ("1i+1", "2"), ("1+1.5e", "2.5e"), ("1e + 1f", "2f"), ("4i%2i", "2f"), ("2000.01.01+1", "2000.01.02"),
        ("2000.01.10-2000.01.01", "9i"), ("2000.01.01+12:00:00", "2000.01.01D12:00:00.000000000"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    assert_eq!(error(&mut db, &mut s, "1 2+1 2 3"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "1+`a"), ErrorKind::Type);
}

/// A minimal deterministic generator, so the cases replay exactly.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// The elementwise model of a gather: each index picks its item, or the
/// null of the items' type when out of range.
fn model_gather(items: &[Value], null: &Value, indices: &[i64]) -> Vec<Value> {
    indices.iter().map(|&i| usize::try_from(i).ok().and_then(|i| items.get(i).cloned()).unwrap_or_else(|| null.clone())).collect()
}

#[test]
fn indexed_selections_and_reverse_keep_structure_and_aliases() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "dom:`a`b`c");
    for expr in [
        "`s#1 2 3",
        "`dom$`c`b`a",
        "(1 2;`a;3i)",
        "([]a:1 2 3;b:(1;2.0;3i))",
    ] {
        let original = eval(&mut db, &mut s, &format!("x:{expr};x"));
        let reversed = eval(&mut db, &mut s, "reverse x");
        for indices in ["2 1 0", "`int$2 1 0", "`short$2 1 0", "0x020100"] {
            assert!(
                eval(&mut db, &mut s, &format!("x[{indices}]")).identical(&reversed),
                "{expr}: {indices}"
            );
        }
        assert!(eval(&mut db, &mut s, "x").identical(&original));
    }
    for expr in ["`a`b`c!1 2 3", "([a:1 2 3]b:`a`b`c)"] {
        let original = eval(&mut db, &mut s, expr);
        assert!(eval(&mut db, &mut s, &format!("reverse reverse {expr}")).identical(&original));
    }
    assert_eq!(
        shown(&mut db, &mut s, "(`int$1 2 3)[2 0 -1 0N 3]"),
        "3 1 0N 0N 0Ni"
    );
}

#[test]
fn generated_gathers_agree_with_the_elementwise_model() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "sym:`a`b`c`d");
    for seed in 1..=32u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let n = rng.below(6) as usize;
        let kind = rng.below(3);
        let items: Vec<String> = (0..n).map(|_| match kind {
            0 => (rng.below(100) as i64 - 50).to_string(),
            _ => format!("`{}", ["a", "b", "c", "d"][rng.below(4) as usize]),
        }).collect();
        let list = match (kind, n) {
            (0, 0) => "`long$()".to_owned(),
            (_, 0) => "`symbol$()".to_owned(),
            (0, 1) => format!("enlist {}", items[0]),
            (0, _) => items.join(" "),
            (_, 1) => format!("enlist {}", items[0]),
            _ => items.concat(),
        };
        let list = if kind == 2 { format!("`sym${list}") } else { list };
        // Empty, repeated and missing indices.
        let count = rng.below(5) as usize;
        let indices: Vec<i64> = (0..count).map(|_| rng.below(n as u64 + 3) as i64 - 1).collect();
        let index_source = match count {
            0 => "`long$()".to_owned(),
            1 => format!("enlist {}", indices[0]),
            _ => indices.iter().map(i64::to_string).collect::<Vec<_>>().join(" "),
        };
        eval(&mut db, &mut s, &format!("x:{list}"));
        let x = eval(&mut db, &mut s, "x");
        let gathered = eval(&mut db, &mut s, &format!("x {index_source}"));
        let Value::Vector(column) = &x else { panic!("{list}") };
        let all: Vec<Value> = (0..column.len()).map(|i| column.item(i)).collect();
        let expected = model_gather(&all, &column.null_item(), &indices);
        let Value::Vector(result) = &gathered else { panic!("x {index_source}: {gathered}") };
        assert_eq!(result.type_code(), column.type_code(), "seed {seed}: the type, and for enums the domain");
        if let (Column::Enums(d, _), Column::Enums(e, _)) = (column, result) {
            assert_eq!(d, e, "seed {seed}: the enumeration keeps its domain");
        }
        let got: Vec<Value> = (0..result.len()).map(|i| result.item(i)).collect();
        assert_eq!(got, expected, "seed {seed}: x:{list}; x {index_source}");

        // Ragged children: index each child, nulls for short ones.
        let rows: Vec<Vec<i64>> = (0..1 + rng.below(4)).map(|_| (0..rng.below(4)).map(|_| rng.below(9) as i64).collect()).collect();
        let row_source: Vec<String> = rows.iter().map(|r| match r.len() {
            0 => "`long$()".to_owned(),
            1 => format!("enlist {}", r[0]),
            _ => r.iter().map(i64::to_string).collect::<Vec<_>>().join(" "),
        }).collect();
        let j = rng.below(4) as i64;
        let source = format!("({})[;{j}]", row_source.join(";"));
        let source = if rows.len() == 1 { format!("(enlist {})[;{j}]", row_source[0]) } else { source };
        let expected: Vec<Value> = rows.iter().map(|r| r.get(j as usize).map_or(Value::Long(i64::MIN), |&v| Value::Long(v))).collect();
        assert_eq!(eval(&mut db, &mut s, &source), Value::from_items(expected), "seed {seed}: {source}");
    }
}

#[test]
fn attributes_follow_appends_and_lookups_agree_with_and_without_them() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "a:`u#1 2 3; a,:3; attr a"), "`");
    assert_eq!(shown(&mut db, &mut s, "a:`u#1 2 3; a,:4; attr a"), "`u");
    assert_eq!(shown(&mut db, &mut s, "attr (`u#1 2 3),3"), "`");
    assert_eq!(shown(&mut db, &mut s, "a:`s#1 2 3; a,:4; attr a"), "`s");
    assert_eq!(shown(&mut db, &mut s, "a:`g#1 2 3; a[0]:9; attr a"), "`g");
    assert_eq!(shown(&mut db, &mut s, "attr @[`s#1 2 3;1;:;2]"), "`");

    let mut rng = Rng(0x5eed);
    for _ in 0..32 {
        let mut data: Vec<i64> = (0..1 + rng.below(12)).map(|_| rng.below(10) as i64).collect();
        data.sort_unstable();
        let probes: Vec<i64> = (0..1 + rng.below(6)).map(|_| rng.below(12) as i64 - 1).collect();
        let text = |v: &[i64]| if v.len() == 1 { format!("enlist {}", v[0]) } else { v.iter().map(i64::to_string).collect::<Vec<_>>().join(" ") };
        let (x, y) = (text(&data), text(&probes));
        let plain = eval(&mut db, &mut s, &format!("({x})?{y}"));
        for attr in ["s", "g", "p"] {
            assert_eq!(eval(&mut db, &mut s, &format!("(`{attr}#{x})?{y}")), plain, "`{attr}#{x} ? {y}");
            assert_eq!(eval(&mut db, &mut s, &format!("({y}) in `{attr}#{x}")), eval(&mut db, &mut s, &format!("({y}) in {x}")));
        }
        let mut unique = data.clone();
        unique.dedup();
        let u = text(&unique);
        assert_eq!(eval(&mut db, &mut s, &format!("(`u#{u})?{y}")), eval(&mut db, &mut s, &format!("({u})?{y}")));
        // bin against its model: the last index at or below each probe.
        let expected: Vec<i64> = probes.iter().map(|p| data.iter().rposition(|d| d <= p).map_or(-1, |i| i as i64)).collect();
        assert_eq!(eval(&mut db, &mut s, &format!("(`s#{x}) bin {y}")), Value::Vector(Column::Longs(expected.into())));
    }
}

#[test]
fn reshape_carries_the_source_offset_across_rows_and_layers() {
    let (mut db, mut s) = fresh();
    for (n, planes, height, width) in [
        (1, 3, 5, 2),
        (7, 2, 4, 3),
        (5, 5, 2, 13),
        (19, 3, 3, 1),
        (2, 3, 7, 0),
    ] {
        let expr = format!("{planes} {height} {width}#til {n}");
        let Value::List(layers) = eval(&mut db, &mut s, &expr) else {
            panic!("{expr}")
        };
        assert_eq!(layers.len(), planes);
        for (z, layer) in layers.iter().enumerate() {
            let Value::List(rows) = layer else {
                panic!("{expr}")
            };
            assert_eq!(rows.len(), height);
            for (y, row) in rows.iter().enumerate() {
                let expected = (0..width)
                    .map(|x| (((z * height + y) * width + x) % n) as i64)
                    .collect();
                assert!(
                    row.identical(&Value::Vector(Column::Longs(expected))),
                    "{expr}"
                );
            }
        }
    }
}

fn check_small_workspace(q: &str, expected: &str) {
    let dir = tempfile::tempdir().unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path())
        .args(["-w", "8", "-e", q])
        .output()
        .unwrap();
    assert!(result.status.success(), "{q}: {result:?}");
    assert_eq!(result.stdout, format!("{expected}\n").as_bytes(), "{q}");
}

#[test]
fn reshape_allocates_the_output_without_an_index_for_each_element() {
    for shape in ["1 0N", "0N 1000000", "1 1000000"] {
        let query = format!("m:1000000#1b;sum first {shape}#m");
        check_small_workspace(&query, "1000000i");
    }
}

#[test]
fn inferred_reshape_never_reads_an_empty_table_or_dictionary_row() {
    let (mut db, mut s) = fresh();
    for input in ["([]a:0#0;b:0#0i)", "([a:0#0]b:0#0i)", "(`symbol$())!0#0"] {
        let empty = eval(&mut db, &mut s, &format!("x:{input};x"));
        assert!(
            matches!(eval(&mut db, &mut s, "0N 2#x"), Value::List(v) if v.is_empty()),
            "{input}"
        );
        for n in 1..=3 {
            let Value::List(parts) = eval(&mut db, &mut s, &format!("{n} 0N#x")) else {
                panic!("{input}");
            };
            assert_eq!(parts.len(), n);
            assert!(parts.iter().all(|p| p.identical(&empty)), "{input}");
        }
        assert_eq!(error(&mut db, &mut s, "0 0N#x"), ErrorKind::Length);
        assert_eq!(error(&mut db, &mut s, "0N 0#x"), ErrorKind::Length);
        assert_eq!(error(&mut db, &mut s, "0N 0N#x"), ErrorKind::Domain);
    }
}

#[test]
fn typed_vector_predicates_match_scalar_relations_and_broadcasting() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "domainNames:`a`b`c");
    for data in [
        "101b",
        "0x0001ff",
        "`short$0N -0W 1 0 0W",
        "0N -0W 1 0 0Wi",
        "0N -0W 1 0 0W",
        "`real$0n -0w 0.0 -0.0 0w",
        "0n -0w -0.0 0.0 1.0 1.000000000000001 1.00000000001 0w",
        "1.0 1.000000000000001 1.00000000001",
        "\"Ab a\"",
        "`b`a``c",
        "`domainNames$`b`a`c",
        "3#0Ng",
        "`timestamp$0N -0W 3 2 0W",
        "`timespan$0N -0W 3 2 0W",
        "`month$0N -0W 3 2 0W",
        "`date$0N -0W 3 2 0W",
        "`datetime$0n -0w 0.0 -0.0 0w",
        "`minute$0N -0W 3 2 0W",
        "`second$0N -0W 3 2 0W",
        "`time$0N -0W 3 2 0W",
    ] {
        eval(
            &mut db,
            &mut s,
            &format!("v:19#({data});w:reverse v;a:first v"),
        );
        for op in ["=", "<>", "<", ">", "<=", ">="] {
            for (x, y) in [("v", "w"), ("a", "v"), ("v", "a")] {
                let query = format!("{x}{op}{y}");
                let model = format!("{{x{op}y}}'[19#{x};19#{y}]");
                let got = eval(&mut db, &mut s, &query);
                assert!(
                    got.identical(&eval(&mut db, &mut s, &model)),
                    "{data} {query}"
                );
            }
            assert_eq!(
                error(&mut db, &mut s, &format!("v{op}1#w")),
                ErrorKind::Length
            );
            assert!(matches!(eval(&mut db, &mut s, &format!("a{op}0#v")),
                Value::Vector(Column::Bools(v)) if v.is_empty()));
        }
    }
}

#[test]
fn compare_int_columns_under_a_budget_smaller_than_one_widened_input() {
    let query = "v:1048576#1 0i;sum v=1i";
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-w", "8", "-e", query])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "524288i");
}

#[test]
fn til_rejects_unrepresentable_lengths_before_allocating() {
    let (mut db, mut s) = fresh();
    for expr in ["til 0W", "til 1152921504606846976"] {
        let err = db.evaluate(&mut s, expr).expect_err(expr);
        assert_eq!(err.kind(), ErrorKind::Limit, "{expr}");
        assert_eq!(err.text(), "limit", "{expr}");
    }
    for expr in ["til -1", "til 0N", "til 0Ni", "til 0Nh"] {
        assert_eq!(error(&mut db, &mut s, expr), ErrorKind::Domain);
    }
    assert_eq!(error(&mut db, &mut s, "til 1.0"), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "count til `xyz"), "0");
    for expr in ["til 0x03", "til 3h", "til 3i", "til 3"] {
        assert_eq!(shown(&mut db, &mut s, expr), "0 1 2");
    }
}

#[test]
fn til_distinguishes_the_list_limit_from_workspace_exhaustion() {
    for (n, expected) in [(1_u64 << 40, "'limit"), ((1_u64 << 40) - 1, "'wsfull")] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-w", "8", "-e", &format!("count til {n}")])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stderr).trim(), expected);
    }
}

#[test]
fn reshape_checks_impossible_dimensions_and_preserves_partial_rows() {
    let (mut db, mut s) = fresh();
    for expr in ["0W 2#1", "1 0W#1", "0W 0N#1", "2 0W 2#1", "0W 0#1"] {
        let err = db.evaluate(&mut s, expr).expect_err(expr);
        assert_eq!(err.kind(), ErrorKind::Limit, "{expr}");
        assert_eq!(err.text(), "wsfull", "{expr}");
    }
    assert_eq!(error(&mut db, &mut s, "0 2#1"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "1 -1#1"), ErrorKind::Domain);
    assert_eq!(error(&mut db, &mut s, "0N 0#1"), ErrorKind::Length);
    for (expr, model) in [
        ("2 3#til 4", "(0 1 2;3 0 1)"),
        ("3 0N#til 7", "(0 1;2 3;4 5 6)"),
        ("0N 3#til 7", "(0 1 2;3 4 5;enlist 6)"),
        ("2 0#til 4", "(`long$();`long$())"),
        ("2 2 2#til 8", "((0 1;2 3);(4 5;6 7))"),
        ("2 2#`abc", "(`abc`abc;`abc`abc)"),
    ] {
        let expected = eval(&mut db, &mut s, model);
        assert!(eval(&mut db, &mut s, expr).identical(&expected), "{expr}");
    }
}

#[test]
fn where_repeats_dictionary_keys_in_order_across_empty_and_long_runs() {
    let (mut db, mut s) = fresh();
    let counts = [1, 1, 1, 0, 0, 3, 0, 257, 1];
    let mut keys = Vec::new();
    for (i, n) in counts.into_iter().cycle().take(513).enumerate() {
        for _ in 0..n {
            keys.push(512 - i as i64);
        }
    }
    let expected = Value::Vector(Column::Longs(keys.into()));
    for t in ["short", "int", "long"] {
        let expr = format!("where (reverse til 513)!`{t}$513#1 1 1 0 0 3 0 257 1");
        assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
    }
}

#[test]
fn where_checks_each_count_across_block_boundaries() {
    let (mut db, mut s) = fresh();
    for t in ["short", "int", "long"] {
        for n in [255, 256, 257, 513] {
            let expr = format!("where `{t}${n}#1");
            let expected = Value::Vector(Column::Longs((0..n).collect::<Vec<i64>>().into()));
            assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
        }
        let expr = format!("where `{t}$((255#1),0 2)");
        let mut positions: Vec<i64> = (0..257).collect();
        positions[255] = 256;
        let expected = Value::Vector(Column::Longs(positions.into()));
        assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");

        for counts in ["((255#0),-1 1)", "((256#1),-1 1)", "((512#1),-1)"] {
            let expr = format!("where `{t}${counts}");
            assert_eq!(error(&mut db, &mut s, &expr), ErrorKind::Limit, "{expr}");
        }
    }
    let expr = "where (256#4503599627370495),256";
    assert_eq!(error(&mut db, &mut s, expr), ErrorKind::Limit);
}

#[test]
fn where_checks_the_expanded_length_before_allocating() {
    let (mut db, mut s) = fresh();
    for expr in [
        "where enlist 0W",
        "where 0W 0W 2",
        "where `a`b!1 0W",
        "where 1 0N 1",
        "where `int$1 -1",
        "where `short$1 0N",
    ] {
        assert_eq!(error(&mut db, &mut s, expr), ErrorKind::Limit, "{expr}");
    }
    let mut rng = Rng(12345);
    for n in [0, 1, 2, 31, 257] {
        let counts: Vec<i64> = (0..n).map(|_| rng.below(4) as i64).collect();
        let mut positions = Vec::new();
        for (i, &count) in counts.iter().enumerate() {
            for _ in 0..count {
                positions.push(i as i64);
            }
        }
        let expected = Value::Vector(Column::Longs(positions.into()));
        let text = counts
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        for t in ["short", "int", "long"] {
            let enlist = if n == 1 { "enlist " } else { "" };
            let expr = format!("where `{t}${enlist}({text})");
            assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
        }
    }
}

#[test]
fn rank_buckets_follow_stable_value_order_with_duplicate_keys() {
    let (mut db, mut s) = fresh();
    let mut random = fastrand::Rng::with_seed(9429);
    for len in [2, 7, 8, 17, 127, 4096] {
        let values = (0..len).map(|_| random.i64(-4..=4)).collect::<Vec<_>>();
        let literal = values
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        eval(&mut db, &mut s, &format!("v:{literal};d:({len}#2 1 2)!v"));
        let mut order = (0..len).collect::<Vec<_>>();
        order.sort_by_key(|&i| values[i]);
        for buckets in [0, 1, 3, 10, 5000] {
            let mut expected = vec![0; len];
            for (position, &row) in order.iter().enumerate() {
                expected[row] = (buckets * position / len) as i64;
            }
            let expected = Value::Vector(Column::Longs(expected.into()));
            for target in ["v", "d"] {
                let query = format!("{buckets} xrank {target}");
                assert_eq!(eval(&mut db, &mut s, &query), expected);
            }
        }
    }
}

#[test]
fn xrank_uses_long_overflow_before_floor_division() {
    let (mut db, mut s) = fresh();
    for (count, n) in [
        ("0W", i64::MAX),
        ("-0W", -i64::MAX),
        ("0N", i64::MIN),
        ("5000000000000000000", 5_000_000_000_000_000_000),
        ("-3", -3),
    ] {
        let expected = [3_i128, 1, 2, 0].map(|r| ((r * i128::from(n)) as i64).div_euclid(4));
        let result = eval(&mut db, &mut s, &format!("{count} xrank 9 2 2 0"));
        assert_eq!(
            result,
            Value::Vector(Column::Longs(expected.to_vec().into()))
        );
    }
}

#[test]
fn dictionary_rank_uses_value_positions_and_grades_return_keys() {
    let (mut db, mut s) = fresh();
    for keys in [
        "101 102 103 104",
        "0N -1 0W 5",
        "3 0 2 1",
        "2 2 2 2",
        "`c`b`c`a",
        "1 2 3 4i",
        "(\"AA\";\"BB\";\"CC\";\"DD\")",
    ] {
        eval(&mut db, &mut s, &format!("k:{keys};d:k!7 2 2 0N"));
        for (expr, expected) in [
            ("rank d", "3 1 2 0"),
            ("2 xrank d", "1 0 1 0"),
            ("iasc d", "k 3 1 2 0"),
            ("idesc d", "k 0 1 2 3"),
        ] {
            let result = eval(&mut db, &mut s, expr);
            assert!(
                result.identical(&eval(&mut db, &mut s, expected)),
                "{keys} {expr}"
            );
        }
    }
    assert_eq!(shown(&mut db, &mut s, "rank (0#`a)!0#0"), "`long$()");
    assert_eq!(shown(&mut db, &mut s, "rank `a`b!(\"bb\";\"a\")"), "1 0");
    assert_eq!(error(&mut db, &mut s, "rank `a`b!(1;`c)"), ErrorKind::Type);
    assert_eq!(
        error(&mut db, &mut s, "rank ([k:1 2]v:2 1)"),
        ErrorKind::Type
    );
}

#[test]
fn sorting_nested_dictionaries_permutes_both_halves_by_position() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d:`a`b`c!(9 8 7!3 1 2)");
    for (expr, expected) in [
        ("asc d", "`b`c`a!(8 7 9!1 2 3)"),
        ("desc d", "`a`c`b!(9 7 8!3 2 1)"),
    ] {
        let result = eval(&mut db, &mut s, expr);
        assert!(result.identical(&eval(&mut db, &mut s, expected)), "{expr}");
    }
}

#[test]
fn empty_symbol_sort_preserves_the_table() {
    let (mut db, mut s) = fresh();
    for source in [
        "([]a:2 1 1;b:`s#`x`y`z)",
        "([k:`c`b`a]v:3 2 1)",
        "([]a:`long$();b:`symbol$())",
    ] {
        let expected = eval(&mut db, &mut s, source);
        for verb in ["xasc", "xdesc"] {
            let expr = format!("(`symbol$()) {verb} {source}");
            assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
        }
    }
    assert_eq!(error(&mut db, &mut s, "(`symbol$()) xdesc 42"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "(`long$()) xasc ([]a:2 1)"), ErrorKind::Type);
}

#[test]
fn grading_is_stable() {
    let (mut db, mut s) = fresh();
    let mut rng = Rng(0xbeef);
    for _ in 0..32 {
        let data: Vec<i64> = (0..2 + rng.below(12)).map(|_| rng.below(4) as i64).collect();
        let source = data.iter().map(i64::to_string).collect::<Vec<_>>().join(" ");
        for (verb, descending) in [("iasc", false), ("idesc", true)] {
            let Value::Vector(Column::Longs(perm)) = eval(&mut db, &mut s, &format!("{verb} {source}")) else { panic!() };
            let mut expected: Vec<i64> = (0..data.len() as i64).collect();
            // A stable model: equal keys keep their input order.
            expected.sort_by(|&a, &b| {
                let (p, q) = (data[a as usize], data[b as usize]);
                if descending { q.cmp(&p) } else { p.cmp(&q) }
            });
            assert_eq!(perm.to_vec(), expected, "{verb} {source}");
        }
    }
    assert_eq!(shown(&mut db, &mut s, "`a xasc ([]a:1 2 1;b:`x`y`z)"), "a b\n---\n1 x\n1 z\n2 y");
    assert_eq!(shown(&mut db, &mut s, "`a xdesc ([]a:1 2 1;b:`x`y`z)"), "a b\n---\n2 y\n1 x\n1 z");
}

/// A reference moving sum, nulls as zero.
fn model_msum(n: usize, v: &[Option<i64>]) -> Vec<i64> {
    (0..v.len()).map(|i| v[i.saturating_sub(n.saturating_sub(1))..=i].iter().map(|x| x.unwrap_or(0)).sum()).collect()
}

#[test]
fn moving_statistics_reuse_float_prefix_storage() {
    for (op, expected) in [("msum", "48"), ("mavg", "3"), ("mdev", "1")] {
        let query = format!("`long$last 32 {op} 262144#2 0n 4 0n");
        check_small_workspace(&query, expected);
    }
}

#[test]
fn moving_counts_fit_the_input_mask_and_integer_result() {
    check_small_workspace("`long$last 32 mcount 1048576#101b", "32");
    check_small_workspace("`long$last 32 mcount 524288#2 0n", "16");
    check_small_workspace("d:`a`;`long$last 32 mcount 524288#`d$`a`", "16");
}

#[test]
fn moving_counts_drop_only_expired_non_null_rows() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "d:`a``b");
    for (input, valid) in [
        ("2 0N 0N 0W", [true, false, false, true]),
        ("0n 0.0 0w -0.0", [false, true, true, true]),
        ("\"a  a\"", [true, false, false, true]),
        ("0x202000ff", [true; 4]),
        ("`d$`a```b", [true, false, false, true]),
    ] {
        let flags: Vec<_> = valid.into_iter().cycle().take(129).collect();
        for width in [-7, 0, 1, 2, 3, 32, 127, 128, 129, 130, i64::MAX] {
            let window = usize::try_from(width).unwrap_or(0);
            let expected = (1..=flags.len())
                .map(|end| {
                    flags[end.saturating_sub(window)..end]
                        .iter()
                        .filter(|&&b| b)
                        .count() as i32
                })
                .collect();
            let query = format!("{width} mcount 129#({input})");
            assert_eq!(
                eval(&mut db, &mut s, &query),
                Value::Vector(Column::Ints(expected)),
                "{query}"
            );
        }
    }
}

#[test]
fn windows_weights_statistics_and_matrices_match_reference_values() {
    let (mut db, mut s) = fresh();
    // Moving windows, with empty input and nulls.
    assert_eq!(shown(&mut db, &mut s, "3 msum `long$()"), "`long$()");
    assert_eq!(shown(&mut db, &mut s, "3 mavg `long$()"), "`float$()");
    let input = [Some(1), None, Some(3), Some(4), None, Some(6)];
    let expected = model_msum(3, &input);
    assert_eq!(eval(&mut db, &mut s, "3 msum 1 0N 3 4 0N 6"), Value::Vector(Column::Longs(expected.clone().into())));
    let counts: Vec<i64> = (0..input.len()).map(|i| input[i.saturating_sub(2)..=i].iter().filter(|x| x.is_some()).count() as i64).collect();
    let averages: Vec<f64> = expected.iter().zip(&counts).map(|(&s, &c)| s as f64 / c as f64).collect();
    assert_eq!(floats(eval(&mut db, &mut s, "3 mavg 1 0N 3 4 0N 6")), averages);
    // Longs beyond a double's exact range stay exact.
    assert_eq!(shown(&mut db, &mut s, "2 msum 9007199254740993 1"), "9007199254740993 9007199254740994");
    assert_eq!(shown(&mut db, &mut s, "sum 9007199254740993 1"), "9007199254740994");
    assert_eq!(shown(&mut db, &mut s, "2 wsum 9007199254740993"), "18014398509481986");
    assert_eq!(shown(&mut db, &mut s, "3 mmax 1 0N 3"), "1 1 3");

    // Weighted averages and sums against direct formulas.
    let (w, x) = ([1.0, 2.0, 3.0], [4.0, 5.0, 6.0]);
    let wsum: f64 = w.iter().zip(&x).map(|(a, b)| a * b).sum();
    assert_eq!(floats(eval(&mut db, &mut s, "1 2 3 wsum 4 5 6")), vec![wsum]);
    assert!(close(floats(eval(&mut db, &mut s, "1 2 3 wavg 4 5 6"))[0], wsum / 6.0));
    assert_eq!(shown(&mut db, &mut s, "1 0N 3 wavg 4 5 6"), "5.5");
    assert!(floats(eval(&mut db, &mut s, "(`long$()) wavg `long$()"))[0].is_nan());

    // Variance, covariance and correlation against two-pass formulas.
    let data = [1.0, 2.0, 4.0, 8.0];
    let mean = data.iter().sum::<f64>() / 4.0;
    let var = data.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / 4.0;
    assert!(close(floats(eval(&mut db, &mut s, "var 1 2 4 8"))[0], var));
    assert!(close(floats(eval(&mut db, &mut s, "svar 1 2 4 8"))[0], var * 4.0 / 3.0));
    assert!(close(floats(eval(&mut db, &mut s, "dev 1 2 4 8"))[0], var.sqrt()));
    let other = [2.0, 1.0, 5.0, 7.0];
    let other_mean = other.iter().sum::<f64>() / 4.0;
    let cov = data.iter().zip(&other).map(|(a, b)| (a - mean) * (b - other_mean)).sum::<f64>() / 4.0;
    let other_var = other.iter().map(|v| (v - other_mean).powi(2)).sum::<f64>() / 4.0;
    assert!(close(floats(eval(&mut db, &mut s, "1 2 4 8 cov 2 1 5 7"))[0], cov));
    assert!(close(floats(eval(&mut db, &mut s, "1 2 4 8 cor 2 1 5 7"))[0], cov / (var.sqrt() * other_var.sqrt())));
    assert_eq!(shown(&mut db, &mut s, "var 1 0N 3"), "1f");
    assert!(floats(eval(&mut db, &mut s, "var `long$()"))[0].is_nan());

    // Exponential moving average: s[i] = a*x[i] + (1-a)*s[i-1].
    let mut ema = vec![1.0];
    for &v in &[2.0, 3.0, 4.0] {
        let previous = *ema.last().unwrap();
        ema.push(0.5 * v + 0.5 * previous);
    }
    assert_eq!(floats(eval(&mut db, &mut s, "0.5 ema 1 2 3 4")), ema);

    /*
     * Matrices: products, an inverse that multiplies back to the identity,
     * a singular matrix, and empty columns.
     */
    assert_eq!(shown(&mut db, &mut s, "(1 2f;3 4f) mmu (5 6f;7 8f)"), "19 22f\n43 50f");
    let product = eval(&mut db, &mut s, "m:(2 1 1f;1 3 2f;1 0 0f); m mmu inv m");
    let Value::List(rows) = product else { panic!() };
    for (i, row) in rows.into_iter().enumerate() {
        for (j, v) in floats(row).into_iter().enumerate() {
            assert!((v - if i == j { 1.0 } else { 0.0 }).abs() < 1e-12, "identity at {i} {j}: {v}");
        }
    }
    assert_eq!(shown(&mut db, &mut s, "inv (1 2f;2 4f)"), "0n 0n\n0n 0n");
    assert_eq!(shown(&mut db, &mut s, "count each (1 2f;3 4f) mmu (`float$();`float$())"), "0 0");
    assert_eq!(error(&mut db, &mut s, "(1 2;3 4) mmu (5 6;7 8)"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "inv (1 2f;3 4f;5 6f)"), ErrorKind::Length);
}

#[test]
fn selection_and_amendment_reach_into_dictionaries_and_tables() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("@[`a`b!1 2;`a`c;+;10]", "a| 11\nb| 2\nc| 10"),
        (".[(1 2;3 4);(::;0);:;9]", "9 2\n9 4"),
        ("@[1 2 3;0 0;+;1]", "3 2 3"),
        ("t:([]a:1 2;b:3 4); t[1;`b]", "4"),
        ("kt:([k:`x`y]v:1 2); kt`y", "v| 2"),
        ("([k:`x`y]v:1 2)+([k:`y`z]v:10 20)", "k| v \n-| --\nx| 1 \ny| 12\nz| 20"),
        ("(`a`b!1 2)+`b`c!10 20", "a| 1\nb| 12\nc| 20"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    assert_eq!(error(&mut db, &mut s, "@[1 2 3;5;:;1]"), ErrorKind::Length);
    assert_eq!(error(&mut db, &mut s, "@[1 2 3;1;:;`a]"), ErrorKind::Type);
}

#[test]
fn float_find_is_exact_with_or_without_the_sorted_attribute() {
    /*
     * q's `?`, `in`, `distinct` and `group` compare floats
     * exactly (`1.0 in 1.0+1e-15` is 0b in 22-serialization's neighbours),
     * while `=`, `~` and `differ` use tolerance.
     */
    let (mut db, mut s) = fresh();
    let near = "1.0+1e-15";
    let adjacent = "1.0000000000000002";
    for (haystack, needles) in [
        ("1 2f", format!("({near};1f;2f;3f;{adjacent})")),
        ("0n -0w -0.0 1 1 2 0w", format!("(0n;0w;-0w;0.0;-0.0;1f;{near};5f)")),
        ("-0.0 0.0", "(0.0;-0.0)".to_owned()),
    ] {
        let plain = eval(&mut db, &mut s, &format!("({haystack})?{needles}"));
        let sorted = eval(&mut db, &mut s, &format!("(`s#{haystack})?{needles}"));
        assert_eq!(plain, sorted, "{haystack} ? {needles}");
        for needle in ["first", "last"] {
            let source = |attr: &str| format!("({attr}{haystack})?{needle} {needles}");
            assert_eq!(eval(&mut db, &mut s, &source("")), eval(&mut db, &mut s, &source("`s#")), "{}", source(""));
        }
        assert_eq!(eval(&mut db, &mut s, &format!("{needles} in {haystack}")), eval(&mut db, &mut s, &format!("{needles} in `s#{haystack}")));
    }
    assert_eq!(shown(&mut db, &mut s, &format!("((1 2f)?{near};(asc 1 2f)?{near})")), "2 2");
    assert_eq!(shown(&mut db, &mut s, &format!("1.0 in {near}")), "0b");
    assert_eq!(shown(&mut db, &mut s, &format!("count distinct 1.0,{near}")), "2");
    assert_eq!(shown(&mut db, &mut s, "differ 1.0 1.0000000000000002"), "10b");
    // First match among exact duplicates.
    assert_eq!(shown(&mut db, &mut s, "(`s#1 1 2 2f)?2 1f"), "2 0");
}

#[test]
fn ratios_fit_a_single_float_buffer() {
    for input in [
        "0N 1 1 2",
        "0n 1.0 1.0 2.0",
        "`int$0N 1 1 2",
        "`real$0N 1 1 2",
    ] {
        check_small_workspace(&format!("`long$last ratios 393216#({input})"), "2");
    }
}

#[test]
fn running_averages_fit_one_float_result() {
    for input in [
        "2 4",
        "2 0n 4 0n",
        "`int$2 0N 4 0N",
        "`real$2 0n 4 0n",
        "`timestamp$2 0N 4 0N",
    ] {
        check_small_workspace(&format!("`long$last avgs 393216#({input})"), "3");
    }
    check_small_workspace("`long$null last avgs 393216#0n", "1");
}

#[test]
fn running_sums_fit_one_wide_buffer() {
    for input in [
        "0N 1 1 2",
        "0n 1.0 1.0 2.0",
        "`int$0N 1 1 2",
        "`real$0N 1 1 2",
    ] {
        check_small_workspace(&format!("`long$last sums 393216#({input})"), "393216");
    }
}

#[test]
fn deltas_fit_without_a_shifted_input() {
    for input in [
        "1 4",
        "0n 1.0 4.0",
        "`int$0N 1 4",
        "`real$0N 1 4",
        "`timestamp$0N 1 4",
        "`timespan$0N 1 4",
    ] {
        check_small_workspace(&format!("`long$last deltas 393216#({input})"), "3");
    }
}

#[test]
fn adjacent_changes_fit_without_expanding_atoms() {
    for input in [
        "`A`A`B`B",
        "`d$`A`A`B`B",
        "`timestamp$0N 0N 1 1",
        "0n 0n 1.0 1.0",
        "`real$0N 0N 1 1",
    ] {
        check_small_workspace(
            &format!("d:`A`B;count where differ 262144#({input})"),
            "131072",
        );
    }
}

#[test]
fn running_extremes_fit_narrow_inputs_in_the_workspace() {
    for (input, min, max) in [
        ("2097152#101b", "0", "1"),
        ("2097152#0x0102ff", "1", "255"),
        ("2097152#\"x a\"", "32", "120"),
        ("1048576#`short$0N 1 4", "1", "4"),
        ("524288#`int$0N 1 4", "1", "4"),
    ] {
        check_small_workspace(&format!("`long$last mins {input}"), min);
        check_small_workspace(&format!("`long$last maxs {input}"), max);
    }
}

#[test]
fn moving_extremes_keep_narrow_columns_under_the_workspace_limit() {
    for (input, expected) in [
        ("2097152#101b", "1"),
        ("2097152#0x0102ff", "255"),
        ("1048576#`short$0N 1 4", "4"),
        ("524288#`int$0N 1 4", "4"),
        ("524288#`real$0N 1 4", "4"),
        ("393216#0n 1.0 4.0", "4"),
    ] {
        check_small_workspace(&format!("`long$last 32 mmax {input}"), expected);
    }
}

#[test]
fn moving_extremes_fit_a_full_window_of_equal_candidates() {
    for verb in ["mmin", "mmax"] {
        for width in [131072, 131073, 393216, 393217] {
            check_small_workspace(&format!("last {width} {verb} 393216#5"), "5");
        }
    }
}

#[test]
fn moving_extremes_agree_with_the_window_by_window_reducer() {
    // Check the single-pass deque against the minimum and maximum of each window.
    let (mut db, mut s) = fresh();
    let series = [
        "1 2 3 4 5 6 7 8", "8 7 6 5 4 3 2 1", "5 5 5 5 5", "3 1 3 1 3 1 2 2 2", "0N 4 0N 0N 2 7 0N 1",
        "0N 0N 0N", "1.5 0n -0w 2.5 0w 0n", "2000.01.03 2000.01.01 2000.01.02", "\"abcab\"", "101b", "`long$()",
    ];
    for x in series {
        for width in [0, 1, 2, 3, 10] {
            for (verb, reduce) in [("mmax", "max"), ("mmin", "min")] {
                let fast = eval(&mut db, &mut s, &format!("{width} {verb} {x}"));
                let model = eval(&mut db, &mut s, &format!("x:{x}; {{[w;i] {reduce} x (0|i+1-w)+til w&i+1}}[{width}] each til count x"));
                let model = match (&fast, model) {
                    (Value::Vector(c), Value::List(items)) if items.is_empty() => Value::Vector(c.clone()),
                    (_, model) => model,
                };
                assert_eq!(fast, model, "{width} {verb} {x}");
            }
        }
    }
}

#[test]
fn moving_sums_follow_qs_own_definition() {
    /*
     * q uses `msum:{y-(-x)_(0*x#y),y:sums y}` and computes `mdev` from the
     * mean square. A compensated sum would change the rounding and null
     * signs in the recorded kdb+ answers below.
     */
    let (mut db, mut s) = fresh();
    let bits = |v: Value| floats(v).into_iter().map(f64::to_bits).collect::<Vec<_>>();
    // 06-aggregates: the first two nulls are negative, the last positive.
    assert_eq!(bits(eval(&mut db, &mut s, "2 mavg 0w 1 1")), [0xfff8_0000_0000_0000, 0xfff8_0000_0000_0000, 0x7ff8_0000_0000_0000]);
    assert_eq!(shown(&mut db, &mut s, "1 msum 1e20 1f"), "1e+20 0");
    assert_eq!(floats(eval(&mut db, &mut s, "3 mdev 1 2 3 4 5")).iter().map(|f| format!("{f:.17}")).collect::<Vec<_>>(),
        ["0.00000000000000000", "0.50000000000000000", "0.81649658092772626", "0.81649658092772570", "0.81649658092772681"]);
    assert_eq!(shown(&mut db, &mut s, "3 mavg 1 0N 3 4"), "1 1 2 3.5");
    assert_eq!(shown(&mut db, &mut s, "0 mavg 1 2 3"), "0n 0n 0n");
    assert_eq!(shown(&mut db, &mut s, "10 msum 1 2 3"), "1 3 6");
    assert_eq!(shown(&mut db, &mut s, "-1 msum 1 2 3"), "0 0 0");
}

#[test]
fn a_cached_lookup_index_never_outlives_the_items_it_describes() {
    // Repeated lookups reuse the column index. Changing the items in place
    // or on a copy invalidates the index for the changed column.
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "x:1 2 3 2; x?2 3 9"), "1 2 4");
    assert_eq!(shown(&mut db, &mut s, "y:x; y[0]:3; (x?3;y?3)"), "2 0");
    assert_eq!(shown(&mut db, &mut s, "x[3]:9; x?9"), "3");
    assert_eq!(shown(&mut db, &mut s, "x,:7; x?7"), "4");
    assert_eq!(shown(&mut db, &mut s, "x?1 2 3 9 7 8"), "0 1 2 3 4 5");
    // Floats keep their exact rule through the cached index.
    assert_eq!(shown(&mut db, &mut s, "f:1 2 0n -0.0; (f?1.0+1e-15;f?0n;f?0.0;f?2f)"), "4 2 3 1");
    assert_eq!(shown(&mut db, &mut s, "f[0]:5f; f?5 1f"), "0 4");
    // Sorted columns search their own items, with the same answers.
    assert_eq!(shown(&mut db, &mut s, "s:`s#1 3 3 5; s?3 4 5 0N"), "1 4 3 4");
    assert_eq!(shown(&mut db, &mut s, "s?3i"), "1");
    assert_eq!(shown(&mut db, &mut s, "(`s#`a`b`b`c)?`b`d"), "1 4");
}

#[test]
fn a_query_reads_the_column_it_amends_not_a_global() {
    let (mut db, mut s) = fresh();
    /*
     * The amend reads the column `a`, not the global `a` (which would give
     * 100); its result is assigned as the global, as before pruning.
     */
    assert_eq!(shown(&mut db, &mut s, "a:99;t:([]a:1 2);exec (a+:1) from t;a"), "2 3");
    assert_eq!(shown(&mut db, &mut s, "a:99;exec (a[0]:5) from t;a"), "5 2");
}

#[test]
fn extremes_keep_the_first_of_equal_zeros() {
    let (mut db, mut s) = fresh();
    for x in ["0.0 -0.0", "-0.0 0.0", "-0.0 0.0 -0.0 0.0"] {
        for (verb, reduce) in [("mmax", "max"), ("mmin", "min")] {
            for width in [1, 2, 3] {
                let fast = shown(&mut db, &mut s, &format!("1%{width} {verb} {x}"));
                let model = shown(&mut db, &mut s, &format!("x:{x}; 1%{{[w;i] {reduce} x (0|i+1-w)+til w&i+1}}[{width}] each til count x"));
                assert_eq!(fast, model, "1%{width} {verb} {x}");
            }
        }
    }
    assert_eq!(shown(&mut db, &mut s, "1%2 mmax 0.0 -0.0"), "0w 0w");
    assert_eq!(shown(&mut db, &mut s, "1%max -0.0 0.0"), "-0w");
}

#[test]
fn keyed_batch_lookup_picks_first_duplicate_and_typed_null_for_misses() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    let expr = "k:([id:2 2 4]v:10 20 40i);p:([]id:4 3 2 2);(k[p])`v";
    assert_eq!(db.evaluate(&mut s, expr).unwrap().to_string(), "40 0N 10 10i");
}

#[test]
fn q_seeded_roll_and_state_restore_match_recorded_words() {
    let mut db=krustdb_engine::Database::new();
    let mut s=krustdb_engine::Session::default();
    for q in ["system\"S 42\"; (5?10)~4 7 2 2 9", "a:system\"S 0N\";v:8?0;system \"S \",string a;v~8?0"] {
        assert_eq!(db.evaluate(&mut s,q).unwrap(),krustdb_engine::Value::Bool(true),"{q}");
    }
}

#[test]
fn permuting_lists_preserves_each_item_and_the_source_type() {
    let (mut db, mut s) = fresh();
    for q in ["x:12 10 11i; (asc x)~asc 0N?x", "x:\"abcd\"; (asc x)~asc 0N?x",
              "x:`int$(); x~0N?x", "x:1 2 3; 0= count 0?x"] {
        assert_eq!(db.evaluate(&mut s, q).unwrap(), krustdb_engine::Value::Bool(true), "{q}");
    }
}

#[test]
fn empty_subscript_assigns_every_item_and_preserves_vector_shape() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("v:1 2 3;v[]:0;v", "0 0 0"),
        ("v[]+:1 2 3;v", "1 2 3"),
        ("eval parse \"v[]:4\";v", "4 4 4"),
        ("{x[]:9;x}[1 2 3]", "9 9 9"),
        ("v:0#0;v[]:2;type v", "7h"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    eval(&mut db, &mut s, "v:1 2 3");
    assert_eq!(error(&mut db, &mut s, "v[]:1 2"), ErrorKind::Length);
    assert_eq!(shown(&mut db, &mut s, "v"), "1 2 3");
}

#[test]
fn csv_field_escapes_only_quoted_fields_and_preserves_binary_characters() {
    let (mut db, mut s) = fresh();
    for q in [r#"(-14!"a\"b")~"a\"b""#, r#"(-14!"a,\"b")~"\"a,\"\"b\"""#,
              r#"(-14!"\"x")~"\"\"\"x\"""#, r#"(-14!"\377\n")~"\"\377\n\"""#] {
        assert_eq!(db.evaluate(&mut s, q).unwrap(), krustdb_engine::Value::Bool(true), "{q}");
    }
    assert_eq!(db.evaluate(&mut s, "-14!1").unwrap_err().text(), "type");
}

#[test]
fn typed_byte_boolean_and_guid_text_fields_follow_q_spelling() {
    let (mut db, mut s) = fresh();
    for q in [r#"all "B"$(" X ";"y";"t";"1")"#, r#"0x00~"X"$"001""#,
              r#"0x0f~"X"$"f""#, r#"0Ng~"G"$"no guid""#,
              r#"("G"$"::1")~"G"$"{00000000-0000-0000-0000-000000000001}""#,
              r#"("G"$"127.0.0.1")~"G"$"00000000-0000-0000-0000-ffff7f000001""#] {
        assert_eq!(eval(&mut db, &mut s, q), Value::Bool(true), "{q}");
    }
}

#[test]
fn least_squares_matches_the_recorded_coefficient_bits_and_reuses_the_design() {
    let (mut db, mut s) = fresh();
    let Value::List(rows) = eval(&mut db, &mut s, "lsq[(1 2f;3 4f);(1 2f;3 4f)]") else { panic!("matrix") };
    for (row, expected) in rows.iter().zip([[0.9999999999999996f64, 1.5339681767350137e-16], [0.,1.]]) {
        let Value::Vector(Column::Floats(values)) = row else { panic!("row") };
        assert_eq!(values.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), expected.map(f64::to_bits));
    }
    assert_eq!(eval(&mut db,&mut s,"first first (enlist 2 4 6f) lsq enlist 1 2 3f"), Value::Float(2.0));
}

#[test]
fn enum_symbol_amendment_preserves_ordinals_and_rejects_an_unknown_batch() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "domain:`a`b`c;e:`domain$`b`a;e[0]:`c");
    assert_eq!(eval(&mut db, &mut s, "e~`domain$`c`a"), Value::Bool(true));
    assert_eq!(db.evaluate(&mut s,"e[0 1]:`a`missing").unwrap_err().text(), "cast");
    assert_eq!(eval(&mut db, &mut s, "e~`domain$`c`a"), Value::Bool(true));
}

#[test]
fn week_offset_applies_to_dot_parts_and_casts_on_both_sides_of_the_epoch() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db,&mut s,r#"system"W""#),Value::Int(2));
    eval(&mut db,&mut s,r#"system"W 0";d:1999.12.31 2000.01.01"#);
    assert_eq!(eval(&mut db,&mut s,"d.week~1999.12.25 2000.01.01"), Value::Bool(true));
    assert_eq!(eval(&mut db,&mut s,"d.week~`week$d"), Value::Bool(true));
    assert_eq!(eval(&mut db,&mut s,r#"system"W""#), Value::Int(0));
}

#[test]
fn rand_returns_one_item_from_the_database_generator() {
    let (mut db, mut s) = fresh();
    for input in ["42", "3.5", "`3", "12:00", "1 5 9i", r#"("abc";"def")"#, "0Ng"] {
        let q = format!(r#"system"S 42";a:.q.rand {input};system"S 42";a~first 1?{input}"#);
        assert_eq!(eval(&mut db, &mut s, &q), Value::Bool(true), "{q}");
    }
    assert_eq!(shown(&mut db, &mut s, "type rand each 5#10i"), "6h");
}

#[test]
fn mixed_atom_sorts_use_q_datatype_order_and_grades_require_comparable_atoms() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, "type each asc (1;1b;\"b\";2009.01.01;\"a\";0)"),
               Value::Vector(Column::Shorts(vec![-1,-7,-7,-10,-10,-14].into())));
    assert_eq!(eval(&mut db, &mut s, "attr -9!-8!asc (1;1b;\"b\";2009.01.01;\"a\";0)"),
               Value::Symbol("s".into()));
    assert_eq!(error(&mut db, &mut s, "iasc (`b;1)"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "idesc (`b;1)"), ErrorKind::Type);
    assert_eq!(eval(&mut db, &mut s, "iasc (\"b\";\"a\";\"ab\")"),
               Value::Vector(Column::Longs(vec![1,0,2].into())));
}

#[test]
fn equality_compares_lambdas_without_calling_them() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("{missing}={missing}", "1b"),
        ("{x}<>{y}", "1b"),
        ("({x};{y})=({x};{z})", "10b"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
}

#[test]
fn dictionary_construction_checks_key_count_against_an_atom() {
    let mut db = Database::new();
    let mut session = Session::default();
    for expr in ["`a`b!1", "`a`b!`one", "()!42"] {
        assert_eq!(db.evaluate(&mut session, expr).unwrap_err().text(), "length", "{expr}");
    }
}

#[test]
fn named_roll_and_deal_share_the_bound_generator_and_preserve_ordinals() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "population:10 20 30 40 50");
    eval(&mut db, &mut s, "system\"S 42\"; ord:-5?5; follow:5?10");
    eval(&mut db, &mut s, "system\"S 42\"; draws:-5?`population");
    for expr in ["(value draws)~ord","ord~-9!-8!draws","follow~5?10","20h=type draws","5=count distinct draws"] {
        assert_eq!(eval(&mut db, &mut s, expr), Value::Bool(true), "{expr}");
    }
    assert_eq!(db.evaluate(&mut s,"-6?`population").unwrap_err().text(), "length");
    eval(&mut db, &mut s, "sym:`one`two`three; symdraw:-3?`sym");
    assert_eq!(eval(&mut db, &mut s, "(asc sym)~asc value symdraw"), Value::Bool(true));
}

#[test]
fn sampling_empty_populations_preserves_the_numeric_draw_stream_and_typed_nulls() {
    let (mut db, mut s) = fresh();
    for population in ["()", "`int$()", "`symbol$()"] {
        eval(&mut db,&mut s,"system\"S 17\"; junk:3?0; nextdraw:10?23");
        eval(&mut db,&mut s,&format!("system\"S 17\"; junk:3?{population}"));
        assert_eq!(eval(&mut db,&mut s,"nextdraw~10?23"),Value::Bool(true),"{population}");
        assert_eq!(eval(&mut db,&mut s,"count junk"),Value::Long(3));
    }
    assert_eq!(eval(&mut db,&mut s,"3?`int$()"),eval(&mut db,&mut s,"3#0Ni"));
    eval(&mut db,&mut s,"t:([]a:1 2 3;b:`x`y`z)");
    eval(&mut db,&mut s,"system\"S 12\"; i:-3?3");
    assert_eq!(eval(&mut db,&mut s,"system\"S 12\"; (-3?t)~t i"), Value::Bool(true));
}

#[test]
fn dropping_from_a_mixed_list_recovers_its_homogeneous_result_type() {
    let (mut db, mut s) = fresh();
    for (expr, expected) in [("1_(42;`f;`x)", "`f`x"),("-1_(1;2;`x)","1 2"),("1_parse \"f each x\"", "`f`x")] {
        assert_eq!(eval(&mut db, &mut s,expr),eval(&mut db, &mut s,expected),"{expr}");
    }
}

#[test]
fn append_assignment_preserves_nested_items_and_symbol_domains() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (program, expected) in [
        ("v:enlist 1 2 3;v,:4 5 6;v", "(1 2 3;4 5 6)"),
        ("v:enlist enlist 1 2; v,:enlist 3 4;v", "(enlist 1 2;enlist 3 4)"),
        ("sym:`a`b;e:`sym$`a`b;e,:`b;e", "`sym$`a`b`b"),
        ("e,:`b`a;e", "`sym$`a`b`b`b`a"),
        ("s:`a`c;s,:`sym$`b;s", "`a`c`b"),
    ] {
        let got = db.evaluate(&mut s, program).unwrap();
        assert_eq!(got, db.evaluate(&mut s, expected).unwrap(), "{program}");
    }
    assert_eq!(db.evaluate(&mut s, "e,:`a`missing").unwrap_err().text(), "cast");
    assert_eq!(db.evaluate(&mut s, "count e").unwrap(), Value::Long(5));
}

#[test]
fn intrinsic_over_keeps_nulls_order_and_callback_references() {
    use krustdb_engine::{Database, Session, Value};
    let mut db = Database::new();
    let mut session = Session::default();
    let mut run = |source| db.evaluate(&mut session, source).unwrap();
    assert_eq!(run("+/1 0N 3"), Value::Long(i64::MIN));
    assert_eq!(run("-/10 2 3"), Value::Long(5));
    assert_eq!(run(",/(1 2;3 4;5 6)"), run("1 2 3 4 5 6"));
    assert_eq!(run("a:1 2 3;{[x;y] $[y=3;-16!x;x]}/[a;1 2 3]"), Value::Int(6));
}

#[test]
fn boolean_where_returns_ascending_longs_or_dictionary_keys() {
    let (mut db, mut s) = fresh();
    let mut random = fastrand::Rng::with_seed(7451);
    for size in [0, 1, 7, 8, 15, 16, 17, 127, 4097] {
        for density in [0, 1, 6, 7, 50, 90, 100] {
            let mask = (0..size)
                .map(|_| random.u8(0..100) < density)
                .collect::<Vec<_>>();
            let expected = (0..size)
                .filter(|&i| mask[i])
                .map(|i| i as i64)
                .collect::<Vec<_>>();
            let flags = mask
                .iter()
                .map(|&b| if b { '1' } else { '0' })
                .collect::<String>();
            let q = format!("m:{size}#{flags}00b;where m");
            let result = eval(&mut db, &mut s, &q);
            assert_eq!(result, Value::Vector(Column::Longs(expected.into())));
        }
    }
    assert_eq!(shown(&mut db, &mut s, "where `a`b`c`d!1011b"), "`a`c`d");
}

#[test]
fn boolean_where_fits_the_result_without_growing_to_the_next_power_of_two() {
    let dir = tempfile::tempdir().unwrap();
    let saved = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path())
        .args(["-e", "`:mask set 1000000#1111111000b"])
        .output()
        .unwrap();
    assert!(saved.status.success(), "{saved:?}");
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path())
        .args([
            "-w",
            "8",
            "-e",
            "m:get `:mask;n:where m;(count n;sum n;last n)",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"700000 349998600000 999996\n");
}

#[test]
fn xprev_fills_out_of_range_rows_even_for_extreme_negative_offsets() {
    let (mut db, mut s) = fresh();
    for offset in ["-0W", "-9223372036854775806", "-4", "4", "0W"] {
        for value in ["1 2 3 4", "(1;`a;3;4.0)", "([]a:1 2 3 4)"] {
            let actual = eval(&mut db, &mut s, &format!("{offset} xprev {value}"));
            let expected = eval(&mut db, &mut s, &format!("5 xprev {value}"));
            assert!(actual.identical(&expected), "{offset} xprev {value}");
        }
        assert_eq!(
            shown(&mut db, &mut s, &format!("{offset} xprev 1 2 3 4")),
            "0N 0N 0N 0N"
        );
    }
    assert_eq!(shown(&mut db, &mut s, "-3 xprev 1 2 3 4"), "4 0N 0N 0N");
    assert_eq!(error(&mut db, &mut s, "0N xprev 1 2"), ErrorKind::Type);
}

#[test]
fn signed_take_and_rotate_preserve_types_attributes_and_dictionary_order() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "dom:`a`b;e:`dom$`a`b`a`a`b;t:([]a:`s#0 1 2 3 4;b:e;c:(1 2;3 4;5 6;7 8;9 0));k:1!t;d:`x`y`z`a`b!4 5 6 7 8",
    );
    for n in [-21i64, -10, -6, -5, -3, -1, 0, 1, 2, 5, 6, 9, 10, 19] {
        let start = if n < 0 { n.rem_euclid(5) } else { 0 };
        let indices =
            |first, len| Value::Vector(Column::Longs((0..len).map(|i| (first + i) % 5).collect()));
        let take = indices(start, n.abs());
        let rotate = indices(n.rem_euclid(5), 5);
        assert!(eval(&mut db, &mut s, &format!("{n}#til 5")).identical(&take));
        assert!(eval(&mut db, &mut s, &format!("{n} rotate til 5")).identical(&rotate));
        for v in ["e", "t", "t`a", "t`c"] {
            let quoted = format!("({v})");
            for (expr, first, len) in [
                (format!("{n}#{quoted}"), start, n.abs()),
                (format!("{n} rotate {quoted}"), n.rem_euclid(5), 5),
            ] {
                let expected = eval(
                    &mut db,
                    &mut s,
                    &format!("{quoted}[({first}+til {len}) mod 5]"),
                );
                assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
            }
        }
        for d in ["d", "k"] {
            let expr = format!("{n}#{d}");
            let expected = eval(&mut db, &mut s, &format!("({n}#key {d})!{n}#value {d}"));
            assert!(eval(&mut db, &mut s, &expr).identical(&expected), "{expr}");
        }
    }
}

#[test]
fn cyclic_take_and_rotate_do_not_require_one_index_per_output_row() {
    for (q, expected) in [
        (
            "m:1000000#1111111000b;n:where m;(count n;sum n;last n)",
            "700000 349998600000 999996",
        ),
        ("m:11b,999998#0b;where -1 rotate m", "1 2"),
        ("m:11b,999998#0b;where -1000000#m", "0 1"),
    ] {
        check_small_workspace(q, expected);
    }
}

#[test]
fn slices_and_single_drops_need_only_the_result_rows() {
    check_small_workspace("m:1000000#1b;sum m _ 500000", "999999i");
    for expr in ["1000000 sublist t", "0 _ t", "first 0 1000000 cut t"] {
        let query = format!("m:1000000#1b;t:([]a:m;b:m);sum ({expr})`b");
        check_small_workspace(&query, "1000000i");
    }
}

#[test]
fn slices_and_single_drops_preserve_empty_types_and_order() {
    let (mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "dom:`a`b;e:`dom$`a`b`a`b;t:([]a:`s#1 2 3 4;b:e;c:(1;2;3;`a))",
    );
    for (expr, model) in [
        ("e _ 0", "e[1 2 3]"),
        ("e _ 2", "e[0 1 3]"),
        ("e _ 3", "e[0 1 2]"),
        ("e _ -1", "e"),
        ("e _ 4", "e"),
        ("(enlist 0i) _ 0", "`int$()"),
        ("0 3 sublist t", "t[0 1 2]"),
        ("-1 _ t", "t[0 1 2]"),
        ("999 3 sublist t", "t[til 0]"),
        ("2 2 4 cut t", "(t[til 0];t[2 3];t[til 0])"),
    ] {
        let expected = eval(&mut db, &mut s, model);
        assert!(eval(&mut db, &mut s, expr).identical(&expected), "{expr}");
    }
}
