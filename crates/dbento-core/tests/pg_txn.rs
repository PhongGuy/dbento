//! Postgres manual transactions: `Session::begin`, `commit`, `rollback` and the reported state.
use crate::support::{pending_states, pg_fixture, run};
use dbento_core::{AiLogin, Limits, SessionOptions, TxnError, TxnState};

const SETUP: &str = "CREATE TABLE t(id int PRIMARY KEY)";

async fn exec(s: &mut dbento_core::Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

#[tokio::test]
async fn commit_makes_the_work_visible_to_another_session() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(s.transaction_state(), TxnState::Idle);
    s.begin().await.unwrap();
    assert_eq!(s.transaction_state(), TxnState::Open);
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    let count = "SELECT count(*)::text FROM t";
    assert_eq!(fx.db.scalar(count).await.as_deref(), Some("0"));
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), TxnState::Idle);
    assert_eq!(fx.db.scalar(count).await.as_deref(), Some("1"));
}

#[tokio::test]
async fn rollback_and_a_dropped_session_leave_nothing() {
    let fx = pg_fixture("").await;
    let admin = fx.db.admin().await;
    admin.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), TxnState::Idle);
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    drop(s);
    // The same key inserts once the server has rolled the dropped session back.
    admin
        .batch_execute("SET lock_timeout = '10s'; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn closing_a_session_with_an_open_transaction_rolls_it_back() {
    let fx = pg_fixture("").await;
    let admin = fx.db.admin().await;
    admin.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    s.close().await.unwrap();
    admin
        .batch_execute("SET lock_timeout = '10s'; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn a_typed_begin_and_commit_are_reported() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, "BEGIN").await;
    assert_eq!(s.transaction_state(), TxnState::Open);
    assert!(matches!(s.begin().await, Err(TxnError::AlreadyOpen)));
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    exec(&mut s, "COMMIT").await;
    assert_eq!(s.transaction_state(), TxnState::Idle);
    assert!(matches!(s.commit().await, Err(TxnError::NotOpen)));
    assert!(matches!(s.rollback().await, Err(TxnError::NotOpen)));
}

#[tokio::test]
async fn an_error_marks_the_transaction_failed_and_commit_sends_nothing() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        run(&mut s, "SELECT 1/0", Limits::default())
            .await
            .remove(0)
            .is_err()
    );
    assert_eq!(s.transaction_state(), TxnState::Failed);
    assert!(matches!(s.commit().await, Err(TxnError::Failed)));
    // Nothing was sent: the block is still there, failed, until the rollback.
    assert_eq!(s.transaction_state(), TxnState::Failed);
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), TxnState::Idle);
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("0")
    );
}

#[tokio::test]
async fn begin_is_refused_on_read_only_and_ai_sessions() {
    let fx = pg_fixture("read_only = true").await;
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.begin().await, Err(TxnError::ReadOnly)));
    assert_eq!(s.transaction_state(), TxnState::Idle);
    let fx = pg_fixture("").await;
    let mut opts = SessionOptions::default();
    opts.ai = Some(AiLogin::new(None));
    let mut s = fx.session(opts).await;
    assert!(matches!(s.begin().await, Err(TxnError::ReadOnly)));
}

#[tokio::test]
async fn a_commit_cut_off_mid_flight_is_unknown() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute(
            "CREATE TABLE t(id int PRIMARY KEY);
             CREATE FUNCTION die() RETURNS trigger LANGUAGE plpgsql AS $$
               BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); PERFORM pg_sleep(5); RETURN NULL; END $$;
             CREATE CONSTRAINT TRIGGER die_at_commit AFTER INSERT ON t
               DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION die();",
        )
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    exec(&mut s, "INSERT INTO t VALUES (1)").await;
    let e = s.commit().await.unwrap_err();
    assert!(matches!(e, TxnError::CommitUnknown(_)), "{e:?}");
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("0")
    );
}

#[cfg(feature = "libsql")]
#[tokio::test]
async fn an_engine_without_the_capability_is_unsupported_and_unknown() {
    let fx = crate::support::lq("").await;
    let mut s = fx
        .session("rw", serde_json::json!({}), SessionOptions::default())
        .await;
    assert!(matches!(s.begin().await, Err(TxnError::Unsupported)));
    assert!(matches!(s.commit().await, Err(TxnError::Unsupported)));
    assert_eq!(s.transaction_state(), TxnState::Unknown);
}

#[tokio::test]
async fn each_prepared_statement_sees_the_state_the_last_one_left() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    assert_eq!(
        pending_states(
            &mut s,
            "INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2)"
        )
        .await,
        [TxnState::Open, TxnState::Open, TxnState::Idle]
    );
}
