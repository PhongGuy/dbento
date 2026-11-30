//! Keyboard-interactive sign-in: the PAM sshd fixture itself, then Dbento's flow through it.
use std::sync::Arc;

use dbento_testkit::{
    KBD_CODE, KBD_KEY_USER, KBD_OTP_USER, KBD_PASSWORD, KBD_PW_USER, KbdSshd, kbd_sshd_on, ssh_net,
};
use russh::MethodKind;
use russh::client::{self, AuthResult, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate};

/// Takes any host key: these raw sessions are about sign-in only.
struct AnyKey;

impl client::Handler for AnyKey {
    type Error = russh::Error;

    async fn check_server_key(&mut self, _: &PublicKeyOrCertificate) -> Result<bool, russh::Error> {
        Ok(true)
    }
}

async fn dial(kbd: &KbdSshd) -> Handle<AnyKey> {
    client::connect(
        Arc::new(client::Config::default()),
        ("127.0.0.1", kbd.ssh_port()),
        AnyKey,
    )
    .await
    .unwrap()
}

/// One round's questions as (text without trailing space, echo).
fn asked(r: &KeyboardInteractiveAuthResponse) -> Vec<(String, bool)> {
    match r {
        KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => prompts
            .iter()
            .map(|p| (p.prompt.trim_end().to_owned(), p.echo))
            .collect(),
        other @ (KeyboardInteractiveAuthResponse::Success
        | KeyboardInteractiveAuthResponse::Failure { .. }) => {
            panic!("expected a question, got {other:?}")
        }
    }
}

async fn answer(h: &mut Handle<AnyKey>, text: &str) -> KeyboardInteractiveAuthResponse {
    h.authenticate_keyboard_interactive_respond(vec![text.to_owned()])
        .await
        .unwrap()
}

/// Answers the empty round OpenSSH's PAM sends once PAM has accepted every answer; only the reply
/// to that round carries the verdict.
async fn settle(
    h: &mut Handle<AnyKey>,
    r: KeyboardInteractiveAuthResponse,
) -> KeyboardInteractiveAuthResponse {
    assert_eq!(asked(&r), [], "PAM ends with a round of no questions");
    h.authenticate_keyboard_interactive_respond(Vec::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn the_pam_fixture_asks_the_password_then_the_code_in_separate_rounds() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    assert_eq!(kbd.pid1_exe().await, "/usr/sbin/sshd.pam");
    let mut h = dial(&kbd).await;
    let r = h
        .authenticate_keyboard_interactive_start(KBD_OTP_USER, None::<String>)
        .await
        .unwrap();
    assert_eq!(asked(&r), [("Password:".to_owned(), false)]);
    let r = answer(&mut h, KBD_PASSWORD).await;
    assert_eq!(asked(&r), [("Verification code:".to_owned(), true)]);
    let r = answer(&mut h, KBD_CODE).await;
    let r = settle(&mut h, r).await;
    assert!(
        matches!(r, KeyboardInteractiveAuthResponse::Success),
        "{r:?}"
    );
}

#[tokio::test]
async fn the_password_user_needs_no_code_and_the_password_method_is_off() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let mut h = dial(&kbd).await;
    match h
        .authenticate_password(KBD_PW_USER, KBD_PASSWORD)
        .await
        .unwrap()
    {
        AuthResult::Failure {
            remaining_methods, ..
        } => {
            assert!(!remaining_methods.contains(&MethodKind::Password));
            assert!(remaining_methods.contains(&MethodKind::KeyboardInteractive));
        }
        other => panic!("{other:?}"),
    }
    let r = h
        .authenticate_keyboard_interactive_start(KBD_PW_USER, None::<String>)
        .await
        .unwrap();
    assert_eq!(asked(&r), [("Password:".to_owned(), false)]);
    let r = answer(&mut h, KBD_PASSWORD).await;
    let r = settle(&mut h, r).await;
    assert!(
        matches!(r, KeyboardInteractiveAuthResponse::Success),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_wrong_code_fails_and_the_key_user_needs_its_key_first() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let mut h = dial(&kbd).await;
    h.authenticate_keyboard_interactive_start(KBD_OTP_USER, None::<String>)
        .await
        .unwrap();
    answer(&mut h, KBD_PASSWORD).await;
    let r = answer(&mut h, "000000").await;
    assert!(
        matches!(r, KeyboardInteractiveAuthResponse::Failure { .. }),
        "{r:?}"
    );

    let mut h = dial(&kbd).await;
    let key = russh::keys::load_secret_key(kbd.client_key("ed25519"), None).unwrap();
    match h
        .authenticate_publickey(
            KBD_KEY_USER,
            PrivateKeyWithHashAlg::new(Arc::new(key), None),
        )
        .await
        .unwrap()
    {
        AuthResult::Failure {
            remaining_methods,
            partial_success,
        } => {
            assert!(partial_success);
            assert!(remaining_methods.contains(&MethodKind::KeyboardInteractive));
            assert!(!remaining_methods.contains(&MethodKind::PublicKey));
        }
        other => panic!("{other:?}"),
    }
    h.authenticate_keyboard_interactive_start(KBD_KEY_USER, None::<String>)
        .await
        .unwrap();
    answer(&mut h, KBD_PASSWORD).await;
    let r = answer(&mut h, KBD_CODE).await;
    let r = settle(&mut h, r).await;
    assert!(
        matches!(r, KeyboardInteractiveAuthResponse::Success),
        "{r:?}"
    );
}
