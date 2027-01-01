//! The question about files that a rule kept on this machine until it went, and its two answers.
use dbento_app::team::TeamView;
use dbento_app::team_view::chip_detail;
use dbento_core::SyncState;
use gpui_kit::TestAppContext;

use crate::scroll_layout::bounds;
use crate::support::team::{
    TeamFx, TeamStarted, show, team_fx, team_started, touch, wait_view, write,
};
use crate::support::{centred_banner, click_id, label_of, present};

const OWN: &str = "queries/private/own.sql";

/// The app on a folder whose rule for `files` private files has just gone.
pub(crate) fn asked(cx: &mut TestAppContext, files: usize) -> (TeamFx, TeamStarted, TeamView) {
    let fx = team_fx("write");
    fx.local_commit(".gitignore", "queries/private/\n*.db\n");
    write(&fx.ws, OWN, "my own\n");
    for n in 1..files {
        write(&fx.ws, &format!("queries/private/x{n}.sql"), "mine\n");
    }
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert!(!present(cx, s.win, "team-held-back"), "asked for nothing");
    write(&fx.ws, ".gitignore", "*.db\n");
    let view = ask(cx, &s);
    (fx, s, view)
}

/// Tells the sync of a change and waits for the question.
fn ask(cx: &mut TestAppContext, s: &TeamStarted) -> TeamView {
    touch(cx, s);
    wait_view(cx, s, "the question", |v| {
        v.state == SyncState::Synced && !v.waiting && v.held_back.is_some()
    })
}

fn text(cx: &mut TestAppContext, s: &TeamStarted) -> Option<String> {
    label_of(cx, s.win, "team-held-back-text")
}

#[gpui_kit::test]
fn keep_says_what_becomes_of_new_files_until_that_is_read(cx: &mut TestAppContext) {
    let (fx, s, view) = asked(cx, 2);
    let said = "2 files stay on this machine for now: queries/private/own.sql, \
                queries/private/x1.sql. They were left out of the sync until now. Share them with \
                the team, or keep them here?";
    assert_eq!(text(cx, &s).as_deref(), Some(said));
    let chip = label_of(cx, s.win, "team-status");
    assert_eq!(chip.as_deref(), Some("Synced, 2 only here"));
    assert_eq!(chip_detail(&view).as_deref(), Some(said));
    let keep = label_of(cx, s.win, "team-held-back-keep");
    assert_eq!(keep.as_deref(), Some("Keep them here"));
    click_id(cx, s.win, "team-held-back-keep");
    wait_view(cx, &s, "kept", |v| v.held_back.is_none());
    let kept = "Kept here. New files in queries/private/ stay here too.";
    assert_eq!(text(cx, &s).as_deref(), Some(kept));
    assert!(!present(cx, s.win, "team-held-back-keep"));
    write(&fx.ws, "queries/private/later.sql", "mine\n");
    write(&fx.ws, "queries/new.sql", "new\n");
    touch(cx, &s);
    wait_view(cx, &s, "synced", |v| {
        v.state == SyncState::Synced && !v.waiting
    });
    assert_eq!(fx.origin_show("queries/new.sql").as_deref(), Some("new\n"));
    assert_eq!(text(cx, &s).as_deref(), Some(kept), "still to be read");
    click_id(cx, s.win, "team-held-back-hide");
    assert!(!present(cx, s.win, "team-held-back"));
    for path in [OWN, "queries/private/later.sql"] {
        assert_eq!(fx.origin_show(path), None, "{path}");
    }
}

#[gpui_kit::test]
fn a_query_kept_here_by_the_name_of_its_folder(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let path = "queries/trade-journal/a.sql";
    write(&fx.ws, path, "one\n");
    let s = team_started(cx, &fx);
    ask(cx, &s);
    let said = "queries/trade-journal/a.sql stays on this machine for now. It was left out of the \
                sync until now. Dbento keeps queries/trade-journal/ here because its name looks \
                like that of a private file, such as a database or a key. If you rename the folder, \
                everything in it but databases and keys goes to the team, also what you kept. \
                Share it with the team, or keep it here?";
    assert_eq!(text(cx, &s).as_deref(), Some(said));
    assert!(!present(cx, s.win, "team-left-out"), "told once");
    click_id(cx, s.win, "team-held-back-keep");
    wait_view(cx, &s, "kept", |v| v.held_back.is_none());
    let kept = "Kept here. New queries in queries/trade-journal/ are asked about again.";
    assert_eq!(text(cx, &s).as_deref(), Some(kept));
    assert_eq!(fx.origin_show(path), None);
}

#[gpui_kit::test]
fn share_lists_every_file_before_the_yes(cx: &mut TestAppContext) {
    let (fx, s, _) = asked(cx, 4);
    let share = label_of(cx, s.win, "team-held-back-share");
    assert_eq!(share.as_deref(), Some("Share them"));
    click_id(cx, s.win, "team-held-back-share");
    let all = "queries/private/own.sql\nqueries/private/x1.sql\nqueries/private/x2.sql\n\
               queries/private/x3.sql";
    let listed = label_of(cx, s.win, "confirm-sql");
    assert_eq!(listed.as_deref(), Some(all));
    click_id(cx, s.win, "team-share-cancel");
    assert_eq!(fx.origin_show(OWN), None);
    assert!(present(cx, s.win, "team-held-back"), "the question stands");
    click_id(cx, s.win, "team-held-back-share");
    click_id(cx, s.win, "team-share-confirm");
    wait_view(cx, &s, "shared", |v| {
        v.state == SyncState::Synced && v.held_back.is_none()
    });
    assert!(!present(cx, s.win, "team-held-back"));
    assert_eq!(fx.origin_show(OWN).as_deref(), Some("my own\n"));
    let last = fx.origin_show("queries/private/x3.sql");
    assert_eq!(last.as_deref(), Some("mine\n"));
}

#[gpui_kit::test]
fn a_yes_without_the_server_says_so_and_can_be_taken_back(cx: &mut TestAppContext) {
    let (fx, s, _) = asked(cx, 1);
    let (there, away) = (fx.root.join("git"), fx.root.join("off"));
    std::fs::rename(&there, &away).unwrap();
    click_id(cx, s.win, "team-held-back-share");
    click_id(cx, s.win, "team-share-confirm");
    wait_view(cx, &s, "saved", |v| v.unsent.is_some());
    let said = "queries/private/own.sql is saved for the team, but not sent yet. It goes with the \
                next sync.";
    let told = |cx: &mut TestAppContext| label_of(cx, s.win, "team-unsent-text");
    assert_eq!(told(cx).as_deref(), Some(said));
    assert_eq!(text(cx, &s), None);
    assert!(!present(cx, s.win, "team-held-back-share"));
    let keep = label_of(cx, s.win, "team-held-back-keep");
    assert_eq!(keep.as_deref(), Some("Keep it here"));
    // With a new question beside it, one button keeps both here.
    write(&fx.ws, "queries/private/late.sql", "mine\n");
    touch(cx, &s);
    wait_view(cx, &s, "both", |v| v.held_back.is_some());
    assert_eq!(told(cx).as_deref(), Some(said));
    assert!(text(cx, &s).unwrap().contains("late.sql"));
    let keep = label_of(cx, s.win, "team-held-back-keep");
    assert_eq!(keep.as_deref(), Some("Keep them here"));
    click_id(cx, s.win, "team-held-back-keep");
    wait_view(cx, &s, "kept", |v| {
        v.unsent.is_none() && v.kept_here.is_some()
    });
    let kept = "Kept here. New files in queries/private/ stay here too.";
    assert_eq!(text(cx, &s).as_deref(), Some(kept));
    std::fs::rename(&away, &there).unwrap();
    touch(cx, &s);
    wait_view(cx, &s, "synced", |v| {
        v.state == SyncState::Synced && !v.waiting
    });
    for path in [OWN, "queries/private/late.sql"] {
        assert_eq!(fx.origin_show(path), None, "{path}");
    }
}

#[gpui_kit::test]
fn a_yes_counts_only_for_the_files_that_were_listed(cx: &mut TestAppContext) {
    let (fx, s, _) = asked(cx, 1);
    let one = label_of(cx, s.win, "team-held-back-share");
    assert_eq!(one.as_deref(), Some("Share it"));
    let one = label_of(cx, s.win, "team-held-back-keep");
    assert_eq!(one.as_deref(), Some("Keep it here"));
    click_id(cx, s.win, "team-held-back-share");
    write(&fx.ws, "queries/private/late.sql", "mine\n");
    click_id(cx, s.win, "team-share-confirm");
    wait_view(cx, &s, "the new question", |v| {
        let held = v.held_back.as_ref().map(|held| held.paths().len());
        v.state == SyncState::Synced && held == Some(2)
    });
    assert_eq!(fx.origin_show(OWN), None);
    assert!(text(cx, &s).unwrap().starts_with("2 files stay"));
}

#[gpui_kit::test]
fn one_row_that_stays_put_above_the_notes_and_gives_way_to_the_other_question(
    cx: &mut TestAppContext,
) {
    let (fx, s, _) = asked(cx, 1);
    write(&fx.ws, ".gitignore", "*.db\n*.js\n");
    write(&fx.ws, "queries/new.js", "x\n");
    touch(cx, &s);
    let view = wait_view(cx, &s, "a note as well", |v| {
        v.state == SyncState::Synced && !v.waiting && !v.left_out.is_empty()
    });
    assert_eq!(view.left_out.len(), 1);
    assert_eq!(view.left_out[0].paths, ["queries/new.js"], "one row a file");
    let (row, notes) = (
        bounds(cx, s.win, "team-held-back"),
        bounds(cx, s.win, "team-left-out"),
    );
    assert!(row.bottom() <= notes.top(), "{row:?} {notes:?}");
    for state in [
        SyncState::Committing,
        SyncState::Pulling,
        SyncState::Pushing,
        SyncState::Busy,
        SyncState::Offline,
    ] {
        let running = TeamView {
            state,
            ..view.clone()
        };
        show(cx, &s, running);
        assert_eq!(bounds(cx, s.win, "team-held-back"), row);
        assert_eq!(bounds(cx, s.win, "team-left-out"), notes);
    }
    std::fs::remove_file(fx.ws.join("dbento.toml")).unwrap();
    touch(cx, &s);
    wait_view(cx, &s, "the other question", |v| {
        matches!(v.state, SyncState::Unconfirmed(_))
    });
    assert!(!present(cx, s.win, "team-held-back"));
}

#[gpui_kit::test]
fn the_row_is_centred_and_leaves_the_window_its_room(cx: &mut TestAppContext) {
    let (_fx, s, _) = asked(cx, 3);
    for width in [1280., 560.] {
        let texts = ["team-held-back-text".into()];
        let buttons = ["team-held-back-keep".into(), "team-held-back-share".into()];
        let row = "team-held-back";
        let height = centred_banner(cx, s.win, width, row, &texts, &buttons);
        assert!((32. ..=128.).contains(&height), "{height} at {width}");
    }
}
