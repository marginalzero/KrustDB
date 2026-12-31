//! Section 9: the lexer, the parser and public syntax trees.
use krustdb_engine::{
    Column, Database, ErrorKind, Mode, Session, Value,
    parse::{self, Span},
};

fn eval(db: &mut Database, session: &mut Session, source: &str) -> Value {
    db.evaluate(session, source).unwrap_or_else(|e| panic!("{source}: '{e}"))
}

fn shown(db: &mut Database, session: &mut Session, source: &str) -> String {
    eval(db, session, source).to_string()
}

fn fresh() -> (Database, Session) {
    (Database::new(), Session::default())
}

/// The q text of `parse source`, one item per line as the console shows a
/// general list.
fn tree(source: &str) -> String {
    let (mut db, mut s) = fresh();
    let text = Value::Vector(Column::Chars(source.as_bytes().to_vec().into()));
    let parse = eval(&mut db, &mut s, "parse");
    db.apply(&mut s, &parse, vec![text]).unwrap().to_string()
}

#[test]
fn expressions_associate_to_the_right_and_tokens_keep_their_boundaries() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "2*3+4"), "14");
    // A semicolon in a string is part of the string, one token.
    assert_eq!(shown(&mut db, &mut s, "count \"a;b\""), "3");
    assert_eq!(shown(&mut db, &mut s, "-4!\"f[\\\"a;b\\\";1]\""), ",\"f\"\n,\"[\"\n\"\\\"a;b\\\"\"\n,\";\"\n,\"1\"\n,\"]\"");
    // A slash after a blank starts a comment; attached, it is an iterator.
    assert_eq!(shown(&mut db, &mut s, "x:1 2 3; x /comment"), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, "+/x"), "6");
    assert_eq!(shown(&mut db, &mut s, "0 +/ x"), "6");
    assert_eq!(shown(&mut db, &mut s, "1+\n/\nall of this\nis a comment\n\\\n2"), "3");
    assert_eq!(eval(&mut db, &mut s, "/ only a comment"), Value::Unit);
    // Over cannot modify a number: `2/3` is not a fraction.
    assert_eq!(db.evaluate(&mut s, "1+2/3").unwrap_err().text(), "/");
}

#[test]
fn a_parse_failure_names_the_text_and_its_offset_in_the_original_source() {
    let (mut db, mut s) = fresh();
    for (source, text, position) in [
        ("1+(2;3]", "]", 6),
        ("1+2)", ")", 3),
        ("lj:1; lj", "lj", 0),
        ("lj~-9!-8!lj", "lj", 0),
        ("value 'a'", "'", 6),
        ("f[1;2", "[", 1),
        ("q)1+2)", ")", 5),
        ("k)1+(2", "(", 4),
        ("\"abc", "\"", 0),
        ("1;\"unfinished\\", "\"", 2),
        (r#""\x\\";42"#, r#""\x\\""#, 0),
        ("{x+1", "{", 0),
        ("2b", "2b", 0),
        ("1 32768h", "32768", 2),
        ("1in 1 2", "1in", 0),
        ("1 2i 3", "2i", 2),
        ("2020.02.30", "2020.02.30", 0),
        ("23:60", "23:60", 0),
        ("\"\\x\"", "\"\\x\"", 0),
    ] {
        let error = db.evaluate(&mut s, source).unwrap_err();
        assert_eq!((error.kind(), error.text(), error.position()), (ErrorKind::Parse, text, Some(position)), "{source}");
    }
}

#[test]
fn captured_join_and_statement_signal_remain_available() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "type[(lj)]"), "104h");
    assert_eq!(shown(&mut db, &mut s, "type[lj]"), "104h");
    assert_eq!(shown(&mut db, &mut s, "lj[([]k:1 2);([k:1 2]v:3 4)]~(([]k:1 2) lj ([k:1 2]v:3 4))"), "1b");
    assert_eq!(db.evaluate(&mut s, "{'x}[`problem]").unwrap_err().text(), "problem");
}

#[test]
fn plain_and_positioned_trees_for_holes_assignment_statements_lambdas_and_queries() {
    // The plain trees, as q gives them.
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("a[1]:2", "(:;(`a;1);2)"),
        ("a;;b", "(\";\";`a;::;`b)"),
        ("{x+y}", "{x+y}"),
        ("select a from t where b>1", "(?;`t;enlist enlist(>;`b;1);0b;(enlist`a)!enlist`a)"),
        ("`a", "enlist`a"),
        ("ab", "`ab"),
        ("neg 1", "(neg;1)"),
        ("$[a;b;c]", "($;`a;`b;`c)"),
        ("([]a:1 2)", "(flip;(!;enlist enlist`a;(enlist;1 2)))"),
    ] {
        let check = format!("(parse \"{}\")~{expected}", source.replace('"', "\\\""));
        assert_eq!(shown(&mut db, &mut s, &check), "1b", "{source}: {}", tree(source));
    }
    /*
     * `if` is a general list of symbols, which `(`if;`a;`b)` written in q
     * would not be.
     */
    assert_eq!(shown(&mut db, &mut s, "p:parse \"if[a;b]\"; (type p;p 0;p 1;p 2)~(0h;`if;`a;`b)"), "1b");
    assert_eq!(shown(&mut db, &mut s, "p:parse \"exec a from t\"; (-3!p;type last p)~(\"(?;`t;();();,`a)\";0h)"), "1b");
    // The positioned trees: each node's range in the source.
    let spans = |source: &str| {
        let root = parse::positioned(source, Mode::Q).unwrap();
        let mut out = vec![(root.span.start, root.span.end)];
        out.extend(root.children.iter().map(|c| (c.span.start, c.span.end)));
        out
    };
    assert_eq!(spans("f[;1]"), [(0, 5), (0, 1), (2, 2), (3, 4)]);
    assert_eq!(spans("a[1]:2"), [(0, 6), (2, 3), (5, 6)]);
    assert_eq!(spans("a;;b"), [(0, 4), (0, 1), (2, 2), (3, 4)]);
    assert_eq!(spans("{x+y}"), [(0, 5)]);
    let query = parse::positioned("select a from t where b>1", Mode::Q).unwrap();
    assert_eq!(query.span, Span { start: 0, end: 25 });
    let children: Vec<(usize, usize)> = query.children.iter().map(|c| (c.span.start, c.span.end)).collect();
    assert_eq!(children, [(7, 8), (14, 15), (22, 25)]);
    // A child's tree is the subtree of its source text.
    assert_eq!(query.children[2].tree.to_string(), "(>;`b;1)".replace("(", "").replace(")", "").replace(';', "\n"));
}

#[test]
fn eval_parse_agrees_with_evaluating_the_source() {
    let setup = "t:([]a:1 2 3;b:10 20 30); f:{[p;q] p-q}; x:4 5 6";
    for source in [
        "1+2*3", "f[10;3]", "f[;3] 10", "x[1]", "x,'x", "+/[x]", "neg x", "count each (1 2;3)", "enlist 7",
        "(1;2 3;`a)", "`a`b!1 2", "([]c:1 2)", "([k:1 2]v:3 4)", "$[1b;`y;`n]", "a:5; a+1", "select a from t where b>15",
        "exec b from t where a<3", "select from t", "{x*y}[3;4]", "x+:1; x", "@[x;0;neg]", "'[neg;+][1;2]",
    ] {
        let (mut direct, mut s) = fresh();
        eval(&mut direct, &mut s, setup);
        let expected = eval(&mut direct, &mut s, source);
        let (mut via_tree, mut t) = fresh();
        eval(&mut via_tree, &mut t, setup);
        let text = format!("eval parse \"{}\"", source.replace('"', "\\\""));
        let got = eval(&mut via_tree, &mut t, &text);
        assert!(got.identical(&expected), "{source}: {got} through the tree, {expected} directly");
    }
}

#[test]
fn a_symbol_and_a_name_of_the_same_spelling_take_different_paths() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "a:5");
    assert_eq!(shown(&mut db, &mut s, "parse \"`a\""), ",`a");
    // A one-character string is a character, which `parse` rejects.
    assert_eq!(db.evaluate(&mut s, "parse \"a\"").unwrap_err().kind(), ErrorKind::Type);
    assert_eq!(shown(&mut db, &mut s, "parse enlist \"a\""), "`a");
    assert_eq!(eval(&mut db, &mut s, "eval parse \"`a\""), Value::Symbol(krustdb_engine::Sym::new("a")));
    assert_eq!(eval(&mut db, &mut s, "eval parse enlist \"a\""), Value::Long(5));
    assert_eq!(db.evaluate(&mut s, "eval `b").unwrap_err().text(), "b");
}

#[test]
fn a_round_tripped_function_keeps_its_parameter_order_and_namespace() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "\\d .ns");
    eval(&mut db, &mut s, "k:100; g:parse \"{[b;a] a-b+k}\"");
    eval(&mut db, &mut s, "\\d .");
    let g = eval(&mut db, &mut s, "-9!-8!.ns.g");
    let Value::Lambda(lambda) = &g else { panic!("{g}") };
    assert_eq!((lambda.syntax.params.clone(), lambda.namespace.as_str()), (vec!["b".to_owned(), "a".to_owned()], ".ns"));
    // It still reads `k` in `.ns`.
    assert_eq!(db.apply(&mut s, &g, vec![Value::Long(1), Value::Long(10)]).unwrap(), Value::Long(-91));
}

#[test]
fn control_forms_blocks_returns_holes_and_compositions() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "{if[x;:`yes];`no} each 10b"), "`yes`no");
    assert_eq!(shown(&mut db, &mut s, "n:0; do[4;n+:2]; n"), "8");
    assert_eq!(shown(&mut db, &mut s, "i:0; while[i<10;i+:3]; i"), "12");
    assert_eq!(shown(&mut db, &mut s, "{$[x;[a:1;a+1];[a:5;a]]} each 10b"), "2 5");
    assert_eq!(shown(&mut db, &mut s, "@[{:x+1; 99};1;`trapped]"), "2");
    for source in ["@[{x+1};`a;(::)]", ".[{x+y};(1;`a);(::)]"] {
        assert_eq!(eval(&mut db, &mut s, source), Value::Vector(Column::Chars(b"type".to_vec().into())));
    }
    assert_eq!(shown(&mut db, &mut s, "(1;;3) 2"), "1 2 3");
    assert_eq!(shown(&mut db, &mut s, "(neg sum ::) 1 2 3"), "-6");
    assert_eq!(shown(&mut db, &mut s, "type (count distinct ::)"), "105h");
    assert_eq!(shown(&mut db, &mut s, "(::) 5"), "5");
    assert_eq!(shown(&mut db, &mut s, "{[]42}[1]"), "42");
    assert_eq!(shown(&mut db, &mut s, "([a:1;b:2])"), "a| 1\nb| 2");
    assert_eq!(shown(&mut db, &mut s, "cols ([]1 2;a:3 4;a:5 6)"), "`x`a`a1");
    assert_eq!(db.evaluate(&mut s, "count:1").unwrap_err().kind(), ErrorKind::Assign);
    assert_eq!(db.evaluate(&mut s, "{sum:1}[]").unwrap_err().kind(), ErrorKind::Assign);
}

#[test]
fn literals_reject_what_q_rejects_and_read_what_it_reads() {
    let (mut db, mut s) = fresh();
    for (source, shown_as) in [("-.5", "-0.5"), ("12:00 12:30:00", "12:00:00 12:30:00"), ("12:34:56.7890", "12:34:56.789"), ("0Nc", "\" \""), ("32767h", "0Wh")] {
        assert_eq!(shown(&mut db, &mut s, source), shown_as, "{source}");
    }
    for (source, text) in [
        ("-32768h", "-32768"), ("9223372036854775808", "9223372036854775808"), ("-9223372036854775808", "-9223372036854775808"),
        ("1E10", "1E10"), ("0Nb", "0Nb"), ("0Ns", "0N"), ("2020.13m", "2020.13"), ("23:59:60", "23:59:60"), ("1e 2", "1e"),
    ] {
        assert_eq!(db.evaluate(&mut s, source).unwrap_err().text(), text, "{source}");
    }
}

#[test]
fn double_colon_amends_the_namespace_binding_inside_callbacks() {
    let mut db=krustdb_engine::Database::new();
    let mut s=krustdb_engine::Session::default();
    let got=db.evaluate(&mut s,"r:();f:{[r]r,::enlist 42;r};v:f[7];(v;first r)").unwrap();
    assert_eq!(got.to_string(),"7 42");
}

#[test]
fn control_predicates_and_empty_loops_preserve_q_types() {
    let (mut db, mut s) = fresh();
    assert_eq!(eval(&mut db, &mut s, "v:2;do[-1;v:0];v"), Value::Long(2));
    assert_eq!(eval(&mut db, &mut s, "$[2h;42;0]"), Value::Long(42));
    assert_eq!(db.evaluate(&mut s, "$[1.2;42;0]").unwrap_err().text(), "type");
    assert_eq!(shown(&mut db, &mut s, "?[10b;2i;3 4]"), "2 4");
}

#[test]
fn parenthesized_iterators_are_arguments_and_bare_iterators_can_be_infix() {
    let (mut db, mut s) = fresh();
    for (q, tag) in [("type (+')",106),("type (+/)",107),("type (+\\)",108),("type (+':)",109),("type (+/:)",110),("type (+\\:)",111)] {
        assert_eq!(eval(&mut db,&mut s,q),Value::Short(tag),"{q}");
    }
    assert_eq!(eval(&mut db,&mut s,"0 +/ 1 2 3"), Value::Long(6));
}

#[test]
fn parenthesized_array_with_trailing_adverb_accepts_count() {
    let mut db = krustdb_engine::Database::new();
    let mut s = krustdb_engine::Session::default();
    assert_eq!(db.evaluate(&mut s,"3 (1 2 0)/0").unwrap(), krustdb_engine::Value::Long(0));
}

#[test]
fn public_trees_round_trip_omitted_slots_and_explicit_nulls() {
    let (mut db, mut s) = fresh();
    for (source, slot) in [("f[;1]", 1), ("(1;;2)", 2)] {
        let Value::List(items) = eval(&mut db,&mut s,&format!("parse \"{source}\"")) else { panic!("parse tree") };
        assert_eq!(items[slot], Value::Hole);
    }
    eval(&mut db,&mut s,"f:{[x;y]type x}");
    assert_eq!(shown(&mut db,&mut s,r#"p:eval parse "f[;1]";p 42"#),"-7h");
    assert_eq!(shown(&mut db,&mut s,r#"eval parse "f[::;1]""#),"101h");
    assert_eq!(shown(&mut db,&mut s,r#"p:eval parse "(1;;2)";p 42"#),"1 42 2");
}

#[test]
fn process_and_library_versions_match_the_pinned_compatibility_target() {
    let (mut db, mut s) = fresh();
    for expression in [".z.K~4.1", ".z.k~2026.10.23", ".Q.k~.z.K", ".Q.K~.z.k", "all `k`K in key `.Q"] {
        assert_eq!(db.evaluate(&mut s, expression).unwrap(), Value::Bool(true), "{expression}");
    }
}

#[test]
fn quoted_source_round_trips_every_character_byte() {
    let (mut db, mut s) = fresh();
    for byte in 0..=255 {
        let v = Value::Char(byte);
        let source = v.to_string();
        assert!(source.is_ascii(), "{byte}: {source}");
        assert_eq!(eval(&mut db, &mut s, &source), v, "{byte}: {source}");
    }
    assert_eq!(Value::Char(255).to_string(), r#""\377""#);
}

#[test]
fn table_literal_evaluates_columns_from_right_to_left_in_declared_schema_order() {
    let (mut db, mut s) = fresh();
    for q in ["cols ([]missingA;missingB)", "([a:missingA;b:missingB])",
              "([a:missingA]b:missingB)"] {
        assert_eq!(db.evaluate(&mut s, q).unwrap_err().text(), "missingB", "{q}");
    }
    assert_eq!(shown(&mut db, &mut s, "v:0;t:([]a:enlist v;b:enlist v:7);t`a"), ",7");
    assert_eq!(shown(&mut db, &mut s, "cols t"), "`a`b");
}

#[test]
fn timestamps_have_distinct_calendar_input_and_binary_value_ranges() {
    let (mut db, mut s) = fresh();
    for date in ["1708.12.31", "2291.01.01"] {
        let q = format!("{date}D00:00:00");
        assert_eq!(db.evaluate(&mut s,&q).unwrap_err().text(), q);
        let cast = format!(r#""P"$"{date}D00:00:00""#);
        assert_eq!(eval(&mut db,&mut s,&cast), Value::Timestamp(i64::MIN));
    }
    for q in ["1709.01.01D00:00:00", "2290.12.31D23:59:59"] {
        assert!(matches!(eval(&mut db,&mut s,q), Value::Timestamp(v) if v != i64::MIN));
    }
    assert_eq!(eval(&mut db,&mut s,"`timestamp$9223372036854775806"), Value::Timestamp(i64::MAX-1));
}

#[test]
fn textual_calendar_fields_support_month_names_short_years_and_checked_limits() {
    let (mut db, mut s) = fresh();
    for date in ["20240229", "240229", "29 Feb 2024", "29feb2024", "29FEB24", "2024- 02- 29"] {
        assert_eq!(eval(&mut db, &mut s, &format!(r#""D"$"{date}""#)), Value::Date(8825));
    }
    for (input, year) in [("491231",2049),("500101",1950)] {
        let value = eval(&mut db, &mut s, &format!(r#""D"$"{input}""#));
        assert!(value.to_string().starts_with(&year.to_string()));
    }
    assert_eq!(eval(&mut db, &mut s, r#""M"$"2402""#), Value::Month(289));
    assert_eq!(eval(&mut db, &mut s, r#""M"$"9223372036854775807.12""#), Value::Month(i32::MIN));
    let date = eval(&mut db, &mut s, r#""D"$"2020.01.02T12:00""#);
    assert_eq!(date, Value::Date(-2147476344));
    assert_eq!(date.to_string(), "0000.00.00");
    assert_eq!(eval(&mut db, &mut s, r#""P"$"2024.01.01D9223372036854775807:00""#), Value::Timestamp(i64::MIN));
}

#[test]
fn indexing_past_a_heterogeneous_cell_preserves_its_nested_shape() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, r#"p:parse "select from t where a=(max;a) fby b""#);
    assert_eq!(eval(&mut db, &mut s, "p[2;0;2;1]"), Value::Symbol("".into()));
    assert_eq!(eval(&mut db, &mut s, "p[2;0;0;2;2]"), Value::Symbol("b".into()));
    for q in ["(enlist (1;\u{60}a))[5]~(0N;\u{60})",
              "(enlist ([]a:1 2;b:\u{60}a\u{60}b))[4]~([]a:\u{60}long$();b:\u{60}symbol$())",
              "(enlist (\u{60}a\u{60}b!(1;\u{60}x)))[-1]~(\u{60}a\u{60}b!(0N;\u{60}))"] {
        assert_eq!(eval(&mut db, &mut s, q),Value::Bool(true),"{q}");
    }
}

#[test]
fn key_reports_the_declared_type_of_a_vector_even_when_empty() {
    let (mut db, mut s) = fresh();
    for ty in ["boolean","guid","byte","short","int","long","real","float","char","symbol",
               "timestamp","month","date","datetime","timespan","minute","second","time"] {
        assert_eq!(eval(&mut db,&mut s,&format!("key `{ty}$()")),Value::Symbol(ty.into()));
    }
    assert_eq!(eval(&mut db,&mut s,"key `s#1 2"),Value::Symbol("long".into()));
    assert_eq!(eval(&mut db,&mut s,"domain:`a`b;key `domain$`b`a"),Value::Symbol("domain".into()));
}

#[test]
fn bare_colon_is_a_verb_in_a_lambda_statement() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [("{:}[]~(:)", "1b"), ("{:;42}[]", "42"), ("{:7;42}[]", "7")] {
        assert_eq!(shown(&mut db, &mut s, source), expected);
    }
}

#[test]
fn relative_namespace_children_and_parent_replacement() {
    let (mut db, mut s) = fresh();
    for (source, expected) in [
        ("tree.b:1;tree.c.d:2;key tree", "``b`c"),
        ("tree.c.d", "2"),
        ("v::count tree", ""),
        ("v", "3"),
        ("tree.e:3;v", "4"),
        ("tree:42;tree", "42"),
    ] {
        assert_eq!(shown(&mut db, &mut s, source), expected, "{source}");
    }
    assert!(db.evaluate(&mut s, "tree.c.d").is_err());
    assert_eq!(db.evaluate(&mut s, "tree.c.d:3").unwrap_err().text(), "tree.c.d");
}

#[test]
fn implicit_lambda_rank_excludes_query_column_names() {
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db, &mut s, "{exec z from x} ([]z:3 4)"), "3 4");
    assert_eq!(shown(&mut db, &mut s, "{exec z from x where y>0} ([]y:0 1;z:3 4)"), ",4");
    assert_eq!(shown(&mut db, &mut s, "{y+sum exec z from x}[([]z:3 4);1]"), "8");
    assert_eq!(db.evaluate(&mut s, "{exec z from x} ([]a:1 2)").unwrap_err().text(), "z");
}

#[test]
fn enum_ordinals_propagate_failures_from_bound_domain_views() {
    let (mut db, mut s) = fresh();
    eval(&mut db, &mut s, "domainview::missing");
    assert_eq!(db.evaluate(&mut s, "`domainview!0").unwrap_err().text(), "missing");
    eval(&mut db, &mut s, "domainview::'\u{60}bad");
    assert_eq!(db.evaluate(&mut s, "`domainview!0").unwrap_err().text(), "bad");
    assert_eq!(shown(&mut db, &mut s, "-3!`undefined!0"), "\"\u{60}undefined!0\"");
}

#[test]
fn prefix_operator_spacing_reports_the_offending_space() {
    for source in ["- 1", "- -1", "+/ 1 2 3"] {
        let err = parse::parse(source).unwrap_err();
        assert_eq!(err.text(), " ", "{source}");
        assert_eq!(err.position(), source.find(' '));
    }
    let (mut db, mut s) = fresh();
    assert_eq!(shown(&mut db,&mut s,"(+/) 1 2 3"), "6");
    assert_eq!(shown(&mut db,&mut s,"10 +/ 1 2 3"), "16");
}

#[test]
fn public_tree_symbols_resolve_bindings_and_explicit_verbs_remain_callable() {
    let (mut db, mut s) = fresh();
    assert_eq!(db.evaluate(&mut s,"eval (`neg;3)").unwrap_err().text(), "neg");
    for expr in ["eval (neg;3)", "eval (`.q.neg;3)", r#"eval parse "neg 3""#] {
        assert_eq!(eval(&mut db, &mut s, expr), Value::Long(-3), "{expr}");
    }
    eval(&mut db,&mut s,"double:{2*x}");
    assert_eq!(eval(&mut db,&mut s,"eval (`double;3)"), Value::Long(6));
}

#[test]
fn parsed_system_commands_keep_their_public_wire_tree_and_run_only_on_eval() {
    let (mut db, mut s) = (Database::new(), Session::default());
    let encoded = db.evaluate(&mut s, r#"-8!parse "\\t 1+1""#).unwrap();
    assert_eq!(encoded.to_string(), "0x0100000029000000000002000000690200000065136802000000660cf65c0a00050000007420312b31");
    db.evaluate(&mut s, r#"tree:parse "\\P 6""#).unwrap();
    assert_ne!(db.evaluate(&mut s, r#"system"P""#).unwrap(), Value::Int(6));
    db.evaluate(&mut s, "eval -9!-8!tree").unwrap();
    assert_eq!(db.evaluate(&mut s, r#"system"P""#).unwrap(), Value::Int(6));
}

#[test]
fn trailing_binary_projections_compose_without_evaluating_the_inner_verb() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (source, explicit) in [
        ("read1 `:missing#", "'[read1;#[`:missing]]"),
        ("\"abc\" like `a*", "'[like[\"abc\"];*[`a]]"),
        ("neg 2*", "'[neg;*[2]]"),
    ] {
        let expected = eval(&mut db, &mut s, explicit);
        assert!(eval(&mut db, &mut s, source).identical(&expected), "{source}");
    }
    assert_eq!(eval(&mut db, &mut s, "(neg 2*) 3"), Value::Long(-6));
    assert_eq!(eval(&mut db, &mut s, "type (2*)"), Value::Short(104));
}

#[test]
fn malformed_exponents_distinguish_the_real_suffix_from_the_null_marker() {
    let (mut db, mut s) = (Database::new(), Session::default());
    assert_eq!(db.evaluate(&mut s, "1e+0Ne").unwrap_err().text(), "1e+0N");
    assert!(matches!(eval(&mut db, &mut s, "1e + 0Ne"), Value::Real(x) if x.is_nan()));
    assert_eq!(db.evaluate(&mut s, "1e 2").unwrap_err().text(), "1e");
}

#[test]
fn trailing_monads_have_no_right_argument_to_project() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for text in ["1+:", "(1-:)"] {
        assert_eq!(db.evaluate(&mut s, text).unwrap_err().text(), "rank");
    }
    assert_eq!(db.evaluate(&mut s, r#"value "1+:""#).unwrap_err().text(), "rank");
    assert_eq!(db.evaluate(&mut s, "(1+) 41").unwrap(), Value::Long(42));
    assert_eq!(db.evaluate(&mut s, "(-:) 3").unwrap(), Value::Long(-3));
}

#[test]
fn operator_assignment_initializes_undefined_names_and_preserves_lookup_errors() {
    let (mut db, mut s) = (Database::new(), Session::default());
    for (source, expected) in [
        ("do[3;g+:1];g", "3"),
        ("product*:2 3;product", "2 3"),
        ("items,:7;items,:9;items", "7 9"),
        (".scoped.total+:42;.scoped.total", "42"),
        ("{counter+::6}[];counter", "6"),
    ] {
        let got = db.evaluate(&mut s, source).unwrap();
        assert_eq!(got, db.evaluate(&mut s, expected).unwrap(), "{source}");
    }
    db.evaluate(&mut s, "v::missing").unwrap();
    assert_eq!(db.evaluate(&mut s, "v+:1").unwrap_err().text(), "missing");
    assert!(db.evaluate(&mut s, "absent[0]+:1").is_err());
    assert!(db.evaluate(&mut s, "bad+:`a").is_err());
    assert!(db.evaluate(&mut s, "bad").is_err());
}
