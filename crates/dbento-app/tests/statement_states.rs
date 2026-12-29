//! How skipped, user-stopped and failed statements read in the results pane and status bar.
use crate::support::{
    self, LONG, Opened, click_id, hover, init, label_of, opened, present, wait_real,
};
use dbento_app::labels::group_digits;
use dbento_app::plan_view::PlanView;
use dbento_app::results::ResultStore;
use dbento_app::results_pane::{
    ResultMark, displayed, dropped_note, kept_rows, result_mark, stop_stage_note, summary,
};
use dbento_app::runner::{Event, StatementEnd, StopNews, StopReason};
use dbento_app::status_bar::{StatusMark, statement_mark, status_mark};
use dbento_app::tab_model::{
    Aftermath, CUT_WRITE, CountState, DroppedIn, HELD_WRITE, PlanResult, StatementResult, StopStage,
};
use dbento_core::{ColumnInfo, Engine, ExecuteError, ExplainMode, Outcome, TxnState, Writes};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Bounds, Pixels, TestAppContext, px, size};
use std::sync::Arc;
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

fn ended(stmt: usize, sql: &str, end: Option<StatementEnd>) -> StatementResult {
    let mut r = StatementResult {
        stmt,
        sql: sql.into(),
        engine: None,
        epoch: 0,
        store: ResultStore::new(Arc::from(Vec::<ColumnInfo>::new())),
        elapsed: None,
        source: None,
        plan: None,
        writes: None,
        session_gen: 0,
        count: CountState::Idle,
        after: Default::default(),
        closed: false,
    };
    if let Some(end) = end {
        r.store.finish(end);
    }
    r
}

/// Run All up to the UPDATE's question, then the dialog's Cancel.
fn cancelled_at_question(cx: &mut TestAppContext) -> Opened {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT x FROM t; UPDATE t SET x = 0");
    wait_real(cx, "the dialog", |cx| present(cx, o.win, "confirm-dialog"));
    o.model(cx).update(cx, |m, cx| m.answer(false, cx));
    o.idle(cx);
    o
}

#[gpui_kit::test]
fn a_skipped_statement_says_skipped_on_its_tab_and_body(cx: &mut TestAppContext) {
    let o = cancelled_at_question(cx);
    assert_eq!(marks(cx, &o), [ResultMark::Rows(3), ResultMark::Skipped]);
    click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(
        label_of(cx, o.win, "result-skipped").as_deref(),
        Some("Skipped")
    );
    assert!(
        !present(cx, o.win, "footer-rows"),
        "a skipped statement has no rows"
    );
}

#[gpui_kit::test]
fn a_picked_skipped_statement_is_the_status_subject_without_a_check(cx: &mut TestAppContext) {
    let o = cancelled_at_question(cx);
    // With no pick the bar describes what the grid shows: the SELECT's rows.
    let grid = o
        .model(cx)
        .read_with(cx, |m, _| displayed(m.results(), None));
    assert_eq!(grid, Some(0), "the grid opens on the rows");
    assert_eq!(
        label_of(cx, o.win, "status-statement").as_deref(),
        Some("SELECT x FROM t;")
    );
    click_id(cx, o.win, ("statement-result", 1usize));
    assert_eq!(
        label_of(cx, o.win, "status-statement").as_deref(),
        Some("UPDATE t SET x = 0"),
        "the picked skipped statement is the subject"
    );
    assert!(
        !present(cx, o.win, "status-rows"),
        "a skipped statement has no rows"
    );
    o.model(cx).read_with(cx, |m, _| {
        assert_eq!(
            status_mark(m.results()[1].store.end(), false),
            StatusMark::Neutral,
            "skipped is neither a failure nor a success"
        );
    });
}

#[test]
fn a_skipped_explain_body_says_skipped() {
    let mut r = ended(0, "UPDATE t SET x = 0", Some(StatementEnd::Skipped));
    r.plan = Some(PlanResult::new(
        Engine::Postgres,
        ExplainMode::Analyze,
        false,
    ));
    assert_eq!(
        result_mark(&r, None, false),
        ResultMark::Skipped,
        "the Plan tab shows its mark"
    );
    assert_eq!(
        dbento_app::result_body::result_body(&[r], None),
        dbento_app::result_body::ResultBody::Skipped
    );
}

#[gpui_kit::test]
fn a_cancel_the_user_asked_for_ends_stopped_not_failed(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    o.run(cx, LONG);
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| {
            m.results().first().is_some_and(|r| r.sql == LONG)
        })
    });
    m.update(cx, |m, _| m.cancel());
    o.idle(cx);
    m.read_with(cx, |m, _| {
        let r = &m.results()[0];
        assert!(
            matches!(
                r.store.end(),
                Some(StatementEnd::Stopped {
                    reason: StopReason::User,
                    ..
                })
            ),
            "{:?}",
            r.store.end()
        );
        assert_eq!(summary(r), "stopped");
        assert_eq!(status_mark(r.store.end(), false), StatusMark::Neutral);
    });
    assert!(!present(cx, o.win, "result-error"), "no red Query failed");
    assert_eq!(
        label_of(cx, o.win, "result-stopped").as_deref(),
        Some("Stopped")
    );
}

#[test]
fn a_statement_timeout_stays_a_failure() {
    let r = ended(
        0,
        "SELECT 1",
        Some(StatementEnd::Failed(ExecuteError::Timeout)),
    );
    assert_eq!(result_mark(&r, None, false), ResultMark::Failed);
    assert_eq!(status_mark(r.store.end(), false), StatusMark::Failed);
    let done = ended(0, "SELECT 1", Some(StatementEnd::Skipped));
    assert_eq!(status_mark(done.store.end(), true), StatusMark::Running);
    assert_eq!(status_mark(None, false), StatusMark::Done);
}

#[test]
fn without_a_pick_the_first_failed_statement_is_displayed() {
    let ok = ended(0, "SELECT 1", None);
    let bad = ended(
        1,
        "SELECT nope",
        Some(StatementEnd::Failed(ExecuteError::Timeout)),
    );
    assert_eq!(displayed(&[ok, bad], None), Some(1));
    let (ok, bad) = (
        ended(0, "SELECT 1", None),
        ended(
            1,
            "SELECT nope",
            Some(StatementEnd::Failed(ExecuteError::Timeout)),
        ),
    );
    assert_eq!(displayed(&[ok, bad], Some(0)), Some(0), "a pick wins");
}

#[gpui_kit::test]
fn run_all_that_fails_shows_the_failed_statement(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    o.run(cx, "SELECT x FROM t; SELECT * FROM nope");
    o.idle(cx);
    assert!(present(cx, o.win, "result-error"));
}

#[gpui_kit::test]
fn an_explain_waiting_on_its_question_does_not_say_explaining(cx: &mut TestAppContext) {
    init(cx);
    let pending = PlanResult::new(Engine::Postgres, ExplainMode::Analyze, false);
    let win = cx.add_window(|window, cx| PlanView::new(&pending, window, cx).waiting(true));
    assert_eq!(
        label_of(cx, win.into(), "plan-pending").as_deref(),
        Some("Waiting for confirmation")
    );
    let win = cx.add_window(|window, cx| PlanView::new(&pending, window, cx).waiting(false));
    assert_eq!(
        label_of(cx, win.into(), "plan-pending").as_deref(),
        Some("Explaining…")
    );
}

#[test]
fn a_statement_cut_by_a_command_or_a_loss_never_reads_as_done() {
    let stopped = |reason| StatementEnd::Stopped { rows: 1, reason };
    for (reason, want) in [
        (StopReason::User, StatusMark::Neutral),
        (StopReason::NewRun, StatusMark::Neutral),
        (StopReason::Closed, StatusMark::Neutral),
        (StopReason::Lost, StatusMark::Failed),
    ] {
        assert_eq!(status_mark(Some(&stopped(reason)), false), want);
    }
}

#[test]
fn a_late_failure_outranks_every_end_in_the_status_bar() {
    let mut r = ended(
        0,
        "INSERT INTO t VALUES (1)",
        Some(StatementEnd::Complete(Outcome::complete(0))),
    );
    assert_eq!(statement_mark(&r, false, false), StatusMark::Done);
    r.after = Aftermath::Failed("boom".into());
    assert_eq!(statement_mark(&r, false, false), StatusMark::Failed);
    assert_eq!(statement_mark(&r, true, false), StatusMark::Failed);
}

/// Runs `sql` without a row cap until it waits at its first rows.
fn paused_at_first_rows(cx: &mut TestAppContext, sql: &str) -> Opened {
    let o = opened(cx, T, "", 0);
    o.model(cx).update(cx, |m, _| m.set_max_rows(None));
    o.run(cx, sql);
    wait_real(cx, "the pause", |cx| {
        o.model(cx).read_with(cx, |m, _| m.paused().is_some())
    });
    o
}

#[gpui_kit::test]
fn a_paused_write_says_paused_until_it_ends(cx: &mut TestAppContext) {
    let write = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
                 INSERT INTO t SELECT x FROM r RETURNING x";
    let o = paused_at_first_rows(cx, write);
    let mark = |cx: &mut TestAppContext| label_of(cx, o.win, "status-mark");
    assert_eq!(mark(cx).as_deref(), Some("paused"));
    // A Stop is on its way, so it no longer waits for the user.
    o.model(cx).update(cx, |m, _| {
        assert!(!m.ending_pause());
        m.cancel();
        assert!(m.ending_pause());
    });
    wait_real(cx, "the write's end", |cx| {
        o.model(cx).read_with(cx, |m, _| m.paused().is_none())
    });
    assert_ne!(mark(cx).as_deref(), Some("paused"));
}

/// A stop inside a block lets the write end by itself and drops its later rows. The user pressed
/// Stop, so the footer says that the statement ran, and nothing offers rows that are gone.
#[gpui_kit::test]
fn a_stopped_write_that_ran_to_its_end_says_so(cx: &mut TestAppContext) {
    let write = "BEGIN; WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                 WHERE x < 5000) INSERT INTO t SELECT x FROM r RETURNING x";
    let o = paused_at_first_rows(cx, write);
    o.model(cx).update(cx, |m, _| m.cancel());
    wait_real(cx, "the write's end", |cx| {
        o.model(cx)
            .read_with(cx, |m, _| m.paused().is_none() && !m.running())
    });
    cx.run_until_parked();
    let n = o.model(cx).read_with(cx, |m, _| {
        assert!(!m.more_rows(1), "none can be loaded");
        group_digits(m.results().last().unwrap().store.rows())
    });
    let rows = format!("{n} of 5,000 rows");
    let label = |cx: &mut TestAppContext, id: &'static str| label_of(cx, o.win, id);
    let tab = label_of(cx, o.win, ("statement-result", 1usize));
    assert_eq!(tab.as_deref(), Some(rows.as_str()));
    assert_eq!(label(cx, "footer-rows").as_deref(), Some(rows.as_str()));
    let note = |ran: &str| {
        Some(format!(
            "{ran} Only the first {n} of its 5,000 rows were kept."
        ))
    };
    let open = note("The statement ran to its end and is not yet committed.");
    assert_eq!(label(cx, "footer-note"), open);
    assert_eq!(label(cx, "status-truncated"), None);
    // Once the block has ended the note may not call it uncommitted.
    let done = o.model(cx).update(cx, |m, cx| m.end_txn(true, cx)).unwrap();
    wait_real(cx, "the commit", |_| !done.is_empty());
    cx.run_until_parked();
    assert_eq!(
        label(cx, "footer-note"),
        note("The statement ran to its end.")
    );
}

#[test]
fn dropped_rows_are_told_by_what_is_known_of_the_end() {
    let dropped = |returned, block| {
        let mut r = ended(0, "INSERT INTO t SELECT 1 RETURNING x", None);
        r.after = Aftermath::Dropped { returned, block };
        r
    };
    let words = |r: &StatementResult| dropped_note(r).unwrap().0;
    let alone = dropped(Some(5_000), DroppedIn::Alone);
    assert_eq!(
        words(&alone),
        "The statement finished before the Stop took effect. \
         Only the first 0 of its 5,000 rows were kept."
    );
    let unclear = words(&dropped(Some(5_000), DroppedIn::Unclear));
    assert!(
        unclear.starts_with("The statement ran to its end. "),
        "{unclear}"
    );
    // A limit cut it, so nobody saw its end and nothing is claimed of it.
    let capped = dropped(None, DroppedIn::Alone);
    assert_eq!(
        words(&capped),
        "Only the first 0 rows were kept; the Stop dropped the rest."
    );
    assert_eq!(kept_rows(&capped).as_deref(), Some("0+ rows"));
    assert_eq!(
        result_mark(&alone, None, false),
        ResultMark::Kept("0 of 5,000 rows".into())
    );
    assert_eq!(dropped_note(&ended(0, "SELECT 1", None)), None);
}

#[test]
fn a_stop_that_reads_on_promises_no_more_than_it_knows() {
    let full = |stage| stop_stage_note(stage).0;
    assert_eq!(
        full(StopStage::Discarding),
        "Stopping: discarding remaining rows"
    );
    assert_eq!(
        full(StopStage::Waiting),
        "Stopping: waiting for the statement to end"
    );
    let overdue = |open, certain| full(StopStage::Overdue { open, certain });
    assert_eq!(
        overdue(true, true),
        "Still reading this result to keep the open transaction. \
         Stop again to end it now; this may lose the transaction."
    );
    for unsure in [
        overdue(true, false),
        overdue(false, true),
        overdue(false, false),
    ] {
        assert!(unsure.contains("Stop again to end it now"), "{unsure}");
        assert!(unsure.ends_with("may or may not be saved."), "{unsure}");
    }
}

/// The open transaction may hold a write that a late Stop ended. The pane says so until the
/// transaction ends, and Commit stays the user's to press.
#[gpui_kit::test]
fn a_late_stop_says_that_the_open_transaction_may_hold_the_write(cx: &mut TestAppContext) {
    let write = "BEGIN; WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                 WHERE x < 5000) INSERT INTO t SELECT x FROM r RETURNING x";
    let o = paused_at_first_rows(cx, write);
    let held = |cx: &mut TestAppContext| {
        o.model(cx).update(cx, |m, cx| {
            let (run_id, stmt) = (m.run_id(), 1);
            let (reason, news) = (StopReason::User, StopNews::Held);
            m.apply(Event::StatementDone {
                run_id,
                stmt,
                end: StatementEnd::Stopped {
                    rows: 2_048,
                    reason,
                },
                elapsed: Duration::ZERO,
            });
            m.apply(Event::AfterStop { run_id, stmt, news });
            m.apply(Event::RunDone { run_id });
            cx.notify();
        });
        cx.run_until_parked();
    };
    held(cx);
    let note = label_of(cx, o.win, "footer-note").unwrap();
    assert_eq!(note, format!("stopped: {HELD_WRITE}"));
    let tab = label_of(cx, o.win, ("statement-result", 1usize)).unwrap();
    assert!(
        tab.ends_with("(stopped, may be in the open transaction)"),
        "{tab}"
    );
    o.model(cx).read_with(cx, |m, _| {
        assert!(m.can_commit(), "offered, not run");
        assert!(m.txn().open());
    });
    // The transaction's end leaves the doubt, not the advice to roll back.
    let ended = |cx: &mut TestAppContext| {
        o.model(cx).update(cx, |m, _| {
            m.apply(Event::Transaction {
                state: TxnState::Idle,
                statements: 0,
                since: None,
            });
            m.results().last().unwrap().after.clone()
        })
    };
    assert_eq!(ended(cx), Aftermath::Unsure(CUT_WRITE.into()));
}

/// A write that its transaction does not undo, or one that failed late, has more to say than that
/// the block may hold it, and a Roll back must not turn that into "nothing saved".
#[gpui_kit::test]
fn a_late_stop_keeps_what_the_statement_had_left_to_say(cx: &mut TestAppContext) {
    let write = "BEGIN; WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                 WHERE x < 5000) INSERT INTO t SELECT x FROM r RETURNING x";
    let told = [
        (true, None, Aftermath::Unsure(CUT_WRITE.into())),
        (false, Some("boom"), Aftermath::Failed("boom".into())),
    ];
    for (can_persist, late, want) in told {
        let o = paused_at_first_rows(cx, write);
        o.model(cx).update(cx, |m, cx| {
            let (run_id, stmt) = (m.run_id(), 1);
            m.apply(Event::Executing {
                run_id,
                stmt,
                sql: "CALL p()".into(),
                writes: Writes::Yes,
                can_persist,
            });
            let (reason, news) = (StopReason::User, StopNews::Held);
            m.apply(Event::StatementDone {
                run_id,
                stmt,
                end: StatementEnd::Stopped {
                    rows: 2_048,
                    reason,
                },
                elapsed: Duration::ZERO,
            });
            if let Some(message) = late {
                m.apply(Event::SettleFailed {
                    run_id: Some(run_id),
                    stmt: Some(stmt),
                    message: message.into(),
                });
            }
            m.apply(Event::AfterStop { run_id, stmt, news });
            m.apply(Event::RunDone { run_id });
            assert_eq!(m.results().last().unwrap().after, want);
            assert!(m.end_txn(false, cx).is_some(), "the Roll back is sent");
            m.apply(Event::Transaction {
                state: TxnState::Idle,
                statements: 0,
                since: None,
            });
            assert_eq!(m.results().last().unwrap().after, want);
        });
    }
}

/// The footer tells the wait where the statement's end would stand.
#[gpui_kit::test]
fn the_footer_tells_an_overdue_stop(cx: &mut TestAppContext) {
    let write = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
                 INSERT INTO t SELECT x FROM r RETURNING x";
    let o = paused_at_first_rows(cx, write);
    o.model(cx).update(cx, |m, cx| {
        let (run_id, stmt) = (m.run_id(), 0);
        let news = StopNews::Overdue { open: true };
        m.apply(Event::AfterStop { run_id, stmt, news });
        cx.notify();
    });
    cx.run_until_parked();
    let note = label_of(cx, o.win, "footer-note").unwrap();
    assert!(note.starts_with("Still reading this result"), "{note}");
    // Even its short words are over 200 px wide, so a narrower note is a clipped one.
    for width in [1280., 900.] {
        cx.simulate_window_resize(o.win, size(px(width), px(800.)));
        for _ in 0..4 {
            cx.run_until_parked();
            bounds(cx, &o, "footer-note");
        }
        let (note, footer) = (
            bounds(cx, &o, "footer-note"),
            bounds(cx, &o, "result-footer"),
        );
        assert!(note.size.width > px(200.), "{width}: {note:?}");
        assert!(
            note.right() <= footer.right(),
            "{width}: {note:?} in {footer:?}"
        );
    }
}

/// A write that has not paused is warned of in the same words, for as long as it runs.
#[gpui_kit::test]
fn the_footer_tells_an_overdue_stop_of_an_executing_write(cx: &mut TestAppContext) {
    // It counts forever before its first row, so every event below is this test's own.
    let write = "BEGIN; WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
                 INSERT INTO t SELECT count(*) FROM r RETURNING x";
    let stopped = StatementEnd::Stopped {
        rows: 0,
        reason: StopReason::User,
    };
    for end in [
        StatementEnd::Complete(Outcome::complete(0)),
        StatementEnd::Failed(ExecuteError::Timeout),
        stopped,
    ] {
        let o = opened(cx, T, "", 0);
        o.run(cx, write);
        let m = o.model(cx);
        wait_real(cx, "the write", |cx| {
            m.read_with(cx, |m, _| m.awaiting_rows(1).is_some())
        });
        assert_eq!(label_of(cx, o.win, "footer-note"), None);
        let (run_id, how) = (m.read_with(cx, |m, _| m.run_id()), format!("{end:?}"));
        let apply = |cx: &mut TestAppContext, event: Event| {
            m.update(cx, |m, cx| {
                m.apply(event);
                cx.notify();
            });
            cx.run_until_parked();
            label_of(cx, o.win, "footer-note").unwrap_or_default()
        };
        let news = Event::AfterStop {
            run_id,
            stmt: 1,
            news: StopNews::Overdue { open: true },
        };
        let note = apply(cx, news);
        let told = StopStage::Overdue {
            open: true,
            certain: true,
        };
        assert_eq!(note, stop_stage_note(told).0);
        let done = Event::StatementDone {
            run_id,
            stmt: 1,
            end,
            elapsed: Duration::ZERO,
        };
        let note = apply(cx, done);
        assert!(!note.contains("Still reading"), "{how}: {note}");
        let next = Event::Executing {
            run_id,
            stmt: 2,
            sql: "SELECT 1".into(),
            writes: Writes::No,
            can_persist: false,
        };
        apply(cx, next);
        m.update(cx, |m, _| {
            assert_eq!(m.stop_stage(2), None, "{how}: the next one is not told of");
            m.cancel();
        });
    }
}

#[gpui_kit::test]
fn a_paused_read_keeps_its_mark(cx: &mut TestAppContext) {
    let o = paused_at_first_rows(cx, support::MANY);
    assert_eq!(label_of(cx, o.win, "status-mark").as_deref(), Some("done"));
}

#[test]
fn only_a_late_failure_outranks_a_pause() {
    let mut r = ended(0, "INSERT INTO t VALUES (1) RETURNING x", None);
    assert_eq!(statement_mark(&r, false, true), StatusMark::Paused);
    r.after = Aftermath::Failed("boom".into());
    assert_eq!(statement_mark(&r, false, true), StatusMark::Failed);
}

#[test]
fn a_stopped_statement_without_columns_has_no_rows_to_miss() {
    let r = ended(0, "INSERT INTO t VALUES (1)", Some(stop(StopReason::User)));
    assert_eq!(result_mark(&r, None, false), ResultMark::Stopped(None));
}

/// A tab showing one statement, a write or a read, that ended as `end`; with `columns` it had
/// reported some and no rows.
fn cut(cx: &mut TestAppContext, writes: Writes, columns: bool, end: StatementEnd) -> Opened {
    let o = opened(cx, T, "", 0);
    let sql = "INSERT INTO t VALUES (9)";
    o.model(cx).update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::Executing {
            run_id,
            stmt: 0,
            sql: sql.into(),
            writes,
            can_persist: writes != Writes::No,
        });
        if columns {
            m.apply(Event::StatementStarted {
                run_id,
                stmt: 0,
                sql: sql.into(),
                columns: support::batches("SELECT 1 AS a").0,
                writes,
            });
        }
        m.apply(Event::StatementDone {
            run_id,
            stmt: 0,
            end,
            elapsed: Duration::from_millis(5),
        });
        m.apply(Event::RunDone { run_id });
        cx.notify();
    });
    cx.run_until_parked();
    o
}

fn stop(reason: StopReason) -> StatementEnd {
    StatementEnd::Stopped { rows: 0, reason }
}

#[gpui_kit::test]
fn a_stopped_statement_says_what_it_kept(cx: &mut TestAppContext) {
    let unsure = (
        "stopped, may or may not have been saved",
        "stopped, may or may not have been saved",
        "Stopped. The write may or may not have been saved.",
    );
    let read = ("stopped", "stopped", "Stopped");
    for (writes, end, (tab, footer, body)) in [
        (Writes::Yes, stop(StopReason::User), unsure),
        (Writes::Unknown, stop(StopReason::NewRun), unsure),
        (Writes::No, stop(StopReason::User), read),
        (Writes::No, stop(StopReason::NewRun), read),
    ] {
        let o = cut(cx, writes, false, end);
        let label = |cx: &mut TestAppContext, id: &'static str| label_of(cx, o.win, id);
        assert_eq!(
            label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
            Some(tab)
        );
        assert_eq!(label(cx, "footer-note").as_deref(), Some(footer));
        assert_eq!(label(cx, "result-stopped").as_deref(), Some(body));
        assert_eq!(label(cx, "status-mark").as_deref(), Some("not finished"));
    }
}

#[gpui_kit::test]
fn an_unsure_stop_keeps_its_whole_warning_in_the_tooltip(cx: &mut TestAppContext) {
    let o = cut(cx, Writes::Yes, false, stop(StopReason::User));
    hover(cx, o.win, "footer-note");
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(
        label_of(cx, o.win, "tooltip-text"),
        Some(format!(
            "stopped, may or may not have been saved\n{CUT_WRITE}"
        ))
    );
}

#[gpui_kit::test]
fn a_stopped_read_without_rows_does_not_say_no_rows(cx: &mut TestAppContext) {
    for reason in [StopReason::User, StopReason::NewRun, StopReason::Closed] {
        let o = cut(cx, Writes::No, true, stop(reason));
        assert_eq!(
            label_of(cx, o.win, "result-empty").as_deref(),
            Some("Stopped before any rows arrived")
        );
    }
    let done = StatementEnd::Complete(Outcome::complete(0));
    let o = cut(cx, Writes::No, true, done);
    assert_eq!(
        label_of(cx, o.win, "result-empty").as_deref(),
        Some("No rows")
    );
}

#[gpui_kit::test]
fn a_stopped_sqlite_write_says_nothing_was_saved(cx: &mut TestAppContext) {
    let o = opened(cx, T, "", 0);
    let m = o.model(cx);
    o.run(
        cx,
        "INSERT INTO t WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
         SELECT count(*) FROM r",
    );
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| !m.results().is_empty())
    });
    m.update(cx, |m, _| m.cancel());
    o.idle(cx);
    assert_eq!(o.fx.count("SELECT count(*) FROM t"), 3);
    assert_eq!(
        label_of(cx, o.win, ("statement-result", 0usize)).as_deref(),
        Some("stopped, nothing saved")
    );
    assert_eq!(
        label_of(cx, o.win, "footer-note").as_deref(),
        Some("stopped, nothing saved")
    );
    assert_eq!(
        label_of(cx, o.win, "result-stopped").as_deref(),
        Some("Stopped. Nothing was saved.")
    );
}

fn fails_late(cx: &mut TestAppContext, o: &Opened, message: &str) {
    o.model(cx).update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: message.into(),
        });
        cx.notify();
    });
    cx.run_until_parked();
}

/// What the tab, the footer and the body say of the first statement.
fn told(cx: &mut TestAppContext, o: &Opened, body: &'static str) -> [Option<String>; 3] {
    [
        label_of(cx, o.win, ("statement-result", 0usize)),
        label_of(cx, o.win, "footer-note"),
        label_of(cx, o.win, body),
    ]
}

#[gpui_kit::test]
fn a_late_failure_of_an_unsure_write_keeps_the_doubt_everywhere(cx: &mut TestAppContext) {
    const BODY: &str = "Stopped, then failed. The write may or may not have been saved.";
    let core = ExecuteError::cancelled_write(Engine::Duckdb, "INSERT INTO t VALUES (9)").unwrap();
    for (message, shown) in [
        ("boom", "boom; may or may not have been saved"),
        // Core's own words already carry the doubt.
        (core.as_str(), core.as_str()),
    ] {
        let o = cut(cx, Writes::Yes, false, stop(StopReason::User));
        // A second late failure must not lose what the first one kept.
        for _ in 0..2 {
            fails_late(cx, &o, message);
            let want = [
                format!("stopped, then failed: {shown}"),
                format!("failed afterwards: {shown}"),
                BODY.to_owned(),
            ];
            assert_eq!(told(cx, &o, "result-stopped"), want.map(Some));
        }
    }
    let o = cut(cx, Writes::No, false, stop(StopReason::User));
    fails_late(cx, &o, "boom");
    let want = [
        "stopped, then failed: boom",
        "failed afterwards: boom",
        "Stopped, then failed",
    ];
    assert_eq!(
        told(cx, &o, "result-stopped"),
        want.map(|w| Some(w.to_owned()))
    );
}

/// libSQL words the same doubt its own way.
#[test]
fn a_late_libsql_stop_keeps_its_doubt_in_the_body() {
    let sql = "INSERT INTO t VALUES (9)";
    let mut r = ended(0, sql, Some(stop(StopReason::User)));
    r.engine = Some(Engine::Libsql);
    r.after = Aftermath::Failed(ExecuteError::cancelled_write(Engine::Libsql, sql).unwrap());
    assert_eq!(
        dbento_app::result_body::result_body(&[r], None),
        dbento_app::result_body::ResultBody::Stopped(
            "Stopped, then failed. The write may or may not have been saved.".into()
        )
    );
}

/// A database error is told with its code, which then follows the advice to check.
#[test]
fn a_late_error_with_a_code_keeps_its_doubt_in_the_body() {
    let sql = "INSERT INTO t VALUES (9)";
    let e = ExecuteError::database("8134", "Divide by zero error encountered.");
    let told = e.with_code(e.unsure_write(Engine::Mssql, sql).unwrap());
    assert!(told.ends_with("(8134)"), "{told}");
    let mut done = Outcome::complete(0);
    done.rows_affected = Some(1);
    let mut r = ended(0, sql, Some(StatementEnd::Complete(done)));
    r.engine = Some(Engine::Mssql);
    r.after = Aftermath::Failed(told);
    assert!(r.unsure());
    assert_eq!(
        dbento_app::result_body::result_body(&[r], None),
        dbento_app::result_body::ResultBody::Dml(
            "1 row inserted, then failed. The write may or may not have been saved.".into()
        )
    );
}

/// An escape from the read-only transaction words the doubt its own way too.
#[test]
fn a_late_escape_keeps_its_doubt_in_the_body() {
    let mut r = ended(0, "SELECT f()", Some(stop(StopReason::User)));
    r.after = Aftermath::Failed(ExecuteError::ReadOnlyEscaped.to_string());
    assert_eq!(
        dbento_app::result_body::result_body(&[r], None),
        dbento_app::result_body::ResultBody::Stopped(
            "Stopped, then failed. The write may or may not have been saved.".into()
        )
    );
}

#[gpui_kit::test]
fn a_late_failure_without_rows_does_not_say_no_rows(cx: &mut TestAppContext) {
    let done = StatementEnd::Complete(Outcome::complete(0));
    for (end, want) in [
        (done, "0 rows, then failed"),
        (stop(StopReason::User), "Stopped, then failed"),
    ] {
        let o = cut(cx, Writes::No, true, end);
        fails_late(cx, &o, "boom");
        assert_eq!(label_of(cx, o.win, "result-empty").as_deref(), Some(want));
    }
}

fn bounds(cx: &mut TestAppContext, o: &Opened, id: &'static str) -> Bounds<Pixels> {
    cx.update_window(o.win, |_, w, cx| {
        w.render_frame(cx);
        w.find(id).bounds()
    })
    .unwrap()
}

/// Narrows the window until the results pane is about 270 px wide.
fn narrow(cx: &mut TestAppContext, o: &Opened) {
    let mut width = 900.;
    for _ in 0..4 {
        cx.simulate_window_resize(o.win, size(px(width), px(800.)));
        cx.run_until_parked();
        width -= f32::from(bounds(cx, o, "result-grid").size.width) - 270.;
    }
    let pane = f32::from(bounds(cx, o, "result-grid").size.width);
    assert!((250. ..290.).contains(&pane), "the pane is {pane} wide");
}

#[gpui_kit::test]
fn a_result_message_wraps_inside_a_narrow_pane(cx: &mut TestAppContext) {
    let done = || StatementEnd::Complete(Outcome::complete(0));
    // The body without columns, with a stop or a change, and the text over an empty grid.
    for (end, columns, late, id) in [
        (stop(StopReason::User), false, false, "result-message-text"),
        (done(), false, true, "result-message-text"),
        (done(), true, true, "result-empty"),
    ] {
        let label = format!("{id} {end:?}");
        let o = cut(cx, Writes::Yes, columns, end);
        if late {
            fails_late(cx, &o, CUT_WRITE);
        }
        narrow(cx, &o);
        let (pane, text) = (bounds(cx, &o, "result-grid"), bounds(cx, &o, id));
        assert!(
            text.left() >= pane.left() + px(8.) && text.right() <= pane.right() - px(8.),
            "{label}: the text {text:?} leaves the pane {pane:?}"
        );
        assert!(
            text.size.height > px(30.),
            "{label}: it takes more than one line"
        );
        let off = f32::from(text.center().x - pane.center().x).abs();
        assert!(off <= 1., "{label}: {off} px off the middle");
    }
}
