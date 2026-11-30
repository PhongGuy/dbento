//! A database file opened on its own under gpui-pilot: read-only first, one click unlocks it,
//! a restart keeps the unlock, and removing it from the recent files forgets it.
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
// A headless launch on `args` that keeps its app state in `state` across launches.
async fn launch(pilot: &Pilot, args: &[&Path], state: &Path) {
    let args = json!({
        "mode": "headless", "build": false, "width": 1280, "height": 800, "scale": 1.0,
        "args": args, "env": { "DBENTO_STATE_DIR": state },
    });
    pilot.ok("launch", args).await;
}
async fn badge(pilot: &Pilot, want: &str) {
    until(pilot, want, |t| name(t, "file-mode") == Some(want)).await;
}
async fn close(pilot: &Pilot) {
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}
// Replaces the editor's text with `sql` and runs it. The text goes to the focused editor, since
// a targeted type clicks first and drops the selection.
async fn run(pilot: &Pilot, sql: &str) {
    pilot
        .ok("click", json!({ "target": { "id": ["editor"] } }))
        .await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot.ok("type", json!({ "text": sql })).await;
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_opens_read_only_unlocks_and_is_remembered_until_removed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.sqlite");
    std::fs::write(&file, b"").unwrap();
    let state = tempfile::tempdir().unwrap();
    let pilot = Pilot::start().await;

    launch(&pilot, &[&file], state.path()).await;
    badge(&pilot, "Read-only").await;
    common::open_connection(&pilot, "connection-app").await;
    until(&pilot, "the editor", |t| find_node(t, "editor").is_some()).await;
    run(&pilot, "CREATE TABLE t(a INTEGER)").await;
    until(&pilot, "the refused write", |t| {
        find_node(t, "result-error").is_some()
    })
    .await;
    pilot
        .ok("click", json!({ "target": { "id": ["unlock-file"] } }))
        .await;
    badge(&pilot, "Writable").await;
    run(
        &pilot,
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1); SELECT * FROM t",
    )
    .await;
    until(&pilot, "the written row", |t| {
        find_node(t, "result-error").is_none() && name(t, "footer-rows") == Some("1 row")
    })
    .await;
    close(&pilot).await;

    launch(&pilot, &[&file], state.path()).await;
    badge(&pilot, "Writable").await;
    close(&pilot).await;

    launch(&pilot, &[], state.path()).await;
    until(&pilot, "the recent file", |t| {
        find_node(t, "recent-file-0").is_some()
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["recent-file-remove-0"] } }),
        )
        .await;
    until(&pilot, "the removal", |t| {
        find_node(t, "recent-file-0").is_none()
    })
    .await;
    close(&pilot).await;

    launch(&pilot, &[&file], state.path()).await;
    badge(&pilot, "Read-only").await;
    close(&pilot).await;
}
