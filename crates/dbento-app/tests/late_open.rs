//! An answer to Open file, Open workspace or a script's target pick that comes after something
//! else opened: the work open by then is asked about first, never dropped.
use std::path::{Path, PathBuf};

use crate::support::{
    Fx, LONG, ScriptLaunch, active_binding, app_sqlite, click_id, fixture, label_of, present,
    script_file, script_launch, wait_picker, wait_real,
};
use crate::value_panel::{browsing_v, press, select, type_draft};
use dbento_app::app::{AppPaths, RecentFile};
use dbento_app::connection_dialog::{ConnectionForm, Field};
use dbento_app::shell::{STALE_DIALOG, Shell};
use dbento_app::tab_model::TabModel;
use dbento_core::{FileKind, RelationKind, RelationRef};
use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Entity, TestAppContext, Window};

const TWO: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
                   INSERT INTO t VALUES (1, 'a'), (2, 'b');";
const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');";

fn act(
    cx: &mut TestAppContext,
    l: &ScriptLaunch,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = l.shell.clone();
    cx.update_window(l.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn model(cx: &mut TestAppContext, l: &ScriptLaunch) -> Entity<TabModel> {
    (l.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone())
}
// Stages one edit in table t of the open workspace's `lite`.
fn stage(cx: &mut TestAppContext, l: &ScriptLaunch) {
    act(cx, l, |s, w, cx| {
        s.open_relation_named(
            "lite",
            &RelationRef::new("main", "t"),
            RelationKind::Table,
            w,
            cx,
        )
    });
    let m = model(cx, l);
    wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| !m.results().is_empty() && !m.running())
    });
    wait_real(cx, "the cell to stage", |cx| {
        m.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx))
    });
    cx.run_until_parked();
}
fn enter(cx: &mut TestAppContext, l: &ScriptLaunch, fx: &Fx) {
    let dir = fx.ws.dir().to_path_buf();
    act(cx, l, |s, w, cx| s.open_workspace(dir, w, cx));
}
fn answer(cx: &mut TestAppContext, path: PathBuf) {
    cx.simulate_path_prompt_response(move |_| Some(vec![path]));
    cx.run_until_parked();
}
// The welcome view's Open file prompt is up when workspace `fx` opens.
fn prompted(cx: &mut TestAppContext, fx: &Fx) -> ScriptLaunch {
    let l = script_launch(cx, None, &[], &[], &[]);
    click_id(cx, l.win, "welcome-open-file");
    enter(cx, &l, fx);
    l
}
fn edits(cx: &mut TestAppContext, l: &ScriptLaunch) -> usize {
    let tab = l.shell.read_with(cx, |s, _| s.tab().cloned());
    tab.map_or(0, |t| {
        t.read_with(cx, |t, cx| t.model().read(cx).edits().len())
    })
}
fn file(cx: &mut TestAppContext, l: &ScriptLaunch) -> Option<PathBuf> {
    l.shell
        .read_with(cx, |s, _| s.file().map(|f| f.path.clone()))
}
fn folder(cx: &mut TestAppContext, l: &ScriptLaunch) -> Option<PathBuf> {
    l.shell
        .read_with(cx, |s, _| s.workspace().map(|w| w.dir().to_path_buf()))
}

#[gpui_kit::test]
fn a_late_open_file_asks_before_it_drops_a_staged_edit(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = prompted(cx, &fx);
    stage(cx, &l);
    let db = app_sqlite(d.path());
    answer(cx, db.clone());
    assert_eq!(edits(cx, &l), 1, "the staged edit is still there");
    assert_eq!(
        label_of(cx, l.win, "confirm-detail").as_deref(),
        Some("Opening a file drops it.")
    );
    let button = label_of(cx, l.win, "discard-close");
    assert_eq!(button.as_deref(), Some("Discard"));
    click_id(cx, l.win, "discard-keep");
    assert_eq!((edits(cx, &l), file(cx, &l)), (1, None), "Keep keeps it");
}

#[gpui_kit::test]
fn discard_then_opens_the_late_file(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = prompted(cx, &fx);
    stage(cx, &l);
    let db = app_sqlite(d.path());
    answer(cx, db.clone());
    click_id(cx, l.win, "discard-close");
    assert_eq!(file(cx, &l), Some(db));
}

#[gpui_kit::test]
fn a_late_open_file_settles_an_open_transaction_first(cx: &mut TestAppContext) {
    let (fx, d) = (
        fixture(T, "transaction_mode = \"manual\""),
        tempfile::tempdir().unwrap(),
    );
    let l = prompted(cx, &fx);
    act(cx, &l, |s, w, cx| {
        let sql = "INSERT INTO t VALUES (2, 'b')";
        let tab = s.open_sql("lite", sql, w, cx).unwrap();
        tab.update(cx, |t, cx| t.run_all(cx));
    });
    let m = model(cx, &l);
    wait_real(cx, "the open transaction", |cx| {
        m.read_with(cx, |m, _| m.txn().open() && !m.running())
    });
    let db = app_sqlite(d.path());
    answer(cx, db.clone());
    wait_real(cx, "the question", |cx| {
        present(cx, l.win, "txn-ask-commit")
    });
    assert_eq!(file(cx, &l), None, "nothing opens before the answer");
    click_id(cx, l.win, "txn-ask-commit");
    wait_real(cx, "the file", |cx| file(cx, &l).is_some());
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2, "it was committed");
}

#[gpui_kit::test]
fn a_late_pick_of_the_file_open_by_then_only_stays(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let db = app_sqlite(d.path());
    let l = script_launch(cx, None, &[], &[], &[]);
    click_id(cx, l.win, "welcome-open-file");
    let path = db.clone();
    act(cx, &l, |s, w, cx| {
        s.open_file(path, w, cx);
        s.open_sql("app", "SELECT 1", w, cx);
    });
    let before = l.shell.read_with(cx, |s, _| s.tab().unwrap().entity_id());
    answer(cx, db.clone());
    let after = (l.shell).read_with(cx, |s, _| s.tab().map(|t| t.entity_id()));
    assert_eq!(
        (after, file(cx, &l)),
        (Some(before), Some(db)),
        "not reopened"
    );
}

#[gpui_kit::test]
fn a_late_file_that_cannot_open_is_refused_before_anything_closes(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let junk = d.path().join("Thumbs.db");
    std::fs::write(&junk, "not a database at all").unwrap();
    // A script that cannot be read is refused as early as a file that is no database.
    let garbled = script_file(d.path(), "q.sql", &[0xff, 0xfe]);
    for (bad, says) in [(junk, "is not a SQLite"), (garbled, "not UTF-8")] {
        let fx = fixture(T, "");
        let l = prompted(cx, &fx);
        stage(cx, &l);
        answer(cx, bad);
        assert!(present(cx, l.win, "save-error-ok"), "{says}");
        let detail = label_of(cx, l.win, "confirm-detail").unwrap_or_default();
        assert!(detail.contains(says), "{detail}");
        assert_eq!(folder(cx, &l).as_deref(), Some(fx.ws.dir()));
        assert_eq!(edits(cx, &l), 1, "the edit stays: {says}");
    }
}

#[gpui_kit::test]
fn a_late_open_file_leaves_another_question_on_screen(cx: &mut TestAppContext) {
    let (fx, other) = (fixture(T, ""), fixture("", ""));
    let d = tempfile::tempdir().unwrap();
    let l = prompted(cx, &fx);
    stage(cx, &l);
    let dir = other.ws.dir().to_path_buf();
    act(cx, &l, |s, w, cx| s.switch_workspace(dir, w, cx));
    answer(cx, app_sqlite(d.path()));
    assert_eq!(
        label_of(cx, l.win, "confirm-detail").as_deref(),
        Some("Switching workspaces drops it.")
    );
    click_id(cx, l.win, "discard-keep");
    assert_eq!((edits(cx, &l), file(cx, &l)), (1, None));
}

#[gpui_kit::test]
fn a_late_open_workspace_asks_before_it_drops_a_staged_edit(cx: &mut TestAppContext) {
    let (fx, other) = (fixture(T, ""), fixture("", ""));
    let l = script_launch(cx, None, &[], &[], &[]);
    click_id(cx, l.win, "welcome-open");
    enter(cx, &l, &fx);
    stage(cx, &l);
    answer(cx, other.ws.dir().to_path_buf());
    assert!(present(cx, l.win, "confirm-dialog"));
    assert_eq!(folder(cx, &l).as_deref(), Some(fx.ws.dir()));
    assert_eq!(edits(cx, &l), 1);
}

// A script picked in the welcome view waits for its target when workspace `fx` opens and
// stages an edit. `recent` and `folders` are what the picker offers.
fn script_waiting(
    cx: &mut TestAppContext,
    fx: &Fx,
    folders: &[&Path],
    recent: &[RecentFile],
) -> (ScriptLaunch, tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    let l = script_launch(cx, None, folders, recent, &[]);
    click_id(cx, l.win, "welcome-open-file");
    answer(cx, q.clone());
    wait_picker(cx, l.win);
    enter(cx, &l, fx);
    stage(cx, &l);
    (l, d, q)
}

#[gpui_kit::test]
fn a_late_script_target_asks_before_it_drops_a_staged_edit(cx: &mut TestAppContext) {
    let (fx, other) = (fixture(T, ""), fixture("", ""));
    let d = tempfile::tempdir().unwrap();
    let db = app_sqlite(d.path());
    let recent = [RecentFile::new(db.clone(), FileKind::Sqlite, false)];
    // The picker lists the other workspace's `lite` and `nopg`, then the recent file.
    for (row, choose) in [(0usize, false), (2, false), (0, true)] {
        let (l, _d, q) = script_waiting(cx, &fx, &[other.ws.dir()], &recent);
        if choose {
            click_id(cx, l.win, "target-choose");
            answer(cx, db.clone());
        } else {
            click_id(cx, l.win, ("target-row", row));
        }
        assert_eq!(edits(cx, &l), 1, "row {row}, chosen {choose}");
        assert!(present(cx, l.win, "discard-close"), "it asks");
        click_id(cx, l.win, "discard-close");
        assert_eq!(active_binding(cx, &l.shell).and_then(|b| b.0), Some(q));
        let want = if row == 0 && !choose {
            other.ws.dir().to_path_buf()
        } else {
            dbento_core::file_session_dir(&AppPaths::in_dir(l.files.path()).files, &db)
        };
        assert_eq!(folder(cx, &l), Some(want));
    }
}

#[gpui_kit::test]
fn a_late_script_target_that_cannot_open_is_refused_before_anything_closes(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, "");
    let (l, d, q) = script_waiting(cx, &fx, &[], &[]);
    click_id(cx, l.win, "target-choose");
    answer(cx, d.path().join("gone.sqlite"));
    assert!(present(cx, l.win, "save-error-ok"));
    assert_eq!(edits(cx, &l), 1);
    // A script is no database either.
    let (l, _d, _) = script_waiting(cx, &fx, &[], &[]);
    click_id(cx, l.win, "target-choose");
    answer(cx, q);
    assert!(present(cx, l.win, "save-error-ok"));
    assert_eq!(edits(cx, &l), 1);
}

#[gpui_kit::test]
fn a_script_on_what_is_open_already_opens_beside_the_work(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let (l, _d, q) = script_waiting(cx, &fx, &[fx.ws.dir()], &[]);
    click_id(cx, l.win, ("target-row", 0usize));
    assert!(!present(cx, l.win, "confirm-dialog"), "nothing is dropped");
    assert_eq!(active_binding(cx, &l.shell).and_then(|b| b.0), Some(q));
    let staged = l.shell.read_with(cx, |s, cx| {
        let of = |t: &Entity<_>| {
            let t: &dbento_app::query_tab::QueryTab = t.read(cx);
            t.model().read(cx).edits().len()
        };
        s.tabs().iter().map(of).collect::<Vec<_>>()
    });
    assert_eq!(staged, [1, 0]);
}

#[gpui_kit::test]
fn a_discard_answered_before_the_target_pick_is_not_asked_again(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let db = app_sqlite(d.path());
    let recent = [RecentFile::new(db.clone(), FileKind::Sqlite, false)];
    let l = script_launch(cx, None, &[], &recent, &[]);
    enter(cx, &l, &fx);
    stage(cx, &l);
    let q = script_file(d.path(), "q.sql", b"SELECT 1");
    act(cx, &l, |s, w, cx| s.open_requested(q, w, cx));
    click_id(cx, l.win, "discard-close");
    wait_picker(cx, l.win);
    // The workspace opened just now heads the list with its two connections.
    click_id(cx, l.win, ("target-row", 2usize));
    assert_eq!(file(cx, &l), Some(db));
}

#[gpui_kit::test]
fn a_late_switch_answer_drops_nothing_of_another_workspace(cx: &mut TestAppContext) {
    let (fx, next, other) = (fixture(T, ""), fixture(T, ""), fixture("", ""));
    let l = script_launch(cx, None, &[], &[], &[]);
    enter(cx, &l, &fx);
    stage(cx, &l);
    let dir = other.ws.dir().to_path_buf();
    act(cx, &l, |s, w, cx| s.switch_workspace(dir, w, cx));
    assert!(present(cx, l.win, "confirm-dialog"));
    enter(cx, &l, &next);
    stage(cx, &l);
    click_id(cx, l.win, "discard-close");
    assert_eq!(folder(cx, &l).as_deref(), Some(next.ws.dir()));
    assert_eq!(edits(cx, &l), 1);
    assert_eq!(label_of(cx, l.win, "notice").as_deref(), Some(STALE_DIALOG));
}

// A script is handed over, Discard is answered and "Choose database file" waits for its answer.
pub(crate) fn agreed(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    shell: &Entity<Shell>,
    dir: &Path,
) {
    let script = script_file(dir, "q.sql", b"SELECT 1");
    cx.update_window(win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_requested(script, w, cx))
    })
    .unwrap();
    click_id(cx, win, "discard-close");
    wait_picker(cx, win);
    click_id(cx, win, "target-choose");
}

#[gpui_kit::test]
fn an_edit_staged_after_the_discard_asks_again_and_keep_keeps_both(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(TWO, ""), tempfile::tempdir().unwrap());
    let l = script_launch(cx, None, &[], &[], &[]);
    enter(cx, &l, &fx);
    stage(cx, &l);
    agreed(cx, l.win, &l.shell, d.path());
    let m = model(cx, &l);
    assert!(
        m.update(cx, |m, cx| m.stage_cell(1, 1, "y", cx)),
        "the second cell stages"
    );
    answer(cx, app_sqlite(d.path()));
    assert!(present(cx, l.win, "discard-keep"), "the new edit is asked");
    click_id(cx, l.win, "discard-keep");
    assert_eq!((edits(cx, &l), file(cx, &l)), (2, None));
}

// Opens a statement that ends only when cancelled in the open workspace's `lite`.
fn open_long(cx: &mut TestAppContext, l: &ScriptLaunch) {
    act(cx, l, |s, w, cx| {
        s.open_sql("lite", LONG, w, cx).unwrap();
    });
}
// Runs it in the active tab.
fn run_long(cx: &mut TestAppContext, l: &ScriptLaunch) -> Entity<TabModel> {
    act(cx, l, |s, _, cx| {
        s.tab().unwrap().update(cx, |t, cx| t.run_all(cx));
    });
    let m = model(cx, l);
    wait_real(cx, "the running statement", |cx| {
        m.read_with(cx, |m, _| m.running())
    });
    m
}
// The question names the running statement, and Keep leaves it running with nothing opened.
fn keeps_running(cx: &mut TestAppContext, l: &ScriptLaunch, m: &Entity<TabModel>) {
    let says = label_of(cx, l.win, "confirm-detail").unwrap_or_default();
    assert!(
        says.starts_with("Opening a file cancels the statement running in "),
        "{says}"
    );
    click_id(cx, l.win, "discard-keep");
    let running = m.read_with(cx, |m, _| m.running());
    m.update(cx, |m, _| m.cancel());
    assert_eq!((running, file(cx, l)), (true, None), "Keep keeps it");
    wait_real(cx, "the statement to stop", |cx| {
        m.read_with(cx, |m, _| !m.running())
    });
}

#[gpui_kit::test]
fn a_late_open_file_asks_before_it_cancels_a_running_statement(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = prompted(cx, &fx);
    open_long(cx, &l);
    let m = run_long(cx, &l);
    answer(cx, app_sqlite(d.path()));
    keeps_running(cx, &l, &m);
}

#[gpui_kit::test]
fn a_statement_started_after_the_discard_asks_again(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = script_launch(cx, None, &[], &[], &[]);
    enter(cx, &l, &fx);
    stage(cx, &l);
    let staged = model(cx, &l);
    // Its tab is open at the Discard already, so only its run is new.
    open_long(cx, &l);
    agreed(cx, l.win, &l.shell, d.path());
    staged.update(cx, |m, cx| m.revert_edits(cx));
    let m = run_long(cx, &l);
    answer(cx, app_sqlite(d.path()));
    keeps_running(cx, &l, &m);
}

/// What the user does to a value panel draft between Discard and the target pick.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Since {
    Nothing,
    Typed,
    // The same text again, on another cell.
    Moved,
}

#[gpui_kit::test]
fn a_panel_draft_changed_after_the_discard_asks_again(cx: &mut TestAppContext) {
    for since in [Since::Nothing, Since::Typed, Since::Moved] {
        let d = tempfile::tempdir().unwrap();
        let db = app_sqlite(d.path());
        let o = browsing_v(cx, "");
        select(cx, &o, 0, 3);
        type_draft(cx, &o, "one");
        agreed(cx, o.win, &o.shell, d.path());
        match since {
            Since::Nothing => {}
            Since::Typed => type_draft(cx, &o, "two"),
            Since::Moved => {
                press(cx, &o, "value-panel-discard");
                select(cx, &o, 0, 1);
                type_draft(cx, &o, "one");
            }
        }
        let drafts = |cx: &mut TestAppContext| {
            let panel = o.shell.read_with(cx, |s, _| s.value_panel().clone());
            panel.read_with(cx, |p, _| p.drafts_total())
        };
        assert_eq!(drafts(cx), 1, "{since:?}");
        answer(cx, db.clone());
        let asks = present(cx, o.win, "discard-keep");
        assert_eq!(asks, since != Since::Nothing, "{since:?}");
        if asks {
            click_id(cx, o.win, "discard-keep");
            assert_eq!(drafts(cx), 1, "Keep keeps it: {since:?}");
        }
        let open = (o.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
        assert_eq!(open, (!asks).then_some(db), "{since:?}");
    }
}

#[gpui_kit::test]
fn sql_changed_after_the_discard_asks_again_when_no_draft_can_be_written(cx: &mut TestAppContext) {
    for typed in [false, true] {
        let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
        let db = app_sqlite(d.path());
        let l = script_launch(cx, None, &[], &[], &[]);
        // A file where the drafts folder goes makes every draft write fail.
        std::fs::write(AppPaths::in_dir(l.files.path()).drafts, "").unwrap();
        enter(cx, &l, &fx);
        act(cx, &l, |s, w, cx| s.open_connection_named("lite", w, cx));
        let tab = l.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        let set = |cx: &mut TestAppContext, sql: &str| {
            cx.update_window(l.win, |_, w, cx| {
                tab.update(cx, |t, cx| t.set_sql(sql, w, cx))
            })
            .unwrap();
            cx.run_until_parked();
        };
        set(cx, "SELECT 'one'");
        agreed(cx, l.win, &l.shell, d.path());
        if typed {
            set(cx, "SELECT 'two'");
        }
        answer(cx, db.clone());
        assert_eq!(present(cx, l.win, "discard-keep"), typed, "typed: {typed}");
        if typed {
            click_id(cx, l.win, "discard-keep");
            let sql = tab.read_with(cx, |t, cx| t.sql(cx));
            assert_eq!(sql, "SELECT 'two'", "Keep keeps it");
        }
        assert_eq!(file(cx, &l), (!typed).then_some(db), "typed: {typed}");
    }
}

// Opens the form of the open workspace's `lite` and types another name into it.
fn typed_form(cx: &mut TestAppContext, l: &ScriptLaunch) -> Entity<ConnectionForm> {
    act(cx, l, |s, w, cx| s.edit_connection("lite", w, cx));
    wait_real(cx, "the form", |cx| present(cx, l.win, "conn-name"));
    let form = (l.shell).read_with(cx, |s, _| s.connection_form().unwrap().clone());
    let name = form.read_with(cx, |f, _| f.input(Field::Name).clone());
    cx.update_window(l.win, |_, w, cx| {
        name.update(cx, |i, cx| i.set_value("renamed", w, cx))
    })
    .unwrap();
    assert!(form.read_with(cx, |f, cx| f.unsaved(cx)), "typed");
    form
}
const FORM_SAYS: &str = "drops unsaved changes in the connection form.";

#[gpui_kit::test]
fn a_late_open_file_asks_before_it_drops_a_typed_connection_form(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = prompted(cx, &fx);
    let form = typed_form(cx, &l);
    let db = app_sqlite(d.path());
    answer(cx, db.clone());
    let says = label_of(cx, l.win, "confirm-detail");
    assert_eq!(says, Some(format!("Opening a file {FORM_SAYS}")));
    click_id(cx, l.win, "discard-keep");
    assert!(form.read_with(cx, |f, cx| f.unsaved(cx)), "Keep keeps it");
    assert!(present(cx, l.win, "conn-name"), "still on screen");
    assert_eq!(file(cx, &l), None);
    act(cx, &l, |s, w, cx| s.open_requested(db.clone(), w, cx));
    click_id(cx, l.win, "discard-close");
    assert_eq!(file(cx, &l), Some(db));
    let form = (l.shell).read_with(cx, |s, _| s.connection_form().is_some());
    assert!(!form && !present(cx, l.win, "conn-name"), "it went with it");
}

#[gpui_kit::test]
fn a_workspace_switch_asks_before_it_drops_a_typed_connection_form(cx: &mut TestAppContext) {
    let (fx, other) = (fixture(T, ""), fixture("", ""));
    let l = script_launch(cx, None, &[], &[], &[]);
    enter(cx, &l, &fx);
    typed_form(cx, &l);
    let dir = other.ws.dir().to_path_buf();
    act(cx, &l, |s, w, cx| s.switch_workspace(dir, w, cx));
    let says = label_of(cx, l.win, "confirm-detail");
    assert_eq!(says, Some(format!("Switching workspaces {FORM_SAYS}")));
    assert_eq!(folder(cx, &l).as_deref(), Some(fx.ws.dir()));
}

#[gpui_kit::test]
fn a_connection_form_typed_in_after_the_discard_asks_again(cx: &mut TestAppContext) {
    let (fx, d) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let l = script_launch(cx, None, &[], &[], &[]);
    enter(cx, &l, &fx);
    stage(cx, &l);
    agreed(cx, l.win, &l.shell, d.path());
    typed_form(cx, &l);
    answer(cx, app_sqlite(d.path()));
    assert!(present(cx, l.win, "discard-keep"), "the form is asked");
    assert_eq!((edits(cx, &l), file(cx, &l)), (1, None));
}

// Opens the cell editor on t's second row and types into it without leaving it.
fn type_in_cell(cx: &mut TestAppContext, l: &ScriptLaunch) {
    let pane = (l.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    cx.update_window(l.win, |_, w, cx| {
        pane.update(cx, |p, cx| {
            assert!(p.begin_edit(1, 2, w, cx), "the editor opens");
            let editor = p.cell_editor().clone();
            editor.update(cx, |e, cx| e.set_value("typed", w, cx));
        })
    })
    .unwrap();
}

#[gpui_kit::test]
fn text_in_an_open_cell_editor_is_asked_about_and_kept(cx: &mut TestAppContext) {
    // Before any question, and after one was answered for the edit staged by then.
    for after_discard in [false, true] {
        let (fx, d) = (fixture(TWO, ""), tempfile::tempdir().unwrap());
        let db = app_sqlite(d.path());
        let l = script_launch(cx, None, &[], &[], &[]);
        enter(cx, &l, &fx);
        stage(cx, &l);
        if after_discard {
            agreed(cx, l.win, &l.shell, d.path());
            type_in_cell(cx, &l);
            answer(cx, db);
        } else {
            model(cx, &l).update(cx, |m, cx| m.revert_edits(cx));
            type_in_cell(cx, &l);
            act(cx, &l, |s, w, cx| s.open_requested(db, w, cx));
        }
        assert!(present(cx, l.win, "discard-keep"), "{after_discard}");
        click_id(cx, l.win, "discard-keep");
        let want = 1 + usize::from(after_discard);
        assert_eq!((edits(cx, &l), file(cx, &l)), (want, None), "it is staged");
    }
}
