//! The connect error's "Allow new target": Cancel leaves the record, Confirm pins and retries.
mod common;
use std::path::Path;

use common::dialog::{click, name, until};
use common::{Pilot, find_node, launch_args};
use dbento_core::paths::{STATE_DIR_VAR, StatePaths};
use dbento_core::{EnvTargets, FileEnvTargets, TargetDigest};
use serde_json::{Map, Value, json};

const VAR: &str = "DBENTO_SECRET_E";
const VALUE: &str = "env-Secret-9";
const TOML: &str = "dbento = 1\n[connections.e]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\ndatabase = \"d\"\nuser = \"u\"\ntls = \"off\"\nsecret = { env = \"DBENTO_SECRET_E\" }\n";

fn record(state: &Path) -> FileEnvTargets {
    FileEnvTargets::from_state(Some(&StatePaths::in_dir(state)))
}

async fn launch(ws: &Path, state: &Path) -> Pilot {
    let pilot = Pilot::start().await;
    let mut env = Map::new();
    env.insert(VAR.into(), VALUE.into());
    env.insert(STATE_DIR_VAR.into(), state.display().to_string().into());
    let mut args = launch_args("headless", ws);
    args["env"] = Value::Object(env);
    pilot.ok("launch", args).await;
    pilot
}

async fn refused(pilot: &Pilot) -> Value {
    until(pilot, "the retarget button", |t| {
        find_node(t, "connect-error-retarget").is_some()
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_keeps_the_record_and_confirm_pins_and_retries() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dbento.toml"), TOML).unwrap();
    let state = tempfile::tempdir().unwrap();
    record(state.path())
        .add(VAR, &TargetDigest::of("elsewhere"))
        .unwrap();
    let pilot = launch(ws.path(), state.path()).await;
    common::open_connection(&pilot, "connection-e").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "SELECT 1" }),
        )
        .await;
    click(&pilot, "run-all").await;
    let tree = refused(&pilot).await;
    assert!(
        name(&tree, "connect-error-message")
            .unwrap_or_default()
            .contains("refusing to send")
    );

    click(&pilot, "connect-error-retarget").await;
    let tree = until(&pilot, "the dialog", |t| {
        find_node(t, "env-retarget-dialog").is_some()
    })
    .await;
    let row = name(&tree, "env-retarget-row-0")
        .unwrap_or_default()
        .to_owned();
    assert!(row.starts_with(VAR) && row.contains("127.0.0.1:1"), "{row}");
    assert!(find_node(&tree, "env-retarget-row-1").is_none());
    assert!(
        !tree.to_string().contains(VALUE),
        "the value is never shown"
    );
    click(&pilot, "env-retarget-cancel").await;
    until(&pilot, "the dialog to close", |t| {
        find_node(t, "env-retarget-dialog").is_none()
    })
    .await;
    assert_eq!(record(state.path()).trusted(VAR).unwrap().len(), 1);

    // Escape and Enter both answer Cancel: the dialog closes and nothing is pinned.
    for keys in ["escape", "enter"] {
        click(&pilot, "connect-error-retarget").await;
        until(&pilot, "the dialog", |t| {
            find_node(t, "env-retarget-dialog").is_some()
        })
        .await;
        pilot.ok("wait", json!({ "ms": 100 })).await;
        pilot.ok("key", json!({ "keys": keys })).await;
        until(&pilot, "the dialog to close", |t| {
            find_node(t, "env-retarget-dialog").is_none()
        })
        .await;
        assert_eq!(
            record(state.path()).trusted(VAR).unwrap().len(),
            1,
            "{keys}"
        );
        assert!(find_node(&pilot.ok("tree", json!({})).await, "connect-error-retarget").is_some());
    }

    click(&pilot, "connect-error-retarget").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "env-retarget-dialog").is_some()
    })
    .await;
    click(&pilot, "env-retarget-confirm").await;
    let tree = until(&pilot, "the retry past the refusal", |t| {
        name(t, "connect-error-message").is_some_and(|m| m.starts_with("cannot open the database"))
    })
    .await;
    assert!(find_node(&tree, "connect-error-retarget").is_none());
    assert_eq!(record(state.path()).trusted(VAR).unwrap().len(), 2);
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
