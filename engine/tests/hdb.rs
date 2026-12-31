//! Historical tables: a date-partitioned trade table and a splayed table,
//! built from independent file images.
use krustdb_engine::{
    Column, Database, Domain, ErrorKind, Session, Table, TestHost, Value,
    fs::{FileSystem, publish},
};
use std::{path::{Path, PathBuf}, sync::Arc};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

/// A sequential symbol vector: `ff 01 0b 00`, a count, NUL-terminated names.
fn symbols(names: &[&str]) -> Vec<u8> {
    let mut bytes = vec![0xff, 1, 11, 0];
    bytes.extend((names.len() as u32).to_le_bytes());
    for name in names {
        bytes.extend(name.as_bytes());
        bytes.push(0);
    }
    bytes
}

/// A flat long vector: `fe 20 07 00`, twelve zero bytes, the items.
fn longs(values: &[i64]) -> Vec<u8> {
    let mut bytes = vec![0xfe, 0x20, 7, 0];
    bytes.extend([0; 12]);
    for v in values { bytes.extend(v.to_le_bytes()); }
    bytes
}

/// An enumerated column over domain `sym`: `fe`, the name, padding, a flat
/// header with type 20 and the count, then int indices.
fn enumerated(indices: &[i32]) -> Vec<u8> {
    let mut bytes = vec![0xfe, b's', b'y', b'm', 0, 0, 0, 0, 0xfd, 0, 20, 0, 0, 0, 0, 0];
    bytes.extend((indices.len() as u64).to_le_bytes());
    for i in indices { bytes.extend(i.to_le_bytes()); }
    bytes
}

fn write(host: &TestHost, path: &str, bytes: &[u8]) {
    let path = Path::new(path);
    host.fs.create_dir(path.parent().unwrap());
    publish(&mut host.fs.clone(), path, bytes).unwrap();
}

/// The trade fixture split across two days: rows 0-1 on day one, row 2 on
/// day two.
fn market() -> TestHost {
    let host = TestHost::default();
    write(&host, "/market/sym", &symbols(&["A", "B"]));
    for (day, sym, px, qty) in [("2026.12.01", &[0, 1][..], &[10, 20][..], &[2, 3][..]), ("2026.12.02", &[0], &[30], &[4])] {
        let dir = format!("/market/{day}/trade");
        write(&host, &format!("{dir}/.d"), &symbols(&["sym", "px", "qty"]));
        write(&host, &format!("{dir}/sym"), &enumerated(sym));
        write(&host, &format!("{dir}/px"), &longs(px));
        write(&host, &format!("{dir}/qty"), &longs(qty));
    }
    host
}

fn open(host: &TestHost) -> (Database, Session) {
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut session = Session::default();
    eval(&mut db, &mut session, "\\l /market");
    host.fs.take_opened();
    (db, session)
}

fn day(text: &str) -> i32 {
    let Value::Date(d) = Database::new().evaluate(&mut Session::default(), text).unwrap() else { panic!() };
    d
}

#[test]
fn the_trade_calculation_spans_both_partitions() {
    let host = market();
    let (mut db, mut s) = open(&host);
    assert_eq!(eval(&mut db, &mut s, "attr .Q.pt"), Value::Symbol("s".into()));
    assert_eq!(eval(&mut db, &mut s, "exec sum px*qty from trade where sym=`A"), Value::Long(140));
    assert_eq!(eval(&mut db, &mut s, "count trade"), Value::Long(3));
    assert_eq!(eval(&mut db, &mut s, "date"), Value::Vector(Column::Dates(vec![day("2026.12.01"), day("2026.12.02")].into())));
    let catalog = db.published().unwrap();
    let names: Vec<&str> = catalog.names.iter().map(String::as_str).filter(|n| !n.starts_with(".Q.")).collect();
    assert_eq!(names, ["sym", "trade", "date"]);
    // The whole table, with the partition date first.
    let all = eval(&mut db, &mut s, "trade");
    let expected = Table::new(vec![
        ("date".into(), Column::Dates(vec![day("2026.12.01"), day("2026.12.01"), day("2026.12.02")].into())),
        // Stored symbols stay enumerated over the database's `sym` domain.
        ("sym".into(), Column::Enums(Arc::new(Domain::symbols("sym".into(), vec!["A".into(), "B".into()])), vec![0, 1, 0].into())),
        ("px".into(), Column::Longs(vec![10, 20, 30].into())),
        ("qty".into(), Column::Longs(vec![2, 3, 4].into())),
    ]).unwrap();
    assert_eq!(all, Value::Table(Arc::new(expected)));
}

#[test]
fn a_query_for_one_day_opens_only_the_columns_it_needs() {
    let host = market();
    let (mut db, mut s) = open(&host);
    let px = |v: &[i64]| Value::Table(Arc::new(Table::new(vec![("px".into(), Column::Longs(v.to_vec().into()))]).unwrap()));
    assert_eq!(eval(&mut db, &mut s, "select px from trade where date=2026.12.02"), px(&[30]));
    assert_eq!(host.fs.take_opened(), [PathBuf::from("/market/2026.12.02/trade/px")]);

    /*
     * An unreadable day-one price file and a missing unused qty file do not
     * affect the day-two query.
     */
    host.fs.overwrite(Path::new("/market/2026.12.01/trade/px"), &[1, 2, 3]);
    host.fs.clone().remove(Path::new("/market/2026.12.02/trade/qty")).unwrap();
    assert_eq!(eval(&mut db, &mut s, "select px from trade where date=2026.12.02"), px(&[30]));
    /*
     * A query that needs a missing file reports it.
     * A missing file is reported with its path relative to the database, as
     * q does after `\\l` moves into it.
     */
    let error = db.evaluate(&mut s, "select qty from trade where date=2026.12.02").unwrap_err();
    assert_eq!((error.kind(), error.text()), (ErrorKind::Os, "./2026.12.02/trade/qty. OS reports: No such file or directory"));
    let error = db.evaluate(&mut s, "select px from trade where date=2026.12.01").unwrap_err();
    assert!(error.text().contains("unsupported") || error.frame().is_some_and(|f| f.contains("2026.12.01/trade/px")) || error.text().contains("malformed"), "{error:?}");
}

#[test]
fn filters_on_stored_columns_read_only_what_they_name() {
    let host = market();
    let (mut db, mut s) = open(&host);
    assert_eq!(eval(&mut db, &mut s, "exec qty from trade where px>15"), Value::Vector(Column::Longs(vec![3, 4].into())));
    let mut opened = host.fs.take_opened();
    opened.sort();
    let expected: Vec<PathBuf> = ["2026.12.01/trade/px", "2026.12.01/trade/qty", "2026.12.02/trade/px", "2026.12.02/trade/qty"]
        .iter().map(|p| PathBuf::from(format!("/market/{p}"))).collect();
    assert_eq!(opened, expected, "no sym column or domain was read");
    // No matching partition still gives the declared column types.
    let empty = eval(&mut db, &mut s, "select from trade where date=2027.01.01");
    let Value::Table(empty) = empty else { panic!() };
    assert_eq!(empty.row_count(), 0);
    assert!(matches!(empty.columns(), [(_, Column::Dates(_)), (_, Column::Enums(..)), (_, Column::Longs(_)), (_, Column::Longs(_))]));
}

#[test]
fn a_splayed_table_and_plain_files_load_from_one_root() {
    let host = TestHost::default();
    write(&host, "/db/sym", &symbols(&["x", "y"]));
    write(&host, "/db/limit", &[0xff, 1, 0xf9, 9, 0, 0, 0, 0, 0, 0, 0]);
    write(&host, "/db/t/.d", &symbols(&["k", "v"]));
    write(&host, "/db/t/k", &enumerated(&[1, 1, 0]));
    write(&host, "/db/t/v", &longs(&[5, 6, 7]));
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    let catalog = db.open_database(Path::new("/db")).unwrap();
    assert_eq!(catalog.names, ["limit", "sym", "t"]);
    assert_eq!(eval(&mut db, &mut s, "exec sum v from t where k=`y"), Value::Long(11));
    assert_eq!(eval(&mut db, &mut s, "select v from t where v>limit-4"), eval(&mut db, &mut s, "([]v:6 7)"));
    // An index outside the domain is an error, not a guess.
    host.fs.overwrite(Path::new("/db/t/k"), &enumerated(&[0, 5, 1]));
    assert_eq!(db.evaluate(&mut s, "select from t").unwrap_err().kind(), ErrorKind::Domain);
}

#[test]
fn first_partition_extrema_predicate_uses_all_visible_labels() {
    let host = market();
    let (mut db, mut s) = open(&host);
    assert_eq!(eval(&mut db,&mut s,"exec sum px from trade where date=max date"), Value::Long(30));
    assert_eq!(host.fs.take_opened(), [PathBuf::from("/market/2026.12.02/trade/px")]);
    assert_eq!(eval(&mut db,&mut s,"exec sum qty from trade where date=min date"), Value::Long(5));
    assert_eq!(eval(&mut db,&mut s,".Q.view enlist 2026.12.01;exec sum qty from trade where date=max date"), Value::Long(5));
}

#[test]
fn partition_pruning_retains_an_intact_columns_storage_attribute() {
    let host = market();
    let column = Column::Longs(vec![10,20].into()).with_attr(krustdb_engine::Attr::Parted);
    let bytes = krustdb_engine::storage::encode(&Value::Vector(column)).unwrap();
    host.fs.overwrite(Path::new("/market/2026.12.01/trade/px"), &bytes);
    let (mut db, mut s) = open(&host);
    assert_eq!(eval(&mut db, &mut s, "attr (select px from trade where date=2026.12.01)`px"),
               Value::Symbol("p".into()));
    assert_eq!(eval(&mut db, &mut s, "attr (select px from trade where date=2026.12.01,qty=2)`px"),
               Value::Symbol("".into()));
}

#[test]
fn partition_metadata_reads_schema_from_one_generation_and_keeps_mapped_schema() {
    let host = market();
    let (mut db, mut s) = open(&host);
    assert_eq!(eval(&mut db, &mut s, "(value meta trade)`t"), Value::Vector(Column::Chars(b"dsjj".to_vec().into())));
    assert!(host.fs.take_opened().iter().all(|p| !p.starts_with("/market/2026.12.01")));
    eval(&mut db, &mut s, ".Q.MAP[]");
    host.fs.overwrite(Path::new("/market/2026.12.02/trade/px"), &[0,1]);
    assert_eq!(eval(&mut db, &mut s, "(value meta trade)`t"), Value::Vector(Column::Chars(b"dsjj".to_vec().into())));
}

#[test]
fn empty_partitions_do_not_strip_attributes_from_the_only_nonempty_part() {
    for active in ["2026.12.01", "2026.12.02"] {
        let host = market();
        for date in ["2026.12.01", "2026.12.02"] {
            let col = if date == active { vec![1,2] } else { Vec::new() };
            let column = Column::Longs(col.into()).with_attr(krustdb_engine::Attr::Parted);
            let bytes = krustdb_engine::storage::encode(&Value::Vector(column)).unwrap();
            host.fs.overwrite(Path::new(&format!("/market/{date}/trade/px")), &bytes);
        }
        let (mut db, mut s) = open(&host);
        assert_eq!(eval(&mut db, &mut s, "attr (select px from trade)`px"), Value::Symbol("p".into()));
        assert_eq!(eval(&mut db, &mut s, "exec sum px from trade"), Value::Long(3));
    }
}
