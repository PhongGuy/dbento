//! Postgres through an SSH server that is reached through a proxy: only the SSH server's
//! address crosses the proxy, the host-key gate holds, and proxy failures stay proxy errors.
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::proxy_support::PROXY_PW;
use crate::ssh_support::{Tunnel, password, scalar};
use dbento_core::{
    ConnectError, HostKeyStatus, MemoryEnvTargets, MemoryStore, Secret, SecretStore, Session,
    SessionOptions, SshSecrets, Workspace, connect, probe_host_key, proxy_secret_for,
};
use dbento_testkit::{ConnectProxy, SSH_PASSWORD, SSH_USER, SshNet, ssh_net};

const LOCAL: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
/// A name only the test proxy resolves.
const BASTION: &str = "bastion.invalid";

/// `pg` (the fixture's database, else an unreachable one) through the SSH server
/// `ssh_host`:`ssh_port`, reached through a `kind` proxy on 127.0.0.1:`proxy_port` as alice;
/// `ssh_config` is the temporary home's `~/.ssh/config`.
fn via_proxy(
    net: Option<&SshNet>,
    ssh_host: &str,
    ssh_port: u16,
    kind: &str,
    proxy_port: u16,
    ssh_config: &str,
) -> Tunnel {
    let (host, port, database, user) = match net {
        Some(n) => (
            n.db_host().to_owned(),
            n.db_port(),
            n.pg().database().to_owned(),
            n.pg().user().to_owned(),
        ),
        None => (
            "db.invalid".to_owned(),
            5432,
            "d".to_owned(),
            "u".to_owned(),
        ),
    };
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{host}\"\nport = {port}\ndatabase = \"{database}\"\nuser = \"{user}\"\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"{ssh_host}\"\nport = {ssh_port}\nuser = \"{SSH_USER}\"\nauth = \"password\"\n[connections.pg.proxy]\ntype = \"{kind}\"\nhost = \"127.0.0.1\"\nport = {proxy_port}\nuser = \"alice\"\n"
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::write(home.path().join(".ssh/config"), ssh_config).unwrap();
    Tunnel {
        dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    }
}

/// The proxy password as the shells find it, from a fake keychain holding it when `stored`.
fn proxy_secret(t: &Tunnel, stored: bool) -> Option<Secret> {
    let store = MemoryStore::new();
    if stored && let Some(key) = t.ws.proxy_password_target("pg") {
        store.set(&key, &Secret::new(PROXY_PW)).unwrap();
    }
    let conn = t.ws.connection("pg").unwrap();
    proxy_secret_for(&t.ws, &conn, &store, &|_| None, &MemoryEnvTargets::new()).unwrap()
}

/// Opens `pg` with the fixture's SSH password, and the proxy password when `stored`.
async fn open(t: &Tunnel, db_password: &str, stored: bool) -> Result<Session, ConnectError> {
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(t.env());
    opts.ssh_secrets = password(SSH_PASSWORD);
    opts.proxy_secret = proxy_secret(t, stored);
    let conn = t.ws.declared("pg").unwrap();
    connect(&t.ws, conn, Some(Secret::new(db_password)), opts).await
}

/// Writes the fixture's host key into Dbento's known_hosts under `host`.
fn trust_as(t: &Tunnel, net: &SshNet, host: &str) {
    let line = format!("[{host}]:{} {}\n", net.ssh_port(), net.host_key());
    std::fs::write(t.paths().ssh_known_hosts, line).unwrap();
}

#[tokio::test]
async fn a_query_runs_with_only_the_ssh_server_sent_to_the_proxy() {
    let net = ssh_net().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[(BASTION, LOCAL)]).await;
    let t = via_proxy(
        Some(&net),
        BASTION,
        net.ssh_port(),
        "http",
        proxy.port(),
        "",
    );
    trust_as(&t, &net, BASTION);
    let mut s = open(&t, net.pg().password(), true).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 41 + 1").await, "42");
    let want = format!("{BASTION}:{}", net.ssh_port());
    let seen = proxy.targets();
    assert!(
        !seen.is_empty() && seen.iter().all(|t| *t == want),
        "only the SSH server crosses the proxy: {seen:?}"
    );
}

#[tokio::test]
async fn an_unknown_host_key_behind_the_proxy_is_refused_and_probed_through_it() {
    let net = ssh_net().await;
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[(BASTION, LOCAL)]).await;
    let t = via_proxy(
        Some(&net),
        BASTION,
        net.ssh_port(),
        "http",
        proxy.port(),
        "",
    );
    match open(&t, net.pg().password(), true).await {
        Err(ConnectError::SshHostKeyUnknown { host, port, .. }) => {
            assert_eq!((host.as_str(), port), (BASTION, net.ssh_port()));
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("an unknown key must stop the connection"),
    }
    let conn = t.ws.declared("pg").unwrap();
    let secrets = SshSecrets::default().with_proxy_password(proxy_secret(&t, true));
    match probe_host_key(&t.ws, conn, &t.env(), &secrets).await {
        Ok(HostKeyStatus::Unknown(key)) => {
            assert_eq!(key.host(), BASTION);
            assert_eq!(key.fingerprint(), net.fingerprint());
        }
        other => panic!("{other:?}"),
    }
    trust_as(&t, &net, BASTION);
    assert_eq!(
        probe_host_key(&t.ws, conn, &t.env(), &secrets)
            .await
            .unwrap(),
        HostKeyStatus::Trusted
    );
    assert!(
        matches!(
            probe_host_key(&t.ws, conn, &t.env(), &SshSecrets::default()).await,
            Err(ConnectError::ProxyAuth { .. })
        ),
        "without the proxy password the probe fails at the proxy, never dialling direct"
    );
}

#[tokio::test]
async fn proxy_failures_in_front_of_ssh_stay_proxy_errors() {
    let proxy = ConnectProxy::start(Some(("alice", PROXY_PW)), &[(BASTION, LOCAL)]).await;
    let t = via_proxy(None, BASTION, 22, "http", proxy.port(), "");
    match open(&t, "pw", false).await {
        Err(ConnectError::ProxyAuth { address }) => {
            assert_eq!(address, format!("127.0.0.1:{}", proxy.port()));
        }
        Err(other) => panic!("no proxy password: {other:?}"),
        Ok(_) => panic!("the proxy wants a login"),
    }
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let t = via_proxy(None, BASTION, 22, "http", dead, "");
    match open(&t, "pw", true).await {
        Err(ConnectError::ProxyConnect {
            address, message, ..
        }) => {
            assert_eq!(address, format!("127.0.0.1:{dead}"));
            assert!(
                message.starts_with(&format!("while dialling the SSH server {BASTION}:22: ")),
                "{message}"
            );
        }
        Err(other) => panic!("a dead proxy port: {other:?}"),
        Ok(_) => panic!("nothing listens there"),
    }
}

#[tokio::test]
async fn a_stalled_proxy_times_out_as_a_proxy_error_within_connect_timeout() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((s, _)) = listener.accept().await {
            held.push(s);
        }
    });
    let config = format!("Host {BASTION}\n  ConnectTimeout 2\n");
    let t = via_proxy(None, BASTION, 22, "http", port, &config);
    let started = Instant::now();
    match open(&t, "pw", true).await {
        Err(ConnectError::ProxyConnect { message, .. }) => {
            assert!(message.contains("timed out"), "{message}");
        }
        Err(other) => panic!("{other:?}"),
        Ok(_) => panic!("the proxy never answers"),
    }
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "ConnectTimeout bounds the proxy, not its own 10 s: {:?}",
        started.elapsed()
    );
    hold.abort();
}

#[tokio::test]
async fn a_socks5_proxy_carries_the_tunnel_too() {
    use fast_socks5::server::{Config, DenyAuthentication, SimpleUserPassword, Socks5Socket};
    let net = ssh_net().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let config = Arc::new(Config::<DenyAuthentication>::default().with_authentication(
        SimpleUserPassword {
            username: "alice".into(),
            password: PROXY_PW.into(),
        },
    ));
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let config = Arc::clone(&config);
            tokio::spawn(async move {
                let _ = Socks5Socket::new(tcp, config).upgrade_to_socks5().await;
            });
        }
    });
    let t = via_proxy(Some(&net), "127.0.0.1", net.ssh_port(), "socks5", port, "");
    t.trust(&net);
    let mut s = open(&t, net.pg().password(), true).await.unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "one proxied connection, the SSH server's"
    );
}
