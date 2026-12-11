//! The SQL INSERT encoder: one statement per row into a table, with each engine's literals.

use super::text::{bare_number, cell_text};
use crate::{CellRef, ColumnInfo, Engine, RelationRef, quote_ident, quote_literal};

/// The table an INSERT export writes into, and the table column each result column maps to.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InsertTarget {
    engine: Engine,
    table: RelationRef,
    columns: Vec<Option<String>>,
}

impl InsertTarget {
    /// None on an engine without SQL INSERT (Postgres, SQLite, libSQL, MySQL, SQL Server and DuckDB
    /// have one), or when no entry of `columns` names a table column.
    pub fn new(engine: Engine, table: RelationRef, columns: Vec<Option<String>>) -> Option<Self> {
        (Self::supports(engine) && columns.iter().any(Option::is_some)).then_some(Self {
            engine,
            table,
            columns,
        })
    }

    /// Whether `engine` has SQL INSERT.
    pub fn supports(engine: Engine) -> bool {
        match engine {
            Engine::Postgres
            | Engine::Sqlite
            | Engine::Libsql
            | Engine::Mysql
            | Engine::Mssql
            | Engine::Duckdb => true,
            Engine::Mongodb | Engine::Surrealdb | Engine::Redis | Engine::Dynamodb | Engine::S3 => {
                false
            }
        }
    }
}

/// An INSERT export's fixed parts, worked out once from the target and the result's columns.
pub(super) struct InsertRows {
    engine: Engine,
    /// `INSERT INTO <table> (<columns>) VALUES (`, the part every statement shares.
    prefix: String,
    /// The result columns written, in order.
    kept: Vec<usize>,
}

impl InsertRows {
    /// The statement parts for `columns`, and the comment line naming the result columns the
    /// table does not take, if any.
    pub(super) fn new(target: &InsertTarget, columns: &[ColumnInfo]) -> (Self, Option<String>) {
        let engine = target.engine;
        let table = format!(
            "{}.{}",
            quote_ident(engine, target.table.schema()),
            quote_ident(engine, target.table.name())
        );
        // A result label is not a table column, and a table column named twice fails the
        // INSERT, so only the first result column mapping to each one is written.
        let mut written: Vec<&str> = Vec::new();
        let mut kept = Vec::new();
        let mut skipped = Vec::new();
        for (i, col) in columns.iter().enumerate() {
            match target.columns.get(i).and_then(Option::as_deref) {
                Some(name) if !written.contains(&name) => {
                    written.push(name);
                    kept.push(i);
                }
                Some(_) | None => skipped.push(one_line(col.name())),
            }
        }
        let idents: Vec<String> = written.iter().map(|n| quote_ident(engine, n)).collect();
        // The quoted table name may hold a line break, which would end the comment early.
        let comment = (!skipped.is_empty()).then(|| {
            let table = one_line(&table);
            format!("-- Skipped columns not in {table}: {}", skipped.join(", "))
        });
        let prefix = format!("INSERT INTO {table} ({}) VALUES (", idents.join(", "));
        (
            Self {
                engine,
                prefix,
                kept,
            },
            comment,
        )
    }

    /// Row `n` (counted from 1) as its statement, or as the comment that skips it when a value
    /// has no SQL literal, so a value is never guessed.
    pub(super) fn row(
        &self,
        columns: &[ColumnInfo],
        cells: &[CellRef<'_>],
        numbers: &[bool],
        n: u64,
    ) -> Result<String, String> {
        let mut values = Vec::with_capacity(self.kept.len());
        for &i in &self.kept {
            let col = &columns[i];
            let number = numbers.get(i).copied().unwrap_or(false);
            match sql_literal(
                self.engine,
                cells[i],
                col.type_name(),
                col.pg_type_oid(),
                number,
            ) {
                Some(value) => values.push(value),
                None => {
                    return Err(format!(
                        "-- Skipped row {n}: {} holds a value with no SQL literal",
                        one_line(col.name())
                    ));
                }
            }
        }
        Ok(format!("{}{});", self.prefix, values.join(", ")))
    }
}

/// A name on one line, so it cannot end the SQL comment that names it.
fn one_line(name: &str) -> String {
    name.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

/// `cell` as an SQL literal for `engine`; None when it has none. NULL, a bare number (as
/// `bare_number` allows, and an infinite SQLite real as `9e999` or `-9e999`), bytes in the
/// engine's own blob form, text as `quote_literal` writes it.
pub fn sql_literal(
    engine: Engine,
    cell: CellRef<'_>,
    type_name: &str,
    pg_oid: Option<u32>,
    stored_number: bool,
) -> Option<String> {
    Some(match cell {
        CellRef::Null => "NULL".to_owned(),
        // SQLite has no infinity literal; an overflowing one reads back infinite, as its quote()
        // writes it. NaN never arrives, since SQLite stores it as NULL.
        CellRef::Text(text) if engine == Engine::Sqlite && stored_number && text == "inf" => {
            "9e999".to_owned()
        }
        CellRef::Text(text) if engine == Engine::Sqlite && stored_number && text == "-inf" => {
            "-9e999".to_owned()
        }
        CellRef::Text(text) if bare_number(text, type_name, pg_oid, stored_number) => {
            text.to_owned()
        }
        CellRef::Text(text) => quote_literal(engine, text),
        CellRef::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            match engine {
                Engine::Sqlite | Engine::Mysql | Engine::Libsql => format!("X'{hex}'"),
                Engine::Postgres => format!("{}::bytea", quote_literal(engine, &cell_text(cell))),
                Engine::Mssql => format!("0x{hex}"),
                // DuckDB reads `X'..'` and `\x00ff` as text, so every byte gets its own escape.
                Engine::Duckdb => {
                    let escaped: String = bytes.iter().map(|b| format!("\\x{b:02x}")).collect();
                    format!("'{escaped}'::BLOB")
                }
                Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3 => return None,
            }
        }
    })
}
