//! The conflict banner: the server's side is on disk, mine is saved. Every version has a row
//! under every state; Use theirs, Keep both, Keep mine and Compare each settle that one.
use std::path::{Path, PathBuf};

use dbento_app::explorer::part_id;
use dbento_app::team::TeamView;
use dbento_app::team_view::{CONFLICTS_HEIGHT, commands_to_copy, conflict_key, conflict_text};
use dbento_app::workspace_reload::{disk_diff, labelled_diff};
use dbento_core::{ConflictKind, OpenConflict, SyncState, parse_refusal};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext};

#[cfg(unix)]
use crate::file_locks::{FULL, Locked, fill_the_table, in_a_child, is_child};
use crate::support::team::{
    TeamFx, TeamStarted, show, team_fx, team_started, touch, view_of, wait_view, write,
};
use crate::support::{centred_banner, click_id, label_of, present, wait_real};

const A: &str = "queries/a.sql";
const REFUSAL: &str =
    "remote: potluck-reject secret_value refs/heads/main queries/a.sql password\n";

pub(crate) fn conflicted(cx: &mut TestAppContext) -> (TeamFx, TeamStarted) {
    let fx = team_fx("write");
    fx.local_commit(A, "select 2;\n");
    fx.teammate(A, "select 3;\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| {
        !v.conflicts.is_empty() && v.state == SyncState::Synced
    });
    (fx, s)
}

fn conflicts(cx: &mut TestAppContext, s: &TeamStarted) -> Vec<OpenConflict> {
    view_of(cx, s).map_or_else(Vec::new, |v| v.conflicts)
}

/// The id of `part` of the row of the `at`th conflict.
pub(crate) fn id(
    cx: &mut TestAppContext,
    s: &TeamStarted,
    part: &'static str,
    at: usize,
) -> ElementId {
    part_id(part, &conflict_key(&conflicts(cx, s)[at]))
}

/// The label of `part` of the row of the `at`th conflict.
fn label(
    cx: &mut TestAppContext,
    s: &TeamStarted,
    part: &'static str,
    at: usize,
) -> Option<String> {
    let id = id(cx, s, part, at);
    label_of(cx, s.win, id)
}

fn click(cx: &mut TestAppContext, s: &TeamStarted, part: &'static str, at: usize) {
    let id = id(cx, s, part, at);
    click_id(cx, s.win, id);
}

/// A conflict on `A` whose file has the text `newer` by now, saved and synced.
pub(crate) fn changed_since(cx: &mut TestAppContext, newer: &str) -> (TeamFx, TeamStarted) {
    let (fx, s) = conflicted(cx);
    write(&fx.ws, A, newer);
    touch(cx, &s);
    wait_view(cx, &s, "a changed row", |v| {
        v.state == SyncState::Synced && v.conflicts.iter().any(|c| c.changed)
    });
    (fx, s)
}

fn compare_opens(cx: &mut TestAppContext, s: &TeamStarted) {
    wait_real(cx, "the compare dialog", |cx| {
        present(cx, s.win, "confirm-dialog")
    });
}

pub(crate) fn on_disk(fx: &TeamFx, rel: &str) -> Option<String> {
    std::fs::read_to_string(fx.ws.join(rel)).ok()
}

#[test]
fn each_kind_says_where_each_side_went() {
    assert_eq!(
        conflict_text(A, ConflictKind::BothChanged),
        "queries/a.sql changed here and on the server. The server's version is open; yours is saved."
    );
    assert_eq!(
        conflict_text(A, ConflictKind::DeletedLocally),
        "queries/a.sql was deleted here and changed on the server. The server's version is back."
    );
    assert_eq!(
        conflict_text(A, ConflictKind::DeletedRemotely),
        "queries/a.sql was deleted on the server and changed here. Yours is saved."
    );
}

#[test]
fn the_labelled_diff_names_both_sides_and_disk_diff_keeps_its_headers() {
    let d = labelled_diff("server", "select 3;\n", "mine", "select 2;\n");
    assert!(d.contains("--- server") && d.contains("+++ mine"), "{d}");
    assert!(d.contains("-select 3;") && d.contains("+select 2;"), "{d}");
    let old = disk_diff("a\n", "b\n");
    assert!(
        old.contains("--- disk") && old.contains("+++ this tab"),
        "{old}"
    );
}

#[gpui_kit::test]
fn a_conflict_shows_its_banner_with_the_server_side_on_disk(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    assert_eq!(
        std::fs::read_to_string(fx.ws.join(A)).unwrap(),
        "select 3;\n"
    );
    assert_eq!(
        label(cx, &s, "team-conflict-text", 0).as_deref(),
        Some(conflict_text(A, ConflictKind::BothChanged).as_str())
    );
    for (part, says) in [
        ("team-conflict-reload", "Use theirs"),
        ("team-conflict-compare", "Compare"),
        ("team-conflict-both", "Keep both"),
        ("team-conflict-keep", "Keep mine"),
    ] {
        assert_eq!(label(cx, &s, part, 0).as_deref(), Some(says), "{part}");
    }
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Conflict in 1 file")
    );
    let copy = s
        .shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).saved_copy(A));
    assert_eq!(copy.as_deref(), Some("select 2;\n"));
}

#[gpui_kit::test]
fn keep_mine_pushes_my_side_and_clears_the_banner(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    let row = id(cx, &s, "team-conflict", 0);
    click(cx, &s, "team-conflict-keep", 0);
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    // Settling reports Synced at once; the push of my side follows in the next cycle.
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 2;\n")
    });
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 2;\n"));
    assert!(!present(cx, s.win, row));
}

#[gpui_kit::test]
fn use_theirs_keeps_the_server_side_and_drops_my_copy(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    let row = id(cx, &s, "team-conflict", 0);
    click(cx, &s, "team-conflict-reload", 0);
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    assert_eq!(
        std::fs::read_to_string(fx.ws.join(A)).unwrap(),
        "select 3;\n"
    );
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 3;\n"));
    let copy = s
        .shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).saved_copy(A));
    assert_eq!(copy, None);
    assert!(!present(cx, s.win, row));
}

#[gpui_kit::test]
fn every_version_of_a_file_has_its_own_row_and_is_settled_alone(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    let first = conflicts(cx, &s);
    fx.local_commit(A, "select 4;\n");
    fx.teammate(A, "select 5;\n");
    s.shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
    wait_view(cx, &s, "two versions", |v| {
        v.state == SyncState::Synced && v.conflicts.len() == 2
    });
    let copies: Vec<String> = conflicts(cx, &s)
        .iter()
        .map(|c| std::fs::read_to_string(c.copy.as_ref().unwrap()).unwrap())
        .collect();
    assert_eq!(copies, ["select 4;\n", "select 2;\n"], "newest first");
    let says = |cx: &mut TestAppContext, at| label(cx, &s, "team-conflict-text", at).unwrap();
    assert_eq!(
        says(cx, 0),
        "queries/a.sql changed here and on the server. The server's version is open; yours is \
         saved (your saved version 1 of 2)."
    );
    // The team's newer text came after this one.
    assert_eq!(
        says(cx, 1),
        "queries/a.sql changed again after this conflict. The newer text is in the folder; your \
         earlier version is saved (your saved version 2 of 2)."
    );
    let keys: Vec<String> = conflicts(cx, &s).iter().map(conflict_key).collect();
    assert_eq!(
        keys[1],
        conflict_key(&first[0]),
        "a row that stays has its id"
    );
    assert_ne!(keys[0], keys[1]);
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Conflict in 1 file")
    );
    click(cx, &s, "team-conflict-reload", 1);
    wait_view(cx, &s, "one version", |v| {
        v.state == SyncState::Synced && v.conflicts.len() == 1
    });
    assert_eq!(conflict_key(&conflicts(cx, &s)[0]), keys[0]);
    click(cx, &s, "team-conflict-keep", 0);
    wait_real(cx, "my newer side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 4;\n")
    });
}

#[gpui_kit::test]
fn the_rows_stay_whatever_the_sync_does_next(cx: &mut TestAppContext) {
    let (_fx, s) = conflicted(cx);
    let open = conflicts(cx, &s);
    let row = id(cx, &s, "team-conflict", 0);
    for state in [
        SyncState::Pulling,
        SyncState::Pushing,
        SyncState::Offline,
        SyncState::Busy,
        SyncState::SignedOut,
        SyncState::GitMissing,
        SyncState::Failed("boom".into()),
        SyncState::Refused(parse_refusal(REFUSAL).unwrap()),
        SyncState::BackBlocked { paths: vec![] },
    ] {
        let view = TeamView {
            conflicts: open.clone(),
            ..TeamView::new(state.clone())
        };
        show(cx, &s, view);
        assert!(present(cx, s.win, row.clone()), "{state:?}");
    }
}

#[gpui_kit::test]
fn keep_mine_over_a_newer_text_shows_it_first(cx: &mut TestAppContext) {
    let (fx, s) = changed_since(cx, "newer\n");
    assert_eq!(
        label(cx, &s, "team-conflict-text", 0).as_deref(),
        Some(
            "queries/a.sql changed again after this conflict. The newer text is in the folder; \
             your earlier version is saved."
        )
    );
    assert_eq!(
        label(cx, &s, "team-conflict-reload", 0).as_deref(),
        Some("Delete saved version")
    );
    click(cx, &s, "team-conflict-keep", 0);
    compare_opens(cx, &s);
    assert_eq!(on_disk(&fx, A).as_deref(), Some("newer\n"), "only asked");
    assert_eq!(
        label_of(cx, s.win, "team-compare-theirs").as_deref(),
        Some("Delete saved version")
    );
    click_id(cx, s.win, "team-compare-keep");
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 2;\n")
    });
}

#[gpui_kit::test]
fn a_text_that_was_not_shown_is_not_replaced(cx: &mut TestAppContext) {
    let (fx, s) = changed_since(cx, "newer\n");
    click(cx, &s, "team-conflict-compare", 0);
    compare_opens(cx, &s);
    write(&fx.ws, A, "newest\n");
    click_id(cx, s.win, "team-compare-keep");
    wait_view(cx, &s, "the reason", |v| {
        v.conflicts.iter().any(|c| c.why.is_some())
    });
    assert_eq!(on_disk(&fx, A).as_deref(), Some("newest\n"));
    assert_eq!(
        label(cx, &s, "team-conflict-why", 0).as_deref(),
        Some("queries/a.sql changed again after this conflict. Nothing was replaced.")
    );
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Conflict in 1 file")
    );
}

#[gpui_kit::test]
fn a_file_that_is_no_text_is_never_shown_as_empty(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    std::fs::write(fx.ws.join(A), [0xff, 0xfe, 0]).unwrap();
    let conflict = conflicts(cx, &s).remove(0);
    let there = s.shell.read_with(cx, |sh, cx| {
        sh.team().unwrap().read(cx).server_side(&conflict)
    });
    assert_eq!(there.unwrap().0, "(this version cannot be shown as text)\n");
}

#[gpui_kit::test]
fn keep_both_saves_mine_beside_the_teams_and_syncs_it(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    click(cx, &s, "team-conflict-both", 0);
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show("queries/a_mine.sql").as_deref() == Some("select 2;\n")
    });
    assert_eq!(on_disk(&fx, A).as_deref(), Some("select 3;\n"));
}

#[gpui_kit::test]
fn compare_offers_to_keep_both_once_both_were_seen(cx: &mut TestAppContext) {
    let (fx, s) = changed_since(cx, "newer\n");
    click(cx, &s, "team-conflict-keep", 0);
    compare_opens(cx, &s);
    assert_eq!(
        label_of(cx, s.win, "team-compare-both").as_deref(),
        Some("Keep both")
    );
    click_id(cx, s.win, "team-compare-both");
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show("queries/a_mine.sql").as_deref() == Some("select 2;\n")
    });
    assert_eq!(on_disk(&fx, A).as_deref(), Some("newer\n"));
}

#[gpui_kit::test]
fn a_file_there_can_be_only_one_of_has_no_keep_both(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    fx.local_commit(".gitignore", "mine\n");
    fx.teammate(".gitignore", "theirs\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| !v.conflicts.is_empty());
    assert!(label(cx, &s, "team-conflict-keep", 0).is_some());
    assert_eq!(label(cx, &s, "team-conflict-both", 0), None);
    click(cx, &s, "team-conflict-compare", 0);
    compare_opens(cx, &s);
    assert!(!present(cx, s.win, "team-compare-both"));
    click_id(cx, s.win, "team-compare-keep");
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(".gitignore").as_deref() == Some("mine\n")
    });
}

/// Sees that the row of the only conflict tells where `copy` is, copies that path and compares.
fn tells_where(cx: &mut TestAppContext, s: &TeamStarted, copy: &Path) {
    let path = copy.display().to_string();
    assert_eq!(
        label(cx, s, "team-conflict-copy", 0),
        Some(format!("Your version: {path}")),
        "the row names the copy"
    );
    assert_eq!(
        label(cx, s, "team-conflict-copy-path", 0).as_deref(),
        Some("Copy path"),
        "the button beside it"
    );
    click(cx, s, "team-conflict-copy-path", 0);
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied.as_deref(), Some(path.as_str()), "the whole path");
    click(cx, s, "team-conflict-compare", 0);
    compare_opens(cx, s);
}

#[gpui_kit::test]
fn the_row_tells_where_my_version_is(cx: &mut TestAppContext) {
    let (_fx, s) = conflicted(cx);
    let copy = conflicts(cx, &s)[0].copy.clone().unwrap();
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), "select 2;\n");
    tells_where(cx, &s, &copy);
}

/// Where a released version kept the copy of `A`.
fn released_copy(fx: &TeamFx) -> PathBuf {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(fx.ws.as_os_str().as_encoded_bytes());
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    fx.paths.team_conflicts.join(name).join(A)
}

#[gpui_kit::test]
fn the_row_of_a_copy_a_released_version_kept_tells_where_it_is(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let copy = released_copy(&fx);
    write(copy.parent().unwrap(), "a.sql", "released\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "the copy", |v| {
        v.state == SyncState::Synced && !v.conflicts.is_empty()
    });
    tells_where(cx, &s, &copy);
    // Nobody knows which text it was up against, so only an answer to the compare replaces it.
    click_id(cx, s.win, "team-compare-keep");
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("released\n")
    });
}

#[gpui_kit::test]
fn a_saved_delete_has_no_copy_to_open(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    fx.origin.git(&fx.ws, &["rm", "-q", A]);
    fx.origin.git(&fx.ws, &["commit", "-q", "-m", "gone"]);
    fx.teammate(A, "select 3;\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| {
        !v.conflicts.is_empty() && v.state == SyncState::Synced
    });
    assert_eq!(
        label(cx, &s, "team-conflict-text", 0).as_deref(),
        Some(conflict_text(A, ConflictKind::DeletedLocally).as_str())
    );
    assert_eq!(label(cx, &s, "team-conflict-copy", 0), None);
    assert_eq!(label(cx, &s, "team-conflict-both", 0), None);
    write(&fx.ws, A, "newer\n");
    touch(cx, &s);
    wait_view(cx, &s, "a changed row", |v| {
        v.state == SyncState::Synced && v.conflicts.iter().any(|c| c.changed)
    });
    assert_eq!(
        label(cx, &s, "team-conflict-text", 0).as_deref(),
        Some(
            "queries/a.sql changed again after this conflict. The newer text is in the folder; \
             you deleted it before."
        )
    );
    assert_eq!(
        label(cx, &s, "team-conflict-reload", 0).as_deref(),
        Some("Keep the file")
    );
    click(cx, &s, "team-conflict-keep", 0);
    compare_opens(cx, &s);
    assert!(!present(cx, s.win, "team-compare-both"));
    click_id(cx, s.win, "team-compare-keep");
    wait_real(cx, "the delete on the origin", |_| {
        fx.origin_show(A).is_none()
    });
}

#[gpui_kit::test]
fn many_rows_scroll_and_leave_the_window_its_room(cx: &mut TestAppContext) {
    let (_fx, s) = conflicted(cx);
    let one = conflicts(cx, &s).remove(0);
    let many = (0..40).map(|n| {
        let mut c = one.clone();
        c.path = format!("queries/{n}.sql");
        c
    });
    let view = TeamView {
        conflicts: many.collect(),
        ..TeamView::new(SyncState::Synced)
    };
    show(cx, &s, view);
    let height = cx
        .update_window(s.win, |_, w, cx| {
            w.render_frame(cx);
            f32::from(w.find("team-conflicts").bounds().size.height)
        })
        .unwrap();
    assert!((height - CONFLICTS_HEIGHT).abs() <= 1., "{height}");
}

#[gpui_kit::test]
fn a_long_error_in_a_row_scrolls_beside_its_buttons(cx: &mut TestAppContext) {
    let (_fx, s) = conflicted(cx);
    let mut one = conflicts(cx, &s).remove(0);
    one.why = Some((0..60).map(|n| format!("line {n}\n\n")).collect());
    let view = TeamView {
        conflicts: vec![one],
        ..TeamView::new(SyncState::Synced)
    };
    show(cx, &s, view);
    let row = id(cx, &s, "team-conflict", 0);
    let texts = ["team-conflict-text", "team-conflict-reason"].map(|part| id(cx, &s, part, 0));
    let buttons = ["team-conflict-keep", "team-conflict-reload"].map(|part| id(cx, &s, part, 0));
    for width in [1280., 560.] {
        let height = centred_banner(cx, s.win, width, row.clone(), &texts, &buttons);
        assert!((120. ..200.).contains(&height), "{height} at {width}");
    }
    let whole = id(cx, &s, "team-conflict-why", 0);
    let height = f32::from(crate::scroll_layout::bounds(cx, s.win, whole).size.height);
    assert!(
        (height / 18.5 - 60.).abs() < 0.5,
        "{height}: 60 lines, none empty"
    );
}

#[gpui_kit::test]
fn compare_shows_both_sides_and_its_keep_mine_settles(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    click(cx, &s, "team-conflict-compare", 0);
    compare_opens(cx, &s);
    for id in [
        "team-compare-cancel",
        "team-compare-theirs",
        "team-compare-keep",
    ] {
        assert!(present(cx, s.win, id), "{id}");
    }
    click_id(cx, s.win, "team-compare-keep");
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
    // Settling reports Synced at once; the push of my side follows in the next cycle.
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 2;\n")
    });
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 2;\n"));
}

#[gpui_kit::test]
fn compare_says_when_nothing_is_there(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    std::fs::remove_file(fx.ws.join(A)).unwrap();
    click(cx, &s, "team-conflict-compare", 0);
    compare_opens(cx, &s);
    assert_eq!(
        label_of(cx, s.win, "confirm-detail").as_deref(),
        Some("Nothing is there now. The lines are those of your version (+).")
    );
}

#[gpui_kit::test]
fn a_saved_conflict_that_cannot_be_read_is_a_failure_beside_the_rows(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    fx.local_commit(A, "select 2;\n");
    fx.teammate(A, "select 3;\n");
    std::fs::create_dir_all(fx.ws.join(".git/dbento-conflicts/7")).unwrap();
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "a failure and a row", |v| {
        v.failed.is_some() && !v.conflicts.is_empty()
    });
    let row = id(cx, &s, "team-conflict", 0);
    assert!(present(cx, s.win, row));
    let says = label_of(cx, s.win, "team-failure-text").unwrap();
    assert!(
        says.starts_with("Sync failed: the saved conflict in ")
            && says.contains("move that folder away"),
        "{says}"
    );
}

#[cfg(unix)]
#[gpui_kit::test]
fn comparing_a_path_that_is_a_database_in_use_keeps_its_lock(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    std::fs::remove_file(fx.ws.join(A)).unwrap();
    let db = Locked::at(&fx.ws.join(A));
    click(cx, &s, "team-conflict-compare", 0);
    compare_opens(cx, &s);
    db.keeps_others_out();
}

#[cfg(unix)]
#[test]
fn compare_says_what_to_do_when_too_many_databases_are_in_use() {
    let name = "team_conflict::child_compares_at_the_cap";
    in_a_child(name, std::path::Path::new("at the cap"));
}

#[cfg(unix)]
#[gpui_kit::test]
fn child_compares_at_the_cap(cx: &mut TestAppContext) {
    if !is_child() {
        return;
    }
    let (fx, s) = conflicted(cx);
    let _hold = fill_the_table(&fx.root);
    click(cx, &s, "team-conflict-compare", 0);
    assert_eq!(
        label_of(cx, s.win, "notice"),
        Some(format!("{A} cannot be read: {FULL}"))
    );
    assert!(!present(cx, s.win, "confirm-dialog"), "no empty side shown");
}

// Opens `A` as the palette opens a saved query and returns the tab's text.
fn open_a(cx: &mut TestAppContext, s: &TeamStarted) -> String {
    let ws = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().cloned().unwrap());
    let q = ws
        .saved_queries()
        .unwrap()
        .queries
        .into_iter()
        .find(|q| q.path() == std::path::Path::new(A))
        .unwrap();
    let shell = s.shell.clone();
    cx.update_window(s.win, |_, w, cx| {
        shell.update(cx, |sh, cx| sh.open_saved(&q, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    s.shell
        .read_with(cx, |sh, cx| sh.tab().unwrap().read(cx).sql(cx))
}

#[gpui_kit::test]
fn keep_mine_rereads_an_open_tab_of_the_file(cx: &mut TestAppContext) {
    // Tests never start the watcher, so only the app's own reread can update the tab.
    let (_fx, s) = conflicted(cx);
    assert_eq!(open_a(cx, &s), "select 3;\n");
    click(cx, &s, "team-conflict-keep", 0);
    wait_real(cx, "the tab to show my side", |cx| {
        s.shell
            .read_with(cx, |sh, cx| sh.tab().unwrap().read(cx).sql(cx))
            == "select 2;\n"
    });
}

#[gpui_kit::test]
fn leaving_the_conflict_list_rereads_without_waking_the_sync(cx: &mut TestAppContext) {
    // The reread that an emptied list causes must not reach the driver, or its next cycle
    // would report over the held state.
    let (_fx, s) = conflicted(cx);
    let refused = TeamView::new(SyncState::Refused(parse_refusal(REFUSAL).unwrap()));
    show(cx, &s, refused.clone());
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while std::time::Instant::now() < until {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(view_of(cx, &s), Some(refused), "the sync was woken");
}

#[gpui_kit::test]
fn the_banner_is_centred_on_one_line_and_wrapped(cx: &mut TestAppContext) {
    let (_fx, s) = conflicted(cx);
    let mut view = view_of(cx, &s).unwrap();
    // A saved delete has no line for its copy.
    view.conflicts[0].copy = None;
    show(cx, &s, view.clone());
    let row = id(cx, &s, "team-conflict", 0);
    let texts = [id(cx, &s, "team-conflict-text", 0)];
    let buttons = [
        "team-conflict-reload",
        "team-conflict-compare",
        "team-conflict-keep",
    ]
    .map(|part| id(cx, &s, part, 0));
    let one = centred_banner(cx, s.win, 1280., row.clone(), &texts, &buttons);
    assert_eq!(one, 32., "one line");

    view.conflicts[0].copy = Some("/w/.git/dbento-conflicts/1/mine/queries/a.sql".into());
    view.conflicts[0].why = Some("another Dbento is syncing this workspace".into());
    show(cx, &s, view);
    let texts = [
        "team-conflict-text",
        "team-conflict-copy",
        "team-conflict-why",
    ]
    .map(|part| id(cx, &s, part, 0));
    let three = centred_banner(cx, s.win, 1280., row.clone(), &texts, &buttons);
    assert!(three > one, "a line for each: {three}");
    let narrow = centred_banner(cx, s.win, 560., row, &texts, &buttons);
    assert!(narrow > three, "it wraps: {narrow}");
}

#[gpui_kit::test]
fn a_submodule_both_sides_moved_has_the_commands_to_copy_and_got_it(cx: &mut TestAppContext) {
    // Git never looks up the commits of a repository that is not checked out.
    let ids = ["1", "2", "3"].map(|n| n.repeat(40));
    let fx = team_fx("write");
    let point = |repo: &Path, id: &str| {
        let entry = format!("160000,{id},lib");
        let add = ["update-index", "--add", "--cacheinfo", &entry];
        fx.origin.git(repo, &add);
        fx.origin.git(repo, &["commit", "-qm", "point"]);
    };
    let mate = fx.origin.clone_to("submodule-mate");
    point(&mate, &ids[0]);
    fx.origin.git(&mate, &["push", "-q", "origin", "main"]);
    fx.origin
        .git(&fx.ws, &["pull", "-q", "--ff-only", "origin", "main"]);
    point(&fx.ws, &ids[1]);
    point(&mate, &ids[2]);
    fx.origin.git(&mate, &["push", "-q", "origin", "main"]);
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| {
        !v.conflicts.is_empty() && v.state == SyncState::Synced
    });
    let want = format!(
        "lib is a git repository inside this one, and you and the team moved it to different \
         commits. The team's 3333333 is taken; yours was 2222222. To use yours, run git \
         update-index --cacheinfo \"160000,{},lib\", then git commit -m \"Move lib\" in the \
         workspace folder, sync, then press Got it. The commit also takes whatever else is staged.",
        ids[1]
    );
    let says = label(cx, &s, "team-conflict-text", 0);
    assert_eq!(says.as_deref(), Some(want.as_str()));
    let button = label(cx, &s, "team-conflict-reload", 0);
    assert_eq!(button.as_deref(), Some("Got it"));
    for part in [
        "team-conflict-compare",
        "team-conflict-both",
        "team-conflict-keep",
        "team-conflict-copy",
        "team-conflict-copy-path",
    ] {
        let id = id(cx, &s, part, 0);
        assert!(!present(cx, s.win, id), "{part}");
    }
    // They work wherever they are pasted, so they name the folder.
    let folder = dunce::simplified(&fx.ws).display().to_string();
    let commands = |id: &str, folder: &str| {
        format!(
            "git -C \"{folder}\" update-index --cacheinfo \"160000,{id},lib\"\n\
             git -C \"{folder}\" commit -m \"Move lib\""
        )
    };
    let copy = label(cx, &s, "team-conflict-copy-commands", 0);
    assert_eq!(copy.as_deref(), Some("Copy commands"));
    click(cx, &s, "team-conflict-copy-commands", 0);
    let copied = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(copied, Some(commands(&ids[1], &folder)));
    assert_eq!(conflicts(cx, &s).len(), 1, "copying settles nothing");
    let moved = conflicts(cx, &s)[0].submodule.clone().unwrap();
    let root = if cfg!(windows) { "C:\\" } else { "/" };
    let spaced = format!("{root}my team");
    assert_eq!(
        commands_to_copy(&moved, Path::new(&spaced)),
        Some(commands(&ids[1], &spaced))
    );
    // No quotes keep a shell from reading these, and one would mean another folder elsewhere.
    for folder in ["$(id)", "a\"b", "a`id`", "a%b", "it's", "a\nb"] {
        let folder = format!("{root}{folder}");
        assert_eq!(
            commands_to_copy(&moved, Path::new(&folder)),
            None,
            "{folder}"
        );
    }
    assert_eq!(
        commands_to_copy(&moved, Path::new("team")),
        None,
        "relative"
    );
    // The team moves it once more, and then puts a file there.
    point(&mate, &"4".repeat(40));
    fx.origin.git(&mate, &["push", "-q", "origin", "main"]);
    let retry = |cx: &mut TestAppContext| {
        s.shell
            .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
        wait_view(cx, &s, "a changed row", |v| {
            v.state == SyncState::Synced && v.conflicts.iter().any(|c| c.changed)
        });
    };
    retry(cx);
    let says = label(cx, &s, "team-conflict-text", 0).unwrap();
    assert!(
        says.contains("It is at 4444444 now, changed since this conflict"),
        "{says}"
    );
    fx.origin
        .git(&mate, &["update-index", "--force-remove", "lib"]);
    fx.origin.git(&mate, &["commit", "-qm", "gone"]);
    fx.origin.git(&mate, &["push", "-q", "origin", "main"]);
    s.shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
    wait_real(cx, "the row to tell that it is gone", |cx| {
        label(cx, &s, "team-conflict-text", 0).is_some_and(|t| t.contains("Nothing is there now"))
    });
    let says = label(cx, &s, "team-conflict-text", 0).unwrap();
    let copy = id(cx, &s, "team-conflict-copy-commands", 0);
    assert!(!present(cx, s.win, copy), "no command is left to copy");
    assert!(
        says.contains("git submodule add --force") && says.contains(&ids[1]),
        "{says}"
    );
    assert!(says.ends_with("then press Got it."), "{says}");
    std::fs::write(mate.join("lib"), "team\n").unwrap();
    fx.origin.git(&mate, &["add", "lib"]);
    fx.origin.git(&mate, &["commit", "-qm", "a file"]);
    fx.origin.git(&mate, &["push", "-q", "origin", "main"]);
    s.shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
    wait_real(cx, "the row to tell of the file", |cx| {
        label(cx, &s, "team-conflict-text", 0).is_some_and(|t| t.contains("A file is there now"))
    });
    let says = label(cx, &s, "team-conflict-text", 0).unwrap();
    assert!(
        says.contains("move what is there away and commit that, add the repository again"),
        "{says}"
    );
    click(cx, &s, "team-conflict-reload", 0);
    wait_view(cx, &s, "no conflict", |v| v.conflicts.is_empty());
}

#[gpui_kit::test]
fn a_file_of_the_team_where_i_removed_a_submodule_is_not_called_mine(cx: &mut TestAppContext) {
    let fx = team_fx("write");
    let git = |repo: &Path, args: &[&str]| drop(fx.origin.git(repo, args));
    let point = |repo: &Path, id: &str| {
        let entry = format!("160000,{},lib", id.repeat(40));
        git(repo, &["update-index", "--add", "--cacheinfo", &entry]);
        git(repo, &["commit", "-qm", "point"]);
    };
    let gone = |repo: &Path| {
        git(repo, &["update-index", "--force-remove", "lib"]);
        git(repo, &["commit", "-qm", "gone"]);
        let _ = std::fs::remove_dir(repo.join("lib"));
    };
    let mate = fx.origin.clone_to("submodule-mate");
    let push = ["push", "-q", "origin", "main"];
    point(&mate, "1");
    git(&mate, &push);
    git(&fx.ws, &["pull", "-q", "--ff-only", "origin", "main"]);
    gone(&fx.ws);
    point(&mate, "3");
    git(&mate, &push);
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| {
        !v.conflicts.is_empty() && v.state == SyncState::Synced
    });
    gone(&mate);
    std::fs::write(mate.join("lib"), "team\n").unwrap();
    git(&mate, &["add", "lib"]);
    git(&mate, &["commit", "-qm", "a file"]);
    git(&mate, &push);
    s.shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
    wait_view(cx, &s, "a changed row", |v| {
        v.state == SyncState::Synced && v.conflicts.iter().any(|c| c.changed)
    });
    let want = "lib is a git repository inside this one, and you removed it while the team moved \
                it. A file is there now, and the repository is removed as you had it. Press Got it.";
    let says = label(cx, &s, "team-conflict-text", 0);
    assert_eq!(says.as_deref(), Some(want));
}
