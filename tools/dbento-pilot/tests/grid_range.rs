//! A range in the results grid under gpui-pilot: Shift+Down twice grows a three-row block and
//! Ctrl+C copies all of it; Shift+click spans a rectangle from the selected cell.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, launch_args, run_query, sqlite_workspace};
use serde_json::json;

const FOUR_ROWS: &str = "SELECT 1 AS a, 'x' AS b UNION ALL SELECT 2, 'y' \
                         UNION ALL SELECT 3, 'z' UNION ALL SELECT 4, 'w'";

async fn click(pilot: &Pilot, id: &str, modifiers: &[&str]) {
    pilot
        .ok(
            "click",
            json!({ "target": { "id": [id] }, "modifiers": modifiers }),
        )
        .await;
}

async fn key(pilot: &Pilot, keys: &str) {
    pilot.ok("key", json!({ "keys": keys })).await;
}

/// Presses Ctrl+C and polls the clipboard until it holds `want`; returns what it last held.
async fn copied(pilot: &Pilot, want: &str) -> String {
    key(pilot, "ctrl-c").await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let clip = pilot.ok("clipboard", json!({})).await;
        let text = clip["text"].as_str().unwrap_or_default().to_owned();
        if text == want || Instant::now() >= deadline {
            return text;
        }
        pilot.ok("wait", json!({ "ms": 50 })).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shift_down_and_shift_click_copy_a_block() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, FOUR_ROWS, false).await;

    click(&pilot, "cell-0-0", &[]).await;
    key(&pilot, "shift-down").await;
    key(&pilot, "shift-down").await;
    assert_eq!(copied(&pilot, "1\n2\n3").await, "1\n2\n3");

    click(&pilot, "cell-0-1", &[]).await;
    click(&pilot, "cell-2-0", &["shift"]).await;
    assert_eq!(copied(&pilot, "1\tx\n2\ty\n3\tz").await, "1\tx\n2\ty\n3\tz");

    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}
