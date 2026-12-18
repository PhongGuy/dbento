//! The toolbar's Count: which state it shows for the shown result and what its tooltip says.
use crate::support::{fixture, init_tokio, spec, wait_real};
use dbento_app::export::file_options;
use dbento_app::query_tab::count_tool_tip;
use dbento_app::tab_model::{
    COUNT_ALL_LOADED, COUNT_BUSY, COUNT_EXPORTING, COUNT_FENCED, COUNT_LOADING, COUNT_NO_RESULT,
    COUNT_NOTHING, COUNT_RERUN, CountState, CountTool, Fence, TabModel,
};
use dbento_core::Engine;
use dbento_core::export::ExportFormat;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::time::{Duration, SystemTime};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, x); INSERT INTO t(x) VALUES (1),(2),(3);";
const FIVE_K: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
const SLOW_ONE_ROW: &str = "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2000000) SELECT count(*) FROM r";

fn model(cx: &mut TestAppContext, fx: &crate::support::Fx) -> Entity<TabModel> {
    init_tokio(cx);
    cx.new(|_| TabModel::new(spec(fx, "lite")))
}
fn parked(cx: &mut TestAppContext, m: &Entity<TabModel>, sql: &str, cap: u64) {
    m.update(cx, |m, _| m.set_max_rows(Some(cap)));
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
}
fn tool(cx: &mut TestAppContext, m: &Entity<TabModel>, shown: Option<usize>) -> CountTool {
    m.read_with(cx, |m, _| m.count_tool(shown))
}
fn clock(_: SystemTime) -> String {
    "14:02".to_owned()
}

#[test]
fn the_tooltip_says_what_a_click_does() {
    let ready = |ix, closes, done| CountTool::Ready { ix, closes, done };
    let tip = |t: &CountTool, n| count_tool_tip(t, n, Duration::from_millis(4_300), clock);
    assert_eq!(tip(&ready(0, None, None), 1), "Count every row, read-only");
    assert_eq!(
        tip(&ready(1, None, None), 3),
        "Count every row of Result 2, read-only"
    );
    assert_eq!(
        tip(&ready(0, Some(0), None), 1),
        "Count every row, read-only; closes this result's open stream"
    );
    assert_eq!(
        tip(&ready(0, Some(2), None), 3),
        "Count every row of Result 1, read-only; closes the open stream of Result 3"
    );
    assert_eq!(
        tip(&ready(0, None, Some((25_000, SystemTime::UNIX_EPOCH))), 1),
        "Count again (25,000 rows at 14:02)"
    );
    assert_eq!(
        tip(&CountTool::Counting { ix: 0 }, 1),
        "Counting \u{b7} 4 s \u{b7} click to cancel"
    );
    assert_eq!(
        tip(&CountTool::Counting { ix: 0 }, 2),
        "Counting Result 1 \u{b7} 4 s \u{b7} click to cancel"
    );
    assert_eq!(
        tip(&CountTool::Off(COUNT_BUSY), 1),
        "Count rows: wait for the run to finish"
    );
}

#[gpui_kit::test]
fn nothing_shown_and_a_complete_result_are_off_with_why(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = model(cx, &fx);
    assert_eq!(tool(cx, &m, None), CountTool::Off(COUNT_NO_RESULT));
    m.update(cx, |m, cx| m.run("SELECT x FROM t".into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_ALL_LOADED));
    m.update(cx, |m, cx| m.run("INSERT INTO t(x) VALUES (4)".into(), cx));
    wait_real(cx, "the write", |cx| m.read_with(cx, |m, _| !m.running()));
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_NOTHING));
}

#[gpui_kit::test]
fn a_park_is_ready_and_says_it_closes_the_stream_then_counting_then_ready_again(
    cx: &mut TestAppContext,
) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    assert_eq!(
        tool(cx, &m, Some(0)),
        CountTool::Ready {
            ix: 0,
            closes: Some(0),
            done: None
        }
    );
    assert!(m.update(cx, |m, cx| m.start_count(0, cx)));
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Counting { ix: 0 });
    wait_real(cx, "the total", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { .. }) && !m.running()
        })
    });
    let t = tool(cx, &m, Some(0));
    assert!(
        matches!(
            t,
            CountTool::Ready {
                ix: 0,
                closes: None,
                done: Some((5_000, _))
            }
        ),
        "a finished count can be taken again: {t:?}"
    );
    assert_eq!(m.read_with(cx, |m, _| m.known_total(0)), Some(5_000));
}

#[gpui_kit::test]
fn loading_and_a_busy_run_are_off_with_why(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    m.update(cx, |m, _| m.fetch_next());
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_LOADING));
    wait_real(cx, "the fetch's park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    let sql = format!("{FIVE_K}; {SLOW_ONE_ROW}");
    m.update(cx, |m, cx| m.run(sql, cx));
    wait_real(cx, "result 0 ended while the next runs", |cx| {
        m.read_with(cx, |m, _| {
            m.running()
                && m.results().first().is_some_and(|r| r.store.end().is_some())
                && m.results().get(1).is_none_or(|r| r.store.end().is_none())
        })
    });
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_BUSY));
}

#[gpui_kit::test]
fn an_export_on_a_parked_result_says_to_wait_for_it(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    let out = fx.dir.path().join("out.csv");
    assert!(
        m.update(cx, |m, cx| m.start_export(
            0,
            ExportFormat::Csv,
            out,
            file_options(Engine::Sqlite, false),
            cx
        )),
        "the export starts"
    );
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_EXPORTING));
}

#[gpui_kit::test]
fn a_fenced_or_disconnected_result_names_why_not_no_rows(cx: &mut TestAppContext) {
    let fx = fixture("", "read_only = true");
    let m = model(cx, &fx);
    parked(cx, &m, FIVE_K, 1_000);
    m.update(cx, |m, cx| m.set_fence(Some(Fence::Gone), cx));
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_FENCED));
    m.update(cx, |m, cx| m.set_fence(None, cx));
    drop(m.update(cx, |m, cx| m.disconnect(cx)));
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Off(COUNT_RERUN));
}
