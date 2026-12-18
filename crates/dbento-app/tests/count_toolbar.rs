//! The toolbar's Count: which state it shows for the shown result and what its tooltip says.
use crate::support::{
    Opened, browsing, click_id, fixture, hover, init_tokio, label_of, launched, opened, present,
    spec, wait_real,
};
use dbento_app::export::file_options;
use dbento_app::palette::PaletteCommand;
use dbento_app::query_tab::count_tool_tip;
use dbento_app::runner::RunnerTuning;
use dbento_app::tab_model::{
    COUNT_ALL_LOADED, COUNT_BUSY, COUNT_EXPORTING, COUNT_FENCED, COUNT_LOADING, COUNT_NO_RESULT,
    COUNT_NOTHING, COUNT_RERUN, CountState, CountTool, EarlierCount, Fence, TabModel,
};
use dbento_core::export::ExportFormat;
use dbento_core::{Engine, RelationKind};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext, px};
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
fn earlier(rows: u64, stale: bool) -> EarlierCount {
    EarlierCount {
        rows,
        at: SystemTime::UNIX_EPOCH,
        stale,
    }
}

#[test]
fn a_total_from_before_a_commit_says_so_as_the_footer_does() {
    let t = CountTool::Ready {
        ix: 0,
        closes: None,
        done: Some(earlier(2_500, true)),
    };
    assert_eq!(
        count_tool_tip(&t, 1, Duration::ZERO, clock),
        "Count again (2,500 rows at 14:02, before your commit)"
    );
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
        tip(&ready(0, None, Some(earlier(25_000, false))), 1),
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
                done: Some(EarlierCount {
                    rows: 5_000,
                    stale: false,
                    ..
                })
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
fn a_browse_continued_by_key_and_parked_again_counts_again(cx: &mut TestAppContext) {
    const KEYED: &str = "CREATE TABLE k(id INTEGER PRIMARY KEY); \
        WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
        INSERT INTO k SELECT x FROM r;";
    let fx = fixture(KEYED, "");
    let tuning = RunnerTuning {
        first_rows: 100_000,
        park_at_cap: Duration::from_secs(30),
        ..RunnerTuning::default()
    };
    let m = browsing(cx, &fx, "k", tuning, "");
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    assert!(
        m.update(cx, |m, cx| m.start_count(0, cx)),
        "the park counts"
    );
    wait_real(cx, "the count and the closed stream", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { .. })
                && !m.running()
                && m.continuation().is_some()
        })
    });
    assert!(
        m.update(cx, |m, cx| m.continue_browse(cx)),
        "Fetch next continues by key"
    );
    wait_real(cx, "the continuation's park", |cx| {
        m.read_with(cx, |m, _| {
            m.parked_at_cap().is_some() && m.results()[0].store.rows() == 2_000
        })
    });
    assert!(
        matches!(
            tool(cx, &m, Some(0)),
            CountTool::Ready {
                ix: 0,
                closes: Some(0),
                done: Some(EarlierCount { rows: 2_500, .. })
            }
        ),
        "an idle parked continuation counts again and says it closes the stream: {:?}",
        tool(cx, &m, Some(0))
    );
    // The tooltip's warning holds: the second count closes the continuation's stream too.
    assert!(
        m.update(cx, |m, cx| m.start_count(0, cx)),
        "the count starts"
    );
    wait_real(cx, "the second count and the closed stream", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { rows: 2_500, .. })
                && !m.running()
                && m.parked_at_cap().is_none()
                && m.continuation().is_some()
        })
    });
    assert_eq!(m.read_with(cx, |m, _| m.results()[0].store.rows()), 2_000);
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

fn parked_tab(cx: &mut TestAppContext, sql: &str) -> Opened {
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, sql);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    o
}

// The parked Count tooltip carries the longest warning beside its key chip; the chip stays
// whole inside the tooltip's frame, the text wrapping instead.
#[gpui_kit::test]
fn a_stream_warning_leaves_the_key_chip_inside_the_tooltip(cx: &mut TestAppContext) {
    let o = parked_tab(cx, FIVE_K);
    hover(cx, o.win, "count-tip");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    let (row, chip, text) = cx
        .update_window(o.win, |_, w, cx| {
            w.render_frame(cx);
            (
                w.find("tooltip-keys").bounds(),
                w.find("tooltip-keys-chip").bounds(),
                w.find("tooltip-keys-text").bounds(),
            )
        })
        .unwrap();
    // The kit clips its content at 344 px, 360 less its side padding.
    assert!(
        row.size.width <= px(344.) && chip.right() <= row.right() && text.right() <= chip.left(),
        "the chip {chip:?} sits whole inside {row:?}, right of the text {text:?}"
    );
}

#[gpui_kit::test]
fn count_sits_beside_run_in_a_query_tab(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    assert!(present(cx, o.win, "count-tip") && present(cx, o.win, "run-split"));
    assert_eq!(label_of(cx, o.win, "count").as_deref(), Some("Count rows"));
}

#[gpui_kit::test]
fn a_browse_tab_counts_from_the_same_toolbar(cx: &mut TestAppContext) {
    let b = launched(cx, T, "");
    b.open_relation(cx, "t", RelationKind::Table);
    assert!(present(cx, b.win, "count"));
}

#[gpui_kit::test]
fn a_click_counts_the_shown_result_and_a_second_click_cancels(cx: &mut TestAppContext) {
    const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 20000000) SELECT x FROM r";
    let o = parked_tab(cx, HUGE);
    let m = o.model(cx);
    click_id(cx, o.win, "count");
    assert_eq!(tool(cx, &m, Some(0)), CountTool::Counting { ix: 0 });
    click_id(cx, o.win, "count");
    wait_real(cx, "the cancel", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Cancelled { .. })
        })
    });
}

#[gpui_kit::test]
fn the_keys_count_from_the_editor(cx: &mut TestAppContext) {
    let o = parked_tab(cx, FIVE_K);
    let m = o.model(cx);
    let editor = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| editor.update(cx, |e, cx| e.focus(w, cx)))
        .unwrap();
    cx.update_window(o.win, |_, w, cx| w.press("ctrl-shift-c", cx))
        .unwrap();
    cx.run_until_parked();
    wait_real(cx, "the count", |cx| {
        m.read_with(cx, |m, _| !matches!(m.results()[0].count, CountState::Idle))
    });
}

#[gpui_kit::test]
fn the_palette_counts_rows(cx: &mut TestAppContext) {
    assert!(PaletteCommand::ALL.contains(&PaletteCommand::CountRows));
    assert_eq!(PaletteCommand::CountRows.label(), "Count rows");
    let o = parked_tab(cx, FIVE_K);
    let m = o.model(cx);
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| {
            s.run_palette_command(PaletteCommand::CountRows, w, cx)
        })
    })
    .unwrap();
    wait_real(cx, "the total", |cx| {
        m.read_with(cx, |m, _| {
            matches!(m.results()[0].count, CountState::Done { .. })
        })
    });
}
