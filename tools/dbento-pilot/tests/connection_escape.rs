//! Escape on an edited connection dialog under gpui-pilot: it asks before discarding, Keep
//! editing keeps the typed value, and Discard closes the dialog without saving.
mod common;

use common::dialog::{click, close, edit_dialog, replace, until, value};
use common::{Pilot, find_node, launch_args};
use serde_json::json;

const PG: &str = "dbento = 1\n\n[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n";

#[tokio::test(flavor = "multi_thread")]
async fn escape_asks_before_an_edit_is_discarded() {
    let ws = tempfile::tempdir().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(&file, PG).unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    edit_dialog(&pilot, "pg").await;
    replace(&pilot, "conn-host", "db.example").await;

    pilot.ok("key", json!({ "keys": "escape" })).await;
    let tree = until(&pilot, "the discard question", |t| {
        find_node(t, "discard-keep").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "conn-dialog").is_some(),
        "the dialog stays behind the question"
    );

    click(&pilot, "discard-keep").await;
    let tree = until(&pilot, "the question to close", |t| {
        find_node(t, "discard-keep").is_none()
    })
    .await;
    assert_eq!(
        value(&tree, "conn-host"),
        Some("db.example"),
        "Keep editing keeps the typed host"
    );

    pilot.ok("key", json!({ "keys": "escape" })).await;
    until(&pilot, "the discard question again", |t| {
        find_node(t, "discard-close").is_some()
    })
    .await;
    click(&pilot, "discard-close").await;
    until(&pilot, "the dialog to close", |t| {
        find_node(t, "conn-dialog").is_none() && find_node(t, "discard-close").is_none()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        PG,
        "nothing is saved"
    );

    edit_dialog(&pilot, "pg").await;
    let tree = until(&pilot, "the host field", |t| {
        value(t, "conn-host").is_some()
    })
    .await;
    assert_eq!(
        value(&tree, "conn-host"),
        Some("127.0.0.1"),
        "the reopened dialog shows the saved host"
    );
    close(pilot).await;
}
