//! Write detection for DuckDB: the text read as Postgres, made stricter by DuckDB's own tokens.

use pg_query::protobuf::Token;

use super::lex::{self, Lead, rerun};
use crate::Engine;
use crate::classify::pg_class_or_unread;
use crate::comments::leading_words;
use crate::parse_stack::NoTree;
use crate::session::{Classification, Unguarded, Writes};

/// What running `sql` does. Err only when the tree of the text was never read, so that nothing
/// can be said about it.
pub(crate) fn duckdb_classification(sql: &str) -> Result<Classification, NoTree> {
    let mut class = postgres_reading(sql)?;
    let duck = lex::reading(sql);
    // DuckDB's reading only ever adds, so nothing asked about today stops being asked about.
    class.session_only = class.session_only
        && (duck.writes == Writes::No
            || duck.transaction_control
            || rerun(sql).lead == Lead::Session);
    // `Unknown` is kept: it says that the text could not be read, which stays true.
    if class.writes == Writes::No {
        class.writes = duck.writes;
    }
    for kind in duck.unguarded {
        lex::add(&mut class.unguarded, kind);
    }
    class.transaction_control |= duck.transaction_control;
    Ok(class)
}

/// pg_query when it parses the text; else the leading-keyword rules. Both miss what DuckDB
/// alone reads as code, so this is never the whole answer.
fn postgres_reading(sql: &str) -> Result<Classification, NoTree> {
    // Any reading may add something to ask about; only all of them together say what the text does.
    let read = leading_words(Engine::Duckdb, sql, false);
    let one_of = |word: &str, words: &[&str]| words.iter().any(|w| w.eq_ignore_ascii_case(word));
    let may_be = |words: &[&str]| read.iter().any(|word| one_of(word, words));
    // Unknown means the parser rejects the text; DuckDB's own syntax lands there.
    let mut class = pg_class_or_unread(sql)?.classification;
    if class.writes != Writes::Unknown {
        class.transaction_control |= may_be(&["BEGIN", "COMMIT", "END", "ROLLBACK", "ABORT"]);
        return Ok(class);
    }
    // The fallback reads lexer tokens, so a keyword inside a string or comment never counts.
    let Ok(scanned) = pg_query::scan(sql) else {
        return Ok(class);
    };
    let has = |wanted: &[Token]| {
        scanned
            .tokens
            .iter()
            .any(|t| Token::try_from(t.token).is_ok_and(|k| wanted.contains(&k)))
    };
    let writes = |word: &str| {
        let is = |words: &[&str]| one_of(word, words);
        if is(&[
            "SELECT",
            "FROM",
            "VALUES",
            "TABLE",
            "SHOW",
            "DESCRIBE",
            "SUMMARIZE",
            "PIVOT",
            "UNPIVOT",
        ]) || (is(&["EXPLAIN"]) && !has(&[Token::Analyze, Token::Analyse]))
        {
            Writes::No
        } else if is(&["WITH"]) {
            let dml = [
                Token::Insert,
                Token::Update,
                Token::DeleteP,
                Token::Merge,
                Token::Copy,
            ];
            if has(&dml) { Writes::Yes } else { Writes::No }
        } else if is(&[
            "INSERT",
            "UPDATE",
            "DELETE",
            "MERGE",
            "CREATE",
            "ALTER",
            "DROP",
            "TRUNCATE",
            "COPY",
            "EXPORT",
            "IMPORT",
            "ATTACH",
            "DETACH",
            "INSTALL",
            "LOAD",
            "SET",
            "RESET",
            "CHECKPOINT",
            "VACUUM",
            "CALL",
        ]) {
            Writes::Yes
        } else {
            Writes::Unknown
        }
    };
    let [first, others @ ..] = read.map(writes);
    class.writes = if others.iter().all(|other| *other == first) {
        first
    } else {
        Writes::Unknown
    };
    if may_be(&["DROP"]) {
        class.unguarded.push(Unguarded::Drop);
    }
    if may_be(&["TRUNCATE"]) {
        class.unguarded.push(Unguarded::Truncate);
    }
    if let Some(found) = dml_without_where(&scanned.tokens, may_be(&["WITH"])) {
        class.unguarded.push(found);
    }
    Ok(class)
}

/// The main UPDATE or DELETE with no WHERE after it at paren depth 0: the first code token,
/// or under a leading WITH the first such token outside the CTEs' parentheses.
fn dml_without_where(tokens: &[pg_query::protobuf::ScanToken], with: bool) -> Option<Unguarded> {
    let mut depth = 0usize;
    let mut code = tokens.iter().filter_map(|t| {
        let token = Token::try_from(t.token).ok()?;
        let at = depth;
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "Token has too many variants to list; the rest share one arm"
        )]
        match token {
            Token::SqlComment | Token::CComment => return None,
            Token::Ascii40 => depth += 1,
            Token::Ascii41 => depth = depth.saturating_sub(1),
            _ => {}
        }
        Some((token, at))
    });
    let verb = if with {
        code.find(|&(t, d)| d == 0 && matches!(t, Token::Update | Token::DeleteP))?
    } else {
        code.next()?
    };
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Token has too many variants to list; the rest share one arm"
    )]
    let found = match verb.0 {
        Token::Update => Unguarded::UpdateWithoutWhere,
        Token::DeleteP => Unguarded::DeleteWithoutWhere,
        _ => return None,
    };
    (!code.any(|(t, d)| d == 0 && t == Token::Where)).then_some(found)
}

/// SET, RESET or USE as the leading keyword, or as DuckDB's first word.
pub(crate) fn duckdb_sets_session(sql: &str) -> bool {
    let sets = |word: &str| {
        let settings = ["SET", "RESET", "USE"];
        settings.iter().any(|w| w.eq_ignore_ascii_case(word))
    };
    leading_words(Engine::Duckdb, sql, false)
        .into_iter()
        .any(sets)
        || lex::sets_session(sql)
}

#[cfg(test)]
mod widening;

#[cfg(test)]
mod tests {
    use super::{duckdb_classification, duckdb_sets_session};
    use crate::session::{Unguarded, Writes};

    fn writes(sql: &str) -> Writes {
        duckdb_classification(sql).unwrap().writes
    }

    #[test]
    fn reads_are_no_through_either_path() {
        for sql in [
            "SELECT 1",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "VALUES (1)",
            "TABLE t",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "FROM t",
            "FROM t SELECT a",
            "FROM t WHERE a > 1",
            "SELECT * EXCLUDE (a) FROM t",
            "DESCRIBE t",
            "SUMMARIZE t",
            "PIVOT t ON a USING sum(b)",
            "UNPIVOT t ON a, b INTO NAME k VALUE v",
            "EXPLAIN FROM t",
            "WITH a AS (SELECT 'INSERT') FROM a",
            "-- c\nselect 1",
            "/* insert */ from t",
        ] {
            assert_eq!(writes(sql), Writes::No, "{sql}");
        }
    }

    #[test]
    fn writes_are_yes_through_either_path() {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE a = 2",
            "DELETE FROM t WHERE a = 1",
            "CREATE TABLE u(a INTEGER)",
            "COPY t TO 'x.csv'",
            "SET threads = 2",
            "CHECKPOINT",
            "VACUUM",
            "INSERT INTO t BY NAME SELECT 1 AS a",
            "INSERT OR REPLACE INTO t VALUES (1)",
            "ATTACH 'x.duckdb' AS x",
            "DETACH x",
            "INSTALL httpfs",
            "LOAD httpfs",
            "EXPORT DATABASE 'dir'",
            "SET VARIABLE x = 1",
            "CALL checkpoint()",
            "CREATE MACRO m(a) AS a + 1",
            "WITH a AS (SELECT 1) INSERT INTO t FROM a",
        ] {
            assert_eq!(writes(sql), Writes::Yes, "{sql}");
        }
    }

    #[test]
    fn what_neither_path_knows_is_unknown_and_never_refused() {
        for sql in [
            "PRAGMA table_info('t')",
            "FORCE CHECKPOINT",
            "EXPLAIN ANALYZE FROM t",
            "frobnicate",
        ] {
            let c = duckdb_classification(sql).unwrap();
            assert_eq!(c.writes, Writes::Unknown, "{sql}");
            assert!(c.unguarded.is_empty() && !c.transaction_control, "{sql}");
        }
    }

    #[test]
    fn unguarded_statements_are_found_on_both_paths() {
        let unguarded = |sql: &str| duckdb_classification(sql).unwrap().unguarded;
        assert_eq!(
            unguarded("UPDATE t SET a = 1"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert_eq!(unguarded("DELETE FROM t"), [Unguarded::DeleteWithoutWhere]);
        assert_eq!(unguarded("DROP TABLE t"), [Unguarded::Drop]);
        assert_eq!(unguarded("TRUNCATE t"), [Unguarded::Truncate]);
        assert_eq!(unguarded("DROP MACRO m"), [Unguarded::Drop]);
        assert_eq!(writes("DROP MACRO m"), Writes::Yes);
        assert!(unguarded("DELETE FROM t WHERE a = 1").is_empty());
        // DuckDB list and struct literals send these down the keyword path.
        assert_eq!(
            unguarded("UPDATE t SET l = [1, 2]"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert_eq!(
            unguarded("UPDATE t SET s = {'k': 1}"),
            [Unguarded::UpdateWithoutWhere]
        );
        assert_eq!(
            unguarded("WITH a AS (SELECT [1]) DELETE FROM t"),
            [Unguarded::DeleteWithoutWhere]
        );
        assert!(unguarded("UPDATE t SET l = [1] WHERE id = 1").is_empty());
    }

    #[test]
    fn transaction_control_and_session_settings() {
        for sql in [
            "BEGIN",
            "BEGIN TRANSACTION READ ONLY",
            "COMMIT",
            "END",
            "ROLLBACK",
            "ABORT",
        ] {
            assert!(
                duckdb_classification(sql).unwrap().transaction_control,
                "{sql}"
            );
        }
        assert!(
            !duckdb_classification("SELECT 1")
                .unwrap()
                .transaction_control
        );
        for sql in [
            "SET threads = 2",
            "RESET threads",
            "USE memory",
            "set search_path = 'main'",
        ] {
            assert!(duckdb_sets_session(sql), "{sql}");
        }
        assert!(!duckdb_sets_session("SELECT 1") && !duckdb_sets_session("-- SET\nSELECT 1"));
    }

    #[test]
    fn control_through_the_postgres_parser_asks_nothing_on_production() {
        let ask = |sql: &str| {
            crate::write_question(
                crate::Engine::Duckdb,
                sql,
                &duckdb_classification(sql).unwrap(),
            )
        };
        assert_eq!(ask("BEGIN TRANSACTION"), None);
        assert_eq!(ask("SET threads = 4"), None);
        assert!(ask("BEGIN; DELETE FROM t WHERE id = 1").is_some());
        // DuckDB's own syntax falls back to keywords, which never exempt.
        assert!(ask("SET GLOBAL threads = 4").is_some());
    }
}
