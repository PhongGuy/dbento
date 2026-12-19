//! Count in the toolbar under gpui-pilot: a running count shows its rows and Cancel leaves "at
//! least", then a parked result is counted to its exact total while the grid keeps its rows;
//! a capped result's Count stays offered but disabled while a later statement of its run works,
//! and the button follows the shown result tab.
mod common;

use std::time::{Duration, Instant};

use common::{
    Pilot, find_node, launch_args, open_connection, rows_loaded, run_query, sqlite_workspace,
};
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

/// A connection `lite` the session holds read-only, as Count asks of SQLite.
const READ_ONLY_LITE: &str =
    "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n";

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_shows_its_rows_cancels_to_at_least_then_counts_a_parked_result_exactly() {
    let ws = sqlite_workspace();
    // Read-only, so the count's cut of the parked result settles instead of draining.
    std::fs::write(ws.path().join("dbento.toml"), READ_ONLY_LITE).unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, HUGE, false).await;
    until(&pilot, "the cap park", 30, |t| {
        find_node(t, "count").is_some_and(|n| n["disabled"] != json!(true))
            && rows_loaded(t) == 1000
    })
    .await;
    click(&pilot, "count").await;
    until(&pilot, "count progress", 60, |t| {
        name(t, "result-count-progress")
            .is_some_and(|l| l.starts_with("counting ") && !l.starts_with("counting 0 rows"))
    })
    .await;
    click(&pilot, "result-count-cancel").await;
    until(&pilot, "the cancelled total", 30, |t| {
        name(t, "result-count-total").is_some_and(|l| l.starts_with("count cancelled at "))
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
        find_node(t, "result-count-total").is_none() && rows_loaded(t) == 1000
    })
    .await;
    click(&pilot, "count").await;
    let tree = until(&pilot, "the exact total", 60, |t| {
        name(t, "footer-rows") == Some("1,000 of 5,000 rows")
    })
    .await;
    assert_eq!(rows_loaded(&tree), 1000, "the grid keeps its loaded rows");
    assert!(
        find_node(&tree, "result-count").is_none(),
        "the footer has no Count button: {tree}"
    );
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capped_results_count_waits_for_the_rest_of_its_run() {
    let ws = sqlite_workspace();
    std::fs::write(ws.path().join("dbento.toml"), READ_ONLY_LITE).unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    open_connection(&pilot, "connection-lite").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    // The first statement stops at the 1,000-row cap; the second takes seconds to reach its
    // one row, so the run is still busy while Result 1 is shown.
    let script = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000) SELECT n FROM r;\n\
        WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100000000) SELECT count(*) FROM r";
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": script }),
        )
        .await;
    click(&pilot, "run-all").await;
    until(&pilot, "the second statement running", 30, |t| {
        name(t, "statement-result-1").is_some_and(|l| l.starts_with("Running"))
    })
    .await;
    click(&pilot, "statement-result-0").await;
    let tree = until(&pilot, "Result 1's Count", 30, |t| {
        find_node(t, "count").is_some()
    })
    .await;
    assert!(
        name(&tree, "statement-result-1").is_some_and(|l| l.starts_with("Running")),
        "the second statement still runs when Count is checked: {tree}"
    );
    let count = &find_node(&tree, "count").unwrap()["disabled"];
    assert_eq!(count, &json!(true), "Count waits for the run: {tree}");

    until(&pilot, "the run's end", 300, |t| {
        name(t, "statement-result-1") == Some("1 row")
    })
    .await;
    click(&pilot, "statement-result-0").await;
    let tree = until(&pilot, "Count offered", 30, |t| {
        find_node(t, "count").is_some_and(|n| n["disabled"] != json!(true))
    })
    .await;
    assert_eq!(name(&tree, "count"), Some("Count rows"), "{tree}");
    // Switching the shown result refreshes the toolbar with no model change: Result 2's one
    // row is all loaded, so its Count is off, and Result 1's is offered again.
    click(&pilot, "statement-result-1").await;
    until(&pilot, "Result 2's Count off", 30, |t| {
        find_node(t, "count").is_some_and(|n| n["disabled"] == json!(true))
    })
    .await;
    click(&pilot, "statement-result-0").await;
    until(&pilot, "Result 1's Count back", 30, |t| {
        find_node(t, "count").is_some_and(|n| n["disabled"] != json!(true))
    })
    .await;
    pilot.ok("close", json!({})).await;
}
