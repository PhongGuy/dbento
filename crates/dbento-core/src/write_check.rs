//! The question to ask before a statement that may write runs on a connection that confirms writes.

use crate::Engine;
use crate::classify::{leading_keyword, mysql_leading_keyword};
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};
use crate::session::{Classification, Outcome, Writes};

/// What to ask before a statement that may write runs on a connection that confirms writes.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteQuestion {
    /// What runs: "UPDATE", "SET", "insertOne", or "statement" when nothing names it.
    pub label: String,
    /// The parser could not read the statement (`Writes::Unknown`).
    pub unreadable: bool,
}

impl WriteQuestion {
    /// A question naming `label`, flagged `unreadable` when the parser could not read it.
    pub fn new(label: impl Into<String>, unreadable: bool) -> Self {
        Self {
            label: label.into(),
            unreadable,
        }
    }
}

/// The question to ask before `sql` runs on `engine`, or `None` when its classification says it
/// only reads, or only controls the transaction or the session's settings.
pub fn write_question(
    engine: Engine,
    sql: &str,
    classification: &Classification,
) -> Option<WriteQuestion> {
    if classification.session_only {
        return None;
    }
    let unreadable = match classification.writes {
        Writes::No => return None,
        Writes::Yes => false,
        Writes::Unknown => true,
    };
    let label = match engine {
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Surrealdb
        | Engine::Libsql
        | Engine::Dynamodb
        | Engine::S3 => sql_label(engine, sql),
        Engine::Duckdb if !duckdb_reads_keyword(sql) => STATEMENT.to_owned(),
        Engine::Duckdb => sql_label(engine, sql),
        Engine::Redis => sql
            .split_whitespace()
            .next()
            .map_or_else(|| STATEMENT.to_owned(), str::to_ascii_uppercase),
        Engine::Mongodb => mongo_label(sql).to_owned(),
    };
    Some(WriteQuestion::new(label, unreadable))
}

/// What to warn after a statement classified as `writes` when the server ran more statements than
/// Dbento counted, so nobody was asked about the rest. SurrealDB only, and never on a read-only
/// session, which undoes them.
pub fn unasked_note(
    engine: Engine,
    writes: Writes,
    outcome: &Outcome,
    read_only: bool,
) -> Option<String> {
    let more = outcome.extra_results;
    if engine != Engine::Surrealdb || read_only || writes != Writes::No || more == 0 {
        return None;
    }
    let (noun, them) = match more {
        1 => ("statement", "it"),
        _ => ("statements", "them"),
    };
    Some(format!(
        "The server ran {more} more {noun} than Dbento counted, so it did not ask about {them}. \
         Check what was saved."
    ))
}

/// Whether DuckDB reads the leading keyword of `sql` as the first word too. Its comments and
/// spaces differ, so the keyword may be text that DuckDB skips.
fn duckdb_reads_keyword(sql: &str) -> bool {
    let text = strip_unicode_spaces(sql);
    matches!(Tokens::new(&text).next(), Some(Token::Word(word)) if word == leading_keyword(sql).as_bytes())
}

/// The label when nothing names what runs.
const STATEMENT: &str = "statement";

/// The leading keyword upper-cased, past `engine`'s comments; an EXPLAIN, or MariaDB's bare
/// ANALYZE, names the statement it wraps, since both can run it, and a `WITH` hides what its
/// body does, so it names nothing.
fn sql_label(engine: Engine, sql: &str) -> String {
    let mysql = engine == Engine::Mysql;
    let lead: fn(&str) -> &str = if mysql {
        mysql_leading_keyword
    } else {
        leading_keyword
    };
    let keyword = lead(sql);
    let keyword = if keyword.eq_ignore_ascii_case("EXPLAIN") {
        explained(lead, after(sql, keyword)).unwrap_or(keyword)
    } else if mysql && keyword.eq_ignore_ascii_case("ANALYZE") {
        // ANALYZE TABLE is the statistics command, not a wrapper around the TABLE statement.
        explained(lead, after(sql, keyword))
            .filter(|word| !word.eq_ignore_ascii_case("TABLE"))
            .unwrap_or(keyword)
    } else {
        keyword
    };
    let keyword = keyword.to_ascii_uppercase();
    if keyword.is_empty() || keyword == "WITH" {
        STATEMENT.to_owned()
    } else {
        keyword
    }
}

/// Words an EXPLAIN takes before its statement on Postgres, MySQL, SQLite and DuckDB.
const EXPLAIN_OPTIONS: &[&str] = &[
    "ANALYZE",
    "ANALYSE",
    "VERBOSE",
    "QUERY",
    "PLAN",
    "EXTENDED",
    "PARTITIONS",
    "FORMAT",
    "TREE",
    "JSON",
    "TRADITIONAL",
];

/// The statements an EXPLAIN can wrap.
const EXPLAINED: &[&str] = &[
    "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "REPLACE", "TABLE", "VALUES", "CREATE",
    "EXECUTE", "DECLARE", "WITH",
];

/// The statement keyword after an EXPLAIN's options in `rest`: a parenthesised option list,
/// `=` and the words of [`EXPLAIN_OPTIONS`] are skipped. None unless one of [`EXPLAINED`] follows.
fn explained(lead: fn(&str) -> &str, mut rest: &str) -> Option<&str> {
    loop {
        let word = lead(rest);
        let tail = after(rest, word);
        if word.is_empty() {
            rest = match tail.as_bytes().first() {
                Some(b'(') => tail.split_once(')')?.1,
                Some(b'=') => &tail[1..],
                _ => return None,
            };
        } else if EXPLAIN_OPTIONS.iter().any(|o| word.eq_ignore_ascii_case(o)) {
            rest = tail;
        } else {
            return EXPLAINED
                .iter()
                .any(|v| word.eq_ignore_ascii_case(v))
                .then_some(word);
        }
    }
}

/// The text of `sql` after `word`, a slice of it.
fn after<'a>(sql: &'a str, word: &str) -> &'a str {
    &sql[word.as_ptr() as usize - sql.as_ptr() as usize + word.len()..]
}

/// The method the shell parser finds in the first statement it reads.
#[cfg(feature = "mongodb")]
fn mongo_label(src: &str) -> &'static str {
    use crate::mongo::parse::{MongoOp, method_name, parse_script};
    match parse_script(src).into_iter().next() {
        Some(Ok(statement)) => match statement.op {
            MongoOp::Method { method, .. } => method_name(method),
            MongoOp::RunCommand(_) => "runCommand",
            MongoOp::Use(_) => STATEMENT,
        },
        Some(Err(_)) | None => STATEMENT,
    }
}

/// Without the Mongo parser nothing names the method.
#[cfg(not(feature = "mongodb"))]
fn mongo_label(_src: &str) -> &'static str {
    STATEMENT
}

#[cfg(test)]
mod tests;
