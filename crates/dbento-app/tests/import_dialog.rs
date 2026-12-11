//! Import data from the explorer: the menu item, the picker, the dialog, the run and the prompt.
use std::path::PathBuf;

use crate::support::{Opened, click_id, label_of, launched, present, wait_real};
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
/// Table `t`'s rows as `id:name` pairs, NULL as `-`.
fn table(o: &Opened) -> String {
    rusqlite::Connection::open(o.fx.dir.path().join("data/app.db"))
        .unwrap()
        .query_row(
            "SELECT coalesce(group_concat(id || ':' || coalesce(name, '-'), ' '), '') FROM t",
            [],
            |r| r.get(0),
        )
        .unwrap()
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

/// Opens the dialog on `text` through the menu and the picker, and waits for its first preview.
fn dialog(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let path = csv(o, text);
    menu(cx, o);
    cx.simulate_path_prompt_response(move |_| Some(vec![path.clone()]));
    wait_real(cx, "the import dialog", |cx| {
        present(cx, o.win, "import-dialog")
    });
}
fn row(cx: &mut TestAppContext, o: &Opened, r: usize) -> Option<String> {
    label_of(cx, o.win, ("import-preview-row", r))
}
fn map(cx: &mut TestAppContext, o: &Opened, i: usize) -> Option<String> {
    label_of(cx, o.win, ("import-map", i))
}

#[gpui_kit::test]
fn the_dialog_previews_the_file_and_maps_by_header(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "ID,name\n1,a\n2,\n");
    wait_real(cx, "the preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2, NULL")
    });
    assert_eq!(row(cx, &o, 0).as_deref(), Some("1, a"));
    assert_eq!(
        (map(cx, &o, 0).as_deref(), map(cx, &o, 1).as_deref()),
        (Some("id"), Some("name"))
    );
    assert!(!present(cx, o.win, "import-error"));
}

#[gpui_kit::test]
fn turning_the_header_off_maps_by_position(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "1,a\n2,b\n");
    click_id(cx, o.win, "import-header-off");
    click_id(cx, o.win, "import-header-on");
    click_id(cx, o.win, "import-header-off");
    wait_real(cx, "the headerless preview", |cx| {
        row(cx, &o, 1).as_deref() == Some("2, b")
    });
    assert_eq!(row(cx, &o, 0).as_deref(), Some("1, a"));
    assert_eq!(map(cx, &o, 1).as_deref(), Some("name"));
}

#[gpui_kit::test]
fn delimiter_quote_and_null_marker_re_read_the_preview(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id;name\n1;'a;b'\n2;\\N\n");
    wait_real(cx, "the unmapped error", |cx| {
        label_of(cx, o.win, "import-error").as_deref()
            == Some("no file column is mapped to a table column")
    });
    click_id(cx, o.win, "import-delim-semicolon");
    wait_real(cx, "the ragged error", |cx| {
        label_of(cx, o.win, "import-error").as_deref() == Some("record has 3 fields, expected 2")
    });
    click_id(cx, o.win, "import-quote-single");
    wait_real(cx, "the quoted preview", |cx| {
        row(cx, &o, 0).as_deref() == Some("1, a;b")
    });
    assert_eq!(row(cx, &o, 1).as_deref(), Some("2, \\N"));
    click_id(cx, o.win, "import-null-backslash");
    wait_real(cx, "the NULL marker", |cx| {
        row(cx, &o, 1).as_deref() == Some("2, NULL")
    });
    assert!(!present(cx, o.win, "import-error"));
}

#[gpui_kit::test]
fn a_mapping_is_changed_from_its_dropdown(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    wait_real(cx, "the mapping", |cx| {
        map(cx, &o, 1).as_deref() == Some("name")
    });
    click_id(cx, o.win, ("import-map", 1usize));
    assert_eq!(
        label_of(cx, o.win, ("import-map-pick", 0usize)).as_deref(),
        Some("skip")
    );
    assert_eq!(
        label_of(cx, o.win, ("import-map-pick", 2usize)).as_deref(),
        Some("name")
    );
    click_id(cx, o.win, ("import-map-pick", 0usize));
    assert_eq!(map(cx, &o, 1).as_deref(), Some("skip"));
    click_id(cx, o.win, ("import-map", 0usize));
    click_id(cx, o.win, ("import-map-pick", 0usize));
    assert_eq!(
        label_of(cx, o.win, "import-error").as_deref(),
        Some("no file column is mapped to a table column")
    );
}

#[gpui_kit::test]
fn a_bad_file_shows_its_error_and_close_closes(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1\n");
    wait_real(cx, "the error", |cx| {
        label_of(cx, o.win, "import-error").as_deref() == Some("record has 1 fields, expected 2")
    });
    click_id(cx, o.win, "import-close");
    assert!(!present(cx, o.win, "import-dialog"));
    assert_eq!(picked(cx, &o), None, "closing the dialog drops its form");
    assert_eq!(table(&o), "");
}

#[gpui_kit::test]
fn run_waits_for_the_preview_of_the_current_options(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    let run_disabled = |w: &mut gpui_kit::Window, cx: &mut gpui_kit::App| {
        w.render_frame(cx);
        // The tree marks only a disabled button; an enabled one carries no flag.
        w.try_find("import-run").map(|e| e.disabled() == Some(true))
    };
    wait_real(cx, "Run enabled on the first preview", |cx| {
        cx.update_window(o.win, |_, w, cx| run_disabled(w, cx))
            .unwrap()
            == Some(false)
    });
    // The click and the check share one turn, so the re-read cannot have landed yet.
    let before = cx
        .update_window(o.win, |_, w, cx| {
            w.click("import-header-off", cx);
            run_disabled(w, cx)
        })
        .unwrap();
    assert_eq!(before, Some(true), "Run waits while the preview is re-read");
    wait_real(cx, "the headerless preview", |cx| {
        row(cx, &o, 0).as_deref() == Some("id, name")
    });
    let after = cx
        .update_window(o.win, |_, w, cx| run_disabled(w, cx))
        .unwrap();
    assert_eq!(after, Some(false), "Run is back once the new preview is in");
}

#[gpui_kit::test]
fn escape_closes_the_dialog_and_drops_its_form(cx: &mut TestAppContext) {
    let o = opened(cx, "");
    dialog(cx, &o, "id,name\n1,a\n");
    cx.update_window(o.win, |_, w, cx| w.press("escape", cx))
        .unwrap();
    assert!(!present(cx, o.win, "import-dialog"));
    assert_eq!(picked(cx, &o), None, "Escape drops the form too");
}
