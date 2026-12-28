use super::surreal_classification;
use crate::session::Unguarded::{self, DeleteWithoutWhere, Drop, UpdateWithoutWhere};
use crate::session::Writes;
use crate::surreal::units::units;

fn writes(src: &str) -> Writes {
    surreal_classification(src).writes
}

fn unguarded(src: &str) -> Vec<Unguarded> {
    surreal_classification(src).unguarded
}

#[test]
fn reads_and_session_statements_do_not_write() {
    for src in [
        "SELECT * FROM t",
        "SELECT a, b FROM t WHERE a = 1 ORDER BY b LIMIT 3",
        "RETURN 1",
        "INFO FOR DB",
        "INFO FOR TABLE t STRUCTURE",
        "SHOW CHANGES FOR TABLE t SINCE 1 LIMIT 1",
        "SLEEP 1s",
        "THROW 'x'",
        "LET $a = 1; RETURN $a",
        "USE NS a DB b",
        "RETURN string::len('a')",
        "RETURN STRING::LEN('a')",
        "RETURN string::is::email('a@b.c')",
        "RETURN type::table('t')",
        "RETURN array::len([1])",
        "RETURN math::mean([1, 2])",
        "RETURN time::now()",
        "RETURN crypto::argon2::generate('p')",
        "RETURN vector::add([1], [2])",
        "RETURN count([1])",
        "RETURN sleep(1s)",
    ] {
        assert_eq!(writes(src), Writes::No, "{src}");
    }
}

// F6 "Names that collide with verbs".
#[test]
fn a_verb_used_as_a_name_is_not_a_write() {
    for src in [
        "SELECT a.update FROM seed",
        "RETURN $d.delete",
        "RETURN $create",
        "RETURN seed:1.delete",
        "SELECT `update`, `create` FROM seed",
        "SELECT * FROM `update`",
        "SELECT a FROM t ORDER BY `update`",
        "RETURN { delete: 1 }",
        "RETURN { a: 1, create: 2 }",
        "SELECT x AS delete FROM t",
        "SELECT x AS update, y AS remove FROM t",
        "SELECT a FROM t ORDER BY delete",
        "SELECT a FROM t GROUP BY update",
        "RETURN array::remove([1], 0)",
        "RETURN array::insert([1], 2)",
        "RETURN array::update([1])",
        "RETURN string::replace('a', 'b', 'c')",
        // These words are names everywhere but a statement's start.
        "SELECT kill FROM t",
        "SELECT live, access FROM t",
        "RETURN live",
        "RETURN kill",
        "SELECT * FROM access",
        "SELECT a FROM t WHERE live = 1",
        "RETURN { kill: 1 }",
    ] {
        assert_eq!(writes(src), Writes::No, "{src}");
    }
}

// The verbs in F6's first row, each at a statement's start.
#[test]
fn every_write_verb_is_a_write_in_any_case() {
    for src in [
        "CREATE t SET a = 1",
        "create t set a = 1",
        "UPDATE t SET a = 1 WHERE a = 2",
        "UPSERT t:1 SET a = 1",
        "DELETE t WHERE a = 1",
        "INSERT INTO t { a: 1 }",
        "RELATE a:1->r->b:2",
        "DEFINE TABLE t",
        "REMOVE FIELD a ON t",
        "ALTER TABLE t COMMENT 'x'",
        "ALTER SYSTEM QUERY_TIMEOUT 77s",
        "REBUILD INDEX ix ON t",
        "LIVE SELECT * FROM t",
        "KILL 'id'",
        "ACCESS ka ON DATABASE GRANT FOR USER dv",
        "ACCESS ka ON DATABASE REVOKE ALL",
        "{ LIVE SELECT * FROM t }",
        "RETURN 1; KILL 'id'",
    ] {
        assert_eq!(writes(src), Writes::Yes, "{src}");
    }
}

// F6 "Writes with no parentheses": each of these wrote on the server.
#[test]
fn a_write_in_an_expression_position_is_a_write() {
    for src in [
        "SELECT delete vt FROM seed",
        "SELECT update vt set x=9 FROM seed",
        "RETURN delete vt",
        "RETURN create newx:1",
        "LET $a = delete vt",
        "[delete vt]",
        "RETURN {a: create newx:1}",
        "RETURN !delete vt",
        "SELECT * FROM create newx:1",
        "SELECT * FROM delete vt RETURN BEFORE",
        "IF delete vt { 1 }",
        "FOR $i IN delete vt RETURN BEFORE { }",
        "RETURN array::len(update vt set x=9)",
        "RETURN define table zt",
        "RETURN remove table vt",
        "SELECT * FROM vt WHERE (delete vt:1 RETURN BEFORE)",
        "SELECT * FROM vt LIMIT (CREATE newx:1).len()",
        "RETURN 1..delete vt",
        "RETURN (UPDATE g SET x=9)",
        "LET $a = (DELETE g)",
        "IF true { DELETE g }",
    ] {
        assert_eq!(writes(src), Writes::Yes, "{src}");
    }
}

// F1's escapes the text can show, with the quoted and spaced spellings.
#[test]
fn the_visible_escapes_are_writes() {
    for src in [
        "RETURN http::post('http://h')",
        "RETURN http::get('http://h')",
        "RETURN HTTP::GET('http://h')",
        "RETURN `http`::post('http://h')",
        "RETURN ⟨http⟩::get('http://h')",
        "RETURN http :: post('http://h')",
        "RETURN `http` :: post('http://h')",
        "RETURN file::put('bk:/a', 'x')",
        "RETURN sequence::nextval('sq')",
        "RETURN `sequence`::nextval('sq')",
        "RETURN ⟨sequence⟩::nextval('sq')",
        "RETURN sequence :: nextval('sq')",
        "RETURN SEQUENCE::NEXTVAL('sq')",
        "RETURN f'bk:/a'.put('x')",
        "RETURN f\"bk:/a\".put('x')",
        "RETURN f'bk:/a'.delete()",
        "RETURN f'bk:/a'.copy('b')",
        "RETURN f'bk:/a'.rename('b')",
        "RETURN f'bk:/a'.put_if_not_exists('x')",
        "RETURN f'bk:/a'.copy_if_not_exists('b')",
        "RETURN f'bk:/a'.rename_if_not_exists('b')",
        "RETURN $f.put ('x')",
    ] {
        assert_eq!(writes(src), Writes::Yes, "{src}");
    }
    // A file read and a field that shares a method's name stay reads.
    for src in [
        "RETURN f'bk:/a'.get()",
        "RETURN $a.put",
        "RETURN $a.delete",
        "RETURN a.putty()",
    ] {
        assert_eq!(writes(src), Writes::No, "{src}");
    }
}

#[test]
fn what_the_text_cannot_judge_is_unknown() {
    for src in [
        "RETURN fn::w()",
        "RETURN fn :: w()",
        "RETURN `fn`::w()",
        "RETURN fn::create()",
        "RETURN mod::x::y()",
        "RETURN ml::m<1.0.0>([1])",
        "RETURN api::invoke('/wr')",
        "RETURN `api`::invoke('/wr')",
        "RETURN api :: invoke('/wr')",
        "RETURN eval::surql('DELETE t')",
        "RETURN sequence::other('sq')",
        "RETURN brand_new::thing()",
        "RETURN function() { return 1; }",
        "SELECT * FROM t WHERE x = function() { return 1; }",
        "RETURN 'open",
        "/* open",
        "RETURN `open",
    ] {
        assert_eq!(writes(src), Writes::Unknown, "{src}");
    }
    // A visible write outranks an unknown call.
    assert_eq!(writes("CREATE t SET a = fn::x()"), Writes::Yes);
    assert_eq!(writes("DEFINE FUNCTION fn::x() { RETURN 1; }"), Writes::Yes);
}

// F7, row by row: what stays unguarded and what does not.
#[test]
fn an_update_or_delete_of_a_whole_table_is_unguarded() {
    for src in [
        "UPDATE g SET x=9",
        "UPDATE g",
        "UPDATE g CONTENT { x: 9 }",
        "UPDATE g MERGE { x: 9 }",
        "UPDATE g REPLACE { x: 9 }",
        "UPDATE g PATCH []",
        "UPDATE ONLY g SET x=9",
        "UPDATE $x SET x=9",
        "UPDATE type::table('g') SET x=9",
        "UPDATE (SELECT * FROM g WHERE x=1) SET x=9",
        "UPDATE g, h SET x=9",
        "UPDATE g:1, h SET x=9",
        "UPDATE [g:1, h] SET x=9",
        "update g set x=9",
        "UPDATE g SET x = (SELECT VALUE a FROM h WHERE b = 1)",
        "RETURN (UPDATE g SET x=9)",
        "RETURN update g set x=9",
    ] {
        assert_eq!(unguarded(src), [UpdateWithoutWhere], "{src}");
    }
    for src in [
        "DELETE g",
        "DELETE FROM g",
        "DELETE ONLY g",
        "DELETE $x",
        "DELETE type::table('g')",
        "DELETE (SELECT * FROM g WHERE x=1)",
        "DELETE edge",
        "DELETE g EXPLAIN FULL",
        "EXPLAIN DELETE g",
        "LET $a = (DELETE g)",
        "IF true { DELETE g }",
        "RETURN delete g",
    ] {
        assert_eq!(unguarded(src), [DeleteWithoutWhere], "{src}");
    }
}

#[test]
fn a_where_or_a_named_record_guards_a_write() {
    for src in [
        "UPDATE g SET x=9 WHERE true",
        "UPDATE g SET x=9 WHERE x>1",
        "update g set x=9 where x>1",
        "UPDATE g:1 SET x=9",
        "UPDATE ONLY g:1 SET x=9",
        "UPDATE type::record('g', 1) SET x=9",
        "UPDATE g:1..3 SET x=9",
        "UPDATE g:1..=2 SET x=9",
        "UPDATE [g:1, g:2] SET x=9",
        "UPDATE g:1, g:2 SET x=9",
        "UPDATE g:99 SET x=9",
        "UPDATE g:1->edge SET w=9",
        "UPDATE r'g:1' SET x=9",
        "DELETE g:1",
        "DELETE ONLY g:1",
        "DELETE FROM ONLY g:1",
        "DELETE g WHERE x>1",
        "DELETE g:1..3",
        "DELETE [g:1, g:2]",
        "DELETE g:1, g:2",
        "DELETE g:1->edge",
        "DELETE g:1->edge WHERE w=1",
        "DELETE `g h`:1",
        "DELETE ⟨g h⟩:⟨a;b⟩",
        "SELECT * FROM vt WHERE (delete vt:1 RETURN BEFORE)",
        // UPSERT never reaches every row, and the other verbs have no such form.
        "UPSERT g SET x=9",
        "UPSERT g CONTENT { x: 9 }",
        "CREATE g SET x=9",
        "INSERT INTO g { x: 1 }",
    ] {
        assert_eq!(unguarded(src), [], "{src}");
    }
}

// A word that reads as a verb but is a clause: no false "without WHERE".
#[test]
fn a_clause_word_is_not_an_unguarded_statement() {
    for src in [
        "INSERT INTO g {id:1, x:5} ON DUPLICATE KEY UPDATE x=9",
        "INSERT INTO g [{id:1,x:5},{id:9,x:5}] ON DUPLICATE KEY UPDATE x=9",
        "INSERT INTO g (a) VALUES (1) on duplicate key update a=2",
        "DEFINE TABLE t PERMISSIONS FOR delete NONE",
        "DEFINE TABLE t PERMISSIONS FOR select, create, update, delete WHERE a = 1",
        "DEFINE FIELD f ON t PERMISSIONS FOR update WHERE a = 1, FOR select FULL",
        "DEFINE FUNCTION fn::x() { DELETE g; UPDATE g SET x=1; }",
        "DEFINE EVENT e ON t WHEN true THEN (DELETE g)",
        "SELECT x AS delete FROM t",
    ] {
        assert_eq!(unguarded(src), [], "{src}");
    }
    assert_eq!(
        unguarded("DEFINE TABLE t PERMISSIONS FOR delete NONE; DELETE g"),
        [DeleteWithoutWhere],
        "a DEFINE ends at its `;`"
    );
    assert_eq!(
        writes("DEFINE TABLE t PERMISSIONS FOR delete NONE"),
        Writes::Yes
    );
    assert_eq!(writes("FOR $i IN [1] { RETURN $i }"), Writes::No);
}

#[test]
fn removing_a_table_database_or_namespace_is_a_drop() {
    for src in [
        "REMOVE TABLE t",
        "REMOVE TABLE IF EXISTS t",
        "remove table t",
        "REMOVE DATABASE d",
        "REMOVE DB d",
        "REMOVE NAMESPACE n",
        "REMOVE NS n",
        "RETURN remove table vt",
    ] {
        assert_eq!(unguarded(src), [Drop], "{src}");
    }
    for src in [
        "REMOVE FIELD a ON t",
        "REMOVE INDEX i ON t",
        "REMOVE USER u ON ROOT",
    ] {
        assert_eq!(unguarded(src), [], "{src}");
    }
}

#[test]
fn a_unit_reports_every_unguarded_write_in_order() {
    assert_eq!(
        unguarded("BEGIN; UPDATE a SET x=1; DELETE b; REMOVE TABLE c; DELETE d:1; COMMIT"),
        [UpdateWithoutWhere, DeleteWithoutWhere, Drop]
    );
}

#[test]
fn a_kind_is_reported_once_however_many_writes_share_it() {
    assert_eq!(
        unguarded("LET $a = 1; DELETE a; DELETE b"),
        [DeleteWithoutWhere]
    );
}

#[test]
fn transaction_control_is_a_top_level_statement_start() {
    for src in [
        "BEGIN",
        "begin; CREATE a:1; commit;",
        "BEGIN TRANSACTION; RETURN 1; COMMIT TRANSACTION",
        "COMMIT",
        "CANCEL",
        "RETURN 1; COMMIT",
    ] {
        assert!(surreal_classification(src).transaction_control, "{src}");
    }
    for src in [
        "{ COMMIT; }",
        "IF true { COMMIT; }",
        "FOR $i IN [1] { COMMIT; }",
        "RETURN (COMMIT)",
        "LET $x = COMMIT",
        "SELECT begin, commit, cancel FROM t",
        "RETURN cancel",
        "SELECT `begin` FROM t",
    ] {
        assert!(!surreal_classification(src).transaction_control, "{src}");
    }
    assert_eq!(writes("BEGIN; RETURN 1; COMMIT"), Writes::No);
}

#[test]
fn random_text_never_panics_the_classifier() {
    const PIECES: [&str; 34] = [
        "'", "`", "⟨", "⟩", "/", "/*", "*/", "--", "\n", ";", "{", "}", "(", ")", "[", "]", ":",
        "::", "..", ".", ",", "$a", " ", "1", "x", "é", "UPDATE", "DELETE", "REMOVE", "TABLE",
        "FOR", "WHERE", "function", "type",
    ];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = |bound: usize| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        ((state >> 33) as usize) % bound
    };
    for _ in 0..5000 {
        let src: String = (0..next(30)).map(|_| PIECES[next(PIECES.len())]).collect();
        surreal_classification(&src);
    }
}

// A statement around the verb owns its own clauses, so its WHERE guards nothing.
#[test]
fn a_where_belongs_to_the_nearest_statement() {
    for src in [
        "SELECT delete g FROM t WHERE y",
        "SELECT a, delete g FROM t WHERE y",
        "SELECT delete g AS d FROM t WHERE y",
        "[delete g, delete h WHERE x]",
        "{ DELETE g; DELETE h WHERE x }",
        "DELETE g RETURN a.where",
    ] {
        assert_eq!(unguarded(src), [DeleteWithoutWhere], "{src}");
    }
    for src in [
        "SELECT update g set x=9 FROM seed WHERE y",
        "UPDATE g SET x = delete h WHERE y",
        "UPDATE g SET x = SELECT VALUE a FROM h WHERE b",
        "UPDATE g SET x = a.where",
    ] {
        assert_eq!(unguarded(src), [UpdateWithoutWhere], "{src}");
    }
    assert_eq!(unguarded("SELECT * FROM delete g WHERE y"), []);
}

// The spec's "outside DEFINE" holds wherever the DEFINE stands, and ends with it.
#[test]
fn a_nested_define_adds_no_unguarded_kind() {
    for src in [
        "RETURN define event e on t when true then (delete g)",
        "LET $a = (DEFINE EVENT e ON t THEN (REMOVE TABLE g))",
        "IF true { DEFINE FUNCTION fn::x() { DELETE g; }; }",
        "RETURN define table t permissions for delete none",
    ] {
        assert_eq!(unguarded(src), [], "{src}");
    }
    assert_eq!(
        unguarded("IF true { DEFINE FUNCTION fn::x() { DELETE g; }; DELETE h }"),
        [DeleteWithoutWhere]
    );
    assert_eq!(
        unguarded("(DEFINE TABLE t PERMISSIONS FOR delete NONE) + (DELETE g)"),
        [DeleteWithoutWhere]
    );
}

// With no lower bound and no upper one, a range is the whole table by another name.
#[test]
fn a_range_from_the_first_record_is_not_a_named_record() {
    assert_eq!(unguarded("DELETE g:.."), [DeleteWithoutWhere]);
    assert_eq!(unguarded("UPDATE g:.. SET x=9"), [UpdateWithoutWhere]);
    assert_eq!(unguarded("DELETE g:1.."), []);
}

// A doubtful `/` has two readings, and the one that shows the verb decides.
#[test]
fn both_lexer_readings_count() {
    let src = "SELECT * FROM vt ORDER value / 2; CREATE o1:1; RETURN 4 / 2";
    assert_eq!(writes(src), Writes::Yes);
    let src = "SELECT VALUE /it's/ FROM vt; DELETE x; SELECT VALUE /it's/ FROM vt";
    assert_eq!(writes(src), Writes::Yes);
    assert_eq!(unguarded(src), [DeleteWithoutWhere]);
}

// Here the primary reading takes the middle for a regex, and only the second shows it.
#[test]
fn the_second_reading_alone_can_show_a_verb() {
    let src = "SELECT VALUE / 2; DELETE g; RETURN 1 / 2";
    assert_eq!(writes(src), Writes::Yes);
    assert_eq!(unguarded(src), [DeleteWithoutWhere]);
    let src = "SELECT VALUE / 2; COMMIT; RETURN 1 / 2";
    assert!(surreal_classification(src).transaction_control);
    assert_eq!(writes("RETURN value / fn::x() / 3"), Writes::Unknown);
}

#[test]
fn readings_that_agree_are_not_forced_to_unknown() {
    assert_eq!(writes("RETURN value / 2 / 3"), Writes::No);
}

#[test]
fn a_lex_error_is_unknown_and_hides_no_verb_of_the_second_reading() {
    let src = "SELECT * FROM t ORDER value /'/; DELETE g; RETURN '/'";
    assert_eq!(writes(src), Writes::Yes);
    assert_eq!(unguarded(src), [DeleteWithoutWhere]);
    let src = "SELECT * FROM t ORDER value /'/; RETURN '/'";
    assert_eq!(writes(src), Writes::Unknown);
    // With no second reading the server refuses the whole call, so its verbs never run.
    assert_eq!(writes("DELETE g; RETURN 'open"), Writes::Unknown);
    assert_eq!(unguarded("DELETE g; RETURN 'open"), []);
}

/// What a `/` divides after on some supported server, though a bare lexer cannot tell.
const DIVIDES_AFTER: [&str; 17] = [
    "->?", "<-?", "<->?", "a->?", "|p:3|", "|p:1..3|", "..", "1..", "a:1..", "a:..", "a.@", "a.?",
    "$a.?", "a?", "$a?", "1?", "(1)?",
];

/// Slashes the first guess gets partly wrong, so neither whole reading is the server's and each
/// takes `hidden` for part of a string.
fn mixed(hidden: &str) -> String {
    format!("RETURN 1.. / ->x.?; RETURN /\"/ && a:..; {hidden}; RETURN /\"/")
}

#[test]
fn a_write_behind_any_doubtful_slash_asks() {
    for head in DIVIDES_AFTER {
        for verb in [
            "CREATE x",
            "create x",
            "DELETE x WHERE a",
            "LIVE SELECT * FROM x",
        ] {
            let src = format!("RETURN {head} / 2; {verb}; RETURN 7 / 2");
            assert_ne!(writes(&src), Writes::No, "{src}");
        }
    }
}

#[test]
fn a_write_neither_reading_shows_still_asks() {
    for hidden in [
        "CREATE zz",
        "kill 'x'",
        "RETURN (UPSERT zz)",
        "RETURN fn::w()",
        "RETURN `fn`::w()",
        "RETURN http /**/ :: post('http://h')",
        "RETURN f'bk:/a'.put('x')",
        "RETURN f'bk:/a'.`copy_if_not_exists`('x')",
        "RETURN function() { return 1; }",
    ] {
        let src = mixed(hidden);
        assert_eq!(writes(&src), Writes::Unknown, "{src}");
    }
    assert_eq!(writes(&mixed("RETURN string::len('a')")), Writes::No);
}

#[test]
fn a_hidden_unguarded_verb_is_named_so_every_connection_asks() {
    for (hidden, kind) in [
        ("DELETE zz", DeleteWithoutWhere),
        ("update zz SET a = 1", UpdateWithoutWhere),
        ("REMOVE TABLE zz", Drop),
    ] {
        let src = mixed(hidden);
        assert_eq!(unguarded(&src), [kind], "{src}");
    }
    assert_eq!(unguarded(&mixed("CREATE zz")), []);
}

// A verb a reading does show was judged there, with its WHERE.
#[test]
fn a_guarded_verb_after_a_doubt_stays_guarded() {
    let src = "SELECT a / 2 / 3 FROM t; UPDATE t SET a = 1 WHERE c; DELETE t WHERE c";
    assert_eq!(unguarded(src), []);
    assert_eq!(writes(src), Writes::Yes);
}

#[test]
fn ordinary_divisions_and_regexes_ask_nothing() {
    for src in [
        "SELECT price / 2, total / 3 FROM t",
        "SELECT a.b / 2, created_at / 3 FROM t ORDER BY a / 2",
        "SELECT math::max([a]) / 2, price / 3, string::len(b) FROM t",
        "SELECT count() / 2 FROM t GROUP ALL",
        "RETURN 1 / 2 / 3",
        "RETURN $a / 2; RETURN $b[0] / 2",
        "RETURN a.* / 2",
        "SELECT * FROM t WHERE name = /it's; delete/",
        "SELECT * FROM t WHERE name ~ /create/",
        "RETURN string::matches('a', /update/)",
        "RETURN a ?? /x/",
    ] {
        let class = surreal_classification(src);
        assert_eq!(class.writes, Writes::No, "{src}");
        assert_eq!(class.unguarded, [], "{src}");
    }
}

#[test]
fn a_verb_in_a_comment_after_a_doubt_asks_but_never_controls_a_transaction() {
    let src = "SELECT price / 2 / 3 FROM t -- delete later, then commit";
    let class = surreal_classification(src);
    assert_eq!(class.writes, Writes::Unknown);
    assert_eq!(class.unguarded, [DeleteWithoutWhere]);
    assert!(!class.transaction_control);
    // Before the doubt nothing is uncertain.
    assert_eq!(writes("/* delete */ SELECT p / 2 / 3 FROM t"), Writes::No);
}

#[test]
fn a_write_after_a_flattened_field_and_a_regex_asks() {
    for op in ["OR", "AND", "IN", "IS", "CONTAINS", "*", "||"] {
        for (a, b) in [(" ", " "), ("", " "), (" ", ""), ("", "")] {
            let src = format!("RETURN a...{a}{op}{b}/\"/; CREATE zz; RETURN /\"/");
            assert_ne!(writes(&src), Writes::No, "{src}");
        }
    }
    let src = "SELECT * FROM seed WHERE tags... CONTAINS /\"/; DELETE seed WHERE n != /\"/";
    assert_ne!(writes(src), Writes::No);
    let src = "RETURN true || a... OR /\"/ = 'a'; DELETE seed; RETURN /\"/ = 'a'";
    assert_eq!(unguarded(src), [DeleteWithoutWhere]);
}

#[test]
fn a_slash_with_none_after_it_names_no_verb_that_is_not_there() {
    for src in [
        "SELECT a / 2 FROM t WHERE type = 'delete'",
        "SELECT price / 2 FROM t -- delete later",
    ] {
        let class = surreal_classification(src);
        assert_eq!(
            (class.writes, class.unguarded),
            (Writes::No, vec![]),
            "{src}"
        );
    }
    let class = surreal_classification("UPDATE t:1 SET a = b / 2, n = 'delete'");
    assert_eq!((class.writes, class.unguarded), (Writes::Yes, vec![]));
}

// The server may run it, and the statements after it then land elsewhere.
#[test]
fn a_hidden_use_asks_but_is_not_refused() {
    let src = "RETURN true || 1.. / 2; RETURN /\"/ = 'a'; USE DB other; RETURN /\"/ = 'a'";
    let class = surreal_classification(src);
    assert_eq!(class.writes, Writes::Unknown);
    assert_eq!(class.unguarded, []);
    assert!(!class.transaction_control);
    assert!(units(src).iter().all(|unit| !unit.refused_use));
}

// Each was a lex error, which asks; that the `/` can only divide does not take the question away.
#[test]
fn a_text_that_was_a_lex_error_still_asks() {
    for src in [
        "RETURN ->? / 2",
        "RETURN 1.. / 2",
        "RETURN (1)? / 2",
        "SELECT VALUE / 2",
        "RETURN |p:3| / 2; RETURN 1",
        "RETURN ->? / 'a/b'",
        "RETURN ->? / 2; RETURN 'a/b'",
    ] {
        assert_eq!(writes(src), Writes::Unknown, "{src}");
    }
    // The divide does show the verb behind it.
    assert_eq!(unguarded("RETURN 1.. / 2; DELETE x"), [DeleteWithoutWhere]);
}

/// Each way some version ends a line comment and another does not, behind each marker.
fn disputed_ends() -> impl Iterator<Item = (&'static str, char)> {
    ["--", "//", "#"]
        .into_iter()
        .flat_map(|marker| ['\r', '\u{85}', '\u{2028}', '\u{2029}'].map(|end| (marker, end)))
}

// One version reads the condition, another takes it for a comment and changes the whole table.
#[test]
fn a_where_that_may_be_a_comment_guards_nothing() {
    for (marker, end) in disputed_ends() {
        let src = format!("UPDATE t SET a=1 {marker} c{end} WHERE id=1");
        assert_eq!(unguarded(&src), [UpdateWithoutWhere], "{src:?}");
        let src = format!("DELETE t {marker} c{end}\n WHERE id=1");
        assert_eq!(unguarded(&src), [], "only blanks are disputed: {src:?}");
    }
    assert_eq!(unguarded("DELETE t -- c\r\n WHERE id=1"), []);
}

#[test]
fn a_write_that_any_version_sees_past_a_comment_asks() {
    for (marker, end) in disputed_ends() {
        for src in [
            format!("{marker} c{end}DELETE t;"),
            format!("{marker} c{end}/*\nDELETE t; -- */"),
            format!("{marker} c{end}'\nDELETE t; -- '"),
            format!("SELECT 1 {marker} c{end}, '\n; DELETE t; -- '"),
        ] {
            let class = surreal_classification(&src);
            let found = (class.writes, class.unguarded);
            assert_eq!(found, (Writes::Yes, vec![DeleteWithoutWhere]), "{src:?}");
        }
    }
}

// Neither way to end the comment, nor a flip of every slash, shows the write; the raw text does.
#[test]
fn a_doubtful_slash_in_one_way_to_end_comments_still_asks() {
    let src = "SELECT 1 -- c\r/*\n; RETURN true || 1.. / 2; RETURN /\"/ && a:..; CREATE zz; \
               RETURN /\"/ -- */";
    assert_ne!(writes(src), Writes::No);
}

// A text that one version refuses is not known to be a plain read there.
#[test]
fn a_text_only_one_version_can_read_asks() {
    assert_eq!(writes("SELECT 1 -- c\r'open"), Writes::Unknown);
    assert_eq!(writes("SELECT 1 -- c\r/*\n'open */"), Writes::Unknown);
    // What stands ahead of the error is still named.
    let class = surreal_classification("DELETE t -- c\r;\n'open");
    let found = (class.writes, class.unguarded);
    assert_eq!(found, (Writes::Yes, vec![DeleteWithoutWhere]));
}

// Alone, the statement ahead of the last comment holds a regex that nothing closes.
#[test]
fn a_doubtful_slash_beside_a_disputed_comment_always_asks() {
    let src = "-- c\rRETURN a.? / 2 // d";
    assert_eq!(writes("RETURN a.? / 2"), Writes::Unknown);
    assert_eq!(writes(src), Writes::Unknown);
}

// Each version ends the script elsewhere than a wrong reading of it would, and one of them runs
// the write bare.
#[test]
fn a_whole_table_write_past_a_script_is_named() {
    for (src, kind) in [
        (
            "UPDATE t SET a = function() { return 1 // x\r} -- c\r WHERE id=t:1\n-- } WHERE id=t:1",
            UpdateWithoutWhere,
        ),
        (
            "UPDATE t SET a = function() { return 1 // \u{85}} WHERE id=t:1\n} -- c\r; SELECT * \
             FROM t\n WHERE id=t:1",
            UpdateWithoutWhere,
        ),
        (
            "RETURN function() { return /\"/ }; DELETE t -- \" }",
            DeleteWithoutWhere,
        ),
    ] {
        let class = surreal_classification(src);
        let found = (class.writes, class.unguarded);
        assert_eq!(found, (Writes::Yes, vec![kind]), "{src:?}");
    }
    let src = "RETURN function() { return 1 // x\r} -- c\r/*\n-- } /* */ ; CREATE t:9";
    assert_eq!(writes(src), Writes::Yes);
}

// After a nested `}` nobody can tell a division from a regex, so no reading of what follows counts.
#[test]
fn a_whole_table_write_past_an_undecided_slash_is_named() {
    for src in [
        "RETURN function() { if (1) {} /\"/.test(1) }; DELETE t",
        "RETURN function() { if (1) {} /a/.test(1) }; DELETE t -- c\r WHERE a = 5",
        "RETURN function() { if (1) {} /a/.test(1) }; DELETE t; -- \"/ }",
    ] {
        let class = surreal_classification(src);
        assert_ne!(class.writes, Writes::No, "{src:?}");
        assert_eq!(class.unguarded, [DeleteWithoutWhere], "{src:?}");
    }
    // It asks like any script, and is no write or transaction of its own.
    for src in [
        "RETURN function() { return { a: 1 } / 2 }",
        "RETURN function() { if (1) {} /a/.test(1) }; SELECT * FROM t",
    ] {
        let class = surreal_classification(src);
        assert_eq!(class.writes, Writes::Unknown, "{src:?}");
        assert!(class.unguarded.is_empty(), "{src:?}");
        assert!(!class.transaction_control, "{src:?}");
    }
}

// A long unit is read once per way it could be read, and no way is tried without a reason.
#[test]
fn a_plain_text_is_scanned_no_more_than_its_doubts_ask_for() {
    use crate::surreal::lex::SCANS;
    for (src, most) in [
        ("SELECT * FROM t WHERE a = 1 -- c\n", 5),
        ("RETURN function() { return 1 }; DELETE t", 5),
        ("RETURN 4 / 2", 5),
        ("RETURN a.? / 2 / 3", 6),
    ] {
        let before = SCANS.get();
        surreal_classification(src);
        let scans = SCANS.get() - before;
        assert!(scans <= most, "{scans} scans of {src:?}");
    }
}

#[cfg(feature = "surrealdb")]
mod server;
