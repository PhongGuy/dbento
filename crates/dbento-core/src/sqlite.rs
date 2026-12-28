//! The SQLite driver: the connection lives on a dedicated worker thread.
//!
//! Async callers talk to it over channels: one request channel per session, one control
//! channel per script, and one depth-1 event channel per statement, whose backpressure
//! keeps at most one batch in flight.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use dbento_workspace::file_look::EngineHold;
use rusqlite::config::DbConfig;
use rusqlite::fallible_iterator::FallibleIterator as _;
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Batch, Connection, ErrorCode, OpenFlags, Row, Statement, params_from_iter};
use tokio::sync::{mpsc, oneshot};

use crate::classify::{counts_rows, leading_keyword, sqlite_classification};
use crate::first_step::{
    FirstReply, FirstStep, StepFailed, Unreported, commit_answer, fail_first, owe, take_unreported,
};
use crate::introspect::{
    ColumnMeta, IntrospectError, RELATION_CAP, Relation, RelationKind, RelationList, RelationRef,
    SchemaInfo, capped, quote_ident,
};
use crate::ranges::statement_ranges;
use crate::reached::{FileId, opened};
use crate::rowedit::{EditValue, Param, SortValue, number_ok};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, DRAIN_CAP, Driver, ExecuteError, ExtendError,
    Limits, OnTruncate, Outcome, Prepared, StreamItem, TruncatedBy,
};
use crate::txn::{TxnCell, TxnError, TxnState};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ColumnSource, ResultBatch};
use crate::workspace::{Engine, HiddenColumn};
use crate::{ParamName, ParamValue, ParamValues};

mod pragma;

use pragma::{Kind, Phase, PragmaGuard, Watch};

enum Request {
    Script {
        sql: String,
        ctl: std_mpsc::Receiver<Ctl>,
        values: ParamValues,
    },
    /// Answered once every earlier script has let go of its statements.
    Settle {
        done: oneshot::Sender<()>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
    /// A job over `text`, the user's part of what it compiles; it gets `None` once the
    /// connection is closed and answers itself.
    Job {
        text: String,
        job: Job,
    },
}

/// A catalog read or bound statement packaged with its own reply channel.
type Job = Box<dyn FnOnce(Option<&Connection>) + Send>;

/// How long `settle` waits, past `DRAIN_CAP`, for a cancelled statement to stop.
const INTERRUPT_WAIT: Duration = Duration::from_secs(1);

/// How long one step waits on another connection's lock before "database is locked";
/// SQLite starts the busy count afresh on each step.
pub(crate) const BUSY_WAIT: Duration = Duration::from_secs(5);

/// How long one busy-wait sleep lasts, so a stop is seen within it.
const BUSY_SLICE: Duration = Duration::from_millis(10);

// A wait while nothing is armed (a prepare reading the schema, a worker job) cannot be cut,
// so it must end before the drain cap gives up on the worker.
const _: () = assert!(
    BUSY_WAIT.as_millis() < DRAIN_CAP.as_millis(),
    "the busy budget must end before the drain cap"
);

enum Ctl {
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
        timeout: Option<Duration>,
        generation: u64,
        /// Present under `OnTruncate::Park`: the worker waits on it at a row cut.
        resume: Option<std_mpsc::Receiver<Option<u64>>>,
        /// Set when the statement's stream is dropped.
        dropped: Arc<AtomicBool>,
    },
}

impl Ctl {
    fn reject(self, e: ExecuteError) {
        match self {
            Ctl::Next { reply } => drop(reply.send(Some(Err(e)))),
            // A closed session runs nothing more, so nothing follows.
            Ctl::IsLast { reply } => drop(reply.send(true)),
            Ctl::Execute { reply, .. } => drop(reply.send(Err(StepFailed::read(e)))),
        }
    }
}

pub(crate) enum Event {
    Batch(ResultBatch),
    Done(Outcome),
    /// A row cut under `OnTruncate::Park`: the worker holds the statement until resumed.
    Parked(Outcome),
    Failed(ExecuteError),
}

/// One statement's events, plus the resume sender a parked worker waits on. Dropping the
/// stream drops the sender, which wakes a parked worker so it finishes a write or resets a read,
/// and raises `dropped`, which stops a read's step that is under way.
pub(crate) struct SqliteStream {
    events: mpsc::Receiver<Event>,
    resume: Option<std_mpsc::Sender<Option<u64>>>,
    parked: bool,
    dropped: Arc<AtomicBool>,
}

impl Drop for SqliteStream {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// Cancellation shared by the session's handles and its worker. Each prepared statement takes
/// a new generation; a cancel marks the latest one, so it can only ever hit that statement.
/// Only the statement's progress and busy handlers act on the mark: `sqlite3_interrupt` would
/// also hit whatever the worker prepares or runs next.
#[derive(Debug)]
pub(crate) struct SqliteCancel {
    generation: AtomicU64,
    cancelled: AtomicU64,
    /// The generation a drain cap cut, so its interrupt reads as that and not as a cancel.
    capped: AtomicU64,
}

impl SqliteCancel {
    pub(crate) fn cancel(&self) {
        // fetch_max keeps a late-running older cancel from overwriting a newer mark.
        self.cancelled
            .fetch_max(self.generation.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    fn hits(&self, generation: u64) -> bool {
        self.cancelled.load(Ordering::SeqCst) == generation
    }

    /// Cancels the latest statement because it ran past the drain cap; the mark goes first,
    /// so the interrupt that follows always finds it.
    fn cut_at_cap(&self) {
        let generation = self.generation.load(Ordering::SeqCst);
        self.capped.fetch_max(generation, Ordering::SeqCst);
        self.cancelled.fetch_max(generation, Ordering::SeqCst);
    }

    fn capped(&self, generation: u64) -> bool {
        self.capped.load(Ordering::SeqCst) == generation
    }
}

/// What stops the running statement, which the connection's progress and busy handlers poll.
/// Empty between statements, so nothing else is ever interrupted.
type Armed = Arc<Mutex<Option<Arming>>>;

/// Raised by the connection's commit hook, so that a statement that fails tells whether SQLite
/// had started to commit it.
type Committed = Arc<AtomicBool>;

/// What the error of a statement that a FAIL rule cut short adds.
const FAIL_KEEPS: &str = "a FAIL rule keeps the rows changed before the error, so part of it may \
     have been saved; check before running it again";

/// What the error of a commit that broke off adds: over several files, one may be saved already.
const COMMIT_BROKE: &str = "part of it may have been saved; check before running it again";

/// What a write that ended early without a rollback journal adds.
const NO_JOURNAL: &str = "with the rollback journal off, SQLite could not undo it, so part of it \
     may have been saved; check before running it again";

/// The running statement's stop conditions: a cancel of its generation, its deadline, and
/// for a read only, its dropped stream. A write or transaction control is never stopped by a drop.
struct Arming {
    generation: u64,
    deadline: Option<Instant>,
    dropped: Option<Arc<AtomicBool>>,
    /// Set when a stop ended a busy wait, so the `SQLITE_BUSY` it yields reads as that stop.
    busy_cut: bool,
}

impl Arming {
    fn stops(&self, cancel: &SqliteCancel) -> bool {
        cancel.hits(self.generation)
            || self.deadline.is_some_and(|d| Instant::now() >= d)
            || self
                .dropped
                .as_ref()
                .is_some_and(|d| d.load(Ordering::SeqCst))
    }
}

/// `conn`'s transaction state, published before anything that tells a caller a statement
/// or job has ended, so the caller never reads the state from before it.
fn conn_state(conn: &Connection) -> TxnState {
    if conn.is_autocommit() {
        TxnState::Idle
    } else {
        TxnState::Open
    }
}

/// The async handle to a worker thread that owns one SQLite connection.
pub(crate) struct SqliteDriver {
    requests: std_mpsc::Sender<Request>,
    timeout: Option<Duration>,
    /// How long a settle or close waits before cutting the statement: `DRAIN_CAP` but in tests.
    drain: Duration,
    cancel: Arc<SqliteCancel>,
    unreported: Unreported,
    status: TxnCell,
    watch: Watch,
    /// Raised by the commit hook; see `send_job`.
    committed: Committed,
    /// The identity of the file the connection opened; `None` when it is not known.
    file: Option<FileId>,
}

/// The async handle to one script on the worker.
pub(crate) struct SqliteScript {
    ctl: std_mpsc::Sender<Ctl>,
    timeout: Option<Duration>,
    cancel: Arc<SqliteCancel>,
    /// The prepared statement's generation, which `execute` runs it under.
    generation: u64,
    status: TxnCell,
    /// Where a dropped execute leaves a write's or transaction control's first-step failure.
    unreported: Unreported,
}

impl SqliteScript {
    /// The session's transaction state after the last statement that ended.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.status.get()
    }
}

impl SqliteDriver {
    /// The identity of the file this session opened, or `None` when it is not known.
    pub(crate) fn file(&self) -> Option<&FileId> {
        self.file.as_ref()
    }

    /// A script whose statements bind their parameters from `values` on the worker.
    pub(crate) fn start_script_with(&mut self, sql: &str, values: ParamValues) -> SqliteScript {
        let (ctl, ctl_rx) = std_mpsc::channel();
        // A dead worker drops the receiver; the first `Next` then reports the session closed.
        let _ = self.requests.send(Request::Script {
            sql: sql.to_owned(),
            ctl: ctl_rx,
            values,
        });
        SqliteScript {
            ctl,
            timeout: self.timeout,
            cancel: Arc::clone(&self.cancel),
            generation: 0,
            status: self.status.clone(),
            unreported: Arc::clone(&self.unreported),
        }
    }
}

impl Driver for SqliteDriver {
    type Script = SqliteScript;
    type Stream = SqliteStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let ConnectParams {
            conn,
            read_only,
            timeout,
            untrusted_file,
            ai,
            bounds,
            ..
        } = params;
        let path = conn.sqlite_path().ok_or_else(|| ConnectError::Open {
            message: "the connection has no database path".to_owned(),
        })?;
        // The open runs on the worker so the connection never crosses threads.
        let path = path.to_owned();
        let hidden = conn.ai().filter(|_| ai).map(|a| a.hidden().to_vec());
        let unreported = Unreported::default();
        let owed = Arc::clone(&unreported);
        let status = TxnCell::new(TxnState::Idle);
        let published = status.clone();
        let watch = Watch::default();
        let watched = watch.clone();
        let committed = Committed::default();
        let raised = Arc::clone(&committed);
        let (requests, rx) = std_mpsc::channel();
        let (opened_tx, opened_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("dbento-sqlite".into())
            .spawn(move || {
                // Declared first, so it outlives the connection wherever this thread ends.
                let hold = EngineHold::new();
                let cancel = Arc::new(SqliteCancel {
                    generation: AtomicU64::new(0),
                    cancelled: AtomicU64::new(0),
                    capped: AtomicU64::new(0),
                });
                let armed = Armed::default();
                let busy = bounds.busy.unwrap_or(BUSY_WAIT);
                let hidden = hidden.as_deref();
                let ready = opened(&path, &hold, || {
                    open(&path, read_only, untrusted_file, hidden, watched.clone())
                })
                .and_then(|((mut conn, guard), file)| {
                    install_stops(&mut conn, &armed, &cancel, busy)?;
                    install_commit_watch(&mut conn, &raised)?;
                    Ok((conn, guard, file))
                });
                match ready {
                    Ok((conn, guard, file)) => {
                        if opened_tx.send(Ok((Arc::clone(&cancel), file))).is_ok() {
                            let shared = Shared {
                                read_only,
                                cancel: &cancel,
                                unreported: &owed,
                                status: &published,
                                armed: &armed,
                                committed: &raised,
                                watch: &watched,
                            };
                            worker(conn, &guard, &shared, rx);
                        }
                    }
                    Err(e) => drop(opened_tx.send(Err(e))),
                }
            })
            .map_err(|e| ConnectError::Open {
                message: e.to_string(),
            })?;
        let (cancel, file) = opened_rx.await.map_err(|_| ConnectError::Open {
            message: "the SQLite worker stopped while opening".to_owned(),
        })??;
        Ok(SqliteDriver {
            requests,
            timeout,
            drain: bounds.drain.unwrap_or(DRAIN_CAP),
            cancel,
            unreported,
            status,
            watch,
            committed,
            file,
        })
    }

    fn start_script(&mut self, sql: &str) -> SqliteScript {
        self.start_script_with(sql, ParamValues::default())
    }

    async fn prepare_next(script: &mut SqliteScript) -> Option<Result<Prepared, ExecuteError>> {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::Next { reply }).is_err() {
            return Some(Err(ExecuteError::SessionClosed));
        }
        let next = wait.await.unwrap_or(Some(Err(ExecuteError::SessionClosed)));
        // Taken here, not in `execute`: a caller reports the statement as executing before it
        // calls `execute`, and a cancel from then on must aim at this statement. Generations
        // start at 1 because `cancelled` starts at 0, which no statement owns.
        if let Some(Ok(_)) = next {
            script.generation = script.cancel.generation.fetch_add(1, Ordering::SeqCst) + 1;
        }
        next
    }

    async fn is_last(script: &mut SqliteScript) -> bool {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::IsLast { reply }).is_err() {
            return true;
        }
        wait.await.unwrap_or(true)
    }

    async fn execute(
        script: &mut SqliteScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, Self::Stream), ExecuteError> {
        let (reply, wait) = oneshot::channel();
        let (events, rx) = mpsc::channel(1);
        let dropped = Arc::new(AtomicBool::new(false));
        let generation = script.generation;
        let (resume, resume_rx) = match limits.on_truncate {
            OnTruncate::Park => {
                let (tx, rx) = std_mpsc::channel();
                (Some(tx), Some(rx))
            }
            OnTruncate::Drain | OnTruncate::Close => (None, None),
        };
        if script
            .ctl
            .send(Ctl::Execute {
                reply,
                events,
                limits,
                timeout: script.timeout,
                generation,
                resume: resume_rx,
                dropped: Arc::clone(&dropped),
            })
            .is_err()
        {
            return Err(ExecuteError::SessionClosed);
        }
        // The stream exists before the first step ends, so a caller who drops this future
        // mid-step drops the stream too, which stops a read and lets a write go on.
        let stream = SqliteStream {
            events: rx,
            resume,
            parked: false,
            dropped,
        };
        let columns = FirstStep::new(wait, &script.unreported).answer().await?;
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut Self::Stream) -> Result<StreamItem, ExecuteError> {
        match stream.events.recv().await {
            Some(Event::Batch(b)) => Ok(StreamItem::Batch(b)),
            Some(Event::Done(o)) => Ok(StreamItem::Done(o)),
            Some(Event::Parked(o)) => {
                stream.parked = true;
                Ok(StreamItem::Done(o))
            }
            Some(Event::Failed(e)) => Err(e),
            None => Err(ExecuteError::SessionClosed),
        }
    }

    fn extend(stream: &mut Self::Stream, more: Option<u64>) -> Result<(), ExtendError> {
        if !std::mem::take(&mut stream.parked) {
            return Err(ExtendError::NotParked);
        }
        let resume = stream.resume.as_ref().ok_or(ExtendError::NotParked)?;
        resume.send(more).map_err(|_| ExtendError::SessionClosed)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::sqlite(Arc::clone(&self.cancel))
    }

    /// Settles the worker, then reports a dropped write's failed commit once.
    /// A write cut at the drain cap leaves its fate to a closed session, as past the cap.
    async fn settle(&mut self) -> Result<(), ExecuteError> {
        self.settle_worker().await?;
        match take_unreported(&self.unreported) {
            None => Ok(()),
            Some(e) if e.closes_session() => {
                self.close_behind();
                Err(e)
            }
            Some(e) => Err(e),
        }
    }

    /// Closes the connection once a dropped write has stepped to its end, returning its
    /// failed commit; past the cap the write's fate is unknown, so the session reads closed.
    async fn close(self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Close { done }).is_ok() && !self.answered(wait).await {
            return Err(ExecuteError::SessionClosed);
        }
        take_unreported(&self.unreported).map_or(Ok(()), Err)
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        self.introspect(|c| {
            c.prepare(SCHEMAS_SQL)?
                .query_map([], |r| Ok(SchemaInfo::new(r.get::<_, String>(0)?)))?
                .collect()
        })
        .await
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        let schema = schema.to_owned();
        self.introspect(move |c| {
            // The schema cannot be bound, so an unknown one is answered before it is quoted in.
            if !known_schema(c, &schema)? {
                return Ok(RelationList::new(Vec::new(), false));
            }
            let sql = relations_sql(&schema);
            let limit = i64::try_from(RELATION_CAP + 1).unwrap_or(i64::MAX);
            let items = c
                .prepare(&sql)?
                .query_map([limit], |r| {
                    let kind = match r.get_ref(1)?.as_str()? {
                        "view" => RelationKind::View,
                        _ => RelationKind::Table,
                    };
                    Ok(Relation::new(r.get::<_, String>(0)?, kind))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(capped(items))
        })
        .await
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        let (schema, name) = (rel.schema().to_owned(), rel.name().to_owned());
        self.introspect(move |c| {
            // pragma_table_xinfo errors on an unknown schema, where the contract wants empty.
            if !known_schema(c, &schema)? {
                return Ok(Vec::new());
            }
            c.prepare(COLUMNS_SQL)?
                .query_map([&name, &schema], |r| {
                    // Never out of range: SQLite caps a table at 32767 columns.
                    let pk = u16::try_from(r.get::<_, i64>(4)?).ok().filter(|&p| p > 0);
                    Ok(ColumnMeta::new(
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        !r.get::<_, bool>(2)?,
                        pk,
                        r.get(3)?,
                    ))
                })?
                .collect()
        })
        .await
    }
}

/// Whether `schema` is `main` or an attached database; `temp` never counts.
pub(crate) fn known_schema(c: &Connection, schema: &str) -> rusqlite::Result<bool> {
    c.query_row(KNOWN_SCHEMA_SQL, [schema], |r| r.get(0))
}

/// Whether `?1` names `main` or an attached database.
pub(crate) const KNOWN_SCHEMA_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM pragma_database_list WHERE name = ?1 AND name <> 'temp')";

pub(crate) const SCHEMAS_SQL: &str =
    "SELECT name FROM pragma_database_list WHERE name <> 'temp' ORDER BY seq";

/// The tables and views of `schema`, by name, at most `?1` of them. A schema cannot be bound,
/// so it is quoted in: callers first check it with `KNOWN_SCHEMA_SQL`.
pub(crate) fn relations_sql(schema: &str) -> String {
    format!(
        "SELECT name, type FROM {}.sqlite_schema \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY name LIMIT ?1",
        quote_ident(Engine::Sqlite, schema)
    )
}

/// The columns of table `?1` in schema `?2`. Hidden virtual-table columns (`hidden = 1`) stay
/// out; generated ones (2, 3) stay in. In an ordinary table a key column with no `pk` index
/// is the rowid alias, which never holds NULL although `notnull` says 0; every other key
/// accepts NULL unless `notnull` is set. A virtual table's module decides, so it never counts.
pub(crate) const COLUMNS_SQL: &str = "SELECT name, type, \
     \"notnull\" OR (pk > 0 \
       AND EXISTS (SELECT 1 FROM pragma_table_list(?1) WHERE schema = ?2 AND type = 'table') \
       AND NOT EXISTS (SELECT 1 FROM pragma_index_list(?1, ?2) WHERE origin = 'pk')), \
     dflt_value, pk \
     FROM pragma_table_xinfo(?1, ?2) WHERE hidden <> 1 ORDER BY cid";

impl SqliteDriver {
    /// Only a dropped stream's statement can still be owed, since truncation finishes inline.
    /// The worker answers once it lets go; past the cap that statement is cancelled, and if
    /// it still holds on, the session is closed behind it. A dropped write's failed commit
    /// stays unreported for `Driver::settle` or `close`.
    async fn settle_worker(&mut self) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        if self.requests.send(Request::Settle { done }).is_err() {
            return Err(ExecuteError::SessionClosed);
        }
        if self.answered(wait).await {
            return Ok(());
        }
        self.close_behind();
        Err(ExecuteError::SessionClosed)
    }

    /// Closes the connection behind whatever the worker is still doing.
    fn close_behind(&self) {
        let (done, _) = oneshot::channel();
        let _ = self.requests.send(Request::Close { done });
    }

    /// Waits for the worker to answer `wait`, cutting its statement past the drain cap.
    async fn answered(&self, mut wait: oneshot::Receiver<()>) -> bool {
        match tokio::time::timeout(self.drain, &mut wait).await {
            Ok(r) => r.is_ok(),
            Err(_) => {
                self.cancel.cut_at_cap();
                matches!(tokio::time::timeout(INTERRUPT_WAIT, wait).await, Ok(Ok(())))
            }
        }
    }

    /// The connection's `query_only` before this call; sets it to `set` when given.
    pub(crate) async fn query_only(&mut self, set: Option<bool>) -> Result<bool, ExecuteError> {
        self.on_worker("", move |c| {
            let was = c.query_row("PRAGMA query_only", [], |r| r.get::<_, bool>(0))?;
            if let Some(on) = set {
                c.pragma_update(None, "query_only", on)?;
            }
            Ok(was)
        })
        .await
    }

    /// Runs `read`, which compiles only Dbento's own fixed SQL, on the worker behind every
    /// earlier script, once they have settled.
    pub(crate) async fn introspect<T: Send + 'static>(
        &mut self,
        read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, IntrospectError> {
        Ok(self.on_worker("", read).await?)
    }

    /// Runs one statement with text and blob parameters and returns the rows it changed.
    pub(crate) async fn run_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<u64, ExecuteError> {
        let text = sql.to_owned();
        let values: Vec<Value> = params.iter().map(bound_value).collect();
        let changed = self
            .on_worker(sql, move |c| c.execute(&text, params_from_iter(values)))
            .await?;
        Ok(changed as u64)
    }

    /// Reads every `EXPLAIN QUERY PLAN` row as `(id, parent, notused, detail)`, once earlier
    /// scripts have settled; the statement itself is only planned, never run.
    pub(crate) async fn explain(
        &mut self,
        sql: &str,
    ) -> Result<Vec<(i64, i64, i64, String)>, ExecuteError> {
        let text = sql.to_owned();
        self.on_worker(sql, move |c| {
            let mut statement = c.prepare(&text)?;
            let rows =
                statement.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect()
        })
        .await
    }

    /// Runs a bound statement and returns its rows, each value rendered as a browse renders it.
    pub(crate) async fn query_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<EditValue>>, ExecuteError> {
        self.query_rows(sql, params, |value, scratch| {
            owned(rendered(value, scratch))
        })
        .await
    }

    /// Runs a bound statement like `query_bound`, keeping each value's storage class: an
    /// integer or real comes back as a Number of its rendered digits.
    pub(crate) async fn query_bound_classed(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<SortValue>>, ExecuteError> {
        self.query_rows(sql, params, |value, scratch| {
            let number = matches!(value, ValueRef::Integer(_) | ValueRef::Real(_));
            SortValue::from_cell(rendered(value, scratch), number)
        })
        .await
    }

    /// Runs a bound statement and maps each value of its rows with `cell`, which may render
    /// into the shared scratch buffer.
    async fn query_rows<T: Send + 'static>(
        &mut self,
        sql: &str,
        params: &[Param],
        cell: fn(ValueRef<'_>, &mut String) -> T,
    ) -> Result<Vec<Vec<T>>, ExecuteError> {
        let text = sql.to_owned();
        let values: Vec<Value> = params.iter().map(bound_value).collect();
        self.on_worker(sql, move |c| {
            let mut statement = c.prepare(&text)?;
            let width = statement.column_count();
            let mut rows = statement.query(params_from_iter(values))?;
            let mut out = Vec::new();
            let mut scratch = String::new();
            while let Some(row) = rows.next()? {
                let values = (0..width)
                    .map(|i| Ok(cell(row.get_ref(i)?, &mut scratch)))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                out.push(values);
            }
            Ok(out)
        })
        .await
    }

    /// Runs `job` on the worker's connection once every earlier script has settled. `text` is
    /// the SQL from outside that `job` compiles, which decides whether the pragma guard is on;
    /// empty when all of it is Dbento's own fixed SQL.
    async fn on_worker<T: Send + 'static>(
        &mut self,
        text: &str,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, ExecuteError> {
        // An earlier statement's drain error is that statement's; only a lost session counts.
        if let Err(e) = self.settle_worker().await
            && e.closes_session()
        {
            return Err(ExecuteError::SessionClosed);
        }
        let (reply, answer) = oneshot::channel();
        self.send_job(text, job, move |result| drop(reply.send(result)))?;
        answer.await.unwrap_or(Err(ExecuteError::SessionClosed))
    }

    /// Queues `job` over `text` behind every earlier request; the worker publishes the
    /// transaction state and then hands the result to `tell`. The error of a commit that broke off
    /// after SQLite began it says that part of it may have been saved.
    fn send_job<T: 'static>(
        &self,
        text: &str,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
        tell: impl FnOnce(Result<T, ExecuteError>) + Send + 'static,
    ) -> Result<(), ExecuteError> {
        let status = self.status.clone();
        let watch = self.watch.clone();
        let committed = Arc::clone(&self.committed);
        let job = Box::new(move |conn: Option<&Connection>| {
            let result = match conn {
                Some(c) => {
                    committed.store(false, Ordering::SeqCst);
                    let result = job(c).map_err(|e| {
                        let error = error_behind(e, &watch);
                        match committed.load(Ordering::SeqCst) {
                            true => error.doubting(COMMIT_BROKE),
                            false => error,
                        }
                    });
                    status.publish(conn_state(c));
                    result
                }
                None => Err(ExecuteError::SessionClosed),
            };
            tell(result);
        });
        let text = text.to_owned();
        self.requests
            .send(Request::Job { text, job })
            .map_err(|_| ExecuteError::SessionClosed)
    }

    /// The session's transaction state after the last statement that ended.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.status.get()
    }

    /// Opens a deferred transaction with a plain `BEGIN`, once the worker has settled and no
    /// transaction is open.
    pub(crate) async fn begin(&mut self) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Idle => {}
            TxnState::Open | TxnState::Failed => return Err(TxnError::AlreadyOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.on_worker("", |c| c.execute_batch("BEGIN")).await?)
    }

    /// Commits the open transaction; `NotOpen` when none is. SQLite never leaves a transaction
    /// failed, so the `Failed` refusal is there only to match the other engines. Sets `sent` in the
    /// poll that sends the COMMIT; dropped after it, a refusal is kept for `settle` or `close`.
    pub(crate) async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Open => {}
            TxnState::Failed => return Err(TxnError::Failed),
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        let (reply, answer) = commit_answer(&self.unreported, sent);
        let queued = self.send_job("", |c| c.execute_batch("COMMIT"), move |r| reply.tell(r));
        if let Err(e) = queued {
            // The worker is gone, so no COMMIT went out.
            sent.store(false, Ordering::SeqCst);
            return Err(e.into());
        }
        Ok(answer.answer().await?)
    }

    /// Rolls the open transaction back.
    pub(crate) async fn rollback(&mut self) -> Result<(), TxnError> {
        self.settle_worker().await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.on_worker("", |c| c.execute_batch("ROLLBACK")).await?)
    }
}

/// Opens an existing file only; SQLite would otherwise create an empty database.
/// A read-only session also refuses ATTACH, so no second database can be opened writable.
/// An untrusted file also distrusts its schema: its views and triggers cannot call functions with
/// side effects and the schema cannot be rewritten, whether or not the session may write, and the
/// pragma guard keeps a script from trusting it again.
/// An AI session (`hidden` is `Some`) gets the hidden-column authorizer before any statement runs,
/// so it already guards the schema load; `watch` is what that authorizer reports to.
fn open(
    path: &Path,
    read_only: bool,
    untrusted_file: bool,
    hidden: Option<&[HiddenColumn]>,
    watch: Watch,
) -> Result<(Connection, PragmaGuard), ConnectError> {
    if !path.exists() {
        return Err(ConnectError::NotFound {
            path: path.to_owned(),
        });
    }
    let mode = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let flags = mode | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let open_error = |e: rusqlite::Error| ConnectError::Open {
        message: e.to_string(),
    };
    let mut conn = Connection::open_with_flags(path, flags).map_err(open_error)?;
    let guard = PragmaGuard::install(&mut conn, read_only, untrusted_file, hidden, watch)
        .map_err(open_error)?;
    if untrusted_file {
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)
            .map_err(open_error)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .map_err(open_error)?;
    }
    if read_only {
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)
            .map_err(open_error)?;
    }
    Ok((conn, guard))
}

/// Installs the connection's progress and busy handlers over `armed`, the running statement's
/// stop conditions. Installed once at open, since installing needs the connection mutably and
/// a script's statements borrow it for the whole script.
fn install_stops(
    conn: &mut Connection,
    armed: &Armed,
    cancel: &Arc<SqliteCancel>,
    busy: Duration,
) -> Result<(), ConnectError> {
    let open_error = |e: rusqlite::Error| ConnectError::Open {
        message: e.to_string(),
    };
    // A bare `count(*)` over a table runs as one opcode the handler never sees, so a stop
    // lands only after it.
    let (slot, stop_cancel) = (Arc::clone(armed), Arc::clone(cancel));
    conn.progress_handler(
        1000,
        Some(move || {
            slot.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|arming| arming.stops(&stop_cancel))
        }),
    )
    .map_err(open_error)?;
    // A lock wait never reaches the progress handler, so the busy handler polls the same stop
    // in short sleeps. The lock is dropped before each sleep, since arming shares it.
    let (slot, stop_cancel) = (Arc::clone(armed), Arc::clone(cancel));
    let mut started = Instant::now();
    conn.busy_handler(Some(move |count: i32| {
        if count == 0 {
            started = Instant::now();
        }
        let stopped = match slot.lock().unwrap_or_else(PoisonError::into_inner).as_mut() {
            Some(arming) if arming.stops(&stop_cancel) => {
                arming.busy_cut = true;
                true
            }
            _ => false,
        };
        let left = busy.saturating_sub(started.elapsed());
        if stopped || left.is_zero() {
            return false;
        }
        std::thread::sleep(left.min(BUSY_SLICE));
        true
    }))
    .map_err(open_error)
}

/// Installs the commit hook that raises `committed`. It never vetoes a commit.
fn install_commit_watch(conn: &mut Connection, committed: &Committed) -> Result<(), ConnectError> {
    let raised = Arc::clone(committed);
    conn.commit_hook(Some(move || {
        raised.store(true, Ordering::SeqCst);
        false
    }))
    .map_err(|e| ConnectError::Open {
        message: e.to_string(),
    })
}

/// What the worker shares with the session's handles and the connection's hooks.
struct Shared<'a> {
    read_only: bool,
    cancel: &'a Arc<SqliteCancel>,
    unreported: &'a Unreported,
    status: &'a TxnCell,
    armed: &'a Armed,
    committed: &'a Committed,
    watch: &'a Watch,
}

/// Serves requests until the session drops its sender. After `Close` the connection is
/// gone, and every later script call is answered with `SessionClosed`.
fn worker(
    conn: Connection,
    guard: &PragmaGuard,
    shared: &Shared<'_>,
    requests: std_mpsc::Receiver<Request>,
) {
    let status = shared.status;
    let mut conn = Some(conn);
    for request in requests {
        match request {
            Request::Script { sql, ctl, values } => {
                let closes = guard.around(&mut conn, &sql, |c| {
                    c.is_some_and(|c| serve_script(c, shared, &sql, &values, &ctl))
                });
                if closes {
                    conn = None;
                }
                if conn.is_none() {
                    status.close();
                }
                for msg in ctl.iter() {
                    msg.reject(ExecuteError::SessionClosed);
                }
            }
            // A dropped stream's statement sent no end, so its state is published here.
            Request::Settle { done } => {
                if let Some(c) = conn.as_ref() {
                    status.publish(conn_state(c));
                }
                let _ = done.send(());
            }
            Request::Close { done } => {
                conn = None;
                status.close();
                let _ = done.send(());
            }
            Request::Job { text, job } => {
                guard.around(&mut conn, &text, job);
                if conn.is_none() {
                    status.close();
                }
            }
        }
    }
}

/// `current` holds the prepared, not-yet-run statement; the next `Next` finalizes it,
/// which is all `Pending::skip` needs. Returns when the script drops its sender, or `true`
/// at once when a statement's `OnTruncate::Close` asks for the connection to be closed.
fn serve_script(
    conn: &Connection,
    shared: &Shared<'_>,
    sql: &str,
    values: &ParamValues,
    ctl: &std_mpsc::Receiver<Ctl>,
) -> bool {
    let mut batch = Batch::new(conn, sql);
    // The prepared statement, with whether it reports a row count (see `counts_rows`), whether
    // its failure is kept once its caller is gone (see `Control::keeps_failure`), and its kind.
    let mut current: Option<(Statement<'_>, bool, bool, Kind)> = None;
    // A second batch over the same text prepares ahead, never runs, to find the last
    // statement; `prepared` counts the statements `batch` has handed out.
    let mut scout = Batch::new(conn, sql);
    let (mut prepared, mut scouted, mut scout_done) = (0usize, 0usize, false);
    // Batch does not advance past a statement that fails to prepare, so that error ends it.
    let mut ended = false;
    // Where the next statement's text starts in `sql`; lost once the two stop agreeing.
    let mut cursor = Some(0usize);
    for msg in ctl.iter() {
        // A refusal belongs to the call that met it, so looking ahead leaves none behind.
        shared.watch.clear();
        match msg {
            Ctl::Next { reply } => {
                current = None;
                let item = if ended {
                    None
                } else {
                    match batch.next() {
                        Ok(None) => None,
                        Err(e) => {
                            ended = true;
                            Some(Err(prepare_error(e, sql, shared.watch)))
                        }
                        Ok(Some(mut stmt)) => {
                            // Read before binding, so the expanded text never holds a value.
                            let expanded = stmt.expanded_sql();
                            let sql = statement_text(&stmt, sql, &mut cursor, expanded.as_deref());
                            // The checks read the statement itself, past any `;`, comment or byte
                            // order mark before it.
                            let body = lead(&sql);
                            // SQLite calls a query over `pragma_optimize` read-only, yet it runs
                            // ANALYZE; an EXPLAIN of one runs nothing.
                            let optimizes = shared.watch.optimizes() && stmt.is_explain() == 0;
                            let readonly = stmt.readonly() && !optimizes;
                            let classification = sqlite_classification(body, readonly);
                            let column_count = Some(stmt.column_count());
                            prepared += 1;
                            match bind(&mut stmt, body, values) {
                                Ok(()) => {
                                    // SQLite calls COMMIT, END and RELEASE read-only, yet they
                                    // can fail.
                                    let keeps_failure =
                                        !readonly || classification.transaction_control;
                                    let kind = kind(&stmt, body);
                                    current = Some((
                                        stmt,
                                        counts_rows(Engine::Sqlite, body),
                                        keeps_failure,
                                        kind,
                                    ));
                                    Some(Ok(Prepared {
                                        sql,
                                        classification,
                                        column_count,
                                    }))
                                }
                                Err(e) => {
                                    ended = true;
                                    Some(Err(e))
                                }
                            }
                        }
                    }
                };
                let _ = reply.send(item);
            }
            // A statement that cannot be prepared yet, say over a table an earlier statement
            // creates, counts as following; Batch stays on it, so a later ask retries.
            Ctl::IsLast { reply } => {
                let last = loop {
                    if scout_done || scouted > prepared {
                        break scout_done && scouted == prepared;
                    }
                    // Only the statement that was not handed out yet is ahead of its turn; the
                    // ones before it have applied their settings already.
                    let ahead = (scouted == prepared).then(|| shared.watch.enter(Phase::LookAhead));
                    let next = scout.next();
                    drop(ahead);
                    match next {
                        Ok(Some(_)) => scouted += 1,
                        Ok(None) => scout_done = true,
                        Err(_) => break false,
                    }
                };
                let _ = reply.send(last);
            }
            Ctl::Execute {
                reply,
                events,
                limits,
                timeout,
                generation,
                resume,
                dropped,
            } => match current.take() {
                Some((mut stmt, counts, keeps_failure, kind)) => {
                    let control = Control {
                        cancel: Arc::clone(shared.cancel),
                        generation,
                        deadline: timeout.map(|t| Instant::now() + t),
                        read_only: shared.read_only,
                        resume,
                        unreported: Arc::clone(shared.unreported),
                        status: shared.status.clone(),
                        armed: Arc::clone(shared.armed),
                        committed: Arc::clone(shared.committed),
                        watch: shared.watch.clone(),
                        dropped,
                        keeps_failure,
                        kind,
                    };
                    let _step = shared.watch.enter(Phase::Step(kind));
                    if run_statement(conn, &mut stmt, limits, control, reply, &events, counts) {
                        return true;
                    }
                }
                None => drop(reply.send(Err(StepFailed::read(ExecuteError::SessionClosed)))),
            },
        }
    }
    false
}

/// What `stmt` may read behind its back as it runs; `body` is its text past any filler. An
/// EXPLAIN runs nothing.
fn kind(stmt: &Statement<'_>, body: &str) -> Kind {
    let keyword = leading_keyword(Engine::Sqlite, body);
    if stmt.is_explain() != 0 {
        Kind::Other
    } else if keyword.eq_ignore_ascii_case("ANALYZE") {
        Kind::Analyze
    } else if keyword.eq_ignore_ascii_case("VACUUM") {
        Kind::Vacuum
    } else {
        Kind::Other
    }
}

/// The statement's text as the user wrote it, placeholders included, taken from `script` at
/// `cursor`. When that text cannot be lined up with SQLite's own, the pre-bind expanded text
/// stands in for this statement and every later one.
fn statement_text(
    stmt: &Statement<'_>,
    script: &str,
    cursor: &mut Option<usize>,
    expanded: Option<&str>,
) -> String {
    // Without SQLite's text there is nothing to line up against, so the cursor is lost too.
    let Some(expanded) = expanded else {
        *cursor = None;
        return String::new();
    };
    let names: Vec<&str> = (1..=stmt.parameter_count())
        .filter_map(|i| stmt.parameter_name(i))
        .collect();
    let span =
        cursor.and_then(|at| Some(at..at + source_span(script.get(at..)?, expanded, &names)?));
    *cursor = span.as_ref().map(|r| r.end);
    span.and_then(|r| script.get(r))
        .unwrap_or(expanded)
        .trim()
        .to_owned()
}

/// How many bytes of `src` the next statement spans, filler before it included. `expanded` is
/// SQLite's pre-bind text, where each placeholder reads `NULL`; the two are walked together, and
/// every mismatch must be a placeholder (`?NNN` or one of `names`) in `src` against that `NULL`.
fn source_span(src: &str, expanded: &str, names: &[&str]) -> Option<usize> {
    let (s, e) = (src.as_bytes(), expanded.as_bytes());
    let (mut i, mut j) = (skip_filler(s), skip_filler(e));
    while j < e.len() {
        if s.get(i) == Some(&e[j]) {
            (i, j) = (i + 1, j + 1);
            continue;
        }
        // Placeholders never start with `N`, so a literal NULL has already matched byte for byte.
        if !e[j..].starts_with(b"NULL") {
            return None;
        }
        let rest = src.get(i..)?;
        let len = match rest.strip_prefix('?') {
            Some(digits) => 1 + digits.bytes().take_while(u8::is_ascii_digit).count(),
            None => names
                .iter()
                .filter(|n| rest.starts_with(**n))
                .map(|n| n.len())
                .max()?,
        };
        (i, j) = (i + len, j + 4);
    }
    src.is_char_boundary(i).then_some(i)
}

/// How many bytes of whitespace, empty `;` pieces and comments open `b`; SQLite passes over
/// them, and may or may not record them as part of the statement.
fn skip_filler(b: &[u8]) -> usize {
    let mut at = 0;
    loop {
        match &b[at..] {
            [c, ..] if c.is_ascii_whitespace() || *c == b';' => at += 1,
            [b'-', b'-', rest @ ..] => {
                at = rest
                    .iter()
                    .position(|&c| c == b'\n')
                    .map_or(b.len(), |p| at + 2 + p + 1);
            }
            [b'/', b'*', rest @ ..] => {
                at = rest
                    .windows(2)
                    .position(|w| w == b"*/")
                    .map_or(b.len(), |p| at + 2 + p + 2);
            }
            _ => return at,
        }
    }
}

/// `sql` from its first byte past the filler `skip_filler` counts. For reading what a statement
/// is; the text sent and shown keeps its filler.
pub(crate) fn past_filler(sql: &str) -> &str {
    &sql[skip_filler(sql.as_bytes())..]
}

/// `sql` past the filler, byte order marks and vertical tabs that open it, in any order and
/// number; SQLite takes both for whitespace, `past_filler` neither. For reading what a statement
/// is: the text sent keeps them.
pub(crate) fn lead(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        let next = past_filler(rest).trim_start_matches(['\u{feff}', '\x0b']);
        if next.len() == rest.len() {
            return rest;
        }
        rest = next;
    }
}

/// Binds `values` by SQLite's own parameter names, so a name the detector read differently
/// (`:a::b`) finds no value. A statement outside the allowlist binds nothing, and any
/// parameter left without a value refuses the statement rather than running it as NULL.
fn bind(stmt: &mut Statement<'_>, sql: &str, values: &ParamValues) -> Result<(), ExecuteError> {
    let takes = crate::params::sqlite::takes_params(sql);
    let mut names = Vec::new();
    for i in 1..=stmt.parameter_count() {
        let number = u32::try_from(i).unwrap_or(u32::MAX);
        let (key, label) = match stmt.parameter_name(i) {
            Some(name) => match name.strip_prefix('?').and_then(|n| n.parse().ok()) {
                Some(n) => (ParamName::Numbered(n), name.to_owned()),
                None => (ParamName::Named(name.to_owned()), name.to_owned()),
            },
            None => (ParamName::Numbered(number), format!("?{i}")),
        };
        match values.get(&key).filter(|_| takes) {
            Some(value) => stmt
                .raw_bind_parameter(i, sqlite_value(value))
                .map_err(map_error)?,
            None => names.push(label),
        }
    }
    if names.is_empty() {
        Ok(())
    } else {
        Err(ExecuteError::UnboundParameters { names })
    }
}

/// A canonical integer that fits i64 binds as INTEGER, any other text as TEXT, so `007`
/// and `-0` keep their spelling.
fn sqlite_value(value: &ParamValue) -> Value {
    match value {
        ParamValue::Null => Value::Null,
        ParamValue::Text(t) => {
            let digits = t.strip_prefix('-').unwrap_or(t);
            let canonical = t == "0"
                || (digits.starts_with(|c: char| matches!(c, '1'..='9'))
                    && digits.bytes().all(|b| b.is_ascii_digit()));
            canonical
                .then(|| t.parse().ok())
                .flatten()
                .map_or_else(|| Value::Text(t.clone()), Value::Integer)
        }
    }
}

/// What may stop one statement: its deadline, or a cancel of its generation.
struct Control {
    cancel: Arc<SqliteCancel>,
    generation: u64,
    deadline: Option<Instant>,
    /// Whether the session is read-only, so the ATTACH limit of 0 reads as a refusal.
    read_only: bool,
    /// Where a row cut under `OnTruncate::Park` waits for more allowance.
    resume: Option<std_mpsc::Receiver<Option<u64>>>,
    /// Where a dropped write or transaction control leaves its failure for the session to report.
    unreported: Unreported,
    /// Where the statement's end publishes the transaction state.
    status: TxnCell,
    /// The slot the connection's progress handler polls for this statement's stop condition.
    armed: Armed,
    /// Lowered as this statement starts, and raised when SQLite commits.
    committed: Committed,
    /// Where the authorizer leaves what it denied.
    watch: Watch,
    /// Raised when the statement's stream is dropped.
    dropped: Arc<AtomicBool>,
    /// Whether the statement may write or controls the transaction: its failure is then kept
    /// for settle or close when its caller is gone, and a drop never stops it.
    keeps_failure: bool,
    /// Which statement it is, so a refused ATTACH of VACUUM's own is not called the user's.
    kind: Kind,
}

impl Control {
    /// Only the progress and busy handlers stop a statement, so a stop here is a drain cap's cut
    /// or a cancel of this generation, or else the deadline; a dropped stream's is handled before
    /// this. A write that `conn` could not undo is in doubt, whether it was stopped or failed.
    fn map_error(&self, conn: &Connection, e: rusqlite::Error) -> ExecuteError {
        if self.stopped(&e) {
            if self.keeps_failure && self.keeps_no_journal(conn) {
                return self.stopped_in_doubt(&e);
            }
            return if self.cancel.capped(self.generation) {
                ExecuteError::StoppedAtDrainCap
            } else if self.cancel.hits(self.generation) {
                ExecuteError::Cancelled
            } else {
                ExecuteError::Timeout
            };
        }
        // `open` sets the ATTACH limit to 0 on a read-only session; report that as a refusal.
        if self.read_only && e.to_string().contains("too many attached databases") {
            let refused = match self.kind {
                Kind::Vacuum => "VACUUM",
                Kind::Analyze | Kind::Other => "ATTACH",
            };
            return ExecuteError::read_only(format!("{refused} is refused on a read-only session"))
                .saving_nothing();
        }
        let constraint = e.sqlite_error_code() == Some(ErrorCode::ConstraintViolation);
        // Mapped before the journal is read, which asks the authorizer again.
        let error = error_behind(e, &self.watch);
        match self.kept(conn, constraint) {
            Some(doubt) => error.doubting(doubt),
            None => error,
        }
    }

    /// Why part of a statement that failed may be saved all the same, or `None` when SQLite undid
    /// it. A read-only session can only have changed temporary tables, which end with it.
    fn kept(&self, conn: &Connection, constraint: bool) -> Option<&'static str> {
        if self.read_only {
            None
        } else if self.committed.load(Ordering::SeqCst) {
            // A FAIL rule commits what came before its constraint; any other error past the hook
            // is the commit's own.
            Some(if constraint { FAIL_KEEPS } else { COMMIT_BROKE })
        } else if self.keeps_failure && self.keeps_no_journal(conn) {
            Some(NO_JOURNAL)
        } else {
            None
        }
    }

    /// Whether the main or an attached database has its rollback journal off; one whose mode cannot
    /// be read counts as off. The statement's stop is disarmed first, or it would end this too.
    fn keeps_no_journal(&self, conn: &Connection) -> bool {
        *self.armed.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let journaled = || -> rusqlite::Result<bool> {
            let mut list = conn.prepare("PRAGMA database_list")?;
            let mut names = list.query_map([], |r| r.get::<_, String>(1))?;
            names.try_fold(true, |all, name| {
                let name = name?;
                // Temporary tables end with the session, so nothing of them is ever saved.
                if name == "temp" {
                    return Ok(all);
                }
                let mode: String =
                    conn.pragma_query_value(Some(name.as_str()), "journal_mode", |r| r.get(0))?;
                Ok(all && !mode.eq_ignore_ascii_case("off"))
            })
        };
        !journaled().unwrap_or(false)
    }

    /// The error of the stop `e` of a write that SQLite could not undo. A drain cap's cut closes
    /// the session, so it is told as the unconfirmed write of a closed one.
    fn stopped_in_doubt(&self, e: &rusqlite::Error) -> ExecuteError {
        if self.cancel.capped(self.generation) {
            return ExecuteError::WriteUnconfirmed;
        }
        let stop = if self.cancel.hits(self.generation) {
            ExecuteError::Cancelled
        } else {
            ExecuteError::Timeout
        };
        let code = e.sqlite_error().map(|f| f.extended_code.to_string());
        ExecuteError::database(code.unwrap_or_default(), stop.to_string()).doubting(NO_JOURNAL)
    }

    /// Whether `e` is a stop: the progress handler's interrupt, or the busy error of a lock
    /// wait the busy handler ended on a stop. Only the recorded cut decides, never a late cancel.
    fn stopped(&self, e: &rusqlite::Error) -> bool {
        match e.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => true,
            Some(ErrorCode::DatabaseBusy) => self
                .armed
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .is_some_and(|arming| arming.busy_cut),
            _ => false,
        }
    }
}

/// Runs one statement under a progress handler that stops it at its deadline or on its
/// cancel within 1000 VM steps, and a busy handler that does so within a lock-wait slice.
/// Returns whether the session must close under `OnTruncate::Close`.
fn run_statement(
    conn: &Connection,
    stmt: &mut Statement<'_>,
    limits: Limits,
    control: Control,
    reply: FirstReply,
    events: &mpsc::Sender<Event>,
    counts: bool,
) -> bool {
    if control.cancel.hits(control.generation) {
        let failed = StepFailed {
            error: ExecuteError::Cancelled,
            keeps_failure: control.keeps_failure,
        };
        fail_first(reply, failed, &control.unreported);
        return false;
    }
    let arm = |value| *control.armed.lock().unwrap_or_else(PoisonError::into_inner) = value;
    // Only a read may be stopped by its dropped stream; a write or transaction control steps on.
    arm(Some(Arming {
        generation: control.generation,
        deadline: control.deadline,
        dropped: (!control.keeps_failure).then(|| Arc::clone(&control.dropped)),
        busy_cut: false,
    }));
    control.committed.store(false, Ordering::SeqCst);
    let Streamed {
        truncated,
        abandoned,
    } = stream_rows(conn, stmt, limits, &control, reply, events, counts);
    arm(None);
    (truncated || abandoned) && limits.on_truncate == OnTruncate::Close
}

/// How [`stream_rows`] ended: whether a bound cut the rows, and whether the stream was dropped.
struct Streamed {
    truncated: bool,
    abandoned: bool,
}

/// The first step answers `Execute`; rows then go out in batches over the depth-1 channel,
/// followed by the outcome or the failure. Stepping stops at a reached row or byte bound or
/// when the stream is dropped: at a failed send, or for a read mid-step through the progress
/// handler's interrupt. Under `OnTruncate::Park` a row cut instead parks and continues on the
/// stream's extend.
fn stream_rows(
    conn: &Connection,
    stmt: &mut Statement<'_>,
    mut limits: Limits,
    control: &Control,
    reply: FirstReply,
    events: &mpsc::Sender<Event>,
    counts: bool,
) -> Streamed {
    let mut ncols = stmt.column_count();
    let keeps_failure = control.keeps_failure;
    let changes_before = conn.total_changes();
    let mut reply = Some(reply);
    let mut builder = BatchBuilder::new(ncols);
    let mut scratch = vec![String::new(); ncols];
    let mut numbers = Vec::with_capacity(ncols);
    let mut rows_seen = 0u64;
    let mut truncated_by = None;
    let mut abandoned = false;
    let mut failure = None;
    {
        let mut rows = stmt.raw_query();
        loop {
            let step = rows.next();
            // The first step re-prepares a statement whose table changed since it was
            // prepared, so the shape is read only after it; a first step at the end answers
            // after the loop, once the statement is free again.
            if let Some(r) = reply.take() {
                match step {
                    Err(e) => {
                        control.status.publish(conn_state(conn));
                        let failed = StepFailed {
                            error: control.map_error(conn, e),
                            keeps_failure,
                        };
                        fail_first(r, failed, &control.unreported);
                        return Streamed {
                            truncated: false,
                            abandoned: false,
                        };
                    }
                    Ok(Some(row)) => {
                        let columns = column_infos(row.as_ref());
                        ncols = columns.len();
                        builder = BatchBuilder::new(ncols);
                        scratch = vec![String::new(); ncols];
                        drop(r.send(Ok(columns)));
                    }
                    Ok(None) => reply = Some(r),
                }
            }
            match step {
                // A read interrupted because its stream is gone was abandoned, not failed.
                Err(e)
                    if !keeps_failure
                        && control.dropped.load(Ordering::SeqCst)
                        && control.stopped(&e) =>
                {
                    abandoned = true;
                    break;
                }
                Err(e) => {
                    failure = Some(control.map_error(conn, e));
                    break;
                }
                Ok(None) => break,
                Ok(Some(row)) => {
                    // A row beyond a reached bound exists, so the result is truncated.
                    truncated_by = limits.cut(rows_seen, builder.total_bytes());
                    if truncated_by == Some(TruncatedBy::Rows)
                        && let Some(resume) = control.resume.as_ref()
                    {
                        // Hand over the rows so far and the cut, then hold this row until the
                        // stream asks for more; a dropped stream fails the send or the receive.
                        let flushed = builder.is_empty()
                            || events.blocking_send(Event::Batch(builder.finish())).is_ok();
                        let parked = flushed
                            && events
                                .blocking_send(Event::Parked(Outcome {
                                    rows: rows_seen,
                                    truncated: true,
                                    rows_affected: None,
                                    truncated_by,
                                    extra_results: 0,
                                    rolled_back: false,
                                    consumed_capacity: None,
                                }))
                                .is_ok();
                        match parked.then(|| resume.recv()) {
                            Some(Ok(more)) => {
                                limits.max_rows =
                                    more.and_then(|m| limits.max_rows.map(|r| r.saturating_add(m)));
                                // The held row faces the new bounds: the byte bound may stop it.
                                truncated_by = limits.cut(rows_seen, builder.total_bytes());
                            }
                            _ => {
                                abandoned = true;
                                break;
                            }
                        }
                    }
                    if truncated_by.is_some() {
                        // A reset would swallow a write's failed commit, such as a deferred
                        // key check, so the write steps to its end and reports it.
                        if keeps_failure {
                            failure = finish_write(&mut rows)
                                .err()
                                .map(|e| control.map_error(conn, e));
                        }
                        break;
                    }
                    let closed = match push_rendered(&mut builder, row, &mut scratch, &mut numbers)
                    {
                        Ok(closed) => closed,
                        Err(e) => {
                            failure = Some(map_error(e));
                            break;
                        }
                    };
                    rows_seen += 1;
                    let full = builder.is_full().then(|| builder.finish());
                    if closed
                        .into_iter()
                        .chain(full)
                        .any(|b| events.blocking_send(Event::Batch(b)).is_err())
                    {
                        abandoned = true;
                        break;
                    }
                }
            }
        }
        // A dropped stream's reset would swallow a write's failed commit too, so the write
        // steps to its end and leaves the failure for the session's next settle or close.
        if abandoned
            && keeps_failure
            && let Err(e) = finish_write(&mut rows)
        {
            owe(&control.unreported, control.map_error(conn, e));
        }
    }
    if let Some(r) = reply.take() {
        let columns = column_infos(stmt);
        ncols = columns.len();
        drop(r.send(Ok(columns)));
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
    let truncated = truncated_by.is_some();
    // Nobody is listening once the stream is gone; returning resets the statement.
    if abandoned {
        return Streamed {
            truncated,
            abandoned: true,
        };
    }
    // total_changes also counts trigger and cascade rows and changes() goes stale
    // after DDL, so changes() is trusted only when the counter moved; DDL counts none.
    let delta = conn.total_changes() - changes_before;
    let rows_affected =
        (ncols == 0 && (counts || delta > 0)).then(|| if delta == 0 { 0 } else { conn.changes() });
    control.status.publish(conn_state(conn));
    let end = events.blocking_send(match failure {
        Some(e) => Event::Failed(e),
        None => Event::Done(Outcome {
            rows: rows_seen,
            truncated,
            rows_affected,
            truncated_by,
            extra_results: 0,
            rolled_back: false,
            consumed_capacity: None,
        }),
    });
    // A kept failure whose stream went while it stepped would be lost, so it is owed.
    if keeps_failure && let Err(mpsc::error::SendError(Event::Failed(e))) = end {
        owe(&control.unreported, e);
    }
    Streamed {
        truncated,
        abandoned: false,
    }
}

/// Each result column of `stmt` with its declared type and the table column it reads.
fn column_infos(stmt: &Statement<'_>) -> Vec<ColumnInfo> {
    stmt.columns()
        .zip(stmt.columns_with_metadata())
        .map(|(c, m)| {
            let source = match (m.database_name(), m.table_name(), m.origin_name()) {
                (Some(schema), Some(table), Some(column)) => Some(ColumnSource::Sqlite {
                    schema: schema.to_owned(),
                    table: table.to_owned(),
                    column: column.to_owned(),
                }),
                _ => None,
            };
            ColumnInfo::new(c.name(), c.decl_type().unwrap_or(""), None).with_source(source)
        })
        .collect()
}

/// Steps a write's unread rows to the end; the last step carries its commit.
fn finish_write(rows: &mut rusqlite::Rows<'_>) -> rusqlite::Result<()> {
    while rows.next()?.is_some() {}
    Ok(())
}

/// Pushes one row, each value `rendered` into its own reused `scratch` string, marking the
/// stored numbers in the reused `numbers` buffer.
fn push_rendered(
    b: &mut BatchBuilder,
    row: &Row<'_>,
    scratch: &mut [String],
    numbers: &mut Vec<bool>,
) -> rusqlite::Result<Option<ResultBatch>> {
    numbers.clear();
    let cells = scratch
        .iter_mut()
        .enumerate()
        .map(|(i, s)| {
            let value = row.get_ref(i)?;
            numbers.push(matches!(value, ValueRef::Integer(_) | ValueRef::Real(_)));
            Ok(rendered(value, s))
        })
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(b.push_typed_row(&cells, |i| numbers[i]))
}

/// A bound parameter as the value SQLite receives. A number is bound in the class `rendered`
/// read it from: an integer when it parses as one, else a real (which reads `inf` too).
fn bound_value(param: &Param) -> Value {
    match param {
        Param::Text(t) => Value::Text(t.clone()),
        Param::Bytes(b) => Value::Blob(b.clone()),
        Param::Number(n) => n
            .parse::<i64>()
            .map(Value::Integer)
            .or_else(|_| n.parse::<f64>().map(Value::Real))
            // Unreachable for a rendered cell; as text it can only ever match text.
            // Past inf, `rendered` never writes what f64 accepts but `number_ok` rejects
            // (NaN, "+5", "infinity").
            .unwrap_or_else(|_| Value::Text(n.clone())),
    }
}

/// Whether `text` is a number `rendered` would write exactly so: it binds through
/// `bound_value` in the class it parses as and reads back as the same text. Rejects what the
/// round trip alone lets through (`inf`, `NaN`), which SQLite would not store as written.
pub(crate) fn canonical_number(text: &str) -> bool {
    if !number_ok(text) {
        return false;
    }
    let value = match text.parse::<i64>() {
        Ok(n) => ValueRef::Integer(n),
        Err(_) => match text.parse::<f64>() {
            Ok(f) => ValueRef::Real(f),
            Err(_) => return false,
        },
    };
    let mut s = String::new();
    matches!(rendered(value, &mut s), CellRef::Text(t) if t == text)
}

/// `value` as a browse cell: numbers rendered into `s`, Real in Rust's shortest round-trip
/// form, and text that is not UTF-8 as bytes.
fn rendered<'a>(value: ValueRef<'a>, s: &'a mut String) -> CellRef<'a> {
    match value {
        ValueRef::Null => CellRef::Null,
        ValueRef::Integer(n) => {
            s.clear();
            let _ = write!(s, "{n}");
            CellRef::Text(s)
        }
        ValueRef::Real(f) => {
            s.clear();
            let _ = write!(s, "{f:?}");
            CellRef::Text(s)
        }
        ValueRef::Text(t) => std::str::from_utf8(t).map_or(CellRef::Bytes(t), CellRef::Text),
        ValueRef::Blob(bytes) => CellRef::Bytes(bytes),
    }
}

/// A browse cell as the value that would match it.
fn owned(cell: CellRef<'_>) -> EditValue {
    match cell {
        CellRef::Null => EditValue::Null,
        CellRef::Text(t) => EditValue::Text(t.to_owned()),
        CellRef::Bytes(b) => EditValue::Bytes(b.to_vec()),
    }
}

/// `e` as the pragma guard's refusal when one caused it, else as `map_error` gives it.
fn error_behind(e: rusqlite::Error, watch: &Watch) -> ExecuteError {
    watch.behind(&e).unwrap_or_else(|| map_error(e))
}

/// A SQLite failure carries its extended result code; anything else has an empty code.
fn map_error(e: rusqlite::Error) -> ExecuteError {
    if e.sqlite_error_code() == Some(ErrorCode::ReadOnly) {
        return ExecuteError::read_only(e.to_string());
    }
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Error has too many variants to list; the rest share one arm"
    )]
    match e {
        rusqlite::Error::SqliteFailure(f, msg) => ExecuteError::database(
            f.extended_code.to_string(),
            msg.unwrap_or_else(|| f.to_string()),
        ),
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            ExecuteError::database(error.extended_code.to_string(), msg)
        }
        other => ExecuteError::database(String::new(), other.to_string()),
    }
}

/// A prepare error from `Batch` over `script`: SQLite's offset counts into the remaining
/// batch text, a suffix of the script, so it is moved into the failing statement's trimmed
/// range, the text the app records for it.
fn prepare_error(e: rusqlite::Error, script: &str, watch: &Watch) -> ExecuteError {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Error has too many variants to list; the rest share one arm"
    )]
    let at = match &e {
        rusqlite::Error::SqlInputError { sql, offset, .. }
            if *offset >= 0 && script.ends_with(sql.as_str()) =>
        {
            Some(script.len() - sql.len() + *offset as usize)
        }
        _ => None,
    };
    let mut err = error_behind(e, watch);
    if let (Some(at), ExecuteError::Database { position, .. }) = (at, &mut err) {
        let ranges = statement_ranges(Engine::Sqlite, script);
        *position = ranges.iter().rfind(|r| r.start <= at).map(|r| {
            let text = &script[r.clone()];
            let trimmed = text.trim();
            let start = r.start + (text.len() - text.trim_start().len());
            at.saturating_sub(start).min(trimmed.len())
        });
    }
    err
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[test]
    fn an_older_cancel_never_lowers_a_newer_mark() {
        let cancel = SqliteCancel {
            generation: AtomicU64::new(3),
            cancelled: AtomicU64::new(5),
            capped: AtomicU64::new(0),
        };
        cancel.cancel();
        assert!(cancel.hits(5));
    }

    /// A statement's `Control` under `cancel`, with nothing else that could stop it.
    fn control(cancel: &Arc<SqliteCancel>, generation: u64) -> Control {
        Control {
            cancel: Arc::clone(cancel),
            generation,
            deadline: None,
            read_only: false,
            resume: None,
            unreported: Unreported::default(),
            status: TxnCell::new(TxnState::Idle),
            armed: Armed::default(),
            committed: Committed::default(),
            watch: Watch::default(),
            kind: Kind::Other,
            dropped: Arc::new(AtomicBool::new(false)),
            keeps_failure: false,
        }
    }

    fn interrupted() -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_INTERRUPT),
            None,
        )
    }

    /// Every step's error goes through `map_error`, a later step's as well as the first's.
    #[test]
    fn a_failure_is_in_doubt_once_sqlite_began_to_commit_unless_the_session_is_read_only() {
        let conn = Connection::open_in_memory().unwrap();
        let cancel = Arc::new(SqliteCancel {
            generation: AtomicU64::new(3),
            cancelled: AtomicU64::new(0),
            capped: AtomicU64::new(0),
        });
        let raised = rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER;
        let unwritten = rusqlite::ffi::SQLITE_IOERR_WRITE;
        for (code, committed, read_only, doubt) in [
            (raised, true, false, Some(FAIL_KEEPS)),
            (unwritten, true, false, Some(COMMIT_BROKE)),
            (raised, false, false, None),
            (unwritten, false, false, None),
            (raised, true, true, None),
            (unwritten, true, true, None),
        ] {
            let mut control = control(&cancel, 3);
            control.read_only = read_only;
            control.keeps_failure = true;
            control.committed.store(committed, Ordering::SeqCst);
            let e = rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some("no".to_owned()),
            );
            let e = control.map_error(&conn, e);
            let case = format!("{code} {committed} {read_only}: {e:?}");
            assert_eq!(e.write_unconfirmed(), doubt.is_some(), "{case}");
            let said = doubt.map_or_else(|| "no".to_owned(), |d| format!("no; {d}"));
            assert!(
                matches!(&e, ExecuteError::Database { message, .. } if *message == said),
                "{case}"
            );
        }
    }

    #[test]
    fn a_cap_cut_marks_only_the_current_generation_and_reads_as_stopped_at_the_cap() {
        let conn = Connection::open_in_memory().unwrap();
        let cancel = Arc::new(SqliteCancel {
            generation: AtomicU64::new(3),
            cancelled: AtomicU64::new(0),
            capped: AtomicU64::new(0),
        });
        cancel.cut_at_cap();
        assert!(cancel.capped(3) && cancel.hits(3));
        assert!(matches!(
            control(&cancel, 3).map_error(&conn, interrupted()),
            ExecuteError::StoppedAtDrainCap
        ));
        // The next statement's plain cancel stays a cancel; the cap mark never reaches it.
        cancel.generation.store(4, Ordering::SeqCst);
        assert!(!cancel.capped(4));
        cancel.cancel();
        assert!(matches!(
            control(&cancel, 4).map_error(&conn, interrupted()),
            ExecuteError::Cancelled
        ));
    }
}

#[cfg(test)]
mod bound_value_tests {
    use super::*;

    #[test]
    fn a_number_binds_as_an_integer_when_it_parses_as_one_else_as_a_real() {
        let bound = |n: &str| bound_value(&Param::Number(n.to_owned()));
        assert_eq!(bound("5"), Value::Integer(5));
        assert_eq!(bound("-9223372036854775808"), Value::Integer(i64::MIN));
        assert_eq!(bound("5.0"), Value::Real(5.0));
        assert_eq!(bound("1e16"), Value::Real(1e16));
        assert_eq!(bound("inf"), Value::Real(f64::INFINITY));
        assert_eq!(bound("-inf"), Value::Real(f64::NEG_INFINITY));
    }

    #[test]
    fn a_number_is_canonical_only_when_it_renders_back_to_itself() {
        for t in [
            "6",
            "-6",
            "6.5",
            "6.0",
            "0",
            "-0.5",
            "9223372036854775807",
            "1e20",
            "2e20",
            "5e-324",
            "1e-7",
            "-1.5e-10",
            "1.7976931348623157e308",
        ] {
            assert!(canonical_number(t), "{t:?} is canonical");
        }
        for t in [
            "1e3",
            "1E20",
            "1e+20",
            "1.0e20",
            "1e020",
            "10e19",
            " 6",
            "6 ",
            "0x10",
            "007",
            "+6",
            "-0",
            "6.10",
            "6.",
            ".5",
            "",
            "9223372036854775808",
            "inf",
            "-inf",
            "NaN",
            "nan",
            "1_000",
        ] {
            assert!(!canonical_number(t), "{t:?} is not canonical");
        }
    }
}

#[cfg(test)]
mod source_span_tests {
    use super::source_span;

    fn span<'a>(src: &'a str, expanded: &str, names: &[&str]) -> Option<&'a str> {
        source_span(src, expanded, names).map(|n| src[..n].trim())
    }

    #[test]
    fn placeholders_line_up_with_their_null() {
        let src = "SELECT ?, ?12, :a, @b, $c; SELECT 2";
        let expanded = "SELECT NULL, NULL, NULL, NULL, NULL;";
        assert_eq!(
            span(src, expanded, &["?12", ":a", "@b", "$c"]),
            Some("SELECT ?, ?12, :a, @b, $c;")
        );
    }

    #[test]
    fn the_longest_name_wins() {
        assert_eq!(
            span("SELECT :a::b", "SELECT NULL", &[":a::b"]),
            Some("SELECT :a::b")
        );
        assert_eq!(
            span("SELECT $a(x)", "SELECT NULL", &["$a(x)"]),
            Some("SELECT $a(x)")
        );
        assert_eq!(
            span("SELECT :id, :idx", "SELECT NULL, NULL", &[":id", ":idx"]),
            Some("SELECT :id, :idx")
        );
    }

    #[test]
    fn a_literal_null_is_not_a_placeholder() {
        assert_eq!(
            span("SELECT NULL, :a", "SELECT NULL, NULL", &[":a"]),
            Some("SELECT NULL, :a")
        );
    }

    #[test]
    fn filler_sqlite_left_out_still_lines_up() {
        let src = ";; -- note\n /* c */ SELECT :a; SELECT 2";
        let text = ";; -- note\n /* c */ SELECT :a;";
        assert_eq!(span(src, "SELECT NULL;", &[":a"]), Some(text));
        assert_eq!(
            span(src, "-- note\n /* c */ SELECT NULL;", &[":a"]),
            Some(text)
        );
    }

    #[test]
    fn text_that_does_not_line_up_is_refused() {
        assert_eq!(span("SELECT 1", "SELECT 2", &[]), None);
        assert_eq!(span("SELECT :a", "SELECT NULL", &[":b"]), None);
        assert_eq!(span("SELECT 1", "SELECT 1, 2", &[]), None);
        assert_eq!(span("SELECT é", "SELECT è", &[]), None);
        assert_eq!(span("SELECT :é", "SELECT NULL", &[":é"]), Some("SELECT :é"));
    }
}
