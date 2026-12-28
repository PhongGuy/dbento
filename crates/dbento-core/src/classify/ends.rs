//! Statements whose whole effect ends with the session that ran them.

use super::leading_keyword;
use crate::Engine;
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};

/// The keyword of `sql`, one statement for `engine`, when all it does ends with its session, so
/// that running it in a session of its own changes nothing: ATTACH and DETACH on SQLite and
/// libSQL, and on DuckDB also USE, LOAD, SET and RESET. None for everything else, a statement
/// that cannot be told included.
pub fn ends_with_session(engine: Engine, sql: &str) -> Option<&'static str> {
    let named = |words: &[&'static str], first: &[u8]| {
        let is = |w: &&&'static str| w.as_bytes().eq_ignore_ascii_case(first);
        words.iter().find(is).copied()
    };
    match engine {
        Engine::Sqlite | Engine::Libsql => named(
            &["ATTACH", "DETACH"],
            leading_keyword(engine, sql).as_bytes(),
        ),
        Engine::Duckdb => {
            let text = strip_unicode_spaces(sql);
            match Tokens::new(&text).find(|t| *t != Token::Symbol(b';')) {
                Some(Token::Word(first)) => {
                    named(&["ATTACH", "DETACH", "USE", "LOAD", "SET", "RESET"], first)
                }
                Some(Token::Quoted(_) | Token::Literal | Token::Symbol(_)) | None => None,
            }
        }
        Engine::Postgres
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => None,
    }
}

#[cfg(test)]
mod tests {
    use super::ends_with_session;
    use crate::Engine;

    #[test]
    fn duckdb_names_what_ends_with_its_session_by_its_own_first_word() {
        for (sql, keyword) in [
            ("ATTACH 'x.db' AS x", "ATTACH"),
            ("detach x", "DETACH"),
            ("USE x", "USE"),
            ("LOAD json", "LOAD"),
            ("SET threads = 1", "SET"),
            ("SET GLOBAL threads = 1", "SET"),
            ("SET VARIABLE v = 1", "SET"),
            ("RESET threads", "RESET"),
            ("/* a /* b */ c */ -- d\n SET threads = 1", "SET"),
            ("\u{a0}SET threads = 1", "SET"),
            ("\u{feff}USE x", "USE"),
            ("; ;LOAD json;", "LOAD"),
        ] {
            assert_eq!(
                ends_with_session(Engine::Duckdb, sql),
                Some(keyword),
                "{sql:?}"
            );
        }
        for sql in [
            "INSTALL json",
            "FORCE INSTALL json",
            "CREATE PERSISTENT SECRET s (TYPE s3)",
            "CHECKPOINT",
            "VACUUM",
            "COPY t TO 'f'",
            "PRAGMA enable_checkpoint_on_shutdown",
            "CALL pragma_version()",
            "UPDATE t SET a = 1",
            "\"SET\" x",
            "SETTING x",
            "-- SET\n",
            "",
        ] {
            assert_eq!(ends_with_session(Engine::Duckdb, sql), None, "{sql:?}");
        }
    }

    #[test]
    fn sqlite_and_libsql_name_only_attach_and_detach_and_no_other_engine_any() {
        for engine in [Engine::Sqlite, Engine::Libsql] {
            for (sql, keyword) in [
                ("-- c\nattach 'x' AS y", Some("ATTACH")),
                ("DETACH y", Some("DETACH")),
                ("PRAGMA user_version = 1", None),
                ("SET x = 1", None),
            ] {
                assert_eq!(ends_with_session(engine, sql), keyword, "{engine:?} {sql}");
            }
        }
        for engine in [
            Engine::Postgres,
            Engine::Mysql,
            Engine::Mssql,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
        ] {
            assert_eq!(ends_with_session(engine, "SET a 1"), None, "{engine:?}");
        }
    }
}
