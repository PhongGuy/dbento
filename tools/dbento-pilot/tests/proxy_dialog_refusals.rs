//! QA under gpui-pilot: unticking a proxy removes its table, Save writes a proxy beside SSH, and
//! Save shows the workspace's own refusal for a proxy on SQLite, writing nothing.
mod common;

use common::dialog::{
    click, close, discard, edit_dialog, fill, into_view, name, save_and_close, tick, until,
};
use common::{Pilot, find_node, launch_args};
use serde_json::json;

const PX: &str = "dbento = 1\n\n[connections.px]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = 9\nuser = \"alice\"\n";

#[tokio::test(flavor = "multi_thread")]
async fn unticking_the_proxy_removes_its_table() {
    let ws = tempfile::tempdir().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(&file, PX).unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    edit_dialog(&pilot, "px").await;
    tick(&pilot, "conn-proxy").await;
    save_and_close(&pilot).await;
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("[connections.px]") && !text.contains("[connections.px.proxy]"),
        "{text}"
    );
    close(pilot).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialog_saves_a_proxy_beside_ssh() {
    let ws = tempfile::tempdir().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(&file, PX).unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    edit_dialog(&pilot, "px").await;
    tick(&pilot, "conn-ssh").await;
    fill(&pilot, "conn-ssh-host", "bastion").await;
    into_view(&pilot, "conn-proxy-note").await;
    until(&pilot, "the SSH variant of the proxy note", |t| {
        name(t, "conn-proxy-note")
            .is_some_and(|n| n.contains("the database host by the SSH server"))
    })
    .await;
    save_and_close(&pilot).await;
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.contains("[connections.px.proxy]")
            && text.contains("[connections.px.ssh]\nhost = \"bastion\"\n"),
        "{text}"
    );
    close(pilot).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_dialog_shows_the_workspace_refusals_in_its_own_words() {
    let ws = tempfile::tempdir().unwrap();
    let file = ws.path().join("dbento.toml");
    std::fs::write(&file, PX).unwrap();
    std::fs::write(ws.path().join("lite.sqlite"), b"").unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;

    // An engine error wins over the proxy one, so SQLite gets a valid path first.
    edit_dialog(&pilot, "px").await;
    pilot
        .ok(
            "click",
            json!({ "target": { "role": "Tab", "name": "SQLite" } }),
        )
        .await;
    let tree = until(&pilot, "the SQLite form", |t| {
        find_node(t, "conn-path").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "conn-proxy").is_some(),
        "a ticked proxy stays shown"
    );
    fill(&pilot, "conn-path", "lite.sqlite").await;
    click(&pilot, "conn-save").await;
    until(&pilot, "the engine refusal", |t| {
        name(t, "conn-error").is_some_and(|e| e.contains("`proxy` is not valid for sqlite"))
    })
    .await;
    discard(&pilot).await;
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        PX,
        "nothing written"
    );

    click(&pilot, "connection-new").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "conn-name").is_some()
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "role": "Tab", "name": "SQLite" } }),
        )
        .await;
    let tree = until(&pilot, "the SQLite form", |t| {
        find_node(t, "conn-path").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "conn-proxy").is_none(),
        "a fresh SQLite connection has no tick"
    );
    discard(&pilot).await;
    close(pilot).await;
}
