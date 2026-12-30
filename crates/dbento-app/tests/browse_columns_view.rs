//! The grid's filter row over a browsed table: where it shows and the mouse.
use crate::support::filter::{
    FIELD, browsed, editing, grid_focused, landed, open_field, selection, typed,
};
use crate::support::loaded_filter::{rest, shown};
use crate::support::{click_id, label_of, opened, present};
use dbento_app::settings::Density;
use dbento_app::settings_store;
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Focusable as _, InputEvent as _, MouseButton, MouseDownEvent, MouseUpEvent,
    TestAppContext, point, px,
};

#[gpui_kit::test]
fn a_click_opens_the_field_and_neither_sorts_nor_selects(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = model.read_with(cx, |m, _| m.run_id());
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name")
    );
    click_id(cx, o.win, (FIELD, 1usize));
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "ann");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: ann")
    );
    assert_eq!(selection(cx, &o), TableSelection::None);
    assert_eq!(
        model.read_with(cx, |m, _| m.run_id()),
        run,
        "a sort would run"
    );
}

#[gpui_kit::test]
fn an_unfinished_text_says_what_is_missing(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, (FIELD, 0usize)).as_deref(),
        Some("Filter id: <=, type a value")
    );
}

#[gpui_kit::test]
fn plain_text_asks_a_number_for_equality(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let equals = o
        .model(cx)
        .read_with(cx, |m, _| [0, 1, 2].map(|col| m.field_equals(0, col)));
    assert_eq!(equals, [true, false, true]);
}

#[gpui_kit::test]
fn a_right_click_in_a_field_opens_it_and_no_grid_menu(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    cx.update_window(o.win, |_, w, cx| w.right_click((FIELD, 1usize), cx))
        .unwrap();
    cx.run_until_parked();
    assert!(!present(cx, o.win, "header-menu-copy-name"));
    assert!(!present(cx, o.win, "grid-menu-export"));
    assert_eq!(open_field(cx, &o), Some(1), "it opens the field instead");
    cx.simulate_input(o.win, "bob");
    assert_eq!(typed(cx, &o), "bob");
}

#[gpui_kit::test]
fn a_query_has_a_filter_row_too(cx: &mut TestAppContext) {
    let o = opened(cx, crate::support::filter::T, "", 0);
    o.run(cx, "SELECT id FROM t");
    o.idle(cx);
    assert!(present(cx, o.win, ("result-col", 0usize)));
    assert!(present(cx, o.win, (FIELD, 0usize)));
    assert!(present(cx, o.win, "column-filters-toggle"));
}

#[gpui_kit::test]
fn closing_the_result_closes_its_field_and_the_editor_has_the_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.run_until_parked();
    click_id(cx, o.win, ("result-close", 0usize));
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), None);
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    let focused = cx
        .update_window(o.win, |_, w, cx| {
            editor.read(cx).focus_handle(cx).is_focused(w)
        })
        .unwrap();
    assert!(focused);
}

#[gpui_kit::test]
fn hiding_a_column_closes_its_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.hide_column(0, 1, cx)));
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), None);
    assert!(present(cx, o.win, (FIELD, 2usize)));
}

#[gpui_kit::test]
fn the_field_is_a_row_under_the_name_at_every_density(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    for (density, row) in [(Density::Default, 28.), (Density::Compact, 24.)] {
        store.update(cx, |s, cx| s.change(cx, |v| v.density = density));
        cx.run_until_parked();
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            let name = w.find(("result-col", 1usize)).bounds();
            let field = w.find((FIELD, 1usize)).bounds();
            let cell = w.find("cell-0-1").bounds();
            assert_eq!(cell.top() - name.top(), px(row * 2.), "two rows of header");
            assert_eq!(field.size.height, px(row));
            assert_eq!(field.top() - name.top(), px(row - 1.), "under the name");
            assert_eq!(field.left(), name.left(), "in line with it");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn another_run_closes_the_field_and_the_grid_has_the_keys(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    let model = o.model(cx);
    assert!(model.update(cx, |m, cx| m.apply_filter("id > 1", cx)));
    landed(cx, &o, 2);
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o));
}

#[gpui_kit::test]
fn the_setting_hides_the_row_and_its_height(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |v| v.column_filters = false));
    cx.run_until_parked();
    assert!(!present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(open_field(cx, &o), None, "nothing hidden takes the typing");
    assert!(grid_focused(cx, &o));
    cx.update_window(o.win, |_, w, _| {
        let (name, cell) = (w.find(("result-col", 1usize)), w.find("cell-0-1"));
        assert_eq!(cell.bounds().top() - name.bounds().top(), px(28.));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_padding_around_the_text_belongs_to_the_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let run = o.model(cx).read_with(cx, |m, _| m.run_id());
    // The second press lands in the open field, which must not lose the keys to the grid.
    for _ in 0..2 {
        cx.update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            let field = w.find((FIELD, 1usize)).bounds();
            let at = point(field.left() - px(4.), field.center().y);
            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Default::default(),
                click_count: 1,
                first_mouse: false,
            };
            w.dispatch_event(down.to_platform_input(), cx);
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Default::default(),
                click_count: 1,
            };
            w.dispatch_event(up.to_platform_input(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(open_field(cx, &o), Some(1));
        assert!(!grid_focused(cx, &o));
    }
    assert_eq!(selection(cx, &o), TableSelection::None);
    assert_eq!(o.model(cx).read_with(cx, |m, _| m.run_id()), run);
    cx.simulate_input(o.win, "ann");
    assert_eq!(typed(cx, &o), "ann");
}

#[gpui_kit::test]
fn a_locator_has_no_field(cx: &mut TestAppContext) {
    let o = browsed(cx, "loose");
    let names: Vec<String> = o.model(cx).read_with(cx, |m, _| {
        let columns = m.results()[0].store.columns().iter();
        columns.map(|c| c.name().to_owned()).collect()
    });
    assert_eq!(names, ["rowid", "a", "b"]);
    let shown = [0, 1, 2].map(|col: usize| present(cx, o.win, (FIELD, col)));
    assert_eq!(shown, [false, true, true]);
}

/// Right-clicks the open field of column 1 and picks its menu's `nth` command by keyboard.
fn pick_in_field_menu(cx: &mut TestAppContext, o: &crate::support::Opened, nth: usize) {
    cx.update_window(o.win, |_, w, cx| w.right_click((FIELD, 1usize), cx))
        .unwrap();
    cx.run_until_parked();
    assert!(present(cx, o.win, "popup-menu"), "the menu is open");
    for _ in 0..nth {
        cx.simulate_keystrokes(o.win, "down");
    }
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert!(!present(cx, o.win, "popup-menu"), "the menu is gone");
}

#[gpui_kit::test]
fn the_open_fields_menu_pastes(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("bob".into()));
    pick_in_field_menu(cx, &o, 3);
    assert_eq!(typed(cx, &o), "bob");
    // The keys are back in the field, whose text is the column's draft.
    cx.simulate_input(o.win, "by");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name: bobby")
    );
}

#[gpui_kit::test]
fn the_open_fields_menu_cuts(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, (FIELD, 1usize));
    // Longer than the field is wide: a click beside the text would drop the selection.
    let text = "ann".repeat(40);
    cx.simulate_input(o.win, &text);
    cx.simulate_keystrokes(o.win, "secondary-a");
    pick_in_field_menu(cx, &o, 1);
    let clip = cx.read_from_clipboard().and_then(|c| c.text());
    assert_eq!((typed(cx, &o).as_str(), clip), ("", Some(text)));
}

#[gpui_kit::test]
fn typing_over_the_fields_menu_edits_no_cell(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    click_id(cx, o.win, "cell-0-1");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.update_window(o.win, |_, w, cx| w.right_click((FIELD, 1usize), cx))
        .unwrap();
    cx.run_until_parked();
    assert!(present(cx, o.win, "popup-menu"));
    cx.simulate_keystrokes(o.win, "z");
    cx.run_until_parked();
    assert!(!editing(cx, &o));
    assert_eq!(open_field(cx, &o), Some(1));
}

#[gpui_kit::test]
fn a_browse_that_ends_without_a_run_leaves_blank_fields_over_its_rows(cx: &mut TestAppContext) {
    let o = browsed(cx, "t");
    let model = o.model(cx);
    let run = model.read_with(cx, |m, _| m.run_id());
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "secondary-/");
    cx.run_until_parked();
    assert_eq!(open_field(cx, &o), None, "its kind changed under it");
    assert!(grid_focused(cx, &o));
    rest(cx);
    assert_eq!(
        label_of(cx, o.win, (FIELD, 1usize)).as_deref(),
        Some("Filter name in loaded rows"),
        "the draft was for the database"
    );
    assert_eq!(shown(cx, &o), 3, "the rows stay");
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "ann");
    rest(cx);
    assert_eq!(shown(cx, &o), 2, "now the loaded rows are searched");
    assert_eq!(model.read_with(cx, |m, _| m.run_id()), run, "no new run");
}
