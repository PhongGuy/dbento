//! Driving the connection dialog under gpui-pilot: rows under the body's fold are wheeled
//! into view before input lands on them, and a saved keychain write is waited for.
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Pilot, bounds, find_node, open_connection};

pub async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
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

pub fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

/// The text in the input under element `id`.
pub fn value<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    tree["nodes"].as_array()?.iter().find_map(|n| {
        let inside = n["path"].as_array()?.contains(&json!(id));
        (inside && n["role"] == json!("TextInput")).then(|| n["value"].as_str())?
    })
}

pub async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

/// Wheels the dialog body until `id` sits wholly inside it; input lands at an element's
/// bounds, and the body clips what is under its fold.
pub async fn into_view(pilot: &Pilot, id: &str) {
    for _ in 0..40 {
        let tree = pilot.ok("tree", json!({})).await;
        let (body, el) = (bounds(&tree, "conn-body"), bounds(&tree, id));
        if el.y >= body.y - 0.5 && el.y + el.h <= body.y + body.h + 0.5 {
            return;
        }
        let notches = if el.y < body.y { -2 } else { 2 };
        pilot
            .ok(
                "scroll",
                json!({ "target": { "x": body.x + body.w / 2.0, "y": body.y + body.h / 2.0 }, "notches": notches, "settle_ms": 100 }),
            )
            .await;
    }
    panic!("{id} never scrolled into the dialog body");
}

pub async fn fill(pilot: &Pilot, id: &str, text: &str) {
    into_view(pilot, id).await;
    pilot
        .ok("type", json!({ "target": { "id": [id] }, "text": text }))
        .await;
}

pub async fn secret(pilot: &Pilot, id: &str, text: &str) {
    into_view(pilot, id).await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": [id] }, "text": text, "redact": true }),
        )
        .await;
}

pub async fn tick(pilot: &Pilot, id: &str) {
    into_view(pilot, id).await;
    click(pilot, id).await;
}

/// Replaces a plain field's whole text: End, one Backspace per character, then the new text
/// typed into the focused field, since a targeted type clicks first and drops a selection.
pub async fn replace(pilot: &Pilot, id: &str, text: &str) {
    tick(pilot, id).await;
    let tree = pilot.ok("tree", json!({})).await;
    let old = value(&tree, id).unwrap_or_default().chars().count();
    pilot.ok("key", json!({ "keys": "end" })).await;
    for _ in 0..old {
        pilot.ok("key", json!({ "keys": "backspace" })).await;
    }
    pilot.ok("type", json!({ "text": text })).await;
    until(pilot, "the replaced value", |t| value(t, id) == Some(text)).await;
}

pub async fn edit_dialog(pilot: &Pilot, conn: &str) {
    let row = format!("connection-{conn}");
    until(pilot, "the row", |t| find_node(t, &row).is_some()).await;
    pilot
        .ok("hover", json!({ "target": { "id": [row] } }))
        .await;
    let edit = format!("edit-connection-{conn}");
    pilot
        .ok("tree", json!({ "wait_for": { "id": [edit] } }))
        .await;
    click(pilot, &edit).await;
    until(pilot, "the dialog", |t| find_node(t, "conn-name").is_some()).await;
}

pub async fn cancel(pilot: &Pilot) {
    click(pilot, "conn-cancel").await;
    until(pilot, "the dialog to close", |t| {
        find_node(t, "conn-dialog").is_none()
    })
    .await;
}

/// Cancels an edited dialog: Cancel asks first, and Discard closes both the question and it.
pub async fn discard(pilot: &Pilot) {
    click(pilot, "conn-cancel").await;
    until(pilot, "the discard question", |t| {
        find_node(t, "discard-close").is_some()
    })
    .await;
    click(pilot, "discard-close").await;
    until(pilot, "the dialog to close", |t| {
        find_node(t, "conn-dialog").is_none() && find_node(t, "discard-close").is_none()
    })
    .await;
}

pub async fn save_and_close(pilot: &Pilot) {
    click(pilot, "conn-save").await;
    until(pilot, "the dialog to close", |t| {
        find_node(t, "conn-dialog").is_none()
    })
    .await;
}

/// Waits for the keychain write that follows a Save: Test with nothing typed reads the stored
/// entries, so it reads "Connected" once they have landed.
pub async fn stored(pilot: &Pilot, conn: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        edit_dialog(pilot, conn).await;
        click(pilot, "conn-test").await;
        let tree = until(pilot, "the test result", |t| {
            name(t, "conn-test-result").is_some_and(|s| s != "Testing\u{2026}")
        })
        .await;
        let said = name(&tree, "conn-test-result").map(str::to_owned);
        cancel(pilot).await;
        if said.as_deref() == Some("Connected") {
            return;
        }
        assert!(Instant::now() < deadline, "never connected: {said:?}");
        pilot.ok("wait", json!({ "ms": 200 })).await;
    }
}

pub async fn answers_42(pilot: &Pilot, conn: &str) {
    open_connection(pilot, &format!("connection-{conn}")).await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "SELECT 41 + 1" }),
        )
        .await;
    click(pilot, "run-all").await;
    until(pilot, "the result", |t| name(t, "cell-0-0") == Some("42")).await;
}

pub fn proxy_table(conn: &str, port: u16) -> String {
    format!(
        "[connections.{conn}.proxy]\ntype = \"http\"\nhost = \"127.0.0.1\"\nport = {port}\nuser = \"alice\"\n"
    )
}

pub async fn close(pilot: Pilot) {
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
