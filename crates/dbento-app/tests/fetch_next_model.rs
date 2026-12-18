//! The tab model's state at the row cap, and the history entry a capped result leaves.
use crate::support;
use crate::support::{MANY, fixture, init_tokio, spec, wait_real};
use dbento_app::history::HistoryLog;
use dbento_app::runner::{Event, RunnerTuning, StatementEnd, StopReason};
use dbento_app::tab_model::{AutoPause, CapView, Expiry, ScrollLoad, TabModel};
use dbento_core::{History, HistoryEntry, HistoryFilter, HistoryOutcome};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LONG_PARK: Duration = Duration::from_secs(30);

fn entries(path: &Path) -> Vec<HistoryEntry> {
    History::open(path)
        .map(|h| h.recent(&HistoryFilter::default(), 100))
        .unwrap_or_default()
}
fn ok(rows: u64, truncated: bool) -> HistoryOutcome {
    HistoryOutcome::Ok {
        rows,
        truncated,
        rows_affected: None,
    }
}
/// A model over `lite` with a 1,000-row cap, a history log and a park of `park`.
fn capped(
    cx: &mut TestAppContext,
    fx: &support::Fx,
    dir: &Path,
    park: Duration,
) -> (Entity<TabModel>, PathBuf) {
    init_tokio(cx);
    let path = dir.join("history.jsonl");
    let log = cx.new(|_| HistoryLog::new(path.clone()));
    let tuning = RunnerTuning {
        park_at_cap: park,
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec(fx, "lite"), tuning));
    m.update(cx, |m, _| {
        m.set_history(log);
        m.set_max_rows(Some(1_000));
    });
    (m, path)
}
fn park(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    m.update(cx, |m, cx| m.run(MANY.into(), cx));
    wait_real(cx, "the park at the cap", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the end", |cx| {
        m.read_with(cx, |m, _| {
            m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}

#[gpui_kit::test]
fn at_the_cap_the_model_is_parked_not_running_and_fetching_is_running(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.parked_at_cap(), Some(0));
        assert_eq!(m.cap_view(0), Some(CapView::Parked { rows: 1000 }));
        assert!(!m.running());
        assert!(!m.has_more(), "scrolling sends no Pull at the cap");
        assert!(m.results()[0].store.end().is_none());
        assert!(
            m.results()[0].elapsed.is_some(),
            "the park reports its time so far"
        );
    });
    m.update(cx, |m, _| {
        m.set_max_rows(Some(100_000)); // the selector moves; Fetch next keeps the run's 1,000
        m.fetch_next();
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
        assert_eq!(m.parked_at_cap(), None);
        assert!(m.running(), "Stop stays live while fetching");
    });
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 2000);
        assert_eq!(m.cap_view(0), Some(CapView::Parked { rows: 2000 }));
    });
}

#[gpui_kit::test]
fn fetch_all_records_one_untruncated_entry_when_the_stream_ends(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    std::thread::sleep(Duration::from_millis(300));
    cx.run_until_parked();
    assert!(entries(&path).is_empty(), "nothing is written at the park");
    m.update(cx, |m, _| m.fetch_all());
    ended(cx, &m);
    wait_real(cx, "one entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &ok(5000, false));
    m.read_with(cx, |m, _| {
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }))
    });
}

#[gpui_kit::test]
fn a_new_run_over_a_capped_result_records_it_truncated(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    let e = entries(&path);
    assert!(e[1].sql().starts_with("WITH RECURSIVE"), "{}", e[1].sql());
    assert_eq!(e[1].outcome(), &ok(1000, true));
    assert_eq!(e[0].sql(), "SELECT 1");
    cx.run_until_parked();
    assert_eq!(
        entries(&path).len(),
        2,
        "the replaced run's late end adds nothing"
    );
}

#[gpui_kit::test]
fn closing_a_capped_result_ends_it_truncated(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    let _closing = m.update(cx, |m, cx| m.close(cx));
    m.read_with(cx, |m, _| {
        let end = m.results()[0].store.end();
        assert!(
            matches!(end, Some(StatementEnd::Truncated(o)) if o.rows == 1000),
            "{end:?}"
        );
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }));
    });
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &ok(1000, true));
}

#[gpui_kit::test]
fn reconnecting_over_a_capped_result_ends_it_truncated(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    let ws = Arc::clone(&fx.ws);
    let _closing = m.update(cx, |m, cx| m.reconnect(ws, cx));
    m.read_with(cx, |m, _| {
        let end = m.results()[0].store.end();
        assert!(
            matches!(end, Some(StatementEnd::Truncated(o)) if o.rows == 1000),
            "{end:?}"
        );
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }));
        assert!(!m.closed(), "a reconnect keeps the model open");
    });
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &ok(1000, true));
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the next run", |cx| {
        m.read_with(cx, |m, _| {
            m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}

#[gpui_kit::test]
fn stop_at_the_cap_ends_truncated(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, _| m.cancel());
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        let end = m.results()[0].store.end();
        assert!(
            matches!(end, Some(StatementEnd::Truncated(o)) if o.rows == 1000),
            "{end:?}"
        );
    });
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &ok(1000, true));
}

#[gpui_kit::test]
fn a_fetch_after_stop_at_the_cap_sends_nothing(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _path) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, _| {
        assert_eq!(
            m.read_only(),
            Some(false),
            "a read-write Stop waits for the end"
        );
        m.cancel();
        m.fetch_next();
        m.fetch_all();
        assert_eq!(m.cap_view(0), Some(CapView::Parked { rows: 1000 }));
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        let end = m.results()[0].store.end();
        assert!(
            matches!(end, Some(StatementEnd::Truncated(o)) if o.rows == 1000),
            "{end:?}"
        );
    });
}

#[gpui_kit::test]
fn an_expired_park_is_marked_and_recorded_truncated(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = capped(cx, &fx, dir.path(), Duration::from_millis(300));
    m.update(cx, |m, cx| m.run(MANY.into(), cx));
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Idle)
            })
        );
        assert!(
            matches!(m.results()[0].store.end(), Some(StatementEnd::Truncated(o)) if o.rows == 1000)
        );
    });
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &ok(1000, true));
}

#[gpui_kit::test]
fn a_runner_lost_after_the_park_ends_lost(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        m.apply(Event::Stopped {
            message: "session stopped".into(),
        });
        cx.notify();
    });
    m.read_with(cx, |m, _| {
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Stopped {
                rows: 1000,
                reason: StopReason::Lost
            })
        ));
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }));
    });
}

#[gpui_kit::test]
fn a_fetch_in_flight_keeps_its_time_ticking(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, _| {
        let at_park = m.results()[0].elapsed.expect("the park's time");
        let later = Instant::now() + Duration::from_secs(5);
        assert_eq!(m.elapsed_at(0, later), Some(at_park), "a park stands still");
        m.fetch_next();
        let ticking = m.elapsed_at(0, later).unwrap();
        assert!(ticking > at_park + Duration::from_secs(4), "{ticking:?}");
    });
}

#[gpui_kit::test]
fn a_parked_result_fetches_on_scroll_one_load_at_a_time(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
        assert!(m.load_on_scroll(0, cx));
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
        assert_eq!(m.scroll_load(0), None, "one load at a time");
        assert!(!m.load_on_scroll(0, cx));
    });
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.read_with(cx, |m, _| assert_eq!(m.results()[0].store.rows(), 2000));
}

#[gpui_kit::test]
fn a_first_rows_pause_pulls_on_scroll(cx: &mut TestAppContext) {
    init_tokio(cx);
    let fx = fixture("", "");
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), RunnerTuning::default()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.run(MANY.into(), cx)
    });
    wait_real(cx, "the pause", |cx| m.read_with(cx, |m, _| m.has_more()));
    m.update(cx, |m, cx| {
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Pull));
        assert!(m.load_on_scroll(0, cx));
        assert_eq!(m.scroll_load(0), None, "the pull is in flight");
    });
}

#[gpui_kit::test]
fn the_switch_off_loads_nothing_by_itself_but_fetch_next_works(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        m.set_load_on_scroll(false);
        assert_eq!(m.scroll_load(0), None);
        assert!(!m.load_on_scroll(0, cx));
        m.fetch_next();
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
    });
}

#[gpui_kit::test]
fn an_expired_query_never_loads_by_itself(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), Duration::from_millis(300));
    m.update(cx, |m, cx| m.run(MANY.into(), cx));
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_eq!(m.scroll_load(0), None));
}

#[gpui_kit::test]
fn a_parked_result_fetches_once_per_scrolled_offset(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        assert_eq!(
            m.scroll_load_at(0, 0.0),
            None,
            "the top is where the run began"
        );
        assert!(!m.load_on_scroll_at(0, 0.0, cx));
        assert!(m.load_on_scroll_at(0, -500.0, cx));
    });
    wait_real(cx, "the second park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| {
        assert!(
            !m.load_on_scroll_at(0, -500.0, cx),
            "a re-render at the same offset"
        );
        assert!(m.load_on_scroll_at(0, -900.0, cx));
    });
}

#[gpui_kit::test]
fn auto_load_pauses_at_the_row_ceiling_but_fetch_next_works(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    m.update(cx, |m, _| m.set_auto_load_rows(1_000));
    park(cx, &m);
    m.update(cx, |m, _| {
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::Rows(1_000)));
        assert_eq!(m.scroll_load(0), None);
        m.fetch_next();
        assert_eq!(m.cap_view(0), Some(CapView::Fetching));
    });
}

#[gpui_kit::test]
fn auto_load_pauses_at_half_the_memory_budget(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    let dirs = [(); 3].map(|_| tempfile::tempdir().unwrap());
    let (probe, _) = capped(cx, &fx, dirs[0].path(), LONG_PARK);
    park(cx, &probe);
    let h = probe.read_with(cx, |m, _| m.results()[0].store.heap_bytes() as u64);
    let (at_half, _) = capped(cx, &fx, dirs[1].path(), LONG_PARK);
    at_half.update(cx, |m, _| m.set_max_result_bytes(2 * h));
    park(cx, &at_half);
    at_half.read_with(cx, |m, _| {
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::Memory));
        assert_eq!(m.scroll_load(0), None);
    });
    let (under, _) = capped(cx, &fx, dirs[2].path(), LONG_PARK);
    under.update(cx, |m, _| m.set_max_result_bytes(2 * h + 2));
    park(cx, &under);
    under.read_with(cx, |m, _| {
        assert_eq!(m.auto_load_paused(0), None);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
    });
}

#[gpui_kit::test]
fn auto_load_pauses_while_sorted_locally(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        assert!(m.sort_loaded(0, 0, Some(true), cx));
        assert_eq!(m.auto_load_paused(0), Some(AutoPause::LocalSort));
        assert_eq!(m.scroll_load(0), None);
        assert!(m.sort_loaded(0, 0, None, cx));
        assert_eq!(m.auto_load_paused(0), None);
        assert_eq!(m.scroll_load(0), Some(ScrollLoad::Fetch));
    });
}

#[gpui_kit::test]
fn a_user_stop_at_the_cap_never_reads_as_superseded(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, _| m.cancel());
    ended(cx, &m);
    wait_real(cx, "the run's end", |cx| {
        m.read_with(cx, |m, _| !m.running())
    });
    m.read_with(cx, |m, _| {
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }));
        assert!(!m.can_run_again(), "a Stop is the user's no to more rows");
    });
}

#[gpui_kit::test]
fn a_stop_then_count_at_the_cap_stays_a_user_stop(cx: &mut TestAppContext) {
    // Read-only: the Stop fires the cancel at once and never sets `stopping`.
    let (fx, dir) = (
        fixture("", "read_only = true"),
        tempfile::tempdir().unwrap(),
    );
    let (m, _) = capped(cx, &fx, dir.path(), LONG_PARK);
    park(cx, &m);
    m.update(cx, |m, cx| {
        m.cancel();
        // Whether or not the count is offered now, the Stop was first.
        let _ = m.start_count(0, cx);
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.cap_view(0), Some(CapView::Ended { expired: None }))
    });
}
