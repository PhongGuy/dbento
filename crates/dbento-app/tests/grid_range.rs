//! The results grid selects a range: Shift+arrows and Shift+click grow a rectangle, Ctrl+click
//! adds whole rows, and copy and Delete act on all of it.
use crate::support::{self, Opened, launched};
use dbento_app::grid::GridSelection;
use dbento_app::results_pane::{ResultsPane, row_pitch};
use dbento_core::RelationKind;
use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::table::{TableDelegate as _, TableSelection, TableState};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Entity, Focusable as _, InputEvent as _, Modifiers,
    MouseButton, MouseDownEvent, MouseUpEvent, SharedString, TestAppContext,
};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER); \
                 INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30), (4, 'd', 40);";

fn browse(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = launched(cx, T, extra);
    o.open_relation(cx, "t", RelationKind::Table);
    o.wait_browse(cx, "SELECT *\nFROM main.t\nORDER BY id ASC");
    o
}

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}

fn table(
    cx: &mut TestAppContext,
    o: &Opened,
) -> Entity<TableState<dbento_app::grid::ResultsDelegate>> {
    pane(cx, o).read_with(cx, |p, _| p.table().clone())
}

/// Selects the cell at table row `row`, data column `data`, and focuses the grid.
fn select(cx: &mut TestAppContext, o: &Opened, row: usize, data: usize) {
    let table = table(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(row, data + 1, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    cx.run_until_parked();
}

/// Presses and releases the left button over cell (`row`, `data`) with `modifiers` held.
fn click_cell(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    row: usize,
    data: usize,
    modifiers: Modifiers,
) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let at = w
            .find(SharedString::from(format!("cell-{row}-{data}")))
            .bounds()
            .center();
        let down = MouseDownEvent {
            button: MouseButton::Left,
            position: at,
            modifiers,
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Left,
            position: at,
            modifiers,
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn copied(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    cx.simulate_keystrokes(o.win, "secondary-c");
    cx.run_until_parked();
    cx.read_from_clipboard().and_then(|c| c.text())
}

#[gpui_kit::test]
fn shift_arrows_grow_a_block_that_ctrl_c_copies(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 0);
    cx.simulate_keystrokes(o.win, "shift-down shift-down shift-right");
    cx.run_until_parked();
    assert_eq!(
        copied(cx, &o).as_deref(),
        Some("1\ta\n2\tb\n3\tc"),
        "a 3x2 block from the anchor"
    );
    // The kit's cursor stays on the far corner the keys moved to.
    let cursor = table(cx, &o).read_with(cx, |t, _| t.selection());
    assert_eq!(cursor, TableSelection::Cell(2, 2));
}

#[gpui_kit::test]
fn shift_click_spans_from_the_selected_cell(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 1);
    click_cell(cx, o.win, 2, 2, Modifiers::shift());
    assert_eq!(copied(cx, &o).as_deref(), Some("a\t10\nb\t20\nc\t30"));
}

#[gpui_kit::test]
fn ctrl_click_adds_whole_rows(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 1);
    let ctrl = cx.update(|cx| Modifiers::secondary_key(cx));
    click_cell(cx, o.win, 2, 1, ctrl);
    assert_eq!(copied(cx, &o).as_deref(), Some("1\ta\t10\n3\tc\t30"));
}

#[gpui_kit::test]
fn a_plain_selection_collapses_the_block(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 0);
    cx.simulate_keystrokes(o.win, "shift-down shift-right");
    cx.run_until_parked();
    select(cx, &o, 3, 1);
    assert_eq!(copied(cx, &o).as_deref(), Some("d"));
    // A plain arrow collapses too.
    cx.simulate_keystrokes(o.win, "shift-up up");
    cx.run_until_parked();
    assert_eq!(copied(cx, &o).as_deref(), Some("b"));
    // A plain click collapses too, and leaves the kit's own cell click working.
    cx.simulate_keystrokes(o.win, "shift-up");
    cx.run_until_parked();
    click_cell(cx, o.win, 3, 2, Modifiers::default());
    assert_eq!(copied(cx, &o).as_deref(), Some("40"));
}

#[gpui_kit::test]
fn delete_stages_every_selected_row_and_one_undo_restores_them(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 1);
    cx.simulate_keystrokes(o.win, "shift-down shift-down delete");
    cx.run_until_parked();
    let m = o.model(cx);
    let deleted = |cx: &mut TestAppContext| {
        m.read_with(cx, |m, _| {
            (0..4).filter(|&r| m.edits().is_deleted(r)).count()
        })
    };
    assert_eq!(deleted(cx), 3, "rows 0..=2 are staged deleted");
    assert!(m.update(cx, |m, cx| m.undo(cx)));
    assert_eq!(deleted(cx), 0, "one undo restores all three");
    assert!(!m.read_with(cx, |m, _| m.can_undo()), "it was one step");
}

#[gpui_kit::test]
fn a_read_only_grid_refuses_to_delete_a_range(cx: &mut TestAppContext) {
    let o = browse(cx, "read_only = true");
    select(cx, &o, 0, 1);
    cx.simulate_keystrokes(o.win, "shift-down delete");
    cx.run_until_parked();
    let m = o.model(cx);
    assert!(m.read_with(cx, |m, _| m.edits().is_empty()));
    // The range still copies on a read-only grid.
    assert_eq!(copied(cx, &o).as_deref(), Some("a\nb"));
    let cols = table(cx, &o).read_with(cx, |t, cx| t.delegate().columns_count(cx));
    assert_eq!(cols, 4, "gutter and three columns");
}

/// Copy as SQL INSERT reads the whole range: its focus on a computed column refuses nothing
/// while other columns of the range come from the table.
#[gpui_kit::test]
fn a_range_copies_as_insert_through_any_mapped_column(cx: &mut TestAppContext) {
    let o = support::opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name, id + 1 AS total FROM t");
    o.idle(cx);
    select(cx, &o, 0, 0);
    cx.simulate_keystrokes(o.win, "shift-down shift-right shift-right");
    cx.run_until_parked();
    let pane = pane(cx, &o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.copy_selection_as_insert(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
        Some(
            "-- Skipped columns not in main.t: total\n\
             INSERT INTO main.t (id, name) VALUES (1, 'a');\n\
             INSERT INTO main.t (id, name) VALUES (2, 'b');"
        )
    );
}

#[test]
fn the_row_count_matches_the_listed_rows() {
    let mut cases = vec![
        GridSelection::new((0, 1), (0, 1)),
        GridSelection::new((3, 2), (1, 0)),
        GridSelection::new((5, 1), (5, 3)),
    ];
    // Rows added inside the rectangle count once; rows outside it add to it.
    let mut mixed = GridSelection::new((2, 1), (4, 2));
    mixed.toggle_row(3);
    mixed.toggle_row(0);
    mixed.toggle_row(9);
    cases.push(mixed);
    let mut lone = GridSelection::new((1, 1), (1, 1));
    lone.toggle_row(1);
    cases.push(lone);
    for sel in cases {
        assert_eq!(sel.row_count(), sel.rows().len(), "{sel:?}");
    }
}

/// Shift+click limits the range to the rows shown then; Ctrl+click on a standing range keeps the
/// limit it has.
#[gpui_kit::test]
fn a_clicked_range_is_limited_to_the_rows_shown_then(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    select(cx, &o, 0, 1);
    click_cell(cx, o.win, 2, 2, Modifiers::shift());
    let range = |cx: &mut TestAppContext| {
        table(cx, &o)
            .read_with(cx, |t, _| t.delegate().range.clone())
            .expect("a range stands")
    };
    let mut wanted = GridSelection::new((0, 2), (2, 3));
    wanted.limit_to(4);
    assert_eq!(range(cx), wanted);
    let ctrl = cx.update(|cx| Modifiers::secondary_key(cx));
    click_cell(cx, o.win, 3, 1, ctrl);
    wanted.toggle_row(3);
    assert_eq!(range(cx), wanted);
}

/// How many cells the grid paints as selected.
fn marked(cx: &mut TestAppContext, o: &Opened) -> usize {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        let mark = cx.theme().primary.opacity(0.2);
        let quads = w.painted_quads();
        quads
            .iter()
            .filter(|q| q.background.as_solid() == Some(mark))
            .count()
    })
    .unwrap()
}

#[gpui_kit::test]
fn a_row_past_the_limit_is_not_tinted_unless_added(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    let table = table(cx, &o);
    let mut range = GridSelection::new((0, 2), (3, 3));
    let set = |cx: &mut TestAppContext, range: &GridSelection| {
        table.update(cx, |t, cx| {
            t.delegate_mut().range = Some(range.clone());
            cx.notify();
        });
    };
    let none = marked(cx, &o);
    set(cx, &range);
    assert_eq!(marked(cx, &o) - none, 8, "four rows of two cells");
    range.limit_to(3);
    set(cx, &range);
    assert_eq!(marked(cx, &o) - none, 6, "the fourth loaded row came later");
    range.toggle_row(3);
    set(cx, &range);
    assert_eq!(marked(cx, &o) - none, 10, "added whole, gutter included");
}

/// The list reports its viewport and its whole height, not a row's; two drawn cells tell the truth.
#[gpui_kit::test]
fn the_row_pitch_is_the_distance_between_two_drawn_rows(cx: &mut TestAppContext) {
    let o = browse(cx, "");
    let list = table(cx, &o).read_with(cx, |t, _| t.vertical_scroll_handle.clone());
    let apart = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            f32::from(w.find("cell-3-1").bounds().top() - w.find("cell-2-1").bounds().top())
        })
        .unwrap();
    let pitch = row_pitch(&list, 4).expect("the list has been laid out");
    assert!((pitch - apart).abs() < 0.01, "{pitch}, {apart}");
    assert_eq!(row_pitch(&list, 0), None);
    assert_eq!(row_pitch(&Default::default(), 4), None);
}
