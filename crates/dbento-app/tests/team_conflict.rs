//! The conflict banner: the server's side is on disk, mine is saved; Reload, Keep mine and
//! Compare each settle the file.
use dbento_app::explorer::part_id;
use dbento_app::team::TeamView;
use dbento_app::team_view::{conflict_key, conflict_text};
use dbento_app::workspace_reload::{disk_diff, labelled_diff};
use dbento_core::{ConflictKind, OpenConflict, SyncState, parse_refusal};
use gpui_kit::{AppContext as _, TestAppContext};

#[cfg(unix)]
use crate::file_locks::{FULL, Locked, fill_the_table, in_a_child, is_child};
use crate::support::team::{TeamFx, TeamStarted, show, team_fx, team_started, view_of, wait_view};
use crate::support::{centred_banner, click_id, label_of, present, wait_real};

const A: &str = "queries/a.sql";
const REFUSAL: &str =
    "remote: potluck-reject secret_value refs/heads/main queries/a.sql password\n";

fn conflicted(cx: &mut TestAppContext) -> (TeamFx, TeamStarted) {
    let fx = team_fx("write");
    fx.local_commit(A, "select 2;\n");
    fx.teammate(A, "select 3;\n");
    let s = team_started(cx, &fx);
    wait_view(cx, &s, "conflicted", |v| {
        matches!(v.state, SyncState::Conflicted(_))
    });
    (fx, s)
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
        label_of(cx, s.win, part_id("team-conflict-text", A)).as_deref(),
        Some(conflict_text(A, ConflictKind::BothChanged).as_str())
    );
    for id in [
        "team-conflict-reload",
        "team-conflict-keep",
        "team-conflict-compare",
    ] {
        assert!(present(cx, s.win, part_id(id, A)), "{id}");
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
    click_id(cx, s.win, part_id("team-conflict-keep", A));
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    // Settling reports Synced at once; the push of my side follows in the next cycle.
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 2;\n")
    });
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 2;\n"));
    assert!(!present(cx, s.win, part_id("team-conflict", A)));
}

#[gpui_kit::test]
fn reload_keeps_the_server_side_and_drops_my_copy(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    click_id(cx, s.win, part_id("team-conflict-reload", A));
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    assert_eq!(
        std::fs::read_to_string(fx.ws.join(A)).unwrap(),
        "select 3;\n"
    );
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 3;\n"));
    let copy = s
        .shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).saved_copy(A));
    assert_eq!(copy, None);
    assert!(!present(cx, s.win, part_id("team-conflict", A)));
}

#[gpui_kit::test]
fn every_version_of_a_file_has_its_own_row_and_is_settled_alone(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    fx.local_commit(A, "select 4;\n");
    fx.teammate(A, "select 5;\n");
    s.shell
        .read_with(cx, |sh, cx| sh.team().unwrap().read(cx).retry());
    wait_view(
        cx,
        &s,
        "two versions",
        |v| matches!(&v.state, SyncState::Conflicted(open) if open.len() == 2),
    );
    let texts = |cx: &mut TestAppContext| -> Vec<(String, String)> {
        s.shell.read_with(cx, |sh, cx| {
            let team = sh.team().unwrap().read(cx);
            let open = team.conflicts();
            let row = |(at, c): (usize, &OpenConflict)| {
                let copy = std::fs::read_to_string(c.copy.as_ref().unwrap());
                (conflict_key(open, at), copy.unwrap())
            };
            open.iter().enumerate().map(row).collect()
        })
    };
    let rows = texts(cx);
    assert_eq!(rows[0], (A.to_owned(), "select 4;\n".to_owned()));
    assert_eq!(rows[1].1, "select 2;\n");
    assert_eq!(
        label_of(cx, s.win, "team-status").as_deref(),
        Some("Conflict in 1 file")
    );
    click_id(cx, s.win, part_id("team-conflict-reload", &rows[1].0));
    wait_view(
        cx,
        &s,
        "one version",
        |v| matches!(&v.state, SyncState::Conflicted(open) if open.len() == 1),
    );
    assert_eq!(texts(cx), rows[..1]);
    click_id(cx, s.win, part_id("team-conflict-keep", A));
    wait_real(cx, "my newer side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 4;\n")
    });
}

#[gpui_kit::test]
fn compare_shows_both_sides_and_its_keep_mine_settles(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    click_id(cx, s.win, part_id("team-conflict-compare", A));
    wait_real(cx, "the compare dialog", |cx| {
        present(cx, s.win, "confirm-dialog")
    });
    for id in [
        "team-compare-cancel",
        "team-compare-theirs",
        "team-compare-keep",
    ] {
        assert!(present(cx, s.win, id), "{id}");
    }
    click_id(cx, s.win, "team-compare-keep");
    wait_view(cx, &s, "synced", |v| v.state == SyncState::Synced);
    // Settling reports Synced at once; the push of my side follows in the next cycle.
    wait_real(cx, "my side on the origin", |_| {
        fx.origin_show(A).as_deref() == Some("select 2;\n")
    });
    assert_eq!(fx.origin_show(A).as_deref(), Some("select 2;\n"));
}

#[cfg(unix)]
#[gpui_kit::test]
fn comparing_a_path_that_is_a_database_in_use_keeps_its_lock(cx: &mut TestAppContext) {
    let (fx, s) = conflicted(cx);
    std::fs::remove_file(fx.ws.join(A)).unwrap();
    let db = Locked::at(&fx.ws.join(A));
    click_id(cx, s.win, part_id("team-conflict-compare", A));
    wait_real(cx, "the compare dialog", |cx| {
        present(cx, s.win, "confirm-dialog")
    });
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
    click_id(cx, s.win, part_id("team-conflict-compare", A));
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
    click_id(cx, s.win, part_id("team-conflict-keep", A));
    wait_real(cx, "the tab to show my side", |cx| {
        s.shell
            .read_with(cx, |sh, cx| sh.tab().unwrap().read(cx).sql(cx))
            == "select 2;\n"
    });
}

#[gpui_kit::test]
fn leaving_the_conflict_list_rereads_without_waking_the_sync(cx: &mut TestAppContext) {
    // A refusal shown over the conflict empties the list; the reread it causes must not
    // reach the driver, or its next cycle would report over the held state.
    let (_fx, s) = conflicted(cx);
    let refused = TeamView {
        state: SyncState::Refused(parse_refusal(REFUSAL).unwrap()),
        unpushed: 1,
        last_synced: None,
        note: None,
    };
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
    let texts = [part_id("team-conflict-text", A)];
    let buttons = [
        "team-conflict-reload",
        "team-conflict-compare",
        "team-conflict-keep",
    ]
    .map(|id| part_id(id, A));
    let wide = centred_banner(
        cx,
        s.win,
        1280.,
        part_id("team-conflict", A),
        &texts,
        &buttons,
    );
    assert_eq!(wide, 32., "one line");
    let narrow = centred_banner(
        cx,
        s.win,
        560.,
        part_id("team-conflict", A),
        &texts,
        &buttons,
    );
    assert!(narrow > wide, "it wraps: {narrow}");
}
