//! Rows landing above what the user picked in a sorted result: the selection, the open menu, the
//! view and the panels beside it stay on their row.
use crate::support::filter::{FIELD, pane, selection};
use crate::support::loaded_filter::{QUERY, T, arrive, narrow, queried};
use crate::support::{
    self, Opened, click_id, fixture, grid_offset, grid_table, label_of, opened, present, ready,
};
use dbento_app::results_pane::{ResultView, ResultsPane};
use dbento_app::staged::GridRow;
use dbento_app::tab_model::TabModel;
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AppContext as _, Bounds, Context, ElementId, Entity, InputEvent as _, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta, ScrollEvent, ScrollStrategy,
    SharedString, TestAppContext, point, px,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

const ABOVE: &str = "SELECT 0 AS id, 'Zed' AS name, 'n' AS note";

/// ann, bob and Joanna as 1, 2 and 3, sorted by that number.
fn sorted(cx: &mut TestAppContext) -> Opened {
    let o = queried(cx);
    sort(cx, &o, Some(false));
    o
}
fn sort(cx: &mut TestAppContext, o: &Opened, by: Option<bool>) {
    let m = o.model(cx);
    assert!(
        m.update(cx, |m, cx| m.sort_loaded(0, 0, by, cx)),
        "the loaded rows sort"
    );
    cx.run_until_parked();
}
fn bring(m: &mut TabModel, sql: &str, cx: &mut Context<TabModel>) {
    arrive(m, sql);
    m.search_new(cx);
    cx.notify();
}
/// Brings the rows of `sql` and lets them land.
fn land(cx: &mut TestAppContext, o: &Opened, sql: &str) {
    o.model(cx).update(cx, |m, cx| bring(m, sql, cx));
    cx.run_until_parked();
}
fn press(
    button: MouseButton,
    at: Bounds<Pixels>,
    modifiers: Modifiers,
) -> [gpui_kit::PlatformInput; 2] {
    presses(button, at, modifiers, 1)
}
/// The press and release that end `click_count` quick clicks.
fn presses(
    button: MouseButton,
    at: Bounds<Pixels>,
    modifiers: Modifiers,
    click_count: usize,
) -> [gpui_kit::PlatformInput; 2] {
    let position = at.center();
    let down = MouseDownEvent {
        button,
        position,
        modifiers,
        click_count,
        first_mouse: false,
    };
    let up = MouseUpEvent {
        button,
        position,
        modifiers,
        click_count,
    };
    [down.to_platform_input(), up.to_platform_input()]
}
fn bounds(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) -> Bounds<Pixels> {
    let id = id.into();
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).bounds()
    })
    .unwrap()
}
fn cell(row: usize, col: usize) -> SharedString {
    format!("cell-{row}-{col}").into()
}
fn click(cx: &mut TestAppContext, o: &Opened, row: usize, col: usize, modifiers: Modifiers) {
    let at = bounds(cx, o, cell(row, col));
    cx.update_window(o.win, |_, w, cx| {
        for input in press(MouseButton::Left, at, modifiers) {
            w.dispatch_event(input, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
}
fn open_menu(cx: &mut TestAppContext, o: &Opened, row: usize, col: usize) {
    cx.update_window(o.win, |_, w, cx| w.right_click(cell(row, col), cx))
        .unwrap();
    assert!(present(cx, o.win, "grid-menu-copy"), "the menu opens");
}
fn clipboard(cx: &mut TestAppContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|c| c.text())
}
fn copied(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    pane(cx, o).update(cx, |p, cx| p.copy_selection(cx))
}
fn show(cx: &mut TestAppContext, o: &Opened, view: ResultView) {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        pane.update(cx, |p, cx| p.set_view(view, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_menus_copy_takes_the_row_it_was_opened_on(cx: &mut TestAppContext) {
    let o = sorted(cx);
    open_menu(cx, &o, 1, 1);
    land(cx, &o, ABOVE);
    assert!(present(cx, o.win, "grid-menu-copy"), "the menu stays open");
    click_id(cx, o.win, "grid-menu-copy");
    assert_eq!(clipboard(cx).as_deref(), Some("bob"));
    assert_eq!(selection(cx, &o), TableSelection::Cell(2, 2));
}

/// The click meets the menu as drawn before the rows landed.
#[gpui_kit::test]
fn rows_landing_between_opening_and_clicking_do_not_move_the_menus_row(cx: &mut TestAppContext) {
    let o = sorted(cx);
    open_menu(cx, &o, 1, 1);
    let item = bounds(cx, &o, "grid-menu-copy-json");
    let m = o.model(cx);
    // Twice, so what the pane noted at the first landing is not what it drew.
    for sql in [ABOVE, "SELECT -1 AS id, 'Yan' AS name, 'n' AS note"] {
        m.update(cx, |m, cx| bring(m, sql, cx));
        cx.run_until_parked();
    }
    cx.update_window(o.win, |_, w, cx| {
        for input in press(MouseButton::Left, item, Modifiers::default()) {
            w.dispatch_event(input, cx);
        }
    })
    .unwrap();
    cx.run_until_parked();
    let text = clipboard(cx).expect("a copy");
    assert!(text.contains("bob"), "{text}");
}

#[gpui_kit::test]
fn a_selected_cell_and_row_follow(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click(cx, &o, 1, 1, Modifiers::default());
    land(cx, &o, ABOVE);
    assert_eq!(selection(cx, &o), TableSelection::Cell(2, 2));
    assert_eq!(copied(cx, &o).as_deref(), Some("bob"));
    let painted = grid_table(cx, &o).read_with(cx, |t, _| t.delegate().selection);
    assert_eq!(painted, TableSelection::Cell(2, 2), "the mark moves along");
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Row(1), cx));
    cx.run_until_parked();
    land(cx, &o, ABOVE);
    assert_eq!(selection(cx, &o), TableSelection::Row(2));
    // A column is the same column.
    grid_table(cx, &o).update(cx, |t, cx| t.set_selection(TableSelection::Column(1), cx));
    cx.run_until_parked();
    land(cx, &o, ABOVE);
    assert_eq!(selection(cx, &o), TableSelection::Column(1));
}

#[gpui_kit::test]
fn a_range_follows_and_leaves_out_what_lands_inside(cx: &mut TestAppContext) {
    let inside = "SELECT 0 AS id, 'Zed' AS name, 'n' AS note UNION ALL SELECT 2, 'cy', 'n'";
    let o = sorted(cx);
    let secondary = cx.update(|cx| Modifiers::secondary_key(cx));
    // Grown by a click, then by a key.
    click(cx, &o, 0, 1, Modifiers::default());
    click(cx, &o, 2, 1, Modifiers::shift());
    land(cx, &o, inside);
    assert_eq!(copied(cx, &o).as_deref(), Some("ann\nbob\nJoanna"));
    // 0 Zed, 1 ann, 2 bob, 2 cy, 3 Joanna: one that landed inside is added by hand.
    click(cx, &o, 3, 1, secondary);
    assert_eq!(copied(cx, &o).as_deref(), Some("ann\nbob\ncy\nJoanna"));
    land(cx, &o, ABOVE);
    assert_eq!(copied(cx, &o).as_deref(), Some("ann\nbob\ncy\nJoanna"));

    let o = sorted(cx);
    click(cx, &o, 0, 1, Modifiers::default());
    cx.simulate_keystrokes(o.win, "shift-down shift-down");
    cx.run_until_parked();
    land(cx, &o, inside);
    assert_eq!(copied(cx, &o).as_deref(), Some("ann\nbob\nJoanna"));
    cx.simulate_keystrokes(o.win, "shift-up");
    cx.run_until_parked();
    assert_eq!(
        copied(cx, &o).as_deref(),
        Some("ann\nbob\ncy"),
        "a moved corner takes in what is shown"
    );
}

#[gpui_kit::test]
fn a_menu_inside_a_range_moves_with_it(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click(cx, &o, 0, 1, Modifiers::default());
    click(cx, &o, 2, 1, Modifiers::shift());
    open_menu(cx, &o, 1, 1);
    land(cx, &o, ABOVE);
    let marks = |cx: &mut TestAppContext| {
        grid_table(cx, &o).read_with(cx, |t, _| {
            let d = t.delegate();
            let range = d.range.as_ref().map(|r| (r.anchor(), r.focus()));
            (t.selected_cell(), d.menu_cell, range)
        })
    };
    let range = Some(((1, 2), (3, 2)));
    assert_eq!(marks(cx), (Some((2, 2)), Some((2, 2)), range));
    click_id(cx, o.win, "grid-menu-copy");
    assert_eq!(clipboard(cx).as_deref(), Some("ann\nbob\nJoanna"));
    assert_eq!(marks(cx), (Some((3, 2)), None, range), "back on the corner");
}

/// Such a row is not tinted, so its menu acts on that row alone.
#[gpui_kit::test]
fn a_menu_on_a_row_that_landed_inside_a_range_drops_the_range(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click(cx, &o, 0, 1, Modifiers::default());
    click(cx, &o, 2, 1, Modifiers::shift());
    land(cx, &o, "SELECT 2 AS id, 'cy' AS name, 'n' AS note");
    open_menu(cx, &o, 2, 1);
    click_id(cx, o.win, "grid-menu-copy");
    assert_eq!(clipboard(cx).as_deref(), Some("cy"));
}

#[gpui_kit::test]
fn another_sort_drops_the_selection_and_closes_the_menu(cx: &mut TestAppContext) {
    let o = sorted(cx);
    open_menu(cx, &o, 1, 1);
    o.model(cx).update(cx, |m, cx| {
        assert!(m.sort_loaded(0, 0, Some(true), cx));
        bring(m, ABOVE, cx);
    });
    cx.run_until_parked();
    assert_eq!(selection(cx, &o), TableSelection::None);
    assert!(!present(cx, o.win, "grid-menu-copy"));
    let m = o.model(cx);
    open_menu(cx, &o, 1, 1);
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(selection(cx, &o), TableSelection::None);
    assert!(!present(cx, o.win, "grid-menu-copy"));
}

/// 300 rows, 1000 to 1299, sorted upwards.
fn long(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, "", "", 0);
    o.run(
        cx,
        "WITH RECURSIVE r(x) AS (SELECT 1000 UNION ALL SELECT x + 1 FROM r WHERE x < 1299) \
         SELECT x FROM r",
    );
    o.idle(cx);
    sort(cx, &o, Some(false));
    bounds(cx, &o, "result-grid");
    o
}
const TEN_ABOVE: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 10) SELECT x FROM r";

/// Scrolls to `y` and draws.
fn scroll_to(cx: &mut TestAppContext, o: &Opened, y: f32) {
    let list = grid_table(cx, o).read_with(cx, |t, _| t.vertical_scroll_handle.clone());
    list.0.borrow().base_handle.set_offset(point(px(0.), px(y)));
    bounds(cx, o, "result-grid");
}
/// Where the first cell of `row` is drawn.
fn drawn_at(cx: &mut TestAppContext, o: &Opened, row: usize) -> f32 {
    f32::from(bounds(cx, o, cell(row, 0)).top())
}

#[gpui_kit::test]
fn the_rows_in_view_stay_in_view(cx: &mut TestAppContext) {
    let o = long(cx);
    let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
    scroll_to(cx, &o, -20.4 * pitch);
    let before = drawn_at(cx, &o, 25);
    land(cx, &o, TEN_ABOVE);
    let after = drawn_at(cx, &o, 35);
    assert!((after - before).abs() < 0.1, "{before}, {after}");
    // Two landings with no frame between them count from the rows last drawn.
    let m = o.model(cx);
    for _ in 0..2 {
        m.update(cx, |m, cx| bring(m, TEN_ABOVE, cx));
        cx.run_until_parked();
    }
    let after = drawn_at(cx, &o, 55);
    assert!((after - before).abs() < 0.1, "{before}, {after}");
}

#[gpui_kit::test]
fn the_top_shows_the_rows_that_land_there(cx: &mut TestAppContext) {
    let o = long(cx);
    land(cx, &o, TEN_ABOVE);
    assert_eq!(grid_offset(cx, &o), 0.);
}

/// Rows land between the first row in view and the menu's.
#[gpui_kit::test]
fn an_open_menus_row_keeps_its_place(cx: &mut TestAppContext) {
    let o = long(cx);
    let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
    scroll_to(cx, &o, -20. * pitch);
    open_menu(cx, &o, 25, 0);
    let before = drawn_at(cx, &o, 25);
    land(cx, &o, "SELECT 1022 UNION ALL SELECT 1022");
    let after = drawn_at(cx, &o, 27);
    assert!((after - before).abs() < 0.1, "{before}, {after}");
}

/// The selected row is out of view or not; its new place must not stop the wheel.
#[gpui_kit::test]
fn a_wheel_motion_goes_on_over_a_landing(cx: &mut TestAppContext) {
    let o = long(cx);
    let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
    scroll_to(cx, &o, -20. * pitch);
    click(cx, &o, 25, 0, Modifiers::default());
    let at = bounds(cx, &o, "result-grid").center();
    let line = cx
        .update_window(o.win, |_, w, cx| {
            let position = at;
            let moved = MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers: Default::default(),
            };
            w.dispatch_event(moved.to_platform_input(), cx);
            w.render_frame(cx);
            let notch = ScrollEvent {
                position,
                delta: ScrollDelta::Lines(point(0., -3.)),
                ..Default::default()
            };
            w.dispatch_event(notch.to_platform_input(), cx);
            w.render_frame(cx);
            f32::from(w.line_height())
        })
        .unwrap();
    let frame = |cx: &mut TestAppContext, ms: u64| {
        cx.executor().advance_clock(Duration::from_millis(ms));
        cx.update_window(o.win, |_, w, cx| {
            w.simulate_next_frame(cx);
            w.render_frame(cx);
        })
        .unwrap();
    };
    frame(cx, 14);
    let part = grid_offset(cx, &o);
    assert!(part < -20. * pitch, "under way: {part}");
    land(cx, &o, TEN_ABOVE);
    for _ in 0..20 {
        frame(cx, 7);
    }
    let end = grid_offset(cx, &o);
    let want = -30. * pitch - 3. * line;
    assert!((end - want).abs() < 0.1, "{end}, {want}");
    assert_eq!(selection(cx, &o), TableSelection::Cell(35, 1));
}

/// A key asks the list to show its row at the next frame; rows land before that frame.
#[gpui_kit::test]
fn a_scroll_asked_for_before_a_landing_shows_the_row_it_meant(cx: &mut TestAppContext) {
    let o = long(cx);
    // Asked of the list itself, since the table would draw at once.
    let list = grid_table(cx, &o).read_with(cx, |t, _| t.vertical_scroll_handle.clone());
    list.scroll_to_item_strict(100, ScrollStrategy::Bottom);
    o.model(cx).update(cx, |m, cx| bring(m, TEN_ABOVE, cx));
    cx.run_until_parked();
    let last = |cx: &mut TestAppContext, row| present(cx, o.win, cell(row, 0));
    assert!(
        last(cx, 110) && !last(cx, 112),
        "the row meant ends the view"
    );
}

#[gpui_kit::test]
fn the_record_view_and_the_inspector_follow(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click_id(cx, o.win, "inspector-toggle");
    click(cx, &o, 1, 1, Modifiers::default());
    let shows = |cx: &mut TestAppContext, id: &'static str| label_of(cx, o.win, (id, 1usize));
    assert_eq!(shows(cx, "inspector-value").as_deref(), Some("bob"));
    land(cx, &o, ABOVE);
    assert_eq!(shows(cx, "inspector-value").as_deref(), Some("bob"));
    show(cx, &o, ResultView::Record);
    assert_eq!(shows(cx, "record-value").as_deref(), Some("bob"));
    land(cx, &o, ABOVE);
    assert_eq!(shows(cx, "record-value").as_deref(), Some("bob"));
    let row = pane(cx, &o).read_with(cx, |p, cx| p.current_row(cx));
    assert_eq!(row, Some(3));
}

#[gpui_kit::test]
fn the_value_panel_follows_without_reading_its_cell_again(cx: &mut TestAppContext) {
    let o = sorted(cx);
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    click(cx, &o, 1, 1, Modifiers::default());
    let panel = o.shell.read_with(cx, |s, _| s.value_panel().clone());
    let state = |cx: &mut TestAppContext| {
        panel.read_with(cx, |p, _| {
            let text = p.prepared().and_then(|p| p.text.clone());
            (p.generation(), p.copies(), text.map(|t| t.to_string()))
        })
    };
    let before = state(cx);
    assert_eq!(before.2.as_deref(), Some("bob"));
    land(cx, &o, ABOVE);
    assert_eq!(state(cx), before);
    let at = panel.read_with(cx, |p, _| p.showing()).unwrap();
    assert_eq!((at.row, at.col), (GridRow::Loaded(2), 1));
    // The same value on another row is another cell.
    click(cx, &o, 0, 1, Modifiers::default());
    assert_ne!(state(cx).0, before.0);
}

/// NULL has no address that tells one row's from another's.
#[gpui_kit::test]
fn a_null_on_another_row_is_another_cell(cx: &mut TestAppContext) {
    let o = sorted(cx);
    land(cx, &o, "SELECT 4 AS id, 'dan' AS name, NULL AS note");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    let panel = o.shell.read_with(cx, |s, _| s.value_panel().clone());
    let mut seen = Vec::new();
    for row in [1, 3] {
        click(cx, &o, row, 2, Modifiers::default());
        seen.push(panel.read_with(cx, |p, _| p.generation()));
    }
    assert_ne!(seen[0], seen[1]);
}

/// Down marks its cell anew once its text has filtered. A text called off before that marks
/// nothing when another filter comes later.
#[gpui_kit::test]
fn a_called_off_text_leaves_no_mark_behind(cx: &mut TestAppContext) {
    let o = sorted(cx);
    let m = o.model(cx);
    let down = |cx: &mut TestAppContext| {
        click_id(cx, o.win, (FIELD, 1usize));
        cx.simulate_input(o.win, "n");
        cx.update_window(o.win, |_, w, cx| {
            w.press("down", cx);
            m.update(cx, |m, cx| bring(m, ABOVE, cx));
        })
        .unwrap();
    };
    down(cx);
    cx.run_until_parked();
    assert_eq!(selection(cx, &o), TableSelection::Cell(0, 2));
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    cx.run_until_parked();
    down(cx);
    m.update(cx, |m, cx| m.clear_loaded_filters(0, cx));
    cx.run_until_parked();
    narrow(cx, &m, 0, 1, "ann");
    assert_eq!(selection(cx, &o), TableSelection::None);
}

/// Edits name rows by position, which a sort over the loaded rows changes, so the rows of a query
/// that a table is about to replace take none, even when its text is the table's own.
#[gpui_kit::test]
fn a_sorted_result_takes_no_delete(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    let state = m.read_with(cx, |m, _| m.browse().unwrap().clone());
    m.update(cx, |m, cx| {
        m.clear_browse(cx);
        m.run(state.sql().to_owned(), cx);
    });
    support::wait_real(cx, "the query", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.rows() == 3)
        })
    });
    m.update(cx, |m, cx| {
        assert!(m.sort_loaded(0, 0, Some(true), cx));
        m.set_browse(state, cx);
        assert!(!m.browse_result() && !m.editable());
        assert!(!m.delete_rows(&[GridRow::Loaded(0)], cx));
        assert!(m.edits().is_empty());
    });
}

/// Only a table's rows take a draft, and rows join those at the end.
#[gpui_kit::test]
fn a_changed_draft_stays_on_its_row_as_rows_arrive(cx: &mut TestAppContext) {
    let o = support::filter::browsed(cx, "t");
    o.shell.update(cx, |s, cx| s.toggle_value_panel(cx));
    click(cx, &o, 1, 1, Modifiers::default());
    bounds(cx, &o, "value-panel");
    let panel = o.shell.read_with(cx, |s, _| s.value_panel().clone());
    let editor = panel.read_with(cx, |p, _| p.draft().cloned()).unwrap();
    cx.update_window(o.win, |_, w, cx| {
        editor.update(cx, |e, cx| e.focus(w, cx));
        w.input("x", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let pinned = |cx: &mut TestAppContext| {
        panel.read_with(cx, |p, cx| {
            let text = p.draft().map(|d| d.read(cx).value().to_string());
            (p.pinned().map(|at| (at.row, at.col)), text)
        })
    };
    let before = pinned(cx);
    assert_eq!(before.0, Some((GridRow::Loaded(1), 1)));
    land(cx, &o, "SELECT 0 AS id, 'Zed' AS name, 9 AS n");
    assert_eq!(pinned(cx), before);
    assert!(panel.update(cx, |p, cx| p.apply(cx)));
    let m = o.model(cx);
    assert!(m.read_with(cx, |m, _| m.edits().cell(1, 1).is_some()));
}

/// The model tells the panels of a landing in the order they came, so one may ask the pane for its
/// cursor before the pane was told.
#[gpui_kit::test]
fn the_cursor_reads_its_row_before_the_pane_has_caught_up(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let fx = fixture(T, "");
    let m = cx.new(|_| TabModel::new(support::spec(&fx, "lite")));
    let pane: Rc<RefCell<Option<Entity<ResultsPane>>>> = Rc::default();
    let seen: Rc<RefCell<Vec<_>>> = Rc::default();
    let _sub = cx.update(|cx| {
        let (pane, seen) = (Rc::clone(&pane), Rc::clone(&seen));
        cx.observe(&m, move |m, cx| {
            let Some(pane) = pane.borrow().clone() else {
                return;
            };
            let p = pane.read(cx);
            let store = m.read(cx).results().first().map(|r| &r.store);
            if let (Some(at), Some(row), Some(store)) =
                (p.cursor_cell(cx), p.current_row(cx), store)
                && let GridRow::Loaded(shown) = at.row
            {
                let behind = p.table().read(cx).selection() != TableSelection::Cell(row, 2);
                seen.borrow_mut()
                    .push((store.loaded_row(shown), row as u64 == shown, behind));
            }
        })
    });
    let model = m.clone();
    let (_win, made) = support::open_window(cx, Default::default(), |window, cx| {
        cx.new(|cx| ResultsPane::new(model, window, cx))
    })
    .unwrap();
    *pane.borrow_mut() = Some(made.clone());
    m.update(cx, |m, cx| m.run(QUERY.into(), cx));
    support::wait_idle(cx, &m);
    support::wait_real(cx, "the rows", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.rows() == 3)
        })
    });
    m.update(cx, |m, cx| m.sort_loaded(0, 0, Some(false), cx));
    cx.run_until_parked();
    made.update(cx, |p, cx| {
        p.table().update(cx, |t, cx| t.set_selected_cell(1, 2, cx))
    });
    cx.run_until_parked();
    m.update(cx, |m, cx| bring(m, ABOVE, cx));
    cx.run_until_parked();
    let seen = seen.borrow();
    assert!(
        seen.iter().any(|s| s.2),
        "asked ahead of the pane: {seen:?}"
    );
    assert!(
        seen.iter().all(|s| (s.0, s.1) == (Some(1), true)),
        "{seen:?}"
    );
}

fn dispatch(cx: &mut TestAppContext, o: &Opened, input: gpui_kit::PlatformInput) {
    cx.update_window(o.win, |_, w, cx| w.dispatch_event(input, cx))
        .unwrap();
    cx.run_until_parked();
}
/// Lets the rows of `sql` land and the pane hear of it, then sends `inputs` to the frame before.
fn undrawn(cx: &mut TestAppContext, o: &Opened, sql: &str, inputs: [gpui_kit::PlatformInput; 2]) {
    let (m, win) = (o.model(cx), o.win);
    let waiting = Rc::new(RefCell::new(Some(inputs)));
    let left = Rc::clone(&waiting);
    let landed = cx.update(|cx| {
        cx.observe(&m, move |m, cx| {
            if m.read(cx).results()[0].store.unplaced() > 0 {
                return;
            }
            let Some(inputs) = waiting.borrow_mut().take() else {
                return;
            };
            // A test draws once no effect is left, so this runs after the pane's and before that.
            cx.defer(move |cx| {
                cx.defer(move |cx| {
                    cx.defer(move |cx| {
                        win.update(cx, |_, w, cx| {
                            for input in inputs {
                                w.dispatch_event(input, cx);
                            }
                        })
                        .unwrap();
                    });
                });
            });
        })
    });
    m.update(cx, |m, cx| bring(m, sql, cx));
    cx.run_until_parked();
    drop(landed);
    assert!(left.borrow().is_none(), "the rows land");
}

/// Every press here meets a frame drawn before the rows landed above.
#[gpui_kit::test]
fn a_press_takes_the_row_that_was_drawn_under_it(cx: &mut TestAppContext) {
    let secondary = cx.update(|cx| Modifiers::secondary_key(cx));
    let plain = Modifiers::default();
    let o = sorted(cx);
    let at = bounds(cx, &o, cell(1, 1));
    undrawn(cx, &o, ABOVE, press(MouseButton::Left, at, plain));
    assert_eq!(copied(cx, &o).as_deref(), Some("bob"));
    assert_eq!(selection(cx, &o), TableSelection::Cell(2, 2));

    let o = sorted(cx);
    click(cx, &o, 0, 1, plain);
    let at = bounds(cx, &o, cell(2, 1));
    let shift = press(MouseButton::Left, at, Modifiers::shift());
    undrawn(cx, &o, ABOVE, shift);
    assert_eq!(copied(cx, &o).as_deref(), Some("ann\nbob\nJoanna"));

    let o = sorted(cx);
    click(cx, &o, 0, 1, plain);
    let at = bounds(cx, &o, cell(2, 1));
    undrawn(cx, &o, ABOVE, press(MouseButton::Left, at, secondary));
    let rows = copied(cx, &o).expect("two whole rows");
    assert!(rows.contains("ann") && rows.contains("Joanna"), "{rows}");
    assert!(!rows.contains("bob") && !rows.contains("Zed"), "{rows}");

    let o = sorted(cx);
    let at = bounds(cx, &o, cell(1, 1));
    undrawn(cx, &o, ABOVE, press(MouseButton::Right, at, plain));
    click_id(cx, o.win, "grid-menu-copy");
    assert_eq!(clipboard(cx).as_deref(), Some("bob"));
}

#[gpui_kit::test]
fn a_scrolled_press_takes_the_row_that_was_drawn_under_it(cx: &mut TestAppContext) {
    let o = long(cx);
    let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
    for (button, row) in [(MouseButton::Left, 25), (MouseButton::Right, 36)] {
        scroll_to(cx, &o, (5. - row as f32) * pitch);
        let at = bounds(cx, &o, cell(row, 0));
        undrawn(cx, &o, TEN_ABOVE, press(button, at, Modifiers::default()));
        assert_eq!(selection(cx, &o), TableSelection::Cell(row + 10, 1));
    }
}

/// Rows land and are drawn while the button is down: at the top another row comes under the
/// pointer, further down the same row gets another place.
#[gpui_kit::test]
fn rows_landing_during_a_click_do_not_take_it(cx: &mut TestAppContext) {
    let o = long(cx);
    let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
    for (y, row) in [(0., 5), (-20. * pitch, 25)] {
        scroll_to(cx, &o, y);
        let at = bounds(cx, &o, cell(row, 0));
        let [down, up] = press(MouseButton::Left, at, Modifiers::default());
        dispatch(cx, &o, down);
        land(cx, &o, TEN_ABOVE);
        bounds(cx, &o, "result-grid");
        dispatch(cx, &o, up);
        assert_eq!(selection(cx, &o), TableSelection::Cell(row + 10, 1));
    }
}

/// Right of the last column a press picks the whole row, as it does on a cell already picked.
#[gpui_kit::test]
fn a_press_that_picks_a_whole_row_follows_too(cx: &mut TestAppContext) {
    let o = long(cx);
    let cell_at = bounds(cx, &o, cell(5, 0));
    let grid = bounds(cx, &o, "result-grid");
    let mut beside = cell_at;
    beside.origin.x = grid.right() - px(60.);
    assert!(beside.left() > cell_at.right(), "room beside the column");
    let plain = Modifiers::default();
    let [down, up] = press(MouseButton::Left, beside, plain);
    dispatch(cx, &o, down);
    land(cx, &o, TEN_ABOVE);
    bounds(cx, &o, "result-grid");
    dispatch(cx, &o, up);
    assert_eq!(selection(cx, &o), TableSelection::Row(15));

    let o = long(cx);
    undrawn(cx, &o, TEN_ABOVE, press(MouseButton::Left, beside, plain));
    assert_eq!(selection(cx, &o), TableSelection::Row(15));

    let o = long(cx);
    click(cx, &o, 5, 0, plain);
    let [down, up] = press(MouseButton::Left, cell_at, plain);
    dispatch(cx, &o, down);
    land(cx, &o, TEN_ABOVE);
    bounds(cx, &o, "result-grid");
    dispatch(cx, &o, up);
    assert_eq!(selection(cx, &o), TableSelection::Row(15));
}

#[gpui_kit::test]
fn a_double_click_opens_the_note_on_the_row_drawn_under_it(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click(cx, &o, 1, 1, Modifiers::default());
    let at = bounds(cx, &o, cell(1, 1));
    let second = presses(MouseButton::Left, at, Modifiers::default(), 2);
    undrawn(cx, &o, ABOVE, second);
    assert_eq!(selection(cx, &o), TableSelection::Cell(2, 2));
    assert!(
        present(cx, o.win, "readonly-note"),
        "the double-click is heard"
    );
}

#[gpui_kit::test]
fn rows_landing_during_a_click_on_a_header_do_not_stop_its_sort(cx: &mut TestAppContext) {
    let o = long(cx);
    let at = bounds(cx, &o, ("result-col", 0usize));
    let [down, up] = press(MouseButton::Left, at, Modifiers::default());
    dispatch(cx, &o, down);
    land(cx, &o, TEN_ABOVE);
    bounds(cx, &o, "result-grid");
    dispatch(cx, &o, up);
    let sort = o
        .model(cx)
        .read_with(cx, |m, _| m.results()[0].store.local_sort());
    assert_eq!(sort, Some((0, true)));
}

/// The picked cell has moved to the place where the press finds another row still drawn; to the
/// kit that was a second click on it, which picks the row.
#[gpui_kit::test]
fn a_click_beside_a_picked_cell_that_moved_picks_a_cell(cx: &mut TestAppContext) {
    let o = sorted(cx);
    click(cx, &o, 0, 1, Modifiers::default());
    let at = bounds(cx, &o, cell(1, 1));
    let click = press(MouseButton::Left, at, Modifiers::default());
    undrawn(cx, &o, ABOVE, click);
    assert_eq!(selection(cx, &o), TableSelection::Cell(2, 2));
    assert_eq!(copied(cx, &o).as_deref(), Some("bob"));
}

/// Rows land above the picked cell, both out of view and between it and the first row in view.
#[gpui_kit::test]
fn a_picked_cell_in_view_keeps_its_place_over_many_landings(cx: &mut TestAppContext) {
    for (top, row) in [(0., 5), (20., 25)] {
        let o = long(cx);
        let pitch = drawn_at(cx, &o, 1) - drawn_at(cx, &o, 0);
        scroll_to(cx, &o, -top * pitch);
        click(cx, &o, row, 0, Modifiers::default());
        let before = drawn_at(cx, &o, row);
        let mut now = row;
        for i in 0..40 {
            let (sql, rows) = match i % 2 {
                0 => ("SELECT 1002 UNION ALL SELECT 1003", 2),
                _ => (TEN_ABOVE, 10),
            };
            land(cx, &o, sql);
            now += rows;
            assert_eq!(selection(cx, &o), TableSelection::Cell(now, 1));
            let after = drawn_at(cx, &o, now);
            assert!((after - before).abs() < 0.1, "{i}: {before}, {after}");
        }
    }
}
