//! The results footer paused at the total memory cap, in a session at 1280, 900 and 480:
//! Raise limit keeps its AT-SPI id at every width, the pause shortens to its compact text
//! before it turns into an icon, the fetch buttons stay whole beside it, and the icon's tooltip
//! stays inside the window frame.
mod common;

use std::time::{Duration, Instant};

use common::{
    Pilot, Rect, bounds, find_node, launch_args, run_query, session_app, sqlite_workspace,
};
use dbento_app::app::AppPaths;
use dbento_app::persist::save_json;
use dbento_app::results_pane::auto_pause_text;
use dbento_app::settings::Settings;
use dbento_app::tab_model::AutoPause;
use serde_json::{Value, json};

/// About 330 MiB held: whole under one result's own memory pause (half its budget), so four
/// copies hold more than 1 GiB.
const BIG: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r \
    WHERE n < 17000) SELECT n, printf('%20000d', n) AS pad FROM r";
const MANY: &str = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c \
    WHERE n < 1500) SELECT n FROM c";
/// The icon a pause shrinks to is 12 px wide.
const GLYPH: f64 = 14.0;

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

async fn key(pilot: &Pilot, keys: &str) {
    pilot.ok("key", json!({ "keys": keys })).await;
}

/// The id of the first node whose id starts with `prefix` and whose name is `name`.
fn id_named(tree: &Value, prefix: &str, name: &str) -> Option<String> {
    tree["nodes"].as_array()?.iter().find_map(|n| {
        let id = n["id"].as_str()?;
        (id.starts_with(prefix) && n["name"] == json!(name)).then(|| id.to_owned())
    })
}

/// Opens tab `Query {n}` on the active connection and runs `sql` in it, with no row limit
/// when `unlimited`.
async fn run_in_new_tab(pilot: &Pilot, n: usize, sql: &str, unlimited: bool) {
    key(pilot, "ctrl-t").await;
    let title = format!("Query {n}");
    until(pilot, &title, |t| id_named(t, "tab-", &title).is_some()).await;
    pilot
        .ok(
            "type",
            json!({ "target": { "id": ["editor"] }, "text": sql }),
        )
        .await;
    if unlimited {
        for _ in 0..4 {
            pilot
                .ok("click", json!({ "target": { "id": ["row-limit"] } }))
                .await;
        }
    }
    pilot
        .ok("click", json!({ "target": { "id": ["run-all"] } }))
        .await;
}

/// Clicks the first node named `label`, of `role` when given, at its centre; the session tree
/// gives the settings dialog's controls names but few ids.
async fn click_named(pilot: &Pilot, role: Option<&str>, label: &str) {
    let tree = until(pilot, label, |t| named(t, role, label).is_some()).await;
    let b = &named(&tree, role, label).expect("the named node")["bounds"];
    let at = |k: &str| b[k].as_f64().expect("bounds");
    let (x, y) = (at("x") + at("w") / 2.0, at("y") + at("h") / 2.0);
    pilot
        .ok("click", json!({ "target": { "x": x, "y": y } }))
        .await;
}

fn named<'a>(tree: &'a Value, role: Option<&str>, label: &str) -> Option<&'a Value> {
    tree["nodes"]
        .as_array()
        .expect("tree nodes")
        .iter()
        .find(|n| n["name"] == json!(label) && role.is_none_or(|r| n["role"] == json!(r)))
}

/// Sets the total result memory to 1 GiB on the settings dialog's Results page.
async fn cap_at_one_gib(pilot: &Pilot) {
    key(pilot, "ctrl-,").await;
    // AT-SPI names a Tab role PageTab.
    click_named(pilot, Some("PageTab"), "Results").await;
    click_named(pilot, None, "1 GiB").await;
    key(pilot, "escape").await;
}

/// Resizes the window and waits for the footer to settle on its level: the root at the new
/// width and the pause's bounds the same in two trees in a row.
async fn width(pilot: &Pilot, w: u32) -> Value {
    pilot
        .ok("resize", json!({ "width": w, "height": 800 }))
        .await;
    let pause = |t: &Value| find_node(t, "auto-load-paused").map(|n| n["bounds"].clone());
    let mut last = None;
    let tree = loop {
        pilot.ok("wait", json!({ "ms": 200 })).await;
        let tree = until(pilot, "the resize", |t| {
            t["nodes"][0]["bounds"]["w"] == json!(f64::from(w))
        })
        .await;
        let now = pause(&tree);
        if now.is_some() && now == last {
            break tree;
        }
        last = now;
    };
    assert!(
        find_node(&tree, "auto-pause-raise-limit").is_some(),
        "no auto-pause-raise-limit at {w}: {tree}"
    );
    tree
}

#[tokio::test(flavor = "multi_thread")]
async fn the_total_pause_reads_at_three_widths_in_a_session() {
    let app = session_app();
    assert!(app.is_file(), "no optimised app at {}", app.display());
    let ws = sqlite_workspace();
    // The total cap starts off, so every big result loads whole; the state lives inside the
    // workspace, which the session can read and write.
    let state = ws.path().join(".state");
    let mut settings = Settings::default();
    settings.results_memory_gib = 0;
    // No stream lifetime, so only the park's own idle close can end the fifth tab's park.
    settings.stream_lifetime_minutes = 0;
    save_json(&AppPaths::in_dir(&state).settings, &settings).unwrap();
    let pilot = Pilot::start().await;
    let mut args = launch_args("session", ws.path());
    args["env"] = json!({ "DBENTO_STATE_DIR": state });
    pilot.ok("launch", args).await;

    // Four big results hold more than 1 GiB between them. A fifth tab parks at its row cap,
    // and turning the 1 GiB cap on then pauses it for the total, as a result parked before
    // the cap filled pauses.
    run_query(&pilot, BIG, true).await;
    for tab in 0..4 {
        if tab > 0 {
            run_in_new_tab(&pilot, tab + 1, BIG, true).await;
        }
        until(&pilot, &format!("big result {tab}"), |t| {
            name(t, "footer-rows") == Some("17,000 rows")
        })
        .await;
    }
    run_in_new_tab(&pilot, 5, MANY, false).await;
    until(&pilot, "the park at the row cap", |t| {
        name(t, "footer-rows") == Some("1,000+ rows") && find_node(t, "fetch-next").is_some()
    })
    .await;
    cap_at_one_gib(&pilot).await;
    until(&pilot, "the total pause", |t| {
        find_node(t, "auto-load-paused").is_some()
            && find_node(t, "auto-pause-raise-limit").is_some()
    })
    .await;

    let wide = bounds(&width(&pilot, 1280).await, "auto-load-paused");
    let mid = bounds(&width(&pilot, 900).await, "auto-load-paused");
    eprintln!("the pause at 1280 {wide:?}, at 900 {mid:?}");
    assert!(
        mid.w > 20.0 && mid.w < wide.w - 1.0,
        "at 900 the pause is {mid:?}, not the compact text (1280: {wide:?})"
    );

    let tree = width(&pilot, 480).await;
    let glyph = bounds(&tree, "auto-load-paused");
    assert!(
        glyph.w > 0.0 && glyph.w <= GLYPH,
        "at 480 the pause is {glyph:?}"
    );
    // The fetch buttons sit whole after the pause icon and clear of the Raise limit gear,
    // outside the group whose text clips.
    let (next, all) = (bounds(&tree, "fetch-next"), bounds(&tree, "fetch-all"));
    let gear = bounds(&tree, "auto-pause-raise-limit");
    eprintln!("at 480 fetch-next {next:?}, fetch-all {all:?}, raise {gear:?}");
    assert!(
        (all.w - next.w).abs() < 0.5 && all.w >= GLYPH,
        "fetch-all {all:?} is not whole beside fetch-next {next:?}"
    );
    assert!(
        all.x >= next.x + next.w && all.x + all.w <= gear.x - 4.0,
        "fetch-all {all:?} runs into the gear {gear:?}"
    );
    // The clipped group ends one 6 px gap before Fetch next, so a whole icon ends by then; the
    // session rounds each edge to a whole pixel.
    assert!(
        glyph.x + glyph.w <= next.x - 6.0 + 1.0,
        "the pause icon {glyph:?} is cut before fetch-next {next:?}"
    );
    pilot
        .ok("hover", json!({ "target": { "id": ["auto-load-paused"] } }))
        .await;
    let tree = until(&pilot, "the pause's tooltip", |t| {
        find_node(t, "tooltip-text").is_some()
    })
    .await;
    // The tooltip carries the whole sentence the pause names, held figure and all.
    let sentence = name(&tree, "auto-load-paused").expect("the pause's sentence");
    let sample = auto_pause_text(AutoPause::Total {
        held: 1 << 30,
        cap: 1 << 30,
    });
    let (lead, _) = sample
        .split_once(" hold ")
        .expect("the sentence names what is held");
    let (_, tail) = sample
        .split_once(" of the ")
        .expect("the sentence names the cap");
    assert!(
        sentence.starts_with(lead) && sentence.ends_with(tail),
        "the pause reads {sentence:?}"
    );
    assert_eq!(name(&tree, "tooltip-text"), Some(sentence), "{tree}");
    let tip = bounds(&tree, "tooltip-frame");
    let frame = frame_of(&tree);
    eprintln!("tooltip {tip:?} in frame {frame:?}");
    // The kit keeps 4 px from the frame's left edge; at the right the session reports no client
    // inset, so the 4 px is kept from the viewport and the box only has to stay inside the frame.
    assert!(
        tip.x >= frame.x + 4.0 - 0.5 && tip.x + tip.w <= frame.x + frame.w + 0.5,
        "the tooltip {tip:?} leaves the window frame {frame:?} or hugs its left edge"
    );
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// The window's visible frame: the root frame less the client inset, which the close
/// button's gap to the root's right edge measures, on each side.
fn frame_of(tree: &Value) -> Rect {
    let root = &tree["nodes"][0]["bounds"];
    let at = |k: &str| root[k].as_f64().expect("the root frame has bounds");
    let close = bounds(tree, "window-close");
    let inset = at("x") + at("w") - (close.x + close.w);
    Rect {
        x: at("x") + inset,
        y: at("y") + inset,
        w: at("w") - 2.0 * inset,
        h: at("h") - 2.0 * inset,
    }
}
