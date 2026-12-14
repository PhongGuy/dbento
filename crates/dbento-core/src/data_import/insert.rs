//! Multi-row INSERT statements, their batch size, and reading which record a refusal blames.

use super::mapping::binary;
use crate::introspect::quote_ident;
use crate::rowedit::Param;
use crate::{EditTarget, Engine};

/// The most records one INSERT carries.
pub(crate) const BATCH_ROWS: usize = 500;
/// The most field bytes one INSERT carries.
pub(crate) const BATCH_BYTES: usize = 4 << 20;

/// One INSERT with its parameters in placeholder order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Insert {
    pub(crate) sql: String,
    pub(crate) params: Vec<Param>,
}

/// One INSERT of `rows` into `columns` of the target. A NULL is written inline so it needs no
/// parameter; on Postgres every value goes through text to the column's cast type, so an
/// all-NULL column still types. A MySQL or SQLite binary column's value is bare hex digits,
/// already checked by the reader, which the database decodes.
pub(crate) fn insert_rows(
    target: &EditTarget,
    columns: &[String],
    rows: &[Vec<Option<String>>],
) -> Insert {
    let engine = target.engine();
    let relation = target.relation();
    let names: Vec<String> = columns.iter().map(|c| quote_ident(engine, c)).collect();
    let casts: Vec<&str> = columns
        .iter()
        .map(|c| target.column(c).map_or("text", |c| c.cast_type()))
        .collect();
    let bytes: Vec<bool> = columns
        .iter()
        .map(|c| target.column(c).is_some_and(|c| binary(engine, c)))
        .collect();
    let mut params = Vec::new();
    let mut tuples = Vec::with_capacity(rows.len());
    for row in rows {
        let values: Vec<String> = row
            .iter()
            .zip(casts.iter().zip(&bytes))
            .map(|(value, (cast, &bytes))| match value {
                None if engine == Engine::Postgres => format!("NULL::{cast}"),
                None => "NULL".to_owned(),
                Some(text) => {
                    params.push(Param::Text(text.clone()));
                    let n = params.len();
                    match engine {
                        Engine::Postgres => format!("${n}::text::{cast}"),
                        Engine::Sqlite | Engine::Libsql if bytes => format!("unhex(?{n})"),
                        Engine::Sqlite | Engine::Libsql => format!("?{n}"),
                        Engine::Mysql if bytes => "UNHEX(?)".to_owned(),
                        Engine::Mysql
                        | Engine::Mssql
                        | Engine::Duckdb
                        | Engine::Mongodb
                        | Engine::Surrealdb
                        | Engine::Redis
                        | Engine::Dynamodb
                        | Engine::S3 => "?".to_owned(),
                    }
                }
            })
            .collect();
        tuples.push(format!("({})", values.join(", ")));
    }
    let sql = format!(
        "INSERT INTO {}.{} ({}) VALUES {}",
        quote_ident(engine, relation.schema()),
        quote_ident(engine, relation.name()),
        names.join(", "),
        tuples.join(", ")
    );
    Insert { sql, params }
}

/// Records per INSERT: `BATCH_ROWS`, fewer when `mapped` columns a record would pass the
/// engine's bind parameter limit, and never zero.
pub(crate) fn rows_per_batch(engine: Engine, mapped: usize) -> usize {
    let limit = match engine {
        Engine::Sqlite | Engine::Libsql => 32_766,
        Engine::Postgres
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => 65_535,
    };
    BATCH_ROWS.min(limit / mapped.max(1)).max(1)
}

/// Whether a refused batch was refused for a value, so replaying it one record at a time can
/// name the record. `code` is the Postgres SQLSTATE, the SQLite extended code or the MySQL
/// error number.
pub(crate) fn row_error(engine: Engine, code: &str, sqlstate: Option<&str>) -> bool {
    let value_class = |s: &str| s.starts_with("22") || s.starts_with("23");
    match engine {
        Engine::Postgres => value_class(code),
        // The primary code is the low byte: 19 is a constraint, 20 a type mismatch.
        Engine::Sqlite | Engine::Libsql => code
            .parse::<u32>()
            .is_ok_and(|c| matches!(c & 0xff, 19 | 20)),
        Engine::Mysql => {
            sqlstate.is_some_and(value_class) || matches!(code, "1265" | "1366" | "1411")
        }
        Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => false,
    }
}

/// The first of `columns` named as `column "c"`, `column 'c'`, `` `c` `` after `.` or `column `,
/// or `<table>.c` ending at a non-identifier character or the end.
pub(crate) fn column_named(message: &str, table: &str, columns: &[String]) -> Option<String> {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    columns
        .iter()
        .find(|c| {
            if message.contains(&format!("column \"{c}\""))
                || message.contains(&format!("column '{c}'"))
            {
                return true;
            }
            let ticked = format!("`{c}`");
            if message.match_indices(&ticked).any(|(i, _)| {
                let before = &message[..i];
                before.ends_with('.') || before.ends_with("column ")
            }) {
                return true;
            }
            // A qualified name counts only as a whole word, so `t.n` never matches `t.nn`.
            let qualified = format!("{table}.{c}");
            message.match_indices(&qualified).any(|(i, _)| {
                let starts = !message[..i].chars().next_back().is_some_and(ident);
                let ends = !message[i + qualified.len()..]
                    .chars()
                    .next()
                    .is_some_and(ident);
                starts && ends
            })
        })
        .cloned()
}
