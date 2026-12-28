//! A counted result paused at its row limit keeps the footer's Run again whole in the smallest
//! window, in both themes, and the result buttons match the query toolbar's, under gpui-pilot.
//! Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::time::{Duration, Instant};

use common::{
    Pilot, bounds, demo_workspace, find_node, launch_args, node, open_connection, run_query,
    sqlite_workspace,
};
use serde_json::{Value, json};

const FIVE_K: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000) SELECT n FROM r";
/// Read-only, so the count closes the parked stream and Run again is offered.
const READ_ONLY_LITE: &str =
    "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n";

async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 100 })).await;
    }
}

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

#[tokio::test(flavor = "multi_thread")]
async fn run_again_stays_whole_beside_a_count_at_480() {
    // Both themes run and shoot before the verdict, so one failing theme hides no shot.
    let mut wrong = Vec::new();
    for theme in ["dark", "light"] {
        let ws = sqlite_workspace();
        std::fs::write(ws.path().join("dbento.toml"), READ_ONLY_LITE).unwrap();
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", ws.path());
        args["env"] = json!({ dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        run_query(&pilot, FIVE_K, false).await;
        until(&pilot, "the cap park", |t| {
            find_node(t, "count").is_some_and(|n| n["disabled"] != json!(true))
                && name(t, "footer-rows") == Some("1,000+ rows")
        })
        .await;
        pilot
            .ok("click", json!({ "target": { "id": ["count"] } }))
            .await;
        until(&pilot, "the counted total and Run again", |t| {
            name(t, "footer-rows") == Some("1,000 of 5,000 rows")
                && find_node(t, "run-again").is_some()
        })
        .await;
        pilot
            .ok("resize", json!({ "width": 480, "height": 800 }))
            .await;
        pilot.ok("wait", json!({ "ms": 500 })).await;
        let tree = pilot.ok("tree", json!({})).await;
        if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("run-again-480-{theme}.png"));
            pilot.ok("screenshot", json!({ "save_to": file })).await;
        }
        let (b, left, end, footer) = (
            bounds(&tree, "run-again"),
            bounds(&tree, "footer-left"),
            bounds(&tree, "inspector-toggle"),
            bounds(&tree, "result-footer"),
        );
        // The left-hand group clips what it cannot fit; Run again must show inside it or in
        // the room between it and the row view buttons.
        let shown = b.x + b.w <= left.x + left.w + 0.5
            || (b.x >= left.x + left.w - 0.5 && b.x + b.w <= end.x + 0.5);
        if !shown {
            wrong.push(format!(
                "{theme}: run-again {b:?} is clipped by footer-left {left:?} under {end:?}"
            ));
        }
        if b.x < footer.x - 0.5 || b.x + b.w > footer.x + footer.w + 0.5 {
            wrong.push(format!(
                "{theme}: run-again {b:?} leaves the footer {footer:?}"
            ));
        }
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

async fn click(pilot: &Pilot, id: &str, count: u32) {
    pilot
        .ok("click", json!({ "target": { "id": [id] }, "count": count }))
        .await;
}

/// Lets the bars settle, then keeps the window as `file` when DBENTO_SHOTS_DIR is set; the
/// tree of that frame.
async fn shoot(pilot: &Pilot, file: &str) -> Value {
    pilot
        .ok("hover", json!({ "target": { "id": ["status-bar"] } }))
        .await;
    pilot.ok("wait", json!({ "ms": 500 })).await;
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(file) }))
            .await;
    }
    pilot.ok("tree", json!({})).await
}

/// Asserts each of `ids` is as tall as Run and whole inside `row`, in order and apart.
fn in_line(tree: &Value, row: &str, ids: &[&str]) {
    let (run, outer) = (bounds(tree, "run"), bounds(tree, row));
    let mut end = outer.x - 0.5;
    for id in ids {
        let b = bounds(tree, id);
        assert!((b.h - run.h).abs() < 0.5, "{id} {b:?} beside Run {run:?}");
        assert!(b.x >= end, "{id} {b:?} starts before {end}");
        end = b.x + b.w - 0.5;
        assert!(
            end <= outer.x + outer.w && b.y >= outer.y && b.y + b.h <= outer.y + outer.h + 0.5,
            "{id} {b:?} leaves {row} {outer:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_result_buttons_match_the_query_toolbar() {
    const STRIP: [&str; 9] = [
        "result-export",
        "result-value-panel",
        "edit-strip-add",
        "edit-strip-duplicate",
        "edit-strip-delete",
        "undo-edits",
        "redo-edits",
        "revert-edits",
        "save-edits",
    ];
    for theme in ["dark", "light"] {
        let (_dir, ws) = demo_workspace().await;
        let state = tempfile::tempdir().unwrap();
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", &ws);
        args["env"] = json!({ "DBENTO_STATE_DIR": state.path(), dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        let row = |t: &Value| {
            (0..40)
                .map(|ix| format!("tree-row-{ix}"))
                .find(|id| name(t, id) == Some("shop.main.products"))
        };
        // Expanded before its tab opens, the connection lists its tables by itself.
        click(&pilot, "connection-toggle-shop", 1).await;
        let tree = until(&pilot, "the table row", |t| row(t).is_some()).await;
        let products = row(&tree).unwrap();
        open_connection(&pilot, "connection-shop").await;
        until(&pilot, "the editor", |t| find_node(t, "editor").is_some()).await;
        click(&pilot, "editor", 1).await;
        pilot
            .ok("type", json!({ "text": "SELECT * FROM products" }))
            .await;
        click(&pilot, "run-all", 1).await;
        until(&pilot, "the result", |t| {
            find_node(t, "footer-elapsed").is_some()
        })
        .await;
        let tree = shoot(&pilot, &format!("results-buttons-{theme}.png")).await;
        in_line(&tree, "statement-list", &STRIP[..2]);
        in_line(
            &tree,
            "result-footer",
            &["inspector-toggle", "row-view-expand"],
        );
        if theme == "light" {
            assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
            continue;
        }

        // A table tab with one staged edit, wide and then at the smallest window.
        click(&pilot, &products, 2).await;
        until(&pilot, "the table", |t| {
            find_node(t, "edit-strip").is_some()
        })
        .await;
        until(&pilot, "the rows", |t| {
            find_node(t, "cell-0-2").is_some()
                && node(t, "edit-strip-add")["disabled"] != json!(true)
        })
        .await;
        click(&pilot, "cell-0-2", 1).await;
        pilot.ok("key", json!({ "keys": "enter" })).await;
        until(&pilot, "the cell editor", |t| {
            find_node(t, "cell-editor").is_some()
        })
        .await;
        pilot.ok("type", json!({ "text": "Walnut desk" })).await;
        pilot.ok("key", json!({ "keys": "enter" })).await;
        until(&pilot, "one pending change", |t| {
            name(t, "pending-changes") == Some("1 pending change")
        })
        .await;
        let tree = shoot(&pilot, &format!("results-edit-{theme}.png")).await;
        in_line(&tree, "statement-list", &STRIP);
        pilot
            .ok("resize", json!({ "width": 480, "height": 320 }))
            .await;
        let tree = shoot(&pilot, &format!("results-narrow-{theme}.png")).await;
        in_line(&tree, "statement-list", &STRIP);
        assert_eq!(name(&tree, "pending-changes"), Some("1 pending change"));
        // Taller, the same width shows the grid and the footer as well.
        pilot
            .ok("resize", json!({ "width": 480, "height": 800 }))
            .await;
        let tree = shoot(&pilot, &format!("results-narrow-tall-{theme}.png")).await;
        in_line(
            &tree,
            "result-footer",
            &["inspector-toggle", "row-view-expand"],
        );
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    }
}
