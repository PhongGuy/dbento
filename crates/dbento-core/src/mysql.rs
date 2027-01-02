//! The MySQL and MariaDB driver over mysql_async's text protocol.
//!
//! The session's one `Conn` lives in a shared slot. The driver, its script and its stream
//! lend it to each other: a stream holds it while its rows are read and gives it back on drop,
//! with a row read still in flight if it has one, leaving any unread rest for the next request
//! to settle under `DRAIN_CAP`. A `Close` cut stops the statement with `KILL QUERY` from a side
//! connection; past the cap the driver kills it the same way, then reads on for its own end.
//! Every connection the driver lets go of is severed within the cap.

#[cfg(test)]
mod bound_tests;
pub(crate) mod catalog;
pub(crate) mod dial;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Either};
use mysql_async::consts::{ColumnFlags, ColumnType, StatusFlags};
use mysql_async::prelude::Queryable;
use mysql_async::{
    ClientIdentity, Column, Conn, DriverError, IoError, Opts, OptsBuilder, Params, QueryResult,
    Row, ServerError, SslOpts, TextProtocol, Value,
};
use pkcs8::der::pem::{self, LineEnding};
use rustls::pki_types::PrivateKeyDer;

use self::dial::{Dialed, MyDial};
use crate::Secret;
use crate::ca::CaPem;
use crate::classify::{
    MissingTarget, mysql_broke_before_the_tail, mysql_changes_settings, mysql_classification,
    mysql_counts_rows, mysql_missing_target, mysql_refusal_ran_nothing,
    mysql_sets_next_transaction, mysql_steady, mysql_table_locks, mysql_unparsable_text,
    mysql_wraps_more_than_a_read,
};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::postgres::{TLS_WAYS_OUT, ca_certificates, client_auth, tls_error, tls_file_error};
use crate::rowedit::{ANSWER_WAIT, EditValue, Param, PrintLooks, PrintSettings, looks_of};
use crate::session::withheld::{because, first_flagged};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, ConnectReason, DRAIN_CAP, Driver, ExecuteError,
    ExtendError, Flavor, Limits, OnTruncate, Outcome, Prepared, ReadOnlyEnforcement, ServerInfo,
    StreamItem, TlsSetting, TruncatedBy, dial_cause,
};
use crate::txn::{TxnCell, TxnError, TxnState};
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ColumnSource, ResultBatch};
use crate::workspace::{ConnectionConfig, Engine, TlsMode};

/// Bounds the TCP connect, the handshake and the version query together.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Probes an idle connection this often, so a silent network drop ends the session.
const KEEPALIVE: Duration = Duration::from_secs(30);
/// Bounds the side connection's connect, `KILL QUERY` and disconnect together.
const KILL_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounds every round trip of the question whether a failed statement ran, together.
const QUESTION_LIMIT: Duration = Duration::from_secs(2);

/// One MySQL session: the shared connection slot and what the handshake reported.
pub(crate) struct MysqlDriver {
    shared: Shared,
    server: ServerInfo,
    cancel: Arc<MysqlCancel>,
    door: Arc<KillDoor>,
    /// Set once a SET or USE is sent on this session; see `Session::settings_changed`.
    settings_changed: Arc<AtomicBool>,
    /// net_write_timeout was raised since connect or the last user SET.
    net_write_raised: Arc<AtomicBool>,
    /// Set by LOCK TABLES and cleared by UNLOCK TABLES; a START TRANSACTION would silently
    /// release the locks, and the server's status flags do not show them.
    tables_locked: Arc<AtomicBool>,
    /// Set by a scope-less SET TRANSACTION, whose characteristics wait for the next transaction;
    /// cleared once a transaction statement succeeds.
    next_txn_pending: Arc<AtomicBool>,
    /// The effective statement timeout, enforced by the watchdog.
    timeout: Option<Duration>,
    /// Every statement runs in its own read-only transaction.
    read_only: bool,
    /// What the connect probe found; `Transaction` on a writable session, which is not probed.
    fence: Fence,
    /// `@@lower_case_table_names` was 1 or 2 at connect, so the server folds names.
    fold_names: bool,
    /// `DATABASE()` at connect: the configured database, or None without one.
    opened_on: Option<String>,
    /// The warning count the last bound statement's OK packet reported.
    last_warnings: u16,
    /// What the next script notes of its settings, when it is asked to.
    looks: Option<PrintLooks>,
}

/// What holds a read-only session's statements. Fixed at connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fence {
    /// `START TRANSACTION READ ONLY`, which a statement can end. Also every writable session.
    Transaction,
    /// An XA transaction whose id only Dbento knows.
    Lock,
}

/// One script: the trimmed statement texts not yet prepared and the one prepared last.
pub(crate) struct MysqlScript {
    shared: Shared,
    pieces: std::vec::IntoIter<String>,
    current: Option<String>,
    ended: bool,
    /// The settle of the earlier statement failed, and not with a session found closed.
    failed_settling: bool,
    door: Arc<KillDoor>,
    cancel: Arc<MysqlCancel>,
    settings_changed: Arc<AtomicBool>,
    net_write_raised: Arc<AtomicBool>,
    tables_locked: Arc<AtomicBool>,
    next_txn_pending: Arc<AtomicBool>,
    /// The current statement starts or ends a transaction.
    current_txn_control: bool,
    timeout: Option<Duration>,
    /// Time the current statement's prepare check took, taken from its execute's timeout.
    prepare_spent: Duration,
    /// Each statement runs in its own read-only transaction.
    read_only: bool,
    /// What that transaction is; an export on a writable session never takes the lock.
    fence: Fence,
    /// The session itself is read-only, so each statement also re-sets MariaDB's
    /// max_statement_time; a writable session's export keeps the user's own value.
    resets_timeout: bool,
    /// A statement the server cannot prepare is refused unsent: an export or a count on a
    /// writable session has only the prepare to tell what the text does.
    refuses_unprepared: bool,
    server: ServerInfo,
    looks: Option<PrintLooks>,
}

/// A running statement, holding the session's connection until it is dropped.
pub(crate) struct MysqlStream {
    shared: Shared,
    /// Lent from the slot for the stream's life; `None` once a fatal error dropped it.
    held: Option<Held>,
    /// The first result set's columns.
    columns: Arc<[Column]>,
    /// Per column: whether its cells are always bytes, and whether they are numbers.
    kinds: Vec<(bool, bool)>,
    builder: BatchBuilder,
    delivered: u64,
    limits: Limits,
    /// The row that proved a parked row cut; it is delivered first once `extend` raises the cap.
    peeked: Option<Row>,
    door: Arc<KillDoor>,
    cancel: Arc<MysqlCancel>,
    /// The statement's generation in `cancel`.
    g: u64,
    /// Set once the stream knows how it ended.
    done: Option<Outcome>,
    /// The first result set was read to its end or failed.
    finished: bool,
    /// The result was cut or dropped before its end; drained by the next request.
    unread: bool,
    /// When the drain of the result sets after the first meets the cap, from its first poll.
    drain_by: Option<tokio::time::Instant>,
    /// How the statement ended, kept while its ending and probe run, so a caller dropped
    /// mid-await still gets it once they finish.
    ending: Option<Result<u32, ExecuteError>>,
}

/// Why Dbento stopped a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Cancelled,
    Timeout,
}

impl Stop {
    fn error(self) -> ExecuteError {
        match self {
            Stop::Cancelled => ExecuteError::Cancelled,
            Stop::Timeout => ExecuteError::Timeout,
        }
    }
}

/// The statement a stop may aim at. Never locked across an await.
#[derive(Default)]
struct Target {
    /// From just before Dbento sends the statement until its result is read or settled.
    running: Option<u64>,
    /// The last generation handed out; the first is 1.
    last: u64,
    /// The first stop sent, with its generation.
    stop: Option<(u64, Stop)>,
    /// A cancel that found nothing running; the next statement is not sent.
    requested: bool,
    /// The running statement's timeout, aborted once it ends or settles.
    watchdog: Option<tokio::task::AbortHandle>,
    /// The generation the watchdog guards and when it fires.
    deadline: Option<(u64, tokio::time::Instant)>,
}

impl Target {
    /// Nothing runs any more, so its watchdog goes too.
    fn idle(&mut self) {
        self.running = None;
        self.deadline = None;
        if let Some(watchdog) = self.watchdog.take() {
            watchdog.abort();
        }
    }
}

/// Stops the session's running statement by generation, with `KILL QUERY` from a side
/// connection, so a kill that arrives late never lands on the statement after it.
pub(crate) struct MysqlCancel {
    door: Arc<KillDoor>,
    target: Arc<Mutex<Target>>,
    /// One per KILL sent and not yet known to be finished.
    inflight: Mutex<Vec<KillDone>>,
    /// The last generation whose KILL could not reach the server.
    abandoned: tokio::sync::watch::Sender<u64>,
    /// The thread that sends KILLs, started by the first stop; the cause when it could not start.
    killer: OnceLock<Result<tokio::sync::mpsc::UnboundedSender<KillJob>, String>>,
}

/// One KILL for the killer thread: the statement's generation, and where to say it finished.
type KillJob = (u64, tokio::sync::oneshot::Sender<()>);

/// Resolves once a KILL finished, or could not be sent.
type KillDone = futures_util::future::Shared<tokio::sync::oneshot::Receiver<()>>;

/// Waits until every one of `kills` finished.
async fn finished(kills: Vec<KillDone>) {
    for kill in kills {
        let _ = kill.await;
    }
}

impl std::fmt::Debug for MysqlCancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlCancel").finish_non_exhaustive()
    }
}

impl MysqlCancel {
    pub(crate) fn new(door: Arc<KillDoor>) -> Self {
        MysqlCancel {
            door,
            target: Arc::default(),
            inflight: Mutex::default(),
            abandoned: tokio::sync::watch::Sender::new(0),
            killer: OnceLock::new(),
        }
    }

    pub(crate) fn cancel(&self) {
        let running = {
            let mut t = lock(&self.target);
            t.requested |= t.running.is_none();
            t.running
        };
        if let Some(g) = running {
            self.stop(g, Stop::Cancelled);
        }
    }

    /// Records `why` for `g` unless it has a stop, then hands the KILL QUERY to the killer
    /// thread; the side connection rechecks that `g` still runs right before it sends.
    fn stop(&self, g: u64, why: Stop) {
        {
            let mut t = lock(&self.target);
            if t.running != Some(g) || t.stop.is_some_and(|(s, _)| s == g) {
                return;
            }
            t.stop = Some((g, why));
        }
        // Whoever runs next waits for this KILL through `spend()`, not through this handle.
        drop(self.send_kill(g));
    }

    /// Hands statement `g`'s KILL QUERY to the killer thread; the side connection rechecks that
    /// `g` still runs right before it sends. The result resolves once the KILL finished.
    fn send_kill(&self, g: u64) -> KillDone {
        // In flight before it is sent, so a `spend()` that runs meanwhile still waits for it;
        // a send that fails drops `done`, and the receiver resolves at once.
        let (done, finished) = tokio::sync::oneshot::channel();
        let finished = finished.shared();
        lock(&self.inflight).push(finished.clone());
        let queued = match self.killer.get_or_init(|| self.start_killer()) {
            Ok(killer) => killer
                .send((g, done))
                .map_err(|_| "the kill thread has stopped".to_owned()),
            Err(cause) => Err(cause.clone()),
        };
        if let Err(cause) = queued {
            abandon(&self.door, &self.abandoned, g, &cause);
        }
        finished
    }

    /// Starts the thread that sends KILLs on a runtime of its own, so a session runtime busy
    /// reading a hot result never starves the side connection. It ends with the last sender,
    /// once every KILL it took has finished.
    fn start_killer(&self) -> Result<tokio::sync::mpsc::UnboundedSender<KillJob>, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the kill runtime: {e}"))?;
        let (jobs, mut rx) = tokio::sync::mpsc::unbounded_channel::<KillJob>();
        let (door, target, abandoned) = (
            Arc::clone(&self.door),
            Arc::clone(&self.target),
            self.abandoned.clone(),
        );
        std::thread::Builder::new()
            .name("dbento-mysql-kill".into())
            .spawn(move || {
                runtime.block_on(async move {
                    let mut kills = tokio::task::JoinSet::new();
                    while let Some((g, done)) = rx.recv().await {
                        let (door, target, abandoned) =
                            (Arc::clone(&door), Arc::clone(&target), abandoned.clone());
                        kills.spawn(async move {
                            let still = move || lock(&target).running == Some(g);
                            if let Kill::Unreachable(cause) = door.kill_if(still).await {
                                abandon(&door, &abandoned, g, &cause);
                            }
                            let _ = done.send(());
                        });
                    }
                    while kills.join_next().await.is_some() {}
                });
            })
            .map_err(|e| format!("cannot start the kill thread: {e}"))?;
        Ok(jobs)
    }

    /// Waits out every KILL sent so far, so none of them races what the caller does next.
    async fn spend(&self) {
        // Each KILL leaves the list only once it is known to be finished, so a caller dropped
        // mid-wait leaves the rest for the next one to wait out.
        finished(self.kills_sent()).await;
        lock(&self.inflight).retain(|kill| kill.peek().is_none());
    }

    /// The KILLs sent and not yet finished. Taken after the statement's `end()` or `finish()`,
    /// it is every KILL that can still land: one queued later finds its statement over.
    fn kills_sent(&self) -> Vec<KillDone> {
        // Polled rather than peeked, since a KILL nobody awaited yet does not know it finished.
        lock(&self.inflight)
            .iter()
            .filter(|kill| (*kill).clone().now_or_never().is_none())
            .cloned()
            .collect()
    }

    /// Waits out every KILL sent so far, then starts the next statement; `None` when a
    /// cancel came with nothing running.
    async fn begin(&self) -> Option<u64> {
        self.spend().await;
        let mut t = lock(&self.target);
        if std::mem::take(&mut t.requested) {
            return None;
        }
        t.last += 1;
        t.running = Some(t.last);
        Some(t.last)
    }

    /// Stops statement `g` with `Stop::Timeout` once `after` has passed, unless it ends first.
    /// Armed before the statement is sent, so its deadline precedes MariaDB's own.
    fn arm(self: &Arc<Self>, g: u64, after: Duration) {
        let deadline = tokio::time::Instant::now() + after;
        let this = Arc::clone(self);
        let task = tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            this.stop(g, Stop::Timeout);
        });
        let mut t = lock(&self.target);
        t.deadline = Some((g, deadline));
        if let Some(old) = t.watchdog.replace(task.abort_handle()) {
            old.abort();
        }
    }

    /// Resolves once the running statement's KILL could not reach the server; never when
    /// nothing runs.
    async fn running_abandoned(&self) {
        let running = lock(&self.target).running;
        match running {
            Some(g) => self.abandoned(g).await,
            None => std::future::pending().await,
        }
    }

    /// Resolves once statement `g`'s KILL could not reach the server; never otherwise.
    async fn abandoned(&self, g: u64) {
        let mut rx = self.abandoned.subscribe();
        if rx.wait_for(|a| *a == g).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// The running statement's result was read to its end or failed.
    fn end(&self) {
        lock(&self.target).idle();
    }

    /// A settle finished: nothing runs, and a cancel that found nothing running is spent.
    fn settled(&self) {
        let mut t = lock(&self.target);
        t.idle();
        t.requested = false;
    }

    /// The stop sent to the statement still running, the one whose result settle reads back.
    fn running_stop(&self) -> Option<Stop> {
        let t = lock(&self.target);
        t.stop
            .filter(|&(s, _)| t.running == Some(s))
            .map(|(_, why)| why)
    }

    /// The stop sent to statement `g`, if any.
    fn stopped(&self, g: u64) -> Option<Stop> {
        lock(&self.target)
            .stop
            .filter(|&(s, _)| s == g)
            .map(|(_, why)| why)
    }

    /// Ends statement `g`, whose result was read to its end; a stop sent to it is its error,
    /// and so is a passed deadline, since MariaDB's max_statement_time can end it with OK.
    fn finish(&self, g: u64) -> Result<(), ExecuteError> {
        let overdue = lock(&self.target)
            .deadline
            .is_some_and(|(s, at)| s == g && tokio::time::Instant::now() >= at);
        self.end();
        let stop = self.stopped(g).or(overdue.then_some(Stop::Timeout));
        stop.map_or(Ok(()), |stop| Err(stop.error()))
    }
}

/// Stops the session's running statement from a short-lived side connection.
pub(crate) struct KillDoor {
    dial: MyDial,
    /// The session connection's server thread id.
    thread: u32,
    /// The connection's display target, for the line an unreachable kill writes.
    target: String,
    /// The first field that may hold a login; with one, that line says no cause.
    flagged: Option<&'static str>,
}

/// How a `KillDoor` attempt ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kill {
    /// `KILL QUERY` reached the server, which may have answered that nothing was running.
    Sent,
    /// The side connection opened, but `still` said the statement no longer needs it.
    Skipped,
    /// The side connection failed or `KILL_TIMEOUT` ran out first, with the cause.
    Unreachable(String),
}

impl KillDoor {
    /// Sends `KILL QUERY <thread>` from a fresh connection within `KILL_TIMEOUT`.
    pub(crate) async fn kill(&self) -> Kill {
        self.kill_if(|| true).await
    }

    /// Opens the side connection, then sends the kill only if `still()` holds, so a statement
    /// that ended while it connected is spared. A server error reply still counts as `Sent`.
    pub(crate) async fn kill_if(&self, still: impl Fn() -> bool + Send) -> Kill {
        let attempt = async {
            let side = match self.dial.conn().await {
                Ok(side) => side,
                Err(Dialed::Route(e)) => return Kill::Unreachable(e.to_string()),
                Err(Dialed::Mysql(e)) => return Kill::Unreachable(e.to_string()),
            };
            let mut side = Guarded::new(side);
            let kill = if !still() {
                Kill::Skipped
            } else {
                let sql = format!("KILL QUERY {}", self.thread);
                let sent: mysql_async::Result<()> =
                    async { side.conn()?.query_drop(sql).await }.await;
                match sent {
                    Ok(()) | Err(mysql_async::Error::Server(_)) => Kill::Sent,
                    Err(e) => Kill::Unreachable(e.to_string()),
                }
            };
            // Dropping the guard severs the side connection in the background, so a stalled
            // COM_QUIT never turns a sent kill into an unreachable one.
            drop(side);
            kill
        };
        tokio::time::timeout(KILL_TIMEOUT, attempt)
            .await
            .unwrap_or_else(|_| {
                Kill::Unreachable(format!("no answer within {} s", KILL_TIMEOUT.as_secs()))
            })
    }
}

/// What stderr says of a kill that never reached the server. The driver's `cause` may quote the
/// user, so it is left out while a field may hold a login.
fn unreachable_line(target: &str, flagged: Option<&str>, cause: &str) -> String {
    let why = match flagged {
        Some(field) => format!("could not connect. {}", because(field)),
        None => cause.to_owned(),
    };
    format!("dbento: cannot reach {target} to stop the statement: {why}")
}

/// Statement `g`'s KILL could not reach the server: says why on stderr and wakes its waiters.
fn abandon(door: &KillDoor, abandoned: &tokio::sync::watch::Sender<u64>, g: u64, cause: &str) {
    eprintln!("{}", unreachable_line(&door.target, door.flagged, cause));
    abandoned.send_replace(g);
}

/// Kills the running statement, then drops `held`, which severs its connection. Both run in a
/// task of their own, so a caller dropped mid-await never leaves a statement running unkilled.
async fn kill_then_sever(door: &Arc<KillDoor>, held: Held) {
    let door = Arc::clone(door);
    let _ = tokio::spawn(async move {
        door.kill().await;
        drop(held);
    })
    .await;
}

/// A connection the driver owns; dropped while it still holds one, it severs it.
struct Guarded(Option<Conn>);

impl Guarded {
    fn new(conn: Conn) -> Self {
        Guarded(Some(conn))
    }

    /// Empty only after `release`, which consumes the guard.
    fn conn(&mut self) -> mysql_async::Result<&mut Conn> {
        self.0
            .as_mut()
            .ok_or_else(|| mysql_async::DriverError::ConnectionClosed.into())
    }

    fn release(mut self) -> Option<Conn> {
        self.0.take()
    }
}

impl Drop for Guarded {
    fn drop(&mut self) {
        if let Some(conn) = self.0.take() {
            sever(conn);
        }
    }
}

/// Disconnects `conn` in the background within DRAIN_CAP; the cap dropping `disconnect`
/// mid-drain just closes the socket, since it marked the connection disconnected first.
fn sever(conn: Conn) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            let _ = tokio::time::timeout(DRAIN_CAP, conn.disconnect()).await;
        });
    }
}

/// A row read that owns the connection while it runs.
type ReadFut = BoxFuture<'static, (Guarded, mysql_async::Result<Option<Row>>)>;

/// The drain of the result sets after the current one. It has no cap of its own: mysql_async
/// cannot resume a drain dropped between result sets, so every caller polls it in place under
/// a deadline and, past it, keeps polling while the statement is killed.
type DrainFut = BoxFuture<'static, (Guarded, mysql_async::Result<u32>)>;

/// A drain in flight, polled in place, and the count of the rows and sets it has read. The
/// count moves with the drain, so a wait resumed after a dropped caller still sees it.
struct Drain {
    fut: DrainFut,
    read: Arc<AtomicU64>,
}

impl Drain {
    /// A drain that reports no progress: its count never moves.
    fn uncounted(fut: DrainFut) -> Drain {
        Drain {
            fut,
            read: Arc::default(),
        }
    }
}

impl Future for Drain {
    type Output = (Guarded, mysql_async::Result<u32>);

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        self.fut.as_mut().poll(cx)
    }
}

/// A statement of Dbento's own: it waits out the KILLs it was given, then runs under DRAIN_CAP,
/// shaped as a drain that read no result sets. `None` means the cap cut it: the connection then
/// needs a kill, and the future is never polled again.
type ChoreFut = BoxFuture<'static, (Guarded, Option<mysql_async::Result<u32>>)>;

/// The connection at rest, or inside a row read or a drain still in flight. Every await
/// polls the future where it is stored, so a caller dropped mid-await loses nothing.
enum Held {
    Idle(Guarded),
    Reading(ReadFut),
    Draining(Drain),
    /// A statement Dbento sends between the user's, so a cap that cuts it stopped nothing of
    /// the user's.
    Housekeeping(Chore, ChoreFut),
}

/// Which of Dbento's own statements a `Held::Housekeeping` runs.
#[derive(Clone, Copy)]
enum Chore {
    /// Ends a read-only statement's transaction.
    Rollback,
    /// Ends the lock around a read-only statement; `taken` as in `Owed::Lock`.
    Unlock { taken: bool },
    /// `DO 0`, whose OK packet carries the transaction state.
    Probe,
    /// Sets a pinned EXPLAIN's `explain_json_format_version` back.
    Restore,
}

/// What the read-only transaction around the last statement still needs.
enum Owed {
    /// A `ROLLBACK` of `START TRANSACTION READ ONLY`.
    Rollback,
    /// The end of the lock `id`; `taken` once the server said OK to its start.
    Lock { id: LockId, taken: bool },
}

/// How a lock ended, by the answer to its `XA ROLLBACK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockEnd {
    /// The statement stayed inside its lock.
    Clean,
    /// The lock was taken and is gone, so the statement left it and may have written.
    Escaped,
    /// The lock was never taken; another transaction may still be open.
    NotHeld,
    /// Nothing says how it ended, so the connection cannot be used again.
    Lost,
}

/// Judges the answer to `XA ROLLBACK`: OK, a server error's number, or `None` for a cap or a
/// lost connection.
fn lock_end(answer: Result<(), Option<u16>>, taken: bool) -> LockEnd {
    match answer {
        Ok(()) => LockEnd::Clean,
        // 1397: no transaction has this id. 1400: another transaction is open instead.
        Err(Some(1397 | 1400)) if taken => LockEnd::Escaped,
        Err(Some(1397 | 1400)) => LockEnd::NotHeld,
        Err(_) => LockEnd::Lost,
    }
}

/// What a finished read or drain produced.
enum Step {
    Read((Guarded, mysql_async::Result<Option<Row>>)),
    Drained((Guarded, mysql_async::Result<u32>)),
}

/// The session's connection while no stream holds it, and what the last drain left behind.
/// Dropped with the session, its held connection severs through `Guarded`.
struct Slot {
    held: Option<Held>,
    /// The transaction state, published whenever the connection comes to rest.
    txn: TxnCell,
    /// The session is read-only or the AI's, so its state is always `Idle` and never read from
    /// flags.
    read_only: bool,
    /// The status flags of the last OK packet seen at rest; `None` until one is seen.
    last_flags: Option<StatusFlags>,
    /// The connection has a pending result that the next request must drain first.
    unread: bool,
    /// A drain error not yet reported to the caller.
    unreported: Option<ExecuteError>,
    /// The flag of a COMMIT whose caller is gone, while `held` still reads its answer.
    unread_commit: Option<Arc<AtomicBool>>,
    /// What a settle cut short left for the next one, more than the cap when KILLs were still
    /// in flight; `None` is the full `DRAIN_CAP`.
    settle_budget: Option<Duration>,
    /// What is left of the wait for a killed statement's end after settles cut short; `None`
    /// until a cap begins one, and again once a settle finishes.
    cap_left: Option<Duration>,
    /// The pending result's stream already returned its stop, so the drain's error is not
    /// reported again.
    stop_reported: bool,
    /// What ends a read-only statement's transaction; settle sends it once nothing is unread.
    owed: Option<Owed>,
    /// The value a pinned EXPLAIN still owes the session's `explain_json_format_version`;
    /// settle sets it back once nothing is unread.
    owed_json_version: Option<u32>,
    /// A settle severed the connection under a statement whose KILL never arrived, so the
    /// statement was stopped and its end was not seen. Never reset: the session is closed.
    end_unseen: Arc<AtomicBool>,
    /// A statement of the user's was sent and its end has not been read.
    unanswered: bool,
    /// Set by `close`; see `MysqlDriver::later_lost`.
    later_lost: Arc<AtomicBool>,
    /// The session's print settings as last seen; None once a statement may have changed them.
    printing: Option<PrintSettings>,
}

impl Slot {
    /// A fresh session's slot: `conn` at rest and no transaction open.
    fn new(conn: Conn, read_only: bool) -> Slot {
        Slot {
            last_flags: conn.last_ok_packet().map(|ok| ok.status_flags()),
            held: Some(Held::Idle(Guarded::new(conn))),
            txn: TxnCell::new(TxnState::Idle),
            read_only,
            unread: false,
            unreported: None,
            unread_commit: None,
            settle_budget: None,
            cap_left: None,
            stop_reported: false,
            owed: None,
            owed_json_version: None,
            end_unseen: Arc::default(),
            unanswered: false,
            later_lost: Arc::default(),
            printing: None,
        }
    }

    /// Keeps the refusal `e` of a COMMIT nobody waits for, told as one with an error kept before.
    fn keep_refusal(&mut self, e: &mysql_async::Error) {
        let e = commit_refusal(self, e);
        self.unreported = Some(match self.unreported.take() {
            Some(earlier) => e.behind(&earlier),
            None => e,
        });
    }
}

/// The error a refused COMMIT is kept as. An interrupted one may still have committed.
fn commit_refusal(slot: &Slot, e: &mysql_async::Error) -> ExecuteError {
    let error = statement_error(slot, e, None);
    if interrupted(e) {
        ExecuteError::answer_lost(error.to_string(), true)
    } else {
        error
    }
}

/// Publishes the transaction state of `conn`, which is at rest, from its last OK packet's
/// status flags. An ERR clears that packet; the state is then `Idle` when the last known flags
/// rule a transaction out, and otherwise owed to a probe: true, with nothing published.
fn publish_flags(shared: &Shared, conn: &mut Guarded) -> bool {
    let mut slot = lock(shared);
    if slot.read_only {
        slot.txn.publish(TxnState::Idle);
        return false;
    }
    let flags = conn
        .conn()
        .ok()
        .and_then(|c| c.last_ok_packet())
        .map(|ok| ok.status_flags());
    let in_trans = match flags {
        Some(flags) => {
            slot.last_flags = Some(flags);
            flags.contains(StatusFlags::SERVER_STATUS_IN_TRANS)
        }
        None => match slot.last_flags {
            Some(last)
                if last.contains(StatusFlags::SERVER_STATUS_AUTOCOMMIT)
                    && !last.contains(StatusFlags::SERVER_STATUS_IN_TRANS) =>
            {
                false
            }
            Some(_) | None => return true,
        },
    };
    slot.txn.publish(if in_trans {
        TxnState::Open
    } else {
        TxnState::Idle
    });
    false
}

/// Publishes the state of `conn` at rest, asking the server with `DO 0` when a transaction may
/// be open. Callers end the statement's generation first, so no stop lands on the probe, and
/// leave nothing unread. `None` once the probe's fatal error or the cap severed the connection.
async fn publish_at_rest(
    shared: &Shared,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
    mut conn: Guarded,
) -> Option<Guarded> {
    if !publish_flags(shared, &mut conn) {
        return Some(conn);
    }
    let (conn, probed) = probe(cancel.kills_sent(), conn).await;
    probe_ended(shared, door, conn, probed).await
}

/// Publishes what the probe's answer says. A server error leaves the state `Unknown` for the
/// next statement's own answer to settle; a fatal error or the cap severs the connection too.
async fn probe_ended(
    shared: &Shared,
    door: &Arc<KillDoor>,
    mut conn: Guarded,
    probed: Option<mysql_async::Result<u32>>,
) -> Option<Guarded> {
    match probed {
        Some(Ok(_)) => {
            if publish_flags(shared, &mut conn) {
                lock(shared).txn.publish(TxnState::Unknown);
            }
            Some(conn)
        }
        Some(Err(e)) if !e.is_fatal() => {
            lock(shared).txn.publish(TxnState::Unknown);
            Some(conn)
        }
        Some(Err(_)) => {
            lock(shared).txn.publish(TxnState::Unknown);
            drop(conn);
            None
        }
        None => {
            lock(shared).txn.publish(TxnState::Unknown);
            kill_then_sever(door, Held::Idle(conn)).await;
            None
        }
    }
}

/// Passes `e` through, closing the transaction state first when it ends the session.
fn closing(shared: &Shared, e: ExecuteError) -> ExecuteError {
    if e.closes_session() {
        lock(shared).txn.close();
    }
    e
}

/// What the settle before one of Dbento's own requests means for that request. An earlier
/// statement's drain error stays that statement's; only a lost session counts, and an escape from
/// the read-only transaction keeps its own words.
fn settled_for_own(settled: Result<(), ExecuteError>) -> Result<(), ExecuteError> {
    match settled {
        Err(ExecuteError::ReadOnlyEscaped) => Err(ExecuteError::ReadOnlyEscaped),
        Err(e) if e.closes_session() => Err(ExecuteError::SessionClosed),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Never locked across an await.
type Shared = Arc<Mutex<Slot>>;

/// A catalog query or bound statement that owns the connection while it runs.
type CatalogFut = BoxFuture<'static, (Guarded, mysql_async::Result<Answer>)>;

/// What one statement left behind: its first result set, then its OK packet's counts.
struct Answer {
    rows: Vec<Row>,
    affected: u64,
    warnings: u16,
}

/// Runs `sql` with `params` as strings over the binary protocol, or over the text protocol
/// when there are none. Matched rows rely on CLIENT_FOUND_ROWS, set at connect.
async fn answer(conn: &mut Conn, sql: String, params: Vec<Value>) -> mysql_async::Result<Answer> {
    let rows = if params.is_empty() {
        conn.query_iter(sql)
            .await?
            .collect_and_drop::<Row>()
            .await?
    } else {
        conn.exec_iter(sql, Params::Positional(params))
            .await?
            .collect_and_drop::<Row>()
            .await?
    };
    Ok(Answer {
        rows,
        affected: conn.affected_rows(),
        warnings: conn.get_warnings(),
    })
}

/// A catalog query in flight as statement `g`. Dropped before it finished, as an MCP cancel
/// drops it, it parks the query in the slot as a drain and kills it, so the next request's
/// settle reads back the interruption instead of the session being severed. A COMMIT is parked the
/// same way but the drop does not kill it, since one cut short may still have committed; only
/// the settle that reads it does, once past its cap.
struct Asked<'a> {
    shared: &'a Shared,
    cancel: &'a MysqlCancel,
    g: u64,
    fut: Option<CatalogFut>,
    /// The flag of the COMMIT this waits for; `None` for anything else.
    commit: Option<Arc<AtomicBool>>,
}

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        let Some(fut) = self.fut.take() else {
            return;
        };
        if let Some(sent) = self.commit.take() {
            let answer = fut.map(|(held, rows)| (held, rows.map(|_| 0)));
            let mut slot = lock(self.shared);
            slot.held = Some(Held::Draining(Drain::uncounted(Box::pin(answer))));
            slot.unread_commit = Some(sent);
            return;
        }
        // Nobody waits for this answer, so only a fatal error, which closes the session, is kept.
        let drain = Drain::uncounted(Box::pin(fut.map(|(held, rows)| {
            let ended = match rows {
                Err(e) if e.is_fatal() => Err(e),
                _ => Ok(0),
            };
            (held, ended)
        })));
        lock(self.shared).held = Some(Held::Draining(drain));
        self.cancel.stop(self.g, Stop::Cancelled);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MysqlScript {
    /// The transaction state the connection last published at rest; no I/O.
    pub(crate) fn transaction_state(&self) -> TxnState {
        lock(&self.shared).txn.get()
    }
}

impl Drop for MysqlStream {
    fn drop(&mut self) {
        let mut slot = lock(&self.shared);
        // A drain left in flight keeps what is left of its cap for the settle that finishes it.
        if let (Some(Held::Draining(_)), Some(by)) = (&self.held, self.drain_by) {
            slot.settle_budget = Some(by.saturating_duration_since(tokio::time::Instant::now()));
        }
        if let Some(held) = self.held.take() {
            slot.held = Some(held);
        }
        // Dropped while its ending or probe ran, the stream never told how the statement
        // failed. A stop it did tell is not here: `next_event` answers one only before an ending.
        if let Some(Err(e)) = self.ending.take() {
            slot.unreported.get_or_insert(e);
        }
        slot.unread |= self.unread || !self.finished;
    }
}

impl MysqlDriver {
    pub(crate) fn server(&self) -> ServerInfo {
        self.server
    }

    /// Reads true once a settle or close answered for a statement it stopped without seeing its
    /// end. Shared, so it can still be read after `close` took the driver.
    pub(crate) fn end_unseen(&self) -> Arc<AtomicBool> {
        Arc::clone(&lock(&self.shared).end_unseen)
    }

    /// Reads true once `close` returned an earlier statement's error although a later one's answer
    /// was lost. Shared as `end_unseen` is.
    pub(crate) fn later_lost(&self) -> Arc<AtomicBool> {
        Arc::clone(&lock(&self.shared).later_lost)
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.settings_changed.load(Ordering::SeqCst)
    }

    /// The transaction state the connection last published at rest; no I/O.
    pub(crate) fn transaction_state(&self) -> TxnState {
        lock(&self.shared).txn.get()
    }

    /// Whether a LOCK TABLES ran on this session and no UNLOCK TABLES succeeded since.
    pub(crate) fn tables_locked(&self) -> bool {
        self.tables_locked.load(Ordering::SeqCst)
    }

    /// Whether a scope-less SET TRANSACTION still waits for the session's next transaction.
    pub(crate) fn next_transaction_pending(&self) -> bool {
        self.next_txn_pending.load(Ordering::SeqCst)
    }

    /// Starts a script whose every statement runs in its own read-only transaction behind the
    /// session's read-only variable, on a writable session. It takes no lock, under which MySQL
    /// cannot read the user's own temporary tables, so a statement the server cannot prepare is
    /// refused before it is sent.
    pub(crate) fn start_read_only_script(&mut self, sql: &str) -> MysqlScript {
        let mut script = self.start(sql, true);
        script.resets_timeout = self.read_only;
        script.refuses_unprepared = true;
        script.fence = Fence::Transaction;
        script
    }

    /// The session's read-only variable, read before an export sets it.
    pub(crate) async fn session_read_only(&mut self) -> Result<bool, ExecuteError> {
        let sql = format!("SELECT @@SESSION.{}", read_only_var(self.server));
        let text = first_cell(self.ask(sql, Vec::new()).await?)?;
        Ok(text.trim() != "0")
    }

    /// Sets the session's read-only variable back to `on`.
    pub(crate) async fn set_session_read_only(&mut self, on: bool) -> Result<(), ExecuteError> {
        let var = read_only_var(self.server);
        let sql = format!("SET SESSION {var} = {}", u8::from(on));
        self.ask(sql, Vec::new()).await.map(drop)
    }

    /// A script over `sql`'s statements, each in its own read-only transaction when `read_only`.
    fn start(&mut self, sql: &str, read_only: bool) -> MysqlScript {
        let pieces: Vec<String> = crate::ranges::statement_ranges(Engine::Mysql, sql)
            .into_iter()
            .map(|r| sql[r].trim().to_owned())
            .collect();
        MysqlScript {
            shared: Arc::clone(&self.shared),
            pieces: pieces.into_iter(),
            current: None,
            ended: false,
            failed_settling: false,
            door: Arc::clone(&self.door),
            cancel: Arc::clone(&self.cancel),
            settings_changed: Arc::clone(&self.settings_changed),
            net_write_raised: Arc::clone(&self.net_write_raised),
            tables_locked: Arc::clone(&self.tables_locked),
            next_txn_pending: Arc::clone(&self.next_txn_pending),
            current_txn_control: false,
            timeout: self.timeout,
            prepare_spent: Duration::ZERO,
            read_only,
            fence: self.fence,
            resets_timeout: read_only,
            refuses_unprepared: false,
            server: self.server,
            looks: self.looks.take(),
        }
    }

    /// Opens a transaction with `START TRANSACTION`, once the session owes nothing and none
    /// is open.
    pub(crate) async fn begin(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        match self.transaction_state() {
            TxnState::Idle => {}
            TxnState::Open | TxnState::Failed => return Err(TxnError::AlreadyOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.txn_command("START TRANSACTION").await?)
    }

    /// Commits the open transaction; a COMMIT whose session ends before the answer is
    /// `CommitUnknown`. `sent` is as for `send_commit`.
    pub(crate) async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        // A lost session, or a cancel that had to sever the connection mid-COMMIT (the state
        // then reads Unknown), leaves the server's answer unread.
        match self.send_commit(sent).await {
            Ok(()) => Ok(()),
            Err(lost) if lost.closes_session() || self.transaction_state() == TxnState::Unknown => {
                Err(TxnError::CommitUnknown(lost))
            }
            Err(other) => Err(TxnError::Session(other)),
        }
    }

    /// Sends COMMIT on the settled connection and sets `sent` in the poll that does; whoever reads
    /// the answer clears it. Dropped, it leaves the COMMIT running, and the next settle or close
    /// reads the answer and tells a refusal once. A lost connection leaves `sent` set.
    async fn send_commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), ExecuteError> {
        let cancel = &self.cancel;
        let Some(g) = cancel.begin().await else {
            return Err(ExecuteError::Cancelled);
        };
        let mut held = take_idle(&self.shared)
            .inspect_err(|_| cancel.end())
            .map_err(|e| closing(&self.shared, e))?;
        let sending = Arc::clone(sent);
        let mut asked = Asked {
            shared: &self.shared,
            cancel,
            g,
            fut: Some(Box::pin(async move {
                let rows = match held.conn() {
                    Ok(conn) => {
                        sending.store(true, Ordering::SeqCst);
                        answer(conn, "COMMIT".to_owned(), Vec::new()).await
                    }
                    Err(e) => Err(e),
                };
                (held, rows)
            })),
            commit: Some(Arc::clone(sent)),
        };
        let Some(fut) = asked.fut.as_mut() else {
            return Err(closing(&self.shared, ExecuteError::SessionClosed));
        };
        let answered = unless_abandoned(cancel, g, fut).await;
        asked.fut = None;
        let Some((held, answer)) = answered else {
            return Err(abandoned_error(&self.shared, cancel, g));
        };
        let stop = cancel.stopped(g);
        cancel.end();
        let refused = match answer {
            Err(e) if e.is_fatal() => {
                return Err(closing(&self.shared, ExecuteError::SessionClosed));
            }
            answer => answer.err(),
        };
        // The refusal and the connection wait where a settle finds them before anything is
        // awaited, so a call dropped while the state is asked for loses neither.
        let parked = refused.map(|e| {
            let (own, kept) = {
                let slot = lock(&self.shared);
                (statement_error(&slot, &e, stop), commit_refusal(&slot, &e))
            };
            (own, Parked::new(&self.shared, kept))
        });
        lock(&self.shared).held = Some(Held::Idle(held));
        sent.store(false, Ordering::SeqCst);
        // A connection lost here leaves the state unknown, which `commit` reads.
        let _ = settle(&self.shared, &self.door, cancel).await;
        if let Some((own, parked)) = parked {
            parked.take_back();
            return Err(own);
        }
        self.next_txn_pending.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Rolls the open transaction back.
    pub(crate) async fn rollback(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        Ok(self.txn_command("ROLLBACK").await?)
    }

    /// Runs a transaction command on the settled connection, which publishes like any
    /// statement. No watchdog, and an OK answer wins over a cancel that lost the race to it.
    async fn txn_command(&mut self, sql: &str) -> Result<(), ExecuteError> {
        self.ask_on_settled(sql.to_owned(), Vec::new(), true)
            .await?;
        self.next_txn_pending.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// Settles before a transaction command, so the published state is the last statement's.
    async fn settle_for_txn(&self) -> Result<(), TxnError> {
        crate::txn::settled_for_txn(settle(&self.shared, &self.door, &self.cancel).await)
    }

    /// Runs Dbento's own catalog text on the session's connection after settling it, as every
    /// request does; rows come from the text protocol, so every cell is bytes or NULL. It is a
    /// statement of its own generation, so the timeout and cancel stop it as they stop a query.
    pub(crate) async fn catalog(&mut self, sql: &str) -> Result<Vec<Row>, IntrospectError> {
        // Dbento's own reads change no setting, so what was known before one still holds.
        let known = lock(&self.shared).printing.take();
        let rows = self.ask(sql.to_owned(), Vec::new()).await?.rows;
        lock(&self.shared).printing = known;
        Ok(rows)
    }

    /// Has the next script note whether its settings are as expected.
    pub(crate) fn look_at_print(&mut self) -> PrintLooks {
        Arc::clone(self.looks.insert(Arc::default()))
    }

    /// Reads the settings that shape printed text, those an apply session takes on first, and
    /// remembers them until a statement may change one.
    pub(crate) async fn print_settings(&mut self) -> Result<PrintSettings, IntrospectError> {
        let rows = self.catalog(PRINT_SQL).await?;
        let row = rows.first().ok_or_else(|| IntrospectError::Unexpected {
            message: "the session settings are missing".to_owned(),
        })?;
        let found = print_settings_of(row)?;
        lock(&self.shared).printing = Some(found.clone());
        Ok(found)
    }

    /// The settings behind a settled result; None when the server does not tell them. A cancel
    /// meant for the result may meet the first question, so it is asked again.
    pub(crate) async fn look_behind(&mut self) -> Option<PrintSettings> {
        let asked = async {
            match self.print_settings().await {
                Ok(found) => Some(found),
                Err(_) => self.print_settings().await.ok(),
            }
        };
        tokio::time::timeout(ANSWER_WAIT, asked).await.ok()?
    }

    /// As `catalog`, with `params` bound as text (binary protocol); select only text columns.
    pub(crate) async fn catalog_bound(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Row>, IntrospectError> {
        let values = params
            .iter()
            .map(|p| Value::Bytes(p.as_bytes().to_vec()))
            .collect();
        Ok(self.ask(sql.to_owned(), values).await?.rows)
    }

    /// Settles what earlier statements owe, spending every earlier cancel; as for `ask`, only
    /// a lost session fails it.
    pub(crate) async fn prepare_explain(&mut self) -> Result<(), ExecuteError> {
        settled_for_own(settle(&self.shared, &self.door, &self.cancel).await)
    }

    /// Runs one EXPLAIN on a connection `prepare_explain` settled and returns the first cell of
    /// the single row it prints: the JSON document or the ANALYZE tree. No row, or a NULL, is
    /// `Unsupported`. On a read-only session it runs inside the same fence as a statement. With
    /// `pin_v1` it runs under `explain_json_format_version` 1, and the session's own value is set
    /// back once the fence ended, also on error, cancel or drop. Nothing settles before the
    /// EXPLAIN is sent, so a cancel since the prepare stops its next step. `ReadOnlyEscaped`
    /// outranks the plan and the EXPLAIN's own error, which outranks any other error of the
    /// settle after it.
    pub(crate) async fn explain(
        &mut self,
        sql: &str,
        pin_v1: bool,
    ) -> Result<String, ExecuteError> {
        let owed = if pin_v1 {
            self.pin_json_v1().await?
        } else {
            None
        };
        if owed.is_none() && !self.read_only {
            return first_cell(self.ask_settled(sql.to_owned(), Vec::new()).await?);
        }
        let explained = self.explain_fenced(sql).await;
        // Isolate this settle's own outcome from any earlier drain error still waiting.
        let aside = SetAside::new(&self.shared);
        let settled = settle(&self.shared, &self.door, &self.cancel).await;
        let mut cleanup = aside.put_back();
        if explained.is_err()
            && let Some(e) = cleanup.take()
        {
            lock(&self.shared).unreported.get_or_insert(e);
        }
        let answer = match (explained, settled) {
            (Ok(answer), Ok(())) => answer,
            (Ok(_), Err(ended)) => return Err(ended),
            (Err(own), Ok(())) => return Err(own),
            (Err(own), Err(ended)) => return Err(stop_or(Err(own), ended)),
        };
        cleanup.map_or(Ok(()), Err)?;
        first_cell(answer)
    }

    /// Sends an EXPLAIN, on a read-only session inside a fence of its own that the next settle
    /// ends. A fence the server refuses keeps the EXPLAIN from being sent.
    async fn explain_fenced(&mut self, sql: &str) -> Result<Answer, ExecuteError> {
        if self.read_only {
            let id = match self.fence {
                Fence::Lock => Some(LockId::new()?),
                Fence::Transaction => None,
            };
            let locking = id.is_some();
            let sets = statement_sets(self.server, true, self.timeout, false, id.as_ref());
            // Owed before it is sent, so any failure or drop after this point still ends it.
            lock(&self.shared).owed = Some(match id {
                Some(id) => Owed::Lock { id, taken: false },
                None => Owed::Rollback,
            });
            if let Some(sets) = sets {
                self.ask_settled(sets, Vec::new())
                    .await
                    .map_err(|e| if locking { not_locked(e) } else { e })?;
            }
            // From here on, a lock that is gone means the EXPLAIN left it.
            if let Some(Owed::Lock { taken, .. }) = &mut lock(&self.shared).owed {
                *taken = true;
            }
        }
        self.ask_settled(sql.to_owned(), Vec::new()).await
    }

    /// Switches the session to JSON v1 when it is on another version and returns the value now
    /// owed; `None` when nothing needs restoring, also on a server without the variable.
    async fn pin_json_v1(&mut self) -> Result<Option<u32>, ExecuteError> {
        let read = "SELECT @@session.explain_json_format_version".to_owned();
        let answer = match self.ask_settled(read, Vec::new()).await {
            Ok(answer) => answer,
            Err(ExecuteError::Database { code, .. }) if code == "1193" => return Ok(None),
            Err(e) => return Err(e),
        };
        let text = first_cell(answer)?;
        let version = text
            .trim()
            .parse::<u32>()
            .map_err(|_| ExecuteError::Unsupported {
                reason: format!("explain_json_format_version reads {text:?}, not a number"),
            })?;
        if version == 1 {
            return Ok(None);
        }
        // Owed before the SET is sent, so a dropped SET is still undone at the next settle.
        lock(&self.shared).owed_json_version = Some(version);
        let set = "SET SESSION explain_json_format_version = 1".to_owned();
        if let Err(e) = self.ask_settled(set, Vec::new()).await {
            // A SET the server refused changed nothing, so nothing is owed.
            if matches!(e, ExecuteError::Database { .. }) {
                lock(&self.shared).owed_json_version = None;
            }
            return Err(e);
        }
        Ok(Some(version))
    }

    /// Runs one statement as `catalog` does, binding `params` when there are any.
    async fn ask(&mut self, sql: String, params: Vec<Value>) -> Result<Answer, ExecuteError> {
        settled_for_own(settle(&self.shared, &self.door, &self.cancel).await)?;
        self.ask_settled(sql, params).await
    }

    /// The body of `ask` on a connection already settled, so no owed work runs before it.
    async fn ask_settled(
        &mut self,
        sql: String,
        params: Vec<Value>,
    ) -> Result<Answer, ExecuteError> {
        self.ask_on_settled(sql, params, false).await
    }

    /// As `ask_settled`. A transaction `command` runs without the statement-timeout watchdog,
    /// and its OK answer is kept even when a stop raced it.
    async fn ask_on_settled(
        &mut self,
        sql: String,
        params: Vec<Value>,
        command: bool,
    ) -> Result<Answer, ExecuteError> {
        let cancel = &self.cancel;
        lock(&self.shared).printing = None;
        let Some(g) = cancel.begin().await else {
            return Err(ExecuteError::Cancelled);
        };
        // The watchdog bounds it on both flavors: neither MySQL's max_execution_time nor
        // MariaDB's max_statement_time ends a metadata-lock wait.
        if let Some(after) = self.timeout.filter(|_| !command) {
            cancel.arm(g, after);
        }
        let mut held = take_idle(&self.shared)
            .inspect_err(|_| cancel.end())
            .map_err(|e| closing(&self.shared, e))?;
        let mut asked = Asked {
            shared: &self.shared,
            cancel,
            g,
            fut: Some(Box::pin(async move {
                let rows = match held.conn() {
                    Ok(conn) => answer(conn, sql, params).await,
                    Err(e) => Err(e),
                };
                (held, rows)
            })),
            commit: None,
        };
        let Some(fut) = asked.fut.as_mut() else {
            return Err(closing(&self.shared, ExecuteError::SessionClosed));
        };
        let answered = unless_abandoned(cancel, g, fut).await;
        // Finished or abandoned, the query is no longer the slot's to keep.
        asked.fut = None;
        let Some((held, answer)) = answered else {
            return Err(abandoned_error(&self.shared, cancel, g));
        };
        match answer {
            Ok(answer) => {
                // A stop that raced a query which then finished is still its error, except for a
                // transaction command, whose OK says the server already acted on it.
                let finished = if command {
                    cancel.end();
                    Ok(())
                } else {
                    cancel.finish(g)
                };
                if let Some(held) = publish_at_rest(&self.shared, &self.door, cancel, held).await {
                    lock(&self.shared).held = Some(Held::Idle(held));
                }
                finished?;
                Ok(answer)
            }
            // A server error such as a table dropped meanwhile keeps the session; a fatal one
            // drops the guard, severing the connection and leaving the slot empty.
            Err(e) if !e.is_fatal() => {
                let err = statement_error(&lock(&self.shared), &e, cancel.stopped(g));
                cancel.end();
                if let Some(held) = publish_at_rest(&self.shared, &self.door, cancel, held).await {
                    lock(&self.shared).held = Some(Held::Idle(held));
                }
                Err(err)
            }
            Err(_) => {
                cancel.end();
                Err(closing(&self.shared, ExecuteError::SessionClosed))
            }
        }
    }

    /// Runs one bound statement and returns the rows it matched.
    pub(crate) async fn run_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<u64, ExecuteError> {
        Ok(self.bound(sql, params).await?.affected)
    }

    /// Runs one bound statement and returns its first result set's cells: NULL as `Null`,
    /// binary columns as `Bytes`, every other string as `Text`.
    pub(crate) async fn query_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<EditValue>>, ExecuteError> {
        let answer = self.bound(sql, params).await?;
        answer
            .rows
            .iter()
            .map(|row| (0..row.len()).map(|ix| bound_cell(row, ix)).collect())
            .collect()
    }

    /// The `(Level, Message)` rows of `SHOW WARNINGS` after the last bound statement;
    /// empty without asking the server when its OK packet counted none.
    pub(crate) async fn bound_warnings(&mut self) -> Result<Vec<(String, String)>, ExecuteError> {
        if self.last_warnings == 0 {
            return Ok(Vec::new());
        }
        let shown = self.ask("SHOW WARNINGS".to_owned(), Vec::new()).await?;
        // SHOW WARNINGS reports Level, Code, Message.
        let text = |row: &Row, ix: usize| {
            catalog::cell(row, ix)
                .map(Option::unwrap_or_default)
                .map_err(|e| ExecuteError::Unsupported {
                    reason: e.to_string(),
                })
        };
        shown
            .rows
            .iter()
            .map(|row| Ok((text(row, 0)?, text(row, 2)?)))
            .collect()
    }

    /// Sends `params` as UTF-8 or raw bytes and keeps the warning count for `bound_warnings`;
    /// a failed statement leaves no count behind.
    async fn bound(&mut self, sql: &str, params: &[Param]) -> Result<Answer, ExecuteError> {
        self.last_warnings = 0;
        let values = params
            .iter()
            .map(|p| match p {
                Param::Text(t) => Value::Bytes(t.as_bytes().to_vec()),
                Param::Bytes(b) => Value::Bytes(b.clone()),
                Param::Number(_) => {
                    unreachable!("bound() keeps a number key part as text off SQLite")
                }
            })
            .collect();
        let answer = self.ask(sql.to_owned(), values).await?;
        self.last_warnings = answer.warnings;
        Ok(answer)
    }

    /// Whether `@@lower_case_table_names` was 1 or 2 at connect.
    pub(crate) fn fold_names(&self) -> bool {
        self.fold_names
    }

    /// `DATABASE()` once a USE moved the session off the one it opened on; None on failure.
    pub(crate) async fn moved_database(&mut self) -> Option<String> {
        let rows = self.catalog("SELECT DATABASE()").await.ok()?;
        let now = catalog::cell(rows.first()?, 0).ok()??;
        (Some(&now) != self.opened_on.as_ref()).then_some(now)
    }
}

impl Driver for MysqlDriver {
    type Script = MysqlScript;
    type Stream = MysqlStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        // Every file is read and checked here, before any I/O; side connections reuse its dial.
        let ssl = match conn.tls() {
            Some(TlsMode::Verify) => Some(ssl_opts(conn, params.ca, params.key_passphrase)?),
            _ => None,
        };
        let opts: Opts = OptsBuilder::default()
            .ip_or_hostname(conn.host().unwrap_or("localhost"))
            .tcp_port(conn.port().unwrap_or(3306))
            .user(
                conn.ai()
                    .and_then(|ai| ai.user())
                    .filter(|_| params.ai)
                    .or(conn.user()),
            )
            .pass(params.secret.map(|s| s.expose()))
            .db_name(conn.database())
            .prefer_socket(false)
            .client_found_rows(true)
            .tcp_keepalive(Some(KEEPALIVE))
            .init(vec!["SET NAMES utf8mb4"])
            .ssl_opts(ssl)
            .into();
        let dial = MyDial::new(opts, conn, &params.dialer);
        let handshake = async {
            let mut c = dial.conn().await.map_err(|e| match e {
                Dialed::Route(e) => e,
                Dialed::Mysql(e) => connect_error(conn, &e),
            })?;
            let (version, lower_case, opened_on): (String, u8, Option<String>) = c
                .query_first("SELECT VERSION(), @@lower_case_table_names, DATABASE()")
                .await
                .map_err(|e| connect_error(conn, &e))?
                .unwrap_or_default();
            // MariaDB names itself in VERSION(); Oracle MySQL never does.
            let flavor = if version.contains("MariaDB") {
                Flavor::Mariadb
            } else {
                Flavor::Mysql
            };
            let server = ServerInfo {
                flavor,
                version: c.server_version(),
            };
            if let Some(sets) = connect_sets(server, params.read_only, params.timeout) {
                c.query_drop(sets)
                    .await
                    .map_err(|e| connect_error(conn, &e))?;
            }
            let fence = if params.read_only {
                Box::pin(probe_fence(&mut c))
                    .await
                    .map_err(|e| connect_error(conn, &e))?
            } else {
                Fence::Transaction
            };
            Ok::<_, ConnectError>((c, server, fence, lower_case != 0, opened_on))
        };
        let (c, server, fence, fold_names, opened_on) =
            tokio::time::timeout(CONNECT_TIMEOUT, handshake)
                .await
                .map_err(|_| ConnectError::Open {
                    message: format!(
                        "{}: the server did not answer within {} s",
                        conn.display_target(),
                        CONNECT_TIMEOUT.as_secs()
                    ),
                    cause: ConnectReason::TimedOut {
                        after: CONNECT_TIMEOUT,
                    },
                })??;
        let door = Arc::new(KillDoor {
            dial,
            thread: c.id(),
            target: conn.display_target(),
            flagged: first_flagged(conn),
        });
        let shared = Arc::new(Mutex::new(Slot::new(
            c,
            params.read_only || params.ai_session,
        )));
        Ok(MysqlDriver {
            shared,
            server,
            cancel: Arc::new(MysqlCancel::new(Arc::clone(&door))),
            door,
            settings_changed: Arc::default(),
            net_write_raised: Arc::default(),
            tables_locked: Arc::default(),
            next_txn_pending: Arc::default(),
            timeout: params.timeout,
            read_only: params.read_only,
            fence,
            fold_names,
            opened_on,
            last_warnings: 0,
            looks: None,
        })
    }

    fn start_script(&mut self, sql: &str) -> MysqlScript {
        self.start(sql, self.read_only)
    }

    /// `Database` when the connect probe found the lock, which holds every statement and Explain;
    /// else best effort. It never moves later.
    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        requested.then_some(match self.fence {
            Fence::Lock => ReadOnlyEnforcement::Database,
            Fence::Transaction => ReadOnlyEnforcement::BestEffort,
        })
    }

    async fn prepare_next(script: &mut MysqlScript) -> Option<Result<Prepared, ExecuteError>> {
        if script.ended {
            return None;
        }
        // Settle before reporting the end too, so a result cut at the last statement drains.
        if let Err(e) = settle(&script.shared, &script.door, &script.cancel).await {
            script.ended = true;
            script.failed_settling = !matches!(e, ExecuteError::SessionClosed);
            return Some(Err(e));
        }
        let Some(sql) = script.pieces.next() else {
            script.ended = true;
            return None;
        };
        let classification = mysql_classification(&sql);
        let mut column_count = None;
        if script.read_only {
            if classification.transaction_control {
                script.ended = true;
                return Some(Err(ExecuteError::TransactionControl {
                    reason: "transaction control is not available in a read-only session; \
                             each statement runs in its own read-only transaction"
                        .to_owned(),
                }));
            }
            // Prepare runs nothing and rejects multi-statement text the splitter could not
            // see into, so such text never reaches the server as a script.
            let started = Instant::now();
            match prepare_check(script, &sql).await {
                Ok(columns) => column_count = columns,
                Err(e) => {
                    script.ended = true;
                    return Some(Err(closing(&script.shared, e)));
                }
            }
            script.prepare_spent = started.elapsed();
        }
        script.current = Some(sql.clone());
        script.current_txn_control = classification.transaction_control;
        Some(Ok(Prepared {
            sql,
            column_count,
            classification,
        }))
    }

    fn failed_settling(script: &MysqlScript) -> bool {
        script.failed_settling
    }

    async fn is_last(script: &mut MysqlScript) -> bool {
        script.pieces.len() == 0
    }

    async fn execute(
        script: &mut MysqlScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, MysqlStream), ExecuteError> {
        let sql = script.current.take().ok_or(ExecuteError::SessionClosed)?;
        // Refused here and not at prepare, so a caller that only wants the class still gets it.
        // Nothing is armed, owed or sent yet, so the session stays as it was.
        if script.read_only && mysql_wraps_more_than_a_read(&sql) {
            return Err(ExecuteError::read_only(
                "a read-only session runs SET STATEMENT only around a statement that only reads, \
                 with no backslash or versioned comment in the text",
            )
            .saving_nothing());
        }
        // Made while nothing is armed or sent: without an id the statement does not run.
        let id = match script.fence {
            Fence::Lock => Some(LockId::new()?),
            Fence::Transaction => None,
        };
        let cancel = Arc::clone(&script.cancel);
        let Some(g) = cancel.begin().await else {
            return Err(ExecuteError::Cancelled);
        };
        // One timeout covers the prepare check and the execute; the wait between them is the
        // caller's, such as a confirmation prompt, and is not charged.
        let spent = std::mem::take(&mut script.prepare_spent);
        if let Some(after) = script.timeout {
            cancel.arm(g, after.saturating_sub(spent));
        }
        let mut held = take_idle(&script.shared)
            .inspect_err(|_| cancel.end())
            .map_err(|e| closing(&script.shared, e))?;
        let Ok(conn) = held.conn() else {
            cancel.end();
            return Err(closing(&script.shared, ExecuteError::SessionClosed));
        };
        // Only rows of an open block, which take no save, go without a look; an unknown state may
        // be none.
        let in_block = matches!(
            script.transaction_state(),
            TxnState::Open | TxnState::Failed
        );
        let looks = script.looks.take().filter(|_| !in_block);
        let known = lock(&script.shared).printing.take();
        if let Some(looks) = &looks {
            let before = match known {
                Some(known) => Some(known),
                None => match unless_abandoned(&cancel, g, look(conn)).await {
                    None => {
                        drop(held);
                        return Err(abandoned_error(&script.shared, &cancel, g));
                    }
                    Some(Err(e)) if e.is_fatal() => {
                        return Err(
                            failed(&script.shared, &script.door, &cancel, g, held, &e).await
                        );
                    }
                    Some(found) => found.ok().flatten(),
                },
            };
            // A stop that met the look was meant for the statement, which then is not sent.
            if let Some(stop) = cancel.stopped(g) {
                cancel.end();
                lock(&script.shared).held = Some(Held::Idle(held));
                return Err(stop.error());
            }
            let sure = before.is_some() && mysql_steady(&sql);
            lock(&script.shared).printing = before.clone().filter(|_| sure);
            let mut looks = looks_of(looks);
            (looks.steady, looks.sure, looks.before) = (sure, sure, Some(before));
        }
        // A parked result may wait on the client for long, so the server must not time out
        // writing its next row: net_write_timeout is raised to an hour, once until a user SET.
        let raise = limits.on_truncate == OnTruncate::Park
            && limits.max_rows.is_some()
            && !script.net_write_raised.load(Ordering::SeqCst);
        let timeout = script.timeout.filter(|_| script.resets_timeout);
        let sets = statement_sets(script.server, script.read_only, timeout, raise, id.as_ref());
        if let Some(sets) = sets {
            // Owed before it is sent, so any failure after this point still ends it.
            let locking = id.is_some();
            if script.read_only {
                lock(&script.shared).owed = Some(match id {
                    Some(id) => Owed::Lock { id, taken: false },
                    None => Owed::Rollback,
                });
            }
            if let Err(e) = conn.query_drop(sets).await {
                let e = failed(&script.shared, &script.door, &cancel, g, held, &e).await;
                return Err(if locking { not_locked(e) } else { e });
            }
            // From here on, a lock that is gone means the statement left it.
            if let Some(Owed::Lock { taken, .. }) = &mut lock(&script.shared).owed {
                *taken = true;
            }
            script.net_write_raised.fetch_or(raise, Ordering::SeqCst);
        }
        // Marked before sending: a SET or USE that then fails may still have taken effect.
        if mysql_changes_settings(&sql) {
            script.settings_changed.store(true, Ordering::SeqCst);
            script.net_write_raised.store(false, Ordering::SeqCst);
        }
        // A lock or next-transaction setting is assumed taken from the moment it is sent, and
        // given up only once the server answers OK to what ends it.
        let locks = mysql_table_locks(&sql);
        if locks == Some(true) {
            script.tables_locked.store(true, Ordering::SeqCst);
        }
        let sets_next = mysql_sets_next_transaction(&sql);
        if sets_next {
            script.next_txn_pending.store(true, Ordering::SeqCst);
        }
        // Table locks and SET TRANSACTION are transaction control too, but neither is known to
        // spend the pending settings, so only a statement that starts or ends one clears them.
        let ends_txn =
            std::mem::take(&mut script.current_txn_control) && locks.is_none() && !sets_next;
        // The pending result lives in `Conn`, so the returned wrapper can go at once and
        // each later read opens a fresh one.
        lock(&script.shared).unanswered = true;
        let sent = async { conn.query_iter(sql.as_str()).await.map(drop) };
        match unless_abandoned(&cancel, g, sent).await {
            None => {
                drop(held);
                return Err(abandoned_error(&script.shared, &cancel, g));
            }
            // Boxed, so the question does not grow the future every engine awaits.
            Some(Err(e)) => return Err(Box::pin(first_failed(script, g, held, &sql, &e)).await),
            Some(Ok(())) => {
                if locks == Some(false) {
                    script.tables_locked.store(false, Ordering::SeqCst);
                }
                if ends_txn {
                    script.next_txn_pending.store(false, Ordering::SeqCst);
                }
            }
        }
        let columns = QueryResult::<'_, '_, TextProtocol>::new(&mut *conn)
            .columns()
            .unwrap_or_else(|| Arc::from(Vec::new()));
        // A first set without columns has nothing to stream, so the sets after it drain here
        // and their error is the statement's.
        let done = if columns.is_empty() {
            // Read before the drain, which moves the count on to the sets after this one.
            let affected = conn.affected_rows();
            let affected = (affected > 0 || mysql_counts_rows(&sql)).then_some(affected);
            // The drain is polled in place, so past the cap the same future reads on while the
            // statement is killed; dropped with this call, it severs the connection.
            let deadline = tokio::time::Instant::now() + DRAIN_CAP;
            let mut draining = drain(held);
            let drained = unless_abandoned(&cancel, g, &mut draining);
            let (back, ended) = match tokio::time::timeout_at(deadline, drained).await {
                Ok(Some(out)) => out,
                Ok(None) => {
                    drop(draining);
                    return Err(abandoned_error(&script.shared, &cancel, g));
                }
                Err(_) => match stop_at_cap(&script.shared, &cancel, &mut draining).await {
                    Some((conn, CapEnd::Finished(extra))) => (conn, Ok(extra)),
                    Some((conn, CapEnd::Failed(e))) => (conn, Err(e)),
                    Some((_, CapEnd::Stopped)) => {
                        return Err(closing(&script.shared, ExecuteError::StoppedAtDrainCap));
                    }
                    Some((_, CapEnd::Unknown)) | None => {
                        return Err(closing(&script.shared, ExecuteError::SessionClosed));
                    }
                },
            };
            held = back;
            match ended {
                Ok(extra) => {
                    lock(&script.shared).unanswered = false;
                    let finished = cancel.finish(g);
                    match (
                        finished,
                        end_read_only(&script.shared, &script.door, &cancel, held).await,
                    ) {
                        // A probe that severed leaves an empty guard, which the next request
                        // finds closed; this statement still succeeded.
                        (Ok(()), Ok(conn)) => {
                            held = publish_at_rest(&script.shared, &script.door, &cancel, conn)
                                .await
                                .unwrap_or(Guarded(None));
                        }
                        (Err(stop), Ok(conn)) => {
                            if let Some(conn) =
                                publish_at_rest(&script.shared, &script.door, &cancel, conn).await
                            {
                                lock(&script.shared).held = Some(Held::Idle(conn));
                            }
                            return Err(stop);
                        }
                        (finished, Err(e)) => {
                            lock(&script.shared).txn.close();
                            return Err(stop_or(finished, e));
                        }
                    }
                    Some(outcome(0, None, affected, extra))
                }
                Err(e) => {
                    return Err(failed(&script.shared, &script.door, &cancel, g, held, &e).await);
                }
            }
        } else {
            None
        };
        let infos = columns
            .iter()
            .map(|c| ColumnInfo::new(c.name_str(), type_name(c), None).with_source(source(c)))
            .collect();
        let kinds = columns
            .iter()
            .map(|c| (always_bytes(c), c.column_type().is_numeric_type()))
            .collect();
        let stream = MysqlStream {
            shared: Arc::clone(&script.shared),
            held: Some(Held::Idle(held)),
            finished: done.is_some(),
            builder: BatchBuilder::new(columns.len()),
            columns,
            kinds,
            delivered: 0,
            limits,
            peeked: None,
            door: Arc::clone(&script.door),
            cancel,
            g,
            done,
            unread: false,
            drain_by: None,
            ending: None,
        };
        Ok((infos, stream))
    }

    async fn next_event(stream: &mut MysqlStream) -> Result<StreamItem, ExecuteError> {
        // A stopped statement hands out no more rows: the rest, and the server's 1317, are
        // left for the next settle to drain. One that already ended keeps its own ending.
        if stream.done.is_none()
            && stream.ending.is_none()
            && let Some(stop) = stream.cancel.stopped(stream.g)
        {
            stream.unread = true;
            lock(&stream.shared).stop_reported = true;
            return Err(stop.error());
        }
        while stream.done.is_none() {
            // A parked row goes first, checked against the raised limits as if it just arrived;
            // the connection is idle while one waits.
            let row = match stream.peeked.take() {
                Some(row) => row,
                None => match stream.next_row().await? {
                    Some(Ok(row)) => row,
                    Some(Err(batch)) => return Ok(StreamItem::Batch(batch)),
                    None => continue,
                },
            };
            // A row past a reached bound proves the result was cut short.
            let cut = stream
                .limits
                .cut(stream.delivered, stream.builder.total_bytes());
            match (cut, stream.limits.on_truncate) {
                (None, _) => {
                    if let Some(full) = stream.push(&row)? {
                        return Ok(StreamItem::Batch(full));
                    }
                    if stream.builder.is_full() {
                        return Ok(StreamItem::Batch(stream.builder.finish()));
                    }
                    continue;
                }
                // Under Park a row cut keeps that row and the open result for `extend`.
                (Some(TruncatedBy::Rows), OnTruncate::Park) => stream.peeked = Some(row),
                (Some(_), OnTruncate::Close) => {
                    // The cut severs the connection, so the session can report no state again.
                    lock(&stream.shared).txn.close();
                    if let Some(held) = stream.held.take() {
                        kill_then_sever(&stream.door, held).await;
                    }
                }
                (Some(_), _) => stream.unread = true,
            }
            stream.done = Some(outcome(stream.delivered, cut, None, 0));
        }
        if !stream.builder.is_empty() {
            return Ok(StreamItem::Batch(stream.builder.finish()));
        }
        let delivered = stream.delivered;
        Ok(StreamItem::Done(
            stream
                .done
                .clone()
                .unwrap_or_else(|| outcome(delivered, None, None, 0)),
        ))
    }

    fn extend(stream: &mut MysqlStream, more: Option<u64>) -> Result<(), ExtendError> {
        if stream.peeked.is_none() {
            return Err(ExtendError::NotParked);
        }
        stream.limits.max_rows =
            more.and_then(|m| stream.limits.max_rows.map(|r| r.saturating_add(m)));
        stream.done = None;
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::mysql(Arc::clone(&self.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        settle(&self.shared, &self.door, &self.cancel).await?;
        lock(&self.shared).unreported.take().map_or(Ok(()), Err)
    }

    async fn close(self) -> Result<(), ExecuteError> {
        let settled = settle(&self.shared, &self.door, &self.cancel).await;
        let (conn, earlier) = {
            let mut slot = lock(&self.shared);
            slot.txn.close();
            let lost = match &settled {
                Err(ExecuteError::SessionClosed) => true,
                Err(ExecuteError::Cancelled | ExecuteError::Timeout) => {
                    slot.end_unseen.load(Ordering::SeqCst)
                }
                Ok(()) | Err(_) => false,
            };
            // An error kept from before goes first; the flag tells of the loss behind it, as a
            // COMMIT's own does.
            let earlier = if lost || settled.is_ok() || slot.unread_commit.is_some() {
                slot.unreported.take()
            } else {
                None
            };
            let later = lost && slot.unanswered && earlier.is_some();
            slot.later_lost.store(later, Ordering::SeqCst);
            (slot.held.take(), earlier)
        };
        // `settle` leaves the connection at rest whenever it leaves one at all.
        if let Some(conn) = conn.and_then(|h| match h {
            Held::Idle(g) => g.release(),
            Held::Reading(_) | Held::Draining(_) | Held::Housekeeping(..) => None,
        }) {
            let _ = conn.disconnect().await;
        }
        earlier.map_or(settled, Err)
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        catalog::schemas(self).await
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        catalog::relations(self, schema).await
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        catalog::columns(self, rel).await
    }
}

impl MysqlStream {
    /// Reads the next row off the connection: `Ok(row)` when one arrived, `Err(batch)` when a
    /// held batch closed on a read that was not ready, and `None` when the stream moved on
    /// without a row (into its drain, or to its outcome).
    async fn next_row(&mut self) -> Result<Option<Result<Row, ResultBatch>>, ExecuteError> {
        if let Some(Held::Idle(conn)) = self.held.take_if(|h| matches!(h, Held::Idle(_))) {
            self.held = Some(Held::Reading(read_row(conn)));
        }
        // Hand over what has arrived: once the batch holds a row, a read or drain that is
        // not ready closes the batch and stays in flight for the next call.
        let wait = self.builder.is_empty();
        let (cancel, g) = (&self.cancel, self.g);
        let step = match self.held.as_mut() {
            Some(Held::Reading(read)) => ready(read, wait, cancel, g)
                .await
                .map(|s| s.map(Step::Read)),
            Some(Held::Draining(drain)) => {
                let by = *self
                    .drain_by
                    .get_or_insert_with(|| tokio::time::Instant::now() + DRAIN_CAP);
                match tokio::time::timeout_at(by, ready(&mut *drain, wait, cancel, g)).await {
                    Ok(polled) => polled.map(|out| out.map(Step::Drained)),
                    // Past the cap the statement is killed, and its own end says what became
                    // of it.
                    Err(_) => match stop_at_cap(&self.shared, cancel, drain).await {
                        Some((conn, CapEnd::Finished(extra))) => {
                            Ok(Some(Step::Drained((conn, Ok(extra)))))
                        }
                        Some((conn, CapEnd::Failed(e))) => Ok(Some(Step::Drained((conn, Err(e))))),
                        Some((_, CapEnd::Stopped)) => {
                            self.held = None;
                            return Err(closing(&self.shared, ExecuteError::StoppedAtDrainCap));
                        }
                        Some((_, CapEnd::Unknown)) | None => {
                            self.held = None;
                            return Err(closing(&self.shared, ExecuteError::SessionClosed));
                        }
                    },
                }
            }
            // An ending or probe a caller dropped mid-await finishes under its own cap, then
            // the stream ends as it had reached.
            Some(Held::Housekeeping(chore, running)) => {
                let chore = *chore;
                let (conn, ended) = running.await;
                self.held = None;
                return self.resume_chore(chore, conn, ended).await;
            }
            // An idle connection became a read above, so only a dropped one lands here.
            Some(Held::Idle(_)) | None => {
                return Err(closing(&self.shared, ExecuteError::SessionClosed));
            }
        };
        // Dropping the read severs its connection, which ends the statement and the session.
        let Ok(step) = step else {
            self.held = None;
            self.finished = true;
            return Err(abandoned_error(&self.shared, &self.cancel, self.g));
        };
        let Some(step) = step else {
            return Ok(Some(Err(self.builder.finish())));
        };
        self.held = None;
        match step {
            Step::Read((conn, Ok(Some(row)))) => {
                self.held = Some(Held::Idle(conn));
                Ok(Some(Ok(row)))
            }
            Step::Read((conn, Ok(None))) => {
                self.finished = true;
                self.held = Some(Held::Draining(drain(conn)));
                Ok(None)
            }
            // A server error ends the response, so nothing is left to drain.
            Step::Read((conn, Err(e))) | Step::Drained((conn, Err(e))) if !e.is_fatal() => {
                lock(&self.shared).unanswered = false;
                self.held = Some(Held::Idle(conn));
                self.finished = true;
                self.cancel.end();
                let stop = self.cancel.stopped(self.g);
                self.ending = Some(Err(statement_error(&lock(&self.shared), &e, stop)));
                self.end_at_rest().await
            }
            Step::Drained((conn, Ok(extra))) => {
                lock(&self.shared).unanswered = false;
                self.held = Some(Held::Idle(conn));
                self.ending = Some(self.cancel.finish(self.g).map(|()| extra));
                self.end_at_rest().await
            }
            // A fatal error leaves the connection unusable.
            Step::Read((_, Err(_))) | Step::Drained((_, Err(_))) => {
                Err(closing(&self.shared, ExecuteError::SessionClosed))
            }
        }
    }

    /// Ends the read-only transaction and publishes the state at rest, then ends the stream as
    /// `ending` says. An ending that fails closes the transaction state; the statement's own
    /// error outranks the ending's, except an escape.
    async fn end_at_rest(&mut self) -> Result<Option<Result<Row, ResultBatch>>, ExecuteError> {
        if let Err(e) = self.end_read_only().await {
            return Err(self.rollback_failed(e));
        }
        self.publish_at_rest().await;
        self.reached()
    }

    /// Finishes `chore`, whose answer is `ended`, the way `end_at_rest` would have.
    async fn resume_chore(
        &mut self,
        chore: Chore,
        conn: Guarded,
        ended: Option<mysql_async::Result<u32>>,
    ) -> Result<Option<Result<Row, ResultBatch>>, ExecuteError> {
        match chore {
            Chore::Rollback | Chore::Unlock { .. } => {
                match transaction_ended(&self.shared, &self.door, chore, conn, ended).await {
                    Ok(conn) => {
                        self.held = Some(Held::Idle(conn));
                        self.publish_at_rest().await;
                    }
                    Err(e) => return Err(self.rollback_failed(e)),
                }
            }
            Chore::Probe | Chore::Restore => {
                self.held = probe_ended(&self.shared, &self.door, conn, ended)
                    .await
                    .map(Held::Idle);
            }
        }
        self.reached()
    }

    /// The error a failed ending of the read-only transaction leaves the stream with, as
    /// `stop_or` ranks it against the statement's own.
    fn rollback_failed(&mut self, e: ExecuteError) -> ExecuteError {
        lock(&self.shared).txn.close();
        stop_or(self.ending.take().unwrap_or(Ok(0)).map(drop), e)
    }

    /// Ends the stream as `ending` says; with no ending kept, the session is closed rather
    /// than guessed at.
    fn reached(&mut self) -> Result<Option<Result<Row, ResultBatch>>, ExecuteError> {
        match self.ending.take() {
            Some(Ok(extra)) => {
                self.done = Some(outcome(self.delivered, None, None, extra));
                Ok(None)
            }
            Some(Err(e)) => Err(e),
            None => Err(closing(&self.shared, ExecuteError::SessionClosed)),
        }
    }

    /// Publishes the state of the stream's connection, which has nothing left unread. A probe
    /// is stored as housekeeping while it runs, so a caller dropped mid-await leaves it behind.
    async fn publish_at_rest(&mut self) {
        let Some(Held::Idle(conn)) = self.held.as_mut() else {
            return;
        };
        if !publish_flags(&self.shared, conn) {
            return;
        }
        if let Some(Held::Idle(conn)) = self.held.take() {
            let kills = self.cancel.kills_sent();
            self.held = Some(Held::Housekeeping(Chore::Probe, probe(kills, conn)));
        }
        let Some(Held::Housekeeping(_, probing)) = self.held.as_mut() else {
            return;
        };
        let (conn, probed) = probing.await;
        self.held = None;
        self.held = probe_ended(&self.shared, &self.door, conn, probed)
            .await
            .map(Held::Idle);
    }

    /// Ends the read-only transaction now the result is complete. The ending is stored as
    /// housekeeping while it runs, so a caller dropped mid-await leaves it behind.
    async fn end_read_only(&mut self) -> Result<(), ExecuteError> {
        let Some(owed) = lock(&self.shared).owed.take() else {
            return Ok(());
        };
        if let Some(Held::Idle(conn)) = self.held.take_if(|h| matches!(h, Held::Idle(_))) {
            let kills = self.cancel.kills_sent();
            let (chore, ending) = owed.end(kills, conn);
            self.held = Some(Held::Housekeeping(chore, ending));
        }
        let Some(Held::Housekeeping(chore, ending)) = self.held.as_mut() else {
            return Err(ExecuteError::SessionClosed);
        };
        let chore = *chore;
        let (conn, ended) = ending.await;
        self.held = None;
        let conn = transaction_ended(&self.shared, &self.door, chore, conn, ended).await?;
        self.held = Some(Held::Idle(conn));
        Ok(())
    }

    /// Appends `row` to `builder`; returns a batch that `push_typed_row` closed. A cell is bytes
    /// when its column is binary or it is not UTF-8, else text; a cell that is not `Value::NULL`
    /// or `Value::Bytes` is `ExecuteError::Unreadable`, never NULL.
    fn push(&mut self, row: &Row) -> Result<Option<ResultBatch>, ExecuteError> {
        let mut cells = Vec::with_capacity(self.columns.len());
        for i in 0..row.len() {
            let binary = self.kinds.get(i).is_some_and(|k| k.0);
            cells.push(match row.as_ref(i) {
                Some(Value::NULL) => CellRef::Null,
                Some(Value::Bytes(b)) if binary => CellRef::Bytes(b),
                Some(Value::Bytes(b)) => match std::str::from_utf8(b) {
                    Ok(s) => CellRef::Text(s),
                    Err(_) => CellRef::Bytes(b),
                },
                _ => {
                    let reason = format!(
                        "column {} arrived in a form the text protocol never sends",
                        i + 1
                    );
                    return Err(ExecuteError::unreadable(reason, false));
                }
            });
        }
        self.delivered += 1;
        let kinds = &self.kinds;
        let number = |i: usize| kinds.get(i).is_some_and(|k| k.1) && cells[i] != CellRef::Null;
        Ok(self.builder.push_typed_row(&cells, number))
    }
}

/// The slot's contents lent to `settle`. Dropped mid-await, it puts them back, so a
/// cancelled settle leaves its read or drain for the next request.
/// It also carries the settle's drain budget and start, so a cut settle leaves the rest of the
/// budget to the next one; a finished settle clears `budget`, refilling the cap.
struct Lent<'a> {
    shared: &'a Shared,
    held: Option<Held>,
    unread: bool,
    budget: Option<(Duration, Instant)>,
}

impl Lent<'_> {
    /// Makes room for a chore that first waits out `kills`: the budget left, which a settle that
    /// resumes the chore gets, covers their whole reach and the chore. Returns the deadline that
    /// gives this settle as much, or `None` when there is nothing to wait for.
    fn outlast(&mut self, kills: &[KillDone]) -> Option<tokio::time::Instant> {
        if kills.is_empty() {
            return None;
        }
        let room = KILL_TIMEOUT + KILL_QUIET;
        let left = self
            .budget
            .map_or(DRAIN_CAP, |(b, start)| b.saturating_sub(start.elapsed()));
        self.budget = Some((left.max(room), Instant::now()));
        Some(tokio::time::Instant::now() + room)
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        let mut slot = lock(self.shared);
        if let Some(held) = self.held.take() {
            slot.held = Some(held);
        }
        slot.unread |= self.unread;
        slot.settle_budget = self
            .budget
            .map(|(budget, start)| budget.saturating_sub(start.elapsed()));
    }
}

/// Finishes a row read a dropped stream left in flight, then reads any unread rest of the
/// pending result, all under DRAIN_CAP. A server error is kept for the caller; a fatal one
/// closes the session, and so does a lock that did not end clean, as `ReadOnlyEscaped` when the
/// statement left it. Past the cap the statement is killed and its own end decides: the
/// session is kept when it finished or failed, and closed otherwise. Every request calls
/// this first, since mysql_async would otherwise drain a pending result with no cap.
async fn settle(
    shared: &Shared,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
) -> Result<(), ExecuteError> {
    // A KILL already sent lands before the drain starts, so the drain is not left to outrun it.
    cancel.spend().await;
    let mut lent = {
        let mut slot = lock(shared);
        let budget = slot.settle_budget.take().unwrap_or(DRAIN_CAP);
        Lent {
            shared,
            held: slot.held.take(),
            unread: std::mem::take(&mut slot.unread),
            budget: Some((budget, Instant::now())),
        }
    };
    let settled = settle_lent(&mut lent, door, cancel).await;
    lent.budget = None;
    {
        let mut slot = lock(shared);
        slot.stop_reported = false;
        slot.cap_left = None;
    }
    cancel.settled();
    settled.map_err(|e| closing(shared, e))
}

/// The body of `settle`, which owns `lent`'s bookkeeping on every return path.
async fn settle_lent(
    lent: &mut Lent<'_>,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
) -> Result<(), ExecuteError> {
    let shared = lent.shared;
    let budget = lent.budget.map_or(DRAIN_CAP, |(b, _)| b);
    let mut deadline = tokio::time::Instant::now() + budget;
    loop {
        let (conn, ended) = match lent.held.as_mut() {
            None => return Err(ExecuteError::SessionClosed),
            Some(Held::Idle(_)) if !lent.unread => {
                // The read-only transaction ends, then a pinned EXPLAIN's version is restored,
                // once nothing is unread, each as housekeeping the cap bounds, so a settle cut
                // short leaves it in flight for the next one.
                let (owed, version) = {
                    let mut slot = lock(shared);
                    match slot.owed.take() {
                        Some(owed) => (Some(owed), None),
                        None => (None, slot.owed_json_version.take()),
                    }
                };
                if owed.is_none() && version.is_none() {
                    return probe_lent(lent, door, cancel).await;
                }
                // Nothing runs now, so a deadline passing cannot KILL the ending or the SET.
                cancel.end();
                if let Some(Held::Idle(conn)) = lent.held.take() {
                    let kills = cancel.kills_sent();
                    if let Some(by) = lent.outlast(&kills) {
                        deadline = deadline.max(by);
                    }
                    lent.held = Some(match (owed, version) {
                        (Some(owed), _) => {
                            let (chore, ending) = owed.end(kills, conn);
                            Held::Housekeeping(chore, ending)
                        }
                        (None, Some(v)) => {
                            Held::Housekeeping(Chore::Restore, restore_json_version(kills, conn, v))
                        }
                        (None, None) => Held::Idle(conn),
                    });
                }
                continue;
            }
            Some(Held::Idle(_)) => {
                if let Some(Held::Idle(conn)) = lent.held.take() {
                    lent.held = Some(Held::Draining(drain(conn)));
                }
                lent.unread = false;
                continue;
            }
            // A row read a dropped stream left in flight finishes inside the drain of the rest,
            // so the cap meets one drain it can stop.
            Some(Held::Reading(_)) => {
                if let Some(Held::Reading(read)) = lent.held.take() {
                    lent.held = Some(Held::Draining(read_then_drain(read)));
                }
                continue;
            }
            Some(Held::Draining(drain)) => match capped(cancel, deadline, drain).await {
                Ok(Ok(out)) => out,
                // Past the cap the statement is killed, and its own end says what became of it.
                Ok(Err(_)) => match stop_at_cap(shared, cancel, drain).await {
                    // The kept connection's own statements get the kill's wait, since the cap
                    // that bounded the drain is spent.
                    Some((conn, CapEnd::Finished(extra))) => {
                        deadline = tokio::time::Instant::now() + KILL_QUIET;
                        (conn, Ok(extra))
                    }
                    Some((conn, CapEnd::Failed(e))) => {
                        deadline = tokio::time::Instant::now() + KILL_QUIET;
                        (conn, Err(e))
                    }
                    Some((_, CapEnd::Stopped)) => {
                        lent.held = None;
                        return Err(ExecuteError::StoppedAtDrainCap);
                    }
                    Some((_, CapEnd::Unknown)) | None => {
                        lent.held = None;
                        return Err(ExecuteError::SessionClosed);
                    }
                },
                Err(Abandoned) => return Err(settle_abandoned(lent, cancel)),
            },
            // A cap that cuts Dbento's own statement stopped nothing of the user's, so it
            // kills and severs, and the session is simply closed.
            Some(Held::Housekeeping(chore, running)) => {
                match capped(cancel, deadline, running).await {
                    Ok(Ok((conn, Some(ended)))) => match *chore {
                        // Judged before the errors below, which would keep the connection.
                        Chore::Unlock { taken } => {
                            lent.held = None;
                            lent.held = Some(Held::Idle(unlocked(conn, ended, taken)?));
                            continue;
                        }
                        Chore::Rollback | Chore::Probe | Chore::Restore => (conn, ended),
                    },
                    Ok(Ok((conn, None))) => {
                        lent.held = None;
                        kill_then_sever(door, Held::Idle(conn)).await;
                        return Err(ExecuteError::SessionClosed);
                    }
                    Ok(Err(_)) => {
                        if let Some(held) = lent.held.take() {
                            kill_then_sever(door, held).await;
                        }
                        return Err(ExecuteError::SessionClosed);
                    }
                    Err(Abandoned) => return Err(settle_abandoned(lent, cancel)),
                }
            }
        };
        lent.held = None;
        match ended {
            Err(e) if e.is_fatal() => return Err(ExecuteError::SessionClosed),
            Err(e) => {
                let mut slot = lock(shared);
                slot.unanswered = false;
                if let Some(sent) = slot.unread_commit.take() {
                    slot.keep_refusal(&e);
                    sent.store(false, Ordering::SeqCst);
                } else if let Some(err) = drain_report(&slot, &e, cancel.running_stop()) {
                    slot.unreported.get_or_insert(err);
                }
                drop(slot);
                // A server error ends the response; the drain after it reads nothing.
                lent.held = Some(Held::Draining(drain(conn)));
            }
            // At rest again; the loop's first arm ends a read-only transaction still owed.
            Ok(_) => {
                let mut slot = lock(shared);
                slot.unanswered = false;
                if let Some(sent) = slot.unread_commit.take() {
                    sent.store(false, Ordering::SeqCst);
                }
                drop(slot);
                lent.held = Some(Held::Idle(conn));
            }
        }
    }
}

/// The stop's KILL cannot reach the server, so nothing ends the statement: dropping the
/// connection severs it, and the session is closed at once with the stop not yet reported.
fn settle_abandoned(lent: &mut Lent<'_>, cancel: &MysqlCancel) -> ExecuteError {
    lent.held = None;
    let reported = {
        let mut slot = lock(lent.shared);
        slot.txn.close();
        slot.end_unseen.store(true, Ordering::SeqCst);
        std::mem::take(&mut slot.stop_reported)
    };
    match cancel.running_stop() {
        Some(stop) if !reported => stop.error(),
        _ => ExecuteError::SessionClosed,
    }
}

/// Publishes the state of `lent`'s connection at rest, probing it when a transaction may be
/// open. The probe is stored as housekeeping while it runs, so a settle dropped mid-await
/// leaves it for the next one, which finishes it and publishes from its answer.
async fn probe_lent(
    lent: &mut Lent<'_>,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
) -> Result<(), ExecuteError> {
    let shared = lent.shared;
    let Some(Held::Idle(conn)) = lent.held.as_mut() else {
        return Ok(());
    };
    if !publish_flags(shared, conn) {
        return Ok(());
    }
    // Nothing runs now, so a deadline passing cannot KILL the probe.
    cancel.end();
    if let Some(Held::Idle(conn)) = lent.held.take() {
        // Nothing here caps the probe but its own cap; the budget is for a settle that resumes it.
        let kills = cancel.kills_sent();
        lent.outlast(&kills);
        lent.held = Some(Held::Housekeeping(Chore::Probe, probe(kills, conn)));
    }
    let Some(Held::Housekeeping(_, probing)) = lent.held.as_mut() else {
        return Ok(());
    };
    let (conn, probed) = probing.await;
    lent.held = None;
    lent.held = probe_ended(shared, door, conn, probed)
        .await
        .map(Held::Idle);
    Ok(())
}

/// The error a settle's drain keeps for the caller; `None` when it is the interruption of a
/// stop the stream already reported.
fn drain_report(slot: &Slot, e: &mysql_async::Error, stop: Option<Stop>) -> Option<ExecuteError> {
    (!(slot.stop_reported && interrupted(e))).then(|| statement_error(slot, e, stop))
}

/// Statement `g`'s KILL could not reach the server.
struct Abandoned;

/// Runs `fut` until `deadline`, or `Err` once the running statement's KILL is abandoned.
async fn capped<F: Future + Unpin>(
    cancel: &MysqlCancel,
    deadline: tokio::time::Instant,
    fut: &mut F,
) -> Result<Result<F::Output, tokio::time::error::Elapsed>, Abandoned> {
    // The cap goes around the signal, so a stop that never arrived is told even past the cap.
    let gone = std::pin::pin!(cancel.running_abandoned());
    let work = unless_gone(std::pin::Pin::new(fut), gone);
    match tokio::time::timeout_at(deadline, work).await {
        Ok(out) => out.map(Ok).ok_or(Abandoned),
        Err(elapsed) => Ok(Err(elapsed)),
    }
}

/// Polls `fut` once, or when `wait` to its end unless `g`'s KILL is abandoned first;
/// `Ok(None)` when it was not ready.
async fn ready<F: Future + Unpin>(
    fut: &mut F,
    wait: bool,
    cancel: &MysqlCancel,
    g: u64,
) -> Result<Option<F::Output>, Abandoned> {
    if !wait {
        return Ok(fut.now_or_never());
    }
    unless_abandoned(cancel, g, fut)
        .await
        .map(Some)
        .ok_or(Abandoned)
}

/// Runs `work` to its end, or `None` once statement `g`'s KILL could not reach the server.
async fn unless_abandoned<F: Future>(cancel: &MysqlCancel, g: u64, work: F) -> Option<F::Output> {
    let work = std::pin::pin!(work);
    let gone = std::pin::pin!(cancel.abandoned(g));
    unless_gone(work, gone).await
}

/// Runs `work` to its end, or `None` once `gone` resolves and `work` has no answer ready.
/// Callers put any timeout around it, since one inside `work` would count as its answer.
/// Borrows both, so the futures every engine awaits do not hold them twice.
fn unless_gone<F: Future>(
    mut work: std::pin::Pin<&mut F>,
    mut gone: std::pin::Pin<&mut impl Future<Output = ()>>,
) -> impl Future<Output = Option<F::Output>> {
    // The signal is polled first: work reading a hot result spends the task's whole cooperative
    // budget, and a signal polled after it would never be seen.
    std::future::poll_fn(move |cx| {
        let gone = gone.as_mut().poll(cx).is_ready();
        match work.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => std::task::Poll::Ready(Some(out)),
            std::task::Poll::Pending if gone => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
}

/// The error of statement `g`, whose KILL could not reach the server; the caller dropped its
/// connection, which severs it, so the statement stops and the session is closed.
fn abandoned_error(shared: &Shared, cancel: &MysqlCancel, g: u64) -> ExecuteError {
    lock(shared).txn.close();
    cancel.end();
    cancel.stopped(g).unwrap_or(Stop::Cancelled).error()
}

/// Drains the result sets after the current one, counting those with columns. It has no cap
/// of its own; callers bound it by polling it in place.
fn drain(mut held: Guarded) -> Drain {
    let read = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&read);
    let fut = Box::pin(async move {
        let extra = match held.conn() {
            Ok(conn) => drain_rest(conn, &seen).await,
            Err(e) => Err(e),
        };
        (held, extra)
    });
    Drain { fut, read }
}

/// Finishes a row read a dropped stream left in flight, then drains the rest of the result,
/// as one drain with one count.
fn read_then_drain(row: ReadFut) -> Drain {
    let read = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&read);
    let fut = Box::pin(async move {
        let (mut held, row) = row.await;
        seen.fetch_add(1, Ordering::Relaxed);
        let extra = match (row, held.conn()) {
            (Err(e), _) | (Ok(_), Err(e)) => Err(e),
            (Ok(_), Ok(conn)) => drain_rest(conn, &seen).await,
        };
        (held, extra)
    });
    Drain { fut, read }
}

/// Past the cap: kills the statement `drain` reads, without recording a stop, then reads on
/// for its end while rows still arrive, as `CapWait` bounds it. Returns the connection and how
/// the statement ended, or `None` when its end was not seen and `drain` still holds the
/// connection. A kept connection comes back only once the kill finished, so it never lands on
/// the next statement.
/// Boxed, so a wait that runs only past the cap does not grow the futures every engine awaits;
/// it borrows `drain` where it is kept, so dropping it loses nothing.
fn stop_at_cap<'a>(
    shared: &'a Shared,
    cancel: &'a MysqlCancel,
    drain: &'a mut Drain,
) -> BoxFuture<'a, Option<(Guarded, CapEnd)>> {
    Box::pin(read_killed(shared, cancel, drain))
}

/// The body of `stop_at_cap`.
async fn read_killed(
    shared: &Shared,
    cancel: &MysqlCancel,
    drain: &mut Drain,
) -> Option<(Guarded, CapEnd)> {
    // With nothing marked running there is no generation to aim the kill at, so none is sent
    // and only the wait decides.
    let running = lock(&cancel.target).running;
    let killed = running.map(|g| cancel.send_kill(g));
    let read = Arc::clone(&drain.read);
    let waited = CapWait::resume(shared).run(killed, &read);
    let gone = async {
        match running {
            Some(g) => cancel.abandoned(g).await,
            None => std::future::pending().await,
        }
    };
    let (waited, gone) = (std::pin::pin!(waited), std::pin::pin!(gone));
    let given_up = futures_util::future::select(waited, gone);
    // The give-up side is polled first: a drain reading a hot result spends the task's whole
    // cooperative budget, and a wait polled after it would never run out.
    let out = match futures_util::future::select(given_up, &mut *drain).await {
        Either::Left(_) => return None,
        Either::Right((out, _)) => out,
    };
    // The answer goes back into the drain's place while the kill is waited out, so a caller
    // dropped meanwhile leaves it, connection and all, for the next request to read.
    drain.fut = Box::pin(std::future::ready(out));
    cancel.spend().await;
    let (conn, ended) = (&mut *drain).await;
    Some((conn, cap_end(Some(ended))))
}

/// Ends the read-only transaction once `kills` finished, as `capped_drop` does.
fn rollback(kills: Vec<KillDone>, held: Guarded) -> ChoreFut {
    capped_drop(kills, held, "ROLLBACK")
}

impl Owed {
    /// The statements that end what is owed, sent once `kills` finished, and which chore they are.
    fn end(self, kills: Vec<KillDone>, held: Guarded) -> (Chore, ChoreFut) {
        match self {
            Owed::Rollback => (Chore::Rollback, rollback(kills, held)),
            Owed::Lock { id, taken } => (Chore::Unlock { taken }, unlock(kills, held, id, taken)),
        }
    }
}

/// Ends the lock `id` once `kills` finished, under one DRAIN_CAP, shaped as `capped_drop` is.
/// `unlocked` judges the answer.
fn unlock(kills: Vec<KillDone>, mut held: Guarded, id: LockId, taken: bool) -> ChoreFut {
    Box::pin(async move {
        finished(kills).await;
        let ended = match held.conn() {
            Ok(conn) => tokio::time::timeout(DRAIN_CAP, end_lock(conn, &id, taken))
                .await
                .ok(),
            Err(e) => Some(Err(e)),
        };
        (held, ended)
    })
}

/// Sends the lock's ending and returns the answer to its `XA ROLLBACK`. A lock never held is
/// cleaned up with a `ROLLBACK`: OK when that succeeds, else a fatal error.
async fn end_lock(conn: &mut Conn, id: &LockId, taken: bool) -> mysql_async::Result<u32> {
    // A server error here decides nothing: a deadlock's victim gets one and still ends clean.
    match conn.query_drop(id.end()).await {
        Err(e) if e.is_fatal() => return Err(e),
        Ok(()) | Err(_) => {}
    }
    let Err(e) = conn.query_drop(id.rollback()).await else {
        return Ok(0);
    };
    if lock_end(Err(server_code(&e)), taken) != LockEnd::NotHeld {
        return Err(e);
    }
    // Any failure is made fatal, so its number is not judged as an answer to `XA ROLLBACK`.
    match conn.query_drop("ROLLBACK").await {
        Ok(()) => Ok(0),
        Err(_) => Err(mysql_async::DriverError::ConnectionClosed.into()),
    }
}

/// The number of a server's error; `None` for a lost connection.
fn server_code(e: &mysql_async::Error) -> Option<u16> {
    match e {
        mysql_async::Error::Server(s) => Some(s.code),
        mysql_async::Error::Driver(_)
        | mysql_async::Error::Io(_)
        | mysql_async::Error::Other(_)
        | mysql_async::Error::Url(_) => None,
    }
}

/// The connection of a lock that ended clean, by the answer `unlock` gave. Any other end drops
/// the guard, which severs it: `ReadOnlyEscaped` when the statement left its lock, else
/// `SessionClosed`. The server's text is not passed on, since it can quote the id.
fn unlocked(
    conn: Guarded,
    ended: mysql_async::Result<u32>,
    taken: bool,
) -> Result<Guarded, ExecuteError> {
    let answer = ended.map(drop).map_err(|e| server_code(&e));
    match lock_end(answer, taken) {
        LockEnd::Clean => Ok(conn),
        LockEnd::Escaped => Err(ExecuteError::ReadOnlyEscaped),
        // `unlock` has already cleaned up a lock that was not held, so none is left to.
        LockEnd::NotHeld | LockEnd::Lost => Err(ExecuteError::SessionClosed),
    }
}

/// Asks the server for the transaction state with a statement that changes nothing; its OK
/// packet carries the status flags. Sent once `kills` finished, as `capped_drop` does.
fn probe(kills: Vec<KillDone>, held: Guarded) -> ChoreFut {
    capped_drop(kills, held, "DO 0")
}

/// Runs `sql`, which returns no rows, once `kills` finished and then under DRAIN_CAP, shaped as a
/// drain that read no result sets.
fn capped_drop(kills: Vec<KillDone>, mut held: Guarded, sql: &'static str) -> ChoreFut {
    Box::pin(async move {
        finished(kills).await;
        let ended = match held.conn() {
            Ok(conn) => tokio::time::timeout(DRAIN_CAP, conn.query_drop(sql))
                .await
                .ok()
                .map(|r| r.map(|()| 0)),
            Err(e) => Some(Err(e)),
        };
        (held, ended)
    })
}

/// Sets the session's `explain_json_format_version` back to `value` once `kills` finished, as
/// `capped_drop` does; a server error's message names the variable and value.
fn restore_json_version(kills: Vec<KillDone>, mut held: Guarded, value: u32) -> ChoreFut {
    Box::pin(async move {
        finished(kills).await;
        let sql = format!("SET SESSION explain_json_format_version = {value}");
        let ended = match held.conn() {
            Ok(conn) => tokio::time::timeout(DRAIN_CAP, conn.query_drop(sql))
                .await
                .ok()
                .map(|r| {
                    r.map(|()| 0).map_err(|e| match e {
                        mysql_async::Error::Server(mut s) => {
                            s.message = format!(
                                "cannot restore explain_json_format_version to {value}: {}",
                                s.message
                            );
                            mysql_async::Error::Server(s)
                        }
                        other @ (mysql_async::Error::Driver(_)
                        | mysql_async::Error::Io(_)
                        | mysql_async::Error::Other(_)
                        | mysql_async::Error::Url(_)) => other,
                    })
                }),
            Err(e) => Some(Err(e)),
        };
        (held, ended)
    })
}

/// The first cell of an EXPLAIN's single row; no row, or a NULL, is `Unsupported`.
fn first_cell(answer: Answer) -> Result<String, ExecuteError> {
    let cell = match answer.rows.first() {
        Some(row) => catalog::cell(row, 0).map_err(|e| ExecuteError::Unsupported {
            reason: e.to_string(),
        })?,
        None => None,
    };
    cell.ok_or_else(|| ExecuteError::Unsupported {
        reason: "the EXPLAIN printed no plan".to_owned(),
    })
}

/// Prepares `sql` and closes it at once, on the slot's connection at rest, as a statement of
/// its own generation: a pending DDL can hold the prepare, so cancel and the timeout stop it.
/// A server error is the statement's unless `prepare_refused` lets it run; a fatal one closes
/// the session. Returns the prepared statement's column count, `None` when it was let through
/// unprepared; a script that `refuses_unprepared` lets only a parsed write through.
async fn prepare_check(script: &MysqlScript, sql: &str) -> Result<Option<usize>, ExecuteError> {
    let cancel = &script.cancel;
    let Some(g) = cancel.begin().await else {
        return Err(ExecuteError::Cancelled);
    };
    if let Some(after) = script.timeout {
        cancel.arm(g, after);
    }
    let mut held = take_idle(&script.shared).inspect_err(|_| cancel.end())?;
    let checked = async {
        let conn = held.conn()?;
        let stmt = conn.prep(sql).await?;
        let columns = usize::from(stmt.num_columns());
        conn.close(stmt).await.map(|()| columns)
    };
    let Some(checked) = unless_abandoned(cancel, g, checked).await else {
        drop(held);
        return Err(abandoned_error(&script.shared, cancel, g));
    };
    let (columns, err) = match checked {
        Ok(columns) => (Some(columns), None),
        Err(e) if e.is_fatal() => {
            cancel.end();
            return Err(ExecuteError::SessionClosed);
        }
        Err(mysql_async::Error::Server(s)) if !prepare_refused(s.code, sql) => {
            let refused = script.refuses_unprepared && s.code == 1295;
            (None, refused.then(unprepared))
        }
        Err(e) => (None, Some(execute_error(&e, cancel.stopped(g)))),
    };
    lock(&script.shared).held = Some(Held::Idle(held));
    // A stop that raced a prepare which then finished is still its error.
    let finished = cancel.finish(g);
    err.map_or(finished, Err).map(|()| columns)
}

/// The refusal of a statement whose effect only running it would show.
fn unprepared() -> ExecuteError {
    ExecuteError::Unsupported {
        reason: "the server cannot tell what this statement returns before it runs, so it is not \
                 exported or counted"
            .to_owned(),
    }
}

/// Whether a prepare error refuses `sql`: every one does, except 1792 (a parsed write, which
/// the read-only transaction refuses at execute, so its classification is still seen) and
/// 1295 (the statement cannot be prepared) on text the splitter sees as exactly one statement.
fn prepare_refused(code: u16, sql: &str) -> bool {
    code != 1792 && (code != 1295 || crate::ranges::statement_ranges(Engine::Mysql, sql).len() != 1)
}

/// How many of `PRINT_SETTINGS`, from the first, an apply session takes on.
pub(crate) const MY_PINNED: usize = 2;
const PRINT_SETTINGS: [&str; 3] = ["time_zone", "sql_mode", "character_set_results"];
const PRINT_SQL: &str =
    "SELECT @@SESSION.time_zone, @@SESSION.sql_mode, @@SESSION.character_set_results";

/// The settings in the row `PRINT_SQL` answers; a NULL, which only the last may be, reads as empty.
fn print_settings_of(row: &Row) -> Result<PrintSettings, IntrospectError> {
    let value = |(ix, name): (usize, &&str)| {
        Ok((
            (*name).to_owned(),
            catalog::cell(row, ix)?.unwrap_or_default(),
        ))
    };
    let values = PRINT_SETTINGS.iter().enumerate().map(value);
    let values = values.collect::<Result<_, IntrospectError>>()?;
    Ok(PrintSettings { values })
}

/// The print settings of `conn`, at rest; None when the answer does not read.
async fn look(conn: &mut Conn) -> mysql_async::Result<Option<PrintSettings>> {
    let row = conn.query_first::<Row, _>(PRINT_SQL).await?;
    Ok(row.and_then(|row| print_settings_of(&row).ok()))
}

/// Takes the slot's connection at rest; `settle` has already finished any read or drain.
fn take_idle(shared: &Shared) -> Result<Guarded, ExecuteError> {
    match lock(shared).held.take() {
        Some(Held::Idle(conn)) => Ok(conn),
        // Unreachable after `settle`; dropping the future closes the session rather than guess.
        Some(Held::Reading(_) | Held::Draining(_) | Held::Housekeeping(..)) | None => {
            Err(ExecuteError::SessionClosed)
        }
    }
}

/// Reads the next row of the pending result. The future owns the connection, so a caller
/// may poll it once, keep it, and finish it later without losing a packet.
fn read_row(mut held: Guarded) -> ReadFut {
    Box::pin(async move {
        let row = match held.conn() {
            Ok(conn) => QueryResult::<'_, '_, TextProtocol>::new(conn).next().await,
            Err(e) => Err(e),
        };
        (held, row)
    })
}

/// Counts the result sets after the first that have columns, reading each to its end. `read`
/// moves on with every row and set that arrives.
async fn drain_rest(conn: &mut Conn, read: &AtomicU64) -> mysql_async::Result<u32> {
    let mut extra = 0;
    loop {
        let mut set = QueryResult::<'_, '_, TextProtocol>::new(&mut *conn);
        if set.is_empty() {
            // A later set's error waits as the pending result, which `is_empty` does not see;
            // one more read returns it, and reads nothing otherwise.
            set.next().await?;
            return Ok(extra);
        }
        if !set.columns_ref().is_empty() {
            extra += 1;
        }
        read.fetch_add(1, Ordering::Relaxed);
        while set.next().await?.is_some() {
            read.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Statement `g` failed: a fatal error severs `conn`, closing the session; any other ends a
/// read-only transaction and returns it.
async fn failed(
    shared: &Shared,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
    g: u64,
    conn: Guarded,
    e: &mysql_async::Error,
) -> ExecuteError {
    cancel.end();
    let stop = cancel.stopped(g);
    let err = statement_error(&lock(shared), e, stop);
    if e.is_fatal() {
        lock(shared).txn.close();
        return err;
    }
    lock(shared).unanswered = false;
    match end_read_only(shared, door, cancel, conn).await {
        Ok(conn) => {
            if let Some(conn) = publish_at_rest(shared, door, cancel, conn).await {
                lock(shared).held = Some(Held::Idle(conn));
            }
        }
        // The connection is gone, so the statement's own error is reported on a closed session,
        // unless it left its lock.
        Err(ended) => {
            lock(shared).txn.close();
            return stop_or(Err(err), ended);
        }
    }
    err
}

/// What the server is asked about a failed statement. Neither question runs user code.
enum Question<'a> {
    /// Whether the table the statement writes is missing.
    Table(MissingTarget<'a>),
    /// Whether the statement's text, with a tail that never parses, breaks before that tail.
    Text(String),
}

impl<'a> Question<'a> {
    /// The question that can prove that `sql`, which failed with `first`, never ran. `None` when
    /// no question can.
    fn about(sql: &'a str, first: &ServerError, flavor: Flavor) -> Option<Self> {
        match first.code {
            // The look on MariaDB could not be sure to mean the same table by another name.
            1146 => mysql_missing_target(sql)
                .filter(|t| flavor != Flavor::Mariadb || ascii_named(t))
                .map(Question::Table),
            1064 if mysql_refusal_ran_nothing(sql) => {
                mysql_unparsable_text(sql).map(Question::Text)
            }
            _ => None,
        }
    }

    /// Asks on `conn`, and tells whether the answer proves that the statement which failed with
    /// `first` never ran.
    async fn proves(
        &self,
        conn: &mut Conn,
        flavor: Flavor,
        first: &ServerError,
    ) -> mysql_async::Result<bool> {
        match self {
            Question::Table(target) => {
                // MariaDB's SHOW on a view can run a function of the view, so only a name counted
                // as absent is shown there. A missing answer is no such count.
                if flavor == Flavor::Mariadb {
                    let counted: Option<Row> = conn.query_first(counts_table(target)).await?;
                    let count = counted.as_ref().and_then(|row| row.as_ref(0));
                    if !matches!(count, Some(Value::Bytes(n)) if n == b"0") {
                        return Ok(false);
                    }
                }
                let show = format!("SHOW CREATE TABLE {}", target.written);
                match conn.query_drop(show).await {
                    Ok(()) => Ok(false),
                    Err(mysql_async::Error::Server(again)) => Ok(again == *first),
                    Err(e) => Err(e),
                }
            }
            Question::Text(text) => match conn.prep(text.as_str()).await {
                Ok(stmt) => conn.close(stmt).await.map(|()| false),
                Err(mysql_async::Error::Server(again)) => Ok(again.code == first.code
                    && again.state == first.state
                    && mysql_broke_before_the_tail(&first.message, &again.message)),
                // The client refused the text unsent, so the connection is as it was.
                Err(mysql_async::Error::Driver(DriverError::MixedParams)) => Ok(false),
                Err(e) => Err(e),
            },
        }
    }
}

/// Whether both of `target`'s names are ASCII.
fn ascii_named(target: &MissingTarget<'_>) -> bool {
    target.table.is_ascii() && target.schema.as_deref().is_none_or(str::is_ascii)
}

/// The query that counts `target`, whose names are ASCII, among the tables and views without
/// opening it. No session setting may make a table that exists count 0: the row limit is its own,
/// the names carry their character set, and swe7, where ASCII bytes are other letters, adds one.
fn counts_table(target: &MissingTarget<'_>) -> String {
    let literal = |name: &str| {
        let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
        format!("_latin1 X'{hex}'")
    };
    let schema = target
        .schema
        .as_deref()
        .map_or_else(|| "DATABASE()".to_owned(), literal);
    format!(
        "SELECT COUNT(*) + (@@character_set_client = 'swe7') FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {} LIMIT 1",
        literal(&target.table)
    )
}

/// The slot for unread errors while it holds a statement's error. Dropped, it leaves the error
/// there. A dropped question takes the connection with it, so a settle then finds the session
/// closed and only the close tells the error.
struct Parked<'a> {
    shared: &'a Shared,
    earlier: Option<ExecuteError>,
}

impl<'a> Parked<'a> {
    /// Puts `e` in the slot, told as one with an earlier error that waits there.
    fn new(shared: &'a Shared, e: ExecuteError) -> Self {
        let mut slot = lock(shared);
        let earlier = slot.unreported.take();
        slot.unreported = Some(match &earlier {
            Some(earlier) => e.behind(earlier),
            None => e,
        });
        drop(slot);
        Parked { shared, earlier }
    }

    /// Leaves the slot as it was. The caller then tells the error itself, with no await between.
    fn take_back(self) {
        lock(self.shared).unreported = self.earlier;
    }
}

/// The unread error taken out of its slot while a settle uses the slot for its own. Dropped, it
/// goes back, told as one with what the settle left there.
struct SetAside<'a> {
    shared: &'a Shared,
    earlier: Option<ExecuteError>,
}

impl<'a> SetAside<'a> {
    fn new(shared: &'a Shared) -> Self {
        let earlier = lock(shared).unreported.take();
        SetAside { shared, earlier }
    }

    /// Puts the error back in its slot and returns the one the settle left there.
    fn put_back(mut self) -> Option<ExecuteError> {
        std::mem::replace(&mut lock(self.shared).unreported, self.earlier.take())
    }
}

impl Drop for SetAside<'_> {
    fn drop(&mut self) {
        if let Some(earlier) = self.earlier.take() {
            let mut slot = lock(self.shared);
            slot.unreported = Some(match slot.unreported.take() {
                Some(later) => later.behind(&earlier),
                None => earlier,
            });
        }
    }
}

/// As `failed`, for the first answer `e` to statement `g`, whose text is `sql`. On a session that
/// may write it first asks the server whether the statement ran at all; on a read-only one a
/// refused write proves that itself.
async fn first_failed(
    script: &MysqlScript,
    g: u64,
    held: Guarded,
    sql: &str,
    e: &mysql_async::Error,
) -> ExecuteError {
    let (shared, door, cancel) = (&script.shared, &script.door, &script.cancel);
    // Over before its stop is read, so none can come later.
    cancel.end();
    let asks = !script.read_only && cancel.stopped(g).is_none();
    let asked = if let mysql_async::Error::Server(first) = e
        && asks
    {
        Question::about(sql, first, script.server.flavor).map(|question| (question, first))
    } else {
        None
    };
    let Some((question, first)) = asked else {
        let told = failed(shared, door, cancel, g, held, e).await;
        // Only on a read-only session is the transaction sure to have been read-only from the
        // start, so that the refusal came before the statement changed anything.
        let refused = script.read_only
            && matches!(e, mysql_async::Error::Server(first) if first.code == 1792)
            && mysql_refusal_ran_nothing(sql);
        return if refused { told.saving_nothing() } else { told };
    };
    lock(shared).unanswered = false;
    let parked = Parked::new(shared, execute_error(e, None));
    let (held, unrun) = put_question(script, held, &question, first).await;
    let mut told = if let Some(held) = held {
        failed(shared, door, cancel, g, held, e).await
    } else {
        lock(shared).txn.close();
        execute_error(e, None)
    };
    parked.take_back();
    if unrun {
        told = told.saving_nothing();
    }
    told
}

/// Puts `question` as a statement of its own generation, so a cancel or the limit stops it, and
/// tells whether it proved that nothing ran. Without an answer the connection is gone.
async fn put_question(
    script: &MysqlScript,
    mut held: Guarded,
    question: &Question<'_>,
    first: &ServerError,
) -> (Option<Guarded>, bool) {
    let cancel = &script.cancel;
    let Some(g) = cancel.begin().await else {
        return (Some(held), false);
    };
    cancel.arm(g, QUESTION_LIMIT);
    let asking = async {
        question
            .proves(held.conn()?, script.server.flavor, first)
            .await
    };
    // A KILL that lands between two round trips stops nothing, so the wait has an end of its own.
    let wait = QUESTION_LIMIT + KILL_TIMEOUT + KILL_QUIET;
    let answer = tokio::time::timeout(wait, unless_abandoned(cancel, g, asking)).await;
    let in_time = cancel.finish(g).is_ok();
    match answer {
        Ok(Some(Ok(unrun))) => (Some(held), unrun && in_time),
        Ok(Some(Err(e))) if !e.is_fatal() => (Some(held), false),
        Ok(Some(Err(_)) | None) | Err(_) => (None, false),
    }
}

/// Ends the read-only transaction `conn` holds, if one is owed, as `transaction_ended` says.
async fn end_read_only(
    shared: &Shared,
    door: &Arc<KillDoor>,
    cancel: &MysqlCancel,
    conn: Guarded,
) -> Result<Guarded, ExecuteError> {
    let Some(owed) = lock(shared).owed.take() else {
        return Ok(conn);
    };
    let (chore, ending) = owed.end(cancel.kills_sent(), conn);
    let (conn, ended) = ending.await;
    transaction_ended(shared, door, chore, conn, ended).await
}

/// What the ending `chore` of a read-only transaction leaves: the connection at rest, or the
/// error that closed the session. A lock is judged by `unlocked`, anything else by
/// `rollback_ended`; a lock the cap cut is killed and severed as a ROLLBACK is.
async fn transaction_ended(
    shared: &Shared,
    door: &Arc<KillDoor>,
    chore: Chore,
    conn: Guarded,
    ended: Option<mysql_async::Result<u32>>,
) -> Result<Guarded, ExecuteError> {
    match (chore, ended) {
        (Chore::Unlock { taken }, Some(ended)) => unlocked(conn, ended, taken),
        (_, ended) => rollback_ended(shared, door, conn, ended).await,
    }
}

/// What an owed ROLLBACK's result leaves: the connection at rest, with a non-fatal error
/// kept as unreported; a fatal error, or the cap, closes the session. No user statement runs
/// under the ROLLBACK, so the cap answers `SessionClosed`, not a stop.
async fn rollback_ended(
    shared: &Shared,
    door: &Arc<KillDoor>,
    conn: Guarded,
    ended: Option<mysql_async::Result<u32>>,
) -> Result<Guarded, ExecuteError> {
    match ended {
        Some(Ok(_)) => Ok(conn),
        Some(Err(e)) if !e.is_fatal() => {
            lock(shared)
                .unreported
                .get_or_insert(execute_error(&e, None));
            Ok(conn)
        }
        Some(Err(_)) => Err(ExecuteError::SessionClosed),
        None => {
            kill_then_sever(door, Held::Idle(conn)).await;
            Err(ExecuteError::SessionClosed)
        }
    }
}

/// A statement's own stop or error outranks the error that ending its read-only transaction met,
/// except an escape, which may have written whatever the statement answered.
fn stop_or(finished: Result<(), ExecuteError>, ended: ExecuteError) -> ExecuteError {
    match (finished, ended) {
        (_, ExecuteError::ReadOnlyEscaped) => ExecuteError::ReadOnlyEscaped,
        (Err(own), _) => own,
        (Ok(()), ended) => ended,
    }
}

fn outcome(
    rows: u64,
    truncated_by: Option<TruncatedBy>,
    rows_affected: Option<u64>,
    extra_results: u32,
) -> Outcome {
    Outcome {
        rows,
        truncated: truncated_by.is_some(),
        rows_affected,
        truncated_by,
        extra_results,
        rolled_back: false,
        consumed_capacity: None,
    }
}

/// Cell `ix` of a bound statement's row; binary-protocol numbers and temporals are refused,
/// since the edit path asks for every non-byte value as text.
fn bound_cell(row: &Row, ix: usize) -> Result<EditValue, ExecuteError> {
    let refused = |what: &str| ExecuteError::Unsupported {
        reason: format!("bound result column {ix} {what}"),
    };
    let binary = row.columns_ref().get(ix).is_some_and(always_bytes);
    match row.as_ref(ix) {
        None => Err(refused("is missing")),
        Some(Value::NULL) => Ok(EditValue::Null),
        Some(Value::Bytes(b)) if binary => Ok(EditValue::Bytes(b.clone())),
        Some(Value::Bytes(b)) => String::from_utf8(b.clone())
            .map(EditValue::Text)
            .map_err(|_| refused("is not UTF-8")),
        Some(
            Value::Int(_)
            | Value::UInt(_)
            | Value::Float(_)
            | Value::Double(_)
            | Value::Date(..)
            | Value::Time(..),
        ) => Err(refused("is not text")),
    }
}

/// MySQL's binary collation; numbers, temporals and JSON report it too.
const BINARY_CHARSET: u16 = 63;

/// Whether every cell of `c` is bytes: BIT, GEOMETRY and VECTOR, and binary strings.
fn always_bytes(c: &Column) -> bool {
    use ColumnType::*;
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "mysql ColumnType has too many variants to list; the rest share one arm"
    )]
    match c.column_type() {
        MYSQL_TYPE_BIT | MYSQL_TYPE_GEOMETRY | MYSQL_TYPE_VECTOR => true,
        MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB => c.character_set() == BINARY_CHARSET,
        _ => false,
    }
}

/// The table column `c` reads, from its original names; none for a computed column.
fn source(c: &Column) -> Option<ColumnSource> {
    (!c.org_table_ref().is_empty()).then(|| ColumnSource::Mysql {
        schema: c.schema_str().into_owned(),
        table: c.org_table_str().into_owned(),
        column: c.org_name_str().into_owned(),
    })
}

/// The uppercase SQL name of the wire type, such as `BIGINT UNSIGNED`; ENUM and SET arrive as
/// flagged strings, and string types split into text and binary names by charset.
fn type_name(c: &Column) -> String {
    use ColumnType::*;
    let flags = c.flags();
    let binary = c.character_set() == BINARY_CHARSET;
    let pick = |text: &str, bin: &str| if binary { bin } else { text }.to_owned();
    let numeric = |name: &str| {
        let unsigned = flags.contains(ColumnFlags::UNSIGNED_FLAG);
        format!("{name}{}", if unsigned { " UNSIGNED" } else { "" })
    };
    match c.column_type() {
        MYSQL_TYPE_TINY => numeric("TINYINT"),
        MYSQL_TYPE_SHORT => numeric("SMALLINT"),
        MYSQL_TYPE_INT24 => numeric("MEDIUMINT"),
        MYSQL_TYPE_LONG => numeric("INT"),
        MYSQL_TYPE_LONGLONG => numeric("BIGINT"),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => numeric("DECIMAL"),
        MYSQL_TYPE_FLOAT => numeric("FLOAT"),
        MYSQL_TYPE_DOUBLE => numeric("DOUBLE"),
        MYSQL_TYPE_YEAR => "YEAR".to_owned(),
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "DATE".to_owned(),
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "DATETIME".to_owned(),
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "TIMESTAMP".to_owned(),
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "TIME".to_owned(),
        MYSQL_TYPE_BIT => "BIT".to_owned(),
        MYSQL_TYPE_JSON => "JSON".to_owned(),
        MYSQL_TYPE_GEOMETRY => "GEOMETRY".to_owned(),
        MYSQL_TYPE_ENUM => "ENUM".to_owned(),
        MYSQL_TYPE_SET => "SET".to_owned(),
        MYSQL_TYPE_STRING if flags.contains(ColumnFlags::ENUM_FLAG) => "ENUM".to_owned(),
        MYSQL_TYPE_STRING if flags.contains(ColumnFlags::SET_FLAG) => "SET".to_owned(),
        MYSQL_TYPE_STRING => pick("CHAR", "BINARY"),
        MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => pick("VARCHAR", "VARBINARY"),
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            pick("TEXT", "BLOB")
        }
        other @ (MYSQL_TYPE_NULL
        | MYSQL_TYPE_TYPED_ARRAY
        | MYSQL_TYPE_VECTOR
        | MYSQL_TYPE_UNKNOWN) => {
            let wire = format!("{other:?}");
            wire.strip_prefix("MYSQL_TYPE_").unwrap_or(&wire).to_owned()
        }
    }
}

/// The session SETs sent once after the handshake: read-only, and MariaDB's own bound on
/// each statement. MySQL's max_execution_time bounds only SELECT, so the watchdog does it.
fn connect_sets(server: ServerInfo, read_only: bool, timeout: Option<Duration>) -> Option<String> {
    let mut sets = Vec::new();
    if read_only {
        sets.push("SET SESSION TRANSACTION READ ONLY".to_owned());
    }
    if let (Flavor::Mariadb, Some(t)) = (server.flavor, timeout) {
        sets.push(format!(
            "SET SESSION max_statement_time = {}",
            t.as_secs_f64()
        ));
    }
    (!sets.is_empty()).then(|| sets.join("; "))
}

/// One statement's lock id: 32 lower-case hex digits from 16 random bytes. Secret, so `Debug`
/// does not show it.
struct LockId(String);

impl LockId {
    /// A fresh id; `Unsupported` when the system gives no random bytes.
    fn new() -> Result<LockId, ExecuteError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|e| ExecuteError::Unsupported {
            reason: format!("the system gave no random bytes for a read-only lock: {e}"),
        })?;
        Ok(LockId(bytes.iter().map(|b| format!("{b:02x}")).collect()))
    }

    fn start(&self) -> String {
        format!("XA START '{}'", self.0)
    }

    fn end(&self) -> String {
        format!("XA END '{}'", self.0)
    }

    fn rollback(&self) -> String {
        format!("XA ROLLBACK '{}'", self.0)
    }
}

impl std::fmt::Debug for LockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockId").finish_non_exhaustive()
    }
}

/// The fence the probe's answers prove, each the server's error number or OK, in the order sent:
/// XA START, COMMIT, XA END, XA ROLLBACK.
fn fence_of(answers: [Result<(), u16>; 4]) -> Fence {
    // 1399 is the server refusing to commit inside a lock; the lock must then also end cleanly.
    match answers {
        [Ok(()), Err(1399), Ok(()), Ok(())] => Fence::Lock,
        _ => Fence::Transaction,
    }
}

/// Asks a connection whose session is already read-only whether it offers the lock, and leaves no
/// transaction open. A fatal error, or a clean-up the server refuses, is the error.
async fn probe_fence(conn: &mut Conn) -> mysql_async::Result<Fence> {
    let id = LockId::new().map_err(|e| mysql_async::Error::Other(Box::new(e)))?;
    let probe = [id.start(), "COMMIT".to_owned(), id.end(), id.rollback()];
    let mut answers = [Ok(()); 4];
    for (answer, sql) in answers.iter_mut().zip(probe) {
        // Only the number is kept: the server's message can quote the text, and so the id.
        *answer = match conn.query_drop(sql).await {
            Ok(()) => Ok(()),
            Err(mysql_async::Error::Server(e)) => Err(e.code),
            Err(e) => return Err(e),
        };
    }
    let fence = fence_of(answers);
    if fence == Fence::Transaction {
        conn.query_drop("ROLLBACK").await?;
    }
    Ok(fence)
}

/// The session variable that holds read-only: MariaDB before 11.1 knows only `tx_read_only`.
fn read_only_var(server: ServerInfo) -> &'static str {
    if server.flavor == Flavor::Mariadb && server.version < (11, 1, 0) {
        "tx_read_only"
    } else {
        "transaction_read_only"
    }
}

/// The round trip sent before each statement. Read-only re-sets the session first, since a
/// user SET may have lifted it, then opens the statement's read-only transaction: `lock` when
/// there is one. Turning autocommit on first ends what a catalog read left open with it off, since
/// a lock starts only outside a transaction.
fn statement_sets(
    server: ServerInfo,
    read_only: bool,
    timeout: Option<Duration>,
    raise_net_write: bool,
    lock: Option<&LockId>,
) -> Option<String> {
    let mut sets = Vec::new();
    if read_only {
        sets.push(format!("SESSION {} = 1", read_only_var(server)));
        if lock.is_some() {
            sets.push("SESSION autocommit = 1".to_owned());
        }
        if let (Flavor::Mariadb, Some(t)) = (server.flavor, timeout) {
            sets.push(format!("SESSION max_statement_time = {}", t.as_secs_f64()));
        }
    }
    if raise_net_write {
        sets.push("SESSION net_write_timeout = 3600".to_owned());
    }
    let set = (!sets.is_empty()).then(|| format!("SET {}", sets.join(", ")));
    if read_only {
        let open = lock.map_or_else(|| "START TRANSACTION READ ONLY".to_owned(), LockId::start);
        set.map(|s| format!("{s}; {open}"))
    } else {
        set
    }
}

/// `tls = "verify"`: the built-in webpki roots plus the certificates in `ca`, the `tls_ca` bytes
/// bound at release, and the client identity from `tls_cert` and `tls_key` when both are set.
/// Errors are `Tls`, or `TlsFile` for a TLS file that cannot be used.
fn ssl_opts(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<SslOpts, ConnectError> {
    let mut ssl = SslOpts::default();
    // Parsed only to refuse bytes with no certificate; mysql_async takes the PEM itself.
    if let (Some(_), Some(ca)) = (ca_certificates(conn, ca)?, ca) {
        ssl = ssl.with_root_certs(vec![ca.bytes().to_vec().into()]);
    }
    // client_auth answers Some only when both paths are set.
    if let Some((chain, key)) = client_auth(conn, passphrase)?
        && let (Some(cert_path), Some(key_path)) = (conn.tls_cert(), conn.tls_key())
    {
        let mut chain_pem = String::new();
        for cert in &chain {
            chain_pem.push_str(
                &pem::encode_string("CERTIFICATE", LineEnding::LF, cert.as_ref()).map_err(|e| {
                    tls_file_error(conn, TlsSetting::Cert, cert_path, e.to_string())
                })?,
            );
        }
        // PEM, never DER: mysql_async reads a non-UTF-8 key buffer as PKCS#1.
        let key = key_pem(&key).map_err(|e| tls_file_error(conn, TlsSetting::Key, key_path, e))?;
        let identity = ClientIdentity::new(chain_pem.into_bytes().into(), key.into_bytes().into());
        ssl = ssl.with_client_identity(Some(identity));
    }
    Ok(ssl)
}

/// The key as PEM under its own label; a key kind rustls adds later is an error naming it.
pub(crate) fn key_pem(key: &PrivateKeyDer<'_>) -> Result<String, String> {
    let label = match key {
        PrivateKeyDer::Pkcs8(_) => "PRIVATE KEY",
        PrivateKeyDer::Pkcs1(_) => "RSA PRIVATE KEY",
        PrivateKeyDer::Sec1(_) => "EC PRIVATE KEY",
        other => return Err(format!("unsupported key kind {other:?}")),
    };
    pem::encode_string(label, LineEnding::LF, key.secret_der()).map_err(|e| e.to_string())
}

/// A certificate or TLS failure under `tls = "verify"`, naming both ways out; `None` for
/// any other error. tokio-rustls hands a handshake failure back as an io::Error around it.
fn tls_failure(conn: &ConnectionConfig, e: &mysql_async::Error) -> Option<ConnectError> {
    let cause = match e {
        mysql_async::Error::Io(IoError::Tls(t)) => t.to_string(),
        mysql_async::Error::Io(IoError::Io(io)) => io
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<rustls::Error>())?
            .to_string(),
        mysql_async::Error::Driver(DriverError::NoClientSslFlagFromServer) => e.to_string(),
        mysql_async::Error::Driver(_)
        | mysql_async::Error::Other(_)
        | mysql_async::Error::Server(_)
        | mysql_async::Error::Url(_) => return None,
    };
    Some(tls_error(
        conn,
        format!("{cause}; {TLS_WAYS_OUT} to connect without TLS"),
    ))
}

/// The cause a server error's number names, the same in MySQL and MariaDB.
fn server_cause(code: u16) -> ConnectReason {
    match code {
        1045 | 1698 => ConnectReason::LoginRefused,
        1049 => ConnectReason::NoDatabase,
        1040 | 1203 => ConnectReason::TooManyConnections,
        _ => ConnectReason::Other,
    }
}

/// A server error: `<display_target>: <message> (<number>)`; a TLS failure under verify is
/// `Tls`; anything else names the target.
fn connect_error(conn: &ConnectionConfig, e: &mysql_async::Error) -> ConnectError {
    if conn.tls() == Some(TlsMode::Verify)
        && let Some(tls) = tls_failure(conn, e)
    {
        return tls;
    }
    let target = conn.display_target();
    let (message, cause) = match e {
        mysql_async::Error::Server(s) => (
            format!("{target}: {} ({})", s.message, s.code),
            server_cause(s.code),
        ),
        other @ (mysql_async::Error::Driver(_)
        | mysql_async::Error::Io(_)
        | mysql_async::Error::Other(_)
        | mysql_async::Error::Url(_)) => (format!("{target}: {other}"), dial_cause(e)),
    };
    if cause == ConnectReason::NothingListens {
        let address = format!(
            "{}:{}",
            conn.host().unwrap_or_default(),
            conn.port().unwrap_or(3306)
        );
        return ConnectError::Refused { address, message };
    }
    ConnectError::Open { message, cause }
}

/// How a statement the drain cap killed ended, as its own result shows; nothing is inferred
/// from timing or from the kill having been sent.
#[derive(Debug)]
enum CapEnd {
    /// The server reports the statement interrupted by the kill.
    Stopped,
    /// It failed for a reason of its own, with the session kept.
    Failed(mysql_async::Error),
    /// It finished, with this many result sets with columns after the first.
    Finished(u32),
    /// Its end was not seen, or the connection is gone.
    Unknown,
}

/// The cap reads on after its kill finished until nothing has arrived for this long.
const KILL_QUIET: Duration = Duration::from_secs(2);

/// However much still arrives, the cap reads on no longer than this after its kill finished.
const KILL_WAIT_MAX: Duration = Duration::from_secs(15);

/// How often the cap's wait looks for progress.
const KILL_TICK: Duration = Duration::from_millis(250);

/// The overall bound of a cap's wait. Dropped, it leaves the rest in the slot, so callers that
/// keep cutting a settle short share one bound. Only this wait counts against it: the time
/// between two settles does not, nor does a settle's own wait for the kills already sent.
struct CapWait<'a> {
    shared: &'a Shared,
    until: tokio::time::Instant,
}

impl CapWait<'_> {
    /// Resumes the slot's wait, or starts one that also covers the kill's own reach.
    fn resume(shared: &Shared) -> CapWait<'_> {
        let left = lock(shared)
            .cap_left
            .unwrap_or(KILL_TIMEOUT + KILL_WAIT_MAX);
        CapWait {
            shared,
            until: tokio::time::Instant::now() + left,
        }
    }

    /// Waits for `killed`, then until `read` has not moved for KILL_QUIET, or to the bound.
    async fn run(mut self, killed: Option<KillDone>, read: &AtomicU64) {
        if let Some(killed) = killed
            && tokio::time::timeout_at(self.until, killed).await.is_err()
        {
            return;
        }
        self.until = self.until.min(tokio::time::Instant::now() + KILL_WAIT_MAX);
        let mut seen = read.load(Ordering::Relaxed);
        // Quiet is counted in ticks, not read off the clock, so a stall of the whole task,
        // when nothing could be read, does not pass for a silent server.
        let mut quiet = Duration::ZERO;
        while quiet < KILL_QUIET {
            let tick = tokio::time::Instant::now() + KILL_TICK;
            tokio::time::sleep_until(tick.min(self.until)).await;
            if tokio::time::Instant::now() >= self.until {
                return;
            }
            // This wait is polled before the drain, so the last tick lets the drain read once
            // more before it calls the server silent.
            if quiet + KILL_TICK >= KILL_QUIET {
                tokio::task::yield_now().await;
            }
            let now = read.load(Ordering::Relaxed);
            quiet = if now == seen {
                quiet + KILL_TICK
            } else {
                Duration::ZERO
            };
            seen = now;
        }
    }
}

impl Drop for CapWait<'_> {
    fn drop(&mut self) {
        let left = self
            .until
            .saturating_duration_since(tokio::time::Instant::now());
        lock(self.shared).cap_left = Some(left);
    }
}

/// What a killed statement's result, `None` when it was not seen, says of its end.
fn cap_end(ended: Option<mysql_async::Result<u32>>) -> CapEnd {
    match ended {
        None => CapEnd::Unknown,
        Some(Ok(extra)) => CapEnd::Finished(extra),
        Some(Err(e)) if killed(&e) => CapEnd::Stopped,
        Some(Err(e)) if e.is_fatal() => CapEnd::Unknown,
        Some(Err(e)) => CapEnd::Failed(e),
    }
}

/// Server errors only a KILL causes: the interruption (1317) or a sort it aborted (1028).
/// Unlike `interrupted`, a server's own statement timeout does not count.
fn killed(e: &mysql_async::Error) -> bool {
    matches!(e, mysql_async::Error::Server(s) if matches!(s.code, 1317 | 1028))
}

/// Server errors that mean the statement was interrupted: a KILL (1317), a sort the kill
/// aborted (1028), or MariaDB's max_statement_time (1969).
fn interrupted(e: &mysql_async::Error) -> bool {
    matches!(e, mysql_async::Error::Server(s) if matches!(s.code, 1317 | 1028 | 1969))
}

/// Server error: Database { code: number, sqlstate: Some(state), message }, except that an
/// interrupted statement Dbento stopped reports why, and MariaDB's own timeout is `Timeout`;
/// anything else is SessionClosed.
fn execute_error(e: &mysql_async::Error, stop: Option<Stop>) -> ExecuteError {
    if let Some(stop) = stop.filter(|_| interrupted(e)) {
        return stop.error();
    }
    match e {
        mysql_async::Error::Server(s) if s.code == 1969 => ExecuteError::Timeout,
        mysql_async::Error::Server(s) if s.code == 1792 => {
            ExecuteError::read_only(s.message.clone())
        }
        mysql_async::Error::Server(s) => ExecuteError::Database {
            code: s.code.to_string(),
            sqlstate: Some(s.state.clone()),
            class: None,
            state: None,
            message: s.message.clone(),
            detail: None,
            hint: None,
            position: None,
            unconfirmed: false,
            saved_nothing: false,
        },
        mysql_async::Error::Driver(_)
        | mysql_async::Error::Io(_)
        | mysql_async::Error::Other(_)
        | mysql_async::Error::Url(_) => ExecuteError::SessionClosed,
    }
}

/// `execute_error`, except that a server refusing the statement for the lock around it is a
/// `ReadOnlyViolation` in plain words, without the server's text. Called while the lock is owed.
fn statement_error(slot: &Slot, e: &mysql_async::Error, stop: Option<Stop>) -> ExecuteError {
    let locked = matches!(slot.owed, Some(Owed::Lock { taken: true, .. }));
    if locked && server_code(e) == Some(1399) {
        return ExecuteError::read_only(
            "this statement is refused here, because the server cannot run it inside the \
             transaction that keeps the session read-only",
        )
        .saving_nothing();
    }
    execute_error(e, stop)
}

/// The error of a lock the server would not give, so the statement was not sent. A stop or a lost
/// session stays what it is; a server error becomes `Unsupported` with its number and never its
/// text, which can quote the id.
fn not_locked(e: ExecuteError) -> ExecuteError {
    let number = if let ExecuteError::Database { code, .. } = &e {
        code.as_str()
    } else if let ExecuteError::ReadOnlyViolation { .. } = &e {
        "1792"
    } else {
        return e;
    };
    ExecuteError::Unsupported {
        reason: format!(
            "the server did not start the read-only lock (error {number}), so the statement was \
             not run; reconnect to continue"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rowedit::PrintCheck;

    #[test]
    fn ssl_opts_use_the_ca_bytes_not_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.m]\nengine = \"mysql\"\nhost = \"db.example\"\nuser = \"u\"\ntls_ca = \"ca.pem\"\n",
        )
        .unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        let conn = ws.declared("m").unwrap();
        std::fs::write(
            dir.path().join("ca.pem"),
            dbento_testkit::named_tls(&["db.example"]).ca_pem,
        )
        .unwrap();
        let ca = crate::read_ca(conn).unwrap();
        std::fs::remove_file(dir.path().join("ca.pem")).unwrap();
        assert!(ssl_opts(conn, ca.as_ref(), None).is_ok());
        assert!(ssl_opts(conn, None, None).is_err());
    }

    fn server_error(code: u16) -> mysql_async::Error {
        mysql_async::Error::Server(mysql_async::ServerError {
            code,
            message: "interrupted".to_owned(),
            state: "HY000".to_owned(),
        })
    }

    fn server(flavor: Flavor, version: (u16, u16, u16)) -> ServerInfo {
        ServerInfo { flavor, version }
    }

    #[test]
    fn each_code_names_its_cause() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.m]\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\n",
        )
        .unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        for (code, cause) in [
            (1045, ConnectReason::LoginRefused),
            (1698, ConnectReason::LoginRefused),
            (1049, ConnectReason::NoDatabase),
            (1040, ConnectReason::TooManyConnections),
            (1203, ConnectReason::TooManyConnections),
            (1317, ConnectReason::Other),
        ] {
            let e = connect_error(ws.declared("m").unwrap(), &server_error(code));
            assert_eq!(e.cause(), cause, "{code}");
            assert_eq!(
                e.to_string(),
                format!(
                    "cannot open the database: {}: interrupted ({code})",
                    ws.declared("m").unwrap().display_target()
                )
            );
        }
    }

    #[test]
    fn a_tls_failure_under_verify_ends_with_the_shared_ways_out() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), "dbento = 1\n[connections.m]\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\ntls = \"verify\"\nsecret = \"none\"\n").unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        let e = mysql_async::Error::Driver(DriverError::NoClientSslFlagFromServer);
        match tls_failure(ws.declared("m").unwrap(), &e) {
            Some(ConnectError::Tls { message, .. }) => assert_eq!(
                message,
                format!("{e}; {TLS_WAYS_OUT} to connect without TLS")
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn client_keys_become_pem_with_their_own_label() {
        use rustls::pki_types::{PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer};
        let der = vec![1u8, 2, 3];
        for (key, label) in [
            (
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(der.clone())),
                "PRIVATE KEY",
            ),
            (
                PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(der.clone())),
                "RSA PRIVATE KEY",
            ),
            (
                PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(der.clone())),
                "EC PRIVATE KEY",
            ),
        ] {
            let pem = key_pem(&key).unwrap();
            assert!(
                pem.starts_with(&format!("-----BEGIN {label}-----")),
                "{pem}"
            );
        }
    }

    #[test]
    fn connect_sets_read_only_and_mariadbs_own_timeout() {
        let (my, maria) = (
            server(Flavor::Mysql, (8, 4, 13)),
            server(Flavor::Mariadb, (11, 4, 13)),
        );
        let t = Some(Duration::from_millis(1500));
        assert_eq!(
            connect_sets(my, true, t).as_deref(),
            Some("SET SESSION TRANSACTION READ ONLY")
        );
        assert_eq!(
            connect_sets(maria, true, t).as_deref(),
            Some("SET SESSION TRANSACTION READ ONLY; SET SESSION max_statement_time = 1.5")
        );
        assert_eq!(
            connect_sets(maria, false, Some(Duration::from_secs(2))).as_deref(),
            Some("SET SESSION max_statement_time = 2")
        );
        assert_eq!(connect_sets(my, false, t), None);
        assert_eq!(connect_sets(maria, false, None), None);
    }

    #[test]
    fn mariadbs_statement_timeout_is_a_timeout_unless_a_cancel_was_sent() {
        let e = execute_error(&server_error(1969), None);
        assert!(matches!(e, ExecuteError::Timeout), "{e:?}");
        let e = execute_error(&server_error(1969), Some(Stop::Cancelled));
        assert!(matches!(e, ExecuteError::Cancelled), "{e:?}");
        let e = execute_error(&server_error(1317), Some(Stop::Timeout));
        assert!(matches!(e, ExecuteError::Timeout), "{e:?}");
    }

    #[test]
    fn a_reported_stop_hides_only_the_interruption_it_caused() {
        let shared = at_rest();
        lock(&shared).stop_reported = true;
        let told = |code| drain_report(&lock(&shared), &server_error(code), Some(Stop::Cancelled));
        for code in [1317, 1028, 1969] {
            assert!(told(code).is_none());
        }
        let e = told(1213);
        assert!(
            matches!(e, Some(ExecuteError::Database { ref code, .. }) if code == "1213"),
            "{e:?}"
        );
        lock(&shared).stop_reported = false;
        let e = told(1317);
        assert!(matches!(e, Some(ExecuteError::Cancelled)), "{e:?}");
    }

    #[test]
    fn dbentos_own_request_is_told_of_an_escape_and_else_only_of_a_lost_session() {
        let told = settled_for_own(Err(ExecuteError::ReadOnlyEscaped));
        assert!(
            matches!(told, Err(ExecuteError::ReadOnlyEscaped)),
            "{told:?}"
        );
        let lost = settled_for_own(Err(ExecuteError::StoppedAtDrainCap));
        assert!(matches!(lost, Err(ExecuteError::SessionClosed)), "{lost:?}");
        assert!(settled_for_own(Err(ExecuteError::Timeout)).is_ok());
        assert!(settled_for_own(Ok(())).is_ok());
    }

    #[test]
    fn a_stop_outranks_the_error_its_rollback_met() {
        let e = stop_or(Err(ExecuteError::Timeout), ExecuteError::SessionClosed);
        assert!(matches!(e, ExecuteError::Timeout), "{e:?}");
        let e = stop_or(
            Err(ExecuteError::Cancelled),
            ExecuteError::StoppedAtDrainCap,
        );
        assert!(matches!(e, ExecuteError::Cancelled), "{e:?}");
        let e = stop_or(Ok(()), ExecuteError::StoppedAtDrainCap);
        assert!(matches!(e, ExecuteError::StoppedAtDrainCap), "{e:?}");
    }

    #[test]
    fn a_sort_aborted_by_a_stop_reports_the_stop() {
        let e = execute_error(&server_error(1028), Some(Stop::Cancelled));
        assert!(matches!(e, ExecuteError::Cancelled), "{e:?}");
        let e = execute_error(&server_error(1028), None);
        assert!(
            matches!(e, ExecuteError::Database { ref code, .. } if code == "1028"),
            "{e:?}"
        );
    }

    #[test]
    fn the_read_only_variable_follows_flavor_and_version() {
        assert_eq!(
            read_only_var(server(Flavor::Mysql, (8, 4, 13))),
            "transaction_read_only"
        );
        assert_eq!(
            read_only_var(server(Flavor::Mariadb, (11, 1, 0))),
            "transaction_read_only"
        );
        assert_eq!(
            read_only_var(server(Flavor::Mariadb, (10, 11, 19))),
            "tx_read_only"
        );
    }

    #[test]
    fn a_read_only_statement_resets_the_session_then_opens_its_transaction() {
        let my = server(Flavor::Mysql, (8, 4, 13));
        let maria = server(Flavor::Mariadb, (11, 4, 13));
        let t = Some(Duration::from_secs(2));
        assert_eq!(
            statement_sets(my, true, t, false, None).as_deref(),
            Some("SET SESSION transaction_read_only = 1; START TRANSACTION READ ONLY")
        );
        assert_eq!(
            statement_sets(maria, true, t, true, None).as_deref(),
            Some(
                "SET SESSION transaction_read_only = 1, SESSION max_statement_time = 2, \
                 SESSION net_write_timeout = 3600; START TRANSACTION READ ONLY"
            )
        );
        assert_eq!(
            statement_sets(
                server(Flavor::Mariadb, (10, 11, 19)),
                true,
                None,
                false,
                None
            )
            .as_deref(),
            Some("SET SESSION tx_read_only = 1; START TRANSACTION READ ONLY")
        );
        assert_eq!(
            statement_sets(my, false, t, true, None).as_deref(),
            Some("SET SESSION net_write_timeout = 3600")
        );
        assert_eq!(statement_sets(maria, false, t, false, None), None);
    }

    #[test]
    fn a_locked_statement_resets_the_session_then_takes_its_lock() {
        let k = LockId("k".to_owned());
        let t = Some(Duration::from_secs(2));
        let maria = server(Flavor::Mariadb, (10, 11, 19));
        assert_eq!(
            statement_sets(maria, true, t, true, Some(&k)).as_deref(),
            Some(
                "SET SESSION tx_read_only = 1, SESSION autocommit = 1, \
                 SESSION max_statement_time = 2, SESSION net_write_timeout = 3600; XA START 'k'"
            )
        );
        let my = server(Flavor::Mysql, (8, 4, 13));
        assert_eq!(
            statement_sets(my, true, None, false, Some(&k)).as_deref(),
            Some("SET SESSION transaction_read_only = 1, SESSION autocommit = 1; XA START 'k'")
        );
    }

    #[test]
    fn a_lock_that_was_not_taken_says_to_reconnect_and_quotes_nothing() {
        let e = not_locked(execute_error(&server_error(1235), None));
        let ExecuteError::Unsupported { reason } = &e else {
            panic!("{e:?}");
        };
        assert!(
            reason.contains("1235") && reason.contains("reconnect"),
            "{reason}"
        );
        assert!(
            !reason.contains("interrupted"),
            "the server's text: {reason}"
        );
        for stop in [Stop::Cancelled, Stop::Timeout] {
            let e = not_locked(execute_error(&server_error(1317), Some(stop)));
            assert_eq!(said(Some(&e)), said(Some(&stop.error())));
        }
        assert_eq!(
            said(Some(&not_locked(ExecuteError::SessionClosed))),
            "closed"
        );
    }

    #[test]
    fn only_a_taken_lock_makes_1399_a_read_only_violation() {
        let shared = at_rest();
        let told = || statement_error(&lock(&shared), &server_error(1399), None);
        assert_eq!(said(Some(&told())), "1399");
        lock(&shared).owed = Some(Owed::Rollback);
        assert_eq!(said(Some(&told())), "1399");
        owe_lock(&shared, false);
        assert_eq!(said(Some(&told())), "1399");
        owe_lock(&shared, true);
        assert_eq!(refusal(Some(&told())), Some(true));
    }

    #[test]
    fn only_a_parsed_write_or_an_unpreparable_single_statement_skips_the_prepare_check() {
        assert!(!prepare_refused(1295, "USE shop"));
        assert!(!prepare_refused(1792, "DELETE FROM t"));
        assert!(prepare_refused(1295, "USE shop; DELETE FROM t"));
        assert!(prepare_refused(1064, "SELECT 1; DELETE FROM t"));
        assert!(prepare_refused(1146, "SELECT * FROM missing"));
    }

    #[test]
    fn the_cap_counts_only_a_kill_interruption_as_a_stop() {
        assert!(matches!(cap_end(None), CapEnd::Unknown));
        assert!(matches!(cap_end(Some(Ok(3))), CapEnd::Finished(3)));
        for code in [1317, 1028] {
            let end = cap_end(Some(Err(server_error(code))));
            assert!(matches!(end, CapEnd::Stopped), "{code}: {end:?}");
        }
        // MariaDB's max_statement_time and MySQL's MAX_EXECUTION_TIME are the server's own.
        for code in [1969, 3024, 1213] {
            let end = cap_end(Some(Err(server_error(code))));
            assert!(
                matches!(end, CapEnd::Failed(mysql_async::Error::Server(ref s)) if s.code == code),
                "{code}: {end:?}"
            );
        }
        let fatal = mysql_async::Error::Driver(DriverError::ConnectionClosed);
        assert!(matches!(cap_end(Some(Err(fatal))), CapEnd::Unknown));
    }

    #[test]
    fn an_unreachable_kill_prints_no_cause() {
        let cause = "Access denied for user 'app:hunter2'@'h'";
        assert_eq!(
            unreachable_line("(withheld)@h:3306/d", Some("user"), cause),
            "dbento: cannot reach (withheld)@h:3306/d to stop the statement: could not connect. The error message is withheld, because `user` may hold a password."
        );
        assert_eq!(
            unreachable_line("app@h:3306/d", None, "timed out"),
            "dbento: cannot reach app@h:3306/d to stop the statement: timed out"
        );
    }

    /// A door whose side connection can never open, so its kill gives up at once.
    fn closed_door() -> Arc<KillDoor> {
        let opts = OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(1);
        Arc::new(KillDoor {
            dial: MyDial::direct(Opts::from(opts)),
            thread: 1,
            target: "test".to_owned(),
            flagged: None,
        })
    }

    fn slot(held: Held) -> Shared {
        Arc::new(Mutex::new(Slot {
            held: Some(held),
            txn: TxnCell::new(TxnState::Idle),
            read_only: false,
            last_flags: None,
            unread: false,
            unreported: None,
            unread_commit: None,
            settle_budget: None,
            cap_left: None,
            stop_reported: false,
            owed: None,
            owed_json_version: None,
            end_unseen: Arc::default(),
            unanswered: false,
            later_lost: Arc::default(),
            printing: None,
        }))
    }

    fn at_rest() -> Shared {
        slot(Held::Idle(Guarded(None)))
    }

    /// A drain that reads a row every 100 ms, `rows` in all, then ends as `ended`.
    fn trickle(rows: u64, ended: mysql_async::Result<u32>) -> Drain {
        let read = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&read);
        let fut = Box::pin(async move {
            for _ in 0..rows {
                tokio::time::sleep(Duration::from_millis(100)).await;
                seen.fetch_add(1, Ordering::Relaxed);
            }
            (Guarded(None), ended)
        });
        Drain { fut, read }
    }

    #[tokio::test]
    async fn a_rollback_cut_by_the_cap_closes_the_session_without_a_stop() {
        let shared = slot(Held::Idle(Guarded(None)));
        let ended = rollback_ended(&shared, &closed_door(), Guarded(None), None)
            .await
            .err();
        assert!(
            matches!(ended, Some(ExecuteError::SessionClosed)),
            "{ended:?}"
        );
    }

    // An owed ROLLBACK, SET restore or probe that outlasts the settle's cap, or its own inner
    // cap, stopped nothing of the user's, so the settle reports the closed session.
    #[tokio::test]
    async fn a_housekeeping_statement_past_the_cap_answers_session_closed() {
        let door = closed_door();
        let stalled: ChoreFut = Box::pin(std::future::pending());
        let cut: ChoreFut = Box::pin(async { (Guarded(None), None) });
        for (label, fut) in [("settle cap", stalled), ("inner cap", cut)] {
            let cancel = MysqlCancel::new(Arc::clone(&door));
            let shared = slot(Held::Housekeeping(Chore::Rollback, fut));
            lock(&shared).settle_budget = Some(Duration::ZERO);
            let settled = settle(&shared, &door, &cancel).await;
            assert!(
                matches!(settled, Err(ExecuteError::SessionClosed)),
                "{label}: {settled:?}"
            );
            assert!(lock(&shared).held.is_none(), "{label}");
        }
    }

    #[tokio::test]
    async fn a_drain_that_ends_after_the_cap_kill_keeps_its_answer() {
        let cancel = MysqlCancel::new(closed_door());
        let mut fut = Drain::uncounted(Box::pin(async { (Guarded(None), Ok(3)) }));
        let end = stop_at_cap(&at_rest(), &cancel, &mut fut)
            .await
            .map(|(_, end)| end);
        assert!(matches!(end, Some(CapEnd::Finished(3))), "{end:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_whose_end_is_not_seen_gives_up_after_the_kill_wait() {
        let cancel = MysqlCancel::new(closed_door());
        let mut fut = Drain::uncounted(Box::pin(std::future::pending()));
        let started = tokio::time::Instant::now();
        assert!(stop_at_cap(&at_rest(), &cancel, &mut fut).await.is_none());
        let took = started.elapsed();
        assert!(took >= KILL_QUIET && took < KILL_QUIET * 2, "{took:?}");
    }

    // A killed read ends with 1317 only once the rows already sent are read, however long that
    // takes, so rows still arriving keep the wait going.
    #[tokio::test(start_paused = true)]
    async fn a_killed_drain_whose_rows_still_arrive_is_read_to_its_end() {
        let cancel = MysqlCancel::new(closed_door());
        let mut fut = trickle(40, Err(server_error(1317)));
        let end = stop_at_cap(&at_rest(), &cancel, &mut fut)
            .await
            .map(|(_, end)| end);
        assert!(matches!(end, Some(CapEnd::Stopped)), "{end:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_drain_whose_rows_never_stop_gives_up_at_the_overall_bound() {
        let cancel = MysqlCancel::new(closed_door());
        let mut fut = trickle(u64::MAX, Ok(0));
        let started = tokio::time::Instant::now();
        assert!(stop_at_cap(&at_rest(), &cancel, &mut fut).await.is_none());
        let took = started.elapsed();
        assert!(
            took >= KILL_WAIT_MAX && took <= KILL_WAIT_MAX + KILL_TICK,
            "{took:?}"
        );
    }

    // Callers that keep cutting settle short share one overall bound. Only time spent waiting
    // counts, since nothing is read between two settles.
    #[tokio::test(start_paused = true)]
    async fn settles_cut_during_the_kill_wait_share_its_overall_bound() {
        let door = closed_door();
        let cancel = MysqlCancel::new(Arc::clone(&door));
        let shared = slot(Held::Draining(trickle(u64::MAX, Ok(0))));
        lock(&shared).settle_budget = Some(Duration::ZERO);
        let mut waited = Duration::ZERO;
        let mut settled = None;
        for _ in 0..20 {
            let started = tokio::time::Instant::now();
            let cut = Duration::from_millis(3100);
            let out = tokio::time::timeout(cut, settle(&shared, &door, &cancel)).await;
            waited += started.elapsed();
            if let Ok(out) = out {
                settled = Some(out);
                break;
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        assert!(
            matches!(settled, Some(Err(ExecuteError::SessionClosed))),
            "{settled:?} after {waited:?}"
        );
        assert!(
            waited >= KILL_WAIT_MAX && waited <= KILL_WAIT_MAX + KILL_TICK,
            "{waited:?}"
        );
        assert!(
            lock(&shared).cap_left.is_none(),
            "the bound outlived its statement"
        );
    }

    // The drain here is polled only when a tick wakes the task, as after a stall, so its end is
    // first there to read on the very tick that would give up.
    #[tokio::test(start_paused = true)]
    async fn an_end_waiting_at_the_last_quiet_tick_is_read_before_giving_up() {
        let cancel = MysqlCancel::new(closed_door());
        let ready_at = tokio::time::Instant::now() + KILL_QUIET;
        let mut fut = Drain::uncounted(Box::pin(std::future::poll_fn(move |_| {
            if tokio::time::Instant::now() < ready_at {
                return std::task::Poll::Pending;
            }
            std::task::Poll::Ready((Guarded(None), Err(server_error(1317))))
        })));
        let end = stop_at_cap(&at_rest(), &cancel, &mut fut)
            .await
            .map(|(_, end)| end);
        assert!(matches!(end, Some(CapEnd::Stopped)), "{end:?}");
    }

    // A drain reading a hot result spends the task's whole cooperative budget on every poll;
    // the wait for its end must still run out.
    #[tokio::test]
    async fn a_busy_drain_cannot_starve_the_kill_wait() {
        let cancel = MysqlCancel::new(closed_door());
        let mut fut = busy();
        let ended =
            tokio::time::timeout(KILL_QUIET * 3, stop_at_cap(&at_rest(), &cancel, &mut fut)).await;
        assert!(matches!(ended, Ok(None)), "the kill wait never ran out");
    }

    /// A drain that reads a hot result: it spends the whole cooperative budget on every poll
    /// and never ends.
    fn busy() -> Drain {
        Drain::uncounted(Box::pin(async {
            loop {
                tokio::task::coop::consume_budget().await;
            }
        }))
    }

    fn stalled() -> Drain {
        Drain::uncounted(Box::pin(std::future::pending()))
    }

    /// Statement 1 runs, was stopped by its deadline, and its KILL could not reach the server.
    fn unreachable_stop() -> MysqlCancel {
        let cancel = MysqlCancel::new(closed_door());
        {
            let mut t = lock(&cancel.target);
            t.running = Some(1);
            t.stop = Some((1, Stop::Timeout));
        }
        cancel.abandoned.send_replace(1);
        cancel
    }

    /// A deadline the timer has already moved past, so its first poll finds it elapsed.
    async fn passed() -> tokio::time::Instant {
        let by = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(20)).await;
        by
    }

    fn from_now(after: Duration) -> tokio::time::Instant {
        tokio::time::Instant::now() + after
    }

    #[tokio::test]
    async fn a_busy_drain_cannot_hide_that_the_stop_never_arrived() {
        let cancel = unreachable_stop();
        let started = Instant::now();
        let cut = capped(&cancel, from_now(KILL_QUIET), &mut busy()).await;
        assert!(matches!(cut, Err(Abandoned)), "capped read on to its cap");
        let cut = tokio::time::timeout(KILL_QUIET, unless_abandoned(&cancel, 1, &mut busy())).await;
        assert!(matches!(cut, Ok(None)), "unless_abandoned read on");
        assert!(started.elapsed() < KILL_QUIET, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn an_answer_already_there_wins_over_a_stop_that_never_arrived() {
        let cancel = unreachable_stop();
        let answer = || std::future::ready(7);
        let kept = capped(&cancel, from_now(KILL_QUIET), &mut answer()).await;
        assert!(matches!(kept, Ok(Ok(7))), "capped lost the answer");
        assert_eq!(unless_abandoned(&cancel, 1, answer()).await, Some(7));
    }

    // The stop's own error is the answer even when the cap has passed too.
    #[tokio::test]
    async fn a_stop_that_never_arrived_wins_over_a_passed_cap() {
        let cancel = unreachable_stop();
        let passed = passed().await;
        let cut = capped(&cancel, passed, &mut stalled()).await;
        assert!(matches!(cut, Err(Abandoned)), "capped answered its cap");
        let cut =
            tokio::time::timeout_at(passed, unless_abandoned(&cancel, 1, &mut stalled())).await;
        assert!(matches!(cut, Ok(None)), "unless_abandoned let the cap in");
    }

    /// What a stream in its drain answers once its stop could not reach the server.
    async fn drained_after_the_stop(drain: Drain, by: tokio::time::Instant) -> ExecuteError {
        let mut stream = MysqlStream {
            shared: at_rest(),
            held: Some(Held::Draining(drain)),
            columns: Arc::from(Vec::new()),
            kinds: Vec::new(),
            builder: BatchBuilder::new(0),
            delivered: 0,
            limits: Limits::default(),
            peeked: None,
            door: closed_door(),
            cancel: Arc::new(unreachable_stop()),
            g: 1,
            done: None,
            finished: true,
            unread: false,
            drain_by: Some(by),
            ending: None,
        };
        let ended = stream.next_row().await.err();
        assert!(stream.held.is_none(), "the connection was kept");
        ended.expect("the drain never ends")
    }

    #[tokio::test]
    async fn a_stream_in_a_busy_drain_answers_the_stop_that_never_arrived() {
        let ended = drained_after_the_stop(busy(), from_now(KILL_QUIET)).await;
        assert!(matches!(ended, ExecuteError::Timeout), "{ended:?}");
    }

    #[tokio::test]
    async fn a_stream_past_its_cap_answers_the_stop_that_never_arrived() {
        let ended = drained_after_the_stop(stalled(), passed().await).await;
        assert!(matches!(ended, ExecuteError::Timeout), "{ended:?}");
    }

    fn end_unseen(shared: &Shared) -> bool {
        lock(shared).end_unseen.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn a_settle_whose_stop_never_arrived_says_the_end_was_not_seen() {
        for reported in [false, true] {
            let shared = slot(Held::Draining(stalled()));
            lock(&shared).stop_reported = reported;
            let settled = settle(&shared, &closed_door(), &unreachable_stop()).await;
            assert!(settled.is_err(), "reported {reported}");
            assert!(end_unseen(&shared), "reported {reported}: {settled:?}");
        }
    }

    // The 1317 is the statement's own end, so losing the session to the probe after it leaves
    // nothing unknown.
    #[tokio::test]
    async fn a_settle_that_saw_its_statement_interrupted_saw_its_end() {
        for (last, kept) in [("FAIL", true), ("LEAVE", false)] {
            let (mut conn, _queries) = recorded().await;
            assert!(conn.conn().unwrap().query_drop(last).await.is_err());
            let cancel = unreachable_stop();
            cancel.abandoned.send_replace(0);
            let ended = Err(server_error(1317));
            let drain = Drain::uncounted(Box::pin(async move { (conn, ended) }));
            let shared = slot(Held::Draining(drain));
            let settled = settle(&shared, &closed_door(), &cancel).await;
            assert!(settled.is_ok(), "{last}: {settled:?}");
            assert_eq!(lock(&shared).held.is_some(), kept, "{last}");
            assert!(!end_unseen(&shared), "{last}");
            let left = lock(&shared).unreported.take();
            assert!(
                matches!(left, Some(ExecuteError::Timeout)),
                "{last}: {left:?}"
            );
        }
    }

    // A caller dropped while the cap waits out its kill leaves the drain's answer in place and
    // the kill still tracked, so the next settle waits for the kill, then reads the answer.
    #[tokio::test]
    async fn a_cap_dropped_during_its_kill_wait_keeps_the_answer_for_the_next_settle() {
        let door = closed_door();
        let cancel = MysqlCancel::new(Arc::clone(&door));
        let (jobs, mut rx) = tokio::sync::mpsc::unbounded_channel::<KillJob>();
        assert!(cancel.killer.set(Ok(jobs)).is_ok());
        lock(&cancel.target).running = Some(1);
        let mut fut = Drain::uncounted(Box::pin(async { (Guarded(None), Ok(3)) }));
        let cut = tokio::time::timeout(
            Duration::from_millis(200),
            stop_at_cap(&at_rest(), &cancel, &mut fut),
        )
        .await;
        assert!(cut.is_err(), "the cap did not wait for its kill");
        assert_eq!(
            lock(&cancel.inflight).len(),
            1,
            "the kill fell out of tracking"
        );

        let shared = slot(Held::Draining(fut));
        lock(&shared).read_only = true;
        let (_, done) = rx.try_recv().unwrap();
        done.send(()).unwrap();
        let settled = settle(&shared, &door, &cancel).await;
        assert!(settled.is_ok(), "{settled:?}");
        assert!(matches!(lock(&shared).held, Some(Held::Idle(_))));
        assert!(lock(&cancel.inflight).is_empty());
    }

    // A kill that cannot reach the server ends nothing, so waiting out KILL_QUIET is pointless.
    #[tokio::test]
    async fn a_cap_kill_that_cannot_be_sent_gives_up_without_the_wait() {
        let cancel = MysqlCancel::new(closed_door());
        lock(&cancel.target).running = Some(1);
        let mut fut = Drain::uncounted(Box::pin(std::future::pending()));
        let started = std::time::Instant::now();
        assert!(stop_at_cap(&at_rest(), &cancel, &mut fut).await.is_none());
        assert!(started.elapsed() < KILL_QUIET, "{:?}", started.elapsed());
        assert!(
            cancel.stopped(1).is_none(),
            "the cap's kill recorded a stop"
        );
    }

    // While the test holds `inflight`, a stop must not yet have handed its KILL to the killer:
    // otherwise `spend()` could run in that gap, miss the KILL, and let it land on g+1.
    #[test]
    fn a_stop_is_in_flight_before_its_kill_is_sent() {
        let door = Arc::new(KillDoor {
            dial: MyDial::direct(Opts::from(OptsBuilder::default())),
            thread: 1,
            target: "test".to_owned(),
            flagged: None,
        });
        let cancel = Arc::new(MysqlCancel::new(door));
        let (jobs, mut rx) = tokio::sync::mpsc::unbounded_channel::<KillJob>();
        assert!(cancel.killer.set(Ok(jobs)).is_ok());
        lock(&cancel.target).running = Some(1);

        let held = lock(&cancel.inflight);
        let stopper = {
            let cancel = Arc::clone(&cancel);
            std::thread::spawn(move || cancel.stop(1, Stop::Cancelled))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            rx.try_recv().is_err(),
            "the KILL was sent before the stop was in flight"
        );
        drop(held);
        stopper.join().unwrap();
        assert_eq!(rx.try_recv().map(|(g, _)| g).ok(), Some(1));
        assert_eq!(lock(&cancel.inflight).len(), 1);
    }

    /// Frames `payload` as packet `seq` of the MySQL protocol.
    fn packet(seq: u8, payload: &[u8]) -> Vec<u8> {
        let len = u32::try_from(payload.len()).unwrap().to_le_bytes();
        [&len[..3], &[seq], payload].concat()
    }

    /// Leaves a query unanswered, in place of an error number.
    const MUTE: u16 = 0;

    /// Error numbers by the start of the query they answer.
    type Refusals = &'static [(&'static str, u16)];

    /// A connection to a tiny server that answers OK to every query, except 1146 to `FAIL` and
    /// `LEAVE`, and the queries it received, in order. After `LEAVE` it hangs up on the next one.
    async fn recorded() -> (Guarded, Arc<Mutex<Vec<String>>>) {
        fake_server(&[("FAIL", 1146), ("LEAVE", 1146)], false).await
    }

    /// A connection to a tiny server that answers OK, except where `refusals` says, and the
    /// queries it received, in order; refused ones only when `keep_refused`. After `LEAVE` it
    /// hangs up on the next one. A look in information_schema gets the count 0, and a read of
    /// `explain_json_format_version` the value 0.
    async fn fake_server(
        refusals: Refusals,
        keep_refused: bool,
    ) -> (Guarded, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        async fn read(socket: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
            let mut head = [0; 4];
            socket.read_exact(&mut head).await.ok()?;
            let len = u32::from_le_bytes([head[0], head[1], head[2], 0]);
            let mut body = vec![0; usize::try_from(len).ok()?];
            socket.read_exact(&mut body).await.ok()?;
            Some(body)
        }
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let queries = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&queries);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Protocol 4.1, transactions, secure connection and auth plugins; autocommit is on.
            let hello = [
                b"\x0a8.0.36\0\x01\0\0\0abcdefgh\0".as_slice(),
                b"\x00\xa2\x2d\x02\0\x08\0\x15",
                &[0; 10],
                b"ijklmnopqrst\0mysql_native_password\0",
            ]
            .concat();
            let ok = packet(2, b"\0\0\0\x02\0\0\0");
            socket.write_all(&packet(0, &hello)).await.unwrap();
            read(&mut socket).await.unwrap();
            socket.write_all(&ok).await.unwrap();
            let mut leaving = false;
            while let Some(command) = read(&mut socket).await {
                let Some(sql) = command.strip_prefix(b"\x03") else {
                    return;
                };
                let sql = String::from_utf8(sql.to_vec()).unwrap();
                if leaving {
                    return;
                }
                leaving = sql == "LEAVE";
                let refused = refusals.iter().find(|(start, _)| sql.starts_with(start));
                if refused.is_some_and(|(_, code)| *code == MUTE) {
                    continue;
                }
                let answer = match refused {
                    Some((_, code)) => {
                        let number = code.to_le_bytes();
                        let error = [b"\xff".as_slice(), &number, b"#42S02no such table"];
                        packet(1, &error.concat())
                    }
                    None if sql.contains("information_schema")
                        || sql.contains("@@session.expl") =>
                    {
                        [
                            packet(1, b"\x01"),
                            packet(2, b"\x03def\0\0\0\x01n\0\x0c\x2d\0\x04\0\0\0\xfd\0\0\0\0\0"),
                            packet(3, b"\xfe\0\0\x02\0"),
                            packet(4, b"\x010"),
                            packet(5, b"\xfe\0\0\x02\0"),
                        ]
                        .concat()
                    }
                    None => packet(1, b"\0\0\0\x02\0\0\0"),
                };
                if keep_refused || refused.is_none() {
                    lock(&seen).push(sql);
                }
                socket.write_all(&answer).await.unwrap();
            }
        });
        let opts = OptsBuilder::default()
            .ip_or_hostname("127.0.0.1")
            .tcp_port(port)
            .prefer_socket(false)
            .max_allowed_packet(Some(1 << 20))
            .wait_timeout(Some(60));
        let conn = Conn::new(Opts::from(opts)).await.unwrap();
        (Guarded::new(conn), queries)
    }

    /// As `recorded`, its last answer an error, so only a probe can tell its transaction state.
    async fn recorded_after_an_error() -> (Guarded, Arc<Mutex<Vec<String>>>) {
        let (mut conn, queries) = recorded().await;
        assert!(conn.conn().unwrap().query_drop("FAIL").await.is_err());
        (conn, queries)
    }

    /// Statement 1 runs, and the test receives its KILLs in place of the killer thread, so a
    /// KILL stays in flight until the test drops or answers its job.
    fn held_kills() -> (
        Arc<MysqlCancel>,
        tokio::sync::mpsc::UnboundedReceiver<KillJob>,
    ) {
        let cancel = Arc::new(MysqlCancel::new(closed_door()));
        let (jobs, rx) = tokio::sync::mpsc::unbounded_channel::<KillJob>();
        assert!(cancel.killer.set(Ok(jobs)).is_ok());
        lock(&cancel.target).running = Some(1);
        (cancel, rx)
    }

    /// A drain that ends as `ended` just as a cancel sends its KILL.
    fn ends_as_a_kill_leaves(
        conn: Guarded,
        cancel: &Arc<MysqlCancel>,
        ended: mysql_async::Result<u32>,
    ) -> Drain {
        let cancel = Arc::clone(cancel);
        Drain::uncounted(Box::pin(async move {
            cancel.stop(1, Stop::Cancelled);
            (conn, ended)
        }))
    }

    /// A stream whose result was read to its last drain.
    fn draining_stream(shared: &Shared, cancel: &Arc<MysqlCancel>, drain: Drain) -> MysqlStream {
        MysqlStream {
            shared: Arc::clone(shared),
            held: Some(Held::Draining(drain)),
            columns: Arc::from(Vec::new()),
            kinds: Vec::new(),
            builder: BatchBuilder::new(0),
            delivered: 0,
            limits: Limits::default(),
            peeked: None,
            door: closed_door(),
            cancel: Arc::clone(cancel),
            g: 1,
            done: None,
            finished: true,
            unread: false,
            drain_by: None,
            ending: None,
        }
    }

    /// The error the stream's next event is; `None` when it is not one.
    async fn next_error(stream: &mut MysqlStream) -> Option<ExecuteError> {
        MysqlDriver::next_event(stream).await.err()
    }

    /// Long enough for a loopback round trip, so a statement sent too early is seen, and for
    /// `SPENT` to pass.
    const HOLD: Duration = Duration::from_millis(700);

    /// A settle budget that runs out during `HOLD`, yet outlasts a stalled machine's first poll.
    const SPENT: Duration = Duration::from_millis(500);

    /// Polls `work` while its KILL is held, checks that it sent nothing, then lets that KILL and
    /// any later one finish and returns what `work` answers.
    async fn waits_for_the_kill<T>(
        label: &str,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<KillJob>,
        queries: &Mutex<Vec<String>>,
        work: impl Future<Output = T>,
    ) -> T {
        let mut work = std::pin::pin!(work);
        let early = tokio::time::timeout(HOLD, work.as_mut()).await.is_ok();
        let sent = lock(queries).clone();
        assert!(
            sent.is_empty(),
            "{label}: {sent:?} sent while a KILL was in flight"
        );
        assert!(!early, "{label}: ended while a KILL was in flight");
        let (_, done) = rx.try_recv().expect("no KILL was sent");
        done.send(()).unwrap();
        let later = async {
            while let Some((_, done)) = rx.recv().await {
                let _ = done.send(());
            }
            std::future::pending().await
        };
        let later = std::pin::pin!(later);
        let answer = futures_util::future::select(work, later);
        match tokio::time::timeout(DRAIN_CAP * 2, answer).await {
            Ok(Either::Left((out, _)) | Either::Right((out, _))) => out,
            Err(_) => panic!("{label}: hung after its KILL finished"),
        }
    }

    // A KILL still being sent when its statement ends would land on the next thing the
    // connection runs, so Dbento's own statements wait for it too.
    #[tokio::test]
    async fn a_settles_own_statements_wait_for_a_kill_in_flight() {
        for own in [
            "ROLLBACK",
            "SET SESSION explain_json_format_version = 2",
            "DO 0",
        ] {
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let drain = ends_as_a_kill_leaves(conn, &cancel, Ok(0));
            let shared = slot(Held::Draining(drain));
            {
                let mut slot = lock(&shared);
                slot.read_only = own != "DO 0";
                slot.owed = (own == "ROLLBACK").then_some(Owed::Rollback);
                slot.owed_json_version = own.starts_with("SET").then_some(2);
            }
            let door = closed_door();
            let settled =
                waits_for_the_kill(own, &mut rx, &queries, settle(&shared, &door, &cancel)).await;
            assert!(settled.is_ok(), "{own}: {settled:?}");
            assert_eq!(*lock(&queries), [own]);
            assert!(matches!(lock(&shared).held, Some(Held::Idle(_))), "{own}");
        }
    }

    #[tokio::test]
    async fn a_streams_own_statements_wait_for_a_kill_in_flight() {
        for own in ["ROLLBACK", "DO 0"] {
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let shared = at_rest();
            lock(&shared).read_only = own == "ROLLBACK";
            lock(&shared).owed = (own == "ROLLBACK").then_some(Owed::Rollback);
            let drain = ends_as_a_kill_leaves(conn, &cancel, Err(server_error(1146)));
            let mut stream = draining_stream(&shared, &cancel, drain);
            let read = next_error(&mut stream);
            let ended = waits_for_the_kill(own, &mut rx, &queries, read).await;
            assert!(
                matches!(ended, Some(ExecuteError::Database { ref code, .. }) if code == "1146"),
                "{own}: {ended:?}"
            );
            assert_eq!(*lock(&queries), [own]);
        }
    }

    // `failed` ends every execute that errors, and shares its helpers with one that succeeds.
    #[tokio::test]
    async fn a_failed_executes_own_statements_wait_for_a_kill_in_flight() {
        for own in ["ROLLBACK", "DO 0"] {
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let shared = at_rest();
            lock(&shared).read_only = own == "ROLLBACK";
            lock(&shared).owed = (own == "ROLLBACK").then_some(Owed::Rollback);
            cancel.stop(1, Stop::Cancelled);
            let (door, error) = (closed_door(), server_error(1146));
            let ending = failed(&shared, &door, &cancel, 1, conn, &error);
            let ended = waits_for_the_kill(own, &mut rx, &queries, ending).await;
            assert!(
                matches!(ended, ExecuteError::Database { ref code, .. } if code == "1146"),
                "{own}: {ended:?}"
            );
            assert_eq!(*lock(&queries), [own]);
        }
    }

    // The wait for a KILL is not the drain's, so it does not cost a healthy session when the
    // drain's budget runs out in it, even when the caller cuts the settle meanwhile.
    #[tokio::test]
    async fn a_settle_with_its_budget_spent_still_waits_for_a_kill_in_flight() {
        for (own, cut) in [
            ("ROLLBACK", false),
            ("ROLLBACK", true),
            ("DO 0", false),
            ("DO 0", true),
        ] {
            let label = format!("{own}, cut {cut}");
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let drain = ends_as_a_kill_leaves(conn, &cancel, Ok(0));
            let shared = slot(Held::Draining(drain));
            {
                let mut slot = lock(&shared);
                slot.settle_budget = Some(SPENT);
                slot.read_only = own == "ROLLBACK";
                slot.owed = (own == "ROLLBACK").then_some(Owed::Rollback);
            }
            let door = closed_door();
            if cut {
                let first = tokio::time::timeout(HOLD, settle(&shared, &door, &cancel)).await;
                assert!(first.is_err(), "{label}: {first:?}");
            }
            let settled =
                waits_for_the_kill(&label, &mut rx, &queries, settle(&shared, &door, &cancel))
                    .await;
            assert!(settled.is_ok(), "{label}: {settled:?}");
            assert_eq!(*lock(&queries), [own], "{label}");
            assert!(matches!(lock(&shared).held, Some(Held::Idle(_))), "{label}");
        }
    }

    // The statement had already ended when its caller was dropped, so a second call answers how
    // it ended, not the stop that came too late for it.
    #[tokio::test]
    async fn a_stream_cut_while_it_waits_for_a_kill_ends_as_it_had() {
        for (ended, expected) in [
            (Err(server_error(1146)), "1146"),
            (Err(server_error(1317)), "cancelled"),
            (Ok(0), "cancelled"),
        ] {
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let shared = at_rest();
            lock(&shared).owed = Some(Owed::Rollback);
            let drain = ends_as_a_kill_leaves(conn, &cancel, ended);
            let mut stream = draining_stream(&shared, &cancel, drain);
            let cut = tokio::time::timeout(HOLD, next_error(&mut stream)).await;
            assert!(cut.is_err(), "{expected}: {cut:?}");
            let read = next_error(&mut stream);
            let answer = waits_for_the_kill(expected, &mut rx, &queries, read).await;
            let answer = match answer {
                Some(ExecuteError::Database { code, .. }) => code,
                Some(ExecuteError::Cancelled) => "cancelled".to_owned(),
                other => format!("{other:?}"),
            };
            assert_eq!(answer, expected);
            drop(stream);
            assert_eq!(*lock(&queries), ["ROLLBACK"]);
            let slot = lock(&shared);
            assert!(slot.unreported.is_none(), "{:?}", slot.unreported);
            assert!(matches!(slot.held, Some(Held::Idle(_))), "{expected}");
        }
    }

    #[tokio::test]
    async fn a_stream_dropped_while_it_waits_for_a_kill_leaves_its_error_for_one_settle() {
        for earlier in [false, true] {
            let (conn, queries) = recorded_after_an_error().await;
            let (cancel, mut rx) = held_kills();
            let shared = at_rest();
            lock(&shared).owed = Some(Owed::Rollback);
            lock(&shared).unreported = earlier.then_some(ExecuteError::Timeout);
            let drain = ends_as_a_kill_leaves(conn, &cancel, Err(server_error(1146)));
            let mut stream = draining_stream(&shared, &cancel, drain);
            let cut = tokio::time::timeout(HOLD, next_error(&mut stream)).await;
            assert!(cut.is_err(), "{cut:?}");
            drop(stream);
            let door = closed_door();
            let settling = settle(&shared, &door, &cancel);
            let settled = waits_for_the_kill("drop", &mut rx, &queries, settling).await;
            assert!(settled.is_ok(), "{settled:?}");
            let left = lock(&shared).unreported.take();
            match earlier {
                true => assert!(matches!(left, Some(ExecuteError::Timeout)), "{left:?}"),
                false => assert!(
                    matches!(left, Some(ExecuteError::Database { ref code, .. }) if code == "1146"),
                    "{left:?}"
                ),
            }
            let again = settle(&shared, &door, &cancel).await;
            assert!(again.is_ok(), "{again:?}");
            assert!(lock(&shared).unreported.is_none());
        }
    }

    // The stop was the stream's answer already, so the interruption it caused is not news.
    #[tokio::test]
    async fn a_stop_the_stream_reported_is_not_left_for_the_next_settle() {
        let (conn, _queries) = recorded().await;
        let (cancel, mut rx) = held_kills();
        let shared = at_rest();
        let drain = Drain::uncounted(Box::pin(async { (conn, Err(server_error(1317))) }));
        let mut stream = draining_stream(&shared, &cancel, drain);
        cancel.stop(1, Stop::Cancelled);
        let told = next_error(&mut stream).await;
        assert!(matches!(told, Some(ExecuteError::Cancelled)), "{told:?}");
        drop(stream);
        rx.try_recv().unwrap().1.send(()).unwrap();
        let settled = settle(&shared, &closed_door(), &cancel).await;
        assert!(settled.is_ok(), "{settled:?}");
        let left = lock(&shared).unreported.take();
        assert!(left.is_none(), "{left:?}");
    }

    const CLEAN: Refusals = &[];
    /// As after a deadlock: the first answer is an error, the second decides.
    const DOOMED: Refusals = &[("XA END", 1399)];
    const NOTHING_OPEN: Refusals = &[("XA END", 1399), ("XA ROLLBACK", 1397)];
    const OTHER_WORK: Refusals = &[("XA END", 1399), ("XA ROLLBACK", 1400)];
    /// The clean-up of a lock never taken is refused too.
    const UNCLEANED: Refusals = &[("XA END", 1399), ("XA ROLLBACK", 1400), ("ROLLBACK", 1399)];
    /// XA END was interrupted, so the lock is still active.
    const ACTIVE: Refusals = &[("XA END", 1317), ("XA ROLLBACK", 1399)];
    const ENDING: [&str; 2] = ["XA END 'k'", "XA ROLLBACK 'k'"];

    fn owe_lock(shared: &Shared, taken: bool) {
        let mut slot = lock(shared);
        slot.read_only = true;
        let id = LockId("k".to_owned());
        slot.owed = Some(Owed::Lock { id, taken });
    }

    fn said(e: Option<&ExecuteError>) -> String {
        match e {
            None => "ok".to_owned(),
            Some(ExecuteError::Database { code, .. }) => code.clone(),
            Some(ExecuteError::ReadOnlyEscaped) => "escaped".to_owned(),
            Some(ExecuteError::SessionClosed) => "closed".to_owned(),
            Some(other) => format!("{other:?}"),
        }
    }

    fn kept(shared: &Shared) -> bool {
        matches!(lock(shared).held, Some(Held::Idle(_)))
    }

    #[test]
    fn the_rollbacks_answer_decides_how_a_lock_ended() {
        for taken in [false, true] {
            assert_eq!(lock_end(Ok(()), taken), LockEnd::Clean);
            for answer in [Some(1399), Some(1317), Some(1064), None] {
                assert_eq!(lock_end(Err(answer), taken), LockEnd::Lost, "{answer:?}");
            }
        }
        for code in [1397, 1400] {
            assert_eq!(lock_end(Err(Some(code)), true), LockEnd::Escaped);
            assert_eq!(lock_end(Err(Some(code)), false), LockEnd::NotHeld);
        }
    }

    #[tokio::test]
    async fn every_path_ends_a_lock_by_the_rollbacks_answer() {
        for (refusals, quiet, failing, keeps) in [
            (CLEAN, "ok", "1146", true),
            (DOOMED, "ok", "1146", true),
            (NOTHING_OPEN, "escaped", "escaped", false),
            (OTHER_WORK, "escaped", "escaped", false),
            (ACTIVE, "closed", "1146", false),
        ] {
            for path in ["settle", "stream", "read", "failed"] {
                let label = format!("{path} {refusals:?}");
                let (conn, queries) = fake_server(refusals, true).await;
                let (cancel, _kills) = held_kills();
                let shared = at_rest();
                lock(&shared).held = None;
                owe_lock(&shared, true);
                let (door, error) = (closed_door(), server_error(1146));
                let told = match path {
                    "settle" => {
                        lock(&shared).held = Some(Held::Idle(conn));
                        settle(&shared, &door, &cancel).await.err()
                    }
                    "stream" => {
                        let drain = Drain::uncounted(Box::pin(async move { (conn, Err(error)) }));
                        let mut stream = draining_stream(&shared, &cancel, drain);
                        next_error(&mut stream).await
                    }
                    // A result read to its end, with no stop, whose ending alone can fail.
                    "read" => {
                        let drain = Drain::uncounted(Box::pin(async move { (conn, Ok(0)) }));
                        let mut stream = draining_stream(&shared, &cancel, drain);
                        next_error(&mut stream).await
                    }
                    _ => Some(failed(&shared, &door, &cancel, 1, conn, &error).await),
                };
                let want = match path {
                    "settle" | "read" => quiet,
                    _ => failing,
                };
                assert_eq!(said(told.as_ref()), want, "{label}");
                assert_eq!(kept(&shared), keeps, "{label}");
                assert_eq!(*lock(&queries), ENDING, "{label}");
                // Told once; what comes next finds a closed session.
                let next = settle(&shared, &door, &cancel).await.err();
                let after = if keeps { "ok" } else { "closed" };
                assert_eq!(said(next.as_ref()), after, "{label}");
            }
        }
    }

    // The ending waits for a KILL in flight. A caller cut there asks again or lets the next
    // settle finish the ending, and neither the error nor the stop hides an escape.
    #[tokio::test]
    async fn an_ending_cut_mid_await_still_tells_the_escape() {
        for dropped in [false, true] {
            for ended in [Err(server_error(1146)), Ok(0)] {
                let label = format!("dropped {dropped}, {ended:?}");
                let (conn, queries) = fake_server(NOTHING_OPEN, true).await;
                let (cancel, mut rx) = held_kills();
                let shared = at_rest();
                owe_lock(&shared, true);
                lock(&shared).unreported = Some(ExecuteError::Timeout);
                let drain = ends_as_a_kill_leaves(conn, &cancel, ended);
                let mut stream = draining_stream(&shared, &cancel, drain);
                let cut = tokio::time::timeout(HOLD, next_error(&mut stream)).await;
                assert!(cut.is_err(), "{label}: {cut:?}");
                let door = closed_door();
                let told = if dropped {
                    drop(stream);
                    let settling = settle(&shared, &door, &cancel);
                    waits_for_the_kill(&label, &mut rx, &queries, settling)
                        .await
                        .err()
                } else {
                    let read = next_error(&mut stream);
                    waits_for_the_kill(&label, &mut rx, &queries, read).await
                };
                assert_eq!(said(told.as_ref()), "escaped", "{label}");
                assert_eq!(*lock(&queries), ENDING, "{label}");
            }
        }
    }

    #[tokio::test]
    async fn a_lock_never_taken_is_cleaned_up_and_the_statements_error_stands() {
        for (refusals, sent, keeps) in [
            (CLEAN, 2, true),
            (NOTHING_OPEN, 3, true),
            (OTHER_WORK, 3, true),
            (UNCLEANED, 3, false),
            (ACTIVE, 2, false),
        ] {
            let (conn, queries) = fake_server(refusals, true).await;
            let (cancel, _kills) = held_kills();
            let shared = at_rest();
            lock(&shared).held = None;
            owe_lock(&shared, false);
            let (door, error) = (closed_door(), server_error(1235));
            let told = failed(&shared, &door, &cancel, 1, conn, &error).await;
            assert_eq!(said(Some(&told)), "1235", "{refusals:?}");
            assert_eq!(kept(&shared), keeps, "{refusals:?}");
            let all = [ENDING[0], ENDING[1], "ROLLBACK"];
            assert_eq!(*lock(&queries), all[..sent], "{refusals:?}");
        }
    }

    #[tokio::test]
    async fn an_ending_past_the_cap_severs_and_answers_session_closed() {
        let door = closed_door();
        let stalled: ChoreFut = Box::pin(std::future::pending());
        let cut: ChoreFut = Box::pin(async { (Guarded(None), None) });
        for (label, fut) in [("settle cap", stalled), ("inner cap", cut)] {
            let cancel = MysqlCancel::new(Arc::clone(&door));
            let shared = slot(Held::Housekeeping(Chore::Unlock { taken: true }, fut));
            lock(&shared).settle_budget = Some(Duration::ZERO);
            let settled = settle(&shared, &door, &cancel).await;
            assert_eq!(said(settled.err().as_ref()), "closed", "{label}");
            assert!(lock(&shared).held.is_none(), "{label}");
        }
    }

    // The server never answers the ending, so only its own cap ends it. Paused time skips the wait.
    #[tokio::test]
    async fn a_streams_or_failed_ending_past_its_cap_severs() {
        for (path, want) in [("stream", "1146"), ("read", "closed"), ("failed", "1146")] {
            let (conn, _) = fake_server(&[("XA END", MUTE)], true).await;
            let (cancel, _kills) = held_kills();
            let shared = at_rest();
            lock(&shared).held = None;
            owe_lock(&shared, true);
            let (door, error) = (closed_door(), server_error(1146));
            tokio::time::pause();
            let told = if path == "failed" {
                Some(failed(&shared, &door, &cancel, 1, conn, &error).await)
            } else {
                let ended = if path == "read" { Ok(0) } else { Err(error) };
                let drain = Drain::uncounted(Box::pin(async move { (conn, ended) }));
                let mut stream = draining_stream(&shared, &cancel, drain);
                next_error(&mut stream).await
            };
            tokio::time::resume();
            assert_eq!(said(told.as_ref()), want, "{path}");
            assert!(lock(&shared).held.is_none(), "{path}");
        }
    }

    /// The verbs of `queries`, without the lock's random id.
    fn verbs(queries: &Mutex<Vec<String>>) -> Vec<String> {
        lock(queries)
            .iter()
            .map(|q| match q.split_once('\'') {
                Some((verb, _)) => verb.trim_end().to_owned(),
                None => q.clone(),
            })
            .collect()
    }

    const TAKE: &str = "SET SESSION transaction_read_only = 1, SESSION autocommit = 1; XA START";

    /// Runs `DO 1`, whose result has no columns, on a read-only driver under the lock.
    async fn execute_do(driver: &mut MysqlDriver) -> Option<ExecuteError> {
        let mut script = driver.start("DO 1", true);
        script.current = Some("DO 1".to_owned());
        MysqlDriver::execute(&mut script, Limits::default())
            .await
            .err()
    }

    #[tokio::test]
    async fn a_result_without_columns_ends_its_lock_by_the_rollbacks_answer() {
        for (refusals, want, keeps) in [
            (CLEAN, "ok", true),
            (DOOMED, "ok", true),
            (NOTHING_OPEN, "escaped", false),
            (OTHER_WORK, "escaped", false),
            (ACTIVE, "closed", false),
        ] {
            let (conn, queries) = fake_server(refusals, true).await;
            let mut driver = owing_driver(conn);
            lock(&driver.shared).owed = None;
            let told = execute_do(&mut driver).await;
            assert_eq!(said(told.as_ref()), want, "{refusals:?}");
            assert_eq!(kept(&driver.shared), keeps, "{refusals:?}");
            assert!(lock(&driver.shared).owed.is_none(), "{refusals:?}");
            let sent = [TAKE, "DO 1", "XA END", "XA ROLLBACK"];
            assert_eq!(verbs(&queries), sent, "{refusals:?}");
        }
    }

    #[tokio::test]
    async fn a_statement_whose_lock_was_refused_is_never_sent() {
        let refused: Refusals = &[("SET", 1235), ("XA END", 1399), ("XA ROLLBACK", 1397)];
        let (conn, queries) = fake_server(refused, true).await;
        let mut driver = owing_driver(conn);
        lock(&driver.shared).owed = None;
        let told = execute_do(&mut driver).await;
        assert!(
            matches!(&told, Some(ExecuteError::Unsupported { reason }) if reason.contains("1235")),
            "{told:?}"
        );
        assert!(kept(&driver.shared));
        assert_eq!(verbs(&queries), [TAKE, "XA END", "XA ROLLBACK", "ROLLBACK"]);
    }

    // Each path judges the statement's 1399 before it takes what the lock owes.
    #[tokio::test]
    async fn every_path_calls_a_1399_under_its_lock_a_read_only_violation() {
        for path in ["settle", "stream", "failed"] {
            let (conn, _) = fake_server(CLEAN, true).await;
            let (cancel, _kills) = held_kills();
            let shared = at_rest();
            lock(&shared).held = None;
            owe_lock(&shared, true);
            let (door, error) = (closed_door(), server_error(1399));
            let told = if path == "failed" {
                Some(failed(&shared, &door, &cancel, 1, conn, &error).await)
            } else {
                let drain = Drain::uncounted(Box::pin(async move { (conn, Err(error)) }));
                if path == "stream" {
                    next_error(&mut draining_stream(&shared, &cancel, drain)).await
                } else {
                    lock(&shared).held = Some(Held::Draining(drain));
                    settle(&shared, &door, &cancel).await.unwrap();
                    lock(&shared).unreported.take()
                }
            };
            assert_eq!(refusal(told.as_ref()), Some(true), "{path}: {told:?}");
        }
    }

    #[test]
    fn an_escape_outranks_the_statements_stop() {
        for stop in [ExecuteError::Timeout, ExecuteError::Cancelled] {
            let e = stop_or(Err(stop), ExecuteError::ReadOnlyEscaped);
            assert_eq!(said(Some(&e)), "escaped");
        }
    }

    #[tokio::test]
    async fn the_lock_ends_before_an_explains_version_is_restored() {
        let (conn, queries) = fake_server(CLEAN, true).await;
        let (cancel, _kills) = held_kills();
        let shared = slot(Held::Idle(conn));
        owe_lock(&shared, true);
        lock(&shared).owed_json_version = Some(2);
        let settled = settle(&shared, &closed_door(), &cancel).await;
        assert!(settled.is_ok(), "{settled:?}");
        let restore = "SET SESSION explain_json_format_version = 2";
        assert_eq!(*lock(&queries), [ENDING[0], ENDING[1], restore]);
    }

    /// A read-only driver on `conn` whose last statement still owes the end of its lock.
    fn owing_driver(conn: Guarded) -> MysqlDriver {
        let shared = slot(Held::Idle(conn));
        owe_lock(&shared, true);
        let door = closed_door();
        MysqlDriver {
            shared,
            server: server(Flavor::Mariadb, (11, 4, 13)),
            cancel: Arc::new(MysqlCancel::new(Arc::clone(&door))),
            door,
            settings_changed: Arc::default(),
            net_write_raised: Arc::default(),
            tables_locked: Arc::default(),
            next_txn_pending: Arc::default(),
            timeout: None,
            read_only: true,
            fold_names: false,
            opened_on: None,
            last_warnings: 0,
            looks: None,
            fence: Fence::Lock,
        }
    }

    /// A driver of `flavor` on `conn` whose session may write and owes nothing.
    fn writing_driver(conn: Guarded, flavor: Flavor) -> MysqlDriver {
        let mut driver = owing_driver(conn);
        {
            let mut slot = lock(&driver.shared);
            slot.owed = None;
            slot.read_only = false;
        }
        driver.read_only = false;
        driver.fence = Fence::Transaction;
        driver.server = server(flavor, (11, 4, 13));
        driver
    }

    async fn execute_text(driver: &mut MysqlDriver, sql: &str) -> Option<ExecuteError> {
        let mut script = driver.start(sql, driver.read_only);
        script.current = Some(sql.to_owned());
        tokio::time::timeout(
            Duration::from_secs(20),
            MysqlDriver::execute(&mut script, Limits::default()),
        )
        .await
        .expect("the statement answers")
        .err()
    }

    /// The number of a database error and whether it proves that nothing ran.
    fn proof(e: Option<&ExecuteError>) -> Option<(&str, bool)> {
        let Some(ExecuteError::Database {
            code,
            saved_nothing,
            ..
        }) = e
        else {
            return None;
        };
        Some((code, *saved_nothing))
    }

    /// Whether a read-only refusal proves that nothing was saved; None for any other error.
    fn refusal(e: Option<&ExecuteError>) -> Option<bool> {
        let Some(ExecuteError::ReadOnlyViolation { saved_nothing, .. }) = e else {
            return None;
        };
        Some(*saved_nothing)
    }

    /// A driver on `conn` whose session is kept read-only by `fence` and owes nothing.
    fn reading_driver(conn: Guarded, fence: Fence) -> MysqlDriver {
        let mut driver = owing_driver(conn);
        lock(&driver.shared).owed = None;
        driver.fence = fence;
        driver
    }

    /// A server without the lock leaves the doubt visible, so a plain refused write must prove
    /// itself there, while a procedure may have committed before the refusal.
    #[tokio::test]
    async fn a_write_refused_in_a_read_only_session_is_in_doubt_only_if_it_runs_other_statements() {
        const READ_ONLY: Refusals = &[("INSERT", 1792), ("CALL", 1792)];
        for (sql, proved) in [("INSERT INTO t VALUES (1)", true), ("CALL p()", false)] {
            for fence in [Fence::Transaction, Fence::Lock] {
                let (conn, _) = fake_server(READ_ONLY, true).await;
                let mut driver = reading_driver(conn, fence);
                let told = execute_text(&mut driver, sql).await;
                assert_eq!(refusal(told.as_ref()), Some(proved), "{sql}: {told:?}");
                let doubt = told.unwrap().unsure_write(Engine::Mysql, sql);
                assert_eq!(doubt.is_none(), proved, "{sql}: {doubt:?}");
            }
        }
    }

    /// On a session that may write the server can have moved to a read-only transaction by
    /// itself, after a commit, so its refusal proves nothing.
    #[tokio::test]
    async fn a_read_only_refusal_in_a_writable_session_proves_nothing() {
        let (conn, _) = fake_server(&[("INSERT", 1792)], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let told = execute_text(&mut driver, "INSERT INTO t VALUES (1)").await;
        assert_eq!(refusal(told.as_ref()), Some(false), "{told:?}");
    }

    #[tokio::test]
    async fn a_set_statement_refused_unsent_proves_that_nothing_was_saved() {
        let sql = "SET STATEMENT max_statement_time=5 FOR INSERT INTO t VALUES (1)";
        let (conn, queries) = fake_server(CLEAN, true).await;
        let mut driver = reading_driver(conn, Fence::Transaction);
        let told = execute_text(&mut driver, sql).await;
        assert_eq!(refusal(told.as_ref()), Some(true), "{told:?}");
        assert!(lock(&queries).is_empty(), "it was never sent");
    }

    /// What was asked about the failed statement.
    fn asked(queries: &Mutex<Vec<String>>) -> Vec<String> {
        let about = |q: &&String| q.starts_with("SHOW CREATE") || q.contains("information_schema");
        lock(queries).iter().filter(about).cloned().collect()
    }

    const MISSING: &str = "INSERT INTO nope VALUES (1)";

    #[tokio::test]
    async fn a_missing_table_is_asked_about_once_and_an_equal_answer_proves_it() {
        const GONE: Refusals = &[("INSERT", 1146), ("SHOW CREATE", 1146)];
        const OTHER: Refusals = &[("INSERT", 1146), ("SHOW CREATE", 1049)];
        const THERE: Refusals = &[("INSERT", 1146)];
        const DUPLICATE: Refusals = &[("INSERT", 1062)];
        for (flavor, looks) in [(Flavor::Mysql, 0), (Flavor::Mariadb, 1)] {
            for (refusals, want, shows) in [
                (GONE, ("1146", true), 1),
                (OTHER, ("1146", false), 1),
                (THERE, ("1146", false), 1),
                (DUPLICATE, ("1062", false), 0),
            ] {
                let (conn, queries) = fake_server(refusals, true).await;
                let mut driver = writing_driver(conn, flavor);
                let told = execute_text(&mut driver, MISSING).await;
                assert_eq!(proof(told.as_ref()), Some(want), "{flavor:?} {refusals:?}");
                assert!(kept(&driver.shared), "{flavor:?} {refusals:?}: closed");
                let asked = asked(&queries);
                assert_eq!(
                    asked.len(),
                    if shows == 0 { 0 } else { shows + looks },
                    "{asked:?}"
                );
                if shows > 0 {
                    assert_eq!(asked.last().unwrap(), "SHOW CREATE TABLE nope");
                }
            }
        }
    }

    // The client's character set decides which name such bytes mean, so the look could miss a view.
    #[tokio::test]
    async fn mariadb_is_asked_nothing_about_a_name_beyond_ascii() {
        const GONE: Refusals = &[("INSERT", 1146), ("SHOW CREATE", 1146)];
        for (flavor, sql, want) in [
            (Flavor::Mariadb, "INSERT INTO `水` VALUES (1)", None),
            (Flavor::Mariadb, "INSERT INTO `水`.t VALUES (1)", None),
            (
                Flavor::Mysql,
                "INSERT INTO `水` VALUES (1)",
                Some("SHOW CREATE TABLE `水`"),
            ),
        ] {
            let (conn, queries) = fake_server(GONE, true).await;
            let mut driver = writing_driver(conn, flavor);
            let told = execute_text(&mut driver, sql).await;
            let proved = Some(("1146", want.is_some()));
            assert_eq!(proof(told.as_ref()), proved, "{flavor:?} {sql}");
            let asked = asked(&queries);
            assert_eq!(asked.last().map(String::as_str), want, "{flavor:?} {sql}");
        }
    }

    #[tokio::test]
    async fn a_read_only_session_asks_nothing() {
        let refused: Refusals = &[("INSERT", 1146), ("SHOW CREATE", 1146)];
        let (conn, queries) = fake_server(refused, true).await;
        let mut driver = owing_driver(conn);
        lock(&driver.shared).owed = None;
        let told = execute_text(&mut driver, MISSING).await;
        assert_eq!(proof(told.as_ref()), Some(("1146", false)));
        assert_eq!(asked(&queries), Vec::<String>::new());
    }

    // The server hangs up on a prepare, so the question meets a dead connection.
    #[tokio::test]
    async fn a_connection_lost_during_the_question_tells_the_first_error_with_its_doubt() {
        let (conn, _) = fake_server(&[("UPDAT", 1064)], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let told = execute_text(&mut driver, "UPDAT t SET a = 1").await;
        assert_eq!(proof(told.as_ref()), Some(("1064", false)));
        assert!(!kept(&driver.shared), "the session is closed");
        assert!(lock(&driver.shared).unreported.is_none(), "told twice");
    }

    // The client library refuses to prepare `?` beside `:name`, before it sends anything.
    #[tokio::test]
    async fn a_text_the_client_cannot_prepare_keeps_the_doubt_and_the_session() {
        let (conn, _) = fake_server(&[("UPDAT", 1064)], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let told = execute_text(&mut driver, "UPDAT t SET a = ?, b = :x").await;
        assert_eq!(proof(told.as_ref()), Some(("1064", false)));
        assert!(kept(&driver.shared), "the session was closed");
    }

    #[tokio::test]
    async fn a_question_without_an_answer_ends_at_its_limit() {
        let mute: Refusals = &[("INSERT", 1146), ("SHOW CREATE", MUTE)];
        let (conn, _) = fake_server(mute, true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let started = std::time::Instant::now();
        let told = execute_text(&mut driver, MISSING).await;
        assert_eq!(proof(told.as_ref()), Some(("1146", false)));
        let took = started.elapsed();
        assert!(
            took >= QUESTION_LIMIT && took < 3 * QUESTION_LIMIT,
            "{took:?}"
        );
        assert!(lock(&driver.shared).unreported.is_none(), "told twice");
    }

    #[tokio::test]
    async fn a_question_nobody_waits_for_leaves_the_first_error_owed() {
        for earlier in [None, Some(ExecuteError::database("1644", "too late"))] {
            let joined = earlier.is_some();
            let mute: Refusals = &[("INSERT", 1146), ("SHOW CREATE", MUTE)];
            let (conn, _) = fake_server(mute, true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            lock(&driver.shared).unreported = earlier;
            let cut = tokio::time::timeout(
                Duration::from_millis(500),
                execute_text(&mut driver, MISSING),
            )
            .await;
            assert!(cut.is_err(), "answered early: {cut:?}");
            // The connection went with the call, so a settle only finds the session closed.
            for _ in 0..2 {
                let settled = Driver::settle(&mut driver).await;
                assert!(
                    matches!(settled, Err(ExecuteError::SessionClosed)),
                    "{settled:?}"
                );
            }
            let later_lost = driver.later_lost();
            let owed = Driver::close(driver).await.err();
            assert!(!later_lost.load(Ordering::SeqCst), "no later answer is due");
            assert_eq!(proof(owed.as_ref()), Some(("1146", false)));
            let text = owed.unwrap().to_string();
            let both = text.contains("an earlier statement failed: too late");
            assert_eq!(both, joined, "{text}");
        }
    }

    #[tokio::test]
    async fn a_question_puts_an_earlier_unread_error_back() {
        let gone: Refusals = &[("INSERT", 1146), ("SHOW CREATE", 1146)];
        let (conn, _) = fake_server(gone, true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        lock(&driver.shared).unreported = Some(ExecuteError::database("1644", "too late"));
        let told = execute_text(&mut driver, MISSING).await;
        assert_eq!(proof(told.as_ref()), Some(("1146", true)));
        let owed = lock(&driver.shared).unreported.take();
        assert_eq!(proof(owed.as_ref()), Some(("1644", false)));
    }

    #[tokio::test]
    async fn dbentos_own_next_request_tells_the_escape() {
        for request in ["settle", "close", "catalog", "explain"] {
            let (conn, _) = fake_server(NOTHING_OPEN, true).await;
            let mut driver = owing_driver(conn);
            lock(&driver.shared).unreported = Some(ExecuteError::Timeout);
            let told = match request {
                "settle" => Driver::settle(&mut driver).await.err(),
                "close" => Driver::close(driver).await.err(),
                "explain" => driver.prepare_explain().await.err(),
                _ => match driver.catalog("SELECT 1").await {
                    Err(IntrospectError::Execute(e)) => Some(e),
                    Err(other) => panic!("{other:?}"),
                    Ok(_) => None,
                },
            };
            assert_eq!(said(told.as_ref()), "escaped", "{request}");
        }
    }

    #[tokio::test]
    async fn a_read_only_explain_runs_inside_the_fence() {
        let set = "SET SESSION transaction_read_only = 1";
        for (fence, open, close) in [
            (
                Fence::Lock,
                format!("{set}, SESSION autocommit = 1; XA START"),
                &["XA END", "XA ROLLBACK"][..],
            ),
            (
                Fence::Transaction,
                format!("{set}; START TRANSACTION READ ONLY"),
                &["ROLLBACK"][..],
            ),
        ] {
            let (conn, queries) = fake_server(CLEAN, true).await;
            let mut driver = owing_driver(conn);
            lock(&driver.shared).owed = None;
            driver.fence = fence;
            // The fake server prints no plan, which is the EXPLAIN's own error.
            let told = driver.explain("EXPLAIN SELECT 1", false).await.err();
            assert!(
                matches!(&told, Some(ExecuteError::Unsupported { reason }) if reason.contains("no plan")),
                "{fence:?}: {told:?}"
            );
            let sent = lock(&queries).clone();
            let want: Vec<&str> = [open.as_str(), "EXPLAIN SELECT 1"]
                .into_iter()
                .chain(close.iter().copied())
                .collect();
            assert_eq!(sent.len(), want.len(), "{fence:?}: {sent:?}");
            for (sent, want) in sent.iter().zip(want) {
                assert!(sent.starts_with(want), "{fence:?}: {sent} is not {want}");
            }
        }
    }

    #[tokio::test]
    async fn an_explain_dropped_while_it_cleans_up_keeps_an_earlier_refusal() {
        const RESTORE: &str = "SET SESSION explain_json_format_version = 0";
        for (refusals, read_only, want) in [
            (&[(RESTORE, MUTE)] as Refusals, false, "doomed"),
            // The fence's end fails first, so both are owed.
            (
                &[("ROLLBACK", 1146), (RESTORE, MUTE)],
                true,
                "an earlier statement failed: doomed (3819); no such table",
            ),
        ] {
            let (conn, queries) = fake_server(refusals, true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            driver.read_only = read_only;
            lock(&driver.shared).unreported = Some(ExecuteError::database("3819", "doomed"));
            let explain = driver.explain("EXPLAIN SELECT 1", true);
            let cut = tokio::time::timeout(Duration::from_millis(500), explain).await;
            assert!(cut.is_err(), "the restore answered: {cut:?}");
            let sent = lock(&queries).clone();
            assert!(sent.iter().any(|q| q == "EXPLAIN SELECT 1"), "{sent:?}");
            let owed = lock(&driver.shared).unreported.take();
            let Some(ExecuteError::Database { message, .. }) = owed else {
                panic!("the refusal is lost: {owed:?}");
            };
            assert_eq!(message, want);
        }
    }

    #[tokio::test]
    async fn an_escape_outranks_the_explains_own_error() {
        const REFUSED_TOO: Refusals = &[("EXPLAIN", 1064), ("XA END", 1399), ("XA ROLLBACK", 1397)];
        for refusals in [NOTHING_OPEN, REFUSED_TOO] {
            let (conn, _) = fake_server(refusals, true).await;
            let mut driver = owing_driver(conn);
            lock(&driver.shared).owed = None;
            let told = driver.explain("EXPLAIN SELECT 1", false).await.err();
            assert_eq!(said(told.as_ref()), "escaped", "{refusals:?}");
        }
    }

    #[tokio::test]
    async fn an_explain_without_its_lock_is_not_sent() {
        let (conn, queries) = fake_server(&[("SET SESSION", 1235)], true).await;
        let mut driver = owing_driver(conn);
        lock(&driver.shared).owed = None;
        let told = driver.explain("EXPLAIN SELECT 1", false).await.err();
        assert!(
            matches!(&told, Some(ExecuteError::Unsupported { reason }) if reason.contains("reconnect")),
            "{told:?}"
        );
        assert!(!lock(&queries).iter().any(|q| q.starts_with("EXPLAIN")));
    }

    #[tokio::test]
    async fn an_explain_the_lock_keeps_out_is_a_read_only_violation() {
        let (conn, _) = fake_server(&[("EXPLAIN", 1399)], true).await;
        let mut driver = owing_driver(conn);
        lock(&driver.shared).owed = None;
        let told = driver.explain("EXPLAIN SELECT 1", false).await.err();
        assert!(
            matches!(told, Some(ExecuteError::ReadOnlyViolation { .. })),
            "{told:?}"
        );
        assert!(kept(&driver.shared), "the lock ended clean");
    }

    #[test]
    fn a_lock_id_is_fresh_hex_and_never_shown() {
        let (a, b) = (LockId::new().unwrap(), LockId::new().unwrap());
        assert_ne!(a.0, b.0);
        assert_eq!(a.0.len(), 32, "{}", a.0);
        let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
        assert!(a.0.chars().all(hex), "{}", a.0);
        assert!(!format!("{a:?}").contains(&a.0), "Debug shows the id");
        let k = LockId("k".to_owned());
        let texts = [k.start(), k.end(), k.rollback()];
        assert_eq!(texts, ["XA START 'k'", "XA END 'k'", "XA ROLLBACK 'k'"]);
    }

    #[test]
    fn only_a_server_that_holds_a_commit_back_offers_the_lock() {
        assert_eq!(fence_of([Ok(()), Err(1399), Ok(()), Ok(())]), Fence::Lock);
        for answers in [
            // Galera, a server that lets the COMMIT through, and endings that are not clean.
            [Err(1235), Ok(()), Err(1399), Err(1397)],
            [Ok(()), Ok(()), Err(1399), Err(1397)],
            [Ok(()), Err(1064), Ok(()), Ok(())],
            [Ok(()), Err(1399), Err(1399), Ok(())],
            [Ok(()), Err(1399), Ok(()), Err(1399)],
        ] {
            assert_eq!(fence_of(answers), Fence::Transaction, "{answers:?}");
        }
    }

    #[tokio::test]
    async fn a_probe_that_finds_no_lock_leaves_no_transaction_or_fails() {
        let cases: [(Refusals, Option<Fence>); 4] = [
            (&[("COMMIT", 1399)], Some(Fence::Lock)),
            (&[("XA", 1235)], Some(Fence::Transaction)),
            (&[], Some(Fence::Transaction)),
            (&[("XA", 1235), ("ROLLBACK", 1399)], None),
        ];
        for (refusals, want) in cases {
            let (mut conn, queries) = fake_server(refusals, true).await;
            let got = probe_fence(conn.conn().unwrap()).await.ok();
            assert_eq!(got, want, "{refusals:?}");
            let sent = lock(&queries).clone();
            let verbs: Vec<&str> = sent
                .iter()
                .map(|q| q.split(" '").next().unwrap_or_default())
                .collect();
            let probe = ["XA START", "COMMIT", "XA END", "XA ROLLBACK"];
            assert_eq!(verbs[..4], probe, "{refusals:?}");
            let cleaned: &[&str] = if want == Some(Fence::Lock) {
                &[]
            } else {
                &["ROLLBACK"]
            };
            assert_eq!(&verbs[4..], cleaned, "{refusals:?}");
        }
        let (mut conn, _) = fake_server(&[("LEAVE", 1146)], true).await;
        let conn = conn.conn().unwrap();
        assert!(conn.query_drop("LEAVE").await.is_err());
        assert!(probe_fence(conn).await.is_err(), "the server hung up");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_probe_tells_a_server_with_the_lock_from_one_without() {
        for (label, db) in dbento_testkit::my_matrix().await {
            let proxy = dbento_testkit::MyProxy::start(&db).await;
            for (refuse, want) in [(false, Fence::Lock), (true, Fence::Transaction)] {
                proxy.refuse_locks(refuse);
                let round = async {
                    let opts = OptsBuilder::default()
                        .ip_or_hostname("127.0.0.1")
                        .tcp_port(proxy.port())
                        .user(Some(db.user()))
                        .pass(Some(db.password()))
                        .db_name(Some(db.database()))
                        .prefer_socket(false);
                    let mut conn = Conn::new(opts).await.unwrap();
                    conn.query_drop("SET SESSION TRANSACTION READ ONLY")
                        .await
                        .unwrap();
                    assert_eq!(probe_fence(&mut conn).await.unwrap(), want, "{label}");
                    // Setting the next transaction's mode fails inside a transaction, so none is open.
                    conn.query_drop("SET TRANSACTION READ ONLY").await.unwrap();
                };
                tokio::time::timeout(Duration::from_secs(60), round)
                    .await
                    .unwrap_or_else(|_| panic!("{label}, refused {refuse}: hung"));
            }
        }
    }

    // Opens the driver itself, since a session does not tell which fence it holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_read_only_connect_takes_the_lock() {
        for (label, db) in dbento_testkit::my_matrix().await {
            let dir = tempfile::tempdir().unwrap();
            let toml = format!("dbento = 1\n{}", db.connection_toml("my", ""));
            std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
            let ws = crate::Workspace::open(dir.path()).unwrap();
            let secret = Secret::new(db.password());
            for (read_only, want) in [(true, Fence::Lock), (false, Fence::Transaction)] {
                let conn = ws.declared("my").unwrap();
                let params = ConnectParams {
                    read_only,
                    ..ConnectParams::for_tests(conn, Some(&secret), dir.path())
                };
                let driver = MysqlDriver::connect(params).await.unwrap();
                assert_eq!(driver.fence, want, "{label}, read-only {read_only}");
            }
        }
    }

    /// Sends COMMIT and drops the call in the poll that set the flag.
    async fn dropped_commit(driver: &mut MysqlDriver, sent: &Arc<AtomicBool>) {
        let mut commit = std::pin::pin!(driver.send_commit(sent));
        for _ in 0..200 {
            assert!(
                commit.as_mut().now_or_never().is_none(),
                "answered its caller"
            );
            if sent.load(Ordering::SeqCst) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("COMMIT was never sent");
    }

    async fn settled(driver: &mut MysqlDriver) -> Result<(), ExecuteError> {
        tokio::time::timeout(Duration::from_secs(20), driver.settle())
            .await
            .expect("the settle ends")
    }

    fn in_utc() -> PrintSettings {
        PrintSettings {
            values: vec![("time_zone".to_owned(), "UTC".to_owned())],
        }
    }

    // A failed statement can leave the state unknown with the session kept, and its next rows may
    // still be saved. Only an open block, whose rows take no save, goes without a look.
    #[tokio::test]
    async fn only_rows_of_an_open_block_go_without_a_look() {
        for (state, wanted) in [
            (TxnState::Idle, true),
            (TxnState::Unknown, true),
            (TxnState::Open, false),
            (TxnState::Failed, false),
        ] {
            let (conn, queries) = fake_server(&[], true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            lock(&driver.shared).txn.publish(state);
            let check = PrintCheck::new(in_utc(), driver.look_at_print());
            let told = execute_text(&mut driver, "SELECT * FROM t WHERE f(1)").await;
            assert!(told.is_none(), "{state:?}: {told:?}");
            let looked = lock(&queries).iter().any(|q| q == PRINT_SQL);
            assert_eq!(looked, wanted, "{state:?}");
            // This server tells no settings, so rows that were looked at are not known to fit.
            assert_eq!(check.differs(), wanted, "{state:?}");
            assert_eq!(check.alike().await, !wanted, "{state:?}");
        }
    }

    // The statement's own limits hold for the look before it.
    #[tokio::test]
    async fn a_first_look_that_stalls_or_loses_the_server_ends_the_statement() {
        let (conn, queries) = fake_server(&[("SELECT @@SESSION", MUTE)], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        driver.timeout = Some(Duration::from_millis(200));
        let _asked = driver.look_at_print();
        let told = execute_text(&mut driver, "SELECT 1").await;
        assert!(matches!(told, Some(ExecuteError::Timeout)), "{told:?}");
        assert!(lock(&queries).is_empty(), "the statement was sent");

        let (conn, _) = fake_server(&[], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        assert!(execute_text(&mut driver, "LEAVE").await.is_none());
        let _asked = driver.look_at_print();
        let told = execute_text(&mut driver, "SELECT 1").await;
        assert!(
            matches!(told, Some(ExecuteError::SessionClosed)),
            "{told:?}"
        );
    }

    #[tokio::test]
    async fn a_second_look_that_stalls_or_loses_the_server_tells_nothing_in_time() {
        const STALLED: Refusals = &[("SELECT @@SESSION", MUTE)];
        for (refusals, sql, stalls) in [(STALLED, "SELECT f(1)", true), (&[], "LEAVE", false)] {
            let (conn, _) = fake_server(refusals, true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            lock(&driver.shared).printing = Some(in_utc());
            let check = PrintCheck::new(in_utc(), driver.look_at_print());
            assert!(execute_text(&mut driver, sql).await.is_none());
            assert!(!check.differs() && check.wants_look(), "{sql}");
            let asked = Instant::now();
            let limit = ANSWER_WAIT + Duration::from_secs(5);
            let found = tokio::time::timeout(limit, driver.look_behind()).await;
            let found = found.expect("the look ends");
            assert!(!check.alike_as(found.as_ref()), "{sql}: {found:?}");
            assert_eq!(asked.elapsed() >= ANSWER_WAIT, stalls, "{sql}");
        }
    }

    #[tokio::test]
    async fn a_dropped_commits_refusal_waits_for_the_next_settle() {
        const REFUSED: Refusals = &[("COMMIT", 1205)];
        const CUT: Refusals = &[("COMMIT", 1317)];
        for earlier in [false, true] {
            for (refusals, interrupted) in [(REFUSED, false), (CUT, true)] {
                let (conn, _) = fake_server(refusals, true).await;
                let mut driver = writing_driver(conn, Flavor::Mysql);
                let kept_before = earlier.then(|| ExecuteError::database("1644", "too late"));
                lock(&driver.shared).unreported = kept_before;
                let sent = Arc::default();
                dropped_commit(&mut driver, &sent).await;
                let told = settled(&mut driver).await.expect_err("the refusal is told");
                let text = told.to_string();
                assert_eq!(
                    text.contains("an earlier statement failed: too late"),
                    earlier,
                    "{text}"
                );
                if interrupted {
                    let lost = matches!(
                        told,
                        ExecuteError::AnswerLost {
                            session_open: true,
                            ..
                        }
                    );
                    assert!(lost, "{told:?}");
                } else {
                    assert_eq!(proof(Some(&told)), Some(("1205", false)));
                }
                assert!(!sent.load(Ordering::SeqCst), "the answer was read");
                assert!(settled(&mut driver).await.is_ok(), "told twice");
                assert!(kept(&driver.shared), "the session stays usable");
            }
        }
    }

    // The refusal is read, then `DO 0`, which asks for the transaction state, gets no answer.
    #[tokio::test]
    async fn a_commit_dropped_after_its_refusal_was_read_keeps_the_refusal() {
        const STUCK: Refusals = &[("COMMIT", 1205), ("DO 0", MUTE)];
        for earlier in [false, true] {
            let (conn, _) = fake_server(STUCK, true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            lock(&driver.shared).unreported =
                earlier.then(|| ExecuteError::database("1644", "too late"));
            let sent = Arc::new(AtomicBool::new(false));
            {
                let mut commit = std::pin::pin!(driver.send_commit(&sent));
                let (mut was_sent, mut read) = (false, false);
                for _ in 0..200 {
                    assert!(
                        commit.as_mut().now_or_never().is_none(),
                        "answered its caller"
                    );
                    let now = sent.load(Ordering::SeqCst);
                    read = was_sent && !now;
                    was_sent |= now;
                    if read {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(read, "the refusal was never read");
            }
            let mut slot = lock(&driver.shared);
            let probing = matches!(slot.held, Some(Held::Housekeeping(..)));
            assert!(probing, "the connection went with the dropped call");
            let kept = slot.unreported.take();
            assert_eq!(proof(kept.as_ref()), Some(("1205", false)));
            let text = kept.unwrap().to_string();
            assert_eq!(
                text.contains("an earlier statement failed: too late"),
                earlier,
                "{text}"
            );
        }
    }

    // A caller that waited reads its own refusal, and an earlier error stays for the settle.
    #[tokio::test]
    async fn an_awaited_commits_refusal_is_told_to_its_caller_only() {
        const REFUSED: Refusals = &[("COMMIT", 1205)];
        for earlier in [false, true] {
            let (conn, _) = fake_server(REFUSED, true).await;
            let mut driver = writing_driver(conn, Flavor::Mysql);
            lock(&driver.shared).unreported =
                earlier.then(|| ExecuteError::database("1644", "too late"));
            let sent = Arc::default();
            let limit = Duration::from_secs(20);
            let told = tokio::time::timeout(limit, driver.send_commit(&sent))
                .await
                .unwrap();
            let told = told.expect_err("refused");
            assert_eq!(proof(Some(&told)), Some(("1205", false)));
            assert!(!told.to_string().contains("too late"), "{told}");
            assert!(!sent.load(Ordering::SeqCst));
            let left = lock(&driver.shared).unreported.take();
            let left = proof(left.as_ref()).map(|(code, _)| code.to_owned());
            assert_eq!(left.as_deref(), earlier.then_some("1644"));
        }
    }

    #[tokio::test]
    async fn a_dropped_commit_is_not_killed_and_a_good_one_says_nothing() {
        let (conn, queries) = fake_server(&[], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let sent = Arc::default();
        dropped_commit(&mut driver, &sent).await;
        assert!(
            driver.cancel.running_stop().is_none(),
            "a stop was asked of the COMMIT"
        );
        assert!(settled(&mut driver).await.is_ok());
        assert!(!sent.load(Ordering::SeqCst));
        assert!(lock(&queries).iter().any(|q| q == "COMMIT"));
    }

    #[tokio::test]
    async fn a_dropped_commit_without_an_answer_leaves_its_flag_set() {
        let (conn, _) = fake_server(&[("COMMIT", MUTE)], true).await;
        let mut driver = writing_driver(conn, Flavor::Mysql);
        let sent = Arc::default();
        dropped_commit(&mut driver, &sent).await;
        lock(&driver.shared).settle_budget = Some(Duration::ZERO);
        let told = settled(&mut driver).await;
        assert!(
            told.as_ref().is_err_and(ExecuteError::closes_session),
            "{told:?}"
        );
        assert!(sent.load(Ordering::SeqCst), "nobody read the answer");
    }
}
