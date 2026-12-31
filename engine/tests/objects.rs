//! Section 5: object files and filesystem access.
use krustdb_engine::{
    Database, ErrorKind, FilePolicy, Session, TestHost, Value,
    fs::{Fault, Faulty, Fd, FileSystem, Metadata, OpenMode, RealFs, SimFs, publish},
    items::Region,
    storage::{decode, load_value, load_value_in, save_value, save_value_in},
};
use std::{
    fs, io,
    path::Path,
    process::Command,
    sync::{Arc, atomic::{AtomicUsize, Ordering}},
};

#[test]
fn simulated_versions_distinguish_rewrites_even_when_bytes_return() {
    let path = Path::new("/file");
    let mut disk = SimFs::new();
    publish(&mut disk, path, b"old").unwrap();
    let fd = disk.open(path, OpenMode::ReadWrite).unwrap();
    let original = disk.version(fd).unwrap();
    assert_ne!(original, 0);
    assert_eq!(disk.clone().version(fd).unwrap(), original);
    let another = disk.open(path, OpenMode::Read).unwrap();
    assert_eq!(disk.version(another).unwrap(), original);
    let mut other = SimFs::new();
    publish(&mut other, path, b"old").unwrap();
    let other_fd = other.open(path, OpenMode::Read).unwrap();
    assert_ne!(other.version(other_fd).unwrap(), original);
    other.close(other_fd).unwrap();
    disk.overwrite(path, b"new");
    let new = disk.version(fd).unwrap();
    assert_ne!(new, original);
    assert_eq!(disk.version(another).unwrap(), new);
    disk.close(another).unwrap();
    disk.sync_file(fd).unwrap();
    disk.overwrite(path, b"old");
    let restored = disk.version(fd).unwrap();
    assert_ne!(restored, original);
    assert_ne!(restored, new);
    disk.crash();
    let fd = disk.open(path, OpenMode::ReadWrite).unwrap();
    assert_eq!(disk.contents(path).unwrap(), b"new");
    let restart = disk.version(fd).unwrap();
    assert_ne!(restart, restored);
    disk.fail_next(Fault::Write { accept: 1 });
    assert!(disk.write(fd, b"xy").is_err());
    let partial = disk.version(fd).unwrap();
    assert_ne!(partial, restart);
    disk.truncate(fd, 3).unwrap();
    assert_ne!(disk.version(fd).unwrap(), partial);
    assert_ne!(disk.version(fd).unwrap(), restart);
    disk.close(fd).unwrap();
}

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn fresh() -> (TestHost, Database, Session) {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let db = Database::with_host(Box::new(host.clone()));
    (host, db, Session::default())
}

#[test]
fn values_of_every_shape_round_trip_and_a_saved_lambda_runs_after_restart() {
    let (_host, mut db, mut s) = fresh();
    for (source, expected) in [
        ("`long$()", "`long$()"), ("()", ""), ("(1;`a;\"b\";2.5)", "1\n`a\n\"b\"\n2.5"), ("`a`b`c", "`a`b`c"),
        ("([]a:1 2;b:3 4)", "a b\n---\n1 3\n2 4"), ("([k:1 2]v:3 4)", "k| v\n-| -\n1| 3\n2| 4"), ("`s#1 2 3", "`s#1 2 3"),
        ("`a`b!1 2", "a| 1\nb| 2"), ("{x+y}", "{x+y}"), ("42", "42"), ("\"hello\"", "\"hello\""),
    ] {
        eval(&mut db, &mut s, &format!("`:obj set {source}"));
        assert_eq!(shown(&mut db, &mut s, "get `:obj"), expected, "{source}");
        assert_eq!(shown(&mut db, &mut s, &format!("(get `:obj)~{source}")), "1b", "{source}");
    }
    // A missing directory is created; a missing file reports q's OS error.
    assert_eq!(shown(&mut db, &mut s, "`:a/b/c set 1"), "`:a/b/c");
    let missing = db.evaluate(&mut s, "get `:nosuch").unwrap_err();
    assert_eq!((missing.kind(), missing.text()), (ErrorKind::Os, "nosuch. OS reports: No such file or directory"));

    // A lambda saved by one process runs in another.
    let dir = tempfile::tempdir().unwrap();
    let run = |expr: &str| Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", expr]).current_dir(dir.path()).output().unwrap();
    assert!(run("`:f set {[a;b] a*b+1}").status.success());
    let reader = run("(get `:f)[3;4]");
    assert_eq!(String::from_utf8_lossy(&reader.stdout), "15\n", "{}", String::from_utf8_lossy(&reader.stderr));
}

#[test]
fn splayed_columns_cannot_overwrite_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let run = |expr: &str| Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .args(["-e", expr]).current_dir(dir.path()).output().unwrap();
    assert!(run("`:t/ set ([]a:10 20)").status.success());
    let manifest = dir.path().join("t/.d");
    let original = std::fs::read(&manifest).unwrap();
    let mut reserved = vec![".d"];
    if dir.path().join("t/.D").exists() {
        reserved.push(".D");
    } else {
        let result = run(r#"`:upper/ set flip (enlist `$".D")!enlist 30 40"#);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert_eq!(run("get `:upper/.D").stdout, b"30 40\n");
    }
    for name in reserved {
        let table = format!(r#"flip (enlist `$"{name}")!enlist 30 40"#);
        for expr in [
            format!("`:new/ set {table}"),
            format!("`:t/ set {table}"),
            format!(r#"@[`:t/;`$"{name}";:;30 40]"#),
        ] {
            let result = run(&expr);
            assert!(!result.status.success(), "{expr} unexpectedly succeeded");
            assert!(String::from_utf8_lossy(&result.stderr).contains("domain"), "{expr}: {:?}", result.stderr);
            assert!(!dir.path().join("new").exists());
            assert_eq!(std::fs::read(&manifest).unwrap(), original);
            assert_eq!(run("exec a from get `:t/").stdout, b"10 20\n");
        }
    }
}

#[test]
fn malformed_input_is_rejected_before_allocation() {
    /*
     * A truncated symbol, a long vector declaring more items than follow,
     * and a count so large that times eight it would wrap a 32-bit size.
     */
    let truncated_symbol = [0xff, 0x01, 0xf5, b'a', b'b'];
    let short_vector = [0xff, 0x01, 0x07, 0x00, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0];
    let huge_count = [0xff, 0x01, 0x07, 0x00, 0xff, 0xff, 0xff, 0xff, 1, 2, 3];
    let huge_list = [0xff, 0x01, 0x00, 0x00, 0xff, 0xff, 0xff, 0x7f];
    for bytes in [&truncated_symbol[..], &short_vector, &huge_count, &huge_list] {
        assert!(decode(bytes).is_err(), "{bytes:02x?}");
    }
    // A symbol vector file has a zero count and symbols to the end.
    assert_eq!(decode(&[0xff, 0x01, 0x0b, 0, 0, 0, 0, 0, b'a', 0, b'b', 0]).unwrap().to_string(), "`a`b");
}

/// Exercise a single-file publication with each fault on any filesystem:
/// the committed file survives and no temporary file is left behind,
/// except when cleanup itself fails.
fn faults_keep_the_committed_file<F: FileSystem>(disk: &mut Faulty<F>, dir: &Path, list: impl Fn(&mut Faulty<F>) -> Vec<String>) {
    let path = dir.join("limit");
    save_value_in(disk, &path, &Value::Long(1)).unwrap();
    for fault in [Fault::Write { accept: 4 }, Fault::NoSpace { accept: 3 }, Fault::SyncFile, Fault::Rename] {
        disk.fail_next(fault);
        let err = save_value_in(disk, &path, &Value::Long(2)).unwrap_err();
        if matches!(fault, Fault::NoSpace { .. }) {
            assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        }
        assert_eq!(load_value_in(disk, &path).unwrap(), Value::Long(1), "{fault:?}");
        assert_eq!(list(disk), ["limit"], "{fault:?} left a temporary file");
    }
    disk.fail_next(Fault::Rename);
    disk.fail_next(Fault::Remove);
    assert!(save_value_in(disk, &path, &Value::Long(3)).is_err());
    assert_eq!(load_value_in(disk, &path).unwrap(), Value::Long(1), "a failed cleanup keeps the committed file");
    assert_eq!(list(disk).len(), 2);
}

#[test]
fn faults_on_the_real_and_simulated_disks_keep_the_committed_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let mut real = Faulty::new(RealFs::new());
    faults_keep_the_committed_file(&mut real, &root, |fs| fs.list(&root).unwrap());

    let mut simulated = Faulty::new(SimFs::new());
    faults_keep_the_committed_file(&mut simulated, Path::new("/"), |fs| fs.list(Path::new("/")).unwrap());

    /*
     * A reader that opened the file before a replacement keeps reading the
     * old contents, on either disk.
     */
    let held = root.join("held");
    for (disk, path) in [(&mut RealFs::new() as &mut dyn FileSystem, held.as_path()), (&mut SimFs::new(), Path::new("/held"))] {
        publish(disk, path, b"old").unwrap();
        let fd = disk.open(path, OpenMode::Read).unwrap();
        publish(disk, path, b"new contents").unwrap();
        let mut buf = [0u8; 16];
        let n = disk.read_at(fd, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"old");
        disk.close(fd).unwrap();
    }
    // And the library entry points work on the real disk.
    save_value(&root.join("v"), &Value::Long(7)).unwrap();
    assert_eq!(load_value(&root.join("v")).unwrap(), Value::Long(7));
    assert_eq!(fs::read(root.join("v")).unwrap().len(), 11);
}

/// A virtual filesystem with close and drop counters and one optional lookup failure.
struct Counted {
    inner: SimFs,
    closes: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
    fail_stat: Option<&'static Path>,
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl FileSystem for Counted {
    fn open(&mut self, path: &Path, mode: OpenMode) -> io::Result<Fd> { self.inner.open(path, mode) }
    fn try_lock(&mut self, fd: Fd) -> io::Result<()> { self.inner.try_lock(fd) }
    fn read_at(&mut self, fd: Fd, offset: u64, buf: &mut [u8]) -> io::Result<usize> { self.inner.read_at(fd, offset, buf) }
    fn write(&mut self, fd: Fd, bytes: &[u8]) -> io::Result<usize> { self.inner.write(fd, bytes) }
    fn truncate(&mut self, fd: Fd, len: u64) -> io::Result<()> { self.inner.truncate(fd, len) }
    fn sync_file(&mut self, fd: Fd) -> io::Result<()> { self.inner.sync_file(fd) }
    fn close(&mut self, fd: Fd) -> io::Result<()> {
        self.closes.fetch_add(1, Ordering::SeqCst);
        self.inner.close(fd)
    }
    fn stat(&mut self, path: &Path) -> io::Result<Metadata> {
        if self.fail_stat == Some(path) {
            self.fail_stat = None;
            return Err(io::Error::other("directory lookup failed"));
        }
        self.inner.stat(path)
    }
    fn list(&mut self, dir: &Path) -> io::Result<Vec<String>> { self.inner.list(dir) }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> { self.inner.rename(from, to) }
    fn remove(&mut self, path: &Path) -> io::Result<()> { self.inner.remove(path) }
    fn create_dir(&mut self, path: &Path) -> io::Result<()> { FileSystem::create_dir(&mut self.inner, path) }
    fn remove_dir(&mut self, path: &Path) -> io::Result<()> { self.inner.remove_dir(path) }
    fn sync_dir(&mut self, dir: &Path) -> io::Result<()> { self.inner.sync_dir(dir) }
    fn map(&mut self, path: &Path) -> io::Result<Arc<dyn Region>> { self.inner.map(path) }
}

#[test]
fn failed_lookups_cannot_skip_syncs_when_creating_parents() {
    let target = Path::new("/one/two");
    for lookup in target.ancestors() {
        for required in [true, false] {
            for skip in [0, 1] {
                let mut fs = Counted {
                    inner: SimFs::new(),
                    closes: Arc::default(),
                    drops: Arc::default(),
                    fail_stat: Some(lookup),
                };
                fs.inner.fail_nth(Fault::SyncDir, skip);
                let error = fs.prepare_write_dir(target, required).unwrap_err();
                assert!(fs.fail_stat.is_none());
                assert!(error.to_string().contains("directory sync"), "{error}");
                assert!(fs.stat(Path::new("/one")).is_ok());
                assert_eq!(fs.stat(target).is_ok(), skip == 1);
                fs.prepare_write_dir(target, required).unwrap();
                assert!(fs.stat(target).is_ok());
            }
        }
    }
}

#[test]
fn a_registered_virtual_filesystem_serves_the_file_verbs() {
    let (host, mut db, mut s) = fresh();
    let remote = SimFs::new();
    remote.create_dir(Path::new("/mem:/bucket"));
    let (closes, drops) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let backend = Counted {
        inner: remote.clone(),
        closes: Arc::clone(&closes),
        drops: Arc::clone(&drops),
        fail_stat: None,
    };
    db.mount("mem://", Box::new(backend)).unwrap();

    // The same verbs reach the virtual filesystem and leave the local disk alone.
    assert_eq!(shown(&mut db, &mut s, "`:mem://bucket/x set 1 2 3"), "`:mem://bucket/x");
    assert_eq!(shown(&mut db, &mut s, "get `:mem://bucket/x"), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, "hcount `:mem://bucket/x"), "40");
    assert_eq!(shown(&mut db, &mut s, "key `:mem://bucket"), "`s#,`x");
    assert_eq!(remote.contents(Path::new("/mem:/bucket/x")).map(|b| b.len()), Some(40));
    assert!(host.fs.contents(Path::new("/mem:/bucket/x")).is_none());

    /*
     * An open handle keeps the backend after it is unmounted; closing it
     * closes the file there once, and then the backend is dropped once.
     */
    eval(&mut db, &mut s, "h:hopen `:mem://bucket/log");
    db.unmount("mem://").unwrap();
    assert_eq!(drops.load(Ordering::SeqCst), 0, "an open file keeps its backend");
    eval(&mut db, &mut s, "h \"abc\"");
    let before = closes.load(Ordering::SeqCst);
    eval(&mut db, &mut s, "hclose h");
    assert_eq!(closes.load(Ordering::SeqCst), before + 1);
    assert_eq!(remote.contents(Path::new("/mem:/bucket/log")), Some(b"abc".to_vec()));
    assert_eq!(drops.load(Ordering::SeqCst), 1, "dropped exactly once, after the last file closed");
    let err = db.evaluate(&mut s, "h \"more\"").unwrap_err();
    assert!(err.text().starts_with("Cannot write to handle"), "{}", err.text());
    assert_eq!(drops.load(Ordering::SeqCst), 1);
    // Unmounted, the prefix is an ordinary local path again.
    assert!(db.evaluate(&mut s, "get `:mem://bucket/x").is_err());
}

#[test]
fn raw_lines_handles_and_directories() {
    let (host, mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "`:t.txt 0: (\"line1\";\"line2\")"), "`:t.txt");
    assert_eq!(host.fs.contents(Path::new("/t.txt")), Some(b"line1\nline2\n".to_vec()));
    assert_eq!(shown(&mut db, &mut s, "read0 `:t.txt"), "\"line1\"\n\"line2\"");
    assert_eq!(shown(&mut db, &mut s, "(read0 (`:t.txt;6;5))~enlist \"line2\""), "1b");
    assert_eq!(shown(&mut db, &mut s, "read1 (`:t.txt;0;3)"), "0x6c696e");
    assert_eq!(shown(&mut db, &mut s, "`:b.bin 1: 0x0102; read1 `:b.bin"), "0x0102");
    eval(&mut db, &mut s, "h:hopen `:d.txt; h \"ab\"; neg[h] (\"cc\";\"dd\"); h 0x0a; hclose h");
    assert_eq!(host.fs.contents(Path::new("/d.txt")), Some(b"abcc\ndd\n\n".to_vec()));
    assert_eq!(shown(&mut db, &mut s, "hdel `:b.bin"), "`:b.bin");
    assert_eq!(shown(&mut db, &mut s, "-3!key `:b.bin"), "\"()\"");
    eval(&mut db, &mut s, "`:dir/x set 1");
    let full = db.evaluate(&mut s, "hdel `:dir").unwrap_err();
    assert_eq!(full.text(), "dir. OS reports: Directory not empty");
    assert_eq!(shown(&mut db, &mut s, "hdel `:dir/x; hdel `:dir"), "`:dir");
    assert_eq!(shown(&mut db, &mut s, "hsym `a`:b"), "`:a`:b");
    // `\cd` moves where relative names resolve; the shell is the host's.
    eval(&mut db, &mut s, "`:sub/v set 5");
    eval(&mut db, &mut s, "system\"cd sub\"");
    assert_eq!(shown(&mut db, &mut s, "get `:v"), "5");
    assert_eq!(shown(&mut db, &mut s, "-3!system\"echo hi\""), "\"()\"");
    assert_eq!(host.commands(), ["echo hi"]);
}

#[test]
fn backup_on_a_backend_without_directory_handles_respects_an_open_destination() {
    let (_, mut source, mut session) = fresh();
    let (_, mut destination, _) = fresh();
    let remote = SimFs::new();
    for db in [&mut source, &mut destination] {
        let backend = Counted {
            inner: remote.clone(),
            closes: Arc::new(AtomicUsize::new(0)),
            drops: Arc::new(AtomicUsize::new(0)),
            fail_stat: None,
        };
        db.mount("mem://", Box::new(backend)).unwrap();
    }
    remote.create_dir(Path::new("/mem:/backup"));
    source.open_log(Path::new("/main.log"), krustdb_engine::LogSync::Durable).unwrap();
    eval(&mut source, &mut session, "counter:1");
    source.backup_log(Path::new("mem://backup")).unwrap();
    destination.open_log(Path::new("mem://backup/main.log"), krustdb_engine::LogSync::Durable).unwrap();
    eval(&mut source, &mut session, "counter:2");
    let err = source.backup_log(Path::new("mem://backup")).unwrap_err();
    assert!(err.text().contains("open by another writer"), "{err}");
    drop(destination);
    source.backup_log(Path::new("mem://backup")).unwrap();
}

#[test]
fn unknown_handles_and_missing_scripts_report_the_failing_operation() {
    let mut db = krustdb_engine::Database::new();
    let mut session = db.console_session();
    for (q, message) in [("hclose 0", "domain"), ("99999 within[1 10]", "domain"),
                         ("hclose 99999","close. OS reports: Bad file descriptor"),
                         ("99999 \"query\"","Cannot write to handle 99999. OS reports: Bad file descriptor")] {
        assert_eq!(db.evaluate(&mut session, q).unwrap_err().text(), message);
    }
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("missing.q");
    let err = db.evaluate(&mut session, &format!("\\l {}",script.display())).unwrap_err();
    assert!(err.text().starts_with(&format!("{}. OS reports: ",script.display())));
}
