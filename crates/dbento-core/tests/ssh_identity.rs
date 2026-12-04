//! The SSH config's IdentityAgent, IdentitiesOnly and CertificateFile against the sshd fixture,
//! read by the parser from a temporary home's `.ssh/config`.
use crate::ssh_support::{Tunnel, scalar, tunnel};
use dbento_core::{ConnectError, SshEnv, SshSecrets, Workspace};
use dbento_testkit::{
    AgentItem, SSH_CERT_USER, SSH_KEY_USER, SshNet, ssh_net, sshd_on, test_agent,
};
use std::path::{Path, PathBuf};

/// `pg` through the fixture with `ssh` in its ssh table and `block` under `Host 127.0.0.1` in
/// the home's `.ssh/config`, its host key trusted.
fn configured(net: &SshNet, ssh: &str, block: &str) -> Tunnel {
    let t = tunnel(net, ssh, "tls = \"off\"");
    std::fs::write(
        t.home.path().join(".ssh/config"),
        format!("Host 127.0.0.1\n{block}"),
    )
    .unwrap();
    t.trust(net);
    t
}

/// The ssh table lines for `user` signing in by `auth` alone.
fn login(user: &str, auth: &str) -> String {
    format!("user = \"{user}\"\nauth = \"{auth}\"\n")
}

async fn signs_in(t: &Tunnel, net: &SshNet, env: SshEnv, what: &str) {
    let mut s = t
        .connect(net, env, SshSecrets::default())
        .await
        .unwrap_or_else(|e| panic!("{what}: {e}"));
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1", "{what}");
}

async fn refused(t: &Tunnel, net: &SshNet, env: SshEnv) -> String {
    match t.connect(net, env, SshSecrets::default()).await {
        Err(ConnectError::SshAuth { message }) => message,
        other => panic!("expected a sign-in failure: {:?}", other.err()),
    }
}

#[tokio::test]
async fn identity_agent_picks_its_own_agent_over_the_default_one() {
    let net = ssh_net().await;
    let (key, stranger) = (net.client_key("ed25519"), net.client_key("stranger1"));
    let holder = test_agent(&[AgentItem::Key(&key)]).await;
    let crowd = test_agent(&[AgentItem::Key(&stranger)]).await;
    let ssh = login(SSH_KEY_USER, "agent");
    let t = configured(
        &net,
        &ssh,
        &format!("  IdentityAgent {}\n", holder.socket().display()),
    );
    signs_in(
        &t,
        &net,
        t.env().with_agent(crowd.socket()),
        "the named agent holds the key",
    )
    .await;
    let t = configured(
        &net,
        &ssh,
        &format!("  IdentityAgent {}\n", crowd.socket().display()),
    );
    let message = refused(&t, &net, t.env().with_agent(holder.socket())).await;
    assert!(
        message.contains("agent: 1 key(s) rejected"),
        "only the named agent is asked: {message}"
    );
}

#[tokio::test]
async fn identity_agent_none_switches_the_agent_off() {
    let net = ssh_net().await;
    let key = net.client_key("ed25519");
    let holder = test_agent(&[AgentItem::Key(&key)]).await;
    let t = configured(
        &net,
        &login(SSH_KEY_USER, "agent"),
        "  IdentityAgent none\n",
    );
    let message = refused(&t, &net, t.env().with_agent(holder.socket())).await;
    assert!(
        message.contains("agent: switched off by IdentityAgent none"),
        "{message}"
    );
}

#[tokio::test]
async fn an_unreachable_identity_agent_never_falls_back_to_the_default() {
    let net = ssh_net().await;
    let key = net.client_key("ed25519");
    let holder = test_agent(&[AgentItem::Key(&key)]).await;
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("no-agent.sock");
    let t = configured(
        &net,
        &login(SSH_KEY_USER, "agent"),
        &format!("  IdentityAgent {}\n", gone.display()),
    );
    let message = refused(&t, &net, t.env().with_agent(holder.socket())).await;
    assert!(
        message.contains(&format!(
            "agent: cannot reach {} (IdentityAgent)",
            gone.display()
        )),
        "{message}"
    );
}

#[tokio::test]
async fn a_dollar_name_identity_agent_reads_that_variable_through_the_env() {
    let net = ssh_net().await;
    let (key, stranger) = (net.client_key("ed25519"), net.client_key("stranger1"));
    let holder = test_agent(&[AgentItem::Key(&key)]).await;
    let crowd = test_agent(&[AgentItem::Key(&stranger)]).await;
    let t = configured(
        &net,
        &login(SSH_KEY_USER, "agent"),
        "  IdentityAgent $DBENTO_TEST_AGENT\n",
    );
    let env = t
        .env()
        .with_agent(crowd.socket())
        .with_var("DBENTO_TEST_AGENT", holder.socket());
    signs_in(&t, &net, env, "the variable names the agent").await;
    let message = refused(&t, &net, t.env().with_agent(holder.socket())).await;
    assert!(
        message.contains("agent: $DBENTO_TEST_AGENT (IdentityAgent) is not set"),
        "{message}"
    );
}

#[tokio::test]
async fn a_jump_host_and_its_target_each_use_their_own_identity_agent() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let (ed, stranger) = (net.client_key("ed25519"), net.client_key("stranger1"));
    let (ck, cc) = (net.client_key("cert_ok"), net.client_cert("cert_ok"));
    // `keyed` takes only the plain key and `certified` only the certificate, so a swap fails.
    let hop_agent = test_agent(&[AgentItem::Key(&ed)]).await;
    let target_agent = test_agent(&[AgentItem::Cert {
        key: &ck,
        cert: &cc,
    }])
    .await;
    let default_agent = test_agent(&[AgentItem::Key(&stranger)]).await;
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"inner\"\nauth = \"agent\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user()
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let config = format!(
        "Host inner\n  HostName {}\n  User {SSH_CERT_USER}\n  ProxyJump bastion\n  IdentityAgent {}\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityAgent {}\n",
        inner.alias(),
        target_agent.socket().display(),
        net.ssh_port(),
        hop_agent.socket().display()
    );
    std::fs::write(home.path().join(".ssh/config"), config).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let t = Tunnel {
        dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    };
    let known = format!(
        "[127.0.0.1]:{} {}\n{} {}\n",
        net.ssh_port(),
        net.host_key(),
        inner.alias(),
        inner.host_key()
    );
    std::fs::write(t.paths().ssh_known_hosts, known).unwrap();
    signs_in(
        &t,
        &net,
        t.env().with_agent(default_agent.socket()),
        "each host with its own agent",
    )
    .await;
}

#[tokio::test]
async fn identities_only_offers_only_the_listed_keys_from_the_agent() {
    let net = ssh_net().await;
    let key = net.client_key("ed25519");
    let holder = test_agent(&[AgentItem::Key(&key)]).await;
    let stranger = net.client_key("stranger1");
    let block = |only: &str| {
        format!(
            "  IdentitiesOnly {only}\n  IdentityFile {}\n",
            stranger.display()
        )
    };
    let t = configured(&net, &login(SSH_KEY_USER, "agent"), &block("yes"));
    let message = refused(&t, &net, t.env().with_agent(holder.socket())).await;
    assert!(
        message.contains("agent: 1 identities not offered (IdentitiesOnly)"),
        "{message}"
    );
    let t = configured(&net, &login(SSH_KEY_USER, "agent"), &block("no"));
    signs_in(
        &t,
        &net,
        t.env().with_agent(holder.socket()),
        "IdentitiesOnly no offers every key",
    )
    .await;
}

#[tokio::test]
async fn identities_only_with_a_public_key_identity_file_signs_in_through_the_agent() {
    let net = ssh_net().await;
    let key = net.client_key("ed25519");
    let (s1, s2, s3) = (
        net.client_key("stranger1"),
        net.client_key("stranger2"),
        net.client_key("stranger3"),
    );
    // Offered first, three strangers would spend all of the fixture's MaxAuthTries 3.
    let agent = test_agent(&[
        AgentItem::Key(&s1),
        AgentItem::Key(&s2),
        AgentItem::Key(&s3),
        AgentItem::Key(&key),
    ])
    .await;
    let public = PathBuf::from(format!("{}.pub", key.display()));
    let block = format!(
        "  IdentitiesOnly yes\n  IdentityFile {}\n",
        public.display()
    );
    let t = configured(&net, &login(SSH_KEY_USER, "agent"), &block);
    signs_in(
        &t,
        &net,
        t.env().with_agent(agent.socket()),
        "only the listed key is offered",
    )
    .await;
}

#[tokio::test]
async fn a_public_key_identity_file_says_its_private_half_belongs_in_the_agent() {
    let net = ssh_net().await;
    let public = format!("{}.pub", net.client_key("ed25519").display());
    let ssh = format!("user = \"{SSH_KEY_USER}\"\nauth = \"key\"\nidentity_file = \"{public}\"\n");
    let t = configured(&net, &ssh, "");
    let message = refused(&t, &net, t.env()).await;
    let want = format!("key {public}: a public key; its private half must be in the agent");
    assert!(message.contains(&want), "{message}");
}

/// `name`'s certificate copied to an unrelated name in `dir`, so nothing finds it beside a key.
fn issued(net: &SshNet, dir: &Path, name: &str) -> PathBuf {
    let path = dir.join("issued.pub");
    std::fs::copy(net.client_cert(name), &path).unwrap();
    path
}

#[tokio::test]
async fn a_certificate_file_at_any_name_signs_in_with_its_identity_file() {
    let net = ssh_net().await;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("id");
    std::fs::copy(net.client_key("cert_ok"), &key).unwrap();
    let cert = issued(&net, dir.path(), "cert_ok");
    let ssh = format!(
        "user = \"{SSH_CERT_USER}\"\nauth = \"key\"\nidentity_file = \"{}\"\n",
        key.display()
    );
    let t = configured(
        &net,
        &ssh,
        &format!("  CertificateFile {}\n", cert.display()),
    );
    signs_in(
        &t,
        &net,
        t.env(),
        "the certificate pairs with the opened key",
    )
    .await;
}

#[tokio::test]
async fn a_certificate_file_that_is_missing_unsignable_or_rsa_says_why() {
    let net = ssh_net().await;
    let dir = tempfile::tempdir().unwrap();
    let cert = issued(&net, dir.path(), "cert_ok");
    let gone = dir.path().join("gone-cert.pub");
    let rsa_dir = tempfile::tempdir().unwrap();
    let rsa_key = rsa_dir.path().join("id");
    std::fs::copy(net.client_key("cert_rsa"), &rsa_key).unwrap();
    let rsa_cert = issued(&net, rsa_dir.path(), "cert_rsa");
    let stranger = net.client_key("stranger1");
    for (key, file, tail) in [
        (
            &stranger,
            &cert,
            "no private key for it among the identity files (the agent was not searched)",
        ),
        (&stranger, &gone, "missing"),
        (
            &rsa_key,
            &rsa_cert,
            "RSA certificates are not offered (this client signs them in a form OpenSSH 8.8 and later refuses)",
        ),
    ] {
        let ssh = format!(
            "user = \"{SSH_CERT_USER}\"\nauth = \"key\"\nidentity_file = \"{}\"\n",
            key.display()
        );
        let t = configured(
            &net,
            &ssh,
            &format!("  CertificateFile {}\n", file.display()),
        );
        let message = refused(&t, &net, t.env()).await;
        let want = format!("certificate {}: {tail}", file.display());
        assert!(message.contains(&want), "{tail}: {message}");
    }
}

#[tokio::test]
async fn a_certificate_file_signs_in_with_its_plain_key_in_the_agent_ahead_of_a_crowd() {
    let net = ssh_net().await;
    for name in ["cert_ok", "cert_rsa"] {
        let dir = tempfile::tempdir().unwrap();
        let cert = issued(&net, dir.path(), name);
        let key = net.client_key(name);
        let (s1, s2, s3) = (
            net.client_key("stranger1"),
            net.client_key("stranger2"),
            net.client_key("stranger3"),
        );
        // The agent signs only for the exact plain-key blob, and three strangers offered first
        // would spend MaxAuthTries 3: success proves the certificate went first, signed plainly.
        let agent = test_agent(&[
            AgentItem::Key(&s1),
            AgentItem::Key(&s2),
            AgentItem::Key(&s3),
            AgentItem::Key(&key),
        ])
        .await;
        let t = configured(
            &net,
            &login(SSH_CERT_USER, "agent"),
            &format!("  CertificateFile {}\n", cert.display()),
        );
        signs_in(&t, &net, t.env().with_agent(agent.socket()), name).await;
    }
}

#[tokio::test]
async fn identities_only_fences_the_agent_key_a_certificate_file_would_use() {
    let net = ssh_net().await;
    let dir = tempfile::tempdir().unwrap();
    let cert = issued(&net, dir.path(), "cert_ok");
    let key = net.client_key("cert_ok");
    let agent = test_agent(&[AgentItem::Key(&key)]).await;
    let block = format!(
        "  IdentitiesOnly yes\n  IdentityFile {}\n  CertificateFile {}\n",
        net.client_key("stranger1").display(),
        cert.display()
    );
    let t = configured(&net, &login(SSH_CERT_USER, "agent"), &block);
    let message = refused(&t, &net, t.env().with_agent(agent.socket())).await;
    assert!(
        message.contains(&format!(
            "certificate {}: its key is in the agent, but IdentitiesOnly keeps it back",
            cert.display()
        )),
        "{message}"
    );
}

#[tokio::test]
async fn a_certificate_file_no_key_phase_looked_for_says_so() {
    let net = ssh_net().await;
    let dir = tempfile::tempdir().unwrap();
    let cert = issued(&net, dir.path(), "cert_ok");
    let t = configured(
        &net,
        &login(SSH_CERT_USER, "password"),
        &format!("  CertificateFile {}\n", cert.display()),
    );
    let message = refused(&t, &net, t.env()).await;
    let want = format!(
        "certificate {}: not offered (neither the agent nor every IdentityFile was searched for its key)",
        cert.display()
    );
    assert!(message.contains(&want), "{message}");
}
