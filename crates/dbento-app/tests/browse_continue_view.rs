//! The footer of an expired browse offers to continue in place, and a sorted continuation
//! says rows may have moved.
use crate::support::{Opened, grid_offset, grid_table, label_of, launched, present, wait_real};
use dbento_app::results_pane::{MORE_ROWS_RELEASED, fetch_next_label, skip_notice};
use dbento_app::runner::{Event, ParkEnd};
use dbento_core::RelationKind;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::time::Duration;

const BIG: &str = "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
    INSERT INTO big SELECT x, 'v' FROM r;";

/// `big` opened as the explorer does, parked at the default 1,000-row cap, then expired.
fn expired_big(cx: &mut TestAppContext, sort: Option<&str>) -> Opened {
    expired_big_by(cx, sort, ParkEnd::Idle)
}

/// As `expired_big`, with the park ended for the reason `by` gives.
fn expired_big_by(cx: &mut TestAppContext, sort: Option<&str>, by: ParkEnd) -> Opened {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    if let Some(column) = sort {
        assert!(
            m.update(cx, |m, cx| m.cycle_sort(column, cx)),
            "the sort cycles"
        );
        wait_real(cx, "the sorted park", |cx| {
            m.read_with(cx, |m, _| {
                m.parked_at_cap().is_some()
                    && m.results()[0]
                        .sql
                        .ends_with(&format!("ORDER BY {column} ASC, id ASC"))
            })
        });
    }
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::ParkExpired { run_id, by });
        m.cancel();
        cx.notify();
    });
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| m.continuation().is_some())
    });
    o
}

#[test]
fn the_continuing_note_reads_as_the_spec_says() {
    assert_eq!(
        MORE_ROWS_RELEASED,
        "More rows available (connection released)"
    );
}

#[gpui_kit::test]
fn fetch_next_continues_an_expired_browse_in_place(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    assert_eq!(
        label_of(cx, o.win, "fetch-next").as_deref(),
        Some(fetch_next_label(1_000).as_str())
    );
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "raise-limit"));
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}

#[gpui_kit::test]
fn a_count_on_a_parked_browse_leaves_fetch_next_that_loads_more(cx: &mut TestAppContext) {
    let o = launched(cx, BIG, "");
    o.open_relation(cx, "big", RelationKind::Table);
    let m = o.model(cx);
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    cx.update_window(o.win, |_, w, cx| w.click("count", cx))
        .unwrap();
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("1,000 of 5,000 rows")
    });
    wait_real(cx, "the continue offer", |cx| {
        label_of(cx, o.win, "footer-note").as_deref() == Some(MORE_ROWS_RELEASED)
    });
    assert_eq!(
        label_of(cx, o.win, "fetch-next").as_deref(),
        Some(fetch_next_label(1_000).as_str())
    );
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000 of 5,000 rows")
    });
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "fetch-all").as_deref(),
        Some("Fetch all 5,000")
    );
}

#[gpui_kit::test]
fn the_status_bar_says_paused_for_a_browse_that_can_continue(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    assert_eq!(
        label_of(cx, o.win, "status-paused").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "status-truncated"));
}

#[gpui_kit::test]
fn a_sorted_continuation_says_rows_may_move(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("v"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    let want = skip_notice(1_000);
    wait_real(cx, "the notice", |cx| {
        label_of(cx, o.win, "notice").as_deref() == Some(want.as_str())
    });
}

fn scroll_to_end(cx: &mut TestAppContext, o: &Opened) {
    grid_table(cx, o).update(cx, |t, cx| t.scroll_to_row(999, cx));
    assert!(present(cx, o.win, "result-grid"), "the grid renders");
    assert_ne!(grid_offset(cx, o), 0.0, "the grid did not scroll");
}

#[gpui_kit::test]
fn scrolling_to_the_end_continues_an_expired_browse(cx: &mut TestAppContext) {
    let o = expired_big(cx, None);
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.run_id());
    scroll_to_end(cx, &o);
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
    assert!(
        m.read_with(cx, |m, _| m.run_id()) > before,
        "a keyset continuation ran"
    );
}

// A guard: it passes on unchanged code too, and must keep passing once scrolling loads.
#[gpui_kit::test]
fn scrolling_never_continues_a_sorted_browse(cx: &mut TestAppContext) {
    let o = expired_big(cx, Some("v"));
    let m = o.model(cx);
    let before = m.read_with(cx, |m, _| m.run_id());
    scroll_to_end(cx, &o);
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(present(cx, o.win, "result-grid"));
    }
    assert_eq!(m.read_with(cx, |m, _| m.run_id()), before);
    assert_eq!(
        label_of(cx, o.win, "footer-rows").as_deref(),
        Some("1,000+ rows")
    );
}

#[gpui_kit::test]
fn a_browse_closed_by_its_lifetime_continues_in_place(cx: &mut TestAppContext) {
    let o = expired_big_by(cx, None, ParkEnd::Lifetime(Duration::from_secs(300)));
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some(MORE_ROWS_RELEASED)
    );
    assert!(!present(cx, o.win, "run-again"));
    cx.update_window(o.win, |_, w, cx| w.click("fetch-next", cx))
        .unwrap();
    wait_real(cx, "the second thousand", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2,000+ rows")
    });
}
