use krustdb_engine::{Column, Value, storage::{load_value, save_value}};
use std::{fs, io::Read, path::Path, process::{Command, Output}};

// Independent fixtures from db_tests/cases/25-files-io.qt ("read1").
const ATOM: [u8; 11] = [0xff, 0x01, 0xf9, 42, 0, 0, 0, 0, 0, 0, 0];
const VECTOR: [u8; 32] = [
    0xfe, 0x20, 0x07, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    4, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0,
];

fn cli(dir: &Path, expr: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", expr]).current_dir(dir).output().unwrap()
}

#[test]
fn different_processes_write_and_read_native_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("value");
    for (expr, bytes) in [("42", ATOM.as_slice()), ("4 5", VECTOR.as_slice())] {
        let writer = cli(dir.path(), &format!("`:value set {expr}"));
        assert!(writer.status.success(), "{}", String::from_utf8_lossy(&writer.stderr));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let reader = cli(dir.path(), "get `:value");
        assert!(reader.status.success(), "{}", String::from_utf8_lossy(&reader.stderr));
        assert_eq!(reader.stdout, format!("{expr}\n").as_bytes());
    }
}

#[test]
fn fixtures_decode_without_our_writer_and_preserve_cardinality() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture");
    for (bytes, value) in [
        (ATOM.as_slice(), Value::Long(42)),
        (VECTOR.as_slice(), Value::Vector(Column::Longs(vec![4, 5].into()))),
        (&VECTOR[..24], Value::Vector(Column::Longs(vec![4].into()))),
        (&VECTOR[..16], Value::Vector(Column::Longs(vec![].into()))),
    ] {
        fs::write(&path, bytes).unwrap();
        assert_eq!(load_value(&path).unwrap(), value);
        save_value(&path, &value).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    fs::write(&path, [0xff, 0, 0xf9, 0, 0, 0, 0, 0, 0, 0, 42]).unwrap();
    assert_eq!(load_value(&path).unwrap(), Value::Long(42));
}

#[test]
fn malformed_or_truncated_files_fail_through_library_and_cli() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture");
    for bytes in [&ATOM[..10], &VECTOR[..31], &VECTOR[..15], &[0xff, 2, 0xf9], &[1, 2, 3]] {
        fs::write(&path, bytes).unwrap();
        assert!(load_value(&path).is_err());
        let outcome = cli(dir.path(), "get `:fixture");
        assert!(!outcome.status.success());
        assert!(outcome.stdout.is_empty());
        assert!(!outcome.stderr.is_empty());
    }
}

#[test]
fn an_existing_reader_finishes_on_the_old_generation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prices");
    save_value(&path, &Value::Long(42)).unwrap();
    let mut held = fs::File::open(&path).unwrap();
    save_value(&path, &Value::Vector(Column::Longs(vec![4, 5].into()))).unwrap();
    let mut old = Vec::new();
    held.read_to_end(&mut old).unwrap();
    assert_eq!(old, ATOM);
    assert_eq!(fs::read(&path).unwrap(), VECTOR);
}

#[test]
fn fsn_pins_the_original_generation_during_its_callback() {
    use krustdb_engine::{Database,Session,TestHost,Value};
    let mut db=Database::with_host(Box::new(TestHost::default()));
    let mut s=Session::default();
    db.evaluate(&mut s,r#"`:input 0:("aa";"bb";"cc"); rows:()"#).unwrap();
    let bytes=db.evaluate(&mut s,r#".Q.fsn[{rows::rows,x;`:input 0:enlist "replacement"};`:input;3]"#).unwrap();
    assert_eq!(bytes,Value::Long(9));
    assert_eq!(db.evaluate(&mut s,r#"rows~("aa";"bb";"cc")"#).unwrap(),Value::Bool(true));
}

#[test]
fn partition_paths_preserve_symbol_bytes_and_component_order() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    assert_eq!(db.evaluate(&mut s,".Q.par[`:db;2020.01.01;`trade]").unwrap().to_string(),"`:db/2020.01.01/trade");
    assert_eq!(db.evaluate(&mut s,".Q.dd[`app;`x`y]").unwrap().to_string(),"`app.x.y");
    assert_eq!(db.evaluate(&mut s,".Q.dd[`:db;`$\"c\"$0xff]").unwrap(),
               krustdb_engine::Value::Symbol(krustdb_engine::Sym::from_bytes(b":db/\xff")));
}

#[cfg(unix)]
#[test]
fn fifo_stream_calls_back_with_complete_records_across_short_reads() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let pipe = dir.path().join("feed");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let writer = std::thread::spawn(move || {
        let mut f = fs::OpenOptions::new().write(true).open(pipe).unwrap();
        for part in [b"ab".as_slice(), b"c\r\n\n1234567\n", b"tail"] { f.write_all(part).unwrap(); }
    });
    let out = cli(dir.path(), r#"r:();.Q.fpn[{r::r,x};`:feed;2];r~("abc";"";"1234567";"tail")"#);
    writer.join().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, b"1b\n");
    fs::write(dir.path().join("file"), b"a\nb\n").unwrap();
    let out = cli(dir.path(), r#"r:();.Q.fps[{r::r,x};`:file];(type .Q.fps;count r)"#);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8(out.stdout).unwrap().contains("104"));
}

#[test]
fn fifo_handle_preserves_cursor_and_eof_through_mounts() {
    use krustdb_engine::{Database, Session, TestHost};
    let mut db = Database::with_host(Box::new(TestHost::default()));
    let mut s = Session::default();
    let evaluate = |db: &mut Database, s: &mut Session, text: &str| db.evaluate(s, text).unwrap();
    evaluate(&mut db, &mut s, r#"`:feed 1: 0x010203;h:hopen `$":fifo://feed""#);
    for expr in ["(read1 (h;0))~0x", "(read1 (h;2))~0x0102", "(read1 h)~enlist 0x03", "(read1 h)~0x"] {
        assert_eq!(evaluate(&mut db, &mut s, expr), Value::Bool(true), "{expr}");
    }
    assert!(db.evaluate(&mut s,"h 0xff").is_err());
    evaluate(&mut db, &mut s, "hclose h");
    assert!(db.evaluate(&mut s,"read1 h").is_err());
}
