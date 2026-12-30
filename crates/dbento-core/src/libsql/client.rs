//! The Hrana 3 HTTP/1.1 transport: one origin, a bearer token, and a single idle connection that
//! pipelines reuse. Requests never follow a redirect, and no error ever carries a request header.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1::{self, SendRequest};
use hyper::header::{self, HeaderValue};
use hyper::{Method, Request, Response};
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use serde_json::Value;
use tokio::task::coop::consume_budget;
use tokio_rustls::TlsConnector;

use crate::libsql::cursor::Cursor;
use crate::postgres::rustls_config;
use crate::session::{ConnectReason, dial_cause};
use crate::ssh::Dialer;
use crate::ssh::stream::{DialError, dial};
use crate::workspace::ConnectionConfig;
use crate::{CaPem, ConnectError, Secret};

/// The largest NDJSON line or pipeline body read into memory.
pub(crate) const MAX_LINE: usize = 256 << 20;
/// How long a pipeline Dbento sends on its own may take, from dial to the last body byte.
pub(crate) const CALL_BOUND: Duration = Duration::from_secs(30);
/// The most body text an error quotes.
const EXCERPT_CHARS: usize = 200;

/// Where a libsql connection's requests go: the `url`'s scheme, host and port, and its path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Origin {
    /// `libsql` and `https`: true.
    pub(crate) tls: bool,
    /// Lowercased; IPv6 without brackets.
    pub(crate) host: String,
    /// The scheme's default filled in.
    pub(crate) port: u16,
    /// The path without trailing slashes; "" for none.
    pub(crate) prefix: String,
}

impl Origin {
    /// The origin of `url`, reading `libsql://` as `https://`; `None` for any other scheme.
    pub(crate) fn of(url: &str) -> Option<Origin> {
        let text = url.trim();
        let text = match text.get(..9) {
            Some(head) if head.eq_ignore_ascii_case("libsql://") => {
                format!("https://{}", text.get(9..).unwrap_or_default())
            }
            Some(_) | None => text.to_owned(),
        };
        let parsed = url::Url::parse(&text).ok()?;
        let tls = match parsed.scheme() {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        let host = parsed.host_str()?;
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host)
            .to_ascii_lowercase();
        Some(Origin {
            tls,
            host,
            port: parsed.port_or_known_default()?,
            prefix: parsed.path().trim_end_matches('/').to_owned(),
        })
    }

    /// `host:port`, an IPv6 host in brackets.
    pub(crate) fn address(&self) -> String {
        format!("{}:{}", self.bracketed(), self.port)
    }

    /// Whether `url` names the same scheme, host and port; its path does not matter.
    pub(crate) fn same_as(&self, url: &str) -> bool {
        Origin::of(url)
            .is_some_and(|o| o.tls == self.tls && o.host == self.host && o.port == self.port)
    }

    /// `scheme://host:port[prefix]`, the form the workspace's canonical origin takes.
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests read it"))]
    pub(crate) fn canonical(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}{}", self.address(), self.prefix)
    }

    fn bracketed(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// The `Host` header: the port only when it is not the scheme's default.
    fn host_header(&self) -> String {
        if self.port == if self.tls { 443 } else { 80 } {
            self.bracketed()
        } else {
            self.address()
        }
    }
}

/// Why an HTTP exchange failed. No variant ever holds a request header.
#[derive(Debug)]
pub(crate) enum HttpError {
    /// The server answered with a status other than 200.
    Status {
        status: u16,
        excerpt: String,
        error: Option<String>,
        code: Option<String>,
        location: Option<String>,
    },
    /// The socket failed; `refused` when nothing accepted the connection.
    Io { refused: bool, message: String },
    /// The TLS handshake failed.
    Tls(String),
    /// The answer was not the HTTP or Hrana the client expects.
    Protocol(String),
}

impl HttpError {
    /// `excerpt`: at most 200 chars of `body`; `error`: its JSON `error` or `message` field; `code`:
    /// its JSON `code`. Each has `token` replaced by `<token>`.
    pub(crate) fn status(
        status: u16,
        body: &[u8],
        location: Option<String>,
        token: Option<&str>,
    ) -> HttpError {
        let json: Option<Value> = serde_json::from_slice(body).ok();
        let field = |key: &str| {
            json.as_ref()
                .and_then(|v| v.get(key))
                .and_then(Value::as_str)
                .map(|s| quote(s, token))
        };
        HttpError::Status {
            status,
            excerpt: quote(&String::from_utf8_lossy(body), token),
            error: field("error").or_else(|| field("message")),
            code: field("code"),
            location: location.map(|l| quote(&l, token)),
        }
    }
}

/// Server text fit to quote: the token redacted first, so no cut can leave part of it.
pub(crate) fn quote(text: &str, token: Option<&str>) -> String {
    let text = match token {
        Some(t) if !t.is_empty() => text.replace(t, "<token>"),
        Some(_) | None => text.to_owned(),
    };
    text.chars().take(EXCERPT_CHARS).collect()
}

/// A pipeline's answer: the stream's next baton and one result per request.
pub(crate) struct Pipeline {
    pub(crate) baton: Option<String>,
    pub(crate) results: Vec<StreamResult>,
}

/// One request's result; `Ok` holds its `response`.
#[derive(Debug)]
pub(crate) enum StreamResult {
    Ok(Value),
    Error { code: String, message: String },
}

/// A cursor request handed to a connection, resolving at its response head. It owns the
/// connection, whose task goes on writing the request and reading the head with no one polling.
pub(crate) type Head = Pin<Box<dyn Future<Output = Result<Cursor, HeadError>> + Send>>;

/// Why a `Head` gave no cursor.
pub(crate) enum HeadError {
    /// The idle connection was closed before it took the request: nothing reached the server.
    Unsent(UnsentRequest),
    Http(HttpError),
}

/// A request that never left; it holds the auth header, so it has no `Debug`.
pub(crate) struct UnsentRequest(Box<Request<Full<Bytes>>>);

/// The error for a request that a fresh connection also refused to take.
pub(crate) fn unsent() -> HttpError {
    HttpError::Io {
        refused: false,
        message: "the connection closed before it took the request".to_owned(),
    }
}

/// A live HTTP/1.1 connection; dropping it aborts the task that drives its socket, which closes it.
pub(crate) struct Conn {
    sender: SendRequest<Full<Bytes>>,
    _driver: AbortOnDrop,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The client of one libsql connection. It holds the token, so it has no `Debug`.
pub(crate) struct Client {
    origin: Origin,
    token: Option<Secret>,
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Shared with each cursor, which parks its connection here once its body is read.
    idle: Arc<Mutex<Option<Conn>>>,
    max_line: usize,
}

impl Client {
    /// The client for `conn`'s `url`, with TLS set up for `https`; nothing is dialled yet.
    pub(crate) fn new(
        conn: &ConnectionConfig,
        token: Option<&Secret>,
        ca: Option<&CaPem>,
    ) -> Result<Client, ConnectError> {
        let origin = conn.url().and_then(Origin::of).ok_or_else(|| {
            ConnectError::open("the connection has no http, https or libsql `url`")
        })?;
        // `rustls_config` names `conn.host()`, which a libsql connection lacks: name the url's host.
        let tls = if origin.tls {
            let config = rustls_config(conn, ca, None).map_err(|mut e| {
                if let ConnectError::Tls { host, .. } | ConnectError::TlsFile { host, .. } = &mut e
                {
                    host.clone_from(&origin.host);
                }
                e
            })?;
            Some(Arc::new(config))
        } else {
            None
        };
        Ok(Client {
            origin,
            token: token.filter(|t| !t.expose().is_empty()).cloned(),
            tls,
            idle: Arc::new(Mutex::new(None)),
            max_line: MAX_LINE,
        })
    }

    pub(crate) fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The same client with a smaller line cap, so tests can reach it.
    #[cfg(test)]
    pub(crate) fn with_max_line(mut self, max: usize) -> Client {
        self.max_line = max;
        self
    }

    /// POST `{"baton", "batch": {"steps": [{"stmt": {"sql", "want_rows": true}}]}}` to
    /// `<prefix>/v3/cursor` and wait for its head, redialling once if an idle connection was
    /// closed before it took the request. Unbounded: callers bound it.
    #[cfg(test)]
    pub(crate) async fn cursor(&self, baton: Option<&str>, sql: &str) -> Result<Cursor, HttpError> {
        let mut head = self.send_cursor(baton, sql).await?;
        let mut redialled = false;
        loop {
            match head.await {
                Ok(cursor) => return Ok(cursor),
                Err(HeadError::Http(e)) => return Err(e),
                Err(HeadError::Unsent(request)) if !redialled => {
                    redialled = true;
                    head = self.resend_cursor(request).await?;
                }
                Err(HeadError::Unsent(_)) => return Err(unsent()),
            }
        }
    }

    /// Hands the cursor request to a connection and returns its `Head` at once: from here the
    /// request may reach the server, and whoever holds the `Head` owns its answer.
    pub(crate) async fn send_cursor(
        &self,
        baton: Option<&str>,
        sql: &str,
    ) -> Result<Head, HttpError> {
        let body = serde_json::json!({
            "baton": baton,
            "batch": {"steps": [{"stmt": {"sql": sql, "want_rows": true}}]},
        });
        let request = self.request("v3/cursor", body.to_string().into_bytes())?;
        if let Some(mut conn) = self.idle() {
            let sent = conn.sender.try_send_request(request);
            let answer = async move {
                sent.await.map_err(|mut e| match e.take_message() {
                    Some(request) => HeadError::Unsent(UnsentRequest(Box::new(request))),
                    None => HeadError::Http(hyper_error(&e.into_error())),
                })
            };
            return Ok(Box::pin(self.head(conn, answer)));
        }
        self.resend_cursor(UnsentRequest(Box::new(request))).await
    }

    /// Sends a cursor request that never left on a newly dialled connection.
    pub(crate) async fn resend_cursor(&self, request: UnsentRequest) -> Result<Head, HttpError> {
        let mut conn = self.dial().await?;
        let sent = conn.sender.send_request(*request.0);
        let answer = async move { sent.await.map_err(|e| HeadError::Http(hyper_error(&e))) };
        Ok(Box::pin(self.head(conn, answer)))
    }

    /// The cursor behind `answer`'s response head; a non-200 head is read whole and becomes
    /// `HttpError::Status`. It owns everything it needs, so it can outlive the call that sent it.
    fn head<A>(
        &self,
        conn: Conn,
        answer: A,
    ) -> impl Future<Output = Result<Cursor, HeadError>> + Send + use<A>
    where
        A: Future<Output = Result<Response<Incoming>, HeadError>> + Send + 'static,
    {
        let idle = Arc::clone(&self.idle);
        let origin = self.origin.clone();
        let max_line = self.max_line;
        let token = self.token.clone();
        async move {
            let response = answer.await?;
            let status = response.status().as_u16();
            if status != 200 {
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let bytes = read_all(response.into_body())
                    .await
                    .map_err(HeadError::Http)?;
                park(&idle, conn);
                let token = token.as_ref().map(Secret::expose);
                return Err(HeadError::Http(HttpError::status(
                    status, &bytes, location, token,
                )));
            }
            Ok(Cursor::new(
                response.into_body(),
                conn,
                idle,
                origin,
                max_line,
                token,
            ))
        }
    }

    /// POST `{baton, requests}` to `<prefix>/v3/pipeline`, within CALL_BOUND.
    pub(crate) async fn pipeline(
        &self,
        baton: Option<&str>,
        requests: &[Value],
    ) -> Result<Pipeline, HttpError> {
        let call = self.pipeline_unbounded(baton, requests);
        tokio::time::timeout(CALL_BOUND, call)
            .await
            .unwrap_or_else(|_| {
                Err(HttpError::Io {
                    refused: false,
                    message: format!(
                        "the server did not answer within {} s",
                        CALL_BOUND.as_secs()
                    ),
                })
            })
    }

    async fn pipeline_unbounded(
        &self,
        baton: Option<&str>,
        requests: &[Value],
    ) -> Result<Pipeline, HttpError> {
        let body = serde_json::json!({"baton": baton, "requests": requests});
        let (conn, response) = self
            .post("v3/pipeline", body.to_string().into_bytes())
            .await?;
        let status = response.status().as_u16();
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let bytes = read_all(response.into_body()).await?;
        self.keep(conn);
        if status != 200 {
            return Err(HttpError::status(status, &bytes, location, self.token()));
        }
        self.answer(&bytes)
    }

    /// A 200 pipeline body: its baton, a `base_url` that stays on this origin, and its results.
    fn answer(&self, bytes: &[u8]) -> Result<Pipeline, HttpError> {
        let not_hrana =
            |why: String| HttpError::Protocol(format!("the answer is not a Hrana pipeline: {why}"));
        let json: Value = serde_json::from_slice(bytes).map_err(|e| not_hrana(e.to_string()))?;
        if let Some(base) = json.get("base_url").and_then(Value::as_str)
            && !self.origin.same_as(base)
        {
            return Err(HttpError::Protocol(format!(
                "the server moved the stream to another origin: {}",
                quote(base, self.token())
            )));
        }
        let baton = json.get("baton").and_then(Value::as_str).map(str::to_owned);
        let results = json
            .get("results")
            .and_then(Value::as_array)
            .ok_or_else(|| not_hrana("no `results`".to_owned()))?
            .iter()
            .map(|r| match r.get("type").and_then(Value::as_str) {
                Some("ok") => Ok(StreamResult::Ok(
                    r.get("response").cloned().unwrap_or(Value::Null),
                )),
                Some("error") => {
                    let error = r.get("error");
                    let text = |key: &str| {
                        error
                            .and_then(|e| e.get(key))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    Ok(StreamResult::Error {
                        code: quote(&text("code"), self.token()),
                        message: quote(&text("message"), self.token()),
                    })
                }
                Some(_) | None => Err(not_hrana("a result is neither `ok` nor `error`".to_owned())),
            })
            .collect::<Result<_, _>>()?;
        Ok(Pipeline { baton, results })
    }

    fn token(&self) -> Option<&str> {
        self.token.as_ref().map(Secret::expose)
    }

    /// POSTs JSON to `<prefix>/<path>` and returns the response head with the connection carrying
    /// its body. An idle connection the server closed before taking the request is redialled once.
    pub(crate) async fn post(
        &self,
        path: &str,
        body: Vec<u8>,
    ) -> Result<(Conn, Response<Incoming>), HttpError> {
        let request = self.request(path, body)?;
        if let Some(mut conn) = self.idle() {
            match conn.sender.try_send_request(request).await {
                Ok(response) => return Ok((conn, response)),
                Err(mut e) => match e.take_message() {
                    Some(request) => return self.send_fresh(request).await,
                    None => return Err(hyper_error(&e.into_error())),
                },
            }
        }
        self.send_fresh(request).await
    }

    async fn send_fresh(
        &self,
        request: Request<Full<Bytes>>,
    ) -> Result<(Conn, Response<Incoming>), HttpError> {
        let mut conn = self.dial().await?;
        let response = conn
            .sender
            .send_request(request)
            .await
            .map_err(|e| hyper_error(&e))?;
        Ok((conn, response))
    }

    fn request(&self, path: &str, body: Vec<u8>) -> Result<Request<Full<Bytes>>, HttpError> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(format!("{}/{path}", self.origin.prefix))
            .header(header::HOST, self.origin.host_header())
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(token) = self.token() {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                HttpError::Protocol("the auth token is not a valid header value".to_owned())
            })?;
            value.set_sensitive(true);
            request = request.header(header::AUTHORIZATION, value);
        }
        request.body(Full::new(Bytes::from(body))).map_err(|_| {
            HttpError::Protocol(format!(
                "`{}` is not a valid request path",
                self.origin.prefix
            ))
        })
    }

    /// The idle connection when it still looks usable.
    fn idle(&self) -> Option<Conn> {
        let conn = self
            .idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()?;
        (!conn.sender.is_closed()).then_some(conn)
    }

    /// Puts a connection whose body was read to its end back into the idle slot.
    pub(crate) fn keep(&self, conn: Conn) {
        park(&self.idle, conn);
    }

    /// A new connection: TCP, then TLS for `https` (no ALPN, so the server stays on HTTP/1.1).
    async fn dial(&self) -> Result<Conn, HttpError> {
        let stream = dial(&Dialer::Direct, &self.origin.host, self.origin.port)
            .await
            .map_err(|e| match e {
                DialError::Io(e) => HttpError::Io {
                    refused: dial_cause(&e) == ConnectReason::NothingListens,
                    message: e.to_string(),
                },
                DialError::Route(e) => HttpError::Io {
                    refused: false,
                    message: e.to_string(),
                },
            })?;
        let Some(config) = &self.tls else {
            return handshake(TokioIo::new(stream)).await;
        };
        let name = ServerName::try_from(self.origin.host.clone())
            .map_err(|e| HttpError::Tls(e.to_string()))?;
        let stream = TlsConnector::from(Arc::clone(config))
            .connect(name, stream)
            .await
            .map_err(|e| {
                HttpError::Tls(
                    e.get_ref()
                        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                        .map_or_else(|| e.to_string(), ToString::to_string),
                )
            })?;
        handshake(TokioIo::new(stream)).await
    }
}

/// Puts a connection whose body was read to its end into `slot`, unless the server closed it.
pub(crate) fn park(slot: &Mutex<Option<Conn>>, conn: Conn) {
    if !conn.sender.is_closed() {
        *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(conn);
    }
}

async fn handshake<I>(io: I) -> Result<Conn, HttpError>
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (sender, connection) = http1::handshake(io).await.map_err(|e| hyper_error(&e))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(Conn {
        sender,
        _driver: AbortOnDrop(driver),
    })
}

/// A whole body, refused past `MAX_LINE`.
async fn read_all(mut body: Incoming) -> Result<Vec<u8>, HttpError> {
    let mut bytes = Vec::new();
    loop {
        // Frames already received would otherwise hide the caller's timer.
        consume_budget().await;
        let Some(frame) = body.frame().await else {
            return Ok(bytes);
        };
        let frame = frame.map_err(|e| hyper_error(&e))?;
        if let Ok(data) = frame.into_data() {
            if bytes.len() + data.len() > MAX_LINE {
                return Err(HttpError::Protocol(format!(
                    "the answer is longer than {} MiB",
                    MAX_LINE >> 20
                )));
            }
            bytes.extend_from_slice(&data);
        }
    }
}

/// An unparsable answer is `Protocol`; anything else failed on the socket.
fn hyper_error(e: &hyper::Error) -> HttpError {
    if e.is_parse() {
        HttpError::Protocol(e.to_string())
    } else {
        HttpError::Io {
            refused: dial_cause(e) == ConnectReason::NothingListens,
            message: e.to_string(),
        }
    }
}

#[cfg(test)]
mod tests;
