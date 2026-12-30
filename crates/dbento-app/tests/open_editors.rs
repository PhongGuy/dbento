//! Text typed in a cell or field editor that is still open counts as work: every path that
//! closes its tab stages it, or keeps it open and asks when it cannot be staged.
use crate::late_open::agreed;
use crate::support::filter::FIELD;
use crate::support::{
    LONG, Opened, app_sqlite, click_id, file_opened, fixture, label_of, launched, present,
    wait_real,
};
use dbento_app::record_form::RecordForm;
use dbento_app::shell::Shell;
use dbento_app::staged::GridRow;
use dbento_core::{EditValue, RelationKind, RelationRef};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Context, Entity, TestAppContext, Window};
use std::path::Path;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic BLOB); \
                 INSERT INTO t VALUES (1, 'b', x'01'), (2, 'a', NULL);";
pub(crate) const T_SQL: &str = "SELECT *\nFROM main.t\nORDER BY id ASC";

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
pub(crate) fn type_in_field(cx: &mut TestAppContext, o: &Opened, col: usize, text: &str) {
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
pub(crate) fn field(cx: &mut TestAppContext, o: &Opened) -> Option<(usize, String)> {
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
            assert_eq!(says, Some(format!("{} drops it.", way.verb())), "{at}");
            click_id(cx, o.win, "discard-keep");
            let m = o.model(cx);
            let cell = m.read_with(cx, |m, _| m.edits().cell(0, 1).cloned());
            assert_eq!(cell, Some(EditValue::Text("typed".into())), "{at}");
        }
    }
}

// Types `text` in the filter field of result column `col` without running it.
fn type_filter(cx: &mut TestAppContext, o: &Opened, (col, name): (usize, &str), text: &str) {
    click_id(cx, o.win, (FIELD, col));
    type_text(cx, o, text);
    assert_eq!(filter_text(cx, o, name), text, "typed");
}
fn filter_text(cx: &mut TestAppContext, o: &Opened, name: &str) -> String {
    o.model(cx)
        .read_with(cx, |m, _| m.column_field(name).0.to_owned())
}

#[gpui_kit::test]
fn a_filter_typed_but_not_run_is_not_asked_about(cx: &mut TestAppContext) {
    let (other, d) = (fixture("", ""), tempfile::tempdir().unwrap());
    let db = app_sqlite(d.path());
    // The second text is one its column does not take.
    for (at, text) in [((1, "name"), "ann"), ((0, "id"), "abc")] {
        for way in WAYS {
            let o = browsing(cx, "");
            type_filter(cx, &o, at, text);
            leave(cx, &o, way, &db, other.ws.dir());
            let gone = left(cx, &o);
            let asks = !gone && present(cx, o.win, "discard-keep");
            assert!(!asks, "{way:?} asks about {text}");
            wait_real(cx, &format!("{way:?} to close"), |cx| left(cx, &o));
        }
    }
}

#[gpui_kit::test]
fn an_open_cell_editor_beside_a_typed_filter_still_asks(cx: &mut TestAppContext) {
    let (other, d) = (fixture("", ""), tempfile::tempdir().unwrap());
    let db = app_sqlite(d.path());
    for way in WAYS {
        let o = browsing(cx, "");
        type_filter(cx, &o, (1, "name"), "ann");
        type_in_cell(cx, &o);
        leave(cx, &o, way, &db, other.ws.dir());
        assert!(!left(cx, &o), "{way:?} waits for the answer");
        let says = label_of(cx, o.win, "confirm-detail");
        let want = format!("{} drops it.", way.verb());
        assert_eq!(says, Some(want), "{way:?} names the edit alone");
        click_id(cx, o.win, "discard-keep");
        let cell = (o.model(cx)).read_with(cx, |m, _| m.edits().cell(0, 1).cloned());
        assert_eq!(cell, Some(EditValue::Text("typed".into())), "{way:?}");
        assert_eq!(filter_text(cx, &o, "name"), "ann", "{way:?} keeps it");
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

// Focus events reach listeners only in an active window, as the app's is when clicked.
pub(crate) fn clicked(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = browsing(cx, extra);
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    cx.run_until_parked();
    o
}
pub(crate) fn inspector_form(cx: &mut TestAppContext, o: &Opened) -> Entity<RecordForm> {
    (o.shell).read_with(cx, |s, cx| s.inspector().read(cx).form().unwrap().clone())
}
// Selects table row 0 and types text that cannot be staged into the inspector's `pic`.
pub(crate) fn type_in_inspector(cx: &mut TestAppContext, o: &Opened) {
    type_in_inspector_on(cx, o, 0);
}
// As `type_in_inspector`, on table row `row`.
fn type_in_inspector_on(cx: &mut TestAppContext, o: &Opened, row: usize) {
    click_id(cx, o.win, "inspector-toggle");
    let table = (o.shell).read_with(cx, |s, cx| {
        let pane = s.tab().unwrap().read(cx).results_pane().read(cx);
        pane.table().clone()
    });
    table.update(cx, |t, cx| t.set_selected_cell(row, 1, cx));
    cx.run_until_parked();
    click_id(cx, o.win, ("inspector-value", 2usize));
    type_text(cx, o, "zz");
}
pub(crate) fn inspected(cx: &mut TestAppContext, o: &Opened) -> Option<(usize, String)> {
    inspector_form(cx, o).read_with(cx, |f, cx| {
        let text = f.editor().read(cx).value().to_string();
        f.editing().map(|col| (col, text))
    })
}
pub(crate) fn staged(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.model(cx).read_with(cx, |m, _| m.edits().len())
}
pub(crate) const DROPPED: &str = "The text typed in \"pic\" was dropped because its rows changed.";
pub(crate) const BAD: &str = "bytes are written as \\x and hex digits";

// Clicks `way`, which closes the tab whose field holds text that cannot be staged.
fn asks_on_click(cx: &mut TestAppContext, way: &'static str) {
    let o = clicked(cx, "");
    let other = fixture("", "");
    if way == "title-workspace" {
        // The other workspace is a recent one once it was open.
        for dir in [other.ws.dir(), o.fx.ws.dir()] {
            let dir = dir.to_path_buf();
            act(cx, &o, |s, w, cx| s.switch_workspace(dir, w, cx));
        }
        act(cx, &o, |s, w, cx| {
            while !s.tabs().is_empty() {
                s.close_tab_at(0, w, cx);
            }
        });
        o.open_relation(cx, "t", RelationKind::Table);
        o.wait_browse(cx, T_SQL);
    }
    type_in_field(cx, &o, 2, "zz");
    match way {
        "tab-close" => click_id(cx, o.win, ("tab-close", 0usize)),
        "title-workspace" => {
            click_id(cx, o.win, "title-workspace");
            click_id(cx, o.win, ("title-workspace-recent", 0usize));
        }
        _ => {
            click_id(cx, o.win, "tab-new");
            cx.update_window(o.win, |_, w, cx| w.right_click(("tab", 1usize), cx))
                .unwrap();
            cx.run_until_parked();
            click_id(cx, o.win, way);
        }
    }
    assert!(present(cx, o.win, "discard-keep"), "{way} asks");
    click_id(cx, o.win, "discard-keep");
    if way == "tab-menu-close-others" {
        click_id(cx, o.win, ("tab", 0usize));
    }
    assert_eq!(field(cx, &o), Some((2, "zz".into())), "{way}");
    let says = label_of(cx, o.win, "record-error");
    assert_eq!(says.as_deref(), Some(BAD), "{way}: the field says why");
}

#[gpui_kit::test]
fn the_close_button_asks_about_text_that_cannot_be_staged(cx: &mut TestAppContext) {
    asks_on_click(cx, "tab-close");
}

#[gpui_kit::test]
fn close_others_asks_about_text_that_cannot_be_staged(cx: &mut TestAppContext) {
    asks_on_click(cx, "tab-menu-close-others");
}

#[gpui_kit::test]
fn the_title_workspace_menu_asks_about_text_that_cannot_be_staged(cx: &mut TestAppContext) {
    asks_on_click(cx, "title-workspace");
}

#[gpui_kit::test]
fn text_that_cannot_be_staged_waits_through_another_tab_or_view(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let kept = Some((2, "zz".to_owned()));
    click_id(cx, o.win, "tab-new");
    // The inspector follows the new tab, and the old one still asks for the text.
    act(cx, &o, |s, w, cx| s.close_tab_at(0, w, cx));
    assert!(present(cx, o.win, "discard-keep"), "the hidden text asks");
    click_id(cx, o.win, "discard-keep");
    click_id(cx, o.win, ("tab", 0usize));
    assert_eq!(inspected(cx, &o), kept);
    assert_eq!(label_of(cx, o.win, "inspector-error").as_deref(), Some(BAD));

    let o = clicked(cx, "");
    type_in_field(cx, &o, 2, "zz");
    click_id(cx, o.win, "row-view-expand");
    click_id(cx, o.win, "row-view-expand");
    assert_eq!(field(cx, &o), kept, "the grid and back");
}

#[gpui_kit::test]
fn a_run_behind_the_inspectors_back_drops_the_text_it_held(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_inspector(cx, &o);
    let m = o.model(cx);
    click_id(cx, o.win, "tab-new");
    let run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| m.run(T_SQL.into(), cx));
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && !m.running())
    });
    click_id(cx, o.win, ("tab", 0usize));
    assert_eq!(inspected(cx, &o), None);
    assert_eq!(staged(cx, &o), 0);
}

fn stages_nothing_after_a_later_run(cx: &mut TestAppContext, switch: bool) {
    // Without a type, the row's own value decides whether text is read as bytes.
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, pic); \
                 INSERT INTO t VALUES (1, 'b', x'01');";
    let o = launched(cx, setup, "");
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, T_SQL);
    cx.update_window(o.win, |_, w, _| w.activate_window())
        .unwrap();
    type_in_inspector(cx, &o);
    assert_eq!(inspected(cx, &o), Some((2, "zz".into())), "typed");
    let m = o.model(cx);
    click_id(cx, o.win, "tab-new");
    assert_eq!(
        m.read_with(cx, |m, _| m.edits().len()),
        0,
        "it cannot be staged yet"
    );
    rusqlite::Connection::open(o.fx.dir.path().join("data/app.db"))
        .unwrap()
        .execute("UPDATE t SET pic = 'text'", [])
        .unwrap();
    let run = m.read_with(cx, |m, _| m.run_id());
    m.update(cx, |m, cx| m.run(T_SQL.into(), cx));
    wait_real(cx, "the run", |cx| {
        m.read_with(cx, |m, _| m.run_id() != run && !m.running())
    });
    let other = fixture("", "");
    let dir = other.ws.dir().to_path_buf();
    act(cx, &o, |s, w, cx| {
        if switch {
            s.switch_workspace(dir, w, cx);
        } else {
            s.close_tab_at(0, w, cx);
        }
    });
    let staged = m.read_with(cx, |m, _| m.edits().len());
    assert_eq!(staged, 0, "nothing is staged, switch: {switch}");
    let asks = present(cx, o.win, "discard-keep");
    assert!(!asks, "nothing is left to ask about, switch: {switch}");
}

#[gpui_kit::test]
fn closing_a_tab_stages_no_held_text_on_the_row_of_a_later_run(cx: &mut TestAppContext) {
    stages_nothing_after_a_later_run(cx, false);
}

#[gpui_kit::test]
fn a_switch_stages_no_held_text_on_the_row_of_a_later_run(cx: &mut TestAppContext) {
    stages_nothing_after_a_later_run(cx, true);
}

fn frees_the_held_form(cx: &mut TestAppContext, switch: bool) {
    let o = clicked(cx, "");
    click_id(cx, o.win, "tab-new");
    click_id(cx, o.win, ("tab", 0usize));
    type_in_inspector(cx, &o);
    let form = inspector_form(cx, &o).downgrade();
    let other = fixture("", "");
    let dir = other.ws.dir().to_path_buf();
    act(cx, &o, |s, w, cx| {
        if switch {
            s.switch_workspace(dir, w, cx);
        } else {
            s.close_tab_at(0, w, cx);
        }
    });
    click_id(cx, o.win, "discard-close");
    // The last drawn frame may still hold the form.
    assert!(!present(cx, o.win, "discard-close"), "answered");
    assert!(form.upgrade().is_none(), "switch: {switch}");
}

#[gpui_kit::test]
fn a_closed_tabs_form_leaves_the_inspector_with_it(cx: &mut TestAppContext) {
    frees_the_held_form(cx, false);
}

#[gpui_kit::test]
fn a_closed_workspaces_form_leaves_the_inspector_with_it(cx: &mut TestAppContext) {
    frees_the_held_form(cx, true);
}

#[gpui_kit::test]
fn a_second_field_opens_only_once_the_first_can_be_staged(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_field(cx, &o, 2, "zz");
    click_id(cx, o.win, ("record-value", 1usize));
    assert_eq!(field(cx, &o), Some((2, "zz".into())), "the first stays");
    assert_eq!(label_of(cx, o.win, "record-error").as_deref(), Some(BAD));
    // The keys are back in it, so Escape gives it up and the other field opens.
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(field(cx, &o), None);
    click_id(cx, o.win, ("record-value", 1usize));
    assert_eq!(field(cx, &o), Some((1, "b".into())));
    assert_eq!(staged(cx, &o), 0, "and nothing landed in either");
}

#[gpui_kit::test]
fn text_stays_on_its_row_and_goes_with_its_run(cx: &mut TestAppContext) {
    for way in ["row", "sort", "filter"] {
        for record in [false, true] {
            let o = clicked(cx, "");
            if record {
                type_in_field(cx, &o, 2, "zz");
            } else {
                type_in_inspector(cx, &o);
            }
            let m = o.model(cx);
            let run = m.read_with(cx, |m, _| m.run_id());
            match way {
                "row" if record => click_id(cx, o.win, "record-next"),
                "row" => click_id(cx, o.win, "cell-1-0"),
                "sort" => m.update(cx, |m, cx| {
                    m.set_sort(Some(dbento_core::Sort::new("name", false)), cx);
                }),
                _ => m.update(cx, |m, cx| {
                    m.apply_filter("id = 2", cx);
                }),
            }
            if way != "row" {
                wait_real(cx, "the run", |cx| {
                    m.read_with(cx, |m, _| m.run_id() != run && !m.running())
                });
            }
            let open = if record {
                field(cx, &o)
            } else {
                inspected(cx, &o)
            };
            let says = label_of(cx, o.win, "notice");
            let (kept, notice) = match way {
                "row" => (Some((2, "zz".to_owned())), None),
                _ => (None, Some(DROPPED.to_owned())),
            };
            assert_eq!((open, says), (kept, notice), "{way}, record: {record}");
            assert_eq!(staged(cx, &o), 0, "{way}, record: {record}");
        }
    }
}

#[gpui_kit::test]
fn a_save_leaves_text_that_cannot_be_staged_in_its_field(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    type_in_field(cx, &o, 1, "typed");
    click_id(cx, o.win, ("record-value", 2usize));
    type_text(cx, &o, "zz");
    click_id(cx, o.win, "save-edits");
    wait_real(cx, "the apply prompt", |cx| {
        present(cx, o.win, "apply-commit")
    });
    assert_eq!(field(cx, &o), Some((2, "zz".into())));
    o.model(cx).update(cx, |m, cx| m.rollback(cx));
}

#[gpui_kit::test]
fn disconnecting_names_a_field_that_goes_with_the_new_rows(cx: &mut TestAppContext) {
    // The new row comes first in the grid, so row 1 is a loaded one.
    for row in [0, 1] {
        let o = clicked(cx, "");
        let m = o.model(cx);
        let new = m.update(cx, |m, cx| m.duplicate_row(GridRow::Loaded(0), cx));
        assert_eq!(new, Some(0), "a new row is staged");
        cx.run_until_parked();
        type_in_inspector_on(cx, &o, row);
        let kept = Some((2, "zz".to_owned()));
        let disconnect = |cx: &mut TestAppContext| {
            act(cx, &o, |s, w, cx| s.disconnect("lite", w, cx));
            wait_real(cx, "the question", |cx| present(cx, o.win, "discard-keep"));
        };
        disconnect(cx);
        assert_eq!(
            label_of(cx, o.win, "confirm-detail").as_deref(),
            Some(
                "Disconnecting drops it. Disconnecting drops text in an open field that cannot \
                 be staged."
            ),
            "row {row}"
        );
        click_id(cx, o.win, "discard-keep");
        assert_eq!(inspected(cx, &o), kept, "row {row}: Keep");
        assert_eq!(staged(cx, &o), 1, "row {row}: Keep");
        disconnect(cx);
        click_id(cx, o.win, "discard-close");
        assert_eq!(inspected(cx, &o), None, "row {row}: Discard");
        assert_eq!(staged(cx, &o), 0, "row {row}: Discard");
    }
}

#[gpui_kit::test]
fn disconnecting_keeps_a_field_open_when_no_row_goes(cx: &mut TestAppContext) {
    let o = clicked(cx, "");
    let m = o.model(cx);
    assert!(
        m.update(cx, |m, cx| m.stage_cell(1, 1, "q", cx)),
        "the cell stages"
    );
    type_in_inspector(cx, &o);
    act(cx, &o, |s, w, cx| s.disconnect("lite", w, cx));
    wait_real(cx, "the question", |cx| present(cx, o.win, "discard-keep"));
    assert_eq!(
        label_of(cx, o.win, "confirm-detail").as_deref(),
        Some("Disconnecting drops it.")
    );
    click_id(cx, o.win, "discard-close");
    assert_eq!(staged(cx, &o), 0);
    assert_eq!(inspected(cx, &o), Some((2, "zz".into())), "its text stays");
}

// Unlock counts typed text as Disconnect does, but a locked file never has any.
#[gpui_kit::test]
fn a_locked_file_opens_no_editor_that_unlock_could_drop(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let db = d.path().join("t.sqlite");
    let made = rusqlite::Connection::open(&db).unwrap();
    made.execute_batch(T).unwrap();
    drop(made);
    let o = file_opened(cx, &std::fs::canonicalize(&db).unwrap());
    let rel = RelationRef::new("main", "t");
    cx.update_window(o.win, |_, w, cx| {
        (o.shell).update(cx, |s, cx| {
            s.open_relation(0, &rel, RelationKind::Table, w, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    let m = tab.read_with(cx, |t, _| t.model().clone());
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
    let pane = tab.read_with(cx, |t, _| t.results_pane().clone());
    let form = pane.read_with(cx, |p, _| p.record_form().clone());
    let opens = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            let cell = pane.update(cx, |p, cx| p.begin_edit(0, 2, w, cx));
            (cell, form.update(cx, |f, cx| f.begin_edit(1, w, cx)))
        })
        .unwrap()
    };
    assert_eq!(opens(cx), (false, false), "locked");
    click_id(cx, o.win, "unlock-file");
    assert!(!present(cx, o.win, "discard-keep"), "nothing to ask about");
    wait_real(cx, "the unlock", |cx| {
        m.read_with(cx, |m, _| m.read_only() == Some(false))
    });
    cx.run_until_parked();
    assert_eq!(opens(cx), (true, true), "unlocked, both open");
}
