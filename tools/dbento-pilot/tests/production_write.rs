//! A write on a red connection under gpui-pilot, headless and in a session: the production
//! question shows Run all, and Cancel leaves the row as it was.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, open_connection, session_app, sqlite_workspace};
use serde_json::{Value, json};

/// Runs `sql` on the workspace's `lite` connection through core, as editing.rs does.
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

/// The first cell of `sql`'s first row, as text.
async fn scalar(ws: &Path, sql: &str) -> String {
    let w = dbento_core::Workspace::open(ws).unwrap();
    let conn = w.declared("lite").unwrap();
    let mut s = dbento_core::connect(&w, conn, None, Default::default())
        .await
        .unwrap();
    let mut out = None;
    {
        let mut script = s.script(sql);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(Default::default())
            .await
            .unwrap();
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
async fn a_production_update_asks_and_cancel_leaves_the_row() {
    cancel_a_production_update("headless").await;
}

/// The session backend finds the question's buttons by their AT-SPI ids.
#[tokio::test(flavor = "multi_thread")]
async fn the_production_question_is_answered_by_id_in_a_session() {
    let app = session_app();
    assert!(
        app.is_file(),
        "no optimised app at {}: run `cargo build -p dbento-app --bin dbento-app --profile timing`",
        app.display()
    );
    cancel_a_production_update("session").await;
}

/// Runs an update on a red connection under `mode`, answers its question with Cancel by id,
/// and checks the row is unchanged.
async fn cancel_a_production_update(mode: &str) {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'b');",
    )
    .await;
    let toml = ws.path().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(&toml, format!("{text}color = \"red\"\n")).unwrap();

    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args(mode, ws.path())).await;
    open_connection(&pilot, "connection-lite").await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["editor"] } }))
        .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": "UPDATE t SET name = 'z' WHERE id = 1" }),
        )
        .await;
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
    let tree = until(&pilot, "the production question", |t| {
        find_node(t, "confirm-run-all").is_some()
    })
    .await;
    // A session names a label by its value, so the wording is checked headless only.
    if mode == "headless" {
        assert_eq!(
            name(&tree, "confirm-detail"),
            Some("UPDATE may change data. Run it?")
        );
    }
    pilot
        .ok("click", json!({ "target": { "id": ["confirm-skip"] } }))
        .await;
    until(&pilot, "the question to close", |t| {
        find_node(t, "confirm-run-all").is_none()
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
    assert_eq!(
        scalar(ws.path(), "SELECT name FROM t WHERE id = 1").await,
        "b"
    );
}
