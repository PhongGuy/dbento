//! The results footer's count: the running count with Cancel, the total beside the loaded
//! rows, and the note when a count closed the open stream. Count itself is in the toolbar.
use crate::support::{click_id, label_of, opened, present, wait_real};
use dbento_app::results_pane::clock_hm;
use dbento_app::tab_model::{CountState, CountTool, TabModel};
use gpui_kit::{Entity, TestAppContext};

const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 20000000) SELECT x FROM r";

fn parked(cx: &mut TestAppContext, extra: &str, sql: &str) -> crate::support::Opened {
    let o = opened(cx, "", extra, 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, sql);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    o
}
// The footer's "counted HH:MM", from the model's own time so a minute boundary cannot split them.
fn counted_text(cx: &mut TestAppContext, m: &Entity<TabModel>) -> String {
    m.read_with(cx, |m, _| {
        let count = &m.results()[0].count;
        let CountState::Done { at, .. } = count else {
            panic!("not counted: {count:?}")
        };
        format!("counted {}", clock_hm(*at))
    })
}

#[gpui_kit::test]
fn a_count_reads_loaded_of_total_beside_the_rows(cx: &mut TestAppContext) {
    let o = parked(cx, "read_only = true", FIVE_K);
    let m = o.model(cx);
    assert!(!present(cx, o.win, "result-count"), "Count left the footer");
    click_id(cx, o.win, "count");
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("1,000 of 5,000 rows")
    });
    let want = counted_text(cx, &m);
    assert_eq!(label_of(cx, o.win, "result-count-total"), Some(want));
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 1_000, "the loaded rows stay")
    });
}

#[gpui_kit::test]
fn a_running_count_shows_its_rows_and_cancel_says_how_far_it_got(cx: &mut TestAppContext) {
    let o = parked(cx, "read_only = true", HUGE);
    let m = o.model(cx);
    click_id(cx, o.win, "count");
    wait_real(cx, "progress", |cx| {
        label_of(cx, o.win, "result-count-progress")
            .is_some_and(|l| l.starts_with("counting ") && !l.starts_with("counting 0 rows"))
    });
    assert_eq!(
        label_of(cx, o.win, "footer-rows").as_deref(),
        Some("1,000+ rows")
    );
    click_id(cx, o.win, "result-count-cancel");
    wait_real(cx, "the cancel", |cx| {
        label_of(cx, o.win, "result-count-total")
            .is_some_and(|l| l.starts_with("count cancelled at ") && l.ends_with("+ rows"))
    });
    assert!(!present(cx, o.win, "result-count-progress"));
    let t = m.read_with(cx, |m, _| m.count_tool(Some(0)));
    assert!(
        matches!(t, CountTool::Ready { ix: 0, .. }),
        "a cancelled count can run again: {t:?}"
    );
}

#[gpui_kit::test]
fn a_complete_result_shows_no_count_text(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    assert_eq!(label_of(cx, o.win, "footer-rows").as_deref(), Some("1 row"));
    assert!(!present(cx, o.win, "result-count-total"));
    assert!(!present(cx, o.win, "result-count-progress"));
}

/// Parks `FIVE_K` at 1,000 (sorted locally when `sorted`), counts it from the toolbar and
/// waits for the closed stream.
fn counted_park(cx: &mut TestAppContext, extra: &str, sorted: bool) -> crate::support::Opened {
    let o = parked(cx, extra, FIVE_K);
    let m = o.model(cx);
    if sorted {
        m.update(cx, |m, cx| {
            assert!(m.sort_loaded(0, 0, Some(true), cx), "the loaded rows sort")
        });
    }
    assert!(present(cx, o.win, "fetch-next"), "a parked stream fetches");
    click_id(cx, o.win, "count");
    wait_real(cx, "the total", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("1,000 of 5,000 rows")
    });
    wait_real(cx, "the closed stream", |cx| {
        m.read_with(cx, |m, _| !m.running() && m.parked_at_cap().is_none())
    });
    o
}

#[gpui_kit::test]
fn a_count_closes_the_parked_stream_and_says_so(cx: &mut TestAppContext) {
    let o = counted_park(cx, "read_only = true", false);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for the count")
    );
    assert!(
        !present(cx, o.win, "fetch-next"),
        "a closed stream offers no fetch"
    );
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again for all 5,000")
    );
}

#[gpui_kit::test]
fn a_count_on_a_writable_parked_query_offers_run_again(cx: &mut TestAppContext) {
    let o = counted_park(cx, "", false);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for the count")
    );
    assert!(!present(cx, o.win, "fetch-next"));
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again for all 5,000")
    );
}

#[gpui_kit::test]
fn a_count_on_a_locally_sorted_parked_query_offers_run_again(cx: &mut TestAppContext) {
    let o = counted_park(cx, "", true);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("Stream closed for the count")
    );
    assert!(!present(cx, o.win, "fetch-next"));
    assert_eq!(
        label_of(cx, o.win, "run-again").as_deref(),
        Some("Run again for all 5,000")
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
