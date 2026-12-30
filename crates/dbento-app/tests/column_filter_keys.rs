//! Keys in the filter row over loaded rows: they filter at once, without waiting for a rest.
use crate::support::filter::{FIELD, editing, grid_focused, open_field, pane, selection, typed};
use crate::support::loaded_filter::{queried, rest, shown};
use crate::support::{MANY, click_id, label_of, opened, present, resize};
use gpui_kit::TestAppContext;
use gpui_kit::component::table::TableSelection;

const REASON: &str = "column-filter-error";

#[gpui_kit::test]
fn a_selected_cell_does_not_take_the_typing(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, "cell-0-1");
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 2));
    cx.simulate_keystrokes(o.win, "secondary-f");
    assert_eq!(open_field(cx, &o), Some(1), "the selected cell's column");
    cx.simulate_input(o.win, "bob");
    rest(cx);
    assert_eq!((typed(cx, &o).as_str(), shown(cx, &o)), ("bob", 1));
    assert!(!editing(cx, &o));
    assert_eq!(
        selection(cx, &o),
        TableSelection::None,
        "other rows are shown, so the selection is dropped"
    );
}

#[gpui_kit::test]
fn enter_tab_escape_and_down(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=2");
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!(shown(cx, &o), 2, "Enter does not wait");
    // Leaving a field applies it too.
    cx.simulate_keystrokes(o.win, "tab");
    assert_eq!(open_field(cx, &o), Some(1));
    cx.simulate_input(o.win, "ann");
    cx.simulate_keystrokes(o.win, "tab");
    cx.run_until_parked();
    assert_eq!((open_field(cx, &o), shown(cx, &o)), (Some(2), 1));
    cx.simulate_keystrokes(o.win, "tab");
    assert_eq!(open_field(cx, &o), Some(2), "the last column stays");
    cx.simulate_keystrokes(o.win, "shift-tab shift-tab shift-tab");
    assert_eq!(open_field(cx, &o), Some(0), "the first column stays");
    assert_eq!(typed(cx, &o), "<=2");
    // Escape undoes typing that was not applied, then leaves.
    cx.simulate_input(o.win, "5");
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(
        (typed(cx, &o).as_str(), open_field(cx, &o)),
        ("<=2", Some(0))
    );
    cx.simulate_keystrokes(o.win, "escape");
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o));
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_keystrokes(o.win, "down");
    assert_eq!(open_field(cx, &o), None);
    assert!(grid_focused(cx, &o));
    rest(cx);
    assert_eq!(shown(cx, &o), 1);
}

#[gpui_kit::test]
fn down_marks_a_cell_in_the_fields_column(cx: &mut TestAppContext) {
    let o = queried(cx);
    let down = |cx: &mut TestAppContext| {
        cx.simulate_keystrokes(o.win, "down");
        cx.run_until_parked();
        selection(cx, &o)
    };
    click_id(cx, o.win, (FIELD, 1usize));
    assert_eq!(down(cx), TableSelection::Cell(0, 2));
    assert_eq!(down(cx), TableSelection::Cell(1, 2), "the grid's own Down");
    // Down applies the text, and the rows it finds have the mark as well.
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_input(o.win, "bob");
    assert_eq!(down(cx), TableSelection::Cell(0, 2));
    assert_eq!(shown(cx, &o), 1);
    // Back in the field, the mark goes with the rows it was on.
    click_id(cx, o.win, (FIELD, 1usize));
    cx.simulate_keystrokes(o.win, "secondary-a delete");
    rest(cx);
    assert_eq!(
        (shown(cx, &o), selection(cx, &o)),
        (3, TableSelection::None)
    );
    // No row, no cell.
    cx.simulate_input(o.win, "nowhere");
    assert_eq!(down(cx), TableSelection::None);
}

#[gpui_kit::test]
fn down_marks_a_row_in_view(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, &MANY.replace("5000", "500"));
    o.idle(cx);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.scroll_to_row(300, cx));
    resize(cx, &o, 1_280.);
    let seen =
        |cx: &mut TestAppContext| table.read_with(cx, |t, _| t.visible_range().rows().clone());
    assert!(seen(cx).start > 0, "scrolled");
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_keystrokes(o.win, "down");
    let TableSelection::Cell(row, 1) = selection(cx, &o) else {
        panic!("{:?}", selection(cx, &o));
    };
    assert!(seen(cx).contains(&row), "row {row} of {:?}", seen(cx));
}

#[gpui_kit::test]
fn a_refused_enter_stays_and_says_why_until_it_is_corrected(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "abc");
    rest(cx);
    assert!(!present(cx, o.win, REASON), "typing alone gives no line");
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, REASON).as_deref(),
        Some("the filter on id: this column holds numbers (typed: abc)")
    );
    assert_eq!((open_field(cx, &o), shown(cx, &o)), (Some(0), 3));
    // The line is the field's error, so it leaves with it, before any rest.
    cx.simulate_keystrokes(o.win, "secondary-a");
    cx.simulate_input(o.win, "2");
    assert!(!present(cx, o.win, REASON));
    cx.simulate_keystrokes(o.win, "enter");
    cx.run_until_parked();
    assert_eq!((typed(cx, &o).as_str(), shown(cx, &o)), ("2", 1));
}

#[gpui_kit::test]
fn a_reason_does_not_come_back_with_the_next_mistake(cx: &mut TestAppContext) {
    let o = queried(cx);
    click_id(cx, o.win, (FIELD, 0usize));
    cx.simulate_input(o.win, "<=2");
    cx.simulate_keystrokes(o.win, "enter backspace enter");
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, REASON).as_deref(),
        Some("the filter on id: type a value (typed: <=), still filtered by <=2")
    );
    assert_eq!(shown(cx, &o), 2, "the last good filter stays");
    cx.simulate_input(o.win, "2");
    rest(cx);
    cx.simulate_keystrokes(o.win, "backspace");
    rest(cx);
    assert!(!present(cx, o.win, REASON), "typing alone gives no line");
}

#[gpui_kit::test]
fn a_field_scrolled_out_of_view_takes_the_typing_and_comes_back(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let columns = (0..60).map(|i| format!("{i} AS c{i}")).collect::<Vec<_>>();
    o.run(cx, &format!("SELECT {}", columns.join(", ")));
    o.idle(cx);
    click_id(cx, o.win, (FIELD, 1usize));
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    table.update(cx, |t, cx| t.scroll_to_col(40, cx));
    assert!(!present(cx, o.win, (FIELD, 1usize)), "out of view");
    cx.simulate_input(o.win, "7");
    rest(cx);
    assert_eq!(shown(cx, &o), 0);
    assert!(present(cx, o.win, (FIELD, 1usize)));
    assert_eq!(typed(cx, &o), "7");
    // A refused Enter shows the field to correct as well.
    cx.simulate_keystrokes(o.win, "secondary-a");
    cx.simulate_input(o.win, "<");
    table.update(cx, |t, cx| t.scroll_to_col(40, cx));
    assert!(!present(cx, o.win, (FIELD, 1usize)), "out of view again");
    cx.simulate_keystrokes(o.win, "enter");
    assert!(present(cx, o.win, REASON) && present(cx, o.win, (FIELD, 1usize)));
}

/// The mark Down set belongs to the rows its own text brings, not to a later change.
#[gpui_kit::test]
fn clearing_after_down_stays_where_the_user_scrolled(cx: &mut TestAppContext) {
    for applied_before in [false, true] {
        let o = opened(cx, "", "", 0);
        o.run(cx, &MANY.replace("5000", "500"));
        o.idle(cx);
        click_id(cx, o.win, (FIELD, 0usize));
        cx.simulate_input(o.win, "<=400");
        if applied_before {
            rest(cx);
        }
        cx.simulate_keystrokes(o.win, "down");
        cx.run_until_parked();
        assert_eq!(shown(cx, &o), 400);
        assert_eq!(selection(cx, &o), TableSelection::Cell(0, 1));
        let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
        table.update(cx, |t, cx| t.scroll_to_row(300, cx));
        resize(cx, &o, 1_280.);
        click_id(cx, o.win, "loaded-filters-clear");
        resize(cx, &o, 1_280.);
        assert_eq!(shown(cx, &o), 500);
        let first = table.read_with(cx, |t, _| t.visible_range().rows().start);
        assert!(first > 200, "row {first} is on top");
        assert_eq!(selection(cx, &o), TableSelection::None);
    }
}
