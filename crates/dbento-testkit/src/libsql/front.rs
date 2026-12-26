//! A loopback relay in front of a sqld container that hands every request to the test, which
//! passes it on, answers it itself, or holds it.

use std::future::Future;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;

use super::{LibsqlServer, STEP_LIMIT, exchange};

/// The relay, listening on 127.0.0.1 until dropped.
pub struct LibsqlFront {
    url: String,
    task: AbortHandle,
}

impl LibsqlFront {
    /// Listens in front of `server`; `answer` decides what becomes of each request, and one it
    /// drops loses its connection with no answer.
    pub async fn start<F, A>(server: &LibsqlServer, answer: F) -> LibsqlFront
    where
        F: Fn(LibsqlCall) -> A + Send + Sync + 'static,
        A: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the relay");
        let here = listener.local_addr().expect("the relay's address");
        let upstream = server.url().trim_start_matches("http://").to_owned();
        let answer = Arc::new(answer);
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (answer, upstream) = (Arc::clone(&answer), upstream.clone());
                tokio::spawn(async move {
                    if let Some(call) = LibsqlCall::read(client, upstream).await {
                        answer(call).await;
                    }
                });
            }
        })
        .abort_handle();
        LibsqlFront {
            url: format!("http://{here}"),
            task,
        }
    }

    /// The relay's own `http://127.0.0.1:<port>`.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// `server.connection_toml`, pointed at the relay.
    pub fn connection_toml(&self, server: &LibsqlServer, name: &str) -> String {
        server
            .connection_toml(name, "")
            .replace(server.url(), &self.url)
    }
}

impl Drop for LibsqlFront {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// One request held by the relay, on a connection of its own.
pub struct LibsqlCall {
    head: String,
    body: String,
    upstream: String,
    client: TcpStream,
}

impl LibsqlCall {
    /// Reads one request; `None` when the client hung up before its end.
    async fn read(mut client: TcpStream, upstream: String) -> Option<LibsqlCall> {
        let mut bytes = Vec::new();
        let mut chunk = [0; 4096];
        loop {
            let read = client.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            bytes.extend_from_slice(&chunk[..read]);
            let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8(bytes[..at].to_vec()).ok()?;
            let length = head
                .to_ascii_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            if bytes.len() < at + 4 + length {
                continue;
            }
            let body = String::from_utf8(bytes[at + 4..].to_vec()).ok()?;
            return Some(LibsqlCall {
                head,
                body,
                upstream,
                client,
            });
        }
    }

    /// Whether it runs a statement as a cursor whose text contains `sql`.
    pub fn runs(&self, sql: &str) -> bool {
        let line = self.head.lines().next().unwrap_or_default();
        line.contains("/v3/cursor ") && self.body.contains(sql)
    }

    /// Whether it only asks what a statement whose text contains `sql` is, without running it.
    pub fn describes(&self, sql: &str) -> bool {
        self.body.contains("\"describe\"") && self.body.contains(sql)
    }

    /// Runs the request on the server and gives its whole raw answer, sending the client nothing.
    pub async fn fetch(&self) -> Vec<u8> {
        // Asked to close, the server ends its answer with the connection but does not say so. The
        // client must be told, or it may send its next request on a socket about to close.
        let head = self.head.replacen("\r\n", "\r\nconnection: close\r\n", 1);
        let request = format!("{head}\r\n\r\n{}", self.body);
        let mut answer = exchange(&self.upstream, request.as_bytes(), STEP_LIMIT).await;
        let status = answer.windows(2).position(|w| w == b"\r\n");
        let at = status.expect("an answer has a status line") + 2;
        answer.splice(at..at, *b"connection: close\r\n");
        answer
    }

    /// Sends the client raw answer bytes; a client that has gone is ignored.
    pub async fn send(&mut self, bytes: &[u8]) {
        let _ = self.client.write_all(bytes).await;
    }

    /// Passes the request on and its answer back.
    pub async fn pass(mut self) {
        let answer = self.fetch().await;
        self.send(&answer).await;
    }

    /// Answers `502 Bad Gateway` itself, so the server never sees the request.
    pub async fn bad_gateway(mut self) {
        self.send(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await;
    }
}
