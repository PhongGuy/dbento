//! A query tab's state: its runner, the current run's statements and any pending question.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_channel::Receiver;
use dbento_core::ddl::may_change_schema;
use dbento_core::export::{
    Availability, ExportError, ExportFormat, ExportOptions, whole_result_export,
};
use dbento_core::message::{MessageError, MessageRead, SourceRef};
use dbento_core::{
    Applied, ApplyError, Browse, BrowseError, CancelHandle, CellRef, Change, ChangeOutcome,
    ColumnFilter, ColumnInfo, ConnectError, EditBatch, EditTarget, EditValue, Engine, ExecuteError,
    ExplainMode, ExplainOutput, ExplainRequest, ForeignKey, HistoryEntry, HistoryOutcome, KeyKind,
    Keyset, Outcome, ParamValues, Placeholder, PrintSettings, ReadOnlyEnforcement, RelationRef,
    RereadError, ResultBatch, RowKey, Sort, SortValue, TxnState, Unguarded, Workspace,
    WriteQuestion, Writes, browse_sql, changes_session, keyset_fits, keyset_refusal, render_sql,
    render_sql_loaded, result_ranges, statement_count,
};
use gpui_kit::{App, Context, Entity, EntityId, EventEmitter, Pixels, Task};

use crate::browse::{self, BrowseEvent, BrowseState, EditBlock};
use crate::catalog::catalog_options;
use crate::export::{EXPORT_REFUSED, ExportEnd, SESSION_REOPENED, land_error_text};
use crate::grid::{ColumnView, cell_display, fit_width_at};
use crate::history::{HistoryLog, history_outcome};
use crate::host_keys::{Gated, with_trust};
use crate::key_view::KeyView;
use crate::link::{ConnectFailure, LinkNews, LinkState, stamp};
use crate::message_view::{
    Follow, GroupRow, MESSAGE_PAGE, MessageView, Panel, RING_BYTES, RING_ROWS, group_text,
    pending_text,
};
use crate::object_view::{ObjectView, PreviewMode};
use crate::parks;
use crate::results::{OwnLimit, ResultLedger, ResultStore, own_pause};
use crate::runner::{
    self, AppLimits, Command, Event, ExportFailed, KeyValueAnswer, MessageAnswer, MessageCall,
    MessageReply, ParkEnd, Runner, RunnerSpec, RunnerTuning, SourceColumns, StatementEnd, StopNews,
    StopReason,
};
use crate::schema_tree::select_text;
use crate::settings;
use crate::ssh::{connect_message, failure_text, not_trusted_text, unknown_key};
use crate::staged::{self, EditHistory, GridRow, StagedEdits};
use crate::tokio_bridge;
use crate::txn::{self, TabTxn, TxnClock};
use dbento_core::TransactionMode;

mod add_query;
mod late_write;
mod loaded_filter;
mod quit_end;
mod tab_close;
mod tab_count;
mod tab_filter;
mod tab_question;
mod tab_txn;

use loaded_filter::{Resting, SortingIn};
use tab_filter::{Refusal, filtered, not_editable_reason};

pub(crate) use tab_question::showing;

pub use add_query::AddRefused;
pub use loaded_filter::{FILTER_DEBOUNCE, SORTING_IN_DELAY, filter_hint};
pub use tab_count::{
    COUNT_ALL_LOADED, COUNT_BUSY, COUNT_EXPORTING, COUNT_FAILED, COUNT_FENCED, COUNT_IN_TXN,
    COUNT_LOADING, COUNT_NO_RESULT, COUNT_NOT_ENFORCED, COUNT_NOTHING, COUNT_REFUSED, COUNT_RERUN,
    COUNT_SESSION_REOPENED, COUNT_UNSUPPORTED, COUNT_WRITES, CountState, CountTool, EarlierCount,
};

/// The row limits the `row-limit` button cycles through; None leaves only the memory budget.
pub const ROW_LIMITS: [Option<u64>; 5] = [
    Some(1_000),
    Some(10_000),
    Some(100_000),
    Some(1_000_000),
    None,
];

/// The first `ROW_LIMITS` step above `cap`; None above the largest step or with no cap.
pub fn raise_target(cap: Option<u64>) -> Option<u64> {
    ROW_LIMITS
        .iter()
        .flatten()
        .copied()
        .find(|&l| cap.is_some_and(|c| l > c))
}

/// The limit Run again uses: the smallest ROW_LIMITS step at or above a known `total` up to
/// the largest step, else `raise_target(cap)`. A total at or below `cap` is out of date.
pub fn run_again_limit(cap: Option<u64>, total: Option<u64>) -> Option<u64> {
    let holds = total
        .filter(|&t| cap.is_some_and(|c| t > c))
        .and_then(|t| ROW_LIMITS.iter().flatten().copied().find(|&l| l >= t));
    holds.or_else(|| raise_target(cap))
}

/// At most `max_rows` rows of `sql`'s one statement, read on `session`.
async fn read_rows(
    session: &mut dbento_core::Session,
    sql: &str,
    max_rows: u64,
) -> Result<ResultStore, String> {
    let mut script = session.script(sql);
    let pending = match script.next().await {
        Some(pending) => pending.map_err(|e| e.to_string())?,
        None => return Err("no statement to run".into()),
    };
    let mut limits = dbento_core::Limits::default();
    limits.max_rows = Some(max_rows);
    let mut stream = pending.execute(limits).await.map_err(|e| e.to_string())?;
    let mut store = ResultStore::new(stream.columns().into());
    while let Some(batch) = stream.next_batch().await.map_err(|e| e.to_string())? {
        store.push(batch);
    }
    Ok(store)
}

/// How long a COMMIT waits for reads parked on its SQLite file to let go; the busy timeout
/// then still covers a reset in flight.
pub(crate) const RELEASE_WAIT: Duration = Duration::from_secs(5);

/// How a failed reload's notice begins, so a later successful one can clear it.
const RELOAD_FAILED: &str = "Could not reload";
const KEY_UNWRITABLE: &str = "a row's key cannot be written as SQL";
const STILL_LOADING: &str = "The table is still loading; stop it to run something else";
const LOAD_DISCONNECTED: &str = "disconnected before the table loaded";
const LOAD_STOPPED: &str = "stopped before the table loaded";
const LOAD_FENCED: &str = "the connection changed before the table loaded";

// A described table, its foreign keys and the settings generation it was described under, or why
// there is no description.
type Landed = Result<(EditTarget, Vec<ForeignKey>, Option<u64>), NotLanded>;

/// Why a table has no description.
enum NotLanded {
    /// The database or its session said no.
    Failed(String),
    /// The load was ended before an answer.
    Cut(&'static str),
}

impl NotLanded {
    fn why(&self) -> &str {
        match self {
            Self::Failed(why) => why,
            Self::Cut(why) => why,
        }
    }
}

/// The notice of a browse loaded again because its table's columns changed under it.
pub const COLUMNS_RELOADED: &str =
    "The table's columns changed since it loaded, so it was loaded again.";

/// The notice of a column change found while something held the rows; saving stays off until a
/// fresh load.
pub const COLUMNS_BLOCKED: &str = "The table's columns changed since it loaded. Saving is off \
    so no staged edit lands on the wrong column; run the table again to load it fresh.";

/// The notice of rows kept, with what is typed over them, in place of the run a commit owed them.
pub const ROWS_BEFORE_COMMIT: &str = "These rows were loaded before your last commit. Saving is \
    off so no edit lands on the wrong row; copy what you typed, then run the table again.";

/// Why rows take no save after a COMMIT whose outcome is not known.
pub const ROWS_SAVE_UNKNOWN: &str = "It is not known whether your last save went through. Saving \
    is off so nothing is saved twice; copy what you typed, then run the table again to check.";

/// Why rows take no save once the transaction they were loaded in has ended.
pub const ROWS_FROM_BLOCK: &str = "These rows were loaded in a transaction that has ended. Saving \
    is off so no edit lands on the wrong row; copy what you typed, then run the table again.";

/// Why rows take no save after a reconnect to other settings.
pub const ROWS_FROM_OLD_SETTINGS: &str = "These rows came from the connection's earlier settings. \
    Saving is off so no edit lands in the wrong place; copy what you typed, then run the table \
    again.";

/// Why rows take no save that were not, or not surely, printed as their table was described.
pub const ROWS_PRINTED_OTHERWISE: &str = "These rows may have been read under other session \
    settings than the table was described under. Saving is off so no edit lands in the wrong row; \
    copy what you typed, then run the table again.";

/// What the rows shown have outlived, so that their keys may name other rows by now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    /// This tab's own commit.
    Commit,
    /// A COMMIT of this tab's edits that may or may not have gone through.
    Unknown,
    /// The transaction they were loaded in.
    Block,
    /// The connection's settings, or its session's own, which a new session replaced.
    Connection,
    /// Nothing, but their keys print in another way than their table's description reads them.
    Printing,
}

impl Behind {
    // Why the rows take no save, and what to do about it.
    fn why(self) -> &'static str {
        match self {
            Behind::Commit => ROWS_BEFORE_COMMIT,
            Behind::Unknown => ROWS_SAVE_UNKNOWN,
            Behind::Block => ROWS_FROM_BLOCK,
            Behind::Connection => ROWS_FROM_OLD_SETTINGS,
            Behind::Printing => ROWS_PRINTED_OTHERWISE,
        }
    }
}

/// Why the browsed table is being described again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reload {
    /// Its columns changed; the run that follows says so.
    Columns,
    /// It was described under settings its next rows will not have; nothing to tell.
    Settings,
}

/// How long after the runner's own word on an overdue Stop the tab does without it.
const STOP_GRACE: Duration = Duration::from_secs(1);

/// What to say of a write that was cut before the database answered for it.
pub const CUT_WRITE: &str = "the write may or may not have been saved: it was cut short, so \
    check before running it again";

/// What to say of a statement ended by a late Stop that left its transaction open.
pub const HELD_WRITE: &str = "the transaction is still open and may hold this statement; roll \
    back to be sure it is gone";

/// What a statement's end leaves to say beyond the end itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum Aftermath {
    /// Nothing: its end says it all.
    #[default]
    Plain,
    /// A cancelled or timed-out write that surely saved nothing.
    NotSaved,
    /// A stopped or failed write that may have been saved, in the words to show.
    Unsure(String),
    /// It ran on after a Stop, which dropped its later rows.
    Dropped {
        /// All rows it returned; None when it did not run to its own end.
        returned: Option<u64>,
        /// What its end left open.
        block: DroppedIn,
    },
    /// A late Stop ended it, but its open transaction may hold it: [`HELD_WRITE`].
    Held,
    /// It ended well, then settling it failed with this message.
    Failed(String),
}

impl Aftermath {
    /// What the runner's own end `raw` of `sql`, one statement's text, leaves unsaid on `engine`.
    /// `writes` is None for a statement that never executed; `can_persist` says whether a stop
    /// there could leave changes behind, as `Event::Executing` told both.
    pub fn of(
        raw: &StatementEnd,
        engine: Option<Engine>,
        writes: Option<Writes>,
        can_persist: bool,
        sql: &str,
    ) -> Aftermath {
        let Some(writes) = writes else {
            return Aftermath::Plain;
        };
        match raw {
            StatementEnd::Failed(e) => {
                let Some(engine) = engine else {
                    let stopped = matches!(e, ExecuteError::Cancelled) && can_persist;
                    return stopped.then(cut_write).unwrap_or_default();
                };
                match e.unsure_write(engine, sql) {
                    Some(text) if can_persist => Aftermath::Unsure(text),
                    // The engine is sure to undo what it stops, which only a write needs told, or a
                    // COMMIT, which is no write itself.
                    None if e.undone_write(engine, sql).is_some()
                        && (writes != Writes::No || can_persist) =>
                    {
                        Aftermath::NotSaved
                    }
                    Some(_) | None => Aftermath::Plain,
                }
            }
            StatementEnd::Stopped {
                reason:
                    StopReason::User | StopReason::NewRun | StopReason::Closed | StopReason::Lost,
                ..
            } if can_persist => cut_write(),
            StatementEnd::Stopped { .. }
            | StatementEnd::Complete(_)
            | StatementEnd::Truncated(_)
            | StatementEnd::Skipped
            | StatementEnd::Planned => Aftermath::Plain,
        }
    }

    /// What the failure `e`, whose aftermath this is, reads as on `engine` where its code is not
    /// shown apart: the doubt it leaves, that it saved nothing, else the error's own words.
    pub(crate) fn failure_text(&self, e: &ExecuteError, engine: Option<Engine>) -> String {
        match (self, engine) {
            (Aftermath::Unsure(text), _) => e.with_code(text.clone()),
            (Aftermath::NotSaved, Some(engine)) => e.undone_text(engine),
            (
                Aftermath::Plain
                | Aftermath::NotSaved
                | Aftermath::Dropped { .. }
                | Aftermath::Held
                | Aftermath::Failed(_),
                _,
            ) => engine.map_or_else(|| e.to_string(), |engine| e.message_for(engine)),
        }
    }
}

fn cut_write() -> Aftermath {
    Aftermath::Unsure(CUT_WRITE.to_owned())
}

/// Where a statement ran whose later rows were dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DroppedIn {
    /// No transaction is left open.
    Alone,
    /// A transaction that is still to be committed.
    Block,
    /// The engine does not tell, or that transaction has ended since.
    Unclear,
}

/// How far a Stop of a write that reads on has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopStage {
    /// A Commit or Rollback already waits for its end, whose rows are kept while they keep coming.
    Waiting,
    /// Its remaining rows are read and dropped.
    Discarding,
    /// That takes long and goes on to keep a transaction; one more Stop ends it.
    Overdue {
        /// The transaction is surely open, rather than one the engine does not tell of.
        open: bool,
        /// The statement's changes stand and fall with that transaction.
        certain: bool,
    },
}

/// A Stop on its way through a paused write.
#[derive(Debug, Clone, Copy)]
struct StopSent {
    at: Instant,
    /// It came behind a Commit or Rollback, where the runner reads it only once the rows stop.
    behind: bool,
    /// The runner told that the write takes long, and whether a transaction is surely open.
    overdue: Option<bool>,
}

/// One statement of the current run.
pub struct StatementResult {
    /// The statement's index in the script.
    pub stmt: usize,
    /// Its text; for a statement that failed to prepare, its slice of the run's text.
    pub sql: String,
    /// The engine it ran on, which a later connection switch does not change.
    pub engine: Option<Engine>,
    /// The tab's [`TabModel::epoch`] it ran in; another epoch's session may be another database.
    pub epoch: u64,
    /// Its columns, rows and end.
    pub store: ResultStore,
    /// Execution time, once it has ended.
    pub elapsed: Option<Duration>,
    /// Where `sql` sits in the editor when the run came from it ([`statement_source`]).
    pub source: Option<Range<usize>>,
    /// Set when the statement was explained rather than run; such a result is never recorded.
    pub plan: Option<PlanResult>,
    /// Whether the statement may write, as its engine's parser told; None before it started.
    pub writes: Option<Writes>,
    /// The generation of the session it ran on, so a re-run can tell it is the same session.
    pub session_gen: u64,
    /// Where its result count stands.
    pub count: CountState,
    /// What its end leaves to say: a late failure, or what a stopped write kept.
    pub after: Aftermath,
    /// The user closed it: its rows are freed and nothing shows it, but its index, text and end
    /// stay, so later results keep their numbers. A failure told after the close clears this.
    pub closed: bool,
}

impl StatementResult {
    /// Whether what it left to say includes that its write may or may not have been saved.
    pub fn unsure(&self) -> bool {
        match &self.after {
            Aftermath::Plain
            | Aftermath::NotSaved
            | Aftermath::Dropped { .. }
            | Aftermath::Held => false,
            Aftermath::Unsure(_) => true,
            Aftermath::Failed(message) => Self::says_unsure(message),
        }
    }

    // Whether `message` tells that doubt itself; libSQL and SQL Server word a stopped write their
    // own way and give the advice alone, and an escape has its own words. It is asked while
    // drawing, so it reads the message and never parses the statement.
    fn says_unsure(message: &str) -> bool {
        message.contains("may or may not have")
            || message.contains("check before running it again")
            || message.contains("so it may have changed data")
    }

    // Keeps a late failure beside its rows and its own end. Its doubt is decided here, once, and
    // kept in the message.
    fn fail_late(&mut self, message: &str) {
        let doubt = self.unsure() && !Self::says_unsure(message);
        self.after = Aftermath::Failed(match doubt {
            true => format!("{message}; may or may not have been saved"),
            false => message.to_owned(),
        });
    }
}

/// What a whole-result export of one shown result re-runs, and on which session.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct WholeExport {
    /// The statement to re-run.
    pub sql: String,
    /// The result's column names, which an INSERT export's target was built for.
    pub columns: Vec<String>,
    /// The engine it ran on.
    pub engine: Engine,
    /// The generation of the session that produced the result.
    pub session_gen: u64,
    /// The result is parked, so the export also stops it fetching.
    pub parked: bool,
    /// The values the result's run bound, which the re-run binds again.
    pub params: ParamValues,
}

/// The export in flight: its id, destination and rows written so far.
struct RunningExport {
    id: u64,
    path: PathBuf,
    rows: u64,
}

/// An explain's result: the mode it ran in and, once it ended well, the database's output.
#[derive(Debug, Clone)]
pub struct PlanResult {
    /// The engine the plan came from.
    pub engine: Engine,
    /// The mode sent to the database.
    pub mode: ExplainMode,
    /// `Analyze` was asked and fell back to `Plan`: SQLite only plans, and MySQL analyzes
    /// only statements confirmed to read.
    pub analyze_unavailable: bool,
    /// The output, set by a successful explain.
    pub output: Option<Arc<ExplainOutput>>,
}

impl PlanResult {
    /// A plan result with no output yet.
    pub fn new(engine: Engine, mode: ExplainMode, analyze_unavailable: bool) -> PlanResult {
        PlanResult {
            engine,
            mode,
            analyze_unavailable,
            output: None,
        }
    }
}

/// The editor range of result `stmt` of run text `text` that began at editor offset
/// `start`: its `result_ranges` range trimmed at both ends (so it spans exactly `sql`);
/// None past the last result.
pub fn statement_source(
    engine: Engine,
    text: &str,
    start: usize,
    stmt: usize,
) -> Option<Range<usize>> {
    let range = result_ranges(engine, text).get(stmt)?.clone();
    let piece = &text[range.clone()];
    let lead = piece.len() - piece.trim_start().len();
    let len = piece.trim().len();
    let from = start + range.start + lead;
    Some(from..from + len)
}

/// An unguarded write waiting for the user to run or skip it.
pub struct PendingConfirm {
    /// The run it belongs to.
    pub run_id: u64,
    /// The statement's index in the script.
    pub stmt: usize,
    /// Its text.
    pub sql: String,
    /// Why it needs a confirmation.
    pub kinds: Vec<Unguarded>,
    /// The question is for an explain's ANALYZE, which runs the statement and rolls it back.
    pub analyze: bool,
    /// The connection confirms writes and this statement may write.
    pub write: Option<WriteQuestion>,
    /// The connection is production; it changes the question's wording only.
    pub production: bool,
    /// The statement commits the open transaction implicitly, which holds this many statements.
    pub commits_open: Option<u64>,
}

/// The write flags a tab set with [`TabModel::set_display`].
#[derive(Clone, Copy)]
struct DisplayFlags {
    confirms_writes: bool,
    production: bool,
}

/// What a discard question holds back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discard {
    /// Running this SQL with these parameter values.
    Run(String, ParamValues),
    /// Explaining this request.
    Explain(ExplainRequest),
    /// Applying this WHERE text and these column filters.
    Filter(String, Vec<ColumnFilter>),
    /// Cycling the sort of this column.
    Sort(String),
    /// Setting the browse sort to this one outright.
    SetSort(Option<Sort>),
    /// Leaving the browse state because the editor's SQL was edited.
    Edit,
    /// Closing the result at this index, which holds the staged edits.
    Close(usize),
    /// Showing this table, described while the edits were staged.
    Open(RelationRef),
    /// Sorting the loaded rows of this statement by this column, as `sort_loaded` takes them.
    SortLoaded(usize, usize, Option<bool>),
    /// Typing this text in the filter field over the loaded rows of this statement and column.
    FilterLoaded(usize, usize, String),
    /// Running the last text again, with the next row limit when true.
    Rerun(bool),
}

/// A run waiting on values for its placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParamAsk {
    /// The text to run once answered.
    pub sql: String,
    /// The editor offset `sql` begins at.
    pub start: usize,
    /// The placeholders the text takes, in the order they are asked.
    pub placeholders: Vec<Placeholder>,
}

/// A "Discard N pending changes?" question waiting on Keep or Discard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDiscard {
    /// Distinguishes successive questions, so a view can tell a new one from the one it showed.
    pub id: u64,
    /// The question, naming the staged count, or the open fields with nothing staged.
    pub title: String,
    /// The sentences below it.
    pub detail: String,
    /// How many open fields it names, whose text cannot be staged.
    pub fields: usize,
    /// How many unapplied value panel drafts it names.
    pub drafts: usize,
    /// False until the view has staged what the open editors hold; only then is it asked.
    pub settled: bool,
    /// What Discard goes on to do.
    pub action: Discard,
}

/// Resolves once the runner has closed its session and ended.
pub struct Closing {
    events: Option<Receiver<Event>>,
    connection: String,
    engine: Option<Engine>,
    /// The session's tab owed a refresh when it let the session go.
    schema_owed: bool,
    /// Records the writes that the tab no longer hears of; None without a history.
    late: Option<late_write::LateLog>,
}

impl Closing {
    /// Reads and discards the runner's events until its channel closes: the channel is
    /// bounded, so a runner blocked on a full one could otherwise never reach its close.
    /// A write they tell of that has no history entry yet gets one, written before this resolves.
    /// Yields the connection to refresh when the session may have changed its schema unpaid.
    pub async fn wait(self) -> Option<String> {
        let mut owed = self.schema_owed;
        if let Some(events) = self.events {
            while let Ok(event) = events.recv().await {
                owed |= starts_schema_change(self.engine, &event);
                if let Some(late) = &self.late {
                    late.tell(event);
                }
            }
        }
        if let Some(late) = self.late {
            late.finish().await;
        }
        owed.then_some(self.connection)
    }
}

/// The tab ran something that may have changed its connection's schema, and is now idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaChanged {
    connection: String,
}

impl SchemaChanged {
    /// The connection whose schema may have changed.
    pub fn connection(&self) -> &str {
        &self.connection
    }
}

/// A browse change that had waited for its values runs, so its filters and sort apply only now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseStarted;

/// New rows nobody was asked about took texts changed in the value panel: their columns as shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftsLost(pub Vec<String>);

// Whether `event` tells of a statement starting that may change the schema on `engine`.
fn starts_schema_change(engine: Option<Engine>, event: &Event) -> bool {
    match (engine, event) {
        (Some(engine), Event::Executing { sql, .. }) => may_change_schema(engine, sql),
        _ => false,
    }
}

// Whether `event` tells of a statement starting that may change what only its session keeps.
fn leaves_state(engine: Option<Engine>, event: &Event) -> bool {
    if let Event::Executing { sql, .. } = event {
        engine.is_none_or(|engine| changes_session(engine, sql))
    } else {
        false
    }
}

/// Why `switch_connection` left the tab where it was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchBlocked {
    /// The tab is closed.
    Closed,
    /// The tab already runs on that connection.
    Same,
    /// The workspace has no connection by that name.
    Unknown,
    /// The tab browses a table, whose staged edits belong to its connection.
    Browse,
    /// A statement or an export runs; its results belong to the connection it runs on.
    Running,
}

/// Why a tab's session no longer matches the workspace: its connection changed, or is gone.
/// While set, the tab starts nothing new on that session; a run already going goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fence {
    /// The connection's settings changed.
    Changed {
        /// The connection's new `read_only`.
        now_read_only: bool,
    },
    /// The connection is no longer in the workspace.
    Gone,
}

/// A stream read the runner dropped unanswered, or whose runner went away.
const SESSION_STOPPED: &str = "the session stopped";
/// A stream call answered with the other call's reply shape.
const UNEXPECTED_REPLY: &str = "the session answered a different stream call";

/// The pending list's texts from an extended XPENDING page: id, consumer, idle ms, deliveries;
/// a number that does not parse counts as 0.
fn pending_rows(batch: &ResultBatch) -> Vec<String> {
    let text = |row: usize, col: usize| cell_display(batch.cell(row, col)).0.to_string();
    let number = |row: usize, col: usize| text(row, col).parse::<u64>().unwrap_or(0);
    (0..batch.len())
        .map(|r| pending_text(&text(r, 0), &text(r, 1), number(r, 2), number(r, 3)))
        .collect()
}

/// The chip's text for a fenced tab: why it no longer runs and what lifts the fence.
pub fn fence_text(f: Fence) -> &'static str {
    match f {
        Fence::Changed {
            now_read_only: true,
        } => "Now read-only: Reconnect to run (rolls back any open transaction)",
        Fence::Changed { .. } => "Settings changed: Reconnect to run",
        Fence::Gone => "Not in dbento.toml: pick a connection to run",
    }
}

/// What a connection pick says when the tab's statement or export still runs.
pub const SWITCH_WHILE_RUNNING: &str =
    "Cancel the running statement or export before switching connection.";

/// Why a stream parked at its row cap was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// No Fetch arrived within the park's wait.
    Idle,
    /// The statement timeout fired once reading resumed.
    StatementTimeout,
    /// A commit to the same SQLite file asked the park to let go of its lock.
    Released,
    /// An Export on the same session closed the park.
    Superseded,
    /// A Count on the same session closed the park.
    Counted,
    /// The stream stayed open past its lifetime, the duration it carries.
    Lifetime(Duration),
    /// Open results reached the total memory cap while the rest loaded by itself.
    Memory,
    /// The result reached one of its own auto-load limits while it loaded by itself.
    AutoLoad(OwnLimit),
}

/// Where a statement stands once it has parked at its row cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapView {
    /// Parked; `rows` is the count at this park.
    Parked {
        /// Rows delivered so far.
        rows: u64,
    },
    /// A Fetch is pulling past the park it left.
    Fetching,
    /// Ended after parking at least once; `expired` says whether a park expiry closed it.
    Ended {
        /// Set when a park expiry, not the user or the stream's end, closed it.
        expired: Option<Expiry>,
    },
}

/// How an expired browse result continues past its loaded rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Continuation {
    /// The browse re-runs after the last loaded row's key, or its sort value and key when sorted.
    Keyset,
    /// A browse that cannot page by key re-runs and drops the first `n` rows.
    Skip(u64),
}

/// What reaching the end of a result's loaded rows loads by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollLoad {
    /// Pull the next batch of a first-rows pause.
    Pull,
    /// Fetch the run's row limit more of a stream parked at its cap.
    Fetch,
    /// Continue an expired browse by key after its last loaded row.
    Continue,
}

// Who started a continuation: only one the user asked for may fall back to a Skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Asked,
    Scroll,
}

pub use crate::results::AUTO_LOAD_ROWS;

/// The longest a paused result may hold a production session open, whatever the setting says.
pub const PRODUCTION_STREAM_LIFE: Duration = Duration::from_secs(60);

/// The lifetime a run uses: the setting, and on production at most one minute (also when Never).
pub fn effective_stream_life(setting: Option<Duration>, production: bool) -> Option<Duration> {
    if !production {
        return setting;
    }
    Some(setting.map_or(PRODUCTION_STREAM_LIFE, |d| d.min(PRODUCTION_STREAM_LIFE)))
}

/// Why reaching the end of the loaded rows loads nothing by itself though more could load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPause {
    /// The result holds the auto-load row ceiling or more.
    Rows(u64),
    /// The result holds half the run's memory budget or more.
    Memory,
    /// The loaded rows are sorted locally, so the end is not where new rows land.
    LocalSort,
    /// Column filters hide loaded rows, so the end is in view without a scroll.
    LocalFilter,
    /// All open results together are at or past the total cap.
    Total {
        /// The bytes every result on the ledger holds at the check.
        held: u64,
        /// The total cap in bytes.
        cap: u64,
    },
}

/// A continuation in flight: its rows append to result 0 instead of replacing it.
struct Append {
    /// Rows a Skip re-run repeats from its start, dropped as they arrive.
    skip: u64,
    dropped: u64,
    /// Result 0's latest cap outcome and the expiry that closed it, restored when the
    /// continuation fails or is stopped so it can be tried again.
    outcome: Outcome,
    expired: Expiry,
    /// Its columns differ from result 0's, so its rows are dropped and the run is stopped.
    drifted: bool,
    /// Result 0's time before it, which the continuation's own time adds to.
    base: Duration,
}

/// The current run's statement that has parked at its row cap at least once.
struct Cap {
    stmt: usize,
    /// The outcome reported at the latest park, the base of a `Truncated` end.
    outcome: Outcome,
    fetching: bool,
    ended: bool,
    expired: Option<Expiry>,
    /// The user stopped this cap, so a later Count or Export does not mark it Superseded.
    stopped: bool,
}

/// The model behind one query tab. It owns the runner and the pump that applies the
/// runner's events, and drops events from any run but the latest.
pub struct TabModel {
    spec: RunnerSpec,
    runner: Option<Runner>,
    pump: Option<Task<()>>,
    cancel: Option<CancelHandle>,
    run_id: u64,
    /// Counts runs that replace the results; a continuation appends and leaves it alone.
    fresh_runs: u64,
    /// Whether the latest of those runs is a commit's re-run, which keeps the grid's place.
    fresh_keeps: bool,
    /// Bumped whenever the spec's connection or workspace is replaced, so a result can tell
    /// whether the session now open still reaches the database it ran on.
    epoch: u64,
    running: bool,
    read_only: Option<bool>,
    /// The session's read-only level, set and cleared with `read_only`.
    read_only_level: Option<ReadOnlyEnforcement>,
    /// A session is open: set by `Connected`, cleared once it ends. `read_only` outlives it,
    /// since the edit rules keep the last known mode.
    connected: bool,
    /// The open session reported `Event::SettingsChanged`; a new session clears it.
    settings_changed: bool,
    /// The open session ran a statement whose effect may end with it, such as a temporary table;
    /// a new session clears it.
    session_state: bool,
    /// The generation of the last session that set either flag; kept once that session is gone.
    changed_session: Option<u64>,
    /// The tab dropped a session whose settings had changed; the next run is refused once.
    lost_settings: bool,
    /// The open session's database label while a USE keeps it off the configured one.
    current_database: Option<String>,
    results: Vec<StatementResult>,
    /// The user closed the last open result, and no newer one or pane-only error has come.
    pane_closed: bool,
    confirm: Option<PendingConfirm>,
    error: Option<String>,
    /// The session's failure to open, with its fix; a session that stopped later has none.
    failure: Option<ConnectFailure>,
    /// When a session of this connection last opened and last failed, as link stamps.
    connected_at: Option<u64>,
    failed_at: Option<u64>,
    /// The parked statement's script index; each `pull` releases one more batch of it.
    paused: Option<usize>,
    /// A `Pull` is in flight; the next batch or end clears it, so scrolling sends one at a time.
    pulling: bool,
    /// Fetch next left a first-rows pause: each batch pulls the next until the cap or the end.
    filling: bool,
    /// The statement that has parked in this run, so its time excludes the wait.
    waited: Option<usize>,
    /// The statement's time to its first-rows pause.
    first_rows: Option<(usize, Duration)>,
    /// The statement that has parked at its row cap in this run, and where it stands.
    cap: Option<Cap>,
    /// A Stop without a cancel is ending the parked result; a further Cancel fires the handle.
    stopping: bool,
    settling: bool,
    /// The run was stopped at a confirmation and executes nothing more, so Cancel has no target.
    withdrawn: bool,
    /// The user pressed Stop in this run, so its end says when later statements did not run.
    stop_asked: bool,
    /// The Stop sent to a paused write, which reads on for its end.
    stop_sent: Option<StopSent>,
    /// What a Stop dropped of a statement whose end is about to be told.
    dropped: Option<(usize, Aftermath)>,
    cancels_fired: u64,
    notice: Option<String>,
    max_rows: Option<u64>,
    max_result_bytes: u64,
    limits: AppLimits,
    tuning: RunnerTuning,
    /// The current run's engine and text, to name a statement that fails to prepare.
    run_text: Option<(Engine, String)>,
    /// The editor offset the current run's text began at, for each statement's `source`.
    run_start: usize,
    /// The current run's parameter values, so a re-run binds them again.
    run_params: ParamValues,
    /// The current run was sent as a manual one, whose transaction no report shows at first.
    manual: bool,
    /// A run waiting on parameter values.
    params_ask: Option<ParamAsk>,
    /// The current run is an explain on this engine in this mode, with `analyze_unavailable`.
    explain: Option<(Engine, ExplainMode, bool)>,
    /// The run start a pending `Discard::Run` or `Discard::Explain` question was asked with.
    discard_start: usize,
    /// Closed for good: a run would open a session nothing waits to close.
    closed: bool,
    /// Set while the session no longer matches the workspace; refuses new session work.
    fence: Option<Fence>,
    history: Option<Entity<HistoryLog>>,
    /// When each statement of the current run first reported, for its history entry.
    started: HashMap<usize, SystemTime>,
    /// Entries of ended statements not yet handed to the history log.
    unrecorded: Vec<HistoryEntry>,
    /// The table this tab browses, with its filters and sort.
    browse: Option<BrowseState>,
    /// What `browse` took the place of; set until its run starts.
    unstarted: Option<Unstarted>,
    /// Column texts typed over loaded rows that have not filtered them yet.
    resting: Option<Resting>,
    /// The sorted results of which rows wait for their place.
    sorting_in: Vec<SortingIn>,
    /// The relation asked of the runner whose description has not landed yet.
    target_pending: Option<RelationRef>,
    /// What the pending target's first browse carries.
    target_browse: Browse,
    /// The pending target waits for the run it stopped to end before it is asked for.
    target_queued: bool,
    /// A restored table whose target the next run loads, with the browse it resumes.
    deferred_target: Option<(RelationRef, Browse)>,
    /// The SQL of a browse this tab has no state of any more, and of nothing else.
    known_sql: Option<KnownSql>,
    /// A landed description (or why there is none), waiting for `flush_browse` to act on it.
    target_landed: Option<(RelationRef, Landed)>,
    /// Counts the connection's settings; each description carries the count it was made under, so
    /// one held aside over a change is known as outlived wherever it comes back from.
    settings_gen: u64,
    /// Why a table tab on an engine that cannot edit rows runs as a plain query.
    not_editable: Option<String>,
    /// Why the last filter was refused.
    refusal: Option<Refusal>,
    /// The text typed in a column's filter field and not applied, by column name.
    drafts: HashMap<String, String>,
    /// The write confirmation and production flags the owning tab settled on; until it sets
    /// them, the spec's config decides. A recolour keeps the session, so the spec's can be stale.
    display: Option<DisplayFlags>,
    /// Staged edits of the browse result, keyed by result row.
    edits: StagedEdits,
    /// Undo and redo steps of `edits`.
    edit_history: EditHistory,
    save: SaveState,
    /// Whether reaching the end of the loaded rows loads more by itself.
    load_on_scroll: bool,
    /// How long a paused result of the next run may stay open, before the production cap.
    stream_lifetime: Option<Duration>,
    /// The grid's vertical offset at the last automatic Fetch or continuation; 0.0 is the top.
    last_auto_y: f32,
    /// A Pull too waits for the grid to scroll off `last_auto_y`.
    pull_held: bool,
    /// A Fetch or continuation failed or was stopped, so nothing loads by itself until the
    /// user asks for more or runs again.
    auto_blocked: bool,
    /// Rows past which nothing loads by itself; `AUTO_LOAD_ROWS` unless set.
    auto_load_rows: u64,
    /// The ledger every store this model builds is charged to; shared across tabs by the shell.
    ledger: ResultLedger,
    /// The apply or the commit/rollback in flight; dropping it aborts the work.
    save_task: Option<Task<()>>,
    /// The open transaction waiting on the prompt's answer.
    applied: Option<Applied>,
    prompt: Option<ApplyPrompt>,
    prompts: u64,
    banner: Option<String>,
    /// The statement a Fetch or continuation is loading more of, and when it began.
    ticking: Option<(usize, Instant)>,
    /// The statement the runner last began executing, when, whether it may write, and whether
    /// stopping it could leave changes behind.
    executing: Option<(usize, Instant, Writes, bool)>,
    /// The statement of this run whose write the user last confirmed; it may run unheard of.
    confirmed: Option<usize>,
    /// The run and statement of the last confirmed write that a new run replaced. It is recorded
    /// already, so hearing of its start later records nothing.
    replaced_write: Option<(u64, usize)>,
    /// The result row of each change of the batch in flight, in batch order.
    save_rows: Vec<GridRow>,
    /// The run id when the prompt was answered; a newer run skips the commit's re-run.
    finish_run: u64,
    discard: Option<PendingDiscard>,
    discards: u64,
    /// The load on its way keeps the browse shown when its table cannot be described.
    stays_if_unfound: bool,
    /// The views with an open cell or field editor over this tab's rows.
    editors: HashSet<EntityId>,
    /// The columns of the texts changed in the value panel and not applied on this tab's rows.
    panel_drafts: Vec<String>,
    /// The continuation the current run is, if any; a new run or a retired runner clears it.
    append: Option<Append>,
    /// Committed updates waiting for the commit's re-run to start.
    kept_next: Vec<KeptRow>,
    /// What the rows shown have outlived, or may have. Saving is off until a run replaces them.
    behind: Option<Behind>,
    /// The run has yet to tell whether its rows printed as their table was described.
    unlooked: bool,
    /// The rows shown were loaded inside a transaction that has not ended yet.
    rows_in_block: bool,
    /// The first result's count before a commit, waiting for the commit's re-run to start.
    count_next: Option<CountState>,
    /// A commit's re-run is waiting to start, and its grid stays where it is.
    keep_next: bool,
    /// That count, taken by the commit's re-run for its first result.
    count_carry: Option<CountState>,
    /// The tab's manual transaction: mode, last report and idle clock.
    txn: TabTxn,
    /// The wall clock the idle rollback reads.
    clock: TxnClock,
    /// Ticks the idle clock while a transaction is open.
    txn_ticker: Option<Task<()>>,
    /// The current run's candidates, checked against its first statement's complete rows.
    kept_check: Vec<KeptRow>,
    /// Committed rows the commit's complete re-run no longer loads; `kept_rows`.
    kept: Vec<KeptRow>,
    /// Loaded rows whose change came back a conflict in the last rejected save.
    conflicts: Vec<GridRow>,
    /// What `drop_conflicts` unstaged, until the database answered its save.
    unstaged: Option<Unstaged>,
    /// The conflicting rows' reload in flight; dropping it abandons the read.
    reload_task: Option<Task<()>>,
    /// What the last reload of the conflicting rows found.
    fresh: Option<FreshRows>,
    /// Hidden columns and set widths per result index; one applies while its names match.
    column_views: HashMap<usize, ColumnView>,
    /// The browsed table's columns no longer match result 0's; saving and continuing stay
    /// off until a fresh load clears it.
    stale: bool,
    /// The user stopped the reload of a stale browse, so only the next run loads it again.
    reload_stopped: bool,
    /// The next run is the fresh load this asked for.
    reload: Option<Reload>,
    /// The Redis key this tab shows the value of, read page by page into result 0.
    key_view: Option<KeyView>,
    /// The value page in flight; dropping it drops its answer.
    key_task: Option<Task<()>>,
    /// The S3 object this tab previews instead of running SQL.
    object_view: Option<ObjectView>,
    /// The stream view, once the key's first page showed it is a stream.
    message_view: Option<MessageView>,
    /// The run that was current when result 0 became the stream's rows.
    message_run: u64,
    /// The stream browse or poll in flight; dropping it drops its answer.
    message_task: Option<Task<()>>,
    /// The most rows and result heap a followed stream keeps.
    ring_rows: u64,
    ring_bytes: usize,
    /// The groups read in flight.
    groups_task: Option<Task<()>>,
    /// The pending-entries read in flight.
    pending_task: Option<Task<()>>,
    /// The open session's generation, as `Connected` reported it.
    session_gen: u64,
    /// The whole-result export in flight; it holds the session as a run does.
    export: Option<RunningExport>,
    export_ids: u64,
    /// How the last export ended, until the view takes it.
    export_end: Option<ExportEnd>,
    count_ids: u64,
    /// The running count reads a browse's one `count(*)`, whose tally is no partial count.
    count_scalar: bool,
    /// The running count's id and its result's count before it, restored if the runner refuses it.
    count_before: Option<(u64, CountState)>,
    /// A statement that may have changed the schema started, and nobody was told yet.
    schema_owed: bool,
}

/// The table a tab ends up showing, with the filters, the sort and the SQL that select its rows.
#[derive(Debug)]
#[non_exhaustive]
pub struct Heading<'a> {
    /// The table.
    pub relation: &'a RelationRef,
    /// Its filters and sort.
    pub browse: &'a Browse,
    /// Its browse SQL, or its plain select while that is not known; None once the connection
    /// is gone.
    pub sql: Option<String>,
}

/// The SQL that browses `relation` with `browse`.
struct KnownSql {
    relation: RelationRef,
    browse: Browse,
    sql: String,
}

/// What a browse whose run has not started took the place of.
struct Unstarted {
    /// The browse whose rows are drawn; None over the rows of a plain query.
    before: Option<BrowseState>,
    /// The texts typed in its filter fields, by column name.
    typed: HashMap<String, String>,
}

/// The staged edits and the last save's conflicts as they stood before the conflicts were dropped.
struct Unstaged {
    edits: StagedEdits,
    /// What was left staged to save.
    rest: StagedEdits,
    history: EditHistory,
    banner: Option<String>,
    conflicts: Vec<GridRow>,
    fresh: Option<FreshRows>,
}

/// The conflicting rows as a reload read them, by loaded row.
struct FreshRows {
    /// Loaded row to its target columns now; None when no row has its key any more.
    rows: HashMap<u64, Option<Vec<(String, SortValue)>>>,
}

/// A committed updated row the post-commit re-run no longer loads, and the band's text for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptRow {
    /// The row's identity after the commit, with any edited key column at its new value.
    pub key: RowKey,
    /// `staged::kept_label` of the loaded key and the committed cells.
    pub label: String,
}

/// Where a save of staged edits stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveState {
    /// No save in flight.
    Idle,
    /// A parked stream is being stopped, or a running count cancelled, before the apply starts.
    Stopping,
    /// The batch runs on its own session.
    Applying,
    /// The transaction is open and the prompt waits for Commit or Roll back.
    Prompt,
    /// The COMMIT or ROLLBACK runs.
    Finishing,
}

/// Which statement Copy as renders for a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyKind {
    /// An INSERT of the row's shown values.
    Insert,
    /// An UPDATE setting the shown values, keyed by the loaded identity.
    Update,
    /// A DELETE keyed by the loaded identity.
    Delete,
}

/// The question an applied batch asks: its title, the affected-rows line and the SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyPrompt {
    /// Distinguishes successive prompts, so a view can tell a new one from the one it showed.
    pub id: u64,
    /// "Apply changes to schema.table".
    pub title: String,
    /// How many rows the batch affected, and that locks are held.
    pub detail: String,
    /// The batch's statements, capped for the preview.
    pub sql: String,
    /// The connection is production; the title says so and names it.
    pub production: bool,
}

/// An apply's answer: core's (`Err(Ok)`) or a secret or workspace failure (`Err(Err)`).
type ApplyResult = Result<Result<Applied, Result<ApplyError, String>>, tokio_bridge::JoinError>;

impl EventEmitter<BrowseEvent> for TabModel {}
impl EventEmitter<SchemaChanged> for TabModel {}
impl EventEmitter<BrowseStarted> for TabModel {}
impl EventEmitter<DraftsLost> for TabModel {}

impl TabModel {
    /// A tab over `spec`; no runner starts until the first connect or run.
    pub fn new(spec: RunnerSpec) -> Self {
        Self::with_tuning(spec, RunnerTuning::default())
    }

    /// A tab whose runners use `tuning`; `new` uses the default.
    pub fn with_tuning(spec: RunnerSpec, tuning: RunnerTuning) -> Self {
        let mode = spec
            .workspace
            .connection(&spec.connection)
            .map_or(TransactionMode::Auto, |c| c.transaction_mode());
        TabModel {
            spec,
            runner: None,
            pump: None,
            cancel: None,
            run_id: 0,
            fresh_runs: 0,
            fresh_keeps: false,
            epoch: 0,
            running: false,
            read_only: None,
            read_only_level: None,
            connected: false,
            settings_changed: false,
            session_state: false,
            changed_session: None,
            lost_settings: false,
            current_database: None,
            results: Vec::new(),
            pane_closed: false,
            confirm: None,
            error: None,
            failure: None,
            connected_at: None,
            failed_at: None,
            paused: None,
            pulling: false,
            filling: false,
            waited: None,
            first_rows: None,
            cap: None,
            stopping: false,
            settling: false,
            withdrawn: false,
            stop_asked: false,
            stop_sent: None,
            dropped: None,
            cancels_fired: 0,
            notice: None,
            max_rows: AppLimits::default().max_rows,
            max_result_bytes: AppLimits::default().max_result_bytes,
            limits: AppLimits::default(),
            tuning,
            run_text: None,
            run_start: 0,
            run_params: ParamValues::default(),
            manual: false,
            params_ask: None,
            explain: None,
            discard_start: 0,
            closed: false,
            fence: None,
            history: None,
            started: HashMap::new(),
            unrecorded: Vec::new(),
            browse: None,
            unstarted: None,
            resting: None,
            sorting_in: Vec::new(),
            target_pending: None,
            target_browse: Browse::default(),
            target_queued: false,
            deferred_target: None,
            known_sql: None,
            target_landed: None,
            settings_gen: 0,
            not_editable: None,
            refusal: None,
            drafts: HashMap::new(),
            display: None,
            edits: StagedEdits::default(),
            edit_history: EditHistory::default(),
            save: SaveState::Idle,
            load_on_scroll: true,
            stream_lifetime: Some(runner::DEFAULT_STREAM_LIFE),
            last_auto_y: 0.0,
            pull_held: false,
            auto_blocked: false,
            auto_load_rows: AUTO_LOAD_ROWS,
            ledger: ResultLedger::new(),
            save_task: None,
            applied: None,
            prompt: None,
            prompts: 0,
            banner: None,
            ticking: None,
            executing: None,
            confirmed: None,
            replaced_write: None,
            save_rows: Vec::new(),
            finish_run: 0,
            discard: None,
            discards: 0,
            stays_if_unfound: false,
            editors: HashSet::new(),
            panel_drafts: Vec::new(),
            append: None,
            kept_next: Vec::new(),
            behind: None,
            unlooked: false,
            rows_in_block: false,
            count_next: None,
            keep_next: false,
            count_carry: None,
            txn: TabTxn::new(mode),
            clock: txn::system_clock(),
            txn_ticker: None,
            kept_check: Vec::new(),
            kept: Vec::new(),
            conflicts: Vec::new(),
            unstaged: None,
            reload_task: None,
            fresh: None,
            column_views: HashMap::new(),
            stale: false,
            reload_stopped: false,
            reload: None,
            key_view: None,
            key_task: None,
            object_view: None,
            message_view: None,
            message_run: 0,
            message_task: None,
            ring_rows: RING_ROWS,
            ring_bytes: RING_BYTES,
            groups_task: None,
            pending_task: None,
            session_gen: 0,
            export: None,
            export_ids: 0,
            export_end: None,
            count_ids: 0,
            count_scalar: false,
            count_before: None,
            schema_owed: false,
        }
    }

    /// Opens the session ahead of the first run. A failure shows as `error()`, and the next
    /// run retries. Does nothing once closed or while fenced.
    pub fn connect(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.fence.is_some() {
            return;
        }
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        if let Some(r) = &self.runner {
            r.send(Command::Connect);
        }
    }

    /// Runs every statement of `sql` as a new run, cancelling one still in progress and
    /// clearing the previous results. A stopped runner is replaced first. Refused while a
    /// commit settles with edits staged.
    pub fn run(&mut self, sql: String, cx: &mut Context<Self>) {
        self.run_at(sql, 0, ParamValues::default(), cx);
    }

    /// `run`, for text that begins at editor offset `start`, so each result knows its range,
    /// binding `params` to its placeholders.
    pub fn run_at(
        &mut self,
        sql: String,
        start: usize,
        params: ParamValues,
        cx: &mut Context<Self>,
    ) {
        if !self.begin_run(&sql, start, cx) {
            return;
        }
        self.run_params = params.clone();
        self.manual = self.manual_run();
        let printed_like = self.look_at_printing();
        if let Some(r) = &self.runner {
            r.send(Command::Run {
                run_id: self.run_id,
                sql,
                limits: self.limits,
                confirm_writes: self.confirms_writes(),
                params,
                manual: self.manual,
                printed_like,
            });
        }
        cx.notify();
    }

    /// Explains `request` as a new run, as `run_at` runs text; `start` is the editor offset
    /// of `request.statement`. True once sent; false when it asks to discard staged edits.
    pub fn request_explain(
        &mut self,
        request: ExplainRequest,
        start: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.fence.is_some() {
            return false;
        }
        let asked = self.discard.is_some();
        if !self.ask_discard(Discard::Explain(request.clone()), cx) {
            if !asked {
                self.discard_start = start;
            }
            return false;
        }
        self.explain_at(request, start, cx);
        true
    }

    /// Sends `request` as a new run; the Explain counterpart of `run_at`.
    fn explain_at(&mut self, request: ExplainRequest, start: usize, cx: &mut Context<Self>) {
        if !self.begin_run(&request.statement, start, cx) {
            return;
        }
        self.explain = Some((request.engine, request.mode, request.analyze_unavailable));
        if let Some(r) = &self.runner {
            r.send(Command::Explain {
                run_id: self.run_id,
                request,
                confirm_writes: self.confirms_writes(),
            });
        }
        cx.notify();
    }

    /// Resets the tab for a new run of `text` at editor offset `start`, cancelling the one
    /// in progress. False when the run may not start (closed, a commit holding edits, or a
    /// stale browse that reloads its table instead).
    fn begin_run(&mut self, text: &str, start: usize, cx: &mut Context<Self>) -> bool {
        // A commit's carries belong to the very next run; one refused here drops them.
        let kept_next = std::mem::take(&mut self.kept_next);
        let count_next = self.count_next.take();
        let keep_next = std::mem::take(&mut self.keep_next);
        if self.closed || self.fence.is_some() || self.commit_holds_edits() {
            self.give_up_run(cx);
            return false;
        }
        // The session this tab dropped had switched database or settings; a run now would land
        // silently on the configured ones, so the first one is answered with why instead.
        if std::mem::take(&mut self.lost_settings) {
            self.give_up_run(cx);
            self.notice = Some(runner::SETTINGS_LOST.into());
            cx.notify();
            return false;
        }
        // Re-running a browse whose table changed shape, or was described under other settings than
        // this run's, describes the table afresh first: the edits that follow go by it.
        let reload = if self.stale && self.browse.is_some() {
            Some(Reload::Columns)
        } else {
            self.outlived_target(text).then_some(Reload::Settings)
        };
        if let Some(why) = reload {
            self.edits.clear();
            self.edit_history.clear();
            self.banner = None;
            self.clear_conflicts();
            // Not a refusal: the run after the describe is still this commit's re-run.
            self.kept_next = kept_next;
            self.count_next = count_next;
            self.keep_next = keep_next;
            self.fresh_load(why, cx);
            return false;
        }
        // The tab's text would show the table without the filter still being loaded, or another
        // table's rows under this one's filters.
        if self.loads_filtered() || self.leaves_browse() {
            self.notice = Some(STILL_LOADING.into());
            cx.notify();
            return false;
        }
        self.abort_save(cx);
        // The new run replaces the one a queued target was waiting on, and the target with it.
        if std::mem::take(&mut self.target_queued) {
            self.target_pending = None;
            self.target_browse = Browse::default();
        }
        // A statement waiting on a question is not executing, and the runner abandons it on
        // the new Run; firing the handle then would leave a Postgres cancel armed.
        // A parked stream is not executing either: the new Run itself cuts it. A run stopped
        // at a question executes nothing, so its cancel would hit the new run's statement.
        if self.running() && self.confirm.is_none() && !self.withdrawn {
            self.cut_replaced();
        }
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        // The replaced run's own ends are dropped by run id, so its unfinished statements
        // are recorded here.
        self.record_unfinished(StopReason::NewRun);
        self.flush_history(cx);
        self.started.clear();
        let confirmed = self.confirmed.take().map(|stmt| (self.run_id, stmt));
        self.replaced_write = confirmed.or(self.replaced_write);
        self.run_id += 1;
        self.fresh_runs += 1;
        self.lose_drafts(cx);
        self.fresh_keeps = keep_next;
        self.running = true;
        self.unstarted = None;
        self.resting = None;
        self.append = None;
        self.last_auto_y = 0.0;
        self.pull_held = false;
        self.auto_blocked = false;
        self.ticking = None;
        self.executing = None;
        self.results.clear();
        self.count_before = None;
        // Only the commit's own re-run checks its candidates; any other run drops them.
        self.kept.clear();
        self.kept_check = kept_next;
        // Likewise only the commit's browse re-run keeps the count it had, marked stale.
        self.count_carry = count_next.filter(|_| self.browse.is_some());
        self.confirm = None;
        self.paused = None;
        self.pulling = false;
        self.filling = false;
        self.waited = None;
        self.first_rows = None;
        self.cap = None;
        self.stopping = false;
        self.withdrawn = false;
        self.stop_asked = false;
        self.stop_sent = None;
        self.dropped = None;
        let columns = self.reload.take() == Some(Reload::Columns);
        self.notice = columns.then(|| COLUMNS_RELOADED.into());
        self.stale = false;
        self.behind = None;
        self.unlooked = false;
        self.rows_in_block = false;
        self.edits.clear();
        self.edit_history.clear();
        self.banner = None;
        self.clear_conflicts();
        self.discard = None;
        self.limits = AppLimits {
            max_rows: self.max_rows,
            max_result_bytes: self.max_result_bytes,
            stream_life: effective_stream_life(self.stream_lifetime, self.is_production()),
            auto_load_rows: self.auto_load_rows,
            base_rows: 0,
            base_bytes: 0,
        };
        self.run_text = self
            .spec
            .workspace
            .connection(&self.spec.connection)
            .map(|c| (c.engine(), text.to_owned()));
        self.run_start = start;
        self.run_params = ParamValues::default();
        self.manual = false;
        self.explain = None;
        true
    }

    /// A COMMIT or ROLLBACK is settling with edits staged. A failed COMMIT keeps them under
    /// its banner, so a run, which drops the edits, is refused until the outcome lands.
    fn commit_holds_edits(&self) -> bool {
        self.save == SaveState::Finishing && !self.edits.is_empty()
    }

    /// Runs (`run`) the statement waiting on a confirmation, or cancels: the statement is
    /// skipped and the whole run stops, as Cancel does everywhere else.
    pub fn answer(&mut self, run: bool, cx: &mut Context<Self>) {
        // Under the fence the question stays pending, so Cancel can still answer it.
        if run && self.fence.is_some() {
            return;
        }
        let (Some(p), Some(r)) = (self.confirm.take(), &self.runner) else {
            return;
        };
        let (run_id, stmt) = (p.run_id, p.stmt);
        if run {
            r.send(Command::Confirm { run_id, stmt });
            self.confirmed = Some(stmt);
        } else {
            r.send(Command::Stop { run_id });
            self.withdrawn = true;
        }
        cx.notify();
    }

    /// Runs the statement waiting on a confirmation and every later write question of the run;
    /// an unguarded statement still asks.
    pub fn answer_all(&mut self, cx: &mut Context<Self>) {
        if self.fence.is_some() {
            return;
        }
        let (Some(p), Some(r)) = (self.confirm.take(), &self.runner) else {
            return;
        };
        r.send(Command::ConfirmAll {
            run_id: p.run_id,
            stmt: p.stmt,
        });
        self.confirmed = Some(p.stmt);
        cx.notify();
    }

    /// Sets the flags this tab's writes follow from now on, in place of the spec's config.
    pub fn set_display(&mut self, confirms_writes: bool, production: bool) {
        self.display = Some(DisplayFlags {
            confirms_writes,
            production,
        });
    }

    /// Whether a write on this tab's connection asks first.
    pub fn confirms_writes(&self) -> bool {
        match self.display {
            Some(d) => d.confirms_writes,
            None => self
                .spec
                .workspace
                .connection(&self.spec.connection)
                .is_some_and(|c| c.confirms_writes()),
        }
    }

    /// Whether this tab's connection is production.
    pub fn is_production(&self) -> bool {
        match self.display {
            Some(d) => d.production,
            None => self
                .spec
                .workspace
                .connection(&self.spec.connection)
                .is_some_and(|c| c.is_production()),
        }
    }

    /// Asks the runner for one more batch of the parked result; a no-op unless `has_more`.
    pub fn pull(&mut self) {
        if let (true, Some(r)) = (self.has_more(), &self.runner) {
            r.send(Command::Pull {
                run_id: self.run_id,
            });
            self.pulling = true;
        }
    }

    /// Stops the running statement. At a confirmation the question is withdrawn and the run
    /// gets a `Stop`, which skips that statement and ends the script; no cancel fires, so none
    /// stays armed. A parked stream gets a `Stop` too, and the cancel at once when it is
    /// read-only, freeing a read-ahead blocked on slow rows, or a write that stands alone. A
    /// write in an open transaction, or on an engine that never tells of one, reads to its end,
    /// since a cancel could undo the block's earlier work; there, and on a read-write read, only
    /// a second Cancel fires the handle.
    /// A run still connecting gets a `Stop`, so it starts no statement.
    /// A table still being described stops loading instead: its catalog read is interrupted
    /// and its answer dropped; one with a filter then waits for the next run, once `flush_browse`
    /// is called. With nothing executing, draining or loading, it does nothing.
    pub fn cancel(&mut self) {
        self.refuse_more();
        if let Some(rel) = self.target_pending.take() {
            // A target held behind a run has no read yet; the run is already being stopped.
            if !std::mem::take(&mut self.target_queued) {
                self.fire_cancel();
            }
            self.reload_stopped = true;
            self.drop_target(rel, LOAD_STOPPED);
            return;
        }
        self.stop_loading();
    }

    // `cancel` for the run alone, whatever table waits to load.
    fn stop_loading(&mut self) {
        self.refuse_more();
        self.stop_asked |= self.running;
        self.stop_run();
    }

    // Ends the wait for `rel`. A filtered one lands as a failure, so the next run asks for it
    // again instead of running the tab's text; so does one that was to replace another browse,
    // which then stays, and one that held back the run of a change, which then goes back.
    fn drop_target(&mut self, rel: RelationRef, why: &'static str) {
        let holds_change = self.unstarted.is_some();
        if filtered(&self.target_browse) || self.leaves_browse_for(&rel) || holds_change {
            self.target_landed = Some((rel, Err(NotLanded::Cut(why))));
        } else {
            self.target_browse = Browse::default();
            // A browse that was being reloaded for its changed columns still shows the old ones.
            self.stale |= self.reload.take() == Some(Reload::Columns);
        }
    }

    // Whether a load on its way ends in another table or other filters than the browse shown.
    pub(crate) fn leaves_browse(&self) -> bool {
        self.target_on_its_way()
            .is_some_and(|rel| self.leaves_browse_for(rel))
    }

    fn leaves_browse_for(&self, rel: &RelationRef) -> bool {
        self.browse
            .as_ref()
            .is_some_and(|b| b.target().relation() != rel || *b.browse() != self.target_browse)
    }

    // The table asked for, or described and not yet shown.
    pub(crate) fn target_on_its_way(&self) -> Option<&RelationRef> {
        let landed = self.target_landed.as_ref().map(|(rel, _)| rel);
        self.target_pending.as_ref().or(landed)
    }

    // Whether a table is on its way whose rows a filter picks.
    fn loads_filtered(&self) -> bool {
        filtered(&self.target_browse)
            && (self.target_pending.is_some() || self.target_landed.is_some())
    }

    // A Stop marks the parked result and keeps rows from loading by themselves.
    fn refuse_more(&mut self) {
        if let Some(cap) = self.cap.as_mut().filter(|c| !c.ended) {
            cap.stopped = true;
        }
        // Stopping a load in flight is the user's no to more rows; an idle Stop says nothing.
        if (self.running && self.append.is_some()) || self.cap.as_ref().is_some_and(|c| c.fetching)
        {
            self.auto_blocked = true;
        }
    }

    // The run half of `cancel`.
    fn stop_run(&mut self) {
        // Withdrawing the question at once keeps the dialog's late reply from answering it.
        if let Some(r) = &self.runner
            && let Some(p) = self.confirm.take()
        {
            r.send(Command::Stop { run_id: p.run_id });
            self.withdrawn = true;
            return;
        }
        match (&self.confirm, &self.runner) {
            // A double click must not cost the write's transaction.
            _ if self.stopping && self.paused_write().is_some() && !self.stops_again() => {}
            (None, Some(r))
                if self.running
                    && (self.paused.is_some() || self.parked_at_cap().is_some())
                    && !self.stopping =>
            {
                r.send(Command::Stop {
                    run_id: self.run_id,
                });
                // A runner that holds a Commit for the write reads a Stop only once the rows stop
                // coming, so the cancel goes too.
                let alone = (self.tracks_txn() && !self.txn.open()) || self.txn.ending();
                if self.paused_write().is_some() {
                    self.stop_sent = Some(StopSent {
                        at: Instant::now(),
                        behind: self.txn.ending(),
                        overdue: None,
                    });
                }
                if self.read_only == Some(true) || (self.paused_write().is_some() && alone) {
                    self.fire_cancel();
                } else {
                    self.stopping = true;
                }
            }
            // A run still connecting has no handle yet, so the Stop ends it before its first
            // statement. Should the connect land first, `Connected` fires the new handle.
            (None, Some(r)) if self.running && !self.withdrawn && self.cancel.is_none() => {
                r.send(Command::Stop {
                    run_id: self.run_id,
                });
            }
            // While a statement executes, the run gets a `Stop` and then the cancel, so a cancel
            // spent between statements still ends the script. Only an executing statement or a
            // drain has anything to cancel; an idle fire would leave a cancel armed.
            _ if (self.running && !self.withdrawn) || self.settling => {
                if let Some(r) = &self.runner {
                    r.send(Command::Stop {
                        run_id: self.run_id,
                    });
                }
                self.fire_cancel();
            }
            _ => {}
        }
    }

    // Whether the connection's engine tells when a transaction is open.
    fn tracks_txn(&self) -> bool {
        let conn = self.spec.workspace.connection(&self.spec.connection);
        conn.is_some_and(|c| c.engine().capabilities().manual_transactions)
    }

    /// The statement waiting at its first-rows pause, if it may write.
    pub fn paused_write(&self) -> Option<usize> {
        self.paused.filter(|&stmt| {
            let paused = self.results.iter().find(|r| r.stmt == stmt);
            paused.is_some_and(|r| r.writes != Some(Writes::No))
        })
    }

    // Whether `stmt` executes and has not ended, wherever its rows stand.
    fn unended(&self, stmt: usize) -> bool {
        let ended = |r: &StatementResult| r.stmt == stmt && r.store.end().is_some();
        self.running
            && self.executing.is_some_and(|(s, ..)| s == stmt)
            && !self.results.iter().any(ended)
    }

    /// How far the Stop of statement `stmt` has come, while it reads on for its end. Short of its
    /// first-rows pause only the runner's word that it takes long is told.
    pub fn stop_stage(&self, stmt: usize) -> Option<StopStage> {
        let sent = self.stop_sent.filter(|sent| {
            self.paused_write() == Some(stmt) || (sent.overdue.is_some() && self.unended(stmt))
        })?;
        let Some(open) = sent.overdue else {
            return Some(match sent.behind {
                true => StopStage::Waiting,
                false => StopStage::Discarding,
            });
        };
        let persists = self.executing.is_none_or(|(.., can_persist)| can_persist);
        let certain = open && !persists;
        Some(StopStage::Overdue { open, certain })
    }

    // Whether one more Stop ends a write that reads on: once the runner said that it takes long,
    // or when a Roll back waits. The runner says nothing of a write that stands alone; there it
    // counts once that word would be overdue by `STOP_GRACE`.
    fn stops_again(&self) -> bool {
        let silent = self.tuning.stop_reads + STOP_GRACE;
        let late = |s: StopSent| s.overdue.is_some() || s.at.elapsed() >= silent;
        self.stop_sent.is_none_or(late) || self.txn.ending_commit() == Some(false)
    }

    // The open transaction has ended, `undone` when that surely took its changes with it. No
    // statement is uncommitted in it any more, and one that it may have held is done or doubtful.
    fn block_ended(&mut self, undone: bool) {
        for r in &mut self.results {
            match &mut r.after {
                Aftermath::Dropped { block, .. } if *block == DroppedIn::Block => {
                    *block = DroppedIn::Unclear;
                }
                Aftermath::Held if undone => r.after = Aftermath::NotSaved,
                Aftermath::Held => {
                    r.after = cut_write();
                    // The doubt is news even about a result that was closed.
                    if std::mem::take(&mut r.closed) {
                        self.pane_closed = false;
                    }
                }
                Aftermath::Plain
                | Aftermath::NotSaved
                | Aftermath::Unsure(_)
                | Aftermath::Dropped { .. }
                | Aftermath::Failed(_) => {}
            }
        }
        // Rolled back or committed, the rows may have moved: a deferred trigger runs at COMMIT.
        if std::mem::take(&mut self.rows_in_block) {
            self.behind = Some(Behind::Block);
            if self.banner.as_deref() == Some(txn::ROWS_IN_OPEN_TXN) {
                self.banner = None;
            }
            self.say_rows_behind();
        }
    }

    // The session that SET or USE changed is gone; returns whether there was one. Its rows may print
    // a key as the next session reads another, such as a date or a local time.
    fn settings_end(&mut self) -> bool {
        let changed = std::mem::take(&mut self.settings_changed);
        if changed && !self.results.is_empty() {
            self.behind = Some(Behind::Connection);
        }
        changed
    }

    // The settings the run now sent must print its rows under, if they may be saved at all.
    fn look_at_printing(&mut self) -> Option<PrintSettings> {
        let savable = self.read_only != Some(true) && !self.settings_changed && self.ran_browse();
        let like = (self.browse.as_ref())
            .filter(|s| savable && s.target().has_identity())
            .map(|s| s.target().print_settings())
            .filter(|like| !like.is_empty());
        self.unlooked = like.is_some();
        like
    }

    // The rows' keys may read as other rows' in their table's description, so they take no save and
    // the next run describes the table again.
    fn printed_otherwise(&mut self) {
        self.unlooked = false;
        // A run that ended without a row left no key to read wrongly.
        let ended = |r: &StatementResult| r.store.rows() == 0 && r.store.end().is_some();
        if self.results.first().is_some_and(ended) {
            return;
        }
        self.browse = (self.browse.take()).map(|s| s.with_described_under(None));
        self.behind = Some(Behind::Printing);
        // A failed statement says why itself, and has no rows to save.
        if self.results.is_empty() || self.browse_result() {
            self.say_rows_behind();
        }
    }

    // The runner went before it told how the rows shown were printed, and now nobody can.
    fn look_lost(&mut self) {
        if self.unlooked && !self.results.is_empty() {
            self.printed_otherwise();
        }
        self.unlooked = false;
    }

    // Tells what the browsed rows outlived, beside what is already said of its end. A block that
    // ended with its connection gives way to that, as its advice would be said twice.
    fn say_rows_behind(&mut self) {
        let Some(why) = self.behind.map(Behind::why).filter(|_| self.ran_browse()) else {
            return;
        };
        let said = self.notice.take().unwrap_or_default();
        let said = said
            .replace(ROWS_FROM_BLOCK, why)
            .replace(ROWS_PRINTED_OTHERWISE, why);
        self.notice = Some(if said.is_empty() {
            why.to_owned()
        } else if said.contains(why) {
            said
        } else {
            format!("{}. {why}", said.trim_end_matches('.'))
        });
    }

    // Rows began to arrive. Judged now, not when the run was asked for: an earlier run's report
    // may have been on its way then, and Dbento's own BEGIN, which `manual` stands for, is
    // reported only later.
    fn note_block(&mut self) {
        self.rows_in_block |= self.txn.open() || self.manual;
    }

    /// Whether a Stop, Commit or Roll back is on its way to the paused statement.
    pub fn ending_pause(&self) -> bool {
        self.stop_asked || self.txn.ending()
    }

    /// Cancels any statement, asks the runner to close its session and drops the runner and
    /// its pump; later runs do nothing. The returned `Closing` resolves once the runner has
    /// ended; dropping it leaves the runner to finish on its own.
    pub fn close(&mut self, cx: &mut Context<Self>) -> Closing {
        self.abort_save(cx);
        let closing = self.retire_runner(cx);
        self.closed = true;
        self.lost_settings = false;
        closing
    }

    /// Takes a `close` back, leaving the tab as `disconnect` does; nothing on an open model.
    pub fn reopen(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.closed) {
            drop(self.disconnect(cx));
        }
    }

    /// Ends the runner as `close` does but keeps the model open: `link` reads Idle and the
    /// next `run` starts a new runner. The returned `Closing` resolves once the old one ended.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) -> Closing {
        self.abort_save(cx);
        let closing = self.retire_runner(cx);
        self.lost_settings |= self.settings_end();
        self.read_only = None;
        self.read_only_level = None;
        self.error = None;
        self.failure = None;
        // No pump is left to land a filtered table, so it waits for the next run from here, and
        // a browse that was to be replaced stays, as do the rows of a change that never ran.
        let ends = filtered(&self.target_browse) || self.leaves_browse();
        if (ends || self.unstarted.is_some())
            && let Some(rel) = self.target_pending.take()
        {
            self.target_queued = false;
            self.drop_target(rel, LOAD_DISCONNECTED);
        }
        self.flush_browse(cx);
        closing
    }

    /// Ends the current runner the way `close` does (cancelling any statement, ending unfinished
    /// ones as closed), switches `spec.workspace` to `workspace`, and connects a new runner. The
    /// model stays open. The returned `Closing` is the old runner's and resolves once it has ended.
    /// A closed model stays closed and returns an already resolved `Closing`.
    pub fn reconnect(&mut self, workspace: Arc<Workspace>, cx: &mut Context<Self>) -> Closing {
        if self.closed {
            return Closing {
                events: None,
                connection: self.spec.connection.clone(),
                engine: None,
                schema_owed: false,
                late: None,
            };
        }
        let closing = self.retire_runner(cx);
        self.lost_settings |= self.settings_end();
        // The rows may be another database's now. A connection missing on either side proves
        // nothing, so it counts as changed.
        let name = &self.spec.connection;
        let old = self.spec.workspace.connection(name);
        let same = (old.zip(workspace.connection(name))).is_some_and(|(a, b)| a.same_session(&b));
        // A read-only connection takes no edit, so there is nothing to tell of saving.
        let writes = !(workspace.connection(name)).is_some_and(|c| c.read_only());
        if !same {
            self.behind = Some(Behind::Connection);
            if writes {
                self.say_rows_behind();
            }
            self.settings_gen += 1;
        }
        // A failure that waited for the retired run's end has nothing left to wait for.
        self.flush_browse(cx);
        self.spec.workspace = workspace;
        self.epoch += 1;
        // Unknown until the new session reports whether it opened read-only, or fails again.
        self.read_only = None;
        self.read_only_level = None;
        self.error = None;
        self.failure = None;
        self.connected_at = None;
        self.failed_at = None;
        self.fence = None;
        self.start_runner(cx);
        if let Some(r) = &self.runner {
            r.send(Command::Connect);
        }
        closing
    }

    /// Retires the runner as `reconnect` does, drops the old connection's results, error and
    /// notice (the SQL stays), points the spec at `name` in `workspace`, the current
    /// dbento.toml, and connects a new runner. Refused while a statement or an export runs.
    pub fn switch_connection(
        &mut self,
        name: &str,
        workspace: Arc<Workspace>,
        cx: &mut Context<Self>,
    ) -> Result<Closing, SwitchBlocked> {
        if self.closed {
            return Err(SwitchBlocked::Closed);
        }
        if self.spec.connection == name {
            return Err(SwitchBlocked::Same);
        }
        if workspace.connection(name).is_none() {
            return Err(SwitchBlocked::Unknown);
        }
        if self.browses() {
            return Err(SwitchBlocked::Browse);
        }
        if self.running() || self.session_held() {
            return Err(SwitchBlocked::Running);
        }
        let closing = self.retire_runner(cx);
        // Nothing the old connection produced may show under the new one's chip.
        self.results.clear();
        self.notice = None;
        self.not_editable = None;
        self.cap = None;
        self.spec.workspace = workspace;
        self.spec.connection = name.to_owned();
        self.txn.set_mode(self.default_txn_mode());
        self.epoch += 1;
        // A different connection never had the old session's settings to lose.
        self.lost_settings = false;
        // The old connection's link and error say nothing about the new one.
        self.read_only = None;
        self.read_only_level = None;
        self.error = None;
        self.failure = None;
        self.connected_at = None;
        self.failed_at = None;
        self.fence = None;
        self.start_runner(cx);
        if let Some(r) = &self.runner {
            r.send(Command::Connect);
        }
        Ok(closing)
    }

    /// Why `drop_results` would refuse, as the kept-tabs notice words it: a run, an export or
    /// count, staged edits, a table still loading, a key or object view, or a parked stream
    /// that may not simply be ended. A parked read on an unchanged session is no reason: the
    /// caller ends it with `disconnect` first.
    pub fn drop_refusal(&self) -> Option<&'static str> {
        if self.running() || self.settling {
            Some("running")
        } else if self.export.is_some() {
            Some("export running")
        } else if self.counting().is_some() {
            Some("count running")
        } else if !self.edits.is_empty()
            || self.save != SaveState::Idle
            || self.applied.is_some()
            || self.prompt.is_some()
        {
            Some("staged edits")
        } else if self.target_pending.is_some() {
            Some("loading its table")
        } else if self.key_view.is_some()
            || self.object_view.is_some()
            || self.message_view.is_some()
        {
            Some("key or object view")
        } else if !self.running {
            None
        } else if self.settings_changed {
            // Ending this session would make the next run refuse with the settings lost.
            Some("session settings changed")
        } else if self.parked_read_ends() {
            None
        } else {
            Some("result still open")
        }
    }

    // Whether the parked statement's stream can be cut, as `parked_stream_ends` decides.
    fn parked_read_ends(&self) -> bool {
        let writes = self
            .paused
            .or(self.parked_at_cap())
            .and_then(|stmt| self.results.iter().find(|r| r.stmt == stmt))
            .and_then(|r| r.writes);
        parked_stream_ends(self.read_only, writes)
    }

    /// Drops every result of an idle tab, leaving it as if never run: the SQL, session and
    /// history stay, and a table tab defers its target to the next run as a restored one does.
    /// False, changing nothing, when `drop_refusal` names a reason or a parked stream is still
    /// open.
    pub fn drop_results(&mut self, cx: &mut Context<Self>) -> bool {
        if self.running || self.drop_refusal().is_some() {
            return false;
        }
        let shown_error = self.error.is_some() && self.failure.is_none();
        if self.results.is_empty() && self.browse.is_none() && !shown_error {
            return true;
        }
        // The filters of a run still waiting to start never picked the rows dropped here.
        if self.unstarted.is_some() {
            self.params_ask = None;
            self.restore_browse(cx);
        }
        self.forget_results(cx);
        if let Some(state) = self.browse.take() {
            let rel = state.target().relation().clone();
            self.remember_sql(rel.clone(), state.browse().clone(), state.sql().to_owned());
            self.deferred_target = Some((rel, state.browse().clone()));
            self.not_editable = None;
            self.refusal = None;
            self.stale = false;
            self.reload = None;
        }
        cx.notify();
        true
    }

    // Leaves an idle tab with no results, as if never run; what it browses is the caller's.
    fn forget_results(&mut self, cx: &mut Context<Self>) {
        self.flush_history(cx);
        // A new run id and fresh run make the pane drop its pick and start at the top.
        self.run_id += 1;
        self.fresh_runs += 1;
        self.lose_drafts(cx);
        self.fresh_keeps = false;
        self.results.clear();
        self.resting = None;
        self.started.clear();
        self.cap = None;
        self.notice = None;
        self.kept.clear();
        self.kept_check.clear();
        self.clear_conflicts();
        self.count_before = None;
        self.count_carry = None;
        self.banner = None;
        self.append = None;
        self.first_rows = None;
        self.waited = None;
        self.last_auto_y = 0.0;
        self.pull_held = false;
        self.auto_blocked = false;
        self.edit_history.clear();
        // No field is left to show them, and the next Enter would apply them unseen.
        self.drafts.clear();
        if self.failure.is_none() {
            self.error = None;
        }
    }

    /// Some when result `stmt` came from the tab's SQL in this connection epoch on the open,
    /// unfenced session, `whole_result_export` offers it, and no export or count is running.
    pub fn whole_export(&self, stmt: usize) -> Option<WholeExport> {
        // A continuation's rows are not its SQL's own, and a busy session would be cut by an
        // export, so neither offers one.
        if self.append.is_some() || self.busy().is_some() {
            return None;
        }
        // A browse shows its table, not its SQL's rows, so it never re-runs as an export.
        let (r, engine) = self.rerunnable(stmt).filter(|_| !self.browses())?;
        let writes = r.writes.unwrap_or(Writes::Unknown);
        if whole_result_export(engine, self.read_only_level, writes) != Availability::Offered {
            return None;
        }
        let columns = r.store.columns();
        let parked = self.parked_result(r.stmt);
        let sql = self.rerun_sql(r)?;
        Some(WholeExport {
            sql,
            columns: columns.iter().map(|c| c.name().to_owned()).collect(),
            engine,
            session_gen: r.session_gen,
            parked,
            params: self.run_params.clone(),
        })
    }

    /// Sends `Command::Export` for result `stmt`; false when `whole_export(stmt)` is None.
    pub fn start_export(
        &mut self,
        stmt: usize,
        format: ExportFormat,
        path: PathBuf,
        options: ExportOptions,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Some(whole), Some(r)) = (self.whole_export(stmt), &self.runner) else {
            return false;
        };
        self.export_ids += 1;
        let id = self.export_ids;
        // The result's names travel with every format; the runner checks them for INSERT, whose
        // target maps columns by position.
        r.send(Command::Export {
            export_id: id,
            session_gen: whole.session_gen,
            sql: whole.sql,
            format: Box::new(format),
            path: path.clone(),
            options,
            expect_columns: whole.columns,
            params: whole.params,
        });
        self.export = Some(RunningExport { id, path, rows: 0 });
        self.export_end = None;
        cx.notify();
        true
    }

    /// Asks the runner to cancel the running export; its `ExportDone` then ends it.
    pub fn cancel_export(&mut self) {
        if let (Some(e), Some(r)) = (&self.export, &self.runner) {
            r.send(Command::CancelExport { export_id: e.id });
        }
    }

    /// Rows written so far while an export runs.
    pub fn exporting(&self) -> Option<u64> {
        self.export.as_ref().map(|e| e.rows)
    }

    /// The id and destination of the whole-result export in flight.
    pub fn running_export(&self) -> Option<(u64, &std::path::Path)> {
        self.export.as_ref().map(|e| (e.id, e.path.as_path()))
    }

    /// How the last export ended, until `take_export_end`.
    pub fn export_end(&self) -> Option<&ExportEnd> {
        self.export_end.as_ref()
    }

    /// Takes how the last export ended, so its notice shows once.
    pub fn take_export_end(&mut self) -> Option<ExportEnd> {
        self.export_end.take()
    }

    // A run, an export or a count holds the session: the runner drops a target, column, key,
    // stream or object read that meets one, so none is sent until it ends.
    fn session_busy(&self) -> bool {
        self.running || self.session_held()
    }

    // An export or a count re-runs a result on the session, which holds it as a run does.
    fn session_held(&self) -> bool {
        self.export.is_some() || self.counting().is_some()
    }

    // Ends the running export, if any, as `end` words it from its file name and rows so far.
    fn end_export(&mut self, end: impl FnOnce(String, u64) -> ExportEnd) {
        if let Some(e) = self.export.take() {
            let file = e.path.file_name().map_or_else(
                || e.path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            self.export_end = Some(end(file, e.rows));
        }
    }

    /// A browse state, or a table tab still loading its target.
    pub fn browses(&self) -> bool {
        self.browse.is_some()
            || self.target_pending.is_some()
            || self.target_landed.is_some()
            || self.deferred_target.is_some()
    }

    // Asks the runner to close and drops it with its pump, resetting the run's state; the
    // results stay on screen. Shared by `close`, `reconnect` and `switch_connection`.
    fn retire_runner(&mut self, cx: &mut Context<Self>) -> Closing {
        if self.confirm.is_none() {
            self.cut_replaced();
        }
        let events = self.runner.take().map(|r| {
            r.send(Command::Close);
            r.events()
        });
        let late = events.as_ref().and_then(|_| self.late_log(cx));
        self.pump = None;
        self.cancel = None;
        self.connected = false;
        self.current_database = None;
        self.running = false;
        self.confirm = None;
        self.paused = None;
        self.pulling = false;
        self.stopping = false;
        self.settling = false;
        // No event reaches a retired runner's model, so an unfinished statement ends here.
        self.finish_unfinished(StopReason::Closed);
        self.look_lost();
        // Its Close cancels the export, which deletes the temp file.
        self.end_export(|file, rows| ExportEnd::Cancelled { file, rows });
        self.end_count(|at_least| CountState::Cancelled { at_least });
        self.append = None;
        self.ticking = None;
        self.executing = None;
        // A retired session answers no stream read, so Follow ends with it.
        if let Some(view) = &mut self.message_view {
            view.stop(None);
        }
        self.message_task = None;
        self.groups_task = None;
        self.pending_task = None;
        self.txn_gone();
        self.flush_history(cx);
        cx.notify();
        // The debt goes with the session that made it, so a session opened next never pays early.
        Closing {
            events,
            connection: self.spec.connection.clone(),
            engine: self.spec_engine(),
            schema_owed: std::mem::take(&mut self.schema_owed),
            late,
        }
    }

    /// Applies one runner event; events from an earlier run are dropped, except `Settling`,
    /// whose drain belongs to whichever run left rows behind.
    pub fn apply(&mut self, event: Event) {
        // Noted before any filter: a replaced run's statement changed the schema all the same.
        if matches!(event, Event::Executing { .. }) {
            self.schema_owed |= starts_schema_change(self.spec_engine(), &event);
            if !self.session_state && leaves_state(self.spec_engine(), &event) {
                self.session_state = true;
                self.changed_session = Some(self.session_gen);
            }
        }
        self.settling = matches!(event, Event::Settling { .. });
        match event {
            Event::Connected {
                read_only,
                level,
                cancel,
                session_gen,
                ..
            } => {
                self.session_gen = session_gen;
                self.read_only = Some(read_only);
                self.read_only_level = level;
                self.connected = true;
                self.connected_at = Some(stamp());
                self.settings_end();
                self.session_state = false;
                self.current_database = None;
                self.cancel = Some(cancel);
                self.error = None;
                self.failure = None;
                // A Stop pressed before this was heard had no handle to fire, and a runner whose
                // statement has started reads none. On an idle session the next prepare spends it.
                if self.running && self.stop_asked && !self.withdrawn {
                    self.fire_cancel();
                }
            }
            Event::ConnectFailed {
                message,
                fix,
                retarget,
            } => {
                self.failure =
                    Some(ConnectFailure::new(message.clone(), fix).with_retarget(retarget));
                self.error = Some(message);
                self.pane_closed = false;
                self.failed_at = Some(stamp());
            }
            Event::SettingsChanged { database } => {
                self.settings_changed = true;
                self.changed_session = Some(self.session_gen);
                self.current_database = database;
            }
            // The runner already refused this run for the session it lost, so the tab does not
            // refuse the next one again.
            Event::SettingsLost { run_id } if run_id == self.run_id => {
                self.settings_end();
                self.notice = Some(runner::SETTINGS_LOST.into());
            }
            // A run-wide notice, since the result it follows may not be the one shown.
            Event::Unasked { run_id, note } if run_id == self.run_id => self.notice = Some(note),
            Event::Stopped { message } => {
                // The pump stays until the next run replaces it; dropping it here would
                // drop the task that is applying this event.
                self.runner = None;
                self.lost_settings |= self.settings_end();
                self.cancel = None;
                self.connected = false;
                self.current_database = None;
                self.running = false;
                self.confirm = None;
                self.paused = None;
                self.pulling = false;
                self.stopping = false;
                // A pending target will never be answered; parking the message ends the wait.
                self.target_queued = false;
                if let Some(rel) = self.target_pending.take() {
                    self.target_landed = Some((rel, Err(NotLanded::Failed(message.clone()))));
                }
                self.end_export(|file, rows| ExportEnd::Failed {
                    file,
                    rows,
                    reason: message.clone(),
                });
                self.end_count(|_| CountState::Failed(message.clone()));
                self.error = Some(message);
                self.pane_closed = false;
                self.failed_at = Some(stamp());
                self.failure = None;
                // No statement of a dead runner ends by itself, so none may stay "running".
                self.finish_unfinished(StopReason::Lost);
                self.look_lost();
                self.txn_gone();
            }
            // A read-only session closing to end a cut result is routine, not news.
            Event::Disconnected { reason } => {
                self.cancel = None;
                self.connected = false;
                self.current_database = None;
                if self.read_only != Some(true) {
                    self.notice = Some(reason);
                }
            }
            Event::Transaction {
                state,
                statements,
                since,
            } => self.txn_reported(state, statements, since),
            Event::TransactionLost { statements, kept } => self.txn_lost(statements, kept),
            Event::TransactionEnded { run_id, stmt } if run_id == self.run_id => {
                self.txn_ended(stmt);
            }
            Event::TransactionFailed { message, .. } => self.txn_failed(message),
            Event::SettleFailed {
                run_id,
                stmt,
                message,
            } => self.settle_failed(run_id, stmt, message),
            Event::AfterStop { run_id, stmt, news } if run_id == self.run_id => match news {
                StopNews::Overdue { open } => {
                    let sent = self.stop_sent.get_or_insert_with(|| StopSent {
                        at: Instant::now(),
                        behind: false,
                        overdue: None,
                    });
                    sent.overdue = Some(open);
                }
                // A write that the block would not undo, or one that failed late, has more to say
                // than that a Roll back removes it.
                StopNews::Held => {
                    if self.entry(stmt).after == Aftermath::Plain {
                        self.record_settle_failure(Some(stmt), HELD_WRITE);
                        self.entry(stmt).after = Aftermath::Held;
                        self.open_again(stmt);
                    }
                }
                StopNews::Dropped { returned, state } => {
                    let block = if state == TxnState::Idle {
                        DroppedIn::Alone
                    } else if state == TxnState::Open {
                        DroppedIn::Block
                    } else {
                        DroppedIn::Unclear
                    };
                    self.dropped = Some((stmt, Aftermath::Dropped { returned, block }));
                }
            },
            // A continuation fills to its cap like Fetch next, so its first-rows park is pulled.
            Event::Paused { run_id, stmt } if run_id == self.run_id => {
                self.paused = Some(stmt);
                self.waited = Some(stmt);
                if let Some((_, at, ..)) = self.executing.filter(|&(s, ..)| s == stmt) {
                    self.first_rows.get_or_insert((stmt, at.elapsed()));
                }
                if self.append.as_ref().is_some_and(|a| !a.drifted) {
                    self.pull();
                }
            }
            // At its cap a stream is no longer pulled by scrolling; it waits for a Fetch.
            Event::ParkedAtCap {
                run_id,
                stmt,
                outcome,
                elapsed,
            } if run_id == self.run_id => {
                self.paused = None;
                self.pulling = false;
                self.filling = false;
                self.waited = Some(stmt);
                // A re-run stopped at its cap has not loaded every matching row.
                self.kept_check.clear();
                // A continuation's runner counts only its own rows; result 0 holds them all.
                let mut outcome = outcome;
                if let Some(append) = &mut self.append {
                    outcome.rows = self.results.first().map_or(0, |r| r.store.received());
                    append.outcome = outcome.clone();
                }
                // A Fetch that parks after a Stop was sent keeps the Stop for the cut to come.
                let stopped = self
                    .cap
                    .as_ref()
                    .is_some_and(|c| c.stmt == stmt && !c.ended && c.stopped);
                self.cap = Some(Cap {
                    stmt,
                    outcome,
                    fetching: false,
                    ended: false,
                    expired: None,
                    stopped,
                });
                self.ticking = None;
                let elapsed = self.browse_elapsed(elapsed);
                self.entry(stmt).elapsed = Some(elapsed);
            }
            Event::ParkExpired { run_id, by } if run_id == self.run_id => {
                if let Some(cap) = &mut self.cap {
                    cap.expired = Some(match by {
                        ParkEnd::Idle => Expiry::Idle,
                        ParkEnd::StatementTimeout => Expiry::StatementTimeout,
                        ParkEnd::Lifetime(d) => Expiry::Lifetime(d),
                        ParkEnd::Memory => Expiry::Memory,
                        ParkEnd::AutoLoad(limit) => Expiry::AutoLoad(limit),
                    });
                }
            }
            Event::ParkReleased { run_id } if run_id == self.run_id => {
                if let Some(cap) = &mut self.cap {
                    cap.expired = Some(Expiry::Released);
                }
            }
            // A continuation keeps result 0's text and store; its SQL is only how it resumes.
            Event::Executing {
                run_id,
                stmt,
                sql,
                writes,
                can_persist,
            } if run_id == self.run_id && self.append.is_none() => {
                self.mark_started(stmt);
                self.executing = Some((stmt, Instant::now(), writes, can_persist));
                // A plan result names the user's statement, not the EXPLAIN text sent.
                let entry = self.entry(stmt);
                if entry.plan.is_none() {
                    entry.sql = sql;
                }
            }
            // A replaced run's write that began before the runner read of its end. No other event
            // of that run is kept, so its doubt is recorded here or never.
            Event::Executing {
                run_id,
                stmt,
                sql,
                can_persist: true,
                ..
            } if run_id < self.run_id && self.replaced_write != Some((run_id, stmt)) => {
                let message = CUT_WRITE.to_owned();
                let outcome = HistoryOutcome::Failed { message };
                let entry = self.entry_at(SystemTime::now(), &sql, Duration::ZERO, outcome);
                self.record(entry);
            }
            // A continuation appends by position, so one whose columns differ lands nothing.
            Event::StatementStarted {
                run_id, columns, ..
            } if run_id == self.run_id && self.append.is_some() => {
                // Should rows ever be added inside a block, the whole result is taken for its own.
                self.note_block();
                let loaded = self.results.first().map(|r| r.store.columns());
                if !loaded.is_some_and(|l| same_columns(l, &columns))
                    && let Some(append) = &mut self.append
                {
                    append.drifted = true;
                    if let Some(r) = &self.runner {
                        r.send(Command::Stop { run_id });
                    }
                } else if let Some(r) = self.results.first_mut() {
                    // Only a continuation that really began outdates an earlier late failure.
                    r.after = Aftermath::Plain;
                }
            }
            Event::StatementStarted {
                run_id,
                stmt,
                sql,
                columns,
                writes,
            } if run_id == self.run_id => {
                self.note_block();
                self.mark_started(stmt);
                let session_gen = self.session_gen;
                let ledger = self.ledger.clone();
                let entry = self.entry(stmt);
                entry.sql = sql;
                entry.store = ResultStore::with_ledger(columns, &ledger);
                // Closed before its columns came, it keeps none of its rows either.
                if entry.closed {
                    entry.store.release_rows();
                }
                entry.writes = Some(writes);
                entry.session_gen = session_gen;
                // A result with other column names drops its slot's view for good.
                if let Some(ix) = self.results.iter().position(|r| r.stmt == stmt)
                    && self.column_view(ix).is_none()
                {
                    self.column_views.remove(&ix);
                }
            }
            Event::NeedsConfirm {
                run_id,
                stmt,
                sql,
                kinds,
                analyze,
                write,
                commits_open,
            } if run_id == self.run_id => {
                self.mark_started(stmt);
                let ledger = self.ledger.clone();
                let entry = self.entry(stmt);
                entry.sql = sql.clone();
                entry.store = ResultStore::with_ledger(Arc::new([]), &ledger);
                self.confirm = Some(PendingConfirm {
                    run_id,
                    stmt,
                    sql,
                    kinds,
                    analyze,
                    write,
                    production: self.is_production(),
                    commits_open,
                });
            }
            // An explain is statement 0 and sends no StatementDone when it gets an answer.
            Event::Planned {
                run_id,
                result,
                elapsed,
            } if run_id == self.run_id => {
                self.ticking = None;
                let entry = self.entry(0);
                let end = match result {
                    Ok(output) => {
                        if let Some(plan) = &mut entry.plan {
                            plan.output = Some(Arc::new(output));
                        }
                        StatementEnd::Planned
                    }
                    Err(ExecuteError::Cancelled) => StatementEnd::Stopped {
                        rows: 0,
                        reason: StopReason::User,
                    },
                    Err(e) => StatementEnd::Failed(e),
                };
                entry.store.finish(end);
                entry.elapsed = Some(elapsed);
            }
            Event::Batch {
                run_id,
                stmt,
                batch,
            } if run_id == self.run_id => {
                self.pulling = false;
                let mut batch = batch;
                if let Some(append) = &mut self.append {
                    // A Skip re-run repeats the loaded rows first; only those past them land.
                    let left = append.skip - append.dropped;
                    let len = batch.len() as u64;
                    append.dropped += left.min(len);
                    if left > 0 {
                        batch = batch.skip(left.min(len) as usize);
                    }
                }
                match &self.append {
                    Some(a) if a.drifted => {}
                    Some(_) => {
                        self.entry(stmt).store.push(batch);
                        self.pull();
                    }
                    None => {
                        self.entry(stmt).store.push(batch);
                        if self.filling {
                            self.pull();
                        }
                    }
                }
            }
            Event::StatementDone {
                run_id,
                stmt,
                end,
                elapsed,
            } if run_id == self.run_id => {
                self.pulling = false;
                self.paused = None;
                self.stop_sent = None;
                self.filling = false;
                let fetching = self
                    .cap
                    .as_ref()
                    .is_some_and(|c| c.stmt == stmt && c.fetching);
                // A live park cut while a Count or Export holds the session was closed for it,
                // unless the user stopped it first or it was fetching; only this end marks it.
                let superseded = self.session_held();
                let counted = self.counting().is_some();
                if let Some(cap) = self.cap.as_mut().filter(|c| c.stmt == stmt) {
                    if superseded
                        && !cap.ended
                        && !cap.fetching
                        && !cap.stopped
                        && cap.expired.is_none()
                    {
                        cap.expired = Some(match counted {
                            true => Expiry::Counted,
                            false => Expiry::Superseded,
                        });
                    }
                    cap.ended = true;
                    cap.fetching = false;
                }
                self.stopping = false;
                // Judged by the runner's own end: `as_user_stop` hides the engine's answer.
                let mut after = None;
                if self.append.is_none() {
                    let entry = self.entry(stmt);
                    if entry.plan.is_none() {
                        let (sql, engine) = (entry.sql.clone(), entry.engine);
                        let left = self.aftermath_of(stmt, &sql, engine, &end);
                        let outcome = history_outcome(&end, engine, &left);
                        let record = self.history_entry(stmt, &sql, elapsed, outcome);
                        self.record(record);
                        after = Some(left);
                    }
                }
                let end = self.as_user_stop(stmt, end);
                // Judged on the raw end, before a continuation's is rewritten to Truncated. A
                // memory-budget stop latches too, harmlessly: that result is final either way.
                let failed = matches!(end, StatementEnd::Failed(_) | StatementEnd::Stopped { .. });
                let drifted = self.append.as_ref().is_some_and(|a| a.drifted);
                if (fetching || self.append.is_some()) && (failed || drifted) {
                    self.auto_blocked = true;
                }
                let end = match self.append.is_some() {
                    true => self.appended_end(stmt, end),
                    false => end,
                };
                let complete = matches!(end, StatementEnd::Complete(_));
                // A closed result opens again for a failure or a doubt its user has not seen.
                let news = matches!(end, StatementEnd::Failed(_))
                    || after.as_ref().is_some_and(|a| *a != Aftermath::Plain);
                self.ticking = None;
                let elapsed = self.browse_elapsed(elapsed);
                let entry = self.entry(stmt);
                entry.store.finish(end);
                entry.elapsed = Some(elapsed);
                // A continuation adds nothing to say of the browse it continues.
                if let Some(after) = after {
                    entry.after = after;
                }
                if news {
                    self.open_again(stmt);
                }
                if stmt == 0 {
                    self.check_kept(complete);
                }
                // `cancel` and `answer` withdraw the question themselves; this clears one
                // whose statement ended some other way.
                if self.confirm.as_ref().is_some_and(|p| p.stmt == stmt) {
                    self.confirm = None;
                }
            }
            Event::PrintedOtherwise { run_id } if run_id == self.run_id => self.printed_otherwise(),
            Event::PrintsSteadily { run_id } if run_id == self.run_id => self.unlooked = false,
            Event::RunDone { run_id } if run_id == self.run_id => {
                self.unlooked = false;
                // A continuation stopped or refused before its statement began reports no end,
                // so result 0 ends here as it stood. It loaded nothing, so only a click retries.
                if self.append.is_some()
                    && self
                        .results
                        .first()
                        .is_some_and(|r| r.store.end().is_none())
                {
                    self.finish_unfinished(StopReason::User);
                    self.ticking = None;
                    self.auto_blocked = true;
                }
                self.running = false;
                self.kept_check.clear();
                self.confirm = None;
                if let Some(said) = self.skipped_rest() {
                    self.notice = Some(said);
                }
            }
            // Only the answer the tab still waits for counts; a cleared wait drops it.
            Event::Target {
                rel,
                result,
                foreign_keys,
            } if self.target_pending.as_ref() == Some(&rel) => {
                self.target_pending = None;
                let under = (!self.settings_changed).then_some(self.settings_gen);
                let landed = result.map(|t| (t, foreign_keys, under));
                self.target_landed = Some((rel, landed.map_err(NotLanded::Failed)));
            }
            Event::ExportProgress { export_id, rows } => {
                if let Some(e) = self.export.as_mut().filter(|e| e.id == export_id) {
                    e.rows = rows;
                }
            }
            Event::ExportDone { export_id, result }
                if self.export.as_ref().is_some_and(|e| e.id == export_id) =>
            {
                self.end_export(|file, rows| match result {
                    Ok(summary) => ExportEnd::Done {
                        file,
                        rows: summary.rows,
                        full: summary.truncated.is_some(),
                        cells_cut: summary.cells_cut,
                        extra_results: summary.extra_results,
                    },
                    Err(ExportFailed::Export(ExportError::Cancelled { rows })) => {
                        ExportEnd::Cancelled { file, rows }
                    }
                    Err(ExportFailed::Export(ExportError::Destination(e))) => ExportEnd::Refused {
                        reason: land_error_text(&e),
                    },
                    Err(ExportFailed::Export(e)) => ExportEnd::Failed {
                        file,
                        rows,
                        reason: e.to_string(),
                    },
                    Err(ExportFailed::SessionReopened) => ExportEnd::Failed {
                        file,
                        rows: 0,
                        reason: SESSION_REOPENED.to_owned(),
                    },
                    Err(ExportFailed::Busy) => ExportEnd::Failed {
                        file,
                        rows: 0,
                        reason: EXPORT_REFUSED.to_owned(),
                    },
                });
            }
            Event::CountProgress { count_id, rows } => self.count_progress(count_id, rows),
            Event::CountDone { count_id, result } => self.count_done(count_id, result),
            Event::Executing { .. }
            | Event::StatementStarted { .. }
            | Event::NeedsConfirm { .. }
            | Event::Planned { .. }
            | Event::Batch { .. }
            | Event::Paused { .. }
            | Event::ParkedAtCap { .. }
            | Event::ParkExpired { .. }
            | Event::ParkReleased { .. }
            | Event::Unasked { .. }
            | Event::StatementDone { .. }
            | Event::RunDone { .. }
            | Event::PrintedOtherwise { .. }
            | Event::PrintsSteadily { .. }
            | Event::SettingsLost { .. }
            | Event::TransactionEnded { .. }
            | Event::AfterStop { .. }
            | Event::Target { .. }
            | Event::Settling { .. }
            | Event::ExportDone { .. } => {}
        }
    }

    /// Asks the runner which column of `rel` each of `columns` reads; the answer comes on the
    /// returned channel. Err while a run or an export holds the session, which answers only
    /// between them.
    pub fn source_columns(
        &mut self,
        rel: RelationRef,
        columns: Arc<[ColumnInfo]>,
        cx: &mut Context<Self>,
    ) -> Result<Receiver<SourceColumns>, String> {
        if self.closed {
            return Err("the tab is closed".to_owned());
        }
        if let Some(f) = self.fence {
            return Err(fence_text(f).to_owned());
        }
        if self.running {
            return Err("wait for the run to finish".to_owned());
        }
        if self.export.is_some() {
            return Err("wait for the export to finish".to_owned());
        }
        if self.counting().is_some() {
            return Err("wait for the count to finish".to_owned());
        }
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        let (reply, answer) = async_channel::bounded(1);
        if let Some(r) = &self.runner {
            r.send(Command::SourceColumns {
                rel,
                columns,
                reply,
            });
        }
        Ok(answer)
    }

    /// Shows the value of Redis key `key` in DB `db` as result 0, reading its first page now
    /// and later pages on `load_more_value`.
    pub fn open_key(&mut self, db: u32, key: Vec<u8>, cx: &mut Context<Self>) {
        if self.closed || self.fence.is_some() {
            return;
        }
        self.key_task = None;
        self.drop_message_view();
        self.results.clear();
        self.key_view = Some(KeyView::new(db, key));
        self.read_value(cx);
        cx.notify();
    }

    /// Asks for the value's next page; false when the value is read to its end, a page is
    /// already in flight, or a run or an export holds the session.
    pub fn load_more_value(&mut self, cx: &mut Context<Self>) -> bool {
        let more = self.key_view.as_ref().is_some_and(KeyView::has_more);
        more && self.message_view.is_none() && self.read_value(cx)
    }

    /// The key whose value this tab shows, if any.
    pub fn key_view(&self) -> Option<&KeyView> {
        self.key_view.as_ref()
    }

    /// Shows S3 object `key` in `bucket`: its HEAD and a preview of its first bytes, read now.
    /// False while the tab is closed, fenced, running or exporting, which leaves it as it was,
    /// and false when no runner starts, after the old results are cleared.
    pub fn open_object(&mut self, bucket: String, key: String, cx: &mut Context<Self>) -> bool {
        if self.closed || self.fence.is_some() || self.session_busy() {
            return false;
        }
        self.key_task = None;
        self.results.clear();
        let mut view = ObjectView::new(bucket, key);
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        let Some(runner) = &self.runner else {
            return false;
        };
        let (reply, answer) = async_channel::bounded(1);
        runner.send(Command::ReadObject {
            key: view.object_key(),
            reply,
        });
        view.begin();
        self.object_view = Some(view);
        self.key_task = Some(cx.spawn(async move |this, cx| {
            // The runner drops a read that meets a run, and a retired runner drops it too.
            let answer = (answer.recv().await).unwrap_or_else(|_| Err(SESSION_STOPPED.into()));
            let _ = this.update(cx, |m, cx| {
                m.key_task = None;
                if let Some(view) = &mut m.object_view {
                    match answer {
                        Ok((meta, preview)) => view.apply(meta, preview),
                        Err(e) => view.fail(e),
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    /// The S3 object this tab shows, if any.
    pub fn object_view(&self) -> Option<&ObjectView> {
        self.object_view.as_ref()
    }

    /// Shows the object's preview in `mode`; false when its bytes do not allow that mode.
    pub fn set_preview_mode(&mut self, mode: PreviewMode, cx: &mut Context<Self>) -> bool {
        let switched = self.object_view.as_mut().is_some_and(|v| v.set_mode(mode));
        if switched {
            cx.notify();
        }
        switched
    }

    // Sends the key view's next read to the runner and lands its answer in result 0.
    fn read_value(&mut self, cx: &mut Context<Self>) -> bool {
        if self.closed || self.fence.is_some() || self.session_busy() || self.message_view.is_some()
        {
            return false;
        }
        let Some(read) = self.key_view.as_ref().and_then(KeyView::read) else {
            return false;
        };
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        let Some(r) = &self.runner else {
            return false;
        };
        let (reply, answer) = async_channel::bounded(1);
        r.send(Command::ReadKey { read, reply });
        if let Some(view) = &mut self.key_view {
            view.begin();
        }
        self.key_task = Some(cx.spawn(async move |this, cx| {
            // The runner drops a read that meets a run, and a retired runner drops it too.
            let answer =
                (answer.recv().await).unwrap_or_else(|_| Err("the session stopped".into()));
            let _ = this.update(cx, |m, cx| {
                m.key_task = None;
                m.value_landed(answer, cx);
                m.search_new(cx);
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    // A first page, or one whose kind differs from the last because the read restarted on the
    // key's new kind, starts result 0 afresh; any other page appends to it. A stream's page
    // only gives the header: its rows are dropped and the stream view reads its newest page.
    fn value_landed(&mut self, answer: KeyValueAnswer, cx: &mut Context<Self>) {
        let Some(view) = &mut self.key_view else {
            return;
        };
        let page = match answer {
            Ok(page) => page,
            Err(e) => return view.fail(e),
        };
        if page.kind == KeyKind::Stream && self.message_view.is_none() {
            view.apply(page);
            let stream = MessageView::new(view.db(), view.key().to_vec());
            let read = stream.newest_read();
            self.results.clear();
            self.message_view = Some(stream);
            self.browse_messages(read, true, cx);
            return;
        }
        let restart = view.kind() != Some(&page.kind);
        let (columns, batch) = view.apply(page);
        let sql = view.title();
        if restart {
            self.results.clear();
        }
        if self.results.is_empty() {
            self.pane_closed = false;
            self.results.push(StatementResult {
                stmt: 0,
                sql,
                engine: Some(Engine::Redis),
                epoch: self.epoch,
                store: ResultStore::with_ledger(columns.into(), &self.ledger),
                elapsed: None,
                source: None,
                plan: None,
                writes: None,
                session_gen: 0,
                count: CountState::Idle,
                after: Aftermath::Plain,
                closed: false,
            });
        }
        let store = &mut self.results[0].store;
        store.push(batch);
        if !view.has_more() {
            let rows = store.rows();
            store.finish(StatementEnd::Complete(Outcome::complete(rows)));
        }
    }

    /// The stream view, once the key's first page showed it is a stream.
    pub fn message_view(&self) -> Option<&MessageView> {
        self.message_view.as_ref()
    }

    /// Turns Follow on, pauses it or turns it off. Never fires the session cancel: a poll in
    /// flight lands (at most FOLLOW_WAIT) and no next one is sent.
    pub fn set_follow(&mut self, follow: Follow, cx: &mut Context<Self>) {
        if let Some(view) = &mut self.message_view {
            view.set_follow(follow);
            self.flush_follow(cx);
            cx.notify();
        }
    }

    /// The ring caps a followed stream keeps; RING_ROWS and RING_BYTES until set.
    pub fn set_message_ring(&mut self, rows: u64, bytes: usize) {
        self.ring_rows = rows;
        self.ring_bytes = bytes;
    }

    // Sends Follow's next read when the session is free and nothing is in flight. Once a Run
    // has replaced result 0, that read is a fresh newest page rather than a poll.
    fn flush_follow(&mut self, cx: &mut Context<Self>) {
        if self.closed || self.fence.is_some() || self.session_busy() {
            return;
        }
        let Some(view) = &self.message_view else {
            return;
        };
        if self.message_run != self.run_id {
            if view.follow() == Follow::On && !view.reading() && !view.polling() {
                let read = view.newest_read();
                self.browse_messages(read, true, cx);
            }
            return;
        }
        let Some(read) = view.poll_read() else {
            return;
        };
        let Some(answer) = self.send_messages(MessageCall::Read(read), cx) else {
            return;
        };
        if let Some(view) = &mut self.message_view {
            view.begin_poll();
        }
        let sent = self.run_id;
        self.message_task = Some(cx.spawn(async move |this, cx| {
            let answer = answer.recv().await.ok();
            let _ = this.update(cx, |m, cx| {
                m.message_task = None;
                m.poll_landed(answer, sent, cx);
                m.flush_follow(cx);
                cx.notify();
            });
        }));
    }

    // A poll's rows go on top of result 0 and the ring trims the bottom. A poll that met a Run,
    // answer or error, is dropped unseen, so `newest` stays and the next poll reads the same
    // entries.
    fn poll_landed(&mut self, answer: Option<MessageAnswer>, sent: u64, cx: &mut Context<Self>) {
        let held = self.running || sent != self.run_id || self.message_run != self.run_id;
        let alive = self.runner.is_some();
        let Some(view) = &mut self.message_view else {
            return;
        };
        if held {
            return view.poll_dropped();
        }
        let page = match answer {
            Some(Ok(MessageReply::Page(page))) => page,
            Some(Ok(MessageReply::Groups(_))) => return view.stop(Some(UNEXPECTED_REPLY.into())),
            Some(Err(MessageError::NotFound)) => {
                return view.stop(Some("the stream no longer exists".into()));
            }
            Some(Err(e @ MessageError::WaitTooLong { max })) => {
                if !view.wait_too_long(max) {
                    view.stop(Some(e.to_string()));
                }
                return;
            }
            Some(Err(MessageError::Server { code, .. })) if code == "WRONGTYPE" => {
                let (db, key) = (view.db(), view.key().to_vec());
                return self.open_key(db, key, cx);
            }
            Some(Err(e)) => return view.stop(Some(e.to_string())),
            // The runner drops a read that meets a run; a retired runner ends Follow.
            None if alive => return view.poll_dropped(),
            None => return view.stop(None),
        };
        let Some(result) = self.results.first_mut() else {
            return view.poll_dropped();
        };
        let store = &mut result.store;
        store.push_newest(page.batch);
        let dropped = store.trim_oldest(self.ring_rows, self.ring_bytes);
        // A complete result stays complete only while the ring has dropped nothing.
        if store.end().is_some() {
            let rows = store.rows();
            if dropped == 0 && view.dropped() == 0 {
                store.finish(StatementEnd::Complete(Outcome::complete(rows)));
            } else {
                store.reopen();
            }
        }
        if dropped > 0 {
            view.note_dropped(dropped);
        }
        view.polled(page.next);
    }

    /// Asks for the page below the shown rows; false without one or while a read is in flight.
    pub fn older_messages(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(read) = self.message_view.as_ref().and_then(MessageView::older_read) else {
            return false;
        };
        self.browse_messages(read, false, cx)
    }

    /// Opens the groups panel as Loading and asks for the stream's groups.
    pub fn load_groups(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.message_source() else {
            return false;
        };
        let Some(answer) = self.send_messages(MessageCall::Groups(source), cx) else {
            return false;
        };
        if let Some(view) = &mut self.message_view {
            view.set_groups(Some(Panel::Loading));
        }
        self.groups_task = Some(cx.spawn(async move |this, cx| {
            let answer = answer.recv().await.ok();
            let _ = this.update(cx, |m, cx| {
                m.groups_task = None;
                let panel = match answer {
                    Some(Ok(MessageReply::Groups(groups))) => Panel::Ready(
                        groups
                            .iter()
                            .map(|g| GroupRow {
                                name: g.name.clone(),
                                text: group_text(&g.name, g.consumers, g.pending, g.lag),
                            })
                            .collect(),
                    ),
                    Some(Ok(MessageReply::Page(_))) => Panel::Failed(UNEXPECTED_REPLY.into()),
                    Some(Err(e)) => Panel::Failed(e.to_string()),
                    None => Panel::Failed(SESSION_STOPPED.into()),
                };
                if let Some(view) = &mut m.message_view {
                    view.set_groups(Some(panel));
                }
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    /// Closes the groups panel and its pending list.
    pub fn close_groups(&mut self, cx: &mut Context<Self>) {
        self.groups_task = None;
        self.pending_task = None;
        if let Some(view) = &mut self.message_view {
            view.set_groups(None);
        }
        cx.notify();
    }

    /// Asks for up to MESSAGE_PAGE pending entries of `group`, oldest first.
    pub fn load_pending(&mut self, group: String, cx: &mut Context<Self>) -> bool {
        let Some(source) = self.message_source() else {
            return false;
        };
        let call = MessageCall::Pending {
            source,
            group: group.clone(),
            want: MESSAGE_PAGE,
        };
        let Some(answer) = self.send_messages(call, cx) else {
            return false;
        };
        if let Some(view) = &mut self.message_view {
            view.set_pending(group.clone(), Panel::Loading);
        }
        self.pending_task = Some(cx.spawn(async move |this, cx| {
            let answer = answer.recv().await.ok();
            let _ = this.update(cx, |m, cx| {
                m.pending_task = None;
                let panel = match answer {
                    Some(Ok(MessageReply::Page(page))) => Panel::Ready(pending_rows(&page.batch)),
                    Some(Ok(MessageReply::Groups(_))) => Panel::Failed(UNEXPECTED_REPLY.into()),
                    Some(Err(e)) => Panel::Failed(e.to_string()),
                    None => Panel::Failed(SESSION_STOPPED.into()),
                };
                if let Some(view) = &mut m.message_view {
                    view.set_pending(group, panel);
                }
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    fn message_source(&self) -> Option<SourceRef> {
        let view = self.message_view.as_ref()?;
        Some(SourceRef::redis(view.db(), view.key().to_vec()))
    }

    // Forgets the stream view and drops every stream answer still in flight.
    fn drop_message_view(&mut self) {
        self.message_view = None;
        self.message_task = None;
        self.groups_task = None;
        self.pending_task = None;
    }

    // Sends one stream call to the runner, starting it if needed; None while the tab may not
    // read (closed, fenced or running a statement).
    fn send_messages(
        &mut self,
        call: MessageCall,
        cx: &mut Context<Self>,
    ) -> Option<Receiver<MessageAnswer>> {
        if self.closed || self.fence.is_some() || self.session_busy() {
            return None;
        }
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        let (reply, answer) = async_channel::bounded(1);
        self.runner
            .as_ref()?
            .send(Command::Messages { call, reply });
        Some(answer)
    }

    // Sends a browse page read; `first` marks the newest page, which starts result 0.
    fn browse_messages(&mut self, read: MessageRead, first: bool, cx: &mut Context<Self>) -> bool {
        let want = read.want;
        let Some(answer) = self.send_messages(MessageCall::Read(read), cx) else {
            return false;
        };
        if let Some(view) = &mut self.message_view {
            view.begin_read();
        }
        let sent = self.run_id;
        self.message_task = Some(cx.spawn(async move |this, cx| {
            let answer = answer.recv().await.ok();
            let _ = this.update(cx, |m, cx| {
                m.message_task = None;
                m.browse_landed(answer, want, first, sent, cx);
                m.search_new(cx);
                m.flush_follow(cx);
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    // A short page that no byte bound cut is the last one older. The newest page starts result 0
    // even when empty; an older page goes below the rows, and an empty one adds nothing.
    fn browse_landed(
        &mut self,
        answer: Option<MessageAnswer>,
        want: u32,
        first: bool,
        sent: u64,
        cx: &mut Context<Self>,
    ) {
        // An answer sent before a Run, or landing while one holds the session, belongs to no
        // shown result: neither its rows nor its error may touch the Run's.
        let held =
            self.running || sent != self.run_id || (!first && self.message_run != self.run_id);
        let Some(view) = &mut self.message_view else {
            return;
        };
        if held {
            return view.read_dropped();
        }
        let page = match answer {
            Some(Ok(MessageReply::Page(page))) => page,
            Some(Ok(MessageReply::Groups(_))) => return view.fail(UNEXPECTED_REPLY.into()),
            Some(Err(MessageError::Server { code, .. })) if code == "WRONGTYPE" => {
                let (db, key) = (view.db(), view.key().to_vec());
                return self.open_key(db, key, cx);
            }
            Some(Err(e)) => return view.fail(e.to_string()),
            None => return view.fail(SESSION_STOPPED.into()),
        };
        let last = page.batch.len() < want as usize && page.truncated_by.is_none();
        view.browsed(page.next, page.prev, first, last);
        if first {
            let sql = self
                .key_view
                .as_ref()
                .map(KeyView::title)
                .unwrap_or_default();
            self.results.clear();
            self.pane_closed = false;
            self.results.push(StatementResult {
                stmt: 0,
                sql,
                engine: Some(Engine::Redis),
                epoch: self.epoch,
                store: ResultStore::with_ledger(page.columns.into(), &self.ledger),
                elapsed: None,
                source: None,
                plan: None,
                writes: None,
                session_gen: 0,
                count: CountState::Idle,
                after: Aftermath::Plain,
                closed: false,
            });
            self.message_run = self.run_id;
        }
        let Some(result) = self.results.first_mut() else {
            return;
        };
        let store = &mut result.store;
        if !page.batch.is_empty() {
            store.reopen();
            store.push(page.batch);
        }
        if last {
            let rows = store.rows();
            store.finish(StatementEnd::Complete(Outcome::complete(rows)));
        }
    }

    /// Starts the runner if needed and asks it for `rel`'s target; the tab browses once it lands.
    pub fn load_target(&mut self, rel: RelationRef, cx: &mut Context<Self>) {
        self.load_target_filtered(rel, None, cx);
    }

    /// `load_target` whose first browse state carries `filter`.
    pub fn load_target_filtered(
        &mut self,
        rel: RelationRef,
        filter: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.load_target_browse(rel, Browse::new(filter, None), cx);
    }

    /// `load_target` whose first browse state carries `browse`'s filters and sort.
    pub fn load_target_browse(&mut self, rel: RelationRef, browse: Browse, cx: &mut Context<Self>) {
        if self.closed || self.fence.is_some() {
            return;
        }
        // A run or an export drops a Target, so the target replaces it as a new Run would: it
        // is stopped as Cancel stops it, and the Target goes out once it has ended.
        let queued = self.session_busy();
        if self.running {
            self.stop_run();
        }
        self.cancel_export();
        self.cancel_count();
        if self.runner.is_none() {
            // The new target replaces any pending one, so a new runner need not ask for both.
            self.target_pending = None;
            self.start_runner(cx);
        }
        if let Some(r) = self.runner.as_ref().filter(|_| !queued) {
            r.send(Command::Target { rel: rel.clone() });
        }
        self.target_queued = queued;
        self.target_landed = None;
        // A question about showing the table this one replaces has nothing left to show.
        self.drop_questions(|a| matches!(a, Discard::Open(_)));
        self.not_editable = None;
        self.target_pending = Some(rel);
        self.target_browse = browse;
        self.stays_if_unfound = false;
        self.deferred_target = None;
        self.refusal = None;
        cx.notify();
    }

    /// Has the load just asked for leave the tab on the table it shows, with a notice, when the
    /// connection fails or changes, or the table is gone. A later load is asked for afresh.
    pub fn stay_if_unfound(&mut self) {
        self.stays_if_unfound = true;
    }

    /// Holds `rel` and `browse` so the next run loads the target and browses instead of
    /// running the editor's text: a restored table tab runs nothing until asked.
    pub fn defer_target(&mut self, rel: RelationRef, browse: Browse, cx: &mut Context<Self>) {
        self.deferred_target = Some((rel, browse));
        // A reason left standing would be about another table.
        self.refusal = None;
        cx.notify();
    }

    /// The restored table the next run browses, if any.
    pub fn deferred_target(&self) -> Option<&RelationRef> {
        self.deferred_target.as_ref().map(|(rel, _)| rel)
    }

    /// The filters and sort this tab browses with, whether browsing, waiting for its target or
    /// deferred; None when it does not browse.
    pub fn browse_settings(&self) -> Option<Browse> {
        if let Some(state) = &self.browse {
            return Some(state.browse().clone());
        }
        if self.target_pending.is_some() || self.target_landed.is_some() {
            return Some(self.target_browse.clone());
        }
        self.deferred_target.as_ref().map(|(_, b)| b.clone())
    }

    /// The table this tab ends up showing, all of it told together: the one on its way, else the
    /// one whose rows show, else the one waiting for Run. None when it does not browse.
    pub fn heads_for(&self) -> Option<Heading<'_>> {
        let (relation, browse) = if let Some(rel) = self.target_on_its_way() {
            (rel, &self.target_browse)
        } else if let Some(state) = self.started_browse() {
            (state.target().relation(), state.browse())
        } else {
            self.deferred_target.as_ref().map(|(rel, b)| (rel, b))?
        };
        Some(Heading {
            relation,
            browse,
            sql: self.sql_of(relation, browse),
        })
    }

    // The SQL that browses `rel` with exactly `browse`, so no text of another table or of other
    // filters is ever taken for it; else the plain select of `rel`.
    fn sql_of(&self, rel: &RelationRef, browse: &Browse) -> Option<String> {
        let states = [self.started_browse(), self.browse.as_ref()];
        let state = (states.into_iter().flatten())
            .find(|s| s.target().relation() == rel && s.browse() == browse);
        if let Some(state) = state {
            return Some(state.sql().to_owned());
        }
        let known = self.known_sql.as_ref();
        if let Some(known) = known.filter(|k| k.relation == *rel && k.browse == *browse) {
            return Some(known.sql.clone());
        }
        let conn = self.spec.workspace.connection(&self.spec.connection)?;
        Some(select_text(&conn, rel))
    }

    /// Keeps `sql` as the text that browses `relation` with `browse`, for a table that waits.
    pub fn remember_sql(&mut self, relation: RelationRef, browse: Browse, sql: String) {
        self.known_sql = Some(KnownSql {
            relation,
            browse,
            sql,
        });
    }

    /// The relation whose description has been asked for and not yet landed.
    pub fn target_pending(&self) -> Option<&RelationRef> {
        self.target_pending.as_ref()
    }

    /// The table this tab browses, if any.
    pub fn browse(&self) -> Option<&BrowseState> {
        self.browse.as_ref()
    }

    /// The chip text of a table tab that cannot be edited: its engine cannot edit rows yet, or
    /// the table itself says why (a MySQL table without a usable key, a MyISAM table).
    pub fn not_editable(&self) -> Option<&str> {
        self.not_editable.as_deref()
    }

    /// Stores `state`, sets the chip from its target's `NotEditable` reason, clears the filter
    /// error, emits `BrowseEvent::Run(state.sql())`. If that run never starts, the browse before
    /// comes back.
    pub fn set_browse(&mut self, state: BrowseState, cx: &mut Context<Self>) {
        self.set_browse_over(state, self.drafts.clone(), cx);
    }

    // `set_browse`, with the texts typed over the browse it replaces.
    fn set_browse_over(
        &mut self,
        state: BrowseState,
        typed: HashMap<String, String>,
        cx: &mut Context<Self>,
    ) {
        let sql = state.sql().to_owned();
        self.not_editable = not_editable_reason(&state);
        let before = self.browse.replace(state);
        match &mut self.unstarted {
            // The change before this one never ran, so its rows are still the ones to go back to.
            Some(first) => first.typed.extend(typed),
            None if before.is_some() || !self.results.is_empty() => {
                self.unstarted = Some(Unstarted { before, typed });
            }
            None => {}
        }
        self.refusal = None;
        cx.emit(BrowseEvent::Run(sql));
        cx.notify();
    }

    /// Drops the browse state, any pending target and the filter error.
    pub fn clear_browse(&mut self, cx: &mut Context<Self>) {
        // The editor calls this on every keystroke, so an idle clear stays silent.
        let browsed = self.browses();
        self.unstarted = None;
        let changed = self.abort_save(cx)
            | self.browse.take().is_some()
            | self.target_pending.take().is_some()
            | self.deferred_target.take().is_some()
            | self.target_landed.take().is_some()
            | self.not_editable.take().is_some()
            | self.refusal.take().is_some()
            | !self.drafts.is_empty()
            | !self.edits.is_empty()
            | self.banner.take().is_some()
            | self.discard.take().is_some();
        self.target_browse = Browse::default();
        self.drafts.clear();
        self.edits.clear();
        self.edit_history.clear();
        self.stale = false;
        self.reload = None;
        self.count_next = None;
        self.keep_next = false;
        self.apply_held(cx);
        if browsed {
            cx.emit(BrowseEvent::Cleared);
        }
        if changed {
            cx.notify();
        }
    }

    /// `with_next_sort` then `set_browse`; a valid sort with edits staged asks
    /// `Discard::Sort` instead. False without a browse state, on Err, or when it asks.
    pub fn cycle_sort(&mut self, column: &str, cx: &mut Context<Self>) -> bool {
        if self.fence.is_some() {
            return false;
        }
        match self.browse.as_ref().map(|s| s.with_next_sort(column)) {
            Some(Ok(next)) => self.guard(Discard::Sort(column.to_owned()), next, cx),
            _ => false,
        }
    }

    /// The browse sort set outright, through the discard guard. False without a browse, on an
    /// unknown or unsortable column, when unchanged, or when it asks.
    pub fn set_sort(&mut self, sort: Option<Sort>, cx: &mut Context<Self>) -> bool {
        if self.fence.is_some() {
            return false;
        }
        let Some(state) = &self.browse else {
            return false;
        };
        if state.browse().sort == sort {
            return false;
        }
        match state.with_sort(sort.clone()) {
            Ok(next) => self.guard(Discard::SetSort(sort), next, cx),
            Err(_) => false,
        }
    }

    /// Sorts statement `stmt`'s loaded rows by data column `col` (Some(descending)) or restores
    /// loaded order (None). False for statement 0 of a browse result, out of range, no change, or
    /// when it asks.
    pub fn sort_loaded(
        &mut self,
        stmt: usize,
        col: usize,
        sort: Option<bool>,
        cx: &mut Context<Self>,
    ) -> bool {
        if stmt == 0 && self.browse_result() {
            return false;
        }
        let open = self.results.get_mut(stmt).filter(|r| !r.closed);
        let Some(store) = open.map(|r| &mut r.store) else {
            return false;
        };
        if col >= store.columns().len() || store.local_sort() == sort.map(|d| (col, d)) {
            return false;
        }
        if !self.ask_discard(Discard::SortLoaded(stmt, col, sort), cx) {
            return false;
        }
        let Some(store) = self.results.get_mut(stmt).map(|r| &mut r.store) else {
            return false;
        };
        match sort {
            Some(descending) => store.sort_local(col, descending),
            None => store.clear_local_sort(),
        }
        self.search_new(cx);
        cx.notify();
        true
    }

    /// Applies a validated browse change at once with nothing staged; otherwise asks.
    fn guard(&mut self, action: Discard, next: BrowseState, cx: &mut Context<Self>) -> bool {
        if self.ask_discard(action, cx) {
            self.change_browse(next, cx);
            true
        } else {
            false
        }
    }

    // Browses the user's change, which is newer than another table on its way. A reload of the same
    // table lands with it; once filtered it holds the change's run back, so an unfiltered run still
    // live ends here rather than fill in under the filter.
    fn change_browse(&mut self, next: BrowseState, cx: &mut Context<Self>) {
        let on_its_way = self.target_on_its_way();
        if on_its_way.is_some_and(|rel| rel != next.target().relation()) {
            self.target_pending = None;
            self.target_queued = false;
            // The change runs the browse itself, so staying must not.
            let behind = self.behind.take();
            self.stay(cx);
            self.behind = behind;
        } else if on_its_way.is_some() {
            let held_back = self.loads_filtered();
            self.target_browse = next.browse().clone();
            // Only a Stop: a cancel could hit the table's description, read before the run. A
            // queued load has stopped the run already.
            if !held_back
                && self.loads_filtered()
                && self.running
                && !self.target_queued
                && let Some(r) = &self.runner
            {
                r.send(Command::Stop {
                    run_id: self.run_id,
                });
            }
        }
        self.set_browse(next, cx);
    }

    /// True when nothing is staged and nothing typed is open over the rows, so a guarded action may
    /// go ahead (a question left over from edits since dropped goes with it, and the table it asked
    /// to show). Otherwise records the question, unless one is already pending, and returns false.
    fn ask_discard(&mut self, action: Discard, cx: &mut Context<Self>) -> bool {
        let typed = self.typed_over(&action);
        if self.edits.is_empty() && !typed {
            if let Some(q) = self.discard.take() {
                if matches!(q.action, Discard::Open(_)) {
                    self.stay(cx);
                }
                cx.notify();
            }
            return true;
        }
        if self.discard.is_none() {
            self.discards += 1;
            self.discard = Some(PendingDiscard {
                id: self.discards,
                title: staged::discard_title(self.edits.len()),
                detail: tab_question::UNSAVED.to_owned(),
                fields: 0,
                drafts: 0,
                settled: !typed,
                action,
            });
            cx.notify();
        }
        false
    }

    /// Runs `sql` at once (true) with nothing staged; otherwise asks (false).
    pub fn request_run(&mut self, sql: String, cx: &mut Context<Self>) -> bool {
        self.request_run_at(sql, 0, cx)
    }

    /// `request_run` for text that begins at editor offset `start`; Discard runs it there.
    /// A restored table tab's first run loads its target instead, browsing as it was left.
    pub fn request_run_at(&mut self, sql: String, start: usize, cx: &mut Context<Self>) -> bool {
        self.request_run_with(sql, start, ParamValues::default(), cx)
    }

    /// `request_run_at`, binding `params` to the text's placeholders.
    pub fn request_run_with(
        &mut self,
        sql: String,
        start: usize,
        params: ParamValues,
        cx: &mut Context<Self>,
    ) -> bool {
        if let Some(ran) = self.run_preempted(cx) {
            return ran;
        }
        let asked = self.discard.is_some();
        if self.ask_discard(Discard::Run(sql.clone(), params.clone()), cx) {
            self.run_at(sql, start, params, cx);
            true
        } else {
            if !asked {
                self.discard_start = start;
            }
            false
        }
    }

    // A run decided before its text matters: a fenced tab runs nothing (Some(false)) and a
    // restored table tab loads its target (Some(true)), as one already loading a filtered table,
    // or another than it shows, goes on doing. None lets the text run.
    fn run_preempted(&mut self, cx: &mut Context<Self>) -> Option<bool> {
        if self.fence.is_some() {
            self.give_up_run(cx);
            return Some(false);
        }
        if self.loads_filtered() || self.leaves_browse() {
            // One described but held for edits since undone shows now.
            if !self.holds_rows() {
                self.flush_browse(cx);
            }
            return Some(true);
        }
        let (rel, browse) = self.deferred_target.take()?;
        self.load_target_browse(rel, browse, cx);
        Some(true)
    }

    /// True when the fence or a restored table decides the next run, which then needs no
    /// text: a restored table loads its target.
    pub fn preempt_run(&mut self, cx: &mut Context<Self>) -> bool {
        self.run_preempted(cx).is_some()
    }

    /// Holds `ask` until the view answers it with `answer_params`; a run the fence or a
    /// restored table decides asks nothing.
    pub fn ask_params(&mut self, ask: ParamAsk, cx: &mut Context<Self>) {
        if self.run_preempted(cx).is_some() {
            return;
        }
        self.params_ask = Some(ask);
        cx.notify();
    }

    /// The run waiting on parameter values.
    pub fn params_ask(&self) -> Option<&ParamAsk> {
        self.params_ask.as_ref()
    }

    /// Some runs the asked text with the values; None cancels and nothing runs, so a browse
    /// change that waited for it goes back to the browse before.
    pub fn answer_params(&mut self, values: Option<ParamValues>, cx: &mut Context<Self>) {
        let Some(ask) = self.params_ask.take() else {
            return;
        };
        match values {
            Some(values) => {
                let waited = self.unstarted.is_some();
                self.request_run_with(ask.sql, ask.start, values, cx);
                if waited && self.unstarted.is_none() && self.running {
                    cx.emit(BrowseStarted);
                }
            }
            None => {
                self.give_up_run(cx);
                cx.notify();
            }
        }
    }

    /// `clear_browse` at once (true) with nothing staged; otherwise asks (false).
    pub fn request_clear_browse(&mut self, cx: &mut Context<Self>) -> bool {
        if self.fence.is_some() {
            return false;
        }
        if self.ask_discard(Discard::Edit, cx) {
            self.clear_browse(cx);
            true
        } else {
            false
        }
    }

    /// The discard question waiting on an answer.
    pub fn discard_question(&self) -> Option<&PendingDiscard> {
        self.discard.as_ref()
    }

    /// Answers question `id`. Discard performs the action and, once it took effect, clears
    /// the edits, history and banner; Keep drops the question. Returns the action; None for
    /// a stale id, or a Discard refused under the fence. A close, and a sort or filter of loaded
    /// rows, need no session, so the fence lets them through.
    pub fn answer_discard(
        &mut self,
        id: u64,
        discard: bool,
        cx: &mut Context<Self>,
    ) -> Option<Discard> {
        if self.discard.as_ref().map(|q| q.id) != Some(id) {
            return None;
        }
        // Discard would drop the edits for an action the fence refuses, so the question waits.
        let local = (self.discard.as_ref()).is_some_and(|q| {
            matches!(
                q.action,
                Discard::Close(_) | Discard::SortLoaded(..) | Discard::FilterLoaded(..)
            )
        });
        if discard && self.fence.is_some() && !local {
            return None;
        }
        let action = self.discard.take()?.action;
        if discard {
            self.agree_to(&action);
        }
        let answered = self.settle_discard(action, discard, cx);
        // A table that landed meanwhile waited for this answer.
        self.flush_browse(cx);
        Some(answered)
    }

    fn settle_discard(
        &mut self,
        action: Discard,
        discard: bool,
        cx: &mut Context<Self>,
    ) -> Discard {
        // Keep puts the applied texts back in the fields, and Discard applies the typed ones,
        // which come back if their run never starts.
        let mut typed = self.drafts.clone();
        if matches!(action, Discard::Filter(..)) {
            self.drop_drafts();
        }
        cx.notify();
        if !discard {
            if matches!(action, Discard::Open(_)) {
                self.stay(cx);
            } else if matches!(action, Discard::Run(..)) {
                self.give_up_run(cx);
            }
            return action;
        }
        match &action {
            // `clear_browse` drops the edits, history and banner itself. A run's go first, so a
            // commit still settling does not refuse the run the user chose to discard for.
            Discard::Run(sql, params) => {
                self.edits.clear();
                self.edit_history.clear();
                self.banner = None;
                self.run_at(sql.clone(), self.discard_start, params.clone(), cx)
            }
            Discard::Explain(request) => {
                self.edits.clear();
                self.edit_history.clear();
                self.banner = None;
                self.explain_at(request.clone(), self.discard_start, cx)
            }
            Discard::Edit => self.clear_browse(cx),
            Discard::Close(ix) => self.close_discarding(*ix),
            Discard::SortLoaded(stmt, col, sort) => {
                self.sort_loaded(*stmt, *col, *sort, cx);
            }
            Discard::FilterLoaded(stmt, col, text) => {
                self.type_loaded(*stmt, *col, text, cx);
                // Enter asked, so it does not wait for the typing to rest.
                self.apply_loaded(*stmt, cx);
            }
            Discard::Rerun(raise) => {
                if *raise {
                    self.run_again(cx);
                } else {
                    self.rerun(cx);
                }
            }
            // The caller lands the table, now that nothing is staged.
            Discard::Open(_) => {
                self.edits.clear();
                self.edit_history.clear();
                self.banner = None;
            }
            // Recomputed, since the question only held the request. The edits go before
            // `set_browse` emits its run, so that run does not ask again.
            Discard::Filter(..) | Discard::Sort(_) | Discard::SetSort(_) => {
                let next = match (&action, &self.browse) {
                    (Discard::Filter(f, columns), Some(state)) => {
                        tab_filter::refiltered(state, f, columns.clone())
                            .map_err(|e| Some((f.clone(), e)))
                    }
                    (Discard::Sort(c), Some(state)) => state.with_next_sort(c).map_err(|_| None),
                    (Discard::SetSort(s), Some(state)) => {
                        state.with_sort(s.clone()).map_err(|_| None)
                    }
                    _ => return action,
                };
                match next {
                    Ok(next) => {
                        self.edits.clear();
                        self.edit_history.clear();
                        self.banner = None;
                        self.change_browse(next, cx);
                        if let Some(unstarted) = &mut self.unstarted {
                            typed.extend(std::mem::take(&mut unstarted.typed));
                            unstarted.typed = typed;
                        }
                    }
                    Err(Some((filter, e))) => self.refuse_filter(&filter, e, cx),
                    Err(None) => {}
                }
            }
        }
        action
    }

    /// `browse::edit_block` over the browse state, `read_only() == Some(true)` and the last
    /// run's text, then changed session settings, then a failed run; None without a browse
    /// state or before the first result of a run has ended.
    pub fn edit_block(&self) -> Option<EditBlock> {
        let state = self.browse.as_ref()?;
        if !(self.results.iter()).any(|r| !r.closed && r.store.end().is_some()) {
            return None;
        }
        let last_run = self.run_text.as_ref().map(|(_, text)| text.as_str());
        let settings = self.settings_changed.then_some(EditBlock::SettingsChanged);
        browse::edit_block(state, self.read_only == Some(true), last_run)
            .or(settings)
            .or_else(|| {
                self.results
                    .first()
                    .is_some_and(|r| r.store.end().is_some_and(failed_or_skipped))
                    .then_some(EditBlock::RunFailed)
            })
    }

    /// Browse state, read-write session with unchanged settings, exactly one result, the last
    /// run is the browse SQL, and that statement did not end Failed or Skipped. True while the
    /// stream is parked.
    pub fn editable(&self) -> bool {
        self.read_only == Some(false)
            && !self.settings_changed
            && self.browse_result()
            && self
                .browse
                .as_ref()
                .is_some_and(|s| s.target().has_identity())
    }

    /// A browse state, exactly one result, the last run's text is the browse SQL (trimmed),
    /// that statement did not end Failed or Skipped, and its loaded rows are not sorted, nor is a
    /// filter over them in force or on its way. Read-only and identity do not matter.
    pub fn browse_result(&self) -> bool {
        self.results.len() == 1
            && self.ran_browse()
            // One opened again after its close has no rows left to edit or continue.
            && !self.results[0].closed
            && !self.results[0].store.released()
            && !self.results[0].store.end().is_some_and(failed_or_skipped)
            // Edits name rows by position, which a sort or filter over the loaded rows changes.
            && self.results[0].store.local_sort().is_none()
            && !self.first_holds_filter()
    }

    // Whether the last run, which may go on, is the browse's own.
    fn ran_browse(&self) -> bool {
        let last_run = self.run_text.as_ref().map(|(_, text)| text.trim());
        (self.browse.as_ref()).is_some_and(|state| last_run == Some(state.sql().trim()))
    }

    /// The staged edits of the browse result.
    pub fn edits(&self) -> &StagedEdits {
        &self.edits
    }

    /// `staged::grid_row(table_row, self.edits().inserted())`.
    pub fn grid_row(&self, table_row: usize) -> GridRow {
        staged::grid_row(table_row, self.edits.inserted())
    }

    /// The shown value of a cell Set NULL or Set DEFAULT may change: editable tab, save
    /// Idle, an editable target column (never a locator), and a live loaded row in the
    /// result (not deleted, a supported value kind) or an existing inserted row.
    pub fn settable(&self, at: GridRow, col: usize) -> Option<EditValue> {
        self.settable_cell(at, col).map(|cell| cell.shown)
    }

    /// Whether `settable(at, col)` is Some, without copying the cell's value.
    pub fn can_set(&self, at: GridRow, col: usize) -> bool {
        self.settable_guard(at, col).is_some()
    }

    /// Whether the browsed table's column behind result column `col` accepts NULL; false
    /// when the column or the browse target is unknown.
    pub fn nullable(&self, col: usize) -> bool {
        let Some(name) = self
            .results()
            .first()
            .and_then(|r| r.store.columns().get(col))
        else {
            return false;
        };
        self.browse()
            .and_then(|b| b.target().column(name.name()))
            .is_some_and(|c| c.meta().nullable())
    }

    /// In-cell editor text: single-line text as is, "" for NULL or DEFAULT; None for bytes,
    /// multi-line text, or a cell `settable` refuses.
    pub fn cell_text_at(&self, at: GridRow, col: usize) -> Option<String> {
        editor_text(&self.settable(at, col)?)
    }

    /// Stages typed text; false when `cell_text_at` is None. Empty text keeps a shown NULL
    /// or DEFAULT, is NULL over a loaded NULL, and is empty text otherwise.
    pub fn stage_text(
        &mut self,
        at: GridRow,
        col: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(cell) = self
            .settable_cell(at, col)
            .filter(|cell| editor_text(&cell.shown).is_some())
        else {
            return false;
        };
        let value = if !text.is_empty() {
            EditValue::Text(text.to_owned())
        } else {
            match (&cell.shown, &cell.loaded) {
                (EditValue::Null | EditValue::Default, _) => cell.shown.clone(),
                (_, Some((_, SortValue::Null))) => EditValue::Null,
                _ => EditValue::Text(String::new()),
            }
        };
        self.stage_settable(at, col, cell, value, cx)
    }

    /// Stages `value` on a `settable` cell; false otherwise.
    pub fn set_value(
        &mut self,
        at: GridRow,
        col: usize,
        value: EditValue,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(cell) = self.settable_cell(at, col) else {
            return false;
        };
        self.stage_settable(at, col, cell, value, cx)
    }

    /// An empty inserted row; its index. None unless editable with the save Idle.
    pub fn add_row(&mut self, cx: &mut Context<Self>) -> Option<usize> {
        if !self.can_edit_rows() {
            return None;
        }
        let ix = self.track(|edits| edits.add_row(Vec::new()));
        cx.notify();
        Some(ix)
    }

    /// An inserted copy of `at`: the shown value of every editable column, with primary-key
    /// columns and values of an unsupported kind left DEFAULT; its index. A deleted loaded
    /// row may be copied.
    pub fn duplicate_row(&mut self, at: GridRow, cx: &mut Context<Self>) -> Option<usize> {
        if !self.can_edit_rows() {
            return None;
        }
        let store = &self.results[0].store;
        let target = self.browse.as_ref()?.target();
        match at {
            GridRow::Loaded(row) if row >= store.rows() => return None,
            GridRow::Inserted(ix) if ix >= self.edits.inserted() => return None,
            GridRow::Inserted(_) | GridRow::Loaded(_) => {}
        }
        let mut cells = Vec::new();
        for (col, info) in store.columns().iter().enumerate() {
            let Some(column) = target.column(info.name()) else {
                continue;
            };
            if !column.editable() || column.meta().primary_key().is_some() {
                continue;
            }
            let shown = match at {
                GridRow::Loaded(row) => self
                    .edits
                    .cell(row, col)
                    .cloned()
                    .or_else(|| staged::edit_value(store.cell(row, col)?)),
                GridRow::Inserted(ix) => self.edits.new_cell(ix, col).cloned(),
            };
            let value = shown.unwrap_or(EditValue::Default);
            cells.push((col, info.name().to_owned(), value));
        }
        let ix = self.track(|edits| edits.add_row(cells));
        cx.notify();
        Some(ix)
    }

    /// Marks a loaded row deleted, dropping its cell edits, or removes an inserted row;
    /// false when the row cannot be edited.
    pub fn delete_at(&mut self, at: GridRow, cx: &mut Context<Self>) -> bool {
        self.delete_rows(&[at], cx)
    }

    /// `delete_at` for every row of `rows` as one undo step; rows it refuses are skipped.
    /// True when any row was staged or removed.
    pub fn delete_rows(&mut self, rows: &[GridRow], cx: &mut Context<Self>) -> bool {
        if !self.can_edit_rows() {
            return false;
        }
        let mut loaded = Vec::new();
        let mut inserted = Vec::new();
        for &at in rows {
            match at {
                GridRow::Inserted(ix) => inserted.push(ix),
                GridRow::Loaded(row) => {
                    if row >= self.results[0].store.rows() || self.edits.is_deleted(row) {
                        continue;
                    }
                    let Some(key) = self.row_key(row) else {
                        continue;
                    };
                    loaded.push((row, key, self.loaded_target_values(row)));
                }
            }
        }
        // Removing an inserted row shifts the later ones down, so the highest goes first.
        inserted.sort_unstable();
        inserted.dedup();
        let deleted = self.track(|edits| {
            let mut any = !loaded.is_empty();
            for (row, key, expected) in loaded {
                edits.delete(row, key, expected);
            }
            for ix in inserted.into_iter().rev() {
                any |= edits.remove_new(ix);
            }
            any
        });
        cx.notify();
        deleted
    }

    /// The loaded value of every result column the edit target knows, in result order and
    /// in its stored class, so a staged delete can be refused when the row changed since it
    /// loaded. Every browse cell is Text, Null or Bytes today, so none is left out.
    fn loaded_target_values(&self, row: u64) -> Vec<(String, SortValue)> {
        let (Some(browse), Some(result)) = (self.browse.as_ref(), self.results.first()) else {
            return Vec::new();
        };
        let target = browse.target();
        result
            .store
            .columns()
            .iter()
            .enumerate()
            .filter(|(_, info)| target.column(info.name()).is_some())
            .filter_map(|(col, info)| {
                let cell = result.store.cell(row, col)?;
                let value = staged::key_part(cell, self.stored_number(row, col))?;
                Some((info.name().to_owned(), value))
            })
            .collect()
    }

    /// Drops one row's change (an inserted row is removed); false when it has none or a
    /// save is in flight.
    pub fn revert_row(&mut self, at: GridRow, cx: &mut Context<Self>) -> bool {
        if self.save != SaveState::Idle {
            return false;
        }
        let reverted = self.track(|edits| match at {
            GridRow::Inserted(ix) => edits.remove_new(ix),
            GridRow::Loaded(row) => edits.revert_row(row),
        });
        self.forget_reverted();
        cx.notify();
        reverted
    }

    /// The loaded value behind a browse cell, from the result store; None for inserted rows
    /// and out of range.
    pub fn original_at(&self, at: GridRow, col: usize) -> Option<CellRef<'_>> {
        match at {
            GridRow::Loaded(row) if self.browse_result() => self.results[0].store.cell(row, col),
            GridRow::Inserted(_) | GridRow::Loaded(_) => None,
        }
    }

    /// `StagedEdits::revert_cell` as one undo step; false for inserted rows, unstaged cells
    /// or while saving.
    pub fn revert_cell(&mut self, at: GridRow, col: usize, cx: &mut Context<Self>) -> bool {
        let GridRow::Loaded(row) = at else {
            return false;
        };
        if self.save != SaveState::Idle {
            return false;
        }
        let reverted = self.track(|edits| edits.revert_cell(row, col));
        if reverted {
            self.forget_reverted();
            cx.notify();
        }
        reverted
    }

    /// Whether `at` has a staged change (an inserted row always has).
    pub fn has_change(&self, at: GridRow) -> bool {
        match at {
            GridRow::Inserted(ix) => ix < self.edits.inserted(),
            GridRow::Loaded(row) => self.edits.row(row).is_some(),
        }
    }

    /// `render_sql` of one change built from row `at`: Insert from every result column that
    /// is a target column, with its shown value; Update sets the same, keyed by the loaded
    /// row's identity; Delete keyed by it. None outside a browse result, for Update or Delete
    /// on an inserted row or without an identity, for a value of an unsupported kind, or when
    /// `EditBatch::new` refuses the change. A loaded row renders with its loaded classes.
    pub fn copy_query(&self, at: GridRow, kind: CopyKind) -> Option<String> {
        if !self.browse_result() {
            return None;
        }
        let target = self.browse.as_ref()?.target();
        let store = &self.results[0].store;
        match at {
            GridRow::Loaded(row) if row >= store.rows() => return None,
            GridRow::Inserted(ix) if ix >= self.edits.inserted() => return None,
            GridRow::Inserted(_) | GridRow::Loaded(_) => {}
        }
        // Shown values are the staged cell over the loaded one; an inserted row's unset
        // cells stay out, since an INSERT leaves them to their default anyway.
        let mut values = Vec::new();
        for (col, info) in store.columns().iter().enumerate() {
            if target.column(info.name()).is_none() {
                continue;
            }
            let shown = match at {
                GridRow::Loaded(row) => match self.edits.cell(row, col) {
                    Some(staged) => staged.clone(),
                    None => staged::edit_value(store.cell(row, col)?)?,
                },
                GridRow::Inserted(ix) => match self.edits.new_cell(ix, col) {
                    Some(value) => value.clone(),
                    None => continue,
                },
            };
            values.push((info.name().to_owned(), shown));
        }
        let key = || match at {
            GridRow::Loaded(row) => self.row_key(row),
            GridRow::Inserted(_) => None,
        };
        let change = match kind {
            CopyKind::Insert => Change::Insert { values },
            CopyKind::Update => Change::Update {
                key: key()?,
                set: values,
                expected: vec![],
            },
            CopyKind::Delete => Change::Delete {
                key: key()?,
                expected: vec![],
            },
        };
        let batch = EditBatch::new(target.clone(), vec![change]).ok()?;
        let loaded = match at {
            GridRow::Loaded(row) => self.loaded_target_values(row),
            GridRow::Inserted(_) => Vec::new(),
        };
        Some(render_sql_loaded(&batch, &loaded))
    }

    /// `cell_text_at(GridRow::Loaded(row), col)`.
    pub fn cell_edit_text(&self, row: u64, col: usize) -> Option<String> {
        self.cell_text_at(GridRow::Loaded(row), col)
    }

    /// `stage_text(GridRow::Loaded(row), ..)`.
    pub fn stage_cell(&mut self, row: u64, col: usize, text: &str, cx: &mut Context<Self>) -> bool {
        self.stage_text(GridRow::Loaded(row), col, text, cx)
    }

    /// `delete_at(GridRow::Loaded(row))`.
    pub fn delete_row(&mut self, row: u64, cx: &mut Context<Self>) -> bool {
        self.delete_at(GridRow::Loaded(row), cx)
    }

    /// Drops every staged edit, mark and the banner; does nothing while a save is in flight.
    pub fn revert_edits(&mut self, cx: &mut Context<Self>) {
        if self.save != SaveState::Idle {
            return;
        }
        self.track(StagedEdits::clear);
        self.banner = None;
        self.clear_conflicts();
        cx.notify();
    }

    /// Restores the staged set before the last change, dropping the banner once nothing is
    /// staged; false with no step, a save in flight or a filter over the loaded rows.
    pub fn undo(&mut self, cx: &mut Context<Self>) -> bool {
        let undone = self.can_undo() && self.edit_history.undo(&mut self.edits);
        self.stepped(undone, cx)
    }

    /// Restores the staged set the last undo replaced, dropping the banner once nothing is
    /// staged; false with no step, a save in flight or a filter over the loaded rows.
    pub fn redo(&mut self, cx: &mut Context<Self>) -> bool {
        let redone = self.can_redo() && self.edit_history.redo(&mut self.edits);
        self.stepped(redone, cx)
    }

    // A rejection banner describes edits that are staged; with none left it no longer applies.
    fn stepped(&mut self, moved: bool, cx: &mut Context<Self>) -> bool {
        if moved {
            self.forget_reverted();
            if self.edits.is_empty() {
                self.banner = None;
                self.clear_conflicts();
            }
            cx.notify();
        }
        moved
    }

    /// True when `undo` would restore a step.
    pub fn can_undo(&self) -> bool {
        self.steps_edits() && self.edit_history.can_undo()
    }

    /// True when `redo` would restore a step.
    pub fn can_redo(&self) -> bool {
        self.steps_edits() && self.edit_history.can_redo()
    }

    // Steps bring edits back by row position, so not under a filter over the loaded rows.
    fn steps_edits(&self) -> bool {
        self.save == SaveState::Idle && !self.first_holds_filter()
    }

    /// Applies `change` to the staged set, recording the state before it as an undo step
    /// only when the set actually changed.
    fn track<R>(&mut self, change: impl FnOnce(&mut StagedEdits) -> R) -> R {
        let before = self.edits.clone();
        let result = change(&mut self.edits);
        if self.edits != before {
            self.edit_history.record(before);
        }
        result
    }

    /// Something staged and `save_ready`.
    pub fn can_save(&self) -> bool {
        !self.edits.is_empty() && self.save_ready()
    }

    /// Editable, no save in flight, no question pending, and nothing executing: a running tab
    /// qualifies only while its stream is parked (paused or at its cap). Never on rows that have
    /// outlived what they were read from, whose keys may have moved, nor under the fence. Staged
    /// edits aside.
    pub fn save_ready(&self) -> bool {
        // The field, not `running()`: a parked stream still holds its read lock, so `save`
        // stops it first.
        self.editable()
            && self.save_off().is_none()
            && self.save == SaveState::Idle
            && self.confirm.is_none()
            && (!self.running || self.paused.is_some() || self.parked_at_cap().is_some())
    }

    /// Applies the staged edits in one transaction on a fresh session, then holds it open
    /// behind `apply_prompt`; a rejected batch sets the banner and row marks. A parked stream
    /// is stopped and a running count cancelled first (`Stopping`). False when `can_save` is not.
    pub fn save(&mut self, cx: &mut Context<Self>) -> bool {
        if self.edits.is_empty() || self.save != SaveState::Idle {
            return false;
        }
        if self.refuse_save(cx) || !self.can_save() {
            return false;
        }
        self.banner = None;
        self.clear_conflicts();
        self.edits.clear_marks();
        self.edit_history.clear_marks();
        // A parked stream's or a running count's read lock would fail the COMMIT; `flush_save`
        // applies once the stream's RunDone and the count's CountDone have landed.
        let counting = self.counting().is_some();
        if counting {
            self.cancel_count();
        }
        if self.running {
            self.stop_run();
        }
        if self.running || counting {
            self.save = SaveState::Stopping;
        } else {
            self.start_apply(cx);
        }
        cx.notify();
        true
    }

    /// Why the staged edits may not be saved over the rows shown, or `None`: the connection is
    /// fenced, the table's columns changed, the rows outlived what they were read from, or a
    /// transaction is open.
    pub fn save_refusal(&self) -> Option<&'static str> {
        self.save_off().or(self.txn_refusal())
    }

    /// The part of `save_refusal` that turns Save off. An open transaction does not: trying tells of
    /// it in the banner.
    pub fn save_off(&self) -> Option<&'static str> {
        self.fence
            .map(fence_text)
            .or(self.stale.then_some(COLUMNS_BLOCKED))
            .or(self.behind.map(Behind::why))
    }

    // Says why Save is refused, if it is, since an earlier notice may be gone by the time the user
    // tries. The fence has its own band, whose words must not outlast it here.
    fn refuse_save(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(why) = self.save_refusal() else {
            return false;
        };
        if self.fence.is_some() {
            return true;
        }
        if self.stale || self.behind.is_some() {
            self.notice = Some(why.into());
        } else {
            self.banner = Some(why.into());
        }
        cx.notify();
        true
    }

    /// Starts the apply once a stopped stream and a cancelled count have ended; the pump calls it.
    pub fn flush_save(&mut self, cx: &mut Context<Self>) {
        if self.save == SaveState::Stopping && !self.running && self.counting().is_none() {
            self.start_apply(cx);
            cx.notify();
        }
    }

    /// Abandons a save in `Stopping`, `Applying` or `Prompt`: dropping the task aborts an
    /// apply in flight (its session rolls back), and a held transaction is rolled back on
    /// tokio. A save in `Finishing` ends on its own. True when a save was abandoned.
    fn abort_save(&mut self, cx: &mut Context<Self>) -> bool {
        if !matches!(
            self.save,
            SaveState::Stopping | SaveState::Applying | SaveState::Prompt
        ) {
            return false;
        }
        self.restage();
        self.save_task = None;
        if let Some(applied) = self.applied.take() {
            tokio_bridge::spawn(cx, applied.rollback()).detach();
        }
        self.prompt = None;
        self.save = SaveState::Idle;
        true
    }

    /// Where the save stands.
    pub fn save_state(&self) -> SaveState {
        self.save
    }

    /// The question of an applied batch waiting for Commit or Roll back.
    pub fn apply_prompt(&self) -> Option<&ApplyPrompt> {
        self.prompt.as_ref()
    }

    /// Commits the open transaction; on success clears the edits and runs the browse again, unless
    /// the user started a run meanwhile.
    pub fn commit(&mut self, cx: &mut Context<Self>) {
        // The prompt stays, so Roll back still ends the transaction.
        if self.fence.is_some() {
            return;
        }
        self.finish(true, cx);
    }

    /// Rolls the open transaction back, keeping the edits staged.
    pub fn rollback(&mut self, cx: &mut Context<Self>) {
        self.finish(false, cx);
    }

    /// Why the last save committed nothing, or why its COMMIT failed.
    pub fn edit_banner(&self) -> Option<&str> {
        self.banner.as_deref()
    }

    /// Loaded rows whose change came back `ChangeOutcome::Conflict` in the last rejected save.
    pub fn conflicts(&self) -> &[GridRow] {
        &self.conflicts
    }

    /// Unstages the conflicting rows (one undo step), clears banner and marks, then `save`s
    /// the rest through the normal prompt. False, changing nothing, when `can_drop_conflicts` is
    /// not or nothing else is staged.
    pub fn drop_conflicts(&mut self, cx: &mut Context<Self>) -> bool {
        // Asked before anything is unstaged, or a refused save would cost the edits for nothing.
        if !self.can_drop_conflicts() {
            return false;
        }
        // Conflicts always hold staged rows, so equal counts mean nothing else would be saved.
        if self.edits.len() <= self.conflicts.len() {
            self.notice = Some("Nothing left to save".into());
            cx.notify();
            return false;
        }
        // The save may have to wait for a stream or a count to end, and be refused by then.
        self.unstaged = Some(Unstaged {
            edits: self.edits.clone(),
            rest: StagedEdits::default(),
            history: self.edit_history.clone(),
            banner: self.banner.take(),
            conflicts: self.conflicts.clone(),
            fresh: self.fresh.take(),
        });
        let conflicts = std::mem::take(&mut self.conflicts);
        self.track(|edits| {
            for at in &conflicts {
                if let GridRow::Loaded(row) = at {
                    edits.revert_row(*row);
                }
            }
        });
        self.save(cx);
        // Taken once the save has cleared the marks of the last one.
        if let Some(was) = &mut self.unstaged {
            was.rest = self.edits.clone();
        }
        cx.notify();
        true
    }

    // Puts back what `drop_conflicts` unstaged for a save that ended before anything was applied.
    // Edits dropped since, with their rows or by the user, stay dropped.
    fn restage(&mut self) {
        if let Some(was) = self.unstaged.take().filter(|was| was.rest == self.edits) {
            self.edits = was.edits;
            self.edit_history = was.history;
            self.banner = was.banner;
            self.conflicts = was.conflicts;
            self.fresh = was.fresh;
        }
    }

    /// Whether `drop_conflicts` may unstage anything: conflicts exist and the rest can be saved.
    pub fn can_drop_conflicts(&self) -> bool {
        !self.conflicts.is_empty() && self.save_refusal().is_none() && self.save_ready()
    }

    // Whether what now holds a loaded row's key may be another row: the rows outlived what they were
    // read from, or show what only their open transaction sees.
    fn keys_moved(&self) -> bool {
        self.behind.is_some() || (self.rows_in_block && self.txn.open())
    }

    /// Conflicts exist, the target has a stable key, nothing saves or reloads. Never while another
    /// row may hold the key, as the edit would turn to it.
    pub fn can_reload_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
            && !self.keys_moved()
            && self.reload_task.is_none()
            && self.save == SaveState::Idle
            && self
                .browse
                .as_ref()
                .is_some_and(|b| b.target().stable_key())
    }

    /// Reads the conflicting rows by key on a fresh session; staged edits stay. False unless
    /// allowed.
    pub fn reload_conflicts(&mut self, cx: &mut Context<Self>) -> bool {
        // The reload opens its own session from the tab's spec, which the fence no longer trusts.
        if self.fence.is_some() || !self.can_reload_conflicts() {
            return false;
        }
        let Some(target) = self.browse.as_ref().map(|b| b.target().clone()) else {
            return false;
        };
        // Each conflict by the key it was staged under, so the read finds what holds it now.
        let keys: Vec<(u64, RowKey)> =
            self.conflicts
                .iter()
                .filter_map(|at| match at {
                    GridRow::Loaded(row) => match self.edits.row(*row)? {
                        staged::RowEdit::Update { key, .. }
                        | staged::RowEdit::Delete { key, .. } => Some((*row, key.clone())),
                    },
                    GridRow::Inserted(_) => None,
                })
                .collect();
        if keys.is_empty() {
            return false;
        }
        let filter = keys
            .iter()
            .map(|(_, key)| {
                dbento_core::key_filter(target.engine(), &key.parts()).map(|f| format!("({f})"))
            })
            .collect::<Option<Vec<_>>>()
            .map(|terms| terms.join("\nOR "))
            .ok_or_else(|| KEY_UNWRITABLE.to_owned());
        let sql = filter.and_then(|f| {
            browse_sql(&target, &Browse::new(Some(f), None)).map_err(|e| e.to_string())
        });
        let sql = match sql {
            Ok(sql) => sql,
            Err(why) => {
                self.notice = Some(format!("{RELOAD_FAILED}: {why}"));
                cx.notify();
                return false;
            }
        };
        let spec = self.spec.clone();
        let max_rows = keys.len() as u64;
        let loaded: Option<Vec<ColumnInfo>> =
            self.results.first().map(|r| r.store.columns().into());
        let row_keys: Vec<RowKey> = keys.iter().map(|(_, key)| key.clone()).collect();
        // Fresh read-only sessions, never the tab's: the tab may hold a parked stream or a BEGIN.
        // The browse read only checks the table's shape, before `reread` reads by column name;
        // a changed shape lands as None.
        let work = tokio_bridge::spawn(cx, async move {
            let found = runner::resolve(&spec).await?;
            let options = runner::shared_options(
                &spec,
                catalog_options(found.conn.statement_timeout()),
                found.ca,
                found.key_passphrase,
                found.proxy_secret,
                found.ssh_secrets,
            );
            // The first connect may meet an unknown host key; the second, in `reread`, then
            // finds it trusted.
            let attempt = || {
                dbento_core::connect(
                    &spec.workspace,
                    &found.conn,
                    found.secret.clone(),
                    options.clone(),
                )
            };
            let unknown = |e: &ConnectError| unknown_key(&spec.connection, e);
            let hint = found.hint.clone();
            let failed =
                |e: &ConnectError| failure_text(&spec.connection, e, hint.as_deref(), &spec.ssh);
            let mut session = with_trust(&spec.ssh.gate, unknown, attempt)
                .await
                .map_err(|g| match g {
                    Gated::Failed(e) => failed(&e),
                    Gated::NotTrusted { host, port, answer } => {
                        not_trusted_text(&spec.connection, &host, port, answer)
                    }
                })?;
            let read = read_rows(&mut session, &sql, max_rows).await;
            // A read-only session leaves no write for close to report.
            let _ = session.close().await;
            let shape = read?;
            if !loaded.is_some_and(|l| same_columns(&l, shape.columns())) {
                return Ok(None);
            }
            dbento_core::reread(
                &spec.workspace,
                &found.conn,
                found.secret,
                options,
                &target,
                &row_keys,
            )
            .await
            .map(Some)
            .map_err(|e| {
                if let RereadError::Connect(c) = &e {
                    return failed(c);
                }
                e.to_string()
            })
        });
        self.reload_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |m, cx| {
                m.reload_task = None;
                if m.keys_moved() {
                    return cx.notify();
                }
                match result {
                    Ok(Ok(None)) => {
                        m.fresh = None;
                        m.columns_changed();
                    }
                    Ok(Ok(Some(rows))) => {
                        m.reloaded(rows, &keys);
                        if m.notice
                            .as_deref()
                            .is_some_and(|n| n.starts_with(RELOAD_FAILED))
                        {
                            m.notice = None;
                        }
                    }
                    Ok(Err(e)) => m.notice = Some(format!("{RELOAD_FAILED}: {e}")),
                    Err(_) => m.notice = Some(format!("{RELOAD_FAILED}: the read stopped")),
                }
                cx.notify();
            });
        }));
        cx.notify();
        true
    }

    /// Whether the conflicting rows' reload is in flight.
    pub fn reloading(&self) -> bool {
        self.reload_task.is_some()
    }

    /// What the last reload found for a conflicting row's cell; None for other rows or
    /// before a reload.
    pub fn fresh_at(&self, at: GridRow, col: usize) -> Option<staged::Fresh<'_>> {
        let GridRow::Loaded(row) = at else {
            return None;
        };
        let found = self.fresh.as_ref()?.rows.get(&row)?;
        let Some(values) = found else {
            return Some(staged::Fresh::Gone);
        };
        // The reread names its columns; a loaded column it lacks, such as a rowid, has no value.
        let name = self.results.first()?.store.columns().get(col)?.name();
        let (_, value) = values.iter().find(|(n, _)| n == name)?;
        staged::sort_cell(value).map(staged::Fresh::Value)
    }

    /// Whether the last reload found no row with `at`'s staged key.
    pub fn row_gone(&self, at: GridRow) -> bool {
        // A gone row reads Gone in every column, so column 0 stands for the row.
        self.fresh_at(at, 0) == Some(staged::Fresh::Gone)
    }

    // Each reread row becomes its loaded row's baseline, so the next save guards against what
    // the database holds now; a baseline is not an undo step.
    fn reloaded(&mut self, found: Vec<Option<Vec<(String, SortValue)>>>, keys: &[(u64, RowKey)]) {
        let rows = keys
            .iter()
            .zip(found)
            .map(|((row, _), values)| {
                if let Some(values) = &values {
                    self.edits.rebaseline(*row, values.clone());
                }
                (*row, values)
            })
            .collect();
        self.fresh = Some(FreshRows { rows });
    }

    /// Forgets conflicting rows no longer staged; once none is left, its reload and fresh
    /// values go, and the banner too when no other rejected row is still marked.
    fn forget_reverted(&mut self) {
        if self.conflicts.is_empty() {
            return;
        }
        let edits = &self.edits;
        self.conflicts.retain(|at| match at {
            GridRow::Loaded(row) => edits.row(*row).is_some(),
            GridRow::Inserted(_) => false,
        });
        if self.conflicts.is_empty() {
            self.clear_conflicts();
            if !self.edits.has_marks() {
                self.banner = None;
            }
        }
    }

    /// Drops the conflict list, any reload in flight and what a reload found.
    fn clear_conflicts(&mut self) {
        self.conflicts.clear();
        self.reload_task = None;
        self.fresh = None;
    }

    /// Committed updated rows missing from the untruncated post-commit re-run; the next run
    /// clears them.
    pub fn kept_rows(&self) -> &[KeptRow] {
        &self.kept
    }

    /// Each updated loaded row of the batch in flight, when its target's keys survive an UPDATE.
    fn kept_candidates(&self, applied: &Applied) -> Vec<KeptRow> {
        if !self
            .browse
            .as_ref()
            .is_some_and(|b| b.target().stable_key())
        {
            return Vec::new();
        }
        self.save_rows
            .iter()
            .enumerate()
            .filter_map(|(change, at)| match at {
                GridRow::Loaded(row) => match self.edits.row(*row)? {
                    staged::RowEdit::Update { key, cells, .. } => {
                        let changed: Vec<_> = cells.values().cloned().collect();
                        // The re-run loads the row under the key the database wrote, which
                        // differs from the staged text for "010", NULL or DEFAULT.
                        let committed = applied
                            .written_key(change)
                            .cloned()
                            .unwrap_or_else(|| key.clone());
                        Some(KeptRow {
                            key: committed,
                            label: staged::kept_label(key, &changed),
                        })
                    }
                    staged::RowEdit::Delete { .. } => None,
                },
                GridRow::Inserted(_) => None,
            })
            .collect()
    }

    /// Ends the run's candidate check: a complete first result keeps those no loaded row has.
    fn check_kept(&mut self, complete: bool) {
        let candidates = std::mem::take(&mut self.kept_check);
        // Released rows would make every candidate look missing.
        let gone = (self.results.first()).is_some_and(|r| r.store.released());
        if !complete || candidates.is_empty() || gone {
            return;
        }
        // One pass over the loaded rows, striking each candidate key found, until none is left.
        let mut missing: HashSet<RowKey> = candidates.iter().map(|c| c.key.clone()).collect();
        let rows = self.results.first().map_or(0, |r| r.store.rows());
        for row in 0..rows {
            if missing.is_empty() {
                break;
            }
            if let Some(key) = self.row_key(row) {
                missing.remove(&key);
            }
        }
        self.kept = candidates
            .into_iter()
            .filter(|c| missing.contains(&c.key))
            .collect();
    }

    fn start_apply(&mut self, cx: &mut Context<Self>) {
        // What came up while the save stopped its stream ends it here, its edits still staged. They
        // go back first, since the refusal's own words may take the banner's place.
        if self.save_refusal().is_some() {
            self.restage();
            self.refuse_save(cx);
            self.save = SaveState::Idle;
            return;
        }
        let Some(state) = &self.browse else {
            self.restage();
            self.save = SaveState::Idle;
            return;
        };
        let (changes, rows) = self.edits.changes();
        let batch = match EditBatch::new(state.target().clone(), changes) {
            Ok(batch) => batch,
            Err(e) => {
                self.restage();
                self.banner = Some(format!("Nothing was committed: {e}"));
                self.save = SaveState::Idle;
                return;
            }
        };
        // Settled now: a reconnect before the save lands may change what the file says.
        let production = self.is_production();
        let mut title = staged::prompt_title(state.target().relation());
        if production {
            title.push_str(&staged::on_production(&self.spec.connection));
        }
        let sql = staged::preview(&render_sql(&batch));
        self.save_rows = rows;
        self.save = SaveState::Applying;
        let spec = self.spec.clone();
        // A fresh session, never the tab's: it must not join a user's BEGIN or a parked stream.
        let work = tokio_bridge::spawn(cx, async move {
            let found = runner::resolve(&spec).await.map_err(Err)?;
            let options = runner::shared_options(
                &spec,
                dbento_core::SessionOptions::default(),
                found.ca,
                found.key_passphrase,
                found.proxy_secret,
                found.ssh_secrets,
            );
            // A connect failure means nothing was sent, so meeting an unknown host key may ask
            // and retry once; it becomes a message so an SSH one carries its fix.
            let attempt = || {
                dbento_core::apply_with(
                    &spec.workspace,
                    &found.conn,
                    found.secret.clone(),
                    options.clone(),
                    batch.clone(),
                )
            };
            let unknown = |e: &ApplyError| {
                let ApplyError::Connect(c) = e else {
                    return None;
                };
                unknown_key(&spec.connection, c)
            };
            with_trust(&spec.ssh.gate, unknown, attempt)
                .await
                .map_err(|g| match g {
                    Gated::Failed(e) => {
                        if let ApplyError::Connect(c) = &e {
                            return Err(connect_message(&spec.connection, c, &spec.ssh));
                        }
                        Ok(e)
                    }
                    Gated::NotTrusted { host, port, answer } => {
                        Err(not_trusted_text(&spec.connection, &host, port, answer))
                    }
                })
        });
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |m, cx| m.applied(result, title, production, sql, cx));
        }));
    }

    fn applied(
        &mut self,
        result: ApplyResult,
        title: String,
        production: bool,
        sql: String,
        cx: &mut Context<Self>,
    ) {
        self.save = SaveState::Idle;
        // A batch that was applied or rejected is a new answer; any other end left nothing behind,
        // and its words go over the banner put back.
        if matches!(result, Ok(Ok(_) | Err(Ok(ApplyError::Rejected { .. })))) {
            self.unstaged = None;
        } else {
            self.restage();
        }
        match result {
            // Nobody is left to answer a closed tab's prompt, so its transaction ends here.
            Ok(Ok(applied)) if self.closed => {
                tokio_bridge::spawn(cx, applied.rollback()).detach();
            }
            Ok(Ok(applied)) => {
                self.prompts += 1;
                let detail = staged::prompt_detail(applied.affected());
                self.prompt = Some(ApplyPrompt {
                    id: self.prompts,
                    title,
                    detail,
                    sql,
                    production,
                });
                self.applied = Some(applied);
                self.save = SaveState::Prompt;
            }
            Ok(Err(Ok(ApplyError::Rejected { outcomes }))) => {
                self.edits.set_outcomes(&self.save_rows, &outcomes);
                self.banner = Some(staged::rejection_text(&outcomes));
                self.conflicts = self
                    .save_rows
                    .iter()
                    .zip(&outcomes)
                    .filter(|(at, o)| {
                        matches!(at, GridRow::Loaded(_)) && matches!(o, ChangeOutcome::Conflict)
                    })
                    .map(|(at, _)| *at)
                    .collect();
            }
            Ok(Err(Ok(e))) => self.banner = Some(format!("Nothing was committed: {e}")),
            Ok(Err(Err(message))) => {
                self.banner = Some(format!("Nothing was committed: {message}"))
            }
            Err(_) => self.banner = Some("Nothing was committed: the save stopped".into()),
        }
        cx.notify();
    }

    fn finish(&mut self, commit: bool, cx: &mut Context<Self>) {
        let Some(applied) = self.applied.take() else {
            return;
        };
        self.prompt = None;
        self.save = SaveState::Finishing;
        // A run the user starts meanwhile wins: the commit's own re-run is skipped then.
        self.finish_run = self.run_id;
        // Taken now, while the saved rows and the browsed table still describe this save.
        let changes = self.save_rows.len();
        let relation = self.browse.as_ref().map(|b| b.target().relation().clone());
        let kept = self.kept_candidates(&applied);
        let file = runner::sqlite_file(&self.spec).filter(|_| commit);
        let work = tokio_bridge::spawn(cx, async move {
            if commit {
                // Reads parked on the file hold its shared lock, which would fail the COMMIT.
                if let Some(file) = file {
                    parks::release(&file, RELEASE_WAIT).await;
                }
                applied.commit().await
            } else {
                applied.rollback().await
            }
        });
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |m, cx| {
                m.save = SaveState::Idle;
                match result {
                    Ok(Ok(())) if commit => {
                        m.edits.clear();
                        m.edit_history.clear();
                        m.banner = None;
                        if let Some(relation) = relation {
                            cx.emit(BrowseEvent::Committed { changes, relation });
                        }
                        // Also for a run started meanwhile, which may have read the rows before
                        // the commit: nothing tells.
                        let before = m.behind.replace(Behind::Commit);
                        // A table that waited for these edits shows now, in place of a re-run. One
                        // that something else holds back is asked about anew, without the edits.
                        if m.target_landed.is_some() {
                            m.drop_questions(|a| matches!(a, Discard::Open(_)));
                            m.flush_browse(cx);
                        } else if m.leaves_browse() {
                            // The first run of a table on its way must not take what this commit
                            // would carry over.
                        } else if m.run_id != m.finish_run {
                            if m.ran_browse() {
                                m.notice = Some(ROWS_BEFORE_COMMIT.into());
                            }
                        } else if let Some(state) = m.browse.clone() {
                            // The re-run of a connection changed meanwhile reads another place,
                            // which the saved rows and their count say nothing of.
                            let moved = before == Some(Behind::Connection);
                            m.kept_next = if moved { Vec::new() } else { kept };
                            m.keep_next = !moved;
                            let counted = m.results.first().filter(|_| !moved);
                            m.count_next = counted.and_then(|r| match r.count {
                                CountState::Done {
                                    rows,
                                    extra_results,
                                    at,
                                    ..
                                } => Some(CountState::Done {
                                    rows,
                                    extra_results,
                                    at,
                                    stale: true,
                                }),
                                CountState::Idle
                                | CountState::Counting { .. }
                                | CountState::Failed(_)
                                | CountState::Cancelled { .. } => None,
                            });
                            m.set_browse(state, cx);
                        }
                    }
                    Ok(Err(e)) if commit => m.commit_failed(&e),
                    Err(_) if commit => {
                        m.commit_failed(&ApplyError::CommitUnknown(ExecuteError::SessionClosed))
                    }
                    // A failed ROLLBACK closed its session, and the server rolls back on close.
                    _ => {}
                }
                cx.notify();
            });
        }));
    }

    // Only `CommitFailed` proves that nothing was committed, so any other error, later ones
    // included, turns saving off rather than risk the same edits twice.
    fn commit_failed(&mut self, e: &ApplyError) {
        self.banner = Some(staged::commit_error_text(e));
        if !matches!(e, ApplyError::CommitFailed(_)) {
            self.behind = Some(Behind::Unknown);
        }
    }

    /// Whether a loaded cell is sent back as a number: only SQLite keeps a value's stored
    /// class, so on every other engine keys and guards stay all-text.
    fn stored_number(&self, row: u64, col: usize) -> bool {
        let (Some(browse), Some(result)) = (self.browse.as_ref(), self.results.first()) else {
            return false;
        };
        browse.target().engine() == Engine::Sqlite && result.store.is_number(row, col)
    }

    /// The row's identity read from its loaded cells, each in its stored class; None outside
    /// an editable result.
    fn row_key(&self, row: u64) -> Option<RowKey> {
        let store = &self.results.first()?.store;
        let target = self.browse.as_ref()?.target();
        let cells = store
            .columns()
            .iter()
            .enumerate()
            .map(|(c, info)| Some((info.name(), store.cell(row, c)?, self.stored_number(row, c))))
            .collect::<Option<Vec<_>>>()?;
        staged::row_key(target.identity(), &cells)
    }

    /// Row operations need an editable result and no save in flight.
    fn can_edit_rows(&self) -> bool {
        self.save == SaveState::Idle && self.editable()
    }

    /// The `settable` checks, keeping what staging needs: the column name, and for a
    /// loaded row its key and loaded value. Unlike the in-cell editor, any value kind counts.
    fn settable_cell(&self, at: GridRow, col: usize) -> Option<SettableCell> {
        let (column, key) = self.settable_guard(at, col)?;
        let (loaded, shown) = match (at, key) {
            (GridRow::Loaded(row), Some(key)) => {
                let cell = self.results[0].store.cell(row, col)?;
                let loaded = staged::edit_value(cell)?;
                let shown = self.edits.cell(row, col).unwrap_or(&loaded).clone();
                let original = staged::key_part(cell, self.stored_number(row, col))?;
                (Some((key, original)), shown)
            }
            (GridRow::Inserted(ix), _) => {
                let shown = self.edits.new_cell(ix, col).cloned();
                (None, shown.unwrap_or(EditValue::Default))
            }
            (GridRow::Loaded(_), None) => return None,
        };
        Some(SettableCell {
            column: column.to_owned(),
            loaded,
            shown,
        })
    }

    /// Every `settable` guard, copying no cell value: the column name, and for a loaded
    /// row its key. Shared with `can_set` so the two cannot drift.
    fn settable_guard(&self, at: GridRow, col: usize) -> Option<(&str, Option<RowKey>)> {
        if !self.can_edit_rows() {
            return None;
        }
        let store = &self.results[0].store;
        let column = store.columns().get(col)?.name();
        let target = self.browse.as_ref()?.target();
        if !target.column(column).is_some_and(|c| c.editable()) {
            return None;
        }
        match at {
            GridRow::Loaded(row) => {
                if row >= store.rows() || self.edits.is_deleted(row) {
                    return None;
                }
                let cell = store.cell(row, col)?;
                if !matches!(cell, CellRef::Null | CellRef::Text(_) | CellRef::Bytes(_)) {
                    return None;
                }
                Some((column, Some(self.row_key(row)?)))
            }
            GridRow::Inserted(ix) => (ix < self.edits.inserted()).then_some((column, None)),
        }
    }

    /// Stages `value` on a cell `settable_cell` returned for `at`.
    fn stage_settable(
        &mut self,
        at: GridRow,
        col: usize,
        cell: SettableCell,
        value: EditValue,
        cx: &mut Context<Self>,
    ) -> bool {
        let staged = self.track(|edits| match (at, cell.loaded) {
            (GridRow::Loaded(row), Some((key, original))) => {
                edits.stage(row, key, col, &cell.column, &original, value)
            }
            (GridRow::Inserted(ix), _) => edits.stage_new(ix, col, &cell.column, value),
            _ => false,
        });
        cx.notify();
        staged
    }

    /// Browses a landed target with the pending filters, asking `Discard::Open` first while
    /// anything holds the rows shown. On failure a tab with filters holds them unrun with the
    /// reason, and one without emits `BrowseEvent::Unavailable`. The pump calls it after events.
    pub fn flush_browse(&mut self, cx: &mut Context<Self>) {
        self.land_browse(cx);
        self.apply_held(cx);
    }

    // `flush_browse` without the column filter that waited for the table.
    fn land_browse(&mut self, cx: &mut Context<Self>) {
        let Some((rel, landed)) = self.target_landed.take() else {
            return;
        };
        let mut browse = std::mem::take(&mut self.target_browse);
        let mut bad_sort = false;
        let state = match &landed {
            Err(e) => Err(Refusal::from(e.why().to_owned())),
            // The columns are asked first: `browse_sql` would name an unknown sort before them.
            Ok((target, keys, under)) => {
                Refusal::of_misfits(target, &browse.columns).and_then(|()| {
                    BrowseState::new(target.clone(), browse.clone())
                        .map(|s| {
                            s.with_foreign_keys(keys.clone())
                                .with_described_under(*under)
                        })
                        .map_err(|e| {
                            bad_sort = matches!(
                                e,
                                BrowseError::UnknownSort { .. } | BrowseError::Unsortable { .. }
                            );
                            Refusal::from(e.to_string())
                        })
                })
            }
        };
        let edited = self.holds_rows();
        let cut = matches!(landed, Err(NotLanded::Cut(_)));
        let unfound = self.stays_if_unfound
            && self.browse.is_some()
            && matches!(
                landed,
                Err(NotLanded::Failed(_) | NotLanded::Cut(LOAD_FENCED))
            );
        match state {
            // What holds the rows would go with them, so the table waits for the answer.
            Ok(state) if edited => {
                self.drop_questions_before(&state);
                self.target_browse = browse;
                self.target_landed = Some((rel.clone(), landed));
                self.ask_discard(Discard::Open(rel), cx);
            }
            Ok(state) => {
                let typed = self.drafts.clone();
                self.leave_other_table(&state);
                self.set_browse_over(state, typed, cx)
            }
            // The plain SQL would show every row as if the filters had picked them, so the tab
            // waits for corrected filters, or none, with no earlier table's rows shown. A run being
            // stopped lands its end first, which flushes this same landing again.
            Err(_) if filtered(&browse) && self.running => {
                self.target_browse = browse;
                self.target_landed = Some((rel, landed));
            }
            // Whatever holds the rows keeps their table as it was, and so do a hop whose table was
            // not found and an unfiltered load the user stopped, whose rows shown are still the
            // browse's.
            Err(refusal)
                if edited || unfound || cut && !filtered(&browse) && self.browse.is_some() =>
            {
                // Set last, since `stay` may drop a query's rows and their notice with them.
                let hint = self.stay(cx);
                let why = format!("{} did not open: {}", rel.name(), refusal.why());
                self.notice = Some(match hint {
                    Some(hint) => format!("{}. {hint}", why.trim_end_matches('.')),
                    None => why,
                });
            }
            Err(refusal) if filtered(&browse) => {
                let filter = browse.filter.clone().unwrap_or_default();
                self.reload = None;
                self.stale = false;
                if let Some(s) = self.browse.take() {
                    let on = s.target().relation().clone();
                    self.remember_sql(on, s.browse().clone(), s.sql().to_owned());
                }
                self.unstarted = None;
                self.edits.clear();
                self.forget_results(cx);
                // A refused sort has no bar to correct it in, so a held tab lets it go.
                if bad_sort {
                    browse.sort = None;
                }
                self.deferred_target = Some((rel, browse));
                self.refuse_filter(&filter, refusal, cx);
            }
            Err(refusal) => {
                self.reload = None;
                self.stale = false;
                // The plain result is no browse and has no filter fields.
                self.browse = None;
                self.unstarted = None;
                self.drop_drafts();
                // An engine that cannot edit says so on a lasting chip, not the passing notice.
                let spec = &self.spec;
                self.not_editable = spec
                    .workspace
                    .connection(&spec.connection)
                    .and_then(|c| browse::not_editable_text(&c));
                cx.emit(BrowseEvent::Unavailable(refusal.why().to_owned()));
            }
        }
    }

    // Gives up the table on its way for the one browsed, which stays unsaveable if it was
    // reloading, and runs again if its rows are behind. A tab with no session, as after
    // a disconnect, starts none for that. Rows that something holds stay as they are, with a
    // notice of what they lack, which is returned too.
    fn stay(&mut self, cx: &mut Context<Self>) -> Option<&'static str> {
        self.restore_browse(cx);
        // The load cleared the chip for its own table.
        self.not_editable = self.browse.as_ref().and_then(not_editable_reason);
        self.target_landed = None;
        self.target_browse = Browse::default();
        let reload = self.reload.take();
        let reloading = reload == Some(Reload::Columns);
        self.stale |= reloading;
        cx.emit(BrowseEvent::Stayed);
        let mut hint = None;
        if self.holds_rows() {
            if reloading {
                hint = Some(COLUMNS_BLOCKED);
            } else if self.browse.is_some() {
                hint = self.behind.map(Behind::why);
            }
        } else if self.behind.is_some()
            // That run would only describe the table once more, against a Stop or a failure.
            && reload != Some(Reload::Settings)
            && self.runner.is_some()
            && let Some(state) = self.browse.clone()
        {
            self.set_browse(state, cx);
        }
        if let Some(hint) = hint {
            self.notice = Some(hint.into());
        }
        cx.notify();
        hint
    }

    /// Marks the browse stale after a column change. With nothing holding its rows the pump loads
    /// it fresh; staged edits, open editors and value panel drafts stay, visible but unsaveable,
    /// until the user runs it again.
    fn columns_changed(&mut self) {
        self.stale = true;
        self.reload_stopped = false;
        self.notice = self.holds_rows().then(|| COLUMNS_BLOCKED.into());
    }

    // Asks for the target held behind a run once that run has ended.
    fn flush_target(&mut self, cx: &mut Context<Self>) {
        if !self.target_queued || self.session_busy() {
            return;
        }
        self.target_queued = false;
        // A fence that landed while the target waited drops it rather than send it.
        if self.fence.is_some() {
            if let Some(rel) = self.target_pending.take() {
                self.drop_target(rel, LOAD_FENCED);
                self.flush_browse(cx);
            }
            return;
        }
        if let (Some(rel), Some(r)) = (&self.target_pending, &self.runner) {
            r.send(Command::Target { rel: rel.clone() });
        }
    }

    /// Starts the fresh load a stale browse whose rows nothing holds is due, once nothing runs.
    pub fn flush_stale(&mut self, cx: &mut Context<Self>) {
        // Under the fence the browse stays stale, so the session after Reconnect reloads it.
        if self.stale
            && !self.reload_stopped
            && self.fence.is_none()
            && !self.holds_rows()
            && !self.running
            && self.save == SaveState::Idle
            && self.target_pending.is_none()
            // A closed table loads again only when the user runs it.
            && !self.results.first().is_some_and(|r| r.closed)
        {
            self.fresh_load(Reload::Columns, cx);
        }
    }

    // Whether running `text` would load rows that the browsed table's description does not fit: it
    // was made under settings that are gone. While they last, nothing is editable anyway.
    fn outlived_target(&self, text: &str) -> bool {
        !self.settings_changed
            // Another table on its way is not given up for this one.
            && !self.leaves_browse()
            && (self.browse.as_ref())
                .is_some_and(|s| !s.fits_settings(self.settings_gen) && s.sql().trim() == text.trim())
    }

    // Describes the browsed table again with the same filters and sort; its browse run says why
    // when the columns changed.
    fn fresh_load(&mut self, why: Reload, cx: &mut Context<Self>) {
        let (Some(state), Some(browse)) = (&self.browse, self.browse_settings()) else {
            return;
        };
        let rel = state.target().relation().clone();
        self.stale = false;
        self.reload_stopped = false;
        self.reload = Some(why);
        self.load_target_browse(rel, browse, cx);
        // The table may be out of reach for now, which takes it from the tab no more than a failed
        // run does.
        self.stays_if_unfound = why == Reload::Settings;
    }

    /// Records this tab's ended statements into `log`.
    pub fn set_history(&mut self, log: Entity<HistoryLog>) {
        self.history = Some(log);
    }

    /// Hands every statement ended since the last call to the log; a no-op without one.
    pub fn flush_history(&mut self, cx: &mut Context<Self>) {
        if let Some(log) = &self.history
            && !self.unrecorded.is_empty()
        {
            let entries = std::mem::take(&mut self.unrecorded);
            log.update(cx, |log, cx| log.append(entries, cx));
        }
    }

    /// Emits `SchemaChanged` once if one is owed, the tab is idle and no transaction is open,
    /// since an open one hides its changes from every other session. The event pump calls it
    /// after every burst and when the stream ends.
    #[doc(hidden)]
    pub fn flush_schema(&mut self, cx: &mut Context<Self>) {
        if self.schema_owed && !self.running() && !self.txn.open() {
            self.schema_owed = false;
            cx.emit(SchemaChanged {
                connection: self.spec.connection.clone(),
            });
        }
    }

    // The engine of the connection the tab is on.
    fn spec_engine(&self) -> Option<Engine> {
        self.spec
            .workspace
            .connection(&self.spec.connection)
            .map(|c| c.engine())
    }

    /// The live runner's event stream, for tests.
    pub fn events(&self) -> Option<Receiver<Event>> {
        self.runner.as_ref().map(Runner::events)
    }

    /// What the runner connects with.
    pub fn spec(&self) -> &RunnerSpec {
        &self.spec
    }

    /// Which connection the tab is on: it changes on every switch or reconnect, since a
    /// connection's name stays while an edit of dbento.toml points it at another database.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The current run's id; 0 before the first run.
    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    /// How many runs have replaced the results, and whether the latest keeps the grid's place
    /// (a commit's re-run) rather than starting over at the top.
    pub fn fresh_run(&self) -> (u64, bool) {
        (self.fresh_runs, self.fresh_keeps)
    }

    /// Records `y` as the offset the last automatic load started at, so a first page drawn at
    /// a kept offset loads nothing until the grid scrolls off it.
    pub fn set_auto_y(&mut self, y: f32) {
        self.last_auto_y = y;
        self.pull_held = false;
    }

    /// `set_auto_y` for the same rows shown anew, as when a column filter changes: a Pull waits for
    /// the scroll as well.
    pub fn hold_auto_load(&mut self, y: f32) {
        self.last_auto_y = y;
        self.pull_held = true;
    }

    /// Whether a run is in progress and not parked on its last result or at its row cap. A
    /// statement fetching past its cap is running, so Stop stays live.
    pub fn running(&self) -> bool {
        self.running && self.paused.is_none() && self.parked_at_cap().is_none()
    }

    /// Whether a parked result has more rows to pull and no pull is in flight.
    pub fn has_more(&self) -> bool {
        (self.paused).is_some_and(|stmt| !self.is_closed(stmt)) && !self.pulling
    }

    /// Whether the model was closed; it starts nothing new.
    pub fn closed(&self) -> bool {
        self.closed
    }

    /// Fences the tab off its session (`Some`) or lifts the fence (`None`).
    pub fn set_fence(&mut self, fence: Option<Fence>, cx: &mut Context<Self>) {
        if self.fence != fence {
            self.fence = fence;
            cx.notify();
        }
    }

    /// Why the tab's session no longer matches the workspace, if it does not.
    pub fn fence(&self) -> Option<Fence> {
        self.fence
    }

    /// The parked statement's script index.
    pub fn paused(&self) -> Option<usize> {
        self.paused
    }

    /// The statement parked at its cap and not fetching.
    pub fn parked_at_cap(&self) -> Option<usize> {
        (self.cap.as_ref())
            .filter(|c| !c.ended && !c.fetching)
            .map(|c| c.stmt)
    }

    /// `stmt`'s cap state; None unless it has parked at its cap in the current run.
    pub fn cap_view(&self, stmt: usize) -> Option<CapView> {
        let cap = self.cap.as_ref().filter(|c| c.stmt == stmt)?;
        Some(if cap.ended {
            CapView::Ended {
                expired: cap.expired,
            }
        } else if cap.fetching {
            CapView::Fetching
        } else {
            CapView::Parked {
                rows: cap.outcome.rows,
            }
        })
    }

    /// Continues the parked statement by the run's own row limit; at a first-rows pause it
    /// pulls on to the cap or the end instead. A no-op unless parked.
    pub fn fetch_next(&mut self) {
        self.auto_blocked = false;
        if self.has_more() {
            self.filling = true;
            self.pull();
        } else if let Some(more) = self.limits.max_rows {
            self.fetch(Some(more));
        }
    }

    /// Continues the parked statement to its end or the memory budget; a first-rows pause
    /// stops at the cap first. A no-op unless parked.
    pub fn fetch_all(&mut self) {
        self.auto_blocked = false;
        if self.has_more() {
            self.filling = true;
            self.pull();
        } else {
            self.fetch(None);
        }
    }

    /// Whether Fetch next is pulling a first-rows pause on to its cap or end.
    pub fn filling(&self) -> bool {
        self.filling
    }

    /// Whether `stmt` has rows past those loaded: it is paused, parked at or fetching past its
    /// cap, or it ended truncated. Rows that a Stop dropped are gone.
    pub fn more_rows(&self, stmt: usize) -> bool {
        let truncated = (self.results.iter().find(|r| r.stmt == stmt))
            .filter(|r| !matches!(r.after, Aftermath::Dropped { .. }))
            .is_some_and(|r| matches!(r.store.end(), Some(StatementEnd::Truncated(_))));
        self.paused == Some(stmt)
            || matches!(
                self.cap_view(stmt),
                Some(CapView::Parked { .. } | CapView::Fetching)
            )
            || truncated
    }

    /// Whether `stmt` parked in this run, so its reported time leaves out the wait.
    pub fn waited(&self, stmt: usize) -> bool {
        self.waited == Some(stmt)
    }

    /// `stmt`'s time to its first-rows pause, once it has paused there.
    pub fn first_rows_time(&self, stmt: usize) -> Option<Duration> {
        self.first_rows.filter(|&(s, _)| s == stmt).map(|(_, t)| t)
    }

    /// How result 0 would continue; None unless this tab browses a stable-key target, its rows
    /// have not outlived what they were read from, result 0
    /// ended `Truncated` by a park expiry, the run had a row cap, nothing runs or saves, no
    /// Count or Export holds the session. Keyset also needs memory budget left, a cursor
    /// that `keyset_fits` and, sorted, a keyable sort; a browse that misses those says Skip,
    /// except an unsorted one with no budget left, which says None. Cheap: it never builds the
    /// browse SQL.
    pub fn continuation(&self) -> Option<Continuation> {
        let state = self.browse.as_ref()?;
        let ready = !self.closed
            && !self.running
            && self.save == SaveState::Idle
            && self.limits.max_rows.is_some()
            && !self.stale
            && self.behind.is_none()
            && state.target().stable_key()
            && self.browse_result()
            && matches!(self.cap_view(0), Some(CapView::Ended { expired: Some(_) }))
            && !self.session_held();
        let store = &self.results.first()?.store;
        if !ready || !matches!(store.end(), Some(StatementEnd::Truncated(_))) {
            return None;
        }
        let budget = self.keyset_budget() > 0;
        let keyable = match &state.browse().sort {
            Some(sort) => keyset_refusal(state.target(), &sort.column).is_none(),
            None if !budget => return None,
            None => true,
        };
        let keyed = keyable
            && budget
            && self.next_keyset().is_some_and(|after| {
                keyset_fits(state.target(), &state.browse().clone().with_after(after)).is_ok()
            });
        Some(if keyed {
            Continuation::Keyset
        } else {
            Continuation::Skip(store.rows())
        })
    }

    /// The cursor after result 0's last row, read from its loaded cells so a staged edit never
    /// moves it: each identity part and, when sorted, the sort value, typed as stored.
    fn next_keyset(&self) -> Option<Keyset> {
        let store = &self.results.first()?.store;
        let last = store.rows().checked_sub(1)?;
        let state = self.browse.as_ref()?;
        let value = |name: &str| {
            let ix = store.columns().iter().position(|c| c.name() == name)?;
            Some(SortValue::from_cell(
                store.cell(last, ix)?,
                store.is_number(last, ix),
            ))
        };
        let key = state
            .target()
            .identity()
            .iter()
            .map(|name| Some((name.clone(), value(name)?)))
            .collect::<Option<Vec<_>>>()?;
        Some(match &state.browse().sort {
            Some(sort) => Keyset::sorted(value(&sort.column)?, key),
            None => Keyset::new(key),
        })
    }

    /// The memory budget a Keyset continuation's run gets: what result 0 already holds counts
    /// against the run's budget, since the continuation's rows append to it.
    fn keyset_budget(&self) -> u64 {
        let held = self
            .results
            .first()
            .map_or(0, |r| r.store.heap_bytes() as u64);
        self.limits.max_result_bytes.saturating_sub(held)
    }

    /// Starts that continuation as a new run whose rows append to result 0, up to the run's own
    /// row limit more; result 0's SQL, source, staged edits and undo steps stay. A Skip emits
    /// `BrowseEvent::Skipped { rows: n }`. False when `continuation()` is None.
    pub fn continue_browse(&mut self, cx: &mut Context<Self>) -> bool {
        self.auto_blocked = false;
        self.start_continuation(Origin::Asked, cx)
    }

    /// What reaching the end of result `ix`'s loaded rows would load by itself, if anything.
    /// None while the switch is off, a load failed or was stopped, the tab is closed, fenced,
    /// stopping or saving, a load is already in flight, or `auto_load_paused(ix)` is Some; an
    /// expired query and a browse that continues by skipping never load by themselves.
    pub fn scroll_load(&self, ix: usize) -> Option<ScrollLoad> {
        let load = self.scroll_candidate(ix)?;
        self.auto_pause(ix).is_none().then_some(load)
    }

    /// Why `scroll_load(ix)` is None when it would otherwise name a load; None when nothing
    /// would load anyway. A column filter wins over a local sort, that over the row ceiling, and
    /// that over memory.
    pub fn auto_load_paused(&self, ix: usize) -> Option<AutoPause> {
        self.scroll_candidate(ix)?;
        self.auto_pause(ix)
    }

    /// Sets the row ceiling past which nothing loads by itself.
    pub fn set_auto_load_rows(&mut self, rows: u64) {
        self.auto_load_rows = rows;
    }

    /// Charges every store built from now on to `ledger`, the one the shell shares across tabs.
    pub fn set_ledger(&mut self, ledger: ResultLedger) {
        self.ledger = ledger;
    }

    /// Sets the bytes all results may hold before auto-load pauses, for every tab on this
    /// tab's ledger; None turns the cap off. Lowering it drops nothing already loaded.
    pub fn set_total_cap(&mut self, cap: Option<u64>) {
        self.ledger.set_cap(cap);
    }

    /// The total cap on this tab's ledger; None when off.
    pub fn total_cap(&self) -> Option<u64> {
        self.ledger.cap()
    }

    /// The ledger this tab's stores are charged to.
    pub fn ledger(&self) -> &ResultLedger {
        &self.ledger
    }

    // The per-result pauses come first: they name this result, the total names every tab's.
    fn auto_pause(&self, ix: usize) -> Option<AutoPause> {
        let store = &self.results.get(ix)?.store;
        let held = self.ledger.total();
        if store.holds_filter() {
            Some(AutoPause::LocalFilter)
        } else if store.local_sort().is_some() {
            Some(AutoPause::LocalSort)
        } else if let Some(own) = own_pause(
            store.rows(),
            store.heap_bytes() as u64,
            self.auto_load_rows,
            self.limits.max_result_bytes,
        ) {
            Some(match own {
                OwnLimit::Rows(n) => AutoPause::Rows(n),
                OwnLimit::Memory => AutoPause::Memory,
            })
        } else if let Some(cap) = self.ledger.cap()
            && held >= cap
        {
            Some(AutoPause::Total { held, cap })
        } else {
            None
        }
    }

    // `scroll_load` before the pauses: what would load if no ceiling, sort or filter held it back.
    fn scroll_candidate(&self, ix: usize) -> Option<ScrollLoad> {
        let idle = self.load_on_scroll
            && !self.auto_blocked
            && self.fence.is_none()
            && !self.closed
            && !self.stopping
            && self.save == SaveState::Idle;
        let stmt = self.open_result(ix).filter(|_| idle)?.stmt;
        if self.paused == Some(stmt) && !self.pulling {
            Some(ScrollLoad::Pull)
        } else if self.parked_at_cap() == Some(stmt) && self.limits.max_rows.is_some() {
            Some(ScrollLoad::Fetch)
        } else if ix == 0 && self.continuation() == Some(Continuation::Keyset) {
            Some(ScrollLoad::Continue)
        } else {
            None
        }
    }

    /// Starts what `scroll_load(ix)` names; false when it names nothing. Each load marks
    /// itself in flight before returning, so a second call loads nothing until it lands.
    pub fn load_on_scroll(&mut self, ix: usize, cx: &mut Context<Self>) -> bool {
        match self.scroll_load(ix) {
            Some(ScrollLoad::Pull) => self.pull(),
            Some(ScrollLoad::Fetch) => self.fetch(self.limits.max_rows),
            Some(ScrollLoad::Continue) => return self.start_continuation(Origin::Scroll, cx),
            None => return false,
        }
        cx.notify();
        true
    }

    /// `scroll_load(ix)` as seen from the grid's vertical offset `y`. A Fetch or continuation
    /// waits for the grid to scroll off the offset the last one started at, so a re-render or a
    /// park expiry alone never starts one; a Pull goes at any offset unless `hold_auto_load`
    /// holds it.
    pub fn scroll_load_at(&self, ix: usize, y: f32) -> Option<ScrollLoad> {
        let load = self.scroll_load(ix)?;
        let scrolled = (y - self.last_auto_y).abs() > 0.5;
        let free = load == ScrollLoad::Pull && !self.pull_held;
        (free || scrolled).then_some(load)
    }

    /// Starts what `scroll_load_at(ix, y)` names, remembering `y` for a Fetch or continuation.
    pub fn load_on_scroll_at(&mut self, ix: usize, y: f32, cx: &mut Context<Self>) -> bool {
        match self.scroll_load_at(ix, y) {
            None => return false,
            Some(ScrollLoad::Pull) => self.pull_held = false,
            Some(_) => self.last_auto_y = y,
        }
        self.load_on_scroll(ix, cx)
    }

    /// Turns loading on reaching the end of the loaded rows on or off; on by default.
    pub fn set_load_on_scroll(&mut self, on: bool) {
        self.load_on_scroll = on;
    }

    /// Whether reaching the end of the loaded rows loads more, as `set_load_on_scroll` left it.
    pub fn load_on_scroll_enabled(&self) -> bool {
        self.load_on_scroll
    }

    /// Sets how long the next run's paused results may stay open; None never closes them.
    pub fn set_stream_lifetime(&mut self, life: Option<Duration>) {
        self.stream_lifetime = life;
    }

    /// The stream lifetime setting this tab holds, before the production cap.
    pub fn stream_lifetime(&self) -> Option<Duration> {
        self.stream_lifetime
    }

    // The body of `continue_browse`, shared with the continuation a scroll starts.
    fn start_continuation(&mut self, origin: Origin, cx: &mut Context<Self>) -> bool {
        // Rows a filtered table is about to replace load no further.
        if self.fence.is_some() || self.loads_filtered() {
            return false;
        }
        // A continuation implies the browse, the row limit and the expired cap unpacked here.
        let (Some(how), Some(state), Some(limit), Some(cap), Some(expired)) = (
            self.continuation(),
            &self.browse,
            self.limits.max_rows,
            &self.cap,
            self.cap.as_ref().and_then(|c| c.expired),
        ) else {
            return false;
        };
        // Keyset resumes after the last row's cursor. Skip re-runs as is and drops what it
        // repeats; a cursor `browse_sql` still refuses falls back to it only when asked,
        // so a scroll never starts a Skip.
        let keyed = match how {
            Continuation::Keyset => Some(self.next_keyset().and_then(|after| {
                browse_sql(state.target(), &state.browse().clone().with_after(after)).ok()
            })),
            Continuation::Skip(_) => None,
        };
        // A Keyset run appends to what result 0 holds, so its own limits count from there.
        let (how, sql, max_rows, skip, max_result_bytes, base_rows, base_bytes) = match keyed {
            Some(Some(sql)) => (
                how,
                sql,
                limit,
                0,
                self.keyset_budget(),
                self.results[0].store.rows(),
                self.results[0].store.heap_bytes() as u64,
            ),
            Some(None) if origin == Origin::Scroll => return false,
            // A Skip re-reads the rows it drops, so its run keeps the whole budget.
            _ => {
                let n = self.results[0].store.rows();
                (
                    Continuation::Skip(n),
                    state.sql().to_owned(),
                    n.saturating_add(limit),
                    n,
                    self.limits.max_result_bytes,
                    0,
                    0,
                )
            }
        };
        self.append = Some(Append {
            skip,
            dropped: 0,
            outcome: cap.outcome.clone(),
            expired,
            drifted: false,
            base: self.results[0].elapsed.unwrap_or_default(),
        });
        self.ticking = Some((0, Instant::now()));
        if self.runner.is_none() {
            self.start_runner(cx);
        }
        self.run_id += 1;
        self.running = true;
        self.cap = None;
        self.paused = None;
        self.pulling = false;
        self.stopping = false;
        self.withdrawn = false;
        self.stop_asked = false;
        self.notice = None;
        self.results[0].store.reopen();
        let printed_like = self.look_at_printing();
        if let Some(r) = &self.runner {
            r.send(Command::Run {
                run_id: self.run_id,
                sql,
                limits: AppLimits {
                    max_rows: Some(max_rows),
                    max_result_bytes,
                    auto_load_rows: self.auto_load_rows,
                    base_rows,
                    base_bytes,
                    ..self.limits
                },
                confirm_writes: self.confirms_writes(),
                // The continuation's text is Dbento's own browse SQL, with no placeholders.
                params: ParamValues::default(),
                manual: false,
                printed_like,
            });
        }
        if let Continuation::Skip(rows) = how {
            cx.emit(BrowseEvent::Skipped { rows });
        }
        cx.notify();
        true
    }

    /// Not a browse tab, the last result ended `Truncated` by a park expiry, the run text is
    /// one statement (`statement_count`, so a SurrealDB unit of several never re-runs), the
    /// row limit has a next step, and no Count or Export holds the session.
    pub fn can_run_again(&self) -> bool {
        self.rerun_ready() && self.run_again_target().is_some()
    }

    // The gates `can_run_again` and `can_rerun` share. Only read-only statements park, so an
    // expired result needs no write check here.
    fn rerun_ready(&self) -> bool {
        let Some(last) = self.results.last().filter(|r| !r.closed) else {
            return false;
        };
        let one = self
            .run_text
            .as_ref()
            .is_some_and(|(engine, text)| statement_count(*engine, text) == 1);
        self.browse.is_none()
            && !self.closed
            && !self.running
            && one
            && matches!(last.store.end(), Some(StatementEnd::Truncated(_)))
            && matches!(
                self.cap_view(last.stmt),
                Some(CapView::Ended { expired: Some(_) })
            )
            && !self.session_held()
    }

    /// `can_run_again` without its next row limit: the run reruns as it was. Also false while
    /// fenced or while a commit holds staged edits.
    pub fn can_rerun(&self) -> bool {
        self.rerun_ready() && self.fence.is_none() && !self.commit_holds_edits()
    }

    /// Re-runs the run text as it was, same row limit, from the editor offset it started at.
    /// False unless `can_rerun`, and when it asks about an open field.
    pub fn rerun(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((_, text)) = self.run_text.clone().filter(|_| self.can_rerun()) else {
            return false;
        };
        if !self.ask_discard(Discard::Rerun(false), cx) {
            return false;
        }
        let (start, params) = (self.run_start, self.run_params.clone());
        self.run_at(text, start, params, cx);
        true
    }

    /// Whether the last run text holds more than one statement.
    pub fn ran_script(&self) -> bool {
        self.run_text
            .as_ref()
            .is_some_and(|(engine, text)| statement_count(*engine, text) > 1)
    }

    /// The limit `run_again` re-runs with: the step holding the last result's counted total
    /// when one is known, else the next step.
    pub fn run_again_target(&self) -> Option<u64> {
        let total = self
            .results
            .len()
            .checked_sub(1)
            .and_then(|ix| self.known_total(ix));
        run_again_limit(self.max_rows, total)
    }

    /// Sets the limit to `run_again_target` and re-runs the run text with `run_at`
    /// from the editor offset it started at. False unless `can_run_again`, and when it asks.
    pub fn run_again(&mut self, cx: &mut Context<Self>) -> bool {
        let ready = self.can_run_again() && self.fence.is_none() && !self.commit_holds_edits();
        let Some((_, text)) = self.run_text.clone().filter(|_| ready) else {
            return false;
        };
        if !self.ask_discard(Discard::Rerun(true), cx) {
            return false;
        }
        self.max_rows = self.run_again_target();
        let start = self.run_start;
        let params = self.run_params.clone();
        self.run_at(text, start, params, cx);
        true
    }

    // A continuation's end counts result 0's rows. One that fails or is stopped ends Truncated
    // as before, with the earlier expiry, so it can be tried again; a failure says why. A
    // memory-budget stop is final.
    fn appended_end(&mut self, stmt: usize, end: StatementEnd) -> StatementEnd {
        let rows = self.entry(stmt).store.received();
        // A drifted continuation landed nothing however it ended; result 0 stands as before it.
        if let Some(append) = self.append.as_ref().filter(|a| a.drifted) {
            let mut o = append.outcome.clone();
            o.rows = rows;
            self.cap = Some(Self::restored_cap(append));
            self.columns_changed();
            return StatementEnd::Truncated(o);
        }
        match end {
            StatementEnd::Complete(mut o) => {
                o.rows = rows;
                StatementEnd::Complete(o)
            }
            StatementEnd::Truncated(mut o) => {
                o.rows = rows;
                StatementEnd::Truncated(o)
            }
            // Result 0 is full: another try would hit the same budget, so the browse ends here.
            StatementEnd::Stopped {
                reason: StopReason::MemoryBudget,
                ..
            } => StatementEnd::Stopped {
                rows,
                reason: StopReason::MemoryBudget,
            },
            other @ (StatementEnd::Skipped
            | StatementEnd::Failed(_)
            | StatementEnd::Stopped { .. }
            | StatementEnd::Planned) => {
                if let StatementEnd::Failed(e) = &other {
                    self.notice = Some(format!("Could not fetch more: {e}"));
                }
                let Some(append) = &self.append else {
                    return other;
                };
                let mut o = append.outcome.clone();
                o.rows = rows;
                self.cap = Some(Self::restored_cap(append));
                StatementEnd::Truncated(o)
            }
        }
    }

    /// Result 0's cap as it stood before the continuation: ended by its expiry.
    fn restored_cap(append: &Append) -> Cap {
        Cap {
            stmt: 0,
            outcome: append.outcome.clone(),
            fetching: false,
            ended: true,
            expired: Some(append.expired),
            stopped: false,
        }
    }

    // Only a parked statement is sent a Fetch: one sent while fetching could reach the runner
    // just before it re-parks and extend the stream a second time, and one after a Stop is moot.
    fn fetch(&mut self, more: Option<u64>) {
        let open = self
            .parked_at_cap()
            .is_some_and(|stmt| !self.is_closed(stmt));
        if !open || self.stopping {
            return;
        }
        if let (Some(r), Some(cap)) = (&self.runner, &mut self.cap) {
            r.send(Command::Fetch {
                run_id: self.run_id,
                more,
            });
            cap.fetching = true;
            self.ticking = Some((cap.stmt, Instant::now()));
        }
    }

    /// `stmt`'s time as of `now`: its last reported time, plus the time since a Fetch or
    /// continuation of it began while that is still loading. Before it first reports, the
    /// time since it began executing while the run goes on; else None.
    pub fn elapsed_at(&self, stmt: usize, now: Instant) -> Option<Duration> {
        let Some(reported) = self.results.iter().find(|r| r.stmt == stmt)?.elapsed else {
            let (_, at, ..) = self
                .executing
                .filter(|&(s, ..)| s == stmt && self.running())?;
            return Some(now.saturating_duration_since(at));
        };
        let since = (self.ticking)
            .filter(|&(s, _)| s == stmt && self.running)
            .map_or(Duration::ZERO, |(_, at)| now.saturating_duration_since(at));
        Some(reported + since)
    }

    /// `stmt`'s time so far while it executes without a row yet; None once rows land or it ends.
    pub fn awaiting_rows(&self, stmt: usize) -> Option<Duration> {
        let r = self.results.iter().find(|r| r.stmt == stmt)?;
        let waiting = r.elapsed.is_none() && r.store.end().is_none() && r.store.rows() == 0;
        waiting
            .then(|| self.elapsed_at(stmt, Instant::now()))
            .flatten()
    }

    /// Whether a Fetch, a continuation or a statement that has not reported yet is loading,
    /// so a shown time is still counting.
    pub fn ticking(&self) -> bool {
        let unreported = self.executing.is_some_and(|(stmt, ..)| {
            self.running()
                && self
                    .results
                    .iter()
                    .any(|r| r.stmt == stmt && r.elapsed.is_none())
        });
        (self.ticking.is_some() && self.running) || unreported || self.counting().is_some()
    }

    // A continuation's runner times only itself; result 0 shows the whole browse's time.
    fn browse_elapsed(&self, elapsed: Duration) -> Duration {
        self.append.as_ref().map_or(elapsed, |a| a.base + elapsed)
    }

    /// Whether the runner is discarding a run's unread rows.
    pub fn settling(&self) -> bool {
        self.settling
    }

    /// The last settle failure or read-write disconnect; a new run clears it.
    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    /// The open session's database, as the runner labelled it, while it differs from the
    /// configured one; None once the session ends.
    pub fn current_database(&self) -> Option<&str> {
        self.current_database.as_deref()
    }

    /// Sets the row cap for the next run.
    pub fn set_max_rows(&mut self, max_rows: Option<u64>) {
        self.max_rows = max_rows;
    }

    /// Sets the memory budget for the next run's results.
    pub fn set_max_result_bytes(&mut self, bytes: u64) {
        self.max_result_bytes = bytes;
    }

    /// The row cap the next run uses.
    pub fn max_rows(&self) -> Option<u64> {
        self.max_rows
    }

    /// The current run's limits.
    pub fn run_limits(&self) -> AppLimits {
        self.limits
    }

    /// Whether the session is read-only, once connected.
    pub fn read_only(&self) -> Option<bool> {
        self.read_only
    }

    /// How the session refuses writes, once connected; None while not connected or not read-only.
    pub fn read_only_level(&self) -> Option<ReadOnlyEnforcement> {
        self.read_only_level
    }

    /// The current run's statements, in script order.
    pub fn results(&self) -> &[StatementResult] {
        &self.results
    }

    /// Statement `stmt`'s view while its names equal the result's column names; None otherwise.
    pub fn column_view(&self, stmt: usize) -> Option<&ColumnView> {
        let columns = self.results.get(stmt)?.store.columns();
        self.column_views.get(&stmt).filter(|v| {
            v.names().len() == columns.len()
                && v.names().iter().zip(columns).all(|(n, c)| n == c.name())
        })
    }

    /// Result `stmt`'s view to change, made afresh when none fits its columns; None without
    /// that result.
    fn column_view_mut(&mut self, stmt: usize) -> Option<&mut ColumnView> {
        if self.column_view(stmt).is_none() {
            let names = self.results.get(stmt)?.store.columns();
            let names = names.iter().map(|c| c.name().to_owned()).collect();
            self.column_views.insert(stmt, ColumnView::new(names));
        }
        self.column_views.get_mut(&stmt)
    }

    /// Hides data column `data` of result `stmt`; false when `ColumnView::hide` refuses.
    pub fn hide_column(&mut self, stmt: usize, data: usize, cx: &mut Context<Self>) -> bool {
        let hidden = self.column_view_mut(stmt).is_some_and(|v| v.hide(data));
        if hidden {
            cx.notify();
        }
        hidden
    }

    /// Shows every column of result `stmt`; false when none was hidden.
    pub fn show_all_columns(&mut self, stmt: usize, cx: &mut Context<Self>) -> bool {
        let shown = self.column_view_mut(stmt).is_some_and(ColumnView::show_all);
        if shown {
            cx.notify();
        }
        shown
    }

    /// Sets data column `data` to its `fit_width`.
    pub fn fit_column(&mut self, stmt: usize, data: usize, cx: &mut Context<Self>) -> bool {
        let Some(width) = self.fit_width(stmt, data, cx) else {
            return false;
        };
        if let Some(view) = self.column_view_mut(stmt) {
            view.set_width(data, width);
        }
        cx.notify();
        true
    }

    /// The width "Fit width" gives data column `data` of result `stmt`, padding included:
    /// its header or widest loaded cell at the grid font. None when there is no such column.
    pub fn fit_width(&self, stmt: usize, data: usize, cx: &App) -> Option<Pixels> {
        let r = self.results.get(stmt)?;
        let info = r.store.columns().get(data)?;
        Some(fit_width_at(
            info.name(),
            info.type_name(),
            r.store.max_chars(data),
            settings::grid_font(cx).1,
        ))
    }

    /// Records user-resized widths, given as (data column, width).
    pub fn set_column_widths(
        &mut self,
        stmt: usize,
        widths: &[(usize, Pixels)],
        cx: &mut Context<Self>,
    ) {
        if widths.is_empty() {
            return;
        }
        if let Some(view) = self.column_view_mut(stmt) {
            for &(data, width) in widths {
                view.set_width(data, width);
            }
            cx.notify();
        }
    }

    /// The statement waiting on a confirmation, if any.
    pub fn confirm(&self) -> Option<&PendingConfirm> {
        self.confirm.as_ref()
    }

    /// The session as a link. A session error outranks an open session, so a stopped session
    /// reads Failed until a run reconnects; `error` is cleared on every connect. A session
    /// that ended after it opened reads Idle until the next connect.
    pub fn link(&self) -> LinkState {
        if self.closed {
            LinkState::Idle
        } else if let Some(e) = &self.error {
            LinkState::Failed(e.clone())
        } else if self.runner.is_none() {
            LinkState::Idle
        } else if self.connected {
            LinkState::Connected
        } else if self.read_only.is_some() {
            LinkState::Idle
        } else {
            LinkState::Connecting
        }
    }

    /// The session's link with the stamps of its last connect and last failure.
    pub fn news(&self) -> LinkNews {
        LinkNews::new(self.link(), self.connected_at, self.failed_at)
    }

    /// The last connection or session error.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Why the session could not open, while no session has opened since.
    pub fn connect_failure(&self) -> Option<&ConnectFailure> {
        self.failure.as_ref()
    }

    /// How many times a cancel handle was fired, for tests.
    pub fn cancels_fired(&self) -> u64 {
        self.cancels_fired
    }

    // Cancels the run about to be replaced or closed, on a session the tab may not have heard of
    // yet. A runner still connecting shows no handle, so it is sent a Stop first: it reads that
    // before its first statement, or else has shown its handle by the time it is looked for.
    fn cut_replaced(&mut self) {
        let Some(r) = &self.runner else { return };
        if self.running() && (self.cancel.is_none() || r.cancel_handle().is_none()) {
            r.send(Command::Stop {
                run_id: self.run_id,
            });
        }
        if let Some(c) = r.cancel_handle().or_else(|| self.cancel.clone()) {
            c.cancel();
            self.cancels_fired += 1;
        }
    }

    fn fire_cancel(&mut self) {
        if let Some(c) = &self.cancel {
            c.cancel();
            self.cancels_fired += 1;
        }
    }

    // What the runner's own end `raw` of `stmt` leaves to say. `Executing` tells whether a
    // statement wrote; before it is heard, a confirmed write counts as one that may have run.
    fn aftermath_of(
        &self,
        stmt: usize,
        sql: &str,
        engine: Option<Engine>,
        raw: &StatementEnd,
    ) -> Aftermath {
        if let Some((_, dropped)) = self.dropped.as_ref().filter(|&&(s, _)| s == stmt)
            && matches!(raw, StatementEnd::Complete(_) | StatementEnd::Truncated(_))
        {
            return dropped.clone();
        }
        let ran = self.executing.filter(|&(s, ..)| s == stmt);
        let told = ran.map(|(.., writes, can_persist)| (writes, can_persist));
        let confirmed = (self.confirmed == Some(stmt)).then_some((Writes::Yes, true));
        let (writes, can_persist) = told.or(confirmed).unzip();
        Aftermath::of(raw, engine, writes, can_persist.unwrap_or(false), sql)
    }

    // The notice of a run whose Stop let its statement finish: nothing else on screen says the
    // later ones never ran. SurrealDB and SQL Server are sent several at once, which may have run.
    fn skipped_rest(&self) -> Option<String> {
        let quiet = self.notice.is_some() || self.append.is_some() || self.explain.is_some();
        if !self.stop_asked || quiet {
            return None;
        }
        let (engine, text) = self.run_text.as_ref()?;
        let last = self.results.last()?;
        let finished = matches!(
            last.store.end(),
            Some(StatementEnd::Complete(_) | StatementEnd::Truncated(_))
        );
        let rest = finished
            && !matches!(engine, Engine::Surrealdb | Engine::Mssql)
            && result_ranges(*engine, text).len() > last.stmt + 1;
        rest.then(|| {
            format!(
                "stopped after statement {}; later statements did not run",
                last.stmt + 1
            )
        })
    }

    fn mark_started(&mut self, stmt: usize) {
        self.started.entry(stmt).or_insert_with(SystemTime::now);
    }

    fn history_entry(
        &self,
        stmt: usize,
        sql: &str,
        elapsed: Duration,
        outcome: HistoryOutcome,
    ) -> HistoryEntry {
        let at = self
            .started
            .get(&stmt)
            .copied()
            .unwrap_or_else(SystemTime::now);
        self.entry_at(at, sql, elapsed, outcome)
    }

    fn entry_at(
        &self,
        at: SystemTime,
        sql: &str,
        elapsed: Duration,
        outcome: HistoryOutcome,
    ) -> HistoryEntry {
        let sql = history_sql(sql);
        let ws = &self.spec.workspace;
        HistoryEntry::new(at, ws.dir(), &self.spec.connection, sql, elapsed, outcome)
    }

    /// Shows a late error and records it against what it belongs to: this run's `stmt`, or its
    /// whole text when None. One of a replaced run, or of no run (an export or a count), is
    /// only shown.
    fn settle_failed(&mut self, run_id: Option<u64>, stmt: Option<usize>, message: String) {
        let notice = match run_id {
            None => message,
            Some(id) if id != self.run_id => format!("previous run: {message}"),
            Some(_) => {
                self.record_settle_failure(stmt, &message);
                let blamed = self.results.iter_mut().find(|r| Some(r.stmt) == stmt);
                if let Some(r) = blamed
                    && !r.store.end().is_some_and(failed_or_skipped)
                {
                    r.fail_late(&message);
                    if std::mem::take(&mut r.closed) {
                        self.pane_closed = false;
                    }
                }
                // Naming the only statement would tell the user nothing.
                match stmt {
                    _ if !self.ran_script() => message,
                    Some(n) => format!("after statement {}: {message}", n + 1),
                    None => format!("after the run: {message}"),
                }
            }
        };
        self.notice = Some(notice);
    }

    // The statement was already recorded as it ended, so its late error is one more entry. A
    // continuation and an explain record nothing.
    fn record_settle_failure(&mut self, stmt: Option<usize>, message: &str) {
        if self.append.is_some() || self.explain.is_some() {
            return;
        }
        let (at, sql, what) = match stmt {
            Some(n) => match self.results.iter().find(|r| r.stmt == n) {
                Some(r) => (n, &r.sql, "statement"),
                None => return,
            },
            None => match &self.run_text {
                Some((_, text)) => (0, text, "run"),
                None => return,
            },
        };
        let message = format!("after the {what}: {message}");
        let outcome = HistoryOutcome::Failed { message };
        let entry = self.history_entry(at, sql, Duration::ZERO, outcome);
        self.record(entry);
    }

    fn record(&mut self, entry: HistoryEntry) {
        if self.history.is_some() {
            self.unrecorded.push(entry);
        }
    }

    // Records the current run's statements that have not ended as cut by `reason`; their
    // elapsed is the wall time since they started.
    fn record_unfinished(&mut self, reason: StopReason) {
        // Result 0 was recorded when it first ended; a continuation adds no entry.
        if self.append.is_some() {
            return;
        }
        let cut: Vec<HistoryEntry> = self
            .results
            .iter()
            .filter(|r| r.store.end().is_none() && r.plan.is_none())
            .map(|r| {
                let end = self.unfinished_end(r, reason);
                // A parked statement's own time leaves out the wait, as its footer shows it.
                let wall = (self.started.get(&r.stmt))
                    .and_then(|t| t.elapsed().ok())
                    .unwrap_or_default();
                let elapsed = (r.elapsed)
                    .or_else(|| self.first_rows_time(r.stmt))
                    .unwrap_or(wall);
                let after = self.aftermath_of(r.stmt, &r.sql, r.engine, &end);
                let outcome = history_outcome(&end, r.engine, &after);
                self.history_entry(r.stmt, &r.sql, elapsed, outcome)
            })
            .collect();
        cut.into_iter().for_each(|e| self.record(e));
    }

    // Records and ends the current run's unfinished statements as cut by `reason`.
    fn finish_unfinished(&mut self, reason: StopReason) {
        self.record_unfinished(reason);
        let ends: Vec<(usize, StatementEnd, Aftermath)> = (self.results.iter().enumerate())
            .filter(|(_, r)| r.store.end().is_none())
            .map(|(ix, r)| {
                let end = self.unfinished_end(r, reason);
                let after = self.aftermath_of(r.stmt, &r.sql, r.engine, &end);
                (ix, end, after)
            })
            .collect();
        let cut = !ends.is_empty();
        for (ix, end, after) in ends {
            self.results[ix].store.finish(end);
            if self.append.is_none() {
                let news = after != Aftermath::Plain;
                self.results[ix].after = after;
                if news {
                    self.open_again(self.results[ix].stmt);
                }
            }
        }
        if cut && let Some(append) = &self.append {
            self.cap = Some(Self::restored_cap(append));
        } else if let Some(cap) = &mut self.cap {
            cap.ended = true;
            cap.fetching = false;
        }
    }

    // A statement parked at its cap holds every row it was asked for, so a new run or a close
    // ends it Truncated with the rows it has; anything else is cut by `reason`.
    fn unfinished_end(&self, r: &StatementResult, reason: StopReason) -> StatementEnd {
        let rows = r.store.received();
        if let Some(append) = &self.append {
            let mut t = append.outcome.clone();
            t.rows = rows;
            return StatementEnd::Truncated(t);
        }
        match &self.cap {
            Some(cap)
                if cap.stmt == r.stmt
                    && matches!(reason, StopReason::NewRun | StopReason::Closed) =>
            {
                let mut t = cap.outcome.clone();
                t.rows = rows;
                StatementEnd::Truncated(t)
            }
            _ => StatementEnd::Stopped { rows, reason },
        }
    }

    /// Only this tab's Cancel fires the session's cancel handle, so a cancelled statement is
    /// the user's stop: it keeps the rows it sent instead of reading as a failure.
    fn as_user_stop(&mut self, stmt: usize, end: StatementEnd) -> StatementEnd {
        if !matches!(end, StatementEnd::Failed(ExecuteError::Cancelled)) {
            return end;
        }
        StatementEnd::Stopped {
            rows: self.entry(stmt).store.received(),
            reason: StopReason::User,
        }
    }

    /// The entry for `stmt`, created with no columns when the runner never reported it (a
    /// statement that failed while being prepared); its text is its slice of the run.
    fn entry(&mut self, stmt: usize) -> &mut StatementResult {
        let ix = match self.results.iter().position(|r| r.stmt == stmt) {
            Some(ix) => ix,
            None => {
                let engine = self.run_text.as_ref().map(|(engine, _)| *engine);
                let plan = self
                    .explain
                    .map(|(engine, mode, unavailable)| PlanResult::new(engine, mode, unavailable));
                let (sql, source) = self
                    .run_text
                    .as_ref()
                    .and_then(|(engine, text)| {
                        let range = result_ranges(*engine, text).get(stmt)?.clone();
                        let source = statement_source(*engine, text, self.run_start, stmt);
                        // An explain's text is one statement, named as the user gave it.
                        let sql = if plan.is_some() {
                            text.trim()
                        } else {
                            text[range].trim()
                        };
                        Some((sql.to_owned(), source))
                    })
                    .unwrap_or_default();
                self.pane_closed = false;
                self.results.push(StatementResult {
                    stmt,
                    sql,
                    engine,
                    // A retired runner's events never land, so a new result is this epoch's.
                    epoch: self.epoch,
                    store: ResultStore::with_ledger(Arc::new([]), &self.ledger),
                    elapsed: None,
                    source,
                    plan,
                    writes: None,
                    session_gen: 0,
                    count: if stmt == 0 {
                        self.count_carry.take().unwrap_or(CountState::Idle)
                    } else {
                        CountState::Idle
                    },
                    after: Aftermath::Plain,
                    closed: false,
                });
                self.results.len() - 1
            }
        };
        &mut self.results[ix]
    }

    /// Spawns a runner and the pump that feeds its events back. Storing the pump means a
    /// replaced runner's pump is dropped with it and never touches a later run.
    fn start_runner(&mut self, cx: &mut Context<Self>) {
        let runner = runner::spawn_gated(
            &tokio_bridge::handle(cx),
            self.spec.clone(),
            self.tuning,
            self.ledger.clone(),
        );
        let events = runner.events();
        self.pump = Some(cx.spawn(async move |this, cx| {
            // Apply everything queued in one update so a burst of batches renders once.
            while let Ok(first) = events.recv().await {
                let mut queued = vec![first];
                while let Ok(next) = events.try_recv() {
                    queued.push(next);
                }
                let alive = this.update(cx, |m, cx| {
                    queued.into_iter().for_each(|e| m.apply(e));
                    m.search_new(cx);
                    m.flush_history(cx);
                    m.flush_browse(cx);
                    m.flush_save(cx);
                    m.flush_txn(cx);
                    m.flush_schema(cx);
                    m.flush_stale(cx);
                    m.flush_target(cx);
                    m.flush_follow(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    return;
                }
            }
            // The runner ended without saying so: a run left waiting would never finish.
            let _ = this.update(cx, |m, cx| {
                let waiting = m.running || m.session_held() || m.target_pending.is_some();
                if waiting || m.paused().is_some() {
                    m.apply(Event::Stopped {
                        message: "session stopped".into(),
                    });
                    m.flush_history(cx);
                    m.flush_browse(cx);
                    m.flush_save(cx);
                    cx.notify();
                }
                m.flush_schema(cx);
            });
        }));
        // A retired runner's answer died with its pump, so the new one is asked again.
        if let Some(rel) = &self.target_pending {
            runner.send(Command::Target { rel: rel.clone() });
            self.target_queued = false;
        }
        self.runner = Some(runner);
    }
}

// A statement's text as the history keeps it: its terminator is not part of what it ran.
fn history_sql(sql: &str) -> &str {
    let sql = sql.trim_end();
    sql.strip_suffix(';').unwrap_or(sql).trim_end()
}

/// Same names and types in the same order: rows of one shape can stand in for the other's.
fn same_columns(a: &[ColumnInfo], b: &[ColumnInfo]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.name() == y.name() && x.type_name() == y.type_name())
}

/// Whether a statement end rules its result out for editing.
fn failed_or_skipped(end: &StatementEnd) -> bool {
    matches!(end, StatementEnd::Failed(_) | StatementEnd::Skipped)
}

/// A cell `TabModel::settable` allows, with what staging it needs.
struct SettableCell {
    column: String,
    /// A loaded row's key and loaded value in its stored class; None for an inserted row.
    loaded: Option<(RowKey, SortValue)>,
    shown: EditValue,
}

/// The in-cell editor's text for a shown value: "" for NULL or DEFAULT, single-line text as
/// is; None for bytes and multi-line text, which the editor cannot round-trip.
fn editor_text(shown: &EditValue) -> Option<String> {
    match shown {
        EditValue::Null | EditValue::Default => Some(String::new()),
        EditValue::Text(text) if !text.contains(['\n', '\r']) => Some(text.clone()),
        EditValue::Text(_) | EditValue::Bytes(_) => None,
        _ => None,
    }
}

// Whether a parked stream can be cut without losing a write: the session is read-only, or the
// parked statement is known to only read. Only a script's last statement parks, so nothing
// after it is left to run.
fn parked_stream_ends(read_only: Option<bool>, writes: Option<Writes>) -> bool {
    read_only == Some(true) || writes == Some(Writes::No)
}

#[cfg(test)]
mod tests {
    use super::parked_stream_ends;
    use dbento_core::Writes;

    #[test]
    fn only_a_read_or_a_read_only_session_ends_its_parked_stream() {
        for writes in [
            None,
            Some(Writes::No),
            Some(Writes::Yes),
            Some(Writes::Unknown),
        ] {
            assert!(parked_stream_ends(Some(true), writes), "{writes:?}");
        }
        for read_only in [Some(false), None] {
            assert!(parked_stream_ends(read_only, Some(Writes::No)));
            for writes in [None, Some(Writes::Yes), Some(Writes::Unknown)] {
                assert!(
                    !parked_stream_ends(read_only, writes),
                    "{read_only:?} {writes:?}"
                );
            }
        }
    }
}
