//! DynamoDB through the SSH fixtures: Moto on the bastion's network, reached through a socat
//! relay on the final SSH server's loopback, so `endpoint` is a loopback http URL there.
#![cfg(feature = "dynamodb")]

use std::time::{Duration, Instant};

use crate::ssh_support::password;
use crate::support::{failure, read};
use dbento_core::{
    ApprovalStore, ConnectError, ExecuteError, Secret, Session, SessionOptions, SshChainCheck,
    SshEnv, SshHome, StatePaths, Workspace, connect, resolve_ssh,
};
use dbento_testkit::{
    DY_ACCESS_KEY, DY_SECRET, DY_SECRET_VAR, DynamoDb, InnerSshd, ORDERS, SSH_KEY_USER,
    SSH_NOFWD_USER, SSH_PASSWORD, SSH_USER, SshNet, moto_on, ssh_net, sshd_on,
};
use tempfile::TempDir;

const SELECT: &str = "SELECT pk, sk FROM \"orders\" WHERE pk = 'cust1'";

struct Dy {
    // Declared in drop order: the inner sshd and Moto before the network they joined.
    inner: Option<InnerSshd>,
    db: DynamoDb,
    net: SshNet,
    /// The relay's port on the final SSH server's loopback.
    port: u16,
    _dir: TempDir,
    home: TempDir,
    state: TempDir,
    ws: Workspace,
}

/// Connection `dy` on a fresh Moto. One hop signs in to the bastion as `user`. Two hops go to an
/// inner sshd through the bastion, routed by the stand-in home's `.ssh/config`. Both host keys
/// are trusted beforehand.
async fn dy(user: &str, two_hops: bool) -> Dy {
    let net = ssh_net().await;
    let (db, on) = moto_on(net.network()).await;
    let inner = if two_hops {
        Some(sshd_on(net.network()).await)
    } else {
        None
    };
    let port = match &inner {
        Some(i) => i.forward(&on.alias, 5000).await,
        None => net.forward(&on.alias, 5000).await,
    };
    let ssh = match &inner {
        Some(_) => "host = \"inner\"\nauth = \"password\"\n".to_owned(),
        None => format!(
            "host = \"127.0.0.1\"\nport = {}\nuser = \"{user}\"\nauth = \"password\"\n",
            net.ssh_port()
        ),
    };
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.dy]\nengine = \"dynamodb\"\nregion = \"{}\"\nendpoint = \"http://127.0.0.1:{port}\"\naccess_key_id = \"{DY_ACCESS_KEY}\"\nsecret = {{ env = \"{DY_SECRET_VAR}\" }}\n[connections.dy.ssh]\n{ssh}",
        db.region()
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let mut known = format!("[127.0.0.1]:{} {}\n", net.ssh_port(), net.host_key());
    if let Some(i) = &inner {
        let config = format!(
            "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityFile {}\n",
            i.alias(),
            net.ssh_port(),
            net.client_key("ed25519").display()
        );
        std::fs::write(home.path().join(".ssh/config"), config).unwrap();
        known.push_str(&format!("{} {}\n", i.alias(), i.host_key()));
    }
    let state = tempfile::tempdir().unwrap();
    let known_file = StatePaths::in_dir(state.path()).ssh_known_hosts;
    std::fs::create_dir_all(known_file.parent().unwrap()).unwrap();
    std::fs::write(&known_file, known).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    Dy {
        inner,
        db,
        net,
        port,
        _dir: dir,
        home,
        state,
        ws,
    }
}

impl Dy {
    fn env(&self) -> SshEnv {
        SshEnv::new(
            SshHome::new(self.home.path(), "tester"),
            StatePaths::in_dir(self.state.path()).ssh_known_hosts,
        )
    }
    async fn session(&self) -> Result<Session, ConnectError> {
        let mut opts = SessionOptions::default();
        opts.ssh_env = Some(self.env());
        opts.ssh_secrets = password(SSH_PASSWORD);
        let conn = self.ws.declared("dy").unwrap();
        connect(&self.ws, conn, Some(Secret::new(DY_SECRET)), opts).await
    }
}

async fn settles(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done().await {
        assert!(Instant::now() < deadline, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn a_write_and_a_read_go_through_the_tunnel_which_closes_with_the_session() {
    let d = dy(SSH_USER, false).await;
    let before = d.db.count("h").await;
    let mut s = d.session().await.unwrap();
    read(
        &mut s,
        "INSERT INTO \"h\" VALUE {'id': 'via-ssh', 'v': '1'}",
    )
    .await;
    let got = read(&mut s, "SELECT id FROM \"h\" WHERE id = 'via-ssh'").await;
    assert_eq!(got.rows.len(), 1);
    assert_eq!(
        d.db.count("h").await,
        before + 1,
        "Moto's own port sees the write"
    );
    assert_eq!(
        d.net.ssh_sessions().await,
        1,
        "the session holds one SSH session"
    );
    drop(s);
    settles("the link closes with the session", async || {
        d.net.ssh_sessions().await == 0
    })
    .await;
}

#[tokio::test]
async fn two_hops_carry_the_session_and_close_with_it() {
    let d = dy(SSH_USER, true).await;
    let mut s = d.session().await.unwrap();
    assert_eq!(read(&mut s, SELECT).await.rows.len(), ORDERS / 5);
    let inner = d.inner.as_ref().unwrap();
    assert_eq!(
        inner.ssh_sessions().await,
        1,
        "the inner sshd holds one SSH session"
    );
    drop(s);
    settles("the chain closes with the session", async || {
        inner.ssh_sessions().await == 0
    })
    .await;
}

#[tokio::test]
async fn a_bastion_user_without_forwarding_fails_as_an_ssh_tunnel_error() {
    let d = dy(SSH_NOFWD_USER, false).await;
    let r = d.session().await;
    let Err(ConnectError::SshTunnel { message, .. }) = &r else {
        panic!("{:?}", r.err())
    };
    assert!(
        message.contains(&format!("would not open a channel to 127.0.0.1:{}", d.port)),
        "{message}"
    );
}

#[tokio::test]
async fn a_link_killed_mid_session_ends_it_on_a_following_statement() {
    let d = dy(SSH_USER, false).await;
    let mut s = d.session().await.unwrap();
    assert_eq!(read(&mut s, SELECT).await.rows.len(), ORDERS / 5);
    d.net.kill_ssh_sessions().await;
    // A statement already on a dying channel may report transport or ssh; a later one sees
    // the closed link.
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let e = failure(&mut s, SELECT).await;
        if let ExecuteError::SessionEnded { reason } = &e {
            assert_eq!(reason, "the SSH tunnel closed; reconnect");
            break;
        }
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "transport" || code == "ssh"),
            "{e:?}"
        );
        assert!(
            Instant::now() < deadline,
            "the dead link was never noticed: {e:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test]
async fn sixteen_channels_open_at_once_on_one_link() {
    let d = dy(SSH_USER, false).await;
    let conn = d.ws.declared("dy").unwrap();
    let env = d.env();
    let resolved = resolve_ssh(conn, d.ws.dir(), env.home()).unwrap();
    let link = SshChainCheck::open(conn, &resolved, &env, &password(SSH_PASSWORD))
        .await
        .unwrap();
    let asks =
        (0..16).map(|_| link.exchange("127.0.0.1", d.port, b"GET /moto-api/ HTTP/1.0\r\n\r\n"));
    for (n, reply) in futures_util::future::join_all(asks)
        .await
        .into_iter()
        .enumerate()
    {
        let reply = reply.unwrap_or_else(|e| panic!("channel {n}: {e}"));
        assert!(
            reply.starts_with(b"HTTP/1."),
            "channel {n}: {:?}",
            String::from_utf8_lossy(&reply)
        );
    }
}

#[tokio::test]
async fn an_approval_target_names_every_server_on_the_way() {
    let d = dy(SSH_USER, true).await;
    let conn = d.ws.declared("dy").unwrap();
    let store = ApprovalStore::open(&d.state.path().join("approvals")).unwrap();
    let mut s = d.session().await.unwrap();
    let target = store.target_of(conn, &s.reached()).unwrap();
    assert!(target.is_known());
    assert_eq!(
        target.display(),
        format!(
            "{} at http://127.0.0.1:{} through {SSH_KEY_USER}@127.0.0.1:{}, {SSH_USER}@{}:22",
            d.db.region(),
            d.port,
            d.net.ssh_port(),
            d.inner.as_ref().unwrap().alias()
        )
    );
    read(&mut s, SELECT).await;
    s.close().await.unwrap();
}
