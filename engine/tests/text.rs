//! Display (`.Q.s`, `.Q.s1`, `-3!`, `\P`, `\c`), `string`, the string
//! verbs, temporal parts and text-to-temporal parsing.
use krustdb_engine::{Database, ErrorKind, Session, TestHost, Value};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn fresh() -> (Database, Session) {
    (Database::with_host(Box::new(TestHost::default())), Session::default())
}

/// The text of a char vector result.
fn text(db: &mut Database, s: &mut Session, source: &str) -> String {
    match eval(db, s, source) {
        Value::Vector(krustdb_engine::Column::Chars(c)) => String::from_utf8(c.to_vec()).unwrap(),
        other => panic!("{source}: not text: {other:?}"),
    }
}

/// `x` and `y` evaluate to the same value; `x` may be several statements.
fn same(db: &mut Database, s: &mut Session, x: &str, y: &str) {
    let (left, right) = (eval(db, s, x), eval(db, s, y));
    assert!(left.identical(&right), "{x}: {left:?}\n   want {y}: {right:?}");
}

#[test]
fn the_console_form_matches_q_for_every_shape() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("1", "1\n"), ("1.5", "1.5\n"), ("1f", "1f\n"), ("0Nh", "0Nh\n"), ("`a", "`a\n"), ("\"a\"", "\"a\"\n"),
        ("1 2 3", "1 2 3\n"), ("enlist 1", ",1\n"), ("()", ""), ("()!()", ""),
        ("(1;`a)", "1\n`a\n"), ("enlist (1 2;3 4)", "1 2 3 4\n"), ("(1;(2;(3;4)))", "1\n(2;3 4)\n"), ("(::;1)", "::\n1\n"),
        ("(`a`b!1 2;3)", "`a`b!1 2\n3\n"), ("`a`b!(([]x:1 2);3)", "a| +(,`x)!,1 2\nb| 3\n"),
        ("([]a:1.5 2;b:`x`yyy)", "a   b  \n-------\n1.5 x  \n2   yyy\n"),
        ("([]a:0N 1;b:0n 2)", "a b\n---\n   \n1 2\n"),
        ("([]a:(\"ab\";\"cdef\"))", "a     \n------\n\"ab\"  \n\"cdef\"\n"),
        ("([]a:1 2)!([]b:(\"xx\";\"y\"))", "a| b   \n-| ----\n1| \"xx\"\n2| \"y\" \n"),
    ] {
        assert_eq!(text(&mut db, &mut s, &format!(".Q.s {source}")), expected, "{source}");
    }
}

#[test]
fn source_text_reads_back_as_the_same_value() {
    let (mut db, mut s) = fresh();
    for source in [
        "1 2 3", "enlist 1", "`a`b", "\"ab\"", "(1;`a;\"b\")", "`a`b!1 2", "([]a:1 2;b:`x`y)", "([k:1 2]v:3 4)",
        "`s#1 2 3", "(`symbol$())!()", "(1 2;3 4)", "enlist `a`b!1 2", "([]s:(\"ab\";\"c\"))", "2020.01.02 2020.01.03",
        "`u#`a`b", "`s#(1;`a)",
    ] {
        // Read back in k mode, where `,x` and `+x` are unary verbs.
        same(&mut db, &mut s, &format!("value \"k)\",-3!{source}"), source);
        assert_eq!(text(&mut db, &mut s, &format!("-3!{source}")), text(&mut db, &mut s, &format!(".Q.s1 {source}")), "{source}");
    }
    assert_eq!(text(&mut db, &mut s, "-3!([]a:1 2)"), "+(,`a)!,1 2");
}

#[test]
fn precision_and_console_size_shape_the_text() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "system\"P 3\"");
    assert_eq!(text(&mut db, &mut s, ".Q.s ([]a:1.23456 2)"), "a   \n----\n1.23\n2   \n");
    assert_eq!(text(&mut db, &mut s, "string 1234567.0"), "1.23e+06");
    eval(&mut db, &mut s, "system\"P 0\"");
    assert_eq!(text(&mut db, &mut s, "string 0.1"), "0.10000000000000001");
    eval(&mut db, &mut s, "system\"P 7\"");
    eval(&mut db, &mut s, "system\"c 5 20\"");
    // Lines keep width-3 characters and `..`; seven lines show at most.
    assert_eq!(text(&mut db, &mut s, ".Q.s til 100"), "0 1 2 3 4 5 6 7 8..\n");
    assert_eq!(text(&mut db, &mut s, ".Q.s ([]a:til 100)"), "a\n-\n0\n1\n2\n3\n4\n..\n");
    assert_eq!(text(&mut db, &mut s, "-3!til 100"), "0 1 2 3 4 5 6 7 8..");
}

#[test]
fn string_gives_q_text_for_atoms_lists_and_tables() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("string 0n", "\"\""), ("string 0Nd", "\"\""), ("x:string (::); x", "\"::\""), ("string `abc", "\"abc\""),
        ("string 1 2", "(enlist \"1\";enlist \"2\")"), ("string ([]a:1 2)", "([]a:(enlist \"1\";enlist \"2\"))"),
        ("string 0Ng", "\"00000000-0000-0000-0000-000000000000\""),
    ] {
        same(&mut db, &mut s, source, expected);
    }
}

#[test]
fn string_verbs_split_join_and_reshape_text() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("\",\" vs \"a,,b\"", "(enlist \"a\";\"\";enlist \"b\")"),
        ("\", \" vs \"a, b, c\"", "(enlist \"a\";enlist \"b\";enlist \"c\")"),
        ("` vs `a.b.c", "`a`b`c"), ("` vs `:a/b/c", "`:a/b`c"),
        ("2 vs 5", "1 0 1"), ("2 vs -5", "0 1 1"), ("24 60 60 vs 3725", "1 2 5"), ("0 24 60 vs 3725", "2 14 5"),
        ("2 vs 1 2 3", "(0 1 1;1 0 1)"), ("0x00 vs 1i", "0x00000001"), ("0b vs 5h", "0000000000000101b"),
        ("\",\" sv (enlist\"a\";enlist\"b\")", "\"a,b\""), ("` sv `:a`b`c", "`:a/b/c"), ("` sv `a`b", "`a.b"),
        ("24 60 60 sv 1 2 5", "3725"), ("0x00 sv 0x0001", "1h"), ("0b sv 0000000000000101b", "5h"),
        ("upper `abc", "`ABC"), ("lower (\"AB\";\"Cd\")", "(\"ab\";\"cd\")"),
        ("trim (\"  a\";`b)", "(enlist \"a\";`b)"), ("ltrim \"  ab  \"", "\"ab  \""), ("rtrim \"  ab  \"", "\"  ab\""),
        ("md5 \"abc\"", "0x900150983cd24fb0d6963f7d28e17f72"),
        (".Q.sha1 \"abc\"", "0xa9993e364706816aba3e25717850c26c9cd0d89d"),
        ("ssr[\"hello\";\"l\";\"L\"]", "\"heLLo\""), ("ssr[\"hello\";\"l\";upper]", "\"heLLo\""),
    ] {
        same(&mut db, &mut s, source, expected);
    }
    // `sv` undoes `vs` for strings, symbol paths and bases.
    for (sep, value) in [("\",\"", "\"a,b,,c\""), ("` ", "`a.b.c"), ("10 ", "12345")] {
        same(&mut db, &mut s, &format!("{sep}sv {sep}vs {value}"), value);
    }
    for (source, kind) in [("\",\" vs \",\"", ErrorKind::Type), ("\"\" vs \"abc\"", ErrorKind::Length), ("upper 1", ErrorKind::Type), ("md5 `abc", ErrorKind::Type)] {
        assert_eq!(db.evaluate(&mut s, source).expect_err(source).kind(), kind, "{source}");
    }
}

#[test]
fn temporal_parts_come_by_cast_and_by_dot() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("`year$2020.03.15", "2020i"), ("`mm$2020.03m", "3i"), ("`dd$2020.03.15", "15i"), ("`week$2000.01.01", "1999.12.27"),
        ("`hh$0D36:00", "12i"), ("`uu$12:34:56", "34i"), ("`ss$12:34", "0i"), ("`year$0Nd", "0Ni"), ("`year$0Wd", "0Wi"),
        ("d:2020.03.15; d.month", "2020.03m"), ("p:2020.03.15D12:34:56.123456789; p.timespan", "0D12:34:56.123456789"),
        ("p:2020.03.15D12:34:56.123456789; p.minute", "12:34"),
        ("t:([]d:2020.03.15 2021.04.16); select d.month from t", "([]month:2020.03 2021.04m)"),
        (".Q.addmonths[2020.01.31;1]", "2020.03.02"), (".Q.addmonths[2020.02.29;12]", "2021.03.01"),
    ] {
        same(&mut db, &mut s, source, expected);
    }
    /*
     * A model of the calendar: every day from 1900 to 2100 round-trips
     * through its parts and through text.
     */
    same(&mut db, &mut s, "d:1900.01.01+til 73049; d~\"D\"$string d", "1b");
    same(&mut db, &mut s, "d~\"D\"$(string `year$d),'\"-\",'(-2#'\"0\",'string `mm$d),'\"-\",'-2#'\"0\",'string `dd$d", "1b");
    assert_eq!(db.evaluate(&mut s, "`dd$2020.03m").expect_err("dd").text(), "dd");
    assert_eq!(db.evaluate(&mut s, "x:1 2 3; x.year").expect_err("x.year").kind(), ErrorKind::Type);
}

#[test]
fn text_parses_into_dates_and_times() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("\"D\"$\"2020-01-02\"", "2020.01.02"), ("\"D\"$\"20200102\"", "2020.01.02"), ("\"D\"$\"2020/01/02\"", "2020.01.02"),
        ("\"D\"$\"01/02/2020\"", "2020.01.02"), ("\"D\"$\"20200230\"", "0Nd"), ("\"M\"$\"202001\"", "2020.01m"),
        ("\"P\"$\"2020-01-02T12:34:56.123\"", "2020.01.02D12:34:56.123"), ("\"P\"$\"2020-01-02T12:34:56+01:00\"", "2020.01.02D12:34:56"),
        ("\"P\"$\"1577934000\"", "2020.01.02D03:00"), ("\"P\"$\"1577934000123\"", "0Np"),
        ("\"U\"$\"1234\"", "12:34"), ("\"V\"$\"123456\"", "12:34:56"), ("\"T\"$\"123456789\"", "12:34:56.789"), ("\"J\"$\"-0W\"", "-0W"),
    ] {
        same(&mut db, &mut s, source, expected);
    }
    eval(&mut db, &mut s, "system\"z 1\"");
    same(&mut db, &mut s, "\"D\"$\"02/01/2020\"", "2020.01.02");
    eval(&mut db, &mut s, "system\"z 0\"");
}

#[test]
fn local_time_follows_the_utc_offset() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "system\"o 2\"");
    same(&mut db, &mut s, "system\"o\"", "2i");
    same(&mut db, &mut s, "ltime 2020.01.01D12:00", "2020.01.01D14:00");
    same(&mut db, &mut s, "gtime 2020.01.01D12:00", "2020.01.01D10:00");
    same(&mut db, &mut s, "(.z.P-.z.p) within 0D01:59:59 0D02:00:01", "1b");
    eval(&mut db, &mut s, "system\"o -3\"");
    same(&mut db, &mut s, "(.z.P-.z.p) within -0D03:00:01 -0D02:59:59", "1b");
}

#[test]
fn standard_helpers_are_first_class_and_keep_scalar_shapes() {
    let (mut db, mut s) = fresh();
    assert_eq!(text(&mut db, &mut s, "f:.Q.f[2;];f 0.015"), "0.02");
    assert_eq!(text(&mut db, &mut s, ".Q.fmt[3;2;3.14]"), "***");
    assert_eq!(text(&mut db, &mut s, ".Q.f[2;0n]"), "");
    same(&mut db, &mut s, ".Q.ty 0#0j", r#""j""#);
    same(&mut db, &mut s, "value `.Q.a", ".Q.a");
}

#[test]
fn json_infinity_options_reach_nested_values_and_unicode_offsets_count_bytes() {
    let (mut db, mut s) = fresh();
    assert_eq!(text(&mut db,&mut s,".j.jd (0w -0w;(enlist `null0w)!enlist 1b)"), "[null,null]");
    assert_eq!(text(&mut db,&mut s,".j.jd (0w -0w;(enlist `null0w)!enlist 0b)"), "[inf,-inf]");
    assert_eq!(db.evaluate(&mut s,r#".j.k "\"é\"x""#).unwrap_err().text(), "illegal char x at 4");
}

#[test]
fn identifier_and_base64_roundtrips_preserve_zero_and_arbitrary_bytes() {
    let mut db = krustdb_engine::Database::new();
    let mut s = db.console_session();
    for q in [".Q.j12 .Q.x12 12345", ".Q.j10 .Q.x10 12345"] {
        assert_eq!(db.evaluate(&mut s,q).unwrap(), krustdb_engine::Value::Long(12345));
    }
    assert_eq!(db.evaluate(&mut s,"0x00ff80~.Q.atob .Q.btoa 0x00ff80").unwrap(),krustdb_engine::Value::Bool(true));
    assert_eq!(db.evaluate(&mut s,".Q.atob \"!!!\"").unwrap_err().text(),"domain");
}

#[test]
fn enumerated_vector_source_preserves_shape_and_symbol_attributes() {
    let (mut db, mut s) = fresh();
    db.evaluate(&mut s,"sym:`a`b").unwrap();
    for (q, expected) in [
        ("-3!`sym$()", "`sym$()"),
        ("-3!`sym$enlist`a", "`sym$,`a"),
        ("-3!asc `sym$`b`a", "`s#`sym$`s#`a`b"),
    ] {
        assert_eq!(text(&mut db,&mut s,q),expected);
    }
}

#[test]
fn sanitized_schema_resolves_reserved_names_and_collisions_in_order() {
    let (mut db, mut s) = fresh();
    same(&mut db,&mut s,"cols .Q.id flip (`$(\"count+\";\"count*\";\"count1\"))!(1 2;3 4;5 6)","`count1`count11`count12");
    same(&mut db,&mut s,"key .Q.id (`$(\"a/b\";\"ab\";\"select\"))!1 2 3","`ab`ab1`select1");
}

#[test]
fn command_options_and_typed_defaults() {
    let mut db = krustdb_engine::Database::new();
    let mut s = krustdb_engine::Session::default();
    for source in [
        r#".Q.opt ("script.q";"-day";"2020.01.01");.Q.x~enlist "script.q""#,
        r#"(.Q.opt enlist "-flag")~(enlist `flag)!enlist ()"#,
        r#"(.Q.def[`a`b!(1.5;2000.01.01);.Q.opt ("-a";"2.5")])~`a`b!(2.5;2000.01.01)"#,
        r#"(.Q.def[(enlist `n)!enlist 1;.Q.opt ("-n";"invalid")])~(enlist `n)!enlist 0N"#,
    ] {
        assert_eq!(db.evaluate(&mut s, source).unwrap(), krustdb_engine::Value::Bool(true), "{source}");
    }
}

#[test]
fn internal_format_hash_and_symbol_operations_match_their_q_forms() {
    let (mut db, mut s) = fresh();
    for (a,b) in [("-1!`hello","`:hello"),("-2!`s#1 2 3","`s"),
        (r#"-15!"abc""#,r#"md5 "abc""#),(r#"-33!"abc""#,r#".Q.sha1 "abc""#),
        ("-27!(3i;1 2.5)",r#"("1.000";"2.500")"#),("-27!(0i;1.5)",r#""2.""#)] {
        same(&mut db, &mut s, a, b);
    }
    assert_eq!(db.evaluate(&mut s,"-27!(3i;`abc)").unwrap_err().kind(), ErrorKind::Type);
}

#[test]
fn spreadsheetml_workbooks_keep_named_tables_and_escape_sheet_names() {
    let mut db = krustdb_engine::Database::new();
    let mut session = krustdb_engine::Session::default();
    let xml = db.evaluate(&mut session, r#".h.edsn[(`$("B&Q";"A\"B"))!(([]n:enlist 42);([]s:enlist `last))]"#).unwrap();
    let krustdb_engine::Value::List(lines) = xml else { panic!("expected XML lines"); };
    let krustdb_engine::Value::Vector(krustdb_engine::Column::Chars(body)) = &lines[1] else { panic!("expected workbook"); };
    let body = std::str::from_utf8(body).unwrap();
    let first = body.find(r#"<Worksheet ss:Name="B&amp;Q">"#).unwrap();
    let second = body.find(r#"<Worksheet ss:Name="A&quot;B">"#).unwrap();
    assert!(body[first..second].contains(r#"<Data ss:Type="Number">42</Data>"#));
    assert!(body[second..].contains(r#"<Data ss:Type="String">last</Data>"#));
    assert_eq!(body.matches("</Worksheet>").count(), 2);
    assert!(body.ends_with("</Workbook>"));
}

#[test]
fn uri_escape_map_is_a_serializable_function_of_raw_character_codes() {
    let mut db = krustdb_engine::Database::new();
    let mut session = krustdb_engine::Session::default();
    for q in [r#"u:.h.hug "a/";"a/%20%ff"~u "c"$0x612f20ff"#,
              r#"v:-9!-8!u;"%21a"~v "!a""#, "105h~type u"] {
        assert_eq!(db.evaluate(&mut session, q).unwrap(), krustdb_engine::Value::Bool(true), "{q}");
    }
}

#[test]
fn web_table_page_resolves_names_and_honors_the_http_display_limits() {
    let mut db = krustdb_engine::Database::new();
    let mut s = krustdb_engine::Session::default();
    let result = db.evaluate(&mut s, r#"t:([]a:til 50);system "C 10 70";.h.jx[8;`t]"#).unwrap();
    let krustdb_engine::Value::List(lines) = result else { panic!("expected page"); };
    let bytes = |i: usize| match &lines[i] {
        krustdb_engine::Value::Vector(krustdb_engine::Column::Chars(c)) => std::str::from_utf8(c).unwrap(),
        _ => panic!("expected text line"),
    };
    assert!(bytes(0).contains(r#"href="?[14">down"#));
    assert!(bytes(0).ends_with("50[8]"));
    assert_eq!(lines.len(), 10);
    assert_eq!(bytes(4).trim(), "8");
    assert_eq!(bytes(9).trim(), "13");
    assert_eq!(db.evaluate(&mut s, ".h.jx[0;`missing]").unwrap_err().text(), "missing");
    assert_eq!(db.evaluate(&mut s, r#"system "C 1 9000";system "C""#).unwrap().to_string(), "10 2000i");
}

#[test]
fn marqdown_creates_navigation_and_content_files_from_the_document_source() {
    use krustdb_engine::{Database, FilePolicy, Session, TestHost, Value};
    use std::path::Path;
    let host = TestHost::new(FilePolicy::AllOrigins);
    let mut db = Database::with_host(Box::new(host.clone()));
    let mut session = Session::default();
    db.evaluate(&mut session, r#"`:src/manual.txt 0:("Manual";"---";". A&B";"look <here>";"\tfoo";" raw";"a\t b")"#).unwrap();
    assert_eq!(db.evaluate(&mut session, ".h.ht `manual").unwrap(), Value::Unit);
    for (file, parts) in [
        ("manual.htm", &["a/_manual.htm", "a/manual.htm"][..]),
        ("a/_manual.htm", &["manual.htm#s1", "A&amp;B"][..]),
        ("a/manual.htm", &["<hr>",r#"id="s1""#,"look &lt;here&gt;","<code>foo</code>","<xmp>raw","<td>a</td><td>b</td>"][..]),
    ] {
        let data = host.fs.contents(Path::new(file)).unwrap();
        let text = std::str::from_utf8(&data).unwrap();
        for part in parts { assert!(text.contains(part), "{file}: {part}"); }
    }
}

#[test]
fn internal_base64_uses_the_same_byte_formats_as_named_helpers() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("-32!0x00ff", r#""AP8=""#),
        ("-32!01b", r#""AAE=""#),
        ("-44!0x51513d3d", "enlist 0x41"),
        ("-44!-32!0x", "0x"),
        (".Q.atob .Q.btoa 01b", "0x0001"),
    ] {
        same(&mut db, &mut s, source, expected);
    }
    for (source, kind) in [("-44!0x2121", ErrorKind::Domain), ("-32!1", ErrorKind::Type)] {
        assert_eq!(db.evaluate(&mut s, source).unwrap_err().kind(), kind);
    }
}

#[test]
fn unknown_internal_function_reports_domain_before_table_keying() {
    let (mut db, mut s) = fresh();
    for source in ["-999!1", "-999!([]k:1 2;v:3 4)", "-999!()", "{-999!x} 1"] {
        assert_eq!(db.evaluate(&mut s, source).unwrap_err().kind(), ErrorKind::Domain, "{source}");
    }
    assert_eq!(db.evaluate(&mut s, "-17!1").unwrap_err().kind(), ErrorKind::Nyi);
    same(&mut db, &mut s, "1!([]k:1 2;v:3 4)", "([k:1 2]v:3 4)");
}

#[test]
fn string_replacement_keeps_callback_order_errors_and_unmatched_bytes() {
    let (mut db, mut s) = fresh();
    for (q, expected) in [
        (r#"ssr["aaaaa";"aa";"X"]"#, "XXa"),
        (r#"ssr["aaaaa";"aa";""]"#, "a"),
        (r#"ssr["abcde";"[a-c]?";"xyz"]"#, "xyzxyze"),
        (r#"ssr["abc";"z";1]"#, "abc"),
        (r#"ssr[();"ab";""]"#, ""),
        (r#"c:"";ssr["xabcda";"[a-c]";{c::c,x;upper x}]"#, "xABCdA"),
        ("c", "abca"),
        (r#"ssr["abbc";"b";{"X"}]"#, "aXXc"),
    ] {
        assert_eq!(text(&mut db, &mut s, q), expected);
    }
    let fail = r#"c:"";ssr["xabcda";"[a-c]";{c::c,x;if[2=count c;:1];upper x}]"#;
    assert_eq!(db.evaluate(&mut s, fail).unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(text(&mut db, &mut s, "c"), "ab");
    for q in [r#"ssr["abc";"*[";"a"]"#, r#"ssr["abc";"*[";upper]"#] {
        assert_eq!(db.evaluate(&mut s, q).unwrap_err().text(), "[");
    }
}
