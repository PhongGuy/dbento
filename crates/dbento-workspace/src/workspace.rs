//! The workspace folder: `dbento.toml` parsing and validation.
//!
//! Parsing is synchronous and engine-free. No secret is ever read from or kept in the file.

use crate::ai::{AiConfig, HiddenColumn};
use crate::duration::parse_duration;
use crate::file_look::Look;
use crate::folder::{FolderPath, parse_written};
use crate::jump::JumpSpec;
use crate::kinds::{
    Capabilities, ConstraintKind, DefinitionKind, QueryLanguage, ReadOnlyEnforcement,
};
use crate::landing::{LandError, Landing, Over};
use crate::login_field::{WITHHELD, refused_entry, refused_text};
use crate::query_walk;
use crate::spec::{ConnectionSpec, ProxySpec, SshSpec};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use toml::de::{DeString, DeTable, DeValue};

/// The database engine a connection talks to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// PostgreSQL.
    Postgres,
    /// SQLite.
    Sqlite,
    /// MySQL or MariaDB.
    Mysql,
    /// SQL Server.
    Mssql,
    /// DuckDB.
    Duckdb,
    /// MongoDB.
    Mongodb,
    /// SurrealDB.
    Surrealdb,
    /// Redis or Valkey.
    Redis,
    /// Amazon DynamoDB.
    Dynamodb,
    /// Amazon S3 or an S3-compatible object store.
    S3,
    /// Remote libSQL: Turso Cloud or a self-hosted sqld.
    Libsql,
}

impl Engine {
    /// The engine as `dbento.toml` names it: `postgres`, `sqlite`, `mysql`, `mssql`, `duckdb`,
    /// `mongodb`, `surrealdb`, `redis`, `dynamodb`, `s3` or `libsql`.
    pub fn name(self) -> &'static str {
        match self {
            Engine::Postgres => "postgres",
            Engine::Sqlite => "sqlite",
            Engine::Mysql => "mysql",
            Engine::Mssql => "mssql",
            Engine::Duckdb => "duckdb",
            Engine::Mongodb => "mongodb",
            Engine::Surrealdb => "surrealdb",
            Engine::Redis => "redis",
            Engine::Dynamodb => "dynamodb",
            Engine::S3 => "s3",
            Engine::Libsql => "libsql",
        }
    }

    /// What the engine supports in this build; the same for every session of it.
    pub fn capabilities(self) -> Capabilities {
        let none = Capabilities {
            schemas: false,
            server_cancel: false,
            password: false,
            file: false,
            tls: false,
            edit_rows: false,
            explain: false,
            table_definition: false,
            language: QueryLanguage::Sql,
            key_browser: false,
            object_browser: false,
            manual_transactions: false,
        };
        match self {
            Engine::Postgres => Capabilities {
                schemas: true,
                server_cancel: true,
                password: true,
                tls: true,
                edit_rows: true,
                explain: true,
                manual_transactions: true,
                ..none
            },
            Engine::Sqlite => Capabilities {
                server_cancel: true,
                file: true,
                edit_rows: true,
                explain: true,
                table_definition: true,
                manual_transactions: true,
                ..none
            },
            Engine::Mysql => Capabilities {
                schemas: true,
                server_cancel: true,
                password: true,
                tls: true,
                edit_rows: true,
                explain: true,
                table_definition: true,
                manual_transactions: true,
                ..none
            },
            Engine::Mssql => Capabilities {
                schemas: true,
                server_cancel: true,
                password: true,
                tls: true,
                manual_transactions: true,
                ..none
            },
            Engine::Duckdb => Capabilities {
                schemas: true,
                file: true,
                server_cancel: true,
                table_definition: true,
                manual_transactions: true,
                ..none
            },
            Engine::Mongodb => Capabilities {
                schemas: true,
                password: true,
                tls: true,
                language: QueryLanguage::MongoShell,
                ..none
            },
            Engine::Surrealdb => Capabilities {
                schemas: true,
                server_cancel: true,
                password: true,
                tls: true,
                language: QueryLanguage::SurrealQl,
                ..none
            },
            Engine::Redis => Capabilities {
                schemas: true,
                password: true,
                tls: true,
                key_browser: true,
                language: QueryLanguage::RedisCommands,
                ..none
            },
            Engine::Dynamodb => Capabilities {
                password: true,
                language: QueryLanguage::PartiQl,
                ..none
            },
            Engine::S3 => Capabilities {
                password: true,
                language: QueryLanguage::S3Cmd,
                object_browser: true,
                ..none
            },
            Engine::Libsql => Capabilities {
                password: true,
                tls: true,
                explain: true,
                server_cancel: true,
                ..none
            },
        }
    }

    /// Whether a definition of `kind` can be read on this engine, so a shell offers it only
    /// where it can answer. Tables follow `table_definition`.
    pub fn defines(self, kind: DefinitionKind) -> bool {
        use DefinitionKind as K;
        if kind == K::Table {
            return self.capabilities().table_definition;
        }
        match self {
            Engine::Postgres => true,
            Engine::Sqlite => !matches!(kind, K::Routine | K::Type),
            Engine::Mysql => kind != K::Type,
            // SQL Server stores text only for views, triggers, routines and checks.
            Engine::Mssql => matches!(
                kind,
                K::View | K::Trigger | K::Routine | K::Constraint(ConstraintKind::Check)
            ),
            Engine::Duckdb | Engine::Surrealdb => kind == K::View,
            Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3 | Engine::Libsql => {
                false
            }
        }
    }

    /// The engine a `dbento.toml` `engine` value names; `mariadb` is an alias of `mysql`,
    /// `sqlserver` one of `mssql`, `mongo` one of `mongodb`, `surreal` one of `surrealdb`,
    /// `valkey` one of `redis`, `dynamo` one of `dynamodb` and `turso` one of `libsql`.
    pub fn parse(name: &str) -> Option<Engine> {
        match name {
            "postgres" => Some(Engine::Postgres),
            "mysql" | "mariadb" => Some(Engine::Mysql),
            "sqlite" => Some(Engine::Sqlite),
            "mssql" | "sqlserver" => Some(Engine::Mssql),
            "duckdb" => Some(Engine::Duckdb),
            "mongodb" | "mongo" => Some(Engine::Mongodb),
            "surrealdb" | "surreal" => Some(Engine::Surrealdb),
            "redis" | "valkey" => Some(Engine::Redis),
            "dynamodb" | "dynamo" => Some(Engine::Dynamodb),
            "s3" => Some(Engine::S3),
            "libsql" | "turso" => Some(Engine::Libsql),
            _ => None,
        }
    }
}

/// The color tag of a connection; red means production.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// Production.
    Red,
    /// Orange.
    Orange,
    /// Yellow.
    Yellow,
    /// Green.
    Green,
    /// Teal.
    Teal,
    /// Blue.
    Blue,
    /// Purple.
    Purple,
    /// Gray.
    Gray,
}

/// How a Postgres connection secures its transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMode {
    /// TLS with certificate verification.
    Verify,
    /// Plain TCP.
    Off,
}

/// How the app opens transactions on a connection's query tabs; the CLI and MCP ignore it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionMode {
    /// Every statement commits on its own.
    #[default]
    Auto,
    /// A transaction opens before a query tab's first statement and stays open until committed
    /// or rolled back.
    Manual,
}

// The file's spelling; serde refuses any other word, which reads as a `parse` error.
#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum RawTransactionMode {
    Auto,
    Manual,
}

/// The level a SurrealDB user signs in at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthLevel {
    /// Root.
    Root,
    /// Namespace.
    Namespace,
    /// Database.
    Database,
}

impl AuthLevel {
    /// The word `dbento.toml` uses: `root`, `namespace` or `database`.
    pub fn name(self) -> &'static str {
        match self {
            AuthLevel::Root => "root",
            AuthLevel::Namespace => "namespace",
            AuthLevel::Database => "database",
        }
    }

    fn parse(word: &str) -> Option<AuthLevel> {
        [AuthLevel::Root, AuthLevel::Namespace, AuthLevel::Database]
            .into_iter()
            .find(|level| level.name() == word)
    }
}

/// How an SSH tunnel signs in to its host.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SshAuth {
    /// The running ssh-agent.
    Agent,
    /// A private key file.
    Key,
    /// A password.
    Password,
}

impl SshAuth {
    /// The word `dbento.toml` uses: `agent`, `key` or `password`.
    pub fn name(self) -> &'static str {
        match self {
            SshAuth::Agent => "agent",
            SshAuth::Key => "key",
            SshAuth::Password => "password",
        }
    }

    /// The auth a `dbento.toml` word names, if any.
    pub fn parse(word: &str) -> Option<SshAuth> {
        [SshAuth::Agent, SshAuth::Key, SshAuth::Password]
            .into_iter()
            .find(|auth| auth.name() == word)
    }
}

/// A connection's `[connections.<name>.ssh]` table: the tunnel its server is reached through.
/// Every key but `host` may be left to `~/.ssh/config`.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshConfig {
    host: String,
    port: Option<u16>,
    user: Option<String>,
    auth: Option<SshAuth>,
    identity_file: Option<String>,
    keepalive: bool,
    jump: Option<Vec<JumpSpec>>,
}

impl SshConfig {
    /// The SSH host or `~/.ssh/config` alias.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The SSH port, if written.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// The SSH user, if written.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// How the tunnel signs in, if written.
    pub fn auth(&self) -> Option<SshAuth> {
        self.auth
    }

    /// The private key path exactly as written, `~` unexpanded.
    pub fn identity_file(&self) -> Option<&str> {
        self.identity_file.as_deref()
    }

    /// Whether the tunnel sends keepalives; true when absent.
    pub fn keepalive(&self) -> bool {
        self.keepalive
    }

    /// The jump hosts, outermost first: `None` leaves the route to `~/.ssh/config`'s
    /// `ProxyJump`, `Some(&[])` connects directly.
    pub fn jump(&self) -> Option<&[JumpSpec]> {
        self.jump.as_deref()
    }
}

/// The protocol a connection's proxy speaks.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProxyKind {
    /// SOCKS5, the server's name resolved by the proxy.
    Socks5,
    /// An HTTP proxy's `CONNECT` tunnel.
    HttpConnect,
}

impl ProxyKind {
    /// The word `dbento.toml` uses: `socks5` or `http`.
    pub fn name(self) -> &'static str {
        match self {
            ProxyKind::Socks5 => "socks5",
            ProxyKind::HttpConnect => "http",
        }
    }

    /// The kind a `dbento.toml` word names, if any.
    pub fn parse(word: &str) -> Option<ProxyKind> {
        [ProxyKind::Socks5, ProxyKind::HttpConnect]
            .into_iter()
            .find(|kind| kind.name() == word)
    }
}

/// A connection's `[connections.<name>.proxy]` table: the proxy its server is reached through.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProxyConfig {
    /// `type`.
    pub kind: ProxyKind,
    /// `host`, as written.
    pub host: String,
    /// `port`.
    pub port: u16,
    /// `user`; a proxy password is looked up only with one.
    pub user: Option<String>,
}

impl ProxyConfig {
    /// `<type>://<user>@<host>:<port>`, an IPv6 host bracketed; None without a user.
    pub fn login(&self) -> Option<String> {
        proxy_login(self.kind, &self.host, self.port, self.user.as_deref())
    }
}

// The proxy keychain account: the loaded table and the dialog's spec must name the same entry.
pub(crate) fn proxy_login(
    kind: ProxyKind,
    host: &str,
    port: u16,
    user: Option<&str>,
) -> Option<String> {
    let user = user?;
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    Some(format!("{}://{user}@{host}:{port}", kind.name()))
}

/// Whether `engine` dials a TCP server a proxy can reach: what the loader accepts a `proxy` table on.
pub fn proxy_engine(engine: Engine) -> bool {
    match engine {
        Engine::Postgres
        | Engine::Mysql
        | Engine::Mssql
        | Engine::Surrealdb
        | Engine::Redis
        | Engine::Mongodb
        | Engine::Dynamodb => true,
        Engine::S3 | Engine::Sqlite | Engine::Duckdb | Engine::Libsql => false,
    }
}

/// Where a connection's secret comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretSource {
    /// The OS keychain.
    Keychain,
    /// The connection needs no secret.
    None,
    /// The named environment variable.
    Env(String),
}

/// Why a workspace could not be opened.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    /// There is no `dbento.toml` in the directory.
    #[error("no dbento.toml in {}{}", start.display(), if *parents { " or any parent" } else { "" })]
    NotFound {
        /// The directory that was searched.
        start: PathBuf,
        /// Whether the parent directories were searched too.
        parents: bool,
    },
    /// The file exists but could not be read.
    #[error("cannot read {}: {message}", path.display())]
    Io {
        /// The file that failed to read.
        path: PathBuf,
        /// The underlying error text.
        message: String,
    },
    /// The file is not valid TOML or does not match the format.
    #[error("{}: {message}", path.display())]
    Parse {
        /// The file that failed to parse.
        path: PathBuf,
        /// The parser's message, which names the offending key.
        message: String,
    },
    /// A key named `password` was found.
    #[error(
        "`{key}`: passwords never go in dbento.toml; store it with `dbento secret set <connection>`"
    )]
    Password {
        /// The dotted path of the key; a name in it that may hold a login reads
        /// `(withheld, line N)`.
        key: String,
    },
    /// The `dbento` format version is not one this build reads.
    #[error("unsupported workspace format version {found}; this dbento reads version 1")]
    UnsupportedVersion {
        /// The version found in the file.
        found: i64,
    },
    /// A connection name has characters outside `[A-Za-z0-9_-]`.
    #[error("connection name `{name}` must match [A-Za-z0-9_-]+")]
    InvalidName {
        /// The rejected name, or `(withheld, line N)` where it may hold a login.
        name: String,
    },
    /// A connection's keys are inconsistent for its engine.
    #[error("connection `{connection}`: {message}")]
    Invalid {
        /// The connection name.
        connection: String,
        /// What is wrong.
        message: String,
    },
    /// A `[folders]` table has a bad path or colour.
    #[error("folder `{folder}`: {message}")]
    InvalidFolder {
        /// The folder key as written, or `(withheld, line N)` where it may hold a login.
        folder: String,
        /// What is wrong.
        message: String,
    },
    /// A secret written where the format keeps none: a password or secret option in a MongoDB
    /// `uri`, or a user in a DynamoDB or S3 `endpoint`. The message never quotes the value.
    #[error("connection `{connection}`: {message}")]
    Secret {
        /// The connection name.
        connection: String,
        /// The key holding the secret: `uri` or `endpoint`.
        key: String,
        /// What is wrong, without the value.
        message: String,
    },
    /// A connection's `ai` table is wrong as a whole: the engine, `ai.user`, or `tls_cert`.
    #[error("connection `{connection}`: {message}")]
    InvalidAi {
        /// The connection name.
        connection: String,
        /// What is wrong.
        message: String,
    },
    /// One `ai.hidden` entry is malformed, repeated, or lacks its database part.
    #[error("connection `{connection}`: {message}")]
    InvalidHidden {
        /// The connection name.
        connection: String,
        /// The entry as written, or `(withheld)` where it may hold a login.
        name: String,
        /// What is wrong.
        message: String,
    },
}

impl OpenError {
    /// A stable kebab-case code per variant; codes are never renamed.
    pub fn code(&self) -> &'static str {
        match self {
            OpenError::NotFound { .. } => "not-found",
            OpenError::Io { .. } => "io",
            OpenError::Parse { .. } => "parse",
            OpenError::Password { .. } => "password",
            OpenError::UnsupportedVersion { .. } => "unsupported-version",
            OpenError::InvalidName { .. } => "invalid-name",
            OpenError::Invalid { .. } => "invalid",
            OpenError::InvalidFolder { .. } => "invalid-folder",
            OpenError::Secret { .. } => "secret",
            OpenError::InvalidAi { .. } => "invalid-ai",
            OpenError::InvalidHidden { .. } => "invalid-hidden",
        }
    }
}

/// Why a workspace could not be initialised.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    /// `dbento.toml` is already there; nothing was written.
    #[error("{} already exists", path.display())]
    Exists {
        /// The existing file.
        path: PathBuf,
    },
    /// A file or folder could not be written.
    #[error("cannot write {}: {message}", path.display())]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying error text.
        message: String,
    },
}

/// Why a connection name does not resolve to a declared connection or a child of one.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// Neither the name nor its `parent/` part is declared in `dbento.toml`.
    #[error("no connection named {name:?} in dbento.toml")]
    NotFound {
        /// The whole name asked for.
        name: String,
    },
    /// The parent is declared but has no `databases` key.
    #[error("connection {parent:?} sets no `databases`, so it has no child connections")]
    NotAParent {
        /// The declared connection named before the slash.
        parent: String,
    },
    /// The parent lists its databases and this one is not among them.
    #[error("{database:?} is not in the `databases` list of connection {parent:?}")]
    NotListed {
        /// The parent connection.
        parent: String,
        /// The database named after the slash.
        database: String,
    },
    /// The part after the slash is not a valid connection name.
    #[error("database name {database:?} must match [A-Za-z0-9_-]+ to be used as a connection")]
    InvalidDatabase {
        /// The database named after the slash.
        database: String,
    },
}

/// The largest file `Workspace::read_query` and `read_text_file` load, in bytes.
pub const MAX_QUERY_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Why a saved query could not be read or written.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum QueryFileError {
    /// The file or a folder could not be accessed.
    #[error("cannot access {}: {message}", path.display())]
    Io {
        /// The path that failed, relative to the workspace directory.
        path: PathBuf,
        /// The underlying error text.
        message: String,
    },
    /// The path leaves `queries/`, lexically or through a symlink.
    #[error("{} is not a file under the workspace's queries/ folder", path.display())]
    OutsideQueries {
        /// The path as given.
        path: PathBuf,
    },
    /// The path must not be replaced: it is or may be a database or a database's working file,
    /// has one beside it, cannot be read to tell, is no regular file, or is a broken link.
    #[error("{reason}")]
    Refused {
        /// The path, relative to the workspace directory for a saved query.
        path: PathBuf,
        /// What is in the way and what to do; it names the file without its folder.
        reason: String,
    },
    /// The file is not valid UTF-8.
    #[error("{} is not UTF-8 text", path.display())]
    NotUtf8 {
        /// The path as given.
        path: PathBuf,
    },
}

/// The UTF-8 text of the regular file at `path`, None when nothing is there. Over
/// `MAX_QUERY_FILE_BYTES` is the `Io` error "larger than … bytes"; a non-file is `Io`
/// "not a regular file"; invalid UTF-8 is `NotUtf8`. Errors carry `path` as given.
pub fn read_text_file(path: &Path) -> Result<Option<String>, QueryFileError> {
    let bytes = match read_capped(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(QueryFileError::Io {
                path: path.to_path_buf(),
                message: e.to_string(),
            });
        }
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| QueryFileError::NotUtf8 {
            path: path.to_path_buf(),
        })
}

/// Replaces `path` with `text` through a synced temporary file in its folder, renamed over it,
/// then syncs the folder. Never creates folders; an existing file keeps its mode, a read-only one
/// too, and a link keeps leading to it. A database file is `Refused`.
pub fn write_text_atomic(path: &Path, text: &str) -> Result<(), QueryFileError> {
    Landing::begin(path, Over::Anything, false)
        .and_then(|landing| land_text(landing, path, text))
        .map_err(refused)
}

/// Writes `text` through `landing`, begun at `path`, and syncs the folder it lands in.
fn land_text(landing: Landing, path: &Path, text: &str) -> Result<(), LandError> {
    use std::io::Write as _;
    landing
        .file()
        .write_all(text.as_bytes())
        .map_err(|source| LandError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    #[cfg(unix)]
    let folder = landing.folder().to_path_buf();
    landing.land()?;
    #[cfg(unix)]
    std::fs::File::open(&folder)
        .and_then(|d| d.sync_all())
        .map_err(|source| LandError::Io {
            path: folder,
            source,
        })?;
    Ok(())
}

/// `e` as a saved script reports it.
fn refused(e: LandError) -> QueryFileError {
    let reason = e.to_string();
    match e {
        LandError::Io { path, source } => QueryFileError::Io {
            path,
            message: source.to_string(),
        },
        LandError::Folder { folder, source } => QueryFileError::Io {
            path: folder,
            message: format!("{source}; choose another folder"),
        },
        LandError::NoFolder { folder } => QueryFileError::Io {
            path: folder,
            message: "the folder does not exist; create it first, or choose another".to_owned(),
        },
        LandError::Database { path }
        | LandError::EmptyDatabase { path }
        | LandError::InUse { path, .. }
        | LandError::DatabasePart { path, .. }
        | LandError::NotAFile { path }
        | LandError::FolderName { path }
        | LandError::BrokenLink { path }
        | LandError::ReadOnly { path }
        | LandError::Exists { path }
        | LandError::Unchecked { path, .. } => QueryFileError::Refused { path, reason },
    }
}

/// The bytes of the regular file at `path`, at most `MAX_QUERY_FILE_BYTES` of them.
///
/// The kind and size are checked before opening, so a FIFO cannot block the open and a
/// device such as /dev/zero is never read; the capped read covers a growing file.
fn read_capped(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let too_big = || std::io::Error::other(format!("larger than {MAX_QUERY_FILE_BYTES} bytes"));
    if meta.len() > MAX_QUERY_FILE_BYTES {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    // By its name alone the file may be a database a session has open.
    Look::regular(path)?
        .take(MAX_QUERY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_QUERY_FILE_BYTES {
        return Err(too_big());
    }
    Ok(bytes)
}

/// A saved query file under `queries/`, bound to a connection by its folder.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedQuery {
    path: PathBuf,
    connection: Option<String>,
}

impl SavedQuery {
    /// The file path, relative to the workspace directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The connection the file's folder under `queries/` binds, if any: the first folder names
    /// it, and a database folder under a parent's folder binds that child `parent/database`.
    pub fn connection(&self) -> Option<&str> {
        self.connection.as_deref()
    }

    /// The language its extension implies, in any case: `.js` is the shell, `.surql` is
    /// SurrealQL, `.redis` is Redis commands, `.partiql` is PartiQL, `.s3` is S3 commands,
    /// anything else SQL.
    pub fn language(&self) -> QueryLanguage {
        let ext = self.path.extension();
        [
            QueryLanguage::MongoShell,
            QueryLanguage::SurrealQl,
            QueryLanguage::RedisCommands,
            QueryLanguage::PartiQl,
            QueryLanguage::S3Cmd,
        ]
        .into_iter()
        .find(|l| ext.is_some_and(|e| e.eq_ignore_ascii_case(l.file_extension())))
        .unwrap_or(QueryLanguage::Sql)
    }
}

/// The saved queries of a workspace, and what is missing from the list. Each is sorted by path.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SavedQueries {
    /// Every saved query that was found.
    pub queries: Vec<SavedQuery>,
    /// The folders that could not be read in full: when any is here, `queries` is incomplete.
    pub unread: Vec<UnreadFolder>,
}

/// A folder of saved queries that could not be read, or only in part.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadFolder {
    /// The folder, relative to the workspace directory.
    pub path: PathBuf,
    /// Why, as a user reads it after a colon: no path, no error number and no full stop.
    pub message: String,
}

/// The exact `dbento.toml` text `Workspace::init` writes.
pub const TEMPLATE: &str = "\
# Dbento workspace. Commit this file; passwords never go here.
dbento = 1

# [connections.local]
# engine = \"sqlite\"
# path = \"data/app.db\"
# read_only = true
#
# [connections.prod]
# engine = \"postgres\"
# host = \"db.example.com\"
# database = \"app\"
# user = \"app\"
# secret = { env = \"DBENTO_SECRET_PROD\" }
# color = \"red\"
";

/// An opened workspace folder and its connections.
#[non_exhaustive]
#[derive(Debug)]
pub struct Workspace {
    dir: PathBuf,
    source: String,
    connections: Vec<ConnectionConfig>,
    folders: Vec<Folder>,
}

/// The colour a connection in folder `path` inherits: the nearest of `path` and its
/// ancestors among `folders` that has its own colour. `path` need not be declared.
pub fn inherited_color(folders: &[Folder], path: &FolderPath) -> Option<Color> {
    nearest_color(path, |p| {
        folders.iter().find(|f| &f.path == p).and_then(|f| f.color)
    })
}

// The one inheritance rule: walk from `path` up to the root and take the first own colour.
fn nearest_color(path: &FolderPath, own: impl Fn(&FolderPath) -> Option<Color>) -> Option<Color> {
    std::iter::successors(Some(path.clone()), FolderPath::parent).find_map(|p| own(&p))
}

/// A folder in the workspace tree: declared under `[folders]` or implied by a path.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    path: FolderPath,
    declared: bool,
    color: Option<Color>,
    effective_color: Option<Color>,
}

impl Folder {
    /// The full folder path.
    pub fn path(&self) -> &FolderPath {
        &self.path
    }

    /// Whether `dbento.toml` has a `[folders]` table for this path.
    pub fn declared(&self) -> bool {
        self.declared
    }

    /// The folder's own colour, if declared with one.
    pub fn color(&self) -> Option<Color> {
        self.color
    }

    /// The own colour, else the nearest ancestor's.
    pub fn effective_color(&self) -> Option<Color> {
        self.effective_color
    }
}

/// The databases a Postgres or SQL Server parent exposes as child connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Databases {
    /// Every database the server lists, written `databases = "all"`.
    All,
    /// Only these, in the order written.
    Listed(Vec<String>),
}

/// One configured connection. Holds no secret.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    name: String,
    engine: Engine,
    // MariaDB shares MySQL's driver but keeps its own name wherever the engine is shown.
    mariadb: bool,
    read_only: bool,
    color: Option<Color>,
    // Unset means "ask on production"; resolved by `confirms_writes`.
    confirm_writes: Option<bool>,
    transaction_mode: TransactionMode,
    folder: Option<FolderPath>,
    effective_color: Option<Color>,
    statement_timeout: Option<Duration>,
    secret_source: SecretSource,
    path: Option<String>,
    file_path: Option<PathBuf>,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    user: Option<String>,
    tls: Option<TlsMode>,
    tls_ca: Option<PathBuf>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    settings: BTreeMap<String, String>,
    read_only_user: Option<String>,
    databases: Option<Databases>,
    parent: Option<String>,
    uri: Option<String>,
    url: Option<String>,
    namespace: Option<String>,
    auth_level: Option<AuthLevel>,
    region: Option<String>,
    endpoint: Option<String>,
    access_key_id: Option<String>,
    profile: Option<String>,
    consistent_read: bool,
    ssh: Option<SshConfig>,
    proxy: Option<ProxyConfig>,
    virtual_hosted: bool,
    buckets: Option<Vec<String>>,
    ai: Option<AiConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRoot {
    #[allow(dead_code)]
    dbento: i64,
    #[serde(default)]
    connections: BTreeMap<String, RawConnection>,
    #[serde(default)]
    folders: BTreeMap<String, RawFolder>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFolder {
    color: Option<String>,
}

// One flat struct with every key optional; per-engine rules are checked by hand,
// which keeps `deny_unknown_fields` usable (it does not work on a tagged enum).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConnection {
    engine: String,
    path: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    user: Option<String>,
    secret: Option<RawSecret>,
    tls: Option<String>,
    tls_ca: Option<String>,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    settings: Option<BTreeMap<String, String>>,
    read_only_user: Option<String>,
    databases: Option<RawDatabases>,
    read_only: Option<bool>,
    color: Option<String>,
    confirm_writes: Option<bool>,
    transaction_mode: Option<RawTransactionMode>,
    folder: Option<String>,
    statement_timeout: Option<String>,
    uri: Option<String>,
    url: Option<String>,
    namespace: Option<String>,
    auth_level: Option<String>,
    region: Option<String>,
    endpoint: Option<String>,
    access_key_id: Option<String>,
    profile: Option<String>,
    consistent_read: Option<bool>,
    ssh: Option<RawSsh>,
    proxy: Option<RawProxy>,
    virtual_hosted: Option<bool>,
    buckets: Option<Vec<String>>,
    ai: Option<RawAi>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAi {
    user: Option<String>,
    #[serde(default)]
    hidden: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSsh {
    host: String,
    port: Option<u16>,
    user: Option<String>,
    auth: Option<String>,
    identity_file: Option<String>,
    keepalive: Option<bool>,
    jump: Option<Vec<String>>,
}

// The ssh table's own rules; which engines may carry one is the caller's check.
fn ssh_config(raw: RawSsh) -> Result<SshConfig, String> {
    if raw.host.trim().is_empty() {
        return Err("`ssh.host` must not be empty".to_owned());
    }
    if raw.port == Some(0) {
        return Err("`ssh.port` must be between 1 and 65535".to_owned());
    }
    let auth = match raw.auth.as_deref() {
        None => None,
        Some(word) => Some(SshAuth::parse(word).ok_or_else(|| {
            format!(
                "auth `{}` must be \"agent\", \"key\" or \"password\"",
                refused_text(word)
            )
        })?),
    };
    if raw.identity_file.is_some() && matches!(auth, Some(SshAuth::Agent | SshAuth::Password)) {
        return Err("`identity_file` needs auth = \"key\" or no auth".to_owned());
    }
    let jump = raw
        .jump
        .map(|entries| {
            entries
                .iter()
                .enumerate()
                .map(|(at, entry)| {
                    // A jump host is written like a login, so a bad one is never quoted.
                    JumpSpec::parse(entry)
                        .map_err(|why| format!("`ssh.jump` entry {} {why}", at + 1))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    Ok(SshConfig {
        host: raw.host,
        port: raw.port,
        user: raw.user,
        auth,
        identity_file: raw.identity_file,
        keepalive: raw.keepalive.unwrap_or(true),
        jump,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProxy {
    #[serde(rename = "type")]
    kind: String,
    host: String,
    port: u16,
    user: Option<String>,
}

// The proxy table's own rules; which engines and routes may carry one is the caller's check.
// No hostname holds whitespace, and a `:` in the user would split Basic's `user:password` pair.
fn proxy_config(raw: RawProxy) -> Result<ProxyConfig, String> {
    let kind = ProxyKind::parse(&raw.kind).ok_or_else(|| {
        format!(
            "proxy `type` `{}` must be \"socks5\" or \"http\"",
            refused_text(&raw.kind)
        )
    })?;
    if raw.host.trim().is_empty() {
        return Err("`proxy.host` must not be empty".to_owned());
    }
    if raw
        .host
        .chars()
        .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err("`proxy.host` must not hold whitespace or control characters".to_owned());
    }
    if raw.port == 0 {
        return Err("`proxy.port` must be between 1 and 65535".to_owned());
    }
    if let Some(user) = &raw.user {
        if user.is_empty() {
            return Err("`proxy.user` must not be empty".to_owned());
        }
        if user.len() > 255 {
            return Err("`proxy.user` must be at most 255 bytes".to_owned());
        }
        if user.chars().any(|c| c == ':' || c.is_control()) {
            return Err("`proxy.user` must not hold `:` or control characters".to_owned());
        }
    }
    Ok(ProxyConfig {
        kind,
        host: raw.host,
        port: raw.port,
        user: raw.user,
    })
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawSecret {
    Word(String),
    Env(RawEnv),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawDatabases {
    Word(String),
    List(Vec<String>),
}

// A parent's `databases`: the word "all" or a non-empty list of distinct database names.
// SQL Server compares names case-insensitively, so it also refuses a pair differing in case.
fn databases(raw: RawDatabases, engine: Engine) -> Result<Databases, String> {
    let names = match raw {
        RawDatabases::Word(w) if w == "all" => return Ok(Databases::All),
        RawDatabases::Word(_) => {
            return Err("`databases` must be \"all\" or a list of database names".to_owned());
        }
        RawDatabases::List(names) => names,
    };
    if names.is_empty() {
        return Err("`databases` lists no database; use \"all\" or name at least one".to_owned());
    }
    for (i, name) in names.iter().enumerate() {
        if !valid_name(name) {
            return Err(format!(
                "{} must match [A-Za-z0-9_-]+",
                refused_entry("databases", i, name)
            ));
        }
        for earlier in &names[..i] {
            if earlier == name {
                return Err(format!("`databases` lists `{name}` twice"));
            }
            if engine == Engine::Mssql && earlier.eq_ignore_ascii_case(name) {
                return Err(format!(
                    "`databases` lists `{earlier}` and `{name}`, which SQL Server treats as one database"
                ));
            }
        }
    }
    Ok(Databases::Listed(names))
}

// An s3 `buckets` list: non-empty, each name non-empty without whitespace, comma or `/`, and
// no name twice. The server judges anything else when the bucket is listed.
fn bucket_names(names: &[String]) -> Result<(), String> {
    if names.is_empty() {
        return Err(
            "`buckets` must list at least one bucket; leave it out to list every bucket".to_owned(),
        );
    }
    for (i, name) in names.iter().enumerate() {
        if name.is_empty()
            || name
                .chars()
                .any(|c| c.is_whitespace() || c == ',' || c == '/')
        {
            return Err(
                "`buckets` names must not be empty or hold a space, comma or `/`".to_owned(),
            );
        }
        if names[..i].contains(name) {
            return Err(format!("`buckets` lists `{}` twice", refused_text(name)));
        }
    }
    Ok(())
}

// Its own struct because `deny_unknown_fields` is ignored on an untagged struct variant.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEnv {
    env: String,
}

fn tls_mode(word: &str) -> Result<TlsMode, String> {
    match word {
        "verify" => Ok(TlsMode::Verify),
        "off" => Ok(TlsMode::Off),
        other => Err(format!(
            "tls `{}` must be \"verify\" or \"off\"",
            refused_text(other)
        )),
    }
}

// A server engine's `secret`: the keychain unless written otherwise.
fn secret_source(raw: Option<RawSecret>) -> Result<SecretSource, String> {
    match raw {
        None => Ok(SecretSource::Keychain),
        Some(RawSecret::Env(e)) if e.env.is_empty() => {
            Err("secret `env` needs a variable name".to_owned())
        }
        Some(RawSecret::Env(e)) => Ok(SecretSource::Env(e.env)),
        Some(RawSecret::Word(w)) => match w.as_str() {
            "keychain" => Ok(SecretSource::Keychain),
            "none" => Ok(SecretSource::None),
            // The word may be the password itself, so the message never quotes it.
            _ => Err("secret must be \"keychain\", \"none\" or { env = \"NAME\" }".to_owned()),
        },
    }
}

// toml's own Display prints the offending line, which can hold a password no later check has
// seen, so only the line number, the key and the masked message leave this file.
fn toml_reason(text: &str, error: &toml::de::Error) -> String {
    let message = toml_message(error.message());
    let message = match toml_key(error) {
        Some(key) => format!("`{key}`: {message}"),
        None => message,
    };
    match error.span() {
        Some(span) => format!("line {}: {message}", line_at(text, span.start)),
        None => message,
    }
}

/// The line of `text`, from 1, that holds byte `at`.
fn line_at(text: &str, at: usize) -> usize {
    text.bytes().take(at).filter(|b| *b == b'\n').count() + 1
}

/// The written `key` as an error may name it; a withheld one keeps its line, so it can be found.
fn shown_key(text: &str, key: &toml::Spanned<DeString<'_>>) -> String {
    match refused_text(key.get_ref()) {
        shown if shown == WITHHELD => {
            format!("(withheld, line {})", line_at(text, key.span().start))
        }
        shown => shown.into_owned(),
    }
}

/// The key `name` of the top-level table `table`, as [`shown_key`] says it.
fn shown_name(text: &str, root: &DeTable<'_>, table: &str, name: &str) -> String {
    let key = root
        .get(table)
        .and_then(|t| t.get_ref().as_table())
        .and_then(|t| t.get_key_value(name));
    match key {
        Some((key, _)) => shown_key(text, key),
        None => refused_text(name).into_owned(),
    }
}

/// The message with every text that came from the file masked: an unknown word stays where it can
/// hold no login, and the value of a wrong type never does.
fn toml_message(message: &str) -> String {
    for start in ["unknown field `", "unknown variant `"] {
        // The word may hold a backtick, so it ends at the last place the expected ones can start.
        if let Some((word, expected)) = message
            .strip_prefix(start)
            .and_then(|rest| rest.rsplit_once("`, expected "))
        {
            return format!("{start}{}`, expected {expected}", refused_text(word));
        }
    }
    // A text is quoted, a number or bool of the wrong type stands in backticks.
    let quote = if message.contains('"') { '"' } else { '`' };
    let value = message.find(quote).zip(message.rfind(quote));
    match value {
        Some((open, close))
            if open < close && (quote == '"' || message.starts_with("invalid type: ")) =>
        {
            format!("{}...{}", &message[..=open], &message[close..])
        }
        _ => message.to_owned(),
    }
}

/// The dotted key the error is at. None for a syntax error, and where a name in it is withheld.
fn toml_key(error: &toml::de::Error) -> Option<String> {
    // Only the text of an error without its input tells the key.
    let mut bare = error.clone();
    bare.set_input(None);
    let bare = bare.to_string();
    let key = bare
        .strip_prefix(error.message())?
        .strip_prefix("\nin `")?
        .strip_suffix("`\n")?;
    (refused_text(key) != WITHHELD).then(|| key.to_owned())
}

impl Workspace {
    /// Reads `<dir>/dbento.toml`.
    ///
    /// Rejects unknown keys, any `password` key, bad names and engine-inconsistent
    /// connections.
    pub fn open(dir: impl AsRef<Path>) -> Result<Workspace, OpenError> {
        let dir = dir.as_ref();
        let file = dir.join("dbento.toml");
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "ErrorKind has too many variants to list; the rest share one arm"
        )]
        let text = std::fs::read_to_string(&file).map_err(|e| match e.kind() {
            ErrorKind::NotFound => OpenError::NotFound {
                start: dir.to_path_buf(),
                parents: false,
            },
            _ => OpenError::Io {
                path: file.clone(),
                message: e.to_string(),
            },
        })?;
        let canonical = std::fs::canonicalize(dir).map_err(|e| OpenError::Io {
            path: dir.to_path_buf(),
            message: e.to_string(),
        })?;
        Workspace::from_text(canonical, &file, &text)
    }

    /// Parses and validates `text` as the `dbento.toml` at `file`, for the workspace `dir`.
    ///
    /// `dir` is taken as given (callers pass it canonical); relative SQLite paths resolve
    /// against it. Never touches the filesystem.
    pub fn from_text(dir: PathBuf, file: &Path, text: &str) -> Result<Workspace, OpenError> {
        let canonical = dir;
        let parse = |message: String| OpenError::Parse {
            path: file.to_path_buf(),
            message,
        };

        // The untyped table comes first so the version and password checks win over key errors.
        let table: toml::Table = text
            .parse()
            .map_err(|e: toml::de::Error| parse(toml_reason(text, &e)))?;
        match table.get("dbento") {
            Some(toml::Value::Integer(1)) => {}
            Some(toml::Value::Integer(found)) => {
                return Err(OpenError::UnsupportedVersion { found: *found });
            }
            _ => {
                return Err(parse(
                    "missing integer key `dbento` (the format version)".to_owned(),
                ));
            }
        }
        // Read again with each key's place, which the untyped table does not keep.
        let spanned = DeTable::parse(text).map_err(|e| parse(toml_reason(text, &e)))?;
        let root = spanned.get_ref();
        if let Some(key) = password_in(text, root, "") {
            return Err(OpenError::Password { key });
        }

        let raw: RawRoot = toml::from_str(text).map_err(|e| parse(toml_reason(text, &e)))?;
        let mut declared = BTreeMap::new();
        for (key, folder) in raw.folders {
            let invalid = |message: String| OpenError::InvalidFolder {
                folder: shown_name(text, root, "folders", &key),
                message,
            };
            let path = parse_written(&key).map_err(|e| invalid(format!("{e}")))?;
            let color = match folder.color.as_deref() {
                None => None,
                Some(c) => Some(
                    parse_color(c)
                        .ok_or_else(|| invalid(format!("unknown color `{}`", refused_text(c))))?,
                ),
            };
            declared.insert(path, color);
        }
        let mut connections = Vec::new();
        for (name, conn) in raw.connections {
            if !valid_name(&name) {
                return Err(OpenError::InvalidName {
                    name: shown_name(text, root, "connections", &name),
                });
            }
            connections.push(ConnectionConfig::build(name, conn, &canonical)?);
        }

        // Every declared folder, every connection's folder and all their ancestors form
        // the tree; a colour flows down from the nearest declared ancestor that has one.
        let inherited =
            |path: &FolderPath| nearest_color(path, |p| declared.get(p).copied().flatten());
        let mut paths: BTreeSet<FolderPath> = declared.keys().cloned().collect();
        for conn in &mut connections {
            if let Some(folder) = &conn.folder {
                paths.extend(std::iter::successors(
                    Some(folder.clone()),
                    FolderPath::parent,
                ));
            }
            conn.effective_color = conn
                .color
                .or_else(|| conn.folder.as_ref().and_then(inherited));
        }
        let folders = paths
            .into_iter()
            .map(|path| Folder {
                declared: declared.contains_key(&path),
                color: declared.get(&path).copied().flatten(),
                effective_color: inherited(&path),
                path,
            })
            .collect();
        Ok(Workspace {
            dir: canonical,
            source: text.to_owned(),
            connections,
            folders,
        })
    }

    /// Opens the nearest workspace at or above `start`.
    pub fn discover(start: impl AsRef<Path>) -> Result<Workspace, OpenError> {
        let start = start.as_ref();
        for dir in start.ancestors() {
            match Workspace::open(dir) {
                Err(OpenError::NotFound { .. }) => {}
                found => return found,
            }
        }
        Err(OpenError::NotFound {
            start: start.to_path_buf(),
            parents: true,
        })
    }

    /// Writes a commented `dbento.toml` and an empty `queries/` into `dir`.
    ///
    /// Refuses, before writing anything, if `dbento.toml` already exists.
    pub fn init(dir: impl AsRef<Path>) -> Result<(), InitError> {
        let dir = dir.as_ref();
        let file = dir.join("dbento.toml");
        let io = |path: &Path, e: std::io::Error| InitError::Io {
            path: path.to_path_buf(),
            message: e.to_string(),
        };
        // create_new makes the existence check and the write one atomic step.
        let mut out = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file)
        {
            Ok(out) => out,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                return Err(InitError::Exists { path: file });
            }
            Err(e) => return Err(io(&file, e)),
        };
        std::io::Write::write_all(&mut out, TEMPLATE.as_bytes()).map_err(|e| io(&file, e))?;
        // Only after the file is ours: a refused init must not touch the directory.
        let queries = dir.join("queries");
        std::fs::create_dir_all(&queries).map_err(|e| io(&queries, e))
    }

    /// Every `.sql`, `.js`, `.surql`, `.redis`, `.partiql` and `.s3` file under `queries/`, and
    /// the folders below it that could not be read. No `queries/` folder is an empty list; one
    /// that cannot be opened is an error.
    pub fn saved_queries(&self) -> Result<SavedQueries, OpenError> {
        let root = self.dir.join("queries");
        let walked = std::fs::canonicalize(&root)
            .and_then(|real| query_walk::walk(&root, &real, &mut query_walk::read_dir));
        let walked = match walked {
            Ok(walked) => walked,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(SavedQueries::default()),
            Err(e) => {
                return Err(OpenError::Io {
                    path: root,
                    message: e.to_string(),
                });
            }
        };
        let mut queries: Vec<SavedQuery> = walked
            .files
            .iter()
            .map(|file| self.bind(self.shown(file)))
            .collect();
        queries.sort_by(|a, b| a.path.cmp(&b.path));
        let mut unread: Vec<UnreadFolder> = walked
            .unread
            .into_iter()
            .map(|(folder, message)| UnreadFolder {
                path: self.shown(&folder),
                message,
            })
            .collect();
        unread.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(SavedQueries { queries, unread })
    }

    /// The text of `q`.
    pub fn read_query(&self, q: &SavedQuery) -> Result<String, QueryFileError> {
        let rel = q.path();
        let file = self.confine(rel, false)?;
        let bytes = read_capped(&file).map_err(|e| QueryFileError::Io {
            path: self.shown(&file),
            message: e.to_string(),
        })?;
        String::from_utf8(bytes).map_err(|_| QueryFileError::NotUtf8 {
            path: rel.to_path_buf(),
        })
    }

    /// The text at `rel` (relative to the workspace directory, below `queries/`), or None when
    /// nothing is there; anything else that cannot be read is an error, as in `read_query`.
    pub fn read_query_at(&self, rel: &Path) -> Result<Option<String>, QueryFileError> {
        if !self.query_exists(rel)? {
            return Ok(None);
        }
        self.read_query(&self.bind(rel.to_path_buf())).map(Some)
    }

    /// Whether something already sits at `rel` (relative to the workspace directory, below
    /// `queries/`), resolved and confined exactly as `read_query` and `write_query` are, so a
    /// path they refuse is refused here too. No `queries/` folder means nothing exists.
    pub fn query_exists(&self, rel: &Path) -> Result<bool, QueryFileError> {
        let file = match self.confine(rel, false) {
            Ok(file) => file,
            // `confine` validated `rel` before it found `queries/` missing.
            Err(QueryFileError::Io { .. })
                if std::fs::symlink_metadata(self.dir.join("queries"))
                    .is_err_and(|e| e.kind() == ErrorKind::NotFound) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        match std::fs::symlink_metadata(&file) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(QueryFileError::Io {
                path: self.shown(&file),
                message: e.to_string(),
            }),
        }
    }

    /// Writes `text` to `rel` (relative to the workspace directory, below `queries/`),
    /// creating folders, by renaming a temporary file over it; returns it bound the way
    /// `saved_queries` binds it. A link inside `queries/` stays and its file is written; a
    /// database file is `Refused`.
    pub fn write_query(&self, rel: &Path, text: &str) -> Result<SavedQuery, QueryFileError> {
        let file = self.confine(rel, true)?;
        #[allow(clippy::expect_used)] // confine joins `rel` below the workspace directory
        let parent = file.parent().expect("a confined path has a parent");
        let io = |path: &Path, e: std::io::Error| QueryFileError::Io {
            path: self.shown(path),
            message: e.to_string(),
        };
        std::fs::create_dir_all(parent).map_err(|e| io(parent, e))?;
        // Re-check after creating: a folder swapped for a symlink meanwhile is refused.
        self.confine(rel, false)?;
        // A link inside `queries/` keeps leading to its file, which is what gets written. The
        // landing follows no link itself, so one swapped in after this check leads nowhere else.
        let linked = std::fs::symlink_metadata(&file).is_ok_and(|m| m.is_symlink());
        let target = if linked {
            let resolve = |p: &Path| std::fs::canonicalize(p).map_err(|e| io(&file, e));
            let target = resolve(&file)?;
            if !target.starts_with(resolve(&self.dir.join("queries"))?) {
                return Err(QueryFileError::OutsideQueries {
                    path: rel.to_path_buf(),
                });
            }
            target
        } else {
            file.clone()
        };
        // The resolved path may lie outside the workspace folder, so the link's own is shown.
        let shown = |path: &Path| self.shown(if linked { &file } else { path });
        Landing::begin_unfollowed(&target, Over::Anything)
            .and_then(|landing| land_text(landing, &target, text))
            .map_err(|e| {
                // A saved query has its folder in the workspace, so no other one is suggested.
                if let LandError::Folder { folder, source } = e {
                    QueryFileError::Io {
                        path: folder,
                        message: format!("{source}; make the folder writable first"),
                    }
                } else {
                    refused(e)
                }
            })
            .map_err(|e| match e {
                QueryFileError::Io { path, message } => QueryFileError::Io {
                    path: shown(&path),
                    message,
                },
                QueryFileError::Refused { path, reason } => QueryFileError::Refused {
                    path: shown(&path),
                    reason,
                },
                other
                @ (QueryFileError::OutsideQueries { .. } | QueryFileError::NotUtf8 { .. }) => other,
            })?;
        Ok(self.bind(rel.components().collect()))
    }

    /// Resolves `rel` to an absolute path inside the resolved `queries/` folder.
    /// `rel` must be relative, made only of plain names, start with `queries` and name
    /// something below it. The deepest existing ancestor and an existing file are
    /// canonicalized (a dangling link is refused) before anything is created, so no
    /// read, write or new folder ever goes through a link that leaves `queries/`.
    fn confine(&self, rel: &Path, create_root: bool) -> Result<PathBuf, QueryFileError> {
        use std::path::Component;
        let outside = || QueryFileError::OutsideQueries {
            path: rel.to_path_buf(),
        };
        let mut parts = rel.components();
        let plain = rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !plain || parts.next() != Some(Component::Normal("queries".as_ref())) {
            return Err(outside());
        }
        if parts.next().is_none() {
            return Err(outside());
        }
        let literal = self.dir.join("queries");
        if create_root {
            match std::fs::create_dir(&literal) {
                Err(e) if e.kind() != ErrorKind::AlreadyExists => {
                    return Err(QueryFileError::Io {
                        path: self.shown(&literal),
                        message: e.to_string(),
                    });
                }
                _ => {}
            }
        }
        let file = self.dir.join(rel);
        #[allow(
            clippy::wildcard_enum_match_arm,
            reason = "ErrorKind has too many variants to list; the rest share one arm"
        )]
        let resolve = |p: &Path| {
            std::fs::canonicalize(p).map_err(|e| match e.kind() {
                ErrorKind::NotFound => outside(),
                _ => QueryFileError::Io {
                    path: self.shown(p),
                    message: e.to_string(),
                },
            })
        };
        let root = match std::fs::symlink_metadata(&literal) {
            Ok(_) => resolve(&literal)?,
            // No `queries/` yet (only on read), so the file cannot exist.
            Err(e) => {
                return Err(QueryFileError::Io {
                    path: self.shown(&file),
                    message: e.to_string(),
                });
            }
        };
        // Below `literal`, which exists, so the walk stops at `literal` at the latest.
        let mut below = file.as_path();
        let ancestor = loop {
            let Some(parent) = below.parent() else {
                return Err(outside());
            };
            if std::fs::symlink_metadata(parent).is_ok() {
                break parent;
            }
            below = parent;
        };
        if !resolve(ancestor)?.starts_with(&root) {
            return Err(outside());
        }
        // The file itself may be a link: an escaping or dangling one is refused for
        // reading and for writing (a rename would replace the link, not follow it).
        if std::fs::symlink_metadata(&file).is_ok() && !resolve(&file)?.starts_with(&root) {
            return Err(outside());
        }
        Ok(file)
    }

    /// `path` as messages show it: relative to the workspace directory when below it, so no
    /// local absolute path reaches the user.
    fn shown(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.dir).unwrap_or(path).to_path_buf()
    }

    /// Binds a path relative to the workspace by the `bound_connection` rule.
    fn bind(&self, path: PathBuf) -> SavedQuery {
        let connection = self.bound_connection(&path);
        SavedQuery { path, connection }
    }

    /// The connection a saved query at `rel` (workspace-relative, under `queries/`) runs on.
    ///
    /// The first folder names a declared connection. Under a parent with `databases`, a file
    /// directly in its folder binds the parent and a second folder must name one of its
    /// children; a folder that resolves to no child binds nothing rather than the parent.
    pub fn bound_connection(&self, rel: &Path) -> Option<String> {
        self.folder_connection(rel)
            .filter(|name| self.resolve(name).is_ok())
    }

    /// The connection the folder of a saved query at `rel` names, whether or not it still
    /// resolves: the first folder, or `parent/database` under a declared parent with
    /// `databases`. None for a file directly in `queries/` or outside it.
    pub fn folder_connection(&self, rel: &Path) -> Option<String> {
        let parts = rel
            .components()
            .map(|c| match c {
                Component::Normal(part) => part.to_str(),
                Component::Prefix(_)
                | Component::RootDir
                | Component::CurDir
                | Component::ParentDir => None,
            })
            .collect::<Option<Vec<&str>>>()?;
        let [queries, first, rest @ ..] = parts.as_slice() else {
            return None;
        };
        if *queries != "queries" || rest.is_empty() {
            return None;
        }
        let has_children = self
            .declared(first)
            .is_some_and(|parent| parent.databases().is_some());
        match rest {
            [database, _, ..] if has_children => Some(format!("{first}/{database}")),
            _ => Some((*first).to_owned()),
        }
    }

    /// The canonical workspace directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// All connections, sorted by name.
    pub fn connections(&self) -> &[ConnectionConfig] {
        &self.connections
    }

    /// Declared and implied folders, in tree order.
    pub fn folders(&self) -> &[Folder] {
        &self.folders
    }

    /// The connection with this name, declared or derived; `resolve` says why one is missing.
    pub fn connection(&self, name: &str) -> Option<Cow<'_, ConnectionConfig>> {
        self.resolve(name).ok()
    }

    /// A declared connection borrowed, or `parent/database` derived from a parent's `databases`.
    ///
    /// Purely syntactic: `databases = "all"` accepts any valid name without asking the server.
    pub fn resolve(&self, name: &str) -> Result<Cow<'_, ConnectionConfig>, ResolveError> {
        let not_found = || ResolveError::NotFound {
            name: name.to_owned(),
        };
        let Some((parent, database)) = name.split_once('/') else {
            return self.declared(name).map(Cow::Borrowed).ok_or_else(not_found);
        };
        let config = self.declared(parent).ok_or_else(not_found)?;
        let listed = match config.databases() {
            None => {
                return Err(ResolveError::NotAParent {
                    parent: parent.to_owned(),
                });
            }
            Some(Databases::All) => None,
            Some(Databases::Listed(names)) => Some(names),
        };
        if !valid_name(database) {
            return Err(ResolveError::InvalidDatabase {
                database: database.to_owned(),
            });
        }
        if listed.is_some_and(|names| !names.iter().any(|n| n == database)) {
            return Err(ResolveError::NotListed {
                parent: parent.to_owned(),
                database: database.to_owned(),
            });
        }
        Ok(Cow::Owned(config.child(database)))
    }

    /// A connection written in dbento.toml; what edits, keychain writes and `queries/` moves act on.
    pub fn declared(&self, name: &str) -> Option<&ConnectionConfig> {
        self.connections.iter().find(|c| c.name == name)
    }

    /// The text of `dbento.toml` this workspace was loaded from.
    pub fn source_text(&self) -> &str {
        &self.source
    }

    /// The connection's keys exactly as written, before defaults are resolved.
    ///
    /// `None` when no connection has this name.
    pub fn connection_spec(&self, name: &str) -> Option<ConnectionSpec> {
        // Re-read from the source text, so the spec always matches what an edit rewrites.
        let mut raw: RawRoot = toml::from_str(&self.source).ok()?;
        let raw = raw.connections.remove(name)?;
        let mut spec = ConnectionSpec::new(Engine::parse(&raw.engine)?);
        spec.path = raw.path;
        spec.host = raw.host;
        spec.port = raw.port;
        spec.database = raw.database;
        spec.user = raw.user;
        spec.tls = raw.tls.map(|t| match t.as_str() {
            "verify" => TlsMode::Verify,
            _ => TlsMode::Off,
        });
        spec.tls_ca = raw.tls_ca;
        spec.tls_cert = raw.tls_cert;
        spec.tls_key = raw.tls_key;
        spec.read_only_user = raw.read_only_user;
        // The source text already loaded, so any word here is "all".
        spec.databases = raw.databases.map(|d| match d {
            RawDatabases::Word(_) => Databases::All,
            RawDatabases::List(names) => Databases::Listed(names),
        });
        spec.secret = raw.secret.map(|s| match s {
            RawSecret::Env(e) => SecretSource::Env(e.env),
            RawSecret::Word(w) if w == "keychain" => SecretSource::Keychain,
            RawSecret::Word(_) => SecretSource::None,
        });
        spec.read_only = raw.read_only;
        spec.confirm_writes = raw.confirm_writes;
        spec.color = raw.color.as_deref().and_then(parse_color);
        spec.folder = raw.folder.and_then(|f| parse_written(&f).ok());
        spec.statement_timeout = raw.statement_timeout;
        spec.uri = raw.uri;
        spec.url = raw.url;
        spec.namespace = raw.namespace;
        spec.auth_level = raw.auth_level.as_deref().and_then(AuthLevel::parse);
        spec.region = raw.region;
        spec.endpoint = raw.endpoint;
        spec.access_key_id = raw.access_key_id;
        spec.profile = raw.profile;
        spec.consistent_read = raw.consistent_read;
        // The source text already loaded, so `auth` is one of the known words.
        spec.ssh = raw.ssh.map(|s| SshSpec {
            host: s.host,
            port: s.port,
            user: s.user,
            auth: s.auth.as_deref().and_then(SshAuth::parse),
            identity_file: s.identity_file,
            keepalive: s.keepalive,
        });
        // The source text already loaded, so `type` is one of the known words.
        spec.proxy = raw.proxy.and_then(|p| {
            Some(ProxySpec {
                kind: ProxyKind::parse(&p.kind)?,
                host: p.host,
                port: p.port,
                user: p.user,
            })
        });
        spec.virtual_hosted = raw.virtual_hosted;
        spec.buckets = raw.buckets;
        Some(spec)
    }
}

/// Dotted path of the first key named `password` at any depth of `table`.
fn password_in(text: &str, table: &DeTable<'_>, prefix: &str) -> Option<String> {
    table.iter().find_map(|(key, value)| {
        let shown = shown_key(text, key);
        let path = if prefix.is_empty() {
            shown
        } else {
            format!("{prefix}.{shown}")
        };
        if key.get_ref().eq_ignore_ascii_case("password") {
            Some(path)
        } else {
            password_below(text, value.get_ref(), &path)
        }
    })
}

fn password_below(text: &str, value: &DeValue<'_>, path: &str) -> Option<String> {
    match value {
        DeValue::Table(t) => password_in(text, t, path),
        DeValue::Array(a) => a
            .iter()
            .find_map(|v| password_below(text, v.get_ref(), path)),
        DeValue::String(_)
        | DeValue::Integer(_)
        | DeValue::Float(_)
        | DeValue::Boolean(_)
        | DeValue::Datetime(_) => None,
    }
}

/// Whether `name` may be a connection name, or a database a `databases` list names:
/// `[A-Za-z0-9_-]+`.
pub fn valid_database_name(name: &str) -> bool {
    valid_name(name)
}

#[doc(hidden)]
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Whether `{ env = name }` may supply a secret: `DBENTO_SECRET_` then one or more ASCII
/// letters, digits or `_`.
pub fn is_env_secret_name(name: &str) -> bool {
    name.strip_prefix("DBENTO_SECRET_").is_some_and(|rest| {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

#[doc(hidden)]
pub fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A setting name is an identifier, or two identifiers joined by one dot (custom GUCs).
fn valid_setting_name(name: &str) -> bool {
    match name.split_once('.') {
        Some((a, b)) => is_identifier(a) && is_identifier(b),
        None => is_identifier(name),
    }
}

const RESERVED_SETTINGS: [&str; 4] = [
    "client_encoding",
    "bytea_output",
    "statement_timeout",
    "default_transaction_read_only",
];

/// The lowercase word `dbento.toml` uses for `c`; the inverse of `parse_color`.
#[doc(hidden)]
pub fn color_word(c: Color) -> &'static str {
    match c {
        Color::Red => "red",
        Color::Orange => "orange",
        Color::Yellow => "yellow",
        Color::Green => "green",
        Color::Teal => "teal",
        Color::Blue => "blue",
        Color::Purple => "purple",
        Color::Gray => "gray",
    }
}

fn parse_color(s: &str) -> Option<Color> {
    Some(match s {
        "red" => Color::Red,
        "orange" => Color::Orange,
        "yellow" => Color::Yellow,
        "green" => Color::Green,
        "teal" => Color::Teal,
        "blue" => Color::Blue,
        "purple" => Color::Purple,
        "gray" => Color::Gray,
        _ => return None,
    })
}

/// Loopback addresses, `localhost` and unix socket directories default to no TLS.
#[doc(hidden)]
pub fn is_local_host(host: &str) -> bool {
    // The fully qualified `localhost.` and a bracketed IPv6 literal name the same loopback.
    // Each form must match whole, so `localhost.example` or `[::1].x` stays remote.
    let name = host.strip_suffix('.').unwrap_or(host);
    let bracketed = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    host.starts_with('/')
        || name.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        || bracketed
            .and_then(|h| h.parse::<Ipv6Addr>().ok())
            .is_some_and(|ip| ip.is_loopback())
}

/// Why an `endpoint` was refused; neither case holds the text, which may hold credentials.
enum EndpointFault {
    /// The endpoint carries a user or password.
    Secret(&'static str),
    Invalid(&'static str),
}

const ENDPOINT_EXTRAS: &str = "`endpoint` must not hold a user, a path, a query or a fragment";

/// Ok when `text` is a usable endpoint. Userinfo is judged after parse and scheme, so a
/// malformed or non-http endpoint stays invalid even when it also holds a user.
fn endpoint_rule(text: &str) -> Result<(), EndpointFault> {
    const NOT_HTTP: &str = "`endpoint` must be an http or https URL";
    let url = url::Url::parse(text).map_err(|_| EndpointFault::Invalid(NOT_HTTP))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(EndpointFault::Invalid(NOT_HTTP));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(EndpointFault::Secret(ENDPOINT_EXTRAS));
    }
    if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
        return Err(EndpointFault::Invalid(ENDPOINT_EXTRAS));
    }
    // Plain http is fine only when the request never leaves this machine.
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if url.scheme() == "http" && !loopback {
        return Err(EndpointFault::Invalid(
            "`endpoint` uses http on a host that is not this machine: use https; signed requests over http expose the data",
        ));
    }
    Ok(())
}

/// Postgres takes whole milliseconds in an i32, and 0 there means no timeout.
#[doc(hidden)]
pub fn timeout_in_range(d: Duration) -> bool {
    !d.is_zero() && d.as_micros().div_ceil(1000) <= i32::MAX as u128
}

impl ConnectionConfig {
    // `name` is a valid one, so any message may quote it.
    fn build(name: String, raw: RawConnection, dir: &Path) -> Result<Self, OpenError> {
        let invalid = |message: String| OpenError::Invalid {
            connection: name.clone(),
            message,
        };
        let secret = |key: &str, message: String| OpenError::Secret {
            connection: name.clone(),
            key: key.to_owned(),
            message,
        };

        let engine = Engine::parse(&raw.engine).ok_or_else(|| {
            invalid(format!(
                "unknown engine `{}`; use postgres, mysql, mssql, sqlite, duckdb, mongodb, surrealdb, redis, dynamodb, s3 or libsql",
                refused_text(&raw.engine)
            ))
        })?;
        let color = match raw.color.as_deref() {
            None => None,
            Some(c) => Some(
                parse_color(c)
                    .ok_or_else(|| invalid(format!("unknown color `{}`", refused_text(c))))?,
            ),
        };
        let folder = match raw.folder.as_deref() {
            None => None,
            Some(f) => Some(parse_written(f).map_err(|e| invalid(format!("{e}")))?),
        };
        let statement_timeout = match raw.statement_timeout.as_deref() {
            None => None,
            Some(t) => {
                let shown = refused_text(t);
                // The reason may quote a part of the text, so it goes where the text does.
                let d = parse_duration(t).map_err(|e| {
                    invalid(if shown == WITHHELD {
                        format!("statement_timeout `{WITHHELD}` is not a duration such as `30s`")
                    } else {
                        format!("statement_timeout `{shown}`: {e}")
                    })
                })?;
                if !timeout_in_range(d) {
                    return Err(invalid(format!(
                        "statement_timeout `{shown}` must be above zero and at most 2147483647ms"
                    )));
                }
                Some(d)
            }
        };

        let mut config = ConnectionConfig {
            name: name.clone(),
            engine,
            mariadb: raw.engine == "mariadb",
            read_only: raw.read_only.unwrap_or(false),
            color,
            confirm_writes: raw.confirm_writes,
            transaction_mode: match raw.transaction_mode {
                None | Some(RawTransactionMode::Auto) => TransactionMode::Auto,
                Some(RawTransactionMode::Manual) => TransactionMode::Manual,
            },
            folder,
            // Resolved by `Workspace::from_text` once every folder is known.
            effective_color: color,
            statement_timeout,
            secret_source: SecretSource::None,
            path: None,
            file_path: None,
            host: None,
            port: None,
            database: None,
            user: None,
            tls: None,
            tls_ca: None,
            tls_cert: None,
            tls_key: None,
            settings: BTreeMap::new(),
            read_only_user: None,
            databases: None,
            parent: None,
            uri: None,
            url: None,
            namespace: None,
            auth_level: None,
            region: None,
            endpoint: None,
            access_key_id: None,
            profile: None,
            consistent_read: false,
            ssh: None,
            proxy: None,
            virtual_hosted: false,
            buckets: None,
            ai: None,
        };

        // Checked ahead of the per-engine rules, whose messages would call it a postgres key.
        if engine != Engine::Mssql && raw.read_only_user.is_some() {
            return Err(invalid(format!(
                "`read_only_user` is a mssql key, not valid for {}",
                engine.name()
            )));
        }
        if engine != Engine::Mongodb && raw.uri.is_some() {
            return Err(invalid(format!(
                "`uri` is a mongodb key, not valid for {}",
                engine.name()
            )));
        }
        if engine != Engine::Libsql && raw.url.is_some() {
            return Err(invalid(format!(
                "`url` is a libsql key, not valid for {}",
                engine.name()
            )));
        }
        if engine != Engine::Surrealdb {
            for (key, present) in [
                ("namespace", raw.namespace.is_some()),
                ("auth_level", raw.auth_level.is_some()),
            ] {
                if present {
                    return Err(invalid(format!(
                        "`{key}` is a surrealdb key, not valid for {}",
                        engine.name()
                    )));
                }
            }
        }
        if !matches!(engine, Engine::Dynamodb | Engine::S3) {
            for (key, present) in [
                ("region", raw.region.is_some()),
                ("endpoint", raw.endpoint.is_some()),
                ("access_key_id", raw.access_key_id.is_some()),
                ("profile", raw.profile.is_some()),
            ] {
                if present {
                    return Err(invalid(format!(
                        "`{key}` is a dynamodb and s3 key, not valid for {}",
                        engine.name()
                    )));
                }
            }
        }
        if engine != Engine::Dynamodb && raw.consistent_read.is_some() {
            return Err(invalid(format!(
                "`consistent_read` is a dynamodb key, not valid for {}",
                engine.name()
            )));
        }
        if engine != Engine::S3 {
            for (key, present) in [
                ("virtual_hosted", raw.virtual_hosted.is_some()),
                ("buckets", raw.buckets.is_some()),
            ] {
                if present {
                    return Err(invalid(format!(
                        "`{key}` is an s3 key, not valid for {}",
                        engine.name()
                    )));
                }
            }
        }

        // Manual mode needs typed transaction control and a writable session; a session forced
        // read-only at run time is refused when it begins, not here.
        if config.transaction_mode == TransactionMode::Manual {
            if !engine.capabilities().manual_transactions {
                return Err(invalid(format!(
                    "`transaction_mode = \"manual\"` is not supported on {} yet",
                    config.engine_label()
                )));
            }
            if config.read_only {
                return Err(invalid(
                    "`transaction_mode = \"manual\"` needs a writable connection, but `read_only` is true"
                        .to_owned(),
                ));
            }
        }

        // Ahead of the per-engine rules, so its message wins over a "postgres key" one.
        if let Some(raw_databases) = raw.databases {
            match engine {
                Engine::Postgres | Engine::Mssql => {
                    config.databases = Some(databases(raw_databases, engine).map_err(invalid)?);
                }
                Engine::Mysql => {
                    return Err(invalid(
                        "`databases` is not valid for mysql: leave `database` empty to browse every database as a schema"
                            .to_owned(),
                    ));
                }
                Engine::Sqlite
                | Engine::Duckdb
                | Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3
                | Engine::Libsql => {
                    return Err(invalid(format!(
                        "`databases` is a postgres and mssql key, not valid for {}",
                        engine.name()
                    )));
                }
            }
        }

        match engine {
            // The file engines share one shape: a path resolved against the workspace.
            Engine::Sqlite | Engine::Duckdb => {
                let ename = engine.name();
                for (key, present) in [
                    ("host", raw.host.is_some()),
                    ("port", raw.port.is_some()),
                    ("database", raw.database.is_some()),
                    ("user", raw.user.is_some()),
                    ("secret", raw.secret.is_some()),
                    ("tls", raw.tls.is_some()),
                    ("tls_ca", raw.tls_ca.is_some()),
                    ("tls_cert", raw.tls_cert.is_some()),
                    ("tls_key", raw.tls_key.is_some()),
                    ("settings", raw.settings.is_some()),
                ] {
                    if present {
                        return Err(invalid(format!(
                            "`{key}` is a postgres key, not valid for {ename}"
                        )));
                    }
                }
                let path = raw
                    .path
                    .ok_or_else(|| invalid(format!("{ename} needs `path`")))?;
                config.file_path = Some(dir.join(&path));
                config.path = Some(path);
            }
            // MySQL and SQL Server share the server keys; only Postgres needs a database or
            // takes settings.
            Engine::Postgres | Engine::Mysql | Engine::Mssql => {
                let ename = engine.name();
                if raw.path.is_some() {
                    return Err(invalid(format!(
                        "`path` is a sqlite key, not valid for {ename}"
                    )));
                }
                if engine != Engine::Postgres && raw.settings.is_some() {
                    return Err(invalid(format!(
                        "`settings` is a postgres key, not valid for {ename}"
                    )));
                }
                // No client certificate on SQL Server; refused before the pair rules so
                // either key alone is named as not valid rather than as half a pair.
                if engine == Engine::Mssql {
                    for (key, present) in [
                        ("tls_cert", raw.tls_cert.is_some()),
                        ("tls_key", raw.tls_key.is_some()),
                    ] {
                        if present {
                            return Err(invalid(format!("`{key}` is not valid for mssql")));
                        }
                    }
                    if raw
                        .read_only_user
                        .as_deref()
                        .is_some_and(|u| u.trim().is_empty())
                    {
                        return Err(invalid("`read_only_user` must not be empty".to_owned()));
                    }
                    config.read_only_user = raw.read_only_user;
                }
                let host = raw
                    .host
                    .ok_or_else(|| invalid(format!("{ename} needs `host`")))?;
                config.database = match (engine, raw.database) {
                    (Engine::Postgres, None) => {
                        return Err(invalid("postgres needs `database`".to_owned()));
                    }
                    (_, database) => database,
                };
                config.user = Some(
                    raw.user
                        .ok_or_else(|| invalid(format!("{ename} needs `user`")))?,
                );
                config.port = Some(raw.port.unwrap_or(match engine {
                    Engine::Mysql => 3306,
                    Engine::Mssql => 1433,
                    Engine::Postgres
                    | Engine::Sqlite
                    | Engine::Duckdb
                    | Engine::Mongodb
                    | Engine::Surrealdb
                    | Engine::Redis
                    | Engine::Dynamodb
                    | Engine::S3
                    | Engine::Libsql => 5432,
                }));
                config.secret_source = secret_source(raw.secret).map_err(invalid)?;
                // SQL Server verifies on every host: its `off` is not plaintext, so the
                // local-host exception of Postgres and MySQL does not carry over.
                let local_off = engine != Engine::Mssql && is_local_host(&host);
                config
                    .set_tls(
                        local_off,
                        raw.tls,
                        raw.tls_ca,
                        raw.tls_cert,
                        raw.tls_key,
                        dir,
                    )
                    .map_err(invalid)?;
                for (key, value) in raw.settings.unwrap_or_default() {
                    if !valid_setting_name(&key) {
                        return Err(invalid(format!(
                            "settings name `{}` is not an identifier",
                            refused_text(&key)
                        )));
                    }
                    if RESERVED_SETTINGS
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(&key))
                    {
                        return Err(invalid(format!("settings name `{key}` is reserved")));
                    }
                    config.settings.insert(key, value);
                }
                config.host = Some(host);
            }
            // Every server setting lives in the URI, so each key names the form that replaces it.
            Engine::Mongodb => {
                for (key, present, hint) in [
                    ("host", raw.host.is_some(), "put it in `uri`"),
                    ("port", raw.port.is_some(), "put it in `uri` as host:port"),
                    (
                        "database",
                        raw.database.is_some(),
                        "put it in `uri` as /<database>",
                    ),
                    ("user", raw.user.is_some(), "put it in `uri` as user@"),
                    ("path", raw.path.is_some(), "use `uri`"),
                    (
                        "settings",
                        raw.settings.is_some(),
                        "put options in `uri` after ?",
                    ),
                    ("tls", raw.tls.is_some(), "put tls=true in `uri`"),
                    ("tls_ca", raw.tls_ca.is_some(), "put tlsCAFile in `uri`"),
                    (
                        "tls_cert",
                        raw.tls_cert.is_some(),
                        "put tlsCertificateKeyFile in `uri`",
                    ),
                    (
                        "tls_key",
                        raw.tls_key.is_some(),
                        "put tlsCertificateKeyFile in `uri`",
                    ),
                ] {
                    if present {
                        return Err(invalid(format!("`{key}` is not valid for mongodb; {hint}")));
                    }
                }
                let uri = raw
                    .uri
                    .ok_or_else(|| invalid("mongodb needs `uri`".to_owned()))?;
                let info = crate::mongo_uri::check(&uri).map_err(|fault| match fault {
                    crate::mongo_uri::UriFault::Secret(m) => secret("uri", m),
                    crate::mongo_uri::UriFault::Invalid(m) => invalid(m),
                })?;
                config.secret_source = match (&info.user, raw.secret) {
                    (Some(_), secret) => secret_source(secret).map_err(invalid)?,
                    (None, None) => SecretSource::None,
                    (None, Some(RawSecret::Word(w))) if w == "none" => SecretSource::None,
                    (None, Some(_)) => {
                        return Err(invalid("`secret` needs a user in `uri`".to_owned()));
                    }
                };
                config.uri = Some(uri);
                config.user = info.user;
                config.database = Some(info.database);
            }
            Engine::Surrealdb => {
                for (key, present) in [
                    ("path", raw.path.is_some()),
                    ("settings", raw.settings.is_some()),
                    ("tls_cert", raw.tls_cert.is_some()),
                    ("tls_key", raw.tls_key.is_some()),
                ] {
                    if present {
                        return Err(invalid(format!("`{key}` is not valid for surrealdb")));
                    }
                }
                let host = raw
                    .host
                    .ok_or_else(|| invalid("surrealdb needs `host`".to_owned()))?;
                let name = |key: &str, value: Option<String>| match value {
                    None => Err(invalid(format!("surrealdb needs `{key}`"))),
                    Some(v) if v.trim().is_empty() => {
                        Err(invalid(format!("`{key}` must not be empty")))
                    }
                    Some(v) => Ok(v),
                };
                config.namespace = Some(name("namespace", raw.namespace)?);
                config.database = Some(name("database", raw.database)?);
                // No user is an anonymous session, which signs in with nothing, so a level or
                // a secret there could only be a mistake. A blank user is no user.
                let user = raw.user.filter(|u| !u.trim().is_empty());
                (config.auth_level, config.secret_source) = match (&user, raw.auth_level) {
                    (Some(_), None) => {
                        return Err(invalid(
                            "surrealdb needs `auth_level` with `user`".to_owned(),
                        ));
                    }
                    (Some(_), Some(word)) => {
                        let level = AuthLevel::parse(&word).ok_or_else(|| {
                            invalid(format!(
                                "auth_level `{}` must be \"root\", \"namespace\" or \"database\"",
                                refused_text(&word)
                            ))
                        })?;
                        (Some(level), secret_source(raw.secret).map_err(invalid)?)
                    }
                    (None, Some(_)) => {
                        return Err(invalid("`auth_level` needs `user`".to_owned()));
                    }
                    (None, None) => match raw.secret {
                        None => (None, SecretSource::None),
                        Some(RawSecret::Word(w)) if w == "none" => (None, SecretSource::None),
                        Some(_) => return Err(invalid("`secret` needs `user`".to_owned())),
                    },
                };
                config.user = user;
                config.port = Some(raw.port.unwrap_or(8000));
                config.tls = Some(
                    raw.tls
                        .as_deref()
                        .map_or(Ok(TlsMode::Verify), tls_mode)
                        .map_err(invalid)?,
                );
                config.tls_ca = raw.tls_ca.map(|p| dir.join(p));
                config.host = Some(host);
            }
            Engine::Redis => {
                for (key, present) in [
                    ("path", raw.path.is_some()),
                    ("settings", raw.settings.is_some()),
                ] {
                    if present {
                        return Err(invalid(format!("`{key}` is not valid for redis")));
                    }
                }
                let host = raw.host.unwrap_or_else(|| "127.0.0.1".to_owned());
                // The DB index is stored canonical so `007` and `7` are the same session.
                let database = raw.database.unwrap_or_else(|| "0".to_owned());
                let index = database.parse::<u32>().map_err(|_| {
                    invalid("redis `database` must be a DB index (0, 1, ...)".to_owned())
                })?;
                config.database = Some(index.to_string());
                // A blank user is the server's `default` user.
                config.user = raw.user.filter(|u| !u.trim().is_empty());
                config.port = Some(raw.port.unwrap_or(6379));
                config.secret_source = secret_source(raw.secret).map_err(invalid)?;
                config
                    .set_tls(
                        is_local_host(&host),
                        raw.tls,
                        raw.tls_ca,
                        raw.tls_cert,
                        raw.tls_key,
                        dir,
                    )
                    .map_err(invalid)?;
                config.host = Some(host);
            }
            // The SDK finds the server from the region or `endpoint` and signs with an access
            // key, so the server keys of other engines each name the key that replaces them.
            Engine::Dynamodb | Engine::S3 => {
                let ename = engine.name();
                for (key, present, hint) in [
                    ("host", raw.host.is_some(), "; use `endpoint`"),
                    ("port", raw.port.is_some(), "; use `endpoint`"),
                    ("database", raw.database.is_some(), ""),
                    ("user", raw.user.is_some(), "; use `access_key_id`"),
                    ("path", raw.path.is_some(), ""),
                    ("settings", raw.settings.is_some(), ""),
                    ("tls", raw.tls.is_some(), ""),
                    ("tls_ca", raw.tls_ca.is_some(), ""),
                    ("tls_cert", raw.tls_cert.is_some(), ""),
                    ("tls_key", raw.tls_key.is_some(), ""),
                ] {
                    if present {
                        return Err(invalid(format!("`{key}` is not valid for {ename}{hint}")));
                    }
                }
                // A profile names a whole identity, keys included, so a written key would
                // silently compete with it.
                if raw.profile.is_some() && raw.access_key_id.is_some() {
                    return Err(invalid(
                        "`profile` and `access_key_id` are exclusive: the profile supplies its own keys"
                            .to_owned(),
                    ));
                }
                // Without an access key the credentials come from the profile or the default
                // chain, so a secret would have nothing to pair with; with one, an unsigned
                // request is useless.
                config.secret_source = match (&raw.access_key_id, raw.secret) {
                    (Some(_), Some(RawSecret::Word(w))) if w == "none" => {
                        return Err(invalid(format!(
                            "secret \"none\" is not valid for {ename}: an unsigned request always fails"
                        )));
                    }
                    (Some(_), secret) => secret_source(secret).map_err(invalid)?,
                    (None, None) => SecretSource::None,
                    (None, Some(_)) => {
                        return Err(invalid(
                            "`secret` needs `access_key_id`; without it the credentials come from the profile or the AWS default chain"
                                .to_owned(),
                        ));
                    }
                };
                for (key, value) in [
                    ("region", &raw.region),
                    ("access_key_id", &raw.access_key_id),
                    ("profile", &raw.profile),
                ] {
                    if value.as_deref().is_some_and(|v| v.trim().is_empty()) {
                        return Err(invalid(format!("`{key}` must not be empty")));
                    }
                }
                // The name reaches error messages and the SDK's profile lookup verbatim.
                if raw
                    .profile
                    .as_deref()
                    .is_some_and(|p| p.chars().any(char::is_control))
                {
                    return Err(invalid(
                        "`profile` must not contain control characters".to_owned(),
                    ));
                }
                if let Some(endpoint) = &raw.endpoint {
                    endpoint_rule(endpoint).map_err(|fault| match fault {
                        EndpointFault::Secret(m) => secret("endpoint", m.to_owned()),
                        EndpointFault::Invalid(m) => invalid(m.to_owned()),
                    })?;
                }
                config.region = raw.region;
                config.endpoint = raw.endpoint;
                config.access_key_id = raw.access_key_id;
                config.profile = raw.profile;
                // Always false on s3: the guard above refuses the key there.
                config.consistent_read = raw.consistent_read.unwrap_or(false);
                // The s3-only keys; the guard above keeps them off dynamodb.
                if raw.virtual_hosted.is_some() && config.endpoint.is_none() {
                    return Err(invalid(
                        "`virtual_hosted` needs `endpoint`: AWS itself is always virtual-hosted"
                            .to_owned(),
                    ));
                }
                config.virtual_hosted = raw.virtual_hosted.unwrap_or(false);
                if let Some(names) = &raw.buckets {
                    bucket_names(names).map_err(invalid)?;
                }
                config.buckets = raw.buckets;
            }
            // The server, its port and its TLS all come from `url`; only the token and a
            // private CA sit beside it.
            Engine::Libsql => {
                for (key, present, hint) in [
                    ("host", raw.host.is_some(), "; put it in `url`"),
                    ("port", raw.port.is_some(), "; put it in `url`"),
                    ("database", raw.database.is_some(), ""),
                    ("user", raw.user.is_some(), ""),
                    ("path", raw.path.is_some(), ""),
                    ("settings", raw.settings.is_some(), ""),
                    ("tls", raw.tls.is_some(), "; the `url` scheme decides"),
                    ("tls_cert", raw.tls_cert.is_some(), ""),
                    ("tls_key", raw.tls_key.is_some(), ""),
                ] {
                    if present {
                        return Err(invalid(format!("`{key}` is not valid for libsql{hint}")));
                    }
                }
                let url = raw
                    .url
                    .ok_or_else(|| invalid("libsql needs `url`".to_owned()))?;
                crate::libsql_url::check(&url).map_err(|fault| match fault {
                    crate::libsql_url::UrlFault::Secret(m) => secret("url", m.to_owned()),
                    crate::libsql_url::UrlFault::Invalid(m) => invalid(m.to_owned()),
                })?;
                config.secret_source = secret_source(raw.secret).map_err(invalid)?;
                config.tls_ca = raw.tls_ca.map(|p| dir.join(p));
                config.url = Some(url);
            }
        }
        // After the engine rules, so their messages win; a tunnel needs a TCP server host.
        if let Some(ssh) = raw.ssh {
            match engine {
                Engine::S3 | Engine::Sqlite | Engine::Duckdb | Engine::Libsql => {
                    return Err(invalid(format!("`ssh` is not valid for {}", engine.name())));
                }
                Engine::Postgres if config.host.as_deref().is_some_and(|h| h.starts_with('/')) => {
                    return Err(invalid(
                        "a postgres socket cannot be reached over SSH".to_owned(),
                    ));
                }
                Engine::Mongodb
                    if config
                        .uri
                        .as_deref()
                        .is_some_and(crate::mongo_uri::has_socket_host) =>
                {
                    return Err(invalid(
                        "a mongodb socket cannot be reached over SSH".to_owned(),
                    ));
                }
                Engine::Postgres
                | Engine::Mysql
                | Engine::Mssql
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Mongodb
                | Engine::Dynamodb => {}
            }
            config.ssh = Some(ssh_config(ssh).map_err(invalid)?);
        }
        // After the tunnel, so engine and ssh messages win. The proxy dials a TCP server by name;
        // beside ssh that is the first SSH hop: ssh already refused sockets, and plain http rides
        // inside the encrypted tunnel, so only a connection without ssh needs these checks.
        if let Some(proxy) = raw.proxy {
            if !proxy_engine(engine) {
                return Err(invalid(format!(
                    "`proxy` is not valid for {}",
                    engine.name()
                )));
            }
            if config.ssh.is_none() {
                match engine {
                    Engine::Postgres
                        if config.host.as_deref().is_some_and(|h| h.starts_with('/')) =>
                    {
                        return Err(invalid(
                            "a postgres socket cannot be reached through a proxy".to_owned(),
                        ));
                    }
                    Engine::Mongodb
                        if config
                            .uri
                            .as_deref()
                            .is_some_and(crate::mongo_uri::has_socket_host) =>
                    {
                        return Err(invalid(
                            "a mongodb socket cannot be reached through a proxy".to_owned(),
                        ));
                    }
                    // Signed requests over plain http would cross the proxy readable,
                    // loopback or not.
                    Engine::Dynamodb
                        if config.endpoint.as_deref().is_some_and(|e| {
                            e.trim_start()
                                .split_once("://")
                                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http"))
                        }) =>
                    {
                        return Err(invalid(
                            "`endpoint` uses plain http, which cannot go through a proxy"
                                .to_owned(),
                        ));
                    }
                    Engine::Postgres
                    | Engine::Mysql
                    | Engine::Mssql
                    | Engine::Surrealdb
                    | Engine::Redis
                    | Engine::Mongodb
                    | Engine::Dynamodb
                    | Engine::S3
                    | Engine::Sqlite
                    | Engine::Duckdb
                    | Engine::Libsql => {}
                }
            }
            config.proxy = Some(proxy_config(proxy).map_err(invalid)?);
        }
        // Last, so engine-rule messages win and `tls_cert` is already resolved.
        if let Some(ai) = raw.ai {
            config.ai = Some(config.ai_config(ai)?);
        }
        Ok(config)
    }

    // The `ai` table's rules: the engine first, then `ai.user`, the client certificate, and
    // finally each hidden name, so a refusal of the whole table wins over one of its entries.
    fn ai_config(&self, raw: RawAi) -> Result<AiConfig, OpenError> {
        let invalid = |message: String| OpenError::InvalidAi {
            connection: self.name.clone(),
            message,
        };
        let engine = self.engine;
        match engine {
            Engine::Postgres | Engine::Sqlite | Engine::Mysql | Engine::Mssql => {}
            Engine::Duckdb
            | Engine::Mongodb
            | Engine::Surrealdb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3
            | Engine::Libsql => {
                let shown = if self.mariadb {
                    "mariadb"
                } else {
                    engine.name()
                };
                return Err(invalid(format!("`ai` is not valid for {shown}")));
            }
        }
        if engine == Engine::Sqlite && raw.user.is_some() {
            return Err(invalid(
                "`ai.user` is not valid for sqlite, which has no logins".to_owned(),
            ));
        }
        if raw.user.as_deref().is_some_and(|u| u.trim().is_empty()) {
            return Err(invalid("`ai.user` must not be empty".to_owned()));
        }
        if matches!(engine, Engine::Postgres | Engine::Mysql | Engine::Mssql)
            && raw.user.is_none()
            && !raw.hidden.is_empty()
        {
            return Err(invalid(
                "`ai.hidden` needs `ai.user`, the account MCP sessions run as".to_owned(),
            ));
        }
        // The same certificate would be presented for the AI login and map to the main user.
        if self.tls_cert.is_some() {
            return Err(invalid(
                "`ai` cannot be used with `tls_cert`, which would log the AI in as the main user"
                    .to_owned(),
            ));
        }
        let mut hidden: Vec<HiddenColumn> = Vec::with_capacity(raw.hidden.len());
        for (at, name) in raw.hidden.into_iter().enumerate() {
            let refuse = |message: String| OpenError::InvalidHidden {
                connection: self.name.clone(),
                name: refused_text(&name).into_owned(),
                message: format!("{} {message}", refused_entry("ai.hidden", at, &name)),
            };
            let column = HiddenColumn::parse(&name, engine).map_err(refuse)?;
            if self.databases.is_some() && column.database().is_none() {
                return Err(refuse(
                    "needs database.schema.table.column on a connection with `databases`"
                        .to_owned(),
                ));
            }
            // SQLite resolves names regardless of ASCII case; Postgres matches them as stored;
            // MySQL folds only column names, so database and table stay exact; SQL Server's
            // default collations fold every part, so a case variant counts as a duplicate.
            let same = |other: &HiddenColumn| match engine {
                Engine::Sqlite => {
                    other.table().eq_ignore_ascii_case(column.table())
                        && other.column().eq_ignore_ascii_case(column.column())
                }
                Engine::Mysql => {
                    other.schema() == column.schema()
                        && other.table() == column.table()
                        && other.column().eq_ignore_ascii_case(column.column())
                }
                Engine::Mssql => {
                    let fold = |a: Option<&str>, b: Option<&str>| match (a, b) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                        (None, None) => true,
                        (Some(_), None) | (None, Some(_)) => false,
                    };
                    fold(other.database(), column.database())
                        && fold(other.schema(), column.schema())
                        && other.table().eq_ignore_ascii_case(column.table())
                        && other.column().eq_ignore_ascii_case(column.column())
                }
                Engine::Postgres
                | Engine::Duckdb
                | Engine::Mongodb
                | Engine::Surrealdb
                | Engine::Redis
                | Engine::Dynamodb
                | Engine::S3
                | Engine::Libsql => *other == column,
            };
            if hidden.iter().any(same) {
                return Err(refuse("is listed twice".to_owned()));
            }
            hidden.push(column);
        }
        Ok(AiConfig::new(raw.user, hidden))
    }

    // Postgres's TLS keys: `verify` unless written or `local_off`, a CA path, and a client
    // certificate only as a whole pair inside verified TLS, since it is useless otherwise.
    fn set_tls(
        &mut self,
        local_off: bool,
        tls: Option<String>,
        ca: Option<String>,
        cert: Option<String>,
        key: Option<String>,
        dir: &Path,
    ) -> Result<(), String> {
        let mode = match tls.as_deref() {
            Some(word) => tls_mode(word)?,
            None if local_off => TlsMode::Off,
            None => TlsMode::Verify,
        };
        self.tls = Some(mode);
        self.tls_ca = ca.map(|p| dir.join(p));
        match (cert, key) {
            (None, None) => {}
            (Some(_), None) => return Err("`tls_cert` needs `tls_key`".to_owned()),
            (None, Some(_)) => return Err("`tls_key` needs `tls_cert`".to_owned()),
            (Some(_), Some(_)) if mode != TlsMode::Verify => {
                return Err("`tls_cert` and `tls_key` need tls = \"verify\"".to_owned());
            }
            (Some(cert), Some(key)) => {
                self.tls_cert = Some(dir.join(cert));
                self.tls_key = Some(dir.join(key));
            }
        }
        Ok(())
    }

    /// The connection name from `dbento.toml`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The database engine.
    pub fn engine(&self) -> Engine {
        self.engine
    }

    /// The engine as people name it: `mariadb` for a connection written that way, else
    /// [`Engine::name`].
    pub fn engine_label(&self) -> &'static str {
        if self.mariadb {
            "mariadb"
        } else {
            self.engine.name()
        }
    }

    /// Whether every statement runs read-only.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// The color tag, if set.
    pub fn color(&self) -> Option<Color> {
        self.color
    }

    /// The folder this connection sits in, if any.
    pub fn folder(&self) -> Option<&FolderPath> {
        self.folder.as_ref()
    }

    /// The own colour, else the colour inherited from the nearest folder that has one.
    pub fn effective_color(&self) -> Option<Color> {
        self.effective_color
    }

    /// Whether the effective colour is red, which marks production.
    pub fn is_production(&self) -> bool {
        self.effective_color == Some(Color::Red)
    }

    /// Whether a statement that may write asks first: `confirm_writes` if set, else production.
    pub fn confirms_writes(&self) -> bool {
        self.confirm_writes.unwrap_or(self.is_production())
    }

    /// How the app opens transactions on this connection's query tabs.
    pub fn transaction_mode(&self) -> TransactionMode {
        self.transaction_mode
    }

    /// The configured statement timeout, if any.
    pub fn statement_timeout(&self) -> Option<Duration> {
        self.statement_timeout
    }

    /// Whether a session opened with either would be the same: everything but colour and folder.
    pub fn same_session(&self, other: &ConnectionConfig) -> bool {
        self.session_key() == other.session_key()
    }

    /// Whether a secret saved for one is sent to the same server as the same user by the other:
    /// the engines and the secret pins are equal. Name, colour, folder and session settings
    /// are ignored.
    pub fn same_login(&self, other: &ConnectionConfig) -> bool {
        self.engine == other.engine && self.secret_pin() == other.secret_pin()
    }

    /// The dbento.toml keys whose resolved values differ, in FORMAT.md order (`mariadb` reports
    /// as `engine`); name, colour and folder are never listed.
    pub fn differing_keys(&self, other: &ConnectionConfig) -> Vec<&'static str> {
        // Labels and derived fields are skipped; `path` is judged by the file it resolves to.
        let ConnectionConfig {
            name: _,
            color: _,
            confirm_writes: _,
            transaction_mode: _,
            folder: _,
            effective_color: _,
            parent: _,
            path: _,
            engine,
            mariadb,
            read_only,
            statement_timeout,
            file_path,
            host,
            database,
            user,
            port,
            secret_source,
            tls,
            tls_ca,
            tls_cert,
            tls_key,
            settings,
            databases,
            read_only_user,
            uri,
            url,
            namespace,
            auth_level,
            region,
            endpoint,
            access_key_id,
            profile,
            consistent_read,
            ssh,
            proxy,
            virtual_hosted,
            buckets,
            ai,
        } = self;
        [
            (
                "engine",
                *engine != other.engine || *mariadb != other.mariadb,
            ),
            ("read_only", *read_only != other.read_only),
            (
                "statement_timeout",
                *statement_timeout != other.statement_timeout,
            ),
            ("path", *file_path != other.file_path),
            ("host", *host != other.host),
            ("database", *database != other.database),
            ("user", *user != other.user),
            ("port", *port != other.port),
            ("secret", *secret_source != other.secret_source),
            ("tls", *tls != other.tls),
            ("tls_ca", *tls_ca != other.tls_ca),
            ("tls_cert", *tls_cert != other.tls_cert),
            ("tls_key", *tls_key != other.tls_key),
            ("settings", *settings != other.settings),
            ("databases", *databases != other.databases),
            ("read_only_user", *read_only_user != other.read_only_user),
            ("uri", *uri != other.uri),
            ("url", *url != other.url),
            ("namespace", *namespace != other.namespace),
            ("auth_level", *auth_level != other.auth_level),
            ("region", *region != other.region),
            ("endpoint", *endpoint != other.endpoint),
            ("access_key_id", *access_key_id != other.access_key_id),
            ("profile", *profile != other.profile),
            ("consistent_read", *consistent_read != other.consistent_read),
            ("ssh", *ssh != other.ssh),
            ("proxy", *proxy != other.proxy),
            ("virtual_hosted", *virtual_hosted != other.virtual_hosted),
            ("buckets", *buckets != other.buckets),
            ("ai", *ai != other.ai),
        ]
        .into_iter()
        .filter_map(|(key, differs)| differs.then_some(key))
        .collect()
    }

    /// The canonical, versioned, secret-free encoding of every field `same_session` compares:
    /// equal for two configs exactly when `same_session` is true.
    pub fn session_binding(&self) -> String {
        #[allow(clippy::expect_used)] // a struct of strings and numbers has no unserializable value
        serde_json::to_string(&self.session_key())
            .expect("a struct of strings and numbers serializes")
    }

    /// `user@host:port/database` for Postgres, `user@host:port` plus any `/database` for
    /// MySQL and SQL Server, the path as written for SQLite and DuckDB, the URI for MongoDB,
    /// `host:port/namespace/database` after any `user@` for SurrealDB, and
    /// `host:port/<db index>` after any `user@` for Redis, and `<region> at <endpoint>` for
    /// DynamoDB and S3, with `(region from environment)` for a missing region (`(region from
    /// profile or environment)` with a profile) and ` via profile <name>` after a profile, and
    /// `host[:port][/path]` for libsql, the port only when not the scheme's default.
    /// A part that may hold a login reads `(withheld)`.
    pub fn display_target(&self) -> String {
        use crate::login_field::{FieldKind, shown};
        let text = |kind, value: &Option<String>| {
            value
                .as_deref()
                .map(|v| shown(kind, v).into_owned())
                .unwrap_or_default()
        };
        let name = |value| text(FieldKind::Name, value);
        let (user, host) = (
            text(FieldKind::User, &self.user),
            text(FieldKind::Host, &self.host),
        );
        // The engines whose user is optional leave its `@` out too.
        let at = || {
            self.user
                .as_ref()
                .map_or_else(String::new, |_| format!("{user}@"))
        };
        match self.engine {
            Engine::Sqlite | Engine::Duckdb => text(FieldKind::Path, &self.path),
            Engine::Mysql | Engine::Mssql => {
                let default_port = if self.engine == Engine::Mysql {
                    3306
                } else {
                    1433
                };
                let mut target = format!("{user}@{host}:{}", self.port.unwrap_or(default_port),);
                if self.database.is_some() {
                    target.push('/');
                    target.push_str(&name(&self.database));
                }
                target
            }
            Engine::Postgres => format!(
                "{user}@{host}:{}/{}",
                self.port.unwrap_or(5432),
                name(&self.database),
            ),
            Engine::Mongodb => text(FieldKind::Uri, &self.uri),
            Engine::Surrealdb => format!(
                "{}{host}:{}/{}/{}",
                at(),
                self.port.unwrap_or(8000),
                name(&self.namespace),
                name(&self.database),
            ),
            Engine::Redis => format!(
                "{}{host}:{}/{}",
                at(),
                self.port.unwrap_or(6379),
                shown(FieldKind::Name, self.database.as_deref().unwrap_or("0")),
            ),
            Engine::Dynamodb | Engine::S3 => {
                let region = match &self.region {
                    Some(_) => name(&self.region),
                    None if self.profile.is_some() => {
                        "(region from profile or environment)".to_owned()
                    }
                    None => "(region from environment)".to_owned(),
                };
                let mut target = match &self.endpoint {
                    Some(endpoint) => format!("{region} at {endpoint}"),
                    None => region,
                };
                if self.profile.is_some() {
                    target.push_str(" via profile ");
                    target.push_str(&name(&self.profile));
                }
                target
            }
            Engine::Libsql => self
                .url
                .as_deref()
                .and_then(crate::libsql_url::display)
                .unwrap_or_default(),
        }
    }

    /// `path` as written, before it is resolved against the workspace.
    #[doc(hidden)]
    pub fn written_path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// Where the secret comes from; SQLite connections have none.
    pub fn secret_source(&self) -> &SecretSource {
        &self.secret_source
    }

    /// The SQLite database file: the workspace directory joined with `path`.
    pub fn sqlite_path(&self) -> Option<&Path> {
        self.file_path().filter(|_| self.engine == Engine::Sqlite)
    }

    /// The database file of a file engine (SQLite or DuckDB), resolved against the workspace.
    pub fn file_path(&self) -> Option<&Path> {
        self.file_path.as_deref()
    }

    /// Postgres host, or a socket directory. `None` for SQLite and DuckDB.
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// Postgres port, defaulting to 5432. `None` for SQLite and DuckDB.
    pub fn port(&self) -> Option<u16> {
        self.port
    }

    /// Postgres database name. `None` for SQLite.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// The SurrealDB namespace.
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// The level a SurrealDB `user` signs in at; `None` when anonymous.
    pub fn auth_level(&self) -> Option<AuthLevel> {
        self.auth_level
    }

    /// Postgres user name. `None` for SQLite.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// Postgres TLS mode. `None` for SQLite.
    pub fn tls(&self) -> Option<TlsMode> {
        self.tls
    }

    /// Extra root certificate: the workspace directory joined with `tls_ca`.
    pub fn tls_ca(&self) -> Option<&Path> {
        self.tls_ca.as_deref()
    }

    /// Client certificate chain: the workspace directory joined with `tls_cert`.
    pub fn tls_cert(&self) -> Option<&Path> {
        self.tls_cert.as_deref()
    }

    /// Client private key: the workspace directory joined with `tls_key`.
    pub fn tls_key(&self) -> Option<&Path> {
        self.tls_key.as_deref()
    }

    /// The parent's name on a derived child; `None` on a connection written in dbento.toml.
    pub fn parent(&self) -> Option<&str> {
        self.parent.as_deref()
    }

    /// The connection whose secret, keychain entries and hints this one uses: the parent on a
    /// derived child, else itself.
    pub fn secret_owner(&self) -> &str {
        self.parent.as_deref().unwrap_or(&self.name)
    }

    // The parent pointed at another database: everything else, secret source included, is shared.
    fn child(&self, database: &str) -> ConnectionConfig {
        ConnectionConfig {
            name: format!("{}/{database}", self.name),
            database: Some(database.to_owned()),
            databases: None,
            parent: Some(self.name.clone()),
            ..self.clone()
        }
    }

    /// The databases this parent exposes as children; `None` when it declares none.
    pub fn databases(&self) -> Option<&Databases> {
        self.databases.as_ref()
    }

    /// The SQL Server reader user that read-only work impersonates; `None` on other engines.
    pub fn read_only_user(&self) -> Option<&str> {
        self.read_only_user.as_deref()
    }

    /// How a read-only session on this connection is enforced, known without connecting.
    pub fn read_only_enforcement(&self) -> ReadOnlyEnforcement {
        // DynamoDB and S3 have no read-only session; only IAM, which Dbento cannot see,
        // enforces it. A libsql token's scope and what a MySQL server can hold a statement to
        // are likewise unknown until a session connects.
        if matches!(
            self.engine,
            Engine::Dynamodb | Engine::S3 | Engine::Libsql | Engine::Mysql
        ) || (self.engine == Engine::Mssql && self.read_only_user.is_none())
        {
            ReadOnlyEnforcement::BestEffort
        } else {
            ReadOnlyEnforcement::Database
        }
    }

    /// Postgres startup settings; empty for SQLite.
    pub fn settings(&self) -> &BTreeMap<String, String> {
        &self.settings
    }

    /// The MongoDB connection string as written (never holds a password).
    pub fn uri(&self) -> Option<&str> {
        self.uri.as_deref()
    }

    /// The libsql server's URL as written; `None` on other engines.
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    /// The DynamoDB or S3 region; `None` when it comes from the environment.
    pub fn region(&self) -> Option<&str> {
        self.region.as_deref()
    }

    /// The DynamoDB or S3 endpoint as written; `None` for the region's AWS endpoint.
    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    /// The DynamoDB or S3 access key id; `None` when credentials come from a profile or the chain.
    pub fn access_key_id(&self) -> Option<&str> {
        self.access_key_id.as_deref()
    }

    /// The DynamoDB or S3 AWS profile; `None` when the default credential chain applies.
    pub fn profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// Whether DynamoDB reads are strongly consistent; `false` when absent.
    pub fn consistent_read(&self) -> bool {
        self.consistent_read
    }

    /// The `ai` table: the login MCP sessions use and the columns the AI may not read. A
    /// derived child has its parent's.
    pub fn ai(&self) -> Option<&AiConfig> {
        self.ai.as_ref()
    }

    /// The SSH tunnel the server is reached through; `None` for a direct connection.
    pub fn ssh(&self) -> Option<&SshConfig> {
        self.ssh.as_ref()
    }

    /// The proxy the server is reached through; `None` for a direct connection. A derived
    /// child has its parent's.
    pub fn proxy(&self) -> Option<&ProxyConfig> {
        self.proxy.as_ref()
    }

    /// Whether S3 puts the bucket in the host name; `false` when absent, and only with `endpoint`.
    pub fn virtual_hosted(&self) -> bool {
        self.virtual_hosted
    }

    /// The S3 buckets to list instead of calling ListBuckets; `None` when absent.
    pub fn buckets(&self) -> Option<&[String]> {
        self.buckets.as_deref()
    }
}

// Everything a session depends on, in the form session_binding encodes. Built from one
// exhaustive destructuring so a new field fails to compile until it is classed bound or not.
#[derive(PartialEq, Serialize)]
struct SessionKey<'a> {
    b: u32,
    engine: &'static str,
    read_only: bool,
    statement_timeout_ns: Option<u64>,
    secret_source: SecretWire<'a>,
    file_path: Option<Vec<String>>,
    host: Option<&'a str>,
    port: Option<u16>,
    database: Option<&'a str>,
    user: Option<&'a str>,
    tls: Option<&'static str>,
    tls_ca: Option<Vec<String>>,
    tls_cert: Option<Vec<String>>,
    tls_key: Option<Vec<String>>,
    settings: &'a BTreeMap<String, String>,
    read_only_user: Option<&'a str>,
    uri: Option<&'a str>,
    namespace: Option<&'a str>,
    auth_level: Option<&'static str>,
    region: Option<&'a str>,
    endpoint: Option<&'a str>,
    access_key_id: Option<&'a str>,
    consistent_read: bool,
    // Absent without a tunnel, so every untunnelled binding stays byte for byte as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh: Option<SshWire<'a>>,
    // Skipped when false so every binding written before the key existed stays byte-identical.
    #[serde(skip_serializing_if = "is_false")]
    virtual_hosted: bool,
    // Absent without a profile, so every binding written before the key existed is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    profile: Option<&'a str>,
    // Absent on other engines, so their bindings stay byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
    // Absent without a proxy, so every unproxied binding stays byte-identical.
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy: Option<ProxyWire<'a>>,
}

#[derive(PartialEq, Serialize)]
struct ProxyWire<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    host: &'a str,
    port: u16,
    user: Option<&'a str>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(PartialEq, Serialize)]
struct SshWire<'a> {
    host: &'a str,
    port: Option<u16>,
    user: Option<&'a str>,
    auth: Option<&'static str>,
    identity_file: Option<&'a str>,
    keepalive: bool,
    // Absent when unwritten, so a binding without a route stays as it was.
    #[serde(skip_serializing_if = "Option::is_none")]
    jump: Option<Vec<String>>,
}

// Where the secret comes from, by kind and variable name only; never the secret.
#[derive(PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SecretWire<'a> {
    Keychain,
    None,
    Env(&'a str),
}

// Components, not text, so `/w/./a.db` and `/w/a.db` encode alike, as Path equality has them.
// A component that is not UTF-8 becomes `/` and its bytes in hex: no component holds a `/`
// and the root is `/` alone, so the encoding stays injective.
fn path_parts(path: Option<&PathBuf>) -> Option<Vec<String>> {
    path.map(|p| {
        p.components()
            .map(|c| {
                let part = c.as_os_str();
                part.to_str().map_or_else(
                    || {
                        let bytes = part.as_encoded_bytes();
                        bytes.iter().fold(String::from("/"), |mut hex, b| {
                            hex.push_str(&format!("{b:02x}"));
                            hex
                        })
                    },
                    str::to_owned,
                )
            })
            .collect()
    })
}

impl ConnectionConfig {
    fn session_key(&self) -> SessionKey<'_> {
        // Excluded: the name is the caller's key; colour, folder and the derived colour are
        // labels; mariadb is MySQL's driver and target; path resolves into file_path; parent
        // and databases and buckets describe listing, not where a statement runs; ai only shapes
        // MCP sessions, never the user's own.
        let ConnectionConfig {
            name: _,
            color: _,
            confirm_writes: _,
            transaction_mode: _,
            folder: _,
            effective_color: _,
            mariadb: _,
            path: _,
            parent: _,
            databases: _,
            buckets: _,
            ai: _,
            engine,
            read_only,
            statement_timeout,
            secret_source,
            file_path,
            host,
            port,
            database,
            user,
            tls,
            tls_ca,
            tls_cert,
            tls_key,
            settings,
            read_only_user,
            uri,
            url,
            namespace,
            auth_level,
            region,
            endpoint,
            access_key_id,
            profile,
            consistent_read,
            ssh,
            proxy,
            virtual_hosted,
        } = self;
        SessionKey {
            b: 1,
            engine: engine.name(),
            read_only: *read_only,
            statement_timeout_ns: statement_timeout
                .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)),
            secret_source: match secret_source {
                SecretSource::Keychain => SecretWire::Keychain,
                SecretSource::None => SecretWire::None,
                SecretSource::Env(var) => SecretWire::Env(var),
            },
            file_path: path_parts(file_path.as_ref()),
            host: host.as_deref(),
            port: *port,
            database: database.as_deref(),
            user: user.as_deref(),
            tls: tls.map(|t| match t {
                TlsMode::Verify => "verify",
                TlsMode::Off => "off",
            }),
            tls_ca: path_parts(tls_ca.as_ref()),
            tls_cert: path_parts(tls_cert.as_ref()),
            tls_key: path_parts(tls_key.as_ref()),
            settings,
            read_only_user: read_only_user.as_deref(),
            uri: uri.as_deref(),
            namespace: namespace.as_deref(),
            auth_level: auth_level.map(AuthLevel::name),
            region: region.as_deref(),
            endpoint: endpoint.as_deref(),
            access_key_id: access_key_id.as_deref(),
            consistent_read: *consistent_read,
            ssh: ssh.as_ref().map(|s| SshWire {
                host: &s.host,
                port: s.port,
                user: s.user.as_deref(),
                auth: s.auth.map(SshAuth::name),
                identity_file: s.identity_file.as_deref(),
                keepalive: s.keepalive,
                jump: s
                    .jump
                    .as_ref()
                    .map(|j| j.iter().map(JumpSpec::to_string).collect()),
            }),
            virtual_hosted: *virtual_hosted,
            profile: profile.as_deref(),
            url: url.as_deref(),
            proxy: proxy.as_ref().map(|p| ProxyWire {
                kind: p.kind.name(),
                host: &p.host,
                port: p.port,
                user: p.user.as_deref(),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
