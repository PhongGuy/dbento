//! QA under gpui-pilot: the connection form's SSH section, the host-key question before a
//! query runs through the tunnel, and a changed key refused without a question.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args, rows_loaded};
use dbento_app::ssh_form::SSH_HOST_NOTE;
use dbento_core::paths::STATE_DIR_VAR;
use dbento_core::{StatePaths, ssh_password_env_var};
use dbento_pilot::SSH_HOME_VAR;
use dbento_testkit::{InnerSshd, SSH_KEY_USER, SSH_PASSWORD, SSH_USER, SshNet};
use serde_json::{Map, Value, json};

const PW_VAR: &str = "DBENTO_SECRET_TEST_TUN_PW";
/// A throwaway Ed25519 public key that is not the fixture's.
const OTHER_KEY: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICqzCt/eLjiYnme5P1CYozYfgd3otQ6E+HI5N0RPYe4m";

async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

async fn fill(pilot: &Pilot, id: &str, text: &str) {
    pilot
        .ok("type", json!({ "target": { "id": [id] }, "text": text }))
        .await;
}

async fn shot(pilot: &Pilot, file: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(file) }))
            .await;
    }
}

/// `tun`: Postgres through the fixture's SSH server with password auth.
fn tunnel_toml(f: &SshNet) -> String {
    format!(
        "dbento = 1\n\n[connections.tun]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\nsecret = {{ env = \"{PW_VAR}\" }}\n[connections.tun.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{SSH_USER}\"\nauth = \"password\"\n",
        f.db_host(),
        f.db_port(),
        f.pg().database(),
        f.pg().user(),
        f.ssh_port(),
    )
}

/// The app headless on `ws`, its state in `state` (also its SSH home, so the system ssh and
/// `~/.ssh` stay out of it), both passwords in its environment.
async fn launch(f: &SshNet, ws: &Path, state: &Path) -> Pilot {
    let pilot = Pilot::start().await;
    let mut env = Map::new();
    env.insert(PW_VAR.into(), f.pg().password().into());
    env.insert(ssh_password_env_var("tun"), SSH_PASSWORD.into());
    env.insert(STATE_DIR_VAR.into(), state.display().to_string().into());
    env.insert(SSH_HOME_VAR.into(), state.display().to_string().into());
    env.insert("USER".into(), "tester".into());
    let mut args = launch_args("headless", ws);
    args["env"] = Value::Object(env);
    pilot.ok("launch", args).await;
    pilot
}

#[tokio::test(flavor = "multi_thread")]
async fn the_connection_form_has_an_ssh_section_with_its_note() {
    let ws = common::sqlite_workspace();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    // Tall enough that the SSH tick is in view without scrolling.
    args["height"] = json!(900);
    pilot.ok("launch", args).await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["connection-new"] } }))
        .await;
    click(&pilot, "connection-new").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["conn-ssh"] } }))
        .await;
    click(&pilot, "conn-ssh").await;
    let tree = until(&pilot, "the SSH rows", |t| {
        find_node(t, "conn-ssh-host").is_some()
    })
    .await;
    for id in [
        "conn-ssh-port",
        "conn-ssh-user",
        "conn-ssh-auth",
        "conn-ssh-identity",
        "conn-ssh-password",
        "conn-ssh-key-passphrase",
        "conn-ssh-keepalive",
    ] {
        assert!(find_node(&tree, id).is_some(), "{id}");
    }
    assert_eq!(name(&tree, "conn-ssh-note"), Some(SSH_HOST_NOTE));
    shot(&pilot, "ssh-form.png").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_host_key_asks_once_then_the_query_runs() {
    let f = dbento_testkit::ssh_net().await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(ws.path().join("dbento.toml"), tunnel_toml(&f)).unwrap();
    let pilot = launch(&f, ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-tun").await;
    let tree = until(&pilot, "the host key question", |t| {
        find_node(t, "host-key-trust").is_some()
    })
    .await;
    let detail = name(&tree, "confirm-detail").unwrap_or_default();
    assert!(detail.contains(f.fingerprint()), "{detail}");
    shot(&pilot, "ssh-host-key.png").await;
    click(&pilot, "host-key-trust").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    fill(&pilot, "editor", "SELECT 41 + 1").await;
    click(&pilot, "run-all").await;
    until(&pilot, "the answer", |t| name(t, "cell-0-0") == Some("42")).await;
    let known = std::fs::read_to_string(StatePaths::in_dir(state.path()).ssh_known_hosts).unwrap();
    assert!(
        known.contains(&format!("[127.0.0.1]:{}", f.ssh_port())),
        "{known}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_host_key_is_refused_with_the_forget_command() {
    let f = dbento_testkit::ssh_net().await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(ws.path().join("dbento.toml"), tunnel_toml(&f)).unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {OTHER_KEY}\n", f.ssh_port()),
    )
    .unwrap();
    let pilot = launch(&f, ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-tun").await;
    let tree = until(&pilot, "the refusal", |t| {
        name(t, "connect-error-hint").is_some_and(|h| h.contains("dbento ssh forget tun"))
    })
    .await;
    assert!(
        find_node(&tree, "host-key-trust").is_none(),
        "no question for a changed key"
    );
    shot(&pilot, "ssh-host-key-changed.png").await;
}

/// `tun` routed by the stand-in home's `.ssh/config` through the fixture to a second sshd.
fn jump_toml(f: &SshNet) -> String {
    format!(
        "dbento = 1\n\n[connections.tun]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\nsecret = {{ env = \"{PW_VAR}\" }}\n[connections.tun.ssh]\nhost = \"inner\"\nauth = \"password\"\n",
        f.db_host(),
        f.db_port(),
        f.pg().database(),
        f.pg().user(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn two_unknown_hop_keys_are_asked_in_turn_then_the_query_runs() {
    let f = dbento_testkit::ssh_net().await;
    let inner = dbento_testkit::sshd_on(f.network()).await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(state.path().join(".ssh")).unwrap();
    let config = format!(
        "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_KEY_USER}\n  IdentityFile {}\n",
        inner.alias(),
        f.ssh_port(),
        f.client_key("ed25519").display()
    );
    std::fs::write(state.path().join(".ssh/config"), config).unwrap();
    std::fs::write(ws.path().join("dbento.toml"), jump_toml(&f)).unwrap();
    let pilot = launch(&f, ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-tun").await;
    until(&pilot, "the jump host's question", |t| {
        name(t, "confirm-detail").is_some_and(|d| d.contains(f.fingerprint()))
    })
    .await;
    click(&pilot, "host-key-trust").await;
    let route = format!("reached through {SSH_KEY_USER}@127.0.0.1:{}", f.ssh_port());
    until(&pilot, "the final host's question", |t| {
        name(t, "confirm-detail")
            .is_some_and(|d| d.contains(inner.fingerprint()) && d.contains(&route))
    })
    .await;
    shot(&pilot, "ssh-jump-host-key.png").await;
    click(&pilot, "host-key-trust").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    fill(&pilot, "editor", "SELECT 41 + 1").await;
    click(&pilot, "run-all").await;
    until(&pilot, "the answer", |t| name(t, "cell-0-0") == Some("42")).await;
    let known = std::fs::read_to_string(StatePaths::in_dir(state.path()).ssh_known_hosts).unwrap();
    assert!(
        known.contains(&format!("[127.0.0.1]:{}", f.ssh_port())) && known.contains(inner.alias()),
        "both keys stored: {known}"
    );
}

/// The stand-in home routes `inner` through `bastion`, a password-only hop: no
/// IdentityFile, no default key in the home and no agent.
fn password_bastion_config(f: &SshNet, inner: &InnerSshd) -> String {
    format!(
        "Host inner\n  HostName {}\n  User {SSH_USER}\n  ProxyJump bastion\nHost bastion\n  HostName 127.0.0.1\n  Port {}\n  User {SSH_USER}\n",
        inner.alias(),
        f.ssh_port(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_jump_host_password_typed_in_edit_connection_tests_saves_and_connects() {
    let f = dbento_testkit::ssh_net().await;
    let inner = dbento_testkit::sshd_on(f.network()).await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::create_dir_all(state.path().join(".ssh")).unwrap();
    std::fs::write(
        state.path().join(".ssh/config"),
        password_bastion_config(&f, &inner),
    )
    .unwrap();
    std::fs::write(ws.path().join("dbento.toml"), jump_toml(&f)).unwrap();
    let pilot = launch(&f, ws.path(), state.path()).await;
    until(&pilot, "the connection row", |t| {
        find_node(t, "connection-tun").is_some()
    })
    .await;
    pilot
        .ok("hover", json!({ "target": { "id": ["connection-tun"] } }))
        .await;
    pilot
        .ok(
            "tree",
            json!({ "wait_for": { "id": ["edit-connection-tun"] } }),
        )
        .await;
    click(&pilot, "edit-connection-tun").await;
    let bastion = format!("{SSH_USER}@127.0.0.1:{}", f.ssh_port());
    let tree = until(&pilot, "the jump hosts section", |t| {
        find_node(t, "conn-jump-hosts").is_some()
    })
    .await;
    assert_eq!(
        name(&tree, "conn-jump-1-login"),
        Some(bastion.as_str()),
        "hop 1 named by its login"
    );
    assert!(
        find_node(&tree, "conn-jump-2-login").is_none(),
        "one hop: {tree}"
    );
    // The section sits under the body's fold; wheel the body down until the field is in view.
    let body = bounds(&tree, "conn-body");
    pilot
        .ok(
            "scroll",
            json!({ "target": { "x": body.x + body.w / 2.0, "y": body.y + body.h / 2.0 }, "notches": 20, "settle_ms": 300 }),
        )
        .await;
    let tree = pilot.ok("tree", json!({})).await;
    let field = bounds(&tree, "conn-jump-1-password");
    assert!(
        field.y >= body.y - 0.5 && field.y + field.h <= body.y + body.h + 0.5,
        "hop password {field:?} is not wholly inside the body {body:?}"
    );
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["conn-jump-1-password"] }, "text": SSH_PASSWORD, "redact": true }),
        )
        .await;
    shot(&pilot, "ssh-jump-hosts.png").await;
    click(&pilot, "conn-test").await;
    for key in [f.fingerprint(), inner.fingerprint()] {
        until(&pilot, "a host key question", |t| {
            name(t, "confirm-detail").is_some_and(|d| d.contains(key))
        })
        .await;
        click(&pilot, "host-key-trust").await;
    }
    let tree = until(&pilot, "the test result", |t| {
        name(t, "conn-test-result").is_some_and(|s| s != "Testing\u{2026}")
    })
    .await;
    assert_eq!(
        name(&tree, "conn-test-result"),
        Some("Connected"),
        "Test signs the hop in with the typed, unsaved password: {tree}"
    );
    click(&pilot, "conn-save").await;
    until(&pilot, "the dialog closes", |t| {
        find_node(t, "conn-dialog").is_none()
    })
    .await;
    // The hop entry is written off the UI thread after the dialog closes. Test with nothing
    // typed reads the stored entry, so it reads "Connected" once the write has landed.
    pilot
        .ok("hover", json!({ "target": { "id": ["connection-tun"] } }))
        .await;
    pilot
        .ok(
            "tree",
            json!({ "wait_for": { "id": ["edit-connection-tun"] } }),
        )
        .await;
    click(&pilot, "edit-connection-tun").await;
    until(&pilot, "the dialog again", |t| {
        find_node(t, "conn-jump-1-password").is_some()
    })
    .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        click(&pilot, "conn-test").await;
        let tree = until(&pilot, "a stored-entry test result", |t| {
            name(t, "conn-test-result").is_some_and(|s| s != "Testing\u{2026}")
        })
        .await;
        if name(&tree, "conn-test-result") == Some("Connected") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Test never read the stored hop password: {tree}"
        );
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
    click(&pilot, "conn-cancel").await;
    until(&pilot, "the dialog closes again", |t| {
        find_node(t, "conn-dialog").is_none()
    })
    .await;
    common::open_connection(&pilot, "connection-tun").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    fill(&pilot, "editor", "SELECT 41 + 1").await;
    click(&pilot, "run-all").await;
    until(&pilot, "the answer", |t| name(t, "cell-0-0") == Some("42")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamodb_connection_offers_ssh_with_the_endpoint_note() {
    use dbento_app::ssh_form::SSH_DYNAMO_HOST_NOTE;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["connection-new"] } }))
        .await;
    click(&pilot, "connection-new").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "conn-name").is_some()
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "role": "Tab", "name": "DynamoDB" } }),
        )
        .await;
    let tree = until(&pilot, "the DynamoDB form with its SSH tick", |t| {
        find_node(t, "conn-region").is_some() && find_node(t, "conn-ssh").is_some()
    })
    .await;
    // The engine grid pushes the SSH tick under the body's fold; wheel it into view first.
    let body = bounds(&tree, "conn-body");
    pilot
        .ok(
            "scroll",
            json!({ "target": { "x": body.x + body.w / 2.0, "y": body.y + body.h / 2.0 }, "notches": 20, "settle_ms": 300 }),
        )
        .await;
    click(&pilot, "conn-ssh").await;
    let tree = until(&pilot, "the SSH rows", |t| {
        find_node(t, "conn-ssh-host").is_some()
    })
    .await;
    assert_eq!(name(&tree, "conn-ssh-note"), Some(SSH_DYNAMO_HOST_NOTE));
    assert!(
        find_node(&tree, "conn-ssh-plaintext").is_none(),
        "DynamoDB has no tls key to be off"
    );
    shot(&pilot, "ssh-form-dynamodb.png").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dynamodb_query_runs_through_the_tunnel() {
    use dbento_testkit::{DY_ACCESS_KEY, DY_SECRET, DY_SECRET_VAR, ORDERS};
    let f = dbento_testkit::ssh_net().await;
    let (db, on) = dbento_testkit::moto_on(f.network()).await;
    let port = f.forward(&on.alias, 5000).await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let toml = format!(
        "dbento = 1\n\n[connections.dy]\nengine = \"dynamodb\"\nregion = \"{}\"\nendpoint = \"http://127.0.0.1:{port}\"\naccess_key_id = \"{DY_ACCESS_KEY}\"\nsecret = {{ env = \"{DY_SECRET_VAR}\" }}\n[connections.dy.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{SSH_USER}\"\nauth = \"password\"\n",
        db.region(),
        f.ssh_port()
    );
    std::fs::write(ws.path().join("dbento.toml"), toml).unwrap();
    let known = StatePaths::in_dir(state.path()).ssh_known_hosts;
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {}\n", f.ssh_port(), f.host_key()),
    )
    .unwrap();
    let pilot = Pilot::start().await;
    let mut env = Map::new();
    env.insert(DY_SECRET_VAR.into(), DY_SECRET.into());
    env.insert(ssh_password_env_var("dy"), SSH_PASSWORD.into());
    env.insert(
        STATE_DIR_VAR.into(),
        state.path().display().to_string().into(),
    );
    env.insert(
        SSH_HOME_VAR.into(),
        state.path().display().to_string().into(),
    );
    env.insert("USER".into(), "tester".into());
    let mut args = launch_args("headless", ws.path());
    args["env"] = Value::Object(env);
    pilot.ok("launch", args).await;
    common::open_connection(&pilot, "connection-dy").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    fill(
        &pilot,
        "editor",
        "SELECT pk FROM \"orders\" WHERE pk = 'cust1'",
    )
    .await;
    click(&pilot, "run-all").await;
    until(&pilot, "the rows through the tunnel", |t| {
        find_node(t, "footer-rows").is_some() && rows_loaded(t) == (ORDERS / 5) as u64
    })
    .await;
}
