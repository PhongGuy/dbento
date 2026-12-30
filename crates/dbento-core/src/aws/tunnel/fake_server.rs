//! A loopback HTTP/1.1 server for the tunnel tests, plain or TLS, recording what each request
//! carried, and a dial log that reaches it under any name.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use dbento_testkit::NamedTls;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;

use super::{AliveFn, DialFn};
use crate::ssh::stream::{DbStream, DialError};
use crate::{ConnectCause, ConnectError};

/// Every reply's body: valid DynamoDB JSON for ListTables and ExecuteStatement alike.
pub(crate) const BODY: &str = r#"{"TableNames":[],"Items":[]}"#;

/// What one request carried, as the server saw it.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub(crate) sni: Option<String>,
    pub(crate) alpn: Option<Vec<u8>>,
    pub(crate) request_line: String,
    // Read by the DynamoDB tests, which check what the SDK signed and asked for.
    pub(crate) target: Option<String>,
    pub(crate) authorization: Option<String>,
}

pub(crate) struct FakeServer {
    pub(crate) port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeServer {
    /// Listens on 127.0.0.1. With `tls` it presents that certificate and offers h2 and
    /// http/1.1 by ALPN. `keep_alive` false answers `connection: close`. `kill_after`
    /// `(n, flag)`: once n replies were sent, the next request sets `flag` false and its
    /// connection drops unanswered.
    pub(crate) async fn start(
        tls: Option<&NamedTls>,
        keep_alive: bool,
        kill_after: Option<(usize, Arc<AtomicBool>)>,
    ) -> FakeServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = tls.map(acceptor);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let served = Arc::new(AtomicUsize::new(0));
        let record = Arc::clone(&seen);
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let conn = Conn {
                    record: Arc::clone(&record),
                    served: Arc::clone(&served),
                    kill: kill_after.clone(),
                    keep_alive,
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(a) => {
                            let Ok(tls) = a.accept(tcp).await else { return };
                            let session = tls.get_ref().1;
                            let sni = session.server_name().map(str::to_owned);
                            let alpn = session.alpn_protocol().map(<[u8]>::to_vec);
                            conn.serve(tls, sni, alpn).await;
                        }
                        None => conn.serve(tcp, None, None).await,
                    }
                });
            }
        });
        FakeServer { port, seen }
    }

    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

struct Conn {
    record: Arc<Mutex<Vec<Seen>>>,
    served: Arc<AtomicUsize>,
    kill: Option<(usize, Arc<AtomicBool>)>,
    keep_alive: bool,
}

impl Conn {
    async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
        self,
        mut s: S,
        sni: Option<String>,
        alpn: Option<Vec<u8>>,
    ) {
        loop {
            let Some(head) = read_head(&mut s).await else {
                return;
            };
            let header = |name: &str| {
                head.lines().skip(1).find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case(name)
                        .then(|| v.trim().to_owned())
                })
            };
            let length = header("content-length")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0; length];
            if s.read_exact(&mut body).await.is_err() {
                return;
            }
            self.record.lock().unwrap().push(Seen {
                sni: sni.clone(),
                alpn: alpn.clone(),
                request_line: head.lines().next().unwrap_or_default().to_owned(),
                target: header("x-amz-target"),
                authorization: header("authorization"),
            });
            if let Some((after, alive)) = &self.kill
                && self.served.load(Ordering::SeqCst) >= *after
            {
                alive.store(false, Ordering::SeqCst);
                return;
            }
            self.served.fetch_add(1, Ordering::SeqCst);
            let close = if self.keep_alive {
                ""
            } else {
                "connection: close\r\n"
            };
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/x-amz-json-1.0\r\ncontent-length: {}\r\n{close}\r\n{BODY}",
                BODY.len()
            );
            if s.write_all(reply.as_bytes()).await.is_err() || !self.keep_alive {
                let _ = s.shutdown().await;
                return;
            }
        }
    }
}

async fn read_head<S: AsyncRead + Unpin>(s: &mut S) -> Option<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut byte).await.ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    String::from_utf8(head).ok()
}

fn acceptor(tls: &NamedTls) -> TlsAcceptor {
    let certs = CertificateDer::pem_slice_iter(tls.cert_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = PrivateKeyDer::from_pem_slice(tls.key_pem.as_bytes()).unwrap();
    let provider = Arc::new(crate::tls::ring_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    TlsAcceptor::from(Arc::new(config))
}

/// `tls`'s CA as roots for the client.
pub(crate) fn ca_roots(tls: &NamedTls) -> Vec<CertificateDer<'static>> {
    CertificateDer::pem_slice_iter(tls.ca_pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
}

/// A link that never closes.
pub(crate) fn up() -> AliveFn {
    Arc::new(|| true)
}

/// A link that is open while `flag` is set.
pub(crate) fn alive(flag: &Arc<AtomicBool>) -> AliveFn {
    let flag = Arc::clone(flag);
    Arc::new(move || flag.load(Ordering::SeqCst))
}

/// The cause of [`refusal`], one a server never gives, so a wrapper that drops it shows.
pub(crate) const REFUSAL_CAUSE: ConnectCause = ConnectCause::TimedOut {
    after: std::time::Duration::from_secs(7),
};

/// The refusal an SSH server gives for `host:port`, worded as `SshLink::channel` words it.
pub(crate) fn refusal(host: &str, port: u16) -> ConnectError {
    ConnectError::SshTunnel {
        message: format!(
            "the SSH server would not open a channel to {host}:{port} (resolved on the SSH server): administratively prohibited"
        ),
        cause: REFUSAL_CAUSE,
    }
}

/// Dial closures that record each `(host, port)` asked for and connect to a loopback port, or
/// refuse as an SSH server would while `refuse` is set.
#[derive(Clone, Default)]
pub(crate) struct Dials {
    log: Arc<Mutex<Vec<(String, u16)>>>,
    pub(crate) refuse: Arc<AtomicBool>,
}

impl Dials {
    pub(crate) fn to(&self, port: u16) -> DialFn {
        let (log, refuse) = (Arc::clone(&self.log), Arc::clone(&self.refuse));
        let dial: DialFn = Arc::new(move |host: String, p: u16| {
            log.lock().unwrap().push((host.clone(), p));
            let refused = refuse.load(Ordering::SeqCst);
            Box::pin(async move {
                if refused {
                    return Err(DialError::Route(refusal(&host, p)));
                }
                TcpStream::connect(("127.0.0.1", port))
                    .await
                    .map(DbStream::Tcp)
                    .map_err(DialError::Io)
            })
        });
        dial
    }

    pub(crate) fn dialled(&self) -> Vec<(String, u16)> {
        self.log.lock().unwrap().clone()
    }
}
