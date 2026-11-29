//! The second sshd: unpublished on the bastion's network, its own host key, and sessions
//! that can be killed without stopping the listener.
use dbento_testkit::{published_ips, ssh_net, sshd_on};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _};

async fn settles(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done().await {
        assert!(Instant::now() < deadline, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
async fn a_second_sshd_joins_the_network_unpublished_with_its_own_host_key() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let other = sshd_on(net.network()).await;
    assert!(
        published_ips(inner.id()).await.is_empty(),
        "the inner sshd publishes no port"
    );
    assert!(
        inner.host_key().starts_with("ssh-ed25519 "),
        "{}",
        inner.host_key()
    );
    assert_eq!(
        inner.host_key().split(' ').count(),
        2,
        "no comment: {}",
        inner.host_key()
    );
    assert!(
        inner.fingerprint().starts_with("SHA256:"),
        "{}",
        inner.fingerprint()
    );
    assert_ne!(
        inner.fingerprint(),
        net.fingerprint(),
        "a fresh key, not the image's baked one"
    );
    assert_ne!(
        inner.fingerprint(),
        other.fingerprint(),
        "each start makes its own key"
    );
    assert_ne!(inner.alias(), other.alias(), "distinct DNS names");
    assert_eq!(inner.ssh_sessions().await, 0, "nothing connected yet");
}

#[tokio::test]
async fn killing_the_bastions_sessions_keeps_it_listening() {
    let net = ssh_net().await;
    let mut held = tokio::net::TcpStream::connect(("127.0.0.1", net.ssh_port()))
        .await
        .unwrap();
    settles("one session", async || net.ssh_sessions().await == 1).await;
    net.kill_ssh_sessions().await;
    settles("no session", async || net.ssh_sessions().await == 0).await;
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), held.read_to_end(&mut rest)).await;
    assert!(
        read.is_ok(),
        "the killed connection reaches EOF instead of hanging"
    );
    let fresh = tokio::net::TcpStream::connect(("127.0.0.1", net.ssh_port()))
        .await
        .unwrap();
    let mut line = String::new();
    tokio::io::BufReader::new(fresh)
        .read_line(&mut line)
        .await
        .unwrap();
    assert!(
        line.starts_with("SSH-2.0-"),
        "the listener still answers: {line:?}"
    );
}
