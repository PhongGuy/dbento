//! A table tab across a restart: its title, its explorer selection and its browse state.
use crate::support;
use crate::support::{Opened, label_of, launched, present, wait_real};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::keymap::{RUN_STATEMENT_KEYS, plus_keys};
use dbento_app::launch::Target;
use dbento_app::persist::{load_json, save_json};
use dbento_app::result_body::{Unloaded, empty_text};
use dbento_app::schema_tree::NodeKey;
use dbento_app::shell::Shell;
use dbento_core::{RelationKind, RelationRef, Sort};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE Album(AlbumId INTEGER PRIMARY KEY, Title TEXT NOT NULL); \
                 INSERT INTO Album(Title) VALUES ('a'), ('b'), ('c');";
const BROWSED: &str =
    "SELECT *\nFROM main.Album\nWHERE (\nAlbumId > 1\n)\nORDER BY Title DESC, AlbumId DESC";

/// A second start on the same files and workspace: what the next launch sees.
fn restart(cx: &mut TestAppContext, o: &Opened) -> (AnyWindowHandle, Entity<Shell>) {
    let (win, shell) = support::start(
        cx,
        support::services(o.files.path()),
        Some(Target::Workspace(o.fx.dir.path().into())),
    )
    .unwrap();
    assert!(
        present(cx, win, "connection-list"),
        "the connection list shows"
    );
    (win, shell)
}

/// The active tab's title, origin, editor text and run count.
fn active(
    cx: &mut TestAppContext,
    shell: &Entity<Shell>,
) -> (String, Option<RelationRef>, String, u64) {
    shell.read_with(cx, |s, cx| {
        let t = s.tab().unwrap().read(cx);
        (
            t.title(),
            t.origin().cloned(),
            t.sql(cx),
            t.model().read(cx).run_id(),
        )
    })
}

/// The active tab's browse filter, sort and SQL once a browse has run.
fn browse(
    cx: &mut TestAppContext,
    shell: &Entity<Shell>,
) -> Option<(Option<String>, Option<Sort>, String)> {
    shell.read_with(cx, |s, cx| {
        let t = s.tab()?.read(cx);
        let m = t.model().read(cx);
        let b = m.browse()?;
        let ended = m.results().first()?.store.end().is_some();
        ended.then(|| {
            (
                b.browse().filter.clone(),
                b.browse().sort.clone(),
                t.sql(cx),
            )
        })
    })
}

fn album() -> RelationRef {
    RelationRef::new("main", "Album")
}

fn run_all(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, w, cx| w.click("run-all", cx))
        .unwrap();
    cx.run_until_parked();
}

/// Saves `tabs` (raw JSON tab entries) as the workspace's only session.
fn write_session(o: &Opened, tabs: serde_json::Value) {
    let path = AppPaths::in_dir(o.files.path()).state;
    let mut state = load_json::<SavedState>(&path).value;
    let raw = serde_json::json!({ "workspace": o.fx.ws.dir(), "tabs": tabs, "active": 0 });
    state.sessions = vec![serde_json::from_value(raw).unwrap()];
    save_json(&path, &state).unwrap();
}

/// The active tab's filter input text.
fn filter_text(cx: &mut TestAppContext, shell: &Entity<Shell>) -> String {
    shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.filter_input().read(cx).value().to_string()
    })
}

/// Album browsed with `AlbumId > 1` and sorted by Title descending, ready to restart.
fn filtered_and_sorted(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "Album", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.Album\nORDER BY AlbumId ASC");
    let m = o.model(cx);
    m.update(cx, |m, cx| m.apply_filter("AlbumId > 1", cx));
    wait_real(cx, "the filter", |cx| {
        browse(cx, &o.shell).is_some_and(|b| b.0.is_some())
    });
    m.update(cx, |m, cx| m.set_sort(Some(Sort::new("Title", true)), cx));
    wait_real(cx, "the sort", |cx| {
        browse(cx, &o.shell).is_some_and(|b| b.2 == BROWSED)
    });
    o
}

#[gpui_kit::test]
fn a_restored_table_tab_keeps_its_title_table_and_browse_state(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let (win, shell) = restart(cx, &o);
    let (title, origin, sql, runs) = active(cx, &shell);
    assert_eq!(title, "main.Album");
    assert_eq!(origin, Some(album()));
    assert_eq!(runs, 0, "restore runs nothing");
    assert_eq!(sql, BROWSED, "the editor holds the saved browse text");
    assert_eq!(
        label_of(cx, win, ("tab", 0usize)).as_deref(),
        Some("main.Album")
    );
    let selected = shell.read_with(cx, |s, cx| s.sidebar().unwrap().read(cx).selected_node());
    assert_eq!(
        selected,
        Some(NodeKey::Relation {
            conn: "lite".into(),
            rel: album()
        })
    );

    // The first run browses again with the saved filter and sort, so editing is available.
    run_all(cx, win);
    wait_real(cx, "the restored browse", |cx| browse(cx, &shell).is_some());
    assert_eq!(
        browse(cx, &shell),
        Some((
            Some("AlbumId > 1".into()),
            Some(Sort::new("Title", true)),
            BROWSED.into()
        ))
    );
}

#[gpui_kit::test]
fn a_session_without_a_table_field_restores_a_plain_query_tab(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    // The format written before table tabs were saved: connection, draft and file only.
    write_session(
        &o,
        serde_json::json!([{ "connection": "lite", "draft": "d1", "file": null }]),
    );
    let (_, shell) = restart(cx, &o);
    let (title, origin, _, runs) = active(cx, &shell);
    assert_eq!((title.as_str(), origin, runs), ("Query 1", None, 0));
}

#[gpui_kit::test]
fn a_restored_table_that_is_gone_runs_as_a_plain_query(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    write_session(
        &o,
        serde_json::json!([{
            "connection": "lite",
            "draft": "d1",
            "table": { "schema": "main", "name": "gone", "browse": { "filter": null, "sort": null } }
        }]),
    );
    let (win, shell) = restart(cx, &o);
    assert_eq!(active(cx, &shell).0, "main.gone");
    run_all(cx, win);
    let want = "Opened as a plain query, so rows cannot be edited here: \
                no table or view main.gone";
    wait_real(cx, "the notice", |cx| {
        label_of(cx, win, "notice").as_deref() == Some(want)
    });
    let (_, _, sql, runs) = active(cx, &shell);
    assert_eq!(sql, "SELECT *\nFROM main.gone");
    assert!(runs > 0, "the plain query ran");
    assert!(shell.read_with(cx, |s, cx| {
        s.tab()
            .unwrap()
            .read(cx)
            .model()
            .read(cx)
            .browse()
            .is_none()
    }));
}

#[gpui_kit::test]
fn a_second_restart_keeps_the_saved_browse_text(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let _first = restart(cx, &o);
    cx.run_until_parked();
    let (_, shell) = restart(cx, &o);
    let (_, _, sql, runs) = active(cx, &shell);
    assert_eq!(sql, BROWSED, "the text survives a restore that ran nothing");
    assert_eq!(runs, 0, "restore runs nothing");
}

#[gpui_kit::test]
fn a_deferred_browse_shows_its_filter_and_the_run_hint(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let (win, shell) = restart(cx, &o);
    assert!(present(cx, win, "browse-filter"), "the filter bar shows");
    assert_eq!(filter_text(cx, &shell), "AlbumId > 1");
    let want = format!("Run to load rows with {}", plus_keys(RUN_STATEMENT_KEYS));
    assert_eq!(label_of(cx, win, "result-empty"), Some(want));
}

#[gpui_kit::test]
fn enter_on_a_deferred_filter_loads_the_browse_with_it(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let (win, shell) = restart(cx, &o);
    let input = shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.filter_input().clone()
    });
    cx.update_window(win, |_, w, cx| {
        input.update(cx, |s, cx| s.set_value("", w, cx));
        input.update(cx, |s, cx| s.focus(w, cx));
        w.input("AlbumId > 2", cx);
        w.press("enter", cx);
    })
    .unwrap();
    wait_real(cx, "the filtered browse", |cx| browse(cx, &shell).is_some());
    let want =
        "SELECT *\nFROM main.Album\nWHERE (\nAlbumId > 2\n)\nORDER BY Title DESC, AlbumId DESC";
    assert_eq!(
        browse(cx, &shell),
        Some((
            Some("AlbumId > 2".into()),
            Some(Sort::new("Title", true)),
            want.into()
        ))
    );
}

#[gpui_kit::test]
fn enter_on_a_refused_deferred_filter_shows_the_error_and_runs_nothing(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let (win, shell) = restart(cx, &o);
    let input = shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.filter_input().clone()
    });
    for (typed, error) in [
        (
            "Title = 'abc",
            "the filter leaves a comment or quoted text open",
        ),
        (
            "AlbumId = 1; DELETE FROM Album",
            "the filter must stay inside one statement",
        ),
    ] {
        cx.update_window(win, |_, w, cx| {
            input.update(cx, |s, cx| s.set_value("", w, cx));
            input.update(cx, |s, cx| s.focus(w, cx));
            w.input(typed, cx);
            w.press("enter", cx);
        })
        .unwrap();
        // Either outcome settles: the refusal at once, or the wrong fallback run.
        let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
        wait_real(cx, "the refusal or a run", |cx| {
            model.read_with(cx, |m, _| m.filter_error().is_some() || m.run_id() > 0)
        });
        model.read_with(cx, |m, _| {
            assert_eq!(m.filter_error(), Some(error), "{typed}");
            assert_eq!(m.run_id(), 0, "{typed}: nothing runs");
            assert_eq!(
                m.deferred_target(),
                Some(&album()),
                "{typed}: still deferred"
            );
        });
        assert!(present(cx, win, "browse-filter-error"), "{typed}");
        assert_eq!(
            filter_text(cx, &shell),
            typed,
            "{typed}: the typed text stays"
        );
    }
}

#[gpui_kit::test]
fn a_restored_filter_that_is_refused_never_runs_the_plain_select(cx: &mut TestAppContext) {
    let filter = "AlbumId > 1) OR (1 = 1";
    let o = launched(cx, T, "");
    write_session(
        &o,
        serde_json::json!([{
            "connection": "lite",
            "draft": "d1",
            "table": { "schema": "main", "name": "Album", "browse": { "filter": filter, "sort": null } }
        }]),
    );
    let (win, shell) = restart(cx, &o);
    run_all(cx, win);
    let model = shell.read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
    wait_real(cx, "the refusal or a run", |cx| {
        model.read_with(cx, |m, _| {
            m.filter_error().is_some() || !m.results().is_empty()
        })
    });
    model.read_with(cx, |m, _| {
        let want = "the filter closes a parenthesis it did not open";
        assert_eq!(m.filter_error(), Some(want));
        assert!(m.results().is_empty(), "no rows show");
        assert_eq!(m.deferred_target(), Some(&album()), "still deferred");
    });
    assert!(present(cx, win, "browse-filter-error"));
    assert_eq!(filter_text(cx, &shell), filter);
}

#[gpui_kit::test]
fn a_session_without_saved_browse_text_restores_the_plain_select(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    write_session(
        &o,
        serde_json::json!([{
            "connection": "lite",
            "draft": "d1",
            "table": { "schema": "main", "name": "Album", "browse": { "filter": "AlbumId > 1", "sort": null } }
        }]),
    );
    let (win, shell) = restart(cx, &o);
    let (_, origin, sql, runs) = active(cx, &shell);
    assert_eq!(
        (origin, sql.as_str(), runs),
        (Some(album()), "SELECT *\nFROM main.Album", 0)
    );
    assert!(present(cx, win, "browse-filter"), "the filter bar shows");
    assert_eq!(filter_text(cx, &shell), "AlbumId > 1");
}
#[test]
fn an_empty_deferred_browse_says_run_loads_its_rows() {
    let keys = Some("secondary-enter");
    assert_eq!(
        empty_text(&[], None, false, Unloaded::Waiting, None, 0, keys),
        Some(format!(
            "Run to load rows with {}",
            plus_keys("secondary-enter")
        ))
    );
    assert_eq!(
        empty_text(&[], None, false, Unloaded::Waiting, None, 0, None).as_deref(),
        Some("Run to load rows")
    );
    assert_eq!(
        empty_text(&[], None, false, Unloaded::No, None, 0, None).as_deref(),
        Some("Run a statement")
    );
}

/// The active tab's editor height as laid out in the latest frame.
fn laid_out_editor(cx: &mut TestAppContext, win: AnyWindowHandle, shell: &Entity<Shell>) -> f32 {
    cx.update_window(win, |_, w, cx| w.render_frame(cx))
        .unwrap();
    shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor_height(cx))
        .unwrap()
}

#[gpui_kit::test]
fn a_restored_table_tab_keeps_its_editor_height(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let before = laid_out_editor(cx, o.win, &o.shell);
    let (win, shell) = restart(cx, &o);
    let after = laid_out_editor(cx, win, &shell);
    assert!(
        (after - before).abs() < 1.,
        "{before} before, {after} after"
    );
}

#[gpui_kit::test]
fn a_deferred_browse_draws_no_empty_header_strip(cx: &mut TestAppContext) {
    let o = filtered_and_sorted(cx);
    let (win, _) = restart(cx, &o);
    assert!(present(cx, win, "result-empty"), "the run hint shows");
    assert!(
        !present(cx, win, "table-inner"),
        "no empty table, whose header draws a strip, under a grid without results"
    );
}

#[test]
fn a_refused_load_does_not_ask_for_a_run() {
    assert_eq!(
        empty_text(
            &[],
            None,
            false,
            Unloaded::Refused,
            None,
            0,
            Some("secondary-enter")
        )
        .as_deref(),
        Some("Table not loaded")
    );
}
