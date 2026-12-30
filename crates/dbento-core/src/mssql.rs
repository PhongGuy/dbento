//! The SQL Server driver: each session's tiberius client lives on a connection thread of its
//! own, with a current-thread runtime, and the async half below talks to it over channels:
//! one request channel per session, one control channel per script and one depth-1 event
//! channel per statement, as the SQLite driver does.

pub(crate) mod catalog;
pub(crate) mod conn;
#[cfg(test)]
mod ssh_thread_tests;
mod types;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tiberius::error::TokenError;
use tiberius::{AttentionHandle, AuthMethod, Config, EncryptionLevel};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::Secret;
use crate::ca::CaPem;
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::postgres::{CA_UNREAD, tls_error};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, ConnectReason, Driver, ExecuteError, ExtendError,
    Limits, OnTruncate, Prepared, ReadOnlyEnforcement, ServerInfo, StreamItem,
};
use crate::txn::{TxnCell, TxnError, TxnState};
use crate::value::ColumnInfo;
use crate::workspace::{ConnectionConfig, TlsMode};
use conn::{Ctl, Event, Request, TxnCommand};

/// TCP, login and the version query share this bound, as MySQL's connect does.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// From a stop to the Attention acknowledgement; past it the session closes.
const ATTENTION_BOUND: Duration = Duration::from_secs(5);

/// The async handle to one session's connection thread.
pub(crate) struct MssqlDriver {
    requests: Requests,
    server: ServerInfo,
    cancel: Arc<MssqlCancel>,
    /// The database refuses this read-only session's writes: a reader, or an `ai.user` that
    /// cannot write.
    reader: bool,
    /// Set once a USE or session SET is sent on this session; see `Session::settings_changed`.
    settings_changed: Arc<AtomicBool>,
    /// The transaction state the connection thread publishes between responses.
    txn: TxnCell,
}

/// Where the thread answers a transaction command.
type TxnReply = oneshot::Receiver<Result<(), TxnError>>;

/// The way to the connection thread, and the one answer that must outlive its caller.
struct Requests {
    sender: mpsc::UnboundedSender<Request>,
    /// A COMMIT handed to the thread whose answer nobody has read, and its flag.
    unread_commit: Option<(TxnReply, Arc<AtomicBool>)>,
}

impl Requests {
    fn new(sender: mpsc::UnboundedSender<Request>) -> Self {
        Requests {
            sender,
            unread_commit: None,
        }
    }

    /// Hands `request` over; the error is a thread that is gone.
    fn send(&self, request: Request) -> Result<(), ExecuteError> {
        self.sender
            .send(request)
            .map_err(|_| ExecuteError::SessionClosed)
    }

    /// Hands COMMIT over and sets `sent`, which whoever reads the answer clears. Dropped, it leaves
    /// the answer to `read_dropped_commit`.
    async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        let (reply, wait) = oneshot::channel();
        let command = TxnCommand::Commit;
        self.send(Request::Txn { command, reply })?;
        sent.store(true, Ordering::SeqCst);
        let (wait, _) = self.unread_commit.insert((wait, Arc::clone(sent)));
        let answer = wait
            .await
            .unwrap_or(Err(TxnError::CommitUnknown(ExecuteError::SessionClosed)));
        self.unread_commit = None;
        sent.store(false, Ordering::SeqCst);
        answer
    }

    /// Waits for the answer of a COMMIT whose caller is gone and hands it to the thread, which
    /// keeps it for a settle or close. `WriteUnconfirmed`, with its flag still set, once the
    /// thread is gone.
    async fn read_dropped_commit(&mut self) -> Result<(), ExecuteError> {
        // Awaited in its place, so a settle dropped here leaves it for the next one.
        let Some((wait, _)) = &mut self.unread_commit else {
            return Ok(());
        };
        let answer = wait.await;
        let Some((_, sent)) = self.unread_commit.take() else {
            return Ok(());
        };
        let answer = answer.map_err(|_| ExecuteError::WriteUnconfirmed)?;
        self.sender
            .send(Request::UnreadCommit { answer, sent })
            .map_err(|_| ExecuteError::WriteUnconfirmed)
    }

    /// Asks the thread what it owes; `statement` as in `Request::Settle`.
    async fn ask_settle(&self, statement: bool) -> Result<(), ExecuteError> {
        let (done, wait) = oneshot::channel();
        self.send(Request::Settle { statement, done })?;
        wait.await.unwrap_or(Err(ExecuteError::SessionClosed))
    }

    /// Takes what the thread owes, a dropped COMMIT's answer included; `statement` as in
    /// `Request::Settle`.
    async fn settle(&mut self, statement: bool) -> Result<(), ExecuteError> {
        self.read_dropped_commit().await?;
        self.ask_settle(statement).await
    }

    /// Drops the client on its thread and returns any unreported error.
    async fn close(&mut self) -> Result<(), ExecuteError> {
        self.read_dropped_commit().await?;
        let (done, wait) = oneshot::channel();
        if self.send(Request::Close { done }).is_err() {
            return Ok(());
        }
        wait.await.unwrap_or(Ok(()))
    }
}

/// The async handle to one script on the connection thread.
pub(crate) struct MssqlScript {
    ctl: mpsc::UnboundedSender<Ctl>,
    txn: TxnCell,
    /// The result last handed over belongs to the batch already running.
    continues: bool,
}

impl MssqlScript {
    /// An idle session's script whose worker the test plays, at the other end of `ctl`.
    #[cfg(test)]
    pub(crate) fn hand_fed(ctl: mpsc::UnboundedSender<Ctl>) -> Self {
        MssqlScript {
            ctl,
            txn: TxnCell::new(TxnState::Idle),
            continues: false,
        }
    }

    /// The state as of the last response the thread read out.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.txn.get()
    }
}

/// One statement's events, plus the resume sender a parked statement waits on.
pub(crate) struct MssqlStream {
    events: mpsc::Receiver<Event>,
    resume: Option<mpsc::UnboundedSender<Option<u64>>>,
    parked: bool,
}

/// Why Dbento stopped a send.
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

/// The send a stop may aim at. Locked only briefly, never across an await.
#[derive(Default)]
struct Target {
    /// The generation handed out by `Next` until its response is read; the first is 1.
    handed: Option<u64>,
    last: u64,
    /// The first stop requested, with its generation and when it was requested.
    stop: Option<(u64, Stop, std::time::Instant)>,
    /// The handed send's statement timeout, aborted when the send ends.
    watchdog: Option<tokio::task::AbortHandle>,
}

/// Stops the session's send in flight by generation, with Attention on the session's own
/// connection. The request is made under the lock that also ends a generation, so a stop
/// that comes late is either forgotten by the next send or lands before that send begins.
pub(crate) struct MssqlCancel {
    attention: AttentionHandle,
    target: Mutex<Target>,
    /// Wakes the connection thread from an await on the caller.
    stopped: Notify,
}

impl std::fmt::Debug for MssqlCancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MssqlCancel").finish_non_exhaustive()
    }
}

impl MssqlCancel {
    fn new(attention: AttentionHandle) -> Self {
        MssqlCancel {
            attention,
            target: Mutex::default(),
            stopped: Notify::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Target> {
        self.target.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops the send handed out, if any; never blocks.
    pub(crate) fn cancel(&self) {
        let handed = self.lock().handed;
        if let Some(g) = handed {
            self.stop(g, Stop::Cancelled);
        }
    }

    /// Records `why` for send `g` unless it is no longer handed out or has a stop already.
    fn stop(&self, g: u64, why: Stop) {
        {
            let mut t = self.lock();
            if t.handed != Some(g) || t.stop.is_some_and(|(s, ..)| s == g) {
                return;
            }
            t.stop = Some((g, why, std::time::Instant::now()));
            self.attention.request();
        }
        self.stopped.notify_waiters();
    }

    /// Requests Attention for send `g`, still handed out, with no cause to report: Close, a
    /// dropped session and the drain cap end the session after it.
    fn attend(&self, g: u64) {
        let t = self.lock();
        if t.handed == Some(g) {
            self.attention.request();
        }
    }

    /// Hands out the next send's generation, ending the one before it.
    fn begin(&self) -> u64 {
        let mut t = self.lock();
        Self::idle(&mut t);
        t.last += 1;
        t.handed = Some(t.last);
        t.last
    }

    /// No send is handed out any more.
    fn end(&self) {
        Self::idle(&mut self.lock());
    }

    /// Send `g`'s response was read to its end, so nothing of it is left to stop.
    fn finish(&self, g: u64) {
        let mut t = self.lock();
        if t.handed == Some(g) {
            Self::idle(&mut t);
        }
    }

    fn idle(t: &mut Target) {
        t.handed = None;
        if let Some(watchdog) = t.watchdog.take() {
            watchdog.abort();
        }
    }

    /// Arms send `g`'s statement timeout; called just before the send.
    fn arm(self: &Arc<Self>, g: u64, after: Duration) {
        let this = Arc::clone(self);
        let task = tokio::spawn(async move {
            tokio::time::sleep(after).await;
            this.stop(g, Stop::Timeout);
        });
        if let Some(old) = self.lock().watchdog.replace(task.abort_handle()) {
            old.abort();
        }
    }

    /// Repeats a stop that came while the batch was being written, since the write forgets
    /// any Attention requested before it.
    fn sent(&self, g: u64) {
        let t = self.lock();
        if t.stop.is_some_and(|(s, ..)| s == g) {
            self.attention.request();
        }
    }

    /// The stop requested for send `g`, if any.
    fn stopped(&self, g: u64) -> Option<Stop> {
        self.lock()
            .stop
            .filter(|&(s, ..)| s == g)
            .map(|(_, why, _)| why)
    }

    /// When send `g`'s response must be gone: `ATTENTION_BOUND` after its first stop request.
    fn deadline(&self, g: u64) -> Option<tokio::time::Instant> {
        self.lock()
            .stop
            .filter(|&(s, ..)| s == g)
            .map(|(_, _, at)| tokio::time::Instant::from_std(at + ATTENTION_BOUND))
    }

    /// Resolves with send `g`'s stop once one is requested.
    async fn until_stopped(&self, g: u64) -> Stop {
        loop {
            let mut woken = std::pin::pin!(self.stopped.notified());
            woken.as_mut().enable();
            if let Some(why) = self.stopped(g) {
                return why;
            }
            woken.await;
        }
    }
}

impl MssqlDriver {
    pub(crate) fn server(&self) -> ServerInfo {
        self.server
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.settings_changed.load(Ordering::SeqCst)
    }

    /// A read-only session's level: the database's with a reader principal, otherwise Dbento's
    /// fence and refusals.
    pub(crate) fn enforcement(&self) -> ReadOnlyEnforcement {
        if self.reader {
            ReadOnlyEnforcement::Database
        } else {
            ReadOnlyEnforcement::BestEffort
        }
    }

    /// Runs Dbento's own `sql` on the connection's database with `params` bound as @P1..,
    /// returning each row's string cells as text or NULL.
    pub(crate) async fn catalog(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<Option<String>>>, IntrospectError> {
        let (reply, wait) = oneshot::channel();
        let request = Request::Catalog {
            sql: sql.to_owned(),
            params: params.iter().map(|p| (*p).to_owned()).collect(),
            reply,
        };
        if self.requests.send(request).is_err() {
            return Err(ExecuteError::SessionClosed.into());
        }
        Ok(wait.await.unwrap_or(Err(ExecuteError::SessionClosed))?)
    }

    /// The session's database once a USE moved it off the login's; None on failure.
    pub(crate) async fn moved_database(&mut self) -> Option<String> {
        let (reply, wait) = oneshot::channel();
        self.requests.send(Request::Moved { reply }).ok()?;
        wait.await.ok().flatten()
    }

    /// The state as of the last response the connection thread read out.
    pub(crate) fn transaction_state(&self) -> TxnState {
        self.txn.get()
    }

    /// Opens a transaction; refused while one is open, doomed or not.
    pub(crate) async fn begin(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        match self.transaction_state() {
            TxnState::Idle => {}
            TxnState::Open | TxnState::Failed => return Err(TxnError::AlreadyOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        self.txn_command(TxnCommand::Begin).await
    }

    /// Commits every nesting level. The thread asks the server first, so an implicit
    /// transaction the descriptor missed still commits and a doomed one is refused unsent. Sets
    /// `sent` as it hands COMMIT over; whoever reads the answer clears it. Dropped, it leaves the
    /// answer to the next settle, close or transaction command.
    pub(crate) async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        if self.transaction_state() == TxnState::Unknown {
            return Err(ExecuteError::SessionClosed.into());
        }
        self.requests.commit(sent).await
    }

    /// Rolls the open transaction back, doomed or not.
    pub(crate) async fn rollback(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn().await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        self.txn_command(TxnCommand::Rollback).await
    }

    async fn txn_command(&mut self, command: TxnCommand) -> Result<(), TxnError> {
        let (reply, wait) = oneshot::channel();
        if self.requests.send(Request::Txn { command, reply }).is_err() {
            return Err(ExecuteError::SessionClosed.into());
        }
        wait.await
            .unwrap_or_else(|_| Err(ExecuteError::SessionClosed.into()))
    }

    /// Settles before a transaction command, so the published state is the last batch's. A
    /// statement's unread error stays for the settle or close that tells it.
    async fn settle_for_txn(&mut self) -> Result<(), TxnError> {
        crate::txn::settled_for_txn(self.requests.settle(false).await)
    }
}

/// A dropped session stops its send in flight; the thread reads through the acknowledgement,
/// then finds its channels closed and exits, closing the socket.
impl Drop for MssqlDriver {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Driver for MssqlDriver {
    type Script = MssqlScript;
    type Stream = MssqlStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        let config = tiberius_config(conn, params.secret, params.ca)?;
        let dial = dial_target(conn.host(), conn.port());
        let host = conn.host().unwrap_or_default().to_owned();
        // Every AI session runs as `ai.user`, which then stands in for any read_only_user.
        let ai = conn.ai().filter(|_| params.ai).and_then(|a| {
            a.user().map(|user| conn::AiSwitch {
                user: user.to_owned(),
                hidden: a.hidden().to_vec(),
            })
        });
        let reader = conn
            .read_only_user()
            .filter(|_| params.read_only && ai.is_none())
            .map(str::to_owned);
        let settings_changed = Arc::new(AtomicBool::new(false));
        let txn = TxnCell::new(TxnState::Idle);
        let rules = conn::Rules {
            timeout: params.timeout,
            read_only: params.read_only,
            reader,
            settings_changed: Arc::clone(&settings_changed),
            ai,
            txn: txn.clone(),
            publishes: !params.read_only && !params.ai_session,
        };
        let (requests, server, cancel, refuses_writes) = conn::start(
            config,
            host,
            dial,
            conn.display_target(),
            rules,
            params.dialer.clone(),
        )
        .await?;
        Ok(MssqlDriver {
            requests: Requests::new(requests),
            server,
            cancel,
            reader: refuses_writes,
            settings_changed,
            txn,
        })
    }

    fn start_script(&mut self, sql: &str) -> MssqlScript {
        let (ctl, ctl_rx) = mpsc::unbounded_channel();
        // A gone thread drops the receiver; the first `Next` then reports the session closed.
        let _ = self.requests.send(Request::Script {
            sql: sql.to_owned(),
            ctl: ctl_rx,
        });
        MssqlScript {
            ctl,
            txn: self.txn.clone(),
            continues: false,
        }
    }

    fn continues(script: &MssqlScript) -> bool {
        script.continues
    }

    async fn prepare_next(script: &mut MssqlScript) -> Option<Result<Prepared, ExecuteError>> {
        script.continues = false;
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::Next { reply }).is_err() {
            return Some(Err(ExecuteError::SessionClosed));
        }
        let handed = wait
            .await
            .unwrap_or(Some(Err(ExecuteError::SessionClosed)))?;
        Some(handed.map(|handed| {
            script.continues = handed.continues;
            handed.prepared
        }))
    }

    async fn is_last(script: &mut MssqlScript) -> bool {
        let (reply, wait) = oneshot::channel();
        if script.ctl.send(Ctl::IsLast { reply }).is_err() {
            return true;
        }
        wait.await.unwrap_or(true)
    }

    async fn execute(
        script: &mut MssqlScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, MssqlStream), ExecuteError> {
        let (reply, wait) = oneshot::channel();
        let (events, rx) = mpsc::channel(1);
        let (resume, resume_rx) = match limits.on_truncate {
            OnTruncate::Park => {
                let (tx, rx) = mpsc::unbounded_channel();
                (Some(tx), Some(rx))
            }
            OnTruncate::Drain | OnTruncate::Close => (None, None),
        };
        let sent = script.ctl.send(Ctl::Execute {
            reply,
            events,
            limits,
            resume: resume_rx,
        });
        if sent.is_err() {
            return Err(ExecuteError::SessionClosed);
        }
        let columns = wait.await.map_err(|_| ExecuteError::SessionClosed)??;
        let stream = MssqlStream {
            events: rx,
            resume,
            parked: false,
        };
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut MssqlStream) -> Result<StreamItem, ExecuteError> {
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

    fn extend(stream: &mut MssqlStream, more: Option<u64>) -> Result<(), ExtendError> {
        if !std::mem::take(&mut stream.parked) {
            return Err(ExtendError::NotParked);
        }
        let resume = stream.resume.as_ref().ok_or(ExtendError::NotParked)?;
        resume.send(more).map_err(|_| ExtendError::SessionClosed)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::mssql(Arc::clone(&self.cancel))
    }

    /// Reports, once, the drain error of a statement whose stream nobody was reading.
    async fn settle(&mut self) -> Result<(), ExecuteError> {
        self.requests.settle(true).await
    }

    /// Drops the client on its thread and returns any unreported drain error.
    async fn close(mut self) -> Result<(), ExecuteError> {
        self.requests.close().await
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
    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        requested.then(|| self.enforcement())
    }
}

/// The tiberius settings for `conn`: the configured host stays both the address and the TLS
/// name, whichever way the socket is dialled. Its extra roots are `ca`, the `tls_ca` bytes bound
/// at release; a set `tls_ca` without them is a `Tls` error.
fn tiberius_config(
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
    ca: Option<&CaPem>,
) -> Result<Config, ConnectError> {
    let mut config = Config::new();
    config.host(conn.host().unwrap_or("localhost"));
    config.port(conn.port().unwrap_or(1433));
    if let Some(database) = conn.database() {
        config.database(database);
    }
    config.authentication(AuthMethod::sql_server(
        conn.user().unwrap_or_default(),
        secret.map_or("", |s| s.expose()),
    ));
    // Off still encrypts the login packet, so its certificate is taken as it comes.
    match conn.tls() {
        Some(TlsMode::Off) => {
            config.encryption(EncryptionLevel::Off);
            config.trust_cert();
        }
        // The bundle stays in this arm: tiberius panics on a bundle after `trust_cert`. It parses
        // the bytes itself, PEM or DER, as it parsed the file.
        Some(TlsMode::Verify) | None => {
            config.encryption(EncryptionLevel::Required);
            if conn.tls_ca().is_some() {
                let ca = ca.ok_or_else(|| tls_error(conn, CA_UNREAD.to_owned()))?;
                config.trust_cert_ca_bundle(ca.bytes().to_vec());
            }
        }
    }
    config.command_timeout(None);
    config.application_name("dbento");
    Ok(config)
}

/// The cause a server error's number names.
fn server_cause(code: u32) -> ConnectReason {
    match code {
        18456 => ConnectReason::LoginRefused,
        4060 => ConnectReason::DatabaseNotOpened,
        _ => ConnectReason::Other,
    }
}

/// A failed login as a `ConnectError`: a refused certificate is `Tls` with the fix in Dbento's
/// terms (tiberius's own advice names its API, so it is cut); a server error is
/// `"<target>: <message> (<number>)"`; anything else names the target.
fn connect_error(host: &str, target: &str, e: &tiberius::error::Error) -> ConnectError {
    use tiberius::error::Error;
    let message = match e {
        Error::Tls(m) => {
            // The stock certificate is X.509 v1 with no SAN, which rustls refuses outright.
            let cause = if m.contains("UnsupportedCertVersion") {
                "the server presents a self-signed X.509 v1 certificate (SQL Server's built-in \
                 one), which certificate verification refuses"
            } else {
                m.split_once(". ").map_or(m.as_str(), |(head, _)| head)
            };
            return ConnectError::Tls {
                host: host.to_owned(),
                message: format!("{cause}; {}", crate::postgres::TLS_WAYS_OUT),
            };
        }
        Error::Routing { host, port } => {
            format!(
                "{target}: the server redirects to {host}:{port}, and redirects are not followed"
            )
        }
        Error::Server(t) => {
            return ConnectError::Open {
                message: format!("{target}: {} ({})", t.message(), t.code()),
                cause: server_cause(t.code()),
            };
        }
        other @ (Error::Io { .. }
        | Error::Protocol(_)
        | Error::Encoding(_)
        | Error::Conversion(_)
        | Error::Utf8
        | Error::Utf16
        | Error::ParseInt(_)
        | Error::BulkInput(_)) => format!("{target}: {other}"),
    };
    ConnectError::open(message)
}

/// Whether server error `code` is a refused write: 3906 (a read-only database) always, and
/// with a reader principal the permission-denied family.
fn refused_write(code: u32, reader: bool) -> bool {
    // 6115 is how KILL ends inside the fence, ahead of its permission check 6102.
    const FAMILY: [u32; 16] = [
        229, 230, 262, 297, 916, 1088, 2104, 2571, 3505, 3701, 4834, 6102, 6115, 7983, 15151, 15247,
    ];
    code == 3906 || (reader && FAMILY.contains(&code))
}

/// A server's error in Dbento's terms, in a session that has a reader principal or not.
fn database_error(e: &TokenError, reader: bool) -> ExecuteError {
    if refused_write(e.code(), reader) {
        return ExecuteError::read_only(e.message());
    }
    let mut error = ExecuteError::database(e.code().to_string(), e.message());
    if let ExecuteError::Database { class, state, .. } = &mut error {
        *class = Some(e.class());
        *state = Some(e.state());
    }
    error
}

/// A tiberius error read mid-response.
struct StreamError {
    error: ExecuteError,
    /// A server error is the statement's own, but any other leaves tiberius's token decoder
    /// out of step, so the session closes.
    closes: bool,
}

fn stream_error(e: &tiberius::error::Error, reader: bool) -> StreamError {
    use tiberius::error::Error;
    let reason = match e {
        Error::Server(t) => {
            return StreamError {
                error: database_error(t, reader),
                closes: false,
            };
        }
        Error::Io { .. } | Error::Protocol(_) => {
            return StreamError {
                error: ExecuteError::SessionClosed,
                closes: true,
            };
        }
        Error::Encoding(m) => format!("a text cell could not be decoded: {m}"),
        other @ (Error::Conversion(_)
        | Error::Utf8
        | Error::Utf16
        | Error::ParseInt(_)
        | Error::Tls(_)
        | Error::Routing { .. }
        | Error::BulkInput(_)) => format!("a cell could not be decoded: {other}"),
    };
    StreamError {
        error: ExecuteError::unreadable(reason, false),
        closes: true,
    }
}

/// The host and port the socket opens, where tiberius would open it itself: no host or "."
/// is the local server, and a bracketed IPv6 literal such as `[::1]` loses one pair of brackets.
fn dial_target(host: Option<&str>, port: Option<u16>) -> (String, u16) {
    let host = match host {
        None | Some(".") => "localhost",
        Some(h) => h
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(h),
    };
    (host.to_owned(), port.unwrap_or(1433))
}

/// Major, minor and build of `SERVERPROPERTY('ProductVersion')`, such as "16.0.4295.3".
fn product_version(text: &str) -> Option<(u16, u16, u16)> {
    let mut parts = text.split('.').map(|p| p.parse::<u16>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use tiberius::error::Error;

    #[test]
    fn the_dial_target_maps_hosts_as_tiberius_did_and_unbrackets_ipv6() {
        let cases = [
            (Some("[::1]"), "::1"),
            (Some("::1"), "::1"),
            (Some("[[::1]]"), "[::1]"),
            (Some("."), "localhost"),
            (None, "localhost"),
            (Some(""), ""),
            (Some("db.example.com"), "db.example.com"),
        ];
        for (host, want) in cases {
            assert_eq!(
                dial_target(host, None),
                (want.to_owned(), 1433),
                "host {host:?}"
            );
        }
        assert_eq!(
            dial_target(Some("[::1]"), Some(14330)),
            ("::1".to_owned(), 14330),
            "a configured port is kept"
        );
    }

    #[test]
    fn the_version_is_the_first_three_parts() {
        assert_eq!(product_version("16.0.4295.3"), Some((16, 0, 4295)));
        assert_eq!(product_version("17.0.1000.7"), Some((17, 0, 1000)));
        assert_eq!(product_version("sixteen"), None);
    }

    #[test]
    fn tls_failures_name_tls_ca_and_off_but_not_tiberius_calls() {
        let v1 = Error::Tls("the server's certificate was rejected during the TLS handshake: Other(OtherError(UnsupportedCertVersion)). The SQL Server presented a certificate rustls considers too old. To connect anyway you can: (1) trust a specific CA certificate with `Config::trust_cert_ca(path)`".into());
        let issuer = Error::Tls("the server's certificate was rejected during the TLS handshake: UnknownIssuer. To connect anyway you can: (3) skip certificate validation entirely with `Config::trust_cert()`".into());
        for (e, want) in [(v1, "X.509 v1"), (issuer, "UnknownIssuer")] {
            match connect_error("db.example.com", "app@db.example.com:1433", &e) {
                ConnectError::Tls { host, message } => {
                    assert_eq!(host, "db.example.com");
                    assert!(
                        message.contains(want) && message.contains("tls_ca"),
                        "{message}"
                    );
                    assert!(
                        message.contains("tls = \"off\"") && !message.contains("Config::"),
                        "{message}"
                    );
                }
                other @ (ConnectError::NotFound { .. }
                | ConnectError::Open { .. }
                | ConnectError::TlsFile { .. }
                | ConnectError::InvalidTimeout { .. }
                | ConnectError::Refused { .. }
                | ConnectError::Unsupported { .. }
                | ConnectError::SshConnect { .. }
                | ConnectError::SshAuth { .. }
                | ConnectError::LoginInField { .. }
                | ConnectError::SshUnsupported { .. }
                | ConnectError::SshHostKeyUnknown { .. }
                | ConnectError::SshHostKeyChanged { .. }
                | ConnectError::SshTunnel { .. }
                | ConnectError::SshPromptUnavailable { .. }
                | ConnectError::SshPromptCancelled { .. }
                | ConnectError::SshPromptTimedOut { .. }
                | ConnectError::ProxyConnect { .. }
                | ConnectError::ProxyAuth { .. }
                | ConnectError::AiAccess { .. }) => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn each_code_names_its_cause() {
        for (code, cause) in [
            (18456, ConnectReason::LoginRefused),
            (4060, ConnectReason::DatabaseNotOpened),
            (208, ConnectReason::Other),
        ] {
            assert_eq!(server_cause(code), cause, "{code}");
        }
    }

    /// One TDS packet from the server that ends its message.
    fn packet(body: &[u8]) -> Vec<u8> {
        let length = u16::try_from(body.len() + 8).unwrap().to_be_bytes();
        let mut packet = vec![0x04, 0x01, length[0], length[1], 0, 0, 1, 0];
        packet.extend_from_slice(body);
        packet
    }

    /// The error of a login that a made-up server refuses with `number`.
    async fn login_refused_with(number: u32) -> Error {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use tokio_util::compat::TokioAsyncWriteCompatExt as _;
        let (near, mut far) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            // The pre-login answer: a version, and no encryption.
            let hello = [0, 0, 11, 0, 6, 1, 0, 17, 0, 1, 0xFF, 16, 0, 0, 0, 0, 0, 2];
            let mut token = number.to_le_bytes().to_vec();
            // State, class, a one-letter message, no server or procedure, line 1.
            token.extend_from_slice(&[1, 14, 1, 0, b'x', 0, 0, 0, 1, 0, 0, 0]);
            let mut refusal = vec![0xAA, u8::try_from(token.len()).unwrap(), 0];
            refusal.append(&mut token);
            refusal.extend_from_slice(&[0xFD, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
            for answer in [packet(&hello), packet(&refusal)] {
                let mut last = false;
                while !last {
                    let mut head = [0; 8];
                    far.read_exact(&mut head).await.unwrap();
                    let length = usize::from(u16::from_be_bytes([head[2], head[3]]));
                    let mut body = vec![0; length - head.len()];
                    far.read_exact(&mut body).await.unwrap();
                    last = head[1] & 1 == 1;
                }
                far.write_all(&answer).await.unwrap();
            }
        });
        let mut config = Config::new();
        config.encryption(EncryptionLevel::NotSupported);
        config.authentication(AuthMethod::sql_server("u", "p"));
        tiberius::Client::connect(config, near.compat_write())
            .await
            .map(drop)
            .expect_err("the login is refused")
    }

    #[tokio::test]
    async fn a_refused_login_carries_the_cause_of_its_code() {
        for (code, cause) in [
            (18456, ConnectReason::LoginRefused),
            (4060, ConnectReason::DatabaseNotOpened),
            (208, ConnectReason::Other),
        ] {
            let e = connect_error("h", "t", &login_refused_with(code).await);
            assert_eq!(
                e.to_string(),
                format!("cannot open the database: t: x ({code})")
            );
            assert_eq!(e.cause(), cause, "{code}");
        }
    }

    #[test]
    fn a_tls_failure_ends_with_the_ways_out_shared_with_mysql() {
        let e = Error::Tls("UnknownIssuer. To connect anyway you can: skip it".into());
        match connect_error("h", "t", &e) {
            ConnectError::Tls { message, .. } => assert_eq!(
                message,
                format!("UnknownIssuer; {}", crate::postgres::TLS_WAYS_OUT)
            ),
            other @ (ConnectError::NotFound { .. }
            | ConnectError::Open { .. }
            | ConnectError::TlsFile { .. }
            | ConnectError::InvalidTimeout { .. }
            | ConnectError::Refused { .. }
            | ConnectError::Unsupported { .. }
            | ConnectError::SshConnect { .. }
            | ConnectError::SshAuth { .. }
            | ConnectError::LoginInField { .. }
            | ConnectError::SshUnsupported { .. }
            | ConnectError::SshHostKeyUnknown { .. }
            | ConnectError::SshHostKeyChanged { .. }
            | ConnectError::SshTunnel { .. }
            | ConnectError::SshPromptUnavailable { .. }
            | ConnectError::SshPromptCancelled { .. }
            | ConnectError::SshPromptTimedOut { .. }
            | ConnectError::ProxyConnect { .. }
            | ConnectError::ProxyAuth { .. }
            | ConnectError::AiAccess { .. }) => panic!("{other:?}"),
        }
        assert_eq!(
            crate::postgres::TLS_WAYS_OUT,
            "trust the server's CA with tls_ca, or set tls = \"off\""
        );
    }

    #[test]
    fn non_server_errors_close_the_session_and_name_what_failed() {
        let cases = [
            (
                Error::Io {
                    kind: std::io::ErrorKind::ConnectionReset,
                    message: "reset".into(),
                },
                "the session is closed",
            ),
            (Error::Protocol("bad token".into()), "the session is closed"),
            (
                Error::Encoding("encoding: unspported encoding (LCID: 0x0429, sort ID: 0)".into()),
                "LCID: 0x0429",
            ),
            (Error::Conversion("bad numeric".into()), "bad numeric"),
            (Error::Utf16, "UTF-16"),
        ];
        for (e, want) in cases {
            let StreamError { error: err, closes } = stream_error(&e, false);
            assert!(closes, "{e:?}");
            assert!(err.to_string().contains(want), "{e:?}: {err}");
            assert!(!matches!(err, ExecuteError::Database { .. }), "{e:?}");
        }
    }

    #[test]
    fn the_permission_family_is_a_violation_only_under_a_reader() {
        for code in [
            229, 230, 262, 297, 916, 1088, 2104, 2571, 3505, 3701, 4834, 6102, 6115, 7983, 15151,
            15247,
        ] {
            assert!(refused_write(code, true), "{code}");
            assert!(!refused_write(code, false), "{code}");
        }
        assert!(refused_write(3906, true) && refused_write(3906, false));
        for code in [8134, 208, 15517, 15196, 50000] {
            assert!(!refused_write(code, true), "{code}");
        }
    }

    #[test]
    fn a_routing_redirect_names_its_target_and_is_not_followed() {
        let e = Error::Routing {
            host: "gw.example.net".into(),
            port: 11000,
        };
        match connect_error("db.example.com", "app@db.example.com:1433", &e) {
            ConnectError::Open { message, .. } => assert!(
                message.contains("gw.example.net:11000")
                    && message.contains("app@db.example.com:1433"),
                "{message}"
            ),
            other @ (ConnectError::NotFound { .. }
            | ConnectError::Tls { .. }
            | ConnectError::TlsFile { .. }
            | ConnectError::InvalidTimeout { .. }
            | ConnectError::Refused { .. }
            | ConnectError::Unsupported { .. }
            | ConnectError::SshConnect { .. }
            | ConnectError::SshAuth { .. }
            | ConnectError::LoginInField { .. }
            | ConnectError::SshUnsupported { .. }
            | ConnectError::SshHostKeyUnknown { .. }
            | ConnectError::SshHostKeyChanged { .. }
            | ConnectError::SshTunnel { .. }
            | ConnectError::SshPromptUnavailable { .. }
            | ConnectError::SshPromptCancelled { .. }
            | ConnectError::SshPromptTimedOut { .. }
            | ConnectError::ProxyConnect { .. }
            | ConnectError::ProxyAuth { .. }
            | ConnectError::AiAccess { .. }) => panic!("{other:?}"),
        }
    }

    fn declared(keys: &str) -> (tempfile::TempDir, crate::Workspace) {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "dbento = 1\n[connections.m]\nengine = \"mssql\"\nhost = \"db.internal\"\nuser = \"u\"\nsecret = \"none\"\n{keys}\n"
        );
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn the_config_keeps_the_configured_host_as_address_and_tls_name() {
        let (_d, ws) = declared("tls = \"verify\"");
        let config = tiberius_config(ws.declared("m").unwrap(), None, None).unwrap();
        assert_eq!(config.get_addr(), "db.internal:1433");
        let shown = format!("{config:?}");
        assert!(shown.contains("host: Some(\"db.internal\")"), "{shown}");
        assert!(shown.contains("hostname_in_certificate: None"), "{shown}");
    }

    #[test]
    fn an_ssh_table_leaves_the_config_unchanged() {
        let (_d, direct) = declared("tls = \"verify\"");
        let (_e, tunneled) = declared(
            "tls = \"verify\"\n[connections.m.ssh]\nhost = \"bastion.example\"\nuser = \"me\"\nauth = \"password\"",
        );
        let a = format!(
            "{:?}",
            tiberius_config(direct.declared("m").unwrap(), None, None).unwrap()
        );
        let b = format!(
            "{:?}",
            tiberius_config(tunneled.declared("m").unwrap(), None, None).unwrap()
        );
        assert_eq!(a, b);
    }

    #[test]
    fn sql_server_trusts_the_bound_bytes_not_the_path() {
        let (dir, ws) = declared("tls = \"verify\"\ntls_ca = \"ca.pem\"");
        let pem = dbento_testkit::named_tls(&["db.internal"]).ca_pem;
        std::fs::write(dir.path().join("ca.pem"), &pem).unwrap();
        let conn = ws.declared("m").unwrap();
        let ca = crate::read_ca(conn).unwrap();
        std::fs::remove_file(dir.path().join("ca.pem")).unwrap();
        let shown = format!("{:?}", tiberius_config(conn, None, ca.as_ref()).unwrap());
        assert!(
            shown.contains(&format!("Bundle {{ len: {} }}", pem.len())),
            "{shown}"
        );
        assert!(!shown.contains("File("), "{shown}");
        assert!(tiberius_config(conn, None, None).is_err());
    }

    #[test]
    fn sql_server_still_takes_a_der_ca() {
        use rustls::pki_types::pem::PemObject as _;
        let (dir, ws) = declared("tls = \"verify\"\ntls_ca = \"ca.der\"");
        let pem = dbento_testkit::named_tls(&["db.internal"]).ca_pem;
        let der = rustls::pki_types::CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
        std::fs::write(dir.path().join("ca.der"), &der).unwrap();
        let ca = crate::read_ca(ws.declared("m").unwrap()).unwrap();
        let shown = format!(
            "{:?}",
            tiberius_config(ws.declared("m").unwrap(), None, ca.as_ref()).unwrap()
        );
        assert!(
            shown.contains(&format!("Bundle {{ len: {} }}", der.len())),
            "{shown}"
        );
    }

    /// Commits through `requests` and drops the call once COMMIT is handed over.
    fn dropped_commit(requests: &mut Requests, sent: &Arc<AtomicBool>) {
        let mut commit = std::pin::pin!(requests.commit(sent));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(commit.as_mut().poll(&mut cx).is_pending());
        assert!(sent.load(Ordering::SeqCst), "COMMIT was not handed over");
    }

    /// The answer half of a COMMIT the test plays the thread for.
    fn asked_to_commit(
        thread: &mut mpsc::UnboundedReceiver<Request>,
    ) -> oneshot::Sender<Result<(), TxnError>> {
        match thread.try_recv() {
            Ok(Request::Txn {
                command: TxnCommand::Commit,
                reply,
            }) => reply,
            _ => panic!("no COMMIT was handed over"),
        }
    }

    #[tokio::test]
    async fn a_settle_nobody_waits_for_leaves_what_a_lost_session_owes() {
        let mut owed = conn::Owed::default();
        let sent = AtomicBool::new(true);
        for e in [ExecuteError::Timeout, ExecuteError::StoppedAtDrainCap] {
            owed.unread_commit(Err(e.into()), &sent);
        }
        // Every settle is dropped before its answer once, then asked again.
        for (statement, want) in [
            (false, "row limit"),
            (true, "timed out"),
            (true, "is closed"),
        ] {
            let (gone, unread) = oneshot::channel();
            drop(unread);
            owed.answer_settle(statement, false, gone);
            let (done, wait) = oneshot::channel();
            owed.answer_settle(statement, false, done);
            let told = wait.await.unwrap().unwrap_err().to_string();
            assert!(told.contains(want), "{statement}: {told}");
        }
    }

    // The settle comes second, so the thread owes the refusal before it is asked what it owes.
    #[tokio::test]
    async fn a_dropped_commits_answer_goes_to_the_thread_before_the_settle() {
        for (answered_first, statement) in [(true, true), (false, true), (true, false)] {
            let (sender, mut thread) = mpsc::unbounded_channel();
            let (mut requests, sent) = (Requests::new(sender), Arc::default());
            dropped_commit(&mut requests, &sent);
            let refused = || Err(ExecuteError::database("3998", "doomed").into());
            let mut reply = Some(asked_to_commit(&mut thread));
            if answered_first {
                assert!(reply.take().unwrap().send(refused()).is_ok(), "no reader");
            }
            {
                // A settle dropped while it waits leaves the answer for the next one.
                let mut early = std::pin::pin!(requests.settle(statement));
                let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                assert!(early.as_mut().poll(&mut cx).is_pending());
            }
            if let Some(reply) = reply {
                assert!(thread.try_recv().is_err(), "asked before the answer");
                assert!(reply.send(refused()).is_ok(), "no reader");
            }
            // The thread, which keeps what it owes as the real one does.
            tokio::spawn(async move {
                let mut owed = conn::Owed::default();
                match thread.recv().await {
                    Some(Request::UnreadCommit { answer, sent }) => {
                        assert!(matches!(answer, Err(TxnError::Session(_))), "{answer:?}");
                        owed.unread_commit(answer, &sent);
                    }
                    _ => panic!("the thread was not told of the refusal first"),
                }
                while let Some(Request::Settle { statement, done }) = thread.recv().await {
                    owed.answer_settle(statement, true, done);
                }
            });
            let mut told = Vec::new();
            // Asked for a lost session only, the thread keeps the refusal for the next full settle.
            for full in [statement, true, true] {
                let settle = requests.settle(full);
                let ended = tokio::time::timeout(Duration::from_secs(10), settle).await;
                told.push(ended.expect("the settle ends").err().map(|e| e.to_string()));
            }
            let refusal = Some("doomed (3998)".to_owned());
            let want = if statement {
                [refusal, None, None]
            } else {
                [None, refusal, None]
            };
            assert_eq!(told, want, "answered first {answered_first}, {statement}");
            assert!(!sent.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn a_dropped_commit_whose_thread_is_gone_is_an_unknown_write() {
        for answered in [false, true] {
            for closing in [false, true] {
                let (sender, mut thread) = mpsc::unbounded_channel();
                let (mut requests, sent) = (Requests::new(sender), Arc::default());
                dropped_commit(&mut requests, &sent);
                let reply = asked_to_commit(&mut thread);
                if answered {
                    let unknown = TxnError::CommitUnknown(ExecuteError::SessionClosed);
                    assert!(reply.send(Err(unknown)).is_ok(), "no reader");
                } else {
                    drop(reply);
                }
                drop(thread);
                let told = if closing {
                    requests.close().await
                } else {
                    requests.settle(true).await
                };
                assert!(
                    matches!(told, Err(ExecuteError::WriteUnconfirmed)),
                    "answered {answered}: {told:?}"
                );
                assert!(sent.load(Ordering::SeqCst), "nobody else clears it");
            }
        }
    }

    #[tokio::test]
    async fn an_awaited_commit_reads_its_own_answer() {
        let (sender, mut thread) = mpsc::unbounded_channel();
        let (mut requests, sent) = (Requests::new(sender), Arc::default());
        let play = async {
            match thread.recv().await {
                Some(Request::Txn { reply, .. }) => reply.send(Err(TxnError::Failed)),
                _ => panic!("no COMMIT was handed over"),
            }
        };
        let (told, _) = futures_util::future::join(requests.commit(&sent), play).await;
        assert!(matches!(told, Err(TxnError::Failed)), "{told:?}");
        assert!(!sent.load(Ordering::SeqCst));
        assert!(requests.unread_commit.is_none());
    }
}
