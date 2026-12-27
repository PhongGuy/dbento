//! The DuckDB engine: one shared instance per database file, served to sessions as leases.
//!
//! Each session's lease lives on its own worker thread (`worker.rs`); the async half here
//! talks to it over the SQLite driver's channels.

mod cancel;
pub(crate) mod catalog;
pub(crate) mod classify;
mod lex;
mod registry;
mod render;
mod replay;
mod worker;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use ::duckdb::Connection;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};

pub(crate) use cancel::DuckCancel;
use cancel::WorkerGuard;
pub(crate) use lex::{Lead, rerun, stop_undoes};
use registry::Mode;
#[cfg(test)]
pub(crate) use replay::CHANGES;
use worker::{Ctl, Event, Job, Reply, Request, Shared};

use crate::first_step::{FirstStep, Unreported, commit_answer, take_unreported};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::reached::FileId;
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, DRAIN_CAP, Driver, ExecuteError, ExtendError,
    Limits, OnTruncate, Prepared, StreamItem,
};
use crate::txn::{TxnCell, TxnError, TxnState};
use crate::value::ColumnInfo;

/// Opens `path` read-write through the registry and lets go at once: whether a writable
/// session could open it now, with the registry's conflict and lock messages when not.
pub(crate) fn probe_read_write(path: &Path) -> Result<(), ConnectError> {
    registry::open(path, Mode::ReadWrite).map(drop)
}

/// The async handle to the worker thread that owns one session's lease.
pub(crate) struct DuckDriver {
    requests: std_mpsc::Sender<Request>,
    shared: Arc<Shared>,
    cancel: Arc<DuckCancel>,
    timeout: Option<Duration>,
    /// How long a settle or close waits before cutting the statement: `DRAIN_CAP` but in tests.
    drain: Duration,
    /// `current_database()` right after the open; None if it could not be read.
    opened_on: Option<String>,
    /// The identity of the file the shared instance opened; `None` when it is not known.
    file: Option<FileId>,
}

/// The async handle to one script on the worker.
pub(crate) struct DuckScript {
    ctl: std_mpsc::Sender<Ctl>,
    cancel: Arc<DuckCancel>,
    timeout: Option<Duration>,
    /// The prepared statement's generation, which `execute` runs it under.
    generation: u64,
    /// The session's transaction state, as the worker last published it.
    txn: TxnCell,
    /// Where a dropped execute leaves its write's failure before it applied.
    unreported: Unreported,
}

impl DuckScript {
    /// The session's transaction state after the last statement that ended.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.txn.get()
    }
}

/// How long `settle` and `close` wait, past `DRAIN_CAP`, for a cancelled statement to stop.
const INTERRUPT_WAIT: Duration = Duration::from_secs(1);

/// One statement's events, plus the resume sender a parked worker waits on.
pub(crate) struct DuckStream {
    events: mpsc::Receiver<Event>,
    resume: Option<std_mpsc::Sender<Option<u64>>>,
    parked: bool,
    /// Where a failure that arrived but was never read goes when the stream is dropped.
    unreported: Unreported,
}

/// Closes the channel before looking into it, so the worker keeps what it sends from then on,
/// and a failure that came before is owed here. An empty channel is not the end: a send that began
/// before the close can still arrive, at once, and only `Disconnected` rules that out.
impl Drop for DuckStream {
    fn drop(&mut self) {
        self.events.close();
        loop {
            match self.events.try_recv() {
                Ok(Event::Failed(failure)) => failure.owe(&self.unreported),
                Ok(Event::Batch(_) | Event::Done(_) | Event::Parked(_)) => {}
                Err(TryRecvError::Empty) => std::thread::yield_now(),
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }
}

impl DuckDriver {
    /// Whether a statement that changes session settings (SET, RESET, USE) has run.
    pub(crate) fn settings_changed(&self) -> bool {
        self.shared.settings_changed.load(Ordering::SeqCst)
    }

    /// Answered once every earlier script has let go; past the drain cap the running statement
    /// is cut, and the session closes if it has not stopped within `INTERRUPT_WAIT`, or if
    /// the cut stopped a dropped write, whose kept error is left for `settle` or `close`.
    async fn settle_worker(&mut self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Settle { done }).is_err() {
            return Err(ExecuteError::SessionClosed);
        }
        if self.answered(wait).await && !self.cut_a_write() {
            return Ok(());
        }
        self.close_behind();
        Err(ExecuteError::SessionClosed)
    }

    /// Whether a drain cap cut a dropped write or COMMIT whose error no one has reported yet.
    fn cut_a_write(&self) -> bool {
        let kept = self
            .shared
            .unreported
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        kept.as_ref().is_some_and(ExecuteError::closes_session)
    }

    /// Closes the session behind every queued request, without waiting for the worker.
    fn close_behind(&self) {
        let (done, _) = oneshot::channel();
        let _ = self.requests.send(Request::Close { done });
    }

    /// Runs `read` on the worker behind every earlier script, as a statement of its own
    /// generation: bounded by the session's timeout, stopped by its cancel, and its errors
    /// mapped as a statement's are.
    pub(crate) async fn introspect<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Connection) -> ::duckdb::Result<T> + Send + 'static,
    ) -> Result<T, IntrospectError> {
        // An earlier statement's drain error is that statement's; only a lost session counts.
        if let Err(e) = self.settle_worker().await
            && e.closes_session()
        {
            return Err(ExecuteError::SessionClosed.into());
        }
        let generation = self.cancel.next_generation();
        Ok(self.on_worker(generation, self.timeout, read).await?)
    }

    /// Sends `read` to the worker as a job of `generation`, bounded by `timeout`; the worker
    /// publishes the transaction state before the answer comes back.
    async fn on_worker<T: Send + 'static>(
        &mut self,
        generation: u64,
        timeout: Option<Duration>,
        read: impl FnOnce(&Connection) -> ::duckdb::Result<T> + Send + 'static,
    ) -> Result<T, ExecuteError> {
        let (reply, answer) = oneshot::channel();
        self.send_job(generation, timeout, read, move |result| {
            drop(reply.send(result));
        })?;
        answer.await.unwrap_or(Err(ExecuteError::SessionClosed))
    }

    /// Queues `read` as `on_worker` does, for the worker to hand its result to `tell` once the
    /// transaction state is published.
    fn send_job<T: Send + 'static>(
        &self,
        generation: u64,
        timeout: Option<Duration>,
        read: impl FnOnce(&Connection) -> ::duckdb::Result<T> + Send + 'static,
        tell: impl FnOnce(Result<T, ExecuteError>) + Send + 'static,
    ) -> Result<(), ExecuteError> {
        let (cancel, read_only) = (Arc::clone(&self.cancel), self.shared.read_only);
        let job: Job = Box::new(move |conn: Option<&Connection>| {
            let result = match conn {
                Some(c) => worker::run_read(c, &cancel, generation, timeout, read_only, read),
                None => Err(ExecuteError::SessionClosed),
            };
            let answer: Reply = Box::new(move || tell(result));
            answer
        });
        self.requests
            .send(Request::Introspect(job))
            .map_err(|_| ExecuteError::SessionClosed)
    }

    /// Runs `sql` on the worker behind every earlier script as a statement of a fresh
    /// generation, with no timeout; the worker publishes before the answer comes back.
    async fn command(&mut self, sql: &'static str) -> Result<(), ExecuteError> {
        let generation = self.cancel.next_generation();
        self.on_worker(generation, None, move |c| c.execute_batch(sql))
            .await
    }

    /// The session's transaction state as the worker last published it; no I/O.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.shared.txn.get()
    }

    /// Whether the worker probed the last statement and found no transaction open. An
    /// unprobed session always reads Idle, so it never counts.
    pub(crate) fn probed_idle(&self) -> bool {
        self.shared.probing && self.transaction_state() == TxnState::Idle
    }

    /// Starts a script whose every statement runs in its own read-only transaction, rolled
    /// back after it, as a read-only session's do, and is refused when it would change what
    /// that rollback leaves.
    pub(crate) fn start_read_only_script(&mut self, sql: &str) -> DuckScript {
        self.start(sql, true)
    }

    /// Hands `sql` to the worker; `wrap` holds each of its statements to read-only.
    fn start(&mut self, sql: &str, wrap: bool) -> DuckScript {
        let (ctl, ctl_rx) = std_mpsc::channel();
        // A dead worker drops the receiver; the first `Next` then reports the session closed.
        let _ = self.requests.send(Request::Script {
            sql: sql.to_owned(),
            ctl: ctl_rx,
            wrap,
        });
        DuckScript {
            ctl,
            cancel: Arc::clone(&self.cancel),
            timeout: self.timeout,
            generation: 0,
            txn: self.shared.txn.clone(),
            unreported: Arc::clone(&self.shared.unreported),
        }
    }

    /// Opens a transaction with `BEGIN TRANSACTION`, once the worker has settled and none is
    /// open.
    pub(crate) async fn begin(&mut self) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Idle => {}
            TxnState::Open | TxnState::Failed => return Err(TxnError::AlreadyOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.command("BEGIN TRANSACTION").await?)
    }

    /// Commits the open transaction. A failed one is refused unsent: DuckDB would turn the
    /// COMMIT into a rollback. A COMMIT whose session ends before the answer is `CommitUnknown`.
    /// Sets `sent` in the poll that sends the COMMIT; dropped after it, a refusal is kept for
    /// `settle` or `close`.
    pub(crate) async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Open => {}
            TxnState::Failed => return Err(TxnError::Failed),
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        let (reply, answer) = commit_answer(&self.shared.unreported, sent);
        let generation = self.cancel.next_generation();
        let commit = |c: &Connection| c.execute_batch("COMMIT");
        let queued = self.send_job(generation, None, commit, |r| reply.tell(r));
        if let Err(e) = queued {
            // The worker is gone, so no COMMIT went out.
            sent.store(false, Ordering::SeqCst);
            return Err(e.into());
        }
        match answer.answer().await {
            Ok(()) => Ok(()),
            Err(lost) if lost.closes_session() => Err(TxnError::CommitUnknown(lost)),
            Err(other) => Err(TxnError::Session(other)),
        }
    }

    /// Rolls the open transaction back, failed or not.
    pub(crate) async fn rollback(&mut self) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.command("ROLLBACK").await?)
    }

    /// The identity of the file this session's instance opened, or `None` when it is not known.
    pub(crate) fn file(&self) -> Option<&FileId> {
        self.file.as_ref()
    }

    /// `current_database()` once a USE moved the session off the one it opened on.
    pub(crate) async fn moved_database(&mut self) -> Option<String> {
        let now = self.current().await?;
        (Some(&now) != self.opened_on.as_ref()).then_some(now)
    }

    async fn current(&mut self) -> Option<String> {
        self.introspect(|c| c.query_row("SELECT current_database()", [], |r| r.get(0)))
            .await
            .ok()
    }

    /// Whether the worker answers within the drain cap, or within `INTERRUPT_WAIT` of the cut
    /// that follows it.
    async fn answered(&self, mut wait: oneshot::Receiver<()>) -> bool {
        match tokio::time::timeout(self.drain, &mut wait).await {
            Ok(r) => r.is_ok(),
            Err(_) => {
                self.cancel.cut_at_cap();
                matches!(tokio::time::timeout(INTERRUPT_WAIT, wait).await, Ok(Ok(())))
            }
        }
    }
}

impl Driver for DuckDriver {
    type Script = DuckScript;
    type Stream = DuckStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let ConnectParams {
            conn,
            read_only,
            timeout,
            trusted_sql,
            ai_session,
            bounds,
            ..
        } = params;
        let path = conn
            .file_path()
            .ok_or_else(|| ConnectError::Open {
                message: "the connection has no database path".to_owned(),
            })?
            .to_owned();
        // Untrusted SQL could reach files or settings, so only the instance lock holds it. SQL
        // Dbento wrote shares a writer's instance: each script statement runs in a read-only
        // transaction and is refused when it calls what changes settings, as a view may.
        let mode = if conn.read_only() || (read_only && !trusted_sql) {
            Mode::Locked
        } else {
            Mode::ReadWrite
        };
        // Read-only and AI sessions get no manual transactions, so they are never probed.
        let probing = mode == Mode::ReadWrite && !read_only && !ai_session && !bounds.no_txn_probe;
        let shared = Arc::new(Shared::new(read_only, mode == Mode::ReadWrite, probing));
        let owned = Arc::clone(&shared);
        let (requests, rx) = std_mpsc::channel();
        let (opened_tx, opened_rx) = oneshot::channel();
        let cancel =
            DuckCancel::start(Duration::from_millis(10)).map_err(|e| ConnectError::Open {
                message: e.to_string(),
            })?;
        let watch = WorkerGuard::new(Arc::clone(&cancel));
        // The open runs on the worker so the lease never crosses threads. The watchdog ends
        // with the worker, or with the closure when the thread cannot be spawned.
        std::thread::Builder::new()
            .name("dbento-duckdb".into())
            .spawn(move || match registry::open(&path, mode) {
                Ok(lease) => {
                    if opened_tx.send(Ok(lease.file().cloned())).is_ok() {
                        worker::serve(lease, &owned, &watch, rx);
                    }
                }
                Err(e) => drop(opened_tx.send(Err(e))),
            })
            .map_err(|e| ConnectError::Open {
                message: e.to_string(),
            })?;
        let file = opened_rx.await.map_err(|_| ConnectError::Open {
            message: "the DuckDB worker stopped while opening".to_owned(),
        })??;
        let mut driver = DuckDriver {
            requests,
            shared,
            cancel,
            timeout,
            drain: bounds.drain.unwrap_or(DRAIN_CAP),
            opened_on: None,
            file,
        };
        driver.opened_on = driver.current().await;
        Ok(driver)
    }

    fn start_script(&mut self, sql: &str) -> DuckScript {
        self.start(sql, false)
    }

    async fn prepare_next(script: &mut DuckScript) -> Option<Result<Prepared, ExecuteError>> {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::Next { reply }).is_err() {
            return Some(Err(ExecuteError::SessionClosed));
        }
        let next = wait.await.unwrap_or(Some(Err(ExecuteError::SessionClosed)));
        // Taken here, not in `execute`: a caller reports the statement as executing before it
        // calls `execute`, and a cancel from then on must aim at this statement.
        if let Some(Ok(_)) = next {
            script.generation = script.cancel.next_generation();
        }
        next
    }

    async fn is_last(script: &mut DuckScript) -> bool {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::IsLast { reply }).is_err() {
            return true;
        }
        wait.await.unwrap_or(true)
    }

    async fn execute(
        script: &mut DuckScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, DuckStream), ExecuteError> {
        let (reply, wait) = oneshot::channel();
        let (events, rx) = mpsc::channel(1);
        let (resume, resume_rx) = match limits.on_truncate {
            OnTruncate::Park => {
                let (tx, rx) = std_mpsc::channel();
                (Some(tx), Some(rx))
            }
            OnTruncate::Drain | OnTruncate::Close => (None, None),
        };
        let generation = script.generation;
        if script
            .ctl
            .send(Ctl::Execute {
                reply,
                events,
                limits,
                resume: resume_rx,
                generation,
                timeout: script.timeout,
            })
            .is_err()
        {
            return Err(ExecuteError::SessionClosed);
        }
        // Made before the wait, so dropping either half keeps a write's failure for `settle` or
        // `close`.
        let stream = DuckStream {
            events: rx,
            resume,
            parked: false,
            unreported: Arc::clone(&script.unreported),
        };
        let columns = FirstStep::new(wait, &script.unreported).answer().await?;
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut DuckStream) -> Result<StreamItem, ExecuteError> {
        match stream.events.recv().await {
            Some(Event::Batch(b)) => Ok(StreamItem::Batch(b)),
            Some(Event::Done(o)) => Ok(StreamItem::Done(o)),
            Some(Event::Parked(o)) => {
                stream.parked = true;
                Ok(StreamItem::Done(o))
            }
            Some(Event::Failed(failure)) => Err(failure.step.error),
            None => Err(ExecuteError::SessionClosed),
        }
    }

    fn extend(stream: &mut DuckStream, more: Option<u64>) -> Result<(), ExtendError> {
        if !std::mem::take(&mut stream.parked) {
            return Err(ExtendError::NotParked);
        }
        let resume = stream.resume.as_ref().ok_or(ExtendError::NotParked)?;
        resume.send(more).map_err(|_| ExtendError::SessionClosed)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::duckdb(Arc::clone(&self.cancel))
    }

    /// Settles the worker, then reports once a dropped write's failure from before it
    /// applied; a write cut at the drain cap reads `StoppedAtDrainCap` and the session closes.
    /// A dropped stream's write was applied at execute, or, when a query reads it from its WITH,
    /// is read to its end here first. A cut that undid the open transaction is reported too.
    async fn settle(&mut self) -> Result<(), ExecuteError> {
        let settled = self.settle_worker().await;
        take_unreported(&self.shared.unreported).map_or(settled, Err)
    }

    /// Returns once the worker has dropped the lease, with a dropped write's failure from
    /// before it applied, `StoppedAtDrainCap` for one the cap cut.
    async fn close(self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Close { done }).is_ok() && !self.answered(wait).await {
            return Err(ExecuteError::SessionClosed);
        }
        take_unreported(&self.shared.unreported).map_or(Ok(()), Err)
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        self.introspect(catalog::schemas).await
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        let schema = schema.to_owned();
        self.introspect(move |c| catalog::relations(c, &schema))
            .await
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        let (schema, name) = (rel.schema().to_owned(), rel.name().to_owned());
        self.introspect(move |c| catalog::columns(c, &schema, &name))
            .await
    }
}
