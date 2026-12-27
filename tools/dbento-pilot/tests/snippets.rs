//! A built-in snippet under gpui-pilot: `selw` expands in the demo shop, Tab reaches each stop,
//! and the filled query runs. A `table` or `condition` left in place is an SQL error, and the
//! five rows prove the condition and the limit were filled in their own stops.
//! With DBENTO_SHOTS_DIR set, the popup and the expanded text are also shot in both themes.
mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::{Pilot, demo_workspace, find_node};
use serde_json::{Value, json};

async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

async fn click(pilot: &Pilot, id: &str) {
    pilot
        .ok("click", json!({ "target": { "id": [id] }, "count": 1 }))
        .await;
}
async fn type_text(pilot: &Pilot, text: &str) {
    pilot.ok("type", json!({ "text": text })).await;
}
async fn key(pilot: &Pilot, keys: &str) {
    pilot.ok("key", json!({ "keys": keys })).await;
}

fn shots() -> Option<PathBuf> {
    std::env::var_os("DBENTO_SHOTS_DIR").map(PathBuf::from)
}
async fn shot(pilot: &Pilot, file: &str) {
    let Some(dir) = shots() else { return };
    std::fs::create_dir_all(&dir).unwrap();
    pilot.ok("wait", json!({ "ms": 300 })).await;
    pilot
        .call("screenshot", json!({ "save_to": dir.join(file) }))
        .await;
}

async fn scenario(theme: &str) {
    let (_dir, ws) = demo_workspace().await;
    let state = tempfile::tempdir().unwrap();
    let pilot = Pilot::start().await;
    pilot
        .ok(
            "launch",
            json!({
                "mode": "headless", "build": false, "width": 1280, "height": 800, "scale": 1.0,
                "args": [&ws],
                "env": { "DBENTO_STATE_DIR": state.path(), dbento_pilot::THEME_VAR: theme },
            }),
        )
        .await;
    common::open_connection(&pilot, "connection-shop").await;
    until(&pilot, "the editor", |t| find_node(t, "editor").is_some()).await;
    click(&pilot, "editor").await;

    // The popup has no tree node, so it gets a moment to open on the last keystroke.
    type_text(&pilot, "sel").await;
    pilot.ok("wait", json!({ "ms": 500 })).await;
    shot(&pilot, &format!("snippet-popup-{theme}.png")).await;
    type_text(&pilot, "w").await;
    pilot.ok("wait", json!({ "ms": 500 })).await;
    key(&pilot, "enter").await;
    shot(&pilot, &format!("snippet-expanded-{theme}.png")).await;

    type_text(&pilot, "id, status").await;
    key(&pilot, "tab").await;
    type_text(&pilot, "orders").await;
    key(&pilot, "tab").await;
    type_text(&pilot, "id > 10").await;
    key(&pilot, "tab").await;
    type_text(&pilot, "5").await;
    key(&pilot, "tab").await;
    click(&pilot, "run-all").await;
    let tree = until(&pilot, "the result", |t| {
        find_node(t, "footer-rows").is_some_and(|n| n["name"] == json!("5 rows"))
            || find_node(t, "result-error").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "result-error").is_none(),
        "a stop was missed in the {theme} theme: {tree}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snippet_expands_and_tab_reaches_every_stop() {
    scenario("dark").await;
    if shots().is_some() {
        scenario("light").await;
    }
}
