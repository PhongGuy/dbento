//! The Saved queries panel in the shell's dock: the icon that toggles it, what it shares the
//! slot with, when it reads, and what opening a row does.
use crate::support::rail::{activate, bounds};
use crate::support::{
    self, Opened, app_sqlite, click_id, file_opened, fixture, label_of, launched, opened, present,
};
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::launch::Target;
use dbento_app::persist::{load_json, save_json};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Focusable as _, TestAppContext, px, size};
use std::path::Path;

fn write(dir: &Path, rel: &str, text: &str) {
    let path = dir.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}
fn saved(o: &Opened) -> SavedState {
    load_json(&AppPaths::in_dir(o.files.path()).state).value
}
// The drawn rows' paths below their group, from the top.
fn rows(cx: &mut TestAppContext, win: AnyWindowHandle) -> Vec<String> {
    cx.run_until_parked();
    (0usize..12)
        .filter_map(|n| label_of(cx, win, ("queries-row", n)))
        .collect()
}
fn tab_sql(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx))
}

#[gpui_kit::test]
fn the_icon_toggles_the_panel_and_the_caret_stays(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    activate(cx, o.win);
    click_id(cx, o.win, "rail-queries");
    assert!(present(cx, o.win, "queries-panel"));
    cx.simulate_input(o.win, "zq");
    cx.run_until_parked();
    assert!(tab_sql(cx, &o).contains("zq"), "the editor kept the caret");
    assert!(o.shell.read_with(cx, |s, _| s.queries_open()));
    assert!(saved(&o).queries_open);
    click_id(cx, o.win, "rail-queries");
    assert!(!present(cx, o.win, "queries-panel"));
    assert!(!saved(&o).queries_open);
    click_id(cx, o.win, "rail-queries");
    click_id(cx, o.win, "queries-close");
    assert!(!o.shell.read_with(cx, |s, _| s.queries_open()));
}

#[gpui_kit::test]
fn the_dock_holds_one_panel_and_lights_its_icon(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let lit = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            ["rail-queries", "history-toggle", "rail-approvals"].map(|id| w.find(id).checked())
        })
        .unwrap()
    };
    click_id(cx, o.win, "rail-queries");
    assert_eq!(lit(cx), [Some(true), Some(false), Some(false)]);
    click_id(cx, o.win, "history-toggle");
    assert!(!present(cx, o.win, "queries-panel"));
    assert_eq!(lit(cx), [Some(false), Some(true), Some(false)]);
    let s = saved(&o);
    assert!(s.history_open && !s.queries_open);
    click_id(cx, o.win, "rail-queries");
    assert!(!present(cx, o.win, "history-panel"));
    let s = saved(&o);
    assert!(s.queries_open && !s.history_open);
    o.shell.update(cx, |s, cx| s.toggle_approvals(cx));
    assert_eq!(lit(cx), [Some(false), Some(false), Some(true)]);
}

#[gpui_kit::test]
fn an_open_panel_comes_back_after_the_older_docks(cx: &mut TestAppContext) {
    support::init(cx);
    for (value, want) in [(false, "queries-panel"), (true, "value-panel")] {
        let (fx, files) = (fixture("", ""), tempfile::tempdir().unwrap());
        write(fx.dir.path(), "queries/lite/a.sql", "SELECT 1");
        let state = SavedState {
            queries_open: true,
            value_panel_open: value,
            ..SavedState::default()
        };
        save_json(&AppPaths::in_dir(files.path()).state, &state).unwrap();
        let (win, _) = support::start(
            cx,
            support::services(files.path()),
            Some(Target::Workspace(fx.dir.path().into())),
        )
        .unwrap();
        assert!(present(cx, win, want), "{want}");
        let listed = if value { 0 } else { 1 };
        assert_eq!(rows(cx, win).len(), listed);
    }
}

#[gpui_kit::test]
fn a_row_opens_its_file_once_and_runs_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write(o.fx.dir.path(), "queries/lite/a.sql", "SELECT 41");
    click_id(cx, o.win, "rail-queries");
    assert_eq!(rows(cx, o.win), ["a.sql"]);
    for _ in 0..2 {
        click_id(cx, o.win, ("queries-row", 1usize));
        assert_eq!(tab_sql(cx, &o), "SELECT 41");
        assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 2);
        let m = o.model(cx);
        assert!(m.read_with(cx, |m, _| !m.running() && m.results().is_empty()));
    }
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        assert!(editor.focus_handle(cx).is_focused(w))
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_file_gone_at_the_click_says_so_and_leaves_the_list(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let dir = o.fx.dir.path();
    write(dir, "queries/lite/a.sql", "SELECT 1");
    write(dir, "queries/lite/b.sql", "SELECT 2");
    click_id(cx, o.win, "rail-queries");
    assert_eq!(rows(cx, o.win), ["a.sql", "b.sql"]);
    std::fs::remove_file(dir.join("queries/lite/a.sql")).unwrap();
    click_id(cx, o.win, ("queries-row", 1usize));
    assert!(present(cx, o.win, "save-error-ok"), "Cannot open");
    assert_eq!(rows(cx, o.win), ["b.sql"]);
}

#[gpui_kit::test]
fn a_file_added_on_disk_shows_and_a_change_during_a_reload_is_read(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    click_id(cx, o.win, "rail-queries");
    assert!(present(cx, o.win, "queries-empty"));
    write(o.fx.dir.path(), "queries/lite/a.sql", "SELECT 1");
    support::files_changed(cx, &o);
    assert_eq!(rows(cx, o.win), ["a.sql"]);
    let panel = o
        .shell
        .read_with(cx, |s, _| s.queries_panel().unwrap().clone());
    let before = panel.read_with(cx, |p, _| p.reads());
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.workspace_files_changed(w, cx);
            assert!(s.reloading());
            s.workspace_files_changed(w, cx);
        })
    })
    .unwrap();
    support::settle_reload(cx, &o.shell);
    assert!(
        panel.read_with(cx, |p, _| p.reads()) >= before + 2,
        "the change that came during the reload was read too"
    );
}

#[gpui_kit::test]
fn a_save_lists_the_new_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    click_id(cx, o.win, "rail-queries");
    cx.update_window(o.win, |_, w, cx| w.click("query-save", cx))
        .unwrap();
    support::wait_real(cx, "the name dialog", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("report", cx);
    })
    .unwrap();
    click_id(cx, o.win, "save-ok");
    support::wait_real(cx, "the row", |cx| rows(cx, o.win) == ["report.sql"]);
}

#[gpui_kit::test]
fn a_read_ending_after_a_switch_never_shows(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let other = fixture("", "");
    write(o.fx.dir.path(), "queries/lite/old.sql", "SELECT 1");
    write(other.dir.path(), "queries/lite/new.sql", "SELECT 2");
    let (shell, dir) = (o.shell.clone(), other.dir.path().to_path_buf());
    // One update, so the first workspace's read is still out when the second opens.
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.toggle_queries(cx);
            s.open_workspace(dir, w, cx);
        })
    })
    .unwrap();
    assert_eq!(rows(cx, o.win), ["new.sql"]);
}

#[gpui_kit::test]
fn an_installed_workspace_judges_the_groups_again(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    write(o.fx.dir.path(), "queries/later/a.sql", "SELECT 1");
    click_id(cx, o.win, "rail-queries");
    assert_eq!(
        label_of(cx, o.win, ("queries-dot", 0usize)).as_deref(),
        Some("unknown")
    );
    support::rewrite(
        &o.fx,
        "",
        "[connections.later]\nengine = \"sqlite\"\npath = \"l.db\"\ncolor = \"green\"\n",
    );
    support::files_changed(cx, &o);
    assert_eq!(
        label_of(cx, o.win, ("queries-dot", 0usize)).as_deref(),
        Some("green")
    );
}

#[gpui_kit::test]
fn a_database_file_has_no_saved_queries(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &app_sqlite(dir.path()));
    click_id(cx, o.win, "rail-queries");
    assert_eq!(
        label_of(cx, o.win, "queries-empty").as_deref(),
        Some("Saved queries belong to a workspace. This file was opened on its own.")
    );
}

#[gpui_kit::test]
fn the_panel_opens_without_the_filter_it_was_closed_with(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    write(o.fx.dir.path(), "queries/lite/a.sql", "SELECT 1");
    write(o.fx.dir.path(), "queries/lite/b.sql", "SELECT 2");
    activate(cx, o.win);
    // The icon hides the panel, and another panel takes its place.
    for away in ["rail-queries", "history-toggle"] {
        click_id(cx, o.win, "rail-queries");
        let filter = o.shell.read_with(cx, |s, cx| {
            s.queries_panel().unwrap().read(cx).filter_state().clone()
        });
        cx.update_window(o.win, |_, w, cx| filter.focus_handle(cx).focus(w, cx))
            .unwrap();
        cx.simulate_input(o.win, "b.sql");
        assert_eq!(rows(cx, o.win), ["b.sql"]);
        click_id(cx, o.win, away);
        assert!(!present(cx, o.win, "queries-panel"));
        click_id(cx, o.win, "rail-queries");
        assert_eq!(rows(cx, o.win), ["a.sql", "b.sql"], "{away}");
        click_id(cx, o.win, "rail-queries");
    }
}

#[gpui_kit::test]
fn the_close_button_stays_in_a_narrow_window(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.simulate_window_resize(o.win, size(px(480.), px(320.)));
    click_id(cx, o.win, "rail-queries");
    // The split takes the narrower room a frame later.
    bounds(cx, o.win, "queries-panel");
    let (panel, close) = (
        bounds(cx, o.win, "queries-panel"),
        bounds(cx, o.win, "queries-close"),
    );
    assert!(
        panel.right() <= px(480.) && close.left() >= panel.left() && close.right() <= panel.right(),
        "{close:?} in {panel:?}"
    );
}
