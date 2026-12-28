//! The DuckDB worker: one OS thread owns a session's lease and serves the SQLite driver's
//! request and event protocol, splitting each script itself and preparing at `Execute`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use ::duckdb::arrow::array::{Array, AsArray};
use ::duckdb::arrow::datatypes::{DataType, Int64Type, Schema};
use ::duckdb::{Connection, Statement};
use tokio::sync::{mpsc, oneshot};

use super::cancel::DuckCancel;
use super::classify::{duckdb_classification, duckdb_sets_session};
use super::lex::{Answer, answer, commits, moves_sequence, rerun, stop_undoes, writes_as_read};
use super::registry::Lease;
use super::render::Renderer;
use super::replay;
use crate::classify::leading_keyword;
use crate::first_step::{FirstReply, StepFailed, Unreported, fail_first, owe};
use crate::introspect::quote_ident;
use crate::parse_stack::UNCHECKED;
use crate::ranges::statement_ranges;
use crate::session::{ExecuteError, Limits, OnTruncate, Outcome, Prepared, TruncatedBy, Writes};
use crate::txn::{TxnCell, TxnState};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ResultBatch};
use crate::workspace::Engine;

#[cfg(test)]
mod tests;

/// A catalog read or transaction command on the session's connection; handed `None` once the
/// lease is gone. It returns its answer unsent; the worker publishes, then sends it.
pub(crate) type Job = Box<dyn FnOnce(Option<&Connection>) -> Reply + Send>;
pub(crate) type Reply = Box<dyn FnOnce() + Send>;

pub(crate) enum Request {
    Script {
        sql: String,
        ctl: std_mpsc::Receiver<Ctl>,
        /// Holds each statement as a `Shared::wrapped` session does, for this script only.
        wrap: bool,
    },
    /// Answered once every earlier script has let go of its statements.
    Settle { done: oneshot::Sender<()> },
    /// Answered once the lease is dropped.
    Close { done: oneshot::Sender<()> },
    /// Run after every earlier script has let go, like `Settle`.
    Introspect(Job),
}

pub(crate) enum Ctl {
    Next {
        reply: oneshot::Sender<Option<Result<Prepared, ExecuteError>>>,
    },
    IsLast {
        reply: oneshot::Sender<bool>,
    },
    Execute {
        reply: FirstReply,
        events: mpsc::Sender<Event>,
        limits: Limits,
        /// Present under `OnTruncate::Park`: the worker waits on it at a row cut.
        resume: Option<std_mpsc::Receiver<Option<u64>>>,
        /// The stop guard's generation for this statement, taken when it was prepared.
        generation: u64,
        /// The session's statement timeout, counted from the worker's `begin`.
        timeout: Option<Duration>,
    },
}

pub(crate) enum Event {
    Batch(ResultBatch),
    Done(Outcome),
    /// A row cut under `OnTruncate::Park`: the worker holds the statement until resumed.
    Parked(Outcome),
    /// A kept failure that nobody reads is owed: by the worker when the send fails, else by the
    /// dropped stream that still held it.
    Failed(Failure),
}

/// Per-session state the async half and the worker share.
pub(crate) struct Shared {
    pub(crate) read_only: bool,
    /// Read-only on a writable instance: each script statement runs in a read-only transaction,
    /// and only once `replay::check` found nothing in it that a rollback would leave. Catalog
    /// reads run their fixed SQL without either.
    pub(crate) wrapped: bool,
    pub(crate) settings_changed: AtomicBool,
    /// The transaction state as the last probe found it; Idle until one publishes.
    pub(crate) txn: TxnCell,
    /// Whether statements are probed: a writable session that is not the AI's.
    pub(crate) probing: bool,
    /// The probe's SQL: always `PROBE` outside unit tests.
    pub(crate) probe: &'static str,
    /// Where a dropped write leaves its failure before it applied, for `settle` or `close`.
    pub(crate) unreported: Unreported,
}

impl Shared {
    pub(crate) fn new(read_only: bool, writable: bool, probing: bool) -> Self {
        Shared {
            read_only,
            wrapped: read_only && writable,
            settings_changed: AtomicBool::new(false),
            txn: TxnCell::new(TxnState::Idle),
            probing,
            probe: PROBE,
            unreported: Unreported::default(),
        }
    }
}

/// Qualified so a user macro of the same name in the temp or main schema cannot answer it.
pub(crate) const PROBE: &str = "SELECT system.main.current_transaction_id()";

/// Two fresh `SELECT system.main.current_transaction_id()` probes: equal ids Open, different
/// ids Idle, an aborted-transaction error Failed, any other error Unknown.
// The id is bound at prepare time, so in autocommit each probe gets its own transaction and
// id while an open transaction gives both the same one. Never `prepare_cached`.
pub(crate) fn txn_probe(conn: &Connection, sql: &str) -> TxnState {
    let id = || conn.query_row(sql, [], |r| r.get::<_, Option<u64>>(0));
    match (id(), id()) {
        (Ok(Some(a)), Ok(Some(b))) => {
            if a == b {
                TxnState::Open
            } else {
                TxnState::Idle
            }
        }
        (Err(e), _) | (_, Err(e)) if e.to_string().contains("Current transaction is aborted") => {
            TxnState::Failed
        }
        (Ok(_) | Err(_), Ok(_) | Err(_)) => TxnState::Unknown,
    }
}

/// Serves requests until the session drops its sender. After `Close`, or a statement or job
/// that closes the session, the lease is gone, the cell of a probing session is closed and
/// every later script call is `SessionClosed`.
pub(crate) fn serve(
    lease: Lease,
    shared: &Shared,
    cancel: &DuckCancel,
    requests: std_mpsc::Receiver<Request>,
) {
    let mut lease = Some(lease);
    for request in requests {
        match request {
            Request::Script { sql, ctl, wrap } => {
                let hold = Hold::of(shared, wrap);
                if lease
                    .as_ref()
                    .is_some_and(|l| serve_script(l.conn(), shared, hold, cancel, &sql, &ctl))
                {
                    lease = None;
                    close_cell(shared);
                }
                ctl.iter().for_each(|msg| msg.reject());
            }
            Request::Settle { done } => {
                let _ = done.send(());
            }
            Request::Close { done } => {
                lease = None;
                close_cell(shared);
                let _ = done.send(());
            }
            Request::Introspect(job) => {
                let reply = job(lease.as_ref().map(Lease::conn));
                // Published before the answer, so the caller reads the state the job left.
                if lease
                    .as_ref()
                    .is_some_and(|l| publish_probe(l.conn(), shared))
                {
                    lease = None;
                }
                reply();
            }
        }
    }
}

/// How one script is held to read-only: `wrapped` runs each statement in its own read-only
/// transaction and refuses one whose effect that transaction's rollback would leave, and
/// `read_only` reports refusals as read-only violations. Neither holds a file the statement
/// writes or reads.
#[derive(Clone, Copy)]
struct Hold {
    wrapped: bool,
    read_only: bool,
}

impl Hold {
    /// The session's own hold, with `wrap` adding a read-only transaction and the check per statement.
    fn of(shared: &Shared, wrap: bool) -> Hold {
        Hold {
            wrapped: shared.wrapped || wrap,
            read_only: shared.read_only || wrap,
        }
    }
}

/// Probes and publishes on a probing session; a probe that cannot tell closes the cell
/// rather than guess. Returns whether the session must close.
fn publish_probe(conn: &Connection, shared: &Shared) -> bool {
    if !shared.probing {
        return false;
    }
    let state = txn_probe(conn, shared.probe);
    if state == TxnState::Unknown {
        shared.txn.close();
    } else {
        shared.txn.publish(state);
    }
    state == TxnState::Unknown
}

/// A closed probing session reads Unknown; a read-only session's cell stays Idle.
fn close_cell(shared: &Shared) {
    if shared.probing {
        shared.txn.close();
    }
}

impl Ctl {
    /// Answers as a closed session does.
    fn reject(self) {
        match self {
            Ctl::Next { reply } => drop(reply.send(Some(Err(ExecuteError::SessionClosed)))),
            Ctl::IsLast { reply } => drop(reply.send(true)),
            Ctl::Execute { reply, .. } => {
                drop(reply.send(Err(StepFailed::read(ExecuteError::SessionClosed))));
            }
        }
    }
}

/// `Next` hands out the next split statement, classified on its own text, and keeps it as
/// `current`; nothing reaches DuckDB until `Execute`, so a skipped statement never runs.
/// Returns `true` at once when a statement asks for the session to close.
fn serve_script(
    conn: &Connection,
    shared: &Shared,
    hold: Hold,
    cancel: &DuckCancel,
    sql: &str,
    ctl: &std_mpsc::Receiver<Ctl>,
) -> bool {
    let ranges = statement_ranges(Engine::Duckdb, sql);
    let mut handed = 0usize;
    let mut current: Option<String> = None;
    // A refused statement ends the script: later `Next` calls find nothing.
    let mut ended = false;
    for msg in ctl.iter() {
        match msg {
            Ctl::Next { reply } => {
                current = ranges
                    .get(handed)
                    .filter(|_| !ended)
                    .map(|r| sql[r.clone()].trim().to_owned());
                handed += usize::from(current.is_some());
                let item = current.clone().map(|text| {
                    let classification =
                        duckdb_classification(&text).map_err(|_| ExecuteError::Unsupported {
                            reason: UNCHECKED.to_owned(),
                        })?;
                    // Each statement already runs in its own read-only transaction.
                    if hold.wrapped && classification.transaction_control {
                        return Err(ExecuteError::TransactionControl {
                            reason: "transaction control is not available in a read-only \
                                     session; each statement runs in its own read-only \
                                     transaction"
                                .to_owned(),
                        });
                    }
                    Ok(Prepared {
                        classification,
                        sql: text,
                        column_count: None,
                    })
                });
                if matches!(item, Some(Err(_))) {
                    ended = true;
                    current = None;
                }
                let _ = reply.send(item);
            }
            Ctl::IsLast { reply } => drop(reply.send(ended || handed >= ranges.len())),
            Ctl::Execute {
                reply,
                events,
                limits,
                resume,
                generation,
                timeout,
            } => match current.take() {
                Some(text) => {
                    let job = StatementJob {
                        text: &text,
                        generation,
                        timeout,
                        limits,
                        resume,
                    };
                    if run_statement(conn, shared, hold, cancel, job, reply, &events) {
                        return true;
                    }
                }
                None => drop(reply.send(Err(StepFailed::read(ExecuteError::SessionClosed)))),
            },
        }
    }
    false
}

/// One statement as `Execute` asked for it.
struct StatementJob<'a> {
    text: &'a str,
    generation: u64,
    timeout: Option<Duration>,
    limits: Limits,
    resume: Option<std_mpsc::Receiver<Option<u64>>>,
}

/// A statement's failure, and whether the open transaction was lost with it.
pub(super) struct Failure {
    pub(super) step: StepFailed,
    pub(super) undid: bool,
}

impl Failure {
    /// Owes the failure nobody read to the session. The stop of a result that was given up is no
    /// news by itself, so one that undid the transaction is owed as that.
    pub(super) fn owe(self, unreported: &Unreported) {
        let stopped = matches!(
            self.step.error,
            ExecuteError::Cancelled | ExecuteError::Timeout
        );
        if self.undid && stopped {
            owe(unreported, stop_undid_transaction());
        } else if self.step.keeps_failure {
            owe(unreported, self.step.error);
        }
    }
}

/// How one statement's row loop ended, with what `run_statement` reports once the transaction
/// state is published. `abandoned` says that the stream was dropped, so only a kept failure is.
struct Ending {
    truncated: bool,
    abandoned: bool,
    result: Result<Outcome, ExecuteError>,
}

/// The first step's answer while `execute` still owes it, and whether the statement has
/// applied, which a failure after that point must not report as lost.
struct FirstAnswer {
    reply: Option<FirstReply>,
    applied: bool,
    /// It is `Late`, so its failure is kept whatever its classification says.
    late: bool,
}

impl FirstAnswer {
    fn new(reply: FirstReply) -> FirstAnswer {
        FirstAnswer {
            reply: Some(reply),
            applied: false,
            late: false,
        }
    }
}

/// What the text says of a statement that DuckDB saves only with its last step.
#[derive(Clone, Copy, Default)]
struct Late {
    /// A write in its WITH hands its rows to the query.
    write: bool,
    /// A stop surely undoes that write, so it has surely not applied before the first step.
    undone: bool,
    /// It moves a sequence inside an open transaction, which an early end would abort.
    sequence: bool,
}

impl Late {
    fn of(text: &str, hold: Hold, before: TxnState) -> Late {
        if hold.wrapped || hold.read_only {
            return Late::default();
        }
        let write = writes_as_read(text);
        Late {
            write,
            undone: write && stop_undoes(text),
            sequence: before == TxnState::Open && moves_sequence(text),
        }
    }

    /// Whether the rows are read to their end however early the caller stops listening.
    fn finishes(self) -> bool {
        self.write || self.sequence
    }
}

/// The error of a cut that made DuckDB undo the open transaction: a statement that changed
/// anything, a sequence included, aborts it when it is not read to its end.
fn cut_undid_transaction() -> ExecuteError {
    ExecuteError::database(
        "TransactionContext",
        "the result ended early, so DuckDB undid the open transaction: nothing since BEGIN was \
         saved. Roll back, then run it again without a row limit",
    )
}

/// The error of a stop, while a result nobody wanted was read on, that undid the transaction.
fn stop_undid_transaction() -> ExecuteError {
    ExecuteError::database(
        "TransactionContext",
        "the statement was stopped before its end, so DuckDB undid the open transaction: nothing \
         since BEGIN was saved. Roll back before you go on",
    )
}

/// What the error of a write that Dbento panicked on adds.
const PANICKED: &str = "it may have been saved; check before running it again";

/// Runs one statement under a panic guard. The columns reply lives outside the guarded
/// closure, so a failure before it goes out answers `Execute` and one after is an event.
/// A write's failure before it applied is kept for the session when its caller is gone.
/// Returns whether the session must close.
fn run_statement(
    conn: &Connection,
    shared: &Shared,
    hold: Hold,
    cancel: &DuckCancel,
    job: StatementJob<'_>,
    reply: FirstReply,
    events: &mpsc::Sender<Event>,
) -> bool {
    let text = job.text;
    let before = shared.txn.get();
    let commit = !hold.wrapped && !hold.read_only && commits(text);
    // Only a writable hold can lose a write; a parse that cannot tell counts as one.
    let may_write = || {
        commit
            || !hold.read_only
                && duckdb_classification(text).map_or(true, |c| c.writes != Writes::No)
    };
    let unsent = |error: ExecuteError| StepFailed {
        error,
        keeps_failure: may_write(),
    };
    let failed = |error: ExecuteError, answer: &FirstAnswer| StepFailed {
        error,
        keeps_failure: !answer.applied && (answer.late || may_write()),
    };
    // DuckDB answers the COMMIT of a failed transaction as if it had saved it, so the state is
    // asked first. Nothing runs yet, so no interrupt can reach the probe.
    let failed_block = commit
        && match if shared.probing {
            before
        } else {
            txn_probe(conn, shared.probe)
        } {
            TxnState::Failed => true,
            TxnState::Idle | TxnState::Open => false,
            TxnState::Unknown => {
                let error = ExecuteError::Unsupported {
                    reason: "DuckDB did not say whether the transaction can still be saved, so \
                             the COMMIT was not sent; roll back, or try again"
                        .to_owned(),
                };
                fail_first(reply, unsent(error), &shared.unreported);
                return false;
            }
        };
    // The statement is stoppable from here until `end`; a cancel that already reached it
    // answers before anything runs.
    let handle = conn.interrupt_handle();
    let deadline = job.timeout.map(|t| Instant::now() + t);
    if let Err(stop) = cancel.begin(
        job.generation,
        deadline,
        Arc::new(move || handle.interrupt()),
    ) {
        fail_first(reply, unsent(stop.into()), &shared.unreported);
        return false;
    }
    let limits = job.limits;
    // A wrapped session's statement starts its own read-only transaction before the prepare
    // and rolls it back on every exit, the statement's stream already dropped by then.
    if hold.wrapped
        && let Err(e) = conn.execute_batch("BEGIN TRANSACTION READ ONLY")
    {
        let error = stopped_or(cancel, &e, hold.read_only);
        drop(reply.send(Err(StepFailed::read(error))));
        cancel.end();
        // An interrupt late in the BEGIN can fail it with its transaction still open; without
        // a rollback every later wrapped BEGIN would fail. Harmless when none is open.
        let _ = conn.execute_batch("ROLLBACK");
        return false;
    }
    let mut answer = FirstAnswer::new(reply);
    let ran = catch_unwind(AssertUnwindSafe(|| {
        execute(conn, shared, hold, cancel, job, &mut answer, events)
    }));
    // Ended before the rollback, so no late fire can interrupt it.
    cancel.end();
    if hold.wrapped {
        let _ = conn.execute_batch("ROLLBACK");
    }
    // Published before the end goes out, so whoever hears of it reads this statement's state.
    let lost = publish_probe(conn, shared);
    let undid = before == TxnState::Open && shared.txn.get() == TxnState::Failed;
    let keep = |error| StepFailed {
        error,
        keeps_failure: true,
    };
    let failure = match ran {
        Ok(Ok(end)) => {
            // A cut that closes the session closes the cell before the end goes out, so no
            // reader of it sees the probed state on a session that is going away.
            let cut = end.truncated || end.abandoned;
            let closing = lost || (cut && limits.on_truncate == OnTruncate::Close);
            if closing {
                close_cell(shared);
            }
            let result = match end.result {
                Ok(_) if failed_block => Err(keep(ExecuteError::commit_rolled_back(
                    "TransactionContext",
                    "DuckDB",
                ))),
                Ok(_) if undid => Err(keep(cut_undid_transaction())),
                Ok(outcome) => Ok(outcome),
                Err(error) => Err(failed(error, &answer)),
            };
            match result {
                Ok(outcome) if !end.abandoned => {
                    let _ = events.blocking_send(Event::Done(outcome));
                }
                Ok(_) => {}
                Err(step) => {
                    let failure = Failure { step, undid };
                    tell(events, end.abandoned, failure, &shared.unreported);
                }
            }
            return closing;
        }
        Ok(Err(e)) => e,
        Err(panic) => {
            let error = ExecuteError::database("panic", panic_text(panic.as_ref()));
            // DuckDB itself did not fail, so it may have saved the write before the panic.
            match commit || (before != TxnState::Open && may_write()) {
                true => error.doubting(PANICKED),
                false => error,
            }
        }
    };
    let failure = Failure {
        step: failed(failure, &answer),
        undid,
    };
    match answer.reply.take() {
        Some(r) if r.is_closed() => failure.owe(&shared.unreported),
        Some(r) => fail_first(r, failure.step, &shared.unreported),
        None => tell(events, false, failure, &shared.unreported),
    }
    lost
}

/// Sends a failure to the statement's stream, or owes it to the session when the stream is `gone`
/// by now.
pub(super) fn tell(
    events: &mpsc::Sender<Event>,
    gone: bool,
    failure: Failure,
    unreported: &Unreported,
) {
    if gone {
        failure.owe(unreported);
    } else if let Err(mpsc::error::SendError(Event::Failed(failure))) =
        events.blocking_send(Event::Failed(failure))
    {
        failure.owe(unreported);
    }
}

/// Executes `text`, answers `reply` with its columns, then streams its rows; how it ended
/// comes back in the `Ending`.
fn execute(
    conn: &Connection,
    shared: &Shared,
    hold: Hold,
    cancel: &DuckCancel,
    job: StatementJob<'_>,
    answer: &mut FirstAnswer,
    events: &mpsc::Sender<Event>,
) -> Result<Ending, ExecuteError> {
    let StatementJob {
        text,
        limits,
        resume,
        ..
    } = job;
    let fail = |e: ::duckdb::Error| stopped_or(cancel, &e, hold.read_only);
    // `Next` already refused text it could not check, so a failure here only loses detail.
    let writes = duckdb_classification(text).map_or(Writes::Unknown, |c| c.writes);
    let leads = |words: &[&str]| {
        let word = leading_keyword(Engine::Duckdb, text);
        words.iter().any(|w| w.eq_ignore_ascii_case(word))
    };
    let late = Late::of(text, hold, shared.txn.get());
    answer.late = late.finishes();
    // The crate's `prepare` runs every statement but the last. The splitter hands over one at a
    // time, so this only holds the line if it ever does not.
    if rerun(text).statements > 1 {
        return Err(ExecuteError::Unsupported {
            reason: "DuckDB reads this text as several statements; run them one at a time"
                .to_owned(),
        });
    }
    if hold.wrapped {
        replay::check(conn, cancel, text)?;
    }
    let mut st = conn.prepare(text).map_err(fail)?;
    // Executing through `stream_arrow` fixes the schema and applies any write but a `late` one; a
    // SELECT does its work in `step`, so its runtime errors arrive there. Its start clears earlier
    // interrupts, so the guard hears of it at once, whether it failed or not.
    let started = st.stream_arrow([]).map(drop);
    cancel.executed();
    // The crate refuses a VARIANT column inside `stream_arrow`, before any column name is
    // known, so the refusal names the column by its position.
    if let Err(::duckdb::Error::FromSqlConversionFailure(idx, ::duckdb::types::Type::Variant, _)) =
        &started
    {
        // The crate looks before it runs an INSERT, UPDATE or DELETE, and after it ran a MERGE.
        // One in the WITH of a query is undone, when all of them stream. Any other behind a WITH
        // is told from neither, so it is left in doubt.
        let applied = leads(&["MERGE"]);
        let undone = if late.undone {
            "; nothing the statement changed was saved"
        } else {
            ""
        };
        let reason = format!(
            "column {} has type `VARIANT`, which Dbento cannot display yet; \
             select it with `CAST(… AS VARCHAR)` instead{}{undone}",
            idx + 1,
            kept(applied)
        );
        if late.undone || leads(&["INSERT", "UPDATE", "DELETE"]) {
            return Err(ExecuteError::Unsupported { reason });
        }
        answer.applied = applied;
        return Err(ExecuteError::unreadable(reason, applied));
    }
    started.map_err(fail)?;
    answer.applied = !late.finishes();
    if duckdb_sets_session(text) {
        shared.settings_changed.store(true, Ordering::SeqCst);
    }
    // Execution start may have cleared the cancel's every fire, so a read the cancel reached
    // fails here rather than after its columns; a write already applied its changes, unless it
    // surely waits for its last step.
    if (writes == Writes::No || late.undone)
        && let Some(stop) = cancel.stopped()
    {
        return Err(stop.into());
    }
    let schema = st.schema();
    if let Some(counts) = status(text, &schema) {
        let mut affected = 0u64;
        while let Some(chunk) = st.step().map_err(fail)? {
            if counts && let Some(column) = chunk.column(0).as_primitive_opt::<Int64Type>() {
                affected += column.iter().flatten().map(i64::cast_unsigned).sum::<u64>();
            }
        }
        send_columns(answer, Vec::new());
        return Ok(Ending {
            truncated: false,
            abandoned: false,
            result: Ok(outcome(0, counts.then_some(affected), None)),
        });
    }
    // DuckDB applied any other write as it started, but only a parsed one surely changed data; a
    // CALL or a text nobody could check may have.
    let applied = late.write || (writes == Writes::Yes && !leads(&["CALL"]));
    let mut renderers = Vec::with_capacity(schema.fields().len());
    for (i, field) in schema.fields().iter().enumerate() {
        match Renderer::for_column(&st.column_logical_type(i), field.data_type()) {
            Ok(r) => renderers.push(r),
            Err(u) => {
                // Read to its end first, so that it is true that the changes were applied.
                if late.finishes() {
                    while st.step().map_err(fail)?.is_some() {}
                    answer.applied = true;
                }
                let name = quote_ident(Engine::Duckdb, field.name());
                let reason = format!(
                    "column `{name}` has type `{}`, which Dbento cannot display yet; \
                     select `CAST({name} AS VARCHAR)` instead{}",
                    u.type_text,
                    kept(applied)
                );
                return Err(ExecuteError::unreadable(reason, applied));
            }
        }
    }
    let columns = schema
        .fields()
        .iter()
        .zip(&renderers)
        .map(|(f, r)| ColumnInfo::new(f.name(), r.type_text(), None))
        .collect();
    send_columns(answer, columns);
    let rows = Rows {
        stmt: &st,
        renderers: &renderers,
        fail: &fail,
        applied,
        finishes: late.finishes(),
    };
    let (ending, ended) = stream_rows(&rows, limits, events, resume.as_ref());
    answer.applied |= ended;
    Ok(ending)
}

/// An executed statement whose rows are to be sent.
struct Rows<'a> {
    stmt: &'a Statement<'a>,
    renderers: &'a [Renderer],
    /// Words a database error.
    fail: &'a dyn Fn(::duckdb::Error) -> ExecuteError,
    /// The statement surely changed data, at its start or with its last step.
    applied: bool,
    /// The rest is read whatever ends the sending, since DuckDB saves it with the last step.
    finishes: bool,
}

/// What an unreadable result adds when its statement surely ran.
fn kept(applied: bool) -> &'static str {
    match applied {
        true => "; the statement's changes were applied",
        false => "",
    }
}

/// Sends the rows of an executed result over the depth-1 channel and returns the outcome
/// unsent, stopping at a row or byte cut or a dropped stream. Under `Park` a row cut waits on
/// `resume` for more allowance. The rows left then are discarded, except that a statement which
/// `finishes` is first read to its end, and a failure there replaces the outcome. Also returns
/// whether the last step was reached.
fn stream_rows(
    rows: &Rows<'_>,
    mut limits: Limits,
    events: &mpsc::Sender<Event>,
    resume: Option<&std_mpsc::Receiver<Option<u64>>>,
) -> (Ending, bool) {
    let Rows {
        stmt,
        renderers,
        fail,
        applied,
        finishes,
    } = *rows;
    let mut builder = BatchBuilder::new(renderers.len());
    let mut scratch = vec![String::new(); renderers.len()];
    let (mut seen, mut cut, mut abandoned, mut failure) = (0u64, None, false, None);
    // Whether DuckDB has no step left, and whether that was its proper end.
    let (mut over, mut ended) = (false, false);
    'chunks: loop {
        let chunk = match stmt.step() {
            Ok(Some(chunk)) => chunk,
            Ok(None) => {
                (over, ended) = (true, true);
                break;
            }
            Err(e) => {
                over = true;
                failure = Some(fail(e));
                break;
            }
        };
        for row in 0..chunk.len() {
            // A row beyond a reached bound exists, so the result is truncated.
            cut = limits.cut(seen, builder.total_bytes());
            if cut == Some(TruncatedBy::Rows)
                && let Some(resume) = resume
            {
                // Hand over the rows so far and the cut, then hold this row until the stream
                // asks for more; a dropped stream fails the send or the receive.
                let flushed = builder.is_empty()
                    || events.blocking_send(Event::Batch(builder.finish())).is_ok();
                let parked = flushed
                    && events
                        .blocking_send(Event::Parked(outcome(seen, None, cut)))
                        .is_ok();
                match parked.then(|| resume.recv()) {
                    Some(Ok(more)) => {
                        limits.max_rows =
                            more.and_then(|m| limits.max_rows.map(|r| r.saturating_add(m)));
                        cut = limits.cut(seen, builder.total_bytes());
                    }
                    _ => {
                        abandoned = true;
                        break 'chunks;
                    }
                }
            }
            if cut.is_some() {
                break 'chunks;
            }
            // A cell whose bytes break its type's layout fails the statement rather than
            // showing a made-up value.
            let cells: Result<Vec<CellRef<'_>>, usize> = renderers
                .iter()
                .zip(scratch.iter_mut())
                .enumerate()
                .map(|(i, (r, s))| r.render(chunk.column(i).as_ref(), row, s).map_err(|_| i))
                .collect();
            let cells = match cells {
                Ok(cells) => cells,
                Err(i) => {
                    let reason = format!(
                        "column {} holds a malformed `{}` value{}",
                        i + 1,
                        renderers[i].type_text(),
                        kept(applied)
                    );
                    failure = Some(ExecuteError::unreadable(reason, applied));
                    break 'chunks;
                }
            };
            let closed = builder.push_typed_row(&cells, |i| renderers[i].is_number());
            seen += 1;
            let full = builder.is_full().then(|| builder.finish());
            if closed
                .into_iter()
                .chain(full)
                .any(|b| events.blocking_send(Event::Batch(b)).is_err())
            {
                abandoned = true;
                break 'chunks;
            }
        }
    }
    if failure.is_none()
        && !abandoned
        && !builder.is_empty()
        && events
            .blocking_send(Event::Batch(builder.finish()))
            .is_err()
    {
        abandoned = true;
    }
    // The rows so far are out by now, so the user sees them while the rest is read.
    while finishes && !over {
        match stmt.step() {
            Ok(Some(_)) => {}
            Ok(None) => (over, ended) = (true, true),
            Err(e) => {
                over = true;
                failure = Some(fail(e));
            }
        }
    }
    let ending = Ending {
        truncated: cut.is_some(),
        abandoned,
        result: failure.map_or_else(|| Ok(outcome(seen, None, cut)), Err),
    };
    (ending, ended)
}

fn send_columns(answer: &mut FirstAnswer, columns: Vec<ColumnInfo>) {
    if let Some(r) = answer.reply.take() {
        let _ = r.send(Ok(columns));
    }
}

fn outcome(rows: u64, rows_affected: Option<u64>, cut: Option<TruncatedBy>) -> Outcome {
    Outcome {
        rows,
        truncated: cut.is_some(),
        rows_affected,
        truncated_by: cut,
        extra_results: 0,
        rolled_back: false,
        consumed_capacity: None,
    }
}

/// `Some(counts)` when the result is DuckDB's status shape rather than rows: a lone
/// `Count BIGINT` or `Success BOOLEAN` from a statement that does not return rows. `counts` says
/// that its values are the rows the statement wrote.
fn status(text: &str, schema: &Schema) -> Option<bool> {
    let [field] = &schema.fields()[..] else {
        return None;
    };
    let count = match (field.name().as_str(), field.data_type()) {
        ("Count", DataType::Int64) => true,
        ("Success", DataType::Boolean) => false,
        _ => return None,
    };
    match answer(text) {
        Answer::Rows => None,
        Answer::Count => Some(count),
        Answer::Done => Some(false),
    }
}

/// Runs a catalog read as a statement of its own `generation`: bounded by `timeout` and
/// stoppable until it returns. It never parks, so the guard's re-firing stays on until `end`.
pub(crate) fn run_read<T>(
    conn: &Connection,
    cancel: &DuckCancel,
    generation: u64,
    timeout: Option<Duration>,
    read_only: bool,
    read: impl FnOnce(&Connection) -> ::duckdb::Result<T>,
) -> Result<T, ExecuteError> {
    let handle = conn.interrupt_handle();
    let deadline = timeout.map(|t| Instant::now() + t);
    cancel.begin(generation, deadline, Arc::new(move || handle.interrupt()))?;
    let answer = match catch_unwind(AssertUnwindSafe(|| read(conn))) {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(stopped_or(cancel, &e, read_only)),
        Err(panic) => Err(ExecuteError::database("panic", panic_text(panic.as_ref()))),
    };
    cancel.end();
    answer
}

/// A stopped statement's error is its stop, whatever DuckDB's text; any other maps as usual.
pub(super) fn stopped_or(
    cancel: &DuckCancel,
    e: &::duckdb::Error,
    read_only: bool,
) -> ExecuteError {
    cancel
        .stopped()
        .map_or_else(|| map_error(e, read_only), ExecuteError::from)
}

/// DuckDB's `<Class> Error: <message>` as code and message; on a read-only session its
/// read-only and lock refusals are `ReadOnlyViolation`.
pub(crate) fn map_error(e: &::duckdb::Error, read_only: bool) -> ExecuteError {
    map_message(e.to_string(), read_only)
}

/// `map_error` for an error's text.
pub(super) fn map_message(text: String, read_only: bool) -> ExecuteError {
    let refused = [
        "attached in read-only mode",
        "transaction is launched in read-only mode",
        "the configuration has been locked",
    ]
    .iter()
    .any(|t| text.contains(t))
        || text.starts_with("Permission Error");
    if read_only && refused {
        return ExecuteError::read_only(text);
    }
    // A class is a few capitalised words ("Catalog", "Invalid Input"), never a sentence.
    match text.split_once(" Error: ") {
        Some((class, message))
            if !class.is_empty()
                && class.len() <= 32
                && class.chars().all(|c| c.is_ascii_alphabetic() || c == ' ') =>
        {
            ExecuteError::database(class, message)
        }
        _ => ExecuteError::database(String::new(), text),
    }
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "the DuckDB worker panicked".to_owned())
}
