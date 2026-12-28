use super::{
    Unit, UnitKind, UseTarget, disputed_commit, span_end, statement_count, statement_ranges,
    statements, units,
};
use crate::surreal::lex::{SCANS, Tok, lex_by};

fn texts(src: &str) -> Vec<&str> {
    statement_ranges(src).into_iter().map(|r| &src[r]).collect()
}

fn only(src: &str) -> Unit {
    let mut all = units(src);
    assert_eq!(all.len(), 1, "{src}");
    all.remove(0)
}

fn used(namespace: Option<&str>, database: Option<&str>) -> UnitKind {
    UnitKind::Use(UseTarget {
        namespace: namespace.map(str::to_owned),
        database: database.map(str::to_owned),
    })
}

// F6 "Separators": `n` is the server's `statements` count.
#[test]
fn the_statement_count_matches_the_servers_begin_frame() {
    for (src, n) in [
        ("RETURN 1", 1),
        ("RETURN 1;", 1),
        ("RETURN 1; RETURN 2;", 2),
        ("RETURN 1;; RETURN 2", 2),
        ("; RETURN 1", 1),
        (";;", 0),
        (";", 0),
        ("", 0),
        ("   \n ", 0),
        ("/* a;b */", 0),
        ("-- a;b", 0),
        ("BEGIN; RETURN 1; COMMIT", 3),
        ("RETURN 'a;b'", 1),
        ("RETURN 'a\nb;c'", 1),
        ("SELECT `a;b` FROM seed", 1),
        ("RETURN `a;b`:1", 1),
        ("SELECT ⟨a;b⟩ FROM seed", 1),
        ("RETURN seed:⟨a;b⟩", 1),
        ("RETURN 1 -- x;y\n; RETURN 2", 2),
        ("RETURN 1 /* x;y */; RETURN 2", 2),
        ("{ RETURN 1; RETURN 2 }", 1),
        ("{ { RETURN 1; }; RETURN 2; }", 1),
        ("IF true { RETURN 1; RETURN 2 } ELSE { RETURN 3; }", 1),
        ("RETURN function() { let a = 'x;y'; return a; }", 1),
        ("RETURN s'a;b'", 1),
        ("RETURN 'a;b' = /a;b/", 1),
        ("string::matches('a;b', /a;b/)", 1),
        ("RETURN { a: 'x;y' }", 1),
        ("{a:1, b:'x;y'}; RETURN 2", 2),
        ("RETURN 'x' = /it's/; RETURN 2", 2),
        ("RETURN 'x' = /a\\/;b/; RETURN 2", 2),
        ("RETURN 4 / 2; RETURN 3 / 1", 2),
        ("RETURN 1 -- it's\n; RETURN 2", 2),
        ("RETURN 1 /* it's */; RETURN 2", 2),
        ("\"it's;\"; 'a\"b;'", 2),
    ] {
        assert_eq!(statement_count(src), n, "{src}");
    }
}

// A missing `;` is the server's parse error, for the whole call: one statement here.
#[test]
fn a_statement_without_a_separator_stays_one_unit() {
    for src in [
        "RETURN 1 RETURN 2",
        "RETURN 1\nRETURN 2",
        "{ RETURN 1 } RETURN 2",
        "IF true { RETURN 1; } RETURN 2",
        "FOR $i IN [1] { } RETURN 2",
        "DEFINE FUNCTION fn::x3() { RETURN 1; } RETURN 2",
    ] {
        assert_eq!(texts(src), [src], "{src}");
    }
}

#[test]
fn a_unit_starts_at_its_first_token_and_keeps_its_semicolon() {
    assert_eq!(
        texts("-- head\nSELECT 1 FROM t; /* mid */ RETURN 2 -- tail\n"),
        ["SELECT 1 FROM t;", "RETURN 2"]
    );
    assert!(texts("-- only a comment\n").is_empty());
}

#[test]
fn a_transaction_is_one_unit_through_its_commit_or_cancel() {
    assert_eq!(
        texts("RETURN 1; BEGIN; CREATE a:1; COMMIT; RETURN 2"),
        ["RETURN 1;", "BEGIN; CREATE a:1; COMMIT;", "RETURN 2"]
    );
    assert_eq!(
        texts("BEGIN TRANSACTION; CREATE a:1; CANCEL TRANSACTION; RETURN 2"),
        [
            "BEGIN TRANSACTION; CREATE a:1; CANCEL TRANSACTION;",
            "RETURN 2"
        ]
    );
    assert_eq!(
        texts("begin; create a:1; commit;"),
        ["begin; create a:1; commit;"]
    );
    assert_eq!(only("BEGIN; CREATE a:1; COMMIT").statements, 3);
    // Nested text does not close the span; a lone COMMIT is its own statement.
    assert_eq!(
        texts("BEGIN; { COMMIT; }; RETURN 1; COMMIT; RETURN 2"),
        ["BEGIN; { COMMIT; }; RETURN 1; COMMIT;", "RETURN 2"]
    );
    assert_eq!(texts("COMMIT; RETURN 2"), ["COMMIT;", "RETURN 2"]);
}

#[test]
fn an_unterminated_begin_runs_to_the_end_of_the_text() {
    let src = "RETURN 1; BEGIN; CREATE a:1; RETURN 2";
    assert_eq!(texts(src), ["RETURN 1;", "BEGIN; CREATE a:1; RETURN 2"]);
    assert_eq!(units(src)[1].statements, 3);
}

#[test]
fn a_let_runs_to_the_end_of_the_text() {
    let src = "RETURN 0; LET $a = 1; RETURN $a; DELETE t WHERE a = $a;";
    assert_eq!(
        texts(src),
        ["RETURN 0;", "LET $a = 1; RETURN $a; DELETE t WHERE a = $a;"]
    );
    assert_eq!(units(src)[1].statements, 3);
    assert_eq!(texts("let $a = 1; RETURN $a"), ["let $a = 1; RETURN $a"]);
}

#[test]
fn a_let_inside_a_transaction_starts_the_unit_at_that_begin() {
    let src = "RETURN 0; BEGIN; LET $a = 1; CREATE t SET a = $a; COMMIT; RETURN $a";
    assert_eq!(
        texts(src),
        [
            "RETURN 0;",
            "BEGIN; LET $a = 1; CREATE t SET a = $a; COMMIT; RETURN $a"
        ]
    );
    // A LET after the COMMIT is outside the span and starts its own unit.
    assert_eq!(
        texts("BEGIN; RETURN 1; COMMIT; LET $a = 1; RETURN $a"),
        ["BEGIN; RETURN 1; COMMIT;", "LET $a = 1; RETURN $a"]
    );
}

// The whole statement must be the USE grammar, or `USE DB d-2` would target `d`.
#[test]
fn a_literal_use_is_a_unit_of_its_own_with_no_text_to_send() {
    for (src, want) in [
        ("USE NS a DB b", used(Some("a"), Some("b"))),
        ("USE NS a DB b;", used(Some("a"), Some("b"))),
        ("use ns a db b", used(Some("a"), Some("b"))),
        ("USE NS a", used(Some("a"), None)),
        ("USE DB b", used(None, Some("b"))),
        ("USE NAMESPACE a DATABASE b", used(Some("a"), Some("b"))),
        ("USE DATABASE b", used(None, Some("b"))),
        ("USE NS `a b` DB ⟨c;d⟩", used(Some("a b"), Some("c;d"))),
        ("USE NS 'a' DB \"b\"", used(Some("a"), Some("b"))),
        (r"USE DB 'it\'s'", used(None, Some("it's"))),
        ("USE /* c */ DB -- d\n b", used(None, Some("b"))),
    ] {
        let u = only(src);
        assert_eq!((u.kind, u.refused_use), (want, false), "{src}");
    }
    assert_eq!(
        texts("USE NS a; USE DB b; RETURN 1"),
        ["USE NS a;", "USE DB b;", "RETURN 1"]
    );
}

#[test]
fn a_use_not_wholly_consumed_is_a_refused_text_unit() {
    for src in [
        "USE DB d-2",
        "USE DB (d2)",
        "USE DB d.e",
        "USE DB $d",
        "USE DB 1",
        "USE DB r'a'",
        "USE DB d e",
        "USE NS a NS b",
        "USE DB b NS a",
        "USE",
        "USE NS",
        "USE x",
        "USE DB é",
    ] {
        let u = only(src);
        assert_eq!((u.kind, u.refused_use), (UnitKind::Text, true), "{src}");
    }
}

#[test]
fn a_use_outside_its_own_unit_is_refused() {
    for src in [
        "BEGIN; USE DB d2; CREATE a1:1; COMMIT;",
        "LET $a = 1; USE DB d2; RETURN $a",
        "{ USE DB d2; RETURN 1 }",
        "IF true { USE NS a DB b }",
        "RETURN (USE DB d2)",
        "BEGIN; USE NS a",
    ] {
        let u = only(src);
        assert!(u.refused_use, "{src}");
        assert_eq!(u.kind, UnitKind::Text, "{src}");
    }
}

#[test]
fn a_name_that_only_looks_like_use_is_not_refused() {
    for src in [
        "SELECT use FROM t",
        "RETURN use",
        "SELECT `use` FROM t",
        "RETURN $use",
        "RETURN a.use",
        "{ a: 'USE DB d' }",
        "RETURN 'USE DB d'",
    ] {
        assert!(!only(src).refused_use, "{src}");
    }
}

#[test]
fn an_unterminated_token_makes_the_rest_one_unit() {
    let src = "RETURN 1; RETURN 'open; RETURN 3";
    assert_eq!(texts(src), ["RETURN 1;", "RETURN 'open; RETURN 3"]);
    let all = units(src);
    assert_eq!((all[0].lex_error, all[1].lex_error), (false, true));
    assert_eq!(statement_count(src), 2);
    for src in ["'open", "/* open", "`open", "⟨open", "RETURN (/open"] {
        let u = only(src);
        assert_eq!((u.range, u.lex_error), (0..src.len(), true), "{src}");
    }
    // Inside a span the error still ends the text, and a USE cannot be literal.
    assert_eq!(only("BEGIN; RETURN 'open").range.end, 19);
    assert_eq!(only("USE DB 'open").kind, UnitKind::Text);
    assert!(only("USE DB 'open").refused_use);
}

// Spec Verification: random text never panics and ranges stay on char boundaries.
#[test]
fn random_text_never_panics_and_ranges_stay_ordered_on_char_boundaries() {
    const PIECES: [&str; 36] = [
        "'", "\"", "`", "⟨", "⟩", "/", "/*", "*/", "--", "#", "\n", ";", "{", "}", "(", ")", "[",
        "]", "::", "..", ".", "$a", "\\", " ", "1", "x", "é", "r'", "BEGIN", "COMMIT", "CANCEL",
        "LET", "USE", "DB", "function", "RETURN",
    ];
    // A small multiplicative generator keeps the cases the same on every run.
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((state >> 33) as usize) % bound
    };
    for _ in 0..5000 {
        let src: String = (0..next(40)).map(|_| PIECES[next(PIECES.len())]).collect();
        let mut end = 0;
        for r in statement_ranges(&src) {
            assert!(r.start >= end && r.end >= r.start, "{src:?}");
            assert!(
                src.is_char_boundary(r.start) && src.is_char_boundary(r.end),
                "{src:?}"
            );
            end = r.end;
        }
        assert!(
            statement_count(&src) >= statement_ranges(&src).len(),
            "{src:?}"
        );
    }
}

// The server's own escapes are not all decoded here, so a name holding one could target the
// wrong database. F6 "Escapes" lists what the quoted forms accept.
#[test]
fn a_name_with_an_escape_beyond_its_own_mark_is_a_refused_text_unit() {
    for src in [
        r"USE DB 'a\nb'",
        r"USE DB 'a\u{e9}'",
        r"USE DB `a\nb`",
        r"USE DB `a\qb`",
        r#"USE DB 'a\"b'"#,
        r"USE DB ⟨a\nb⟩",
        r"USE DB ⟨a\\b⟩",
        r"USE DB ⟨a\u{e9}⟩",
        r"USE DB ⟨a\⟩",
    ] {
        let u = only(src);
        assert_eq!((u.kind, u.refused_use), (UnitKind::Text, true), "{src}");
    }
    let u = only(r"USE NS `a\`b` DB 'c\\d'");
    assert_eq!(u.kind, used(Some("a`b"), Some(r"c\d")));
}

// F6 "Names that collide with verbs": `{use: 1}` parses, and `use:1` is no USE statement.
#[test]
fn use_as_an_object_key_or_record_table_is_not_refused() {
    for src in [
        "{ use: 1 }",
        "RETURN { use: 1 }",
        "{ a: 1, use: 2 }",
        "CREATE use:1",
    ] {
        assert!(!only(src).refused_use, "{src}");
    }
}

// Both cases hold a `/` that the two lexer readings disagree on, so each reading cuts elsewhere.
#[test]
fn a_cut_the_two_readings_disagree_on_runs_its_unit_to_the_end() {
    for (src, n) in [
        (
            "SELECT * FROM vt ORDER value / 2; CREATE o1:1; RETURN 4 / 2",
            3,
        ),
        (
            "SELECT VALUE /it's/ FROM vt; DELETE x; SELECT VALUE /it's/ FROM vt",
            3,
        ),
    ] {
        assert_eq!(texts(src), [src], "{src}");
        assert_eq!(statement_count(src), n, "{src}");
    }
}

#[test]
fn units_before_the_disagreement_stay_cut() {
    let tail = "SELECT * FROM vt ORDER value / 2; CREATE o1:1; RETURN 4 / 2";
    let src = format!("RETURN 1; RETURN 2; {tail}");
    assert_eq!(texts(&src), ["RETURN 1;", "RETURN 2;", tail]);
    assert_eq!(units(&src)[2].statements, 3);
}

#[test]
fn a_disagreement_inside_a_transaction_takes_the_span_to_the_end() {
    let src = "BEGIN; SELECT a / 2 FROM t; COMMIT; RETURN 3 / 1";
    assert_eq!(texts(src), [src]);
}

#[test]
fn a_second_reading_with_the_same_cuts_splits_as_usual() {
    let src = "SELECT a / 2 / 3 FROM t; RETURN 1";
    assert_eq!(texts(src), ["SELECT a / 2 / 3 FROM t;", "RETURN 1"]);
}

// The primary reading swallows the `USE` in a regex, or stops at one left open; the second
// reading shows it.
#[test]
fn a_use_only_the_second_reading_shows_is_refused() {
    for src in [
        "SELECT VALUE / 2; USE DB zz; SELECT VALUE / 2",
        "SELECT VALUE / 2; USE DB zz",
    ] {
        let u = only(src);
        assert!(u.refused_use, "{src}");
        assert_eq!(u.kind, UnitKind::Text, "{src}");
    }
}

#[test]
fn the_statement_count_is_the_higher_of_the_two_readings() {
    for (src, n) in [
        ("SELECT VALUE / 2; DELETE x; SELECT VALUE / 2", 3),
        (
            "SELECT * FROM vt ORDER value / 2; CREATE o1:1; RETURN 4 / 2",
            3,
        ),
    ] {
        assert_eq!(statement_count(src), n, "{src}");
    }
}

// A literal USE ahead of the doubt keeps its RPC; one behind it is text the server would run.
#[test]
fn a_use_after_the_disagreement_is_refused() {
    let src = "USE DB a; SELECT VALUE /;/ FROM t; USE DB b";
    let all = units(src);
    assert_eq!(all.len(), 2);
    assert_eq!(
        (all[0].kind.clone(), all[0].refused_use),
        (used(None, Some("a")), false)
    );
    assert_eq!(
        (all[1].kind.clone(), all[1].refused_use),
        (UnitKind::Text, true)
    );
    assert_eq!(all[1].range.end, src.len());
}

// The fragment after a closed statement belongs to any span still open.
#[test]
fn a_lex_error_after_a_closed_statement_stays_in_its_span() {
    assert_eq!(only("BEGIN; 'open").range, 0..12);
    assert_eq!(only("LET $a = 1; 'open").statements, 2);
    assert_eq!(texts("BEGIN; COMMIT; 'open"), ["BEGIN; COMMIT;", "'open"]);
    assert!(only("BEGIN; 'open").lex_error);
}

#[test]
fn a_unit_knows_whether_it_opens_a_transaction() {
    let flags = |src: &str| -> Vec<bool> { units(src).iter().map(|u| u.transaction).collect() };
    assert_eq!(flags("BEGIN; CREATE a:1; COMMIT; RETURN 1"), [true, false]);
    assert_eq!(flags("begin transaction; RETURN 1;"), [true]);
    assert_eq!(flags("LET $a = 1; BEGIN; COMMIT"), [false]);
}

// A version that ends the comment at the line feed only must never be sent `foo` as code.
#[test]
fn a_disputed_unit_starts_at_its_comment() {
    for (src, want) in [
        ("-- old\rfoo; DELETE t;", &["-- old\rfoo; DELETE t;"][..]),
        (
            "SELECT 1; -- old\rfoo\nDELETE t; SELECT 2",
            &["SELECT 1;", "-- old\rfoo\nDELETE t;", "SELECT 2"],
        ),
        (
            "/* a */ # b\n// c\u{85}x\nSELECT 1",
            &["// c\u{85}x\nSELECT 1"],
        ),
        (
            "-- a\rx\nSELECT 1; -- b\ry\nSELECT 2;",
            &["-- a\rx\nSELECT 1;", "-- b\ry\nSELECT 2;"],
        ),
    ] {
        assert_eq!(texts(src), want, "{src:?}");
    }
}

// Past the last token of one reading another may still close what it opened.
#[test]
fn a_last_unit_with_a_disputed_comment_runs_to_the_end_of_the_text() {
    for src in [
        "-- a\r/*\nDELETE t; -- */",
        "-- a\r/*\nDELETE t -- */",
        "-- a\r/*\nDELETE t; -- */\n",
        "SELECT 1 -- a\r/*\n -- */",
        "-- a\r'\nDELETE t; -- '",
    ] {
        assert_eq!(texts(src), [src], "{src:?}");
        assert_eq!(statement_count(src), 1, "{src:?}");
    }
}

#[test]
fn cuts_that_differ_behind_a_disputed_comment_send_the_rest_as_one() {
    let src = "SELECT 1; SELECT 2 -- c\r; DELETE t\n; SELECT 3 -- tail";
    let tail = &src["SELECT 1; ".len()..];
    assert_eq!(texts(src), ["SELECT 1;", tail]);
    assert_eq!(units(src)[1].statements, 3);
    assert_eq!(statement_count(src), 4);
    // A piece that cannot be read counts as well.
    assert_eq!(statement_count("SELECT 1 -- c\r;\n'open"), 2);
}

// Only one version sees the BEGIN; cut at each `;`, its writes would commit one by one.
#[test]
fn a_transaction_or_let_only_one_reading_opens_holds_the_rest() {
    for src in [
        "-- a\rfoo\nBEGIN; CREATE a:1; CREATE a:2; COMMIT;",
        "-- a\rBEGIN;\nCREATE a:1; COMMIT;",
        "-- a\rfoo\nLET $a = 1; CREATE a SET n = $a;",
        "BEGIN; CREATE a:1; -- a\rfoo\nCOMMIT; CREATE a:2;",
    ] {
        assert_eq!(texts(src), [src], "{src:?}");
        assert!(!units(src)[0].transaction || src.starts_with("BEGIN"));
    }
}

#[test]
fn a_use_that_one_reading_takes_for_a_comment_is_refused() {
    for src in [
        "-- a\rUSE DB d;",
        "-- a\rfoo\nUSE DB d;",
        "USE DB d -- a\rx",
        "USE DB d -- a\r USE DB e\n;",
        "-- a\r/*\nUSE DB d; -- */",
    ] {
        let u = only(src);
        assert_eq!((u.kind, u.refused_use), (UnitKind::Text, true), "{src:?}");
    }
    // Both versions read the same USE behind these comments.
    let u = only("-- a\r-- b\nUSE DB d;");
    assert_eq!((u.kind, u.refused_use), (used(None, Some("d")), false));
}

#[test]
fn an_undisputed_comment_leaves_the_units_as_they_were() {
    for (src, want) in [
        ("-- a\r\nSELECT 1; -- b\r\n", &["SELECT 1;"][..]),
        ("-- a\r \u{85}\nSELECT 1 -- b\r", &["SELECT 1"]),
        ("-- a\r-- b\n", &[]),
        (
            "SELECT '-- a\rfoo'; SELECT 2 -- b",
            &["SELECT '-- a\rfoo';", "SELECT 2"],
        ),
    ] {
        assert_eq!(texts(src), want, "{src:?}");
    }
}

// The comment after the script hides the rest from one kind of version, so nothing is cut there.
#[test]
fn a_script_with_a_comment_of_its_own_hides_no_disputed_one() {
    for src in [
        "RETURN function() { return 1 // x\r} -- c\r/*\n-- } /* */ ; CREATE t:9",
        "UPDATE t SET a = function() { return 1 // x\r} -- c\r WHERE id=t:1\n-- } WHERE id=t:1",
        "UPDATE t SET a = function() { return 1 // \u{85}} WHERE id=t:1\n} -- c\r; SELECT * FROM t\n \
         WHERE id=t:1",
        "RETURN function() { return /\"/ }; DELETE t -- \" }",
    ] {
        assert_eq!(texts(src), [src], "{src:?}");
    }
}

#[test]
fn a_commit_is_found_wherever_a_disputed_text_heads_a_statement_with_it() {
    for (src, want) in [
        ("SELECT 1 -- c\r; COMMIT", true),
        ("SELECT 1 -- c\r/*\n; COMMIT; -- */", true),
        ("SELECT 1 -- c\r, commit", false),
        ("SELECT 1; COMMIT", false),
    ] {
        assert_eq!(disputed_commit(src), want, "{src:?}");
    }
}

#[test]
fn a_use_past_an_undecided_slash_is_refused() {
    for (src, refused) in [
        (
            "RETURN function() { if (1) {} /\"/.test(1) }; USE DB other",
            true,
        ),
        (
            "RETURN function() { {} /a/ }; use/**/db other; RETURN 1",
            true,
        ),
        ("RETURN function() { return { a: 1 } / 2 }; RETURN 1", false),
    ] {
        let unit = only(src);
        assert_eq!(unit.range, 0..src.len(), "{src:?}");
        assert_eq!(unit.refused_use, refused, "{src:?}");
    }
    // What stands ahead of the script keeps its own cut and target.
    let all = units("USE DB d; RETURN function() { {} / 2 }");
    assert!(matches!(all[0].kind, UnitKind::Use(_)));
    assert!(all.iter().all(|unit| !unit.refused_use));
}

// Asked again at each result of a long unit, so a text without the word is not read at all.
#[test]
fn a_text_without_the_word_commits_nowhere_and_costs_no_scan() {
    let before = SCANS.get();
    assert!(!disputed_commit("RETURN 1 -- c\r;\nRETURN 2"));
    assert_eq!(SCANS.get(), before);
}

// Whichever way a version ends its comments, its reading of the units one by one must be its
// reading of the whole text: nothing it takes for a comment is sent as code, nothing it runs is
// left out, no unit breaks off inside a token, and no transaction or LET is split.
#[test]
fn every_version_reads_the_units_as_it_reads_the_whole_text() {
    const PIECES: [&str; 41] = [
        "-- c\r",
        "// c\u{85}",
        "# c\u{2028}",
        "-- c\n",
        "-- c\r\n",
        "--",
        "/*",
        "*/",
        "/* c */",
        "\r",
        "\n",
        "\n",
        ";",
        "; ",
        ";\n",
        "'",
        "`",
        "{",
        "}",
        " foo ",
        " bar ",
        "DELETE t",
        "CREATE a",
        "SELECT 1",
        "BEGIN",
        "COMMIT",
        "CANCEL",
        "LET $a = 1",
        "USE DB d",
        "$b",
        "(",
        ")",
        ",",
        "function() {",
        "function() { // c\r }",
        "// }\u{85}",
        "function() { return /'/ }",
        " 1 ",
        "RETURN 2",
        " // ",
        "#",
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((state >> 33) as usize) % bound
    };
    let mut disputed = 0;
    for _ in 0..60_000 {
        let src: String = (0..1 + next(12))
            .map(|_| PIECES[next(PIECES.len())])
            .collect();
        let all = units(&src);
        disputed += usize::from(crate::surreal::lex::dispute(&src).is_some());
        for certain in [false, true] {
            let (whole, error) = lex_by(&src, certain);
            let before = error.as_ref().map_or(src.len(), |e| e.at);
            let mut pieces: Vec<Tok> = Vec::new();
            for unit in &all {
                let (toks, broken) = lex_by(&src[unit.range.clone()], certain);
                if error.is_none() {
                    assert_eq!(broken, None, "{src:?} {certain} {:?}", unit.range);
                }
                pieces.extend(toks.into_iter().map(|mut tok| {
                    tok.range.start += unit.range.start;
                    tok.range.end += unit.range.start;
                    tok
                }));
            }
            pieces.retain(|tok| tok.range.start < before);
            let held = |tok: &&Tok| all.iter().any(|u| u.range.contains(&tok.range.start));
            let sent: Vec<Tok> = whole.iter().filter(held).cloned().collect();
            assert_eq!(pieces, sent, "{src:?} {certain}");
            let left_out = whole.iter().filter(|tok| !held(tok));
            assert!(left_out.clone().all(|tok| tok.is_punct(';')), "{src:?}");
            let own = statements(&src, &whole, None);
            let mut first = 0;
            while first < own.len() {
                let last = span_end(&own, &whole, first);
                let unit = all
                    .iter()
                    .find(|u| u.range.contains(&own[first].range.start));
                let end = own[last].range.end;
                assert!(
                    unit.is_some_and(|u| end <= u.range.end),
                    "{src:?} {certain}"
                );
                first = last + 1;
            }
        }
        // Run alone, as the statement at the caret is, a unit is cut no further. A `/` that only
        // text past the unit could close is no doubt there, so it may be.
        let slashes = src.replace("/* c */", "").replace("// c", "");
        for unit in all.iter().filter(|_| !slashes.contains('/')) {
            let text = &src[unit.range.clone()];
            assert_eq!(texts(text), [text], "{src:?}");
        }
    }
    assert!(disputed > 10_000, "{disputed}");
}
