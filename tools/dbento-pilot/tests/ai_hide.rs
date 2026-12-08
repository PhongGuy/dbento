//! QA under gpui-pilot: Hide from AI on a SQLite column writes `ai.hidden` and badges the row.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, find_node, launch_args, sqlite_workspace};
use serde_json::{Value, json};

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

/// The index of the tree row whose aria path is `aria`, if it is on screen.
fn row(tree: &Value, aria: &str) -> Option<usize> {
    (0..64).find(|i| {
        find_node(tree, &format!("tree-row-{i}")).and_then(|n| n["name"].as_str()) == Some(aria)
    })
}

async fn click(pilot: &Pilot, id: &str, extra: Value) {
    let mut args = json!({ "target": { "id": [id] } });
    if let (Some(a), Some(e)) = (args.as_object_mut(), extra.as_object()) {
        a.extend(e.clone());
    }
    pilot.ok("click", args).await;
}

/// Runs every statement of `sql` on the workspace's `lite` connection through core.
async fn exec(ws: &std::path::Path, sql: &str) {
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

#[tokio::test(flavor = "multi_thread")]
async fn hide_from_ai_writes_the_table_and_badges_the_column() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY, email TEXT);",
    )
    .await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    click(&pilot, "connection-toggle-lite", json!({})).await;
    let tree = until(&pilot, "the table", |t| row(t, "lite.main.t").is_some()).await;
    let t = row(&tree, "lite.main.t").unwrap();
    click(&pilot, &format!("tree-toggle-{t}"), json!({})).await;
    let tree = until(&pilot, "the column", |t| {
        row(t, "lite.main.t.email").is_some()
    })
    .await;
    let email = row(&tree, "lite.main.t.email").unwrap();
    click(
        &pilot,
        &format!("tree-row-{email}"),
        json!({ "button": "right" }),
    )
    .await;
    until(&pilot, "the menu", |t| {
        find_node(t, "tree-menu-hide-ai").is_some()
    })
    .await;
    click(&pilot, "tree-menu-hide-ai", json!({})).await;
    until(&pilot, "the note", |t| {
        find_node(t, "ai-guidance-close").is_some()
    })
    .await;
    click(&pilot, "ai-guidance-close", json!({})).await;
    let tree = until(&pilot, "the badge", |t| {
        row(t, "lite.main.t.email")
            .is_some_and(|i| find_node(t, &format!("tree-ai-hidden-{i}")).is_some())
    })
    .await;
    assert!(
        find_node(&tree, "ai-guidance-close").is_none(),
        "the guidance note stayed open"
    );
    let toml = std::fs::read_to_string(ws.path().join("dbento.toml")).unwrap();
    assert!(
        toml.contains("[connections.lite.ai]\nhidden = [\"t.email\"]\n"),
        "{toml}"
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}
