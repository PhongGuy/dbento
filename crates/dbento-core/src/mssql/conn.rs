//! The connection thread: it logs in, then serves one script at a time on its tiberius client,
//! cutting each response's token stream into items. It ends when the session drops its
//! request sender.

use std::cell::Cell;
use std::fmt::Display;
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::TryStreamExt as _;
use futures_util::future::{Either, select};
use tiberius::{
    Client, ColumnData, Config, DoneItem, DoneKind, QueryItem, QueryStream, ResultMetadata, Row,
    ToSql,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt as _};

use super::types::{render, wire_type};
use super::{
    ATTENTION_BOUND, CONNECT_TIMEOUT, MssqlCancel, Stop, StreamError, connect_error,
    database_error, product_version, stream_error,
};
use crate::ai_access::mssql::{MsCatalog, pass_a};
use crate::classify::mssql::{mssql_changes_settings, mssql_classification, mssql_single_query};
use crate::introspect::{quote_ident, quote_literal};
use crate::ranges::mssql_ranges;
use crate::session::{
    Classification, ConnectError, ConnectReason, DRAIN_CAP, ExecuteError, Flavor, Handed, Limits,
    OnTruncate, Outcome, Prepared, ServerInfo, TruncatedBy, Writes, io_cause,
};
use crate::ssh::Dialer;
use crate::ssh::stream::{DbStream, DialError, dial};
use crate::txn::{TxnCell, TxnError, TxnState};
use crate::value::{BatchBuilder, ColumnInfo, ResultBatch};
use crate::workspace::{Engine, HiddenColumn};

type MsClient = Client<Compat<DbStream>>;

/// TDS's CurCmd for SELECT: a counted DONE under it without metadata is a variable assignment.
const CUR_CMD_SELECT: u16 = 193;

pub(crate) enum Request {
    Script {
        sql: String,
        ctl: mpsc::UnboundedReceiver<Ctl>,
    },
    /// Answered with the drain error no caller has reported. Without `statement` only one that
    /// closed the session is, and a statement's stays owed.
    Settle {
        statement: bool,
        done: oneshot::Sender<Result<(), ExecuteError>>,
    },
    Close {
        done: oneshot::Sender<Result<(), ExecuteError>>,
    },
    /// Dbento's own SQL with `params` as @P1.., on the connection's database; every selected
    /// column must be a string type, and each row comes back as text or NULL.
    Catalog {
        sql: String,
        params: Vec<String>,
        reply: oneshot::Sender<Result<Vec<Vec<Option<String>>>, ExecuteError>>,
    },
    /// `DB_NAME()` in the session's own database, when a USE moved it off the login's.
    Moved {
        reply: oneshot::Sender<Option<String>>,
    },
    /// A transaction command on the settled session, answered once its state is published.
    Txn {
        command: TxnCommand,
        reply: oneshot::Sender<Result<(), TxnError>>,
    },
    /// The answer to a COMMIT whose caller is gone, for the thread to keep.
    UnreadCommit {
        answer: Result<(), TxnError>,
        sent: Arc<AtomicBool>,
    },
}

/// The transaction commands `Request::Txn` carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TxnCommand {
    Begin,
    Commit,
    Rollback,
}

pub(crate) enum Ctl {
    Next {
        reply: NextReply,
    },
    IsLast {
        reply: oneshot::Sender<bool>,
    },
    Execute {
        reply: oneshot::Sender<Result<Vec<ColumnInfo>, ExecuteError>>,
        events: mpsc::Sender<Event>,
        limits: Limits,
        /// Present under `OnTruncate::Park`: the thread waits on it at a row cut.
        resume: Option<mpsc::UnboundedReceiver<Option<u64>>>,
    },
}

impl Ctl {
    fn reject(self, e: ExecuteError) {
        match self {
            Ctl::Next { reply } => drop(reply.send(Some(Err(e)))),
            // A closed session runs nothing more, so nothing follows.
            Ctl::IsLast { reply } => drop(reply.send(true)),
            Ctl::Execute { reply, .. } => drop(reply.send(Err(e))),
        }
    }
}

pub(crate) enum Event {
    Batch(ResultBatch),
    Done(Outcome),
    /// A row cut under `OnTruncate::Park`: the thread holds the response until resumed.
    Parked(Outcome),
    Failed(ExecuteError),
}

/// The session's rules the thread enforces on every send.
pub(crate) struct Rules {
    pub(crate) timeout: Option<Duration>,
    /// Every send is refused or fenced; see `refusal` and `open_fence`.
    pub(crate) read_only: bool,
    /// The principal a read-only session impersonates, so the database refuses its writes.
    pub(crate) reader: Option<String>,
    /// The driver's flag, set before a batch with a USE or session SET is sent.
    pub(crate) settings_changed: Arc<AtomicBool>,
    /// The user every AI session impersonates after the main login; `reader` is then None.
    pub(crate) ai: Option<AiSwitch>,
    /// The session's transaction state, which the thread publishes when `publishes` is set.
    pub(crate) txn: TxnCell,
    /// A writable, non-AI session; a read-only fence holds a transaction the user never opened.
    pub(crate) publishes: bool,
}

/// The database user an AI session switches to for good, its connection's `ai.user`, and the
/// connection's `ai.hidden`; pass A runs as the main login first when `hidden` is non-empty.
pub(crate) struct AiSwitch {
    pub(crate) user: String,
    pub(crate) hidden: Vec<HiddenColumn>,
}

/// Starts the session's thread on a current-thread runtime of its own and waits for its
/// login and any AI switch; returns the session's request channel, its cancel, built on the
/// logged-in client, and whether the database refuses the session's writes. `host` is the
/// configured host errors name; the socket opens to `dial` through `dialer`.
pub(crate) async fn start(
    config: Config,
    host: String,
    dial: (String, u16),
    target: String,
    rules: Rules,
    dialer: Dialer,
) -> Result<Opened, ConnectError> {
    let open = |message: String| ConnectError::open(message);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| open(format!("cannot start the SQL Server runtime: {e}")))?;
    let (requests, rx) = mpsc::unbounded_channel();
    let (opened_tx, opened_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("dbento-mssql".into())
        .spawn(move || {
            runtime.block_on(async move {
                let sign_in = login(
                    config,
                    &host,
                    &dial,
                    &dialer,
                    &target,
                    rules.reader.as_deref(),
                );
                let opened = tokio::time::timeout(CONNECT_TIMEOUT, sign_in)
                    .await
                    .unwrap_or_else(|_| Err(unanswered(&target)));
                // Only the session holds the SSH link once logged in, so dropping it ends SSH.
                drop(dialer);
                match opened {
                    Ok((mut client, server, database)) => {
                        let cancel = Arc::new(MssqlCancel::new(client.attention_handle()));
                        let session = Thread {
                            cancel: Arc::clone(&cancel),
                            txn: TxnPublisher::new(rules.txn.clone(), rules.publishes),
                            refuses_writes: Cell::new(database_refuses(
                                rules.read_only,
                                rules.reader.is_some(),
                            )),
                            rules,
                            database,
                        };
                        // An AI session passes pass A as the main login, then leaves it for
                        // `ai.user` before it answers, so no AI statement ever runs as the login
                        // and nothing runs between the check and the switch.
                        let switched = match &session.rules.ai {
                            None => Ok(()),
                            Some(ai) => {
                                let mut cat = ThreadCatalog {
                                    client: &mut client,
                                    session: &session,
                                    lost: false,
                                };
                                match pass_a::run(&mut cat, &ai.hidden, &ai.user).await {
                                    Err(error) => Err(ConnectError::AiAccess { error }),
                                    Ok(()) => {
                                        let switch = become_ai(&mut client, &target, &ai.user);
                                        tokio::time::timeout(CONNECT_TIMEOUT, switch)
                                            .await
                                            .unwrap_or_else(|_| Err(unanswered(&target)))
                                            .map(|cannot| {
                                                let read_only = session.rules.read_only;
                                                session
                                                    .refuses_writes
                                                    .set(database_refuses(read_only, cannot));
                                            })
                                    }
                                }
                            }
                        };
                        let answer = switched
                            .map(|()| (server, Arc::clone(&cancel), session.refuses_writes.get()));
                        let ok = answer.is_ok();
                        if opened_tx.send(answer).is_ok() && ok {
                            serve(client, &session, rx).await;
                        }
                    }
                    Err(e) => drop(opened_tx.send(Err(e))),
                }
                // A dropped SSH channel spawns its close; let that run before the runtime goes.
                tokio::task::yield_now().await;
            });
        })
        .map_err(|e| open(format!("cannot start the SQL Server thread: {e}")))?;
    let (server, cancel, refuses_writes) = opened_rx
        .await
        .map_err(|_| open("the SQL Server thread stopped while connecting".to_owned()))??;
    Ok((requests, server, cancel, refuses_writes))
}

/// A login or switch that outran `CONNECT_TIMEOUT`.
fn unanswered(target: &str) -> ConnectError {
    ConnectError::Open {
        message: format!(
            "{target}: the server did not answer within {} s",
            CONNECT_TIMEOUT.as_secs()
        ),
        cause: ConnectReason::TimedOut {
            after: CONNECT_TIMEOUT,
        },
    }
}

/// What `start` hands the driver: the request channel, the server, the cancel, and whether
/// the database refuses the session's writes.
pub(crate) type Opened = (
    mpsc::UnboundedSender<Request>,
    ServerInfo,
    Arc<MssqlCancel>,
    bool,
);

/// The socket, the TDS login, the version and database query, and the switch to `reader` if
/// there is one; any failure names the target.
async fn login(
    config: Config,
    host: &str,
    to: &(String, u16),
    dialer: &Dialer,
    target: &str,
    reader: Option<&str>,
) -> Result<(MsClient, ServerInfo, String), ConnectError> {
    let failed = |e: &dyn Display| ConnectError::open(format!("{target}: {e}"));
    let refused = |e: tiberius::error::Error| connect_error(host, target, &e);
    let stream = dial(dialer, &to.0, to.1).await.map_err(|e| match e {
        DialError::Io(e) => ConnectError::Open {
            message: format!("{target}: {e}"),
            cause: io_cause(&e),
        },
        DialError::Route(e) => e,
    })?;
    let mut client = Client::connect(config, stream.compat_write())
        .await
        .map_err(refused)?;
    let row = client
        .simple_query("SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)), DB_NAME()")
        .await
        .map_err(refused)?
        .into_row()
        .await
        .map_err(refused)?;
    let text = row.as_ref().and_then(|r| r.get::<&str, _>(0));
    let version = text
        .and_then(product_version)
        .ok_or_else(|| failed(&format!("unexpected ProductVersion {text:?}")))?;
    let database = row
        .as_ref()
        .and_then(|r| r.get::<&str, _>(1))
        .ok_or_else(|| failed(&"DB_NAME() answered NULL"))?
        .to_owned();
    let server = ServerInfo {
        flavor: Flavor::SqlServer,
        version,
    };
    if let Some(name) = reader {
        become_reader(&mut client, target, name).await?;
    }
    Ok((client, server, database))
}

/// What the impersonated principal holds that lets it write: db_owner, then the database-wide
/// rights. The ALTER ANY and CREATE families are what db_ddladmin, db_securityadmin and
/// db_accessadmin hold; none of them has ALTER itself. Table-level grants are the DBA's.
const WRITE_RIGHTS: &str = "SELECT 0 AS r, N'db_owner' AS held WHERE IS_MEMBER('db_owner') = 1 \
     UNION ALL SELECT 1, permission_name FROM sys.fn_my_permissions(NULL, 'DATABASE') \
     WHERE permission_name IN ('INSERT', 'UPDATE', 'DELETE', 'ALTER', 'CONTROL') \
     OR permission_name LIKE 'ALTER ANY %' OR permission_name LIKE 'CREATE %' \
     ORDER BY r, held";

/// Switches to the read-only user, which must not be able to write, so a session that
/// reports the database's enforcement really has it.
async fn become_reader(
    client: &mut MsClient,
    target: &str,
    name: &str,
) -> Result<(), ConnectError> {
    let held = switch_to(client, target, name, false).await?;
    write_level(&held, false)
        .map(drop)
        .map_err(|why| switch_failed(target, name, false, &why))
}

/// Switches an AI session to `ai.user`; Ok(true) when the database then refuses its writes.
async fn become_ai(client: &mut MsClient, target: &str, name: &str) -> Result<bool, ConnectError> {
    let held = switch_to(client, target, name, true).await?;
    write_level(&held, true).map_err(|why| switch_failed(target, name, true, &why))
}

/// Impersonates `name` for the rest of the session, confirms it took, and returns what it
/// holds that lets it write. `NO REVERT` is only allowed ad hoc, hence the plain batches.
async fn switch_to(
    client: &mut MsClient,
    target: &str,
    name: &str,
    ai: bool,
) -> Result<Vec<String>, ConnectError> {
    use tiberius::error::Error;
    let failed = |why: &dyn Display| switch_failed(target, name, ai, why);
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "Error has too many variants to list; the rest share one arm"
    )]
    let refused = |e: Error| match &e {
        Error::Server(t) => failed(&format_args!("{} ({})", t.message(), t.code())),
        other => failed(other),
    };
    let switch = format!(
        "EXECUTE AS USER = {} WITH NO REVERT",
        quote_literal(Engine::Mssql, name)
    );
    client
        .simple_query(switch)
        .await
        .map_err(refused)?
        .into_results()
        .await
        .map_err(refused)?;
    let row = client
        .simple_query("SELECT USER_NAME()")
        .await
        .map_err(refused)?
        .into_row()
        .await
        .map_err(refused)?;
    let user = row.as_ref().and_then(|r| r.get::<&str, _>(0));
    if user != Some(name) {
        return Err(failed(&format_args!("the session runs as {user:?}")));
    }
    let rows = client
        .simple_query(WRITE_RIGHTS)
        .await
        .map_err(refused)?
        .into_first_result()
        .await
        .map_err(refused)?;
    Ok(rows
        .iter()
        .filter_map(|r| r.get::<&str, _>(1).map(str::to_owned))
        .collect())
}

/// WRITE_RIGHTS' `held` names: Ok(true) when the principal cannot write, so the database
/// refuses writes; Ok(false) for an AI user that can (Dbento's own refusals then); Err(why)
/// for a read_only_user that can.
fn write_level(held: &[String], ai: bool) -> Result<bool, String> {
    if held.is_empty() {
        return Ok(true);
    }
    if ai {
        return Ok(false);
    }
    let first: Vec<&str> = held.iter().take(3).map(String::as_str).collect();
    Err(format!(
        "this principal can write, so it cannot enforce read-only; it holds {} ({} in all)",
        first.join(", "),
        held.len()
    ))
}

/// Whether the database refuses the session's writes. Only a read-only session claims it, so a
/// writable AI session's denied write surfaces as the server's own permission error.
fn database_refuses(read_only: bool, cannot_write: bool) -> bool {
    read_only && cannot_write
}

/// The failed switch, naming the key it came from: "{target}: ai.user {name:?}: {why}" or
/// "{target}: read_only_user {name:?}: {why}".
fn switch_failed(target: &str, name: &str, ai: bool, why: &dyn Display) -> ConnectError {
    let key = if ai { "ai.user" } else { "read_only_user" };
    ConnectError::open(format!("{target}: {key} {name:?}: {why}"))
}

/// How long a catalog call may run before Dbento stops it with `Timeout`.
const CATALOG_BOUND: Duration = Duration::from_secs(30);

/// Runs a catalog statement without touching the user's transaction: a lock wait ends in 1222,
/// a statement error, and SET options made in dynamic SQL revert when it returns.
const CATALOG_SETTINGS: &str =
    "SET LOCK_TIMEOUT 5000; SET XACT_ABORT OFF; SET IMPLICIT_TRANSACTIONS OFF; ";

/// What the thread holds for the whole session: its cancel, its rules, the login's database,
/// which every catalog call reads, and whether the database refuses its writes.
struct Thread {
    cancel: Arc<MssqlCancel>,
    rules: Rules,
    database: String,
    /// The database refuses this read-only session's writes: a reader, or an `ai.user` that
    /// cannot write.
    refuses_writes: Cell<bool>,
    txn: TxnPublisher,
}

/// `XACT_STATE() = -1` is Failed, `@@TRANCOUNT > 0` Open, 0 Idle; with no probe, a non-zero
/// descriptor is Open and zero is Idle.
fn txn_state(descriptor: [u8; 8], probe: Option<(i32, i16)>) -> TxnState {
    match probe {
        Some((_, -1)) => TxnState::Failed,
        Some((count, _)) if count > 0 => TxnState::Open,
        Some(_) => TxnState::Idle,
        None if descriptor == [0; 8] => TxnState::Idle,
        None => TxnState::Open,
    }
}

/// The thread's side of the cell: a probe's state waits here until its response is read out,
/// so an item read ahead never sees a state from the middle of its own batch. A disabled
/// publisher leaves the cell as it was made.
struct TxnPublisher {
    cell: TxnCell,
    enabled: bool,
    probed: Cell<Option<TxnState>>,
}

impl TxnPublisher {
    fn new(cell: TxnCell, enabled: bool) -> Self {
        TxnPublisher {
            cell,
            enabled,
            probed: Cell::new(None),
        }
    }

    /// Records a probe's answer for the end of the response; publishes nothing.
    fn probed(&self, state: TxnState) {
        if self.enabled {
            self.probed.set(Some(state));
        }
    }

    /// Whether the end of a failed or stopped response still needs a probe: the publisher is
    /// on and no probe has answered for this response yet.
    fn wants_probe(&self) -> bool {
        self.enabled && self.probed.get().is_none()
    }

    /// Publishes the recorded probe answer once, else the state `descriptor` implies.
    fn response_end(&self, descriptor: [u8; 8]) {
        if self.enabled {
            let state = self
                .probed
                .take()
                .unwrap_or_else(|| txn_state(descriptor, None));
            self.cell.publish(state);
        }
    }

    /// The client is gone, so the state is Unknown from now on.
    fn lost(&self) {
        if self.enabled {
            self.probed.set(None);
            self.cell.close();
        }
    }
}

/// Pass A's catalog on the thread's client before the switch: each statement goes through
/// `catalog`, so `CATALOG_SETTINGS` and `CATALOG_BOUND` apply, and any stop, a lost client
/// included, is the error's text, which fails the check closed.
struct ThreadCatalog<'a> {
    client: &'a mut MsClient,
    session: &'a Thread,
    /// The client was lost, so no later statement is sent; each would only stall again.
    lost: bool,
}

/// What a catalog call answers once its client is lost.
const LOST: &str = "the connection to the server was lost";

/// Sends through `send` unless the client was already lost, and remembers a loss.
async fn fused(
    lost: &mut bool,
    send: impl Future<Output = Result<Result<Vec<Vec<Option<String>>>, ExecuteError>, Lost>>,
) -> Result<Vec<Vec<Option<String>>>, String> {
    if *lost {
        return Err(LOST.to_owned());
    }
    let answer = send.await.unwrap_or_else(|Lost(e)| {
        *lost = true;
        Err(e)
    });
    answer.map_err(|e| e.to_string())
}

impl MsCatalog for ThreadCatalog<'_> {
    async fn rows(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<Option<String>>>, String> {
        let owned: Vec<String> = params.iter().map(|p| (*p).to_owned()).collect();
        let (client, session) = (&mut *self.client, self.session);
        fused(&mut self.lost, async move {
            let answer = catalog(client, session, sql, &owned).await;
            session.cancel.end();
            answer
        })
        .await
    }
}

/// Serves requests until the session drops its sender. Once the client is gone, by `Close`
/// or a lost connection, every later script or catalog call is answered with `SessionClosed`.
async fn serve(client: MsClient, session: &Thread, mut requests: mpsc::UnboundedReceiver<Request>) {
    let mut client = Some(client);
    let mut owed = Owed::default();
    while let Some(request) = requests.recv().await {
        match request {
            Request::Script { sql, mut ctl } => {
                let served = match client.as_mut() {
                    Some(c) => serve_script(c, session, &sql, &mut ctl, &mut owed).await,
                    None => Ok(()),
                };
                session.cancel.end();
                if let Err(Lost(e)) = served {
                    owed.keep(e);
                    client = None;
                    session.txn.lost();
                }
                // The first `Next` after the client is gone reports what no caller has read.
                while let Some(msg) = ctl.recv().await {
                    let e = match msg {
                        Ctl::Next { .. } => owed.take(),
                        Ctl::IsLast { .. } | Ctl::Execute { .. } => None,
                    };
                    msg.reject(e.unwrap_or(ExecuteError::SessionClosed));
                }
            }
            Request::Settle { statement, done } => {
                owed.answer_settle(statement, client.is_some(), done);
            }
            Request::Close { done } => {
                client = None;
                session.txn.lost();
                let _ = done.send(owed.take().map_or(Ok(()), Err));
            }
            // A catalog call leaves what is owed for the settle that owns it.
            Request::Catalog { sql, params, reply } => {
                let answer = match client.as_mut() {
                    Some(c) => catalog(c, session, &sql, &params).await,
                    None => Ok(Err(ExecuteError::SessionClosed)),
                };
                // An RPC response ends in DONEPROC, so only this ends the call's send.
                session.cancel.end();
                if let Some(c) = &client {
                    end_or_lose(session, c, answer.is_ok());
                }
                let answer = answer.unwrap_or_else(|Lost(e)| {
                    client = None;
                    Err(e)
                });
                let _ = reply.send(answer);
            }
            Request::Moved { reply } => {
                let answer = match client.as_mut() {
                    Some(c) => catalog_in(c, session, None, "SELECT DB_NAME()", &[]).await,
                    None => Ok(Err(ExecuteError::SessionClosed)),
                };
                session.cancel.end();
                if let Some(c) = &client {
                    end_or_lose(session, c, answer.is_ok());
                }
                let now = match answer {
                    Ok(Ok(rows)) => rows.into_iter().next().and_then(|r| r.into_iter().next()),
                    Ok(Err(_)) => None,
                    Err(_) => {
                        client = None;
                        None
                    }
                };
                let _ = reply.send(now.flatten().filter(|db| *db != session.database));
            }
            Request::UnreadCommit { answer, sent } => owed.unread_commit(answer, &sent),
            Request::Txn { command, reply } => {
                let answer = match client.as_mut() {
                    Some(c) => txn_command(c, session, command).await,
                    None => Ok(Err(ExecuteError::SessionClosed.into())),
                };
                let answer = answer.unwrap_or_else(|lost| {
                    client = None;
                    session.txn.lost();
                    Err(lost)
                });
                let _ = reply.send(answer);
            }
        }
    }
}

/// Runs `command` on the settled session and records the state it leaves before the answer.
/// Commit asks the server first and sends nothing to a doomed or missing transaction. Each
/// response is read under `CATALOG_BOUND`; `Err` is the answer once the client is lost.
async fn txn_command(
    client: &mut MsClient,
    session: &Thread,
    command: TxnCommand,
) -> Result<Result<(), TxnError>, TxnError> {
    let sql = match command {
        TxnCommand::Begin => "BEGIN TRANSACTION",
        TxnCommand::Rollback => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
        TxnCommand::Commit => {
            let (read, state) = probe_reading(client)
                .await
                .map_err(|Lost(e)| TxnError::Session(e))?;
            let refusal = match read {
                Probed::Answer(count, xact) => commit_refusal((count, xact)),
                Probed::Stale | Probed::Unreadable => Some(TxnError::Session(
                    ExecuteError::database("probe", UNREADABLE_PROBE),
                )),
            };
            if let Some(refusal) = refusal {
                session.txn.probed(state);
                session.txn.response_end(client.transaction_descriptor());
                return Ok(Err(refusal));
            }
            "WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION"
        }
    };
    // Past the bound, or on a broken connection, the answer is unread, so a COMMIT's fate is
    // unknown.
    let lost = || match command {
        TxnCommand::Commit => TxnError::CommitUnknown(ExecuteError::SessionClosed),
        TxnCommand::Begin | TxnCommand::Rollback => ExecuteError::SessionClosed.into(),
    };
    let reader = session.refuses_writes.get();
    let failed =
        match tokio::time::timeout(CATALOG_BOUND, command_response(client, sql, reader)).await {
            Ok(Ok(failed)) => failed,
            Ok(Err(Lost(_))) | Err(_) => return Err(lost()),
        };
    if let Some(e) = failed {
        // An error may have ended the transaction or left it doomed; only the server knows.
        return match probe_transaction(client).await {
            Ok(state) => {
                session.txn.probed(state);
                session.txn.response_end(client.transaction_descriptor());
                Ok(Err(TxnError::Session(e)))
            }
            Err(Lost(_)) => Err(TxnError::Session(e)),
        };
    }
    session.txn.response_end(client.transaction_descriptor());
    Ok(Ok(()))
}

/// Why a commit was refused when its probe read no count and state, as under `SET NOEXEC ON`.
const UNREADABLE_PROBE: &str = "Dbento could not read the transaction's state, so COMMIT was not \
                                sent; run ROLLBACK or COMMIT yourself";

/// Sends `sql` and reads its whole response; returns its first server error.
async fn command_response(
    client: &mut MsClient,
    sql: &str,
    reader: bool,
) -> Result<Option<ExecuteError>, Lost> {
    let mut stream = match client.simple_query_items(sql).await {
        Ok(stream) => stream,
        Err(e) => return read_error(e, reader).map(Some),
    };
    let mut first = None;
    loop {
        let e = match stream.try_next().await {
            Ok(None) => return Ok(first),
            Ok(Some(QueryItem::Metadata(_) | QueryItem::Row(_) | QueryItem::Done(_))) => continue,
            Ok(Some(QueryItem::Error(e))) => database_error(&e, reader),
            Err(e) => read_error(e, reader)?,
        };
        first.get_or_insert(e);
    }
}

/// Why a commit is refused unsent: XACT_STATE -1 is `Failed`, a zero count `NotOpen`.
fn commit_refusal(answer: (i32, i16)) -> Option<TxnError> {
    match answer {
        (_, -1) => Some(TxnError::Failed),
        (0, _) => Some(TxnError::NotOpen),
        _ => None,
    }
}

/// Publishes the state a request's response left, or Unknown if that request lost the client.
fn end_or_lose(session: &Thread, client: &MsClient, kept: bool) {
    if kept {
        session.txn.response_end(client.transaction_descriptor());
    } else {
        session.txn.lost();
    }
}

/// Runs `sql` on the login's database through that database's `sys.sp_executesql`, which
/// leaves the session's own database as it was; a `USE` inside the RPC would stick. The call is
/// a send of its own under `CATALOG_BOUND`, and the statement, behind `CATALOG_SETTINGS`,
/// travels as the last parameter after `params`. Returns the first result's cells as text, or
/// the stop's cause; a tiberius error that leaves the client unusable is `Lost`.
async fn catalog(
    client: &mut MsClient,
    session: &Thread,
    sql: &str,
    params: &[String],
) -> Result<Result<Vec<Vec<Option<String>>>, ExecuteError>, Lost> {
    catalog_in(client, session, Some(&session.database), sql, params).await
}

/// `catalog` through `database`'s `sp_executesql`, or for None the unqualified one, which runs
/// in whatever database the session's USE left it in.
async fn catalog_in(
    client: &mut MsClient,
    session: &Thread,
    database: Option<&str>,
    sql: &str,
    params: &[String],
) -> Result<Result<Vec<Vec<Option<String>>>, ExecuteError>, Lost> {
    let n = params.len();
    let prefix = database.map_or(String::new(), |d| {
        format!("{}.", quote_ident(Engine::Mssql, d))
    });
    let mut text = format!("EXEC {prefix}sys.sp_executesql @P{}", n + 1);
    if n > 0 {
        let decl: Vec<String> = (1..=n).map(|i| format!("@P{i} nvarchar(max)")).collect();
        let args: Vec<String> = (1..=n).map(|i| format!("@P{i}")).collect();
        text.push_str(&format!(", N'{}', {}", decl.join(", "), args.join(", ")));
    }
    let statement = format!("{CATALOG_SETTINGS}{sql}");
    let bound: Vec<&dyn ToSql> = params
        .iter()
        .map(|p| p as &dyn ToSql)
        .chain([&statement as &dyn ToSql])
        .collect();
    let cancel = &session.cancel;
    let guard = Guard {
        cancel,
        g: cancel.begin(),
        txn: &session.txn,
    };
    cancel.arm(guard.g, CATALOG_BOUND);
    let stop = pin!(cancel.until_stopped(guard.g));
    let mut read = Box::pin(async {
        match client.query(text, &bound).await {
            Ok(stream) => stream.into_first_result().await,
            Err(e) => Err(e),
        }
    });
    // The call writes and reads in one future, which must not be cut mid-write; a stop goes on
    // reading through the acknowledgement, repeated in case the write forgot it.
    let rows = match select(read.as_mut(), stop).await {
        Either::Left((rows, _)) => rows,
        Either::Right(_) => {
            cancel.sent(guard.g);
            tokio::time::timeout_at(guard.deadline(), read.as_mut())
                .await
                .unwrap_or(Ok(Vec::new()))
        }
    };
    drop(read);
    if let Some(why) = guard.stopped() {
        drain_stopped(client, guard)
            .await
            .map_err(|_| Lost(why.error()))?;
        return Ok(Err(why.error()));
    }
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => return read_error(e, session.refuses_writes.get()).map(Err),
    };
    let texts = rows
        .iter()
        .map(|row| {
            (0..row.len())
                .map(|i| {
                    row.try_get::<&str, usize>(i)
                        .map(|cell| cell.map(str::to_owned))
                        .map_err(|_| ExecuteError::Unsupported {
                            reason: format!("catalog column {i} is not a string type"),
                        })
                })
                .collect()
        })
        .collect();
    Ok(texts)
}

/// The connection broke mid-response, tiberius lost its place in it, or a drain passed
/// `DRAIN_CAP`, so the client must be dropped; the error is what nobody has been told yet,
/// or `SessionClosed` once it was delivered.
struct Lost(ExecuteError);

/// Errors no caller has read, oldest first: at most one statement error, then at most one
/// session-closing error. `SessionClosed` is kept only by `keep_closed`, when no caller could
/// see the loss. Each `Next`, settle or close takes one.
/// A fence verdict takes the statement slot from an older error, since writes may have committed.
#[derive(Default)]
pub(super) struct Owed {
    statement: Option<ExecuteError>,
    closing: Option<ExecuteError>,
    /// The send in progress met an error, delivered or kept, so its fence count is not judged.
    send_failed: bool,
}

impl Owed {
    /// Keeps `e` unless its slot is taken; `SessionClosed` says nothing the closed session
    /// will not say itself.
    fn keep(&mut self, e: ExecuteError) {
        self.send_failed = true;
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "closes_session decides which errors close, so its guard arm stays general"
        )]
        match e {
            ExecuteError::SessionClosed => {}
            e @ ExecuteError::ReadOnlyViolation { .. } => self.statement = Some(e),
            e if e.closes_session() => drop(self.closing.get_or_insert(e)),
            e @ (ExecuteError::Database { .. }
            | ExecuteError::Timeout
            | ExecuteError::Cancelled
            | ExecuteError::Unsupported { .. }
            | ExecuteError::Unreadable { .. }
            | ExecuteError::UnboundParameters { .. }
            | ExecuteError::TransactionControl { .. }
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::StoppedAtDrainCap
            | ExecuteError::ReadOnlyEscaped
            | ExecuteError::Syntax { .. }
            | ExecuteError::ResultExpired
            | ExecuteError::StopPending { .. }
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost { .. }
            | ExecuteError::IncompleteResult { .. }) => drop(self.statement.get_or_insert(e)),
        }
    }

    /// Records a client lost with no caller left to meet it, so a close cannot read as clean.
    fn keep_closed(&mut self) {
        self.send_failed = true;
        self.closing.get_or_insert(ExecuteError::SessionClosed);
    }

    /// Settles the answer of a COMMIT whose caller is gone. A refusal is owed, told as one with a
    /// statement's unread error, and clears `sent`; a success or a COMMIT never sent only clears
    /// it. An unknown fate leaves `sent` set for the session to tell.
    pub(super) fn unread_commit(&mut self, answer: Result<(), TxnError>, sent: &AtomicBool) {
        // Between two sends, so the fence's own mark stays as it was.
        let send_failed = self.send_failed;
        match answer {
            Err(TxnError::CommitUnknown(_)) => self.keep_closed(),
            Err(TxnError::Session(e)) => {
                if matches!(e, ExecuteError::SessionClosed) {
                    self.keep_closed();
                } else if e.closes_session() {
                    self.keep(e);
                } else {
                    self.statement = Some(match self.statement.take() {
                        Some(earlier) => e.behind(&earlier),
                        None => e,
                    });
                }
                sent.store(false, Ordering::SeqCst);
            }
            Ok(())
            | Err(
                TxnError::NotOpen
                | TxnError::Failed
                | TxnError::AlreadyOpen
                | TxnError::ReadOnly
                | TxnError::Unsupported,
            ) => sent.store(false, Ordering::SeqCst),
        }
        self.send_failed = send_failed;
    }

    /// Passes on a client lost after its send's outcome went out: no call is left waiting to
    /// answer the loss, so it is kept for the next one.
    fn unheard(&mut self, lost: Lost) -> Lost {
        if matches!(lost.0, ExecuteError::SessionClosed) {
            self.keep_closed();
        }
        lost
    }

    /// Answers `Request::Settle` on a session whose client is still there, or not (`open`). An
    /// error whose caller is gone goes back to its slot, so the next settle tells it.
    pub(super) fn answer_settle(
        &mut self,
        statement: bool,
        open: bool,
        done: oneshot::Sender<Result<(), ExecuteError>>,
    ) {
        let slot = if statement && self.statement.is_some() {
            &mut self.statement
        } else {
            &mut self.closing
        };
        let Some(e) = slot.take() else {
            let answer = if open {
                Ok(())
            } else {
                Err(ExecuteError::SessionClosed)
            };
            let _ = done.send(answer);
            return;
        };
        if let Err(unheard) = done.send(Err(e)) {
            *slot = unheard.err();
        }
    }

    fn take(&mut self) -> Option<ExecuteError> {
        self.statement.take().or_else(|| self.closing.take())
    }
}

/// A drain's result, for the error in it no caller has read.
trait Found {
    fn found(self) -> Option<ExecuteError>;
}

impl Found for Option<ExecuteError> {
    fn found(self) -> Option<ExecuteError> {
        self
    }
}

impl Found for (u32, Option<ExecuteError>) {
    fn found(self) -> Option<ExecuteError> {
        self.1
    }
}

/// Bounds a drain of `guard`'s send by `DRAIN_CAP`. Past it the send gets an Attention and
/// the same drain reads on through the acknowledgement within `ATTENTION_BOUND`; an error it
/// found is owed, and the client is lost with `StoppedAtDrainCap`.
async fn capped<T: Found>(
    guard: Guard<'_>,
    owed: &mut Owed,
    drain: impl Future<Output = Result<T, Lost>>,
) -> Result<T, Lost> {
    let mut drain = pin!(drain);
    if let Ok(drained) = tokio::time::timeout(DRAIN_CAP, drain.as_mut()).await {
        return drained;
    }
    guard.cancel.attend(guard.g);
    if let Ok(Ok(drained)) = tokio::time::timeout(ATTENTION_BOUND, drain).await
        && let Some(e) = drained.found()
    {
        owed.keep(e);
    }
    Err(Lost(ExecuteError::StoppedAtDrainCap))
}

/// A tiberius error mid-response: a server error belongs to the statement, anything else
/// loses the client.
fn read_error(e: tiberius::error::Error, reader: bool) -> Result<ExecuteError, Lost> {
    let StreamError { error, closes } = stream_error(&e, reader);
    if closes { Err(Lost(error)) } else { Ok(error) }
}

/// One send of the script: a batch's trimmed text, its classification, and whether its first
/// result is the script's last (a lone query in the last batch, sent once).
struct Send<'s> {
    text: &'s str,
    class: Classification,
    last: bool,
}

/// The script's batches in order, each repeated as its GO count asks.
fn sends(sql: &str) -> Vec<Send<'_>> {
    let batches = mssql_ranges(sql);
    let count = batches.len();
    let mut out = Vec::new();
    for (i, batch) in batches.into_iter().enumerate() {
        let text = sql[batch.range].trim();
        let class = mssql_classification(text);
        let last = i + 1 == count && batch.repeat == 1 && mssql_single_query(text);
        out.extend((0..batch.repeat).map(|_| Send {
            text,
            class: class.clone(),
            last,
        }));
    }
    out
}

/// The token that opens an item.
enum Lead {
    Set(ResultMetadata),
    Count(u64),
    Error(ExecuteError),
}

/// One token of a response, a server error already in Dbento's terms.
enum Tok {
    Meta(ResultMetadata),
    Row(Row),
    Done(DoneItem),
    Error(ExecuteError),
}

/// A response being read, with room to put back the token that opened the next item. Once
/// its send is stopped, every read must end within `ATTENTION_BOUND` of the stop; once it is
/// read to its end, the send is finished and no stop reaches it.
struct Reader<'c> {
    stream: QueryStream<'c>,
    held: Option<Tok>,
    guard: Guard<'c>,
    stop: Pin<Box<dyn Future<Output = Stop> + 'c>>,
    bound: Option<tokio::time::Instant>,
    reader: bool,
}

impl<'c> Reader<'c> {
    fn new(stream: QueryStream<'c>, guard: Guard<'c>, reader: bool) -> Self {
        Reader {
            stream,
            held: None,
            guard,
            stop: Box::pin(guard.cancel.until_stopped(guard.g)),
            bound: None,
            reader,
        }
    }

    async fn next(&mut self) -> Result<Option<Tok>, Lost> {
        if let Some(t) = self.held.take() {
            return Ok(Some(t));
        }
        let read = loop {
            if let Some(at) = self.bound {
                match tokio::time::timeout_at(at, self.stream.try_next()).await {
                    Ok(read) => break read,
                    Err(_) => return Err(Lost(ExecuteError::SessionClosed)),
                }
            }
            match select(self.stream.try_next(), self.stop.as_mut()).await {
                Either::Left((read, _)) => break read,
                Either::Right(_) => self.bound = Some(self.guard.deadline()),
            }
        };
        Ok(match read {
            Ok(None) => {
                self.guard.cancel.finish(self.guard.g);
                None
            }
            Ok(Some(QueryItem::Metadata(m))) => Some(Tok::Meta(m)),
            Ok(Some(QueryItem::Row(r))) => Some(Tok::Row(r)),
            // The response's final DONE ends the send. A stop already recorded still answers,
            // since finishing only stops new ones from landing.
            Ok(Some(QueryItem::Done(d))) => {
                if d.kind == DoneKind::Done && !d.more {
                    self.guard.cancel.finish(self.guard.g);
                }
                Some(Tok::Done(d))
            }
            Ok(Some(QueryItem::Error(e))) => Some(Tok::Error(database_error(&e, self.reader))),
            Err(e) => Some(Tok::Error(read_error(e, self.reader)?)),
        })
    }

    /// Reads to the next item's opening token. A DONEPROC, an uncounted DONE, a counted
    /// SELECT without metadata (a variable assignment) and the Attention acknowledgement open
    /// nothing.
    async fn lead(&mut self) -> Result<Option<Lead>, Lost> {
        while let Some(t) = self.next().await? {
            match t {
                Tok::Meta(m) => return Ok(Some(Lead::Set(m))),
                Tok::Error(e) => return Ok(Some(Lead::Error(e))),
                Tok::Done(d)
                    if d.kind != DoneKind::DoneProc
                        && d.cur_cmd != CUR_CMD_SELECT
                        && !d.attention =>
                {
                    if let Some(n) = d.rows {
                        return Ok(Some(Lead::Count(n)));
                    }
                }
                Tok::Row(_) | Tok::Done(_) => {}
            }
        }
        Ok(None)
    }

    /// Reads past the rest of an open result set; returns a server error found in it.
    async fn skip_set(&mut self) -> Result<Option<ExecuteError>, Lost> {
        while let Some(t) = self.next().await? {
            match t {
                Tok::Row(_) => {}
                Tok::Done(d) if d.kind == DoneKind::DoneProc => {}
                Tok::Done(_) => break,
                Tok::Meta(m) => {
                    self.held = Some(Tok::Meta(m));
                    break;
                }
                Tok::Error(e) => return Ok(Some(e)),
            }
        }
        Ok(None)
    }

    /// Reads the rest of the response; returns the result sets in it and its first server error.
    async fn drain(&mut self) -> Result<(u32, Option<ExecuteError>), Lost> {
        let (mut sets, mut error) = (0u32, None);
        while let Some(t) = self.next().await? {
            match t {
                Tok::Meta(_) => sets += 1,
                Tok::Error(e) => {
                    error.get_or_insert(e);
                }
                Tok::Row(_) | Tok::Done(_) => {}
            }
        }
        Ok((sets, error))
    }
}

/// The reply a `Next` waits on.
type NextReply = oneshot::Sender<Option<Result<Handed, ExecuteError>>>;

/// A send not yet sent, handed over as its first result.
fn first_result(send: &Send<'_>) -> Handed {
    Handed {
        prepared: Prepared {
            sql: send.text.to_owned(),
            column_count: None,
            classification: send.class.clone(),
        },
        continues: false,
    }
}

/// A later result of the running `send`. It asks for no confirmation, since the send's first
/// result did, but carries the send's writes.
fn later_result(send: &Send<'_>) -> Handed {
    Handed {
        prepared: Prepared {
            sql: send.text.to_owned(),
            column_count: None,
            classification: Classification {
                writes: send.class.writes,
                unguarded: Vec::new(),
                transaction_control: false,
                categories: Vec::new(),
                implicit_commit: false,
                session_only: false,
            },
        },
        continues: true,
    }
}

/// Serves one script until it drops its sender. `Next` hands out each send's first result
/// under a generation of its own, and executing it sends the batch; skipping it skips that
/// send. An error, or a stop aimed at the send handed out, ends the script.
async fn serve_script(
    client: &mut MsClient,
    session: &Thread,
    sql: &str,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    owed: &mut Owed,
) -> Result<(), Lost> {
    let cancel = &session.cancel;
    let sends = sends(sql);
    let mut queue = sends.iter();
    let mut handed: Option<&Send<'_>> = None;
    let mut g = 0;
    // A `Next` that reached the end of a response is answered here with the next send.
    let mut carried: Option<NextReply> = None;
    loop {
        let msg = match carried.take() {
            Some(reply) => Ctl::Next { reply },
            None => match ctl.recv().await {
                Some(msg) => msg,
                None => return Ok(()),
            },
        };
        match msg {
            Ctl::Next { reply } => {
                if handed.is_some()
                    && let Some(why) = cancel.stopped(g)
                {
                    let _ = reply.send(Some(Err(why.error())));
                    (handed, queue) = (None, Default::default());
                    cancel.end();
                    continue;
                }
                handed = queue.next();
                match handed {
                    Some(_) => g = cancel.begin(),
                    None => cancel.end(),
                }
                let _ = reply.send(handed.map(|send| Ok(first_result(send))));
            }
            Ctl::IsLast { reply } => drop(reply.send(handed.is_none_or(|send| send.last))),
            Ctl::Execute {
                reply,
                events,
                limits,
                resume,
            } => {
                let Some(send) = handed.take() else {
                    let _ = reply.send(Err(ExecuteError::SessionClosed));
                    continue;
                };
                if session.rules.read_only
                    && let Some(refused) = refusal(
                        &send.class,
                        session.refuses_writes.get(),
                        session.rules.ai.is_some(),
                    )
                {
                    let _ = reply.send(Err(refused));
                    queue = Default::default();
                    continue;
                }
                // Marked before sending: a USE or SET in a batch that then fails may still have taken effect.
                if mssql_changes_settings(send.text) {
                    session.rules.settings_changed.store(true, Ordering::SeqCst);
                }
                let guard = Guard {
                    cancel,
                    g,
                    txn: &session.txn,
                };
                let mut out = Out::new(reply, &events, limits, resume, guard);
                // A stop before the send leaves it unsent, so there is nothing to fence.
                let fenced = session.rules.read_only && guard.stopped().is_none();
                let fence = if fenced {
                    match open_fence(client, guard).await {
                        Ok(()) => Some(client.transaction_descriptor()),
                        Err(lost) => {
                            out.fail(lost.0, owed).await;
                            return Err(Lost(ExecuteError::SessionClosed));
                        }
                    }
                } else {
                    None
                };
                owed.send_failed = false;
                let after = serve_send(client, session, guard, send, out, ctl, owed).await;
                cancel.end();
                let mut after = after?;
                if let Some(opened) = fence {
                    after = close_fence(client, guard, opened, after, owed).await?;
                }
                // An error or a stop may have ended the transaction without an ENVCHANGE the
                // descriptor saw, so the server is asked before the state is published.
                let failed = owed.send_failed || guard.stopped().is_some();
                if failed && session.txn.wants_probe() && !matches!(after, After::Cut { .. }) {
                    let state = match probe_transaction(client).await {
                        Ok(state) => state,
                        // A waiting `Next` answers the loss itself.
                        Err(lost) if matches!(after, After::Next(_)) => return Err(lost),
                        Err(lost) => return Err(owed.unheard(lost)),
                    };
                    session.txn.probed(state);
                }
                // The response is read out: publish before a carried `Next` is answered.
                session.txn.response_end(client.transaction_descriptor());
                match after {
                    After::Cut { .. } => return Err(Lost(ExecuteError::SessionClosed)),
                    After::Next(reply) => carried = Some(reply),
                    After::Ended => queue = Default::default(),
                    After::Gone => return Ok(()),
                }
            }
        }
    }
}

/// Why a read-only session will not send a batch: always for transaction control, and for a
/// write unless the database itself would refuse it. `Unknown` is never refused on its own.
/// `ai` names the fix for an AI session, whose writes the database refuses once `ai.user`
/// holds no write rights.
fn refusal(class: &Classification, reader: bool, ai: bool) -> Option<ExecuteError> {
    if class.transaction_control {
        return Some(ExecuteError::TransactionControl {
            reason: "transaction control is not available in a read-only SQL Server session; \
                     Dbento fences each batch in its own transaction"
                .to_owned(),
        });
    }
    let message = if ai {
        "SQL Server cannot refuse this write while ai.user can write, so Dbento refused the \
         batch unsent; take ai.user's write rights away to let the database refuse writes"
    } else {
        "SQL Server cannot refuse this write without read_only_user, so Dbento refused the \
         batch unsent; set read_only_user to let the database refuse writes"
    };
    (class.writes == Writes::Yes && !reader)
        .then(|| ExecuteError::read_only(message).saving_nothing())
}

/// Leaves `@@TRANCOUNT` at `FENCE_BASELINE` around a read-only send.
const FENCE_OPEN: &str = "SET IMPLICIT_TRANSACTIONS ON; SET XACT_ABORT ON; BEGIN TRANSACTION";

/// Undoes the session switches that would swallow it, reports the count, then rolls back.
const FENCE_CLOSE: &str = "SET NOEXEC OFF; SET FMTONLY OFF; SET PARSEONLY OFF; \
                           SELECT @@TRANCOUNT; IF @@TRANCOUNT > 0 ROLLBACK";

const FENCE_BASELINE: i32 = 2;

const LOW_COUNT: &str = "the batch ended Dbento's transaction";

const UNCONFIRMED_CUT: &str = "Dbento could not confirm how the batch ended after cutting its \
                               result, so the session was closed";

const BAD_CLOSE_OUT: &str = "Dbento's close-out of the batch did not answer with its transaction \
                             count, so the session was closed, which rolls back what is open";

/// The error of a batch whose fence did not open, so it was never sent.
fn not_opened() -> ExecuteError {
    ExecuteError::read_only(
        "Dbento could not open its transaction around the batch, so the batch was not sent and \
         the session was closed",
    )
    .saving_nothing()
}

/// The fence's verdict `text` on a batch that ran. It can answer the request for the next batch,
/// so it carries the doubt itself, by which it is known to be the earlier one's.
fn fence_verdict(text: &str) -> ExecuteError {
    ExecuteError::read_only(text)
        .doubting("writes of the batch may have committed, so check before running it again")
}

/// Runs the fence's setup ahead of `guard`'s send. Whatever keeps it from being confirmed loses
/// the client, because the user's text must never run outside it. A stop lands here too, so
/// its acknowledgement is read before the send is abandoned.
async fn open_fence(client: &mut MsClient, guard: Guard<'_>) -> Result<(), Lost> {
    let open = async {
        let mut stream = client.simple_query_items(FENCE_OPEN).await?;
        guard.cancel.sent(guard.g);
        let mut refused = false;
        while let Some(item) = stream.try_next().await? {
            refused |= matches!(item, QueryItem::Error(_));
        }
        Ok::<_, tiberius::error::Error>(refused)
    };
    let opened = tokio::time::timeout(DRAIN_CAP, open).await;
    if guard.stopped().is_some() {
        return drain_stopped(client, guard).await.map(|_| ());
    }
    match opened {
        Ok(Ok(false)) => Ok(()),
        _ => Err(Lost(not_opened())),
    }
}

/// Sends the close-out and returns its count; `None` for any other answer, for none in
/// `DRAIN_CAP`, and for a broken connection, so no failure here reads as a clean batch.
async fn close_out(client: &mut MsClient) -> Option<i32> {
    let read = async {
        let mut stream = client.simple_query_items(FENCE_CLOSE).await?;
        let (mut sets, mut columns, mut cells) = (0, 0, Vec::new());
        while let Some(item) = stream.try_next().await? {
            match item {
                QueryItem::Metadata(m) => {
                    sets += 1;
                    columns = m.columns().len();
                }
                QueryItem::Row(row) => cells.push(match row.cells().next() {
                    Some((_, ColumnData::I32(n))) => *n,
                    _ => None,
                }),
                QueryItem::Done(_) => {}
                QueryItem::Error(_) => return Ok(None),
            }
        }
        Ok::<_, tiberius::error::Error>(close_out_count(sets, columns, &cells))
    };
    tokio::time::timeout(DRAIN_CAP, read)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
}

/// The count in a close-out's answer, which must be one result set of one int column and one
/// row; each of `cells` is a row's first cell when it is a non-NULL int.
fn close_out_count(sets: u32, columns: usize, cells: &[Option<i32>]) -> Option<i32> {
    match (sets, columns, cells) {
        (1, 1, [Some(n)]) => Some(*n),
        _ => None,
    }
}

/// Runs the close-out after `guard`'s send and returns how the script goes on. A clean batch is
/// judged by the transaction it leaves: `opened` replaced, or a low count. After an error or a
/// stop neither proves anything, since those normally roll back, so a commit hidden in such a
/// batch goes unreported. After a cut under `OnTruncate::Close` the descriptor seen at the cut
/// stands in, and the count counts only if no Attention rolled back. A verdict answers the
/// waiting `Next` and ends the script, or is owed; a close-out of any other shape, or a cut
/// whose drain failed, loses the client, and with it the open transaction.
async fn close_fence(
    client: &mut MsClient,
    guard: Guard<'_>,
    opened: [u8; 8],
    after: After,
    owed: &mut Owed,
) -> Result<After, Lost> {
    let (seen, count_stands) = match after {
        After::Cut {
            drained: Some(attended),
            seen,
        } => (seen, !attended),
        After::Cut { drained: None, .. } => {
            return Err(Lost(fence_verdict(UNCONFIRMED_CUT)));
        }
        After::Next(_) | After::Ended | After::Gone => (client.transaction_descriptor(), true),
    };
    let clean = !owed.send_failed && guard.stopped().is_none() && !matches!(after, After::Ended);
    let count = close_out(client).await;
    let low = count.is_some_and(|n| count_stands && n < FENCE_BASELINE);
    let message = match count {
        None => BAD_CLOSE_OUT,
        Some(_) if clean && (low || seen != opened) => LOW_COUNT,
        Some(_) => return Ok(after),
    };
    let verdict = fence_verdict(message);
    let gone = matches!(after, After::Gone);
    let ends = count.is_none() || matches!(after, After::Cut { .. });
    let undelivered = match after {
        After::Next(reply) => match reply.send(Some(Err(verdict))) {
            Err(Some(Err(e))) => Some(e),
            _ => None,
        },
        After::Ended | After::Gone | After::Cut { .. } => Some(verdict),
    };
    if ends {
        return Err(Lost(undelivered.unwrap_or(ExecuteError::SessionClosed)));
    }
    if let Some(e) = undelivered {
        owed.keep(e);
    }
    Ok(if gone { After::Gone } else { After::Ended })
}

/// How a send's response left the script.
enum After {
    /// The response is read out and a `Next` waits for the next send.
    Next(NextReply),
    /// An error item ended the script.
    Ended,
    /// The script dropped its sender.
    Gone,
    /// A cut under `OnTruncate::Close` stopped the send, and the session ends here. `seen` is
    /// the transaction descriptor at the cut; `drained` is the drain's answer, `None` if it
    /// failed.
    Cut {
        seen: [u8; 8],
        drained: Option<bool>,
    },
}

/// Sends one batch and serves its response: the first item on this `Execute`, then each later
/// item as a result of its own, read ahead by `Next`. A skipped later item is read past. A
/// stop before the send leaves the batch unsent; one after it reads through the Attention
/// acknowledgement, and the item being read or the next `Next` answers its cause.
async fn serve_send(
    client: &mut MsClient,
    session: &Thread,
    guard: Guard<'_>,
    send: &Send<'_>,
    mut out: Out<'_>,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    owed: &mut Owed,
) -> Result<After, Lost> {
    if let Some(why) = guard.stopped() {
        out.stop = Some(why);
        out.halt().await;
        return Ok(After::Ended);
    }
    if let Some(after) = session.rules.timeout {
        session.cancel.arm(guard.g, after);
    }
    let reader = session.refuses_writes.get();
    let stream = match client.simple_query_items(send.text).await {
        Ok(stream) => {
            guard.cancel.sent(guard.g);
            stream
        }
        Err(e) => {
            return match read_error(e, reader) {
                Ok(err) => {
                    out.fail(err, owed).await;
                    Ok(After::Ended)
                }
                Err(lost) => {
                    out.fail(lost.0, owed).await;
                    Err(Lost(ExecuteError::SessionClosed))
                }
            };
        }
    };
    let mut reader = Reader::new(stream, guard, reader);
    let ran = match reader.lead().await {
        Ok(lead) => run_item(&mut reader, lead, send.last, &mut out, owed).await,
        Err(lost) => Err(lost),
    };
    match settle_item(ran, &mut reader, &mut out, owed).await? {
        Settled::Goes => {}
        Settled::Ended => return Ok(After::Ended),
        Settled::Cut => {
            drop(reader);
            return stopped(client, &mut out, ctl, owed).await;
        }
        Settled::Close => {
            drop(reader);
            return close_at_cut(client, &mut out, owed).await;
        }
    }
    let mut handed: Option<Lead> = None;
    loop {
        // The caller may sit between items with the batch still running on the server.
        let msg = match unless_stopped(guard, ctl.recv()).await {
            Ok(Some(msg)) => msg,
            Ok(None) => break,
            Err(why) => {
                drop(reader);
                return match drain_stopped(client, guard).await {
                    Ok(_) => halted(why, ctl, owed).await,
                    Err(lost) => {
                        owed.keep(why.error());
                        Err(owed.unheard(lost))
                    }
                };
            }
        };
        match msg {
            Ctl::Next { reply } => match read_ahead(&mut reader, handed.take(), owed).await {
                // A stop answers the `Next` that finds no item after it; items the server
                // finished before the stop are still handed out.
                Ok(Ahead::Done | Ahead::Ended) if let Some(why) = guard.stopped() => {
                    drop(reader);
                    let drained = drain_stopped(client, guard).await;
                    let _ = reply.send(Some(Err(why.error())));
                    return drained
                        .map(|_| After::Ended)
                        .map_err(|lost| owed.unheard(lost));
                }
                Ok(Ahead::Item(lead)) => {
                    handed = Some(lead);
                    let _ = reply.send(Some(Ok(later_result(send))));
                }
                Ok(Ahead::Ended) => {
                    let _ = reply.send(None);
                    return Ok(After::Ended);
                }
                Ok(Ahead::Done) => return Ok(After::Next(reply)),
                Err(lost) => {
                    return Err(match reply.send(Some(Err(lost.0))) {
                        Err(Some(Err(e))) => Lost(e),
                        _ => Lost(ExecuteError::SessionClosed),
                    });
                }
            },
            Ctl::IsLast { reply } => drop(reply.send(handed.is_none())),
            Ctl::Execute {
                reply,
                events,
                limits,
                resume,
            } => {
                let mut out = Out::new(reply, &events, limits, resume, guard);
                let Some(lead) = handed.take() else {
                    out.fail(ExecuteError::SessionClosed, owed).await;
                    continue;
                };
                let ran = run_item(&mut reader, Some(lead), false, &mut out, owed).await;
                match settle_item(ran, &mut reader, &mut out, owed).await? {
                    Settled::Goes => {}
                    Settled::Ended => return Ok(After::Ended),
                    Settled::Cut => {
                        drop(reader);
                        return stopped(client, &mut out, ctl, owed).await;
                    }
                    Settled::Close => {
                        drop(reader);
                        return close_at_cut(client, &mut out, owed).await;
                    }
                }
            }
        }
    }
    // The script is gone: its unread items are read past so the client can take the next
    // batch, and what no one read, a stop first, is kept for the next settle or close.
    if let Some(Lead::Error(e)) = handed {
        owed.keep(e);
    }
    let guard = reader.guard;
    let drained = capped(guard, owed, reader.drain()).await;
    if let Some(why) = guard.stopped() {
        owed.keep(why.error());
    }
    match drained {
        Ok((_, found)) => {
            if let Some(e) = found {
                owed.keep(e);
            }
            Ok(After::Gone)
        }
        Err(lost) => Err(owed.unheard(lost)),
    }
}

/// What `Next` found after an item.
enum Ahead {
    Item(Lead),
    /// An error in the skipped item ended the script.
    Ended,
    /// The response has no more items.
    Done,
}

/// Reads past a later item handed out and never executed, then to the next item's opening
/// token. An error in the skipped item drains the response and is kept for the next settle.
async fn read_ahead(
    reader: &mut Reader<'_>,
    skipped: Option<Lead>,
    owed: &mut Owed,
) -> Result<Ahead, Lost> {
    let guard = reader.guard;
    let error = match skipped {
        Some(Lead::Set(_)) => capped(guard, owed, reader.skip_set()).await?,
        Some(Lead::Error(e)) => Some(e),
        Some(Lead::Count(_)) | None => None,
    };
    if let Some(e) = error {
        // Kept before the drain, so a drain past the cap still owes it first.
        owed.keep(e);
        capped(guard, owed, async { reader.drain().await.map(|_| None) }).await?;
        return Ok(Ahead::Ended);
    }
    Ok(match reader.lead().await? {
        Some(lead) => Ahead::Item(lead),
        None => Ahead::Done,
    })
}

/// How an item left its send.
enum Settled {
    /// The response goes on to its next item.
    Goes,
    /// The script ends here.
    Ended,
    /// A stop cut the item; `stopped` ends the send.
    Cut,
    /// A cut under `OnTruncate::Close`; `close_at_cut` stops the send and loses the client.
    Close,
}

/// After an item: an error drains the response and ends the script; a lost client is the
/// item's error, kept if its stream is gone, and closes the session.
async fn settle_item(
    ran: Result<bool, Lost>,
    reader: &mut Reader<'_>,
    out: &mut Out<'_>,
    owed: &mut Owed,
) -> Result<Settled, Lost> {
    if out.closing && ran.is_ok() {
        return Ok(Settled::Close);
    }
    if out.stopped() {
        return match ran {
            Ok(_) => Ok(Settled::Cut),
            Err(_) => {
                if let Some(why) = out.halt().await {
                    owed.keep(why.error());
                }
                Err(owed.unheard(Lost(ExecuteError::SessionClosed)))
            }
        };
    }
    match ran {
        Ok(true) => {
            let guard = reader.guard;
            // The item's error went out; later ones in the response are not reported.
            let drain = async { reader.drain().await.map(|_| None) };
            let drained = capped(guard, owed, drain).await;
            drained
                .map(|_| Settled::Ended)
                .map_err(|lost| owed.unheard(lost))
        }
        Ok(false) => Ok(Settled::Goes),
        Err(lost) => {
            out.fail(lost.0, owed).await;
            Err(Lost(ExecuteError::SessionClosed))
        }
    }
}

/// Ends a send whose item a stop cut: the rest of the response is discarded, then the item
/// answers the cause, or the next `Next` does when the item's outcome went out already.
async fn stopped(
    client: &mut MsClient,
    out: &mut Out<'_>,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    unread: &mut Owed,
) -> Result<After, Lost> {
    let drained = drain_stopped(client, out.guard).await;
    let owed = out.halt().await;
    match (drained, owed) {
        (Ok(_), Some(why)) => halted(why, ctl, unread).await,
        (Ok(_), None) => Ok(After::Ended),
        (Err(lost), owed) => {
            if let Some(why) = owed {
                unread.keep(why.error());
            }
            Err(unread.unheard(lost))
        }
    }
}

/// Ends a send at a cut under `OnTruncate::Close`: the rest of the response is stopped with
/// Attention and discarded through the acknowledgement. A stop that also cut the item still
/// answers it with its cause. The descriptor is read first, as the drain can discard its change.
async fn close_at_cut(
    client: &mut MsClient,
    out: &mut Out<'_>,
    owed: &mut Owed,
) -> Result<After, Lost> {
    let seen = client.transaction_descriptor();
    let drained = drain_stopped(client, out.guard).await.ok();
    if let Some(why) = out.halt().await {
        owed.keep(why.error());
    }
    Ok(After::Cut { seen, drained })
}

/// Discards the rest of a stopped send's response packet by packet through the Attention
/// acknowledgement, sending the Attention if no read has; past `ATTENTION_BOUND` from the
/// stop the client is lost. Returns whether the response was still being stopped, not whole.
async fn drain_stopped(client: &mut MsClient, guard: Guard<'_>) -> Result<bool, Lost> {
    match tokio::time::timeout_at(guard.deadline(), client.drain_attention()).await {
        Ok(Ok(attended)) => {
            let state = probe_transaction(client).await?;
            guard.txn.probed(state);
            Ok(attended)
        }
        _ => Err(Lost(ExecuteError::SessionClosed)),
    }
}

/// SQL Server's answer to a request naming a transaction that no longer exists.
const STALE_TRANSACTION: u32 = 3971;

/// Asks the server for the session's transaction state. A drain can discard the ENVCHANGE of a
/// rollback Attention caused, leaving the client naming a dead transaction: the server answers that
/// with 3971, so the descriptor is forgotten and the probe sent once more. A probe unanswered
/// within `ATTENTION_BOUND` (so up to twice that with the 3971 retry), or a second 3971, loses the
/// client.
async fn probe_transaction(client: &mut MsClient) -> Result<TxnState, Lost> {
    probe_reading(client).await.map(|(_, state)| state)
}

/// `probe_transaction` with the reading the state came from, an answer or unreadable.
async fn probe_reading(client: &mut MsClient) -> Result<(Probed, TxnState), Lost> {
    let mut retried = false;
    loop {
        let read = tokio::time::timeout(ATTENTION_BOUND, probe_once(client))
            .await
            .map_err(|_| Lost(ExecuteError::SessionClosed))?
            .map_err(|_| Lost(ExecuteError::SessionClosed))?;
        match after_probe(read, retried) {
            ProbeStep::Publish(state) => return Ok((read, state)),
            ProbeStep::Retry => {
                client.forget_transaction();
                retried = true;
            }
            ProbeStep::Lose => return Err(Lost(ExecuteError::SessionClosed)),
        }
    }
}

/// Sends `TXN_PROBE` once and sorts its answer; a broken connection is the error.
async fn probe_once(client: &mut MsClient) -> Result<Probed, tiberius::error::Error> {
    let mut stream = client.simple_query_items(TXN_PROBE).await?;
    let (mut sets, mut columns, mut rows, mut stale) = (0, 0, Vec::new(), false);
    while let Some(item) = stream.try_next().await? {
        match item {
            QueryItem::Metadata(m) => {
                sets += 1;
                columns = m.columns().len();
            }
            QueryItem::Row(row) => {
                let mut cells = row.cells().map(|(_, cell)| cell);
                let count = match cells.next() {
                    Some(ColumnData::I32(n)) => *n,
                    _ => None,
                };
                let xact = match cells.next() {
                    Some(ColumnData::I16(n)) => *n,
                    _ => None,
                };
                rows.push((count, xact));
            }
            QueryItem::Done(_) => {}
            QueryItem::Error(e) => stale |= e.code() == STALE_TRANSACTION,
        }
    }
    Ok(if stale {
        Probed::Stale
    } else {
        probe_answer(sets, columns, &rows).map_or(Probed::Unreadable, |(c, x)| Probed::Answer(c, x))
    })
}

/// The transaction probe: the nesting count, and whether the transaction is doomed.
const TXN_PROBE: &str = "SELECT @@TRANCOUNT, XACT_STATE()";

/// The answer of `SELECT @@TRANCOUNT, XACT_STATE()`: one set of two columns and one row, both
/// cells non-NULL; each of `rows` is a row's two cells when they are an int and a smallint.
fn probe_answer(
    sets: u32,
    columns: usize,
    rows: &[(Option<i32>, Option<i16>)],
) -> Option<(i32, i16)> {
    match (sets, columns, rows) {
        (1, 2, [(Some(count), Some(xact))]) => Some((*count, *xact)),
        _ => None,
    }
}

/// What a transaction probe read: an answer, error 3971 for a descriptor naming a dead
/// transaction, or anything else, such as no rows under a user's `SET NOEXEC ON`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probed {
    Answer(i32, i16),
    Stale,
    Unreadable,
}

/// What the thread does with a probe's reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeStep {
    Publish(TxnState),
    Retry,
    Lose,
}

/// Stale asks for `forget_transaction` and one more probe; Stale again loses the client. An
/// unreadable answer keeps the session but its state is Unknown.
fn after_probe(read: Probed, retried: bool) -> ProbeStep {
    match read {
        Probed::Answer(count, xact) => ProbeStep::Publish(txn_state([0; 8], Some((count, xact)))),
        Probed::Unreadable => ProbeStep::Publish(TxnState::Unknown),
        Probed::Stale if retried => ProbeStep::Lose,
        Probed::Stale => ProbeStep::Retry,
    }
}

/// Once a stopped send's response is gone: answers the next `Next` or `Execute` with the
/// cause, or keeps it for the next settle or close if the script went away unread.
async fn halted(
    why: Stop,
    ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    owed: &mut Owed,
) -> Result<After, Lost> {
    while let Some(msg) = ctl.recv().await {
        match msg {
            Ctl::IsLast { reply } => drop(reply.send(true)),
            Ctl::Next { reply } => {
                let _ = reply.send(Some(Err(why.error())));
                return Ok(After::Ended);
            }
            Ctl::Execute { reply, .. } => {
                let _ = reply.send(Err(why.error()));
                return Ok(After::Ended);
            }
        }
    }
    owed.keep(why.error());
    Ok(After::Gone)
}

/// The send a statement belongs to, for asking whether it was stopped.
#[derive(Clone, Copy)]
struct Guard<'a> {
    cancel: &'a MssqlCancel,
    g: u64,
    /// Where the drain's transaction probe leaves its answer.
    txn: &'a TxnPublisher,
}

impl Guard<'_> {
    fn stopped(&self) -> Option<Stop> {
        self.cancel.stopped(self.g)
    }

    /// When the stopped send's response must be gone; from now when no stop is recorded.
    fn deadline(&self) -> tokio::time::Instant {
        self.cancel
            .deadline(self.g)
            .unwrap_or_else(|| tokio::time::Instant::now() + ATTENTION_BOUND)
    }
}

/// Runs `work`, an await on the caller, unless the send is stopped first.
async fn unless_stopped<F: Future>(guard: Guard<'_>, work: F) -> Result<F::Output, Stop> {
    let stop = pin!(guard.cancel.until_stopped(guard.g));
    match select(pin!(work), stop).await {
        Either::Left((done, _)) => Ok(done),
        Either::Right((why, _)) => Err(why),
    }
}

/// Where one statement's answer goes: its `Execute` reply until the columns are known, then
/// its event channel until the outcome is sent; with the bounds it runs under and the send it
/// belongs to. Once a stop cuts the statement nothing more goes out but the cause, from `halt`.
struct Out<'a> {
    reply: Option<oneshot::Sender<Result<Vec<ColumnInfo>, ExecuteError>>>,
    events: Option<&'a mpsc::Sender<Event>>,
    limits: Limits,
    resume: Option<mpsc::UnboundedReceiver<Option<u64>>>,
    guard: Guard<'a>,
    stop: Option<Stop>,
    /// Set at a cut under `OnTruncate::Close`, which ends the session.
    closing: bool,
}

impl<'a> Out<'a> {
    fn new(
        reply: oneshot::Sender<Result<Vec<ColumnInfo>, ExecuteError>>,
        events: &'a mpsc::Sender<Event>,
        limits: Limits,
        resume: Option<mpsc::UnboundedReceiver<Option<u64>>>,
        guard: Guard<'a>,
    ) -> Self {
        Out {
            reply: Some(reply),
            events: Some(events),
            limits,
            resume,
            guard,
            stop: None,
            closing: false,
        }
    }

    /// Whether a stop cut this statement short.
    fn stopped(&self) -> bool {
        self.stop.is_some()
    }

    fn columns(&mut self, columns: Vec<ColumnInfo>) {
        if self.stopped() {
            return;
        }
        if let Some(r) = self.reply.take() {
            let _ = r.send(Ok(columns));
        }
    }

    /// Reports `e` as the statement's error; one its caller cannot receive, because the
    /// outcome went out already or the stream is gone, is kept instead. A stopped send
    /// reports its cause instead, through `halt`.
    async fn fail(&mut self, e: ExecuteError, owed: &mut Owed) {
        owed.send_failed = true;
        if self.stopped() {
            return;
        }
        let undelivered = match (self.reply.take(), self.events.take()) {
            (Some(r), _) => r.send(Err(e)).err().and_then(Result::err),
            (None, Some(events)) => match events.send(Event::Failed(e)).await {
                Err(mpsc::error::SendError(Event::Failed(e))) => Some(e),
                _ => None,
            },
            (None, None) => Some(e),
        };
        if let Some(e) = undelivered {
            let Lost(e) = owed.unheard(Lost(e));
            owed.keep(e);
        }
    }

    /// Answers the stopped statement with its cause; returns the cause when the outcome went
    /// out already, so the next `Next` owes it. A stream dropped since takes it as delivered.
    async fn halt(&mut self) -> Option<Stop> {
        let why = self.stop?;
        match (self.reply.take(), self.events.take()) {
            (Some(r), _) => drop(r.send(Err(why.error()))),
            (None, Some(events)) => drop(events.send(Event::Failed(why.error())).await),
            (None, None) => return Some(why),
        }
        None
    }

    /// Sends the outcome; nothing follows it on this stream.
    async fn done(&mut self, outcome: Outcome) {
        if self.stopped() {
            return;
        }
        if let Some(events) = self.events.take() {
            let _ = events.send(Event::Done(outcome)).await;
        }
    }

    /// Whether the stream still listens and the send goes on; a stop ends the wait for the
    /// caller, so the response can be read on through the acknowledgement.
    async fn send(&mut self, event: Event) -> bool {
        // Rows only go out mid-set, and a stopped send's open set is cut.
        if self.stop.is_none() {
            self.stop = self.guard.stopped();
        }
        if self.stopped() {
            return false;
        }
        let Some(events) = self.events else {
            return false;
        };
        match unless_stopped(self.guard, events.send(event)).await {
            Ok(sent) => sent.is_ok(),
            Err(why) => {
                self.stop = Some(why);
                false
            }
        }
    }
}

/// The result set an item is reading: which cells are numbers, and the rows so far.
struct Open {
    numbers: Vec<bool>,
    builder: BatchBuilder,
    scratch: Vec<String>,
    rows: u64,
}

impl Open {
    /// The set's columns and an empty reader for its rows; a type with no name fails by name.
    fn new(meta: &ResultMetadata) -> Result<(Vec<ColumnInfo>, Open), ExecuteError> {
        let mut infos = Vec::new();
        let mut numbers = Vec::new();
        for column in meta.columns() {
            let kind = column
                .type_info()
                .and_then(|ty| wire_type(ty, column.user_type()));
            let Some((name, number)) = kind else {
                let reason = format!(
                    "column {} has SQL Server type {:?}, which Dbento cannot show yet",
                    column.name(),
                    column.column_type()
                );
                return Err(ExecuteError::unreadable(reason, false));
            };
            infos.push(ColumnInfo::new(column.name(), name, None));
            numbers.push(number);
        }
        let set = Open {
            builder: BatchBuilder::new(numbers.len()),
            scratch: vec![String::new(); numbers.len()],
            numbers,
            rows: 0,
        };
        Ok((infos, set))
    }

    /// Appends `row`, returning the batches it closed.
    fn push(&mut self, row: &Row) -> Result<Vec<ResultBatch>, ExecuteError> {
        let mut cells = Vec::with_capacity(self.numbers.len());
        for ((column, data), buf) in row.cells().zip(self.scratch.iter_mut()) {
            cells.push(render(column.name(), data, buf)?);
        }
        let numbers = &self.numbers;
        let closed = self.builder.push_typed_row(&cells, |i| numbers[i]);
        self.rows += 1;
        let full = self.builder.is_full().then(|| self.builder.finish());
        Ok(closed.into_iter().chain(full).collect())
    }
}

/// Delivers one item from its opening token: a result set, a row count, an error, or (for
/// `None`) the one empty result of a response with no item. Under `last` the rest of the
/// response is drained and its result sets counted. Returns whether the script ends here.
async fn run_item(
    reader: &mut Reader<'_>,
    lead: Option<Lead>,
    last: bool,
    out: &mut Out<'_>,
    owed: &mut Owed,
) -> Result<bool, Lost> {
    let mut outcome = Outcome {
        rows: 0,
        truncated: false,
        rows_affected: None,
        truncated_by: None,
        extra_results: 0,
        rolled_back: false,
        consumed_capacity: None,
    };
    match lead {
        // A stopped send that yields no item was cut before its first.
        None => out.stop = out.guard.stopped(),
        Some(Lead::Error(e)) => {
            out.fail(e, owed).await;
            return Ok(true);
        }
        Some(Lead::Count(n)) => outcome.rows_affected = Some(n),
        Some(Lead::Set(meta)) => {
            let (columns, mut set) = match Open::new(&meta) {
                Ok(opened) => opened,
                Err(e) => {
                    out.fail(e, owed).await;
                    return Ok(true);
                }
            };
            out.columns(columns);
            loop {
                match reader.next().await? {
                    Some(Tok::Row(row)) => {
                        // This row proves a bound was reached. A row cut under Park waits with
                        // it held for more; any other cut ends the item before it.
                        let mut cut = out.limits.cut(set.rows, set.builder.total_bytes());
                        while cut == Some(TruncatedBy::Rows) && out.resume.is_some() {
                            if !park(&mut set, out).await {
                                return abandon(reader, true, last, out, owed).await;
                            }
                            cut = out.limits.cut(set.rows, set.builder.total_bytes());
                        }
                        if let Some(by) = cut {
                            return cut_item(reader, set, by, last, out, owed).await;
                        }
                        let batches = match set.push(&row) {
                            Ok(b) => b,
                            Err(e) => {
                                out.fail(e, owed).await;
                                return Ok(true);
                            }
                        };
                        for batch in batches {
                            if !out.send(Event::Batch(batch)).await {
                                return abandon(reader, true, last, out, owed).await;
                            }
                        }
                    }
                    Some(Tok::Done(d)) if d.kind == DoneKind::DoneProc => {}
                    // Attention closes the statement it cut with an error DONE, then
                    // acknowledges in a DONE of its own.
                    Some(Tok::Done(d))
                        if d.attention || (d.error && out.guard.stopped().is_some()) =>
                    {
                        out.stop = Some(out.guard.stopped().unwrap_or(Stop::Cancelled));
                        break;
                    }
                    Some(Tok::Done(_)) | None => break,
                    Some(Tok::Meta(m)) => {
                        reader.held = Some(Tok::Meta(m));
                        break;
                    }
                    Some(Tok::Error(e)) => {
                        out.fail(e, owed).await;
                        return Ok(true);
                    }
                }
            }
            outcome.rows = set.rows;
            if !set.builder.is_empty() && !out.send(Event::Batch(set.builder.finish())).await {
                return abandon(reader, false, last, out, owed).await;
            }
        }
    }
    out.columns(Vec::new());
    let mut error = None;
    if last {
        let guard = reader.guard;
        let (sets, e) = capped(guard, owed, reader.drain()).await?;
        outcome.extra_results = sets;
        error = e;
    }
    match error {
        Some(e) => out.fail(e, owed).await,
        None => out.done(outcome).await,
    }
    Ok(false)
}

/// The outcome of a result cut after `rows` rows.
fn truncated(rows: u64, by: TruncatedBy) -> Outcome {
    Outcome {
        rows,
        truncated: true,
        rows_affected: None,
        truncated_by: Some(by),
        extra_results: 0,
        rolled_back: false,
        consumed_capacity: None,
    }
}

/// Parks at a row cut: hands over the rows so far and the cut, then waits for `extend`.
/// `Some(n)` raises the row bound by n and `None` lifts it; false means the stream is gone.
async fn park(set: &mut Open, out: &mut Out<'_>) -> bool {
    if !set.builder.is_empty() && !out.send(Event::Batch(set.builder.finish())).await {
        return false;
    }
    if !out
        .send(Event::Parked(truncated(set.rows, TruncatedBy::Rows)))
        .await
    {
        return false;
    }
    let guard = out.guard;
    let more = match out.resume.as_mut() {
        Some(resume) => match unless_stopped(guard, resume.recv()).await {
            Ok(more) => more,
            Err(why) => {
                out.stop = Some(why);
                None
            }
        },
        None => None,
    };
    let Some(more) = more else {
        return false;
    };
    out.limits.max_rows = more.and_then(|m| out.limits.max_rows.map(|r| r.saturating_add(m)));
    true
}

/// Ends an item at a cut: the rows so far and the truncated outcome go out, then `Close`
/// leaves the send to `close_at_cut` and any other mode drains the rest.
async fn cut_item(
    reader: &mut Reader<'_>,
    mut set: Open,
    by: TruncatedBy,
    last: bool,
    out: &mut Out<'_>,
    owed: &mut Owed,
) -> Result<bool, Lost> {
    if set.builder.is_empty() || out.send(Event::Batch(set.builder.finish())).await {
        out.done(truncated(set.rows, by)).await;
    }
    if out.limits.on_truncate == OnTruncate::Close {
        out.closing = true;
        return Ok(true);
    }
    abandon(reader, true, last, out, owed).await
}

/// The rest of the item (under `last`, of the response) is read past within `DRAIN_CAP`, and
/// an error in it kept for the next settle or close; that error ends the script. A stopped
/// send is left to `settle_item`, which reads it through the acknowledgement.
async fn abandon(
    reader: &mut Reader<'_>,
    mid_set: bool,
    last: bool,
    out: &mut Out<'_>,
    owed: &mut Owed,
) -> Result<bool, Lost> {
    if out.stopped() {
        return Ok(true);
    }
    let guard = reader.guard;
    let error = capped(guard, owed, async {
        let mut error = if mid_set {
            reader.skip_set().await?
        } else {
            None
        };
        if last && error.is_none() {
            error = reader.drain().await?.1;
        }
        Ok(error)
    })
    .await?;
    Ok(match error {
        Some(e) => {
            owed.keep(e);
            true
        }
        None => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The live lock test can only bound the wait loosely, because the server sometimes gives up
    /// early, so the exact value is pinned here.
    type Answer = Result<Result<Vec<Vec<Option<String>>>, ExecuteError>, Lost>;

    async fn never_sent() -> Answer {
        panic!("a statement was sent on a lost client")
    }

    #[tokio::test]
    async fn a_lost_client_answers_every_later_catalog_call_without_sending() {
        let mut lost = false;
        let ok: Answer = Ok(Ok(vec![vec![Some("1".to_owned())]]));
        assert_eq!(
            fused(&mut lost, async { ok }).await,
            Ok(vec![vec![Some("1".to_owned())]]),
            "an answer passes through"
        );
        let refused: Answer = Ok(Err(ExecuteError::SessionClosed));
        assert!(
            fused(&mut lost, async { refused }).await.is_err(),
            "a statement error"
        );
        assert!(!lost, "a statement error leaves the client usable");
        let broke: Answer = Err(Lost(ExecuteError::SessionClosed));
        assert!(fused(&mut lost, async { broke }).await.is_err(), "the loss");
        assert!(lost, "the loss is remembered");
        assert_eq!(
            fused(&mut lost, never_sent()).await,
            Err(LOST.to_owned()),
            "a later call is answered without sending"
        );
    }

    #[test]
    fn a_refused_write_names_the_fix_for_the_session_kind() {
        let write = Classification {
            writes: Writes::Yes,
            unguarded: Vec::new(),
            transaction_control: false,
            categories: Vec::new(),
            implicit_commit: false,
            session_only: false,
        };
        let message = |ai| match refusal(&write, false, ai) {
            Some(ExecuteError::ReadOnlyViolation {
                message,
                saved_nothing,
                ..
            }) => {
                assert!(saved_nothing, "it was never sent");
                message
            }
            other => panic!("not a read-only refusal: {other:?}"),
        };
        assert!(
            message(false).contains("set read_only_user"),
            "a plain session"
        );
        assert!(
            message(true).contains("take ai.user's write rights away")
                && !message(true).contains("read_only_user"),
            "an AI session"
        );
        assert!(
            refusal(&write, true, true).is_none(),
            "the database refuses it"
        );
    }

    #[test]
    fn a_batch_whose_fence_did_not_open_saved_nothing() {
        let sql = "EXEC('INSERT dbo.t VALUES (1)')";
        let e = not_opened();
        assert_eq!(e.write_fate(Engine::Mssql, sql), crate::WriteFate::NotSaved);
        assert_eq!(e.unsure_write(Engine::Mssql, sql), None);
    }

    /// A verdict can answer the request for the next batch, which was never sent, so it must
    /// name the batch that ran and tell its doubt by itself.
    #[test]
    fn each_verdict_of_the_fence_is_the_ran_batchs_and_tells_its_doubt_once() {
        let ran = "EXEC('INSERT dbo.t VALUES (1)')";
        for text in [LOW_COUNT, UNCONFIRMED_CUT, BAD_CLOSE_OUT] {
            let e = fence_verdict(text);
            assert_eq!(e.write_fate(Engine::Mssql, ran), crate::WriteFate::Unknown);
            assert_eq!(e.unsure_write(Engine::Mssql, ran), None, "no second doubt");
            let said = e.to_string();
            assert!(
                said.starts_with(&format!("read-only session: {text}; ")),
                "{said}"
            );
            assert_eq!(said.matches("may have committed").count(), 1, "{said}");
            assert_eq!(said.matches("check before").count(), 1, "{said}");
            // The app looks for this advice to mark the statement as unsure.
            assert!(said.ends_with("check before running it again"), "{said}");
            // Batch 0 of two ran, and asking for batch 1 answered with the verdict.
            let mut trail = crate::RunTrail::default();
            trail.executed(0);
            trail.wrote(0, ran);
            assert_eq!(
                trail.owns(Engine::Mssql, &e, false),
                Some(Some(0)),
                "{said}"
            );
            assert_eq!(trail.message(Engine::Mssql, &e), said);
        }
    }

    #[test]
    fn a_catalog_call_waits_five_seconds_for_a_lock() {
        assert!(CATALOG_SETTINGS.starts_with("SET LOCK_TIMEOUT 5000;"));
    }

    #[test]
    fn owed_errors_come_out_oldest_first_and_a_closing_error_is_never_lost() {
        let mut owed = Owed::default();
        owed.keep(ExecuteError::database(
            "8134",
            "Divide by zero error encountered.",
        ));
        owed.keep(ExecuteError::database("208", "Invalid object name 'x'."));
        owed.keep(ExecuteError::StoppedAtDrainCap);
        owed.keep(ExecuteError::SessionClosed);
        assert!(matches!(owed.take(), Some(ExecuteError::Database { code, .. }) if code == "8134"));
        assert!(matches!(owed.take(), Some(ExecuteError::StoppedAtDrainCap)));
        assert!(owed.take().is_none());
    }

    // A close that finds nothing owed reads as clean, so a loss nobody met is kept for it.
    #[test]
    fn a_client_lost_after_its_outcome_went_out_is_kept_for_the_close() {
        let mut owed = Owed::default();
        let lost = owed.unheard(Lost(ExecuteError::SessionClosed));
        owed.keep(lost.0);
        assert!(matches!(owed.take(), Some(ExecuteError::SessionClosed)));
        assert!(owed.take().is_none());
        let lost = owed.unheard(Lost(ExecuteError::StoppedAtDrainCap));
        owed.keep(lost.0);
        assert!(matches!(owed.take(), Some(ExecuteError::StoppedAtDrainCap)));
        assert!(owed.take().is_none());
    }

    #[test]
    fn only_a_later_result_continues_its_send_and_it_keeps_the_sends_writes() {
        let batches = sends("SELECT 1; DELETE FROM dbo.t");
        let first = first_result(&batches[0]);
        assert!(!first.continues);
        assert!(!first.prepared.classification.unguarded.is_empty());
        let later = later_result(&batches[0]);
        assert!(later.continues);
        assert_eq!(later.prepared.sql, first.prepared.sql);
        assert_eq!(later.prepared.classification.writes, Writes::Yes);
        assert!(later.prepared.classification.unguarded.is_empty());
    }

    #[test]
    fn a_fence_verdict_outranks_an_older_unread_error() {
        let mut owed = Owed::default();
        owed.keep(ExecuteError::database("208", "Invalid object name 'x'."));
        owed.keep(fence_verdict(LOW_COUNT));
        assert!(matches!(
            owed.take(),
            Some(ExecuteError::ReadOnlyViolation { .. })
        ));
    }

    #[test]
    fn only_one_set_of_one_int_column_and_one_row_is_a_close_out() {
        assert_eq!(close_out_count(1, 1, &[Some(2)]), Some(2));
        assert_eq!(close_out_count(1, 1, &[Some(0)]), Some(0));
        for (sets, columns, cells) in [
            (0, 0, &[][..]),
            (1, 1, &[][..]),
            (1, 1, &[None][..]),
            (1, 1, &[Some(2), Some(2)][..]),
            (1, 2, &[Some(2)][..]),
            (2, 1, &[Some(2)][..]),
        ] {
            assert_eq!(
                close_out_count(sets, columns, cells),
                None,
                "{sets} {columns}"
            );
        }
    }

    #[test]
    fn a_principal_that_can_write_is_refused_only_as_the_read_only_user() {
        assert_eq!(write_level(&[], false), Ok(true));
        assert_eq!(write_level(&[], true), Ok(true));
        let held = ["db_owner".to_owned(), "INSERT".to_owned()];
        assert_eq!(write_level(&held, true), Ok(false));
        let e = write_level(&held, false).unwrap_err();
        assert!(
            e.contains("cannot enforce read-only") && e.contains("db_owner, INSERT (2 in all)"),
            "{e}"
        );
    }

    #[test]
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "any other error fails the test"
    )]
    fn a_failed_switch_names_the_key_it_came_from() {
        let msg = |ai| match switch_failed("app@db:1433", "dbento_ai", ai, &"no such user (15517)")
        {
            ConnectError::Open { message, .. } => message,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            msg(true),
            "app@db:1433: ai.user \"dbento_ai\": no such user (15517)"
        );
        assert_eq!(
            msg(false),
            "app@db:1433: read_only_user \"dbento_ai\": no such user (15517)"
        );
    }

    #[test]
    fn only_a_read_only_session_reports_the_database_refusing_its_writes() {
        let cannot_write = write_level(&[], true).unwrap();
        assert!(database_refuses(true, cannot_write));
        assert!(
            !database_refuses(false, cannot_write),
            "a writable AI session's denied write is the server's own error"
        );
        let can_write = write_level(&["INSERT".to_owned()], true).unwrap();
        assert!(!database_refuses(true, can_write));
    }

    #[test]
    fn the_state_comes_from_the_probe_when_there_is_one() {
        let open = [1, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(txn_state([0; 8], None), TxnState::Idle);
        assert_eq!(txn_state(open, None), TxnState::Open);
        assert_eq!(
            txn_state(open, Some((0, 0))),
            TxnState::Idle,
            "the probe outranks"
        );
        assert_eq!(
            txn_state([0; 8], Some((1, 1))),
            TxnState::Open,
            "an implicit transaction"
        );
        assert_eq!(txn_state(open, Some((2, 1))), TxnState::Open, "nested");
        assert_eq!(txn_state(open, Some((1, -1))), TxnState::Failed, "doomed");
    }

    #[test]
    fn a_probe_answer_waits_for_the_end_of_its_response() {
        let cell = TxnCell::new(TxnState::Idle);
        let txn = TxnPublisher::new(cell.clone(), true);
        let open = [1, 0, 0, 0, 0, 0, 0, 0];
        txn.response_end(open);
        assert_eq!(cell.get(), TxnState::Open);
        txn.probed(TxnState::Idle);
        assert_eq!(cell.get(), TxnState::Open, "nothing changes mid-response");
        txn.response_end(open);
        assert_eq!(
            cell.get(),
            TxnState::Idle,
            "the probe outranks the descriptor"
        );
        txn.response_end(open);
        assert_eq!(cell.get(), TxnState::Open, "a probe answer is used once");
        txn.lost();
        assert_eq!(cell.get(), TxnState::Unknown);
    }

    #[test]
    fn a_read_only_or_ai_session_never_publishes() {
        let cell = TxnCell::new(TxnState::Idle);
        let txn = TxnPublisher::new(cell.clone(), false);
        txn.probed(TxnState::Open);
        txn.response_end([1, 0, 0, 0, 0, 0, 0, 0]);
        txn.lost();
        assert_eq!(cell.get(), TxnState::Idle);
    }

    #[test]
    fn only_one_set_of_two_columns_and_one_full_row_is_a_probe_answer() {
        assert_eq!(probe_answer(1, 2, &[(Some(1), Some(1))]), Some((1, 1)));
        assert_eq!(probe_answer(1, 2, &[(Some(0), Some(0))]), Some((0, 0)));
        assert_eq!(probe_answer(1, 2, &[(Some(1), Some(-1))]), Some((1, -1)));
        for (sets, columns, rows) in [
            (0, 0, &[][..]),
            (1, 2, &[][..]),
            (1, 2, &[(None, Some(0))][..]),
            (1, 2, &[(Some(0), None)][..]),
            (1, 1, &[(Some(0), Some(0))][..]),
            (2, 2, &[(Some(0), Some(0))][..]),
            (1, 2, &[(Some(0), Some(0)), (Some(0), Some(0))][..]),
        ] {
            assert_eq!(
                probe_answer(sets, columns, rows),
                None,
                "{sets} {columns} {rows:?}"
            );
        }
    }

    #[test]
    fn a_stale_descriptor_is_forgotten_and_probed_once_more() {
        assert_eq!(after_probe(Probed::Stale, false), ProbeStep::Retry);
        assert_eq!(after_probe(Probed::Stale, true), ProbeStep::Lose);
        assert_eq!(
            after_probe(Probed::Answer(0, 0), true),
            ProbeStep::Publish(TxnState::Idle)
        );
        assert_eq!(
            after_probe(Probed::Answer(1, 1), false),
            ProbeStep::Publish(TxnState::Open)
        );
        assert_eq!(
            after_probe(Probed::Answer(1, -1), false),
            ProbeStep::Publish(TxnState::Failed)
        );
        assert_eq!(
            after_probe(Probed::Unreadable, false),
            ProbeStep::Publish(TxnState::Unknown)
        );
    }

    #[test]
    fn commit_is_refused_unsent_on_a_doomed_or_missing_transaction() {
        assert!(matches!(commit_refusal((1, -1)), Some(TxnError::Failed)));
        assert!(matches!(commit_refusal((0, 0)), Some(TxnError::NotOpen)));
        assert!(commit_refusal((1, 1)).is_none());
        assert!(commit_refusal((3, 1)).is_none(), "nested levels all commit");
    }

    #[test]
    fn an_unread_commit_answer_is_kept_and_clears_its_flag_only_when_it_tells_the_end() {
        let refused = || TxnError::Session(ExecuteError::database("3998", "doomed"));
        let unknown = || TxnError::CommitUnknown(ExecuteError::SessionClosed);
        for (answer, told, still_sent) in [
            (Ok(()), None, false),
            (Err(TxnError::NotOpen), None, false),
            (Err(TxnError::Failed), None, false),
            (Err(refused()), Some("doomed (3998)"), false),
            (Err(unknown()), Some("the session is closed"), true),
        ] {
            let mut owed = Owed::default();
            let sent = AtomicBool::new(true);
            owed.unread_commit(answer, &sent);
            assert_eq!(sent.load(Ordering::SeqCst), still_sent, "{told:?}");
            let text = owed.take().map(|e| e.to_string());
            match told {
                None => assert_eq!(text, None),
                Some(t) => assert!(
                    text.as_deref().is_some_and(|s| s.starts_with(t)),
                    "{text:?}"
                ),
            }
            assert!(owed.take().is_none(), "told twice");
        }
        // The slot is taken: one error tells both, under the refusal's code.
        let mut owed = Owed::default();
        owed.keep(ExecuteError::database("208", "no table x"));
        owed.unread_commit(Err(refused()), &AtomicBool::new(true));
        let both = owed.take();
        assert!(
            matches!(&both, Some(ExecuteError::Database { code, message, .. })
                if code == "3998" && message == "an earlier statement failed: no table x (208); doomed"),
            "{both:?}"
        );
        assert!(owed.take().is_none());
    }
}
