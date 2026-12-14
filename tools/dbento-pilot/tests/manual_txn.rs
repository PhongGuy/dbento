//! Manual transaction mode under gpui-pilot: an INSERT on a manual SQLite connection shows
//! the open-transaction indicator, and Roll back leaves the table as it was.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, open_connection, sqlite_workspace};
use serde_json::{Value, json};

/// Runs `sql` on the workspace's `lite` connection through core.
async fn exec(ws: &Path, sql: &str) {
    let w = dbento_core::Workspace::open(ws).unwrap();
    let conn = w.declared("lite").unwrap();
    let mut s = dbento_core::connect(&w, conn, None, Default::default())
        .await
        .unwrap();
    {
        let mut script = s.script(sql);
        while let Some(p) = script.next().await {
            let mut stream = p.unwrap().execute(Default::default()).await.unwrap();
            while stream.next_batch().await.unwrap().is_some() {}
        }
    }
    s.close().await.unwrap();
}

/// The first cell of `sql`'s first row, which must be text.
async fn scalar(ws: &Path, sql: &str) -> String {
    let w = dbento_core::Workspace::open(ws).unwrap();
    let conn = w.declared("lite").unwrap();
    let mut s = dbento_core::connect(&w, conn, None, Default::default())
        .await
        .unwrap();
    let mut out = None;
    {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let mut stream = pending.execute(Default::default()).await.unwrap();
        while let Some(b) = stream.next_batch().await.unwrap() {
            if out.is_none() && !b.is_empty() {
                out = Some(match b.cell(0, 0) {
                    dbento_core::CellRef::Text(t) => t.to_owned(),
                    other => format!("{other:?}"),
                });
            }
        }
    }
    s.close().await.unwrap();
    out.expect("a row")
}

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

#[tokio::test(flavor = "multi_thread")]
async fn a_manual_insert_shows_the_indicator_and_roll_back_leaves_no_row() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);",
    )
    .await;
    // The workspace's TOML ends inside `[connections.lite]`, so the key lands on that connection.
    let toml = ws.path().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(&toml, format!("{text}transaction_mode = \"manual\"\n")).unwrap();

    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    open_connection(&pilot, "connection-lite").await;
    let tree = pilot
        .ok("tree", json!({ "wait_for": { "id": ["txn-mode"] } }))
        .await;
    assert_eq!(name(&tree, "txn-mode"), Some("Manual"));
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "INSERT INTO t VALUES (1, 'a')" }),
        )
        .await;
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
    let tree = until(&pilot, "the indicator", |t| {
        find_node(t, "txn-indicator").is_some()
    })
    .await;
    let shown = name(&tree, "txn-indicator").unwrap_or_default().to_owned();
    assert!(
        shown.starts_with("Transaction open") && shown.ends_with("1 statement"),
        "{shown}"
    );
    pilot
        .ok("click", json!({ "target": { "id": ["txn-rollback"] } }))
        .await;
    until(&pilot, "the indicator to go", |t| {
        find_node(t, "txn-indicator").is_none()
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
    assert_eq!(
        scalar(ws.path(), "SELECT CAST(count(*) AS TEXT) FROM t").await,
        "0"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_mid_script_stops_the_run_and_the_status_bar_says_where() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);",
    )
    .await;
    let toml = ws.path().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(&toml, format!("{text}transaction_mode = \"manual\"\n")).unwrap();

    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    open_connection(&pilot, "connection-lite").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["txn-mode"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({
                "target": { "id": ["editor"] },
                "text": "INSERT INTO t VALUES (1, 'a'); COMMIT; INSERT INTO t VALUES (2, 'b')"
            }),
        )
        .await;
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
    let want = dbento_app::txn::ended_text(dbento_core::Engine::Sqlite, 2);
    let tree = until(&pilot, "the stop notice", |t| {
        name(t, "status-session") == Some(want.as_str())
    })
    .await;
    assert!(find_node(&tree, "txn-indicator").is_none(), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
    assert_eq!(
        scalar(ws.path(), "SELECT CAST(count(*) AS TEXT) FROM t").await,
        "1"
    );
}
