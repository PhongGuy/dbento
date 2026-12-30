//! Signing in to an SSH server whose user may hold a password: what the person is asked, and what
//! no error repeats.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use crate::ssh_support::password;
use dbento_core::{
    ConnectError, ConnectionConfig, History, HistoryEntry, HistoryOutcome, HostKeyStatus,
    MemoryEnvTargets, MemoryStore, Secret, SessionOptions, SshChainCheck, SshEnv, SshHome,
    SshPrompt, SshPromptCancelled, SshPromptRequest, SshPrompter, SshSecrets, StatePaths,
    Workspace, connect, jump_password_env_var, probe_host_key, resolve_ssh, resolve_ssh_secrets,
};
use dbento_testkit::PlantedSsh;
use tempfile::TempDir;

const CANARY: &str = "hunter2";
const QUESTION: &str = "Is planted-question your code?";

/// Connection `c` through an SSH server on `port` as `user`, with a home of its own.
struct Tunnelled {
    ws: Workspace,
    home: TempDir,
}

impl Tunnelled {
    fn new(user: &str, port: u16) -> Tunnelled {
        Tunnelled::with(user, port, "")
    }

    /// As `new`, with `rest` at the end of the ssh table.
    fn with(user: &str, port: u16, rest: &str) -> Tunnelled {
        let text = format!(
            "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"db\"\nuser = \"app\"\ndatabase = \"d\"\nssh = {{ host = \"127.0.0.1\", port = {port}, user = \"{user}\"{rest} }}\n"
        );
        let ws = Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), &text);
        Tunnelled {
            ws: ws.unwrap(),
            home: tempfile::tempdir().unwrap(),
        }
    }

    /// As `new` on a running `server`, whose key is trusted.
    fn on(user: &str, server: &PlantedSsh) -> Tunnelled {
        let t = Tunnelled::new(user, server.port());
        std::fs::write(t.known_hosts(), server.known_hosts_line("127.0.0.1")).unwrap();
        t
    }

    fn known_hosts(&self) -> PathBuf {
        StatePaths::in_dir(self.home.path()).ssh_known_hosts
    }

    fn conn(&self) -> &ConnectionConfig {
        self.ws.declared("c").unwrap()
    }

    async fn fails(&self, home: SshHome, prompter: Option<SshPrompter>) -> ConnectError {
        let mut opts = SessionOptions::default();
        opts.ssh_env = Some(SshEnv::new(home, self.known_hosts()));
        opts.ssh_prompter = prompter;
        let opened = connect(&self.ws, self.conn(), None, opts).await;
        opened.err().expect("the sign-in fails")
    }

    fn plain_home(&self) -> SshHome {
        SshHome::new(self.home.path(), "tester")
    }
}

/// Answers every question with `no`, keeping what it was asked.
#[derive(Clone, Default)]
struct Person(Arc<Mutex<Vec<SshPromptRequest>>>);

impl SshPrompt for Person {
    fn ask(
        &self,
        req: SshPromptRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<Secret>, SshPromptCancelled>> + Send>> {
        let answers = req.prompts.iter().map(|_| Secret::new("no")).collect();
        self.0.lock().unwrap().push(req);
        Box::pin(async move { Ok(answers) })
    }
}

/// `e` as the user, a log and the saved history get it.
fn every_text(e: &ConnectError) -> String {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("history.jsonl");
    let entry = HistoryEntry::new(
        SystemTime::now(),
        Path::new("/w"),
        "c",
        "SELECT 1",
        Duration::ZERO,
        HistoryOutcome::Failed {
            message: e.to_string(),
        },
    );
    History::open(&file).unwrap().append(&entry).unwrap();
    let saved = std::fs::read_to_string(&file).unwrap();
    assert!(saved.contains("SELECT 1"), "{saved}");
    format!("{e}\n{e:?}\n{saved}")
}

#[tokio::test]
async fn a_prompt_masks_the_login_and_keeps_the_question() {
    let server = PlantedSsh::start(QUESTION, "right").await;
    let address = format!("127.0.0.1:{}", server.port());
    for (user, shown) in [("ops:hunter2", "(withheld)"), ("ops", "ops")] {
        let t = Tunnelled::on(user, &server);
        let person = Person::default();
        let prompter = Some(SshPrompter::new(person.clone()));
        t.fails(t.plain_home(), prompter).await;
        let asked = person.0.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].connection, "c");
        assert_eq!(asked[0].login, format!("{shown}@{address}"));
        assert_eq!(asked[0].prompts[0].text, QUESTION);
    }
}

#[tokio::test]
async fn a_servers_question_stays_with_the_person() {
    let server = PlantedSsh::start(QUESTION, "right").await;
    let t = Tunnelled::on("ops:hunter2", &server);
    let person = Person::default();
    let refused = t
        .fails(t.plain_home(), Some(SshPrompter::new(person.clone())))
        .await;
    assert_eq!(person.0.lock().unwrap().len(), 1, "a person was asked");
    let nobody = t.fails(t.plain_home(), None).await;
    assert!(
        matches!(nobody, ConnectError::SshPromptUnavailable { .. }),
        "{nobody:?}"
    );
    for e in [refused, nobody] {
        let texts = every_text(&e);
        assert!(
            !texts.contains("planted-question") && !texts.contains(CANARY),
            "{texts}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_proxycommand_echoing_the_user_does_not_leak() {
    let Some(ssh) = crate::ssh_openssh_real::system_ssh() else {
        return;
    };
    // Unflagged first: the command's words do arrive, so their absence below is the gate's.
    for (user, heard) in [("ops", true), ("ops:hunter2", false)] {
        let t = Tunnelled::new(user, 1);
        let config = t.home.path().join("config");
        let command = "Host *\n  ProxyCommand sh -c 'echo no-way-for \"$0\" >&2; exit 1' %r\n";
        std::fs::write(&config, command).unwrap();
        let home = t.plain_home().with_openssh(&ssh, Some(config));
        let e = t.fails(home, None).await;
        let texts = every_text(&e);
        assert!(matches!(e, ConnectError::SshConnect { .. }), "{texts}");
        assert_eq!(texts.contains("no-way-for"), heard, "{texts}");
        assert!(!texts.contains(CANARY), "{texts}");
    }
}

#[tokio::test]
async fn the_stored_password_still_signs_in() {
    let server = PlantedSsh::start(QUESTION, "right").await;
    let t = Tunnelled::on("ops:team", &server);
    let resolved = resolve_ssh(t.conn(), t.ws.dir(), &t.plain_home()).unwrap();
    assert_eq!(
        resolved.login(),
        format!("ops:team@127.0.0.1:{}", server.port()),
        "the login a secret is stored for stays real"
    );
    let env = SshEnv::new(t.plain_home(), t.known_hosts());
    SshChainCheck::open(t.conn(), &resolved, &env, &password("right"))
        .await
        .expect("a `:` is legal in a user");
    let e = SshChainCheck::open(t.conn(), &resolved, &env, &SshSecrets::default())
        .await
        .unwrap_err();
    assert!(!format!("{e}\n{e:?}").contains("ops:team"), "{e:?}");
}

#[tokio::test]
async fn a_host_key_prompt_masks_the_route() {
    let bastion = PlantedSsh::start(QUESTION, "right").await;
    let target = PlantedSsh::start(QUESTION, "right").await;
    for (user, shown) in [("ops:hunter2", "(withheld)"), ("ops", "ops")] {
        let jump = format!(", jump = [\"{user}@localhost:{}\"]", bastion.port());
        let t = Tunnelled::with("u", target.port(), &jump);
        std::fs::write(t.known_hosts(), bastion.known_hosts_line("localhost")).unwrap();
        let resolved = resolve_ssh(t.conn(), t.ws.dir(), &t.plain_home()).unwrap();
        let alias = resolved.jumps[0].alias.clone();
        let secrets = resolve_ssh_secrets(
            &t.ws,
            t.conn(),
            &resolved,
            &MemoryStore::new(),
            &move |v| (v == jump_password_env_var(&alias)).then(|| "right".to_owned()),
            &MemoryEnvTargets::new(),
        )
        .unwrap();
        let env = SshEnv::new(t.plain_home(), t.known_hosts());
        let key = match probe_host_key(&t.ws, t.conn(), &env, &secrets).await {
            Ok(HostKeyStatus::Unknown(key)) => key,
            other => panic!("expected the target's unknown key: {other:?}"),
        };
        assert_eq!(key.port(), target.port());
        assert_eq!(key.via(), [format!("{shown}@localhost:{}", bastion.port())]);
        assert!(!format!("{key:?}").contains(CANARY), "{key:?}");
    }
}
