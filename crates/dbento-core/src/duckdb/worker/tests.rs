use std::sync::Arc;
use std::time::Duration;

use ::duckdb::Connection;
use tokio::sync::{mpsc, oneshot};

use super::{Event, PROBE, Shared, StatementJob, execute, run_statement, txn_probe};
use crate::TxnState;
use crate::duckdb::cancel::DuckCancel;
use crate::session::{ExecuteError, Limits};

/// Runs `sql` through `execute` with a cancel that reached it after `begin` and whose every
/// fire was cleared by DuckDB, as when prepare and execution start swallow them all.
fn execute_after_a_swallowed_cancel(sql: &str) -> Option<Result<usize, ExecuteError>> {
    let conn = Connection::open_in_memory().unwrap();
    let shared = Shared::new(false, true, true);
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    cancel.begin(generation, None, Arc::new(|| {})).unwrap();
    cancel.cancel();
    let (tx, mut rx) = oneshot::channel();
    let (events, _keep) = mpsc::channel(16);
    let job = StatementJob {
        text: sql,
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let mut reply = Some(tx);
    let ran = execute(&conn, &shared, &cancel, job, &mut reply, &events);
    cancel.end();
    cancel.shut();
    match (ran, reply) {
        (Err(e), Some(_)) => Some(Err(e)),
        _ => rx.try_recv().ok().map(|r| r.map(|c| c.len())),
    }
}

#[test]
fn a_cancel_before_the_columns_fails_a_select_at_execute() {
    let answer = execute_after_a_swallowed_cancel("SELECT 1");
    assert!(
        matches!(answer, Some(Err(ExecuteError::Cancelled))),
        "{answer:?}"
    );
}

#[test]
fn a_cancel_before_the_columns_keeps_an_applied_write_reported() {
    let answer = execute_after_a_swallowed_cancel("CREATE TABLE t AS SELECT 1 AS a");
    assert!(matches!(answer, Some(Ok(_))), "{answer:?}");
}

#[test]
fn the_probe_reads_idle_open_and_failed() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY)")
        .unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle, "autocommit");
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Open, "begun");
    c.execute_batch("INSERT INTO t VALUES (1)").unwrap();
    assert!(c.execute_batch("INSERT INTO t VALUES (1)").is_err());
    assert_eq!(txn_probe(&c, PROBE), TxnState::Failed, "after an error");
    c.execute_batch("ROLLBACK").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle, "rolled back");
}

#[test]
fn the_probe_works_while_a_consumed_statement_is_alive() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    let mut st = c.prepare("SELECT range FROM range(5000)").unwrap();
    st.stream_arrow([]).map(drop).unwrap();
    while st.step().unwrap().is_some() {}
    assert_eq!(
        txn_probe(&c, PROBE),
        TxnState::Open,
        "with the statement alive"
    );
    drop(st);
    c.execute_batch("COMMIT").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle);
}

#[test]
fn a_user_macro_cannot_forge_the_probe() {
    let c = Connection::open_in_memory().unwrap();
    // DuckDB may refuse either macro; if it accepts one, the probe must not call it.
    let _ = c.execute_batch("CREATE TEMP MACRO current_transaction_id() AS 42");
    let _ = c.execute_batch("CREATE MACRO current_transaction_id() AS 42");
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle);
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Open);
    c.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn a_probe_that_fails_for_another_reason_publishes_unknown_and_closes() {
    let conn = Connection::open_in_memory().unwrap();
    let mut shared = Shared::new(false, true, true);
    shared.probe = "SELECT system.main.no_such_function()";
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    let (reply, mut columns) = oneshot::channel();
    let (events, mut rx) = mpsc::channel(16);
    let job = StatementJob {
        text: "SELECT 1",
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let closes = run_statement(&conn, &shared, &cancel, job, reply, &events);
    cancel.shut();
    assert!(closes, "the session closes");
    assert_eq!(shared.txn.get(), TxnState::Unknown);
    assert!(
        columns.try_recv().unwrap().is_ok(),
        "the statement itself ran"
    );
    let mut last = None;
    while let Ok(e) = rx.try_recv() {
        last = Some(e);
    }
    assert!(matches!(last, Some(Event::Done(_))), "and is reported done");
}
