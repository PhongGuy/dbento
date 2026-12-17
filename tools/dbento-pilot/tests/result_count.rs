//! Result count under gpui-pilot: a running count shows its rows and Cancel leaves "at
//! least", then a parked result is counted to its exact total while the grid keeps its rows.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, rows_loaded, run_query, sqlite_workspace};
use serde_json::{Value, json};

/// Thirty million rows: still counting when the test presses Cancel.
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

#[tokio::test(flavor = "multi_thread")]
async fn a_count_shows_its_rows_cancels_to_at_least_then_counts_a_parked_result_exactly() {
    let ws = sqlite_workspace();
    // Read-only, so the count's cut of the parked result settles instead of draining.
    std::fs::write(
        ws.path().join("dbento.toml"),
        "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n",
    )
    .unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, HUGE, false).await;
    until(&pilot, "the cap park", 30, |t| {
        find_node(t, "result-count").is_some()
    })
    .await;
    click(&pilot, "result-count").await;
    until(&pilot, "count progress", 60, |t| {
        name(t, "result-count-progress")
            .is_some_and(|l| l.starts_with("Counting: ") && !l.starts_with("Counting: 0 rows"))
    })
    .await;
    click(&pilot, "result-count-cancel").await;
    until(&pilot, "the cancelled total", 30, |t| {
        name(t, "result-count-total")
            .is_some_and(|l| l.starts_with("at least ") && l.ends_with(" rows (cancelled)"))
    })
    .await;

    // The same tab, now 5,000 rows past a 1,000-row cap: the count ends exact. The text goes to
    // the focused editor, since a targeted type clicks first and drops the selection.
    click(&pilot, "editor").await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot
        .ok("type", json!({ "text": "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000) SELECT n FROM r" }))
        .await;
    click(&pilot, "run-all").await;
    // The cancelled total belongs to the old result, so its absence marks the new one.
    until(&pilot, "the second park", 30, |t| {
        find_node(t, "result-count-total").is_none()
            && find_node(t, "result-count").is_some()
            && rows_loaded(t) == 1000
    })
    .await;
    click(&pilot, "result-count").await;
    let tree = until(&pilot, "the exact total", 60, |t| {
        name(t, "result-count-total") == Some("5,000 rows total")
    })
    .await;
    assert_eq!(rows_loaded(&tree), 1000, "the grid keeps its loaded rows");
    pilot.ok("close", json!({})).await;
}
