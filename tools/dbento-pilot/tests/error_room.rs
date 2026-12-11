//! QA under gpui-pilot: typing into a field whose inline error just cleared leaves the form
//! where it was, so a click at where Host stood still lands in Host.
mod common;

use common::dialog::{click, until, value};
use common::{Pilot, bounds, find_node, launch_args, sqlite_workspace};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn a_cleared_name_error_keeps_host_under_the_pointer() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    // Tall enough that the whole Postgres form shows, so nothing scrolls between clicks.
    let mut args = launch_args("headless", ws.path());
    args["height"] = json!(1310);
    pilot.ok("launch", args).await;
    click(&pilot, "connection-new").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "conn-save").is_some()
    })
    .await;

    click(&pilot, "conn-save").await;
    let tree = until(&pilot, "the Name refusal", |t| {
        find_node(t, "conn-error").is_some()
    })
    .await;
    let host = bounds(&tree, "conn-host");

    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["conn-name"] }, "text": "pg" }),
        )
        .await;
    until(&pilot, "the refusal to clear", |t| {
        find_node(t, "conn-error").is_none()
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "x": host.x + host.w / 2.0, "y": host.y + host.h / 2.0 } }),
        )
        .await;
    pilot.ok("type", json!({ "text": "zz" })).await;
    let tree = until(&pilot, "the typed text", |t| {
        value(t, "conn-host") == Some("zz") || value(t, "conn-database") == Some("zz")
    })
    .await;
    assert_eq!(
        value(&tree, "conn-host"),
        Some("zz"),
        "the click at Host's old place missed it; Database holds {:?}",
        value(&tree, "conn-database")
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
