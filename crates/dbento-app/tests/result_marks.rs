//! What a result tab shows beside its number, and the toolbar's button size.
use crate::support::{self, MANY, Opened, label_of, opened, present, wait_real};
use dbento_app::results::ResultStore;
use dbento_app::results_pane::{ResultMark, result_mark, row_count};
use dbento_app::runner::{Event, StatementEnd, StopReason};
use dbento_app::tab_model::{CountState, StatementResult};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, TestAppContext, px};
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
        after: Default::default(),
        closed: false,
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
            ResultMark::Stopped(Some(u64::from(rows))),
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
    assert_eq!(marks(cx, &o), [ResultMark::Stopped(Some(1_000))]);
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

/// Reports a late failure of `stmt` of the tab's own run.
fn fails_late(cx: &mut TestAppContext, o: &Opened, stmt: usize, message: &str) {
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(stmt),
            message: message.into(),
        });
        cx.notify();
    });
    cx.run_until_parked();
}

fn label(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) -> Option<String> {
    label_of(cx, o.win, id)
}

/// SQLite checks the deferred key only as the write commits, after its first rows were shown and
/// the memory budget cut it.
#[gpui_kit::test]
fn a_write_that_fails_after_its_rows_were_shown_reads_as_failed_everywhere(
    cx: &mut TestAppContext,
) {
    let setup = "CREATE TABLE p(id INTEGER PRIMARY KEY); \
                 CREATE TABLE c(a INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED);";
    let o = opened(cx, setup, "", 0);
    let m = o.model(cx);
    // Room for the write's first batch and no second one.
    let returned = support::batches(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
         SELECT x FROM r",
    )
    .1;
    let budget = returned[0].heap_bytes() as u64 * 3 / 2;
    m.update(cx, |m, _| {
        m.set_max_rows(None);
        m.set_max_result_bytes(budget);
    });
    o.run(
        cx,
        "INSERT INTO p VALUES (9999); INSERT INTO c WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL \
         SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r RETURNING a",
    );
    let said = "FOREIGN KEY constraint failed (787)";
    wait_real(cx, "the late error", |cx| {
        m.read_with(cx, |m, _| {
            !m.running() && m.notice().is_some_and(|n| n.contains(said))
        })
    });
    assert_eq!(o.fx.count("SELECT count(*) FROM c"), 0, "nothing was saved");
    let rows = m.read_with(cx, |m, _| m.results()[1].store.rows());
    assert!(rows > 0, "the rows it returned stay");
    let shown = row_count(rows, true);
    assert_eq!(marks(cx, &o)[1], ResultMark::FailedLate(shown.clone()));
    assert_eq!(
        label(cx, &o, ("statement-result", 1usize)),
        Some(format!("{shown}, then failed: {said}"))
    );
    assert_eq!(
        label(cx, &o, "footer-note"),
        Some(format!("failed afterwards: {said}"))
    );
    assert_eq!(label(cx, &o, "footer-rows"), Some(shown.clone()));
    assert_eq!(label(cx, &o, "status-mark").as_deref(), Some("failed"));
    assert_eq!(label(cx, &o, "status-rows"), Some(shown));
    assert_eq!(
        label(cx, &o, "status-session"),
        Some(format!("after statement 2: {said}"))
    );
    // The next run starts clean.
    o.run(cx, "SELECT 1");
    o.idle(cx);
    assert_eq!(marks(cx, &o), [ResultMark::Rows(1)]);
    assert_eq!(label(cx, &o, "footer-note"), None);
    assert_eq!(label(cx, &o, "status-mark").as_deref(), Some("done"));
}

#[gpui_kit::test]
fn a_late_failure_marks_its_own_tab_and_leaves_the_shown_result(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "INSERT INTO t VALUES (4); SELECT x FROM t");
    o.idle(cx);
    fails_late(cx, &o, 0, "boom");
    assert_eq!(
        marks(cx, &o),
        [
            ResultMark::FailedLate("1 row inserted".into()),
            ResultMark::Rows(4)
        ]
    );
    assert_eq!(
        label(cx, &o, ("statement-result", 0usize)).as_deref(),
        Some("1 row inserted, then failed: boom")
    );
    assert_eq!(label(cx, &o, "footer-rows").as_deref(), Some("4 rows"));
    assert_eq!(label(cx, &o, "status-mark").as_deref(), Some("done"));
    support::click_id(cx, o.win, ("statement-result", 0usize));
    assert_eq!(
        label(cx, &o, "result-dml").as_deref(),
        Some("1 row inserted, then failed")
    );
    assert_eq!(
        label(cx, &o, "footer-note").as_deref(),
        Some("failed afterwards: boom")
    );
    assert_eq!(label(cx, &o, "status-mark").as_deref(), Some("failed"));
}

/// The drawn width of the footer's note.
fn note_width(cx: &mut TestAppContext, o: &Opened) -> f32 {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        f32::from(w.find("footer-note").bounds().size.width)
    })
    .unwrap()
}

/// The footer measures anew for each note: one too long to show whole shortens to its first
/// words, and must not leave the next one, which fits, shortened too.
#[gpui_kit::test]
fn a_shorter_late_failure_lets_the_footer_open_again(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT x FROM t");
    o.idle(cx);
    fails_late(cx, &o, 0, "boom");
    wait_real(cx, "the note", |cx| present(cx, o.win, "footer-note"));
    let whole = note_width(cx, &o);
    fails_late(cx, &o, 0, &"far too long ".repeat(60));
    wait_real(cx, "the short words", |cx| note_width(cx, &o) < whole);
    fails_late(cx, &o, 0, "boom");
    wait_real(cx, "the whole note", |cx| note_width(cx, &o) == whole);
}
