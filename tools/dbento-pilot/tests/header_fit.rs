//! A double-click on a result header's border fits the column to the width the header
//! menu's "Fit width" gives, and leaves the row-number gutter alone, under gpui-pilot.
mod common;

use std::time::{Duration, Instant};

use common::{Pilot, bounds, launch_args, run_query, sqlite_workspace};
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

fn width(tree: &Value, id: &str) -> f64 {
    bounds(tree, id).w
}

#[tokio::test(flavor = "multi_thread")]
async fn a_border_double_click_fits_like_the_menu() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    // Both columns hold the same 100-char text, so their cells set one fit width, wider than
    // the capped starting width.
    let long = "x".repeat(100);
    run_query(
        &pilot,
        &format!("SELECT '{long}' AS a, '{long}' AS b"),
        false,
    )
    .await;
    let start = pilot.ok("tree", json!({})).await;
    let (a0, b0) = (width(&start, "result-col-0"), width(&start, "result-col-1"));
    let gutter = bounds(&start, "result-col-0").x;

    // b is fitted through the menu first; it lies right of a, so a's border stays put.
    pilot
        .ok(
            "click",
            json!({ "target": { "id": ["result-col-1"] }, "button": "right" }),
        )
        .await;
    pilot
        .ok("tree", json!({ "wait_for": { "id": ["header-menu-fit"] } }))
        .await;
    pilot
        .ok("click", json!({ "target": { "id": ["header-menu-fit"] } }))
        .await;
    let fitted = until(&pilot, "the menu fit", |t| width(t, "result-col-1") != b0).await;
    let fit = width(&fitted, "result-col-1");
    assert!(
        fit > a0,
        "the fit widens past the capped start: {a0} -> {fit}"
    );

    // The kit's resize bands carry no tree node, so the border is found from b's header:
    // its content starts 8 px (CELL_PADDING.left) right of the border, and the 4 px bands
    // straddle it.
    let b = bounds(&fitted, "result-col-1");
    let border = json!({ "x": b.x - 8. - 2., "y": b.y + b.h / 2. });
    pilot
        .ok("click", json!({ "target": border, "count": 2 }))
        .await;
    let done = until(&pilot, "the border fit", |t| width(t, "result-col-0") != a0).await;
    assert_eq!(
        width(&done, "result-col-0"),
        fit,
        "a fits like b's menu fit"
    );
    assert_eq!(
        bounds(&done, "result-col-0").x,
        gutter,
        "the gutter keeps its width"
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
