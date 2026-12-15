//! Whole-result export under gpui-pilot: the strip counts rows, Cancel leaves no file, and a
//! second export writes every row while the grid keeps its loaded rows.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, rows_loaded, run_query, sqlite_workspace};
use serde_json::{Value, json};

/// Thirty million rows: still exporting when the test presses Cancel.
const HUGE: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 30000000) SELECT n FROM r";

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

/// Polls the tree until `done` holds, for at most `secs`; returns that tree.
async fn until(pilot: &Pilot, what: &str, secs: u64, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 100 })).await;
    }
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

/// Opens Export, picks Whole result and CSV, and answers the save dialog with `out`.
async fn export_whole(pilot: &Pilot, out: &std::path::Path) {
    click(pilot, "result-export").await;
    until(pilot, "the export dialog", 10, |t| {
        find_node(t, "export-scope-whole").is_some()
    })
    .await;
    click(pilot, "export-scope-whole").await;
    click(pilot, "export-format-csv").await;
    click(pilot, "export-save").await;
    pilot.ok("pick_file", json!({ "paths": [out] })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_whole_export_shows_progress_cancels_cleanly_and_then_writes_every_row() {
    let ws = sqlite_workspace();
    // Read-only, so the export's cut of the parked result settles instead of draining.
    std::fs::write(
        ws.path().join("dbento.toml"),
        "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n",
    )
    .unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, HUGE, false).await;
    until(&pilot, "the cap park", 30, |t| {
        find_node(t, "fetch-all").is_some()
    })
    .await;

    let out = ws.path().join("whole.csv");
    export_whole(&pilot, &out).await;
    until(&pilot, "export progress", 60, |t| {
        name(t, "export-progress")
            .is_some_and(|l| l.starts_with("Exporting: ") && l != "Exporting: 0 rows")
    })
    .await;
    click(&pilot, "export-cancel").await;
    let tree = until(&pilot, "the cancel notice", 30, |t| {
        name(t, "notice").is_some_and(|n| n.starts_with("Export cancelled after "))
    })
    .await;
    let notice = name(&tree, "notice").unwrap();
    assert!(
        notice.ends_with("; whole.csv was not changed"),
        "cancel notice: {notice}"
    );
    assert!(!out.exists(), "a cancelled export leaves no file");

    // The same tab, now with 500 rows under the cap: the export completes and the file is
    // whole. The text goes to the focused editor, since a targeted type clicks first and drops
    // the selection.
    click(&pilot, "editor").await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot
        .ok(
            "type",
            json!({ "text": "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 500) SELECT n FROM r" }),
        )
        .await;
    click(&pilot, "run-all").await;
    until(&pilot, "the second result", 30, |t| rows_loaded(t) == 500).await;
    export_whole(&pilot, &out).await;
    let tree = until(&pilot, "the done notice", 60, |t| {
        name(t, "notice") == Some("Exported 500 rows to whole.csv")
    })
    .await;
    assert_eq!(rows_loaded(&tree), 500, "the grid keeps its loaded rows");
    pilot.ok("close", json!({})).await;
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(text.lines().count(), 501, "a header and every row");
    assert!(text.starts_with("n\n1\n2\n"), "file head: {:.40}", text);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_row_returning_pragma_exports_its_rows() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, "PRAGMA database_list", false).await;
    until(&pilot, "the pragma's row", 30, |t| rows_loaded(t) == 1).await;
    let out = ws.path().join("pragma.csv");
    export_whole(&pilot, &out).await;
    until(&pilot, "the done notice", 60, |t| {
        name(t, "notice") == Some("Exported 1 row to pragma.csv")
    })
    .await;
    pilot.ok("close", json!({})).await;
    let text = std::fs::read_to_string(&out).unwrap();
    assert!(text.starts_with("seq,name,file\n0,main,"), "file: {text}");
}
