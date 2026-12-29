//! The result count: which shown result offers Count, why one is off, the running count and
//! how it ended. A child module, so it reads `TabModel`'s private state.

use std::time::{Instant, SystemTime};

use dbento_core::export::{Availability, CountError, CountJob, CountSummary, result_count};
use dbento_core::{Engine, Writes};
use gpui_kit::Context;

use super::{CapView, StatementResult, TabModel};
use crate::browse::BrowseState;
use crate::results_pane::format_rows;
use crate::runner::{Command, CountFailed, StatementEnd};

/// Where one result's count stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountState {
    /// No count has run on this result.
    Idle,
    /// Count `id` runs.
    Counting {
        /// The count's id, which its events carry.
        id: u64,
        /// Rows seen so far; stays 0 for a browse.
        rows: u64,
        /// When it was sent, for the elapsed time.
        started: Instant,
    },
    /// The exact total.
    Done {
        /// Rows in the counted result.
        rows: u64,
        /// Result sets after the counted one.
        extra_results: u32,
        /// When the count ended.
        at: SystemTime,
        /// Counted before a commit this tab made since.
        stale: bool,
    },
    /// Why it gave no total; a timeout reads "timed out after N rows".
    Failed(String),
    /// Cancelled; 0 for a browse, whose one `count(*)` has no partial figure.
    Cancelled {
        /// Rows seen before the cancel.
        at_least: u64,
    },
}

/// Count's tooltip on a session that cannot hold the re-run to read-only.
pub const COUNT_NOT_ENFORCED: &str = "this session cannot count read-only";
/// Count's tooltip on a statement that writes.
pub const COUNT_WRITES: &str = "the statement writes";
/// Count's tooltip while a statement of the run is still executing.
pub const COUNT_BUSY: &str = "wait for the run to finish";
/// Count's tooltip while the result's rows still stream in: a pause, a fill, a fetch or a
/// continuation.
pub const COUNT_LOADING: &str = "rows are still loading";
/// Count's tooltip while the tab's transaction is open.
pub const COUNT_IN_TXN: &str = "commit or roll back first";
/// A count's end when the session that produced the result has gone.
pub const COUNT_SESSION_REOPENED: &str =
    "the session that produced this result has closed; run the statement again, then count";
/// The notice when the runner refused a count because the result was still running or loading.
pub const COUNT_REFUSED: &str = "Count did not start: the result is still running or loading";
/// Count's tooltip on a result that already holds every row.
pub const COUNT_ALL_LOADED: &str = "every row is loaded";
/// Count's tooltip with no result shown.
pub const COUNT_NO_RESULT: &str = "run a query first";
/// Count's tooltip on an engine whose results cannot be counted.
pub const COUNT_UNSUPPORTED: &str = "this connection cannot count rows";
/// Count's tooltip on a result without rows: a write, DDL or a failure.
pub const COUNT_NOTHING: &str = "this result has no rows to count";
/// Count's tooltip while a whole-result export holds the session.
pub const COUNT_EXPORTING: &str = "wait for the export to finish";
/// Count's tooltip while the tab's connection no longer matches the workspace.
pub const COUNT_FENCED: &str = "the connection changed in the workspace";
/// Count's tooltip on a result from a session that has since closed or been replaced.
pub const COUNT_RERUN: &str = "run the statement again first";
/// Count's tooltip on a result whose statement failed partway.
pub const COUNT_FAILED: &str = "the statement failed";

/// A finished total a new count would replace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EarlierCount {
    /// The rows it counted.
    pub rows: u64,
    /// When it ended.
    pub at: SystemTime,
    /// Counted before a commit this tab made since.
    pub stale: bool,
}

/// The toolbar Count's state for the shown result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountTool {
    /// A count may start on result `ix`; `closes` is the result whose open stream it closes;
    /// `done` is the earlier total and when it was taken.
    Ready {
        /// The result a click counts.
        ix: usize,
        /// The result whose parked stream the count closes.
        closes: Option<usize>,
        /// The earlier total and when it ended.
        done: Option<EarlierCount>,
    },
    /// A count runs on result `ix`; a click cancels it.
    Counting {
        /// The counted result.
        ix: usize,
    },
    /// Off, with why.
    Off(&'static str),
}

impl TabModel {
    /// The count job for result `stmt`, or the reason it is refused; None when the result has
    /// no count to offer, and `count_tool` then words why from the result itself.
    pub fn count_offer(&self, stmt: usize) -> Option<Result<CountJob, &'static str>> {
        match self.count_offer_state(stmt)? {
            Ok(()) => self.count_job(stmt).map(Ok),
            Err(reason) => Some(Err(reason)),
        }
    }

    /// The toolbar Count's state for result `shown`. A running count wins wherever it runs, so
    /// a click can always cancel it; otherwise an offer is Ready and a refusal says why.
    pub fn count_tool(&self, shown: Option<usize>) -> CountTool {
        if let Some(ix) = self.counting() {
            return CountTool::Counting { ix };
        }
        let Some((ix, r)) = shown.and_then(|ix| Some((ix, self.open_result(ix)?))) else {
            return CountTool::Off(COUNT_NO_RESULT);
        };
        match self.count_offer_state(ix) {
            Some(Ok(())) => CountTool::Ready {
                ix,
                closes: self.parked_at_cap().and_then(|stmt| {
                    self.results
                        .iter()
                        .position(|r| r.stmt == stmt && !r.closed)
                }),
                done: if let CountState::Done {
                    rows, at, stale, ..
                } = r.count
                {
                    Some(EarlierCount { rows, at, stale })
                } else {
                    None
                },
            },
            Some(Err(reason)) => CountTool::Off(reason),
            // A write's result also ends Complete, so its missing columns speak first.
            None if r.store.columns().is_empty() => CountTool::Off(COUNT_NOTHING),
            None if matches!(r.store.end(), Some(StatementEnd::Complete(_))) => {
                CountTool::Off(COUNT_ALL_LOADED)
            }
            None if matches!(
                r.engine,
                Some(Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3)
            ) =>
            {
                CountTool::Off(COUNT_UNSUPPORTED)
            }
            None => CountTool::Off(self.count_refusal(r)),
        }
    }

    // Why `rerunnable` or a settling browse refused a result that has rows: work holding the
    // session, a fenced or replaced session, or a failure. Anything else has no rows to count.
    fn count_refusal(&self, r: &StatementResult) -> &'static str {
        if matches!(r.store.end(), Some(StatementEnd::Failed(_))) {
            COUNT_FAILED
        } else if self.export.is_some() {
            COUNT_EXPORTING
        } else if self.fence.is_some() {
            COUNT_FENCED
        } else if self.closed
            || !self.connected
            || r.epoch != self.epoch
            || r.session_gen != self.session_gen
        {
            COUNT_RERUN
        } else if self.browses()
            && r.stmt == 0
            && (self.target_pending.is_some() || self.deferred_target.is_some())
        {
            COUNT_LOADING
        } else {
            COUNT_NOTHING
        }
    }

    /// A finished, current total of result `ix`: Done, not stale, and not below the rows
    /// the result already holds.
    pub fn known_total(&self, ix: usize) -> Option<u64> {
        let r = self.open_result(ix)?;
        if let CountState::Done {
            rows, stale: false, ..
        } = r.count
            && rows >= r.store.rows()
        {
            Some(rows)
        } else {
            None
        }
    }

    /// `count_offer` without building the job, so a render can ask it without allocating.
    /// A shown browse already ran its filter, so its count(*) builds too.
    pub fn count_offer_state(&self, stmt: usize) -> Option<Result<(), &'static str>> {
        let (r, engine) = self.rerunnable(stmt)?;
        if matches!(
            r.store.end(),
            Some(StatementEnd::Complete(_) | StatementEnd::Failed(_))
        ) || matches!(
            engine,
            Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3
        ) {
            return None;
        }
        let writes = if self.browses() {
            self.counted_browse(stmt)?;
            Writes::No
        } else {
            r.writes.unwrap_or(Writes::Unknown)
        };
        if let Some(reason) = self.busy() {
            return Some(Err(reason));
        }
        // Any refusal but a write is one the session cannot enforce.
        let availability = result_count(engine, self.read_only_level, writes);
        Some(if availability == Availability::Writes {
            Err(COUNT_WRITES)
        } else if availability != Availability::Offered {
            Err(COUNT_NOT_ENFORCED)
        } else if self.txn.open() {
            Err(COUNT_IN_TXN)
        } else {
            Ok(())
        })
    }

    // A browse counts its table with one count(*); any other result re-runs its own text.
    fn count_job(&self, stmt: usize) -> Option<CountJob> {
        if self.browses() {
            let state = self.counted_browse(stmt)?;
            return CountJob::browse(state.target(), state.browse()).ok();
        }
        let r = self.results.get(stmt)?;
        Some(CountJob::new(self.rerun_sql(r)?).with_params(self.run_params.clone()))
    }

    // The browse a count of result `stmt` would count: only the first result, once its
    // target has settled.
    fn counted_browse(&self, stmt: usize) -> Option<&BrowseState> {
        self.browse.as_ref().filter(|_| {
            stmt == 0 && self.target_pending.is_none() && self.deferred_target.is_none()
        })
    }

    /// Sends Command::Count for result `stmt`; false unless count_offer(stmt) is Some(Ok).
    pub fn start_count(&mut self, stmt: usize, cx: &mut Context<Self>) -> bool {
        let (Some(Ok(job)), Some(runner)) = (self.count_offer(stmt), &self.runner) else {
            return false;
        };
        let Some(result) = self.results.get_mut(stmt) else {
            return false;
        };
        self.count_ids += 1;
        let id = self.count_ids;
        runner.send(Command::Count {
            count_id: id,
            session_gen: result.session_gen,
            job,
        });
        self.count_before = Some((id, result.count.clone()));
        result.count = CountState::Counting {
            id,
            rows: 0,
            started: Instant::now(),
        };
        self.count_scalar = self.browses();
        cx.notify();
        true
    }

    /// Asks the runner to cancel the running count; its `CountDone` then ends it.
    pub fn cancel_count(&mut self) {
        let id = self.results.iter().find_map(|r| {
            if let CountState::Counting { id, .. } = r.count {
                Some(id)
            } else {
                None
            }
        });
        if let (Some(count_id), Some(r)) = (id, &self.runner) {
            r.send(Command::CancelCount { count_id });
        }
    }

    /// The index of the result whose count is running.
    pub fn counting(&self) -> Option<usize> {
        self.results
            .iter()
            .position(|r| matches!(r.count, CountState::Counting { .. }))
    }

    // Shared gate of `whole_export` and `count_offer`: result `stmt` shows its statement's own
    // rows, came from the open, unfenced session of this epoch, and nothing else holds it.
    pub(super) fn rerunnable(&self, stmt: usize) -> Option<(&StatementResult, Engine)> {
        let r = self.open_result(stmt)?;
        let plain = !r.store.columns().is_empty()
            && r.plan.is_none()
            && self.key_view.is_none()
            && self.object_view.is_none()
            && self.message_view.is_none();
        let same_session =
            r.epoch == self.epoch && self.connected && r.session_gen == self.session_gen;
        let free = !self.closed
            && self.fence.is_none()
            && self.export.is_none()
            && self.counting().is_none();
        (plain && same_session && free).then_some((r, r.engine?))
    }

    // Why the session cannot take a count or export now: rows still streaming in come first,
    // since `running()` is also true while a fetch or continuation streams. `append` outlives
    // its continuation, and a continuation parked at its cap is idle, so only one `running()`
    // still streams is loading.
    pub(super) fn busy(&self) -> Option<&'static str> {
        let loading = self.paused().is_some()
            || self.filling()
            || self.cap.as_ref().is_some_and(|c| c.fetching)
            || (self.running() && self.append.is_some());
        if loading {
            Some(COUNT_LOADING)
        } else if self.running() {
            Some(COUNT_BUSY)
        } else {
            None
        }
    }

    // SQLite reports a bound statement's text with NULL for each placeholder, so a run with
    // values re-runs its own slice of the run text, placeholders and all.
    pub(super) fn rerun_sql(&self, r: &StatementResult) -> Option<String> {
        Some(match &self.run_text {
            Some((engine, text)) if !self.run_params.is_empty() => text
                [super::result_ranges(*engine, text).get(r.stmt)?.clone()]
            .trim()
            .to_owned(),
            Some(_) | None => r.sql.clone(),
        })
    }

    /// Whether `stmt` is parked, so a re-run of it also stops its fetch.
    pub(crate) fn parked_result(&self, stmt: usize) -> bool {
        matches!(self.cap_view(stmt), Some(CapView::Parked { .. })) || self.paused == Some(stmt)
    }

    // The running count `id`'s result, while it still belongs to this epoch and session; a
    // re-run's new results never match, so a late event is dropped.
    fn counted(&mut self, id: u64) -> Option<&mut CountState> {
        let (epoch, session_gen) = (self.epoch, self.session_gen);
        self.results
            .iter_mut()
            .find(|r| {
                r.epoch == epoch
                    && r.session_gen == session_gen
                    && matches!(r.count, CountState::Counting { id: got, .. } if got == id)
            })
            .map(|r| &mut r.count)
    }

    pub(super) fn count_progress(&mut self, id: u64, seen: u64) {
        // A browse's tally is its one scalar row, not a partial count.
        let scalar = self.count_scalar;
        if let Some(CountState::Counting { rows, .. }) = self.counted(id)
            && !scalar
        {
            *rows = seen;
        }
    }

    pub(super) fn count_done(&mut self, id: u64, result: Result<CountSummary, CountFailed>) {
        let scalar = self.count_scalar;
        // Only this count's own end takes its earlier state; another id's late end leaves it.
        let before = match self.count_before.take() {
            Some((was, earlier)) if was == id => Some(earlier),
            other => {
                self.count_before = other;
                None
            }
        };
        let busy = matches!(result, Err(CountFailed::Busy));
        let end = match result {
            Ok(s) => CountState::Done {
                rows: s.rows,
                extra_results: s.extra_results,
                at: SystemTime::now(),
                stale: false,
            },
            Err(CountFailed::Count(CountError::Cancelled { rows })) => CountState::Cancelled {
                at_least: if scalar { 0 } else { rows },
            },
            Err(CountFailed::Count(CountError::TimedOut { .. })) if scalar => {
                CountState::Failed("timed out".to_owned())
            }
            Err(CountFailed::Count(CountError::TimedOut { rows })) => {
                CountState::Failed(format!("timed out after {}", format_rows(rows)))
            }
            Err(CountFailed::SessionReopened) => {
                CountState::Failed(COUNT_SESSION_REOPENED.to_owned())
            }
            Err(CountFailed::Count(e)) => CountState::Failed(e.to_string()),
            // A refused count never ran, so the result keeps the count it showed before.
            Err(CountFailed::Busy) => before.unwrap_or(CountState::Idle),
        };
        let Some(state) = self.counted(id) else {
            return;
        };
        *state = end;
        if busy {
            self.notice = Some(COUNT_REFUSED.into());
        }
    }

    // Ends a running count that will hear nothing more from its runner, as `end` words it from
    // the rows seen so far.
    pub(super) fn end_count(&mut self, end: impl FnOnce(u64) -> CountState) {
        self.count_before = None;
        if let Some(r) = self
            .results
            .iter_mut()
            .find(|r| matches!(r.count, CountState::Counting { .. }))
            && let CountState::Counting { rows, .. } = r.count
        {
            r.count = end(rows);
        }
    }
}
