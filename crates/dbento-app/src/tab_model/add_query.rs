//! The column filters over a query's loaded rows as a new query: when the tab may offer that, and
//! the text it hands over. A child module, so it reads `TabModel`'s private state.

use dbento_core::{AddToQueryError, Writes, add_to_query, adds_to_query};

use super::TabModel;
use crate::ddl_handover::HandOver;
use crate::labels::sentence;

/// Why a result's column filters did not go into its query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddRefused {
    /// The result was closed or replaced.
    Gone,
    /// A run goes on, and what it does to the session is only known at its end.
    Running,
    /// The tab connected anew since, perhaps to another database.
    EarlierConnection,
    /// The session it ran on was changed, so a new one may read the query differently.
    SessionChanged,
    /// The query or a filter does not take it.
    Query(AddToQueryError),
}

impl std::fmt::Display for AddRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Gone => "This result is no longer there.",
            Self::Running => "Wait for the run to finish first.",
            Self::EarlierConnection => {
                "This result came from an earlier connection. Run the query again."
            }
            Self::SessionChanged => {
                "This tab changed its session (SET, USE or a temporary table), which a new tab would not have."
            }
            Self::Query(why) => return f.write_str(&sentence(&why.to_string())),
        })
    }
}

impl std::error::Error for AddRefused {}

impl TabModel {
    /// Whether result `stmt` has a filter that could go into its query.
    pub fn offers_add_to_query(&self, stmt: usize) -> bool {
        self.open_result(stmt).is_some_and(|r| {
            r.store.is_filtered() && r.plan.is_none() && r.engine.is_some_and(adds_to_query)
        })
    }

    /// The query of result `stmt` with the text now in each column field as a condition, for a
    /// new tab that does not run it. Refuses what could mean something else there.
    pub fn add_to_query(&self, stmt: usize) -> Result<HandOver, AddRefused> {
        let result = self.open_result(stmt).ok_or(AddRefused::Gone)?;
        if self.running() {
            return Err(AddRefused::Running);
        }
        if result.epoch != self.epoch {
            return Err(AddRefused::EarlierConnection);
        }
        // Generations only grow, so this also covers a changed session that has ended since.
        if (self.changed_session).is_some_and(|changed| result.session_gen <= changed) {
            return Err(AddRefused::SessionChanged);
        }
        let engine = (result.engine).ok_or(AddRefused::Query(AddToQueryError::Engine))?;
        let config = (self.spec.workspace.connection(&self.spec.connection))
            .ok_or(AddRefused::Gone)?
            .into_owned();
        // The result's own text can hold SQLite's NULL for a placeholder; the run's text never does.
        let query = self.rerun_sql(result).ok_or(AddRefused::Gone)?;
        let columns = result.store.columns();
        let filters: Vec<_> = (0..columns.len())
            .filter_map(|col| Some((col, result.store.column_field(col)?.text())))
            .collect();
        let writes = result.writes.unwrap_or(Writes::Unknown);
        let sql =
            add_to_query(engine, &query, writes, columns, &filters).map_err(AddRefused::Query)?;
        Ok(HandOver {
            config,
            sql,
            run: false,
            reads_only: true,
        })
    }
}
