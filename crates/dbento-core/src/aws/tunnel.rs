//! An AWS HTTP client whose connections are dialled through an SSH link or a proxy: the
//! endpoint's name goes to the dialler unresolved, TLS is checked against that name, and nothing
//! listens locally.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpClient,
    SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use futures_util::future::BoxFuture;
use hyper::Uri;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use rustls::pki_types::CertificateDer;

use crate::ConnectError;
use crate::ssh::Dialer;
use crate::ssh::stream::{self, DbStream, DialError};

type BoxError = Box<dyn StdError + Send + Sync>;

/// Opens a stream to `(host, port)`, the name resolved wherever the dialler sends it.
pub(crate) type DialFn =
    Arc<dyn Fn(String, u16) -> BoxFuture<'static, Result<DbStream, DialError>> + Send + Sync>;

/// Whether the SSH link is still open.
pub(crate) type AliveFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// The link is closed. Its text names the route.
#[derive(Debug, thiserror::Error)]
#[error("the SSH tunnel closed ({})", ended_by(.route))]
pub(crate) struct TunnelDown {
    pub(crate) route: Vec<String>,
    /// Whether the request may have reached the server before the link closed.
    pub(crate) sent: bool,
}

fn ended_by(route: &[String]) -> String {
    if route.is_empty() {
        "the SSH server ended the connection".to_owned()
    } else {
        format!(
            "the SSH server or a jump host on the route via {} ended the connection",
            route.join(", ")
        )
    }
}

/// The SSH server refused one channel while the link stayed up, or the proxy refused a dial.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct TunnelRefused(pub(crate) ConnectError);

type Hyper = Client<Bounded<HttpsConnector<Channels>>, SdkBody>;

/// The connect and read timeouts a connector was asked for.
type Timeouts = (Option<Duration>, Option<Duration>);

/// How long a pooled connection may sit idle before hyper drops it.
const POOL_IDLE: Duration = Duration::from_secs(30);

/// The system's trusted roots, loaded once: loading them can take hundreds of milliseconds.
static NATIVE_ROOTS: LazyLock<Vec<CertificateDer<'static>>> =
    LazyLock::new(|| rustls_native_certs::load_native_certs().certs);

/// API traffic over `dialer` (an SSH link or a proxy); every connection is dialled through it.
/// Once an SSH link closes every request fails as the tunnel going down, naming its route; a
/// proxy has no link to lose, so it is always up and its refusals stay typed.
pub(crate) fn tunnelled_client(dialer: Dialer) -> SharedHttpClient {
    let link = link_of(&dialer);
    build(dial_over(dialer), link, Vec::new())
}

/// [`tunnelled_client`] for tests, with `extra_roots` added to the trusted CAs.
#[cfg(test)]
pub(crate) fn dialer_client_with(
    dialer: Dialer,
    extra_roots: Vec<CertificateDer<'static>>,
) -> SharedHttpClient {
    let link = link_of(&dialer);
    build(dial_over(dialer), link, extra_roots)
}

fn dial_over(dialer: Dialer) -> DialFn {
    Arc::new(move |host, port| {
        let dialer = dialer.clone();
        Box::pin(async move { stream::dial(&dialer, &host, port).await })
    })
}

fn link_of(dialer: &Dialer) -> Link {
    match dialer {
        Dialer::Ssh(link) => {
            let route = link.route().to_vec();
            let link = Arc::clone(link);
            Link {
                alive: Arc::new(move || !link.is_closed()),
                route,
            }
        }
        Dialer::Direct | Dialer::Proxy(_) => Link {
            alive: Arc::new(|| true),
            route: Vec::new(),
        },
    }
}

/// The client for tests: `dial` and `alive` stand in for the link, `extra_roots` adds a test CA.
#[cfg(test)]
pub(crate) fn tunnelled_client_with(
    dial: DialFn,
    alive: AliveFn,
    extra_roots: Vec<CertificateDer<'static>>,
) -> SharedHttpClient {
    build(
        dial,
        Link {
            alive,
            route: Vec::new(),
        },
        extra_roots,
    )
}

fn build(dial: DialFn, link: Link, extra_roots: Vec<CertificateDer<'static>>) -> SharedHttpClient {
    SharedHttpClient::new(TunnelClient {
        dial,
        link,
        tls: Arc::new(tls_config(extra_roots)),
        connectors: Mutex::new(HashMap::new()),
    })
}

/// The direct client's TLS, so a tunnelled request looks the same on the wire: ring, the seven
/// AEAD suites smithy allows, native roots, and no ALPN, which keeps every request on HTTP/1.1.
fn tls_config(extra_roots: Vec<CertificateDer<'static>>) -> rustls::ClientConfig {
    let base = crate::tls::ring_provider();
    let allowed = [
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
        rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
        rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        rustls::CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
    ];
    let cipher_suites = allowed
        .iter()
        .filter_map(|suite| {
            base.cipher_suites
                .iter()
                .find(|s| s.suite() == *suite)
                .copied()
        })
        .collect();
    let provider = Arc::new(rustls::crypto::CryptoProvider {
        cipher_suites,
        ..base
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(NATIVE_ROOTS.iter().cloned());
    roots.add_parsable_certificates(extra_roots);
    #[allow(clippy::expect_used)] // ring supports TLS 1.2 and 1.3
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports the safe default versions");
    builder.with_root_certificates(roots).with_no_client_auth()
}

/// One hyper client per pair of timeouts, so connectors the SDK asks for with the same settings
/// share one pool of channels.
struct TunnelClient {
    dial: DialFn,
    link: Link,
    tls: Arc<rustls::ClientConfig>,
    connectors: Mutex<HashMap<Timeouts, SharedHttpConnector>>,
}

impl fmt::Debug for TunnelClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TunnelClient")
    }
}

impl HttpClient for TunnelClient {
    fn http_connector(
        &self,
        settings: &HttpConnectorSettings,
        _: &RuntimeComponents,
    ) -> SharedHttpConnector {
        let key = (settings.connect_timeout(), settings.read_timeout());
        let mut connectors = self
            .connectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        connectors
            .entry(key)
            .or_insert_with(|| {
                let https = HttpsConnectorBuilder::new()
                    .with_tls_config((*self.tls).clone())
                    .https_or_http()
                    .enable_http1()
                    .wrap_connector(Channels {
                        dial: Arc::clone(&self.dial),
                        link: self.link.clone(),
                    });
                let client = Client::builder(TokioExecutor::new())
                    .pool_idle_timeout(POOL_IDLE)
                    .pool_timer(TokioTimer::new())
                    .build(Bounded {
                        inner: https,
                        limit: key.0,
                    });
                SharedHttpConnector::new(TunnelConnector {
                    client,
                    link: self.link.clone(),
                    read_timeout: key.1,
                })
            })
            .clone()
    }
}

struct TunnelConnector {
    client: Hyper,
    link: Link,
    read_timeout: Option<Duration>,
}

impl fmt::Debug for TunnelConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TunnelConnector")
    }
}

impl HttpConnector for TunnelConnector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        // A closed link fails at once, before a pooled channel or a dial is tried.
        if let Some(down) = self.link.down(false) {
            return HttpConnectorFuture::ready(Err(down));
        }
        let request = match request.try_into_http1x() {
            Ok(request) => request,
            Err(e) => return HttpConnectorFuture::ready(Err(ConnectorError::user(e.into()))),
        };
        let sent = self.client.request(request);
        let link = self.link.clone();
        let read_timeout = self.read_timeout;
        HttpConnectorFuture::new(async move {
            // The read timeout bounds the whole exchange, as smithy's own client does.
            let response = match read_timeout {
                Some(limit) => match tokio::time::timeout(limit, sent).await {
                    Ok(result) => result,
                    Err(elapsed) => {
                        return Err(link
                            .down(true)
                            .unwrap_or_else(|| ConnectorError::timeout(elapsed.into())));
                    }
                },
                None => sent.await,
            };
            match response {
                Ok(response) => HttpResponse::try_from(response.map(SdkBody::from_body_1_x))
                    .map_err(|e| ConnectorError::other(e.into(), None)),
                Err(e) => Err(link.classify(e)),
            }
        })
    }
}

/// What the connector knows of the SSH link: whether it is open, and the route to name if not.
#[derive(Clone)]
struct Link {
    alive: AliveFn,
    route: Vec<String>,
}

impl Link {
    /// The error for a closed link, which the SDK never retries, under a request that may have
    /// been `sent`; `None` while the link is open.
    fn down(&self, sent: bool) -> Option<ConnectorError> {
        (!(self.alive)()).then(|| ConnectorError::other(Box::new(self.tunnel_down(sent)), None))
    }

    fn tunnel_down(&self, sent: bool) -> TunnelDown {
        TunnelDown {
            route: self.route.clone(),
            sent,
        }
    }

    /// Link state decides first, so a refusal or a dropped channel from a link that just died
    /// reads as the tunnel closing. With the link up, hyper's error stays the source, keeping a
    /// `TunnelRefused` in the chain while the SDK retries it as an io error.
    fn classify(&self, e: hyper_util::client::legacy::Error) -> ConnectorError {
        if let Some(down) = self.down(!e.is_connect()) {
            down
        } else if in_chain::<ConnectTimedOut>(&e).is_some() {
            ConnectorError::timeout(Box::new(e))
        } else {
            ConnectorError::io(Box::new(e))
        }
    }
}

/// The first `T` along `error`'s source chain, `error` itself included.
pub(crate) fn in_chain<'a, T: StdError + 'static>(
    error: &'a (dyn StdError + 'static),
) -> Option<&'a T> {
    std::iter::successors(Some(error), |&e| e.source()).find_map(|e| e.downcast_ref::<T>())
}

/// The connector's own streams: each is whatever `dial` opens to the URI's host and port, or
/// nothing at all once the link has closed.
#[derive(Clone)]
struct Channels {
    dial: DialFn,
    link: Link,
}

impl tower_service::Service<Uri> for Channels {
    type Response = TokioIo<DbStream>;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<Self::Response, BoxError>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        // An IPv6 literal keeps its brackets in a URI but not as a host to dial.
        let host = uri
            .host()
            .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_owned());
        let https = uri.scheme_str() == Some("https");
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let dial = Arc::clone(&self.dial);
        let link = self.link.clone();
        Box::pin(async move {
            if !(link.alive)() {
                return Err(BoxError::from(link.tunnel_down(false)));
            }
            let Some(host) = host else {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "the URI has no host").into(),
                );
            };
            match dial(host, port).await {
                Ok(stream) => Ok(TokioIo::new(stream)),
                Err(DialError::Io(e)) => Err(e.into()),
                Err(DialError::Route(e)) => Err(BoxError::from(TunnelRefused(e))),
            }
        })
    }
}

/// The connect timeout elapsed before the dial and the TLS handshake finished.
#[derive(Debug)]
struct ConnectTimedOut;

impl fmt::Display for ConnectTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("connecting to the server timed out")
    }
}

impl StdError for ConnectTimedOut {}

/// Bounds a connector's whole call, dial and handshake together, by the connect timeout.
#[derive(Clone)]
struct Bounded<S> {
    inner: S,
    limit: Option<Duration>,
}

impl<S> tower_service::Service<Uri> for Bounded<S>
where
    S: tower_service::Service<Uri, Error = BoxError>,
    S::Future: Send + 'static,
    S::Response: Send + 'static,
{
    type Response = S::Response;
    type Error = BoxError;
    type Future = BoxFuture<'static, Result<S::Response, BoxError>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let connecting = self.inner.call(uri);
        let limit = self.limit;
        Box::pin(async move {
            match limit {
                Some(limit) => tokio::time::timeout(limit, connecting)
                    .await
                    .map_err(|_| BoxError::from(ConnectTimedOut))?,
                None => connecting.await,
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod fake_server;
#[cfg(test)]
mod tests;
