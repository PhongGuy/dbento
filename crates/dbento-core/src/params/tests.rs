use super::*;
use crate::Engine;
use pg_query::protobuf::Token;
use proptest::prelude::*;

fn pg(sql: &str) -> Vec<String> {
    placeholders(Engine::Postgres, sql)
        .unwrap()
        .into_iter()
        .map(|p| p.label)
        .collect()
}
fn ph(name: ParamName, label: &str) -> Placeholder {
    Placeholder {
        name,
        label: label.to_owned(),
    }
}
fn named(n: &str) -> ParamName {
    ParamName::Named(n.to_owned())
}
fn vals(names: &[ParamName]) -> ParamValues {
    let mut v = ParamValues::default();
    for n in names {
        v.set(n.clone(), ParamValue::Text("1".to_owned()));
    }
    v
}

#[test]
fn postgres_finds_names_only_outside_strings_comments_and_operators() {
    for sql in [
        "SELECT x::int, :id FROM t",
        "SELECT '{\"a\":1}'::jsonb ?| array['a'], :id",
        "SELECT 'a:b', :id",
        "SELECT 1 -- :x\n, :id",
        "SELECT /* :x */ :id",
        "SELECT $$ :x $$, :id",
        "SELECT $t$ :x $t$, :id",
        "SELECT E'\\':x', :id",
        "SELECT U&'d\\0061t:a', :id",
        "SELECT \"c:x\" FROM t WHERE a = :id",
        "SELECT f(a := 1), :id",
        "SELECT '{1}'::int[] @> ARRAY[1] AND :id",
    ] {
        assert_eq!(pg(sql), [":id"], "{sql}");
    }
}

#[test]
fn postgres_brackets_tell_a_constructor_from_a_slice() {
    assert!(pg("SELECT a[1:n] FROM t").is_empty());
    assert!(pg("SELECT a[:n] FROM t").is_empty());
    assert!(pg("SELECT ARRAY[x[:n]] FROM t").is_empty());
    assert_eq!(pg("SELECT ARRAY[:a, :b]"), [":a", ":b"]);
    assert_eq!(
        pg("SELECT * FROM t WHERE tags @> ARRAY[:tag] AND id = :id"),
        [":tag", ":id"]
    );
    // The spec's rule, taken literally: only right after a constructor's `[` or `,`.
    assert!(
        pg("SELECT ARRAY[lower(:a)]").is_empty(),
        "known limit: reaches the server as written"
    );
}

#[test]
fn postgres_lists_each_name_once_in_order_of_first_appearance() {
    assert_eq!(pg("SELECT :id, :id, $1"), [":id", "$1"]);
    assert_eq!(
        pg("SELECT :a; PREPARE p(int) AS SELECT $1; SELECT :b, :a"),
        [":a", ":b"]
    );
}

#[test]
fn postgres_takes_parameters_only_in_queries_and_dml() {
    for sql in [
        "INSERT INTO t VALUES (:a)",
        "UPDATE t SET a = :a",
        "DELETE FROM t WHERE a = :a",
        "WITH w AS (SELECT :a) SELECT * FROM w",
        "EXPLAIN ANALYZE SELECT :a",
        "VALUES (:a)",
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = :a",
    ] {
        assert_eq!(pg(sql), [":a"], "{sql}");
    }
    for sql in [
        "PREPARE p(int) AS SELECT $1",
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE sql RETURN $1 + 1",
        "CREATE FUNCTION g(int) RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT $1 * 2; END",
        "CREATE TABLE t AS SELECT :a",
        "DO $$ BEGIN END $$",
        "SELECT 'unterminated :a",
        "SELEC :a",
    ] {
        assert!(pg(sql).is_empty(), "{sql}");
    }
}

#[test]
fn postgres_numbering_must_not_skip() {
    let e = placeholders(Engine::Postgres, "SELECT $1, $3").unwrap_err();
    assert_eq!(
        e,
        ParamError::Gap {
            by: "$3".into(),
            missing: vec![2]
        }
    );
    assert_eq!(
        e.to_string(),
        "$3 leaves $2 unnumbered; number parameters from $1 without gaps"
    );
    let e = placeholders(Engine::Postgres, "SELECT $3").unwrap_err();
    assert_eq!(
        e.to_string(),
        "$3 leaves $1 to $2 unnumbered; number parameters from $1 without gaps"
    );
    assert!(
        placeholders(Engine::Postgres, "SELECT $1; SELECT $2").is_err(),
        "each statement numbers from 1"
    );
}

#[test]
fn the_sent_text_swaps_names_for_numbers_after_the_explicit_ones() {
    let p = pg::piece("SELECT :a, $1, :b, :a").unwrap().unwrap();
    assert_eq!(p.sent(), "SELECT $2, $1, $3, $2");
    assert_eq!(
        p.order(),
        [ParamName::Numbered(1), named(":a"), named(":b")]
    );
    assert!(pg::piece("SELECT 1").unwrap().is_none());
    assert_eq!(pg::piece("SELECT $1").unwrap().unwrap().sent(), "SELECT $1");
}

#[test]
fn server_offsets_map_back_to_the_users_text() {
    let user = "SELECT :customer::int + nosuchcol";
    let p = pg::piece(user).unwrap().unwrap();
    assert_eq!(p.sent(), "SELECT $1::int + nosuchcol");
    assert_eq!(p.user_offset(17), user.find("nosuchcol").unwrap());
    assert_eq!(
        p.user_offset(8),
        7,
        "inside `$1` is the placeholder's start"
    );
    assert_eq!(p.user_offset(0), 0);
}

#[test]
fn a_key_matches_as_written_by_bare_name_or_by_number() {
    let colon = ph(named(":id"), ":id");
    assert!(colon.matches(":id") && colon.matches("id"));
    assert!(!colon.matches("@id") && !colon.matches("1"));
    let at = ph(named("@id"), "@id");
    assert!(at.matches("@id") && !at.matches("id"));
    let dollar_name = ph(named("$1"), "$1");
    assert!(
        dollar_name.matches("$1") && !dollar_name.matches("1"),
        "SQLite's $1 is a name"
    );
    let pg2 = ph(ParamName::Numbered(2), "$2");
    assert!(pg2.matches("$2") && pg2.matches("2") && !pg2.matches("?2"));
    let q3 = ph(ParamName::Numbered(3), "?3");
    assert!(q3.matches("?3") && q3.matches("3"));
    let colon1 = ph(named(":1"), ":1");
    assert!(colon1.matches(":1") && !colon1.matches("1"));
}

#[test]
fn debug_output_never_shows_a_value() {
    let mut v = ParamValues::default();
    v.set(named(":pw"), ParamValue::Text("hunter2".into()));
    let shown = format!("{v:?} {:?}", ParamValue::Text("hunter2".into()));
    assert!(
        shown.contains(":pw") && !shown.contains("hunter2"),
        "{shown}"
    );
}

#[test]
fn check_params_reports_missing_unused_and_unsupported() {
    let sql = "SELECT :a, $1";
    assert_eq!(
        check_params(
            Engine::Postgres,
            sql,
            &vals(&[named(":a"), ParamName::Numbered(1)])
        ),
        Ok(())
    );
    assert_eq!(
        check_params(Engine::Postgres, sql, &vals(&[named(":a")])),
        Err(ParamError::Missing {
            names: vec!["$1".into()]
        })
    );
    assert_eq!(
        check_params(Engine::Postgres, sql, &ParamValues::default()),
        Err(ParamError::Missing {
            names: vec![":a".into(), "$1".into()]
        })
    );
    assert_eq!(
        check_params(
            Engine::Postgres,
            sql,
            &vals(&[named(":a"), ParamName::Numbered(1), named(":zz")])
        ),
        Err(ParamError::Unused {
            names: vec![":zz".into()]
        })
    );
    assert_eq!(
        check_params(Engine::Duckdb, "SELECT ?", &vals(&[ParamName::Numbered(1)])),
        Err(ParamError::Unsupported {
            engine: Engine::Duckdb
        })
    );
    assert_eq!(
        check_params(Engine::Duckdb, "SELECT ?", &ParamValues::default()),
        Ok(())
    );
    assert!(matches!(
        check_params(Engine::Postgres, "SELECT $2", &ParamValues::default()),
        Err(ParamError::Gap { .. })
    ));
}

const ITEMS: &[&str] = &[
    "1",
    ":x",
    ":yy::int",
    "'a:b'",
    "$1",
    "a.b",
    "f(:x)",
    "ARRAY[:x, 2]",
    "'q'::text",
    "x[1:2]",
    "y[:x]",
    "$$ :z $$",
    "\"q:r\"",
    "E'\\\\:s'",
];

fn scanned(sql: &str) -> Vec<(i32, String, usize)> {
    pg_query::scan(sql)
        .unwrap()
        .tokens
        .iter()
        .map(|t| {
            (
                t.token,
                sql[t.start as usize..t.end as usize].to_owned(),
                t.start as usize,
            )
        })
        .collect()
}

proptest! {
    #[test]
    fn the_sent_text_differs_from_the_users_only_at_placeholders(
        items in prop::collection::vec(prop::sample::select(ITEMS), 1..8),
        comment in any::<bool>(),
    ) {
        let mut sql = format!("SELECT {}", items.join(", "));
        if comment { sql.push_str(" -- :tail"); }
        let Ok(Some(p)) = pg::piece(&sql) else { return Ok(()) };
        let subs = p.substitutions();
        let mut restored = p.sent().to_owned();
        for s in subs.iter().rev() { restored.replace_range(s.sent.clone(), &sql[s.user.clone()]); }
        prop_assert_eq!(&restored, &sql);
        let (before, after) = (scanned(&sql), scanned(p.sent()));
        let (mut i, mut j) = (0, 0);
        while i < before.len() {
            prop_assert!(j < after.len());
            if let Some(s) = subs.iter().find(|s| s.user.start == before[i].2) {
                prop_assert_eq!(before[i].1.as_str(), ":");
                prop_assert_eq!(before[i + 1].2 + before[i + 1].1.len(), s.user.end);
                prop_assert_eq!(after[j].0, Token::Param as i32);
                prop_assert_eq!(after[j].1.as_str(), &p.sent()[s.sent.clone()]);
                i += 2;
            } else {
                prop_assert_eq!(&before[i].0, &after[j].0);
                prop_assert_eq!(&before[i].1, &after[j].1);
                i += 1;
            }
            j += 1;
        }
        prop_assert_eq!(j, after.len());
    }
}

#[test]
fn a_colon_glued_to_the_token_before_it_is_never_swapped() {
    assert!(
        pg("SELECT a:b").is_empty(),
        "a$1 would lex as one identifier"
    );
    assert!(
        pg("SELECT 1:b").is_empty(),
        "1$1 would not lex as a number and a parameter"
    );
    assert!(
        pg("SELECT CASE WHEN true THEN:a END").is_empty(),
        "THEN$1 would lex as one identifier"
    );
    assert!(
        pg("SELECT CASE WHEN true THEN:a END, :b").is_empty(),
        "the glued :a no longer parses, so the statement is left whole"
    );
}

#[test]
fn a_parameter_number_out_of_range_leaves_the_statement_to_the_server() {
    assert_eq!(placeholders(Engine::Postgres, "SELECT $0, :a"), Ok(vec![]));
    assert_eq!(
        placeholders(Engine::Postgres, "SELECT $70000, :a"),
        Ok(vec![])
    );
}

fn lite(sql: &str) -> Vec<String> {
    placeholders(Engine::Sqlite, sql)
        .unwrap()
        .into_iter()
        .map(|p| p.label)
        .collect()
}
fn lite_names(sql: &str) -> Vec<ParamName> {
    placeholders(Engine::Sqlite, sql)
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect()
}

#[test]
fn sqlite_numbers_as_sqlite_does() {
    assert_eq!(lite("select :a, ?, ?3, ?"), [":a", "?2", "?3", "?4"]);
    assert_eq!(lite("select ?, ?"), ["?1", "?2"]);
    assert_eq!(
        lite_names("select ?1, $1"),
        [ParamName::Numbered(1), named("$1")]
    );
    assert_eq!(lite("select :a, @a, $a, :a"), [":a", "@a", "$a"]);
    assert_eq!(lite_names("select :1, @1"), [named(":1"), named("@1")]);
    assert_eq!(
        lite("select ?; select ?"),
        ["?1"],
        "each statement numbers from 1"
    );
}

#[test]
fn sqlite_numbering_must_not_skip() {
    let e = placeholders(Engine::Sqlite, "select :a, ?, ?5, ?").unwrap_err();
    assert_eq!(
        e,
        ParamError::Gap {
            by: "?5".into(),
            missing: vec![3, 4]
        }
    );
    assert_eq!(
        e.to_string(),
        "?5 leaves ?3 to ?4 unnumbered; number parameters from ?1 without gaps"
    );
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?5").unwrap_err(),
        ParamError::Gap {
            by: "?5".into(),
            missing: vec![1, 2, 3, 4]
        }
    );
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?2, ?").unwrap_err(),
        ParamError::Gap {
            by: "?2".into(),
            missing: vec![1]
        }
    );
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?2, ?4")
            .unwrap_err()
            .to_string(),
        "?4 leaves ?1, ?3 unnumbered; number parameters from ?1 without gaps"
    );
}

#[test]
fn sqlite_skips_strings_identifiers_and_comments() {
    assert_eq!(
        lite("select ':a', \"b:c\", [d:e], `f:g`, -- :h\n :i /* :j */"),
        [":i"]
    );
    assert!(lite("select 'unterminated :a").is_empty());
}

#[test]
fn sqlite_trigger_bodies_end_only_at_end() {
    assert_eq!(
        lite("CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = :a; END; SELECT :b"),
        [":b"]
    );
    assert_eq!(
        lite(
            "create temp trigger tr after insert on t begin delete from t where a = :a; end; select :b"
        ),
        [":b"]
    );
}

#[test]
fn sqlite_takes_parameters_only_in_queries_and_dml() {
    for sql in [
        "INSERT INTO t VALUES (:a)",
        "REPLACE INTO t VALUES (:a)",
        "UPDATE t SET a = :a",
        "DELETE FROM t WHERE a = :a",
        "WITH w(x) AS (SELECT :a), v AS (SELECT 1) SELECT * FROM w",
        "WITH RECURSIVE r(x) AS (SELECT :a UNION ALL SELECT x + 1 FROM r WHERE x < 3) SELECT x FROM r",
        "WITH w AS (SELECT 1) INSERT INTO t SELECT :a FROM w",
        "EXPLAIN QUERY PLAN SELECT :a",
        "EXPLAIN SELECT :a",
        "VALUES (:a)",
    ] {
        assert_eq!(lite(sql), [":a"], "{sql}");
    }
    for sql in [
        "CREATE TABLE t AS SELECT :a",
        "ATTACH :f AS x",
        "PRAGMA user_version = :a",
    ] {
        assert!(lite(sql).is_empty(), "{sql}");
    }
    assert!(sqlite::takes_params("SELECT NULL"), "a plain query");
    assert!(
        sqlite::takes_params("  -- c\nWITH x AS (SELECT 1) DELETE FROM t"),
        "a commented WITH delete"
    );
    assert!(
        !sqlite::takes_params("CREATE TABLE t AS SELECT NULL"),
        "DDL never takes parameters"
    );
}

#[test]
fn sqlite_check_params_names_the_missing_bare_parameter() {
    assert_eq!(
        check_params(Engine::Sqlite, "select :a, ?", &vals(&[named(":a")])),
        Err(ParamError::Missing {
            names: vec!["?2".into()]
        })
    );
    assert_eq!(
        check_params(
            Engine::Sqlite,
            "select $1",
            &vals(&[ParamName::Numbered(1)])
        ),
        Err(ParamError::Unused {
            names: vec!["?1".into()]
        })
    );
}

#[test]
fn sqlite_a_number_a_name_already_holds_is_that_name() {
    assert_eq!(lite("select :a, ?1"), [":a"], "?1 is :a's own slot");
    assert_eq!(lite("select ?1, :a"), ["?1", ":a"]);
}

#[test]
fn sqlite_a_case_end_inside_a_trigger_does_not_end_it() {
    assert_eq!(
        lite(
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = CASE WHEN 1 THEN :a END; END; SELECT :b"
        ),
        [":b"]
    );
}

#[test]
fn a_value_under_the_wrong_sigil_is_reported_as_unused() {
    assert_eq!(
        check_params(Engine::Postgres, "SELECT :a", &vals(&[named(":b")])),
        Err(ParamError::Missing {
            names: vec![":a".into()]
        }),
        "an unrelated value leaves the missing one to report"
    );
    assert_eq!(
        check_params(Engine::Postgres, "SELECT $1", &vals(&[named(":1")])),
        Err(ParamError::Unused {
            names: vec![":1".into()]
        }),
        ":1 is a mix-up for $1"
    );
}

#[test]
fn sqlite_a_number_past_the_variable_limit_is_left_to_the_engine() {
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?4294967295, ?"),
        Ok(vec![])
    );
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?1, ?32767"),
        Ok(vec![])
    );
    assert_eq!(
        placeholders(Engine::Sqlite, "select ?32766").unwrap_err(),
        ParamError::Gap {
            by: "?32766".into(),
            missing: (1..32766).collect()
        },
        "the limit itself is still numbered"
    );
}

#[test]
fn sqlite_never_takes_a_quoted_name_after_a_sigil() {
    assert!(lite("SELECT :\"x\"").is_empty());
    assert!(lite("SELECT 1 WHERE 1 = :\"x\"").is_empty());
}

#[test]
fn sqlite_reads_past_a_byte_order_mark() {
    for sql in [
        "\u{feff}SELECT :a",
        "\u{feff}\u{feff}WITH c AS (SELECT :a) SELECT * FROM c",
        "SELECT 1;\u{feff}SELECT :a",
        ";\u{feff};\u{feff} EXPLAIN QUERY PLAN SELECT :a",
        "SELECT 1,\u{feff}:a \u{feff}",
        "\u{feff}SELECT '\u{feff}:b', \"\u{feff}:c\", [\u{feff}:d], :a -- \u{feff}:e",
        "SELECT 1 AS x\u{feff}y, :a",
    ] {
        assert_eq!(lite(sql), [":a"], "{sql:?}");
    }
    assert!(lite("\u{feff}CREATE TABLE t(a DEFAULT :a)").is_empty());
}
