//! Close results in other tabs under gpui-pilot: from the tab menu and from the palette it empties
//! every other query tab's result but keeps each tab and its SQL, and the kept tab's result
//! stays; a read parked at its row limit is ended and named in the notice.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, run_query, sqlite_workspace};
use serde_json::{Value, json};

/// One query per tab, each with its own row count, so a rerun proves the tab kept its SQL.
const QUERIES: [(&str, &str); 3] = [
    ("SELECT 1", "1 row"),
    ("SELECT 1 UNION ALL SELECT 2", "2 rows"),
    ("SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3", "3 rows"),
];
const FIVE_K: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000) SELECT n FROM r";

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

async fn click(pilot: &Pilot, id: &str, extra: Value) {
    let mut args = json!({ "target": { "id": [id] } });
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    pilot.ok("click", args).await;
}

/// The id of the rendered palette row named `label`.
fn row_named(tree: &Value, label: &str) -> Option<String> {
    (0..40)
        .map(|n| format!("palette-row-{n}"))
        .find(|id| name(tree, id) == Some(label))
}

// Activates tab `ix` and waits until its pane shows `rows` in the footer, or no result at all
// when `rows` is None.
async fn shows(pilot: &Pilot, ix: usize, rows: Option<&str>) {
    click(pilot, &format!("tab-{ix}"), json!({})).await;
    let what = format!("tab {ix} showing {rows:?}");
    until(pilot, &what, |t| match rows {
        Some(r) => name(t, "footer-rows") == Some(r),
        None => find_node(t, "footer-rows").is_none() && find_node(t, "result-empty").is_some(),
    })
    .await;
}

// Reruns tab `ix` unchanged and waits for its own query's row count.
async fn rerun(pilot: &Pilot, ix: usize) {
    shows(pilot, ix, None).await;
    click(pilot, "run-all", json!({})).await;
    until(pilot, &format!("tab {ix}'s rerun"), |t| {
        name(t, "footer-rows") == Some(QUERIES[ix].1)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn close_other_results_empties_the_other_tabs_but_keeps_their_sql() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, QUERIES[0].0, false).await;
    for (ix, (sql, rows)) in QUERIES.iter().enumerate().skip(1) {
        click(&pilot, "tab-new", json!({})).await;
        until(&pilot, "the new tab", |t| {
            find_node(t, &format!("tab-{ix}")).is_some() && find_node(t, "footer-rows").is_none()
        })
        .await;
        pilot
            .ok(
                "type",
                json!({ "target": { "id": ["editor"] }, "text": sql }),
            )
            .await;
        click(&pilot, "run-all", json!({})).await;
        until(&pilot, "the new tab's rows", |t| {
            name(t, "footer-rows") == Some(*rows)
        })
        .await;
    }

    // From the menu of tab 1: only tab 1 keeps its result, and nothing was kept to report.
    click(&pilot, "tab-1", json!({ "button": "right" })).await;
    until(&pilot, "the tab menu", |t| {
        find_node(t, "tab-menu-close-other-results").is_some()
    })
    .await;
    click(&pilot, "tab-menu-close-other-results", json!({})).await;
    until(&pilot, "the menu's close", |t| {
        find_node(t, "tab-menu-close-other-results").is_none()
    })
    .await;
    shows(&pilot, 1, Some(QUERIES[1].1)).await;
    shows(&pilot, 0, None).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert!(find_node(&tree, "notice").is_none(), "{tree}");
    shows(&pilot, 2, None).await;
    for ix in [0, 2] {
        rerun(&pilot, ix).await;
    }

    // Tab 0 now parks at its row limit; the palette, from tab 2, ends that read and says so.
    click(&pilot, "tab-0", json!({})).await;
    // Typed without a target, so no click drops the selection the new SQL replaces.
    click(&pilot, "editor", json!({})).await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot.ok("type", json!({ "text": FIVE_K })).await;
    click(&pilot, "run-all", json!({})).await;
    until(&pilot, "the cap park", |t| {
        name(t, "footer-rows") == Some("1,000+ rows")
    })
    .await;
    let parked_title = name(&pilot.ok("tree", json!({})).await, "tab-0")
        .expect("tab 0 has a name")
        .to_owned();
    shows(&pilot, 2, Some(QUERIES[2].1)).await;
    click(&pilot, "title-search", json!({})).await;
    until(&pilot, "the palette", |t| find_node(t, "palette").is_some()).await;
    pilot
        .ok("type", json!({ "text": "> close results in other tabs" }))
        .await;
    let tree = until(&pilot, "the command row", |t| {
        row_named(t, "Close results in other tabs").is_some()
    })
    .await;
    click(
        &pilot,
        &row_named(&tree, "Close results in other tabs").unwrap(),
        json!({}),
    )
    .await;
    let tree = until(&pilot, "the ended-read notice", |t| {
        find_node(t, "palette").is_none() && find_node(t, "notice").is_some()
    })
    .await;
    let notice = name(&tree, "notice").unwrap_or_default();
    assert!(
        notice.contains("Ended the open result of") && notice.contains(&parked_title),
        "{notice:?} should name {parked_title:?}"
    );
    assert_eq!(name(&tree, "footer-rows"), Some(QUERIES[2].1), "{tree}");
    shows(&pilot, 0, None).await;
    shows(&pilot, 1, None).await;
    rerun(&pilot, 1).await;
    // The ended tab reconnects and runs the SQL it kept.
    shows(&pilot, 0, None).await;
    click(&pilot, "run-all", json!({})).await;
    until(&pilot, "tab 0's rerun", |t| {
        name(t, "footer-rows") == Some("1,000+ rows")
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
