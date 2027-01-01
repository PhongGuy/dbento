//! Which queries can be wrapped, and the text they become.
use super::{AddToQueryError as Refused, add_to_query, adds_to_query};
use crate::{ColumnInfo, Engine, FilterTextError, Writes};

const HEAD: &str = "-- Column filters added by Dbento. The database compares here, so letter case, accents, spaces, dates and times follow its rules.\n";
pub(super) const ORDER_LOST: &str =
    "-- The query's own ORDER BY may not hold here; add one at the end if the order matters.\n";
const STORED: &str =
    "-- SQLite sorts every number before every text, also text that looks like a number.\n";

const NAMES: &str = "-- The column names are those of the run. If a table's columns changed since, add the filters again.\n";

fn level(word: &str) -> String {
    format!(
        "-- The inner {word} drops no rows: it makes the server finish your query before it filters.\n\
         -- Without it the query can be faster, but may give other rows.\n"
    )
}
fn int(engine: Engine, name: &str) -> ColumnInfo {
    if engine == Engine::Postgres {
        ColumnInfo::new(name, "int4", Some(23))
    } else {
        ColumnInfo::new(name, "INT", None)
    }
}
/// `sql` wrapped with `=5` on its one column `id`.
pub(super) fn wrap(engine: Engine, sql: &str) -> Result<String, Refused> {
    add_to_query(engine, sql, Writes::No, &[int(engine, "id")], &[(0, "=5")])
}

#[test]
fn each_engine_writes_its_own_level() {
    let body = "SELECT id FROM t";
    let want = |word: &str, clause: &str, cond: &str| {
        format!(
            "{HEAD}{}SELECT * FROM (SELECT * FROM (\n{body}\n) AS q {clause}) AS q\nWHERE {cond};",
            level(word)
        )
    };
    assert_eq!(
        wrap(Engine::Postgres, body).unwrap(),
        want("OFFSET", "OFFSET 0", "q.id = '5'")
    );
    assert_eq!(
        wrap(Engine::Sqlite, body).unwrap(),
        format!(
            "{HEAD}{}{NAMES}WITH q(id) AS (SELECT * FROM (\n{body}\n) AS q LIMIT -1)\n\
             SELECT * FROM q\nWHERE +q.id IN (5, '5');",
            level("LIMIT")
        )
    );
    assert_eq!(
        wrap(Engine::Mysql, body).unwrap(),
        want("LIMIT", "LIMIT 18446744073709551615", "q.`id` = 5")
    );
}

#[test]
fn every_other_engine_is_refused() {
    for engine in [
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Libsql,
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
    ] {
        assert!(!adds_to_query(engine));
        assert_eq!(wrap(engine, "SELECT 1 AS id"), Err(Refused::Engine));
    }
    for engine in [Engine::Postgres, Engine::Sqlite, Engine::Mysql] {
        assert!(adds_to_query(engine));
    }
}

#[test]
fn the_text_of_the_query_stays_as_written() {
    for (sql, body) in [
        ("SELECT id FROM t;", "SELECT id FROM t"),
        ("SELECT id FROM t ; ; ", "SELECT id FROM t"),
        (
            "SELECT id FROM t -- all of it",
            "SELECT id FROM t -- all of it",
        ),
        ("SELECT id FROM t; -- done", "SELECT id FROM t -- done"),
        ("/* a */ SELECT id\nFROM t", "/* a */ SELECT id\nFROM t"),
        (
            "(SELECT id FROM t) UNION (SELECT id FROM u)",
            "(SELECT id FROM t) UNION (SELECT id FROM u)",
        ),
        (
            "WITH a AS (SELECT 1 AS id) SELECT id FROM a",
            "WITH a AS (SELECT 1 AS id) SELECT id FROM a",
        ),
        (
            "SELECT id FROM t WHERE x = ';'",
            "SELECT id FROM t WHERE x = ';'",
        ),
    ] {
        for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
            let text = wrap(engine, sql).unwrap();
            assert!(
                text.contains(&format!("(SELECT * FROM (\n{body}\n) AS q ")),
                "{engine:?}: {text}"
            );
        }
    }
    let text = wrap(Engine::Postgres, "SELECT id FROM t WHERE a = $1").unwrap();
    assert!(text.contains("WHERE a = $1\n"));
}

#[test]
fn what_is_no_single_query_is_refused() {
    for (engine, sql) in [
        (Engine::Postgres, "SELECT 1; SELECT 2"),
        (Engine::Postgres, "EXPLAIN SELECT 1"),
        (Engine::Postgres, "SHOW work_mem"),
        (Engine::Sqlite, "PRAGMA table_info(t)"),
        (Engine::Mysql, "SHOW TABLES"),
        (Engine::Mysql, "TABLE t"),
        (Engine::Mysql, "VALUES ROW(1)"),
        (Engine::Sqlite, "TABLE t"),
        (Engine::Postgres, ""),
        (Engine::Postgres, "-- nothing"),
    ] {
        assert_eq!(
            wrap(engine, sql),
            Err(Refused::NotAQuery),
            "{engine:?}: {sql}"
        );
    }
    for (engine, sql) in [
        (Engine::Postgres, "VALUES (1)"),
        (Engine::Postgres, "TABLE t"),
        (Engine::Sqlite, "VALUES (1)"),
    ] {
        assert!(wrap(engine, sql).is_ok(), "{engine:?}: {sql}");
    }
}

#[test]
fn a_query_that_may_write_is_refused() {
    for writes in [Writes::Yes, Writes::Unknown] {
        let columns = [int(Engine::Postgres, "id")];
        let got = add_to_query(
            Engine::Postgres,
            "SELECT f() AS id",
            writes,
            &columns,
            &[(0, "=5")],
        );
        assert_eq!(got, Err(Refused::MayWrite));
    }
    for sql in [
        "SELECT id FROM t FOR UPDATE",
        "SELECT id FROM t for /* x */ share",
        "SELECT id FROM t LOCK IN SHARE MODE",
        "SELECT id FROM t INTO OUTFILE 'x'",
        "SELECT id INTO v FROM t",
        "SELECT NEXT VALUE FOR s AS id",
        "SELECT s.nextval AS id",
    ] {
        assert_eq!(wrap(Engine::Mysql, sql), Err(Refused::MayWrite), "{sql}");
    }
    assert!(
        wrap(
            Engine::Mysql,
            "SELECT id FROM t WHERE a = 'into' OR `into` = 1"
        )
        .is_ok()
    );
}

#[test]
fn a_query_read_differently_elsewhere_is_refused() {
    for sql in [
        "SELECT @a AS id",
        "SELECT @@version AS id",
        "SELECT id FROM t WHERE x = @a",
    ] {
        assert_eq!(
            wrap(Engine::Mysql, sql),
            Err(Refused::SessionVariable),
            "{sql}"
        );
    }
    assert!(wrap(Engine::Mysql, "SELECT id FROM t WHERE m = 'a@b.com'").is_ok());
    for (engine, sql) in [
        (Engine::Mysql, "SELECT id FROM t /*!80000 WHERE id = 5 */"),
        (Engine::Mysql, "SELECT id FROM t /*M! WHERE id = 5 */"),
        (Engine::Mysql, "SELECT id FROM t WHERE x = 'a\\'"),
        (Engine::Postgres, "SELECT id FROM t) AS q; --"),
        (Engine::Postgres, "SELECT id FROM t WHERE x = 'a"),
        (Engine::Sqlite, "SELECT id FROM t /* open"),
        (Engine::Sqlite, "SELECT id FROM t\0"),
    ] {
        let got = wrap(engine, sql);
        assert!(
            matches!(got, Err(Refused::Unreadable | Refused::NotAQuery)),
            "{engine:?} {sql:?}: {got:?}"
        );
    }
}

#[test]
fn names_decide_which_column_is_meant() {
    let ask = |engine, names: &[&str], filters: &[(usize, &str)]| {
        let columns: Vec<_> = names.iter().map(|n| int(engine, n)).collect();
        add_to_query(engine, "SELECT 1", Writes::No, &columns, filters)
    };
    let twice = |column: &str| {
        Err(Refused::Duplicate {
            column: column.to_owned(),
        })
    };
    use Engine::{Mysql, Postgres, Sqlite};
    assert_eq!(ask(Postgres, &["a", "a"], &[(1, "=5")]), twice("a"));
    assert!(ask(Postgres, &["a", "A"], &[(1, "=5")]).is_ok_and(|s| s.contains("q.\"A\" = '5'")));
    assert!(ask(Postgres, &["a", "a", "b"], &[(2, "=5")]).is_ok());
    assert_eq!(ask(Sqlite, &["a", "A"], &[(1, "=5")]), twice("A"));
    assert!(ask(Sqlite, &["a", "a", "b"], &[(2, "=5")]).is_ok());
    assert_eq!(ask(Sqlite, &["a", "a", "a:1"], &[(2, "=5")]), twice("a:1"));
    assert!(ask(Sqlite, &["a", "a:1"], &[(1, "=5")]).is_ok());
    assert_eq!(ask(Mysql, &["a", "A", "b"], &[(2, "=5")]), twice("A"));
    assert_eq!(ask(Postgres, &[""], &[(0, "=5")]), Err(Refused::NoName));
    assert_eq!(
        ask(Postgres, &["a"], &[(1, "=5")]),
        Err(Refused::UnknownColumn)
    );
    assert_eq!(ask(Postgres, &["a"], &[(0, "  ")]), Err(Refused::NoFilter));
    assert_eq!(ask(Postgres, &["a"], &[]), Err(Refused::NoFilter));
}

#[test]
fn a_hostile_name_stays_a_name() {
    for engine in [Engine::Postgres, Engine::Sqlite, Engine::Mysql] {
        for name in [
            "a\" OR 1=1 --",
            "a` OR 1=1 -- ",
            ") OR (1=1",
            "x'; DROP TABLE t; --",
        ] {
            let columns = [int(engine, name)];
            match add_to_query(engine, "SELECT 1", Writes::No, &columns, &[(0, "=5")]) {
                Ok(text) => assert_eq!(
                    crate::statement_count(engine, &text),
                    1,
                    "{engine:?}: {text}"
                ),
                Err(e) => assert_eq!(e, Refused::Unreadable, "{engine:?}: {name}"),
            }
        }
    }
}

#[test]
fn filters_join_with_and_and_a_refusal_names_its_column() {
    let columns = [
        int(Engine::Postgres, "id"),
        ColumnInfo::new("name", "text", Some(25)),
    ];
    let ask = |filters: &[(usize, &str)]| {
        add_to_query(Engine::Postgres, "SELECT 1", Writes::No, &columns, filters)
    };
    let text = ask(&[(0, ">=5"), (1, "ab")]).unwrap();
    assert!(
        text.ends_with("WHERE q.id >= '5'\nAND q.name ILIKE '%ab%' ESCAPE '!';"),
        "{text}"
    );
    let e = ask(&[(1, "ab"), (0, "abc")]).unwrap_err();
    assert_eq!(
        e,
        Refused::Column {
            column: "id".to_owned(),
            reason: FilterTextError::NotANumber
        }
    );
    assert!(e.to_string().starts_with("the filter on id: "));
    let float = [ColumnInfo::new("f", "FLOAT", None)];
    let e = add_to_query(Engine::Mysql, "SELECT 1", Writes::No, &float, &[(0, "0.1")]).unwrap_err();
    assert_eq!(
        e,
        Refused::Rounded {
            column: "f".to_owned()
        }
    );
    assert_eq!(
        e.to_string(),
        "the server shows the FLOAT f rounded; compare it in the query"
    );
}

#[test]
fn a_double_or_float_anywhere_in_a_mysql_result_warns_of_very_large_numbers() {
    let text = |engine, ty: &str| {
        let columns = [int(engine, "id"), ColumnInfo::new("r", ty, None)];
        let sql = "SELECT id, r FROM t ORDER BY abs(id)";
        add_to_query(engine, sql, Writes::No, &columns, &[(0, "=5")]).unwrap()
    };
    let warning = "-- MariaDB may turn a computed number of 1e17 or more into 1e17 here (below zero, -1e17).\n";
    for ty in ["DOUBLE", "DOUBLE UNSIGNED", "FLOAT", "FLOAT UNSIGNED"] {
        let start = format!("{HEAD}{}{warning}{ORDER_LOST}SELECT", level("LIMIT"));
        let got = text(Engine::Mysql, ty);
        assert!(got.starts_with(&start), "{ty}: {got}");
    }
    for (engine, ty) in [
        (Engine::Mysql, "DECIMAL"),
        (Engine::Postgres, "DOUBLE"),
        (Engine::Postgres, "FLOAT"),
        (Engine::Sqlite, "DOUBLE"),
    ] {
        let got = text(engine, ty);
        assert!(!got.contains("MariaDB"), "{engine:?} {ty}: {got}");
    }
}

#[test]
fn comment_lines_say_what_may_surprise() {
    let columns = [ColumnInfo::new("n", "", None)];
    let ask = |sql: &str, text: &str| {
        add_to_query(Engine::Sqlite, sql, Writes::No, &columns, &[(0, text)]).unwrap()
    };
    let start = format!("{HEAD}{}{NAMES}", level("LIMIT"));
    assert!(ask("SELECT 1 AS n", ">5").starts_with(&format!("{start}{STORED}WITH")));
    assert!(ask("SELECT 1 AS n", "=5").starts_with(&format!("{start}WITH")));
    let both = ask("SELECT n FROM t ORDER BY abs(n)", ">5");
    assert!(
        both.starts_with(&format!("{start}{STORED}{ORDER_LOST}WITH")),
        "{both}"
    );
}

#[test]
fn a_wrapped_query_can_be_wrapped_again() {
    for engine in [Engine::Postgres, Engine::Sqlite, Engine::Mysql] {
        let mut sql = "SELECT id FROM t".to_owned();
        for _ in 0..3 {
            sql = wrap(engine, &sql).unwrap();
        }
        assert_eq!(sql.matches("Column filters added by Dbento").count(), 3);
    }
}

#[test]
fn a_control_character_outside_quotes_and_comments_is_refused() {
    for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
        for c in (1..0x20u8).chain([0x7f]).map(char::from) {
            let got = |sql: String| wrap(engine, &sql);
            let bare = got(format!("SELECT id FROM t WHERE id{c}= 1"));
            if matches!(c, '\t' | '\n' | '\r') {
                assert!(bare.is_ok(), "{engine:?} {c:?}: {bare:?}");
            } else {
                assert_eq!(bare, Err(Refused::Unreadable), "{engine:?} {c:?}");
            }
            let quoted = got(format!("SELECT id FROM t /* {c} */ WHERE a = '{c}'"));
            assert!(quoted.is_ok(), "{engine:?} {c:?}: {quoted:?}");
        }
        let spaces = wrap(engine, "SELECT id \x0c FROM t");
        assert_eq!(spaces, Err(Refused::Unreadable), "{engine:?}");
    }
    let hidden = wrap(Engine::Mysql, "SELECT id FROM t FOR\x0bUPDATE");
    assert_eq!(hidden, Err(Refused::Unreadable));
}

#[test]
fn a_mysql_number_with_an_unfinished_exponent_is_refused() {
    for sql in [
        "SELECT 1.e-- 3 AS id FROM t FOR UPDATE",
        "SELECT 1.E-- 3 AS id FROM t",
        "SELECT 1.5e-- 3 AS id FROM t",
    ] {
        assert_eq!(wrap(Engine::Mysql, sql), Err(Refused::Unreadable), "{sql}");
    }
    for sql in [
        "SELECT 1.e3 AS id",
        "SELECT 1.5e-3 AS id",
        "SELECT 1t.name AS id FROM 1t",
    ] {
        assert!(wrap(Engine::Mysql, sql).is_ok(), "{sql}");
    }
}

#[test]
fn a_call_that_moves_a_sequence_is_refused() {
    for engine in [Engine::Postgres, Engine::Mysql] {
        for sql in [
            "SELECT nextval('s') AS id",
            "SELECT NEXTVAL (s) AS id",
            "SELECT setval/* x */('s', 5) AS id",
            "SELECT \"nextval\"('s') AS id",
            "SELECT pg_catalog.SetVal('s', 5) AS id",
        ] {
            assert_eq!(
                wrap(engine, sql),
                Err(Refused::MayWrite),
                "{engine:?}: {sql}"
            );
        }
        assert!(
            wrap(engine, "SELECT nextval AS id, (setval) FROM t").is_ok(),
            "{engine:?}"
        );
        assert!(
            wrap(engine, "SELECT 'nextval(1)' AS id").is_ok(),
            "{engine:?}"
        );
    }
    assert_eq!(
        wrap(Engine::Mysql, "SELECT `setval`(s, 1) AS id"),
        Err(Refused::MayWrite)
    );
}

#[test]
fn a_bracketed_name_that_hides_a_lock_is_never_classified_as_a_read() {
    for sql in [
        "SELECT 1 AS [a#b] FROM t FOR UPDATE",
        "SELECT id AS [a-- b] FROM t FOR UPDATE",
        "SELECT [a#b] FROM t INTO OUTFILE 'x'",
    ] {
        let writes = crate::classify::mysql_classification(sql).writes;
        assert_ne!(writes, Writes::No, "{sql}");
        let columns = [int(Engine::Mysql, "id")];
        let got = add_to_query(Engine::Mysql, sql, writes, &columns, &[(0, "=5")]);
        assert_eq!(got, Err(Refused::MayWrite), "{sql}");
    }
}

#[test]
fn a_bracket_a_mariadb_mode_reads_as_a_quote_is_refused() {
    for sql in [
        "SELECT 1 AS [a#b] FROM t FOR UPDATE",
        "SELECT 1 AS [a-- b] FROM t FOR UPDATE",
        "SELECT 1 AS [id] FROM t",
        "SELECT 1 AS id FROM t WHERE a] = 1",
    ] {
        assert_eq!(wrap(Engine::Mysql, sql), Err(Refused::Unreadable), "{sql}");
    }
    for sql in [
        "SELECT '[a#b]' AS id, \"[\" FROM t",
        "SELECT `[a#b]` AS id FROM t",
        "SELECT id /* [a#b] */ FROM t # [",
    ] {
        assert!(wrap(Engine::Mysql, sql).is_ok(), "{sql}");
    }
    assert!(wrap(Engine::Postgres, "SELECT a[1] AS id FROM t").is_ok());
    assert!(wrap(Engine::Sqlite, "SELECT a AS [id] FROM t").is_ok());
}

#[test]
fn a_mysql_number_that_runs_into_an_unfinished_exponent_is_refused() {
    for sql in [
        "SELECT 1e1.5e-- 3 AS id FROM t FOR UPDATE",
        "SELECT 1e1.e-- 3 AS id FROM t FOR UPDATE",
        "SELECT 1E1.5E-- 3 AS id FROM t",
    ] {
        assert_eq!(wrap(Engine::Mysql, sql), Err(Refused::Unreadable), "{sql}");
    }
    for sql in ["SELECT 1t.name AS id FROM 1t", "SELECT 1e1.5e3 AS id"] {
        assert!(wrap(Engine::Mysql, sql).is_ok(), "{sql}");
    }
}

// The server would apply the variable to the new outermost SELECT, after the filter.
#[test]
fn a_mysql_hint_that_sets_a_variable_is_refused() {
    for sql in [
        "SELECT /*+ SET_VAR(sql_select_limit=1) */ id FROM t",
        "SELECT /*+ set_var(sql_select_limit = 1) */ id FROM t",
        "SELECT /*+ MAX_EXECUTION_TIME(1000)  Set_Var ( sql_select_limit=1 ) */ id FROM t",
    ] {
        assert_eq!(wrap(Engine::Mysql, sql), Err(Refused::Unreadable), "{sql}");
        for engine in [Engine::Postgres, Engine::Sqlite] {
            assert!(wrap(engine, sql).is_ok(), "{engine:?} {sql}");
        }
    }
    for sql in [
        "SELECT /*+ MAX_EXECUTION_TIME(1000) */ id FROM t",
        "SELECT id /* no SET_VAR(x=1) here */ FROM t",
        "SELECT id FROM t WHERE a = '/*+ SET_VAR(x=1) */'",
    ] {
        assert!(wrap(Engine::Mysql, sql).is_ok(), "{sql}");
    }
}

#[test]
fn the_name_two_columns_share_stands_in_quotes() {
    let why = Refused::Duplicate {
        column: "name".into(),
    };
    assert_eq!(
        why.to_string(),
        "two columns are named \"name\"; give one another name with AS"
    );
}
