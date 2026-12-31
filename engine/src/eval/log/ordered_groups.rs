//! Research harness only. There is deliberately no IPC admission path.
//! The caller owns an isolated database and an already available FIFO.
//! No expressions, reads, callbacks, deadlines or external effects can
//! be interleaved between staging and the durable reply barrier.
//!
//! Run the local filesystem experiment with:
//! cargo test --release -p krustdb-engine --lib durable_group_sweep -- --ignored --nocapture
//!
//! This models sync amortization alone. Production admission would require
//! a bounded queue, per-client deadlines and ordering, disconnect policy,
//! crash tests at every syscall, and mixed-service p99 validation.
use super::*;
use crate::{TestHost, fs::Fault};

const LOG: &str = "/group.log";

/// Restrict this experiment to existing root long bindings and *literal*
/// values. Dynamic q text, user functions and reads cannot enter this API.
fn commit(db: &mut Database, batch: &[(&str, i64)]) -> Result<Vec<i64>, QError> {
    let reject = || QError::new(ErrorKind::Domain);
    let Some(log) = db.log.as_ref() else {
        return Err(reject());
    };
    if log.failed
        || log.sync != LogSync::Durable
        || log.namespace != "."
        || db.depth != 0
        || db.journal.is_some()
        || !db.views.is_empty()
        || batch.is_empty()
        || batch.len() > 64
        || batch.iter().any(|(name, _)| {
            name.is_empty()
                || !name.bytes().all(|b| b.is_ascii_alphabetic())
                || !matches!(db.globals.get(*name), Some(Value::Long(_)))
        })
    {
        return Err(reject());
    }
    let (fd, end) = (log.fd, log.end);
    let mut undo = Vec::with_capacity(batch.len());
    let mut prepared = Vec::with_capacity(batch.len());
    let session = Session::default();
    let start = (session.namespace.clone(), session.mode);
    for &(key, value) in batch {
        db.journal = Some(Vec::new());
        let assigned = db.assign_global(&session, key, Value::Long(value));
        let changes = db.journal.take().unwrap();
        let record = assigned.and_then(|()| db.commit_record(&start, &changes).ok_or_else(reject));
        undo.extend(changes);
        match record {
            Ok(record) => prepared.push(record),
            Err(error) => {
                db.rollback(undo);
                return Err(error);
            }
        }
    }
    let files = db.host.files();
    let result: io::Result<u64> = (|| {
        let mut tail = end;
        for record in prepared {
            tail = tail
                .checked_add(record.write(files, fd)?)
                .ok_or(io::ErrorKind::InvalidData)?;
        }
        files.sync_file(fd)?;
        Ok(tail)
    })();
    match result {
        Ok(tail) => {
            db.log.as_mut().unwrap().end = tail;
            Ok(batch.iter().map(|(_, v)| *v).collect())
        }
        Err(error) => {
            let restored = files.truncate(fd, end).and_then(|()| files.sync_file(fd));
            db.log.as_mut().unwrap().failed = restored.is_err();
            db.rollback(undo);
            Err(QError::os(&error))
        }
    }
}

fn init(mut db: Database, path: &Path) -> Database {
    db.evaluate(&mut Session::default(), "x:0;y:0;z:0").unwrap();
    db.open_log(path, LogSync::Durable).unwrap();
    db
}

fn start(host: &TestHost) -> Database {
    init(Database::with_host(Box::new(host.clone())), Path::new(LOG))
}

fn contents(host: &TestHost) -> Vec<u8> {
    host.fs.contents(Path::new(LOG)).unwrap()
}

const QUEUE: &[(&str, i64)] = &[("x", 1), ("y", 2), ("x", 3), ("z", 4)];

#[test]
fn same_ordered_records_as_serial_replay_after_crash() {
    let baseline = TestHost::default();
    let mut serial = start(&baseline);
    let start_at = contents(&baseline).len();
    for &(name, value) in QUEUE {
        serial
            .evaluate(&mut Session::default(), &format!("{name}:{value}"))
            .unwrap();
    }
    let host = TestHost::default();
    let mut db = start(&host);
    let prior = contents(&host);
    assert!(commit(&mut db, &[("x", 7), (".z.pg", 8)]).is_err());
    assert_eq!(contents(&host), prior);
    assert_eq!(commit(&mut db, QUEUE).unwrap(), [1, 2, 3, 4]);
    assert_eq!(
        &contents(&host)[prior.len()..],
        &contents(&baseline)[start_at..]
    );
    drop(db);
    host.fs.crash();
    let reopened = start(&host);
    for key in ["x", "y", "z"] {
        assert_eq!(reopened.globals.get(key), serial.globals.get(key));
    }
}

#[test]
fn every_write_and_barrier_error_withholds_all_replies() {
    for skip in 0..=QUEUE.len() {
        let host = TestHost::default();
        let mut db = start(&host);
        let before = contents(&host);
        if skip == QUEUE.len() {
            host.fs.fail_next(Fault::SyncFile);
        } else {
            host.fs.fail_nth(Fault::Write { accept: 3 }, skip);
        }
        assert!(commit(&mut db, QUEUE).is_err());
        assert_eq!(contents(&host), before);
        for key in ["x", "y", "z"] {
            assert_eq!(db.globals.get(key), Some(&Value::Long(0)));
        }
        drop(db);
        host.fs.crash();
        assert_eq!(contents(&host), before);
    }
    let host = TestHost::default();
    let mut db = start(&host);
    host.fs.fail_next(Fault::SyncFile);
    host.fs.fail_next(Fault::Truncate);
    assert!(commit(&mut db, QUEUE).is_err());
    assert!(db.log.as_ref().unwrap().failed);
    assert!(commit(&mut db, QUEUE).is_err());
}

#[test]
#[ignore = "manual release timing on a local volume"]
fn durable_group_sweep() {
    let batch = (1..=1024).map(|i| ("x", i)).collect::<Vec<_>>();
    for width in [1, 4, 16, 64] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("group.log");
        let mut db = init(Database::new(), &path);
        commit(&mut db, &batch[..width]).unwrap();
        let mut latencies = vec![];
        let start = std::time::Instant::now();
        for group in batch.chunks(width) {
            let sent = std::time::Instant::now();
            let replies = commit(&mut db, group).unwrap();
            latencies.push(sent.elapsed().as_micros());
            assert!(
                replies
                    .iter()
                    .copied()
                    .eq(group.iter().map(|(_, value)| *value))
            );
        }
        let elapsed = start.elapsed();
        drop(db);
        let restored = init(Database::new(), &path);
        assert_eq!(restored.globals.get("x"), Some(&Value::Long(1024)));
        latencies.sort_unstable();
        let percentile = |p: usize| latencies[(latencies.len() * p).div_ceil(100) - 1];
        eprintln!(
            "width={width} records=1024 groups={} elapsed_us={} group_us_p50={} group_us_p95={} group_us_p99={}",
            latencies.len(),
            elapsed.as_micros(),
            percentile(50),
            percentile(95),
            percentile(99)
        );
    }
}
