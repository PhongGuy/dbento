//! A query result sorts its loaded rows; a browse sets its server sort through the guard.
use crate::support;
use crate::support::arrange::catch_up;
use crate::support::{fixture, opened, ready, wait_real};
use dbento_app::results::{Arrange, ResultStore};
use dbento_app::tab_model::Discard;
use dbento_core::{CellRef, Sort};
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::Arc;

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT NOT NULL, note TEXT); \
                 INSERT INTO t VALUES (1, 'b', 'x'), (2, 'a', NULL);";
const V: &str = "SELECT * FROM (VALUES (2, 'b'), (10, 'a'), (NULL, 'c'), (1, 'd'), ('x', 'e'))";

fn store(sql: &str) -> ResultStore {
    let (columns, batches) = support::batches(sql);
    let mut s = ResultStore::new(columns);
    for b in batches {
        s.push(b);
    }
    s
}
fn col(s: &ResultStore, c: usize) -> Vec<String> {
    (0..s.rows())
        .map(|r| match s.cell(r, c) {
            Some(CellRef::Text(t)) => t.to_owned(),
            Some(CellRef::Null) => "NULL".to_owned(),
            _ => "?".to_owned(),
        })
        .collect()
}

#[test]
fn numbers_sort_as_numbers_then_text_then_null() {
    let mut s = store(V);
    s.sort_local(0, false);
    assert_eq!(col(&s, 0), ["1", "2", "10", "x", "NULL"]);
    assert_eq!(col(&s, 1), ["d", "b", "a", "e", "c"], "whole rows move");
    assert_eq!(s.local_sort(), Some((0, false)));
    s.sort_local(0, true);
    assert_eq!(col(&s, 0), ["NULL", "x", "10", "2", "1"]);
    s.clear_local_sort();
    assert_eq!(col(&s, 0), ["2", "10", "NULL", "1", "x"]);
    assert_eq!(s.local_sort(), None);
}

#[test]
fn rows_arriving_after_a_sort_land_in_order() {
    // SQLite closes batches at 1,024 rows, so the second batch arrives after the sort.
    let (columns, batches) = support::batches(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000) SELECT x FROM r",
    );
    assert!(batches.len() >= 2);
    let mut batches = batches.into_iter();
    let mut s = ResultStore::new(columns);
    s.push(batches.next().unwrap());
    s.sort_local(0, true);
    assert_eq!(s.cell(0, 0), Some(CellRef::Text("1024")));
    for b in batches {
        s.push(b);
    }
    assert_eq!(catch_up(&mut s), 1);
    assert_eq!(s.rows(), 2000);
    assert_eq!(s.cell(0, 0), Some(CellRef::Text("2000")));
    assert_eq!(s.cell(1999, 0), Some(CellRef::Text("1")));
}

#[test]
fn a_push_leaves_the_sorted_order_alone() {
    let (columns, batches) = support::batches(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000) SELECT x FROM r",
    );
    let mut batches = batches.into_iter();
    let mut s = ResultStore::new(columns);
    s.push(batches.next().unwrap());
    s.sort_local(0, true);
    for b in batches {
        s.push(b);
    }
    assert_eq!((s.rows(), s.shown()), (2000, 1024), "the new rows wait");
    assert_eq!((s.searched(), s.unsearched()), (1024, 976));
    assert_eq!(s.cell(0, 0), Some(CellRef::Text("1024")));
    assert!(s.cell(1024, 0).is_none());
}

/// Ties, NULL and NaN in a numeric column and in a mixed one.
const TIES: &str = "CREATE TABLE t(v DOUBLE, w); \
     WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
     INSERT INTO t SELECT CASE x % 9 WHEN 0 THEN NULL WHEN 1 THEN 'NaN' ELSE x % 4 END, \
     CASE x % 7 WHEN 0 THEN NULL WHEN 1 THEN 'NaN' WHEN 2 THEN x % 3 ELSE 'w' || x % 5 END FROM r";

#[test]
fn placed_rows_stand_where_one_sort_puts_them() {
    let (columns, batches) = support::batches_of(TIES, "SELECT v, w FROM t");
    let order = |s: &ResultStore| -> Vec<_> { (0..s.shown()).map(|r| s.loaded_row(r)).collect() };
    for (col, descending) in [(0, false), (0, true), (1, false), (1, true)] {
        let mut fresh = ResultStore::new(Arc::clone(&columns));
        batches.iter().for_each(|b| fresh.push(b.clone()));
        fresh.sort_local(col, descending);
        let mut s = ResultStore::new(Arc::clone(&columns));
        s.sort_local(col, descending);
        for b in &batches {
            s.push(b.clone());
            let before = order(&s);
            let job = s.arrange().expect("rows wait");
            assert!(s.arrange().is_none(), "one job at a time");
            assert_eq!(order(&s), before);
            assert_eq!(s.land(job.run().unwrap()), 0, "it walks no row");
        }
        assert!(order(&s) == order(&fresh), "column {col}, {descending}");
        assert!(s.arrange().is_none(), "every row has its place");
        for row in [0, 1, 2_500, 4_999] {
            let loaded = s.loaded_row(row).unwrap();
            assert_eq!(s.shown_row(loaded), Some(row));
        }
        assert_eq!(s.shown_row(5_000), None);
    }
}

/// Runs the job `asks` gives over 5,000 rows and releases them at look `end`: the look at which it
/// stopped, or how many it took.
fn looks(asks: fn(&mut ResultStore) -> Arrange, end: usize) -> (usize, bool) {
    let (columns, batches) = support::batches_of(TIES, "SELECT v, w FROM t");
    let mut s = ResultStore::new(columns);
    batches.into_iter().for_each(|b| s.push(b));
    let job = asks(&mut s);
    let mut looks = 0;
    let found = job.run_watched(|| {
        looks += 1;
        if looks == end {
            s.release_rows();
        }
    });
    (looks, found.is_some())
}

#[test]
fn a_job_stops_midway_in_each_of_its_passes() {
    // Every row's key is read, then every row is placed: 20 looks each at 256 rows a look.
    let places: fn(&mut ResultStore) -> Arrange = |s| {
        let mut waiting = ResultStore::new(s.columns().into());
        waiting.sort_local(0, true);
        for b in support::batches_of(TIES, "SELECT v, w FROM t").1 {
            waiting.push(b);
        }
        *s = waiting;
        s.arrange().unwrap()
    };
    assert_eq!(looks(places, usize::MAX), (40, true));
    for end in [3, 25] {
        assert_eq!(looks(places, end), (end, false), "it went on");
    }
    // Every row is tested, then the sort's order is read for those that pass.
    let filters: fn(&mut ResultStore) -> Arrange = |s| {
        s.sort_local(0, true);
        s.set_column_text(1, "=w3", None);
        s.filter_scan().unwrap()
    };
    let (all, whole) = looks(filters, usize::MAX);
    assert!(whole && all > 20, "{all} looks");
    assert_eq!(looks(filters, all), (all, false), "it went on");
}

#[test]
fn a_job_that_only_sorts_is_no_filter() {
    let (columns, batches) = support::batches("SELECT 1 AS a");
    let mut s = ResultStore::new(columns);
    s.sort_local(0, false);
    s.push(batches[0].clone());
    let job = s.arrange().unwrap();
    assert!(s.awaits(job.id()));
    assert!(!s.holds_filter() && !s.awaits_other_filter() && !s.is_filtered());
}

#[test]
fn a_changed_sort_calls_off_the_job_and_leaves_no_row_waiting() {
    let (columns, batches) = support::batches_of(TIES, "SELECT v, w FROM t");
    type Change = fn(&mut ResultStore);
    let ways: [Change; 3] = [
        |s| s.sort_local(1, true),
        ResultStore::clear_local_sort,
        |s| s.sort_local(0, false),
    ];
    for change in ways {
        let mut s = ResultStore::new(Arc::clone(&columns));
        s.push(batches[0].clone());
        s.sort_local(0, false);
        s.push(batches[1].clone());
        let done = s.arrange().unwrap().run().unwrap();
        change(&mut s);
        assert_eq!((s.shown(), s.unsearched()), (2048, 0));
        let before: Vec<_> = (0..2048).map(|r| s.loaded_row(r)).collect();
        s.land(done);
        let after: Vec<_> = (0..2048).map(|r| s.loaded_row(r)).collect();
        assert_eq!(after, before);
    }
}

#[test]
fn an_answer_with_fewer_rows_than_the_sort_has_placed_takes_none_back() {
    let (columns, batches) = support::batches_of(TIES, "SELECT v, w FROM t");
    let mut s = ResultStore::new(columns);
    s.push(batches[0].clone());
    s.sort_local(0, false);
    s.set_column_text(1, "=w3", Some(dbento_core::Engine::Sqlite));
    let done = s.filter_scan().unwrap().run().unwrap();
    s.push(batches[1].clone());
    s.sort_local(0, true);
    s.sort_local(0, false);
    assert_eq!(s.land(done), 0, "the same sort again");
    assert_eq!(s.searched(), 1024);
    s.clear_column_filters();
    assert_eq!((s.shown(), s.unsearched()), (2048, 0));
}

#[test]
fn a_snapshot_places_the_waiting_rows_itself() {
    let (columns, batches) = support::batches_of(TIES, "SELECT v, w FROM t");
    let mut s = ResultStore::new(Arc::clone(&columns));
    s.sort_local(1, true);
    batches.iter().for_each(|b| s.push(b.clone()));
    let mut copy = s.snapshot();
    copy.place_waiting();
    assert_eq!((s.shown(), copy.shown(), copy.unsearched()), (0, 5000, 0));
    assert_eq!(copy.ledger_total(), copy.heap_bytes() as u64);
    catch_up(&mut s);
    assert!((0..5000).all(|r| s.loaded_row(r) == copy.loaded_row(r)));
}

#[gpui_kit::test]
fn a_query_sorts_its_loaded_rows_until_the_next_run(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let m = o.model(cx);
    assert!(m.update(cx, |m, cx| m.sort_loaded(0, 1, Some(false), cx)));
    m.read_with(cx, |m, _| {
        let s = &m.results()[0].store;
        assert_eq!(s.cell(0, 1), Some(CellRef::Text("a")));
        assert_eq!(s.local_sort(), Some((1, false)));
    });
    assert!(
        !m.update(cx, |m, cx| m.sort_loaded(0, 1, Some(false), cx)),
        "unchanged"
    );
    assert!(
        !m.update(cx, |m, cx| m.sort_loaded(0, 9, Some(false), cx)),
        "no such column"
    );
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.local_sort(), None)
    });
}

#[gpui_kit::test]
fn a_browse_sets_its_sort_through_the_guard(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = ready(cx, &fx, "t");
    assert!(
        !m.update(cx, |m, cx| m.sort_loaded(0, 1, Some(false), cx)),
        "a browse sorts on the server"
    );
    assert!(m.update(cx, |m, cx| m.set_sort(Some(Sort::new("name", true)), cx)));
    m.read_with(cx, |m, _| {
        let b = m.browse().unwrap();
        assert_eq!(b.sort_of("name"), Some(true));
        assert!(b.sql().contains("ORDER BY name DESC"), "{}", b.sql());
    });
    wait_real(cx, "the sorted browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    assert!(
        !m.update(cx, |m, cx| m.set_sort(Some(Sort::new("name", true)), cx)),
        "unchanged"
    );
    assert!(!m.update(cx, |m, cx| m.set_sort(Some(Sort::new("nope", false)), cx)));
    assert!(m.update(cx, |m, cx| m.stage_cell(0, 2, "z", cx)));
    assert!(!m.update(cx, |m, cx| m.set_sort(None, cx)));
    let q = m
        .read_with(cx, |m, _| m.discard_question().cloned())
        .unwrap();
    assert_eq!(q.action, Discard::SetSort(None));
    m.update(cx, |m, cx| m.answer_discard(q.id, true, cx));
    m.read_with(cx, |m, _| {
        assert!(m.browse().unwrap().browse().sort.is_none());
        assert!(m.edits().is_empty());
    });
}

#[gpui_kit::test]
fn a_local_sort_drops_the_selection_it_would_move(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT id, name FROM t ORDER BY id");
    o.idle(cx);
    let (m, pane) = (
        o.model(cx),
        o.shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone()),
    );
    let select = |cx: &mut TestAppContext| {
        cx.update_window(o.win, |_, w, cx| {
            pane.update(cx, |p, cx| p.select_row(0, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(pane.read_with(cx, |p, cx| p.current_row(cx)), Some(0));
    };
    select(cx);
    assert!(m.update(cx, |m, cx| m.sort_loaded(0, 1, Some(false), cx)));
    cx.run_until_parked();
    assert_eq!(
        pane.read_with(cx, |p, cx| p.current_row(cx)),
        None,
        "sorted"
    );
    select(cx);
    assert!(m.update(cx, |m, cx| m.sort_loaded(0, 1, None, cx)));
    cx.run_until_parked();
    assert_eq!(
        pane.read_with(cx, |p, cx| p.current_row(cx)),
        None,
        "restored"
    );
}

#[test]
fn nan_and_inf_text_sort_as_text() {
    let mut s = store(
        "SELECT * FROM (VALUES ('10'), ('NaN'), ('2'), ('inf'), ('-Infinity'), ('abc'), ('1e1'))",
    );
    s.sort_local(0, false);
    assert_eq!(
        col(&s, 0),
        ["2", "10", "1e1", "-Infinity", "NaN", "abc", "inf"]
    );
}

#[test]
fn infinite_reals_stored_as_numbers_still_sort_numerically() {
    // SQLite overflows 9e999 to an infinite REAL, which the driver renders as "inf".
    let mut s = store("SELECT * FROM (VALUES (9e999), (1.5), (-9e999), ('text'))");
    s.sort_local(0, false);
    assert_eq!(col(&s, 0), ["-inf", "1.5", "inf", "text"]);
}
