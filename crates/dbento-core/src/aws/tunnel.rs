// Only the test seam builds the client until the DynamoDB driver dials through a link.
#![cfg_attr(not(test), allow(dead_code))]

//! An AWS HTTP client whose connections are channels opened through an SSH link: the endpoint's
//! name goes to the dialler unresolved, TLS is checked against that name, and nothing listens
//! locally.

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

use crate::ssh::stream::{DbStream, DialError};

type BoxError = Box<dyn StdError + Send + Sync>;

/// Opens a stream to `(host, port)`, the name resolved wherever the dialler sends it.
pub(crate) type DialFn =
    Arc<dyn Fn(String, u16) -> BoxFuture<'static, Result<DbStream, DialError>> + Send + Sync>;

type Hyper = Client<Bounded<HttpsConnector<Channels>>, SdkBody>;

/// The connect and read timeouts a connector was asked for.
type Timeouts = (Option<Duration>, Option<Duration>);

/// How long a pooled connection may sit idle before hyper drops it.
const POOL_IDLE: Duration = Duration::from_secs(30);

/// The system's trusted roots, loaded once: loading them can take hundreds of milliseconds.
static NATIVE_ROOTS: LazyLock<Vec<CertificateDer<'static>>> =
    LazyLock::new(|| rustls_native_certs::load_native_certs().certs);

/// The client for tests: `dial` stands in for the link, `extra_roots` adds a test CA.
#[cfg(test)]
pub(crate) fn tunnelled_client_with(
    dial: DialFn,
    extra_roots: Vec<CertificateDer<'static>>,
) -> SharedHttpClient {
    build(dial, extra_roots)
}

fn build(dial: DialFn, extra_roots: Vec<CertificateDer<'static>>) -> SharedHttpClient {
    SharedHttpClient::new(TunnelClient {
        dial,
        tls: Arc::new(tls_config(extra_roots)),
        connectors: Mutex::new(HashMap::new()),
    })
}

/// The direct client's TLS, so a tunnelled request looks the same on the wire: ring, the seven
/// AEAD suites smithy allows, native roots, and no ALPN, which keeps every request on HTTP/1.1.
fn tls_config(extra_roots: Vec<CertificateDer<'static>>) -> rustls::ClientConfig {
    let base = rustls::crypto::ring::default_provider();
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
                    read_timeout: key.1,
                })
            })
            .clone()
    }
}

struct TunnelConnector {
    client: Hyper,
    read_timeout: Option<Duration>,
}

impl fmt::Debug for TunnelConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TunnelConnector")
    }
}

impl HttpConnector for TunnelConnector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let request = match request.try_into_http1x() {
            Ok(request) => request,
            Err(e) => return HttpConnectorFuture::ready(Err(ConnectorError::user(e.into()))),
        };
        let sent = self.client.request(request);
        let read_timeout = self.read_timeout;
        HttpConnectorFuture::new(async move {
            // The read timeout bounds the whole exchange, as smithy's own client does.
            let response = match read_timeout {
                Some(limit) => match tokio::time::timeout(limit, sent).await {
                    Ok(result) => result,
                    Err(elapsed) => return Err(ConnectorError::timeout(elapsed.into())),
                },
                None => sent.await,
            };
            match response {
                Ok(response) => HttpResponse::try_from(response.map(SdkBody::from_body_1_x))
                    .map_err(|e| ConnectorError::other(e.into(), None)),
                Err(e) if in_chain::<ConnectTimedOut>(&e) => {
                    Err(ConnectorError::timeout(Box::new(e)))
                }
                Err(e) => Err(ConnectorError::io(Box::new(e))),
            }
        })
    }
}

/// Whether `error` or anything in its source chain is a `T`.
fn in_chain<T: StdError + 'static>(error: &(dyn StdError + 'static)) -> bool {
    std::iter::successors(Some(error), |&e| e.source()).any(|e| e.is::<T>())
}

/// The connector's own streams: each is whatever `dial` opens to the URI's host and port.
#[derive(Clone)]
struct Channels {
    dial: DialFn,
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
        Box::pin(async move {
            let Some(host) = host else {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "the URI has no host").into(),
                );
            };
            match dial(host, port).await {
                Ok(stream) => Ok(TokioIo::new(stream)),
                Err(DialError::Io(e)) => Err(e.into()),
                Err(DialError::Ssh(e)) => Err(io::Error::other(e.to_string()).into()),
            }
        })
    }
}

/// The connect timeout elapsed before the dial and the TLS handshake finished.
#[derive(Debug)]
struct ConnectTimedOut;

impl fmt::Display for ConnectTimedOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("connecting through the SSH link timed out")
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
