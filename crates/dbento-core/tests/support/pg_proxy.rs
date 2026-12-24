//! Postgres fixtures whose session goes through a TCP proxy.
use std::time::Duration;

use dbento_core::Workspace;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};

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
