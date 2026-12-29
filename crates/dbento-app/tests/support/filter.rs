//! A browsed table with a filter row, and what its open field holds.
use dbento_app::results_pane::ResultsPane;
use dbento_core::RelationKind;
use gpui_kit::component::table::TableSelection;
use gpui_kit::{AppContext as _, Entity, Focusable as _, TestAppContext};

use super::{Opened, launched, wait_real};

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
