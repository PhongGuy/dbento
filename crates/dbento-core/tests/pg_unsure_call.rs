//! A dropped CALL may have committed part of its work, so when closing tells its failure together
//! with a stop, the doubt about it is told as well.
use std::time::Duration;

use dbento_core::{Engine, ExecuteError, Limits, Session, SessionOptions, TxnError};

use crate::dropped_first_step::{abandon, bounded, closed, division_by_zero, settled};
use crate::support::{PgFixture, pg_fixture, run};

/// Commits a row after a second and then fails, or fails at the COMMIT inside a transaction.
const FAILING_CALL: &str = "CALL boom()";
/// Commits a row and then waits on the holder's open insert.
const WAITING_CALL: &str = "CALL waits()";
/// Waits on the holder's open insert.
const WAITING_INSERT: &str = "INSERT INTO t VALUES (1)";
/// Divides by zero after a second, since void's text is empty.
const FAILING_INSERT: &str = "INSERT INTO t SELECT 1 / length(pg_sleep(1)::text)";

const IN_DOUBT: &str = "the write may or may not have committed, so check before running it again";

/// A session with a drain cap of `drain` beside a holder whose open insert keeps key 1 of `t`.
async fn beside_a_holder(drain: Duration) -> (PgFixture, tokio_postgres::Client, Session) {
    let fx = pg_fixture("").await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute(
            "CREATE TABLE t(k int PRIMARY KEY); CREATE TABLE kept(k int); \
             CREATE PROCEDURE boom() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO kept VALUES (1); \
             PERFORM pg_sleep(1); COMMIT; RAISE EXCEPTION 'boom'; END $$; \
             CREATE PROCEDURE waits() LANGUAGE plpgsql AS $$ BEGIN INSERT INTO kept VALUES (1); \
             COMMIT; INSERT INTO t VALUES (1); END $$",
        )
        .await
        .unwrap();
    holder
        .batch_execute("BEGIN; INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(drain);
    let s = fx.session(opts).await;
    (fx, holder, s)
}

/// Long enough for the first statement to fail on its own.
const DRAIN: Duration = Duration::from_secs(2);

/// `r` must say that the session closed for `reason`, with the mark of a write in doubt and no
/// word about any other.
fn ended_in_doubt(r: &Result<(), ExecuteError>, reason: &str) {
    let e = r.as_ref().expect_err("the close tells the failure");
    assert_eq!(
        e.to_string(),
        format!("the session is closed: {reason}"),
        "the close's words"
    );
    assert!(e.write_unconfirmed() && e.closes_session(), "{e:?}");
}

async fn rows_kept(fx: &PgFixture) -> Option<String> {
    fx.db.scalar("SELECT count(*)::text FROM kept").await
}

#[tokio::test]
async fn closing_after_a_failed_call_and_a_stopped_insert_keeps_the_calls_doubt() {
    bounded(async {
        let (fx, _holder, mut s) = beside_a_holder(DRAIN).await;
        abandon(&mut s, FAILING_CALL).await;
        abandon(&mut s, WAITING_INSERT).await;
        let stop = ExecuteError::StoppedAtDrainCap;
        let reason = format!("an earlier statement failed: boom; {IN_DOUBT} (P0001); {stop}");
        ended_in_doubt(&closed(s).await, &reason);
        assert_eq!(rows_kept(&fx).await.as_deref(), Some("1"));
    })
    .await;
}

#[tokio::test]
async fn closing_after_a_failed_insert_and_a_stopped_call_keeps_the_calls_doubt() {
    bounded(async {
        let (fx, _holder, mut s) = beside_a_holder(DRAIN).await;
        abandon(&mut s, FAILING_INSERT).await;
        abandon(&mut s, WAITING_CALL).await;
        let stop = ExecuteError::StoppedAtDrainCap
            .unsure_write(Engine::Postgres, WAITING_CALL)
            .unwrap();
        let reason = format!("an earlier statement failed: division by zero (22012); {stop}");
        ended_in_doubt(&closed(s).await, &reason);
        assert_eq!(rows_kept(&fx).await.as_deref(), Some("1"));
    })
    .await;
}

#[tokio::test]
async fn closing_after_a_call_that_timed_out_and_a_stopped_insert_keeps_the_calls_doubt() {
    bounded(async {
        let (fx, _holder, mut s) = beside_a_holder(Duration::from_secs(5)).await;
        run(&mut s, "SET statement_timeout = '3s'", Limits::default())
            .await
            .remove(0)
            .unwrap();
        abandon(&mut s, WAITING_CALL).await;
        // Waits for the CALL's timeout, and lets the insert reach the cap instead of one.
        run(&mut s, "SET statement_timeout = 0", Limits::default())
            .await
            .remove(0)
            .unwrap();
        abandon(&mut s, WAITING_INSERT).await;
        let (late, stop) = (ExecuteError::Timeout, ExecuteError::StoppedAtDrainCap);
        let reason = format!("an earlier statement failed: {late}; {IN_DOUBT}; {stop}");
        ended_in_doubt(&closed(s).await, &reason);
        assert_eq!(rows_kept(&fx).await.as_deref(), Some("1"));
    })
    .await;
}

// Its COMMIT is refused inside the user's transaction, so the CALL saved nothing.
#[tokio::test]
async fn a_failed_call_in_a_transaction_leaves_no_doubt_beside_a_stopped_insert() {
    bounded(async {
        let (fx, _holder, mut s) = beside_a_holder(DRAIN).await;
        s.begin().await.unwrap();
        abandon(&mut s, FAILING_CALL).await;
        let refused = s.commit().await;
        assert!(matches!(refused, Err(TxnError::Failed)), "{refused:?}");
        s.rollback().await.unwrap();
        abandon(&mut s, WAITING_INSERT).await;
        let c = closed(s).await;
        let Err(e @ ExecuteError::SessionEnded { reason }) = &c else {
            panic!("{c:?}");
        };
        assert!(!e.write_unconfirmed(), "{e}");
        let stop = ExecuteError::StoppedAtDrainCap.to_string();
        assert!(
            reason.contains("(2D000)") && !reason.contains(IN_DOUBT) && reason.ends_with(&stop),
            "{reason}"
        );
        assert_eq!(rows_kept(&fx).await.as_deref(), Some("0"));
    })
    .await;
}

// The settle tells only the stop, so the close still owes the failure, and with a CALL its doubt.
#[tokio::test]
async fn closing_after_a_settle_told_the_stop_keeps_the_doubt_of_a_failed_call() {
    bounded(async {
        for call in [true, false] {
            let (_fx, _holder, mut s) = beside_a_holder(DRAIN).await;
            abandon(&mut s, if call { FAILING_CALL } else { FAILING_INSERT }).await;
            abandon(&mut s, WAITING_INSERT).await;
            let r = settled(&mut s).await;
            assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
            let c = closed(s).await;
            if call {
                let reason = format!("an earlier statement failed: boom; {IN_DOUBT} (P0001)");
                ended_in_doubt(&c, &reason);
            } else {
                assert!(division_by_zero(&c), "{c:?}");
            }
        }
    })
    .await;
}

#[tokio::test]
async fn a_failed_call_stays_in_doubt_behind_an_earlier_failed_insert() {
    bounded(async {
        for stopped in [true, false] {
            let (_fx, _holder, mut s) = beside_a_holder(DRAIN).await;
            abandon(&mut s, FAILING_INSERT).await;
            abandon(&mut s, FAILING_CALL).await;
            let both = format!(
                "an earlier statement failed: division by zero (22012); boom; {IN_DOUBT} (P0001)"
            );
            if stopped {
                abandon(&mut s, WAITING_INSERT).await;
                let stop = ExecuteError::StoppedAtDrainCap;
                ended_in_doubt(&closed(s).await, &format!("{both}; {stop}"));
            } else {
                let e = settled(&mut s).await.expect_err("both failures are due");
                assert_eq!(e.to_string(), both);
                assert!(e.write_unconfirmed() && !e.closes_session(), "{e:?}");
                settled(&mut s).await.unwrap();
                closed(s).await.unwrap();
            }
        }
    })
    .await;
}

// The server answers a cancelled COMMIT only when it rolled the transaction back.
#[tokio::test]
async fn a_commit_stopped_at_the_cap_leaves_no_doubt_beside_a_failed_insert() {
    bounded(async {
        for typed in [true, false] {
            let (fx, holder, mut s) = beside_a_holder(DRAIN).await;
            fx.db
                .admin()
                .await
                .batch_execute("CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
                .await
                .unwrap();
            // The session's COMMIT checks the same key and waits for this insert.
            holder
                .batch_execute("INSERT INTO d VALUES (1)")
                .await
                .unwrap();
            abandon(&mut s, FAILING_INSERT).await;
            s.begin().await.unwrap();
            run(&mut s, "INSERT INTO d VALUES (1)", Limits::default())
                .await
                .remove(0)
                .unwrap();
            if typed {
                abandon(&mut s, "COMMIT").await;
            } else {
                let commit = tokio::time::timeout(Duration::from_millis(300), s.commit()).await;
                assert!(commit.is_err(), "the commit answered: {commit:?}");
            }
            let c = closed(s).await;
            let Err(e @ ExecuteError::SessionEnded { reason }) = &c else {
                panic!("typed {typed}: {c:?}");
            };
            assert!(!e.write_unconfirmed(), "typed {typed}: {e}");
            let stop = ExecuteError::StoppedAtDrainCap;
            assert_eq!(
                *reason,
                format!("an earlier statement failed: division by zero (22012); {stop}")
            );
            let saved = fx.db.scalar("SELECT count(*)::text FROM d").await;
            assert_eq!(saved.as_deref(), Some("0"), "typed {typed}");
        }
    })
    .await;
}
