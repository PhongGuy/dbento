//! SurrealDB harness: every `SrDb` is a fresh namespace, on its own container or on the server
//! `DBENTO_SURREAL_URL` names. The image asks for no licence acceptance. Setup talks to the
//! documented HTTP `/sql` endpoint, because no SurrealDB client crate may be used and this crate
//! never depends on dbento-core. Mirrors the SQL Server harness beside it.

use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use base64::Engine as _;
use testcontainers_modules::testcontainers::core::ContainerPort;
use testcontainers_modules::testcontainers::{
    ContainerAsync, ContainerRequest, GenericImage, ImageExt, runners::AsyncRunner,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::sshd::loopback_only;
use super::{
    ATTEMPT_LABEL, NEXT_ATTEMPT, NEXT_DB, OnNetwork, RETRY_BACKOFF, network_alias, remove_labelled,
    retry, retry_start, server_tls, wait_ready,
};

/// The gate image's tag.
pub const SURREAL_TAG: &str = "v3.3.5";

/// A release older than the oldest supported one, for the refusal tests.
pub const SURREAL_OLD_TAG: &str = "v3.2.6";

/// A beta of the next major, for the newer-server warning tests.
pub const SURREAL_BETA_TAG: &str = "v4.0.0-beta.1";

/// The nine logins of the protocol and fence probes, as (user, auth_level, role).
pub const SR_LOGINS: [(&str, &str, &str); 9] = [
    ("ro", "root", "OWNER"),
    ("re", "root", "EDITOR"),
    ("rv", "root", "VIEWER"),
    ("no", "namespace", "OWNER"),
    ("ne", "namespace", "EDITOR"),
    ("nv", "namespace", "VIEWER"),
    ("do", "database", "OWNER"),
    ("de", "database", "EDITOR"),
    ("dv", "database", "VIEWER"),
];

const IMAGE: &str = "surrealdb/surrealdb";
const SERVER_PORT: ContainerPort = ContainerPort::Tcp(8000);
const URL_VAR: &str = "DBENTO_SURREAL_URL";
const URL_33_VAR: &str = "DBENTO_SURREAL_33_URL";
const URL_FORM: &str = "surreal://user:password@host:port";

/// Where the SurrealDB tests get their server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SrSource {
    /// A running server at this URL.
    Url(String),
    /// A container of the gate image.
    Container,
}

/// `DBENTO_SURREAL_33_URL`, the opt-in run against v3.3.0, wins over `DBENTO_SURREAL_URL`; with
/// neither the tests start the gate image.
pub fn sr_source(env: impl Fn(&str) -> Option<String>) -> SrSource {
    [URL_33_VAR, URL_VAR]
        .into_iter()
        .find_map(|var| env(var).filter(|url| !url.is_empty()))
        .map_or(SrSource::Container, SrSource::Url)
}

/// Host, port, user and password of `surreal://user:password@host:port`, taken literally.
pub fn sr_url(url: &str) -> Result<(String, u16, String, String), String> {
    let bad = || format!("bad SurrealDB test URL {url:?}: expected {URL_FORM}");
    let rest = url.strip_prefix("surreal://").ok_or_else(bad)?;
    let (login, server) = rest.rsplit_once('@').ok_or_else(bad)?;
    let (user, password) = login.split_once(':').ok_or_else(bad)?;
    let (host, port) = server.rsplit_once(':').ok_or_else(bad)?;
    let port = port.parse::<u16>().map_err(|_| bad())?;
    if user.is_empty() || host.is_empty() {
        return Err(bad());
    }
    Ok((host.to_owned(), port, user.to_owned(), password.to_owned()))
}

/// Where and as whom the harness reaches a server.
#[derive(Debug, Clone)]
struct Endpoint {
    host: String,
    port: u16,
    user: String,
    password: String,
}

/// A fresh namespace. One holding a container must be dropped inside a tokio runtime.
pub struct SrDb {
    server: Endpoint,
    namespace: String,
    database: String,
    // Server-level namespaces handed out by `scratch_namespace`, removed with this one.
    scratch: std::sync::Mutex<Vec<String>>,
    // Declared before the permit, so the container is gone before another may start.
    container: Option<ContainerAsync<GenericImage>>,
    _permit: Option<OwnedSemaphorePermit>,
}

impl SrDb {
    /// The server's host.
    pub fn host(&self) -> &str {
        &self.server.host
    }
    /// The server's WebSocket and HTTP port.
    pub fn port(&self) -> u16 {
        self.server.port
    }
    /// The root user's password, also the password of every login in [`SR_LOGINS`].
    pub fn password(&self) -> &str {
        &self.server.password
    }
    /// This test's namespace.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }
    /// This test's database.
    pub fn database(&self) -> &str {
        &self.database
    }
    /// `<this namespace>_<suffix>`, a server-level namespace name only this test uses; the drop
    /// removes it along with the test's own namespace. Defining it is the caller's job.
    pub fn scratch_namespace(&self, suffix: &str) -> String {
        let name = format!("{}_{suffix}", self.namespace);
        self.scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(name.clone());
        name
    }

    /// `[connections.<name>]` for `tls = "off"` on this namespace; `login` is `(user, level)`,
    /// `None` for anonymous, and `extra` goes on its own line.
    pub fn connection_toml(&self, name: &str, login: Option<(&str, &str)>, extra: &str) -> String {
        let login = login.map_or(String::new(), |(user, level)| {
            format!("user = \"{user}\"\nauth_level = \"{level}\"\n")
        });
        format!(
            "[connections.{name}]\nengine = \"surrealdb\"\nhost = \"{}\"\nport = {}\nnamespace = \"{}\"\ndatabase = \"{}\"\ntls = \"off\"\n{login}{extra}\n",
            self.server.host, self.server.port, self.namespace, self.database
        )
    }

    /// Runs `sql` as the server's root user in this namespace and database, on a connection of
    /// its own, and returns each statement's JSON result. Panics on any statement error.
    pub async fn admin(&self, sql: &str) -> Vec<serde_json::Value> {
        http_sql(&self.server, &self.namespace, &self.database, sql)
            .await
            .unwrap_or_else(|e| panic!("admin {sql:?} failed: {e}"))
    }

    /// What the server answers each statement of `sql`, as [`admin`](Self::admin) runs it: its
    /// result, or its error's text. `Err` when the server refuses the whole text.
    pub async fn answers(&self, sql: &str) -> Result<Vec<serde_json::Value>, String> {
        let statements = http_statements(&self.server, &self.namespace, &self.database, sql);
        Ok(statements
            .await?
            .into_iter()
            .map(|mut statement| statement["result"].take())
            .collect())
    }

    /// The first value of the last statement of `sql`, as [`admin`](Self::admin) runs it.
    pub async fn scalar(&self, sql: &str) -> serde_json::Value {
        let last = self.admin(sql).await.pop().unwrap_or_default();
        match last {
            serde_json::Value::Array(mut rows) if !rows.is_empty() => rows.swap_remove(0),
            other @ (serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_)
            | serde_json::Value::Array(_)
            | serde_json::Value::Object(_)) => other,
        }
    }

    /// How many rows `table` holds; a table that does not exist holds none.
    pub async fn count(&self, table: &str) -> u64 {
        let tables = self.admin("INFO FOR DB").await.pop().unwrap_or_default();
        if tables["tables"].get(table).is_none() {
            return 0;
        }
        self.scalar(&format!("SELECT count() FROM `{table}` GROUP ALL"))
            .await["count"]
            .as_u64()
            .unwrap_or(0)
    }
}

impl Drop for SrDb {
    // A container goes with its guard; on a URL server the namespace is removed, on a thread of
    // its own because a drop cannot await.
    fn drop(&mut self) {
        if self.container.is_some() {
            return;
        }
        let server = self.server.clone();
        // Scratch names first, then the test's own, all in one request.
        let scratch = self
            .scratch
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sql = scratch
            .iter()
            .chain(std::iter::once(&self.namespace))
            .map(|ns| format!("REMOVE NAMESPACE IF EXISTS `{ns}`;"))
            .collect::<String>();
        let done = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            runtime
                .block_on(http_sql(&server, "main", "main", &sql))
                .map(drop)
        })
        .join();
        if !matches!(done, Ok(Ok(()))) {
            eprintln!("dbento-testkit: cannot remove namespace {}", self.namespace);
        }
    }
}

// Each statement's result; the first statement that failed fails the call.
async fn http_sql(
    server: &Endpoint,
    namespace: &str,
    database: &str,
    sql: &str,
) -> Result<Vec<serde_json::Value>, String> {
    http_statements(server, namespace, database, sql)
        .await?
        .into_iter()
        .map(|statement| match statement["status"].as_str() {
            Some("OK") => Ok(statement["result"].clone()),
            _ => Err(statement.to_string()),
        })
        .collect()
}

// One `POST /sql`; `Connection: close` ends the reply at EOF, and the body is one JSON array
// with a status and a result per statement.
async fn http_statements(
    server: &Endpoint,
    namespace: &str,
    database: &str,
    sql: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let auth = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", server.user, server.password));
    let request = format!(
        "POST /sql HTTP/1.1\r\nHost: {}:{}\r\nAccept: application/json\r\nAuthorization: Basic {auth}\r\nSurreal-NS: {namespace}\r\nSurreal-DB: {database}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sql}",
        server.host,
        server.port,
        sql.len()
    );
    let mut socket = TcpStream::connect((server.host.as_str(), server.port))
        .await
        .map_err(|e| e.to_string())?;
    socket
        .write_all(request.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let mut reply = Vec::new();
    socket
        .read_to_end(&mut reply)
        .await
        .map_err(|e| e.to_string())?;
    let reply = String::from_utf8_lossy(&reply);
    let (head, body) = reply.split_once("\r\n\r\n").ok_or("no HTTP body")?;
    if !head.starts_with("HTTP/1.1 200") {
        return Err(format!("{head}\n{body}"));
    }
    let chunked = head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked");
    let body = if chunked {
        joined_chunks(body).ok_or_else(|| format!("bad chunks: {body}"))?
    } else {
        body.to_owned()
    };
    serde_json::from_str(&body).map_err(|e| format!("{e}: {body}"))
}

// A chunked body's text; SurrealDB 2 answers in chunks, each a hex length, a line end and that
// many bytes.
fn joined_chunks(mut body: &str) -> Option<String> {
    let mut whole = String::new();
    loop {
        let (length, rest) = body.split_once("\r\n")?;
        let length = usize::from_str_radix(length.trim(), 16).ok()?;
        if length == 0 {
            return Some(whole);
        }
        whole.push_str(rest.get(..length)?);
        body = rest.get(length..)?.strip_prefix("\r\n")?;
    }
}

/// A fresh namespace on the server [`sr_source`] picks, holding an empty database `app` and the
/// nine logins of [`SR_LOGINS`].
pub async fn surreal_db() -> SrDb {
    // A shared server's root logins are server-wide, so one process defines them once and the
    // per-test seeds never write the same keys side by side.
    static ROOT_LOGINS: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    match sr_source(|k| std::env::var(k).ok()) {
        SrSource::Url(url) => {
            let (host, port, user, password) = sr_url(&url).unwrap_or_else(|e| panic!("{e}"));
            let endpoint = Endpoint {
                host,
                port,
                user,
                password,
            };
            ROOT_LOGINS
                .get_or_try_init(|| ensure_root_logins(&endpoint))
                .await
                .unwrap_or_else(|e| panic!("cannot define the root logins: {e}"));
            seeded(fresh(endpoint, None, None), false).await
        }
        SrSource::Container => {
            let all = [("SURREAL_CAPS_ALLOW_ALL".to_owned(), "true".to_owned())];
            seeded(server(SURREAL_TAG, &all, |r| r).await, true).await
        }
    }
}

/// A fresh seeded container (caps allow all) on `network`, named a fresh alias, the URL
/// variable ignored. Only port 8000 is published, on 127.0.0.1, where the `SrDb`'s own setup
/// reaches it.
pub async fn surreal_on(network: &str) -> (SrDb, OnNetwork) {
    let alias = network_alias("surreal");
    let all = [("SURREAL_CAPS_ALLOW_ALL".to_owned(), "true".to_owned())];
    let db = server(SURREAL_TAG, &all, |r| {
        // The modifier replaces server()'s, so it carries the memory cap too.
        r.with_network(network.to_owned())
            .with_container_name(alias.clone())
            .with_host_config_modifier(|h| {
                h.memory = Some(2 << 30);
                loopback_only(h, &["8000/tcp"]);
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
        ca_pem: None,
    };
    (seeded(db, true).await, on)
}

/// The three root-level logins of [`SR_LOGINS`], each `DEFINE USER OVERWRITE ... ON ROOT`, with
/// `password`.
pub fn sr_root_logins_sql(password: &str) -> String {
    logins_sql(password, |level| level == "root")
}

// `DEFINE USER OVERWRITE` for each login of SR_LOGINS whose level `keep` accepts.
fn logins_sql(password: &str, keep: impl Fn(&str) -> bool) -> String {
    SR_LOGINS
        .iter()
        .filter(|(_, level, _)| keep(level))
        .map(|(user, level, role)| {
            let on = level.to_uppercase();
            format!("DEFINE USER OVERWRITE {user} ON {on} PASSWORD '{password}' ROLES {role};")
        })
        .collect()
}

/// The per-test seed: namespace, database, the six namespace and database logins, and when
/// `root` the root logins too.
fn seed_sql(namespace: &str, database: &str, password: &str, root: bool) -> String {
    // Every statement overwrites, so a seed retried after a reset that the server had already
    // applied lands the same fixture instead of failing on "already exists".
    let mut sql = format!(
        "DEFINE NAMESPACE OVERWRITE `{namespace}`; USE NS `{namespace}`; DEFINE DATABASE OVERWRITE `{database}`; USE DB `{database}`;"
    );
    if root {
        sql.push_str(&sr_root_logins_sql(password));
    }
    sql.push_str(&logins_sql(password, |level| level != "root"));
    sql
}

/// Ok once ro, re and rv each log in with the server's password; defines them when missing, and
/// after a write conflict re-probes (bounded) instead of writing again.
async fn ensure_root_logins(server: &Endpoint) -> Result<(), String> {
    if root_logins_work(server).await {
        return Ok(());
    }
    let define = sr_root_logins_sql(&server.password);
    match http_sql(server, "main", "main", &define).await {
        Ok(_) => Ok(()),
        // Another caller is defining the same keys; each statement commits on its own, so wait
        // for all three of its logins to land rather than racing it again.
        Err(e) if e.contains("Transaction conflict") => {
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                if root_logins_work(server).await {
                    return Ok(());
                }
            }
            Err(format!(
                "the root logins never appeared after a write conflict: {e}"
            ))
        }
        Err(e) => Err(e),
    }
}

// Whether ro, re and rv each log in with the server's password; a wrong one answers 401.
async fn root_logins_work(server: &Endpoint) -> bool {
    for user in ["ro", "re", "rv"] {
        let login = Endpoint {
            user: user.to_owned(),
            ..server.clone()
        };
        if http_sql(&login, "main", "main", "RETURN 1").await.is_err() {
            return false;
        }
    }
    true
}

/// Names `db`'s namespace `dbento_t_<pid>_<n>`, database `app`, and runs [`seed_sql`] on it,
/// retried on transient errors. Panics on failure.
async fn seeded(mut db: SrDb, root: bool) -> SrDb {
    db.namespace = format!(
        "dbento_t_{}_{}",
        std::process::id(),
        NEXT_DB.fetch_add(1, Ordering::Relaxed)
    );
    db.database = "app".to_owned();
    let sql = seed_sql(&db.namespace, &db.database, db.password(), root);
    retry("seed", RETRY_BACKOFF, |_| {
        http_sql(&db.server, "main", "main", &sql)
    })
    .await
    .unwrap_or_else(|e| panic!("cannot create the fixture: {e}"));
    db
}

/// A fresh container of `tag` with `env` set, `DBENTO_SURREAL_URL` ignored, on `main`/`main`, the
/// target a fresh v3 server defines. Nothing else is set up.
pub async fn surreal_server(tag: &str, env: &[(&str, &str)]) -> SrDb {
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    server(tag, &env, |r| r).await
}

/// A fresh container serving wss with a "localhost" certificate from a fresh CA, on host
/// "localhost". The string is the CA's PEM. `admin` cannot reach it, as it speaks plain HTTP.
pub async fn surreal_tls() -> (SrDb, String) {
    let tls = server_tls(&["localhost"]);
    let (cert, key) = (tls.cert_pem.clone(), tls.key_pem.clone());
    let env = [
        ("SURREAL_WEB_CRT".to_owned(), "/tmp/server.crt".to_owned()),
        ("SURREAL_WEB_KEY".to_owned(), "/tmp/server.key".to_owned()),
    ];
    let mut db = server(SURREAL_TAG, &env, move |r| {
        r.with_copy_to("/tmp/server.crt", cert.clone().into_bytes())
            .with_copy_to("/tmp/server.key", key.clone().into_bytes())
    })
    .await;
    db.server.host = "localhost".to_owned();
    (db, tls.ca_pem)
}

/// Four containers at a time in this process; each is capped at 2 GiB.
fn slots() -> Arc<Semaphore> {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    Arc::clone(SLOTS.get_or_init(|| Arc::new(Semaphore::new(4))))
}

fn fresh(
    server: Endpoint,
    container: Option<ContainerAsync<GenericImage>>,
    permit: Option<OwnedSemaphorePermit>,
) -> SrDb {
    SrDb {
        server,
        namespace: "main".to_owned(),
        database: "main".to_owned(),
        scratch: std::sync::Mutex::default(),
        container,
        _permit: permit,
    }
}

// Starts `tag` labelled and memory-capped on the memory engine, retried when its host port turns
// out to be taken. The password is per run, so none is kept in a file.
async fn server(
    tag: &str,
    env: &[(String, String)],
    with: impl Fn(ContainerRequest<GenericImage>) -> ContainerRequest<GenericImage>,
) -> SrDb {
    let permit = slots()
        .acquire_owned()
        .await
        .expect("the container semaphore is never closed");
    super::sweep_orphans().await;
    let password = format!("test-{}", std::process::id());
    let c = retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let mut request = GenericImage::new(IMAGE, tag)
            .with_exposed_port(SERVER_PORT)
            .with_cmd(["start"])
            .with_env_var("SURREAL_USER", "root")
            .with_env_var("SURREAL_PASS", password.clone())
            .with_env_var("SURREAL_PATH", "memory")
            .with_host_config_modifier(|h| h.memory = Some(2 << 30))
            .with_label("dbento.role", "test")
            .with_label("dbento.pid", std::process::id().to_string())
            .with_label(ATTEMPT_LABEL, attempt.clone());
        for (key, value) in env {
            request = request.with_env_var(key.clone(), value.clone());
        }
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
            "cannot start the SurrealDB test container: {e}\n\
             Rootless podman: set DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock\n\
             Or skip containers and point {URL_VAR} at a running server."
        )
    });
    let port = c
        .get_host_port_ipv4(SERVER_PORT)
        .await
        .expect("no mapped SurrealDB port");
    // No log wait: journald's rate limit can drop the startup log, so the server's own answer
    // on `/health` is the readiness signal.
    let tls = env.iter().any(|(key, _)| key == "SURREAL_WEB_CRT");
    wait_ready(&c, "SurrealDB", || health("127.0.0.1", port, tls)).await;
    let server = Endpoint {
        host: "127.0.0.1".to_owned(),
        port,
        user: "root".to_owned(),
        password,
    };
    fresh(server, Some(c), Some(permit))
}

/// One plaintext `GET /health`, judged by [`answered`].
async fn health(host: &str, port: u16, tls: bool) -> Result<(), String> {
    let request =
        format!("GET /health HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");
    let mut socket = TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    socket
        .write_all(request.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let mut reply = Vec::new();
    // A reset after a TLS alert still leaves the alert in `reply`, so only the bytes count.
    let _ = socket.read_to_end(&mut reply).await;
    answered(&reply, tls)
}

/// Whether a `/health` reply shows a ready server. A plain server answers 200; a TLS server
/// answers plaintext with an alert record (content type 0x15), which proves it is listening.
/// Before the server binds, podman's port proxy accepts and closes with nothing.
fn answered(reply: &[u8], tls: bool) -> Result<(), String> {
    let ready = if tls {
        reply.first() == Some(&0x15)
    } else {
        reply.starts_with(b"HTTP/1.1 200")
    };
    if ready {
        return Ok(());
    }
    let head = String::from_utf8_lossy(reply);
    let head = head.lines().next().unwrap_or("nothing");
    Err(format!("/health answered {head:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let pairs = pairs.to_vec();
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn a_chunked_body_is_joined_and_a_torn_one_is_refused() {
        let joined = joined_chunks("3\r\n[1,\r\nA\r\n\"a\r\nb\u{e9}\"]x\r\n0\r\n\r\n");
        assert_eq!(joined.as_deref(), Some("[1,\"a\r\nb\u{e9}\"]x"));
        assert_eq!(joined_chunks("5\r\n[1"), None);
    }

    #[test]
    fn the_source_prefers_the_33_url_then_the_url_then_a_container() {
        let url = "surreal://root:p@h:1";
        let old = "surreal://root:p@h:2";
        assert_eq!(sr_source(env(&[])), SrSource::Container);
        assert_eq!(sr_source(env(&[(URL_VAR, "")])), SrSource::Container);
        assert_eq!(
            sr_source(env(&[(URL_VAR, url)])),
            SrSource::Url(url.to_owned())
        );
        assert_eq!(
            sr_source(env(&[(URL_VAR, url), (URL_33_VAR, old)])),
            SrSource::Url(old.to_owned())
        );
    }

    #[test]
    fn a_url_names_its_login_and_server_or_says_what_it_should_look_like() {
        assert_eq!(
            sr_url("surreal://root:p:q@127.0.0.1:8000").unwrap(),
            (
                "127.0.0.1".to_owned(),
                8000,
                "root".to_owned(),
                "p:q".to_owned()
            )
        );
        for bad in [
            "http://a:b@h:1",
            "surreal://h:1",
            "surreal://:p@h:1",
            "surreal://a:b@h",
        ] {
            assert!(sr_url(bad).unwrap_err().contains(URL_FORM), "{bad}");
        }
    }

    #[test]
    fn health_counts_a_200_or_on_tls_an_alert_and_never_a_closed_socket() {
        let ok = b"HTTP/1.1 200 OK\r\nserver: SurrealDB\r\n\r\n";
        let alert = [0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x32];
        assert_eq!(answered(ok, false), Ok(()));
        assert_eq!(answered(&alert, true), Ok(()));
        assert!(answered(b"", false).is_err());
        assert!(answered(b"", true).is_err());
        assert!(answered(b"HTTP/1.1 503 Service Unavailable\r\n\r\n", false).is_err());
        assert!(answered(&alert, false).is_err());
        assert!(answered(ok, true).is_err());
    }

    // Journald's rate limit can drop a container's whole startup log, so readiness must come
    // from the server itself: at log level none it never prints "Started web server".
    #[tokio::test]
    async fn a_server_that_logs_nothing_still_starts() {
        let silent = [("SURREAL_LOG".to_owned(), "none".to_owned())];
        let start = server(SURREAL_TAG, &silent, |r| r);
        let db = tokio::time::timeout(std::time::Duration::from_secs(45), start)
            .await
            .expect("the start waited for a log line that never came");
        assert_eq!(db.scalar("RETURN 7").await, 7);
    }

    #[tokio::test]
    async fn a_fresh_namespace_holds_the_nine_logins_and_counts_tables() {
        let db = surreal_db().await;
        assert!(db.namespace().starts_with("dbento_t_"));
        let info = db.admin("INFO FOR ROOT; INFO FOR NS; INFO FOR DB").await;
        for (user, level, _) in SR_LOGINS {
            let at = ["root", "namespace", "database"]
                .iter()
                .position(|l| *l == level)
                .unwrap();
            assert!(info[at]["users"].get(user).is_some(), "{user}");
        }
        assert_eq!(db.count("nothing").await, 0);
        db.admin("CREATE a:1; CREATE a:2").await;
        assert_eq!(db.count("a").await, 2);
        assert_eq!(db.scalar("RETURN 7").await, 7);
    }

    fn allow_all() -> [(String, String); 1] {
        [("SURREAL_CAPS_ALLOW_ALL".to_owned(), "true".to_owned())]
    }

    #[test]
    fn the_root_logins_are_the_three_root_level_logins_of_sr_logins() {
        assert_eq!(
            sr_root_logins_sql("pw"),
            "DEFINE USER OVERWRITE ro ON ROOT PASSWORD 'pw' ROLES OWNER;\
             DEFINE USER OVERWRITE re ON ROOT PASSWORD 'pw' ROLES EDITOR;\
             DEFINE USER OVERWRITE rv ON ROOT PASSWORD 'pw' ROLES VIEWER;"
        );
    }

    #[test]
    fn a_url_seed_leaves_the_root_logins_alone_and_a_container_seed_defines_all_nine() {
        let url = seed_sql("dbento_t_1_2", "app", "pw", false);
        let own = seed_sql("dbento_t_1_2", "app", "pw", true);
        assert!(
            url.starts_with("DEFINE NAMESPACE OVERWRITE `dbento_t_1_2`;"),
            "{url}"
        );
        assert!(!url.contains(" ON ROOT "), "{url}");
        assert_eq!(url.matches(" ON NAMESPACE ").count(), 3, "{url}");
        assert_eq!(url.matches(" ON DATABASE ").count(), 3, "{url}");
        assert_eq!(own.matches("DEFINE USER OVERWRITE").count(), 9, "{own}");
        assert!(own.contains(&sr_root_logins_sql("pw")), "{own}");
    }

    // Concurrent first definitions conflict in the key-value store; every caller must still
    // come back Ok, by finding another caller's logins rather than writing again.
    #[tokio::test]
    async fn racing_callers_all_find_the_root_logins_on_a_fresh_server() {
        let srv = server(SURREAL_TAG, &allow_all(), |r| r).await;
        let racers = (0..32).map(|_| ensure_root_logins(&srv.server));
        let results = futures_util::future::join_all(racers).await;
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        let root = srv.admin("INFO FOR ROOT").await.pop().unwrap_or_default();
        for user in ["ro", "re", "rv"] {
            assert!(root["users"].get(user).is_some(), "{user}: {root}");
        }
    }

    #[tokio::test]
    async fn a_root_login_with_another_password_is_redefined() {
        let srv = server(SURREAL_TAG, &allow_all(), |r| r).await;
        srv.admin("DEFINE USER ro ON ROOT PASSWORD 'other' ROLES OWNER")
            .await;
        ensure_root_logins(&srv.server).await.unwrap();
        let ro = Endpoint {
            user: "ro".to_owned(),
            ..srv.server.clone()
        };
        assert!(http_sql(&ro, "main", "main", "RETURN 1").await.is_ok());
    }

    // Tests on one shared server seed side by side; with the root logins out of the seed no two
    // seeds write the same key.
    #[tokio::test]
    async fn thirty_two_url_seeds_on_one_server_all_land() {
        let srv = server(SURREAL_TAG, &allow_all(), |r| r).await;
        ensure_root_logins(&srv.server).await.unwrap();
        let seeds = (0..32).map(|_| seeded(fresh(srv.server.clone(), None, None), false));
        let dbs = futures_util::future::join_all(seeds).await;
        for db in &dbs {
            assert_eq!(db.scalar("RETURN 7").await, 7);
        }
        let mut names: Vec<&str> = dbs.iter().map(SrDb::namespace).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 32);
    }

    // A namespace a test makes beside its own goes with it, so a shared server keeps no leftovers.
    #[tokio::test]
    async fn a_scratch_namespace_is_removed_with_its_test_namespace() {
        let srv = server(SURREAL_TAG, &allow_all(), |r| r).await;
        ensure_root_logins(&srv.server).await.unwrap();
        let db = seeded(fresh(srv.server.clone(), None, None), false).await;
        let scratch = db.scratch_namespace("elsewhere");
        assert_eq!(scratch, format!("{}_elsewhere", db.namespace()));
        db.admin(&format!("DEFINE NAMESPACE {scratch}")).await;
        let own = db.namespace().to_owned();
        drop(db);
        let root = srv.admin("INFO FOR ROOT").await.pop().unwrap_or_default();
        assert!(root["namespaces"].get(&scratch).is_none(), "{root}");
        assert!(root["namespaces"].get(&own).is_none(), "{root}");
    }
}
