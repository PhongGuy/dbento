//! A narrow window drops the All label before Run's, so the toolbar's main action still reads
//! "Run" while All shows only its icon, in both themes, under gpui-pilot. Set
//! DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, Rect, bounds, find_node, launch_args, open_connection, sqlite_workspace};
use serde_json::{Value, json};

/// Read-only, so the toolbar carries its read-only badge as well.
const READ_ONLY_LITE: &str =
    "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n";
/// A window narrow enough to drop All's label but wide enough to keep Run's.
const NARROW: u32 = 800;

// Whether two rectangles share any horizontal span, allowing for rounding.
fn overlaps(a: Rect, b: Rect) -> bool {
    a.x + a.w > b.x + 0.5 && b.x + b.w > a.x + 0.5
}

// The widths of the items whose labels collapse, or None for one not in the tree.
fn widths(tree: &Value) -> [Option<f64>; 3] {
    ["run", "run-all", "read-only-badge"].map(|id| find_node(tree, id).map(|_| bounds(tree, id).w))
}

// Resizes the window, then waits until two trees in a row agree on the collapsing widths,
// since the toolbar steps down one level per frame.
async fn settled(pilot: &Pilot, width: u32) -> Value {
    pilot
        .ok("resize", json!({ "width": width, "height": 800 }))
        .await;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last = pilot.ok("tree", json!({})).await;
    loop {
        pilot.ok("wait", json!({ "ms": 50 })).await;
        let tree = pilot.ok("tree", json!({})).await;
        if widths(&tree) == widths(&last) {
            return tree;
        }
        assert!(
            Instant::now() < deadline,
            "the toolbar never settled at {width}: {:?} then {:?}",
            widths(&last),
            widths(&tree)
        );
        last = tree;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_keeps_its_label_while_all_goes_bare() {
    // Both themes run and shoot before the verdict, so one failing theme hides no shot.
    let mut wrong = Vec::new();
    for theme in ["dark", "light"] {
        let ws = sqlite_workspace();
        std::fs::write(ws.path().join("dbento.toml"), READ_ONLY_LITE).unwrap();
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", ws.path());
        args["env"] = json!({ dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        open_connection(&pilot, "connection-lite").await;
        pilot
            .ok("tree", json!({ "wait_for": { "id": ["run-all"] } }))
            .await;

        // Wide, both halves are labelled; Run also carries its key hint.
        let wide = settled(&pilot, 1440).await;
        let (run_wide, all_wide) = (bounds(&wide, "run"), bounds(&wide, "run-all"));
        let keys = find_node(&wide, "run-keys").map_or(0., |_| bounds(&wide, "run-keys").w);

        let tree = settled(&pilot, NARROW).await;
        if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("run-label-{NARROW}-{theme}.png"));
            pilot
                .ok(
                    "screenshot",
                    json!({ "target": { "id": ["query-toolbar"] }, "save_to": file }),
                )
                .await;
        }
        let (run, all) = (bounds(&tree, "run"), bounds(&tree, "run-all"));
        // The label and its gap take more room than the hint chip alone.
        if run.w < run_wide.w - keys - 4. {
            wrong.push(format!(
                "{theme}: at {NARROW} run {run:?} lost its label (wide {run_wide:?}, keys {keys})"
            ));
        }
        if all.w >= all_wide.w - 0.5 {
            wrong.push(format!(
                "{theme}: at {NARROW} run-all {all:?} still shows its label ({all_wide:?})"
            ));
        }
        for other in ["run", "read-only-badge", "count-tip", "query-connection"] {
            if find_node(&tree, other).is_some() && overlaps(all, bounds(&tree, other)) {
                wrong.push(format!(
                    "{theme}: run-all {all:?} overlaps {other} {:?}",
                    bounds(&tree, other)
                ));
            }
        }
        let bar = bounds(&tree, "query-toolbar");
        if all.x + all.w > bar.x + bar.w + 0.5 {
            wrong.push(format!("{theme}: run-all {all:?} past the toolbar {bar:?}"));
        }
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
