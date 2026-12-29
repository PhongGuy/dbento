//! The question before a sync deletes many of the team's files, under gpui-pilot: it is asked in
//! the window, and both answers do what they say.
//! Set DBENTO_SHOTS_DIR to keep the shot.
mod common;

use common::team::{name, team_fixture, until};
use common::{Pilot, find_node};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn missing_files_are_brought_back_or_deleted_as_answered() {
    let t = team_fixture("write");
    for rel in ["queries/b.sql", "queries/reports/monthly.sql"] {
        t.local_commit(rel, "select 2;\n");
    }
    let pilot = Pilot::start().await;
    pilot.ok("launch", t.launch_args()).await;
    until(&pilot, "synced", |tr| {
        name(tr, "team-status") == Some("Synced")
    })
    .await;

    std::fs::remove_dir_all(t.ws.join("queries")).unwrap();
    let asked = |tr: &_| find_node(tr, "team-deletes").is_some();
    let tree = until(&pilot, "the question", asked).await;
    assert_eq!(
        name(&tree, "team-deletes-text"),
        Some(
            "Syncing would delete 3 files for the whole team: queries/a.sql, queries/b.sql, \
             queries/reports/monthly.sql. Nothing was sent. Delete them for everyone, or bring \
             them back?"
        )
    );
    assert_eq!(name(&tree, "team-status"), Some("Confirm deletes"));
    if let Some(dir) = std::env::var_os("DBENTO_SHOTS_DIR").map(std::path::PathBuf::from) {
        let file = dir.join("team-deletes.png");
        pilot.ok("screenshot", json!({ "save_to": file })).await;
    }
    let click = |id: &str| json!({ "target": { "id": [id] } });
    pilot.ok("click", click("team-deletes-back")).await;
    until(&pilot, "synced again", |tr| {
        name(tr, "team-status") == Some("Synced")
    })
    .await;
    assert!(t.ws.join("queries/reports/monthly.sql").exists());
    assert!(t.origin_show("queries/b.sql").is_some());

    std::fs::remove_dir_all(t.ws.join("queries")).unwrap();
    until(&pilot, "the second question", asked).await;
    pilot.ok("click", click("team-deletes-confirm")).await;
    until(&pilot, "synced after the delete", |tr| {
        name(tr, "team-status") == Some("Synced")
    })
    .await;
    assert_eq!(t.origin_show("queries/b.sql"), None);
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}
