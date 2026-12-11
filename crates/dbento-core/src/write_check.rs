//! The question to ask before a statement that may write runs on a connection that confirms writes.

use crate::Engine;
use crate::classify::leading_keyword;
use crate::session::{Classification, Writes};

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
/// only reads.
pub fn write_question(
    engine: Engine,
    sql: &str,
    classification: &Classification,
) -> Option<WriteQuestion> {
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
        | Engine::Duckdb
        | Engine::Surrealdb
        | Engine::Libsql
        | Engine::Dynamodb
        | Engine::S3 => sql_label(sql),
        Engine::Redis => sql
            .split_whitespace()
            .next()
            .map_or_else(|| STATEMENT.to_owned(), str::to_ascii_uppercase),
        Engine::Mongodb => mongo_label(sql).to_owned(),
    };
    Some(WriteQuestion::new(label, unreadable))
}

/// The label when nothing names what runs.
const STATEMENT: &str = "statement";

/// The leading keyword upper-cased; a `WITH` hides what its body does, so it names nothing.
fn sql_label(sql: &str) -> String {
    let keyword = leading_keyword(sql).to_ascii_uppercase();
    if keyword.is_empty() || keyword == "WITH" {
        STATEMENT.to_owned()
    } else {
        keyword
    }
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
