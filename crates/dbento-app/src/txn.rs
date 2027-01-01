//! Manual-transaction bookkeeping shared by the runner and the query tab: which state
//! changes are worth reporting, what a lost session refuses, the idle clock that rolls a
//! forgotten transaction back, and the words the tab shows. Pure, so no gpui here.

use dbento_core::{Engine, LOST_BLOCK_UNKNOWN, TransactionMode, TxnState};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// How long an open transaction may sit untouched before the tab rolls it back.
pub const IDLE_ROLLBACK: Duration = Duration::from_secs(15 * 60);
/// How long before the idle rollback the tab starts warning.
pub const IDLE_WARNING: Duration = Duration::from_secs(60);
/// How often the tab's idle clock is read.
pub const TXN_TICK: Duration = Duration::from_secs(1);

/// Why the mode switch is off on a read-only connection.
pub const MODE_READ_ONLY: &str = "Read-only connections cannot hold a manual transaction.";
/// Why the mode switch is off on a table tab.
pub const MODE_BROWSE: &str = "Table tabs save their edits in their own transaction.";
/// Why Save of staged edits is refused while a transaction is open.
pub const SAVE_IN_TXN: &str = "Commit or roll back the transaction before saving edits.";
/// Why Save is refused over rows that the open transaction itself loaded.
pub const ROWS_IN_OPEN_TXN: &str = "These rows were loaded in the open transaction, so edits here cannot be saved. Copy what you typed, commit or roll back, then run the table again.";
/// Shown after the idle clock rolled a transaction back.
pub const IDLE_ROLLED_BACK: &str = "The transaction was rolled back after 15 minutes idle.";
/// Shown when the connection broke during COMMIT.
pub const COMMIT_UNKNOWN: &str = "The connection broke during COMMIT, so whether it committed is unknown. Check the data before going on.";
/// Shown when the session closed before the database confirmed a write outside a transaction.
pub const WRITE_UNCONFIRMED: &str = "The connection closed, so the last write may or may not have been saved. Check the data before running it again.";
/// Shown when the session closed under a statement that may have committed its transaction.
pub const COMMIT_UNCONFIRMED: &str = "The connection closed while committing, so the changes may or may not have been saved. Check the data before running it again.";
/// Shown when the run after an unconfirmed commit is refused, once.
pub const COMMIT_UNCONFIRMED_REFUSED: &str = "This run did not start, because the last transaction may or may not have been saved. Check the data, then run again.";
/// Shown when a statement that did not finish took the whole transaction with it.
pub const TXN_UNDONE: &str = "Transaction rolled back: the last statement did not finish, and any earlier statements in the transaction were undone with it.";
/// Shown when the transaction is gone after a failed statement that may have committed it.
pub const TXN_UNSURE: &str = "The transaction ended when the last statement failed, so its changes may or may not have been saved. Check the data before running them again.";
/// Shown when Commit finds no open transaction.
pub const NOTHING_OPEN: &str = "No transaction is open, so there is nothing to commit.";
/// Why the mode cannot change while a transaction is open.
pub const MODE_TXN_OPEN: &str = "Commit or roll back the open transaction first.";
/// Closes every transaction-ended notice: the statements that did not run are the user's to rerun.
pub const RUN_AGAIN: &str = "Run them again to continue in a new transaction.";
/// Added to the ended notice on MySQL and MariaDB, where DDL is the usual reason a transaction ends.
pub const MYSQL_DDL_HINT: &str =
    "DDL commits the open transaction on MySQL and MariaDB; use Auto mode for DDL scripts.";
/// The mode switch's caveat on MySQL and MariaDB.
pub const MYSQL_LOCK_TABLES: &str =
    "Manual mode's START TRANSACTION releases LOCK TABLES; use Auto mode with LOCK TABLES.";

/// The wall clock the idle timer reads; tests inject their own.
pub type TxnClock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The real wall clock.
pub fn system_clock() -> TxnClock {
    Arc::new(SystemTime::now)
}

/// What the runner tells the tab about the session's transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxnReport {
    /// The block state; never `Unknown` in a sent report.
    pub state: TxnState,
    /// Statements executed while the block was open.
    pub statements: u64,
    /// When the block opened; `None` when idle.
    pub since: Option<SystemTime>,
}

impl TxnReport {
    /// No transaction open.
    pub const IDLE: TxnReport = TxnReport {
        state: TxnState::Idle,
        statements: 0,
        since: None,
    };

    /// A block is open, healthy or failed.
    pub fn open(&self) -> bool {
        is_open(self.state)
    }
}

fn is_open(state: TxnState) -> bool {
    matches!(state, TxnState::Open | TxnState::Failed)
}

/// Why the run after a lost transaction is refused once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The session was lost with a block open, which was rolled back.
    RolledBack {
        /// How many statements the block had run.
        statements: u64,
        /// The core's words when some of what they wrote may stand.
        kept: Option<&'static str>,
    },
    /// The session closed during the commit, so the changes may or may not have been saved.
    Unconfirmed,
}

/// The runner's memory of the last report sent, of a block Dbento began that no report shows
/// yet, of the statements since, and of a lost transaction still owed a refusal.
#[derive(Debug)]
pub struct TxnTrack {
    last: TxnReport,
    refusal: Option<Refusal>,
    began: bool,
    unreported: u64,
}

impl Default for TxnTrack {
    fn default() -> Self {
        TxnTrack {
            last: TxnReport::IDLE,
            refusal: None,
            began: false,
            unreported: 0,
        }
    }
}

impl TxnTrack {
    /// Folds in the state after `executed` more statements; returns a report only when it
    /// differs from the last one sent. `Unknown` tells nothing and keeps the last report.
    pub fn observe(
        &mut self,
        state: TxnState,
        executed: u64,
        now: SystemTime,
    ) -> Option<TxnReport> {
        // A state the engine cannot tell folds nothing, so its statements stay unreported.
        let next = self.fold(state, executed, now)?;
        self.unreported = 0;
        self.began &= state != TxnState::Idle;
        (next != self.last).then(|| {
            self.last = next;
            next
        })
    }

    /// The state after a Commit or Rollback, reported whether or not it changed.
    pub fn ended(&mut self, state: TxnState, now: SystemTime) -> TxnReport {
        self.began &= state != TxnState::Idle;
        if let Some(next) = self.fold(state, 0, now) {
            self.last = next;
        }
        self.last
    }

    /// Dbento began a block on the session, which no report may show yet.
    pub fn began(&mut self) {
        self.began = true;
    }

    /// A statement began executing since the last report.
    pub fn executing(&mut self) {
        self.unreported += 1;
    }

    /// The session died: returns the statements lost when a block was open or Dbento had
    /// begun one, and arms one refusal so the next run says so instead of silently starting
    /// afresh. `kept` is as in [`lost_text`].
    pub fn lost(&mut self, kept: Option<&'static str>) -> Option<u64> {
        let was = std::mem::replace(&mut self.last, TxnReport::IDLE);
        let unreported = std::mem::take(&mut self.unreported);
        let lost =
            (was.open() || std::mem::take(&mut self.began)).then_some(was.statements + unreported);
        self.began = false;
        if let Some(statements) = lost {
            self.refusal = Some(Refusal::RolledBack { statements, kept });
        }
        lost
    }

    /// The session died under a statement that may have committed: returns whether a block was
    /// open, and if so arms one refusal that never claims a rollback.
    pub fn unconfirmed(&mut self) -> bool {
        let open = self.lost(None).is_some();
        if open {
            self.refusal = Some(Refusal::Unconfirmed);
        }
        open
    }

    /// Takes the armed refusal, once.
    pub fn take_refusal(&mut self) -> Option<Refusal> {
        self.refusal.take()
    }

    /// Statements in the open block: the last open report's count plus those executed since;
    /// those executed since Dbento's begin when no report shows the block yet; else 0.
    pub fn open_statements(&self) -> u64 {
        if self.last.open() {
            self.last.statements + self.unreported
        } else if self.began {
            self.unreported
        } else {
            0
        }
    }

    /// Whether a block was open when last seen, reported or not.
    pub fn holds_block(&self) -> bool {
        self.last.open() || self.began
    }

    /// The last report sent.
    pub fn last(&self) -> TxnReport {
        self.last
    }

    // An open state extends an open last report's count and start; Idle resets; anything
    // the engine cannot tell yields nothing.
    fn fold(&self, state: TxnState, executed: u64, now: SystemTime) -> Option<TxnReport> {
        match state {
            TxnState::Idle => Some(TxnReport::IDLE),
            TxnState::Open | TxnState::Failed => {
                let (statements, since) = if self.last.open() {
                    (
                        self.last.statements + executed,
                        self.last.since.or(Some(now)),
                    )
                } else {
                    (executed, Some(now))
                };
                Some(TxnReport {
                    state,
                    statements,
                    since,
                })
            }
            TxnState::Unknown => None,
            _ => None,
        }
    }
}

/// What the idle clock asks of the tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleStep {
    /// Nothing to do.
    Quiet,
    /// Warn that the rollback comes in `left`.
    Warn {
        /// Time until the rollback.
        left: Duration,
    },
    /// Roll back now.
    RollBack,
}

/// Counts idle time from the transaction's last activity on the wall clock.
#[derive(Debug, Clone, Copy)]
pub struct IdleClock {
    last: SystemTime,
}

impl IdleClock {
    /// A clock whose last activity was at `last`.
    pub fn new(last: SystemTime) -> Self {
        IdleClock { last }
    }

    /// What to do at `now`. A wake far past the deadline rolls back at once; a clock that
    /// went backwards counts as no idle time.
    pub fn step(&self, now: SystemTime) -> IdleStep {
        let idle = now.duration_since(self.last).unwrap_or(Duration::ZERO);
        if idle >= IDLE_ROLLBACK {
            IdleStep::RollBack
        } else if idle >= IDLE_ROLLBACK - IDLE_WARNING {
            IdleStep::Warn {
                left: IDLE_ROLLBACK - idle,
            }
        } else {
            IdleStep::Quiet
        }
    }
}

/// How a requested Commit or Rollback resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxnOutcome {
    /// The transaction ended.
    Ended,
    /// It did not end; the message says why.
    Failed(String),
}

/// The tab's view of its transaction: the mode, the last report, the idle clock and anyone
/// waiting for a Commit or Rollback to resolve.
#[derive(Debug)]
pub struct TabTxn {
    mode: TransactionMode,
    report: TxnReport,
    clock: Option<IdleClock>,
    warning: Option<Duration>,
    waiters: Vec<async_channel::Sender<TxnOutcome>>,
    ending_commit: Option<bool>,
    held: bool,
}

impl TabTxn {
    /// An idle tab in `mode`.
    pub fn new(mode: TransactionMode) -> Self {
        TabTxn {
            mode,
            report: TxnReport::IDLE,
            clock: None,
            warning: None,
            waiters: Vec::new(),
            ending_commit: None,
            held: false,
        }
    }

    /// The tab's transaction mode.
    pub fn mode(&self) -> TransactionMode {
        self.mode
    }

    /// Sets the tab's transaction mode.
    pub fn set_mode(&mut self, mode: TransactionMode) {
        self.mode = mode;
    }

    /// The last report from the runner.
    pub fn report(&self) -> TxnReport {
        self.report
    }

    /// A transaction is open, healthy or failed.
    pub fn open(&self) -> bool {
        self.report.open()
    }

    /// A Commit or Rollback is on its way.
    pub fn ending(&self) -> bool {
        !self.waiters.is_empty()
    }

    /// Whether the end under way is a Commit (`true`) or a Rollback, or None when none is.
    pub fn ending_commit(&self) -> Option<bool> {
        self.ending_commit
    }

    /// Holds the idle clock still (`held`), as while a question about the transaction is up;
    /// a release restarts it from `now`, so the user gets the full idle time again.
    pub fn hold(&mut self, held: bool, now: SystemTime) {
        if self.held && !held {
            self.keep_open(now);
        }
        self.held = held;
        if held {
            self.warning = None;
        }
    }

    /// Time left before the idle rollback, while the warning shows.
    pub fn warning(&self) -> Option<Duration> {
        self.warning
    }

    /// Takes a runner report: an open one is activity and restarts the idle clock; a closed
    /// one resolves any waiting end.
    pub fn observe(&mut self, report: TxnReport, now: SystemTime) {
        self.report = report;
        self.warning = None;
        if report.open() {
            self.clock = Some(IdleClock::new(now));
        } else {
            self.clock = None;
            self.resolve(&TxnOutcome::Ended);
        }
    }

    /// Starts waiting for a Commit (`commit`) or Rollback; the receiver gets its outcome once.
    /// A waiter joining an end already under way keeps that end's way.
    pub fn begin_end(&mut self, commit: bool) -> async_channel::Receiver<TxnOutcome> {
        let (tx, rx) = async_channel::bounded(1);
        if self.waiters.is_empty() {
            self.ending_commit = Some(commit);
        }
        self.waiters.push(tx);
        rx
    }

    /// The Commit or Rollback failed; the transaction stays as it was.
    pub fn end_failed(&mut self, message: String) {
        self.resolve(&TxnOutcome::Failed(message));
    }

    /// The session died with `statements` in its open block; a waiting Commit or Rollback fails,
    /// since it never ran. `kept` is as in [`lost_text`].
    pub fn lost(&mut self, statements: u64, kept: Option<&str>) {
        self.resolve(&TxnOutcome::Failed(lost_text(statements, kept)));
    }

    /// The user chose to keep the transaction: restart the idle clock.
    pub fn keep_open(&mut self, now: SystemTime) {
        self.warning = None;
        if self.open() {
            self.clock = Some(IdleClock::new(now));
        }
    }

    /// Reads the idle clock; quiet when nothing is open or an end is already on its way.
    pub fn tick(&mut self, now: SystemTime) -> IdleStep {
        let step = match self.clock {
            Some(clock) if self.open() && !self.ending() && !self.held => clock.step(now),
            Some(_) | None => IdleStep::Quiet,
        };
        self.warning = match step {
            IdleStep::Warn { left } => Some(left),
            IdleStep::Quiet | IdleStep::RollBack => None,
        };
        step
    }

    fn resolve(&mut self, outcome: &TxnOutcome) {
        self.ending_commit = None;
        for tx in self.waiters.drain(..) {
            let _ = tx.try_send(outcome.clone());
        }
    }
}

/// Why the Auto / Manual switch is off, or `None` when it may be used.
pub fn mode_blocked(engine: Engine, read_only: bool, browses: bool) -> Option<String> {
    if !engine.capabilities().manual_transactions {
        Some(format!(
            "Manual transactions are not available on {} yet.",
            engine.name()
        ))
    } else if read_only {
        Some(MODE_READ_ONLY.to_owned())
    } else if browses {
        Some(MODE_BROWSE.to_owned())
    } else {
        None
    }
}

/// The mode switch's label and tooltip: why it is off, else an engine caveat, else none.
pub fn mode_tip(engine: Engine, blocked: Option<String>) -> Option<String> {
    blocked.or_else(|| (engine == Engine::Mysql).then(|| MYSQL_LOCK_TABLES.to_owned()))
}

/// The question's explanation for a statement that commits `statements` open statements.
pub fn commits_text(statements: u64) -> String {
    format!(
        "This statement commits the open transaction ({}) and cannot be rolled back. Run it?",
        statements_text(statements)
    )
}

/// `m:ss`, or `h:mm:ss` from an hour.
pub fn elapsed_text(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The toolbar's line for an open or failed transaction.
pub fn indicator_text(report: TxnReport, now: SystemTime) -> String {
    let word = match report.state {
        TxnState::Failed => "failed",
        TxnState::Idle | TxnState::Open | TxnState::Unknown => "open",
        _ => "open",
    };
    let elapsed = report
        .since
        .and_then(|since| now.duration_since(since).ok())
        .unwrap_or(Duration::ZERO);
    format!(
        "Transaction {word} \u{b7} {} \u{b7} {}",
        elapsed_text(elapsed),
        statements_text(report.statements)
    )
}

/// The core's words for a transaction lost on `engine` when nobody is left to say what it held:
/// MySQL and MariaDB have tables without transactions and procedures that commit.
pub fn kept_on(engine: Option<Engine>) -> Option<&'static str> {
    (engine == Some(Engine::Mysql)).then_some(LOST_BLOCK_UNKNOWN)
}

/// What the tab says when the connection dropped with a transaction open. `kept` is what the core
/// says of its writes when some may stand; without it all were rolled back.
pub fn lost_text(statements: u64, kept: Option<&str>) -> String {
    if let Some(kept) = kept {
        return format!(
            "Transaction lost: {kept}. The session's settings were reset. Run again to go on."
        );
    }
    let rolled = if statements == 1 {
        "its 1 statement was rolled back".to_owned()
    } else {
        format!("its {statements} statements were rolled back")
    };
    format!(
        "Transaction lost: the connection dropped, so {rolled} and the session's settings were reset. Run again to go on."
    )
}

/// What the tab says when the run after an unconfirmed commit is refused; `settings_lost` adds
/// that the session's own settings went with it, since this is then the only notice left.
pub fn refused_text(settings_lost: bool) -> String {
    if settings_lost {
        format!("{COMMIT_UNCONFIRMED_REFUSED} This session's USE/SET changes were lost too.")
    } else {
        COMMIT_UNCONFIRMED_REFUSED.to_owned()
    }
}

/// What the tab says when a manual run stopped before statement `stmt` (0-based) because
/// the transaction had ended.
pub fn ended_text(engine: Engine, stmt: usize) -> String {
    let next = stmt + 1;
    let at_statement = format!(
        "The transaction ended at statement {stmt}; statements {next} onward did not run. {RUN_AGAIN}"
    );
    // MySQL ends a transaction on DDL without a word, so its notice names the likely cause.
    // SQL Server learns the state only once a batch ends, so its notice names the batch.
    match engine {
        Engine::Mysql => format!("{at_statement} {MYSQL_DDL_HINT}"),
        Engine::Mssql => format!(
            "The transaction ended in the batch before statement {next}; statements {next} onward did not run. {RUN_AGAIN}"
        ),
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Duckdb
        | Engine::Dynamodb
        | Engine::Mongodb
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::S3
        | Engine::Libsql => at_statement,
    }
}

fn statements_text(n: u64) -> String {
    if n == 1 {
        "1 statement".to_owned()
    } else {
        format!("{n} statements")
    }
}
