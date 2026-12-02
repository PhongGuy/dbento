//! Sessions of one connection sharing one signed-in SSH link through a pool, against the sshd
//! fixture: how many SSH connections sshd holds, and when the shared one closes.
use std::time::{Duration, Instant};

use crate::ssh_support::{Tunnel, password, password_login, scalar, tunnel};
use dbento_core::{ConnectError, Secret, Session, SessionOptions, SshLinks, Workspace, connect};
use dbento_testkit::{SSH_PASSWORD, SshNet, ssh_net};

/// Connects `name` (declared or derived) with the fixture's SSH password, sharing through
/// `links` when given.
async fn session_on(
    t: &Tunnel,
    net: &SshNet,
    name: &str,
    links: Option<&SshLinks>,
) -> Result<Session, ConnectError> {
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(t.env());
    opts.ssh_secrets = password(SSH_PASSWORD);
    opts.ssh_links = links.cloned();
    let conn = t.ws.connection(name).unwrap();
    connect(&t.ws, &conn, Some(Secret::new(net.pg().password())), opts).await
}

/// Waits up to 10 s for sshd to hold exactly `want` SSH connections.
async fn settles_at(net: &SshNet, want: usize, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let n = net.ssh_sessions().await;
        if n == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: sshd holds {n}, want {want}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// `pg` (a parent of every database) and `other`, the same SSH login, the host key trusted.
fn two_connections(net: &SshNet) -> Tunnel {
    let mut t = tunnel(net, &password_login(), "tls = \"off\"\ndatabases = \"all\"");
    let other = format!(
        "[connections.other]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\n[connections.other.ssh]\nhost = \"127.0.0.1\"\nport = {}\n{}",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        net.ssh_port(),
        password_login()
    );
    let path = t.dir.path().join("dbento.toml");
    let toml = std::fs::read_to_string(&path).unwrap() + &other;
    std::fs::write(&path, toml).unwrap();
    t.ws = Workspace::open(t.dir.path()).unwrap();
    t.trust(net);
    t
}

#[tokio::test]
async fn sessions_share_one_ssh_connection_only_through_a_pool() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    let links = SshLinks::default();
    let mut a = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    let mut b = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    assert_eq!(scalar(&mut a, "SELECT 1").await, "1", "a runs");
    assert_eq!(scalar(&mut b, "SELECT 2").await, "2", "b runs");
    assert_eq!(net.ssh_sessions().await, 1, "one SSH connection under both");
    let c = session_on(&t, &net, "pg", None).await.unwrap();
    assert_eq!(
        net.ssh_sessions().await,
        2,
        "without a pool, a link of its own"
    );
    drop(c);
    settles_at(&net, 1, "the unshared link closed with its session").await;
    drop(a);
    assert_eq!(net.ssh_sessions().await, 1, "b still holds the shared link");
    drop(b);
    settles_at(&net, 0, "the shared link closed with its last session").await;
}

#[tokio::test]
async fn concurrent_connects_sign_in_once() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    let links = SshLinks::default();
    let (a, b) = tokio::join!(
        session_on(&t, &net, "pg", Some(&links)),
        session_on(&t, &net, "pg", Some(&links)),
    );
    let (mut a, mut b) = (a.unwrap(), b.unwrap());
    assert_eq!(scalar(&mut a, "SELECT 1").await, "1", "a runs");
    assert_eq!(scalar(&mut b, "SELECT 1").await, "1", "b runs");
    assert_eq!(net.ssh_sessions().await, 1, "one handshake for both");
}

#[tokio::test]
async fn only_a_connection_and_its_derived_children_share() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    let links = SshLinks::default();
    let child = format!("pg/{}", net.pg().database());
    let mut parent = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    let mut kid = session_on(&t, &net, &child, Some(&links)).await.unwrap();
    assert_eq!(
        scalar(&mut parent, "SELECT 1").await,
        "1",
        "the parent runs"
    );
    assert_eq!(scalar(&mut kid, "SELECT 1").await, "1", "the child runs");
    assert_eq!(
        net.ssh_sessions().await,
        1,
        "the child rides its parent's link"
    );
    let mut other = session_on(&t, &net, "other", Some(&links)).await.unwrap();
    assert_eq!(
        scalar(&mut other, "SELECT 1").await,
        "1",
        "the other connection runs"
    );
    assert_eq!(
        net.ssh_sessions().await,
        2,
        "the same login on another connection signs in itself"
    );
}
