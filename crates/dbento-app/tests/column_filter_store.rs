//! Column filters over a result store: what is shown, in which order, as rows come and go.
use crate::support;
use dbento_app::results::{FilterScan, ResultLedger, ResultStore};
use dbento_core::{CellRef, Engine, FilterTextError, ResultBatch};

const ROWS: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
     SELECT x AS id, CASE x % 5 WHEN 0 THEN NULL ELSE 'item ' || (x * 7919 % 5000) END AS name, \
     x % 10 AS digit FROM r";

fn empty(sql: &str) -> (ResultStore, Vec<ResultBatch>) {
    let (columns, batches) = support::batches(sql);
    (ResultStore::new(columns), batches)
}
fn full() -> ResultStore {
    let (mut s, batches) = empty(ROWS);
    assert!(batches.len() > 2, "the rows come in several batches");
    for b in batches {
        s.push(b);
    }
    s
}
fn ids(s: &ResultStore) -> Vec<i64> {
    (0..s.shown())
        .map(|r| match s.cell(r, 0) {
            Some(CellRef::Text(t)) => t.parse().unwrap(),
            other => panic!("row {r}: {other:?}"),
        })
        .collect()
}
/// Lands `scan`, then every scan the rows that arrived meanwhile need; says how many ran.
fn land(s: &mut ResultStore, scan: Option<FilterScan>) -> usize {
    let mut scan = scan;
    let mut ran = 0;
    while let Some(next) = scan {
        s.land_filter(next.run().expect("nothing stopped it"));
        scan = s.catch_up();
        ran += 1;
    }
    ran
}
/// Searches the rows no scan has seen yet.
fn catch_up(s: &mut ResultStore) -> usize {
    let scan = s.catch_up();
    land(s, scan)
}
/// Types `text` in column `col` and asks for the scan it needs, if any.
fn ask(s: &mut ResultStore, col: usize, text: &str) -> Option<FilterScan> {
    s.set_column_text(col, text, Some(Engine::Sqlite));
    s.filter_scan()
}
fn filter(s: &mut ResultStore, col: usize, text: &str) {
    let scan = ask(s, col, text);
    land(s, scan);
}

#[test]
fn filters_narrow_the_shown_rows_and_keep_the_loaded_ones() {
    let mut s = full();
    assert_eq!((s.shown(), s.is_filtered()), (5000, false));
    filter(&mut s, 0, "<=20");
    assert_eq!(ids(&s), (1..=20).collect::<Vec<_>>());
    assert_eq!((s.shown(), s.rows()), (20, 5000));
    assert!(s.cell(20, 0).is_none(), "nothing past the last match");
    filter(&mut s, 2, "=3");
    assert_eq!(ids(&s), [3, 13], "every filter must pass");
    filter(&mut s, 1, "null");
    assert_eq!(s.shown(), 0);
    assert_eq!(
        s.column_filters().collect::<Vec<_>>(),
        [(0, "<=20"), (1, "null"), (2, "=3")]
    );
    filter(&mut s, 1, " ");
    assert_eq!(ids(&s), [3, 13]);
    s.clear_column_filters();
    assert_eq!((s.shown(), s.is_filtered()), (5000, false));
    assert!(s.column_field(0).is_none());
}

#[test]
fn a_text_that_does_not_read_keeps_the_last_filter() {
    let mut s = full();
    filter(&mut s, 0, "<=20");
    assert!(ask(&mut s, 0, "<=").is_none());
    let field = s.column_field(0).unwrap();
    assert_eq!(field.text(), "<=");
    assert_eq!(field.error(), Some(FilterTextError::Unfinished));
    assert_eq!(field.applied(), Some("<=20"));
    assert_eq!(s.shown(), 20);
    // The same test written another way needs no new scan.
    assert!(ask(&mut s, 0, "<= 20").is_none());
    assert_eq!(s.column_field(0).unwrap().error(), None);
    // An error on a column that never filtered filters nothing.
    assert!(ask(&mut s, 2, "=").is_none());
    assert_eq!(s.column_filters().count(), 1);
}

#[test]
fn typing_changes_no_row_until_the_scan_is_asked_for() {
    let mut s = full();
    filter(&mut s, 0, "<=20");
    let mark = s.filter_mark();
    assert!(mark.is_some());
    s.set_column_text(0, "<=3", Some(Engine::Sqlite));
    let field = s.column_field(0).unwrap();
    assert_eq!((field.text(), field.applied()), ("<=3", Some("<=20")));
    assert_eq!((s.shown(), s.filter_mark()), (20, mark));
    // The text typed in between is gone, not the filter before it.
    s.set_column_text(0, "<=", Some(Engine::Sqlite));
    assert_eq!(s.column_field(0).unwrap().applied(), Some("<=20"));
    filter(&mut s, 0, "<=3");
    assert_eq!(s.shown(), 3);
    assert_ne!(s.filter_mark(), mark, "another filter took over");
    s.clear_column_filters();
    assert_eq!((s.filter_mark(), s.holds_filter()), (None, false));
}

#[test]
fn columns_of_one_name_filter_apart() {
    let (mut s, batches) = empty("SELECT 1 AS a, 2 AS a UNION ALL SELECT 2, 9");
    for b in batches {
        s.push(b);
    }
    filter(&mut s, 1, "=2");
    assert_eq!(ids(&s), [1]);
    assert!(s.column_field(0).is_none());
}

#[test]
fn a_sort_and_a_filter_combine_in_either_order() {
    let mut a = full();
    filter(&mut a, 2, "=3");
    a.sort_local(1, true);
    let mut b = full();
    b.sort_local(1, true);
    filter(&mut b, 2, "=3");
    assert_eq!(a.shown(), 500);
    assert_eq!(ids(&a), ids(&b));
    let sorted: Vec<i64> = ids(&a);
    a.clear_column_filters();
    let kept: Vec<i64> = ids(&a).into_iter().filter(|id| id % 10 == 3).collect();
    assert_eq!(kept, sorted, "the full order was kept");
    b.clear_local_sort();
    assert!(ids(&b).is_sorted() && b.shown() == 500);
}

#[test]
fn rows_that_arrive_wait_until_a_scan_has_searched_them() {
    for sorted in [false, true] {
        let (mut s, batches) = empty(ROWS);
        let mut batches = batches.into_iter();
        s.push(batches.next().unwrap());
        if sorted {
            s.sort_local(1, false);
        }
        filter(&mut s, 2, "=3");
        assert!(s.catch_up().is_none(), "every row was searched");
        let (mark, shown, first) = (s.filter_mark(), ids(&s), s.rows());
        for b in batches {
            s.push(b);
            assert_eq!(ids(&s), shown, "nothing is tested as it arrives");
            assert_eq!(s.searched(), first);
        }
        assert_eq!(s.rows(), 5000);
        assert_eq!(catch_up(&mut s), 1, "one scan takes them all");
        assert_eq!((s.searched(), s.filter_mark()), (5000, mark));
        let mut rebuilt = full();
        if sorted {
            rebuilt.sort_local(1, false);
        }
        filter(&mut rebuilt, 2, "=3");
        assert_eq!(ids(&s), ids(&rebuilt), "sorted {sorted}");
    }
}

#[test]
fn rows_that_arrive_during_a_catch_up_wait_for_the_next() {
    for sorted in [false, true] {
        let (mut s, batches) = empty(ROWS);
        if sorted {
            s.sort_local(1, true);
        }
        let mut batches = batches.into_iter();
        s.push(batches.next().unwrap());
        filter(&mut s, 2, "=3");
        let mark = s.filter_mark();
        s.push(batches.next().unwrap());
        let second = s.rows();
        let scan = s.catch_up().unwrap();
        assert!(s.awaits(&scan) && s.is_filtered());
        for b in batches {
            s.push(b);
            assert!(s.catch_up().is_none(), "one scan at a time");
        }
        assert!(
            ask(&mut s, 2, "=3").is_none() && s.awaits(&scan),
            "the same filter asked for again leaves it running"
        );
        s.land_filter(scan.run().unwrap());
        assert_eq!((s.searched(), s.filter_mark()), (second, mark));
        assert!(ids(&s).iter().all(|&id| id as u64 <= second));
        assert_eq!(catch_up(&mut s), 1, "each batch is searched once");
        assert_eq!((s.searched(), s.shown()), (5000, 500));
        assert_eq!(s.filter_mark(), mark, "still the same filter");
        let mut rebuilt = full();
        if sorted {
            rebuilt.sort_local(1, true);
        }
        filter(&mut rebuilt, 2, "=3");
        assert_eq!(ids(&s), ids(&rebuilt), "sorted {sorted}");
    }
}

#[test]
fn a_sort_over_rows_not_searched_yet_leaves_them_out() {
    let (mut s, batches) = empty(ROWS);
    let mut batches = batches.into_iter();
    s.push(batches.next().unwrap());
    let first = s.rows();
    filter(&mut s, 2, "=3");
    for b in batches {
        s.push(b);
    }
    s.sort_local(0, true);
    let last = ids(&s)[0];
    assert!(last as u64 <= first && last % 10 == 3, "{last}");
    assert!(ids(&s).iter().rev().is_sorted());
    // A copy holds the same rows and knows how many were searched.
    let copy = s.snapshot();
    assert_eq!((copy.searched(), copy.rows()), (first, 5000));
    s.clear_local_sort();
    assert!(ids(&s).is_sorted());
    catch_up(&mut s);
    assert_eq!(ids(&s), (3..=5_000).step_by(10).collect::<Vec<_>>());
}

#[test]
fn another_filter_replaces_a_catch_up_and_searches_every_row() {
    let (mut s, batches) = empty(ROWS);
    let mut batches = batches.into_iter();
    s.push(batches.next().unwrap());
    filter(&mut s, 2, "=3");
    let mark = s.filter_mark();
    for b in batches {
        s.push(b);
    }
    let catching = s.catch_up().unwrap();
    let other = ask(&mut s, 2, "=4").unwrap();
    assert!(catching.run().is_none(), "a replaced catch-up stops");
    // Back at the shown filter the rows it has not searched still wait.
    let back = ask(&mut s, 2, "=3").expect("some rows were not searched");
    assert!(other.run().is_none() && s.awaits(&back));
    let other = ask(&mut s, 2, "=4").unwrap();
    assert_eq!(land(&mut s, Some(other)), 1);
    assert_ne!(s.filter_mark(), mark);
    assert_eq!(s.searched(), 5000);
    assert_eq!(ids(&s), (4..=5_000).step_by(10).collect::<Vec<_>>());
    s.clear_column_filters();
    assert_eq!((s.searched(), s.shown()), (5000, 5000));
    assert!(s.catch_up().is_none(), "nothing to search without a filter");
}

#[test]
fn a_filter_over_no_rows_searches_the_first_that_arrive() {
    let (mut s, batches) = empty(ROWS);
    filter(&mut s, 2, "=3");
    assert_eq!((s.searched(), s.is_filtered()), (0, true));
    for b in batches {
        s.push(b);
    }
    assert_eq!((s.searched(), s.shown(), s.rows()), (0, 0, 5000));
    assert_eq!(catch_up(&mut s), 1);
    assert_eq!((s.searched(), s.shown()), (5000, 500));
}

#[test]
fn a_scan_lands_over_rows_that_arrived_meanwhile() {
    let (mut s, batches) = empty(ROWS);
    let mut batches = batches.into_iter();
    s.push(batches.next().unwrap());
    let first = s.rows();
    let scan = ask(&mut s, 2, "=3").unwrap();
    assert!(s.awaits(&scan) && s.holds_filter() && !s.is_filtered());
    let done = scan.run().unwrap();
    for b in batches {
        s.push(b);
    }
    s.land_filter(done);
    assert_eq!(s.searched(), first, "what it saw shows at once");
    assert!(s.is_filtered() && ids(&s).iter().all(|&id| id as u64 <= first));
    assert_eq!(catch_up(&mut s), 1);
    assert_eq!(s.shown(), 500);
}

#[test]
fn a_batch_arriving_while_another_filter_is_scanned_waits_for_it() {
    for sorted in [false, true] {
        let (mut s, batches) = empty(ROWS);
        let mut batches = batches.into_iter();
        s.push(batches.next().unwrap());
        if sorted {
            s.sort_local(1, false);
        }
        filter(&mut s, 2, "=3");
        let shown = ids(&s);
        let done = ask(&mut s, 2, "=4").unwrap().run().unwrap();
        for b in batches {
            s.push(b);
        }
        assert!(s.catch_up().is_none(), "the other filter's scan goes first");
        assert_eq!(ids(&s), shown, "the filter in force took no new rows");
        land(&mut s, Some(done));
        let mut rebuilt = full();
        if sorted {
            rebuilt.sort_local(1, false);
        }
        filter(&mut rebuilt, 2, "=4");
        assert_eq!(ids(&s), ids(&rebuilt), "sorted {sorted}");
    }
}

#[test]
fn a_landing_never_searches_what_arrived_meanwhile() {
    let small = support::batches(ROWS);
    let wide = support::batches(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
         SELECT x, hex(zeroblob(5000)) AS wide, x % 10 AS digit FROM r",
    );
    for (columns, batches) in [small, wide] {
        let mut s = ResultStore::new(columns);
        let done = ask(&mut s, 2, "=3").unwrap().run().unwrap();
        for b in &batches {
            s.push(b.clone());
        }
        let rows = s.rows();
        s.land_filter(done);
        assert_eq!((s.is_filtered(), s.searched(), s.shown()), (true, 0, 0));
        assert_eq!(catch_up(&mut s), 1);
        assert_eq!((s.searched(), s.shown()), (rows, rows / 10));
    }
}

#[test]
fn only_the_latest_scan_lands() {
    let mut s = full();
    let first = ask(&mut s, 0, "<=20").unwrap();
    let second = ask(&mut s, 0, "<=2").unwrap();
    assert!(!s.awaits(&first));
    assert!(first.run().is_none(), "a replaced scan stops");
    land(&mut s, Some(second));
    assert_eq!(ids(&s), [1, 2]);
    // An answer that finished before it was replaced, or for another run's rows, is dropped.
    let late = ask(&mut s, 0, "<=9").unwrap().run().unwrap();
    s.clear_column_filters();
    s.land_filter(late);
    assert_eq!((s.shown(), s.is_filtered()), (5000, false));
    let scan = ask(&mut s, 0, "<=9").unwrap();
    drop(s);
    assert!(scan.run().is_none(), "a dropped store stops its scan");
}

#[test]
fn a_snapshot_keeps_the_filter_and_the_ledger_pays_for_it() {
    let (columns, batches) = support::batches(ROWS);
    let ledger = ResultLedger::new();
    let mut s = ResultStore::with_ledger(columns, &ledger);
    for b in batches {
        s.push(b);
    }
    let bare = ledger.total();
    filter(&mut s, 2, "=3");
    assert!(ledger.total() > bare);
    assert_eq!(ledger.total(), s.heap_bytes() as u64);
    let copy = s.snapshot();
    s.clear_column_filters();
    assert_eq!(ledger.total(), bare);
    assert_eq!((copy.shown(), s.shown()), (500, 5000));
}

#[test]
fn a_closed_result_gives_its_filter_back() {
    let (columns, batches) = support::batches(ROWS);
    let ledger = ResultLedger::new();
    let mut s = ResultStore::with_ledger(columns, &ledger);
    for b in batches {
        s.push(b);
    }
    filter(&mut s, 0, "<=20");
    let scan = ask(&mut s, 0, "<=30").unwrap();
    s.release_rows();
    assert_eq!((s.shown(), s.is_filtered(), ledger.total()), (0, false, 0));
    assert!(!s.awaits(&scan));
    assert!(scan.run().is_none(), "the scan stopped");
}

#[test]
fn rows_shown_newest_first_are_read_in_that_order() {
    let (mut s, batches) = empty(ROWS);
    for b in batches {
        s.push_newest(b);
    }
    // The trim cuts into a batch, whose hidden rows must stay hidden.
    assert_eq!(s.trim_oldest(3_001, usize::MAX), 1_999);
    filter(&mut s, 2, "=0");
    let newest_first: Vec<i64> = (2_000..=5_000).rev().step_by(10).collect();
    assert_eq!(ids(&s), newest_first);
}

#[test]
fn going_back_to_the_shown_filter_stops_the_scan_for_another() {
    let mut s = full();
    filter(&mut s, 2, "=3");
    let mark = s.filter_mark();
    let other = ask(&mut s, 2, "=4").unwrap();
    assert!(ask(&mut s, 2, "=3").is_none(), "the rows already follow it");
    assert!(!s.awaits(&other) && other.run().is_none());
    assert_eq!((s.filter_mark(), s.shown()), (mark, 500));
    assert_eq!(s.column_filters().collect::<Vec<_>>(), [(2, "=3")]);
}

#[test]
fn a_snapshot_names_no_filter_that_its_rows_may_not_follow() {
    let mut s = full();
    filter(&mut s, 2, "=3");
    let _pending = ask(&mut s, 2, "=4").unwrap();
    let copy = s.snapshot();
    assert_eq!((copy.shown(), copy.is_filtered()), (500, true));
    assert_eq!(copy.column_filters().count(), 0);
}

#[test]
fn rows_that_move_the_loaded_ones_end_the_filter() {
    let (_, batches) = support::batches(ROWS);
    let mut s = full();
    filter(&mut s, 2, "=3");
    assert_eq!(s.trim_oldest(5_000, usize::MAX), 0);
    assert!(s.is_filtered(), "nothing was trimmed");
    assert_eq!(s.trim_oldest(4_000, usize::MAX), 1_000);
    assert_eq!((s.shown(), s.holds_filter()), (4_000, false));
    assert!(s.column_field(2).is_none());
    filter(&mut s, 2, "=3");
    s.push_newest(batches[0].clone());
    assert_eq!((s.shown(), s.holds_filter()), (s.rows(), false));
    assert!(s.column_field(2).is_none());
    s.sort_local(0, false);
    assert_eq!(s.shown(), s.rows());
}

#[test]
fn a_released_result_takes_no_filter() {
    let mut s = full();
    s.release_rows();
    assert!(ask(&mut s, 0, "<=20").is_none());
    assert!(s.column_field(0).is_none() && !s.holds_filter());
}

#[test]
fn a_scan_lands_over_a_sort_that_changed_meanwhile() {
    let mut s = full();
    let done = ask(&mut s, 2, "=3").unwrap().run().unwrap();
    s.sort_local(1, true);
    s.land_filter(done);
    let mut rebuilt = full();
    rebuilt.sort_local(1, true);
    filter(&mut rebuilt, 2, "=3");
    assert_eq!(ids(&s), ids(&rebuilt));
    let done = ask(&mut s, 2, "=4").unwrap().run().unwrap();
    s.clear_local_sort();
    s.land_filter(done);
    assert_eq!(ids(&s), (4..=5_000).step_by(10).collect::<Vec<_>>());
}

#[test]
fn a_shown_row_says_whether_its_own_cell_is_a_number() {
    let (mut s, batches) = empty("SELECT * FROM (VALUES (1, 'a'), ('x', 'b'), (2, 'b'), (3, 'a'))");
    for b in batches {
        s.push(b);
    }
    filter(&mut s, 1, "=b");
    assert!(!s.is_number(0, 0) && s.is_number(1, 0));
    assert!(!s.is_number(2, 0), "past the shown rows");
}

#[test]
fn the_ledger_follows_a_filtered_push_and_sort() {
    let (columns, batches) = support::batches(ROWS);
    let ledger = ResultLedger::new();
    let mut s = ResultStore::with_ledger(columns, &ledger);
    let mut batches = batches.into_iter();
    s.push(batches.next().unwrap());
    filter(&mut s, 2, "=3");
    let mut before = ledger.total();
    for b in batches {
        let held = b.heap_bytes() as u64;
        s.push(b);
        assert_eq!(ledger.total(), before + held, "untested rows have no bits");
        catch_up(&mut s);
        assert_eq!(ledger.total(), s.heap_bytes() as u64);
        assert!(ledger.total() > before + held, "the new bits are paid for");
        before = ledger.total();
    }
    s.sort_local(1, false);
    assert_eq!(ledger.total(), s.heap_bytes() as u64);
    // Four bytes for each loaded row the sort orders; the filter's own order kept its length.
    assert!(ledger.total() >= before + 4 * 4_000);
    s.clear_local_sort();
    assert_eq!(ledger.total(), s.heap_bytes() as u64);
    drop(s);
    assert_eq!(ledger.total(), 0);
}

#[test]
fn a_scan_stops_midway() {
    let mut s = full();
    let mut looks = 0;
    let whole = ask(&mut s, 1, "nowhere").unwrap();
    assert!(whole.run_watched(|| looks += 1).is_some());
    // Rows can be megabytes each, so a scan may not go far between two looks at its stop.
    assert!(looks >= 5000 / 256, "{looks} looks at 5,000 rows");
    // Each way to give a scan up ends it at the look in which it happens.
    type GivesUp = fn(&mut ResultStore);
    let ways: [GivesUp; 3] = [
        ResultStore::clear_column_filters,
        ResultStore::release_rows,
        |s| assert!(ask(s, 1, "elsewhere").is_some()),
    ];
    for gives_up in ways {
        let mut s = full();
        let scan = ask(&mut s, 1, "nothing").unwrap();
        let mut looks = 0;
        let stopped = scan.run_watched(|| {
            looks += 1;
            if looks == 7 {
                gives_up(&mut s);
            }
        });
        assert!(stopped.is_none());
        assert_eq!(looks, 7, "it went on");
    }
}

/// `rows` rows as [`ROWS`] makes them, sorted when `sorted`, without a filter.
fn filled(rows: u64, sorted: bool) -> (ResultStore, Vec<ResultBatch>) {
    let (mut s, batches) = empty(&ROWS.replace("5000", &rows.to_string()));
    for b in &batches {
        s.push(b.clone());
    }
    if sorted {
        s.sort_local(1, true);
    }
    (s, batches)
}

/// A landing is on the main thread, so it may not read the shown rows off the bits again. The
/// store counts only that walk itself; the timings cover any other.
#[test]
fn a_landing_walks_no_loaded_row() {
    for (rows, sorted) in [
        (5_000, false),
        (5_000, true),
        (50_000, false),
        (50_000, true),
    ] {
        let (plain, batches) = filled(rows, sorted);
        for text in ["=3", "<=4", "!null"] {
            let what = format!("{text} over {rows}, sorted {sorted}");
            let mut s = plain.snapshot();
            let first = ask(&mut s, 2, text).unwrap().run().unwrap();
            assert_eq!(s.land_filter(first), 0, "the first scan, {what}");
            s.push(batches[0].clone());
            let more = s.catch_up().unwrap().run().unwrap();
            assert_eq!(s.land_filter(more), 0, "the catch-up, {what}");
            let mut fresh = plain.snapshot();
            fresh.push(batches[0].clone());
            filter(&mut fresh, 2, text);
            assert_eq!(ids(&s), ids(&fresh), "{what}");
        }
    }
}

#[test]
fn rows_sorted_in_during_a_scan_leave_its_order_right() {
    let (mut s, batches) = filled(5_000, true);
    let first = ask(&mut s, 2, "<=4").unwrap();
    s.push(batches[1].clone());
    assert_eq!(s.land_filter(first.run().unwrap()), 0);
    let mut before = filled(5_000, true).0;
    filter(&mut before, 2, "<=4");
    assert_eq!(ids(&s), ids(&before), "the new rows wait");
    let more = s.catch_up().unwrap();
    s.push(batches[2].clone());
    assert_eq!(s.land_filter(more.run().unwrap()), 0);
    assert_eq!(catch_up(&mut s), 1);
    let mut fresh = filled(5_000, true).0;
    fresh.push(batches[1].clone());
    fresh.push(batches[2].clone());
    filter(&mut fresh, 2, "<=4");
    assert_eq!(ids(&s), ids(&fresh));
}

#[test]
fn a_sort_changed_during_a_scan_is_followed_by_the_landing() {
    type Resort = fn(&mut ResultStore);
    let ways: [(&str, Resort, u64); 3] = [
        ("changed", |s| s.sort_local(0, true), 5_000),
        ("cleared", ResultStore::clear_local_sort, 5_000),
        (
            "set again",
            |s| {
                s.sort_local(0, true);
                s.sort_local(1, true);
            },
            0,
        ),
    ];
    for (what, resort, walked) in ways {
        let (mut s, _) = filled(5_000, true);
        let scan = ask(&mut s, 2, "<=4").unwrap();
        resort(&mut s);
        assert_eq!(s.land_filter(scan.run().unwrap()), walked, "{what}");
        let (mut fresh, _) = filled(5_000, true);
        resort(&mut fresh);
        filter(&mut fresh, 2, "<=4");
        assert_eq!(ids(&s), ids(&fresh), "{what}");
    }
}
