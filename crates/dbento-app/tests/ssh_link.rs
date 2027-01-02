//! The app's SSH plumbing: the context every connect carries, the SSH secrets a connect gets
//! and the fixes SSH failures show.
use dbento_app::host_keys::{HostKeyAnswer, HostKeyPrompt};
use dbento_app::runner::{Command, Event, RunnerSpec, spawn_on};
use dbento_app::ssh::{
    AUTH_HINT, CONNECT_HINT, JUMP_AUTH_HINT, NO_HOME, PROMPT_HINT, PROMPT_TIMEOUT_HINT, SshContext,
    TUNNEL_HINT, UNKNOWN_KEY_HINT, connect_message, not_trusted, ssh_hint, ssh_secrets,
    unknown_key,
};
use dbento_app::ssh::{SshFollow, TypedHop, apply_follow, jump_logins, ssh_follow};
use dbento_app::ssh::{failure_text, is_ssh_failure, not_trusted_text};
use dbento_core::{
    ConnectError, ConnectReason, HostKey, HostKeyProblem, MemoryStore, Secret, SecretError,
    SecretKey, SecretStore, SessionOptions, SshEnv, SshHome, SshLinks, SshSecrets, StatePaths,
    Workspace, ssh_password_env_var,
};
use std::path::{Path, PathBuf};

use crate::support::{
    Started, click_id, gear, label_of, open_connection_row, present, started, wait_real,
};
use gpui_kit::TestAppContext;
use std::sync::Arc;

/// A context over an empty home and state folder under `dir`, with no agent.
fn ctx(dir: &Path) -> SshContext {
    let state = StatePaths::in_dir(dir);
    let env = SshEnv::new(
        SshHome::new(dir.join("home"), "tester"),
        state.ssh_known_hosts.clone(),
    );
    SshContext::new(Some(env), Some(state))
}

/// A throwaway Ed25519 public key.
const KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICqzCt/eLjiYnme5P1CYozYfgd3otQ6E+HI5N0RPYe4m";

#[test]
fn host_keys_cross_threads() {
    fn movable<T: Clone + Send + Sync + 'static>() {}
    movable::<HostKey>();
}

#[test]
fn the_context_hands_core_its_env_and_the_secrets() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let mut secrets = SshSecrets::default();
    secrets.password = Some(Secret::new("pw"));
    let mut options = SessionOptions::default();
    c.apply(&mut options, secrets);
    assert_eq!(options.ssh_env.as_ref(), c.env.as_ref(), "the env");
    assert_eq!(
        options.ssh_secrets.password.as_ref().map(Secret::expose),
        Some("pw")
    );
    assert_eq!(
        c.home().map(SshHome::dir),
        Some(dir.path().join("home").as_path()),
        "home"
    );
}

#[tokio::test]
async fn a_context_without_ssh_has_no_home_and_asks_nobody() {
    let c = SshContext::none();
    assert!(
        c.env.is_none() && c.state.is_none() && c.home().is_none(),
        "nothing"
    );
    let key = HostKey::from_openssh("jump", 22, KEY).unwrap();
    let prompt = HostKeyPrompt {
        connection: "tun".into(),
        host: "jump".into(),
        port: 22,
        fingerprint: key.fingerprint(),
        key,
        via: Vec::new(),
        proxy_command: None,
    };
    assert_eq!(
        c.gate.wait(prompt).await,
        HostKeyAnswer::Unasked,
        "refused at once"
    );
}

const TUN: &str = "dbento = 1\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"jump\"\nuser = \"ops\"\n[connections.plain]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n";

fn ws() -> Workspace {
    Workspace::from_text(PathBuf::from("/w"), Path::new("/w/dbento.toml"), TUN).unwrap()
}

fn changed(file: PathBuf, port: u16, problem: HostKeyProblem) -> ConnectError {
    ConnectError::SshHostKeyChanged {
        host: "jump".into(),
        port,
        fingerprint: "SHA256:new".into(),
        file,
        line: 3,
        problem,
    }
}

/// A store that fails the test when anything asks it.
struct Untouchable;
impl SecretStore for Untouchable {
    fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
        panic!("the store was read")
    }
    fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
        panic!("the store was written")
    }
    fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
        panic!("the store was written")
    }
}

#[test]
fn a_tunnelled_connect_gets_the_pinned_password_and_the_passphrase() {
    let dir = tempfile::tempdir().unwrap();
    let (w, store) = (ws(), MemoryStore::new());
    store
        .set(
            &SecretKey::ssh_password("/w", "tun", "ops@jump:22"),
            &Secret::new("pw"),
        )
        .unwrap();
    store
        .set(
            &SecretKey::ssh_key_passphrase("/w", "tun"),
            &Secret::new("pp"),
        )
        .unwrap();
    let conn = w.connection("tun").unwrap();
    let got = ssh_secrets(&w, &conn, &ctx(dir.path()), &store, &|_| None).unwrap();
    assert_eq!(
        got.password.as_ref().map(Secret::expose),
        Some("pw"),
        "password"
    );
    assert_eq!(
        got.key_passphrase.as_ref().map(Secret::expose),
        Some("pp"),
        "passphrase"
    );
}

#[test]
fn the_ssh_password_falls_back_to_its_variable() {
    let dir = tempfile::tempdir().unwrap();
    let w = ws();
    let conn = w.connection("tun").unwrap();
    let var = ssh_password_env_var("tun");
    let env = move |v: &str| (v == var).then(|| "from-env".to_owned());
    let got = ssh_secrets(&w, &conn, &ctx(dir.path()), &MemoryStore::new(), &env).unwrap();
    assert_eq!(
        got.password.as_ref().map(Secret::expose),
        Some("from-env"),
        "variable"
    );
}

#[test]
fn a_connection_without_ssh_never_asks_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let w = ws();
    let conn = w.connection("plain").unwrap();
    let got = ssh_secrets(&w, &conn, &ctx(dir.path()), &Untouchable, &|_| None).unwrap();
    assert!(
        got.password.is_none() && got.key_passphrase.is_none(),
        "nothing"
    );
}

#[test]
fn without_a_home_a_tunnelled_connect_is_refused() {
    let w = ws();
    let conn = w.connection("tun").unwrap();
    let e = ssh_secrets(&w, &conn, &SshContext::none(), &Untouchable, &|_| None).unwrap_err();
    assert_eq!(e.message, NO_HOME, "the refusal");
}

#[test]
fn a_changed_key_in_dbentos_file_points_at_forget() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let e = changed(
        StatePaths::in_dir(dir.path()).ssh_known_hosts,
        22,
        HostKeyProblem::Changed,
    );
    assert_eq!(
        ssh_hint("tun", &e, &c).as_deref(),
        Some(
            "The SSH server's host key changed. If it was rotated on purpose, run `dbento ssh forget tun`, then connect again to check the new fingerprint."
        )
    );
}

#[test]
fn a_changed_key_of_a_withheld_host_points_at_its_line() {
    let dir = tempfile::tempdir().unwrap();
    let e = ConnectError::SshHostKeyChanged {
        host: "(withheld)".into(),
        port: 22,
        fingerprint: "SHA256:k".into(),
        file: "/home/u/.ssh/known_hosts".into(),
        line: 4,
        problem: HostKeyProblem::Changed,
    };
    assert_eq!(
        ssh_hint("tun", &e, &ctx(dir.path())).as_deref(),
        Some(
            "The SSH server's host key changed. If it was rotated on purpose, fix or delete line 4 of /home/u/.ssh/known_hosts, then connect again."
        )
    );
}

#[test]
fn a_changed_key_in_another_file_points_at_ssh_keygen() {
    let dir = tempfile::tempdir().unwrap();
    let e = changed(
        PathBuf::from("/home/u/.ssh/known_hosts"),
        2222,
        HostKeyProblem::Changed,
    );
    assert_eq!(
        ssh_hint("tun", &e, &ctx(dir.path())).as_deref(),
        Some(
            "The SSH server's host key changed in /home/u/.ssh/known_hosts. If it was rotated on purpose, remove the old entry with `ssh-keygen -R '[jump]:2222' -f '/home/u/.ssh/known_hosts'`, then connect again."
        )
    );
}

#[test]
fn revoked_and_unreadable_keys_never_point_at_forget() {
    let dir = tempfile::tempdir().unwrap();
    let file = PathBuf::from("/s/ssh_known_hosts");
    let c = ctx(dir.path());
    assert_eq!(
        ssh_hint(
            "tun",
            &changed(file.clone(), 22, HostKeyProblem::Revoked),
            &c
        )
        .as_deref(),
        Some(
            "The SSH server's host key is revoked in /s/ssh_known_hosts. Do not connect until the server's administrator replaces it."
        )
    );
    assert_eq!(
        ssh_hint("tun", &changed(file, 22, HostKeyProblem::Unreadable), &c).as_deref(),
        Some(
            "Line 3 of /s/ssh_known_hosts cannot be read. Fix or remove that line, then connect again."
        )
    );
}

#[test]
fn connect_auth_and_tunnel_failures_have_their_fixes() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let connect = ConnectError::SshConnect {
        address: "127.0.0.1:9".into(),
        message: "refused".into(),
        cause: ConnectReason::Other,
    };
    let auth = ConnectError::SshAuth {
        message: "no method left".into(),
        hop: None,
        missing: Vec::new(),
    };
    let tunnel = ConnectError::SshTunnel {
        message: "forwarding off".into(),
    };
    let unsupported = ConnectError::SshUnsupported {
        message: "Match".into(),
    };
    assert_eq!(ssh_hint("tun", &connect, &c).as_deref(), Some(CONNECT_HINT));
    assert_eq!(ssh_hint("tun", &auth, &c).as_deref(), Some(AUTH_HINT));
    assert_eq!(ssh_hint("tun", &tunnel, &c).as_deref(), Some(TUNNEL_HINT));
    assert_eq!(
        ssh_hint("tun", &unsupported, &c),
        None,
        "its message says it all"
    );
}

#[test]
fn an_unknown_key_becomes_a_prompt_with_its_fingerprint() {
    let key = HostKey::from_openssh("jump", 2222, KEY).unwrap();
    let e = ConnectError::SshHostKeyUnknown {
        host: "jump".into(),
        port: 2222,
        key: key.clone(),
    };
    let p = unknown_key("tun", &e).unwrap();
    assert_eq!(
        (
            p.connection.as_str(),
            p.host.as_str(),
            p.port,
            p.fingerprint.clone()
        ),
        ("tun", "jump", 2222, key.fingerprint())
    );
    assert_eq!(p.key, key, "the key trusting stores");
    let other = ConnectError::SshAuth {
        message: "no".into(),
        hop: None,
        missing: Vec::new(),
    };
    assert!(
        unknown_key("tun", &other).is_none(),
        "only an unknown key asks"
    );
}

#[test]
fn an_unknown_key_nobody_was_asked_about_names_the_trust_command() {
    let dir = tempfile::tempdir().unwrap();
    let key = HostKey::from_openssh("jump", 22, KEY).unwrap();
    let e = ConnectError::SshHostKeyUnknown {
        host: "jump".into(),
        port: 22,
        key,
    };
    let fix = UNKNOWN_KEY_HINT.replace("{conn}", "tun");
    assert_eq!(ssh_hint("tun", &e, &ctx(dir.path())), Some(fix.clone()));
    assert!(fix.contains("`dbento ssh trust tun`"), "{fix}");
}

#[test]
fn a_declined_or_conflicting_question_says_what_to_do() {
    let declined = not_trusted("tun", "jump", 22, HostKeyAnswer::Declined);
    assert_eq!(
        declined.message,
        "the SSH host key of jump:22 was not trusted"
    );
    assert_eq!(
        declined.fix.as_deref(),
        Some("Connect again to check the fingerprint, or run `dbento ssh trust tun`.")
    );
    let conflicting = not_trusted("tun", "jump", 22, HostKeyAnswer::Conflicting);
    assert!(
        conflicting.message.contains("two different host keys"),
        "{conflicting:?}"
    );
    assert!(
        conflicting
            .fix
            .as_deref()
            .is_some_and(|f| f.contains("administrator")),
        "{conflicting:?}"
    );
}

#[test]
fn a_message_without_its_own_fix_line_carries_the_ssh_fix() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let auth = ConnectError::SshAuth {
        message: "no method left".into(),
        hop: None,
        missing: Vec::new(),
    };
    assert_eq!(
        connect_message("tun", &auth, &c),
        format!("{auth}\nhint: {AUTH_HINT}")
    );
    let unsupported = ConnectError::SshUnsupported {
        message: "Match".into(),
    };
    assert_eq!(
        connect_message("tun", &unsupported, &c),
        unsupported.to_string(),
        "no fix"
    );
}

/// A tunnelled connection whose SSH host is an alias only the test home's `~/.ssh/config`
/// defines, pointing at a closed port: reaching 127.0.0.1:9 proves the app's SSH context was
/// applied, since the real home would not resolve the alias.
const UNREACHABLE: &str = "dbento = 1\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.tun.ssh]\nhost = \"dbento-test-jump\"\nuser = \"ops\"\nauth = \"password\"\n";

/// Writes the alias into the SSH home `support::services` gives the app (D-b7).
fn alias_home(s: &Started) {
    alias_at(s.files.path());
}

#[gpui_kit::test]
fn an_unreachable_ssh_server_names_the_ssh_address_and_its_fix(cx: &mut TestAppContext) {
    let s = started(cx, UNREACHABLE);
    alias_home(&s);
    open_connection_row(cx, s.win, "tun");
    wait_real(cx, "the failure", |cx| {
        present(cx, s.win, "connect-error-hint")
    });
    assert_eq!(
        label_of(cx, s.win, "connect-error-hint").as_deref(),
        Some(CONNECT_HINT)
    );
    let message = label_of(cx, s.win, "connect-error-message").unwrap();
    assert!(
        message.contains("127.0.0.1:9"),
        "names the SSH address: {message}"
    );
}

#[gpui_kit::test]
fn test_connection_tunnels_through_the_apps_ssh_home_and_shows_the_ssh_fix(
    cx: &mut TestAppContext,
) {
    let s = started(cx, UNREACHABLE);
    alias_home(&s);
    // Stored under the login the alias resolves to, so the SSH secret lookup has a hit to find.
    let store = s
        .shell
        .read_with(cx, |sh, _| Arc::clone(&sh.services().store));
    store
        .set(
            &SecretKey::ssh_password(s.dir.path(), "tun", "ops@127.0.0.1:9"),
            &Secret::new("pw"),
        )
        .unwrap();
    gear(cx, s.win, "tun");
    wait_real(cx, "the dialog", |cx| present(cx, s.win, "conn-name"));
    click_id(cx, s.win, "conn-test");
    wait_real(cx, "the test result", |cx| {
        label_of(cx, s.win, "conn-test-result").is_some_and(|l| l.starts_with("Failed: "))
    });
    let failed = label_of(cx, s.win, "conn-test-result").unwrap();
    assert!(
        failed.contains("127.0.0.1:9"),
        "dialled through the app's SSH home: {failed}"
    );
    assert!(failed.contains(CONNECT_HINT), "with the SSH fix: {failed}");
}

#[test]
fn every_ssh_variant_is_an_ssh_failure() {
    let key = HostKey::from_openssh("jump", 22, KEY).unwrap();
    let ssh = [
        ConnectError::SshConnect {
            address: "jump:22".into(),
            message: "refused".into(),
            cause: ConnectReason::Other,
        },
        ConnectError::SshAuth {
            message: "no method left".into(),
            hop: None,
            missing: Vec::new(),
        },
        ConnectError::SshUnsupported {
            message: "Match".into(),
        },
        ConnectError::SshHostKeyUnknown {
            host: "jump".into(),
            port: 22,
            key,
        },
        changed(PathBuf::from("/k"), 22, HostKeyProblem::Changed),
        ConnectError::SshTunnel {
            message: "no forward".into(),
        },
    ];
    for e in &ssh {
        assert!(is_ssh_failure(e), "{e:?}");
    }
    let db = ConnectError::Refused {
        address: "db:5432".into(),
        message: "refused".into(),
    };
    assert!(!is_ssh_failure(&db));
}

#[test]
fn an_ssh_failure_text_drops_the_database_secret_hint() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let auth = ConnectError::SshAuth {
        message: "no method left".into(),
        hop: None,
        missing: Vec::new(),
    };
    assert_eq!(
        failure_text("tun", &auth, Some("set DBENTO_SECRET_TUN"), &c),
        format!("{auth}\nhint: {AUTH_HINT}")
    );
    let db = ConnectError::Refused {
        address: "db:5432".into(),
        message: "refused".into(),
    };
    assert_eq!(
        failure_text("tun", &db, Some("set DBENTO_SECRET_TUN"), &c),
        format!("{db}\nhint: set DBENTO_SECRET_TUN"),
        "a database failure keeps it"
    );
    assert_eq!(failure_text("tun", &db, None, &c), db.to_string());
}

#[test]
fn a_declined_question_reads_as_one_text() {
    let f = not_trusted("tun", "jump", 22, HostKeyAnswer::Declined);
    assert_eq!(
        not_trusted_text("tun", "jump", 22, HostKeyAnswer::Declined),
        format!("{}\nhint: {}", f.message, f.fix.unwrap())
    );
}

/// UNREACHABLE with its database password left to the (empty) keychain, so the database
/// secret hint would ride along.
const UNREACHABLE_KEYCHAIN: &str = "dbento = 1\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"dbento-test-jump\"\nuser = \"ops\"\nauth = \"password\"\n";

/// Writes the `dbento-test-jump` alias into the SSH home `support::services(files)` gives.
fn alias_at(files: &Path) {
    let ssh = files.join("ssh-home").join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(
        ssh.join("config"),
        "Host dbento-test-jump\n  HostName 127.0.0.1\n  Port 9\n",
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ssh_failure_leaves_out_the_database_secret_hint() {
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(dir.path().join("dbento.toml"), UNREACHABLE_KEYCHAIN).unwrap();
    alias_at(files.path());
    let services = crate::support::services(files.path());
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "tun".into(),
        store: services.store,
        env: services.env,
        ssh: services.ssh,
        untrusted_file: false,
    };
    let r = spawn_on(&crate::support::here(), spec);
    let ev = r.events();
    r.send(Command::Connect);
    match crate::support::next_event(&ev).await {
        Event::ConnectFailed { message, fix, .. } => {
            assert!(
                message.contains("127.0.0.1:9"),
                "the SSH address: {message}"
            );
            assert!(
                !message.contains("dbento secret set"),
                "no database hint: {message}"
            );
            assert_eq!(fix.as_deref(), Some(CONNECT_HINT));
        }
        other @ (Event::Connected { .. }
        | Event::Executing { .. }
        | Event::StatementStarted { .. }
        | Event::NeedsConfirm { .. }
        | Event::Planned { .. }
        | Event::Batch { .. }
        | Event::Paused { .. }
        | Event::ParkedAtCap { .. }
        | Event::ParkExpired { .. }
        | Event::ParkReleased { .. }
        | Event::StatementDone { .. }
        | Event::RunDone { .. }
        | Event::Stopped { .. }
        | Event::SettingsChanged { .. }
        | Event::PrintedOtherwise { .. }
        | Event::PrintsSteadily { .. }
        | Event::SettingsLost { .. }
        | Event::Unasked { .. }
        | Event::Disconnected { .. }
        | Event::Target { .. }
        | Event::Settling { .. }
        | Event::Transaction { .. }
        | Event::TransactionLost { .. }
        | Event::TransactionEnded { .. }
        | Event::AfterStop { .. }
        | Event::TransactionFailed { .. }
        | Event::SettleFailed { .. }
        | Event::ExportProgress { .. }
        | Event::ExportDone { .. }
        | Event::CountProgress { .. }
        | Event::CountDone { .. }) => panic!("{other:?}"),
    }
}

fn at(body: &str) -> Workspace {
    Workspace::from_text(
        PathBuf::from("/w"),
        Path::new("/w/dbento.toml"),
        &format!("dbento = 1\n{body}"),
    )
    .unwrap()
}
fn pg(name: &str) -> String {
    format!(
        "[connections.{name}]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n"
    )
}
fn tun(name: &str, ssh_user: &str) -> String {
    format!(
        "{}[connections.{name}.ssh]\nhost = \"jump\"\nuser = \"{ssh_user}\"\n",
        pg(name)
    )
}
fn pw(name: &str, login: &str) -> SecretKey {
    SecretKey::ssh_password("/w", name, login)
}
fn pp(name: &str) -> SecretKey {
    SecretKey::ssh_key_passphrase("/w", name)
}
fn home() -> (tempfile::TempDir, SshHome) {
    let dir = tempfile::tempdir().unwrap();
    let home = SshHome::new(dir.path(), "tester");
    (dir, home)
}

#[test]
fn a_new_tunnelled_connection_stores_at_its_pinned_entries() {
    let (_d, home) = home();
    let f = ssh_follow(&at(""), "a", &at(&tun("a", "ops")), "a", Some(&home));
    assert_eq!(
        f,
        SshFollow {
            password_to: Some(pw("a", "ops@jump:22")),
            passphrase_to: Some(pp("a")),
            ..SshFollow::default()
        }
    );
}

#[test]
fn a_rename_on_the_same_login_moves_both_entries() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tun("a", "ops")),
        "a",
        &at(&tun("b", "ops")),
        "b",
        Some(&home),
    );
    assert_eq!(
        f.moves,
        vec![
            (pw("a", "ops@jump:22"), pw("b", "ops@jump:22")),
            (pp("a"), pp("b"))
        ]
    );
    assert!(f.drops.is_empty(), "{f:?}");
    assert_eq!(f.password_to, Some(pw("b", "ops@jump:22")));
}

#[test]
fn dropping_the_ssh_table_drops_both_entries() {
    let (_d, home) = home();
    let f = ssh_follow(&at(&tun("a", "ops")), "a", &at(&pg("a")), "a", Some(&home));
    assert_eq!(f.drops, vec![pw("a", "ops@jump:22"), pp("a")]);
    assert_eq!((f.password_to, f.passphrase_to), (None, None));
}

#[test]
fn another_ssh_login_drops_the_old_password_and_keeps_the_passphrase() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tun("a", "ops")),
        "a",
        &at(&tun("a", "dev")),
        "a",
        Some(&home),
    );
    assert_eq!(f.drops, vec![pw("a", "ops@jump:22")]);
    assert!(f.moves.is_empty(), "{f:?}");
    assert_eq!(f.password_to, Some(pw("a", "dev@jump:22")));
}

#[test]
fn without_a_home_the_password_has_no_entry_and_says_why() {
    let f = ssh_follow(&at(""), "a", &at(&tun("a", "ops")), "a", None);
    assert_eq!(f.password_to, None);
    assert_eq!(f.passphrase_to, Some(pp("a")));
    assert_eq!(f.problem.as_deref(), Some(NO_HOME));
}

#[test]
fn apply_follow_moves_then_stores_the_typed_password() {
    let (_d, home) = home();
    let store = MemoryStore::new();
    store.set(&pp("a"), &Secret::new("x")).unwrap();
    let f = ssh_follow(
        &at(&tun("a", "ops")),
        "a",
        &at(&tun("b", "ops")),
        "b",
        Some(&home),
    );
    apply_follow(&store, &f, Some(&Secret::new("x")), None, Vec::new()).unwrap();
    let held = |k: &SecretKey| store.get(k).unwrap().is_some();
    assert!(
        held(&pw("b", "ops@jump:22")),
        "the typed password lands at the new entry"
    );
    assert!(held(&pp("b")), "the passphrase moved");
    assert!(!held(&pp("a")), "the old passphrase entry is gone");
    assert!(
        !held(&pw("a", "ops@jump:22")),
        "nothing left at the old password entry"
    );
}

#[test]
fn the_ssh_keygen_path_is_quoted_for_the_shell() {
    let dir = tempfile::tempdir().unwrap();
    let e = changed(
        PathBuf::from("/home/u/it's here/known_hosts"),
        22,
        HostKeyProblem::Changed,
    );
    let hint = ssh_hint("tun", &e, &ctx(dir.path())).unwrap();
    assert!(
        hint.contains(r"`ssh-keygen -R jump -f '/home/u/it'\''s here/known_hosts'`"),
        "{hint}"
    );
}

#[test]
fn a_hop_prompt_carries_its_route_and_a_hop_sign_in_hint_names_no_secret() {
    let key = HostKey::from_openssh("inner", 22, KEY)
        .unwrap()
        .with_via(vec!["ops@bastion:22".into()]);
    let e = ConnectError::SshHostKeyUnknown {
        host: "inner".into(),
        port: 22,
        key,
    };
    assert_eq!(
        unknown_key("tun", &e).unwrap().via,
        ["ops@bastion:22"],
        "the prompt keeps the route"
    );
    let ctx = SshContext::none();
    let hop = ConnectError::SshAuth {
        message:
            "could not sign in as ops@bastion:22 (jump host 1 of 1); tried agent: none reachable"
                .into(),
        hop: Some((1, 1)),
        missing: Vec::new(),
    };
    let hint = ssh_hint("tun", &hop, &ctx).unwrap();
    assert_eq!(
        hint,
        JUMP_AUTH_HINT.replace("{conn}", "tun"),
        "the jump host hint, naming the connection"
    );
    assert!(
        hint.contains("Edit connection, Jump hosts"),
        "points at the dialog section: {hint}"
    );
    assert!(
        hint.contains("`dbento secret set --ssh-password --jump N tun`"),
        "the CLI form: {hint}"
    );
    assert!(
        !hint.contains("--ssh-password tun") && !hint.contains("--ssh-key-passphrase"),
        "never a bare target flag, which would overwrite the target's secret: {hint}"
    );
    let direct = ConnectError::SshAuth {
        message: "could not sign in as ops@db:22; tried password: rejected".into(),
        hop: None,
        missing: Vec::new(),
    };
    assert_eq!(
        ssh_hint("tun", &direct, &ctx).as_deref(),
        Some(AUTH_HINT),
        "the target keeps its hint"
    );
}

fn tunj(name: &str, jumps: &[&str]) -> String {
    let list: Vec<String> = jumps.iter().map(|j| format!("\"{j}\"")).collect();
    format!("{}jump = [{}]\n", tun(name, "ops"), list.join(", "))
}
fn hpw(name: &str, login: &str) -> SecretKey {
    SecretKey::ssh_jump_password("/w", name, login)
}
fn hpp(name: &str, login: &str) -> SecretKey {
    SecretKey::ssh_jump_key_passphrase("/w", name, login)
}
const B: &str = "ops@bastion:22";
const I: &str = "ops@inner:22";

#[test]
fn the_jump_hint_says_where_a_hop_password_goes() {
    assert_eq!(
        JUMP_AUTH_HINT,
        "A jump host signs in with your SSH agent, its own IdentityFile in ~/.ssh/config, or a password stored in Edit connection, Jump hosts (or `dbento secret set --ssh-password --jump N {conn}`).",
        "the spec's text"
    );
}

#[test]
fn jump_logins_list_the_route_outermost_first() {
    let (_d, home) = home();
    let ws = at(&tunj("a", &["ops@bastion", "dev@inner:2222"]));
    assert_eq!(
        jump_logins(&ws, "a", Some(&home)),
        Ok(vec![B.to_owned(), "dev@inner:2222".to_owned()]),
        "logins in route order"
    );
    assert_eq!(
        jump_logins(&at(&tun("a", "ops")), "a", Some(&home)),
        Ok(Vec::new()),
        "a direct tunnel has no hops"
    );
    assert_eq!(
        jump_logins(&at(&pg("a")), "a", Some(&home)),
        Ok(Vec::new()),
        "no ssh table, no hops"
    );
    assert_eq!(
        jump_logins(&ws, "a", None),
        Err(NO_HOME.to_owned()),
        "no home cannot resolve"
    );
}

#[test]
fn a_rename_moves_each_hop_entry_after_the_targets() {
    let (_d, home) = home();
    let hops = ["ops@bastion", "ops@inner"];
    let f = ssh_follow(
        &at(&tunj("a", &hops)),
        "a",
        &at(&tunj("b", &hops)),
        "b",
        Some(&home),
    );
    assert_eq!(
        f.moves,
        vec![
            (pw("a", "ops@jump:22"), pw("b", "ops@jump:22")),
            (pp("a"), pp("b")),
            (hpw("a", B), hpw("b", B)),
            (hpp("a", B), hpp("b", B)),
            (hpw("a", I), hpw("b", I)),
            (hpp("a", I), hpp("b", I)),
        ],
        "target entries first, then each hop in route order"
    );
    assert!(f.drops.is_empty(), "nothing dropped: {f:?}");
    assert_eq!(
        f.hop_logins,
        vec![B.to_owned(), I.to_owned()],
        "the saved route"
    );
    assert_eq!(
        f.hop_keys,
        vec![(hpw("b", B), hpp("b", B)), (hpw("b", I), hpp("b", I))],
        "each hop's entries under the saved name, parallel to the logins"
    );
}

#[test]
fn a_hop_gone_from_the_route_drops_its_entries_and_the_rest_stay() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion", "ops@inner"])),
        "a",
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        Some(&home),
    );
    assert_eq!(f.drops, vec![hpw("a", I), hpp("a", I)], "only the gone hop");
    assert!(f.moves.is_empty(), "same name, nothing moves: {f:?}");
    assert_eq!(
        f.hop_keys,
        vec![(hpw("a", B), hpp("a", B))],
        "the staying hop's entries"
    );
}

#[test]
fn a_hop_whose_login_changed_drops_the_old_entries() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        &at(&tunj("a", &["dev@bastion"])),
        "a",
        Some(&home),
    );
    assert_eq!(
        f.drops,
        vec![hpw("a", B), hpp("a", B)],
        "the old login's entries"
    );
    assert_eq!(
        f.hop_logins,
        vec!["dev@bastion:22".to_owned()],
        "the new route"
    );
}

#[test]
fn an_unresolvable_route_keeps_every_hop_entry() {
    let (_d, home) = home();
    // A hop on the target's own host and port is refused when the chain is built.
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        &at(&tunj("b", &["ops@bastion", "ops@jump"])),
        "b",
        Some(&home),
    );
    assert!(f.problem.is_some(), "the new side does not resolve: {f:?}");
    assert!(f.drops.is_empty(), "nothing dropped: {f:?}");
    assert_eq!(
        f.moves,
        vec![(pp("a"), pp("b"))],
        "only the unpinned passphrase moves; no hop entry does"
    );
    assert!(
        f.hop_logins.is_empty() && f.hop_keys.is_empty(),
        "no route to check against: {f:?}"
    );
}

#[test]
fn dropping_the_ssh_table_drops_the_hop_entries_too() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        &at(&pg("a")),
        "a",
        Some(&home),
    );
    assert_eq!(
        f.drops,
        vec![pw("a", "ops@jump:22"), pp("a"), hpw("a", B), hpp("a", B)],
        "target entries, then the hop's"
    );
    assert!(f.hop_keys.is_empty(), "no route left");
}

#[test]
fn a_typed_hop_secret_lands_only_under_its_shown_login() {
    let (_d, home) = home();
    let ws = at(&tunj("a", &["ops@bastion", "ops@inner"]));
    let f = ssh_follow(&ws, "a", &ws, "a", Some(&home));
    let store = MemoryStore::new();
    let typed: Vec<TypedHop> = vec![
        (B.to_owned(), Some(Secret::new("hp1")), None),
        (I.to_owned(), None, Some(Secret::new("hk2"))),
    ];
    let problems = apply_follow(&store, &f, None, None, typed).unwrap();
    assert!(problems.is_empty(), "both hops match: {problems:?}");
    let got = |k: &SecretKey| store.get(k).unwrap().map(|s| s.expose().to_owned());
    assert_eq!(
        got(&hpw("a", B)).as_deref(),
        Some("hp1"),
        "hop 1's password"
    );
    assert_eq!(
        got(&hpp("a", I)).as_deref(),
        Some("hk2"),
        "hop 2's passphrase"
    );
    assert_eq!(got(&hpp("a", B)), None, "nothing typed, nothing stored");
    assert_eq!(
        got(&pw("a", "ops@jump:22")),
        None,
        "the target's slot is never a hop's"
    );
}

#[test]
fn a_typed_hop_lands_under_the_renamed_connection() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        &at(&tunj("b", &["ops@bastion"])),
        "b",
        Some(&home),
    );
    let store = MemoryStore::new();
    let typed: Vec<TypedHop> = vec![(B.to_owned(), Some(Secret::new("hp1")), None)];
    assert!(
        apply_follow(&store, &f, None, None, typed)
            .unwrap()
            .is_empty(),
        "matches"
    );
    assert!(
        store.get(&hpw("b", B)).unwrap().is_some(),
        "stored under the new name"
    );
    assert!(
        store.get(&hpw("a", B)).unwrap().is_none(),
        "never under the old one"
    );
}

#[test]
fn a_typed_hop_whose_login_moved_is_not_stored_and_says_the_new_login() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion", "ops@inner"])),
        "a",
        &at(&tunj("a", &["dev@bastion"])),
        "a",
        Some(&home),
    );
    let store = MemoryStore::new();
    let typed: Vec<TypedHop> = vec![
        (B.to_owned(), Some(Secret::new("hp1")), None),
        (I.to_owned(), Some(Secret::new("hp2")), None),
        ("ops@far:22".to_owned(), None, None),
    ];
    let problems = apply_follow(&store, &f, None, None, typed).unwrap();
    assert_eq!(
        problems,
        vec![
            "jump host 1 is now dev@bastion:22".to_owned(),
            "jump host 2 is no longer on the route".to_owned(),
        ],
        "each refused hop says why; one with nothing typed says nothing"
    );
    for login in [B, "dev@bastion:22", I] {
        assert!(
            store.get(&hpw("a", login)).unwrap().is_none(),
            "nothing stored under {login}"
        );
    }
}

#[test]
fn an_unresolvable_route_stores_no_typed_hop_secret() {
    let (_d, home) = home();
    let f = ssh_follow(
        &at(&tunj("a", &["ops@bastion"])),
        "a",
        &at(&tunj("a", &["ops@bastion", "ops@jump"])),
        "a",
        Some(&home),
    );
    let store = MemoryStore::new();
    let typed: Vec<TypedHop> = vec![(B.to_owned(), Some(Secret::new("hp1")), None)];
    let problems = apply_follow(&store, &f, None, None, typed).unwrap();
    assert_eq!(
        problems,
        vec!["jump host 1 cannot be checked: the route does not resolve".to_owned()],
        "fails closed"
    );
    assert!(store.get(&hpw("a", B)).unwrap().is_none(), "nothing stored");
}

#[test]
fn a_refused_host_certificate_names_the_administrator_never_forget() {
    let dir = tempfile::tempdir().unwrap();
    let file = PathBuf::from("/s/ssh_known_hosts");
    let c = ctx(dir.path());
    assert_eq!(
        ssh_hint(
            "tun",
            &changed(file.clone(), 22, HostKeyProblem::RevokedCa),
            &c
        )
        .as_deref(),
        Some(
            "The SSH server's host certificate is signed by a CA revoked in /s/ssh_known_hosts. Do not connect until the server's administrator replaces it."
        )
    );
    for problem in [
        HostKeyProblem::CertExpired,
        HostKeyProblem::CertWrongPrincipal,
        HostKeyProblem::CertUntrustedCa,
    ] {
        assert_eq!(
            ssh_hint("tun", &changed(file.clone(), 22, problem), &c).as_deref(),
            Some(
                "The SSH server's host certificate was refused. Ask the server's administrator to fix it; Dbento never offers to trust a server whose certificate fails."
            ),
            "{problem:?}"
        );
    }
}

#[test]
fn prompt_failures_get_their_fixes_and_a_cancel_gets_none() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let unavailable = ConnectError::SshPromptUnavailable {
        login: "a@h:22".into(),
        hop: None,
        tried: String::new(),
    };
    let timed = ConnectError::SshPromptTimedOut {
        login: "a@h:22".into(),
        hop: None,
    };
    let cancelled = ConnectError::SshPromptCancelled {
        login: "a@h:22".into(),
        hop: None,
    };
    assert_eq!(
        ssh_hint("tun", &unavailable, &c).as_deref(),
        Some(PROMPT_HINT)
    );
    assert_eq!(
        ssh_hint("tun", &timed, &c).as_deref(),
        Some(PROMPT_TIMEOUT_HINT)
    );
    assert_eq!(ssh_hint("tun", &cancelled, &c), None);
    for e in [&unavailable, &timed, &cancelled] {
        assert!(is_ssh_failure(e), "{e}");
    }
}

#[test]
fn every_connect_through_the_context_carries_the_prompter() {
    let dir = tempfile::tempdir().unwrap();
    let mut options = SessionOptions::default();
    ctx(dir.path()).apply(&mut options, SshSecrets::default());
    assert!(options.ssh_prompter.is_some());
}

#[test]
fn only_apply_shared_hands_core_the_contexts_link_pool() {
    let dir = tempfile::tempdir().unwrap();
    let c = ctx(dir.path());
    let mut options = SessionOptions::default();
    options.ssh_links = Some(SshLinks::default());
    c.apply(&mut options, SshSecrets::default());
    assert!(options.ssh_links.is_none(), "apply never shares");
    c.clone().apply_shared(&mut options, SshSecrets::default());
    let links = options.ssh_links.as_ref().expect("apply_shared shares");
    assert!(
        links.same(&c.links),
        "a clone of the context hands out the same pool"
    );
    assert!(
        !links.same(&SshContext::none().links),
        "another context has its own pool"
    );
}

#[test]
fn an_env_ssh_password_sent_elsewhere_is_refused_with_the_form_fix() {
    let dir = tempfile::tempdir().unwrap();
    let w = ws();
    let conn = w.connection("tun").unwrap();
    let mut c = ctx(dir.path());
    let seen = dbento_core::MemoryEnvTargets::new();
    dbento_core::EnvTargets::add(
        &seen,
        "DBENTO_SSH_PASSWORD_TUN",
        &dbento_core::TargetDigest::of("elsewhere"),
    )
    .unwrap();
    c.env_targets = Arc::new(seen);
    let env = |v: &str| (v == ssh_password_env_var("tun")).then(|| "ssh-Secret-9".to_owned());
    let e = ssh_secrets(&w, &conn, &c, &MemoryStore::new(), &env).unwrap_err();
    assert!(
        e.message
            .contains("refusing to send DBENTO_SSH_PASSWORD_TUN"),
        "{}",
        e.message
    );
    assert!(!e.message.contains("ssh-Secret-9"), "{}", e.message);
    let fix = e.fix.expect("a fix");
    assert!(
        fix.contains("connection form") && fix.contains("dbento secret pin tun"),
        "{fix}"
    );
}

/// A context over a temp home whose record already sent the SSH password of `tun` elsewhere.
fn refusing_ctx(dir: &Path) -> SshContext {
    let seen = dbento_core::MemoryEnvTargets::new();
    let digest = dbento_core::TargetDigest::of("elsewhere");
    dbento_core::EnvTargets::add(&seen, &ssh_password_env_var("tun"), &digest).unwrap();
    SshContext {
        env_targets: Arc::new(seen),
        ..ctx(dir)
    }
}

fn ssh_env(v: &str) -> Option<String> {
    (v == ssh_password_env_var("tun")).then(|| "x".to_owned())
}

#[test]
fn a_refused_ssh_password_under_test_keeps_cores_fix_and_offers_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let w = ws();
    let conn = w.connection("tun").unwrap();
    let ctx = refusing_ctx(dir.path());
    let Err(f) = ssh_secrets(&w, &conn, &ctx, &MemoryStore::new(), &ssh_env) else {
        panic!("not refused")
    };
    assert!(f.message.contains("refusing to send"), "{}", f.message);
    let fix = f.fix.expect("core's fix");
    assert!(!fix.starts_with(dbento_app::ssh::RETARGET_HINT), "{fix}");
    assert!(f.retarget.is_empty(), "{:?}", f.retarget);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_ssh_password_in_a_tab_offers_its_new_target() {
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(dir.path().join("dbento.toml"), TUN).unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "tun".into(),
        store: Arc::new(MemoryStore::new()),
        env: Arc::new(ssh_env),
        ssh: refusing_ctx(files.path()),
        untrusted_file: false,
    };
    let r = spawn_on(&crate::support::here(), spec);
    let ev = r.events();
    r.send(Command::Connect);
    let Event::ConnectFailed { fix, retarget, .. } = crate::support::next_event(&ev).await else {
        panic!("not refused")
    };
    let fix = fix.expect("a fix");
    assert!(fix.starts_with(dbento_app::ssh::RETARGET_HINT), "{fix}");
    assert_eq!(retarget.len(), 1, "{retarget:?}");
    assert_eq!(retarget[0].variable, ssh_password_env_var("tun"));
}
