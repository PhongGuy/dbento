//! No text core gives a shell holds a password that sits in a plain field, and no call writes to
//! `dbento.toml`.

use std::path::Path;
use std::time::{Duration, SystemTime};

use dbento_core::{
    ApprovalTarget, ConnectError, History, HistoryEntry, HistoryOutcome, SessionOptions, SshEnv,
    SshHome, StatePaths, Workspace, connect, ssh_warnings,
};
use dbento_testkit::{CANARY, canary_fields, canary_toml, closed_port};

/// Temporary folders for the workspace and the state, neither the user's own.
struct Canaries {
    dir: tempfile::TempDir,
    state: tempfile::TempDir,
    port: u16,
}

impl Canaries {
    fn new(toml: &str, port: u16) -> Canaries {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        Canaries {
            dir,
            state: tempfile::tempdir().unwrap(),
            port,
        }
    }

    fn workspace(&self) -> Workspace {
        Workspace::open(self.dir.path()).unwrap()
    }

    fn home(&self) -> SshHome {
        SshHome::new(self.state.path(), "tester")
    }

    fn env(&self) -> SshEnv {
        let known = StatePaths::in_dir(self.state.path()).ssh_known_hosts;
        SshEnv::new(self.home(), known)
    }

    /// Every text core offers about every connection, each after its connection's name.
    async fn texts(&self) -> Vec<String> {
        let ws = self.workspace();
        let mut texts = ssh_warnings(&ws, &self.home());
        for field in canary_fields(self.port) {
            let conn = ws.declared(field.name).unwrap();
            texts.push(format!("{}: {}", field.name, conn.display_target()));
            let approval = ApprovalTarget::of(conn);
            texts.push(format!("{}: {approval:?}", field.name));
            if !field.opens {
                continue;
            }
            let mut opts = SessionOptions::default();
            opts.ssh_env = Some(self.env());
            let opened = connect(&ws, conn, None, opts).await;
            let e = opened.err().unwrap_or_else(|| panic!("{}", field.name));
            texts.push(format!("{}: {e}\n{e:?}\n{}", field.name, self.saved(&e)));
        }
        texts
    }

    /// The history file after `e` ended a statement.
    fn saved(&self, e: &ConnectError) -> String {
        let file = self.state.path().join("history.jsonl");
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
        std::fs::read_to_string(&file).unwrap()
    }
}

#[tokio::test]
async fn no_field_leaks_its_canary() {
    let port = closed_port();
    let c = Canaries::new(&canary_toml(port), port);
    let texts = c.texts().await;
    assert!(texts.len() > canary_fields(port).len(), "{texts:?}");
    let leaks: Vec<&String> = texts.iter().filter(|t| t.contains(CANARY)).collect();
    assert!(leaks.is_empty(), "{leaks:#?}");
}

#[tokio::test]
async fn dbento_toml_keeps_its_bytes() {
    let port = closed_port();
    let toml = canary_toml(port);
    let c = Canaries::new(&toml, port);
    c.texts().await;
    let now = std::fs::read(c.dir.path().join("dbento.toml")).unwrap();
    assert_eq!(now, toml.as_bytes());
}
