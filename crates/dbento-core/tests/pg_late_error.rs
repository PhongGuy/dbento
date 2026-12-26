//! An error the server sends after a statement's "done", when the statement had already
//! committed: it changes nothing about what was saved.
use crate::dropped_first_step::{bounded, closed, polled_once, settled};
use crate::support::{PgFixture, collect, named, pg_fixture, run, values};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions, TxnState};

/// A deferred trigger on `t` that cancels its own statement inside the commit. The commit does
/// not look for a cancel, so the next thing the server logs raises it.
const CANCELS_ITS_COMMIT: &str = "CREATE TABLE t(k int); \
    CREATE FUNCTION cancel_self() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
      RETURN CASE WHEN pg_cancel_backend(pg_backend_pid()) THEN NULL::t END; END $$; \
    CREATE CONSTRAINT TRIGGER cancels AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
    FOR EACH ROW EXECUTE FUNCTION cancel_self()";

/// A session whose every statement is logged with its duration, which the server does after it
/// has committed the statement and said that it is done.
async fn logged_session(setup: &str) -> (PgFixture, Session) {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    all(&mut s, "SET log_min_duration_statement = 0").await;
    (fx, s)
}

/// Runs every statement of `sql`; none may fail.
async fn all(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        assert!(r.is_ok(), "{sql}: {:?}", r.err());
    }
}

async fn saved(fx: &PgFixture) -> String {
    let count = fx.db.scalar("SELECT count(*)::text FROM t").await;
    count.unwrap()
}

#[tokio::test]
async fn a_saved_write_is_no_failure_when_an_error_follows_its_end() {
    bounded(async {
        for sql in [
            "INSERT INTO t VALUES (1)",
            "INSERT INTO t VALUES (1) RETURNING k",
            "BEGIN; INSERT INTO t VALUES (1); COMMIT",
        ] {
            let (fx, mut s) = logged_session(CANCELS_ITS_COMMIT).await;
            all(&mut s, sql).await;
            assert_eq!(s.transaction_state(), TxnState::Idle, "{sql}");
            assert_eq!(saved(&fx).await, "1", "{sql}");
            all(&mut s, "SELECT 1").await;
            settled(&mut s).await.unwrap();
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_commit_is_no_failure_when_an_error_follows_its_end() {
    bounded(async {
        let (fx, mut s) = logged_session(CANCELS_ITS_COMMIT).await;
        s.begin().await.unwrap();
        all(&mut s, "INSERT INTO t VALUES (1)").await;
        s.commit().await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Idle);
        assert_eq!(saved(&fx).await, "1");
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_dropped_write_that_was_saved_settles_well_when_an_error_follows_its_end() {
    bounded(async {
        for by_close in [false, true] {
            let (fx, mut s) = logged_session(CANCELS_ITS_COMMIT).await;
            {
                let mut script = s.script("INSERT INTO t VALUES (1)");
                let pending = script.next().await.unwrap().unwrap();
                let sent = polled_once(pending.execute(Limits::default())).await;
                assert!(sent.is_pending(), "the insert answered on its first poll");
            }
            if !by_close {
                settled(&mut s).await.unwrap();
            }
            closed(s).await.unwrap();
            assert_eq!(saved(&fx).await, "1", "by close {by_close}");
        }
    })
    .await;
}

// With values the commit comes after the "done", so an error there still undoes the write.
#[tokio::test]
async fn a_write_with_values_that_its_commit_refuses_stays_an_error() {
    bounded(async {
        let setup = "CREATE TABLE t(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)";
        let (fx, mut s) = logged_session(setup).await;
        let v = values(&[(named(":v"), Some("1"))]);
        let r = {
            let sql = "INSERT INTO t VALUES (:v), (1)";
            let mut script = s.script_with(sql, &v).unwrap();
            let pending = script.next().await.unwrap().unwrap();
            collect(pending, Limits::default()).await.map(|_| ())
        };
        assert!(
            matches!(&r, Err(ExecuteError::Database { code, .. }) if code == "23505"),
            "{r:?}"
        );
        assert_eq!(saved(&fx).await, "0");
    })
    .await;
}

// In an open transaction the statement has saved nothing yet, and the error fails the block.
#[tokio::test]
async fn an_error_after_a_writes_end_in_an_open_transaction_stays_an_error() {
    bounded(async {
        let setup = CANCELS_ITS_COMMIT.replace(
            "CONSTRAINT TRIGGER cancels AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED",
            "TRIGGER cancels AFTER INSERT ON t",
        );
        let (fx, mut s) = logged_session(&setup).await;
        s.begin().await.unwrap();
        let r = run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .map(|_| ());
        assert!(matches!(r, Err(ExecuteError::Timeout)), "{r:?}");
        assert_eq!(s.transaction_state(), TxnState::Failed);
        s.rollback().await.unwrap();
        assert_eq!(saved(&fx).await, "0");
    })
    .await;
}

// With this setting the server reads a quote that Dbento's lexer does not, so two statements stay
// one piece. Sent as one, the first one's "done" would come before its commit.
#[tokio::test]
async fn two_statements_that_could_not_be_told_apart_stay_an_error_and_save_nothing() {
    bounded(async {
        let (fx, mut s) = logged_session("CREATE TABLE t(k text)").await;
        all(&mut s, "SET standard_conforming_strings = off").await;
        let sql = r"INSERT INTO t VALUES ('\''); SELECT 1 / 0";
        let mut ran = run(&mut s, sql, Limits::default()).await;
        assert_eq!(ran.len(), 1, "the text was split");
        let e = ran.remove(0).map(|_| ()).unwrap_err();
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "42601"),
            "{e:?}"
        );
        assert!(!e.write_unconfirmed(), "{e}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
        assert_eq!(saved(&fx).await, "0");
    })
    .await;
}
