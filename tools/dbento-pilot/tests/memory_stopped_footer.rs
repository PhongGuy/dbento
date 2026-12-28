//! A result stopped at the total memory limit, under gpui-pilot: while the limit is full its
//! footer says loading does not resume and offers Raise limit; once Close results in other tabs frees
//! the memory it offers Run again, whole at 1280, 900 and 480, and the click loads the rows.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, Rect, bounds, find_node, launch_args, rows_loaded, sqlite_workspace};
use dbento_app::app::AppPaths;
use dbento_app::persist::save_json;
use dbento_app::settings::Settings;
use serde_json::{Value, json};

/// About 290 MiB held, under one result's own memory pause, so three load whole inside the
/// 1 GiB limit and a fourth crosses it well before its own pause.
const BIG: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r \
    WHERE n < 15000) SELECT n, printf('%20000d', n) AS pad FROM r";
const WHOLE: &str = "15,000 rows";
const NOTE: &str = "Loading stopped: open results reached the memory limit";
const FULL_TIP: &str = "Loading does not resume by itself. Close results in other tabs or raise the limit, \
    then run the query again.";
const ROOM_TIP: &str = "There is room again. Run the query again to load more.";

async fn until(pilot: &Pilot, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(180);
    loop {
        let tree = pilot.ok("tree", json!({})).await;
        if done(&tree) {
            return tree;
        }
        assert!(Instant::now() < deadline, "{what} never happened: {tree}");
        pilot.ok("wait", json!({ "ms": 200 })).await;
    }
}

fn name<'a>(tree: &'a Value, id: &str) -> Option<&'a str> {
    find_node(tree, id).and_then(|n| n["name"].as_str())
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

/// Opens tab `ix` with the new-tab button, or the connection's tab for 0, and runs BIG there
/// with no row limit.
async fn run_big(pilot: &Pilot, ix: usize) {
    if ix == 0 {
        click(pilot, "connection-lite").await;
        pilot.ok("key", json!({ "keys": "enter" })).await;
    } else {
        click(pilot, "tab-new").await;
    }
    until(pilot, &format!("tab {ix}"), |t| {
        find_node(t, &format!("tab-{ix}")).is_some()
            && find_node(t, "editor").is_some()
            && find_node(t, "footer-rows").is_none()
    })
    .await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": BIG }),
        )
        .await;
    // The row-limit button cycles 1k, 10k, 100k, 1M, then no limit.
    for _ in 0..4 {
        click(pilot, "row-limit").await;
    }
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(name(&tree, "row-limit"), Some("no limit"), "{tree}");
    click(pilot, "run-all").await;
}

/// The `footer-note` tooltip's text after hovering the note.
async fn note_tooltip(pilot: &Pilot) -> String {
    pilot
        .ok("hover", json!({ "target": { "id": ["footer-note"] } }))
        .await;
    let tree = until(pilot, "the note's tooltip", |t| {
        find_node(t, "tooltip-text").is_some()
    })
    .await;
    let text = name(&tree, "tooltip-text").unwrap_or_default().to_owned();
    pilot
        .ok("hover", json!({ "target": { "id": ["result-grid"] } }))
        .await;
    until(pilot, "the tooltip to close", |t| {
        find_node(t, "tooltip-text").is_none()
    })
    .await;
    text
}

/// Resizes the window and waits until Run again's bounds hold for two trees in a row.
async fn width(pilot: &Pilot, w: u32) -> Value {
    pilot
        .ok("resize", json!({ "width": w, "height": 800 }))
        .await;
    let button = |t: &Value| find_node(t, "memory-run-again").map(|n| n["bounds"].clone());
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut last = None;
    loop {
        pilot.ok("wait", json!({ "ms": 200 })).await;
        let tree = until(pilot, "the resize", |t| {
            t["nodes"][0]["bounds"]["w"] == json!(f64::from(w))
        })
        .await;
        let now = button(&tree);
        if now.is_some() && now == last {
            return tree;
        }
        assert!(
            Instant::now() < deadline,
            "memory-run-again never settled at {w}: {tree}"
        );
        last = now;
    }
}

/// Where Run again falls short of being whole and inside the window at `w`, if anywhere.
fn not_whole(tree: &Value, w: u32) -> Option<String> {
    let b = bounds(tree, "memory-run-again");
    let (left, end) = (
        bounds(tree, "footer-left"),
        bounds(tree, "inspector-toggle"),
    );
    let root = &tree["nodes"][0]["bounds"];
    let at = |k: &str| root[k].as_f64().expect("the root has bounds");
    let window = Rect {
        x: at("x"),
        y: at("y"),
        w: at("w"),
        h: at("h"),
    };
    // The footer's left group clips what it cannot fit, so the button sits inside it or in the
    // room between it and the row view buttons; the narrowest level keeps its 12 px icon.
    let shown = b.x + b.w <= left.x + left.w + 0.5
        || (b.x >= left.x + left.w - 0.5 && b.x + b.w <= end.x + 0.5);
    let inside = b.x >= window.x - 0.5 && b.x + b.w <= window.x + window.w + 0.5;
    (!shown || !inside || b.w < 12.0 || b.h <= 0.0)
        .then(|| format!("at {w} memory-run-again {b:?}, footer-left {left:?}, end {end:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_memory_stopped_result_offers_run_again_once_other_results_close() {
    let ws = sqlite_workspace();
    // The 1 GiB limit on from the start; no stream lifetime, so only memory ends a result.
    let state = ws.path().join(".state");
    let mut settings = Settings::default();
    settings.results_memory_gib = 1;
    settings.stream_lifetime_minutes = 0;
    save_json(&AppPaths::in_dir(&state).settings, &settings).unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("headless", ws.path());
    args["env"] = json!({ "DBENTO_STATE_DIR": state });
    pilot.ok("launch", args).await;

    // Three results load whole beneath the limit; the fourth, read on by itself after its
    // first page, crosses it and stops there.
    for ix in 0..3 {
        run_big(&pilot, ix).await;
        until(&pilot, &format!("big result {ix}"), |t| {
            name(t, "footer-rows") == Some(WHOLE)
        })
        .await;
    }
    run_big(&pilot, 3).await;
    let tree = until(&pilot, "the memory stop", |t| {
        name(t, "footer-note") == Some(NOTE)
    })
    .await;
    let stopped = rows_loaded(&tree);
    assert!(stopped > 0 && stopped < 15_000, "stopped at {stopped} rows");
    assert!(
        find_node(&tree, "auto-pause-raise-limit").is_some(),
        "{tree}"
    );
    for id in ["memory-run-again", "run-again", "raise-limit"] {
        assert!(find_node(&tree, id).is_none(), "{id} while full: {tree}");
    }
    let tip = note_tooltip(&pilot).await;
    assert!(
        tip.starts_with(NOTE) && tip.contains(FULL_TIP),
        "full tip {tip:?}"
    );

    // Close results in other tabs, from the palette, on the stopped tab, frees the other three.
    click(&pilot, "title-search").await;
    until(&pilot, "the palette", |t| find_node(t, "palette").is_some()).await;
    pilot
        .ok("type", json!({ "text": "> close results in other tabs" }))
        .await;
    let row = |t: &Value| {
        (0..40)
            .map(|n| format!("palette-row-{n}"))
            .find(|id| name(t, id) == Some("Close results in other tabs"))
    };
    let tree = until(&pilot, "the command row", |t| row(t).is_some()).await;
    click(&pilot, &row(&tree).expect("the row")).await;
    let tree = until(&pilot, "Run again with room", |t| {
        find_node(t, "palette").is_none() && find_node(t, "memory-run-again").is_some()
    })
    .await;
    assert_eq!(name(&tree, "footer-note"), Some(NOTE), "{tree}");
    assert_eq!(rows_loaded(&tree), stopped, "the stopped rows stay");
    assert!(
        find_node(&tree, "auto-pause-raise-limit").is_none(),
        "{tree}"
    );
    let tip = note_tooltip(&pilot).await;
    assert!(
        tip.starts_with(NOTE) && tip.contains(ROOM_TIP),
        "room tip {tip:?}"
    );

    let wrong: Vec<String> = {
        let mut wrong = Vec::new();
        for w in [1280, 900, 480] {
            let tree = width(&pilot, w).await;
            wrong.extend(not_whole(&tree, w));
            // A mid-sized window shortens the note and keeps the button's words.
            let b = bounds(&tree, "memory-run-again");
            if w == 900 && b.w <= 40.0 {
                wrong.push(format!("at {w} memory-run-again {b:?} lost its label"));
            }
        }
        wrong
    };
    assert!(wrong.is_empty(), "{wrong:#?}");

    // The click reruns the same query, which now loads whole.
    click(&pilot, "memory-run-again").await;
    let tree = until(&pilot, "the rerun's rows", |t| {
        name(t, "footer-rows") == Some(WHOLE)
    })
    .await;
    assert_ne!(name(&tree, "footer-note"), Some(NOTE), "{tree}");
    assert!(find_node(&tree, "memory-run-again").is_none(), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
