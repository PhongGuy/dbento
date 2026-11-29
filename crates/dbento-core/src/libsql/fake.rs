//! Loopback HTTP/1.1 servers for the libsql tests: each accepted connection reads one request,
//! records it, writes a canned reply raw, and closes.
use std::path::{Path, PathBuf};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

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
