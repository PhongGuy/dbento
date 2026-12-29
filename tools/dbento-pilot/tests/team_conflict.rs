//! Conflicts and a failed sync under gpui-pilot, in dark and light: every version of a file has a
//! row with its four choices, a newer text is shown before Keep mine replaces it, and a failure
//! stays in view until its Retry goes well. Set DBENTO_SHOTS_DIR to keep the shots.
mod common;

use std::time::{Duration, Instant};

use common::team::{PilotTeam, name, team_fixture, until};
use common::{Pilot, find_node};
use dbento_testkit::potluck::write;
use serde_json::{Value, json};

const A: &str = "queries/a.sql";
/// Long enough that its row wraps at 1280 px.
const LONG: &str = "queries/reports/finance/quarterly_revenue_by_region_and_product_family_with_\
                    returns_and_discounts_for_the_last_eight_quarters.sql";

/// The ids of `part` of the rows of `path`, newest version first.
fn rows(tree: &Value, part: &str, path: &str) -> Vec<String> {
    let prefix = format!("{part}-{path}#");
    let last = |n: &Value| n["path"].as_array().and_then(|p| p.last()).cloned();
    let ids = tree["nodes"].as_array().expect("tree nodes").iter();
    ids.filter_map(|n| last(n)?.as_str().map(str::to_owned))
        .filter(|id| id.starts_with(&prefix))
        .collect()
}

async fn click(pilot: &Pilot, id: &str) {
    pilot.ok("click", json!({ "target": { "id": [id] } })).await;
}

/// Keeps the window as `file` when DBENTO_SHOTS_DIR is set.
async fn shot(pilot: &Pilot, file: &str) {
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        std::fs::create_dir_all(&dir).unwrap();
        pilot.ok("wait", json!({ "ms": 300 })).await;
        pilot
            .ok("screenshot", json!({ "save_to": dir.join(file) }))
            .await;
    }
}

fn reaches_the_origin(t: &PilotTeam, rel: &str, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while t.origin_show(rel).as_deref() != Some(text) {
        assert!(Instant::now() < deadline, "{rel} never reached the origin");
        std::thread::sleep(Duration::from_millis(50));
    }
}

async fn conflicts(theme: &str) {
    let t = team_fixture("write");
    for (rel, mine, theirs) in [
        (A, "select 2;\n", "select 3;\n"),
        (LONG, "mine\n", "theirs\n"),
    ] {
        t.local_commit(rel, mine);
        t.teammate(rel, theirs);
    }
    let pilot = Pilot::start().await;
    let mut args = t.launch_args();
    args["env"][dbento_pilot::THEME_VAR] = json!(theme);
    pilot.ok("launch", args).await;
    let both_files = |tr: &Value| {
        rows(tr, "team-conflict", A).len() == 1 && rows(tr, "team-conflict", LONG).len() == 1
    };
    let tree = until(&pilot, "a row for each file", both_files).await;
    assert_eq!(name(&tree, "team-status"), Some("Conflicts in 2 files"));
    let first = rows(&tree, "team-conflict", A).remove(0);

    // A second conflict on the same file leaves the first where it is.
    t.teammate(A, "select 5;\n");
    write(&t.ws, A, "select 4;\n");
    let tree = until(&pilot, "a second version", |tr| {
        rows(tr, "team-conflict", A).len() == 2
    })
    .await;
    assert_eq!(rows(&tree, "team-conflict", A)[1], first, "its id stays");
    let texts = rows(&tree, "team-conflict-text", A);
    let says = |at: usize| name(&tree, &texts[at]).unwrap().to_owned();
    assert!(says(0).contains("yours is saved (your saved version 1 of 2)"));
    assert!(says(1).contains("changed again after this conflict"));
    shot(&pilot, &format!("team-conflicts-{theme}.png")).await;

    let keep = rows(&tree, "team-conflict-keep", A).remove(1);
    click(&pilot, &keep).await;
    let tree = until(&pilot, "the newer text to be shown", |tr| {
        find_node(tr, "confirm-dialog").is_some()
    })
    .await;
    assert_eq!(
        name(&tree, "team-compare-theirs"),
        Some("Delete saved version")
    );
    let dialog = common::bounds(&tree, "confirm-dialog");
    let four = [
        "team-compare-cancel",
        "team-compare-theirs",
        "team-compare-both",
        "team-compare-keep",
    ]
    .map(|id| common::bounds(&tree, id));
    assert!(
        four.iter()
            .all(|b| b.y == four[0].y && b.x > dialog.x && b.x + b.w < dialog.x + dialog.w),
        "one line inside the dialog: {four:?} in {dialog:?}"
    );
    shot(&pilot, &format!("team-compare-changed-{theme}.png")).await;
    click(&pilot, "team-compare-cancel").await;
    let tree = until(&pilot, "the dialog to close", |tr| {
        find_node(tr, "confirm-dialog").is_none()
    })
    .await;

    click(&pilot, &rows(&tree, "team-conflict-both", A)[1]).await;
    let tree = until(&pilot, "one version left", |tr| {
        rows(tr, "team-conflict", A).len() == 1
    })
    .await;
    reaches_the_origin(&t, "queries/a_mine.sql", "select 2;\n");
    click(&pilot, &rows(&tree, "team-conflict-reload", LONG)[0]).await;
    let tree = until(&pilot, "only the newest", |tr| {
        rows(tr, "team-conflict", LONG).is_empty()
    })
    .await;
    shot(&pilot, &format!("team-conflict-one-{theme}.png")).await;
    click(&pilot, &rows(&tree, "team-conflict-keep", A)[0]).await;
    reaches_the_origin(&t, A, "select 4;\n");
    until(&pilot, "synced", |tr| {
        name(tr, "team-status") == Some("Synced") && rows(tr, "team-conflict", A).is_empty()
    })
    .await;
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

async fn failure(theme: &str) {
    let t = team_fixture("write");
    let pilot = Pilot::start().await;
    let mut args = t.launch_args();
    args["env"][dbento_pilot::THEME_VAR] = json!(theme);
    pilot.ok("launch", args).await;
    until(&pilot, "synced", |tr| {
        name(tr, "team-status") == Some("Synced")
    })
    .await;
    t.origin.git(&t.ws, &["checkout", "-q", "-b", "mine"]);
    write(&t.ws, A, "select 2;\n");
    let says = |tr: &Value, what: &str| {
        name(tr, "team-failure-text").is_some_and(|n| n.contains(what))
            && name(tr, "team-status") == Some("Sync failed")
    };
    let tree = until(&pilot, "the reason", |tr| {
        says(tr, "Sync failed: workspace is not on main")
    })
    .await;
    assert!(find_node(&tree, "team-status-retry").is_none());
    shot(&pilot, &format!("team-failure-{theme}.png")).await;

    // A lock file that a killed git left has a reason of several lines.
    t.origin.git(&t.ws, &["checkout", "-q", "main"]);
    let lock = t.ws.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    click(&pilot, "team-failure-retry").await;
    until(&pilot, "the new reason", |tr| says(tr, "index.lock")).await;
    shot(&pilot, &format!("team-failure-wrapped-{theme}.png")).await;

    std::fs::remove_file(&lock).unwrap();
    click(&pilot, "team-failure-retry").await;
    until(&pilot, "synced after the retry", |tr| {
        name(tr, "team-status") == Some("Synced") && find_node(tr, "team-failure").is_none()
    })
    .await;
    reaches_the_origin(&t, A, "select 2;\n");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_version_is_shown_and_settled_in_the_dark_theme() {
    conflicts("dark").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_version_is_shown_and_settled_in_the_light_theme() {
    conflicts("light").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sync_is_retried_from_its_banner_in_the_dark_theme() {
    failure("dark").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_sync_is_retried_from_its_banner_in_the_light_theme() {
    failure("light").await;
}
