//! A counted result paused at its row limit keeps the footer's Run again whole in the smallest
//! window, in both themes, under gpui-pilot. Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, bounds, find_node, launch_args, run_query, sqlite_workspace};
use serde_json::{Value, json};

const FIVE_K: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5000) SELECT n FROM r";
/// Read-only, so the count closes the parked stream and Run again is offered.
const READ_ONLY_LITE: &str =
    "dbento = 1\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\nread_only = true\n";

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

#[tokio::test(flavor = "multi_thread")]
async fn run_again_stays_whole_beside_a_count_at_480() {
    // Both themes run and shoot before the verdict, so one failing theme hides no shot.
    let mut wrong = Vec::new();
    for theme in ["dark", "light"] {
        let ws = sqlite_workspace();
        std::fs::write(ws.path().join("dbento.toml"), READ_ONLY_LITE).unwrap();
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", ws.path());
        args["env"] = json!({ dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        run_query(&pilot, FIVE_K, false).await;
        until(&pilot, "the cap park", |t| {
            find_node(t, "count").is_some_and(|n| n["disabled"] != json!(true))
                && name(t, "footer-rows") == Some("1,000+ rows")
        })
        .await;
        pilot
            .ok("click", json!({ "target": { "id": ["count"] } }))
            .await;
        until(&pilot, "the counted total and Run again", |t| {
            name(t, "footer-rows") == Some("1,000 of 5,000 rows")
                && find_node(t, "run-again").is_some()
        })
        .await;
        pilot
            .ok("resize", json!({ "width": 480, "height": 800 }))
            .await;
        pilot.ok("wait", json!({ "ms": 500 })).await;
        let tree = pilot.ok("tree", json!({})).await;
        if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(format!("run-again-480-{theme}.png"));
            pilot.ok("screenshot", json!({ "save_to": file })).await;
        }
        let (b, left, end, footer) = (
            bounds(&tree, "run-again"),
            bounds(&tree, "footer-left"),
            bounds(&tree, "inspector-toggle"),
            bounds(&tree, "result-footer"),
        );
        // The left-hand group clips what it cannot fit; Run again must show inside it or in
        // the room between it and the row view buttons.
        let shown = b.x + b.w <= left.x + left.w + 0.5
            || (b.x >= left.x + left.w - 0.5 && b.x + b.w <= end.x + 0.5);
        if !shown {
            wrong.push(format!(
                "{theme}: run-again {b:?} is clipped by footer-left {left:?} under {end:?}"
            ));
        }
        if b.x < footer.x - 0.5 || b.x + b.w > footer.x + footer.w + 0.5 {
            wrong.push(format!(
                "{theme}: run-again {b:?} leaves the footer {footer:?}"
            ));
        }
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
