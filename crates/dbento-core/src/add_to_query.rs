//! Wraps a query the user wrote in one that filters its result, without changing its text.

mod order;
#[cfg(test)]
mod order_tests;
mod read;
#[cfg(test)]
mod sqlite_tests;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use crate::introspect::quote_ident;
use crate::rowedit::{ResultRefusal, mysql_base, result_condition};
use crate::{ColumnInfo, Engine, FilterTextError, Writes, statement_count};

const HEAD: &str = "-- Column filters added by Dbento. The database compares here, so letter case, accents, spaces, dates and times follow its rules.\n";
const NAMES: &str = "-- The column names are those of the run. If a table's columns changed since, add the filters again.\n";
const STORED: &str =
    "-- SQLite sorts every number before every text, also text that looks like a number.\n";
const LARGE: &str =
    "-- MariaDB may turn a computed number of 1e17 or more into 1e17 here (below zero, -1e17).\n";
const ORDER_LOST: &str =
    "-- The query's own ORDER BY may not hold here; add one at the end if the order matters.\n";

/// Why column filters were not added to a query.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AddToQueryError {
    /// The engine has no typed conditions for a query's result.
    #[error("column filters cannot be added to a query on this engine yet")]
    Engine,
    /// Every filter is blank.
    #[error("there is no column filter to add")]
    NoFilter,
    /// The text is no single query that can stand in a FROM.
    #[error("only a single SELECT can take the column filters")]
    NotAQuery,
    /// The query writes, locks rows, or could not be shown not to.
    #[error("this query may write or lock rows, so it was not wrapped")]
    MayWrite,
    /// The query reads variables of the session it ran in.
    #[error("this query uses @ variables, which a new tab does not have")]
    SessionVariable,
    /// Servers or sessions may read the text in different ways.
    #[error("Dbento cannot tell for sure how the server reads this query, so it was not wrapped")]
    Unreadable,
    /// A filter's index is past the last column.
    #[error("the result has no such column")]
    UnknownColumn,
    /// A filtered column has an empty name.
    #[error("a filtered column has no name; give it one with AS")]
    NoName,
    /// The name does not say which column is meant.
    #[error("two columns are named \"{column}\"; give one another name with AS")]
    Duplicate {
        /// The name in question.
        column: String,
    },
    /// SQLite gives a column of this name another one wherever a query names its columns.
    #[error("SQLite gives a column named {column} another name here; give it one with AS")]
    Renamed {
        /// The name in question.
        column: String,
    },
    /// A MySQL FLOAT, whose shown value may equal no stored one.
    #[error("the server shows the FLOAT {column} rounded; compare it in the query")]
    Rounded {
        /// The filtered column.
        column: String,
    },
    /// A filter's text does not fit its column.
    #[error("the filter on {column}: {reason}")]
    Column {
        /// The filtered column.
        column: String,
        /// What is wrong with the text.
        reason: FilterTextError,
    },
}

/// Whether [`add_to_query`] knows `engine`.
pub fn adds_to_query(engine: Engine) -> bool {
    level(engine).is_some()
}

/// `sql` as the inner query of a new one that keeps only the rows passing `filters`. `writes` is
/// how the run of `sql` was classified, and `columns` are those of its result. `filters` holds a
/// result column's index and the text in its field; blank texts are skipped. Refuses whatever
/// might not mean the same once wrapped. The order of `sql` is asked for again where its terms are
/// columns of the result; otherwise a comment says that it may be lost.
pub fn add_to_query(
    engine: Engine,
    sql: &str,
    writes: Writes,
    columns: &[ColumnInfo],
    filters: &[(usize, &str)],
) -> Result<String, AddToQueryError> {
    let (word, count) = level(engine).ok_or(AddToQueryError::Engine)?;
    let filters: Vec<_> = filters
        .iter()
        .filter(|(_, text)| !text.trim().is_empty())
        .collect();
    if filters.is_empty() {
        return Err(AddToQueryError::NoFilter);
    }
    let query = read::read(engine, sql, writes)?;
    let filtered = filters
        .into_iter()
        .map(|&(index, text)| match columns.get(index) {
            None => Err(AddToQueryError::UnknownColumn),
            Some(column) if column.name().is_empty() => Err(AddToQueryError::NoName),
            Some(column) => Ok((column, text)),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let names = Names::of(engine, columns)?;
    if let Some((column, _)) = filtered.iter().find(|(c, _)| names.unclear(c.name())) {
        return Err(AddToQueryError::Duplicate {
            column: column.name().to_owned(),
        });
    }

    // SQLite may name the columns of a derived table otherwise than those of the result, so there
    // the filtered level is a CTE that names each by its position.
    let by_position = engine == Engine::Sqlite;
    let level_name = if by_position {
        query.free_name.as_str()
    } else {
        "q"
    };

    let mut conditions = Vec::with_capacity(filtered.len());
    let mut stored_order = false;
    for (column, text) in filtered {
        let named = || column.name().to_owned();
        let condition =
            result_condition(engine, level_name, column, text).map_err(
                |refusal| match refusal {
                    ResultRefusal::Rounded => AddToQueryError::Rounded { column: named() },
                    ResultRefusal::Text(reason) => AddToQueryError::Column {
                        column: named(),
                        reason,
                    },
                },
            )?;
        if let Some(condition) = condition {
            stored_order |= condition.stored_order;
            conditions.push(condition.sql);
        }
    }
    if conditions.is_empty() {
        return Err(AddToQueryError::NoFilter);
    }

    // The limit in the middle keeps the server from testing rows before the query is finished.
    let level = format!("(SELECT * FROM (\n{}\n) AS q {word} {count})", query.body);
    let select = if by_position {
        let listed: Vec<_> = columns
            .iter()
            .map(|column| quote_ident(engine, column.name()))
            .collect();
        let listed = listed.join(", ");
        format!("WITH {level_name}({listed}) AS {level}\nSELECT * FROM {level_name}")
    } else {
        format!("SELECT * FROM {level} AS q")
    };
    let order = query.order.repeated(engine, level_name, columns, &names);
    let text = format!(
        "{HEAD}\
         -- The inner {word} drops no rows: it makes the server finish your query before it filters.\n\
         -- Without it the query can be faster, but may give other rows.\n\
         {}{}{}{}{select}\nWHERE {}{};",
        if large_may_change(engine, columns) {
            LARGE
        } else {
            ""
        },
        if by_position { NAMES } else { "" },
        if stored_order { STORED } else { "" },
        if order.is_none() { ORDER_LOST } else { "" },
        conditions.join("\nAND "),
        order.unwrap_or_default(),
    );
    // Asked again of the whole, so no column name can have broken out of its quotes.
    if read::settled(engine, &text).is_none() || statement_count(engine, &text) != 1 {
        return Err(AddToQueryError::Unreadable);
    }
    Ok(text)
}

/// Whether the level may change a very large number of `columns`. MariaDB caps a computed DOUBLE
/// or FLOAT in the temporary table it stores the level in, and cannot be told from MySQL here.
fn large_may_change(engine: Engine, columns: &[ColumnInfo]) -> bool {
    let floating = |column: &ColumnInfo| {
        let base = mysql_base(column.type_name());
        base.eq_ignore_ascii_case("double") || base.eq_ignore_ascii_case("float")
    };
    engine == Engine::Mysql && columns.iter().any(floating)
}

/// The clause that leaves no row out but makes the engine finish a derived table first, as its
/// word and its count; None for an engine whose results take no typed conditions.
fn level(engine: Engine) -> Option<(&'static str, &'static str)> {
    match engine {
        Engine::Postgres => Some(("OFFSET", "0")),
        Engine::Sqlite => Some(("LIMIT", "-1")),
        Engine::Mysql => Some(("LIMIT", "18446744073709551615")),
        Engine::Mssql
        | Engine::Duckdb
        | Engine::Libsql
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3 => None,
    }
}

/// Which names of a result still mean one column once the result is a derived table.
struct Names<'a> {
    engine: Engine,
    repeated: Vec<&'a str>,
}

impl<'a> Names<'a> {
    /// The names of `columns`. Refuses those the engine takes in no derived table or changes there.
    fn of(engine: Engine, columns: &'a [ColumnInfo]) -> Result<Self, AddToQueryError> {
        // SQLite makes another name of these even where a list gives the names.
        let boolean =
            |name: &&str| name.eq_ignore_ascii_case("true") || name.eq_ignore_ascii_case("false");
        if engine == Engine::Sqlite
            && let Some(name) = columns.iter().map(ColumnInfo::name).find(boolean)
        {
            return Err(AddToQueryError::Renamed {
                column: name.to_owned(),
            });
        }
        let key = |name: &str| {
            if engine == Engine::Postgres {
                name.to_owned()
            } else {
                name.to_ascii_lowercase()
            }
        };
        let mut seen = HashSet::new();
        let repeated: Vec<&str> = columns
            .iter()
            .map(ColumnInfo::name)
            .filter(|name| !seen.insert(key(name)))
            .collect();
        // MySQL takes no derived table with two columns of one name.
        match repeated.first() {
            Some(name) if engine == Engine::Mysql => Err(AddToQueryError::Duplicate {
                column: (*name).to_owned(),
            }),
            _ => Ok(Self { engine, repeated }),
        }
    }

    /// Whether the engine takes `a` and `b` for one name.
    fn same(&self, a: &str, b: &str) -> bool {
        if self.engine == Engine::Postgres {
            a == b
        } else {
            a.eq_ignore_ascii_case(b)
        }
    }

    /// Whether `name` may be more than one column. SQLite renames the second `id` to `id:1`, so
    /// beside a repeated name one of that form may be either.
    fn unclear(&self, name: &str) -> bool {
        self.repeated.iter().any(|other| self.same(other, name))
            || (self.engine == Engine::Sqlite && !self.repeated.is_empty() && numbered(name))
    }
}

/// Whether `name` ends in `:` and digits.
fn numbered(name: &str) -> bool {
    name.rsplit_once(':')
        .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}
