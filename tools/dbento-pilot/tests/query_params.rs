//! The parameter prompt under gpui-pilot: Escape cancels, a typed value runs and is offered again.
mod common;
use common::dialog::{click, close, until, value};
use common::{Pilot, find_node, launch_args, open_connection, sqlite_workspace};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn the_prompt_cancels_runs_and_remembers() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    open_connection(&pilot, "connection-lite").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "SELECT :n AS v" }),
        )
        .await;
    click(&pilot, "run-all").await;
    until(&pilot, "the prompt", |t| {
        find_node(t, "params-dialog").is_some()
    })
    .await;
    pilot.ok("key", json!({ "keys": "escape" })).await;
    until(&pilot, "the prompt to close", |t| {
        find_node(t, "params-dialog").is_none()
    })
    .await;
    click(&pilot, "run-all").await;
    until(&pilot, "the prompt again", |t| {
        find_node(t, "param-field-0").is_some()
    })
    .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["param-field-0"] }, "text": "7" }),
        )
        .await;
    click(&pilot, "params-run").await;
    until(&pilot, "a result row", |t| {
        find_node(t, "footer-rows")
            .and_then(|n| n["name"].as_str())
            .is_some_and(|s| s.starts_with('1'))
    })
    .await;
    click(&pilot, "run-all").await;
    let tree = until(&pilot, "the prefilled prompt", |t| {
        value(t, "param-field-0").is_some()
    })
    .await;
    assert_eq!(value(&tree, "param-field-0"), Some("7"));
    pilot.ok("key", json!({ "keys": "escape" })).await;
    close(pilot).await;
}
