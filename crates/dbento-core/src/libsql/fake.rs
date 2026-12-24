//! Loopback HTTP/1.1 servers for the libsql tests: each accepted connection reads one request,
//! records it, writes a canned reply raw, and closes. `serve` answers in a fixed order, `routed`
//! by a function of the request.
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex};
use std::task::{Context, Waker};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::workspace::{ConnectionConfig, Workspace};

pub(crate) struct Fake {
    pub(crate) url: String,
    pub(crate) seen: tokio::task::JoinHandle<Vec<String>>,
}

pub(crate) async fn serve(replies: Vec<Vec<u8>>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen = tokio::spawn(async move {
        let mut seen = Vec::new();
        for reply in replies {
            let (mut s, _) = listener.accept().await.unwrap();
            seen.push(read_request(&mut s).await);
            s.write_all(&reply).await.unwrap();
            let _ = s.shutdown().await;
        }
        seen
    });
    Fake { url, seen }
}

/// One reply written in parts, each after its delay.
pub(crate) type Parts = Vec<(Duration, Vec<u8>)>;

pub(crate) fn at_once(bytes: Vec<u8>) -> Parts {
    vec![(Duration::ZERO, bytes)]
}

/// Every request a routed server saw, as its path and JSON body.
pub(crate) type Seen = Arc<Mutex<Vec<(String, serde_json::Value)>>>;

pub(crate) struct Routed {
    pub(crate) url: String,
    pub(crate) seen: Seen,
}

/// A loopback server that answers any number of connections, one request each, with
/// `answer(path, body)`; unlike `serve`, the order of requests need not be known.
pub(crate) async fn routed<F>(answer: F) -> Routed
where
    F: Fn(&str, &serde_json::Value) -> Parts + Send + Sync + 'static,
{
    serve_routed(answer, None).await
}

/// `routed`, except that every `/v3/cursor` reply waits until `gate` holds `true`, so a test can
/// act while a cursor request is in flight and no response head can have come.
pub(crate) async fn gated<F>(gate: watch::Receiver<bool>, answer: F) -> Routed
where
    F: Fn(&str, &serde_json::Value) -> Parts + Send + Sync + 'static,
{
    serve_routed(answer, Some(gate)).await
}

async fn serve_routed<F>(answer: F, gate: Option<watch::Receiver<bool>>) -> Routed
where
    F: Fn(&str, &serde_json::Value) -> Parts + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let answer = Arc::new(answer);
    let log = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let (answer, log) = (Arc::clone(&answer), Arc::clone(&log));
            let mut gate = gate.clone();
            tokio::spawn(async move {
                let request = read_request(&mut s).await;
                let path = request.split(' ').nth(1).unwrap_or("").to_owned();
                let body = request
                    .find("\r\n\r\n")
                    .and_then(|i| serde_json::from_str(&request[i + 4..]).ok())
                    .unwrap_or(serde_json::Value::Null);
                log.lock().unwrap().push((path.clone(), body.clone()));
                if let Some(gate) = gate.as_mut()
                    && path.ends_with("/v3/cursor")
                    && gate.wait_for(|open| *open).await.is_err()
                {
                    return;
                }
                for (delay, bytes) in answer(&path, &body) {
                    tokio::time::sleep(delay).await;
                    if s.write_all(&bytes).await.is_err() {
                        return;
                    }
                }
                let _ = s.shutdown().await;
            });
        }
    });
    Routed { url, seen }
}

/// One request's head and its content-length body, as text.
pub(crate) async fn read_request(s: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = s.read(&mut chunk).await.unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// A whole reply with a content length; `headers` lines each end in `\r\n`.
pub(crate) fn reply(status: &str, headers: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\n{headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// A chunked NDJSON reply, one chunk per line; without `end` the terminating chunk is missing.
pub(crate) fn chunked(lines: &[&str], end: bool) -> Vec<u8> {
    let mut out = b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\n\
        transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
        .to_vec();
    for line in lines {
        let l = format!("{line}\n");
        out.extend_from_slice(format!("{:x}\r\n{l}\r\n", l.len()).as_bytes());
    }
    if end {
        out.extend_from_slice(b"0\r\n\r\n");
    }
    out
}

/// A workspace holding one libsql connection `t` on `url` with no secret.
pub(crate) fn workspace(url: &str) -> Workspace {
    let text = format!(
        "dbento = 1\n[connections.t]\nengine = \"libsql\"\nurl = \"{url}\"\nsecret = \"none\"\n"
    );
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text).unwrap()
}

/// The connection `t` of `workspace(url)`.
pub(crate) fn conn(url: &str) -> ConnectionConfig {
    workspace(url).declared("t").unwrap().clone()
}

/// A chunked NDJSON reply whose head and first line arrive at once and each later line `gap`
/// after the one before, then the terminating chunk.
pub(crate) fn paced(lines: &[&str], gap: Duration) -> Parts {
    let mut parts = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let one = chunked(&[*line], false);
        let bytes = if i == 0 {
            one
        } else {
            one[one.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4..].to_vec()
        };
        parts.push((if i == 0 { Duration::ZERO } else { gap }, bytes));
    }
    parts.push((Duration::ZERO, b"0\r\n\r\n".to_vec()));
    parts
}

/// Whether `f` waits when polled with the task's turn all spent, though what it reads is there.
/// A timer beside a future that does not is never looked at while there is more to read.
pub(crate) fn gives_way<F: Future>(f: Pin<&mut F>) -> bool {
    let mut cx = Context::from_waker(Waker::noop());
    while pin!(tokio::task::coop::consume_budget())
        .poll(&mut cx)
        .is_ready()
    {}
    f.poll(&mut cx).is_pending()
}
