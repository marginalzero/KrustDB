//! Time preparation separately from binding and from the first ten queries.
use krustdb_engine::{Builtin, Column, Database, Items, Session, Sym, Table, Value};
use std::{sync::Arc, time::Instant};

fn run(eager: bool, rows: usize, pair: usize) {
    let mut db = Database::new();
    let mut s = Session::default();
    let begin = Instant::now();
    let qty: Items<i64> = (0..rows).map(|i| 1 + (i % 97) as i64).collect();
    let ready = Instant::now();
    let prepared = eager && qty.prepare_byte_scan();
    let packed = Instant::now();
    let t = Table::new(vec![("qty".into(), Column::Longs(qty))]).unwrap();
    db.apply(&mut s, &Value::Function(Builtin::Set), vec![
        Value::Symbol(Sym::new("t")), Value::Table(Arc::new(t)),
    ]).unwrap();
    let bound = Instant::now();
    let mut current = bound;
    let mut samples = [0; 10];
    let tail = rows % 97;
    let expected = Value::Long(((rows / 97) * 4753 + tail * (tail + 1) / 2) as i64);
    for elapsed in &mut samples {
        let answer = db.evaluate(&mut s, "exec sum qty from t").unwrap();
        assert!(answer.identical(&expected));
        let next = Instant::now();
        *elapsed = next.duration_since(current).as_nanos();
        current = next;
    }
    println!("{pair},{eager},{prepared},{},{},{},{}",
        ready.duration_since(begin).as_nanos(), packed.duration_since(ready).as_nanos(),
        bound.duration_since(packed).as_nanos(),
        samples.iter().map(u128::to_string).collect::<Vec<_>>().join(","));
}

fn main() {
    let mut args = std::env::args().skip(1);
    let rows = args.next().unwrap_or_else(|| "3000000".into()).parse().unwrap();
    let pairs = args.next().unwrap_or_else(|| "16".into()).parse().unwrap();
    run(false, rows, 0);
    run(true, rows, 0);
    for pair in 1..=pairs {
        run(pair % 2 == 0, rows, pair);
        run(pair % 2 != 0, rows, pair);
    }
}
