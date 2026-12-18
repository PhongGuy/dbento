//! The approval dialog counts down while an AI call waits, holds its answers at zero and
//! closes with a notice once the call gives up; in dark and light. Set DBENTO_SHOTS_DIR to
//! keep the shots.
mod common;

use std::time::{Duration, SystemTime};

use common::dialog::{name, until};
use common::{Pilot, approval_target, find_node, launch_args, sqlite_workspace};
use dbento_app::app::AppPaths;
use dbento_core::{ApprovalRequest, ApprovalStore, Writes};
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

const PREFIX: &str = "The AI is waiting for your answer: ";
const WITHDRAWN: &str =
    "The AI stopped waiting, so the request closed. If it asks again, a new request appears.";

async fn shot(pilot: &Pilot, file: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(file) }))
            .await;
    }
}

/// Clicks `id` without requiring the click to land: the pilot may refuse a disabled target.
async fn try_click(pilot: &Pilot, id: &str) {
    let Value::Object(args) = json!({ "target": { "id": [id] } }) else {
        unreachable!()
    };
    let params = CallToolRequestParams::new("click".to_owned()).with_arguments(args);
    let _ = pilot.client.call_tool(params).await;
}

async fn countdown_in(theme: &str) {
    let ws = sqlite_workspace();
    let state = tempfile::tempdir().unwrap();
    let store = ApprovalStore::open(&AppPaths::in_dir(state.path()).approvals).unwrap();
    // Filed without the waiting flag, so only the test closes it.
    let request = ApprovalRequest::new(
        ws.path(),
        "lite",
        approval_target(ws.path(), "lite"),
        "UPDATE t SET a = 1 WHERE a = 2",
        Writes::Yes,
        vec![],
    );
    let filed_at = store.file_request(&request).unwrap();
    let far = store
        .wait_start(request.id(), SystemTime::now() + Duration::from_secs(120))
        .unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ "DBENTO_STATE_DIR": state.path(), dbento_pilot::THEME_VAR: theme });
    pilot.ok("launch", args).await;
    until(&pilot, "the countdown", |t| {
        name(t, "approval-countdown").is_some_and(|n| n.starts_with(PREFIX))
    })
    .await;
    shot(&pilot, &format!("approval-countdown-{theme}.png")).await;
    far.release();
    let _soon = store
        // Far enough out that the app's watcher reads it live before it passes.
        .wait_start(request.id(), SystemTime::now() + Duration::from_secs(4))
        .unwrap();
    until(&pilot, "the countdown to reach zero", |t| {
        name(t, "approval-countdown-done") == Some("Closing...")
    })
    .await;
    shot(&pilot, &format!("approval-countdown-done-{theme}.png")).await;
    try_click(&pilot, "approval-approve").await;
    pilot.ok("wait", json!({ "ms": 300 })).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert!(
        find_node(&tree, "approval-dialog").is_some(),
        "a click at zero answers nothing"
    );
    assert!(!store.answered(request.id()).unwrap(), "no grant at zero");
    store.withdraw(request.id(), filed_at).unwrap();
    until(&pilot, "the closing notice", |t| {
        find_node(t, "approval-dialog").is_none() && name(t, "notice") == Some(WITHDRAWN)
    })
    .await;
    shot(&pilot, &format!("approval-closed-{theme}.png")).await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_countdown_in_dark() {
    countdown_in("dark").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_countdown_in_light() {
    countdown_in("light").await;
}
