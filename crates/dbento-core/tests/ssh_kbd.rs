//! Keyboard-interactive sign-in: the PAM sshd fixture itself, then Dbento's flow through it.
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::ssh_support::{Tunnel, password, scalar};
use dbento_core::{
    ConnectError, ResolvedSsh, Secret, Session, SessionOptions, SshChainCheck, SshHop, SshLinks,
    SshPrompt, SshPromptCancelled, SshPromptRequest, SshPrompter, SshSecrets, Workspace, connect,
    resolve_ssh,
};
use dbento_testkit::{
    KBD_CODE, KBD_KEY_USER, KBD_OTP_USER, KBD_PASSWORD, KBD_PW_USER, KbdSshd, SSH_PASSWORD,
    SSH_USER, SshNet, kbd_sshd_on, ssh_net, sshd_on,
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

/// Postgres's SSLRequest; the fixture answers `S`.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

enum Reply {
    Now(Vec<&'static str>),
    After(Duration, Vec<&'static str>),
    Cancel,
}

/// Answers each request with the next scripted reply (none left: cancel) and keeps every request.
#[derive(Clone, Default)]
struct Script(Arc<Mutex<(VecDeque<Reply>, Vec<SshPromptRequest>)>>);

impl Script {
    fn new(replies: Vec<Reply>) -> Script {
        Script(Arc::new(Mutex::new((replies.into(), Vec::new()))))
    }
    fn seen(&self) -> Vec<SshPromptRequest> {
        self.0.lock().unwrap().1.clone()
    }
    fn prompter(&self) -> SshPrompter {
        SshPrompter::new(self.clone())
    }
}

impl SshPrompt for Script {
    fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
        let reply = {
            let mut s = self.0.lock().unwrap();
            s.1.push(req);
            s.0.pop_front()
        };
        let secrets = |a: Vec<&str>| a.into_iter().map(Secret::new).collect();
        Box::pin(async move {
            match reply {
                Some(Reply::Now(a)) => Ok(secrets(a)),
                Some(Reply::After(wait, a)) => {
                    tokio::time::sleep(wait).await;
                    Ok(secrets(a))
                }
                Some(Reply::Cancel) | None => Err(SshPromptCancelled::default()),
            }
        })
    }
}

/// `pg` through the PAM sshd as `user` with `extra` ssh lines, its host key trusted.
fn kbd_tunnel(net: &SshNet, kbd: &KbdSshd, user: &str, extra: &str) -> Tunnel {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\n[connections.pg.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{user}\"\n{extra}",
        net.db_host(),
        net.db_port(),
        net.pg().database(),
        net.pg().user(),
        kbd.ssh_port()
    );
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    let t = Tunnel {
        dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    };
    let line = format!("[127.0.0.1]:{} {}\n", kbd.ssh_port(), kbd.host_key());
    std::fs::write(t.paths().ssh_known_hosts, line).unwrap();
    t
}

async fn open(
    t: &Tunnel,
    net: &SshNet,
    secrets: SshSecrets,
    prompter: Option<SshPrompter>,
) -> Result<Session, ConnectError> {
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(t.env());
    opts.ssh_secrets = secrets;
    opts.ssh_prompter = prompter;
    let conn = t.ws.declared("pg").unwrap();
    connect(&t.ws, conn, Some(Secret::new(net.pg().password())), opts).await
}

fn target_login(kbd: &KbdSshd, user: &str) -> String {
    format!("{user}@127.0.0.1:{}", kbd.ssh_port())
}

fn resolved(t: &Tunnel) -> ResolvedSsh {
    resolve_ssh(t.ws.declared("pg").unwrap(), t.ws.dir(), t.env().home()).unwrap()
}

#[tokio::test]
async fn an_otp_server_takes_the_stored_password_then_asks_for_the_code() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let script = Script::new(vec![Reply::Now(vec![KBD_CODE])]);
    let mut s = open(&t, &net, password(KBD_PASSWORD), Some(script.prompter()))
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    let seen = script.seen();
    assert_eq!(seen.len(), 1, "the password round was filled unasked");
    assert_eq!((seen[0].connection.as_str(), seen[0].hop), ("pg", None));
    assert_eq!(seen[0].login, target_login(&kbd, KBD_OTP_USER));
    assert_eq!(seen[0].prompts.len(), 1);
    assert!(seen[0].prompts[0].text.contains("Verification code") && seen[0].prompts[0].echo);
}

#[tokio::test]
async fn without_a_stored_password_both_rounds_are_asked_the_first_hidden() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let script = Script::new(vec![
        Reply::Now(vec![KBD_PASSWORD]),
        Reply::Now(vec![KBD_CODE]),
    ]);
    open(&t, &net, SshSecrets::default(), Some(script.prompter()))
        .await
        .unwrap();
    let seen = script.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].prompts[0].text.contains("Password") && !seen[0].prompts[0].echo);
    assert!(seen[1].prompts[0].echo);
}

#[tokio::test]
async fn with_nothing_to_ask_the_connect_says_so_and_lists_the_tries() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    match open(&t, &net, SshSecrets::default(), None).await {
        Err(e @ ConnectError::SshPromptUnavailable { .. }) => {
            let ConnectError::SshPromptUnavailable { login, hop, tried } = &e else {
                unreachable!()
            };
            assert_eq!(
                (login.as_str(), *hop),
                (target_login(&kbd, KBD_OTP_USER).as_str(), None)
            );
            assert!(tried.contains("password: not stored"), "{tried}");
            assert!(
                e.to_string()
                    .contains("needs typed answers (keyboard-interactive)"),
                "{e}"
            );
        }
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_cancel_or_a_wrong_code_ends_the_connect_after_one_question() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let script = Script::new(vec![Reply::Cancel]);
    match open(&t, &net, password(KBD_PASSWORD), Some(script.prompter())).await {
        Err(ConnectError::SshPromptCancelled { login, hop }) => {
            assert_eq!((login, hop), (target_login(&kbd, KBD_OTP_USER), None));
        }
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(script.seen().len(), 1);
    let script = Script::new(vec![Reply::Now(vec!["000000"])]);
    match open(&t, &net, password(KBD_PASSWORD), Some(script.prompter())).await {
        Err(ConnectError::SshAuth { message, .. }) => {
            assert!(
                message.contains("keyboard-interactive: rejected"),
                "{message}"
            );
        }
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(script.seen().len(), 1, "one attempt per connect");
}

#[tokio::test]
async fn pinned_password_fills_a_pam_password_and_never_asks_a_person() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_PW_USER, "auth = \"password\"\n");
    let script = Script::new(Vec::new());
    let mut s = open(&t, &net, password(KBD_PASSWORD), Some(script.prompter()))
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    assert!(script.seen().is_empty());
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "auth = \"password\"\n");
    match open(&t, &net, password(KBD_PASSWORD), Some(script.prompter())).await {
        Err(ConnectError::SshAuth { message, .. }) => {
            assert!(
                message.contains("auth = \"password\" sends only that"),
                "{message}"
            );
        }
        other => panic!("{:?}", other.err()),
    }
    assert!(script.seen().is_empty(), "pinned password never asks");
}

#[tokio::test]
async fn a_key_then_questions_server_asks_once_the_key_is_accepted() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let pinned = format!(
        "auth = \"key\"\nidentity_file = \"{}\"\n",
        kbd.client_key("ed25519").display()
    );
    let t = kbd_tunnel(&net, &kbd, KBD_KEY_USER, &pinned);
    let script = Script::new(vec![
        Reply::Now(vec![KBD_PASSWORD]),
        Reply::Now(vec![KBD_CODE]),
    ]);
    let mut s = open(&t, &net, SshSecrets::default(), Some(script.prompter()))
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    assert_eq!(script.seen().len(), 2);
}

#[tokio::test]
async fn a_jump_hosts_questions_name_its_place_and_get_no_target_password() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let inner = sshd_on(net.network()).await;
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
    let t = Tunnel {
        dir,
        home,
        state: tempfile::tempdir().unwrap(),
        ws,
    };
    let lines = format!(
        "[127.0.0.1]:{} {}\n{} {}\n",
        kbd.ssh_port(),
        kbd.host_key(),
        inner.alias(),
        inner.host_key()
    );
    std::fs::write(t.paths().ssh_known_hosts, lines).unwrap();
    let mut r = resolved(&t);
    r.jumps = vec![SshHop::new(
        "kbd",
        "127.0.0.1",
        kbd.ssh_port(),
        KBD_OTP_USER,
        Vec::new(),
        Duration::from_secs(15),
        true,
    )];
    let script = Script::new(vec![
        Reply::Now(vec![KBD_PASSWORD]),
        Reply::Now(vec![KBD_CODE]),
    ]);
    let conn = t.ws.declared("pg").unwrap();
    let link = SshChainCheck::open_prompting(
        conn,
        &r,
        &t.env(),
        &password(SSH_PASSWORD),
        script.prompter(),
    )
    .await
    .unwrap();
    let reply = link
        .exchange(net.db_host(), net.db_port(), &SSL_REQUEST)
        .await
        .unwrap();
    assert_eq!(reply.first(), Some(&b'S'));
    let seen = script.seen();
    assert_eq!(
        seen.len(),
        2,
        "the target's password never filled the hop's question"
    );
    assert_eq!(
        (seen[0].login.clone(), seen[0].hop),
        (target_login(&kbd, KBD_OTP_USER), Some((1, 1)))
    );
}

#[tokio::test]
async fn prompt_time_is_off_the_connect_budget_but_the_server_still_gives_up() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let conn = t.ws.declared("pg").unwrap();
    let mut r = resolved(&t);
    r.connect_timeout = Duration::from_secs(3);
    let slow = Script::new(vec![
        Reply::After(Duration::from_secs(5), vec![KBD_PASSWORD]),
        Reply::Now(vec![KBD_CODE]),
    ]);
    SshChainCheck::open_prompting(conn, &r, &t.env(), &SshSecrets::default(), slow.prompter())
        .await
        .unwrap();
    // The fixture's LoginGraceTime is 20 s.
    let late = Script::new(vec![Reply::After(
        Duration::from_secs(25),
        vec![KBD_PASSWORD],
    )]);
    match SshChainCheck::open_prompting(conn, &r, &t.env(), &SshSecrets::default(), late.prompter())
        .await
    {
        Err(ConnectError::SshPromptTimedOut { hop: None, .. }) => {}
        other => panic!("{:?}", other.err()),
    }
}

/// The accepted key first, then more strangers than the fixture's MaxAuthTries 6 allows: once
/// the key's partial success leaves only keyboard-interactive, no stranger may be offered.
#[cfg(unix)]
#[tokio::test]
async fn after_a_partial_success_no_more_keys_spend_the_servers_tries() {
    use dbento_testkit::{AgentItem, test_agent};
    use russh::keys::PrivateKey;
    use russh::keys::ssh_key::LineEnding;
    use russh::keys::ssh_key::private::Ed25519Keypair;
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_KEY_USER, "");
    let keys = tempfile::tempdir().unwrap();
    let strangers: Vec<_> = (1..=6u8)
        .map(|n| {
            let path = keys.path().join(format!("stranger{n}"));
            PrivateKey::from(Ed25519Keypair::from_seed(&[n; 32]))
                .write_openssh_file(&path, LineEnding::LF)
                .unwrap();
            path
        })
        .collect();
    let accepted = kbd.client_key("ed25519");
    let mut items = vec![AgentItem::Key(&accepted)];
    items.extend(strangers.iter().map(|p| AgentItem::Key(p)));
    let agent = test_agent(&items).await;
    let script = Script::new(vec![
        Reply::Now(vec![KBD_PASSWORD]),
        Reply::Now(vec![KBD_CODE]),
    ]);
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(t.env().with_agent(agent.socket()));
    opts.ssh_prompter = Some(script.prompter());
    let conn = t.ws.declared("pg").unwrap();
    let mut s = connect(&t.ws, conn, Some(Secret::new(net.pg().password())), opts)
        .await
        .unwrap();
    assert_eq!(scalar(&mut s, "SELECT 1").await, "1");
    assert_eq!(script.seen().len(), 2, "both rounds asked after the key");
}

/// As `open`, sharing through `links`.
async fn open_shared(
    t: &Tunnel,
    net: &SshNet,
    prompter: Option<SshPrompter>,
    links: &SshLinks,
) -> Result<Session, ConnectError> {
    let mut opts = SessionOptions::default();
    opts.ssh_env = Some(t.env());
    opts.ssh_secrets = password(KBD_PASSWORD);
    opts.ssh_prompter = prompter;
    opts.ssh_links = Some(links.clone());
    let conn = t.ws.declared("pg").unwrap();
    connect(&t.ws, conn, Some(Secret::new(net.pg().password())), opts).await
}

#[tokio::test]
async fn sessions_on_one_link_answer_the_one_time_code_once() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    // One code only: a second sign-in would find the script empty and be cancelled.
    let script = Script::new(vec![Reply::Now(vec![KBD_CODE])]);
    let links = SshLinks::default();
    let mut a = open_shared(&t, &net, Some(script.prompter()), &links)
        .await
        .unwrap();
    let mut b = open_shared(&t, &net, Some(script.prompter()), &links)
        .await
        .unwrap();
    assert_eq!(scalar(&mut a, "SELECT 1").await, "1", "a runs");
    assert_eq!(scalar(&mut b, "SELECT 1").await, "1", "b runs");
    assert_eq!(script.seen().len(), 1, "one prompt for both sessions");
}

#[tokio::test]
async fn concurrent_sessions_wait_on_one_prompt() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let script = Script::new(vec![Reply::After(
        Duration::from_millis(500),
        vec![KBD_CODE],
    )]);
    let links = SshLinks::default();
    let (a, b) = tokio::join!(
        open_shared(&t, &net, Some(script.prompter()), &links),
        open_shared(&t, &net, Some(script.prompter()), &links),
    );
    let (mut a, mut b) = (a.unwrap(), b.unwrap());
    assert_eq!(scalar(&mut a, "SELECT 1").await, "1", "a runs");
    assert_eq!(scalar(&mut b, "SELECT 1").await, "1", "b runs");
    assert_eq!(
        script.seen().len(),
        1,
        "the second connect waited on the first one's prompt"
    );
}

#[tokio::test]
async fn a_session_that_cannot_ask_never_joins_a_prompting_open() {
    let net = ssh_net().await;
    let kbd = kbd_sshd_on(net.network()).await;
    let t = kbd_tunnel(&net, &kbd, KBD_OTP_USER, "");
    let script = Script::new(vec![Reply::After(Duration::from_secs(1), vec![KBD_CODE])]);
    let links = SshLinks::default();
    let (asking, silent) = tokio::join!(
        open_shared(&t, &net, Some(script.prompter()), &links),
        open_shared(&t, &net, None, &links),
    );
    let mut asking = asking.unwrap();
    assert_eq!(
        scalar(&mut asking, "SELECT 1").await,
        "1",
        "the prompting session runs"
    );
    assert!(
        matches!(
            silent.err(),
            Some(ConnectError::SshPromptUnavailable { .. })
        ),
        "a session without a prompter signs in on its own and is refused"
    );
    assert_eq!(script.seen().len(), 1, "only the prompting session asked");
}
