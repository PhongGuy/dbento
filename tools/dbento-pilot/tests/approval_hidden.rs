//! The approval dialog shows hidden characters in the SQL as escapes with a warning, and a long
//! statement scrolls inside a capped box with the buttons still on screen. Set DBENTO_SHOTS_DIR
//! to keep the shots.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, approval_target, bounds, find_node, launch_args, sqlite_workspace};
use dbento_app::app::AppPaths;
use dbento_app::confirm::HIDDEN_NOTE;
use dbento_core::{ApprovalRequest, ApprovalStore, Writes};
use serde_json::{Value, json};

/// The capped height of the SQL box, plus a pixel of rounding slack.
const SQL_BOX_MAX: f64 = 241.0;

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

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

async fn shot(pilot: &Pilot, file: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(file) }))
            .await;
    }
}

fn file(state: &Path, ws: &Path, sql: &str) {
    let store = ApprovalStore::open(&AppPaths::in_dir(state).approvals).unwrap();
    let target = approval_target(ws, "lite");
    store
        .request(&ApprovalRequest::new(
            ws,
            "lite",
            target,
            sql,
            Writes::Yes,
            vec![],
        ))
        .unwrap();
}

async fn launch(pilot: &Pilot, ws: &Path, state: &Path) {
    let mut args = launch_args("headless", ws);
    args["env"] = json!({ "DBENTO_STATE_DIR": state });
    pilot.ok("launch", args).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bidi_statement_shows_its_escapes_and_a_warning() {
    let ws = sqlite_workspace();
    let state = tempfile::tempdir().unwrap();
    file(
        state.path(),
        ws.path(),
        "UPDATE t SET a = 1 WHERE a = 2 \u{202E}-- x",
    );
    let pilot = Pilot::start().await;
    launch(&pilot, ws.path(), state.path()).await;
    let tree = until(&pilot, "the dialog", |t| name(t, "approval-sql").is_some()).await;
    assert_eq!(
        name(&tree, "approval-sql"),
        Some("UPDATE t SET a = 1 WHERE a = 2 \\u{202e}-- x"),
        "the override shows as an escape"
    );
    assert_eq!(
        name(&tree, "approval-hidden"),
        Some(HIDDEN_NOTE),
        "the warning names the escapes"
    );
    shot(&pilot, "approval-hidden.png").await;
    // The answers wait a moment after the dialog opens or its buttons move.
    pilot.ok("wait", json!({ "ms": 1000 })).await;
    pilot
        .ok("click", json!({ "target": { "id": ["approval-deny"] } }))
        .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_statement_scrolls_within_a_capped_box() {
    let ws = sqlite_workspace();
    let state = tempfile::tempdir().unwrap();
    let sql = (1..=200)
        .map(|n| format!("UPDATE t SET a = {n} WHERE a = {n};"))
        .collect::<Vec<_>>()
        .join("\n");
    file(state.path(), ws.path(), &sql);
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ "DBENTO_STATE_DIR": state.path() });
    let window_h = args["height"].as_f64().expect("launch height");
    let window_w = args["width"].as_f64().expect("launch width");
    pilot.ok("launch", args).await;
    let tree = until(&pilot, "the dialog", |t| {
        find_node(t, "approval-sql-scroll").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "approval-hidden").is_none(),
        "plain newlines are not hidden characters"
    );
    assert_eq!(
        name(&tree, "approval-sql-lines"),
        Some("200 lines"),
        "the caption counts every line"
    );

    // The box stops at its cap while the text runs far below it, and the buttons stay on screen.
    let boxed = bounds(&tree, "approval-sql-scroll");
    let text = bounds(&tree, "approval-sql");
    assert!(boxed.h <= SQL_BOX_MAX, "the SQL box grew to {boxed:?}");
    assert!(
        text.y + text.h > boxed.y + boxed.h,
        "the text {text:?} already fits the box {boxed:?}"
    );
    for id in ["approval-approve", "approval-deny"] {
        let b = bounds(&tree, id);
        assert!(
            b.y >= 0.0 && b.x >= 0.0 && b.y + b.h <= window_h && b.x + b.w <= window_w,
            "{id} at {b:?} is off the {window_w}x{window_h} window"
        );
    }
    shot(&pilot, "approval-long-top.png").await;

    // Wheel over the box until the end of the text has come up inside it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let at = json!({ "x": boxed.x + boxed.w / 2.0, "y": boxed.y + boxed.h / 2.0 });
    loop {
        pilot
            .ok(
                "scroll",
                json!({ "target": at, "notches": 20, "settle_ms": 200 }),
            )
            .await;
        let tree = pilot.ok("tree", json!({})).await;
        let (boxed_now, text) = (
            bounds(&tree, "approval-sql-scroll"),
            bounds(&tree, "approval-sql"),
        );
        if text.y + text.h <= boxed_now.y + boxed_now.h + 1.0 {
            assert!(
                (boxed_now.y - boxed.y).abs() <= 1.0 && (boxed_now.h - boxed.h).abs() <= 1.0,
                "the box itself moved: {boxed:?} to {boxed_now:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the end of the text {text:?} never reached the box {boxed_now:?}"
        );
    }
    shot(&pilot, "approval-long-bottom.png").await;
    // The answers wait a moment after the dialog opens or its buttons move.
    pilot.ok("wait", json!({ "ms": 1000 })).await;
    pilot
        .ok("click", json!({ "target": { "id": ["approval-deny"] } }))
        .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
