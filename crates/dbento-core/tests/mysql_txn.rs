//! MySQL and MariaDB manual transactions: the state the driver publishes, then
//! `Session::begin`, `commit` and `rollback`.
use crate::support::{my_fixtures, pending_states, states};
use TxnState::{Idle, Open};
use dbento_core::{SessionOptions, TxnState};
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable;

const SETUP: &str = "CREATE TABLE t(id INT PRIMARY KEY, v INT) ENGINE=InnoDB";

/// Pins the measured fact the driver relies on: START TRANSACTION's own OK packet carries
/// SERVER_STATUS_IN_TRANS, and COMMIT's and a DDL's do not.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_flags_follow_the_transaction() {
    for (label, fx) in my_fixtures("").await {
        let mut c = fx.db.admin().await;
        let in_trans = |c: &mysql_async::Conn| {
            c.last_ok_packet().map(|ok| {
                ok.status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            })
        };
        c.query_drop(SETUP).await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: idle");
        c.query_drop("START TRANSACTION").await.unwrap();
        assert_eq!(in_trans(&c), Some(true), "{label}: START TRANSACTION");
        let ids: Vec<i64> = c.query("SELECT id FROM t").await.unwrap();
        assert!(ids.is_empty());
        assert_eq!(
            in_trans(&c),
            Some(true),
            "{label}: a result set's terminator"
        );
        c.query_drop("COMMIT").await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: COMMIT");
        c.query_drop("BEGIN").await.unwrap();
        c.query_drop("CREATE TABLE u(x INT)").await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: DDL commits");
        let _ = c.disconnect().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_control_is_reported_after_each_statement() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); SELECT id FROM t; COMMIT; SELECT 1"
            )
            .await,
            [
                (true, Open),
                (true, Open),
                (true, Open),
                (true, Idle),
                (true, Idle)
            ],
            "{label}"
        );
        assert_eq!(
            states(
                &mut s,
                "BEGIN; INSERT INTO t VALUES (2, 0); CREATE TABLE u(x INT)"
            )
            .await,
            [(true, Open), (true, Open), (true, Idle)],
            "{label}: DDL commits"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_prepared_statement_sees_the_state_the_last_one_left() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            pending_states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); COMMIT; INSERT INTO t VALUES (2, 0)"
            )
            .await,
            [Idle, Open, Open, Idle],
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_sessions_report_idle() {
    for (label, fx) in my_fixtures("read_only = true").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            states(&mut s, "SELECT id FROM t; SELECT 1").await,
            [(true, Idle), (true, Idle)],
            "{label}"
        );
    }
}
