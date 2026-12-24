use crate::support;
use crate::support::{LONG, fixture, init_tokio, opened, spec, wait_real};
use dbento_app::app::AppPaths;
use dbento_app::history::{HistoryLog, history_outcome};
use dbento_app::runner::{Event, StatementEnd, StopReason};
use dbento_app::tab_model::TabModel;
use dbento_app::txn::COMMIT_UNCONFIRMED;
use dbento_core::{
    Engine, ExecuteError, ExplainMode, History, HistoryEntry, HistoryFilter, HistoryOutcome,
    explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::path::{Path, PathBuf};
use std::time::Duration;

const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";

fn entries(path: &Path) -> Vec<HistoryEntry> {
    History::open(path)
        .map(|h| h.recent(&HistoryFilter::default(), 100))
        .unwrap_or_default()
}
fn logged(cx: &mut TestAppContext, fx: &support::Fx, dir: &Path) -> (Entity<TabModel>, PathBuf) {
    init_tokio(cx);
    let path = dir.join("history.jsonl");
    let log = cx.new(|_| HistoryLog::new(path.clone()));
    let m = cx.new(|_| TabModel::new(spec(fx, "lite")));
    m.update(cx, |m, _| m.set_history(log));
    (m, path)
}

#[gpui_kit::test]
fn each_statement_of_a_run_is_recorded_once_with_its_outcome(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| m.run("SELECT x FROM t; SELEC 1".into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    let e = entries(&path);
    assert_eq!(
        (e[1].sql(), e[1].connection(), e[1].workspace()),
        ("SELECT x FROM t", "lite", fx.ws.dir())
    );
    assert_eq!(
        e[1].outcome(),
        &HistoryOutcome::Ok {
            rows: 3,
            truncated: false,
            rows_affected: None
        }
    );
    assert_eq!(e[0].sql(), "SELEC 1");
    assert!(matches!(e[0].outcome(), HistoryOutcome::Failed { message } if !message.is_empty()));
    cx.run_until_parked();
    assert_eq!(entries(&path).len(), 2, "nothing is recorded twice");
}

#[gpui_kit::test]
fn a_skip_and_a_settle_failure_are_recorded(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| {
        m.apply(Event::Executing {
            run_id: 0,
            stmt: 0,
            sql: "UPDATE t SET x = 0".into(),
        });
        m.apply(Event::StatementDone {
            run_id: 0,
            stmt: 0,
            end: StatementEnd::Skipped,
            elapsed: Duration::ZERO,
        });
        m.apply(Event::SettleFailed {
            run_id: Some(0),
            stmt: Some(0),
            message: "deferred constraint failed".into(),
        });
        m.flush_history(cx);
    });
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    let e = entries(&path);
    assert_eq!(
        (e[1].sql(), e[1].outcome()),
        ("UPDATE t SET x = 0", &HistoryOutcome::Skipped)
    );
    assert_eq!(e[0].sql(), "UPDATE t SET x = 0");
    assert!(
        matches!(e[0].outcome(), HistoryOutcome::Failed { message } if message.contains("deferred constraint failed"))
    );
}

/// A tab whose real run of `sql` has ended and been recorded, before any settle failure.
fn ran(
    cx: &mut TestAppContext,
    fx: &support::Fx,
    dir: &Path,
    sql: &str,
    statements: usize,
) -> (Entity<TabModel>, PathBuf) {
    let (m, path) = logged(cx, fx, dir);
    m.update(cx, |m, cx| m.run(sql.into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    wait_real(cx, "its entries", |_| entries(&path).len() == statements);
    (m, path)
}

/// Applies a settle failure of the run `back` runs before the tab's own (None: of no run), and
/// returns the notice it leaves and how many history entries it queued.
fn settle_fails(
    cx: &mut TestAppContext,
    (m, path): &(Entity<TabModel>, PathBuf),
    back: Option<u64>,
    stmt: Option<usize>,
) -> (Option<String>, usize) {
    let before = entries(path).len();
    let notice = m.update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: back.map(|n| m.run_id() - n),
            stmt,
            message: "boom".into(),
        });
        m.flush_history(cx);
        m.notice().map(str::to_owned)
    });
    cx.run_until_parked();
    (notice, entries(path).len() - before)
}

fn failed(message: &str) -> HistoryOutcome {
    HistoryOutcome::Failed {
        message: message.into(),
    }
}

#[gpui_kit::test]
fn a_late_error_is_recorded_against_its_statement_and_the_others_stay_ok(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let tab = ran(cx, &fx, dir.path(), "SELECT 1; SELECT 2; SELECT 3", 3);
    let (notice, added) = settle_fails(cx, &tab, Some(0), Some(1));
    assert_eq!(notice.as_deref(), Some("after statement 2: boom"));
    assert_eq!(added, 1);
    let e = entries(&tab.1);
    assert_eq!(
        (e[0].sql(), e[0].outcome()),
        ("SELECT 2", &failed("after the statement: boom"))
    );
    for e in &e[1..] {
        assert!(matches!(e.outcome(), HistoryOutcome::Ok { .. }), "{e:?}");
    }
}

#[gpui_kit::test]
fn a_late_error_of_no_one_statement_is_recorded_with_the_runs_text(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let tab = ran(cx, &fx, dir.path(), "SELECT 1; SELECT 2", 2);
    let (notice, added) = settle_fails(cx, &tab, Some(0), None);
    assert_eq!(notice.as_deref(), Some("after the run: boom"));
    assert_eq!(added, 1);
    let e = entries(&tab.1);
    assert_eq!(
        (e[0].sql(), e[0].outcome()),
        ("SELECT 1; SELECT 2", &failed("after the run: boom"))
    );
}

#[gpui_kit::test]
fn a_one_statement_runs_late_error_is_shown_plain(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let tab = ran(cx, &fx, dir.path(), "SELECT 1;", 1);
    let (notice, added) = settle_fails(cx, &tab, Some(0), Some(0));
    assert_eq!((notice.as_deref(), added), (Some("boom"), 1));
    assert_eq!(
        entries(&tab.1)[0].outcome(),
        &failed("after the statement: boom")
    );
}

// The tab has already cleared the replaced run's results, so nothing here can be blamed.
#[gpui_kit::test]
fn a_replaced_runs_late_error_is_announced_and_records_nothing(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let tab = ran(cx, &fx, dir.path(), "SELECT 1; SELECT 2", 2);
    for stmt in [Some(0), None] {
        let (notice, added) = settle_fails(cx, &tab, Some(1), stmt);
        assert_eq!(notice.as_deref(), Some("previous run: boom"));
        assert_eq!(added, 0);
    }
}

#[gpui_kit::test]
fn an_exports_or_counts_late_error_is_shown_plain_and_records_nothing(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let tab = ran(cx, &fx, dir.path(), "SELECT 1; SELECT 2", 2);
    let (notice, added) = settle_fails(cx, &tab, None, None);
    assert_eq!((notice.as_deref(), added), (Some("boom"), 0));
}

#[gpui_kit::test]
fn an_explains_late_error_records_nothing(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    let request = explain_request(Engine::Sqlite, "SELECT x FROM t", ExplainMode::Plan).unwrap();
    m.update(cx, |m, cx| assert!(m.request_explain(request, 0, cx)));
    wait_real(cx, "the plan", |cx| m.read_with(cx, |m, _| !m.running()));
    let (notice, added) = settle_fails(cx, &(m, path), Some(0), None);
    assert_eq!((notice.as_deref(), added), (Some("boom"), 0));
}

// The Disconnected that follows replaces the notice, so only the history keeps the statement.
#[gpui_kit::test]
fn a_drain_cap_stop_is_recorded_against_the_cut_statement(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = ran(cx, &fx, dir.path(), "SELECT 1; SELECT 2", 2);
    let stopped = ExecuteError::StoppedAtDrainCap.to_string();
    m.update(cx, |m, cx| {
        m.apply(Event::SettleFailed {
            run_id: Some(m.run_id()),
            stmt: Some(0),
            message: stopped.clone(),
        });
        m.apply(Event::Disconnected {
            reason: stopped.clone(),
        });
        m.flush_history(cx);
        assert_eq!(m.notice(), Some(stopped.as_str()));
    });
    wait_real(cx, "the third entry", |_| entries(&path).len() == 3);
    let e = entries(&path);
    assert_eq!(
        (e[0].sql(), e[0].outcome()),
        (
            "SELECT 1",
            &failed(&format!("after the statement: {stopped}"))
        )
    );
}

#[gpui_kit::test]
fn a_commit_cut_before_its_answer_is_recorded_as_failed_and_the_insert_keeps_its_result(
    cx: &mut TestAppContext,
) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    // A real run gives the INSERT its own outcome; the cut COMMIT follows as the runner tells it.
    m.update(cx, |m, cx| {
        m.run("BEGIN; INSERT INTO t VALUES (4)".into(), cx)
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        m.apply(Event::Executing {
            run_id,
            stmt: 2,
            sql: "COMMIT".into(),
        });
        m.apply(Event::StatementDone {
            run_id,
            stmt: 2,
            end: StatementEnd::Failed(ExecuteError::WriteUnconfirmed),
            elapsed: Duration::ZERO,
        });
        m.apply(Event::Disconnected {
            reason: COMMIT_UNCONFIRMED.into(),
        });
        m.apply(Event::TransactionFailed {
            message: COMMIT_UNCONFIRMED.into(),
            unknown: true,
        });
        m.flush_history(cx);
    });
    wait_real(cx, "three entries", |_| entries(&path).len() == 3);
    let e = entries(&path);
    assert_eq!(e[0].sql(), "COMMIT");
    assert_eq!(
        e[0].outcome(),
        &HistoryOutcome::Failed {
            message: ExecuteError::WriteUnconfirmed.to_string()
        }
    );
    assert_eq!(e[1].sql(), "INSERT INTO t VALUES (4)");
    assert!(
        matches!(e[1].outcome(), HistoryOutcome::Ok { .. }),
        "{:?}",
        e[1].outcome()
    );
}

#[gpui_kit::test]
fn a_statement_cut_by_closing_the_tab_is_recorded_as_cancelled(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| m.run(LONG.into(), cx));
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| !m.results().is_empty())
    });
    let _closing = m.update(cx, |m, cx| m.close(cx));
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].outcome(), &HistoryOutcome::Cancelled);
}

#[gpui_kit::test]
fn a_statement_replaced_by_a_new_run_is_recorded_as_cancelled(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    // A cap above MANY's rows keeps the stream open, so it parks instead of truncating.
    m.update(cx, |m, _| m.set_max_rows(Some(10_000)));
    m.update(cx, |m, cx| m.run(support::MANY.into(), cx));
    wait_real(cx, "the park", |cx| {
        m.read_with(cx, |m, _| m.paused().is_some())
    });
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    let e = entries(&path);
    assert!(e[1].sql().starts_with("WITH RECURSIVE"), "{}", e[1].sql());
    assert_eq!(e[1].outcome(), &HistoryOutcome::Cancelled);
    assert_eq!(e[0].sql(), "SELECT 1");
    cx.run_until_parked();
    assert_eq!(
        entries(&path).len(),
        2,
        "the replaced run's late end adds nothing"
    );
}

#[gpui_kit::test]
fn a_statement_lost_with_its_runner_is_recorded_as_failed(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture("", ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| {
        m.apply(Event::Executing {
            run_id: 0,
            stmt: 0,
            sql: "SELECT 1".into(),
        });
        m.apply(Event::Stopped {
            message: "session stopped".into(),
        });
        m.flush_history(cx);
    });
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(
        entries(&path)[0].outcome(),
        &HistoryOutcome::Failed {
            message: "session stopped".into()
        }
    );
}

#[test]
fn stopped_and_failed_ends_map_to_their_outcomes() {
    let stopped = |reason| StatementEnd::Stopped { rows: 5, reason };
    assert_eq!(
        history_outcome(&StatementEnd::Skipped),
        HistoryOutcome::Skipped
    );
    for r in [StopReason::User, StopReason::NewRun, StopReason::Closed] {
        assert_eq!(history_outcome(&stopped(r)), HistoryOutcome::Cancelled);
    }
    assert_eq!(
        history_outcome(&stopped(StopReason::MemoryBudget)),
        HistoryOutcome::Ok {
            rows: 5,
            truncated: true,
            rows_affected: None
        }
    );
    assert_eq!(
        history_outcome(&stopped(StopReason::Lost)),
        HistoryOutcome::Failed {
            message: "session stopped".into()
        }
    );
    assert_eq!(
        history_outcome(&StatementEnd::Failed(ExecuteError::Cancelled)),
        HistoryOutcome::Cancelled
    );
}

#[gpui_kit::test]
fn the_app_records_into_its_history_file(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    o.run(cx, "SELECT 1");
    o.idle(cx);
    let path = AppPaths::in_dir(o.files.path()).history;
    wait_real(cx, "the entry", |_| entries(&path).len() == 1);
    assert_eq!(entries(&path)[0].sql(), "SELECT 1");
}
