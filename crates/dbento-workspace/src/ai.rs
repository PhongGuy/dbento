//! A connection's `[connections.<name>.ai]` table: the login MCP sessions use and the columns
//! whose values the AI may not read.

use std::fmt;

use crate::workspace::Engine;

/// The `[connections.<name>.ai]` table.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiConfig {
    user: Option<String>,
    hidden: Vec<HiddenColumn>,
}

impl AiConfig {
    pub(crate) fn new(user: Option<String>, hidden: Vec<HiddenColumn>) -> Self {
        AiConfig { user, hidden }
    }

    /// The login MCP sessions use instead of the connection's `user` (Postgres, MySQL and
    /// MariaDB); on SQL Server, the database user every AI session impersonates.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// The columns whose values the AI may not read, in the order written.
    pub fn hidden(&self) -> &[HiddenColumn] {
        &self.hidden
    }

    /// Whether an entry hides `table.column` for a session on `database`. Postgres: schema, table
    /// and column exact, and the entry applies to `database` (a 4-part entry never applies when
    /// `database` is None). SQLite: `schema` is `main` and table and column match ignoring ASCII
    /// case. MySQL: `schema` is the database and, with the table, matches exactly; the column
    /// matches ignoring ASCII case; `database` is ignored. SQL Server: as Postgres, every part
    /// (the database included) ignoring ASCII case. Every other engine hides nothing.
    pub fn hides(
        &self,
        engine: Engine,
        database: Option<&str>,
        schema: &str,
        table: &str,
        column: &str,
    ) -> bool {
        // The same name rules as the duplicate check: SQLite resolves names regardless of ASCII
        // case, Postgres matches them as stored.
        self.hidden.iter().any(|h| match engine {
            Engine::Postgres => {
                h.schema.as_deref() == Some(schema)
                    && h.table == table
                    && h.column == column
                    && match database {
                        Some(d) => h.applies_to(d),
                        None => h.database.is_none(),
                    }
            }
            Engine::Sqlite => {
                schema.eq_ignore_ascii_case("main")
                    && h.table.eq_ignore_ascii_case(table)
                    && h.column.eq_ignore_ascii_case(column)
            }
            Engine::Mysql => {
                h.schema.as_deref() == Some(schema)
                    && h.table == table
                    && h.column.eq_ignore_ascii_case(column)
            }
            Engine::Mssql => {
                h.schema
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(schema))
                    && h.table.eq_ignore_ascii_case(table)
                    && h.column.eq_ignore_ascii_case(column)
                    && match database {
                        Some(d) => h.applies_on(Engine::Mssql, d),
                        None => h.database.is_none(),
                    }
            }
            Engine::Duckdb
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => false,
        })
    }
}

/// One `ai.hidden` entry: a column named exactly, with no pattern.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HiddenColumn {
    database: Option<String>,
    schema: Option<String>,
    table: String,
    column: String,
}

impl HiddenColumn {
    /// A column named by its parts, unquoted.
    pub fn new(
        database: Option<String>,
        schema: Option<String>,
        table: impl Into<String>,
        column: impl Into<String>,
    ) -> HiddenColumn {
        HiddenColumn {
            database,
            schema,
            table: table.into(),
            column: column.into(),
        }
    }

    /// Postgres and SQL Server: 3 parts (schema.table.column) or 4 (database.schema.table.column);
    /// SQLite: 2 (table.column); MySQL: 3 (database.table.column, the database held as the
    /// schema part); any other engine or count is an Err(message).
    pub fn parse(text: &str, engine: Engine) -> Result<HiddenColumn, String> {
        let parts = split_parts(text)?;
        let part = |i: usize| parts[i].clone();
        match (engine, parts.len()) {
            (Engine::Postgres | Engine::Mssql, 3) => Ok(HiddenColumn {
                database: None,
                schema: Some(part(0)),
                table: part(1),
                column: part(2),
            }),
            (Engine::Postgres | Engine::Mssql, 4) => Ok(HiddenColumn {
                database: Some(part(0)),
                schema: Some(part(1)),
                table: part(2),
                column: part(3),
            }),
            (Engine::Postgres | Engine::Mssql, _) => {
                Err("needs schema.table.column or database.schema.table.column".to_owned())
            }
            (Engine::Sqlite, 2) => Ok(HiddenColumn {
                database: None,
                schema: None,
                table: part(0),
                column: part(1),
            }),
            (Engine::Sqlite, _) => Err("needs table.column".to_owned()),
            (Engine::Mysql, 3) => Ok(HiddenColumn {
                database: None,
                schema: Some(part(0)),
                table: part(1),
                column: part(2),
            }),
            (Engine::Mysql, _) => Err("needs database.table.column".to_owned()),
            (
                Engine::Duckdb
                | Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3
                | Engine::Libsql,
                _,
            ) => Err(format!(
                "hidden columns are not supported on {}",
                engine.name()
            )),
        }
    }

    /// The database part of a 4-part Postgres or SQL Server name.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// The schema part (the database on MySQL); `None` on SQLite.
    pub fn schema(&self) -> Option<&str> {
        self.schema.as_deref()
    }

    /// The table part.
    pub fn table(&self) -> &str {
        &self.table
    }

    /// The column part.
    pub fn column(&self) -> &str {
        &self.column
    }

    /// True for a name without a database part, or whose database is `database`.
    pub fn applies_to(&self, database: &str) -> bool {
        self.database.as_deref().is_none_or(|d| d == database)
    }

    /// As `applies_to`, ignoring ASCII case in the database on SQL Server, whose database
    /// names are case-insensitive; exact on every other engine.
    pub fn applies_on(&self, engine: Engine, database: &str) -> bool {
        match engine {
            Engine::Mssql => self
                .database
                .as_deref()
                .is_none_or(|d| d.eq_ignore_ascii_case(database)),
            Engine::Postgres
            | Engine::Sqlite
            | Engine::Mysql
            | Engine::Duckdb
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => self.applies_to(database),
        }
    }
}

impl fmt::Display for HiddenColumn {
    // The written form: a part holding `.` or `"` is double-quoted, its quotes doubled.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = [self.database.as_deref(), self.schema.as_deref()]
            .into_iter()
            .flatten()
            .chain([self.table.as_str(), self.column.as_str()]);
        for (i, part) in parts.enumerate() {
            if i > 0 {
                f.write_str(".")?;
            }
            if part.contains(['.', '"']) {
                write!(f, "\"{}\"", part.replace('"', "\"\""))?;
            } else {
                f.write_str(part)?;
            }
        }
        Ok(())
    }
}

// Splits a dotted name as SQL does: a part that opens with `"` runs to its closing quote, with
// `""` standing for one quote. Parts are taken literally (no case folding) and may not be empty.
fn split_parts(text: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let mut chars = text.chars().peekable();
    loop {
        let mut part = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next() {
                    None => return Err("has an unclosed quote".to_owned()),
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        part.push('"');
                    }
                    Some('"') => break,
                    Some(c) => part.push(c),
                }
            }
            if !matches!(chars.peek(), None | Some('.')) {
                return Err("has text after a closing quote".to_owned());
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == '.' {
                    break;
                }
                if c == '"' {
                    return Err("has a quote inside a part; quote the whole part".to_owned());
                }
                part.push(c);
                chars.next();
            }
        }
        if part.is_empty() {
            return Err("has an empty part".to_owned());
        }
        parts.push(part);
        // The loop above stopped at a `.` or the end.
        if chars.next().is_none() {
            return Ok(parts);
        }
    }
}
