//! Import data from the explorer: the menu item, the picker, the dialog, the run and the prompt.
use std::path::PathBuf;

use crate::support::{Opened, click_id, label_of, launched, wait_real};
use dbento_app::explorer::part_id;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT DEFAULT 'none');";

/// The app on `T` with `extra` in `lite`'s table, open down to table `t` at tree row 2.
fn opened(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    click_id(cx, o.win, part_id("connection-toggle", "lite"));
    wait_real(cx, "the table row", |cx| {
        label_of(cx, o.win, ("tree-row", 2usize)).as_deref() == Some("lite.main.t")
    });
    o
}
fn csv(o: &Opened, text: &str) -> PathBuf {
    let path = o.files.path().join("in.csv");
    std::fs::write(&path, text).unwrap();
    path
}
/// Right-clicks table `t` and picks Import data...
fn menu(cx: &mut TestAppContext, o: &Opened) {
    let row: ElementId = ("tree-row", 2usize).into();
    cx.update_window(o.win, |_, w, cx| w.right_click(row, cx))
        .unwrap();
    cx.run_until_parked();
    click_id(cx, o.win, "tree-menu-import");
}
fn picked(cx: &mut TestAppContext, o: &Opened) -> Option<PathBuf> {
    o.shell
        .read_with(cx, |s, cx| s.import_form(cx).map(|f| f.path().to_owned()))
}

#[gpui_kit::test]
fn picking_a_file_describes_the_table(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    let path = csv(&o, "id,name\n1,a\n");
    menu(cx, &o);
    assert!(cx.did_prompt_for_paths(), "the menu item opens the picker");
    let answer = path.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![answer.clone()]));
    wait_real(cx, "the described table", |cx| {
        picked(cx, &o) == Some(path.clone())
    });
    let columns = o
        .shell
        .read_with(cx, |s, cx| s.import_form(cx).unwrap().table_columns());
    assert_eq!(
        columns,
        ["id", "name"],
        "the form holds the table's columns"
    );
}

#[gpui_kit::test]
fn a_cancelled_picker_does_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    menu(cx, &o);
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();
    assert_eq!(picked(cx, &o), None, "no form after a cancelled pick");
}

#[gpui_kit::test]
fn a_read_only_connection_greys_the_item_out(cx: &mut TestAppContext) {
    let o = opened(cx, "read_only = true");
    menu(cx, &o);
    assert!(!cx.did_prompt_for_paths(), "a greyed item opens no picker");
}
