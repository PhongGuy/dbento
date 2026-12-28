//! Result count: the whole-result export's read-only re-run, with every row counted as it
//! streams past and then dropped.

use super::{
    Availability, Disarm, End, ExportCancel, ExportProgress, Pumped, Scalar, Sink, Want, failed,
    pump, restore, told_first, whole_result_export,
};
use crate::export::{ExportError, ExportRefusal};
use crate::rowedit::{Browse, BrowseError, EditTarget, browse_count_sql};
use crate::{Engine, ExecuteError, ParamValues, ReadOnlyEnforcement, Session, Writes};

/// Whether a result count may re-run a statement: as `whole_result_export`, but never on
/// MongoDB, Redis, DynamoDB or S3.
pub fn result_count(
    engine: Engine,
    enforcement: Option<ReadOnlyEnforcement>,
    writes: Writes,
) -> Availability {
    if never_counts(engine) {
        Availability::NotEnforced
    } else {
        whole_result_export(engine, enforcement, writes)
    }
}

/// The document, key-value and object stores have no row count worth re-running for.
fn never_counts(engine: Engine) -> bool {
    matches!(
        engine,
        Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3
    )
}

/// One statement to re-run read-only and count.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct CountJob {
    sql: String,
    params: ParamValues,
    /// The statement returns the count itself as its one cell.
    scalar: bool,
}

impl CountJob {
    /// Counts the rows `sql` streams.
    pub fn new(sql: impl Into<String>) -> Self {
        Self {
            sql: sql.into(),
            params: ParamValues::default(),
            scalar: false,
        }
    }

    /// Counts `browse` on `target` with one `count(*)`; fails as `browse_count_sql` does.
    pub fn browse(target: &EditTarget, browse: &Browse) -> Result<Self, BrowseError> {
        browse_count_sql(target, browse).map(Self::scalar_sql)
    }

    /// Reads the count from `sql`'s one cell, so a test can feed the scalar path any shape.
    #[cfg(test)]
    pub(crate) fn scalar(sql: impl Into<String>) -> Self {
        Self::scalar_sql(sql.into())
    }

    fn scalar_sql(sql: String) -> Self {
        Self {
            scalar: true,
            ..Self::new(sql)
        }
    }

    /// The values the result's run bound; the re-run binds those its statement takes.
    pub fn with_params(mut self, params: ParamValues) -> Self {
        self.params = params;
        self
    }
}

/// What a count found.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CountSummary {
    /// Rows in the counted result.
    pub rows: u64,
    /// Result sets after the counted one, reported rather than counted.
    pub extra_results: u32,
}

/// Why a count gave no total.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum CountError {
    /// The statement may not be counted.
    #[error("{0}")]
    Refused(CountRefusal),
    /// Cancelled after `rows` rows.
    #[error("cancelled after {rows} rows")]
    Cancelled {
        /// Rows counted before the cancel.
        rows: u64,
    },
    /// The statement timeout ended it after `rows` rows.
    #[error("timed out after {rows} rows")]
    TimedOut {
        /// Rows counted before the timeout.
        rows: u64,
    },
    /// The statement failed.
    #[error("{0}")]
    Execute(ExecuteError),
    /// A browse count's one cell was not a non-negative whole number.
    #[error("the count was not a whole number")]
    NotACount,
    /// The connection went away mid-count.
    #[error("the session was lost: {0}")]
    SessionLost(ExecuteError),
}

/// Why a statement may not be counted, decided before it runs.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CountRefusal {
    /// The engine never counts (MongoDB, Redis, DynamoDB, S3).
    #[error("this engine has no count")]
    Engine,
    /// The statement writes.
    #[error("the statement writes")]
    Writes,
    /// The session cannot enforce read-only for it.
    #[error("this session cannot run it read-only")]
    NotEnforced,
    /// A transaction is open on the session.
    #[error("commit or roll back first")]
    OpenTransaction,
    /// The session holds table locks.
    #[error("unlock the tables first")]
    TablesLocked,
    /// The text holds more or fewer than one statement.
    #[error("count runs one statement")]
    NotOneStatement,
    /// The statement returns no result columns.
    #[error("the statement returns no rows")]
    NoColumns,
    /// The run bound values this engine cannot bind.
    #[error("this engine cannot bind the run's parameters")]
    ParamsUnsupported,
}

/// Re-runs `job`'s one statement read-only on `session` and counts its rows without keeping
/// them; the session is settled and its read-only mode undone however the count ends.
pub async fn count_statement(
    session: &mut Session,
    job: CountJob,
    cancel: &ExportCancel,
    progress: &(dyn Fn(ExportProgress) + Send + Sync),
) -> Result<CountSummary, CountError> {
    // Refused before the read-only setup, which on Redis would answer for a MULTI first.
    if never_counts(session.engine()) {
        return Err(CountError::Refused(CountRefusal::Engine));
    }
    let server = session.cancel_handle();
    cancel.arm(server.clone());
    let _disarm = Disarm(cancel);
    let mode = session.begin_read_only().await.map_err(|e| counted(e, 0))?;
    let pumped = pump(
        session,
        &job.sql,
        &job.params,
        Want::Count { scalar: job.scalar },
        &mode,
        cancel,
        &server,
        progress,
    )
    .await;
    // A lost session beats every other outcome: the caller has to reopen it.
    if let Some(e) = told_first(&pumped, restore(session, mode).await) {
        return Err(CountError::SessionLost(e));
    }
    let Pumped { sink, rows, end } = pumped.map_err(|e| counted(e, 0))?;
    match end {
        End::Finished { extra_results } if !cancel.is_cancelled() => {
            let rows = match sink {
                Sink::Scalar(Scalar::Value(n)) => n,
                Sink::Scalar(Scalar::Empty | Scalar::NotACount) => {
                    return Err(CountError::NotACount);
                }
                Sink::Count | Sink::File { .. } => rows,
            };
            Ok(CountSummary {
                rows,
                extra_results,
            })
        }
        End::Finished { .. } | End::Cancelled | End::Full | End::WriterGone => {
            Err(CountError::Cancelled { rows })
        }
        End::Failed(e) => Err(counted(failed(e, cancel, rows), rows)),
    }
}

/// The count's answer for an export error met after `rows` rows. A counter writes no file,
/// so the writer's own errors cannot arise; one that did is reported, never a panic.
fn counted(e: ExportError, rows: u64) -> CountError {
    match e {
        ExportError::Refused(r) => CountError::Refused(refusal(r)),
        ExportError::Execute(ExecuteError::Timeout) => CountError::TimedOut { rows },
        ExportError::Execute(e) => CountError::Execute(e),
        ExportError::Cancelled { rows } => CountError::Cancelled { rows },
        ExportError::SessionLost(e) => CountError::SessionLost(e),
        e @ (ExportError::Io { .. }
        | ExportError::Destination(_)
        | ExportError::TooManyColumns { .. }
        | ExportError::Xlsx { .. }) => CountError::Execute(ExecuteError::Unsupported {
            reason: e.to_string(),
        }),
    }
}

/// The count's refusal for the export's of the same name.
fn refusal(r: ExportRefusal) -> CountRefusal {
    match r {
        ExportRefusal::Writes => CountRefusal::Writes,
        ExportRefusal::NotEnforced => CountRefusal::NotEnforced,
        ExportRefusal::OpenTransaction => CountRefusal::OpenTransaction,
        ExportRefusal::TablesLocked => CountRefusal::TablesLocked,
        ExportRefusal::NotOneStatement => CountRefusal::NotOneStatement,
        ExportRefusal::NoColumns | ExportRefusal::ColumnsChanged => CountRefusal::NoColumns,
        ExportRefusal::ParamsUnsupported => CountRefusal::ParamsUnsupported,
        // Only a file export opts into these; a count never sets them.
        ExportRefusal::Category(_) | ExportRefusal::ObjectRead => CountRefusal::NotEnforced,
    }
}
