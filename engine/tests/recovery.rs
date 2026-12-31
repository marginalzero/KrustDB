//! Section 8: the mutation log, checkpoints and recovery.
use krustdb_engine::{
    Database, ErrorKind, FilePolicy, LogDamage, LogReport, LogSync, Session, TestHost, Value, checkpoint_path,
    fs::{Fault, publish},
};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

const LOG: &str = "/db.log";

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn start(host: &TestHost, sync: LogSync) -> Result<(Database, Session, LogReport), krustdb_engine::QError> {
    let mut db = Database::with_host(Box::new(host.clone()));
    let report = db.open_log(Path::new(LOG), sync)?;
    Ok((db, Session::default(), report))
}

fn total(host: &TestHost) -> i64 {
    let (mut db, mut s, _) = start(host, LogSync::Durable).unwrap();
    match eval(&mut db, &mut s, "sum adds`n") {
        Value::Long(n) => n,
        other => panic!("{other}"),
    }
}

#[test]
fn sorting_by_no_columns_preserves_logged_rows() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    let before = eval(&mut db, &mut s, "t:([]a:2 1;b:`b`a);t");
    eval(&mut db, &mut s, "(`symbol$()) xdesc `t");
    drop(db);
    host.fs.crash();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    assert!(eval(&mut db, &mut s, "t").identical(&before));
}

#[test]
fn a_checkpointed_counter_is_eight_after_every_restart() {
    /*
     * The additions are rows, so replaying one twice would show (11), and
     * losing the suffix after the checkpoint would show (3).
     */
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "adds:([]n:`long$())");
    eval(&mut db, &mut s, "`adds insert 3");
    eval(&mut db, &mut s, "\\l");
    eval(&mut db, &mut s, "`adds insert 5");
    drop(db);
    for _ in 0..3 {
        let (mut db, mut s, report) = start(&host, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "sum adds`n"), "8");
        assert_eq!((report.generation, report.checkpoint_records, report.records, report.rotated), (1, 1, 1, false));
    }
    // A second checkpoint covers everything; the log starts empty again.
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "\\l");
    drop(db);
    let (mut db, mut s, report) = start(&host, LogSync::Durable).unwrap();
    assert_eq!((report.generation, report.records), (2, 0));
    assert_eq!(shown(&mut db, &mut s, "sum adds`n"), "8");
    // The checkpoint is a q log: `-11!` alone rebuilds the state.
    let mut other = Database::with_host(Box::new(host.clone()));
    let mut t = Session::default();
    assert_eq!(shown(&mut other, &mut t, &format!("-11!`:{}", checkpoint_path(Path::new(LOG)).display())), "2");
    assert_eq!(shown(&mut other, &mut t, "sum adds`n"), "8");
}

#[test]
fn a_crash_anywhere_in_a_checkpoint_neither_loses_nor_repeats_an_acknowledged_change() {
    /*
     * Every write, sync, rename and directory sync of the checkpoint and
     * the log rotation fails in turn; then the disk loses what was not
     * synced, and the process restarts.
     */
    let faults = [Fault::Write { accept: 3 }, Fault::NoSpace { accept: 0 }, Fault::SyncFile, Fault::Rename, Fault::SyncDir];
    for (fault, crash) in faults.into_iter().flat_map(|f| [(f, true), (f, false)]) {
        for nth in 0..6 {
            let host = TestHost::default();
            let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
            eval(&mut db, &mut s, "adds:([]n:`long$())");
            eval(&mut db, &mut s, "`adds insert 3");
            host.fs.fail_nth(fault, nth);
            let checkpointed = db.evaluate(&mut s, "\\l").is_ok();
            let five = db.evaluate(&mut s, "`adds insert 5").is_ok();
            drop(db);
            /*
             * The nth failure targets checkpoint/append. Restart faults have a
             * separate regression and may legitimately refuse to open.
             */
            host.fs.clear_faults();
            if crash {
                host.fs.crash();
            }
            let expected = if five { 8 } else { 3 };
            assert_eq!(total(&host), expected, "{fault:?} at {nth}, crash {crash}: checkpoint {checkpointed}, add 5 acknowledged {five}");
            // A restart after that, without a crash, agrees.
            assert_eq!(total(&host), expected, "{fault:?} at {nth}, second restart");
        }
    }
}

#[test]
fn seeded_fault_schedules_keep_every_acknowledged_update_exactly_once() {
    let faults = [Fault::Write { accept: 5 }, Fault::NoSpace { accept: 2 }, Fault::SyncFile, Fault::Truncate, Fault::Rename, Fault::SyncDir];
    for seed in 0..60u64 {
        let mut rng = fastrand::Rng::with_seed(seed);
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "ids:([]id:`long$())");
        host.fs.fail_nth(faults[rng.usize(..faults.len())], rng.usize(..30));
        let (mut acked, mut attempted) = (Vec::new(), Vec::new());
        for id in 1..=20i64 {
            if rng.u8(..5) == 0 {
                let _ = db.evaluate(&mut s, "\\l");
            }
            attempted.push(id);
            if db.evaluate(&mut s, &format!("`ids insert {id}")).is_ok() {
                acked.push(id);
            }
        }
        drop(db);
        host.fs.clear_faults(); // End the injected workload before checking durable state.
        if rng.bool() {
            host.fs.crash();
        }
        let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap_or_else(|e| panic!("seed {seed}: '{e}"));
        let Value::Vector(column) = eval(&mut db, &mut s, "ids`id") else { panic!() };
        let present: Vec<i64> = (0..column.len()).map(|i| match column.item(i) { Value::Long(n) => n, v => panic!("{v}") }).collect();
        let mut sorted = present.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), present.len(), "seed {seed}: an update was applied twice: {present:?}");
        for id in &acked {
            assert!(present.contains(id), "seed {seed}: acknowledged {id} lost; present {present:?}");
        }
        assert!(present.iter().all(|id| attempted.contains(id)), "seed {seed}");
    }
}

#[test]
fn truncation_corruption_and_a_failing_record_are_told_apart() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let build = |records: &[&str]| -> Vec<u8> {
        let mut db = Database::with_host(Box::new(host.clone()));
        let mut s = Session::default();
        eval(&mut db, &mut s, "`:/scratch set ()");
        eval(&mut db, &mut s, "h:hopen `:/scratch");
        for record in records {
            eval(&mut db, &mut s, &format!("h enlist {record}"));
        }
        eval(&mut db, &mut s, "hclose h");
        host.fs.contents(Path::new("/scratch")).unwrap()
    };
    let good = build(&["\"x:1\"", "\"x+:2\"", "\"y:x\""]);
    // A torn final write is cut off, and what came before replays.
    publish(&mut host.fs.clone(), Path::new(LOG), &good[..good.len() - 3]).unwrap();
    let (mut db, mut s, report) = start(&host, LogSync::Durable).unwrap();
    assert_eq!((report.records, report.truncated_bytes), (2, 6));
    assert_eq!(shown(&mut db, &mut s, "x"), "3");
    drop(db);
    /*
     * A damaged record inside the log stops startup at its offset, whether
     * its type or its length was hit; nothing is cut off.
     */
    let mut damaged = good.clone();
    damaged[8 + 9] = 0x7f;
    let mut long = good.clone();
    long[8 + 9 + 2] = 0x40;
    for bad in [&long, &damaged] {
        publish(&mut host.fs.clone(), Path::new(LOG), bad).unwrap();
        let error = start(&host, LogSync::Durable).err().unwrap();
        assert!(error.to_string().contains("corrupt record at offset 17"), "{error}");
        assert_eq!(host.fs.contents(Path::new(LOG)).unwrap(), *bad);
    }
    /*
     * A record calling a missing function stops startup too, differently,
     * and leaves the bytes for diagnosis.
     */
    let failing = build(&["\"x:1\"", "(`nosuchfn;1)", "\"y:2\""]);
    publish(&mut host.fs.clone(), Path::new(LOG), &failing).unwrap();
    let error = start(&host, LogSync::Durable).err().unwrap();
    assert!(error.to_string().contains("replay failed at offset 17: 'nosuchfn"), "{error}");
    assert_eq!(host.fs.contents(Path::new(LOG)).unwrap(), failing);

    // Inspection names the damage; repair cuts back to the boundary.
    let mut db = Database::with_host(Box::new(host.clone()));
    publish(&mut host.fs.clone(), Path::new(LOG), &damaged).unwrap();
    let found = db.inspect_log(Path::new(LOG)).unwrap();
    assert_eq!((found.records, found.valid_end, found.damage), (1, 17, Some(LogDamage::Corrupt { offset: 17 })));
    assert_eq!(db.repair_log(Path::new(LOG)).unwrap(), found);
    assert_eq!(host.fs.contents(Path::new(LOG)).unwrap(), good[..17]);
    assert_eq!(db.inspect_log(Path::new(LOG)).unwrap().damage, None);
    let (mut db, mut s, report) = start(&host, LogSync::Durable).unwrap();
    assert_eq!((report.records, shown(&mut db, &mut s, "x")), (1, "1".to_owned()));
}

#[test]
fn backup_stops_before_publishing_under_an_unsynced_directory() {
    for skip in [0, 1] {
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "counter:42");
        let dir = Path::new("/one/two");
        let backup = dir.join("db.log");
        host.fs.fail_nth(Fault::SyncDir, skip);
        let error = db.backup_log(dir).unwrap_err();
        assert!(error.text().contains("directory sync"), "{skip}: {error}");
        assert!(host.fs.contents(&backup).is_none());
        db.backup_log(dir).unwrap();
        drop(db);
        host.fs.crash();
        let mut restored = Database::with_host(Box::new(host.clone()));
        restored.open_log(&backup, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut restored, &mut s, "counter"), "42");
    }
}

#[test]
fn a_backup_restores_elsewhere_with_order_lengths_symbols_and_the_trade_result() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "sym:`A`B; trade:([]sym:`sym$`A`B;px:10 20;qty:2 3;tag:`x`y)");
    eval(&mut db, &mut s, "\\l");
    eval(&mut db, &mut s, "`trade insert (`sym$`A;30;4;`z)");
    let written = db.backup_log(Path::new("/elsewhere")).unwrap();
    assert_eq!(written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(), ["/elsewhere/db.log.checkpoint", "/elsewhere/db.log"]);
    // A later change is not in the backup.
    eval(&mut db, &mut s, "`trade insert (`sym$`B;1;1;`w)");
    let mut restored = Database::with_host(Box::new(host.clone()));
    let mut t = Session::default();
    restored.open_log(Path::new("/elsewhere/db.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut restored, &mut t, "cols trade"), "`sym`px`qty`tag");
    assert_eq!(shown(&mut restored, &mut t, "count each flip trade"), "sym| 3\npx | 3\nqty| 3\ntag| 3");
    assert_eq!(shown(&mut restored, &mut t, "(type trade`sym;trade`sym;trade`tag)"), "20h\n`sym$`A`B`A\n`x`y`z");
    assert_eq!(shown(&mut restored, &mut t, "exec sum px*qty from trade where sym=`A"), "140");
}

#[test]
fn checkpoints_need_a_log_and_refuse_what_they_cannot_hold() {
    let host = TestHost::default();
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    assert_eq!(db.evaluate(&mut s, "\\l").unwrap_err().kind(), ErrorKind::Nyi);
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "a:1; v::a+1");
    assert_eq!(shown(&mut db, &mut s, "v"), "2");
    let error = db.evaluate(&mut s, "\\l").unwrap_err();
    assert!(error.to_string().contains("no exact log form"), "{error}");
    assert!(host.fs.contents(&checkpoint_path(Path::new(LOG))).is_none());
    // Logging goes on after a refused checkpoint.
    eval(&mut db, &mut s, "a:5");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    assert_eq!(shown(&mut db, &mut s, "v"), "6");
}

#[test]
fn qs_log_interface_appends_counts_checks_and_replays() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "upd:{[t;x] cnt+:x}; cnt:0");
    assert_eq!(host.fs.contents(Path::new("l")), None);
    eval(&mut db, &mut s, "`:l set (); h:hopen `:l; h enlist (`upd;`t;1); h enlist (`upd;`t;2); hclose h");
    assert_eq!(shown(&mut db, &mut s, "hcount `:l"), "54");
    // q evaluates a list's items right to left, so each replay comes first.
    assert_eq!(shown(&mut db, &mut s, "-11!`:l"), "2");
    assert_eq!(shown(&mut db, &mut s, "cnt"), "3");
    assert_eq!(shown(&mut db, &mut s, "cnt:0; -11!(1;`:l)"), "1");
    assert_eq!(shown(&mut db, &mut s, "cnt"), "1");
    assert_eq!(shown(&mut db, &mut s, "(-11!(-1;`:l);-11!(-2;`:l))"), "2 2");
    // Each item of a list is a record: here `upd, `t and 3.
    eval(&mut db, &mut s, "h:hopen `:l; h (`upd;`t;3); hclose h");
    assert_eq!(db.evaluate(&mut s, "-11!`:l").unwrap_err().to_string(), "t");
    /*
     * A record cut short: `'badtail`, and -2 gives the count and the valid
     * length; too short for a record header, or not a log: `'type`.
     */
    eval(&mut db, &mut s, "`:c set (); h:hopen `:c; h enlist (`upd;`t;1); h enlist (`upd;`t;2); hclose h");
    let bytes = host.fs.contents(Path::new("c")).unwrap();
    publish(&mut host.fs.clone(), Path::new("c"), &bytes[..bytes.len() - 4]).unwrap();
    assert_eq!(shown(&mut db, &mut s, "-11!(-2;`:c)"), "1 31");
    assert_eq!(db.evaluate(&mut s, "-11!`:c").unwrap_err().to_string(), "badtail");
    eval(&mut db, &mut s, "`:d set (); h:hopen `:d; h enlist (`upd;`t;1); hclose h; `:d 1: 0x0102");
    assert_eq!(db.evaluate(&mut s, "-11!(-2;`:d)").unwrap_err().kind(), ErrorKind::Type);
    eval(&mut db, &mut s, "`:e 1: 0x01020304");
    assert_eq!(db.evaluate(&mut s, "-11!`:e").unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "`:e set (); -11!`:e"), "0");
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(dir: &Path) -> (Server, SocketAddr) {
    let mut server = Server(Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-L", "ids.log", "-p", "0"])
        .current_dir(dir)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped())
        .spawn().unwrap());
    let mut lines = BufReader::new(server.0.stderr.take().unwrap()).lines();
    let mut next = || lines.next().expect("server exited before listening").unwrap();
    let mut line = next();
    // A kill can leave either repair for open_log to finish before the listener starts.
    for (prefix, suffix) in [
        ("log: removed an incomplete final record (", " bytes)"),
        ("log: finished an interrupted checkpoint (generation ", ")"),
    ] {
        if let Some(value) = line.strip_prefix(prefix) {
            let count = value.strip_suffix(suffix).and_then(|n| n.parse::<u64>().ok());
            assert!(matches!(count, Some(1..)), "unexpected recovery notice: {line}");
            line = next();
        }
    }
    let addr = line.strip_prefix("KrustDB listening on ").unwrap_or_else(|| panic!("{line}")).parse().unwrap();
    (server, addr)
}

fn connect(addr: SocketAddr) -> TcpStream {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    stream.write_all(b"recovery\x03\x00").unwrap();
    let mut ack = [0];
    stream.read_exact(&mut ack).unwrap();
    stream
}

fn send(stream: &mut TcpStream, source: &str) -> std::io::Result<()> {
    let mut frame = vec![1, 1, 0, 0];
    frame.extend((14 + source.len() as u32).to_le_bytes());
    frame.extend([10, 0]);
    frame.extend((source.len() as u32).to_le_bytes());
    frame.extend(source.as_bytes());
    stream.write_all(&frame)
}

/// The reply's body, or an error when the connection dropped.
fn receive(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut head = [0; 8];
    stream.read_exact(&mut head)?;
    let len = u32::from_le_bytes(head[4..].try_into().unwrap()) as usize;
    let mut body = vec![0; len - 8];
    stream.read_exact(&mut body)?;
    Ok(body)
}

#[test]
fn crash_test_connects_after_checkpoint_rotation_and_torn_tail_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ids.log");
    let run = |source: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-L", "ids.log", "-e", source]).current_dir(dir.path()).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    };
    run("ids:enlist 7");
    let old = std::fs::read(&path).unwrap();
    run("\\l");
    let rotated = std::fs::read(&path).unwrap();
    assert_ne!(old, rotated);
    let mut torn = rotated.clone();
    torn.extend_from_slice(&[0xf9, 1, 2]);
    // The checkpoint is durable in both cases. Only the active journal differs.
    for journal in [old, torn] {
        std::fs::write(&path, journal).unwrap();
        let (server, addr) = serve(dir.path());
        let mut peer = connect(addr);
        send(&mut peer, "first ids").unwrap();
        let reply = receive(&mut peer).unwrap();
        assert_eq!(krustdb_engine::codec::decode_message(&reply, true).unwrap().unwrap(), Value::Long(7));
        drop(server);
        assert_eq!(std::fs::read(&path).unwrap(), rotated);
    }
}

#[test]
fn killed_processes_keep_every_acknowledged_update_exactly_once() {
    /*
     * A parent records which requests were acknowledged while it kills the
     * server at seeded points, some of them during a checkpoint.
     */
    let dir = tempfile::tempdir().unwrap();
    let mut acked: Vec<i64> = Vec::new();
    let mut attempted: Vec<i64> = Vec::new();
    let mut next = 1i64;
    let mut rng = fastrand::Rng::with_seed(8);
    for _round in 0..8 {
        let (server, addr) = serve(dir.path());
        let mut peer = connect(addr);
        if next == 1 {
            send(&mut peer, "ids:([]id:`long$())").unwrap();
            receive(&mut peer).unwrap();
        }
        let requests = rng.usize(5..40);
        for i in 0..requests {
            let source = if rng.u8(..6) == 0 { "\\l".to_owned() } else {
                attempted.push(next);
                next += 1;
                format!("`ids insert {}", next - 1)
            };
            if send(&mut peer, &source).is_err() {
                break;
            }
            // Kill with the last request in flight, unanswered.
            if i + 1 == requests {
                break;
            }
            match receive(&mut peer) {
                Ok(body) => {
                    assert_ne!(body.first(), Some(&0x80), "{source} failed: {body:?}");
                    if source != "\\l" {
                        acked.push(next - 1);
                    }
                }
                Err(_) => break,
            }
        }
        drop(server);
    }
    let (_server, addr) = serve(dir.path());
    let mut peer = connect(addr);
    send(&mut peer, "ids`id").unwrap();
    let body = receive(&mut peer).unwrap();
    let Value::Vector(column) = krustdb_engine::codec::decode_message(&body, true).unwrap().unwrap() else { panic!() };
    let present: Vec<i64> = (0..column.len()).map(|i| match column.item(i) { Value::Long(n) => n, v => panic!("{v}") }).collect();
    let mut unique = present.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), present.len(), "an update appears twice: {present:?}");
    assert!(acked.iter().all(|id| present.contains(id)), "acknowledged {acked:?}, present {present:?}");
    assert!(present.iter().all(|id| attempted.contains(id)));
    assert!(dir.path().join("ids.log.checkpoint").exists(), "the schedule checkpointed");
}

#[test]
fn log_inspection_handles_records_larger_than_one_io_chunk() {
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("log");
    let mut bytes=vec![0xff,1,0,0,0,0,0,0];
    krustdb_engine::codec::encode(&Value::Vector(krustdb_engine::Column::Chars(vec![b'x';200000].into())),&mut bytes).unwrap();
    for _ in 0..20000 {krustdb_engine::codec::encode(&Value::Long(1),&mut bytes).unwrap();}
    let valid=bytes.len() as u64;
    bytes.push(0xf9);
    std::fs::write(&path,bytes).unwrap();
    let mut db=Database::new();
    let info=db.inspect_log(&path).unwrap();
    assert_eq!((info.records,info.valid_end,info.damage),(20001,valid,Some(LogDamage::Incomplete{offset:valid})));
    db.repair_log(&path).unwrap();
    assert_eq!(std::fs::metadata(path).unwrap().len(),valid);
}

#[test]
fn startup_replays_a_large_record_and_truncates_only_the_partial_tail() {
    use std::io::Write;
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("store.log");
    let mut db=Database::new();
    db.open_log(&path, LogSync::Durable).unwrap();
    let mut s=db.console_session();
    db.evaluate(&mut s,"payload:200000#\"a\"").unwrap();
    db.evaluate(&mut s,"n:count payload").unwrap();
    drop(db);
    let valid=std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&[0xf9,1,2]).unwrap();
    let mut reopened=Database::new();
    let report=reopened.open_log(&path,LogSync::Durable).unwrap();
    assert_eq!(report.truncated_bytes,3);
    assert_eq!(std::fs::metadata(&path).unwrap().len(),valid);
    assert_eq!(reopened.evaluate(&mut s,"(n=count payload)&n=200000").unwrap(),Value::Bool(true));
}

#[test]
fn lineage_inspection_is_read_only_and_refuses_a_bad_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path()).args(args).output().unwrap();
    let inspect = || run(&["--inspect-lineage", "a log"]);
    assert_eq!(inspect().stdout, b"no checkpoint lineage\n");
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    assert!(run(&["-L", "a log", "-e", "x:42"]).status.success());
    assert!(run(&["-L", "a log", "-e", "system\"l\""]).status.success());
    let checkpoint = dir.path().join("a log.checkpoint");
    let journal = dir.path().join("a log");
    let mut before = std::fs::read(&checkpoint).unwrap();
    let log = std::fs::read(&journal).unwrap();
    let report = inspect();
    assert!(report.status.success());
    assert_eq!(report.stdout, b"generation 1, 1 retained, 130 lineage bytes, 2147483517 bytes remaining in v2, 2 latest prefixes, 125 bytes per generation at that count\n");
    assert_eq!(before, std::fs::read(&checkpoint).unwrap());
    assert_eq!(log, std::fs::read(&journal).unwrap());
    *before.last_mut().unwrap() ^= 1;
    std::fs::write(&checkpoint, &before).unwrap();
    assert!(!inspect().status.success());
    assert_eq!(before, std::fs::read(&checkpoint).unwrap());
}

#[test]
fn cli_backup_supports_live_console_and_stopped_log_with_spaces() {
    let dir = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_krustdb");
    let run = |args: &[&str]| std::process::Command::new(exe).current_dir(dir.path()).args(args).output().unwrap();
    assert!(!run(&["--backup-log","missing.log","empty backup"]).status.success());
    assert!(!dir.path().join("missing.log").exists() && !dir.path().join("empty backup").exists());
    assert!(run(&["-L","store.log","-e","answer:42"]).status.success());
    assert!(run(&["-L","store.log","-e",r#"system "backup online copy""#]).status.success());
    assert!(run(&["--backup-log","store.log","cold copy"]).status.success());
    for name in ["online copy/store.log","cold copy/store.log"] {
        let restored = run(&["-L",name,"-e","answer"]);
        assert!(restored.status.success());
        assert_eq!(restored.stdout,b"42\n");
    }
}

#[test]
fn an_uncertain_checkpoint_stops_the_writer_until_reopen_syncs_the_pair() {
    for crash_before_open in [false, true] {
        let host = TestHost::default();
        let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "adds:([]n:enlist 3)");
        host.fs.fail_next(Fault::SyncDir);
        assert!(db.evaluate(&mut s, r"\l").is_err());
        assert!(db.evaluate(&mut s, "`adds insert 5").is_err());
        drop(db);
        if crash_before_open {
            host.fs.crash();
        }
        host.fs.fail_next(Fault::SyncDir);
        assert!(start(&host, LogSync::Durable).is_err());
        let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "`adds insert 7");
        drop(db);
        host.fs.crash();
        assert_eq!(total(&host), 10);
    }
}

#[test]
fn limited_q_replay_reads_only_the_requested_prefix() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "`:batch set (); h:hopen `:batch; h enlist (`set;`result;42); hclose h");
    let path = Path::new("batch");
    let mut data = host.fs.contents(path).unwrap();
    let record = data[8..].to_vec();
    for _ in 0..8192 {
        data.extend_from_slice(&record);
    }
    publish(&mut host.fs.clone(), path, &data).unwrap();
    // Header and first cursor window suffice, even when the remaining data is unreadable.
    host.fs.fail_nth(Fault::Read, 2);
    assert_eq!(shown(&mut db, &mut s, "-11!(1;`:batch)"), "1");
    assert_eq!(shown(&mut db, &mut s, "result"), "42");
    host.fs.clear_faults();
    assert_eq!(shown(&mut db, &mut s, "-11!(-2;`:batch)"), "8193");
}

#[test]
fn explicit_log_replay_dispatches_each_record_through_the_async_handler() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, "`:batch set (); h:hopen `:batch; h enlist (`upd;3); h enlist (`upd;5); hclose h");
    eval(&mut db, &mut s, "rows:`long$(); .z.ps:{rows,:enlist last x}");
    assert_eq!(shown(&mut db, &mut s, "-11!(-2;`:batch)"), "2");
    assert_eq!(shown(&mut db, &mut s, "count rows"), "0");
    assert_eq!(shown(&mut db, &mut s, "-11!(1;`:batch)"), "1");
    assert_eq!(shown(&mut db, &mut s, "-11!`:batch"), "2");
    assert_eq!(shown(&mut db, &mut s, "rows"), "3 3 5");
    eval(&mut db, &mut s, ".z.ps:{'`stopped}");
    assert_eq!(db.evaluate(&mut s, "-11!`:batch").unwrap_err().text(), "stopped");
}

#[test]
fn corrupted_final_binding_rejects_the_whole_snapshot_before_restore() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "base:til 20000;backwards:reverse base;tail:42");
    eval(&mut db, &mut s, "\\l");
    drop(db);
    let path = checkpoint_path(Path::new(LOG));
    let mut damaged = host.fs.contents(&path).unwrap();
    *damaged.last_mut().unwrap() ^= 1;
    host.fs.overwrite(&path, &damaged);

    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    eval(&mut db, &mut s, "base:123");
    assert!(db.open_log(Path::new(LOG), LogSync::Durable).unwrap_err().text().contains("checksum"));
    assert_eq!(eval(&mut db, &mut s, "base"), Value::Long(123));
    assert!(db.global("tail").is_none());
    assert_eq!(host.fs.contents(&path).unwrap(), damaged);
}

#[test]
fn replacing_a_relative_namespace_survives_log_replay_and_checkpoint() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "tree.child:42");
    eval(&mut db, &mut s, "tree:7");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    assert_eq!(shown(&mut db, &mut s, "tree"), "7");
    assert!(db.evaluate(&mut s, "tree.child").is_err());
    eval(&mut db, &mut s, "\\l");
    drop(db);
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    assert_eq!(shown(&mut db, &mut s, "tree"), "7");
    assert!(db.evaluate(&mut s, "tree.child").is_err());
}

#[test]
fn pending_views_restore_lazily_with_their_original_namespace_and_source() {
    let host = TestHost::default();
    let (mut db, mut s, _) = start(&host, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "v::missing+1 / later");
    eval(&mut db, &mut s, "k)kv::!3");
    eval(&mut db, &mut s, "z:7");
    eval(&mut db, &mut s, "\\d .test");
    eval(&mut db, &mut s, "v::y+2");
    eval(&mut db, &mut s, "y:40");
    eval(&mut db, &mut s, "\\d .");
    let keys = eval(&mut db, &mut s, "key `.");
    eval(&mut db, &mut s, "\\l");
    db.backup_log(Path::new("/view-backup")).unwrap();
    let mut copy = Database::with_host(Box::new(host.clone()));
    let mut session = Session::default();
    copy.open_log(Path::new("/view-backup/db.log"), LogSync::Durable).unwrap();
    assert_eq!(eval(&mut copy, &mut session, "key `."), keys);
    assert_eq!(shown(&mut copy, &mut session, "view `v"), "\"missing+1 / later\"");
    assert_eq!(copy.evaluate(&mut session, "v").unwrap_err().text(), "missing");
    assert_eq!(shown(&mut copy, &mut session, ".test.v"), "42");
    assert_eq!(shown(&mut copy, &mut session, "kv"), "0 1 2");
    assert_eq!(shown(&mut copy, &mut session, "missing:2;v"), "3");
}

#[test]
fn large_long_snapshot_restores_in_a_workspace_smaller_than_two_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path()).args(args).output().unwrap();
    let created = run(&["-L", "events", "-e", "seq:3;payload:til 4000000;lastseq:7"]);
    assert!(created.status.success(), "{created:?}");
    let saved = run(&["-L", "events", "-e", "system\"l\""]);
    assert!(saved.status.success(), "{saved:?}");
    let restored = run(&["-w", "48", "-L", "events", "-e", "(seq;count payload;sum payload;lastseq)"]);
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "3 4000000 7999998000000 7");
}

#[test]
fn float_checkpoint_fits_one_payload_and_preserves_a_failed_restart() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let created = run(&[
        "-L",
        "events",
        "-e",
        "seq:3;payload:`float$til 1000000;lastseq:7",
    ]);
    assert!(created.status.success(), "{created:?}");
    let saved = run(&["-L", "events", "-e", "system\"l\""]);
    assert!(saved.status.success(), "{saved:?}");
    let log = dir.path().join("events");
    let checkpoint = checkpoint_path(&log);
    let bytes = || {
        (
            std::fs::read(&log).unwrap(),
            std::fs::read(&checkpoint).unwrap(),
        )
    };
    let original = bytes();
    let small = run(&["-w", "6", "-L", "events", "-e", "count payload"]);
    assert!(!small.status.success());
    assert_eq!(String::from_utf8_lossy(&small.stderr).trim(), "'wsfull");
    assert_eq!(bytes(), original);
    let restored = run(&[
        "-w",
        "12",
        "-L",
        "events",
        "-e",
        "(seq=3)&(lastseq=7)&(9h=type payload)&(1000000=count payload)&499999500000=sum payload",
    ]);
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "1b");
    assert_eq!(bytes(), original);
}

#[test]
fn replaying_a_record_just_over_a_power_of_two_fits_a_bounded_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let created = run(&["-L", "events", "-e", "payload:til 1048576;1"]);
    assert!(created.status.success(), "{created:?}");
    let log = dir.path().join("events");
    let bytes = std::fs::read(&log).unwrap();
    assert!(bytes.len() > 8 * 1024 * 1024);
    let refused = run(&["-w", "6", "-L", "events", "-e", "count payload"]);
    assert!(!refused.status.success());
    assert_eq!(String::from_utf8_lossy(&refused.stderr).trim(), "'wsfull");
    assert_eq!(std::fs::read(&log).unwrap(), bytes);
    // Allow the encoded and decoded values together, with room for metadata.
    let restored = run(&["-w", "20", "-L", "events", "-e", "(count payload;sum payload;last payload)"]);
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "1048576 549755289600 1048575");
    assert_eq!(std::fs::read(log).unwrap(), bytes);
}

#[test]
fn checkpoint_history_reopens_without_retaining_the_marker_read_buffer() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let created = run(&["-L", "events", "-e", "42"]);
    assert!(created.status.success(), "{created:?}");
    let log = dir.path().join("events");
    for digit in b'1'..=b'9' {
        // Each q character vector assigns x. Retain all 4,097 prefix hashes.
        let record = [10, 0, 3, 0, 0, 0, b'x', b':', digit];
        {
            let mut file = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
            file.write_all(&record.repeat(4096)).unwrap();
            file.sync_all().unwrap();
        }
        let saved = run(&["-L", "events", "-e", "system\"l\""]);
        assert!(saved.status.success(), "{saved:?}");
        if matches!(digit, b'6' | b'9') {
            let snapshot = checkpoint_path(&log);
            let bytes = std::fs::read(&snapshot).unwrap();
            assert!(bytes.len() > usize::from(digit - b'0') * 4096 * 16);
            let restored = run(&["-w", "1", "-L", "events", "-e", "x"]);
            assert!(restored.status.success(), "{digit} {restored:?}");
            assert_eq!(restored.stdout, [digit, b'\n']);
            assert_eq!(std::fs::read(snapshot).unwrap(), bytes);
        }
    }
}

#[test]
fn one_durable_request_can_log_multiple_large_aliases_in_a_small_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let written = run(&[
        "-L",
        "events",
        "-w",
        "12",
        "-e",
        "a:til 1000000;z:7;b:a;c:a;count c",
    ]);
    assert!(written.status.success(), "{written:?}");
    assert_eq!(String::from_utf8_lossy(&written.stdout).trim(), "1000000");
    let file = dir.path().join("events");
    let data = std::fs::read(&file).unwrap();
    assert!(data.len() > 24_000_000);
    let restored = run(&["-L", "events", "-e", "(a~til 1000000)&(a~b)&(a~c)&z=7"]);
    assert!(restored.status.success(), "{restored:?}");
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "1b");
    assert_eq!(std::fs::read(&file).unwrap(), data);
}
