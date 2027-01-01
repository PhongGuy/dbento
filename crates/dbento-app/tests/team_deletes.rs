//! The question before a sync deletes or empties many of the team's files, and its two answers.
use dbento_app::team::TeamView;
use dbento_core::SyncState;
use gpui_kit::TestAppContext;

use crate::support::team::{TeamFx, TeamStarted, show, team_fx, team_started, touch, wait_view};
use crate::support::{centred_banner, click_id, label_of, present};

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
pub(crate) fn asked(cx: &mut TestAppContext, fx: &TeamFx) -> TeamStarted {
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
fn a_blocked_bring_back_says_what_is_in_the_way_and_can_be_tried_again(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = asked(cx, &fx);
    let label = |cx: &mut TestAppContext, id| label_of(cx, s.win, id);
    assert_eq!(
        label(cx, "team-deletes-back").as_deref(),
        Some("Bring them back")
    );
    std::fs::write(fx.ws.join("queries"), "mine\n").unwrap();
    for id in ["team-deletes-back", "team-deletes-retry"] {
        click_id(cx, s.win, id);
        wait_view(cx, &s, "the reason", |v| {
            matches!(v.state, SyncState::BackBlocked { .. })
        });
        assert_eq!(
            label(cx, "team-deletes-text").as_deref(),
            Some(
                "queries is in the way of the files to bring back. Move it out of the workspace, then try \
                 again. Nothing was overwritten."
            ),
            "after {id}"
        );
    }
    assert_eq!(
        label(cx, "team-deletes-retry").as_deref(),
        Some("Try again")
    );
    assert!(
        !present(cx, s.win, "team-deletes-confirm"),
        "nothing is asked"
    );
    assert_eq!(
        label(cx, "team-status").as_deref(),
        Some("Files in the way")
    );
    std::fs::remove_file(fx.ws.join("queries")).unwrap();
    click_id(cx, s.win, "team-deletes-retry");
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert!(fx.ws.join("queries/b.sql").exists(), "it is back");
    assert!(!present(cx, s.win, "team-deletes"), "the banner stayed");
}

#[gpui_kit::test]
fn a_single_missing_file_is_offered_as_one(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    std::fs::remove_file(fx.ws.join("dbento.toml")).unwrap();
    touch(cx, &s);
    wait_view(cx, &s, "the question", |v| {
        matches!(v.state, SyncState::Unconfirmed(_))
    });
    assert_eq!(
        label_of(cx, s.win, "team-deletes-back").as_deref(),
        Some("Bring it back")
    );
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
        !v.conflicts.is_empty() && v.state == SyncState::Synced
    });
    assert_eq!(fx.origin_show("queries/a.sql").as_deref(), Some("theirs\n"));
}

/// Two emptied queries ask with these words, and `button` leaves `text` in the first of them.
fn answer_emptied(cx: &mut TestAppContext, button: &'static str, text: &str) {
    let fx = team_fx("write");
    fx.local_commit("queries/b.sql", "select 2;\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "the first sync", |v| v.state == SyncState::Synced);
    for path in ["queries/a.sql", "queries/b.sql"] {
        std::fs::write(fx.ws.join(path), "").unwrap();
    }
    touch(cx, &s);
    wait_view(cx, &s, "the question", |v| {
        matches!(v.state, SyncState::Unconfirmed(_))
    });
    for (id, says) in [
        (
            "team-deletes-text",
            "2 files are empty here, and syncing would empty them for the whole team: \
             queries/a.sql, queries/b.sql. Nothing was sent. Empty them for everyone, or bring \
             their text back?",
        ),
        ("team-deletes-back", "Bring them back"),
        ("team-deletes-confirm", "Sync anyway"),
        ("team-status", "Confirm changes"),
    ] {
        assert_eq!(label_of(cx, s.win, id).as_deref(), Some(says), "{id}");
    }
    click_id(cx, s.win, button);
    wait_view(cx, &s, "the sync after the answer", |v| {
        v.state == SyncState::Synced
    });
    let team = fx.origin_show("queries/a.sql");
    assert_eq!(team.as_deref(), Some(text), "at the team");
    let here = std::fs::read_to_string(fx.ws.join("queries/a.sql")).unwrap();
    assert_eq!(here, text, "in the folder");
    assert!(!present(cx, s.win, "team-deletes"), "the banner stayed");
}

#[gpui_kit::test]
fn sync_anyway_empties_the_files_for_the_team(cx: &mut TestAppContext) {
    answer_emptied(cx, "team-deletes-confirm", "");
}

#[gpui_kit::test]
fn bring_them_back_restores_the_text_of_emptied_files(cx: &mut TestAppContext) {
    answer_emptied(cx, "team-deletes-back", "select 1;\n");
}

#[gpui_kit::test]
fn the_banner_is_centred_on_one_line_and_wrapped(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    let blocked = TeamView::new(SyncState::BackBlocked {
        paths: vec!["queries".to_owned()],
    });
    show(cx, &s, blocked);
    let texts = ["team-deletes-text".into()];
    let buttons = ["team-deletes-retry".into()];
    let wide = centred_banner(cx, s.win, 1280., "team-deletes", &texts, &buttons);
    assert_eq!(wide, 32., "one line");
    let narrow = centred_banner(cx, s.win, 560., "team-deletes", &texts, &buttons);
    assert!(narrow > wide, "it wraps: {narrow}");
}

#[gpui_kit::test]
fn the_banner_names_every_private_file_and_scrolls(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    fx.local_commit(".gitignore", "queries/private/\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    let own: Vec<String> = (10..40)
        .map(|n| format!("queries/private/{n}.sql"))
        .collect();
    std::fs::create_dir_all(fx.ws.join("queries/private")).unwrap();
    for path in &own {
        std::fs::write(fx.ws.join(path), "mine\n").unwrap();
    }
    std::fs::remove_file(fx.ws.join(".gitignore")).unwrap();
    touch(cx, &s);
    wait_view(cx, &s, "the question", |v| {
        matches!(v.state, SyncState::Unconfirmed(_))
    });
    let files = label_of(cx, s.win, "team-deletes-files").expect("the list");
    for path in &own {
        assert!(files.contains(path.as_str()), "{path}: {files}");
    }
    let area = ["team-deletes-reason".into()];
    let buttons = ["team-deletes-back".into(), "team-deletes-confirm".into()];
    for width in [1280., 560.] {
        let height = centred_banner(cx, s.win, width, "team-deletes", &area, &buttons);
        assert!(height <= 115., "the window keeps its room: {height}");
    }
}
