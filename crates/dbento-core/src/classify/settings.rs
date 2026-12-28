//! Which statements change what a session keeps for the statements after them.

use super::mssql::mssql_changes_settings;
use super::pg_classification;
use super::{ends_with_session, leading_keyword, makes_only_temporary, mysql_changes_settings};
use crate::Engine;
use crate::redis::lex::parse_script as redis_lines;
use crate::surreal::units::{UnitKind, units};

/// Whether `sql`, one statement for `engine`, changes something a reopened session would lose:
/// what [`Session::settings_changed`](crate::Session::settings_changed) reports once it ran, an
/// attached database, a SQLite `PRAGMA` or a temporary object. True when a Redis or MongoDB
/// statement cannot be read. A setting changed by a function the statement calls goes unseen.
/// Postgres text is parsed for the answer, so it is no question for every frame.
pub fn changes_session(engine: Engine, sql: &str) -> bool {
    let sets = match engine {
        Engine::Postgres => pg_classification(sql).sets_session,
        Engine::Mysql => mysql_changes_settings(sql),
        Engine::Mssql => mssql_changes_settings(sql),
        Engine::Sqlite | Engine::Libsql => leading_keyword(sql).eq_ignore_ascii_case("PRAGMA"),
        Engine::Duckdb => duckdb(sql),
        Engine::Mongodb => mongodb(sql),
        Engine::Surrealdb => units(sql)
            .iter()
            .any(|u| u.refused_use || matches!(u.kind, UnitKind::Use(_))),
        Engine::Redis => redis_lines(sql)
            .iter()
            .any(|line| line.as_ref().map_or(true, |l| redis(&l.args))),
        Engine::Dynamodb | Engine::S3 => false,
    };
    sets || ends_with_session(engine, sql).is_some() || makes_only_temporary(engine, sql).is_some()
}

// EXEC may run a queued SELECT, and the others reset or replace what the connection holds.
fn redis(args: &[Vec<u8>]) -> bool {
    let changes = ["SELECT", "EXEC", "RESET", "AUTH", "HELLO", "CLIENT"];
    args.first().is_some_and(|name| {
        changes
            .iter()
            .any(|c| c.as_bytes().eq_ignore_ascii_case(name))
    })
}

#[cfg(feature = "mongodb")]
fn mongodb(sql: &str) -> bool {
    use crate::mongo::parse::{MongoOp, parse_script};
    parse_script(sql)
        .iter()
        .any(|s| s.as_ref().map_or(true, |s| matches!(s.op, MongoOp::Use(_))))
}

#[cfg(not(feature = "mongodb"))]
fn mongodb(_: &str) -> bool {
    true
}

#[cfg(feature = "duckdb")]
fn duckdb(sql: &str) -> bool {
    crate::duckdb::classify::duckdb_sets_session(sql)
}

#[cfg(not(feature = "duckdb"))]
fn duckdb(_: &str) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::changes_session;
    use crate::Engine::{
        self, Dynamodb, Libsql, Mssql, Mysql, Postgres, Redis, S3, Sqlite, Surrealdb,
    };

    #[test]
    fn a_statement_whose_effect_dies_with_the_session_changes_it() {
        #[cfg_attr(not(any(feature = "duckdb", feature = "mongodb")), expect(unused_mut))]
        let mut cases: Vec<(Engine, &str)> = vec![
            (Postgres, "SET search_path = app"),
            (Postgres, "/* x */ RESET ALL"),
            (Postgres, "CREATE TEMP TABLE t(x int)"),
            (Mysql, "SET @@sql_mode = ''"),
            (Mysql, "# x\nUSE other"),
            (Mssql, "SELECT 1; SET ROWCOUNT 5"),
            (Mssql, "USE other"),
            (Sqlite, "PRAGMA cache_size = 500"),
            (Sqlite, "ATTACH 'x.db' AS x"),
            (Libsql, "PRAGMA foreign_keys = ON"),
            (Surrealdb, "USE NS a DB b"),
            (Redis, "select 2"),
            (Redis, "EXEC"),
            (Redis, "RESET"),
            (Redis, "GET \"unclosed"),
        ];
        #[cfg(feature = "duckdb")]
        cases.extend([
            (Engine::Duckdb, "SET threads = 2"),
            (Engine::Duckdb, "USE other"),
            (Engine::Duckdb, "ATTACH ':memory:' AS x"),
        ]);
        #[cfg(feature = "mongodb")]
        cases.extend([
            (Engine::Mongodb, "// x\nuse other"),
            (Engine::Mongodb, "db.t.find("),
        ]);
        for (engine, sql) in cases {
            assert!(changes_session(engine, sql), "{engine:?} {sql}");
        }
    }

    #[test]
    fn reads_and_row_changes_leave_the_session_alone() {
        #[cfg_attr(not(any(feature = "duckdb", feature = "mongodb")), expect(unused_mut))]
        let mut cases: Vec<(Engine, &str)> = vec![
            (Postgres, "SELECT 1"),
            (Postgres, "UPDATE t SET x = 1"),
            (Postgres, "CREATE TABLE t(x int)"),
            (Mysql, "INSERT INTO t VALUES (1)"),
            (Mssql, "SELECT 1"),
            (Mssql, "UPDATE t SET x = 1"),
            (Sqlite, "WITH a AS (SELECT 1) SELECT * FROM a"),
            (Sqlite, "DROP TABLE t"),
            (Libsql, "DELETE FROM t"),
            (Surrealdb, "SELECT * FROM t"),
            (Redis, "GET a"),
            (Redis, "SCAN 0"),
            (Dynamodb, "SELECT * FROM \"t\""),
            (S3, "ls"),
        ];
        #[cfg(feature = "duckdb")]
        cases.push((Engine::Duckdb, "SELECT 1"));
        #[cfg(feature = "mongodb")]
        cases.push((Engine::Mongodb, "db.t.find()"));
        for (engine, sql) in cases {
            assert!(!changes_session(engine, sql), "{engine:?} {sql}");
        }
    }
}
