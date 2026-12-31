//! Section 7: encoded files, paging and keys. The fixtures in
//! `fixtures/encoded` were built by `make.py` with Python's zlib, the zstd
//! command, OpenSSL and hand-assembled literal blocks, independently of
//! the engine's encoder.
use krustdb_engine::{
    Database, FilePolicy, Session, TestHost, Value, crypto,
    encoded::{self, BlockCache, Codec, Defect, Key, Options},
    fs::{Fault, RealFs, SimFs, publish},
    storage,
};
use std::{path::Path, sync::{Arc, Barrier}, thread};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/encoded").join(name)).unwrap()
}

/// The fixtures' logical file: q's file of `til 2000`.
fn logical() -> Vec<u8> {
    fixture("logical.bin")
}

const MASTER: [u8; 32] = {
    let mut key = [0; 32];
    let mut i = 0;
    while i < 32 {
        key[i] = i as u8;
        i += 1;
    }
    key
};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn error(db: &mut Database, session: &mut Session, source: &str) -> String {
    db.evaluate(session, source).map(|v| panic!("{source} gave {v}")).unwrap_err().to_string()
}

/// A database over a simulated disk holding every fixture.
fn fresh() -> (TestHost, Database, Session) {
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut disk = host.fs.clone();
    for name in ["zlib.kxz", "mixed.kxz", "zstd.kxz", "lz4.kxz", "snappy.kxz", "q.kxz", "encrypted.kxz", "kek.key", "wrong.key"] {
        publish(&mut disk, Path::new(name), &fixture(name)).unwrap();
    }
    let db = Database::with_host(Box::new(host.clone()));
    (host, db, Session::default())
}

fn options(block_log: u8, codec: Codec, level: i8) -> Options {
    Options { block_log, codec, level, encrypt: false }
}

#[test]
fn independently_built_files_of_every_codec_decode() {
    let (_, mut db, mut s) = fresh();
    // The logical file is the one the engine writes for `til 2000`.
    assert_eq!(storage::encode(&eval(&mut db, &mut s, "til 2000")).unwrap(), logical());
    for (name, algorithm) in [("zlib", 2), ("mixed", 2), ("zstd", 5), ("lz4", 4), ("snappy", 3), ("q", 1)] {
        assert_eq!(shown(&mut db, &mut s, &format!("get[`:{name}.kxz]~til 2000")), "1b", "{name}");
        assert_eq!(shown(&mut db, &mut s, &format!("hcount `:{name}.kxz")), "16016", "{name}");
        assert_eq!(shown(&mut db, &mut s, &format!("-7!`:{name}.kxz")), "16016", "{name}");
        let stats = eval(&mut db, &mut s, &format!("value -21!`:{name}.kxz"));
        let Value::List(stats) = stats else { panic!("{stats}") };
        assert_eq!(stats[1..], [Value::Long(16016), Value::Int(algorithm), Value::Int(12), stats[4].clone()], "{name}");
    }
    /*
     * The engine's zlib blocks are zlib's own: encoding the same file with
     * the same options reproduces the independently built file.
     */
    assert_eq!(encoded::encode(&logical(), &options(12, Codec::Zlib, 6), None).unwrap(), fixture("zlib.kxz"));
}

#[test]
fn slices_around_block_boundaries_match_the_plain_file() {
    let plain = logical();
    let mut disk = SimFs::new();
    for name in ["zlib.kxz", "mixed.kxz", "q.kxz"] {
        publish(&mut disk, Path::new(name), &fixture(name)).unwrap();
        let ranges: [(u64, Option<u64>); 11] = [
            (0, Some(1)), (4095, Some(1)), (4090, Some(12)), (4096, Some(1)), (8191, Some(2)),
            (12287, Some(2)), (12288, None), (16000, Some(100)), (16016, Some(5)), (20000, None), (0, None),
        ];
        for (offset, length) in ranges {
            let (bytes, _) = encoded::read(&mut disk, Path::new(name), None, offset, length).unwrap();
            let start = (offset as usize).min(plain.len());
            let end = length.map_or(plain.len(), |n| (start + n as usize).min(plain.len()));
            assert_eq!(bytes, plain[start..end], "{name} at {offset} for {length:?}");
        }
    }
}

#[test]
fn a_ranged_read_decodes_only_the_blocks_it_covers() {
    let mut disk = SimFs::new();
    publish(&mut disk, Path::new("f"), &fixture("zlib.kxz")).unwrap();
    let cache = BlockCache::new(1 << 20);
    let footer = 32 + 8 * 4 + 8;
    let entry = |i: usize| {
        let bytes = fixture("zlib.kxz");
        let at = bytes.len() - 8 - 8 * (4 - i);
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) & 0xffff_ffff
    };
    // Inside the second block: one block, the magic, the footer and it.
    let (bytes, stats) = encoded::read_with(&cache, &mut disk, Path::new("f"), None, 5000, Some(100)).unwrap();
    assert_eq!(bytes, logical()[5000..5100]);
    assert_eq!((stats.blocks, stats.decoded), (1, 1));
    assert_eq!(stats.physical, 8 + 8 + footer + entry(1));
    // Across the boundary into the third: the second is cached.
    let (_, stats) = encoded::read_with(&cache, &mut disk, Path::new("f"), None, 8000, Some(400)).unwrap();
    assert_eq!((stats.blocks, stats.decoded), (2, 1));
    assert_eq!(stats.physical, 8 + 8 + footer + entry(2));
    // At the end of the file nothing is decoded.
    let (bytes, stats) = encoded::read_with(&cache, &mut disk, Path::new("f"), None, 16016, None).unwrap();
    assert!(bytes.is_empty());
    assert_eq!((stats.blocks, stats.decoded), (0, 0));
    assert_eq!(cache.decodes(), 2);
}

#[test]
fn empty_files_raw_fallback_and_short_final_blocks_round_trip() {
    let mut disk = SimFs::new();
    for codec in [Codec::Q, Codec::Zlib, Codec::Snappy, Codec::Lz4, Codec::Zstd] {
        let opts = options(12, codec, if codec == Codec::Zlib { 6 } else { 1 });
        // An empty file has no blocks.
        encoded::write(&mut disk, Path::new("empty"), &[], &opts, None).unwrap();
        assert_eq!(encoded::read(&mut disk, Path::new("empty"), None, 0, None).unwrap().0, b"");
        assert_eq!(encoded::logical_len(&mut disk, Path::new("empty"), None).unwrap(), 0);
        /*
         * Bytes that do not compress are stored raw: the file is the bytes
         * plus the magic, directory and footer.
         */
        let mut random = fastrand::Rng::with_seed(7);
        let noise: Vec<u8> = (0..5000).map(|_| random.u8(..)).collect();
        encoded::write(&mut disk, Path::new("noise"), &noise, &opts, None).unwrap();
        let stats = encoded::stats(&mut disk, Path::new("noise"), None).unwrap().unwrap();
        assert_eq!(stats.compressed, 48 + 8 * 2 + 5000, "{codec:?}");
        assert_eq!(encoded::read(&mut disk, Path::new("noise"), None, 0, None).unwrap().0, noise);
        // A short final block.
        let text: Vec<u8> = b"abcdefgh".iter().cycle().take(4096 * 2 + 17).copied().collect();
        encoded::write(&mut disk, Path::new("text"), &text, &opts, None).unwrap();
        assert_eq!(encoded::read(&mut disk, Path::new("text"), None, 8190, None).unwrap().0, text[8190..]);
        assert!(encoded::stats(&mut disk, Path::new("text"), None).unwrap().unwrap().compressed < text.len() as u64);
    }
}

#[test]
fn readers_missing_one_block_together_share_one_decode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f");
    std::fs::write(&path, fixture("zstd.kxz")).unwrap();
    let cache = Arc::new(BlockCache::new(1 << 20));
    let start = Arc::new(Barrier::new(4));
    let readers: Vec<_> = (0..4).map(|_| {
        let (cache, start, path) = (Arc::clone(&cache), Arc::clone(&start), path.clone());
        thread::spawn(move || {
            let mut disk = RealFs::new();
            start.wait();
            encoded::read_with(&cache, &mut disk, &path, None, 4100, Some(64)).unwrap().0
        })
    }).collect();
    let results: Vec<Vec<u8>> = readers.into_iter().map(|r| r.join().unwrap()).collect();
    assert!(results.iter().all(|r| *r == logical()[4100..4164]));
    assert_eq!(cache.decodes(), 1);
}

#[test]
fn a_new_file_version_is_decoded_again_and_a_failed_read_can_be_retried() {
    let mut disk = SimFs::new();
    let path = Path::new("f");
    let cache = BlockCache::new(1 << 20);
    encoded::write(&mut disk, path, &logical(), &options(12, Codec::Zlib, 6), None).unwrap();
    let read = |disk: &mut SimFs| encoded::read_with(&cache, disk, path, None, 0, Some(32)).map(|(b, _)| b);
    assert_eq!(read(&mut disk).unwrap(), logical()[..32]);
    assert_eq!(read(&mut disk).unwrap(), logical()[..32]);
    assert_eq!(cache.decodes(), 1);
    // Replaced with other contents at the same path: decoded afresh.
    let mut changed = logical();
    changed[20] = 0x55;
    encoded::write(&mut disk, path, &changed, &options(12, Codec::Zlib, 6), None).unwrap();
    assert_eq!(read(&mut disk).unwrap(), changed[..32]);
    assert_eq!(cache.decodes(), 2);
    // A read that fails is not remembered.
    encoded::write(&mut disk, path, &logical(), &options(12, Codec::Lz4, 9), None).unwrap();
    disk.fail_nth(Fault::Read, 3);
    assert!(read(&mut disk).is_err());
    assert_eq!(read(&mut disk).unwrap(), logical()[..32]);
    assert_eq!(cache.decodes(), 3);
}

#[test]
fn keys_open_the_encrypted_fixture_and_the_wrong_ones_are_named() {
    // The key file, made by `openssl enc -pbkdf2`, unwraps to its key.
    assert_eq!(Key::from_key_file(&fixture("kek.key"), b"mypassword").unwrap().bytes(), &MASTER);
    let wrong = Key::from_key_file(&fixture("kek.key"), b"guess").unwrap_err();
    assert_eq!(encoded::defect_of(&wrong), Some(Defect::KeyFile));

    let (_, mut db, mut s) = fresh();
    assert!(error(&mut db, &mut s, "get `:encrypted.kxz").contains("needs a master key"));
    eval(&mut db, &mut s, "-36!(`:wrong.key;\"mypassword\")");
    assert!(error(&mut db, &mut s, "get `:encrypted.kxz").contains("does not authenticate"));
    assert_eq!(eval(&mut db, &mut s, "-36!(`:kek.key;\"mypassword\")"), Value::Unit);
    assert_eq!(shown(&mut db, &mut s, "get[`:encrypted.kxz]~til 2000"), "1b");
    assert_eq!(shown(&mut db, &mut s, "(-21!`:encrypted.kxz)`algorithm"), "18i");
    let expected: String = logical()[4090..4102].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(shown(&mut db, &mut s, "read1 (`:encrypted.kxz;4090;12)"), format!("0x{expected}"));
    assert!(error(&mut db, &mut s, "-36!(`:kek.key;\"guess\")").contains("invalid key file or password"));

    /*
     * Damage: a changed footer byte fails authentication; plain files
     * whose directory points outside the file, or whose footer would sit
     * outside it, are named for what is wrong.
     */
    let master = Key::from_bytes(MASTER);
    let mut disk = SimFs::new();
    let mut damaged = fixture("encrypted.kxz");
    let at = damaged.len() - 20;
    damaged[at] ^= 1;
    publish(&mut disk, Path::new("e"), &damaged).unwrap();
    let e = encoded::read(&mut disk, Path::new("e"), Some(&master), 0, None).unwrap_err();
    assert_eq!(encoded::defect_of(&e), Some(Defect::Authentication));
    let mut beyond = fixture("zlib.kxz");
    let entry = beyond.len() - 16;
    beyond[entry..entry + 4].copy_from_slice(&100_000u32.to_le_bytes());
    publish(&mut disk, Path::new("b"), &beyond).unwrap();
    let e = encoded::read(&mut disk, Path::new("b"), None, 0, None).unwrap_err();
    assert_eq!(encoded::defect_of(&e), Some(Defect::BlockExtent));
    let mut outside = fixture("zlib.kxz");
    let tail = outside.len() - 8;
    outside[tail..].copy_from_slice(&1_000_000u64.to_le_bytes());
    publish(&mut disk, Path::new("o"), &outside).unwrap();
    let e = encoded::read(&mut disk, Path::new("o"), None, 0, None).unwrap_err();
    assert_eq!(encoded::defect_of(&e), Some(Defect::Footer));
    let e = encoded::read(&mut disk, Path::new("e"), None, 0, None).unwrap_err();
    assert_eq!(encoded::defect_of(&e), Some(Defect::KeyRequired));
}

#[test]
fn encrypted_files_written_here_need_the_key_to_read() {
    let (host, mut db, mut s) = fresh();
    assert!(error(&mut db, &mut s, "(`:secret;17;18;6) set til 10").contains("needs a master key"));
    eval(&mut db, &mut s, "-36!(`:kek.key;\"mypassword\")");
    assert_eq!(shown(&mut db, &mut s, "(`:secret;17;18;6) set til 10"), "`:secret");
    assert_eq!(shown(&mut db, &mut s, "get `:secret"), "0 1 2 3 4 5 6 7 8 9");
    assert_eq!(shown(&mut db, &mut s, "(-21!`:secret)`algorithm"), "18i");
    // Encrypted only, no compression.
    assert_eq!(shown(&mut db, &mut s, "(`:plainsecret;12;16;0) set `a`b; get `:plainsecret"), "`a`b");
    assert!(!String::from_utf8_lossy(&host.fs.contents(Path::new("plainsecret")).unwrap()).contains("a\0b"));
    // Another process without the key cannot read it; with it, it can.
    let mut other = Database::with_host(Box::new(host.clone()));
    let mut t = Session::default();
    assert!(error(&mut other, &mut t, "get `:secret").contains("needs a master key"));
    eval(&mut other, &mut t, "-36!(`:kek.key;\"mypassword\")");
    assert_eq!(shown(&mut other, &mut t, "sum get `:secret"), "45");
}

#[test]
fn a_failed_encoded_write_keeps_the_previous_file() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "(`:f;12;2;6) set til 3000");
    host.fs.fail_next(Fault::Write { accept: 100 });
    assert!(db.evaluate(&mut s, "(`:f;12;5;1) set til 10").is_err());
    assert_eq!(shown(&mut db, &mut s, "(sum get `:f;(-21!`:f)`algorithm)"), "4498500\n2i");
    host.fs.fail_next(Fault::Rename);
    assert!(db.evaluate(&mut s, "`:f set 1 2").is_err());
    assert_eq!(shown(&mut db, &mut s, "count get `:f"), "3000");
}

#[test]
fn appends_keep_each_files_encoding_and_tables_load_from_encoded_columns() {
    let (_, mut db, mut s) = fresh();
    eval(&mut db, &mut s, "(`:c;12;4;9) set til 5000");
    eval(&mut db, &mut s, ".[`:c;();,;til 10]");
    assert_eq!(shown(&mut db, &mut s, "(count get `:c;(-21!`:c)`algorithm)"), "5010\n4i");
    // A splayed table with a codec per column, appended to and queried.
    eval(&mut db, &mut s, "(`:t/;`a`b!((12;2;6);(12;5;3))) set .Q.en[`:.;([]a:til 3000;b:3000#`x`y`z)]");
    assert_eq!(shown(&mut db, &mut s, "((-21!`:t/a)`algorithm;(-21!`:t/b)`algorithm;-21!`:t/.d)"), "2i\n5i\n(`symbol$())!()");
    eval(&mut db, &mut s, "`:t/ upsert .Q.en[`:.;([]a:enlist 3000;b:enlist`w)]");
    assert_eq!(shown(&mut db, &mut s, "((-21!`:t/a)`algorithm;(-21!`:t/b)`algorithm)"), "2 5i");
    assert_eq!(shown(&mut db, &mut s, "count get `:t/"), "3001");
    // `.z.zd` encodes the partitions `.Q.dpft` writes.
    eval(&mut db, &mut s, ".z.zd:12 1 0; trade:([]sym:3000#`A`B`C;px:til 3000)");
    eval(&mut db, &mut s, ".Q.dpft[`:db;2024.01.02;`sym;`trade]");
    assert_eq!(shown(&mut db, &mut s, "(-21!`:db/2024.01.02/trade/px)`algorithm"), "1i");
    eval(&mut db, &mut s, "\\l db");
    assert_eq!(shown(&mut db, &mut s, "exec sum px from trade where sym=`B"), "1499500");
}

#[test]
#[cfg(unix)]
fn upsert_keeps_the_encoding_of_a_byte_named_column_after_reopen() {
    let (host, mut db, mut s) = fresh();
    eval(&mut db, &mut s, r#"n:`$"c"$enlist 0x80; t:flip (enlist n)!enlist 10 20"#);
    eval(&mut db, &mut s, "(`:t/;17;2;6) set t");
    eval(&mut db, &mut s, "`:t/ upsert t");
    drop(db);

    let mut db = Database::with_host(Box::new(host));
    let mut s = Session::default();
    eval(&mut db, &mut s, r#"p:`$":t/","c"$enlist 0x80"#);
    assert_eq!(shown(&mut db, &mut s, "(-21!p)`algorithm`logicalBlockSize`zipLevel"), "2i\n17i\n6i");
    assert_eq!(shown(&mut db, &mut s, r#""x"$string first cols get `:t/"#), ",0x80");
    assert_eq!(shown(&mut db, &mut s, "get p"), "10 20 10 20");
}

#[test]
fn boxes_and_signatures_match_independent_vectors() {
    let hex = |s: &str| (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect::<Vec<u8>>();
    // RFC 8032, section 7.1, tests 1 and 2.
    for (seed, public, message, signature) in [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
    ] {
        let (seed, public, message, signature): ([u8; 32], [u8; 32], Vec<u8>, [u8; 64]) =
            (hex(seed).try_into().unwrap(), hex(public).try_into().unwrap(), hex(message), hex(signature).try_into().unwrap());
        assert_eq!(crypto::signing_public_key(&seed), public);
        assert_eq!(crypto::sign(&seed, &message), signature);
        assert!(crypto::verify(&public, &message, &signature));
        let mut forged = signature;
        forged[10] ^= 1;
        assert!(!crypto::verify(&public, &message, &forged));
        assert!(!crypto::verify(&public, b"other", &signature));
    }
    /*
     * NaCl's box test message, with sodium-compat's keypairs and
     * ciphertext (the `crypto_box` crate's own vectors).
     */
    let alice = hex("68f208412d8dd5db9d0c6d18512e86f0ec75665ab841372d57b042b27ef89d4c");
    let bob_public = hex("e8980c86e032f1eb2975052e8d65bddd15c3b59641174ec9678a53789d92c754");
    let bob = hex("b581fb5ae182a16f603f39270d4e3b95bc008310b727a11dd4e784a0044d461b");
    let nonce: [u8; 24] = hex("69696ee955b62b73cd62bda875fc73d68219e0036b7a0b37").try_into().unwrap();
    let message = hex(concat!(
        "be075fc53c81f2d5cf141316ebeb0c7b5228c52a4c62cbd44b66849b64244ffce5ecbaaf33bd751a1ac728d45e6c61296cdc3c01233561f41db66cce314adb31",
        "0e3be8250c46f06dceea3a7fa1348057e2f6556ad6b1318a024a838f21af1fde048977eb48f59ffd4924ca1c60902e52f0a089bc76897040e082f937763848645e0705",
    ));
    let sealed = hex(concat!(
        "c03f27d188ef650cd12936913137bb17ed4c98c2648939e2e1d2e855470a7b8c632cabfd5ab3b3c2d313dc8c9ecf5da173e1f9c318cdef1dced6d2519e695085",
        "e6b5c401a2bd5331442986c7076d412625497c4cb2fd94c6f103961033b2c930d7e82e0341f29d3879bd6ab9d881ea3a1f365d634e653c6e171aac7fc1e76934",
        "d23be6f04a54010808dbf0f9bd30f63b68d026",
    ));
    let (alice, bob): ([u8; 32], [u8; 32]) = (alice.try_into().unwrap(), bob.try_into().unwrap());
    let bob_public: [u8; 32] = bob_public.try_into().unwrap();
    let alice_public = crypto::box_public_key(&alice);
    assert_eq!(crypto::box_public_key(&bob), bob_public);
    assert_eq!(crypto::seal_box(&bob_public, &alice, &nonce, &message), sealed);
    assert_eq!(crypto::open_box(&alice_public, &bob, &nonce, &sealed).unwrap(), message);
    let mut tampered = sealed.clone();
    tampered[40] ^= 1;
    assert!(crypto::open_box(&alice_public, &bob, &nonce, &tampered).is_none());
    let mut other_nonce = nonce;
    other_nonce[0] ^= 1;
    assert!(crypto::open_box(&alice_public, &bob, &other_nonce, &sealed).is_none());
}

#[test]
fn options_errors_and_qs_compressed_forms_match_the_reference() {
    let (_, mut db, mut s) = fresh();
    for (source, text) in [
        ("(`:bad;11;2;6) set til 9", "bad blockSize 2048 for bad$"),
        ("(`:bad;21;2;6) set til 9", "bad blockSize 2097152 for bad$"),
        ("(`:bad;17;9;6) set til 9", "unsupported compression algo 9 for bad$"),
        ("(`:bad;17;2;10) set til 9", "unsupported compression Level 10 for bad$"),
    ] {
        assert_eq!(error(&mut db, &mut s, source), text);
    }
    // `.z.zd` is the default; algorithm 0 is a plain file.
    assert_eq!(shown(&mut db, &mut s, ".z.zd:17 2 6; `:sm set 1 2 3; value -21!`:sm"), "77\n40\n2i\n17i\n6i");
    // An empty dictionary shows nothing on the console, as in q.
    assert_eq!(shown(&mut db, &mut s, "(`:z0;17;0;0) set 1 2; -21!`:z0"), "");
    assert_eq!(shown(&mut db, &mut s, "-3!-21!`:z0"), "\"(`symbol$())!()\"");
    /*
     * `-18!` is q's IPC compression (the reference's sizes and header) and
     * `-22!` the serialized length.
     */
    assert_eq!(shown(&mut db, &mut s, "count -18!til 1000"), "3276");
    assert_eq!(shown(&mut db, &mut s, "4#-18!100000#0"), "0x01000100");
    assert_eq!(shown(&mut db, &mut s, "((-9!-18!til 100000)~til 100000;(-18!1)~-8!1;-22!til 100;-22!([]a:til 10))"), "1b\n1b\n814\n111");
    // `.Q.gz` is gzip with the reference's header.
    let gz = eval(&mut db, &mut s, ".Q.gz (9;\"hello\")");
    let Value::Vector(krustdb_engine::Column::Chars(bytes)) = &gz else { panic!("{gz}") };
    assert_eq!(bytes.to_vec(), b"\x1f\x8b\x08\0\0\0\0\0\x02\x13\xcbH\xcd\xc9\xc9\x07\0\x86\xa6\x106\x05\0\0\0");
    assert_eq!(shown(&mut db, &mut s, "(.Q.gz .Q.gz (9;\"hello\");count .Q.gz (9;1000#\"a\");type .Q.gz)"), "\"hello\"\n29\n104h");
    assert_eq!(error(&mut db, &mut s, ".Q.gz \"\""), "length");
}

#[test]
fn streamed_plain_range_stays_on_open_generation_and_limits_chunk_size() {
    let mut disk = SimFs::new();
    let mut writer = disk.clone();
    let path = Path::new("source");
    let original: Vec<u8> = (0..160000).map(|i| (i % 251) as u8).collect();
    publish(&mut disk, path, &original).unwrap();
    let mut received = Vec::new();
    let stats = encoded::visit_with(encoded::cache(), &mut disk, path, None, 31, Some(150000), |chunk| {
        assert!(chunk.len() <= 65536);
        if received.is_empty() { publish(&mut writer, path, b"replacement")?; }
        received.extend_from_slice(chunk);
        Ok(())
    }).unwrap();
    assert_eq!(received, original[31..150031]);
    assert_eq!(stats.physical, 150000);
}

#[test]
fn large_zstd_mappings_check_raw_blocks_tails_and_late_corruption() {
    verify_large_mapping(Codec::Zstd);
}

#[test]
fn large_lz4_mappings_check_raw_blocks_tails_and_late_corruption() {
    verify_large_mapping(Codec::Lz4);
}

fn verify_large_mapping(codec: Codec) {
    let mut disk = SimFs::new();
    let path = Path::new("large.column");
    let mut plain = vec![0u8; (2 << 20) + 12345];
    let mut rng = fastrand::Rng::with_seed(147);
    rng.fill(&mut plain[..1 << 17]);
    for i in (1 << 17..plain.len()).step_by(73) {
        plain[i] = i as u8;
    }
    let mut bytes = encoded::encode(&plain, &options(17, codec, 1), None).unwrap();
    publish(&mut disk, path, &bytes).unwrap();
    let mapped = encoded::map(&mut disk, path, None).unwrap();
    assert_eq!(mapped.bytes(), plain);
    // Use the validated format's block lengths to corrupt only the last frame.
    let count = plain.len().div_ceil(1 << 17);
    let directory = bytes.len() - (count + 1) * 8;
    let mut start = 8;
    for i in 0..count - 1 {
        let pos = directory + 8 * i;
        start += u32::from_le_bytes(bytes[pos..pos+4].try_into().unwrap()) as usize;
    }
    if codec == Codec::Lz4 {
        // LZ4 has no magic. An all-zero frame starts with an invalid back-reference.
        bytes[start..directory - 32].fill(0);
    } else {
        bytes[start] ^= 1;
    }
    publish(&mut disk, path, &bytes).unwrap();
    let err = encoded::map(&mut disk, path, None).err().expect("bad last frame");
    assert_eq!(encoded::defect_of(&err), Some(Defect::Block));
    assert_eq!(mapped.bytes(), plain);
}
