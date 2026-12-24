//! A loopback proxy in front of a test database that can hold back the server's answers, so a
//! test decides what the MCP server has heard when its client cancels.
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// A Postgres CancelRequest's length and code, its first eight bytes.
const PG_CANCEL: [u8; 8] = [0, 0, 0, 16, 0x04, 0xd2, 0x16, 0x2e];
/// How long a wait on the proxy may last before the test fails.
const WAIT: Duration = Duration::from_secs(20);

struct Shared {
    holding: watch::Sender<bool>,
    /// Postgres cancel requests handed to the server.
    cancels: watch::Sender<usize>,
}

/// The proxy. A hold covers only connections opened before it, so a cancel sent on a new one
/// still gets through.
pub struct HoldProxy {
    /// The local port to connect to.
    pub port: u16,
    shared: Arc<Shared>,
}

impl HoldProxy {
    /// Starts a proxy to `host:port` that passes everything on.
    pub async fn start(host: &str, port: u16) -> HoldProxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let local = listener.local_addr().expect("local address").port();
        let shared = Arc::new(Shared {
            holding: watch::Sender::new(false),
            cancels: watch::Sender::new(0),
        });
        let (state, host) = (Arc::clone(&shared), host.to_owned());
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let holdable = !*state.holding.borrow();
                let server = TcpStream::connect((host.as_str(), port))
                    .await
                    .expect("the database answers");
                let (from_client, to_client) = client.into_split();
                let (from_server, to_server) = server.into_split();
                tokio::spawn(requests(from_client, to_server, Arc::clone(&state)));
                tokio::spawn(answers(
                    from_server,
                    to_client,
                    Arc::clone(&state),
                    holdable,
                ));
            }
        });
        HoldProxy {
            port: local,
            shared,
        }
    }

    /// Holds the server's bytes on every open connection from now on.
    pub fn hold(&self) {
        self.shared.holding.send_replace(true);
    }

    /// Passes on what is held and everything after it.
    pub fn release(&self) {
        self.shared.holding.send_replace(false);
    }

    /// Waits until a Postgres cancel request has been handed to the server.
    pub async fn cancel_passed(&self) {
        let mut seen = self.shared.cancels.subscribe();
        let passed = tokio::time::timeout(WAIT, seen.wait_for(|n| *n > 0)).await;
        assert!(matches!(passed, Ok(Ok(_))), "no cancel request passed");
    }
}

/// Carries the client's bytes to the server, counting the cancel requests.
async fn requests(mut client: OwnedReadHalf, mut server: OwnedWriteHalf, shared: Arc<Shared>) {
    let mut chunk = [0; 8192];
    while let Ok(n @ 1..) = client.read(&mut chunk).await {
        let part = &chunk[..n];
        if server.write_all(part).await.is_err() {
            return;
        }
        if part.starts_with(&PG_CANCEL) {
            shared.cancels.send_modify(|n| *n += 1);
        }
    }
}

/// Carries the server's bytes to the client, keeping them back while a hold covers it.
async fn answers(
    mut server: OwnedReadHalf,
    mut client: OwnedWriteHalf,
    shared: Arc<Shared>,
    holdable: bool,
) {
    let mut holding = shared.holding.subscribe();
    let (mut kept, mut chunk, mut over) = (Vec::new(), [0; 8192], false);
    loop {
        tokio::select! {
            read = server.read(&mut chunk), if !over => match read {
                Ok(n @ 1..) => kept.extend_from_slice(&chunk[..n]),
                _ => over = true,
            },
            _ = holding.changed() => {}
        }
        if holdable && *holding.borrow_and_update() {
            continue;
        }
        if client.write_all(&kept).await.is_err() || over {
            return;
        }
        kept.clear();
    }
}
