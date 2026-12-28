//! A loopback proxy in front of a MySQL or MariaDB test server that can make it look like one
//! without XA transactions, cut its connections, and let a test's statement name its own lock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::AbortHandle;

use crate::MyDb;

/// Stands in a statement for the id of the lock it runs under; as long as a real one.
pub const KNOWN_LOCK: &str = "knownknownknownknownknownknownkn";

const START: &[u8] = b"XA START '";
const REFUSED: &[u8] = b"XA STARX";
/// The protocol's byte for a text query.
const COM_QUERY: u8 = 3;

/// The proxy. It serves every connection until dropped.
pub struct MyProxy {
    port: u16,
    refuse: Arc<AtomicBool>,
    /// The connections open since the last cut, each holding a receiver until its sockets are gone.
    open: Arc<Mutex<watch::Sender<()>>>,
    task: AbortHandle,
}

impl MyProxy {
    /// Starts a proxy to `db`'s server on a free port of 127.0.0.1. It passes everything on, but
    /// puts the connection's latest lock id where a query says [`KNOWN_LOCK`]. Plain connections
    /// only: it reads the packets, which TLS would hide.
    pub async fn start(db: &MyDb) -> MyProxy {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the test proxy");
        let port = listener.local_addr().expect("the proxy's address").port();
        let (host, server) = (db.host().to_owned(), db.port());
        let refuse = Arc::new(AtomicBool::new(false));
        let open = Arc::new(Mutex::new(watch::Sender::new(())));
        let (refusing, opened) = (Arc::clone(&refuse), Arc::clone(&open));
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect((host.as_str(), server)).await else {
                    continue;
                };
                let cut = opened
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .subscribe();
                tokio::spawn(carry(client, server, Arc::clone(&refusing), cut));
            }
        })
        .abort_handle();
        MyProxy {
            port,
            refuse,
            open,
            task,
        }
    }

    /// The port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// From now on, makes the server refuse every lock as a syntax error, or stops doing so.
    pub fn refuse_locks(&self, on: bool) {
        self.refuse.store(on, Ordering::SeqCst);
    }

    /// Drops every connection open now, both ways, and returns once they are gone, so a query sent
    /// afterwards cannot slip through. Blocks the calling thread: the runtime needs another one.
    ///
    /// # Panics
    /// When a connection is still there after 10 seconds.
    pub fn cut(&self) {
        let cut = std::mem::take(&mut *self.open.lock().unwrap_or_else(PoisonError::into_inner));
        cut.send_replace(());
        let end = Instant::now() + Duration::from_secs(10);
        while cut.receiver_count() > 0 {
            assert!(Instant::now() < end, "a cut connection is still open");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

impl Drop for MyProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Carries one connection both ways until either side ends or it is cut. `cut` is a parameter, so
/// it outlives the sockets.
async fn carry(
    client: TcpStream,
    server: TcpStream,
    refuse: Arc<AtomicBool>,
    mut cut: watch::Receiver<()>,
) {
    let (from_client, mut to_client) = client.into_split();
    let (mut from_server, to_server) = server.into_split();
    tokio::select! {
        _ = requests(from_client, to_server, refuse) => {}
        _ = tokio::io::copy(&mut from_server, &mut to_client) => {}
        _ = cut.changed() => {}
    }
}

/// Carries the client's packets to the server, each a 3-byte length, a sequence number and a body.
async fn requests(
    mut client: OwnedReadHalf,
    mut server: OwnedWriteHalf,
    refuse: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let mut lock = None;
    loop {
        let mut head = [0; 4];
        client.read_exact(&mut head).await?;
        let len = u32::from_le_bytes([head[0], head[1], head[2], 0]);
        let mut body = vec![0; usize::try_from(len).map_err(std::io::Error::other)?];
        client.read_exact(&mut body).await?;
        if body.first() == Some(&COM_QUERY) {
            rewrite(&mut body, &mut lock, refuse.load(Ordering::SeqCst));
        }
        server.write_all(&[head.as_slice(), &body].concat()).await?;
    }
}

/// Learns the id of a lock being taken, spoils the lock when `refuse`, and puts the learned id in
/// place of [`KNOWN_LOCK`]. The length never changes, so the packet's header still fits.
fn rewrite(body: &mut [u8], lock: &mut Option<Vec<u8>>, refuse: bool) {
    if let Some(at) = find(body, START) {
        let id = at + START.len();
        if let Some(id) = body.get(id..id + KNOWN_LOCK.len()) {
            *lock = Some(id.to_vec());
        }
        if refuse {
            body[at..at + REFUSED.len()].copy_from_slice(REFUSED);
        }
    }
    if let Some(lock) = lock
        .as_ref()
        .filter(|l| l.as_slice() != KNOWN_LOCK.as_bytes())
    {
        while let Some(at) = find(body, KNOWN_LOCK.as_bytes()) {
            body[at..at + lock.len()].copy_from_slice(lock);
        }
    }
}

fn find(body: &[u8], text: &[u8]) -> Option<usize> {
    body.windows(text.len()).position(|w| w == text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rewrite_keeps_the_length_and_learns_the_id() {
        let id = "0123456789abcdef0123456789abcdef";
        let mut lock = None;
        let mut start = format!("SET x = 1; XA START '{id}'").into_bytes();
        rewrite(&mut start, &mut lock, true);
        assert_eq!(start, format!("SET x = 1; XA STARX '{id}'").into_bytes());
        let mut named = format!("a '{KNOWN_LOCK}' b '{KNOWN_LOCK}'").into_bytes();
        rewrite(&mut named, &mut lock, false);
        assert_eq!(named, format!("a '{id}' b '{id}'").into_bytes());
    }
}
