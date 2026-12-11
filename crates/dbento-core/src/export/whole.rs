//! Whole-result export: re-running a result's statement under database-enforced read-only.

use crate::{Engine, ReadOnlyEnforcement, Writes};

/// Whether a whole-result export may re-run a statement.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// The re-run is offered.
    Offered,
    /// The statement writes, so it is never re-run.
    Writes,
    /// The session cannot hold the re-run to read-only.
    NotEnforced,
}

/// Whether a whole-result export of a statement classified `writes` can run on a session of
/// `engine` at read-only `enforcement` (`None` = writable).
pub fn whole_result_export(
    engine: Engine,
    enforcement: Option<ReadOnlyEnforcement>,
    writes: Writes,
) -> Availability {
    // A writable session is enforced only where core can wrap one statement in the database's
    // own read-only mode; the key-value and object stores never re-run a result at all.
    let enforced = match engine {
        Engine::Redis | Engine::Dynamodb | Engine::S3 => false,
        Engine::Postgres | Engine::Sqlite => {
            matches!(enforcement, None | Some(ReadOnlyEnforcement::Database))
        }
        Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Libsql => enforcement == Some(ReadOnlyEnforcement::Database),
    };
    match (enforced, writes) {
        (false, Writes::No | Writes::Yes | Writes::Unknown) => Availability::NotEnforced,
        (true, Writes::Yes) => Availability::Writes,
        (true, Writes::No | Writes::Unknown) => Availability::Offered,
    }
}

#[cfg(test)]
mod tests;
