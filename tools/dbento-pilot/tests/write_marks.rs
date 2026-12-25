//! How a write reads in the status bar and its result tab under gpui-pilot: paused at its first
//! rows it says so, where a read in the same place does not; stopped without columns it says
//! "stopped" and counts no rows; read to its end after a Stop it says that it ran.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args, run_query, sqlite_workspace};
use serde_json::{Value, json};

const COUNT: &str =
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000)";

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

/// A pilot whose tab ran `sql` without a row limit and shows its first rows.
async fn ran(ws: &std::path::Path, sql: &str) -> Pilot {
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws)).await;
    run_query(&pilot, sql, true).await;
    pilot
}

async fn stop(pilot: &Pilot) {
    pilot
        .ok("click", json!({ "target": { "id": ["cancel"] } }))
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_paused_write_says_paused() {
    let ws = sqlite_workspace();
    let write =
        format!("CREATE TABLE t(x); BEGIN; {COUNT} INSERT INTO t SELECT n FROM r RETURNING x");
    let pilot = ran(ws.path(), &write).await;
    until(&pilot, "the write's pause", |t| {
        name(t, "status-mark") == Some("paused")
    })
    .await;
    stop(&pilot).await;
    let ran_on = "The statement ran to its end and is not yet committed.";
    let tree = until(&pilot, "the write's end", |t| {
        name(t, "footer-note").is_some_and(|n| n.starts_with(ran_on))
    })
    .await;
    assert_eq!(name(&tree, "status-mark"), Some("done"));
    let rows = name(&tree, "footer-rows").unwrap();
    assert!(rows.ends_with(" of 5,000 rows"), "{rows}");
    for offer in ["fetch-next", "fetch-all", "run-again", "raise-limit"] {
        assert!(find_node(&tree, offer).is_none(), "{offer}: {tree}");
    }
    // The note shortens before it clips: even its short words are over 100 px wide.
    for width in [1280, 900] {
        pilot
            .ok("resize", json!({ "width": width, "height": 800 }))
            .await;
        pilot.ok("wait", json!({ "ms": 500 })).await;
        let tree = pilot.ok("tree", json!({})).await;
        if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("write-ran-{width}.png"));
            pilot.ok("screenshot", json!({ "save_to": file })).await;
        }
        let (note, footer) = (bounds(&tree, "footer-note"), bounds(&tree, "result-footer"));
        assert!(note.w > 100.0, "{width}: {note:?}");
        assert!(
            note.x + note.w <= footer.x + footer.w,
            "{width}: {note:?} in {footer:?}"
        );
    }

    let pilot = ran(ws.path(), &format!("{COUNT} SELECT n FROM r")).await;
    let tree = until(&pilot, "the read's pause", |t| {
        find_node(t, "fetch-all").is_some() || find_node(t, "fetch-next").is_some()
    })
    .await;
    let mark = name(&tree, "status-mark");
    assert!(mark.is_some_and(|m| m != "paused"), "{mark:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_write_without_columns_says_stopped() {
    let ws = sqlite_workspace();
    // The SELECT gives the helper the rows it waits for; the write after it never ends.
    let endless = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) \
                   INSERT INTO t SELECT max(n) FROM r";
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(
        &pilot,
        &format!("CREATE TABLE t(x); SELECT 1; {endless}"),
        true,
    )
    .await;
    until(&pilot, "the write running", |t| {
        name(t, "statement-result-2").is_some_and(|l| l.starts_with("Running"))
    })
    .await;
    stop(&pilot).await;
    let tree = until(&pilot, "the stopped write", |t| {
        name(t, "statement-result-2").is_some_and(|l| l.starts_with("stopped"))
    })
    .await;
    let tab = name(&tree, "statement-result-2").unwrap();
    assert!(!tab.contains("row"), "no rows to count: {tab}");
}
