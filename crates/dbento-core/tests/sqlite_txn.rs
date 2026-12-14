//! SQLite manual transactions: the worker publishes `is_autocommit` with each statement's end.
use std::time::Duration;

use crate::support::{pending_states, run, sqlite_fixture, states};
use TxnState::{Idle, Open};
use dbento_core::{Limits, Session, SessionOptions, TxnError, TxnState};

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY)";
const COUNT: &str = "SELECT count(*) FROM t";

async fn exec(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

#[tokio::test]
async fn commit_makes_the_work_visible_to_another_connection() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(s.transaction_state(), Idle);
    s.begin().await.unwrap();
    assert_eq!(s.transaction_state(), Open);
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    assert_eq!(fx.count(COUNT), 0);
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.count(COUNT), 1);
}

#[tokio::test]
async fn rollback_and_a_dropped_session_leave_nothing_and_release_the_lock() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.count(COUNT), 0);
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    drop(s);
    // The worker's connection closes behind the drop, rolling back and freeing the write lock.
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    c.busy_timeout(Duration::from_secs(10)).unwrap();
    c.execute("INSERT INTO t VALUES (1)", []).unwrap();
    assert_eq!(fx.count(COUNT), 1);
}

#[tokio::test]
async fn typed_transaction_control_is_reported_after_each_statement() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        states(
            &mut s,
            "BEGIN; INSERT INTO t VALUES (2); COMMIT; SELECT count(*) FROM t"
        )
        .await,
        vec![(true, Open), (true, Open), (true, Idle), (true, Idle)]
    );
    assert_eq!(s.transaction_state(), Idle);
    exec(&mut s, "BEGIN").await;
    assert!(matches!(s.begin().await, Err(TxnError::AlreadyOpen)));
    exec(&mut s, "ROLLBACK").await;
    assert!(matches!(s.commit().await, Err(TxnError::NotOpen)));
    assert!(matches!(s.rollback().await, Err(TxnError::NotOpen)));
}

#[tokio::test]
async fn an_error_inside_the_transaction_leaves_it_open() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .is_err()
    );
    assert_eq!(s.transaction_state(), Open);
    s.commit().await.unwrap();
    assert_eq!(fx.count(COUNT), 1);
}

#[tokio::test]
async fn closing_a_session_with_an_open_transaction_rolls_it_back() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    s.close().await.unwrap();
    assert_eq!(fx.count(COUNT), 0);
    // The write lock went with the connection: a second writer gets in without waiting.
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    c.execute("INSERT INTO t VALUES (1)", []).unwrap();
    assert_eq!(fx.count(COUNT), 1);
}

#[tokio::test]
async fn the_script_state_is_exact_once_each_stream_has_ended() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    assert_eq!(
        states(&mut s, "INSERT INTO t VALUES (7); SELECT id FROM t; COMMIT").await,
        vec![(true, Open), (true, Open), (true, Idle)]
    );
    assert_eq!(fx.count(COUNT), 1);
}

#[tokio::test]
async fn begin_is_refused_on_a_read_only_session() {
    let fx = sqlite_fixture(SETUP, "read_only = true");
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.begin().await, Err(TxnError::ReadOnly)));
    assert_eq!(s.transaction_state(), Idle);
}

#[tokio::test]
async fn each_prepared_statement_sees_the_state_the_last_one_left() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    assert_eq!(
        pending_states(&mut s, "COMMIT; BEGIN; INSERT INTO t VALUES (1); COMMIT").await,
        [Open, Idle, Open, Open]
    );
}
