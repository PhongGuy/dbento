//! Manual transactions through the runner: Dbento's own BEGIN, the report after each
//! statement, Commit and Roll back, and a declined prompt that opens nothing.
use crate::support::{
    MANY, fixture, here, manual_cmd, ms_spec, my_spec, next_event, pg_spec, relayed_pg_spec,
    run_cmd, spec, until_event,
};
use dbento_app::runner::{
    AppLimits, Command, Event, NOT_COMMITTED, Runner, RunnerTuning, StatementEnd, StopReason,
    spawn_on, spawn_tuned,
};
use dbento_app::txn::{
    COMMIT_UNCONFIRMED, COMMIT_UNCONFIRMED_REFUSED, TXN_UNDONE, TXN_UNSURE, WRITE_UNCONFIRMED,
    refused_text,
};
use dbento_core::{CancelHandle, ExecuteError, SessionOptions, TxnState};
use std::time::Duration;

const T: &str = "CREATE TABLE t(x);";

/// A table `t` whose rows make their COMMIT sleep.
const HELD_COMMIT: &str = "CREATE TABLE t(x int); \
     CREATE FUNCTION hold() RETURNS trigger LANGUAGE plpgsql AS \
     $$ BEGIN PERFORM pg_sleep(4); RETURN NULL; END $$; \
     CREATE CONSTRAINT TRIGGER holds AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
     FOR EACH ROW EXECUTE FUNCTION hold()";

async fn run_done(ev: &async_channel::Receiver<Event>, id: u64) -> Vec<Event> {
    until_event(
        ev,
        |e| matches!(e, Event::RunDone { run_id } if *run_id == id),
    )
    .await
    .0
}
fn reports(seen: &[Event]) -> Vec<(TxnState, u64)> {
    seen.iter()
        .filter_map(|e| {
            if let Event::Transaction {
                state, statements, ..
            } = e
            {
                Some((*state, *statements))
            } else {
                None
            }
        })
        .collect()
}
/// The next `Transaction` event as (state, statements, has a start), skipping others.
async fn next_report(ev: &async_channel::Receiver<Event>) -> (TxnState, u64, bool) {
    loop {
        if let Event::Transaction {
            state,
            statements,
            since,
        } = next_event(ev).await
        {
            return (state, statements, since.is_some());
        }
    }
}
/// Every `TransactionEnded` in `seen`, as (run_id, stmt).
fn ended(seen: &[Event]) -> Vec<(u64, usize)> {
    seen.iter()
        .filter_map(|e| {
            if let Event::TransactionEnded { run_id, stmt } = e {
                Some((*run_id, *stmt))
            } else {
                None
            }
        })
        .collect()
}
/// The statements of `seen` that began executing, in order.
fn executed(seen: &[Event]) -> Vec<usize> {
    seen.iter()
        .filter_map(|e| {
            if let Event::Executing { stmt, .. } = e {
                Some(*stmt)
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_mode_opens_before_the_first_statement_and_reports_after_the_run() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(
        1,
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
        false,
    ));
    let seen = run_done(&ev, 1).await;
    let n = seen.len();
    assert!(
        matches!(seen[n - 3], Event::StatementDone { stmt: 1, .. }),
        "{seen:?}"
    );
    assert!(
        matches!(
            seen[n - 2],
            Event::Transaction {
                state: TxnState::Open,
                statements: 2,
                since: Some(_)
            }
        ),
        "{seen:?}"
    );
    assert_eq!(
        reports(&seen),
        [(TxnState::Open, 1), (TxnState::Open, 2)],
        "one report per statement"
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM t"),
        0,
        "nothing is visible before Commit"
    );
    r.send(Command::Commit);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn roll_back_leaves_nothing_and_the_next_manual_run_opens_a_new_transaction() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", false));
    assert_eq!(reports(&run_done(&ev, 1).await), [(TxnState::Open, 1)]);
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
    r.send(manual_cmd(2, "INSERT INTO t VALUES (2)", false));
    assert_eq!(reports(&run_done(&ev, 2).await), [(TxnState::Open, 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_mode_reports_a_typed_begin_and_its_commit() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(1, "BEGIN; INSERT INTO t VALUES (1)", Some(1000)));
    assert_eq!(
        reports(&run_done(&ev, 1).await),
        [(TxnState::Open, 1), (TxnState::Open, 2)]
    );
    r.send(run_cmd(2, "COMMIT", Some(1000)));
    assert_eq!(reports(&run_done(&ev, 2).await), [(TxnState::Idle, 0)]);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_auto_run_on_an_idle_session_reports_nothing() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(
        1,
        "INSERT INTO t VALUES (1); SELECT x FROM t",
        Some(1000),
    ));
    assert!(reports(&run_done(&ev, 1).await).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_prompt_opens_no_transaction() {
    let fx = fixture(T, "color = \"red\"");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", true));
    until_event(&ev, |e| {
        matches!(
            e,
            Event::NeedsConfirm {
                run_id: 1,
                stmt: 0,
                ..
            }
        )
    })
    .await;
    r.send(Command::Skip { run_id: 1, stmt: 0 });
    assert!(reports(&run_done(&ev, 1).await).is_empty());
    // Had Dbento's BEGIN survived the skip, this run would leave the session Open and say so.
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    assert!(reports(&run_done(&ev, 2).await).is_empty());
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_with_nothing_open_fails_and_still_reports_idle() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(Command::Commit);
    let first = next_event(&ev).await;
    let Event::TransactionFailed {
        message,
        unknown: false,
    } = &first
    else {
        panic!("{first:?}")
    };
    assert!(!message.is_empty(), "the failure says why");
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_stops_a_parked_stream_then_commits() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    // Room past the default row cap, so the SELECT parks for a Pull rather than at its cap.
    r.send(Command::Run {
        run_id: 1,
        sql: format!("INSERT INTO t VALUES (1); {MANY}"),
        limits: AppLimits {
            max_rows: Some(10_000),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    });
    // The INSERT's report comes before the park, so the whole run's events are kept.
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Paused { run_id: 1, .. })).await;
    r.send(Command::Commit);
    seen.extend(run_done(&ev, 1).await);
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::StatementDone { stmt: 1, .. })),
        "{seen:?}"
    );
    // The INSERT reports when it ends; the cut SELECT only after the run's settle.
    assert_eq!(reports(&seen), [(TxnState::Open, 1), (TxnState::Open, 2)]);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

/// Inserts row 0 and then `rows` more, whose RETURNING pauses.
fn two_writes(rows: u64) -> String {
    format!(
        "INSERT INTO t VALUES (0); WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 \
         FROM r WHERE x < {rows}) INSERT INTO t SELECT x FROM r RETURNING x"
    )
}
/// Runs `sql` in Manual mode as run 1 until its last statement pauses.
async fn paused_run(
    r: &Runner,
    sql: &str,
    limits: AppLimits,
) -> (async_channel::Receiver<Event>, CancelHandle) {
    let ev = r.events();
    r.send(Command::Connect);
    let Event::Connected { cancel, .. } = next_event(&ev).await else {
        panic!("the runner did not connect first");
    };
    r.send(Command::Run {
        run_id: 1,
        sql: sql.into(),
        limits,
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    });
    pause_of(&ev, 1).await;
    (ev, cancel)
}
/// Waits for the pause of run `run_id`, failing at once if the run ends without one.
async fn pause_of(ev: &async_channel::Receiver<Event>, run_id: u64) {
    let (seen, _) = until_event(ev, |e| {
        matches!(e, Event::Paused { .. })
            || matches!(e, Event::RunDone { run_id: r } if *r == run_id)
    })
    .await;
    assert!(
        matches!(seen.last(), Some(Event::Paused { .. })),
        "{seen:?}"
    );
}
fn uncapped() -> AppLimits {
    AppLimits {
        max_rows: None,
        ..AppLimits::default()
    }
}
/// How the last statement of `seen` ended.
fn last_end(seen: &[Event]) -> &StatementEnd {
    seen.iter()
        .rev()
        .find_map(|e| {
            if let Event::StatementDone { end, .. } = e {
                Some(end)
            } else {
                None
            }
        })
        .unwrap_or_else(|| panic!("no statement ended: {seen:?}"))
}
/// Every word on a transaction that failed in `seen`, each marked unknown or not.
fn txn_failures(seen: &[Event]) -> Vec<(&str, bool)> {
    seen.iter()
        .filter_map(|e| {
            if let Event::TransactionFailed { message, unknown } = e {
                Some((message.as_str(), *unknown))
            } else {
                None
            }
        })
        .collect()
}
/// `seen` says once that the block is gone, in `text`, before the Idle report, which the tab
/// would read as a waiting Commit's success.
fn told_gone(seen: &[Event], text: &str, label: &str) {
    assert_eq!(
        txn_failures(seen),
        [(text, text == TXN_UNSURE)],
        "{label}: {seen:?}"
    );
    let told = seen
        .iter()
        .position(|e| matches!(e, Event::TransactionFailed { .. }));
    let (before, after) = seen.split_at(told.unwrap());
    assert!(
        !reports(before).iter().any(|r| r.0 == TxnState::Idle),
        "{label}: {seen:?}"
    );
    assert_eq!(
        reports(after).last(),
        Some(&(TxnState::Idle, 0)),
        "{label}: {seen:?}"
    );
}
/// Where in `seen` the waiting Commit was answered as not done.
fn refused_at(seen: &[Event]) -> Option<usize> {
    seen.iter().position(
        |e| matches!(e, Event::TransactionFailed { message, unknown: false } if message == NOT_COMMITTED),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_on_a_paused_write_reads_it_to_its_end_then_commits() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let (ev, _) = paused_run(&r, &two_writes(5000), uncapped()).await;
    r.send(Command::Commit);
    r.send(run_cmd(2, "SELECT 1", None));
    let seen = run_done(&ev, 1).await;
    assert!(
        matches!(last_end(&seen), StatementEnd::Complete(o) if o.rows == 5000),
        "{seen:?}"
    );
    // The Run queued behind the Commit neither replaced it nor was lost.
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(executed(&run_done(&ev, 2).await), [0]);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5001);
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_on_a_paused_write_past_its_row_cap_saves_every_row() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let limits = AppLimits {
        max_rows: Some(3000),
        ..AppLimits::default()
    };
    let (ev, _) = paused_run(&r, &two_writes(5000), limits).await;
    r.send(Command::Commit);
    let seen = run_done(&ev, 1).await;
    assert!(
        matches!(last_end(&seen), StatementEnd::Truncated(o) if o.rows == 3000),
        "{seen:?}"
    );
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5001);
}

#[tokio::test(flavor = "multi_thread")]
async fn roll_back_on_a_paused_write_reads_it_to_its_end_then_undoes_it() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let (ev, _) = paused_run(&r, &two_writes(5000), uncapped()).await;
    // The user stops the run first; the Stop alone reads the write to its end too, without rows.
    r.send(Command::Stop { run_id: 1 });
    r.send(Command::Rollback);
    let seen = run_done(&ev, 1).await;
    assert!(
        matches!(last_end(&seen), StatementEnd::Truncated(o) if o.rows < 5000 && o.truncated_by.is_none()),
        "{seen:?}"
    );
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_on_a_write_cut_by_the_memory_budget_still_runs() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let limits = AppLimits {
        max_result_bytes: BUDGET,
        ..uncapped()
    };
    let (ev, _) = paused_run(&r, &two_writes(50_000), limits).await;
    r.send(Command::Commit);
    let seen = run_done(&ev, 1).await;
    assert!(
        matches!(
            last_end(&seen),
            StatementEnd::Stopped {
                reason: StopReason::MemoryBudget,
                ..
            }
        ),
        "{seen:?}"
    );
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 50_001);
}
/// Room for the pause's batches of integers, not for 50,000 rows.
const BUDGET: u64 = 200_000;

/// SQLite undoes the whole block with a cancelled write, so its Idle must not reach the tab
/// before the refusal: the tab reads Idle as the Commit's success.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_on_a_cancelled_sqlite_write_is_refused_before_the_block_reads_idle() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let (ev, cancel) = paused_run(&r, &two_writes(200_000), uncapped()).await;
    r.send(Command::Commit);
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    r.send(run_cmd(2, "SELECT 1", None));
    let seen = run_done(&ev, 1).await;
    assert!(
        matches!(
            last_end(&seen),
            StatementEnd::Failed(ExecuteError::Cancelled)
        ),
        "{seen:?}"
    );
    told_gone(&seen, TXN_UNDONE, "a waiting commit");
    assert_eq!(executed(&run_done(&ev, 2).await), [0], "the Run still runs");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

/// On run 10 and up, creates `p()`, a MySQL-family CALL that writes a row, runs `then`, returns
/// 10,000 and fails after `pause` seconds. Unless `then` commits, the server keeps the block and its earlier row, so a Commit
/// would save half of what the user agreed to.
async fn late_failure(r: &Runner, pause: u32, then: &str) {
    let digits = "(SELECT 0 d UNION SELECT 1 UNION SELECT 2 UNION SELECT 3 UNION SELECT 4 \
                  UNION SELECT 5 UNION SELECT 6 UNION SELECT 7 UNION SELECT 8 UNION SELECT 9)";
    let ev = r.events();
    for (n, sql) in [
        "CREATE TABLE many(x INT)".to_owned(),
        format!(
            "INSERT INTO many SELECT a.d * 1000 + b.d * 100 + c.d * 10 + e.d \
             FROM {digits} a, {digits} b, {digits} c, {digits} e"
        ),
        format!(
            "DELIMITER //\nCREATE PROCEDURE p() BEGIN INSERT INTO t VALUES (1); {then} \
             SELECT x FROM many; DO SLEEP({pause}); \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'too late'; END //"
        ),
    ]
    .iter()
    .enumerate()
    {
        let run_id = 10 + n as u64;
        r.send(run_cmd(run_id, sql, None));
        let seen = run_done(&ev, run_id).await;
        assert!(
            matches!(last_end(&seen), StatementEnd::Complete(_)),
            "{seen:?}"
        );
    }
}
/// The Commit was refused in `seen` with the block and nothing of it saved, and Roll back
/// still ends the block.
async fn refused_and_open(r: &Runner, db: &dbento_testkit::MyDb, seen: &[Event], label: &str) {
    assert!(refused_at(seen).is_some(), "{label}: {seen:?}");
    assert_eq!(
        reports(seen).last().map(|(state, _)| *state),
        Some(TxnState::Open),
        "{label}: the block stays for the user: {seen:?}"
    );
    let saved = db.scalar("SELECT COUNT(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("0"), "{label}");
    r.send(Command::Rollback);
    assert_eq!(
        next_report(&r.events()).await,
        (TxnState::Idle, 0, false),
        "{label}"
    );
}
fn manual_call(run_id: u64, max_rows: Option<u64>) -> Command {
    Command::Run {
        run_id,
        sql: "INSERT INTO t VALUES (0); CALL p()".into(),
        limits: AppLimits {
            max_rows,
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    }
}

/// With a row cap the failure is only met in the settle.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waiting_on_a_write_that_fails_late_saves_nothing() {
    for (label, db, _dir, r) in my_runners().await {
        late_failure(&r, 0, "").await;
        let ev = r.events();
        for (run_id, max_rows) in [(20, None), (21, Some(3000))] {
            r.send(manual_call(run_id, max_rows));
            pause_of(&ev, run_id).await;
            r.send(Command::Commit);
            let seen = run_done(&ev, run_id).await;
            let label = format!("{label}, cap {max_rows:?}");
            assert_eq!(
                matches!(last_end(&seen), StatementEnd::Failed(_)),
                max_rows.is_none(),
                "{label}: {seen:?}"
            );
            refused_and_open(&r, &db, &seen, &label).await;
        }
    }
}

/// SQLite undoes the whole block with an interrupted write, met in its stream or in its execute.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_sqlite_write_says_the_block_was_undone() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let (ev, cancel) = paused_run(&r, &two_writes(200_000), uncapped()).await;
    r.send(Command::Stop { run_id: 1 });
    cancel.cancel();
    told_gone(&run_done(&ev, 1).await, TXN_UNDONE, "a paused write");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
    r.send(run_cmd(2, "INSERT INTO t VALUES (0)", None));
    run_done(&ev, 2).await;
    let long = "UPDATE t SET x = (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 \
                FROM r WHERE x < 100000000) SELECT count(*) FROM r) WHERE x = 0";
    r.send(manual_cmd(3, long, false));
    // A cancel before the first step would leave the block alone, and that step takes the lock.
    write_locked(&fx).await;
    r.send(Command::Stop { run_id: 3 });
    cancel.cancel();
    let seen = run_done(&ev, 3).await;
    assert_eq!(txn_failures(&seen), [(TXN_UNDONE, false)], "{seen:?}");
    assert_eq!(reports(&seen), [], "none had shown the block: {seen:?}");
    assert_eq!(fx.count("SELECT x FROM t"), 0, "the update was undone");
}

/// Waits up to 20 s until another connection holds the write lock of the fixture's file.
async fn write_locked(fx: &crate::support::Fx) {
    let probe = rusqlite::Connection::open(fx.dir.path().join("data/app.db")).unwrap();
    probe.busy_timeout(Duration::ZERO).unwrap();
    let held = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match probe.execute_batch("BEGIN IMMEDIATE; ROLLBACK") {
                Ok(()) => tokio::time::sleep(Duration::from_millis(5)).await,
                Err(e) => break e.sqlite_error_code(),
            }
        }
    })
    .await;
    let busy = Some(rusqlite::ErrorCode::DatabaseBusy);
    assert_eq!(held, Ok(busy), "the write never took the lock");
}

/// The user asked for the block to go, so its loss is no news.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_waiting_on_a_cancelled_sqlite_write_ends_without_a_failure() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let (ev, cancel) = paused_run(&r, &two_writes(200_000), uncapped()).await;
    r.send(Command::Rollback);
    cancel.cancel();
    r.send(run_cmd(2, "SELECT 1", None));
    let mut seen = run_done(&ev, 1).await;
    seen.extend(run_done(&ev, 2).await);
    assert_eq!(txn_failures(&seen), [], "{seen:?}");
    assert_eq!(
        reports(&seen).last(),
        Some(&(TxnState::Idle, 0)),
        "{seen:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_failure_that_took_the_block_says_so() {
    let fx = fixture("CREATE TABLE t(x UNIQUE);", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    for (n, sql) in [
        "INSERT INTO t VALUES (1)",
        "INSERT INTO t VALUES (1)",
        "BEGIN; INSERT INTO t VALUES (2); COMMIT",
        "BEGIN; INSERT INTO t VALUES (3); ROLLBACK",
        "BEGIN; INSERT INTO t VALUES (3); COMMIT; INSERT INTO t VALUES (1)",
        "BEGIN; INSERT INTO t VALUES (4); INSERT INTO t VALUES (1)",
    ]
    .into_iter()
    .enumerate()
    {
        let run_id = n as u64 + 1;
        r.send(run_cmd(run_id, sql, None));
        let seen = run_done(&ev, run_id).await;
        assert_eq!(txn_failures(&seen), [], "{sql}: {seen:?}");
        let failed = matches!(last_end(&seen), StatementEnd::Failed(_));
        assert_eq!(failed, sql.ends_with("(1)") && n > 0, "{sql}: {seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_commit_that_fails_says_the_block_was_undone() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(
        1,
        "CREATE TABLE u(x int UNIQUE DEFERRABLE INITIALLY DEFERRED); \
         BEGIN; INSERT INTO u VALUES (1), (1); COMMIT",
        None,
    ));
    told_gone(&run_done(&ev, 1).await, TXN_UNDONE, "a deferred check");
}

/// A COMMIT that the server stopped was rolled back, and the Commit button says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_commit_that_the_server_stopped_says_that_nothing_was_saved() {
    let (db, _dir, spec) = pg_spec("").await;
    let admin = db.admin().await;
    admin.batch_execute(HELD_COMMIT).await.unwrap();
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", false));
    run_done(&ev, 1).await;
    r.send(Command::Commit);
    sleeping_in(&db, "%COMMIT%").await;
    admin
        .batch_execute(
            "SELECT pg_cancel_backend(pid) FROM pg_stat_activity \
             WHERE application_name = 'dbento' AND datname = current_database()",
        )
        .await
        .unwrap();
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::TransactionFailed { .. })).await;
    assert_eq!(
        txn_failures(&seen),
        [(
            "the statement timed out; the transaction was rolled back, so nothing in it was saved",
            false
        )]
    );
    assert_eq!(next_report(&ev).await.0, TxnState::Idle);
    wait_scalar(&db, "SELECT count(*) FROM t", "0").await;
}

/// Waits 200 ms for a cancel's hang-up in place of a minute.
fn soon_unknown(options: &mut SessionOptions) {
    options.bounds.cancel_watch = Some(Duration::from_millis(200));
}

/// Nothing was open to lose, so whatever meets the end names the stop and no lost transaction.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_for_a_stop_never_speaks_of_a_lost_transaction() {
    const ENDED: &str = "the session is closed: an earlier stop could still arrive and hit what \
                         is sent next, so this was not sent and the session was ended; try again";
    for next in ["a manual run", "a run", "a lookup"] {
        let (db, _dir, spec, relay) = relayed_pg_spec().await;
        let holder = db.admin().await;
        holder
            .batch_execute("CREATE TABLE t(x int); SELECT pg_advisory_lock(42)")
            .await
            .unwrap();
        let tuning = RunnerTuning {
            options: soon_unknown,
            ..RunnerTuning::default()
        };
        let r = spawn_tuned(&here(), spec, tuning);
        let ev = r.events();
        r.send(run_cmd(1, "SELECT pg_advisory_xact_lock_shared(42)", None));
        let waits = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'dbento' \
                     AND datname = current_database() AND wait_event_type = 'Lock'";
        wait_scalar(&db, waits, "1").await;
        relay.swallow();
        r.cancel_handle().unwrap().cancel();
        relay.swallowed().await;
        relay.stop_swallowing();
        holder
            .batch_execute("SELECT pg_advisory_unlock(42)")
            .await
            .unwrap();
        run_done(&ev, 1).await;
        r.send(match next {
            "a manual run" => manual_cmd(2, "SELECT 1", false),
            "a run" => run_cmd(2, "SELECT 1", None),
            _ => Command::Target {
                rel: dbento_core::RelationRef::new("public", "t"),
            },
        });
        let (seen, _) = until_event(&ev, |e| matches!(e, Event::Disconnected { .. })).await;
        assert_eq!(disconnects(&seen), [ENDED], "{next}: {seen:?}");
        r.send(run_cmd(3, "SELECT 1", None));
        assert_eq!(
            executed(&run_done(&ev, 3).await),
            [0],
            "{next}: no new session"
        );
    }
}

/// The CALL committed the block itself before it failed, so nothing may claim a rollback.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_committed_and_then_failed_leaves_the_block_unsure() {
    for (label, db, _dir, r) in my_runners().await {
        late_failure(&r, 0, "COMMIT;").await;
        let ev = r.events();
        for (run_id, max_rows, commit) in
            [(20, None, true), (21, Some(3000), true), (22, None, false)]
        {
            r.send(manual_call(run_id, max_rows));
            pause_of(&ev, run_id).await;
            r.send(if commit {
                Command::Commit
            } else {
                Command::Stop { run_id }
            });
            let label = format!("{label}, cap {max_rows:?}, commit {commit}");
            told_gone(&run_done(&ev, run_id).await, TXN_UNSURE, &label);
        }
        let saved = db.scalar("SELECT COUNT(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("6"), "{label}");
    }
}

/// A CALL cut at its cap fails only in the run's own settle.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_call_that_took_the_block_says_so_when_it_settles() {
    for (label, _db, _dir, r) in my_runners().await {
        late_failure(&r, 0, "COMMIT;").await;
        r.send(manual_cmd(20, "INSERT INTO t VALUES (0); CALL p()", false));
        let seen = run_done(&r.events(), 20).await;
        let settled = seen
            .iter()
            .any(|e| matches!(e, Event::SettleFailed { stmt: Some(1), .. }));
        assert!(settled, "{label}: {seen:?}");
        told_gone(&seen, TXN_UNSURE, &label);
    }
}

/// The next statement's prepare finds the block gone before the CALL's failure is known, so the end
/// of the transaction is told with that failure and not as one that went well.
#[tokio::test(flavor = "multi_thread")]
async fn a_capped_call_that_fails_in_the_next_prepare_is_named_itself() {
    for (label, _db, _dir, r) in my_runners().await {
        late_failure(&r, 0, "COMMIT;").await;
        let sql = "INSERT INTO t VALUES (0); CALL p(); SELECT 5";
        r.send(manual_cmd(20, sql, false));
        let seen = run_done(&r.events(), 20).await;
        let named: Vec<_> = (seen.iter())
            .filter_map(|e| {
                if let Event::SettleFailed { stmt, message, .. } = e {
                    Some((*stmt, message.contains("too late")))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(named, [(Some(1), true)], "{label}: {seen:?}");
        assert!(!executed(&seen).contains(&2), "{label}: {seen:?}");
        told_gone(&seen, TXN_UNSURE, &label);
    }
}

/// The Commit came while the write read on by itself, so it is still queued when the read fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_queued_behind_a_failing_write_is_refused_too() {
    for (label, db, _dir, r) in my_runners().await {
        late_failure(&r, 3, "").await;
        drop(r);
        let (_dir, spec) = my_spec(&db, "");
        let tuning = RunnerTuning {
            idle_complete: Duration::from_millis(50),
            ..RunnerTuning::default()
        };
        let r = spawn_tuned(&here(), spec, tuning);
        let ev = r.events();
        r.send(manual_call(20, None));
        pause_of(&ev, 20).await;
        // Every row is in, so the runner waits in its read for the CALL's end.
        while let Ok(e) = tokio::time::timeout(Duration::from_millis(500), ev.recv()).await {
            assert!(matches!(e, Ok(Event::Batch { .. })), "{label}: {e:?}");
        }
        r.send(Command::Commit);
        let seen = run_done(&ev, 20).await;
        assert!(
            matches!(last_end(&seen), StatementEnd::Failed(_)),
            "{label}: {seen:?}"
        );
        refused_and_open(&r, &db, &seen, &label).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_at_its_row_cap_ends_the_park_then_commits() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    // The default limits, so the SELECT parks at its row cap waiting for a Fetch.
    r.send(manual_cmd(
        1,
        &format!("INSERT INTO t VALUES (1); {MANY}"),
        false,
    ));
    let (mut seen, _) =
        until_event(&ev, |e| matches!(e, Event::ParkedAtCap { run_id: 1, .. })).await;
    r.send(Command::Commit);
    seen.extend(run_done(&ev, 1).await);
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::StatementDone { stmt: 1, .. })),
        "{seen:?}"
    );
    assert_eq!(reports(&seen), [(TxnState::Open, 1), (TxnState::Open, 2)]);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
    // The runner is free again: a following run executes.
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    let ran = run_done(&ev, 2).await;
    assert!(
        ran.iter()
            .any(|e| matches!(e, Event::Executing { run_id: 2, .. })),
        "{ran:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_connection_loses_the_transaction_and_refuses_one_run() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(manual_cmd(
        1,
        "CREATE TABLE t(x int); INSERT INTO t VALUES (1)",
        false,
    ));
    assert_eq!(
        reports(&run_done(&ev, 1).await),
        [(TxnState::Open, 1), (TxnState::Open, 2)]
    );
    db.scalar("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = 'dbento' AND datname = current_database()").await;
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::Transaction { .. })).await;
    assert!(
        seen.iter().any(|e| matches!(e, Event::Disconnected { .. })),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::TransactionLost { statements: 2, .. })),
        "{seen:?}"
    );
    assert!(
        matches!(
            seen.last(),
            Some(Event::Transaction {
                state: TxnState::Idle,
                statements: 0,
                since: None
            })
        ),
        "{seen:?}"
    );
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    let refused = run_done(&ev, 2).await;
    assert!(
        refused
            .iter()
            .any(|e| matches!(e, Event::TransactionLost { statements: 2, .. })),
        "{refused:?}"
    );
    assert!(
        !refused.iter().any(|e| matches!(e, Event::Executing { .. })),
        "{refused:?}"
    );
    r.send(run_cmd(3, "SELECT 1", Some(1000)));
    let ran = run_done(&ev, 3).await;
    assert!(
        ran.iter()
            .any(|e| matches!(e, Event::Executing { run_id: 3, .. })),
        "{ran:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_lost_during_the_first_statement_still_refuses_one_run() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(manual_cmd(1, "SELECT pg_sleep(30)", false));
    until_event(&ev, |e| matches!(e, Event::Executing { run_id: 1, .. })).await;
    db.scalar("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = 'dbento' AND datname = current_database()").await;
    let seen = run_done(&ev, 1).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::TransactionLost { statements: 1, .. })),
        "{seen:?}"
    );
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    let refused = run_done(&ev, 2).await;
    assert!(
        refused
            .iter()
            .any(|e| matches!(e, Event::TransactionLost { statements: 1, .. })),
        "{refused:?}"
    );
    assert!(
        !refused.iter().any(|e| matches!(e, Event::Executing { .. })),
        "{refused:?}"
    );
}

/// Waits until the app's session has slept inside `sql` (a LIKE pattern) on the server.
async fn sleeping_in(db: &dbento_testkit::PgDb, sql: &str) {
    let probe = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'dbento' \
         AND datname = current_database() AND wait_event = 'PgSleep' AND query LIKE '{sql}'"
    );
    wait_scalar(db, &probe, "1").await;
}
/// Polls `sql` for up to 20 s until it answers `want`.
async fn wait_scalar(db: &dbento_testkit::PgDb, sql: &str, want: &str) {
    let reached = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while db.scalar(sql).await.as_deref() != Some(want) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "{sql} never answered {want}");
}
/// The reasons of every `Disconnected` in `seen`.
fn disconnects(seen: &[Event]) -> Vec<&str> {
    seen.iter()
        .filter_map(|e| {
            if let Event::Disconnected { reason } = e {
                Some(reason.as_str())
            } else {
                None
            }
        })
        .collect()
}
fn says(e: &Event, text: &str) -> bool {
    matches!(e, Event::TransactionFailed { message, unknown: true } if message == text)
}
/// Runs `sql`, which ends in a COMMIT of one row of `t`, with the connection cut while that
/// COMMIT runs. The server does not notice the cut while the trigger sleeps, so it commits.
async fn cut_commit(
    sql: &str,
) -> (
    dbento_testkit::PgDb,
    tempfile::TempDir,
    Runner,
    crate::support::Relay,
    Vec<Event>,
) {
    let (db, dir, spec, relay) = relayed_pg_spec().await;
    db.admin().await.batch_execute(HELD_COMMIT).await.unwrap();
    let r = spawn_on(&here(), spec);
    r.send(run_cmd(1, sql, None));
    sleeping_in(&db, "%COMMIT%").await;
    relay.cut();
    let seen = run_done(&r.events(), 1).await;
    (db, dir, r, relay, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_cut_during_a_typed_commit_never_claims_a_rollback() {
    let (db, _dir, r, _relay, seen) = cut_commit("BEGIN; INSERT INTO t VALUES (1); COMMIT").await;
    let ev = r.events();
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::TransactionLost { .. })),
        "a commit that may have gone through is not a rollback: {seen:?}"
    );
    assert_eq!(disconnects(&seen), [COMMIT_UNCONFIRMED], "{seen:?}");
    let n = seen.len();
    assert!(
        matches!(seen[n - 4], Event::Disconnected { .. })
            && says(&seen[n - 3], COMMIT_UNCONFIRMED)
            && matches!(
                seen[n - 2],
                Event::Transaction {
                    state: TxnState::Idle,
                    statements: 0,
                    since: None
                }
            ),
        "{seen:?}"
    );
    r.send(run_cmd(2, "INSERT INTO t VALUES (2)", None));
    let refused = run_done(&ev, 2).await;
    assert!(
        matches!(&refused[..], [failed, Event::RunDone { .. }] if says(failed, COMMIT_UNCONFIRMED_REFUSED)),
        "{refused:?}"
    );
    wait_scalar(&db, "SELECT string_agg(x::text, ',') FROM t", "1").await;
    r.send(run_cmd(3, "SELECT 1", None));
    assert_eq!(executed(&run_done(&ev, 3).await), [0], "refused only once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_after_an_unconfirmed_commit_also_names_lost_settings() {
    let (_db, _dir, r, _relay, _seen) =
        cut_commit("SET search_path = public; BEGIN; INSERT INTO t VALUES (1); COMMIT").await;
    let ev = r.events();
    r.send(run_cmd(2, "SELECT 1", None));
    let refused = run_done(&ev, 2).await;
    // The tab keeps only the last notice, so the refusal itself names the settings.
    assert!(
        matches!(
            &refused[..],
            [Event::SettingsLost { run_id: 2 }, failed, Event::RunDone { .. }]
                if says(failed, &refused_text(true))
        ),
        "{refused:?}"
    );
    r.send(run_cmd(3, "SELECT 1", None));
    assert_eq!(executed(&run_done(&ev, 3).await), [0], "refused only once");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_cut_during_a_read_says_only_that_the_session_closed() {
    let (db, _dir, spec, relay) = relayed_pg_spec().await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "SELECT pg_sleep(30)", None));
    sleeping_in(&db, "%pg_sleep(30)%").await;
    relay.cut();
    let seen = run_done(&ev, 1).await;
    assert_eq!(
        disconnects(&seen),
        ["the session closed; a transaction not yet committed is lost"],
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|e| matches!(
            e,
            Event::SettleFailed { .. }
                | Event::TransactionFailed { .. }
                | Event::TransactionLost { .. }
        )),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_cut_during_a_write_in_an_open_transaction_loses_the_transaction() {
    let (db, _dir, spec, relay) = relayed_pg_spec().await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(
        1,
        "CREATE TABLE t(x int); BEGIN; INSERT INTO t SELECT 1 FROM pg_sleep(30)",
        None,
    ));
    sleeping_in(&db, "%INSERT%").await;
    relay.cut();
    let seen = run_done(&ev, 1).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::TransactionLost { statements: 2, .. })),
        "{seen:?}"
    );
    assert!(
        !seen
            .iter()
            .any(|e| matches!(e, Event::TransactionFailed { .. })),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_transaction_refuses_commit_and_rolls_back() {
    let (_db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    // Fails while executing, not while preparing, so the statement counts.
    r.send(manual_cmd(
        1,
        "SELECT 1 / (x - 2) FROM generate_series(1, 3) x",
        false,
    ));
    assert_eq!(reports(&run_done(&ev, 1).await), [(TxnState::Failed, 1)]);
    r.send(Command::Commit);
    let first = next_event(&ev).await;
    let Event::TransactionFailed { unknown: false, .. } = first else {
        panic!("{first:?}")
    };
    assert_eq!(next_report(&ev).await, (TxnState::Failed, 1, true));
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_mid_script_stops_before_asking_about_the_next_statement() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    // The DELETE has no WHERE, so it would ask; the stop comes first.
    r.send(manual_cmd(
        1,
        "INSERT INTO t VALUES (1); COMMIT; DELETE FROM t",
        false,
    ));
    let seen = run_done(&ev, 1).await;
    assert_eq!(executed(&seen), [0, 1], "{seen:?}");
    assert_eq!(ended(&seen), [(1, 2)], "{seen:?}");
    assert!(
        !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
        "{seen:?}"
    );
    let n = seen.len();
    assert!(
        matches!(seen[n - 2], Event::TransactionEnded { .. }),
        "{seen:?}"
    );
    assert_eq!(reports(&seen), [(TxnState::Open, 1), (TxnState::Idle, 0)]);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_stops_after_a_commit_even_when_a_begin_follows() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(
        1,
        "COMMIT; BEGIN; INSERT INTO t VALUES (1)",
        false,
    ));
    let seen = run_done(&ev, 1).await;
    assert_eq!(executed(&seen), [0], "{seen:?}");
    assert_eq!(ended(&seen), [(1, 1)], "{seen:?}");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_manual_run_inside_the_open_transaction_runs() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", false));
    run_done(&ev, 1).await;
    r.send(manual_cmd(2, "INSERT INTO t VALUES (2)", false));
    let seen = run_done(&ev, 2).await;
    assert_eq!(executed(&seen), [0], "{seen:?}");
    assert!(ended(&seen).is_empty(), "{seen:?}");
    assert_eq!(reports(&seen), [(TxnState::Open, 2)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_mode_never_stops_after_a_commit() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(
        1,
        "BEGIN; INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2)",
        None,
    ));
    let seen = run_done(&ev, 1).await;
    assert_eq!(executed(&seen), [0, 1, 2, 3], "{seen:?}");
    assert!(ended(&seen).is_empty(), "{seen:?}");
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_stops_the_update_after_a_commit() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "CREATE TABLE t(x int)", None));
    run_done(&ev, 1).await;
    r.send(manual_cmd(
        2,
        "INSERT INTO t VALUES (1); COMMIT; UPDATE t SET x = 5",
        false,
    ));
    let seen = run_done(&ev, 2).await;
    assert_eq!(executed(&seen), [0, 1], "{seen:?}");
    assert_eq!(ended(&seen), [(2, 2)], "{seen:?}");
    let kept = db.scalar("SELECT count(*)::text FROM t WHERE x = 1").await;
    assert_eq!(kept.as_deref(), Some("1"));
    let updated = db.scalar("SELECT count(*)::text FROM t WHERE x = 5").await;
    assert_eq!(updated.as_deref(), Some("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn postgres_savepoint_and_set_transaction_first_still_run() {
    let (db, _dir, spec) = pg_spec("").await;
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(run_cmd(1, "CREATE TABLE t(x int)", None));
    run_done(&ev, 1).await;
    r.send(manual_cmd(
        2,
        "SAVEPOINT a; INSERT INTO t VALUES (1)",
        false,
    ));
    let seen = run_done(&ev, 2).await;
    assert_eq!(executed(&seen), [0, 1], "{seen:?}");
    assert!(ended(&seen).is_empty(), "{seen:?}");
    assert_eq!(reports(&seen), [(TxnState::Open, 1), (TxnState::Open, 2)]);
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    r.send(manual_cmd(
        3,
        "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; SELECT current_setting('transaction_isolation')",
        false,
    ));
    let seen = run_done(&ev, 3).await;
    assert!(ended(&seen).is_empty(), "{seen:?}");
    for stmt in [0, 1] {
        assert!(
            seen.iter().any(|e| matches!(
                e,
                Event::StatementDone { stmt: s, end: StatementEnd::Complete(_), .. } if *s == stmt
            )),
            "statement {stmt}: {seen:?}"
        );
    }
    assert_eq!(
        db.scalar("SELECT count(*)::text FROM t").await.as_deref(),
        Some("0")
    );
}

/// A runner per MySQL-family matrix server, on a fresh database holding `t(x INT)`.
async fn my_runners() -> Vec<(
    String,
    dbento_testkit::MyDb,
    tempfile::TempDir,
    dbento_app::runner::Runner,
)> {
    let mut out = Vec::new();
    for (label, db) in dbento_testkit::my_matrix().await {
        let (dir, spec) = my_spec(&db, "");
        let r = spawn_on(&here(), spec);
        let ev = r.events();
        r.send(run_cmd(1, "CREATE TABLE t(x INT)", None));
        run_done(&ev, 1).await;
        out.push((label, db, dir, r));
    }
    out
}
fn question(seen: &[Event]) -> (usize, Option<u64>) {
    match seen.last() {
        Some(Event::NeedsConfirm {
            stmt, commits_open, ..
        }) => (*stmt, *commits_open),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_mode_asks_before_ddl_commits_an_open_transaction() {
    for (label, db, _dir, r) in my_runners().await {
        let ev = r.events();
        r.send(run_cmd(
            2,
            "START TRANSACTION; INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN y INT",
            None,
        ));
        let (seen, _) =
            until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
        assert_eq!(question(&seen), (2, Some(2)), "{label}");
        r.send(Command::Skip { run_id: 2, stmt: 2 });
        let seen = run_done(&ev, 2).await;
        assert!(
            seen.iter().any(|e| matches!(
                e,
                Event::StatementDone {
                    stmt: 2,
                    end: StatementEnd::Skipped,
                    ..
                }
            )),
            "{label}: {seen:?}"
        );
        assert_eq!(
            db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
            Some("0"),
            "{label}"
        );
        r.send(Command::Rollback);
    }
}

// A typed BEGIN skips the production write question as transaction control, but it still
// commits the open block on MySQL, so the implicit-commit question must win.
#[tokio::test(flavor = "multi_thread")]
async fn a_typed_begin_on_production_still_asks_before_committing_the_open_block() {
    for (label, db, _dir, r) in my_runners().await {
        let ev = r.events();
        let mut cmd = run_cmd(
            2,
            "START TRANSACTION; INSERT INTO t VALUES (1); BEGIN",
            None,
        );
        if let Command::Run { confirm_writes, .. } = &mut cmd {
            *confirm_writes = true;
        }
        r.send(cmd);
        let (seen, _) =
            until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
        assert_eq!(
            question(&seen),
            (1, None),
            "{label}: only the INSERT writes"
        );
        r.send(Command::Confirm { run_id: 2, stmt: 1 });
        let (seen, _) =
            until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
        assert_eq!(question(&seen), (2, Some(2)), "{label}");
        assert!(
            matches!(seen.last(), Some(Event::NeedsConfirm { write: None, .. })),
            "{label}: BEGIN is no write: {seen:?}"
        );
        r.send(Command::Skip { run_id: 2, stmt: 2 });
        run_done(&ev, 2).await;
        assert_eq!(
            db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
            Some("0"),
            "{label}"
        );
        r.send(Command::Rollback);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ddl_first_in_a_manual_run_does_not_ask() {
    for (label, _db, _dir, r) in my_runners().await {
        let ev = r.events();
        r.send(manual_cmd(2, "ALTER TABLE t ADD COLUMN y INT", false));
        let seen = run_done(&ev, 2).await;
        assert!(
            !seen.iter().any(|e| matches!(e, Event::NeedsConfirm { .. })),
            "{label}: {seen:?}"
        );
        assert_eq!(executed(&seen), [0], "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn run_all_does_not_silence_it_and_the_run_stops_after_the_ddl() {
    for (label, db, _dir, r) in my_runners().await {
        let ev = r.events();
        r.send(manual_cmd(
            2,
            "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2); CREATE TABLE u(x INT); INSERT INTO t VALUES (3)",
            true,
        ));
        let (seen, _) =
            until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
        assert_eq!(question(&seen), (0, None), "{label}: the write question");
        r.send(Command::ConfirmAll { run_id: 2, stmt: 0 });
        let (seen, _) =
            until_event(&ev, |e| matches!(e, Event::NeedsConfirm { run_id: 2, .. })).await;
        assert_eq!(question(&seen), (2, Some(2)), "{label}");
        r.send(Command::Confirm { run_id: 2, stmt: 2 });
        let seen = run_done(&ev, 2).await;
        assert_eq!(ended(&seen), [(2, 3)], "{label}: {seen:?}");
        assert_eq!(
            db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
            Some("2"),
            "{label}"
        );
    }
}

/// The stop acts between SQL Server batches: the committing batch runs to its end, the next
/// one is never sent. Server-backed, so CI runs it.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_runs_a_committing_batch_to_its_end_and_stops_at_the_next() {
    dbento_testkit::skip_without_mssql!();
    let db = dbento_testkit::mssql_db().await;
    db.client()
        .await
        .simple_query("CREATE TABLE dbo.t (id int PRIMARY KEY)")
        .await
        .unwrap()
        .into_results()
        .await
        .unwrap();
    let (_dir, spec) = ms_spec(&db, "tls = \"off\"");
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    r.send(manual_cmd(
        1,
        "INSERT dbo.t VALUES (1); COMMIT; INSERT dbo.t VALUES (2)\nGO\nINSERT dbo.t VALUES (3)",
        false,
    ));
    let seen = run_done(&ev, 1).await;
    let stops = ended(&seen);
    assert_eq!(stops.len(), 1, "{seen:?}");
    let (_, first_unrun) = stops[0];
    assert!(executed(&seen).iter().all(|&s| s < first_unrun), "{seen:?}");
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM dbo.t").await.as_deref(),
        Some("2")
    );
    assert_eq!(
        db.scalar("SELECT COUNT(*) FROM dbo.t WHERE id = 3")
            .await
            .as_deref(),
        Some("0")
    );
}

/// How often the failure text `text` reaches the tab in `seen`, whatever event carries it.
fn told_times(seen: &[Event], text: &str) -> usize {
    let words = seen.iter().filter_map(|e| {
        if let Event::SettleFailed { message, .. } = e {
            return Some(message.clone());
        }
        if let Event::StatementDone { end, .. } = e
            && let StatementEnd::Failed(e) = end
        {
            return Some(e.to_string());
        }
        None
    });
    words.filter(|w| w.contains(text)).count()
}

/// The write's commit fails quietly under the next statement, and then the connection drops. Only
/// closing the session still knows why the write was not saved.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_session_still_tells_an_earlier_statements_failure() {
    // A later write is itself in doubt, which the loss tells beside the failure.
    for (last, sleeping, why) in [
        (
            "SELECT pg_sleep(30)",
            "%pg_sleep(30)%",
            "the session closed",
        ),
        (
            "INSERT INTO u SELECT 1 FROM pg_sleep(30)",
            "%INSERT INTO u%",
            WRITE_UNCONFIRMED,
        ),
    ] {
        let (db, _dir, spec, relay) = relayed_pg_spec().await;
        db.admin()
            .await
            .batch_execute(
                "CREATE TABLE t(x int); CREATE TABLE u(x int); \
                 CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'too late'; END $$; \
                 CREATE CONSTRAINT TRIGGER refuses AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW EXECUTE FUNCTION refuse()",
            )
            .await
            .unwrap();
        let r = spawn_on(&here(), spec);
        let sql = format!("INSERT INTO t SELECT generate_series(1, 5) RETURNING x; {last}");
        r.send(run_cmd(1, &sql, Some(1)));
        sleeping_in(&db, sleeping).await;
        relay.cut();
        let seen = run_done(&r.events(), 1).await;
        assert_eq!(told_times(&seen, "too late"), 1, "{seen:?}");
        assert!(
            seen.iter().any(
                |e| matches!(e, Event::SettleFailed { stmt: Some(0), message, .. }
                    if message.contains("too late"))
            ),
            "{seen:?}"
        );
        let lost = disconnects(&seen);
        assert!(
            matches!(lost[..], [one] if one.starts_with(why) && one.contains("too late")),
            "{seen:?}"
        );
        let saved = db.scalar("SELECT count(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("0"));
    }
}

/// Opens a block with one insert and a capped write that sleeps in its drain, sends `end` there
/// and cuts the connection. A locking read counts as a write, and unlike an INSERT it still runs
/// when its first rows arrive.
async fn cut_in_the_settle(end: Command) -> (dbento_testkit::PgDb, Vec<Event>) {
    let (db, _dir, spec, relay) = relayed_pg_spec().await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE t(x int); CREATE TABLE three(x int); \
             INSERT INTO three SELECT generate_series(1, 3); \
             CREATE FUNCTION slow(x int) RETURNS text LANGUAGE plpgsql AS \
             $$ BEGIN IF x > 2 THEN PERFORM pg_sleep(30); END IF; \
             RETURN repeat('x', 20000); END $$",
        )
        .await
        .unwrap();
    let r = spawn_on(&here(), spec);
    let ev = r.events();
    let sql = "INSERT INTO t VALUES (1); SELECT slow(x) FROM three FOR UPDATE";
    let limits = AppLimits {
        max_rows: Some(1),
        ..AppLimits::default()
    };
    r.send(Command::Run {
        run_id: 1,
        sql: sql.into(),
        limits,
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    });
    let (mut seen, _) = until_event(&ev, |e| matches!(e, Event::Settling { .. })).await;
    sleeping_in(&db, "%slow(x)%").await;
    r.send(end);
    relay.cut();
    seen.extend(run_done(&ev, 1).await);
    // Whatever the queued command still answers comes after the run's end.
    while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_millis(500), ev.recv()).await {
        seen.push(e);
    }
    (db, seen)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_queued_in_a_settle_that_loses_the_session_is_told_the_loss() {
    let (db, seen) = cut_in_the_settle(Command::Commit).await;
    let undone = seen.iter().find_map(|e| {
        if let Event::TransactionLost { statements, .. } = e {
            Some(*statements)
        } else {
            None
        }
    });
    let lost = dbento_app::txn::lost_text(undone.expect("the block was lost"), None);
    assert_eq!(txn_failures(&seen), [(lost.as_str(), false)], "{seen:?}");
    let told = (seen.iter()).position(|e| matches!(e, Event::TransactionFailed { .. }));
    let (before, after) = seen.split_at(told.unwrap());
    let idle = |events: &[Event]| {
        (reports(events).iter())
            .filter(|r| r.0 == TxnState::Idle)
            .count()
    };
    assert_eq!((idle(before), idle(after)), (0, 1), "{seen:?}");
    let saved = db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("0"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_queued_in_a_settle_that_loses_the_session_ends_quietly() {
    let (_db, seen) = cut_in_the_settle(Command::Rollback).await;
    assert_eq!(txn_failures(&seen), [], "{seen:?}");
    assert_eq!(
        reports(&seen).last(),
        Some(&(TxnState::Idle, 0)),
        "{seen:?}"
    );
}

/// The tab and the refused run after it say that a table without transactions kept its row.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_mysql_block_with_kept_rows_is_not_called_rolled_back() {
    let round = async {
        for (label, db) in dbento_testkit::my_matrix().await {
            db.scalar("CREATE TABLE my (a INT) ENGINE=MyISAM").await;
            db.scalar("CREATE TABLE t (a INT) ENGINE=InnoDB").await;
            let proxy = dbento_testkit::MyProxy::start(&db).await;
            let (dir, mut spec) = my_spec(&db, "");
            let file = dir.path().join("dbento.toml");
            let toml = std::fs::read_to_string(&file).unwrap();
            let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
            assert!(toml.contains(&direct), "{toml}");
            let through = format!("host = \"127.0.0.1\"\nport = {}\n", proxy.port());
            std::fs::write(&file, toml.replace(&direct, &through)).unwrap();
            spec.workspace = dbento_core::Workspace::open(dir.path()).unwrap().into();
            let r = spawn_on(&here(), spec);
            let ev = r.events();
            r.send(manual_cmd(
                1,
                "INSERT INTO my VALUES (1); INSERT INTO t VALUES (1)",
                false,
            ));
            run_done(&ev, 1).await;
            proxy.cut();
            for run_id in [2, 3] {
                // Run 2 meets the loss, run 3 is refused once because of it.
                r.send(manual_cmd(run_id, "SELECT 1", false));
                let seen = run_done(&ev, run_id).await;
                let kept = |e: &Event| matches!(e, Event::TransactionLost { kept: Some(_), .. });
                assert!(seen.iter().any(kept), "{label}, run {run_id}: {seen:?}");
                if run_id == 2 {
                    let told = disconnects(&seen);
                    let core = dbento_core::KEPT_WITHOUT_TRANSACTIONS;
                    assert!(told.iter().any(|t| t.contains(core)), "{label}: {told:?}");
                }
            }
            assert_eq!(
                db.scalar("SELECT COUNT(*) FROM my").await.as_deref(),
                Some("1")
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(120), round)
        .await
        .expect("the test hung");
}

/// The procedure committed its first row, so neither the reason nor the notices may say otherwise.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_mysql_block_whose_call_committed_is_never_called_rolled_back() {
    let round = async {
        for (label, db) in dbento_testkit::my_matrix().await {
            db.scalar("CREATE TABLE t (a INT) ENGINE=InnoDB").await;
            db.scalar(
                "CREATE PROCEDURE p_split() BEGIN INSERT INTO t VALUES (1); COMMIT; \
                 START TRANSACTION; INSERT INTO t VALUES (2); END",
            )
            .await;
            let proxy = dbento_testkit::MyProxy::start(&db).await;
            let (dir, mut spec) = my_spec(&db, "");
            let file = dir.path().join("dbento.toml");
            let toml = std::fs::read_to_string(&file).unwrap();
            let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
            assert!(toml.contains(&direct), "{toml}");
            let through = format!("host = \"127.0.0.1\"\nport = {}\n", proxy.port());
            std::fs::write(&file, toml.replace(&direct, &through)).unwrap();
            spec.workspace = dbento_core::Workspace::open(dir.path()).unwrap().into();
            let r = spawn_on(&here(), spec);
            let ev = r.events();
            r.send(manual_cmd(1, "CALL p_split()", false));
            run_done(&ev, 1).await;
            proxy.cut();
            r.send(manual_cmd(2, "SELECT 1", false));
            let seen = run_done(&ev, 2).await;
            let told = disconnects(&seen);
            assert!(!told.is_empty(), "{label}: {seen:?}");
            let unknown = Some(dbento_core::LOST_BLOCK_UNKNOWN);
            let notice =
                |e: &Event| matches!(e, Event::TransactionLost { kept, .. } if *kept == unknown);
            assert!(seen.iter().any(notice), "{label}: {seen:?}");
            for text in &told {
                assert!(!text.contains("rolled back"), "{label}: {text}");
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(120), round)
        .await
        .expect("the test hung");
}

/// Only the session's own connection gets through, so the Stop's KILL cannot and the connection
/// is severed: the statement ends as cancelled, and the block with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_that_severs_a_mysql_block_says_what_was_kept() {
    let round = async {
        for (label, db) in dbento_testkit::my_matrix().await {
            db.scalar("CREATE TABLE my (a INT) ENGINE=MyISAM").await;
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let (dir, mut spec) = my_spec(&db, "");
            let file = dir.path().join("dbento.toml");
            let toml = std::fs::read_to_string(&file).unwrap();
            let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
            assert!(toml.contains(&direct), "{toml}");
            let through = format!("host = \"127.0.0.1\"\nport = {port}\n");
            std::fs::write(&file, toml.replace(&direct, &through)).unwrap();
            spec.workspace = dbento_core::Workspace::open(dir.path()).unwrap().into();
            let (host, server) = (db.host().to_owned(), db.port());
            let relay = tokio::spawn(async move {
                let (mut client, _) = listener.accept().await.unwrap();
                drop(listener);
                let to = (host.as_str(), server);
                let mut server = tokio::net::TcpStream::connect(to).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
            let r = spawn_on(&here(), spec);
            let ev = r.events();
            r.send(Command::Connect);
            let Event::Connected { cancel, .. } = next_event(&ev).await else {
                panic!("{label}: the runner did not connect first");
            };
            r.send(manual_cmd(1, "INSERT INTO my VALUES (1)", false));
            run_done(&ev, 1).await;
            r.send(manual_cmd(2, "SELECT SLEEP(60)", false));
            let asleep = "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                          WHERE DB = DATABASE() AND STATE = 'User sleep'";
            let mut sleeps = false;
            for _ in 0..100 {
                sleeps = db.scalar(asleep).await.as_deref() == Some("1");
                if sleeps {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(sleeps, "{label}: the statement never slept");
            r.send(Command::Stop { run_id: 2 });
            cancel.cancel();
            let seen = run_done(&ev, 2).await;
            let kept = |e: &Event| matches!(e, Event::TransactionLost { kept: Some(_), .. });
            assert!(seen.iter().any(kept), "{label}: {seen:?}");
            relay.abort();
        }
    };
    tokio::time::timeout(Duration::from_secs(120), round)
        .await
        .expect("the test hung");
}

/// A stop past the drain cap closes the session without naming the block, which the notice then
/// does; the statement that was stopped is told once.
#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_block_stopped_at_the_drain_cap_says_what_was_kept() {
    let slow = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
                SELECT REPEAT('x', 20000), SLEEP(0.1) FROM r";
    let round = async {
        for (label, db) in dbento_testkit::my_matrix().await {
            db.scalar("CREATE TABLE my (a INT) ENGINE=MyISAM").await;
            let (_dir, spec) = my_spec(&db, "");
            let r = spawn_on(&here(), spec);
            let ev = r.events();
            let limits = AppLimits {
                max_rows: Some(1),
                ..AppLimits::default()
            };
            r.send(Command::Run {
                run_id: 1,
                sql: format!("INSERT INTO my VALUES (1); {slow}; SELECT 1"),
                limits,
                confirm_writes: false,
                params: dbento_core::ParamValues::default(),
                manual: true,
                printed_like: None,
            });
            let seen = run_done(&ev, 1).await;
            let kept = |e: &Event| matches!(e, Event::TransactionLost { kept: Some(_), .. });
            assert!(seen.iter().any(kept), "{label}: {seen:?}");
            let late = |e: &&Event| matches!(e, Event::SettleFailed { .. });
            assert_eq!(seen.iter().filter(late).count(), 1, "{label}: {seen:?}");
            assert_eq!(
                db.scalar("SELECT COUNT(*) FROM my").await.as_deref(),
                Some("1")
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(120), round)
        .await
        .expect("the test hung");
}
