//! A browsed table with a filter row, and what its open field holds.
use dbento_app::results_pane::ResultsPane;
use dbento_core::RelationKind;
use gpui_kit::component::table::TableSelection;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext};

use super::{Opened, label_of, launched, wait_real};

pub const FIELD: &str = "column-filter";
pub const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER); \
                     INSERT INTO t VALUES (1, 'ann', 5), (2, 'bob', 7), (3, 'Joanna', NULL); \
                     CREATE TABLE loose(a TEXT, b TEXT); INSERT INTO loose VALUES ('x', 'y');";

/// Table `name` of [`T`] opened in a tab, its rows loaded.
pub fn browsed(cx: &mut TestAppContext, name: &str) -> Opened {
    let o = launched(cx, T, "");
    o.open_relation(cx, name, RelationKind::Table);
    let model = o.model(cx);
    wait_real(cx, "the browse", |cx| {
        model.read_with(cx, |m, _| m.browse_result() && !m.running())
    });
    cx.run_until_parked();
    o
}
/// Waits for the browse to hold `rows` rows.
pub fn landed(cx: &mut TestAppContext, o: &Opened, rows: u64) {
    let model = o.model(cx);
    wait_real(cx, "the filtered rows", |cx| {
        model.read_with(cx, |m, _| {
            m.browse_result() && !m.running() && m.results()[0].store.rows() == rows
        })
    });
    cx.run_until_parked();
}
pub fn conditions(cx: &mut TestAppContext, o: &Opened) -> Vec<String> {
    o.model(cx).read_with(cx, |m, _| {
        let filters = m.column_filters().iter();
        filters
            .map(|c| format!("{} {}", c.column(), c.text()))
            .collect()
    })
}
pub fn pane(cx: &mut TestAppContext, o: &Opened) -> Entity<ResultsPane> {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone())
}
pub fn selection(cx: &mut TestAppContext, o: &Opened) -> TableSelection {
    pane(cx, o).read_with(cx, |p, cx| p.table().read(cx).selection())
}
pub fn open_field(cx: &mut TestAppContext, o: &Opened) -> Option<usize> {
    pane(cx, o).read_with(cx, |p, cx| p.open_filter_column(cx))
}
pub fn typed(cx: &mut TestAppContext, o: &Opened) -> String {
    pane(cx, o).read_with(cx, |p, cx| {
        p.column_filter_input().read(cx).value().to_string()
    })
}
pub fn editing(cx: &mut TestAppContext, o: &Opened) -> bool {
    pane(cx, o).read_with(cx, |p, _| p.editing().is_some())
}
pub fn grid_focused(cx: &mut TestAppContext, o: &Opened) -> bool {
    let pane = pane(cx, o);
    cx.update_window(o.win, |_, w, cx| {
        let table = pane.read(cx).table().clone();
        table.focus_handle(cx).is_focused(w)
    })
    .unwrap()
}
/// Runs what the fields hold and waits for `rows` rows.
pub fn enter(cx: &mut TestAppContext, o: &Opened, rows: u64) {
    cx.simulate_keystrokes(o.win, "enter");
    landed(cx, o, rows);
}
/// Types `text` in the WHERE bar, over what it holds, without running it.
pub fn type_where(cx: &mut TestAppContext, o: &Opened, text: &str) {
    let input = pane(cx, o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| {
        input.update(cx, |s, cx| {
            s.set_value("", w, cx);
            s.focus(w, cx);
        });
        w.input(text, cx);
    })
    .unwrap();
}
pub fn where_text(cx: &mut TestAppContext, o: &Opened) -> String {
    pane(cx, o).read_with(cx, |p, cx| p.filter_input().read(cx).value().to_string())
}
/// The reason under the WHERE bar.
pub fn reason(cx: &mut TestAppContext, o: &Opened) -> Option<String> {
    label_of(cx, o.win, "browse-filter-error")
}
/// Presses Tab from the WHERE bar until `id` has the focus, then Enter.
pub fn enter_on(cx: &mut TestAppContext, o: &Opened, id: &'static str) {
    let input = pane(cx, o).read_with(cx, |p, _| p.filter_input().clone());
    cx.update_window(o.win, |_, w, cx| input.focus_handle(cx).focus(w, cx))
        .unwrap();
    let reached = (0..80).any(|_| {
        cx.update_window(o.win, |_, w, cx| {
            w.press("tab", cx);
            w.render_frame(cx);
            w.find(id).focused() == Some(true)
        })
        .unwrap()
    });
    assert!(reached, "Tab reaches {id}");
    cx.update_window(o.win, |_, w, cx| w.press("enter", cx))
        .unwrap();
}
