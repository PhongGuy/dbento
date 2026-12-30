//! Remembered values follow a tab to the file it is saved as, and stay in its workspace.
use crate::query_params::{first, key, prompt, type_text};
use crate::support::{
    Opened, click_id, fixture, open_connection_row, opened, palette_pick, present, wait_real,
};
use dbento_app::query_tab::FileBinding;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::path::Path;

#[gpui_kit::test]
fn values_follow_the_tab_to_its_saved_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| e.focus(w, cx));
        w.press("ctrl-s", cx);
    })
    .unwrap();
    wait_real(cx, "the name dialog", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("q", cx);
    })
    .unwrap();
    click_id(cx, o.win, "save-ok");
    let file = o.fx.dir.path().join("queries/lite/q.sql");
    wait_real(cx, "the file", |_| file.exists());
    for _ in 0..2 {
        // Each pass re-saves the bound file first: moving a key onto itself keeps its values.
        cx.update_window(o.win, |_, w, cx| {
            e.update(cx, |e, cx| e.focus(w, cx));
            w.press("ctrl-s", cx);
        })
        .unwrap();
        cx.run_until_parked();
        o.run(cx, "SELECT :n AS v");
        prompt(cx, &o);
        key(cx, &o, "enter");
        o.idle(cx);
        assert_eq!(
            first(cx, &o),
            Some(Some("7".into())),
            "the saved file's key holds the tab's values"
        );
    }
}

#[gpui_kit::test]
fn a_tab_unbound_by_another_save_keeps_its_values(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let file = o.fx.dir.path().join("queries/lite/a.sql");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "SELECT :n AS v").unwrap();
    let e = |cx: &mut TestAppContext| {
        o.shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone())
    };
    let press = |cx: &mut TestAppContext, k: &str| {
        let e = e(cx);
        cx.update_window(o.win, |_, w, cx| {
            e.update(cx, |e, cx| e.focus(w, cx));
            w.press(k, cx);
        })
        .unwrap();
        cx.run_until_parked();
    };
    press(cx, "ctrl-o");
    palette_pick(cx, o.win, "lite/a.sql"); // tab 1 is bound to a.sql
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    type_text(cx, &o, "7");
    click_id(cx, o.win, "params-run");
    o.idle(cx);
    // Tab 2 saves over a.sql, which unbinds tab 1.
    click_id(cx, o.win, "tab-new");
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 2", w, cx));
    })
    .unwrap();
    press(cx, "ctrl-s");
    wait_real(cx, "the name dialog", |cx| present(cx, o.win, "save-name"));
    cx.update_window(o.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input("a", cx);
    })
    .unwrap();
    click_id(cx, o.win, "save-ok");
    click_id(cx, o.win, "save-name-confirm");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "SELECT 2");
    click_id(cx, o.win, ("tab", 1usize));
    o.run(cx, "SELECT :n AS v");
    prompt(cx, &o);
    key(cx, &o, "enter");
    o.idle(cx);
    assert_eq!(
        first(cx, &o),
        Some(Some("7".into())),
        "the unbound tab still offers its values"
    );
}

// Opens the workspace in `dir` in place of the current one, with a tab on its connection.
fn switch(cx: &mut TestAppContext, o: &Opened, dir: &Path) {
    let (shell, dir) = (o.shell.clone(), dir.to_path_buf());
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(dir, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    if o.shell.read_with(cx, |s, _| s.tab().is_none()) {
        open_connection_row(cx, o.win, "lite");
    }
}

// Ties the active tab to `file`, as opening it does, and runs a query with one parameter:
// `typed` answers it, or with None whatever the prompt offers. Gives the value that was bound.
fn run_bound(
    cx: &mut TestAppContext,
    o: &Opened,
    file: &FileBinding,
    typed: Option<&str>,
) -> String {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let sql = "SELECT :n AS v".to_owned();
    tab.update(cx, |t, cx| match file.clone() {
        FileBinding::Saved(rel) => t.set_file(rel, sql, cx),
        FileBinding::Outside(path) => t.set_outside_file(path, Some(sql), cx),
    });
    o.run(cx, "SELECT :n AS v");
    prompt(cx, o);
    if let Some(text) = typed {
        key(cx, o, "ctrl-a");
        type_text(cx, o, text);
    }
    key(cx, o, "enter");
    o.idle(cx);
    first(cx, o).flatten().expect("a value that is not NULL")
}

fn values_stay_in_their_workspace(cx: &mut TestAppContext, file: &FileBinding) {
    let o = opened(cx, "", "", 0);
    let other = fixture("", "");
    assert_eq!(
        run_bound(cx, &o, file, Some("7")),
        "7",
        "the typed value ran"
    );
    switch(cx, &o, other.dir.path());
    assert_eq!(
        run_bound(cx, &o, file, None),
        "",
        "the other workspace's value was offered"
    );
    assert_eq!(
        run_bound(cx, &o, file, Some("8")),
        "8",
        "the second workspace's own ran"
    );
    switch(cx, &o, o.fx.dir.path());
    assert_eq!(run_bound(cx, &o, file, None), "7", "the first one's own");
    switch(cx, &o, other.dir.path());
    assert_eq!(run_bound(cx, &o, file, None), "8", "the second one's own");
}

#[gpui_kit::test]
fn a_saved_query_offers_only_its_own_workspaces_values(cx: &mut TestAppContext) {
    values_stay_in_their_workspace(cx, &FileBinding::Saved("queries/lite/q.sql".into()));
}

#[gpui_kit::test]
fn an_outside_script_offers_only_the_open_workspaces_values(cx: &mut TestAppContext) {
    let scripts = tempfile::tempdir().unwrap();
    let script = scripts.path().join("q.sql");
    std::fs::write(&script, "SELECT :n AS v").unwrap();
    let script = std::fs::canonicalize(script).unwrap();
    values_stay_in_their_workspace(cx, &FileBinding::Outside(script));
}
