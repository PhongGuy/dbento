//! Which file column fills which table column.

use crate::rowedit::mysql_bytes;
use crate::{EditColumn, EditTarget, Engine};

use super::Preview;

/// Pairs of a file column index and the table column it fills.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMapping {
    pairs: Vec<(usize, String)>,
}

/// Why a mapping cannot run.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MapError {
    /// Nothing is mapped.
    #[error("no file column is mapped to a table column")]
    Empty,
    /// A pair names a file column past the file's width.
    #[error("the file has no column {}", index + 1)]
    NoSuchFileColumn {
        /// The 0-based file column.
        index: usize,
    },
    /// A pair names a column the table lacks.
    #[error("the table has no column \"{column}\"")]
    UnknownColumn {
        /// The name given.
        column: String,
    },
    /// Two pairs fill the same table column.
    #[error("column \"{column}\" is mapped twice")]
    DuplicateTarget {
        /// The table column.
        column: String,
    },
    /// The column is generated or an always-identity column.
    #[error("column \"{column}\" cannot be written: it is generated or always an identity")]
    NotWritable {
        /// The table column.
        column: String,
    },
    /// The column is binary, which a text file cannot fill yet.
    #[error("column \"{column}\" is binary, which import cannot fill yet")]
    Unsupported {
        /// The table column.
        column: String,
    },
}

impl ColumnMapping {
    /// Each header name to the table column of the same name, preferring an exact-case match
    /// and otherwise ignoring ASCII case. A table column is filled at most once (the first
    /// matching header wins); columns `check` would refuse are kept so the user sees why.
    pub fn by_name(preview: &Preview, target: &EditTarget) -> Self {
        let mut pairs: Vec<(usize, String)> = Vec::new();
        for (i, header) in preview.columns.iter().enumerate() {
            let free = |c: &&EditColumn| !pairs.iter().any(|(_, n)| n == c.name());
            let mut free_columns = target.columns().iter().filter(free);
            let found = free_columns
                .clone()
                .find(|c| c.name() == header)
                .or_else(|| free_columns.find(|c| c.name().eq_ignore_ascii_case(header)));
            if let Some(c) = found {
                pairs.push((i, c.name().to_owned()));
            }
        }
        Self { pairs }
    }

    /// File column i to the i-th table column an import can fill, so a headerless file
    /// starts out valid.
    pub fn by_position(preview: &Preview, target: &EditTarget) -> Self {
        let fillable = target
            .columns()
            .iter()
            .filter(|c| c.insertable() && !binary(target.engine(), c));
        let pairs = (0..preview.columns.len())
            .zip(fillable)
            .map(|(i, c)| (i, c.name().to_owned()))
            .collect();
        Self { pairs }
    }

    /// A mapping from explicit `(file column, table column)` pairs.
    pub fn new(pairs: Vec<(usize, String)>) -> Self {
        Self { pairs }
    }

    /// The `(file column, table column)` pairs.
    pub fn pairs(&self) -> &[(usize, String)] {
        &self.pairs
    }

    /// Whether the mapping can run against `target` for a file `file_columns` wide. Each pair
    /// is checked in order: file column, table column, duplicate, writable, supported.
    pub fn check(&self, target: &EditTarget, file_columns: usize) -> Result<(), MapError> {
        if self.pairs.is_empty() {
            return Err(MapError::Empty);
        }
        for (k, (index, name)) in self.pairs.iter().enumerate() {
            let column = || name.clone();
            if *index >= file_columns {
                return Err(MapError::NoSuchFileColumn { index: *index });
            }
            let Some(c) = target.column(name) else {
                return Err(MapError::UnknownColumn { column: column() });
            };
            if self.pairs[..k].iter().any(|(_, n)| n == name) {
                return Err(MapError::DuplicateTarget { column: column() });
            }
            if !c.insertable() {
                return Err(MapError::NotWritable { column: column() });
            }
            if binary(target.engine(), c) {
                return Err(MapError::Unsupported { column: column() });
            }
        }
        Ok(())
    }
}

/// Whether a column holds bytes a text field cannot fill: MySQL's byte types, or a SQLite
/// declared type naming BLOB. Postgres parses `bytea` from its text form.
fn binary(engine: Engine, column: &EditColumn) -> bool {
    match engine {
        Engine::Mysql => mysql_bytes(column.meta()),
        Engine::Sqlite | Engine::Libsql => column.cast_type().to_ascii_uppercase().contains("BLOB"),
        Engine::Postgres
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => false,
    }
}
