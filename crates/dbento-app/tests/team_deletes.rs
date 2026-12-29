//! The question before a sync deletes many of the team's files, and its two answers.
use dbento_core::SyncState;
use gpui_kit::TestAppContext;

use crate::support::team::{TeamFx, TeamStarted, team_fx, team_started, touch, wait_view};
use crate::support::{click_id, label_of, present};

fn gone(fx: &TeamFx, rel: &str) -> bool {
    fx.origin_show(rel).is_none()
}

/// Removes the folder with both queries and waits for the question.
fn ask(cx: &mut TestAppContext, fx: &TeamFx, s: &TeamStarted) {
    std::fs::remove_dir_all(fx.ws.join("queries")).unwrap();
    touch(cx, s);
    wait_view(cx, s, "the question", |v| {
        matches!(v.state, SyncState::Unconfirmed(_))
    });
}

/// The app on a folder whose two queries went missing, showing the question.
fn asked(cx: &mut TestAppContext, fx: &TeamFx) -> TeamStarted {
    fx.local_commit("queries/b.sql", "select 2;\n");
    let s = team_started(cx, fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert!(!present(cx, s.win, "team-deletes"), "asked for nothing");
    ask(cx, fx, &s);
    assert_eq!(
        label_of(cx, s.win, "team-deletes-text").as_deref(),
        Some(
            "Syncing would delete 2 files for the whole team: queries/a.sql, queries/b.sql. \
             Nothing was sent. Delete them for everyone, or bring them back?"
        ),
        "the banner"
    );
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Confirm deletes"),
        "the chip"
    );
    assert!(!gone(fx, "queries/a.sql"), "deleted before the answer");
    s
}

#[gpui_kit::test]
fn delete_for_everyone_sends_the_deletes(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = asked(cx, &fx);
    click_id(cx, s.win, "team-deletes-confirm");
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert!(gone(&fx, "queries/a.sql") && gone(&fx, "queries/b.sql"));
    assert!(!present(cx, s.win, "team-deletes"));
}

#[gpui_kit::test]
fn bring_them_back_restores_the_files(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = asked(cx, &fx);
    click_id(cx, s.win, "team-deletes-back");
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    let back = std::fs::read_to_string(fx.ws.join("queries/a.sql")).unwrap();
    assert_eq!(back, "select 1;\n");
    assert!(!gone(&fx, "queries/a.sql") && !gone(&fx, "queries/b.sql"));
    assert!(!present(cx, s.win, "team-deletes"));
}

#[gpui_kit::test]
fn files_the_team_changed_since_offer_to_sync_anyway(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = asked(cx, &fx);
    fx.teammate("queries/a.sql", "theirs\n");
    fx.teammate("queries/b.sql", "theirs\n");
    touch(cx, &s);
    wait_view(
        cx,
        &s,
        "the new question",
        |v| matches!(&v.state, SyncState::Unconfirmed(asked) if asked.paths().is_empty()),
    );
    assert_eq!(
        label_of(cx, s.win, "team-deletes-confirm").as_deref(),
        Some("Sync anyway")
    );
    click_id(cx, s.win, "team-deletes-confirm");
    wait_view(cx, &s, "the team's side", |v| {
        matches!(v.state, SyncState::Conflicted(_))
    });
    assert_eq!(fx.origin_show("queries/a.sql").as_deref(), Some("theirs\n"));
}
