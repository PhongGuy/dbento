//! Postgres fixtures whose session goes through a TCP proxy.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use dbento_core::Workspace;
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};

use super::{PgFixture, pg_fixture};

/// How long the proxy holds a cancel request before it reaches the server.
const CANCEL_DELAY: Duration = Duration::from_millis(150);

/// A TCP proxy to `host:port` on a free local port. The first connection, the session's,
/// passes at once; every later one is a cancel request and reaches the server only after
/// `CANCEL_DELAY`, so a cancel that is not waited for lands on whatever runs next.
async fn delaying_proxy(host: String, port: u16) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut first = true;
        while let Ok((mut client, _)) = listener.accept().await {
            let delay = if std::mem::take(&mut first) {
                Duration::ZERO
            } else {
                CANCEL_DELAY
            };
            let host = host.clone();
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                if let Ok(mut server) = TcpStream::connect((host.as_str(), port)).await {
                    let _ = copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    local
}

/// Points the fixture's connection `pg` at the proxy on local port `local`.
pub fn route_through(fx: &mut PgFixture, local: u16) {
    let (host, port) = (fx.db.host(), fx.db.port());
    let direct = format!("host = \"{host}\"\nport = {port}\n");
    let toml = fx.db.connection_toml("pg", "");
    assert!(toml.contains(&direct), "{toml}");
    let toml = toml.replace(&direct, &format!("host = \"127.0.0.1\"\nport = {local}\n"));
    std::fs::write(
        fx.dir.path().join("dbento.toml"),
        format!("dbento = 1\n{toml}"),
    )
    .unwrap();
    fx.ws = Workspace::open(fx.dir.path()).unwrap();
}

/// A Postgres fixture whose connection `pg` goes through `delaying_proxy`.
pub async fn proxied_fixture() -> PgFixture {
    let mut fx = pg_fixture("").await;
    let local = delaying_proxy(fx.db.host().to_owned(), fx.db.port()).await;
    route_through(&mut fx, local);
    fx
}

/// What a proxy does with the cancel connections that follow the session's.
#[derive(Debug, Clone, Copy)]
pub enum Cancels {
    /// Accepts them and never answers, nor passes them on.
    Swallowed,
    /// Refuses them, since nothing listens any more.
    Refused,
}

/// A Postgres fixture whose connection `pg` goes through a proxy that treats every later
/// connection as `cancels` says. It serves one session.
pub async fn uncancellable_fixture(cancels: Cancels) -> PgFixture {
    let mut fx = pg_fixture("").await;
    let (host, port) = (fx.db.host().to_owned(), fx.db.port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut client, _) = listener.accept().await.unwrap();
        let mut server = TcpStream::connect((host, port)).await.unwrap();
        tokio::spawn(async move {
            let _ = copy_bidirectional(&mut client, &mut server).await;
        });
        let mut held = Vec::new();
        while let Cancels::Swallowed = cancels {
            held.push(listener.accept().await);
        }
    });
    route_through(&mut fx, local);
    fx
}

/// How long `late_ready_fixture` holds back what follows a `BEGIN`'s CommandComplete.
pub const READY_DELAY: Duration = Duration::from_millis(200);

/// A Postgres fixture whose connection `pg` goes through a proxy that passes the CommandComplete
/// of a `BEGIN` at once and its ReadyForQuery only after `READY_DELAY`. The flag is set once it
/// has held one back. Later connections, the cancels, pass untouched.
pub async fn late_ready_fixture() -> (PgFixture, Arc<AtomicBool>) {
    const COMPLETE: &[u8] = b"C\0\0\0\x0aBEGIN\0";
    const READY: &[u8] = b"Z\0\0\0\x05T";
    let mut fx = pg_fixture("").await;
    let (host, port) = (fx.db.host().to_owned(), fx.db.port());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap().port();
    let held_back = Arc::new(AtomicBool::new(false));
    let held = Arc::clone(&held_back);
    tokio::spawn(async move {
        let (client, _) = listener.accept().await.unwrap();
        let server = TcpStream::connect((host.as_str(), port)).await.unwrap();
        let (mut from_client, mut to_client) = client.into_split();
        let (mut from_server, mut to_server) = server.into_split();
        tokio::spawn(async move {
            let _ = copy(&mut from_client, &mut to_server).await;
        });
        tokio::spawn(async move {
            let both = [COMPLETE, READY].concat();
            let mut chunk = [0; 8192];
            while let Ok(n @ 1..) = from_server.read(&mut chunk).await {
                let mut rest = &chunk[..n];
                if let Some(at) = rest.windows(both.len()).position(|w| w == both) {
                    let (first, late) = rest.split_at(at + COMPLETE.len());
                    if to_client.write_all(first).await.is_err() {
                        return;
                    }
                    held.store(true, Ordering::SeqCst);
                    tokio::time::sleep(READY_DELAY).await;
                    rest = late;
                }
                if to_client.write_all(rest).await.is_err() {
                    return;
                }
            }
        });
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = TcpStream::connect((host.as_str(), port)).await.unwrap();
            tokio::spawn(async move {
                let _ = copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    route_through(&mut fx, local);
    (fx, held_back)
}

/// The answer to a command the server cancelled inside a transaction, which it leaves failed.
const CANCELLED_IN_A_BLOCK: &[u8] = b"E\0\0\0\x24SERROR\0VERROR\0C57014\0Mcanceled\0\0Z\0\0\0\x05E";

/// A proxy that reads each cancel whole and then holds it: the server hears of it only once
/// `release` is called. Its first connection is the session's, which passes untouched.
pub struct HeldCancels {
    pub port: u16,
    delivered: watch::Sender<bool>,
    released: watch::Sender<bool>,
    cut: watch::Sender<bool>,
    counts: Arc<Counts>,
}

#[derive(Default)]
struct Counts {
    /// Cancel connections whose first message was read and is held.
    held: watch::Sender<usize>,
    /// Cancels the server has acted on, seen by its hang-up.
    landed: watch::Sender<usize>,
    /// TLS cancels whose client hung up before the server answered its request for TLS.
    given_up: watch::Sender<usize>,
    /// Whether the server's answers to the session are kept back.
    answers_held: watch::Sender<bool>,
    /// How many of the session's next `ROLLBACK`s to answer as cancelled, unsent.
    refused_rollbacks: AtomicUsize,
}

impl HeldCancels {
    pub async fn start(host: String, port: u16) -> HeldCancels {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = HeldCancels {
            port: listener.local_addr().unwrap().port(),
            delivered: watch::Sender::new(false),
            released: watch::Sender::new(false),
            cut: watch::Sender::new(false),
            counts: Arc::default(),
        };
        let (released, mut cut) = (proxy.released.subscribe(), proxy.cut.subscribe());
        let delivered = proxy.delivered.subscribe();
        let counts = Arc::clone(&proxy.counts);
        tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = TcpStream::connect((host.as_str(), port)).await.unwrap();
            let session = relay_session(client, server, Arc::clone(&counts));
            tokio::spawn(async move {
                tokio::select! {
                    () = session => {}
                    _ = cut.wait_for(|cut| *cut) => {}
                }
            });
            while let Ok((client, _)) = listener.accept().await {
                let (host, counts) = (host.clone(), Arc::clone(&counts));
                let gates = (delivered.clone(), released.clone());
                tokio::spawn(hold_a_cancel(client, host, port, gates, counts));
            }
        });
        proxy
    }

    /// Waits until `n` cancels are held.
    pub async fn held(&self, n: usize) {
        reached(&self.counts.held, n, "held").await;
    }

    /// Lets every cancel reach the server from here on, but hides from the client that it did.
    pub fn deliver(&self) {
        self.delivered.send_replace(true);
    }

    /// Whether cancels reach the server.
    pub fn delivers(&self) -> bool {
        *self.delivered.borrow()
    }

    /// Lets every cancel through, now and from here on.
    pub fn release(&self) {
        self.deliver();
        self.released.send_replace(true);
    }

    /// Waits until the server has acted on `n` cancels.
    pub async fn landed(&self, n: usize) {
        reached(&self.counts.landed, n, "landed").await;
    }

    /// Waits until `n` TLS cancels were given up before they could be sent.
    pub async fn given_up(&self, n: usize) {
        reached(&self.counts.given_up, n, "given up").await;
    }

    /// Keeps the server's answers to the session back, or lets them through again.
    pub fn hold_answers(&self, held: bool) {
        self.counts.answers_held.send_replace(held);
    }

    /// Closes the session's connection.
    pub fn cut(&self) {
        self.cut.send_replace(true);
    }

    /// Answers the session's next `n` `ROLLBACK`s as if a cancel had hit each.
    pub fn refuse_rollbacks(&self, n: usize) {
        self.counts.refused_rollbacks.store(n, Ordering::SeqCst);
    }

    /// How many `ROLLBACK`s are still to be refused.
    pub fn rollbacks_to_refuse(&self) -> usize {
        self.counts.refused_rollbacks.load(Ordering::SeqCst)
    }
}

/// Waits for `count` to reach `n`, failing the test if it does not.
async fn reached(count: &watch::Sender<usize>, n: usize, what: &str) {
    let mut count = count.subscribe();
    let wait = tokio::time::timeout(Duration::from_secs(20), count.wait_for(|c| *c >= n)).await;
    assert!(wait.is_ok(), "{n} cancels were never {what}");
}

async fn hold_a_cancel(
    mut client: TcpStream,
    host: String,
    port: u16,
    (mut delivered, mut released): (watch::Receiver<bool>, watch::Receiver<bool>),
    counts: Arc<Counts>,
) {
    let mut len = [0; 4];
    if client.read_exact(&mut len).await.is_err() {
        return;
    }
    let mut request = vec![0; usize::try_from(u32::from_be_bytes(len)).unwrap() - len.len()];
    client.read_exact(&mut request).await.unwrap();
    counts.held.send_modify(|n| *n += 1);
    // Only a CancelRequest is longer than a request for TLS, whose client waits for an answer.
    let tls = request.len() == 4;
    tokio::select! {
        _ = delivered.wait_for(|delivered| *delivered) => {}
        gone = client.read_u8(), if tls => {
            assert!(gone.is_err(), "the client went on before TLS was agreed");
            counts.given_up.send_modify(|n| *n += 1);
            return;
        }
    }
    let mut server = TcpStream::connect((host.as_str(), port)).await.unwrap();
    server
        .write_all(&[&len[..], &request].concat())
        .await
        .unwrap();
    if tls {
        let _ = copy_bidirectional(&mut client, &mut server).await;
    } else {
        let _ = server.read_to_end(&mut Vec::new()).await;
    }
    counts.landed.send_modify(|n| *n += 1);
    // The client's connection stays open until here.
    let _ = released.wait_for(|released| *released).await;
}

/// Carries the session's bytes both ways, answering a `ROLLBACK` that is to be refused itself.
async fn relay_session(client: TcpStream, server: TcpStream, counts: Arc<Counts>) {
    const ROLLBACK: &[u8] = b"Q\0\0\0\x0dROLLBACK\0";
    let (mut from_client, to_client) = client.into_split();
    let (mut from_server, mut to_server) = server.into_split();
    let to_client = Mutex::new(to_client);
    let requests = async {
        let mut chunk = [0; 8192];
        while let Ok(n @ 1..) = from_client.read(&mut chunk).await {
            let refused = chunk[..n] == *ROLLBACK
                && counts
                    .refused_rollbacks
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
            let passed = if refused {
                let mut client = to_client.lock().await;
                client.write_all(CANCELLED_IN_A_BLOCK).await
            } else {
                to_server.write_all(&chunk[..n]).await
            };
            if passed.is_err() {
                return;
            }
        }
    };
    let answers = async {
        let mut chunk = [0; 8192];
        while let Ok(n @ 1..) = from_server.read(&mut chunk).await {
            let mut held = counts.answers_held.subscribe();
            let _ = held.wait_for(|held| !held).await;
            if to_client.lock().await.write_all(&chunk[..n]).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        () = requests => {}
        () = answers => {}
    }
}

/// A Postgres fixture whose connection `pg` goes through a `HeldCancels`.
pub async fn held_cancels_fixture() -> (PgFixture, HeldCancels) {
    let mut fx = pg_fixture("").await;
    let proxy = HeldCancels::start(fx.db.host().to_owned(), fx.db.port()).await;
    route_through(&mut fx, proxy.port);
    (fx, proxy)
}
