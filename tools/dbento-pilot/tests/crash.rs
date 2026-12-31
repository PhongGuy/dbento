//! A report a crashed run left, from the row at the start to the dialog, and the switch in
//! Settings. Never clicks Open GitHub, which would open a real browser.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, sqlite_workspace};
use dbento_core::crash::{Place, Report, ThreadKind, write};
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
async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}
fn shown(tree: &Value, id: &str) -> bool {
    find_node(tree, id).is_some()
}
async fn shot(pilot: &Pilot, name: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        let to = dir.join(name);
        pilot.ok("screenshot", json!({ "save_to": to })).await;
    }
}
fn saved(state: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(state.join("settings.json")).ok()?;
    let json: Value = serde_json::from_str(&text).ok()?;
    json["crash_reports"].as_bool()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seeded_report_is_shown_and_the_switch_takes_it_away() {
    let (ws, state) = (sqlite_workspace(), tempfile::tempdir().unwrap());
    let stack = (0..64)
        .map(|n| format!("dbento_app::a::step_{n}"))
        .collect();
    let place = Place::new("crates/dbento-app/src/export.rs", 212, 18);
    let report = Report::new(ThreadKind::Main, place).with_stack(stack);
    // Named as a run names its own.
    let run = "18d5a0b1c2d3e4f5-1f-0";
    write(&state.path().join("crashes"), run, &report).unwrap();
    let expected = report.text();

    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ "DBENTO_STATE_DIR": state.path() });
    pilot.ok("launch", args).await;
    let tree = until(&pilot, "the row", |t| shown(t, "crash-banner")).await;
    let name = |tree: &Value, id: &str| -> Option<String> {
        find_node(tree, id)?["name"].as_str().map(str::to_owned)
    };
    let says = "Dbento crashed earlier. A report is ready.";
    assert_eq!(name(&tree, "crash-banner-text").as_deref(), Some(says));
    shot(&pilot, "crash-row.png").await;

    click(&pilot, "crash-report").await;
    let tree = until(&pilot, "the dialog", |t| shown(t, "crash-dialog-text")).await;
    let node = find_node(&tree, "crash-dialog-text").unwrap();
    let text = node["name"].as_str();
    assert_eq!(text, Some(expected.as_str()), "{node}");
    assert!(shown(&tree, "crash-dialog-cut"), "{tree}");
    shot(&pilot, "crash-dialog.png").await;
    pilot.ok("key", json!({ "keys": "escape" })).await;
    until(&pilot, "the dialog to close", |t| !shown(t, "crash-dialog")).await;

    pilot.ok("key", json!({ "keys": "ctrl-," })).await;
    until(&pilot, "Settings", |t| shown(t, "settings-dialog")).await;
    click(&pilot, "settings-nav-updates").await;
    until(&pilot, "the switch", |t| shown(t, "settings-crash-reports")).await;
    shot(&pilot, "crash-setting.png").await;
    click(&pilot, "settings-crash-reports").await;
    until(&pilot, "the row to go", |t| !shown(t, "crash-banner")).await;
    // Both the save and the removal run in the background.
    let left = || std::fs::read_dir(state.path().join("crashes")).map_or(0, |d| d.count());
    until(&pilot, "the save and the removal", |_| {
        saved(state.path()) == Some(false) && left() == 0
    })
    .await;
    pilot.assert_bus_untouched();
}
