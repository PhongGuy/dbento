//! The MongoDB session: a `Driver` on tokio with no connection thread, since the client,
//! the script's statements and the stream's cursor all live on the caller's runtime. A write's
//! first reply is awaited on a task of that runtime, so a dropped write still ends and reports.

use std::collections::{BTreeSet, VecDeque};
use std::future::IntoFuture;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bson::{Bson, Document, RawDocumentBuf, doc};
use mongodb::Client;
use mongodb::action::Action;
use mongodb::error::{Error, ErrorKind};
use mongodb::options::{ClientOptions, ResolverConfig, Socks5Proxy, Tls};
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinError, JoinHandle};

use super::catalog;
use super::classify::mongo_classification;
use super::columns::decode;
use super::exec::{
    command_error, command_failure, proving_refusals, read_preference, refused_with, reply_failure,
    rows_affected, sendable, write_failure,
};
use super::parse::{MongoMethod, MongoOp, MongoStatement, SyntaxError, parse_script};
use super::stream::{MongoStream, counted, is_cursor, with_batch_size};
use super::uri::driver_syntax;
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::session::{
    CancelHandle, Classification, ConnectError, ConnectParams, ConnectReason, DRAIN_CAP, Driver,
    ExecuteError, ExtendError, Flavor, Limits, Prepared, ReadOnlyEnforcement, ServerInfo,
    StreamItem, TlsSetting, Writes,
};
use crate::ssh::Dialer;
use crate::ssh::socks::SocksEndpoint;
use crate::value::ColumnInfo;
use crate::workspace::ConnectionConfig;

pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long past the statement timeout a cursor may wait, so the server's own code 50 wins when
/// it comes at all.
const DEADLINE_GRACE: Duration = Duration::from_secs(1);

/// The reader set of research A; a user holding only these has every write refused (research B).
pub(crate) const READER_ACTIONS: [&str; 11] = [
    "changeStream",
    "collStats",
    "dbHash",
    "dbStats",
    "find",
    "killCursors",
    "listCollections",
    "listDatabases",
    "listIndexes",
    "listSearchIndexes",
    "planCacheRead",
];

/// What the session, its script and its stream all see.
pub(crate) struct Shared {
    /// The current database: the URI's until a `use`.
    pub(super) database: Mutex<String>,
    pub(super) enforcement: Option<ReadOnlyEnforcement>,
    pub(super) timeout: Option<Duration>,
    pub(super) closed: AtomicBool,
    pub(super) settings_changed: AtomicBool,
    /// How long a settle or the next statement waits on a write left running.
    drain: Duration,
    /// A write's first step that runs on after its execute stopped waiting for it.
    pending: Mutex<Option<Pending>>,
    /// That write's failure, or one a dropped stream had yet to tell; the next settle or close
    /// reports it once.
    owed: Mutex<Option<ExecuteError>>,
}

/// A parked write: its outcome, and the handle that stops its task past the drain bound.
struct Pending {
    outcome: Pin<Box<dyn Future<Output = Result<(), ExecuteError>> + Send>>,
    abort: AbortHandle,
}

/// Parks a spawned step's task when its execute is dropped, cancelled or timed out.
struct Waiting<'a, T: Send + 'static> {
    shared: &'a Shared,
    handle: Option<JoinHandle<Result<T, ExecuteError>>>,
}

impl<T: Send + 'static> Drop for Waiting<'_, T> {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let abort = handle.abort_handle();
            let outcome = Box::pin(async move { joined(handle.await).map(drop) });
            *lock(&self.shared.pending) = Some(Pending { outcome, abort });
        }
    }
}

/// Puts a parked write back when the wait on it is itself dropped.
struct Held<'a> {
    shared: &'a Shared,
    pending: Option<Pending>,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            *lock(&self.shared.pending) = Some(pending);
        }
    }
}

fn lock<T>(slot: &Mutex<T>) -> MutexGuard<'_, T> {
    slot.lock().unwrap_or_else(|e| e.into_inner())
}

/// A task's own answer; a task that panicked or was stopped answers as a driver failure.
fn joined<T>(answer: Result<Result<T, ExecuteError>, JoinError>) -> Result<T, ExecuteError> {
    answer.unwrap_or_else(|e| Err(ExecuteError::database("driver", e.to_string())))
}

pub(crate) struct MongoDriver {
    pub(super) client: Client,
    /// The loopback SOCKS5 server a tunnelled client dials through; declared after `client`
    /// so the client shuts down before its proxy goes away.
    pub(super) socks: Option<SocksEndpoint>,
    pub(super) server: ServerInfo,
    pub(super) uri_database: String,
    pub(super) shared: Arc<Shared>,
    pub(super) cancel: Arc<MongoCancel>,
}

/// The parsed statements of one script; `current` is the one prepared and not yet run.
pub(crate) struct MongoScript {
    client: Client,
    shared: Arc<Shared>,
    cancel: Arc<MongoCancel>,
    src: String,
    statements: VecDeque<Result<MongoStatement, SyntaxError>>,
    current: Option<(MongoStatement, Classification)>,
}

/// Cancels by generation: `cancel` bumps it, a prepare, `settle` and a delivered cancel spend it.
#[derive(Debug)]
pub(crate) struct MongoCancel {
    generation: watch::Sender<u64>,
    spent: AtomicU64,
}

impl MongoCancel {
    pub(crate) fn new() -> Self {
        MongoCancel {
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

impl Shared {
    pub(super) fn new(
        database: String,
        enforcement: Option<ReadOnlyEnforcement>,
        timeout: Option<Duration>,
        drain: Duration,
    ) -> Self {
        Shared {
            database: Mutex::new(database),
            enforcement,
            timeout,
            closed: AtomicBool::new(false),
            settings_changed: AtomicBool::new(false),
            drain,
            pending: Mutex::new(None),
            owed: Mutex::new(None),
        }
    }

    fn current_database(&self) -> MutexGuard<'_, String> {
        lock(&self.database)
    }

    /// Runs a read's first step inline. A write's runs on its own task, since dropping the
    /// driver's future mid-write would lose its outcome; a caller that stops waiting parks it.
    pub(super) async fn first_step<T: Send + 'static>(
        &self,
        writes: Writes,
        step: impl Future<Output = Result<T, ExecuteError>> + Send + 'static,
    ) -> Result<T, ExecuteError> {
        if matches!(writes, Writes::No) {
            return step.await;
        }
        let mut waiting = Waiting {
            shared: self,
            handle: None,
        };
        let answer = waiting.handle.insert(tokio::spawn(step)).await;
        waiting.handle = None;
        joined(answer)
    }

    /// Waits up to the drain bound for a parked write and owes its failure. Past the bound its
    /// fate is unknown: the task is stopped, though not the server's op, and the session closes.
    pub(super) async fn drain(&self) -> Result<(), ExecuteError> {
        let mut held = Held {
            shared: self,
            pending: lock(&self.pending).take(),
        };
        let Some(pending) = held.pending.as_mut() else {
            return Ok(());
        };
        let ended = tokio::time::timeout(self.drain, &mut pending.outcome).await;
        let Some(pending) = held.pending.take() else {
            return Ok(());
        };
        match ended {
            Ok(outcome) => {
                if let Err(failure) = outcome {
                    self.owe(failure);
                }
                Ok(())
            }
            Err(_) => {
                pending.abort.abort();
                self.closed.store(true, Ordering::Relaxed);
                Err(ExecuteError::SessionClosed)
            }
        }
    }

    /// `drain` before the next statement runs. A parked write that lost the server closed the
    /// session, so nothing may run after it and read as proof that it ended.
    async fn drain_first(&self) -> Result<(), ExecuteError> {
        self.drain().await?;
        if self.closed.load(Ordering::Relaxed) {
            // The write may know that it was never sent; an older failure stays owed.
            let own = lock(&self.owed).take_if(|e| e.closes_session());
            return Err(own.unwrap_or(ExecuteError::SessionClosed));
        }
        Ok(())
    }

    /// Keeps a failure nobody read, unless an older one is still owed.
    pub(super) fn owe(&self, failure: ExecuteError) {
        lock(&self.owed).get_or_insert(failure);
    }

    /// The failure a parked write left, once.
    pub(super) fn take_owed(&self) -> Option<ExecuteError> {
        lock(&self.owed).take()
    }

    /// The database `statement` runs on: its own `getSiblingDB`, else the current one.
    fn database_of(&self, statement: &MongoStatement) -> String {
        match &statement.db {
            Some(name) => name.clone(),
            None => self.current_database().clone(),
        }
    }

    /// What a failed command means; a failure that lost the server closes the session.
    pub(super) fn failure(&self, e: Error, writes: Writes) -> ExecuteError {
        let failure = command_error(e, writes, self.enforcement.is_some());
        if failure.closes_session() {
            self.closed.store(true, Ordering::Relaxed);
        }
        failure
    }

    /// `f`, dropped at the statement timeout plus a grace. `maxTimeMS` does not reach the waits of
    /// a tailable cursor or a change stream, so only the client can end those. Dropping a cursor
    /// kills it. A `$out` or `$merge` aggregate does come through here, and `maxTimeMS` normally
    /// stops it first; past the grace it may have written part, as `Timeout`'s message says.
    pub(super) async fn deadline<F: Future>(&self, f: F) -> Result<F::Output, ExecuteError> {
        let Some(limit) = self.timeout else {
            return Ok(f.await);
        };
        tokio::time::timeout(limit + DEADLINE_GRACE, f)
            .await
            .map_err(|_| ExecuteError::Timeout)
    }
}

impl MongoDriver {
    pub(crate) fn server(&self) -> ServerInfo {
        self.server
    }

    /// How this session's writes are refused; `BestEffort` until privileges prove otherwise.
    pub(crate) fn enforcement(&self) -> ReadOnlyEnforcement {
        self.shared
            .enforcement
            .unwrap_or(ReadOnlyEnforcement::BestEffort)
    }

    /// The SOCKS5 port a tunnelled session's client dials through.
    pub(crate) fn proxy_port(&self) -> Option<u16> {
        self.socks.as_ref().map(SocksEndpoint::port)
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.shared.settings_changed.load(Ordering::Relaxed)
    }

    /// The `use` target, when it is not the URI's database; the driver keeps it, not the server.
    pub(crate) fn moved_database(&self) -> Option<String> {
        let current = self.shared.current_database();
        (*current != self.uri_database).then(|| current.clone())
    }
}

impl Driver for MongoDriver {
    type Script = MongoScript;
    type Stream = MongoStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        let uri = conn.uri().unwrap_or_default();
        driver_syntax(uri).map_err(|reason| {
            ConnectError::open(format!("connection `{}`: {reason}", conn.name()))
        })?;
        // A routed client reaches every member, seed or advertised, through a SOCKS5 server
        // that dials over the SSH link or the proxy, so member names resolve on that side.
        let socks = match &params.dialer {
            Dialer::Ssh(_) => Some(SocksEndpoint::start(params.dialer.clone()).await.map_err(
                |e| ConnectError::SshTunnel {
                    message: format!("cannot open the local SOCKS endpoint for MongoDB: {e}"),
                },
            )?),
            Dialer::Proxy(_) => Some(SocksEndpoint::start(params.dialer.clone()).await.map_err(
                |e| {
                    ConnectError::open(format!(
                        "cannot open the local SOCKS endpoint for MongoDB: {e}"
                    ))
                },
            )?),
            Dialer::Direct => None,
        };
        // A failure reads the endpoint's refusal as it stands then, so the error names the
        // member the route could not reach rather than the driver's selection timeout.
        let refusal = || socks.as_ref().and_then(Refusal::of);
        let route = Route::of(&params.dialer);
        let fail = |e| connect_error(conn, refusal(), &route, e);
        // Open refused a password and the syntax check just refused text the driver would quote,
        // so neither this text nor an error built from it carries one.
        let mut parse = ClientOptions::parse(uri);
        if let Some(addr) = params.mongo_dns {
            parse = parse.resolver_config(ResolverConfig::name_server(addr));
        }
        let mut options = parse.await.map_err(|e| {
            if socks.is_some() && matches!(*e.kind, ErrorKind::DnsResolve { .. }) {
                srv_error(conn, &route, &e.kind)
            } else {
                fail(e)
            }
        })?;
        options.app_name = Some("dbento".to_owned());
        let limit = fill_timeouts(&mut options);
        if let Some(credential) = &mut options.credential {
            credential.password = params.secret.map(|s| s.expose().to_owned());
        }
        resolve_tls_paths(&mut options, params.ws_dir);
        // From here on a refused TLS file is reported apart from its path.
        let (ca_file, cert_key_file) = match &options.tls {
            Some(Tls::Enabled(tls)) => (tls.ca_file_path.clone(), tls.cert_key_file_path.clone()),
            Some(Tls::Disabled) | None => (None, None),
        };
        let fail = |e| name_tls_file(fail(e), ca_file.as_deref(), cert_key_file.as_deref());
        if let Some(ep) = &socks {
            options.socks5_proxy = Some(proxy_of(ep));
        }
        // Building the client does no network I/O; with rustls the only file it opens is the
        // certificate key file, so an I/O error here is that file failing to open.
        let client =
            Client::with_options(options).map_err(|e| match (&*e.kind, &cert_key_file) {
                (ErrorKind::Io(io), Some(path)) => cert_key_file_error(conn, path, io),
                _ => fail(e),
            })?;

        // These commands need no privileges, so an unauthenticated session gets this far and
        // its empty privilege list reads as `BestEffort`.
        let admin = client.database("admin");
        let handshake = async {
            admin.run_command(doc! { "ping": 1 }).await.map_err(fail)?;
            let build = admin
                .run_command(doc! { "buildInfo": 1 })
                .await
                .map_err(fail)?;
            let enforcement = if params.read_only {
                let status = admin
                    .run_command(doc! { "connectionStatus": 1, "showPrivileges": true })
                    .await
                    .map_err(fail)?;
                Some(enforcement_of(&privilege_actions(&status)))
            } else {
                None
            };
            Ok((build, enforcement))
        };
        // The handshake's own errors ride inside, so only `within`'s timeout can become the
        // recorded refusal.
        let (build, enforcement) =
            within(limit, conn.display_target(), async { Ok(handshake.await) })
                .await
                .map_err(|timeout| refusal().map_or(timeout, Refusal::into_error))??;

        let text = build.get_str("version").ok();
        let version = text.and_then(version_of).ok_or_else(|| {
            ConnectError::open(format!(
                "{}: unexpected server version {text:?}",
                conn.display_target()
            ))
        })?;
        let database = conn.database().unwrap_or_default().to_owned();
        Ok(MongoDriver {
            client,
            socks,
            server: ServerInfo {
                flavor: Flavor::MongoDb,
                version,
            },
            uri_database: database.clone(),
            shared: Arc::new(Shared::new(
                database,
                enforcement,
                params.timeout,
                params.bounds.drain.unwrap_or(DRAIN_CAP),
            )),
            cancel: Arc::new(MongoCancel::new()),
        })
    }

    fn start_script(&mut self, sql: &str) -> MongoScript {
        MongoScript {
            client: self.client.clone(),
            shared: Arc::clone(&self.shared),
            cancel: Arc::clone(&self.cancel),
            src: sql.to_owned(),
            statements: parse_script(sql).into(),
            current: None,
        }
    }

    async fn prepare_next(script: &mut MongoScript) -> Option<Result<Prepared, ExecuteError>> {
        let next = script.statements.pop_front()?;
        // Cancels issued before this statement are spent; a later one stops it before it is sent.
        script.cancel.spend();
        let parsed = if script.shared.closed.load(Ordering::Relaxed) {
            Err(ExecuteError::SessionClosed)
        } else {
            next.map_err(|e| ExecuteError::Syntax {
                message: e.message,
                offset: e.offset,
            })
        };
        let statement = match parsed {
            Ok(statement) => statement,
            Err(failure) => {
                // A failure ends the script, so a caller that keeps asking never reaches a
                // later statement.
                script.statements.clear();
                return Some(Err(failure));
            }
        };
        let classification = mongo_classification(&statement.op);
        let prepared = Prepared {
            sql: script.src[statement.range.clone()].to_owned(),
            column_count: None,
            classification: classification.clone(),
        };
        script.current = Some((statement, classification));
        Some(Ok(prepared))
    }

    async fn is_last(script: &mut MongoScript) -> bool {
        script.statements.is_empty()
    }

    async fn execute(
        script: &mut MongoScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, MongoStream), ExecuteError> {
        let (statement, classification) =
            script.current.take().ok_or(ExecuteError::SessionClosed)?;
        // A write left running ends first, so this statement sees what it did. A Stop during that
        // wait answers for this statement, never sent, and leaves the write parked.
        script.cancel.guard(script.shared.drain_first()).await??;
        // The gate sits here, not in `prepare_next`, so a shell can read a refused statement's
        // classification.
        if let Some(refusal) = refused(&classification, script.shared.enforcement) {
            return Err(refusal);
        }
        if is_cursor(&statement.op) {
            let command = sendable(&statement.op, script.shared.timeout)?;
            let database = script
                .client
                .database(&script.shared.database_of(&statement));
            return MongoStream::open(
                &database,
                with_batch_size(command, limits),
                limits,
                classification.writes,
                Arc::clone(&script.shared),
                Arc::clone(&script.cancel),
            )
            .await;
        }
        let affected = match &statement.op {
            MongoOp::Use(name) => {
                *script.shared.current_database() = name.clone();
                script
                    .shared
                    .settings_changed
                    .store(true, Ordering::Relaxed);
                None
            }
            MongoOp::Method { method, .. } if reports_a_count(*method) => {
                Some(write(script, &statement, classification.writes).await?)
            }
            MongoOp::Method { .. } | MongoOp::RunCommand(_) => {
                return reply_rows(script, &statement, limits, classification.writes).await;
            }
        };
        let stream = MongoStream::finished(
            affected,
            Arc::clone(&script.shared),
            Arc::clone(&script.cancel),
        );
        Ok((Vec::new(), stream))
    }

    async fn next_event(stream: &mut MongoStream) -> Result<StreamItem, ExecuteError> {
        stream.next_event().await
    }

    fn extend(stream: &mut MongoStream, more: Option<u64>) -> Result<(), ExtendError> {
        stream.extend(more)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::mongo(Arc::clone(&self.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return Err(ExecuteError::SessionClosed);
        }
        self.shared.drain().await?;
        self.cancel.spend();
        self.shared.take_owed().map_or(Ok(()), Err)
    }

    async fn close(self) -> Result<(), ExecuteError> {
        // Only what no earlier call reported: a parked write's failure, or the cap this wait hits.
        let settled = self.shared.drain().await;
        let settled = settled.and_then(|()| self.shared.take_owed().map_or(Ok(()), Err));
        // A graceful shutdown lets a just-dropped cursor's `killCursors` finish; past the cap
        // the session ends anyway and the server reaps what is left.
        let _ = tokio::time::timeout(DRAIN_CAP, self.client.shutdown()).await;
        settled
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

/// Sends a write or DDL command and reads what it changed. An `ok: 1` reply can still carry a
/// failure, and a failure that loses the server closes the session.
async fn write(
    script: &MongoScript,
    statement: &MongoStatement,
    writes: Writes,
) -> Result<u64, ExecuteError> {
    let call = command_call(script, statement, writes)?;
    let op = statement.op.clone();
    let step = async move {
        let reply = call.await?;
        match write_failure(&op, &reply) {
            Some(failure) => Err(failure),
            None => Ok(rows_affected(&reply)),
        }
    };
    script
        .cancel
        .guard(script.shared.first_step(writes, step))
        .await?
}

/// The statement's command as a call that owns what it needs, so it can run on its own task.
fn command_call(
    script: &MongoScript,
    statement: &MongoStatement,
    writes: Writes,
) -> Result<impl Future<Output = Result<Document, ExecuteError>> + Send + 'static, ExecuteError> {
    let shared = Arc::clone(&script.shared);
    let command = sendable(&statement.op, shared.timeout)?;
    let database = script.client.database(&shared.database_of(statement));
    let proving = proving_refusals(&statement.op);
    Ok(async move {
        database
            .run_command(command)
            .optional(read_preference(&database, writes), |call, criteria| {
                call.selection_criteria(criteria)
            })
            .into_future()
            .await
            .map_err(|e| {
                let nothing_saved = refused_with(&e, proving);
                let failure = shared.failure(e, writes);
                if nothing_saved {
                    failure.saving_nothing()
                } else {
                    failure
                }
            })
    })
}

/// Runs a statement whose reply is its result, and streams that reply as a row.
async fn reply_rows(
    script: &MongoScript,
    statement: &MongoStatement,
    limits: Limits,
    writes: Writes,
) -> Result<(Vec<ColumnInfo>, MongoStream), ExecuteError> {
    let shared = &script.shared;
    let mut failure = None;
    let document = if let MongoOp::Method {
        method: MongoMethod::CountDocuments,
        ..
    } = statement.op
    {
        let command = sendable(&statement.op, shared.timeout)?;
        let database = script.client.database(&shared.database_of(statement));
        let owner = Arc::clone(shared);
        let step = async move { counted(&database, command, writes, &owner).await };
        let group = script
            .cancel
            .guard(shared.deadline(shared.first_step(writes, step)))
            .await???;
        let n = group.as_deref().map(decode).transpose()?;
        let n = n.and_then(|mut g| g.remove("n")).unwrap_or(Bson::Int32(0));
        Some(doc! { "n": n })
    } else {
        let call = command_call(script, statement, writes)?;
        let op = statement.op.clone();
        // A step left running reports only an `Err`, so a failure inside the reply is one, and
        // the reply it belongs to comes back beside it.
        let kept = Arc::new(Mutex::new(None));
        let keep = Arc::clone(&kept);
        let step = async move {
            let (document, failure) = told(&op, call.await?, writes)?;
            match failure {
                Some(failure) => {
                    *lock(&keep) = document;
                    Err(failure)
                }
                None => Ok(document),
            }
        };
        let answer = script.cancel.guard(shared.first_step(writes, step)).await?;
        match answer {
            Ok(document) => document,
            Err(e) => {
                let document = lock(&kept).take();
                if document.is_none() {
                    return Err(e);
                }
                failure = Some(e);
                document
            }
        }
    };
    let row = document
        .map(|d| RawDocumentBuf::try_from(&d))
        .transpose()
        .map_err(|e| ExecuteError::database("driver", e.to_string()));
    let opened = row.and_then(|row| {
        let (shared, cancel) = (Arc::clone(shared), Arc::clone(&script.cancel));
        MongoStream::reply(row, limits, writes, shared, cancel)
    });
    // What became of the write matters more than a reply that cannot be shown.
    match (opened, failure) {
        (Ok((columns, stream)), Some(failure)) => Ok((columns, stream.failing(failure))),
        (Err(_), Some(failure)) => Err(failure),
        (opened, None) => opened,
    }
}

/// The document `reply` shows, and the failure inside it that a `db.runCommand` tells after that
/// document. A command that cannot write shows its reply whatever its fields are called.
fn told(
    op: &MongoOp,
    reply: Document,
    writes: Writes,
) -> Result<(Option<Document>, Option<ExecuteError>), ExecuteError> {
    let failure = match op {
        MongoOp::RunCommand(_) if writes == Writes::No => return Ok((Some(reply), None)),
        MongoOp::RunCommand(command) => command_failure(command, &reply, writes),
        MongoOp::Use(_) | MongoOp::Method { .. } => None,
    };
    Ok((shown(op, reply)?, failure))
}

/// What `reply` shows as a row, if anything. A shell method fails on a failure inside an `ok: 1`
/// reply, while `db.runCommand` shows that reply before it fails, except on a timeout.
fn shown(op: &MongoOp, mut reply: Document) -> Result<Option<Document>, ExecuteError> {
    use MongoMethod::*;
    let failure = reply_failure(&reply);
    let failure = match op {
        MongoOp::RunCommand(_) => failure.filter(|f| matches!(f, ExecuteError::Timeout)),
        MongoOp::Use(_) | MongoOp::Method { .. } => failure,
    };
    if let Some(failure) = failure {
        return Err(failure);
    }
    let MongoOp::Method {
        method: FindOneAndUpdate | FindOneAndReplace | FindOneAndDelete,
        ..
    } = op
    else {
        return Ok(Some(reply));
    };
    Ok(match reply.remove("value") {
        Some(Bson::Document(document)) => Some(document),
        _ => None,
    })
}

// `findOneAnd*` also writes, but it answers with a document, not a count.
fn reports_a_count(method: MongoMethod) -> bool {
    use MongoMethod::*;
    matches!(
        method,
        InsertOne
            | InsertMany
            | UpdateOne
            | UpdateMany
            | ReplaceOne
            | DeleteOne
            | DeleteMany
            | CreateIndex
            | DropIndex
            | Drop
            | CreateCollection
            | DropDatabase
    )
}

/// Why a read-only session refuses this statement, if it does. Only `Database` lets `Unknown`
/// through, because there the server is the fence; any other level fails closed.
fn refused(
    classification: &Classification,
    enforcement: Option<ReadOnlyEnforcement>,
) -> Option<ExecuteError> {
    let message = match (enforcement?, &classification.writes) {
        (_, Writes::No) | (ReadOnlyEnforcement::Database, Writes::Unknown) => return None,
        (_, Writes::Yes) => "this statement writes",
        (_, Writes::Unknown) => {
            "Dbento cannot tell whether this command writes, and this connection's user can write"
        }
    };
    Some(ExecuteError::read_only(message).saving_nothing())
}

/// Fills the timeouts the URI left unset, whose own values stand, and gives the bound on the
/// handshake: long enough for server selection, plus a server's slowest answer.
fn fill_timeouts(options: &mut ClientOptions) -> Duration {
    let selection = *options
        .server_selection_timeout
        .get_or_insert(CONNECT_TIMEOUT);
    options.connect_timeout.get_or_insert(CONNECT_TIMEOUT);
    selection + CONNECT_TIMEOUT
}

/// `f`, or a failed connect if it has not finished within `limit`.
async fn within<T>(
    limit: Duration,
    target: String,
    f: impl Future<Output = Result<T, ConnectError>>,
) -> Result<T, ConnectError> {
    tokio::time::timeout(limit, f)
        .await
        .map_err(|_| ConnectError::Open {
            message: format!(
                "{target}: the server did not answer within {} s",
                limit.as_secs()
            ),
            cause: ConnectReason::TimedOut { after: limit },
        })?
}

/// The driver's proxy settings for `ep`: its loopback port and its login.
fn proxy_of(ep: &SocksEndpoint) -> Socks5Proxy {
    let (user, pass) = ep.credentials();
    Socks5Proxy::builder()
        .host("127.0.0.1")
        .port(ep.port())
        .authentication((user.to_owned(), pass.to_owned()))
        .build()
}

/// The vendored driver's refusal to dial a Unix-socket member while a proxy is set.
const UNIX_UNDER_PROXY: &str = "a Unix socket address cannot be reached through the proxy";

/// The vendored driver's note, in a selection timeout's topology text, that it dropped an
/// advertised socket member the connection's own hosts do not name.
const REFUSED_SOCKET: &str = "a member advertised a local socket the connection does not name";

/// How the driver reaches the deployment, which decides how a routed failure is worded.
enum Route {
    Direct,
    Ssh,
    /// The proxy's `host:port`.
    Proxy(String),
}

impl Route {
    fn of(dialer: &Dialer) -> Route {
        match dialer {
            Dialer::Direct => Route::Direct,
            Dialer::Ssh(_) => Route::Ssh,
            Dialer::Proxy(p) => Route::Proxy(p.address()),
        }
    }
}

/// What the SOCKS endpoint recorded of its last refused CONNECT.
struct Refusal {
    message: String,
    route: Option<ConnectError>,
}

impl Refusal {
    fn of(ep: &SocksEndpoint) -> Option<Refusal> {
        Some(Refusal {
            message: ep.last_refusal()?,
            route: ep.last_route_error(),
        })
    }

    /// A proxy's refusal keeps its type; anything else is the SSH tunnel's, as text.
    fn into_error(self) -> ConnectError {
        match self.route {
            Some(e @ (ConnectError::ProxyConnect { .. } | ConnectError::ProxyAuth { .. })) => e,
            Some(_) | None => ConnectError::SshTunnel {
                message: self.message,
            },
        }
    }
}

/// What a failed connect means: the endpoint's recorded refusal (a proxy's typed error, else
/// the SSH refusal) when the driver saw only a selection timeout or a proxy error, a refused
/// socket member when that error names one (worded for the route), else `open_error`.
fn connect_error(
    conn: &ConnectionConfig,
    refusal: Option<Refusal>,
    route: &Route,
    e: Error,
) -> ConnectError {
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ErrorKind has too many variants to list; the rest share one arm"
    )]
    match (refusal, &*e.kind) {
        (Some(refusal), ErrorKind::ServerSelection { .. } | ErrorKind::ProxyConnect { .. }) => {
            refusal.into_error()
        }
        // The refusal reaches here inside a selection timeout's topology text, or on its own.
        (
            None,
            ErrorKind::ServerSelection { message, .. } | ErrorKind::ProxyConnect { message, .. },
        ) if !matches!(route, Route::Direct)
            && (message.contains(UNIX_UNDER_PROXY) || message.contains(REFUSED_SOCKET)) =>
        {
            let advertised = "a member of this deployment advertised a local socket, which cannot \
                              be reached";
            match route {
                Route::Proxy(address) => ConnectError::ProxyConnect {
                    address: address.clone(),
                    message: format!(
                        "{advertised} through the proxy; the proxy reaches TCP members only"
                    ),
                    cause: ConnectReason::Other,
                },
                Route::Ssh | Route::Direct => ConnectError::SshTunnel {
                    message: format!(
                        "{advertised} over SSH; the SSH server reaches TCP members only"
                    ),
                },
            }
        }
        (None, ErrorKind::ServerSelection { message, .. })
            if matches!(route, Route::Direct) && message.contains(REFUSED_SOCKET) =>
        {
            ConnectError::open(format!(
                "{}: a member of this deployment advertised a local socket the connection \
                     does not name, so it was not dialled; name the socket in `uri` to use it",
                conn.display_target()
            ))
        }
        _ => open_error(conn, e),
    }
}

/// A routed SRV or TXT lookup that failed: it ran on this machine, so a name only the SSH
/// server's or the proxy's DNS knows fails here, and the error says where it was looked up.
fn srv_error(conn: &ConnectionConfig, route: &Route, kind: &ErrorKind) -> ConnectError {
    let not_there = match route {
        Route::Proxy(_) => "not at the proxy",
        Route::Ssh | Route::Direct => "not on the SSH server",
    };
    ConnectError::open(format!(
        "{}: the SRV and TXT records of a mongodb+srv uri are resolved on this machine, \
             {not_there}; list the hosts in a mongodb:// uri instead ({kind})",
        conn.display_target()
    ))
}

/// The cause of a failed sign-in: a refused login only when the server said so, with its code 18
/// (AuthenticationFailed). Without a password the driver fails by itself and sends no login.
fn auth_cause(e: &Error) -> ConnectReason {
    let said = std::error::Error::source(e).and_then(|e| e.downcast_ref::<Box<Error>>());
    if said.is_some_and(|e| matches!(&*e.kind, ErrorKind::Command(c) if c.code == 18)) {
        ConnectReason::LoginRefused
    } else {
        ConnectReason::Other
    }
}

// Reads `e.kind`, not `e`, because `Error`'s `Display` dumps the server's reply as hex.
fn open_error(conn: &ConnectionConfig, e: Error) -> ConnectError {
    let target = conn.display_target();
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ErrorKind has too many variants to list; the rest share one arm"
    )]
    match &*e.kind {
        ErrorKind::InvalidTlsConfig { .. } => ConnectError::Tls {
            host: target,
            message: e.kind.to_string(),
        },
        ErrorKind::Authentication { .. } => ConnectError::Open {
            message: format!(
                "{target}: {}; check the user and `authSource` in `uri`",
                e.kind
            ),
            cause: auth_cause(&e),
        },
        _ => ConnectError::open(format!("{target}: {}", e.kind)),
    }
}

/// Every action `connectionStatus` granted, on any resource; a reply without the list has none.
pub(crate) fn privilege_actions(reply: &Document) -> BTreeSet<String> {
    let privileges = reply
        .get_document("authInfo")
        .and_then(|info| info.get_array("authenticatedUserPrivileges"));
    privileges
        .into_iter()
        .flatten()
        .filter_map(|privilege| privilege.as_document()?.get_array("actions").ok())
        .flatten()
        .filter_map(|action| action.as_str().map(str::to_owned))
        .collect()
}

/// `Database` only when the server is known to refuse every write: a non-empty list wholly inside
/// the reader set. An action this list does not know might write, so it counts as one.
pub(crate) fn enforcement_of(actions: &BTreeSet<String>) -> ReadOnlyEnforcement {
    let reader = |action: &String| READER_ACTIONS.contains(&action.as_str());
    if !actions.is_empty() && actions.iter().all(reader) {
        ReadOnlyEnforcement::Database
    } else {
        ReadOnlyEnforcement::BestEffort
    }
}

/// Major, minor and patch of `buildInfo`'s version, such as "8.0.34" or "7.0.2-rc1".
pub(crate) fn version_of(text: &str) -> Option<(u16, u16, u16)> {
    let mut parts = text.split(['.', '-']).map(|p| p.parse::<u16>().ok());
    Some((parts.next()??, parts.next()??, parts.next()??))
}

/// The `tlsCertificateKeyFile` at `path` that could not be read, with `io` as the reason; a reason
/// that quotes the path is replaced so the path is only ever reported in its own field.
fn cert_key_file_error(conn: &ConnectionConfig, path: &Path, io: &std::io::Error) -> ConnectError {
    let reason = io.to_string();
    let reason = if reason.contains(&*path.to_string_lossy()) {
        "cannot be read".to_owned()
    } else {
        reason
    };
    ConnectError::TlsFile {
        host: conn.display_target(),
        setting: TlsSetting::MongoCertKeyFile,
        path: path.to_path_buf(),
        reason,
    }
}

/// `e` as a `TlsFile` error when it is the driver's refusal of the `tlsCAFile` at `ca` or the
/// `tlsCertificateKeyFile` at `cert_key`; any other error as it is.
pub(crate) fn name_tls_file(
    e: ConnectError,
    ca: Option<&Path>,
    cert_key: Option<&Path>,
) -> ConnectError {
    // The prefixes are the pinned driver's wording, each followed by the path and ": ".
    let refusals = [
        (
            "Unable to parse PEM-encoded root certificate from ",
            TlsSetting::MongoCaFile,
            ca,
        ),
        (
            "Unable to parse PEM-encoded client certificate from ",
            TlsSetting::MongoCertKeyFile,
            cert_key,
        ),
        (
            "Unable to parse PEM-encoded item from ",
            TlsSetting::MongoCertKeyFile,
            cert_key,
        ),
    ];
    let ConnectError::Tls { host, message } = &e else {
        return e;
    };
    let Some((rest, setting, path)) = refusals
        .into_iter()
        .find_map(|(prefix, setting, path)| Some((message.strip_prefix(prefix)?, setting, path)))
    else {
        return e;
    };
    let Some(path) = path else {
        return ConnectError::Tls {
            host: host.clone(),
            message: format!("the {setting} file cannot be parsed"),
        };
    };
    // A text that does not quote the known path is not trusted to be free of one.
    let reason = rest
        .strip_prefix(&*path.to_string_lossy())
        .and_then(|r| r.strip_prefix(": "))
        .map_or_else(|| "cannot be parsed".to_owned(), str::to_owned);
    ConnectError::TlsFile {
        host: host.clone(),
        setting,
        path: path.to_path_buf(),
        reason,
    }
}

/// Points relative certificate paths at the workspace folder; the URI text stays as written.
pub(crate) fn resolve_tls_paths(options: &mut ClientOptions, dir: &Path) {
    if let Some(Tls::Enabled(tls)) = &mut options.tls {
        let paths = [&mut tls.ca_file_path, &mut tls.cert_key_file_path];
        // `join` keeps an absolute path as it is.
        for path in paths.into_iter().flatten() {
            *path = dir.join(&*path);
        }
    }
}

#[cfg(test)]
mod tests;
