//! Host services, database state (views, roots, generations) and session
//! settings (q/k mode, display) through the public library and the CLI.
use krustdb_engine::{
    Column, Database, DisplayOptions, ErrorKind, FilePolicy, Mode, RequestContext, Session, TestHost, Value,
    fs::{Fault, FileSystem, SimFs, publish},
    render,
    storage::{load_value_in, save_value_in},
};
use std::{io::Write, path::Path, process::{Command, Stdio}, sync::Arc, time::Duration};

fn database(host: &TestHost) -> (Database, Session) {
    let db = Database::with_host(Box::new(host.clone()));
    let session = db.console_session();
    (db, session)
}

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> ErrorKind {
    db.evaluate(session, source).expect_err(source).kind()
}

fn longs(values: &[i64]) -> Value {
    Value::Vector(Column::Longs(values.to_vec().into()))
}

fn symbols(names: &[&str]) -> Value {
    Value::Vector(Column::Symbols(names.iter().map(|&n| n.into()).collect()))
}

fn remote() -> RequestContext {
    RequestContext::remote(5, "client".into(), None)
}

// ---- Host services: files -------------------------------------------------

#[test]
fn file_verbs_use_the_hosts_filesystem() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    assert_eq!(eval(&mut db, &mut s, "`:prices set 4 5"), Value::Symbol(":prices".into()));
    let expected = [&[0xfe, 0x20, 7, 0][..], &[0; 12], &4i64.to_le_bytes(), &5i64.to_le_bytes()].concat();
    assert_eq!(host.fs.contents(Path::new("/prices")), Some(expected));
    assert_eq!(eval(&mut db, &mut s, "get `:prices"), longs(&[4, 5]));
    assert!(!Path::new("prices").exists(), "nothing reached the real working directory");
}

#[test]
fn nested_writes_stop_at_each_missing_directory_barrier() {
    for (write, target) in [
        ("`:one/two/item set 42", "item"),
        ("`:one/two/item 0: enlist \"ab\"", "item"),
        ("`:one/two/item 1: 0x0102", "item"),
        ("-19!(`:source;`:one/two/item;17;2;6)", "item"),
        ("`:one/two/t/ set ([]x:1 2)", "t/.d"),
        (".Q.en[`:one/two;([]s:`a`b)]", "sym"),
    ] {
        for skip in [0, 1] {
            let host = TestHost::default();
            let (mut db, mut s) = database(&host);
            eval(&mut db, &mut s, "`:source set 42");
            let path = Path::new("one/two").join(target);
            host.fs.fail_nth(Fault::SyncDir, skip);
            let failure = db.evaluate(&mut s, write).expect_err(write);
            assert!(
                failure.text().contains("directory sync"),
                "{write}: {failure}"
            );
            assert!(host.fs.contents(&path).is_none(), "{skip} {write}");
            if skip == 0 {
                assert!(
                    host.fs.clone().stat(Path::new("one/two")).is_err(),
                    "{write}"
                );
            }
            eval(&mut db, &mut s, write);
            drop(db);
            host.fs.crash();
            assert!(host.fs.contents(&path).is_some(), "{skip} {write}");
        }
    }
}

#[test]
fn directory_barriers_stay_on_the_mounted_backend() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    let mut remote = SimFs::new();
    db.mount("mem://", Box::new(remote.clone())).unwrap();
    host.fs.fail_next(Fault::SyncDir);
    remote.fail_next(Fault::SyncDir);
    let write = "`:mem://bucket/item 1: 0x0102";
    assert_eq!(error(&mut db, &mut s, write), ErrorKind::Os);
    assert!(remote.stat(Path::new("mem://bucket")).is_err());
    eval(&mut db, &mut s, write);
    assert!(host.fs.clone().sync_dir(Path::new("/")).is_err());
    assert!(host.fs.clone().stat(Path::new("mem:")).is_err());
    remote.crash();
    assert_eq!(
        remote.contents(Path::new("mem://bucket/item")),
        Some(vec![1, 2])
    );
}

#[test]
fn nested_writes_sync_the_containing_directory_even_on_a_transient_error() {
    use krustdb_engine::fs::OpenMode;

    for transient in [false, true] {
        let host = TestHost::default();
        let (mut db, mut s) = database(&host);
        let mut disk = host.fs.clone();
        host.fs.create_dir(Path::new("one"));
        /*
         * SimFs makes directories permanent. Leave a file name pending to
         * observe whether the write really synced the entries of `one`.
         */
        let marker = Path::new("one/marker");
        let fd = disk.open(marker, OpenMode::CreateNew).unwrap();
        disk.sync_file(fd).unwrap();
        disk.close(fd).unwrap();
        let write = "`:one/two/item 1: 0x0102";
        if transient {
            host.fs.fail_next(Fault::SyncDir);
            assert_eq!(error(&mut db, &mut s, write), ErrorKind::Os);
        } else {
            eval(&mut db, &mut s, write);
        }
        drop(db);
        disk.crash();
        assert!(disk.contents(marker).is_some());
        assert_eq!(
            disk.contents(Path::new("one/two/item")).is_some(),
            !transient
        );
    }
}

#[test]
fn an_existing_parent_needs_only_the_final_publication_sync() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    host.fs.create_dir(Path::new("one/two"));
    host.fs.fail_nth(Fault::SyncDir, 1);
    eval(&mut db, &mut s, "`:one/two/item 1: 0x0102");
    assert!(host.fs.clone().sync_dir(Path::new("/")).is_err());
}

#[test]
fn a_crash_before_the_directory_sync_can_lose_the_new_name() {
    let mut disk = SimFs::new();
    let path = Path::new("/db/limit");
    disk.create_dir(Path::new("/db"));
    disk.fail_next(Fault::SyncDir);
    let error = save_value_in(&mut disk, path, &Value::Long(9)).unwrap_err();
    assert!(error.to_string().contains("directory sync failed"), "{error}");
    // Before the crash the new file is visible; afterwards its name is gone.
    assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(9));
    disk.crash();
    assert_eq!(load_value_in(&mut disk, path).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(disk.list(Path::new("/db")).unwrap().is_empty(), "the unsynced temporary name is gone too");

    // With both syncs complete, the new file survives a crash.
    save_value_in(&mut disk, path, &Value::Long(9)).unwrap();
    disk.crash();
    assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(9));

    // A replacement whose directory entry was not synced falls back to the old file.
    disk.fail_next(Fault::SyncDir);
    assert!(save_value_in(&mut disk, path, &Value::Long(10)).is_err());
    disk.crash();
    assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(9));
}

#[test]
fn unsynced_contents_are_lost_and_failed_steps_keep_the_old_file() {
    let mut disk = SimFs::new();
    let path = Path::new("/limit");
    save_value_in(&mut disk, path, &Value::Long(1)).unwrap();
    for fault in [Fault::Write { accept: 4 }, Fault::SyncFile, Fault::Rename] {
        disk.fail_next(fault);
        assert!(save_value_in(&mut disk, path, &Value::Long(2)).is_err(), "{fault:?}");
        assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(1), "{fault:?}");
        assert_eq!(disk.list(Path::new("/")).unwrap(), ["limit"], "{fault:?} left a temporary file");
    }
    // A failed cleanup leaves a hidden temporary file but the committed file is intact.
    disk.fail_next(Fault::Rename);
    disk.fail_next(Fault::Remove);
    assert!(save_value_in(&mut disk, path, &Value::Long(3)).is_err());
    assert_eq!(load_value_in(&mut disk, path).unwrap(), Value::Long(1));
    let names = disk.list(Path::new("/")).unwrap();
    assert_eq!(names.len(), 2);
    assert!(names.iter().any(|n| n.starts_with(".limit.")));

    // Contents written without a file sync do not survive a crash.
    let mut unsynced = SimFs::new();
    let fd = unsynced.open(Path::new("/raw"), krustdb_engine::fs::OpenMode::CreateNew).unwrap();
    unsynced.write(fd, b"data").unwrap();
    unsynced.sync_dir(Path::new("/")).unwrap();
    unsynced.crash();
    assert_eq!(unsynced.contents(Path::new("/raw")), Some(Vec::new()));
    publish(&mut unsynced, Path::new("/raw"), b"data").unwrap();
    unsynced.crash();
    assert_eq!(unsynced.contents(Path::new("/raw")), Some(b"data".to_vec()));
}

#[test]
fn the_file_policy_decides_remote_file_access() {
    for (policy, allowed) in [(FilePolicy::LocalOnly, false), (FilePolicy::AllOrigins, true)] {
        let host = TestHost::new(policy);
        let (mut db, mut s) = database(&host);
        eval(&mut db, &mut s, "`:x set 42");
        let result = db.with_context(remote(), |db| db.evaluate(&mut s, "get `:x"));
        match allowed {
            true => assert_eq!(result, Ok(Value::Long(42))),
            false => assert_eq!(result.unwrap_err().kind(), ErrorKind::Access),
        }
        // Local requests are always allowed.
        assert_eq!(eval(&mut db, &mut s, "get `:x"), Value::Long(42));
    }
}

// ---- Host services: clocks, output, exit, identity ------------------------

#[test]
fn clocks_come_from_the_host() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    assert_eq!(eval(&mut db, &mut s, ".z.p").to_string(), "2026.01.01D00:00:00.000000000");
    host.advance(Duration::from_millis(1500));
    let stamp = eval(&mut db, &mut s, ".z.p");
    assert_eq!(stamp.to_string(), "2026.01.01D00:00:01.500000000");
    host.set_wall_clock(0);
    assert_eq!(eval(&mut db, &mut s, ".z.p").to_string(), "1970.01.01D00:00:00.000000000");

    /*
     * `\t` reads the monotonic clock before and after; each reading here
     * advances it by 5ms. `\t:n` runs the expression n times.
     */
    host.set_tick(Duration::from_millis(5));
    eval(&mut db, &mut s, "n:0");
    assert_eq!(eval(&mut db, &mut s, "\\t n:n+1"), Value::Long(5));
    assert_eq!(eval(&mut db, &mut s, "\\t:3 n:n+1"), Value::Long(5));
    assert_eq!(eval(&mut db, &mut s, "n"), Value::Long(4));
    assert_eq!(error(&mut db, &mut s, "\\t:x n"), ErrorKind::Domain);
}

#[test]
fn output_handles_write_through_the_host() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    // The handle comes back in the type it was given (25-files-io).
    assert_eq!(eval(&mut db, &mut s, "-1 \"hello\""), Value::Long(-1));
    assert_eq!(eval(&mut db, &mut s, "1 \"ab\""), Value::Long(1));
    assert_eq!(eval(&mut db, &mut s, "-2 (\"x\";\"yz\")"), Value::Long(-2));
    assert_eq!(eval(&mut db, &mut s, "2i \"!\""), Value::Int(2));
    assert_eq!(eval(&mut db, &mut s, "1 0b"), Value::Long(1));
    assert_eq!(eval(&mut db, &mut s, "1[0x01ff]"), Value::Long(1));
    assert_eq!(host.stdout(), b"hello\nab\0\x01\xff");
    assert_eq!(host.stderr(), b"x\nyz\n!");
    // `-1 42` is a vector literal, so apply the handle with brackets.
    assert_eq!(eval(&mut db, &mut s, "-1 42"), longs(&[-1, 42]));
    for source in ["-1[42]", "2[1]", "{x 1}\\[(1;2)]", "{x[0]+1}/[{x[0]<3};(0;`a)]"] {
        assert_eq!(error(&mut db, &mut s, source), ErrorKind::Type, "{source}");
    }
    assert_eq!(error(&mut db, &mut s, "-1 `a"), ErrorKind::Type);
    assert_eq!(error(&mut db, &mut s, "1 (\"ab\";\"cd\")"), ErrorKind::Type);
    let unknown = db.evaluate(&mut s, "7 \"x\"").unwrap_err();
    assert_eq!(unknown.kind(), ErrorKind::Domain);
    assert_eq!(unknown.text(), "Cannot write to handle 7. OS reports: Bad file descriptor");
}

#[test]
fn exit_goes_to_the_host_and_is_local_only() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    assert_eq!(db.with_context(remote(), |db| db.evaluate(&mut s, "exit 3")).unwrap_err().kind(), ErrorKind::Access);
    assert_eq!(db.with_context(remote(), |db| db.evaluate(&mut s, "\\\\")).unwrap_err().kind(), ErrorKind::Access);
    assert_eq!(host.exit_code(), None);
    assert_eq!(eval(&mut db, &mut s, "exit 3"), Value::Unit);
    assert_eq!(host.exit_code(), Some(3));

    let other = TestHost::default();
    let (mut db, mut s) = database(&other);
    eval(&mut db, &mut s, "\\\\");
    assert_eq!(other.exit_code(), Some(0));
    assert_eq!(eval(&mut db, &mut s, ".z.u"), Value::Symbol("tester".into()));
}

#[test]
fn the_cli_exits_with_the_requested_code() {
    let direct = Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", "exit 3"]).output().unwrap();
    assert_eq!(direct.status.code(), Some(3));
    let mut piped = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    piped.stdin.take().unwrap().write_all(b"-1 \"before\"\nexit 4\n-1 \"after\"\n").unwrap();
    let output = piped.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(4));
    // As in q, the console also shows the handle that `-1` returns.
    assert_eq!(output.stdout, b"before\n-1\n");
}

// ---- Database: views ------------------------------------------------------

#[test]
fn views_recompute_through_two_dependency_levels() {
    let (mut db, mut s) = database(&TestHost::default());
    eval(&mut db, &mut s, "a:1");
    assert_eq!(eval(&mut db, &mut s, "b::a+1"), Value::Unit);
    eval(&mut db, &mut s, "c::b*10");
    assert_eq!(eval(&mut db, &mut s, "c"), Value::Long(20));
    eval(&mut db, &mut s, "retained:c");
    eval(&mut db, &mut s, "a:2");
    assert_eq!(eval(&mut db, &mut s, "\\B"), symbols(&["b", "c"]));
    assert_eq!(eval(&mut db, &mut s, "c"), Value::Long(30));
    assert_eq!(eval(&mut db, &mut s, "\\B"), symbols(&[]));
    // A value read earlier is not changed by later recomputation.
    assert_eq!(eval(&mut db, &mut s, "retained"), Value::Long(20));
    assert_eq!(eval(&mut db, &mut s, "\\b"), symbols(&["b", "c"]));
    assert!(db.is_view("c") && db.global("c").is_none());

    // Assigning to a view's name replaces the view with a variable.
    eval(&mut db, &mut s, "b:100");
    assert_eq!(eval(&mut db, &mut s, "\\b"), symbols(&["c"]));
    assert_eq!(eval(&mut db, &mut s, "c"), Value::Long(1000));
}

#[test]
fn views_track_tables_and_globals_read_inside_queries() {
    let (mut db, mut s) = database(&TestHost::default());
    eval(&mut db, &mut s, "t:([]sym:`A`B`A;px:10 20 30)");
    eval(&mut db, &mut s, "limit:15");
    eval(&mut db, &mut s, "big::exec sum px from t where px>limit");
    eval(&mut db, &mut s, "n::count t");
    assert_eq!(eval(&mut db, &mut s, "big"), Value::Long(50));
    assert_eq!(eval(&mut db, &mut s, "n"), Value::Long(3));
    // `limit` is only known to be a dependency after the view has run.
    eval(&mut db, &mut s, "limit:25");
    assert_eq!(eval(&mut db, &mut s, "big"), Value::Long(30));
    eval(&mut db, &mut s, "`t insert (`B;40)");
    assert_eq!(eval(&mut db, &mut s, "(big;n)"), longs(&[70, 4]));
}

#[test]
fn a_view_read_inside_its_own_computation_is_null() {
    /*
     * As in q, a cycle is not an error when it is defined: a view that
     * reaches itself while being computed reads `::` there.
     */
    let (mut db, mut s) = database(&TestHost::default());
    eval(&mut db, &mut s, "x::y");
    eval(&mut db, &mut s, "y::x");
    assert_eq!(eval(&mut db, &mut s, "x"), Value::Unit);
    eval(&mut db, &mut s, "z::z+1");
    assert_eq!(error(&mut db, &mut s, "z"), ErrorKind::Type);
    eval(&mut db, &mut s, "p::get `q");
    eval(&mut db, &mut s, "q::p");
    assert_eq!(eval(&mut db, &mut s, "q"), Value::Unit);
    assert_eq!(error(&mut db, &mut s, "sum::1"), ErrorKind::Assign);
    assert_eq!(error(&mut db, &mut s, ".a.b::1"), ErrorKind::Assign);
}

#[test]
fn views_keep_their_defining_namespace() {
    let (mut db, mut s) = database(&TestHost::default());
    eval(&mut db, &mut s, "\\d .stats");
    eval(&mut db, &mut s, "base:5");
    eval(&mut db, &mut s, "twice::base*2");
    eval(&mut db, &mut s, "\\d .");
    assert_eq!(eval(&mut db, &mut s, ".stats.twice"), Value::Long(10));
    eval(&mut db, &mut s, ".stats.base:6");
    assert_eq!(eval(&mut db, &mut s, ".stats.twice"), Value::Long(12));
    assert_eq!(eval(&mut db, &mut s, "\\b"), symbols(&[]));
}

// ---- Database: roots and published generations ----------------------------

#[test]
fn each_open_publishes_a_new_generation() {
    let host = TestHost::default();
    host.fs.create_dir(Path::new("/hdb"));
    host.fs.create_dir(Path::new("/other"));
    let (mut db, mut s) = database(&host);
    eval(&mut db, &mut s, "`:/hdb/limit set 9");
    eval(&mut db, &mut s, "`:/other/prices set 1 2");
    assert_eq!((db.generation(), db.published()), (0, None));

    eval(&mut db, &mut s, "\\l /hdb");
    let first = db.published().unwrap();
    assert_eq!((first.generation, first.names.clone()), (1, vec!["limit".to_owned()]));
    eval(&mut db, &mut s, "lim2::limit*2");
    assert_eq!(eval(&mut db, &mut s, "lim2"), Value::Long(18));

    eval(&mut db, &mut s, "`:/hdb/limit set 11");
    let second = db.open_database(Path::new("/hdb")).unwrap();
    db.open_database(Path::new("/other")).unwrap();
    assert_eq!(second.generation, 2);
    assert_eq!(db.generation(), 3);
    assert_eq!(db.roots(), [Path::new("/hdb"), Path::new("/other")]);
    // A caller holding an earlier generation still sees it.
    assert_eq!((first.generation, Arc::strong_count(&first)), (1, 1));
    // Publishing a new generation invalidates views over its globals.
    assert_eq!(eval(&mut db, &mut s, "lim2"), Value::Long(22));
}

// ---- Session: q/k mode ----------------------------------------------------

#[test]
fn backslash_toggles_k_mode_for_one_session() {
    let (mut db, mut s) = database(&TestHost::default());
    let mut other = Session::default();
    eval(&mut db, &mut s, "\\");
    assert_eq!((s.mode(), other.mode()), (Mode::K, Mode::Q));
    assert_eq!(eval(&mut db, &mut s, "#1 2 3"), Value::Long(3));
    assert_eq!(eval(&mut db, &mut s, ",5"), longs(&[5]));
    assert_eq!(eval(&mut db, &mut s, "1+#`a`b"), Value::Long(3));
    // q keywords are names in k; `.q.` reaches them from either mode.
    assert_eq!(db.evaluate(&mut s, "sum 1 2").unwrap_err().text(), "sum");
    assert_eq!(db.evaluate(&mut s, ".q.sum").unwrap_err().text(), ".q.sum");
    assert_eq!(eval(&mut db, &mut s, ".q.count 1 2"), Value::Long(2));
    eval(&mut db, &mut s, "sum:7");
    assert_eq!(eval(&mut db, &mut s, "sum"), Value::Long(7));
    assert_eq!(eval(&mut db, &mut other, "sum 1 2"), Value::Long(3));
    eval(&mut db, &mut s, "\\");
    assert_eq!(s.mode(), Mode::Q);
    assert_eq!(error(&mut db, &mut s, "#1 2"), ErrorKind::Parse);
}

#[test]
fn command_whitespace_does_not_change_prefixes_or_source_positions() {
    let (mut db, mut s) = database(&TestHost::default());
    for pad in ["", " ", "\r\n\t", "\u{a0}\u{2003}"] {
        for prefix in ["", "q)", "k)"] {
            let source = format!("{pad}{prefix}{pad}\\_{pad}");
            assert_eq!(eval(&mut db, &mut s, &source), Value::Bool(false));
        }
        let toggle = format!("{pad}\\{pad}");
        eval(&mut db, &mut s, &toggle);
        assert_eq!(s.mode(), Mode::K);
        eval(&mut db, &mut s, &toggle);
        assert_eq!(s.mode(), Mode::Q);
    }
    let blanks = " \t".repeat(4096);
    assert_eq!(eval(&mut db, &mut s, &format!("q)1+2{blanks}")), Value::Long(3));
    let err = db.evaluate(&mut s, &format!("q)1+({blanks}")).unwrap_err();
    assert_eq!((err.kind(), err.position()), (ErrorKind::Parse, Some(4)));
    let err = db.evaluate(&mut s, &format!("q)1{blanks}\0")).unwrap_err();
    assert_eq!((err.kind(), err.position()), (ErrorKind::Parse, Some(3 + blanks.len())));
}

#[test]
fn a_prefix_selects_the_mode_for_one_expression() {
    let (mut db, mut s) = database(&TestHost::default());
    assert_eq!(eval(&mut db, &mut s, "k)#1 2"), Value::Long(2));
    assert_eq!(s.mode(), Mode::Q);
    eval(&mut db, &mut s, "\\");
    assert_eq!(eval(&mut db, &mut s, "q)sum 1 2 3"), Value::Long(6));
    assert_eq!(s.mode(), Mode::K);
    /*
     * Parse positions count from the start of the original source: the
     * `(` left open is at 4.
     */
    let err = db.evaluate(&mut s, "q)1+(2").unwrap_err();
    assert_eq!((err.kind(), err.text(), err.position()), (ErrorKind::Parse, "(", Some(4)));
}

#[test]
fn k_scripts_run_in_k_mode_and_restore_the_session() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    eval(&mut db, &mut s, "`:/a set 1 2 3");
    let mut disk = host.fs.clone();
    // In `.k` an undotted name is `.k`'s own, so `m` cannot read the root `n`.
    publish(&mut disk, Path::new("/setup.k"), b"n:#.q.get`:/a\n\\d .k\nm:,#.q.get`:/a\nq)total:sum 1 2\n").unwrap();
    eval(&mut db, &mut s, "\\l /setup.k");
    assert_eq!((s.mode(), s.namespace()), (Mode::Q, "."));
    assert_eq!(eval(&mut db, &mut s, "(n;.k.m;.k.total)"), Value::List((vec![Value::Long(3), longs(&[3]), Value::Long(3)]).into()));
}

// ---- Session: display settings --------------------------------------------

#[test]
fn console_dimensions_and_precision_are_session_settings() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    let ints = |v: &[i32]| Value::Vector(Column::Ints(v.to_vec().into()));
    assert_eq!(eval(&mut db, &mut s, "\\c"), ints(&[25, 80]));
    eval(&mut db, &mut s, "\\c 5 300");
    assert_eq!(eval(&mut db, &mut s, "\\c"), ints(&[10, 300]));
    host.set_console_size(Some((40, 100)));
    eval(&mut db, &mut s, "\\c 0N 0N");
    assert_eq!(s.display(), DisplayOptions { rows: 40, cols: 100, precision: 7 });
    for bad in ["\\c 1", "\\c 1 2 3", "\\c 0N 5", "\\c x y", "\\P x"] {
        assert_eq!(error(&mut db, &mut s, bad), ErrorKind::Domain, "{bad}");
    }
    assert_eq!(eval(&mut db, &mut s, "\\P"), Value::Int(7));
    assert_eq!(eval(&mut db, &mut s, "\\P -1"), Value::Unit);
    assert_eq!(eval(&mut db, &mut s, "\\P"), Value::Int(0));
    eval(&mut db, &mut s, "\\P 20");
    assert_eq!(eval(&mut db, &mut s, "\\P"), Value::Int(17));
    assert_eq!(eval(&mut db, &mut Session::default(), "\\c"), ints(&[25, 80]));

    host.set_console_size(Some((5, 3000)));
    let console = db.console_session().display();
    assert_eq!((console.rows, console.cols), (10, 2000));
}

#[test]
fn rendering_truncates_wide_and_tall_output() {
    let options = DisplayOptions { rows: 10, cols: 20, ..DisplayOptions::default() };
    let wide = longs(&(1..=30).collect::<Vec<_>>());
    // q keeps the first width-3 characters (catalog 26:170).
    assert_eq!(render(&wide, &options), "1 2 3 4 5 6 7 8 9..");
    let (mut db, mut s) = database(&TestHost::default());
    let tall = eval(&mut db, &mut s, &format!("([]x:{})", (1..=30).map(|n| n.to_string()).collect::<Vec<_>>().join(" ")));
    let lines: Vec<String> = render(&tall, &options).lines().map(str::to_owned).collect();
    // Seven lines show, and only the rows shown set the widths (26:171).
    assert_eq!(lines, ["x", "-", "1", "2", "3", "4", "5", ".."]);
    assert_eq!(render(&Value::Long(5), &options), "5");
}

#[test]
fn the_console_applies_display_settings_but_e_prints_in_full() {
    let long_vector = (1..=40).map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
    let mut child = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .env_remove("LINES").env_remove("COLUMNS")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(format!("\\c 10 20\n{long_vector}\n").as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.stdout, b"1 2 3 4 5 6 7 8 9..\n");
    let full = Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", &long_vector]).output().unwrap();
    assert_eq!(full.stdout, format!("{long_vector}\n").as_bytes());
}

// ---- Types used by host results -------------------------------------------

#[test]
fn ints_keep_their_type_through_arithmetic_and_display() {
    let (mut db, mut s) = database(&TestHost::default());
    assert_eq!(eval(&mut db, &mut s, "1 2 3i+1i"), Value::Vector(Column::Ints(vec![2, 3, 4].into())));
    assert_eq!(eval(&mut db, &mut s, "2i*3"), Value::Long(6));
    assert_eq!(eval(&mut db, &mut s, "0Ni+1"), Value::Long(i64::MIN));
    assert_eq!(eval(&mut db, &mut s, "sum 1 0N 2i"), Value::Int(3));
    assert_eq!(eval(&mut db, &mut s, "1 2i=1 5"), Value::Vector(Column::Bools(vec![true, false].into())));
    assert_eq!(eval(&mut db, &mut s, "1 2i,3 4"), Value::List((vec![Value::Int(1), Value::Int(2), Value::Long(3), Value::Long(4)]).into()));
    for (source, shown) in [("5i", "5i"), ("1 0N 3i", "1 0N 3i"), ("enlist 2i", ",2i"), ("`int$()", "`int$()"), ("0Wi", "0Wi")] {
        assert_eq!(eval(&mut db, &mut s, source).to_string(), shown, "{source}");
    }
}

#[test]
fn timer_runs_once_per_deadline_and_can_be_disabled() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    eval(&mut db,&mut s,"ticks:0;.z.ts:{ticks+:1};system\"t 100\"");
    host.advance(Duration::from_millis(99));
    db.poll_timer().unwrap();
    assert_eq!(db.global("ticks"),Some(&Value::Long(0)));
    host.advance(Duration::from_millis(350));
    db.poll_timer().unwrap();
    db.poll_timer().unwrap();
    assert_eq!(db.global("ticks"),Some(&Value::Long(1)));
    eval(&mut db,&mut s,"system\"t 0\"");
    host.advance(Duration::from_secs(3));
    db.poll_timer().unwrap();
    assert_eq!(db.global("ticks"),Some(&Value::Long(1)));
}

#[test]
fn secondary_workers_return_results_in_input_order() {
    use krustdb_engine::{Database,Session,Value};
    let mut db=Database::new();
    db.configure_workers(3).unwrap();
    let mut s=Session::default();
    assert_eq!(db.evaluate(&mut s,"system \"s\"").unwrap(),Value::Int(3));
    assert_eq!(db.evaluate(&mut s,"({x*2} peach til 100)~2*til 100").unwrap(),Value::Bool(true));
    assert_eq!(db.evaluate(&mut s,"{x+y} peach (1 2;3 4)").unwrap_err().text(),"length");
    assert_eq!(db.evaluate(&mut s,"(sum peach (1 2;3 4;5 6))~3 7 11").unwrap(),Value::Bool(true));
    assert!(db.evaluate(&mut s,"system \"s 4\"").is_err());
    db.evaluate(&mut s,"system \"s 0\"").unwrap();
    assert_eq!(db.evaluate(&mut s,"system \"s\"").unwrap(),Value::Int(0));
}

#[test]
fn process_info_and_empty_socket_queues_have_q_shapes() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    assert_eq!(db.evaluate(&mut s,".z.i").unwrap(), krustdb_engine::Value::Int(std::process::id() as i32));
    assert_eq!(db.evaluate(&mut s,"(type .z.H;type key .z.W;type value .z.W)").unwrap().to_string(), "6 6 7h");
    assert_eq!(db.evaluate(&mut s,"attr .z.H").unwrap().to_string(), "`s");
}

#[test]
fn separate_databases_have_private_shell_environments() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    let mut other = krustdb_engine::Database::new();
    db.evaluate(&mut s,"`KRUSTDB_TEST_ENV_PRIVATE setenv \"abc\"").unwrap();
    assert_eq!(db.evaluate(&mut s,"getenv `KRUSTDB_TEST_ENV_PRIVATE").unwrap().to_string(),"\"abc\"");
    assert_eq!(other.evaluate(&mut s,"getenv `KRUSTDB_TEST_ENV_PRIVATE").unwrap().to_string(),"\"\"");
    assert_eq!(db.evaluate(&mut s,"first system\"echo $KRUSTDB_TEST_ENV_PRIVATE\"").unwrap().to_string(),"\"abc\"");
}

#[test]
fn namespace_listings_distinguish_tables_functions_and_variables() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    db.evaluate(&mut s,".ns.z:1;.ns.a:2;.ns.f:{x};.ns.t:([k:enlist 1]v:enlist 2)").unwrap();
    assert_eq!(db.evaluate(&mut s, "system\"v .ns\"").unwrap().to_string(),"`a`z");
    assert_eq!(db.evaluate(&mut s, "system\"f .ns\"").unwrap().to_string(),",`f");
    assert_eq!(db.evaluate(&mut s, "system\"a .ns\"").unwrap().to_string(),",`t");
}

#[test]
fn cli_preserves_script_arguments_and_literal_switches() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("startup script.q");
    std::fs::write(&script, "argsSeen:.z.x;quietSeen:.z.q;fileSeen:.z.f;").unwrap();
    let ok = std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .arg(&script).args(["-q","-e",r#"quietSeen & (argsSeen~("two words";"-p")) & (first .z.X) like "*krustdb""#,
            "--","two words","-p"]).output().unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
    assert_eq!(ok.stdout, b"1b\n");
}

#[test]
fn memory_observability_exposes_host_counters_and_timed_result() {
    let mut db = krustdb_engine::Database::new();
    let mut s = krustdb_engine::Session::default();
    for expr in ["(key .Q.w[])~`used`heap`peak`wmax`mmap`mphy`syms`symw", "6=count system\"w\"",
        "0<=.Q.gc[]", "42~last (.Q.ts[+;20 22])", "2=count first .Q.ts[{x*2};enlist 4]"] {
        assert_eq!(db.evaluate(&mut s, expr).unwrap(), krustdb_engine::Value::Bool(true), "{expr}");
    }
}

#[test]
fn cli_debugger_can_step_over_nested_calls_and_edit_a_local() {
    use std::{io::Write, process::{Command, Stdio}};
    let mut child = Command::new(env!("CARGO_BIN_EXE_krustdb")).arg("--debug")
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(
        b"g:{x+1};f:{v:g[x];v*2};f[0]\nlocals\nset x 20\nnext\nlocals\ncontinue\n2+3\n"
    ).unwrap();
    let out = child.wait_with_output().unwrap();
    let stops = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stops}");
    assert_eq!(out.stdout, b"42\n5\n");
    assert_eq!(stops.matches("frame 1 at byte").count(), 2);
    assert!(!stops.contains("frame 2 at byte"));
    assert!(stops.contains("x = 0") && stops.contains("v = 21"), "{stops}");
}

#[test]
fn ipv4_helpers_preserve_network_bits_and_use_host_resolution() {
    use krustdb_engine::{Database, ErrorKind, Session, Value};
    let (mut db, mut s) = (Database::new(), Session::default());
    for expr in [r#".Q.addr `$"192.0.2.1""#, r#"-13!`$"192.0.2.1""#] {
        assert_eq!(db.evaluate(&mut s, expr).unwrap(), Value::Int(0xc0000201u32 as i32));
    }
    assert_eq!(db.evaluate(&mut s, ".Q.addr .Q.host 2130706433i").unwrap(), Value::Int(2130706433));
    assert_eq!(db.evaluate(&mut s, ".Q.addr 1").unwrap_err().kind(), ErrorKind::Type);
}

#[test]
fn live_backtrace_prints_nested_calls_and_empty_stored_trace_retains_list_type() {
    let host = TestHost::default();
    let (mut db, mut s) = database(&host);
    assert_eq!(eval(&mut db, &mut s, "g:{.Q.bt[];x*2};f:{g[x]+1};f 3"), Value::Long(7));
    let out = String::from_utf8(host.stdout()).unwrap();
    assert!(out.contains("{.Q.bt[];x*2}") && out.contains("{g[x]+1}"), "{out}");
    assert_eq!(out.matches('^').count(), 2);
    assert_eq!(eval(&mut db, &mut s, "type .Q.sbt ()"), Value::Short(0));
}

#[test]
fn http_get_and_post_preserve_bytes_and_mime_type() {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        for method in ["GET", "POST"] {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&socket);
            let mut first = String::new();
            reader.read_line(&mut first).unwrap();
            assert!(first.starts_with(&format!("{method} /data HTTP/")));
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
                headers.push_str(&line.to_lowercase());
            }
            if method == "POST" {
                assert!(headers.contains("content-type: application/octet-stream"));
                let mut body = [0; 3]; reader.read_exact(&mut body).unwrap();
                assert_eq!(body, [0, 128, 255]);
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n\xff\0\r\n0\r\n\r\n").unwrap();
        }
    });
    let (mut db, mut s) = (Database::new(), Session::default());
    let addr = format!("http://127.0.0.1:{port}/data");
    for expr in [format!(r#".Q.hg `$":{addr}""#), format!(r#".Q.hp["{addr}";"application/octet-stream";"c"$0x0080ff]"#)] {
        assert_eq!(eval(&mut db, &mut s, &expr), Value::Vector(krustdb_engine::Column::Chars(vec![255,0].into())));
    }
    server.join().unwrap();
    assert!(db.evaluate(&mut s, r#".Q.hg "file:///example""#).is_err());
}

#[test]
fn protected_resources_require_approval_and_keep_function_code_opaque() {
    use krustdb_engine::{FilePolicy, Origin, QError, SystemHost, protected::{ProtectedFunction, ProtectedResources}};
    use std::{path::Path, sync::Arc};
    struct Provider;
    impl ProtectedResources for Provider {
        fn seal(&self, _: &Path, bytes: &[u8], _: Origin) -> Result<Vec<u8>, QError> {
            if bytes != b"approved source" { return Err(QError::new(ErrorKind::Access)); }
            Ok(b"approved image".to_vec())
        }
        fn open(&self, _: &Path, image: &[u8], _: Origin) -> Result<Vec<(String, Value)>, QError> {
            if image == b"bad bindings" { return Ok(vec![("a".into(), Value::Long(9)), ("-".into(),Value::Unit)]); }
            if image != b"approved image" { return Err(QError::new(ErrorKind::Access)); }
            Ok(vec![("a".into(),Value::Long(10)), ("secret".into(),ProtectedFunction::new(1, |args| {
                let [Value::Long(n)] = args else { return Err(QError::new(ErrorKind::Type)); };
                Ok(Value::Long(n*2))
            }).into_value())])
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("module.q");
    let image = dir.path().join("module.q_");
    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::LocalOnly)));
    let mut s = Session::default();
    std::fs::write(&source,b"approved source").unwrap();
    std::fs::write(&image,b"a:999").unwrap();
    assert_eq!(db.load_script(&mut s,&image).unwrap_err().kind(), ErrorKind::Access);
    assert!(db.evaluate(&mut s,"a").is_err());
    db.set_protected_resources(Arc::new(Provider));
    let seal = format!(r"\_ {}",source.display());
    db.evaluate(&mut s,&seal).unwrap();
    db.load_script(&mut s,&image).unwrap();
    assert_eq!(eval(&mut db,&mut s,"a+secret 16"),Value::Long(42));
    assert_eq!(eval(&mut db,&mut s,"secret").to_string(),"locked");
    assert_eq!(eval(&mut db,&mut s,"type secret"),Value::Short(100));
    assert!(db.evaluate(&mut s,"-8!secret").is_err());
    assert!(db.evaluate(&mut s,"-8!enlist secret").is_err());
    assert!(db.evaluate(&mut s,"value secret").is_err());
    std::fs::write(&source,b"rejected").unwrap();
    assert!(db.evaluate(&mut s,&seal).is_err());
    assert_eq!(std::fs::read(&image).unwrap(),b"approved image");
    std::fs::write(&image,b"bad bindings").unwrap();
    assert!(db.load_script(&mut s,&image).is_err());
    assert_eq!(eval(&mut db,&mut s,"a"),Value::Long(10));
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn process_timezone_uses_each_timestamp_and_resets_after_override() {
    let output = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .env("TZ", "America/New_York").args(["-e",
        r#"u:2020.01.01D12:00 2020.07.01D12:00;l:ltime u;a:l~2020.01.01D07:00 2020.07.01D08:00;b:u~gtime l;system"o 390";c:(ltime first u)~2020.01.01D18:30;system"o 0N";(a;b;c;l~ltime u;0Ni~system"o")"#]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "11111b");
}

#[test]
#[cfg(unix)]
fn child_command_failure_reports_q_os_and_keeps_caller_running() {
    let mut db = krustdb_engine::Database::new();
    let mut session = db.console_session();
    for q in [r#"system"false""#, r#"system"krustdb_missing_command_20391""#] {
        assert_eq!(db.evaluate(&mut session, q).unwrap_err().text(), "os");
    }
    assert_eq!(db.evaluate(&mut session, r#"first system"echo ready""#).unwrap().to_string(), r#""ready""#);
}

#[test]
fn cli_rejects_invalid_evaluator_stack_sizes_before_running_a_request() {
    let dir = tempfile::tempdir().unwrap();
    for setting in ["", "0", "63", "1025", "64MiB", "-1", "1.5", "18446744073709551616"] {
        let out = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path()).env("KRUSTDB_EVAL_STACK_MIB", setting)
            .args(["-L", "orders", "-e", "x:42;x"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{setting:?}");
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains("KRUSTDB_EVAL_STACK_MIB"));
        assert!(!dir.path().join("orders").exists());
    }
}

#[test]
fn cli_keeps_recursion_guard_on_a_smaller_evaluator_stack() {
    let out = Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .env("KRUSTDB_EVAL_STACK_MIB", "64")
        .args(["-e", r#"trapped:@[{.z.s x-1};0;{x}];(trapped~"stack")&42=6*7"#]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1b");
    assert!(out.stderr.is_empty());
}

#[test]
fn gc_mode_is_visible_to_q_and_large_shared_columns_survive_collection() {
    // Use a separate process because allocator mode is process-wide.
    let expression = r#"a:til 9000000;b:a;a:0;v:last b;b:0;(system"g";v)"#;
    let cli = env!("CARGO_BIN_EXE_krustdb");
    let out = Command::new(cli).args(["-g","1","-e",expression]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1i\n8999999");
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("settings.q"), "system\"g 1\";
missing_after_gc_change
").unwrap();
    let load = [b"l ", root.path().as_os_str().as_encoded_bytes()].concat();
    let load = Value::Vector(Column::Chars(load.into()));
    let expr = format!(r#"@[system;{load};{{x}}];system"g""#);
    let out = Command::new(cli).args(["-e",&expr]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0i");
    let out = Command::new(cli).args(["-e", r#"system"g 1";system"g 0";system"g""#]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0i");
}

#[test]
fn view_returns_source_without_reading_dependencies() {
    let (mut db, mut s) = database(&TestHost::default());
    let source = |text: &str| Value::Vector(Column::Chars(text.as_bytes().to_vec().into()));
    eval(&mut db, &mut s, "v::2 + a*3 / pending");
    assert_eq!(eval(&mut db, &mut s, "view `v"), source("2 + a*3 / pending"));
    eval(&mut db, &mut s, "v::missing;40+2 / replacement");
    assert_eq!(eval(&mut db, &mut s, "k).q.view `v"), source("missing;40+2 / replacement"));
    eval(&mut db, &mut s, "\\d .test");
    eval(&mut db, &mut s, "x:1;v::x");
    assert_eq!(eval(&mut db, &mut s, "view `.test.v"), source("x"));
    eval(&mut db, &mut s, "v:2");
    assert!(db.evaluate(&mut s, "view `v").is_err());
}

#[test]
fn standard_q_namespace_lists_callable_bindings_and_tracks_overrides() {
    let (mut db, mut s) = database(&TestHost::default());
    for query in ["`count in key `.q", "`lj in key .q", "not `sum in key `.q", "`rand in system\"f .q\"", "`csv in system\"v .q\""] {
        assert_eq!(eval(&mut db, &mut s, query), Value::Bool(true), "{query}");
    }
    eval(&mut db, &mut s, "v::.q.count 4 5 6");
    assert_eq!(eval(&mut db, &mut s, "v"), Value::Long(3));
    eval(&mut db, &mut s, ".q.count:{last x}");
    assert_eq!(eval(&mut db, &mut s, "v"), Value::Long(6));
    assert_eq!(eval(&mut db, &mut s, "count 4 5 6"), Value::Long(3));
    eval(&mut db, &mut s, ".q.count:42");
    assert_eq!(eval(&mut db, &mut s, "`count in system\"v .q\""), Value::Bool(true));
    assert_eq!(eval(&mut db, &mut s, "`count in system\"f .q\""), Value::Bool(false));
}

#[test]
fn parallel_failure_cancels_nested_loops_in_later_chunks() {
    let binary = env!("CARGO_BIN_EXE_krustdb");
    let source = "{if[x=0;do[10000;1+1];'`first];{while[1b;x+:1];x}[x]} peach 0 1";
    let mut child = Command::new(binary).args(["-s", "2", "-e", source])
        .stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("a later worker continued after the first chunk failed");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("'first"), "{output:?}");
}

#[test]
fn parallel_errors_follow_input_order_and_release_workers() {
    let (mut db, mut s) = database(&TestHost::default());
    db.configure_workers(2).unwrap();
    let source = "{if[x=0;do[10000;1+1];'`first];'`second} peach 0 1";
    assert_eq!(db.evaluate(&mut s, source).unwrap_err().text(), "first");
    assert_eq!(eval(&mut db, &mut s, "sum {x+1} peach 1 2"), Value::Long(5));
}

#[test]
fn cli_workspace_budget_stops_large_allocations_and_preserves_acknowledged_log() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| std::process::Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path()).args(args).output().unwrap();
    let usage = run(&["-w", "8", "-e", ".Q.w[]`wmax"]);
    assert!(usage.status.success(), "{}", String::from_utf8_lossy(&usage.stderr));
    assert_eq!(String::from_utf8_lossy(&usage.stdout).trim(), "8388608");
    assert!(run(&["-L", "events", "-e", "counter:42"]).status.success());
    let refused = run(&["-w", "8", "-L", "events", "-e", "counter:til 2000000"]);
    assert_eq!(refused.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&refused.stderr).trim(), "'wsfull");
    let restored = run(&["-L", "events", "-e", "counter"]);
    assert_eq!(String::from_utf8_lossy(&restored.stdout).trim(), "42");
}

#[cfg(unix)]
#[test]
fn same_binary_profiler_samples_an_opted_in_process_at_evaluator_boundaries() {
    use std::{os::unix::fs::PermissionsExt, process::{Child, Command, Stdio}, time::{Duration, Instant}};
    struct Target(Child);
    impl Drop for Target { fn drop(&mut self) { let _ = self.0.kill(); let _ = self.0.wait(); } }
    // Unix domain paths are short on macOS, including on machines with long TMPDIRs.
    let directory = tempfile::Builder::new().prefix("kprof-").tempdir_in("/tmp").unwrap();
    let roots = directory.path();
    std::fs::set_permissions(roots, std::fs::Permissions::from_mode(0o700)).unwrap();
    let binary = env!("CARGO_BIN_EXE_krustdb");
    let script = roots.join("worker.q");
    std::fs::write(&script, "busy:{while[1b;x+:1]};busy 0\n").unwrap();
    let target = Target(Command::new(binary).arg(&script).env("KRUSTDB_PROFILE_DIR", roots)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while !roots.join(format!("{}.sock", target.0.id())).exists() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    let table = Command::new(binary).env("KRUSTDB_PROFILE_DIR", roots)
        .args(["-e", &format!(".Q.prf0 {}", target.0.id())]).output().unwrap();
    assert!(table.status.success(), "{}", String::from_utf8_lossy(&table.stderr));
    let printed = String::from_utf8(table.stdout).unwrap();
    for field in ["name", "file", "line", "col", "text", "pos", "..busy", "worker.q", "while"] {
        assert!(printed.contains(field), "missing {field} in {printed}");
    }
    assert!(Command::new(binary).env_remove("KRUSTDB_PROFILE_DIR")
        .args(["-e", &format!(".Q.prf0 {}", target.0.id())]).output().unwrap().stderr.ends_with(b"profiling is disabled\n"));
}

#[test]
fn long_peach_results_fit_in_typed_output_under_the_workspace_limit() {
    for threads in ["1", "4"] {
        let out = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args(["-s", threads, "-w", "32", "-e", "sum {x+1} peach til 524288"])
            .output().unwrap();
        assert!(out.status.success(), "{threads} workers: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "137439215616");
    }
}

#[test]
fn closed_long_calls_fit_in_typed_output_under_the_workspace_limit() {
    for threads in ["1", "4"] {
        let out = Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .args([
                "-s",
                threads,
                "-w",
                "32",
                "-e",
                "g:5;inc:{x+1};sum {g+inc[x]} peach til 524288",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{threads} workers: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "137441837056");
    }
}
