//! A statement still running when the app quits is in the history as a window close leaves it.
use crate::support::{LONG, Opened, opened, wait_real};
use dbento_app::app::AppPaths;
use dbento_app::tab_model::CUT_WRITE;
use dbento_core::{History, HistoryEntry, HistoryFilter, HistoryOutcome};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use std::path::Path;
use std::time::{Duration, Instant};

const T: &str = "CREATE TABLE t(x)";
/// A write that never ends by itself.
pub(crate) const SLOW_WRITE: &str = "INSERT INTO t WITH RECURSIVE r(x) AS \
    (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r";

/// What the app over the state folder `dir` wrote to its history, newest first.
pub(crate) fn entries(dir: &Path) -> Vec<HistoryEntry> {
    History::open(&AppPaths::in_dir(dir).history)
        .unwrap()
        .recent(&HistoryFilter::default(), 10)
}
fn told(o: &Opened) -> Vec<(String, HistoryOutcome)> {
    entries(o.files.path())
        .iter()
        .map(|e| (e.sql().to_owned(), e.outcome().clone()))
        .collect()
}
/// The one entry a write cut short leaves.
fn in_doubt() -> [(String, HistoryOutcome); 1] {
    let message = CUT_WRITE.to_owned();
    [(SLOW_WRITE.to_owned(), HistoryOutcome::Failed { message })]
}
fn running(cx: &mut TestAppContext, sql: &str) -> Opened {
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    o.run(cx, sql);
    wait_real(cx, "the running statement", |cx| {
        m.read_with(cx, |m, _| m.running() && !m.results().is_empty())
    });
    assert!(told(&o).is_empty(), "nothing ended yet");
    o
}
fn close(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_unasked(w, cx))
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_quit_records_a_running_write_in_doubt(cx: &mut TestAppContext) {
    let o = running(cx, SLOW_WRITE);
    cx.quit();
    assert_eq!(told(&o), in_doubt());
}

#[gpui_kit::test]
fn a_quit_records_a_running_read_as_cancelled(cx: &mut TestAppContext) {
    let o = running(cx, LONG);
    cx.quit();
    assert_eq!(told(&o), [(LONG.to_owned(), HistoryOutcome::Cancelled)]);
}

#[gpui_kit::test]
fn a_quit_records_a_write_that_ended_unheard_as_finished(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let insert = "INSERT INTO t VALUES (1)";
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(insert, w, cx));
        w.click("run-all", cx);
    })
    .unwrap();
    let events = o.model(cx).read_with(cx, |m, _| m.events()).unwrap();
    // No task runs until the quit, so the tab hears nothing; the runner is done once its row is
    // there and its events stop coming.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last = (0, Instant::now());
    while o.fx.count("SELECT count(*) FROM t") == 0 || last.1.elapsed() < Duration::from_millis(500)
    {
        assert!(Instant::now() < deadline, "the write never ended");
        if events.len() != last.0 {
            last = (events.len(), Instant::now());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(events);
    cx.quit();
    let outcome = HistoryOutcome::Ok {
        rows: 0,
        truncated: false,
        rows_affected: Some(1),
    };
    assert_eq!(told(&o), [(insert.to_owned(), outcome)]);
}

#[gpui_kit::test]
fn a_quit_while_the_sessions_close_records_the_write_once(cx: &mut TestAppContext) {
    let o = running(cx, SLOW_WRITE);
    close(cx, &o);
    cx.quit();
    assert_eq!(told(&o), in_doubt());
}

#[gpui_kit::test]
fn a_quit_after_the_window_closed_adds_no_second_entry(cx: &mut TestAppContext) {
    let o = running(cx, SLOW_WRITE);
    close(cx, &o);
    wait_real(cx, "the window to close", |cx| {
        cx.update(|cx| cx.windows().is_empty())
    });
    cx.quit();
    assert_eq!(told(&o), in_doubt());
}
