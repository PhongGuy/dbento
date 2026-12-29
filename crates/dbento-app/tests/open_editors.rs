//! Text typed in a cell or field editor that is still open counts as work: every path that
//! closes its tab stages it, or keeps it open and asks when it cannot be staged.
use crate::late_open::agreed;
use crate::support::{
    LONG, Opened, app_sqlite, click_id, fixture, label_of, launched, present, wait_real,
};
use dbento_app::shell::Shell;
use dbento_core::{EditValue, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, TestAppContext, Window};
use std::path::Path;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
                 INSERT INTO t VALUES (1, 'b', x'01'), (2, 'a', NULL);";
const T_SQL: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

/// The ways out that ask before the tabs go.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    File,
    Switch,
    Tab,
    Tabs,
    Window,
}
const WAYS: [Way; 5] = [Way::File, Way::Switch, Way::Tab, Way::Tabs, Way::Window];

impl Way {
    fn verb(self) -> &'static str {
        match self {
            Way::File => "Opening a file",
            Way::Switch => "Switching workspaces",
            Way::Tab | Way::Tabs => "Closing the tab",
            Way::Window => "Closing Dbento",
        }
    }
}

fn act(
    cx: &mut TestAppContext,
    o: &Opened,
    f: impl FnOnce(&mut Shell, &mut Window, &mut Context<Shell>),
) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| shell.update(cx, |s, cx| f(s, w, cx)))
        .unwrap();
    cx.run_until_parked();
}
fn leave(cx: &mut TestAppContext, o: &Opened, way: Way, db: &Path, other: &Path) {
    let (db, other) = (db.to_path_buf(), other.to_path_buf());
    act(cx, o, |s, w, cx| match way {
        Way::File => s.open_requested(db, w, cx),
        Way::Switch => s.switch_workspace(other, w, cx),
        Way::Tab => s.close_tab_at(0, w, cx),
        Way::Tabs => s.close_tabs_except(None, w, cx),
        Way::Window => s.title_close(w, cx),
    });
}
fn browsing(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    o
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
// Opens the record view's field of result column `col` and types `text` over its value.
fn type_in_field(cx: &mut TestAppContext, o: &Opened, col: usize, text: &str) {
    click_id(cx, o.win, "row-view-expand");
    click_id(cx, o.win, ("record-value", col));
    type_text(cx, o, text);
}
// Opens the cell editor on (row 0, name) and types into it.
fn type_in_cell(cx: &mut TestAppContext, o: &Opened) {
    let pane = (o.shell).read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
    cx.update_window(o.win, |_, w, cx| {
        let opens = pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx));
        assert!(opens, "the cell editor opens");
    })
    .unwrap();
    type_text(cx, o, "typed");
}
// The open record field and its text.
fn field(cx: &mut TestAppContext, o: &Opened) -> Option<(usize, String)> {
    o.shell.read_with(cx, |s, cx| {
        let pane = s.tab()?.read(cx).results_pane().read(cx);
        let form = pane.record_form().read(cx);
        let text = form.editor().read(cx).value().to_string();
        form.editing().map(|col| (col, text))
    })
}
// Whether what held the editor is gone: its tab, its workspace or its window.
fn left(cx: &mut TestAppContext, o: &Opened) -> bool {
    if !cx.update(|cx| cx.windows().contains(&o.win)) {
        return true;
    }
    o.shell.read_with(cx, |s, _| s.tabs().is_empty())
}

#[gpui_kit::test]
fn a_field_that_cannot_be_staged_is_asked_about_and_keep_keeps_it_open(cx: &mut TestAppContext) {
    let (other, d) = (fixture("", ""), tempfile::tempdir().unwrap());
    let db = app_sqlite(d.path());
    for way in WAYS {
        let o = browsing(cx, "");
        type_in_field(cx, &o, 2, "zz");
        leave(cx, &o, way, &db, other.ws.dir());
        assert!(!left(cx, &o), "{way:?} waits for the answer");
        let says = label_of(cx, o.win, "confirm-detail").unwrap_or_default();
        let want = format!(
            "{} drops text in an open field that cannot be staged.",
            way.verb()
        );
        assert_eq!(says, want, "{way:?}");
        click_id(cx, o.win, "discard-keep");
        assert_eq!(field(cx, &o), Some((2, "zz".into())), "{way:?} keeps it");
        assert!(present(cx, o.win, "record-editor"), "{way:?} shows it");
        leave(cx, &o, way, &db, other.ws.dir());
        click_id(cx, o.win, "discard-close");
        wait_real(cx, &format!("{way:?} to close"), |cx| left(cx, &o));
    }
}

#[gpui_kit::test]
fn a_field_that_cannot_be_staged_asks_again_after_the_discard_only_when_new(
    cx: &mut TestAppContext,
) {
    for new in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let db = app_sqlite(d.path());
        let o = browsing(cx, "");
        type_in_field(cx, &o, 2, "zz");
        agreed(cx, o.win, &o.shell, d.path());
        if new {
            let form = (o.shell).read_with(cx, |s, cx| {
                let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
                pane.record_form().clone()
            });
            let editor = form.read_with(cx, |f, _| f.editor().clone());
            cx.update_window(o.win, |_, w, cx| {
                editor.update(cx, |e, cx| e.set_value("yy", w, cx))
            })
            .unwrap();
        }
        let picked = db.clone();
        cx.simulate_path_prompt_response(move |_| Some(vec![picked]));
        cx.run_until_parked();
        assert_eq!(present(cx, o.win, "discard-keep"), new, "new: {new}");
        let open = (o.shell).read_with(cx, |s, _| s.file().map(|f| f.path.clone()));
        assert_eq!(open, (!new).then_some(db), "new: {new}");
        if new {
            click_id(cx, o.win, "discard-keep");
            assert_eq!(field(cx, &o), Some((2, "yy".into())), "Keep keeps it");
        }
    }
}

#[gpui_kit::test]
fn text_in_an_open_editor_is_staged_and_asked_about(cx: &mut TestAppContext) {
    let (other, d) = (fixture("", ""), tempfile::tempdir().unwrap());
    let db = app_sqlite(d.path());
    for way in WAYS {
        for record in [false, true] {
            let o = browsing(cx, "");
            if record {
                type_in_field(cx, &o, 1, "typed");
            } else {
                type_in_cell(cx, &o);
            }
            leave(cx, &o, way, &db, other.ws.dir());
            let at = format!("{way:?}, record: {record}");
            assert!(!left(cx, &o), "{at} waits for the answer");
            let says = label_of(cx, o.win, "confirm-detail");
            assert_eq!(says, Some(format!("{} drops them.", way.verb())), "{at}");
            click_id(cx, o.win, "discard-keep");
            let m = o.model(cx);
            let cell = m.read_with(cx, |m, _| m.edits().cell(0, 1).cloned());
            assert_eq!(cell, Some(EditValue::Text("typed".into())), "{at}");
        }
    }
}

#[gpui_kit::test]
fn closing_the_other_tabs_leaves_the_kept_tabs_editor_open(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    act(cx, &o, |s, w, cx| s.open_connection(0, w, cx));
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    type_in_cell(cx, &o);
    act(cx, &o, |s, w, cx| {
        s.close_tabs_except(s.active(), w, cx);
    });
    let (tabs, editing) = o.shell.read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        (s.tabs().len(), pane.editing().is_some())
    });
    assert_eq!((tabs, editing), (1, true), "nothing is asked or staged");
}

#[gpui_kit::test]
fn closing_all_tabs_names_the_running_statements_and_keep_keeps_them(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    act(cx, &o, |s, w, cx| s.open_connection(0, w, cx));
    o.run(cx, LONG);
    // The SQL counts as saved, so only the running statement can raise the question.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |t, cx| t.mark_saved(cx));
    let m = o.model(cx);
    wait_real(cx, "the statement", |cx| {
        m.read_with(cx, |m, _| m.running())
    });
    act(cx, &o, |s, w, cx| s.close_tabs_except(None, w, cx));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Closing the tab cancels the statement running in Query 1.")
    );
    click_id(cx, o.win, "discard-keep");
    assert!(m.read_with(cx, |m, _| m.running()), "Keep cancels nothing");
    act(cx, &o, |s, w, cx| s.close_tabs_except(None, w, cx));
    click_id(cx, o.win, "discard-close");
    assert!(left(cx, &o), "Discard closes it");
}

#[gpui_kit::test]
fn a_window_close_settles_the_transaction_before_the_open_editor(cx: &mut TestAppContext) {
    let o = launched(cx, T, "transaction_mode = \"manual\"");
    act(cx, &o, |s, w, cx| s.open_connection(0, w, cx));
    o.run(cx, "UPDATE t SET name = 'x' WHERE id = 2");
    o.idle(cx);
    let open = o.model(cx);
    assert!(open.read_with(cx, |m, _| m.txn().open()));
    // Its text is no loss, so the question after the transaction is about the editor alone.
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    tab.update(cx, |t, cx| t.mark_saved(cx));
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    type_in_field(cx, &o, 2, "zz");
    act(cx, &o, |s, w, cx| s.title_close(w, cx));
    wait_real(cx, "the transaction question", |cx| {
        present(cx, o.win, "txn-ask-rollback")
    });
    click_id(cx, o.win, "txn-ask-rollback");
    wait_real(cx, "the second question", |cx| {
        present(cx, o.win, "discard-keep")
    });
    click_id(cx, o.win, "discard-keep");
    assert_eq!(field(cx, &o), Some((2, "zz".into())));
}
