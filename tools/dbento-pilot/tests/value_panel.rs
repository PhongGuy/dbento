//! The value panel under gpui-pilot: JSON folds, an image previews, the panel closes; its
//! tabs stage nothing on a browsed table; JSON edits commit, a parked draft included; the
//! results toolbar toggles it; and an ignored run that measures the panel's caps.
mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args, run_query, sqlite_workspace};
use serde_json::{Value, json};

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
async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}
// Clicks grid cell `id` near its left edge: a wide cell runs under the dock, where a click on
// its centre would land on the panel.
async fn click_cell(pilot: &Pilot, id: &str) {
    let cell = bounds(&pilot.ok("tree", json!({})).await, id);
    let at = json!({ "x": cell.x + 12.0, "y": cell.y + cell.h / 2.0 });
    pilot.ok("click", json!({ "target": at })).await;
}
/// A `w` x `h` RGBA gradient PNG, so a painted preview is never one flat colour.
fn gradient_png(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let data: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x % 256) as u8, (y % 256) as u8, 128, 255]))
            .collect();
        writer.write_image_data(&data).unwrap();
    }
    out
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
async fn element_shot(pilot: &Pilot, id: &str, file: &Path) -> Vec<u8> {
    pilot
        .ok(
            "screenshot",
            json!({ "target": { "id": [id] }, "save_to": file }),
        )
        .await;
    std::fs::read(file).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn json_folds_and_an_image_previews_in_the_value_panel() {
    let ws = sqlite_workspace();
    let doc = r#"{"a": [1, 2, 3], "b": {"c": "d"}}"#;
    exec(
        ws.path(),
        &format!(
            "CREATE TABLE v(id INTEGER PRIMARY KEY, doc TEXT, pic BLOB); \
             INSERT INTO v VALUES (1, '{doc}', X'{}');",
            hex(&gradient_png(64, 48))
        ),
    )
    .await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, "SELECT * FROM v", false).await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    until(&pilot, "the panel", |t| {
        find_node(t, "value-panel-empty").is_some()
    })
    .await;
    click_cell(&pilot, "cell-0-1").await;
    let tree = until(&pilot, "the JSON view", |t| {
        find_node(t, "value-panel-json").is_some()
    })
    .await;
    assert_eq!(
        name(&tree, "value-panel-count"),
        Some("33 chars \u{b7} 33 bytes")
    );
    // The gutter fold icon has no element id; it sits at the view's top-left line.
    let view = bounds(&tree, "value-panel-json");
    let fold = json!({ "x": view.x + 8.0, "y": view.y + 10.0 });
    pilot.ok("hover", json!({ "target": fold })).await;
    let dir = tempfile::tempdir().unwrap();
    let open = element_shot(&pilot, "value-panel-json", &dir.path().join("open.png")).await;
    pilot.ok("click", json!({ "target": fold })).await;
    let folded = element_shot(&pilot, "value-panel-json", &dir.path().join("folded.png")).await;
    assert_ne!(open, folded, "the fold click changed nothing");
    click_cell(&pilot, "cell-0-2").await;
    until(&pilot, "the image preview", |t| {
        name(t, "value-panel-image") == Some("PNG \u{b7} 64 \u{d7} 48")
    })
    .await;
    click(&pilot, "value-panel-close").await;
    until(&pilot, "the panel to close", |t| {
        find_node(t, "value-panel").is_none()
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

// A browsed table is editable, so every tab of a JSON and an image cell is opened there and
// the grid must still hold no pending change.
#[tokio::test(flavor = "multi_thread")]
async fn the_value_panel_tabs_stage_nothing_on_a_browsed_table() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        &format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, doc TEXT, pic BLOB); \
             INSERT INTO t VALUES (1, '{{\"a\": [1, 2]}}', X'{}');",
            hex(&gradient_png(16, 16))
        ),
    )
    .await;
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
            json!({ "target": { "id": ["tree-row-2"] }, "count": 2 }),
        )
        .await;
    until(&pilot, "one row", |t| {
        name(t, "footer-rows") == Some("1 row")
    })
    .await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    until(&pilot, "the panel", |t| {
        find_node(t, "value-panel-empty").is_some()
    })
    .await;
    let unstaged = |t: &Value| {
        find_node(t, "pending-changes").is_none()
            && find_node(t, "cell-modified-0-1").is_none()
            && find_node(t, "cell-modified-0-2").is_none()
    };
    for (cell, tabs) in [
        ("cell-0-1", &["text", "hex", "json"][..]),
        ("cell-0-2", &["hex", "text", "image"][..]),
    ] {
        click_cell(&pilot, cell).await;
        until(&pilot, "the tabs", |t| {
            find_node(t, "value-panel-tabs").is_some()
        })
        .await;
        for tab in tabs {
            click(&pilot, &format!("value-panel-tab-{tab}")).await;
            let shown = format!("value-panel-{tab}");
            let tree = until(&pilot, &shown, |t| find_node(t, &shown).is_some()).await;
            assert!(unstaged(&tree), "the {tab} tab of {cell} staged: {tree}");
        }
    }
    let tree = pilot.ok("tree", json!({})).await;
    assert!(unstaged(&tree), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// One JSON document of about `bytes`, as an array of small objects.
fn json_of(bytes: usize) -> String {
    let item = r#"{"k":123,"v":"abcdefghijklmnopqrstuvwxyz"},"#;
    let mut s = String::from("[");
    while s.len() + item.len() + 1 < bytes {
        s.push_str(item);
    }
    s.pop();
    s.push(']');
    s
}

// Prints cursor-move latency and frame reports for the caps note; run by hand.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "measurement for the value panel caps note"]
async fn measure_value_panel_caps() {
    let ws = sqlite_workspace();
    let rows = [
        json_of(1 << 20),
        json_of((4 << 20) - 4096),
        "x".repeat(1 << 20),
        "small".to_owned(),
    ];
    let mut sql = String::from("CREATE TABLE m(id INTEGER PRIMARY KEY, doc TEXT, pic BLOB);");
    for (i, r) in rows.iter().enumerate() {
        sql.push_str(&format!("INSERT INTO m(id, doc) VALUES ({i}, '{r}');"));
    }
    sql.push_str(&format!(
        "INSERT INTO m(id, pic) VALUES (9, X'{}');",
        hex(&gradient_png(2048, 2048))
    ));
    exec(ws.path(), &sql).await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, "SELECT * FROM m ORDER BY id", false).await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    for (row, label) in [
        (0, "1 MiB JSON"),
        (1, "4 MiB JSON"),
        (2, "1 MiB line"),
        (3, "small"),
    ] {
        let before =
            name(&pilot.ok("tree", json!({})).await, "value-panel-count").map(str::to_owned);
        let moved = Instant::now();
        click_cell(&pilot, &format!("cell-{row}-1")).await;
        let tree = until(&pilot, label, |t| {
            name(t, "value-panel-count").map(str::to_owned) != before
        })
        .await;
        let move_ms = moved.elapsed().as_millis();
        let view = ["value-panel-json", "value-panel-text"]
            .into_iter()
            .find(|id| find_node(&tree, id).is_some())
            .unwrap();
        let b = bounds(&tree, view);
        let at = json!({ "x": b.x + b.w / 2.0, "y": b.y + b.h / 2.0 });
        pilot.ok("frames", json!({ "action": "start" })).await;
        pilot
            .ok(
                "scroll",
                json!({ "target": at, "notches": 100, "notch_ms": 30, "settle_ms": 0 }),
            )
            .await;
        pilot.ok("wait", json!({ "ms": 150 })).await;
        let report = pilot.ok("frames", json!({ "action": "stop" })).await;
        eprintln!("{label}: cursor move to shown {move_ms} ms\nframes: {report}");
    }
    // The picture column sits wholly under the dock, so the cursor reaches it from the key.
    click_cell(&pilot, "cell-4-1").await;
    pilot.ok("key", json!({ "keys": "right" })).await;
    until(&pilot, "the 2048 px preview", |t| {
        name(t, "value-panel-image") == Some("PNG \u{b7} 2048 \u{d7} 2048")
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let shot = element_shot(&pilot, "value-panel-image", &dir.path().join("atlas.png")).await;
    let decoder = png::Decoder::new(std::io::Cursor::new(shot));
    let mut reader = decoder.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut buf).unwrap();
    let colours: std::collections::HashSet<&[u8]> = buf.chunks(4).collect();
    eprintln!("2048 px preview painted {} distinct colours", colours.len());
    assert!(colours.len() > 16, "the 2048 px preview did not paint");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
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
/// Replaces the draft's text with `text` and applies it.
async fn edit_and_apply(pilot: &Pilot, text: &str) {
    click(pilot, "value-panel-json").await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot.ok("type", json!({ "text": text })).await;
    until(pilot, "the Apply button", |t| {
        find_node(t, "value-panel-apply").is_some()
    })
    .await;
    click(pilot, "value-panel-apply").await;
    until(pilot, "the staged edit", |t| {
        name(t, "pending-changes") == Some("1 pending change")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_json_edit_commits_and_a_second_rolls_back() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        r#"CREATE TABLE v(id INTEGER PRIMARY KEY, j JSON); INSERT INTO v VALUES (1, '{"a": 1}');"#,
    )
    .await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    click(&pilot, "connection-toggle-lite").await;
    until(&pilot, "the table row", |t| {
        name(t, "tree-row-2") == Some("lite.main.v")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "count": 2 }),
        )
        .await;
    until(&pilot, "one row", |t| {
        name(t, "footer-rows") == Some("1 row")
    })
    .await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    click_cell(&pilot, "cell-0-1").await;
    until(&pilot, "the draft", |t| {
        find_node(t, "value-panel-json").is_some()
    })
    .await;

    edit_and_apply(&pilot, r#"{"b": [2]}"#).await;
    click(&pilot, "save-edits").await;
    until(&pilot, "the prompt", |t| {
        find_node(t, "apply-commit").is_some()
    })
    .await;
    click(&pilot, "apply-commit").await;
    // The exact text proves no bracket or quote was paired by the editor while typing.
    until(&pilot, "the committed browse", |t| {
        name(t, "cell-0-1") == Some(r#"{"b": [2]}"#) && find_node(t, "pending-changes").is_none()
    })
    .await;
    assert_eq!(
        scalar(ws.path(), "SELECT j FROM v WHERE id = 1").await,
        r#"{"b": [2]}"#
    );

    // A second edit rolled back leaves the committed value in the database.
    click_cell(&pilot, "cell-0-1").await;
    until(&pilot, "the draft", |t| {
        find_node(t, "value-panel-json").is_some()
    })
    .await;
    edit_and_apply(&pilot, "[0]").await;
    click(&pilot, "save-edits").await;
    until(&pilot, "the prompt", |t| {
        find_node(t, "apply-rollback").is_some()
    })
    .await;
    click(&pilot, "apply-rollback").await;
    until(&pilot, "the prompt to close", |t| {
        find_node(t, "apply-rollback").is_none()
    })
    .await;
    assert_eq!(
        scalar(ws.path(), "SELECT j FROM v WHERE id = 1").await,
        r#"{"b": [2]}"#
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_json_draft_survives_closing_the_panel_and_commits() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        r#"CREATE TABLE v(id INTEGER PRIMARY KEY, j JSON); INSERT INTO v VALUES (1, '{"a": 1}');"#,
    )
    .await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    click(&pilot, "connection-toggle-lite").await;
    until(&pilot, "the table row", |t| {
        name(t, "tree-row-2") == Some("lite.main.v")
    })
    .await;
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["tree-row-2"] }, "count": 2 }),
        )
        .await;
    until(&pilot, "one row", |t| {
        name(t, "footer-rows") == Some("1 row")
    })
    .await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    click_cell(&pilot, "cell-0-1").await;
    until(&pilot, "the draft", |t| {
        find_node(t, "value-panel-json").is_some()
    })
    .await;
    click(&pilot, "value-panel-json").await;
    pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
    pilot.ok("type", json!({ "text": r#"{"c": 3}"# })).await;
    until(&pilot, "the dirty marker", |t| {
        find_node(t, "value-panel-dirty").is_some()
    })
    .await;

    click(&pilot, "value-panel-close").await;
    until(&pilot, "the panel to close", |t| {
        find_node(t, "value-panel").is_none()
    })
    .await;
    // The cursor moves off the draft's cell while the panel is closed.
    click_cell(&pilot, "cell-0-0").await;
    pilot.ok("key", json!({ "keys": "ctrl-shift-j" })).await;
    let tree = until(&pilot, "the draft back", |t| {
        find_node(t, "value-panel-dirty").is_some() && find_node(t, "value-panel-apply").is_some()
    })
    .await;
    assert!(
        find_node(&tree, "pending-changes").is_none(),
        "parking staged: {tree}"
    );
    assert!(find_node(&tree, "value-panel-dropped").is_none(), "{tree}");

    click(&pilot, "value-panel-apply").await;
    until(&pilot, "the staged edit", |t| {
        name(t, "pending-changes") == Some("1 pending change")
    })
    .await;
    click(&pilot, "save-edits").await;
    until(&pilot, "the prompt", |t| {
        find_node(t, "apply-commit").is_some()
    })
    .await;
    click(&pilot, "apply-commit").await;
    until(&pilot, "the committed browse", |t| {
        name(t, "cell-0-1") == Some(r#"{"c": 3}"#) && find_node(t, "pending-changes").is_none()
    })
    .await;
    assert_eq!(
        scalar(ws.path(), "SELECT j FROM v WHERE id = 1").await,
        r#"{"c": 3}"#
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// The results toolbar's toggle opens the value panel and a second click closes it; its
/// accessible name is the palette's label.
#[tokio::test(flavor = "multi_thread")]
async fn the_results_toolbar_button_toggles_the_value_panel() {
    let ws = sqlite_workspace();
    exec(
        ws.path(),
        "CREATE TABLE t(id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);",
    )
    .await;
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, "SELECT * FROM t", false).await;
    let tree = until(&pilot, "the toolbar toggle", |t| {
        find_node(t, "result-value-panel").is_some()
    })
    .await;
    assert_eq!(
        name(&tree, "result-value-panel"),
        Some("Toggle value panel")
    );
    click(&pilot, "result-value-panel").await;
    until(&pilot, "the panel", |t| {
        find_node(t, "value-panel").is_some()
    })
    .await;
    click(&pilot, "result-value-panel").await;
    until(&pilot, "the panel closing", |t| {
        find_node(t, "value-panel").is_none()
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
