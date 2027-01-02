//! The Postgres driver over tokio-postgres.
//!
//! The `Connection` future runs on a spawned task and does all socket I/O; scripts share the
//! session's `Arc<Client>`. Each statement is prepared first, for its column types and so a
//! failing statement runs nothing, then run with the simple query protocol so every value
//! arrives as the server's own text. A read-only session runs each statement in its own
//! `BEGIN READ ONLY` transaction, which the session ends before its next request or at the
//! end of the script.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::ops::{ControlFlow, Range};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures_util::{FutureExt as _, Stream, StreamExt as _};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls_platform_verifier::Verifier;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tokio::sync::watch;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tokio_postgres::config::{Host, SslMode};
use tokio_postgres::error::ErrorPosition;
use tokio_postgres::tls::{MakeTlsConnect, TlsConnect};
use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use tokio_postgres::{
    CancelToken, Client, Column, Config, NoTls, Row, SimpleQueryMessage, SimpleQueryRow,
    SimpleQueryStream, Statement,
};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::ca::CaPem;
use crate::classify::{BlockEnd, PgReach, leading_keyword, pg_classification, pg_reach};
use crate::introspect::{
    ColumnMeta, IntrospectError, RELATION_CAP, Relation, RelationKind, RelationList, RelationRef,
    SchemaInfo, capped,
};
use crate::params::pg::PgPiece;
use crate::proxy_route::ProxyRoute;
use crate::rowedit::{Param, PrintLooks, PrintSettings, looks_of, pg_print_settings};
use crate::secrets::{is_encrypted_pem, key_passphrase_env_var};
use crate::session::{
    CancelHandle, Classification, ConnectError, ConnectParams, ConnectReason, DRAIN_CAP, Driver,
    ExecuteError, ExtendError, Limits, OnTruncate, Outcome, Prepared, StreamItem, TlsSetting,
    TruncatedBy, Writes, dial_cause, earlier_failed, io_cause,
};
use crate::split::split;
use crate::ssh::stream::{DbStream, DialError, dial};
use crate::ssh::{Dialer, SshLink, tunnel_target};
use crate::txn::{TxnError, TxnState};
use crate::unconfirmed::may_persist;
use crate::value::{BatchBuilder, CellRef, ColumnInfo, ColumnSource};
use crate::workspace::{ConnectionConfig, TlsMode};
use crate::{Engine, ParamError, ParamValue, ParamValues, Secret};

/// Startup options: UTF-8 text in the forms the grid expects, then the connection's settings,
/// then the statement timeout. Values escape whitespace and `\` so one setting is one option.
fn startup_options(settings: &BTreeMap<String, String>, timeout: Option<Duration>) -> String {
    let mut out =
        String::from("-c client_encoding=UTF8 -c bytea_output=hex -c application_name=dbento");
    for (name, value) in settings {
        out.push_str(" -c ");
        out.push_str(name);
        out.push('=');
        for c in value.chars() {
            if c == '\\' || c.is_whitespace() {
                out.push('\\');
            }
            out.push(c);
        }
    }
    if let Some(d) = timeout {
        // Whole milliseconds, rounded up: 0 would disable the timeout.
        out.push_str(&format!(
            " -c statement_timeout={}",
            d.as_micros().div_ceil(1000).max(1)
        ));
    }
    out
}

/// How long a connect, from TCP through auth, may take before it fails; without it a host
/// that drops SYNs or a server that never answers the startup hangs for minutes or forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// TCP keepalive: probe a connection idle this long, then every interval, and drop it after
/// this many unanswered probes, so a silent network drop ends an idle session within about
/// a minute rather than the OS default of over two hours.
const KEEPALIVE_IDLE: Duration = Duration::from_secs(30);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);
const KEEPALIVE_RETRIES: u32 = 3;

/// Host (a leading `/` is a socket directory), port, user, dbname, password, options, ssl mode.
fn pg_config(
    conn: &ConnectionConfig,
    secret: Option<&Secret>,
    timeout: Option<Duration>,
) -> Config {
    let mut config = Config::new();
    config
        .ssl_mode(SslMode::Disable)
        .connect_timeout(CONNECT_TIMEOUT)
        .keepalives(true)
        .keepalives_idle(KEEPALIVE_IDLE)
        .keepalives_interval(KEEPALIVE_INTERVAL)
        .keepalives_retries(KEEPALIVE_RETRIES)
        .options(startup_options(conn.settings(), timeout));
    if let Some(host) = conn.host() {
        config.host(host);
    }
    if let Some(port) = conn.port() {
        config.port(port);
    }
    if let Some(user) = conn.user() {
        config.user(user);
    }
    if let Some(database) = conn.database() {
        config.dbname(database);
    }
    if let Some(secret) = secret {
        config.password(secret.expose());
    }
    config
}

/// The cause a server error's SQLSTATE names.
fn server_cause(code: &tokio_postgres::error::SqlState) -> ConnectReason {
    match code.code() {
        "28P01" | "28000" => ConnectReason::LoginRefused,
        "3D000" => ConnectReason::NoDatabase,
        "53300" => ConnectReason::TooManyConnections,
        _ => ConnectReason::Other,
    }
}

/// The server's message for a server error; a TLS failure as `Tls`; else the target plus the
/// error and its sources.
fn connect_error(conn: &ConnectionConfig, e: tokio_postgres::Error) -> ConnectError {
    if let Some(db) = e.as_db_error() {
        return ConnectError::Open {
            message: db.message().to_owned(),
            cause: server_cause(db.code()),
        };
    }
    let mut chain = String::new();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        if !chain.is_empty() {
            chain.push_str(": ");
        }
        chain.push_str(&s.to_string());
        source = s.source();
    }
    // The connect timeout surfaces as an io TimedOut at the end of the source chain.
    let mut cause = std::error::Error::source(&e);
    while let Some(s) = cause {
        if s.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::TimedOut)
        {
            return timed_out(conn);
        }
        cause = s.source();
    }
    // tokio-postgres has no public error kind; every TLS failure, including a server that
    // refuses TLS, displays exactly this text, with the cause in the source chain.
    if e.to_string() == "error performing TLS handshake" {
        return tls_error(conn, chain);
    }
    let mut message = format!("{}: {e}", conn.display_target());
    if !chain.is_empty() {
        message.push_str(": ");
        message.push_str(&chain);
    }
    let cause = dial_cause(&e);
    if cause == ConnectReason::NothingListens {
        let address = format!(
            "{}:{}",
            conn.host().unwrap_or_default(),
            conn.port().unwrap_or(5432)
        );
        return ConnectError::Refused { address, message };
    }
    ConnectError::Open { message, cause }
}

/// The connect did not finish within `CONNECT_TIMEOUT`, naming the host and port.
fn timed_out(conn: &ConnectionConfig) -> ConnectError {
    let host = conn.host().unwrap_or_default();
    let port = conn.port().map(|p| format!(":{p}")).unwrap_or_default();
    ConnectError::Open {
        message: format!(
            "{}: host {host}{port} did not answer within {} s",
            conn.display_target(),
            CONNECT_TIMEOUT.as_secs()
        ),
        cause: ConnectReason::TimedOut {
            after: CONNECT_TIMEOUT,
        },
    }
}

/// The two ways out of a refused server certificate, one wording for every engine's hint.
pub(crate) const TLS_WAYS_OUT: &str = "trust the server's CA with tls_ca, or set tls = \"off\"";

pub(crate) fn tls_error(conn: &ConnectionConfig, message: String) -> ConnectError {
    ConnectError::Tls {
        host: conn.host().unwrap_or_default().to_owned(),
        message,
    }
}

/// A `TlsFile` error for the file `setting` names; `reason` must not contain the path.
pub(crate) fn tls_file_error(
    conn: &ConnectionConfig,
    setting: TlsSetting,
    path: &Path,
    reason: String,
) -> ConnectError {
    ConnectError::TlsFile {
        host: conn.host().unwrap_or_default().to_owned(),
        setting,
        path: path.to_path_buf(),
        reason,
    }
}

/// The client certificate chain and key from `tls_cert` and `tls_key`, when both are set.
/// An encrypted PKCS#8 key is decrypted with `passphrase`; a missing or wrong one is an error
/// that names the key file and where a passphrase goes, never the passphrase itself.
pub(crate) fn client_auth(
    conn: &ConnectionConfig,
    passphrase: Option<&Secret>,
) -> Result<Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>, ConnectError> {
    let (Some(cert_path), Some(key_path)) = (conn.tls_cert(), conn.tls_key()) else {
        return Ok(None);
    };
    let fail = |what: String| tls_file_error(conn, TlsSetting::Key, key_path, what);
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .and_then(|it| it.collect())
        .map_err(|e| tls_file_error(conn, TlsSetting::Cert, cert_path, e.to_string()))?;
    if chain.is_empty() {
        return Err(tls_file_error(
            conn,
            TlsSetting::Cert,
            cert_path,
            "no certificates".to_owned(),
        ));
    }
    let pem = std::fs::read(key_path).map_err(|e| fail(e.to_string()))?;
    let key = if is_encrypted_pem(&pem) {
        let name = conn.secret_owner();
        let Some(passphrase) = passphrase else {
            return Err(fail(format!(
                "the key is encrypted and no passphrase was found: run `dbento secret set \
                 --tls-key {name}` or set {}",
                key_passphrase_env_var(name)
            )));
        };
        let text = std::str::from_utf8(&pem).map_err(|_| fail("not a PEM file".to_owned()))?;
        let (_, encrypted) = pkcs8::SecretDocument::from_pem(text)
            .map_err(|e| fail(format!("not an encrypted PKCS#8 key: {e}")))?;
        let info = pkcs8::EncryptedPrivateKeyInfoRef::try_from(encrypted.as_bytes())
            .map_err(|e| fail(format!("not an encrypted PKCS#8 key: {e}")))?;
        // A wrong passphrase decrypts to garbage that fails the padding or DER check.
        let plain = info
            .decrypt(passphrase.expose())
            .map_err(|_| fail("cannot decrypt the key: wrong passphrase".to_owned()))?;
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(plain.as_bytes().to_vec()))
    } else if pem.windows(10).any(|w| w == b"Proc-Type:") {
        return Err(fail(
            "legacy encrypted PEM keys are not supported; convert it with \
             `openssl pkcs8 -topk8 -v2 aes-256-cbc`"
                .to_owned(),
        ));
    } else {
        PrivateKeyDer::from_pem_slice(&pem).map_err(|e| fail(e.to_string()))?
    };
    Ok(Some((chain, key)))
}

/// The message for a `tls_ca` connection whose CA bytes were not read for this connect. It names
/// no path: an AI client sees connect errors.
pub(crate) const CA_UNREAD: &str = "the connection's tls_ca file was not read for this connect";

/// The certificates in `ca`, the `tls_ca` bytes bound when the secret was released; `None` when
/// `conn` sets no `tls_ca`. A set `tls_ca` without bytes is a `Tls` error; bytes that hold no
/// certificate, or a malformed one, are a `TlsFile` error.
pub(crate) fn ca_certificates(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
) -> Result<Option<Vec<CertificateDer<'static>>>, ConnectError> {
    if conn.tls_ca().is_none() {
        return Ok(None);
    }
    let Some(ca) = ca else {
        return Err(tls_error(conn, CA_UNREAD.to_owned()));
    };
    let fail = |reason: String| tls_file_error(conn, TlsSetting::Ca, ca.path(), reason);
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca.bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| fail(e.to_string()))?;
    // A CA file that adds no roots is a mistake the user should hear about, not ignore.
    if certs.is_empty() {
        return Err(fail("no certificates".to_owned()));
    }
    Ok(Some(certs))
}

/// A rustls connector that trusts the platform's roots plus the certificates in `ca`,
/// presenting the client certificate when one is configured.
/// There is deliberately no non-verifying mode.
fn rustls_connector(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<MakeRustlsConnect, ConnectError> {
    rustls_config(conn, ca, passphrase).map(MakeRustlsConnect::new)
}

/// The client configuration behind `rustls_connector`, also used by SurrealDB's WebSocket.
pub(crate) fn rustls_config(
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    passphrase: Option<&Secret>,
) -> Result<rustls::ClientConfig, ConnectError> {
    let client = client_auth(conn, passphrase)?;
    let provider = Arc::new(crate::tls::ring_provider());
    let extra = ca_certificates(conn, ca)?.unwrap_or_default();
    let verifier = Verifier::new_with_extra_roots(extra, Arc::clone(&provider))
        .map_err(|e| tls_error(conn, e.to_string()))?;
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| tls_error(conn, e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier));
    match client {
        None => Ok(builder.with_no_client_auth()),
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|e| tls_error(conn, format!("client certificate: {e}"))),
    }
}

/// The connector a session was opened with; its cancel request must use the same one.
#[derive(Clone)]
enum Connector {
    Plain,
    Rustls(MakeRustlsConnect),
}

/// Where a cancel request connects: the session's first host and port.
#[derive(Clone)]
enum CancelTarget {
    Tcp {
        host: String,
        port: u16,
    },
    /// The socket file itself, not its directory.
    #[cfg(unix)]
    Unix(PathBuf),
    /// A fresh channel through the session's SSH link, to the host as the SSH server
    /// resolves it; weak, so a pending cancel never keeps SSH open.
    Ssh {
        link: Weak<SshLink>,
        host: String,
        port: u16,
    },
    /// A fresh connection through the session's proxy, to the host as the proxy resolves it.
    Proxy {
        route: Arc<ProxyRoute>,
        host: String,
        port: u16,
    },
}

impl CancelTarget {
    fn of(config: &Config) -> Option<Self> {
        let port = config.get_ports().first().copied().unwrap_or(5432);
        match config.get_hosts().first()? {
            Host::Tcp(host) => Some(CancelTarget::Tcp {
                host: host.clone(),
                port,
            }),
            #[cfg(unix)]
            Host::Unix(dir) => Some(CancelTarget::Unix(dir.join(format!(".s.PGSQL.{port}")))),
        }
    }
}

/// Drives a session's connection until every client handle is gone, holding `alive` so the
/// session learns when it ends.
fn run_connection<F>(connection: F, alive: watch::Sender<()>) -> JoinHandle<()>
where
    F: Future + Send + 'static,
{
    tokio::spawn(async move {
        let _alive = alive;
        let _ = connection.await;
    })
}

/// How long a cancel request may take once its statement has ended, before the caller hears of
/// that end.
const CANCEL_WAIT: Duration = Duration::from_secs(2);

/// How long a sent cancel is watched for the server's hang-up, which is the server's own default
/// limit for reading one. Past it nobody can tell whether it still arrives.
const CANCEL_WATCH: Duration = Duration::from_secs(60);

/// Past the drain cap a stopped result is read on until nothing has arrived for this long.
const CAP_QUIET: Duration = Duration::from_secs(2);

/// However much still arrives, a stopped result is read no longer than this once its cancel
/// is done.
const CAP_WAIT_MAX: Duration = Duration::from_secs(15);

/// The steps in which the wait counts silence.
const CAP_TICK: Duration = Duration::from_millis(250);

/// Cancels whatever the session's connection is running; usable from any thread.
pub(crate) struct PgCancel {
    token: CancelToken,
    connector: Connector,
    runtime: Handle,
    /// Set by `cancel` and cleared when `settle` ends with no cancel on its way: a 57014 with it
    /// set was a cancel.
    requested: AtomicBool,
    target: Option<CancelTarget>,
    /// Cancel requests not yet known to have reached the server, but for a bare lookup's.
    inflight: Mutex<Vec<Inflight>>,
    /// How many cancels were sent and never seen to land. Each may still arrive at any time, so
    /// this only grows.
    stranded: AtomicUsize,
    /// How long a drain of what the session owes may run, and how long a send waits for a cancel:
    /// `DRAIN_CAP` unless a test shortens it.
    drain_cap: Duration,
    /// `CANCEL_WAIT` unless a test shortens it.
    wait: Duration,
    /// `CANCEL_WATCH` unless a test shortens it.
    watch: Duration,
}

/// Whether a cancel request may have been written, shared with the task that sends it.
type SentMark = Arc<watch::Sender<bool>>;

/// One cancel request and the task that sends it and watches where it ends up.
struct Inflight {
    task: JoinHandle<Landing>,
    sent: SentMark,
    /// Aborted before it was sent, as far as `fence` could tell.
    given_up: bool,
}

/// What earlier cancels may still do to a command sent now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fence {
    /// Nothing: each has landed or was never sent.
    Clear,
    /// One was sent and the server has not hung up yet, so waiting longer may help.
    Pending,
    /// One was sent and nobody will learn whether it arrives.
    Stranded,
}

impl PgCancel {
    /// Sends a cancel request from the session's runtime, over TLS when the session uses it.
    /// A no-op once that runtime has shut down: the spawned task is dropped unrun.
    pub(crate) fn cancel(&self) {
        // One lock for both, so `forget_request` cannot fall between them.
        let mut inflight = lock(&self.inflight);
        self.requested.store(true, Ordering::SeqCst);
        let sent = SentMark::default();
        let request = self.request(&sent);
        inflight.push(Inflight {
            task: self
                .runtime
                .spawn(watched(request, Arc::clone(&sent), self.watch)),
            sent,
            given_up: false,
        });
    }

    /// Cancels a dropped bare lookup, and tells where the cancel ended up. No statement of the
    /// user's is meant, so none reads its 57014 as a cancel of its own.
    fn cancel_bare(&self) -> watch::Receiver<Option<Landing>> {
        let (tell, landing) = watch::channel(None);
        let sent = SentMark::default();
        let (request, wait) = (self.request(&sent), self.wait);
        self.runtime.spawn(async move {
            let landing = match tokio::time::timeout(wait, request).await {
                Ok(landing) => landing,
                Err(_) if *sent.borrow() => Landing::Unknown,
                Err(_) => Landing::NotSent,
            };
            tell.send_replace(Some(landing));
        });
        landing
    }

    /// Whether a cancel's `Landing` can be known: tokio-postgres's own request, which a Unix
    /// socket under Rustls and a missing target fall back to, returns after the write.
    fn sees_landing(&self) -> bool {
        match (&self.connector, &self.target) {
            (_, None) => false,
            #[cfg(unix)]
            (Connector::Rustls(_), Some(CancelTarget::Unix(_))) => false,
            (Connector::Plain | Connector::Rustls(_), Some(_)) => true,
        }
    }

    /// The request itself, for the session's runtime since it opens its own connection.
    fn request(&self, sent: &SentMark) -> impl Future<Output = Landing> + Send + 'static {
        send_cancel(
            self.token.clone(),
            self.connector.clone(),
            self.target.clone(),
            Arc::clone(sent),
        )
    }

    /// Waits up to `wait` until no earlier cancel can land on what is sent next, and tells what
    /// is still in doubt. Past `wait` a request that has not left is given up, so it never will.
    /// A wait dropped midway leaves the rest for the next one.
    async fn fence(&self, wait: Duration) -> Fence {
        if tokio::time::timeout(wait, self.ended(|_| true))
            .await
            .is_err()
        {
            for cancel in lock(&self.inflight).iter_mut() {
                if !*cancel.sent.borrow() {
                    cancel.given_up = true;
                    cancel.task.abort();
                }
            }
            self.ended(|cancel| cancel.given_up).await;
            if !lock(&self.inflight).is_empty() {
                return Fence::Pending;
            }
        }
        if self.stranded.load(Ordering::SeqCst) > 0 {
            Fence::Stranded
        } else {
            Fence::Clear
        }
    }

    /// Waits until no request that is `awaited` is left. Each leaves `inflight` as its task ends,
    /// and one that was sent without being seen to land counts as stranded from then on.
    async fn ended(&self, awaited: impl Fn(&Inflight) -> bool) {
        std::future::poll_fn(|cx| {
            let mut inflight = lock(&self.inflight);
            inflight.retain_mut(|cancel| {
                let Poll::Ready(end) = cancel.task.poll_unpin(cx) else {
                    return true;
                };
                // An aborted task has no answer. Read only now, when it can write nothing more.
                let landing = end.unwrap_or(if *cancel.sent.borrow() {
                    Landing::Unknown
                } else {
                    Landing::NotSent
                });
                if landing == Landing::Unknown {
                    self.stranded.fetch_add(1, Ordering::SeqCst);
                }
                false
            });
            if inflight.iter().any(&awaited) {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }

    /// Forgets that a cancel was requested, unless one is on its way: its 57014 must not read as
    /// a timeout.
    fn forget_request(&self) {
        let inflight = lock(&self.inflight);
        if inflight.iter().all(|cancel| cancel.task.is_finished()) {
            self.requested.store(false, Ordering::SeqCst);
        }
    }

    /// How many cancels may still hit the next command.
    fn doubts(&self) -> usize {
        lock(&self.inflight).len() + self.stranded.load(Ordering::SeqCst)
    }

    /// Whether a 57014 is a cancel's: one was requested, or one may have arrived late.
    fn explains_a_stop(&self) -> bool {
        self.requested.load(Ordering::SeqCst) || self.stranded.load(Ordering::SeqCst) > 0
    }

    /// The last wait before a command whose way a settle has cleared. A cancel since then was
    /// aimed at that command, which is then never sent. `ends` is whether it ends the user's
    /// transaction, which goes ahead when no wait can end the doubt.
    async fn clear_for(&self, ends: impl FnOnce() -> bool) -> Result<(), ExecuteError> {
        let requested = || self.requested.load(Ordering::SeqCst);
        let fence = if requested() {
            Fence::Clear
        } else {
            self.fence(self.drain_cap).await
        };
        if requested() {
            return Err(ExecuteError::Cancelled);
        }
        match fence {
            Fence::Clear => Ok(()),
            Fence::Stranded if ends() => Ok(()),
            Fence::Pending => Err(ExecuteError::StopPending { stranded: false }),
            Fence::Stranded => Err(ExecuteError::StopPending { stranded: true }),
        }
    }
}

/// Runs a cancel `request` to its end: for `limit` at most until it is sent, and for `limit` at
/// most after that.
async fn watched(
    request: impl Future<Output = Landing>,
    sent: SentMark,
    limit: Duration,
) -> Landing {
    let mut request = std::pin::pin!(request);
    let mut mark = sent.subscribe();
    // The request is polled first, so the limit is only met by one that has not left.
    tokio::select! {
        biased;
        landing = &mut request => return landing,
        () = async { let _ = mark.wait_for(|sent| *sent).await; } => {}
        () = tokio::time::sleep(limit) => return Landing::NotSent,
    }
    let landing = tokio::time::timeout(limit, request).await;
    landing.unwrap_or(Landing::Unknown)
}

/// Where a cancel request ended up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Landing {
    /// It never left, so it can hit nothing.
    NotSent,
    /// The server has signalled the backend.
    Landed,
    /// It was sent and may still arrive.
    Unknown,
}

/// Sends one cancel request and, where the stream can be wrapped, returns only once the
/// server has hung up. A Unix socket under Rustls, or no target, falls back to tokio-postgres's
/// own request, which returns after the write. An SSH or proxy target only ever goes through
/// its route, and an SSH one does nothing once the link is gone. A failure leaves the statement
/// running. `sent` is set once the request may have left.
async fn send_cancel(
    token: CancelToken,
    connector: Connector,
    target: Option<CancelTarget>,
    sent: SentMark,
) -> Landing {
    match (connector, target) {
        (connector, Some(CancelTarget::Ssh { link, host, port })) => {
            let Some(link) = link.upgrade() else {
                return Landing::NotSent;
            };
            let Ok(s) = link.channel(&host, port).await else {
                return Landing::NotSent;
            };
            cancel_over(&token, connector, s, &host, &sent).await
        }
        (connector, Some(CancelTarget::Proxy { route, host, port })) => {
            let Ok(s) = route.connect(&host, port).await else {
                return Landing::NotSent;
            };
            cancel_over(&token, connector, s, &host, &sent).await
        }
        (connector, Some(CancelTarget::Tcp { host, port })) => {
            let Ok(s) = TcpStream::connect((host.as_str(), port)).await else {
                return Landing::NotSent;
            };
            cancel_over(&token, connector, s, &host, &sent).await
        }
        #[cfg(unix)]
        (Connector::Plain, Some(CancelTarget::Unix(path))) => {
            let Ok(s) = UnixStream::connect(path).await else {
                return Landing::NotSent;
            };
            cancel_over(&token, Connector::Plain, s, "", &sent).await
        }
        (connector, _) => {
            sent.send_replace(true);
            let _ = match connector {
                Connector::Plain => token.cancel_query(NoTls).await,
                Connector::Rustls(tls) => token.cancel_query(tls).await,
            };
            Landing::Unknown
        }
    }
}

/// Sends the cancel over a stream that is already open, under TLS naming the database host.
async fn cancel_over<S>(
    token: &CancelToken,
    connector: Connector,
    s: S,
    host: &str,
    sent: &SentMark,
) -> Landing
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let ended = match connector {
        Connector::Plain => {
            sent.send_replace(true);
            token.cancel_query_raw(UntilEof::new(s), NoTls).await
        }
        Connector::Rustls(mut tls) => {
            let Ok(connect) = MakeTlsConnect::<UntilEof<S>>::make_tls_connect(&mut tls, host);
            let sent = Arc::clone(sent);
            let connect = MarkSent { connect, sent };
            token.cancel_query_raw(UntilEof::new(s), connect).await
        }
    };
    match ended {
        Ok(()) => Landing::Landed,
        Err(_) if *sent.borrow() => Landing::Unknown,
        Err(_) => Landing::NotSent,
    }
}

/// A TLS connector that sets `sent` once the handshake is done, since only then can the request
/// be written.
struct MarkSent<C> {
    connect: C,
    sent: SentMark,
}

impl<S, C> TlsConnect<S> for MarkSent<C>
where
    C: TlsConnect<S>,
    C::Future: Send + 'static,
{
    type Stream = C::Stream;
    type Error = C::Error;
    type Future = Pin<Box<dyn Future<Output = Result<C::Stream, C::Error>> + Send>>;

    fn connect(self, stream: S) -> Self::Future {
        let (handshake, sent) = (self.connect.connect(stream), self.sent);
        Box::pin(async move {
            let stream = handshake.await?;
            sent.send_replace(true);
            Ok(stream)
        })
    }
}

/// A cancel connection whose shutdown waits for the server to hang up. The server signals
/// the backend before closing, so the cancel has landed once shutdown returns.
struct UntilEof<S> {
    inner: S,
    shut: bool,
}

impl<S> UntilEof<S> {
    fn new(inner: S) -> Self {
        UntilEof { inner, shut: false }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for UntilEof<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for UntilEof<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.shut {
            ready!(Pin::new(&mut this.inner).poll_shutdown(cx))?;
            this.shut = true;
        }
        let mut scratch = [0u8; 64];
        loop {
            let mut buf = ReadBuf::new(&mut scratch);
            match ready!(Pin::new(&mut this.inner).poll_read(cx, &mut buf)) {
                Ok(()) if buf.filled().is_empty() => return Poll::Ready(Ok(())),
                Ok(()) => {}
                // A reset is a hang-up too. Any other error is this side's, such as a timeout, and
                // tells nothing of the server.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    return Poll::Ready(Ok(()));
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

impl fmt::Debug for PgCancel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgCancel").finish_non_exhaustive()
    }
}

/// A transaction block the session opened and owes a close for.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Block {
    #[default]
    None,
    /// The read-only wrapper; its close also drops advisory locks, which survive a rollback.
    ReadOnly,
    /// An explain's or a lookup's own `BEGIN` on a writable session.
    Begin,
    /// Their savepoint inside the user's block, so only their own work is rolled back.
    Savepoint,
}

impl Block {
    fn open(self) -> &'static str {
        match self {
            Block::None => "",
            Block::ReadOnly => "BEGIN READ ONLY; SELECT 1",
            Block::Begin => "BEGIN",
            Block::Savepoint => "SAVEPOINT dbento_own",
        }
    }

    fn close(self) -> Option<&'static str> {
        match self {
            Block::None => None,
            Block::ReadOnly => Some("ROLLBACK; SELECT pg_advisory_unlock_all()"),
            Block::Begin => Some("ROLLBACK"),
            Block::Savepoint => {
                Some("ROLLBACK TO SAVEPOINT dbento_own; RELEASE SAVEPOINT dbento_own")
            }
        }
    }
}

/// Work a statement leaves for the session to finish before its next request.
#[derive(Default)]
struct Owed {
    /// The open block whose close is owed; set before its open is sent.
    block: Block,
    /// The block whose close was sent and is not answered yet, so the client may still report the
    /// block as open.
    closing: Block,
    /// The owed savepoint was opened, so the user's block had not failed and only what ran under
    /// the savepoint can have.
    savepoint_open: bool,
    /// The ROLLBACK of the user's transaction was sent and is not answered yet.
    rolling_back: bool,
    /// An explain's or a lookup's request was sent and may still run.
    request: Request,
    /// Where the cancel of a dropped bare lookup ended up, kept until the session has acted on it.
    bare_cancel: Option<watch::Receiver<Option<Landing>>>,
    /// The unread rest of a truncated or dropped result. Kept rather than dropped, since
    /// tokio-postgres would drain a dropped stream where no cap reaches it.
    leftover: Option<Box<Unread>>,
    /// An error that no caller has reported, written by `keep`; `close` or `Session::settle`
    /// reports it.
    unreported: Option<Kept>,
    /// Set once a cut under `OnTruncate::Close`, or the drain of a possible write, has ended the
    /// session.
    cut: Cut,
    /// What `Cut::Stopped` leaves in doubt, as `Kept::unsure` says it.
    stop_unsure: Option<String>,
    /// Set by `end_session`: nothing sent from here on is answered.
    ending: bool,
    /// It was ended since a stop may still arrive, which every later answer then says.
    ended_for_stop: bool,
    /// The session's flag that a sent statement's fate is unknown; see `Unread::doubt`.
    open: Arc<AtomicBool>,
}

/// A request of the session's own that may still run, and what stopping it takes.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Request {
    #[default]
    None,
    /// In a block of the session's own, whose close absorbs a cancel that comes late.
    Wrapped,
    /// A lookup outside any block, so a late cancel would hit whatever runs next.
    Bare,
}

/// What ended the session under a statement: a cut under `OnTruncate::Close` or a drain, and
/// whether the statement may have written.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Cut {
    #[default]
    None,
    /// It ended a read or a write known to be saved, which is no news to anyone.
    Read,
    /// It ended a possible write, and no answer has said so yet.
    Untold,
    /// The drain cap stopped a possible write, as the server confirmed, and no answer has said so
    /// yet.
    Stopped,
    /// It ended a possible write, and a settle, a next statement or a transaction command said so.
    Told,
}

/// An error waiting to be reported.
struct Kept {
    error: ExecuteError,
    standing: Standing,
    /// The whole text of `error` when it leaves its own statement's write in doubt.
    unsure: Option<String>,
}

/// Whose error is kept, which decides what may still take its place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// A read's, untold: a rollback discards it, a later write's fate replaces it. One to a
    /// savepoint does too: the read failed the block, which takes no savepoint after that.
    Read,
    /// A read's, after the user was told that the block failed or committed it: a rollback
    /// keeps it, a later write's fate replaces it.
    ReadTold,
    /// A write's: it always stays, so the first one wins.
    Write,
}

impl Owed {
    /// Keeps `e` for the next settle or close. A write's error takes the place of a read's; any
    /// other error yields to one kept already. Ignores what a statement of this effect need not
    /// tell; see `Effect::keeps`. `alone` is as in `Unread`.
    fn keep(&mut self, effect: Effect, mut e: ExecuteError, alone: Option<&str>) {
        if !effect.keeps(&e) {
            return;
        }
        let doubt = alone.and_then(|sql| e.unsure_write(Engine::Postgres, sql));
        let mut unsure = doubt.clone().map(|text| e.with_code(text));
        // Why the transaction failed and that its COMMIT saved nothing are told as one: only one
        // error can wait.
        if effect == Effect::EndsFailedBlock
            && matches!(e, ExecuteError::Database { .. })
            && let Some(kept) = self.unreported.take()
        {
            // The COMMIT saved nothing, but the earlier statement may still have.
            unsure = kept
                .unsure
                .map(|earlier| format!("{}; {e}", earlier_failed(&earlier)));
            e = e.behind(&kept.error);
        }
        // Being refused by a failed block is no fate of its own: it only tells of that block.
        if self.unreported.is_some() && block_failed(&e) {
            self.pin();
            return;
        }
        if effect.outranks_reads() {
            self.drop_read();
        }
        // Neither the earlier failure nor this one's doubt may go, so they are told as one.
        if let Some(doubt) = doubt
            && let Some(kept) = self.unreported.take()
        {
            let earlier = kept.unsure.unwrap_or_else(|| kept.error.to_string());
            e = in_doubt_behind(e, &earlier, &doubt);
            unsure = Some(e.to_string());
        }
        let standing = if effect == Effect::InBlock {
            Standing::Read
        } else {
            Standing::Write
        };
        self.unreported.get_or_insert(Kept {
            error: e,
            standing,
            unsure,
        });
    }

    /// The user learns that the block failed, or commits it, so a read's error is due whatever
    /// a rollback undoes.
    fn pin(&mut self) {
        if let Some(kept) = &mut self.unreported
            && kept.standing == Standing::Read
        {
            kept.standing = Standing::ReadTold;
        }
    }

    /// A cut ends the session under its statement. A write's fate matters more than why an
    /// earlier read failed.
    fn ended_by_cut(&mut self, may_have_written: bool) {
        if may_have_written {
            self.drop_read();
            self.cut = Cut::Untold;
        } else {
            self.cut = Cut::Read;
        }
    }

    /// Whether the block the client may report as open is the session's own and not the user's.
    fn own_block(&self) -> bool {
        let own = |block| matches!(block, Block::ReadOnly | Block::Begin);
        own(self.block) || own(self.closing)
    }

    /// Owes the close of `block`, whose open is about to be sent.
    fn open_block(&mut self, block: Block) {
        self.block = block;
        self.savepoint_open = false;
    }

    /// The user's transaction state, which the client last read as `reported`. Work under an owed
    /// savepoint can fail only itself, and a transaction that is being rolled back takes no commit.
    fn users_state(&self, reported: TxnState) -> TxnState {
        let savepoint = self.block == Block::Savepoint || self.closing == Block::Savepoint;
        match reported {
            TxnState::Open if self.rolling_back => TxnState::Failed,
            TxnState::Failed if savepoint && self.savepoint_open => TxnState::Open,
            TxnState::Idle | TxnState::Open | TxnState::Failed | TxnState::Unknown => reported,
        }
    }

    /// Whether the session ended under a possible write.
    fn lost_a_write(&self) -> bool {
        matches!(self.cut, Cut::Untold | Cut::Stopped | Cut::Told)
    }

    /// How the possible write that ended the session is told, while no answer has done so.
    fn untold(&self) -> Option<ExecuteError> {
        match self.cut {
            Cut::Untold => Some(ExecuteError::SessionClosed),
            Cut::Stopped => Some(ExecuteError::StoppedAtDrainCap),
            Cut::None | Cut::Read | Cut::Told => None,
        }
    }

    /// The caller is about to hear that the session closed, so `close` need not repeat it. Only
    /// for an answer that passes through `Unconfirmed`, which turns it into the warning.
    fn told(&mut self) {
        if self.lost_a_write() {
            self.cut = Cut::Told;
        }
    }

    /// The server rolled the user's transaction back, whole or to a savepoint.
    fn rolled_back(&mut self) {
        self.unreported
            .take_if(|kept| kept.standing == Standing::Read);
    }

    /// Makes way for the fate of a later write, which matters more than why a read failed.
    fn drop_read(&mut self) {
        self.unreported
            .take_if(|kept| kept.standing != Standing::Write);
    }
}

/// An unfinished result the session owes, and what it is.
struct Unread {
    rows: Pin<Box<SimpleQueryStream>>,
    kind: Leftover,
    /// The first error read from `rows` while it was drained.
    error: Option<ExecuteError>,
    phase: Phase,
    /// How long `phase` may still take, over every settle that reads this result.
    left: Duration,
    /// The "done" of this statement comes after its commit; see `follows_commit`.
    settles: bool,
    /// That "done" has been read.
    completed: AtomicBool,
    /// The flag that its fate is unknown; `finish` clears it once the fate is read.
    doubt: Option<Arc<AtomicBool>>,
    /// The text of a statement that could save changes on its own, sent with no block open. Never a
    /// COMMIT: the server answers one with an error, a cancel's included, only if it rolled back.
    alone: Option<String>,
    looks: Option<PrintLooks>,
}

/// How far the drain of an owed result has come.
#[derive(Clone, Copy)]
enum Phase {
    /// Read under the session's drain cap.
    Draining,
    /// The cap's cancel was sent and must not be sent again.
    Stopping,
}

/// An owed result taken out to be read. Dropped before `ended`, it goes back into `owed`, so
/// whoever settles next reads on from there.
struct Lent<'a> {
    owed: &'a SharedOwed,
    unread: Option<Box<Unread>>,
}

impl<'a> Lent<'a> {
    fn take(owed: &'a SharedOwed) -> Self {
        let unread = lock(owed).leftover.take();
        Lent { owed, unread }
    }

    /// Takes the result for good once it has been read out or its connection aborted: a stream
    /// that has ended answers "closed" when it is polled again.
    fn ended(&mut self) -> Option<Box<Unread>> {
        self.unread.take()
    }
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(unread) = self.unread.take() {
            lock(self.owed).leftover = Some(unread);
        }
    }
}

/// The time a phase may still take; dropped, it writes the rest back into `left`.
struct Clock<'a> {
    left: &'a mut Duration,
    until: Instant,
}

impl<'a> Clock<'a> {
    fn start(left: &'a mut Duration) -> Self {
        let until = Instant::now() + *left;
        Clock { left, until }
    }
}

impl Drop for Clock<'_> {
    fn drop(&mut self) {
        *self.left = self.until.saturating_duration_since(Instant::now());
    }
}

/// What aborting a statement could lose, and whether its failure matters to the user.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    /// Runs in the read-only wrapper, or reaches nothing volatile.
    None,
    /// In the user's open block: an abort loses nothing, but a failure fails the block.
    InBlock,
    MayWrite,
    /// COMMIT, END or PREPARE TRANSACTION. Otherwise as `MayWrite`.
    EndsBlock,
    /// The same of a transaction that had already failed: the server rolls it back and calls
    /// that a success.
    EndsFailedBlock,
    /// ROLLBACK or ABORT, of the whole transaction or to a savepoint. Otherwise as `MayWrite`.
    RollsBack,
}

impl Effect {
    /// Aborting the statement loses nothing.
    fn abortable(self) -> bool {
        match self {
            Effect::None | Effect::InBlock => true,
            Effect::MayWrite | Effect::EndsBlock | Effect::EndsFailedBlock | Effect::RollsBack => {
                false
            }
        }
    }

    /// Its fate matters more than an earlier read's error. A ROLLBACK's does not: it saves nothing.
    fn outranks_reads(self) -> bool {
        matches!(
            self,
            Effect::MayWrite | Effect::EndsBlock | Effect::EndsFailedBlock
        )
    }

    /// Whether `e` is kept for the caller, even once the statement was dropped. The user's own
    /// cancel is no news in their block; a possible write's stays, since the write is undone.
    fn keeps(self, e: &ExecuteError) -> bool {
        match self {
            Effect::None => false,
            Effect::InBlock => !matches!(e, ExecuteError::Cancelled),
            Effect::MayWrite | Effect::EndsBlock | Effect::EndsFailedBlock | Effect::RollsBack => {
                true
            }
        }
    }
}

/// What an owed result is, which decides how the session finishes it.
#[derive(Clone, Copy)]
enum Leftover {
    /// A result cut short after its first answer.
    Truncated(Effect),
    /// A statement dropped before its first answer; `cancel` when it is to be cancelled before
    /// its reply is read, which must lose nothing and fail no block of the user's.
    Unanswered { effect: Effect, cancel: bool },
}

impl Leftover {
    fn effect(self) -> Effect {
        match self {
            Leftover::Truncated(effect) | Leftover::Unanswered { effect, .. } => effect,
        }
    }
}

/// One per `PgDriver`, shared with its scripts and streams.
type SharedOwed = Arc<Mutex<Owed>>;

/// Locks through poison: a panic elsewhere must not hide what the session owes.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Ends the session by aborting its connection. Noted first, since the client reads as closed only
/// once the aborted task has ended; `txn_state` answers `Unknown` from here on.
fn end_session(owed: &SharedOwed, abort: &AbortHandle) {
    lock(owed).ending = true;
    abort.abort();
}

/// Reads the rest of an unfinished result for at most the session's drain cap, closing the
/// session past it, then sends the open block's close. ROLLBACK discards the statement's
/// transactional effects, and the read-only wrapper's unlock drops session-level advisory locks.
/// The drain's first error is returned once the block has ended; a closed session wins.
/// An error the caller must hear of is kept as unreported instead, so a quiet settle cannot lose it.
///
/// A cancel still on its way holds back every command, the block's close included, as `next`
/// says. The cancel flag is cleared only at the end, so a cancel during the drain still reads as
/// one.
async fn settle(
    client: &Client,
    owed: &SharedOwed,
    abort: &AbortHandle,
    cancel: &PgCancel,
    next: Next,
) -> Result<(), ExecuteError> {
    let result = settle_owed(client, owed, abort, cancel, next).await;
    cancel.forget_request();
    result
}

/// What the caller of a settle does next, which decides what a cancel still on its way means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Next {
    /// Reports what has ended. The doubt is no news of that, so it only leaves the block owed.
    Report,
    /// Sends a command, which is refused while a late cancel could hit it.
    Send,
    /// Sends what ends the user's transaction. As `Send`, but once no wait can end the doubt it
    /// goes ahead, since refusing it for ever would lose the transaction for certain.
    End,
    /// Sends a ROLLBACK, which a late cancel costs nothing; the block's close goes with it.
    Rollback,
}

/// Whether a command may be sent now: `false` leaves everything owed, for a caller that need not
/// send. An error has sent nothing, and only one outside the user's transaction ends the session.
async fn may_send(
    client: &Client,
    owed: &SharedOwed,
    abort: &AbortHandle,
    cancel: &PgCancel,
    next: Next,
) -> Result<bool, ExecuteError> {
    let wait = match next {
        Next::Report | Next::Rollback => cancel.wait,
        Next::Send | Next::End => cancel.drain_cap,
    };
    match (cancel.fence(wait).await, next) {
        (Fence::Clear, _) => Ok(true),
        (Fence::Pending | Fence::Stranded, Next::Report | Next::Rollback) => Ok(false),
        (Fence::Pending, Next::Send | Next::End) => {
            Err(ExecuteError::StopPending { stranded: false })
        }
        // Without a transaction there is nothing to lose with the session.
        (Fence::Stranded, Next::Send | Next::End) if !in_users_block(client, owed) => {
            lock(owed).ended_for_stop = true;
            end_session(owed, abort);
            Err(ExecuteError::ended_for_stop())
        }
        (Fence::Stranded, Next::Send) => Err(ExecuteError::StopPending { stranded: true }),
        (Fence::Stranded, Next::End) => Ok(true),
    }
}

/// Whether the server last reported a transaction block that the user opened.
fn in_users_block(client: &Client, owed: &SharedOwed) -> bool {
    let open = matches!(block_state(client), TxnState::Open | TxnState::Failed);
    open && !lock(owed).own_block()
}

/// `settle` for a caller that reports the statement's own result: a drain error belongs to an
/// earlier statement and only `Session::settle` surfaces it, so only what stops the caller counts:
/// a closed session, or a send refused.
async fn settle_quietly(
    client: &Client,
    owed: &SharedOwed,
    abort: &AbortHandle,
    cancel: &PgCancel,
    next: Next,
) -> Result<(), ExecuteError> {
    let settled = settle(client, owed, abort, cancel, next).await;
    settled.or_else(|e| if stops_caller(&e) { Err(e) } else { Ok(()) })
}

/// Whether a settle's error is more than an earlier statement's own: nothing can be sent now.
fn stops_caller(e: &ExecuteError) -> bool {
    e.closes_session() || e.is_stop_pending()
}

/// Sends the cancel of a dropped explain or lookup, if one may still run, and tells whether a
/// fence has to wait for it. It is sent once only: from here on `PgCancel::inflight` knows of a
/// wrapped request's, and `Owed::bare_cancel` of a bare one's.
fn stop_request(owed: &SharedOwed, cancel: &PgCancel) -> bool {
    let mut o = lock(owed);
    match std::mem::take(&mut o.request) {
        Request::None => false,
        Request::Bare => {
            o.bare_cancel = Some(cancel.cancel_bare());
            false
        }
        Request::Wrapped => {
            cancel.cancel();
            true
        }
    }
}

/// Runs a command of the session's own, sent on the first poll, for at most the drain cap. `None`
/// past it: the command may still run, so the caller must end the session.
async fn own_command(
    client: &Client,
    cancel: &PgCancel,
    sql: &str,
) -> Option<Result<(), tokio_postgres::Error>> {
    let answer = tokio::time::timeout(cancel.drain_cap, client.batch_execute(sql)).await;
    answer.ok()
}

/// Makes sure a dropped bare lookup's cancel can reach nothing that follows, or closes the
/// session. Dropped midway, the next settle starts over.
async fn fence_bare_cancel(
    client: &Client,
    owed: &SharedOwed,
    abort: &AbortHandle,
    cancel: &PgCancel,
) -> Result<(), ExecuteError> {
    let Some(mut told) = lock(owed).bare_cancel.clone() else {
        return Ok(());
    };
    // A sender that is gone without an answer took its runtime with it.
    let landing = told.wait_for(Option::is_some).await;
    let landing = landing.map_or(Landing::Unknown, |l| l.unwrap_or(Landing::Unknown));
    let harmless = match landing {
        Landing::NotSent => true,
        // The signal is with the backend, which drops it by the time it has answered this. It
        // may answer with the cancel itself.
        Landing::Landed => match own_command(client, cancel, "").await {
            Some(Ok(())) => true,
            Some(Err(e)) => e.code().is_some_and(|c| c.code() == "57014"),
            None => false,
        },
        Landing::Unknown => false,
    };
    if !harmless {
        end_session(owed, abort);
        return Err(ExecuteError::SessionClosed);
    }
    lock(owed).bare_cancel = None;
    Ok(())
}

async fn settle_owed(
    client: &Client,
    owed: &SharedOwed,
    abort: &AbortHandle,
    cancel: &PgCancel,
    next: Next,
) -> Result<(), ExecuteError> {
    // Answered from here, since the client reads as closed only once the aborted task has ended.
    {
        let o = lock(owed);
        if o.lost_a_write() {
            return Err(o.untold().unwrap_or(ExecuteError::SessionClosed));
        }
        if o.ended_for_stop {
            return Err(ExecuteError::ended_for_stop());
        }
    }
    // A settle dropped after it sent a close left the answer unread. It is waited out and never
    // sent again: a second ROLLBACK TO would fail the user's block. So is a dropped ROLLBACK, which
    // the client may not report yet. Another ROLLBACK needs no wait, since it ends whatever is left.
    let unanswered = {
        let o = lock(owed);
        o.closing != Block::None || o.rolling_back
    };
    if unanswered && next != Next::Rollback {
        // Nothing else is owed yet, since nothing was sent after the close.
        if !may_send(client, owed, abort, cancel, next).await? {
            return Ok(());
        }
        if !matches!(own_command(client, cancel, "").await, Some(Ok(()))) {
            end_session(owed, abort);
            return Err(ExecuteError::SessionClosed);
        }
        let mut o = lock(owed);
        o.closing = Block::None;
        if std::mem::take(&mut o.rolling_back) && block_state(client) == TxnState::Idle {
            o.rolled_back();
        }
    }
    // Everything stays owed through every await, so a settle dropped midway leaves it for the
    // next one; each part is cleared only once its work is done.
    let mut lent = Lent::take(owed);
    stop_request(owed, cancel);
    fence_bare_cancel(client, owed, abort, cancel).await?;
    let mut drain_error = None;
    if let Some(unread) = lent.unread.as_deref_mut() {
        // An unanswered read is stopped before its reply is read when that fails no block of
        // the user's; nothing is sent until the cancel has landed, so it hits no later statement.
        if let Leftover::Unanswered {
            effect,
            cancel: true,
        } = unread.kind
        {
            cancel.cancel();
            unread.kind = Leftover::Unanswered {
                effect,
                cancel: false,
            };
        }
        // Boxed, since every engine's settle future is as large as the largest arm.
        let end = Box::pin(finish(unread, owed, cancel, abort)).await;
        // No await until the error is kept: a drop from here on finds the result gone.
        if let Some(unread) = lent.ended() {
            let Unread {
                kind, error, alone, ..
            } = *unread;
            match (kind, error) {
                (Leftover::Truncated(effect), Some(e)) if !effect.keeps(&e) => {
                    drain_error = Some(e);
                }
                // Kept before anything else can fail, so `close` still has it when the session
                // is lost.
                (kind, error) => finished(owed, kind.effect(), &end, error, alone.as_deref()),
            }
        }
        match end {
            End::Ended => {}
            End::Stopped => return Err(ExecuteError::StoppedAtDrainCap),
            End::Lost | End::LostAfterCommit => return Err(ExecuteError::SessionClosed),
        }
    }
    // The drain only sends cancels, so it ran whatever is on its way. All that follows waits for
    // them, the drain's own included.
    if !may_send(client, owed, abort, cancel, next).await? || next == Next::Rollback {
        return drain_error.map_or(Ok(()), Err);
    }
    // Taken in the same poll that sends the close, since `own_command` sends on first poll.
    let block = {
        let mut o = lock(owed);
        o.closing = std::mem::take(&mut o.block);
        o.closing
    };
    if let Some(close) = block.close() {
        match own_command(client, cancel, close).await {
            Some(Ok(())) => {}
            // The user's block had failed and refused the savepoint, so nothing of ours is open.
            Some(Err(e))
                if block == Block::Savepoint && e.code().is_some_and(|c| c.code() == "3B001") =>
            {
                await_ready(client, true).await;
            }
            // The transaction state is unknown, so the session must not run anything else.
            Some(Err(_)) | None => {
                end_session(owed, abort);
                return Err(ExecuteError::SessionClosed);
            }
        }
    }
    lock(owed).closing = Block::None;
    drain_error.map_or(Ok(()), Err)
}

/// Notes what a dropped statement's end means for the kept error: its own error is kept, a
/// ROLLBACK that succeeded discards a read's, and so does a write that was stopped or lost. That
/// one's fate stays untold until a caller that can warn of it answers. `alone` is as in `Unread`.
fn finished(
    owed: &SharedOwed,
    effect: Effect,
    end: &End,
    error: Option<ExecuteError>,
    alone: Option<&str>,
) {
    let mut owed = lock(owed);
    match (end, error) {
        (End::Ended | End::Lost | End::LostAfterCommit, Some(e)) => owed.keep(effect, e, alone),
        (End::Ended | End::LostAfterCommit, None) if effect == Effect::EndsFailedBlock => {
            owed.keep(effect, commit_rolled_back(), None);
        }
        (End::Ended, None) if effect == Effect::RollsBack => owed.rolled_back(),
        (End::Stopped, _) if effect.outranks_reads() => {
            owed.drop_read();
            owed.cut = Cut::Stopped;
            owed.stop_unsure = alone.and_then(|sql| {
                ExecuteError::StoppedAtDrainCap.unsure_write(Engine::Postgres, sql)
            });
        }
        (End::Lost, None) if effect.outranks_reads() => {
            owed.drop_read();
            owed.cut = Cut::Untold;
        }
        (End::Ended | End::Stopped | End::Lost | End::LostAfterCommit, _) => {}
    }
}

/// The error `e`, whose write `doubt` tells of, behind the `earlier` failure, as one that marks the
/// doubt and leaves the session open. A stop or a refusal gets back the code the server sent.
fn in_doubt_behind(e: ExecuteError, earlier: &str, doubt: &str) -> ExecuteError {
    let mut both = if matches!(e, ExecuteError::Database { .. }) {
        e
    } else if matches!(e, ExecuteError::ReadOnlyViolation { .. }) {
        ExecuteError::database("25006", "")
    } else {
        ExecuteError::database("57014", "")
    };
    if let ExecuteError::Database {
        message,
        unconfirmed,
        ..
    } = &mut both
    {
        *message = format!("{}; {doubt}", earlier_failed(earlier));
        *unconfirmed = true;
    }
    both
}

/// The error of a COMMIT, END or PREPARE TRANSACTION that the server answered well although the
/// transaction had failed; 25P02 is the server's own code for a failed transaction.
fn commit_rolled_back() -> ExecuteError {
    ExecuteError::commit_rolled_back("25P02", "Postgres")
}

/// How an owed result ended.
enum End {
    /// Read to ReadyForQuery; its first error, if any, is in `Unread::error`.
    Ended,
    /// The server confirmed the cap's cancel (57014).
    Stopped,
    /// The connection is gone or no end was seen: the fate is unknown, unless `Unread::error` is
    /// set.
    Lost,
    /// The connection is gone, but the statement had said that it was done and committed.
    LostAfterCommit,
}

/// Whether `e` came after the "done" of a statement that `settles`, so it changes nothing about
/// what was saved: a server that logs durations acts on a late cancel only then.
fn follows_commit(settles: bool, completed: bool, e: &tokio_postgres::Error) -> bool {
    settles && completed && e.as_db_error().is_some() && !server_ended(e)
}

/// Reads `u` to its end under the drain cap; past it, aborts what cannot write and cancels the
/// rest, which it then reads on, since that may still commit. `Stopped` and `Lost` leave the
/// connection aborted. Dropped midway, `u` keeps its place and can be read on.
async fn finish(u: &mut Unread, owed: &SharedOwed, cancel: &PgCancel, abort: &AbortHandle) -> End {
    let mut end = read_to_end(u, owed, cancel, abort).await;
    if matches!(end, End::Lost) && u.settles && *u.completed.get_mut() {
        end = End::LostAfterCommit;
    }
    // Saved, stopped or refused, the server has said which; a refusal is kept for the caller.
    let known = !matches!(end, End::Lost) || u.error.is_some();
    if let (true, Some(doubt)) = (known, &u.doubt) {
        doubt.store(false, Ordering::SeqCst);
    }
    end
}

/// Notes for the script's looks that its statement ran to its end.
fn note_complete(looks: Option<&PrintLooks>) {
    if let Some(looks) = looks {
        looks_of(looks).completed = true;
    }
}

/// Notes for the script's looks that the session is closed on unread rows, by Dbento if `own`.
fn note_close(looks: Option<&PrintLooks>, own: bool) {
    if let Some(looks) = looks {
        looks_of(looks).let_go = own;
    }
}

/// `finish` without what the end means for the statement's fate.
async fn read_to_end(
    u: &mut Unread,
    owed: &SharedOwed,
    cancel: &PgCancel,
    abort: &AbortHandle,
) -> End {
    let Unread {
        rows,
        kind,
        error,
        phase,
        left,
        settles,
        completed,
        doubt: _,
        alone: _,
        looks,
    } = u;
    let (settles, completed) = (*settles, &*completed);
    let rows = &mut rows.by_ref().inspect(|item| {
        if matches!(item, Ok(SimpleQueryMessage::CommandComplete(_))) {
            completed.store(true, Ordering::SeqCst);
            note_complete(looks.as_ref());
        }
    });
    let too_late = |e: &_| follows_commit(settles, completed.load(Ordering::SeqCst), e);
    if let Phase::Draining = phase {
        // An error reads on to ReadyForQuery, so the connection is ready for the next request.
        let clock = Clock::start(left);
        let read = read_out(rows, clock.until, |e| {
            if server_ended(&e) {
                return ControlFlow::Break(());
            }
            if too_late(&e) {
                return ControlFlow::Continue(());
            }
            error.get_or_insert_with(|| execute_error(e, cancel, None));
            ControlFlow::Continue(())
        })
        .await;
        drop(clock);
        match read {
            Read::Ended => return End::Ended,
            Read::TimedOut if !kind.effect().abortable() => {
                cancel.cancel();
                *phase = Phase::Stopping;
                *left = cancel.wait + CAP_WAIT_MAX;
            }
            Read::TimedOut | Read::Broke => {
                note_close(looks.as_ref(), matches!(read, Read::TimedOut));
                end_session(owed, abort);
                return End::Lost;
            }
        }
    }
    let mut stopped = false;
    let mut clock = Clock::start(left);
    // The next send asks where the cancel ended up, so here it is only waited for.
    let spent = async {
        cancel.fence(cancel.wait).await;
    };
    let read = read_stopped(rows, &mut clock, spent, |e| {
        if too_late(&e) {
            return ControlFlow::Continue(());
        }
        stopped = e.code().is_some_and(|c| c.code() == "57014");
        if stopped || server_ended(&e) {
            return ControlFlow::Break(());
        }
        error.get_or_insert_with(|| execute_error(e, cancel, None));
        ControlFlow::Continue(())
    })
    .await;
    if matches!(read, Read::Ended) {
        return End::Ended;
    }
    note_close(looks.as_ref(), stopped || matches!(read, Read::TimedOut));
    end_session(owed, abort);
    if stopped { End::Stopped } else { End::Lost }
}

/// Why `read_out` stopped reading.
enum Read {
    /// The stream ended.
    Ended,
    /// The connection is closed, or `on_error` broke the read off.
    Broke,
    /// The stream had not ended by the bound.
    TimedOut,
}

/// Reads `rows` to its end or until `until`, handing each error to `on_error`. A bound already
/// passed still takes one item that is ready. A closed connection answers the same error
/// forever, so it ends the read without being handed over.
async fn read_out<S, T>(
    rows: &mut S,
    until: Instant,
    mut on_error: impl FnMut(tokio_postgres::Error) -> ControlFlow<()>,
) -> Read
where
    S: Stream<Item = Result<T, tokio_postgres::Error>> + Unpin,
{
    let read = async {
        loop {
            match rows.next().await {
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    if e.is_closed() || on_error(e).is_break() {
                        return Read::Broke;
                    }
                }
                None => return Read::Ended,
            }
            // An always ready stream never waits, so the timer would get no turn: look at the
            // clock here, and yield when tokio's budget is spent.
            if Instant::now() >= until {
                return Read::TimedOut;
            }
            tokio::task::consume_budget().await;
        }
    };
    tokio::time::timeout_at(until, read)
        .await
        .unwrap_or(Read::TimedOut)
}

/// `read_out` for a result whose cancel was sent. Reads on while `spent`, the wait for that
/// cancel, runs, and after it until nothing has arrived for `CAP_QUIET` or `clock` runs out,
/// which it then does within `CAP_WAIT_MAX`.
async fn read_stopped<S, T>(
    rows: &mut S,
    clock: &mut Clock<'_>,
    spent: impl Future<Output = ()>,
    mut on_error: impl FnMut(tokio_postgres::Error) -> ControlFlow<()>,
) -> Read
where
    S: Stream<Item = Result<T, tokio_postgres::Error>> + Unpin,
{
    // The cancel is looked at first: a result that is always ready spends the task's whole
    // budget, and a wait polled after it would never finish.
    tokio::select! {
        biased;
        () = spent => {}
        read = read_out(rows, clock.until, &mut on_error) => return read,
    }
    clock.until = clock.until.min(Instant::now() + CAP_WAIT_MAX);
    // Silence is counted in ticks, not read off the clock, so a stall of the whole task, when
    // nothing could be read, does not pass for a silent server.
    let mut quiet = Duration::ZERO;
    loop {
        // Before the server counts as silent, the connection gets a turn to hand on what has
        // arrived, and the stream one more look.
        let last_look = quiet >= CAP_QUIET;
        let tick = if last_look {
            tokio::task::yield_now().await;
            Instant::now()
        } else {
            clock.until.min(Instant::now() + CAP_TICK)
        };
        let mut heard = false;
        let mut watched = rows.by_ref().inspect(|_| heard = true);
        let read = read_out(&mut watched, tick, &mut on_error).await;
        if !matches!(read, Read::TimedOut) || Instant::now() >= clock.until {
            return read;
        }
        quiet = match (heard, last_look) {
            (true, _) => Duration::ZERO,
            (false, true) => return Read::TimedOut,
            (false, false) => quiet + CAP_TICK,
        };
    }
}

/// Whether the server ended the session with this error (57P01 to 57P03). It arrives as a
/// database error, but says nothing about the statement that was running.
fn server_ended(e: &tokio_postgres::Error) -> bool {
    e.code()
        .is_some_and(|c| matches!(c.code(), "57P01" | "57P02" | "57P03"))
}

/// True when nothing in a read's reach is volatile. Postgres refuses a write inside a STABLE
/// or IMMUTABLE function, so then the read cannot write. Every name must resolve; a view,
/// foreign table, row-security table, domain, or any error counts as possibly writing.
/// An attribute name only needs no volatile function of its name. Implicit casts and the
/// operators a clause implies are found without a name, so any volatile implicit or
/// assignment cast, operator-family operator or support function in the database counts.
/// So does any domain CHECK whose stored tree has a number that is the oid of a volatile
/// function or of an operator over one, since coercion into a domain is unnamed too.
///
/// The second column asks only whether a setting may change, so it forgives volatile casts,
/// operators and support functions written in C: extensions leave theirs unmarked, which would
/// fail every read. A domain CHECK is not forgiven, since it may call `set_config` itself.
const READ_CHECK_SQL: &str = "
SELECT r.ok AND w.found = 0, r.ok AND w.found = w.native
FROM (SELECT count(*) AS found,
             count(*) FILTER (WHERE l.lanname IN ('c', 'internal')) AS native
      FROM (SELECT c.castfunc FROM pg_catalog.pg_cast c WHERE c.castcontext IN ('i', 'a')
            UNION ALL
            SELECT x.oprcode FROM pg_catalog.pg_amop a
              JOIN pg_catalog.pg_operator x ON x.oid = a.amopopr
            UNION ALL
            SELECT a.amproc FROM pg_catalog.pg_amproc a) u(f)
        JOIN pg_catalog.pg_proc q ON q.oid = u.f
        JOIN pg_catalog.pg_language l ON l.oid = q.prolang
      WHERE q.provolatile = 'v') w, (
SELECT NOT EXISTS (
    SELECT FROM unnest($1::text[], $2::text[]) AS f(s, n),
      LATERAL (SELECT array_agg(oid) AS nss FROM pg_catalog.pg_namespace WHERE nspname = ANY (
        CASE WHEN f.s = '' THEN pg_catalog.current_schemas(true) ELSE ARRAY[f.s]::name[] END)) ns
    WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_proc p
                      WHERE p.proname = f.n AND p.pronamespace = ANY (ns.nss))
       OR EXISTS (SELECT FROM pg_catalog.pg_proc p
                  WHERE p.proname = f.n AND p.pronamespace = ANY (ns.nss)
                    AND (p.provolatile = 'v' OR p.prokind = 'a' AND EXISTS (
                      SELECT FROM pg_catalog.pg_aggregate a JOIN pg_catalog.pg_proc q
                        ON q.oid = ANY (ARRAY[a.aggtransfn, a.aggfinalfn, a.aggcombinefn,
                          a.aggserialfn, a.aggdeserialfn, a.aggmtransfn, a.aggminvtransfn,
                          a.aggmfinalfn]::oid[])
                      WHERE a.aggfnoid = p.oid AND q.provolatile = 'v'))))
AND NOT EXISTS (
    SELECT FROM unnest($3::text[], $4::text[]) AS o(s, n),
      LATERAL (SELECT array_agg(oid) AS nss FROM pg_catalog.pg_namespace WHERE nspname = ANY (
        CASE WHEN o.s = '' THEN pg_catalog.current_schemas(true) ELSE ARRAY[o.s]::name[] END)) ns
    WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_operator x
                      WHERE x.oprname = o.n AND x.oprnamespace = ANY (ns.nss))
       OR EXISTS (SELECT FROM pg_catalog.pg_operator x JOIN pg_catalog.pg_proc q ON q.oid = x.oprcode
                  WHERE x.oprname = o.n AND x.oprnamespace = ANY (ns.nss) AND q.provolatile = 'v'))
AND NOT EXISTS (
    SELECT FROM unnest($5::text[], $6::text[]) AS r(s, n),
      LATERAL (SELECT pg_catalog.to_regclass(CASE WHEN r.s = '' THEN format('%I', r.n)
                                                  ELSE format('%I.%I', r.s, r.n) END) AS rel) y
    WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_class c WHERE c.oid = y.rel
                        AND c.relkind IN ('r', 'p', 'm') AND NOT c.relrowsecurity))
AND NOT EXISTS (
    SELECT FROM unnest($7::text[], $8::text[]) AS t(s, n),
      LATERAL (SELECT pg_catalog.to_regtype(CASE WHEN t.s = '' THEN format('%I', t.n)
                                                 ELSE format('%I.%I', t.s, t.n) END) AS typ) y
    WHERE NOT EXISTS (SELECT FROM pg_catalog.pg_type ty WHERE ty.oid = y.typ AND ty.typtype <> 'd')
       OR EXISTS (SELECT FROM pg_catalog.pg_cast c JOIN pg_catalog.pg_proc q ON q.oid = c.castfunc
                  WHERE c.casttarget = y.typ AND q.provolatile = 'v'))
AND NOT EXISTS (
    SELECT FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
    WHERE p.proname = ANY ($9::text[]) AND n.nspname = ANY (pg_catalog.current_schemas(true))
      AND p.provolatile = 'v')
AND NOT EXISTS (
    SELECT FROM pg_catalog.pg_constraint c,
         pg_catalog.regexp_matches(c.conbin::text, '\\d+', 'g') AS m(t),
         LATERAL (SELECT CASE WHEN length(m.t[1]) > 10 THEN NULL
                              WHEN m.t[1]::int8 <= 4294967295 THEN m.t[1]::oid END AS o) y
    WHERE c.contype = 'c' AND c.contypid <> 0
      AND (EXISTS (SELECT FROM pg_catalog.pg_proc q WHERE q.oid = y.o AND q.provolatile = 'v')
        OR EXISTS (SELECT FROM pg_catalog.pg_operator x JOIN pg_catalog.pg_proc q ON q.oid = x.oprcode
                   WHERE x.oid = y.o AND q.provolatile = 'v'))) AS ok) r";

/// The block state the server reported in its last ReadyForQuery.
fn block_state(client: &Client) -> TxnState {
    TxnState::from_ready_status(client.transaction_status())
}

/// What a statement classified as a read may do. Inside an open block close never commits, so
/// the check, whose failure would abort the user's transaction, is never sent; elsewhere
/// `nothing_volatile` decides. The state is read when this is called, so a prepare joined with
/// the returned future cannot move it first. Also tells whether the read is known to leave the
/// session's settings alone.
fn read_effect<'a>(
    client: &'a Client,
    check: &'a ReadCheckState,
    reach: Option<PgReach>,
) -> impl Future<Output = (Effect, bool)> + 'a {
    let state = block_state(client);
    async move {
        match state {
            TxnState::Open => (Effect::InBlock, false),
            TxnState::Idle => match nothing_volatile(client, check, reach).await {
                (true, steady) => (Effect::None, steady),
                (false, steady) => (Effect::MayWrite, steady),
            },
            TxnState::Failed | TxnState::Unknown => (Effect::MayWrite, false),
        }
    }
}

/// Runs `READ_CHECK_SQL` for `reach`, preparing it on first use; anything but a proof of no
/// volatile object, including a statement the parser could not walk, is false. The second answer
/// forgives what the second column of the check does.
async fn nothing_volatile(
    client: &Client,
    check: &ReadCheckState,
    reach: Option<PgReach>,
) -> (bool, bool) {
    // Even a read that names nothing can reach an implicit cast or implied operator, so
    // every read is checked.
    let Some(reach) = reach else {
        return (false, false);
    };
    let cache = &check.statement;
    let cached = cache.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let statement = match cached {
        Some(statement) => statement,
        None => match client
            .prepare_typed(READ_CHECK_SQL, &[Type::TEXT_ARRAY; 9])
            .await
        {
            Ok(statement) => {
                let mut slot = cache.lock().unwrap_or_else(PoisonError::into_inner);
                slot.get_or_insert(statement).clone()
            }
            Err(_) => return (false, false),
        },
    };
    let split =
        |pairs: Vec<(String, String)>| -> (Vec<String>, Vec<String>) { pairs.into_iter().unzip() };
    let (fs, fns) = split(reach.funcs);
    let (os, ons) = split(reach.ops);
    let (rs, rns) = split(reach.rels);
    let (ts, tns) = split(reach.types);
    let attrs = reach.attrs;
    let params: [&(dyn ToSql + Sync); 9] = [&fs, &fns, &os, &ons, &rs, &rns, &ts, &tns, &attrs];
    match client.query(&statement, &params).await {
        Ok(rows) => {
            let holds = |i| rows.first().and_then(|r| r.try_get(i).ok()) == Some(true);
            (holds(0), holds(1))
        }
        Err(_) => (false, false),
    }
}

/// Takes the drain error no caller has reported yet.
fn take_unreported(owed: &SharedOwed) -> Option<ExecuteError> {
    lock(owed).unreported.take().map(|kept| kept.error)
}

/// Pins the kept error once the user was told, by `e`, that the block had already failed.
fn pin_if_block_failed(owed: &SharedOwed, e: &ExecuteError) {
    if block_failed(e) {
        lock(owed).pin();
    }
}

/// Whether the server refused the statement because its transaction had already failed.
fn block_failed(e: &ExecuteError) -> bool {
    matches!(e, ExecuteError::Database { code, .. } if code == "25P02")
}

pub(crate) struct PgDriver {
    client: Arc<Client>,
    connection: JoinHandle<()>,
    /// Errs on `changed` once the connection task has ended.
    ended: watch::Receiver<()>,
    cancel: Arc<PgCancel>,
    owed: SharedOwed,
    read_only: bool,
    /// Set once a SET or RESET is sent on this session; see `Session::settings_changed`.
    settings_changed: Arc<AtomicBool>,
    read_check: ReadCheck,
    /// For the next script; see `look_at_print`.
    looks: Option<PrintLooks>,
    /// Stops unread rows the session still owes when it is dropped without `close`.
    orphans: OrphanGuard,
    /// Set by `close`; see `later_lost`.
    later_lost: Arc<AtomicBool>,
}

/// What a session dropped without `close` still owes, which tokio-postgres would otherwise
/// read to its end with no cap. A read that cannot write is aborted at once; anything else
/// drains under the session's drain cap on its runtime and is stopped past it.
struct OrphanGuard {
    owed: SharedOwed,
    cancel: Arc<PgCancel>,
    abort: AbortHandle,
}

impl Drop for OrphanGuard {
    fn drop(&mut self) {
        let (running, leftover) = {
            let mut o = lock(&self.owed);
            (o.request != Request::None, o.leftover.take())
        };
        // A dropped lookup or explain may wait on a lock, and its backend would wait with it.
        if running {
            self.cancel.cancel();
        }
        let Some(mut unread) = leftover else {
            return;
        };
        if unread.kind.effect().abortable() {
            end_session(&self.owed, &self.abort);
            return;
        }
        let (cancel, abort) = (Arc::clone(&self.cancel), self.abort.clone());
        let owed = Arc::clone(&self.owed);
        self.cancel.runtime.spawn(async move {
            finish(&mut unread, &owed, &cancel, &abort).await;
        });
    }
}

/// One per session, shared with its scripts.
type ReadCheck = Arc<ReadCheckState>;

#[derive(Default)]
struct ReadCheckState {
    /// `READ_CHECK_SQL`, prepared on first use so later reads only bind and execute it.
    statement: Mutex<Option<Statement>>,
}

/// One script: its text, the pieces not yet prepared, and the statement prepared last.
pub(crate) struct PgScript {
    client: Arc<Client>,
    sql: String,
    pieces: std::vec::IntoIter<Range<usize>>,
    /// The values a script started by `start_script_with` binds; `None` runs every piece as
    /// written. Boxed, like `current_bound`, so every engine's `Script` stays small.
    values: Option<Box<ParamValues>>,
    /// The text as sent and its prepared statement.
    current: Option<(String, Statement)>,
    /// The prepared statement's placeholders and values, when it runs with values.
    current_bound: Option<Box<Bound>>,
    /// What the prepared statement may do.
    current_effect: Effect,
    /// The prepared statement was not proven a read by its text.
    current_may_write: bool,
    /// What the prepared statement's text says it does.
    current_class: Option<Box<Classification>>,
    /// The prepared statement is a top-level SET or RESET, which marks the session once sent.
    current_sets: bool,
    settings_changed: Arc<AtomicBool>,
    ended: bool,
    /// Aborts the connection task: the socket drops, so the server stops the query, and
    /// every later request on the shared `Client` fails as closed.
    close: AbortHandle,
    owed: SharedOwed,
    read_only: bool,
    cancel: Arc<PgCancel>,
    read_check: ReadCheck,
    /// Where to note the settings the next statement prints under, when they are asked for.
    looks: Option<PrintLooks>,
}

/// A running statement. Truncating or dropping it leaves the unread rows owed, for the next
/// request to drain under the cap; once answered, `OnTruncate::Close` closes the session instead.
/// A row cut under `OnTruncate::Park` keeps the statement open until `extend` or drop.
pub(crate) struct PgStream {
    /// `None` once the result has ended or been truncated.
    rows: Option<Pin<Box<SimpleQueryStream>>>,
    /// The row that proved a parked row cut; it is delivered first once the cap is raised.
    peeked: Option<Box<SimpleQueryRow>>,
    builder: BatchBuilder,
    delivered: u64,
    done: Option<Outcome>,
    limits: Limits,
    client: Arc<Client>,
    owed: SharedOwed,
    cancel: Arc<PgCancel>,
    /// Closes the session: under `OnTruncate::Close`, or when the wrapper cannot be ended.
    abort: AbortHandle,
    /// Set once the first answer arrives; until then a drop leaves the reply owed.
    answered: bool,
    /// The row count of the CommandComplete, once it has come.
    completed: Option<u64>,
    /// Cancelling the statement fails no block of the user's: it runs in the read-only wrapper
    /// or in autocommit.
    cancel_safe: bool,
    /// Its "done" comes after its commit; see `follows_commit`.
    settles: bool,
    close_on_truncate: bool,
    effect: Effect,
    /// The statement was not proven a read by its text; see `PgScript::current_may_write`.
    may_write: bool,
    /// It could save changes on its own; see `Unread::alone`.
    alone: bool,
    /// The statement's text as sent, which an error's position counts into.
    sql: String,
    /// Held until the stream ends, so the server's prepared statement outlives its portal.
    _statement: Statement,
    /// A bound statement's piece, which maps an error's position onto the user's text.
    piece: Option<PgPiece>,
    looks: Option<PrintLooks>,
}

impl Drop for PgStream {
    fn drop(&mut self) {
        self.leave_unread();
    }
}

impl Driver for PgDriver {
    type Script = PgScript;
    type Stream = PgStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let conn = params.conn;
        let mut config = pg_config(conn, params.secret, params.timeout);
        // An AI session logs in as `ai.user`; `connect` already swapped in that login's secret.
        if let Some(user) = conn.ai().and_then(|ai| ai.user()).filter(|_| params.ai) {
            config.user(user);
        }
        // Each connector yields its own Connection type, so each branch spawns its task. The
        // connection future ends once every Client handle is gone. Verify uses Require, so a
        // server without TLS is an error and never a plaintext fallback.
        // Through SSH or a proxy, the session and its cancels reach the host as the SSH server
        // or the proxy resolves it; nothing on that path dials the database host directly.
        let (tunnel, target) = match &params.dialer {
            Dialer::Direct => (None, CancelTarget::of(&config)),
            Dialer::Ssh(link) => {
                let (host, port) = tunnel_target(conn)?;
                let target = CancelTarget::Ssh {
                    link: Arc::downgrade(link),
                    host: host.to_owned(),
                    port,
                };
                (Some((host, port)), Some(target))
            }
            Dialer::Proxy(route) => {
                let host = conn.host().ok_or_else(|| ConnectError::ProxyConnect {
                    address: route.address(),
                    message:
                        "the connection has no database host for the proxy to reach; set `host`"
                            .to_owned(),
                    cause: ConnectReason::Other,
                })?;
                let port = conn.port().unwrap_or(5432);
                let target = CancelTarget::Proxy {
                    route: Arc::clone(route),
                    host: host.to_owned(),
                    port,
                };
                (Some((host, port)), Some(target))
            }
        };
        // The connection task holds the only sender, so `closed` learns when it ends.
        let (alive, ended) = watch::channel(());
        // tokio-postgres bounds only the TCP connect; a server that accepts and then stays
        // silent (a paused container) would hang the startup and auth, so bound them all.
        // A tunnel's channel open or a proxy's handshake shares that budget. Under TLS the
        // certificate must name the configured host, even when the route resolves it.
        let handshake = async {
            let fail = |e| connect_error(conn, e);
            let tls = if conn.tls() == Some(TlsMode::Verify) {
                config.ssl_mode(SslMode::Require);
                Some(rustls_connector(conn, params.ca, params.key_passphrase)?)
            } else {
                None
            };
            Ok::<_, ConnectError>(match (tunnel, tls) {
                (None, Some(tls)) => {
                    let (client, connection) = config.connect(tls.clone()).await.map_err(fail)?;
                    (
                        client,
                        run_connection(connection, alive),
                        Connector::Rustls(tls),
                    )
                }
                (None, None) => {
                    let (client, connection) = config.connect(NoTls).await.map_err(fail)?;
                    (client, run_connection(connection, alive), Connector::Plain)
                }
                (Some((host, port)), tls) => {
                    let stream = dial(&params.dialer, host, port)
                        .await
                        .map_err(|e| match e {
                            DialError::Io(e) => ConnectError::Open {
                                message: format!("{host}:{port}: {e}"),
                                cause: io_cause(&e),
                            },
                            DialError::Route(e) => e,
                        })?;
                    match tls {
                        Some(mut tls) => {
                            let Ok(connect) =
                                MakeTlsConnect::<DbStream>::make_tls_connect(&mut tls, host);
                            let (client, connection) =
                                config.connect_raw(stream, connect).await.map_err(fail)?;
                            (
                                client,
                                run_connection(connection, alive),
                                Connector::Rustls(tls),
                            )
                        }
                        None => {
                            let (client, connection) =
                                config.connect_raw(stream, NoTls).await.map_err(fail)?;
                            (client, run_connection(connection, alive), Connector::Plain)
                        }
                    }
                }
            })
        };
        let (client, connection, connector) = tokio::time::timeout(CONNECT_TIMEOUT, handshake)
            .await
            .map_err(|_| timed_out(conn))??;
        let cancel = Arc::new(PgCancel {
            token: client.cancel_token(),
            connector,
            runtime: Handle::current(),
            requested: AtomicBool::new(false),
            target,
            inflight: Mutex::default(),
            stranded: AtomicUsize::new(0),
            drain_cap: params.bounds.drain.unwrap_or(DRAIN_CAP),
            wait: params.bounds.cancel.unwrap_or(CANCEL_WAIT),
            watch: params.bounds.cancel_watch.unwrap_or(CANCEL_WATCH),
        });
        let owed = SharedOwed::default();
        let orphans = OrphanGuard {
            owed: Arc::clone(&owed),
            cancel: Arc::clone(&cancel),
            abort: connection.abort_handle(),
        };
        Ok(PgDriver {
            client: Arc::new(client),
            connection,
            ended,
            cancel,
            owed,
            orphans,
            read_only: params.read_only,
            settings_changed: Arc::default(),
            read_check: ReadCheck::default(),
            looks: None,
            later_lost: Arc::default(),
        })
    }

    fn start_script(&mut self, sql: &str) -> PgScript {
        let pieces: Vec<_> = split(sql)
            .into_iter()
            .filter(|p| !p.blank)
            .map(|p| p.range)
            .collect();
        PgScript {
            client: Arc::clone(&self.client),
            sql: sql.to_owned(),
            pieces: pieces.into_iter(),
            values: None,
            current: None,
            current_bound: None,
            current_effect: Effect::MayWrite,
            current_may_write: true,
            current_class: None,
            current_sets: false,
            settings_changed: Arc::clone(&self.settings_changed),
            ended: false,
            close: self.connection.abort_handle(),
            owed: Arc::clone(&self.owed),
            read_only: self.read_only,
            cancel: Arc::clone(&self.cancel),
            read_check: Arc::clone(&self.read_check),
            looks: self.looks.take(),
        }
    }

    async fn prepare_next(script: &mut PgScript) -> Option<Result<Prepared, ExecuteError>> {
        script.current = None;
        script.current_bound = None;
        script.current_class = None;
        script.current_sets = false;
        // Unread rows that cannot write are drained only for a next statement: at the end of
        // the script they stay owed for `close` to abort or a later script to settle, unless a
        // wrapper is open. Anything else may write, so it drains here, since an abort could roll it back.
        let last = script.ended || script.pieces.as_slice().is_empty();
        let (abortable_leftover, wrapper, read_cut) = {
            let o = lock(&script.owed);
            (
                o.leftover
                    .as_ref()
                    .is_some_and(|u| u.kind.effect().abortable()),
                o.block == Block::ReadOnly,
                o.cut == Cut::Read,
            )
        };
        // A read's cut closed the session on purpose, and its wrapper with it.
        if last && read_cut {
            script.ended = true;
            return None;
        }
        if last && abortable_leftover {
            script.ended = true;
            // An open wrapper would hold its snapshot and locks until the next request, so its
            // read is cancelled, which loses nothing, and the wrapper ended now.
            if wrapper {
                script.cancel.cancel();
                if let Err(e) = script.settle(Next::Report).await {
                    return Some(Err(e));
                }
            }
            return None;
        }
        // A skipped, truncated or dropped statement's wrapper is ended before anything else. At
        // the script's end nothing is sent after it, so no cancel on its way is in the way.
        let next = if last { Next::Report } else { Next::Send };
        let mut settled = script.settle(next).await;
        if matches!(settled, Err(ExecuteError::StopPending { stranded: true }))
            && script.ends_transaction_next()
        {
            settled = script.settle(Next::End).await;
        }
        if let Err(e) = settled {
            // A refused send says nothing of a write that was lost.
            if !e.is_stop_pending() {
                lock(&script.owed).told();
            }
            // Answered once, so a caller that goes on past errors comes to an end.
            if std::mem::replace(&mut script.ended, true) {
                return None;
            }
            return Some(Err(e));
        }
        if script.ended {
            return None;
        }
        let range = script.pieces.next()?;
        let sql = script.sql[range].trim().to_owned();
        // A piece with placeholders runs its sent text (`:name` swapped to `$k`); any other
        // piece runs as written.
        let bound = match script.values.as_ref() {
            Some(values) => match crate::params::pg::piece(&sql) {
                Ok(Some(piece)) => match param_texts(&piece, values) {
                    Ok(texts) => Some(Box::new(Bound { piece, texts })),
                    Err(e) => {
                        script.ended = true;
                        return Some(Err(e));
                    }
                },
                // Running it as written could send a placeholder unbound.
                Err(e @ ParamError::Unchecked) => {
                    script.ended = true;
                    return Some(Err(ExecuteError::Unsupported {
                        reason: e.to_string(),
                    }));
                }
                // `check_params` already refused a Gap; no placeholders runs as written.
                Ok(None) | Err(_) => None,
            },
            None => None,
        };
        let sent = bound
            .as_ref()
            .map_or_else(|| sql.clone(), |b| b.piece.sent().to_owned());
        let class = pg_classification(&sent);
        // A parser refusal outranks transaction control; either one ends the script.
        let refusal = match class.refusal {
            Some(reason) => Some(ExecuteError::Unsupported {
                reason: reason.to_owned(),
            }),
            None if script.read_only && class.classification.transaction_control => {
                Some(ExecuteError::TransactionControl {
                    reason: "transaction control is not available in a read-only session; \
                             each statement runs in its own read-only transaction"
                        .to_owned(),
                })
            }
            None => None,
        };
        if let Some(e) = refusal {
            script.ended = true;
            return Some(Err(e));
        }
        let classification = class.classification;
        script.current_sets = class.sets_session;
        script.current_may_write = classification.writes != Writes::No;
        // A read in a read-write session can still write through a volatile function, so its
        // reach is checked against the catalog alongside the prepare, pipelined.
        let reach =
            (!script.read_only && classification.writes == Writes::No).then(|| pg_reach(&sent));
        // The wrapper travels alone, before the user's text: its SELECT takes the snapshot,
        // so the statement cannot make the transaction read-write. It is owed from before
        // it is sent, so any failure after this point ends it.
        if script.read_only {
            lock(&script.owed).block = Block::ReadOnly;
            if let Err(e) = script
                .client
                .batch_execute("BEGIN READ ONLY; SELECT 1")
                .await
            {
                return Some(Err(fail_script(script, e, None, None, Effect::None).await));
            }
        }
        // What a failed prepare means, whatever the statement is: in the user's open block it
        // fails the block, elsewhere nothing happened. Read before the send, which moves the state.
        let failed_effect = if !script.read_only && block_state(&script.client) == TxnState::Open {
            Effect::InBlock
        } else {
            Effect::None
        };
        // Prepare runs nothing and rejects multi-statement text, so a failure ends the script
        // before any of the statement's effects.
        let (prepared, (effect, steady)) = match reach {
            Some(reach) => {
                futures_util::future::join(
                    script.client.prepare(&sent),
                    read_effect(&script.client, &script.read_check, reach),
                )
                .await
            }
            None if script.read_only => (script.client.prepare(&sent).await, (Effect::None, false)),
            None => {
                let effect = match class.block_end {
                    Some(BlockEnd::Commit) => Effect::EndsBlock,
                    Some(BlockEnd::Rollback | BlockEnd::RollbackTo) => Effect::RollsBack,
                    None => Effect::MayWrite,
                };
                (script.client.prepare(&sent).await, (effect, false))
            }
        };
        script.current_effect = effect;
        if let Some(looks) = &script.looks {
            looks_of(looks).steady = steady;
        }
        match prepared {
            Ok(statement) => {
                let column_count = Some(statement.columns().len());
                script.current = Some((sent, statement));
                script.current_bound = bound;
                script.current_class = Some(Box::new(classification.clone()));
                Some(Ok(Prepared {
                    sql,
                    classification,
                    column_count,
                }))
            }
            Err(e) => {
                let piece = bound.as_ref().map(|b| &b.piece);
                Some(Err(fail_script(
                    script,
                    e,
                    Some(&sent),
                    piece,
                    failed_effect,
                )
                .await))
            }
        }
    }

    async fn is_last(script: &mut PgScript) -> bool {
        script.ended || script.pieces.as_slice().is_empty()
    }

    async fn execute(
        script: &mut PgScript,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, PgStream), ExecuteError> {
        let (sql, statement) = script.current.take().ok_or(ExecuteError::SessionClosed)?;
        let bound = script.current_bound.take();
        let class = script.current_class.take();
        // The state already reads as gone, so the session does not count this statement as one that
        // may have saved; it must not reach a connection that has yet to notice its abort.
        if lock(&script.owed).ending {
            return Err(ExecuteError::SessionClosed);
        }
        // A cancel flagged since `prepare_next`'s settle was aimed at this statement, which then
        // never runs.
        if let Err(e) = script.cancel.clear_for(|| ends_transaction(&sql)).await {
            if matches!(e, ExecuteError::Cancelled) {
                let _ = script.settle(Next::Report).await;
            }
            return Err(e);
        }
        // Marked before sending: a SET that then fails may still have changed settings.
        if script.current_sets {
            script.settings_changed.store(true, Ordering::SeqCst);
        }
        // Read before the send, while the state is still the one the statement starts in.
        let wrapped = lock(&script.owed).block == Block::ReadOnly;
        let state = block_state(&script.client);
        let idle = state == TxnState::Idle;
        let alone = script.current_effect == Effect::MayWrite
            && class
                .is_some_and(|c| may_persist(Engine::Postgres, script.read_only, &sql, &c, state));
        // Only here is the state surely the one the statement meets: the prepare's answer came
        // behind every earlier one.
        if script.current_effect == Effect::EndsBlock && state == TxnState::Failed {
            script.current_effect = Effect::EndsFailedBlock;
        }
        // With values the commit comes after the "done". The prepare refuses a text of several
        // statements, whose first "done" would come before the commit as well.
        let settles = bound.is_none()
            && !wrapped
            && (idle
                || matches!(
                    script.current_effect,
                    Effect::EndsBlock | Effect::EndsFailedBlock
                ));
        // Rows read in a block never take a save, and a cancel that met a look would fail the block.
        let looks = script.looks.take().filter(|_| idle);
        let before = looks.as_ref().map(|_| script.look(true));
        // A bound statement runs over the extended protocol with text values and text results;
        // its rows arrive as the same stream a simple query yields, so the drain is unchanged.
        let sent = match bound.as_deref() {
            // Checked here so a mismatch is a clear error, never tokio-postgres's count refusal
            // read as a lost session.
            Some(b) if b.texts.len() != statement.params().len() => {
                let _ = script.settle(Next::Report).await;
                return Err(ExecuteError::Unsupported {
                    reason: format!(
                        "the statement takes {} parameters but {} were bound",
                        statement.params().len(),
                        b.texts.len()
                    ),
                });
            }
            Some(b) => {
                script
                    .client
                    .query_text(&statement, b.texts.iter().map(|t| TextParam(t.as_deref())))
                    .await
            }
            None => {
                // Pinned in the poll that sends the COMMIT, which tells the user of the block.
                if matches!(
                    script.current_effect,
                    Effect::EndsBlock | Effect::EndsFailedBlock
                ) {
                    lock(&script.owed).pin();
                }
                script.client.simple_query_raw(&sql).await
            }
        };
        let piece = bound.map(|b| b.piece);
        let rows = match sent {
            Ok(rows) => Box::pin(rows),
            Err(e) => {
                let err =
                    map_position(execute_error(e, &script.cancel, Some(&sql)), piece.as_ref());
                let _ = script.settle(Next::Report).await;
                return Err(err);
            }
        };
        if let Some(looks) = &looks {
            looks_of(looks).after = Some(script.look(false));
        }
        // The query stream lives in the PgStream from the start, so a drop before the first
        // answer leaves the reply owed; every exit but RowDescription clears it first.
        let mut stream = PgStream {
            rows: Some(rows),
            peeked: None,
            builder: BatchBuilder::new(0),
            delivered: 0,
            done: None,
            limits,
            client: Arc::clone(&script.client),
            owed: Arc::clone(&script.owed),
            cancel: Arc::clone(&script.cancel),
            abort: script.close.clone(),
            answered: false,
            completed: None,
            cancel_safe: wrapped || idle,
            settles,
            close_on_truncate: false,
            effect: script.current_effect,
            may_write: script.current_may_write,
            alone,
            sql,
            _statement: statement.clone(),
            piece,
            looks,
        };
        // The first message tells a row statement from one without rows, and carries a
        // failure that comes before any row.
        loop {
            let next = match stream.rows.as_mut() {
                Some(rows) => rows.next().await,
                None => None,
            };
            match next {
                Some(Ok(SimpleQueryMessage::RowDescription(described))) => {
                    let names: Vec<&str> = described.iter().map(|d| d.name()).collect();
                    let types: Vec<Type> = statement
                        .columns()
                        .iter()
                        .map(|c| c.type_().clone())
                        .collect();
                    let mut columns = column_infos(&names, &types);
                    if columns.len() == statement.columns().len() {
                        columns = columns
                            .into_iter()
                            .zip(statement.columns())
                            .map(|(info, c)| info.with_source(pg_source(c)))
                            .collect();
                    }
                    stream.builder = BatchBuilder::new(described.len());
                    stream.answered = true;
                    // Answered before this message was, so it is only picked up here.
                    if let (Some(looks), Some(before)) = (&stream.looks, before) {
                        let found = before.await.ok().flatten();
                        looks_of(looks).before = Some(found);
                    }
                    stream.close_on_truncate = limits.on_truncate == OnTruncate::Close;
                    return Ok((columns, stream));
                }
                // Read on to ReadyForQuery, which the server sends right behind this: until then
                // the client reports the transaction state from before the statement.
                Some(Ok(SimpleQueryMessage::CommandComplete(n))) => stream.complete(n),
                Some(Ok(_)) => {}
                // Read on, so that the status byte is the one this error leaves.
                Some(Err(e)) if stream.follows_commit(&e) => {}
                Some(Err(e)) if !stream.stands_despite(&e) => {
                    stream.rows = None;
                    return Err(stream.fail(e).await);
                }
                // A result without rows ends here, so its wrapper ends before it is reported.
                None | Some(Err(_)) => {
                    stream.rows = None;
                    if stream.completed.is_some() && stream.effect == Effect::RollsBack {
                        lock(&stream.owed).rolled_back();
                    }
                    if stream.completed.is_some() && stream.effect == Effect::EndsFailedBlock {
                        let held = HeldError {
                            owed: &stream.owed,
                            effect: stream.effect,
                            alone: None,
                            err: Some(commit_rolled_back()),
                        };
                        let _ = stream.settle().await;
                        return Err(held.release());
                    }
                    stream.settle().await?;
                    // A tag without a count reads as 0, so only DML-shaped text keeps a 0.
                    let counted = stream.completed.filter(|n| {
                        *n > 0 || crate::classify::counts_rows(Engine::Postgres, &stream.sql)
                    });
                    stream.done = Some(outcome(0, None, counted, 0));
                    return Ok((Vec::new(), stream));
                }
            }
        }
    }

    async fn next_event(stream: &mut PgStream) -> Result<StreamItem, ExecuteError> {
        // Hand over what has arrived: once the batch holds a row, a message that is not
        // ready yet closes it, so a slow result still streams.
        while stream.done.is_none() {
            let Some(rows) = stream.rows.as_mut() else {
                break;
            };
            let next = if let Some(row) = stream.peeked.take() {
                Some(Ok(SimpleQueryMessage::Row(*row)))
            } else if stream.builder.is_empty() {
                rows.next().await
            } else {
                match rows.next().now_or_never() {
                    Some(next) => next,
                    None => return Ok(StreamItem::Batch(stream.builder.finish())),
                }
            };
            match next {
                Some(Ok(SimpleQueryMessage::Row(row))) => {
                    // A row past a reached bound proves the result was cut short; the rest
                    // is owed to the next request or the session closes, unless Park holds it.
                    let cut = stream
                        .limits
                        .cut(stream.delivered, stream.builder.total_bytes());
                    // Under Park a row cut keeps that row and the open statement for `extend`.
                    if cut == Some(TruncatedBy::Rows)
                        && stream.limits.on_truncate == OnTruncate::Park
                    {
                        stream.peeked = Some(Box::new(row));
                        stream.done = Some(outcome(stream.delivered, cut, None, 0));
                        break;
                    }
                    if cut.is_some() {
                        stream.leave_unread();
                        stream.done = Some(outcome(stream.delivered, cut, None, 0));
                        break;
                    }
                    // `get` panics on text it cannot decode; `try_get` reports it. The rows
                    // stay set, so under Close the session closes: the result was cut short.
                    let cells = (0..row.len())
                        .map(|i| {
                            row.try_get(i)
                                .map(|v| v.map_or(CellRef::Null, CellRef::Text))
                        })
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|_| ExecuteError::unreadable(NOT_UTF8, false))?;
                    stream.delivered += 1;
                    if let Some(full) = stream.builder.push_row(&cells) {
                        return Ok(StreamItem::Batch(full));
                    }
                    if stream.builder.is_full() {
                        return Ok(StreamItem::Batch(stream.builder.finish()));
                    }
                }
                // Not the end yet: a bound write is only committed, or refused, after this.
                Some(Ok(SimpleQueryMessage::CommandComplete(n))) => stream.complete(n),
                Some(Ok(_)) => {}
                Some(Err(e)) if stream.follows_commit(&e) => {}
                Some(Err(e)) if !stream.stands_despite(&e) => {
                    stream.rows = None;
                    return Err(stream.fail(e).await);
                }
                None | Some(Err(_)) => {
                    stream.rows = None;
                    stream.settle().await?;
                    stream.done = Some(outcome(stream.delivered, None, None, 0));
                }
            }
        }
        if !stream.builder.is_empty() {
            return Ok(StreamItem::Batch(stream.builder.finish()));
        }
        Ok(StreamItem::Done(stream.done.take().unwrap_or_else(|| {
            outcome(stream.delivered, None, None, 0)
        })))
    }

    fn extend(stream: &mut PgStream, more: Option<u64>) -> Result<(), ExtendError> {
        if stream.peeked.is_none() {
            return Err(ExtendError::NotParked);
        }
        stream.limits.max_rows =
            more.and_then(|m| stream.limits.max_rows.map(|r| r.saturating_add(m)));
        Ok(())
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::postgres(Arc::clone(&self.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        let settled = self.settle_session(Next::Report).await;
        lock(&self.owed).told();
        settled?;
        take_unreported(&self.owed).map_or(Ok(()), Err)
    }

    async fn close(self) -> Result<(), ExecuteError> {
        let PgDriver {
            client,
            mut connection,
            owed,
            cancel,
            // Held to the end, so it stops a leftover this close is dropped before finishing.
            orphans: _orphans,
            later_lost,
            ..
        } = self;
        // Unread rows that cannot write would keep the connection busy until the whole result
        // arrived, so they are aborted. Any other statement may write, so it is drained under
        // the cap and its failed commit is reported; past the cap it is cancelled, and reported
        // stopped only once the server confirms it.
        let (mut own, mut lost) = (None, false);
        // A dropped lookup may wait on a lock, and the connection only ends after its answer.
        // Nothing of the user's follows, so it does not matter where a bare lookup's cancel lands.
        if stop_request(&owed, &cancel) {
            cancel.fence(cancel.wait).await;
        }
        // Declared after `_orphans`, so it drops first: a close dropped midway puts the result
        // back before the guard looks for it and stops it under the cap.
        let mut lent = Lent::take(&owed);
        if let Some(unread) = lent.unread.as_deref_mut() {
            let effect = unread.kind.effect();
            if effect.abortable() {
                end_session(&owed, &connection.abort_handle());
                // An error that an earlier, dropped settle had already read is still told.
                if let Some(e) = lent.ended().and_then(|u| u.error) {
                    lock(&owed).keep(effect, e, None);
                }
            } else {
                let end = finish(unread, &owed, &cancel, &connection.abort_handle()).await;
                let (error, alone) = lent.ended().map_or((None, None), |u| (u.error, u.alone));
                // One that gave its own error is no second loss.
                lost = matches!(end, End::Lost) && error.is_none();
                finished(&owed, effect, &end, error, alone.as_deref());
                own = match end {
                    End::Ended | End::LostAfterCommit => None,
                    End::Stopped => Some(ExecuteError::StoppedAtDrainCap),
                    End::Lost => Some(ExecuteError::SessionClosed),
                };
            }
        }
        let untold = lock(&owed).cut == Cut::Untold;
        let own = own.or_else(|| lock(&owed).untold());
        // Taken last, since the end of a dropped ROLLBACK may discard it. It goes before a later
        // write's lost answer, which the flag tells of. A stop has no flag, so it is told with it.
        let (kept, told, stop_unsure) = {
            let mut o = lock(&owed);
            (
                o.unreported.take(),
                o.cut == Cut::Told,
                o.stop_unsure.take(),
            )
        };
        let failure = match (kept, own) {
            (Some(kept), Some(stop @ ExecuteError::StoppedAtDrainCap)) => {
                let unsure = kept.unsure.is_some() || stop_unsure.is_some();
                let earlier = kept.unsure.unwrap_or_else(|| kept.error.to_string());
                let stop = stop_unsure.unwrap_or_else(|| stop.to_string());
                let reason = format!("{}; {stop}", earlier_failed(&earlier));
                Some(if unsure {
                    ExecuteError::ended_in_doubt(reason)
                } else {
                    ExecuteError::SessionEnded { reason }
                })
            }
            // The session's end was told before, or `later_lost` tells it. The error alone would
            // pass for the last statement's, and the doubt about its own would be lost.
            (
                Some(Kept {
                    unsure: Some(unsure),
                    ..
                }),
                _,
            ) if told || lost || untold => {
                Some(ExecuteError::ended_in_doubt(earlier_failed(&unsure)))
            }
            (kept, own) => kept.map(|k| k.error).or(own),
        };
        later_lost.store(lost || untold, Ordering::SeqCst);
        drop(client);
        // The task ends only once every request is answered, the freeing of a dropped statement
        // included, and a server that went silent never answers.
        if tokio::time::timeout(cancel.drain_cap, &mut connection)
            .await
            .is_err()
        {
            connection.abort();
            let _ = connection.await;
        }
        failure.map_or(Ok(()), Err)
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        let rows = self.catalog(SCHEMAS_SQL, &[]).await?;
        rows.iter()
            .map(|r| Ok(SchemaInfo::new(cell::<String>(r, 0)?)))
            .collect()
    }

    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        let limit = i64::try_from(RELATION_CAP + 1).unwrap_or(i64::MAX);
        let rows = self.catalog(RELATIONS_SQL, &[&schema, &limit]).await?;
        let items = rows
            .iter()
            .map(|r| {
                let kind = match cell::<String>(r, 1)?.as_str() {
                    "r" | "p" => RelationKind::Table,
                    "v" => RelationKind::View,
                    "m" => RelationKind::MaterializedView,
                    "f" => RelationKind::ForeignTable,
                    _ => RelationKind::Other,
                };
                Ok(Relation::new(cell::<String>(r, 0)?, kind))
            })
            .collect::<Result<Vec<_>, IntrospectError>>()?;
        Ok(capped(items))
    }

    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        let rows = self
            .catalog(COLUMNS_SQL, &[&rel.schema(), &rel.name()])
            .await?;
        rows.iter()
            .map(|r| {
                let pk = cell::<Option<i32>>(r, 3)?
                    .map(|p| {
                        u16::try_from(p).map_err(|_| IntrospectError::Unexpected {
                            message: format!("primary key position {p}"),
                        })
                    })
                    .transpose()?;
                Ok(ColumnMeta::new(
                    cell::<String>(r, 0)?,
                    cell::<String>(r, 1)?,
                    cell::<bool>(r, 2)?,
                    pk,
                    cell::<Option<String>>(r, 4)?,
                ))
            })
            .collect()
    }
}

/// The search path's first schema, and the one its value at session start resolves to: the
/// first entry, `$user` read as the role, that names an existing schema.
const CURRENT_SCHEMA_SQL: &str = "\
SELECT current_schema()::text, (
    SELECT n.nspname::text
    FROM unnest(string_to_array(s.reset_val, ',')) WITH ORDINALITY AS p(entry, ord)
    JOIN pg_catalog.pg_namespace n ON n.nspname = CASE
        WHEN btrim(p.entry) IN ('$user', '\"$user\"') THEN current_user::text
        ELSE btrim(btrim(p.entry), '\"') END
    ORDER BY p.ord LIMIT 1)
FROM pg_catalog.pg_settings s WHERE s.name = 'search_path'";

const SCHEMAS_SQL: &str = "SELECT nspname::text FROM pg_catalog.pg_namespace \
WHERE nspname !~ '^pg_' AND nspname <> 'information_schema' ORDER BY nspname";

/// The databases a session could open: no templates and none that refuse connections, with
/// the server's own `postgres` after the rest.
const DATABASES_SQL: &str = "SELECT datname::text FROM pg_catalog.pg_database \
WHERE NOT datistemplate AND datallowconn ORDER BY datname = 'postgres', datname";

/// `$1` is the schema, `$2` is `RELATION_CAP + 1`.
const RELATIONS_SQL: &str = "SELECT c.relname::text, c.relkind::text \
FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
WHERE n.nspname = $1::text AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
ORDER BY c.relname LIMIT $2";

/// `$1` is the schema, `$2` the relation. `indkey` is an int2vector with lower bound 0, so
/// the key position comes from ORDINALITY; INCLUDE columns past `indnkeyatts` are not keys.
const COLUMNS_SQL: &str = "\
SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), NOT a.attnotnull,
       pk.pos::int4, pg_catalog.pg_get_expr(d.adbin, d.adrelid)
FROM pg_catalog.pg_attribute a
JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
LEFT JOIN LATERAL (
    SELECT k.ord AS pos
    FROM pg_catalog.pg_index i, unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord)
    WHERE i.indrelid = c.oid AND i.indisprimary AND k.attnum = a.attnum
      AND k.ord <= i.indnkeyatts
) pk ON true
WHERE n.nspname = $1::text AND c.relname = $2::text AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY a.attnum";

impl PgDriver {
    /// Has the next script note the settings it prints under.
    pub(crate) fn look_at_print(&mut self) -> PrintLooks {
        Arc::clone(self.looks.insert(Arc::default()))
    }

    /// A script whose pieces with placeholders run with `values`.
    pub(crate) fn start_script_with(&mut self, sql: &str, values: ParamValues) -> PgScript {
        let mut script = self.start_script(sql);
        script.values = Some(Box::new(values));
        script
    }

    /// Settles what earlier statements owe, leaving the drain error of a write, or of a read in
    /// the user's open block, unreported for `Session::settle` or `close`.
    async fn settle_session(&self, next: Next) -> Result<(), ExecuteError> {
        let abort = self.connection.abort_handle();
        let result = settle(&self.client, &self.owed, &abort, &self.cancel, next).await;
        // A connection that ended on its own (a terminated backend) owes nothing, so only the
        // client's own state can tell the caller the session is gone; a capped drain and an end for
        // a stop say why.
        let told = matches!(&result, Err(e) if matches!(e, ExecuteError::StoppedAtDrainCap)
            || e.is_ended_for_stop());
        if self.client.is_closed() && !told {
            return Err(ExecuteError::SessionClosed);
        }
        result
    }

    /// Reads true once `close` found a statement whose answer was lost, whatever earlier error it
    /// then returned. Shared, so it can still be read after `close` took the driver.
    pub(crate) fn later_lost(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.later_lost)
    }

    /// The flag that a sent statement's fate is unknown, which the session sets and the driver
    /// clears once it has read a dropped statement's end.
    pub(crate) fn write_open(&self) -> Arc<AtomicBool> {
        Arc::clone(&lock(&self.owed).open)
    }

    /// Whether the session was ended because nobody can place an earlier cancel.
    pub(crate) fn ended_for_stop(&self) -> bool {
        lock(&self.owed).ended_for_stop
    }

    /// The session's transaction state; see `txn_state`.
    pub(crate) fn transaction_state(&self) -> TxnState {
        txn_state(&self.client, &self.owed, self.read_only)
    }

    /// Opens a transaction block with a plain `BEGIN`, once the session owes nothing and no
    /// block is open.
    pub(crate) async fn begin(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn(Next::Send).await?;
        match self.transaction_state() {
            TxnState::Idle => {}
            TxnState::Open | TxnState::Failed => return Err(TxnError::AlreadyOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        // Dropped, it is waited out by the next settle: a lookup that still took the session for
        // idle would send its cancel into the user's transaction.
        let sent = self.answered("BEGIN", Effect::None).await;
        Ok(self.txn_result(sent).await?)
    }

    /// Commits the open block. A failed block is refused unsent, since the server would only
    /// roll it back; a COMMIT whose session ends before the answer is `CommitUnknown`. Dropped
    /// before the answer, the COMMIT stays owed, so the next settle or close tells its fate.
    /// Sets `sent` in the poll that sends the COMMIT, never for a refused one, and clears it once
    /// a dropped one's answer has been read. While an earlier cancel is on its way it is refused
    /// unsent; once nobody can tell where that went it is sent, and the server's answer told.
    pub(crate) async fn commit(&mut self, sent: &Arc<AtomicBool>) -> Result<(), TxnError> {
        self.settle_for_txn(Next::End).await?;
        match self.transaction_state() {
            TxnState::Open => {}
            TxnState::Failed => {
                lock(&self.owed).pin();
                return Err(TxnError::Failed);
            }
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        lock(&self.owed).pin();
        // No await comes before the send, so a drop finds both done or neither.
        sent.store(true, Ordering::SeqCst);
        let Err(e) = self.owing("COMMIT", Effect::EndsBlock, Some(sent)).await else {
            return Ok(());
        };
        let answered = e.as_db_error().is_some();
        let err = self.catalog_error(e);
        // A refusal is known from here on, and a drop below keeps it for the caller.
        if !err.closes_session() {
            sent.store(false, Ordering::SeqCst);
        }
        let held = HeldError {
            owed: &self.owed,
            effect: Effect::EndsBlock,
            alone: None,
            err: Some(err),
        };
        await_ready(&self.client, answered).await;
        match held.release() {
            lost if lost.closes_session() => Err(TxnError::CommitUnknown(lost)),
            other => Err(TxnError::Session(other)),
        }
    }

    /// Runs one command to its end or its first error. Dropped before that, the command is owed
    /// with `effect`, so the next settle or close waits for its answer.
    async fn answered(&self, sql: &str, effect: Effect) -> Result<(), tokio_postgres::Error> {
        self.owing(sql, effect, None).await
    }

    /// `answered`, with the flag of a commit whose end is unknown until its answer is read.
    async fn owing(
        &self,
        sql: &str,
        effect: Effect,
        commit: Option<&Arc<AtomicBool>>,
    ) -> Result<(), tokio_postgres::Error> {
        // Sent and guarded in one poll, so no drop can fall between the two.
        let mut sent = Sent {
            owed: &self.owed,
            rows: Some(Box::pin(self.client.simple_query_raw(sql).await?)),
            effect,
            left: self.cancel.drain_cap,
            completed: false,
            commit: commit.cloned(),
        };
        while let Some(rows) = sent.rows.as_mut() {
            match rows.next().await {
                Some(Ok(SimpleQueryMessage::CommandComplete(_))) => sent.completed = true,
                Some(Ok(_)) => {}
                Some(Err(e)) if follows_commit(sent.settles(), sent.completed, &e) => {}
                Some(Err(e)) => {
                    sent.rows = None;
                    return Err(e);
                }
                None => sent.rows = None,
            }
        }
        Ok(())
    }

    /// Maps a transaction command's result through `catalog_error`, once its status is read.
    async fn txn_result(
        &self,
        sent: Result<(), tokio_postgres::Error>,
    ) -> Result<(), ExecuteError> {
        let Err(e) = sent else { return Ok(()) };
        let answered = e.as_db_error().is_some();
        let err = self.catalog_error(e);
        await_ready(&self.client, answered).await;
        Err(err)
    }

    /// Rolls the open block back, failed or not, also while a cancel is on its way: it can only
    /// hit the ROLLBACK, which is then sent again. One that is not answered within the drain cap,
    /// as behind a dropped explain that still waits, ends the session, which rolls back too.
    pub(crate) async fn rollback(&mut self) -> Result<(), TxnError> {
        self.settle_for_txn(Next::Rollback).await?;
        match self.transaction_state() {
            TxnState::Open | TxnState::Failed => {}
            TxnState::Idle => return Err(TxnError::NotOpen),
            TxnState::Unknown => return Err(ExecuteError::SessionClosed.into()),
        }
        let mut hits = self.cancel.doubts();
        let sent = loop {
            // The ROLLBACK closes an owed savepoint as well. Noted in the poll that sends it, so a
            // drop leaves its answer to be waited out.
            let savepoint = {
                let mut o = lock(&self.owed);
                o.rolling_back = true;
                let blocks = [std::mem::take(&mut o.block), std::mem::take(&mut o.closing)];
                blocks.contains(&Block::Savepoint)
            };
            let Some(sent) = own_command(&self.client, &self.cancel, "ROLLBACK").await else {
                end_session(&self.owed, &self.connection.abort_handle());
                return Err(ExecuteError::SessionClosed.into());
            };
            let hit = matches!(&sent, Err(e) if e.code().is_some_and(|c| c.code() == "57014"));
            {
                let mut o = lock(&self.owed);
                o.rolling_back = false;
                // The block is still there, and the savepoint with it, but it is the user's own
                // ROLLBACK that failed.
                if sent.is_err() && savepoint {
                    o.open_block(Block::Savepoint);
                }
            }
            if !hit || hits == 0 {
                break sent;
            }
            hits -= 1;
        };
        self.txn_result(sent).await?;
        lock(&self.owed).rolled_back();
        Ok(())
    }

    /// Settles before a transaction command, so the status byte is the last statement's.
    async fn settle_for_txn(&self, next: Next) -> Result<(), TxnError> {
        let settled = self.settle_session(next).await;
        // A refused send says nothing of a write that was lost.
        if !matches!(&settled, Err(e) if e.is_stop_pending()) {
            lock(&self.owed).told();
        }
        crate::txn::settled_for_txn(settled)
    }

    /// Settles before a command of the session's own. An earlier statement's drain error is that
    /// statement's, so only a lost session or a refused send fails it.
    async fn settle_to_send(&self) -> Result<(), ExecuteError> {
        match self.settle_session(Next::Send).await {
            Err(e) if e.is_stop_pending() || e.is_ended_for_stop() => Err(e),
            Err(e) if e.closes_session() => Err(ExecuteError::SessionClosed),
            Ok(()) | Err(_) => Ok(()),
        }
    }

    /// Whether a transaction block is open, read from the last ReadyForQuery status; `None`
    /// once the session is gone. An aborted block counts as open.
    pub(crate) fn open_transaction(&self) -> Option<bool> {
        match self.transaction_state() {
            TxnState::Idle => Some(false),
            TxnState::Open | TxnState::Failed => Some(true),
            TxnState::Unknown => None,
        }
    }

    /// A script whose statements run in the read-only wrapper, as on a read-only session.
    pub(crate) fn start_read_only_script(&mut self, sql: &str, values: ParamValues) -> PgScript {
        let mut script = self.start_script_with(sql, values);
        script.read_only = true;
        script
    }

    /// Resolves once the connection task has ended: the socket closed or failed.
    pub(crate) async fn closed(&self) {
        let mut ended = self.ended.clone();
        while ended.changed().await.is_ok() {}
    }

    pub(crate) fn settings_changed(&self) -> bool {
        self.settings_changed.load(Ordering::SeqCst)
    }

    /// The current schema once a search path change moved it off the session's first one;
    /// None on failure, since the database itself never changes on Postgres.
    pub(crate) async fn moved_schema(&mut self) -> Option<String> {
        let rows = self.untold_catalog(CURRENT_SCHEMA_SQL, &[]).await.ok()?;
        let row = rows.first()?;
        let now = cell::<Option<String>>(row, 0).ok()??;
        let opened = cell::<Option<String>>(row, 1).ok()?;
        (Some(&now) != opened.as_ref()).then_some(now)
    }

    /// The server's databases this login could open, `postgres` last; see DATABASES_SQL.
    pub(crate) async fn databases(&mut self) -> Result<Vec<String>, IntrospectError> {
        let rows = self.catalog(DATABASES_SQL, &[]).await?;
        rows.iter().map(|r| cell::<String>(r, 0)).collect()
    }

    /// Runs one fixed catalog query after settling what earlier statements owe. A read-only
    /// session wraps it in `BEGIN READ ONLY` and ends the wrapper at once; a read-write one
    /// runs it bare, so a user's open transaction is neither committed nor rolled back.
    /// A refusal by the user's failed block counts as telling them of the failure.
    pub(crate) async fn catalog(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, IntrospectError> {
        self.told(self.untold_catalog(sql, params).await)
    }

    /// Pins the kept error once a lookup's answer tells the user that the block had failed. Called
    /// after the last await, so a lookup dropped before its answer pins nothing.
    fn told<T>(&self, answer: Result<T, ExecuteError>) -> Result<T, IntrospectError> {
        if let Err(e) = &answer {
            pin_if_block_failed(&self.owed, e);
        }
        Ok(answer?)
    }

    /// `catalog` for a caller that keeps the error to itself.
    async fn untold_catalog(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, ExecuteError> {
        self.settle_to_send().await?;
        let result = async {
            if self.read_only {
                lock(&self.owed).block = Block::ReadOnly;
                self.client.batch_execute("BEGIN READ ONLY").await?;
                lock(&self.owed).request = Request::Wrapped;
            } else if block_state(&self.client) == TxnState::Idle && self.cancel.sees_landing() {
                lock(&self.owed).request = Request::Bare;
            }
            // In the user's block a cancel would fail it, so a dropped lookup is waited out there.
            let rows = self.client.query(sql, params).await;
            lock(&self.owed).request = Request::None;
            rows
        }
        .await
        .map_err(|e| self.catalog_error(e));
        // The settle ends the wrapper, also after a failed BEGIN; a lost session outranks
        // whatever the query itself reported.
        if let Err(e) = self.settle_session(Next::Report).await
            && e.closes_session()
        {
            return Err(ExecuteError::SessionClosed);
        }
        result
    }

    /// `catalog` with `search_path` pinned to `pg_catalog` for its one query, so every name the
    /// `pg_get_*` functions print is schema-qualified. The pin is transaction-local and ends with
    /// the query: in the read-only wrapper, in a block of its own, or under a savepoint that is
    /// rolled back inside the user's open block, so the user's settings and work survive.
    pub(crate) async fn catalog_pinned(
        &mut self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<Row>, IntrospectError> {
        self.settle_to_send().await?;
        // Any state but idle is the user's block; an aborted one's SAVEPOINT fails and
        // reports it.
        let block = if self.read_only {
            Block::ReadOnly
        } else if block_state(&self.client) != TxnState::Idle {
            Block::Savepoint
        } else {
            Block::Begin
        };
        let open = if block == Block::Savepoint {
            "SAVEPOINT dbento_own; SET LOCAL search_path = pg_catalog"
        } else {
            "BEGIN READ ONLY; SET LOCAL search_path = pg_catalog"
        };
        // Owed from before the open is sent, so a lookup dropped at any point is still closed.
        lock(&self.owed).open_block(block);
        let result = async {
            self.client.batch_execute(open).await?;
            // Only from here on: a cancel that hit the SAVEPOINT would fail the user's block.
            {
                let mut o = lock(&self.owed);
                o.savepoint_open = block == Block::Savepoint;
                o.request = Request::Wrapped;
            }
            let rows = self.client.query(sql, params).await;
            lock(&self.owed).request = Request::None;
            rows
        }
        .await
        .map_err(|e| self.catalog_error(e));
        // The settle sends the close, also after a failed open.
        if let Err(e) = self.settle_session(Next::Report).await
            && e.closes_session()
        {
            return Err(ExecuteError::SessionClosed.into());
        }
        self.told(result)
    }

    /// Settles what earlier statements owe and waits for every earlier cancel; see
    /// `settle_to_send`.
    pub(crate) async fn prepare_explain(&self) -> Result<(), ExecuteError> {
        self.settle_to_send().await
    }

    /// Runs an EXPLAIN text in a block that is always rolled back and returns its one cell:
    /// the read-only wrapper, a `BEGIN` of its own, or a savepoint inside the user's block.
    /// The close is owed from before the open is sent, so a drop or cancel cannot skip it.
    /// It runs on a session `prepare_explain` settled, and honours a cancel issued since.
    pub(crate) async fn explain(&mut self, sql: &str) -> Result<String, ExecuteError> {
        // The prepare was the fence: a cancel since then was aimed here, before any block opens.
        if let Err(e) = self.cancel.clear_for(|| false).await {
            if matches!(e, ExecuteError::Cancelled) {
                let _ = self.settle_session(Next::Report).await;
            }
            return Err(e);
        }
        // Any state but idle is the user's block; an aborted one's SAVEPOINT fails and
        // reports it.
        let block = if self.read_only {
            Block::ReadOnly
        } else if block_state(&self.client) != TxnState::Idle {
            Block::Savepoint
        } else {
            Block::Begin
        };
        lock(&self.owed).open_block(block);
        let opened = self.client.batch_execute(block.open()).await;
        lock(&self.owed).savepoint_open = block == Block::Savepoint && opened.is_ok();
        let result = match opened {
            Err(e) => {
                // A cancel that broke the open was aimed at this explain.
                let err = if self.cancel.requested.load(Ordering::SeqCst) {
                    ExecuteError::Cancelled
                } else {
                    execute_error(e, &self.cancel, None)
                };
                // The savepoint may not exist, so its close is sent here and may fail harmlessly;
                // it stays owed until that close is sent, which waits for a cancel on its way.
                if block == Block::Savepoint
                    && self.cancel.fence(self.cancel.wait).await == Fence::Clear
                {
                    lock(&self.owed).block = Block::None;
                    let close = Block::Savepoint.close().unwrap_or_default();
                    let closed = own_command(&self.client, &self.cancel, close).await;
                    if closed.is_none() {
                        end_session(&self.owed, &self.connection.abort_handle());
                        return Err(ExecuteError::SessionClosed);
                    }
                }
                Err(err)
            }
            // A cancel that came during the open was aimed at this explain: the request never runs.
            Ok(()) if self.cancel.requested.load(Ordering::SeqCst) => Err(ExecuteError::Cancelled),
            Ok(()) => {
                lock(&self.owed).request = Request::Wrapped;
                let sent = self.client.simple_query(sql).await;
                lock(&self.owed).request = Request::None;
                sent.map_err(|e| execute_error(e, &self.cancel, Some(sql)))
                    .and_then(|messages| first_cell(&messages))
            }
        };
        if let Err(e) = &result {
            pin_if_block_failed(&self.owed, e);
        }
        // The settle sends the close, or leaves it owed while a cancel is on its way.
        if let Err(e) = self.settle_session(Next::Report).await
            && e.closes_session()
        {
            return Err(ExecuteError::SessionClosed);
        }
        result
    }

    /// Runs one statement with every parameter sent as TEXT and returns the rows it changed.
    pub(crate) async fn run_bound(&self, sql: &str, params: &[Param]) -> Result<u64, ExecuteError> {
        // Postgres reads bytes as `\x` hex text, the same text the generator writes.
        let texts = bound_texts(params);
        let types = vec![Type::TEXT; texts.len()];
        let result = async {
            let statement = self.client.prepare_typed(sql, &types).await?;
            let refs: Vec<&(dyn ToSql + Sync)> =
                texts.iter().map(|t| t as &(dyn ToSql + Sync)).collect();
            self.client.execute(&statement, &refs).await
        }
        .await;
        result.map_err(|e| self.catalog_error(e))
    }

    /// Runs a bound statement whose every result column is text, and returns its rows.
    pub(crate) async fn query_bound(
        &self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<Option<String>>>, ExecuteError> {
        let texts = bound_texts(params);
        let types = vec![Type::TEXT; texts.len()];
        let result: Result<Vec<Vec<Option<String>>>, tokio_postgres::Error> = async {
            let statement = self.client.prepare_typed(sql, &types).await?;
            let refs: Vec<&(dyn ToSql + Sync)> =
                texts.iter().map(|t| t as &(dyn ToSql + Sync)).collect();
            self.client
                .query(&statement, &refs)
                .await?
                .iter()
                .map(|row| (0..row.len()).map(|i| row.try_get(i)).collect())
                .collect()
        }
        .await;
        result.map_err(|e| self.catalog_error(e))
    }

    /// Maps a catalog query's error: a closed client or a server that ended the session
    /// (57P01 to 57P03) reads as `SessionClosed`, since a FATAL arrives as a database error.
    fn catalog_error(&self, e: tokio_postgres::Error) -> ExecuteError {
        if self.client.is_closed() || server_ended(&e) {
            ExecuteError::SessionClosed
        } else {
            execute_error(e, &self.cancel, None)
        }
    }
}

/// The transaction state the server last reported. A session that is closed or being ended is
/// `Unknown`, since what its transaction held is rolled back or unknown; a read-only
/// one is `Idle`, since its only block is Dbento's own read-only wrapper, and so is one whose
/// open block is an explain's or a lookup's own. Until an owed savepoint is closed or a dropped
/// ROLLBACK answered, it is what `Owed::users_state` makes of the report.
fn txn_state(client: &Client, owed: &SharedOwed, read_only: bool) -> TxnState {
    let o = lock(owed);
    if o.ending || o.lost_a_write() || client.is_closed() {
        TxnState::Unknown
    } else if read_only || o.own_block() {
        TxnState::Idle
    } else {
        o.users_state(block_state(client))
    }
}

impl PgScript {
    async fn settle(&self, next: Next) -> Result<(), ExecuteError> {
        settle_quietly(&self.client, &self.owed, &self.close, &self.cancel, next).await
    }

    /// Asks for the print settings in a request of its own, sent at once, so the server answers it
    /// in order with the statement. A cancel meant for that may meet the look instead: `ahead` of
    /// the statement it is sent again, and behind it the look is. A task takes the answer, as one
    /// left unread would hold up the rest.
    fn look(&self, ahead: bool) -> JoinHandle<Option<PrintSettings>> {
        let (client, cancel) = (Arc::clone(&self.client), Arc::clone(&self.cancel));
        let mut look = Box::pin(async move {
            let found = pg_print_settings(&client).await;
            if found.is_some() {
                return found;
            }
            if !ahead {
                return pg_print_settings(&client).await;
            }
            if cancel.requested.load(Ordering::SeqCst) {
                cancel.cancel();
            }
            None
        });
        let early = (&mut look).now_or_never();
        self.cancel.runtime.spawn(async move {
            match early {
                Some(found) => found,
                None => look.await,
            }
        })
    }

    /// Whether the next statement ends the user's transaction; see `ends_transaction`.
    fn ends_transaction_next(&self) -> bool {
        let next = self.pieces.as_slice().first();
        next.and_then(|range| self.sql.get(range.clone()))
            .is_some_and(ends_transaction)
    }

    /// The session's transaction state after the script's last statement; see `txn_state`.
    pub(crate) fn transaction_state(&self) -> TxnState {
        txn_state(&self.client, &self.owed, self.read_only)
    }
}

/// Whether `sql` is a lone COMMIT, END, ROLLBACK or ABORT of the whole transaction. A PREPARE
/// TRANSACTION is not: the user can still commit when it is refused.
fn ends_transaction(sql: &str) -> bool {
    let end = pg_classification(sql).block_end;
    matches!(end, Some(BlockEnd::Commit | BlockEnd::Rollback))
        && !leading_keyword(Engine::Postgres, sql).eq_ignore_ascii_case("PREPARE")
}

/// Bound parameters as the TEXT values Postgres receives. `bound` already sends bytes to
/// Postgres as `\x` hex text, so a `Param::Bytes` never reaches this driver.
fn bound_texts(params: &[Param]) -> Vec<&str> {
    params
        .iter()
        .map(|p| match p {
            Param::Text(t) => t.as_str(),
            Param::Bytes(_) => unreachable!("bound() hex-encodes bytes for Postgres"),
            Param::Number(_) => unreachable!("bound() keeps a number key part as text off SQLite"),
        })
        .collect()
}

/// Decodes one catalog cell; a type the query did not promise is `Unexpected`.
pub(crate) fn cell<'a, T: FromSql<'a>>(row: &'a Row, ix: usize) -> Result<T, IntrospectError> {
    row.try_get(ix).map_err(|e| IntrospectError::Unexpected {
        message: e.to_string(),
    })
}

impl PgStream {
    /// Hands an unfinished result's rows to the session as owed, or closes the session
    /// under `OnTruncate::Close`.
    fn leave_unread(&mut self) {
        let Some(rows) = self.rows.take() else {
            return;
        };
        if self.close_on_truncate {
            // Noted before the abort, so no caller can find the session closed without it. A write
            // whose "done" was read after its commit is saved, and the cut leaves no doubt of it.
            let saved = self.settles && self.completed.is_some();
            let may_have_written = self.may_write && !self.effect.abortable();
            {
                let mut owed = lock(&self.owed);
                owed.ended_by_cut(may_have_written && !saved);
                if saved {
                    owed.open.store(false, Ordering::SeqCst);
                }
            }
            end_session(&self.owed, &self.abort);
            return;
        }
        let kind = if self.answered {
            Leftover::Truncated(self.effect)
        } else {
            Leftover::Unanswered {
                effect: self.effect,
                cancel: self.effect.abortable() && self.cancel_safe,
            }
        };
        let mut owed = lock(&self.owed);
        let doubt = Some(Arc::clone(&owed.open));
        owed.leftover = Some(Box::new(Unread {
            rows,
            kind,
            error: None,
            phase: Phase::Draining,
            left: self.cancel.drain_cap,
            settles: self.settles,
            completed: AtomicBool::new(self.completed.is_some()),
            doubt,
            alone: self.alone.then(|| self.sql.clone()),
            looks: self.looks.take(),
        }));
    }

    /// Notes the CommandComplete, which told of `rows` rows.
    fn complete(&mut self, rows: u64) {
        self.completed = Some(rows);
        note_complete(self.looks.as_ref());
    }

    fn follows_commit(&self, e: &tokio_postgres::Error) -> bool {
        follows_commit(self.settles, self.completed.is_some(), e)
    }

    /// Whether the statement is done although `e` ended the connection: its CommandComplete had
    /// come. A bound one outside a transaction is only committed after that, so its fate is open.
    fn stands_despite(&self, e: &tokio_postgres::Error) -> bool {
        self.completed.is_some()
            && self.piece.is_none()
            && (e.as_db_error().is_none() || server_ended(e))
    }

    async fn settle(&self) -> Result<(), ExecuteError> {
        let next = Next::Report;
        settle_quietly(&self.client, &self.owed, &self.abort, &self.cancel, next).await
    }

    /// The statement's error, after its wrapper has ended; a failed ending has already
    /// closed the session, so the next request reports that. A drop during the wait
    /// hands the error to `Owed::keep`.
    async fn fail(&self, e: tokio_postgres::Error) -> ExecuteError {
        let answered = e.as_db_error().is_some();
        let err = map_position(
            execute_error(e, &self.cancel, Some(&self.sql)),
            self.piece.as_ref(),
        );
        pin_if_block_failed(&self.owed, &err);
        let held = HeldError {
            owed: &self.owed,
            effect: self.effect,
            alone: self.alone.then_some(self.sql.as_str()),
            err: Some(err),
        };
        let _ = self.settle().await;
        await_ready(&self.client, answered).await;
        held.release()
    }
}

/// A command of the session's own whose answer is awaited. Dropped before `rows` is cleared, it
/// leaves the command owed.
struct Sent<'a> {
    owed: &'a SharedOwed,
    rows: Option<Pin<Box<SimpleQueryStream>>>,
    effect: Effect,
    left: Duration,
    /// Its CommandComplete has been read.
    completed: bool,
    commit: Option<Arc<AtomicBool>>,
}

impl Sent<'_> {
    /// Only a COMMIT's "done" says that something was saved.
    fn settles(&self) -> bool {
        self.effect == Effect::EndsBlock
    }
}

impl Drop for Sent<'_> {
    fn drop(&mut self) {
        if let Some(rows) = self.rows.take() {
            let settles = self.settles();
            lock(self.owed).leftover = Some(Box::new(Unread {
                rows,
                kind: Leftover::Unanswered {
                    effect: self.effect,
                    cancel: false,
                },
                error: None,
                phase: Phase::Draining,
                left: self.left,
                settles,
                completed: AtomicBool::new(self.completed),
                doubt: self.commit.take(),
                alone: None,
                looks: None,
            }));
        }
    }
}

/// A statement's error held across the waits that end its wrapper. Dropped before `release`,
/// it hands the error to `Owed::keep`.
struct HeldError<'a> {
    owed: &'a SharedOwed,
    effect: Effect,
    /// See `Unread::alone`; none for a failed prepare, which ran nothing.
    alone: Option<&'a str>,
    err: Option<ExecuteError>,
}

impl HeldError<'_> {
    fn release(mut self) -> ExecuteError {
        self.err.take().unwrap_or(ExecuteError::SessionClosed)
    }
}

impl Drop for HeldError<'_> {
    fn drop(&mut self) {
        if let Some(e) = self.err.take() {
            lock(self.owed).keep(self.effect, e, self.alone);
        }
    }
}

/// The first row's first cell, as an EXPLAIN returns its whole plan.
fn first_cell(messages: &[SimpleQueryMessage]) -> Result<String, ExecuteError> {
    let cell = messages.iter().find_map(|m| match m {
        SimpleQueryMessage::Row(row) => Some(row.try_get(0).map(|c| c.map(str::to_owned))),
        SimpleQueryMessage::CommandComplete(_) | SimpleQueryMessage::RowDescription(_) | _ => None,
    });
    match cell {
        Some(Ok(Some(text))) => Ok(text),
        Some(Err(_)) => Err(ExecuteError::Unsupported {
            reason: NOT_UTF8.to_owned(),
        }),
        _ => Err(ExecuteError::Unsupported {
            reason: "the EXPLAIN returned no plan".to_owned(),
        }),
    }
}

/// A prepared piece that runs with values: the detector's piece and its values in `$1..` order.
struct Bound {
    piece: PgPiece,
    /// `None` is NULL, bound only by explicit choice.
    texts: Vec<Option<String>>,
}

/// One value sent in text format, so the server parses it as the type its prepare inferred.
/// Its `Debug` never shows the value, since tokio-postgres may log parameters.
struct TextParam<'a>(Option<&'a str>);

impl fmt::Debug for TextParam<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TextParam(..)")
    }
}

impl ToSql for TextParam<'_> {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut bytes::BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self.0 {
            Some(t) => {
                out.extend_from_slice(t.as_bytes());
                Ok(IsNull::No)
            }
            None => Ok(IsNull::Yes),
        }
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

/// The values for `piece` in `$1..` order; any placeholder without a value fails the
/// statement rather than binding NULL.
fn param_texts(piece: &PgPiece, values: &ParamValues) -> Result<Vec<Option<String>>, ExecuteError> {
    let mut texts = Vec::with_capacity(piece.order().len());
    let mut missing = Vec::new();
    for name in piece.order() {
        match values.get(name) {
            Some(ParamValue::Text(t)) => texts.push(Some(t.clone())),
            Some(ParamValue::Null) => texts.push(None),
            None => missing.push(crate::params::label(Engine::Postgres, name)),
        }
    }
    if missing.is_empty() {
        Ok(texts)
    } else {
        Err(ExecuteError::UnboundParameters { names: missing })
    }
}

/// Moves a server position, already a byte offset into the sent text, onto the user's text.
fn map_position(mut err: ExecuteError, piece: Option<&PgPiece>) -> ExecuteError {
    if let (
        Some(piece),
        ExecuteError::Database {
            position: Some(p), ..
        },
    ) = (piece, &mut err)
    {
        *p = piece.user_offset(*p);
    }
    err
}

/// Ends the script on a failed wrapper or prepare: the wrapper ends, and the statement's
/// own error is what the caller sees. A drop during the waits hands it to `Owed::keep` with
/// `effect`, which is the failure's and not the statement's.
async fn fail_script(
    script: &mut PgScript,
    e: tokio_postgres::Error,
    sql: Option<&str>,
    piece: Option<&PgPiece>,
    effect: Effect,
) -> ExecuteError {
    script.ended = true;
    let answered = e.as_db_error().is_some();
    let err = map_position(execute_error(e, &script.cancel, sql), piece);
    pin_if_block_failed(&script.owed, &err);
    let held = HeldError {
        owed: &script.owed,
        effect,
        alone: None,
        err: Some(err),
    };
    let _ = script.settle(Next::Report).await;
    await_ready(&script.client, answered).await;
    held.release()
}

/// After the server answered a request with an error, waits until that request's
/// ReadyForQuery has been read, so the caller holding the error sees the status it left. The
/// server flushes an ErrorResponse on its own and tokio-postgres returns it at once; an empty
/// query is answered only after it. It is sent whatever cancel is on its way: after the error the
/// user's block has failed or none is open, so there is nothing a cancel could spoil.
async fn await_ready(client: &Client, answered: bool) {
    if answered && !client.is_closed() {
        let _ = tokio::time::timeout(DRAIN_CAP, client.batch_execute("")).await;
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

/// Bare for `pg_catalog`, `schema.name` otherwise; an array is its element's name plus `[]`.
fn type_name(t: &Type) -> String {
    match t.kind() {
        Kind::Array(elem) => format!("{}[]", type_name(elem)),
        _ if t.schema() == "pg_catalog" => t.name().to_owned(),
        Kind::Simple
        | Kind::Enum(_)
        | Kind::Pseudo
        | Kind::Range(_)
        | Kind::Multirange(_)
        | Kind::Domain(_)
        | Kind::Composite(_)
        | _ => format!("{}.{}", t.schema(), t.name()),
    }
}

/// Typed columns when the prepared types match the RowDescription in number, else names only
/// (empty type, `None` oid): the result shape changed between prepare and run.
fn column_infos(names: &[&str], types: &[Type]) -> Vec<ColumnInfo> {
    if names.len() == types.len() {
        names
            .iter()
            .zip(types)
            .map(|(n, t)| ColumnInfo::new(*n, type_name(t), Some(t.oid())))
            .collect()
    } else {
        names
            .iter()
            .map(|n| ColumnInfo::new(*n, "", None))
            .collect()
    }
}

/// The table column a prepared column reads; Postgres reports 0 for a computed one.
fn pg_source(c: &Column) -> Option<ColumnSource> {
    match (c.table_oid(), c.column_id()) {
        (Some(table_oid), Some(column_id)) if table_oid != 0 && column_id > 0 => {
            Some(ColumnSource::Postgres {
                table_oid,
                column_id,
            })
        }
        _ => None,
    }
}

/// Why a cell cannot be decoded, which only a changed client_encoding causes.
const NOT_UTF8: &str =
    "a value is not valid UTF-8; the session's client_encoding was changed from UTF8";

/// A server error keeps its SQLSTATE and message (its `Display` is only "db error");
/// anything else means the connection is gone. 25006 is a read-only violation in every
/// session, so a hot standby reports the same way as the wrapper. 57014 is a cancel when one was
/// requested and not yet settled, or may have arrived late, else the statement timeout. `sql` is the
/// statement as sent, so the server's 1-based character position becomes a byte offset.
fn execute_error(e: tokio_postgres::Error, cancel: &PgCancel, sql: Option<&str>) -> ExecuteError {
    match e.as_db_error() {
        Some(db) if db.code().code() == "57014" => {
            if cancel.explains_a_stop() {
                ExecuteError::Cancelled
            } else {
                ExecuteError::Timeout
            }
        }
        Some(db) if db.code().code() == "25006" => ExecuteError::read_only(db.message()),
        Some(db) => {
            let position = match (db.position(), sql) {
                (Some(ErrorPosition::Original(p)), Some(sql)) => Some(
                    sql.char_indices()
                        .nth((*p as usize).saturating_sub(1))
                        .map_or(sql.len(), |(b, _)| b),
                ),
                _ => None,
            };
            ExecuteError::Database {
                code: db.code().code().to_owned(),
                sqlstate: None,
                class: None,
                state: None,
                message: db.message().to_owned(),
                detail: db.detail().map(str::to_owned),
                hint: db.hint().map(str::to_owned),
                position,
                unconfirmed: false,
                saved_nothing: false,
            }
        }
        None => ExecuteError::SessionClosed,
    }
}

#[cfg(test)]
mod unread_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_postgres::types::Kind;

    #[test]
    fn each_code_names_its_cause() {
        for (code, cause) in [
            ("28P01", ConnectReason::LoginRefused),
            ("28000", ConnectReason::LoginRefused),
            ("3D000", ConnectReason::NoDatabase),
            ("53300", ConnectReason::TooManyConnections),
            ("57P03", ConnectReason::Other),
        ] {
            assert_eq!(
                server_cause(&tokio_postgres::error::SqlState::from_code(code)),
                cause,
                "{code}"
            );
        }
    }

    /// A connection whose peer never answers, but ends as `end` says.
    struct Ending(Option<io::ErrorKind>);

    impl AsyncRead for Ending {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(self.0.map_or(Ok(()), |kind| Err(kind.into())))
        }
    }

    impl AsyncWrite for Ending {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn only_an_end_or_a_reset_shows_that_the_server_hung_up() {
        use io::ErrorKind::{ConnectionReset, HostUnreachable, TimedOut};
        use tokio::io::AsyncWriteExt as _;
        for (end, hung_up) in [
            (None, true),
            (Some(ConnectionReset), true),
            (Some(TimedOut), false),
            (Some(HostUnreachable), false),
        ] {
            let shut = UntilEof::new(Ending(end)).shutdown().await;
            assert_eq!(shut.is_ok(), hung_up, "{end:?}: {shut:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_is_watched_for_the_limit_before_and_after_it_is_sent() {
        let limit = Duration::from_secs(60);
        for (sent_after, ended_after, want) in [
            (None, None, Landing::NotSent),
            (Some(50), None, Landing::Unknown),
            (Some(50), Some(50), Landing::Landed),
            (None, Some(50), Landing::Landed),
        ] {
            let sent = SentMark::default();
            let mark = Arc::clone(&sent);
            let request = async move {
                if let Some(after) = sent_after {
                    tokio::time::sleep(Duration::from_secs(after)).await;
                    mark.send_replace(true);
                }
                match ended_after {
                    Some(after) => tokio::time::sleep(Duration::from_secs(after)).await,
                    None => std::future::pending().await,
                }
                Landing::Landed
            };
            let landing = watched(request, sent, limit).await;
            assert!(
                landing == want,
                "sent {sent_after:?}, ended {ended_after:?}"
            );
        }
    }

    fn failure(code: &str) -> ExecuteError {
        ExecuteError::Database {
            code: code.to_owned(),
            sqlstate: None,
            class: None,
            state: None,
            message: String::new(),
            detail: None,
            hint: None,
            position: None,
            unconfirmed: false,
            saved_nothing: false,
        }
    }

    #[test]
    fn a_kept_error_is_replaced_or_discarded_by_what_follows_it() {
        use Effect::{EndsBlock, EndsFailedBlock, InBlock, MayWrite, None as Reads, RollsBack};
        enum Op {
            Keep(Effect, &'static str),
            Pin,
            RolledBack,
            End(Effect, End),
        }
        use Op::{End as Ends, Keep, Pin, RolledBack};
        const READ: &str = "22012";
        const WRITE: &str = "23505";
        const LATER: &str = "23503";
        const REFUSED: &str = "25P02";
        let cases: Vec<(Vec<Op>, Option<&str>)> = vec![
            (vec![Keep(Reads, READ)], None),
            (vec![Keep(InBlock, READ)], Some(READ)),
            (vec![Keep(InBlock, READ), RolledBack], None),
            (vec![Keep(InBlock, READ), Pin, RolledBack], Some(READ)),
            (
                vec![Keep(InBlock, READ), Keep(MayWrite, WRITE)],
                Some(WRITE),
            ),
            (
                vec![Keep(InBlock, READ), Keep(EndsBlock, WRITE)],
                Some(WRITE),
            ),
            (
                vec![Keep(InBlock, READ), Pin, Keep(MayWrite, WRITE)],
                Some(WRITE),
            ),
            (
                vec![Keep(InBlock, READ), Keep(MayWrite, WRITE), RolledBack],
                Some(WRITE),
            ),
            (vec![Keep(InBlock, READ), Keep(InBlock, LATER)], Some(READ)),
            (
                vec![Keep(InBlock, READ), Keep(InBlock, LATER), RolledBack],
                None,
            ),
            (
                vec![Keep(InBlock, READ), Keep(RollsBack, LATER)],
                Some(READ),
            ),
            (
                vec![Keep(InBlock, READ), Keep(RollsBack, LATER), RolledBack],
                None,
            ),
            (
                vec![Keep(InBlock, READ), Keep(MayWrite, REFUSED)],
                Some(READ),
            ),
            (
                vec![Keep(InBlock, READ), Keep(MayWrite, REFUSED), RolledBack],
                Some(READ),
            ),
            (vec![Keep(MayWrite, REFUSED)], Some(REFUSED)),
            (
                vec![Keep(InBlock, READ), Ends(EndsFailedBlock, End::Ended)],
                Some(REFUSED),
            ),
            (
                vec![Keep(MayWrite, WRITE), Ends(EndsFailedBlock, End::Ended)],
                Some(REFUSED),
            ),
            (
                vec![Ends(EndsFailedBlock, End::Ended), RolledBack],
                Some(REFUSED),
            ),
            (
                vec![Keep(MayWrite, WRITE), Keep(EndsBlock, LATER)],
                Some(WRITE),
            ),
            (
                vec![Keep(MayWrite, WRITE), Keep(InBlock, READ), RolledBack],
                Some(WRITE),
            ),
            (vec![Keep(EndsBlock, WRITE), RolledBack], Some(WRITE)),
            (
                vec![Keep(RollsBack, WRITE), Keep(MayWrite, LATER)],
                Some(WRITE),
            ),
            (
                vec![Keep(InBlock, READ), Ends(MayWrite, End::Stopped)],
                None,
            ),
            (vec![Keep(InBlock, READ), Ends(MayWrite, End::Lost)], None),
            (
                vec![Keep(InBlock, READ), Pin, Ends(EndsBlock, End::Lost)],
                None,
            ),
            (
                vec![Keep(InBlock, READ), Ends(MayWrite, End::Ended)],
                Some(READ),
            ),
            (
                vec![Keep(InBlock, READ), Ends(InBlock, End::Lost)],
                Some(READ),
            ),
            (
                vec![Keep(InBlock, READ), Ends(RollsBack, End::Stopped)],
                Some(READ),
            ),
            (
                vec![Keep(InBlock, READ), Ends(RollsBack, End::Lost)],
                Some(READ),
            ),
            (vec![Keep(InBlock, READ), Ends(RollsBack, End::Ended)], None),
            (
                vec![Keep(MayWrite, WRITE), Ends(MayWrite, End::Lost)],
                Some(WRITE),
            ),
        ];
        for (i, (ops, want)) in cases.into_iter().enumerate() {
            let owed = SharedOwed::default();
            for op in ops {
                match op {
                    Keep(effect, code) => lock(&owed).keep(effect, failure(code), None),
                    Pin => lock(&owed).pin(),
                    RolledBack => lock(&owed).rolled_back(),
                    Ends(effect, end) => finished(&owed, effect, &end, None, None),
                }
            }
            let kept = take_unreported(&owed);
            let code = kept.as_ref().map(|e| {
                let ExecuteError::Database { code, .. } = e else {
                    panic!("case {i}: {e:?}");
                };
                code.as_str()
            });
            assert_eq!(code, want, "case {i}");
        }
    }

    #[test]
    fn a_kept_error_keeps_the_doubt_only_of_a_write_that_commits_as_it_goes() {
        const CALL: &str = "CALL p()";
        const INSERT: &str = "INSERT INTO t VALUES (1)";
        let doubt = |e: &ExecuteError| e.with_code(e.unsure_write(Engine::Postgres, CALL).unwrap());
        let unsure = |owed: &SharedOwed| lock(owed).unreported.take().and_then(|k| k.unsure);
        for (e, alone, want) in [
            (failure("P0001"), Some(CALL), Some(doubt(&failure("P0001")))),
            (failure("P0001"), None, None),
            (failure("23505"), Some(INSERT), None),
            (
                ExecuteError::Cancelled,
                Some(CALL),
                Some(doubt(&ExecuteError::Cancelled)),
            ),
            (ExecuteError::Timeout, Some(INSERT), None),
        ] {
            let owed = SharedOwed::default();
            let text = format!("{alone:?} {e}");
            lock(&owed).keep(Effect::MayWrite, e, alone);
            assert_eq!(unsure(&owed), want, "{text}");
        }

        // It outlives an earlier error that leaves none, and both are told.
        for (e, code) in [
            (failure("P0001"), "P0001"),
            (ExecuteError::Timeout, "57014"),
        ] {
            let want = format!(
                "an earlier statement failed: {}; {} ({code})",
                failure("23505"),
                e.unsure_write(Engine::Postgres, CALL).unwrap()
            );
            let owed = SharedOwed::default();
            lock(&owed).keep(Effect::MayWrite, failure("23505"), Some(INSERT));
            lock(&owed).keep(Effect::MayWrite, e, Some(CALL));
            let kept = lock(&owed).unreported.take().expect("an error is kept");
            assert_eq!(kept.error.to_string(), want);
            assert!(kept.error.write_unconfirmed(), "{want}");
            assert_eq!(kept.unsure, Some(want));
        }

        // The COMMIT of a transaction that failed later takes the kept error's place.
        let owed = SharedOwed::default();
        lock(&owed).keep(Effect::MayWrite, failure("P0001"), Some(CALL));
        finished(&owed, Effect::EndsFailedBlock, &End::Ended, None, None);
        let both = unsure(&owed).expect("the CALL stays in doubt");
        assert!(both.contains(&doubt(&failure("P0001"))), "{both}");
        assert!(both.ends_with(&commit_rolled_back().to_string()), "{both}");
    }

    /// A stream that never waits gives the runtime's timer no turn, so the read runs on a thread
    /// of its own and has to notice its bound itself.
    #[test]
    fn a_read_that_is_always_ready_stops_at_its_bound() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let read = runtime.block_on(async {
                let mut rows = futures_util::stream::repeat_with(|| Ok(()));
                let until = Instant::now() + Duration::from_millis(100);
                read_out(&mut rows, until, |_| ControlFlow::Continue(())).await
            });
            let _ = tx.send(read);
        });
        let read = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the read never returned");
        assert!(matches!(read, Read::TimedOut));
    }

    #[tokio::test]
    async fn a_read_whose_bound_has_passed_still_takes_a_reply_that_is_ready() {
        let reply = Err::<(), _>(tokio_postgres::Error::__private_api_timeout());
        let mut rows = futures_util::stream::iter([reply]);
        let read = read_out(&mut rows, Instant::now(), |_| ControlFlow::Break(())).await;
        assert!(matches!(read, Read::Broke));
    }

    /// Reads `rows` as a stopped result whose cancel takes `reach`; answers how the read ended
    /// and after how long. Run it with the clock paused.
    async fn stopped_read<S>(mut rows: S, left: Duration, reach: Duration) -> (Read, Duration)
    where
        S: Stream<Item = Result<(), tokio_postgres::Error>> + Unpin,
    {
        let (started, mut left) = (Instant::now(), left);
        let mut clock = Clock::start(&mut left);
        let spent = tokio::time::sleep(reach);
        let read = read_stopped(&mut rows, &mut clock, spent, |_| ControlFlow::Break(())).await;
        (read, started.elapsed())
    }

    const WHOLE_WAIT: Duration = Duration::from_secs(17);

    /// `count` items, one a second.
    fn an_item_a_second(count: usize) -> impl Stream<Item = Result<(), tokio_postgres::Error>> {
        futures_util::stream::repeat_with(|| Ok(()))
            .take(count)
            .then(|item| async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                item
            })
    }

    /// Whether `took` is `secs` seconds, give or take the timer's rounding of each tick.
    fn about(took: Duration, secs: f64) -> bool {
        (took.as_secs_f64() - secs).abs() < 0.1
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_result_that_never_goes_quiet_is_given_up_at_the_bound() {
        let rows = std::pin::pin!(an_item_a_second(100));
        let (read, took) = stopped_read(rows, WHOLE_WAIT, Duration::ZERO).await;
        assert!(matches!(read, Read::TimedOut));
        assert!(about(took, 15.0), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_result_that_stays_silent_is_given_up_after_the_quiet_time() {
        let rows = futures_util::stream::pending();
        let (read, took) = stopped_read(rows, WHOLE_WAIT, Duration::ZERO).await;
        assert!(matches!(read, Read::TimedOut));
        assert!(about(took, 2.0), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn silence_counts_only_once_the_cancel_is_done() {
        let rows = futures_util::stream::pending();
        let (read, took) = stopped_read(rows, WHOLE_WAIT, Duration::from_millis(1500)).await;
        assert!(matches!(read, Read::TimedOut));
        assert!(about(took, 3.5), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_result_that_ends_while_items_arrive_is_read_to_its_end() {
        let rows = std::pin::pin!(an_item_a_second(5));
        let (read, took) = stopped_read(rows, WHOLE_WAIT, Duration::ZERO).await;
        assert!(matches!(read, Read::Ended));
        assert!(about(took, 5.0), "{took:?}");
    }

    /// An item that turns up only on the second look after the silence is over, as it does when
    /// the whole runtime stalled and the connection has yet to hand it on.
    #[tokio::test(start_paused = true)]
    async fn a_late_item_is_looked_for_once_more_before_the_server_counts_as_silent() {
        let (started, mut looks) = (Instant::now(), 0);
        let rows = futures_util::stream::poll_fn(|_| {
            if started.elapsed() < Duration::from_millis(1900) {
                return Poll::Pending;
            }
            looks += 1;
            match looks {
                2 => Poll::Ready(Some(Ok(()))),
                _ => Poll::Pending,
            }
        });
        let (read, took) = stopped_read(rows, WHOLE_WAIT, Duration::ZERO).await;
        assert!(matches!(read, Read::TimedOut));
        assert!(about(took, 4.0), "{took:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stopped_read_with_no_time_left_still_takes_a_reply_that_is_ready() {
        for reach in [Duration::ZERO, Duration::from_secs(1)] {
            let reply = Err(tokio_postgres::Error::__private_api_timeout());
            let rows = futures_util::stream::iter([reply]);
            let (read, _) = stopped_read(rows, Duration::ZERO, reach).await;
            assert!(matches!(read, Read::Broke), "{reach:?}");
        }
    }

    fn pg_with_ca(dir: &std::path::Path) -> crate::Workspace {
        std::fs::write(
            dir.join("dbento.toml"),
            "dbento = 1\n[connections.p]\nengine = \"postgres\"\nhost = \"db.example\"\ndatabase = \"d\"\nuser = \"u\"\ntls_ca = \"ca.pem\"\n",
        )
        .unwrap();
        crate::Workspace::open(dir).unwrap()
    }

    #[test]
    fn the_rustls_config_uses_the_ca_bytes_not_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws = pg_with_ca(dir.path());
        let conn = ws.declared("p").unwrap();
        std::fs::write(
            dir.path().join("ca.pem"),
            dbento_testkit::named_tls(&["db.example"]).ca_pem,
        )
        .unwrap();
        let ca = crate::read_ca(conn).unwrap();
        std::fs::write(dir.path().join("ca.pem"), "swapped").unwrap();
        assert!(rustls_config(conn, ca.as_ref(), None).is_ok());
        let e = rustls_config(conn, None, None).err().unwrap().to_string();
        assert!(e.contains("tls_ca"), "{e}");
    }

    #[test]
    fn setting_values_escape_whitespace_and_backslashes() {
        let mut s = BTreeMap::new();
        s.insert("search_path".to_owned(), "app, public".to_owned());
        s.insert("dbento.tag".to_owned(), "a\\b\tc".to_owned());
        assert_eq!(
            startup_options(&s, Some(Duration::from_millis(1500))),
            "-c client_encoding=UTF8 -c bytea_output=hex -c application_name=dbento -c dbento.tag=a\\\\b\\\tc -c search_path=app,\\ public -c statement_timeout=1500"
        );
    }

    #[test]
    fn a_sub_millisecond_timeout_rounds_up_instead_of_disabling() {
        assert!(
            startup_options(&BTreeMap::new(), Some(Duration::from_micros(10)))
                .ends_with(" -c statement_timeout=1")
        );
        assert!(!startup_options(&BTreeMap::new(), None).contains("statement_timeout"));
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_directory_host_becomes_a_unix_socket() {
        use tokio_postgres::config::Host;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), "dbento = 1\n[connections.s]\nengine = \"postgres\"\nhost = \"/run/postgresql\"\nport = 5433\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n").unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        let config = pg_config(ws.declared("s").unwrap(), None, None);
        assert_eq!(config.get_hosts(), &[Host::Unix("/run/postgresql".into())]);
        assert_eq!(config.get_ports(), &[5433]);
        assert_eq!(
            config.get_options(),
            Some(startup_options(&BTreeMap::new(), None).as_str())
        );
    }

    #[test]
    fn type_names_qualify_non_catalog_types_and_mark_arrays() {
        let citext = Type::new("citext".into(), 16386, Kind::Simple, "public".into());
        let citexts = Type::new(
            "_citext".into(),
            16391,
            Kind::Array(citext.clone()),
            "public".into(),
        );
        assert_eq!(type_name(&Type::TIMESTAMPTZ), "timestamptz");
        assert_eq!(type_name(&Type::INT4_ARRAY), "int4[]");
        assert_eq!(type_name(&citext), "public.citext");
        assert_eq!(type_name(&citexts), "public.citext[]");
    }

    #[test]
    fn a_result_shape_that_changed_since_prepare_keeps_names_and_drops_types() {
        let typed = column_infos(&["a", "b"], &[Type::INT4, Type::TEXT]);
        assert_eq!(
            (
                typed[1].name(),
                typed[1].type_name(),
                typed[1].pg_type_oid()
            ),
            ("b", "text", Some(25))
        );
        let untyped = column_infos(&["a", "b", "c"], &[Type::INT4, Type::TEXT]);
        let got: Vec<_> = untyped
            .iter()
            .map(|c| (c.name(), c.type_name(), c.pg_type_oid()))
            .collect();
        assert_eq!(got, vec![("a", "", None), ("b", "", None), ("c", "", None)]);
    }

    #[test]
    fn a_childs_encrypted_key_hint_names_the_parent() {
        let dir = tempfile::tempdir().unwrap();
        // The certificate is never verified before the key is read, so any PEM body will do.
        std::fs::write(
            dir.path().join("c.crt"),
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("c.key"),
            "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.locked]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\ntls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\ndatabases = [\"app\"]\n",
        )
        .unwrap();
        let ws = crate::Workspace::open(dir.path()).unwrap();
        let child = ws.connection("locked/app").unwrap();
        let says = client_auth(&child, None).err().unwrap().to_string();
        assert!(
            says.contains("dbento secret set --tls-key locked`"),
            "{says}"
        );
        assert!(says.contains("DBENTO_KEY_PASSPHRASE_LOCKED"), "{says}");
        assert!(!says.contains("locked/app"), "{says}");
    }

    /// A `verify` connection in a fresh workspace whose TLS files hold `ca`, `cert` and `key`.
    fn tls_files(ca: &str, cert: &str, key: &str) -> (tempfile::TempDir, ConnectionConfig) {
        let dir = tempfile::tempdir().unwrap();
        for (name, body) in [("ca.pem", ca), ("c.crt", cert), ("c.key", key)] {
            std::fs::write(dir.path().join(name), body).unwrap();
        }
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.p]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\ntls = \"verify\"\ntls_ca = \"ca.pem\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n",
        )
        .unwrap();
        let conn = crate::Workspace::open(dir.path())
            .unwrap()
            .connection("p")
            .unwrap()
            .into_owned();
        (dir, conn)
    }

    /// Asserts `e` is a `TlsFile` error for `setting` at `file` whose reason names no path.
    fn assert_tls_file(e: ConnectError, setting: crate::TlsSetting, file: &str) {
        let ConnectError::TlsFile {
            setting: got,
            path,
            reason,
            ..
        } = e
        else {
            panic!("not TlsFile: {e:?}");
        };
        assert_eq!(got, setting);
        assert!(path.ends_with(file), "{}", path.display());
        assert!(!reason.contains(file) && !reason.contains('/'), "{reason}");
    }

    const PEM_CERT: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    #[test]
    fn an_empty_ca_file_is_a_tls_file_error_for_tls_ca() {
        let (_dir, conn) = tls_files("", PEM_CERT, "");
        let ca = crate::ca::read_ca(&conn).unwrap();
        let e = ca_certificates(&conn, ca.as_ref()).unwrap_err();
        assert_tls_file(e, crate::TlsSetting::Ca, "ca.pem");
    }

    #[test]
    fn a_malformed_ca_file_is_a_tls_file_error_for_tls_ca() {
        let (_dir, conn) = tls_files("-----BEGIN CERTIFICATE-----\n!!\n", PEM_CERT, "");
        let ca = crate::ca::read_ca(&conn).unwrap();
        let e = ca_certificates(&conn, ca.as_ref()).unwrap_err();
        assert_tls_file(e, crate::TlsSetting::Ca, "ca.pem");
    }

    #[test]
    fn an_empty_client_certificate_is_a_tls_file_error_for_tls_cert() {
        let (_dir, conn) = tls_files("", "", "");
        let e = client_auth(&conn, None).unwrap_err();
        assert_tls_file(e, crate::TlsSetting::Cert, "c.crt");
    }

    #[test]
    fn an_unreadable_client_key_is_a_tls_file_error_for_tls_key() {
        let (_dir, conn) = tls_files("", PEM_CERT, "not a key");
        let e = client_auth(&conn, None).unwrap_err();
        assert_tls_file(e, crate::TlsSetting::Key, "c.key");
    }
}
