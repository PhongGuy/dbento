//! QA under gpui-pilot: an SSH server that asks for a password and a one-time code at sign-in,
//! answered in the masked prompt, and a cancelled prompt.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args};
use dbento_core::StatePaths;
use dbento_core::paths::STATE_DIR_VAR;
use dbento_pilot::SSH_HOME_VAR;
use dbento_testkit::{KBD_CODE, KBD_OTP_USER, KBD_PASSWORD, KbdSshd, SshNet, kbd_sshd_on, ssh_net};
use serde_json::{Map, Value, json};

const PW_VAR: &str = "DBENTO_SECRET_TEST_TUN_PW";

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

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

/// After OK or Cancel: this modal closes at once, though the next may already be up.
async fn closed(pilot: &Pilot) {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        let tree = pilot.ok("tree", json!({})).await;
        if find_node(&tree, "ssh-prompt-ok").is_none() {
            return;
        }
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

/// The app headless on `ws` with `state` as its state folder and SSH home, `tun` going through
/// the PAM sshd as the one-time-code user with no SSH secret stored, its host key trusted.
async fn launch(f: &SshNet, kbd: &KbdSshd, ws: &Path, state: &Path) -> Pilot {
    let toml = format!(
        "dbento = 1\n\n[connections.tun]\nengine = \"postgres\"\nhost = \"{}\"\nport = {}\ndatabase = \"{}\"\nuser = \"{}\"\ntls = \"off\"\nsecret = {{ env = \"{PW_VAR}\" }}\n[connections.tun.ssh]\nhost = \"127.0.0.1\"\nport = {}\nuser = \"{KBD_OTP_USER}\"\n",
        f.db_host(),
        f.db_port(),
        f.pg().database(),
        f.pg().user(),
        kbd.ssh_port()
    );
    std::fs::write(ws.join("dbento.toml"), toml).unwrap();
    let known = StatePaths::in_dir(state).ssh_known_hosts;
    std::fs::create_dir_all(known.parent().unwrap()).unwrap();
    std::fs::write(
        &known,
        format!("[127.0.0.1]:{} {}\n", kbd.ssh_port(), kbd.host_key()),
    )
    .unwrap();
    let pilot = Pilot::start().await;
    let mut env = Map::new();
    env.insert(PW_VAR.into(), f.pg().password().into());
    env.insert(STATE_DIR_VAR.into(), state.display().to_string().into());
    env.insert(SSH_HOME_VAR.into(), state.display().to_string().into());
    env.insert("USER".into(), "tester".into());
    let mut args = launch_args("headless", ws);
    args["env"] = Value::Object(env);
    pilot.ok("launch", args).await;
    pilot
}

/// Answers every prompt until `done` holds and no question has shown for `QUIET` (each session
/// of the connection asks for itself, and a later one may start after the editor shows): the
/// password into a masked field, the code into a plain one. Returns how many it answered.
async fn answer_until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> usize {
    const QUIET: Duration = Duration::from_secs(2);
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut answered = 0;
    let mut asked = Instant::now();
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if find_node(&tree, "ssh-prompt-ok").is_some() {
            asked = Instant::now();
        } else if done(&tree) && asked.elapsed() >= QUIET {
            return answered;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        let Some(label) = name(&tree, "ssh-prompt-label-0").map(str::to_owned) else {
            pilot.ok("wait", json!({ "ms": 50 })).await;
            continue;
        };
        let (text, masked) = if label.contains("Password") {
            (KBD_PASSWORD, true)
        } else {
            (KBD_CODE, false)
        };
        let typed = pilot
            .ok(
                "type",
                json!({ "target": { "id": ["ssh-prompt-field-0"] }, "text": text }),
            )
            .await;
        assert_eq!(
            typed["masked"].as_bool().unwrap_or(false),
            masked,
            "{label}: {typed}"
        );
        // A masked answer never shows: not in the type reply, not anywhere in the tree.
        if masked {
            let tree = pilot.ok("tree", json!({})).await;
            for shown in [typed.to_string(), tree.to_string()] {
                assert!(!shown.contains(text), "{label} shows its answer: {shown}");
            }
        }
        click(pilot, "ssh-prompt-ok").await;
        answered += 1;
        closed(pilot).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_one_time_code_server_is_answered_in_the_masked_prompt_then_the_query_runs() {
    let f = ssh_net().await;
    let kbd = kbd_sshd_on(f.network()).await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pilot = launch(&f, &kbd, ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-tun").await;
    let tree = until(&pilot, "the first SSH question", |t| {
        find_node(t, "ssh-prompt-field-0").is_some()
    })
    .await;
    let login = format!("{KBD_OTP_USER}@127.0.0.1:{}", kbd.ssh_port());
    assert_eq!(name(&tree, "ssh-prompt-login"), Some(login.as_str()));
    assert!(find_node(&tree, "ssh-prompt-cancel").is_some());
    let mut answered =
        answer_until(&pilot, "the editor", |t| find_node(t, "editor").is_some()).await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "SELECT 41 + 1" }),
        )
        .await;
    // Typing can start one more session (the editor's completion), which asks in turn.
    answered += answer_until(&pilot, "no question over the editor", |_| true).await;
    click(&pilot, "run-all").await;
    answered += answer_until(&pilot, "the answer", |t| name(t, "cell-0-0") == Some("42")).await;
    assert!(
        answered >= 2,
        "the password and the code were asked: {answered}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_prompt_ends_the_connect_with_its_reason_and_no_fix() {
    let f = ssh_net().await;
    let kbd = kbd_sshd_on(f.network()).await;
    let (ws, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let pilot = launch(&f, &kbd, ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-tun").await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if name(&tree, "connect-error-message")
            .is_some_and(|m| m.contains("was cancelled at the server's prompt"))
        {
            assert!(
                find_node(&tree, "connect-error-hint").is_none(),
                "a cancel has no fix: {tree}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "the cancel never showed: {tree}");
        if find_node(&tree, "ssh-prompt-cancel").is_some() {
            click(&pilot, "ssh-prompt-cancel").await;
            closed(&pilot).await;
        } else {
            pilot.ok("wait", json!({ "ms": 50 })).await;
        }
    }
}
