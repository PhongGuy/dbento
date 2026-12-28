//! The ways into New index: the explorer's menus, the palette and Shift+F10.
use crate::support::{Opened, click_id, label_of, launched, present, wait_real};
use dbento_app::explorer::{connection_id, part_id};
use dbento_app::palette::PaletteCommand;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext};

const T: &str = "CREATE TABLE a(x PRIMARY KEY); CREATE INDEX a_x ON a(x); CREATE TABLE b(x); \
                 CREATE VIEW v AS SELECT x FROM a;";
// Rows: main, tables, a, b, views, v.
const A: usize = 2;
const B: usize = 3;
const V: usize = 5;

fn tree(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    (0usize..)
        .map_while(|i| label_of(cx, o.win, ("tree-row", i)))
        .collect()
}
fn expanded(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "the tables", |cx| tree(cx, &o).len() == 6);
    o
}
fn right(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(o.win, |_, w, cx| w.right_click(id, cx))
        .unwrap();
    cx.run_until_parked();
}
fn press(cx: &mut TestAppContext, o: &Opened, keys: &str) {
    cx.update_window(o.win, |_, w, cx| w.press(keys, cx))
        .unwrap();
    cx.run_until_parked();
}
fn palette(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.run_palette_command(PaletteCommand::NewIndex, w, cx)
        })
    })
    .unwrap();
    cx.run_until_parked();
}
fn dialog(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "new-index-dialog")
}
fn notice(cx: &mut TestAppContext, o: &Opened) -> String {
    label_of(cx, o.win, "notice").unwrap_or_default()
}

#[gpui_kit::test]
fn a_tables_menu_opens_the_dialog(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    right(cx, &o, ("tree-row", B));
    click_id(cx, o.win, "tree-menu-new-index");
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.b"));
}

#[gpui_kit::test]
fn the_indexes_folder_opens_it_for_its_table(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-toggle", A));
    let folder =
        |cx: &mut TestAppContext| tree(cx, &o).iter().position(|r| r == "lite.main.a/indexes");
    wait_real(cx, "the folder", |cx| folder(cx).is_some());
    let row = folder(cx).unwrap();
    right(cx, &o, ("tree-row", row));
    click_id(cx, o.win, "tree-menu-new-index");
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.a"));
}

#[gpui_kit::test]
fn a_read_only_connection_greys_it_out_and_the_palette_says_why(cx: &mut TestAppContext) {
    let o = expanded(cx, "read_only = true");
    right(cx, &o, ("tree-row", B));
    assert!(present(cx, o.win, "tree-menu-new-index"));
    click_id(cx, o.win, "tree-menu-new-index");
    assert_eq!(dialog(cx, &o), None);
    press(cx, &o, "escape");
    click_id(cx, o.win, ("tree-row", B));
    palette(cx, &o);
    assert_eq!(dialog(cx, &o), None);
    assert!(notice(cx, &o).contains("lite is read-only"));
}

#[gpui_kit::test]
fn the_palette_acts_on_the_selection(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-row", V));
    palette(cx, &o);
    assert_eq!(dialog(cx, &o), None, "a view takes no index");
    assert!(notice(cx, &o).contains("Select a table in the explorer first"));
    click_id(cx, o.win, ("tree-row", A));
    palette(cx, &o);
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.a"));
}

#[gpui_kit::test]
fn a_row_inside_a_table_is_not_the_table(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-toggle", A));
    let at = |cx: &mut TestAppContext, name: &str| tree(cx, &o).iter().position(|r| r == name);
    wait_real(cx, "the folders", |cx| {
        at(cx, "lite.main.a/indexes").is_some()
    });
    let refused = |cx: &mut TestAppContext, what: &str| {
        palette(cx, &o);
        assert_eq!(dialog(cx, &o), None, "{what}");
        assert!(
            notice(cx, &o).contains("Select a table in the explorer first"),
            "{what}"
        );
    };
    // Nothing is selected yet, and a click on a column selects nothing.
    let column = at(cx, "lite.main.a.x").unwrap();
    click_id(cx, o.win, ("tree-row", column));
    refused(cx, "a column");
    for folder in ["lite.main.a/keys", "lite.main.a/indexes"] {
        let row = at(cx, folder).unwrap();
        let rows = tree(cx, &o).len();
        click_id(cx, o.win, ("tree-toggle", row));
        wait_real(cx, folder, |cx| tree(cx, &o).len() > rows);
        click_id(cx, o.win, ("tree-row", row + 1));
        refused(cx, folder);
    }
    let folder = at(cx, "lite.main.a/indexes").unwrap();
    click_id(cx, o.win, ("tree-row", folder));
    palette(cx, &o);
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.a"));
}

#[gpui_kit::test]
fn the_palette_names_the_engines_it_works_on(cx: &mut TestAppContext) {
    let duck = "\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/x.duckdb\"";
    let o = launched(cx, T, duck);
    click_id(cx, o.win, connection_id("duck"));
    palette(cx, &o);
    assert!(notice(cx, &o).contains("New index works on Postgres and SQLite so far"));
}

#[gpui_kit::test]
fn shift_f10_opens_the_selected_rows_menu(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-row", B));
    press(cx, &o, "shift-f10");
    click_id(cx, o.win, "tree-menu-new-index");
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.b"));
}

#[gpui_kit::test]
fn shift_f10_on_a_connection_opens_its_menu(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, connection_id("lite"));
    press(cx, &o, "shift-f10");
    assert!(present(cx, o.win, "menu-edit"));
    assert!(!present(cx, o.win, "tree-menu-new-index"));
}

#[gpui_kit::test]
fn the_keyboard_menu_ignores_an_earlier_right_click(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-row", B));
    right(cx, &o, ("tree-row", V));
    press(cx, &o, "escape");
    // Down moves the selection from b to the views folder; Up brings it back.
    press(cx, &o, "down");
    press(cx, &o, "up");
    press(cx, &o, "shift-f10");
    click_id(cx, o.win, "tree-menu-new-index");
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.b"));
}

#[gpui_kit::test]
fn a_selected_table_that_is_filtered_out_is_not_the_target(cx: &mut TestAppContext) {
    let o = expanded(cx, "");
    click_id(cx, o.win, ("tree-row", B));
    let sidebar = o.shell.read_with(cx, |s, _| s.sidebar().cloned().unwrap());
    let filter = |cx: &mut TestAppContext, text: &'static str| {
        let input = sidebar.read_with(cx, |s, _| s.filter_state().clone());
        cx.update_window(o.win, |_, w, cx| {
            input.update(cx, |input, cx| input.set_value(text, w, cx));
        })
        .unwrap();
        cx.run_until_parked();
    };
    filter(cx, "v");
    wait_real(cx, "the filter", |cx| {
        !tree(cx, &o).iter().any(|r| r == "lite.main.b")
    });
    palette(cx, &o);
    assert_eq!(dialog(cx, &o), None);
    assert!(notice(cx, &o).contains("Select a table in the explorer first"));
    filter(cx, "");
    wait_real(cx, "the row", |cx| {
        tree(cx, &o).iter().any(|r| r == "lite.main.b")
    });
    palette(cx, &o);
    assert_eq!(dialog(cx, &o).as_deref(), Some("New index on main.b"));
}
