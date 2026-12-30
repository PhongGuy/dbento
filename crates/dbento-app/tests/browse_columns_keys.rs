//! Keys in a browsed table's filter row: what they do there and what never reaches the grid.
use crate::support::filter::{
    FIELD, browsed, conditions, editing, grid_focused, landed, open_field, pane, selection, typed,
};
use crate::support::{Opened, click_id, label_of, launched, opened, present, wait_real};
use dbento_app::keymap;
use dbento_app::settings_store;
use dbento_core::RelationKind;
use gpui_kit::component::table::TableSelection;
use gpui_kit::{Keystroke, OperatingSystem, TestAppContext};

#[gpui_kit::test]
fn a_selected_cell_does_not_take_the_typing(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, "cell-0-1");
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 2));
    cx.simulate_keystrokes(o.win, "secondary-f");
    assert_eq!(open_field(cx, &o), Some(1), "the selected cell's column");
    cx.simulate_input(o.win, "bob");
    assert_eq!(typed(cx, &o), "bob");
    assert!(!editing(cx, &o));
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 2));
}

#[gpui_kit::test]
fn a_field_keeps_the_grids_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, "cell-1-1");
    cx.simulate_keystrokes(o.win, "secondary-f");
    let before = selection(cx, &o);
    // One key at a time, since a cursor that moves there and back ends where it began.
    let stays = |cx: &mut TestAppContext, keys: &str| {
        for key in keys.split(' ') {
            cx.simulate_keystrokes(o.win, key);
            assert_eq!(selection(cx, &o), before, "{key} stays in the field");
        }
    };
    stays(
        cx,
        "up pageup pagedown shift-up shift-down left right f2 delete secondary-f secondary-z",
    );
    cx.simulate_input(o.win, "a");
    // The first Left only brings the caret to the start of the text.
    stays(cx, "right left left");
    cx.simulate_keystrokes(o.win, "delete");
    assert_eq!(typed(cx, &o), "");
    assert_eq!(open_field(cx, &o), Some(1));
    assert!(!editing(cx, &o));
    assert_eq!(
        model.read_with(cx, |m, _| m.edits().len()),
        1,
        "undo took back no staged edit"
    );
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("kept".into()));
    cx.simulate_keystrokes(o.win, "secondary-c");
    let clip = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!(
        clip.as_deref(),
        Some("kept"),
        "an empty copy copies no cell"
    );
}

#[gpui_kit::test]
fn tab_escape_and_down(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=2");
    cx.simulate_keystrokes(o.win, "tab");
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "tab tab");
    assert_eq!(open_field(cx, &o), Some(2), "the last column stays");
    cx.simulate_keystrokes(o.win, "shift-tab shift-tab shift-tab");
    assert_eq!(open_field(cx, &o), Some(0), "the first column stays");
    assert_eq!(typed(cx, &o), "<=2");
    // Escape undoes what was typed, and once more leaves.
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!((typed(cx, &o).as_str(), open_field(cx, &o)), ("", Some(0)));
    let draft = o
        .model(cx)
        .read_with(cx, |m, _| m.column_field("id").0.to_owned());
    assert_eq!(draft, "", "the next Enter must not apply it");
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o));
    // Down leaves the field with its text, which waits for an Enter.
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=25");
    cx.simulate_keystrokes(o.win, "down");
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o));
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 1), "its column");
    cx.simulate_keystrokes(o.win, "down");
    assert_eq!(selection(cx, &o), TableSelection::Cell(1, 1));
    assert_eq!(
        label_of(cx, o.win, (FIELD, 0usize)).as_deref(),
        Some("Filter id: <=25, not applied yet")
    );
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: ann, not applied yet")
    );
}

// Copy with nothing selected and undo with no history leave the input unhandled, so only the
// context keeps them from the grid's own bindings.
#[test]
fn no_grid_binding_reaches_an_input_inside_the_grid() {
    let grid: Vec<_> = keymap::bindings()
        .into_iter()
        .filter(|b| b.context.is_some_and(|c| c.starts_with("DataTable")))
        .collect();
    assert!(grid.len() > 10);
    for b in grid {
        assert_eq!(
            b.context,
            Some("DataTable && !Input"),
            "{} {}",
            b.id,
            b.keys
        );
    }
}

/// A table of 40 number columns, too wide for the window.
fn wide(cx: &mut TestAppContext) -> Opened {
    let columns: Vec<String> = (0..40).map(|i| format!("column_{i} INTEGER")).collect();
    let setup = format!(
        "CREATE TABLE wide({}, PRIMARY KEY(column_0)); INSERT INTO wide(column_0) VALUES (1);",
        columns.join(", ")
    );
    let o = launched(cx, &setup, "");
    o.open_relation(cx, "wide", RelationKind::Table);
    let model = o.model(cx);
    wait_real(cx, "the browse", |cx| {
        model.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
    o
}

#[gpui_kit::test]
fn tab_scrolls_a_field_into_view(cx: &mut TestAppContext) {
    let o = wide(cx);
    click_id(cx, o.win, (FIELD, 0usize));
    assert!(!present(cx, o.win, (FIELD, 39usize)), "far to the right");
    for _ in 0..39 {
        cx.simulate_keystrokes(o.win, "tab");
        cx.run_until_parked();
    }
    assert_eq!(open_field(cx, &o), Some(39));
    assert!(present(cx, o.win, (FIELD, 39usize)));
    cx.simulate_input(o.win, "7");
    assert_eq!(typed(cx, &o), "7");
    assert!(!present(cx, o.win, (FIELD, 0usize)), "far to the left");
    for _ in 0..39 {
        cx.simulate_keystrokes(o.win, "shift-tab");
        cx.run_until_parked();
    }
    assert_eq!(open_field(cx, &o), Some(0));
    assert!(present(cx, o.win, (FIELD, 0usize)));
    cx.simulate_input(o.win, "3");
    assert_eq!(typed(cx, &o), "3");
}

#[gpui_kit::test]
fn the_filter_key_shows_a_hidden_row_and_starts_at_the_first_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "loose");
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = false));
    cx.run_until_parked();
    // The rowid in front has no field, also when its own cell is selected.
    click_id(cx, o.win, "cell-0-0");
    cx.simulate_keystrokes(o.win, "secondary-f");
    cx.run_until_parked();
    assert!(store.read_with(cx, |s, _| s.get().column_filters));
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "x");
    assert_eq!(typed(cx, &o), "x");
    cx.simulate_keystrokes(o.win, "shift-tab");
    assert_eq!(open_field(cx, &o), Some(1), "no field in front of it");
}

#[gpui_kit::test]
fn tab_passes_over_a_hidden_column(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.hide_column(0, 1, cx)));
    cx.run_until_parked();
    click_id(cx, o.win, "cell-0-2");
    cx.simulate_keystrokes(o.win, "secondary-f");
    assert_eq!(open_field(cx, &o), Some(2), "the selected cell's column");
    cx.simulate_keystrokes(o.win, "shift-tab");
    assert_eq!(open_field(cx, &o), Some(0));
    cx.simulate_keystrokes(o.win, "tab");
    assert_eq!(open_field(cx, &o), Some(2));
}

#[gpui_kit::test]
fn escape_puts_back_the_applied_text_over_a_refused_one(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let applied = vec![dbento_core::ColumnFilter::new("id", "<=2")];
    assert!(model.update(cx, |m, cx| m.replace_filters("", applied, cx)));
    landed(cx, &o, 2);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "x");
    let field = |cx: &mut TestAppContext| {
        model.read_with(cx, |m, _| {
            let (text, error) = m.column_field("id");
            (text.to_owned(), error.is_some())
        })
    };
    assert_eq!(field(cx), ("<=2x".to_owned(), true));
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(field(cx), ("<=2".to_owned(), false));
    assert_eq!(
        (typed(cx, &o).as_str(), open_field(cx, &o)),
        ("<=2", Some(0))
    );
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(open_field(cx, &o), None);
}

#[gpui_kit::test]
fn the_filter_key_opens_a_field_over_a_query(cx: &mut TestAppContext) {
    let o = opened(cx, crate::support::filter::T, "", 0);
    o.run(cx, "SELECT id FROM t");
    o.idle(cx);
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = false));
    click_id(cx, o.win, "cell-0-0");
    cx.simulate_keystrokes(o.win, "secondary-f");
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), Some(0));
    assert!(!grid_focused(cx, &o));
    assert!(
        store.read_with(cx, |s, _| s.get().column_filters),
        "the row shows again"
    );
}

#[gpui_kit::test]
fn the_grid_keeps_its_keys_after_a_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.stage_cell(0, 1, "z", cx)));
    click_id(cx, o.win, "cell-0-1");
    cx.simulate_keystrokes(o.win, "secondary-f down");
    cx.run_until_parked();
    cx.simulate_keystrokes(o.win, "down right");
    assert_eq!(selection(cx, &o), TableSelection::Cell(1, 3));
    cx.simulate_keystrokes(o.win, "secondary-z");
    assert_eq!(model.read_with(cx, |m, _| m.edits().len()), 0);
    cx.simulate_keystrokes(o.win, "f2");
    assert!(editing(cx, &o));
}

// `secondary` is Cmd on macOS and Ctrl elsewhere, so a clash can hide from the other systems.
#[test]
fn no_other_binding_takes_a_fields_keys_on_any_system() {
    let rows = keymap::bindings();
    let field = |id: &str| id == "grid.filter" || id.starts_with("column_filter.");
    assert_eq!(rows.iter().filter(|b| field(b.id)).count(), 12);
    for os in [
        OperatingSystem::Linux,
        OperatingSystem::Mac,
        OperatingSystem::Windows,
    ] {
        let first = |keys: &str| {
            let key = keys.split_whitespace().next().unwrap();
            let k = Keystroke::parse_with_os(key, os).unwrap();
            (k.modifiers, k.key)
        };
        for ours in rows.iter().filter(|b| field(b.id)) {
            for other in rows.iter().filter(|b| b.id != ours.id) {
                let meets = other.context == ours.context
                    || matches!(other.context, None | Some("QueryTab" | "QueryTab > Input"));
                assert!(
                    !meets || first(ours.keys) != first(other.keys),
                    "{} and {} on {}",
                    ours.id,
                    other.id,
                    ours.keys
                );
            }
        }
    }
}

/// Scrolls `wide` to its last column, which takes the open field of column 1 out of the header.
fn scroll_away(cx: &mut TestAppContext, o: &Opened) {
    let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.scroll_to_col(40, cx));
    assert!(!present(cx, o.win, (FIELD, 1usize)), "out of view");
    assert_eq!(open_field(cx, o), Some(1), "still open");
}

#[gpui_kit::test]
fn typing_in_a_field_scrolled_out_of_view_brings_it_back(cx: &mut TestAppContext) {
    let o = wide(cx);
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "6");
    for (paste, holds) in [(false, "69"), (true, "696")] {
        scroll_away(cx, &o);
        if paste {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("6".into()));
            cx.simulate_keystrokes(o.win, "secondary-v");
        } else {
            cx.simulate_input(o.win, "9");
        }
        assert!(present(cx, o.win, (FIELD, 1usize)), "back in view");
        assert_eq!(typed(cx, &o), holds);
        assert_eq!(
            label_of(cx, o.win, (FIELD, 1usize)),
            Some(format!("Filter column_1: {holds}"))
        );
    }
    scroll_away(cx, &o);
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, &o, 0);
    assert_eq!(conditions(cx, &o), ["column_1 696"]);
    assert_eq!(open_field(cx, &o), Some(1));
    assert!(present(cx, o.win, (FIELD, 1usize)));
}

#[gpui_kit::test]
fn a_refused_enter_brings_its_field_back_into_view(cx: &mut TestAppContext) {
    let o = wide(cx);
    let run = o.model(cx).read_with(cx, |m, _| m.run_id());
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "abc");
    scroll_away(cx, &o);
    cx.simulate_keystrokes(o.win, "enter");
    assert!(present(cx, o.win, (FIELD, 1usize)), "back in view");
    assert_eq!(typed(cx, &o), "abc");
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.run_id()), run);
    cx.simulate_input(o.win, "d");
    assert_eq!(typed(cx, &o), "abcd", "it still has the keys");
}
