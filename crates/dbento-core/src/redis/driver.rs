//! The Redis session: a `Driver` on tokio over one multiplexed connection, which the session drops
//! the moment the transport fails, ending it. Every statement is one raw command whose reply,
//! errors included, comes back as a value.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ::redis::aio::MultiplexedConnection;
use ::redis::{
    AsyncConnectionConfig, Client, ClientTlsConfig, Cmd, ConnectionAddr, ErrorKind,
    IntoConnectionInfo, Pipeline, ProtocolVersion, PushInfo, PushKind, RedisConnectionInfo,
    RedisError, TlsCertificates, Value,
};
use pkcs8::der::pem::{self, LineEnding};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::browse::KeyBrowseError;
use super::classify::{changes_session, redis_classification};
use super::lex::{RedisStatement, SyntaxError, parse_script};
use super::probe::{gate, probe, refused};
use super::shape::{ShapeError, reply_to_rows};
use super::stream::RedisStream;
use super::table::CommandTable;
use super::unanswered::Unanswered;
use super::unsaved::saved_nothing;
use crate::Secret;
use crate::ca::CaPem;
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::mysql::key_pem;
use crate::postgres::{TLS_WAYS_OUT, ca_certificates, client_auth, tls_error, tls_file_error};
use crate::session::{
    CancelHandle, Classification, ConnectError, ConnectParams, ConnectReason, Driver, ExecuteError,
    ExtendError, Flavor, Limits, OnTruncate, Prepared, ReadOnlyEnforcement, ServerInfo, StreamItem,
    TlsSetting, Writes, io_cause,
};
use crate::ssh::Dialer;
use crate::ssh::stream::{DialError, dial};
use crate::value::ColumnInfo;
use crate::workspace::{ConnectionConfig, TlsMode};

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// What the catalog calls that read tables answer: Redis has none.
pub(crate) const NO_TABLES: &str = "tables (Redis has keys: browse them with SCAN)";

/// The oldest server whose `COMMAND` reply carries key specs and docs.
const OLDEST: (u16, u16, u16) = (7, 0, 0);

/// What the session, its script and its stream all see.
pub(crate) struct Shared {
    /// The connection; emptied when the session ends, which drops the socket with the last clone.
    conn: Mutex<Option<MultiplexedConnection>>,
    pub(super) table: CommandTable,
    pub(super) enforcement: Option<ReadOnlyEnforcement>,
    /// Entry names the read-only probe could not reach; see `Probe::unprobeable`.
    pub(super) unprobeable: BTreeSet<String>,
    /// Why the session ended, once it has.
    ended: watch::Sender<Option<String>>,
    pub(super) settings_changed: AtomicBool,
    /// The statement timeout; each round trip is bounded by it.
    timeout: Option<Duration>,
    cancel: Arc<RedisCancel>,
    state: Mutex<State>,
    unanswered: Unanswered,
    /// The connection driver this session spawned itself, when it dialled over SSH.
    _driver: Option<DriverTask>,
}

/// Aborts the spawned connection driver when the session's state drops.
struct DriverTask(tokio::task::AbortHandle);

impl Drop for DriverTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What the server's connection state is, as far as the session has seen it.
#[derive(Debug)]
struct State {
    /// The selected DB index; `None` once a transaction may have moved it and the server
    /// would not say where, until a tracked `SELECT` names it again.
    db: Option<u32>,
    /// A `MULTI` was answered `OK` and no `EXEC` or `DISCARD` has answered since.
    in_multi: bool,
}

/// Why a call that selects other DBs and comes back cannot run now.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Unbracketable {
    InMulti,
    DbUnknown,
}

impl Unbracketable {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Unbracketable::InMulti => IN_MULTI,
            Unbracketable::DbUnknown => {
                "the session's DB is unknown after a transaction; send SELECT n first"
            }
        }
    }
}

/// Why the key browser and the catalog refuse inside a transaction.
pub(crate) const IN_MULTI: &str = "the session is inside MULTI; send EXEC or DISCARD first";

/// Why the session ended when no call met the loss itself.
const LOST: &str = "the connection failed";
/// Why the session ended when its close gave up an answer still on its way.
const GIVEN_UP: &str = "it was closed before the server answered";

/// Why a bracketed pipeline did not answer.
#[derive(Debug)]
pub(crate) enum BracketError {
    /// The session cannot leave its DB and come back now.
    Refused(Unbracketable),
    /// The round trip failed; the session may have ended.
    Failed(Failure),
    /// A `SELECT` of the bracket answered an error.
    Reply { code: String, message: String },
}

impl BracketError {
    /// `reply` itself, or its error as a `Reply`.
    pub(crate) fn check(reply: Value) -> Result<Value, BracketError> {
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "Value has too many variants to list; the rest share one arm"
        )]
        match reply {
            Value::ServerError(e) => {
                let code = e.code().to_owned();
                // A bare code has no message, and the code alone then says what failed.
                let message = e.details().unwrap_or(&code).to_owned();
                Err(BracketError::Reply { code, message })
            }
            other => Ok(other),
        }
    }
}

/// Why a round trip did not answer.
#[derive(Debug)]
pub(crate) enum Failure {
    /// The session ended, now or earlier, for this reason.
    Ended(String),
    /// The statement timeout passed; the session has ended.
    Timeout,
    /// The statement was cancelled; the session has ended.
    Cancelled,
}

impl From<Failure> for ExecuteError {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Ended(reason) => ExecuteError::SessionEnded {
                reason: format!("{reason}; reopen the session"),
            },
            Failure::Timeout => ExecuteError::Timeout,
            Failure::Cancelled => ExecuteError::Cancelled,
        }
    }
}

impl From<Failure> for IntrospectError {
    fn from(failure: Failure) -> Self {
        IntrospectError::Execute(failure.into())
    }
}

impl Shared {
    /// Sends `cmd` and returns its reply; a server error is a reply, a transport error ends
    /// the session.
    pub(super) async fn one(&self, cmd: &Cmd) -> Result<Value, Failure> {
        let mut conn = self.connection()?;
        self.guarded(async move { conn.send_packed_command(cmd).await })
            .await
    }

    /// `one` for the user's command `name`, noted as unanswered from the moment it is handed over
    /// when it `may_write`.
    async fn statement(&self, cmd: &Cmd, name: &[u8], may_write: bool) -> Result<Value, Failure> {
        self.unanswered.starting();
        let mut conn = self.connection()?;
        self.guarded(async move {
            self.unanswered.sending(name, may_write);
            conn.send_packed_command(cmd).await
        })
        .await
    }

    /// `failure` as the session reports it: the end of the connection says once that a write went
    /// unanswered. A timeout or cancel speaks for its own statement only.
    fn failed(&self, failure: Failure) -> ExecuteError {
        match failure {
            Failure::Ended(reason) if self.unanswered.take() => {
                ExecuteError::answer_lost(reason, false)
            }
            other @ (Failure::Timeout | Failure::Cancelled) => {
                self.unanswered.stopped();
                other.into()
            }
            other @ Failure::Ended(_) => other.into(),
        }
    }

    /// Sends `pipe` and returns one reply per command, under the same guard as `one`.
    pub(super) async fn many(&self, pipe: &Pipeline) -> Result<Vec<Value>, Failure> {
        let mut conn = self.connection()?;
        self.guarded(async move { conn.send_packed_commands(pipe, 0, pipe.len()).await })
            .await
    }

    /// Runs `pipe` on DB `db` and returns its replies: `SELECT db`, the pipe and a `SELECT` back
    /// to the session's DB go as one pipeline, so the editor's DB is where it was after.
    pub(super) async fn bracketed(
        &self,
        db: u32,
        pipe: Pipeline,
    ) -> Result<Vec<Value>, KeyBrowseError> {
        self.bracket(db, pipe).await.map_err(KeyBrowseError::from)
    }

    /// `bracketed` with its own error: it fails only on a refused bracket, a failed round trip
    /// or an error reply to one of its `SELECT`s. The inner commands' error replies come back
    /// in the replies, for the caller to map.
    pub(super) async fn bracket(
        &self,
        db: u32,
        pipe: Pipeline,
    ) -> Result<Vec<Value>, BracketError> {
        let back = self.bracket_db().map_err(BracketError::Refused)?;
        let mut whole = Pipeline::with_capacity(pipe.len() + 2);
        whole.cmd("SELECT").arg(db);
        for cmd in pipe.cmd_iter() {
            whole.add_command(cmd.clone());
        }
        whole.cmd("SELECT").arg(back);
        let mut replies = self.many(&whole).await.map_err(BracketError::Failed)?;
        if replies.len() != whole.len() {
            return Err(BracketError::Reply {
                code: "ERR".to_owned(),
                message: format!("{} replies to {} commands", replies.len(), whole.len()),
            });
        }
        let restored = replies.pop().map(BracketError::check);
        if !matches!(restored, Some(Ok(_))) {
            self.forget_db();
        }
        BracketError::check(replies.remove(0))?;
        if let Some(Err(e)) = restored {
            return Err(e);
        }
        Ok(replies)
    }

    /// `f` under the statement timeout and the cancel; a timeout, a cancel or a transport error
    /// ends the session. The connection clone inside `f` drops with `f`, so emptying the slot
    /// drops the socket and the server stops waiting on the command.
    async fn guarded<T>(
        &self,
        f: impl Future<Output = ::redis::RedisResult<T>>,
    ) -> Result<T, Failure> {
        let bounded = async {
            match self.timeout {
                Some(limit) => tokio::time::timeout(limit, f)
                    .await
                    .map_err(|_| Failure::Timeout),
                None => Ok(f.await),
            }
        };
        match self.cancel.guard(bounded).await {
            Err(_) => {
                self.end("the statement was cancelled".to_owned());
                Err(Failure::Cancelled)
            }
            Ok(Err(timeout)) => {
                self.end("the statement timed out".to_owned());
                Err(timeout)
            }
            Ok(Ok(Err(e))) => {
                let reason = format!("the connection failed: {e}");
                self.end(reason.clone());
                Err(Failure::Ended(reason))
            }
            Ok(Ok(Ok(v))) => {
                self.unanswered.answered();
                Ok(v)
            }
        }
    }

    /// Follows the DB and the transaction from the replies. A queued `SELECT` moves the DB only at
    /// `EXEC`, so the server is then asked where it is; a failure to answer ends the session but
    /// not the `EXEC`, whose own reply already came.
    async fn track(&self, args: &[Vec<u8>], reply: &Value, may_write: bool) {
        let Some(name) = args.first() else {
            return;
        };
        let ok =
            matches!(reply, Value::Okay) || matches!(reply, Value::SimpleString(s) if s == "OK");
        let name = name.to_ascii_uppercase();
        match name.as_slice() {
            b"SELECT" if ok => {
                let index = args
                    .get(1)
                    .and_then(|a| std::str::from_utf8(a).ok())
                    .and_then(|a| a.parse::<u32>().ok());
                if let Some(index) = index {
                    self.state().db = Some(index);
                    self.settings_changed.store(true, Ordering::Relaxed);
                }
            }
            b"MULTI" if ok => {
                self.state().in_multi = true;
                self.unanswered.multi_opened();
            }
            b"MULTI" if !self.in_multi() => self.unanswered.multi_refused(),
            // Refused inside a transaction these two abort it on Valkey but not on Redis, so a
            // cut EXEC stays in doubt.
            b"MULTI" | b"WATCH" => {}
            b"DISCARD" => self.state().in_multi = false,
            b"EXEC" => {
                let ended_multi = std::mem::replace(&mut self.state().in_multi, false);
                if !ended_multi {
                    return;
                }
                let info = self.one(::redis::cmd("CLIENT").arg("INFO")).await;
                let db = info.ok().as_ref().and_then(text_of).and_then(|line| {
                    line.split_whitespace()
                        .find_map(|f| f.strip_prefix("db="))
                        .and_then(|d| d.parse::<u32>().ok())
                });
                let mut state = self.state();
                if db != state.db {
                    state.db = db;
                    self.settings_changed.store(true, Ordering::Relaxed);
                }
            }
            _ if matches!(reply, Value::SimpleString(s) if s == "QUEUED") => {
                self.unanswered.queued(may_write);
            }
            _ if matches!(reply, Value::ServerError(_)) => self.unanswered.refused(),
            _ => {}
        }
    }

    /// The session's DB, for a call that selects others and comes back. Refused inside `MULTI`,
    /// where a `SELECT` would only be queued, and while the session's DB is unknown.
    pub(super) fn bracket_db(&self) -> Result<u32, Unbracketable> {
        let state = self.state();
        if state.in_multi {
            return Err(Unbracketable::InMulti);
        }
        state.db.ok_or(Unbracketable::DbUnknown)
    }

    /// The statement timeout that bounds each round trip.
    pub(super) fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    pub(super) fn in_multi(&self) -> bool {
        self.state().in_multi
    }

    /// Marks the session's DB unknown after a restoring `SELECT` that did not answer `OK`.
    pub(super) fn forget_db(&self) {
        self.state().db = None;
        self.settings_changed.store(true, Ordering::Relaxed);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Empties the slot and publishes `reason`; the first reason stands.
    pub(super) fn end(&self, reason: String) {
        *self.conn.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.ended.send_if_modified(|ended| {
            let first = ended.is_none();
            if first {
                *ended = Some(reason);
            }
            first
        });
    }

    fn connection(&self) -> Result<MultiplexedConnection, Failure> {
        let slot = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        slot.clone().ok_or_else(|| {
            let reason = self.ended.borrow().clone();
            Failure::Ended(reason.unwrap_or_else(|| "the connection closed".to_owned()))
        })
    }
}

/// Cancels by generation: `cancel` bumps it, a prepare, `settle` and a delivered cancel spend it.
#[derive(Debug)]
pub(crate) struct RedisCancel {
    generation: watch::Sender<u64>,
    spent: AtomicU64,
}

impl RedisCancel {
    pub(crate) fn new() -> Self {
        RedisCancel {
            generation: watch::Sender::new(0),
            spent: AtomicU64::new(0),
        }
    }

    pub(crate) fn cancel(&self) {
        // `send_modify` counts the cancel even with no statement listening.
        self.generation.send_modify(|g| *g += 1);
    }

    pub(crate) fn spend(&self) {
        let generation = *self.generation.borrow();
        self.spent.store(generation, Ordering::Relaxed);
    }

    /// `Err(Cancelled)` at once for an unspent cancel, or when one arrives while `f` runs, which
    /// drops `f`.
    pub(crate) async fn guard<F: Future>(&self, f: F) -> Result<F::Output, ExecuteError> {
        let mut generation = self.generation.subscribe();
        // Discards `wait_for`'s reply here: it holds the channel's lock, which `spend` needs.
        let cancelled = async {
            let unspent = |g: &u64| *g != self.spent.load(Ordering::Relaxed);
            let _ = generation.wait_for(unspent).await;
        };
        // Biased so an unspent cancel wins before `f` is first polled, and nothing is sent.
        tokio::select! {
            biased;
            () = cancelled => {
                self.spend();
                Err(ExecuteError::Cancelled)
            }
            out = f => Ok(out),
        }
    }
}

pub(crate) struct RedisSession {
    pub(super) shared: Arc<Shared>,
    server: ServerInfo,
    cancel: Arc<RedisCancel>,
}

/// The parsed lines of one script; `current` is the one prepared and not yet run.
pub(crate) struct RedisScript {
    shared: Arc<Shared>,
    src: String,
    statements: VecDeque<Result<RedisStatement, SyntaxError>>,
    current: Option<(RedisStatement, Classification)>,
    /// Held to read-only whatever the session is: the gate runs at `BestEffort` or stricter
    /// and a command that changes the session's state is refused.
    gated: bool,
}

impl RedisSession {
    pub(crate) fn server(&self) -> ServerInfo {
        self.server
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.shared.settings_changed.load(Ordering::Relaxed)
    }

    /// Whether a `MULTI` is open, so a command sent now would be queued into it.
    pub(crate) fn in_multi(&self) -> bool {
        self.shared.state().in_multi
    }

    /// A script whose every command passes the read-only gate before it is sent, even on a
    /// writable session.
    pub(crate) fn start_gated_script(&mut self, text: &str) -> RedisScript {
        let mut script = self.start_script(text);
        script.gated = true;
        script
    }

    /// Resolves once the session has ended.
    pub(crate) async fn closed(&self) {
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(Option::is_some).await;
    }
}

impl Driver for RedisSession {
    type Script = RedisScript;
    type Stream = RedisStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        let target = conn.display_target();
        // redis-rs gives one error for a command it never sent and for one it lost the answer to,
        // so its disconnect signal tells an idle loss from a cut write.
        let unanswered = Unanswered::default();
        let disconnected = unanswered.disconnected();
        // The driver bounds each round trip itself: a multiplexed connection's response
        // timeout can be set later but never cleared.
        let config = AsyncConnectionConfig::new()
            .set_connection_timeout(Some(CONNECT_TIMEOUT))
            .set_response_timeout(None)
            .set_push_sender(move |push: PushInfo| {
                if push.kind == PushKind::Disconnection {
                    disconnected.store(true, Ordering::SeqCst);
                }
                Ok::<(), std::convert::Infallible>(())
            });
        let (mut connection, driver) = match &params.dialer {
            Dialer::Direct => {
                let client = client(conn, params.secret, params.ca, params.key_passphrase)?;
                let connection = within(
                    &target,
                    client.get_multiplexed_async_connection_with_config(&config),
                )
                .await?
                .map_err(|e| dial_error(conn, &target, e))?;
                (connection, None)
            }
            dialer @ (Dialer::Ssh(_) | Dialer::Proxy(_)) => {
                let (connection, task) = within(
                    &target,
                    tunneled(
                        dialer,
                        conn,
                        params.secret,
                        params.ca,
                        params.key_passphrase,
                        config,
                    ),
                )
                .await??;
                (connection, Some(DriverTask(task.abort_handle())))
            }
        };

        // redis-rs discards its own HELLO's reply, so the server is asked again.
        let hello = handshake(
            &target,
            &mut connection,
            ::redis::cmd("HELLO").arg(3),
            "hello",
        )
        .await?;
        let server = server_info(&hello).map_err(|reason| ConnectError::Unsupported {
            reason: format!("{target}: {reason}"),
        })?;
        let reply = handshake(
            &target,
            &mut connection,
            &::redis::cmd("COMMAND"),
            "command",
        )
        .await?;
        let table = CommandTable::from_value(&reply)
            .map_err(|e| ConnectError::open(format!("{target}: {e}")))?;
        // Every read-only connect asks the server's ACL afresh; a writable session never probes.
        let (enforcement, unprobeable) = if params.read_only {
            let found = within(&target, probe(&mut connection, &table))
                .await?
                .map_err(|e| match e {
                    ConnectError::Open { message, cause } => ConnectError::Open {
                        message: format!("{target}: {message}"),
                        cause,
                    },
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
                    | ConnectError::AiAccess { .. }) => other,
                })?;
            (Some(found.level), found.unprobeable)
        } else {
            (None, BTreeSet::new())
        };
        let cancel = Arc::new(RedisCancel::new());
        Ok(RedisSession {
            shared: Arc::new(Shared {
                conn: Mutex::new(Some(connection)),
                table,
                enforcement,
                unprobeable,
                ended: watch::Sender::new(None),
                settings_changed: AtomicBool::new(false),
                timeout: params.timeout,
                cancel: Arc::clone(&cancel),
                state: Mutex::new(State {
                    db: Some(db_index(conn)?),
                    in_multi: false,
                }),
                unanswered,
                _driver: driver,
            }),
            server,
            cancel,
        })
    }

    fn start_script(&mut self, text: &str) -> RedisScript {
        RedisScript {
            shared: Arc::clone(&self.shared),
            src: text.to_owned(),
            statements: parse_script(text).into(),
            current: None,
            gated: false,
        }
    }

    async fn prepare_next(script: &mut RedisScript) -> Option<Result<Prepared, ExecuteError>> {
        let next = script.statements.pop_front()?;
        // Cancels issued before this statement are spent; a later one stops it before it is sent.
        script.shared.cancel.spend();
        let prepared = next
            .map_err(|e| ExecuteError::Syntax {
                message: e.message,
                offset: e.offset,
            })
            .and_then(|statement| {
                let classification = redis_classification(&script.shared.table, &statement)
                    .map_err(|refusal| ExecuteError::Unsupported {
                        reason: refusal.reason,
                    })?;
                Ok((statement, classification))
            });
        let (statement, classification) = match prepared {
            Ok(prepared) => prepared,
            Err(failure) => {
                // A refused or unsplittable line ends its script, so no later line runs.
                script.statements.clear();
                return Some(Err(failure));
            }
        };
        let prepared = Prepared {
            sql: script.src[statement.range.clone()].to_owned(),
            column_count: None,
            classification: classification.clone(),
        };
        script.current = Some((statement, classification));
        Some(Ok(prepared))
    }

    async fn is_last(script: &mut RedisScript) -> bool {
        script.statements.is_empty()
    }

    async fn execute(
        script: &mut RedisScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, RedisStream), ExecuteError> {
        let (statement, classification) =
            script.current.take().ok_or(ExecuteError::SessionClosed)?;
        let shared = &script.shared;
        let entry = shared.table.entry(&statement.args);
        let unprobeable = entry.is_some_and(|e| shared.unprobeable.contains(&e.name));
        let level = match (script.gated, shared.enforcement) {
            (true, None) => Some(ReadOnlyEnforcement::BestEffort),
            (_, level) => level,
        };
        if let Some(refusal) = gate(&classification, unprobeable, level) {
            return Err(refusal);
        }
        if script.gated && changes_session(entry.map(|e| e.name.as_str()), &statement.args) {
            return Err(refused("this command changes the session's state"));
        }
        let mut cmd = Cmd::new();
        for word in &statement.args {
            cmd.arg(word.as_slice());
        }
        // A server that refuses the session's writes itself leaves none in doubt.
        let may_write = classification.writes != Writes::No
            && shared.enforcement != Some(ReadOnlyEnforcement::Database);
        let name = statement.args.first().map_or(&[][..], Vec::as_slice);
        let reply = shared
            .statement(&cmd, name, may_write)
            .await
            .map_err(|failure| shared.failed(failure))?;
        shared.track(&statement.args, &reply, may_write).await;
        // The ACL fencing a command that may write is the read-only session working as meant.
        if let Value::ServerError(e) = &reply
            && e.code() == "NOPERM"
            && shared.enforcement.is_some()
            && matches!(classification.writes, Writes::Yes | Writes::Unknown)
        {
            return Err(ExecuteError::read_only(e.details().unwrap_or(e.code())));
        }
        // A write's integer is also its count, so `DEL` reads as rows affected beside its row.
        let writes = entry.is_some_and(|e| e.has_flag("write"));
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "Value has too many variants to list; the rest share one arm"
        )]
        let affected = match reply {
            Value::Int(n) if writes => u64::try_from(n).ok(),
            _ => None,
        };
        // A parked reply keeps every row for `extend`; otherwise rows past the cap are not shaped.
        let cap = match limits.on_truncate {
            OnTruncate::Park => None,
            OnTruncate::Drain | OnTruncate::Close => limits.max_rows,
        };
        let unsaved = saved_nothing(&shared.table, &statement.args, &reply);
        let shaped = reply_to_rows(reply, cap).map_err(|e| {
            let failure = shape_failure(e);
            if unsaved {
                failure.saving_nothing()
            } else {
                failure
            }
        })?;
        let (columns, stream) = RedisStream::new(shaped, limits, affected);
        if limits.on_truncate == OnTruncate::Close && stream.truncated() {
            shared.end("the result was cut short and on_truncate is Close".to_owned());
        }
        Ok((columns, stream))
    }

    async fn next_event(stream: &mut RedisStream) -> Result<StreamItem, ExecuteError> {
        Ok(stream.next_event())
    }

    fn extend(stream: &mut RedisStream, more: Option<u64>) -> Result<(), ExtendError> {
        stream.extend(more)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::redis(Arc::clone(&self.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        self.cancel.spend();
        // Nothing is asked of the server here: a question would wait behind a dropped command.
        if self.shared.unanswered.lost() {
            self.shared.end(LOST.to_owned());
        }
        self.shared
            .connection()
            .map(drop)
            .map_err(|failure| self.shared.failed(failure))
    }

    async fn close(self) -> Result<(), ExecuteError> {
        let shared = &self.shared;
        let lost = shared.unanswered.lost();
        if !shared.unanswered.take() {
            shared.end("the session was closed".to_owned());
            return Ok(());
        }
        // The first reason stands, so an earlier end keeps its own.
        shared.end(if lost { LOST } else { GIVEN_UP }.to_owned());
        let reason = shared.ended.borrow().clone();
        Err(ExecuteError::answer_lost(
            reason.unwrap_or_else(|| LOST.to_owned()),
            false,
        ))
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        self.shared.schemas().await
    }

    async fn relations(&mut self, _schema: &str) -> Result<RelationList, IntrospectError> {
        Err(IntrospectError::Unsupported { what: NO_TABLES })
    }

    async fn columns(&mut self, _rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        Err(IntrospectError::Unsupported { what: NO_TABLES })
    }

    fn read_only_level(&self, _requested: bool) -> Option<ReadOnlyEnforcement> {
        self.shared.enforcement
    }
}

/// A reply that is not rows, as the statement's failure.
fn shape_failure(e: ShapeError) -> ExecuteError {
    match e {
        ShapeError::Server { code, message } => {
            let redirected = matches!(code.as_str(), "MOVED" | "ASK");
            // A bare code has no message, and the code alone then says what failed.
            let message = if message.is_empty() {
                code.clone()
            } else {
                message
            };
            let mut failure = ExecuteError::database(code, message);
            if redirected && let ExecuteError::Database { hint, .. } = &mut failure {
                *hint = Some("cluster mode is not supported".to_owned());
            }
            failure
        }
        other @ (ShapeError::Push | ShapeError::Unknown) => {
            ExecuteError::unreadable(other.to_string(), false)
        }
    }
}

/// `ServerInfo` from a `HELLO 3` reply: `server` names the flavor, `version` must be 7.0 or later.
pub(crate) fn server_info(hello: &Value) -> Result<ServerInfo, String> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Value has too many variants to list; the rest share one arm"
    )]
    let field = |name: &str| match hello {
        Value::Map(pairs) => pairs
            .iter()
            .find(|(k, _)| text_of(k).as_deref() == Some(name))
            .and_then(|(_, v)| text_of(v)),
        _ => None,
    };
    let flavor = match field("server").as_deref() {
        Some("valkey") => Flavor::Valkey,
        _ => Flavor::Redis,
    };
    let text = field("version").ok_or("the server's HELLO reply names no version")?;
    let version = version_of(&text).ok_or_else(|| format!("unexpected server version {text:?}"))?;
    if version < OLDEST {
        return Err(too_old(&format!("version {text}")));
    }
    Ok(ServerInfo { flavor, version })
}

fn too_old(what: &str) -> String {
    format!("the server runs {what}, and Dbento needs Redis 7.0 or later")
}

pub(super) fn text_of(value: &Value) -> Option<String> {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Value has too many variants to list; the rest share one arm"
    )]
    match value {
        Value::BulkString(bytes) => String::from_utf8(bytes.clone()).ok(),
        Value::SimpleString(text) => Some(text.clone()),
        Value::VerbatimString { text, .. } => Some(text.clone()),
        _ => None,
    }
}

/// Major, minor and patch of a version such as "9.0.7" or "7.2.0-rc1".
fn version_of(text: &str) -> Option<(u16, u16, u16)> {
    let mut parts = text.split(['.', '-']).map(|p| p.parse::<u16>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// The client for `conn`: RESP3, so redis-rs's own `HELLO 3` carries the login, and the DB index.
pub(crate) fn client(
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<Client, ConnectError> {
    let host = conn.host().unwrap_or("127.0.0.1").to_owned();
    let port = conn.port().unwrap_or(6379);
    let addr = match conn.tls() {
        Some(TlsMode::Verify) => ConnectionAddr::TcpTls {
            host,
            port,
            insecure: false,
            tls_params: None,
        },
        _ => ConnectionAddr::Tcp(host, port),
    };
    let invalid = |e: RedisError| ConnectError::open(format!("{}: {e}", conn.display_target()));
    let info = addr
        .into_connection_info()
        .map_err(invalid)?
        .set_redis_settings(redis_settings(conn, secret)?);
    match tls_certificates(conn, ca, passphrase)? {
        Some(certs) => {
            Client::build_with_tls(info, certs).map_err(|e| tls_error(conn, e.to_string()))
        }
        None => Client::open(info).map_err(invalid),
    }
}

/// RESP3, the DB index, the login and the library name, as `client` sets them.
fn redis_settings(
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
) -> Result<RedisConnectionInfo, ConnectError> {
    let mut settings = RedisConnectionInfo::default()
        .set_protocol(ProtocolVersion::RESP3)
        .set_db(i64::from(db_index(conn)?))
        .set_lib_name("dbento", env!("CARGO_PKG_VERSION"));
    if let Some(user) = conn.user() {
        settings = settings.set_username(user);
    }
    if let Some(secret) = secret {
        settings = settings.set_password(secret.expose());
    }
    Ok(settings)
}

/// A connection over an SSH channel or a proxied stream to the configured host, wrapped in
/// TLS naming that host under `tls = "verify"`. redis-rs keeps its own driver guard private,
/// so the driver is spawned here and its handle returned for the session to abort.
async fn tunneled(
    dialer: &Dialer,
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
    config: AsyncConnectionConfig,
) -> Result<(MultiplexedConnection, tokio::task::JoinHandle<()>), ConnectError> {
    let target = conn.display_target();
    let host = conn.host().unwrap_or("127.0.0.1");
    let channel = dial(dialer, host, conn.port().unwrap_or(6379))
        .await
        .map_err(|e| match e {
            DialError::Io(e) => ConnectError::Open {
                message: format!("{target}: {e}"),
                cause: io_cause(&e),
            },
            DialError::Route(e) => e,
        })?;
    let settings = redis_settings(conn, secret)?;
    let failed = |e| dial_error(conn, &target, e);
    // The plain and TLS streams give two driver types, so each branch spawns its own.
    if conn.tls() == Some(TlsMode::Verify) {
        let stream = tls_wrap(conn, ca, passphrase, channel).await?;
        let (connection, driver) =
            MultiplexedConnection::new_with_config(&settings, stream, config)
                .await
                .map_err(failed)?;
        Ok((connection, tokio::spawn(driver)))
    } else {
        let (connection, driver) =
            MultiplexedConnection::new_with_config(&settings, channel, config)
                .await
                .map_err(failed)?;
        Ok((connection, tokio::spawn(driver)))
    }
}

/// The connection's DB index, 0 when it names none.
fn db_index(conn: &ConnectionConfig) -> Result<u32, ConnectError> {
    let db = conn.database().unwrap_or("0");
    db.parse::<u32>().map_err(|_| {
        ConnectError::open(format!(
            "{}: `{db}` is not a DB index",
            conn.display_target()
        ))
    })
}

/// The CA and client pair under `tls = "verify"`, PEM-encoded as redis-rs takes them; `None`
/// when neither is set. A `tls_ca` replaces the OS roots, as redis-rs builds an empty store.
fn tls_certificates(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<Option<TlsCertificates>, ConnectError> {
    if conn.tls() != Some(TlsMode::Verify) {
        return Ok(None);
    }
    let root_cert = tls_ca(conn, ca)?.map(|(bytes, _)| bytes);
    // client_auth answers Some only when both paths are set.
    let client_tls = match (
        client_auth(conn, passphrase)?,
        conn.tls_cert(),
        conn.tls_key(),
    ) {
        (Some((chain, key)), Some(cert_path), Some(key_path)) => {
            let mut client_cert = String::new();
            for cert in &chain {
                client_cert.push_str(
                    &pem::encode_string("CERTIFICATE", LineEnding::LF, cert.as_ref()).map_err(
                        |e| tls_file_error(conn, TlsSetting::Cert, cert_path, e.to_string()),
                    )?,
                );
            }
            let client_key =
                key_pem(&key).map_err(|e| tls_file_error(conn, TlsSetting::Key, key_path, e))?;
            Some(ClientTlsConfig {
                client_cert: client_cert.into_bytes(),
                client_key: client_key.into_bytes(),
            })
        }
        _ => None,
    };
    if root_cert.is_none() && client_tls.is_none() {
        return Ok(None);
    }
    Ok(Some(TlsCertificates {
        client_tls,
        root_cert,
    }))
}

/// A `tls_ca` file's PEM bytes and the certificates parsed from them.
type CaFile = (Vec<u8>, Vec<CertificateDer<'static>>);

/// The `tls_ca` bytes bound at release and their certificates, `None` when `tls_ca` is unset;
/// missing or empty bytes are a `Tls` error.
fn tls_ca(conn: &ConnectionConfig, ca: Option<&CaPem>) -> Result<Option<CaFile>, ConnectError> {
    Ok(ca_certificates(conn, ca)?
        .zip(ca)
        .map(|(certs, ca)| (ca.bytes().to_vec(), certs)))
}

/// Why the system root store failed to load, without the file it names: `SSL_CERT_FILE` can
/// point at a user's own file.
fn native_roots_reason(e: &rustls_native_certs::Error) -> String {
    if let rustls_native_certs::ErrorKind::Io { inner, .. } = &e.kind {
        format!("{}: {inner}", e.context)
    } else {
        e.to_string()
    }
}

/// The rustls client config redis-rs would build for `conn` under `tls = "verify"`: the
/// `tls_ca` certificates alone when set, else the OS roots, plus the client pair when given.
fn tls_config(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<rustls::ClientConfig, ConnectError> {
    let fail = |e: String| tls_error(conn, e);
    let mut roots = rustls::RootCertStore::empty();
    let certs = match tls_ca(conn, ca)? {
        Some((_, certs)) => certs,
        // Like redis-rs, any certificate the OS store fails to load fails the connect.
        None => {
            let native = rustls_native_certs::load_native_certs();
            if let Some(e) = native.errors.first() {
                return Err(fail(format!(
                    "the system root certificates: {}",
                    native_roots_reason(e)
                )));
            }
            native.certs
        }
    };
    for cert in certs {
        roots
            .add(cert)
            .map_err(|e| fail(format!("a trusted root certificate: {e}")))?;
    }
    let builder =
        rustls::ClientConfig::builder_with_provider(Arc::new(crate::tls::ring_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| fail(e.to_string()))?
            .with_root_certificates(roots);
    match client_auth(conn, passphrase)? {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|e| fail(e.to_string())),
        None => Ok(builder.with_no_client_auth()),
    }
}

/// TLS over `stream` under the configured host; a failed handshake is `Tls` naming both ways out.
pub(super) async fn tls_wrap<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
    stream: S,
) -> Result<TlsStream<S>, ConnectError> {
    let config = tls_config(conn, ca, passphrase)?;
    let target = conn.display_target();
    let host = conn.host().unwrap_or("127.0.0.1").to_owned();
    let name = ServerName::try_from(host)
        .map_err(|e| tls_error(conn, format!("{target}: {e}; {TLS_WAYS_OUT}")))?;
    TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await
        .map_err(|e| {
            let cause = e
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .map_or_else(|| e.to_string(), ToString::to_string);
            tls_error(conn, format!("{target}: {cause}; {TLS_WAYS_OUT}"))
        })
}

/// `f`, or a failed connect when it has not finished within `CONNECT_TIMEOUT`.
async fn within<T>(target: &str, f: impl Future<Output = T>) -> Result<T, ConnectError> {
    tokio::time::timeout(CONNECT_TIMEOUT, f)
        .await
        .map_err(|_| ConnectError::Open {
            message: format!(
                "{target}: the server did not answer within {} s",
                CONNECT_TIMEOUT.as_secs()
            ),
            cause: ConnectReason::TimedOut {
                after: CONNECT_TIMEOUT,
            },
        })
}

/// One connect-time call; an error reply fails the connect like a transport error, and an ACL
/// refusal names the `+grant` the user lacks.
async fn handshake(
    target: &str,
    conn: &mut MultiplexedConnection,
    cmd: &Cmd,
    grant: &str,
) -> Result<Value, ConnectError> {
    match within(target, conn.send_packed_command(cmd)).await? {
        Ok(Value::ServerError(e)) if e.code() == "NOPERM" => Err(ConnectError::open(format!(
            "{target}: the user may not run {}, which Dbento needs: grant it with +{grant}",
            grant.to_uppercase()
        ))),
        Ok(Value::ServerError(e)) => Err(ConnectError::Open {
            message: format!("{target}: {} {}", e.code(), e.details().unwrap_or_default()),
            cause: server_cause(Some(e.code())),
        }),
        Ok(value) => Ok(value),
        Err(e) => Err(open_error(target, e)),
    }
}

/// The cause an error reply's code names.
fn server_cause(code: Option<&str>) -> ConnectReason {
    match code {
        Some("WRONGPASS" | "NOAUTH") => ConnectReason::LoginRefused,
        _ => ConnectReason::Other,
    }
}

// The server's own words never hold the password, so `detail` is safe to show.
fn open_error(target: &str, e: RedisError) -> ConnectError {
    let cause = server_cause(e.code());
    if cause == ConnectReason::LoginRefused {
        return ConnectError::Open {
            message: format!(
                "{target}: the server refused the login ({}): {}",
                e.code().unwrap_or_default(),
                e.detail().unwrap_or_default()
            ),
            cause,
        };
    }
    if e.kind() == ErrorKind::RESP3NotSupported {
        return ConnectError::Unsupported {
            reason: format!("{target}: {}", too_old("a version before 6.0")),
        };
    }
    // redis-rs bounds its own connect too, by the same limit.
    let cause = if e.is_timeout() {
        ConnectReason::TimedOut {
            after: CONNECT_TIMEOUT,
        }
    } else {
        stored::<std::io::Error>(&e).map_or(ConnectReason::Other, io_cause)
    };
    ConnectError::Open {
        message: format!("{target}: {e}"),
        cause,
    }
}

/// A failed dial: a rustls failure under `tls = "verify"` is `Tls` naming both ways out; anything
/// else is `Open` naming the target.
fn dial_error(conn: &ConnectionConfig, target: &str, e: RedisError) -> ConnectError {
    match rustls_cause(&e) {
        Some(cause) if conn.tls() == Some(TlsMode::Verify) => {
            tls_error(conn, format!("{target}: {cause}; {TLS_WAYS_OUT}"))
        }
        _ => open_error(target, e),
    }
}

/// The `T` that `e` keeps. `source()` alone hides it: it yields the `Arc` that holds it.
fn stored<T: std::error::Error + 'static>(e: &RedisError) -> Option<&T> {
    type Stored = std::sync::Arc<dyn std::error::Error + Send + Sync>;
    let inner: &(dyn std::error::Error + 'static) =
        &**std::error::Error::source(e)?.downcast_ref::<Stored>()?;
    inner.downcast_ref::<T>()
}

/// The rustls error behind `e`, stored directly (a config failure) or inside an `io::Error`
/// (a handshake failure).
pub(super) fn rustls_cause(e: &RedisError) -> Option<&rustls::Error> {
    stored::<rustls::Error>(e).or_else(|| {
        stored::<std::io::Error>(e)?
            .get_ref()?
            .downcast_ref::<rustls::Error>()
    })
}

#[cfg(test)]
mod tests;
