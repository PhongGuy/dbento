//! A file the operating system hands to a running window: refused before anything closes, a
//! no-op when already open, and behind the keep-or-discard question when work is at risk.
use std::path::{Path, PathBuf};

use crate::support;
use crate::support::{
    Opened, app_sqlite, click_id, file_opened, label_of, launched, present, script_file,
    wait_picker, wait_real,
};
use dbento_app::shell::Shell;
use dbento_core::RelationKind;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                 INSERT INTO t VALUES (1, 'b'), (2, 'a');";
const T_SQL: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

// The app on a workspace with one edit staged in table t.
fn staged(cx: &mut TestAppContext) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    let m = o.model(cx);
    assert!(
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)),
        "the cell stages"
    );
    cx.run_until_parked();
    o
}
fn request(cx: &mut TestAppContext, win: AnyWindowHandle, shell: &Entity<Shell>, path: PathBuf) {
    let shell = shell.clone();
    cx.update_window(win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_requested(path, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn open_file(cx: &mut TestAppContext, shell: &Entity<Shell>) -> Option<PathBuf> {
    shell.read_with(cx, |s, _| s.file().map(|f| f.path.clone()))
}
fn question(cx: &mut TestAppContext, win: AnyWindowHandle) {
    wait_real(cx, "the question", |cx| present(cx, win, "confirm-dialog"));
}
fn workspace_dir(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    o.shell
        .read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
}
fn refused(cx: &mut TestAppContext, path: &Path, want: &str) {
    let o = launched(cx, T, "");
    let before = workspace_dir(cx, &o);
    request(cx, o.win, &o.shell, path.to_path_buf());
    wait_real(cx, "the error", |cx| present(cx, o.win, "save-error-ok"));
    let detail = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
    assert!(detail.contains(want), "{detail}");
    assert_eq!(workspace_dir(cx, &o), before, "the workspace stays open");
    assert_eq!(open_file(cx, &o.shell), None, "nothing opened");
}

#[gpui_kit::test]
fn a_non_database_is_refused_with_the_workspace_still_open(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("Thumbs.db");
    std::fs::write(&junk, "not a database at all").unwrap();
    refused(cx, &junk, "is not a SQLite or DuckDB database");
}

#[gpui_kit::test]
fn a_missing_file_is_refused_with_the_workspace_still_open(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    refused(cx, &d.path().join("gone.sqlite"), "does not exist");
}

#[gpui_kit::test]
fn nothing_at_risk_opens_the_file_at_once(cx: &mut TestAppContext) {
    let o = launched(cx, "", "");
    let d = tempfile::tempdir().unwrap();
    let p = app_sqlite(d.path());
    request(cx, o.win, &o.shell, p.clone());
    assert!(!present(cx, o.win, "confirm-dialog"), "nothing to ask");
    assert_eq!(open_file(cx, &o.shell), Some(p));
}

#[gpui_kit::test]
fn staged_edits_ask_and_keep_leaves_them(cx: &mut TestAppContext) {
    let o = staged(cx);
    let d = tempfile::tempdir().unwrap();
    request(cx, o.win, &o.shell, app_sqlite(d.path()));
    question(cx, o.win);
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Opening a file drops it.")
    );
    click_id(cx, o.win, "discard-keep");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
    assert_eq!(open_file(cx, &o.shell), None);
}

#[gpui_kit::test]
fn discard_opens_the_file(cx: &mut TestAppContext) {
    let o = staged(cx);
    let d = tempfile::tempdir().unwrap();
    let p = app_sqlite(d.path());
    request(cx, o.win, &o.shell, p.clone());
    question(cx, o.win);
    click_id(cx, o.win, "discard-close");
    assert_eq!(open_file(cx, &o.shell), Some(p));
}

#[gpui_kit::test]
fn the_file_already_open_stays_as_it_is(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = app_sqlite(d.path());
    let o = file_opened(cx, &p);
    o.tab_on(cx, "app");
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    request(cx, o.win, &o.shell, d.path().join(".").join("app.sqlite"));
    assert!(!present(cx, o.win, "confirm-dialog"), "nothing to ask");
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.tabs().len()),
        1,
        "not reopened"
    );
    assert_eq!(open_file(cx, &o.shell), Some(p));
}

#[gpui_kit::test]
fn a_second_request_during_its_question_replaces_the_first(cx: &mut TestAppContext) {
    let o = staged(cx);
    let (d1, d2) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    request(cx, o.win, &o.shell, app_sqlite(d1.path()));
    question(cx, o.win);
    let second = app_sqlite(d2.path());
    request(cx, o.win, &o.shell, second.clone());
    click_id(cx, o.win, "discard-close");
    assert_eq!(open_file(cx, &o.shell), Some(second));
}

#[gpui_kit::test]
fn a_request_during_another_question_waits_for_its_answer(cx: &mut TestAppContext) {
    let o = staged(cx);
    let other_ws = support::fixture("", "");
    let other = other_ws.dir.path().to_path_buf();
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.switch_workspace(other, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    question(cx, o.win);
    let d = tempfile::tempdir().unwrap();
    request(cx, o.win, &o.shell, app_sqlite(d.path()));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Switching workspaces drops it."),
        "the switch's question stays"
    );
    click_id(cx, o.win, "discard-keep");
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Opening a file drops it."),
        "then it asks its own"
    );
    click_id(cx, o.win, "discard-keep");
    assert_eq!(open_file(cx, &o.shell), None);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.edits().len()), 1);
}

#[gpui_kit::test]
fn a_script_asks_before_its_target_picker(cx: &mut TestAppContext) {
    let o = staged(cx);
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    request(cx, o.win, &o.shell, q);
    question(cx, o.win);
    assert!(
        !present(cx, o.win, "target-dialog"),
        "the picker waits for the answer"
    );
    click_id(cx, o.win, "discard-close");
    wait_picker(cx, o.win);
}
