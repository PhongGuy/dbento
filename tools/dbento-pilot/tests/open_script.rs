//! Scripts and Add to workspace under gpui-pilot, reached through the recent lists because the
//! native file dialogs cannot be driven.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node};
use serde_json::{Value, json};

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
async fn launch(pilot: &Pilot, args: &[&Path], state: &Path) {
    let args = json!({
        "mode": "headless", "build": false, "width": 1280, "height": 800, "scale": 1.0,
        "args": args, "env": { "DBENTO_STATE_DIR": state },
    });
    pilot.ok("launch", args).await;
}
async fn close(pilot: &Pilot) {
    assert_eq!(
        pilot.ok("close", json!({})).await["exit_code"],
        json!(0),
        "a clean exit"
    );
}
async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}
// Launches on the workspace once, so it is a recent workspace for the next launch.
async fn make_recent(pilot: &Pilot, ws: &Path, state: &Path) {
    launch(pilot, &[ws], state).await;
    until(pilot, "the explorer", |t| {
        find_node(t, "connection-lite").is_some()
    })
    .await;
    close(pilot).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_script_opens_on_a_recent_workspace_saves_and_comes_back() {
    let ws = common::sqlite_workspace();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("q.sql");
    std::fs::write(&script, "SELECT 1").unwrap();
    let state = tempfile::tempdir().unwrap();
    let pilot = Pilot::start().await;
    make_recent(&pilot, ws.path(), state.path()).await;

    launch(&pilot, &[&script], state.path()).await;
    until(&pilot, "the target picker", |t| {
        name(t, "target-row-0") == Some("lite")
    })
    .await;
    click(&pilot, "target-row-0").await;
    until(&pilot, "the script's tab", |t| {
        name(t, "tab-0") == Some("q.sql")
    })
    .await;
    click(&pilot, "editor").await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot.ok("type", json!({ "text": "SELECT 2" })).await;
    pilot.ok("key", json!({ "keys": "ctrl-s" })).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while std::fs::read_to_string(&script).unwrap() != "SELECT 2" {
        assert!(Instant::now() < deadline, "the save never landed");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
    close(&pilot).await;

    launch(&pilot, &[ws.path()], state.path()).await;
    until(&pilot, "the restored script tab", |t| {
        name(t, "tab-0") == Some("q.sql")
    })
    .await;
    close(&pilot).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_added_to_a_recent_workspace_and_opened_there() {
    let ws = common::sqlite_workspace();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("extra.sqlite");
    std::fs::write(&file, b"").unwrap();
    let state = tempfile::tempdir().unwrap();
    let pilot = Pilot::start().await;
    make_recent(&pilot, ws.path(), state.path()).await;

    launch(&pilot, &[&file], state.path()).await;
    until(&pilot, "the badge", |t| {
        name(t, "file-mode") == Some("Read-only")
    })
    .await;
    click(&pilot, "add-to-workspace").await;
    until(&pilot, "the picker", |t| {
        find_node(t, "target-row-0").is_some()
    })
    .await;
    click(&pilot, "target-row-0").await;
    until(&pilot, "the question", |t| {
        find_node(t, "added-open").is_some()
    })
    .await;
    click(&pilot, "added-open").await;
    until(&pilot, "the workspace", |t| {
        find_node(t, "connection-extra").is_some() && find_node(t, "connection-lite").is_some()
    })
    .await;
    let toml = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap();
    let path = std::fs::canonicalize(&file).unwrap();
    assert!(
        toml.contains(&format!("path = \"{}\"", path.display())),
        "{toml}"
    );
    assert!(toml.contains("read_only = true"), "{toml}");
    close(&pilot).await;
}
