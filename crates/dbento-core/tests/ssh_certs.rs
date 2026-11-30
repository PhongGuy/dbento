//! SSH certificates against the sshd fixture: CA-signed host certificates on the bastion and on
//! an inner sshd, and the `certified` user who signs in only with a user certificate.
use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use dbento_testkit::{AgentItem, SSH_CERT_USER, test_agent};
use dbento_testkit::{HostCert, SSH_KEY_USER, ssh_net, ssh_net_with_host_cert, sshd_on};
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
            HostCert::UserType => assert_eq!(cert.cert_type(), CertType::User),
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
