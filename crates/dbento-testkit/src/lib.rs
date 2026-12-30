//! Test-only Postgres, MySQL and SQL Server harness: every `PgDb`, `MyDb` or `MsDb` is a fresh
//! database, on its own container or on the server a URL variable names. Never depends on
//! dbento-core.
#![warn(clippy::wildcard_enum_match_arm)]
// A harness that cannot start its server has nothing to report but the panic.
#![allow(clippy::expect_used)]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
};
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::bollard::query_parameters::{
    InspectContainerOptions, ListContainersOptions, ListNetworksOptions, ListVolumesOptions,
    RemoveContainerOptions,
};
use testcontainers_modules::testcontainers::bollard::{API_DEFAULT_VERSION, Docker};
use testcontainers_modules::testcontainers::{
    ContainerAsync, ContainerRequest, Image, ImageExt, core::Mount, runners::AsyncRunner,
};
use tokio_postgres::{Client, Config, NoTls, config::Host};

/// The connection [`PgDb::admin`] gives.
pub use tokio_postgres::Client as PgClient;

mod canary;
mod connect_proxy;
#[cfg(feature = "duckdb")]
mod duck;
#[cfg(feature = "dynamodb")]
mod dynamo;
#[cfg(feature = "libsql")]
mod libsql;
mod mcp_fence;
#[cfg(feature = "mongodb")]
mod mongo;
#[cfg(feature = "mongodb")]
mod mongo_net;
#[cfg(any(feature = "dynamodb", feature = "s3"))]
mod moto;
mod mssql;
mod my_proxy;
mod my_ways;
mod mysql;
mod planted_ssh;
pub mod potluck;
#[cfg(feature = "redis")]
mod redis;
#[cfg(feature = "s3")]
mod s3;
#[cfg(unix)]
mod signals;
#[cfg(unix)]
mod ssh_agent;
mod sshd;
mod sshd_kbd;
mod surreal;
#[cfg(feature = "redis")]
pub use self::redis::*;
pub use canary::{
    CANARY, CANARY_SECRET, CANARY_SECRET_VARS, CanaryField, canary_fields, canary_toml,
    closed_port, holds_canary, texts_under,
};
pub use connect_proxy::ConnectProxy;
#[cfg(feature = "duckdb")]
pub use duck::duckdb_file;
#[cfg(feature = "dynamodb")]
pub use dynamo::*;
#[cfg(feature = "libsql")]
pub use libsql::*;
pub use mcp_fence::unfence;
#[cfg(feature = "mongodb")]
pub use mongo::*;
#[cfg(feature = "mongodb")]
pub use mongo_net::*;
#[cfg(any(feature = "dynamodb", feature = "s3"))]
pub use moto::{DySource, MOTO_TAG, dy_source};
pub use mssql::*;
pub use my_proxy::*;
pub use my_ways::*;
pub use mysql::*;
pub use planted_ssh::PlantedSsh;
#[cfg(feature = "s3")]
pub use s3::*;
#[cfg(unix)]
pub use ssh_agent::{AgentItem, TestAgent, test_agent};
pub use sshd::*;
pub use sshd_kbd::*;
pub use surreal::*;

/// The environment variable the generated connection reads its password from.
pub const SECRET_VAR: &str = "DBENTO_SECRET_TEST_PG";

/// The gate image's tag.
pub const PG_TAG: &str = "17-alpine";

static NEXT_DB: AtomicU64 = AtomicU64::new(0);

/// A fresh database. One holding a container must be dropped inside a tokio runtime; one on
/// a shared server is dropped from that server when the handle drops.
pub struct PgDb {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
    // Roles made by `role`, dropped right after the database.
    roles: std::sync::Mutex<Vec<String>>,
    // Held so the container lives exactly as long as the database handle.
    _container: Option<ContainerAsync<Postgres>>,
}

impl PgDb {
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn user(&self) -> &str {
        &self.user
    }
    pub fn password(&self) -> &str {
        &self.password
    }
    pub fn database(&self) -> &str {
        &self.database
    }
    /// The engine's id of the container this database lives on, if it has one.
    pub fn container_id(&self) -> Option<&str> {
        self._container.as_ref().map(|c| c.id())
    }

    /// URL of the server's `postgres` database, not of this test database.
    pub fn server_url(&self) -> String {
        format!(
            "postgres://{}:{}@{}:{}/postgres",
            self.user, self.password, self.host, self.port
        )
    }

    /// `[connections.<name>]` for this database, with the secret read from `SECRET_VAR`
    /// and `extra` on its own line.
    pub fn connection_toml(&self, name: &str, extra: &str) -> String {
        format!(
            "[connections.{name}]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{SECRET_VAR}\" }}\n{extra}\n",
            self.host, self.port, self.database, self.user
        )
    }

    /// A plain connection to this database.
    pub async fn admin(&self) -> Client {
        connect_to(
            &self.host,
            self.port,
            &self.user,
            &self.password,
            &self.database,
        )
        .await
    }

    /// Creates role `<database>_<suffix>` with `attributes` (e.g. "LOGIN", "NOLOGIN") and this
    /// server's password, and returns its name; the role is dropped right after the database.
    pub async fn role(&self, suffix: &str, attributes: &str) -> String {
        let name = format!("{}_{suffix}", self.database);
        let password = self.password.replace('\'', "''");
        self.admin()
            .await
            .batch_execute(&format!(
                "CREATE ROLE \"{name}\" {attributes} PASSWORD '{password}'"
            ))
            .await
            .unwrap_or_else(|e| panic!("cannot create role {name}: {e}"));
        self.roles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(name.clone());
        name
    }

    /// The first cell of the first row, as text.
    pub async fn scalar(&self, sql: &str) -> Option<String> {
        let client = self.admin().await;
        let rows = client.simple_query(sql).await.expect("scalar query failed");
        rows.into_iter().find_map(|m| match m {
            tokio_postgres::SimpleQueryMessage::Row(r) => r.get(0).map(str::to_owned),
            tokio_postgres::SimpleQueryMessage::CommandComplete(_)
            | tokio_postgres::SimpleQueryMessage::RowDescription(_)
            | _ => None,
        })
    }
}

/// How long a test waits for its database to go. The wait blocks the test's own thread, where no
/// time limit of the test can end it.
const DROP_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

impl Drop for PgDb {
    // Removing a container removes its databases. On a shared server the drop runs on its own
    // thread and runtime, so joining it is safe inside a test's runtime; it never panics,
    // since a panic during an unwinding test would abort.
    fn drop(&mut self) {
        if self._container.is_some() {
            return;
        }
        let mut config = Config::new();
        config
            .host(&self.host)
            .port(self.port)
            .user(&self.user)
            .password(&self.password)
            .dbname("postgres")
            .connect_timeout(std::time::Duration::from_secs(10));
        let name = self.database.clone();
        let roles = std::mem::take(
            self.roles
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let dropped = std::thread::spawn(move || -> Result<(), String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            runtime.block_on(async {
                let (client, connection) =
                    config.connect(NoTls).await.map_err(|e| e.to_string())?;
                tokio::spawn(connection);
                let work = async {
                    // FORCE ends sessions only once it has the database's lock. A backend still
                    // starting holds that lock, and may itself wait for one of those sessions.
                    client
                        .batch_execute(&format!(
                            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                             WHERE datname = '{name}'"
                        ))
                        .await?;
                    client
                        .batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .await?;
                    for role in roles {
                        client
                            .batch_execute(&format!("DROP ROLE IF EXISTS \"{role}\""))
                            .await?;
                    }
                    Ok::<(), tokio_postgres::Error>(())
                };
                tokio::time::timeout(DROP_WAIT, work)
                    .await
                    .map_err(|_| format!("no answer within {} s", DROP_WAIT.as_secs()))?
                    .map_err(|e| e.to_string())
            })
        })
        .join();
        match dropped {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("dbento-testkit: cannot drop {}: {e}", self.database),
            Err(_) => eprintln!("dbento-testkit: dropping {} panicked", self.database),
        }
    }
}

async fn connect_to(host: &str, port: u16, user: &str, password: &str, database: &str) -> Client {
    let (client, connection) = Config::new()
        .host(host)
        .port(port)
        .user(user)
        .password(password)
        .dbname(database)
        .connect(NoTls)
        .await
        .unwrap_or_else(|e| panic!("cannot connect to {host}:{port}/{database}: {e}"));
    tokio::spawn(connection);
    client
}

/// `DBENTO_PG_URL` when set, otherwise a new container.
pub async fn pg_db() -> PgDb {
    match std::env::var("DBENTO_PG_URL") {
        Ok(url) if !url.is_empty() => pg_db_at(&url).await,
        _ => pg_container().await,
    }
}

/// The Postgres majors the matrix covers.
pub const MATRIX_VERSIONS: [u8; 5] = [14, 15, 16, 17, 18];

/// ("pg<NN>", url) for every DBENTO_PG_<NN>_URL that `env` gives a non-empty value, in version order.
pub fn matrix_urls(env: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    MATRIX_VERSIONS
        .iter()
        .filter_map(|v| {
            let url = env(&format!("DBENTO_PG_{v}_URL")).filter(|u| !u.is_empty())?;
            Some((format!("pg{v}"), url))
        })
        .collect()
}

/// A fresh database on each matrix server; with none set, one on `pg_db()` labelled "default".
pub async fn matrix() -> Vec<(String, PgDb)> {
    let urls = matrix_urls(|k| std::env::var(k).ok());
    if urls.is_empty() {
        return vec![("default".to_owned(), pg_db().await)];
    }
    let mut out = Vec::new();
    for (label, url) in urls {
        out.push((label, pg_db_at(&url).await));
    }
    out
}

/// A new empty folder under `base` for a spawned binary's DBENTO_STATE_DIR, kept after the
/// call so the child can use it; pass the test's CARGO_TARGET_TMPDIR so `cargo clean` removes it.
pub fn fresh_state_dir(base: &Path) -> PathBuf {
    std::fs::create_dir_all(base).expect("create the state folder base");
    tempfile::Builder::new()
        .prefix("state-")
        .tempdir_in(base)
        .expect("create a state folder")
        .keep()
}

/// Chinook's Postgres script after its `\c chinook;` line: tables and rows, no database commands.
pub fn chinook_pg_sql() -> &'static str {
    let full = include_str!("../../../datasets/chinook/Chinook_PostgreSql.sql");
    let (_, rest) = full
        .split_once("\\c chinook;")
        .expect("Chinook script has a \\c chinook; line");
    rest
}

/// Chinook's SQLite script, byte for byte.
pub fn chinook_sqlite_sql() -> &'static str {
    include_str!("../../../datasets/chinook/Chinook_Sqlite.sql")
}

/// A new `postgres:17-alpine` container with a fresh database on it.
pub async fn pg_container() -> PgDb {
    start(|| Postgres::default().into(), "127.0.0.1").await
}

/// A fresh CA and a server certificate it signed for the names `server_tls` was given.
pub(crate) struct ServerTls {
    issuer: Issuer<'static, KeyPair>,
    pub(crate) ca_pem: String,
    pub(crate) cert_pem: String,
    pub(crate) key_pem: String,
}

pub(crate) fn server_tls(names: &[&str]) -> ServerTls {
    let ca_key = KeyPair::generate().expect("CA key");
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).expect("CA certificate");
    let issuer = Issuer::new(ca_params, ca_key);
    let key = KeyPair::generate().expect("server key");
    let cert = CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>())
        .expect("server params")
        .signed_by(&key, &issuer)
        .expect("server certificate");
    ServerTls {
        issuer,
        ca_pem: ca_cert.pem(),
        cert_pem: cert.pem(),
        key_pem: key.serialize_pem(),
    }
}

/// The init script that installs the server certificate and turns `ssl` on. The entrypoint
/// sources *.sh as the postgres user after initdb, so the key gets the owner and mode the
/// server demands; the final server start then reads ssl = on.
fn tls_script(tls: &ServerTls) -> String {
    format!(
        "cat > \"$PGDATA/server.crt\" <<'EOF'\n{}EOF\ncat > \"$PGDATA/server.key\" <<'EOF'\n{}EOF\nchmod 600 \"$PGDATA/server.key\"\necho 'ssl = on' >> \"$PGDATA/postgresql.conf\"\n",
        tls.cert_pem, tls.key_pem
    )
}

/// A container with `ssl = on` and a server certificate for "localhost", signed by a fresh CA.
/// Returns the database (host "localhost") and the CA's PEM.
pub async fn pg_tls() -> (PgDb, String) {
    let tls = server_tls(&["localhost"]);
    let script = tls_script(&tls);
    let image = || {
        Postgres::default().with_copy_to(
            "/docker-entrypoint-initdb.d/tls.sh",
            script.as_bytes().to_vec(),
        )
    };
    (start(image, "localhost").await, tls.ca_pem)
}

/// The role `pg_client_cert` admits only with a client certificate.
pub const CERT_USER: &str = "certuser";

/// The CA behind `pg_client_cert` or `my_tls` and a client certificate it signed for [`CERT_USER`].
pub struct ClientCert {
    /// The CA's PEM, which signed the server and the client certificate.
    pub ca_pem: String,
    /// The client certificate's PEM, common name [`CERT_USER`].
    pub cert_pem: String,
    /// The client key as an unencrypted PKCS#8 PEM.
    pub key_pem: String,
    /// The same key as PKCS#8 DER, for a test that encrypts it.
    pub key_der: Vec<u8>,
}

/// Like [`pg_tls`], plus a login role [`CERT_USER`] that `pg_hba.conf` admits only over TLS
/// with a client certificate the same CA signed (`hostssl ... cert`). The `postgres` admin
/// keeps its password login, so the harness still makes the fresh database.
pub async fn pg_client_cert() -> (PgDb, ClientCert) {
    let tls = server_tls(&["localhost"]);
    let client = client_cert(&tls);
    // The cert line goes first, since the first matching pg_hba line decides.
    let script = format!(
        "{}cat > \"$PGDATA/root.crt\" <<'EOF'\n{}EOF\n\
         echo \"ssl_ca_file = 'root.crt'\" >> \"$PGDATA/postgresql.conf\"\n\
         {{ echo 'hostssl all {CERT_USER} all cert'; cat \"$PGDATA/pg_hba.conf\"; }} > /tmp/hba\n\
         cat /tmp/hba > \"$PGDATA/pg_hba.conf\"\n\
         psql -v ON_ERROR_STOP=1 --username \"$POSTGRES_USER\" -c 'CREATE ROLE {CERT_USER} LOGIN'\n",
        tls_script(&tls),
        tls.ca_pem
    );
    let image = || {
        Postgres::default().with_copy_to(
            "/docker-entrypoint-initdb.d/tls.sh",
            script.as_bytes().to_vec(),
        )
    };
    (start(image, "localhost").await, client)
}

/// An engine container on an [`SshNet`]'s network, as the bastion reaches it.
pub struct OnNetwork {
    /// The container's name, which is its DNS name on the network.
    pub alias: String,
    /// The container's id, for [`published_ips`].
    pub id: String,
    /// The CA that signed the server's certificate, when it serves TLS.
    pub ca_pem: Option<String>,
}

/// A server certificate for some names and a [`CERT_USER`] client certificate, one CA behind both.
pub struct NamedTls {
    /// The CA's PEM.
    pub ca_pem: String,
    /// The server certificate's PEM.
    pub cert_pem: String,
    /// The server key's PEM.
    pub key_pem: String,
    /// A client certificate the same CA signed.
    pub client: ClientCert,
}

/// A fresh CA, a server certificate naming `names` and a client certificate, all from it.
pub fn named_tls(names: &[&str]) -> NamedTls {
    let tls = server_tls(names);
    let client = client_cert(&tls);
    NamedTls {
        ca_pem: tls.ca_pem,
        cert_pem: tls.cert_pem,
        key_pem: tls.key_pem,
        client,
    }
}

/// A container name for `engine` unique to this process, usable as a DNS label.
pub(crate) fn network_alias(engine: &str) -> String {
    format!(
        "dbento-{engine}-{}-{}",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    )
}

/// A client certificate for [`CERT_USER`] that the CA behind `tls` signed.
pub(crate) fn client_cert(tls: &ServerTls) -> ClientCert {
    let key = KeyPair::generate().expect("client key");
    let mut params = CertificateParams::new(Vec::<String>::new()).expect("client params");
    params
        .distinguished_name
        .push(DnType::CommonName, CERT_USER);
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cert = params
        .signed_by(&key, &tls.issuer)
        .expect("client certificate");
    ClientCert {
        ca_pem: tls.ca_pem.clone(),
        cert_pem: cert.pem(),
        key_pem: key.serialize_pem(),
        key_der: key.serialize_der(),
    }
}

/// Starts the request `image` builds at tag 17-alpine and makes a fresh database reached
/// through `host`. A request is single-use, so each attempt builds its own.
async fn start(image: impl Fn() -> ContainerRequest<Postgres>, host: &str) -> PgDb {
    sweep_orphans().await;
    let container = retry_start(|_| {
        // Each attempt carries its own label, so a container left behind by a failed start
        // can be found and removed.
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let request = pg_request(image(), &attempt);
        async move {
            match request.start().await {
                Ok(container) => Ok(container),
                Err(e) => {
                    remove_labelled(&format!("{ATTEMPT_LABEL}={attempt}")).await;
                    Err(e.to_string())
                }
            }
        }
    })
    .await
    .unwrap_or_else(|e| panic!("{}", start_hint(&e)));
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("no mapped Postgres port");
    // The image's init server listens on no TCP socket, so a login over the mapped port
    // reaches only the final server.
    wait_ready(&container, "Postgres", || async move {
        let (client, connection) = Config::new()
            .host(host)
            .port(port)
            .user("postgres")
            .password("postgres")
            .dbname("postgres")
            .connect(NoTls)
            .await
            .map_err(|e| e.to_string())?;
        tokio::spawn(connection);
        client
            .simple_query("SELECT 1")
            .await
            .map(drop)
            .map_err(|e| e.to_string())
    })
    .await;
    let mut db = fresh_database(host, port, "postgres", "postgres").await;
    db._container = Some(container);
    db
}

/// The labelled `postgres:17-alpine` request one start attempt (named by `attempt`) sends.
fn pg_request(image: ContainerRequest<Postgres>, attempt: &str) -> ContainerRequest<Postgres> {
    image
        .with_tag(PG_TAG)
        // A tmpfs over the image's declared VOLUME keeps the runtime from creating an
        // anonymous volume, which outlives a run that is killed before drop.
        .with_mount(Mount::tmpfs_mount("/var/lib/postgresql/data"))
        .with_label("dbento.role", "test")
        .with_label("dbento.pid", std::process::id().to_string())
        .with_label(ATTEMPT_LABEL, attempt)
        // No log wait: journald's rate limit, shared by every container of the user, can drop
        // the ready line, so readiness is a login in `start` instead.
        .with_ready_conditions(Vec::new())
}

/// How many times a container start or a fixture seed is tried when it fails transiently.
const START_ATTEMPTS: u32 = 3;

/// The pause after the first transient failure; the n-th failure waits n times this.
const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);

const ATTEMPT_LABEL: &str = "dbento.attempt";

static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(0);

/// Whether `error` reads as a network blip rather than a real failure. Rootless podman picks a
/// host port at create time but binds it only at start, so another socket can take it (Docker
/// reports the same race as "port is already allocated"); a pull or a seed can lose its connection
/// mid-stream. Anything else must fail on the first attempt.
fn transient(error: &str) -> bool {
    const BLIPS: [&str; 8] = [
        "address already in use",
        "port is already allocated",
        "bytes remaining on stream",
        "connection reset",
        "connection refused",
        "connection aborted",
        "broken pipe",
        "unexpected eof",
    ];
    let error = error.to_lowercase();
    BLIPS.iter().any(|blip| error.contains(blip))
}

/// Runs `attempt` (numbered from 1) until it succeeds, fails for a non-[`transient`] reason, or
/// [`START_ATTEMPTS`] run out, returning the last result. Each retry is logged with its error.
async fn retry<T, F, Fut>(
    what: &str,
    backoff: std::time::Duration,
    mut attempt: F,
) -> Result<T, String>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let mut n = 1;
    loop {
        match attempt(n).await {
            Err(e) if n < START_ATTEMPTS && transient(&e) => {
                eprintln!(
                    "dbento-testkit: {what} attempt {n} of {START_ATTEMPTS} failed transiently, retrying: {e}"
                );
                tokio::time::sleep(backoff * n).await;
                n += 1;
            }
            done => return done,
        }
    }
}

/// How long a started container gets to answer its readiness probe.
const READY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// The bound on one readiness probe, so a probe that hangs cannot outlive the deadline.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs `probe` until it answers, judging readiness by the server itself rather than a log line,
/// which journald's rate limit can drop. Each attempt is bounded by [`PROBE_TIMEOUT`]; a container
/// that exits, or never answers within [`READY_TIMEOUT`], panics with its state and log tail.
async fn wait_ready<I, F, Fut>(container: &ContainerAsync<I>, what: &str, mut probe: F)
where
    I: Image,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    loop {
        let error = match tokio::time::timeout(PROBE_TIMEOUT, probe()).await {
            Ok(Ok(())) => return,
            Ok(Err(e)) => e,
            Err(_) => format!("the probe got no reply within {PROBE_TIMEOUT:?}"),
        };
        let running = container.is_running().await.unwrap_or(true);
        if !running || std::time::Instant::now() >= deadline {
            let state = if running { "running" } else { "exited" };
            let log = container.stdout_to_vec().await.unwrap_or_default();
            let log = String::from_utf8_lossy(&log);
            let tail: Vec<&str> = log.lines().rev().take(20).collect();
            let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            panic!(
                "the {what} test container never answered ({state}): {error}\n\
                 its last log lines:\n{tail}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// [`retry`] for a container start, where a fresh attempt also gets a fresh host port.
async fn retry_start<T, F, Fut>(attempt: F) -> Result<T, String>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    retry("start", RETRY_BACKOFF, attempt).await
}

/// Ids of test containers whose `dbento.pid` names a process for which `alive` is false.
/// Containers of another role, or without a numeric pid label, are never listed.
fn orphans(
    containers: impl IntoIterator<Item = (String, HashMap<String, String>)>,
    alive: impl Fn(u32) -> bool,
) -> Vec<String> {
    containers
        .into_iter()
        .filter(|(_, labels)| labels.get("dbento.role").map(String::as_str) == Some("test"))
        .filter_map(|(id, labels)| {
            let pid: u32 = labels.get("dbento.pid")?.parse().ok()?;
            (!alive(pid)).then_some(id)
        })
        .collect()
}

/// Once per process, removes the test containers of runs that died before their drop ran,
/// such as a killed suite. Only Linux can tell, from `/proc`; elsewhere nothing is swept.
/// Every start path passes through here first, so it also arms the signal cleanup.
async fn sweep_orphans() {
    static SWEPT: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    #[cfg(unix)]
    signals::arm();
    if !cfg!(target_os = "linux") {
        return;
    }
    SWEPT
        .get_or_init(|| async {
            let alive = |pid: u32| std::path::Path::new(&format!("/proc/{pid}")).exists();
            for id in orphans(labelled("dbento.role=test").await, alive) {
                remove(&id).await;
            }
            // Their containers went above, which frees the networks to be removed.
            remove_networks(alive).await;
        })
        .await;
}

/// Removes, concurrently, the sshd fixture networks whose pid `alive` calls dead. Networks carry
/// no labels, so the fixture's names carry the pid instead. Failures are reported, never raised.
async fn remove_networks(alive: impl Fn(u32) -> bool) {
    let Ok(docker) = engine() else { return };
    let names = docker
        .list_networks(None::<ListNetworksOptions>)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|n| n.name);
    let doomed = orphan_networks(names, alive);
    let docker = &docker;
    futures_util::future::join_all(doomed.iter().map(|name| async move {
        if let Err(e) = docker.remove_network(name).await {
            eprintln!("dbento-testkit: cannot remove network {name}: {e}");
        }
    }))
    .await;
}

/// Names of sshd fixture networks (`dbento-ssh-<pid>-<n>`) whose pid `alive` calls dead.
fn orphan_networks(
    names: impl IntoIterator<Item = String>,
    alive: impl Fn(u32) -> bool,
) -> Vec<String> {
    names
        .into_iter()
        .filter(|name| {
            let Some((pid, n)) = name
                .strip_prefix("dbento-ssh-")
                .and_then(|rest| rest.split_once('-'))
            else {
                return false;
            };
            let numbered = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
            numbered && pid.parse().is_ok_and(|pid| !alive(pid))
        })
        .collect()
}

/// Every container, running or not, carrying `label` (`key=value`), with its labels. Empty
/// when the runtime cannot be reached; the start that follows reports that.
async fn labelled(label: &str) -> Vec<(String, HashMap<String, String>)> {
    let Ok(docker) = engine() else {
        return Vec::new();
    };
    let options = ListContainersOptions {
        all: true,
        filters: Some(HashMap::from([(
            "label".to_owned(),
            vec![label.to_owned()],
        )])),
        ..Default::default()
    };
    docker
        .list_containers(Some(options))
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|c| Some((c.id?, c.labels.unwrap_or_default())))
        .collect()
}

/// Force-removes every container carrying `label`; failures are reported, never raised.
async fn remove_labelled(label: &str) {
    for (id, _) in labelled(label).await {
        remove(&id).await;
    }
}

async fn remove(id: &str) {
    let Ok(docker) = engine() else {
        return;
    };
    let options = RemoveContainerOptions {
        force: true,
        v: true,
        ..Default::default()
    };
    if let Err(e) = docker.remove_container(id, Some(options)).await {
        eprintln!("dbento-testkit: cannot remove container {id}: {e}");
    }
}

/// The engine address testcontainers 0.27 connects to, in its order: `DOCKER_HOST`, then the
/// first Docker socket that exists, then Docker's default. Its `~/.testcontainers.properties`
/// lookup sits behind the `properties-config` feature, which this workspace leaves off.
fn docker_host(env: impl Fn(&str) -> Option<String>, exists: impl Fn(&str) -> bool) -> String {
    if let Some(host) = env("DOCKER_HOST") {
        return host;
    }
    let runtime = env("XDG_RUNTIME_DIR").map(|dir| format!("{dir}/.docker/run/docker.sock"));
    let home = env("HOME");
    let home_run = home
        .as_ref()
        .map(|h| format!("{h}/.docker/run/docker.sock"));
    let desktop = home
        .as_ref()
        .map(|h| format!("{h}/.docker/desktop/docker.sock"));
    [
        Some("/var/run/docker.sock".to_owned()),
        runtime,
        home_run,
        desktop,
    ]
    .into_iter()
    .flatten()
    .find(|path| exists(path))
    .map_or_else(
        || "unix:///var/run/docker.sock".to_owned(),
        |p| format!("unix://{p}"),
    )
}

/// A client for the engine that testcontainers starts the containers on, Docker or podman,
/// through the Docker-compatible API both expose.
fn engine() -> Result<Docker, String> {
    let host = docker_host(
        |key| std::env::var(key).ok(),
        |path| std::path::Path::new(path).exists(),
    );
    if host.starts_with("unix://") {
        return unix_socket(&host);
    }
    Docker::connect_with_http(&host, 120, API_DEFAULT_VERSION)
        .map_err(|e| format!("cannot reach the container engine at {host}: {e}"))
}

#[cfg(unix)]
fn unix_socket(host: &str) -> Result<Docker, String> {
    Docker::connect_with_unix(host, 120, API_DEFAULT_VERSION)
        .map_err(|e| format!("cannot reach the container engine at {host}: {e}"))
}

/// bollard has Unix sockets only on Unix, so elsewhere a unix:// host is refused by name.
#[cfg(not(unix))]
fn unix_socket(host: &str) -> Result<Docker, String> {
    Err(format!(
        "cannot reach the container engine at {host}: Unix sockets need a Unix host"
    ))
}

/// The names of every volume on the engine testcontainers uses.
pub async fn volumes() -> Result<BTreeSet<String>, String> {
    let listed = engine()?
        .list_volumes(None::<ListVolumesOptions>)
        .await
        .map_err(|e| format!("cannot list volumes: {e}"))?;
    Ok(listed
        .volumes
        .unwrap_or_default()
        .into_iter()
        .map(|v| v.name)
        .collect())
}

/// One mount of a container, as the engine reports it.
#[derive(Debug, Clone)]
pub struct ContainerMount {
    /// `volume`, `bind`, `tmpfs` and so on.
    pub kind: String,
    /// The volume's name, for a mount of kind `volume`.
    pub name: Option<String>,
    pub destination: Option<String>,
}

/// The mounts of the container with id `container`, from the engine's inspect.
pub async fn mounts(container: &str) -> Result<Vec<ContainerMount>, String> {
    let inspected = engine()?
        .inspect_container(container, None::<InspectContainerOptions>)
        .await
        .map_err(|e| format!("cannot inspect container {container}: {e}"))?;
    Ok(inspected
        .mounts
        .unwrap_or_default()
        .into_iter()
        .map(|m| ContainerMount {
            kind: m.typ.map(|t| t.to_string()).unwrap_or_default(),
            name: m.name,
            destination: m.destination,
        })
        .collect())
}

/// A fresh database on the server at `url`, dropped when the handle drops.
pub async fn pg_db_at(url: &str) -> PgDb {
    let (host, port, user, password) = server_of(url);
    fresh_database(&host, port, &user, &password).await
}

/// Host, port, user and password from a server URL.
fn server_of(url: &str) -> (String, u16, String, String) {
    let config = Config::from_str(url).unwrap_or_else(|e| panic!("bad DBENTO_PG_URL: {e}"));
    let host = match config.get_hosts().first() {
        Some(Host::Tcp(h)) => h.clone(),
        other => panic!("DBENTO_PG_URL needs a TCP host, got {other:?}"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let user = config.get_user().unwrap_or("postgres").to_owned();
    let password = config
        .get_password()
        .map(|p| String::from_utf8(p.to_vec()).expect("password is not UTF-8"))
        .unwrap_or_default();
    (host, port, user, password)
}

/// Drops test databases on the server at `url` left by runs that are gone: the pid in the
/// name is not this process and not alive, and no session uses the database. Errors are
/// ignored. Linux only, since liveness is read from /proc; elsewhere it does nothing.
pub async fn sweep_stale(url: &str) {
    let (host, port, user, password) = server_of(url);
    sweep(&host, port, &user, &password).await;
}

#[cfg(not(target_os = "linux"))]
async fn sweep(_host: &str, _port: u16, _user: &str, _password: &str) {}

#[cfg(target_os = "linux")]
async fn sweep(host: &str, port: u16, user: &str, password: &str) {
    let connected = Config::new()
        .host(host)
        .port(port)
        .user(user)
        .password(password)
        .dbname("postgres")
        .connect_timeout(std::time::Duration::from_secs(10))
        .connect(NoTls)
        .await;
    let Ok((client, connection)) = connected else {
        return;
    };
    tokio::spawn(connection);
    let Ok(rows) = client
        .query(
            "SELECT datname::text FROM pg_database WHERE datname LIKE 'dbento\\_t\\_%' \
             AND datname NOT IN \
             (SELECT datname FROM pg_stat_activity WHERE datname IS NOT NULL)",
            &[],
        )
        .await
    else {
        return;
    };
    for row in rows {
        let name: String = row.get(0);
        let pid = name
            .strip_prefix("dbento_t_")
            .and_then(|rest| rest.split('_').next())
            .and_then(|pid| pid.parse::<u32>().ok());
        let Some(pid) = pid else { continue };
        if pid == std::process::id() || std::path::Path::new(&format!("/proc/{pid}")).exists() {
            continue;
        }
        // No FORCE: a session that connected since the listing makes the drop fail, and the
        // database survives.
        let quoted = name.replace('"', "\"\"");
        let _ = client
            .batch_execute(&format!("DROP DATABASE IF EXISTS \"{quoted}\""))
            .await;
    }
}

/// Servers already swept by this process, so each is swept once, before its first database.
static SWEPT: std::sync::Mutex<Vec<(String, u16)>> = std::sync::Mutex::new(Vec::new());

async fn fresh_database(host: &str, port: u16, user: &str, password: &str) -> PgDb {
    let first_here = {
        let mut swept = SWEPT.lock().unwrap_or_else(|e| e.into_inner());
        let key = (host.to_owned(), port);
        let first = !swept.contains(&key);
        if first {
            swept.push(key);
        }
        first
    };
    if first_here {
        sweep(host, port, user, password).await;
    }
    let name = format!(
        "dbento_t_{}_{}",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    );
    let admin = connect_to(host, port, user, password, "postgres").await;
    // Two calls: neither statement may run inside a multi-statement query's implicit transaction.
    admin
        .batch_execute(&format!("DROP DATABASE IF EXISTS {name}"))
        .await
        .expect("drop database");
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .await
        .expect("create database");
    PgDb {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        password: password.to_owned(),
        database: name,
        roles: Default::default(),
        _container: None,
    }
}

/// The panic text when a container cannot start.
pub fn start_hint(error: &str) -> String {
    format!(
        "cannot start the Postgres test container: {error}\n\
         Rootless podman: set DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock\n\
         Or skip containers and point DBENTO_PG_URL at a running server."
    )
}

/// A connection that LISTENs on one channel and keeps every payload it hears.
pub struct Listener {
    _client: Client,
    payloads: tokio::sync::mpsc::UnboundedReceiver<Result<String, String>>,
}

impl PgDb {
    /// Starts listening on `channel`, an identifier, before returning.
    pub async fn listen(&self, channel: &str) -> Listener {
        let (client, mut connection) = Config::new()
            .host(&self.host)
            .port(self.port)
            .user(&self.user)
            .password(&self.password)
            .dbname(&self.database)
            .connect(NoTls)
            .await
            .unwrap_or_else(|e| panic!("cannot connect the listener: {e}"));
        let (tx, payloads) = tokio::sync::mpsc::unbounded_channel();
        // Notifications surface only through poll_message, so the task drives that stream
        // instead of awaiting the connection future.
        tokio::spawn(async move {
            let mut messages = futures_util::stream::poll_fn(move |cx| connection.poll_message(cx));
            // The connection ends only when the Listener drops or the backend dies; the
            // last message tells received() which, so a dead listener cannot read as silence.
            let end = loop {
                match futures_util::StreamExt::next(&mut messages).await {
                    Some(Ok(tokio_postgres::AsyncMessage::Notification(n))) => {
                        let _ = tx.send(Ok(n.payload().to_owned()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break e.to_string(),
                    None => break "closed by the server".to_owned(),
                }
            };
            let _ = tx.send(Err(end));
        });
        client
            .batch_execute(&format!("LISTEN {channel}"))
            .await
            .expect("LISTEN failed");
        Listener {
            _client: client,
            payloads,
        }
    }
}

impl Listener {
    /// Every payload heard so far, after waiting `wait` for stragglers.
    /// Panics if the listening connection has died, since it may have missed a notification.
    pub async fn received(&mut self, wait: std::time::Duration) -> Vec<String> {
        use tokio::sync::mpsc::error::TryRecvError;
        tokio::time::sleep(wait).await;
        let mut out = Vec::new();
        loop {
            match self.payloads.try_recv() {
                Ok(Ok(p)) => out.push(p),
                Ok(Err(e)) => panic!("the listener connection died: {e}"),
                Err(TryRecvError::Empty) => return out,
                Err(TryRecvError::Disconnected) => {
                    panic!("the listener connection task ended without a reason")
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The non-comment lines of images.txt, as a sorted set.
    fn listed_images() -> std::collections::BTreeSet<String> {
        include_str!("../images.txt")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn every_listed_image_is_fully_qualified_on_docker_hub() {
        let listed = listed_images();
        assert!(!listed.is_empty(), "images.txt lists no image");
        for image in &listed {
            assert!(image.starts_with("docker.io/"), "{image}");
            assert_eq!(image.matches('/').count(), 2, "{image}");
            assert!(
                image.rsplit_once(':').is_some_and(|(_, t)| !t.is_empty()),
                "{image}"
            );
        }
    }

    #[test]
    fn the_sshd_base_is_listed() {
        assert!(
            listed_images().contains(SSHD_BASE),
            "{SSHD_BASE} missing from images.txt"
        );
    }

    #[cfg(all(feature = "mongodb", feature = "redis", feature = "dynamodb"))]
    #[test]
    fn images_txt_matches_the_testkit_tags() {
        let expected: std::collections::BTreeSet<String> = [
            format!("docker.io/library/postgres:{PG_TAG}"),
            format!("docker.io/library/mysql:{MYSQL_TAG}"),
            format!("docker.io/library/mariadb:{MARIADB_TAG}"),
            format!("docker.io/library/mongo:{MONGO_TAG}"),
            format!("docker.io/valkey/valkey:{VALKEY_TAG}"),
            format!("docker.io/motoserver/moto:{MOTO_TAG}"),
            format!("docker.io/surrealdb/surrealdb:{SURREAL_TAG}"),
            format!("docker.io/surrealdb/surrealdb:{SURREAL_OLD_TAG}"),
            format!("docker.io/surrealdb/surrealdb:{SURREAL_BETA_TAG}"),
            SSHD_BASE.to_owned(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            listed_images(),
            expected,
            "images.txt drifted from the testkit tags"
        );
    }

    #[test]
    fn network_aliases_are_distinct_dns_labels() {
        let (a, b) = (network_alias("mysql"), network_alias("mysql"));
        assert_ne!(a, b);
        for alias in [&a, &b] {
            assert!(
                alias.len() <= 63 && alias.starts_with("dbento-mysql-"),
                "{alias}"
            );
            assert!(
                alias
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "{alias}"
            );
        }
    }

    const TAKEN: &str = "Docker responded with status code 500: rootlessport listen tcp :34037: bind: address already in use";

    #[test]
    fn a_postgres_start_waits_on_no_log_line() {
        let tls =
            || Postgres::default().with_copy_to("/docker-entrypoint-initdb.d/tls.sh", Vec::new());
        for request in [
            pg_request(Postgres::default().into(), "plain"),
            pg_request(tls(), "tls"),
        ] {
            assert!(
                request.ready_conditions().is_empty(),
                "a Postgres start must not wait on a log line journald can drop: {:?}",
                request.ready_conditions()
            );
        }
    }

    #[tokio::test]
    async fn a_taken_host_port_is_retried_with_a_fresh_attempt() {
        let mut seen = Vec::new();
        let r = retry_start(|n| {
            seen.push(n);
            async move { if n == 1 { Err(TAKEN.to_owned()) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r, Ok(2));
        assert_eq!(seen, vec![1, 2]);
    }

    #[tokio::test]
    async fn another_start_error_is_not_retried() {
        let mut calls = 0;
        let r: Result<(), String> = retry_start(|_| {
            calls += 1;
            async { Err("SocketNotFoundError".to_owned()) }
        })
        .await;
        assert_eq!(r, Err("SocketNotFoundError".to_owned()));
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn a_port_that_stays_taken_gives_up_after_the_last_attempt() {
        let mut calls = 0;
        let r: Result<(), String> = retry_start(|_| {
            calls += 1;
            async { Err(TAKEN.to_owned()) }
        })
        .await;
        assert_eq!(r, Err(TAKEN.to_owned()));
        assert_eq!(calls, START_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_truncated_image_pull_is_retried() {
        let pull =
            "failed to pull the image 'postgres:17-alpine', error: bytes remaining on stream";
        let mut calls = 0;
        let r = retry_start(|n| {
            calls += 1;
            async move { if n == 1 { Err(pull.to_owned()) } else { Ok(n) } }
        })
        .await;
        assert_eq!(r, Ok(2));
        assert_eq!(calls, 2);
    }

    #[test]
    fn network_blips_are_transient_and_real_failures_are_not() {
        for blip in [
            "bind: address already in use",
            "Bind for 0.0.0.0:32867 failed: port is already allocated",
            "error: bytes remaining on stream",
            "Connection reset by peer (os error 104)",
            "Connection refused (os error 111)",
            "Broken pipe (os error 32)",
            "connection aborted",
            "unexpected EOF",
        ] {
            assert!(transient(blip), "{blip}");
        }
        for real in [
            "SocketNotFoundError",
            "manifest unknown",
            "HTTP/1.1 400 Bad Request\n{\"error\":\"parse error\"}",
            "assertion failed",
        ] {
            assert!(!transient(real), "{real}");
        }
    }

    #[tokio::test]
    async fn a_transient_seed_error_is_retried_after_a_growing_backoff() {
        let backoff = std::time::Duration::from_millis(20);
        let began = std::time::Instant::now();
        let mut calls = 0;
        let r: Result<(), String> = retry("seed", backoff, |_| {
            calls += 1;
            async { Err("Connection reset by peer (os error 104)".to_owned()) }
        })
        .await;
        assert_eq!(calls, START_ATTEMPTS);
        assert!(r.unwrap_err().contains("reset by peer"));
        // One backoff after the first attempt, two after the second.
        assert!(began.elapsed() >= backoff * 3, "{:?}", began.elapsed());
    }

    #[tokio::test]
    async fn a_real_seed_error_fails_on_the_first_attempt() {
        let mut calls = 0;
        let r: Result<(), String> = retry("seed", std::time::Duration::ZERO, |_| {
            calls += 1;
            async { Err("HTTP/1.1 400 Bad Request".to_owned()) }
        })
        .await;
        assert_eq!(r, Err("HTTP/1.1 400 Bad Request".to_owned()));
        assert_eq!(calls, 1);
    }

    // The engine is resolved the way testcontainers 0.27 resolves it, so these mirror its order.
    fn host_of(env: &[(&str, &str)], sockets: &[&str]) -> String {
        docker_host(
            |key| {
                env.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            },
            |path| sockets.contains(&path),
        )
    }

    #[test]
    fn docker_host_wins_over_every_socket() {
        let env = [("DOCKER_HOST", "unix:///run/user/1000/podman/podman.sock")];
        assert_eq!(
            host_of(&env, &["/var/run/docker.sock"]),
            "unix:///run/user/1000/podman/podman.sock"
        );
        assert_eq!(
            host_of(&[("DOCKER_HOST", "tcp://10.0.0.1:2375")], &[]),
            "tcp://10.0.0.1:2375"
        );
    }

    #[test]
    fn without_docker_host_the_system_docker_socket_is_used() {
        // A GitHub ubuntu runner: no DOCKER_HOST, the Docker daemon on its default socket.
        assert_eq!(
            host_of(&[("HOME", "/home/runner")], &["/var/run/docker.sock"]),
            "unix:///var/run/docker.sock"
        );
    }

    #[test]
    fn rootless_docker_sockets_are_probed_in_order() {
        let env = [("XDG_RUNTIME_DIR", "/run/user/7"), ("HOME", "/home/u")];
        let all = [
            "/run/user/7/.docker/run/docker.sock",
            "/home/u/.docker/run/docker.sock",
            "/home/u/.docker/desktop/docker.sock",
        ];
        assert_eq!(
            host_of(&env, &all),
            "unix:///run/user/7/.docker/run/docker.sock"
        );
        assert_eq!(
            host_of(&env, &all[1..]),
            "unix:///home/u/.docker/run/docker.sock"
        );
        assert_eq!(
            host_of(&env, &all[2..]),
            "unix:///home/u/.docker/desktop/docker.sock"
        );
    }

    #[test]
    fn with_no_socket_found_the_default_is_returned() {
        assert_eq!(host_of(&[], &[]), "unix:///var/run/docker.sock");
    }

    fn labels(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn only_test_containers_of_exited_processes_are_orphans() {
        let containers = vec![
            (
                "dead".to_owned(),
                labels(&[("dbento.role", "test"), ("dbento.pid", "11")]),
            ),
            (
                "live".to_owned(),
                labels(&[("dbento.role", "test"), ("dbento.pid", "22")]),
            ),
            (
                "matrix".to_owned(),
                labels(&[("dbento.role", "matrix"), ("dbento.pid", "11")]),
            ),
            ("nopid".to_owned(), labels(&[("dbento.role", "test")])),
            (
                "badpid".to_owned(),
                labels(&[("dbento.role", "test"), ("dbento.pid", "x")]),
            ),
        ];
        assert_eq!(
            orphans(containers, |pid| pid == 22),
            vec!["dead".to_owned()]
        );
    }

    #[test]
    fn only_ssh_networks_of_exited_processes_are_orphans() {
        let names = [
            "dbento-ssh-11-0",
            "dbento-ssh-11-7",
            "dbento-ssh-22-0",
            "dbento-ssh-x-0",
            "dbento-ssh-11",
            "podman",
            "other-ssh-11-0",
        ]
        .map(str::to_owned);
        assert_eq!(
            orphan_networks(names, |pid| pid == 22),
            vec!["dbento-ssh-11-0".to_owned(), "dbento-ssh-11-7".to_owned()]
        );
    }

    /// Creates a stopped Postgres container carrying `label` on the engine the cleanup uses,
    /// pulling the image first when the engine lacks it, as a fresh Docker runner does.
    async fn create_labelled(label: &str) {
        use futures_util::TryStreamExt;
        use testcontainers_modules::testcontainers::bollard::models::ContainerCreateBody;
        use testcontainers_modules::testcontainers::bollard::query_parameters::CreateImageOptionsBuilder;

        const IMAGE: &str = "docker.io/library/postgres:17-alpine";
        let docker = engine().expect("reaching the container engine");
        if docker.inspect_image(IMAGE).await.is_err() {
            let pull = CreateImageOptionsBuilder::new().from_image(IMAGE).build();
            docker
                .create_image(Some(pull), None, None)
                .try_collect::<Vec<_>>()
                .await
                .expect("pulling the test image");
        }
        // The role and pid labels let the orphan sweep reclaim it if this test dies mid-way.
        let (key, value) = label.split_once('=').expect("label is key=value");
        let labels = HashMap::from([
            ("dbento.role".to_owned(), "test".to_owned()),
            ("dbento.pid".to_owned(), std::process::id().to_string()),
            (key.to_owned(), value.to_owned()),
        ]);
        let body = ContainerCreateBody {
            image: Some(IMAGE.to_owned()),
            labels: Some(labels),
            ..Default::default()
        };
        docker
            .create_container(None, body)
            .await
            .expect("creating the labelled container");
    }

    #[tokio::test]
    async fn the_container_of_a_failed_attempt_is_removed_by_its_label() {
        let label = format!("{ATTEMPT_LABEL}=unit-{}", std::process::id());
        create_labelled(&label).await;
        assert_eq!(labelled(&label).await.len(), 1);
        remove_labelled(&label).await;
        assert!(labelled(&label).await.is_empty());
    }
}
