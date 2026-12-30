//! Sessions of one connection sharing one signed-in SSH link through a pool, against the sshd
//! fixture: how many SSH connections sshd holds, and when the shared one closes.
use std::time::{Duration, Instant};

use crate::ssh_support::{Tunnel, password, password_login, scalar, tunnel};
use crate::support::run;
use dbento_core::Limits;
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

#[tokio::test]
async fn a_channel_open_that_times_out_retires_the_link() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    // `SshHome::new` resolves by the parser alone, which reads this home's `.ssh/config`, so
    // channel opens wait 3 s rather than 15.
    std::fs::write(
        t.home.path().join(".ssh").join("config"),
        "Host 127.0.0.1\n  ConnectTimeout 3\n",
    )
    .unwrap();
    let links = SshLinks::default();
    let _first = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    net.pause_sshd().await;
    let stalled = session_on(&t, &net, "pg", Some(&links)).await;
    net.unpause_sshd().await;
    match stalled {
        Err(ConnectError::SshTunnel { message, .. }) => {
            assert!(message.contains("no answer within 3 s"), "{message}");
        }
        other => panic!("expected a stalled channel: {:?}", other.err()),
    }
    let mut next = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    assert_eq!(
        scalar(&mut next, "SELECT 1").await,
        "1",
        "the next session runs"
    );
    assert_eq!(
        net.ssh_sessions().await,
        2,
        "the retired link stays with its session; the next connect opened a fresh one"
    );
}

#[tokio::test]
async fn a_killed_link_fails_its_sessions_and_the_next_connect_signs_in_again() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    let links = SshLinks::default();
    let mut a = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    let mut b = session_on(&t, &net, "pg", Some(&links)).await.unwrap();
    assert_eq!(net.ssh_sessions().await, 1, "one link under both");
    net.kill_ssh_sessions().await;
    let killed = Instant::now();
    for (name, s) in [("a", &mut a), ("b", &mut b)] {
        while run(s, "SELECT 1", Limits::default()).await[0].is_ok() {
            assert!(
                killed.elapsed() < Duration::from_secs(40),
                "session {name} outlived its link"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    let mut failed = 0;
    let mut c = loop {
        match session_on(&t, &net, "pg", Some(&links)).await {
            Ok(s) => break s,
            Err(e) => {
                failed += 1;
                assert!(
                    killed.elapsed() < Duration::from_secs(40),
                    "never reconnected: {e}"
                );
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    };
    // How soon the pool saw the link closed, after the kill.
    eprintln!(
        "reconnected {:?} after the kill, {failed} failed connects first",
        killed.elapsed()
    );
    assert_eq!(
        scalar(&mut c, "SELECT 1").await,
        "1",
        "the fresh link serves a session"
    );
    assert_eq!(net.ssh_sessions().await, 1, "only the fresh link is left");
}

/// sshd's `MaxSessions` (10 unless set; the fixture sets none) caps session channels; this
/// proves `direct-tcpip` channels on one link are not counted against it.
#[tokio::test]
async fn more_database_sessions_than_max_sessions_ride_one_link() {
    let net = ssh_net().await;
    let t = two_connections(&net);
    let links = SshLinks::default();
    let mut sessions = Vec::new();
    for i in 0..12 {
        match session_on(&t, &net, "pg", Some(&links)).await {
            Ok(s) => sessions.push(s),
            Err(e) => panic!("session {i} on the shared link was refused: {e}"),
        }
    }
    assert_eq!(
        net.ssh_sessions().await,
        1,
        "twelve sessions, one SSH connection"
    );
    for s in &mut sessions {
        assert_eq!(
            scalar(s, "SELECT 1").await,
            "1",
            "every channel carries its session"
        );
    }
}
