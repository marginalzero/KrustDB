//! Section 6: historical storage, splayed tables and symbols.
mod qpath;

use krustdb_engine::{
    Database, ErrorKind, FilePolicy, Session, TestHost, Value,
    fs::{Fault, FileSystem},
};
use std::{path::Path, process::{Command, Stdio}};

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
fn splayed_tables_need_enumerated_symbols_and_keep_attributes() {
    let (host, mut db, mut s) = fresh();
    assert_eq!(db.evaluate(&mut s, "`:t/ set ([]a:1 2;b:`x`y)").unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(db.evaluate(&mut s, "`:kt/ set ([k:1 2]v:3 4)").unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]a:`s#1 2 3;b:`x`y`x)]"), "`:t/");
    assert_eq!(shown(&mut db, &mut s, "key `:t"), "`s#`.d`a`b");
    assert_eq!(shown(&mut db, &mut s, "get `:sym"), "`x`y");
    assert_eq!(shown(&mut db, &mut s, "attr get[`:t/]`a"), "`s");
    assert_eq!(shown(&mut db, &mut s, "type get[`:t/]`b"), "20h");
    // Appending and amending in place.
    assert_eq!(shown(&mut db, &mut s, "`:t/ upsert .Q.en[`:.;([]a:enlist 4;b:enlist`z)]"), "`:t/");
    assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "4");
    assert_eq!(db.evaluate(&mut s, "`:t/ upsert ([]a:enlist 5;b:enlist`w)").unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "@[`:t/;`a;neg]"), "`:t/");
    assert_eq!(shown(&mut db, &mut s, "get `:t/a"), "-1 -2 -3 -4");
    assert_eq!(shown(&mut db, &mut s, "@[`:t/;`c;:;til 4]"), "`:t/");
    assert_eq!(shown(&mut db, &mut s, "get `:t/c"), "0 1 2 3");
    assert_eq!(shown(&mut db, &mut s, "cols get `:t/"), "`a`b");
    assert_eq!(shown(&mut db, &mut s, "`:t/.d set `c`a`b;cols get `:t/"), "`c`a`b");
    // Columns of different lengths cannot be read as one table.
    host.fs.overwrite(Path::new("/t/c"), &[0xfe, 0x20, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(db.evaluate(&mut s, "select from get `:t/").unwrap_err().kind(), ErrorKind::Length);
}

#[test]
fn concurrent_writers_agree_on_each_symbols_position() {
    let dir = tempfile::tempdir().unwrap();
    let run = |expr: String| Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", &expr]).current_dir(dir.path())
        .stdout(Stdio::null()).spawn().unwrap();
    // Eight processes race to add the same new symbols.
    let racers: Vec<_> = (0..8).map(|i| run(format!(".Q.en[`:db;([]s:`shared`also`own{i})]"))).collect();
    for mut racer in racers {
        assert!(racer.wait().unwrap().success());
    }
    let read = |expr: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_krustdb")).args(["-e", expr]).current_dir(dir.path()).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let domain = read("get `:db/sym");
    let names: Vec<&str> = domain.split('`').filter(|n| !n.is_empty()).collect();
    for name in ["shared", "also"] {
        assert_eq!(names.iter().filter(|n| **n == name).count(), 1, "{domain}");
    }
    assert_eq!(names.len(), 2 + 8, "{domain}");
    // A later symbol is appended; every earlier one keeps its index.
    assert!(run(".Q.en[`:db;([]s:enlist`late)]".into()).wait().unwrap().success());
    let grown = read("get `:db/sym");
    assert!(grown.starts_with(&domain) && grown.ends_with("`late"), "{domain} -> {grown}");
}

#[test]
fn repeated_enumeration_reuses_only_a_successfully_synced_file() {
    let (host, mut db, mut s) = fresh();
    let same = ".Q.en[`:.;([]s:`a`b)]";
    let append = ".Q.en[`:.;([]s:`a`c)]";
    eval(&mut db, &mut s, same);
    host.fs.fail_next(Fault::SyncFile);
    eval(&mut db, &mut s, same);
    assert!(db.evaluate(&mut s, append).is_err());
    assert_eq!(shown(&mut db, &mut s, "sym"), "`a`b");
    host.fs.fail_next(Fault::SyncFile);
    assert!(db.evaluate(&mut s, same).is_err());
    eval(&mut db, &mut s, append);
    host.fs.crash();
    let mut reader = Database::with_host(Box::new(host));
    assert_eq!(shown(&mut reader, &mut s, "get `:sym"), "`a`b`c");
}

#[test]
fn enumeration_syncs_after_change_repair_or_uncertain_identity() {
    use krustdb_engine::fs::{OpenMode, publish};

    for reason in [
        "append",
        "repair",
        "replaced",
        "rewritten",
        "unknown",
        "read error",
    ] {
        let (mut host, mut db, mut s) = fresh();
        let same = ".Q.en[`:.;([]s:`a`b)]";
        eval(&mut db, &mut s, same);
        let path = Path::new("/sym");
        let old = host.fs.contents(path).unwrap();
        match reason {
            "append" => host.fs.overwrite(path, &[old.as_slice(), b"c\0"].concat()),
            "repair" => host.fs.overwrite(path, &[old.as_slice(), b"torn"].concat()),
            "replaced" => publish(&mut host.fs, path, &old).unwrap(),
            "rewritten" => {
                let fd = host.fs.open(path, OpenMode::ReadWrite).unwrap();
                let mut other = old.clone();
                other[8] = b'x';
                host.fs.overwrite(path, &other);
                host.fs.sync_file(fd).unwrap();
                host.fs.close(fd).unwrap();
                host.fs.overwrite(path, &old);
            }
            "unknown" => host.fs.fail_next(Fault::DescriptorIdentity),
            "read error" => {
                host.fs.fail_next(Fault::Read);
                assert!(db.evaluate(&mut s, same).is_err());
            }
            _ => unreachable!(),
        }
        host.fs.fail_next(Fault::SyncFile);
        assert!(db.evaluate(&mut s, same).is_err(), "{reason}");
        assert_eq!(shown(&mut db, &mut s, "sym"), "`a`b");
        eval(&mut db, &mut s, same);
        let expected = host.fs.contents(path).unwrap();
        host.fs.crash();
        assert_eq!(host.fs.contents(path).unwrap(), expected, "{reason}");
    }
}

#[test]
fn empty_enum_column_reopens_after_a_crash() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]s:0#`a)]");
    drop(db);
    host.fs.crash();
    let mut reader = Database::with_host(Box::new(host));
    let mut session = Session::default();
    assert_eq!(
        eval(&mut reader, &mut session, "count exec s from get `:t/"),
        Value::Long(0)
    );
    assert_eq!(
        eval(&mut reader, &mut session, "count get `:sym"),
        Value::Long(0)
    );
}

#[test]
fn enumeration_repairs_only_an_incomplete_appended_name() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, ".Q.en[`:db;([]s:`a`b)]");
    let path = Path::new("/db/sym");
    let mut bytes = host.fs.contents(path).unwrap();
    bytes[4..8].copy_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(b"more\0\xff\0cut");
    host.fs.overwrite(path, &bytes);
    assert!(db.evaluate(&mut s, "get `:db/sym").is_err());
    eval(&mut db, &mut s, ".Q.en[`:db;([]s:`more`new)]");
    bytes.truncate(bytes.len() - 3);
    bytes.extend_from_slice(b"new\0");
    assert_eq!(host.fs.contents(path).unwrap(), bytes);
    bytes[4..8].copy_from_slice(&6u32.to_le_bytes());
    host.fs.overwrite(path, &bytes);
    assert!(db.evaluate(&mut s, ".Q.en[`:db;([]s:`a`other)]").is_err());
    assert_eq!(host.fs.contents(path).unwrap(), bytes);
}

#[test]
fn enumeration_uses_key_order_and_existing_duplicate_positions() {
    let (_, mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "`:sym set `a`old`a;dom:`b`c`a`;v:`dom$`c`a`b`;t:([k:`b`a`d`a]e:v;p:0 1 2 3);u:.Q.en[`:.;t]",
    );
    assert_eq!(shown(&mut db, &mut s, "sym"), "`a`old`a`b`d`c`");
    assert_eq!(shown(&mut db, &mut s, "`long$(key u)`k"), "3 2 4 2");
    assert_eq!(shown(&mut db, &mut s, "`long$(value u)`e"), "5 2 3 6");
    assert_eq!(shown(&mut db, &mut s, "(value u)`p"), "0 1 2 3");
    assert_eq!(shown(&mut db, &mut s, "(value v)~value (value u)`e"), "1b");
}

#[test]
fn copying_between_databases_resolves_spellings_in_the_destination() {
    let (_host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "a:.Q.en[`:one;([]s:`p`q`p)]");
    eval(&mut db, &mut s, ".Q.en[`:two;([]s:enlist`q)]");
    eval(&mut db, &mut s, "`:two/t/ set .Q.en[`:two;a]");
    assert_eq!(shown(&mut db, &mut s, "get `:two/sym"), "`q`p");
    assert_eq!(shown(&mut db, &mut s, "`$string exec s from get `:two/t/"), "`p`q`p");
}

#[test]
fn partitions_sort_by_value_and_segments_keep_their_order() {
    let (_host, mut db, mut s) = fresh();
    for (dir, value) in [("idb", "10"), ("idb", "2"), ("idb", "1")] {
        eval(&mut db, &mut s, &format!("`:{dir}/{value}/t/ set ([]v:enlist {value})"));
    }
    eval(&mut db, &mut s, "\\l /idb");
    assert_eq!(shown(&mut db, &mut s, ".Q.pf"), "`int");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "1 2 10");
    for month in ["2020.10", "2020.02"] {
        eval(&mut db, &mut s, &format!(".Q.dpft[`:/mdb;{month}m;`s;`t set ([]s:enlist`a;v:enlist 1)]"));
    }
    eval(&mut db, &mut s, "\\l /mdb");
    assert_eq!(shown(&mut db, &mut s, ".Q.pv"), "2020.02 2020.10m");
    eval(&mut db, &mut s, "`:/ydb/2021/t/ set ([]v:enlist 21); `:/ydb/2020/t/ set ([]v:enlist 20)");
    eval(&mut db, &mut s, "\\l /ydb");
    assert_eq!((shown(&mut db, &mut s, ".Q.pf"), shown(&mut db, &mut s, "exec v from t")), ("`year".into(), "20 21".into()));
    // Two segments both hold 2020.01.01: rows come in segment order.
    eval(&mut db, &mut s, "`:/seg2/2020.01.01/t/ set ([]v:enlist 2); `:/seg1/2020.01.01/t/ set ([]v:enlist 1)");
    eval(&mut db, &mut s, "`:/seg1/2020.01.02/t/ set ([]v:enlist 3)");
    eval(&mut db, &mut s, "`:/sdb/par.txt 0: (\"/seg1\";\"/seg2\")");
    eval(&mut db, &mut s, "\\l /sdb");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, ".Q.u"), "0b");
}

#[test]
fn missing_partition_tables_fail_until_chk_fills_them() {
    let (_host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, ".Q.dpft[`:/db;2020.01.01;`s;`t1 set ([]s:`a`b;v:1 2)]");
    eval(&mut db, &mut s, ".Q.dpft[`:/db;2020.01.02;`s;`t2 set ([]s:enlist`a;w:enlist 3)]");
    eval(&mut db, &mut s, "\\l /db");
    let missing = db.evaluate(&mut s, "select from t2").unwrap_err();
    assert_eq!(missing.text(), "./2020.01.01/t2/s. OS reports: No such file or directory");
    assert_eq!(shown(&mut db, &mut s, "count each .Q.chk[`:.]"), "1 1");
    eval(&mut db, &mut s, "\\l .");
    assert_eq!(shown(&mut db, &mut s, "count select from t2"), "1");
    assert_eq!(shown(&mut db, &mut s, "count select from t1"), "2");
    // An empty selection keeps the stored types.
    assert_eq!(shown(&mut db, &mut s, "type each value flip select from t1 where date=2020.01.05"), "14 20 7h");
}

/// Replace a partition with the `nth` matching operation failing, then
/// reopen: the table is wholly the old or wholly the new one, and nothing
/// staged is left behind.
fn replace_with_fault(fault: Fault, nth: usize) -> Option<String> {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, ".Q.dpft[`:/db;2020.01.01;`s;`t set ([]s:`a`b;v:1 2)]");
    host.fs.fail_nth(fault, nth);
    let replaced = db.evaluate(&mut s, ".Q.dpft[`:/db;2020.01.01;`s;`t set ([]s:`a`b`c;v:3 4 5)]");
    let (mut reopened, mut s) = (Database::with_host(Box::new(host.clone())), Session::default());
    reopened.open_database(Path::new("/db")).unwrap();
    let values = shown(&mut reopened, &mut s, "exec v from t");
    assert!(values == "1 2" || values == "3 4 5", "{fault:?} #{nth}: {values}");
    if replaced.is_ok() {
        assert_eq!(values, "3 4 5", "{fault:?} #{nth}: a reported success is the new generation");
    }
    let leftovers: Vec<String> = host.fs.clone().list(Path::new("/db/2020.01.01")).unwrap();
    assert_eq!(leftovers, ["t"], "{fault:?} #{nth}");
    replaced.err().map(|e| e.to_string())
}

#[test]
fn an_interrupted_replacement_leaves_a_coherent_generation() {
    // Fail each rename, removal, sync and write of the replacement in turn.
    for fault in [Fault::Rename, Fault::RenameNew, Fault::Remove, Fault::SyncDir, Fault::SyncFile, Fault::Write { accept: 3 }] {
        let mut failures = 0;
        for nth in 0..12 {
            if replace_with_fault(fault, nth).is_some() {
                failures += 1;
            }
        }
        assert!(failures > 0, "{fault:?} never interrupted the replacement");
    }
}

#[test]
fn a_mapped_column_outlives_its_database_and_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t");
    let mut db = Database::new();
    let mut s = Session::default();
    eval(&mut db, &mut s, &format!("{} set ([]a:1 2 3)", qpath::symbol(&path, "/")));
    let column = eval(&mut db, &mut s, &format!("get {}", qpath::symbol(&path, "/a")));
    drop(db);
    std::fs::remove_dir_all(&path).unwrap();
    assert_eq!(column.to_string(), "1 2 3");
}

#[test]
fn a_table_whose_first_column_is_a_symbol_file_counts_its_rows() {
    // A symbol file in the first column needs its own row-count logic.
    let (_host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/t/.d set `s`v; `:/db/t/s set `a`b; `:/db/t/v set 1 2");
    eval(&mut db, &mut s, "`:/db/e/.d set `s`v; `:/db/e/s set `symbol$(); `:/db/e/v set `long$()");
    eval(&mut db, &mut s, "\\l /db");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "1 2");
    assert_eq!(shown(&mut db, &mut s, "count t"), "2");
    assert_eq!(shown(&mut db, &mut s, "count e"), "0");
    // Enumerated and fixed-width first columns count from their headers.
    eval(&mut db, &mut s, ".Q.dpft[`:/p;2020.01.01;`s;`x set ([]s:`a`b`a;v:1 2 3)]");
    eval(&mut db, &mut s, ".Q.dpft[`:/p;2020.01.02;`s;`x set ([]s:enlist`c;v:enlist 4)]");
    eval(&mut db, &mut s, "\\l /p");
    assert_eq!(shown(&mut db, &mut s, "count x"), "4");
    assert_eq!(shown(&mut db, &mut s, ".Q.pn`x"), "3 1");
}

#[test]
fn hdb_view_limits_queries_and_counts_and_can_be_reset() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db,&mut s,"`:/db/2020.01.01/t/ set ([]v:enlist 1); `:/db/2020.01.02/t/ set ([]v:2 3)");
    eval(&mut db,&mut s,"\\l /db");
    eval(&mut db,&mut s,"alias:t; n::count t");
    assert_eq!(shown(&mut db,&mut s,"n"),"3");
    eval(&mut db,&mut s,".Q.view 2020.01.02");
    assert_eq!(shown(&mut db,&mut s,"exec v from alias"),"2 3");
    assert_eq!(shown(&mut db,&mut s,"n"),"2");
    assert_eq!(shown(&mut db,&mut s,"count .Q.PV"),"2");
    assert_eq!(shown(&mut db,&mut s,"count .Q.pv"),"1");
    assert_eq!(db.evaluate(&mut s,".Q.view 1999.01.01").unwrap_err().text(),"invalid partition filter");
    assert_eq!(shown(&mut db,&mut s,"count t"),"2");
    eval(&mut db,&mut s,".Q.view[]");
    assert_eq!(shown(&mut db,&mut s,"exec v from t"),"1 2 3");
}

#[test]
fn hdb_ordinals_preserve_order_duplicates_and_active_view() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db,&mut s,"`:/db/2020.01.01/t/ set ([]v:enlist 1); `:/db/2020.01.02/t/ set ([]v:2 3)");
    eval(&mut db,&mut s,"\\l /db");
    assert_eq!(shown(&mut db,&mut s,".Q.cn t"),"1 2");
    assert_eq!(shown(&mut db,&mut s,"exec v from .Q.ind[t;2 0 2 1]"),"3 1 3 2");
    eval(&mut db,&mut s,".Q.view 2020.01.02");
    assert_eq!(shown(&mut db,&mut s,"exec v from .Q.ind[t;1 0]"),"3 2");
    assert_eq!(shown(&mut db,&mut s,"count .Q.ind[t;`long$()]"),"0");
    assert_eq!(db.evaluate(&mut s,".Q.cn ([]v:1 2)").unwrap_err().text(),"pn");
}

#[test]
fn hdb_virtual_missing_parts_use_typed_prototypes_and_keep_real_errors() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db,&mut s,"`:/db/2020.01.01/other/ set ([]v:enlist 0); `:/db/2020.01.02/t/ set ([]v:2 3)");
    eval(&mut db,&mut s,"\\l /db");
    assert!(db.evaluate(&mut s,"count t").is_err());
    eval(&mut db,&mut s,".Q.bv[`]");
    assert_eq!(shown(&mut db,&mut s,".Q.cn other"),"1 0");
    assert!(db.evaluate(&mut s,"count t").is_err());
    eval(&mut db,&mut s,".Q.bv[]");
    assert_eq!(shown(&mut db,&mut s,".Q.cn t"),"0 2");
    assert_eq!(shown(&mut db,&mut s,"exec v from t"),"2 3");
    eval(&mut db,&mut s,".Q.view 2020.01.01");
    assert_eq!(shown(&mut db,&mut s,"type exec v from t"),"7h");
    assert_eq!(shown(&mut db,&mut s,"count t"),"0");
    eval(&mut db,&mut s,"\\l /db");
    assert!(db.evaluate(&mut s,".Q.vp").is_err());
    assert!(db.evaluate(&mut s,"count t").is_err());
}

#[test]
fn latest_partition_determines_loaded_names_and_preserves_older_in_memory_tables() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "older:([]v:enlist 42); `:/db/0/older/ set ([]v:enlist 101); `:/db/1/current/ set ([]v:enlist 7)");
    eval(&mut db, &mut s, "\\l /db");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from older"), "42");
    assert_eq!(shown(&mut db, &mut s, "`older in .Q.pt"), "0b");
    eval(&mut db, &mut s, ".Q.bv[`]");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from older"), "42");
    eval(&mut db, &mut s, "delete older from `.");
    eval(&mut db, &mut s, ".Q.bv[`]");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from older"), "101");
    assert_eq!(shown(&mut db, &mut s, "`older in .Q.pt"), "1b");
    eval(&mut db, &mut s, "\\l /db");
    assert!(db.evaluate(&mut s, "older").is_err());
}

#[test]
fn retained_partition_columns_refresh_atomically_and_release_on_reload() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/2020.01.01/t/ set ([]v:1 2);`:/db/2020.01.02/t/ set ([]v:3 4)");
    eval(&mut db, &mut s, "\\l /db");
    eval(&mut db, &mut s, ".Q.MAP[]");
    eval(&mut db, &mut s, "`:/db/2020.01.01/t/ set ([]v:enlist 42)");
    let path = Path::new("/db/2020.01.02/t/v");
    host.fs.overwrite(path, b"broken");
    assert!(db.evaluate(&mut s, ".Q.MAP[]").is_err());
    assert_eq!(shown(&mut db, &mut s, "count t"), "4");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "1 2 3 4");
    assert_eq!(shown(&mut db, &mut s, "exec v from .Q.ind[t;3 0]"), "4 1");
    assert_eq!(shown(&mut db, &mut s, "exec sum v from t"), "10");
    eval(&mut db, &mut s, "`:/db/2020.01.02/t/ set ([]v:enlist 8)");
    eval(&mut db, &mut s, ".Q.MAP[]");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "42 8");
    eval(&mut db, &mut s, "`:/db/2020.01.02/t/ set ([]v:enlist 9)");
    eval(&mut db, &mut s, "\\l /db");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "42 9");
}

#[test]
fn fixed_record_import_chunks_transform_and_publish_one_complete_result() {
    let (host, mut db, mut s) = fresh();
    krustdb_engine::fs::publish(&mut host.fs.clone(), Path::new("/ticks"), b"#a01b02a03!").unwrap();
    eval(&mut db, &mut s, ".Q.M:1");
    eval(&mut db, &mut s, r#"d:(`:/db;2020.01.01;`t);src:(`:/ticks;1;-1);spec:("SJ";1 2);calls:0"#);
    eval(&mut db, &mut s, ".Q.dsftg[d;src;`s`v;spec;{calls+::1;update v:2*v from x}]");
    assert_eq!(shown(&mut db, &mut s, "calls"), "3");
    eval(&mut db, &mut s, "\\l /db");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "2 4 6");
    assert_eq!(shown(&mut db, &mut s, "exec distinct value s from t"), "`a`b");
    assert!(db.evaluate(&mut s, ".Q.dsftg[d;src;`s`v;spec;{if[2=first x`v;'`stop];x}]").is_err());
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "2 4 6");
    eval(&mut db, &mut s, ".Q.dsftg[d;(`:/ticks;4;3);`s`v;spec;{x}]");
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "2 4 6 2");
    assert!(db.evaluate(&mut s, ".Q.dsftg[d;(`:/ticks;1;2);`s`v;spec;{x}]").is_err());
    assert_eq!(shown(&mut db, &mut s, "count t"), "4");
}

#[test]
fn segment_routing_shares_the_catalog_domain_and_fills_each_partition_once() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, r#"`:/root/par.txt 0: ("left";"right")"#);
    eval(&mut db, &mut s, ".Q.dpft[`:/root;2000.01.01;`s;`a set ([]s:enlist `x;v:enlist 17)]");
    eval(&mut db, &mut s, ".Q.dpft[`:/root;2000.01.02;`s;`b set ([]s:enlist `y;v:enlist 99)]");
    assert_eq!(shown(&mut db, &mut s, ".Q.par[`:/root;2000.01.02;`b]"), "`:/root/right/2000.01.02/b");
    assert_eq!(shown(&mut db, &mut s, "count each .Q.chk[`:/root]"), "1 1");
    assert_eq!(shown(&mut db, &mut s, "count each .Q.chk[`:/root]"), "0 0");
    db.open_database(Path::new("/root")).unwrap();
    assert_eq!(shown(&mut db, &mut s, "sum exec v from a"), "17");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from b"), "99");
    assert_eq!(shown(&mut db, &mut s, ".Q.P"), "`:left`:right");
    assert_eq!(shown(&mut db, &mut s, "get `:/root/sym"), "`x`y");
    eval(&mut db, &mut s, "`:/other/0/c/ set ([]v:enlist 1)");
    db.open_database(Path::new("/other")).unwrap();
    assert!(db.evaluate(&mut s, ".Q.P").is_err());
}

#[test]
fn retained_tables_keep_their_database_across_directory_and_catalog_changes() {
    let (_, mut db, mut s) = fresh();
    for (dir, n) in [("one", 17), ("two", 42)] {
        eval(&mut db, &mut s, &format!("`:/{dir}/flat/ set ([]v:enlist {n});`:/{dir}/0/t/ set ([]v:enlist {n})"));
    }
    eval(&mut db, &mut s, "\\l /one");
    eval(&mut db, &mut s, "savedtable:t; flatprior:get `:flat/");
    eval(&mut db, &mut s, "\\cd /two");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from savedtable"), "17");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from flatprior"), "17");
    eval(&mut db, &mut s, "\\l .");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from t"), "42");
    assert_eq!(shown(&mut db, &mut s, "sum exec v from savedtable"), "17");
}

#[test]
fn directory_loading_controls_scripts_namespace_cwd_and_failed_publication() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/example/t/ set ([]v:enlist 21)");
    eval(&mut db, &mut s, r#"`:/example/start.q 0: enlist "answer:2*sum exec v from t""#);
    eval(&mut db, &mut s, ".Q.lo[`:/example;0;0]");
    assert!(db.evaluate(&mut s, "answer").is_err());
    assert_eq!(shown(&mut db, &mut s, "\\cd"), ",\"/\"");
    eval(&mut db, &mut s, "\\d .test");
    eval(&mut db, &mut s, ".Q.l `:/example");
    assert_eq!(s.namespace(), ".test");
    eval(&mut db, &mut s, "\\d .");
    assert_eq!(shown(&mut db, &mut s, "answer"), "42");
    assert_eq!(shown(&mut db, &mut s, "\\cd"), "\"/example\"");
    eval(&mut db, &mut s, r#"`:/bad/fail.q 0: ("answer:0";"absentglobal")"#);
    let generation = db.generation();
    assert!(db.evaluate(&mut s, "\\l /bad").is_err());
    assert_eq!(db.generation(), generation);
    assert_eq!(shown(&mut db, &mut s, "answer"), "42");
    assert_eq!(shown(&mut db, &mut s, "\\cd"), "\"/example\"");
}

#[test]
fn table_introspection_distinguishes_storage_and_resolves_named_tables() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/0/t/ set ([]v:enlist 17);`:/db/1/t/ set ([]v:41 42)");
    eval(&mut db, &mut s, "\\l /db");
    for (expr, expected) in [
        (".Q.qp 1", "0"), (".Q.qt t", "1b"), (".Q.qp t", "1b"), (".Q.qt 1", "0b"),
        ("(.Q.V t)`v", "41 42"), ("(.Q.V t)`int", "0 1"), ("sum exec v from .Q.v `t", "100"),
    ] { assert_eq!(shown(&mut db, &mut s, expr), expected, "{expr}"); }
    eval(&mut db, &mut s,".Q.view enlist 0");
    assert_eq!(shown(&mut db, &mut s, "(.Q.V t)`v"), ",17");
}

#[test]
fn partitioned_delete_rejects_rows_and_columns_before_evaluating_predicates() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, ".Q.dpft[`:hist;2020.01.01;`s;`trade set ([]s:`a`b;px:3 4)]");
    eval(&mut db, &mut s, "system\"l hist\"");
    eval(&mut db, &mut s, "calls:0; pred:{calls+::1;x>0}");
    for query in ["delete from trade where pred px", "delete px from `trade", "![`trade;();0b;enlist `px]"] {
        assert_eq!(db.evaluate(&mut s, query).unwrap_err().to_string(), "par", "{query}");
    }
    assert_eq!(eval(&mut db, &mut s, "calls"), Value::Long(0));
    assert_eq!(eval(&mut db, &mut s, "exec sum px from trade"), Value::Long(7));
}

#[test]
fn aggregate_by_partition_preserves_q_key_metadata_and_ordinal_counts() {
    let (_, mut db, mut s) = fresh();
    for q in [".Q.dpft[`:h;2020.01.01;`s;`t set ([]s:`a`b;v:1 2)]",
              ".Q.dpft[`:h;2020.01.02;`s;`t set ([]s:enlist `a;v:enlist 5)]", "system\"l h\""] {
        eval(&mut db, &mut s, q);
    }
    assert_eq!(shown(&mut db, &mut s, "g:select sum v by date from t; (attr key g;attr (key g)`date)"), "``");
    assert_eq!(shown(&mut db, &mut s, "(value g)`v"), "3 5");
    assert_eq!(shown(&mut db, &mut s, "c:select count i by date from t; (attr key c;attr (key c)`date)"), "`s`s");
    assert_eq!(shown(&mut db, &mut s, "(value c)`x"), "2 1");
}

#[test]
fn enumeration_projection_round_trips_and_uses_the_default_domain() {
    let host = TestHost::default();
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    assert_eq!(eval(&mut db, &mut s, "type .Q.en"), Value::Short(104));
    assert_eq!(eval(&mut db, &mut s, "f:-9!-8!.Q.en;type f"), Value::Short(104));
    assert_eq!(eval(&mut db, &mut s, "t:f[`:db;([]s:`a`b)];type t`s"), Value::Short(20));
    assert_eq!(eval(&mut db, &mut s, "(get `:db/sym)~`a`b"), Value::Bool(true));
}

#[test]
fn incremental_prototypes_probe_new_partitions_and_full_rebuild_rechecks_old_ones() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/0/other/ set ([]v:enlist 0);`:/db/1/t/ set ([]v:enlist 1)");
    eval(&mut db, &mut s, "\\l /db");
    eval(&mut db, &mut s, ".Q.bv[]");
    assert_eq!(shown(&mut db, &mut s, ".Q.cn t"), "0 1");
    eval(&mut db, &mut s, "`:/db/0/t/ set ([]v:enlist 10);`:/db/2/t/ set ([]v:enlist 2)");
    eval(&mut db, &mut s, "\\l /db");
    eval(&mut db, &mut s, ".Q.bvi[]");
    assert_eq!(shown(&mut db, &mut s, ".Q.cn t"), "0 1 1");
    eval(&mut db, &mut s, ".Q.bv[]");
    assert_eq!(shown(&mut db, &mut s, ".Q.cn t"), "1 1 1");
    eval(&mut db, &mut s, "`:/other/0/t/ set ([]v:1 2 3);");
    eval(&mut db, &mut s, "\\l /other");
    eval(&mut db, &mut s, ".Q.bvi[]");
    assert_eq!(shown(&mut db, &mut s, "count t"), "3");
}

#[test]
fn partition_sort_records_existing_source_order_only_after_publication() {
    let (_, mut db, mut s) = fresh();
    for (name, data) in [("ordered", "`a`b"), ("unsorted", "`b`a")] {
        eval(&mut db, &mut s, &format!("{name}:([]s:{data};v:1 2)"));
        eval(&mut db, &mut s, &format!(".Q.dpft[`:/db;0;`s;`{name}]"));
        assert_eq!(eval(&mut db, &mut s, &format!("{name}`s")),
            eval(&mut db, &mut s, if name == "ordered" { "`s#`a`b" } else { "`b`a" }));
        assert_eq!(shown(&mut db, &mut s, &format!("{name}`v")), "1 2");
    }
    eval(&mut db, &mut s, "`:/file set 0;fresh:([]s:`a`b)");
    assert!(db.evaluate(&mut s, ".Q.dpft[`:/file;0;`s;`fresh]").is_err());
    assert_eq!(shown(&mut db, &mut s, "attr fresh`s"), "`");
}

#[test]
fn q41_partition_query_errors_do_not_affect_materialized_tables() {
    let (_host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:/db/1/t/ set ([]v:1 2);`:/db/2/t/ set ([]v:3 10)");
    eval(&mut db, &mut s, "\\l /db");
    let extended_median = eval(&mut db, &mut s, "select med v from t");
    db.set_q41_partition_errors(true);
    for (query, expected) in [
        ("exec v from t", "nyi"),
        ("exec int from t", "nyi"),
        ("select m:med v from t", "part"),
        ("select m:med v by int from t", "part"),
    ] {
        assert_eq!(db.evaluate(&mut s, query).unwrap_err().text(), expected, "{query}");
    }
    assert_eq!(eval(&mut db, &mut s, "select med v from select v from t"), extended_median);
    assert_eq!(shown(&mut db, &mut s, "exec v from get `:/db/1/t/"), "1 2");
    db.set_q41_partition_errors(false);
    assert_eq!(shown(&mut db, &mut s, "exec v from t"), "1 2 3 10");
}

#[test]
fn rejected_splayed_append_preserves_row_alignment_after_restart_and_later_writes() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]a:1 2;b:`x`y)]");
    eval(&mut db, &mut s, "`:t/ upsert .Q.en[`:.;([]a:enlist 3;b:enlist`z)]");
    let err = db.evaluate(&mut s, "`:t/ upsert ([]a:enlist 4;b:enlist`w)").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Type);
    drop(db);
    host.fs.crash();
    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    assert_eq!(shown(&mut db, &mut s, "get `:t/a"), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, "`$string get `:t/b"), "`x`y`z");
    eval(&mut db, &mut s, ".[`:t/a;();,;5 6]");
    assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "5");
    eval(&mut db, &mut s, "sym:get `:sym;.[`:t/b;();,;`sym$`x`x]");
    assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "5");
    assert_eq!(shown(&mut db, &mut s, "t:get `:t/;exec a from t where b=`x"), "1 5 6");
    assert_eq!(shown(&mut db, &mut s, "exec sum a from t"), "17");
    eval(&mut db, &mut s, "@[`:t/;`a;neg]");
    assert_eq!(shown(&mut db, &mut s, "get `:t/a"), "-1 -2 -3 -5 -6");
}

#[test]
fn q41_splayed_type_error_publishes_only_the_valid_prefix() {
    let (host, mut db, mut s) = fresh();
    db.set_q41_partial_upsert(true);
    eval(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]a:1 2;b:`x`y;c:(1 2;3 4))]");
    eval(&mut db, &mut s, "`:t/note set 72");
    // A type mismatch in the first physical column has no effects.
    let bad_first = "`:t/ upsert ([]c:enlist 8 9;b:enlist`z;a:enlist 9i)";
    assert_eq!(db.evaluate(&mut s, bad_first).unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "2");
    /*
     * Incoming order differs from the stored manifest. The first stored
     * column appends, a raw symbol fails, and the nested suffix stays intact.
     */
    let bad_second = "`:t/ upsert ([]c:enlist 8 9;b:enlist`z;a:enlist 3)";
    assert_eq!(db.evaluate(&mut s, bad_second).unwrap_err().kind(), ErrorKind::Type);
    drop(db);
    host.fs.crash();
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut s = Session::default();
    db.set_q41_partial_upsert(true);
    eval(&mut db, &mut s, "t:get `:t/;done:1");
    assert_eq!(shown(&mut db, &mut s, "(t`a)~1 2 3"), "1b");
    assert_eq!(shown(&mut db, &mut s, "(t`c)~(1 2;3 4)"), "1b");
    assert_eq!(shown(&mut db, &mut s, "get `:t/note"), "72");
    assert_eq!(shown(&mut db, &mut s, "exec a from t where b=`y"), ",2");
    assert_eq!(db.evaluate(&mut s, "select b from t where a=3").unwrap_err().kind(), ErrorKind::Length);
    assert_eq!(shown(&mut db, &mut s, "null (t 2)`b"), "1b");
    assert_eq!(db.evaluate(&mut s, "select from t").unwrap_err().kind(), ErrorKind::Length);

    host.fs.fail_next(Fault::NoSpace { accept: 0 });
    assert!(db.evaluate(&mut s, bad_second).is_err());
    assert_eq!(shown(&mut db, &mut s, "t`a"), "1 2 3");
}

#[cfg(unix)]
fn small_workspace_query(setup: &str, query: &str, expected: &[u8]) {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| Command::new(env!("CARGO_BIN_EXE_krustdb"))
        .current_dir(dir.path()).args(args).output().unwrap();
    let saved = run(&["-e", setup]);
    assert!(saved.status.success(), "{}", String::from_utf8_lossy(&saved.stderr));
    let out = run(&["-w", "8", "-e", query]);
    assert!(out.status.success(), "{query}: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, expected);
}

#[cfg(unix)]
#[test]
fn enumeration_fits_without_a_symbol_copy_for_every_cell() {
    small_workspace_query(
        "`:sym set `A`B",
        "v:262144#`A`B`C`D`;count .Q.en[`:.;([]s:v;u:v)]",
        b"262144\n",
    );
}

#[cfg(unix)]
#[test]
fn enumerating_three_names_needs_no_index_of_the_whole_domain() {
    small_workspace_query(
        "`:sym set 160000#`A`B`C",
        "r:.Q.en[`:.;([]s:`A`B`C)];`long$r`s",
        b"159999 159997 159998\n",
    );
}

#[cfg(unix)]
#[test]
fn growing_a_large_domain_by_one_name_stays_in_a_small_workspace() {
    small_workspace_query(
        "`:sym set 224000#`A`B",
        "r:.Q.en[`:.;([]s:`B`C`A)];`long$r`s",
        b"223999 224000 223998\n",
    );
}

#[cfg(unix)]
#[test]
fn numeric_only_enumeration_loads_the_global_domain_once() {
    small_workspace_query(
        "`:sym set 360000#`A`B",
        "r:.Q.en[`:.;([]v:1 2)];(count r),count sym",
        b"2 360000\n",
    );
}

#[cfg(unix)]
#[test]
fn reserving_the_enum_snapshot_precedes_appending_new_names() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_krustdb"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["-e", "`:sym set 224000#`A`B"]).status.success());
    let path = dir.path().join("sym");
    let mut expected = std::fs::read(&path).unwrap();
    let query = "r:.Q.en[`:.;([]s:`B`C`A)];`long$r`s";
    let out = run(&["-w", "6", "-e", query]);
    if out.status.success() {
        assert_eq!(out.stdout, b"223999 224000 223998\n");
        expected.extend_from_slice(b"C\0");
    } else {
        assert_eq!(out.stderr, b"'wsfull\n");
    }
    let file = std::fs::read(path).unwrap();
    assert_eq!(file.len(), expected.len());
    assert!(file == expected);
}

#[cfg(unix)]
#[test]
fn reading_enum_columns_needs_only_one_owned_domain_buffer() {
    small_workspace_query(
        "dom:`A`B`C;v:`dom$`B`A`C;`:s/ set ([]e:v);`:dom set 393216#dom",
        "exec e from `:s/",
        b"`dom$`B`A`C\n",
    );
}

#[cfg(unix)]
#[test]
fn whole_splayed_sum_needs_no_row_number_vector() {
    small_workspace_query(
        "`:s/ set ([]p:til 2000000)",
        "exec sum p from `:s/",
        b"1999999000000\n",
    );
}

#[test]
fn disk_filters_validate_only_the_remaining_rows_of_partial_columns() {
    let (_, mut db, mut s) = fresh();
    db.set_q41_partial_upsert(true);
    eval(
        &mut db,
        &mut s,
        "`:t/ set ([]a:1 2;b:20 10);.[`:t/a;();,;3 4];t:get `:t/;done:1",
    );
    for (query, expected) in [
        ("exec b from t where a<3,b>0", "20 10"),
        ("exec a from t where b>0,a<4", "1 2"),
        ("exec i from t where a>1,i<2,b<20", ",1"),
        ("exec b from t where a<0,b<20", "`long$()"),
    ] {
        assert_eq!(shown(&mut db, &mut s, query), expected, "{query}");
    }
    for query in [
        "select b from t where a>0",
        "select a from t where 1b,b>0",
        "select b from t where a>1",
        "select b from t where a>3",
        "select a from t where a>1,b<20",
        "select a from t where a>3,b<20",
        "select a from t where a>b",
    ] {
        assert_eq!(
            db.evaluate(&mut s, query).unwrap_err().kind(),
            ErrorKind::Length,
            "{query}"
        );
    }
}

#[test]
fn disk_filters_keep_local_ordinals_and_stop_after_an_empty_selection() {
    let (_, mut db, mut s) = fresh();
    eval(
        &mut db,
        &mut s,
        "`:h/2020.01.01/t/ set ([]a:0 1 2;b:40 41 42);`:h/2020.01.02/t/ set ([]a:4 5 6 7;b:30 31 32 33)",
    );
    eval(&mut db, &mut s, r"\l h");
    eval(&mut db, &mut s, "calls:0;keep:{calls+::1;x>0}");
    for (query, expected) in [
        ("exec i from t where a>4,keep i,b<33", "1 2"),
        ("exec sum b from t where a>4,keep i,b<33", "63"),
        ("exec sum b from t where a>4,i>0,b<33", "63"),
    ] {
        assert_eq!(shown(&mut db, &mut s, query), expected, "{query}");
    }
    assert_eq!(eval(&mut db, &mut s, "calls"), Value::Long(2));
}

#[test]
fn disk_predicates_gather_inputs_and_keep_original_positions_after_a_mask() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:s/ set ([]a:`s#1 2 3 4;m:1011b)");
    eval(&mut db, &mut s, "seen:`missing;keep:{seen::attr x;x>0}");
    assert_eq!(
        shown(&mut db, &mut s, "exec i from `:s/ where keep a,m,i>0"),
        "2 3"
    );
    assert_eq!(shown(&mut db, &mut s, "seen"), "`");
    assert_eq!(
        shown(&mut db, &mut s, "attr (select a from `:s/ where a>0)`a"),
        "`"
    );
    assert_eq!(shown(&mut db, &mut s, "attr (select a from `:s/)`a"), "`s");
    assert_eq!(
        shown(&mut db, &mut s, "exec i from `:s/ where i>0,m"),
        "2 3"
    );
    assert_eq!(
        db.evaluate(&mut s, "exec a from `:s/ where 01b")
            .unwrap_err()
            .kind(),
        ErrorKind::Length
    );
}

#[cfg(unix)]
#[test]
fn complete_disk_masks_do_not_list_every_matching_row() {
    small_workspace_query(
        "`:s/ set ([]m:1048576#1b)",
        "count select m from `:s/ where m,1b",
        b"1048576\n",
    );
    small_workspace_query(
        "`:h/2020.01.01/t/ set ([]a:til 524288)",
        r#"system"l h";exec sum a from t where a>=0"#,
        b"137438691328\n",
    );
}

#[cfg(unix)]
#[test]
fn sparse_disk_masks_fit_without_an_identity_vector() {
    small_workspace_query(
        "`:s/ set ([]a:til 1000000;m:(til 1000000)<3)",
        "exec a from `:s/ where m",
        b"0 1 2\n",
    );
    small_workspace_query(
        "`:h/2020.01.01/t/ set ([]a:til 1000000;m:(til 1000000)<3)",
        r#"system"l h";exec sum a from t where m"#,
        b"3\n",
    );
}

#[test]
fn disk_comparisons_keep_callbacks_isolated_and_handle_partial_sources() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:s/ set ([]a:`s#1 2 3;b:10 20 30;m:101b)");
    eval(&mut db, &mut s, "seen:0;keep:{seen::-16!x;x<3}");
    assert_eq!(
        shown(&mut db, &mut s, "exec b from `:s/ where keep a"),
        "10 20"
    );
    assert_eq!(eval(&mut db, &mut s, "seen"), Value::Int(3));
    assert_eq!(
        shown(&mut db, &mut s, "exec b from `:s/ where a>=1,keep a"),
        "10 20"
    );
    assert_eq!(eval(&mut db, &mut s, "seen"), Value::Int(3));
    assert_eq!(
        shown(&mut db, &mut s, "attr (select a from `:s/ where 1b)`a"),
        "`"
    );
    for (predicate, expected) in [
        ("a<3", "10 20"),
        ("3>a", "10 20"),
        ("a>=2,m", ",30"),
        ("m,a=3", ",30"),
        ("a<>2", "10 30"),
        ("2<=a", "20 30"),
    ] {
        let query = format!("exec b from `:s/ where {predicate}");
        assert_eq!(shown(&mut db, &mut s, &query), expected, "{query}");
    }
    db.set_q41_partial_upsert(true);
    eval(
        &mut db,
        &mut s,
        "`:t/ set ([]a:1 2;b:20 10);.[`:t/a;();,;3 4]",
    );
    assert_eq!(shown(&mut db, &mut s, "exec a from `:t/ where b<20"), ",2");
    assert_eq!(
        db.evaluate(&mut s, "exec b from `:t/ where a>3")
            .unwrap_err()
            .kind(),
        ErrorKind::Length
    );
}

#[cfg(unix)]
#[test]
fn primitive_disk_comparisons_need_no_copy_of_the_mapped_operand() {
    small_workspace_query(
        "`:s/ set ([]a:til 1000000;b:til 1000000)",
        "exec a from `:s/ where b<3",
        b"0 1 2\n",
    );
    small_workspace_query(
        "`:h/2020.01.01/t/ set ([]a:til 1000000;b:til 1000000)",
        r#"system"l h";exec sum a from t where 3>b"#,
        b"3\n",
    );
}

#[test]
fn unfiltered_disk_rows_preserve_attributes_and_virtual_ordinals() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "`:s/ set ([]p:`s#1 2 3)");
    assert_eq!(shown(&mut db, &mut s, "attr (select p from `:s/)`p"), "`s");
    assert_eq!(shown(&mut db, &mut s, "exec i from `:s/"), "0 1 2");
    eval(&mut db, &mut s, "calls:0;keep:{calls+::1;x>1}");
    assert_eq!(shown(&mut db, &mut s, "exec i from `:s/ where keep p"), "1 2");
    assert_eq!(eval(&mut db, &mut s, "calls"), Value::Long(1));
    eval(&mut db, &mut s, "`:h/2020.01.01/t/ set ([]p:1 2);`:h/2020.01.02/t/ set ([]p:3 4 5)");
    eval(&mut db, &mut s, r"\l h");
    assert_eq!(shown(&mut db, &mut s, "exec i from t"), "0 1 0 1 2");
    assert_eq!(shown(&mut db, &mut s, "exec i from t where p>1"), "1 0 1 2");
}

#[cfg(unix)]
#[test]
fn many_partition_totals_fit_in_a_small_workspace() {
    small_workspace_query(
        "k0:til 16384;v:16384#1;`:h/2020.01.01/t/ set ([]a:k0;b:v);\
        `:h/2020.01.02/t/ set ([]a:reverse k0;b:v)",
        r#"system"l h";g:value select s:sum b,p:prd b,n:count i by a from t;(sum g`s;sum g`p;sum g`n)"#,
        b"32768 16384 32768\n",
    );
}

#[cfg(unix)]
#[test]
fn wide_group_results_fit_as_partial_rows_are_released() {
    let columns = (0..10)
        .map(|i| format!("s{i}:sum b"))
        .collect::<Vec<_>>()
        .join(",");
    small_workspace_query(
        "`:h/2020.01.01/t/ set ([]a:til 4096;b:4096#1)",
        &format!(r#"system"l h";sum (value select f:first b,{columns} by a from t)`s9"#),
        b"4096\n",
    );
}

#[cfg(unix)]
#[test]
fn large_partition_groups_fit_without_retaining_all_member_rows() {
    small_workspace_query(
        "v:til 2000000;`:h/2020.01.01/trade/ set ([]p:v;k:v mod 8)",
        r#"system"l h";g:value select v:sum p,n:count i,a:first p,b:last p by k from trade;(sum g`v;sum g`n;sum g`a;sum g`b)"#,
        b"1999999000000 2000000 28 15999964\n",
    );
}

#[test]
fn grouped_partition_batches_preserve_lanes_and_endpoints() {
    let (_, mut db, mut s) = fresh();
    for n in [255, 256, 257, 511, 512, 513, 1023, 1024, 1025, 4099] {
        let rows = 3 * n + 1;
        eval(
            &mut db,
            &mut s,
            &format!(
                "i0:til {rows};p:{rows}#(1e16 0n 1.0 -1e16 0.125 0.0 -0.0 0n 3.0 -2.0 0.5);\
             w:{rows}#(0N 1 -3 2 0 7 0N);u:([]k:i0 mod 3;v:i0;p:p;w:w);\
             `:h/2020.01.01/t/ set u"
            ),
        );
        eval(&mut db, &mut s, r"\l h");
        for aggregates in [
            "a:first v,b:last v,c:count i,d:sum v",
            "a:sum p,b:avg p,c:w wavg p,d:w wsum p",
            "a:min p,b:max p,c:prd w,d:sum w",
        ] {
            let query = format!("select {aggregates} by k from");
            let actual = eval(&mut db, &mut s, &format!("{query} t"));
            let expected = eval(&mut db, &mut s, &format!("{query} u"));
            assert!(actual.identical(&expected), "{n} {query}");
        }
    }
}

#[test]
fn partition_merges_isolate_existing_new_and_batched_keys() {
    let (_, mut db, mut s) = fresh();
    for q in [
        "u:([]k:3 1 4 2;d:0 0 1 0;v:10 20 30 40)",
        "v0:til 520;w:([]k:2 3 6 1 4 2 4,513#1;d:0 0 1 0 1 1 0,513#0;v:v0)",
        "r:([]k:6 2 4 1 7;d:1 1 0 0 1;v:100 200 300 400 0N)",
        "`:h/2020.01.01/t/ set u",
        "`:h/2020.01.02/t/ set w",
        "`:h/2020.01.03/t/ set r",
        "allrows:u,w,r",
        r"\l h",
    ] {
        eval(&mut db, &mut s, q);
    }
    for by in ["k", "d,k"] {
        let query = format!("select f:first v,l:last v,n:count v,s:sum v,a:avg v by {by} from");
        let expected = eval(&mut db, &mut s, &format!("{query} allrows"));
        let actual = eval(&mut db, &mut s, &format!("{query} t"));
        assert!(actual.identical(&expected), "{query}");
    }
}

#[cfg(unix)]
#[test]
fn complete_partition_filters_reuse_plain_mapped_fields() {
    small_workspace_query(
        "v:til 1048576;`:h/2020.01.01/t/ set ([]a:v;m:v>=0)",
        r#"system"l h";g:value select s:sum a,n:count i by date from t where m;(first g`s;first g`n)"#,
        b"549755289600 1048576\n",
    );
    small_workspace_query(
        "v:til 1048576;`:h/2020.01.01/t/ set ([]a:v;k:v mod 8)",
        r#"system"l h";sum (value select s:sum a by k from t where a>=0,a>=0)`s"#,
        b"549755289600\n",
    );
    small_workspace_query(
        "`:s/ set ([]a:til 1048576)",
        "exec a from `:s/ where a>=0,a<3",
        b"0 1 2\n",
    );
}

#[cfg(unix)]
#[test]
fn partition_field_groups_share_mapped_inputs_under_a_workspace_limit() {
    small_workspace_query(
        "v:til 500000;`:h/2020.01.01/trade/ set ([]p:v;k:v mod 8)",
        r#"system"l h";g:value select v:sum p,n:count i,a:first p,b:last p by k from trade;(sum g`v;sum g`n;sum g`a;sum g`b)"#,
        b"124999750000 500000 28 3999964\n",
    );
}

#[test]
fn partition_field_groups_match_gathered_inputs_across_parts() {
    let (_, mut db, mut s) = fresh();
    for q in [
        "`:h/2020.01.01/t/ set ([]k:`s#1 1 2;v:10 20 30;w:1 2 3;b:101b)",
        "`:h/2020.01.02/t/ set ([]k:2 1;v:40 0N;w:4 5;b:10b)",
        r"\l h",
    ] {
        eval(&mut db, &mut s, q);
    }
    for by in ["k", "k,b", "v", "i", "date,k", "k mod 2"] {
        let query =
            format!("select f:first v,l:last v,n:count i,s:sum v,z:w wsum v by {by} from t");
        let direct = eval(&mut db, &mut s, &query);
        let gathered = eval(&mut db, &mut s, &format!("{query} where i>=0"));
        assert!(direct.identical(&gathered), "{query}");
        let computed = format!(
            "select f:first v,l:last v,n:count i,s:sum (reverse reverse v),z:w wsum v by {by} from t where k>=1"
        );
        let fallback = eval(&mut db, &mut s, &computed);
        assert!(direct.identical(&fallback), "{computed}");
    }
}

#[cfg(unix)]
#[test]
fn partition_label_groups_borrow_whole_columns_and_count_local_rows() {
    small_workspace_query(
        "`:h/2020.01.01/trade/ set ([]p:til 2000000)",
        r#"system"l h";g:value select v:sum p,n:count i by date from trade;(first g`v;first g`n)"#,
        b"1999999000000 2000000\n",
    );
}

#[test]
fn partition_label_aggregation_combines_segments_in_catalog_order() {
    let (_, mut db, mut s) = fresh();
    for q in [
        "`:/seg1/2020.01.01/t/ set ([]v:1 0N 3)",
        "`:/seg2/2020.01.01/t/ set ([]v:4 5)",
        "`:/seg1/2020.01.02/t/ set ([]v:0#0)",
        "`:/seg2/2020.01.02/t/ set ([]v:enlist 6)",
        r#"`:/h/par.txt 0: ("/seg1";"/seg2")"#,
        r"\l /h",
    ] {
        eval(&mut db, &mut s, q);
    }
    let direct = eval(&mut db, &mut s, "select a:sum v,b:first v,c:last v,n:count i by date from t");
    let filtered = eval(&mut db, &mut s, "select a:sum v,b:first v,c:last v,n:count i by date from t where i>=0");
    assert!(direct.identical(&filtered));
    assert_eq!(shown(&mut db, &mut s, "(value select a:sum v by date from t)`a"), "13 6");
    assert_eq!(shown(&mut db, &mut s, "(value select a:last v by date from t)`a"), "5 6");
}
