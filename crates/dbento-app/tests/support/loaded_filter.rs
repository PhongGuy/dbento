//! A query result whose loaded rows are filtered.
use dbento_app::runner::Event;
use dbento_app::tab_model::{FILTER_DEBOUNCE, TabModel};
use dbento_core::CellRef;
use gpui_kit::{Entity, TestAppContext};

use super::{Opened, batches, opened};

pub const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, note TEXT); \
                     INSERT INTO t VALUES (1, 'ann', 'x'), (2, 'bob', NULL), (3, 'Joanna', 'y');";
pub const QUERY: &str = "SELECT id, name, note FROM t";

/// [`QUERY`] over [`T`] in a tab, its three rows loaded.
pub fn queried(cx: &mut TestAppContext) -> Opened {
    queried_with(cx, "")
}
/// [`queried`] on a connection with the extra settings `extra`.
pub fn queried_with(cx: &mut TestAppContext, extra: &str) -> Opened {
    let o = opened(cx, T, extra, 0);
    o.run(cx, QUERY);
    o.idle(cx);
    o
}
/// Filters result `stmt` at once, as Enter does.
pub fn narrow(cx: &mut TestAppContext, m: &Entity<TabModel>, stmt: usize, col: usize, text: &str) {
    m.update(cx, |m, cx| {
        assert!(m.type_loaded(stmt, col, text, cx), "{text} is taken");
        m.apply_loaded(stmt, cx);
    });
    cx.run_until_parked();
}
/// The first column of the rows result `stmt` shows.
pub fn firsts(cx: &mut TestAppContext, m: &Entity<TabModel>, stmt: usize) -> Vec<String> {
    m.read_with(cx, |m, _| {
        let s = &m.results()[stmt].store;
        (0..s.shown())
            .map(|r| match s.cell(r, 0) {
                Some(CellRef::Text(t)) => t.to_owned(),
                other => panic!("row {r}: {other:?}"),
            })
            .collect()
    })
}
pub fn shown(cx: &mut TestAppContext, o: &Opened) -> u64 {
    o.model(cx)
        .read_with(cx, |m, _| m.results()[0].store.shown())
}
/// Lets typing rest long enough to filter.
pub fn rest(cx: &mut TestAppContext) {
    cx.executor().advance_clock(FILTER_DEBOUNCE);
    cx.run_until_parked();
}
/// Adds the rows of `sql` to the first result as a stream does, without asking for their search.
pub fn arrive(m: &mut TabModel, sql: &str) {
    for batch in batches(sql).1 {
        m.apply(Event::Batch {
            run_id: m.run_id(),
            stmt: 0,
            batch,
        });
    }
}
