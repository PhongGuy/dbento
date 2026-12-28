use super::{WriteQuestion, unasked_note, write_question};
use crate::Engine;
use crate::classify::pg_classification;
use crate::session::{Classification, Unguarded, Writes};

fn pg(sql: &str) -> Option<WriteQuestion> {
    write_question(
        Engine::Postgres,
        sql,
        &pg_classification(sql).classification,
    )
}

fn literal(writes: Writes) -> Classification {
    Classification {
        writes,
        unguarded: Vec::new(),
        transaction_control: false,
        categories: Vec::new(),
        implicit_commit: false,
        session_only: false,
    }
}

/// The label for `src` with its real Mongo classification.
#[cfg(feature = "mongodb")]
fn mongo(src: &str) -> Option<String> {
    let mut all = crate::mongo::parse::parse_script(src);
    let s = all
        .remove(0)
        .unwrap_or_else(|e| panic!("{src}: {}", e.message));
    let c = crate::mongo::classify::mongo_classification(&s.op);
    write_question(Engine::Mongodb, src, &c).map(|q| q.label)
}

fn partiql(text: &str) -> Option<WriteQuestion> {
    let mut all = crate::dynamo::statement::parse_script(text);
    let c = crate::dynamo::classify::partiql_classification(&all.remove(0).unwrap());
    write_question(Engine::Dynamodb, text, &c)
}

#[test]
fn postgres_reads_ask_nothing_and_writes_name_their_keyword() {
    assert_eq!(pg("SELECT 1"), None);
    assert_eq!(
        pg("update t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        pg("-- why\n/* c */ DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
}

#[test]
fn a_delete_inside_a_cte_asks_as_a_statement() {
    assert_eq!(
        pg("WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone"),
        Some(WriteQuestion::new("statement", false))
    );
}

#[test]
fn an_unparseable_statement_asks_as_unreadable() {
    assert!(pg("UPDAT t SET x = 1").unwrap().unreadable);
}

#[cfg(feature = "mongodb")]
#[test]
fn mongo_names_the_method_its_parser_finds() {
    assert_eq!(
        mongo("db.users.insertOne({name: 'a'})").as_deref(),
        Some("insertOne")
    );
    // A parenthesis inside a string and a trailing comment do not move the label.
    assert_eq!(
        mongo("db.t.insertOne({a: 'x(y'}); // note").as_deref(),
        Some("insertOne")
    );
    assert_eq!(
        mongo("db.getCollection('a').b.deleteOne({x: 1})").as_deref(),
        Some("deleteOne")
    );
    assert_eq!(
        mongo("db.getSiblingDB('admin').runCommand({drop: 't'})").as_deref(),
        Some("runCommand")
    );
    assert_eq!(mongo("db.users.find({name: 'a'})"), None);
}

#[cfg(feature = "mongodb")]
#[test]
fn a_mongo_modifier_chain_labels_its_method_not_the_last_call() {
    // Only `find` takes modifiers and it reads, so the classification is forced to Yes to
    // see the label the chain would get.
    let src = "db.t.find({a: 'x(y'}).sort({a: 1}).limit(1)";
    assert_eq!(
        write_question(Engine::Mongodb, src, &literal(Writes::Yes)),
        Some(WriteQuestion::new("find", false))
    );
}

#[test]
fn an_unparseable_mongo_statement_asks_as_unreadable() {
    assert_eq!(
        write_question(
            Engine::Mongodb,
            "db.t.insertOne(",
            &literal(Writes::Unknown)
        ),
        Some(WriteQuestion::new("statement", true))
    );
}

#[test]
fn redis_names_the_command_and_unknown_commands_ask() {
    assert_eq!(
        write_question(Engine::Redis, "  set k v", &literal(Writes::Yes)),
        Some(WriteQuestion::new("SET", false))
    );
    assert!(
        write_question(Engine::Redis, "frob k", &literal(Writes::Unknown))
            .unwrap()
            .unreadable
    );
    assert_eq!(
        write_question(Engine::Redis, "get k", &literal(Writes::No)),
        None
    );
}

#[test]
fn partiql_writes_ask_and_selects_do_not() {
    assert_eq!(
        partiql("INSERT INTO t VALUE {'pk': 'a'}"),
        Some(WriteQuestion::new("INSERT", false))
    );
    assert_eq!(partiql("SELECT * FROM t"), None);
}

#[test]
fn s3_never_asks() {
    assert_eq!(
        write_question(Engine::S3, "s3://b/k", &literal(Writes::No)),
        None
    );
}

fn mysql(sql: &str) -> Option<WriteQuestion> {
    write_question(
        Engine::Mysql,
        sql,
        &crate::classify::mysql_classification(sql),
    )
}

#[test]
fn mysql_skips_hash_comments_to_name_the_write() {
    assert_eq!(
        mysql("# cleanup\nDELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        mysql("-- why\n# and why\nupdate t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
}

#[test]
fn a_delete_inside_set_statement_is_asked_about_as_one_without_where() {
    let class = crate::classify::mysql_classification(
        "SET STATEMENT max_statement_time=5 FOR DELETE FROM t",
    );
    assert_eq!(class.unguarded, [Unguarded::DeleteWithoutWhere]);
    let asked = mysql("SET STATEMENT max_statement_time=5 FOR DELETE FROM t WHERE a = 1");
    assert_eq!(asked, Some(WriteQuestion::new("statement", false)));
}

#[test]
fn an_explained_write_names_the_write_it_runs() {
    assert_eq!(
        pg("EXPLAIN ANALYZE DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        pg("explain (analyze, format json) /* c */ update t set x = 1 where id = 2"),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        mysql("# go\nEXPLAIN ANALYZE FORMAT=TREE INSERT INTO t VALUES (1)"),
        Some(WriteQuestion::new("INSERT", false))
    );
    // A WITH hides what its body does, and EXPLAIN alone names nothing it wraps.
    assert_eq!(
        write_question(
            Engine::Postgres,
            "EXPLAIN ANALYZE WITH g AS (DELETE FROM t RETURNING *) SELECT * FROM g",
            &literal(Writes::Yes)
        ),
        Some(WriteQuestion::new("statement", false))
    );
    assert_eq!(
        write_question(Engine::Mysql, "EXPLAIN t", &literal(Writes::Unknown)),
        Some(WriteQuestion::new("EXPLAIN", true))
    );
}

#[test]
fn a_mariadb_analyze_names_the_statement_it_runs() {
    let ask = |engine, sql| write_question(engine, sql, &literal(Writes::Yes));
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE DELETE FROM t WHERE id = 1"),
        Some(WriteQuestion::new("DELETE", false))
    );
    assert_eq!(
        ask(
            Engine::Mysql,
            "# go\nanalyze update t set x = 1 where id = 2"
        ),
        Some(WriteQuestion::new("UPDATE", false))
    );
    assert_eq!(
        ask(
            Engine::Mysql,
            "ANALYZE FORMAT=JSON DELETE FROM t WHERE id = 1"
        ),
        Some(WriteQuestion::new("DELETE", false))
    );
    // ANALYZE TABLE gathers statistics, and Postgres's bare ANALYZE is that command too.
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE TABLE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Mysql, "ANALYZE NO_WRITE_TO_BINLOG TABLE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Postgres, "ANALYZE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
    assert_eq!(
        ask(Engine::Postgres, "ANALYZE VERBOSE t"),
        Some(WriteQuestion::new("ANALYZE", false))
    );
}

fn mssql(sql: &str) -> Option<WriteQuestion> {
    write_question(
        Engine::Mssql,
        sql,
        &crate::classify::mssql::mssql_classification(sql),
    )
}

#[test]
fn postgres_transaction_control_and_session_settings_ask_nothing() {
    for sql in [
        "BEGIN",
        "begin isolation level serializable",
        "START TRANSACTION READ WRITE",
        "COMMIT",
        "END",
        "ROLLBACK",
        "ABORT",
        "SAVEPOINT s",
        "RELEASE SAVEPOINT s",
        "ROLLBACK TO SAVEPOINT s",
        "-- go\nSET search_path = app, public",
        "SET LOCAL statement_timeout = '5s'",
        "SET TIME ZONE 'UTC'",
        "RESET ALL",
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        "SET ROLE app_writer",
        "BEGIN; SET LOCAL lock_timeout = '1s'",
    ] {
        assert_eq!(pg(sql), None, "{sql}");
    }
}

#[test]
fn postgres_still_asks_when_a_control_statement_shares_a_unit_with_a_write() {
    for sql in [
        "BEGIN; DELETE FROM t WHERE id = 1",
        "SET x.y = 1; UPDATE t SET a = 1 WHERE id = 2",
        "COMMIT PREPARED 'tx'",
        "ROLLBACK PREPARED 'tx'",
        "PREPARE TRANSACTION 'tx'",
        "ALTER SYSTEM SET work_mem = '64MB'",
        "DISCARD ALL",
        "CREATE TABLE t (id int)",
    ] {
        assert!(pg(sql).is_some(), "{sql}");
    }
}

#[test]
fn mysql_transaction_control_and_session_settings_ask_nothing() {
    for sql in [
        "BEGIN",
        "START TRANSACTION",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT s",
        "RELEASE SAVEPOINT s",
        "ROLLBACK TO SAVEPOINT s",
        "# go\nSET autocommit = 0",
        "SET SESSION sql_mode = 'STRICT_ALL_TABLES'",
        "SET @a = 1, @b = 'x'",
        "SET NAMES utf8mb4",
        "SET time_zone = '+00:00'",
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
        "SET SESSION TRANSACTION READ WRITE",
        "SET foreign_key_checks = OFF",
    ] {
        assert_eq!(mysql(sql), None, "{sql}");
    }
}

#[test]
fn mysql_still_asks_for_server_wide_settings_and_settings_that_run_code() {
    for sql in [
        "SET GLOBAL max_connections = 500",
        "SET PERSIST max_connections = 500",
        "SET PERSIST_ONLY max_connections = 500",
        "SET @@global.max_connections = 500",
        "SET @@persist.max_connections = 500",
        "SET GLOBAL TRANSACTION ISOLATION LEVEL SERIALIZABLE",
        "SET @a = f()",
        "SET @a = (SELECT x FROM t)",
        "/*!80000 SET GLOBAL max_connections = 500*/",
        "BEGIN; DELETE FROM t WHERE id = 1",
        "LOCK TABLES t WRITE",
        "XA START 'x'",
        "SET PASSWORD = 'x'",
        "SET PASSWORD FOR app = 'x'",
    ] {
        assert!(mysql(sql).is_some(), "{sql}");
    }
}

#[test]
fn sql_server_transaction_control_and_session_settings_ask_nothing() {
    for sql in [
        "BEGIN TRANSACTION",
        "BEGIN TRAN",
        "COMMIT",
        "COMMIT TRANSACTION",
        "ROLLBACK",
        "SET NOCOUNT ON",
        "SET XACT_ABORT ON",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
    ] {
        assert_eq!(mssql(sql), None, "{sql}");
    }
}

#[test]
fn sql_server_still_asks_for_blocks_variables_and_unread_batches() {
    for sql in [
        "BEGIN UPDATE t SET a = 1 WHERE id = 1 END",
        "BEGIN TRANSACTION; UPDATE t SET a = 1 WHERE id = 1",
        "SET NOCOUNT ON; DELETE FROM t WHERE id = 1",
        "frobnicate everything",
    ] {
        assert!(mssql(sql).is_some(), "{sql}");
    }
}

/// The label for `sql` on DuckDB when it writes.
fn duck_label(sql: &str) -> String {
    write_question(Engine::Duckdb, sql, &literal(Writes::Yes))
        .unwrap()
        .label
}

#[test]
fn a_duckdb_statement_is_named_only_by_a_word_duckdb_reads_first() {
    for (sql, label) in [
        ("delete FROM t", "DELETE"),
        ("-- c\n/* c */ UPDATE t SET a = 1", "UPDATE"),
        ("EXPLAIN ANALYZE DELETE FROM t", "DELETE"),
        ("WITH x AS (SELECT 1) DELETE FROM t", "statement"),
        // The keyword is looked for after the first `*/`, where DuckDB nests the comment.
        ("/* /* */ SELECT */ DELETE FROM t", "statement"),
        ("\u{feff}DELETE FROM t", "statement"),
        ("DELETE\u{a0}FROM t", "DELETE"),
    ] {
        assert_eq!(duck_label(sql), label, "{sql:?}");
    }
}

/// These engines end a `--` comment at a carriage return, so they read the word behind it first,
/// also in a text they then refuse.
#[test]
fn a_word_behind_a_carriage_return_names_the_statement_where_it_ends_the_comment() {
    use Engine::*;
    for (engine, sql) in [
        (Duckdb, "-- SELECT\rDELETE FROM t\nWHERE true"),
        (Duckdb, "-- c\rDELETE FROM t\nSELECT"),
        (Postgres, "-- c\rDELETE FROM t WHERE true\nSELECT 1"),
        (Postgres, "-- x\rDELETE FROM t WHERE a = 1"),
        (Postgres, "-- x\rDELETE FROM t WHERE a = 1\nINSERT"),
    ] {
        assert_eq!(label(engine, sql), "DELETE", "{engine:?} {sql:?}");
    }
    for engine in [Sqlite, Libsql, Mysql] {
        let sql = "-- x\rINSERT\nDELETE FROM t WHERE a = 1";
        assert_eq!(label(engine, sql), "DELETE", "{engine:?}");
    }
}

/// The label for `sql` on `engine` when it writes.
fn label(engine: Engine, sql: &str) -> String {
    write_question(engine, sql, &literal(Writes::Yes))
        .unwrap()
        .label
}

#[test]
fn a_plain_statement_is_named_on_every_engine() {
    use Engine::*;
    for (engine, sql, want) in [
        (
            Postgres,
            "-- why\n/* c */ delete from t where a = 1;",
            "DELETE",
        ),
        (Duckdb, "UPDATE t SET a = 1", "UPDATE"),
        (Mysql, "# c\nREPLACE INTO t VALUES (1)", "REPLACE"),
        (
            Mssql,
            "/* a /* b */ c */ delete from t where a = 1;",
            "DELETE",
        ),
        (
            Mssql,
            "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN DELETE;",
            "MERGE",
        ),
        (Sqlite, "INSERT INTO t VALUES (1);", "INSERT"),
        (Libsql, "DROP TABLE t", "DROP"),
        (Surrealdb, "-- c\ncreate t:1 SET a = 4 / 2;", "CREATE"),
        (Surrealdb, "UPDATE t:1 SET a = b / 2", "UPDATE"),
        (Dynamodb, " delete FROM t WHERE pk = 'a';", "DELETE"),
        (Redis, "# c\n  flushall", "FLUSHALL"),
        (S3, "ls 's3://b/k'", "LS"),
    ] {
        assert_eq!(label(engine, sql), want, "{engine:?} {sql:?}");
    }
    #[cfg(feature = "mongodb")]
    assert_eq!(label(Mongodb, "// c\ndb.t.deleteMany({})"), "deleteMany");
}

/// Each text runs something other than the word a plain reading finds first.
#[test]
fn a_word_that_may_not_be_what_runs_names_nothing() {
    use Engine::*;
    for (engine, sql) in [
        (Postgres, "/* /* */ SELECT */ DELETE FROM t WHERE a = 1"),
        (Postgres, "/* /* */ INSERT */ DELETE FROM t WHERE a = 1"),
        (Postgres, "EXPLAIN ANALYZE /* /* */ INSERT */ DELETE FROM t"),
        (Duckdb, "/* /* */ INSERT */ DELETE FROM t WHERE a = 1"),
        (Mysql, "/*!50000 DELETE*/ FROM t WHERE a = 1"),
        (
            Mysql,
            "/*M! DELETE FROM t WHERE a = 1 -- */ INSERT INTO t VALUES (1)",
        ),
        (
            Mysql,
            "EXPLAIN ANALYZE /*M! DELETE */ INSERT INTO t VALUES (1)",
        ),
        (Mssql, "SELECT 1 DELETE FROM t"),
        (Mssql, "INSERT INTO t VALUES (1) DELETE FROM t WHERE a = 1"),
        (Mssql, "INSERT INTO t SELECT 1 DELETE FROM t WHERE a = 1"),
        (Mssql, "IF 1 = 1 DELETE FROM t WHERE a = 1"),
        (Mssql, "BEGIN DELETE FROM t WHERE a = 1 END"),
        (Mssql, "frobnicate everything"),
        (Surrealdb, "UPDATE t:1 SET a = <-?/ 2; DELETE t:1 /"),
        (Surrealdb, "RETURN (DELETE t:1)"),
        // Its versions end the comment in different places.
        (Surrealdb, "-- x\rDELETE t:1"),
        (Surrealdb, "-- x\rCREATE t:1\nDELETE t:1"),
        (Surrealdb, "DELETE t:1 -- x\u{2028}, t:2"),
        (Dynamodb, "/* INSERT */ DELETE FROM t WHERE pk = 'a'"),
        (Dynamodb, "-- INSERT\rx\nDELETE FROM t WHERE pk = 'a'"),
        (Redis, "\"\\xe2\\x80\\xae\" k"),
        (Redis, "d\u{e9}l k"),
    ] {
        assert_eq!(label(engine, sql), "statement", "{engine:?} {sql:?}");
    }
}

/// SQL Server needs no `;` between statements, and the parser takes many a second one for an
/// alias.
#[test]
fn a_second_sql_server_statement_names_nothing() {
    let mut wrong = Vec::new();
    for second in [
        "SHUTDOWN",
        "SHUTDOWN WITH NOWAIT",
        "RECONFIGURE",
        "CHECKPOINT",
        "COMMIT",
        "COMMIT TRAN",
        "ROLLBACK",
        "SAVE TRAN s",
        "BEGIN TRAN",
        "KILL 53",
        "DBCC FREEPROCCACHE",
        "BACKUP DATABASE d TO DISK = 'f'",
        "RESTORE DATABASE d FROM DISK = 'f'",
        "BULK INSERT t FROM 'f'",
        "USE d",
        "GRANT DELETE ON t TO u",
        "DENY SELECT ON t TO u",
        "REVOKE SELECT ON t FROM u",
        "WAITFOR DELAY '00:00:01'",
        "REVERT",
        "SETUSER",
        "RETURN",
        "OPEN c",
        "CLOSE c",
        "DEALLOCATE c",
        "FETCH c",
        "RECEIVE * FROM q",
        "SEND ON CONVERSATION @h",
        "END CONVERSATION @h",
        "GET CONVERSATION GROUP @g FROM q",
        "MOVE CONVERSATION @h TO @g",
        "ENABLE TRIGGER g ON t",
        "DISABLE TRIGGER g ON t",
        "ADD SIGNATURE TO p BY CERTIFICATE c",
        "SET NOCOUNT ON",
        "DELETE t",
        "EXEC p",
        "CREATE TABLE z (a INT)",
        "ALTER TABLE z ADD b INT",
        "IF EXISTS (SELECT 1) PRINT 'x'",
    ] {
        for first in ["INSERT INTO t SELECT 1", "INSERT INTO t SELECT a FROM b"] {
            let sql = format!("{first} {second}");
            let label = label(Engine::Mssql, &sql);
            if label != "statement" {
                wrong.push(format!("{sql}: {label}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    let after_on = "SET IDENTITY_INSERT t ON DELETE FROM t";
    assert_eq!(label(Engine::Mssql, after_on), "statement");
}

/// The words that start a statement also stand inside one.
#[test]
fn a_lone_sql_server_statement_keeps_its_verb() {
    let mut wrong = Vec::new();
    for (sql, want) in [
        (
            "INSERT INTO t SELECT a FROM b ORDER BY a OFFSET 1 ROWS FETCH NEXT 2 ROWS ONLY",
            "INSERT",
        ),
        ("INSERT INTO t (a) VALUES (1)", "INSERT"),
        ("INSERT INTO t SELECT a AS [commit] FROM b", "INSERT"),
        ("UPDATE t SET a = 1 FROM t JOIN u ON t.a = u.a", "UPDATE"),
        ("CREATE OR ALTER VIEW v AS SELECT 1 AS a", "CREATE"),
        ("ALTER TABLE t ADD b INT", "ALTER"),
        ("GRANT SELECT ON t TO u WITH GRANT OPTION", "GRANT"),
        ("DROP TABLE IF EXISTS t", "DROP"),
        ("CREATE VIEW v AS SELECT 1 AS a", "CREATE"),
        ("COMMIT", "COMMIT"),
        (
            "CREATE TABLE t (a INT REFERENCES u(a) ON DELETE CASCADE)",
            "CREATE",
        ),
    ] {
        let label = label(Engine::Mssql, sql);
        if label != want {
            wrong.push(format!("{sql}: {label}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The server runs the statement after FOR.
#[test]
fn a_mariadb_set_statement_names_nothing() {
    for sql in [
        "SET STATEMENT max_statement_time=1 FOR DELETE FROM t",
        "set /* c */ statement max_statement_time=1 for delete from t",
        "SET /*M! STATEMENT max_statement_time=1 FOR */ DELETE FROM t",
    ] {
        assert_eq!(label(Engine::Mysql, sql), "statement", "{sql:?}");
    }
    let plain = "SET GLOBAL max_connections = 5";
    assert_eq!(label(Engine::Mysql, plain), "SET");
}

#[test]
fn a_write_inside_another_statement_names_nothing() {
    use Engine::*;
    let mut wrong = Vec::new();
    for (engine, sql) in [
        (
            Postgres,
            "CREATE TABLE z AS WITH d AS (DELETE FROM t WHERE a = 1 RETURNING a) SELECT * FROM d",
        ),
        (
            Postgres,
            "INSERT INTO z WITH d AS (DELETE FROM t WHERE a = 1 RETURNING a) SELECT * FROM d",
        ),
        (
            Postgres,
            "COPY (DELETE FROM t WHERE a = 1 RETURNING a) TO STDOUT",
        ),
        (
            Postgres,
            "EXPLAIN ANALYZE INSERT INTO z WITH d AS (UPDATE t SET a = 1 RETURNING a) TABLE d",
        ),
        (Postgres, "PREPARE p AS DELETE FROM t WHERE a = 1"),
        (
            Duckdb,
            "CREATE TABLE z AS WITH d AS (DELETE FROM t WHERE a = 1 RETURNING a) FROM d",
        ),
        (
            Duckdb,
            "INSERT INTO z WITH d AS (WITH x AS (SELECT 1) DELETE FROM t RETURNING [1]) FROM d",
        ),
        (Duckdb, "PREPARE p AS DELETE FROM t WHERE a = 1"),
        (
            Mssql,
            "INSERT INTO h SELECT a FROM (DELETE FROM t OUTPUT deleted.a WHERE a = 1) AS d",
        ),
        #[cfg(feature = "surrealdb")]
        (Surrealdb, "CREATE a SET b = (DELETE t WHERE true)"),
        #[cfg(feature = "surrealdb")]
        (Surrealdb, "UPDATE a:1 SET b = { DELETE t:1; 1 }"),
        #[cfg(feature = "surrealdb")]
        (Surrealdb, "CREATE a CONTENT { b: (CREATE c) }"),
        #[cfg(feature = "surrealdb")]
        (Surrealdb, "DEFINE PARAM $p VALUE (DELETE t:1)"),
    ] {
        let label = label(engine, sql);
        if label != "statement" {
            wrong.push(format!("{engine:?} {sql}: {label}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// These name an event or an action, or keep a body for later: only the outer verb runs.
#[test]
fn ordinary_ddl_keeps_its_verb() {
    use Engine::*;
    for (engine, sql, want) in [
        (
            Postgres,
            "CREATE TRIGGER g BEFORE DELETE OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f()",
            "CREATE",
        ),
        (
            Postgres,
            "ALTER TABLE t ADD FOREIGN KEY (a) REFERENCES u ON UPDATE CASCADE ON DELETE SET NULL",
            "ALTER",
        ),
        (
            Postgres,
            "CREATE RULE r AS ON DELETE TO t DO INSTEAD DELETE FROM u",
            "CREATE",
        ),
        (Postgres, "GRANT DELETE, UPDATE ON t TO u", "GRANT"),
        (
            Postgres,
            "INSERT INTO t SELECT 1 ON CONFLICT (a) DO UPDATE SET a = 2",
            "INSERT",
        ),
        (
            Postgres,
            "MERGE INTO t USING u ON t.a = u.a WHEN MATCHED THEN DELETE",
            "MERGE",
        ),
        (
            Postgres,
            "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
            "DELETE",
        ),
        (Duckdb, "INSERT INTO t (a, b) VALUES (1, 2)", "INSERT"),
        (Duckdb, "INSERT INTO t (update, b) VALUES (1, 2)", "INSERT"),
        (
            Surrealdb,
            "DEFINE EVENT e ON TABLE t WHEN true THEN (DELETE u)",
            "DEFINE",
        ),
        (
            Surrealdb,
            "DEFINE TABLE t PERMISSIONS FOR create, update, delete NONE",
            "DEFINE",
        ),
        (Surrealdb, "DEFINE FUNCTION fn::f() { DELETE t }", "DEFINE"),
        (
            Surrealdb,
            "INSERT INTO t { id: 1, delete: 2 } ON DUPLICATE KEY UPDATE a = 1",
            "INSERT",
        ),
        (Surrealdb, "CREATE t SET update = 1", "CREATE"),
    ] {
        assert_eq!(label(engine, sql), want, "{engine:?} {sql:?}");
    }
}

#[test]
fn two_statements_a_with_or_a_read_that_writes_name_nothing() {
    use Engine::*;
    for (engine, sql) in [
        (Postgres, "INSERT INTO t VALUES (1); DELETE FROM t"),
        (Duckdb, "INSERT INTO t VALUES (1); DELETE FROM t"),
        (Mysql, "INSERT INTO t VALUES (1); DELETE FROM t"),
        (Sqlite, "INSERT INTO t VALUES (1); DELETE FROM t"),
        (Surrealdb, "CREATE t; DELETE t"),
        (Dynamodb, "INSERT INTO t VALUE {'a': 1}; DELETE FROM t"),
        (Redis, "SET a 1\nFLUSHALL"),
        (S3, "ls\nrm 's3://b/k'"),
        (Mssql, "WITH x AS (SELECT 1 AS a) DELETE FROM t"),
        (Sqlite, "WITH x AS (SELECT 1) DELETE FROM t"),
        (Postgres, "SELECT * INTO u FROM t"),
        (Postgres, "TABLE t"),
        (Postgres, "VALUES (1)"),
        (Mysql, "SHOW TABLES"),
        (Duckdb, "FROM t"),
        (Postgres, "EXPLAIN SELECT 1"),
        (Postgres, "EXPLAIN (VERBOSE) DECLARE_ME"),
        (Postgres, ""),
    ] {
        assert_eq!(label(engine, sql), "statement", "{engine:?} {sql:?}");
    }
    #[cfg(feature = "mongodb")]
    assert_eq!(
        label(Mongodb, "db.t.insertOne({a: 1}); db.t.drop()"),
        "statement"
    );
}

#[test]
fn a_comment_that_never_ends_after_explain_still_asks() {
    for sql in ["EXPLAIN /*", "EXPLAIN ANALYZE --", "EXPLAIN ANALYZE -- a"] {
        let question = write_question(Engine::Postgres, sql, &literal(Writes::Unknown));
        // Postgres refuses the open comment, so nothing is certain; the rest is a plain EXPLAIN.
        let label = if sql == "EXPLAIN /*" {
            "statement"
        } else {
            "EXPLAIN"
        };
        assert_eq!(question, Some(WriteQuestion::new(label, true)), "{sql:?}");
    }
}

#[test]
fn uncounted_statements_nobody_was_asked_about_are_told() {
    let sr = Engine::Surrealdb;
    assert_eq!(
        unasked_note(sr, Writes::No, 2, false).as_deref(),
        Some(
            "The server found 2 more statements than Dbento counted, so it did not ask about them. \
             Check what was saved."
        )
    );
    assert_eq!(
        unasked_note(sr, Writes::No, 1, false).as_deref(),
        Some(
            "The server found 1 more statement than Dbento counted, so it did not ask about it. \
             Check what was saved."
        )
    );
    assert_eq!(unasked_note(sr, Writes::No, 0, false), None);
    assert_eq!(unasked_note(sr, Writes::No, 2, true), None);
    assert_eq!(unasked_note(sr, Writes::Unknown, 2, false), None);
    assert_eq!(unasked_note(sr, Writes::Yes, 2, false), None);
    // Elsewhere more results are the statement's own.
    for engine in [Engine::Mssql, Engine::Mysql, Engine::Postgres] {
        assert_eq!(unasked_note(engine, Writes::No, 2, false), None);
    }
}
