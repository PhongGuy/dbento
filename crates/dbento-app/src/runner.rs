//! One query tab's database session, owned by a tokio task. The view sends `Command`s and
//! reads `Event`s, so it never awaits the database itself.

use std::collections::VecDeque;
use std::future::Future;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use async_channel::{Receiver, RecvError, Sender, TryRecvError};
use dbento_core::export::{
    CountError, CountJob, CountSummary, ExportCancel, ExportError, ExportFormat, ExportJob,
    ExportOptions, ExportProgress, ExportSummary, count_statement, export_statement,
};
use dbento_core::message::{
    GroupInfo, MessageError, MessagePage, MessageRead, Position, SourceRef,
};
use dbento_core::{
    CaPem, CancelHandle, Classification, ColumnInfo, ConnectError, ConnectionConfig, EditTarget,
    Engine, EnvUse, ExecuteError, ExplainMode, ExplainOutput, ExplainRequest, ForeignKey,
    HintAudience, KeyBrowseError, KeyRead, KeyValuePage, Limits, ObjectKey, ObjectRead, OnTruncate,
    Outcome, ParamValues, PrintCheck, PrintSettings, ReadOnlyEnforcement, RelationRef, Released,
    ResultBatch, ResultStream, RunTrail, Secret, SecretError, SecretStore, Session, SessionOptions,
    SshSecrets, TempRecords, TruncatedBy, TxnError, TxnState, Unguarded, ValueCursor, Workspace,
    WriteQuestion, Writes, connect, proxy_secret_for, release_secret, resolve_key_passphrase,
    secret_hint_for, unasked_note, write_question,
};
use futures_util::FutureExt as _;
use futures_util::future::{Either, select};

use crate::app::EnvLookup;
use crate::host_keys::{Gated, with_trust};
use crate::link::{self, ConnectCause, ConnectFailure, fix_hint};
use crate::object_view::{PREVIEW_BYTES, Preview};
use crate::objects::{ObjectItem, object_error_text};
use crate::parks::{self, Parked};
use crate::results::{AUTO_LOAD_ROWS, OwnLimit, ResultLedger, own_pause};
use crate::ssh::{self, not_trusted, ssh_hint, unknown_key};
use crate::txn::{
    COMMIT_UNCONFIRMED, COMMIT_UNKNOWN, NOTHING_OPEN, Refusal, TXN_UNDONE, TXN_UNSURE, TxnTrack,
    WRITE_UNCONFIRMED, lost_text, refused_text,
};

/// The answer to `Command::SourceColumns`: per column, the relation's column it reads.
pub type SourceColumns = Result<Vec<Option<String>>, String>;

/// The answer to `Command::ReadKey`: one page of the key's value, or why there is none.
pub type KeyValueAnswer = Result<KeyValuePage, String>;

/// The answer to `Command::ReadObject`: the object's metadata and first bytes, or why not,
/// with keys escaped.
pub type ObjectAnswer = Result<(ObjectItem, Preview), String>;

/// One stream call on the tab's session.
#[derive(Debug)]
pub enum MessageCall {
    Read(MessageRead),
    Groups(SourceRef),
    Pending {
        source: SourceRef,
        group: String,
        want: u32,
    },
}

/// What a stream call answers.
// One reply crosses a one-slot channel per call and is consumed at once, so its size never
// matters and boxing the page would only make every caller clumsier.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum MessageReply {
    Page(MessagePage),
    Groups(Vec<GroupInfo>),
}

/// The answer to `Command::Messages`.
pub type MessageAnswer = Result<MessageReply, MessageError>;

/// What the view asks of its runner.
#[derive(Debug)]
pub enum Command {
    /// Run every statement of `sql` in order.
    Run {
        run_id: u64,
        sql: String,
        limits: AppLimits,
        /// The connection confirms writes: any statement that may write asks first.
        confirm_writes: bool,
        /// Values for the script's placeholders, sent as bind parameters.
        params: ParamValues,
        /// The tab is in Manual mode: an idle session opens Dbento's transaction first.
        manual: bool,
        /// The settings the rows must print under to take a save; None when they take none.
        printed_like: Option<PrintSettings>,
    },
    /// Commit the session's open transaction; answered by `Transaction`, after a
    /// `TransactionFailed` when it did not commit.
    Commit,
    /// Roll the session's open transaction back; answered as `Commit` is.
    Rollback,
    /// Explain one checked statement; an ANALYZE that could write asks first on a writable
    /// session. Ends with `Planned` and `RunDone`, or a skipped `StatementDone` on Skip or Stop.
    Explain {
        run_id: u64,
        request: ExplainRequest,
        /// The connection confirms writes; the question then carries its write question.
        confirm_writes: bool,
    },
    /// Run the statement that is waiting on a confirmation.
    Confirm { run_id: u64, stmt: usize },
    /// Run the waiting statement and skip the confirm-writes question for the rest of this
    /// run; unguarded statements still ask.
    ConfirmAll { run_id: u64, stmt: usize },
    /// Leave the waiting statement unrun.
    Skip { run_id: u64, stmt: usize },
    /// Send one more batch of the parked result of run `run_id`.
    Pull { run_id: u64 },
    /// Continue run `run_id`'s last statement past its cap by `more` rows, or to its end on
    /// `None`; ignored unless that statement is parked at its cap.
    Fetch { run_id: u64, more: Option<u64> },
    /// End run `run_id`: its current stream stops and no later statement starts.
    Stop { run_id: u64 },
    /// Close the session and end the task.
    Close,
    /// Open the session now if none is open, so the next `Run` does not wait for it.
    Connect,
    /// Describe `rel` for editing on this tab's session, connecting first. Sent only while no
    /// run or export is active; a run or an export in progress drops it.
    Target { rel: RelationRef },
    /// Name the column of `rel` each of `columns` reads (`Session::source_columns`) and send
    /// the answer on `reply`. Sent only while no run or export is active; a run or an export
    /// in progress drops it.
    SourceColumns {
        rel: RelationRef,
        columns: Arc<[ColumnInfo]>,
        reply: Sender<SourceColumns>,
    },
    /// Read one page of a Redis key's value and send it on `reply`, connecting first. Sent
    /// only while no run or export is active; a run or an export in progress drops it.
    ReadKey {
        read: KeyRead,
        reply: Sender<KeyValueAnswer>,
    },
    /// Run one stream call and send its answer on `reply`, connecting first. Sent only while no
    /// run or export is active; a run or an export in progress drops it, closing `reply`
    /// unanswered.
    Messages {
        call: MessageCall,
        reply: Sender<MessageAnswer>,
    },
    /// Read an S3 object's HEAD and its first `PREVIEW_BYTES` and send them on `reply`,
    /// connecting first. Sent only while no run or export is active; a run or an export in
    /// progress drops it.
    ReadObject {
        key: ObjectKey,
        reply: Sender<ObjectAnswer>,
    },
    /// Re-run `sql` read-only and stream it to `path`; never connects. Ends with `ExportDone`.
    Export {
        export_id: u64,
        /// The generation of the session that produced the result; another one refuses it.
        session_gen: u64,
        sql: String,
        /// Boxed: an INSERT target would make every `Command` as large.
        format: Box<ExportFormat>,
        path: PathBuf,
        options: ExportOptions,
        /// The column names an INSERT target was built for; empty for other formats.
        expect_columns: Vec<String>,
        /// The values the result's run bound to its placeholders.
        params: ParamValues,
    },
    /// Cancel export `export_id`; ignored when it is not running.
    CancelExport { export_id: u64 },
    /// Re-run the job read-only and count its rows; never connects. Ends with `CountDone`.
    Count {
        count_id: u64,
        /// The generation of the session that produced the result; another one refuses it.
        session_gen: u64,
        job: CountJob,
    },
    /// Cancel count `count_id`; ignored when it is not running.
    CancelCount { count_id: u64 },
}

/// What the runner reports, in order. Every `Run` ends with `RunDone`; `Stopped` means the
/// task panicked and the tab needs a fresh runner.
#[derive(Debug)]
pub enum Event {
    Connected {
        read_only: bool,
        /// How the session refuses writes; None when it is not read-only.
        level: Option<ReadOnlyEnforcement>,
        engine: Engine,
        cancel: CancelHandle,
        /// Unique per successful open across the process, so a result names its session.
        session_gen: u64,
    },
    ConnectFailed {
        message: String,
        /// How to fix it, when the failure says.
        fix: Option<String>,
        /// The refused environment secrets the user may allow for their new targets.
        retarget: Vec<EnvUse>,
    },
    /// Sent as a statement begins executing, before its columns are known: SQLite reports
    /// them only once its first step ends.
    Executing {
        run_id: u64,
        stmt: usize,
        sql: String,
        /// Whether cutting the statement leaves a doubt about what was saved, so a statement that
        /// may commit counts as a write. `No` for an explain, which is never recorded.
        writes: Writes,
        /// Whether stopping or losing the statement here and now could leave changes behind; false
        /// for a write that the open transaction undoes.
        can_persist: bool,
    },
    StatementStarted {
        run_id: u64,
        stmt: usize,
        sql: String,
        columns: Arc<[ColumnInfo]>,
        /// Whether the statement may write, as its engine's parser tells.
        writes: Writes,
    },
    NeedsConfirm {
        run_id: u64,
        stmt: usize,
        sql: String,
        kinds: Vec<Unguarded>,
        /// The question is for an explain's ANALYZE, which runs the statement and rolls it back.
        analyze: bool,
        /// Set when the connection confirms writes and the statement may write.
        write: Option<WriteQuestion>,
        /// Set when the statement commits the open transaction implicitly: the statements that
        /// transaction holds. The question applies in Auto and Manual mode.
        commits_open: Option<u64>,
    },
    /// An explain's answer; `elapsed` excludes the wait for a confirmation.
    Planned {
        run_id: u64,
        result: Result<ExplainOutput, ExecuteError>,
        elapsed: Duration,
    },
    Batch {
        run_id: u64,
        stmt: usize,
        batch: ResultBatch,
    },
    /// The last statement's stream has parked for the first time; each `Pull` sends one
    /// more batch.
    Paused {
        run_id: u64,
        stmt: usize,
    },
    /// The last statement parked at its row cap; `elapsed` is its active time so far.
    ParkedAtCap {
        run_id: u64,
        stmt: usize,
        outcome: Outcome,
        elapsed: Duration,
    },
    /// The park ended for the reason `by` gives; a `Truncated` StatementDone follows.
    ParkExpired {
        run_id: u64,
        by: ParkEnd,
    },
    /// The park at the cap ended so a commit to the same SQLite file could take its lock; a
    /// `Truncated` StatementDone follows.
    ParkReleased {
        run_id: u64,
    },
    /// Right after a statement started, or failed to: the server counted more statements in it
    /// than Dbento did, so nobody was asked about them.
    Unasked {
        run_id: u64,
        note: String,
    },
    StatementDone {
        run_id: u64,
        stmt: usize,
        end: StatementEnd,
        elapsed: Duration,
    },
    RunDone {
        run_id: u64,
    },
    Stopped {
        message: String,
    },
    /// Sent at most once, before `RunDone`: the run's rows printed under other settings than its
    /// `printed_like`, or nobody can tell.
    PrintedOtherwise {
        run_id: u64,
    },
    /// Before the rows of a run with `printed_like`: nothing it runs changes how they print, so
    /// they take a save even when Dbento or the user closes this session under them.
    PrintsSteadily {
        run_id: u64,
    },
    /// Sent before `RunDone` once a run has left the session's settings changed, on any
    /// engine; the mark lasts until the session closes. `database` is the session's
    /// [`database_label`] while a USE or search path keeps it off the configured one.
    SettingsChanged {
        database: Option<String>,
    },
    /// Sent instead of any statement event, then `RunDone`, for the first `Run` or `Explain`
    /// after the runner reopened a session whose USE/SET changes were lost.
    SettingsLost {
        run_id: u64,
    },
    /// The session ended; the next `Run` reconnects.
    Disconnected {
        reason: String,
    },
    /// The answer to `Command::Target`; a failed connect or catalog read is `Err(message)`.
    Target {
        rel: RelationRef,
        result: Result<EditTarget, String>,
        /// The relation's keys in both directions; empty when the target failed or they could not be read.
        foreign_keys: Vec<ForeignKey>,
    },
    /// A drain is discarding the unread rows of run `run_id`.
    Settling {
        run_id: u64,
    },
    /// Settling what a finished statement left owed reported an error: `stmt` of run `run_id`,
    /// or no one statement (None). `run_id` is None for an export or a count. The session is
    /// kept unless the error closed it: then `Disconnected` follows.
    SettleFailed {
        run_id: Option<u64>,
        stmt: Option<usize>,
        message: String,
    },
    /// The session's transaction changed: sent after a statement or a run only when it
    /// differs from the last one sent, and always after a Commit or Rollback.
    Transaction {
        state: TxnState,
        /// Statements executed while the block was open, a typed BEGIN included.
        statements: u64,
        /// When the block opened; None when idle.
        since: Option<SystemTime>,
    },
    /// The session died with a transaction open; its `statements` were rolled back, unless `kept`
    /// has the core's words for writes of theirs that may stand. Never sent
    /// when the transaction may have committed: that is a `TransactionFailed` marked `unknown`.
    TransactionLost {
        statements: u64,
        kept: Option<&'static str>,
    },
    /// Manual mode stopped the run before statement `stmt`: the transaction had ended, so
    /// that statement and every later one did not run. Sent before `RunDone`.
    TransactionEnded {
        run_id: u64,
        stmt: usize,
    },
    /// What became of statement `stmt` after a Stop, while its rows were read and dropped.
    AfterStop {
        run_id: u64,
        stmt: usize,
        news: StopNews,
    },
    /// A Commit, Rollback or Dbento's own BEGIN failed. `unknown` marks a COMMIT, typed ones
    /// included, whose connection broke before its answer, which also closes the session. The
    /// run after a typed one is refused once with it.
    TransactionFailed {
        message: String,
        unknown: bool,
    },
    /// Rows export `export_id` has written so far; dropped when the view lags.
    ExportProgress {
        export_id: u64,
        rows: u64,
    },
    /// How export `export_id` ended.
    ExportDone {
        export_id: u64,
        result: Result<ExportSummary, ExportFailed>,
    },
    /// Rows count `count_id` has seen so far; dropped when the view lags.
    CountProgress {
        count_id: u64,
        rows: u64,
    },
    /// How count `count_id` ended.
    CountDone {
        count_id: u64,
        result: Result<CountSummary, CountFailed>,
    },
}

/// Why a whole-result export wrote no file.
#[derive(Debug)]
pub enum ExportFailed {
    Export(ExportError),
    /// The result came from a session this runner no longer holds.
    SessionReopened,
    /// The session was still running or loading a result, so the export never started.
    Busy,
}

/// Why a result count gave no total.
#[derive(Debug)]
pub enum CountFailed {
    Count(CountError),
    /// The result came from a session this runner no longer holds.
    SessionReopened,
    /// The session was still running or loading a result, so the count never started.
    Busy,
}

/// Session generations, drawn once per successful open by every runner in the process.
static NEXT_SESSION_GEN: AtomicU64 = AtomicU64::new(1);

/// How one statement ended.
#[derive(Debug)]
pub enum StatementEnd {
    Complete(Outcome),
    Truncated(Outcome),
    Skipped,
    Failed(ExecuteError),
    /// Cut short after sending `rows` rows; a stream that fails ends `Failed` instead.
    Stopped {
        rows: u64,
        reason: StopReason,
    },
    /// An explain that ended with output; its plan result holds it.
    Planned,
}

/// Why a paused stream was closed without the user asking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkEnd {
    /// No Fetch arrived within the park's wait.
    Idle,
    /// The statement timeout fired once reading resumed.
    StatementTimeout,
    /// The stream outlived the lifetime it carries, counted from its first pause.
    Lifetime(Duration),
    /// Open results reached the total memory cap while nobody asked for more rows.
    Memory,
    /// The result reached one of its own auto-load limits while nobody asked for more rows.
    AutoLoad(OwnLimit),
}

/// Why a statement's stream was cut short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// A `Stop` of its run.
    User,
    /// A new `Run` replaced it.
    NewRun,
    /// A `Close` ended the session.
    Closed,
    /// The runner itself died.
    Lost,
    /// The next batch would have taken the result past its memory budget.
    MemoryBudget,
}

/// The batch heap of 1M `wide` rows, the larger of the two engines' measured `load_wide_*` figures.
pub const WIDE_1M_HEAP_BYTES: u64 = 561_065_127;

/// The default memory budget per result: 1.25 x [`WIDE_1M_HEAP_BYTES`], rounded up to a
/// multiple of 64 MiB (704 MiB).
pub const DEFAULT_MAX_RESULT_BYTES: u64 = 11 * (64 << 20);

/// How long a paused stream stays open by default, counted from its first pause.
pub const DEFAULT_STREAM_LIFE: Duration = Duration::from_secs(120);

/// The app's per-statement limits; the default caps a result at 100,000 rows and at
/// [`DEFAULT_MAX_RESULT_BYTES`] of batch heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppLimits {
    pub max_rows: Option<u64>,
    /// The batch heap a result may hold; the batch that would pass it ends the run.
    pub max_result_bytes: u64,
    /// How long a paused stream may stay open from its first pause; None: no limit.
    pub stream_life: Option<Duration>,
    /// Rows past which the result no longer loads by itself.
    pub auto_load_rows: u64,
    /// Rows the result already holds before this run's rows append to it.
    pub base_rows: u64,
    /// Batch heap the result already holds before this run's rows append to it.
    pub base_bytes: u64,
}

impl Default for AppLimits {
    fn default() -> Self {
        AppLimits {
            max_rows: Some(1_000),
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            stream_life: Some(DEFAULT_STREAM_LIFE),
            auto_load_rows: AUTO_LOAD_ROWS,
            base_rows: 0,
            base_bytes: 0,
        }
    }
}

/// The news of an [`Event::AfterStop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopNews {
    /// The time for reading on is over, but ending the statement now could lose a transaction:
    /// an `open` one, else one the engine does not tell of. A further Stop ends it.
    Overdue { open: bool },
    /// Sent before the statement's end: it was read to it, with its later rows dropped.
    Dropped {
        /// Every row it returned; None when a limit or the budget cut it before its own end.
        returned: Option<u64>,
        /// The transaction it left behind.
        state: TxnState,
    },
    /// Sent once a statement that a late Stop ended is settled: its transaction is still open and
    /// may hold all of its work.
    Held,
}

/// How eagerly a runner streams the last statement's result.
#[derive(Debug, Clone, Copy)]
pub struct RunnerTuning {
    /// Rows sent before the stream may park; one more batch follows them.
    pub first_rows: u64,
    /// How long a parked stream waits for a `Pull` before it is pulled to its end or cap.
    pub idle_complete: Duration,
    /// The capacity of the event channel.
    pub events_capacity: usize,
    /// How long a stream parked at its cap waits for a Fetch.
    pub park_at_cap: Duration,
    /// How long the rows of a stopped write are read and dropped before its end is given up as
    /// unknown. A silence between them counts for a tenth of it at most.
    pub stop_reads: Duration,
    /// How long a command waits for the batch under way before it is read without one, so an
    /// answer to the cancel sent with it still comes first.
    pub quiet: Duration,
    /// A test seam: changes the options the session opens with.
    pub options: fn(&mut SessionOptions),
}

/// How long a stream parked at its cap waits for a Fetch by default.
pub const PARK_AT_CAP: Duration = Duration::from_secs(60);

/// How long a stopped write's rows are read on for its end by default.
pub const STOP_READS: Duration = Duration::from_secs(10);

/// How long a command waits for the batch under way by default.
pub const QUIET: Duration = Duration::from_secs(1);

impl Default for RunnerTuning {
    fn default() -> Self {
        RunnerTuning {
            first_rows: 200,
            idle_complete: Duration::from_secs(15),
            events_capacity: 64,
            park_at_cap: PARK_AT_CAP,
            stop_reads: STOP_READS,
            quiet: QUIET,
            options: |_| {},
        }
    }
}

/// Everything a runner needs to open its session.
#[derive(Clone)]
pub struct RunnerSpec {
    pub workspace: Arc<Workspace>,
    pub connection: String,
    pub store: Arc<dyn SecretStore>,
    pub env: EnvLookup,
    pub ssh: crate::ssh::SshContext,
    /// The connection is a database file opened from outside any workspace; its sessions
    /// set `SessionOptions::untrusted_file`.
    pub untrusted_file: bool,
}

impl RunnerSpec {
    /// Where an export or a download notes its temporary file; None without a state folder.
    pub fn temp_records(&self) -> Option<TempRecords> {
        let state = self.ssh.state.as_ref()?;
        Some(TempRecords::new(&state.temp_records))
    }
}

/// The runner's session, shared with [`guarded`] so a panic can still close it.
pub type SessionSlot = Arc<tokio::sync::Mutex<Option<Session>>>;

/// The open session's cancel handle, shared with the view.
type CancelSlot = Arc<Mutex<Option<CancelHandle>>>;

/// The view's end of a runner. Dropping it closes the session, as `Close` does.
pub struct Runner {
    commands: Sender<Command>,
    events: Receiver<Event>,
    cancel: CancelSlot,
}

impl Runner {
    /// The open session's cancel handle, there before `Connected` is sent and gone before
    /// `Disconnected` is. The runner reads its inbox after it opens a session and before it
    /// executes, so a `Stop` sent before a call that finds None keeps that run from starting.
    pub fn cancel_handle(&self) -> Option<CancelHandle> {
        lock(&self.cancel).clone()
    }

    /// Queues `command`; the inbox is unbounded, so only a runner that has ended drops it.
    pub fn send(&self, command: Command) {
        let _ = self.commands.try_send(command);
    }

    /// The event stream; it closes when the runner ends.
    pub fn events(&self) -> Receiver<Event> {
        self.events.clone()
    }
}

/// Starts a runner on `handle`. The task owns the session and ends once `Close` arrives or
/// the `Runner` is dropped.
pub fn spawn_on(handle: &tokio::runtime::Handle, spec: RunnerSpec) -> Runner {
    spawn_tuned(handle, spec, RunnerTuning::default())
}

/// [`spawn_on`] with explicit streaming tuning.
pub fn spawn_tuned(
    handle: &tokio::runtime::Handle,
    spec: RunnerSpec,
    tuning: RunnerTuning,
) -> Runner {
    spawn_gated(handle, spec, tuning, ResultLedger::new())
}

/// [`spawn_tuned`] reading `ledger`: while it is full, a result that would read on though
/// nobody asked ends there, truncated for memory.
pub fn spawn_gated(
    handle: &tokio::runtime::Handle,
    spec: RunnerSpec,
    tuning: RunnerTuning,
    ledger: ResultLedger,
) -> Runner {
    // Commands come from user actions and Pulls are throttled, so the inbox cannot run away.
    let (commands, inbox) = async_channel::unbounded();
    let (outbox, events) = async_channel::bounded(tuning.events_capacity);
    let slot = SessionSlot::default();
    let cancel = CancelSlot::default();
    let body = run(
        spec,
        tuning,
        ledger,
        inbox,
        outbox.clone(),
        Arc::clone(&slot),
        Arc::clone(&cancel),
    );
    handle.spawn(guarded(body, slot, outbox));
    Runner {
        commands,
        events,
        cancel,
    }
}

/// Runs `body`; on a panic, closes whatever session `slot` holds and sends `Stopped`, so the
/// view never waits on a dead task and no session is left open.
pub async fn guarded(body: impl Future<Output = ()>, slot: SessionSlot, events: Sender<Event>) {
    // The body, and with it any guard it held on the slot, is gone once the await ends.
    let result = AssertUnwindSafe(body).catch_unwind().await;
    if result.is_err() {
        let held = slot.lock().await.take();
        if let Some(s) = held {
            let _ = s.close().await;
        }
        // Waits for room rather than dropping the one event the view must see.
        let _ = events
            .send(Event::Stopped {
                message: "session stopped".into(),
            })
            .await;
    }
}

/// A command and when it reached the runner.
struct Arrival {
    command: Command,
    at: tokio::time::Instant,
}

impl Arrival {
    fn now(command: Command) -> Arrival {
        let at = tokio::time::Instant::now();
        Arrival { command, at }
    }
}

/// The runner's queue of commands. A command can be taken from behind others, which keep their
/// order; each wait receives and is never left holding one, so dropping it loses none.
struct Inbox {
    queue: Receiver<Command>,
    /// Commands already read past, ahead of the queue's.
    passed: Mutex<VecDeque<Arrival>>,
}

impl From<Receiver<Command>> for Inbox {
    fn from(queue: Receiver<Command>) -> Self {
        Inbox {
            queue,
            passed: Mutex::default(),
        }
    }
}

impl Inbox {
    fn try_recv(&self) -> Result<Command, TryRecvError> {
        self.try_arrival().map(|a| a.command)
    }

    fn try_arrival(&self) -> Result<Arrival, TryRecvError> {
        let passed = lock(&self.passed).pop_front();
        passed.map_or_else(|| self.queue.try_recv().map(Arrival::now), Ok)
    }

    /// [`Self::try_arrival`], but None for one that `waits`, which stays first in the queue.
    fn try_arrival_unless(
        &self,
        waits: impl FnOnce(&Arrival) -> bool,
    ) -> Result<Option<Arrival>, TryRecvError> {
        let arrival = self.try_arrival()?;
        if waits(&arrival) {
            lock(&self.passed).push_front(arrival);
            return Ok(None);
        }
        Ok(Some(arrival))
    }

    async fn recv(&self) -> Result<Command, RecvError> {
        let passed = lock(&self.passed).pop_front();
        match passed {
            Some(arrival) => Ok(arrival.command),
            None => self.queue.recv().await,
        }
    }

    /// Waits for one more command and leaves it queued behind the others; an error once the
    /// queue is closed and empty.
    async fn arrived(&self) -> Result<(), RecvError> {
        // Nothing is awaited between receiving and queueing, so a dropped wait loses no command.
        let command = self.queue.recv().await?;
        lock(&self.passed).push_back(Arrival::now(command));
        Ok(())
    }

    /// Takes the first queued command that `wanted` accepts.
    fn take(&self, wanted: impl Fn(&Command) -> bool) -> Option<Command> {
        self.take_arrival(|a| wanted(&a.command)).map(|a| a.command)
    }

    fn take_arrival(&self, wanted: impl FnMut(&Arrival) -> bool) -> Option<Arrival> {
        let mut passed = lock(&self.passed);
        while let Ok(command) = self.queue.try_recv() {
            passed.push_back(Arrival::now(command));
        }
        let at = passed.iter().position(wanted)?;
        passed.remove(at)
    }

    /// The earliest time that `when` gives a command already read past.
    fn earliest(
        &self,
        when: impl FnMut(&Arrival) -> Option<tokio::time::Instant>,
    ) -> Option<tokio::time::Instant> {
        lock(&self.passed).iter().filter_map(when).min()
    }

    /// Whether `is` accepts a command already read past.
    fn holds(&self, is: impl Fn(&Command) -> bool) -> bool {
        lock(&self.passed).iter().any(|a| is(&a.command))
    }
}

async fn run(
    spec: RunnerSpec,
    tuning: RunnerTuning,
    ledger: ResultLedger,
    inbox: Receiver<Command>,
    events: Sender<Event>,
    slot: SessionSlot,
    cancel: CancelSlot,
) {
    let inbox = Inbox::from(inbox);
    // Held for the task's whole life; a panic drops it while unwinding, freeing `guarded`.
    let mut session = slot.lock().await;
    let mut lost_settings = LostSettings {
        lost: false,
        cancel: Arc::clone(&cancel),
    };
    // The last transaction state reported to the tab. Locked only between awaits; a Mutex
    // rather than a RefCell so the task's future stays Send.
    let txn = Mutex::new(TxnTrack::default());
    // The generation of the open session, as `Connected` reported it.
    let mut session_gen = 0;
    let opening = (&spec, tuning.options);
    let mut next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
    while let Some(command) = next.take() {
        if matches!(command, Command::Connect) {
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        if let Command::Export {
            export_id,
            session_gen: wanted,
            sql,
            format,
            path,
            options,
            expect_columns,
            params,
        } = command
        {
            // An export re-runs a shown result, so it never connects: a session other than the
            // one that produced the result could see other data or settings.
            let after = if wanted == session_gen && session.is_some() {
                let job = ExportJob::new(sql, *format, path, options).with_params(params);
                let job = if expect_columns.is_empty() {
                    job
                } else {
                    job.expect_columns(expect_columns)
                };
                let job = match spec.temp_records() {
                    Some(records) => job.with_temp_records(records),
                    None => job,
                };
                let cx = (&inbox, &events);
                whole_export(&mut session, &mut lost_settings, &txn, export_id, job, cx).await
            } else {
                let result = Err(ExportFailed::SessionReopened);
                let _ = events.send(Event::ExportDone { export_id, result }).await;
                After::Idle
            };
            next = match after {
                After::Idle => idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await,
                After::Next(command) => Some(command),
                After::Hangup => None,
            };
            continue;
        }
        if let Command::Count {
            count_id,
            session_gen: wanted,
            job,
        } = command
        {
            // A count re-runs a shown result, so like an export it never connects.
            let after = if wanted == session_gen && session.is_some() {
                let cx = (&inbox, &events);
                whole_count(&mut session, &mut lost_settings, &txn, count_id, job, cx).await
            } else {
                let result = Err(CountFailed::SessionReopened);
                let _ = events.send(Event::CountDone { count_id, result }).await;
                After::Idle
            };
            next = match after {
                After::Idle => idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await,
                After::Next(command) => Some(command),
                After::Hangup => None,
            };
            continue;
        }
        if let Command::Target { rel } = command {
            // Every Target is answered, so a failed connect still ends the tab's wait.
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            let (result, foreign_keys) = match session.as_mut() {
                // An engine core cannot edit yet answers before edit_target, so the tab browses.
                Some(s) if !s.capabilities().edit_rows => (
                    Err(format!(
                        "editing rows is not available on {} yet",
                        s.engine().name()
                    )),
                    Vec::new(),
                ),
                Some(s) => match s.edit_target(&rel).await {
                    // Keys are a nicety: a failed read is logged and the table browses without them.
                    Ok(t) => {
                        let keys = s.foreign_keys(&rel).await.unwrap_or_else(|e| {
                            log::debug!("foreign keys of {rel:?}: {e}");
                            Vec::new()
                        });
                        (Ok(t), keys)
                    }
                    Err(e) => (Err(e.to_string()), Vec::new()),
                },
                None => (Err("not connected".to_owned()), Vec::new()),
            };
            let _ = events
                .send(Event::Target {
                    rel,
                    result,
                    foreign_keys,
                })
                .await;
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        if let Command::SourceColumns {
            rel,
            columns,
            reply,
        } = command
        {
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            let result = match session.as_mut() {
                Some(s) => s
                    .source_columns(&rel, &columns)
                    .await
                    .map_err(|e| e.to_string()),
                None => Err("not connected".to_owned()),
            };
            let _ = reply.try_send(result);
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        if let Command::ReadKey { read, reply } = command {
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            let result = match session.as_mut() {
                Some(s) => read_value(s, read).await.map_err(|e| e.to_string()),
                None => Err("not connected".to_owned()),
            };
            let _ = reply.try_send(result);
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        if let Command::ReadObject { key, reply } = command {
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            let result = match session.as_mut() {
                Some(s) => read_preview(s, key).await,
                None => Err("not connected".to_owned()),
            };
            let _ = reply.try_send(result);
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        if let Command::Messages { call, reply } = command {
            ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
            let result = match session.as_mut() {
                Some(s) => message_call(s, call).await,
                None => Err(MessageError::SessionClosed),
            };
            let _ = reply.try_send(result);
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        // Ending a transaction never connects: without a session there is nothing to end.
        if let Command::Commit | Command::Rollback = command {
            let commit = matches!(command, Command::Commit);
            end_transaction(
                &spec,
                &mut session,
                &mut lost_settings,
                &txn,
                commit,
                &events,
            )
            .await;
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        let mut printing = None;
        let (run_id, work) = match command {
            Command::Run {
                run_id,
                sql,
                limits,
                confirm_writes,
                params,
                manual,
                printed_like,
            } => {
                printing = printed_like;
                let work = Work::Script(sql, limits, confirm_writes, params, manual);
                (run_id, work)
            }
            Command::Explain {
                run_id,
                request,
                confirm_writes,
            } => (run_id, Work::Explain(request, confirm_writes)),
            Command::Close => break,
            Command::Confirm { .. }
            | Command::ConfirmAll { .. }
            | Command::Skip { .. }
            | Command::Pull { .. }
            | Command::Fetch { .. }
            | Command::Stop { .. }
            | Command::Connect
            | Command::Target { .. }
            | Command::SourceColumns { .. }
            | Command::ReadKey { .. }
            | Command::Messages { .. }
            | Command::ReadObject { .. }
            | Command::Commit
            | Command::Rollback
            | Command::Export { .. }
            | Command::CancelExport { .. }
            | Command::Count { .. }
            | Command::CancelCount { .. } => {
                next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await; // a Confirm, Skip, Pull or Fetch nobody waits for
                continue;
            }
        };
        // A reopened session would run on the configured database, so the first run after
        // losing a switch is refused once and the next one proceeds.
        // A lost transaction is refused the same way, so the user sees its work is gone.
        let settings = std::mem::take(&mut lost_settings.lost);
        let txn_lost = lock(&txn).take_refusal();
        if settings || txn_lost.is_some() {
            if settings {
                let _ = events.send(Event::SettingsLost { run_id }).await;
            }
            if let Some(refusal) = txn_lost {
                let refused = match refusal {
                    Refusal::RolledBack { statements, kept } => {
                        Event::TransactionLost { statements, kept }
                    }
                    Refusal::Unconfirmed => commit_unconfirmed(refused_text(settings)),
                };
                let _ = events.send(refused).await;
            }
            let _ = events.send(Event::RunDone { run_id }).await;
            next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
            continue;
        }
        // A Run connects if no pre-connect did, and again after a failure, so it retries.
        ensure_open(opening, &mut session, &mut session_gen, &cancel, &events).await;
        // In Manual mode an idle session opens Dbento's transaction before the script, since the
        // script borrows the session; a run that executes nothing rolls it back unseen.
        // The state is read before matching: a pattern guard cannot call a `&mut self` method.
        let manual = matches!(work, Work::Script(.., true));
        let open_first = manual
            && session
                .as_mut()
                .is_some_and(|s| s.transaction_state() == TxnState::Idle);
        let begun = match session.as_mut() {
            Some(s) if open_first => s.begin().await.map(|()| true),
            Some(_) | None => Ok(false),
        };
        // Remembered before any report shows it, so losing the session still refuses a run.
        if matches!(begun, Ok(true)) {
            lock(&txn).began();
        }
        let began = match begun {
            Ok(began) => began,
            Err(e) => {
                // Autocommitting silently is what Manual mode exists to prevent.
                let message = e.to_string();
                let _ = events
                    .send(Event::TransactionFailed {
                        message,
                        unknown: false,
                    })
                    .await;
                let _ = events.send(Event::RunDone { run_id }).await;
                next = idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await;
                continue;
            }
        };
        let printing = match (printing, session.as_mut()) {
            (Some(like), Some(s)) if !s.is_read_only() => s.check_print(like),
            _ => None,
        };
        let cx = Ctx {
            run_id,
            inbox: &inbox,
            events: &events,
            tuning,
            ledger: &ledger,
            file: session
                .as_ref()
                .filter(|s| s.engine() == Engine::Sqlite)
                .and_then(|_| sqlite_file(&spec)),
            txn: &txn,
            trail: Mutex::default(),
            told: Mutex::default(),
            executed: AtomicU64::new(0),
            unreported: AtomicU64::new(0),
            to_end: AtomicBool::new(false),
            undoes: AtomicBool::new(false),
            unfinished: AtomicBool::new(false),
            late_cut: Mutex::default(),
            block_gone: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            printing: Mutex::new(printing),
        };
        let mut settings_changed = false;
        let after = match session.as_mut() {
            Some(s) => {
                // An explain settles its own block, so it leaves the session clean.
                let (mut after, tail) = match &work {
                    Work::Script(sql, limits, confirm, params, manual) => {
                        run_script(s, sql, *limits, *confirm, params, *manual, &cx).await
                    }
                    Work::Explain(request, confirm) => {
                        (run_explain(s, request, *confirm, &cx).await, Tail::Clean)
                    }
                };
                settings_changed = s.settings_changed();
                // A Close or a hangup closes the session next anyway, and core's close
                // drains a write's rows itself so its commit is kept.
                if keeps_session(&after) {
                    // An export or a count runs next on this session, so a read-only cut keeps
                    // it open.
                    let keep = matches!(
                        after,
                        After::Next(Command::Export { .. } | Command::Count { .. })
                    );
                    let run = SettledRun {
                        id: Some(run_id),
                        trail: lock(&cx.trail).clone(),
                        told: std::mem::take(&mut *lock(&cx.told)),
                    };
                    let settled =
                        finish(&mut session, &mut lost_settings, tail, keep, run, &events).await;
                    let settled = match settled {
                        Settled::Kept { finished } => finished,
                        // A waiting Commit is answered with the loss here, since on no session it
                        // could only say that nothing is open.
                        Settled::Gone(gone) => {
                            let (commit, next) = cx.take_commits(after).await;
                            after = next;
                            gone.report(commit, &txn, &events).await;
                            false
                        }
                    };
                    // Before the report below, whose Idle the tab reads as committed.
                    if (!settled || cx.unfinished.load(Ordering::Relaxed))
                        && let Some(s) = session.as_mut()
                    {
                        let state = s.transaction_state();
                        let cut = lock(&cx.late_cut).take();
                        if let Some(stmt) = cut.filter(|_| state == TxnState::Open) {
                            cx.after_stop(stmt, StopNews::Held).await;
                        }
                        after = cx.did_not_finish(state, after).await;
                    }
                    if let Some(s) = session.as_mut() {
                        if began
                            && cx.executed.load(Ordering::Relaxed) == 0
                            && let Err(e) = s.rollback().await
                        {
                            log::warn!("rolling back an unused transaction: {e}");
                        }
                        // Settled now, so a cut or parked statement's state is exact.
                        cx.report(s.transaction_state()).await;
                    }
                    if cx.refused.load(Ordering::Relaxed) {
                        report_end(&mut session, &txn, &events).await;
                    }
                }
                after
            }
            None => After::Idle,
        };
        // A run that executed nothing printed nothing, and one that a Close ends has no listener.
        let asks = cx.executed.load(Ordering::Relaxed) > 0 && keeps_session(&after);
        let printing = lock(&cx.printing).take();
        if let Some(check) = printing.filter(|_| asks) {
            let alike = match session.as_mut() {
                Some(s) => s.printed_alike(check).await,
                None => check.alike().await,
            };
            if !alike {
                let _ = events.send(Event::PrintedOtherwise { run_id }).await;
            }
        }
        if settings_changed {
            // Only a session that switched pays for asking where it now is, once it settled.
            let database = match session.as_mut() {
                Some(s) if keeps_session(&after) => s
                    .current_database()
                    .await
                    .map(|d| database_label(s.engine(), &d)),
                _ => None,
            };
            let _ = events.send(Event::SettingsChanged { database }).await;
        }
        let _ = events.send(Event::RunDone { run_id }).await;
        next = match after {
            After::Idle => idle(&inbox, &mut session, &mut lost_settings, &txn, &events).await,
            After::Next(command) => Some(command),
            After::Hangup => None,
        };
    }
    // Close, or every Runner dropped: the session is closed, never just dropped. No view
    // waits for an answer any more, so a write's failed commit can only be logged.
    if let Some(s) = session.take()
        && let Err(e) = s.close().await
    {
        log::warn!("closing the session: {e}");
    }
}

/// Streams `job` to its file on the open session while watching the inbox, then settles the
/// session as a run would and reports `ExportDone`. A Cancel of this export, or a command that
/// needs the session (kept and returned to run next), cancels it; the export is always awaited.
async fn whole_export(
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    txn: &Mutex<TxnTrack>,
    export_id: u64,
    job: ExportJob,
    (inbox, events): (&Inbox, &Sender<Event>),
) -> After {
    let Some(s) = session.as_mut() else {
        let result = Err(ExportFailed::SessionReopened);
        let _ = events.send(Event::ExportDone { export_id, result }).await;
        return After::Idle;
    };
    let cancel = ExportCancel::new();
    // A lagging view loses progress lines, never the export's end.
    let progress = |p: ExportProgress| {
        let rows = p.rows;
        let _ = events.try_send(Event::ExportProgress { export_id, rows });
    };
    // Boxed so `run`'s own future stays small.
    let export = Box::pin(export_statement(s, job, &cancel, &progress));
    let own =
        |c: &Command| matches!(c, Command::CancelExport { export_id: id } if *id == export_id);
    let (result, mut after) = watch_inbox(export, &cancel, own, inbox, events).await;
    let tail = match &result {
        Err(ExportError::SessionLost(e)) => Tail::lost(e),
        Ok(_) | Err(_) => Tail::Clean,
    };
    // An export is no run, so a late error names none and the tab records none.
    let run = SettledRun::default();
    if let Settled::Gone(gone) = finish(session, lost, tail, false, run, events).await {
        let commit = matches!(after, After::Next(Command::Commit));
        if commit {
            after = After::Idle;
        }
        gone.report(commit, txn, events).await;
    }
    let result = result.map_err(ExportFailed::Export);
    let _ = events.send(Event::ExportDone { export_id, result }).await;
    after
}

/// Counts `job`'s rows on the open session while watching the inbox, then settles the
/// session as a run would and reports `CountDone`; cancelled and resumed as an export is.
async fn whole_count(
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    txn: &Mutex<TxnTrack>,
    count_id: u64,
    job: CountJob,
    (inbox, events): (&Inbox, &Sender<Event>),
) -> After {
    let Some(s) = session.as_mut() else {
        let result = Err(CountFailed::SessionReopened);
        let _ = events.send(Event::CountDone { count_id, result }).await;
        return After::Idle;
    };
    let cancel = ExportCancel::new();
    let progress = |p: ExportProgress| {
        let rows = p.rows;
        let _ = events.try_send(Event::CountProgress { count_id, rows });
    };
    let count = Box::pin(count_statement(s, job, &cancel, &progress));
    let own = |c: &Command| matches!(c, Command::CancelCount { count_id: id } if *id == count_id);
    let (result, mut after) = watch_inbox(count, &cancel, own, inbox, events).await;
    let tail = match &result {
        Err(CountError::SessionLost(e)) => Tail::lost(e),
        Ok(_) | Err(_) => Tail::Clean,
    };
    let run = SettledRun::default();
    if let Settled::Gone(gone) = finish(session, lost, tail, false, run, events).await {
        let commit = matches!(after, After::Next(Command::Commit));
        if commit {
            after = After::Idle;
        }
        gone.report(commit, txn, events).await;
    }
    let result = result.map_err(CountFailed::Count);
    let _ = events.send(Event::CountDone { count_id, result }).await;
    after
}

/// Awaits `job` while reading the inbox. Its own Cancel (`own`) cancels it; a command that
/// needs the session cancels it too and is returned to run next, except a Count or Export,
/// which is refused while the job runs on. The job is always awaited.
async fn watch_inbox<F: Future + Unpin>(
    mut job: F,
    cancel: &ExportCancel,
    own: impl Fn(&Command) -> bool,
    inbox: &Inbox,
    events: &Sender<Event>,
) -> (F::Output, After) {
    loop {
        // Receiving is cancel-safe, so losing the race to the job drops no command.
        match select(&mut job, std::pin::pin!(inbox.recv())).await {
            Either::Left((result, _)) => return (result, After::Idle),
            Either::Right((command, _)) => {
                let after = match command {
                    Ok(c) if own(&c) => {
                        cancel.cancel();
                        continue;
                    }
                    Ok(c @ (Command::Export { .. } | Command::Count { .. })) => {
                        refuse_busy(c, events).await;
                        continue;
                    }
                    Ok(
                        c @ (Command::Run { .. }
                        | Command::Explain { .. }
                        | Command::Close
                        | Command::Commit
                        | Command::Rollback),
                    ) => After::Next(c),
                    Err(_) => After::Hangup,
                    Ok(_) => continue,
                };
                cancel.cancel();
                return (job.await, after);
            }
        }
    }
}

/// The object's HEAD, then its first `PREVIEW_BYTES`, errors as the app shows them.
async fn read_preview(s: &mut Session, key: ObjectKey) -> ObjectAnswer {
    let meta = s
        .stat_object(&key)
        .await
        .map_err(|e| object_error_text(&e))?;
    let chunk = s
        .read_object(&ObjectRead::new(key, PREVIEW_BYTES))
        .await
        .map_err(|e| object_error_text(&e))?;
    Ok((meta.into(), chunk.into()))
}

/// One page of `read`; a key whose kind changed since the read began answers WRONGTYPE, and
/// the read starts once more from the top on the key's new kind before the error stands.
async fn read_value(s: &mut Session, read: KeyRead) -> Result<KeyValuePage, KeyBrowseError> {
    match s.read_key(&read).await {
        Err(KeyBrowseError::Database { code, .. }) if code == "WRONGTYPE" => {
            let mut again = read;
            again.from = ValueCursor::start();
            s.read_key(&again).await
        }
        r => r,
    }
}

/// Answers one stream call on `s`; pending entries are always listed from the group's start.
async fn message_call(s: &mut Session, call: MessageCall) -> MessageAnswer {
    match call {
        MessageCall::Read(read) => s.read_messages(&read).await.map(MessageReply::Page),
        MessageCall::Groups(source) => s.stream_groups(&source).await.map(MessageReply::Groups),
        MessageCall::Pending {
            source,
            group,
            want,
        } => s
            .pending(&source, &group, Position::Start, want)
            .await
            .map(MessageReply::Page),
    }
}

/// Whether the runner goes on with the session after a run, rather than closing it next.
fn keeps_session(after: &After) -> bool {
    matches!(
        after,
        After::Idle
            | After::Next(
                Command::Run { .. }
                    | Command::Explain { .. }
                    | Command::Export { .. }
                    | Command::Count { .. }
                    | Command::Commit
                    | Command::Rollback
            )
    )
}

/// Waits for the next command, or None once every `Runner` is gone. An open session that
/// ends meanwhile (the server closed it, or keepalive found the network gone) is closed and
/// reported as `Disconnected`, so the tab does not show it as connected until the next Run.
async fn idle(
    inbox: &Inbox,
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    txn: &Mutex<TxnTrack>,
    events: &Sender<Event>,
) -> Option<Command> {
    let Some(s) = session.as_ref() else {
        return inbox.recv().await.ok();
    };
    // Dbento ends a session for an earlier stop only when no transaction is open, so none is lost.
    // Read first, since the connection may take a moment longer to read as closed.
    let ended = s.ended_for_stop().map(|e| e.to_string());
    // Scoped so the wait's borrow of the session ends before it is taken.
    let command = if ended.is_some() {
        None
    } else {
        let (recv, closed) = (std::pin::pin!(inbox.recv()), std::pin::pin!(s.closed()));
        match select(recv, closed).await {
            Either::Left((command, _)) => Some(command.ok()),
            Either::Right(_) => None,
        }
    };
    if let Some(command) = command {
        return command;
    }
    let gone = close_session(
        session,
        lost,
        Some(ended.unwrap_or_else(|| LOST.to_owned())),
        SettledRun::default(),
        false,
        events,
    )
    .await;
    // A Commit sent before the tab could hear of the loss is answered with it.
    let next = inbox.try_recv().ok();
    let commit = matches!(next, Some(Command::Commit));
    gone.report(commit, txn, events).await;
    match next.filter(|_| !commit) {
        Some(command) => Some(command),
        None => inbox.recv().await.ok(),
    }
}

/// Opens the session if none is open, reporting `Connected` or `ConnectFailed`; an open
/// session is left alone and reports nothing.
async fn ensure_open(
    (spec, change): (&RunnerSpec, fn(&mut SessionOptions)),
    session: &mut Option<Session>,
    session_gen: &mut u64,
    cancel: &CancelSlot,
    events: &Sender<Event>,
) {
    if session.is_some() {
        return;
    }
    let options = |_: &_| {
        let mut options = SessionOptions::default();
        change(&mut options);
        options
    };
    match open_or_fix(spec, options).await {
        Ok(s) => {
            *session_gen = NEXT_SESSION_GEN.fetch_add(1, Ordering::Relaxed);
            *lock(cancel) = Some(s.cancel_handle());
            let _ = events
                .send(Event::Connected {
                    read_only: s.is_read_only(),
                    level: s.read_only_enforcement(),
                    engine: s.engine(),
                    cancel: s.cancel_handle(),
                    session_gen: *session_gen,
                })
                .await;
            *session = Some(s);
        }
        Err(ConnectFailure {
            message,
            fix,
            retarget,
        }) => {
            let _ = events
                .send(Event::ConnectFailed {
                    message,
                    fix,
                    retarget,
                })
                .await;
        }
    }
}

/// The status bar's words for the database a session moved to: the schema on Postgres,
/// namespace and database on SurrealDB, the database elsewhere.
pub fn database_label(engine: Engine, name: &str) -> String {
    let kind = match engine {
        Engine::Postgres => "schema",
        Engine::Surrealdb => "ns/db",
        Engine::Sqlite
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Redis
        | Engine::Dynamodb
        | Engine::S3
        | Engine::Libsql => "db",
    };
    format!("{kind}: {name}")
}

/// Why a session ends: a cut-short read-only result, or a lost connection.
const CUT_READ_ONLY: &str = "the read-only session closed to end a cut-short result";
const LOST: &str = "the session closed; a transaction not yet committed is lost";
/// Why a Commit or Rollback that raised no error still failed: the state after it is unknown.
const END_UNCONFIRMED: &str = "the session cannot tell whether the transaction ended";
/// Added to a stopped Commit that the server surely rolled back.
const COMMIT_UNDONE: &str = "the transaction was rolled back, so nothing in it was saved";
/// Why a Commit that waited on a write was not sent: the write did not finish.
pub const NOT_COMMITTED: &str = "Commit not sent: the last statement did not finish. Check the transaction, then commit or roll back.";
/// Added to a SQLite commit that failed while another tab's read still held the file.
const READ_HOLDS: &str = "a query in another tab still reads this file, so the transaction is \
                          still open: commit again once that query ends";
/// Why the first run after a reopen that lost the session's settings was refused.
pub const SETTINGS_LOST: &str = "The connection was reopened and this session's USE/SET changes were lost. Run again to continue on the configured database.";

/// Ends a run's use of the session. A cut-short read-only result closes it outright, unless
/// `keep_state` asks to keep the session, when the cut is cancelled and settled; any other
/// run settles, reporting a drain error the `tail` does not [explain](Tail::expects_cancel) or
/// closing the session past the drain cap. `run` is the default for an export or a count. A
/// session it closed is not reported yet: the caller first learns whether a Commit waits.
async fn finish(
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    tail: Tail,
    keep_state: bool,
    mut run: SettledRun,
    events: &Sender<Event>,
) -> Settled {
    let Some(s) = session.as_mut() else {
        return Settled::Kept { finished: false };
    };
    let engine = s.engine();
    // A statement that was only answered was not cut, yet its batch may go on.
    let answered = tail == Tail::Answered;
    // The cancel that ended it is the user's own, so its echo from the close is no news.
    let stopped = s.is_read_only() || tail.expects_cancel(engine);
    // None when the session closed on a write the database never confirmed.
    let reason = match &tail {
        Tail::Lost { reason, .. } => Some(reason.clone().unwrap_or_else(|| LOST.to_owned())),
        Tail::Unconfirmed => None,
        Tail::StoppedAtCap => Some(run.trail.message(engine, &ExecuteError::StoppedAtDrainCap)),
        Tail::Escaped => {
            let e = ExecuteError::ReadOnlyEscaped;
            // A read parked at its cap ended without telling its error. An export or a count,
            // which is no run, shows the error as its own end.
            if run.id.is_some() && !run.told.contains(&e.to_string()) {
                let _ = events.send(late(&mut run, engine, &e, answered)).await;
            }
            Some(e.message_for(engine))
        }
        Tail::Cut { .. } if s.is_read_only() && !keep_state => Some(CUT_READ_ONLY.to_owned()),
        Tail::Clean | Tail::Answered | Tail::Cut { .. } => {
            if matches!(tail, Tail::Cut { .. }) {
                // A read-only cut has nothing to commit, so its rows are cancelled, not drained.
                if s.is_read_only() {
                    s.cancel_handle().cancel();
                }
                if let Some(run_id) = run.id {
                    let _ = events.send(Event::Settling { run_id }).await;
                }
            }
            match s.settle().await {
                Ok(()) => return Settled::Kept { finished: true },
                // Nothing is reported, but a statement that was cut did not finish.
                Err(ExecuteError::Cancelled) if tail.expects_cancel(engine) => {
                    return Settled::Kept {
                        finished: !matches!(tail, Tail::Cut { .. }),
                    };
                }
                Err(ExecuteError::SessionClosed) => Some(LOST.to_owned()),
                // The statement was reported before its drain, so its stop or escape is reported
                // here, in its own words.
                Err(e @ (ExecuteError::StoppedAtDrainCap | ExecuteError::ReadOnlyEscaped)) => {
                    let _ = events.send(late(&mut run, engine, &e, answered)).await;
                    Some(run.trail.message(engine, &e))
                }
                Err(e) if e.write_unconfirmed() && e.closes_session() => {
                    let _ = events.send(late(&mut run, engine, &e, answered)).await;
                    None
                }
                // A session that ended: its own words say why.
                Err(e) if e.closes_session() => {
                    run.told.push(e.to_string());
                    Some(e.message_for(engine))
                }
                Err(e) => {
                    let _ = events.send(late(&mut run, engine, &e, answered)).await;
                    return Settled::Kept { finished: false };
                }
            }
        }
    };
    let mut gone = close_session(session, lost, reason, run, stopped, events).await;
    if let Tail::Lost { kept, .. } = tail {
        gone.kept = gone.kept.or(kept);
    }
    Settled::Gone(gone)
}

/// What came before a settle or a close.
#[derive(Default)]
struct SettledRun {
    /// None when it was no run, such as an export; its errors then name none.
    id: Option<u64>,
    /// Names the statement a late error belongs to.
    trail: RunTrail,
    /// The texts of the errors already shown.
    told: Vec<String>,
}

/// How a run's use of the session ended.
enum Settled {
    /// The session stays; `finished` is false when something failed or a cancel cut it.
    Kept { finished: bool },
    /// The session was closed, which the tab has not heard yet.
    Gone(Gone),
}

/// The report of `e`, met while settling or closing after `run`, which then counts as told.
/// `last` also doubts the write of the last statement executed.
fn late(run: &mut SettledRun, engine: Engine, e: &ExecuteError, last: bool) -> Event {
    run.told.push(e.to_string());
    let unsure = run.trail.unsure(engine, e, last);
    settle_failed(run.id, run.trail.blamed(e), engine, e, unsure)
}

/// A closed session and what is left to say of it.
struct Gone {
    /// Why it closed; None when a write went unconfirmed.
    reason: Option<String>,
    /// What closing it told that nothing had shown before.
    also: Option<String>,
    /// The core's words when some of what its transaction wrote may stand.
    kept: Option<&'static str>,
}

/// Closes the session, whose end `reason` explains (None: a write went unconfirmed). An error that
/// only the close tells, such as an earlier statement's, is recorded against its statement at once;
/// the end itself is left to [`Gone::report`]. `stopped` says that a cancel is no news.
async fn close_session(
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    reason: Option<String>,
    mut run: SettledRun,
    stopped: bool,
    events: &Sender<Event>,
) -> Gone {
    let mut gone = Gone {
        reason,
        also: None,
        kept: None,
    };
    let Some(s) = drop_session(session, lost) else {
        return gone;
    };
    // Asked before the close takes the session: a stop that severed the connection ended as a
    // plain cancel, which says nothing of the block.
    gone.kept = s.lost_block();
    let engine = s.engine();
    let Err(e) = s.close().await else {
        return gone;
    };
    if !close_is_news(&e, &run.told, gone.reason.is_none(), stopped) {
        return gone;
    }
    // What the lost block kept is news of the session: it fails no statement that ran.
    if e.may_keep_writes() {
        gone.learn(&e, &e.to_string(), &run.told);
        return gone;
    }
    let heard = run.told.clone();
    let event = late(&mut run, engine, &e, false);
    if let Event::SettleFailed { message, .. } = &event {
        gone.learn(&e, message, &heard);
    }
    let _ = events.send(event).await;
    gone
}

/// Whether `e`, a close's answer, says something the user has not read: `told` are the errors
/// already shown, `unconfirmed` that a write's unknown end was, and `stopped` that the user's own
/// stop explains a cancel.
fn close_is_news(e: &ExecuteError, told: &[String], unconfirmed: bool, stopped: bool) -> bool {
    let cancel = matches!(e, ExecuteError::Cancelled | ExecuteError::Timeout);
    if matches!(e, ExecuteError::SessionClosed) || (stopped && cancel) {
        return false;
    }
    if matches!(e, ExecuteError::WriteUnconfirmed) {
        return !unconfirmed;
    }
    !told.contains(&e.to_string())
}

impl Gone {
    /// Takes in `e`, the news a close told as `message`, after the errors in `heard`.
    fn learn(&mut self, e: &ExecuteError, message: &str, heard: &[String]) {
        // An escape says itself why the session closed and what to check, so it is the reason,
        // unless an earlier write nobody confirmed must stay told.
        if matches!(e, ExecuteError::ReadOnlyEscaped) && self.reason.is_some() {
            self.reason = Some(message.to_owned());
            return;
        }
        self.also = if matches!(e, ExecuteError::WriteUnconfirmed) {
            // The report's own words tell the doubt.
            None
        } else if let ExecuteError::AnswerLost { reason, .. } = e {
            // Its own text may doubt a later write as well, which the report's words then do too.
            Some(reason.clone())
        } else {
            // It may repeat how the session ended before it adds the earlier failure.
            let heard = heard.iter().find_map(|t| message.strip_prefix(t.as_str()));
            let rest = heard.map(|rest| rest.trim_start_matches("; ").to_owned());
            Some(rest.unwrap_or_else(|| message.to_owned()))
        };
        // A read-only refusal tells its own doubt, and so does an error that names the write in
        // doubt; why the session closed stays true beside them.
        let tells_doubt = matches!(
            e,
            ExecuteError::ReadOnlyViolation { .. }
                | ExecuteError::AnswerLost {
                    doubt_told: true,
                    ..
                }
        );
        if e.write_unconfirmed() && !tells_doubt {
            self.reason = None;
        }
    }

    /// Tells the tab that the session is gone and what that did to its transaction. `commit` says
    /// that a Commit waits: it fails with the same notice, before the report that no transaction is
    /// open, which the tab would read as its success. Arms one refused run for a lost block.
    async fn report(self, commit: bool, txn: &Mutex<TxnTrack>, events: &Sender<Event>) {
        let unconfirmed = self.reason.is_none();
        // With a block open only a statement that may have committed it goes unconfirmed, so the
        // block is never reported rolled back.
        let (open, statements) = if unconfirmed {
            (lock(txn).unconfirmed(), None)
        } else {
            let statements = lock(txn).lost(self.kept);
            (statements.is_some(), statements)
        };
        let why = self.reason.unwrap_or_else(|| {
            let text = if open {
                COMMIT_UNCONFIRMED
            } else {
                WRITE_UNCONFIRMED
            };
            text.to_owned()
        });
        let reason = also(why, self.also);
        let mut notice = reason.clone();
        let _ = events.send(Event::Disconnected { reason }).await;
        if let Some(statements) = statements {
            let kept = self.kept;
            notice = lost_text(statements, kept);
            let lost = Event::TransactionLost { statements, kept };
            let _ = events.send(lost).await;
        }
        if commit || (unconfirmed && open) {
            let failed = Event::TransactionFailed {
                message: notice,
                unknown: unconfirmed,
            };
            let _ = events.send(failed).await;
        }
        if commit || open {
            let _ = events.send(IDLE).await;
        }
    }
}

/// `text`, then what closing the session told as well.
fn also(text: String, more: Option<String>) -> String {
    match more {
        Some(more) => format!("{} Closing it also reported: {more}", sentence(text)),
        None => text,
    }
}

fn sentence(mut text: String) -> String {
    if !text.ends_with('.') {
        text.push('.');
    }
    text
}

/// The report of `e`, met while settling what statement `stmt` of run `run_id` left owed; the
/// tab's history then no longer shows that statement as fine. `unsure` is the error's text when
/// it leaves the statement's write in doubt.
fn settle_failed(
    run_id: Option<u64>,
    stmt: Option<usize>,
    engine: Engine,
    e: &ExecuteError,
    unsure: Option<String>,
) -> Event {
    let message = if matches!(e, ExecuteError::WriteUnconfirmed) {
        WRITE_UNCONFIRMED.to_owned()
    } else {
        let unsure = unsure.map(|text| e.with_code(text));
        unsure.unwrap_or_else(|| e.message_for(engine))
    };
    Event::SettleFailed {
        run_id,
        stmt,
        message,
    }
}

/// `message` about a transaction that may or may not have been committed.
fn commit_unconfirmed(message: String) -> Event {
    Event::TransactionFailed {
        message,
        unknown: true,
    }
}

/// The report that no transaction is open.
const IDLE: Event = Event::Transaction {
    state: TxnState::Idle,
    statements: 0,
    since: None,
};

/// Commits or rolls back the session's transaction and always reports the state after.
/// A COMMIT whose connection broke closes the session, since its fate is unknown; Rollback
/// with nothing open is no failure, Commit with nothing open is.
async fn end_transaction(
    spec: &RunnerSpec,
    session: &mut Option<Session>,
    lost: &mut LostSettings,
    txn: &Mutex<TxnTrack>,
    commit: bool,
    events: &Sender<Event>,
) {
    // Reads in other tabs that still held the file when the wait for them ran out.
    let mut held = 0;
    let mut before = SettledRun::default();
    let result = match session.as_mut() {
        None if commit => Err(TxnError::NotOpen),
        None => Ok(()),
        Some(s) if commit => {
            // Other tabs' parked reads of the same file hold the lock the commit needs.
            if s.engine() == Engine::Sqlite
                && let Some(file) = sqlite_file(spec)
            {
                held = parks::release(&file, crate::tab_model::RELEASE_WAIT).await;
            }
            s.commit().await
        }
        Some(s) => s.rollback().await,
    };
    let mut failed = match result {
        Ok(()) => None,
        Err(TxnError::NotOpen) if !commit => None,
        Err(TxnError::NotOpen) => Some((NOTHING_OPEN.to_owned(), false)),
        Err(TxnError::CommitUnknown(e)) => {
            before.told.push(e.to_string());
            Some((format!("{COMMIT_UNKNOWN} ({e})"), true))
        }
        // Only a block that is truly still open gets the hint, so it never claims otherwise.
        Err(e)
            if held > 0
                && session
                    .as_mut()
                    .is_some_and(|s| s.transaction_state() == TxnState::Open) =>
        {
            Some((format!("{e}; {READ_HOLDS}"), false))
        }
        // Only the server's own answer gives a stop here, and it rolls the transaction back.
        Err(TxnError::Session(e))
            if commit
                && session
                    .as_ref()
                    .is_some_and(|s| e.undone_write(s.engine(), "COMMIT").is_some()) =>
        {
            Some((format!("{e}; {COMMIT_UNDONE}"), false))
        }
        Err(e) => Some((e.to_string(), false)),
    };
    // An end the engine cannot confirm is not an end: the tab's waiter is failed rather than
    // left pending on a report that would only repeat the open one.
    let confirmed = session.as_mut().is_none_or(|s| {
        matches!(
            s.transaction_state(),
            TxnState::Idle | TxnState::Open | TxnState::Failed
        )
    });
    if failed.is_none() && !confirmed {
        failed = Some((END_UNCONFIRMED.to_owned(), false));
    }
    if let Some((message, unknown)) = failed {
        let _ = events
            .send(Event::TransactionFailed { message, unknown })
            .await;
        if unknown {
            // Not a lost transaction: the tab was already told its fate is unknown.
            let gone = close_session(session, lost, None, before, false, events).await;
            let reason = also(COMMIT_UNKNOWN.to_owned(), gone.also);
            let _ = events.send(Event::Disconnected { reason }).await;
        }
    }
    report_end(session, txn, events).await;
}

/// The state after a Commit or Rollback was answered, sent whether or not it changed.
async fn report_end(session: &mut Option<Session>, txn: &Mutex<TxnTrack>, events: &Sender<Event>) {
    let state = session
        .as_mut()
        .map_or(TxnState::Idle, Session::transaction_state);
    let r = lock(txn).ended(state, SystemTime::now());
    let _ = events
        .send(Event::Transaction {
            state: r.state,
            statements: r.statements,
            since: r.since,
        })
        .await;
}

/// The runner's own memory, of its transaction or a run's trail; a panic while it was held
/// cannot leave it half-written, so a poisoned lock is taken as is.
fn lock<T>(memory: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    memory.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the runner notes as it drops a session.
#[derive(Default)]
struct LostSettings {
    /// The session carried USE/SET changes that a reopen would lose.
    lost: bool,
    /// Emptied with the session, so the view never fires the handle of one that is gone.
    cancel: CancelSlot,
}

impl Drop for LostSettings {
    fn drop(&mut self) {
        lock(&self.cancel).take();
    }
}

/// Takes a session the runner will reopen later, marking `lost` if it carried USE/SET changes.
fn drop_session(session: &mut Option<Session>, lost: &mut LostSettings) -> Option<Session> {
    let s = session.take();
    lock(&lost.cancel).take();
    lost.lost |= s.as_ref().is_some_and(Session::settings_changed);
    s
}

/// Resolves the secret off the async threads (a keychain call can block) and connects. A
/// connect that failed without a secret names where to supply one, as `dbento run` does.
/// `options` picks the session's overrides from the resolved connection.
pub(crate) async fn open(
    spec: &RunnerSpec,
    options: impl FnOnce(&ConnectionConfig) -> SessionOptions + Send,
) -> Result<Session, String> {
    open_or_fix(spec, options).await.map_err(|f| f.message)
}

/// `open`, whose failure also carries `fix_hint`'s fix for the typed error behind it.
async fn open_or_fix(
    spec: &RunnerSpec,
    options: impl FnOnce(&ConnectionConfig) -> SessionOptions + Send,
) -> Result<Session, ConnectFailure> {
    let Resolved {
        conn,
        secret,
        ca,
        key_passphrase,
        ssh_secrets,
        proxy_secret,
        hint,
    } = resolve_or_fix(spec).await?;
    let options = shared_options(
        spec,
        options(&conn),
        ca,
        key_passphrase,
        proxy_secret,
        ssh_secrets,
    );
    // An unknown host key waits on the app's one question for that server, then retries once.
    let attempt = || connect(&spec.workspace, &conn, secret.clone(), options.clone());
    let unknown = |e: &ConnectError| unknown_key(&spec.connection, e);
    with_trust(&spec.ssh.gate, unknown, attempt)
        .await
        .map_err(|g| match g {
            Gated::Failed(e) => {
                let fix = fix_hint(ConnectCause::Connect(&e))
                    .or_else(|| link::proxy_hint(conn.secret_owner(), &e))
                    .or_else(|| ssh_hint(&spec.connection, &e, &spec.ssh));
                // An SSH or proxy failure's own fix comes first; the database-secret hint
                // would mislead.
                let message = match &hint {
                    Some(h) if !ssh::is_ssh_failure(&e) && !link::is_proxy_failure(&e) => {
                        format!("{e}\nhint: {h}")
                    }
                    Some(_) | None => e.to_string(),
                };
                ConnectFailure::new(message, fix)
            }
            Gated::NotTrusted { host, port, answer } => {
                not_trusted(&spec.connection, &host, port, answer)
            }
        })
}

/// `base` with what every session on the spec's connection carries: the released CA, the
/// file's trust, the client key's passphrase, the proxy password and the SSH settings.
pub(crate) fn shared_options(
    spec: &RunnerSpec,
    base: SessionOptions,
    ca: Option<CaPem>,
    key_passphrase: Option<Secret>,
    proxy_secret: Option<Secret>,
    ssh_secrets: SshSecrets,
) -> SessionOptions {
    let mut options = base;
    options.ca = ca;
    options.untrusted_file = spec.untrusted_file;
    options.key_passphrase = key_passphrase;
    options.proxy_secret = proxy_secret;
    spec.ssh.apply_shared(&mut options, ssh_secrets);
    options
}

/// A connection with the secrets a session on it needs.
pub(crate) struct Resolved {
    pub(crate) conn: ConnectionConfig,
    pub(crate) secret: Option<Secret>,
    /// The `tls_ca` bytes `secret` was released with; every connect sending it carries these.
    pub(crate) ca: Option<CaPem>,
    pub(crate) key_passphrase: Option<Secret>,
    /// The SSH password and key passphrase; empty without an ssh table.
    pub(crate) ssh_secrets: SshSecrets,
    /// The proxy password; None without a proxy user or a stored one.
    pub(crate) proxy_secret: Option<Secret>,
    /// Where a missing secret would come from; `None` when one was found.
    pub(crate) hint: Option<String>,
}

/// The spec's connection, its secret, its client key's passphrase and, when there is no
/// secret, a hint on where one would come from. The keychain lookups run on the blocking pool.
pub(crate) async fn resolve(spec: &RunnerSpec) -> Result<Resolved, String> {
    resolve_or_fix(spec).await.map_err(|f| f.message)
}

/// `resolve`, whose failure also carries `secret_failure`'s fix for an unreadable secret.
async fn resolve_or_fix(spec: &RunnerSpec) -> Result<Resolved, ConnectFailure> {
    let plain = |message: String| ConnectFailure::new(message, None);
    let (ws, store, env, name, ssh) = (
        Arc::clone(&spec.workspace),
        Arc::clone(&spec.store),
        Arc::clone(&spec.env),
        spec.connection.clone(),
        spec.ssh.clone(),
    );
    tokio::task::spawn_blocking(move || {
        let conn = ws
            .connection(&name)
            .ok_or_else(|| plain(format!("no connection `{name}` in dbento.toml")))?;
        let secret_failure = |e: SecretError| ssh::failure_for(&e, &ws, &conn, &ssh, &|v| env(v));
        let Released { secret, ca, .. } =
            release_secret(&ws, &conn, &*store, &|v| env(v), &*ssh.env_targets)
                .map_err(secret_failure)?;
        let key_passphrase =
            resolve_key_passphrase(&ws, &conn, &*store, &|v| env(v)).map_err(secret_failure)?;
        let ssh_secrets =
            ssh::ssh_secrets_or(&ws, &conn, &ssh, &*store, &|v| env(v), &secret_failure)?;
        let proxy_secret = proxy_secret_for(&ws, &conn, &*store, &|v| env(v), &*ssh.env_targets)
            .map_err(secret_failure)?;
        let hint = match secret {
            None => secret_hint_for(&ws, &conn, &*store, HintAudience::App),
            Some(_) => None,
        };
        Ok(Resolved {
            conn: conn.into_owned(),
            secret,
            ca,
            key_passphrase,
            ssh_secrets,
            proxy_secret,
            hint,
        })
    })
    .await
    .map_err(|_| plain("the secret lookup stopped".to_owned()))?
}

/// The registry key of the SQLite file `spec`'s connection opens; None for Postgres.
pub(crate) fn sqlite_file(spec: &RunnerSpec) -> Option<PathBuf> {
    let conn = spec.workspace.connection(&spec.connection)?;
    Some(parks::file_key(conn.sqlite_path()?))
}

/// What a `Run` or an `Explain` asks of the session, and whether its writes are confirmed.
enum Work {
    /// The script, its limits, whether writes are confirmed, its values, and Manual mode.
    Script(String, AppLimits, bool, ParamValues, bool),
    Explain(ExplainRequest, bool),
}

/// What ended a script: nothing, a command that must run next, or the view going away.
enum After {
    Idle,
    Next(Command),
    Hangup,
}

/// How the last statement a script executed left the session.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tail {
    Clean,
    /// It ran to its end though this run's Stop came: nothing was cut, and the cancel fired
    /// with the Stop may still wait for the settle.
    Answered,
    /// It ended truncated or stopped, so rows may be left unread. `quiet` when a cancel that
    /// ends its drain is no news: it only read, or it is already shown as stopped.
    Cut {
        quiet: bool,
    },
    /// The connection is gone. `reason` is the error's own text, None when it only says that the
    /// session is closed; `kept` what the core says of a lost transaction that may have
    /// left writes behind.
    Lost {
        reason: Option<String>,
        kept: Option<&'static str>,
    },
    /// The connection is gone, and a statement that may have saved changes went unconfirmed.
    Unconfirmed,
    /// The connection was dropped to stop a write that outlasted the drain cap.
    StoppedAtCap,
    /// The statement ended the read-only transaction it ran in, so the session was closed.
    Escaped,
}

impl Tail {
    /// The tail `end` leaves after a statement that `writes`, or None when it leaves the
    /// previous one standing.
    fn of(end: &StatementEnd, writes: Writes) -> Option<Tail> {
        match end {
            StatementEnd::Stopped {
                reason: StopReason::User | StopReason::NewRun | StopReason::Closed,
                ..
            } => Some(Tail::Cut { quiet: true }),
            // Shown as fine up to its cap, so a cancel that undoes the write must be told.
            StatementEnd::Truncated(_) | StatementEnd::Stopped { .. } => Some(Tail::Cut {
                quiet: writes == Writes::No,
            }),
            StatementEnd::Failed(ExecuteError::StoppedAtDrainCap) => Some(Tail::StoppedAtCap),
            StatementEnd::Failed(e) if e.closes_session() => Some(Tail::lost(e)),
            StatementEnd::Complete(_) | StatementEnd::Failed(_) | StatementEnd::Planned => {
                Some(Tail::Clean)
            }
            StatementEnd::Skipped => None,
        }
    }

    /// Whether a settle that answers `Cancelled` on `engine` is only the user's Stop landing
    /// late, and so no failure to report.
    fn expects_cancel(&self, engine: Engine) -> bool {
        match self {
            // A SQL Server batch goes on past its first result, so a later part was stopped.
            Tail::Answered => engine != Engine::Mssql,
            // SurrealDB sends several statements as one unit, so the cancel may have stopped a
            // later one while the capped write was saved.
            Tail::Cut { quiet } => *quiet || engine == Engine::Surrealdb,
            Tail::Clean
            | Tail::Lost { .. }
            | Tail::Unconfirmed
            | Tail::StoppedAtCap
            | Tail::Escaped => false,
        }
    }

    /// The tail of a session that `e` ended.
    fn lost(e: &ExecuteError) -> Tail {
        if matches!(e, ExecuteError::ReadOnlyEscaped) {
            Tail::Escaped
        } else if e.write_unconfirmed() {
            Tail::Unconfirmed
        } else if matches!(e, ExecuteError::StoppedAtDrainCap) {
            // Its text depends on the engine, which `finish` knows.
            Tail::StoppedAtCap
        } else {
            Tail::Lost {
                reason: (!matches!(e, ExecuteError::SessionClosed)).then(|| e.to_string()),
                kept: e.lost_block(),
            }
        }
    }
}

/// How `Executing` tells a statement of `class`. Some engines call a COMMIT a read, yet one that
/// is cut may still commit.
fn cut_writes(engine: Engine, sql: &str, class: &Classification) -> Writes {
    if class.writes == Writes::No && class.may_commit(engine, sql) {
        return Writes::Yes;
    }
    class.writes
}

/// One run's view of the runner's channels.
struct Ctx<'a> {
    run_id: u64,
    inbox: &'a Inbox,
    events: &'a Sender<Event>,
    tuning: RunnerTuning,
    /// What every open result holds, and the cap that ends an automatic completion.
    ledger: &'a ResultLedger,
    /// The SQLite file the session reads, where its parked reads register; None on Postgres.
    file: Option<PathBuf>,
    /// The last transaction state reported, shared with the runner's loop.
    txn: &'a Mutex<TxnTrack>,
    /// Which statements this run executed and cut, to name the one a late error belongs to.
    trail: Mutex<RunTrail>,
    /// The texts of the errors this run has shown, so closing its session tells none twice.
    told: Mutex<Vec<String>>,
    /// Statements of this run that reached `Executing`.
    executed: AtomicU64,
    /// Statements executed since the last report was weighed.
    unreported: AtomicU64,
    /// The last statement executed is one a Commit waits for (see [`Plan::to_end`]).
    to_end: AtomicBool,
    /// An open transaction gone after the last statement executed failed was surely undone.
    undoes: AtomicBool,
    /// The last statement executed failed, so the run's end looks once more for a lost block.
    unfinished: AtomicBool,
    /// The statement that a late Stop ended, whose block may survive the settle.
    late_cut: Mutex<Option<usize>>,
    /// This run already said that a failure took the open transaction.
    block_gone: AtomicBool,
    /// A Commit of this run was refused, so the state is reported even when unchanged.
    refused: AtomicBool,
    /// The look at the settings the run's rows print under, until it is told.
    printing: Mutex<Option<PrintCheck>>,
}

impl Ctx<'_> {
    /// Sends `event`; false once the view has gone away.
    async fn send(&self, event: Event) -> bool {
        self.events.send(event).await.is_ok()
    }

    /// Tells the tab the `news` of statement `stmt` after a Stop.
    async fn after_stop(&self, stmt: usize, news: StopNews) -> bool {
        let run_id = self.run_id;
        self.send(Event::AfterStop { run_id, stmt, news }).await
    }

    /// Whether `command` is this run's Stop.
    fn stops(&self, command: &Command) -> bool {
        matches!(command, Command::Stop { run_id } if *run_id == self.run_id)
    }

    /// Whether `command` is a Pull of this run.
    fn pulls(&self, command: &Command) -> bool {
        matches!(command, Command::Pull { run_id } if *run_id == self.run_id)
    }

    /// Counts statement `stmt`, whose text is `sql` and which began executing.
    /// `can_persist` as `Event::Executing` tells it.
    fn executing(&self, stmt: usize, sql: &str, can_persist: bool) {
        let mut trail = lock(&self.trail);
        trail.executed(stmt);
        if can_persist {
            trail.wrote(stmt, sql);
        }
        drop(trail);
        self.executed.fetch_add(1, Ordering::Relaxed);
        self.unreported.fetch_add(1, Ordering::Relaxed);
        lock(self.txn).executing();
    }

    /// Weighs `state` with the statements executed since the last call and tells the tab
    /// when it changed.
    async fn report(&self, state: TxnState) {
        let executed = self.unreported.swap(0, Ordering::Relaxed);
        let next = lock(self.txn).observe(state, executed, SystemTime::now());
        if let Some(r) = next {
            self.send(Event::Transaction {
                state: r.state,
                statements: r.statements,
                since: r.since,
            })
            .await;
        }
    }

    /// Reads the queued commands without waiting. A new Run or Explain, a Commit or Rollback, a
    /// Close or this run's Stop, read after a prepare as before one, abandons the prepared
    /// statement unsent; the tab has already recorded it as replaced. A Count or Export is
    /// refused, a closed inbox hangs up, and other commands are dropped.
    async fn interrupted(&self) -> Option<After> {
        loop {
            match self.inbox.try_recv() {
                Ok(
                    command @ (Command::Run { .. }
                    | Command::Explain { .. }
                    | Command::Close
                    | Command::Commit
                    | Command::Rollback),
                ) => return Some(After::Next(command)),
                Ok(Command::Stop { run_id }) if run_id == self.run_id => return Some(After::Idle),
                Ok(command @ (Command::Export { .. } | Command::Count { .. })) => {
                    refuse_busy(command, self.events).await;
                }
                Err(TryRecvError::Closed) => return Some(After::Hangup),
                Err(TryRecvError::Empty) => return None,
                Ok(_) => {}
            }
        }
    }

    /// Takes the Commits waiting in `next` and the inbox; returns whether there was one, and what
    /// runs next instead.
    async fn take_commits(&self, mut next: After) -> (bool, After) {
        let mut commit = false;
        loop {
            match next {
                After::Next(Command::Commit) => commit = true,
                // This run's own Stop reads as Idle too: it is spent, so the reading goes on.
                After::Idle => {}
                After::Next(_) | After::Hangup => return (commit, next),
            }
            let Some(queued) = self.interrupted().await else {
                return (commit, After::Idle);
            };
            next = queued;
        }
    }

    /// After the last statement executed did not finish and left the transaction in `state`: says
    /// what became of an open one, refuses a waiting Commit, since the user agreed to commit that
    /// statement's work too, and only then reports, as the tab reads Idle as its Commit's success.
    /// Returns what runs next: `next`, or else what is queued.
    async fn did_not_finish(&self, state: TxnState, mut next: After) -> After {
        self.unfinished.store(true, Ordering::Relaxed);
        let gone = state == TxnState::Idle && lock(self.txn).holds_block();
        if gone || self.to_end.load(Ordering::Relaxed) {
            let commit;
            (commit, next) = self.take_commits(next).await;
            let said = self.block_gone.fetch_or(gone, Ordering::Relaxed);
            // A waiting Rollback wants the block gone, so its loss is no news.
            let news = gone && !matches!(next, After::Next(Command::Rollback));
            let unsure = (gone || said) && !self.undoes.load(Ordering::Relaxed);
            // The tab shows the last word, so a late Commit repeats what became of the block.
            let message = if state != TxnState::Idle {
                NOT_COMMITTED
            } else if unsure {
                TXN_UNSURE
            } else if gone || said {
                TXN_UNDONE
            } else {
                NOTHING_OPEN
            };
            if commit || news {
                self.send(Event::TransactionFailed {
                    message: message.to_owned(),
                    unknown: message == TXN_UNSURE,
                })
                .await;
            }
            if commit {
                self.refused.store(true, Ordering::Relaxed);
            }
        }
        self.report(state).await;
        next
    }

    /// Waits for a `Pull` or `Stop` of this run, a `Run`, an `Explain` or a `Close`, skipping anything
    /// else; None once the inbox closes.
    async fn wait_pull(&self) -> Option<Command> {
        self.wait_for(|c| matches!(c, Command::Pull { .. })).await
    }

    /// [`wait_pull`](Self::wait_pull) for a `Fetch` in place of a `Pull`.
    async fn wait_fetch(&self) -> Option<Command> {
        self.wait_for(|c| matches!(c, Command::Fetch { .. })).await
    }

    /// Waits for a command of this run that `wanted` accepts or a `Stop` of it, or for any
    /// `Run`, `Explain`, `Export`, `Count`, `Commit`, `Rollback` or `Close`; every other
    /// command is dropped.
    async fn wait_for(&self, wanted: impl Fn(&Command) -> bool) -> Option<Command> {
        loop {
            let c = self.inbox.recv().await.ok()?;
            match &c {
                Command::Run { .. }
                | Command::Explain { .. }
                | Command::Export { .. }
                | Command::Count { .. }
                | Command::Close
                | Command::Commit
                | Command::Rollback => return Some(c),
                Command::Stop { run_id } if *run_id == self.run_id => return Some(c),
                Command::Pull { run_id } | Command::Fetch { run_id, .. }
                    if *run_id == self.run_id && wanted(&c) =>
                {
                    return Some(c);
                }
                Command::Confirm { .. }
                | Command::ConfirmAll { .. }
                | Command::Skip { .. }
                | Command::Pull { .. }
                | Command::Fetch { .. }
                | Command::Stop { .. }
                | Command::Connect
                | Command::Target { .. }
                | Command::SourceColumns { .. }
                | Command::ReadKey { .. }
                | Command::Messages { .. }
                | Command::ReadObject { .. }
                | Command::CancelExport { .. }
                | Command::CancelCount { .. } => {}
            }
        }
    }
}

/// Whether a statement starting in `state` runs inside a transaction block: a failed block is
/// still one, while an engine that tracks no state is not.
fn in_block(state: TxnState) -> bool {
    matches!(state, TxnState::Open | TxnState::Failed)
}

/// Runs the statements of `sql` in order, as `dbento run` does: any error ends the script.
/// On a writable session an unguarded write waits for `Confirm` or `Skip`. Earlier
/// statements stream to their end; the last one parks and is pulled on demand. Also reports
/// how the last statement executed left the session.
async fn run_script(
    session: &mut Session,
    sql: &str,
    limits: AppLimits,
    confirm_writes: bool,
    params: &ParamValues,
    manual: bool,
    cx: &Ctx<'_>,
) -> (After, Tail) {
    // A read-only session never asks: the engine refuses the write itself.
    let read_only = session.is_read_only();
    let ask = !read_only;
    let run_id = cx.run_id;
    let engine = session.engine();
    let tell = |stmt, end, elapsed| {
        if let StatementEnd::Failed(e) = &end {
            lock(&cx.told).push(e.to_string());
        }
        cx.send(Event::StatementDone {
            run_id,
            stmt,
            end,
            elapsed,
        })
    };
    // A cut statement still owes its drain, so the trail remembers it before the tab hears.
    let done = |stmt, end, elapsed| {
        if matches!(
            end,
            StatementEnd::Truncated(_) | StatementEnd::Stopped { .. }
        ) {
            lock(&cx.trail).cut(stmt);
        }
        tell(stmt, end, elapsed)
    };
    // Values that do not fit the script (one missing, one unused) end the run before any
    // statement starts, as statement 0's failure.
    let mut script = match session.script_with(sql, params) {
        Ok(script) => script,
        Err(e) => {
            let reason = e.to_string();
            done(
                0,
                StatementEnd::Failed(ExecuteError::Unsupported { reason }),
                Duration::ZERO,
            )
            .await;
            return (After::Idle, Tail::Clean);
        }
    };
    let mut core_limits = Limits::default();
    core_limits.max_rows = limits.max_rows;
    let mut stmt = 0;
    let mut tail = Tail::Clean;
    // Whether the statement just run was the last; a read-only last cut closes, not drains.
    let mut was_last = false;
    // Run all answers the confirm-writes question for the rest of this script only.
    let mut prod_ok = false;
    loop {
        // A new Run or Explain, a Close or this run's Stop sent mid-script abandons the
        // statements not yet begun.
        if let Some(after) = cx.interrupted().await {
            return (after, tail);
        }
        // Core drains a cut leftover in its next prepare, so the drain is announced first and,
        // once over, leaves only its error for `finish` to settle and report.
        let owed = matches!(tail, Tail::Cut { .. });
        if owed && !(read_only && was_last) {
            cx.send(Event::Settling { run_id }).await;
            tail = Tail::Clean;
        }
        // The clock starts after preparing, as in `dbento run`, so a prepare error takes none.
        let mut pending = match script.next().await {
            None => return (After::Idle, tail),
            // Preparing settles what ran before, so the error may be an earlier statement's; the
            // next one never ran then and is not blamed.
            Some(Err(e)) => {
                let trail = lock(&cx.trail).clone();
                let owner = trail.owns(engine, &e, script.failed_settling());
                if let Some(earlier) = owner {
                    lock(&cx.told).push(e.to_string());
                    let unsure = earlier.and_then(|n| trail.unsure_late(n, engine, &e));
                    cx.send(settle_failed(Some(run_id), earlier, engine, &e, unsure))
                        .await;
                }
                let end = StatementEnd::Failed(e);
                tail = Tail::of(&end, Writes::No).unwrap_or(tail);
                if owner.is_none() {
                    done(stmt, end, Duration::ZERO).await;
                } else {
                    cx.unfinished.store(true, Ordering::Relaxed);
                }
                return (After::Idle, tail);
            }
            // Core settles any earlier leftover before it prepares, so nothing is left to drain.
            Some(Ok(p)) => {
                tail = Tail::Clean;
                p
            }
        };
        // The prepare's settle may spend a Stop's cancel; its Stop is already queued, so it is
        // read here, before the statement asks or executes.
        if let Some(after) = cx.interrupted().await {
            pending.skip();
            return (after, tail);
        }
        // In Manual mode, once the script has ended the transaction, no later statement may
        // run outside it: the run stops here, before any prompt asks about the statement.
        let over = manual && pending.transaction_state() == TxnState::Idle;
        // The block ended under a cut statement, whose late failure only the run's settle tells.
        // The report waits for it, since the tab reads Idle as a transaction that ended well.
        if over && owed {
            pending.skip();
            cx.send(Event::TransactionEnded { run_id, stmt }).await;
            return (After::Idle, tail);
        }
        // A cut statement's own end reported nothing; the prepare has settled it, so the tab
        // learns of its block before this statement runs. With none executed there is no news.
        if cx.unreported.load(Ordering::Relaxed) > 0 {
            cx.report(pending.transaction_state()).await;
        }
        if over {
            pending.skip();
            cx.send(Event::TransactionEnded { run_id, stmt }).await;
            return (After::Idle, tail);
        }
        let text = pending.sql().to_owned();
        let kinds = pending.classification().unguarded.clone();
        let write = if confirm_writes {
            write_question(engine, &text, pending.classification())
        } else {
            None
        };
        // A statement that commits the open block implicitly asks whatever Run all said, since
        // the block's earlier statements would commit with it.
        let open = in_block(pending.transaction_state());
        let commits_open = (pending.classification().implicit_commit && open)
            .then(|| lock(cx.txn).open_statements())
            .filter(|n| *n > 0);
        if ask && (!kinds.is_empty() || (write.is_some() && !prod_ok) || commits_open.is_some()) {
            cx.send(Event::NeedsConfirm {
                run_id,
                stmt,
                sql: text.clone(),
                kinds,
                analyze: false,
                write,
                commits_open,
            })
            .await;
            match answer(cx.inbox, cx.events, run_id, stmt).await {
                Answer::Run => {}
                Answer::RunAll => prod_ok = true,
                Answer::Skip => {
                    pending.skip();
                    done(stmt, StatementEnd::Skipped, Duration::ZERO).await;
                    stmt += 1;
                    continue;
                }
                Answer::Stop => {
                    pending.skip();
                    done(stmt, StatementEnd::Skipped, Duration::ZERO).await;
                    return (After::Idle, tail);
                }
                Answer::Interrupt(command) => return (After::Next(command), tail),
                Answer::Hangup => return (After::Hangup, tail),
            }
        }
        // Known before executing: only the last statement's stream may park.
        let last = pending.is_last().await;
        was_last = last;
        // A capped last read stays open at its cap for a Fetch. Otherwise only a read-only
        // session's last result may end by closing: any other leftover is drained, so a later
        // statement can run and a cut-short write still commits.
        let park =
            last && pending.classification().writes == Writes::No && limits.max_rows.is_some();
        core_limits.on_truncate = if park {
            OnTruncate::Park
        } else if read_only && last {
            OnTruncate::Close
        } else {
            OnTruncate::Drain
        };
        let writes = pending.classification().writes;
        let class = pending.classification();
        let told = cut_writes(engine, &text, class);
        let can_persist = pending.can_persist();
        let undoes = class.failure_undid_block(engine, &text);
        cx.undoes.store(undoes, Ordering::Relaxed);
        // Until its columns say otherwise.
        cx.to_end.store(writes != Writes::No, Ordering::Relaxed);
        let gated = writes == Writes::No && !open;
        // A last read that may pause registers for a commit's release, capped or not; an
        // unlimited read inside an open transaction does not, since the transaction holds the lock.
        let registers = last && writes == Writes::No && (park || gated);
        let started = Instant::now(); // the wait for an answer is not statement time
        cx.send(Event::Executing {
            run_id,
            stmt,
            sql: text.clone(),
            writes: told,
            can_persist,
        })
        .await;
        cx.executing(stmt, &text, can_persist);
        // Declared before the stream so it drops after it on every exit.
        let parked = cx.file.clone().filter(|_| registers).map(Parked::hold);
        let state = pending.transaction_state();
        let mut stream = match pending.execute(core_limits).await {
            Ok(s) => s,
            Err(e) => {
                let end = StatementEnd::Failed(e);
                tail = Tail::of(&end, writes).unwrap_or(tail);
                done(stmt, end, started.elapsed()).await;
                if let Some(note) = unasked_note(engine, writes, script.uncounted(), read_only) {
                    cx.send(Event::Unasked { run_id, note }).await;
                }
                let state = script.transaction_state();
                return (cx.did_not_finish(state, After::Idle).await, tail);
            }
        };
        // Told before the rows, so nobody edits rows that may park for long and then take no save.
        let otherwise = lock(&cx.printing).take_if(|check| check.differs());
        let steady = lock(&cx.printing).as_ref().is_some_and(PrintCheck::steady);
        if otherwise.is_some() {
            cx.send(Event::PrintedOtherwise { run_id }).await;
        } else if steady {
            cx.send(Event::PrintsSteadily { run_id }).await;
        }
        cx.send(Event::StatementStarted {
            run_id,
            stmt,
            sql: text,
            columns: stream.columns().into(),
            writes,
        })
        .await;
        // Told now, so a result that fails, pauses or is cut later cannot lose it.
        if let Some(note) = unasked_note(engine, writes, stream.uncounted(), read_only) {
            cx.send(Event::Unasked { run_id, note }).await;
        }
        let plan = Plan {
            stmt,
            last,
            park,
            budget: limits.max_result_bytes,
            auto_load_rows: limits.auto_load_rows,
            base_rows: limits.base_rows,
            base_bytes: limits.base_bytes,
            life: limits.stream_life,
            gated,
            to_end: writes != Writes::No || stream.columns().is_empty(),
            state,
            started,
        };
        cx.to_end.store(plan.to_end, Ordering::Relaxed);
        let mut tally = Tally::default();
        let end = match pump(&mut stream, cx, &plan, parked.as_ref(), &mut tally).await {
            Flow::Ended(end) => end,
            // A cut stream still ends its statement, then the command that cut it runs. Once
            // parked at its cap, a user's cut ends it truncated with every row sent.
            Flow::Cut(reason, command) => {
                let end = match (reason, &tally.capped) {
                    (StopReason::User | StopReason::NewRun | StopReason::Closed, Some(o)) => {
                        let mut t = o.clone();
                        t.rows = tally.rows;
                        StatementEnd::Truncated(t)
                    }
                    _ => StatementEnd::Stopped {
                        rows: tally.rows,
                        reason,
                    },
                };
                let tail = Tail::of(&end, writes).unwrap_or(tail);
                done(stmt, end, plan.ran(&tally)).await;
                // A Commit agreed to the whole statement, so one sent before its cut is refused.
                if tally.overdue && matches!(reason, StopReason::User) {
                    cx.unfinished.store(true, Ordering::Relaxed);
                    *lock(&cx.late_cut) = Some(stmt);
                }
                if command.is_some() && matches!(tally.then, Some(Command::Commit)) {
                    cx.send(Event::TransactionFailed {
                        message: NOT_COMMITTED.to_owned(),
                        unknown: false,
                    })
                    .await;
                }
                let next = command.or(tally.then.take());
                return (next.map_or(After::Idle, After::Next), tail);
            }
            // Returned at once like a cut: the script is not asked for another statement. Only a
            // read is ever held.
            Flow::Held(outcome) => {
                let end = StatementEnd::Truncated(outcome);
                done(stmt, end, plan.ran(&tally)).await;
                return (After::Idle, Tail::Cut { quiet: true });
            }
            Flow::Hangup => return (After::Hangup, Tail::Cut { quiet: true }),
        };
        // Once parked at its cap, a failed read keeps its rows: a timeout or cancel ends it
        // truncated and a lost connection stops it, so only another error fails it.
        let (end, after) = match (end, &tally.capped) {
            (StatementEnd::Failed(e), Some(o)) => {
                let mut t = o.clone();
                t.rows = tally.rows;
                match after_park(&e) {
                    kind @ (AfterPark::Expired | AfterPark::Idle) => {
                        let by = if kind == AfterPark::Expired {
                            ParkEnd::StatementTimeout
                        } else {
                            ParkEnd::Idle
                        };
                        let expired = Event::ParkExpired { run_id, by };
                        if !cx.send(expired).await {
                            return (After::Hangup, Tail::Cut { quiet: true });
                        }
                        (StatementEnd::Truncated(t), Some(Tail::Cut { quiet: true }))
                    }
                    AfterPark::Truncated => {
                        (StatementEnd::Truncated(t), Some(Tail::Cut { quiet: true }))
                    }
                    AfterPark::Lost => (
                        StatementEnd::Stopped {
                            rows: tally.rows,
                            reason: StopReason::Lost,
                        },
                        Some(Tail::lost(&e)),
                    ),
                    AfterPark::Failed => (StatementEnd::Failed(e), None),
                }
            }
            (end, _) => (end, None),
        };
        tail = after.or_else(|| Tail::of(&end, writes)).unwrap_or(tail);
        let failed = matches!(end, StatementEnd::Failed(_));
        // A statement that ran to its end reports at once; a cut one owes a settle first, so
        // the next statement's prepare or the run's end reports it.
        let ended = failed || matches!(end, StatementEnd::Complete(_));
        // Rows the runner dropped are no cut: the engine finished the statement, so it owes nothing.
        let returned = match &end {
            StatementEnd::Complete(o) => Some(Some(o.rows)),
            StatementEnd::Truncated(_) => Some(None),
            StatementEnd::Skipped
            | StatementEnd::Failed(_)
            | StatementEnd::Stopped { .. }
            | StatementEnd::Planned => None,
        };
        let (shown, ran) = (tally.shown(end), plan.ran(&tally));
        let say = async {
            if ended {
                tell(stmt, shown, ran).await;
            } else {
                done(stmt, shown, ran).await;
            }
        };
        // The stream borrows the script, whose state is read next. Its lock is gone with it, so
        // a commit's release stops waiting on this read before the report goes out.
        if let Some(returned) = returned.filter(|_| tally.dropped) {
            drop(stream);
            let state = script.transaction_state();
            let news = StopNews::Dropped { returned, state };
            cx.after_stop(stmt, news).await;
            say.await;
        } else {
            say.await;
            drop(stream);
        }
        drop(parked);
        let next = tally.then.take().map_or(After::Idle, After::Next);
        if failed {
            let state = script.transaction_state();
            return (cx.did_not_finish(state, next).await, tail);
        }
        if ended {
            cx.report(script.transaction_state()).await;
        }
        // The Stop still ends the script, and its cancel may be left for the settle to spend.
        if tally.stop_seen {
            return (next, if ended { Tail::Answered } else { tail });
        }
        stmt += 1;
    }
}

/// Explains `request` as statement 0 of its run. An ANALYZE that could write asks first on a
/// writable session, since it executes the statement; a read-only one lets the engine refuse.
async fn run_explain(
    session: &mut Session,
    request: &ExplainRequest,
    confirm_writes: bool,
    cx: &Ctx<'_>,
) -> After {
    let run_id = cx.run_id;
    // The session re-checks the request first, so a refused one sends nothing and asks nothing.
    if let Err(e) = session.explain_sql(request) {
        cx.send(Event::Planned {
            run_id,
            result: Err(e),
            elapsed: Duration::ZERO,
        })
        .await;
        return After::Idle;
    }
    let writes = (request.classification.as_ref())
        .filter(|c| request.mode == ExplainMode::Analyze && c.writes != Writes::No);
    if let Some(c) = writes
        && !session.is_read_only()
    {
        cx.send(Event::NeedsConfirm {
            run_id,
            stmt: 0,
            sql: request.statement.trim().to_owned(),
            kinds: c.unguarded.clone(),
            analyze: true,
            write: confirm_writes
                .then(|| write_question(request.engine, &request.statement, c))
                .flatten(),
            commits_open: None,
        })
        .await;
        match answer(cx.inbox, cx.events, run_id, 0).await {
            Answer::Run | Answer::RunAll => {}
            Answer::Skip | Answer::Stop => {
                cx.send(Event::StatementDone {
                    run_id,
                    stmt: 0,
                    end: StatementEnd::Skipped,
                    elapsed: Duration::ZERO,
                })
                .await;
                return After::Idle;
            }
            Answer::Interrupt(command) => return After::Next(command),
            Answer::Hangup => return After::Hangup,
        }
    }
    // Settle before reporting Executing: that settle spends earlier cancels, so a Stop fired
    // from Executing onwards lands on the explain itself, even before its text is sent.
    let started = Instant::now();
    let pending = match session.prepare_explain(request).await {
        Ok(pending) => pending,
        Err(e) => {
            cx.send(Event::Planned {
                run_id,
                result: Err(e),
                elapsed: started.elapsed(),
            })
            .await;
            return After::Idle;
        }
    };
    // The prepare's settle may spend a Stop's cancel; its Stop is already queued, so it is
    // read here. A stopped explain ends skipped, as one stopped at its confirm does. As a
    // script's statement, a prepared explain yields to a newer run.
    match cx.interrupted().await {
        None => {}
        Some(After::Idle) => {
            drop(pending);
            cx.send(Event::StatementDone {
                run_id,
                stmt: 0,
                end: StatementEnd::Skipped,
                elapsed: Duration::ZERO,
            })
            .await;
            return After::Idle;
        }
        Some(after) => return after,
    }
    cx.send(Event::Executing {
        run_id,
        stmt: 0,
        sql: pending.sql().to_owned(),
        writes: Writes::No,
        can_persist: false,
    })
    .await;
    let result = pending.run().await;
    cx.send(Event::Planned {
        run_id,
        result,
        elapsed: started.elapsed(),
    })
    .await;
    After::Idle
}

/// How a statement's stream ended inside the runner.
enum Flow {
    Ended(StatementEnd),
    /// Cut short; the `Run` or `Close` that cut it runs next, a `Stop` leaves None.
    Cut(StopReason, Option<Command>),
    /// Ended at its own auto-load limit or the total memory cap with this outcome, already
    /// reported as a closed park.
    Held(Outcome),
    Hangup,
}

/// How `command` cuts a stream of run `run_id`, if it does. A Count or Export never cuts a
/// live stream: the caller refuses it, and only a stream parked at its cap yields to one.
fn cut_by(command: Command, run_id: u64) -> Option<Flow> {
    match command {
        Command::Run { .. } | Command::Explain { .. } => {
            Some(Flow::Cut(StopReason::NewRun, Some(command)))
        }
        Command::Close => Some(Flow::Cut(StopReason::Closed, Some(command))),
        // Ending the transaction is the user's own stop; it runs once the stream settled.
        Command::Commit | Command::Rollback => Some(Flow::Cut(StopReason::User, Some(command))),
        Command::Stop { run_id: r } if r == run_id => Some(Flow::Cut(StopReason::User, None)),
        Command::Confirm { .. }
        | Command::ConfirmAll { .. }
        | Command::Skip { .. }
        | Command::Pull { .. }
        | Command::Fetch { .. }
        | Command::Stop { .. }
        | Command::Connect
        | Command::Target { .. }
        | Command::SourceColumns { .. }
        | Command::ReadKey { .. }
        | Command::Messages { .. }
        | Command::ReadObject { .. }
        | Command::Export { .. }
        | Command::CancelExport { .. }
        | Command::Count { .. }
        | Command::CancelCount { .. } => None,
    }
}

/// What a command read while a statement streams does to it.
// Matched at once by its caller, so boxing the flow buys nothing.
#[allow(clippy::large_enum_variant)]
enum Heard {
    /// A Pull of this run, whose credit only [`pump`] can weigh.
    Pull,
    /// The statement reads on to its real end and may not park again.
    Noted,
    Cut(Flow),
    /// Refused or meant for something else.
    Nothing,
}

/// Reads one command for the statement under way: a new Run, a Close, a Commit, a Rollback or
/// this run's Stop cuts it, though the last three only end a write (see `Plan::to_end`) once it is
/// read; a Count or Export is refused and the rest is dropped.
async fn hear(arrival: Arrival, cx: &Ctx<'_>, plan: &Plan, tally: &mut Tally) -> Heard {
    if cx.pulls(&arrival.command) {
        return Heard::Pull;
    }
    if matches!(
        arrival.command,
        Command::Export { .. } | Command::Count { .. }
    ) {
        refuse_busy(arrival.command, cx.events).await;
        return Heard::Nothing;
    }
    match tally.reads_on(arrival, plan, cx.run_id) {
        None => Heard::Noted,
        Some(command) => cut_by(command, cx.run_id).map_or(Heard::Nothing, Heard::Cut),
    }
}

/// Answers a Count or Export that arrived while the session was busy: it never starts, and its
/// end is sent losslessly so the tab never waits on it. Any other command is left alone.
async fn refuse_busy(command: Command, events: &Sender<Event>) {
    let refused = if let Command::Count { count_id, .. } = command {
        Event::CountDone {
            count_id,
            result: Err(CountFailed::Busy),
        }
    } else if let Command::Export { export_id, .. } = command {
        Event::ExportDone {
            export_id,
            result: Err(ExportFailed::Busy),
        }
    } else {
        return;
    };
    let _ = events.send(refused).await;
}

/// What `pump` knows of its statement before streaming it.
struct Plan {
    stmt: usize,
    last: bool,
    /// The stream runs with `OnTruncate::Park` and may wait at its row cap for a Fetch.
    park: bool,
    /// The batch heap the result may hold.
    budget: u64,
    /// The rows past which the result loads only when asked for.
    auto_load_rows: u64,
    /// Rows and batch heap the result held before this run's rows append to it.
    base_rows: u64,
    base_bytes: u64,
    /// How long the stream may stay open from its first pause; None: no limit.
    life: Option<Duration>,
    /// A hold (own auto-load limit or a full ledger) may end the stream. False for a write or
    /// inside an open transaction, whose rows complete whatever is held.
    gated: bool,
    /// The statement may write or returns no columns: its work may be done before its rows are
    /// read, so a Stop, Commit or Rollback reads on to the engine's own answer.
    to_end: bool,
    /// The transaction before the statement ran. Unless it was surely idle, cutting the
    /// statement could lose what an open block did before it.
    state: TxnState,
    started: Instant,
}

impl Plan {
    /// Active time so far: time parked waiting on the user is theirs, not the statement's.
    fn ran(&self, tally: &Tally) -> Duration {
        self.started.elapsed().saturating_sub(tally.parked)
    }

    /// Whether `command` is a Commit that waits for a read's next batch: cutting a silent one could
    /// cost the open transaction whose work it asks to keep. A write notes its Commit in `Tally::then`.
    fn holds_back(&self, command: &Command) -> bool {
        matches!(command, Command::Commit) && !self.to_end && self.state != TxnState::Idle
    }
}

/// What `pump` has done so far.
#[derive(Default)]
struct Tally {
    rows: u64,
    /// The batch heap sent so far.
    heap: u64,
    parked: Duration,
    /// The outcome of the latest park at the row cap; None until the first.
    capped: Option<Outcome>,
    /// When the stream must close; set at its first pause.
    deadline: Option<tokio::time::Instant>,
    /// This run's Stop, or a Commit or Rollback, reached a statement that reads on to its real
    /// end (see [`Plan::to_end`]) and then ends the script.
    stop_seen: bool,
    /// The Commit or Rollback that runs once the statement has ended. While it waits only a Stop
    /// or a Close is read from the inbox, so nothing queued behind it can replace it.
    then: Option<Command>,
    /// When a Stop came. It leaves the write's end to learn, not its rows, so those are read and
    /// dropped from then on.
    stop_at: Option<tokio::time::Instant>,
    /// The tab was told that this takes long, so a further Stop ends the statement.
    overdue: bool,
    /// Whether any row was dropped.
    dropped: bool,
    /// How long dropped rows have been read, and when the last of them arrived.
    dropping: Duration,
    dropped_at: Option<Instant>,
}

impl Tally {
    // Notes a command that lets a statement read on to its real end, and gives back any other.
    // The stream must not park again after one, since nothing would end that wait.
    fn reads_on(&mut self, arrival: Arrival, plan: &Plan, run_id: u64) -> Option<Command> {
        let Arrival { command, at } = arrival;
        let stop = matches!(command, Command::Stop { run_id: r } if r == run_id);
        let end = matches!(command, Command::Commit | Command::Rollback);
        if !plan.to_end || !(stop || end) || (stop && self.overdue) {
            return Some(command);
        }
        self.stop_seen = true;
        if stop {
            self.stop_at.get_or_insert(at);
        }
        if end {
            self.then = Some(command);
        }
        None
    }

    // The first batch is kept, so a short result is still shown whole.
    fn drops(&self) -> bool {
        self.stop_at.is_some() && self.rows > 0
    }

    // Whether a stopped statement may be cut once its time is over: cutting it must cost no
    // transaction, unless a Rollback is about to end that anyway.
    fn limited(&self, plan: &Plan) -> bool {
        plan.state == TxnState::Idle || matches!(self.then, Some(Command::Rollback))
    }

    // When the tab is to hear that a statement which may not be cut takes long.
    fn overdue_at(&self, plan: &Plan, time: Duration) -> Option<tokio::time::Instant> {
        let waits = !self.overdue && !self.limited(plan);
        self.stop_at.filter(|_| waits).map(|at| at + time)
    }

    fn is_overdue(&self, plan: &Plan, time: Duration) -> bool {
        self.overdue_at(plan, time)
            .is_some_and(|at| at <= tokio::time::Instant::now())
    }

    // Whether a Stop that came `at` ends a silent statement that an earlier one left reading on.
    // An autocommit write is never overdue, so there the first Stop's age decides.
    fn stops_again(&self, at: tokio::time::Instant, time: Duration) -> bool {
        self.stop_at.is_some_and(|first| {
            self.overdue
                || matches!(self.then, Some(Command::Rollback))
                || at.saturating_duration_since(first) >= time
        })
    }

    // When a close that came at `from` ends a silent statement. `behind` a Commit or Rollback the
    // statement first gets its reading time, since closing must not be what discards a Commit.
    fn closes_at(
        &self,
        from: tokio::time::Instant,
        behind: bool,
        tuning: &RunnerTuning,
    ) -> tokio::time::Instant {
        if behind && !self.overdue {
            from + tuning.quiet.max(tuning.stop_reads)
        } else {
            from + tuning.quiet
        }
    }

    // Says of each queued command in turn when it is read while no batch has come since `began`.
    // None leaves it queued: a Pull for the credit it brings, a Commit that waits out a read, and
    // all but a Stop or a Close behind a Commit or Rollback.
    fn reads(
        &self,
        plan: &Plan,
        began: tokio::time::Instant,
        cx: &Ctx<'_>,
    ) -> impl FnMut(&Arrival) -> Option<tokio::time::Instant> {
        let mut behind = self.then.is_some();
        move |arrival| {
            let (command, from) = (&arrival.command, arrival.at.max(began));
            if matches!(command, Command::Close) {
                return Some(self.closes_at(from, behind, &cx.tuning));
            }
            behind |= plan.holds_back(command);
            let read = cx.stops(command) || !(behind || cx.pulls(command));
            read.then(|| from + cx.tuning.quiet)
        }
    }

    // Drops a batch; false when the write had already used up its `time`. A server may hold back
    // its last rows until a silent commit is over, so one long wait counts little and the batch
    // that ends it is never the one that cuts.
    fn drop_batch(&mut self, time: Duration) -> bool {
        self.dropped = true;
        let over = self.dropping > time;
        let waited = self.dropped_at.map_or(Duration::ZERO, |at| at.elapsed());
        self.dropping += waited.min(time / 10);
        self.dropped_at = Some(Instant::now());
        !over
    }

    // The end of a statement whose later rows were dropped: it ran as `end` says, but the tab
    // holds only the rows sent. No limit did that, so `truncated_by` stays as it was.
    fn shown(&self, end: StatementEnd) -> StatementEnd {
        match end {
            StatementEnd::Complete(mut o) | StatementEnd::Truncated(mut o) if self.dropped => {
                o.truncated = true;
                o.rows = self.rows;
                StatementEnd::Truncated(o)
            }
            StatementEnd::Complete(_)
            | StatementEnd::Truncated(_)
            | StatementEnd::Skipped
            | StatementEnd::Failed(_)
            | StatementEnd::Stopped { .. }
            | StatementEnd::Planned => end,
        }
    }

    // The clock starts at the stream's first pause; later pauses keep it running.
    fn pause(&mut self, life: Option<Duration>) {
        if self.deadline.is_none() {
            self.deadline = life.map(|l| tokio::time::Instant::now() + l);
        }
    }

    // Checked before each wait: a wait polls its command first, so a queued Fetch would
    // otherwise outrun a deadline that has already passed.
    fn life_over(&self) -> bool {
        self.deadline
            .is_some_and(|d| tokio::time::Instant::now() >= d)
    }

    // The view's pause rule, whole result counted: its own auto-load limit comes first, then
    // a full ledger. Only a stream reading on by itself is held for either.
    fn hold_reason(&self, plan: &Plan, ledger: &ResultLedger) -> Option<ParkEnd> {
        let own = own_pause(
            plan.base_rows.saturating_add(self.rows),
            plan.base_bytes.saturating_add(self.heap),
            plan.auto_load_rows,
            plan.base_bytes.saturating_add(plan.budget),
        );
        own.map(ParkEnd::AutoLoad)
            .or_else(|| ledger.is_full().then_some(ParkEnd::Memory))
    }
}

/// Streams `stream` to the view. The last statement sends `first_rows` and one more batch,
/// then parks: each `Pull` releases one batch, and a park left idle for `idle_complete`
/// pulls the rest to its end or cap. Before parking it reads one batch ahead and holds it,
/// so a result that ends there finishes instead of parking. A batch that would take the sent
/// heap past the budget is dropped unsent and cuts the stream. At a parking row cap it waits
/// for a Fetch (see [`at_cap`]). A commit's release ends both waits: a paused stream reads
/// on to its end or cap, and a park at the cap ends there. A stream that reads on though
/// nobody asked ends instead at its own auto-load limit or while the ledger is full (see
/// [`held_end`]). A Commit or Rollback a write reads on for is left in `tally.then`. `parked`
/// is the read's registration for a commit's release, owned by the caller so it outlives the
/// stream.
async fn pump(
    stream: &mut ResultStream<'_>,
    cx: &Ctx<'_>,
    plan: &Plan,
    parked: Option<&Parked>,
    tally: &mut Tally,
) -> Flow {
    let stmt = plan.stmt;
    // Batches the stream may still send before it parks; None until first_rows have gone out.
    let mut credit: Option<u32> = None;
    let mut parks = plan.last;
    // The stream reads on though nobody asked: set where a park ends without a Pull, cleared
    // by a Fetch. Never true together with `parks`.
    let mut automatic = false;
    let mut paused_sent = false;
    let mut held: Option<ResultBatch> = None;
    // When the stream last yielded anything.
    let mut came: Option<tokio::time::Instant> = None;
    loop {
        // A Stop noted while a batch was awaited rules out a pause, as one read below does.
        if tally.stop_seen {
            (parks, automatic) = (false, false);
        }
        // Between batches the inbox is read dry (see `hear`), up to a Commit or Rollback that waits.
        // A Commit that `holds_back` cuts only once a batch was read after it: the link may have
        // gone silent just now, and a live one brings the next batch at once.
        while tally.then.is_none() {
            let unproven =
                |a: &Arrival| plan.holds_back(&a.command) && came.is_none_or(|came| came < a.at);
            let arrival = match cx.inbox.try_arrival_unless(unproven) {
                Ok(Some(arrival)) => arrival,
                Ok(None) | Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Closed) => return Flow::Hangup,
            };
            match hear(arrival, cx, plan, tally).await {
                // On a held stream a Pull turns an automatic completion back into a park, so
                // Fetch next fills on; one released or past its lifetime may not wait again.
                Heard::Pull
                    if credit == Some(0)
                        && automatic
                        && plan.gated
                        && tally.hold_reason(plan, cx.ledger).is_some() =>
                {
                    if !parked.is_some_and(Parked::is_released) && !tally.life_over() {
                        (parks, automatic) = (true, false);
                        credit = Some(1);
                    }
                }
                // A Pull that beat the park is kept as its credit, so it is never lost.
                Heard::Pull if credit == Some(0) => credit = Some(1),
                Heard::Noted => (parks, automatic) = (false, false),
                Heard::Cut(flow) => return flow,
                Heard::Pull | Heard::Nothing => {}
            }
        }
        // What waits behind a Commit is read only for the end the user was told they can ask for.
        if tally.overdue && tally.then.is_some() {
            let ends = |c: &Command| matches!(c, Command::Close) || cx.stops(c);
            if let Some(flow) = cx.inbox.take(ends).and_then(|c| cut_by(c, cx.run_id)) {
                return flow;
            }
        }
        // Only a stream still parking is turned automatic: a running Fetch all is not.
        if parks && parked.is_some_and(Parked::is_released) {
            (parks, automatic) = (false, true);
        }
        let reason = (automatic && plan.gated)
            .then(|| tally.hold_reason(plan, cx.ledger))
            .flatten();
        // Both a park and a held end read one batch ahead, so a stream that is already over
        // ends normally.
        if (parks || reason.is_some()) && credit == Some(0) {
            if held.is_none() {
                let ahead = match next_batch(stream, cx, plan, tally).await {
                    ControlFlow::Continue(ahead) => ahead,
                    ControlFlow::Break(flow) => return flow,
                };
                match ahead {
                    Ok(Some(batch)) => {
                        came = Some(tokio::time::Instant::now());
                        held = Some(batch);
                    }
                    Ok(None) => match at_cap(stream, cx, plan, tally, parked).await {
                        AtCap::Resume => {
                            (parks, automatic) = (false, false);
                            continue;
                        }
                        AtCap::End(flow) => return flow,
                    },
                    Err(e) => return failed(e, cx, plan).await,
                }
                // The inbox is read again before a held end, so a Pull sent during the read
                // parks the stream again, as a park's own wait would keep it. A Stop noted
                // during the read rules the pause out.
                if reason.is_some() || tally.stop_seen {
                    continue;
                }
            }
            if let Some(by) = reason {
                return held_end(cx, plan, tally, by).await;
            }
            if !paused_sent {
                if !cx
                    .send(Event::Paused {
                        run_id: cx.run_id,
                        stmt,
                    })
                    .await
                {
                    return Flow::Hangup;
                }
                paused_sent = true;
            }
            tally.pause(plan.life);
            // A spent lifetime ends the pause as an idle wait would; unless the stream is held,
            // the held batch goes next.
            if tally.life_over() {
                (parks, automatic) = (false, true);
                continue;
            }
            // Each park waits afresh, so idle complete counts from the last batch sent.
            let since = Instant::now();
            let idle_at = tokio::time::Instant::now() + cx.tuning.idle_complete;
            let until = tally.deadline.map_or(idle_at, |d| d.min(idle_at));
            let pulled =
                unless_released(parked, tokio::time::timeout_at(until, cx.wait_pull())).await;
            tally.parked += since.elapsed();
            match pulled {
                // Back to the top, where a hold ends the stream before the held batch.
                None | Some(Err(_)) => {
                    (parks, automatic) = (false, true);
                    continue;
                }
                Some(Ok(Some(c))) => match hear(Arrival::now(c), cx, plan, tally).await {
                    Heard::Pull => credit = Some(1),
                    // The held batch goes next, then the rest up to the cap, the memory budget or
                    // the cancel of a further Stop.
                    Heard::Noted => {
                        (parks, automatic) = (false, false);
                        continue;
                    }
                    Heard::Cut(flow) => return flow,
                    Heard::Nothing => continue, // park again
                },
                Some(Ok(None)) => return Flow::Hangup,
            }
        }
        // A held batch goes out first; a cut or a Stop drops it unsent.
        if tally.drops() && held.take().is_some() {
            tally.dropped = true;
        }
        let next = match held.take() {
            Some(batch) => Ok(Some(batch)),
            None => match next_batch(stream, cx, plan, tally).await {
                ControlFlow::Continue(next) => {
                    came = Some(tokio::time::Instant::now());
                    next
                }
                ControlFlow::Break(flow) => return flow,
            },
        };
        match next {
            Ok(Some(_)) if tally.drops() => {
                if !tally.drop_batch(cx.tuning.stop_reads) && tally.limited(plan) {
                    return Flow::Cut(StopReason::User, None);
                }
            }
            Ok(Some(batch)) => {
                // Only a sent batch counts, so a held one is weighed as it goes out.
                tally.heap = tally.heap.saturating_add(batch.heap_bytes() as u64);
                if tally.heap > plan.budget {
                    return Flow::Cut(StopReason::MemoryBudget, None);
                }
                tally.rows += batch.len() as u64;
                if !cx
                    .send(Event::Batch {
                        run_id: cx.run_id,
                        stmt,
                        batch,
                    })
                    .await
                {
                    return Flow::Hangup;
                }
                credit = match credit {
                    None if tally.rows >= cx.tuning.first_rows => Some(1),
                    None => None,
                    Some(c) => Some(c.saturating_sub(1)),
                };
            }
            Ok(None) => match at_cap(stream, cx, plan, tally, parked).await {
                // A fetch streams eagerly, with no first-rows park.
                AtCap::Resume => (parks, automatic) = (false, false),
                AtCap::End(flow) => return flow,
            },
            Err(e) => return failed(e, cx, plan).await,
        }
    }
}

/// The stream's next batch, or how a command cut the wait for it. A command is read only once it
/// has waited `quiet` without a batch, and a Stop that a write reads on for is noted while the same
/// batch is awaited. The tab is told, once, when a stopped statement that may not be cut takes long.
async fn next_batch(
    stream: &mut ResultStream<'_>,
    cx: &Ctx<'_>,
    plan: &Plan,
    tally: &mut Tally,
) -> ControlFlow<Flow, Result<Option<ResultBatch>, ExecuteError>> {
    let reads = cx.tuning.stop_reads;
    // Dropped only by a cut: a driver may lose rows with an unfinished read.
    let mut batch = std::pin::pin!(stream.next_batch());
    // A steady stream always has a batch ready, so the clock is asked first.
    if tally.is_overdue(plan, reads) {
        tell_overdue(cx, plan, tally).await;
    }
    if let Some(ready) = batch.as_mut().now_or_never() {
        return ControlFlow::Continue(ready);
    }
    let began = tokio::time::Instant::now();
    let mut closed = None;
    loop {
        let behind = tally.then.is_some() || cx.inbox.holds(|c| plan.holds_back(c));
        let hangup = closed.map(|at| tally.closes_at(at, behind, &cx.tuning));
        let read = cx.inbox.earliest(tally.reads(plan, began, cx));
        let wake = [tally.overdue_at(plan, reads), hangup, read];
        let wake = wake.into_iter().flatten().min();
        tokio::select! {
            biased;
            ready = batch.as_mut() => return ControlFlow::Continue(ready),
            more = cx.inbox.arrived(), if closed.is_none() => {
                if more.is_err() {
                    closed = Some(tokio::time::Instant::now());
                }
                continue;
            }
            () = tokio::time::sleep_until(wake.unwrap_or(began)), if wake.is_some() => {}
        }
        // One thing at a time, so a batch that arrives meanwhile still comes first.
        if tally.is_overdue(plan, reads) {
            tell_overdue(cx, plan, tally).await;
            continue;
        }
        let now = tokio::time::Instant::now();
        let due = |at: Option<tokio::time::Instant>| at.is_some_and(|at| at <= now);
        let arrival = {
            let mut reads = tally.reads(plan, began, cx);
            cx.inbox.take_arrival(|a| due(reads(a)))
        };
        if let Some(arrival) = arrival {
            if let Some(flow) = hear_in_silence(arrival, cx, plan, tally).await {
                return ControlFlow::Break(flow);
            }
        } else if due(hangup) {
            return ControlFlow::Break(Flow::Hangup);
        }
    }
}

/// Reads a command that is due while the statement is silent, and returns the cut it makes.
/// Behind a waiting Commit or Rollback that is only this run's Stop or a Close.
async fn hear_in_silence(
    arrival: Arrival,
    cx: &Ctx<'_>,
    plan: &Plan,
    tally: &mut Tally,
) -> Option<Flow> {
    let stop = cx.stops(&arrival.command);
    if stop && tally.stops_again(arrival.at, cx.tuning.stop_reads) {
        return Some(Flow::Cut(StopReason::User, None));
    }
    if tally.then.is_some() {
        if stop {
            tally.stop_at.get_or_insert(arrival.at);
            return None;
        }
        return cut_by(arrival.command, cx.run_id);
    }
    if let Heard::Cut(flow) = hear(arrival, cx, plan, tally).await {
        Some(flow)
    } else {
        None
    }
}

/// Tells the tab that a stopped statement takes long. Only a Stop sent after that ends it, so
/// the earlier ones are spent.
async fn tell_overdue(cx: &Ctx<'_>, plan: &Plan, tally: &mut Tally) {
    tally.overdue = true;
    while cx.inbox.take(|c| cx.stops(c)).is_some() {}
    let news = StopNews::Overdue {
        open: plan.state != TxnState::Unknown,
    };
    cx.after_stop(plan.stmt, news).await;
}

/// Whether a stream that stopped yielding batches resumes or ends.
// Returned once per stream end and matched at once, so boxing the flow buys nothing.
#[allow(clippy::large_enum_variant)]
enum AtCap {
    Resume,
    End(Flow),
}

/// Handles a stream that returned its last batch. A parking statement cut at its row cap
/// reports `ParkedAtCap` and waits up to `park_at_cap` for a Fetch, which extends it; an
/// expiry or a commit's release ends it truncated, and a Stop, Run or Close cuts it. Any
/// other stream just ends.
async fn at_cap(
    stream: &mut ResultStream<'_>,
    cx: &Ctx<'_>,
    plan: &Plan,
    tally: &mut Tally,
    parked: Option<&Parked>,
) -> AtCap {
    let capped = stream
        .outcome()
        .filter(|o| plan.park && o.truncated_by == Some(TruncatedBy::Rows))
        .cloned();
    let Some(outcome) = capped else {
        return AtCap::End(Flow::Ended(end_of(stream)));
    };
    tally.capped = Some(outcome.clone());
    let reached = Event::ParkedAtCap {
        run_id: cx.run_id,
        stmt: plan.stmt,
        outcome: outcome.clone(),
        elapsed: plan.ran(tally),
    };
    if !cx.send(reached).await {
        return AtCap::End(Flow::Hangup);
    }
    // One idle timer per park, as a Fetch that re-parks starts a fresh one; the lifetime
    // ends the park instead when it runs out first.
    tally.pause(plan.life);
    let since = Instant::now();
    let park_until = tokio::time::Instant::now() + cx.tuning.park_at_cap;
    let (until, by) = match (tally.deadline, plan.life) {
        (Some(d), Some(life)) if d <= park_until => (d, ParkEnd::Lifetime(life)),
        _ => (park_until, ParkEnd::Idle),
    };
    // The spent-lifetime check sits inside the released race, so a commit's release still wins.
    let over = tally.life_over();
    let wait = async {
        if over {
            return Err(());
        }
        tokio::time::timeout_at(until, cx.wait_fetch())
            .await
            .map_err(|_| ())
    };
    let fetched = unless_released(parked, wait).await;
    tally.parked += since.elapsed();
    let command = match fetched {
        None => {
            let released = Event::ParkReleased { run_id: cx.run_id };
            if !cx.send(released).await {
                return AtCap::End(Flow::Hangup);
            }
            return AtCap::End(Flow::Ended(StatementEnd::Truncated(outcome)));
        }
        Some(Err(())) => {
            let expired = Event::ParkExpired {
                run_id: cx.run_id,
                by,
            };
            if !cx.send(expired).await {
                return AtCap::End(Flow::Hangup);
            }
            return AtCap::End(Flow::Ended(StatementEnd::Truncated(outcome)));
        }
        Some(Ok(None)) => return AtCap::End(Flow::Hangup),
        Some(Ok(Some(c))) => c,
    };
    match command {
        Command::Fetch { more, .. } => match stream.extend(more).await {
            Ok(()) => AtCap::Resume,
            Err(_) => AtCap::End(Flow::Ended(StatementEnd::Failed(
                ExecuteError::SessionClosed,
            ))),
        },
        // The one place a Count or Export cuts: the stream is parked, not live.
        c @ (Command::Export { .. } | Command::Count { .. }) => {
            AtCap::End(Flow::Cut(StopReason::NewRun, Some(c)))
        }
        // wait_fetch returns only this run's Stop, a Run, Explain, Commit, Rollback or Close
        // besides a Fetch.
        c @ (Command::Run { .. }
        | Command::Explain { .. }
        | Command::Confirm { .. }
        | Command::ConfirmAll { .. }
        | Command::Skip { .. }
        | Command::Pull { .. }
        | Command::Stop { .. }
        | Command::Close
        | Command::Connect
        | Command::Target { .. }
        | Command::SourceColumns { .. }
        | Command::ReadKey { .. }
        | Command::Messages { .. }
        | Command::ReadObject { .. }
        | Command::Commit
        | Command::Rollback
        | Command::CancelExport { .. }
        | Command::CancelCount { .. }) => AtCap::End(cut_by(c, cx.run_id).unwrap_or(Flow::Hangup)),
    }
}

/// Ends a held stream, at its own auto-load limit or the total memory cap as `by` says:
/// reports it parked and expired, so the view offers what it offers for any closed park, and
/// counts only the rows sent. A row ceiling truncates by rows, a memory hold by bytes.
async fn held_end(cx: &Ctx<'_>, plan: &Plan, tally: &Tally, by: ParkEnd) -> Flow {
    let run_id = cx.run_id;
    let mut outcome = Outcome::complete(tally.rows);
    outcome.truncated = true;
    outcome.truncated_by = Some(if matches!(by, ParkEnd::AutoLoad(OwnLimit::Rows(_))) {
        TruncatedBy::Rows
    } else {
        TruncatedBy::Bytes
    });
    let reached = Event::ParkedAtCap {
        run_id,
        stmt: plan.stmt,
        outcome: outcome.clone(),
        elapsed: plan.ran(tally),
    };
    let expired = Event::ParkExpired { run_id, by };
    if cx.send(reached).await && cx.send(expired).await {
        Flow::Held(outcome)
    } else {
        Flow::Hangup
    }
}

/// Awaits `wait`, or None once `parked` is released first (at once if it already is). The
/// waits it wraps only receive from the inbox, which loses no command when dropped.
async fn unless_released<T>(parked: Option<&Parked>, wait: impl Future<Output = T>) -> Option<T> {
    let Some(parked) = parked else {
        return Some(wait.await);
    };
    match select(std::pin::pin!(parked.released()), std::pin::pin!(wait)).await {
        Either::Left(_) => None,
        Either::Right((value, _)) => Some(value),
    }
}

/// How a failed read ends the stream. A Stop sent with a cancel makes the read fail, so a
/// cancelled read yields to a cut waiting in the inbox; a Count or Export there is refused. A
/// write keeps the engine's answer and leaves the inbox to [`Ctx::did_not_finish`].
async fn failed(e: ExecuteError, cx: &Ctx<'_>, plan: &Plan) -> Flow {
    if matches!(e, ExecuteError::Cancelled) && !plan.to_end {
        while let Ok(command) = cx.inbox.try_recv() {
            if matches!(command, Command::Export { .. } | Command::Count { .. }) {
                refuse_busy(command, cx.events).await;
            } else if let Some(flow) = cut_by(command, cx.run_id) {
                return flow;
            }
        }
    }
    Flow::Ended(StatementEnd::Failed(e))
}

/// How a read that fails after its first park at the cap ends.
#[derive(Debug, PartialEq, Eq)]
enum AfterPark {
    Expired,
    /// The server dropped the parked result after it sat unread too long.
    Idle,
    Truncated,
    Lost,
    Failed,
}

fn after_park(e: &ExecuteError) -> AfterPark {
    match e {
        ExecuteError::Timeout => AfterPark::Expired,
        ExecuteError::ResultExpired => AfterPark::Idle,
        ExecuteError::Cancelled => AfterPark::Truncated,
        ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost {
            session_open: false,
            ..
        }
        | ExecuteError::StoppedAtDrainCap
        | ExecuteError::ReadOnlyEscaped => AfterPark::Lost,
        ExecuteError::Database { code, sqlstate, .. }
            if lost_connection(code, sqlstate.as_deref()) =>
        {
            AfterPark::Lost
        }
        ExecuteError::Database { .. }
        | ExecuteError::ReadOnlyViolation { .. }
        | ExecuteError::Unsupported { .. }
        | ExecuteError::Unreadable { .. }
        | ExecuteError::TransactionControl { .. }
        | ExecuteError::Syntax { .. }
        | ExecuteError::StopPending { .. }
        | _ => AfterPark::Failed,
    }
}

/// Whether a database error means the connection is gone: Postgres class 08 and 57P01-57P03
/// by `code`; on MySQL (a SQLSTATE present) class 08 or error number 4031, 1927 or 3169.
fn lost_connection(code: &str, sqlstate: Option<&str>) -> bool {
    match sqlstate {
        // MySQL: a connection-exception SQLSTATE, or the interaction-timeout and killed-session
        // numbers whose SQLSTATE is generic. The numbers count only beside a SQLSTATE, so an
        // SQLite extended code of the same digits is never misread.
        Some(state) => state.starts_with("08") || matches!(code, "4031" | "1927" | "3169"),
        // Postgres: connection exceptions and the admin, crash and cannot-connect shutdowns.
        None => code.starts_with("08") || matches!(code, "57P01" | "57P02" | "57P03"),
    }
}

/// How a finished stream ended, from its outcome.
fn end_of(stream: &ResultStream<'_>) -> StatementEnd {
    match stream.outcome().cloned() {
        Some(o) if o.truncated => StatementEnd::Truncated(o),
        Some(o) => StatementEnd::Complete(o),
        // A finished stream always has an outcome; a driver bug reads as a lost session.
        None => StatementEnd::Failed(ExecuteError::SessionClosed),
    }
}

enum Answer {
    Run,
    /// Run, and stop asking the confirm-writes question for the rest of the run.
    RunAll,
    Skip,
    Stop,
    Interrupt(Command),
    Hangup,
}

/// Waits for the answer to statement `stmt` of run `run_id`; this run's Stop ends the script,
/// a new Run, a Commit, a Rollback or a Close abandons it, a Count or Export is refused, and
/// answers meant for anything else are ignored.
async fn answer(inbox: &Inbox, events: &Sender<Event>, run_id: u64, stmt: usize) -> Answer {
    loop {
        match inbox.recv().await {
            Err(_) => return Answer::Hangup,
            Ok(Command::Confirm { run_id: r, stmt: s }) if (r, s) == (run_id, stmt) => {
                return Answer::Run;
            }
            Ok(Command::ConfirmAll { run_id: r, stmt: s }) if (r, s) == (run_id, stmt) => {
                return Answer::RunAll;
            }
            Ok(Command::Skip { run_id: r, stmt: s }) if (r, s) == (run_id, stmt) => {
                return Answer::Skip;
            }
            Ok(Command::Stop { run_id: r }) if r == run_id => return Answer::Stop,
            Ok(command @ (Command::Export { .. } | Command::Count { .. })) => {
                refuse_busy(command, events).await;
            }
            Ok(
                command @ (Command::Run { .. }
                | Command::Explain { .. }
                | Command::Close
                | Command::Commit
                | Command::Rollback),
            ) => return Answer::Interrupt(command),
            Ok(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        After, AfterPark, AppLimits, CUT_READ_ONLY, Command, Ctx, Event, Gone, Inbox, LostSettings,
        NOT_COMMITTED, RunTrail, RunnerSpec, RunnerTuning, SettledRun, StatementEnd, StopReason,
        Tail, after_park, close_is_news, late, lost_connection, settle_failed, spawn_gated,
        spawn_tuned, sqlite_file,
    };
    use crate::parks;
    use crate::results::ResultLedger;
    use crate::txn::{NOTHING_OPEN, TXN_UNDONE, TXN_UNSURE, TxnTrack, WRITE_UNCONFIRMED};
    use dbento_core::{Engine, ExecuteError, Outcome, TxnState, Writes};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const MANY: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                        WHERE x < 5000) SELECT x FROM r";

    /// A workspace with one SQLite connection `lite` over `data/app.db`.
    fn lite() -> (tempfile::TempDir, RunnerSpec) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("data")).unwrap();
        rusqlite::Connection::open(dir.path().join("data/app.db")).unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n",
        )
        .unwrap();
        let spec = RunnerSpec {
            workspace: Arc::new(dbento_core::Workspace::open(dir.path()).unwrap()),
            connection: "lite".into(),
            store: Arc::new(dbento_core::MemoryStore::new()),
            env: Arc::new(|_| None),
            ssh: crate::ssh::SshContext::none(),
            untrusted_file: false,
        };
        (dir, spec)
    }

    // A failed block arises only where a read cannot stream in it (Postgres and DuckDB refuse
    // every statement there), save SQL Server's doomed transaction, which no local test opens.
    #[test]
    fn a_failed_block_counts_as_open_and_an_untracked_state_does_not() {
        use dbento_core::TxnState;
        for (state, open) in [
            (TxnState::Open, true),
            (TxnState::Failed, true),
            (TxnState::Idle, false),
            (TxnState::Unknown, false),
        ] {
            assert_eq!(super::in_block(state), open, "{state:?}");
        }
    }

    /// Whatever may be open is worth a Commit's wait, on an engine that does not tell too.
    #[test]
    fn a_commit_waits_out_a_silent_read_unless_nothing_is_open() {
        for (state, waits) in [
            (TxnState::Open, true),
            (TxnState::Failed, true),
            (TxnState::Unknown, true),
            (TxnState::Idle, false),
        ] {
            let mut plan = read_in(state);
            assert_eq!(plan.holds_back(&Command::Commit), waits, "{state:?}");
            assert!(!plan.holds_back(&Command::Rollback), "{state:?}");
            plan.to_end = true;
            assert!(!plan.holds_back(&Command::Commit), "a write notes it");
        }
    }

    fn read_in(state: TxnState) -> super::Plan {
        super::Plan {
            stmt: 0,
            last: true,
            park: false,
            budget: u64::MAX,
            auto_load_rows: u64::MAX,
            base_rows: 0,
            base_bytes: 0,
            life: None,
            gated: false,
            to_end: false,
            state,
            started: std::time::Instant::now(),
        }
    }

    /// Only what the user has not read yet is worth telling when a session closes.
    #[test]
    fn a_close_tells_only_news() {
        let late = ExecuteError::database("P0001", "too late");
        let told = [late.to_string()];
        let news = |e: &ExecuteError, told: &[String], unconfirmed, stopped| {
            close_is_news(e, told, unconfirmed, stopped)
        };
        assert!(news(&late, &[], false, false));
        assert!(!news(&late, &told, false, false), "shown before");
        assert!(!news(&ExecuteError::SessionClosed, &[], false, false));
        assert!(news(&ExecuteError::WriteUnconfirmed, &[], false, false));
        assert!(!news(&ExecuteError::WriteUnconfirmed, &[], true, false));
        for e in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            assert!(news(&e, &[], false, false));
            assert!(!news(&e, &[], false, true), "the user's own stop");
        }
    }

    /// One event slot, so the runner blocks on every send the test has not read yet.
    fn one_slot(idle_ms: u64) -> RunnerTuning {
        RunnerTuning {
            first_rows: 200,
            idle_complete: Duration::from_millis(idle_ms),
            events_capacity: 1,
            park_at_cap: Duration::from_secs(30),
            ..RunnerTuning::default()
        }
    }

    fn run(max_rows: u64) -> Command {
        Command::Run {
            run_id: 1,
            sql: MANY.into(),
            limits: AppLimits {
                max_rows: Some(max_rows),
                ..AppLimits::default()
            },
            confirm_writes: false,
            params: dbento_core::ParamValues::default(),
            manual: false,
            printed_like: None,
        }
    }

    async fn until(ev: &async_channel::Receiver<Event>, stop: impl Fn(&Event) -> bool) {
        loop {
            let e = tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .expect("an event within 20 s")
                .expect("the runner is alive");
            if stop(&e) {
                return;
            }
        }
    }

    /// Waits until the closing event fills the one slot, so the runner is blocked sending
    /// `StatementDone` with its stream still open, then checks the read is still registered.
    async fn still_registered_while_blocked(
        ev: &async_channel::Receiver<Event>,
        file: &std::path::Path,
    ) {
        let filled = async {
            while !ev.is_full() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), filled)
            .await
            .expect("the closing event fills the slot within 20 s");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            parks::holding(file),
            1,
            "registered until the stream is dropped"
        );
        until(ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
        assert_eq!(parks::holding(file), 0, "and not leaked after it");
    }

    /// A run of one statement, a write that a Commit waits for.
    fn ctx<'a>(
        inbox: &'a Inbox,
        events: &'a async_channel::Sender<Event>,
        ledger: &'a ResultLedger,
        txn: &'a Mutex<TxnTrack>,
    ) -> Ctx<'a> {
        Ctx {
            run_id: 1,
            inbox,
            events,
            tuning: RunnerTuning::default(),
            ledger,
            file: None,
            txn,
            trail: Mutex::default(),
            told: Mutex::default(),
            executed: 1.into(),
            unreported: 1.into(),
            to_end: AtomicBool::new(true),
            undoes: AtomicBool::new(false),
            unfinished: AtomicBool::new(false),
            late_cut: Mutex::default(),
            block_gone: AtomicBool::new(false),
            refused: AtomicBool::new(false),
            printing: Mutex::default(),
        }
    }

    /// A late timeout is doubted from the trail, which must not take a write that the open
    /// transaction undoes for one that may have been saved.
    #[test]
    fn the_trail_keeps_only_a_write_that_could_persist() {
        let (_commands, inbox) = async_channel::unbounded();
        let inbox = Inbox::from(inbox);
        let (events, _seen) = async_channel::unbounded();
        let (ledger, txn) = (ResultLedger::new(), Mutex::new(TxnTrack::default()));
        let insert = "INSERT INTO t VALUES (1) RETURNING x";
        for can_persist in [true, false] {
            let cx = ctx(&inbox, &events, &ledger, &txn);
            cx.executing(0, insert, can_persist);
            let trail = super::lock(&cx.trail).clone();
            let told = trail.unsure(Engine::Duckdb, &ExecuteError::Timeout, true);
            assert_eq!(told.is_some(), can_persist);
        }
    }

    /// What a write that failed in `state` says each time its run looks at the transaction, with
    /// a Commit arriving before the last look only.
    async fn told(open: bool, undoes: bool, state: TxnState, looks: usize) -> Vec<(String, bool)> {
        let (commands, inbox) = async_channel::unbounded();
        let inbox = Inbox::from(inbox);
        let (events, seen) = async_channel::unbounded();
        let mut track = TxnTrack::default();
        if open {
            track.began();
        }
        let (ledger, txn) = (ResultLedger::new(), Mutex::new(track));
        let cx = ctx(&inbox, &events, &ledger, &txn);
        cx.undoes.store(undoes, Ordering::Relaxed);
        for look in 1..=looks {
            if look == looks {
                commands.try_send(Command::Commit).unwrap();
            }
            let next = cx.did_not_finish(state, After::Idle).await;
            assert!(matches!(next, After::Idle), "the Commit is never sent on");
        }
        let mut said = Vec::new();
        while let Ok(e) = seen.try_recv() {
            if let Event::TransactionFailed { message, unknown } = e {
                said.push((message, unknown));
            }
        }
        said
    }

    /// The tab shows the last word, so a late Commit repeats what became of the block.
    #[tokio::test]
    async fn a_commit_refused_with_no_block_open_never_asks_to_check_one() {
        let say = |text: &str, unknown| (text.to_owned(), unknown);
        let (undone, unsure) = (say(TXN_UNDONE, false), say(TXN_UNSURE, true));
        let late = told(true, true, TxnState::Idle, 2).await;
        assert_eq!(late, [undone.clone(), undone], "after a rollback");
        let late = told(true, false, TxnState::Idle, 2).await;
        assert_eq!(late, [unsure.clone(), unsure], "after an unsure end");
        let none = told(false, true, TxnState::Idle, 1).await;
        assert_eq!(none, [say(NOTHING_OPEN, false)], "with none open before");
        let open = told(true, true, TxnState::Open, 1).await;
        assert_eq!(open, [say(NOT_COMMITTED, false)], "with the block open");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_memory_end_stays_registered_until_its_stream_is_dropped() {
        let (_dir, spec) = lite();
        let file = sqlite_file(&spec).unwrap();
        let ledger = ResultLedger::new();
        ledger.set_cap(Some(0)); // full though it holds nothing
        let r = spawn_gated(
            &tokio::runtime::Handle::current(),
            spec,
            one_slot(200),
            ledger,
        );
        let ev = r.events();
        r.send(run(10_000));
        until(&ev, |e| matches!(e, Event::ParkedAtCap { run_id: 1, .. })).await;
        // Next comes ParkExpired { by: Memory } into the slot, then the blocked StatementDone.
        still_registered_while_blocked(&ev, &file).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_release_at_the_cap_stays_registered_until_its_stream_is_dropped() {
        let (_dir, spec) = lite();
        let file = sqlite_file(&spec).unwrap();
        let r = spawn_tuned(&tokio::runtime::Handle::current(), spec, one_slot(60_000));
        let ev = r.events();
        r.send(run(1_000));
        until(&ev, |e| matches!(e, Event::ParkedAtCap { run_id: 1, .. })).await;
        assert_eq!(
            parks::release(&file, Duration::ZERO).await,
            1,
            "the park was registered"
        );
        // Next comes ParkReleased into the slot, then the blocked StatementDone.
        still_registered_while_blocked(&ev, &file).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unlimited_paused_read_registers_and_a_release_reads_it_to_its_end() {
        let (_dir, spec) = lite();
        let file = sqlite_file(&spec).unwrap();
        let r = spawn_tuned(&tokio::runtime::Handle::current(), spec, one_slot(60_000));
        let ev = r.events();
        r.send(Command::Run {
            run_id: 1,
            sql: MANY.into(),
            limits: AppLimits {
                max_rows: None,
                ..AppLimits::default()
            },
            confirm_writes: false,
            params: dbento_core::ParamValues::default(),
            manual: false,
            printed_like: None,
        });
        until(&ev, |e| matches!(e, Event::Paused { run_id: 1, .. })).await;
        assert_eq!(parks::holding(&file), 1, "the paused read is registered");
        // The released read sends its remaining batches through the one slot, so the events
        // are read while the release waits for it to let go.
        let release = tokio::spawn({
            let file = file.clone();
            async move { parks::release(&file, Duration::from_secs(20)).await }
        });
        let mut ended = None;
        loop {
            let e = tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .expect("an event within 20 s")
                .expect("the runner is alive");
            if let Event::StatementDone { end, .. } = e {
                ended = Some(end);
            } else if matches!(e, Event::RunDone { run_id: 1 }) {
                break;
            }
        }
        assert_eq!(release.await.unwrap(), 0, "the read let go");
        let Some(StatementEnd::Complete(o)) = &ended else {
            panic!("expected the read to complete, got {ended:?}");
        };
        assert_eq!(o.rows, 5000);
        assert_eq!(parks::holding(&file), 0);
    }

    /// The next `TransactionFailed` message and the `Transaction` state reported after it.
    async fn commit_outcome(
        ev: &async_channel::Receiver<Event>,
    ) -> (Option<String>, dbento_core::TxnState) {
        let mut failed = None;
        loop {
            let e = tokio::time::timeout(Duration::from_secs(20), ev.recv())
                .await
                .expect("an event within 20 s")
                .expect("the runner is alive");
            if let Event::TransactionFailed { message, .. } = e {
                failed = Some(message);
            } else if let Event::Transaction { state, .. } = e {
                return (failed, state);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_blocked_by_another_tabs_read_says_so_and_commits_once_it_ends() {
        let (dir, spec) = lite();
        let db = dir.path().join("data/app.db");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(&format!("CREATE TABLE t(x); CREATE TABLE big AS {MANY};"))
            .unwrap();
        let file = sqlite_file(&spec).unwrap();
        let r = spawn_tuned(
            &tokio::runtime::Handle::current(),
            spec,
            RunnerTuning::default(),
        );
        let ev = r.events();
        r.send(Command::Run {
            run_id: 1,
            sql: "INSERT INTO t VALUES (1)".into(),
            limits: AppLimits::default(),
            confirm_writes: false,
            params: dbento_core::ParamValues::default(),
            manual: true,
            printed_like: None,
        });
        until(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
        // Another tab's read that does not let go: registered, its statement mid-result.
        let park = parks::Parked::hold(file.clone());
        let reader = rusqlite::Connection::open(&db).unwrap();
        let mut statement = reader.prepare("SELECT x FROM big").unwrap();
        let mut rows = statement.query([]).unwrap();
        assert!(rows.next().unwrap().is_some());
        r.send(Command::Commit);
        let (message, state) = commit_outcome(&ev).await;
        let message = message.expect("the commit fails while the read holds the file");
        assert!(
            message.ends_with(
                "; a query in another tab still reads this file, so the transaction is still \
                 open: commit again once that query ends"
            ),
            "{message}"
        );
        assert_eq!(state, dbento_core::TxnState::Open, "nothing was ended");
        drop(rows);
        drop(statement);
        drop(park);
        r.send(Command::Commit);
        assert_eq!(
            commit_outcome(&ev).await,
            (None, dbento_core::TxnState::Idle)
        );
        let n: i64 = reader
            .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .unwrap();
        assert_eq!(n, 1, "the retry committed");
    }

    #[test]
    fn lost_connections_read_from_postgres_codes_and_mysql_sqlstates_and_numbers() {
        for (code, sqlstate) in [
            ("08006", None),
            ("08003", None),
            ("57P01", None),
            ("57P02", None),
            ("57P03", None),
            ("1053", Some("08S01")),
            ("1080", Some("08S01")),
            ("4031", Some("HY000")),
            ("1927", Some("70100")),
            ("3169", Some("HY000")),
        ] {
            assert!(lost_connection(code, sqlstate), "{code} {sqlstate:?}");
        }
        for (code, sqlstate) in [
            ("42P01", None),
            ("1146", Some("42S02")),
            ("1064", Some("42000")),
            ("1317", Some("70100")),
            ("4031", None),
            ("1927", None),
            ("3169", None),
            ("1", None),
        ] {
            assert!(!lost_connection(code, sqlstate), "{code} {sqlstate:?}");
        }
    }

    #[test]
    fn a_late_stop_on_sql_server_says_the_batch_may_have_kept_its_changes() {
        let message = |engine, e: ExecuteError, write: Option<&str>| {
            let unsure = write.and_then(|sql| e.unsure_write(engine, sql));
            let event = settle_failed(Some(1), Some(0), engine, &e, unsure);
            let Event::SettleFailed { message, .. } = event else {
                panic!("{event:?}");
            };
            message
        };
        let insert = "INSERT INTO t VALUES (1)";
        for e in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let text = message(Engine::Mssql, e, Some(insert));
            assert!(text.contains("may have kept what they wrote"), "{text}");
        }
        let lost = message(
            Engine::Postgres,
            ExecuteError::WriteUnconfirmed,
            Some("CALL p()"),
        );
        assert_eq!(lost, WRITE_UNCONFIRMED);
        let unanswered = message(
            Engine::Redis,
            ExecuteError::answer_lost("broken pipe", false),
            Some("SET a 1"),
        );
        assert!(unanswered.contains("broken pipe"), "{unanswered}");
        assert!(unanswered.contains("check the data"), "{unanswered}");
    }

    #[test]
    fn a_late_stop_of_a_write_says_when_it_may_have_been_saved() {
        let message = |engine, write: Option<&str>| {
            let e = ExecuteError::Cancelled;
            let unsure = write.and_then(|sql| e.unsure_write(engine, sql));
            let event = settle_failed(Some(1), Some(0), engine, &e, unsure);
            let Event::SettleFailed { message, .. } = event else {
                panic!("{event:?}");
            };
            message
        };
        let insert = "INSERT INTO t VALUES (1)";
        for (engine, sql) in [
            (Engine::Mssql, insert),
            (Engine::Mysql, insert),
            (Engine::Postgres, "CALL p()"),
        ] {
            assert_eq!(
                Some(message(engine, Some(sql))),
                ExecuteError::cancelled_write(engine, sql),
                "{engine:?}"
            );
        }
        let plain = ExecuteError::Cancelled.to_string();
        assert_eq!(message(Engine::Postgres, Some(insert)), plain);
        assert_eq!(message(Engine::Mysql, None), plain, "only a read was cut");
    }

    /// The core doubts a capped write that a cancel met, in place of the plain cancel, which a
    /// SurrealDB settle passes over.
    #[test]
    fn a_doubt_about_a_cut_surrealdb_write_is_reported_against_it() {
        let mut trail = RunTrail::default();
        trail.executed(0);
        trail.wrote(0, "CREATE a");
        trail.cut(0);
        let mut run = SettledRun {
            id: Some(1),
            trail,
            told: Vec::new(),
        };
        let e = ExecuteError::answer_lost("the statement was cancelled", true);
        let event = late(&mut run, Engine::Surrealdb, &e, false);
        let Event::SettleFailed {
            run_id: Some(1),
            stmt: Some(0),
            message,
        } = event
        else {
            panic!("{event:?}");
        };
        assert!(
            message.contains("may or may not have been saved"),
            "{message}"
        );
    }

    #[test]
    fn a_late_error_in_doubt_keeps_its_code() {
        let e = ExecuteError::database("P0001", "stopped half way");
        let unsure = e.unsure_write(Engine::Postgres, "CALL p()");
        let event = settle_failed(Some(1), Some(0), Engine::Postgres, &e, unsure);
        let Event::SettleFailed { message, .. } = event else {
            panic!("{event:?}");
        };
        assert!(message.contains("may or may not have"), "{message}");
        assert!(message.ends_with(" (P0001)"), "{message}");
    }

    #[test]
    fn a_lost_session_is_unconfirmed_only_when_the_core_says_so() {
        let failed = |e| Tail::of(&StatementEnd::Failed(e), Writes::Yes);
        assert_eq!(
            failed(ExecuteError::WriteUnconfirmed),
            Some(Tail::Unconfirmed)
        );
        assert_eq!(
            failed(ExecuteError::SessionClosed),
            Some(Tail::Lost {
                reason: None,
                kept: None
            })
        );
        assert_eq!(
            failed(ExecuteError::StoppedAtDrainCap),
            Some(Tail::StoppedAtCap)
        );
        assert_eq!(
            Tail::lost(&ExecuteError::WriteUnconfirmed),
            Tail::Unconfirmed
        );
        assert_eq!(
            Tail::lost(&ExecuteError::SessionClosed),
            Tail::Lost {
                reason: None,
                kept: None
            }
        );
        assert_eq!(
            failed(ExecuteError::answer_lost("lost", false)),
            Some(Tail::Unconfirmed)
        );
        // The session still runs statements, so the tab stays connected.
        assert_eq!(
            failed(ExecuteError::answer_lost("lost", true)),
            Some(Tail::Clean)
        );
    }

    #[test]
    fn an_escape_is_told_in_its_own_words() {
        let end = StatementEnd::Failed(ExecuteError::ReadOnlyEscaped);
        assert_eq!(Tail::of(&end, Writes::Unknown), Some(Tail::Escaped));
        assert_eq!(Tail::lost(&ExecuteError::ReadOnlyEscaped), Tail::Escaped);
        assert!(!Tail::Escaped.expects_cancel(Engine::Mysql));
        assert_eq!(after_park(&ExecuteError::ReadOnlyEscaped), AfterPark::Lost);
        let e = ExecuteError::ReadOnlyEscaped;
        let event = settle_failed(Some(1), Some(0), Engine::Mysql, &e, None);
        let Event::SettleFailed { message, .. } = event else {
            panic!("{event:?}");
        };
        assert_eq!(message, e.to_string());
    }

    /// A read parked at its cap shows its rows, not the error that ended it, and a read-only tab
    /// shows no `Disconnected`, so only the late failure can tell it that its read escaped.
    #[tokio::test]
    async fn an_escape_no_statement_told_is_reported_as_the_run_ends() {
        let escape = ExecuteError::ReadOnlyEscaped.to_string();
        // An export or a count is no run, and shows the error as its own end.
        for (id, told, want) in [
            (Some(7), Vec::new(), true),
            (Some(7), vec![escape.clone()], false),
            (None, Vec::new(), false),
        ] {
            let (_dir, spec) = lite();
            let options = |_: &dbento_core::ConnectionConfig| {
                let mut o = dbento_core::SessionOptions::default();
                o.force_read_only = true;
                o
            };
            let Ok(opened) = super::open_or_fix(&spec, options).await else {
                panic!("the SQLite file opens");
            };
            let mut session = Some(opened);
            let mut trail = dbento_core::RunTrail::default();
            trail.executed(0);
            let run = super::SettledRun { id, trail, told };
            let (events, seen) = async_channel::unbounded();
            super::finish(
                &mut session,
                &mut LostSettings::default(),
                Tail::Escaped,
                false,
                run,
                &events,
            )
            .await;
            assert!(session.is_none());
            let mut late = Vec::new();
            while let Ok(event) = seen.try_recv() {
                let Event::SettleFailed {
                    run_id,
                    stmt,
                    message,
                } = event
                else {
                    panic!("{event:?}");
                };
                late.push((run_id, stmt, message));
            }
            let expected = want.then(|| (Some(7), Some(0), escape.clone()));
            assert_eq!(late, Vec::from_iter(expected), "{id:?}");
        }
    }

    /// The reason a closed session gives is read apart from the statement's own report, so it
    /// may not promise a rollback that the report leaves open.
    #[tokio::test]
    async fn a_session_closed_at_the_cap_promises_a_rollback_only_where_it_is_sure() {
        for (sql, want) in [
            (
                "VACUUM INTO 'copy.db'",
                "the statement was still running when the row limit was hit, so it was stopped; \
                 part of its changes may have been saved",
            ),
            (
                "INSERT INTO t VALUES (1)",
                "the statement was still running when the row limit was hit, so it was stopped \
                 and any writes it made were rolled back",
            ),
        ] {
            let (_dir, spec) = lite();
            let options =
                |_: &dbento_core::ConnectionConfig| dbento_core::SessionOptions::default();
            let Ok(opened) = super::open_or_fix(&spec, options).await else {
                panic!("the SQLite file opens");
            };
            let mut session = Some(opened);
            let mut trail = RunTrail::default();
            trail.executed(0);
            trail.wrote(0, sql);
            let run = SettledRun {
                id: Some(1),
                trail,
                told: Vec::new(),
            };
            let (events, _seen) = async_channel::unbounded();
            let tail = Tail::StoppedAtCap;
            let end = super::finish(
                &mut session,
                &mut LostSettings::default(),
                tail,
                false,
                run,
                &events,
            )
            .await;
            let super::Settled::Gone(gone) = end else {
                panic!("the session stays open");
            };
            assert_eq!(gone.reason.as_deref(), Some(want), "{sql}");
        }
    }

    #[test]
    fn an_escape_the_close_tells_replaces_the_reason_and_is_told_once() {
        let e = ExecuteError::ReadOnlyEscaped;
        let text = e.to_string();
        let mut gone = Gone {
            reason: Some(CUT_READ_ONLY.to_owned()),
            also: None,
            kept: None,
        };
        gone.learn(&e, &text, &[]);
        assert_eq!((gone.reason, gone.also), (Some(text.clone()), None));
        // An earlier write nobody confirmed stays told, so the escape comes after it.
        let mut gone = Gone {
            reason: None,
            also: None,
            kept: None,
        };
        gone.learn(&e, &text, &[]);
        assert_eq!((gone.reason, gone.also), (None, Some(text)));
    }

    /// The close's error says which write is in doubt, so the notice keeps why the session closed
    /// and must not call the last write, whose end is known, unconfirmed.
    #[tokio::test]
    async fn a_close_that_names_the_write_in_doubt_keeps_the_reason() {
        let stop = ExecuteError::StoppedAtDrainCap.to_string();
        let earlier = "an earlier statement failed: boom; it may stand";
        let mut e = ExecuteError::answer_lost(earlier, false);
        if let ExecuteError::AnswerLost { doubt_told, .. } = &mut e {
            *doubt_told = true;
        }
        let mut gone = Gone {
            reason: Some(stop.clone()),
            also: None,
            kept: None,
        };
        gone.learn(&e, &e.to_string(), &[]);
        let (events, seen) = async_channel::unbounded();
        gone.report(false, &std::sync::Mutex::default(), &events)
            .await;
        let Ok(Event::Disconnected { reason }) = seen.try_recv() else {
            panic!("no notice");
        };
        assert_eq!(
            reason,
            format!("{stop}. Closing it also reported: {earlier}")
        );
    }

    /// The fence's verdict tells its own doubt, so the notice keeps why the session closed and
    /// must not call the last write unconfirmed a second time.
    #[tokio::test]
    async fn a_fence_verdict_the_close_tells_keeps_the_reason_and_doubts_once() {
        for text in [
            "the batch ended Dbento's transaction; writes of the batch may have committed, so \
             check before running it again",
            "Dbento could not confirm how the batch ended after cutting its result, so the \
             session was closed; writes of the batch may have committed, so check before running \
             it again",
        ] {
            let mut e = ExecuteError::read_only(text);
            if let ExecuteError::ReadOnlyViolation { unconfirmed, .. } = &mut e {
                *unconfirmed = true;
            }
            let mut run = SettledRun {
                id: Some(1),
                ..SettledRun::default()
            };
            run.trail.executed(0);
            run.trail.wrote(0, "EXEC p");
            let Event::SettleFailed { message, stmt, .. } =
                late(&mut run, Engine::Mssql, &e, false)
            else {
                panic!("no late failure");
            };
            assert_eq!(stmt, Some(0));
            let mut gone = Gone {
                reason: Some(CUT_READ_ONLY.to_owned()),
                also: None,
                kept: None,
            };
            gone.learn(&e, &message, &[]);
            let (events, seen) = async_channel::unbounded();
            gone.report(false, &std::sync::Mutex::default(), &events)
                .await;
            let Ok(Event::Disconnected { reason }) = seen.try_recv() else {
                panic!("no notice");
            };
            let want =
                format!("{CUT_READ_ONLY}. Closing it also reported: read-only session: {text}");
            assert_eq!(reason, want);
        }
    }

    #[test]
    fn a_cancel_in_the_settle_is_told_unless_the_stop_explains_it() {
        let capped = StatementEnd::Truncated(Outcome::complete(1));
        let stopped = |reason| StatementEnd::Stopped { rows: 1, reason };
        let told = |end: &StatementEnd, writes, engine| {
            let tail = Tail::of(end, writes).expect("a cut leaves a tail");
            !tail.expects_cancel(engine)
        };
        let pg = Engine::Postgres;
        assert!(!told(&capped, Writes::No, pg));
        for writes in [Writes::Yes, Writes::Unknown] {
            assert!(told(&capped, writes, pg));
            assert!(told(&stopped(StopReason::MemoryBudget), writes, pg));
            for reason in [StopReason::User, StopReason::NewRun, StopReason::Closed] {
                assert!(!told(&stopped(reason), writes, pg));
            }
            assert!(!told(&capped, writes, Engine::Surrealdb));
        }
        assert!(Tail::Answered.expects_cancel(pg));
        assert!(!Tail::Answered.expects_cancel(Engine::Mssql));
        assert!(!Tail::Clean.expects_cancel(pg));
    }

    #[test]
    fn a_failed_read_after_the_park_ends_by_its_kind() {
        assert_eq!(after_park(&ExecuteError::Timeout), AfterPark::Expired);
        assert_eq!(after_park(&ExecuteError::Cancelled), AfterPark::Truncated);
        assert_eq!(after_park(&ExecuteError::SessionClosed), AfterPark::Lost);
        assert_eq!(after_park(&ExecuteError::WriteUnconfirmed), AfterPark::Lost);
        for (open, want) in [(false, AfterPark::Lost), (true, AfterPark::Failed)] {
            let e = ExecuteError::answer_lost("lost", open);
            assert_eq!(after_park(&e), want);
        }
        assert_eq!(
            after_park(&ExecuteError::StoppedAtDrainCap),
            AfterPark::Lost
        );
        assert_eq!(after_park(&ExecuteError::ResultExpired), AfterPark::Idle);
        assert_eq!(
            after_park(&ExecuteError::SessionEnded {
                reason: "lost".to_owned()
            }),
            AfterPark::Lost
        );
        assert_eq!(
            after_park(&ExecuteError::database("57P01", "terminating connection")),
            AfterPark::Lost
        );
        assert_eq!(
            after_park(&ExecuteError::database("1146", "no such table")),
            AfterPark::Failed
        );
    }

    #[test]
    fn a_lost_session_carries_the_cores_reason() {
        for (reason, kept) in [
            (
                dbento_core::KEPT_WITHOUT_TRANSACTIONS,
                Some(dbento_core::KEPT_WITHOUT_TRANSACTIONS),
            ),
            (
                dbento_core::LOST_BLOCK_UNKNOWN,
                Some(dbento_core::LOST_BLOCK_UNKNOWN),
            ),
            (dbento_core::READ_ONLY_STOPPED, None),
        ] {
            let e = ExecuteError::SessionEnded {
                reason: reason.to_owned(),
            };
            let want = Tail::Lost {
                reason: Some(e.to_string()),
                kept,
            };
            assert_eq!(Tail::lost(&e), want);
            assert_eq!(Tail::of(&StatementEnd::Failed(e), Writes::No), Some(want));
        }
        // The cap's own words depend on the engine, so they are left to `finish`.
        assert_eq!(
            Tail::lost(&ExecuteError::StoppedAtDrainCap),
            Tail::StoppedAtCap
        );
    }
}
