//! What a result tab shows beside its number, and the toolbar's button size.
use crate::support::{self, MANY, Opened, label_of, opened, present, wait_real};
use dbento_app::results::ResultStore;
use dbento_app::results_pane::{ResultMark, result_mark};
use dbento_app::runner::{Event, StatementEnd, StopReason};
use dbento_app::tab_model::{CountState, StatementResult};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext, px};
use std::time::Duration;

const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";

fn marks(cx: &mut TestAppContext, o: &Opened) -> Vec<ResultMark> {
    o.model(cx).read_with(cx, |m, _| {
        let asking = m.confirm().map(|p| p.stmt);
        m.results()
            .iter()
            .map(|r| result_mark(r, asking, m.more_rows(r.stmt)))
            .collect()
    })
}

#[gpui_kit::test]
fn finished_statements_show_rows_or_a_failure(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT x FROM t; SELECT * FROM nope");
    o.idle(cx);
    assert_eq!(marks(cx, &o), [ResultMark::Rows(3), ResultMark::Failed]);
}

#[gpui_kit::test]
fn a_write_names_what_it_changed_on_its_tab_and_footer(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "DELETE FROM t WHERE x > 1");
    o.idle(cx);
    assert_eq!(
        marks(cx, &o),
        [ResultMark::Changed("2 rows deleted".into())]
    );
    assert!(
        !present(cx, o.win, "footer-rows"),
        "a write has no row count"
    );
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("2 rows deleted")
    );
}

#[gpui_kit::test]
fn a_statement_waiting_on_its_question_shows_waiting(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "UPDATE t SET x = 0");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    assert_eq!(marks(cx, &o), [ResultMark::Waiting]);
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("waiting for confirmation")
    );
}

#[gpui_kit::test]
fn a_parked_statement_shows_its_rows_and_paused(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(10_000)));
    o.run(cx, MANY);
    wait_real(cx, "the parked stream", |cx| {
        m.read_with(cx, |m, _| m.has_more())
    });
    assert_eq!(marks(cx, &o), [ResultMark::More(2048)]);
}

#[gpui_kit::test]
fn toolbar_icon_buttons_are_28_px_like_run(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("run").bounds().size.height, px(28.));
        for id in ["format", "query-save"] {
            let b = w.find(id).bounds();
            assert_eq!((b.size.width, b.size.height), (px(28.), px(28.)), "{id}");
        }
        assert_eq!(w.find("run-all").bounds().size.height, px(28.));
    })
    .unwrap();
}

/// A finished result of `rows` loaded rows that a new command stopped.
fn stopped_by_new_run(rows: u32) -> StatementResult {
    let sql = format!(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < {rows}) \
         SELECT x FROM r WHERE x <= {rows}"
    );
    let (columns, batches) = support::batches(&sql);
    let mut store = ResultStore::new(columns);
    for b in batches {
        store.push(b);
    }
    store.finish(StatementEnd::Stopped {
        rows: u64::from(rows),
        reason: StopReason::NewRun,
    });
    StatementResult {
        stmt: 0,
        sql,
        engine: None,
        epoch: 0,
        store,
        elapsed: None,
        source: None,
        plan: None,
        writes: None,
        session_gen: 0,
        count: CountState::Idle,
    }
}

#[test]
fn a_result_a_new_command_stopped_never_reads_as_complete() {
    for rows in [0, 250] {
        let r = stopped_by_new_run(rows);
        assert_eq!(
            r.store.rows(),
            u64::from(rows),
            "the fixture loads {rows} rows"
        );
        assert_eq!(
            result_mark(&r, None, false),
            ResultMark::Stopped(u64::from(rows)),
            "a stopped result is marked as more, not as its whole count"
        );
    }
}

#[gpui_kit::test]
fn a_result_a_new_command_stopped_reads_as_stopped_with_a_plus(cx: &mut TestAppContext) {
    // Park a stream at its cap, then end it the way a new command's cut reports it.
    let o = opened(cx, "", "read_only = true", 0);
    let m = o.model(cx);
    m.update(cx, |m, _| m.set_max_rows(Some(1_000)));
    o.run(cx, MANY);
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.parked_at_cap().is_some())
    });
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::StatementDone {
            run_id,
            stmt: 0,
            end: StatementEnd::Stopped {
                rows: 1_000,
                reason: StopReason::NewRun,
            },
            elapsed: Duration::from_millis(5),
        });
        m.apply(Event::RunDone { run_id });
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(marks(cx, &o), [ResultMark::Stopped(1_000)]);
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("stopped")
    );
    assert_eq!(
        label_of(cx, o.win, "footer-rows").as_deref(),
        Some("1,000+ rows")
    );
    assert_eq!(
        label_of(cx, o.win, "status-rows").as_deref(),
        Some("1,000+ rows")
    );
}
