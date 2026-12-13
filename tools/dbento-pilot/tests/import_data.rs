//! CSV and JSON Lines import under gpui-pilot: Import data from the table's menu, the real file
//! picker answered by pick_file, the preview, the commit prompt, then the rows in the grid.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, sqlite_workspace};
use serde_json::{Value, json};

/// Runs every statement of `sql` on the workspace's `lite` connection through core.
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

/// Polls the tree until `done` holds; returns that tree.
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

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn import_a_csv_into_sqlite_and_commit() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);",
    )
    .await;
    let file = ws.path().join("in.csv");
    std::fs::write(&file, "id,name\n1,a\n2,b\n").unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    // The lone schema `main` opens by itself, so the only table is row 2.
    click(&pilot, "connection-toggle-lite").await;
    until(&pilot, "the table row", |t| {
        name(t, "tree-row-2") == Some("lite.main.t")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "button": "right" }),
        )
        .await;
    click(&pilot, "tree-menu-import").await;
    pilot
        .ok(
            "pick_file",
            json!({ "paths": [file.to_str().unwrap()], "settle_ms": 0 }),
        )
        .await;
    until(&pilot, "the preview", |t| {
        name(t, "import-preview-cell-1-0") == Some("2")
            && name(t, "import-preview-cell-1-1") == Some("b")
    })
    .await;
    click(&pilot, "import-run").await;
    until(&pilot, "the commit prompt", |t| {
        find_node(t, "apply-commit").is_some()
    })
    .await;
    click(&pilot, "apply-commit").await;
    until(&pilot, "the notice", |t| {
        name(t, "notice") == Some("2 rows added to t")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "count": 2 }),
        )
        .await;
    until(&pilot, "the rows in the grid", |t| {
        name(t, "footer-rows") == Some("2 rows")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn import_json_lines_into_sqlite_and_commit() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);",
    )
    .await;
    let file = ws.path().join("in.jsonl");
    std::fs::write(
        &file,
        "{\"id\": 1, \"name\": \"a\"}\r\n\r\n{\"id\": 2, \"name\": \"b\"}\r\n",
    )
    .unwrap();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    click(&pilot, "connection-toggle-lite").await;
    until(&pilot, "the table row", |t| {
        name(t, "tree-row-2") == Some("lite.main.t")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "button": "right" }),
        )
        .await;
    click(&pilot, "tree-menu-import").await;
    pilot
        .ok(
            "pick_file",
            json!({ "paths": [file.to_str().unwrap()], "settle_ms": 0 }),
        )
        .await;
    until(&pilot, "the JSON Lines preview", |t| {
        name(t, "import-preview-cell-1-1") == Some("b")
            && find_node(t, "import-missing-null").is_some()
            && find_node(t, "import-delim-comma").is_none()
    })
    .await;
    click(&pilot, "import-run").await;
    until(&pilot, "the commit prompt", |t| {
        find_node(t, "apply-commit").is_some()
    })
    .await;
    click(&pilot, "apply-commit").await;
    until(&pilot, "the notice", |t| {
        name(t, "notice") == Some("2 rows added to t")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "count": 2 }),
        )
        .await;
    until(&pilot, "the rows in the grid", |t| {
        name(t, "footer-rows") == Some("2 rows")
    })
    .await;
}
