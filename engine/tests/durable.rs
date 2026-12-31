//! Logged database mode: replay, the commit path, rollback and recovery.
use krustdb_engine::{
    Column, Database, ErrorKind, FilePolicy, LogReport, LogSync, Session, TestHost, Value,
    fs::{Fault, FileSystem, publish},
};
use std::path::Path;

const LOG: &str = "/db.log";

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

/// Start a process: run the startup script, then open and replay the log.
fn start(host: &TestHost, sync: LogSync) -> (Database, Session, LogReport) {
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut session = Session::default();
    eval(&mut db, &mut session, "counter:0");
    eval(&mut db, &mut session, "trade:([]sym:`A`B;px:10 20;qty:2 3)");
    let report = db.open_log(Path::new(LOG), sync).unwrap();
    (db, session, report)
}

fn record(text: &str) -> Vec<u8> {
    let mut bytes = vec![10, 0];
    bytes.extend((text.len() as u32).to_le_bytes());
    bytes.extend(text.as_bytes());
    bytes
}

fn log_bytes(host: &TestHost) -> Vec<u8> {
    host.fs.contents(Path::new(LOG)).unwrap()
}

/// Whether a record is a log's generation marker, which names the
/// generation and the database.
fn is_marker(record: &Value) -> bool {
    matches!(record, Value::List(items) if matches!(&items[..], [Value::Lambda(f), Value::Long(_), Value::Guid(_)] if f.source() == "{[generation;database]}"))
}

/// Where a log's records start: after the header and its marker.
fn body_start(bytes: &[u8]) -> usize {
    let (marker, used) = krustdb_engine::codec::decode(&bytes[8..], true).expect("a marker");
    assert!(is_marker(&marker), "{marker}");
    8 + used
}

/// The records of a log after its marker.
fn records_of(bytes: &[u8]) -> Vec<Value> {
    let start = body_start(bytes);
    let (records, end, error) = krustdb_engine::codec::decode_all(&bytes[start..], true);
    assert!(error.is_none() && end == bytes.len() - start);
    records
}

/// The mutations of each commit record in the log, shown as q text.
fn committed(host: &TestHost) -> Vec<String> {
    records_of(&log_bytes(host)).into_iter().map(|record| {
        let Value::List(items) = record else { panic!("not a function record: {record}") };
        assert!(matches!(items[0], Value::Lambda(_)), "{}", items[0]);
        let Value::List(mutations) = &items[1] else { panic!() };
        mutations.iter().map(|m| match m {
            Value::List(parts) => parts.iter().map(|p| p.to_string().replace('\n', ";")).collect::<Vec<_>>().join(" "),
            other => other.to_string(),
        }).collect::<Vec<_>>().join(" | ")
    }).collect()
}

#[test]
fn acknowledged_changes_survive_restarts_exactly_once() {
    let host = TestHost::default();
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report, LogReport { records: 0, truncated_bytes: 0, ..LogReport::default() });
    // A new log holds its header and the marker of generation 0.
    assert_eq!(log_bytes(&host)[..8], [0xff, 1, 0, 0, 0, 0, 0, 0]);
    assert!(records_of(&log_bytes(&host)).is_empty());
    eval(&mut db, &mut s, "counter:counter+3");
    // Reads are not logged.
    eval(&mut db, &mut s, "counter*2");
    drop(db);
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report.records, 1);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(3));
    eval(&mut db, &mut s, "counter:counter+5");
    drop(db);
    for _ in 0..2 {
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(8));
    }
    // The log holds what each request committed, not its source.
    assert_eq!(committed(&host), ["`set `counter 3", "`set `counter 8"]);
}

#[test]
fn a_durable_append_is_synced_before_the_reply_and_a_buffered_one_is_not() {
    for (sync, survives) in [(LogSync::Durable, true), (LogSync::Buffered, false)] {
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, sync);
        eval(&mut db, &mut s, "`trade insert (`C;40;5)");
        host.fs.crash();
        let (mut db, mut s, _) = start(&host, sync);
        let rows = if survives { 3 } else { 2 };
        assert_eq!(eval(&mut db, &mut s, "count trade"), Value::Long(rows), "{sync:?}");
    }
}

#[test]
fn a_failed_request_changes_nothing_and_is_not_logged() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    let before = log_bytes(&host);
    let error = db.evaluate(&mut s, "counter:counter+1; `trade insert (`C;40;`bad)").unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Type);
    assert_eq!(eval(&mut db, &mut s, "(counter;count trade)"), Value::Vector(Column::Longs(vec![0, 2].into())));
    assert_eq!(log_bytes(&host), before);
}

#[test]
fn a_failed_log_write_undoes_the_request() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "counter:1");
    let good = log_bytes(&host);
    host.fs.fail_next(Fault::Write { accept: 3 });
    let error = db.evaluate(&mut s, "counter:2; v::counter").unwrap_err();
    assert!(error.text().starts_with("log: injected write failure"), "{error}");
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(1));
    assert!(!db.is_view("v"));
    assert_eq!(log_bytes(&host), good, "the partial record was cut off");
    // The log still accepts changes.
    eval(&mut db, &mut s, "counter:3");

    // If the partial record cannot be removed, further changes are refused.
    host.fs.fail_next(Fault::Write { accept: 3 });
    host.fs.fail_next(Fault::Truncate);
    assert!(db.evaluate(&mut s, "counter:4").is_err());
    let refused = db.evaluate(&mut s, "counter:5").unwrap_err();
    assert!(refused.text().contains("restart to recover"), "{refused}");
    assert_eq!(eval(&mut db, &mut s, "counter+0"), Value::Long(3));
}

#[test]
fn recovery_cuts_an_incomplete_tail_and_reports_other_damage() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "counter:counter+3");
    eval(&mut db, &mut s, "counter:counter+5");
    let complete = log_bytes(&host);
    drop(db);

    /*
     * A record cut short by a crash is removed on the next start. The two
     * records have the same length.
     */
    let body = body_start(&complete);
    let each = (complete.len() - body) / 2;
    host.fs.overwrite(Path::new(LOG), &complete[..complete.len() - 4]);
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report, LogReport { records: 1, truncated_bytes: each as u64 - 4, ..LogReport::default() });
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(3));
    assert_eq!(log_bytes(&host).len(), body + each);
    drop(db);

    // A damaged record before the end is reported and the file kept.
    let mut corrupt = complete.clone();
    corrupt[8] = 0x70;
    host.fs.overwrite(Path::new(LOG), &corrupt);
    let mut db = Database::with_host(Box::new(host.clone()));
    let error = db.open_log(Path::new(LOG), LogSync::Durable).unwrap_err();
    assert!(error.text().contains("corrupt record at offset 8"), "{error}");
    assert_eq!(log_bytes(&host), corrupt);

    // A well-formed record that fails reports its offset and keeps the file.
    let failing = [&complete[..8], &record("missing+1")[..]].concat();
    host.fs.overwrite(Path::new(LOG), &failing);
    let error = db.open_log(Path::new(LOG), LogSync::Durable).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Name);
    assert!(error.text().contains("replay failed at offset 8: 'missing"), "{error}");
    assert_eq!(log_bytes(&host), failing);
}

#[test]
fn replay_restores_the_namespace_and_mode_of_each_request() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "\\d .stats");
    eval(&mut db, &mut s, "x:5");
    eval(&mut db, &mut s, "\\d .");
    eval(&mut db, &mut s, "\\");
    eval(&mut db, &mut s, "n:#1 2 3");
    let applied = eval(&mut db, &mut s, "q)insert");
    db.apply(&mut s, &applied, vec![Value::Symbol("trade".into()), Value::List((vec![
        Value::Symbol("C".into()), Value::Long(30), Value::Long(4),
    ]).into())]).unwrap();
    drop(db);
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    // `\d .stats`, x, `\d .` (n was requested at the root again), n, the insert.
    assert_eq!(report.records, 5);
    assert_eq!(eval(&mut db, &mut s, "(.stats.x;n)"), Value::Vector(Column::Longs(vec![5, 3].into())));
    assert_eq!(eval(&mut db, &mut s, "exec qty from trade where sym=`C"), Value::Vector(Column::Longs(vec![4].into())));
}

#[test]
fn opening_a_log_needs_file_access_and_a_new_log_is_durable() {
    let host = TestHost::new(FilePolicy::LocalOnly);
    let mut db = Database::with_host(Box::new(host.clone()));
    let denied = db.with_context(krustdb_engine::RequestContext::remote(4, "u".into(), None), |db| {
        db.open_log(Path::new(LOG), LogSync::Durable)
    });
    assert_eq!(denied.unwrap_err().kind(), ErrorKind::Access);
    db.open_log(Path::new(LOG), LogSync::Durable).unwrap();
    host.fs.crash();
    // A new log holds its header and the marker of generation 0.
    assert_eq!(log_bytes(&host)[..8], [0xff, 1, 0, 0, 0, 0, 0, 0]);
    assert!(records_of(&log_bytes(&host)).is_empty());
    let mut disk = host.fs.clone();
    publish(&mut disk, Path::new("/other"), b"x").unwrap();
    assert!(disk.list(Path::new("/")).unwrap().contains(&"db.log".to_owned()));
}

#[test]
fn recovery_restores_the_values_acknowledged_not_a_reevaluation() {
    // Replaying a request must preserve the original clock reading.
    let host = TestHost::default();
    host.set_wall_clock(1_767_225_600_000_000_000);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    let stamp = eval(&mut db, &mut s, "stamp:.z.p");
    /*
     * A function that reads the clock and a counter, applied like an IPC
     * request through a handler.
     */
    eval(&mut db, &mut s, "bump:{[x] counter::counter+x; seen::.z.p; counter}");
    let bump = eval(&mut db, &mut s, "bump");
    db.apply(&mut s, &bump, vec![Value::Long(4)]).unwrap();
    let seen = eval(&mut db, &mut s, "seen");
    // Several bindings in one request are one record.
    eval(&mut db, &mut s, "a:1;b:a+1;c:.z.p");
    let c = eval(&mut db, &mut s, "c");
    eval(&mut db, &mut s, "`trade insert (`C;30;4)");
    eval(&mut db, &mut s, "gone:1");
    eval(&mut db, &mut s, "delete gone from `.");
    drop(db);
    for later in [1_800_000_000_000_000_000i64, 1_900_000_000_000_000_000] {
        host.set_wall_clock(later);
        let (mut db, mut s, report) = start(&host, LogSync::Durable);
        assert_eq!(report.records, 7);
        assert_eq!(eval(&mut db, &mut s, "stamp"), stamp);
        assert_eq!(eval(&mut db, &mut s, "seen"), seen);
        assert_eq!(eval(&mut db, &mut s, "c"), c);
        assert_eq!(eval(&mut db, &mut s, "(counter;a;b)"), Value::Vector(Column::Longs(vec![4, 1, 2].into())));
        assert_eq!(eval(&mut db, &mut s, "exec qty from trade where sym=`C"), Value::Vector(Column::Longs(vec![4].into())));
        assert_eq!(db.evaluate(&mut s, "gone").unwrap_err().kind(), ErrorKind::Name);
    }
    let records = committed(&host);
    assert!(records[2].starts_with("`set `counter 4 | `set `seen"), "{}", records[2]);
    assert!(records[4].starts_with("`insert `trade "), "{}", records[4]);
    assert_eq!(records[6], "`value \"delete gone from `.\"");
}

#[test]
fn source_records_from_older_logs_still_replay() {
    let host = TestHost::default();
    let log = [&[0xff, 1, 0, 0, 0, 0, 0, 0][..], &record("counter:counter+3"), &record("counter:counter*2")].concat();
    publish(&mut host.fs.clone(), Path::new(LOG), &log).unwrap();
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report.records, 2);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(6));
    // New changes are appended as commit records after the old ones.
    eval(&mut db, &mut s, "counter:counter+1");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(7));
}

#[test]
fn enumerations_are_committed_with_their_domains_at_any_depth() {
    /*
     * An enumeration travels as its original integer ordinals. Its mutation
     * carries the function that restores the domain, so the request is a
     * commit record and its clock reading survives.
     */
    let host = TestHost::default();
    host.set_wall_clock(1_767_225_600_000_000_000);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "sym:`a`b`c");
    eval(&mut db, &mut s, concat!(
        "e:`sym$`b`a`b; one:`sym$`c; q:([]s:`sym$`a`b;v:1 2); kt:([k:`sym$`a`b] v:`sym$`c`c; w:1.5 0n);",
        "mixed:(1;`sym$`a`c;`sym$`b); d:`x`y!(`sym$`a;`sym$`b`c); stamp:.z.p",
    ));
    eval(&mut db, &mut s, "`q insert (`sym$`c;3)");
    let names = ["e", "one", "q", "kt", "mixed", "d", "stamp"];
    let before: Vec<Value> = names.iter().map(|n| eval(&mut db, &mut s, n)).collect();
    drop(db);
    for later in [1_800_000_000_000_000_000i64, 1_900_000_000_000_000_000] {
        host.set_wall_clock(later);
        let (mut db, mut s, report) = start(&host, LogSync::Durable);
        assert_eq!(report.records, 3);
        for (name, value) in names.iter().zip(&before) {
            let now = eval(&mut db, &mut s, name);
            assert!(now.identical(value), "{name}: {now} after replay, {value} before");
        }
        let types = eval(&mut db, &mut s, "(type e;type one;type q`s;type (key kt)`k;type (value kt)`v;type mixed 1;type d`y)");
        assert_eq!(types, Value::Vector(Column::Shorts(vec![20, -20, 20, 20, 20, 20, 20].into())));
    }
    /*
     * Every request is a commit record (`committed` checks); restored
     * mutations follow the plain ones.
     */
    let records = committed(&host);
    assert!(records[1].starts_with("`set `stamp "), "{}", records[1]);
    assert!(records[1].contains("{[k;f;v] k set f v} `kt {({@[x;`k;{`sym!x}]}[key x])!{@[x;`v;{`sym!x}]}[value x]}"), "{}", records[1]);
    assert!(records[2].starts_with("{[k;f;v] k insert f v} `q {@[x;`s;{`sym!x}]}"), "{}", records[2]);
}

#[test]
fn a_null_float_in_a_request_keeps_its_commit_record() {
    /*
     * A null float is not `==` to itself, but it is the same bits after a
     * round trip; the request must not replay from source and read the
     * clock again.
     */
    let host = TestHost::default();
    host.set_wall_clock(1_767_225_600_000_000_000);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    let stamp = eval(&mut db, &mut s, "stamp:.z.p;missingPrice:0n;stamp");
    eval(&mut db, &mut s, "nulls:(0n;-0.0;0Ne;0Nz;`a`b!0n 1.5;{x+y}[0n]); seen:.z.p");
    let before: Vec<Value> = ["missingPrice", "nulls", "seen"].iter().map(|n| eval(&mut db, &mut s, n)).collect();
    drop(db);
    for later in [1_800_000_000_000_000_000i64, 1_900_000_000_000_000_000] {
        host.set_wall_clock(later);
        let (mut db, mut s, report) = start(&host, LogSync::Durable);
        assert_eq!(report.records, 2);
        assert_eq!(eval(&mut db, &mut s, "stamp"), stamp);
        for (name, value) in ["missingPrice", "nulls", "seen"].iter().zip(&before) {
            let now = eval(&mut db, &mut s, name);
            assert!(now.identical(value), "{name}: {now} after replay, {value} before");
        }
    }
    assert_eq!(committed(&host).len(), 2);
}

#[test]
fn values_a_commit_record_cannot_hold_exactly_replay_from_their_source() {
    /*
     * An on-disk table's descriptor does not decode, and an enumeration
     * inside a function decodes as plain symbols: those requests keep their
     * source records.
     */
    let host = TestHost::new(FilePolicy::AllOrigins);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "`:/t/ set ([]a:1 2)");
    assert_eq!(eval(&mut db, &mut s, "tt:get `:/t/;count tt"), Value::Long(2));
    eval(&mut db, &mut s, "sym:`a`b");
    eval(&mut db, &mut s, "p:{x,y}[`sym$`b]");
    eval(&mut db, &mut s, "plain:42");
    drop(db);
    for _ in 0..2 {
        let (mut db, mut s, report) = start(&host, LogSync::Durable);
        assert_eq!(report.records, 4);
        assert_eq!(eval(&mut db, &mut s, "count tt"), Value::Long(2));
        assert_eq!(eval(&mut db, &mut s, "type last value p"), Value::Short(-20));
        assert_eq!(eval(&mut db, &mut s, "plain"), Value::Long(42));
    }
    let bytes = log_bytes(&host);
    let records = records_of(&bytes);
    let kinds: Vec<&str> = records.iter().map(|r| if matches!(r, Value::List(_)) { "commit" } else { "source" }).collect();
    assert_eq!(kinds, ["source", "commit", "source", "commit"]);
}

#[test]
fn a_copy_enumerated_against_an_older_domain_keeps_that_domain() {
    /*
     * `copy` holds `orig`'s domain, `a b`, after `sym` became `a c`. A
     * record enumerating it again against `sym` would give `a c`: the
     * values read the same, but `insert` compares whole domains. The
     * request replays from source instead.
     */
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    for request in ["sym:`a`b", "orig:([]s:`sym$`a`a)", "sym:`a`c", "copy:orig"] {
        eval(&mut db, &mut s, request);
    }
    let before = [eval(&mut db, &mut s, "orig"), eval(&mut db, &mut s, "copy")];
    drop(db);
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report.records, 4);
    let after = [eval(&mut db, &mut s, "orig"), eval(&mut db, &mut s, "copy")];
    for (now, then) in after.iter().zip(&before) {
        assert!(now.identical(then), "{now} after replay, {then} before");
    }
    assert_eq!(eval(&mut db, &mut s, "`orig insert copy"), Value::Vector(Column::Longs(vec![2, 3].into())));
    let bytes = log_bytes(&host);
    let records = records_of(&bytes);
    let kinds: Vec<&str> = records.iter().map(|r| if matches!(r, Value::List(_)) { "commit" } else { "source" }).collect();
    // The insert appends rows on the old domain too, so it is also source.
    assert_eq!(kinds, ["commit", "commit", "commit", "source", "source"]);
}

#[test]
fn keyed_updates_log_only_the_accepted_batch_and_replay_duplicate_keys() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "k:([id:til 10000]v:til 10000)");
    let before = log_bytes(&host).len();
    eval(&mut db, &mut s, "`k upsert ([id:0 0 10000]v:99 42 17)");
    assert!(log_bytes(&host).len() - before < 1024);
    let expected = eval(&mut db, &mut s, "k");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert!(eval(&mut db, &mut s, "k").identical(&expected));
    eval(&mut db, &mut s, "k:([id:enlist 0]v:enlist 3);`k upsert ([id:enlist 1]v:enlist 4)");
    let full = eval(&mut db, &mut s, "k");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert!(eval(&mut db, &mut s, "k").identical(&full));
}

#[test]
fn legacy_journal_migration_preserves_exact_records_and_retries_failed_publication() {
    let host = TestHost::default();
    let mut bytes = vec![255,1,0,0,0,0,0,0];
    let update = record("counter:counter+1");
    for _ in 0..7000 { bytes.extend_from_slice(&update); }
    let valid = bytes.len();
    bytes.extend_from_slice(&update[..4]);
    publish(&mut host.fs.clone(), Path::new(LOG), &bytes).unwrap();

    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "counter:0");
    host.fs.fail_next(Fault::Rename);
    assert!(db.open_log(Path::new(LOG), LogSync::Durable).is_err());
    assert_eq!(log_bytes(&host), bytes);
    assert_eq!(eval(&mut db,&mut s,"counter"),Value::Long(0));

    let report = db.open_log(Path::new(LOG), LogSync::Durable).unwrap();
    assert_eq!((report.records,report.truncated_bytes),(7000,4));
    let upgraded = log_bytes(&host);
    assert_eq!(&upgraded[body_start(&upgraded)..], &bytes[8..valid]);
    assert_eq!(eval(&mut db,&mut s,"counter"),Value::Long(7000));
    drop(db);
    let (mut db, mut s, report) = start(&host, LogSync::Durable);
    assert_eq!(report.records,7000);
    assert_eq!(eval(&mut db,&mut s,"counter"), Value::Long(7000));
}

#[test]
fn numeric_named_draws_retain_domain_and_ordinals_after_checkpoint_restore() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("events");
    let backup = dir.path().join("copy");
    let mut session = Session::default();
    let mut db = Database::new();
    db.open_log(&log, LogSync::Durable).unwrap();
    db.evaluate(&mut session,"ordpool:10 20 30").unwrap();
    db.evaluate(&mut session,"batch:-3?`ordpool").unwrap();
    let before = db.evaluate(&mut session,"-3!batch").unwrap();
    db.evaluate(&mut session,r"\l").unwrap();
    db.backup_log(&backup).unwrap();
    drop(db);
    let mut restored = Database::new();
    restored.open_log(&backup.join("events"), LogSync::Durable).unwrap();
    assert_eq!(restored.evaluate(&mut session,"-3!batch").unwrap(),before);
    assert_eq!(restored.evaluate(&mut session,"(asc value batch)~til 3").unwrap(),Value::Bool(true));
}

#[test]
fn restores_large_fixed_width_columns_across_checkpoint_and_backup() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    let mut s = Session::default();
    db.open_log(&dir.path().join("live"), LogSync::Durable).unwrap();
    db.evaluate(&mut s, "v:til 65539;t:([]n:v;r:reverse v)").unwrap();
    db.evaluate(&mut s, "\\l").unwrap();
    db.backup_log(&dir.path().join("copy")).unwrap();
    let mut restored = Database::new();
    restored.open_log(&dir.path().join("copy/live"), LogSync::Durable).unwrap();
    for expr in ["v~til 65539", "(t`n)~v", "(t`r)~reverse v"] {
        assert_eq!(restored.evaluate(&mut s, expr).unwrap(), Value::Bool(true), "{expr}");
    }
}

#[test]
fn restores_ragged_columns_and_multiblock_rows_from_backup() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = Database::new();
    let mut s = Session::default();
    db.open_log(&dir.path().join("live"), LogSync::Durable).unwrap();
    let setup = "r:(til 20003;`a`b;0#0j);t:([]id:1 2 3;cells:r)";
    db.evaluate(&mut s, setup).unwrap();
    db.evaluate(&mut s, r"\l").unwrap();
    db.backup_log(&dir.path().join("copy")).unwrap();
    drop(db);
    let mut restored = Database::new();
    restored.open_log(&dir.path().join("copy/live"), LogSync::Durable).unwrap();
    assert_eq!(eval(&mut restored, &mut s, "(r~t`cells)&r~(til 20003;`a`b;0#0j)"), Value::Bool(true));
}

#[test]
fn append_rollback_restores_pre_request_attributes() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "t:`s#([]a:`s#1 2 3;b:`u#1 2 3;c:`p#1 2 3;d:`g#1 2 3)");
    let before = eval(&mut db, &mut s, "-8!t");
    let good = log_bytes(&host);
    let insert = "`t insert (0;3;2;3)";
    for tail in [";doesnotexist", ";`t insert (4;5;6;7);t:42;doesnotexist"] {
        let err = db.evaluate(&mut s, &format!("{insert}{tail}")).unwrap_err();
        assert_eq!(err.text(), "doesnotexist");
        assert_eq!(eval(&mut db, &mut s, "-8!t"), before);
    }
    host.fs.fail_next(Fault::Write { accept: 3 });
    let err = db.evaluate(&mut s, insert).unwrap_err();
    assert!(err.text().contains("injected write failure"), "{err}");
    assert_eq!(eval(&mut db, &mut s, "-8!t"), before);
    assert_eq!(log_bytes(&host), good);
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, "-8!t"), before);
}

#[test]
fn streamed_set_rewinds_a_partial_body_and_replays_canonical_bytes() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    let before = log_bytes(&host);
    host.fs.fail_nth(Fault::Write { accept: 3 }, 3);
    assert!(db.evaluate(&mut s, "counter:til 40000").is_err());
    assert_eq!(log_bytes(&host), before);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(0));
    eval(&mut db, &mut s, "counter:til 40000");
    let bytes = log_bytes(&host);
    let mut encoded = vec![];
    let records = records_of(&bytes);
    assert_eq!(records.len(), 1);
    krustdb_engine::codec::encode(&records[0], &mut encoded).unwrap();
    assert_eq!(&bytes[before.len()..], encoded);
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, "last counter"), Value::Long(39999));
}

#[test]
fn streamed_set_and_scalar_metadata_share_one_rewind_and_durable_barrier() {
    let source = "seq:3;payload:til 8193;seq:4;counter:0N";
    // Prefix, column header, full block, last item, trailing scalar.
    for failure in 0..=5 {
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        eval(&mut db, &mut s, "counter:1");
        let before = log_bytes(&host);
        if failure == 5 {
            host.fs.fail_next(Fault::SyncFile);
        } else {
            host.fs.fail_nth(Fault::Write { accept: 3 }, failure);
        }
        let error = db.evaluate(&mut s, source).unwrap_err();
        assert!(error.text().starts_with("log: injected"), "{error}");
        assert_eq!(log_bytes(&host), before);
        assert!(db.global("payload").is_none() && db.global("seq").is_none());
        assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(1));
        eval(&mut db, &mut s, source);
        let bytes = log_bytes(&host);
        let records = records_of(&bytes);
        assert_eq!(records.len(), 2);
        let mut encoded = vec![];
        krustdb_engine::codec::encode(&records[1], &mut encoded).unwrap();
        assert_eq!(&bytes[before.len()..], encoded);
        drop(db);
        host.fs.crash();
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        assert_eq!(eval(&mut db, &mut s, "(seq=4)&(payload~til 8193)&null counter"), Value::Bool(true));
    }
}

#[test]
fn failed_mixed_set_rewind_stops_writes_and_recovers_the_last_durable_record() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "counter:7");
    host.fs.fail_nth(Fault::NoSpace { accept: 1 }, 3);
    host.fs.fail_next(Fault::Truncate);
    assert!(db.evaluate(&mut s, "payload:til 8192;counter:42").is_err());
    let refused = db.evaluate(&mut s, "counter:100").unwrap_err();
    assert!(refused.text().contains("restart to recover"));
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(7));
    drop(db);
    host.fs.crash();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(7));
    assert!(db.global("payload").is_none());
}

#[test]
fn multiple_columns_have_one_canonical_record_and_rollback_boundary() {
    let source = "seq:3;a:til 8193;seq:4;counter:0N;b:`timestamp$a;lastseq:7";
    /*
     * Each column has a prefix, a header, a full block and a tail.
     * The final scalar follows both columns. One sync covers the record.
     */
    for failure in 0..=9 {
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        eval(&mut db, &mut s, "counter:1");
        let before = log_bytes(&host);
        if failure == 9 {
            host.fs.fail_next(Fault::SyncFile);
        } else {
            host.fs.fail_nth(Fault::Write { accept: 3 }, failure);
        }
        let err = db.evaluate(&mut s, source).unwrap_err();
        assert!(err.text().starts_with("log: injected"), "{err}");
        assert_eq!(log_bytes(&host), before);
        for name in ["seq", "a", "b", "lastseq"] {
            assert!(db.global(name).is_none());
        }
        assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(1));
        eval(&mut db, &mut s, source);
        let bytes = log_bytes(&host);
        let records = records_of(&bytes);
        assert_eq!(records.len(), 2);
        let mut encoded = vec![];
        krustdb_engine::codec::encode(&records[1], &mut encoded).unwrap();
        assert_eq!(&bytes[before.len()..], encoded);
        drop(db);
        host.fs.crash();
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        let check = "(seq=4)&(a~til 8193)&(b~`timestamp$a)&(lastseq=7)&null counter";
        assert_eq!(eval(&mut db, &mut s, check), Value::Bool(true));
    }
}

#[test]
fn a_failed_rewind_during_the_second_column_blocks_further_writes() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "counter:7");
    host.fs.fail_nth(Fault::NoSpace { accept: 1 }, 6);
    host.fs.fail_next(Fault::Truncate);
    assert!(db.evaluate(&mut s, "a:til 8193;counter:42;b:a").is_err());
    let refused = db.evaluate(&mut s, "counter:100").unwrap_err();
    assert!(refused.text().contains("restart to recover"));
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(7));
    drop(db);
    host.fs.crash();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(7));
    assert!(db.global("a").is_none() && db.global("b").is_none());
}

#[test]
fn streamed_typed_metadata_survives_payload_failure_retry_and_checkpoint() {
    let source = "price:0n;counter:2i;a:til 8193;t:0Np;sign:-0f;seq:0Wj";
    let check = "(0n~price)&(2i~counter)&(a~til 8193)&(0Np~t)&(-0f~sign)&0Wj~seq";
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    let before = log_bytes(&host);
    host.fs.fail_nth(Fault::Write { accept: 2 }, 3);
    let err = db.evaluate(&mut s, source).unwrap_err();
    assert!(err.text().contains("injected write failure"), "{err}");
    assert_eq!(log_bytes(&host), before);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(0));
    for name in ["price", "a", "t", "sign", "seq"] {
        assert!(db.global(name).is_none());
    }
    eval(&mut db, &mut s, source);
    let after = log_bytes(&host);
    assert_eq!(records_of(&after).len(), 1);
    drop(db);
    host.fs.crash();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, check), Value::Bool(true));
    assert_eq!(log_bytes(&host), after);
    eval(&mut db, &mut s, r"\l");
    drop(db);
    host.fs.crash();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert_eq!(eval(&mut db, &mut s, check), Value::Bool(true));
}

#[test]
fn independent_keyed_batches_and_scalar_updates_are_one_small_atomic_record() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "k:([id:til 10000]v:til 10000);other:k");
    let before = log_bytes(&host);
    let request = "`k upsert ([id:0 0 10000]v:99 42 17);counter+:1;`other upsert ([id:enlist 8]v:enlist 33)";
    host.fs.fail_next(Fault::Write { accept: 17 });
    assert!(db.evaluate(&mut s, request).is_err());
    assert_eq!(log_bytes(&host), before);
    assert_eq!(eval(&mut db, &mut s, "counter"), Value::Long(0));
    assert_eq!(eval(&mut db, &mut s, "k~other"), Value::Bool(true));
    eval(&mut db, &mut s, request);
    let after = log_bytes(&host);
    assert!(after.len() - before.len() < 512);
    assert_eq!(records_of(&after).len(), 2);
    let expected = eval(&mut db, &mut s, "(k;other;counter)");
    drop(db);
    for checkpoint in [true, false] {
        let (mut db, mut s, _) = start(&host, LogSync::Durable);
        assert!(eval(&mut db, &mut s, "(k;other;counter)").identical(&expected));
        if checkpoint {
            eval(&mut db, &mut s, "\\l");
        }
    }
}

#[test]
fn mixed_requests_rebinding_or_revisiting_a_key_use_its_final_image() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    eval(&mut db, &mut s, "k:([id:til 30]v:til 30)");
    eval(&mut db, &mut s, "`k upsert ([id:enlist 1]v:enlist 66);counter+:1;`k upsert ([id:enlist 2]v:enlist 77)");
    assert!(committed(&host)[1].starts_with("`set `k "));
    eval(&mut db, &mut s, "counter+:1;k:([id:til 4]v:til 4);`k upsert ([id:enlist 10]v:enlist 77)");
    assert!(committed(&host)[2].contains("`set `k "));
    let expected = eval(&mut db, &mut s, "(k;counter)");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable);
    assert!(eval(&mut db, &mut s, "(k;counter)").identical(&expected));
}
