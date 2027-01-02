//! The public session API: connect, run scripts statement by statement, stream results.
//!
//! Public types are thin wrappers that dispatch over a crate-internal enum with one variant
//! per engine; each engine implements [`Driver`].

pub(crate) mod withheld;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use crate::ai_access::AiAccessError;
#[cfg(feature = "s3")]
use crate::aws::AwsCancel;
use crate::capacity::CapacityUnits;
#[cfg(feature = "duckdb")]
use crate::duckdb::{DuckCancel, DuckDriver};
#[cfg(feature = "dynamodb")]
use crate::dynamo::{driver::DynamoSession, stream::DynamoCancel};
use crate::explain::{ExplainMode, ExplainOutput, ExplainRequest};
use crate::export::{Availability, ExportError, ExportRefusal, whole_result_export};
use crate::fkeys::{FkDirection, ForeignKey, pg_foreign_keys, sort_keys, sqlite_foreign_keys};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
#[cfg(feature = "libsql")]
use crate::libsql::driver::{LibsqlCancel, LibsqlDriver};
use crate::message::{GroupInfo, MessageError, MessagePage, MessageRead, Position, SourceRef};
#[cfg(feature = "mongodb")]
use crate::mongo::driver::{MongoCancel, MongoDriver};
use crate::mssql::{MssqlCancel, MssqlDriver};
use crate::mysql::{MysqlCancel, MysqlDriver};
use crate::objects::{
    Definition, DefinitionError, ObjectRef, RelationObjects, SchemaObjects, pg_definition,
    pg_relation_objects, pg_schema_objects, sqlite_definition, sqlite_relation_objects,
};
use crate::postgres::{PgCancel, PgDriver};
use crate::proxy_route::ProxyRoute;
use crate::reached::SessionReached;
use crate::redis::browse::{KeyBrowseError, KeyPage, KeyRead, KeyScan, KeyValuePage};
use crate::redis::catalog::CommandDoc;
#[cfg(feature = "redis")]
use crate::redis::driver::{NO_TABLES, RedisCancel, RedisSession};
use crate::rowedit::{
    EditTarget, EditValue, Param, PrintCheck, PrintSettings, SortValue, mysql_edit_target,
    pg_edit_target, sqlite_edit_target,
};
#[cfg(feature = "s3")]
use crate::s3::driver::{NO_TABLES as S3_NO_TABLES, S3Session};
use crate::s3::{
    DownloadError, DownloadOptions, DownloadReport, ObjectBrowseError, ObjectChunk, ObjectKey,
    ObjectList, ObjectMeta, ObjectPage, ObjectRead,
};
use crate::sqlite::{SqliteCancel, SqliteDriver};
use crate::ssh::{Dialer, HostKey, HostKeyProblem, SshEnv, SshLink, resolved, tunnel_target};
#[cfg(feature = "surrealdb")]
use crate::surreal::{cancel::SurrealCancel, driver::SurrealDriver};
use crate::txn::{TxnError, TxnState};
use crate::unconfirmed::Unconfirmed;
use crate::value::{ColumnInfo, ResultBatch};
use crate::workspace::{AiConfig, ConnectionConfig, Engine, ProxyConfig, Workspace};
use crate::{CaPem, Secret, SshLinks, SshPrompter, SshSecrets};

/// Per-session overrides of the connection's configuration.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct SessionOptions {
    /// Run the session read-only even when the connection allows writes.
    pub force_read_only: bool,
    /// Overrides the connection's `statement_timeout`.
    pub statement_timeout: Option<Duration>,
    /// Decrypts an encrypted `tls_key`; see [`crate::resolve_key_passphrase`].
    pub key_passphrase: Option<Secret>,
    /// The `tls_ca` bytes from the same read that released the password ([`crate::release_secret`],
    /// [`crate::AiSecrets::ca`]), or from [`crate::read_ca`] for a typed or absent password.
    /// Required exactly when the connection sets `tls_ca`.
    pub ca: Option<CaPem>,
    /// The SSH password and key passphrase; see [`crate::resolve_ssh_secrets`].
    pub ssh_secrets: SshSecrets,
    /// The proxy password, used only when the connection's proxy names a user; see
    /// [`crate::proxy_secret_for`].
    pub proxy_secret: Option<Secret>,
    /// Where SSH settings, known hosts and the agent are read from; `None` is the running
    /// user's, see [`SshEnv::from_env`].
    pub ssh_env: Option<SshEnv>,
    /// Asks a person when an SSH server's keyboard-interactive login needs typed answers;
    /// `None` refuses such a login with [`ConnectError::SshPromptUnavailable`].
    pub ssh_prompter: Option<SshPrompter>,
    /// Shares one signed-in SSH link among sessions with the same tunnel and secret owner;
    /// `None` opens a link of the session's own.
    pub ssh_links: Option<SshLinks>,
    /// The session runs only SQL that Dbento generated, so a read-only DuckDB session may share
    /// the instance of a writable one. Each script statement then runs in a read-only
    /// transaction, and one that calls a function known to change settings, through a view too,
    /// is refused, as is a secure view, which hides what it runs. Catalog reads, whose SQL is
    /// fixed, get neither the transaction nor the check. Files are not held. Other engines
    /// ignore it.
    pub trusted_sql: bool,
    /// The session opens a database file handed in from outside any workspace, so SQLite
    /// distrusts its schema: `trusted_schema` off and defensive mode on. Other engines ignore it.
    pub untrusted_file: bool,
    /// Marks the session as the AI's; `None` (the default) is the user's own session.
    pub ai: Option<AiLogin>,
    /// A test seam: the one nameserver a MongoDB `mongodb+srv` uri is resolved against.
    #[doc(hidden)]
    pub mongo_dns: Option<std::net::SocketAddr>,
    /// A test seam: shorter bounds for a SQLite, DuckDB, SurrealDB, MongoDB, libSQL or Postgres
    /// session.
    #[doc(hidden)]
    pub bounds: TestBounds,
}

/// Marks a session as the AI's: on a connection with an `ai` table, connect logs in as `ai.user`
/// (Postgres, MySQL), logs in with the main secret and impersonates `ai.user` (SQL Server), or
/// installs the authorizer (SQLite), then runs [`crate::verify_ai_access`].
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct AiLogin {
    secret: Option<Secret>,
}

impl AiLogin {
    /// An AI identity with the AI login's password, if the connection's `ai.user` needs one;
    /// SQL Server never reads it.
    pub fn new(secret: Option<Secret>) -> AiLogin {
        AiLogin { secret }
    }
}

/// Bounds that tests cannot wait out (SQLite, DuckDB's, MongoDB's and Postgres's drain,
/// SurrealDB, libSQL), and DuckDB's switch for its transaction probe; `None` keeps the real bound.
#[doc(hidden)]
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct TestBounds {
    /// On a parked fenced result.
    pub park: Option<Duration>,
    /// On a drain, in place of `DRAIN_CAP`.
    pub drain: Option<Duration>,
    /// On a SQLite busy wait, in place of its default budget.
    pub busy: Option<Duration>,
    /// On one RPC call.
    pub call: Option<Duration>,
    /// On the wait for a Postgres cancel once its statement has ended.
    pub cancel: Option<Duration>,
    /// On how long a sent Postgres cancel is watched before its end counts as unknown.
    pub cancel_watch: Option<Duration>,
    /// Switches DuckDB's transaction-state probe off, so its cost can be measured.
    pub no_txn_probe: bool,
}

/// What to do with the rest of a result once a row or byte bound is reached.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnTruncate {
    /// Discard the remaining rows and keep the session. DuckDB reads the queries named under
    /// [`Close`](Self::Close) to their end first.
    #[default]
    Drain,
    /// Close the session at once, stopping the statement where the engine can; later statements
    /// return [`ExecuteError::SessionClosed`], or [`ExecuteError::SessionEnded`] on Redis. A cut
    /// statement that may have saved changes can still finish on the server: on MySQL, Postgres and
    /// libSQL the next statement, settle or close returns [`ExecuteError::WriteUnconfirmed`]
    /// instead, and other engines may not warn. On libSQL one cut inside a transaction it does not
    /// end is surely undone, so they return [`ExecuteError::SessionEnded`] naming the rollback.
    /// DuckDB first reads a query over a write in its WITH to its end, which saves it, and in an
    /// open transaction also one that calls `nextval` or `setval`: a moved sequence is a change,
    /// and ending it early would undo the transaction. On an endless source both run until a stop,
    /// the timeout or the drain cap. SurrealDB closes only for a read and drains a write.
    Close,
    /// Keep the statement open at a row cut; see [`ResultStream::extend`]. A byte cut drains.
    /// On DuckDB giving up a query that `Close` reads to its end there drains it as well.
    Park,
}

/// Why [`ResultStream::extend`] failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ExtendError {
    /// The stream is not parked at its row cap.
    #[error("the result is not parked at its row limit")]
    NotParked,
    /// The session's connection is gone.
    #[error("the session is closed")]
    SessionClosed,
    /// A cut-short statement was still running past the drain cap, so it was stopped and its
    /// connection dropped; the session is closed. A transactional write is rolled back; a
    /// non-transactional one (such as MySQL MyISAM) may keep what it wrote before the stop.
    #[error(
        "the statement was still running when the row limit was hit, \
         so it was stopped and any writes it made were rolled back"
    )]
    StoppedAtDrainCap,
}

/// Limits applied to one statement's result.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    /// Stop collecting after this many rows; `None` collects everything.
    pub max_rows: Option<u64>,
    /// Stop once the rows delivered hold at least this many bytes of cell data and another
    /// row exists; `None` collects everything. NULL counts 0, text and bytes their length.
    pub max_bytes: Option<u64>,
    /// What happens to the rest of a truncated result.
    pub on_truncate: OnTruncate,
}

/// How a statement ended.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// Rows delivered.
    pub rows: u64,
    /// Whether more rows existed than were delivered.
    pub truncated: bool,
    /// Rows changed, for a statement that returned no columns; `None` otherwise. Redis: also set
    /// beside the `value` row of a write's integer reply.
    pub rows_affected: Option<u64>,
    /// Which bound cut the result; `Some` exactly when `truncated`.
    pub truncated_by: Option<TruncatedBy>,
    /// Result sets after the first that have columns, counted only for a result read to its
    /// end; always 0 on Postgres and SQLite.
    pub extra_results: u32,
    /// The statement's changes did not persist: a transaction was rolled back around it.
    /// False on every engine but SurrealDB.
    pub rolled_back: bool,
    /// Capacity units the statement consumed over the pages fetched so far; `None` on every
    /// engine but DynamoDB.
    pub consumed_capacity: Option<CapacityUnits>,
}

impl Outcome {
    /// A result read to its end with `rows` rows, nothing cut and nothing changed, as a
    /// shell that read its rows outside a statement stream reports it.
    pub fn complete(rows: u64) -> Self {
        Outcome {
            rows,
            truncated: false,
            rows_affected: None,
            truncated_by: None,
            extra_results: 0,
            rolled_back: false,
            consumed_capacity: None,
        }
    }
}

/// The bound that cut a result short.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TruncatedBy {
    /// `Limits::max_rows` was reached.
    Rows,
    /// `Limits::max_bytes` was reached.
    Bytes,
}

impl Limits {
    /// The bound that stops the next row, given the rows delivered and their cell bytes.
    /// The row bound is checked first, so a tie is `Rows`.
    pub(crate) fn cut(&self, delivered: u64, bytes: u64) -> Option<TruncatedBy> {
        if self.max_rows == Some(delivered) {
            Some(TruncatedBy::Rows)
        } else if self.max_bytes.is_some_and(|b| bytes >= b) {
            Some(TruncatedBy::Bytes)
        } else {
            None
        }
    }
}

/// Whether a statement writes, as far as the engine's parser can tell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    /// The statement only reads.
    No,
    /// The statement may write.
    Yes,
    /// The parser could not handle the statement.
    Unknown,
}

/// A statement that may touch every row of a table or removes an object.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unguarded {
    /// `UPDATE` without `WHERE`.
    UpdateWithoutWhere,
    /// `DELETE` without `WHERE`.
    DeleteWithoutWhere,
    /// A `DROP` of any object.
    Drop,
    /// `TRUNCATE`.
    Truncate,
    /// `updateMany`, or a `bulkWrite` update of many documents, with an empty filter.
    UpdateAllDocuments,
    /// `deleteMany`, or a `bulkWrite` delete of many documents, with an empty filter.
    DeleteAllDocuments,
    /// `FLUSHDB` or `FLUSHALL`.
    FlushKeys,
    /// A `MERGE` with a branch that updates or deletes whatever rows the target holds.
    MergeWithoutCondition,
}

impl Unguarded {
    /// The short name every shell shows for the kind, such as "UPDATE without WHERE".
    pub fn label(self) -> &'static str {
        match self {
            Self::UpdateWithoutWhere => "UPDATE without WHERE",
            Self::DeleteWithoutWhere => "DELETE without WHERE",
            Self::Drop => "DROP",
            Self::Truncate => "TRUNCATE",
            Self::UpdateAllDocuments => "updateMany with an empty filter",
            Self::DeleteAllDocuments => "deleteMany with an empty filter",
            Self::FlushKeys => "FLUSHDB or FLUSHALL",
            Self::MergeWithoutCondition => "MERGE without a condition",
        }
    }
}

/// What a statement does, known before it runs.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Classification {
    /// Whether the statement writes.
    pub writes: Writes,
    /// Every unguarded change in the statement, in the order found.
    pub unguarded: Vec<Unguarded>,
    /// The statement begins, ends or changes a transaction or savepoint.
    pub transaction_control: bool,
    /// The server's ACL categories for the command, such as `@dangerous`; empty on other engines.
    pub categories: Vec<String>,
    /// MySQL and MariaDB commit any open transaction before running the statement. Set only
    /// by the MySQL classifier; false on every other engine.
    pub implicit_commit: bool,
    /// Every statement only controls the transaction or sets a session setting, so it changes
    /// no data and no schema; false whenever the classifier cannot tell.
    pub session_only: bool,
}

pub use dbento_workspace::{Capabilities, QueryLanguage, ReadOnlyEnforcement};

/// Which server of a family a session talks to.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// PostgreSQL.
    Postgres,
    /// Oracle MySQL.
    Mysql,
    /// MariaDB.
    Mariadb,
    /// Microsoft SQL Server.
    SqlServer,
    /// MongoDB.
    MongoDb,
    /// SurrealDB.
    SurrealDb,
    /// Redis OSS.
    Redis,
    /// Valkey.
    Valkey,
    /// Amazon DynamoDB.
    DynamoDb,
}

/// The server a session is connected to, as its handshake reported it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerInfo {
    /// The server family member.
    pub flavor: Flavor,
    /// Major, minor and patch version.
    pub version: (u16, u16, u16),
}

/// The connection setting that names a TLS file, as [`ConnectError::TlsFile`] reports it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsSetting {
    /// `tls_ca`: the CA certificates to trust.
    Ca,
    /// `tls_cert`: the client certificate chain.
    Cert,
    /// `tls_key`: the client private key.
    Key,
    /// MongoDB's `tlsCAFile` in `uri`.
    MongoCaFile,
    /// MongoDB's `tlsCertificateKeyFile` in `uri`.
    MongoCertKeyFile,
}

impl std::fmt::Display for TlsSetting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TlsSetting::Ca => "tls_ca",
            TlsSetting::Cert => "tls_cert",
            TlsSetting::Key => "tls_key",
            TlsSetting::MongoCaFile => "tlsCAFile in uri",
            TlsSetting::MongoCertKeyFile => "tlsCertificateKeyFile in uri",
        })
    }
}

/// Why a connect failed, as far as a code or a type told. It holds no text, so it can be named
/// where a server's or a driver's words are withheld.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectReason {
    /// Nothing more is known.
    #[default]
    Other,
    /// No answer came in time.
    TimedOut {
        /// How long Dbento waited.
        after: Duration,
    },
    /// The host name could not be looked up: it is unknown, or no name server answered.
    HostNotFound,
    /// Nothing accepts connections at the address.
    NothingListens,
    /// The server refused the user or the password.
    LoginRefused,
    /// The server has no such database.
    NoDatabase,
    /// The server could not open the database, and does not say why.
    DatabaseNotOpened,
    /// The server, the database or the login has all the connections it may have.
    TooManyConnections,
    /// The SSH settings could not be read.
    SshSettings,
}

/// Why [`connect`] failed.
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum ConnectError {
    /// The SQLite or DuckDB database file is missing; it is never created.
    #[error("database file {} does not exist", path.display())]
    NotFound {
        /// The missing file.
        path: PathBuf,
    },
    /// The engine refused to open the database.
    #[error("cannot open the database: {message}")]
    Open {
        /// The engine's message.
        message: String,
        /// Why, as far as a code or a type told.
        cause: ConnectReason,
    },
    /// Nothing accepted the connection at the server's address: the server is down or
    /// listens elsewhere. It reads as `Open` does, so only the variant tells them apart.
    #[error("cannot open the database: {message}")]
    Refused {
        /// `host:port` as configured, with the engine's default port when none is set.
        address: String,
        /// The target and the driver's error, as `Open` words it.
        message: String,
    },
    /// TLS could not be set up or the server's certificate failed verification.
    #[error("TLS with {host} failed: {message}")]
    Tls {
        /// The host as configured.
        host: String,
        /// What failed.
        message: String,
    },
    /// A TLS file the connection names could not be used. The path is kept apart from the
    /// reason so a caller that must not reveal local paths can word it without one.
    #[error("TLS with {host} failed: {setting} file {}: {reason}", path.display())]
    TlsFile {
        /// The host as configured.
        host: String,
        /// The setting that names the file.
        setting: TlsSetting,
        /// The file as resolved for this connect.
        path: PathBuf,
        /// What is wrong with it; never contains the path.
        reason: String,
    },
    /// The effective statement timeout is zero or longer than Postgres accepts.
    #[error(
        "statement timeout {} must be above zero and at most 2147483647ms",
        crate::workspace::format_duration(*timeout)
    )]
    InvalidTimeout {
        /// The rejected timeout.
        timeout: Duration,
    },
    /// The connection uses something this build cannot do yet.
    #[error("unsupported: {reason}")]
    Unsupported {
        /// What is unsupported.
        reason: String,
    },
    /// A field holds what looks like a login where no login can work, so nothing was dialled.
    #[error(
        "not connected: `{field}` looks like it holds a login. Keep only the address there; a password belongs in the keychain, never in dbento.toml."
    )]
    LoginInField {
        /// The field's key in `dbento.toml`, never its value.
        field: &'static str,
    },
    /// The SSH server could not be reached or the SSH handshake failed.
    #[error("cannot reach the SSH server {address}: {message}")]
    SshConnect {
        /// The SSH server's `host:port`, never the database's.
        address: String,
        /// What failed.
        message: String,
        /// Why, as far as a code or a type told.
        cause: ConnectReason,
    },
    /// The SSH server refused the login, or nothing was there to log in with.
    #[error("SSH login failed: {message}")]
    SshAuth {
        /// What was tried and what to set.
        message: String,
        /// The jump host's place on the route as (n, of m); `None` for the SSH server.
        hop: Option<(usize, usize)>,
        /// The `dbento secret set` flags of the secrets that would help.
        missing: Vec<&'static str>,
    },
    /// The connection's SSH settings use something Dbento cannot honour yet.
    #[error("SSH: {message}")]
    SshUnsupported {
        /// What is unsupported.
        message: String,
    },
    /// No known_hosts file knows the SSH server; its key can be trusted once checked.
    #[error(
        "the SSH host key of {host}:{port}{} is not trusted yet ({})",
        route(key.via()),
        key.fingerprint()
    )]
    SshHostKeyUnknown {
        /// The SSH host as resolved.
        host: String,
        /// The SSH port.
        port: u16,
        /// The key the server presented.
        key: HostKey,
    },
    /// A known_hosts line refuses the SSH server's key.
    #[error("{}", host_key_refusal(host, *port, fingerprint, file, *line, *problem))]
    SshHostKeyChanged {
        /// The SSH host as resolved.
        host: String,
        /// The SSH port.
        port: u16,
        /// The presented key's SHA-256 fingerprint.
        fingerprint: String,
        /// The known_hosts file holding the refusing line.
        file: PathBuf,
        /// The refusing line's number, from 1.
        line: usize,
        /// Why the key is refused.
        problem: HostKeyProblem,
    },
    /// The SSH server would not open a channel to the database.
    #[error("{message}")]
    SshTunnel {
        /// The target as the SSH server resolves it, and why it refused.
        message: String,
    },
    /// The SSH server asked keyboard-interactive questions that only a person can answer,
    /// and this session has no way to ask one.
    #[error(
        "SSH login to {login}{} needs typed answers (keyboard-interactive) and nothing here can ask for them",
        place(*hop)
    )]
    SshPromptUnavailable {
        /// The SSH login, as `user@host:port`.
        login: String,
        /// The jump host's place on the route as (n, of m); `None` for the SSH server.
        hop: Option<(usize, usize)>,
        /// The sign-in steps tried before the questions, joined with `; `.
        tried: String,
    },
    /// The proxy could not be reached, timed out, or would not open the way to the database.
    #[error("cannot reach the database through the proxy {address}: {message}")]
    ProxyConnect {
        /// The proxy's `host:port`, never the database's.
        address: String,
        /// What failed, in Dbento's words; nothing the proxy sent is quoted.
        message: String,
        /// Why, as far as a code or a type told.
        cause: ConnectReason,
    },
    /// The proxy refused the login, or wants one and none is configured.
    #[error("the proxy {address} refused the login, or wants one and no proxy password is set")]
    ProxyAuth {
        /// The proxy's `host:port`.
        address: String,
    },
    /// The person cancelled the SSH server's keyboard-interactive questions.
    #[error("SSH login to {login}{} was cancelled at the server's prompt", place(*hop))]
    SshPromptCancelled {
        /// The SSH login, as `user@host:port`.
        login: String,
        /// The jump host's place on the route as (n, of m); `None` for the SSH server.
        hop: Option<(usize, usize)>,
    },
    /// Nobody answered the SSH server's keyboard-interactive questions in time.
    #[error("SSH login to {login}{} timed out at the server's prompt", place(*hop))]
    SshPromptTimedOut {
        /// The SSH login, as `user@host:port`.
        login: String,
        /// The jump host's place on the route as (n, of m); `None` for the SSH server.
        hop: Option<(usize, usize)>,
    },
    /// An AI session was refused: the engine does not deny every read of a hidden column.
    #[error("{error}")]
    AiAccess {
        /// What the check found.
        error: AiAccessError,
    },
}

impl ConnectError {
    /// `Open` with a cause nobody knows.
    pub(crate) fn open(message: impl Into<String>) -> ConnectError {
        ConnectError::Open {
            message: message.into(),
            cause: ConnectReason::Other,
        }
    }
}

/// A jump host's place on the route as ` (jump host n of m)`; empty for the SSH server.
fn place(hop: Option<(usize, usize)>) -> String {
    hop.map(|(n, m)| format!(" (jump host {n} of {m})"))
        .unwrap_or_default()
}

/// The jump hosts a host key was reached through, as ` (reached through a, b)`; empty when
/// the server was dialled directly.
fn route(via: &[String]) -> String {
    if via.is_empty() {
        return String::new();
    }
    format!(" (reached through {})", via.join(", "))
}

/// How a refused SSH host key reads, by the rule that refused it.
fn host_key_refusal(
    host: &str,
    port: u16,
    fingerprint: &str,
    file: &Path,
    line: usize,
    problem: HostKeyProblem,
) -> String {
    let file = file.display();
    let head = format!("the SSH host key of {host}:{port} ({fingerprint})");
    let ca = format!("{head} has a certificate from the CA at line {line} of {file}");
    match problem {
        HostKeyProblem::Changed => format!("{head} differs from line {line} of {file}; refusing"),
        HostKeyProblem::Revoked => format!("{head} is revoked at line {line} of {file}; refusing"),
        HostKeyProblem::Unreadable => {
            format!("{head} cannot be checked: line {line} of {file} cannot be read; refusing")
        }
        HostKeyProblem::RevokedCa => {
            format!("{head} is signed by a CA revoked at line {line} of {file}; refusing")
        }
        HostKeyProblem::CertUntrustedCa => format!(
            "{head} has a certificate that the CA at line {line} of {file} did not sign; refusing"
        ),
        HostKeyProblem::CertExpired => format!("{ca}, but it has expired; refusing"),
        HostKeyProblem::CertNotYetValid => {
            format!("{ca}, but it is not valid yet (check this computer's clock); refusing")
        }
        HostKeyProblem::CertWrongPrincipal => {
            format!("{ca}, but it is not issued for {host}; refusing")
        }
        HostKeyProblem::CertNotHost => {
            format!("{ca}, but it is a user certificate, not a host certificate; refusing")
        }
        HostKeyProblem::CertUnknownOption => {
            format!("{ca} with a critical option Dbento does not know; refusing")
        }
        HostKeyProblem::CertSha1Signature => {
            format!("{ca} signed with ssh-rsa (SHA-1), which OpenSSH no longer accepts; refusing")
        }
    }
}

/// The cause that the kind or the OS code of `e` names. Its text is never read.
pub(crate) fn io_cause(e: &std::io::Error) -> ConnectReason {
    if e.kind() == std::io::ErrorKind::ConnectionRefused {
        ConnectReason::NothingListens
    } else if lookup_failed(e) {
        ConnectReason::HostNotFound
    } else {
        ConnectReason::Other
    }
}

/// Whether `e` is a failed name lookup. The standard library has no public kind for one: it comes
/// without an OS code, and with the kind that a code unknown to it gets.
#[cfg(not(windows))]
fn lookup_failed(e: &std::io::Error) -> bool {
    let unknown = std::io::Error::from_raw_os_error(i32::MAX).kind();
    e.raw_os_error().is_none() && e.kind() == unknown
}

/// Whether `e` is a failed name lookup: WSAHOST_NOT_FOUND, WSATRY_AGAIN, WSANO_RECOVERY or
/// WSANO_DATA.
#[cfg(windows)]
fn lookup_failed(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(11001..=11004))
}

/// The first cause an I/O error in `e`'s chain of sources names.
pub(crate) fn dial_cause(e: &(dyn std::error::Error + 'static)) -> ConnectReason {
    std::iter::successors(Some(e), |e| e.source())
        .filter_map(|e| e.downcast_ref::<std::io::Error>())
        .map(io_cause)
        .find(|cause| *cause != ConnectReason::Other)
        .unwrap_or_default()
}

/// Why a MySQL or MariaDB session ended when it was lost inside a transaction that had written.
pub const KEPT_WITHOUT_TRANSACTIONS: &str = "the connection was lost inside a transaction; tables \
     with transactions were rolled back, but tables without them keep what was written, so check \
     before running it again";

/// `KEPT_WITHOUT_TRANSACTIONS` for a transaction whose end nobody can tell, such as one with a
/// CALL in it, whose procedure may have committed.
pub const LOST_BLOCK_UNKNOWN: &str = "the connection was lost inside a transaction that may have \
     been committed in part, so it is not known what was saved; check before running it again";

/// Why a MySQL or MariaDB session that the database keeps read-only ended when its statement was
/// stopped past the drain cap.
pub const READ_ONLY_STOPPED: &str = "the statement was still running when the row limit was hit, \
     so it was stopped; nothing was written, since the session is read-only";

/// Why a statement failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ExecuteError {
    /// The database reported an error.
    #[error("{message} ({code})")]
    #[non_exhaustive]
    Database {
        /// SQLSTATE on Postgres, the extended result code in decimal on SQLite, the error
        /// number in decimal on MySQL and SQL Server, Hrana's code name, such as
        /// `SQLITE_CONSTRAINT`, on libsql.
        code: String,
        /// The server's SQLSTATE on MySQL; `None` on Postgres, SQLite and SQL Server.
        sqlstate: Option<String>,
        /// The error's class (severity) on SQL Server; `None` elsewhere.
        class: Option<u8>,
        /// The error's state on SQL Server; `None` elsewhere.
        state: Option<u8>,
        /// The database's message.
        message: String,
        /// The server's detail line (Postgres).
        detail: Option<String>,
        /// The server's hint (Postgres).
        hint: Option<String>,
        /// 0-based byte offset into the statement: the text as sent on Postgres (the user's
        /// text for a statement run with parameters), the trimmed `statement_ranges` range
        /// text on SQLite.
        position: Option<usize>,
        /// The statement may have saved changes in spite of the error, as `message` then says.
        unconfirmed: bool,
        /// The driver proved that the statement saved nothing: it never ran, or it ran and changed
        /// nothing.
        saved_nothing: bool,
    },
    /// The statement ran past the statement timeout.
    #[error("the statement timed out")]
    Timeout,
    /// The statement was cancelled through its session's cancel handle.
    #[error("the statement was cancelled")]
    Cancelled,
    /// A write was refused as read-only, by Dbento or by the database. Built with
    /// [`ExecuteError::read_only`].
    #[error("read-only session: {message}")]
    #[non_exhaustive]
    ReadOnlyViolation {
        /// The database's message, or why Dbento refused or reported the batch.
        message: String,
        /// As in [`Database`](ExecuteError::Database).
        unconfirmed: bool,
        /// As in [`Database`](ExecuteError::Database): a database can refuse a write after the
        /// statement committed another, so the refusal alone proves nothing.
        saved_nothing: bool,
    },
    /// Placeholders with no value when the statement was bound, labelled as written.
    #[error("no value for {}; a parameter never runs as NULL by default", .names.join(", "))]
    UnboundParameters {
        /// The placeholders' labels.
        names: Vec<String>,
    },
    /// The statement is refused without running.
    #[error("unsupported: {reason}")]
    Unsupported {
        /// Why it is refused.
        reason: String,
    },
    /// The statement was sent, but a value it returned cannot be read. Built with
    /// [`ExecuteError::unreadable`].
    #[error("cannot read the result: {reason}")]
    #[non_exhaustive]
    Unreadable {
        /// Which value, and why it cannot be read.
        reason: String,
        /// The engine surely ran the statement and applied its changes.
        applied: bool,
    },
    /// A read-only session refused transaction control; each statement runs in its own
    /// read-only transaction.
    #[error("{reason}")]
    TransactionControl {
        /// Why it is refused.
        reason: String,
    },
    /// The session's connection is gone, and no write is left whose fate is unknown.
    #[error("the session is closed")]
    SessionClosed,
    /// The session closed before the database confirmed a statement that may have saved changes.
    #[error(
        "the connection closed before the database confirmed the last write, so it may or \
         may not have been saved; check the data before running it again"
    )]
    WriteUnconfirmed,
    /// A cut-short statement was still running past the drain cap, so it was stopped and its
    /// connection dropped; the session is closed. A transactional write is rolled back; a
    /// non-transactional one (such as MySQL MyISAM) may keep what it wrote before the stop.
    #[error(
        "the statement was still running when the row limit was hit, \
         so it was stopped and any writes it made were rolled back"
    )]
    StoppedAtDrainCap,
    /// The statement ended the read-only transaction Dbento ran it in; the session is closed.
    #[error(
        "The statement ended the read-only transaction Dbento ran it in, so it may have changed \
         data. The session was closed. Check the data."
    )]
    ReadOnlyEscaped,
    /// Dbento's own parser refused the statement.
    #[error("syntax error at byte {offset}: {message}")]
    Syntax {
        /// What is wrong.
        message: String,
        /// 0-based byte offset into the statement.
        offset: usize,
    },
    /// A parked result was given up by the server or by its bound; the session stays open.
    #[error("the result expired; run the query again")]
    ResultExpired,
    /// Nothing was sent, since an earlier cancel is still on its way to the server and could hit
    /// this statement or the open transaction instead of its own. The session stays open and keeps
    /// its transaction. It says nothing of an earlier statement. Only Postgres raises it.
    #[error("{}", stop_pending_text(*stranded))]
    StopPending {
        /// Nobody will learn whether that cancel arrives, so waiting does not help: only a commit
        /// or a rollback of the open transaction still goes through.
        stranded: bool,
    },
    /// The session's connection ended for a reason the shell can name.
    #[error("the session is closed: {reason}")]
    SessionEnded {
        /// Why it ended.
        reason: String,
    },
    /// The connection was lost before the database answered a statement that may have saved
    /// changes. From [`Session::close`] the reason may be an earlier statement's error, so both
    /// are told. Built with [`ExecuteError::answer_lost`]. With `doubt_told` the session ended
    /// under statements whose ends are known, and one of those may have saved part of its work.
    #[error("{}", answer_lost_text(reason, *session_open, *doubt_told))]
    #[non_exhaustive]
    AnswerLost {
        /// Why the answer never came.
        reason: String,
        /// Whether the session can still run statements, as over HTTP.
        session_open: bool,
        /// `reason` itself says which write is in doubt, and no other is.
        doubt_told: bool,
    },
    /// The server's answer ended before the statement did; never a success or a truncation.
    #[error("{}", incomplete_text(*began))]
    IncompleteResult {
        /// Rows handed over before the cut.
        rows_delivered: u64,
        /// Whether the statement had started: its columns arrived.
        began: bool,
    },
}

/// What became of the changes of a possible write that failed.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFate {
    /// Nothing it changed was saved, so it is safe to run again.
    NotSaved,
    /// It was saved, though its answer could not be read.
    Saved,
    /// All, part or none of it may have been saved.
    Unknown,
}

/// What an unknown outcome of a write leaves to do.
const WHOLE: &str = "the write may or may not have committed, so check before running it again";

/// Why Dbento ended a session that a late stop could still have hit.
const ENDED_FOR_STOP: &str = "an earlier stop could still arrive and hit what is sent next, so \
                              this was not sent and the session was ended; try again";

/// The text of `StopPending`: trying again only helps while the cancel can still be seen to land.
fn stop_pending_text(stranded: bool) -> &'static str {
    if stranded {
        "an earlier stop may still reach the server, so this was not sent; commit or roll back \
         this transaction"
    } else {
        "an earlier stop may still reach the server, so this was not sent; try again in a moment \
         (an open transaction can still be rolled back)"
    }
}

/// The text of `IncompleteResult`: a cut before the columns points at the path to the server, one
/// after them at the server itself.
fn incomplete_text(began: bool) -> &'static str {
    if began {
        "the server ended the result part way; one known cause is TEXT that is not valid UTF-8 \
         (CAST(col AS BLOB) shows it)"
    } else {
        "the server ended the statement before it started (a proxy, the network or a server \
         refusal)"
    }
}

/// Says that an earlier statement failed with `text`, once if `text` already says so of others.
pub(crate) fn earlier_failed(text: &str) -> String {
    const SAID: &str = "an earlier statement failed: ";
    if text.starts_with(SAID) {
        text.to_owned()
    } else {
        format!("{SAID}{text}")
    }
}

/// The text of `AnswerLost`: only a closed session is called closed, and the last write is only
/// doubted where `reason` does not say what is.
fn answer_lost_text(reason: &str, session_open: bool, doubt_told: bool) -> String {
    let closed = if session_open {
        ""
    } else {
        "the session is closed: "
    };
    if doubt_told {
        return format!("{closed}{reason}");
    }
    format!(
        "{closed}{reason}; the database never confirmed the last write, so it may or may not \
         have been saved; check the data before running it again"
    )
}

impl ExecuteError {
    /// The error's text for a session on `engine`: MySQL's drain-cap stop warns that a
    /// non-transactional write may be kept, SQL Server's and SurrealDB's that finished statements
    /// keep their writes, and MongoDB's cancel that the server may go on; everything else is the
    /// `Display` text. What a write adds is `unsure_write`'s.
    pub fn message_for(&self, engine: Engine) -> String {
        match (self, engine) {
            (ExecuteError::StoppedAtDrainCap, Engine::Mysql) => {
                "the statement was still running when the row limit was hit, so it was stopped; \
                 a transactional write was rolled back, but a non-transactional one may have \
                 kept part of its changes"
                    .to_owned()
            }
            (ExecuteError::StoppedAtDrainCap, Engine::Mssql) => {
                "the statement was still running when its result was cut short or abandoned, so \
                 it was stopped and the session closed; statements of the batch that already \
                 finished keep what they wrote, and only an open transaction was rolled back"
                    .to_owned()
            }
            (ExecuteError::StoppedAtDrainCap, Engine::Surrealdb) => {
                "the statement was still running past the drain bound, so the socket was closed \
                 to stop it and the session ended; earlier statements of a multi-statement unit \
                 stand, and only an open transaction was rolled back"
                    .to_owned()
            }
            (ExecuteError::Cancelled, Engine::Mongodb) => {
                "the statement was cancelled here; the server may keep running it until it ends \
                 or hits the time limit"
                    .to_owned()
            }
            // The server may still be running the command, so only closing the socket stops it.
            (ExecuteError::Cancelled | ExecuteError::Timeout, Engine::Redis) => format!(
                "{self}; the connection was closed, since the server may still be running the \
                 command, and the session ended"
            ),
            (
                ExecuteError::Cancelled | ExecuteError::Timeout | ExecuteError::StoppedAtDrainCap,
                Engine::Libsql,
            ) => format!("{self}; {LIBSQL_DROP_TAIL}"),
            // Attention ends the batch; what it already ran stays unless a transaction undoes it.
            (ExecuteError::Cancelled | ExecuteError::Timeout, Engine::Mssql) => format!(
                "{self}; statements of the batch that already finished may have kept what \
                 they wrote, even when their row counts never arrived"
            ),
            _ => self.to_string(),
        }
    }

    /// [`message_for`](Self::message_for) the statement `sql`: a drain-cap stop is called rolled
    /// back only where the stop surely undoes it, which on MySQL means a plain INSERT, REPLACE,
    /// UPDATE or DELETE.
    pub fn message_for_statement(&self, engine: Engine, sql: &str) -> String {
        if !matches!(self, ExecuteError::StoppedAtDrainCap) {
            return self.message_for(engine);
        }
        let may_stand = match engine {
            Engine::Mysql => {
                crate::classify::mysql_classification(sql).may_commit(Engine::Mysql, sql)
            }
            Engine::Postgres | Engine::Sqlite | Engine::Duckdb => {
                !crate::classify::cancel_saves_nothing(engine, sql)
            }
            // Their own words for the cap promise nothing, or their driver never raises it.
            Engine::Mssql
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => false,
        };
        if may_stand {
            return "the statement was still running when the row limit was hit, so it was stopped; \
                    part of its changes may have been saved"
                .to_owned();
        }
        self.message_for(engine)
    }

    /// What this error proves about the write `sql` on `engine`. Every surface follows it, and a
    /// doubt beats a proof. The rules of [`unsure_write`](Self::unsure_write) hold for `sql`.
    pub fn write_fate(&self, engine: Engine, sql: &str) -> WriteFate {
        if self.write_unconfirmed() || self.may_keep_writes() {
            return WriteFate::Unknown;
        }
        let undone = match self {
            ExecuteError::Unreadable { applied: true, .. } => return WriteFate::Saved,
            // Refused before anything was sent.
            ExecuteError::Syntax { .. }
            | ExecuteError::TransactionControl { .. }
            | ExecuteError::Unsupported { .. }
            | ExecuteError::UnboundParameters { .. }
            | ExecuteError::StopPending { .. } => true,
            ExecuteError::Cancelled | ExecuteError::Timeout => {
                crate::classify::cancel_saves_nothing(engine, sql)
            }
            ExecuteError::Database { saved_nothing, .. }
            | ExecuteError::ReadOnlyViolation { saved_nothing, .. } => {
                *saved_nothing || crate::classify::error_undoes_write(engine, sql)
            }
            ExecuteError::StoppedAtDrainCap => {
                matches!(engine, Engine::Postgres | Engine::Sqlite | Engine::Duckdb)
                    && crate::classify::cancel_saves_nothing(engine, sql)
            }
            ExecuteError::Unreadable { applied: false, .. }
            | ExecuteError::SessionClosed
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::ReadOnlyEscaped
            | ExecuteError::ResultExpired
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost { .. }
            | ExecuteError::IncompleteResult { .. } => false,
        };
        if undone {
            WriteFate::NotSaved
        } else {
            WriteFate::Unknown
        }
    }

    /// The whole text for `sql` on `engine` when [`write_fate`](Self::write_fate) is unknown and
    /// this error's own text does not say so; None otherwise. A database error's code is left
    /// out; a surface that does not show it on its own adds it with [`ExecuteError::with_code`].
    /// `sql` must be one statement that [could save changes](Pending::can_persist), never a
    /// script. A sequence moved by `setval` or a remote commit by `dblink_exec` is outside what a
    /// stop surely undoes.
    pub fn unsure_write(&self, engine: Engine, sql: &str) -> Option<String> {
        const CHECK: &str = "check before running it again";
        if self.write_fate(engine, sql) != WriteFate::Unknown || self.write_unconfirmed() {
            return None;
        }
        let said = if let ExecuteError::Database { message, .. } = self {
            message.clone()
        } else {
            self.message_for_statement(engine, sql)
        };
        match self {
            ExecuteError::StoppedAtDrainCap => match engine {
                Engine::Mysql | Engine::Postgres | Engine::Sqlite | Engine::Duckdb => {
                    Some(format!("{said}; {CHECK}"))
                }
                // Its text for a stop gives the advice too.
                Engine::Libsql => Some(said),
                Engine::Mssql
                | Engine::Surrealdb
                | Engine::Mongodb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3 => None,
            },
            // These engines' own texts for a stop already say that the write may stand.
            ExecuteError::Cancelled | ExecuteError::Timeout if engine == Engine::Libsql => {
                Some(said)
            }
            ExecuteError::Cancelled | ExecuteError::Timeout if engine == Engine::Mssql => {
                Some(format!("{said}; {CHECK}"))
            }
            ExecuteError::Cancelled | ExecuteError::Timeout | ExecuteError::Unreadable { .. } => {
                Some(format!("{said}; {WHOLE}"))
            }
            ExecuteError::Database { .. } | ExecuteError::ReadOnlyViolation { .. } => {
                Some(match engine {
                    // A table without transactions keeps the rows written before the error, a
                    // trigger's included.
                    Engine::Mysql => format!(
                        "{said}; the server may have kept part of it, for example in a table \
                         without transactions, so {CHECK}"
                    ),
                    Engine::Postgres | Engine::Surrealdb | Engine::Sqlite | Engine::Duckdb => {
                        format!("{said}; {WHOLE}")
                    }
                    Engine::Mssql
                    | Engine::Libsql
                    | Engine::Mongodb
                    | Engine::Redis
                    | Engine::Dynamodb
                    | Engine::S3 => {
                        format!("{said}; part or all of it may have been saved, so {CHECK}")
                    }
                })
            }
            // A session that is gone, or a result that broke off, says so itself.
            ExecuteError::UnboundParameters { .. }
            | ExecuteError::Unsupported { .. }
            | ExecuteError::TransactionControl { .. }
            | ExecuteError::Syntax { .. }
            | ExecuteError::SessionClosed
            | ExecuteError::WriteUnconfirmed
            | ExecuteError::ReadOnlyEscaped
            | ExecuteError::ResultExpired
            | ExecuteError::StopPending { .. }
            | ExecuteError::SessionEnded { .. }
            | ExecuteError::AnswerLost { .. }
            | ExecuteError::IncompleteResult { .. } => None,
        }
    }

    /// [`unsure_write`](Self::unsure_write) for an error that a later settle or close told, which
    /// may be another statement's: a stop then proves nothing about a COMMIT.
    pub(crate) fn unsure_late_write(&self, engine: Engine, sql: &str) -> Option<String> {
        let stopped = matches!(self, ExecuteError::Cancelled | ExecuteError::Timeout);
        if stopped && engine == Engine::Postgres && crate::classify::is_pg_commit(sql) {
            return Some(format!("{}; {WHOLE}", self.message_for(engine)));
        }
        self.unsure_write(engine, sql)
    }

    /// The whole text for the write `sql` on `engine` when this error is a stop that surely undid
    /// it; None for any other error, and wherever [`unsure_write`](Self::unsure_write) tells a
    /// doubt. The same rules hold for `sql`.
    pub fn undone_write(&self, engine: Engine, sql: &str) -> Option<String> {
        let stopped = matches!(self, ExecuteError::Cancelled | ExecuteError::Timeout);
        (stopped && crate::classify::cancel_saves_nothing(engine, sql))
            .then(|| self.undone_text(engine))
    }

    /// The text of [`undone_write`](Self::undone_write), for a stop already known to have undone
    /// its write.
    pub fn undone_text(&self, engine: Engine) -> String {
        format!("{}; nothing it changed was saved", self.message_for(engine))
    }

    /// `text`, this error's [`ExecuteError::unsure_write`], with the database's code after it as
    /// the `Display` text has it.
    pub fn with_code(&self, text: String) -> String {
        if let ExecuteError::Database { code, .. } = self
            && !code.is_empty()
        {
            return format!("{text} ({code})");
        }
        text
    }

    /// [`ExecuteError::unsure_write`] of a cancel.
    pub fn cancelled_write(engine: Engine, sql: &str) -> Option<String> {
        ExecuteError::Cancelled.unsure_write(engine, sql)
    }

    /// True when the session can run nothing more, whatever the reason it closed.
    pub fn closes_session(&self) -> bool {
        matches!(
            self,
            ExecuteError::SessionClosed
                | ExecuteError::WriteUnconfirmed
                | ExecuteError::SessionEnded { .. }
                | ExecuteError::StoppedAtDrainCap
                | ExecuteError::ReadOnlyEscaped
                | ExecuteError::AnswerLost {
                    session_open: false,
                    ..
                }
        )
    }

    /// Whether the statement was held back for an earlier cancel, so it was never sent and no
    /// earlier statement is told of.
    pub(crate) fn is_stop_pending(&self) -> bool {
        matches!(self, ExecuteError::StopPending { .. })
    }

    /// The end of a session with no transaction to lose, whose earlier stop nobody can place.
    pub(crate) fn ended_for_stop() -> ExecuteError {
        ExecuteError::SessionEnded {
            reason: ENDED_FOR_STOP.to_owned(),
        }
    }

    /// Whether this is `ended_for_stop`, which says nothing of an earlier statement's fate.
    pub(crate) fn is_ended_for_stop(&self) -> bool {
        matches!(self, ExecuteError::SessionEnded { reason } if reason == ENDED_FOR_STOP)
    }

    /// True when a write may or may not have been saved, or was saved only in part, so the data
    /// needs a check before the statement runs again.
    pub fn write_unconfirmed(&self) -> bool {
        matches!(
            self,
            ExecuteError::WriteUnconfirmed
                | ExecuteError::ReadOnlyEscaped
                | ExecuteError::AnswerLost { .. }
                | ExecuteError::Database {
                    unconfirmed: true,
                    ..
                }
                | ExecuteError::ReadOnlyViolation {
                    unconfirmed: true,
                    ..
                }
        )
    }

    /// True when the session was lost inside a transaction whose writes may stand, all or some.
    pub fn may_keep_writes(&self) -> bool {
        self.lost_block().is_some()
    }

    /// What became of the writes of the transaction the session was lost in, when some may stand:
    /// [`KEPT_WITHOUT_TRANSACTIONS`] or [`LOST_BLOCK_UNKNOWN`].
    pub fn lost_block(&self) -> Option<&'static str> {
        let ExecuteError::SessionEnded { reason } = self else {
            return None;
        };
        let texts = [KEPT_WITHOUT_TRANSACTIONS, LOST_BLOCK_UNKNOWN];
        texts.into_iter().find(|text| reason == text)
    }

    /// The error of a write whose answer was lost for `reason`, or after the earlier error that
    /// `reason` names; `session_open` says whether the session can still run statements. `reason`
    /// must not itself say that the session is closed, since the text adds that when it is.
    pub fn answer_lost(reason: impl Into<String>, session_open: bool) -> Self {
        ExecuteError::AnswerLost {
            reason: reason.into(),
            session_open,
            doubt_told: false,
        }
    }

    /// The error of a session that ended after the statements `reason` tells of, where `reason`
    /// also says which of their writes is in doubt.
    pub(crate) fn ended_in_doubt(reason: impl Into<String>) -> Self {
        ExecuteError::AnswerLost {
            reason: reason.into(),
            session_open: false,
            doubt_told: true,
        }
    }

    /// The error of a statement that was sent and returned a value that cannot be read, for
    /// `reason`; `applied` says that the engine surely ran it.
    pub fn unreadable(reason: impl Into<String>, applied: bool) -> Self {
        ExecuteError::Unreadable {
            reason: reason.into(),
            applied,
        }
    }

    /// A database error with only a code and a message; every other field is empty.
    pub fn database(code: impl Into<String>, message: impl Into<String>) -> Self {
        ExecuteError::Database {
            code: code.into(),
            sqlstate: None,
            class: None,
            state: None,
            message: message.into(),
            detail: None,
            hint: None,
            position: None,
            unconfirmed: false,
            saved_nothing: false,
        }
    }

    /// A write refused as read-only for `message`, with no word on what the statement saved.
    pub fn read_only(message: impl Into<String>) -> Self {
        ExecuteError::ReadOnlyViolation {
            message: message.into(),
            unconfirmed: false,
            saved_nothing: false,
        }
    }

    /// This error of a statement that its driver knows saved nothing. Only a database error or a
    /// read-only refusal takes the proof, and a doubt it tells still wins.
    pub(crate) fn saving_nothing(mut self) -> Self {
        if let ExecuteError::Database { saved_nothing, .. }
        | ExecuteError::ReadOnlyViolation { saved_nothing, .. } = &mut self
        {
            *saved_nothing = true;
        }
        self
    }

    /// This error and the `earlier` one nobody read, told as one. A database error keeps its own
    /// code; any other becomes a lost answer, since only that carries a text. A doubt of either
    /// stays, and a proof that this one saved nothing says nothing of the earlier one.
    pub(crate) fn behind(mut self, earlier: &ExecuteError) -> ExecuteError {
        if let ExecuteError::Database {
            message,
            unconfirmed,
            saved_nothing,
            ..
        } = &mut self
        {
            *unconfirmed |= earlier.write_unconfirmed();
            *saved_nothing = false;
            *message = format!("{}; {message}", earlier_failed(&earlier.to_string()));
            return self;
        }
        let open = !self.closes_session();
        // A lost answer adds its own warning to the reason, so only its reason is taken over.
        let said = if let ExecuteError::AnswerLost { reason, .. } = self {
            reason
        } else {
            self.to_string()
        };
        ExecuteError::answer_lost(
            format!("{}; {said}", earlier_failed(&earlier.to_string())),
            open,
        )
    }

    /// The error of a COMMIT that `engine` answered well although it rolled back.
    pub(crate) fn commit_rolled_back(code: &str, engine: &str) -> Self {
        Self::database(
            code,
            format!(
                "the transaction had already failed, so {engine} rolled it back; none of its \
                 changes were saved"
            ),
        )
    }

    /// This database error or read-only refusal of a write that may have been saved, whole or in
    /// part. `doubt` follows its message, and must say so itself and ask for a check.
    pub(crate) fn doubting(mut self, doubt: &str) -> Self {
        if let ExecuteError::Database {
            message,
            unconfirmed,
            ..
        }
        | ExecuteError::ReadOnlyViolation {
            message,
            unconfirmed,
            ..
        } = &mut self
        {
            if !message.is_empty() {
                message.push_str("; ");
            }
            message.push_str(doubt);
            *unconfirmed = true;
        }
        self
    }
}

/// What a stopped libSQL statement did to the session: true of the drop exception, of a statement
/// stopped before it was sent or while it was prepared, of one that was rolled back, and of a
/// COMMIT or autocommit write whose fate is unknown.
const LIBSQL_DROP_TAIL: &str = "closing the request stops a statement still running on the \
     server; a read outside a transaction, or a statement stopped before it was sent, keeps the \
     session, unless it was stopped while being prepared inside a transaction; anything else \
     ended it: an open transaction is rolled back, but a COMMIT, or a \
     write outside a transaction, may already have finished and then keeps its changes; check \
     before running it again";

/// How long settling may spend on a truncated, dropped or abandoned result.
pub(crate) const DRAIN_CAP: Duration = Duration::from_secs(10);

/// A statement prepared by a driver and not yet run.
pub(crate) struct Prepared {
    pub(crate) sql: String,
    pub(crate) classification: Classification,
    /// The result columns the prepared statement will return, where the driver knows before
    /// it runs (SQLite, Postgres); `None` elsewhere.
    pub(crate) column_count: Option<usize>,
}

/// What a driver's worker hands over for one `Next`.
pub(crate) struct Handed {
    pub(crate) prepared: Prepared,
    /// A later result of the batch already running, not a new batch.
    pub(crate) continues: bool,
}

/// One event of a running statement.
pub(crate) enum StreamItem {
    Batch(ResultBatch),
    Done(Outcome),
}

/// What a driver needs to open a session: the connection, its resolved secret and the
/// effective read-only flag and statement timeout.
pub(crate) struct ConnectParams<'a> {
    pub(crate) conn: &'a ConnectionConfig,
    pub(crate) secret: Option<&'a Secret>,
    /// See [`SessionOptions::ca`]; checked against `conn` and `secret` before any dial.
    pub(crate) ca: Option<&'a CaPem>,
    pub(crate) key_passphrase: Option<&'a Secret>,
    pub(crate) ssh_secrets: SshSecrets,
    /// How the driver reaches the database; every tunnelled engine reads it.
    pub(crate) dialer: Dialer,
    pub(crate) read_only: bool,
    pub(crate) timeout: Option<Duration>,
    /// See [`SessionOptions::trusted_sql`]. Only DuckDB reads it.
    #[cfg(feature = "duckdb")]
    pub(crate) trusted_sql: bool,
    /// See [`SessionOptions::untrusted_file`]. Only SQLite reads it.
    pub(crate) untrusted_file: bool,
    /// See [`SessionOptions::bounds`]. Only SQLite, SurrealDB, libSQL, MongoDB (its drain),
    /// DuckDB (its drain and probe switch) and Postgres (its drain) read it.
    pub(crate) bounds: TestBounds,
    /// The workspace folder, which relative certificate paths in a MongoDB `uri` resolve from.
    #[cfg_attr(not(feature = "mongodb"), allow(dead_code))] // only MongoDB reads it
    pub(crate) ws_dir: &'a Path,
    /// See [`SessionOptions::mongo_dns`].
    #[cfg(feature = "mongodb")]
    pub(crate) mongo_dns: Option<std::net::SocketAddr>,
    /// An AI session on a connection with an `ai` table; Postgres, MySQL and SQLite read it.
    pub(crate) ai: bool,
    /// Any AI session, read-only or not; DuckDB and SQL Server read it.
    pub(crate) ai_session: bool,
}

#[cfg(test)]
impl<'a> ConnectParams<'a> {
    /// Direct, writable, no timeout, no SSH secrets, default test bounds.
    pub(crate) fn for_tests(
        conn: &'a ConnectionConfig,
        secret: Option<&'a Secret>,
        ws_dir: &'a Path,
    ) -> Self {
        ConnectParams {
            conn,
            secret,
            ca: None,
            key_passphrase: None,
            ssh_secrets: SshSecrets::default(),
            dialer: Dialer::Direct,
            read_only: false,
            timeout: None,
            #[cfg(feature = "duckdb")]
            trusted_sql: false,
            untrusted_file: false,
            bounds: TestBounds::default(),
            ws_dir,
            #[cfg(feature = "mongodb")]
            mongo_dns: None,
            ai: false,
            ai_session: false,
        }
    }
}

/// The engine-specific half of a session. Each future it returns is `Send` because the
/// implementing types are.
pub(crate) trait Driver: Sized + Send {
    type Script: Send;
    type Stream: Send;
    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError>;
    fn start_script(&mut self, sql: &str) -> Self::Script;
    async fn prepare_next(script: &mut Self::Script) -> Option<Result<Prepared, ExecuteError>>;
    /// Whether what `prepare_next` last gave is a later result of the batch already running.
    fn continues(_script: &Self::Script) -> bool {
        false
    }
    /// Whether the last error of `prepare_next` came while the earlier statement was settled.
    fn failed_settling(_script: &Self::Script) -> bool {
        false
    }
    async fn is_last(script: &mut Self::Script) -> bool;
    async fn execute(
        script: &mut Self::Script,
        limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, Self::Stream), ExecuteError>;
    async fn next_event(stream: &mut Self::Stream) -> Result<StreamItem, ExecuteError>;
    /// Raises a parked stream's row cap by `more`, or lifts it for `None`; does no I/O.
    fn extend(stream: &mut Self::Stream, more: Option<u64>) -> Result<(), ExtendError>;
    fn cancel_handle(&self) -> CancelHandle;
    async fn settle(&mut self) -> Result<(), ExecuteError>;
    async fn close(self) -> Result<(), ExecuteError>;
    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError>;
    async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError>;
    async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError>;
    /// The session's read-only level once connected, `None` when writable. `requested` is the
    /// connect argument; a driver overrides this when its login decides.
    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        requested.then_some(ReadOnlyEnforcement::Database)
    }
}

enum SessionInner {
    Sqlite(SqliteDriver),
    Postgres(PgDriver),
    Mysql(MysqlDriver),
    Mssql(MssqlDriver),
    #[cfg(feature = "duckdb")]
    Duckdb(DuckDriver),
    #[cfg(feature = "surrealdb")]
    Surreal(SurrealDriver),
    #[cfg(feature = "mongodb")]
    Mongodb(MongoDriver),
    #[cfg(feature = "redis")]
    Redis(RedisSession),
    #[cfg(feature = "dynamodb")]
    Dynamodb(DynamoSession),
    #[cfg(feature = "s3")]
    S3(S3Session),
    #[cfg(feature = "libsql")]
    Libsql(LibsqlDriver),
}

enum ScriptInner {
    Sqlite(<SqliteDriver as Driver>::Script),
    Postgres(<PgDriver as Driver>::Script),
    Mysql(<MysqlDriver as Driver>::Script),
    Mssql(<MssqlDriver as Driver>::Script),
    #[cfg(feature = "duckdb")]
    Duckdb(<DuckDriver as Driver>::Script),
    #[cfg(feature = "surrealdb")]
    Surreal(<SurrealDriver as Driver>::Script),
    // Boxed, like its stream, so every engine's `Script` does not carry the parsed statements.
    #[cfg(feature = "mongodb")]
    Mongodb(Box<<MongoDriver as Driver>::Script>),
    #[cfg(feature = "redis")]
    Redis(Box<<RedisSession as Driver>::Script>),
    #[cfg(feature = "dynamodb")]
    Dynamodb(Box<<DynamoSession as Driver>::Script>),
    #[cfg(feature = "s3")]
    S3(Box<<S3Session as Driver>::Script>),
    #[cfg(feature = "libsql")]
    Libsql(Box<<LibsqlDriver as Driver>::Script>),
}

enum StreamInner {
    Sqlite(<SqliteDriver as Driver>::Stream),
    Postgres(<PgDriver as Driver>::Stream),
    Mysql(<MysqlDriver as Driver>::Stream),
    Mssql(<MssqlDriver as Driver>::Stream),
    #[cfg(feature = "duckdb")]
    Duckdb(<DuckDriver as Driver>::Stream),
    #[cfg(feature = "surrealdb")]
    Surreal(<SurrealDriver as Driver>::Stream),
    // Boxed so the driver's large cursor does not set the size of every engine's stream.
    #[cfg(feature = "mongodb")]
    Mongodb(Box<<MongoDriver as Driver>::Stream>),
    #[cfg(feature = "redis")]
    Redis(Box<<RedisSession as Driver>::Stream>),
    #[cfg(feature = "dynamodb")]
    Dynamodb(Box<<DynamoSession as Driver>::Stream>),
    #[cfg(feature = "s3")]
    S3(Box<<S3Session as Driver>::Stream>),
    #[cfg(feature = "libsql")]
    Libsql(Box<<LibsqlDriver as Driver>::Stream>),
}

/// With an ssh table the proxy password moves into the SSH secrets and nothing is left over.
fn split_proxy_secret(
    tunnelled: bool,
    ssh: SshSecrets,
    proxy: Option<Secret>,
) -> (SshSecrets, Option<Secret>) {
    if tunnelled {
        (ssh.with_proxy_password(proxy), None)
    } else {
        (ssh, proxy)
    }
}

/// The link when there is one, else the proxy, else a direct dial. Behind a link the proxy
/// only carries the first SSH server's TCP stream, so the database always rides the tunnel.
fn dialer(
    link: Option<&Arc<SshLink>>,
    proxy: Option<&ProxyConfig>,
    secret: Option<Secret>,
) -> Dialer {
    match (link, proxy) {
        (Some(link), _) => Dialer::Ssh(Arc::clone(link)),
        (None, Some(proxy)) => Dialer::Proxy(Arc::new(ProxyRoute::from_config(proxy, secret))),
        (None, None) => Dialer::Direct,
    }
}

/// Fails closed unless the CA bytes are those of `conn`'s own `tls_ca`, and, for a secret released
/// under a CA, those same bytes: a second read of a file swapped after release has another digest.
/// It runs on the secret actually sent, after the AI login has taken the main one's place.
fn check_ca(params: &ConnectParams<'_>) -> Result<(), ConnectError> {
    let conn = params.conn;
    let refuse = |message: &str| Err(crate::postgres::tls_error(conn, message.to_owned()));
    // Paths stay out of these messages: an AI client sees connect errors.
    let unread = match (conn.tls_ca(), params.ca) {
        (Some(_), None) => Some(crate::postgres::CA_UNREAD),
        (Some(path), Some(ca)) if ca.path() != path => {
            Some("the CA bytes given were not read from its tls_ca file")
        }
        (None, Some(_)) => Some("CA bytes were given, but the connection sets no tls_ca"),
        (Some(_), Some(_)) | (None, None) => None,
    };
    if let Some(why) = unread {
        return refuse(why);
    }
    match params.secret.and_then(Secret::ca_digest) {
        Some(released) if params.ca.map(CaPem::digest) != Some(released) => {
            refuse("the tls_ca file changed after the password was released; connect again")
        }
        Some(_) | None => Ok(()),
    }
}

/// Opens a session on `conn`. `secret` is the resolved password, if the engine needs one, and
/// `opts.ca` the `tls_ca` bytes it was released with; see [`SessionOptions::ca`]. While a field of
/// `conn` may hold a login, no error quotes what a server or a driver said.
pub async fn connect(
    ws: &Workspace,
    conn: &ConnectionConfig,
    secret: Option<Secret>,
    opts: SessionOptions,
) -> Result<Session, ConnectError> {
    refuse_login_host(conn)?;
    let opened = connect_ungated(ws, conn, secret, opts).await;
    opened.map_err(|e| e.withheld(conn))
}

/// Whether [`connect`] refuses `conn` for a login in a host, before anything is sent.
pub(crate) fn refuses_host(conn: &ConnectionConfig) -> bool {
    refuse_login_host(conn).is_err()
}

/// Whether a host of `conn` holds a login and will be corrected, so nothing should be bound to it.
/// `ssh.host` counts although a connect without an `ssh` program does not refuse it.
pub(crate) fn has_host_to_correct(conn: &ConnectionConfig) -> bool {
    refuses_host(conn) || conn.login_fields().iter().any(|f| f.key() == "ssh.host")
}

/// Refuses a login in a host that this machine would look up itself, where it can never work. A
/// socket path, or a host that SSH or a proxy looks up, may work and is only masked.
#[doc(hidden)]
pub fn refuse_login_host(conn: &ConnectionConfig) -> Result<(), ConnectError> {
    let direct = conn.ssh().is_none()
        && conn.proxy().is_none()
        && conn.host().is_some_and(|host| !host.starts_with('/'));
    refuse_login_proxy(conn)?;
    if direct && conn.login_fields().iter().any(|f| f.key() == "host") {
        return Err(ConnectError::LoginInField { field: "host" });
    }
    Ok(())
}

/// Refuses a login in `proxy.host`, which this machine always looks up itself.
pub(crate) fn refuse_login_proxy(conn: &ConnectionConfig) -> Result<(), ConnectError> {
    let field = "proxy.host";
    if conn.login_fields().iter().any(|f| f.key() == field) {
        return Err(ConnectError::LoginInField { field });
    }
    Ok(())
}

/// [`connect`] with its errors as they come, for the gate alone to see.
async fn connect_ungated(
    ws: &Workspace,
    conn: &ConnectionConfig,
    secret: Option<Secret>,
    opts: SessionOptions,
) -> Result<Session, ConnectError> {
    let read_only = opts.force_read_only || conn.read_only();
    let timeout = opts.statement_timeout.or(conn.statement_timeout());
    // The options bypass the workspace's check, so the effective value is checked here.
    if let Some(t) = timeout.filter(|t| !crate::workspace::timeout_in_range(*t)) {
        return Err(ConnectError::InvalidTimeout { timeout: t });
    }
    let (ssh_secrets, proxy_secret) =
        split_proxy_secret(conn.ssh().is_some(), opts.ssh_secrets, opts.proxy_secret);
    // An AI session on a connection with an `ai` table: only Postgres, SQLite, MySQL and SQL
    // Server can enforce it, so any other engine fails closed before dialling. An `ai.user`
    // brings its own password and the driver logs in as that user, except on SQL Server, where
    // the main login signs in and then impersonates `ai.user`.
    let ai_session = opts.ai.is_some();
    let ai = opts.ai.zip(conn.ai());
    if ai.is_some()
        && !matches!(
            conn.engine(),
            Engine::Postgres | Engine::Sqlite | Engine::Mysql | Engine::Mssql
        )
    {
        return Err(ConnectError::AiAccess {
            error: AiAccessError::CheckFailed {
                message: format!(
                    "hidden columns are not supported on {}",
                    conn.engine().name()
                ),
            },
        });
    }
    let secret = match &ai {
        Some((login, config)) if config.user().is_some() && conn.engine() != Engine::Mssql => {
            login.secret.clone()
        }
        Some(_) | None => secret,
    };
    let mut params = ConnectParams {
        conn,
        secret: secret.as_ref(),
        ca: opts.ca.as_ref(),
        key_passphrase: opts.key_passphrase.as_ref(),
        ssh_secrets,
        dialer: Dialer::Direct,
        read_only,
        timeout,
        #[cfg(feature = "duckdb")]
        trusted_sql: opts.trusted_sql,
        untrusted_file: opts.untrusted_file,
        bounds: opts.bounds,
        ws_dir: ws.dir(),
        #[cfg(feature = "mongodb")]
        mongo_dns: opts.mongo_dns,
        ai: ai.is_some(),
        ai_session,
    };
    check_ca(&params)?;
    // A connection with an ssh table never connects directly: the link opens first. The workspace
    // already refuses engines without a TCP server, so this refuses only an engine this build
    // lacks, before anything is dialled.
    let tunnelled = crate::ssh::ssh_tunnels(conn.engine());
    let ssh = match conn.ssh() {
        None => None,
        Some(_) if !tunnelled => {
            return Err(ConnectError::SshUnsupported {
                message: format!(
                    "SSH tunnels for {} are not available yet",
                    conn.engine().name()
                ),
            });
        }
        Some(_) => {
            // MongoDB names its members in `uri` and reaches them through the SOCKS endpoint,
            // and DynamoDB dials whatever host its endpoint names, so neither has a `host`.
            if !matches!(conn.engine(), Engine::Mongodb | Engine::Dynamodb) {
                tunnel_target(conn)?;
            }
            let env = match opts.ssh_env {
                Some(env) => env,
                None => crate::StatePaths::from_env()
                    .and_then(|paths| SshEnv::from_env(&paths))
                    .ok_or_else(|| ConnectError::SshUnsupported {
                        message: "no home directory to read SSH settings from".to_owned(),
                    })?,
            };
            let resolved = resolved(ws, conn, &env)?;
            let prompter = opts.ssh_prompter.as_ref();
            let secrets = &params.ssh_secrets;
            Some(match &opts.ssh_links {
                Some(links) => {
                    links
                        .link(ws.dir(), conn, &resolved, &env, secrets, prompter)
                        .await?
                }
                None => Arc::new(SshLink::open(conn, &resolved, &env, secrets, prompter).await?),
            })
        }
    };
    params.dialer = dialer(ssh.as_ref(), conn.proxy(), proxy_secret);
    let engine = conn.engine();
    let flag = |level| Unconfirmed::new(engine, level == Some(ReadOnlyEnforcement::Database));
    // Every engine's session holds the link, so dropping the session closes the tunnel.
    let mut session = match engine {
        Engine::Postgres => {
            let d = PgDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            let unconfirmed = flag(level).sharing(d.write_open());
            Ok(Session {
                inner: SessionInner::Postgres(d),
                unconfirmed,
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        Engine::Mysql => {
            let d = MysqlDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Mysql(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        Engine::Sqlite => {
            let d = SqliteDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Sqlite(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        Engine::Mssql => {
            let d = MssqlDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Mssql(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(feature = "duckdb")]
        Engine::Duckdb => {
            let d = DuckDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Duckdb(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "duckdb"))]
        Engine::Duckdb => Err(ConnectError::Unsupported {
            reason: "DuckDB is not available in this build".to_owned(),
        }),
        #[cfg(feature = "mongodb")]
        Engine::Mongodb => {
            let d = MongoDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Mongodb(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "mongodb"))]
        Engine::Mongodb => Err(ConnectError::Unsupported {
            reason: "MongoDB is not available in this build".to_owned(),
        }),
        #[cfg(feature = "surrealdb")]
        Engine::Surrealdb => {
            let d = SurrealDriver::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Surreal(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "surrealdb"))]
        Engine::Surrealdb => Err(ConnectError::Unsupported {
            reason: "SurrealDB is not available in this build".to_owned(),
        }),
        #[cfg(feature = "redis")]
        Engine::Redis => {
            let d = RedisSession::connect(params).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Redis(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "redis"))]
        Engine::Redis => Err(ConnectError::Unsupported {
            reason: "Redis is not available in this build".to_owned(),
        }),
        #[cfg(feature = "dynamodb")]
        Engine::Dynamodb => {
            let d = Box::pin(DynamoSession::connect(params)).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Dynamodb(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "dynamodb"))]
        Engine::Dynamodb => Err(ConnectError::Unsupported {
            reason: "DynamoDB is not available in this build".to_owned(),
        }),
        #[cfg(feature = "s3")]
        Engine::S3 => {
            let d = Box::pin(S3Session::connect(params)).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::S3(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "s3"))]
        Engine::S3 => Err(ConnectError::Unsupported {
            reason: "S3 is not available in this build".to_owned(),
        }),
        #[cfg(feature = "libsql")]
        Engine::Libsql => {
            let d = Box::pin(LibsqlDriver::connect(params)).await?;
            let level = d.read_only_level(read_only);
            Ok(Session {
                inner: SessionInner::Libsql(d),
                unconfirmed: flag(level),
                read_only: level,
                ssh: None,
                ai_session: false,
            })
        }
        #[cfg(not(feature = "libsql"))]
        Engine::Libsql => Err(ConnectError::Unsupported {
            reason: "libSQL is not available in this build".to_owned(),
        }),
    }?;
    session.ssh = ssh;
    session.ai_session = ai_session;
    // The check runs on the finished session, link attached; a refused session is closed.
    if let Some((_, config)) = ai
        && let Err(error) = session.ai_check(config).await
    {
        drop(session.close().await);
        return Err(ConnectError::AiAccess { error });
    }
    Ok(session)
}

/// What a read-only session on `engine` does not undo, in words for a user; None where the
/// level's own description says it all.
pub fn read_only_residual(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Surrealdb => Some(
            "Not undone at either level: stored logic, which a plain SELECT reaches through a \
             computed field, can advance sequences and, on servers that allow them, call http::* \
             functions and write files; a root OWNER or anonymous login can also run ALTER \
             SYSTEM. The query text cannot reveal these.",
        ),
        Engine::Redis => Some(
            "Redis has no read-only session: the ACL check runs once at connect, so a later ACL \
             SETUSER, from this session or another, can widen the user mid-session. Dbento's own \
             refusals follow the command table it read at connect.",
        ),
        Engine::Dynamodb => Some(
            "DynamoDB has no read-only session. Dbento sends only reads in a read-only session, \
             but it cannot see IAM, so anyone holding these keys can still write with other \
             tools. For a reader the server enforces, grant only dynamodb:ListTables, \
             DescribeTable, Scan, Query, GetItem, BatchGetItem and dynamodb:PartiQLSelect, \
             scoped to the tables.",
        ),
        Engine::S3 => Some(
            "S3 has no read-only session. Dbento sends only reads, but it cannot see IAM, so \
             anyone holding these keys can still write with other tools. For a reader the server \
             enforces, grant only s3:ListAllMyBuckets, s3:ListBucket and s3:GetObject.",
        ),
        Engine::Postgres
        | Engine::Sqlite
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Duckdb
        | Engine::Mongodb
        | Engine::Libsql => None,
    }
}

/// How one statement is held to read-only for a whole-result export.
#[derive(Debug)]
pub(crate) enum ReadOnlyMode {
    /// The session is read-only already.
    Enforced,
    /// A writable Postgres session runs the statement in its read-only wrapper.
    PgWrapper,
    /// A writable SQLite session has `query_only` on; `saved` is its value before.
    SqliteQueryOnly { saved: bool },
    /// A writable MySQL or MariaDB session runs the statement in a read-only transaction behind
    /// its read-only variable; `saved` is that variable's value before.
    MysqlWrapper { saved: bool },
    /// A writable DuckDB session runs the statement in its own read-only transaction.
    #[cfg(feature = "duckdb")]
    DuckWrapper,
    /// A Redis, DynamoDB or S3 session runs the statement through its driver's read-only gate.
    Gated,
}

/// An open connection to one database.
pub struct Session {
    inner: SessionInner,
    unconfirmed: Unconfirmed,
    read_only: Option<ReadOnlyEnforcement>,
    /// The SSH link the driver's connection runs through; declared after `inner` so the
    /// driver closes before the link, and dropping the session ends SSH.
    ssh: Option<Arc<SshLink>>,
    /// The session was opened for the AI, which may never open a transaction of its own.
    ai_session: bool,
}

/// A driver with manual transaction control, borrowed from its session.
enum TxnDriver<'d> {
    Postgres(&'d mut PgDriver),
    Sqlite(&'d mut SqliteDriver),
    Mysql(&'d mut MysqlDriver),
    Mssql(&'d mut MssqlDriver),
    #[cfg(feature = "duckdb")]
    Duckdb(&'d mut DuckDriver),
}

/// The verdict for an engine without a hidden-column check: it fails closed.
fn unchecked_engine(engine: Engine) -> Result<(), AiAccessError> {
    Err(AiAccessError::CheckFailed {
        message: format!("hidden columns are not supported on {}", engine.name()),
    })
}

impl Session {
    /// The hidden-column check for this session's engine: Postgres, SQLite, MySQL and SQL
    /// Server have one; any other engine goes through `unchecked_engine`.
    pub(crate) async fn ai_check(&mut self, ai: &AiConfig) -> Result<(), AiAccessError> {
        if let SessionInner::Postgres(d) = &mut self.inner {
            return crate::ai_access::postgres(d, ai).await;
        }
        if let SessionInner::Mysql(d) = &mut self.inner {
            return crate::ai_access::mysql::check(d, ai).await;
        }
        if let SessionInner::Mssql(d) = &mut self.inner {
            return crate::ai_access::mssql::check(d, ai).await;
        }
        if let SessionInner::Sqlite(d) = &mut self.inner {
            let hidden = ai.hidden().to_vec();
            return d
                .introspect(move |c| crate::ai_access::sqlite::check(c, &hidden))
                .await
                .unwrap_or_else(|e| {
                    Err(AiAccessError::CheckFailed {
                        message: e.to_string(),
                    })
                });
        }
        unchecked_engine(self.engine())
    }

    /// The session's engine.
    pub fn engine(&self) -> Engine {
        match self.inner {
            SessionInner::Sqlite(_) => Engine::Sqlite,
            SessionInner::Postgres(_) => Engine::Postgres,
            SessionInner::Mysql(_) => Engine::Mysql,
            SessionInner::Mssql(_) => Engine::Mssql,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Engine::Duckdb,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Engine::Surrealdb,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Engine::Mongodb,
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Engine::Redis,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Engine::Dynamodb,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Engine::S3,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Engine::Libsql,
        }
    }

    /// What this session reached when it connected, beyond what its configuration says.
    pub fn reached(&self) -> SessionReached {
        if let SessionInner::Sqlite(d) = &self.inner {
            return SessionReached {
                file: d.file().cloned(),
                ..SessionReached::default()
            };
        }
        #[cfg(feature = "duckdb")]
        if let SessionInner::Duckdb(d) = &self.inner {
            return SessionReached {
                file: d.file().cloned(),
                ..SessionReached::default()
            };
        }
        #[cfg(feature = "dynamodb")]
        let aws = if let SessionInner::Dynamodb(d) = &self.inner {
            d.reached()
        } else {
            None
        };
        SessionReached {
            #[cfg(feature = "dynamodb")]
            aws,
            route: self.ssh.as_ref().and_then(|l| l.reached()).cloned(),
            ..SessionReached::default()
        }
    }

    /// The loopback SOCKS5 port a tunnelled MongoDB session dials through; `None` otherwise.
    #[doc(hidden)]
    pub fn mongo_proxy_port(&self) -> Option<u16> {
        #[cfg(feature = "mongodb")]
        if let SessionInner::Mongodb(d) = &self.inner {
            return d.proxy_port();
        }
        None
    }

    /// The server this session talks to (MySQL, MariaDB, SQL Server, MongoDB, SurrealDB and Redis);
    /// `None` on SQLite, DuckDB, S3 and libSQL and, for now, on Postgres.
    pub fn server(&self) -> Option<ServerInfo> {
        match &self.inner {
            SessionInner::Mysql(d) => Some(d.server()),
            SessionInner::Mssql(d) => Some(d.server()),
            SessionInner::Sqlite(_) | SessionInner::Postgres(_) => None,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => None,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => Some(d.server()),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => Some(d.server()),
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => Some(d.server()),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => Some(d.server()),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => None,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => None,
        }
    }

    /// What a shell should say about the server, when it should say anything: set on SurrealDB
    /// for a server newer than the versions Dbento was tested against.
    pub fn server_warning(&self) -> Option<&str> {
        match &self.inner {
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.warning(),
            _ => None,
        }
    }

    /// Whether the engine refuses writes in this session.
    pub fn is_read_only(&self) -> bool {
        self.read_only.is_some()
    }

    /// How a read-only session's writes are refused; `None` when the session is not read-only.
    pub fn read_only_enforcement(&self) -> Option<ReadOnlyEnforcement> {
        self.read_only
    }

    /// Whether this session sent a statement that switches database or changes settings (SET
    /// or RESET on Postgres, SET or USE on MySQL, USE on SQL Server and SurrealDB, SET, RESET or
    /// USE on DuckDB, `use` on MongoDB); a reopened session would lose it. Never on SQLite.
    pub fn settings_changed(&self) -> bool {
        match &self.inner {
            SessionInner::Sqlite(_) => false,
            SessionInner::Postgres(d) => d.settings_changed(),
            SessionInner::Mysql(d) => d.settings_changed(),
            SessionInner::Mssql(d) => d.settings_changed(),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.settings_changed(),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.settings_changed(),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.settings_changed(),
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.settings_changed(),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => false,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => false,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => false,
        }
    }

    /// The database the session is in when a statement moved it off the one it opened on, as
    /// the engine reports it: the name, `ns/db` on SurrealDB, or the search path's first schema
    /// on Postgres. `None` while it has not moved, on SQLite, and when the engine cannot say.
    /// Asks the engine only once `settings_changed` holds.
    pub async fn current_database(&mut self) -> Option<String> {
        if !self.settings_changed() {
            return None;
        }
        match &mut self.inner {
            SessionInner::Sqlite(_) => None,
            SessionInner::Postgres(d) => d.moved_schema().await,
            SessionInner::Mysql(d) => d.moved_database().await,
            SessionInner::Mssql(d) => d.moved_database().await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.moved_database().await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.moved_database().await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.moved_database(),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => None,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => None,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => None,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => None,
        }
    }

    /// What the session's engine supports.
    pub fn capabilities(&self) -> Capabilities {
        self.engine().capabilities()
    }

    /// Has the next script look whether its rows print under `like`; only on MySQL may that cost a
    /// round trip, and only when a setting may have moved. None on an engine without that look.
    /// Ask only for a read of the table `like` was noted for: a view may hide a function.
    pub fn check_print(&mut self, like: PrintSettings) -> Option<PrintCheck> {
        let looks = if let SessionInner::Postgres(d) = &mut self.inner {
            d.look_at_print()
        } else if let SessionInner::Mysql(d) = &mut self.inner {
            d.look_at_print()
        } else {
            return None;
        };
        Some(PrintCheck::new(like, looks))
    }

    /// Whether the script `check` belongs to printed its rows as expected; asked once its result
    /// has settled. On MySQL this may ask the server, which cannot be asked while rows arrive.
    pub async fn printed_alike(&mut self, check: PrintCheck) -> bool {
        if let SessionInner::Mysql(d) = &mut self.inner
            && check.wants_look()
        {
            return check.alike_as(d.look_behind().await.as_ref());
        }
        check.alike().await
    }

    /// Checks `values` with `check_params`, then starts the script with them; empty values is
    /// [`Session::script`]. Errs `Unsupported` on an engine that does not bind values yet.
    pub fn script_with<'s>(
        &'s mut self,
        sql: &str,
        values: &crate::ParamValues,
    ) -> Result<Script<'s>, crate::ParamError> {
        if values.is_empty() {
            return Ok(self.script(sql));
        }
        let engine = self.engine();
        crate::check_params(engine, sql, values)?;
        let inner = match &mut self.inner {
            SessionInner::Postgres(d) => {
                ScriptInner::Postgres(d.start_script_with(sql, values.clone()))
            }
            SessionInner::Sqlite(d) => {
                ScriptInner::Sqlite(d.start_script_with(sql, values.clone()))
            }
            SessionInner::Mysql(_) | SessionInner::Mssql(_) => {
                return Err(crate::ParamError::Unsupported { engine });
            }
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => return Err(crate::ParamError::Unsupported { engine }),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => return Err(crate::ParamError::Unsupported { engine }),
        };
        Ok(Script {
            inner,
            unconfirmed: &mut self.unconfirmed,
        })
    }

    /// Starts a script; its statements are prepared one at a time by [`Script::next`].
    pub fn script<'s>(&'s mut self, sql: &str) -> Script<'s> {
        let inner = match &mut self.inner {
            SessionInner::Sqlite(d) => ScriptInner::Sqlite(d.start_script(sql)),
            SessionInner::Postgres(d) => ScriptInner::Postgres(d.start_script(sql)),
            SessionInner::Mysql(d) => ScriptInner::Mysql(d.start_script(sql)),
            SessionInner::Mssql(d) => ScriptInner::Mssql(d.start_script(sql)),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => ScriptInner::Duckdb(d.start_script(sql)),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => ScriptInner::Surreal(d.start_script(sql)),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => ScriptInner::Mongodb(Box::new(d.start_script(sql))),
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => ScriptInner::Redis(Box::new(d.start_script(sql))),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => ScriptInner::Dynamodb(Box::new(d.start_script(sql))),
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => ScriptInner::S3(Box::new(d.start_script(sql))),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => ScriptInner::Libsql(Box::new(d.start_script(sql))),
        };
        Script {
            inner,
            unconfirmed: &mut self.unconfirmed,
        }
    }

    /// Settles, then readies the session to run one statement under database-enforced read-only.
    pub(crate) async fn begin_read_only(&mut self) -> Result<ReadOnlyMode, ExportError> {
        if whole_result_export(self.engine(), self.read_only, Writes::No) != Availability::Offered {
            return Err(ExportError::Refused(ExportRefusal::NotEnforced));
        }
        // An earlier statement's drain error is that statement's; only a lost session counts.
        if let Err(e) = self.settle().await
            && e.closes_session()
        {
            return Err(ExportError::SessionLost(e));
        }
        // The stores that gate every request themselves are held to that gate at every level.
        // Redis queues a command sent inside MULTI, which would join the user's transaction.
        if matches!(self.engine(), Engine::Redis | Engine::Dynamodb | Engine::S3) {
            #[cfg(feature = "redis")]
            if let SessionInner::Redis(d) = &self.inner
                && d.in_multi()
            {
                return Err(ExportError::Refused(ExportRefusal::OpenTransaction));
            }
            return Ok(ReadOnlyMode::Gated);
        }
        if self.read_only.is_some() {
            return Ok(ReadOnlyMode::Enforced);
        }
        // A writable session is offered only where core can wrap the statement. None of them can
        // wrap it inside the user's own open (or aborted) block, so that is refused.
        if let SessionInner::Postgres(d) = &mut self.inner {
            return match d.open_transaction() {
                Some(false) => Ok(ReadOnlyMode::PgWrapper),
                Some(true) | None => Err(ExportError::Refused(ExportRefusal::OpenTransaction)),
            };
        }
        if let SessionInner::Sqlite(d) = &mut self.inner {
            return match d.query_only(Some(true)).await {
                Ok(saved) => Ok(ReadOnlyMode::SqliteQueryOnly { saved }),
                Err(e) if e.closes_session() => Err(ExportError::SessionLost(e)),
                Err(e) => Err(ExportError::Execute(e)),
            };
        }
        // MySQL's START TRANSACTION would commit an open transaction and release table locks.
        if let SessionInner::Mysql(d) = &mut self.inner {
            if d.tables_locked() {
                return Err(ExportError::Refused(ExportRefusal::TablesLocked));
            }
            // Settings a scope-less SET TRANSACTION left for the next transaction would be
            // spent on the wrapper's.
            if d.transaction_state() != TxnState::Idle || d.next_transaction_pending() {
                return Err(ExportError::Refused(ExportRefusal::OpenTransaction));
            }
            return match d.session_read_only().await {
                Ok(saved) => Ok(ReadOnlyMode::MysqlWrapper { saved }),
                Err(e) if e.closes_session() => Err(ExportError::SessionLost(e)),
                Err(e) => Err(ExportError::Execute(e)),
            };
        }
        // A failed DuckDB BEGIN rolls back blindly, so only a probed idle session is wrapped.
        #[cfg(feature = "duckdb")]
        if let SessionInner::Duckdb(d) = &mut self.inner {
            return if d.probed_idle() {
                Ok(ReadOnlyMode::DuckWrapper)
            } else {
                Err(ExportError::Refused(ExportRefusal::OpenTransaction))
            };
        }
        Err(ExportError::Refused(ExportRefusal::NotEnforced))
    }

    /// A one-statement script in `mode`: Postgres `PgWrapper`, `MysqlWrapper` and `DuckWrapper`
    /// force the read-only wrapper, and `Gated` forces the Redis or DynamoDB request gate.
    /// Postgres and SQLite always bind from `values`, so a placeholder without a value fails as
    /// unbound and a value the statement does not take is ignored; other engines bind nothing.
    pub(crate) fn read_only_script<'s>(
        &'s mut self,
        sql: &str,
        mode: &ReadOnlyMode,
        values: &crate::ParamValues,
    ) -> Script<'s> {
        if let SessionInner::Postgres(d) = &mut self.inner {
            let script = if matches!(mode, ReadOnlyMode::PgWrapper) {
                d.start_read_only_script(sql, values.clone())
            } else {
                d.start_script_with(sql, values.clone())
            };
            return Script {
                inner: ScriptInner::Postgres(script),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        if let SessionInner::Sqlite(d) = &mut self.inner {
            return Script {
                inner: ScriptInner::Sqlite(d.start_script_with(sql, values.clone())),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        if let (SessionInner::Mysql(d), ReadOnlyMode::MysqlWrapper { .. }) = (&mut self.inner, mode)
        {
            return Script {
                inner: ScriptInner::Mysql(d.start_read_only_script(sql)),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        #[cfg(feature = "duckdb")]
        if let (SessionInner::Duckdb(d), ReadOnlyMode::DuckWrapper) = (&mut self.inner, mode) {
            return Script {
                inner: ScriptInner::Duckdb(d.start_read_only_script(sql)),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        #[cfg(feature = "redis")]
        if let (SessionInner::Redis(d), ReadOnlyMode::Gated) = (&mut self.inner, mode) {
            return Script {
                inner: ScriptInner::Redis(Box::new(d.start_gated_script(sql))),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        #[cfg(feature = "dynamodb")]
        if let (SessionInner::Dynamodb(d), ReadOnlyMode::Gated) = (&mut self.inner, mode) {
            return Script {
                inner: ScriptInner::Dynamodb(Box::new(d.start_gated_script(sql))),
                unconfirmed: &mut self.unconfirmed,
            };
        }
        // S3's client has no call that writes, so its own script is already read-only.
        self.script(sql)
    }

    /// Restores what `begin_read_only` changed (SQLite's saved `query_only`, MySQL's saved
    /// read-only variable); a no-op otherwise. A failed restore leaves the session read-only.
    pub(crate) async fn end_read_only(&mut self, mode: ReadOnlyMode) -> Result<(), ExecuteError> {
        match (&mut self.inner, mode) {
            (SessionInner::Sqlite(d), ReadOnlyMode::SqliteQueryOnly { saved }) => {
                d.query_only(Some(saved)).await?;
            }
            (SessionInner::Mysql(d), ReadOnlyMode::MysqlWrapper { saved }) => {
                d.set_session_read_only(saved).await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// A handle that cancels this session's running statement from any task or thread.
    pub fn cancel_handle(&self) -> CancelHandle {
        match &self.inner {
            SessionInner::Sqlite(d) => d.cancel_handle(),
            SessionInner::Postgres(d) => d.cancel_handle(),
            SessionInner::Mysql(d) => d.cancel_handle(),
            SessionInner::Mssql(d) => d.cancel_handle(),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.cancel_handle(),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.cancel_handle(),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.cancel_handle(),
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.cancel_handle(),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => d.cancel_handle(),
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.cancel_handle(),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => d.cancel_handle(),
        }
    }

    /// Ends any read-only wrapper still open and finishes any pending drain under the 10 s
    /// cap; reports a drain error. Idempotent; a no-op when idle. Past the cap the session
    /// is closed and this returns [`ExecuteError::StoppedAtDrainCap`] for a statement that
    /// may write, or [`ExecuteError::SessionClosed`] as on a session whose connection ended;
    /// on Postgres a write that ends while that stop is awaited instead keeps the session and
    /// returns its own error, or `Ok`.
    /// MySQL kills the statement with `KILL QUERY` and reads on while its result still arrives,
    /// giving up after 2 s with nothing arriving or 15 s in all once the kill has landed, which
    /// may itself take up to 10 s: `StoppedAtDrainCap` once the server reports it interrupted,
    /// its own error or `Ok` with the session kept when it ends otherwise, and `SessionClosed`
    /// with the session closed when its end is not seen.
    /// DuckDB also reports here, once, the failure of a query over a write in its WITH that was
    /// read on after its result was dropped, and a dropped result that undid the transaction.
    /// For a write whose `execute` was dropped before its first answer, SQLite, DuckDB, SQL
    /// Server, Postgres and libSQL (before or after its response head) report its failure here
    /// once; MySQL has closed the connection, and libSQL past the cap closes the session, so
    /// this returns [`ExecuteError::SessionClosed`], its fate unknown, except for a libSQL
    /// statement inside a transaction it does not end: before its head
    /// [`ExecuteError::SessionEnded`] naming the rollback, after it `StoppedAtDrainCap`.
    /// libSQL also reports a failure left in a result dropped later, a read's inside a
    /// transaction included, and why the session ended if a dropped call or result had not told
    /// it: one per settle. After a write cut under [`OnTruncate::Close`] inside a transaction it
    /// does not end, that is [`ExecuteError::SessionEnded`] naming the rollback, told once by
    /// settle or close; a read cut there is told only to the next statement.
    /// Postgres first waits for the write to end, under the cap, and past it cancels the write:
    /// `StoppedAtDrainCap` once the server confirms the stop, awaited until no further row has
    /// arrived for 2 s and for 15 s at most once the cancel is done, otherwise `SessionClosed`
    /// with the session closed, its fate unknown. A command of the session's own, such as the end
    /// of a read-only wrapper, that stays unanswered for as long as the cap closes the session too
    /// and casts no doubt on an earlier write. A dropped read's failure is reported, once,
    /// only when it failed the caller's open transaction, and the transaction state may not
    /// reflect a dropped statement until a settle. A rollback of the transaction discards such a
    /// read's failure, unless a refused statement or a commit already met the failed block, and
    /// a later write's failure or unknown fate is reported in its place.
    /// SurrealDB reports its failure, or the stop that ended it, here once: it stops a dropped
    /// read, and lets a dropped write run on under the cap. Past it the session closes, with
    /// [`ExecuteError::AnswerLost`] for a write the server had not yet answered, else
    /// `StoppedAtDrainCap`.
    /// DynamoDB gives `AnswerLost` once for a write dropped before its answer, and the session
    /// stays open.
    /// MongoDB runs a dropped, cancelled or timed-out write on in a task and reports its failure
    /// here once; past the cap it closes the session and returns
    /// [`ExecuteError::SessionClosed`], its fate unknown.
    /// SQL Server waits on it past the cap.
    /// A caller that runs a second script on a session settles between them, since a stop
    /// kept for a dropped SQL Server script is otherwise answered for the next one.
    /// Where this says `SessionClosed` for a write whose fate is unknown, the answer is
    /// [`ExecuteError::WriteUnconfirmed`].
    pub async fn settle(&mut self) -> Result<(), ExecuteError> {
        let settled = match &mut self.inner {
            SessionInner::Sqlite(d) => d.settle().await,
            SessionInner::Postgres(d) => d.settle().await,
            SessionInner::Mysql(d) => {
                let settled = d.settle().await;
                let unseen = d.end_unseen().load(Ordering::SeqCst);
                self.unconfirmed.unheard(settled, unseen)
            }
            SessionInner::Mssql(d) => d.settle().await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.settle().await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.settle().await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.settle().await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.settle().await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => d.settle().await,
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.settle().await,
            // Pinned on the heap: draining an owed cursor is several times any other engine's
            // settle, and inline it would set the size of every engine's.
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => Box::pin(d.settle()).await,
        };
        let settled = self.unconfirmed.settled(settled);
        let state = self.transaction_state();
        self.unconfirmed.at_rest(state);
        settled
    }

    /// Resolves once the session's connection has ended (the server closed it or the network
    /// dropped); never resolves on SQLite or DuckDB, whose sessions cannot end on their own,
    /// nor on MySQL, SQL Server or MongoDB, whose dropped connection surfaces at the next call.
    /// Redis and libSQL resolve once a call has ended the session. Cancel-safe.
    pub async fn closed(&self) {
        match &self.inner {
            SessionInner::Sqlite(_) | SessionInner::Mysql(_) | SessionInner::Mssql(_) => {
                std::future::pending().await
            }
            SessionInner::Postgres(d) => d.closed().await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => std::future::pending().await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => std::future::pending().await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => std::future::pending().await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.closed().await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => std::future::pending().await,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => std::future::pending().await,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => d.closed().await,
        }
    }

    /// A test seam: asks the SSH link's server session to re-exchange keys; false without a link.
    #[doc(hidden)]
    pub async fn rekey_ssh(&self) -> bool {
        match &self.ssh {
            Some(link) => link.rekey_soon().await,
            None => false,
        }
    }

    /// Schemas in name order; Postgres leaves out `pg_*` and `information_schema`.
    pub async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => d.schemas().await,
            SessionInner::Postgres(d) => d.schemas().await,
            SessionInner::Mysql(d) => d.schemas().await,
            SessionInner::Mssql(d) => d.schemas().await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.schemas().await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.schemas().await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.schemas().await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.schemas().await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => d.schemas().await,
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => Box::pin(d.schemas()).await,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => Box::pin(d.schemas()).await,
        }
    }

    /// The server's databases this login can open, the server's own after the rest: on
    /// Postgres no templates and none that refuse connections (`postgres` last), on MySQL and
    /// MariaDB the schemas, on SQL Server the online ones it can enter (`master`, `tempdb`,
    /// `model`, `msdb` last). `Unsupported` on the engines with no such list.
    pub async fn databases(&mut self) -> Result<Vec<String>, IntrospectError> {
        let unsupported = || IntrospectError::Unsupported { what: "databases" };
        match &mut self.inner {
            SessionInner::Sqlite(_) => Err(unsupported()),
            SessionInner::Postgres(d) => d.databases().await,
            SessionInner::Mysql(d) => crate::mysql::catalog::databases(d).await,
            SessionInner::Mssql(d) => crate::mssql::catalog::databases(d).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Err(unsupported()),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Err(unsupported()),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Err(unsupported()),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(unsupported()),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Err(unsupported()),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(unsupported()),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Err(unsupported()),
        }
    }

    /// Tables and views of `schema` in name order, at most RELATION_CAP; empty for an unknown schema.
    pub async fn relations(&mut self, schema: &str) -> Result<RelationList, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => d.relations(schema).await,
            SessionInner::Postgres(d) => d.relations(schema).await,
            SessionInner::Mysql(d) => d.relations(schema).await,
            SessionInner::Mssql(d) => d.relations(schema).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.relations(schema).await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.relations(schema).await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.relations(schema).await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.relations(schema).await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => Box::pin(d.relations(schema)).await,
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => Box::pin(d.relations(schema)).await,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => Box::pin(d.relations(schema)).await,
        }
    }

    /// Columns of `rel` in table order; empty for an unknown relation.
    pub async fn columns(&mut self, rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => d.columns(rel).await,
            SessionInner::Postgres(d) => d.columns(rel).await,
            SessionInner::Mysql(d) => d.columns(rel).await,
            SessionInner::Mssql(d) => d.columns(rel).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.columns(rel).await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.columns(rel).await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.columns(rel).await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.columns(rel).await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => Box::pin(d.columns(rel)).await,
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => Box::pin(d.columns(rel)).await,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => Box::pin(d.columns(rel)).await,
        }
    }

    /// The relation's declared key attributes, hash then range, from DynamoDB's DescribeTable
    /// (cached per session; no Scan, so no capacity); empty for another region or an unknown
    /// table. Every other engine: `IntrospectError::Unsupported { what: "key columns" }`.
    #[cfg_attr(not(feature = "dynamodb"), allow(unused_variables))]
    pub async fn key_columns(
        &mut self,
        rel: &RelationRef,
    ) -> Result<Vec<ColumnMeta>, IntrospectError> {
        let unsupported = Err(IntrospectError::Unsupported {
            what: "key columns",
        });
        match &mut self.inner {
            SessionInner::Sqlite(_)
            | SessionInner::Postgres(_)
            | SessionInner::Mysql(_)
            | SessionInner::Mssql(_) => unsupported,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => unsupported,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => unsupported,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => unsupported,
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => unsupported,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => Box::pin(d.key_columns(rel)).await,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => unsupported,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => unsupported,
        }
    }

    /// Describes `rel` for editing: cast types, writability and row identity.
    /// A relation that does not exist is [`IntrospectError::Missing`].
    pub async fn edit_target(&mut self, rel: &RelationRef) -> Result<EditTarget, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => sqlite_edit_target(d, rel).await,
            SessionInner::Postgres(d) => pg_edit_target(d, rel).await,
            SessionInner::Mysql(d) => mysql_edit_target(d, rel).await,
            SessionInner::Mssql(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Err(IntrospectError::Unsupported {
                what: "edit targets",
            }),
        }
    }

    /// Keys of `rel` in both directions: outgoing first, then by the far relation, then by
    /// columns. An unknown schema or relation has none. On MySQL a key whose columns on `rel`'s
    /// side include a BIT or FLOAT column is left out, since no literal matches those values.
    pub async fn foreign_keys(
        &mut self,
        rel: &RelationRef,
    ) -> Result<Vec<ForeignKey>, IntrospectError> {
        let mut keys = match &mut self.inner {
            SessionInner::Sqlite(d) => sqlite_foreign_keys(d, rel).await?,
            SessionInner::Postgres(d) => pg_foreign_keys(d, rel).await?,
            SessionInner::Mysql(d) => {
                let keys = crate::mysql::catalog::foreign_keys(d, rel).await?;
                let columns = crate::mysql::catalog::columns(d, rel).await?;
                matchable_mysql_keys(keys, &columns)
            }
            SessionInner::Mssql(d) => crate::mssql::catalog::foreign_keys(d, rel).await?,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => {
                return Err(IntrospectError::Unsupported {
                    what: "foreign keys",
                });
            }
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => {
                return Err(IntrospectError::Unsupported {
                    what: "foreign keys",
                });
            }
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Vec::new(),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => {
                return Err(IntrospectError::Unsupported {
                    what: "foreign keys",
                });
            }
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Vec::new(),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => {
                return Err(IntrospectError::Unsupported {
                    what: "foreign keys",
                });
            }
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => {
                return Err(IntrospectError::Unsupported {
                    what: "foreign keys",
                });
            }
        };
        sort_keys(&mut keys);
        Ok(keys)
    }

    /// Keys, indexes, checks and triggers of `rel`; empty lists for an unknown schema or relation,
    /// and empty on DuckDB, whose objects are not read yet.
    pub async fn relation_objects(
        &mut self,
        rel: &RelationRef,
    ) -> Result<RelationObjects, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => sqlite_relation_objects(d, rel).await,
            SessionInner::Postgres(d) => pg_relation_objects(d, rel).await,
            SessionInner::Mysql(d) => crate::mysql::catalog::relation_objects(d, rel).await,
            SessionInner::Mssql(d) => crate::mssql::catalog::relation_objects(d, rel).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Ok(RelationObjects::new(Vec::new(), Vec::new(), Vec::new())),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.relation_objects(rel).await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => crate::mongo::catalog::relation_objects(d, rel).await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(IntrospectError::Unsupported { what: NO_TABLES }),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => Box::pin(d.relation_objects(rel)).await,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(IntrospectError::Unsupported { what: S3_NO_TABLES }),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Ok(RelationObjects::new(Vec::new(), Vec::new(), Vec::new())),
        }
    }

    /// Types and routines of `schema`, at most RELATION_CAP of each; empty on SQLite, DuckDB and
    /// MongoDB and for an unknown schema.
    pub async fn schema_objects(&mut self, schema: &str) -> Result<SchemaObjects, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            SessionInner::Postgres(d) => pg_schema_objects(d, schema).await,
            SessionInner::Mysql(d) => crate::mysql::catalog::schema_objects(d, schema).await,
            SessionInner::Mssql(d) => crate::mssql::catalog::schema_objects(d, schema).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Err(IntrospectError::Unsupported {
                what: "schema objects",
            }),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Ok(SchemaObjects::new(Vec::new(), Vec::new(), false)),
        }
    }

    /// The current definition of `object`, at most DEFINITION_CAP bytes. SQL Server answers for
    /// views, triggers, routines, checks and synonyms, SurrealDB for tables and views; the rest
    /// are Unsupported.
    pub async fn definition(&mut self, object: &ObjectRef) -> Result<Definition, DefinitionError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => sqlite_definition(d, object).await,
            SessionInner::Postgres(d) => pg_definition(d, object).await,
            SessionInner::Mysql(d) => crate::mysql::catalog::definition(d, object).await,
            SessionInner::Mssql(d) => crate::mssql::catalog::definition(d, object).await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => crate::duckdb::catalog::definition(d, object).await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.definition(object).await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Err(DefinitionError::Unsupported {
                what: object.label(),
            }),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(DefinitionError::Unsupported {
                what: object.label(),
            }),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Err(DefinitionError::Unsupported {
                what: object.label(),
            }),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(DefinitionError::Unsupported {
                what: object.label(),
            }),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Err(DefinitionError::Unsupported {
                what: object.label(),
            }),
        }
    }

    /// One page of the key browser over `req.db`, leaving the session's own DB where it was.
    /// Redis only; refused inside `MULTI`, and every other engine is `Unsupported`.
    #[cfg_attr(not(feature = "redis"), allow(unused_variables))] // only Redis reads it
    pub async fn scan_keys(&mut self, req: &KeyScan) -> Result<KeyPage, KeyBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.scan_keys(req).await,
            _ => Err(KeyBrowseError::Unsupported {
                reason: "only a Redis session has keys to browse".to_owned(),
            }),
        }
    }

    /// One page of a bucket listing. S3 only; every other engine is `Unsupported`.
    #[cfg_attr(not(feature = "s3"), allow(unused_variables))] // only S3 reads it
    pub async fn list_objects(
        &mut self,
        req: &ObjectList,
    ) -> Result<ObjectPage, ObjectBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.list_objects(req).await,
            _ => Err(no_objects()),
        }
    }

    /// What a HEAD says about one object. S3 only; every other engine is `Unsupported`.
    #[cfg_attr(not(feature = "s3"), allow(unused_variables))] // only S3 reads it
    pub async fn stat_object(&mut self, key: &ObjectKey) -> Result<ObjectMeta, ObjectBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.stat_object(key).await,
            _ => Err(no_objects()),
        }
    }

    /// An object's first bytes, at most [`crate::MAX_READ_BYTES`]. S3 only; every other engine
    /// is `Unsupported`.
    #[cfg_attr(not(feature = "s3"), allow(unused_variables))] // only S3 reads it
    pub async fn read_object(
        &mut self,
        req: &ObjectRead,
    ) -> Result<ObjectChunk, ObjectBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.read_object(req).await,
            _ => Err(no_objects()),
        }
    }

    /// Downloads `key` to `dest` through a hidden sibling partial file, renamed into place only
    /// once complete; the session's cancel handle stops it. S3 only; every other engine is
    /// `Remote(Unsupported)`.
    #[cfg_attr(not(feature = "s3"), allow(unused_variables))] // only S3 reads them
    pub async fn download_object(
        &mut self,
        key: &ObjectKey,
        dest: &Path,
        opts: DownloadOptions,
    ) -> Result<DownloadReport, DownloadError> {
        match &mut self.inner {
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.download_object(key, dest, &opts).await,
            _ => Err(DownloadError::Remote(no_objects())),
        }
    }

    /// The server's `COMMAND DOCS` for completion, sorted by name. Redis only; refused inside
    /// `MULTI`, and every other engine is `Unsupported`.
    pub async fn command_docs(&mut self) -> Result<Vec<CommandDoc>, KeyBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.command_docs().await,
            _ => Err(KeyBrowseError::Unsupported {
                reason: "only a Redis session has command docs".to_owned(),
            }),
        }
    }

    /// One page of `req.key`'s value in the columns its kind reads as, leaving the session's
    /// own DB where it was. Redis only; refused inside `MULTI`, and every other engine is
    /// `Unsupported`.
    #[cfg_attr(not(feature = "redis"), allow(unused_variables))] // only Redis reads it
    pub async fn read_key(&mut self, req: &KeyRead) -> Result<KeyValuePage, KeyBrowseError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.read_key(req).await,
            _ => Err(KeyBrowseError::Unsupported {
                reason: "only a Redis session has keys to browse".to_owned(),
            }),
        }
    }

    /// One page of messages from `r.source`: browsed either way, or followed forward. Redis
    /// only; every other engine is `Unsupported`.
    #[cfg_attr(not(feature = "redis"), allow(unused_variables))] // only Redis reads it
    pub async fn read_messages(&mut self, r: &MessageRead) -> Result<MessagePage, MessageError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.read_messages(r).await,
            _ => Err(no_streams()),
        }
    }

    /// The consumer groups of stream `s`.
    #[cfg_attr(not(feature = "redis"), allow(unused_variables))] // only Redis reads it
    pub async fn stream_groups(&mut self, s: &SourceRef) -> Result<Vec<GroupInfo>, MessageError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.stream_groups(s).await,
            _ => Err(no_streams()),
        }
    }

    /// One page of `group`'s delivered and unacknowledged messages of stream `s`, forward from
    /// `from`.
    #[cfg_attr(not(feature = "redis"), allow(unused_variables))] // only Redis reads it
    pub async fn pending(
        &mut self,
        s: &SourceRef,
        group: &str,
        from: Position,
        want: u32,
    ) -> Result<MessagePage, MessageError> {
        match &mut self.inner {
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.pending(s, group, from, want).await,
            _ => Err(no_streams()),
        }
    }

    /// For each of `columns`, the column of `rel` it reads, or None when it is computed or
    /// reads another table. SQLite and MySQL answer from the columns alone, Postgres with one
    /// catalog query.
    pub async fn source_columns(
        &mut self,
        rel: &RelationRef,
        columns: &[ColumnInfo],
    ) -> Result<Vec<Option<String>>, IntrospectError> {
        match &mut self.inner {
            SessionInner::Sqlite(_) => Ok(crate::sources::named_source_columns(rel, columns)
                .unwrap_or_else(|| vec![None; columns.len()])),
            SessionInner::Postgres(d) => crate::sources::pg_source_columns(d, rel, columns).await,
            SessionInner::Mysql(d) => Ok(crate::mysql::catalog::source_columns(
                rel,
                columns,
                d.fold_names(),
            )),
            SessionInner::Mssql(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Ok(vec![None; columns.len()]),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Ok(vec![None; columns.len()]),
        }
    }

    /// Runs `request` and returns its output: `prepare_explain` then `PendingExplain::run`.
    pub async fn explain(
        &mut self,
        request: &ExplainRequest,
    ) -> Result<ExplainOutput, ExecuteError> {
        self.prepare_explain(request).await?.run().await
    }

    /// Re-checks `request` as `explain_sql` does and settles the session, which spends every
    /// earlier cancel. A request that fails the check is refused unsent and settles nothing, as
    /// `ExecuteError::Unsupported`; of the settle's errors only a lost session or, on Postgres, an
    /// earlier cancel still on its way fails it.
    pub async fn prepare_explain(
        &mut self,
        request: &ExplainRequest,
    ) -> Result<PendingExplain<'_>, ExecuteError> {
        let (sql, form) = self.explain_form(request)?;
        // SQLite only plans, and its worker settles before each request it runs; libSQL
        // settles an owed cursor here, since its explain may ride the held baton.
        if let SessionInner::Postgres(d) = &self.inner {
            d.prepare_explain().await?;
        } else if let SessionInner::Mysql(d) = &mut self.inner {
            d.prepare_explain().await?;
        }
        #[cfg(feature = "libsql")]
        if let SessionInner::Libsql(d) = &mut self.inner {
            Box::pin(d.prepare_explain()).await?;
        }
        Ok(PendingExplain {
            session: self,
            sql,
            form,
        })
    }

    /// Re-checks `request` against this session and returns the exact text it sends.
    pub fn explain_sql(&self, request: &ExplainRequest) -> Result<String, ExecuteError> {
        self.explain_form(request).map(|(sql, _)| sql)
    }

    /// The text `explain_sql` returns and the form it matched. The request's fields are
    /// public, so a request edited after its check must still be one statement, an EXPLAIN,
    /// and on MySQL exactly one of the two forms built for its statement.
    fn explain_form(
        &self,
        request: &ExplainRequest,
    ) -> Result<(String, ExplainMode), ExecuteError> {
        let unsupported = |reason: &str| ExecuteError::Unsupported {
            reason: reason.to_owned(),
        };
        let one = |sql: &str| crate::ranges::statement_ranges(request.engine, sql).len() == 1;
        if !one(&request.sql) {
            return Err(unsupported("an explain runs exactly one statement"));
        }
        if !crate::classify::leading_keyword(request.engine, &request.sql)
            .eq_ignore_ascii_case("EXPLAIN")
        {
            return Err(unsupported("an explain request must hold an EXPLAIN"));
        }
        if let Some(reason) = explain_param_refusal(request.engine, &request.statement) {
            return Err(ExecuteError::Unsupported { reason });
        }
        let (sql, form) = match (&self.inner, request.engine) {
            (SessionInner::Postgres(_), Engine::Postgres)
            | (SessionInner::Sqlite(_), Engine::Sqlite) => (request.sql.clone(), request.mode),
            #[cfg(feature = "libsql")]
            (SessionInner::Libsql(_), Engine::Libsql) => (request.sql.clone(), request.mode),
            (SessionInner::Mysql(d), Engine::Mysql) => {
                let t = request.statement.trim();
                if request.sql == format!("EXPLAIN FORMAT=JSON {t}") {
                    (request.sql.clone(), ExplainMode::Plan)
                } else if request.sql == format!("EXPLAIN ANALYZE FORMAT=TREE {t}") {
                    // ANALYZE runs the statement with no rollback, so it must be a confirmed read.
                    if crate::classify::mysql_classification(t).writes != Writes::No {
                        return Err(unsupported(
                            "ANALYZE runs only statements confirmed to read",
                        ));
                    }
                    let sql = if d.server().flavor == Flavor::Mariadb {
                        format!("ANALYZE FORMAT=JSON {t}")
                    } else {
                        request.sql.clone()
                    };
                    (sql, ExplainMode::Analyze)
                } else {
                    return Err(unsupported("the explain does not match its statement"));
                }
            }
            _ => return Err(another_engine()),
        };
        if !one(&sql) {
            return Err(unsupported("an explain runs exactly one statement"));
        }
        Ok((sql, form))
    }

    /// Runs one statement with bound parameters and returns the rows it changed (matched, on
    /// MySQL). Used only by `apply` on its private session, so it bypasses the script machinery.
    pub(crate) async fn run_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<u64, ExecuteError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => d.run_bound(sql, params).await,
            SessionInner::Postgres(d) => d.run_bound(sql, params).await,
            SessionInner::Mysql(d) => d.run_bound(sql, params).await,
            SessionInner::Mssql(_) => Err(bound_unsupported()),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Err(bound_unsupported()),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Err(bound_unsupported()),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Err(bound_unsupported()),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(bound_unsupported()),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Err(bound_unsupported()),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(bound_unsupported()),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Err(bound_unsupported()),
        }
    }

    /// Runs a bound statement and returns its rows as a browse reads their values: SQLite
    /// renders numbers as the grid does; on Postgres every result column must be text.
    pub(crate) async fn query_bound(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<EditValue>>, ExecuteError> {
        match &mut self.inner {
            SessionInner::Sqlite(d) => d.query_bound(sql, params).await,
            SessionInner::Postgres(d) => Ok(d
                .query_bound(sql, params)
                .await?
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|v| v.map_or(EditValue::Null, EditValue::Text))
                        .collect()
                })
                .collect()),
            SessionInner::Mysql(d) => d.query_bound(sql, params).await,
            SessionInner::Mssql(_) => Err(bound_unsupported()),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Err(bound_unsupported()),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Err(bound_unsupported()),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Err(bound_unsupported()),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Err(bound_unsupported()),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Err(bound_unsupported()),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Err(bound_unsupported()),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Err(bound_unsupported()),
        }
    }

    /// Runs a bound statement like `query_bound`, keeping each value's storage class where the
    /// engine records one: SQLite gives numbers as Number; every other engine gives text.
    pub(crate) async fn query_bound_classed(
        &mut self,
        sql: &str,
        params: &[Param],
    ) -> Result<Vec<Vec<SortValue>>, ExecuteError> {
        if let SessionInner::Sqlite(d) = &mut self.inner {
            return d.query_bound_classed(sql, params).await;
        }
        let rows = self.query_bound(sql, params).await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|v| match v {
                        EditValue::Null => SortValue::Null,
                        EditValue::Text(t) => SortValue::Text(t),
                        EditValue::Bytes(b) => SortValue::Bytes(b),
                        EditValue::Default => unreachable!("a result row never holds DEFAULT"),
                    })
                    .collect()
            })
            .collect())
    }

    /// The `(Level, Message)` rows of `SHOW WARNINGS` after the last bound statement on MySQL;
    /// empty when that statement left none, and always empty on other engines.
    pub(crate) async fn bound_warnings(&mut self) -> Result<Vec<(String, String)>, ExecuteError> {
        match &mut self.inner {
            SessionInner::Mysql(d) => d.bound_warnings().await,
            SessionInner::Sqlite(_) | SessionInner::Postgres(_) | SessionInner::Mssql(_) => {
                Ok(Vec::new())
            }
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(_) => Ok(Vec::new()),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => Ok(Vec::new()),
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => Ok(Vec::new()),
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => Ok(Vec::new()),
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => Ok(Vec::new()),
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => Ok(Vec::new()),
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => Ok(Vec::new()),
        }
    }

    /// Whether the session is inside a transaction block, as the engine last reported it.
    /// Exact once the session owes nothing: a truncated read's own report arrives when the
    /// session settles. `Unknown` on an engine without manual transactions.
    pub fn transaction_state(&mut self) -> TxnState {
        match self.txn_driver() {
            Some(TxnDriver::Postgres(d)) => d.transaction_state(),
            Some(TxnDriver::Sqlite(d)) => d.transaction_state(),
            Some(TxnDriver::Mysql(d)) => d.transaction_state(),
            Some(TxnDriver::Mssql(d)) => d.transaction_state(),
            #[cfg(feature = "duckdb")]
            Some(TxnDriver::Duckdb(d)) => d.transaction_state(),
            None => TxnState::Unknown,
        }
    }

    /// What to say of the open MySQL or MariaDB transaction, or the one the session was lost with,
    /// when a rollback need not have undone all it wrote; see [`ExecuteError::lost_block`]. Always
    /// None on other engines.
    pub fn lost_block(&self) -> Option<&'static str> {
        self.unconfirmed.lost_block()
    }

    /// Why Dbento itself ended the session, when no transaction was lost with it: an earlier stop
    /// could still have hit the next statement. Always None on engines other than Postgres.
    pub fn ended_for_stop(&self) -> Option<ExecuteError> {
        let ended = matches!(&self.inner, SessionInner::Postgres(d) if d.ended_for_stop());
        ended.then(ExecuteError::ended_for_stop)
    }

    /// Opens a transaction block. Refused on an engine without manual transactions, then on a
    /// read-only or AI session, then when a block is already open.
    pub async fn begin(&mut self) -> Result<(), TxnError> {
        let read_only = self.read_only.is_some() || self.ai_session;
        let driver = self.txn_driver().ok_or(TxnError::Unsupported)?;
        if read_only {
            return Err(TxnError::ReadOnly);
        }
        let begun = match driver {
            TxnDriver::Postgres(d) => d.begin().await,
            TxnDriver::Sqlite(d) => d.begin().await,
            TxnDriver::Mysql(d) => d.begin().await,
            TxnDriver::Mssql(d) => d.begin().await,
            #[cfg(feature = "duckdb")]
            TxnDriver::Duckdb(d) => d.begin().await,
        };
        self.unconfirmed.settled_txn(begun)
    }

    /// Commits the open transaction block; a failed block is refused without sending anything. On
    /// Postgres so is one that an earlier cancel could still hit, with
    /// [`ExecuteError::StopPending`]; the transaction stays open.
    pub async fn commit(&mut self) -> Result<(), TxnError> {
        let sent = self.unconfirmed.commit_sent();
        let committed = match self.txn_driver().ok_or(TxnError::Unsupported)? {
            TxnDriver::Postgres(d) => d.commit(&sent).await,
            TxnDriver::Sqlite(d) => d.commit(&sent).await,
            TxnDriver::Mysql(d) => d.commit(&sent).await,
            TxnDriver::Mssql(d) => d.commit(&sent).await,
            #[cfg(feature = "duckdb")]
            TxnDriver::Duckdb(d) => d.commit(&sent).await,
        };
        self.unconfirmed.committed(committed)
    }

    /// Rolls the open transaction block back, failed or not.
    pub async fn rollback(&mut self) -> Result<(), TxnError> {
        let rolled_back = match self.txn_driver().ok_or(TxnError::Unsupported)? {
            TxnDriver::Postgres(d) => d.rollback().await,
            TxnDriver::Sqlite(d) => d.rollback().await,
            TxnDriver::Mysql(d) => d.rollback().await,
            TxnDriver::Mssql(d) => d.rollback().await,
            #[cfg(feature = "duckdb")]
            TxnDriver::Duckdb(d) => d.rollback().await,
        };
        self.unconfirmed.settled_txn(rolled_back)
    }

    /// The driver behind manual transaction control; `None` for an engine without it.
    fn txn_driver(&mut self) -> Option<TxnDriver<'_>> {
        match &mut self.inner {
            SessionInner::Postgres(d) => Some(TxnDriver::Postgres(d)),
            SessionInner::Sqlite(d) => Some(TxnDriver::Sqlite(d)),
            SessionInner::Mysql(d) => Some(TxnDriver::Mysql(d)),
            SessionInner::Mssql(d) => Some(TxnDriver::Mssql(d)),
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => Some(TxnDriver::Duckdb(d)),
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(_) => None,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(_) => None,
            #[cfg(feature = "redis")]
            SessionInner::Redis(_) => None,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(_) => None,
            #[cfg(feature = "s3")]
            SessionInner::S3(_) => None,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(_) => None,
        }
    }

    /// Closes the connection and waits for the engine to let go of it. A truncated write's
    /// unread rows are drained first, so its commit is kept; an error from that drain, or one
    /// an earlier drain left unreported, is returned. Past the drain cap Postgres cancels the
    /// write and returns [`ExecuteError::StoppedAtDrainCap`] once the server confirms the stop,
    /// awaited as `settle` does, the write's own error or `Ok` when it ends first, and otherwise
    /// [`ExecuteError::SessionClosed`]. MySQL kills the statement with `KILL QUERY` and returns
    /// as Postgres does, reading on while its result still arrives, until 2 s with nothing
    /// arriving or 15 s in all once the kill has landed, which may itself take up to 10 s;
    /// SQLite and DuckDB return `StoppedAtDrainCap` for a
    /// write the cap stopped, and [`ExecuteError::SessionClosed`] when it does not stop, its
    /// fate unknown.
    /// A write whose `execute` was dropped is reported as [`Session::settle`] reports it; on
    /// Postgres a read that failed the open transaction is too, if its error was already read
    /// and no rollback or later write took its place. DynamoDB's `AnswerLost` then says that the
    /// session is closed.
    /// Where this says `SessionClosed` for a write whose fate is unknown, the answer is
    /// [`ExecuteError::WriteUnconfirmed`]. On Postgres, MySQL and libSQL, when an earlier
    /// statement's error is still untold as well, one [`ExecuteError::AnswerLost`] tells both. A
    /// stop that Postgres confirmed after such an error is told with it in one
    /// [`ExecuteError::SessionEnded`], or in one `AnswerLost` when either statement, such as a
    /// CALL, may have saved part of its work. If
    /// libSQL can name why the session ended, that error stands after the reason, in
    /// [`ExecuteError::SessionEnded`] where no write's fate is unknown.
    pub async fn close(self) -> Result<(), ExecuteError> {
        let mut unconfirmed = self.unconfirmed;
        let closed = match self.inner {
            SessionInner::Sqlite(d) => d.close().await,
            SessionInner::Postgres(d) => {
                let later_lost = d.later_lost();
                let closed = d.close().await;
                unconfirmed.after_earlier(closed, later_lost.load(Ordering::SeqCst))
            }
            SessionInner::Mysql(d) => {
                let (unseen, later_lost) = (d.end_unseen(), d.later_lost());
                let closed = d.close().await;
                let closed = unconfirmed.after_earlier(closed, later_lost.load(Ordering::SeqCst));
                unconfirmed.unheard(closed, unseen.load(Ordering::SeqCst))
            }
            SessionInner::Mssql(d) => d.close().await,
            #[cfg(feature = "duckdb")]
            SessionInner::Duckdb(d) => d.close().await,
            #[cfg(feature = "surrealdb")]
            SessionInner::Surreal(d) => d.close().await,
            #[cfg(feature = "mongodb")]
            SessionInner::Mongodb(d) => d.close().await,
            #[cfg(feature = "redis")]
            SessionInner::Redis(d) => d.close().await,
            #[cfg(feature = "dynamodb")]
            SessionInner::Dynamodb(d) => d.close().await,
            #[cfg(feature = "s3")]
            SessionInner::S3(d) => d.close().await,
            #[cfg(feature = "libsql")]
            SessionInner::Libsql(d) => {
                let later_lost = d.later_lost();
                let closed = Box::pin(d.close()).await;
                unconfirmed.after_earlier(closed, later_lost.load(Ordering::SeqCst))
            }
        };
        let closed = unconfirmed.before_commit(closed);
        unconfirmed.seen(closed)
    }
}

/// The statements of one script, in order, each prepared only when asked for.
pub struct Script<'s> {
    inner: ScriptInner,
    unconfirmed: &'s mut Unconfirmed,
}

impl ScriptInner {
    /// The session's transaction state as the engine reports it; engines without a tracked
    /// state read `Unknown`.
    fn transaction_state(&self) -> TxnState {
        match self {
            ScriptInner::Postgres(s) => s.transaction_state(),
            ScriptInner::Sqlite(s) => s.transaction_state(),
            ScriptInner::Mysql(s) => s.transaction_state(),
            ScriptInner::Mssql(s) => s.transaction_state(),
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => s.transaction_state(),
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(_) => TxnState::Unknown,
            #[cfg(feature = "mongodb")]
            ScriptInner::Mongodb(_) => TxnState::Unknown,
            #[cfg(feature = "redis")]
            ScriptInner::Redis(_) => TxnState::Unknown,
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(_) => TxnState::Unknown,
            #[cfg(feature = "s3")]
            ScriptInner::S3(_) => TxnState::Unknown,
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(_) => TxnState::Unknown,
        }
    }

    /// See [`Driver::continues`].
    fn continues(&self) -> bool {
        match self {
            ScriptInner::Sqlite(s) => SqliteDriver::continues(s),
            ScriptInner::Postgres(s) => PgDriver::continues(s),
            ScriptInner::Mysql(s) => MysqlDriver::continues(s),
            ScriptInner::Mssql(s) => MssqlDriver::continues(s),
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => DuckDriver::continues(s),
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(s) => SurrealDriver::continues(s),
            #[cfg(feature = "mongodb")]
            ScriptInner::Mongodb(s) => MongoDriver::continues(s),
            #[cfg(feature = "redis")]
            ScriptInner::Redis(s) => RedisSession::continues(s),
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(s) => DynamoSession::continues(s),
            #[cfg(feature = "s3")]
            ScriptInner::S3(s) => S3Session::continues(s),
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(s) => LibsqlDriver::continues(s),
        }
    }

    /// See [`Driver::failed_settling`].
    fn failed_settling(&self) -> bool {
        match self {
            ScriptInner::Sqlite(s) => SqliteDriver::failed_settling(s),
            ScriptInner::Postgres(s) => PgDriver::failed_settling(s),
            ScriptInner::Mysql(s) => MysqlDriver::failed_settling(s),
            ScriptInner::Mssql(s) => MssqlDriver::failed_settling(s),
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => DuckDriver::failed_settling(s),
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(s) => SurrealDriver::failed_settling(s),
            #[cfg(feature = "mongodb")]
            ScriptInner::Mongodb(s) => MongoDriver::failed_settling(s),
            #[cfg(feature = "redis")]
            ScriptInner::Redis(s) => RedisSession::failed_settling(s),
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(s) => DynamoSession::failed_settling(s),
            #[cfg(feature = "s3")]
            ScriptInner::S3(s) => S3Session::failed_settling(s),
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(s) => LibsqlDriver::failed_settling(s),
        }
    }

    /// See [`ResultStream::uncounted`].
    fn uncounted(&self) -> u64 {
        #[cfg(feature = "surrealdb")]
        if let ScriptInner::Surreal(s) = self {
            return s.uncounted();
        }
        0
    }

    /// Whether the session ended under this script. Only libSQL, whose cut replies need it, tells.
    fn ended(&self) -> bool {
        #[cfg(feature = "libsql")]
        if let ScriptInner::Libsql(s) = self {
            return s.ended();
        }
        false
    }
}

impl Script<'_> {
    /// The session's transaction state after the statements run so far; see
    /// [`Session::transaction_state`].
    pub fn transaction_state(&self) -> TxnState {
        self.inner.transaction_state()
    }

    /// See [`ResultStream::uncounted`]; for a statement whose execute failed.
    pub fn uncounted(&self) -> u64 {
        self.inner.uncounted()
    }

    /// Whether the last error of [`next`](Self::next) came while an earlier statement was settled,
    /// so it is not the next statement's own. Only MySQL and MariaDB tell. A session found closed
    /// stays with the next statement.
    pub fn failed_settling(&self) -> bool {
        self.inner.failed_settling()
    }

    /// Prepares the next statement; `None` once the script is done. A statement that fails
    /// to prepare ends the script.
    pub async fn next(&mut self) -> Option<Result<Pending<'_>, ExecuteError>> {
        let prepared = match &mut self.inner {
            ScriptInner::Sqlite(s) => SqliteDriver::prepare_next(s).await,
            ScriptInner::Postgres(s) => PgDriver::prepare_next(s).await,
            ScriptInner::Mysql(s) => MysqlDriver::prepare_next(s).await,
            ScriptInner::Mssql(s) => MssqlDriver::prepare_next(s).await,
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => DuckDriver::prepare_next(s).await,
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(s) => SurrealDriver::prepare_next(s).await,
            #[cfg(feature = "mongodb")]
            ScriptInner::Mongodb(s) => MongoDriver::prepare_next(s).await,
            #[cfg(feature = "redis")]
            ScriptInner::Redis(s) => RedisSession::prepare_next(s).await,
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(s) => DynamoSession::prepare_next(s).await,
            #[cfg(feature = "s3")]
            ScriptInner::S3(s) => S3Session::prepare_next(s).await,
            // Pinned on the heap, like its execute: the describe request would otherwise set the
            // size of every engine's `next`.
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(s) => Box::pin(LibsqlDriver::prepare_next(s)).await,
        };
        self.unconfirmed.at_rest(self.inner.transaction_state());
        let prepared = self.unconfirmed.next(prepared, self.inner.continues())?;
        Some(prepared.map(|prepared| Pending {
            script: &mut self.inner,
            unconfirmed: &mut *self.unconfirmed,
            prepared,
        }))
    }
}

/// A prepared statement, waiting to be executed or skipped.
pub struct Pending<'a> {
    script: &'a mut ScriptInner,
    unconfirmed: &'a mut Unconfirmed,
    prepared: Prepared,
}

impl<'a> Pending<'a> {
    /// The session's transaction state before this statement runs; see
    /// [`Session::transaction_state`]. Exact: `Script::next` settles before it prepares.
    pub fn transaction_state(&self) -> TxnState {
        self.script.transaction_state()
    }

    /// The statement's exact text.
    pub fn sql(&self) -> &str {
        &self.prepared.sql
    }

    /// What the statement does, known before it runs.
    pub fn classification(&self) -> &Classification {
        &self.prepared.classification
    }

    /// Whether stopping or losing this statement could leave changes behind: false for a read,
    /// where the database refuses writes, and for a write that the open transaction undoes.
    pub fn can_persist(&self) -> bool {
        #[cfg(feature = "libsql")]
        if let ScriptInner::Libsql(s) = &*self.script
            && s.undoes_current()
        {
            return false;
        }
        self.unconfirmed.can_persist(
            &self.prepared.sql,
            &self.prepared.classification,
            self.transaction_state(),
        )
    }

    /// How many columns the statement returns, where the engine knows before it runs.
    pub(crate) fn column_count(&self) -> Option<usize> {
        self.prepared.column_count
    }

    /// Whether no statement follows this one in the script. Nothing runs to find out; a
    /// following statement that cannot be prepared yet still counts as following.
    pub async fn is_last(&mut self) -> bool {
        match &mut *self.script {
            ScriptInner::Sqlite(s) => SqliteDriver::is_last(s).await,
            ScriptInner::Postgres(s) => PgDriver::is_last(s).await,
            ScriptInner::Mysql(s) => MysqlDriver::is_last(s).await,
            ScriptInner::Mssql(s) => MssqlDriver::is_last(s).await,
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => DuckDriver::is_last(s).await,
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(s) => SurrealDriver::is_last(s).await,
            #[cfg(feature = "mongodb")]
            ScriptInner::Mongodb(s) => MongoDriver::is_last(s).await,
            #[cfg(feature = "redis")]
            ScriptInner::Redis(s) => RedisSession::is_last(s).await,
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(s) => DynamoSession::is_last(s).await,
            #[cfg(feature = "s3")]
            ScriptInner::S3(s) => S3Session::is_last(s).await,
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(s) => LibsqlDriver::is_last(s).await,
        }
    }

    /// Runs the statement. An error on its first step comes back here; later errors come
    /// from [`ResultStream::next_batch`]. On SQLite, dropping this future stops a read and
    /// lets a write finish. On SQLite, DuckDB and Postgres a dropped write's failure before it
    /// applied is kept for [`Session::settle`] or [`Session::close`]; on Postgres the next
    /// statement runs only once the dropped one has ended. SurrealDB stops a dropped read
    /// and keeps a dropped write's failure the same way, the write running on under the cap.
    /// MongoDB lets a dropped write run on and keeps its failure the same way.
    pub async fn execute(self, limits: Limits) -> Result<ResultStream<'a>, ExecuteError> {
        let state = self.script.transaction_state();
        let Prepared {
            sql,
            classification,
            ..
        } = &self.prepared;
        let persists = self.unconfirmed.sending(sql, classification, state);
        let ran = match &mut *self.script {
            ScriptInner::Sqlite(s) => {
                let ran = SqliteDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Sqlite(stream)))
            }
            ScriptInner::Postgres(s) => {
                let ran = PgDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Postgres(stream)))
            }
            ScriptInner::Mysql(s) => {
                let ran = MysqlDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Mysql(stream)))
            }
            ScriptInner::Mssql(s) => {
                let ran = MssqlDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Mssql(stream)))
            }
            #[cfg(feature = "duckdb")]
            ScriptInner::Duckdb(s) => {
                let ran = DuckDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Duckdb(stream)))
            }
            #[cfg(feature = "surrealdb")]
            ScriptInner::Surreal(s) => {
                let ran = SurrealDriver::execute(s, limits).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Surreal(stream)))
            }
            #[cfg(feature = "mongodb")]
            // Pinned on the heap: its future is several times the size of any SQL engine's, and
            // inline it would set the size of every engine's `execute`.
            ScriptInner::Mongodb(s) => {
                let ran = Box::pin(MongoDriver::execute(s, limits)).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Mongodb(Box::new(stream))))
            }
            #[cfg(feature = "redis")]
            ScriptInner::Redis(s) => {
                let ran = Box::pin(RedisSession::execute(s, limits)).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Redis(Box::new(stream))))
            }
            #[cfg(feature = "dynamodb")]
            ScriptInner::Dynamodb(s) => {
                let ran = Box::pin(DynamoSession::execute(s, limits)).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Dynamodb(Box::new(stream))))
            }
            #[cfg(feature = "s3")]
            ScriptInner::S3(s) => {
                let ran = Box::pin(S3Session::execute(s, limits)).await;
                ran.map(|(columns, stream)| (columns, StreamInner::S3(Box::new(stream))))
            }
            #[cfg(feature = "libsql")]
            ScriptInner::Libsql(s) => {
                let ran = Box::pin(LibsqlDriver::execute(s, limits)).await;
                ran.map(|(columns, stream)| (columns, StreamInner::Libsql(Box::new(stream))))
            }
        };
        let ran = self.unconfirmed.broke_off(ran, self.script.ended());
        let (columns, stream) = self.unconfirmed.ran(ran, persists).inspect_err(|e| {
            let state = self.script.transaction_state();
            self.unconfirmed.failed(e, state);
        })?;
        Ok(ResultStream {
            script: self.script,
            unconfirmed: self.unconfirmed,
            stream,
            columns,
            outcome: None,
            failed: false,
        })
    }

    /// Leaves the statement unrun; the script moves on at the next [`Script::next`].
    pub fn skip(self) {}
}

/// The rows of a running statement, delivered in batches.
pub struct ResultStream<'a> {
    script: &'a mut ScriptInner,
    unconfirmed: &'a mut Unconfirmed,
    stream: StreamInner,
    columns: Vec<ColumnInfo>,
    outcome: Option<Outcome>,
    /// Set once `next_batch` has failed; the stream then reads as ended.
    failed: bool,
}

impl ResultStream<'_> {
    /// The result columns; empty for a statement without rows.
    pub fn columns(&self) -> &[ColumnInfo] {
        &self.columns
    }

    /// How many more statements the server counted in this text than Dbento did, known before
    /// they have run. Told with the first result of a text only, and always 0 on every engine
    /// but SurrealDB.
    pub fn uncounted(&self) -> u64 {
        self.script.uncounted()
    }

    /// The next batch of rows, or `None` once the statement is done.
    pub async fn next_batch(&mut self) -> Result<Option<ResultBatch>, ExecuteError> {
        if self.outcome.is_some() || self.failed {
            return Ok(None);
        }
        let item = match &mut self.stream {
            StreamInner::Sqlite(s) => SqliteDriver::next_event(s).await,
            StreamInner::Postgres(s) => PgDriver::next_event(s).await,
            StreamInner::Mysql(s) => MysqlDriver::next_event(s).await,
            StreamInner::Mssql(s) => MssqlDriver::next_event(s).await,
            #[cfg(feature = "duckdb")]
            StreamInner::Duckdb(s) => DuckDriver::next_event(s).await,
            #[cfg(feature = "surrealdb")]
            StreamInner::Surreal(s) => SurrealDriver::next_event(s).await,
            #[cfg(feature = "mongodb")]
            StreamInner::Mongodb(s) => MongoDriver::next_event(s).await,
            #[cfg(feature = "redis")]
            StreamInner::Redis(s) => RedisSession::next_event(s).await,
            // Pinned on the heap: the SDK's send future nests deep enough to overflow the
            // layout query depth of any caller that holds this future inline.
            #[cfg(feature = "dynamodb")]
            StreamInner::Dynamodb(s) => Box::pin(DynamoSession::next_event(s)).await,
            #[cfg(feature = "s3")]
            StreamInner::S3(s) => Box::pin(S3Session::next_event(s)).await,
            #[cfg(feature = "libsql")]
            StreamInner::Libsql(s) => Box::pin(LibsqlDriver::next_event(s)).await,
        };
        let item = self.unconfirmed.broke_off(item, self.script.ended());
        let item = match self.unconfirmed.seen(item) {
            Ok(i) => i,
            Err(e) => {
                self.failed = true;
                let state = self.script.transaction_state();
                self.unconfirmed.failed(&e, state);
                return Err(e);
            }
        };
        match item {
            StreamItem::Batch(b) => Ok(Some(b)),
            StreamItem::Done(o) => {
                // A cut statement's own end is only known once the session settles.
                if !o.truncated {
                    self.unconfirmed.done();
                    let state = self.script.transaction_state();
                    self.unconfirmed.at_rest(state);
                }
                self.outcome = Some(o);
                Ok(None)
            }
        }
    }

    /// How the statement ended; `Some` once [`next_batch`](Self::next_batch) returned `None`.
    pub fn outcome(&self) -> Option<&Outcome> {
        self.outcome.as_ref()
    }

    /// Resumes a stream parked at its row cap. `more` raises `max_rows` by that many rows;
    /// `None` removes the row cap. `max_bytes` still applies. Errors when the stream is not
    /// parked; it does no I/O, so a connection that died while parked surfaces from the next
    /// `next_batch` instead.
    pub async fn extend(&mut self, more: Option<u64>) -> Result<(), ExtendError> {
        let at_row_cut = self
            .outcome
            .as_ref()
            .is_some_and(|o| o.truncated_by == Some(TruncatedBy::Rows));
        if self.failed || !at_row_cut {
            return Err(ExtendError::NotParked);
        }
        match &mut self.stream {
            StreamInner::Sqlite(s) => SqliteDriver::extend(s, more)?,
            StreamInner::Postgres(s) => PgDriver::extend(s, more)?,
            StreamInner::Mysql(s) => MysqlDriver::extend(s, more)?,
            StreamInner::Mssql(s) => MssqlDriver::extend(s, more)?,
            #[cfg(feature = "duckdb")]
            StreamInner::Duckdb(s) => DuckDriver::extend(s, more)?,
            #[cfg(feature = "surrealdb")]
            StreamInner::Surreal(s) => SurrealDriver::extend(s, more)?,
            #[cfg(feature = "mongodb")]
            StreamInner::Mongodb(s) => MongoDriver::extend(s, more)?,
            #[cfg(feature = "redis")]
            StreamInner::Redis(s) => RedisSession::extend(s, more)?,
            #[cfg(feature = "dynamodb")]
            StreamInner::Dynamodb(s) => DynamoSession::extend(s, more)?,
            #[cfg(feature = "s3")]
            StreamInner::S3(s) => S3Session::extend(s, more)?,
            #[cfg(feature = "libsql")]
            StreamInner::Libsql(s) => LibsqlDriver::extend(s, more)?,
        }
        self.outcome = None;
        Ok(())
    }
}

/// An explain whose session `Session::prepare_explain` settled, ready to send its text.
/// Dropped unrun it owes nothing: the next settle spends any cancel issued meanwhile.
#[non_exhaustive]
#[must_use = "a pending explain sends nothing until it runs"]
pub struct PendingExplain<'a> {
    session: &'a mut Session,
    sql: String,
    form: ExplainMode,
}

impl std::fmt::Debug for PendingExplain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingExplain")
            .field("sql", &self.sql)
            .finish_non_exhaustive()
    }
}

impl PendingExplain<'_> {
    /// The exact text `run` sends, the same as `explain_sql` returns.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Sends the explain and returns its output. On Postgres every block it opens is rolled
    /// back, also on error, cancel or drop; on SQLite the statement is only planned. On MySQL a
    /// plan never runs the statement, while ANALYZE runs a confirmed read for real, on MariaDB
    /// through `ANALYZE FORMAT=JSON`. A cancel issued since `prepare_explain` returns
    /// Cancelled; any block opened is rolled back, and a pinned version is restored (by the
    /// next settle when a cancel stopped the SET before it was sent).
    pub async fn run(self) -> Result<ExplainOutput, ExecuteError> {
        let PendingExplain { session, sql, form } = self;
        match (&mut session.inner, form) {
            (SessionInner::Postgres(d), _) => {
                d.explain(&sql).await.map(ExplainOutput::from_postgres)
            }
            (SessionInner::Sqlite(d), _) => {
                let rows = d.explain(&sql).await?;
                Ok(ExplainOutput::from_sqlite(&rows))
            }
            #[cfg(feature = "libsql")]
            (SessionInner::Libsql(d), _) => {
                let rows = Box::pin(d.explain(&sql)).await?;
                Ok(ExplainOutput::from_sqlite(&rows))
            }
            (SessionInner::Mysql(d), form) => {
                // The parser follows the form matched, never the request's public `mode`.
                let maria = d.server().flavor == Flavor::Mariadb;
                // MySQL 9 sessions may print JSON v2, which the plan parser does not read.
                let pin_v1 = form == ExplainMode::Plan && !maria;
                let raw = d.explain(&sql, pin_v1).await?;
                Ok(match (form, maria) {
                    (_, true) => ExplainOutput::from_mariadb_json(raw),
                    (ExplainMode::Plan, false) => ExplainOutput::from_mysql_json(raw),
                    (ExplainMode::Analyze, false) => ExplainOutput::from_mysql_tree(raw),
                })
            }
            _ => Err(another_engine()),
        }
    }
}

/// Stops the session's running statement from any thread. Settle, and the prepare step of a
/// statement or an explain, spends earlier cancels; one issued after that stops the statement
/// or explain before it is sent. The fallback cancel paths and a cancel slower than the
/// settle's wait are not fenced this way.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct CancelHandle {
    inner: CancelInner,
}

#[derive(Debug, Clone)]
enum CancelInner {
    Sqlite(Arc<SqliteCancel>),
    Postgres(Arc<PgCancel>),
    Mysql(Arc<MysqlCancel>),
    Mssql(Arc<MssqlCancel>),
    #[cfg(feature = "duckdb")]
    Duckdb(Arc<DuckCancel>),
    #[cfg(feature = "surrealdb")]
    Surreal(Arc<SurrealCancel>),
    #[cfg(feature = "mongodb")]
    Mongodb(Arc<MongoCancel>),
    #[cfg(feature = "redis")]
    Redis(Arc<RedisCancel>),
    #[cfg(feature = "dynamodb")]
    Dynamodb(Arc<DynamoCancel>),
    #[cfg(feature = "s3")]
    S3(Arc<AwsCancel>),
    #[cfg(feature = "libsql")]
    Libsql(Arc<LibsqlCancel>),
}

impl CancelHandle {
    pub(crate) fn sqlite(cancel: Arc<SqliteCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Sqlite(cancel),
        }
    }

    pub(crate) fn postgres(cancel: Arc<PgCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Postgres(cancel),
        }
    }

    pub(crate) fn mysql(cancel: Arc<MysqlCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Mysql(cancel),
        }
    }

    pub(crate) fn mssql(cancel: Arc<MssqlCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Mssql(cancel),
        }
    }

    #[cfg(feature = "surrealdb")]
    pub(crate) fn surreal(cancel: Arc<SurrealCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Surreal(cancel),
        }
    }

    #[cfg(feature = "duckdb")]
    pub(crate) fn duckdb(cancel: Arc<DuckCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Duckdb(cancel),
        }
    }

    #[cfg(feature = "mongodb")]
    pub(crate) fn mongo(cancel: Arc<MongoCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Mongodb(cancel),
        }
    }

    #[cfg(feature = "redis")]
    pub(crate) fn redis(cancel: Arc<RedisCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Redis(cancel),
        }
    }

    #[cfg(feature = "dynamodb")]
    pub(crate) fn dynamo(cancel: Arc<DynamoCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Dynamodb(cancel),
        }
    }

    #[cfg(feature = "s3")]
    pub(crate) fn s3(cancel: Arc<AwsCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::S3(cancel),
        }
    }

    #[cfg(feature = "libsql")]
    pub(crate) fn libsql(cancel: Arc<LibsqlCancel>) -> Self {
        CancelHandle {
            inner: CancelInner::Libsql(cancel),
        }
    }

    /// Best effort; never blocks. A Postgres cancel runs on the runtime that opened the
    /// session, so once that runtime has shut down this does nothing.
    pub fn cancel(&self) {
        match &self.inner {
            CancelInner::Sqlite(c) => c.cancel(),
            CancelInner::Postgres(c) => c.cancel(),
            CancelInner::Mysql(c) => c.cancel(),
            CancelInner::Mssql(c) => c.cancel(),
            #[cfg(feature = "duckdb")]
            CancelInner::Duckdb(c) => c.cancel(),
            #[cfg(feature = "surrealdb")]
            CancelInner::Surreal(c) => c.cancel(),
            #[cfg(feature = "mongodb")]
            CancelInner::Mongodb(c) => c.cancel(),
            #[cfg(feature = "redis")]
            CancelInner::Redis(c) => c.cancel(),
            #[cfg(feature = "dynamodb")]
            CancelInner::Dynamodb(c) => c.cancel(),
            #[cfg(feature = "s3")]
            CancelInner::S3(c) => c.cancel(),
            #[cfg(feature = "libsql")]
            CancelInner::Libsql(c) => c.cancel(),
        }
    }

    /// Repeats a cancel for a caller that cannot tell whether the first one reached the running
    /// statement. On libSQL it does nothing to a statement an earlier cancel is stopping already,
    /// whose wait for the server's answer a second [`cancel`](Self::cancel) would cut short; one
    /// stopping for its own timeout is still cut short. On every other engine it is a plain
    /// `cancel`.
    pub fn cancel_unless_stopping(&self) {
        match &self.inner {
            #[cfg(feature = "libsql")]
            CancelInner::Libsql(c) => c.cancel_unless_stopping(),
            CancelInner::Sqlite(_)
            | CancelInner::Postgres(_)
            | CancelInner::Mysql(_)
            | CancelInner::Mssql(_) => self.cancel(),
            #[cfg(feature = "duckdb")]
            CancelInner::Duckdb(_) => self.cancel(),
            #[cfg(feature = "surrealdb")]
            CancelInner::Surreal(_) => self.cancel(),
            #[cfg(feature = "mongodb")]
            CancelInner::Mongodb(_) => self.cancel(),
            #[cfg(feature = "redis")]
            CancelInner::Redis(_) => self.cancel(),
            #[cfg(feature = "dynamodb")]
            CancelInner::Dynamodb(_) => self.cancel(),
            #[cfg(feature = "s3")]
            CancelInner::S3(_) => self.cancel(),
        }
    }
}

/// Bound statements back row edits, which MySQL, SQL Server, DuckDB and MongoDB sessions do not
/// support yet.
fn bound_unsupported() -> ExecuteError {
    ExecuteError::Unsupported {
        reason: "bound statements are not built for this engine yet".to_owned(),
    }
}

fn no_objects() -> ObjectBrowseError {
    ObjectBrowseError::Unsupported {
        reason: "only an S3 session has objects to browse".to_owned(),
    }
}

/// What every engine without streams answers to a message call.
fn no_streams() -> MessageError {
    MessageError::Unsupported {
        reason: "only a Redis session has streams to read".to_owned(),
    }
}

/// `keys` without those whose columns on the browsed side are BIT or FLOAT in `columns`: a
/// browse filtered on such a key would come back empty or wrong. MySQL names ignore case.
fn matchable_mysql_keys(keys: Vec<ForeignKey>, columns: &[ColumnMeta]) -> Vec<ForeignKey> {
    let inexact: Vec<&str> = columns
        .iter()
        .filter(|c| crate::rowedit::mysql_inexact(c))
        .map(ColumnMeta::name)
        .collect();
    keys.into_iter()
        .filter(|k| {
            let own = match k.direction() {
                FkDirection::Outgoing => k.columns(),
                FkDirection::Incoming => k.referenced_columns(),
            };
            !own.iter()
                .any(|c| inexact.iter().any(|i| i.eq_ignore_ascii_case(c)))
        })
        .collect()
}

/// The refusal of a request built for an engine other than the session's.
fn another_engine() -> ExecuteError {
    ExecuteError::Unsupported {
        reason: "the explain was built for another engine".to_owned(),
    }
}

/// Why explain refuses `statement` on `engine` for its placeholders, or `None` to go on.
fn explain_param_refusal(engine: Engine, statement: &str) -> Option<String> {
    if !matches!(engine, Engine::Postgres | Engine::Sqlite) {
        return None;
    }
    // A placeholder would reach the server unbound, so explain refuses it with the reason. An
    // unread statement may hold one too, and is refused with the words a run of it gives.
    match crate::placeholders(engine, statement) {
        Ok(found) if found.is_empty() => None,
        Err(e @ crate::ParamError::Unchecked) => Some(e.to_string()),
        Ok(_) | Err(_) => {
            Some("Explain does not take parameters yet; run the statement instead".to_owned())
        }
    }
}

#[cfg(test)]
mod batch_end_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explain_refuses_an_unread_statement_as_unchecked_not_as_parameterized() {
        let params = "Explain does not take parameters yet; run the statement instead";
        let refusal = |sql| explain_param_refusal(Engine::Postgres, sql);
        assert_eq!(refusal("SELECT $1").as_deref(), Some(params));
        assert_eq!(refusal("SELECT 1"), None);
        assert_eq!(
            explain_param_refusal(Engine::Sqlite, "SELECT ?").as_deref(),
            Some(params)
        );

        crate::parse_stack::fail_next_reads(u32::MAX);
        let unread = refusal("SELECT $1");
        crate::parse_stack::fail_next_reads(0);
        assert_eq!(unread.as_deref(), Some(crate::parse_stack::UNCHECKED));
    }

    #[test]
    fn a_host_key_refusal_names_the_fingerprint_first_and_ends_refusing() {
        let said = |problem| {
            ConnectError::SshHostKeyChanged {
                host: "bastion".into(),
                port: 2222,
                fingerprint: "SHA256:abc".into(),
                file: PathBuf::from("/k"),
                line: 7,
                problem,
            }
            .to_string()
        };
        let head = "the SSH host key of bastion:2222 (SHA256:abc)";
        assert_eq!(
            said(HostKeyProblem::Changed),
            format!("{head} differs from line 7 of /k; refusing")
        );
        assert_eq!(
            said(HostKeyProblem::Revoked),
            format!("{head} is revoked at line 7 of /k; refusing")
        );
        assert_eq!(
            said(HostKeyProblem::Unreadable),
            format!("{head} cannot be checked: line 7 of /k cannot be read; refusing")
        );
    }

    #[test]
    fn only_mysql_says_a_non_transactional_write_may_be_kept() {
        let e = ExecuteError::StoppedAtDrainCap;
        assert_eq!(e.message_for(Engine::Postgres), e.to_string());
        assert!(
            e.message_for(Engine::Mysql)
                .ends_with("may have kept part of its changes")
        );
        assert_eq!(
            ExecuteError::Timeout.message_for(Engine::Mysql),
            "the statement timed out"
        );
    }

    #[test]
    fn a_mysql_statement_that_commits_on_its_own_is_not_called_rolled_back_at_the_cap() {
        let told = |sql| ExecuteError::StoppedAtDrainCap.unsure_write(Engine::Mysql, sql);
        for sql in [
            "CALL p()",
            "/*!50000 CALL p() */",
            "CREATE TABLE n AS SELECT 1",
            "BEGIN NOT ATOMIC INSERT INTO t VALUES (1); SELECT 1; END",
            "IF 1 THEN COMMIT; END IF",
            "EXECUTE s",
            "ANALYZE TABLE t",
            "FLUSH TABLES",
            "SET PASSWORD = 'x'",
        ] {
            assert_eq!(
                told(sql).as_deref(),
                Some(
                    "the statement was still running when the row limit was hit, so it was \
                     stopped; part of its changes may have been saved; check before running it \
                     again"
                ),
                "{sql}"
            );
        }
        for sql in [
            "INSERT INTO t VALUES (1)",
            "REPLACE INTO t VALUES (1)",
            "UPDATE t SET a = 1 WHERE a = 2",
            "DELETE FROM t WHERE a = 1",
        ] {
            let plain = told(sql).unwrap();
            assert!(
                plain.contains("a transactional write was rolled back"),
                "{sql}: {plain}"
            );
        }
        // These engines' words for the cap promise nothing, so they fit every statement.
        for engine in [Engine::Mssql, Engine::Surrealdb, Engine::Libsql] {
            let e = ExecuteError::StoppedAtDrainCap;
            let said = e.message_for_statement(engine, "EXECUTE s");
            assert_eq!(said, e.message_for(engine), "{engine:?}");
        }
    }

    #[test]
    fn a_capped_statement_is_called_rolled_back_only_where_a_stop_surely_undoes_it() {
        let cap = ExecuteError::StoppedAtDrainCap;
        let part = "the statement was still running when the row limit was hit, so it was stopped; \
                    part of its changes may have been saved";
        for (engine, sql) in [
            (Engine::Postgres, "CALL p()"),
            (Engine::Postgres, "DO $$ BEGIN COMMIT; END $$"),
            (Engine::Sqlite, "VACUUM INTO 'copy.db'"),
            (Engine::Duckdb, "INSERT INTO t VALUES (1)"),
        ] {
            assert_eq!(cap.message_for_statement(engine, sql), part, "{sql}");
            let said = cap.unsure_write(engine, sql);
            let want = format!("{part}; check before running it again");
            assert_eq!(said, Some(want), "{sql}");
            assert_eq!(cap.write_fate(engine, sql), WriteFate::Unknown, "{sql}");
        }
        let undone = "the statement was still running when the row limit was hit, so it was stopped \
                      and any writes it made were rolled back";
        for engine in [Engine::Postgres, Engine::Sqlite] {
            let sql = "INSERT INTO t VALUES (1)";
            assert_eq!(cap.message_for_statement(engine, sql), undone, "{engine:?}");
            assert_eq!(cap.unsure_write(engine, sql), None, "{engine:?}");
            assert_eq!(
                cap.write_fate(engine, sql),
                WriteFate::NotSaved,
                "{engine:?}"
            );
        }
        // DuckDB can finish a plain write before it sees the stop, but not one a query waits on.
        #[cfg(feature = "duckdb")]
        {
            let sql = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
            assert_eq!(cap.message_for_statement(Engine::Duckdb, sql), undone);
            assert_eq!(cap.unsure_write(Engine::Duckdb, sql), None);
            assert_eq!(cap.write_fate(Engine::Duckdb, sql), WriteFate::NotSaved);
        }
    }

    const INSERT: &str = "INSERT INTO t VALUES (1)";

    const EVERY_ENGINE: [Engine; 11] = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
        Engine::Mongodb,
        Engine::Surrealdb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
        Engine::Libsql,
    ];

    #[test]
    fn a_database_error_proves_that_nothing_was_saved_only_by_its_engine_or_its_driver() {
        let plain = || ExecuteError::database("1", "refused");
        for engine in EVERY_ENGINE {
            let undoes = match engine {
                Engine::Postgres | Engine::Sqlite | Engine::Duckdb => true,
                Engine::Mysql
                | Engine::Mssql
                | Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3
                | Engine::Libsql => false,
            };
            let fate = |e: ExecuteError| e.write_fate(engine, INSERT);
            let want = if undoes {
                WriteFate::NotSaved
            } else {
                WriteFate::Unknown
            };
            assert_eq!(fate(plain()), want, "{engine:?}");
            assert_eq!(
                fate(plain().saving_nothing()),
                WriteFate::NotSaved,
                "{engine:?}"
            );
            // A doubt beats the proof, whichever the driver told first.
            for doubted in [
                plain().doubting("it may stand"),
                plain().saving_nothing().doubting("it may stand"),
                plain().doubting("it may stand").saving_nothing(),
            ] {
                assert_eq!(fate(doubted), WriteFate::Unknown, "{engine:?}");
            }
        }
        // A procedure keeps what it committed before its error, unless the driver knows better.
        let raised = |e: ExecuteError| e.write_fate(Engine::Postgres, "CALL p()");
        assert_eq!(raised(plain()), WriteFate::Unknown);
        assert_eq!(raised(plain().saving_nothing()), WriteFate::NotSaved);
    }

    /// The server can refuse a write as read-only after the statement had committed another, so
    /// the variant alone proves nothing.
    #[test]
    fn a_read_only_refusal_is_judged_like_any_other_database_error() {
        let plain = || ExecuteError::read_only("no");
        let proven = || plain().saving_nothing();
        let doubted = || ExecuteError::read_only("").doubting("it may stand");
        for engine in EVERY_ENGINE {
            let bare = ExecuteError::database("1", "no").write_fate(engine, INSERT);
            assert_eq!(plain().write_fate(engine, INSERT), bare, "{engine:?}");
            let told = plain().unsure_write(engine, INSERT);
            assert_eq!(told.is_some(), bare == WriteFate::Unknown, "{engine:?}");
            if let Some(told) = told {
                assert!(told.starts_with("read-only session: no; "), "{told}");
                let checks = told.matches("check before running it again").count();
                assert_eq!(checks, 1, "{told}");
            }
            let fate = proven().write_fate(engine, INSERT);
            assert_eq!(fate, WriteFate::NotSaved, "{engine:?}");
            assert_eq!(proven().unsure_write(engine, INSERT), None, "{engine:?}");
            // Its own words tell the doubt, so none is added.
            assert!(doubted().write_unconfirmed());
            assert_eq!(doubted().to_string(), "read-only session: it may stand");
            for e in [doubted(), doubted().saving_nothing()] {
                assert_eq!(e.write_fate(engine, INSERT), WriteFate::Unknown);
                assert_eq!(e.unsure_write(engine, INSERT), None, "{engine:?}");
            }
        }
        let called = plain().write_fate(Engine::Postgres, "CALL p()");
        assert_eq!(called, WriteFate::Unknown);
        let called = proven().write_fate(Engine::Postgres, "CALL p()");
        assert_eq!(called, WriteFate::NotSaved);
    }

    #[test]
    fn an_error_that_is_not_the_databases_takes_no_proof() {
        for e in [
            ExecuteError::Timeout,
            ExecuteError::StoppedAtDrainCap,
            ExecuteError::SessionClosed,
            ExecuteError::WriteUnconfirmed,
            ExecuteError::answer_lost("lost", true),
        ] {
            let e = e.saving_nothing();
            assert_eq!(
                e.write_fate(Engine::Redis, "SET a 1"),
                WriteFate::Unknown,
                "{e}"
            );
        }
    }

    #[test]
    fn every_other_error_tells_the_fate_of_its_write_by_its_kind() {
        let unsupported = || ExecuteError::Unsupported {
            reason: "no".to_owned(),
        };
        let syntax = || ExecuteError::Syntax {
            message: "no".to_owned(),
            offset: 0,
        };
        let control = || ExecuteError::TransactionControl {
            reason: "no".to_owned(),
        };
        let unbound = || ExecuteError::UnboundParameters {
            names: vec!["$1".to_owned()],
        };
        let ended = |reason: &str| ExecuteError::SessionEnded {
            reason: reason.to_owned(),
        };
        for engine in EVERY_ENGINE {
            let held = |stranded| ExecuteError::StopPending { stranded };
            for e in [
                unsupported(),
                syntax(),
                control(),
                unbound(),
                held(false),
                held(true),
            ] {
                let fate = e.write_fate(engine, INSERT);
                assert_eq!(fate, WriteFate::NotSaved, "{engine:?} {e}");
            }
            let applied = ExecuteError::unreadable("not UTF-8", true);
            assert_eq!(applied.write_fate(engine, INSERT), WriteFate::Saved);
            for e in [
                ExecuteError::unreadable("not UTF-8", false),
                ExecuteError::WriteUnconfirmed,
                ExecuteError::ReadOnlyEscaped,
                ExecuteError::answer_lost("lost", false),
                ExecuteError::answer_lost("lost", true),
                ExecuteError::SessionClosed,
                ExecuteError::ResultExpired,
                ExecuteError::IncompleteResult {
                    rows_delivered: 0,
                    began: false,
                },
                ended("the server went away"),
                ended(KEPT_WITHOUT_TRANSACTIONS),
                ended(LOST_BLOCK_UNKNOWN),
            ] {
                let fate = e.write_fate(engine, INSERT);
                assert_eq!(fate, WriteFate::Unknown, "{engine:?} {e}");
            }
            let undone = matches!(engine, Engine::Postgres | Engine::Sqlite);
            for stop in [
                ExecuteError::Cancelled,
                ExecuteError::Timeout,
                ExecuteError::StoppedAtDrainCap,
            ] {
                let want = if undone {
                    WriteFate::NotSaved
                } else {
                    WriteFate::Unknown
                };
                assert_eq!(stop.write_fate(engine, INSERT), want, "{engine:?} {stop}");
            }
        }
        for stop in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            let fate = stop.write_fate(Engine::Postgres, "CALL p()");
            assert_eq!(fate, WriteFate::Unknown, "{stop}");
        }
    }

    #[test]
    fn a_doubt_is_told_exactly_when_the_fate_is_unknown_and_the_error_does_not_say_so() {
        let ended = || ExecuteError::SessionEnded {
            reason: "the server went away".to_owned(),
        };
        let incomplete = || ExecuteError::IncompleteResult {
            rows_delivered: 1,
            began: true,
        };
        for engine in EVERY_ENGINE {
            // Their own words for the cap tell the open outcome, or their driver never raises it.
            let cap_tells = matches!(
                engine,
                Engine::Mssql
                    | Engine::Surrealdb
                    | Engine::Mongodb
                    | Engine::Redis
                    | Engine::Dynamodb
                    | Engine::S3
            );
            for (e, silent) in [
                (ExecuteError::database("1", "refused"), false),
                (
                    ExecuteError::database("1", "refused").saving_nothing(),
                    false,
                ),
                (
                    ExecuteError::database("1", "no").doubting("it may stand"),
                    true,
                ),
                (ExecuteError::Cancelled, false),
                (ExecuteError::Timeout, false),
                (ExecuteError::StoppedAtDrainCap, cap_tells),
                (ExecuteError::unreadable("not UTF-8", true), false),
                (ExecuteError::unreadable("not UTF-8", false), false),
                (ExecuteError::WriteUnconfirmed, true),
                (ExecuteError::ReadOnlyEscaped, true),
                (ExecuteError::answer_lost("lost", true), true),
                (ExecuteError::SessionClosed, true),
                (ended(), true),
                (incomplete(), true),
                (ExecuteError::ResultExpired, true),
            ] {
                let unknown = e.write_fate(engine, INSERT) == WriteFate::Unknown;
                let told = e.unsure_write(engine, INSERT);
                assert_eq!(
                    told.is_some(),
                    unknown && !silent,
                    "{engine:?} {e}: {told:?}"
                );
                if let Some(told) = told {
                    let checks = told.matches("check before running it again").count();
                    assert_eq!(checks, 1, "{engine:?}: {told}");
                }
            }
        }
    }

    #[test]
    fn an_unproven_database_error_says_in_its_engines_words_what_may_stand() {
        let part = "refused; part or all of it may have been saved, so check before running it \
                    again";
        let whole = "refused; the write may or may not have committed, so check before running it \
                     again";
        for (engine, want) in [
            (Engine::Mssql, part),
            (Engine::Libsql, part),
            (Engine::Mongodb, part),
            (Engine::Redis, part),
            (Engine::Dynamodb, part),
            (Engine::S3, part),
            (Engine::Surrealdb, whole),
        ] {
            let e = ExecuteError::database("1", "refused");
            assert_eq!(e.unsure_write(engine, INSERT).as_deref(), Some(want));
            assert_eq!(e.saving_nothing().unsure_write(engine, INSERT), None);
        }
    }

    #[test]
    fn no_libsql_code_proves_that_nothing_was_saved_without_the_driver() {
        for other in [
            ExecuteError::database("SQL_PARSE_ERROR", "no"),
            ExecuteError::database("HTTP 500", "no"),
            ExecuteError::database("HTTP 429", "Too many concurrent requests"),
            ExecuteError::database("SQLITE_CONSTRAINT", "no"),
            ExecuteError::Cancelled,
            ExecuteError::WriteUnconfirmed,
        ] {
            let fate = other.write_fate(Engine::Libsql, INSERT);
            assert_eq!(fate, WriteFate::Unknown, "{other}");
        }
    }

    #[test]
    fn a_mysql_error_leaves_a_write_in_doubt_unless_the_server_proved_it_never_ran() {
        let insert = "INSERT INTO t VALUES (1), (1)";
        let kept = "no; the server may have kept part of it, for example in a table without \
                    transactions, so check before running it again";
        for code in ["1062", "1064", "1146", "1054", "1213"] {
            for proved in [false, true] {
                let mut e = ExecuteError::database(code, "no");
                if proved {
                    e = e.saving_nothing();
                }
                let want = (!proved).then_some(kept);
                assert_eq!(
                    e.unsure_write(Engine::Mysql, insert).as_deref(),
                    want,
                    "{code}"
                );
                let fate = if proved {
                    WriteFate::NotSaved
                } else {
                    WriteFate::Unknown
                };
                assert_eq!(e.write_fate(Engine::Mysql, insert), fate, "{code}");
            }
        }
        // The error tells its own doubt, so nothing is added.
        let told = ExecuteError::database("1062", "no").doubting("it may stand");
        assert_eq!(told.unsure_write(Engine::Mysql, insert), None);
    }

    #[test]
    fn a_statement_held_back_for_a_stop_keeps_the_session_and_says_what_helps() {
        for (stranded, help) in [
            (
                false,
                "try again in a moment (an open transaction can still be rolled back)",
            ),
            (true, "commit or roll back this transaction"),
        ] {
            let e = ExecuteError::StopPending { stranded };
            let said = e.message_for(Engine::Postgres);
            assert!(said.contains("this was not sent"), "{said}");
            assert!(said.ends_with(help), "{said}");
            assert!(!e.closes_session() && !e.write_unconfirmed(), "{said}");
            assert_eq!(e.unsure_write(Engine::Postgres, "CALL p()"), None);
        }
    }

    #[test]
    fn two_errors_told_as_one_keep_the_later_ones_code() {
        let earlier = ExecuteError::database("1644", "too late");
        let both = ExecuteError::database("1205", "lock wait").behind(&earlier);
        let want = "an earlier statement failed: too late (1644); lock wait";
        assert!(
            matches!(&both, ExecuteError::Database { code, message, .. }
                if code == "1205" && message == want),
            "{both:?}"
        );
        let lost = ExecuteError::answer_lost("interrupted", true).behind(&earlier);
        let want = "an earlier statement failed: too late (1644); interrupted";
        assert!(
            matches!(&lost, ExecuteError::AnswerLost { reason, .. } if reason == want),
            "the warning would stand twice: {lost:?}"
        );
        for (later, open) in [
            (ExecuteError::Cancelled, true),
            (ExecuteError::StoppedAtDrainCap, false),
        ] {
            let want = format!("an earlier statement failed: too late (1644); {later}");
            let both = later.behind(&earlier);
            assert!(
                matches!(&both, ExecuteError::AnswerLost { reason, session_open, .. }
                    if *reason == want && *session_open == open),
                "{both:?}"
            );
        }
    }

    #[test]
    fn two_errors_told_as_one_keep_the_earlier_ones_doubt() {
        let told = |earlier: ExecuteError| {
            ExecuteError::database("1146", "no table")
                .saving_nothing()
                .behind(&earlier)
        };
        for (earlier, doubt) in [
            (ExecuteError::database("1644", "too late"), false),
            (ExecuteError::Timeout, false),
            (
                ExecuteError::database("9", "cut").doubting("part may stand"),
                true,
            ),
            (ExecuteError::answer_lost("gone", true), true),
        ] {
            let both = told(earlier);
            assert_eq!(both.write_unconfirmed(), doubt, "{both:?}");
            assert_eq!(
                both.write_fate(Engine::Mysql, INSERT),
                WriteFate::Unknown,
                "the proof is about the later statement only: {both:?}"
            );
        }
    }

    #[test]
    fn a_lost_answer_keeps_its_reason_and_says_to_check() {
        let warning = "the database never confirmed the last write, so it may or may not have \
                       been saved; check the data before running it again";
        let open = ExecuteError::answer_lost("dispatch failure", true);
        assert_eq!(open.to_string(), format!("dispatch failure; {warning}"));
        let closed = ExecuteError::answer_lost("the connection was lost", false);
        assert_eq!(
            closed.to_string(),
            format!("the session is closed: the connection was lost; {warning}")
        );
        for e in [open, closed] {
            for engine in [Engine::Redis, Engine::Surrealdb, Engine::Dynamodb] {
                assert_eq!(e.message_for(engine), e.to_string());
            }
        }
    }

    #[test]
    fn a_session_that_ended_in_doubt_adds_no_other_doubt_to_its_reason() {
        let e = ExecuteError::ended_in_doubt("a CALL may stand; a stop");
        assert_eq!(
            e.to_string(),
            "the session is closed: a CALL may stand; a stop"
        );
        assert!(e.closes_session() && e.write_unconfirmed(), "{e:?}");
    }

    #[test]
    fn a_lost_answer_closes_the_session_only_when_it_says_so() {
        assert!(ExecuteError::answer_lost("lost", false).closes_session());
        assert!(!ExecuteError::answer_lost("lost", true).closes_session());
    }

    #[test]
    fn an_escape_closes_the_session_and_leaves_its_write_in_doubt() {
        let e = ExecuteError::ReadOnlyEscaped;
        assert!(e.closes_session() && e.write_unconfirmed());
        let text = "The statement ended the read-only transaction Dbento ran it in, so it may \
                    have changed data. The session was closed. Check the data.";
        assert_eq!(e.to_string(), text);
        assert_eq!(e.message_for(Engine::Mysql), text);
        // It tells the doubt itself, so nothing is added for the write.
        assert_eq!(e.unsure_write(Engine::Mysql, "CALL p()"), None);
    }

    #[test]
    fn only_a_write_nobody_confirmed_is_unconfirmed() {
        assert!(ExecuteError::WriteUnconfirmed.write_unconfirmed());
        for open in [true, false] {
            assert!(ExecuteError::answer_lost("lost", open).write_unconfirmed());
        }
        for e in [
            ExecuteError::SessionClosed,
            ExecuteError::SessionEnded {
                reason: "lost".into(),
            },
            ExecuteError::StoppedAtDrainCap,
            ExecuteError::Timeout,
            ExecuteError::database("transport", "dispatch failure"),
        ] {
            assert!(!e.write_unconfirmed(), "{e}");
        }
        // The error tells the doubt itself, so nothing is added for the write.
        for (message, want) in [("", "it may stand"), ("no", "no; it may stand")] {
            let e = ExecuteError::database("1", message).doubting("it may stand");
            assert!(e.write_unconfirmed() && !e.closes_session(), "{e}");
            assert_eq!(e.to_string(), format!("{want} (1)"));
            assert_eq!(e.unsure_write(Engine::Postgres, "CALL p()"), None);
        }
    }

    #[test]
    fn mongodb_says_the_server_may_go_on_without_calling_it_a_write() {
        assert_eq!(
            ExecuteError::Timeout.message_for(Engine::Mongodb),
            "the statement timed out"
        );
        assert_eq!(
            ExecuteError::Cancelled.message_for(Engine::Mongodb),
            "the statement was cancelled here; the server may keep running it until it ends or \
             hits the time limit"
        );
    }

    #[test]
    fn a_cancelled_write_says_it_may_be_kept_unless_it_surely_saved_nothing() {
        const UNSURE: &str =
            "; the write may or may not have committed, so check before running it again";
        let insert = "INSERT INTO t VALUES (1)";
        for engine in [Engine::Postgres, Engine::Sqlite] {
            assert_eq!(ExecuteError::cancelled_write(engine, insert), None);
        }
        assert_eq!(
            ExecuteError::cancelled_write(Engine::Postgres, "CALL p()"),
            Some(format!("the statement was cancelled{UNSURE}"))
        );
        for engine in [
            Engine::Duckdb,
            Engine::Mysql,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
        ] {
            let lead = ExecuteError::Cancelled.message_for(engine);
            assert_eq!(
                ExecuteError::cancelled_write(engine, insert),
                Some(format!("{lead}{UNSURE}")),
                "{engine:?}"
            );
        }
        // libSQL's own words already say that the write may stand and to check first.
        assert_eq!(
            ExecuteError::cancelled_write(Engine::Libsql, insert),
            Some(ExecuteError::Cancelled.message_for(Engine::Libsql))
        );
    }

    #[test]
    fn the_sql_server_drain_cap_text_names_any_cut_short_or_abandoned_result() {
        let text = ExecuteError::StoppedAtDrainCap.message_for(Engine::Mssql);
        assert!(
            text.contains("cut short or abandoned") && !text.contains("row limit"),
            "{text}"
        );
        assert!(text.contains("keep what they wrote"), "{text}");
    }

    #[test]
    fn the_surrealdb_drain_cap_text_says_earlier_statements_stand() {
        let text = ExecuteError::StoppedAtDrainCap.message_for(Engine::Surrealdb);
        assert!(text.contains("earlier statements"), "{text}");
        assert!(text.contains("socket was closed"), "{text}");
    }

    #[test]
    fn dynamodb_leaves_the_doubt_about_a_write_out_of_a_reads_timeout() {
        let text = ExecuteError::Timeout.message_for(Engine::Dynamodb);
        assert_eq!(text, "the statement timed out");
    }

    #[test]
    fn a_write_is_in_doubt_after_a_stop_or_an_unreadable_value_unless_its_fate_is_known() {
        const UNSURE: &str =
            "; the write may or may not have committed, so check before running it again";
        let insert = "INSERT INTO t VALUES (1)";
        let unread = |applied| ExecuteError::unreadable("not UTF-8", applied);
        for engine in [
            Engine::Postgres,
            Engine::Sqlite,
            Engine::Duckdb,
            Engine::Mysql,
            Engine::Mssql,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
            Engine::Libsql,
        ] {
            let atomic = matches!(engine, Engine::Postgres | Engine::Sqlite);
            for stop in [ExecuteError::Cancelled, ExecuteError::Timeout] {
                let said = stop.message_for(engine);
                // These two say themselves that the write may stand.
                let suffix = if engine == Engine::Libsql {
                    ""
                } else if engine == Engine::Mssql {
                    "; check before running it again"
                } else {
                    UNSURE
                };
                let want = (!atomic).then(|| format!("{said}{suffix}"));
                assert_eq!(stop.unsure_write(engine, insert), want, "{engine:?} {stop}");
            }
            assert_eq!(
                unread(false).unsure_write(engine, insert),
                Some(format!("cannot read the result: not UTF-8{UNSURE}")),
                "{engine:?}"
            );
            for told in [
                unread(true),
                ExecuteError::WriteUnconfirmed,
                ExecuteError::answer_lost("lost", false),
                ExecuteError::SessionClosed,
                ExecuteError::Unsupported {
                    reason: "no".to_owned(),
                },
            ] {
                assert_eq!(told.unsure_write(engine, insert), None, "{engine:?} {told}");
            }
            let cap = ExecuteError::StoppedAtDrainCap;
            let said = cap.message_for(engine);
            let want = match engine {
                Engine::Mysql => Some(format!("{said}; check before running it again")),
                Engine::Libsql => Some(said),
                Engine::Duckdb => Some(
                    "the statement was still running when the row limit was hit, so it was \
                     stopped; part of its changes may have been saved; check before running it \
                     again"
                        .to_owned(),
                ),
                Engine::Postgres
                | Engine::Sqlite
                | Engine::Mssql
                | Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3 => None,
            };
            assert_eq!(cap.unsure_write(engine, insert), want, "{engine:?}");
            // Only these undo the whole statement on every error.
            let refused = ExecuteError::database("1", "refused").unsure_write(engine, insert);
            let undone = atomic || engine == Engine::Duckdb;
            assert_eq!(refused.is_none(), undone, "{engine:?}");
        }
        for sql in [
            "CALL p()",
            "DO $$ BEGIN END $$",
            "CREATE INDEX CONCURRENTLY i ON t (a)",
            "VACUUM",
        ] {
            assert_eq!(
                ExecuteError::Timeout.unsure_write(Engine::Postgres, sql),
                Some(format!("the statement timed out{UNSURE}")),
                "{sql}"
            );
            // What it committed before its error stays.
            let raised = ExecuteError::database("P0001", "stopped half way");
            assert_eq!(
                raised.unsure_write(Engine::Postgres, sql),
                Some(format!("stopped half way{UNSURE}")),
                "{sql}"
            );
        }
    }

    #[test]
    fn a_reply_surrealdb_cannot_send_or_dbento_cannot_read_leaves_a_write_in_doubt() {
        let insert = "CREATE t:1";
        for code in ["reply", "-32700"] {
            let e = ExecuteError::database(code, "no value");
            let said = e.unsure_write(Engine::Surrealdb, insert);
            let want = "no value; the write may or may not have committed, so check before \
                        running it again";
            assert_eq!(said.as_deref(), Some(want), "{code}");
        }
    }

    #[test]
    fn libsql_says_a_dropped_request_stops_the_statement_and_when_the_session_ends() {
        for e in [
            ExecuteError::Cancelled,
            ExecuteError::Timeout,
            ExecuteError::StoppedAtDrainCap,
        ] {
            let m = e.message_for(Engine::Libsql);
            assert!(m.starts_with(&e.to_string()), "{m}");
            assert!(
                m.contains("closing the request stops a statement still running on the server"),
                "{m}"
            );
            assert!(
                m.contains(
                    "a read outside a transaction, or a statement stopped before it was sent, keeps \
                     the session, unless it was stopped while being prepared inside a \
                     transaction; anything else ended it"
                ),
                "{m}"
            );
            assert!(
                m.contains(
                    "an open transaction is rolled back, but a COMMIT, or a write outside a \
                     transaction, may already have finished and then keeps its changes; check \
                     before running it again"
                ),
                "{m}"
            );
        }
    }

    #[test]
    fn redis_says_a_timeout_or_cancel_closed_the_connection() {
        for e in [ExecuteError::Timeout, ExecuteError::Cancelled] {
            let text = e.message_for(Engine::Redis);
            assert!(text.contains("connection was closed"), "{text}");
            assert_ne!(text, e.message_for(Engine::Postgres));
        }
    }

    #[test]
    fn a_certificate_refusal_names_its_ca_line_and_ends_refusing() {
        let said = |problem| {
            ConnectError::SshHostKeyChanged {
                host: "bastion".into(),
                port: 2222,
                fingerprint: "SHA256:abc".into(),
                file: PathBuf::from("/k"),
                line: 7,
                problem,
            }
            .to_string()
        };
        let head = "the SSH host key of bastion:2222 (SHA256:abc)";
        let ca = "has a certificate from the CA at line 7 of /k";
        for (problem, tail) in [
            (
                HostKeyProblem::RevokedCa,
                "is signed by a CA revoked at line 7 of /k; refusing".to_owned(),
            ),
            (
                HostKeyProblem::CertExpired,
                format!("{ca}, but it has expired; refusing"),
            ),
            (
                HostKeyProblem::CertNotYetValid,
                format!("{ca}, but it is not valid yet (check this computer's clock); refusing"),
            ),
            (
                HostKeyProblem::CertWrongPrincipal,
                format!("{ca}, but it is not issued for bastion; refusing"),
            ),
            (
                HostKeyProblem::CertNotHost,
                format!("{ca}, but it is a user certificate, not a host certificate; refusing"),
            ),
            (
                HostKeyProblem::CertUnknownOption,
                format!("{ca} with a critical option Dbento does not know; refusing"),
            ),
            (
                HostKeyProblem::CertUntrustedCa,
                "has a certificate that the CA at line 7 of /k did not sign; refusing".to_owned(),
            ),
            (
                HostKeyProblem::CertSha1Signature,
                format!(
                    "{ca} signed with ssh-rsa (SHA-1), which OpenSSH no longer accepts; refusing"
                ),
            ),
        ] {
            assert_eq!(said(problem), format!("{head} {tail}"), "{problem:?}");
        }
    }

    #[test]
    fn prompt_failures_name_the_login_and_its_place() {
        let unavailable = ConnectError::SshPromptUnavailable {
            login: "ops@bastion:22".into(),
            hop: Some((1, 2)),
            tried: "key /k: rejected".into(),
        };
        assert_eq!(
            unavailable.to_string(),
            "SSH login to ops@bastion:22 (jump host 1 of 2) needs typed answers (keyboard-interactive) and nothing here can ask for them"
        );
        let cancelled = ConnectError::SshPromptCancelled {
            login: "app@db:22".into(),
            hop: None,
        };
        assert_eq!(
            cancelled.to_string(),
            "SSH login to app@db:22 was cancelled at the server's prompt"
        );
        let timed = ConnectError::SshPromptTimedOut {
            login: "app@db:22".into(),
            hop: None,
        };
        assert_eq!(
            timed.to_string(),
            "SSH login to app@db:22 timed out at the server's prompt"
        );
    }

    #[tokio::test]
    async fn behind_ssh_the_proxy_password_rides_the_link_and_the_database_stays_on_it() {
        use crate::workspace::Workspace;
        use std::path::Path;
        let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.c.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n";
        let ws =
            Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), text).unwrap();
        let proxy = ws.declared("c").unwrap().proxy();
        let (secrets, left) =
            split_proxy_secret(true, SshSecrets::default(), Some(Secret::new("pp")));
        assert_eq!(
            secrets.proxy_password.as_ref().map(Secret::expose),
            Some("pp")
        );
        assert!(left.is_none(), "nothing is left for a direct proxy dial");
        let link = Arc::new(SshLink::unopened());
        assert!(
            matches!(dialer(Some(&link), proxy, left), Dialer::Ssh(_)),
            "the database never bypasses the tunnel"
        );
        let (secrets, left) =
            split_proxy_secret(false, SshSecrets::default(), Some(Secret::new("pp")));
        assert!(secrets.proxy_password.is_none());
        assert!(matches!(dialer(None, proxy, left), Dialer::Proxy(_)));
        assert!(matches!(dialer(None, None, None), Dialer::Direct));
    }

    #[test]
    fn an_engine_without_its_check_fails_closed() {
        assert!(matches!(
            unchecked_engine(Engine::Duckdb),
            Err(AiAccessError::CheckFailed { message }) if message.contains("not supported on")
        ));
    }
}
