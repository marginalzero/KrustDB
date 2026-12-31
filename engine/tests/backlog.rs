//! Comprehensive regressions for COMPATIBILITY-BACKLOG.md:
//! - P0-1: backup history validation within a generation and across branches
//! - P0-2: backup destination identity with missing components, symlinks, relative paths, mounts
//! - P0-3: single active log writer ownership surviving checkpoints across processes and aliases
//! - P0-4: concurrent splayed upserts (multi-process & deterministic barrier tests)
//! - P0-5: atomic splayed `set` replacement across every fault point
//! - P1-1: consistent splayed table reads for retained, reopened, concurrent and external readers
//! - P1-2: atomic `open_log` rollback on rejection or late replay failure
//! - P1-3: checkpoint preservation of observable namespace definition order and `born` rollback
//! - P1: namespace `key` without evaluating views
//! - P1: byte-valued symbol identity across casts, grouping, enums, files and IPC wire format
//! - P1: column-hashed O(N) table grouping and distinct
mod qpath;

use krustdb_engine::{
    Column, Database, ErrorKind, FilePolicy, LogSync, Session, Sym, SystemHost, TestHost, Value,
    checkpoint_path,
    fs::{Fault, FileSystem, SimFs},
    storage,
};
use std::{
    path::Path,
    process::{Command, Stdio},
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};

fn sim_db(host: &TestHost) -> Database {
    Database::with_host(Box::new(host.clone()))
}

fn real_db() -> Database {
    Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)))
}

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn reopen_real_counter(path: &Path) -> String {
    let mut db = real_db();
    db.open_log(path, LogSync::Durable).unwrap();
    shown(&mut db, &mut Session::default(), "counter")
}

fn reopen_sim_counter(host: &TestHost, path: &str) -> String {
    let mut db = sim_db(host);
    db.open_log(Path::new(path), LogSync::Durable).unwrap();
    shown(&mut db, &mut Session::default(), "counter")
}

// ---- P0-1: Backup history validation ---------------------------------------

#[test]
fn p0_1_older_copy_cannot_overwrite_newer_backup_within_same_generation() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let older = dir.path().join("older");
    let newer = dir.path().join("newer");
    std::fs::create_dir(&live).unwrap();

    let mut db = real_db();
    let mut s = Session::default();
    db.open_log(&live.join("main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    db.backup_log(&older).unwrap();
    // Identical backup is accepted.
    db.backup_log(&older).unwrap();
    eval(&mut db, &mut s, "counter:29");
    db.backup_log(&newer).unwrap();
    // Verified forward extension is accepted on `older`.
    let forward = dir.path().join("forward");
    db.backup_log(&forward).unwrap();
    eval(&mut db, &mut s, "counter:41");
    db.backup_log(&forward).unwrap();
    assert_eq!(reopen_real_counter(&forward.join("main.log")), "41");
    assert_eq!(reopen_real_counter(&forward.join("main.log")), "41");
    drop(db);

    // Open `older` (11) and try to back it up into `newer` (29): must be refused!
    let mut old_db = real_db();
    old_db.open_log(&older.join("main.log"), LogSync::Durable).unwrap();
    let err = old_db.backup_log(&newer).unwrap_err();
    assert!(err.text().contains("newer backup"), "{err}");
    drop(old_db);

    assert_eq!(reopen_real_counter(&newer.join("main.log")), "29");
    assert_eq!(reopen_real_counter(&newer.join("main.log")), "29");
}

#[test]
fn p0_1_equal_length_and_shorter_divergent_histories_are_refused() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/live"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/live/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    db.backup_log(Path::new("/branch_a")).unwrap();
    db.backup_log(Path::new("/branch_b")).unwrap();
    drop(db);

    // Equal-length sibling histories: 22 vs 33.
    let mut a = sim_db(&host);
    let mut sa = Session::default();
    a.open_log(Path::new("/branch_a/main.log"), LogSync::Durable).unwrap();
    eval(&mut a, &mut sa, "counter:22");
    drop(a);

    let mut b = sim_db(&host);
    let mut sb = Session::default();
    b.open_log(Path::new("/branch_b/main.log"), LogSync::Durable).unwrap();
    eval(&mut b, &mut sb, "counter:33");
    let err = b.backup_log(Path::new("/branch_a")).unwrap_err();
    assert!(err.text().contains("divergent"), "{err}");

    // Longer divergent history in `b` still cannot overwrite shorter divergent `a`.
    eval(&mut b, &mut sb, "counter:44");
    eval(&mut b, &mut sb, "counter:55");
    let err = b.backup_log(Path::new("/branch_a")).unwrap_err();
    assert!(err.text().contains("divergent"), "{err}");
    drop(b);

    // Both branches keep their own contents on repeat reopen.
    assert_eq!(reopen_sim_counter(&host, "/branch_a/main.log"), "22");
    assert_eq!(reopen_sim_counter(&host, "/branch_a/main.log"), "22");
    assert_eq!(reopen_sim_counter(&host, "/branch_b/main.log"), "55");
    assert_eq!(reopen_sim_counter(&host, "/branch_b/main.log"), "55");
}

#[test]
fn p0_1_two_branches_that_checkpoint_independently_cannot_overwrite_each_other() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/live"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/live/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    db.backup_log(Path::new("/older")).unwrap();
    db.backup_log(Path::new("/branch_a")).unwrap();
    eval(&mut db, &mut s, "counter:29");
    db.backup_log(Path::new("/newer_gen0")).unwrap();
    drop(db);

    // Branch A checkpoints to gen 1.
    {
        let mut a = sim_db(&host);
        let mut sa = Session::default();
        a.open_log(Path::new("/branch_a/main.log"), LogSync::Durable).unwrap();
        eval(&mut a, &mut sa, "counter:77");
        eval(&mut a, &mut sa, "\\l");
    }

    // `older` writes its own divergent updates and checkpoints to gen 1 AND gen 2.
    {
        let mut o = sim_db(&host);
        let mut so = Session::default();
        o.open_log(Path::new("/older/main.log"), LogSync::Durable).unwrap();
        eval(&mut o, &mut so, "counter:91");
        eval(&mut o, &mut so, "counter:92");
        eval(&mut o, &mut so, "\\l");
        // Same-generation independent checkpoint must be refused.
        let err = o.backup_log(Path::new("/branch_a")).unwrap_err();
        assert!(err.text().contains("divergent"), "{err}");
        // Higher generation from a forked gen-0 must STILL be refused against `newer_gen0`!
        let err = o.backup_log(Path::new("/newer_gen0")).unwrap_err();
        assert!(err.text().contains("divergent"), "{err}");
        // Advance `older` to gen 2: higher generation than `branch_a` (gen 1) must STILL be refused!
        eval(&mut o, &mut so, "counter:93");
        eval(&mut o, &mut so, "\\l");
        let err = o.backup_log(Path::new("/branch_a")).unwrap_err();
        assert!(err.text().contains("divergent"), "{err}");
    }

    assert_eq!(reopen_sim_counter(&host, "/branch_a/main.log"), "77");
    assert_eq!(reopen_sim_counter(&host, "/branch_a/main.log"), "77");
    assert_eq!(reopen_sim_counter(&host, "/newer_gen0/main.log"), "29");
    assert_eq!(reopen_sim_counter(&host, "/newer_gen0/main.log"), "29");
}

#[test]
fn p0_1_interrupted_refresh_accepts_same_lineage_and_refuses_older_branch() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/src"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/src/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:1");
    eval(&mut db, &mut s, "\\l");
    eval(&mut db, &mut s, "counter:2");
    db.backup_log(Path::new("/older")).unwrap();
    db.backup_log(Path::new("/dest")).unwrap();

    eval(&mut db, &mut s, "counter:3");
    eval(&mut db, &mut s, "\\l");
    eval(&mut db, &mut s, "counter:4");
    // Fail the second publish rename (the log) after checkpoint has already published to `/dest`.
    host.fs.fail_nth(Fault::Rename, 1);
    assert!(db.backup_log(Path::new("/dest")).is_err());
    host.fs.clear_faults();

    // An older branch at gen 1 must be refused against `/dest` (which holds gen 2 checkpoint).
    {
        let mut older = sim_db(&host);
        older.open_log(Path::new("/older/main.log"), LogSync::Durable).unwrap();
        let err = older.backup_log(Path::new("/dest")).unwrap_err();
        assert!(err.text().contains("newer backup"), "{err}");
    }

    // Retrying the refresh from the true source completes cleanly.
    db.backup_log(Path::new("/dest")).unwrap();
    drop(db);
    assert_eq!(reopen_sim_counter(&host, "/dest/main.log"), "4");
    assert_eq!(reopen_sim_counter(&host, "/dest/main.log"), "4");
}

// ---- P0-2: Backup path identity with missing intermediates, symlinks, mounts

#[cfg(unix)]
#[test]
fn p0_2_missing_intermediate_directory_and_aliases_never_target_active_log() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&real, &alias).unwrap();

    let mut db = real_db();
    let mut s = Session::default();
    db.open_log(&alias.join("main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");

    // Exact backlog reproduction: `alias/created/..` while `created` does not exist.
    let missing_paths = [
        alias.join("created").join(".."),
        alias.join("a").join("b").join("..").join(".."),
        real.join("created").join(".."),
    ];
    for target in &missing_paths {
        let err = db.backup_log(target).unwrap_err();
        assert!(err.text().contains("live log"), "{}: {err}", target.display());
        // Must not even have created the missing intermediate directory.
        assert!(!real.join("created").exists(), "should not create intermediate dir for rejected backup");
    }

    // Hard link to the live log inside a separate directory must also be refused.
    let hardlink_dir = dir.path().join("hardlink");
    std::fs::create_dir(&hardlink_dir).unwrap();
    std::fs::hard_link(real.join("main.log"), hardlink_dir.join("main.log")).unwrap();
    let err = db.backup_log(&hardlink_dir).unwrap_err();
    assert!(err.text().contains("live log"), "hardlink: {err}");

    // Dangling symlink must fail canonicalization and never authorize publication.
    let dangling = dir.path().join("dangling");
    std::os::unix::fs::symlink(dir.path().join("does_not_exist"), &dangling).unwrap();
    assert!(db.backup_log(&dangling.join("..")).is_err());

    // Subsequent acknowledged update must survive restart.
    eval(&mut db, &mut s, "counter:29");
    drop(db);
    assert_eq!(reopen_real_counter(&real.join("main.log")), "29");
    assert_eq!(reopen_real_counter(&alias.join("main.log")), "29");
}

#[test]
fn p0_2_relative_paths_and_mounted_backends_preserve_live_identity() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/data"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    eval(&mut db, &mut s, "\\cd /data");
    db.open_log(Path::new("main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");

    // Relative paths with missing intermediate components targeting live dir.
    for target in ["created/..", "./created/..", "../data/created/..", "."] {
        let err = db.backup_log(Path::new(target)).unwrap_err();
        assert!(err.text().contains("live log"), "{target}: {err}");
    }

    /*
     * Mounted backend: backing up to a mounted SimFs succeeds, while aliasing
     * within a mounted backend is refused.
     */
    let mounted = SimFs::new();
    db.mount("mem://", Box::new(mounted.clone())).unwrap();
    db.backup_log(Path::new("mem://backup")).unwrap();

    eval(&mut db, &mut s, "counter:29");
    drop(db);
    assert_eq!(reopen_sim_counter(&host, "/data/main.log"), "29");

    // Now open a log on the mounted backend and verify `mem://live/created/..` is refused.
    let mut mdb = sim_db(&host);
    mdb.mount("mem://", Box::new(mounted.clone())).unwrap();
    mounted.create_dir(Path::new("/mem:/live"));
    let mut ms = Session::default();
    mdb.open_log(Path::new("mem://live/main.log"), LogSync::Durable).unwrap();
    eval(&mut mdb, &mut ms, "counter:51");
    let err = mdb.backup_log(Path::new("mem://live/created/..")).unwrap_err();
    assert!(err.text().contains("live log"), "mounted alias: {err}");
    eval(&mut mdb, &mut ms, "counter:62");
    drop(mdb);

    let mut verify = sim_db(&host);
    verify.mount("mem://", Box::new(mounted)).unwrap();
    verify.open_log(Path::new("mem://live/main.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut verify, &mut Session::default(), "counter"), "62");
}

// ---- P0-3: Single active writer per log family -----------------------------

#[cfg(unix)]
#[test]
fn p0_3_single_writer_enforced_across_aliases_checkpoints_and_processes() {
    use std::io::{BufRead, BufReader, Write};

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let alias = dir.path().join("alias");
    std::os::unix::fs::symlink(&data, &alias).unwrap();
    let log = data.join("main.log");
    let alias_log = alias.join("main.log");

    // In-process: two independent Database instances on the same log (and symlink alias).
    let mut first = real_db();
    let mut s1 = Session::default();
    first.open_log(&log, LogSync::Durable).unwrap();
    eval(&mut first, &mut s1, "counter:11");

    let mut second = real_db();
    let err = second.open_log(&log, LogSync::Durable).unwrap_err();
    assert!(err.text().contains("another writer"), "{err}");
    let err = second.open_log(&alias_log, LogSync::Durable).unwrap_err();
    assert!(err.text().contains("another writer"), "{err}");
    // Refused writer must not have modified the database.
    assert!(second.global("counter").is_none());

    // Checkpoint rotates `main.log`; lock must stay held!
    eval(&mut first, &mut s1, "\\l");
    eval(&mut first, &mut s1, "counter:29");
    let err = second.open_log(&alias_log, LogSync::Durable).unwrap_err();
    assert!(err.text().contains("another writer"), "post-checkpoint: {err}");
    drop(first);

    // After first writer exits/drops, second opens cleanly and sees post-checkpoint state.
    second.open_log(&alias_log, LogSync::Durable).unwrap();
    let mut s2 = Session::default();
    assert_eq!(shown(&mut second, &mut s2, "counter"), "29");
    eval(&mut second, &mut s2, "counter:42");
    drop(second);
    assert_eq!(reopen_real_counter(&log), "42");

    /*
     * Two separate OS processes: keep process 1 open via stdin, checkpoint inside it,
     * verify process 2 is refused both before and after checkpoint, then succeeds after exit.
     */
    let mut p1 = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-L", log.to_str().unwrap()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut p1_in = p1.stdin.take().unwrap();
    let mut p1_out = BufReader::new(p1.stdout.take().unwrap());

    writeln!(p1_in, "counter:100; counter").unwrap();
    p1_in.flush().unwrap();
    let mut line = String::new();
    p1_out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "100");

    // Process 2 targeting the symlink alias while Process 1 is open must fail.
    let p2_before = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-L", alias_log.to_str().unwrap(), "-e", "counter:999"])
        .output()
        .unwrap();
    assert!(!p2_before.status.success(), "second process unexpectedly opened live log");

    // Checkpoint in Process 1 and write a post-checkpoint update.
    writeln!(p1_in, "\\l").unwrap();
    writeln!(p1_in, "counter:200; counter").unwrap();
    p1_in.flush().unwrap();
    line.clear();
    p1_out.read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "200");

    // Process 2 STILL fails after checkpoint rotation!
    let p2_after = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-L", alias_log.to_str().unwrap(), "-e", "counter:888"])
        .output()
        .unwrap();
    assert!(!p2_after.status.success(), "second process unexpectedly opened log after checkpoint");

    // Exit Process 1 cleanly.
    drop(p1_in);
    assert!(p1.wait().unwrap().success());

    // Now Process 2 opens cleanly, sees 200, and writes 300.
    let p2_ok = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-L", log.to_str().unwrap(), "-e", "counter:counter+100; counter"])
        .output()
        .unwrap();
    assert!(p2_ok.status.success(), "{}", String::from_utf8_lossy(&p2_ok.stderr));
    assert_eq!(String::from_utf8_lossy(&p2_ok.stdout).trim(), "300");
    assert_eq!(reopen_real_counter(&log), "300");
}

// ---- P0-4: Concurrent splayed upserts --------------------------------------

#[test]
fn p0_4_concurrent_multiprocess_splayed_upserts_preserve_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let run_cli = |expr: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-e", expr])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(out.status.success(), "{expr}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    for trial in 0..4 {
        let table = format!("t{trial}");
        run_cli(&format!("`:{table}/ set ([]id:til 30000; v:til 30000)"));

        let c1 = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-e", &format!("`:{table}/ upsert ([]id:enlist 100001; v:enlist 1)")])
            .current_dir(dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let c2 = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-e", &format!("`:{table}/ upsert ([]id:enlist 100002; v:enlist 2)")])
            .current_dir(dir.path())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let o1 = c1.wait_with_output().unwrap();
        let o2 = c2.wait_with_output().unwrap();
        assert!(o1.status.success(), "trial {trial} p1: {}", String::from_utf8_lossy(&o1.stderr));
        assert!(o2.status.success(), "trial {trial} p2: {}", String::from_utf8_lossy(&o2.stderr));

        assert_eq!(run_cli(&format!("count get `:{table}/")), "30002", "trial {trial}");
        assert_eq!(run_cli(&format!("100001 100002 in exec id from get `:{table}/")), "11b", "trial {trial}");
    }
}

#[test]
fn p0_4_deterministic_concurrent_append_set_and_recovery() {
    // Append vs append on shared SimFs with barrier synchronization.
    let host = TestHost::new(FilePolicy::AllOrigins);
    {
        let mut db = sim_db(&host);
        eval(&mut db, &mut Session::default(), "`:t/ set ([]id:1 2; v:10 20)");
    }
    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|i| {
            let host = host.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut db = sim_db(&host);
                let mut s = Session::default();
                barrier.wait();
                eval(&mut db, &mut s, &format!("`:t/ upsert ([]id:enlist {}; v:enlist {})", 100 + i, 200 + i));
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    {
        let mut db = sim_db(&host);
        let mut s = Session::default();
        assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "6");
        assert_eq!(shown(&mut db, &mut s, "100 101 102 103 in exec id from get `:t/"), "1111b");
    }

    // Append vs set on shared SimFs.
    let host = TestHost::new(FilePolicy::AllOrigins);
    {
        let mut db = sim_db(&host);
        eval(&mut db, &mut Session::default(), "`:t/ set ([]id:1 2; v:10 20)");
    }
    let barrier = Arc::new(Barrier::new(2));
    let h_append = {
        let host = host.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut db = sim_db(&host);
            barrier.wait();
            eval(&mut db, &mut Session::default(), "`:t/ upsert ([]id:enlist 9; v:enlist 90)");
        })
    };
    let h_set = {
        let host = host.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut db = sim_db(&host);
            barrier.wait();
            eval(&mut db, &mut Session::default(), "`:t/ set ([]id:5 6; v:50 60)");
        })
    };
    h_append.join().unwrap();
    h_set.join().unwrap();
    {
        let mut db = sim_db(&host);
        let mut s = Session::default();
        let ok = shown(
            &mut db,
            &mut s,
            "{[t](t~([]id:5 6;v:50 60)) or (t~([]id:5 6 9;v:50 60 90))} select from get `:t/",
        );
        assert_eq!(ok, "1b");
    }

    /*
     * Append vs recovery: interrupt an append right after moving `t` to `.t.old`,
     * then race a fresh append against a reopening reader.
     */
    let host = TestHost::new(FilePolicy::AllOrigins);
    {
        let mut db = sim_db(&host);
        let mut s = Session::default();
        eval(&mut db, &mut s, "`:t/ set ([]id:1 2; v:10 20)");
        /*
         * Rename 0,1,2 are staged column/manifest files; rename 3 is `.t.intent`;
         * rename 4 is `t -> .t.old`; rename 5 is `.t.staged -> t`.
         */
        host.fs.fail_nth(Fault::Rename, 5);
        assert!(db.evaluate(&mut s, "`:t/ upsert ([]id:enlist 3; v:enlist 30)").is_err());
        host.fs.clear_faults();
    }
    let barrier = Arc::new(Barrier::new(2));
    let h_rec = {
        let host = host.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut db = sim_db(&host);
            barrier.wait();
            shown(
                &mut db,
                &mut Session::default(),
                "{[t](t~([]id:1 2 3;v:10 20 30)) or (t~([]id:1 2 3 4;v:10 20 30 40))} select from get `:t/",
            )
        })
    };
    let h_app = {
        let host = host.clone();
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let mut db = sim_db(&host);
            barrier.wait();
            eval(&mut db, &mut Session::default(), "`:t/ upsert ([]id:enlist 4; v:enlist 40)");
        })
    };
    assert_eq!(h_rec.join().unwrap(), "1b");
    h_app.join().unwrap();
    let mut verify = sim_db(&host);
    assert_eq!(
        shown(&mut verify, &mut Session::default(), "(select from get `:t/)~([]id:1 2 3 4;v:10 20 30 40)"),
        "1b"
    );
}

// ---- P0-5: Atomic splayed `set` replacement --------------------------------

#[test]
fn p0_5_splayed_set_replacement_never_mixes_tables_across_faults() {
    let faults = [
        Fault::Write { accept: 3 },
        Fault::NoSpace { accept: 0 },
        Fault::SyncFile,
        Fault::Rename,
        Fault::Remove,
        Fault::SyncDir,
    ];
    let scenarios: &[(&str, &str, &str, &str)] = &[
        // Equal row counts (the exact P0-5 observed bug!).
        ("equal_rows", "`:t/ set ([]a:1 2;b:3 4)", "`:t/ set ([]a:10 20;b:30 40)",
         "{[t](t~([]a:1 2;b:3 4);t~([]a:10 20;b:30 40))} select from get `:t/"),
        // Different row counts.
        ("diff_rows", "`:t/ set ([]a:1 2;b:3 4)", "`:t/ set ([]a:10 20 30;b:40 50 60)",
         "{[t](t~([]a:1 2;b:3 4);t~([]a:10 20 30;b:40 50 60))} select from get `:t/"),
        // Changed schema (removed `b`, added `c` and `d`).
        ("schema_change", "`:t/ set ([]a:1 2;b:3 4)", "`:t/ set ([]a:10 20;c:30 40;d:50 60)",
         "{[t](t~([]a:1 2;b:3 4);t~([]a:10 20;c:30 40;d:50 60))} select from get `:t/"),
        // Encoded (compressed) columns.
        ("encoded", "(`:t/;17;2;6) set ([]a:1 2;b:3 4)", "(`:t/;17;2;6) set ([]a:10 20;b:30 40)",
         "{[t](t~([]a:1 2;b:3 4);t~([]a:10 20;b:30 40))} select from get `:t/"),
    ];

    for &(label, init, replace, check) in scenarios {
        for (fault, crash) in faults.into_iter().flat_map(|f| [(f, false), (f, true)]) {
            for nth in 0..14 {
                let host = TestHost::new(FilePolicy::AllOrigins);
                let mut db = sim_db(&host);
                let mut s = Session::default();
                eval(&mut db, &mut s, init);
                host.fs.fail_nth(fault, nth);
                let replaced = db.evaluate(&mut s, replace).is_ok();
                host.fs.clear_faults();
                drop(db);
                if crash {
                    host.fs.crash();
                }
                let context = format!("{label} {fault:?} at {nth}, crash {crash}, replaced {replaced}");
                let states = shown(&mut sim_db(&host), &mut Session::default(), check);
                if replaced {
                    assert_eq!(states, "01b", "{context}");
                } else {
                    assert!(states == "10b" || states == "01b", "{context}: mixed state {states}");
                }
                // Repeat reopen agrees.
                assert_eq!(shown(&mut sim_db(&host), &mut Session::default(), check), states, "{context}: repeat");
            }
        }
    }
}

// ---- P1-1: Consistent splayed reads for retained, reopened, concurrent & external readers

#[test]
fn p1_1_retained_reopened_and_external_readers_observe_consistent_generations() {
    let faults = [Fault::Write { accept: 3 }, Fault::SyncFile, Fault::Rename, Fault::Remove, Fault::SyncDir];
    for fault in faults {
        for nth in 0..12 {
            let host = TestHost::new(FilePolicy::AllOrigins);
            let mut db = sim_db(&host);
            let mut s = Session::default();
            eval(&mut db, &mut s, "`:t/ set ([]a:1 2;b:3 4)");
            // Retain handle BEFORE appending.
            eval(&mut db, &mut s, "t:get `:t/");
            host.fs.fail_nth(fault, nth);
            let appended = db.evaluate(&mut s, "`:t/ upsert ([]a:enlist 5;b:enlist 6)").is_ok();
            host.fs.clear_faults();
            let context = format!("{fault:?} at {nth}, appended {appended}");

            /*
             * With publication stopped at this fault point, external readers
             * see a complete directory whenever the public path exists.
             */
            {
                let mut raw = host.fs.clone();
                if raw.stat(Path::new("/t")).is_ok() {
                    let a = storage::load_value_in(&mut raw, Path::new("/t/a")).unwrap().to_string();
                    let b = storage::load_value_in(&mut raw, Path::new("/t/b")).unwrap().to_string();
                    assert!(
                        (a == "1 2" && b == "3 4") || (a == "1 2 5" && b == "3 4 6"),
                        "{context}: external reader observed mixed columns a={a}, b={b}"
                    );
                }
            }

            // 2. Retained handle in the same DB sees one consistent generation (never `'length`).
            let retained = shown(
                &mut db,
                &mut s,
                "{[x](x~([]a:1 2;b:3 4);x~([]a:1 2 5;b:3 4 6))} select from t",
            );
            assert!(retained == "10b" || retained == "01b", "{context}: retained {retained}");
            let count = shown(&mut db, &mut s, "count t");
            assert_eq!(count, if retained == "01b" { "3" } else { "2" }, "{context}: count t");
            if appended {
                assert_eq!(retained, "01b", "{context}");
            }

            // 3. Independently reopened handle agrees.
            let reopened = shown(
                &mut sim_db(&host),
                &mut Session::default(),
                "{[x](x~([]a:1 2;b:3 4);x~([]a:1 2 5;b:3 4 6))} select from get `:t/",
            );
            assert_eq!(reopened, retained, "{context}: reopened");
        }
    }
}

#[test]
fn p1_1_concurrent_reader_and_writer_on_real_disk_never_see_mixed_columns() {
    let dir = tempfile::tempdir().unwrap();
    let table_path = dir.path().join("t");
    let path_str = qpath::symbol(&table_path, "/");

    {
        let mut db = real_db();
        eval(&mut db, &mut Session::default(), &format!("{path_str} set ([]a:1 2;b:101 102)"));
    }

    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let done = Arc::clone(&done);
        let path_str = path_str.clone();
        thread::spawn(move || {
            let mut db = real_db();
            let mut s = Session::default();
            eval(&mut db, &mut s, &format!("t:get {path_str}"));
            let mut reads = 0usize;
            while !done.load(Ordering::Relaxed) || reads < 10 {
                // Single-query read of both columns must always see exact correlation `b = a + 100`.
                let ok_retained = shown(&mut db, &mut s, "all exec b = 100 + a from t");
                assert_eq!(ok_retained, "1b", "retained read saw inconsistent generation");
                let ok_fresh = shown(&mut db, &mut s, &format!("all exec b = 100 + a from get {path_str}"));
                assert_eq!(ok_fresh, "1b", "fresh read saw inconsistent generation");
                reads += 1;
            }
        })
    };

    {
        let mut db = real_db();
        let mut s = Session::default();
        for n in 3..40 {
            eval(&mut db, &mut s, &format!("{path_str} set ([]a:til {n};b:100+til {n})"));
            eval(&mut db, &mut s, &format!("{path_str} upsert ([]a:enlist {n};b:enlist {})", 100 + n));
        }
    }
    done.store(true, Ordering::Relaxed);
    reader.join().unwrap();
}

// ---- P1-2: Atomic `open_log` rollback on rejection / late failure ----------

#[test]
fn p1_2_rejected_or_failing_open_log_leaves_caller_database_unchanged() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/a"));
    host.fs.create_dir(Path::new("/b"));

    // Build a gen-1 log whose checkpoint we move aside.
    {
        let mut src = sim_db(&host);
        let mut s = Session::default();
        src.open_log(Path::new("/a/main.log"), LogSync::Durable).unwrap();
        eval(&mut src, &mut s, "counter:1");
        eval(&mut src, &mut s, "\\l");
        eval(&mut src, &mut s, "counter:99");
    }
    host.fs.clone().remove(&checkpoint_path(Path::new("/a/main.log"))).unwrap();

    // Caller database with pre-existing state and birth order.
    let mut caller = sim_db(&host);
    let mut cs = Session::default();
    eval(&mut caller, &mut cs, "keep:77; first_var:1; second_var:2");

    // 1. Missing checkpoint for gen-1 log fails BEFORE mutating caller.
    let err = caller.open_log(Path::new("/a/main.log"), LogSync::Durable).unwrap_err();
    assert!(err.text().contains("generation 1 is newer"), "{err}");
    assert_eq!(shown(&mut caller, &mut cs, "keep"), "77");
    assert_eq!(caller.evaluate(&mut cs, "counter").unwrap_err().kind(), ErrorKind::Name);
    assert_eq!(shown(&mut caller, &mut cs, "key `."), "`keep`first_var`second_var");

    /*
     * 2. Late replay failure: record 1 mutates `keep` and defines `leaked`,
     *    record 2 fails with `'missing`. Caller state must roll back completely!
     */
    {
        let mut builder = sim_db(&host);
        let mut bs = Session::default();
        eval(&mut builder, &mut bs, "`:/b/bad.log set ()");
        eval(&mut builder, &mut bs, "h:hopen `:/b/bad.log");
        eval(&mut builder, &mut bs, "h enlist \"keep:999; leaked:1\"");
        eval(&mut builder, &mut bs, "h enlist \"missing+1\"");
        eval(&mut builder, &mut bs, "hclose h");
    }
    let err = caller.open_log(Path::new("/b/bad.log"), LogSync::Durable).unwrap_err();
    assert!(err.text().contains("replay failed"), "{err}");
    assert_eq!(shown(&mut caller, &mut cs, "keep"), "77");
    assert_eq!(caller.evaluate(&mut cs, "leaked").unwrap_err().kind(), ErrorKind::Name);
    assert_eq!(shown(&mut caller, &mut cs, "key `."), "`keep`first_var`second_var");

    // 3. Valid open on the same instance succeeds and applies effects exactly once.
    {
        let mut valid = sim_db(&host);
        let mut vs = Session::default();
        valid.open_log(Path::new("/b/good.log"), LogSync::Durable).unwrap();
        eval(&mut valid, &mut vs, "added:5");
    }
    caller.open_log(Path::new("/b/good.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut caller, &mut cs, "(keep;added)"), "77 5");
    assert_eq!(shown(&mut caller, &mut cs, "key `."), "`keep`first_var`second_var`added");
}

// ---- P1-3: Checkpoint preserves observable namespace definition order ------

#[test]
fn p1_3_checkpoint_preserves_namespace_order_and_rollback_restores_birth_order() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/db"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/db/main.log"), LogSync::Durable).unwrap();

    /*
     * Root names in non-alphabetical order, nested namespaces, delete/rebind,
     * and enumerated values (including one whose domain was deleted & rebound later!).
     */
    eval(&mut db, &mut s, "zed:1");
    eval(&mut db, &mut s, "alpha:2");
    eval(&mut db, &mut s, "sym:`a`b");
    eval(&mut db, &mut s, "enum_before:`sym$`b`a");
    eval(&mut db, &mut s, "delete sym from `.");
    eval(&mut db, &mut s, "mid:3");
    eval(&mut db, &mut s, "sym:`a`b");
    eval(&mut db, &mut s, "delete zed from `.");
    eval(&mut db, &mut s, "zed:10");
    eval(&mut db, &mut s, ".z2.beta:100; .z2.alpha:200; .a1.x:300; .z2.sub.y:400");

    // Failed request deleting & rebinding `alpha` must roll back BOTH value AND birth order!
    assert!(db.evaluate(&mut s, "delete alpha from `.; alpha:999; missing+1").is_err());
    assert!(db.evaluate(&mut s, "ghost:1; missing+1").is_err());

    let expected_root_keys = shown(&mut db, &mut s, "key `.");
    let expected_ns = shown(&mut db, &mut s, "key `");
    let expected_z2_keys = shown(&mut db, &mut s, "key `.z2");
    let expected_z2_val = eval(&mut db, &mut s, "value `.z2");
    let expected_root_val = eval(&mut db, &mut s, "value `.");
    assert_eq!(expected_root_keys, "`alpha`enum_before`mid`sym`zed");
    assert_eq!(expected_ns, "`q`Q`h`j`o`z2`a1");
    assert_eq!(expected_z2_keys, "``beta`alpha`sub");
    assert_eq!(shown(&mut db, &mut s, "(alpha;type enum_before;enum_before)"), "2\n20h\n`sym$`b`a");

    // Checkpoint and also take a backup.
    eval(&mut db, &mut s, "\\l");
    db.backup_log(Path::new("/bak")).unwrap();
    drop(db);

    for path in ["/db/main.log", "/bak/main.log"] {
        let mut reopened = sim_db(&host);
        let mut rs = Session::default();
        reopened.open_log(Path::new(path), LogSync::Durable).unwrap();
        assert_eq!(shown(&mut reopened, &mut rs, "key `."), expected_root_keys, "{path}");
        assert_eq!(shown(&mut reopened, &mut rs, "key `"), expected_ns, "{path}");
        assert_eq!(shown(&mut reopened, &mut rs, "key `.z2"), expected_z2_keys, "{path}");
        assert!(eval(&mut reopened, &mut rs, "value `.z2").identical(&expected_z2_val), "{path}: .z2");
        assert!(eval(&mut reopened, &mut rs, "value `.").identical(&expected_root_val), "{path}: root");
        assert_eq!(shown(&mut reopened, &mut rs, "(type enum_before;enum_before)"), "20h\n`sym$`b`a", "{path}");
    }
}

// ---- P1: Namespace keys do not run view code -------------------------------

#[test]
fn p1_namespace_key_does_not_evaluate_views() {
    let mut db = Database::new();
    let mut s = Session::default();
    eval(&mut db, &mut s, "a:1");
    eval(&mut db, &mut s, "broken::missing+1");
    eval(&mut db, &mut s, "hits:0");
    eval(&mut db, &mut s, "side::{hits::hits+1; 42}[]");
    eval(&mut db, &mut s, "\\d .ns");
    eval(&mut db, &mut s, "x:10");
    eval(&mut db, &mut s, "ns_broken::nope+1");
    eval(&mut db, &mut s, "\\d .");
    eval(&mut db, &mut s, ".ns.sub.v:1");

    assert_eq!(shown(&mut db, &mut s, "key `."), "`a`broken`hits`side");
    assert_eq!(shown(&mut db, &mut s, "hits"), "0");
    assert_eq!(shown(&mut db, &mut s, "key `.ns"), "``x`ns_broken`sub");
    assert_eq!(shown(&mut db, &mut s, "key `.ns.sub"), "``v");
    // Reading `side` directly still computes it.
    assert_eq!(shown(&mut db, &mut s, "side"), "42");
    assert_eq!(shown(&mut db, &mut s, "hits"), "1");
}

// ---- P1: Byte-valued symbol identity ---------------------------------------

#[test]
fn p1_byte_valued_symbols_preserve_raw_bytes_and_distinct_identity() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = sim_db(&host);
    let mut s = Session::default();

    eval(&mut db, &mut s, "s1:`$\"c\"$0x80; s2:`$\"c\"$0xff");
    assert_eq!(shown(&mut db, &mut s, "s1~s2"), "0b");
    assert_eq!(shown(&mut db, &mut s, "s1=s2"), "0b");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string s1"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string s2"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "count distinct (s1;s2;s1)"), "2");
    assert_eq!(shown(&mut db, &mut s, "count group (s1;s2;s1)"), "2");
    assert_eq!(shown(&mut db, &mut s, "(group (s1;s2;s1)) s1"), "0 2");
    assert_eq!(shown(&mut db, &mut s, "(group (s1;s2;s1)) s2"), ",1");

    // Wire serialization (`-8!` / `-9!`) preserves both symbols distinctly.
    assert_eq!(shown(&mut db, &mut s, "r:-9!-8!(s1;s2); (r[0]~s1;r[1]~s2;\"x\"$string r[1])"), "1b\n1b\n,0xff");

    // File storage (`set` / `get`) and enum domains (`.Q.en` + splayed table) preserve raw bytes.
    eval(&mut db, &mut s, "`:syms set (s1;s2)");
    assert_eq!(shown(&mut db, &mut s, "f:get `:syms; (f[0]~s1;f[1]~s2;\"x\"$string f[1])"), "1b\n1b\n,0xff");
    eval(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]s:(s1;s2;s1);v:1 2 3)]");
    let loaded = eval(&mut db, &mut s, "exec s from get `:t/");
    let Value::Vector(Column::Enums(dom, idx)) = loaded else { panic!("expected enums: {loaded:?}") };
    assert_eq!(dom.symbols, vec![Sym::from_bytes(&[0x80]), Sym::from_bytes(&[0xff])]);
    assert_eq!(&*idx, &[0, 1, 0]);
}

// ---- P1: Column-hashed table grouping and distinct -------------------------

#[test]
fn p1_table_grouping_is_fast_and_handles_nulls_floats_enums_and_order() {
    let mut db = Database::new();
    let mut s = Session::default();

    // Correctness across duplicates, nulls, -0.0/+0.0, exact floats, enums, and first-occurrence order.
    eval(&mut db, &mut s, "sym:`b`a");
    eval(
        &mut db,
        &mut s,
        "t:([]k:`sym$`a`b`a`a`b; f:0n 0.0 -0.0 0n 1.0; n:0N 1 1 0N 2)",
    );
    let g = eval(&mut db, &mut s, "group t");
    let Value::Dict(dict) = &g else { panic!("{g}") };
    assert_eq!(dict.keys().count(), 4);
    assert_eq!(
        shown(&mut db, &mut s, "value group t"),
        "0 3\n,1\n,2\n,4"
    );
    // -0.0 and +0.0 group together when all other columns match; 1.0 and 1.0+1e-15 stay distinct.
    eval(&mut db, &mut s, "tf:([]x:0.0 -0.0 0n 0n 1.0,1.0+1e-15; y:1 1 2 2 3 3)");
    assert_eq!(shown(&mut db, &mut s, "value group tf"), "0 1\n2 3\n,4\n,5");
    assert_eq!(shown(&mut db, &mut s, "count distinct tf"), "4");

    // Performance check: 4,096 distinct rows must finish in milliseconds, not O(N^2) seconds.
    eval(&mut db, &mut s, "big:([]k:til 4096; v:til 4096)");
    let start = Instant::now();
    for _ in 0..5 {
        assert_eq!(shown(&mut db, &mut s, "count group big"), "4096");
        assert_eq!(shown(&mut db, &mut s, "count distinct big"), "4096");
    }
    let elapsed = start.elapsed();
    assert!(elapsed.as_secs_f64() < 2.0, "hashed table group/distinct unexpectedly slow: {elapsed:?}");
}

#[test]
#[cfg(unix)]
fn file_alias_cannot_be_a_second_log_writer_or_repair_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.log");
    let mut db = real_db();
    db.open_log(&path, LogSync::Durable).unwrap();
    let mut s = Session::default();
    eval(&mut db, &mut s, "counter:11");
    let symbolic = dir.path().join("symbolic.log");
    let hard = dir.path().join("hard.log");
    std::os::unix::fs::symlink(&path, &symbolic).unwrap();
    std::fs::hard_link(&path, &hard).unwrap();
    for alias in [&symbolic, &hard] {
        let mut second = real_db();
        assert!(second.open_log(alias, LogSync::Durable).is_err());
        assert!(second.repair_log(alias).is_err());
    }
    eval(&mut db, &mut s, r"\l");
    eval(&mut db, &mut s, "counter:29");
    drop(db);
    assert_eq!(reopen_real_counter(&path), "29");
}

#[test]
fn backup_refresh_after_upgrading_a_legacy_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.log");
    let backup = dir.path().join("backup");
    let mut db = real_db();
    let mut s = Session::default();
    // Legacy marker produced by master before checkpoint IDs were introduced.
    let marker = eval(&mut db, &mut s, "{[generation;database]}");
    let mut bytes = vec![0xff, 1, 0, 0, 0, 0, 0, 0];
    krustdb_engine::codec::encode(&Value::List((vec![marker, Value::Long(7), Value::Guid([7; 16])]).into()), &mut bytes).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    krustdb_engine::codec::encode(&Value::Vector(Column::Chars(b"counter:12".to_vec().into())), &mut bytes).unwrap();
    std::fs::write(checkpoint_path(&path), bytes).unwrap();

    db.open_log(&path, LogSync::Durable).unwrap();
    assert_eq!(shown(&mut db, &mut s, "counter"), "12");
    eval(&mut db, &mut s, r"\l");
    db.backup_log(&backup).unwrap();
    drop(db);
    let mut db = real_db();
    db.open_log(&path, LogSync::Durable).unwrap();
    db.backup_log(&backup).unwrap();
    eval(&mut db, &mut s, "counter:29");
    eval(&mut db, &mut s, r"\l");
    db.backup_log(&backup).unwrap();
    assert_eq!(reopen_real_counter(&backup.join("main.log")), "29");
}

#[test]
fn rejected_replay_preserves_seed_and_next_draw() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.log");
    let mut bytes = vec![0xff, 1, 0, 0, 0, 0, 0, 0];
    for cmd in [r"\S 77", "4?100", "missingAuditName"] {
        krustdb_engine::codec::encode(&Value::Vector(Column::Chars(cmd.as_bytes().to_vec().into())), &mut bytes).unwrap();
    }
    std::fs::write(&path, bytes).unwrap();
    let (mut db, mut reference) = (real_db(), real_db());
    let mut s = Session::default();
    for d in [&mut db, &mut reference] {
        eval(d, &mut s, r"\S 42");
        eval(d, &mut s, "3?100");
    }
    assert!(db.open_log(&path, LogSync::Durable).is_err());
    assert_eq!(shown(&mut db, &mut s, r"\S"), "42i");
    assert_eq!(shown(&mut db, &mut s, "5?100"), shown(&mut reference, &mut s, "5?100"));
}

#[test]
fn distinct_byte_global_names_survive_replay_and_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.log");
    let mut s = Session::default();
    let mut db = real_db();
    db.open_log(&path, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, r#"x:`$enlist "c"$0x80;y:`$enlist "c"$0xff;x set 11;y set 29"#);
    drop(db);
    for checkpoint in [true, false] {
        let mut db = real_db();
        db.open_log(&path, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "(get x;get y)"), "11 29");
        assert_eq!(shown(&mut db, &mut s, "(x,y)~ -2#key `."), "1b");
        if checkpoint { eval(&mut db, &mut s, r"\l"); }
    }
}

#[test]
fn changing_directory_keeps_checkpoint_and_log_in_the_original_directory() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/live"));
    host.fs.create_dir(Path::new("/other"));
    let mut db = sim_db(&host);
    let mut s = Session::default();
    eval(&mut db, &mut s, r"\cd /live");
    db.open_log(Path::new("main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    eval(&mut db, &mut s, r"\cd /other");
    eval(&mut db, &mut s, r"\l");
    eval(&mut db, &mut s, "counter:29");
    drop(db);
    assert_eq!(reopen_sim_counter(&host, "/live/main.log"), "29");
    assert!(host.fs.clone().list(Path::new("/other")).unwrap().is_empty());
}

// ---- Follow-up review regressions (2026-12-09) + Open P1 large-generation refresh

#[test]
fn table_updates_preserve_unrelated_objects_and_nested_directories() {
    let blob: Vec<u8> = (0..160_003).map(|i| (i % 251) as u8).collect();
    let dir = tempfile::tempdir().unwrap();
    let mut db = real_db();
    let mut s = Session::default();

    // Path 1: upsert preserves an unlisted q object and a nested application directory.
    let t1 = dir.path().join("t1");
    let table = qpath::symbol(&t1, "/");
    eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));
    eval(&mut db, &mut s, &format!("{} set 42", qpath::symbol(&t1, "/info")));
    let app1 = t1.join("app").join("nested");
    std::fs::create_dir_all(&app1).unwrap();
    std::fs::write(t1.join("app").join("meta.txt"), b"v1-meta").unwrap();
    std::fs::write(app1.join("blob.bin"), &blob).unwrap();

    eval(&mut db, &mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)"));
    assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, &format!("exec b from get {table}")), "10 20 30");
    assert_eq!(shown(&mut db, &mut s, &format!("get {}", qpath::symbol(&t1, "/info"))), "42");
    assert_eq!(std::fs::read(t1.join("app").join("meta.txt")).unwrap(), b"v1-meta");
    assert_eq!(std::fs::read(app1.join("blob.bin")).unwrap(), blob);

    // Path 2: column amendment (existing and newly added column) preserves unrelated entries.
    let t2 = dir.path().join("t2");
    let table = qpath::symbol(&t2, "/");
    eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));
    eval(&mut db, &mut s, &format!("{} set 99", qpath::symbol(&t2, "/info")));
    let app2 = t2.join("app").join("sub");
    std::fs::create_dir_all(&app2).unwrap();
    std::fs::write(t2.join("app").join("manifest.json"), b"{\"keep\":true}").unwrap();

    eval(&mut db, &mut s, &format!("@[{table};`b;+;100]"));
    eval(&mut db, &mut s, &format!("@[{table};`c;:;7 8]"));
    assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2");
    assert_eq!(shown(&mut db, &mut s, &format!("exec b from get {table}")), "110 120");
    assert_eq!(shown(&mut db, &mut s, &format!("get {}", qpath::symbol(&t2, "/c"))), "7 8");
    assert_eq!(shown(&mut db, &mut s, &format!("get {}", qpath::symbol(&t2, "/info"))), "99");
    assert_eq!(std::fs::read(t2.join("app").join("manifest.json")).unwrap(), b"{\"keep\":true}");
    assert!(app2.is_dir());
}

#[test]
fn opening_database_root_preserves_unrelated_hidden_staging_and_locks() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/db"));
    {
        let mut db = sim_db(&host);
        let mut s = Session::default();
        eval(&mut db, &mut s, "`:db/t/ set ([]a:1 2; b:10 20)");
        eval(&mut db, &mut s, "`:db/u/ set ([]a:1 2; b:10 20)");
        // Trigger a genuine interrupted replacement of `u` right after `u -> old`.
        host.fs.fail_nth(Fault::Rename, 5);
        assert!(db.evaluate(&mut s, "`:db/u/ upsert ([]a:enlist 3; b:enlist 30)").is_err());
        host.fs.clear_faults();
    }
    // Create unrelated hidden files and directories alongside the interrupted publication.
    host.fs.create_dir(Path::new("/db/.import.staged"));
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/db/.import.staged/manifest"), b"external-manifest").unwrap();
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/db/.ingest.lock"), b"external-lock").unwrap();
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/db/.other.intent"), b"not-a-krustdb-intent\n").unwrap();
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/db/.krustdb-table.user.lock"), b"user-lock-data").unwrap();
    host.fs.create_dir(Path::new("/db/.krustdb-table.user.staged"));
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/db/.krustdb-table.user.staged/notes"), b"keep-me").unwrap();
    /*
     * Also place an abandoned KrustDB-owned staging dir (with complete sibling
     * `.staging` ownership record) and idle KrustDB lock.
     */
    host.fs.create_dir(Path::new("/db/.krustdb-table.abandoned.staged"));
    krustdb_engine::fs::publish(
        &mut host.fs.clone(),
        Path::new("/db/.krustdb-table.abandoned.staging"),
        b"krustdb-splayed-staging-v1\nabandoned\n.krustdb-table.abandoned.staged\n",
    )
    .unwrap();
    krustdb_engine::fs::publish(
        &mut host.fs.clone(),
        Path::new("/db/.krustdb-table.abandoned.lock"),
        b"krustdb-table-lock-v1\n",
    )
    .unwrap();

    let mut db = sim_db(&host);
    let mut s = Session::default();
    eval(&mut db, &mut s, r"\l /db");

    // Genuine interrupted KrustDB publication recovered and its artifacts cleaned up.
    assert_eq!(shown(&mut db, &mut s, "exec a from t"), "1 2");
    assert_eq!(shown(&mut db, &mut s, "exec a from u"), "1 2 3");
    let entries = host.fs.clone().list(Path::new("/db")).unwrap();
    assert!(!entries.iter().any(|n| n.starts_with(".krustdb-table.u.")), "leftovers: {entries:?}");
    assert!(!entries.iter().any(|n| n.starts_with(".krustdb-table.abandoned.")), "leftovers: {entries:?}");

    // Every unrelated hidden file and directory survived intact.
    assert_eq!(host.fs.contents(Path::new("/db/.import.staged/manifest")).as_deref(), Some(b"external-manifest".as_slice()));
    assert_eq!(host.fs.contents(Path::new("/db/.ingest.lock")).as_deref(), Some(b"external-lock".as_slice()));
    assert_eq!(host.fs.contents(Path::new("/db/.other.intent")).as_deref(), Some(b"not-a-krustdb-intent\n".as_slice()));
    assert_eq!(host.fs.contents(Path::new("/db/.krustdb-table.user.lock")).as_deref(), Some(b"user-lock-data".as_slice()));
    assert_eq!(host.fs.contents(Path::new("/db/.krustdb-table.user.staged/notes")).as_deref(), Some(b"keep-me".as_slice()));
}

#[test]
fn startup_recovery_refuses_sibling_checkpoint_without_modifying_files() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed");
    let branch_a = dir.path().join("branch_a");
    let branch_b = dir.path().join("branch_b");
    let branch_c = dir.path().join("branch_c");
    for d in [&seed, &branch_a, &branch_b, &branch_c] {
        std::fs::create_dir_all(d).unwrap();
    }
    let mut s = Session::default();
    {
        let mut db = real_db();
        db.open_log(&seed.join("main.log"), LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "counter:1");
        eval(&mut db, &mut s, r"\l");
    }
    for dst in [&branch_a, &branch_b, &branch_c] {
        std::fs::copy(seed.join("main.log"), dst.join("main.log")).unwrap();
        std::fs::copy(checkpoint_path(&seed.join("main.log")), checkpoint_path(&dst.join("main.log"))).unwrap();
    }

    // Branch A writes 11 and checkpoints to generation 2 (save pre-rotation gen-1 log too).
    let pre_rotation_a_log;
    {
        let mut a = real_db();
        a.open_log(&branch_a.join("main.log"), LogSync::Durable).unwrap();
        eval(&mut a, &mut s, "counter:11");
        pre_rotation_a_log = std::fs::read(branch_a.join("main.log")).unwrap();
        eval(&mut a, &mut s, r"\l");
    }
    let ckpt_a_gen2 = std::fs::read(checkpoint_path(&branch_a.join("main.log"))).unwrap();

    // Branch B writes divergent 29 in generation 1 (same length as 11).
    {
        let mut b = real_db();
        b.open_log(&branch_b.join("main.log"), LogSync::Durable).unwrap();
        eval(&mut b, &mut s, "counter:29");
    }
    // Branch C writes 11 followed by 29 in generation 1 (longer than A's covered gen-1 log).
    {
        let mut c = real_db();
        c.open_log(&branch_c.join("main.log"), LogSync::Durable).unwrap();
        eval(&mut c, &mut s, "counter:11");
        eval(&mut c, &mut s, "counter:29");
    }

    /*
     * Pairing A's gen-2 checkpoint with B's divergent gen-1 log OR C's longer gen-1 log
     * must fail without modifying either file.
     */
    for (label, log_src) in [("divergent", &branch_b), ("longer", &branch_c)] {
        let mixed = dir.path().join(format!("mixed_{label}"));
        std::fs::create_dir_all(&mixed).unwrap();
        let mixed_log = mixed.join("main.log");
        let mixed_ckpt = checkpoint_path(&mixed_log);
        let orig_log = std::fs::read(log_src.join("main.log")).unwrap();
        std::fs::write(&mixed_log, &orig_log).unwrap();
        std::fs::write(&mixed_ckpt, &ckpt_a_gen2).unwrap();

        let mut db = real_db();
        let err = db.open_log(&mixed_log, LogSync::Durable).unwrap_err();
        assert!(
            err.text().contains("different branch") || err.text().contains("not covered"),
            "{label}: unexpected error: {err}"
        );
        assert_eq!(std::fs::read(&mixed_log).unwrap(), orig_log, "{label}: log was mutated");
        assert_eq!(std::fs::read(&mixed_ckpt).unwrap(), ckpt_a_gen2, "{label}: checkpoint was mutated");
    }

    // Legitimate interrupted checkpoint (A's gen-2 checkpoint + A's covered gen-1 log) still succeeds.
    let interrupted = dir.path().join("interrupted_ckpt");
    std::fs::create_dir_all(&interrupted).unwrap();
    let int_log = interrupted.join("main.log");
    std::fs::write(&int_log, &pre_rotation_a_log).unwrap();
    std::fs::write(checkpoint_path(&int_log), &ckpt_a_gen2).unwrap();
    let mut db = real_db();
    let report = db.open_log(&int_log, LogSync::Durable).unwrap();
    assert!(report.rotated);
    assert_eq!(report.generation, 2);
    assert_eq!(shown(&mut db, &mut s, "counter"), "11");
}

#[test]
fn missing_or_invalid_source_checkpoint_refuses_backup_and_preserves_destination() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let bak = dir.path().join("bak");
    let fresh = dir.path().join("fresh");
    let aside = dir.path().join("aside.checkpoint");
    std::fs::create_dir_all(&live).unwrap();

    let mut db = real_db();
    let mut s = Session::default();
    let live_log = live.join("main.log");
    db.open_log(&live_log, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    db.backup_log(&bak).unwrap();
    let orig_bak_log = std::fs::read(bak.join("main.log")).unwrap();
    assert!(!checkpoint_path(&bak.join("main.log")).exists());

    eval(&mut db, &mut s, r"\l");
    eval(&mut db, &mut s, "counter:29");

    // Move the source checkpoint aside while the database stays open.
    let live_ckpt = checkpoint_path(&live_log);
    std::fs::rename(&live_ckpt, &aside).unwrap();

    let err = db.backup_log(&bak).unwrap_err();
    assert!(err.text().contains("checkpoint"), "{err}");
    assert!(db.backup_log(&fresh).is_err());
    assert!(!fresh.exists(), "refused backup should not create destination directory");
    assert_eq!(std::fs::read(bak.join("main.log")).unwrap(), orig_bak_log);
    assert!(!checkpoint_path(&bak.join("main.log")).exists());
    assert_eq!(reopen_real_counter(&bak.join("main.log")), "11");

    // A damaged source checkpoint must also be refused without modifying the backup.
    std::fs::write(&live_ckpt, b"not-a-checkpoint").unwrap();
    assert!(db.backup_log(&bak).is_err());
    assert_eq!(std::fs::read(bak.join("main.log")).unwrap(), orig_bak_log);
    assert!(!checkpoint_path(&bak.join("main.log")).exists());
    assert_eq!(reopen_real_counter(&bak.join("main.log")), "11");

    // Restoring the valid source checkpoint allows refresh to succeed.
    std::fs::rename(&aside, &live_ckpt).unwrap();
    db.backup_log(&bak).unwrap();
    assert_eq!(reopen_real_counter(&bak.join("main.log")), "29");
}

#[test]
fn nested_same_table_amendment_completes_promptly_and_updates_both_columns() {
    let dir = tempfile::tempdir().unwrap();
    let real_parent = dir.path().join("real");
    std::fs::create_dir_all(&real_parent).unwrap();
    let table_path = real_parent.join("t");
    #[cfg(unix)]
    let alias_parent = {
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real_parent, &alias).unwrap();
        alias
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let table = qpath::symbol(&table_path, "/");
    let info = qpath::symbol(&table_path, "/info");
    #[cfg(unix)]
    let alias_table = qpath::symbol(&alias_parent.join("t"), "/");

    let worker = thread::spawn(move || {
        let mut db = real_db();
        let mut s = Session::default();
        eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));
        eval(&mut db, &mut s, &format!("{info} set 77"));
        eval(&mut db, &mut s, &format!("@[{table};`a;{{[x] @[{table};`b;+;10]; x+1}}]"));
        let after_first = (
            shown(&mut db, &mut s, &format!("exec a from get {table}")),
            shown(&mut db, &mut s, &format!("exec b from get {table}")),
            shown(&mut db, &mut s, &format!("get {info}")),
        );
        #[cfg(unix)]
        let after_alias = {
            eval(&mut db, &mut s, &format!("@[{table};`a;{{[x] @[{alias_table};`b;+;10]; x+1}}]"));
            (
                shown(&mut db, &mut s, &format!("exec a from get {table}")),
                shown(&mut db, &mut s, &format!("exec b from get {table}")),
            )
        };
        #[cfg(not(unix))]
        let after_alias = (String::from("3 4"), String::from("30 40"));
        let _ = tx.send((after_first, after_alias));
    });

    let ((a1, b1, info1), (a2, b2)) = rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("nested same-table amendment deadlocked");
    worker.join().unwrap();
    assert_eq!((a1.as_str(), b1.as_str(), info1.as_str()), ("2 3", "20 30", "77"));
    assert_eq!((a2.as_str(), b2.as_str()), ("3 4", "30 40"));
}

#[test]
fn disk_query_predicate_side_effects_run_once_when_table_is_replaced_mid_query() {
    let dir = tempfile::tempdir().unwrap();
    let table = dir.path().join("t");
    let mut db = real_db();
    let mut s = Session::default();

    let target = qpath::symbol(&table, "/");
    eval(&mut db, &mut s, &format!("{target} set ([]a:1 2; b:10 20)"));
    eval(&mut db, &mut s, "hits:0");
    eval(
        &mut db,
        &mut s,
        &format!(
            "res:select from (get {target}) where {{[x] hits+:1; if[hits=1; {target} set ([]a:100 200 300; b:1 2 3)]; x>0}}[a]",
        ),
    );
    assert_eq!(shown(&mut db, &mut s, "hits"), "1", "predicate side effects must run only once");
    assert_eq!(shown(&mut db, &mut s, "res~([]a:1 2; b:10 20)"), "1b");
    assert_eq!(shown(&mut db, &mut s, &format!("(select from get {target})~([]a:100 200 300; b:1 2 3)")), "1b");
}

#[test]
fn distinct_byte_valued_file_symbols_do_not_alias_or_overwrite() {
    /*
     * Part 1: On SimFs (and any Unix filesystem supporting arbitrary non-NUL bytes),
     * `:\x80` and `:\xff` create and read back two completely independent files.
     */
    #[cfg(unix)]
    {
        let host = TestHost::new(FilePolicy::AllOrigins);
        host.fs.create_dir(Path::new("/d"));
        let mut db = sim_db(&host);
        let mut s = Session::default();
        eval(&mut db, &mut s, r#"f1:`$":/d/",enlist "c"$0x80; f2:`$":/d/",enlist "c"$0xff"#);
        eval(&mut db, &mut s, "f1 set 11; f2 set 29");
        assert_eq!(shown(&mut db, &mut s, "get f1"), "11");
        assert_eq!(shown(&mut db, &mut s, "get f2"), "29");
        let Value::Vector(Column::Symbols(entries)) = eval(&mut db, &mut s, "key `:/d") else {
            panic!("expected symbol vector");
        };
        let raw_entries: Vec<&[u8]> = entries.iter().map(|sym| sym.as_bytes()).collect();
        assert_eq!(raw_entries, vec![&[0x80][..], &[0xff][..]]);

        // Raw byte file verbs also keep the two paths distinct.
        eval(&mut db, &mut s, r#"b1:`$":/d/r",enlist "c"$0x80; b2:`$":/d/r",enlist "c"$0xff"#);
        eval(&mut db, &mut s, "b1 1: 0x1122; b2 1: 0x334455");
        assert_eq!(shown(&mut db, &mut s, "read1 b1"), "0x1122");
        assert_eq!(shown(&mut db, &mut s, "read1 b2"), "0x334455");
        assert_eq!(shown(&mut db, &mut s, "(hcount b1; hcount b2)"), "2 3");
    }

    /*
     * Part 2: On the real OS filesystem, the two byte-valued file symbols either
     * create two distinct independent files (returning 11 and 29) or are rejected
     * cleanly before any write (for example EILSEQ on macOS APFS) — never aliasing.
     */
    let dir = tempfile::tempdir().unwrap();
    let mut db = real_db();
    let mut s = Session::default();
    let prefix = [b":", dir.path().as_os_str().as_encoded_bytes(), b"/"].concat();
    let prefix = Value::Vector(Column::Chars(prefix.into()));
    eval(&mut db, &mut s, &format!(r#"f1:`${prefix},enlist "c"$0x80; f2:`${prefix},enlist "c"$0xff"#));
    let w1 = db.evaluate(&mut s, "f1 set 11");
    let w2 = db.evaluate(&mut s, "f2 set 29");
    match (w1, w2) {
        (Ok(_), Ok(_)) => {
            assert_eq!(shown(&mut db, &mut s, "get f1"), "11");
            assert_eq!(shown(&mut db, &mut s, "get f2"), "29");
            let count = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(count, 2, "must create two distinct files on disk");
        }
        (Err(_), Err(_)) => {
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                0,
                "rejected unrepresentable filenames must leave no files behind"
            );
        }
        (r1, r2) => panic!("unexpected asymmetric outcome for 0x80 vs 0xff: {r1:?} vs {r2:?}"),
    }
}

#[test]
fn rejected_open_log_replay_isolates_working_directory_on_real_host() {
    /*
     * Part 1: Real SystemHost — replay tries `\cd <other>` then fails on an undefined name.
     * The real process working directory must never change, and relative reads must stay
     * in the caller's original working directory.
     */
    let orig_cwd = std::env::current_dir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("Cargo.toml"), b"OTHER_DIR_SENTINEL\n").unwrap();

    let bad_log = dir.path().join("bad_cwd.log");
    let mut bytes = vec![0xff, 1, 0, 0, 0, 0, 0, 0];
    let cd_cmd = format!(r"\cd {}", other.display());
    for cmd in [cd_cmd.as_str(), "probe:first read0 `:Cargo.toml", "missingCwdAuditName"] {
        krustdb_engine::codec::encode(&Value::Vector(Column::Chars(cmd.as_bytes().to_vec().into())), &mut bytes).unwrap();
    }
    std::fs::write(&bad_log, bytes).unwrap();

    let mut db = real_db();
    let mut s = Session::default();
    assert!(db.open_log(&bad_log, LogSync::Durable).is_err());
    assert_eq!(std::env::current_dir().unwrap(), orig_cwd, "failed open_log mutated process cwd");
    assert!(db.evaluate(&mut s, "probe").is_err(), "failed replay leaked bindings");
    if orig_cwd.join("Cargo.toml").exists() {
        let line = shown(&mut db, &mut s, "first read0 `:Cargo.toml");
        assert!(!line.contains("OTHER_DIR_SENTINEL"), "relative read resolved in wrong directory: {line}");
    }

    /*
     * Part 2: Simulated host — verify both failed rollback AND successful commit of `\cd`
     * plus relative reads inside replay.
     */
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/orig"));
    host.fs.create_dir(Path::new("/other"));
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/orig/marker.txt"), b"from-orig\n").unwrap();
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/other/marker.txt"), b"from-other\n").unwrap();

    let mut bad = vec![0xff, 1, 0, 0, 0, 0, 0, 0];
    for cmd in [r"\cd /other", "seen:first read0 `:marker.txt", "missingSimCwdName"] {
        krustdb_engine::codec::encode(&Value::Vector(Column::Chars(cmd.as_bytes().to_vec().into())), &mut bad).unwrap();
    }
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/bad.log"), &bad).unwrap();

    let mut sim = sim_db(&host);
    eval(&mut sim, &mut s, r"\cd /orig");
    assert!(sim.open_log(Path::new("/bad.log"), LogSync::Durable).is_err());
    assert_eq!(shown(&mut sim, &mut s, r"\cd"), "\"/orig\"");
    assert_eq!(shown(&mut sim, &mut s, "first read0 `:marker.txt"), "\"from-orig\"");
    assert!(sim.evaluate(&mut s, "seen").is_err());

    let mut good = vec![0xff, 1, 0, 0, 0, 0, 0, 0];
    for cmd in [r"\cd /other", "seen:first read0 `:marker.txt"] {
        krustdb_engine::codec::encode(&Value::Vector(Column::Chars(cmd.as_bytes().to_vec().into())), &mut good).unwrap();
    }
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/good.log"), &good).unwrap();
    sim.open_log(Path::new("/good.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut sim, &mut s, r"\cd"), "\"/other\"");
    assert_eq!(shown(&mut sim, &mut s, "seen"), "\"from-other\"");
    assert_eq!(shown(&mut sim, &mut s, "first read0 `:marker.txt"), "\"from-other\"");
}

#[test]
fn large_generation_backup_refresh_survives_multiple_restarts_and_checkpoint() {
    /*
     * Part 1: Durable simulated disk with 4,200 updates (> 4,096 prefix cap), multiple
     * backup points, crashes/restarts before and after checkpoint, interrupted refresh,
     * bounded checkpoint metadata size, and equal-length divergent branch refusal.
     */
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/live"));
    let log = Path::new("/live/main.log");
    let mut s = Session::default();

    {
        let mut db = sim_db(&host);
        db.open_log(log, LogSync::Durable).unwrap();
        eval(&mut db, &mut s, "counter:0");
        db.backup_log(Path::new("/bak1")).unwrap();
        db.backup_log(Path::new("/bak_interrupted")).unwrap();
        db.backup_log(Path::new("/div")).unwrap();
        for i in 1..=2100 {
            eval(&mut db, &mut s, &format!("counter:{i}"));
        }
        db.backup_log(Path::new("/bak2")).unwrap();
    }
    // Restart #1 (with crash) before checkpoint.
    host.fs.crash();
    {
        let mut db = sim_db(&host);
        db.open_log(log, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "counter"), "2100");
        for i in 2101..=4200 {
            eval(&mut db, &mut s, &format!("counter:{i}"));
        }
    }
    // Restart #2 before checkpoint, then checkpoint generation 0 (> 4,096 records).
    host.fs.crash();
    {
        let mut db = sim_db(&host);
        db.open_log(log, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "counter"), "4200");
        eval(&mut db, &mut s, r"\l");
    }
    // Verify checkpoint metadata stays compact (only remembered backup points, not 4,200 digests).
    let ckpt_len = host.fs.contents(&checkpoint_path(log)).unwrap().len();
    assert!(ckpt_len < 2048, "checkpoint grew unexpectedly large for 4,200 records: {ckpt_len} bytes");

    // Create an equal-length divergent branch from `/div` (`counter:9` matches `counter:1` length).
    {
        let mut div = sim_db(&host);
        div.open_log(Path::new("/div/main.log"), LogSync::Durable).unwrap();
        eval(&mut div, &mut s, "counter:9");
    }

    // Restart #3 AFTER checkpoint, then refresh both earlier backups and test interrupted refresh.
    host.fs.crash();
    {
        let mut db = sim_db(&host);
        db.open_log(log, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "counter"), "4200");

        let start = Instant::now();
        db.backup_log(Path::new("/bak1")).unwrap();
        db.backup_log(Path::new("/bak2")).unwrap();
        assert!(start.elapsed().as_secs_f64() < 2.0, "backup refresh took too long");

        // Interrupted refresh: checkpoint published to `/bak_interrupted`, log rename fails.
        host.fs.fail_nth(Fault::Rename, 1);
        assert!(db.backup_log(Path::new("/bak_interrupted")).is_err());
        host.fs.clear_faults();

        // Equal-length divergent branch must still be refused.
        let err = db.backup_log(Path::new("/div")).unwrap_err();
        assert!(err.text().contains("divergent"), "{err}");
    }
    host.fs.crash();
    assert_eq!(reopen_sim_counter(&host, "/bak1/main.log"), "4200");
    assert_eq!(reopen_sim_counter(&host, "/bak2/main.log"), "4200");
    assert_eq!(reopen_sim_counter(&host, "/bak_interrupted/main.log"), "4200");
    assert_eq!(reopen_sim_counter(&host, "/div/main.log"), "9");

    // Part 2: Real filesystem end-to-end check across restart and 4,105 updates.
    let dir = tempfile::tempdir().unwrap();
    let real_live = dir.path().join("live");
    let real_bak = dir.path().join("bak");
    std::fs::create_dir_all(&real_live).unwrap();
    let real_log = real_live.join("main.log");
    {
        let mut db = real_db();
        db.open_log(&real_log, LogSync::Buffered).unwrap();
        eval(&mut db, &mut s, "counter:0");
        db.backup_log(&real_bak).unwrap();
        for i in 1..=4105 {
            eval(&mut db, &mut s, &format!("counter:{i}"));
        }
    }
    {
        let mut db = real_db();
        db.open_log(&real_log, LogSync::Buffered).unwrap();
        assert_eq!(shown(&mut db, &mut s, "counter"), "4105");
        eval(&mut db, &mut s, r"\l");
        db.backup_log(&real_bak).unwrap();
    }
    assert_eq!(reopen_real_counter(&real_bak.join("main.log")), "4105");
}

// ---- Verification follow-up regressions (five broader gaps) -----------------

#[test]
fn truncated_checkpoint_without_snapshot_is_refused_on_backup_and_startup() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    let bak = dir.path().join("bak");
    std::fs::create_dir_all(&live).unwrap();
    let live_log = live.join("main.log");
    let live_ckpt = checkpoint_path(&live_log);
    let mut s = Session::default();

    let mut db = real_db();
    db.open_log(&live_log, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "pre:41");
    db.backup_log(&bak).unwrap();
    let orig_bak_log = std::fs::read(bak.join("main.log")).unwrap();

    eval(&mut db, &mut s, r"\l");
    eval(&mut db, &mut s, "post:29");

    /*
     * Truncate the source checkpoint right after its valid leading marker
     * (dropping the snapshot commit record while leaving header + marker valid).
     */
    let full_ckpt = std::fs::read(&live_ckpt).unwrap();
    let (_, marker_used) = krustdb_engine::codec::decode(&full_ckpt[8..], true).unwrap();
    let marker_only = &full_ckpt[..8 + marker_used];
    assert!(marker_only.len() < full_ckpt.len());
    std::fs::write(&live_ckpt, marker_only).unwrap();

    // Backup refresh must fail before touching the working backup.
    let err = db.backup_log(&bak).unwrap_err();
    assert!(err.text().contains("damaged") || err.text().contains("snapshot"), "{err}");
    assert_eq!(std::fs::read(bak.join("main.log")).unwrap(), orig_bak_log);
    assert!(!checkpoint_path(&bak.join("main.log")).exists());

    // Reopening the live database must also refuse the snapshot-less checkpoint.
    drop(db);
    let mut reopen = real_db();
    let err = reopen.open_log(&live_log, LogSync::Durable).unwrap_err();
    assert!(err.text().contains("snapshot") || err.text().contains("damaged"), "{err}");

    // The previous backup remains completely intact and restores `pre:41`.
    let mut check_bak = real_db();
    check_bak.open_log(&bak.join("main.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut check_bak, &mut s, "pre"), "41");

    // Replacing the snapshot record with a different valid record must also be rejected.
    let mut forged = marker_only.to_vec();
    krustdb_engine::codec::encode(&Value::Vector(Column::Chars(b"pre:999".to_vec().into())), &mut forged).unwrap();
    std::fs::write(&live_ckpt, &forged).unwrap();
    let mut reopen_forged = real_db();
    assert!(reopen_forged.open_log(&live_log, LogSync::Durable).is_err());

    // Restoring the intact checkpoint allows opening and refreshing cleanly.
    std::fs::write(&live_ckpt, &full_ckpt).unwrap();
    let mut restored = real_db();
    restored.open_log(&live_log, LogSync::Durable).unwrap();
    assert_eq!(shown(&mut restored, &mut s, "(pre;post)"), "41 29");
    drop(check_bak);
    restored.backup_log(&bak).unwrap();
    let mut verify_bak = real_db();
    verify_bak.open_log(&bak.join("main.log"), LogSync::Durable).unwrap();
    assert_eq!(shown(&mut verify_bak, &mut s, "(pre;post)"), "41 29");
}

#[test]
fn splayed_updates_preserve_dot_new_sidecars_and_unix_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let mut db = real_db();
    let mut s = Session::default();

    for (name, op) in [
        ("t_upsert", "upsert"),
        ("t_amend", "amend"),
    ] {
        let t = dir.path().join(name);
        let table = qpath::symbol(&t, "/");
        eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));

        // Unrelated hidden `.pricing.new`, unrelated `.append`, restricted file & dir.
        let pricing_new = t.join(".pricing.new");
        let unrelated_append = t.join(".append");
        let secret = t.join("secret.meta");
        let priv_dir = t.join("private");
        let priv_key = priv_dir.join("key.bin");
        std::fs::write(&pricing_new, b"pricing-draft-v1").unwrap();
        std::fs::write(&unrelated_append, b"not a column name\n").unwrap();
        std::fs::write(&secret, b"top-secret").unwrap();
        std::fs::create_dir(&priv_dir).unwrap();
        std::fs::write(&priv_key, b"read-only-key").unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&priv_key, std::fs::Permissions::from_mode(0o400)).unwrap();
            std::fs::set_permissions(&priv_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&t, std::fs::Permissions::from_mode(0o700)).unwrap();
        }

        if op == "upsert" {
            eval(&mut db, &mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)"));
            assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2 3");
        } else {
            eval(&mut db, &mut s, &format!("@[{table};`b;+;100]"));
            assert_eq!(shown(&mut db, &mut s, &format!("exec b from get {table}")), "110 120");
        }

        assert_eq!(std::fs::read(&pricing_new).unwrap(), b"pricing-draft-v1", "{op} deleted .pricing.new");
        assert_eq!(std::fs::read(&unrelated_append).unwrap(), b"not a column name\n", "{op} deleted unrelated .append");
        assert_eq!(std::fs::read(&secret).unwrap(), b"top-secret");
        assert_eq!(std::fs::read(&priv_key).unwrap(), b"read-only-key");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777, 0o600, "{op} changed secret mode");
            assert_eq!(std::fs::metadata(&priv_key).unwrap().permissions().mode() & 0o777, 0o400, "{op} changed key mode");
            assert_eq!(std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777, 0o700, "{op} changed dir mode");
            assert_eq!(std::fs::metadata(&t).unwrap().permissions().mode() & 0o777, 0o700, "{op} changed table dir mode");
        }
    }
}

#[test]
fn recovery_and_publication_prove_ownership_and_refuse_collisions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    std::fs::create_dir_all(&root).unwrap();
    let mut db = real_db();
    let mut s = Session::default();

    let t = root.join("t");
    let table = qpath::symbol(&t, "/");
    eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));

    /*
     * 1. Independently created splayed directory named `.krustdb-table.client.staged`
     *    with a valid `.d` but NO `.krustdb-staged` marker and NO intent.
     */
    let tmp_client = dir.path().join("tmp_client");
    eval(&mut db, &mut s, &format!("{} set ([]x:1 2 3)", qpath::symbol(&tmp_client, "/")));
    let client_staged = root.join(".krustdb-table.client.staged");
    std::fs::rename(&tmp_client, &client_staged).unwrap();
    assert!(client_staged.join(".d").exists());

    // 2. Unmarked `.krustdb-table.t.old` directory and non-matching `.krustdb-table.t.lock`.
    let bogus_old = root.join(".krustdb-table.t.old");
    std::fs::create_dir(&bogus_old).unwrap();
    std::fs::write(bogus_old.join("keep.txt"), b"do-not-delete-old").unwrap();

    let bogus_lock = root.join(".krustdb-table.t.lock");
    std::fs::write(&bogus_lock, b"unrelated-lock-bytes").unwrap();

    // Opening the database root must preserve ALL three unrelated artifacts.
    db.open_database(&root).unwrap();
    assert!(client_staged.join(".d").exists(), "open_database deleted unowned .staged with valid .d");
    assert_eq!(std::fs::read(bogus_old.join("keep.txt")).unwrap(), b"do-not-delete-old");
    assert_eq!(std::fs::read(&bogus_lock).unwrap(), b"unrelated-lock-bytes");

    // Upsert on `t` must refuse on non-matching lock collision and leave lock & table intact.
    assert!(db.evaluate(&mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)")).is_err());
    assert_eq!(std::fs::read(&bogus_lock).unwrap(), b"unrelated-lock-bytes");
    assert_eq!(std::fs::read(bogus_old.join("keep.txt")).unwrap(), b"do-not-delete-old");
    assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2");

    // Even an empty 0-byte unrelated `.lock` file must be preserved and refused.
    std::fs::write(&bogus_lock, b"").unwrap();
    assert!(db.evaluate(&mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)")).is_err());
    assert!(bogus_lock.exists() && std::fs::read(&bogus_lock).unwrap().is_empty());

    // Remove the colliding lock; upsert must STILL refuse on unowned `.old` collision!
    std::fs::remove_file(&bogus_lock).unwrap();
    assert!(db.evaluate(&mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)")).is_err());
    assert_eq!(std::fs::read(bogus_old.join("keep.txt")).unwrap(), b"do-not-delete-old");
    assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2");

    // Writing a table named `client` must refuse on unowned `.staged` collision!
    let client = root.join("client");
    assert!(db.evaluate(&mut s, &format!("{} set ([]x:enlist 9)", qpath::symbol(&client, "/"))).is_err());
    assert!(client_staged.join(".d").exists());

    /*
     * 3. Unrelated text file at `.main.log.backups` must survive open_log and checkpoint,
     *    and backup_log must refuse on collision without modifying the unrelated file or dest.
     */
    let log_dir = dir.path().join("logdb");
    let bak_dir = dir.path().join("logbak");
    std::fs::create_dir_all(&log_dir).unwrap();
    let log_path = log_dir.join("main.log");
    let unrelated_ledger = log_dir.join(".main.log.backups");
    std::fs::write(&unrelated_ledger, b"my human backup notes\n").unwrap();

    let mut ldb = real_db();
    ldb.open_log(&log_path, LogSync::Durable).unwrap();
    assert_eq!(std::fs::read(&unrelated_ledger).unwrap(), b"my human backup notes\n");
    eval(&mut ldb, &mut s, "counter:7");
    assert!(ldb.backup_log(&bak_dir).is_err());
    assert!(!bak_dir.exists(), "refused backup on ledger collision should not create dest");
    assert_eq!(std::fs::read(&unrelated_ledger).unwrap(), b"my human backup notes\n");
    eval(&mut ldb, &mut s, r"\l");
    assert_eq!(std::fs::read(&unrelated_ledger).unwrap(), b"my human backup notes\n");
}

#[cfg(unix)]
#[test]
fn reentrant_amendment_across_case_alias_completes_promptly() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let lower = dir.path().join("t");
    let upper = dir.path().join("T");

    {
        let mut db = real_db();
        let mut s = Session::default();
        eval(&mut db, &mut s, &format!("{} set ([]a:1 2; b:10 20)", qpath::symbol(&lower, "/")));
    }
    // Check whether this filesystem maps `t` and `T` to the same inode (e.g. macOS APFS).
    let same_inode_case = std::fs::metadata(&lower).ok().zip(std::fs::metadata(&upper).ok()).is_some_and(|(a, b)| {
        a.dev() == b.dev() && a.ino() == b.ino()
    });
    let second_path = if same_inode_case {
        upper
    } else {
        // On a case-sensitive volume, exercise the same-inode re-entry through a symlinked parent.
        let alias = dir.path().join("ALIAS");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        alias.join("t")
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let lower_s = qpath::symbol(&lower, "/");
    let second_s = qpath::symbol(&second_path, "/");
    let worker = thread::spawn(move || {
        let mut db = real_db();
        let mut s = Session::default();
        eval(&mut db, &mut s, &format!("@[{lower_s};`a;{{[x] @[{second_s};`b;+;10]; x+1}}]"));
        let res = (
            shown(&mut db, &mut s, &format!("exec a from get {lower_s}")),
            shown(&mut db, &mut s, &format!("exec b from get {lower_s}")),
        );
        let _ = tx.send(res);
    });

    let (a, b) = rx
        .recv_timeout(std::time::Duration::from_secs(3))
        .expect("re-entrant same-inode amendment across case alias deadlocked");
    worker.join().unwrap();
    assert_eq!((a.as_str(), b.as_str()), ("2 3", "20 30"));
}

#[test]
fn vector_valued_partition_predicate_runs_once_while_scalar_pruning_still_prunes() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = sim_db(&host);
    let mut s = Session::default();

    eval(&mut db, &mut s, ".Q.dpft[`:/hdb;2026.12.01;`s;`trade set ([]s:`a`b; px:10 20)]");
    eval(&mut db, &mut s, ".Q.dpft[`:/hdb;2026.12.02;`s;`trade set ([]s:`c`d; px:30 40)]");
    eval(&mut db, &mut s, r"\l /hdb");

    /*
     * 1. Single-partition select with a vector-valued user predicate on `date`
     *    must run the predicate ONCE (counter = 1, not 2) and prune the other partition.
     */
    let _ = host.fs.take_opened();
    eval(&mut db, &mut s, "hits:0; f:{[d] hits+:1; (count d)#1b}");
    let res = shown(&mut db, &mut s, "exec px from trade where date=2026.12.01, f[date]");
    assert_eq!(res, "10 20");
    assert_eq!(shown(&mut db, &mut s, "hits"), "1");
    let opened = host.fs.take_opened();
    assert!(!opened.iter().any(|p| p.to_string_lossy().contains("2026.12.02")), "day 2 should be pruned: {opened:?}");

    /*
     * 2. Single-date HDB with ONLY a vector-valued user predicate on `date`
     *    must also run the predicate ONCE (exact review reproduction).
     */
    eval(&mut db, &mut s, ".Q.dpft[`:/one;2026.12.01;`s;`single set ([]s:`a`b; px:10 20)]");
    eval(&mut db, &mut s, r"\l /one");
    eval(&mut db, &mut s, "hits:0; g:{[d] hits+:1; 11b}");
    assert_eq!(shown(&mut db, &mut s, "exec px from single where g[date]"), "10 20");
    assert_eq!(shown(&mut db, &mut s, "hits"), "1", "vector-valued predicate on partition column ran twice");

    // 3. Length-observing user predicate on `date` must see the full vector, not a scalar.
    eval(&mut db, &mut s, "hits:0");
    assert_eq!(shown(&mut db, &mut s, "exec px from single where {hits+:1; (count x)=2}[date]"), "10 20");
    assert_eq!(shown(&mut db, &mut s, "hits"), "1");

    // 4. Pure scalar pruning (`within`, `in`, `=`) still prunes before opening any files.
    eval(&mut db, &mut s, r"\l /hdb");
    let _ = host.fs.take_opened();
    assert_eq!(shown(&mut db, &mut s, "exec px from trade where date within 2026.12.02 2026.12.02"), "30 40");
    let opened = host.fs.take_opened();
    assert_eq!(opened, vec![std::path::PathBuf::from("/hdb/2026.12.02/trade/px")]);

    let _ = host.fs.take_opened();
    assert_eq!(shown(&mut db, &mut s, "exec px from trade where date in enlist 2026.12.02"), "30 40");
    let opened = host.fs.take_opened();
    assert_eq!(opened, vec![std::path::PathBuf::from("/hdb/2026.12.02/trade/px")]);
}

// ---- Final filesystem ownership & preservation regressions ------------------

#[test]
fn ambiguous_empty_staging_markers_are_preserved_while_interrupted_staging_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("db");
    std::fs::create_dir_all(&root).unwrap();
    let mut db = real_db();
    let mut s = Session::default();

    let live = root.join("live");
    eval(&mut db, &mut s, &format!("{} set ([]a:1 2; b:10 20)", qpath::symbol(&live, "/")));

    // 1. Exact review repro: staging-shaped dir with application notes and an empty `.krustdb-staged`.
    let notes_staged = root.join(".krustdb-table.notes.staged");
    std::fs::create_dir(&notes_staged).unwrap();
    std::fs::write(notes_staged.join("app_notes.txt"), b"keep-my-notes").unwrap();
    std::fs::write(notes_staged.join(".krustdb-staged"), b"").unwrap();

    // 2. Ambiguous truncated/empty `.staging` records alongside staged-shaped dirs.
    let partial_staged = root.join(".krustdb-table.partial.staged");
    std::fs::create_dir(&partial_staged).unwrap();
    std::fs::write(partial_staged.join("data.txt"), b"keep-partial").unwrap();
    let partial_marker = root.join(".krustdb-table.partial.staging");
    std::fs::write(&partial_marker, b"krustdb-splayed-").unwrap();

    let empty_staged = root.join(".krustdb-table.empty.staged");
    std::fs::create_dir(&empty_staged).unwrap();
    std::fs::write(empty_staged.join("data.txt"), b"keep-empty").unwrap();
    let empty_marker = root.join(".krustdb-table.empty.staging");
    std::fs::write(&empty_marker, b"").unwrap();

    // 3. Genuine abandoned KrustDB staging dir backed by a COMPLETE `.staging` record.
    let genuine_staged = root.join(".krustdb-table.genuine.staged");
    std::fs::create_dir(&genuine_staged).unwrap();
    std::fs::write(genuine_staged.join("a"), b"partial-column").unwrap();
    let genuine_marker = root.join(".krustdb-table.genuine.staging");
    std::fs::write(
        &genuine_marker,
        b"krustdb-splayed-staging-v1\ngenuine\n.krustdb-table.genuine.staged\n",
    )
    .unwrap();

    db.open_database(&root).unwrap();

    // Ambiguous artifacts must survive database open untouched.
    assert_eq!(std::fs::read(notes_staged.join("app_notes.txt")).unwrap(), b"keep-my-notes");
    assert!(notes_staged.join(".krustdb-staged").exists());
    assert_eq!(std::fs::read(partial_staged.join("data.txt")).unwrap(), b"keep-partial");
    assert_eq!(std::fs::read(&partial_marker).unwrap(), b"krustdb-splayed-");
    assert_eq!(std::fs::read(empty_staged.join("data.txt")).unwrap(), b"keep-empty");
    assert_eq!(std::fs::read(&empty_marker).unwrap(), b"");

    // Genuine complete `.staging` artifact WAS cleaned up.
    assert!(!genuine_staged.exists());
    assert!(!genuine_marker.exists());

    // Publication onto any colliding name must refuse without deleting ambiguous files.
    for name in ["notes", "partial", "empty"] {
        let target = root.join(name);
        assert!(db.evaluate(&mut s, &format!("{} set ([]a:enlist 1)", qpath::symbol(&target, "/"))).is_err());
    }
    assert_eq!(std::fs::read(notes_staged.join("app_notes.txt")).unwrap(), b"keep-my-notes");
    assert_eq!(std::fs::read(partial_staged.join("data.txt")).unwrap(), b"keep-partial");
    assert_eq!(std::fs::read(empty_staged.join("data.txt")).unwrap(), b"keep-empty");

    /*
     * 4. Exercise interrupted marker write (`Fault::Write { accept: 3 }`, `SyncFile`, `SyncDir`)
     *    on simulated disk: marker write fails cleanly before `.staged` is created, leaving no
     *    leftovers and preserving the existing table across crash and reopen.
     */
    for (fault, nth) in [
        (Fault::Write { accept: 3 }, 1),
        (Fault::SyncFile, 1),
        (Fault::SyncDir, 0),
    ] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        host.fs.create_dir(Path::new("/db"));
        {
            let mut sdb = sim_db(&host);
            eval(&mut sdb, &mut s, "`:db/t/ set ([]a:1 2; b:10 20)");
            host.fs.fail_nth(fault, nth);
            assert!(sdb.evaluate(&mut s, "`:db/t/ upsert ([]a:enlist 3; b:enlist 30)").is_err());
            host.fs.clear_faults();
        }
        host.fs.crash();
        let mut reopened = sim_db(&host);
        reopened.open_database(Path::new("/db")).unwrap();
        assert_eq!(shown(&mut reopened, &mut s, "exec a from t"), "1 2");
        assert_eq!(host.fs.clone().list(Path::new("/db")).unwrap(), vec!["t".to_owned()]);
    }
}

#[cfg(unix)]
#[test]
fn splayed_updates_preserve_manifest_mode_krustdb_staged_sidecar_and_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let shared = dir.path().join("shared");
    let external = dir.path().join("external_dir");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&external).unwrap();
    let shared_meta = shared.join("meta.txt");
    std::fs::write(&shared_meta, b"v1").unwrap();
    std::fs::write(external.join("precious.txt"), b"external-keep").unwrap();

    let mut db = real_db();
    let mut s = Session::default();

    for (name, op) in [("t_upsert", "upsert"), ("t_amend", "amend")] {
        std::fs::write(&shared_meta, b"v1").unwrap();
        let t = dir.path().join(name);
        let table = qpath::symbol(&t, "/");
        eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));

        // Restrict `.d` manifest, column `a`, and application sidecars to `0600`.
        std::fs::set_permissions(t.join(".d"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(t.join("a"), std::fs::Permissions::from_mode(0o600)).unwrap();
        let app_staged = t.join(".krustdb-staged");
        std::fs::write(&app_staged, b"application-staged-data").unwrap();
        std::fs::set_permissions(&app_staged, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Relative file symlink, nested relative symlink, relative directory symlink, dangling symlink.
        let meta_link = t.join("meta");
        symlink(Path::new("../shared/meta.txt"), &meta_link).unwrap();
        let sub = t.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let nested_link = sub.join("nested_meta");
        symlink(Path::new("../../shared/meta.txt"), &nested_link).unwrap();
        let dir_link = t.join("ext_dir");
        symlink(Path::new("../external_dir"), &dir_link).unwrap();
        let dangling_link = t.join("dangling");
        symlink(Path::new("../does_not_exist_yet"), &dangling_link).unwrap();

        if op == "upsert" {
            eval(&mut db, &mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)"));
            assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2 3");
        } else {
            eval(&mut db, &mut s, &format!("@[{table};`b;+;100]"));
            assert_eq!(shown(&mut db, &mut s, &format!("exec b from get {table}")), "110 120");
        }

        // `.d` manifest and column `a` preserved their `0600` permissions.
        assert_eq!(std::fs::metadata(t.join(".d")).unwrap().permissions().mode() & 0o777, 0o600, "{op}: .d mode changed");
        assert_eq!(std::fs::metadata(t.join("a")).unwrap().permissions().mode() & 0o777, 0o600, "{op}: column a mode changed");

        // Application sidecar named `.krustdb-staged` survived with exact bytes and mode `0600`.
        assert_eq!(std::fs::read(&app_staged).unwrap(), b"application-staged-data", "{op}: dropped .krustdb-staged");
        assert_eq!(std::fs::metadata(&app_staged).unwrap().permissions().mode() & 0o777, 0o600, "{op}: .krustdb-staged mode changed");

        // All symlinks remained symlinks with their exact original relative targets.
        assert!(std::fs::symlink_metadata(&meta_link).unwrap().file_type().is_symlink(), "{op}: flattened meta symlink");
        assert_eq!(std::fs::read_link(&meta_link).unwrap(), Path::new("../shared/meta.txt"));
        assert!(std::fs::symlink_metadata(&nested_link).unwrap().file_type().is_symlink(), "{op}: flattened nested symlink");
        assert_eq!(std::fs::read_link(&nested_link).unwrap(), Path::new("../../shared/meta.txt"));
        assert!(std::fs::symlink_metadata(&dir_link).unwrap().file_type().is_symlink(), "{op}: flattened dir symlink");
        assert_eq!(std::fs::read_link(&dir_link).unwrap(), Path::new("../external_dir"));
        assert!(std::fs::symlink_metadata(&dangling_link).unwrap().file_type().is_symlink(), "{op}: dropped dangling symlink");
        assert_eq!(std::fs::read_link(&dangling_link).unwrap(), Path::new("../does_not_exist_yet"));

        // Updating the symlink target to `v2` is immediately visible through the preserved links.
        std::fs::write(&shared_meta, b"v2").unwrap();
        assert_eq!(std::fs::read(&meta_link).unwrap(), b"v2", "{op}: symlink no longer tracks target");
        assert_eq!(std::fs::read(&nested_link).unwrap(), b"v2", "{op}: nested symlink no longer tracks target");
        // Directory symlink target outside the table was never touched by old-generation cleanup.
        assert_eq!(std::fs::read(external.join("precious.txt")).unwrap(), b"external-keep");
    }

    // Unsupported special entry (FIFO) inside the table directory must refuse before publishing.
    let t_fifo = dir.path().join("t_fifo");
    let table = qpath::symbol(&t_fifo, "/");
    eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));
    let fifo = t_fifo.join("pipe");
    let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
    assert!(status.success(), "mkfifo failed");
    assert!(db.evaluate(&mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)")).is_err());
    assert_eq!(shown(&mut db, &mut s, &format!("exec a from get {table}")), "1 2");
    assert!(std::fs::symlink_metadata(&fifo).is_ok(), "refused upsert removed FIFO");
}

#[test]
fn p1_byte_valued_table_column_names_round_trip_and_stay_distinct() {
    let mut db = Database::new();
    let mut s = db.console_session();

    eval(&mut db, &mut s, "s80:`$\"c\"$enlist 0x80");
    eval(&mut db, &mut s, "sff:`$\"c\"$enlist 0xff");
    eval(&mut db, &mut s, "t1:flip (enlist s80)!enlist 10 20");
    eval(&mut db, &mut s, "t2:flip (s80,sff)!(10 20;30 40)");

    // `cols` preserves exact raw bytes (never U+FFFD `ef bf bd`).
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string first cols t1"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols t2) 0"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols t2) 1"), ",0xff");

    // Indexing, row dicts, enlist, meta, xkey/keys, xcols, xasc, amend, -8!/-9!, and CSV header preserve bytes.
    assert_eq!(shown(&mut db, &mut s, "t2 s80"), "10 20");
    assert_eq!(shown(&mut db, &mut s, "t2 sff"), "30 40");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (key t2 0) 0"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (key t2 0) 1"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols enlist (s80,sff)!1 2) 0"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols enlist (s80,sff)!1 2) 1"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols -9!-8!t2) 0"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (cols -9!-8!t2) 1"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (exec c from key meta t2) 0"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string (exec c from key meta t2) 1"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string first keys s80 xkey t2"), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string first cols sff xcols t2"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "(sff xdesc t2) s80"), "20 10");
    assert_eq!(shown(&mut db, &mut s, "(@[t2;s80;+;1]) s80"), "11 21");
    assert_eq!(shown(&mut db, &mut s, "(@[t2;s80;+;1]) sff"), "30 40");
    assert_eq!(shown(&mut db, &mut s, "\"x\"$first \",\" 0: t2"), "0x802cff");

    // Functional select projects byte-valued column names without loss.
    assert_eq!(shown(&mut db, &mut s, "\"x\"$string first cols ?[t2;();0b;(enlist sff)!enlist sff]"), ",0xff");
    assert_eq!(shown(&mut db, &mut s, "(?[t2;();0b;(enlist sff)!enlist sff]) sff"), "30 40");
}

#[cfg(unix)]
#[test]
fn splayed_upsert_and_amend_handle_nonempty_readonly_metadata_subdirectory() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let t = dir.path().join("t");
    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut s = db.console_session();
    let table = qpath::symbol(&t, "/");
    eval(&mut db, &mut s, &format!("{table} set ([]a:1 2; b:10 20)"));

    /*
     * Nonempty read-only metadata subdirectory (`0555`), nested read-only subdir (`0555`),
     * and read-only file (`0444`).
     */
    let meta = t.join("meta");
    let nested = meta.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    let note = meta.join("note.txt");
    let deep = nested.join("deep.txt");
    std::fs::write(&note, b"keep-note").unwrap();
    std::fs::write(&deep, b"keep-deep").unwrap();
    std::fs::set_permissions(&note, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(&deep, std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o555)).unwrap();

    // First append must succeed cleanly without leaving `.old`, `.staging`, or `.intent`.
    eval(&mut db, &mut s, &format!("{table} upsert ([]a:enlist 3; b:enlist 30)"));

    let parent_entries: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !parent_entries.iter().any(|n| n.ends_with(".old") || n.ends_with(".staging") || n.ends_with(".intent") || n.ends_with(".staged")),
        "leftover publication artifacts after upsert: {parent_entries:?}",
    );

    // Metadata modes and contents are preserved on the published table.
    assert_eq!(std::fs::metadata(&meta).unwrap().permissions().mode() & 0o777, 0o555);
    assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o555);
    assert_eq!(std::fs::metadata(&note).unwrap().permissions().mode() & 0o777, 0o444);
    assert_eq!(std::fs::read(&note).unwrap(), b"keep-note");
    assert_eq!(std::fs::read(&deep).unwrap(), b"keep-deep");

    // A separate process observes the exact published column.
    let bin = env!("CARGO_BIN_EXE_krustdb");
    let out = Command::new(bin)
        .args(["-e", &format!("get {}", qpath::symbol(&t, "/a"))])
        .output()
        .unwrap();
    assert!(out.status.success(), "reader process failed: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1 2 3");

    // Reopen in a fresh Database instance and perform a second append and column amendment.
    let mut reopened = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut rs = reopened.console_session();
    assert_eq!(shown(&mut reopened, &mut rs, &format!("exec a from get {table}")), "1 2 3");
    eval(&mut reopened, &mut rs, &format!("{table} upsert ([]a:enlist 4; b:enlist 40)"));
    eval(&mut reopened, &mut rs, &format!("@[{table};`a;+;100]"));

    // Final reopen after restart sees all four updated rows and preserved `0555` metadata.
    let mut after_restart = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut as_s = after_restart.console_session();
    assert_eq!(shown(&mut after_restart, &mut as_s, &format!("exec a from get {table}")), "101 102 103 104");
    assert_eq!(shown(&mut after_restart, &mut as_s, &format!("exec b from get {table}")), "10 20 30 40");
    assert_eq!(std::fs::metadata(&meta).unwrap().permissions().mode() & 0o777, 0o555);
    assert_eq!(std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777, 0o555);

    // Restore writable modes so `TempDir::drop` can remove the test fixture.
    let _ = std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o755));
    let _ = std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o755));
}

#[test]
fn splayed_upsert_refuses_before_publish_when_existing_dir_cannot_be_removed() {
    use krustdb_engine::fs::{EntryStatus, Fd, FileSystem, Metadata, OpenMode};
    use std::ffi::OsString;
    use std::io;

    struct UnremovableSubdirFs {
        inner: SimFs,
        blocked: String,
    }

    impl FileSystem for UnremovableSubdirFs {
        fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> { self.inner.open(path, mode) }
        fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(fd, offset, buf) }
        fn write(&mut self, fd: Fd, data: &[u8]) -> io::Result<usize> { self.inner.write(fd, data) }
        fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> { self.inner.truncate(fd, len) }
        fn sync_file(&mut self, fd: Fd) -> io::Result<()> { self.inner.sync_file(fd) }
        fn close(&mut self, fd: Fd) -> io::Result<()> { self.inner.close(fd) }
        fn stat(&mut self, path: &Path) -> io::Result<Metadata> { self.inner.stat(path) }
        fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> { self.inner.list(dir) }
        fn list_os(&mut self, dir: &Path) -> io::Result<Vec<OsString>> { self.inner.list_os(dir) }
        fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> { self.inner.rename(from, to) }
        fn remove(&mut self, path: &Path) -> io::Result<()> { self.inner.remove(path) }
        fn create_dir(&mut self, path: &Path) -> io::Result<()> { FileSystem::create_dir(&mut self.inner, path) }
        fn remove_dir(&mut self, path: &Path) -> io::Result<()> { self.inner.remove_dir(path) }
        fn sync_dir(&mut self, path: &Path) -> io::Result<()> { self.inner.sync_dir(path) }
        fn lock(&mut self, fd: Fd) -> io::Result<()> { self.inner.lock(fd) }
        fn try_lock(&mut self, fd: Fd) -> io::Result<()> { self.inner.try_lock(fd) }
        fn entry_status(&mut self, path: &Path) -> io::Result<EntryStatus> { self.inner.entry_status(path) }
        fn create_symlink(&mut self, target: &Path, link: &Path) -> io::Result<()> { self.inner.create_symlink(target, link) }
        fn permissions(&mut self, path: &Path) -> io::Result<Option<u32>> { self.inner.permissions(path) }
        fn set_permissions(&mut self, path: &Path, mode: u32) -> io::Result<()> { self.inner.set_permissions(path, mode) }
        fn can_remove_dir_contents(&mut self, path: &Path) -> io::Result<bool> {
            Ok(path.file_name().and_then(|n| n.to_str()) != Some(self.blocked.as_str()))
        }
    }

    let mut db = Database::with_host(Box::new(TestHost::new(FilePolicy::AllOrigins)));
    db.mount("mem://", Box::new(UnremovableSubdirFs { inner: SimFs::new(), blocked: "meta".into() })).unwrap();
    let mut s = db.console_session();
    eval(&mut db, &mut s, "`:mem://dir/t/ set ([]a:1 2; b:10 20)");
    eval(&mut db, &mut s, "`:mem://dir/t/meta/note set 99");

    // Upsert must fail BEFORE publishing, leaving old rows and metadata intact.
    assert!(db.evaluate(&mut s, "`:mem://dir/t/ upsert ([]a:enlist 3; b:enlist 30)").is_err());
    assert_eq!(shown(&mut db, &mut s, "exec a from get `:mem://dir/t/"), "1 2");
    assert_eq!(shown(&mut db, &mut s, "get `:mem://dir/t/meta/note"), "99");
}

#[test]
fn damaged_acknowledged_log_cannot_replace_a_healthy_backup() {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live");
    std::fs::create_dir(&live).unwrap();
    let path = live.join("main.log");
    let backup = dir.path().join("backup");
    let fresh = dir.path().join("fresh");
    let mut db = real_db();
    let mut s = Session::default();
    db.open_log(&path,LogSync::Durable).unwrap();
    eval(&mut db,&mut s,"counter:11");
    db.backup_log(&backup).unwrap();
    let saved = std::fs::read(backup.join("main.log")).unwrap();
    eval(&mut db,&mut s,"counter:29");
    let valid = std::fs::read(&path).unwrap();
    let mut wrong_header=valid.clone();
    wrong_header[0]=0;
    for damaged in [&saved[..], &valid[..3], &valid[..valid.len()-1], &wrong_header] {
        std::fs::write(&path,damaged).unwrap();
        assert!(db.backup_log(&fresh).is_err());
        assert!(!fresh.exists());
        assert!(db.backup_log(&backup).is_err());
        assert_eq!(std::fs::read(backup.join("main.log")).unwrap(),saved);
    }
    std::fs::write(&path,valid).unwrap();
    db.backup_log(&backup).unwrap();
    assert_eq!(reopen_real_counter(&backup.join("main.log")), "29");
}

#[test]
fn checkpoint_refuses_shortened_history_without_rotating_or_overwriting_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.log");
    let mut db = real_db();
    let mut s = Session::default();
    db.open_log(&path, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:1");
    eval(&mut db, &mut s, r"\l");
    let checkpoint = std::fs::read(checkpoint_path(&path)).unwrap();
    eval(&mut db, &mut s, "counter:2");
    let valid = std::fs::read(&path).unwrap();
    let truncated = &valid[..valid.len()-1];
    std::fs::write(&path, truncated).unwrap();
    assert!(db.evaluate(&mut s, r"\l").is_err());
    assert_eq!(std::fs::read(&path).unwrap(), truncated);
    assert_eq!(std::fs::read(checkpoint_path(&path)).unwrap(), checkpoint);
    std::fs::write(&path, valid).unwrap();
    eval(&mut db, &mut s, r"\l");
    drop(db);
    assert_eq!(reopen_real_counter(&path), "2");
}

#[test]
fn compound_foreign_key_ordinals_survive_checkpoint_backup_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.log");
    let backup = dir.path().join("backup");
    let mut db = real_db();
    db.open_log(&path, LogSync::Durable).unwrap();
    let mut s = Session::default();
    for q in ["s:([k:`a`a`b;n:1 2 2]v:10 20 30)", "fk:`s$(`a;2)",
              "t:([]f:`s$([]k:`b`a;n:2 1))", "d:`x`x`y", "v:`d!1 0 2", "\\l"] {
        db.evaluate(&mut s, q).unwrap_or_else(|e| panic!("{q}: {e}"));
    }
    db.backup_log(&backup).unwrap();
    drop(db);
    for file in [path, backup.join("db.log")] {
        let mut db = real_db();
        db.open_log(&file, LogSync::Durable).unwrap();
        assert_eq!(shown(&mut db, &mut s, "exec f.v from t"), "30 10");
        assert_eq!(shown(&mut db, &mut s, "fk.v"), "20");
        assert_eq!(shown(&mut db, &mut s, "`long$v"), "1 0 2");
    }
}

#[test]
fn nested_table_columns_keep_schema_through_queries_wire_files_and_backup() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = sim_db(&host);
    let mut session = Session::default();
    db.open_log(Path::new("/nested.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut session, "child:([]a:2 1;b:3 4);t:([]id:0 1;v:child)");
    for expr in [
        "child~t`v", "t~-9!-8!t", "t~flip flip t",
        "(0#child)~(select v from t where id<0)`v",
        "(1#child)~(select v from t where id=0)`v",
        "(reverse child)~(`v xasc t)`v",
        "(child,child)~(t,t)`v",
        "{t~get x}[`:nested_object set t]",
        ".Q.s[([]a:enlist `a`b!1 2)]~\"a       \\n--------\\n`a`b!1 2\\n\"",
    ] {
        assert_eq!(eval(&mut db, &mut session, expr), Value::Bool(true), "{expr}");
    }
    eval(&mut db, &mut session, "`:nested_splay/ set t");
    assert_eq!(eval(&mut db, &mut session, "child~exec v from `:nested_splay/"), Value::Bool(true));
    assert!(db.evaluate(&mut session, "t,: ([]id:enlist 2;v:([]a:enlist 3;c:enlist 5))").is_err());
    assert_eq!(eval(&mut db, &mut session, "t`v"), eval(&mut db, &mut session, "child"));
    eval(&mut db, &mut session, "\\l");
    db.backup_log(Path::new("/copy")).unwrap();
    let mut restored = sim_db(&host);
    restored.open_log(Path::new("/copy/nested.log"), LogSync::Durable).unwrap();
    assert_eq!(eval(&mut restored, &mut Session::default(), "child~t`v"), Value::Bool(true));
}
