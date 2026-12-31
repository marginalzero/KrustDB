use krustdb_engine::{Column, Table, TableError, Value};

#[derive(Clone, Debug)]
struct Trade {
    sym: String,
    px: i64,
    qty: i64,
}

impl Trade {
    fn new(sym: &str, px: i64, qty: i64) -> Self {
        Self { sym: sym.to_owned(), px, qty }
    }
}

fn columns(rows: &[Trade]) -> Table {
    Table::new(vec![
        ("sym".into(), Column::Symbols(rows.iter().map(|r| r.sym.as_str().into()).collect())),
        ("px".into(), Column::Longs(rows.iter().map(|r| r.px).collect())),
        ("qty".into(), Column::Longs(rows.iter().map(|r| r.qty).collect())),
    ]).unwrap()
}

fn assert_contents(table: &Table, rows: &[Trade]) {
    assert_eq!(table.row_count(), rows.len());
    let [(sym, Column::Symbols(names)), (px, Column::Longs(prices)), (qty, Column::Longs(sizes))]
        = table.columns() else { panic!("unexpected column types or order") };
    assert_eq!((sym.as_str(), px.as_str(), qty.as_str()), ("sym", "px", "qty"));
    assert_eq!((names.len(), prices.len(), sizes.len()), (rows.len(), rows.len(), rows.len()));
    for (i, row) in rows.iter().enumerate() {
        assert_eq!((names[i].as_bytes(), prices[i], sizes[i]), (row.sym.as_bytes(), row.px, row.qty));
    }
}

#[test]
fn trade_calculation_preserves_source_and_returns_a_long_atom() {
    let input = [Trade::new("A", 10, 2), Trade::new("B", 20, 3), Trade::new("A", 30, 4)];
    let mut table = columns(&input[..2]);
    table.append(columns(&input[2..])).unwrap();

    let selected = table.select_symbol("sym", "A").unwrap();
    assert_eq!(selected.sum_product("px", "qty"), Ok(Value::Long(140)));
    assert_contents(&selected, &[input[0].clone(), input[2].clone()]);
    let empty = table.select_symbol("sym", "missing").unwrap();
    assert_contents(&empty, &[]);
    assert_eq!(empty.sum_product("px", "qty"), Ok(Value::Long(0)));
    assert_contents(&table, &input);
}

#[test]
fn invalid_schema_and_invalid_batches_are_rejected_in_full() {
    let input = [Trade::new("A", 10, 2)];
    let mut table = columns(&input);
    let bad_qty = Column::Symbols(vec!["wrong".into()].into());
    let batch = Table::new(vec![
        ("sym".into(), Column::Symbols(vec!["B".into()].into())),
        ("px".into(), Column::Longs(vec![99].into())),
        ("qty".into(), bad_qty),
    ]).unwrap();
    assert_eq!(table.append(batch), Err(TableError::Schema));
    let mut reordered = columns(&input).columns().to_vec();
    reordered.swap(1, 2);
    assert_eq!(table.append(Table::new(reordered).unwrap()), Err(TableError::Schema));
    assert_contents(&table, &input);

    assert_eq!(Table::new(vec![
        ("x".into(), Column::Longs(vec![].into())), ("x".into(), Column::Longs(vec![].into())),
    ]), Err(TableError::DuplicateColumn("x".into())));
    assert_eq!(Table::new(vec![
        ("x".into(), Column::Longs(vec![1].into())), ("y".into(), Column::Longs(vec![].into())),
    ]), Err(TableError::Length));
    assert_eq!(table.select_symbol("qty", "A"), Err(TableError::Type));
    assert_eq!(table.sum_product("bad", "px"), Err(TableError::MissingColumn("bad".into())));
}

#[test]
fn seeded_batches_and_filters_agree_with_independent_row_model() {
    for seed in 0..32 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let symbols = ["A", "B", "C", "D"];
        let mut rows = Vec::new();
        let mut table = columns(&[]);
        for _ in 0..40 {
            let batch: Vec<_> = (0..rng.usize(0..6)).map(|_| {
                Trade::new(symbols[rng.usize(0..3)], rng.i64(-100..=100), rng.i64(-10..=10))
            }).collect();
            if rng.usize(0..5) == 0 {
                // Replace the last column after the first two have conformed.
                let wrong = Table::new(vec![
                    ("sym".into(), Column::Symbols(batch.iter().map(|r| r.sym.as_str().into()).collect())),
                    ("px".into(), Column::Longs(batch.iter().map(|r| r.px).collect())),
                    ("qty".into(), Column::Symbols(vec!["bad".into(); batch.len()].into())),
                ]).unwrap();
                assert_eq!(table.append(wrong), Err(TableError::Schema));
            } else {
                table.append(columns(&batch)).unwrap();
                rows.extend(batch);
            }

            let symbol = symbols[rng.usize(0..4)];
            let expected: Vec<_> = rows.iter().filter(|r| r.sym == symbol).cloned().collect();
            let sum = expected.iter().map(|t| t.px * t.qty).sum();
            let actual = table.select_symbol("sym", symbol).unwrap();
            assert_contents(&actual, &expected);
            assert_eq!(actual.sum_product("px", "qty"), Ok(Value::Long(sum)), "seed {seed}");
            assert_contents(&table, &rows);
        }
    }
}

#[test]
fn null_products_are_skipped() {
    let t = columns(&[Trade::new("A", i64::MIN, 2), Trade::new("A", 8, i64::MIN), Trade::new("A", 3, 4)]);
    assert_eq!(t.sum_product("px", "qty"), Ok(Value::Long(12)));
}

#[test]
fn bulk_enum_domain_extension_retains_first_occurrence_and_original_bytes() {
    use krustdb_engine::{Database, Session, Value};
    let (mut db, mut session) = (Database::new(), Session::default());
    db.evaluate(&mut session, r#"a:`$enlist "c"$0x80;b:`$enlist "c"$0xff;extra:a,b,enlist a"#).unwrap();
    db.evaluate(&mut session, "d:`a`a`b;e:`d?(extra,`b`a)").unwrap();
    for check in ["5=count d", "d~`a`a`b,distinct extra", "(value e)~extra,`b`a"] {
        assert_eq!(db.evaluate(&mut session, check), Ok(Value::Bool(true)), "{check}");
    }
}

#[test]
fn atom_columns_preserve_tags_bits_and_complete_domains() {
    use krustdb_engine::{Attr, Domain, Sym};
    use std::sync::Arc;
    let domain = |s| {
        Arc::new(Domain::symbols(
            Sym::new("d"),
            vec![Sym::new("a"), Sym::new(s)],
        ))
    };
    assert!(Column::from_atoms(&[]).is_none());
    assert!(Column::from_atoms(&[Value::Unit]).is_none());
    for atom in [
        Value::Bool(true),
        Value::Guid([17; 16]),
        Value::Byte(255),
        Value::Short(-9),
        Value::Int(i32::MAX),
        Value::Long(i64::MAX - 1),
        Value::Real(f32::from_bits(0x7fc0_0007)),
        Value::Float(-0.0),
        Value::Char(255),
        Value::Symbol(Sym::from_bytes(&[254, 255])),
        Value::Timestamp(i64::MIN + 1),
        Value::Month(12),
        Value::Date(123),
        Value::Datetime(f64::from_bits(0x7ff8_0000_0000_0007)),
        Value::Timespan(i64::MIN + 1),
        Value::Minute(42),
        Value::Second(99),
        Value::Time(-9),
        Value::Enum(domain("b"), 0),
    ] {
        let null = Column::singleton(&atom).unwrap().null_item();
        for n in [1, 2, 15, 16, 17, 127, 4097] {
            let mut items = [atom.clone(), null.clone()]
                .into_iter()
                .cycle()
                .take(n)
                .collect::<Vec<_>>();
            let col = Column::from_atoms(&items).unwrap();
            assert_eq!(col.attr(), Attr::None);
            assert_eq!(col.len(), n);
            assert_eq!(col.type_code(), -atom.type_code());
            assert!(
                items
                    .iter()
                    .enumerate()
                    .all(|(i, v)| col.item(i).identical(v))
            );
            items[n - 1] = Value::List(Default::default());
            assert!(Column::from_atoms(&items).is_none());
        }
    }
    let first = Value::Enum(domain("b"), 0);
    let same = Value::Enum(domain("b"), 1);
    let changed = Value::Enum(domain("x"), 0);
    assert!(Column::from_atoms(&[first.clone(), same]).is_some());
    assert!(Column::from_atoms(&[first, changed]).is_none());
    assert!(Column::from_atoms(&[Value::Date(0), Value::Int(0)]).is_none());
}

#[test]
fn attributes_distinguish_mixed_types_and_agree_on_signed_zero() {
    use krustdb_engine::Attr;
    let mixed = Column::Mixed(vec![Value::Int(1), Value::Long(1), Value::Int(1)].into());
    assert!(!mixed.has(Attr::Unique));
    assert!(!mixed.has(Attr::Parted));
    let distinct = Column::Mixed(vec![Value::Long(1), Value::Int(1)].into());
    assert!(distinct.has(Attr::Unique));
    let zeros = Column::Floats(vec![0.0, -0.0].into());
    assert!(zeros.has(Attr::Sorted));
    assert!(!zeros.has(Attr::Unique));
    assert!(zeros.has(Attr::Parted));
}
