//! Truncation policy, settling, reconnecting, and the panic path of the runner.
use crate::support::{
    MANY, fixture, here, my_spec, next_event, pg_spec, prod_cmd, run_cmd, spec, until_event,
};
use dbento_app::runner::{
    Command, Event, RunnerTuning, SessionSlot, StatementEnd, guarded, spawn_tuned,
};
use dbento_app::txn::WRITE_UNCONFIRMED;
use dbento_core::{Engine, ExecuteError, Unguarded, WriteQuestion};
use std::sync::Arc;
use std::time::Duration;

const SLOW: &str = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300)";
const DIV: &str = "SELECT 1 / (x - 3000) FROM generate_series(1, 5000) x";
fn tuning() -> RunnerTuning {
    RunnerTuning {
        idle_complete: Duration::from_secs(60),
        park_at_cap: Duration::from_millis(200),
        ..Default::default()
    }
}
fn has(seen: &[Event], f: impl Fn(&Event) -> bool) -> bool {
    seen.iter().any(f)
}
async fn run_done(ev: &async_channel::Receiver<Event>, id: u64) -> Vec<Event> {
    until_event(
        ev,
        |e| matches!(e, Event::RunDone { run_id } if *run_id == id),
    )
    .await
    .0
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_short_read_only_result_disconnects_and_the_next_run_reconnects() {
    let fx = fixture("", "read_only = true");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(1000)));
    let seen = run_done(&ev, 1).await;
    assert!(has(&seen, |e| matches!(
        e,
        Event::StatementDone {
            end: StatementEnd::Truncated(_),
            ..
        }
    )));
    assert!(
        has(&seen, |e| matches!(e, Event::Disconnected { .. })),
        "{seen:?}"
    );
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    assert!(matches!(
        next_event(&ev).await,
        Event::Connected {
            read_only: true,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_parked_read_only_stream_disconnects() {
    let fx = fixture("", "read_only = true");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(10_000)));
    until_event(&ev, |e| matches!(e, Event::Paused { .. })).await;
    r.send(Command::Stop { run_id: 1 });
    assert!(has(&run_done(&ev, 1).await, |e| matches!(
        e,
        Event::Disconnected { .. }
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_write_session_settles_and_survives_a_cut_short_result() {
    let fx = fixture("", "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(run_cmd(1, MANY, Some(1000)));
    let seen = run_done(&ev, 1).await;
    assert!(
        has(&seen, |e| matches!(e, Event::Settling { run_id: 1 })),
        "{seen:?}"
    );
    assert!(!has(&seen, |e| matches!(
        e,
        Event::Disconnected { .. } | Event::SettleFailed { .. }
    )));
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    assert!(
        matches!(next_event(&ev).await, Event::Executing { run_id: 2, .. }),
        "no reconnect"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_error_is_reported() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, DIV, Some(10)));
    let seen = run_done(&ev, 1).await;
    assert!(
        has(
            &seen,
            |e| matches!(e, Event::SettleFailed { message, .. } if message.contains("division by zero"))
        ),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_stops_a_drain_and_keeps_the_session() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, SLOW, Some(1)));
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("not connected")
    };
    until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
    cancel.cancel();
    let seen = run_done(&ev, 1).await;
    assert!(
        has(
            &seen,
            |e| matches!(e, Event::SettleFailed { message, .. } if message.contains("cancelled"))
        ),
        "{seen:?}"
    );
    r.send(run_cmd(2, "SELECT 1", Some(10)));
    assert!(
        matches!(next_event(&ev).await, Event::Executing { run_id: 2, .. }),
        "no reconnect"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_past_the_cap_disconnects() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, SLOW, Some(1)));
    let seen = run_done(&ev, 1).await;
    stopped_at_the_cap(&seen, 1, &ExecuteError::StoppedAtDrainCap.to_string());
    r.send(run_cmd(2, "SELECT 1", Some(10)));
    assert!(matches!(next_event(&ev).await, Event::Connected { .. }));
}

/// Asserts that run `id` reported statement 0 stopped at the drain cap exactly once, in the
/// words of `text`, and that the closed session gives the same reason.
fn stopped_at_the_cap(seen: &[Event], id: u64, text: &str) {
    assert_eq!(settle_failures(seen, id), [(Some(0), text)], "{seen:?}");
    let reasons: Vec<&str> = seen
        .iter()
        .filter_map(|e| {
            if let Event::Disconnected { reason } = e {
                Some(reason.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(reasons, [text], "{seen:?}");
}

/// A MySQL write outside a transactional engine outlives the stop, so neither the report nor
/// the reason may claim a rollback, whether the cut statement was the last one or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_drain_past_the_cap_never_promises_a_rollback() {
    let slow = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
                SELECT REPEAT('x', 20000), SLEEP(0.1) FROM r";
    let text = ExecuteError::StoppedAtDrainCap.message_for(Engine::Mysql);
    assert!(text.contains("may have kept"), "{text}");
    for (label, db) in dbento_testkit::my_matrix().await {
        eprintln!("{label}");
        for sql in [slow.to_owned(), format!("{slow}; SELECT 1")] {
            let (_dir, spec) = my_spec(&db, "");
            let r = spawn_tuned(&here(), spec, tuning());
            let ev = r.events();
            r.send(run_cmd(1, &sql, Some(1)));
            stopped_at_the_cap(&run_done(&ev, 1).await, 1, &text);
        }
    }
}

/// The procedure's row was committed before the stop, so no report of it may say otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_call_stopped_at_the_cap_is_never_called_rolled_back() {
    for (label, db) in dbento_testkit::my_matrix().await {
        db.scalar("CREATE TABLE t (id INT) ENGINE=InnoDB").await;
        db.scalar(
            "CREATE PROCEDURE p_slow() BEGIN INSERT INTO t VALUES (1); \
             WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
             SELECT REPEAT('x', 20000), SLEEP(0.1) FROM r; END",
        )
        .await;
        let (_dir, spec) = my_spec(&db, "");
        let r = spawn_tuned(&here(), spec, tuning());
        let ev = r.events();
        r.send(run_cmd(1, "CALL p_slow()", Some(1)));
        let seen = run_done(&ev, 1).await;
        let failed = settle_failures(&seen, 1);
        assert!(
            matches!(failed[..], [(Some(0), text)] if text.contains("may have been saved")),
            "{label}: {failed:?}"
        );
        let reason = seen.iter().find_map(|e| {
            if let Event::Disconnected { reason } = e {
                Some(reason.as_str())
            } else {
                None
            }
        });
        let reason = reason.expect("the session closed");
        assert!(
            reason.contains("when the row limit was hit"),
            "{label}: {reason}"
        );
        for said in [failed[0].1, reason] {
            assert!(!said.contains("rolled back"), "{label}: {said}");
        }
        let saved = db.scalar("SELECT COUNT(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("1"), "{label}");
    }
}

/// The statement and message of every settle failure in `seen`, all of them run `id`'s own.
fn settle_failures(seen: &[Event], id: u64) -> Vec<(Option<usize>, &str)> {
    seen.iter()
        .filter_map(|e| {
            let Event::SettleFailed {
                run_id,
                stmt,
                message,
            } = e
            else {
                return None;
            };
            assert_eq!(*run_id, Some(id), "{seen:?}");
            Some((*stmt, message.as_str()))
        })
        .collect()
}

// Row 11 proves the cut before the failing row is reached, so no timing decides these.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_error_names_the_one_cut_statement_not_the_last_one() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(x int)")
        .await
        .unwrap();
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    let cut = "SELECT generate_series(1, 5000)";
    for (id, sql, blamed) in [
        (1, format!("BEGIN; {DIV}; COMMIT; SELECT 1"), &[Some(1)][..]),
        // The script undoes the failed read itself, so its error is no news.
        (
            2,
            format!("BEGIN; SAVEPOINT a; {DIV}; ROLLBACK TO a; INSERT INTO t VALUES (3); COMMIT"),
            &[],
        ),
        (3, format!("BEGIN; {cut}; {DIV}; COMMIT; SELECT 1"), &[None]),
        (
            4,
            format!("BEGIN; SAVEPOINT a; {DIV}; COMMIT; SELECT 1"),
            &[Some(2)],
        ),
    ] {
        r.send(run_cmd(id, &sql, Some(10)));
        let seen = run_done(&ev, id).await;
        let failures = settle_failures(&seen, id);
        let stmts: Vec<_> = failures.iter().map(|(stmt, _)| *stmt).collect();
        assert_eq!(stmts, blamed, "{sql}: {seen:?}");
        assert!(
            failures.iter().all(|(_, m)| m.contains("division by zero")),
            "{sql}: {seen:?}"
        );
    }
    let saved = db.scalar("SELECT count(*) FROM t WHERE x = 3").await;
    assert_eq!(saved.as_deref(), Some("1"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_past_the_cap_is_blamed_on_the_cut_statement_not_the_next_one() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, &format!("{SLOW}; SELECT 1"), Some(1)));
    let seen = run_done(&ev, 1).await;
    let stopped = ExecuteError::StoppedAtDrainCap.to_string();
    assert_eq!(
        settle_failures(&seen, 1),
        [(Some(0), stopped.as_str())],
        "{seen:?}"
    );
    assert!(
        has(
            &seen,
            |e| matches!(e, Event::Disconnected { reason } if *reason == stopped)
        ),
        "{seen:?}"
    );
    assert!(
        !has(&seen, |e| matches!(
            e,
            Event::Executing { stmt: 1, .. } | Event::StatementDone { stmt: 1, .. }
        )),
        "the second statement never ran: {seen:?}"
    );
}

/// Rows cut by the row limit while their commit still runs: the deferred trigger swallows the
/// drain cap's cancel, so the session closes before the write is confirmed. It sleeps in
/// one go, since a cancel between two sleeps would stop the write.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_write_that_outlives_the_drain_cap_says_it_may_have_been_saved() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE t(v text); \
             CREATE FUNCTION linger() RETURNS trigger LANGUAGE plpgsql AS $$ \
             DECLARE until timestamptz := clock_timestamp() + interval '16 s'; BEGIN \
               WHILE clock_timestamp() < until LOOP \
                 BEGIN PERFORM pg_sleep(greatest(0, \
                   extract(epoch FROM until - clock_timestamp())::float8)); \
                 EXCEPTION WHEN query_canceled THEN NULL; END; \
               END LOOP; \
               RETURN NULL; END $$; \
             CREATE CONSTRAINT TRIGGER lingers AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW WHEN (NEW.v LIKE 'last%') EXECUTE FUNCTION linger()",
        )
        .await
        .unwrap();
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(
        1,
        "INSERT INTO t SELECT CASE WHEN i = 5 THEN 'last' ELSE '' END || repeat('x', 10000) \
         FROM generate_series(1, 5) i RETURNING v; \
         INSERT INTO t VALUES ('second')",
        Some(1),
    ));
    let seen = run_done(&ev, 1).await;
    let failed = seen.iter().position(
        |e| matches!(e, Event::SettleFailed { message, .. } if message == WRITE_UNCONFIRMED),
    );
    let closed = seen
        .iter()
        .position(|e| matches!(e, Event::Disconnected { reason } if reason == WRITE_UNCONFIRMED));
    assert!(
        matches!((failed, closed), (Some(f), Some(c)) if f < c),
        "{seen:?}"
    );
    assert!(
        !has(&seen, |e| matches!(
            e,
            Event::Executing { stmt: 1, .. }
                | Event::StatementStarted { stmt: 1, .. }
                | Event::StatementDone { stmt: 1, .. }
        )),
        "the second statement neither runs nor takes the blame: {seen:?}"
    );
    assert!(
        !has(&seen, |e| matches!(
            e,
            Event::TransactionLost { .. } | Event::TransactionFailed { .. }
        )),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_postgres_cut_leaves_no_open_transaction() {
    let (db, _dir, spec) = pg_spec("read_only = true").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(
        1,
        "SELECT x FROM generate_series(1, 100000) x",
        Some(10),
    ));
    assert!(has(&run_done(&ev, 1).await, |e| matches!(
        e,
        Event::Disconnected { .. }
    )));
    let open = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'dbento' AND datname = current_database() AND state LIKE 'idle in transaction%'";
    assert_eq!(db.scalar(open).await.as_deref(), Some("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_idle_connection_disconnects_without_a_run_and_the_next_run_reconnects() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, "SELECT 1", Some(10)));
    run_done(&ev, 1).await;
    db.scalar("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = 'dbento' AND datname = current_database()").await;
    // No command is sent: the idle runner must notice the dead session by itself.
    assert!(matches!(next_event(&ev).await, Event::Disconnected { .. }));
    r.send(run_cmd(2, "SELECT 1", Some(10)));
    let seen = run_done(&ev, 2).await;
    assert!(matches!(seen[0], Event::Connected { .. }), "{seen:?}");
    assert!(has(&seen, |e| matches!(
        e,
        Event::StatementDone {
            end: StatementEnd::Complete(_),
            ..
        }
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_closes_the_session_it_held() {
    let fx = fixture("", "");
    let conn = fx.ws.declared("lite").unwrap();
    let session = dbento_core::connect(&fx.ws, conn, None, Default::default())
        .await
        .unwrap();
    let slot: SessionSlot = Arc::new(tokio::sync::Mutex::new(Some(session)));
    let (tx, rx) = async_channel::bounded(4);
    let held = Arc::clone(&slot);
    guarded(
        async move {
            let _guard = held.lock().await;
            panic!("boom")
        },
        Arc::clone(&slot),
        tx,
    )
    .await;
    assert!(
        slot.lock().await.is_none(),
        "the session was taken and closed"
    );
    assert!(matches!(rx.recv().await.unwrap(), Event::Stopped { .. }));
}

// The UPDATE's prepare already settled the truncated SELECT, so nothing is left to drain.
#[tokio::test(flavor = "multi_thread")]
async fn a_skipped_last_statement_after_a_truncated_one_does_not_settle() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(run_cmd(
        1,
        &format!("{MANY}; UPDATE t SET x = 0"),
        Some(1000),
    ));
    until_event(&ev, |e| {
        matches!(
            e,
            Event::NeedsConfirm {
                run_id: 1,
                stmt: 1,
                ..
            }
        )
    })
    .await;
    r.send(Command::Skip { run_id: 1, stmt: 1 });
    let seen = run_done(&ev, 1).await;
    assert!(
        has(&seen, |e| matches!(
            e,
            Event::StatementDone {
                stmt: 1,
                end: StatementEnd::Skipped,
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        !has(&seen, |e| matches!(e, Event::Settling { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_truncated_write_whose_commit_fails_is_reported() {
    let (db, _dir, spec) = pg_spec("").await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE p(a int PRIMARY KEY);
             CREATE TABLE c(a int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        )
        .await
        .unwrap();
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    // No parent row exists, so the commit after the cut-short result fails its deferred check.
    r.send(run_cmd(
        1,
        "INSERT INTO c SELECT generate_series(1, 100) RETURNING a",
        Some(10),
    ));
    let seen = run_done(&ev, 1).await;
    assert!(
        has(
            &seen,
            |e| matches!(e, Event::SettleFailed { message, .. } if message.contains("23503"))
        ),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_stop_at_the_write_confirmation_skips_it_and_keeps_the_session() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    let script = "CREATE TEMP TABLE t AS SELECT 1 AS x; UPDATE t SET x = 0; SELECT 5";
    r.send(run_cmd(1, script, Some(10)));
    until_event(&ev, |e| matches!(e, Event::NeedsConfirm { stmt: 1, .. })).await;
    r.send(Command::Stop { run_id: 1 });
    let seen = run_done(&ev, 1).await;
    assert!(
        has(&seen, |e| matches!(
            e,
            Event::StatementDone {
                stmt: 1,
                end: StatementEnd::Skipped,
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(!has(&seen, |e| matches!(
        e,
        Event::Executing { stmt: 2, .. } | Event::Disconnected { .. } | Event::SettleFailed { .. }
    )));
    // The temp table lives only in this session, so finding it unchanged proves both the
    // session was kept and the UPDATE never ran.
    r.send(run_cmd(2, "SELECT x FROM t WHERE x = 1", Some(10)));
    let (seen, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert!(
        !has(&seen, |e| matches!(e, Event::Connected { .. })),
        "{seen:?}"
    );
    assert_eq!(rows, 1, "{seen:?}");
}

const SET: &str = "SET search_path TO public";
const CUT: &str = "SELECT x FROM generate_series(1, 100000) x";

/// Sends `run_id` after a reopen that lost a SET: it is refused without a session or a
/// statement, and the run after it opens and returns its row.
async fn refused_then_proceeds(
    r: &dbento_app::runner::Runner,
    ev: &async_channel::Receiver<Event>,
    id: u64,
) {
    r.send(run_cmd(id, "SELECT 1", Some(10)));
    let seen = run_done(ev, id).await;
    assert!(
        has(
            &seen,
            |e| matches!(e, Event::SettingsLost { run_id } if *run_id == id)
        ),
        "{seen:?}"
    );
    assert!(
        !has(&seen, |e| matches!(
            e,
            Event::Connected { .. } | Event::Executing { .. } | Event::StatementStarted { .. }
        )),
        "{seen:?}"
    );
    r.send(run_cmd(id + 1, "SELECT 1", Some(10)));
    let (seen, rows) = until_event(
        ev,
        |e| matches!(e, Event::RunDone { run_id } if *run_id == id + 1),
    )
    .await;
    assert!(
        !has(&seen, |e| matches!(e, Event::SettingsLost { .. })),
        "{seen:?}"
    );
    assert_eq!(rows, 1, "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_cut_after_a_set_refuses_the_next_run_once() {
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, SET, Some(10)));
    run_done(&ev, 1).await;
    r.send(run_cmd(2, CUT, Some(10)));
    assert!(has(&run_done(&ev, 2).await, |e| matches!(
        e,
        Event::Disconnected { .. }
    )));
    refused_then_proceeds(&r, &ev, 3).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_cut_without_a_set_reconnects_silently() {
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, CUT, Some(10)));
    assert!(has(&run_done(&ev, 1).await, |e| matches!(
        e,
        Event::Disconnected { .. }
    )));
    r.send(run_cmd(2, "SELECT 1", Some(10)));
    let (seen, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
    assert!(
        !has(&seen, |e| matches!(e, Event::SettingsLost { .. })),
        "{seen:?}"
    );
    assert_eq!(rows, 1, "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_idle_connection_after_a_set_refuses_the_next_run_once() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, SET, Some(10)));
    run_done(&ev, 1).await;
    db.scalar("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = 'dbento' AND datname = current_database()").await;
    assert!(matches!(next_event(&ev).await, Event::Disconnected { .. }));
    refused_then_proceeds(&r, &ev, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drain_past_the_cap_after_a_set_refuses_the_next_run_once() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    r.send(run_cmd(1, SET, Some(10)));
    run_done(&ev, 1).await;
    r.send(run_cmd(2, SLOW, Some(1)));
    assert!(has(&run_done(&ev, 2).await, |e| matches!(
        e,
        Event::Disconnected { reason } if reason.contains("rolled back")
    )));
    refused_then_proceeds(&r, &ev, 3).await;
}

// Each run after a change says where the session is now: a schema off the configured one,
// then nothing once the search path is back.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_moves_the_search_path_reports_the_schema() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_tuned(&here(), spec, tuning());
    let ev = r.events();
    let moved = |seen: &[Event]| {
        seen.iter().find_map(|e| match e {
            Event::SettingsChanged { database } => Some(database.clone()),
            Event::Connected { .. }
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
            | Event::CountDone { .. } => None,
        })
    };
    r.send(run_cmd(1, "SELECT 1", Some(10)));
    assert_eq!(
        moved(&run_done(&ev, 1).await),
        None,
        "no change, no question"
    );
    let to = "CREATE SCHEMA IF NOT EXISTS curdb_runner; SET search_path TO curdb_runner";
    r.send(run_cmd(2, to, Some(10)));
    assert_eq!(
        moved(&run_done(&ev, 2).await),
        Some(Some("schema: curdb_runner".to_owned()))
    );
    r.send(run_cmd(3, "RESET search_path", Some(10)));
    assert_eq!(moved(&run_done(&ev, 3).await), Some(None));
}

#[test]
fn the_database_label_names_what_moved() {
    use dbento_app::runner::database_label;
    assert_eq!(database_label(Engine::Mysql, "analytics"), "db: analytics");
    assert_eq!(
        database_label(Engine::Surrealdb, "app/prod"),
        "ns/db: app/prod"
    );
    assert_eq!(database_label(Engine::Postgres, "audit"), "schema: audit");
}

const ROWS: &str = "CREATE TABLE t(x); INSERT INTO t VALUES (1), (2);";

/// The next question of run `id`: its statement, write question and unguarded kinds.
async fn asked(
    ev: &async_channel::Receiver<Event>,
    id: u64,
) -> (usize, Option<WriteQuestion>, Vec<Unguarded>) {
    let (mut seen, _) = until_event(
        ev,
        |e| matches!(e, Event::NeedsConfirm { run_id, .. } if *run_id == id),
    )
    .await;
    let Some(Event::NeedsConfirm {
        stmt, write, kinds, ..
    }) = seen.pop()
    else {
        panic!("{seen:?}")
    };
    (stmt, write, kinds)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_production_write_asks_with_its_question_and_skip_runs_nothing() {
    let fx = fixture(ROWS, "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(prod_cmd(1, "UPDATE t SET x = 9 WHERE x = 1"));
    let (stmt, write, kinds) = asked(&ev, 1).await;
    assert_eq!((stmt, kinds), (0, vec![]));
    assert_eq!(write, Some(WriteQuestion::new("UPDATE", false)));
    r.send(Command::Skip { run_id: 1, stmt: 0 });
    run_done(&ev, 1).await;
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE x = 9"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_and_writes_off_production_never_ask() {
    let fx = fixture(ROWS, "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(prod_cmd(1, "SELECT x FROM t"));
    let seen = run_done(&ev, 1).await;
    assert!(
        !has(&seen, |e| matches!(e, Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    r.send(run_cmd(2, "UPDATE t SET x = 9 WHERE x = 1", None));
    let seen = run_done(&ev, 2).await;
    assert!(
        !has(&seen, |e| matches!(e, Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE x = 9"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_all_answers_the_rest_but_an_unguarded_statement_still_asks() {
    let fx = fixture(ROWS, "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(prod_cmd(
        1,
        "UPDATE t SET x = 9 WHERE x = 1; INSERT INTO t VALUES (3); DELETE FROM t",
    ));
    let (stmt, write, _) = asked(&ev, 1).await;
    assert_eq!(stmt, 0);
    assert!(write.is_some());
    r.send(Command::ConfirmAll { run_id: 1, stmt: 0 });
    // The INSERT runs unasked; the DELETE without WHERE asks once, still carrying its write.
    let (stmt, write, kinds) = asked(&ev, 1).await;
    assert_eq!(stmt, 2);
    assert_eq!(kinds, [Unguarded::DeleteWithoutWhere]);
    assert_eq!(write, Some(WriteQuestion::new("DELETE", false)));
    r.send(Command::Skip { run_id: 1, stmt: 2 });
    run_done(&ev, 1).await;
    assert_eq!(fx.count("SELECT count(*) FROM t"), 3);
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE x = 9"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn run_all_lasts_only_for_its_run() {
    let fx = fixture(ROWS, "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(prod_cmd(1, "UPDATE t SET x = 9 WHERE x = 1"));
    asked(&ev, 1).await;
    r.send(Command::ConfirmAll { run_id: 1, stmt: 0 });
    run_done(&ev, 1).await;
    r.send(prod_cmd(2, "UPDATE t SET x = 8 WHERE x = 2"));
    let (stmt, write, _) = asked(&ev, 2).await;
    assert_eq!((stmt, write.is_some()), (0, true));
    r.send(Command::Skip { run_id: 2, stmt: 0 });
    run_done(&ev, 2).await;
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE x = 8"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_session_never_asks_on_production() {
    let fx = fixture(ROWS, "read_only = true");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), tuning());
    let ev = r.events();
    r.send(prod_cmd(1, "UPDATE t SET x = 9 WHERE x = 1"));
    let seen = run_done(&ev, 1).await;
    assert!(
        !has(&seen, |e| matches!(e, Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    assert!(has(&seen, |e| matches!(
        e,
        Event::StatementDone {
            end: StatementEnd::Failed(_),
            ..
        }
    )));
}
