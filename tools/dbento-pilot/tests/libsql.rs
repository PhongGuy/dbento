//! libSQL under gpui-pilot against a test sqld: a connection made in the dialog, the tree and
//! rows on a read-only token, and the badge and refusal on a writing token.
mod common;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args};
use dbento_testkit::{LIBSQL_SECRET_VAR, LibsqlServer, libsql_server};
use serde_json::{Value, json};

/// The variable the read-only token connection reads.
const RO_VAR: &str = "DBENTO_SECRET_TEST_LIBSQL_RO";

// Helpers copied from tests/dynamo.rs; `launch` passes both tokens through the launch env.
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
fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}
/// Whether any rendered explorer row is labelled `aria`.
fn has_row(tree: &Value, aria: &str) -> bool {
    tree["nodes"].as_array().into_iter().flatten().any(|n| {
        let id = n["id"]
            .as_str()
            .or_else(|| n["path"].as_array()?.last()?.as_str());
        id.is_some_and(|i| i.starts_with("tree-row-")) && n["name"].as_str() == Some(aria)
    })
}
async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}
/// Picks the segmented option labelled `label`.
async fn option(pilot: &Pilot, label: &str) {
    pilot
        .ok(
            "click",
            json!({ "target": { "role": "Tab", "name": label } }),
        )
        .await;
}
async fn fill(pilot: &Pilot, id: &str, text: &str) {
    pilot
        .ok("type", json!({ "target": { "id": [id] }, "text": text }))
        .await;
}
/// The app on `ws`, with a writing token in `LIBSQL_SECRET_VAR` and a read-only one in `RO_VAR`.
async fn launch(ws: &Path, server: &LibsqlServer) -> Pilot {
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws);
    args["env"] = json!({
        LIBSQL_SECRET_VAR: server.mint(&json!({})),
        RO_VAR: server.mint(&json!({"a": "ro"})),
    });
    pilot.ok("launch", args).await;
    pilot
}
/// `ro`: read-only on the read-only token; `guarded`: read-only on the writing token.
fn workspace(server: &LibsqlServer) -> tempfile::TempDir {
    let ws = tempfile::tempdir().unwrap();
    let toml = format!(
        "dbento = 1\n[connections.ro]\nengine = \"libsql\"\nurl = \"{}\"\n\
         secret = {{ env = \"{RO_VAR}\" }}\nread_only = true\n{}",
        server.url(),
        server.connection_toml("guarded", "read_only = true"),
    );
    std::fs::write(ws.path().join("dbento.toml"), toml).unwrap();
    ws
}
async fn type_in(pilot: &Pilot, conn: &str, text: &str) {
    common::open_connection(pilot, &format!("connection-{conn}")).await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    fill(pilot, "editor", text).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_libsql_connection_made_in_the_dialog_connects_and_saves() {
    let server = libsql_server().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("dbento.toml"), "dbento = 1\n").unwrap();
    let pilot = launch(ws.path(), &server).await;
    click(&pilot, "connection-new").await;
    until(&pilot, "the dialog", |t| {
        find_node(t, "conn-name").is_some()
    })
    .await;
    option(&pilot, "libSQL").await;
    until(&pilot, "the libSQL form", |t| {
        find_node(t, "conn-url").is_some()
    })
    .await;
    fill(&pilot, "conn-name", "edge").await;
    fill(&pilot, "conn-url", server.url()).await;
    // The engine grid pushes the secret choice under the body's fold; wheel down first.
    let tree = pilot.ok("tree", json!({})).await;
    let body = bounds(&tree, "conn-body");
    let at = json!({ "x": body.x + body.w / 2.0, "y": body.y + body.h / 2.0 });
    pilot
        .ok(
            "scroll",
            json!({ "target": at, "notches": 20, "settle_ms": 300 }),
        )
        .await;
    option(&pilot, "Environment variable").await;
    until(&pilot, "the variable's field", |t| {
        find_node(t, "conn-env").is_some()
    })
    .await;
    fill(&pilot, "conn-env", LIBSQL_SECRET_VAR).await;
    click(&pilot, "conn-test").await;
    let tree = until(&pilot, "the test", |t| {
        name(t, "conn-test-result").is_some_and(|r| r != "Testing\u{2026}")
    })
    .await;
    assert_eq!(name(&tree, "conn-test-result"), Some("Connected"));
    click(&pilot, "conn-save").await;
    until(&pilot, "the dialog to close", |t| {
        find_node(t, "conn-dialog").is_none()
    })
    .await;
    let toml = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap();
    for want in ["engine = \"libsql\"", server.url(), LIBSQL_SECRET_VAR] {
        assert!(toml.contains(want), "{want}: {toml}");
    }
    assert!(!toml.contains("eyJ"), "no token in the file: {toml}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_token_shows_its_table_rows_and_a_server_enforced_badge() {
    let server = libsql_server().await;
    server
        .run(&[
            "CREATE TABLE pilot_t(id INTEGER PRIMARY KEY, note TEXT)",
            "INSERT INTO pilot_t VALUES (1, 'a'), (2, 'b')",
        ])
        .await;
    let ws = workspace(&server);
    let pilot = launch(ws.path(), &server).await;
    click(&pilot, "connection-toggle-ro").await;
    until(&pilot, "the table row", |t| has_row(t, "ro.main.pilot_t")).await;
    type_in(&pilot, "ro", "SELECT id, note FROM pilot_t ORDER BY id").await;
    click(&pilot, "run-all").await;
    until(&pilot, "two rows", |t| {
        name(t, "footer-rows") == Some("2 rows")
    })
    .await;
    until(&pilot, "the server-enforced badge", |t| {
        name(t, "read-only-badge")
            .is_some_and(|b| b.starts_with("Read-only, enforced by the server"))
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writing_token_says_best_effort_and_its_write_is_refused() {
    let server = libsql_server().await;
    server
        .run(&["CREATE TABLE pilot_w(id INTEGER PRIMARY KEY)"])
        .await;
    let ws = workspace(&server);
    let pilot = launch(ws.path(), &server).await;
    type_in(&pilot, "guarded", "INSERT INTO pilot_w VALUES (1)").await;
    click(&pilot, "run-all").await;
    let tree = until(&pilot, "the best-effort badge", |t| {
        name(t, "read-only-badge")
            .is_some_and(|b| b.starts_with("Read-only is best effort: libSQL"))
    })
    .await;
    assert!(
        name(&tree, "read-only-badge")
            .unwrap()
            .contains("turso db tokens create --read-only")
    );
    until(&pilot, "the refusal", |t| {
        find_node(t, "result-error-copy").is_some()
    })
    .await;
    click(&pilot, "result-error-copy").await;
    let clip = pilot.ok("clipboard", json!({})).await;
    let text = clip["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("describes this statement as a write"),
        "{text}"
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
