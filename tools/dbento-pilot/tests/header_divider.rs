//! Each result data column draws its own divider on its header's right edge, the row-number
//! gutter draws none, and hovering a boundary lights it and leaves the grid as it was, under
//! gpui-pilot.
mod common;

use std::path::Path;

use common::{Pilot, Rect, bounds, launch_args, run_query, sqlite_workspace};
use serde_json::{Value, json};

const DIVIDER: &str = "result-col-divider-";

/// The ids of every divider in the tree, in tree order.
fn dividers(tree: &Value) -> Vec<String> {
    tree["nodes"]
        .as_array()
        .expect("tree nodes")
        .iter()
        .filter_map(|n| {
            n["id"]
                .as_str()
                .or_else(|| n["path"].as_array()?.last()?.as_str())
        })
        .filter(|id| id.starts_with(DIVIDER))
        .map(str::to_owned)
        .collect()
}

/// One RGB pixel of a PNG at logical (x, y), at the launch's scale of 1.
fn pixel(png_path: &Path, x: f64, y: f64) -> [u8; 3] {
    let bytes = std::fs::read(png_path).unwrap();
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let frame = reader.next_frame(&mut buf).unwrap();
    let step = frame.line_size / frame.width as usize;
    let (x, y) = (x.round() as usize, y.round() as usize);
    let at = y * frame.line_size + x * step;
    [buf[at], buf[at + 1], buf[at + 2]]
}

fn right(r: Rect) -> f64 {
    r.x + r.w
}

#[tokio::test(flavor = "multi_thread")]
async fn data_columns_draw_a_divider_on_their_right_edge() {
    let ws = sqlite_workspace();
    let pilot = Pilot::start().await;
    pilot.ok("launch", launch_args("headless", ws.path())).await;
    run_query(&pilot, "SELECT 1 AS a, 'two' AS b", false).await;
    let tree = pilot.ok("tree", json!({})).await;

    let mut found = dividers(&tree);
    found.sort();
    assert_eq!(
        found,
        [format!("{DIVIDER}0"), format!("{DIVIDER}1")],
        "one divider per data column and none on the gutter"
    );
    // The kit's header cells count the gutter as column 0.
    for data in 0..2 {
        let line = bounds(&tree, &format!("{DIVIDER}{data}"));
        let cell = bounds(&tree, &format!("col-header-{}", data + 1));
        assert!(
            (right(line) - right(cell)).abs() <= 2.,
            "column {data}: divider ends at {}, its header at {}",
            right(line),
            right(cell)
        );
    }

    // The line sits two pixels inside the edge, clear of the kit's own hairline. It shows
    // against the fill beside it at rest, lights under either half of the resize band, and
    // goes back once the pointer leaves.
    let shots = tempfile::tempdir().unwrap();
    let cell = bounds(&tree, "col-header-1");
    let (edge, y) = (right(cell), cell.y + cell.h / 2.);
    // The fill sample sits midway in the padding between a's content and its divider.
    let (content, line) = (
        bounds(&tree, "result-col-0"),
        bounds(&tree, &format!("{DIVIDER}0")),
    );
    assert!(
        line.x - right(content) >= 2.,
        "a padding gap holds only the header fill"
    );
    let fill_x = (right(content) + line.x) / 2.;
    let driver = &pilot;
    let line_at = |name: &str| {
        let shot = shots.path().join(name);
        async move {
            driver.ok("wait", json!({ "ms": 50 })).await;
            driver.ok("screenshot", json!({ "save_to": &shot })).await;
            (pixel(&shot, line.x, y), pixel(&shot, fill_x, y))
        }
    };
    let (idle, fill) = line_at("idle.png").await;
    assert_ne!(idle, fill, "the idle divider shows on the header fill");
    for (name, x) in [("inner.png", edge - 2.), ("outer.png", edge + 2.)] {
        pilot
            .ok("hover", json!({ "target": { "x": x, "y": y } }))
            .await;
        let (lit, _) = line_at(name).await;
        assert_ne!(lit, idle, "{name}: hovering the band lights the divider");
    }
    // The pointer leaves for the column's name: the filter field below it opens a tooltip, whose
    // shadow falls on the divider.
    pilot
        .ok("hover", json!({ "target": { "id": ["result-col-0"] } }))
        .await;
    assert_eq!(
        line_at("away.png").await.0,
        idle,
        "leaving restores the idle divider"
    );

    let after = pilot.ok("tree", json!({})).await;
    for id in [
        "result-col-0",
        "result-col-1",
        "col-header-1",
        "col-header-2",
    ] {
        let (b, a) = (bounds(&tree, id), bounds(&after, id));
        assert_eq!((b.x, b.w), (a.x, a.w), "{id} moved under the hover");
    }
    assert_eq!(dividers(&after).len(), 2, "the dividers survive the hover");

    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
