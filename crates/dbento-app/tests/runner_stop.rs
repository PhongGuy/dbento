//! A Stop ends its run whatever moment it lands, including while a prepare's settle spends
//! the cancel fired with it.
use crate::support::{
    fixture, here, ms_spec, my_spec, next_event, pg_spec, run_cmd, spec, until_event,
};
use std::time::Duration;

#[cfg(feature = "duckdb")]
use crate::support::duck_spec;
#[cfg(feature = "dynamodb")]
use crate::support::dynamo_spec;
#[cfg(feature = "mongodb")]
use crate::support::mongo_spec;
#[cfg(feature = "redis")]
use crate::support::redis_spec;
#[cfg(feature = "s3")]
use crate::support::s3_spec;
use async_channel::Receiver;
use dbento_app::runner::{
    Command, Event, Runner, RunnerSpec, RunnerTuning, StatementEnd, StopNews, StopReason, spawn_on,
    spawn_tuned,
};
use dbento_core::{Engine, ExplainMode, TxnState, explain_request};

/// Runs `sql` with a one-row cap, so its first statement is cut and its slow leftover is
/// drained by the next statement's prepare. On that drain's `Settling` it sends Stop and then
/// fires the cancel, as the tab does, and waits at most 10 s for `RunDone`: the second
/// statement sleeps for 30. A later `SELECT 1` must then run whole.
async fn stop_while_the_next_statement_prepares(spec: RunnerSpec, sql: &str) {
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, sql, Some(1)));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })),
    )
    .await
    .expect("the Stop was lost and the next statement ran");
    seen.extend(rest);
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::Executing {
                run_id: 1,
                stmt: 1,
                ..
            }
        )),
        "{seen:?}"
    );
    r.send(run_cmd(2, "SELECT 1", None));
    let (next, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert!(complete(&next, 2), "{next:?}");
}

/// Whether statement 0 of run `run_id` ended complete.
fn complete(seen: &[Event], run_id: u64) -> bool {
    seen.iter().any(|e| {
        matches!(e, Event::StatementDone { run_id: r, stmt: 0, end: StatementEnd::Complete(_), .. } if *r == run_id)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_stop_while_the_next_statement_prepares_ends_the_script() {
    // Each row outgrows the server's send buffer, so it is sent as soon as its sleep ends.
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    stop_while_the_next_statement_prepares(
        spec,
        "SELECT pg_sleep(0.2), repeat('x', 20000) FROM generate_series(1, 100); SELECT pg_sleep(30)",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_stop_while_the_next_statement_prepares_ends_the_script() {
    // Each row outgrows the server's net buffer, so it is sent as soon as its SLEEP ends.
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 100) \
               SELECT SLEEP(0.2), REPEAT('x', 20000) FROM r; SELECT SLEEP(30)";
    for (label, db) in dbento_testkit::my_matrix().await {
        let (_dir, spec) = my_spec(&db, "read_only = true");
        eprintln!("{label}");
        stop_while_the_next_statement_prepares(spec, sql).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sql_server_stop_while_the_next_statement_prepares_ends_the_script() {
    // T-SQL has no per-row sleep, so the leftover is slow by size: billions of rows.
    dbento_testkit::skip_without_mssql!();
    let db = dbento_testkit::mssql_db().await;
    let (_dir, spec) = ms_spec(&db, "tls = \"off\"");
    stop_while_the_next_statement_prepares(
        spec,
        "SELECT a.object_id, REPLICATE('x', 2000) FROM sys.all_objects a \
         CROSS JOIN sys.all_objects b CROSS JOIN sys.all_objects c\nGO\nWAITFOR DELAY '00:00:30'",
    )
    .await;
}

/// Stop and then the cancel, sent after run 1 ended, as a tab whose Stop came too late does;
/// the cancel lands on an idle session. The next run's `next_sql` must still end complete, on the
/// session that ran `first_sql`.
async fn stop_and_cancel_when_idle_then_run(spec: RunnerSpec, first_sql: &str, next_sql: &str) {
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, first_sql, None));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    let (first, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
    assert!(complete(&first, 1), "{first:?}");
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    r.send(run_cmd(2, next_sql, None));
    let (seen, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })),
    )
    .await
    .expect("the next run never ended");
    assert!(complete(&seen, 2), "{seen:?}");
    let new_session = |e: &Event| matches!(e, Event::Connected { .. } | Event::Disconnected { .. });
    assert!(!seen.iter().any(new_session), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_idle_stop_and_cancel_leave_the_next_run_whole() {
    let (_db, _dir, spec) = pg_spec("").await;
    stop_and_cancel_when_idle_then_run(spec, "SELECT 1", "SELECT pg_sleep(0.5), 1").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_idle_stop_and_cancel_leave_the_next_run_whole() {
    for (label, db) in dbento_testkit::my_matrix().await {
        let (_dir, spec) = my_spec(&db, "");
        eprintln!("{label}");
        stop_and_cancel_when_idle_then_run(spec, "SELECT 1", "SELECT SLEEP(0.5), 1").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sqlite_idle_stop_and_cancel_leave_the_next_run_whole() {
    // A stale cancel would act in the progress handler, which this run crosses hundreds of
    // times; kept to a fraction of a second of CPU so a starved runner still ends it in time.
    let fx = fixture("CREATE TABLE t(x);", "");
    stop_and_cancel_when_idle_then_run(
        spec(&fx, "lite"),
        "SELECT 1",
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 100000) \
         SELECT count(*) FROM r",
    )
    .await;
}

#[cfg(feature = "duckdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_duckdb_idle_stop_and_cancel_leave_the_next_run_whole() {
    let (_dir, spec) = duck_spec("CREATE TABLE t(x INT);");
    stop_and_cancel_when_idle_then_run(spec, "SELECT 1", "SELECT count(*) FROM range(50000000)")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sql_server_idle_stop_and_cancel_leave_the_next_run_whole() {
    dbento_testkit::skip_without_mssql!();
    let db = dbento_testkit::mssql_db().await;
    let (_dir, spec) = ms_spec(&db, "tls = \"off\"");
    stop_and_cancel_when_idle_then_run(spec, "SELECT 1", "SELECT 1").await;
}

#[cfg(feature = "redis")]
#[tokio::test(flavor = "multi_thread")]
async fn a_redis_idle_stop_and_cancel_leave_the_next_run_whole() {
    let db = dbento_testkit::redis_db().await;
    let toml = db.connection_toml("rd", dbento_testkit::RdUser::Reader, "");
    let (_dir, spec) = redis_spec(&db, toml);
    stop_and_cancel_when_idle_then_run(spec, "GET nokey", "GET nokey").await;
}

#[cfg(feature = "mongodb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_mongodb_idle_stop_and_cancel_leave_the_next_run_whole() {
    let db = dbento_testkit::mongo_db().await;
    let (_dir, spec) = mongo_spec(&db, "");
    let count = "db.w.countDocuments({})";
    stop_and_cancel_when_idle_then_run(spec, count, count).await;
}

#[cfg(feature = "dynamodb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_dynamodb_idle_stop_and_cancel_leave_the_next_run_whole() {
    let db = dbento_testkit::dynamo_db().await;
    let (_dir, spec) = dynamo_spec(&db, "");
    let select = "SELECT * FROM \"types\"";
    stop_and_cancel_when_idle_then_run(spec, select, select).await;
}

#[cfg(feature = "s3")]
#[tokio::test(flavor = "multi_thread")]
async fn an_s3_idle_stop_and_cancel_leave_the_next_run_whole() {
    let s3 = dbento_testkit::s3_moto().await;
    let (_dir, spec) = s3_spec(&s3, "");
    let list = format!("ls 's3://{}/'", s3.bucket());
    stop_and_cancel_when_idle_then_run(spec, &list, &list).await;
}

/// Queues `Explain{2}` and its `Stop` behind a run parked on a full event channel, so the
/// Stop is waiting before the explain starts. Asserts the explain is skipped, not planned.
async fn a_queued_stop_skips_the_explain(spec: RunnerSpec, engine: Engine) {
    let tuning = RunnerTuning {
        events_capacity: 1,
        ..RunnerTuning::default()
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    r.send(Command::Connect);
    while ev.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Connected fills the channel, so run 1 parks on its first event and reads nothing more.
    r.send(run_cmd(1, "SELECT 1", None));
    tokio::time::sleep(Duration::from_millis(300)).await;
    r.send(Command::Explain {
        run_id: 2,
        request: explain_request(engine, "SELECT 1", ExplainMode::Plan).unwrap(),
        confirm_writes: false,
    });
    r.send(Command::Stop { run_id: 2 });
    let (seen, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })),
    )
    .await
    .expect("the explain's run never ended");
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::Planned {
                run_id: 2,
                result: Ok(_),
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::StatementDone {
                run_id: 2,
                stmt: 0,
                end: StatementEnd::Skipped,
                ..
            }
        )),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_stop_skips_a_sqlite_explain() {
    let fx = fixture("CREATE TABLE t(x);", "");
    a_queued_stop_skips_the_explain(spec(&fx, "lite"), Engine::Sqlite).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_stop_skips_a_postgres_explain() {
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    a_queued_stop_skips_the_explain(spec, Engine::Postgres).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_stop_skips_a_mysql_explain() {
    for (label, db) in dbento_testkit::my_matrix().await {
        let (_dir, spec) = my_spec(&db, "");
        eprintln!("{label}");
        a_queued_stop_skips_the_explain(spec, Engine::Mysql).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
// The tab sends Stop and then the cancel; when the Stop cuts the stream first, the cancel
// lands on the drain that settles the cut, which must not read as a failed statement.
async fn a_cancel_on_the_drain_after_a_stop_settles_clean() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(
        1,
        "SELECT pg_sleep(0.05), repeat('x', 20000) FROM generate_series(1, 400); SELECT 1",
        None,
    ));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Batch { run_id: 1, .. })).await;
    r.send(Command::Stop { run_id: 1 });
    let (more, _) = until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    seen.extend(more);
    cancel.cancel();
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })),
    )
    .await
    .expect("the drain outlived the cancel");
    seen.extend(rest);
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::StatementDone {
                run_id: 1,
                stmt: 0,
                end: StatementEnd::Stopped {
                    reason: StopReason::User,
                    ..
                },
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::SettleFailed { .. }
                | Event::Disconnected { .. }
                | Event::Executing { stmt: 1, .. }
        )),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
// Only a cut's own drain is excused: a cancel that fails a drain the next statement's prepare
// ran, with no Stop, still reaches the run's end as a failed settle.
async fn a_cancelled_drain_before_a_clean_end_still_reports() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(
        1,
        "SELECT pg_sleep(0.05), repeat('x', 20000) FROM generate_series(1, 400); SELECT 1",
        Some(1),
    ));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    cancel.cancel();
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })),
    )
    .await
    .expect("the drain outlived the cancel");
    seen.extend(rest);
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::StatementDone {
                run_id: 1,
                stmt: 1,
                end: StatementEnd::Complete(_),
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(e, Event::SettleFailed { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
// The Stop's cancel lands on the drain that the next statement's prepare runs. The failed block
// shows on that statement; the Stop itself is no failure of the settle after the run.
async fn a_stop_between_two_statements_of_a_transaction_settles_clean() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(
        1,
        "BEGIN; SELECT pg_sleep(0.05), repeat('x', 20000) FROM generate_series(1, 400); SELECT 1",
        Some(1),
    ));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })),
    )
    .await
    .expect("the drain outlived the cancel");
    seen.extend(rest);
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::SettleFailed { .. }
                | Event::Disconnected { .. }
                | Event::Executing { stmt: 2, .. }
        )),
        "{seen:?}"
    );
}

/// Runs `setup`, then sends `cut` (and with `cancel` the engine cancel) once run 1's `sql`
/// has executed statement 0 but not yet read it: a one-event channel holds the runner there.
/// Returns run 1's events and the runner.
async fn cut_after_execute(
    spec: RunnerSpec,
    setup: &str,
    sql: &str,
    cut: Command,
    cancel: bool,
) -> (Vec<Event>, Runner) {
    let tuning = RunnerTuning {
        events_capacity: 1,
        ..RunnerTuning::default()
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    r.send(run_cmd(0, setup, None));
    let Event::Connected { cancel: handle, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 0 })).await;
    while tokio::time::timeout(Duration::from_millis(200), ev.recv())
        .await
        .is_ok()
    {}
    r.send(run_cmd(1, sql, None));
    while ev.is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    r.send(cut);
    if cancel {
        handle.cancel();
    }
    let (seen, _) = tokio::time::timeout(
        Duration::from_secs(10),
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })),
    )
    .await
    .expect("run 1 never ended");
    assert!(
        matches!(
            seen.first(),
            Some(Event::Executing {
                run_id: 1,
                stmt: 0,
                ..
            })
        ),
        "the cut was not sent while statement 0 executed: {seen:?}"
    );
    (seen, r)
}

/// Statement 0's end in `seen`.
fn first_end(seen: &[Event]) -> &StatementEnd {
    seen.iter()
        .find_map(|e| {
            if let Event::StatementDone { stmt: 0, end, .. } = e {
                Some(end)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("statement 0 never ended: {seen:?}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_a_sqlite_write_ran_shows_its_row_count_and_ends_the_script() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
        Command::Stop { run_id: 1 },
        false,
    )
    .await;
    assert!(
        matches!(first_end(&seen), StatementEnd::Complete(o) if o.rows_affected == Some(1)),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::Executing { stmt: 1, .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_a_sqlite_read_executed_still_stops_it() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "SELECT 1",
        Command::Stop { run_id: 1 },
        false,
    )
    .await;
    assert!(
        matches!(
            first_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            }
        ),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_after_a_sqlite_write_ran_still_cuts_it() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "INSERT INTO t VALUES (1)",
        run_cmd(2, "SELECT 1", None),
        false,
    )
    .await;
    assert!(
        matches!(
            first_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::NewRun,
                ..
            }
        ),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_after_a_postgres_write_ran_never_reads_as_stopped() {
    let (_db, _dir, spec) = pg_spec("").await;
    let (seen, r) = cut_after_execute(
        spec,
        "CREATE TEMP TABLE t(x int)",
        "INSERT INTO t VALUES (1)",
        Command::Stop { run_id: 1 },
        true,
    )
    .await;
    let end = first_end(&seen);
    eprintln!("postgres write after Stop and cancel ended {end:?}");
    assert!(
        matches!(end, StatementEnd::Complete(o) if o.rows_affected == Some(1))
            || matches!(
                end,
                StatementEnd::Failed(dbento_core::ExecuteError::Cancelled)
            ),
        "{seen:?}"
    );
    drop(r);
}

/// Rows enough for several batches, each written before the first is read back.
const MANY_WRITTEN: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r \
                            WHERE x < 5000) INSERT INTO t SELECT x FROM r RETURNING x";

/// Connects with `tuning` on a one-event channel, runs `setup` as run 0, and leaves the channel
/// empty. Returns the runner, its events and the session's cancel handle.
async fn held_runner(
    spec: RunnerSpec,
    tuning: RunnerTuning,
    setup: &str,
) -> (Runner, Receiver<Event>, dbento_core::CancelHandle) {
    let tuning = RunnerTuning {
        events_capacity: 1,
        ..tuning
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    r.send(run_cmd(0, setup, None));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 0 })).await;
    (r, ev, cancel)
}

/// Waits until an event fills the one-event channel, so the runner is ahead of the test.
async fn filled(ev: &Receiver<Event>) {
    while ev.is_empty() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// The events up to run `run_id`'s end, failing after 10 s.
async fn rest_of(ev: &Receiver<Event>, run_id: u64) -> Vec<Event> {
    let ended = until_event(
        ev,
        |e| matches!(e, Event::RunDone { run_id: r } if *r == run_id),
    );
    tokio::time::timeout(Duration::from_secs(10), ended)
        .await
        .expect("the run never ended")
        .0
}

/// Whether statement `stmt` reached `Executing` in `seen`.
fn executed(seen: &[Event], stmt: usize) -> bool {
    seen.iter()
        .any(|e| matches!(e, Event::Executing { stmt: s, .. } if *s == stmt))
}

/// The settle failures in `seen`, as statement and message.
fn settle_failures(seen: &[Event]) -> Vec<(Option<usize>, &str)> {
    seen.iter()
        .filter_map(|e| {
            if let Event::SettleFailed { stmt, message, .. } = e {
                Some((*stmt, message.as_str()))
            } else {
                None
            }
        })
        .collect()
}

/// Whether `end` is that of a write that ran to its end while a Stop dropped its later rows. No
/// limit truncated it, so none may be named.
fn rows_dropped(end: &StatementEnd) -> bool {
    matches!(end, StatementEnd::Truncated(o) if o.truncated && o.truncated_by.is_none())
}

/// Asserts that a stopped write's end tells what the database kept: done, with or without its last
/// rows, or cancelled.
fn told_the_truth(seen: &[Event], saved: bool) {
    let end = first_end(seen);
    let told = if saved {
        matches!(end, StatementEnd::Complete(_)) || rows_dropped(end)
    } else {
        matches!(
            end,
            StatementEnd::Failed(dbento_core::ExecuteError::Cancelled)
                | StatementEnd::Stopped {
                    reason: StopReason::User,
                    ..
                }
        )
    };
    assert!(told, "saved {saved}, shown {end:?}: {seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_of_a_sqlite_returning_write_shows_it_done_and_ends_the_script() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "INSERT INTO t VALUES (1) RETURNING x; INSERT INTO t VALUES (2)",
        Command::Stop { run_id: 1 },
        false,
    )
    .await;
    assert!(
        matches!(first_end(&seen), StatementEnd::Complete(o) if o.rows == 1),
        "{seen:?}"
    );
    assert!(!executed(&seen, 1), "{seen:?}");
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::Settling { .. } | Event::SettleFailed { .. } | Event::Disconnected { .. }
        )),
        "nothing was cut, so nothing is drained: {seen:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

/// Stops a SQLite write of several batches once an event that `at` accepts arrived and the next
/// one waits, and asserts it still runs to its end, without a pause and without the later rows.
async fn stop_while_it_streams(tuning: RunnerTuning, at: impl Fn(&Event) -> bool) {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (r, ev, _) = held_runner(spec(&fx, "lite"), tuning, "SELECT 1").await;
    r.send(run_cmd(1, MANY_WRITTEN, None));
    until_event(&ev, at).await;
    filled(&ev).await;
    r.send(Command::Stop { run_id: 1 });
    let seen = rest_of(&ev, 1).await;
    let end = first_end(&seen);
    assert!(rows_dropped(end), "{end:?}: {seen:?}");
    assert!(
        matches!(end, StatementEnd::Truncated(o) if (1..5000).contains(&o.rows)),
        "only the rows shown count: {end:?}"
    );
    assert!(
        !(seen.iter()).any(|e| matches!(e, Event::Settling { .. } | Event::SettleFailed { .. })),
        "it was read whole, so nothing is drained: {seen:?}"
    );
    assert!(
        !seen.iter().any(|e| matches!(e, Event::Paused { .. })),
        "a stream whose Stop is spent must not wait for one: {seen:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5000, "every row saved");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_between_a_writes_batches_reads_it_to_its_end() {
    let tuning = RunnerTuning {
        first_rows: u64::MAX,
        ..RunnerTuning::default()
    };
    stop_while_it_streams(tuning, |e| matches!(e, Event::Batch { .. })).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_write_past_its_first_rows_does_not_park() {
    let tuning = RunnerTuning {
        first_rows: 1,
        idle_complete: Duration::from_secs(60),
        ..RunnerTuning::default()
    };
    // Before the first batch: the pause is announced right behind the second one.
    stop_while_it_streams(tuning, |e| matches!(e, Event::Executing { .. })).await;
}

/// When a Stop reaches a write that has paused.
#[derive(Debug, Clone, Copy)]
enum After {
    /// While it waits at the pause.
    Pause,
    /// While it reads on because the pause ran out.
    Idle,
    /// While it reads on for a Pull.
    Pull,
}

/// Runs the write `sql` as run 1 and sends a Stop, with `fire` the cancel too, at `after`.
async fn stop_after_a_pause(
    spec: RunnerSpec,
    setup: &str,
    sql: &str,
    after: After,
    fire: bool,
) -> (Vec<Event>, Runner) {
    let idle_complete = match after {
        After::Idle => Duration::from_millis(50),
        After::Pause | After::Pull => Duration::from_secs(60),
    };
    let tuning = RunnerTuning {
        first_rows: 1,
        idle_complete,
        ..RunnerTuning::default()
    };
    let (r, ev, cancel) = held_runner(spec, tuning, setup).await;
    r.send(run_cmd(1, sql, None));
    until_event(&ev, |e| matches!(e, Event::Paused { .. })).await;
    match after {
        After::Pause => {}
        After::Idle => filled(&ev).await,
        After::Pull => {
            r.send(Command::Pull { run_id: 1 });
            filled(&ev).await;
        }
    }
    r.send(Command::Stop { run_id: 1 });
    if fire {
        cancel.cancel();
    }
    (rest_of(&ev, 1).await, r)
}

/// The rows of every `Batch` in `seen`.
fn batch_rows(seen: &[Event]) -> u64 {
    let rows = seen.iter().map(|e| {
        if let Event::Batch { batch, .. } = e {
            batch.len() as u64
        } else {
            0
        }
    });
    rows.sum()
}

/// Its rows were written before the first came back, so the Stop reads the rest and keeps none.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_a_paused_write_reads_it_to_its_end() {
    for after in [After::Pause, After::Idle, After::Pull] {
        let fx = fixture("CREATE TABLE t(x);", "");
        let lite = spec(&fx, "lite");
        let (seen, _r) = stop_after_a_pause(lite, "SELECT 1", MANY_WRITTEN, after, false).await;
        assert_eq!(fx.count("SELECT count(*) FROM t"), 5000, "every row saved");
        let end = first_end(&seen);
        assert!(rows_dropped(end), "{after:?}: {end:?}");
        // At most the batch sent and the one on its way when the Stop came.
        assert!(batch_rows(&seen) < 2_500, "{after:?}: {seen:?}");
    }
}

/// A relay to `host:port` that passes the server's bytes on at `per_second`.
async fn slow_relay(host: String, port: u16, per_second: usize) -> u16 {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let server = tokio::net::TcpStream::connect((host.as_str(), port)).await;
            let Ok(server) = server else { continue };
            let (mut from_client, mut to_client) = client.into_split();
            let (mut from_server, mut to_server) = server.into_split();
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut from_client, &mut to_server).await;
            });
            tokio::spawn(async move {
                let mut chunk = vec![0; per_second / 50];
                while let Ok(n) = from_server.read(&mut chunk).await {
                    if n == 0 || to_client.write_all(&chunk[..n]).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
        }
    });
    local
}

/// `spec` on `db`, reached through a [`slow_relay`].
async fn slow_pg_spec(per_second: usize) -> (dbento_testkit::PgDb, tempfile::TempDir, RunnerSpec) {
    let (db, dir, mut spec) = pg_spec("").await;
    let port = slow_relay(db.host().to_owned(), db.port(), per_second).await;
    let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
    let toml = db.connection_toml("pg", "");
    assert!(toml.contains(&direct), "{toml}");
    let routed = format!("host = \"127.0.0.1\"\nport = {port}\n");
    let toml = format!("dbento = 1\n{}", toml.replace(&direct, &routed));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    spec.workspace = std::sync::Arc::new(dbento_core::Workspace::open(dir.path()).unwrap());
    (db, dir, spec)
}

/// Rows that keep coming past the time a Stop reads for are cut, and the write's end stays unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_whose_rows_outlast_its_time_leaves_the_write_in_doubt() {
    let (db, _dir, spec) = slow_pg_spec(2_000_000).await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(v text)")
        .await
        .unwrap();
    let tuning = RunnerTuning {
        first_rows: 1,
        stop_reads: Duration::from_millis(500),
        ..RunnerTuning::default()
    };
    let (r, ev, _) = held_runner(spec, tuning, "SELECT 1").await;
    // About five seconds of rows at the relay's speed.
    let sql = "INSERT INTO t SELECT repeat('x', 1000) FROM generate_series(1, 10000) RETURNING v";
    r.send(run_cmd(1, sql, None));
    until_event(&ev, |e| matches!(e, Event::Paused { .. })).await;
    r.send(Command::Stop { run_id: 1 });
    let seen = tokio::time::timeout(Duration::from_secs(30), async {
        until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await
    })
    .await
    .expect("the run never ended")
    .0;
    assert!(
        matches!(
            first_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            }
        ),
        "{:?}",
        first_end(&seen)
    );
    assert_eq!(settle_failures(&seen), [], "the rest was drained");
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("10000"));
}

/// Once the rows are in, only the commit is left, and it is waited for however long it takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_never_cuts_a_write_that_ends_in_silence() {
    let (db, _dir, spec) = pg_spec("").await;
    let hold = lingering_commit("t(v int)")
        .replace("pg_sleep(30)", "pg_sleep(2)")
        .replace("FOR EACH ROW", "FOR EACH ROW WHEN (NEW.v = 1)");
    db.admin().await.batch_execute(&hold).await.unwrap();
    let tuning = RunnerTuning {
        first_rows: 1,
        stop_reads: Duration::from_millis(500),
        ..RunnerTuning::default()
    };
    let (r, ev, _) = held_runner(spec, tuning, "SELECT 1").await;
    let sql = "INSERT INTO t SELECT generate_series(1, 5000) RETURNING v";
    r.send(run_cmd(1, sql, None));
    until_event(&ev, |e| matches!(e, Event::Paused { .. })).await;
    r.send(Command::Stop { run_id: 1 });
    let seen = rest_of(&ev, 1).await;
    let end = first_end(&seen);
    assert!(rows_dropped(end), "{end:?}: {seen:?}");
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("5000"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_paused_sqlite_write_tells_what_was_saved() {
    // The short one is read whole before the cancel lands, the long one is cut by it.
    for rows in [5_000, 200_000] {
        for after in [After::Pause, After::Idle, After::Pull] {
            let fx = fixture("CREATE TABLE t(x);", "");
            let lite = spec(&fx, "lite");
            let sql = MANY_WRITTEN.replace("5000", &rows.to_string());
            let (seen, _r) = stop_after_a_pause(lite, "SELECT 1", &sql, after, true).await;
            told_the_truth(&seen, fx.count("SELECT count(*) FROM t") == rows);
            assert_eq!(settle_failures(&seen), [], "{seen:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_paused_postgres_write_tells_what_was_saved() {
    for after in [After::Pause, After::Idle, After::Pull] {
        let (db, _dir, spec) = pg_spec("").await;
        let setup = "CREATE TABLE t(x int)";
        let sql = "INSERT INTO t SELECT generate_series(1, 200000) RETURNING x";
        let (seen, _r) = stop_after_a_pause(spec, setup, sql, after, true).await;
        let saved = db.scalar("SELECT count(*) FROM t").await;
        told_the_truth(&seen, saved.as_deref() == Some("200000"));
        assert_eq!(settle_failures(&seen), [], "{seen:?}");
    }
}

#[cfg(feature = "duckdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_paused_duckdb_write_tells_what_was_saved() {
    for after in [After::Pause, After::Idle, After::Pull] {
        let (_dir, spec) = duck_spec("CREATE TABLE t(x INT);");
        let sql = "INSERT INTO t SELECT * FROM range(200000) RETURNING x";
        let (seen, r) = stop_after_a_pause(spec, "SELECT 1", sql, after, true).await;
        let ev = r.events();
        r.send(run_cmd(2, "SELECT 1 FROM t LIMIT 1", None));
        let (_, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        told_the_truth(&seen, rows == 1);
        assert_eq!(settle_failures(&seen), [], "{seen:?}");
    }
}

/// The engine's own answer to the cancel is the write's end, though the Stop sent with it was
/// still queued when the read failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_write_ends_as_the_engine_answered_while_its_stop_is_queued() {
    let (db, _dir, spec) = pg_spec("").await;
    let tuning = RunnerTuning {
        first_rows: u64::MAX,
        ..RunnerTuning::default()
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    // Once every row is in, the runner's read waits for the commit, which sleeps.
    db.admin()
        .await
        .batch_execute(&lingering_commit("t(x int)"))
        .await
        .unwrap();
    r.send(run_cmd(0, "SELECT 1", None));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 0 })).await;
    let sql = "INSERT INTO t SELECT generate_series(1, 2048) RETURNING x";
    r.send(run_cmd(1, sql, None));
    let (mut seen, _) = until_event(&ev, |e| {
        matches!(e, Event::Batch { .. } | Event::RunDone { run_id: 1 })
    })
    .await;
    while let Ok(e) = tokio::time::timeout(Duration::from_millis(500), ev.recv()).await {
        seen.push(e.unwrap());
    }
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::Paused { .. } | Event::StatementDone { .. })),
        "the runner is not in a read: {seen:?}"
    );
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    let seen = rest_of(&ev, 1).await;
    assert!(
        matches!(
            first_end(&seen),
            StatementEnd::Failed(dbento_core::ExecuteError::Cancelled)
        ),
        "{seen:?}"
    );
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_sqlite_returning_write_tells_what_was_saved() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "INSERT INTO t VALUES (1) RETURNING x",
        Command::Stop { run_id: 1 },
        true,
    )
    .await;
    told_the_truth(&seen, fx.count("SELECT count(*) FROM t") == 1);
    assert_eq!(settle_failures(&seen), [], "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_postgres_returning_write_tells_what_was_saved() {
    let (db, _dir, spec) = pg_spec("").await;
    let (seen, _r) = cut_after_execute(
        spec,
        "CREATE TABLE t(x int)",
        "INSERT INTO t VALUES (1) RETURNING x",
        Command::Stop { run_id: 1 },
        true,
    )
    .await;
    let saved = db.scalar("SELECT count(*) FROM t").await;
    told_the_truth(&seen, saved.as_deref() == Some("1"));
    assert_eq!(settle_failures(&seen), [], "{seen:?}");
}

#[cfg(feature = "duckdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_and_cancel_of_a_duckdb_returning_write_tells_what_was_saved() {
    for sql in [
        "INSERT INTO t VALUES (1) RETURNING x",
        "INSERT INTO t SELECT * FROM range(200000) RETURNING x",
    ] {
        let (_dir, spec) = duck_spec("CREATE TABLE t(x INT);");
        let stop = Command::Stop { run_id: 1 };
        let (seen, r) = cut_after_execute(spec, "SELECT 1", sql, stop, true).await;
        let ev = r.events();
        r.send(run_cmd(2, "SELECT 1 FROM t LIMIT 1", None));
        let (_, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        told_the_truth(&seen, rows == 1);
        assert_eq!(settle_failures(&seen), [], "{seen:?}");
    }
}

/// The cancel lands between two batches, so on a write that DuckDB has already executed.
#[cfg(feature = "duckdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_while_a_duckdb_write_returns_its_rows_tells_what_was_saved() {
    for sql in [
        "INSERT INTO t SELECT * FROM range(200000) RETURNING x",
        // To all but DuckDB its first word is SELECT.
        "/* /* */ SELECT */ INSERT INTO t SELECT * FROM range(200000) RETURNING [x]",
    ] {
        let (_dir, spec) = duck_spec("CREATE TABLE t(x INT);");
        let tuning = RunnerTuning {
            first_rows: u64::MAX,
            ..RunnerTuning::default()
        };
        let (r, ev, cancel) = held_runner(spec, tuning, "SELECT 1").await;
        r.send(run_cmd(1, sql, None));
        until_event(&ev, |e| matches!(e, Event::Batch { .. })).await;
        filled(&ev).await;
        r.send(Command::Stop { run_id: 1 });
        cancel.cancel();
        let seen = rest_of(&ev, 1).await;
        r.send(run_cmd(2, "SELECT 1 FROM t LIMIT 1", None));
        let (_, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        told_the_truth(&seen, rows == 1);
        assert_eq!(settle_failures(&seen), [], "{seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_of_a_set_keeps_the_read_only_session() {
    for cancel in [false, true] {
        let (_db, _dir, spec) = pg_spec("read_only = true").await;
        let (seen, r) = cut_after_execute(
            spec,
            "SELECT 1",
            "SET search_path TO public",
            Command::Stop { run_id: 1 },
            cancel,
        )
        .await;
        assert!(complete(&seen, 1) || cancel, "{seen:?}");
        let ev = r.events();
        r.send(run_cmd(2, "SHOW search_path", None));
        let next = rest_of(&ev, 2).await;
        assert!(complete(&next, 2), "{next:?}");
        assert!(
            !seen.iter().chain(&next).any(|e| matches!(
                e,
                Event::Disconnected { .. } | Event::Connected { .. } | Event::SettingsLost { .. }
            )),
            "{seen:?} {next:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_a_read_only_sqlite_read_executed_still_stops_it() {
    let fx = fixture("CREATE TABLE t(x);", "read_only = true");
    let (seen, _r) = cut_after_execute(
        spec(&fx, "lite"),
        "SELECT 1",
        "SELECT 1; SELECT 2",
        Command::Stop { run_id: 1 },
        false,
    )
    .await;
    assert!(
        matches!(
            first_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::User,
                ..
            }
        ),
        "{seen:?}"
    );
    assert!(!executed(&seen, 1), "{seen:?}");
}

/// Runs `sql` with a one-row cap and holds the runner once the write's cut end is known but
/// not yet delivered, for `wait`; then sends Stop and the cancel. Returns the run's events.
async fn stop_behind_the_cap(
    spec: RunnerSpec,
    setup: &str,
    sql: &str,
    wait: Duration,
) -> (Vec<Event>, Runner) {
    let (r, ev, cancel) = held_runner(spec, RunnerTuning::default(), setup).await;
    r.send(run_cmd(1, sql, Some(1)));
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::StatementStarted { .. })).await;
    // The one row now fills the channel, so the runner waits there with the end in hand.
    filled(&ev).await;
    tokio::time::sleep(wait).await;
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    seen.extend(rest_of(&ev, 1).await);
    assert!(
        matches!(first_end(&seen), StatementEnd::Truncated(o) if o.rows == 1),
        "{seen:?}"
    );
    (seen, r)
}

/// Creates `table` (`t(...)`), whose inserts sleep 30 s in their commit.
fn lingering_commit(table: &str) -> String {
    format!(
        "CREATE TABLE {table}; \
         CREATE FUNCTION linger() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN PERFORM pg_sleep(30); RETURN NULL; END $$; \
         CREATE CONSTRAINT TRIGGER lingers AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
         FOR EACH ROW EXECUTE FUNCTION linger()"
    )
}

/// Postgres runs a RETURNING write whole before its first row, so only the commit can still be
/// running in the drain: a deferred trigger sleeps in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_write_cancelled_in_its_drain_is_recorded_as_cancelled() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute(&lingering_commit("t(v text)"))
        .await
        .unwrap();
    let (seen, _r) = stop_behind_the_cap(
        spec,
        "SELECT 1",
        "INSERT INTO t SELECT repeat('x', 10000) FROM generate_series(1, 5) RETURNING v; SELECT 1",
        Duration::from_millis(100),
    )
    .await;
    let cancelled = dbento_core::ExecuteError::Cancelled.to_string();
    assert_eq!(
        settle_failures(&seen),
        [(Some(0), cancelled.as_str())],
        "{seen:?}"
    );
    assert!(!executed(&seen, 1), "{seen:?}");
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("0"));
}

/// EXECUTE hides what it runs, so its cancelled drain may not claim that nothing was saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_execute_cancelled_in_its_drain_may_have_been_saved() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute(&lingering_commit("t(v text)"))
        .await
        .unwrap();
    let (seen, _r) = stop_behind_the_cap(
        spec,
        "PREPARE p AS INSERT INTO t SELECT repeat('x', 10000) FROM generate_series(1, 5) \
         RETURNING v",
        "EXECUTE p; SELECT 1",
        Duration::from_millis(100),
    )
    .await;
    let unsure = dbento_core::ExecuteError::cancelled_write(Engine::Postgres, "EXECUTE p");
    assert_eq!(
        settle_failures(&seen),
        [(Some(0), unsure.unwrap().as_str())],
        "{seen:?}"
    );
    assert!(!executed(&seen, 1), "{seen:?}");
}

/// SQLite calls every one of these a read; only the ones that may commit are told as writes,
/// and what the statement reports of itself stays the classification.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_that_may_commit_begins_as_a_write() {
    use dbento_core::Writes;
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let sql = "BEGIN; ROLLBACK; SAVEPOINT a; ROLLBACK TO a; RELEASE a; BEGIN; COMMIT; BEGIN; END";
    r.send(run_cmd(1, sql, None));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
    let began: Vec<Writes> = (seen.iter())
        .filter_map(|e| {
            if let Event::Executing { writes, .. } = e {
                Some(*writes)
            } else {
                None
            }
        })
        .collect();
    let (no, yes) = (Writes::No, Writes::Yes);
    assert_eq!(began, [no, no, no, no, yes, no, yes, no, yes]);
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::StatementStarted { writes, .. } if *writes != no)),
        "{seen:?}"
    );
}

/// Runs `slow` as the second of three capped statements, stops it while the third one's prepare
/// drains it, and returns the settle failures told as (statement, message).
async fn stop_in_the_third_prepare(
    spec: RunnerSpec,
    setup: &str,
    slow: &str,
) -> Vec<(Option<usize>, String)> {
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(0, setup, None));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 0 })).await;
    let sql = format!("SELECT generate_series(1, 5); {slow}; SELECT 1");
    r.send(run_cmd(1, &sql, Some(1)));
    until_event(&ev, |e| {
        matches!(
            e,
            Event::StatementDone {
                stmt: 1,
                end: StatementEnd::Truncated(_),
                ..
            }
        )
    })
    .await;
    until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    let seen = rest_of(&ev, 1).await;
    assert!(!executed(&seen, 2), "{seen:?}");
    let told = settle_failures(&seen).into_iter();
    told.map(|(stmt, m)| (stmt, m.to_owned())).collect()
}

/// Two statements were cut, so none is named, but one of them may have been saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_several_cuts_keeps_the_doubt_of_a_write_among_them() {
    let (db, _dir, spec) = pg_spec("").await;
    let setup = lingering_commit("t(v text)");
    db.admin().await.batch_execute(&setup).await.unwrap();
    let told = stop_in_the_third_prepare(
        spec,
        "PREPARE p AS INSERT INTO t SELECT repeat('x', 10000) FROM generate_series(1, 5) \
         RETURNING v",
        "EXECUTE p",
    )
    .await;
    let unsure = dbento_core::ExecuteError::cancelled_write(Engine::Postgres, "EXECUTE p");
    assert_eq!(told, [(None, unsure.unwrap())]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_after_several_cut_reads_adds_no_doubt() {
    let (_db, _dir, spec) = pg_spec("").await;
    let slow = "SELECT pg_sleep(0.05), repeat('x', 20000) FROM generate_series(1, 400)";
    let told = stop_in_the_third_prepare(spec, "SELECT 1", slow).await;
    let plain = dbento_core::ExecuteError::Cancelled.to_string();
    assert_eq!(told, [(None, plain)]);
}

// A cancel that comes after the capped write already ended must not make the settle call it
// cancelled: it was saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_cancel_never_calls_a_saved_capped_postgres_write_cancelled() {
    let (db, _dir, spec) = pg_spec("").await;
    let (seen, _r) = stop_behind_the_cap(
        spec,
        "CREATE TABLE t(x int)",
        "INSERT INTO t VALUES (1), (2), (3) RETURNING x",
        Duration::from_millis(500),
    )
    .await;
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("3"));
    assert_eq!(settle_failures(&seen), [], "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_cancel_never_calls_a_saved_capped_sqlite_write_cancelled() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let (seen, _r) = stop_behind_the_cap(
        spec(&fx, "lite"),
        "SELECT 1",
        "INSERT INTO t VALUES (1), (2), (3) RETURNING x",
        Duration::from_millis(500),
    )
    .await;
    assert_eq!(fx.count("SELECT count(*) FROM t"), 3);
    assert_eq!(settle_failures(&seen), [], "{seen:?}");
}

/// A late Stop of a RETURNING write inside a block shows it done and leaves the block open, so
/// a rollback still undoes it.
async fn a_late_stop_leaves_the_block_open(spec: RunnerSpec) {
    let (seen, r) = cut_after_execute(
        spec,
        "CREATE TABLE b(x int); BEGIN",
        "INSERT INTO b VALUES (1) RETURNING x",
        Command::Stop { run_id: 1 },
        false,
    )
    .await;
    assert!(complete(&seen, 1), "{seen:?}");
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::Transaction {
                state: TxnState::Idle | TxnState::Failed,
                ..
            } | Event::TransactionLost { .. }
        )),
        "{seen:?}"
    );
    let ev = r.events();
    for (run_id, sql, rows) in [
        (2, "SELECT x FROM b", 1),
        (3, "ROLLBACK; SELECT x FROM b", 0),
    ] {
        r.send(run_cmd(run_id, sql, None));
        let (next, n) = until_event(
            &ev,
            |e| matches!(e, Event::RunDone { run_id: r } if *r == run_id),
        )
        .await;
        assert_eq!(n, rows, "{sql}: {next:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_of_a_returning_write_in_a_sqlite_block_keeps_the_block() {
    let fx = fixture("CREATE TABLE t(x);", "");
    a_late_stop_leaves_the_block_open(spec(&fx, "lite")).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_of_a_returning_write_in_a_postgres_block_keeps_the_block() {
    let (_db, _dir, spec) = pg_spec("").await;
    a_late_stop_leaves_the_block_open(spec).await;
}

/// The news of every `AfterStop` in `seen`.
fn stop_news(seen: &[Event]) -> Vec<StopNews> {
    let news = |e: &Event| {
        if let Event::AfterStop { news, .. } = e {
            Some(*news)
        } else {
            None
        }
    };
    seen.iter().filter_map(news).collect()
}

/// A block with one earlier insert and a write whose rows take about `rows` kB at the relay's
/// `speed`, stopped at its pause with a reading time of 500 ms.
struct SlowBlock {
    db: dbento_testkit::PgDb,
    _dir: tempfile::TempDir,
    r: Runner,
    ev: Receiver<Event>,
}
async fn slow_block(speed: usize, rows: u32) -> SlowBlock {
    let (db, dir, spec) = slow_pg_spec(speed).await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(v text)")
        .await
        .unwrap();
    let tuning = RunnerTuning {
        first_rows: 1,
        stop_reads: Duration::from_millis(500),
        ..RunnerTuning::default()
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    let sql = format!(
        "BEGIN; INSERT INTO t VALUES ('earlier'); \
         INSERT INTO t SELECT repeat('x', 1000) FROM generate_series(1, {rows}) RETURNING v"
    );
    r.send(run_cmd(1, &sql, None));
    until_event(&ev, |e| matches!(e, Event::Paused { .. })).await;
    r.send(Command::Stop { run_id: 1 });
    SlowBlock {
        db,
        _dir: dir,
        r,
        ev,
    }
}
impl SlowBlock {
    /// The events up to one that `stop` accepts. A lost session is given up only after the
    /// drain's cap and the cancel's wait, so each event has a minute.
    async fn until(&self, stop: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut seen = Vec::new();
        loop {
            let e = tokio::time::timeout(Duration::from_secs(60), self.ev.recv())
                .await
                .expect("an event within a minute")
                .expect("the runner lives");
            let done = stop(&e);
            seen.push(e);
            if done {
                return seen;
            }
        }
    }
    async fn overdue(&self) -> Vec<Event> {
        self.until(|e| matches!(e, Event::AfterStop { .. })).await
    }
    async fn done(&self) -> Vec<Event> {
        self.until(|e| matches!(e, Event::RunDone { run_id: 1 }))
            .await
    }
    async fn saved(&self) -> Option<String> {
        let count = self.db.scalar("SELECT count(*) FROM t");
        tokio::time::timeout(Duration::from_secs(30), count)
            .await
            .expect("the count within 30 s")
    }
}

fn last_end(seen: &[Event]) -> &StatementEnd {
    let ends = seen.iter().rev().find_map(|e| {
        if let Event::StatementDone { end, .. } = e {
            Some(end)
        } else {
            None
        }
    });
    ends.expect("a statement ended")
}

/// Cutting the write could lose what the block did before it, so its rows are read however long
/// that takes, and an impatient second Stop changes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_keeps_an_open_block_past_its_time() {
    let b = slow_block(2_000_000, 6_000).await;
    b.r.send(Command::Stop { run_id: 1 });
    let mut seen = b.overdue().await;
    assert_eq!(stop_news(&seen), [StopNews::Overdue { open: true }]);
    seen.extend(b.done().await);
    let end = last_end(&seen);
    assert!(rows_dropped(end), "{end:?}");
    let ran = StopNews::Dropped {
        returned: Some(6_000),
        state: TxnState::Open,
    };
    assert_eq!(stop_news(&seen), [StopNews::Overdue { open: true }, ran]);
    b.r.send(Command::Commit);
    b.until(|e| {
        matches!(
            e,
            Event::Transaction {
                state: TxnState::Idle,
                ..
            }
        )
    })
    .await;
    assert_eq!(b.saved().await.as_deref(), Some("6001"));
}

/// A Stop sent before the mark but left unread behind a Commit is no answer to it.
#[tokio::test(flavor = "multi_thread")]
async fn an_early_stop_behind_a_commit_does_not_cut_at_the_mark() {
    let b = slow_block(2_000_000, 6_000).await;
    b.r.send(Command::Commit);
    b.r.send(Command::Stop { run_id: 1 });
    let mut seen = b.overdue().await;
    seen.extend(b.done().await);
    assert!(rows_dropped(last_end(&seen)), "{:?}", last_end(&seen));
    b.r.send(run_cmd(2, "SELECT 1", None));
    b.until(|e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert_eq!(b.saved().await.as_deref(), Some("6001"));
}

/// Past the mark the user has been told, so a further Stop ends the statement. The link is too
/// slow to drain, so the session and its block are lost, and a waiting Commit is told so.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_second_stop_cuts_and_tells_the_loss() {
    let cut = |commit: bool| async move {
        let b = slow_block(200_000, 40_000).await;
        if commit {
            b.r.send(Command::Commit);
        }
        b.overdue().await;
        let asked = std::time::Instant::now();
        b.r.send(Command::Stop { run_id: 1 });
        let ended = b.until(|e| matches!(e, Event::StatementDone { .. })).await;
        assert!(asked.elapsed() < Duration::from_secs(5), "cut at once");
        assert!(
            matches!(
                last_end(&ended),
                StatementEnd::Stopped {
                    reason: StopReason::User,
                    ..
                }
            ),
            "{:?}",
            last_end(&ended)
        );
        let seen = b.done().await;
        let lost = |e: &Event| {
            matches!(
                e,
                Event::TransactionLost {
                    statements: 3 | 2,
                    ..
                }
            )
        };
        assert!(seen.iter().any(lost), "{seen:?}");
        assert_eq!(stop_news(&seen), [], "no block is left to hold it");
        let refused = |e: &&Event| matches!(e, Event::TransactionFailed { .. });
        assert_eq!(seen.iter().filter(refused).count(), usize::from(commit));
        assert_eq!(b.saved().await.as_deref(), Some("0"));
        b
    };
    // Dropping a container blocks this thread and swallows a wake meant for the other half, so
    // both live until both are done.
    let _both = tokio::join!(cut(false), cut(true));
}

/// A drain that ends in time keeps the session, yet the Commit agreed to a whole statement.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_refuses_a_waiting_commit_though_the_block_survives() {
    let b = slow_block(2_000_000, 8_000).await;
    b.r.send(Command::Commit);
    // Queued behind the Commit, it must neither be lost nor run before the refusal.
    b.r.send(run_cmd(2, "SELECT count(*) FROM t", None));
    b.overdue().await;
    b.r.send(Command::Stop { run_id: 1 });
    let seen = b.done().await;
    let said: Vec<_> = (seen.iter())
        .filter_map(|e| {
            if let Event::TransactionFailed { message, .. } = e {
                Some(message.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(said, [dbento_app::runner::NOT_COMMITTED], "{seen:?}");
    b.until(|e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert_eq!(b.saved().await.as_deref(), Some("0"), "still uncommitted");
}

/// The settle reads the write's last rows, so the open block holds all of it. The tab hears so,
/// and only the user's own Commit saves it.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_stop_that_leaves_the_block_open_says_that_it_may_hold_the_write() {
    let b = slow_block(2_000_000, 8_000).await;
    b.overdue().await;
    b.r.send(Command::Stop { run_id: 1 });
    let seen = b.done().await;
    assert!(matches!(last_end(&seen), StatementEnd::Stopped { .. }));
    assert_eq!(stop_news(&seen), [StopNews::Held], "{seen:?}");
    assert_eq!(b.saved().await.as_deref(), Some("0"), "nothing commits it");
    b.r.send(Command::Commit);
    let idle =
        |e: &Event| matches!(e, Event::Transaction { state, .. } if *state == TxnState::Idle);
    b.until(idle).await;
    assert_eq!(
        b.saved().await.as_deref(),
        Some("8001"),
        "it held the write"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_past_the_mark_ends_a_write_a_commit_waits_for() {
    let b = slow_block(200_000, 20_000).await;
    b.r.send(Command::Commit);
    b.overdue().await;
    b.r.send(Command::Close);
    let seen = b.until(|e| matches!(e, Event::StatementDone { .. })).await;
    assert!(
        matches!(
            last_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::Closed,
                ..
            }
        ),
        "{:?}",
        last_end(&seen)
    );
}

/// The block is unwanted, so nothing is lost by cutting the write that keeps it waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_roll_back_keeps_the_time_limit() {
    let b = slow_block(2_000_000, 8_000).await;
    b.r.send(Command::Rollback);
    let seen = b.done().await;
    assert!(
        matches!(last_end(&seen), StatementEnd::Stopped { .. }),
        "{:?}",
        last_end(&seen)
    );
    assert_eq!(stop_news(&seen), []);
    assert_eq!(b.saved().await.as_deref(), Some("0"));
}
