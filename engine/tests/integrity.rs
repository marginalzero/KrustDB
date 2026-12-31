//! Data-integrity regressions for backups, splayed appends and symbol domains.
use krustdb_engine::{Database, FilePolicy, LogSync, Session, TestHost, fs::Fault};
use std::path::Path;

fn database(host: &TestHost) -> Database {
    Database::with_host(Box::new(host.clone()))
}

fn restore_counter(host: &TestHost, path: &str) -> String {
    let mut db = database(host);
    db.open_log(Path::new(path), LogSync::Durable).unwrap();
    db.evaluate(&mut Session::default(), "counter")
        .unwrap()
        .to_string()
}

#[test]
fn replacing_a_backup_restores_one_complete_generation() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let backup = Path::new("/backup");
    let mut session = Session::default();
    host.fs.create_dir(Path::new("/one"));
    host.fs.create_dir(Path::new("/two"));

    let mut first = database(&host);
    first
        .open_log(Path::new("/one/main.log"), LogSync::Durable)
        .unwrap();
    first.evaluate(&mut session, "counter:11").unwrap();
    first.evaluate(&mut session, "\\l").unwrap();
    first.backup_log(backup).unwrap();
    drop(first);

    let mut second = database(&host);
    second
        .open_log(Path::new("/two/main.log"), LogSync::Durable)
        .unwrap();
    second.evaluate(&mut session, "counter:29").unwrap();
    let result = second.backup_log(backup);
    /*
     * A successful replacement must restore the second database. Refusal must
     * preserve the first complete backup.
     */
    assert_eq!(
        restore_counter(&host, "/backup/main.log"),
        if result.is_ok() { "29" } else { "11" }
    );
}

#[test]
fn backup_in_active_directory_preserves_the_next_acknowledged_write() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut session = Session::default();
    db.open_log(Path::new("/main.log"), LogSync::Durable)
        .unwrap();
    db.evaluate(&mut session, "counter:11").unwrap();
    let _backup_result = db.backup_log(Path::new("/"));
    db.evaluate(&mut session, "counter:29").unwrap();
    drop(db);
    assert_eq!(restore_counter(&host, "/main.log"), "29");
}

#[test]
fn a_splayed_append_publishes_all_columns_together() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut session = Session::default();
    db.evaluate(&mut session, "`:t/ set ([]a:1 2;b:3 4)")
        .unwrap();
    host.fs.fail_nth(Fault::Rename, 1);
    let appended = db.evaluate(&mut session, "`:t/ upsert ([]a:enlist 5;b:enlist 6)");
    drop(db);

    let mut reader = database(&host);
    let mut session = Session::default();
    let value = reader
        .evaluate(
            &mut session,
            "{[t](t~([]a:1 2;b:3 4);t~([]a:1 2 5;b:3 4 6))} select from get `:t/",
        )
        .unwrap();
    let states = value.to_string();
    assert!(
        states == "01b" || (appended.is_err() && states == "10b"),
        "observed {states}"
    );
}

#[test]
fn splayed_update_rechecks_domain_positions_after_callbacks() {
    for (replacement, expected) in [
        ("`a`b", "`a`b`a"),
        ("`c`b`a", "`c`b`c"),
        ("`a`b`other", "`a`b`a"),
        ("1 2 3", ""),
    ] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            "dom:`a`b`c;`:dom set dom;`:t/ set ([]e:`dom$`a`b`a;k:0 1 2)",
        );
        let image = || ["/t/.d", "/t/e", "/t/k"].map(|p| host.fs.contents(Path::new(p)).unwrap());
        let before = image();
        eval(
            &mut db,
            &mut s,
            &format!("f:{{[x]`:dom set {replacement};`c}}"),
        );
        let error = db
            .evaluate(&mut s, "update k:k+1,e:f e from `:t/ where i=0")
            .unwrap_err();
        assert_eq!(error.text(), "splayed table changed during update");
        assert_eq!(image(), before);
        drop(db);

        let mut reader = database(&host);
        assert_eq!(
            eval(&mut reader, &mut s, &format!("(get `:dom)~{replacement}")),
            Value::Bool(true)
        );
        if !expected.is_empty() {
            let query = format!("(value exec e from get `:t/)~{expected}");
            assert_eq!(eval(&mut reader, &mut s, &query), Value::Bool(true));
        }
    }
}

#[test]
fn splayed_update_allows_unchanged_and_extended_domains() {
    for replacement in ["`a`b`c", "`a`b`c`d"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            "dom:`a`b`c;`:dom set dom;`:t/ set ([]e:`dom$`a`b`a;k:0 1 2)",
        );
        eval(
            &mut db,
            &mut s,
            &format!("f:{{[x]`:dom set {replacement};`c}}"),
        );
        eval(&mut db, &mut s, "update k:k+1,e:f e from `:t/ where i=0");
        let mut reader = database(&host);
        assert_eq!(
            eval(&mut reader, &mut s, "(value exec e from get `:t/)~`c`b`a"),
            Value::Bool(true)
        );
        assert_eq!(
            eval(&mut reader, &mut s, "(exec k from get `:t/)~1 1 2"),
            Value::Bool(true)
        );
    }
}

#[test]
fn splayed_update_checks_the_domain_of_a_new_column_before_publishing() {
    for replacement in ["`b`a", "enlist `a", "1 2"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(&mut db, &mut s, "dom:`a`b;`:dom set dom;`:t/ set ([]k:0 1)");
        let before = host.fs.contents(Path::new("/t/.d")).unwrap();
        eval(
            &mut db,
            &mut s,
            &format!("f:{{[x]v:`dom$`a`b;`:dom set {replacement};v}}"),
        );
        let error = db
            .evaluate(&mut s, "update k:k+10,e:f k from `:t/")
            .unwrap_err();
        assert_eq!(error.text(), "splayed table changed during update");
        drop(db);
        host.fs.crash();
        assert_eq!(host.fs.contents(Path::new("/t/.d")).unwrap(), before);
        assert!(host.fs.contents(Path::new("/t/e")).is_none());
        let mut reader = database(&host);
        assert_eq!(
            eval(&mut reader, &mut s, "exec k from `:t/").to_string(),
            "0 1"
        );
        assert_eq!(
            eval(&mut reader, &mut s, &format!("(get `:dom)~{replacement}")),
            Value::Bool(true)
        );
    }
}

#[test]
fn splayed_update_checks_replacement_ordinals_even_when_the_file_is_unchanged() {
    for incoming in ["`dom!0 -1", "`dom!0 2", "{[x]dom::reverse dom;`dom$`b`a} k"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            "dom:`a`b;`:dom set dom;`:t/ set ([]k:0 1;e:`dom$`a`b)",
        );
        let image = || ["/t/.d", "/t/e", "/t/k"].map(|p| host.fs.contents(Path::new(p)).unwrap());
        let before = image();
        let error = db
            .evaluate(&mut s, &format!("update k:k+10,e:{incoming} from `:t/"))
            .unwrap_err();
        assert_eq!(error.text(), "splayed table changed during update");
        assert_eq!(image(), before);
    }
}

#[test]
fn splayed_update_accepts_compatible_ordinals_and_nulls_in_new_columns() {
    for destination in ["`a`b`c", "`a`b", "`a`b`other", "`a`b`c`d"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            &format!("dom:`a`b`c;`:dom set {destination};`:t/ set ([]k:0 1)"),
        );
        eval(&mut db, &mut s, "update e:`dom$`a`b,d:`dom!1 0N from `:t/");
        drop(db);
        host.fs.crash();
        let mut reader = database(&host);
        assert_eq!(
            eval(&mut reader, &mut s, "(value exec e from `:t/)~`a`b"),
            Value::Bool(true)
        );
        assert_eq!(
            eval(&mut reader, &mut s, "(`long$exec d from `:t/)~1 0N"),
            Value::Bool(true)
        );
    }
}

#[test]
fn splayed_update_resolves_a_new_ordinal_column_from_the_file_or_global() {
    for source in ["`:dom set `a`b", "dom:`a`b"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            &format!("{source};`:t/ set ([]k:0 1);update e:`dom!0 1 from `:t/"),
        );
        assert_eq!(
            eval(&mut db, &mut s, "(value exec e from `:t/)~`a`b"),
            Value::Bool(true)
        );
    }
}

#[test]
fn a_manifest_column_cannot_be_its_own_or_a_siblings_symbol_domain() {
    for columns in ["sym:`a`b`b;venue:`b`b`a", "sym:1 2 3;venue:`b`b`a"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            &format!("`:db/t/ set .Q.en[`:db;([]{columns})]"),
        );
        eval(&mut db, &mut s, "sym:`wrong`global");
        if columns.starts_with("sym:`") {
            assert_eq!(
                eval(&mut db, &mut s, "(value get `:db/t/sym)~`a`b`b"),
                Value::Bool(true)
            );
            eval(&mut db, &mut s, "@[`:db/t/;`sym;reverse]");
            assert_eq!(
                eval(&mut db, &mut s, "(value exec sym from `:db/t/)~`b`b`a"),
                Value::Bool(true)
            );
        }
        assert_eq!(
            eval(&mut db, &mut s, "(value get `:db/t/venue)~`b`b`a"),
            Value::Bool(true)
        );
        eval(&mut db, &mut s, "@[`:db/t/;`venue;reverse]");
        drop(db);
        host.fs.crash();
        let mut reader = database(&host);
        assert_eq!(
            eval(
                &mut reader,
                &mut s,
                "(value exec venue from `:db/t/)~`a`b`b"
            ),
            Value::Bool(true)
        );
        host.fs.overwrite(Path::new("/db/sym"), b"broken");
        eval(&mut reader, &mut s, "sym:`wrong`global");
        assert!(reader.evaluate(&mut s, "get `:db/t/venue").is_err());
    }
}

#[test]
fn standalone_enum_file_reads_keep_a_local_domain() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut s = Session::default();
    eval(
        &mut db,
        &mut s,
        "d:`a`b;`:flat/d set d;`:flat/e set `d$`a`b;`:d set reverse d",
    );
    for setup in [
        "d:`wrong`global",
        "`:flat/.d set enlist `other",
        "`:flat/.d set enlist `d",
    ] {
        eval(&mut db, &mut s, setup);
        assert_eq!(
            eval(&mut db, &mut s, "(value get `:flat/e)~`a`b"),
            Value::Bool(true)
        );
    }
}

#[test]
fn an_unlisted_file_cannot_relabel_a_column_of_the_same_table() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut s = Session::default();
    eval(
        &mut db,
        &mut s,
        "`:db/t/ set .Q.en[`:db;([]x:`a`b`b;v:1 2 3)];`:db/t/sym set `b`a",
    );
    let extra = host.fs.contents(Path::new("/db/t/sym")).unwrap();
    assert_eq!(
        eval(
            &mut db,
            &mut s,
            "(value get `:db/t/x)~value exec x from `:db/t/"
        ),
        Value::Bool(true)
    );
    eval(&mut db, &mut s, "@[`:db/t/;`x;{x[1 0 0]}]");
    assert_eq!(host.fs.contents(Path::new("/db/t/sym")).unwrap(), extra);
    drop(db);
    host.fs.crash();
    let mut reader = database(&host);
    assert_eq!(
        eval(&mut reader, &mut s, "(value exec x from `:db/t/)~`b`a`a"),
        Value::Bool(true)
    );
}

#[test]
fn splayed_amend_checks_the_returned_enum_after_the_callback() {
    for replacement in ["`b`a", "enlist `a", "1 2"] {
        let host = TestHost::new(FilePolicy::AllOrigins);
        let mut db = database(&host);
        let mut s = Session::default();
        eval(
            &mut db,
            &mut s,
            "dom:`a`b;`:db/dom set dom;`:db/t/ set ([]k:0 1;e:1 2)",
        );
        let before = host.fs.contents(Path::new("/db/t/e")).unwrap();
        eval(
            &mut db,
            &mut s,
            &format!("f:{{[x]v:`dom$`a`b;`:db/dom set {replacement};v}}"),
        );
        let error = db.evaluate(&mut s, "@[`:db/t/;`e;f]").unwrap_err();
        assert_eq!(
            error.text(),
            "splayed column domain changed during amendment"
        );
        assert_eq!(host.fs.contents(Path::new("/db/t/e")).unwrap(), before);
        drop(db);
        host.fs.crash();
        let mut reader = database(&host);
        assert_eq!(
            eval(&mut reader, &mut s, "(exec e from `:db/t/)~1 2"),
            Value::Bool(true)
        );
        assert_eq!(
            eval(
                &mut reader,
                &mut s,
                &format!("(get `:db/dom)~{replacement}")
            ),
            Value::Bool(true)
        );
    }
}

#[test]
fn splayed_amend_keeps_nulls_and_compatible_extensions() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut s = Session::default();
    eval(
        &mut db,
        &mut s,
        "`:db/t/ set .Q.en[`:db;([]sym:`a`b;k:0 1)]",
    );
    eval(
        &mut db,
        &mut s,
        "@[`:db/t/;`sym;{[x]`:db/sym set `a`b`c;reverse x}]",
    );
    assert_eq!(
        eval(&mut db, &mut s, "(value exec sym from `:db/t/)~`b`a"),
        Value::Bool(true)
    );
    eval(&mut db, &mut s, "@[`:db/t/;`sym;:;`sym!0N 1]");
    let saved = host.fs.contents(Path::new("/db/t/sym")).unwrap();
    assert!(db.evaluate(&mut s, "@[`:db/t/;`sym;:;`sym!0 3]").is_err());
    assert_eq!(host.fs.contents(Path::new("/db/t/sym")).unwrap(), saved);
    assert_eq!(
        eval(&mut db, &mut s, "(`long$exec sym from `:db/t/)~0N 1"),
        Value::Bool(true)
    );
}

#[test]
fn splayed_amend_leaves_an_unlisted_file_outside_the_table_contract() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut s = Session::default();
    eval(
        &mut db,
        &mut s,
        "dom:`a`b;`:dom set dom;`:t/ set ([]k:0 1);@[`:t/;`extra;:;`dom!0 5]",
    );
    assert_eq!(
        eval(&mut db, &mut s, "(get `:t/.d)~enlist `k"),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&mut db, &mut s, "(`long$get `:t/extra)~0 5"),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&mut db, &mut s, "(exec k from `:t/)~0 1"),
        Value::Bool(true)
    );
}

#[test]
fn invalid_disk_symbol_domain_cannot_relabel_rows_using_a_global() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = database(&host);
    let mut session = Session::default();
    db.evaluate(&mut session, "`:t/ set .Q.en[`:.;([]s:`a`b;v:1 2)]")
        .unwrap();
    db.evaluate(&mut session, "sym:`different`symbols").unwrap();
    host.fs.overwrite(Path::new("/sym"), b"unfinished domain");
    let read = db.evaluate(&mut session, "exec s from get `:t/");
    assert!(
        read.is_err(),
        "damaged domain unexpectedly produced {read:?}"
    );
}

// ---- Beyond the review's reproductions -------------------------------------

use krustdb_engine::Value;

const FAULTS: [Fault; 5] = [Fault::Write { accept: 3 }, Fault::NoSpace { accept: 0 }, Fault::SyncFile, Fault::Rename, Fault::SyncDir];

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

#[test]
fn a_backup_refreshed_from_the_same_database_restores_it_every_time() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/src"));
    let mut db = database(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/src/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:1");
    db.backup_log(Path::new("/b")).unwrap();
    assert_eq!(restore_counter(&host, "/b/main.log"), "1");
    assert_eq!(restore_counter(&host, "/b/main.log"), "1");
    // A checkpoint since the last backup, then more changes.
    eval(&mut db, &mut s, "counter:2");
    eval(&mut db, &mut s, "\\l");
    eval(&mut db, &mut s, "counter:3");
    db.backup_log(Path::new("/b")).unwrap();
    assert_eq!(restore_counter(&host, "/b/main.log"), "3");
    assert_eq!(restore_counter(&host, "/b/main.log"), "3");
}

#[test]
fn an_interrupted_backup_refresh_restores_a_state_the_database_had() {
    /*
     * Every write, sync and rename of a refresh fails in turn, with and
     * without a crash afterwards. The copy then opens to the old backup,
     * the new one, or the new checkpoint between them: never a mix, and the
     * same on every open.
     */
    for (fault, crash) in FAULTS.into_iter().flat_map(|f| [(f, false), (f, true)]) {
        for nth in 0..8 {
            let host = TestHost::new(FilePolicy::AllOrigins);
            host.fs.create_dir(Path::new("/src"));
            let mut db = database(&host);
            let mut s = Session::default();
            db.open_log(Path::new("/src/main.log"), LogSync::Durable).unwrap();
            eval(&mut db, &mut s, "counter:1");
            eval(&mut db, &mut s, "\\l");
            eval(&mut db, &mut s, "counter:2");
            db.backup_log(Path::new("/b")).unwrap();
            eval(&mut db, &mut s, "counter:3");
            eval(&mut db, &mut s, "\\l");
            eval(&mut db, &mut s, "counter:4");
            host.fs.fail_nth(fault, nth);
            let refreshed = db.backup_log(Path::new("/b")).is_ok();
            host.fs.clear_faults();
            drop(db);
            if crash {
                host.fs.crash();
            }
            let first = restore_counter(&host, "/b/main.log");
            let context = format!("{fault:?} at {nth}, crash {crash}, refreshed {refreshed}");
            if refreshed {
                assert_eq!(first, "4", "{context}");
            } else {
                assert!(["2", "3", "4"].contains(&first.as_str()), "{context}: restored {first}");
            }
            assert_eq!(restore_counter(&host, "/b/main.log"), first, "{context}: second open");
        }
    }
}

#[test]
fn a_backup_never_replaces_a_newer_one_of_the_same_database() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/src"));
    let mut db = database(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/src/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:1");
    eval(&mut db, &mut s, "\\l");
    db.backup_log(Path::new("/b")).unwrap();
    // The copy moves on by a generation of its own.
    {
        let mut copy = database(&host);
        let mut cs = Session::default();
        copy.open_log(Path::new("/b/main.log"), LogSync::Durable).unwrap();
        eval(&mut copy, &mut cs, "counter:7");
        eval(&mut copy, &mut cs, "\\l");
    }
    let refused = db.backup_log(Path::new("/b")).unwrap_err();
    assert!(refused.text().contains("newer backup"), "{refused}");
    assert_eq!(restore_counter(&host, "/b/main.log"), "7");
}

#[test]
fn every_spelling_of_the_live_directory_is_refused() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    host.fs.create_dir(Path::new("/data/sub"));
    let mut db = database(&host);
    let mut s = Session::default();
    db.open_log(Path::new("/data/main.log"), LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    for spelling in ["/data", "/data/", "/data/.", "/data/sub/..", "/./data"] {
        let refused = db.backup_log(Path::new(spelling)).unwrap_err();
        assert!(refused.text().contains("live log"), "{spelling}: {refused}");
    }
    eval(&mut db, &mut s, "counter:29");
    drop(db);
    assert_eq!(restore_counter(&host, "/data/main.log"), "29");
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_to_the_live_directory_is_refused_on_a_real_disk() {
    use krustdb_engine::SystemHost;

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::os::unix::fs::symlink(&data, dir.path().join("alias")).unwrap();
    let log = data.join("main.log");
    let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
    let mut s = Session::default();
    db.open_log(&log, LogSync::Durable).unwrap();
    eval(&mut db, &mut s, "counter:11");
    for target in [dir.path().join("alias"), data.join("."), dir.path().join("alias").join("..").join("data")] {
        let refused = db.backup_log(&target).unwrap_err();
        assert!(refused.text().contains("live log"), "{}: {refused}", target.display());
    }
    db.backup_log(&dir.path().join("copy")).unwrap();
    eval(&mut db, &mut s, "counter:29");
    drop(db);
    for path in [log, dir.path().join("copy").join("main.log")] {
        let mut db = Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins)));
        db.open_log(&path, LogSync::Durable).unwrap();
        let expected = if path.starts_with(&data) { "29" } else { "11" };
        assert_eq!(eval(&mut db, &mut Session::default(), "counter").to_string(), expected, "{}", path.display());
    }
}

#[test]
fn a_splayed_append_failing_anywhere_leaves_the_old_table_or_the_new() {
    let faults = [Fault::Write { accept: 3 }, Fault::NoSpace { accept: 0 }, Fault::SyncFile, Fault::Rename, Fault::Remove, Fault::SyncDir];
    for (fault, crash) in faults.into_iter().flat_map(|f| [(f, false), (f, true)]) {
        for nth in 0..10 {
            let host = TestHost::new(FilePolicy::AllOrigins);
            let mut db = database(&host);
            let mut s = Session::default();
            eval(&mut db, &mut s, "`:t/ set ([]a:1 2;b:3 4)");
            host.fs.fail_nth(fault, nth);
            let appended = db.evaluate(&mut s, "`:t/ upsert ([]a:enlist 5;b:enlist 6)").is_ok();
            host.fs.clear_faults();
            drop(db);
            if crash {
                host.fs.crash();
            }
            let context = format!("{fault:?} at {nth}, crash {crash}, appended {appended}");
            let check = "{[t](t~([]a:1 2;b:3 4);t~([]a:1 2 5;b:3 4 6))} select from get `:t/";
            let states = eval(&mut database(&host), &mut Session::default(), check).to_string();
            if appended {
                assert_eq!(states, "01b", "{context}");
            } else {
                assert!(states == "10b" || states == "01b", "{context}: {states}");
            }
            // The table reads the same afterwards, and takes the next append.
            let mut db = database(&host);
            let mut s = Session::default();
            assert_eq!(eval(&mut db, &mut s, check).to_string(), states, "{context}: second read");
            eval(&mut db, &mut s, "`:t/ upsert ([]a:enlist 9;b:enlist 9)");
            let rows = if states == "01b" { "4" } else { "3" };
            assert_eq!(eval(&mut db, &mut s, "count get `:t/").to_string(), rows, "{context}: next append");
            assert!(host.fs.contents(Path::new("/t/.append")).is_none(), "{context}: intent left behind");
        }
    }
}

#[test]
fn only_a_missing_domain_file_falls_back_to_the_global() {
    use krustdb_engine::fs::FileSystem;
    let setup = |host: &TestHost, global: &str| {
        let mut db = database(host);
        let mut s = Session::default();
        eval(&mut db, &mut s, "`:t/ set .Q.en[`:.;([]s:`a`b;v:1 2)]");
        eval(&mut db, &mut s, global);
        (db, s)
    };
    for global in ["sym:`different`symbols", "sym:`x`y`z"] {
        // Damaged bytes.
        let host = TestHost::new(FilePolicy::AllOrigins);
        let (mut db, mut s) = setup(&host, global);
        host.fs.overwrite(Path::new("/sym"), b"unfinished domain");
        let error = db.evaluate(&mut s, "exec s from get `:t/").unwrap_err();
        assert!(error.to_string().contains("/sym") || error.frame().is_some_and(|f| f.contains("/sym")), "{global}: {error:?}");
        // The wrong type: a long vector where the symbols belong.
        let host = TestHost::new(FilePolicy::AllOrigins);
        let (mut db, mut s) = setup(&host, global);
        eval(&mut db, &mut s, "`:sym set 0 1");
        assert!(db.evaluate(&mut s, "exec s from get `:t/").is_err(), "{global}: wrong type");
        // Unreadable: a directory where the file belongs.
        let host = TestHost::new(FilePolicy::AllOrigins);
        let (mut db, mut s) = setup(&host, global);
        let mut disk = host.fs.clone();
        disk.remove(Path::new("/sym")).unwrap();
        host.fs.create_dir(Path::new("/sym"));
        assert!(db.evaluate(&mut s, "exec s from get `:t/").is_err(), "{global}: unreadable");
        // Missing: the global of that name is the domain, as in q.
        let host = TestHost::new(FilePolicy::AllOrigins);
        let (mut db, mut s) = setup(&host, global);
        disk = host.fs.clone();
        disk.remove(Path::new("/sym")).unwrap();
        let read = db.evaluate(&mut s, "exec s from get `:t/");
        if global == "sym:`different`symbols" {
            assert_eq!(read.unwrap().to_string(), "`sym$`different`symbols");
        } else {
            // Indices 0 and 1 name symbols of the longer global too.
            assert_eq!(read.unwrap().to_string(), "`sym$`x`y");
        }
        // Intact: the file wins over a global.
        let host = TestHost::new(FilePolicy::AllOrigins);
        let (mut db, mut s) = setup(&host, global);
        assert_eq!(eval(&mut db, &mut s, "exec s from get `:t/").to_string(), "`sym$`a`b", "{global}: intact");
    }
}

#[cfg(unix)]
fn check_native_log_names(root: &Path, mut db: impl FnMut() -> Database) {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let backup = root.join("copy");
    for (byte, value) in [(0x80_u8, 41), (0xff, 42)] {
        let bytes = [b'd', b'b', byte];
        let name = OsStr::from_bytes(&bytes);
        let mut writer = db();
        writer.open_log(&root.join(name), LogSync::Durable).unwrap();
        let mut session = Session::default();
        eval(&mut writer, &mut session, &format!("counter:{value}"));
        eval(&mut writer, &mut session, "\\l");
        let files = writer.backup_log(&backup).unwrap();
        let target = backup.join(name);
        assert_eq!(files, [krustdb_engine::checkpoint_path(&target), target.clone()]);
        let mut restored = db();
        restored.open_existing_log(&target, LogSync::Durable).unwrap();
        assert_eq!(eval(&mut restored, &mut session, "counter"), krustdb_engine::Value::Long(value));
    }
}

#[cfg(unix)]
#[test]
fn backup_keeps_distinct_native_log_names_in_simulated_storage() {
    let host = TestHost::new(FilePolicy::AllOrigins);
    check_native_log_names(Path::new("/"), || database(&host));
}

#[cfg(target_os = "linux")]
#[test]
fn backup_keeps_distinct_native_log_names_on_linux() {
    use krustdb_engine::SystemHost;
    let dir = tempfile::tempdir().unwrap();
    check_native_log_names(dir.path(), || Database::with_host(Box::new(SystemHost::new(FilePolicy::AllOrigins))));
}
