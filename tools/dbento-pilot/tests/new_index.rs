//! An index made by keys alone in a small window: the explorer's menu, the dialog, the run,
//! and the explorer showing it without a refresh. Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args, sqlite_workspace};
use serde_json::{Value, json};

const HEIGHT: f64 = 480.;

async fn session(ws: &std::path::Path) -> dbento_core::Session {
    let w = dbento_core::Workspace::open(ws).unwrap();
    let conn = w.declared("lite").unwrap();
    dbento_core::connect(&w, conn, None, Default::default())
        .await
        .unwrap()
}

/// The `lite` workspace with an empty table `t`, written through core.
async fn seeded() -> tempfile::TempDir {
    let ws = sqlite_workspace();
    let mut s = session(ws.path()).await;
    {
        let mut script = s.script("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)");
        while let Some(p) = script.next().await {
            let mut stream = p.unwrap().execute(Default::default()).await.unwrap();
            while stream.next_batch().await.unwrap().is_some() {}
        }
    }
    s.close().await.unwrap();
    ws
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
async fn key(pilot: &Pilot, keys: &str) {
    pilot.ok("key", json!({ "keys": keys })).await;
}
async fn shot(pilot: &Pilot, name: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(name) }))
            .await;
    }
}
fn named(tree: &Value, id: &str) -> Option<String> {
    find_node(tree, id).and_then(|n| n["name"].as_str().map(str::to_owned))
}
fn is_selected(tree: &Value, id: &str) -> bool {
    find_node(tree, id).is_some_and(|n| n["selected"] == json!(true))
}

#[tokio::test(flavor = "multi_thread")]
async fn an_index_is_made_by_keys_in_a_small_window() {
    let ws = seeded().await;
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["width"] = json!(1000);
    args["height"] = json!(HEIGHT);
    pilot.ok("launch", args).await;
    pilot
        .ok("click", json!({ "target": { "id": ["connection-lite"] } }))
        .await;
    key(&pilot, "right").await;
    until(&pilot, "the table row", |t| {
        named(t, "tree-row-2").as_deref() == Some("lite.main.t")
    })
    .await;
    for _ in 0..3 {
        key(&pilot, "down").await;
    }
    until(&pilot, "the table selected", |t| {
        is_selected(t, "tree-row-2")
    })
    .await;
    // Expanded, so the new index's folder has a place to appear.
    key(&pilot, "right").await;
    until(&pilot, "the columns", |t| {
        named(t, "tree-row-3").as_deref() == Some("lite.main.t.id")
    })
    .await;

    // The menu opens for the selected row; the palette then opens the dialog.
    key(&pilot, "shift-f10").await;
    until(&pilot, "the row's menu", |t| {
        find_node(t, "tree-menu-new-index").is_some()
    })
    .await;
    shot(&pilot, "new-index-menu.png").await;
    key(&pilot, "escape").await;
    until(&pilot, "the menu closed", |t| {
        find_node(t, "tree-menu-new-index").is_none()
    })
    .await;
    key(&pilot, "ctrl-shift-p").await;
    until(&pilot, "the palette", |t| find_node(t, "palette").is_some()).await;
    pilot.ok("type", json!({ "text": "New index" })).await;
    until(&pilot, "the command", |t| {
        named(t, "palette-row-0").is_some_and(|n| n.starts_with("New index"))
    })
    .await;
    key(&pilot, "enter").await;
    until(&pilot, "the form", |t| {
        named(t, "new-index-preview").as_deref() == Some("Give the index a name")
    })
    .await;

    pilot.ok("type", json!({ "text": "t_by_id" })).await;
    key(&pilot, "tab").await;
    key(&pilot, "enter").await;
    until(&pilot, "the column menu", |t| {
        find_node(t, "new-index-pick-0").is_some()
    })
    .await;
    key(&pilot, "down").await;
    key(&pilot, "enter").await;
    let tree = until(&pilot, "the statement", |t| {
        named(t, "new-index-preview").as_deref() == Some("CREATE INDEX main.t_by_id ON t (id)")
    })
    .await;
    for id in ["new-index-close", "new-index-open", "new-index-run"] {
        let b = bounds(&tree, id);
        assert!(b.y + b.h <= HEIGHT, "{id} ends at {}", b.y + b.h);
    }
    pilot.ok("wait", json!({ "ms": 300 })).await;
    shot(&pilot, "new-index-dialog.png").await;

    key(&pilot, "ctrl-enter").await;
    let tree = until(&pilot, "the index in the explorer", |t| {
        (0..12)
            .any(|n| named(t, &format!("tree-row-{n}")).as_deref() == Some("lite.main.t/indexes"))
    })
    .await;
    assert!(find_node(&tree, "new-index-dialog").is_none());
    shot(&pilot, "new-index-done.png").await;

    let mut s = session(ws.path()).await;
    let objects = s
        .relation_objects(&dbento_core::RelationRef::new("main", "t"))
        .await
        .unwrap();
    s.close().await.unwrap();
    let names: Vec<_> = objects.indexes().iter().map(|i| i.name()).collect();
    assert_eq!(names, ["t_by_id"]);
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
