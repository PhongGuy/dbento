//! SQL Server harness: every `MsDb` is a fresh database, on its own container or on the server
//! `DBENTO_MSSQL_URL` names. A container runs only once `DBENTO_MSSQL_ACCEPT_EULA=Y` accepts
//! Microsoft's licence; a CI run without that variable skips them, see `skip_without_mssql!`.
//! Mirrors the MySQL harness beside it.

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use testcontainers_modules::mssql_server::MssqlServer;
use testcontainers_modules::testcontainers::{
    ContainerAsync, ContainerRequest, ImageExt, core::Mount, runners::AsyncRunner,
};
use tiberius::{AuthMethod, Client, ColumnData, Config, EncryptionLevel};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use super::sshd::loopback_only;
use super::{
    ATTEMPT_LABEL, NEXT_ATTEMPT, NEXT_DB, OnNetwork, ServerTls, engine, network_alias,
    remove_labelled, retry_start, server_tls, sweep_orphans,
};

/// The environment variable the generated connection reads its password from.
pub const MS_SECRET_VAR: &str = "DBENTO_SECRET_TEST_MS";

/// The gate image's tag: SQL Server 2022 CU27 (16.0.4295.3).
pub const MSSQL_TAG: &str = "2022-CU27-ubuntu-22.04";

/// The test-only `sa` password of every container.
pub const MS_SA_PASSWORD: &str = "DbentoPass2022";

const URL_VAR: &str = "DBENTO_MSSQL_URL";
const EULA_VAR: &str = "DBENTO_MSSQL_ACCEPT_EULA";
const URL_FORM: &str = "mssql://user:password@host:port";
const STOCK_CERT_VAR: &str = "DBENTO_MSSQL_STOCK_CERT";

/// Where the SQL Server tests get their server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MsSource {
    /// A running server at this URL.
    Url(String),
    /// A container of the gate image, the licence accepted.
    Container,
}

/// A non-empty `DBENTO_MSSQL_URL` wins; else `DBENTO_MSSQL_ACCEPT_EULA` exactly "Y" means a
/// container; else an error naming both variables.
pub fn ms_source(env: impl Fn(&str) -> Option<String>) -> Result<MsSource, String> {
    if let Some(url) = env(URL_VAR).filter(|u| !u.is_empty()) {
        return Ok(MsSource::Url(url));
    }
    if env(EULA_VAR).as_deref() == Some("Y") {
        return Ok(MsSource::Container);
    }
    Err(format!(
        "the SQL Server tests need a server: set {URL_VAR} to a running server \
         ({URL_FORM}), or set {EULA_VAR}=Y to accept Microsoft's SQL Server licence and run \
         the {MSSQL_TAG} container"
    ))
}

/// Whether the server the tests reach presents SQL Server's stock certificate: the harness
/// container always does, and a `DBENTO_MSSQL_URL` server only when `DBENTO_MSSQL_STOCK_CERT`
/// is exactly "1".
pub fn ms_stock_cert(env: impl Fn(&str) -> Option<String>) -> bool {
    let url_server = matches!(ms_source(&env), Ok(MsSource::Url(_)));
    !url_server || env(STOCK_CERT_VAR).as_deref() == Some("1")
}

/// Whether a server-backed test skips: only in a CI run with the licence variable unset. Every
/// other combination runs or fails loudly. Like the Makefile, a `ci` that spells false or is
/// blank is no CI run.
pub fn ms_skips(ci: Option<&str>, eula: Option<&str>) -> bool {
    const FALSE: [&str; 5] = ["false", "False", "FALSE", "0", "no"];
    let in_ci = ci.is_some_and(|c| c.split_whitespace().any(|w| !FALSE.contains(&w)));
    in_ci && eula.is_none()
}

/// Why server-backed tests skip under `env`, or `None` when they run or must fail. A server
/// named by URL needs no licence from this run, so it keeps them running.
pub fn ms_skip_reason(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let skips = ms_skips(env("CI").as_deref(), env(EULA_VAR).as_deref());
    (skips && ms_source(&env).is_err()).then(|| {
        format!(
            "CI is set and {EULA_VAR} is not; Microsoft's SQL Server licence is only accepted \
             by hand, so CI runs no SQL Server"
        )
    })
}

/// Reports a skip for the current test and returns true when [`ms_skip_reason`] gives one.
pub fn ms_skipped() -> bool {
    let Some(why) = ms_skip_reason(|k| std::env::var(k).ok()) else {
        return false;
    };
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("a test");
    // The real stderr, as libtest hides eprintln! for a passing test; one write, because
    // writeln! makes several and parallel tests would splice their lines together.
    let line = format!("dbento-testkit: SKIPPED {test}: {why}\n");
    let _ = std::io::stderr().write_all(line.as_bytes());
    true
}

/// The first line of a test that needs a SQL Server: returns from it when [`ms_skipped`] does.
/// A test without it panics at [`mssql_db`] in that case, so a missed line fails, never passes.
/// It sits in each test because libtest has no run-time skip, and exiting the process from
/// [`mssql_db`] would discard the failures of every other test in the binary.
#[macro_export]
macro_rules! skip_without_mssql {
    () => {
        if $crate::ms_skipped() {
            return;
        }
    };
}

/// Host, port, user and password of `mssql://user:password@host:port[/...]`, taken literally
/// (no percent-decoding).
pub fn ms_url(url: &str) -> Result<(String, u16, String, String), String> {
    let bad = || format!("bad SQL Server test URL: expected {URL_FORM}");
    let rest = url.strip_prefix("mssql://").ok_or_else(bad)?;
    let (login, server) = rest.rsplit_once('@').ok_or_else(bad)?;
    let (user, password) = login.split_once(':').ok_or_else(bad)?;
    let server = server.split('/').next().unwrap_or_default();
    let (host, port) = server.rsplit_once(':').ok_or_else(bad)?;
    let port = port.parse::<u16>().map_err(|_| bad())?;
    if user.is_empty() || host.is_empty() {
        return Err(bad());
    }
    Ok((host.to_owned(), port, user.to_owned(), password.to_owned()))
}

/// A fresh database. One holding a container must be dropped inside a tokio runtime; one on
/// a URL server is dropped from that server when the handle drops.
pub struct MsDb {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
    // Declared before the permit, so the container is gone before another may start.
    container: Option<ContainerAsync<MssqlServer>>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl MsDb {
    /// The server's host.
    pub fn host(&self) -> &str {
        &self.host
    }
    /// The server's TCP port.
    pub fn port(&self) -> u16 {
        self.port
    }
    /// The login user.
    pub fn user(&self) -> &str {
        &self.user
    }
    /// The login password.
    pub fn password(&self) -> &str {
        &self.password
    }
    /// This test database's name, `dbento_t_<pid>_<n>`.
    pub fn database(&self) -> &str {
        &self.database
    }

    /// `[connections.<name>]` with engine "mssql", host, port, database, user,
    /// `secret = { env = MS_SECRET_VAR }`, then `extra` on its own line.
    pub fn connection_toml(&self, name: &str, extra: &str) -> String {
        format!(
            "[connections.{name}]\nengine = \"mssql\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\nsecret = {{ env = \"{MS_SECRET_VAR}\" }}\n{extra}\n",
            self.host, self.port, self.database, self.user
        )
    }

    /// A client on this database: encryption required, the certificate trusted, no command
    /// timeout.
    pub async fn client(&self) -> Client<Compat<TcpStream>> {
        connect(self.config(&self.database)).await
    }

    /// The first cell of the first row as text; `None` for no row or NULL. Panics on a type
    /// other than the string, integer and bit types.
    pub async fn scalar(&self, sql: &str) -> Option<String> {
        scalar_on(&mut self.client().await, sql).await
    }

    /// [`MsDb::scalar`] as `user` with `password` on this database.
    pub async fn scalar_as(&self, user: &str, password: &str, sql: &str) -> Option<String> {
        let config = config(&self.host, self.port, user, password, &self.database);
        scalar_on(&mut connect(config).await, sql).await
    }

    /// A fresh database on this one's server, dropped from it when the handle drops. Drop it
    /// before the handle holding the server's container.
    pub async fn sibling(&self) -> MsDb {
        fresh_database(
            &self.host,
            self.port,
            &self.user,
            &self.password,
            Duration::ZERO,
        )
        .await
    }

    fn config(&self, database: &str) -> Config {
        config(&self.host, self.port, &self.user, &self.password, database)
    }
}

impl Drop for MsDb {
    // Both paths run on their own thread and runtime and never panic. A container is killed
    // first, since SQL Server ignores SIGTERM and a plain remove waits out the stop timeout;
    // its databases go with it. On a URL server the database is dropped.
    fn drop(&mut self) {
        let container = self.container.as_ref().map(|c| c.id().to_owned());
        let config = self.config("master");
        let name = self.database.clone();
        let done = std::thread::spawn(move || -> Result<(), String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            runtime.block_on(async {
                if let Some(id) = container {
                    return engine()?
                        .kill_container(&id, None)
                        .await
                        .map_err(|e| format!("cannot kill container {id}: {e}"));
                }
                // Each batch gets a fresh master session, so a failed first batch cannot leave
                // the fallback inside the database or on a half-read stream.
                drop_database(&name, |sql| {
                    let config = config.clone();
                    async move {
                        try_connect(config)
                            .await?
                            .simple_query(sql)
                            .await
                            .map_err(|e| e.to_string())?
                            .into_results()
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(())
                    }
                })
                .await
            })
        })
        .join();
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("dbento-testkit: cannot drop {}: {e}", self.database),
            Err(_) => eprintln!("dbento-testkit: dropping {} panicked", self.database),
        }
    }
}

/// `name` as a bracketed SQL Server identifier, any `]` doubled.
fn bracketed(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Drops `name` from a session that first enters it, so the single-user slot is this
/// session's own and no other connection can claim it before the DROP (Microsoft's
/// DROP DATABASE Example D).
fn drop_sql(name: &str) -> String {
    let db = bracketed(name);
    format!(
        "USE {db}; ALTER DATABASE {db} SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
         USE [master]; DROP DATABASE {db};"
    )
}

/// The fallback drop: no connection can enter an OFFLINE database, so nothing can block it.
/// SQL Server leaves an offline database's files on disk, which a test server can afford.
fn offline_drop_sql(name: &str) -> String {
    let db = bracketed(name);
    format!("ALTER DATABASE {db} SET OFFLINE WITH ROLLBACK IMMEDIATE; DROP DATABASE {db};")
}

/// Drops `name` through `run`, which executes one batch: [`drop_sql`] first, then
/// [`offline_drop_sql`] if it fails. Errs naming both errors when both fail.
async fn drop_database<F, Fut>(name: &str, mut run: F) -> Result<(), String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let Err(first) = run(drop_sql(name)).await else {
        return Ok(());
    };
    run(offline_drop_sql(name))
        .await
        .map_err(|second| format!("{first}; offline fallback: {second}"))
}

/// The first cell of the first row of `sql` on `client`, rendered as [`MsDb::scalar`] says.
async fn scalar_on(client: &mut Client<Compat<TcpStream>>, sql: &str) -> Option<String> {
    let row = client
        .simple_query(sql)
        .await
        .expect("scalar query failed")
        .into_row()
        .await
        .expect("scalar query failed")?;
    let cell = row.into_iter().next()?;
    #[allow(
        clippy::wildcard_enum_match_arm,
        reason = "ColumnData has too many variants to list; the rest share one arm"
    )]
    match cell {
        ColumnData::String(v) => v.map(|s| s.into_owned()),
        ColumnData::U8(v) => v.map(|n| n.to_string()),
        ColumnData::I16(v) => v.map(|n| n.to_string()),
        ColumnData::I32(v) => v.map(|n| n.to_string()),
        ColumnData::I64(v) => v.map(|n| n.to_string()),
        ColumnData::Bit(v) => v.map(|b| u8::from(b).to_string()),
        other => panic!("scalar cannot render {other:?}"),
    }
}

fn config(host: &str, port: u16, user: &str, password: &str, database: &str) -> Config {
    let mut config = Config::new();
    config.host(host);
    config.port(port);
    config.database(database);
    config.authentication(AuthMethod::sql_server(user, password));
    config.encryption(EncryptionLevel::Required);
    config.trust_cert();
    config.command_timeout(None);
    config
}

/// SQL Server's "Login failed for user" error number.
const LOGIN_FAILED: u32 = 18456;

/// A failed login: the server's error number when it sent one, and the text to report.
#[derive(Debug)]
struct LoginError {
    code: Option<u32>,
    text: String,
}

/// How long a fresh container may keep refusing the `sa` login, and the pause between tries.
const CONTAINER_LOGIN_WAIT: Duration = Duration::from_secs(60);
const LOGIN_PAUSE: Duration = Duration::from_millis(500);

/// Runs `login` until it succeeds, trying again only while the server refuses the login and
/// `deadline` has not passed since the first try; otherwise the last error's text.
async fn login_until<T, F, Fut>(
    deadline: Duration,
    pause: Duration,
    mut login: F,
) -> Result<T, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, LoginError>>,
{
    let started = Instant::now();
    loop {
        match login().await {
            Ok(client) => return Ok(client),
            Err(e) if e.code == Some(LOGIN_FAILED) && started.elapsed() < deadline => {
                tokio::time::sleep(pause).await;
            }
            Err(e) if e.code == Some(LOGIN_FAILED) && !deadline.is_zero() => {
                return Err(format!("still refused after {deadline:?}: {}", e.text));
            }
            Err(e) => return Err(e.text),
        }
    }
}

async fn try_connect(config: Config) -> Result<Client<Compat<TcpStream>>, String> {
    try_login(config).await.map_err(|e| e.text)
}

/// [`try_connect`] keeping the server's error number, so a refused login can be told apart.
async fn try_login(config: Config) -> Result<Client<Compat<TcpStream>>, LoginError> {
    let io = |e: std::io::Error| LoginError {
        code: None,
        text: e.to_string(),
    };
    let tcp = TcpStream::connect(config.get_addr()).await.map_err(io)?;
    tcp.set_nodelay(true).map_err(io)?;
    Client::connect(config, tcp.compat_write())
        .await
        .map_err(|e| LoginError {
            code: e.code(),
            text: e.to_string(),
        })
}

async fn connect(config: Config) -> Client<Compat<TcpStream>> {
    try_connect(config)
        .await
        .unwrap_or_else(|e| panic!("cannot connect to the SQL Server test server: {e}"))
}

/// A fresh database on the server [`ms_source`] picks; panics with its error text.
pub async fn mssql_db() -> MsDb {
    match ms_source(|k| std::env::var(k).ok()) {
        Ok(MsSource::Url(url)) => {
            let (host, port, user, password) = ms_url(&url).unwrap_or_else(|e| panic!("{e}"));
            fresh_database(&host, port, &user, &password, Duration::ZERO).await
        }
        Ok(MsSource::Container) => container(None).await,
        Err(e) => panic!("{e}"),
    }
}

/// Ok when a fresh container may start under `env`: `DBENTO_MSSQL_URL` is ignored, so only the
/// licence variable counts; otherwise `ms_source`'s error.
fn container_source(env: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    ms_source(|k| (k != URL_VAR).then(|| env(k)).flatten()).map(|_| ())
}

/// A fresh container with a fresh database, `DBENTO_MSSQL_URL` ignored, for a test that changes
/// server- or database-wide security state no other test may see. Panics like `mssql_tls`.
pub async fn mssql_fresh() -> MsDb {
    if let Err(e) = container_source(|k| std::env::var(k).ok()) {
        panic!("{e}");
    }
    container(None).await
}

/// A fresh container, `DBENTO_MSSQL_URL` ignored, serving TLS with a "localhost" certificate
/// from a fresh CA. The `MsDb` is on host "localhost"; the string is the CA's PEM.
pub async fn mssql_tls() -> (MsDb, String) {
    if let Err(e) = container_source(|k| std::env::var(k).ok()) {
        panic!("{e}");
    }
    let tls = server_tls(&["localhost"]);
    let db = container(Some(&tls)).await;
    (db, tls.ca_pem)
}

/// A fresh container on `network`, named a fresh alias, `DBENTO_MSSQL_URL` ignored; with
/// `tls`, serving a certificate that names only the alias. Only port 1433 is published, on
/// 127.0.0.1, where the `MsDb`'s own logins reach it.
pub async fn mssql_on(network: &str, tls: bool) -> (MsDb, OnNetwork) {
    if let Err(e) = container_source(|k| std::env::var(k).ok()) {
        panic!("{e}");
    }
    let alias = network_alias("mssql");
    let tls = tls.then(|| server_tls(&[&alias]));
    // The cap and the loopback publish share one modifier, as a request keeps only the last.
    let db = launch("127.0.0.1", |r| {
        serve_tls(r, tls.as_ref())
            .with_network(network.to_owned())
            .with_container_name(alias.clone())
            .with_host_config_modifier(|h| {
                h.memory = Some(3 << 30);
                loopback_only(h, &["1433/tcp"]);
            })
    })
    .await;
    let id = db
        .container
        .as_ref()
        .map(|c| c.id().to_owned())
        .unwrap_or_default();
    let on = OnNetwork {
        alias,
        id,
        ca_pem: tls.map(|t| t.ca_pem),
    };
    (db, on)
}

/// One SQL Server container at a time in this process; each takes 3 GB.
fn slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| Arc::new(Semaphore::new(1))))
}

/// Copies the certificate, its key and an mssql.conf naming them in before first start, so
/// the server loads them without a restart.
fn serve_tls(
    request: ContainerRequest<MssqlServer>,
    tls: Option<&ServerTls>,
) -> ContainerRequest<MssqlServer> {
    let Some(tls) = tls else { return request };
    request
        .with_copy_to(
            "/var/opt/mssql/certs/server.pem",
            tls.cert_pem.clone().into_bytes(),
        )
        .with_copy_to(
            "/var/opt/mssql/certs/server.key",
            tls.key_pem.clone().into_bytes(),
        )
        .with_copy_to(
            "/var/opt/mssql/mssql.conf",
            b"[network]\ntlscert = /var/opt/mssql/certs/server.pem\ntlskey = /var/opt/mssql/certs/server.key\n"
                .to_vec(),
        )
}

/// A fresh container; with `tls`, serving it and reached through "localhost".
async fn container(tls: Option<&ServerTls>) -> MsDb {
    let host = if tls.is_some() {
        "localhost"
    } else {
        "127.0.0.1"
    };
    launch(host, |r| serve_tls(r, tls)).await
}

/// A fresh container shaped by `with`, holding this process's slot, with a fresh database the
/// `sa` login reaches through `host` and the published port.
async fn launch(
    host: &str,
    with: impl Fn(ContainerRequest<MssqlServer>) -> ContainerRequest<MssqlServer>,
) -> MsDb {
    let permit = slots()
        .acquire_owned()
        .await
        .expect("the container semaphore is never closed");
    sweep_orphans().await;
    let c = start(with).await;
    let port = c
        .get_host_port_ipv4(1433)
        .await
        .expect("no mapped SQL Server port");
    let mut db = fresh_database(host, port, "sa", MS_SA_PASSWORD, CONTAINER_LOGIN_WAIT).await;
    db.container = Some(c);
    db._permit = Some(permit);
    db
}

/// Starts the gate image labelled, memory-capped and on tmpfs, shaped by `with`, and retried
/// when its host port turns out to be taken.
async fn start(
    with: impl Fn(ContainerRequest<MssqlServer>) -> ContainerRequest<MssqlServer>,
) -> ContainerAsync<MssqlServer> {
    retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let request = MssqlServer::default()
            .with_accept_eula()
            .with_sa_password(MS_SA_PASSWORD)
            .with_tag(MSSQL_TAG)
            .with_env_var("MSSQL_MEMORY_LIMIT_MB", "2048")
            .with_mount(Mount::tmpfs_mount("/var/opt/mssql/data").with_mode(0o1777))
            .with_host_config_modifier(|h| h.memory = Some(3 << 30))
            .with_label("dbento.role", "test")
            .with_label("dbento.pid", std::process::id().to_string())
            .with_label(ATTEMPT_LABEL, attempt.clone());
        let request = with(request);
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
    .unwrap_or_else(|e| {
        panic!(
            "cannot start the SQL Server test container: {e}\n\
             Rootless podman: set DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock\n\
             Or skip containers and point {URL_VAR} at a running server."
        )
    })
}

/// A database name no other test in this process has used: `dbento_t_<pid>_<n>`.
fn database_name() -> String {
    format!(
        "dbento_t_{}_{}",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    )
}

/// Creates a [`database_name`] database from a `master` login, which may be refused for up to
/// `login_wait` while a fresh container is still applying the `sa` password.
async fn fresh_database(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    login_wait: Duration,
) -> MsDb {
    let name = database_name();
    let master = || try_login(config(host, port, user, password, "master"));
    let mut admin = login_until(login_wait, LOGIN_PAUSE, master)
        .await
        .unwrap_or_else(|e| panic!("cannot connect to the SQL Server test server: {e}"));
    admin
        .simple_query(format!(
            "DROP DATABASE IF EXISTS [{name}]; CREATE DATABASE [{name}]"
        ))
        .await
        .expect("create database")
        .into_results()
        .await
        .expect("create database");
    MsDb {
        host: host.to_owned(),
        port,
        user: user.to_owned(),
        password: password.to_owned(),
        database: name,
        container: None,
        _permit: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    fn refused() -> LoginError {
        LoginError {
            code: Some(LOGIN_FAILED),
            text: "Login failed for user 'sa'".to_owned(),
        }
    }

    // A fake login that answers with `script` in order, counting its calls.
    fn scripted(
        script: Vec<Result<u8, LoginError>>,
    ) -> (
        impl FnMut() -> std::future::Ready<Result<u8, LoginError>>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let mut script = script.into_iter();
        let login = move || {
            counter.fetch_add(1, Ordering::Relaxed);
            std::future::ready(script.next().expect("the login was tried too often"))
        };
        (login, calls)
    }

    const PAUSE: Duration = Duration::from_millis(1);

    #[tokio::test]
    async fn a_refused_login_is_tried_again_until_it_works() {
        let (login, calls) = scripted(vec![Err(refused()), Err(refused()), Ok(7)]);
        let got = login_until(Duration::from_secs(5), PAUSE, login).await;
        assert_eq!(got, Ok(7));
        assert_eq!(calls.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn any_other_error_fails_at_once() {
        let other = LoginError {
            code: Some(4060),
            text: "Cannot open database".to_owned(),
        };
        let (login, calls) = scripted(vec![Err(other), Ok(7)]);
        let got = login_until(Duration::from_secs(5), PAUSE, login).await;
        assert_eq!(got, Err("Cannot open database".to_owned()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let io = LoginError {
            code: None,
            text: "Connection refused".to_owned(),
        };
        let (login, calls) = scripted(vec![Err(io), Ok(7)]);
        let got = login_until(Duration::from_secs(5), PAUSE, login).await;
        assert_eq!(got, Err("Connection refused".to_owned()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn a_login_refused_past_the_deadline_gives_up_with_the_last_error() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let login = move || {
            counter.fetch_add(1, Ordering::Relaxed);
            std::future::ready(Err::<u8, _>(refused()))
        };
        let got = login_until(Duration::from_millis(30), PAUSE, login).await;
        let e = got.unwrap_err();
        assert!(e.contains("Login failed for user 'sa'"), "{e}");
        assert!(calls.load(Ordering::Relaxed) > 1);
    }

    #[tokio::test]
    async fn no_deadline_means_one_try() {
        let (login, calls) = scripted(vec![Err(refused()), Ok(7)]);
        let got = login_until(Duration::ZERO, PAUSE, login).await;
        assert!(got.unwrap_err().contains("Login failed"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn the_drop_enters_the_database_before_claiming_the_single_slot() {
        assert_eq!(
            drop_sql("db_1"),
            "USE [db_1]; ALTER DATABASE [db_1] SET SINGLE_USER WITH ROLLBACK IMMEDIATE; \
             USE [master]; DROP DATABASE [db_1];"
        );
    }

    #[test]
    fn the_fallback_takes_the_database_offline_before_dropping_it() {
        assert_eq!(
            offline_drop_sql("db_1"),
            "ALTER DATABASE [db_1] SET OFFLINE WITH ROLLBACK IMMEDIATE; DROP DATABASE [db_1];"
        );
    }

    #[test]
    fn a_closing_bracket_in_the_name_is_doubled() {
        assert!(
            drop_sql("a]b").contains("USE [a]]b];"),
            "{}",
            drop_sql("a]b")
        );
        assert!(
            offline_drop_sql("a]b").contains("DROP DATABASE [a]]b];"),
            "{}",
            offline_drop_sql("a]b")
        );
    }

    type BatchLog = Arc<std::sync::Mutex<Vec<String>>>;

    // A fake batch runner that answers with `script` in order and records each batch.
    fn batches(
        script: Vec<Result<(), String>>,
    ) -> (
        impl FnMut(String) -> std::future::Ready<Result<(), String>>,
        BatchLog,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        let mut script = script.into_iter();
        let run = move |sql: String| {
            log.lock().expect("batch log poisoned").push(sql);
            std::future::ready(script.next().expect("a batch was run too often"))
        };
        (run, seen)
    }

    #[tokio::test]
    async fn a_clean_drop_runs_only_the_single_user_batch() {
        let (run, seen) = batches(vec![Ok(())]);
        assert_eq!(drop_database("db_1", run).await, Ok(()));
        let seen = seen.lock().expect("batch log poisoned").clone();
        assert_eq!(seen, vec![drop_sql("db_1")], "only one batch should run");
    }

    #[tokio::test]
    async fn a_failed_drop_falls_back_to_offline() {
        let (run, seen) = batches(vec![Err("in use".to_owned()), Ok(())]);
        assert_eq!(drop_database("db_1", run).await, Ok(()));
        let seen = seen.lock().expect("batch log poisoned").clone();
        assert_eq!(
            seen,
            vec![drop_sql("db_1"), offline_drop_sql("db_1")],
            "the offline batch should follow the failed one"
        );
    }

    #[tokio::test]
    async fn when_both_batches_fail_both_errors_are_named() {
        let (run, _) = batches(vec![Err("in use".to_owned()), Err("offline".to_owned())]);
        let e = drop_database("db_1", run)
            .await
            .expect_err("both batches failed");
        assert!(e.contains("in use") && e.contains("offline"), "{e}");
    }

    #[test]
    fn each_database_name_is_new_and_a_plain_identifier() {
        let prefix = format!("dbento_t_{}_", std::process::id());
        let (a, b) = (database_name(), database_name());
        assert_ne!(a, b);
        for name in [&a, &b] {
            assert!(name.starts_with(&prefix), "{name}");
            assert!(name.len() <= 128, "{name}");
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{name}"
            );
            assert!(name[prefix.len()..].parse::<u64>().is_ok(), "{name}");
        }
    }

    #[test]
    fn only_the_harness_container_or_a_declared_stock_server_has_the_stock_certificate() {
        assert!(ms_stock_cert(env(&[])));
        assert!(ms_stock_cert(env(&[("DBENTO_MSSQL_URL", "")])));
        let url = ("DBENTO_MSSQL_URL", "mssql://sa:pw@127.0.0.1:1433");
        assert!(!ms_stock_cert(env(&[url])));
        assert!(ms_stock_cert(env(&[url, ("DBENTO_MSSQL_STOCK_CERT", "1")])));
        for other in ["", "0", "true", "yes", " 1"] {
            assert!(
                !ms_stock_cert(env(&[url, ("DBENTO_MSSQL_STOCK_CERT", other)])),
                "{other:?}"
            );
        }
    }

    // Anything but a real CI with the licence variable truly unset must fail loudly, so a
    // forgotten env file can never read as a pass.
    #[test]
    fn only_a_ci_run_with_the_licence_variable_unset_skips() {
        let unset = [
            "false", "False", "FALSE", "0", "no", " false ", "no\n", "", " ",
        ];
        let set = ["true", "1", "yes", " true "];
        for ci in std::iter::once(None).chain(unset.iter().chain(&set).map(|c| Some(*c))) {
            for eula in [None, Some(""), Some("N"), Some("y"), Some("Y")] {
                let in_ci = ci.is_some_and(|c| set.contains(&c));
                assert_eq!(
                    ms_skips(ci, eula),
                    in_ci && eula.is_none(),
                    "{ci:?} {eula:?}"
                );
            }
        }
    }

    #[test]
    fn the_skip_says_why_and_a_url_keeps_the_tests_running() {
        let m = ms_skip_reason(env(&[("CI", "true")])).unwrap();
        assert!(
            m.contains("CI") && m.contains("DBENTO_MSSQL_ACCEPT_EULA"),
            "{m}"
        );
        assert!(m.contains("licen"), "{m}");
        let url = ("DBENTO_MSSQL_URL", "mssql://sa:pw@127.0.0.1:1433");
        assert_eq!(ms_skip_reason(env(&[("CI", "true"), url])), None);
        assert_eq!(ms_skip_reason(env(&[])), None);
        assert_eq!(
            ms_skip_reason(env(&[("CI", "true"), ("DBENTO_MSSQL_ACCEPT_EULA", "Y")])),
            None
        );
    }

    #[test]
    fn a_url_wins_then_only_an_exact_y_accepts_the_licence() {
        let url = "mssql://sa:pw@127.0.0.1:1433";
        assert_eq!(
            ms_source(env(&[
                ("DBENTO_MSSQL_URL", url),
                ("DBENTO_MSSQL_ACCEPT_EULA", "Y")
            ])),
            Ok(MsSource::Url(url.to_owned()))
        );
        assert_eq!(
            ms_source(env(&[
                ("DBENTO_MSSQL_URL", ""),
                ("DBENTO_MSSQL_ACCEPT_EULA", "Y")
            ])),
            Ok(MsSource::Container)
        );
        for refused in [
            &[][..],
            &[("DBENTO_MSSQL_ACCEPT_EULA", "y")][..],
            &[("DBENTO_MSSQL_ACCEPT_EULA", "yes")][..],
        ] {
            let m = ms_source(env(refused)).unwrap_err();
            assert!(
                m.contains("DBENTO_MSSQL_URL") && m.contains("DBENTO_MSSQL_ACCEPT_EULA=Y"),
                "{m}"
            );
            assert!(m.contains("licen"), "{m}");
        }
    }

    #[test]
    fn a_fresh_container_ignores_the_url_and_needs_the_licence() {
        let url = ("DBENTO_MSSQL_URL", "mssql://sa:pw@127.0.0.1:1433");
        let e = container_source(env(&[url])).unwrap_err();
        assert!(e.contains("DBENTO_MSSQL_ACCEPT_EULA=Y"), "{e}");
        assert!(container_source(env(&[("DBENTO_MSSQL_ACCEPT_EULA", "Y")])).is_ok());
        assert!(container_source(env(&[url, ("DBENTO_MSSQL_ACCEPT_EULA", "Y")])).is_ok());
    }

    #[test]
    fn a_url_gives_host_port_user_and_password() {
        assert_eq!(
            ms_url("mssql://sa:DbentoPass2022@127.0.0.1:41433/").unwrap(),
            (
                "127.0.0.1".to_owned(),
                41433,
                "sa".to_owned(),
                "DbentoPass2022".to_owned()
            )
        );
        for bad in [
            "postgres://a:b@h:1",
            "mssql://sa@h:1",
            "mssql://sa:pw@h",
            "mssql://sa:pw@h:x",
        ] {
            assert!(
                ms_url(bad)
                    .unwrap_err()
                    .contains("mssql://user:password@host:port"),
                "{bad}"
            );
        }
    }
}
