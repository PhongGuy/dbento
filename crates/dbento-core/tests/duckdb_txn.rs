#![cfg(feature = "duckdb")]
//! DuckDB manual transactions: the worker probes the transaction id after each statement and
//! job, and publishes the state before it reports the end.
use std::time::Duration;

use crate::support::{collect, duckdb_fixture, run, states, text};
use TxnState::{Failed, Idle, Open};
use dbento_core::{Limits, Session, SessionOptions, TxnError, TxnState};

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY)";
const COUNT: &str = "SELECT count(*) FROM t";
/// Cannot finish within any test bound: 10^13 rows through a cross join.
const SPIN: &str = "SELECT count(*) FROM range(10000000) a, range(1000000) b";

async fn exec(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

/// The state the next statement's `Pending` reads, once everything before it has ended.
async fn next_state(s: &mut Session) -> TxnState {
    let mut script = s.script("SELECT 1");
    let p = script.next().await.unwrap().unwrap();
    let state = p.transaction_state();
    collect(p, Limits::default()).await.unwrap();
    state
}

#[tokio::test]
async fn typed_transaction_control_is_reported_after_each_statement() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        states(
            &mut s,
            "BEGIN TRANSACTION; INSERT INTO t VALUES (2); COMMIT; SELECT count(*) FROM t"
        )
        .await,
        vec![(true, Open), (true, Open), (true, Idle), (true, Idle)]
    );
    assert_eq!(fx.scalar(COUNT).await, text("1"));
}

#[tokio::test]
async fn an_error_before_the_columns_publishes_failed_first() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        states(
            &mut s,
            "BEGIN TRANSACTION; INSERT INTO t VALUES (1); INSERT INTO t VALUES (1)"
        )
        .await,
        vec![(true, Open), (true, Open), (false, Failed)]
    );
    assert_eq!(states(&mut s, "ROLLBACK").await, vec![(true, Idle)]);
    assert_eq!(fx.scalar(COUNT).await, text("0"));
}

#[tokio::test]
async fn an_error_mid_stream_publishes_failed_first() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let failing = "SELECT CASE WHEN x = 5000 THEN error('boom') ELSE x END FROM range(10000) r(x)";
    assert_eq!(
        states(&mut s, &format!("BEGIN TRANSACTION; {failing}")).await,
        vec![(true, Open), (false, Failed)]
    );
}

#[tokio::test]
async fn a_typed_begin_inside_the_transaction_fails_it() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        states(&mut s, "BEGIN TRANSACTION; BEGIN TRANSACTION").await,
        vec![(true, Open), (false, Failed)]
    );
    assert_eq!(states(&mut s, "ROLLBACK").await, vec![(true, Idle)]);
}

#[tokio::test]
async fn a_dropped_stream_publishes_before_the_next_statement() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, "BEGIN TRANSACTION; INSERT INTO t VALUES (1)").await;
    {
        let mut script = s.script("SELECT x FROM range(100000) r(x)");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        assert!(stream.next_batch().await.unwrap().is_some());
    }
    {
        let mut script = s.script("COMMIT");
        let p = script.next().await.unwrap().unwrap();
        drop(p.execute(Limits::default()).await.unwrap());
    }
    assert_eq!(next_state(&mut s).await, Idle);
    assert_eq!(fx.scalar(COUNT).await, text("1"));
}

#[tokio::test]
async fn a_cancel_inside_the_transaction_fails_it() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, "BEGIN TRANSACTION; INSERT INTO t VALUES (1)").await;
    let handle = s.cancel_handle();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        handle.cancel();
    });
    let r = tokio::time::timeout(Duration::from_secs(5), states(&mut s, SPIN))
        .await
        .expect("the statement was never interrupted");
    canceller.await.unwrap();
    assert_eq!(
        r,
        vec![(false, Failed)],
        "an interrupt invalidates the transaction"
    );
    assert_eq!(states(&mut s, "ROLLBACK").await, vec![(true, Idle)]);
    assert_eq!(fx.scalar(COUNT).await, text("0"));
}

#[tokio::test]
async fn a_write_conflict_between_two_sessions_fails_the_second() {
    let fx = duckdb_fixture(
        "CREATE TABLE w(id INTEGER, v INTEGER); INSERT INTO w VALUES (1, 0)",
        "",
    );
    let mut a = fx.session(SessionOptions::default()).await;
    let mut b = fx.session(SessionOptions::default()).await;
    let bump = "UPDATE w SET v = v + 1 WHERE id = 1";
    assert_eq!(
        states(&mut a, &format!("BEGIN TRANSACTION; {bump}")).await,
        vec![(true, Open), (true, Open)]
    );
    assert_eq!(
        states(&mut b, &format!("BEGIN TRANSACTION; {bump}")).await,
        vec![(true, Open), (false, Failed)]
    );
    assert_eq!(states(&mut a, "COMMIT").await, vec![(true, Idle)]);
    assert_eq!(states(&mut b, "ROLLBACK").await, vec![(true, Idle)]);
    assert_eq!(fx.scalar("SELECT v FROM w").await, text("1"));
}

#[tokio::test]
async fn a_read_only_session_reports_idle() {
    let fx = duckdb_fixture(SETUP, "read_only = true");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(states(&mut s, "SELECT 1").await, vec![(true, Idle)]);
    assert_eq!(next_state(&mut s).await, Idle);
}

#[tokio::test]
async fn commit_shows_the_rows_to_another_session_and_rollback_leaves_none() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(s.transaction_state(), Idle);
    s.begin().await.unwrap();
    assert_eq!(s.transaction_state(), Open);
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    assert_eq!(fx.scalar(COUNT).await, text("0"));
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.scalar(COUNT).await, text("1"));
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (2)").await;
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.scalar(COUNT).await, text("1"));
}

#[tokio::test]
async fn a_dropped_session_leaves_nothing() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    drop(s);
    assert_eq!(fx.scalar(COUNT).await, text("0"));
}

#[tokio::test]
async fn commands_are_gated_on_the_state() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.commit().await, Err(TxnError::NotOpen)));
    assert!(matches!(s.rollback().await, Err(TxnError::NotOpen)));
    exec(&mut s, "BEGIN TRANSACTION").await;
    assert!(matches!(s.begin().await, Err(TxnError::AlreadyOpen)));
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
}

#[tokio::test]
async fn a_failed_transaction_refuses_commit_and_rolls_back() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .is_err()
    );
    assert_eq!(s.transaction_state(), Failed);
    assert!(matches!(s.commit().await, Err(TxnError::Failed)));
    assert_eq!(s.transaction_state(), Failed, "nothing was sent");
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.scalar(COUNT).await, text("0"));
}

#[tokio::test]
async fn a_catalog_read_keeps_the_state_exact() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    assert!(!s.schemas().await.unwrap().is_empty());
    assert_eq!(s.transaction_state(), Open);
    s.rollback().await.unwrap();
    assert!(!s.schemas().await.unwrap().is_empty());
    assert_eq!(s.transaction_state(), Idle);
}

#[tokio::test]
async fn begin_is_refused_on_a_read_only_session() {
    let fx = duckdb_fixture(SETUP, "read_only = true");
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.begin().await, Err(TxnError::ReadOnly)));
    assert_eq!(s.transaction_state(), Idle);
}
