//! The results footer's Count: its button, the running count with Cancel, and the total.
use crate::support::{click_id, label_of, opened, present, wait_real};
use dbento_app::results_pane::{count_progress_label, count_tooltip, count_total_label};
use dbento_app::tab_model::CountState;
use gpui_kit::TestAppContext;
use std::time::Duration;

const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 20000000) SELECT x FROM r";

#[test]
fn the_count_labels_read_as_the_footer_shows_them() {
    assert_eq!(
        count_progress_label(Some(1_204_332), Duration::from_millis(4_300)),
        "Counting: 1,204,332 rows \u{b7} 4 s"
    );
    assert_eq!(
        count_progress_label(None, Duration::from_secs(12)),
        "Counting \u{b7} 12 s"
    );
    let total = |s: CountState, staged| count_total_label(&s, staged);
    assert_eq!(
        total(
            CountState::Done {
                rows: 1_204_332,
                extra_results: 0,
                at: std::time::SystemTime::UNIX_EPOCH,
                stale: false
            },
            false
        )
        .as_deref(),
        Some("1,204,332 rows total")
    );
    assert_eq!(
        total(
            CountState::Done {
                rows: 1,
                extra_results: 0,
                at: std::time::SystemTime::UNIX_EPOCH,
                stale: false
            },
            false
        )
        .as_deref(),
        Some("1 row total")
    );
    assert_eq!(
        total(
            CountState::Done {
                rows: 10,
                extra_results: 1,
                at: std::time::SystemTime::UNIX_EPOCH,
                stale: false
            },
            false
        )
        .as_deref(),
        Some("10 rows total and 1 more result set")
    );
    assert_eq!(
        total(
            CountState::Done {
                rows: 10,
                extra_results: 2,
                at: std::time::SystemTime::UNIX_EPOCH,
                stale: false
            },
            false
        )
        .as_deref(),
        Some("10 rows total and 2 more result sets")
    );
    assert_eq!(
        total(
            CountState::Done {
                rows: 2_500,
                extra_results: 0,
                at: std::time::SystemTime::UNIX_EPOCH,
                stale: false
            },
            true
        )
        .as_deref(),
        Some("2,500 rows in the table (unsaved changes not counted)")
    );
    assert_eq!(
        total(
            CountState::Cancelled {
                at_least: 1_204_332
            },
            false
        )
        .as_deref(),
        Some("at least 1,204,332 rows (cancelled)")
    );
    assert_eq!(
        total(CountState::Failed("timed out after 3 rows".into()), false).as_deref(),
        Some("timed out after 3 rows")
    );
    assert_eq!(total(CountState::Idle, false), None);
    assert_eq!(count_tooltip(false), "Count every row, read-only");
    assert_eq!(
        count_tooltip(true),
        "Count every row, read-only; the loaded result stops fetching"
    );
}

#[test]
fn a_cancelled_browse_count_has_no_figure() {
    // A browse's one count(*) has no partial figure, so its cancel carries 0.
    assert_eq!(
        count_total_label(&CountState::Cancelled { at_least: 0 }, true).as_deref(),
        Some("cancelled")
    );
}

#[gpui_kit::test]
fn the_footer_counts_a_parked_result_to_its_exact_total(cx: &mut TestAppContext) {
    // Read-only, so the count's cut of the parked result settles instead of draining.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert_eq!(
        label_of(cx, o.win, "result-count").as_deref(),
        Some("Count")
    );
    click_id(cx, o.win, "result-count");
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "result-count-total").as_deref() == Some("5,000 rows total")
    });
    assert!(
        !present(cx, o.win, "result-count"),
        "a finished count offers no second one"
    );
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 1_000, "the loaded rows stay")
    });
}

#[gpui_kit::test]
fn a_running_count_shows_its_rows_and_cancel_leaves_at_least(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, HUGE);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    click_id(cx, o.win, "result-count");
    wait_real(cx, "progress", |cx| {
        label_of(cx, o.win, "result-count-progress")
            .is_some_and(|l| l.starts_with("Counting: ") && !l.starts_with("Counting: 0 rows"))
    });
    click_id(cx, o.win, "result-count-cancel");
    wait_real(cx, "the cancel", |cx| {
        label_of(cx, o.win, "result-count-total")
            .is_some_and(|l| l.starts_with("at least ") && l.ends_with(" rows (cancelled)"))
    });
    assert!(
        present(cx, o.win, "result-count"),
        "a cancelled count can run again"
    );
}

#[gpui_kit::test]
fn a_complete_result_has_no_count(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    assert!(!present(cx, o.win, "result-count"));
}

#[gpui_kit::test]
fn a_count_closes_the_parked_stream_and_says_so(cx: &mut TestAppContext) {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert!(present(cx, o.win, "fetch-next"), "a parked stream fetches");
    click_id(cx, o.win, "result-count");
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "result-count-total").as_deref() == Some("5,000 rows total")
    });
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for Count/Export")
    );
    assert!(
        !present(cx, o.win, "fetch-next"),
        "a closed stream offers no fetch"
    );
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again with 10,000")
    );
}

/// Opens `lite` (writable unless `extra` says otherwise), parks `FIVE_K` at 1,000, sorts the
/// loaded rows locally when `sorted`, counts to the total, and returns the window.
fn counted_park(cx: &mut TestAppContext, extra: &str, sorted: bool) -> crate::support::Opened {
    let o = opened(cx, "", extra, 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, FIVE_K);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    if sorted {
        m.update(cx, |m, cx| {
            assert!(m.sort_loaded(0, 0, Some(true), cx), "the loaded rows sort")
        });
    }
    click_id(cx, o.win, "result-count");
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "result-count-total").as_deref() == Some("5,000 rows total")
    });
    wait_real(cx, "the closed stream", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.parked_at_cap().is_none())
    });
    o
}

#[gpui_kit::test]
fn a_count_on_a_writable_parked_query_offers_run_again(cx: &mut TestAppContext) {
    let o = counted_park(cx, "", false);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for Count/Export")
    );
    assert!(!present(cx, o.win, "fetch-next"));
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again with 10,000")
    );
}

#[gpui_kit::test]
fn a_count_on_a_locally_sorted_parked_query_offers_run_again(cx: &mut TestAppContext) {
    let o = counted_park(cx, "", true);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for Count/Export")
    );
    assert!(!present(cx, o.win, "fetch-next"));
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again with 10,000")
    );
    let m = o.model(cx);
    let run = m.read_with(cx, |m, _| m.run_id());
    click_id(cx, o.win, "run-again");
    wait_real(cx, "the second run", |cx| {
        m.read_with(cx, |m, _| {
            m.run_id() > run && m.results().first().is_some_and(|r| r.store.rows() > 1_000)
        })
    });
}
