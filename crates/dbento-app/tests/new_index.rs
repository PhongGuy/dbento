//! The New index dialog: its statement, its reasons, its keys and its hand-over.
use crate::support::{
    Opened, click_id, files_changed, label_of, launched, present, rewrite, tab_sql, wait_real,
};
use dbento_core::RelationRef;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, ElementId, InputEvent as _, MouseButton, MouseDownEvent, MouseUpEvent,
    TestAppContext, point, px,
};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, \"odd col\" TEXT);";

fn open_on(cx: &mut TestAppContext, o: &Opened, conn: &str, schema: &str) {
    let (shell, rel) = (o.shell.clone(), RelationRef::new(schema, "t"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.new_index(conn, rel, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
/// The dialog on `lite`'s table `t` with its columns loaded.
fn form(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    open_on(cx, &o, "lite", "main");
    ready(cx, &o);
    o
}
fn ready(cx: &mut TestAppContext, o: &Opened) {
    wait_real(cx, "the columns", |cx| {
        present(cx, o.win, "new-index-dialog") && !present(cx, o.win, "new-index-state")
    });
}
fn press(cx: &mut TestAppContext, o: &Opened, keys: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(keys, cx))
        .unwrap();
    cx.run_until_parked();
}
fn type_text(cx: &mut TestAppContext, o: &Opened, text: &str) {
    cx.update_window(o.win, |_, w, cx| w.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}
fn pick(cx: &mut TestAppContext, o: &Opened, row: usize, column: usize) {
    click_id(cx, o.win, ("new-index-column", row));
    click_id(cx, o.win, ("new-index-pick", column));
}
fn preview(cx: &mut TestAppContext, o: &Opened) -> String {
    label_of(cx, o.win, "new-index-preview").unwrap_or_default()
}
fn focused(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) -> bool {
    let id = id.into();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).focused() == Some(true)
    })
    .unwrap()
}
fn tabs(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.shell.read_with(cx, |s, _| s.tabs().len())
}
fn made(o: &Opened) -> bool {
    o.fx.count("SELECT count(*) FROM sqlite_master WHERE name = 'ix'") == 1
}

#[gpui_kit::test]
fn the_form_writes_the_statement_and_run_runs_it(cx: &mut TestAppContext) {
    let o = form(cx, "");
    assert_eq!(preview(cx, &o), "Give the index a name");
    type_text(cx, &o, "ix");
    assert_eq!(preview(cx, &o), "Pick a column");
    pick(cx, &o, 0, 2);
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (\"odd col\")");
    click_id(cx, o.win, "new-index-add");
    pick(cx, &o, 1, 1);
    click_id(cx, o.win, ("new-index-desc", 1usize));
    click_id(cx, o.win, "new-index-unique");
    let sql = "CREATE UNIQUE INDEX main.ix ON t (\"odd col\", name DESC)";
    assert_eq!(preview(cx, &o), sql);
    assert!(
        !present(cx, o.win, "new-index-method"),
        "SQLite has one kind"
    );
    click_id(cx, o.win, "new-index-run");
    wait_real(cx, "the index", |_| made(&o));
    assert!(!present(cx, o.win, "new-index-dialog"));
    assert_eq!((tabs(cx, &o), tab_sql(cx, &o)), (1, sql.to_owned()));
}

#[gpui_kit::test]
fn open_in_tab_does_not_run(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-open");
    assert_eq!(tab_sql(cx, &o), "CREATE INDEX main.ix ON t (id)");
    assert!(!present(cx, o.win, "new-index-dialog"));
    let model = o.model(cx);
    assert!(model.read_with(cx, |m, _| m.results().is_empty()));
    assert!(!made(&o));
}

#[gpui_kit::test]
fn a_blocked_form_hands_nothing_over(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    for id in ["new-index-run", "new-index-open"] {
        click_id(cx, o.win, id);
        assert_eq!(tabs(cx, &o), 0, "{id}");
        assert!(present(cx, o.win, "new-index-dialog"));
    }
    press(cx, &o, "secondary-enter");
    assert_eq!(tabs(cx, &o), 0);
}

#[gpui_kit::test]
fn enter_in_the_name_does_not_run_and_ctrl_enter_does(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    press(cx, &o, "enter");
    assert!(present(cx, o.win, "new-index-dialog"));
    assert_eq!(tabs(cx, &o), 0);
    press(cx, &o, "secondary-enter");
    wait_real(cx, "the index", |_| made(&o));
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn ctrl_enter_works_from_a_button_too(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    press(cx, &o, "tab");
    assert!(focused(cx, &o, ("new-index-column", 0usize)));
    press(cx, &o, "secondary-enter");
    wait_real(cx, "the index", |_| made(&o));
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn a_second_submit_finds_nothing(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        let dialog = shell.read(cx).new_index_dialog().expect("it is open");
        dialog.update(cx, |d, cx| {
            d.submit(true, w, cx);
            d.submit(true, w, cx);
        });
    })
    .unwrap();
    wait_real(cx, "the index", |_| made(&o));
    o.idle(cx);
    assert_eq!(tabs(cx, &o), 1);
}

#[gpui_kit::test]
fn focus_follows_the_rows(cx: &mut TestAppContext) {
    let o = form(cx, "");
    assert!(focused(cx, &o, "new-index-name"));
    press(cx, &o, "tab");
    assert!(focused(cx, &o, ("new-index-column", 0usize)));
    click_id(cx, o.win, "new-index-add");
    assert!(focused(cx, &o, ("new-index-column", 1usize)), "a new row");
    click_id(cx, o.win, "new-index-add");
    click_id(cx, o.win, ("new-index-remove", 1usize));
    assert!(
        focused(cx, &o, ("new-index-column", 1usize)),
        "the next row"
    );
    click_id(cx, o.win, ("new-index-remove", 1usize));
    assert!(
        focused(cx, &o, ("new-index-column", 0usize)),
        "the row before"
    );
    // Column, order and remove of row 0, then row 1's column.
    click_id(cx, o.win, "new-index-add");
    click_id(cx, o.win, "new-index-name");
    for _ in 0..4 {
        press(cx, &o, "tab");
    }
    assert!(focused(cx, &o, ("new-index-column", 1usize)));
}

#[gpui_kit::test]
fn escape_closes_and_a_click_outside_does_not(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    cx.update_window(o.win, |_, w, cx| {
        let position = point(px(8.), px(300.));
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position,
            modifiers: Default::default(),
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(preview(cx, &o), "Pick a column", "the name is still there");
    press(cx, &o, "escape");
    wait_real(cx, "the close", |cx| {
        !present(cx, o.win, "new-index-dialog")
    });
}

#[gpui_kit::test]
fn a_refused_hand_over_keeps_the_form_and_says_why(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    rewrite(&o.fx, "read_only = true", "");
    files_changed(cx, &o);
    click_id(cx, o.win, "new-index-run");
    assert_eq!(
        label_of(cx, o.win, "new-index-refused").as_deref(),
        Some("lite is now read-only, so nothing was opened.")
    );
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (id)");
    assert_eq!(tabs(cx, &o), 0);
}

#[gpui_kit::test]
fn a_refresh_while_the_columns_load_does_not_strand_the_form(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let (shell, rel) = (o.shell.clone(), RelationRef::new("main", "t"));
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.new_index("lite", rel, w, cx);
            let sidebar = s.sidebar().cloned().unwrap();
            sidebar.update(cx, |s, cx| s.refresh_quietly("lite", cx));
        })
    })
    .unwrap();
    ready(cx, &o);
}

#[gpui_kit::test]
fn a_later_refresh_does_not_empty_the_form(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    pick(cx, &o, 0, 0);
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    sidebar.update(cx, |s, cx| s.refresh_connection("lite", cx));
    assert!(!present(cx, o.win, "new-index-state"));
    assert_eq!(preview(cx, &o), "CREATE INDEX main.ix ON t (id)");
}

#[gpui_kit::test]
fn a_connection_that_cannot_take_it_gets_a_notice(cx: &mut TestAppContext) {
    let o = launched(cx, T, "read_only = true");
    open_on(cx, &o, "lite", "main");
    assert!(!present(cx, o.win, "new-index-dialog"));
    assert!(label_of(cx, o.win, "notice").is_some_and(|t| t.contains("lite is read-only")));
}

#[gpui_kit::test]
fn hidden_characters_show_in_the_preview(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "i\u{202e}x");
    pick(cx, &o, 0, 0);
    let shown = preview(cx, &o);
    assert!(
        !shown.contains('\u{202e}') && shown.contains("202"),
        "{shown}"
    );
}

#[gpui_kit::test]
fn other_engines_and_missing_connections_get_a_notice(cx: &mut TestAppContext) {
    let o = launched(cx, T, "");
    let duck = "[connections.duck]\nengine = \"duckdb\"\npath = \"data/d.duckdb\"\n";
    rewrite(&o.fx, "", duck);
    files_changed(cx, &o);
    for (conn, says) in [
        ("duck", "New index works on Postgres and SQLite so far"),
        ("gone", "gone is no longer in this workspace"),
    ] {
        open_on(cx, &o, conn, "main");
        assert!(!present(cx, o.win, "new-index-dialog"), "{conn}");
        let notice = label_of(cx, o.win, "notice").unwrap_or_default();
        assert!(notice.contains(says), "{conn}: {notice}");
    }
}

#[gpui_kit::test]
fn an_open_dialog_is_kept(cx: &mut TestAppContext) {
    let o = form(cx, "");
    type_text(cx, &o, "ix");
    open_on(cx, &o, "lite", "main");
    assert_eq!(preview(cx, &o), "Pick a column", "the name is still there");
}

#[gpui_kit::test]
fn a_name_with_outer_spaces_warns_and_still_runs(cx: &mut TestAppContext) {
    let o = form(cx, "");
    pick(cx, &o, 0, 0);
    click_id(cx, o.win, "new-index-name");
    type_text(cx, &o, "ix");
    assert!(!present(cx, o.win, "new-index-warning"));
    type_text(cx, &o, " ");
    assert_eq!(
        label_of(cx, o.win, "new-index-warning").as_deref(),
        Some("This name starts or ends with a space")
    );
    assert_eq!(preview(cx, &o), "CREATE INDEX main.\"ix \" ON t (id)");
    click_id(cx, o.win, "new-index-open");
    assert_eq!(tabs(cx, &o), 1);
}
