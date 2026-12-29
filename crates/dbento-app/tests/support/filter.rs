//! A browsed table with a filter row, and what its open field holds.
use dbento_core::RelationKind;
use gpui_kit::TestAppContext;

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
