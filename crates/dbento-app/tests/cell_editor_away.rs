//! The in-cell editor scrolled out of view, by rows and by columns: it keeps the caret, the
//! typed text and its Enter and Escape.
use crate::support::{Opened, launched, present, wait_real};
use dbento_app::results_pane::ResultsPane;
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, Focusable as _, ScrollDelta, TestAppContext, point, px};

// The two ways out of view. Both start from column 1 of row 0.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Way {
    Rows,
    Columns,
}
const WAYS: [Way; 2] = [Way::Rows, Way::Columns];

fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
// Forty columns and 300 rows, with "ab" typed over the cell at row 0, column 1.
fn editing(cx: &mut TestAppContext) -> Opened {
    let columns: Vec<String> = (1..40).map(|i| format!("c{i} TEXT")).collect();
    let setup = format!(
        "CREATE TABLE wide(id INTEGER PRIMARY KEY, {}); \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300) \
         INSERT INTO wide(id) SELECT i FROM n;",
        columns.join(", ")
    );
    let o = launched(cx, &setup, "");
    o.open_relation(cx, "wide", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the browse", |cx| {
        m.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    cx.update_window(o.win, |_, w, cx| {
        table.update(cx, |t, cx| t.set_selected_cell(0, 2, cx));
        table.read(cx).focus_handle(cx).focus(w, cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.simulate_keystrokes(o.win, "f2");
    cx.simulate_input(o.win, "ab");
    assert!(present(cx, o.win, "cell-editor"), "the editor opened");
    o
}
// Scrolls the cell out of view or back, with the shell drawn anew each time as a wheel does.
fn scroll(cx: &mut TestAppContext, o: &Opened, way: Way, away: bool) {
    match way {
        Way::Rows => {
            let dy = px(if away { -2000. } else { 4000. });
            cx.update_window(o.win, |_, w, cx| {
                w.scroll("result-grid", ScrollDelta::Pixels(point(px(0.), dy)), cx)
            })
            .unwrap();
        }
        Way::Columns => {
            let table = pane(cx, o).read_with(cx, |p, _| p.table().clone());
            table.update(cx, |t, cx| {
                t.scroll_to_col(if away { 40 } else { 1 }, cx);
            });
        }
    }
    for _ in 0..3 {
        cx.run_until_parked();
        o.shell.update(cx, |_, cx| cx.notify());
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(400));
    }
    assert_eq!(present(cx, o.win, "cell-editor"), !away, "{way:?}");
}
fn text(cx: &mut TestAppContext, o: &Opened) -> String {
    pane(cx, o).read_with(cx, |p, cx| p.cell_editor().read(cx).value().to_string())
}
fn open(cx: &mut TestAppContext, o: &Opened) -> bool {
    pane(cx, o).read_with(cx, |p, _| p.editing().is_some())
}
fn staged(cx: &mut TestAppContext, o: &Opened) -> usize {
    o.model(cx).read_with(cx, |m, _| m.edits().len())
}
fn key(cx: &mut TestAppContext, o: &Opened, key: &str) {
    cx.simulate_keystrokes(o.win, key);
    cx.run_until_parked();
}

#[gpui_kit::test]
fn typing_goes_on_after_the_cell_was_out_of_view(cx: &mut TestAppContext) {
    for way in WAYS {
        let o = editing(cx);
        scroll(cx, &o, way, true);
        scroll(cx, &o, way, false);
        cx.simulate_input(o.win, "c");
        assert_eq!(text(cx, &o), "abc", "{way:?}");
    }
}

#[gpui_kit::test]
fn enter_stages_and_escape_drops_in_view_again_and_out_of_it(cx: &mut TestAppContext) {
    for way in WAYS {
        for back in [true, false] {
            for (press, edits) in [("enter", 1), ("escape", 0)] {
                let o = editing(cx);
                scroll(cx, &o, way, true);
                if back {
                    scroll(cx, &o, way, false);
                }
                key(cx, &o, press);
                let at = format!("{way:?}, back {back}, {press}");
                assert!(!open(cx, &o), "{at}: the editor closed");
                assert_eq!(staged(cx, &o), edits, "{at}");
            }
        }
    }
}

#[gpui_kit::test]
fn typing_out_of_view_brings_the_cell_back(cx: &mut TestAppContext) {
    for way in WAYS {
        let o = editing(cx);
        scroll(cx, &o, way, true);
        cx.simulate_input(o.win, "c");
        assert!(present(cx, o.win, "cell-editor"), "{way:?}: back in view");
        assert_eq!(text(cx, &o), "abc", "{way:?}");
    }
}

#[gpui_kit::test]
fn the_palette_opens_over_a_cell_out_of_view_and_gives_the_caret_back(cx: &mut TestAppContext) {
    for way in WAYS {
        let o = editing(cx);
        scroll(cx, &o, way, true);
        key(cx, &o, "secondary-p");
        assert!(present(cx, o.win, "palette"), "{way:?}");
        key(cx, &o, "escape");
        scroll(cx, &o, way, true);
        assert!(!present(cx, o.win, "palette"), "{way:?}");
        cx.simulate_input(o.win, "c");
        assert_eq!(text(cx, &o), "abc", "{way:?}");
    }
}

#[gpui_kit::test]
fn typing_in_a_cell_wider_than_the_grid_leaves_the_scroll_alone(cx: &mut TestAppContext) {
    let o = editing(cx);
    let table = pane(cx, &o).read_with(cx, |p, _| p.table().clone());
    let handle = table.read_with(cx, |t, _| t.horizontal_scroll_handle.clone());
    let wide = handle.bounds().size.width + px(400.);
    o.model(cx)
        .update(cx, |m, cx| m.set_column_widths(0, &[(1, wide)], cx));
    pane(cx, &o).update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(table.read_with(cx, |t, _| t.col_width(2)), Some(wide));
    // The left edge out of view, then the right one: some of the cell shows either way.
    let before = table.read_with(cx, |t, _| t.col_width(1)).unwrap();
    for x in [-before - px(200.), px(0.)] {
        handle.set_offset(point(x, px(0.)));
        for text in ["c", "d"] {
            cx.simulate_input(o.win, text);
            cx.run_until_parked();
            assert_eq!(handle.offset().x, x, "typing {text}");
        }
    }
}
