//! Closing results under gpui-pilot, on the demo shop in both themes: a script's three results
//! close from the tab menu and by the X, the last close hides the pane and leaves the keys in
//! the editor, and the next run shows the pane at its old height.
//! Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Pilot, Rect, bounds, demo_workspace, find_node, launch_args, open_connection};
use serde_json::{Value, json};

const SCRIPT: &str = "SELECT id, name, country FROM customers ORDER BY name; \
    SELECT id, name, category, price FROM products ORDER BY price DESC; \
    SELECT status, count(*) AS orders FROM orders GROUP BY status ";
const NEXT: &str = "SELECT category, count(*) AS products FROM products GROUP BY category ";
/// How far the split may move a height that is back where it was.
const SAME: f64 = 1.5;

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

async fn click(pilot: &Pilot, id: &str, button: &str) {
    pilot
        .ok(
            "click",
            json!({ "target": { "id": [id] }, "button": button }),
        )
        .await;
}

async fn shot(pilot: &Pilot, file: &Path) {
    pilot.ok("screenshot", json!({ "save_to": file })).await;
}

/// Whether box `r` of a whole-window shot at scale 1 holds a pixel far from its corner's fill.
fn inked(png_path: &Path, r: Rect) -> bool {
    let bytes = std::fs::read(png_path).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut buf).unwrap();
    let (line, step) = (frame.line_size, frame.line_size / frame.width as usize);
    let px = |x: usize, y: usize| [0, 1, 2].map(|i| i32::from(buf[y * line + x * step + i]));
    let (x0, y0) = (r.x as usize, r.y as usize);
    let fill = px(x0, y0);
    let far = |p: [i32; 3]| (0..3).map(|i| (p[i] - fill[i]).abs()).sum::<i32>() > 120;
    (y0..y0 + r.h as usize).any(|y| (x0..x0 + r.w as usize).any(|x| far(px(x, y))))
}

/// The numbers of the result tabs drawn.
fn results(tree: &Value) -> Vec<usize> {
    (0..5)
        .filter(|ix| find_node(tree, &format!("statement-result-{ix}")).is_some())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_last_close_gives_the_editor_the_page_until_the_next_run() {
    let temp = tempfile::tempdir().unwrap();
    let dir: PathBuf = std::env::var_os("DBENTO_SHOTS_DIR").map_or(temp.path().into(), Into::into);
    std::fs::create_dir_all(&dir).unwrap();
    for theme in ["dark", "light"] {
        let file = |what: &str| dir.join(format!("close-results{what}-{theme}.png"));
        let (_home, ws) = demo_workspace().await;
        let pilot = Pilot::start().await;
        let mut args = launch_args("headless", &ws);
        args["env"] = json!({ dbento_pilot::THEME_VAR: theme });
        pilot.ok("launch", args).await;
        open_connection(&pilot, "connection-shop").await;
        until(&pilot, "the editor", |t| find_node(t, "editor").is_some()).await;
        pilot
            .ok(
                "type",
                json!({ "target": { "id": ["editor"] }, "text": SCRIPT }),
            )
            .await;
        click(&pilot, "run-all", "left").await;
        until(&pilot, "three results", |t| {
            results(t) == [0, 1, 2] && find_node(t, "footer-rows").is_some()
        })
        .await;
        click(&pilot, "statement-result-0", "left").await;
        // The pointer rests on the empty editor, so no tooltip or hover covers the strip.
        pilot
            .ok("hover", json!({ "target": { "x": 800, "y": 350 } }))
            .await;
        pilot.ok("wait", json!({ "ms": 500 })).await;
        let tree = pilot.ok("tree", json!({})).await;
        for ix in 0..3 {
            let close = find_node(&tree, &format!("result-close-{ix}"));
            assert_eq!(close.expect("an X")["name"], json!("Close result"));
        }
        let split = bounds(&tree, "editor").h;
        shot(&pilot, &file("")).await;
        for ix in 0..3 {
            let close = bounds(&tree, &format!("result-close-{ix}"));
            assert!(inked(&file(""), close), "X {ix} is drawn, {theme}");
        }

        click(&pilot, "statement-result-1", "right").await;
        until(&pilot, "the menu", |t| {
            ["result-menu-close", "result-menu-close-all"]
                .iter()
                .all(|id| find_node(t, id).is_some())
        })
        .await;
        shot(&pilot, &file("-menu")).await;
        click(&pilot, "result-menu-close-others", "left").await;
        let tree = until(&pilot, "one result left", |t| results(t) == [1]).await;
        assert!((bounds(&tree, "editor").h - split).abs() < SAME, "{tree}");

        click(&pilot, "result-close-1", "left").await;
        let tree = until(&pilot, "the full page", |t| {
            results(t).is_empty() && find_node(t, "result-grid").is_none()
        })
        .await;
        assert!(bounds(&tree, "editor").h > split * 1.5, "{tree}");
        assert!(find_node(&tree, "notice").is_none(), "{tree}");
        shot(&pilot, &file("-none")).await;

        // Typed without a target, so it proves that the editor has the keys.
        pilot.ok("key", json!({ "keys": "ctrl-a" })).await;
        pilot.ok("type", json!({ "text": NEXT })).await;
        click(&pilot, "run-all", "left").await;
        let tree = until(&pilot, "the next result", |t| {
            results(t) == [0] && find_node(t, "footer-rows").is_some()
        })
        .await;
        assert!((bounds(&tree, "editor").h - split).abs() < SAME, "{tree}");
        shot(&pilot, &file("-back")).await;
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
        pilot.assert_bus_untouched();
    }
}
