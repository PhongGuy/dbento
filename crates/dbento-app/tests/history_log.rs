use crate::support;
use crate::support::{LONG, fixture, init_tokio, opened, spec, wait_real, wait_real_or};
use dbento_app::app::AppPaths;
use dbento_app::history::{HistoryLog, history_outcome};
use dbento_app::result_body::{ResultBody, result_body};
use dbento_app::runner::{Event, StatementEnd, StopNews, StopReason};
use dbento_app::tab_model::{Aftermath, CUT_WRITE, DroppedIn, HELD_WRITE, TabModel};
use dbento_app::txn::COMMIT_UNCONFIRMED;
use dbento_core::{
    Engine, ExecuteError, ExplainMode, History, HistoryEntry, HistoryFilter, HistoryOutcome,
    Outcome, Workspace, Writes, explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const T: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1),(2),(3);";

fn entries(path: &Path) -> Vec<HistoryEntry> {
    History::open(path)
        .map(|h| h.recent(&HistoryFilter::default(), 100))
        .unwrap_or_default()
}
fn logged(cx: &mut TestAppContext, fx: &support::Fx, dir: &Path) -> (Entity<TabModel>, PathBuf) {
    init_tokio(cx);
    logged_on(cx, spec(fx, "lite"), dir)
}
/// [`logged`] on any spec. The caller sets tokio up once: a second runtime would end the first.
fn logged_on(
    cx: &mut TestAppContext,
    spec: dbento_app::runner::RunnerSpec,
    dir: &Path,
) -> (Entity<TabModel>, PathBuf) {
    let path = dir.join("history.jsonl");
    let log = cx.new(|_| HistoryLog::new(path.clone()));
    let m = cx.new(|_| TabModel::new(spec));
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
            writes: Writes::Yes,
            can_persist: true,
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
            writes: Writes::Yes,
            can_persist: true,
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
            writes: Writes::No,
            can_persist: false,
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

#[gpui_kit::test]
fn a_write_cut_by_a_new_run_is_recorded_as_unknown(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    let write = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) \
                 INSERT INTO t SELECT x FROM r RETURNING x";
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        m.run(write.into(), cx);
    });
    wait_real(cx, "the pause", |cx| {
        m.read_with(cx, |m, _| m.paused().is_some())
    });
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    let e = entries(&path);
    assert_eq!((e[1].sql(), e[1].outcome()), (write, &failed(CUT_WRITE)));
    assert_eq!(e[0].sql(), "SELECT 1");
}

/// SQLite calls COMMIT a read, yet one cut in its busy wait may still commit. The history says
/// so, and so does the pane of a tab whose results stay.
#[gpui_kit::test]
fn a_commit_cut_in_its_busy_wait_is_recorded_as_unknown(cx: &mut TestAppContext) {
    init_tokio(cx);
    for close in [false, true] {
        let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
        let (m, path) = logged_on(cx, spec(&fx, "lite"), dir.path());
        let reader = rusqlite::Connection::open(support::db(&fx)).unwrap();
        let mut held = reader.prepare("SELECT x FROM t").unwrap();
        let mut rows = held.query([]).unwrap();
        assert!(rows.next().unwrap().is_some(), "the read holds the file");
        m.update(cx, |m, cx| {
            m.run("BEGIN; INSERT INTO t VALUES (4); COMMIT".into(), cx)
        });
        wait_real(cx, "the commit's start", |cx| {
            m.read_with(cx, |m, _| m.results().len() == 3)
        });
        let _closing = m.update(cx, |m, cx| {
            assert!(m.results()[2].store.end().is_none(), "the commit waits");
            if close {
                return Some(m.close(cx));
            }
            m.run("SELECT 1".into(), cx);
            None
        });
        let commit = |path: &Path| entries(path).into_iter().find(|e| e.sql() == "COMMIT");
        wait_real(cx, "the commit's entry", |_| commit(&path).is_some());
        assert_eq!(commit(&path).unwrap().outcome(), &failed(CUT_WRITE));
        if close {
            m.read_with(cx, |m, _| {
                assert_eq!(m.results()[2].after, Aftermath::Unsure(CUT_WRITE.into()));
                let ResultBody::Stopped(text) = result_body(m.results(), Some(2)) else {
                    panic!("the pane does not read as stopped");
                };
                assert_eq!(text, "Stopped. The write may or may not have been saved.");
            });
        }
    }
}

/// The tab leaves before it hears that the confirmed write began, so the answer to the question
/// is all it knows.
#[gpui_kit::test]
fn a_confirmed_write_cut_before_it_was_heard_of_is_recorded_as_unknown(cx: &mut TestAppContext) {
    init_tokio(cx);
    for (all, close) in [(false, false), (true, false), (false, true)] {
        let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
        let (m, path) = logged_on(cx, spec(&fx, "lite"), dir.path());
        m.update(cx, |m, cx| m.run("DELETE FROM t".into(), cx));
        wait_real(cx, "the question", |cx| {
            m.read_with(cx, |m, _| m.confirm().is_some())
        });
        let _closing = m.update(cx, |m, cx| {
            match all {
                true => m.answer_all(cx),
                false => m.answer(true, cx),
            }
            if close {
                return Some(m.close(cx));
            }
            m.run("SELECT 1".into(), cx);
            None
        });
        let delete = |path: &Path| entries(path).into_iter().find(|e| e.sql() != "SELECT 1");
        wait_real(cx, "the delete's entry", |_| delete(&path).is_some());
        assert_eq!(delete(&path).unwrap().outcome(), &failed(CUT_WRITE));
    }
}

/// The tab knows a confirmed write from its answer and records it as it leaves, so the start it
/// never heard of, told while the session closes, adds no second entry.
#[gpui_kit::test]
fn a_confirmed_write_told_again_in_the_drain_is_recorded_once(cx: &mut TestAppContext) {
    init_tokio(cx);
    for replaced in [false, true] {
        let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
        let (m, path) = logged_on(cx, spec(&fx, "lite"), dir.path());
        m.update(cx, |m, cx| m.run("DELETE FROM t".into(), cx));
        wait_real(cx, "the question", |cx| {
            m.read_with(cx, |m, _| m.confirm().is_some())
        });
        m.update(cx, |m, cx| m.answer(true, cx));
        // The app is not pumped, so the delete's start stays queued.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while fx.count("SELECT count(*) FROM t") > 0 {
            assert!(std::time::Instant::now() < deadline, "the delete never ran");
            std::thread::sleep(Duration::from_millis(5));
        }
        let closing = m.update(cx, |m, cx| {
            if replaced {
                m.run("SELECT 1".into(), cx);
            }
            m.close(cx)
        });
        let drained = cx.executor().spawn(closing.wait());
        wait_real(cx, "the session to close", |_| drained.is_ready());
        let mut deletes = entries(&path);
        deletes.retain(|e| e.sql() == "DELETE FROM t");
        assert_eq!(deletes.len(), 1, "replaced {replaced}: {deletes:?}");
        assert_eq!(deletes[0].outcome(), &failed(CUT_WRITE));
    }
}

#[gpui_kit::test]
fn a_write_replaced_at_its_question_is_recorded_as_cancelled(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| m.run("DELETE FROM t".into(), cx));
    wait_real(cx, "the question", |cx| {
        m.read_with(cx, |m, _| m.confirm().is_some())
    });
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "two entries", |_| entries(&path).len() == 2);
    assert_eq!(entries(&path)[1].outcome(), &HistoryOutcome::Cancelled);
}

// A cancelled write can end before its columns are known, so only `Executing` tells it wrote.
#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn a_duckdb_write_cancelled_before_it_started_is_recorded_as_unknown(cx: &mut TestAppContext) {
    let duck = "[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n";
    let (fx, dir) = (fixture("", duck), tempfile::tempdir().unwrap());
    dbento_testkit::duckdb_file(
        &fx.dir.path().join("data/app.duckdb"),
        "CREATE TABLE t(x INT);",
    );
    init_tokio(cx);
    let (m, path) = logged_on(cx, spec(&fx, "duck"), dir.path());
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    let update = "UPDATE t SET x = 0";
    m.update(cx, |m, cx| {
        let run_id = m.run_id();
        for (stmt, sql, writes) in [(1, update, Writes::Yes), (2, "SELECT 2", Writes::No)] {
            m.apply(Event::Executing {
                run_id,
                stmt,
                sql: sql.into(),
                writes,
                can_persist: writes != Writes::No,
            });
            m.apply(Event::StatementDone {
                run_id,
                stmt,
                end: StatementEnd::Failed(ExecuteError::Cancelled),
                elapsed: Duration::ZERO,
            });
        }
        m.flush_history(cx);
    });
    wait_real(cx, "three entries", |_| entries(&path).len() == 3);
    let e = entries(&path);
    let unsure = ExecuteError::cancelled_write(Engine::Duckdb, update).unwrap();
    assert_eq!((e[1].sql(), e[1].outcome()), (update, &failed(&unsure)));
    assert_eq!(
        (e[0].sql(), e[0].outcome()),
        ("SELECT 2", &HistoryOutcome::Cancelled)
    );
}

/// The procedure's first row is committed when the cancel lands, so "cancelled" would be wrong.
#[gpui_kit::test]
fn a_cancelled_postgres_call_is_recorded_as_unknown(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _ws, spec) = rt.block_on(support::pg_spec(""));
    // One connection for every poll below, which come milliseconds apart.
    let admin = rt.block_on(db.admin());
    rt.block_on(async {
        let setup = "CREATE TABLE t(x int); \
                     CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ \
                     BEGIN INSERT INTO t VALUES (1); COMMIT; PERFORM pg_sleep(30); END $$";
        admin.batch_execute(setup).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let (m, path) = logged_on(cx, spec, dir.path());
    m.update(cx, |m, cx| m.run("CALL p()".into(), cx));
    let saved = || {
        let row = rt.block_on(admin.query_one("SELECT count(*) FROM t", &[]));
        row.unwrap().get::<_, i64>(0)
    };
    wait_real(cx, "the first commit", |_| saved() == 1);
    m.update(cx, |m, _| m.cancel());
    the_entry_after_a_cancel(cx, &m, &path);
    let unsure = ExecuteError::cancelled_write(Engine::Postgres, "CALL p()").unwrap();
    let e = entries(&path);
    assert_eq!((e[0].sql(), e[0].outcome()), ("CALL p()", &failed(&unsure)));
    assert_eq!(saved(), 1, "the first commit stands");
}

/// Waits for the one entry of a cancelled run. The failure tells a cancel that was never fired
/// from one that was fired and lost.
fn the_entry_after_a_cancel(cx: &mut TestAppContext, m: &Entity<TabModel>, path: &Path) {
    let ended = |_: &mut TestAppContext| entries(path).len() == 1;
    wait_real_or(cx, ended, |cx| {
        let fired = m.read_with(cx, |m, _| m.cancels_fired());
        format!("the entry, with {fired} cancels fired")
    });
}

/// The session connects and runs its statement on tokio's threads, so a Stop can come before the
/// tab has heard that it connected. It must still reach the running statement.
#[gpui_kit::test]
fn a_stop_before_the_tab_heard_of_the_connection_ends_the_statement(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _ws, spec) = rt.block_on(support::pg_spec(""));
    let admin = rt.block_on(db.admin());
    rt.block_on(async {
        let setup = "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ \
                     BEGIN COMMIT; PERFORM pg_sleep(30); END $$";
        admin.batch_execute(setup).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let (m, path) = logged_on(cx, spec, dir.path());
    m.update(cx, |m, cx| m.run("CALL p()".into(), cx));
    // Nothing here lets the tab read its events until the Stop.
    let asleep = async {
        let probe = "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event = 'PgSleep'";
        while admin.query_one(probe, &[]).await.unwrap().get::<_, i64>(0) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let asleep = rt.block_on(async { tokio::time::timeout(Duration::from_secs(10), asleep).await });
    assert!(asleep.is_ok(), "the procedure never slept");
    m.update(cx, |m, _| {
        assert_eq!(m.read_only(), None, "the tab already heard of the session");
        m.cancel();
    });
    the_entry_after_a_cancel(cx, &m, &path);
    let unsure = ExecuteError::cancelled_write(Engine::Postgres, "CALL p()").unwrap();
    let e = entries(&path);
    assert_eq!((e[0].sql(), e[0].outcome()), ("CALL p()", &failed(&unsure)));
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
}

/// The app's tokio runtime. A test enters it before it makes a database, whose drop needs it.
fn runtime(cx: &mut TestAppContext) -> tokio::runtime::Handle {
    init_tokio(cx);
    cx.update(|cx| dbento_app::tokio_bridge::handle(cx))
}

/// A Postgres tab whose first run sleeps for 30 s on the server while the tab has heard nothing.
struct Unheard {
    rt: tokio::runtime::Handle,
    admin: dbento_testkit::PgClient,
    m: Entity<TabModel>,
    path: PathBuf,
    /// Dropped last, so the database, the workspace and the history file outlive the tab.
    _keep: (dbento_testkit::PgDb, tempfile::TempDir, tempfile::TempDir),
}

impl Unheard {
    /// Creates `p()`, which commits and then sleeps, and a tab that has run nothing.
    fn idle(cx: &mut TestAppContext, rt: &tokio::runtime::Handle) -> Unheard {
        let (db, ws, spec) = rt.block_on(support::pg_spec(""));
        let admin = rt.block_on(db.admin());
        let setup = "CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ \
                     BEGIN COMMIT; PERFORM pg_sleep(30); END $$";
        rt.block_on(admin.batch_execute(setup)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (m, path) = logged_on(cx, spec, dir.path());
        Unheard {
            rt: rt.clone(),
            admin,
            m,
            path,
            _keep: (db, ws, dir),
        }
    }

    /// `idle`, then runs `p()` until it sleeps.
    fn asleep(cx: &mut TestAppContext, rt: &tokio::runtime::Handle) -> Unheard {
        let tab = Unheard::idle(cx, rt);
        tab.call(cx);
        tab.m.read_with(cx, |m, _| {
            assert_eq!(m.read_only(), None, "the tab already heard of the session");
        });
        tab
    }

    /// Runs `p()` and waits until it sleeps. Nothing here lets the tab read its events.
    fn call(&self, cx: &mut TestAppContext) {
        self.m.update(cx, |m, cx| m.run("CALL p()".into(), cx));
        self.sleepers_reach(1);
    }

    fn sleepers_reach(&self, wanted: i64) {
        let probe = "SELECT count(*) FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event = 'PgSleep'";
        let reached = self.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self
                    .admin
                    .query_one(probe, &[])
                    .await
                    .unwrap()
                    .get::<_, i64>(0)
                    != wanted
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
        });
        assert!(reached.is_ok(), "the server never had {wanted} sleepers");
    }

    /// The tab has heard of a session, which the server then ends without the tab hearing of it.
    fn session_ends_unheard(&self, cx: &mut TestAppContext) {
        self.m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
        wait_real(cx, "the first run", |cx| {
            self.m.read_with(cx, |m, _| !m.running())
        });
        let end = "SELECT pg_terminate_backend(pid, 5000) FROM pg_stat_activity \
                   WHERE datname = current_database() AND pid <> pg_backend_pid()";
        let ended = self.rt.block_on(self.admin.query(end, &[])).unwrap();
        assert_eq!(ended.len(), 1, "the tab had one session");
    }

    fn call_is_in_doubt(&self) {
        let unsure = failed(CUT_WRITE);
        let calls: Vec<_> = entries(&self.path)
            .into_iter()
            .filter(|e| e.sql() == "CALL p()")
            .collect();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].outcome(), &unsure, "the call may have written");
    }
}

/// A run replaced before the tab heard that it connected is stopped all the same, and since its
/// statement had started, the history says that its write is in doubt.
#[gpui_kit::test]
fn a_run_replaced_before_the_tab_heard_of_the_connection_is_stopped(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::asleep(cx, &rt);
    tab.m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the second run", |cx| {
        tab.m.read_with(cx, |m, _| !m.running())
    });
    tab.m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
    wait_real(cx, "both entries", |_| entries(&tab.path).len() == 2);
    let e = entries(&tab.path);
    let ok = |e: &&HistoryEntry| matches!(e.outcome(), HistoryOutcome::Ok { rows: 1, .. });
    assert!(
        e.iter()
            .find(|e| e.sql() == "SELECT 1")
            .is_some_and(|e| ok(&e)),
        "{e:?}"
    );
    tab.call_is_in_doubt();
}

#[gpui_kit::test]
fn a_run_replaced_by_an_explain_before_the_tab_heard_of_the_connection_is_stopped(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::asleep(cx, &rt);
    let request = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
    tab.m
        .update(cx, |m, cx| assert!(m.request_explain(request, 0, cx)));
    wait_real(cx, "the plan", |cx| {
        tab.m.read_with(cx, |m, _| !m.running())
    });
    tab.m.read_with(cx, |m, _| {
        assert_eq!(m.cancels_fired(), 1);
        let end = m.results()[0].store.end();
        assert!(matches!(end, Some(StatementEnd::Planned)), "{end:?}");
    });
    tab.call_is_in_doubt();
}

#[gpui_kit::test]
fn closing_the_tab_before_it_heard_of_the_connection_ends_the_statement(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::asleep(cx, &rt);
    let _closing = tab.m.update(cx, |m, cx| m.close(cx));
    tab.sleepers_reach(0);
    tab.m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
}

/// The write is on the server while its start still waits to be heard, and a closed tab hears no
/// more, so what its session tells while it closes is what the history gets.
#[gpui_kit::test]
fn a_write_unheard_of_as_its_tab_closes_is_recorded_once(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let Unheard { m, path, _keep, .. } = Unheard::asleep(cx, &rt);
    let closing = m.update(cx, |m, cx| m.close(cx));
    drop(m);
    let drained = cx.executor().spawn(closing.wait());
    wait_real(cx, "the session to close", |_| drained.is_ready());
    let e = entries(&path);
    assert_eq!(e.len(), 1, "{e:?}");
    assert_eq!((e[0].sql(), e[0].connection()), ("CALL p()", "pg"));
    let unsure = ExecuteError::cancelled_write(Engine::Postgres, "CALL p()").unwrap();
    let doubts = [failed(&unsure), failed(CUT_WRITE)];
    assert!(doubts.contains(e[0].outcome()), "{:?}", e[0].outcome());
}

/// The tab still holds the ended session's handle, which reaches nothing of the reopened one.
#[gpui_kit::test]
fn a_run_replaced_before_the_tab_heard_of_its_reopened_session_is_stopped(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::idle(cx, &rt);
    tab.session_ends_unheard(cx);
    tab.call(cx);
    tab.m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the second run", |cx| {
        tab.m.read_with(cx, |m, _| !m.running())
    });
    tab.m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
}

/// The Stop waits for `Connected` to fire, and the new run fires in its place. `Connected` must
/// then fire nothing, or it would hit the new run.
#[gpui_kit::test]
fn a_stop_and_a_new_run_before_the_tab_heard_of_the_connection_fire_one_cancel(
    cx: &mut TestAppContext,
) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::asleep(cx, &rt);
    tab.m.update(cx, |m, cx| {
        m.cancel();
        assert_eq!(m.cancels_fired(), 0);
        m.run("SELECT 1".into(), cx);
        assert_eq!(m.cancels_fired(), 1);
    });
    wait_real(cx, "the second run", |cx| {
        tab.m.read_with(cx, |m, _| !m.running())
    });
    tab.m.read_with(cx, |m, _| {
        assert!(m.read_only().is_some(), "the tab heard of the session");
        assert_eq!(m.cancels_fired(), 1);
        let end = m.results()[0].store.end();
        assert!(matches!(end, Some(StatementEnd::Complete(_))), "{end:?}");
    });
}

/// The replacing run lands anywhere from before the connect to after the statement's start, and
/// whichever side of the hand-over it meets, the first run neither holds it up nor cancels it.
#[gpui_kit::test]
fn a_run_replaced_at_any_moment_of_its_connect_lets_the_next_one_run(cx: &mut TestAppContext) {
    let rt = runtime(cx);
    let _enter = rt.enter();
    let tab = Unheard::idle(cx, &rt);
    let ws = Arc::new(Workspace::open(tab._keep.1.path()).unwrap());
    for ms in 0..40 {
        tab.m.update(cx, |m, cx| {
            let _closing = m.reconnect(Arc::clone(&ws), cx);
            m.run("CALL p()".into(), cx);
        });
        std::thread::sleep(Duration::from_millis(ms));
        tab.m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
        wait_real_or(
            cx,
            |cx| tab.m.read_with(cx, |m, _| !m.running()),
            |_| format!("the run that came after {ms} ms"),
        );
        tab.m.read_with(cx, |m, _| {
            let end = m.results()[0].store.end();
            assert!(
                matches!(end, Some(StatementEnd::Complete(_))),
                "{ms}: {end:?}"
            );
        });
    }
    tab.sleepers_reach(0);
}

/// The connect is held until the first run is replaced, so its statement never runs.
#[gpui_kit::test]
fn a_run_replaced_while_its_connect_is_held_never_reaches_the_server(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, ws, mut spec) = rt.block_on(support::pg_spec(""));
    let gate = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let file = ws.path().join("dbento.toml");
    let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
    let held = format!(
        "host = \"127.0.0.1\"\nport = {}\n",
        gate.local_addr().unwrap().port()
    );
    let toml = std::fs::read_to_string(&file).unwrap();
    assert!(toml.contains(&direct), "{toml}");
    std::fs::write(&file, toml.replace(&direct, &held)).unwrap();
    spec.workspace = Arc::new(Workspace::open(ws.path()).unwrap());

    let dir = tempfile::tempdir().unwrap();
    let (m, _path) = logged_on(cx, spec, dir.path());
    m.update(cx, |m, cx| m.run("CREATE TABLE made(x int)".into(), cx));
    let (mut client, _) = rt.block_on(gate.accept()).unwrap();
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    let (host, port) = (db.host().to_owned(), db.port());
    rt.spawn(async move {
        let mut server = tokio::net::TcpStream::connect((host, port)).await.unwrap();
        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    m.read_with(cx, |m, _| {
        assert_eq!(m.cancels_fired(), 0);
        let end = m.results()[0].store.end();
        assert!(matches!(end, Some(StatementEnd::Complete(_))), "{end:?}");
    });
    let made = "SELECT to_regclass('made') IS NOT NULL";
    let admin = rt.block_on(db.admin());
    let row = rt.block_on(admin.query_one(made, &[])).unwrap();
    assert!(!row.get::<_, bool>(0), "the first run reached the server");
}

/// A confirmed write is recorded in doubt as it is replaced; hearing later that it had started
/// adds no second entry, while one that nobody was asked about gets its only entry then.
#[gpui_kit::test]
fn a_replaced_runs_write_heard_of_late_is_recorded_in_doubt_once(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| m.run("DELETE FROM t".into(), cx));
    wait_real(cx, "the question", |cx| {
        m.read_with(cx, |m, _| m.confirm().is_some())
    });
    let old = m.update(cx, |m, cx| {
        m.answer(true, cx);
        let old = m.run_id();
        m.run("SELECT 1".into(), cx);
        old
    });
    wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    let count = |path: &Path| entries(path).len();
    wait_real(cx, "two entries", |_| count(&path) == 2);
    // The runner may have read the new run before the delete began, so it is told here.
    let insert = "INSERT INTO t VALUES (9)";
    m.update(cx, |m, cx| {
        for (stmt, sql, can_persist) in [
            (0, "DELETE FROM t", true),
            (1, insert, true),
            (2, "SELECT 2", false),
        ] {
            m.apply(Event::Executing {
                run_id: old,
                stmt,
                sql: sql.into(),
                writes: if can_persist { Writes::Yes } else { Writes::No },
                can_persist,
            });
        }
        m.flush_history(cx);
    });
    wait_real(cx, "the insert's entry", |_| count(&path) == 3);
    let e = entries(&path);
    assert_eq!((e[0].sql(), e[0].outcome()), (insert, &failed(CUT_WRITE)));
    m.read_with(cx, |m, _| {
        assert_eq!(m.results().len(), 1, "the new run's results are its own");
    });
}

#[gpui_kit::test]
fn a_postgres_commit_of_a_failed_transaction_is_recorded_once_as_failed(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (_db, _ws, spec) = rt.block_on(support::pg_spec(""));
    let dir = tempfile::tempdir().unwrap();
    let (m, path) = logged_on(cx, spec, dir.path());
    // The failure stops its run, so the COMMIT comes in a run of its own, as a user types it.
    for (sql, count) in [("BEGIN; SELECT 1 / 0", 2), ("COMMIT", 3)] {
        m.update(cx, |m, cx| m.run(sql.into(), cx));
        wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
        wait_real(cx, "its entries", |_| entries(&path).len() == count);
    }
    cx.run_until_parked();
    let e = entries(&path);
    assert_eq!(e.len(), 3, "the COMMIT is recorded once");
    let told = "the transaction had already failed, so Postgres rolled it back; none of its \
                changes were saved (25P02)";
    assert_eq!((e[0].sql(), e[0].outcome()), ("COMMIT", &failed(told)));
}

const INSERT: &str = "INSERT INTO t VALUES (1)";
const ENGINES: [Engine; 11] = [
    Engine::Postgres,
    Engine::Sqlite,
    Engine::Duckdb,
    Engine::Mysql,
    Engine::Mssql,
    Engine::Libsql,
    Engine::Surrealdb,
    Engine::Mongodb,
    Engine::Redis,
    Engine::Dynamodb,
    Engine::S3,
];
const CUT: [StopReason; 3] = [StopReason::User, StopReason::NewRun, StopReason::Closed];

fn stopped(reason: StopReason) -> StatementEnd {
    StatementEnd::Stopped { rows: 5, reason }
}

#[test]
fn a_stopped_write_leaves_its_doubt_and_a_read_none() {
    let of = |raw: &StatementEnd, engine, writes: Option<Writes>| {
        let can_persist = writes.is_some_and(|w| w != Writes::No);
        Aftermath::of(raw, Some(engine), writes, can_persist, INSERT)
    };
    let cut = || Aftermath::Unsure(CUT_WRITE.into());
    let cancelled = StatementEnd::Failed(ExecuteError::Cancelled);
    for engine in ENGINES {
        let said = ExecuteError::cancelled_write(engine, INSERT);
        let late = ExecuteError::Timeout.unsure_write(engine, INSERT);
        for writes in [Writes::Yes, Writes::Unknown] {
            let want = said.clone().map_or(Aftermath::NotSaved, Aftermath::Unsure);
            assert_eq!(of(&cancelled, engine, Some(writes)), want, "{engine:?}");
            let timeout = StatementEnd::Failed(ExecuteError::Timeout);
            let want = late.clone().map_or(Aftermath::NotSaved, Aftermath::Unsure);
            assert_eq!(of(&timeout, engine, Some(writes)), want, "{engine:?}");
            for reason in CUT.into_iter().chain([StopReason::Lost]) {
                assert_eq!(of(&stopped(reason), engine, Some(writes)), cut());
            }
            for plain in [
                stopped(StopReason::MemoryBudget),
                StatementEnd::Skipped,
                StatementEnd::Complete(Outcome::complete(1)),
                StatementEnd::Truncated(Outcome::complete(1)),
                // Its own text already tells the doubt.
                StatementEnd::Failed(ExecuteError::WriteUnconfirmed),
            ] {
                assert_eq!(of(&plain, engine, Some(writes)), Aftermath::Plain);
            }
            // Only these are sure to undo the whole statement on a plain error.
            let undone = matches!(engine, Engine::Postgres | Engine::Sqlite | Engine::Duckdb);
            let refused = ExecuteError::database("1", "no such table");
            let kept = refused.unsure_write(engine, INSERT);
            assert_eq!(kept.is_none(), undone, "{engine:?}");
            let want = kept.map_or(Aftermath::Plain, Aftermath::Unsure);
            let refused = StatementEnd::Failed(refused);
            assert_eq!(of(&refused, engine, Some(writes)), want, "{engine:?}");
        }
        for writes in [Some(Writes::No), None] {
            for raw in [
                &cancelled,
                &StatementEnd::Failed(ExecuteError::Timeout),
                &stopped(StopReason::User),
            ] {
                assert_eq!(of(raw, engine, writes), Aftermath::Plain, "{engine:?}");
            }
        }
    }
    let unknown = Aftermath::of(&cancelled, None, Some(Writes::Yes), true, INSERT);
    assert_eq!(unknown, cut(), "an engine nobody knows proves nothing");
}

/// The open transaction undoes the write, so no end of it may claim that it can be saved. Only an
/// engine that surely undoes a cancelled statement lets the tab say that nothing was.
#[test]
fn a_write_that_the_open_transaction_undoes_leaves_no_doubt() {
    let of = |raw: &StatementEnd, engine, sql: &str| {
        Aftermath::of(raw, Some(engine), Some(Writes::Yes), false, sql)
    };
    let failed = StatementEnd::Failed;
    for engine in ENGINES {
        let want = match engine {
            Engine::Postgres | Engine::Sqlite => Aftermath::NotSaved,
            Engine::Duckdb
            | Engine::Mysql
            | Engine::Mssql
            | Engine::Libsql
            | Engine::Surrealdb
            | Engine::Mongodb
            | Engine::Redis
            | Engine::Dynamodb
            | Engine::S3 => Aftermath::Plain,
        };
        for stop in [ExecuteError::Cancelled, ExecuteError::Timeout] {
            assert_eq!(of(&failed(stop), engine, INSERT), want);
        }
        for raw in [
            failed(ExecuteError::unreadable("a VARIANT", false)),
            stopped(StopReason::User),
            stopped(StopReason::Lost),
        ] {
            assert_eq!(of(&raw, engine, INSERT), Aftermath::Plain, "{engine:?}");
        }
    }
    let raised = failed(ExecuteError::database("P0001", "stopped half way"));
    assert_eq!(of(&raised, Engine::Postgres, "CALL p()"), Aftermath::Plain);
}

#[test]
fn stopped_and_failed_ends_map_to_their_outcomes() {
    let outcome = |raw: &StatementEnd, engine, writes| {
        let can_persist = writes != Writes::No;
        let after = Aftermath::of(raw, Some(engine), Some(writes), can_persist, INSERT);
        history_outcome(raw, Some(engine), &after)
    };
    let cancelled = StatementEnd::Failed(ExecuteError::Cancelled);
    for engine in [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Duckdb,
        Engine::Mssql,
    ] {
        let read = |raw: &StatementEnd| outcome(raw, engine, Writes::No);
        let write = |raw: &StatementEnd| outcome(raw, engine, Writes::Yes);
        assert_eq!(read(&StatementEnd::Skipped), HistoryOutcome::Skipped);
        for r in CUT {
            assert_eq!(read(&stopped(r)), HistoryOutcome::Cancelled);
            assert_eq!(write(&stopped(r)), failed(CUT_WRITE), "{engine:?} {r:?}");
        }
        assert_eq!(read(&cancelled), HistoryOutcome::Cancelled);
        let want = ExecuteError::cancelled_write(engine, INSERT)
            .map_or(HistoryOutcome::Cancelled, |text| failed(&text));
        assert_eq!(write(&cancelled), want, "{engine:?}");
        assert_eq!(read(&stopped(StopReason::Lost)), failed("session stopped"));
        assert_eq!(
            write(&stopped(StopReason::Lost)),
            failed(&format!("session stopped; {CUT_WRITE}"))
        );
        for any in [Writes::No, Writes::Yes] {
            assert_eq!(
                outcome(&stopped(StopReason::MemoryBudget), engine, any),
                HistoryOutcome::Ok {
                    rows: 5,
                    truncated: true,
                    rows_affected: None
                }
            );
        }
        let timeout = StatementEnd::Failed(ExecuteError::Timeout);
        let plain = ExecuteError::Timeout.message_for(engine);
        assert_eq!(read(&timeout), failed(&plain));
        let unsure = ExecuteError::Timeout.unsure_write(engine, INSERT);
        // A write the engine surely undid says so, as the tab's failure panel does.
        let undone = || format!("{plain}; nothing it changed was saved");
        assert_eq!(write(&timeout), failed(&unsure.unwrap_or_else(undone)));
    }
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

/// The write ran to its end, so the history counts what it returned and not what the tab kept.
#[test]
fn a_write_whose_rows_were_dropped_is_recorded_whole() {
    let mut shown = Outcome::complete(2_048);
    shown.truncated = true;
    let end = StatementEnd::Truncated(shown);
    let recorded = |returned| {
        let block = DroppedIn::Alone;
        history_outcome(
            &end,
            Some(Engine::Postgres),
            &Aftermath::Dropped { returned, block },
        )
    };
    let ok = |rows, truncated| HistoryOutcome::Ok {
        rows,
        truncated,
        rows_affected: None,
    };
    assert_eq!(recorded(Some(5_000)), ok(5_000, false));
    assert_eq!(recorded(None), ok(2_048, true));
}

/// The write was recorded as cancelled when it was cut; only its settle shows that the open
/// transaction may hold it, so that is one more entry.
#[gpui_kit::test]
fn a_write_held_by_its_open_transaction_is_recorded_so(cx: &mut TestAppContext) {
    let (fx, dir) = (fixture(T, ""), tempfile::tempdir().unwrap());
    let (m, path) = logged(cx, &fx, dir.path());
    m.update(cx, |m, cx| {
        let (run_id, stmt) = (m.run_id(), 0);
        m.apply(Event::Executing {
            run_id,
            stmt,
            sql: "INSERT INTO t VALUES (4) RETURNING x".into(),
            writes: Writes::Yes,
            can_persist: false,
        });
        let (reason, news) = (StopReason::User, StopNews::Held);
        m.apply(Event::StatementDone {
            run_id,
            stmt,
            end: StatementEnd::Stopped { rows: 1, reason },
            elapsed: Duration::ZERO,
        });
        m.apply(Event::AfterStop { run_id, stmt, news });
        cx.notify();
    });
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "three entries", |_| entries(&path).len() == 3);
    let message = format!("after the statement: {HELD_WRITE}");
    assert_eq!(
        entries(&path)[1].outcome(),
        &HistoryOutcome::Failed { message }
    );
}
