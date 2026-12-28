//! A sqld (libSQL server) container shared by every handle of this process, killed when the last
//! one drops, or a private one on request. The shared one holds one database, so tests name
//! their tables uniquely. Each container gets a fresh Ed25519 key, and tokens are minted in
//! memory; nothing touches disk.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use testcontainers_modules::testcontainers::core::ContainerPort;
use testcontainers_modules::testcontainers::{
    ContainerAsync, GenericImage, ImageExt, runners::AsyncRunner,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::timeout;

use super::sshd::loopback_only;
use super::{
    ATTEMPT_LABEL, NEXT_ATTEMPT, engine, remove_labelled, retry_start, sweep_orphans, wait_ready,
};

mod front;

pub use front::{LibsqlCall, LibsqlFront};

/// The sqld image and the tag every libsql test runs against.
pub const SQLD_IMAGE: &str = "ghcr.io/tursodatabase/libsql-server";
/// The tag of [`SQLD_IMAGE`].
pub const SQLD_TAG: &str = "v0.24.32";
/// The variable `connection_toml` reads the token from.
pub const LIBSQL_SECRET_VAR: &str = "DBENTO_SECRET_TEST_LIBSQL";

const SQLD_PORT: u16 = 8080;
/// The port of sqld's admin API, which only `blockable_libsql_server` opens.
const ADMIN_PORT: u16 = 8081;
/// How long each step of a `run` exchange may take before the test gives up on sqld.
const STEP_LIMIT: Duration = Duration::from_secs(30);

/// The container the live handles of this process share, gone once the last one drops.
static SHARED: Mutex<Weak<Sqld>> = Mutex::const_new(Weak::new());

/// The running container and the key its tokens are signed with.
struct Sqld {
    url: String,
    /// The `host:port` of the admin API, where it is open.
    admin: Option<String>,
    id: String,
    key: Ed25519KeyPair,
    _container: ContainerAsync<GenericImage>,
}

impl Drop for Sqld {
    // Runs on its own thread and runtime and never panics, so the container is gone before the
    // next handle asks for one.
    fn drop(&mut self) {
        let id = self.id.clone();
        let done = std::thread::spawn(move || -> Result<(), String> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            runtime.block_on(async {
                engine()?
                    .kill_container(&id, None)
                    .await
                    .map_err(|e| format!("cannot kill container {id}: {e}"))
            })
        })
        .join();
        match done {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("dbento-testkit: cannot drop the sqld container: {e}"),
            Err(_) => eprintln!("dbento-testkit: dropping the sqld container panicked"),
        }
    }
}

/// A handle on a sqld container: the one this process shares, or a private one.
pub struct LibsqlServer {
    sqld: Arc<Sqld>,
}

impl LibsqlServer {
    /// The server's `http://127.0.0.1:<port>`.
    pub fn url(&self) -> &str {
        &self.sqld.url
    }

    /// The container's id.
    pub fn container_id(&self) -> &str {
        &self.sqld.id
    }

    /// An EdDSA JWT carrying `claims`, signed with this container's key.
    pub fn mint(&self, claims: &serde_json::Value) -> String {
        mint(&self.sqld.key, claims)
    }

    /// `[connections.<name>]`: engine, url, `secret = { env = LIBSQL_SECRET_VAR }`, then `extra`
    /// on its own line.
    pub fn connection_toml(&self, name: &str, extra: &str) -> String {
        let url = self.url();
        format!(
            "[connections.{name}]\nengine = \"libsql\"\nurl = \"{url}\"\n\
             secret = {{ env = \"{LIBSQL_SECRET_VAR}\" }}\n{extra}\n"
        )
    }

    /// Runs `statements` in one pipeline on a fresh read-write token; panics on a non-200
    /// answer, a missing result or an error result, quoting the reply.
    pub async fn run(&self, statements: &[&str]) {
        // Seeding goes over a plain HTTP/1.1 request with `connection: close`, so the reply
        // ends at EOF and no HTTP client is needed.
        let mut requests: Vec<serde_json::Value> = statements
            .iter()
            .map(|sql| serde_json::json!({"type": "execute", "stmt": {"sql": sql, "want_rows": false}}))
            .collect();
        requests.push(serde_json::json!({"type": "close"}));
        let body = serde_json::json!({"baton": null, "requests": requests}).to_string();
        let token = self.mint(&serde_json::json!({}));
        let addr = self.url().trim_start_matches("http://");
        let request = format!(
            "POST /v3/pipeline HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {token}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let raw = exchange(addr, request.as_bytes(), STEP_LIMIT).await;
        check_reply(statements, &raw);
    }

    /// Makes the server refuse every later write with `BLOCKED`; reads go on. Panics on a server
    /// that `blockable_libsql_server` did not start.
    pub async fn block_writes(&self) {
        let admin = self.sqld.admin.as_deref();
        let addr = admin.expect("only a blockable server has an admin API");
        let body = r#"{"block_reads":false,"block_writes":true}"#;
        let request = format!(
            "POST /v1/namespaces/default/config HTTP/1.1\r\nhost: {addr}\r\n\
             content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let raw = exchange(addr, request.as_bytes(), STEP_LIMIT).await;
        let reply = String::from_utf8_lossy(&raw);
        assert_eq!(reply.split(' ').nth(1), Some("200"), "{reply}");
    }
}

/// Sends `request` to `addr` and reads the reply to EOF. Connect, write and read each get
/// `limit`; a failure panics naming the step and the address, never quoting the request.
async fn exchange(addr: &str, request: &[u8], limit: Duration) -> Vec<u8> {
    let mut stream = match timeout(limit, TcpStream::connect(addr)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => panic!("cannot reach sqld at {addr}: {e}"),
        Err(_) => panic!("connecting to sqld at {addr} timed out after {limit:?}"),
    };
    match timeout(limit, stream.write_all(request)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("cannot send to sqld at {addr}: {e}"),
        Err(_) => panic!("sending to sqld at {addr} timed out after {limit:?}"),
    }
    let mut out = Vec::new();
    match timeout(limit, stream.read_to_end(&mut out)).await {
        Ok(Ok(_)) => out,
        Ok(Err(e)) => panic!("cannot read sqld's answer from {addr}: {e}"),
        Err(_) => panic!("reading sqld's answer from {addr} timed out after {limit:?}"),
    }
}

/// Panics, quoting `statements` and the reply, unless `raw` is a 200 whose pipeline holds one
/// ok result per statement plus the close.
fn check_reply(statements: &[&str], raw: &[u8]) {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n");
    let (head, rest) = split.map_or((raw, &[][..]), |at| (&raw[..at], &raw[at + 4..]));
    let head = String::from_utf8_lossy(head);
    let chunked = head
        .lines()
        .any(|l| l.eq_ignore_ascii_case("transfer-encoding: chunked"));
    let body = if chunked {
        dechunk(rest)
    } else {
        Some(rest.to_vec())
    };
    let shown = body.as_deref().map_or_else(
        || format!("(chunked body cut short) {}", String::from_utf8_lossy(rest)),
        |b| String::from_utf8_lossy(b).into_owned(),
    );
    if let Err(why) = verdict(statements.len() + 1, &head, body.as_deref()) {
        panic!("sqld refused {statements:?}: {why}\n{head}\n{shown}");
    }
}

/// Why the reply is not a 200 holding `want` ok results, if it is not.
fn verdict(want: usize, head: &str, body: Option<&[u8]>) -> Result<(), String> {
    if head.split(' ').nth(1) != Some("200") {
        return Err("not a 200".to_owned());
    }
    let body = body.ok_or("the chunked body is cut short")?;
    let reply: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("the body is not JSON: {e}"))?;
    let results = reply["results"].as_array().ok_or("no results array")?;
    if results.len() != want {
        return Err(format!("want {want} results, got {}", results.len()));
    }
    match results.iter().position(|r| r["type"] != "ok") {
        Some(i) => Err(format!("result {i} is not ok")),
        None => Ok(()),
    }
}

/// The payload of a chunked body, or `None` when it ends before the zero-size chunk.
fn dechunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&rest[..eol]).ok()?;
        let size = usize::from_str_radix(line.split(';').next()?.trim(), 16).ok()?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size..)?.strip_prefix(b"\r\n")?;
    }
}

/// A handle on the container this process's live handles share, started when there is none.
pub async fn libsql_server() -> LibsqlServer {
    // Held across the start, so concurrent first handles start one container, not two.
    let mut shared = SHARED.lock().await;
    if let Some(sqld) = shared.upgrade() {
        return LibsqlServer { sqld };
    }
    let sqld = Arc::new(start(false).await);
    *shared = Arc::downgrade(&sqld);
    LibsqlServer { sqld }
}

/// A container of its own, for a test that could leave its server unable to answer.
pub async fn private_libsql_server() -> LibsqlServer {
    LibsqlServer {
        sqld: Arc::new(start(false).await),
    }
}

/// As `private_libsql_server`, with the admin API that `LibsqlServer::block_writes` needs.
pub async fn blockable_libsql_server() -> LibsqlServer {
    LibsqlServer {
        sqld: Arc::new(start(true).await),
    }
}

// A fresh Ed25519 key per container; sqld takes the raw public key, URL-safe and unpadded.
fn key() -> (Ed25519KeyPair, String) {
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).expect("an Ed25519 key");
    let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).expect("its own PKCS#8 parses");
    let public = URL_SAFE_NO_PAD.encode(key.public_key().as_ref());
    (key, public)
}

fn mint(key: &Ed25519KeyPair, claims: &serde_json::Value) -> String {
    let head = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
    let body = URL_SAFE_NO_PAD.encode(claims.to_string());
    let signed = format!("{head}.{body}");
    let signature = URL_SAFE_NO_PAD.encode(key.sign(signed.as_bytes()).as_ref());
    format!("{signed}.{signature}")
}

/// Starts the image labelled, memory-capped and published on loopback only, retried when its
/// host port turns out to be taken, and waits until it answers. `admin` also opens the admin API.
async fn start(admin: bool) -> Sqld {
    sweep_orphans().await;
    let (key, public) = key();
    let c = retry_start(|_| {
        let attempt = format!(
            "{}-{}",
            std::process::id(),
            NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed)
        );
        let mut image = GenericImage::new(SQLD_IMAGE, SQLD_TAG)
            .with_exposed_port(ContainerPort::Tcp(SQLD_PORT));
        if admin {
            image = image.with_exposed_port(ContainerPort::Tcp(ADMIN_PORT));
        }
        let mut request = image
            .with_env_var("SQLD_AUTH_JWT_KEY", public.clone())
            .with_label("dbento.role", "test")
            .with_label("dbento.pid", std::process::id().to_string())
            .with_label(ATTEMPT_LABEL, attempt.clone())
            .with_host_config_modifier(move |h| {
                h.memory = Some(512 << 20);
                let ports: &[&str] = if admin {
                    &["8080/tcp", "8081/tcp"]
                } else {
                    &["8080/tcp"]
                };
                loopback_only(h, ports);
            });
        if admin {
            let listen = format!("0.0.0.0:{ADMIN_PORT}");
            request = request.with_env_var("SQLD_ADMIN_LISTEN_ADDR", listen);
        }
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
            "cannot start the sqld test container: {e}\n\
             Rootless podman: set DOCKER_HOST=unix://$XDG_RUNTIME_DIR/podman/podman.sock"
        )
    });
    let port = c
        .get_host_port_ipv4(SQLD_PORT)
        .await
        .expect("no mapped sqld port");
    wait_ready(&c, "libsql", || answers_200(port)).await;
    let admin = if admin {
        let port = c.get_host_port_ipv4(ADMIN_PORT).await;
        Some(format!("127.0.0.1:{}", port.expect("no mapped admin port")))
    } else {
        None
    };
    Sqld {
        url: format!("http://127.0.0.1:{port}"),
        admin,
        id: c.id().to_owned(),
        key,
        _container: c,
    }
}

/// Ready once `GET /v3` answers 200, which sqld gives without a token.
async fn answers_200(port: u16) -> Result<(), String> {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    stream
        .write_all(b"GET /v3 HTTP/1.0\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    let mut head = [0u8; 12];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| e.to_string())?;
    if head.ends_with(b" 200") {
        Ok(())
    } else {
        Err(format!("not ready: {}", String::from_utf8_lossy(&head)))
    }
}

#[cfg(test)]
mod tests;
