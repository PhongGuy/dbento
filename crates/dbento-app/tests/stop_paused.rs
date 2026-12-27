//! Cancel on a paused write in the tab: it ends with what the database did, and inside a block
//! it leaves the block's earlier work alone.
use crate::support::{self, Fx, fixture, init_tokio, spec, wait_real};
use dbento_app::runner::{Event, RunnerTuning, StatementEnd, StopNews, StopReason};
use dbento_app::tab_model::{Aftermath, CUT_WRITE, DroppedIn, StopStage, TabModel};
use dbento_app::txn::{TXN_UNDONE, TxnOutcome};
use dbento_core::{
    CellRef, Engine, ExecuteError, ExplainMode, Outcome, TransactionMode, TxnState, explain_request,
};
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use std::time::{Duration, Instant};

const T: &str = "CREATE TABLE t(x);";

/// A write of `rows` rows whose RETURNING pauses in the tab.
fn write(rows: i64) -> String {
    format!(
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < {rows}) \
         INSERT INTO t SELECT x FROM r RETURNING x"
    )
}

/// A tab without a row cap whose run of `sql` has paused.
fn paused(cx: &mut TestAppContext, fx: &Fx, sql: String) -> Entity<TabModel> {
    paused_with(cx, fx, sql, RunnerTuning::default())
}

/// A tab whose own clock runs out at once, before its runner can tell it so.
fn impatient() -> RunnerTuning {
    RunnerTuning {
        stop_reads: Duration::ZERO,
        ..RunnerTuning::default()
    }
}

/// The runner's word that the stopped `stmt` takes long, after which a further Stop counts.
fn overdue(m: &mut TabModel, stmt: usize, open: bool) {
    let news = StopNews::Overdue { open };
    m.apply(Event::AfterStop {
        run_id: m.run_id(),
        stmt,
        news,
    });
}

fn paused_with(
    cx: &mut TestAppContext,
    fx: &Fx,
    sql: String,
    tuning: RunnerTuning,
) -> Entity<TabModel> {
    init_tokio(cx);
    let m = cx.new(|_| TabModel::with_tuning(spec(fx, "lite"), tuning));
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        m.run(sql, cx);
    });
    wait_real(cx, "the pause", |cx| {
        m.read_with(cx, |m, _| m.paused().is_some())
    });
    m
}

fn ended(cx: &mut TestAppContext, m: &Entity<TabModel>) {
    wait_real(cx, "the run's end", |cx| {
        m.read_with(cx, |m, _| m.paused().is_none() && !m.running())
    });
}

/// Whether the last result reads as done, or as the user's stop.
fn shown_done(cx: &mut TestAppContext, m: &Entity<TabModel>) -> bool {
    m.read_with(cx, |m, _| {
        let end = m.results().last().unwrap().store.end();
        // The Stop drops the later rows of a write that still ran to its end.
        let done = matches!(end, Some(StatementEnd::Complete(_)))
            || matches!(end, Some(StatementEnd::Truncated(o)) if o.truncated_by.is_none());
        let stopped = matches!(
            end,
            Some(StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            })
        );
        assert!(done || stopped, "{end:?}");
        done
    })
}

#[gpui_kit::test]
fn cancel_on_a_paused_write_fires_and_shows_what_was_saved(cx: &mut TestAppContext) {
    for rows in [5_000, 200_000] {
        let fx = fixture(T, "");
        let m = paused(cx, &fx, write(rows));
        m.update(cx, |m, _| m.cancel());
        m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
        ended(cx, &m);
        let saved = fx.count("SELECT count(*) FROM t");
        assert_eq!(shown_done(cx, &m), saved == rows, "saved {saved} of {rows}");
    }
}

#[gpui_kit::test]
fn cancel_on_a_paused_write_in_a_block_keeps_the_block(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(5_000));
    let m = paused(cx, &fx, sql);
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    ended(cx, &m);
    assert!(shown_done(cx, &m), "the write ran to its end");
    m.read_with(cx, |m, _| {
        assert_eq!(m.txn().report().state, TxnState::Open);
    });
    let done = m.update(cx, |m, cx| m.end_txn(true, cx)).unwrap();
    wait_real(cx, "the commit", |_| !done.is_empty());
    assert_eq!(done.try_recv().unwrap(), TxnOutcome::Ended);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5_001);
}

/// A double click must not cost the block's earlier work.
#[gpui_kit::test]
fn an_early_second_cancel_on_a_paused_write_in_a_block_is_ignored(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused(cx, &fx, sql);
    m.update(cx, |m, _| {
        m.cancel();
        assert_eq!(m.stop_stage(2), Some(StopStage::Discarding));
        m.cancel();
    });
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    ended(cx, &m);
    assert!(shown_done(cx, &m), "the write ran to its end");
    m.read_with(cx, |m, _| {
        assert!(m.txn().open(), "the block is kept");
        assert_eq!(m.stop_stage(2), None);
        let kept = Aftermath::Dropped {
            returned: Some(200_000),
            block: DroppedIn::Block,
        };
        assert_eq!(m.results().last().unwrap().after, kept);
    });
}

#[gpui_kit::test]
fn a_second_cancel_on_a_paused_write_in_a_block_fires(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused_with(cx, &fx, sql, impatient());
    m.update(cx, |m, _| {
        m.cancel();
        m.cancel();
        assert_eq!(m.cancels_fired(), 0, "the user was not told yet");
        overdue(m, 2, true);
        m.cancel();
    });
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
    ended(cx, &m);
    assert!(!shown_done(cx, &m), "the cancel cut it");
    m.read_with(cx, |m, _| {
        assert_eq!(m.notice(), Some(TXN_UNDONE));
        assert!(!m.txn().open(), "SQLite undid the block");
    });
}

/// Behind a Commit the runner reads a Stop only once the rows stop coming, so while they come they
/// are kept and none may be called dropped.
#[gpui_kit::test]
fn a_stop_behind_a_commit_never_says_that_rows_are_discarded(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = paused(cx, &fx, format!("BEGIN; {}", write(5_000)));
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.cancel();
        assert_eq!(m.stop_stage(1), Some(StopStage::Waiting));
        done
    });
    wait_real(cx, "the commit's answer", |_| !done.is_empty());
}

#[gpui_kit::test]
fn cancel_while_a_roll_back_waits_on_a_paused_write_ends_the_block(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused(cx, &fx, sql);
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(false, cx).unwrap();
        m.cancel();
        done
    });
    wait_real(cx, "the rollback's answer", |_| !done.is_empty());
    assert_eq!(done.try_recv().unwrap(), TxnOutcome::Ended);
    ended(cx, &m);
    m.read_with(cx, |m, _| assert_ne!(m.notice(), Some(TXN_UNDONE)));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

/// libSQL never says whether a block is open, so the first Stop treats one as open.
#[gpui_kit::test]
fn the_first_stop_finishes_a_paused_libsql_write_and_the_second_cancels(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let server = rt.block_on(dbento_testkit::libsql_server());
    let (_dir, spec) = support::libsql_spec(&server);
    for (table, stops) in [("stop_once", 1), ("stop_twice", 2)] {
        let create = format!("CREATE TABLE {table}(x)");
        rt.block_on(server.run(&[&create]));
        let m = cx.new(|_| TabModel::new(spec.clone()));
        let into = |sql: String| sql.replace("INTO t ", &format!("INTO {table} "));
        let sql = into(format!(
            "BEGIN; INSERT INTO t VALUES (0); {}",
            write(20_000)
        ));
        m.update(cx, |m, cx| {
            m.set_max_rows(None);
            m.run(sql, cx);
        });
        wait_real(cx, "the pause", |cx| {
            m.read_with(cx, |m, _| m.paused().is_some())
        });
        m.update(cx, |m, _| {
            m.cancel();
            assert_eq!(m.cancels_fired(), 0, "the block may hold earlier work");
            if stops == 2 {
                overdue(m, 2, false);
                m.cancel();
                assert_eq!(m.cancels_fired(), 1, "the user insists");
            }
        });
        ended(cx, &m);
        if stops == 2 {
            continue;
        }
        assert!(shown_done(cx, &m), "the write ran to its end");
        m.update(cx, |m, cx| {
            m.run(format!("SELECT CAST(count(*) AS TEXT) FROM {table}"), cx)
        });
        ended(cx, &m);
        m.read_with(cx, |m, _| {
            assert_eq!(
                m.results()[0].store.cell(0, 0),
                Some(CellRef::Text("20001")),
                "the block kept both writes"
            );
        });
    }
}

/// Runs `first; second` in Manual mode, whose first write is cut at the row cap and whose second
/// pauses, then stops once and commits. The first one's work must outlive the Stop.
fn stop_after_a_capped_write(
    cx: &mut TestAppContext,
    spec: dbento_app::runner::RunnerSpec,
    sql: String,
) {
    let m = cx.new(|_| TabModel::new(spec));
    m.update(cx, |m, cx| {
        m.set_max_rows(Some(3_000));
        assert!(
            m.set_txn_mode(TransactionMode::Manual, cx),
            "the mode is free"
        );
        m.run(sql, cx);
    });
    wait_real(cx, "the pause", |cx| {
        m.read_with(cx, |m, _| m.paused() == Some(1))
    });
    m.read_with(cx, |m, _| {
        let first = m.results()[0].store.end();
        assert!(
            matches!(first, Some(StatementEnd::Truncated(_))),
            "{first:?}"
        );
    });
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| {
        assert_eq!(m.cancels_fired(), 0, "the block holds the first write");
        let report = m.txn().report();
        assert_eq!(
            (report.state, report.statements),
            (TxnState::Open, 1),
            "told before the pause"
        );
    });
    ended(cx, &m);
    assert!(shown_done(cx, &m), "the second write ran to its end");
    let done = m.update(cx, |m, cx| m.end_txn(true, cx)).unwrap();
    wait_real(cx, "the commit", |_| !done.is_empty());
    assert_eq!(done.try_recv().unwrap(), TxnOutcome::Ended, "committed");
}

#[gpui_kit::test]
fn cancel_on_a_paused_write_keeps_a_capped_write_before_it(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    init_tokio(cx);
    let sql = format!("{}; {}", write(4_000), write(2_500));
    stop_after_a_capped_write(cx, spec(&fx, "lite"), sql);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 6_500);
}

#[gpui_kit::test]
fn cancel_on_a_paused_postgres_write_keeps_a_capped_write_before_it(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (db, _dir, spec) = rt.block_on(support::pg_spec(""));
    rt.block_on(async {
        let admin = db.admin().await;
        admin.batch_execute("CREATE TABLE t(x int)").await.unwrap();
    });
    let write = |rows| format!("INSERT INTO t SELECT generate_series(1, {rows}) RETURNING x");
    stop_after_a_capped_write(cx, spec, format!("{}; {}", write(4_000), write(2_500)));
    let saved = rt.block_on(db.scalar("SELECT count(*) FROM t"));
    assert_eq!(saved.as_deref(), Some("6500"));
}

/// While a Commit waits and rows keep coming the runner reads no Stop, so the cancel ends the write.
#[gpui_kit::test]
fn cancel_while_a_commit_waits_on_a_paused_write_fires_and_fails_the_commit(
    cx: &mut TestAppContext,
) {
    let fx = fixture(T, "");
    let sql = format!("BEGIN; INSERT INTO t VALUES (0); {}", write(200_000));
    let m = paused(cx, &fx, sql);
    let done = m.update(cx, |m, cx| {
        let done = m.end_txn(true, cx).unwrap();
        m.cancel();
        done
    });
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 1));
    wait_real(cx, "the commit's answer", |_| !done.is_empty());
    assert_eq!(
        done.try_recv().unwrap(),
        TxnOutcome::Failed(TXN_UNDONE.into())
    );
    ended(cx, &m);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[gpui_kit::test]
fn cancel_on_a_paused_read_still_fires_nothing(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = paused(cx, &fx, support::MANY.into());
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    ended(cx, &m);
    assert!(!shown_done(cx, &m));
}

#[gpui_kit::test]
fn a_paused_write_cut_by_a_disconnect_may_have_been_saved(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    let m = paused(cx, &fx, write(5_000));
    m.update(cx, |m, cx| {
        drop(m.disconnect(cx));
        assert_eq!(
            m.results()[0].after,
            Aftermath::Unsure(CUT_WRITE.to_owned())
        );
    });
}

/// How the injected run below goes: whether the user stops it, and how its first statement ends.
fn first_ends(m: &mut TabModel, stop: bool, end: StatementEnd) -> Option<String> {
    let run_id = m.run_id();
    if stop {
        m.cancel();
    }
    m.apply(Event::StatementDone {
        run_id,
        stmt: 0,
        end,
        elapsed: Duration::ZERO,
    });
    m.apply(Event::RunDone { run_id });
    m.notice().map(str::to_owned)
}

fn complete() -> StatementEnd {
    StatementEnd::Complete(Outcome::complete(0))
}

const SKIPPED: &str = "stopped after statement 1; later statements did not run";

/// A Stop that lands as a statement finishes ends the script there. The events are applied in the
/// update that starts the run, so the real runner's own never interleave.
#[gpui_kit::test]
fn a_stop_that_let_its_statement_finish_says_the_rest_did_not_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    let two = "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)";
    let failed = StatementEnd::Failed(ExecuteError::Timeout);
    let truncated = StatementEnd::Truncated(Outcome::complete(3));
    for (sql, stop, end, want) in [
        (two, true, complete(), Some(SKIPPED)),
        (two, true, truncated, Some(SKIPPED)),
        ("SELECT 1; -- the end", true, complete(), None),
        (two, false, complete(), None),
        (two, true, failed, None),
        (two, true, StatementEnd::Skipped, None),
    ] {
        let label = format!("{sql} {stop} {end:?}");
        let notice = m.update(cx, |m, cx| {
            m.run(sql.into(), cx);
            assert_eq!(m.notice(), None, "{label}: a new run starts without one");
            first_ends(m, stop, end)
        });
        assert_eq!(notice.as_deref(), want, "{label}");
    }
}

#[gpui_kit::test]
fn a_stopped_explain_says_nothing_of_later_statements(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    let request = explain_request(Engine::Sqlite, "SELECT x FROM t", ExplainMode::Plan).unwrap();
    let notice = m.update(cx, |m, cx| {
        assert!(m.request_explain(request, 0, cx));
        first_ends(m, true, complete())
    });
    assert_eq!(notice, None);
}

/// SurrealDB sends a unit whole and SQL Server a batch, so their later statements may have run.
#[gpui_kit::test]
fn a_stopped_script_sent_whole_claims_nothing_of_later_statements(cx: &mut TestAppContext) {
    let more = "[connections.sr]\nengine = \"surrealdb\"\nhost = \"127.0.0.1\"\nport = 9\n\
                namespace = \"app\"\ndatabase = \"main\"\n\
                [connections.ms]\nengine = \"mssql\"\nhost = \"127.0.0.1\"\nport = 9\n\
                user = \"u\"\ndatabase = \"d\"\n";
    let fx = fixture(T, more);
    init_tokio(cx);
    for (name, sql) in [
        ("sr", "CREATE a:1; CREATE a:2;"),
        ("ms", "SELECT 1\nGO\nSELECT 2\n"),
    ] {
        let m = cx.new(|_| TabModel::new(spec(&fx, name)));
        let notice = m.update(cx, |m, cx| {
            m.run(sql.into(), cx);
            first_ends(m, true, complete())
        });
        assert_eq!(notice, None, "{name}");
    }
}

/// The tab hears nothing until this test lets it, so it holds no cancel handle yet and Stop only
/// queues: the statement under way finishes and the runner ends the script after it. Once the tab
/// hears of the connection it fires the cancel, so the write must have ended by then.
#[gpui_kit::test]
fn a_real_stop_that_lets_a_write_finish_says_the_rest_did_not_run(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    let path = fx.dir.path().join("data/held.db");
    let held = rusqlite::Connection::open(&path).unwrap();
    // The second write waits here for up to SQLite's lock wait, so the third cannot come first.
    held.execute_batch("CREATE TABLE h(x); BEGIN IMMEDIATE")
        .unwrap();
    let sql = format!(
        "ATTACH '{}' AS side; INSERT INTO t VALUES (1); INSERT INTO side.h VALUES (2); \
         INSERT INTO t VALUES (3)",
        path.display()
    );
    m.update(cx, |m, cx| m.run(sql, cx));
    let deadline = Instant::now() + Duration::from_secs(10);
    while fx.count("SELECT count(*) FROM t") == 0 {
        assert!(Instant::now() < deadline, "the first write never landed");
        std::thread::sleep(Duration::from_millis(2));
    }
    // Long enough for the second write to reach the lock, so the Stop finds it under way.
    std::thread::sleep(Duration::from_millis(300));
    m.update(cx, |m, _| m.cancel());
    m.read_with(cx, |m, _| assert_eq!(m.cancels_fired(), 0));
    held.execute_batch("ROLLBACK").unwrap();
    let landed = || {
        let rows = held.query_row("SELECT count(*) FROM h", [], |r| r.get::<_, i64>(0));
        rows.is_ok_and(|n| n > 0)
    };
    // It never lands if the Stop was read before it, which only a stalled runner does.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !landed() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    ended(cx, &m);
    // The Stop is read before the second write or after it; the third never runs.
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1, "the third never ran");
    let second: i64 = held
        .query_row("SELECT count(*) FROM h", [], |r| r.get(0))
        .unwrap();
    let ran = 2 + second;
    m.read_with(cx, |m, _| {
        assert_eq!(m.results().len() as i64, ran, "each one shown ran");
        assert_eq!(
            m.notice(),
            Some(format!("stopped after statement {ran}; later statements did not run").as_str())
        );
    });
}

#[gpui_kit::test]
fn a_run_tells_of_statements_only_the_server_counted(cx: &mut TestAppContext) {
    let fx = fixture(T, "");
    init_tokio(cx);
    let m = cx.new(|_| TabModel::new(spec(&fx, "lite")));
    m.update(cx, |m, cx| {
        m.run("SELECT 1".into(), cx);
        let run_id = m.run_id();
        let unasked = |run_id, note: &str| Event::Unasked {
            run_id,
            note: note.into(),
        };
        m.apply(unasked(run_id, "2 more"));
        // A late one from another run is not this run's news.
        m.apply(unasked(run_id + 1, "stale"));
        m.apply(Event::StatementDone {
            run_id,
            stmt: 0,
            end: StatementEnd::Failed(ExecuteError::SessionClosed),
            elapsed: Duration::ZERO,
        });
        assert_eq!(m.notice(), Some("2 more"));
    });
}
