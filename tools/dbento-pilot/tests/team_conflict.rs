//! Conflicts and a failed sync under gpui-pilot, in dark and light: every version of a file has a
//! row with its four choices, a newer text is shown before Keep mine replaces it, and a failure
//! stays in view until its Retry goes well or, once it is over, until it is dismissed.
//! Set DBENTO_SHOTS_DIR to keep the shots.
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
        says(tr, "Sync failed: This folder is on branch")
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

    // A server that says much, with empty lines, leaves the window its room.
    std::fs::remove_file(&lock).unwrap();
    let much = "f() { for n in $(seq 40); do printf 'line %s of what the server says\\n\\n' $n >&2; \
                done; exit 1; }; f";
    t.origin
        .git(&t.ws, &["config", "remote.origin.uploadpack", much]);
    click(&pilot, "team-failure-retry").await;
    until(&pilot, "the long reason", |tr| says(tr, "line 40 of what")).await;
    shot(&pilot, &format!("team-failure-long-{theme}.png")).await;

    t.origin
        .git(&t.ws, &["config", "--unset", "remote.origin.uploadpack"]);
    click(&pilot, "team-failure-retry").await;
    until(&pilot, "synced after the retry", |tr| {
        name(tr, "team-status") == Some("Synced") && find_node(tr, "team-failure").is_none()
    })
    .await;
    reaches_the_origin(&t, A, "select 2;\n");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// A saved delete, unchanged and changed since, and a choice that cannot be carried out.
async fn deletes_and_errors(theme: &str) {
    const B: &str = "queries/b.sql";
    let t = team_fixture("write");
    t.origin.git(&t.ws, &["rm", "-q", A]);
    t.local_commit(B, "mine\n");
    t.teammate(A, "select 3;\n");
    t.teammate(B, "theirs\n");
    let pilot = Pilot::start().await;
    let mut args = t.launch_args();
    args["env"][dbento_pilot::THEME_VAR] = json!(theme);
    pilot.ok("launch", args).await;
    let says = |tr: &Value, part: &str, path: &str, what: &str| {
        let ids = rows(tr, part, path);
        ids.iter()
            .any(|id| name(tr, id).is_some_and(|n| n.contains(what)))
    };
    let tree = until(&pilot, "the saved delete", |tr| {
        says(tr, "team-conflict-text", A, "was deleted here")
            && !rows(tr, "team-conflict", B).is_empty()
    })
    .await;
    assert!(rows(&tree, "team-conflict-both", A).is_empty());
    shot(&pilot, &format!("team-conflict-delete-{theme}.png")).await;

    // A newer file at the deleted path, and a folder where the other file was.
    write(&t.ws, A, "newer\n");
    std::fs::remove_file(t.ws.join(B)).unwrap();
    write(&t.ws, "queries/b.sql/inner.sql", "select 1;\n");
    let tree = until(&pilot, "the changed row", |tr| {
        says(tr, "team-conflict-reload", A, "Keep the file")
            && name(tr, "team-status") == Some("Conflicts in 2 files")
    })
    .await;
    assert!(says(
        &tree,
        "team-conflict-text",
        A,
        "you deleted it before"
    ));
    reaches_the_origin(&t, "queries/b.sql/inner.sql", "select 1;\n");
    click(&pilot, &rows(&tree, "team-conflict-keep", B)[0]).await;
    let failed = |tr: &Value| says(tr, "team-conflict-why", B, "queries/b.sql is a folder now");
    until(&pilot, "the reason", failed).await;
    shot(&pilot, &format!("team-conflict-error-{theme}.png")).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert!(failed(&tree), "the reason went by itself");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// A sync that put a file back is well again but says so until dismissed, and so does a sign-out
/// that failed.
async fn dismissed(theme: &str) {
    const Q: &str = "queries/q.sql";
    let t = team_fixture("write");
    t.teammate(Q, "one;\n");
    t.origin.git(&t.ws, &["pull", "-q", "--ff-only"]);
    t.teammate(Q, "zero;\none;\n");
    // As a sync leaves the folder that was killed while it wrote the team's file.
    let git = |args: &[&str]| t.origin.git(&t.ws, args).trim().to_owned();
    git(&["fetch", "-q"]);
    let tree = "origin/main^{tree}";
    let landing = git(&[
        "commit-tree",
        tree,
        "-p",
        "HEAD",
        "-p",
        "origin/main",
        "-m",
        "landing",
    ]);
    git(&["update-ref", "refs/worktree/dbento-landing", &landing]);
    write(&t.ws, Q, "zero;\n");
    let pilot = Pilot::start().await;
    let mut args = t.launch_args();
    args["env"][dbento_pilot::THEME_VAR] = json!(theme);
    pilot.ok("launch", args).await;
    let tree = until(&pilot, "a sync that is well again", |tr| {
        name(tr, "team-failure-retry") == Some("Dismiss")
            && name(tr, "team-status") == Some("Synced")
    })
    .await;
    let says = name(&tree, "team-failure-text").unwrap();
    assert!(says.starts_with("The last sync was interrupted"), "{says}");
    assert!(!says.contains("Sync again"), "it has synced: {says}");
    shot(&pilot, &format!("team-failure-dismiss-{theme}.png")).await;
    click(&pilot, "team-failure-retry").await;
    until(&pilot, "the banner to go", |tr| {
        find_node(tr, "team-failure").is_none()
    })
    .await;

    // The account cannot be taken out of a file that is a folder. The app writes the file only under
    // this lock, so it puts none there in between.
    let lock = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.state.join("team.json.lock"))
        .unwrap();
    lock.lock().unwrap();
    std::fs::remove_file(t.state.join("team.json")).unwrap();
    std::fs::create_dir(t.state.join("team.json")).unwrap();
    drop(lock);
    pilot.ok("key", json!({ "keys": "ctrl-shift-p" })).await;
    until(&pilot, "the palette", |tr| {
        find_node(tr, "palette").is_some()
    })
    .await;
    pilot
        .ok("type", json!({ "text": "sign out of team" }))
        .await;
    pilot.ok("key", json!({ "keys": "enter" })).await;
    let tree = until(&pilot, "the reason", |tr| {
        find_node(tr, "team-sign-out-error").is_some()
    })
    .await;
    let says = name(&tree, "team-sign-out-error-text").unwrap();
    assert!(says.starts_with("Cannot sign out: "), "{says}");
    shot(&pilot, &format!("team-sign-out-error-{theme}.png")).await;
    click(&pilot, "team-sign-out-error-dismiss").await;
    until(&pilot, "the banner to go", |tr| {
        find_node(tr, "team-sign-out-error").is_none()
    })
    .await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_delete_and_a_failed_choice_are_told_in_the_dark_theme() {
    deletes_and_errors("dark").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_over_can_be_dismissed_in_the_dark_theme() {
    dismissed("dark").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_delete_and_a_failed_choice_are_told_in_the_light_theme() {
    deletes_and_errors("light").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_over_can_be_dismissed_in_the_light_theme() {
    dismissed("light").await;
}
