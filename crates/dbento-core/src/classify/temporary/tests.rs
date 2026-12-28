use super::makes_only_temporary;
use crate::Engine;

/// Checks that `engine` names what each of `made` makes, also with comments and odd spaces before
/// and between its words, and nothing for each of `asks`.
fn check(engine: Engine, made: &[(&str, &str)], asks: &[&str]) {
    for &(sql, what) in made {
        let spread = format!("/* c */ -- d\n\t{}", sql.replacen(' ', " /* e */\n ", 3));
        let ended = format!("{sql} ;");
        for text in [sql.to_owned(), spread, ended, sql.to_lowercase()] {
            let got = makes_only_temporary(engine, &text);
            assert_eq!(got, Some(what), "{engine:?} {text:?}");
        }
    }
    let never = [
        "",
        "-- CREATE TEMP TABLE t(a INT)",
        "SELECT 1",
        "CREATE TABLE t(a INT)",
        "CREATE TABLE temp(a INT)",
        "CREATE TABLE temporary(a INT)",
        "CREATE VIEW v AS SELECT 1",
        "DROP TABLE t",
        "EXPLAIN CREATE TEMPORARY TABLE t(a INT)",
        "INSERT INTO t VALUES ('CREATE TEMPORARY TABLE t(a INT)')",
        "CREATE TEMPORARY TABLE t(a INT); DELETE FROM u",
        "CREATE TEMPORARY TABLE t(a INT);; DELETE FROM u",
        "DELETE FROM u; CREATE TEMPORARY TABLE t(a INT)",
        "CREATE TEMPORARY TABLE t AS SELECT f()",
        "CREATE TEMPORARY TABLE t AS SELECT * FROM u",
        "CREATE TEMPORARY TABLE t(a INT) AS SELECT f()",
    ];
    for sql in never.iter().chain(asks) {
        let got = makes_only_temporary(engine, sql);
        assert_eq!(got, None, "{engine:?} {sql:?}");
    }
}

#[test]
fn postgres_names_temporary_tables_views_and_sequences() {
    let (table, view, sequence) = (
        "CREATE TEMP TABLE",
        "CREATE TEMP VIEW",
        "CREATE TEMP SEQUENCE",
    );
    check(
        Engine::Postgres,
        &[
            ("CREATE TEMP TABLE t(a int)", table),
            ("CREATE TEMPORARY TABLE IF NOT EXISTS t(a int)", table),
            ("CREATE LOCAL TEMP TABLE t(a int) ON COMMIT DROP", table),
            ("CREATE TABLE pg_temp.t(a int)", table),
            (
                "CREATE TEMP TABLE t(a int DEFAULT f(), CHECK (a > 0))",
                table,
            ),
            ("CREATE TEMP TABLE t(a serial PRIMARY KEY)", table),
            ("CREATE TEMP TABLE t(LIKE u)", table),
            ("CREATE TEMP VIEW v AS SELECT f()", view),
            ("CREATE OR REPLACE TEMPORARY VIEW v AS SELECT 1", view),
            ("CREATE VIEW pg_temp.v AS SELECT 1", view),
            ("CREATE TEMP SEQUENCE s", sequence),
            ("CREATE SEQUENCE pg_temp.s START 5", sequence),
        ],
        &[
            "CREATE TEMP TABLE t AS WITH d AS (DELETE FROM u RETURNING a) SELECT a FROM d",
            "CREATE TEMP TABLE t AS TABLE u",
            "CREATE TEMP TABLE t AS EXECUTE p",
            "SELECT * INTO TEMP t FROM u",
            "CREATE TEMP TABLE t(a int) INHERITS (u)",
            "CREATE TEMP TABLE t PARTITION OF u DEFAULT",
            // Making these plans their expressions, which can call an immutable function.
            "CREATE TEMP TABLE t(a int) PARTITION BY RANGE ((a + f(1)))",
            "CREATE TEMP TABLE t(a int, b int GENERATED ALWAYS AS (f(1)) STORED)",
            "CREATE TEMP TABLE t(a int, EXCLUDE USING btree ((f(1)) WITH =))",
            "CREATE TEMP TABLE t(LIKE u INCLUDING ALL)",
            // Where a backslash escapes, the first string ends later and column c is generated.
            "CREATE TEMP TABLE t(a text DEFAULT '\\', b text DEFAULT ', \
             c int GENERATED ALWAYS AS (f(1)) STORED) --')",
            "CREATE TABLE \"PG_TEMP\".t(a int)",
            "CREATE TABLE pg_temp_3.t(a int)",
            "CREATE TABLE \"TEMP\"(a int)",
            "CREATE UNLOGGED TABLE t(a int)",
            "CREATE FUNCTION pg_temp.f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE TYPE pg_temp.e AS ENUM ('a')",
            "CREATE INDEX i ON pg_temp.t(a)",
            "CREATE SCHEMA s CREATE TABLE t(a int)",
            "CREATE TEMP TABLE t(a int",
        ],
    );
}

#[test]
fn sqlite_and_libsql_name_temporary_tables_views_and_triggers() {
    let (table, view, trigger) = (
        "CREATE TEMP TABLE",
        "CREATE TEMP VIEW",
        "CREATE TEMP TRIGGER",
    );
    for engine in [Engine::Sqlite, Engine::Libsql] {
        check(
            engine,
            &[
                ("CREATE TEMP TABLE t(a)", table),
                (
                    "CREATE TEMPORARY TABLE IF NOT EXISTS t(a INT, b TEXT) STRICT",
                    table,
                ),
                ("CREATE TEMP TABLE t(a DEFAULT (f()), CHECK (a > 0))", table),
                ("CREATE TABLE temp.t(a)", table),
                ("CREATE TEMP VIEW v AS SELECT f()", view),
                ("CREATE VIEW temp.v AS SELECT 1", view),
                (
                    "CREATE TEMP TRIGGER g AFTER INSERT ON main.t BEGIN DELETE FROM t; END",
                    trigger,
                ),
                (
                    "CREATE TRIGGER temp.g AFTER INSERT ON t BEGIN SELECT 1; END",
                    trigger,
                ),
            ],
            &[
                "CREATE TABLE temp.t AS SELECT f()",
                "CREATE TABLE \"TEMP\"(a)",
                "CREATE TABLE main.t(a)",
                "CREATE TEMP TABLE main.t(a)",
                "CREATE VIRTUAL TABLE temp.t USING fts5(a)",
                "CREATE INDEX temp.i ON t(a)",
                "CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END",
                "EXPLAIN QUERY PLAN CREATE TEMP TABLE t(a)",
                "CREATE TEMP TABLE t(a",
            ],
        );
    }
    let marked = "\u{feff}CREATE TEMP TABLE t(a) /* open";
    assert_eq!(makes_only_temporary(Engine::Sqlite, marked), Some(table));
}

#[test]
fn duckdb_names_temporary_tables_and_sequences_but_nothing_that_binds_a_query() {
    let table = "CREATE TEMP TABLE";
    check(
        Engine::Duckdb,
        &[
            ("CREATE TEMP TABLE t(a INTEGER)", table),
            (
                "CREATE OR REPLACE TEMPORARY TABLE t(a DECIMAL(10, 2))",
                table,
            ),
            ("CREATE TEMP TABLE IF NOT EXISTS \"a.b\"(a INTEGER)", table),
            ("CREATE TEMP SEQUENCE s START 5", "CREATE TEMP SEQUENCE"),
        ],
        &[
            "CREATE TEMP TABLE t(a) AS SELECT f()",
            "CREATE TEMP TABLE t AS FROM u",
            "CREATE TEMP TABLE t(a ENUM (SELECT b FROM u))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (FROM u))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (UNPIVOT u ON b))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (PIVOT_WIDER u ON b))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (SUMMARIZE u))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (DESCRIBE u))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (SHOW u))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (PIVOT_LONGER u ON b))",
            "CREATE TEMP TABLE t(a INTEGER DEFAULT (DESC u))",
            "CREATE TEMP TABLE t(a INTEGER) x",
            "CREATE TEMP TABLE t(a INTEGER",
            "CREATE TEMP TABLE t(a VARCHAR DEFAULT ')",
            "CREATE TEMP TABLE main.t(a INTEGER)",
            "CREATE TEMP SEQUENCE main.s",
            // Making these binds what they hold, and that runs the arguments of a table function.
            "CREATE TEMP VIEW v AS SELECT * FROM range(setval('app.main.s', 1000))",
            "CREATE TEMP VIEW v AS SELECT a FROM t",
            "CREATE TEMP MACRO m() AS TABLE SELECT * FROM range(nextval('app.main.s'))",
            "CREATE TEMP MACRO m(x) AS x + 1",
            "CREATE TEMP FUNCTION m(x) AS x + 1",
            "CREATE TABLE temp.t(a INTEGER)",
            "CREATE \"TEMP\" TABLE t(a INTEGER)",
            "CREATE TABLE \"TEMP\"(a INTEGER)",
            "CREATE TEMP TYPE e AS ENUM (SELECT b FROM u)",
            "CREATE TEMPORARY SECRET s (TYPE s3)",
            "CREATE SECRET s (TYPE s3)",
        ],
    );
    for sql in [
        "\u{a0}CREATE\u{a0}TEMP TABLE t(a INTEGER)",
        "; ;CREATE TEMP TABLE t(a INTEGER);",
        "/* a /* b */ c */ CREATE TEMP TABLE t(a INTEGER)",
    ] {
        assert_eq!(
            makes_only_temporary(Engine::Duckdb, sql),
            Some(table),
            "{sql:?}"
        );
    }
}

#[test]
fn mysql_names_only_temporary_tables_that_no_query_can_fill() {
    let table = "CREATE TEMPORARY TABLE";
    check(
        Engine::Mysql,
        &[
            ("CREATE TEMPORARY TABLE t (a INT)", table),
            ("CREATE OR REPLACE TEMPORARY TABLE t (a INT)", table),
            (
                "CREATE TEMPORARY TABLE IF NOT EXISTS d.t (a INT DEFAULT 7)",
                table,
            ),
            (
                "CREATE TEMPORARY TABLE t (`select` INT, `;` INT) COMMENT 'as select; 1'",
                table,
            ),
            (
                "CREATE TEMPORARY TABLE t (selected INT, table_id INT)",
                table,
            ),
            ("CREATE TEMPORARY TABLE temp_table (total_value INT)", table),
        ],
        &[
            "CREATE TEMPORARY TABLE t SELECT f()",
            "CREATE TEMPORARY TABLE t (SELECT f())",
            "CREATE TEMPORARY TABLE t (a INT) REPLACE SELECT f()",
            "CREATE TEMPORARY TABLE t (a INT) /*! SELECT f() */",
            "CREATE TEMPORARY TABLE t (a INT) /*M! SELECT f() */",
            "CREATE /*! TEMPORARY */ TABLE t (a INT)",
            "CREATE /* TEMPORARY */ TABLE t (a INT)",
            // The server ends a number at its last digit here, so the query starts right after it.
            "CREATE TEMPORARY TABLE t (a INT) AUTO_INCREMENT=1.0SELECT f()",
            "CREATE TEMPORARY TABLE t (a INT) AUTO_INCREMENT=1.e5SELECT f()",
            "CREATE TEMPORARY TABLE t (a INT) TABLE u",
            "CREATE TEMPORARY TABLE t (a INT) VALUES ROW(f())",
            "CREATE TEMPORARY TABLE t WITH c AS (TABLE u) TABLE c",
            "CREATE TEMPORARY TABLE t (a INT DEFAULT (NEXT VALUE FOR s))",
            "CREATE TEMPORARY TABLE t (a INT) COMMENT 'a\\' SELECT f() -- '",
            "CREATE TEMPORARY TABLE t (a INT) ENGINE=FEDERATED CONNECTION='c'",
            "CREATE TEMPORARY TABLE t (a INT) DATA DIRECTORY='/d'",
            // The copy takes the engine of the original, which may keep its data elsewhere.
            "CREATE TEMPORARY TABLE t LIKE u",
            "CREATE TEMPORARY SEQUENCE s",
            "CREATE GLOBAL TEMPORARY TABLE t (a INT)",
            "CREATE `TEMPORARY` TABLE t (a INT)",
            "CREATE TEMP TABLE t (a INT)",
            "CREATE TABLE `TEMPORARY` (a INT)",
        ],
    );
}

#[test]
fn sql_server_names_only_a_local_temporary_table_that_ends_the_batch() {
    let table = "CREATE TABLE with a # name";
    check(
        Engine::Mssql,
        &[
            ("CREATE TABLE #t (a int)", table),
            (
                "CREATE TABLE #t (a decimal(10, 2) DEFAULT (dbo.f()), CHECK (a > 0))",
                table,
            ),
            (
                "CREATE TABLE #t (a nvarchar(9) DEFAULT N')', [)] int)",
                table,
            ),
        ],
        &[
            "CREATE TABLE #t (a int) DELETE FROM t",
            "CREATE TABLE #t (a int); DELETE FROM t",
            "CREATE TABLE #t (a int)) DELETE FROM t",
            "CREATE TABLE #t (a int) ON [PRIMARY]",
            "CREATE TABLE #t (a int",
            "CREATE TABLE #t (a int DEFAULT ')",
            "CREATE TABLE ##t (a int)",
            "CREATE TABLE tempdb..#t (a int)",
            "CREATE TABLE tempdb..t (a int)",
            "CREATE TABLE [#t] (a int)",
            "CREATE TABLE t# (a int)",
            "SELECT * INTO #t FROM u",
            "CREATE PROCEDURE #p AS SELECT 1",
        ],
    );
}

#[test]
fn no_other_engine_names_any() {
    for engine in [
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
    ] {
        for sql in [
            "CREATE TEMPORARY TABLE t (a INT)",
            "CREATE TABLE #t (a int)",
        ] {
            assert_eq!(makes_only_temporary(engine, sql), None, "{engine:?} {sql}");
        }
    }
}
