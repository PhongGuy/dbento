//! Renaming a connection moves its saved queries, and what a rule keeps on this machine stays here
//! under the new name.
use dbento_app::connection_dialog::Field;
use dbento_app::explorer::connection_id;
use dbento_core::SyncState;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};

use crate::connection_rename::{edit_form, set};
use crate::support::team::{TeamFx, TeamStarted, team_fx, team_started, touch, wait_view, write};
use crate::support::{click_id, label_of, present, wait_real};

const OWN: &str = "queries/next/private/own.sql";
const NOTE: &str = ".git/dbento-private";

/// The app on a synced folder where a rule hides a query of the connection `lite`.
fn hidden(cx: &mut TestAppContext) -> (TeamFx, TeamStarted) {
    let fx = team_fx("write");
    fx.local_commit(".gitignore", "queries/lite/private/\n*.db\n");
    write(&fx.ws, "queries/lite/all.sql", "all\n");
    write(&fx.ws, "queries/lite/private/own.sql", "my own\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "synced", |v| {
        v.state == SyncState::Synced && !v.waiting
    });
    (fx, s)
}

fn by_form(cx: &mut TestAppContext, s: &TeamStarted) {
    let form = edit_form(cx, s.win, &s.shell, "lite");
    set(cx, s.win, &form, Field::Name, "next");
    click_id(cx, s.win, "conn-save");
}

fn by_menu(cx: &mut TestAppContext, s: &TeamStarted) {
    by_menu_from(cx, s, ("lite", "next"));
}

fn by_menu_from(
    cx: &mut TestAppContext,
    s: &TeamStarted,
    (old, new): (&'static str, &'static str),
) {
    cx.update_window(s.win, |_, w, cx| w.right_click(connection_id(old), cx))
        .unwrap();
    cx.run_until_parked();
    click_id(cx, s.win, "menu-rename");
    wait_real(cx, "the name dialog", |cx| present(cx, s.win, "save-name"));
    cx.update_window(s.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input(new, cx);
    })
    .unwrap();
    click_id(cx, s.win, "save-ok");
}

/// The team gets the rename and the other query, and never the private one.
#[track_caller]
fn only_the_rest_is_sent(cx: &mut TestAppContext, fx: &TeamFx, s: &TeamStarted) {
    wait_real(cx, "the moved folder", |_| fx.ws.join(OWN).exists());
    touch(cx, s);
    wait_real(cx, "the rename at the team", |_| {
        fx.origin_show("queries/next/all.sql").is_some()
    });
    wait_view(cx, s, "synced", |v| {
        v.state == SyncState::Synced && !v.waiting
    });
    assert_eq!(fx.origin_show(OWN), None, "it was sent");
    let note = std::fs::read_to_string(fx.ws.join(NOTE)).unwrap();
    assert!(note.contains("? queries/next/private/"), "{note:?}");
}

#[gpui_kit::test]
fn the_form_s_rename_keeps_a_private_query_here(cx: &mut TestAppContext) {
    let (fx, s) = hidden(cx);
    by_form(cx, &s);
    only_the_rest_is_sent(cx, &fx, &s);
}

#[gpui_kit::test]
fn the_menu_s_rename_keeps_a_private_query_here(cx: &mut TestAppContext) {
    let (fx, s) = hidden(cx);
    by_menu(cx, &s);
    only_the_rest_is_sent(cx, &fx, &s);
}

/// A rename where the note cannot be written changes nothing and says so in `says`.
#[track_caller]
fn refused(
    cx: &mut TestAppContext,
    fx: &TeamFx,
    s: &TeamStarted,
    rename: fn(&mut TestAppContext, &TeamStarted),
    says: &'static str,
) {
    let before = std::fs::read_to_string(fx.ws.join("dbento.toml")).unwrap();
    // A folder stands where the note is written first.
    let blocked = fx.ws.join(".git/dbento-private.tmp");
    std::fs::create_dir(&blocked).unwrap();
    rename(cx, s);
    wait_real(cx, "the refusal", |cx| present(cx, s.win, says));
    let said = label_of(cx, s.win, says).unwrap();
    assert!(
        said.contains("Nothing was renamed") && said.contains("then rename again: "),
        "{said}"
    );
    let after = std::fs::read_to_string(fx.ws.join("dbento.toml")).unwrap();
    assert_eq!(after, before, "dbento.toml");
    let there = |rel: &str| fx.ws.join(rel).exists();
    assert!(there("queries/lite/private/own.sql"), "the query is gone");
    assert!(!there("queries/next"), "the folder has moved");
    std::fs::remove_dir(&blocked).unwrap();
}

#[gpui_kit::test]
fn a_form_rename_without_the_note_changes_nothing(cx: &mut TestAppContext) {
    let (fx, s) = hidden(cx);
    refused(cx, &fx, &s, by_form, "conn-error");
    // The form is still open, and its next save does it.
    click_id(cx, s.win, "conn-save");
    only_the_rest_is_sent(cx, &fx, &s);
}

#[gpui_kit::test]
fn a_menu_rename_without_the_note_changes_nothing(cx: &mut TestAppContext) {
    let (fx, s) = hidden(cx);
    refused(cx, &fx, &s, by_menu, "confirm-detail");
    click_id(cx, s.win, "save-error-ok");
    by_menu(cx, &s);
    only_the_rest_is_sent(cx, &fx, &s);
}

/// The app on a synced folder where the team still has a query under the name that one of `lite` would
/// get, as another connection has left it.
fn in_the_place(cx: &mut TestAppContext) -> (TeamFx, TeamStarted) {
    let (fx, s) = hidden(cx);
    fx.local_commit(OWN, "the team's\n");
    std::fs::remove_dir_all(fx.ws.join("queries/next")).unwrap();
    (fx, s)
}

/// The refusal in `says` tells what to do, and nothing has changed.
#[track_caller]
fn refused_for_the_team_s(
    cx: &mut TestAppContext,
    rename: fn(&mut TestAppContext, &TeamStarted),
    says: &'static str,
) {
    let (fx, s) = in_the_place(cx);
    let before = std::fs::read(fx.ws.join("dbento.toml")).unwrap();
    let note = std::fs::read(fx.ws.join(NOTE)).unwrap();
    rename(cx, &s);
    wait_real(cx, "the refusal", |cx| present(cx, s.win, says));
    assert_eq!(
        label_of(cx, s.win, says).as_deref(),
        Some(
            "Nothing was renamed. The team still has queries/next/private/own.sql, and something \
             from queries/lite/ would take its place. Sync and answer what it asks, then rename again, or \
             choose another name."
        ),
        "the refusal"
    );
    let now = |rel: &str| std::fs::read(fx.ws.join(rel)).unwrap();
    assert!(now("dbento.toml") == before, "dbento.toml has changed");
    assert!(now(NOTE) == note, "the note has changed");
    let there = |rel: &str| fx.ws.join(rel).exists();
    assert!(there("queries/lite/private/own.sql"), "the query is gone");
    assert!(!there("queries/next"), "the folder has moved");
}

#[gpui_kit::test]
fn a_form_rename_onto_a_team_s_query_is_refused(cx: &mut TestAppContext) {
    refused_for_the_team_s(cx, by_form, "conn-error");
}

#[gpui_kit::test]
fn a_menu_rename_onto_a_team_s_query_is_refused(cx: &mut TestAppContext) {
    refused_for_the_team_s(cx, by_menu, "confirm-detail");
}

/// With a reader, as no sync of theirs settles the old name meanwhile.
#[gpui_kit::test]
fn a_rename_back_that_takes_too_long_to_check_says_what_helps(cx: &mut TestAppContext) {
    let (old, new) = ("queries/lite/all.sql", "queries/next/all.sql");
    let fx = team_fx("read");
    fx.teammate(old, "all\n");
    let s = team_started(cx, &fx);
    wait_real(cx, "the team's query", |_| fx.ws.join(old).exists());
    wait_view(cx, &s, "a rest", |v| v.state == SyncState::ReadOnly);
    by_menu(cx, &s);
    wait_real(cx, "the moved folder", |_| fx.ws.join(new).exists());
    write(&fx.ws, new, "edited\n");
    write(
        &fx.ws,
        ".git/info/attributes",
        "queries/lite/* filter=slow\n",
    );
    let slow = ["config", "filter.slow.clean", "sleep 5; cat"];
    fx.origin.git(&fx.ws, &slow);
    wait_view(cx, &s, "a rest", |v| v.state == SyncState::ReadOnly);
    by_menu_from(cx, &s, ("next", "lite"));
    wait_real(cx, "the refusal", |cx| present(cx, s.win, "confirm-detail"));
    assert_eq!(
        label_of(cx, s.win, "confirm-detail").as_deref(),
        Some(
            "Nothing was renamed. The check whether queries/next/ still has what the team has in \
             queries/lite/ took too long. You can only read the team's files, so a sync may not \
             settle this. Choose another name."
        )
    );
    assert!(fx.ws.join(new).exists() && !fx.ws.join("queries/lite").exists());
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_move_by_hand_after_a_failed_one_sends_nothing_private(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (fx, s) = hidden(cx);
    let mode = |m| std::fs::Permissions::from_mode(m);
    let queries = fx.ws.join("queries");
    std::fs::set_permissions(&queries, mode(0o555)).unwrap();
    by_form(cx, &s);
    let detail = label_of(cx, s.win, "confirm-detail");
    std::fs::set_permissions(&queries, mode(0o755)).unwrap();
    let says = "Move queries/lite to queries/next by hand.";
    assert_eq!(detail.as_deref(), Some(says));
    std::fs::rename(queries.join("lite"), queries.join("next")).unwrap();
    only_the_rest_is_sent(cx, &fx, &s);
}
