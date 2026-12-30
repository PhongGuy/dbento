//! SSH certificates against the sshd fixture: CA-signed host certificates on the bastion and on
//! an inner sshd, and the `certified` user who signs in only with a user certificate.
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ssh_support::{Tunnel, password, password_login, scalar, tunnel};
use dbento_core::{
    ConnectError, HostKeyProblem, HostKeyStatus, SshChainCheck, SshHop, SshSecrets, Workspace,
    probe_host_key, resolve_ssh,
};
#[cfg(unix)]
use dbento_testkit::{AgentItem, test_agent};
use dbento_testkit::{
    HostCert, SSH_CERT_USER, SSH_KEY_USER, ssh_net, ssh_net_with_host_cert, sshd_on,
};
use dbento_testkit::{InnerSshd, SSH_PASSWORD, SSH_USER, SshNet};
use russh::Preferred;
use russh::client::{self, AuthResult, Handle};
use russh::keys::ssh_key::certificate::CertType;
use russh::keys::{
    Algorithm, Certificate, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
};

/// What `check_server_key` was shown: a certificate, or `None` for a plain key.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Option<Option<Certificate>>>>);

impl Seen {
    fn take(&self) -> Option<Certificate> {
        self.0
            .lock()
            .unwrap()
            .take()
            .expect("check_server_key never ran")
    }
}

impl client::Handler for Seen {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        let cert = match key {
            PublicKeyOrCertificate::Certificate(c) => Some(c.clone()),
            PublicKeyOrCertificate::PublicKey { .. } => None,
        };
        *self.0.lock().unwrap() = Some(cert);
        Ok(true)
    }
}

/// russh's defaults, asking for Ed25519 host certificates when `certs`.
fn config(certs: bool) -> Arc<client::Config> {
    let wanted: Cow<'static, [Algorithm]> = if certs {
        Cow::Owned(vec![Algorithm::Ed25519])
    } else {
        Cow::Borrowed(&[])
    };
    let preferred = Preferred {
        host_key_certificates: wanted,
        ..Preferred::DEFAULT
    };
    Arc::new(client::Config {
        preferred,
        ..client::Config::default()
    })
}

/// A raw russh session to 127.0.0.1:`port` and the host certificate it was shown, if any.
async fn raw_connect(port: u16, certs: bool) -> (Handle<Seen>, Option<Certificate>) {
    let seen = Seen::default();
    let handle = client::connect(config(certs), ("127.0.0.1", port), seen.clone())
        .await
        .unwrap();
    (handle, seen.take())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn fingerprint(openssh: &str) -> russh::keys::ssh_key::Fingerprint {
    PublicKey::from_openssh(openssh)
        .unwrap()
        .fingerprint(HashAlg::Sha256)
}

#[tokio::test]
async fn each_host_certificate_variant_is_what_its_name_says() {
    for variant in [
        HostCert::Valid,
        HostCert::WrongPrincipal,
        HostCert::Expired,
        HostCert::NotYetValid,
        HostCert::UserType,
        HostCert::Sha1,
    ] {
        let net = ssh_net_with_host_cert(variant).await;
        if variant == HostCert::UserType {
            // russh refuses a non-host certificate during the key exchange.
            let refused =
                client::connect(config(true), ("127.0.0.1", net.ssh_port()), Seen::default()).await;
            assert!(
                matches!(refused, Err(russh::Error::UnknownKey)),
                "{variant:?}: {:?}",
                refused.err()
            );
            continue;
        }
        let (_h, seen) = raw_connect(net.ssh_port(), true).await;
        let cert = seen.unwrap_or_else(|| panic!("{variant:?}: a plain key came back"));
        assert_eq!(cert.key_id(), variant.key_id());
        let host = PublicKey::from_openssh(net.host_key()).unwrap();
        assert_eq!(
            cert.public_key(),
            host.key_data(),
            "{variant:?} certifies the host key"
        );
        let ca = if variant == HostCert::Sha1 {
            net.host_ca_rsa()
        } else {
            net.host_ca()
        };
        assert_eq!(
            cert.signature_key().fingerprint(HashAlg::Sha256),
            fingerprint(ca)
        );
        cert.verify_signature().unwrap();
        match variant {
            HostCert::Valid => {
                cert.validate_at(now(), [&fingerprint(ca)]).unwrap();
                assert_eq!(cert.cert_type(), CertType::Host);
                assert_eq!(cert.valid_principals(), ["127.0.0.1"]);
            }
            HostCert::WrongPrincipal => {
                assert!(!cert.valid_principals().iter().any(|p| p == "127.0.0.1"));
            }
            HostCert::Expired => assert_eq!(cert.valid_before(), 946_771_200),
            HostCert::NotYetValid => assert_eq!(cert.valid_after(), 4_102_444_800),
            HostCert::UserType => unreachable!("refused in the key exchange above"),
            HostCert::Sha1 => {
                assert_eq!(cert.signature().algorithm(), Algorithm::Rsa { hash: None });
            }
        }
        // Asked without certificate algorithms, the same server shows its plain key, as today.
        let (_h, plain) = raw_connect(net.ssh_port(), false).await;
        assert!(plain.is_none(), "{variant:?}");
    }
}

#[tokio::test]
async fn an_inner_sshd_presents_a_certificate_for_its_alias() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let (mut bastion, _) = raw_connect(net.ssh_port(), false).await;
    let key = russh::keys::load_secret_key(net.client_key("ed25519"), None).unwrap();
    let signed = bastion
        .authenticate_publickey(
            SSH_KEY_USER,
            PrivateKeyWithHashAlg::new(Arc::new(key), None),
        )
        .await
        .unwrap();
    assert!(matches!(signed, AuthResult::Success), "{signed:?}");
    let channel = bastion
        .channel_open_direct_tcpip(inner.alias(), 22, "127.0.0.1", 0)
        .await
        .unwrap();
    let seen = Seen::default();
    let _h = client::connect_stream(config(true), channel.into_stream(), seen.clone())
        .await
        .unwrap();
    let cert = seen
        .take()
        .expect("the inner sshd shows a certificate when asked");
    assert!(
        cert.valid_principals().iter().any(|p| p == inner.alias()),
        "{:?}",
        cert.valid_principals()
    );
    let inner_key = PublicKey::from_openssh(inner.host_key()).unwrap();
    assert_eq!(cert.public_key(), inner_key.key_data());
    cert.validate_at(now(), [&fingerprint(net.host_ca())])
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn the_test_agent_lists_certificates_and_keys_in_order() {
    use russh::keys::agent::AgentIdentity;
    let net = ssh_net().await;
    let (key, cert) = (net.client_key("cert_ok"), net.client_cert("cert_ok"));
    let plain = net.client_key("ed25519");
    let agent = test_agent(&[
        AgentItem::Cert {
            key: &key,
            cert: &cert,
        },
        AgentItem::Key(&plain),
    ])
    .await;
    let mut client = russh::keys::agent::client::AgentClient::connect_uds(agent.socket())
        .await
        .unwrap();
    let ids = client.request_identities().await.unwrap();
    assert_eq!(ids.len(), 2);
    assert!(
        matches!(&ids[0], AgentIdentity::Certificate { certificate, .. } if certificate.key_id() == "user-ok"),
        "{ids:?}"
    );
    assert!(
        matches!(&ids[1], AgentIdentity::PublicKey { .. }),
        "{ids:?}"
    );
}

/// The measurement spec D9 rests on: an agent-held RSA user certificate, signed as
/// rsa-sha2-*-cert-v01, is accepted by the fixture's OpenSSH.
#[cfg(unix)]
#[tokio::test]
async fn agent_held_user_certificates_sign_in_ed25519_and_rsa() {
    let net = ssh_net().await;
    for name in ["cert_ok", "cert_rsa"] {
        let (key, cert_path) = (net.client_key(name), net.client_cert(name));
        let agent = test_agent(&[AgentItem::Cert {
            key: &key,
            cert: &cert_path,
        }])
        .await;
        let mut client = russh::keys::agent::client::AgentClient::connect_uds(agent.socket())
            .await
            .unwrap();
        let (mut handle, _) = raw_connect(net.ssh_port(), false).await;
        let cert = russh::keys::load_openssh_certificate(&cert_path).unwrap();
        let hash = if name == "cert_rsa" {
            handle.best_supported_rsa_hash().await.unwrap().flatten()
        } else {
            None
        };
        let result = handle
            .authenticate_certificate_with(SSH_CERT_USER, cert, hash, &mut client)
            .await;
        assert!(
            matches!(result, Ok(AuthResult::Success)),
            "{name}: {result:?}"
        );
    }
    // The certificate is what signs in: the same key alone is refused.
    let key = russh::keys::load_secret_key(net.client_key("cert_ok"), None).unwrap();
    let (mut handle, _) = raw_connect(net.ssh_port(), false).await;
    let plain = handle
        .authenticate_publickey(
            SSH_CERT_USER,
            PrivateKeyWithHashAlg::new(Arc::new(key), None),
        )
        .await
        .unwrap();
    assert!(matches!(plain, AuthResult::Failure { .. }), "{plain:?}");
}

/// Postgres's SSLRequest; the fixture runs ssl = on, so it answers the single byte `S`.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

fn known(t: &Tunnel, text: &str) {
    std::fs::write(t.paths().ssh_known_hosts, text).unwrap();
}

/// `pg` whose SSH server is `inner`, reached by the hand-built route the tests set.
fn behind(net: &SshNet, inner: &InnerSshd) -> Tunnel {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"{}\"\nport = 22\nuser = \"{SSH_USER}\"\nauth = \"password\"\n",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        inner.alias()
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    Tunnel {
        dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    }
}

/// Opens `t`'s route with the bastion as the one jump host, signed in as `user` with `key`.
async fn through_bastion(
    t: &Tunnel,
    net: &SshNet,
    user: &str,
    key: &str,
) -> Result<SshChainCheck, ConnectError> {
    let conn = t.ws.declared("pg").unwrap();
    let env = t.env();
    let mut r = resolve_ssh(conn, t.ws.dir(), env.home()).unwrap();
    r.jumps = vec![SshHop::new(
        "bastion",
        "127.0.0.1",
        net.ssh_port(),
        user,
        vec![net.client_key(key)],
        Duration::from_secs(15),
        true,
    )];
    SshChainCheck::open(conn, &r, &env, &password(SSH_PASSWORD)).await
}

#[tokio::test]
async fn a_host_certificate_from_a_listed_ca_connects_without_a_question() {
    let net = ssh_net_with_host_cert(HostCert::Valid).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    let line = format!("@cert-authority [127.0.0.1]:* {}\n", net.host_ca());
    known(&t, &line);
    let mut s = t
        .connect(&net, t.env(), password(SSH_PASSWORD))
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    assert_eq!(
        std::fs::read_to_string(t.paths().ssh_known_hosts).unwrap(),
        line,
        "nothing written"
    );
}

#[tokio::test]
async fn without_a_ca_line_the_plain_key_is_asked_about_as_before() {
    let net = ssh_net_with_host_cert(HostCert::Valid).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    match t.connect(&net, t.env(), password(SSH_PASSWORD)).await {
        Err(ConnectError::SshHostKeyUnknown { key, .. }) => {
            assert_eq!(key.fingerprint(), net.fingerprint());
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn each_broken_host_certificate_is_refused_with_its_problem_never_asked() {
    for (variant, rsa_ca, problem) in [
        (
            HostCert::WrongPrincipal,
            false,
            HostKeyProblem::CertWrongPrincipal,
        ),
        (HostCert::Expired, false, HostKeyProblem::CertExpired),
        (
            HostCert::NotYetValid,
            false,
            HostKeyProblem::CertNotYetValid,
        ),
        (HostCert::Sha1, true, HostKeyProblem::CertSha1Signature),
        (HostCert::Valid, true, HostKeyProblem::CertUntrustedCa),
    ] {
        let net = ssh_net_with_host_cert(variant).await;
        let t = tunnel(&net, &password_login(), "tls = \"off\"");
        let ca = if rsa_ca {
            net.host_ca_rsa()
        } else {
            net.host_ca()
        };
        known(
            &t,
            &format!("# fleet CA\n@cert-authority [127.0.0.1]:* {ca}\n"),
        );
        match t.connect(&net, t.env(), password(SSH_PASSWORD)).await {
            Err(ConnectError::SshHostKeyChanged {
                problem: got,
                file,
                line,
                fingerprint,
                ..
            }) => {
                assert_eq!(got, problem, "{variant:?}");
                assert_eq!((file, line), (t.paths().ssh_known_hosts, 2), "{variant:?}");
                assert_eq!(fingerprint, net.fingerprint(), "{variant:?}");
            }
            other => panic!("{variant:?}: {:?}", other.err()),
        }
    }
    // russh refuses a host offering a user certificate in the key exchange, before any trust
    // check, so it fails to connect without asking and leaves known_hosts as it was.
    let net = ssh_net_with_host_cert(HostCert::UserType).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    let written = format!(
        "# fleet CA\n@cert-authority [127.0.0.1]:* {}\n",
        net.host_ca()
    );
    known(&t, &written);
    let result = t.connect(&net, t.env(), password(SSH_PASSWORD)).await;
    assert!(
        matches!(result, Err(ConnectError::SshConnect { .. })),
        "UserType: {:?}",
        result.err()
    );
    assert_eq!(
        std::fs::read_to_string(t.paths().ssh_known_hosts).unwrap(),
        written
    );
}

#[tokio::test]
async fn a_broken_certificate_for_a_plainly_trusted_key_still_connects() {
    let net = ssh_net_with_host_cert(HostCert::Expired).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    known(
        &t,
        &format!(
            "@cert-authority [127.0.0.1]:* {}\n[127.0.0.1]:{} {}\n",
            net.host_ca(),
            net.ssh_port(),
            net.host_key()
        ),
    );
    let mut s = t
        .connect(&net, t.env(), password(SSH_PASSWORD))
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
}

#[tokio::test]
async fn a_revoked_ca_refuses_a_valid_certificate() {
    let net = ssh_net_with_host_cert(HostCert::Valid).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    let ca = net.host_ca();
    known(
        &t,
        &format!("@cert-authority [127.0.0.1]:* {ca}\n@revoked * {ca}\n"),
    );
    match t.connect(&net, t.env(), password(SSH_PASSWORD)).await {
        Err(ConnectError::SshHostKeyChanged { problem, line, .. }) => {
            assert_eq!((problem, line), (HostKeyProblem::RevokedCa, 2));
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn the_probe_never_asks_for_a_certificate() {
    let net = ssh_net_with_host_cert(HostCert::Valid).await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    known(
        &t,
        &format!("@cert-authority [127.0.0.1]:* {}\n", net.host_ca()),
    );
    let conn = t.ws.declared("pg").unwrap();
    match probe_host_key(&t.ws, conn, &t.env(), &SshSecrets::default())
        .await
        .unwrap()
    {
        HostKeyStatus::Unknown(key) => assert_eq!(key.fingerprint(), net.fingerprint()),
        other @ (HostKeyStatus::Trusted | HostKeyStatus::Changed { .. } | _) => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_matching_ca_line_and_a_plain_host_key_is_asked_about_as_today() {
    // The default bastion presents no certificate even when asked, so a wildcard CA line
    // changes nothing: today's check runs and the plain key is unknown, the trust path.
    let net = ssh_net().await;
    let t = tunnel(&net, &password_login(), "tls = \"off\"");
    known(&t, &format!("@cert-authority * {}\n", net.host_ca()));
    match t.connect(&net, t.env(), password(SSH_PASSWORD)).await {
        Err(ConnectError::SshHostKeyUnknown { key, .. }) => {
            assert_eq!(key.fingerprint(), net.fingerprint());
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_jump_host_and_the_host_behind_it_are_checked_by_their_own_names() {
    let net = ssh_net_with_host_cert(HostCert::Valid).await;
    let inner = sshd_on(net.network()).await;
    let t = behind(&net, &inner);
    // One CA line vouches for both: the bastion by its loopback name, the inner sshd by its alias.
    known(
        &t,
        &format!(
            "@cert-authority [127.0.0.1]:*,{} {}\n",
            inner.alias(),
            net.host_ca()
        ),
    );
    let link = through_bastion(&t, &net, SSH_KEY_USER, "ed25519")
        .await
        .unwrap();
    let reply = link
        .exchange(net.db_host(), net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(reply.first(), Some(&b'S'), "{reply:?}");
    // Listed for the bastion only, the inner sshd's plain key is unknown, by its own name.
    known(
        &t,
        &format!("@cert-authority [127.0.0.1]:* {}\n", net.host_ca()),
    );
    match through_bastion(&t, &net, SSH_KEY_USER, "ed25519").await {
        Err(ConnectError::SshHostKeyUnknown { host, .. }) => assert_eq!(host, inner.alias()),
        other => panic!("{:?}", other.err()),
    }
}

/// `ssh` for the certified user with key `name` (its -cert.pub beside it) as the identity file.
fn cert_login(net: &SshNet, name: &str) -> String {
    format!(
        "user = \"{SSH_CERT_USER}\"\nauth = \"key\"\nidentity_file = \"{}\"\n",
        net.client_key(name).display()
    )
}

async fn auth_failure(t: &Tunnel, net: &SshNet, env: dbento_core::SshEnv) -> String {
    match t.connect(net, env, SshSecrets::default()).await {
        Err(ConnectError::SshAuth { message, .. }) => message,
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_certificate_beside_its_key_signs_in() {
    let net = ssh_net().await;
    let t = tunnel(&net, &cert_login(&net, "cert_ok"), "tls = \"off\"");
    t.trust(&net);
    let mut s = t
        .connect(&net, t.env(), SshSecrets::default())
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
}

/// An RSA certificate file signs in through OpenSSH 8.8 and later, which refuse plain ssh-rsa.
#[tokio::test]
async fn a_file_rsa_certificate_beside_its_key_signs_in() {
    let net = ssh_net().await;
    let t = tunnel(&net, &cert_login(&net, "cert_rsa"), "tls = \"off\"");
    t.trust(&net);
    let mut s = t
        .connect(&net, t.env(), SshSecrets::default())
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
}

#[tokio::test]
async fn unusable_certificate_files_are_skipped_or_rejected_with_their_reason() {
    let net = ssh_net().await;
    for (name, tail) in [
        (
            "cert_expired",
            "expired 2000-01-02 00:00:00 UTC; not offered",
        ),
        (
            "cert_future",
            "not valid until 2100-01-01 00:00:00 UTC (check this computer's clock); not offered",
        ),
        ("cert_host", "is a host certificate; not offered"),
        ("cert_wrong", "rejected"),
    ] {
        let t = tunnel(&net, &cert_login(&net, name), "tls = \"off\"");
        t.trust(&net);
        let message = auth_failure(&t, &net, t.env()).await;
        let want = format!("certificate {}: {tail}", net.client_cert(name).display());
        assert!(message.contains(&want), "{name}: {message}");
    }
}

#[tokio::test]
async fn a_certificate_beside_another_key_is_never_offered() {
    let net = ssh_net().await;
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("id");
    std::fs::copy(net.client_key("ed25519"), &key).unwrap();
    std::fs::copy(net.client_cert("cert_ok"), dir.path().join("id-cert.pub")).unwrap();
    let login = format!(
        "user = \"{SSH_CERT_USER}\"\nauth = \"key\"\nidentity_file = \"{}\"\n",
        key.display()
    );
    let t = tunnel(&net, &login, "tls = \"off\"");
    t.trust(&net);
    let message = auth_failure(&t, &net, t.env()).await;
    let want = format!(
        "certificate {}: belongs to another key than {}",
        dir.path().join("id-cert.pub").display(),
        key.display()
    );
    assert!(message.contains(&want), "{message}");
}

#[cfg(unix)]
#[tokio::test]
async fn agent_certificates_sign_in_ahead_of_a_crowd_of_keys() {
    let net = ssh_net().await;
    for name in ["cert_ok", "cert_rsa"] {
        let (k, c) = (net.client_key(name), net.client_cert(name));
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
            AgentItem::Cert { key: &k, cert: &c },
        ])
        .await;
        let t = tunnel(
            &net,
            &format!("user = \"{SSH_CERT_USER}\"\nauth = \"agent\"\n"),
            "tls = \"off\"",
        );
        t.trust(&net);
        let mut s = t
            .connect(
                &net,
                t.env().with_agent(agent.socket()),
                SshSecrets::default(),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_agent_certificate_is_named_by_its_key_id_and_never_offered_twice() {
    let net = ssh_net().await;
    let (k, c) = (
        net.client_key("cert_expired"),
        net.client_cert("cert_expired"),
    );
    let agent = test_agent(&[AgentItem::Cert { key: &k, cert: &c }]).await;
    let t = tunnel(
        &net,
        &format!("user = \"{SSH_CERT_USER}\"\nauth = \"agent\"\n"),
        "tls = \"off\"",
    );
    t.trust(&net);
    let message = auth_failure(&t, &net, t.env().with_agent(agent.socket())).await;
    assert!(
        message.contains(
            "certificate agent user-expired: expired 2000-01-02 00:00:00 UTC; not offered"
        ),
        "{message}"
    );
    // The same certificate in the agent and beside the identity file is offered once.
    let (k, c) = (net.client_key("cert_wrong"), net.client_cert("cert_wrong"));
    let agent = test_agent(&[AgentItem::Cert { key: &k, cert: &c }]).await;
    let login = format!(
        "user = \"{SSH_CERT_USER}\"\nidentity_file = \"{}\"\n",
        k.display()
    );
    let t = tunnel(&net, &login, "tls = \"off\"");
    t.trust(&net);
    let message = auth_failure(&t, &net, t.env().with_agent(agent.socket())).await;
    assert!(
        message.contains("certificate agent user-wrong: rejected"),
        "{message}"
    );
    assert!(
        !message.contains(&format!("certificate {}:", c.display())),
        "{message}"
    );
}

#[tokio::test]
async fn a_jump_host_signs_in_with_the_certificate_beside_its_own_key() {
    let net = ssh_net().await;
    let inner = sshd_on(net.network()).await;
    let t = behind(&net, &inner);
    known(
        &t,
        &format!(
            "[127.0.0.1]:{} {}\n{} {}\n",
            net.ssh_port(),
            net.host_key(),
            inner.alias(),
            inner.host_key()
        ),
    );
    let link = through_bastion(&t, &net, SSH_CERT_USER, "cert_ok")
        .await
        .unwrap();
    let reply = link
        .exchange(net.db_host(), net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(reply.first(), Some(&b'S'), "{reply:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_refused_agent_certificate_is_not_reported_again_beside_its_file() {
    let net = ssh_net().await;
    let (k, c) = (
        net.client_key("cert_expired"),
        net.client_cert("cert_expired"),
    );
    let agent = test_agent(&[AgentItem::Cert { key: &k, cert: &c }]).await;
    let login = format!(
        "user = \"{SSH_CERT_USER}\"\nidentity_file = \"{}\"\n",
        k.display()
    );
    let t = tunnel(&net, &login, "tls = \"off\"");
    t.trust(&net);
    let message = auth_failure(&t, &net, t.env().with_agent(agent.socket())).await;
    assert!(
        message.contains("certificate agent user-expired: expired"),
        "{message}"
    );
    assert!(
        !message.contains(&format!("certificate {}:", c.display())),
        "{message}"
    );
}
