//! The runner's Explain: asks only where ANALYZE could write, and is read in every wait.
use crate::support::{
    MANY, fixture, here, my_spec, next_event, pg_spec, run_cmd, spec, until_event,
};
use std::time::Duration;

use dbento_app::runner::{Command, Event, RunnerTuning, StatementEnd, spawn_on, spawn_tuned};
use dbento_core::{Engine, ExecuteError, ExplainMode, Unguarded, WriteQuestion, explain_request};

fn explain(run_id: u64, engine: Engine, sql: &str, mode: ExplainMode) -> Command {
    Command::Explain {
        run_id,
        request: explain_request(engine, sql, mode).unwrap(),
        confirm_writes: false,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sqlite_explain_plans_without_asking_or_running() {
    let fx = fixture("CREATE TABLE t(x); INSERT INTO t VALUES (1);", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(explain(
        1,
        Engine::Sqlite,
        "DELETE FROM t WHERE x > 0",
        ExplainMode::Analyze,
    ));
    assert!(matches!(next_event(&ev).await, Event::Connected { .. }));
    assert!(matches!(next_event(&ev).await,
        Event::Executing { run_id: 1, stmt: 0, sql, .. } if sql == "EXPLAIN QUERY PLAN DELETE FROM t WHERE x > 0"));
    match next_event(&ev).await {
        Event::Planned {
            run_id: 1,
            result: Ok(out),
            ..
        } => assert!(out.raw.contains("SCAN t"), "{}", out.raw),
        other @ (Event::Connected { .. }
        | Event::ConnectFailed { .. }
        | Event::Executing { .. }
        | Event::StatementStarted { .. }
        | Event::NeedsConfirm { .. }
        | Event::Planned { .. }
        | Event::Batch { .. }
        | Event::Paused { .. }
        | Event::ParkedAtCap { .. }
        | Event::ParkExpired { .. }
        | Event::ParkReleased { .. }
        | Event::StatementDone { .. }
        | Event::RunDone { .. }
        | Event::Stopped { .. }
        | Event::SettingsChanged { .. }
        | Event::PrintedOtherwise { .. }
        | Event::PrintsSteadily { .. }
        | Event::SettingsLost { .. }
        | Event::Unasked { .. }
        | Event::Disconnected { .. }
        | Event::Target { .. }
        | Event::Settling { .. }
        | Event::Transaction { .. }
        | Event::TransactionLost { .. }
        | Event::TransactionEnded { .. }
        | Event::AfterStop { .. }
        | Event::TransactionFailed { .. }
        | Event::SettleFailed { .. }
        | Event::ExportProgress { .. }
        | Event::ExportDone { .. }
        | Event::CountProgress { .. }
        | Event::CountDone { .. }) => panic!("{other:?}"),
    }
    assert!(matches!(
        next_event(&ev).await,
        Event::RunDone { run_id: 1 }
    ));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writing_analyze_on_a_writable_postgres_session_asks_first() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(explain(
        1,
        Engine::Postgres,
        "  DELETE FROM t\n",
        ExplainMode::Analyze,
    ));
    assert!(matches!(
        next_event(&ev).await,
        Event::Connected {
            read_only: false,
            ..
        }
    ));
    match next_event(&ev).await {
        Event::NeedsConfirm {
            run_id: 1,
            stmt: 0,
            kinds,
            analyze: true,
            sql,
            ..
        } => {
            assert_eq!(kinds, [Unguarded::DeleteWithoutWhere]);
            assert_eq!(sql, "DELETE FROM t");
        }
        other @ (Event::Connected { .. }
        | Event::ConnectFailed { .. }
        | Event::Executing { .. }
        | Event::StatementStarted { .. }
        | Event::NeedsConfirm { .. }
        | Event::Planned { .. }
        | Event::Batch { .. }
        | Event::Paused { .. }
        | Event::ParkedAtCap { .. }
        | Event::ParkExpired { .. }
        | Event::ParkReleased { .. }
        | Event::StatementDone { .. }
        | Event::RunDone { .. }
        | Event::Stopped { .. }
        | Event::SettingsChanged { .. }
        | Event::PrintedOtherwise { .. }
        | Event::PrintsSteadily { .. }
        | Event::SettingsLost { .. }
        | Event::Unasked { .. }
        | Event::Disconnected { .. }
        | Event::Target { .. }
        | Event::Settling { .. }
        | Event::Transaction { .. }
        | Event::TransactionLost { .. }
        | Event::TransactionEnded { .. }
        | Event::AfterStop { .. }
        | Event::TransactionFailed { .. }
        | Event::SettleFailed { .. }
        | Event::ExportProgress { .. }
        | Event::ExportDone { .. }
        | Event::CountProgress { .. }
        | Event::CountDone { .. }) => panic!("{other:?}"),
    }
    r.send(Command::Skip { run_id: 1, stmt: 0 });
    assert!(matches!(
        next_event(&ev).await,
        Event::StatementDone {
            run_id: 1,
            end: StatementEnd::Skipped,
            ..
        }
    ));
    assert!(matches!(
        next_event(&ev).await,
        Event::RunDone { run_id: 1 }
    ));
    r.send(explain(
        2,
        Engine::Postgres,
        "DELETE FROM t",
        ExplainMode::Analyze,
    ));
    assert!(matches!(
        next_event(&ev).await,
        Event::NeedsConfirm {
            run_id: 2,
            analyze: true,
            ..
        }
    ));
    r.send(Command::Confirm { run_id: 2, stmt: 0 });
    assert!(matches!(
        next_event(&ev).await,
        Event::Executing { run_id: 2, .. }
    ));
    match next_event(&ev).await {
        Event::Planned {
            run_id: 2,
            result: Ok(out),
            ..
        } => assert!(out.plan.unwrap().analyzed),
        other @ (Event::Connected { .. }
        | Event::ConnectFailed { .. }
        | Event::Executing { .. }
        | Event::StatementStarted { .. }
        | Event::NeedsConfirm { .. }
        | Event::Planned { .. }
        | Event::Batch { .. }
        | Event::Paused { .. }
        | Event::ParkedAtCap { .. }
        | Event::ParkExpired { .. }
        | Event::ParkReleased { .. }
        | Event::StatementDone { .. }
        | Event::RunDone { .. }
        | Event::Stopped { .. }
        | Event::SettingsChanged { .. }
        | Event::PrintedOtherwise { .. }
        | Event::PrintsSteadily { .. }
        | Event::SettingsLost { .. }
        | Event::Unasked { .. }
        | Event::Disconnected { .. }
        | Event::Target { .. }
        | Event::Settling { .. }
        | Event::Transaction { .. }
        | Event::TransactionLost { .. }
        | Event::TransactionEnded { .. }
        | Event::AfterStop { .. }
        | Event::TransactionFailed { .. }
        | Event::SettleFailed { .. }
        | Event::ExportProgress { .. }
        | Event::ExportDone { .. }
        | Event::CountProgress { .. }
        | Event::CountDone { .. }) => panic!("{other:?}"),
    }
    assert!(matches!(
        next_event(&ev).await,
        Event::RunDone { run_id: 2 }
    ));
    assert_eq!(
        db.scalar("SELECT count(*)::text FROM t").await.as_deref(),
        Some("1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_explains_reads_and_read_only_sessions_never_ask() {
    let (db, _dir, spec) = pg_spec("read_only = true").await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(explain(
        1,
        Engine::Postgres,
        "DELETE FROM t",
        ExplainMode::Analyze,
    ));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
    assert!(
        !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                result: Err(ExecuteError::ReadOnlyViolation { .. }),
                ..
            }
        )),
        "{seen:?}"
    );
    for (id, sql, mode) in [
        (2, "DELETE FROM t", ExplainMode::Plan),
        (3, "SELECT * FROM t", ExplainMode::Analyze),
    ] {
        r.send(explain(id, Engine::Postgres, sql, mode));
        let (seen, _) = until_event(
            &ev,
            |e| matches!(e, Event::RunDone { run_id } if *run_id == id),
        )
        .await;
        assert!(
            !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|e| matches!(e, Event::Planned { result: Ok(_), .. })),
            "{seen:?}"
        );
    }
    assert_eq!(
        db.scalar("SELECT count(*)::text FROM t").await.as_deref(),
        Some("1")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explain_is_read_while_a_result_is_parked_or_a_question_is_open() {
    let fx = fixture("CREATE TABLE t(x); INSERT INTO t VALUES (1);", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(10)));
    until_event(&ev, |e| matches!(e, Event::ParkedAtCap { run_id: 1, .. })).await;
    r.send(explain(
        2,
        Engine::Sqlite,
        "SELECT * FROM t",
        ExplainMode::Plan,
    ));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                run_id: 2,
                result: Ok(_),
                ..
            }
        )),
        "{seen:?}"
    );
    r.send(run_cmd(3, "UPDATE t SET x = 0", None));
    until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 3, .. })).await;
    r.send(explain(
        4,
        Engine::Sqlite,
        "SELECT * FROM t",
        ExplainMode::Plan,
    ));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 4 })).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                run_id: 4,
                result: Ok(_),
                ..
            }
        )),
        "{seen:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE x = 0"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_analyzes_a_read_unasked_and_only_plans_a_write() {
    for (label, db) in dbento_testkit::my_matrix().await {
        db.scalar("CREATE TABLE t (x INT)").await;
        let maria = db.flavor() == dbento_testkit::MyFlavor::Mariadb;
        let (_dir, spec) = my_spec(&db, "");
        let r = spawn_on(&here(), spec);
        let ev = r.events();
        r.send(explain(
            1,
            Engine::Mysql,
            "SELECT x FROM t",
            ExplainMode::Analyze,
        ));
        let want = if maria {
            "ANALYZE FORMAT=JSON SELECT x FROM t"
        } else {
            "EXPLAIN ANALYZE FORMAT=TREE SELECT x FROM t"
        };
        let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
        assert!(
            seen.iter()
                .any(|e| matches!(e, Event::Executing { run_id: 1, sql, .. } if sql == want)),
            "{label}: {seen:?}"
        );
        assert!(
            !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
            "{label}"
        );
        assert!(
            seen.iter().any(
                |e| matches!(e, Event::Planned { run_id: 1, result: Ok(out), .. }
                if out.plan.as_ref().is_ok_and(|p| p.analyzed))
            ),
            "{label}: {seen:?}"
        );
        r.send(explain(
            2,
            Engine::Mysql,
            "UPDATE t SET x = 1 WHERE x = 0",
            ExplainMode::Analyze,
        ));
        let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        assert!(
            seen.iter()
                .any(|e| matches!(e, Event::Executing { run_id: 2, sql, .. }
                if sql == "EXPLAIN FORMAT=JSON UPDATE t SET x = 1 WHERE x = 0")),
            "{label}: {seen:?}"
        );
        assert!(
            !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
            "{label}"
        );
        assert!(
            seen.iter().any(
                |e| matches!(e, Event::Planned { run_id: 2, result: Ok(out), .. }
                if out.plan.as_ref().is_ok_and(|p| !p.analyzed))
            ),
            "{label}: {seen:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_mysql_request_is_refused_before_anything_is_sent() {
    for (label, db) in dbento_testkit::my_matrix().await {
        let (_dir, spec) = my_spec(&db, "");
        let r = spawn_on(&here(), spec);
        let ev = r.events();
        let mut request = explain_request(Engine::Mysql, "SELECT 1", ExplainMode::Analyze).unwrap();
        request.sql = "ANALYZE TABLE t".to_owned();
        r.send(Command::Explain {
            run_id: 1,
            request,
            confirm_writes: false,
        });
        let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
        assert!(
            seen.iter().any(|e| matches!(
                e,
                Event::Planned {
                    run_id: 1,
                    result: Err(ExecuteError::Unsupported { .. }),
                    ..
                }
            )),
            "{label}: {seen:?}"
        );
        assert!(
            !seen
                .iter()
                .any(|e| matches!(e, Event::Executing { .. } | Event::NeedsConfirm { .. })),
            "{label}: {seen:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_edited_writing_analyze_is_refused_before_it_asks() {
    let (db, _dir, spec) = pg_spec("").await;
    let admin = db.admin().await;
    admin
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    // A writing ANALYZE on a writable session would ask, so the refusal must come first; the
    // edited text is the bare UPDATE, which would change the row if it were ever sent.
    let mut request =
        explain_request(Engine::Postgres, "UPDATE t SET a = 2", ExplainMode::Analyze).unwrap();
    request.sql = "UPDATE t SET a = 2".to_owned();
    r.send(Command::Explain {
        run_id: 1,
        request,
        confirm_writes: false,
    });
    let (seen, _) = until_event(&ev, |e| {
        matches!(e, Event::RunDone { .. } | Event::NeedsConfirm { .. })
    })
    .await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                run_id: 1,
                result: Err(ExecuteError::Unsupported { .. }),
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::Executing { .. } | Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    let a: i32 = admin
        .query_one("SELECT a FROM t", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(a, 1, "the edited request changed the row");
}

// With room for three, the quick plan's Executing, Planned and RunDone fill the channel, so the
// runner parks sending the slow ANALYZE's Executing, past its last settle and before the
// explain is called. A Stop's cancel fired there must still stop the ANALYZE.
// A newer queued Explain replaces one that has prepared but not yet reported Executing (the tab
// has already recorded it as replaced), so the slow one is queued only once the quick one ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_the_explain_waits_to_report_executing_still_stops_it() {
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    let tuning = RunnerTuning {
        events_capacity: 3,
        ..RunnerTuning::default()
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    r.send(Command::Connect);
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    r.send(explain(1, Engine::Postgres, "SELECT 1", ExplainMode::Plan));
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while ev.len() < 3 {
        assert!(
            std::time::Instant::now() < deadline,
            "the quick explain never finished"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    r.send(explain(
        2,
        Engine::Postgres,
        "SELECT pg_sleep(30)",
        ExplainMode::Analyze,
    ));
    while !ev.is_full() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        ev.len(),
        3,
        "the runner is not parked on the Executing send"
    );
    cancel.cancel();
    let (seen, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })),
    )
    .await
    .expect("the cancel was dropped and the ANALYZE ran its full sleep");
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                run_id: 2,
                result: Err(ExecuteError::Cancelled),
                ..
            }
        )),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_production_analyze_carries_the_write_question() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "CREATE TABLE t(x int)", None));
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
    r.send(Command::Explain {
        run_id: 2,
        request: explain_request(
            Engine::Postgres,
            "UPDATE t SET x = 1 WHERE x = 0",
            ExplainMode::Analyze,
        )
        .unwrap(),
        confirm_writes: true,
    });
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
    let Some(Event::NeedsConfirm {
        analyze: true,
        write,
        ..
    }) = seen.last()
    else {
        panic!("{seen:?}")
    };
    assert_eq!(write.as_ref(), Some(&WriteQuestion::new("UPDATE", false)));
    r.send(Command::Skip { run_id: 2, stmt: 0 });
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
}
