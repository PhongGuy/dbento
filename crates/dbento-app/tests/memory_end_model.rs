//! A tab whose paused result ends at the total memory cap: what the model says and still offers.
use crate::support::{MANY, browsing, fixture, init_tokio, spec, wait_real};
use dbento_app::history::HistoryLog;
use dbento_app::runner::{RunnerTuning, StatementEnd};
use dbento_app::tab_model::{CapView, Continuation, Expiry, Fence, TabModel};
use dbento_core::{History, HistoryFilter, HistoryOutcome};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::time::Duration;

fn quick_idle() -> RunnerTuning {
    RunnerTuning {
        idle_complete: Duration::from_millis(200),
        ..RunnerTuning::default()
    }
}
fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "result 0 to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().first().is_some_and(|r| r.store.end().is_some())
        })
    });
}
#[track_caller]
fn ended_for_memory(cx: &mut TestAppContext, m: &Entity<TabModel>, rows: u64) {
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(0),
            Some(CapView::Ended {
                expired: Some(Expiry::Memory)
            }),
            "it ended for memory"
        );
        let store = &m.results()[0].store;
        assert_eq!(store.rows(), rows, "the loaded rows stay");
        assert!(
            matches!(store.end(), Some(StatementEnd::Truncated(o)) if o.rows == rows),
            "{:?}",
            store.end()
        );
        assert_eq!(m.paused(), None, "nothing waits for a Pull");
    });
}

#[gpui_kit::test]
fn a_paused_query_at_the_cap_ends_truncated_and_history_says_so(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    init_tokio(cx);
    let path = fx.dir.path().join("history.jsonl");
    let log = cx.new(|_| HistoryLog::new(path.clone()));
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), quick_idle()));
    m.update(cx, |m, cx| {
        m.set_history(log);
        m.set_max_rows(Some(10_000));
        m.set_total_cap(Some(1));
        m.run(MANY.into(), cx);
    });
    ended(cx, &m);
    ended_for_memory(cx, &m, 2048);
    m.read_with(cx, |m, _| assert_eq!(m.auto_load_paused(0), None));
    wait_real(cx, "the history entry", |_| {
        History::open(&path).is_ok_and(|h| {
            h.recent(&HistoryFilter::default(), 100)
                .first()
                .is_some_and(|e| {
                    matches!(
                        e.outcome(),
                        HistoryOutcome::Ok {
                            rows: 2048,
                            truncated: true,
                            ..
                        }
                    )
                })
        })
    });
}

#[gpui_kit::test]
fn a_browse_ended_for_memory_continues_after_its_last_row(cx: &mut TestAppContext) {
    let fx = fixture(
        "CREATE TABLE big(id INTEGER PRIMARY KEY, v TEXT); \
         WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
         INSERT INTO big SELECT x, 'v' FROM r;",
        "",
    );
    let m = browsing(cx, &fx, "big", quick_idle(), "");
    m.update(cx, |m, _| {
        m.set_max_rows(Some(10_000));
        m.set_total_cap(Some(1));
    });
    ended(cx, &m);
    ended_for_memory(cx, &m, 2048);
    m.update(cx, |m, cx| {
        assert!(!m.can_rerun(), "a browse continues instead");
        assert_eq!(m.continuation(), Some(Continuation::Keyset));
        assert_eq!(m.scroll_load(0), None, "scrolling waits for room");
        assert!(m.continue_browse(cx), "asking still loads");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].store.rows(), 5000, "no row lost or repeated");
        assert!(matches!(
            m.results()[0].store.end(),
            Some(StatementEnd::Complete(_))
        ));
    });
}

#[gpui_kit::test]
fn only_a_single_query_ended_for_memory_can_rerun_and_never_while_busy(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), quick_idle()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.set_total_cap(Some(1));
        m.run(MANY.into(), cx);
    });
    ended(cx, &m);
    ended_for_memory(cx, &m, 2048);
    m.read_with(cx, |m, _| assert!(m.can_rerun(), "one statement reruns"));
    // An export holds the session, so nothing reruns beside it.
    let out = fx.dir.path().join("out.csv");
    m.update(cx, |m, cx| {
        let opts = dbento_app::export::file_options(dbento_core::Engine::Sqlite, false);
        assert!(m.start_export(0, dbento_core::export::ExportFormat::Csv, out, opts, cx));
        assert!(!m.can_rerun(), "the export holds the session");
        m.cancel_export();
    });
    wait_real(cx, "the export's end", |cx| {
        m.read_with(cx, |m, _| m.exporting().is_none())
    });
    let (run, sql) = m.read_with(cx, |m, _| (m.run_id(), m.results()[0].sql.clone()));
    m.update(cx, |m, cx| {
        assert!(m.rerun(cx), "it reruns");
        assert!(!m.can_rerun(), "not while it runs");
        assert!(m.run_id() != run, "a new run");
    });
    ended(cx, &m);
    m.read_with(cx, |m, _| {
        assert_eq!(m.results()[0].sql, sql, "the same SQL");
        assert_eq!(m.max_rows(), Some(10_000), "the same row limit");
    });
}

#[gpui_kit::test]
fn a_script_ended_for_memory_cannot_rerun(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), quick_idle()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.set_total_cap(Some(1));
        m.run(format!("SELECT 1 AS a; {MANY}"), cx);
    });
    wait_real(cx, "the script to end", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.results().len() == 2 && m.results()[1].store.end().is_some()
        })
    });
    m.read_with(cx, |m, _| {
        assert_eq!(
            m.cap_view(1),
            Some(CapView::Ended {
                expired: Some(Expiry::Memory)
            })
        );
        assert!(!m.can_rerun(), "a script never reruns from the footer");
    });
}

#[gpui_kit::test]
fn a_fenced_tab_ended_for_memory_cannot_rerun_until_the_fence_lifts(cx: &mut TestAppContext) {
    let fx = fixture("", "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::with_tuning(spec(&fx, "lite"), quick_idle()));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(10_000));
        m.set_total_cap(Some(1));
        m.run(MANY.into(), cx);
    });
    ended(cx, &m);
    ended_for_memory(cx, &m, 2048);
    m.update(cx, |m, cx| {
        assert!(m.can_rerun(), "unfenced, it reruns");
        m.set_fence(Some(Fence::Gone), cx);
        assert!(!m.can_rerun(), "the fence keeps it off its old session");
        let run = m.run_id();
        assert!(!m.rerun(cx), "the click is refused");
        assert_eq!(m.run_id(), run, "no new run");
        m.set_fence(None, cx);
        assert!(m.can_rerun(), "the lifted fence lets it rerun");
    });
}
