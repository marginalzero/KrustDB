#![cfg(feature = "sql")]

use krustdb_engine::{
    Column, Value, storage,
    sql::{SqlType, SqlValue::{self, BigInt as N, Double, Null, Varchar}, archive::Archive},
};
use std::{fs, path::Path};
use tempfile::TempDir;

fn vector(dir: &Path, name: &str, col: Column) {
    // These temporary inputs test archive reads. Durable publication also
    // requires permission to flush a directory handle on Windows.
    let bytes = storage::encode(&Value::Vector(col)).unwrap();
    fs::write(dir.join(name), bytes).unwrap();
}

fn text(s: &str) -> SqlValue { Varchar(s.to_owned()) }
fn decimal(n: i128) -> SqlValue { SqlValue::Decimal { coeff: n, scale: 0 } }

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("columns"), "KrustColumns1 sales\n5 4\nid long\nlabel text\nqty long\nts long\n").unwrap();
    let a = dir.path().join("0");
    let b = dir.path().join("1");
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    // Two distinct physical codes for tea, reversed dictionaries between
    // parts, empty strings, UTF-8 and different physical integer widths.
    vector(&a, "0", Column::Bytes(vec![1, 1, 2, 3, 4].into()));
    vector(&a, "1", Column::Shorts(vec![0, 0, 1, 2, 3].into()));
    vector(&a, "1.off", Column::Ints(vec![0, 3, 5, 5, 8].into()));
    vector(&a, "1.str", Column::Bytes("teaétea".as_bytes().to_vec().into()));
    vector(&a, "2", Column::Ints(vec![7, -2, 5, 9, 1].into()));
    vector(&a, "3", Column::Longs(vec![-1, 59, 60, 61, 3601].into()));
    vector(&b, "0", Column::Longs(vec![2, 1, 3, 4].into()));
    vector(&b, "1", Column::Bytes(vec![0, 1, 0, 2].into()));
    vector(&b, "1.off", Column::Ints(vec![0, 2, 5, 5].into()));
    vector(&b, "1.str", Column::Bytes("étea".as_bytes().to_vec().into()));
    vector(&b, "2", Column::Shorts(vec![2, 3, 6, -1].into()));
    vector(&b, "3", Column::Ints(vec![119, 3600, 3660, 3661].into()));
    dir
}

#[test]
fn exact_grouped_and_global_reductions_with_cache_eviction() {
    let dir = fixture();
    for cache in [0, 12, 128, 8192] {
        let mut db = Archive::open(dir.path(), cache).unwrap();
        for _ in 0..2 {
            let r = db.query("SELECT COUNT(*), COUNT(DISTINCT id), COUNT(DISTINCT label), SUM(qty), SUM(qty + 2), MIN(label), MAX(ts) FROM sales").unwrap();
            assert_eq!(r.rows, vec![vec![N(9), N(4), N(3), decimal(30), decimal(48), text(""), N(3661)]]);
            assert_eq!(r.fields[3].data_type, SqlType::Decimal { precision: 38, scale: 0 });
            let r = db.query("SELECT label, COUNT(*) AS c, COUNT(DISTINCT id), SUM(qty), AVG(qty) FROM sales GROUP BY label ORDER BY c DESC").unwrap();
            assert_eq!(r.rows, vec![
                vec![text("tea"), N(4), N(2), decimal(9), Double(2.25)],
                vec![text("é"), N(3), N(2), decimal(13), Double(13.0/3.0)],
                vec![text(""), N(2), N(2), decimal(8), Double(4.0)],
            ]);
            let r = db.query("SELECT id, id - 1, COUNT(*), MIN(qty), MAX(label) FROM sales GROUP BY id, id - 1 HAVING COUNT(*) >= 2 ORDER BY 3 DESC, 1 LIMIT 2 OFFSET 1").unwrap();
            assert_eq!(r.rows, vec![vec![N(2), N(1), N(2), N(2), text("é")], vec![N(3), N(2), N(2), N(6), text("é")]]);
            assert!(db.cached_bytes() <= cache);
        }
        if cache > 0 { assert!(db.cached_bytes() > 0); }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
}

#[test]
fn top_k_replays_only_winning_groups_and_preserves_duplicate_rows() {
    let dir = fixture();
    let mut db = Archive::open(dir.path(), 4096).unwrap();
    let r = db.query("SELECT id, label, COUNT(*) AS n, SUM(qty), AVG(qty), COUNT(DISTINCT ts), MIN(qty) FROM sales GROUP BY id, label ORDER BY n DESC LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(r.rows, vec![
        vec![N(2), text("é"), N(2), decimal(7), Double(3.5), N(2), N(2)],
        vec![N(3), text(""), N(1), decimal(9), Double(9.0), N(1), N(9)],
    ]);
    let r = db.query("SELECT id, label, COUNT(*) FROM sales GROUP BY id, label LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(r.rows, vec![vec![N(2), text("é"), N(2)], vec![N(3), text(""), N(1)]]);
    let r = db.query("SELECT id, CASE WHEN id = 3 THEN label ELSE '' END AS k, COUNT(*) FROM sales GROUP BY id, k ORDER BY 1, 2").unwrap();
    assert_eq!(r.rows, vec![
        vec![N(1), text(""), N(3)], vec![N(2), text(""), N(2)], vec![N(3), text(""), N(1)],
        vec![N(3), text("é"), N(1)], vec![N(4), text(""), N(2)],
    ]);
}

#[test]
fn wide_projections_restore_rank_order_across_files_and_compression_blocks() {
    use krustdb_engine::encoded::{self, Codec, Options};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 items\n4 4\nid long\nlabel text\nprice long\nkind long\n").unwrap();
    for part in 0..2 {
        let p = root.join(part.to_string());
        fs::create_dir(&p).unwrap();
        let write = |file: &str, col: Column, block_log| {
            let codec = if part == 0 { Codec::Lz4 } else { Codec::Zstd };
            let opts = Options { block_log, codec, level: 1, encrypt: false };
            let data = storage::encode(&Value::Vector(col)).unwrap();
            fs::write(p.join(file), encoded::encode(&data, &opts, None).unwrap()).unwrap();
        };
        let ids = if part == 0 { vec![4, 8, 2, 6] } else { vec![5, 3, 7, 1] };
        write("0", Column::Ints(ids.into()), 16);
        write("1", Column::Bytes(vec![1, 2, 3, 0].into()), 16);
        let strings = ["".to_owned(), "a".repeat(16_367), "é".repeat(10_000), format!("last-{part}")];
        let mut offsets = vec![0];
        for s in &strings { offsets.push(offsets.last().unwrap() + s.len() as i32); }
        write("1.off", Column::Ints(offsets.into()), 16);
        write("1.str", Column::Bytes(strings.concat().into_bytes().into()), if part == 0 { 14 } else { 12 });
        write("2", Column::Longs(vec![i64::MIN + 5, 2, 4, 6].into()), 16);
        write("3", Column::Shorts(vec![-2, 3, 7, 9].into()), 16);
    }
    let queries = [
        "SELECT * FROM items ORDER BY id DESC LIMIT 6 OFFSET 1",
        "SELECT label,price,kind FROM items ORDER BY id LIMIT 1",
        "SELECT * FROM items WHERE id=0 LIMIT 3",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| plain.query(q).unwrap()).collect();
    let all = plain.query("SELECT * FROM items ORDER BY id DESC").unwrap();
    assert_eq!(expected[0].rows, all.rows[1..7]);
    assert_eq!(expected[1].rows, vec![vec![text(""), N(6), N(9)]]);
    for budget in [0, 1024, 1 << 20] {
        let mut raw = Archive::open(root, budget).unwrap();
        for query in [&queries[0], &queries[1], &queries[0]] {
            assert_eq!(raw.query(query).unwrap(), plain.query(query).unwrap());
            assert!(raw.cached_bytes() <= budget);
        }
        raw.clear();
        assert_eq!(raw.cached_bytes(), 0);
    }
    Archive::build_index(root).unwrap();
    for capacity in [0, 1024, 1 << 20] {
        let mut db = Archive::open(root, capacity).unwrap();
        for _ in 0..2 {
            for (sql, want) in queries.iter().zip(&expected) {
                assert_eq!(&db.query(sql).unwrap(), want);
                assert!(db.cached_bytes() <= capacity);
            }
        }
    }
}

#[test]
fn projection_filtering_early_dates_and_empty_windows() {
    let dir = fixture();
    let mut db = Archive::open(dir.path(), 0).unwrap();
    let r = db.query("SELECT label, OCTET_LENGTH(label), MINUTE_OF_HOUR(ts), MINUTE_START(ts) FROM sales WHERE qty IN (5,7) AND label NOT LIKE '%zz%' ORDER BY ts").unwrap();
    assert_eq!(r.rows, vec![vec![text("tea"), N(3), N(59), N(-60)], vec![text("é"), N(2), N(1), N(60)]]);
    let r = db.query("SELECT COUNT(*), SUM(qty), AVG(qty), MIN(id), MAX(label), COUNT(DISTINCT ts) FROM sales WHERE id < 0").unwrap();
    assert_eq!(r.rows, vec![vec![N(0), Null, Null, Null, Null, N(0)]]);
    assert!(db.query("SELECT * FROM sales ORDER BY label LIMIT 0").unwrap().rows.is_empty());
    assert!(db.query("SELECT COUNT(*) FROM sales LIMIT 1 OFFSET 2").unwrap().rows.is_empty());
    assert!(db.query("SELECT label FROM sales WHERE label = 'no' ORDER BY ts").unwrap().rows.is_empty());
    // A missing cold column must not be opened for an eliminated partition.
    fs::remove_file(dir.path().join("1/1.str")).unwrap();
    assert_eq!(db.query("SELECT * FROM sales WHERE ts < 0").unwrap().rows, vec![vec![N(1), text("tea"), N(7), N(-1)]]);
    assert_eq!(db.query("SELECT label FROM sales ORDER BY ts LIMIT 1").unwrap().rows, vec![vec![text("tea")]]);
    assert!(db.query("SELECT label FROM sales").is_err());
}

#[test]
fn paired_totals_merge_uneven_runs_and_widen_before_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 samples\n34011 34011\nbucket long\na long\nb long\n").unwrap();
    let mut totals = [(0i64, 0i128, 0i128); 3];
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let (mut groups, mut a, mut b) = (Vec::new(), Vec::new(), Vec::new());
        for i in part * 34011..(part + 1) * 34011 {
            let key = (i / 37) % 3;
            let x = if i % 5 == 0 { i32::MIN } else { i32::MAX - i as i32 };
            let y = if i % 7 == 0 { i16::MAX } else { i16::MIN };
            let (n, left, right) = &mut totals[key];
            *n += 1;
            *left += i128::from(x) + 7;
            *right += i128::from(y) - 8;
            groups.push(key as u8);
            a.push(x);
            b.push(y);
        }
        vector(&path, "0", Column::Bytes(groups.into()));
        vector(&path, "1", Column::Ints(a.into()));
        vector(&path, "2", Column::Shorts(b.into()));
    }
    let expected: Vec<_> = totals.iter().enumerate().map(|(i, &(n, a, b))| {
        vec![N(i as i64), N(n), decimal(a), Double(b as f64 / n as f64)]
    }).collect();
    let mut db = Archive::open(root, 4 << 20).unwrap();
    let r = db.query("SELECT bucket, COUNT(*), SUM(a+7), AVG(b-8) FROM samples GROUP BY bucket ORDER BY bucket").unwrap();
    assert_eq!(r.rows, expected);
}

#[test]
fn distinct_runs_keep_group_weights_across_worker_slices() {
    use std::collections::{BTreeMap, BTreeSet};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n40003 40003 40003\nregion long\nuser_id long\nkind long\n").unwrap();
    let mut counts = BTreeMap::new();
    for part in 0..3 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let (mut regions, mut users, mut kinds) = (Vec::new(), Vec::new(), Vec::new());
        for i in part * 40003..(part + 1) * 40003 {
            let region = (i / 63) % 7;
            let user = ((i / 13) % 97) * 9_000_000_007i64;
            let kind = (i / 31) % 5;
            regions.push(region as u8);
            users.push(user);
            kinds.push(kind as u8);
            let (n, u, k) = counts.entry(region).or_insert_with(|| (0, BTreeSet::new(), BTreeSet::new()));
            *n += 1;
            u.insert(user);
            k.insert(kind);
        }
        vector(&path, "0", Column::Bytes(regions.into()));
        vector(&path, "1", Column::Longs(users.into()));
        vector(&path, "2", Column::Bytes(kinds.into()));
    }
    let expected: Vec<_> = counts.into_iter().map(|(region, (n, u, k))| {
        vec![N(region), N(n), N(u.len() as i64), N(k.len() as i64)]
    }).collect();
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut db = Archive::open(root, 4 << 20).unwrap();
        let r = db.query("SELECT region, COUNT(*), COUNT(DISTINCT user_id), COUNT(DISTINCT kind) FROM events GROUP BY region HAVING COUNT(*) > 16000 ORDER BY region").unwrap();
        assert_eq!(r.rows, expected);
    }
}

#[test]
fn exact_distinct_pairs_across_small_compound_keys() {
    let dir = fixture();
    for cache in [0, 4096] {
        let mut db = Archive::open(dir.path(), cache).unwrap();
        let r = db.query("SELECT id, label, COUNT(DISTINCT qty), COUNT(DISTINCT label), COUNT(*) FROM sales GROUP BY id, label ORDER BY 5 DESC, id, label LIMIT 2").unwrap();
        assert_eq!(r.rows, vec![
            vec![N(1), text("tea"), N(3), N(1), N(3)],
            vec![N(2), text("é"), N(2), N(1), N(2)],
        ]);
    }
}

#[test]
fn minute_buckets_preserve_pre_epoch_times_and_deep_offsets() {
    let dir = fixture();
    let mut db = Archive::open(dir.path(), 8192).unwrap();
    let r = db.query("SELECT MINUTE_START(ts) AS bucket, COUNT(*) FROM sales GROUP BY bucket ORDER BY bucket").unwrap();
    assert_eq!(r.rows, vec![
        vec![N(-60), N(1)], vec![N(0), N(1)], vec![N(60), N(3)], vec![N(3600), N(2)], vec![N(3660), N(2)],
    ]);
    let r = db.query("SELECT MINUTE_OF_HOUR(ts) AS m, COUNT(*) FROM sales GROUP BY m ORDER BY m LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(r.rows, vec![vec![N(1), N(5)], vec![N(59), N(1)]]);
    let r = db.query("SELECT COUNT(*) FROM sales WHERE qty >= 2 HAVING COUNT(*) > 5").unwrap();
    assert_eq!(r.rows, vec![vec![N(6)]]);
    let r = db.query("SELECT COUNT(*) FROM sales WHERE qty < 1 HAVING COUNT(*) > 2").unwrap();
    assert!(r.rows.is_empty());
}

#[test]
fn dense_time_bins_skip_holes_before_limits_in_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 readings\n1009 1009 1009 1009\nts long\nflag long\n").unwrap();
    let mut all = Vec::new();
    for p in 0..4 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let times: Vec<i64> = (0..1009).map(|i| match p {
            0 => i % 251,
            1 => -101 - (i % 109) * 121,
            2 => -17000 + (i % 91) * 661,
            _ => i % 11 - 3601,
        }).collect();
        all.extend(times.iter().enumerate().filter(|(i, _)| i % 4 != 0).map(|(_, &t)| t));
        let column = match p {
            0 => Column::Bytes(times.iter().map(|&t| t as u8).collect()),
            1 => Column::Shorts(times.iter().map(|&t| t as i16).collect()),
            2 => Column::Ints(times.iter().map(|&t| t as i32).collect()),
            _ => Column::Longs(times.into()),
        };
        vector(&path, "0", column);
        vector(&path, "1", Column::Bytes((0..1009).map(|i| (i % 4) as u8).collect()));
    }
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut db = Archive::open(root, 4 << 20).unwrap();
        for name in ["MINUTE_START", "MINUTE_OF_HOUR"] {
            let mut counts = std::collections::BTreeMap::<i64, i64>::new();
            for &time in &all {
                let m = time.div_euclid(60);
                let k = if name == "MINUTE_START" { m * 60 } else { m.rem_euclid(60) };
                *counts.entry(k).or_default() += 1;
            }
            let mut expected: Vec<_> = counts.into_iter().filter(|&(_, n)| n > 6)
                .map(|(k, n)| vec![N(k), N(n)]).collect();
            assert!(expected.len() >= 20);
            for order in ["ASC", "DESC"] {
                if order == "DESC" { expected.reverse(); }
                let query = format!(
                    "SELECT {name}(ts) AS t,COUNT(*) FROM readings WHERE flag <> 0 GROUP BY t HAVING COUNT(*) > 6 ORDER BY t {order},2 LIMIT 13 OFFSET 7"
                );
                assert_eq!(db.query(&query).unwrap().rows, expected[7..20]);
            }
        }
    }
}

#[test]
fn rejects_unsupported_queries_and_malformed_dictionaries() {
    let dir = fixture();
    let mut db = Archive::open(dir.path(), 0).unwrap();
    for sql in [
        "SELECT id FROM other", "SELECT id, COUNT(*) FROM sales",
        "SELECT SUM(label) FROM sales", "SELECT * FROM sales LIMIT -1",
        "SELECT DISTINCT id FROM sales", "SELECT id FROM sales WHERE label LIKE 'tea%'",
        "SELECT * FROM sales WHERE qty = '7'", "SELECT * FROM sales WHERE id = 1 OR id = 2",
        "SELECT COUNT(*) FROM sales GROUP BY 1", "SELECT id FROM sales ORDER BY 2",
        "SELECT id FROM sales; SELECT id FROM sales", "DELETE FROM sales",
    ] {
        assert!(db.query(sql).is_err(), "{sql}");
    }
    let a = dir.path().join("0");
    vector(&a, "1.off", Column::Ints(vec![0, 4, 5, 8].into()));
    assert!(db.query("SELECT label FROM sales").unwrap_err().contains("dictionary"));
    vector(&a, "1.off", Column::Ints(vec![0, 3, 5, 5, 8].into()));
    vector(&a, "1", Column::Shorts(vec![0, -1, 2, 1, 3].into()));
    assert!(db.query("SELECT label FROM sales").unwrap_err().contains("dictionary"));
    vector(&a, "0", Column::Bytes(vec![1, 2].into()));
    let mut db = Archive::open(dir.path(), 1 << 20).unwrap();
    for _ in 0..2 {
        assert!(db.query("SELECT id FROM sales LIMIT 1").is_err());
    }
    for manifest in ["", "KrustColumns1 sales\n0\ny long", "KrustColumns1 sales\n1\nx long\nX text",
                     "KrustColumns1 sales\n1\n../file long", "KrustColumns1 sales\n1\nx bool"] {
        fs::write(dir.path().join("columns"), manifest).unwrap();
        assert!(Archive::open(dir.path(), 0).is_err());
    }
}

#[test]
fn unindexed_equality_codes_survive_eviction_without_freezing_the_result() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    fs::write(root.join("columns"), "KrustColumns1 events\n131072\ncategory long\nactive long\n").unwrap();
    vector(&part, "0", Column::Longs((0..131_072).map(|x| i64::from(x % 8)).collect()));
    vector(&part, "1", Column::Bytes((0..131_072).map(|x| (x % 2) as u8).collect()));
    // Fit the canonical IDs but not the raw long vector.
    let cap = 600_000;
    let mut db = Archive::open(root, cap).unwrap();
    assert_eq!(db.query("SELECT COUNT(DISTINCT category) FROM events").unwrap().rows, vec![vec![N(8)]]);
    assert!(db.cached_bytes() <= cap);
    // A covered query should need no second read of the evicted vector.
    fs::remove_file(part.join("0")).unwrap();
    assert_eq!(db.query("SELECT COUNT(*) FROM events GROUP BY category LIMIT 2").unwrap().rows,
        vec![vec![N(16_384)], vec![N(16_384)]]);
    assert_eq!(db.query("SELECT COUNT(DISTINCT category) FROM events WHERE active = 1").unwrap().rows, vec![vec![N(4)]]);
    db.clear();
    assert!(db.query("SELECT COUNT(DISTINCT category) FROM events").is_err());
}

#[test]
fn unindexed_text_filters_retain_only_the_current_query_projection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let counts = vec!["1025"; 32].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 logs\n{counts}\nkind long\nword text\n")).unwrap();
    for p in 0..32 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let labels = ["", "common", "hit-small", "hit-ü", "rest"];
        let mut offsets = vec![0i32];
        for s in labels { offsets.push(offsets.last().unwrap() + s.len() as i32); }
        let ids = (0..1025).map(|i| match i {
            0 => 2, 1024 => 3, 1..30 => 0, 30..500 => 4, _ => 1,
        }).collect::<Vec<u8>>();
        vector(&path, "0", Column::Bytes(vec![p % 2; 1025].into()));
        vector(&path, "1", Column::Bytes(ids.into()));
        vector(&path, "1.off", Column::Ints(offsets.into()));
        vector(&path, "1.str", Column::Bytes(labels.concat().into_bytes().into()));
    }
    let queries = [
        "SELECT COUNT(*) FROM logs WHERE word LIKE '%hit%'",
        "SELECT kind, MIN(word), MAX(word), COUNT(*) FROM logs WHERE word LIKE '%hit%' GROUP BY kind ORDER BY 1",
        "SELECT kind, COUNT(*), SUM(OCTET_LENGTH(word)) FROM logs WHERE word <> '' GROUP BY kind ORDER BY 1",
        "SELECT MIN(word), MAX(word) FROM logs WHERE word NOT LIKE '%hit%'",
        "SELECT COUNT(DISTINCT word) FROM logs WHERE word LIKE '%hit%'",
        "SELECT kind, COUNT(*) FROM logs WHERE word LIKE '%hit%' AND word <> 'hit-small' GROUP BY kind ORDER BY 1",
        "SELECT MIN(word), MAX(word), COUNT(DISTINCT word) FROM logs",
    ];
    let mut reference = Archive::open(root, 16 << 20).unwrap();
    let expected: Vec<_> = queries.iter().map(|s| reference.query(s).unwrap().rows).collect();
    assert_eq!(expected[0], vec![vec![N(64)]]);
    assert_eq!(expected[1][0], vec![N(0), text("hit-small"), text("hit-ü"), N(32)]);
    for (budget, limit) in [(0, usize::MAX), (8192, usize::MAX), (140_000, usize::MAX), (8192, 1 << 18)] {
        let mut db = Archive::open_with_memory_target(root, budget, limit).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap().rows, expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
    }
}

#[test]
fn unordered_groups_keep_later_matches_and_reload_excluded_key_frames() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    const NROWS: usize = 65_539;
    fs::write(root.join("columns"), "KrustColumns1 logdata\n65539 65539 65539\nname text\nkind text\n").unwrap();
    let mut payload = Vec::new();
    let mut offsets = vec![0];
    for i in 0..NROWS {
        payload.extend_from_slice(i.to_string().as_bytes());
        offsets.push(payload.len() as i32);
    }
    for p in 0..3 {
        let dir = root.join(p.to_string());
        fs::create_dir(&dir).unwrap();
        let names: Vec<i32> = (0..NROWS).map(|i| match p {
            0 => i.saturating_sub(1) as i32,
            1 => i as i32,
            _ => (16 + i % (NROWS - 16)) as i32,
        }).collect();
        vector(&dir, "0", Column::Ints(names.into()));
        vector(&dir, "0.off", Column::Ints(offsets.clone().into()));
        vector(&dir, "0.str", Column::Bytes(payload.clone().into()));
        vector(&dir, "1", Column::Bytes((0..NROWS).map(|i| (i % 2) as u8).collect()));
        vector(&dir, "1.off", Column::Ints(vec![0, 1, 2].into()));
        vector(&dir, "1.str", Column::Bytes(b"ab".to_vec().into()));
    }
    Archive::build_index(root).unwrap();
    let mut db = Archive::open(root, 8 << 20).unwrap();
    let counts = "SELECT COUNT(*) FROM logdata GROUP BY name, kind LIMIT 3";
    assert_eq!(db.query(counts).unwrap().rows, vec![vec![N(2)], vec![N(1)], vec![N(1)]]);
    // The third partition cannot contain an early tuple. Its kind
    // codes are still needed by an unrestricted query on the same cache.
    assert!(db.cached_bytes() < 6 * NROWS * size_of::<u32>());
    let all = db.query("SELECT kind, COUNT(*) FROM logdata GROUP BY kind ORDER BY kind").unwrap();
    assert_eq!(all.rows, vec![vec![text("a"), N(98_310)], vec![text("b"), N(98_307)]]);
    let page = db.query("SELECT name, kind, COUNT(*) FROM logdata GROUP BY name, kind LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(page.rows, vec![vec![text("0"), text("b"), N(1)], vec![text("1"), text("a"), N(1)]]);
}

#[test]
fn ordinary_length_scans_validate_strings_before_reusing_offsets() {
    let dir = fixture();
    let root = dir.path();
    let sum = "SELECT SUM(OCTET_LENGTH(label)) FROM sales";
    let filtered = "SELECT COUNT(*), SUM(OCTET_LENGTH(label)) FROM sales WHERE label <> ''";
    let mut db = Archive::open(root, 8192).unwrap();
    assert_eq!(db.query(sum).unwrap().rows, vec![vec![decimal(18)]]);
    assert_eq!(db.query(filtered).unwrap().rows, vec![vec![N(7), decimal(18)]]);
    // Reading a spelling must upgrade any offsets-only cache entry.
    let r = db.query("SELECT label FROM sales WHERE label = 'é'").unwrap();
    assert_eq!(r.rows, vec![vec![text("é")]; 3]);

    // A tiny budget cannot retain either page. After a complete validation
    // a length-only request need not open the byte payload again.
    let mut tiny = Archive::open(root, 1).unwrap();
    let mut disabled = Archive::open(root, 0).unwrap();
    assert_eq!(tiny.query(sum).unwrap(), disabled.query(sum).unwrap());
    fs::remove_file(root.join("0/1.str")).unwrap();
    assert_eq!(tiny.query(filtered).unwrap().rows, vec![vec![N(7), decimal(18)]]);
    assert!(disabled.query(sum).is_err());
    tiny.clear();
    assert!(tiny.query(sum).is_err());

    // A failed scan cannot confer validity. Check both a malformed payload
    // and valid UTF-8 with a dictionary offset in the middle of a character.
    let part = root.join("0");
    vector(&part, "1.str", Column::Bytes(vec![0xff; 8].into()));
    assert!(tiny.query(sum).is_err());
    vector(&part, "1.str", Column::Bytes("teaétea".as_bytes().to_vec().into()));
    vector(&part, "1.off", Column::Ints(vec![0, 3, 4, 5, 8].into()));
    assert!(tiny.query(sum).is_err());
}

#[test]
fn sparse_text_filters_validate_once_and_keep_projected_spellings_query_local() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = ["8192"; 17].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 logs\n{sizes}\ngate long\nnote text\n")).unwrap();
    let prefix = "x".repeat(196_590);
    let bytes = format!("{prefix}aé-skipβb").into_bytes();
    let a = prefix.len() as i32;
    for p in 0..17 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let mut tags = vec![0u8; 8192];
        tags[..6].copy_from_slice(&[1, 1, 1, 1, 2, 2]);
        vector(&part, "0", Column::Bytes(tags.into()));
        let mut ids = vec![0u8; 8192];
        ids[..6].copy_from_slice(&[1, 2, 1, 4, 3, 3]);
        vector(&part, "1", Column::Bytes(ids.into()));
        vector(&part, "1.off", Column::Ints(vec![0, a, a + 3, a + 8, a + 11, a + 11].into()));
        vector(&part, "1.str", Column::Bytes(bytes.clone().into()));
    }
    let first = "SELECT COUNT(*), MIN(note), MAX(note) FROM logs WHERE gate = 1 AND note NOT LIKE '%skip%'";
    let second = "SELECT COUNT(*), MIN(note) FROM logs WHERE gate = 2 AND note LIKE '%β%'";
    for budget in [0, 1, 5 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for _ in 0..2 {
            assert_eq!(db.query(first).unwrap().rows, vec![vec![N(51), text(""), text("aé")]]);
            assert_eq!(db.query(second).unwrap().rows, vec![vec![N(34), text("βb")]]);
            assert!(db.cached_bytes() <= budget);
        }
        let all = db.query("SELECT COUNT(*) FROM logs WHERE note LIKE '%xxxx%'").unwrap();
        assert_eq!(all.rows, vec![vec![N(17 * (8192 - 6))]]);
    }
    // The first read must reject malformed data even in an unselected spelling.
    let mut bad = bytes;
    bad[33] = 255;
    vector(&root.join("3"), "1.str", Column::Bytes(bad.into()));
    let mut db = Archive::open(root, 1).unwrap();
    assert!(db.query(first).is_err());
    assert!(db.query(second).is_err());
}

#[test]
fn count_ranked_measures_include_every_row_of_competing_pairs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 550_013usize;
    fs::write(root.join("columns"), format!("KrustColumns1 counters\n{n} {n}\ncustomer long\nkind long\nvalue long\n")).unwrap();
    let mut sums = [0i128; 3];
    let mut counts = [0i64; 3];
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let mut customers = Vec::new();
        let mut kinds = Vec::new();
        let mut values = Vec::new();
        for i in 0..n {
            let value = (i * 2 + part) as i64 - n as i64;
            let group = match i % 64 {
                0..6 => Some(0),
                6..10 => Some(1),
                10..13 => Some(2),
                _ => None,
            };
            if let Some(k) = group {
                customers.push([7, 7, 9][k]);
                kinds.push([1, 2, 1][k]);
                sums[k] += i128::from(value);
                counts[k] += 1;
            } else {
                customers.push((i / 8 + part * 100_000 + 256) as i32);
                kinds.push((i % 8) as u8);
            }
            values.push(value);
        }
        vector(&path, "0", Column::Ints(customers.into()));
        vector(&path, "1", Column::Bytes(kinds.into()));
        vector(&path, "2", Column::Longs(values.into()));
    }
    let q = "SELECT customer,kind,COUNT(*) AS c,SUM(value),AVG(value+1) FROM counters GROUP BY customer,kind ORDER BY c DESC LIMIT 2 OFFSET 1";
    let expected: Vec<_> = [(1, 7, 2), (2, 9, 1)].into_iter().map(|(i, customer, kind)| {
        vec![N(customer), N(kind), N(counts[i]), decimal(sums[i]), Double((sums[i] + i128::from(counts[i])) as f64 / counts[i] as f64)]
    }).collect();
    for (use_index, target) in [(false, usize::MAX), (false, 64 << 20), (true, usize::MAX)] {
        if use_index { Archive::build_index(root).unwrap(); }
        let mut reader = Archive::open_with_memory_target(root, 64 << 20, target).unwrap();
        for _ in 0..2 { assert_eq!(reader.query(q).unwrap().rows, expected); }
        // Splitting a common component into near-unique tuples makes
        // the bucket bound inconclusive. All boundary ties still count.
        let ties = reader.query("SELECT customer,value,COUNT(*) AS c,SUM(kind) FROM counters GROUP BY customer,value ORDER BY c DESC LIMIT 9").unwrap();
        assert_eq!(ties.rows.len(), 9);
        for (i, row) in ties.rows.iter().enumerate() {
            assert_eq!(row, &vec![N(7), N((i * 2) as i64 - n as i64), N(1), decimal(if i < 6 { 1 } else { 2 })]);
        }
    }
}

#[test]
fn dictionary_occupancy_keeps_partial_words_and_intersects_selections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = [66_048usize, 65_537, 65_599, 65_540];
    fs::write(root.join("columns"), "KrustColumns1 visits\n66048 65537 65599 65540\nk long\nname text\n").unwrap();
    let mut bytes = Vec::new();
    let mut offsets = vec![0, 0];
    for i in 1..=1536 {
        bytes.extend_from_slice(format!("é{i}").as_bytes());
        offsets.push(bytes.len() as i32);
    }
    offsets.push(bytes.len() as i32);
    for (p, n) in sizes.into_iter().enumerate() {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let ids = (0..n).map(|i| match (i + p) % 7 {
            0 | 1 => (1 + i % 1536) as i16,
            2 => 1537,
            _ => 0,
        }).collect();
        vector(&path, "0", Column::Bytes((0..n).map(|i| (i % 53) as u8).collect()));
        vector(&path, "1", Column::Shorts(ids));
        vector(&path, "1.str", Column::Bytes(bytes.clone().into()));
        vector(&path, "1.off", Column::Ints(offsets.clone().into()));
    }
    let sql = [
        "SELECT COUNT(*) FROM visits WHERE name <> ''",
        "SELECT COUNT(*) FROM visits WHERE name = ''",
        "SELECT k, COUNT(*) FROM visits WHERE name <> '' GROUP BY k ORDER BY k",
        "SELECT k, COUNT(*) FROM visits WHERE k < 10 AND name = '' GROUP BY k ORDER BY k",
        "SELECT COUNT(*), SUM(OCTET_LENGTH(name)) FROM visits WHERE k > 48 AND name <> ''",
        "SELECT name, COUNT(*) FROM visits WHERE name <> '' GROUP BY name ORDER BY name LIMIT 8",
        "SELECT COUNT(*) FROM visits WHERE name = '' AND name <> ''",
        "SELECT name FROM visits WHERE name <> '' LIMIT 4 OFFSET 13",
    ];
    let mut direct = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = sql.iter().map(|q| direct.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    let flags = root.join("scan/1.occupancy");
    assert!(flags.is_file());
    for budget in [0, 1024, 8 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for i in (0..sql.len()).chain((0..sql.len()).rev()) {
            assert_eq!(reader.query(sql[i]).unwrap(), expected[i], "{}", sql[i]);
            assert!(reader.cached_bytes() <= budget);
        }
    }
    let mut bytes = fs::read(&flags).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(flags, bytes).unwrap();
    assert!(Archive::open(root, 0).unwrap().query(sql[0]).is_err());
}

#[test]
fn large_dictionaries_validate_multibyte_sequences_across_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 logs\n3\nlabel text\n").unwrap();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    vector(&part, "0", Column::Bytes(vec![0, 1, 2].into()));
    let query = || Archive::open(root, 4096).unwrap().query("SELECT SUM(OCTET_LENGTH(label)) FROM logs");
    for at in [31, 63, 127, 255, 1023] {
        let mut bytes = "a".repeat(at).into_bytes();
        bytes.extend_from_slice("🦀é".as_bytes());
        bytes.extend_from_slice(&[b'z'; 73]);
        let len = bytes.len() as i32;
        vector(&part, "0.str", Column::Bytes(bytes.clone().into()));
        vector(&part, "0.off", Column::Ints(vec![0, at as i32, at as i32 + 4, len].into()));
        assert_eq!(query().unwrap().rows, vec![vec![decimal(i128::from(len))]]);

        vector(&part, "0.off", Column::Ints(vec![0, at as i32, at as i32 + 3, len].into()));
        assert!(query().is_err());
        vector(&part, "0.off", Column::Ints(vec![0, at as i32, at as i32 + 4, len].into()));
        bytes[at + 1] = b'z';
        vector(&part, "0.str", Column::Bytes(bytes.into()));
        assert!(query().is_err());
    }
}

#[test]
fn clustered_lengths_filter_each_empty_spelling_and_merge_repeated_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 logs\n65011 65011\nsite long\nkind text\nother long\n").unwrap();
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let keys: Vec<_> = (0..65_011).map(|i| (i / 8111 + part) % 5 - 2).collect();
        let ids: Vec<_> = keys.iter().enumerate().map(|(i, &k)| {
            if k == 2 { (i % 2 * 2) as u8 } else { (i % 4) as u8 }
        }).collect();
        vector(&path, "0", Column::Ints(keys.into()));
        vector(&path, "1", Column::Bytes(ids.into()));
        vector(&path, "1.off", Column::Ints(vec![0, 0, 1, 1, 3].into()));
        vector(&path, "1.str", Column::Bytes("aé".as_bytes().to_vec().into()));
        vector(&path, "2", Column::Shorts((0..65_011).map(|i| (i % 7) as i16).collect()));
    }
    let cases = [
        "SELECT site, COUNT(*), AVG(OCTET_LENGTH(kind)) FROM logs WHERE kind <> '' GROUP BY site ORDER BY 3 DESC",
        "SELECT SUM(OCTET_LENGTH(kind)), site FROM logs GROUP BY site ORDER BY 2",
        "SELECT site, SUM(OCTET_LENGTH(kind)), COUNT(*) FROM logs WHERE kind <> '' GROUP BY site HAVING COUNT(*) > 100 ORDER BY 3 LIMIT 2 OFFSET 1",
        "SELECT other, COUNT(*), AVG(OCTET_LENGTH(kind)) FROM logs GROUP BY other ORDER BY 1",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = cases.iter().map(|q| plain.query(q).unwrap().rows).collect();
    Archive::build_index(root).unwrap();
    let mut db = Archive::open(root, 2 << 20).unwrap();
    for (i, q) in cases.iter().enumerate() {
        assert_eq!(db.query(q).unwrap().rows, expected[i], "{q}");
    }
    let mut complete = Archive::open(root, 0).unwrap();
    let query = "SELECT kind FROM logs WHERE site = -2 LIMIT 12";
    assert_eq!(db.query(query).unwrap().rows, complete.query(query).unwrap().rows);
}

#[test]
fn numeric_windows_never_supply_unread_rows_to_later_queries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n69009 69009\nsite long\nreading long\nstamp long\n").unwrap();
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let sites: Vec<_> = (0..69_009).map(|i| (part * 4 + i / 18_007) as u8).collect();
        let readings: Vec<_> = (0..69_009).map(|i| 5_000_000_000 + i64::from(part * 69_009 + i)).collect();
        let stamps: Vec<_> = (0..69_009).map(|i| i - 30_000).collect();
        vector(&path, "0", Column::Bytes(sites.into()));
        vector(&path, "1", Column::Longs(readings.into()));
        vector(&path, "2", Column::Ints(stamps.into()));
    }
    let cases = [
        "SELECT MIN(stamp), SUM(reading) FROM events WHERE site = 2",
        "SELECT COUNT(*), SUM(reading) FROM events WHERE stamp > 7000 AND site = 2",
        "SELECT SUM(reading), MAX(stamp) FROM events WHERE site = 3",
        "SELECT SUM(stamp), MAX(reading) FROM events WHERE site = 0",
        "SELECT site, COUNT(*) FROM events WHERE reading = 5000020000 AND site = 1 GROUP BY site",
        "SELECT COUNT(DISTINCT reading), SUM(stamp) FROM events",
        "SELECT MIN(reading), SUM(stamp), SUM(reading) FROM events WHERE site = 5",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = cases.iter().map(|q| plain.query(q).unwrap().rows).collect();
    Archive::build_index(root).unwrap();
    for capacity in [0, 700_000, 4 << 20] {
        let mut db = Archive::open(root, capacity).unwrap();
        for i in (0..cases.len()).chain((0..cases.len()).rev()) {
            assert_eq!(db.query(cases[i]).unwrap().rows, expected[i], "{}", cases[i]);
            assert!(db.cached_bytes() <= capacity);
        }
    }
}

#[test]
fn narrow_windows_keep_signed_values_and_reopen_disjoint_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 180_017;
    fs::write(root.join("columns"), format!("KrustColumns1 samples\n{n} {n}\nzone long\ndepth long\n")).unwrap();
    for p in 0..2 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let zones = (0..n).map(|i| (p * 5 + i / 40_000) as u8).collect();
        let depths = (0..n).map(|i| (i % 53_000 - 30_000) as i16).collect();
        vector(&path, "0", Column::Bytes(zones));
        vector(&path, "1", Column::Shorts(depths));
    }
    let cases = [
        "SELECT COUNT(*),SUM(depth) FROM samples WHERE zone = 3",
        "SELECT MIN(depth),MAX(depth) FROM samples WHERE zone = 0",
        "SELECT SUM(depth) FROM samples WHERE zone = 2 AND depth < 0",
        "SELECT COUNT(DISTINCT depth) FROM samples WHERE zone = 4",
        "SELECT COUNT(DISTINCT depth),SUM(depth) FROM samples",
    ];
    let mut db = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = cases.iter().map(|q| db.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    for budget in [0, 8 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for (q, answer) in cases.iter().zip(&expected) {
            assert_eq!(&db.query(q).unwrap(), answer);
            assert!(db.cached_bytes() <= budget);
        }
    }
}

#[test]
fn filtered_order_expands_past_empty_end_partitions_and_reuses_full_projections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = ["33001"; 6].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 ticks\n{sizes}\nstamp long\nkind long\nprice long\nlabel text\n")).unwrap();
    for part in 0..6 {
        let folder = root.join(part.to_string());
        fs::create_dir(&folder).unwrap();
        let rows = 33_001;
        let stamps = (0..rows).map(|i| (5 - part) * rows + i).collect::<Vec<i32>>();
        let flags = stamps.iter().map(|&t| u8::from(t >= rows && t < 5 * rows && t % 5001 == 0)).collect::<Vec<_>>();
        let prices = stamps.iter().map(|&t| 7 * t - 81).collect::<Vec<_>>();
        vector(&folder, "0", Column::Ints(stamps.into()));
        vector(&folder, "1", Column::Bytes(flags.into()));
        vector(&folder, "2", Column::Ints(prices.into()));
        vector(&folder, "3", Column::Bytes(vec![0; rows as usize].into()));
        vector(&folder, "3.off", Column::Ints(vec![0, 1].into()));
        vector(&folder, "3.str", Column::Bytes(vec![b'x'].into()));
    }
    let ascending: Vec<_> = (33001..5*33001).filter(|i| i%5001 == 0)
        .map(|i| vec![N(i), N(7 * i - 81), text("x")]).collect();
    let mut descending = ascending.clone();
    descending.reverse();
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        for bytes in [0, 65536, 16 << 20] {
            let mut db = Archive::open(root, bytes).unwrap();
            db.query("SELECT SUM(price), MIN(label) FROM ticks").unwrap();
            for (order, expected) in [("DESC", &descending), ("ASC", &ascending), ("DESC", &descending)] {
                let q = format!("SELECT stamp,price,label FROM ticks WHERE kind = 1 ORDER BY stamp {order} LIMIT 12 OFFSET 4");
                assert_eq!(db.query(&q).unwrap().rows, expected[4..16]);
                assert!(db.cached_bytes() <= bytes);
            }
        }
    }
}

#[test]
fn ordered_seek_retries_a_sparse_prefix_and_keeps_secondary_ties() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 logs\n68001 68001\nstamp long\nlabel text\nseq long\n").unwrap();
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let seq: Vec<i32> = (0..68_001).map(|i| i + part * 68_001).collect();
        // Only seven rows per block have early timestamps. The first
        // wave has no qualifying labels and the next one has ties.
        let stamps: Vec<_> = seq.iter().map(|&i| {
            if (i - part * 68_001) % 1024 < 7 { i / 1024 } else { 100_000 + i / 7 }
        }).collect();
        let ids: Vec<_> = seq.iter().map(|&i| if i < 45_000 { 0 } else { 1 + (i % 3) as u8 }).collect();
        vector(&path, "0", Column::Ints(stamps.into()));
        vector(&path, "1", Column::Bytes(ids.into()));
        vector(&path, "1.off", Column::Ints(vec![0, 0, 1, 2, 3].into()));
        vector(&path, "1.str", Column::Bytes(b"abc".to_vec().into()));
        vector(&path, "2", Column::Ints(seq.into()));
    }
    let queries = [
        "SELECT seq, label FROM logs WHERE label <> '' ORDER BY stamp, label DESC LIMIT 9 OFFSET 1",
        "SELECT seq FROM logs WHERE label = '' ORDER BY stamp DESC, seq LIMIT 7 OFFSET 3",
        "SELECT seq FROM logs WHERE label <> '' ORDER BY stamp DESC LIMIT 9",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| plain.query(q).unwrap().rows).collect();
    Archive::build_index(root).unwrap();
    for capacity in [0, 4 << 20] {
        let mut db = Archive::open(root, capacity).unwrap();
        for (i, query) in queries.iter().enumerate() {
            assert_eq!(db.query(query).unwrap().rows, expected[i]);
        }
    }
}

#[test]
fn numeric_bounds_require_whole_qualifying_partitions() {
    let dir = fixture();
    Archive::build_index(dir.path()).unwrap();
    let mut db = Archive::open(dir.path(), 1 << 20).unwrap();
    let extrema = "SELECT COUNT(*), MIN(qty + 1), MAX(qty - 2) FROM sales";
    assert_eq!(db.query(extrema).unwrap().rows, vec![vec![N(9), N(-1), N(7)]]);
    assert_eq!(db.cached_bytes(), 0);
    assert_eq!(db.query(&format!("{extrema} WHERE ts > 5000")).unwrap().rows, vec![vec![N(0), Null, Null]]);
    assert_eq!(db.query(&format!("{extrema} WHERE id = 1")).unwrap().rows, vec![vec![N(3), N(-1), N(5)]]);
    assert_eq!(db.query("SELECT MIN(qty), MAX(qty), SUM(qty) FROM sales").unwrap().rows,
        vec![vec![N(-2), N(9), decimal(30)]]);
    assert!(db.query("SELECT MAX(qty + 9223372036854775807) FROM sales").is_err());
}

#[test]
fn byte_histograms_keep_first_rows_across_blocks_and_partitions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n65539 65539 65539\nk long\n").unwrap();
    for part in 0..3 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        let mut keys = vec![0u8; 65_539];
        keys[1] = 204;
        keys[1023] = 2;
        keys[1024] = 255;
        keys[65_537] = 2;
        keys[65_538] = 204;
        vector(&path, "0", Column::Bytes(keys.into()));
    }
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut db = Archive::open(root, 1 << 20).unwrap();
        let r = db.query("SELECT k, COUNT(*) FROM events WHERE k <> 0 GROUP BY k ORDER BY 2 DESC").unwrap();
        assert_eq!(r.rows, vec![vec![N(204), N(6)], vec![N(2), N(6)], vec![N(255), N(3)]]);
        let r = db.query("SELECT k, COUNT(*) FROM events WHERE k > -1 GROUP BY k HAVING COUNT(*) > 3 ORDER BY 2 DESC LIMIT 1 OFFSET 1").unwrap();
        assert_eq!(r.rows, vec![vec![N(204), N(6)]]);
        let r = db.query("SELECT k, COUNT(*) FROM events WHERE k >= 256 GROUP BY k").unwrap();
        assert!(r.rows.is_empty());
        let r = db.query("SELECT COUNT(*) FROM events WHERE k IN (2,255) GROUP BY k ORDER BY 1").unwrap();
        assert_eq!(r.rows, vec![vec![N(3)], vec![N(6)]]);
    }
}

#[test]
fn pruned_partitions_never_open_a_wide_equality_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n4 4\ntenant long\nitem long\nstate long\n").unwrap();
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        vector(&path, "0", Column::Bytes(vec![part; 4].into()));
        vector(&path, "1", Column::Longs(vec![9_000_000_000, 4, 9_000_000_000, 9_000_000_000].into()));
        vector(&path, "2", Column::Shorts(vec![-1, 3, 4, 3].into()));
    }
    Archive::build_index(root).unwrap();
    fs::remove_file(root.join("0/1")).unwrap();
    let mut db = Archive::open(root, 0).unwrap();
    let r = db.query("SELECT state, COUNT(*) FROM events WHERE item = 9000000000 AND state IN (-1,3) AND tenant = 1 GROUP BY state ORDER BY 1").unwrap();
    assert_eq!(r.rows, vec![vec![N(-1), N(1)], vec![N(3), N(1)]]);
    assert!(db.query("SELECT state FROM events WHERE item = 9000000000 AND tenant = 0").is_err());
}

#[test]
fn ordered_blocks_prune_predicate_columns_only_when_proven() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n2049 2049\nid long\nflag long\n").unwrap();
    for i in 0..2 {
        let part = root.join(i.to_string());
        fs::create_dir(&part).unwrap();
        let values: Vec<i64> = (0..2049).map(|x| x + 50_000 * i).collect();
        vector(&part, "0", Column::Longs(values.into()));
        if i == 0 {
            vector(&part, "1", Column::Bytes((0..2049).map(|x| u8::from(x >= 1020)).collect::<Vec<_>>().into()));
        }
    }
    let mut db = Archive::open(root, 0).unwrap();
    let r = db.query("SELECT id FROM t WHERE flag = 1 ORDER BY id + 8 LIMIT 3 OFFSET 3").unwrap();
    assert_eq!(r.rows, vec![vec![N(1023)], vec![N(1024)], vec![N(1025)]]);
    // The last partition has no flag file. Descending order needs that
    // partition and must propagate the read error.
    assert!(db.query("SELECT id FROM t WHERE flag = 1 ORDER BY id DESC LIMIT 1").is_err());
}

#[test]
fn dictionary_top_k_handles_unused_codes_and_duplicate_spellings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n2051\nid long\nlabel text\n").unwrap();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    vector(&part, "0", Column::Longs((0..2051).collect::<Vec<_>>().into()));
    // Code 0 has the smallest spelling but no rows. Codes 1 and 2 tie.
    let codes: Vec<u8> = (0..2051).map(|i| [2, 3, 1, 4][i % 4]).collect();
    vector(&part, "1", Column::Bytes(codes.into()));
    vector(&part, "1.off", Column::Ints(vec![0, 1, 2, 3, 3, 4].into()));
    vector(&part, "1.str", Column::Bytes(b"abbc".to_vec().into()));
    let mut db = Archive::open(root, 0).unwrap();
    let r = db.query("SELECT id FROM t WHERE label <> '' ORDER BY label LIMIT 1").unwrap();
    assert_eq!(r.rows, vec![vec![N(0)]]);
    let r = db.query("SELECT id FROM t WHERE label <> '' ORDER BY label LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(r.rows, vec![vec![N(2)], vec![N(4)]]);
    let r = db.query("SELECT label, id FROM t ORDER BY label DESC LIMIT 2").unwrap();
    assert_eq!(r.rows, vec![vec![text("c"), N(3)], vec![text("c"), N(7)]]);
}

#[test]
fn bounded_text_ranking_rechecks_more_spellings_than_hash_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n10011 10011 10011\nk text\n").unwrap();
    for p in 0..3 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let mut bytes = Vec::new();
        let mut offsets = vec![0i32];
        let mut codes = Vec::new();
        // More keys than the small 4096-bucket sketch can distinguish.
        // The common key wins overall without ever winning a partition.
        for i in 0..5000i32 {
            bytes.extend(format!("word-{i:04}").bytes());
            offsets.push(bytes.len() as i32);
            codes.extend([i, i]);
        }
        for (name, count) in [("common".to_owned(), 4), (format!("local-{p}"), 7)] {
            codes.extend(std::iter::repeat_n(offsets.len() as i32 - 1, count));
            bytes.extend(name.bytes());
            offsets.push(bytes.len() as i32);
        }
        vector(&part, "0", Column::Ints(codes.into()));
        vector(&part, "0.off", Column::Ints(offsets.into()));
        vector(&part, "0.str", Column::Bytes(bytes.into()));
    }
    let mut db = Archive::open_with_memory_target(root, 1 << 20, 1 << 18).unwrap();
    let result = db.query("SELECT k, COUNT(*) AS n FROM t GROUP BY k ORDER BY n DESC, k LIMIT 6").unwrap();
    assert_eq!(result.rows, vec![
        vec![text("common"), N(12)], vec![text("local-0"), N(7)],
        vec![text("local-1"), N(7)], vec![text("local-2"), N(7)],
        vec![text("word-0000"), N(6)], vec![text("word-0001"), N(6)],
    ]);
    assert_eq!(db.cached_bytes(), 0);
}

#[test]
fn selective_text_replay_combines_weights_and_checks_exact_spellings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = ["12288"; 4].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 t\n{sizes}\nkeyname text\n")).unwrap();
    for p in 0..4 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let mut ids = Vec::new();
        let mut ends = vec![0];
        let mut bytes = Vec::new();
        for (raw, n) in [("é", 509), ("", 501), ("猫", 400), ("é", 12), ("earliest", 400)] {
            ids.extend(std::iter::repeat_n(ends.len() as i32 - 1, n));
            bytes.extend_from_slice(raw.as_bytes());
            ends.push(bytes.len() as i32);
        }
        while ids.len() < 12_288 {
            ids.push(ends.len() as i32 - 1);
            bytes.extend_from_slice(format!("part-{p}-{}", ids.len()).as_bytes());
            ends.push(bytes.len() as i32);
        }
        vector(&part, "0", Column::Ints(ids.into()));
        vector(&part, "0.off", Column::Ints(ends.into()));
        vector(&part, "0.str", Column::Bytes(bytes.into()));
    }
    let sql = [
        "SELECT keyname, COUNT(*) FROM t GROUP BY keyname ORDER BY 2 DESC LIMIT 3 OFFSET 1",
        "SELECT keyname,COUNT(*),MIN(keyname),MAX(keyname),SUM(octet_length(keyname)) FROM t WHERE keyname <> '' GROUP BY keyname HAVING COUNT(*) >= 1600 ORDER BY 2 DESC",
        "SELECT keyname, COUNT(*), AVG(octet_length(keyname)) FROM t GROUP BY keyname HAVING COUNT(*) = 1600 ORDER BY 1 DESC",
    ];
    let mut normal = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = sql.iter().map(|q| normal.query(q).unwrap()).collect();
    assert_eq!(expected[0].rows, vec![vec![text(""), N(2004)], vec![text("猫"), N(1600)], vec![text("earliest"), N(1600)]]);
    for limit in [1 << 18, 2 << 20] {
        let mut small = Archive::open_with_memory_target(root, 0, limit).unwrap();
        for (q, want) in sql.iter().zip(&expected) {
            assert_eq!(&small.query(q).unwrap(), want, "{q}");
        }
    }
}

#[test]
fn small_memory_text_groups_check_exact_bytes_weights_ties_and_empty_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 pages\n16387 16387 16387 16387\nlink text\n").unwrap();
    for p in 0..4 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        // Local IDs are unsorted, include a duplicate, and contain an
        // unused spelling. Different paths can share a normalized host.
        let names = [
            "", "http://a/path", "https://www.a/é", "http://b/m", "http://b/m",
            "http://c/", "http://a/\n", "猫", "unused",
        ];
        let mut ends = vec![0];
        for s in names { ends.push(ends.last().unwrap() + s.len() as i32); }
        let ids: Vec<u8> = (0..16387).map(|i| ((i + p) % 8) as u8).collect();
        vector(&path, "0", Column::Bytes(ids.into()));
        vector(&path, "0.off", Column::Ints(ends.into()));
        vector(&path, "0.str", Column::Bytes(names.concat().into_bytes().into()));
    }
    assert!(Archive::open_with_memory_target(root, 32, 0).is_err());
    let queries = [
        "SELECT link, COUNT(*) AS n FROM pages GROUP BY link ORDER BY n DESC LIMIT 2",
        "SELECT 1, link, COUNT(*) AS n FROM pages GROUP BY 1, link ORDER BY n DESC LIMIT 3 OFFSET 1",
        "SELECT link, COUNT(*) AS n FROM pages WHERE link <> '' GROUP BY link ORDER BY n DESC, link LIMIT 6",
        "SELECT url_host(link) AS h, COUNT(*) AS n, MIN(link), MAX(link), SUM(octet_length(link)), AVG(octet_length(link)) FROM pages WHERE link <> '' GROUP BY h HAVING COUNT(*) > 9000 ORDER BY n DESC",
        "SELECT url_host(link) AS h, COUNT(*) AS n FROM pages GROUP BY h HAVING COUNT(*) >= 8000 ORDER BY h",
        "SELECT url_host(link) AS h, COUNT(*) FROM pages GROUP BY h HAVING COUNT(*) = 8192 ORDER BY h",
        "SELECT link, COUNT(*) AS n FROM pages GROUP BY link ORDER BY n DESC LIMIT 20",
        "SELECT link, COUNT(*) AS n FROM pages GROUP BY link ORDER BY n LIMIT 3",
        "SELECT link, COUNT(*) AS n FROM pages GROUP BY link HAVING COUNT(*) > 70000 ORDER BY n DESC LIMIT 3",
    ];
    let mut control = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| control.query(q).unwrap()).collect();
    assert_eq!(expected[0].rows[0][0], text("http://b/m"));
    assert_eq!(expected[3].rows.len(), 2);
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        for budget in [0, 4096, 1 << 26] {
            let mut db = Archive::open_with_memory_target(root, budget, 1024).unwrap();
            for (q, want) in queries.iter().zip(&expected) {
                assert_eq!(&db.query(q).unwrap(), want, "{q}");
                assert!(db.cached_bytes() <= budget.min(512));
            }
            db.clear();
            assert_eq!(db.cached_bytes(), 0);
        }
    }
}

#[test]
fn adjacent_host_keys_keep_exact_extrema_across_disjoint_runs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 sites\n9 9\naddress text\n").unwrap();
    for p in 0..2 {
        let folder = root.join(p.to_string());
        fs::create_dir(&folder).unwrap();
        let words = [
            "".to_owned(), format!("http://a/{p}"), "http://a/b".to_owned(), "http://b/x".to_owned(),
            "http://www.a/c".to_owned(), "https://a/end".to_owned(), format!("https://a/z{p}"),
        ];
        let mut ends = vec![0];
        for s in &words { ends.push(ends.last().unwrap() + s.len() as i32); }
        vector(&folder, "0", Column::Bytes(vec![6, 2, 1, 3, 0, 5, 4, 4, 2].into()));
        vector(&folder, "0.off", Column::Ints(ends.into()));
        vector(&folder, "0.str", Column::Bytes(words.concat().into_bytes().into()));
    }
    let query = "SELECT url_host(address) AS site, COUNT(*), MIN(address), MAX(address) FROM sites WHERE address <> '' GROUP BY site ORDER BY site";
    let expected = vec![
        vec![text("a"), N(14), text("http://a/0"), text("https://a/z1")],
        vec![text("b"), N(2), text("http://b/x"), text("http://b/x")],
    ];
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut db = Archive::open(root, 4096).unwrap();
        assert_eq!(db.query(query).unwrap().rows, expected);
    }
}

#[test]
fn host_groups_filter_empty_spellings_and_preserve_unmatched_paths() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 visits\n10\nurl text\nid long\n").unwrap();
    let p = root.join("0");
    fs::create_dir(&p).unwrap();
    let dict = ["", "http://x/r", "http://x/r\ns", "http://x/a", "https://www.x/é",
                "http://xy/b", "http://x", "x", "http://www./p", "http://x/z"];
    let mut off = vec![0];
    for s in dict { off.push(off.last().unwrap() + s.len() as i32); }
    vector(&p, "0", Column::Bytes(vec![0, 1, 3, 2, 4, 5, 6, 7, 8, 1].into()));
    vector(&p, "0.off", Column::Ints(off.into()));
    vector(&p, "0.str", Column::Bytes(dict.concat().into_bytes().into()));
    vector(&p, "1", Column::Bytes((0..10u8).collect::<Vec<_>>().into()));
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut db = Archive::open(root, 4096).unwrap();
        let groups = db.query("SELECT url_host(url) AS k, COUNT(*), MIN(url), MAX(url) FROM visits WHERE url <> '' GROUP BY k ORDER BY 2 DESC, k").unwrap();
        assert_eq!(groups.rows, vec![
            vec![text("x"), N(5), text("http://x/a"), text("x")],
            vec![text("http://x"), N(1), text("http://x"), text("http://x")],
            vec![text("http://x/r\ns"), N(1), text("http://x/r\ns"), text("http://x/r\ns")],
            vec![text("www."), N(1), text("http://www./p"), text("http://www./p")],
            vec![text("xy"), N(1), text("http://xy/b"), text("http://xy/b")],
        ]);
        let sum = db.query("SELECT url_host(url) AS k, SUM(id) FROM visits WHERE url <> '' GROUP BY k HAVING COUNT(*) > 1").unwrap();
        assert_eq!(sum.rows, vec![vec![text("x"), decimal(23)]]);
    }
}

#[test]
fn indexed_group_keys_are_only_decoded_after_ranking() {
    let dir = fixture();
    let root = dir.path();
    let sql = [
        "SELECT label, COUNT(*) FROM sales WHERE label <> '' AND ts < 0 GROUP BY label",
        "SELECT count(distinct label) FROM sales WHERE ts > 3000",
        "SELECT label, count(*) FROM sales WHERE ts < -100 GROUP BY label",
        "SELECT count(distinct label), count(*) FROM sales",
        "SELECT count(*) FROM sales WHERE label = ''",
        "SELECT label, count(*) AS n, count(distinct id) FROM sales WHERE label <> '' GROUP BY label ORDER BY n DESC",
        "SELECT id, label, label AS again, count(*) AS n FROM sales GROUP BY label,id ORDER BY n DESC LIMIT 5",
        "SELECT id, count(distinct label) FROM sales GROUP BY id ORDER BY 2 DESC",
        "SELECT label, count(*) FROM sales GROUP BY label ORDER BY label DESC",
        "SELECT label, count(*) FROM sales GROUP BY label ORDER BY 2 DESC, label LIMIT 1 OFFSET 1",
        "SELECT CASE WHEN id = 3 THEN label ELSE '' END AS k, COUNT(*) FROM sales GROUP BY k ORDER BY 2 DESC",
        "SELECT CASE WHEN id = 3 THEN label ELSE '' END AS k, COUNT(*) FROM sales GROUP BY k ORDER BY k",
        "SELECT id, CASE WHEN qty = 5 AND id = 2 THEN label ELSE '' END AS k, COUNT(*) FROM sales GROUP BY id,k ORDER BY 3 DESC LIMIT 3 OFFSET 1",
        "SELECT CASE WHEN id = 1 THEN label ELSE '' END AS k, COUNT(*), MIN(label) FROM sales GROUP BY k ORDER BY 2 DESC",
        "SELECT CASE WHEN id = 1 THEN label ELSE '' END AS k, COUNT(*) FROM sales WHERE ts < 0 GROUP BY k",
        "SELECT CASE WHEN id = 1 THEN label ELSE '' END AS k, COUNT(*) FROM sales WHERE ts > 3601 GROUP BY k",
        "SELECT count(*), sum(octet_length(label)), avg(octet_length(label)) FROM sales WHERE label <> ''",
        "SELECT min(label), max(label), sum(octet_length(label)) FROM sales",
        "SELECT id, avg(octet_length(label)) FROM sales GROUP BY id ORDER BY 1",
        "SELECT count(*) FROM sales WHERE label LIKE '%é%'",
        "SELECT label FROM sales WHERE label <> '' ORDER BY label",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = sql.iter().map(|q| plain.query(q).unwrap_or_else(|e| panic!("{q}: {e}"))).collect();
    Archive::build_index(root).unwrap();
    assert!(Archive::build_index(root).is_err());
    for capacity in [0, 12, 4096] {
        let mut db = Archive::open(root, capacity).unwrap();
        for i in (0..sql.len()).chain((0..sql.len()).rev()) {
            let actual = db.query(sql[i]).unwrap();
            assert_eq!(actual.fields, expected[i].fields, "{}", sql[i]);
            assert_eq!(actual.rows, expected[i].rows, "{}", sql[i]);
            assert!(db.cached_bytes() <= capacity);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
}

#[test]
fn conditional_keys_synthesize_empty_and_decode_long_pages_after_offset() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 names\n96\nflag long\nlabel text\n").unwrap();
    let p = root.join("0");
    fs::create_dir(&p).unwrap();
    let vals: Vec<_> = (0..96).map(|i| format!("n{i:02}")).collect();
    vector(&p, "0", Column::Bytes((0..96).map(|i| u8::from(i % 4 != 0)).collect::<Vec<_>>().into()));
    vector(&p, "1", Column::Bytes((0..96u8).collect::<Vec<_>>().into()));
    vector(&p, "1.off", Column::Ints((0..=96).map(|i| 3 * i).collect::<Vec<_>>().into()));
    vector(&p, "1.str", Column::Bytes(vals.concat().into_bytes().into()));
    let queries = [
        "SELECT CASE WHEN flag=1 THEN label ELSE '' END AS k, COUNT(*) FROM names GROUP BY k ORDER BY 2 DESC LIMIT 50 OFFSET 2",
        "SELECT CASE WHEN flag=1 THEN label ELSE '' END AS k, COUNT(*) FROM names GROUP BY k ORDER BY 2 DESC LIMIT 5",
        "SELECT CASE WHEN flag=1 THEN label ELSE '' END AS k, COUNT(*) FROM names GROUP BY k ORDER BY k DESC LIMIT 10",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| plain.query(q).unwrap()).collect();
    assert_eq!(expected[1].rows[0], vec![text(""), N(24)]);
    Archive::build_index(root).unwrap();
    for budget in [0, 2048, 65536] {
        let mut db = Archive::open(root, budget).unwrap();
        for (q, result) in queries.iter().zip(&expected) {
            assert_eq!(&db.query(q).unwrap(), result);
            assert!(db.cached_bytes() <= budget);
        }
    }
}

#[test]
fn wide_pair_ranking_retains_rare_duplicates_and_earliest_singletons() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 65_536usize;
    fs::write(root.join("columns"), format!("KrustColumns1 events\n{n}\na long\nb long\nv long\n")).unwrap();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    let mut a: Vec<_> = (0..n as i64).collect();
    let mut b: Vec<u8> = (0..n).map(|i| (i % 17) as u8).collect();
    a[0] = i64::MIN;
    a[1] = i64::MAX;
    for (i, original) in [(32_700, 17), (50_001, 23), (65_532, 17)] {
        a[i] = a[original];
        b[i] = b[original];
    }
    a[60_000] = 17; // same first component, different second component
    vector(&part, "0", Column::Longs(a.into()));
    vector(&part, "1", Column::Bytes(b.into()));
    vector(&part, "2", Column::Ints((0..n as i32).collect()));
    let query = "SELECT a,b,COUNT(*) AS n,SUM(v) FROM events GROUP BY a,b ORDER BY n DESC LIMIT 4";
    let want = vec![
        vec![N(17), N(0), N(3), decimal(17 + 32_700 + 65_532)],
        vec![N(23), N(6), N(2), decimal(23 + 50_001)],
        vec![N(i64::MIN), N(0), N(1), decimal(0)],
        vec![N(i64::MAX), N(1), N(1), decimal(1)],
    ];
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        for budget in [0, 1 << 20] {
            let mut db = Archive::open(root, budget).unwrap();
            assert_eq!(db.query(query).unwrap().rows, want);
            assert_eq!(db.query(&format!("{query} OFFSET 1")).unwrap().rows[..3], want[1..]);
            let mut small = Archive::open_with_memory_target(root, budget, 1 << 20).unwrap();
            assert_eq!(small.query(query).unwrap().rows, want);
            assert_eq!(small.query(&format!("{query} OFFSET 1")).unwrap().rows[..3], want[1..]);
            assert!(small.cached_bytes() <= budget.min(1 << 16));
            if indexed && budget != 0 {
                for _ in 0..2 {
                    small.query("SELECT SUM(v) FROM events").unwrap();
                    assert!(small.cached_bytes() >= n * 4);
                    small.query("SELECT SUM(a), SUM(b), SUM(v) FROM events").unwrap();
                    assert!(small.cached_bytes() <= 1 << 16);
                }
            }
        }
    }
}

#[test]
fn constrained_equality_scans_keep_filters_distinct_keys_and_measures_separate() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 32_771usize;
    fs::write(root.join("columns"), format!(
        "KrustColumns1 t\n{n} {n} {n}\na long\nb long\nlabel text\nvalue long\n"
    )).unwrap();
    for p in 0..3 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let mut a = Vec::new();
        let mut b = Vec::new();
        let mut ids = Vec::new();
        let mut values = Vec::new();
        for i in 0..n {
            let pos = i + p * n;
            a.push(match pos % 149 {
                0 => i64::MIN,
                1 => i64::MAX,
                v => v as i64 * 7_000_000_000 - 280_000_000_000,
            });
            b.push((i % 51) as i16 - 23);
            ids.push(((pos + p) % 5) as u8);
            values.push((pos as i32 - 41_000) * 19);
        }
        vector(&part, "0", Column::Longs(a.into()));
        vector(&part, "1", Column::Shorts(b.into()));
        vector(&part, "2", Column::Bytes(ids.into()));
        let words = if p == 1 { ["w", "", "é", "ab", "é"] } else { ["", "é", "w", "", "ab"] };
        let mut off = vec![0];
        for word in words { off.push(*off.last().unwrap() + word.len() as i32); }
        vector(&part, "2.off", Column::Ints(off.into()));
        vector(&part, "2.str", Column::Bytes(words.concat().into_bytes().into()));
        vector(&part, "3", Column::Ints(values.into()));
    }
    let queries = [
        "SELECT COUNT(DISTINCT a), COUNT(DISTINCT label) FROM t",
        "SELECT b, COUNT(DISTINCT a) AS n FROM t GROUP BY b ORDER BY n DESC LIMIT 4",
        "SELECT b, SUM(value), COUNT(*), COUNT(DISTINCT a) FROM t GROUP BY b ORDER BY 3 DESC LIMIT 7",
        "SELECT label, COUNT(DISTINCT a) AS n FROM t WHERE label <> '' GROUP BY label ORDER BY n DESC LIMIT 2",
        "SELECT a,label,COUNT(*) AS n FROM t GROUP BY a,label ORDER BY n DESC LIMIT 3 OFFSET 1",
        "SELECT label,a,COUNT(*) FROM t GROUP BY label,a LIMIT 7",
        "SELECT b, label, COUNT(DISTINCT a) FROM t WHERE label <> '' GROUP BY b,label ORDER BY 3 DESC LIMIT 5",
        "SELECT b, COUNT(DISTINCT a), SUM(b) FROM t WHERE label LIKE '%a%' GROUP BY b ORDER BY 2 DESC LIMIT 9",
        "SELECT label, COUNT(*), MIN(label), SUM(b) FROM t WHERE label <> '' GROUP BY label ORDER BY 2 DESC",
        "SELECT b,COUNT(*) FROM t GROUP BY b ORDER BY b",
        "SELECT a, COUNT(DISTINCT a) FROM t WHERE value > 0 GROUP BY a ORDER BY a LIMIT 6",
    ];
    let mut normal = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| normal.query(q).unwrap()).collect();
    assert_eq!(expected[0].rows, vec![vec![N(149), N(4)]]);
    for budget in [0, 1 << 25] {
        let mut db = Archive::open_with_memory_target(root, budget, 1 << 20).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget.min(1 << 18));
        }
    }
}

#[test]
fn low_memory_pair_ranking_merges_passes_before_offset_and_measure_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = ["65537"; 10].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 t\n{sizes}\na long\nb long\nv long\n")).unwrap();
    for p in 0..10i32 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let (mut a, mut b, mut v) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..65_537i32 {
            let n = p * 65_537 + i;
            let x = match i {
                0 => i64::MIN,
                1 => i64::MAX,
                _ if n % 127 == 0 => i64::from(n % 5),
                _ => 1_000_000_000_000 + i64::from(n),
            };
            a.push(x);
            b.push((n % 7) as u8);
            v.push((n % 157) - 82);
        }
        vector(&path, "0", Column::Longs(a.into()));
        vector(&path, "1", Column::Bytes(b.into()));
        vector(&path, "2", Column::Ints(v.into()));
    }
    let queries = [
        "SELECT a,b,COUNT(*) AS n,SUM(v) FROM t GROUP BY a,b ORDER BY n DESC LIMIT 1",
        "SELECT a,b,COUNT(*) AS n,SUM(v),AVG(v) FROM t GROUP BY a,b ORDER BY n DESC LIMIT 5 OFFSET 3",
        "SELECT a,b,COUNT(*) AS n,SUM(v) FROM t WHERE v > 0 GROUP BY a,b HAVING COUNT(*) > 2 ORDER BY n DESC LIMIT 3 OFFSET 2",
        "SELECT a,b,COUNT(*) AS n,MIN(v),MAX(v) FROM t GROUP BY a,b ORDER BY n LIMIT 10 OFFSET 3",
        "SELECT a,b,COUNT(*) AS n FROM t GROUP BY a,b HAVING COUNT(*) > 800 ORDER BY n DESC LIMIT 3",
    ];
    let mut normal = Archive::open(root, 1 << 26).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| normal.query(q).unwrap()).collect();
    assert!(expected[4].rows.is_empty());
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        let mut constrained = Archive::open_with_memory_target(root, 1 << 25, 4 << 20).unwrap();
        for (q, reference) in queries.iter().zip(&expected) {
            assert_eq!(&constrained.query(q).unwrap(), reference, "{q}");
            assert!(constrained.cached_bytes() <= 2 << 20);
        }
    }
}

#[test]
fn narrow_integer_codes_skip_gaps_and_unify_separate_local_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n32768 32768\nk long\nv long\nlabel text\n").unwrap();
    for part in 0..2 {
        let p = root.join(part.to_string());
        fs::create_dir(&p).unwrap();
        let k: Vec<_> = [i64::MIN + 77, i64::MIN, i64::MIN + 77, i64::MIN + 7].into_iter().cycle().take(32_768).collect();
        let base = if part == 0 { -11 } else { 113 };
        let v: Vec<_> = [base, base + 124, base + 9000, base].into_iter().cycle().take(32_768).collect();
        vector(&p, "0", Column::Longs(k.into()));
        vector(&p, "1", Column::Ints(v.into()));
        vector(&p, "2", Column::Bytes([1, 0, 2, 1].into_iter().cycle().take(32_768).collect()));
        vector(&p, "2.off", Column::Ints(vec![0, 0, 2, 8].into()));
        vector(&p, "2.str", Column::Bytes(b"ababcdef".to_vec().into()));
    }
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        for budget in [0, 1 << 20] {
            let mut db = Archive::open(root, budget).unwrap();
            for _ in 0..2 {
                let counts = db.query("SELECT COUNT(DISTINCT k), COUNT(DISTINCT v) FROM events").unwrap();
                assert_eq!(counts.rows, vec![vec![N(3), N(5)]]);
                let lengths = db.query("SELECT k, COUNT(*), AVG(OCTET_LENGTH(label)) FROM events WHERE label <> '' GROUP BY k ORDER BY 2 DESC").unwrap();
                assert_eq!(lengths.rows, vec![
                    vec![N(i64::MIN + 77), N(32_768), Double(4.0)],
                    vec![N(i64::MIN + 7), N(16_384), Double(2.0)],
                ]);
                assert!(db.cached_bytes() <= budget);
            }
        }
    }
}

#[test]
fn small_cache_keeps_numeric_bounds_for_different_predicates() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n1024 1024 1024\nseq long\nqty long\n").unwrap();
    for p in 0..3 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let rows = (0..1024).map(|i| p * 1024 + i).collect::<Vec<i32>>();
        vector(&part, "0", Column::Ints(rows.into()));
        vector(&part, "1", Column::Bytes(vec![(p + 1) as u8; 1024].into()));
    }
    let mut db = Archive::open(root, 48).unwrap();
    let count = |db: &mut Archive, pred: &str| {
        db.query(&format!("SELECT COUNT(*) FROM events WHERE {pred}")).unwrap().rows[0][0].clone()
    };
    assert_eq!(count(&mut db, "seq <= 2050"), N(2051));
    assert_eq!(db.cached_bytes(), 48);
    assert_eq!(count(&mut db, "seq > 1023 AND seq < 2048"), N(1024));
    assert_eq!(count(&mut db, "seq IN (4, 3023, 4095)"), N(2));
    assert_eq!(count(&mut db, "seq <> 1000"), N(3071));
    // Force any attempted access to this excluded input to fail.
    fs::remove_file(root.join("0/0")).unwrap();
    assert_eq!(count(&mut db, "seq >= 1024"), N(2048));
    let r = db.query("SELECT SUM(qty) FROM events WHERE qty > 1 AND seq >= 2044").unwrap();
    assert_eq!(r.rows, vec![vec![decimal(3080)]]);
    assert!(db.cached_bytes() <= 48);
    db.clear();
    assert_eq!(db.cached_bytes(), 0);
    assert!(db.query("SELECT COUNT(*) FROM events WHERE seq >= 1024").is_err());
}

#[test]
fn unindexed_order_bounds_survive_direction_changes_ties_and_eviction() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sizes = ["257"; 16].join(" ");
    fs::write(root.join("columns"), format!("KrustColumns1 data\n{sizes}\nid long\nlabel text\n")).unwrap();
    for p in 0..16 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let ids = (p * 257..(p + 1) * 257).collect::<Vec<i32>>();
        vector(&part, "0", Column::Ints(ids.into()));
        // The last partition wins an eight-byte prefix tie. Include an
        // all-empty dictionary and two physical IDs with identical bytes.
        let word = if p == 0 { String::new() } else { format!("abcdefgh{:02}", 16 - p) };
        let n = word.len() as i32;
        let codes = (0..257).map(|i| (i % 3) as u8).collect::<Vec<_>>();
        vector(&part, "1", Column::Bytes(codes.into()));
        vector(&part, "1.off", Column::Ints(vec![0, n, 2 * n, 2 * n].into()));
        vector(&part, "1.str", Column::Bytes(word.repeat(2).into_bytes().into()));
    }
    let queries = [
        "SELECT id,label FROM data WHERE label <> '' ORDER BY label LIMIT 8",
        "SELECT id,label FROM data WHERE label <> '' ORDER BY label DESC LIMIT 15 OFFSET 4",
        "SELECT id FROM data WHERE label <> '' AND id >= 808 ORDER BY label,id DESC LIMIT 7",
        "SELECT id FROM data ORDER BY label LIMIT 5",
        "SELECT label FROM data ORDER BY id LIMIT 4",
        "SELECT id FROM data WHERE label <> '' ORDER BY id + 8 DESC LIMIT 12 OFFSET 1",
        "SELECT label,id FROM data WHERE label <> '' ORDER BY label DESC,id LIMIT 7",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|sql| plain.query(sql).unwrap()).collect();
    assert_eq!(expected[0].rows[0], vec![N(3855), text("abcdefgh01")]);
    assert_eq!(expected[3].rows[0], vec![N(0)]);
    assert_eq!(plain.cached_bytes(), 0);
    for budget in [255, 384, 1024, 8192, 1 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in [0, 1, 2, 3, 4, 5, 6, 0, 4, 0, 1] {
            assert_eq!(db.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
    assert!(!root.join("scan").exists());
}

#[test]
fn ordered_dictionary_ids_are_local_and_ties_preserve_input_order() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let parts = [
        ["", "a", "é", "猫"],
        ["", "b", "c", "é"],
        ["a", "c", "x", "z"],
    ];
    fs::write(root.join("columns"), "KrustColumns1 products\n1120 1120 1120\nid long\nname text\n").unwrap();
    for (p, words) in parts.iter().enumerate() {
        let folder = root.join(p.to_string());
        fs::create_dir(&folder).unwrap();
        let ids = (0..1120).map(|i| p as i32 * 1120 + i).collect::<Vec<_>>();
        let codes = (0..1120).map(|i| if i % 19 == 0 { 1u8 } else if i % 3 == 0 { 0 } else { 2 }).collect::<Vec<_>>();
        let mut offsets = vec![0];
        for s in words { offsets.push(offsets.last().unwrap() + s.len() as i32); }
        vector(&folder, "0", Column::Ints(ids.into()));
        vector(&folder, "1", Column::Bytes(codes.into()));
        vector(&folder, "1.off", Column::Ints(offsets.into()));
        vector(&folder, "1.str", Column::Bytes(words.concat().into_bytes().into()));
    }
    let queries = [
        "SELECT id,name FROM products WHERE name <> '' ORDER BY name LIMIT 10",
        "SELECT id,name FROM products WHERE name <> '' ORDER BY name DESC LIMIT 96 OFFSET 12",
        "SELECT name,id FROM products ORDER BY name LIMIT 15 OFFSET 5",
        "SELECT name,id FROM products WHERE name='é' ORDER BY name LIMIT 7",
        "SELECT id,name FROM products WHERE name <> '' ORDER BY name,id DESC LIMIT 20",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| plain.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    for budget in [0, 128, 4096, 1 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
    }
}

#[test]
fn pruned_codes_only_cover_loaded_partitions_and_case_can_skip_text() {
    let dir = fixture();
    let root = dir.path();
    Archive::build_index(root).unwrap();
    let mut db = Archive::open(root, 4096).unwrap();
    let first = "SELECT COUNT(DISTINCT label) FROM sales WHERE ts < 0";
    let second = "SELECT COUNT(DISTINCT label) FROM sales WHERE ts > 3601";
    let all = "SELECT COUNT(DISTINCT label) FROM sales";
    for (sql, count) in [(first, 1), (first, 1), (second, 2), (all, 3), (first, 1), (all, 3)] {
        assert_eq!(db.query(sql).unwrap().rows, vec![vec![N(count)]]);
        assert!(db.cached_bytes() <= 4096);
    }
    db.clear();
    // Empty ELSE branches need no text payload. Selecting any nonempty
    // spelling or ordering by its value must still read the dictionary.
    fs::remove_file(root.join("0/1.str")).unwrap();
    let q = "SELECT CASE WHEN id=2 THEN label ELSE '' END AS k, COUNT(*) AS n FROM sales GROUP BY k";
    assert_eq!(db.query(&format!("{q} ORDER BY n DESC LIMIT 1")).unwrap().rows, vec![vec![text(""), N(7)]]);
    assert!(db.query(&format!("{q} ORDER BY n DESC LIMIT 2")).is_err());
    assert!(db.query(&format!("{q} ORDER BY k LIMIT 1")).is_err());
}

#[test]
fn count_ranking_skips_measure_pages_outside_the_requested_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n70 40 7\na long\nb long\nqty long\n").unwrap();
    for (part, n) in [70, 40, 7].into_iter().enumerate() {
        let p = root.join(part.to_string());
        fs::create_dir(&p).unwrap();
        let key = (part as i64 + 1) * 1_000_000_000_003;
        vector(&p, "0", Column::Longs(vec![key; n].into()));
        vector(&p, "1", Column::Longs(vec![-key; n].into()));
        vector(&p, "2", Column::Ints((0..n as i32).collect::<Vec<_>>().into()));
    }
    Archive::build_index(root).unwrap();
    // The largest group is skipped. Neither point gathering nor the page
    // fallback should touch this measure. Selecting that group must fail.
    fs::remove_file(root.join("0/2")).unwrap();
    let stmt = "SELECT COUNT(*) AS n, SUM(qty), MIN(qty), MAX(qty) FROM t GROUP BY a, b ORDER BY n DESC LIMIT 1";
    for budget in [0, 1 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for (offset, expected) in [(1, vec![N(40), decimal(780), N(0), N(39)]), (2, vec![N(7), decimal(21), N(0), N(6)])] {
            assert_eq!(db.query(&format!("{stmt} OFFSET {offset}")).unwrap().rows, vec![expected]);
        }
        assert!(db.query(&format!("{stmt} OFFSET 3")).unwrap().rows.is_empty());
        assert!(db.query(stmt).is_err());
    }
}

#[test]
fn indexed_lengths_and_distinct_need_no_string_payload() {
    let dir = fixture();
    let root = dir.path();
    Archive::build_index(root).unwrap();
    // Simulate a missing cold payload after indexing. The two covered
    // queries should issue no reads of it, but projecting text must fail.
    fs::remove_file(root.join("0/1.str")).unwrap();
    let mut db = Archive::open(root, 4096).unwrap();
    assert_eq!(db.query("SELECT count(distinct label) FROM sales").unwrap().rows, vec![vec![N(3)]]);
    assert_eq!(db.query("SELECT sum(octet_length(label)) FROM sales WHERE label <> ''").unwrap().rows,
        vec![vec![decimal(18)]]);
    assert!(db.query("SELECT label FROM sales").is_err());
    assert!(db.query("SELECT label, count(*) FROM sales GROUP BY label").is_err());
    assert!(db.cached_bytes() <= 4096);
}

#[test]
fn equality_indexes_preserve_wide_numbers_and_reject_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n8 8\nid long\n").unwrap();
    for i in 0..2 {
        let part = root.join(i.to_string());
        fs::create_dir(&part).unwrap();
        vector(&part, "0", Column::Longs(vec![i64::MAX, i64::MIN, i, i, i64::MAX, i, i64::MIN, i].into()));
    }
    Archive::build_index(root).unwrap();
    let mut db = Archive::open(root, 2048).unwrap();
    assert_eq!(db.query("SELECT COUNT(DISTINCT id) FROM t").unwrap().rows, vec![vec![N(4)]]);
    assert_eq!(db.query("SELECT id, COUNT(*) FROM t GROUP BY id ORDER BY 2 DESC LIMIT 2").unwrap().rows,
        vec![vec![N(i64::MAX), N(4)], vec![N(i64::MIN), N(4)]]);
    assert_eq!(db.query("SELECT id FROM t GROUP BY id ORDER BY id LIMIT 2").unwrap().rows,
        vec![vec![N(i64::MIN)], vec![N(0)]]);
    assert_eq!(db.query("SELECT id, id-1, count(*) FROM t GROUP BY id,id-1 ORDER BY 3 DESC LIMIT 1").unwrap().rows,
        vec![vec![N(i64::MAX), N(i64::MAX - 1), N(4)]]);
    assert!(db.query("SELECT id+1, count(*) FROM t GROUP BY id+1 ORDER BY 2 DESC LIMIT 1").is_err());
    assert_eq!(db.query("SELECT count(distinct id+1) FROM t").unwrap().rows, vec![vec![N(4)]]);
    // A translated key does not require opening its source when only
    // the counts are requested. Make any unintended access observable.
    db.clear();
    fs::remove_file(root.join("0/0")).unwrap();
    assert_eq!(db.query("SELECT count(*) FROM t GROUP BY id,id+1 ORDER BY 1 DESC LIMIT 1").unwrap().rows,
        vec![vec![N(4)]]);
    let path = root.join("scan/0");
    let mut contents = fs::read(&path).unwrap();
    *contents.last_mut().unwrap() ^= 1;
    fs::write(&path, &contents).unwrap();
    db.clear();
    assert!(db.query("SELECT COUNT(DISTINCT id) FROM t").is_err());
    fs::write(&path, b"bad").unwrap();
    assert!(db.query("SELECT COUNT(DISTINCT id) FROM t").is_err());
    fs::write(root.join("columns"), "KrustColumns1 t\n8 8\nother long\n").unwrap();
    assert!(Archive::open(root, 0).is_err());
}

#[test]
fn ordered_equality_frames_keep_partial_reads_empty_spellings_and_global_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 110_107;
    fs::write(root.join("columns"), format!(
        "KrustColumns1 events\n{n} {n} {n} {n} 89\nkey_id long\nname text\npart long\n"
    )).unwrap();
    for (p, rows) in [n, n, n, n, 89].into_iter().enumerate() {
        let folder = root.join(p.to_string());
        fs::create_dir(&folder).unwrap();
        let keys: Vec<_> = (0..rows).map(|i| {
            let key = ((i + n * p) / 6) % 66_001;
            (key as i64 - 30_000) * 100_000_003
        }).collect();
        vector(&folder, "0", Column::Longs(keys.into()));
        let ids: Vec<u8> = (0..rows).map(|i| ((i / 41 + 7) % 80) as u8).collect();
        vector(&folder, "1", Column::Bytes(ids.into()));
        let mut chars = String::new();
        let mut offsets = vec![0];
        for i in 0..80 {
            let value = (i + 3 * p) % 80;
            if value != 0 { chars.push_str(&format!("entry-{value}")); }
            offsets.push(chars.len() as i32);
        }
        vector(&folder, "1.off", Column::Ints(offsets.into()));
        vector(&folder, "1.str", Column::Bytes(chars.into_bytes().into()));
        vector(&folder, "2", Column::Bytes(vec![p as u8; rows].into()));
    }
    let queries = [
        "SELECT COUNT(DISTINCT key_id),COUNT(DISTINCT name) FROM events WHERE part >= 2",
        "SELECT name,COUNT(DISTINCT key_id) FROM events WHERE name <> '' GROUP BY name ORDER BY 2 DESC LIMIT 10",
        "SELECT key_id,key_id+1,COUNT(*) FROM events GROUP BY key_id,key_id+1 ORDER BY 3 DESC LIMIT 17",
        "SELECT COUNT(DISTINCT key_id),COUNT(DISTINCT name) FROM events",
        "SELECT COUNT(*) FROM events WHERE name = ''",
        "SELECT key_id,name,COUNT(*) FROM events WHERE part = 4 GROUP BY key_id,name",
        "SELECT name,COUNT(*) FROM events WHERE part < 3 GROUP BY name ORDER BY 2 DESC LIMIT 7 OFFSET 4",
    ];
    let mut db = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| db.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    for col in [0, 1] {
        assert!(fs::read(root.join(format!("scan/{col}"))).unwrap().starts_with(b"IDS2"));
    }
    for budget in [0, 10 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for (q, reference) in queries.iter().zip(&expected) {
            assert_eq!(&reader.query(q).unwrap(), reference, "{q}");
            assert!(reader.cached_bytes() <= budget);
        }
    }
    let path = root.join("scan/0");
    let mut bytes = fs::read(&path).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(&path, bytes).unwrap();
    let mut reader = Archive::open(root, 0).unwrap();
    assert!(reader.query(queries[5]).is_err());
    assert!(reader.query(queries[3]).is_err());
}

#[test]
fn compact_dictionary_offsets_match_random_access_and_full_spelling_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 140_003;
    fs::write(root.join("columns"), format!("KrustColumns1 t\n{n} {n}\nid long\nname text\n")).unwrap();
    for p in 0..2 {
        let folder = root.join(p.to_string());
        fs::create_dir(&folder).unwrap();
        let mut bytes = Vec::new();
        let mut offsets = vec![0];
        for i in 0..n {
            if i % 997 == 0 {
                bytes.resize(bytes.len() + 254 + i % 3, b'X');
            } else if i % 31 != 0 {
                bytes.extend_from_slice(format!("{p}-é-{i}").as_bytes());
            }
            offsets.push(bytes.len() as i32);
        }
        let names = (0..n).map(|i| ((i * 13 + p) % n) as i32).collect();
        let keys = (0..n).map(|i| ((i / 10_001 + p) % 6) as u8).collect();
        vector(&folder, "0", Column::Bytes(keys));
        vector(&folder, "1", Column::Ints(names));
        vector(&folder, "1.off", Column::Ints(offsets.into()));
        vector(&folder, "1.str", Column::Bytes(bytes.into()));
    }
    let queries = [
        "SELECT id,AVG(OCTET_LENGTH(name)),COUNT(*) FROM t WHERE name <> '' GROUP BY id HAVING COUNT(*) > 1000 ORDER BY 2 DESC",
        "SELECT id,SUM(OCTET_LENGTH(name)) FROM t GROUP BY id ORDER BY 1",
        "SELECT COUNT(*) FROM t WHERE name LIKE '%é-123%'",
        "SELECT name,id FROM t WHERE id = 4 LIMIT 10",
        "SELECT SUM(OCTET_LENGTH(name)) FROM t WHERE id = 3",
    ];
    let mut db = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| db.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    let path = root.join("scan/1.offsets");
    let mut data = fs::read(&path).unwrap();
    assert!(data.starts_with(b"OFF1"));
    for budget in [0, 1024, 32 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(reader.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(reader.cached_bytes() <= budget);
        }
    }
    *data.last_mut().unwrap() ^= 1;
    fs::write(path, data).unwrap();
    assert!(Archive::open(root, 0).unwrap().query(queries[0]).is_err());
}

#[test]
fn cached_dictionary_tiles_keep_whole_spellings_and_recheck_each_literal() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 32_771;
    fs::write(root.join("columns"), format!("KrustColumns1 items\n{n} {n} {n}\nseq long\nlabel text\n")).unwrap();
    for p in 0..3 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let mut offsets = vec![0];
        let mut data = Vec::new();
        for i in 0..8192 {
            let word = match i {
                3 => "mark-AB".to_owned(),
                4 => "Cdef".to_owned(),
                5 => "ABCdef".to_owned(),
                73 => "prefixABCdefABC".to_owned(),
                900 => "ABCabc".to_owned(),
                901 => String::new(),
                1537 => "prefixABCabc".to_owned(),
                7931 => "ABCabcends".to_owned(),
                8191 => "end-東京é".to_owned(),
                _ => format!("{p:03}:{i:06}-ordinary-text-for-tiles"),
            };
            data.extend_from_slice(word.as_bytes());
            offsets.push(data.len() as i32);
        }
        let ids = (0..n).map(|i| ((i * 5 + p) % 8192) as i16).collect();
        vector(&path, "0", Column::Ints((p * n..(p + 1) * n).collect()));
        vector(&path, "1", Column::Shorts(ids));
        vector(&path, "1.off", Column::Ints(offsets.into()));
        vector(&path, "1.str", Column::Bytes(data.into()));
    }
    let queries = [
        "SELECT COUNT(*) FROM items WHERE label LIKE '%ABCdef%'",
        "SELECT COUNT(*),MIN(label),MAX(label) FROM items WHERE label LIKE '%ABCabc%'",
        "SELECT seq,label FROM items WHERE label LIKE '%fixABC%' ORDER BY seq LIMIT 9",
        "SELECT COUNT(*) FROM items WHERE label LIKE '%ABClost%'",
        "SELECT COUNT(*) FROM items WHERE label LIKE '%ABC%'",
        "SELECT COUNT(*) FROM items WHERE label NOT LIKE '%ABCdef%'",
        "SELECT label,COUNT(*) FROM items WHERE label LIKE '%ABCabc%' GROUP BY label ORDER BY label",
        "SELECT COUNT(*) FROM items WHERE label LIKE '%ABCabc%' AND label <> 'ABCabc'",
        "SELECT MIN(label),COUNT(*) FROM items WHERE label LIKE '%東京é%'",
        "SELECT COUNT(*) FROM items WHERE label LIKE '%xxxxxx%'",
        "SELECT COUNT(*) FROM items WHERE label LIKE '%ordinary%'",
        "SELECT SUM(OCTET_LENGTH(label)) FROM items",
        "SELECT COUNT(*) FROM items WHERE label = ''",
        "SELECT COUNT(DISTINCT label) FROM items",
    ];
    let mut control = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| control.query(q).unwrap()).collect();
    for budget in [100_000, 328_000, 2 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
            if i == 0 && budget == 328_000 { assert!(db.cached_bytes() > 0); }
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
        assert_eq!(db.query(queries[1]).unwrap(), expected[1]);
    }
}

#[test]
fn sparse_text_keys_read_new_rows_after_changing_the_first_filter() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 70_013;
    fs::write(root.join("columns"), format!(
        "KrustColumns1 events\n{n} {n} {n} {n} {n} {n}\nraw text\nsegment text\nitem long\nbucket long\n"
    )).unwrap();
    for p in 0..6 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let mut raw = Vec::new();
        let mut offsets = vec![0];
        for i in 0..n {
            let text = if i % 163 == 0 { "xx-alpha" } else if i % 317 == 0 { "yy-alpha" } else { "ordinary" };
            raw.extend_from_slice(format!("page-{p} / {text} / entry-{i}").as_bytes());
            offsets.push(raw.len() as i32);
        }
        vector(&path, "0", Column::Ints((0..n).collect()));
        vector(&path, "0.off", Column::Ints(offsets.into()));
        vector(&path, "0.str", Column::Bytes(raw.into()));
        let names = (0..n).map(|i| if i % 11 == 0 { ((i / 11 + p) % 6) as u8 } else { 1 }).collect();
        vector(&path, "1", Column::Bytes(names));
        vector(&path, "1.off", Column::Ints(vec![0, 2, 2, 4, 4, 5, 7].into()));
        vector(&path, "1.str", Column::Bytes("abéXab".as_bytes().to_vec().into()));
        vector(&path, "2", Column::Ints((0..n).collect()));
        vector(&path, "3", Column::Bytes((0..n).map(|i| ((i + p) % 19) as u8).collect()));
    }
    let queries = [
        "SELECT segment,MIN(raw),COUNT(*) FROM events WHERE raw LIKE '%xx-alpha%' AND segment <> '' GROUP BY segment ORDER BY 3 DESC,1",
        "SELECT segment,COUNT(*),MAX(raw) FROM events WHERE segment <> '' AND raw LIKE '%yy-alpha%' GROUP BY segment ORDER BY 1",
        "SELECT segment,COUNT(DISTINCT item) FROM events WHERE raw LIKE '%xx-alpha%' AND segment <> '' GROUP BY segment ORDER BY 1",
        "SELECT segment,COUNT(*) FROM events WHERE raw LIKE '%missing%' AND segment <> '' GROUP BY segment ORDER BY 1",
        "SELECT segment,COUNT(*) FROM events WHERE segment <> '' GROUP BY segment ORDER BY 1",
        "SELECT COUNT(DISTINCT segment),SUM(OCTET_LENGTH(segment)) FROM events",
        "SELECT COUNT(*) FROM events WHERE segment = ''",
        "SELECT item,bucket,COUNT(*),SUM(item),AVG(bucket) FROM events WHERE segment <> '' GROUP BY item,bucket ORDER BY 3 DESC LIMIT 7 OFFSET 2",
        "SELECT bucket,COUNT(*) FROM events WHERE segment <> '' GROUP BY bucket ORDER BY 1",
        "SELECT bucket,COUNT(*) FROM events WHERE segment = '' GROUP BY bucket ORDER BY 1",
    ];
    let mut reader = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| reader.query(q).unwrap()).collect();
    assert!(expected[0].rows.len() > 1);
    for budget in [1 << 20, 4 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for i in [0, 1, 2, 1, 0, 3, 7, 8, 7, 9, 4, 5, 6, 0, 1] {
            assert_eq!(reader.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(reader.cached_bytes() <= budget);
        }
        reader.clear();
        assert_eq!(reader.cached_bytes(), 0);
    }
}

#[test]
fn sparse_equality_inputs_are_reusable_across_group_filters_and_projections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 200_017;
    fs::write(root.join("columns"), format!("KrustColumns1 t\n{n} {n}\nlabel text\nkey_id long\nkind long\n")).unwrap();
    for p in 0..2 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let labels = (0..n).map(|i| if i % 9 == 0 { (i / 9 % 5) as u8 } else { p as u8 }).collect();
        let (offsets, names) = if p == 0 { ([0, 0, 1, 3, 6, 7], "abbccca") } else { ([0, 1, 1, 3, 6, 7], "abbccca") };
        vector(&path, "0", Column::Bytes(labels));
        vector(&path, "0.off", Column::Ints(offsets.to_vec().into()));
        vector(&path, "0.str", Column::Bytes(names.as_bytes().to_vec().into()));
        vector(&path, "1", Column::Longs((0..n).map(|i| (i / 3 + p * 5000) as i64 * 100_003).collect()));
        vector(&path, "2", Column::Bytes((0..n).map(|i| u8::from(i % 11 == 0)).collect()));
    }
    let queries = [
        "SELECT label,COUNT(DISTINCT key_id) FROM t WHERE label <> '' GROUP BY label ORDER BY 2 DESC",
        "SELECT label,COUNT(*),COUNT(DISTINCT key_id) FROM t GROUP BY label ORDER BY 2 DESC",
        "SELECT kind,label,COUNT(DISTINCT key_id) FROM t WHERE label <> '' GROUP BY kind,label ORDER BY 3 DESC",
        "SELECT label,COUNT(*) FROM t WHERE label = '' GROUP BY label ORDER BY 2",
        "SELECT COUNT(DISTINCT label),COUNT(DISTINCT key_id) FROM t",
        "SELECT COUNT(*),SUM(key_id) FROM t WHERE label = 'a'",
        "SELECT label,COUNT(DISTINCT key_id) FROM t WHERE kind = 1 GROUP BY label ORDER BY 2 DESC LIMIT 3",
        "SELECT label,COUNT(*) FROM t GROUP BY label ORDER BY label LIMIT 2",
    ];
    let mut reader = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| reader.query(q).unwrap()).collect();
    for budget in [1 << 20, 2 << 20, 8 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for i in [0, 1, 0, 2, 2, 3, 4, 5, 6, 7, 1, 0] {
            assert_eq!(reader.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(reader.cached_bytes() <= budget);
        }
        reader.clear();
        assert_eq!(reader.cached_bytes(), 0);
    }
}

#[test]
fn failed_index_build_does_not_publish_partial_data() {
    let dir = fixture();
    let root = dir.path();
    fs::remove_file(root.join("1/1.str")).unwrap();
    assert!(Archive::build_index(root).is_err());
    assert!(!root.join("scan").exists());
    assert!(!root.join(".scan-building").exists());
    let mut db = Archive::open(root, 0).unwrap();
    assert_eq!(db.query("SELECT COUNT(*) FROM sales").unwrap().rows, vec![vec![N(9)]]);
}

#[test]
fn substring_index_is_exact_across_boundaries_and_cache_evictions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 8192;
    fs::write(root.join("columns"), format!("KrustColumns1 t\n{n}\nid long\ns text\n")).unwrap();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    vector(&part, "0", Column::Ints((0..n).collect::<Vec<i32>>().into()));
    vector(&part, "1", Column::Ints((0..n).collect::<Vec<i32>>().into()));
    let mut offsets = vec![0];
    let mut bytes = vec![b'a'; 16_384 - 16 - 2];
    // The literal starts in one filter block and ends in the next.
    bytes.extend_from_slice("café north".as_bytes());
    offsets.push(bytes.len() as i32);
    for i in 1..n - 2 {
        if (23..=26).contains(&i) {
            // A false hit spans IDs 23 and 25 through an empty entry.
            // Searching again at the boundary must still find ID 25.
            let s: &[u8] = match i { 23 => b"ab", 24 => b"", 25 => b"abab", _ => b"ab" };
            bytes.extend_from_slice(s);
            offsets.push(bytes.len() as i32);
            continue;
        }
        bytes.extend(std::iter::repeat_n(b'x', 550));
        bytes.extend_from_slice(match i {
            11 => b"abc---bcd---cde", // all trigrams but no match
            1888 => b"abcde",
            7177 => "café north".as_bytes(),
            _ => b"other",
        });
        offsets.push(bytes.len() as i32);
    }
    bytes.resize((5 << 20) - 16, b'z');
    offsets.push(bytes.len() as i32);
    offsets.push(bytes.len() as i32); // empty entry on a 64-block boundary
    vector(&part, "1.off", Column::Ints(offsets.into()));
    vector(&part, "1.str", Column::Bytes(bytes.into()));
    let sql = [
        "SELECT COUNT(*) FROM t WHERE s LIKE '%abcde%'",
        "SELECT id FROM t WHERE s LIKE '%café%' ORDER BY id DESC LIMIT 3",
        "SELECT MIN(s),MAX(s),COUNT(*) FROM t WHERE s LIKE '%café north%'",
        "SELECT id, s FROM t WHERE id >= 8191 AND s NOT LIKE '%café%'",
        "SELECT COUNT(*) FROM t WHERE s LIKE '%missing term%'",
        "SELECT SUM(octet_length(s)) FROM t WHERE s <> ''",
        "SELECT COUNT(*) FROM t WHERE s LIKE '%fé%' AND s NOT LIKE '%north%'",
        "SELECT s FROM t WHERE id = 11",
        "SELECT COUNT(*) FROM t WHERE s LIKE '%xx%'",
        "SELECT COUNT(DISTINCT s) FROM t WHERE s LIKE '%café%'",
        "SELECT s,COUNT(*) FROM t WHERE s LIKE '%abcde%' GROUP BY s",
        "SELECT id, s FROM t WHERE s LIKE '%abab%'",
        "SELECT id, s FROM t WHERE id >= 23 AND id < 27 AND s NOT LIKE '%abab%'",
        "SELECT COUNT(*) FROM t WHERE id >= 23 AND id < 27 AND s LIKE '%abab%'",
        "SELECT id FROM t WHERE s LIKE '%xxx%' ORDER BY id LIMIT 40",
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = sql.iter().map(|q| plain.query(q).unwrap().rows).collect();
    assert_eq!(expected[0], vec![vec![N(1)]]);
    assert_eq!(expected[1], vec![vec![N(7177)], vec![N(0)]]);
    assert_eq!(expected[3], vec![vec![N(8191), text("")]]);
    assert_eq!(expected[11], vec![vec![N(25), text("abab")]]);
    assert_eq!(expected[13], vec![vec![N(1)]]);
    Archive::build_index(root).unwrap();
    assert!(root.join("scan/1.grams").is_file());
    for (capacity, limit) in [(0, usize::MAX), (32 << 10, usize::MAX), (32 << 20, usize::MAX), (32 << 20, 1 << 16)] {
        let mut db = Archive::open_with_memory_target(root, capacity, limit).unwrap();
        for i in (0..sql.len()).chain((0..sql.len()).rev()) {
            assert_eq!(db.query(sql[i]).unwrap().rows, expected[i], "{}", sql[i]);
            assert!(db.cached_bytes() <= capacity);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
    fs::write(root.join("scan/1.grams"), b"truncated").unwrap();
    assert!(Archive::open(root, 0).unwrap().query(sql[0]).is_err());
}

fn write_stats(root: &Path, records: &[(i64, i64, i128)]) {
    use sha2::{Digest, Sha256};
    let manifest = fs::read(root.join("columns")).unwrap();
    let mut bytes = b"KrustStats1\n".to_vec();
    for (lo, hi, total) in records {
        bytes.extend(lo.to_le_bytes());
        bytes.extend(hi.to_le_bytes());
        bytes.extend(total.to_le_bytes());
    }
    let digest = Sha256::new().chain_update(manifest).chain_update(&bytes).finalize();
    bytes.extend(digest);
    fs::write(root.join("statistics"), bytes).unwrap();
}

#[test]
fn ordinary_byte_runs_retain_positions_for_different_filters_and_ties() {
    use krustdb_engine::encoded::{self, Codec, Options};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 600_013;
    fs::write(root.join("columns"), format!("KrustColumns1 series\n{n} {n} 19\nflag long\n")).unwrap();
    let mut stats = Vec::new();
    for (p, rows) in [n, n, 19].into_iter().enumerate() {
        let folder = root.join(p.to_string());
        fs::create_dir(&folder).unwrap();
        let mut bytes = vec![0u8; rows];
        if p < 2 {
            for i in (3..rows).step_by(251) {
                bytes[i] = [255, 1, 17, 128][(p + i) % 4];
            }
            bytes[32_765..32_834].fill(99);
        }
        stats.push((0, if p == 2 { 0 } else { 255 }, bytes.iter().copied().map(i128::from).sum()));
        let column = storage::encode(&Value::Vector(Column::Bytes(bytes.into()))).unwrap();
        let options = Options { block_log: 16, codec: if p == 0 { Codec::Zstd } else { Codec::Lz4 }, level: 1, encrypt: false };
        fs::write(folder.join("0"), encoded::encode(&column, &options, None).unwrap()).unwrap();
    }
    write_stats(root, &stats);
    let queries = [
        "SELECT COUNT(*) FROM series WHERE flag <> 0",
        "SELECT COUNT(*) FROM series WHERE flag = 255",
        "SELECT COUNT(*) FROM series WHERE flag < 128",
        "SELECT flag,COUNT(*) FROM series WHERE flag >= 0 GROUP BY flag ORDER BY 2 DESC",
        "SELECT flag,COUNT(*) FROM series WHERE flag <> 99 GROUP BY flag ORDER BY 1 DESC LIMIT 3 OFFSET 1",
        "SELECT COUNT(*) FROM series WHERE flag <= 0",
        "SELECT flag FROM series WHERE flag > 0 LIMIT 7",
    ];
    let mut normal = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| normal.query(q).unwrap()).collect();
    let mut cached = Archive::open(root, 8 << 20).unwrap();
    for (i, query) in queries.iter().enumerate() {
        assert_eq!(cached.query(query).unwrap(), expected[i]);
        if i == 0 { assert!((1..n / 2).contains(&cached.cached_bytes())); }
    }
    cached.clear();
    assert_eq!(cached.cached_bytes(), 0);
    assert_eq!(cached.query(queries[3]).unwrap(), expected[3]);
}

#[test]
fn partition_statistics_require_whole_coverage_and_count_split_work_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 65_539usize;
    fs::write(root.join("columns"), format!("KrustColumns1 series\n{n} 4 1\nk long\nv long\n")).unwrap();
    let mut records = Vec::new();
    for (p, (k, v)) in [
        (vec![1; n], vec![i64::MAX; n]),
        (vec![2, 2, 3, 3], vec![i64::MIN, 5, -7, i64::MAX]),
        (vec![4], vec![i64::MIN]),
    ].into_iter().enumerate() {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        for xs in [&k, &v] {
            records.push((*xs.iter().min().unwrap(), *xs.iter().max().unwrap(), xs.iter().copied().map(i128::from).sum()));
        }
        vector(&path, "0", Column::Longs(k.into()));
        vector(&path, "1", Column::Longs(v.into()));
    }
    let tests = [
        "SELECT SUM(v),AVG(v),MAX(v),MIN(v),COUNT(*),SUM(v+5),SUM(v-2),AVG(k) FROM series",
        "SELECT SUM(v),AVG(v),MIN(v),MAX(v),COUNT(*) FROM series WHERE k=1",
        "SELECT SUM(v),AVG(v),MIN(v),MAX(v),COUNT(*) FROM series WHERE k>=2 AND k<=3",
        "SELECT SUM(v),AVG(v),MIN(v),MAX(v),COUNT(*) FROM series WHERE k=2",
        "SELECT SUM(v),AVG(v),MIN(v),MAX(v),COUNT(*) FROM series WHERE k IN (1,3)",
        "SELECT SUM(v),AVG(v),MIN(v),MAX(v),COUNT(*) FROM series WHERE k=9",
        "SELECT COUNT(*),SUM(v),MIN(v),COUNT(DISTINCT v) FROM series",
        "SELECT SUM(v) FROM series HAVING COUNT(*)<100",
        "SELECT SUM(v) FROM series LIMIT 1 OFFSET 1",
        "SELECT k, SUM(v),AVG(v) FROM series GROUP BY k ORDER BY k",
    ];
    let mut legacy = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = tests.iter().map(|q| legacy.query(q).unwrap()).collect();
    assert_eq!(expected[1].rows[0][0], decimal(i128::from(i64::MAX) * n as i128));
    assert_eq!(expected[3].rows[0][0], decimal(i128::from(i64::MIN) + 5));
    assert_eq!(expected[5].rows[0], vec![Null, Null, Null, Null, N(0)]);
    write_stats(root, &records);
    for indexed in [false, true] {
        if indexed { Archive::build_index(root).unwrap(); }
        for cache in [0, 1 << 22] {
            let mut db = Archive::open(root, cache).unwrap();
            for i in (0..tests.len()).chain((0..tests.len()).rev()) {
                assert_eq!(db.query(tests[i]).unwrap(), expected[i], "{}", tests[i]);
                assert!(db.cached_bytes() <= cache);
            }
        }
    }
    // Metadata suffices only for whole partitions. Force a data read
    // to fail so a partial selection cannot accidentally use full totals.
    fs::remove_file(root.join("1/1")).unwrap();
    let mut db = Archive::open(root, 0).unwrap();
    assert_eq!(db.query(tests[0]).unwrap(), expected[0]);
    assert_eq!(db.query(tests[7]).unwrap(), expected[7]);
    assert_eq!(db.query(tests[8]).unwrap(), expected[8]);
    assert!(db.query("SELECT MAX(v + 1) FROM series").is_err());
    assert!(db.query("SELECT MIN(v - 1) FROM series").is_err());
    assert_eq!(db.query(tests[2]).unwrap(), expected[2]);
    assert!(db.query(tests[3]).is_err());
}

#[test]
fn column_statistics_check_layout_checksum_bounds_and_total() {
    let dir = fixture();
    let root = dir.path();
    let mut records = [(1, 4, 11), (-2, 9, 20), (-1, 3601, 3780), (1, 4, 10), (-1, 6, 10), (119, 3661, 10981)];
    let path = root.join("statistics");
    write_stats(root, &records);
    let mut db = Archive::open(root, 0).unwrap();
    assert_eq!(db.query("SELECT SUM(qty),MIN(id),MAX(ts) FROM sales").unwrap().rows, vec![vec![decimal(30), N(1), N(3661)]]);
    let valid = fs::read(&path).unwrap();
    let mut damaged = valid.clone();
    damaged[20] ^= 1;
    fs::write(&path, &damaged).unwrap();
    assert!(Archive::open(root, 0).is_err());
    fs::write(&path, &valid[..valid.len()-1]).unwrap();
    assert!(Archive::open(root, 0).is_err());
    records[0] = (1, 4, 20);
    write_stats(root, &records);
    assert!(Archive::open(root, 0).is_err());
    records[0] = (4, 1, 10);
    write_stats(root, &records);
    assert!(Archive::open(root, 0).is_err());
    fs::write(&path, &valid).unwrap();
    let manifest = fs::read_to_string(root.join("columns")).unwrap().replace("sales", "other");
    fs::write(root.join("columns"), manifest).unwrap();
    assert!(Archive::open(root, 0).is_err());
}

#[test]
fn partition_filters_recheck_wide_keys_and_preserve_later_prefix_matches() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), format!("KrustColumns1 sales\n{}\nid long\nlabel text\n", ["32768"; 8].join(" "))).unwrap();
    let mut stats = Vec::new();
    let key = |code: usize| (code as i64 - 5000) * 10_000_000_019;
    for p in 0..8 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let mut xs: Vec<i64> = (0..32_768).map(|row| key(p * 2048 + row / 16)).collect();
        // Every partition's range covers every lookup. The first
        // groups also have members in a non-adjacent partition.
        if p == 5 { xs[5..21].fill(key(1)); }
        xs[32_766] = i64::MIN;
        xs[32_767] = i64::MAX;
        stats.push((i64::MIN, i64::MAX, xs.iter().copied().map(i128::from).sum()));
        vector(&path, "0", Column::Longs(xs.into()));
        vector(&path, "1", Column::Bytes((0..32_768).map(|i| (i % 3) as u8).collect()));
        vector(&path, "1.off", Column::Ints(vec![0, 1, 2, 4].into()));
        vector(&path, "1.str", Column::Bytes("abé".as_bytes().to_vec().into()));
    }
    let queries = [
        format!("SELECT COUNT(*) FROM sales WHERE id = {}", key(1)),
        format!("SELECT id, label FROM sales WHERE id IN ({}, {}, {})", key(1), key(12000), key(1)),
        format!("SELECT COUNT(*) FROM sales WHERE id <> {}", key(2)),
        format!("SELECT id FROM sales WHERE id = {}", key(5) + 1),
        "SELECT id, label, COUNT(*) FROM sales GROUP BY id, label LIMIT 10".into(),
        "SELECT id + 1, label, COUNT(*) FROM sales GROUP BY id + 1, label LIMIT 4 OFFSET 2".into(),
        "SELECT COUNT(DISTINCT id) FROM sales".into(),
        "SELECT id, label, COUNT(*) FROM sales GROUP BY id, label ORDER BY COUNT(*) DESC LIMIT 6".into(),
        "SELECT id, COUNT(*) FROM sales WHERE id = 9223372036854775807 GROUP BY id".into(),
    ];
    let mut plain = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| plain.query(q).unwrap()).collect();
    assert_eq!(expected[0].rows, vec![vec![N(32)]]);
    write_stats(root, &stats);
    for budget in [0, 1, 2 << 20, 16 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in [4, 0, 1, 3, 4, 5, 2, 6, 4, 7, 8] {
            assert_eq!(db.query(&queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
    Archive::build_index(root).unwrap();
    let filter = root.join("scan/0.bloom");
    assert!(filter.is_file());
    assert!(!root.join("scan/1.bloom").exists());
    for budget in [0, 512, 16 << 20] {
        let mut reader = Archive::open(root, budget).unwrap();
        for i in [4, 6, 4, 5, 0, 1, 2, 3, 7, 8, 4] {
            assert_eq!(reader.query(&queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(reader.cached_bytes() <= budget);
        }
    }
    let mut bytes = fs::read(&filter).unwrap();
    bytes[8] ^= 1;
    fs::write(&filter, bytes).unwrap();
    let mut bad = Archive::open(root, 0).unwrap();
    assert!(bad.query(&queries[0]).is_err());
    assert!(bad.query(&queries[4]).is_err());
    assert_eq!(bad.query(&queries[2]).unwrap(), expected[2]);
}

#[test]
fn sparse_byte_counts_use_values_and_rebuild_group_positions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 events\n400013 400013 17\nkind long\n").unwrap();
    for (p, n) in [400_013, 400_013, 17].into_iter().enumerate() {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let mut values = vec![173u8; n];
        if p == 2 {
            values.fill(4);
        } else {
            for i in (0..n).step_by(80) {
                if !(30_000..110_000).contains(&i) { values[i] = [0, 1, 207, 255][(i / 80 + p) % 4]; }
            }
            values[700..706].fill(111);
            // Exercise both a large alphabet and a single dominant
            // value. Equal counts still order by the first source row.
            if p == 0 {
                for (i, v) in (60u8..110).rev().enumerate() {
                    values[2001 + 2 * i] = v;
                }
            }
        }
        vector(&path, "0", Column::Bytes(values.into()));
    }
    let queries = [
        "SELECT COUNT(*) FROM events WHERE kind <> 173",
        "SELECT COUNT(*) FROM events WHERE kind = 173",
        "SELECT COUNT(*) FROM events WHERE kind = 1",
        "SELECT COUNT(*) FROM events WHERE kind <> 111",
        "SELECT COUNT(*) FROM events WHERE kind > 0",
        "SELECT COUNT(*) FROM events WHERE kind >= 208 HAVING COUNT(*) > 0",
        "SELECT COUNT(*) FROM events WHERE kind <= 110",
        "SELECT COUNT(*) FROM events WHERE kind < 255",
        "SELECT kind,COUNT(*) FROM events WHERE kind <> 173 GROUP BY kind ORDER BY COUNT(*) DESC",
        "SELECT kind,COUNT(*) FROM events WHERE kind >= 1 GROUP BY kind ORDER BY 1 LIMIT 3 OFFSET 1",
        "SELECT kind,COUNT(*) FROM events WHERE kind > 0 GROUP BY kind",
        "SELECT kind,COUNT(*) FROM events WHERE kind <= 255 GROUP BY kind HAVING COUNT(*) > 7 ORDER BY COUNT(*) ASC LIMIT 3",
        "SELECT kind,COUNT(*) FROM events WHERE kind < 120 GROUP BY kind ORDER BY COUNT(*) LIMIT 13 OFFSET 7",
    ];
    let mut reader = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = queries.iter().map(|q| reader.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    let index = root.join("scan/0.runs");
    let raw = fs::read(&index).unwrap();
    assert!(raw.starts_with(b"RUN3"));
    for budget in [0, 1024, 4 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap(), expected[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
    let mut broken = raw.clone();
    let size = u32::from_le_bytes(raw[16..20].try_into().unwrap()) as usize;
    broken[16 + 6 * 4 + 32 + size - 1] ^= 1;
    fs::write(&index, broken).unwrap();
    assert!(Archive::open(root, 0).unwrap().query(queries[0]).is_err());
    assert!(Archive::open(root, 0).unwrap().query(queries[8]).is_err());
}

#[test]
fn sparse_integer_runs_preserve_row_order_ranges_and_filter_intersections() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 600_019usize;
    fs::write(root.join("columns"), format!(
        "KrustColumns1 events\n{n} {n} 17\nflag long\nregion long\namount long\nseq long\n"
    )).unwrap();
    for (p, len) in [n, n, 17].into_iter().enumerate() {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let region: Vec<_> = (0..len).map(|i| match i / 10_003 % 5 {
            0 => i32::MIN,
            1 => -3,
            2 => 62,
            3 => i32::MAX,
            _ => p as i32,
        }).collect();
        // Include a run longer than 65535 rows in the compact byte
        // representation, next to short runs and a partial last part.
        let flags = (0..len).map(|i| {
            if (300_000..380_017).contains(&i) { 255 } else { [2u8, 1, 7, 0, 255][(i / 64 + p) % 5] }
        }).collect();
        let amounts = (0..len).map(|i| ((i / 34_567) as i16) - 9).collect();
        vector(&path, "0", Column::Bytes(flags));
        vector(&path, "1", Column::Ints(region.into()));
        vector(&path, "2", Column::Shorts(amounts));
        vector(&path, "3", Column::Ints((0..len as i32).collect()));
    }
    let queries = [
        "SELECT COUNT(*) FROM events WHERE flag <> 0",
        "SELECT flag,COUNT(*) AS n FROM events WHERE flag > 0 GROUP BY flag ORDER BY n DESC",
        "SELECT flag,COUNT(*) AS n FROM events WHERE flag <= 7 GROUP BY flag HAVING COUNT(*) > 1000 ORDER BY n LIMIT 3 OFFSET 1",
        "SELECT COUNT(*) FROM events WHERE region = 62",
        "SELECT COUNT(*),SUM(seq) FROM events WHERE region >= -3 AND region <= 62 AND amount <> 2",
        "SELECT region,COUNT(*),AVG(amount) FROM events WHERE region = 62 AND seq > 1 GROUP BY region ORDER BY 1",
        "SELECT flag,SUM(amount) FROM events WHERE amount <> 4 AND region = -3 GROUP BY flag ORDER BY 1",
        "SELECT SUM(seq) FROM events WHERE seq >= 599970 AND region < 0",
        "SELECT region,amount,flag,seq FROM events WHERE region = 62 AND amount < 3 ORDER BY seq LIMIT 20",
        "SELECT seq FROM events WHERE region = -3 AND region = 62 LIMIT 3",
    ];
    let mut normal = Archive::open(root, 0).unwrap();
    let reference: Vec<_> = queries.iter().map(|q| normal.query(q).unwrap()).collect();
    Archive::build_index(root).unwrap();
    for c in 0..3 { assert!(root.join(format!("scan/{c}.runs")).is_file()); }
    assert!(fs::read(root.join("scan/0.runs")).unwrap().starts_with(b"RUN2"));
    assert!(fs::read(root.join("scan/1.runs")).unwrap().starts_with(b"RUN1"));
    assert!(!root.join("scan/3.runs").exists());
    for budget in [0, 4096, 8 << 20] {
        let mut db = Archive::open(root, budget).unwrap();
        for i in (0..queries.len()).chain((0..queries.len()).rev()) {
            assert_eq!(db.query(queries[i]).unwrap(), reference[i], "{}", queries[i]);
            assert!(db.cached_bytes() <= budget);
        }
        db.clear();
        assert_eq!(db.cached_bytes(), 0);
    }
    let index = root.join("scan/0.runs");
    let mut broken = fs::read(&index).unwrap();
    *broken.last_mut().unwrap() ^= 1;
    fs::write(index, broken).unwrap();
    assert!(Archive::open(root, 0).unwrap().query(queries[0]).is_err());
}

#[test]
fn substring_endpoints_survive_pruning_of_unrelated_start_blocks() {
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let part = root.join("0");
    fs::create_dir(&part).unwrap();
    fs::write(root.join("columns"), "KrustColumns1 events\n8192\nid long\nlabel text\n").unwrap();
    vector(&part, "0", Column::Ints((0..8192).collect()));
    let ids = (0..8192).map(|i| match i {
        0..256 => 0u8,
        256..512 => 1,
        512..768 => 2,
        _ => 3,
    }).collect();
    vector(&part, "1", Column::Bytes(ids));
    let mut data = vec![b'z'; (1 << 20) - 18];
    data.extend_from_slice(b"wide-boundary");
    let end = data.len() as i32;
    data.extend_from_slice(b"narrow");
    data.resize((5 << 20) - 16, b'y');
    let last = data.len() as i32;
    vector(&part, "1.off", Column::Ints(vec![0, end, end + 6, last, last].into()));
    vector(&part, "1.str", Column::Bytes(data.into()));
    let cases = [
        "SELECT COUNT(*) FROM events WHERE label LIKE '%wide-boundary%'",
        "SELECT COUNT(*) FROM events WHERE id < 5 AND label LIKE '%wide-boundary%'",
        "SELECT COUNT(*) FROM events WHERE id < 192 AND label LIKE '%wide-boundary%'",
        "SELECT SUM(octet_length(label)) FROM events WHERE id < 192 AND label LIKE '%wide-boundary%'",
        "SELECT COUNT(*) FROM events WHERE id < 300 AND label NOT LIKE '%wide-boundary%'",
        "SELECT COUNT(*) FROM events WHERE id < 512 AND label LIKE '%narrow%'",
        "SELECT COUNT(*) FROM events WHERE label LIKE '%arynarr%'",
        "SELECT COUNT(*) FROM events WHERE id > 8111 AND label LIKE '%end%'",
    ];
    let mut normal = Archive::open(root, 0).unwrap();
    let expected: Vec<_> = cases.iter().map(|q| normal.query(q).unwrap()).collect();
    assert_eq!(expected[2].rows, vec![vec![N(192)]]);
    assert_eq!(expected[3].rows, vec![vec![decimal(192 * i128::from(end))]]);
    assert_eq!(expected[6].rows, vec![vec![N(0)]]);
    Archive::build_index(root).unwrap();
    let index = root.join("scan/index");
    let mut bytes = fs::read(&index).unwrap();
    let col = b"KrustIndex1\n".len() + 1;
    assert_ne!(bytes[col] & 64, 0);
    for legacy in [false, true] {
        if legacy {
            // Older readers and indexes only require the starting block.
            bytes[col] &= !64;
            let size = bytes.len() - 32;
            let digest = Sha256::new().chain_update(fs::read(root.join("columns")).unwrap())
                .chain_update(&bytes[b"KrustIndex1\n".len()..size]).finalize();
            bytes[size..].copy_from_slice(&digest);
            fs::write(&index, &bytes).unwrap();
        }
        for budget in [0, 8 << 20] {
            let mut db = Archive::open(root, budget).unwrap();
            for (q, want) in cases.iter().zip(&expected) {
                assert_eq!(&db.query(q).unwrap(), want, "{q}");
            }
        }
    }
}

#[test]
fn point_reads_use_exact_constants_and_open_dictionary_bytes_only_for_live_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 items\n5\nid long\nprice long\nnote text\nlabel text\n").unwrap();
    let data = root.join("0");
    fs::create_dir(&data).unwrap();
    vector(&data, "0", Column::Bytes(vec![1, 2, 3, 4, 5].into()));
    vector(&data, "1", Column::Longs(vec![i64::MIN; 5].into()));
    vector(&data, "2", Column::Bytes(vec![0; 5].into()));
    vector(&data, "2.off", Column::Ints(vec![0, 0].into()));
    vector(&data, "2.str", Column::Bytes(vec![].into()));
    vector(&data, "3", Column::Bytes(vec![0, 0, 1, 2, 0].into()));
    vector(&data, "3.off", Column::Ints(vec![0, 0, 9, 18].into()));
    vector(&data, "3.str", Column::Bytes(b"abcdefgh1abcdefgh2".to_vec().into()));
    write_stats(root, &[(1, 5, 15), (i64::MIN, i64::MIN, 5 * i128::from(i64::MIN))]);
    Archive::build_index(root).unwrap();
    fs::remove_file(data.join("1")).unwrap();
    fs::remove_file(data.join("2")).unwrap();
    fs::remove_file(data.join("2.off")).unwrap();
    fs::remove_file(data.join("2.str")).unwrap();
    let q = "SELECT id, price, note, label FROM items ORDER BY id LIMIT 2";
    let empty = vec![vec![N(1), N(i64::MIN), text(""), text("")], vec![N(2), N(i64::MIN), text(""), text("")]];
    let mut db = Archive::open(root, 0).unwrap();
    assert_eq!(db.query(q).unwrap().rows, empty);
    let mixed = db.query(&format!("{q} OFFSET 1")).unwrap();
    assert_eq!(mixed.rows[0][3], text(""));
    assert_eq!(mixed.rows[1][3], text("abcdefgh1"));
    let both = db.query(&format!("{q} OFFSET 2")).unwrap();
    assert_eq!(both.rows[0][3], text("abcdefgh1"));
    assert_eq!(both.rows[1][3], text("abcdefgh2"));
    fs::remove_file(data.join("3.str")).unwrap();
    let mut reopened = Archive::open(root, 0).unwrap();
    assert_eq!(reopened.query(q).unwrap().rows, empty);
    assert!(reopened.query(&format!("{q} OFFSET 2")).is_err());
}

#[test]
fn unordered_groups_can_prune_secondary_pages_from_a_single_cached_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let n = 250_016usize;
    fs::write(root.join("columns"), format!("KrustColumns1 logs\n{n} {n} {n} {n}\nparty long\nkind text\n")).unwrap();
    for p in 0..4 {
        let part = root.join(p.to_string());
        fs::create_dir(&part).unwrap();
        let values = (0..n).map(|i| {
            let key = (i / 4 + (p % 2) * n) as i64;
            key * 4_294_967_319 - 10_000
        }).collect();
        vector(&part, "0", Column::Longs(values));
        let mut labels: Vec<_> = (0..n).map(|i| ((i + p) % 4) as u8).collect();
        if p == 2 { labels[0] = 0; }
        vector(&part, "1", Column::Bytes(labels.into()));
        vector(&part, "1.off", Column::Ints(vec![0, 1, 2, 3, 4].into()));
        vector(&part, "1.str", Column::Bytes(b"aabc".to_vec().into()));
    }
    let first = "SELECT party,kind,COUNT(*) FROM logs GROUP BY party,kind LIMIT 8";
    let later = "SELECT kind,party,COUNT(*) FROM logs GROUP BY party,kind LIMIT 12 OFFSET 9";
    let mut normal = Archive::open(root, 0).unwrap();
    let initial = normal.query(first).unwrap();
    let next = normal.query(later).unwrap();
    assert_eq!(initial.rows[0], vec![N(-10000), text("a"), N(5)]);
    // The skipped partitions have disjoint leading keys. Other plans
    // must still attempt to read their second column.
    fs::remove_file(root.join("1/1.str")).unwrap();
    fs::remove_file(root.join("3/1.str")).unwrap();
    let mut db = Archive::open(root, 6 << 20).unwrap();
    assert_eq!(db.query(first).unwrap(), initial);
    assert_eq!(db.query(later).unwrap(), next);
    assert!(db.cached_bytes() <= 6 << 20);
    assert!(db.query("SELECT party,kind,COUNT(*) FROM logs GROUP BY party,kind ORDER BY 3 LIMIT 8").is_err());
    db.clear();
    assert_eq!(db.query(later).unwrap(), next);
}

#[test]
fn distinct_counts_require_a_fully_used_domain_and_the_complete_input() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"),
        "KrustColumns1 labels\n40000 40000\nkeynum long\ngapped long\nword text\nunused text\np long\n"
    ).unwrap();
    for part in 0..2 {
        let path = root.join(part.to_string());
        fs::create_dir(&path).unwrap();
        // All 65 IDs occur across both partitions, but each partition
        // uses only a subset. The next integer range contains holes.
        vector(&path, "0", Column::Ints((0..40_000).map(|i| (i % 33) + part * 32).collect()));
        vector(&path, "1", Column::Ints((0..40_000).map(|i| (i % 2) * 65).collect()));
        vector(&path, "2", Column::Bytes(vec![part as u8; 40_000].into()));
        vector(&path, "2.off", Column::Ints(vec![0, 1, 2].into()));
        vector(&path, "2.str", Column::Bytes(b"ab".to_vec().into()));
        vector(&path, "3", Column::Bytes((0..40_000).map(|i| (i % 2) as u8).collect()));
        vector(&path, "3.off", Column::Ints(vec![0, 1, 2, 3].into()));
        vector(&path, "3.str", Column::Bytes(b"xxy".to_vec().into()));
        vector(&path, "4", Column::Ints(vec![part; 40_000].into()));
    }
    let q = "SELECT COUNT(DISTINCT keynum),COUNT(DISTINCT gapped),COUNT(DISTINCT word),COUNT(DISTINCT unused) FROM labels";
    let all = vec![vec![N(65), N(2), N(2), N(1)]];
    let part = vec![vec![N(33), N(2), N(1), N(1)]];
    for indexed in [false, true] {
        if indexed {
            Archive::build_index(root).unwrap();
            let index = fs::read(root.join("scan/index")).unwrap();
            let cols = &index[b"KrustIndex1\n".len()..][..4];
            assert_eq!(cols.iter().map(|&b| b & 128 != 0).collect::<Vec<_>>(), [true, false, true, false]);
        }
        for capacity in [0, 500_000, 16 << 20] {
            let mut db = Archive::open(root, capacity).unwrap();
            assert_eq!(db.query(&format!("{q} WHERE p = 1")).unwrap().rows, part);
            assert_eq!(db.query(q).unwrap().rows, all);
            assert_eq!(db.query(&format!("{q} WHERE p = 0")).unwrap().rows, part);
            assert_eq!(db.query(&format!("{q} WHERE p = 9")).unwrap().rows, vec![vec![N(0); 4]]);
            assert_eq!(db.query(q).unwrap().rows, all);
            db.clear();
            assert_eq!(db.query(q).unwrap().rows, all);
        }
    }
}

#[test]
fn length_ranking_combines_run_bounds_before_pruning_and_checks_nonempty_counts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 logs\n36000 36000 36000\nsite long\nurl text\n").unwrap();
    for p in 0..3 {
        let path = root.join(p.to_string());
        fs::create_dir(&path).unwrap();
        let site = if p == 1 { 8 } else { -10 };
        vector(&path, "0", Column::Ints(vec![site; 36_000].into()));
        vector(&path, "1", Column::Bytes((0..36_000).map(|i| if i < 4500 { 0 } else { 1u8 }).collect()));
        vector(&path, "1.off", Column::Ints(vec![0, 0, 2].into()));
        vector(&path, "1.str", Column::Bytes("é".as_bytes().to_vec().into()));
    }
    let q = "SELECT site+2,COUNT(*),SUM(octet_length(url)) FROM logs WHERE url <> '' GROUP BY site+2 HAVING COUNT(*)";
    let good = vec![vec![N(-8), N(63_000), decimal(126_000)]];
    let mut normal = Archive::open(root, 0).unwrap();
    assert_eq!(normal.query(&format!("{q} >= 63000")).unwrap().rows, good);
    Archive::build_index(root).unwrap();
    assert!(root.join("scan/0.runs").exists());
    // Neither qualifying run reaches the threshold by itself. The
    // middle partition's distinct group cannot qualify even unfiltered.
    fs::remove_file(root.join("1/1.off")).unwrap();
    let mut indexed = Archive::open(root, 0).unwrap();
    for having in [">= 63000", "= 63000", "> 62000"] {
        assert_eq!(indexed.query(&format!("{q} {having}")).unwrap().rows, good);
    }
    assert!(indexed.query(&format!("{q} > 63000")).unwrap().rows.is_empty());
    assert!(indexed.query(&format!("{q} > 999999")).unwrap().rows.is_empty());
}

#[test]
fn unsorted_text_cutoff_recovers_ties_on_more_ids_than_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("columns"), "KrustColumns1 t\n11\nid long\nword text\n").unwrap();
    let p = root.join("0");
    fs::create_dir(&p).unwrap();
    vector(&p, "0", Column::Ints((0..11).collect()));
    vector(&p, "1", Column::Bytes(vec![7, 6, 4, 3, 1, 0, 8, 2, 5, 9, 10].into()));
    vector(&p, "1.off", Column::Ints((0..=11).collect()));
    vector(&p, "1.str", Column::Bytes(b"zaxaaBaazzz".to_vec().into()));
    let mut db = Archive::open(root, 4096).unwrap();
    let result = db.query("SELECT id,word FROM t WHERE word <> 'B' ORDER BY word LIMIT 2 OFFSET 1").unwrap();
    assert_eq!(result.rows, vec![vec![N(1), text("a")], vec![N(2), text("a")]]);
    let result = db.query("SELECT id,word FROM t ORDER BY word DESC LIMIT 2").unwrap();
    assert_eq!(result.rows, vec![vec![N(5), text("z")], vec![N(6), text("z")]]);
}
