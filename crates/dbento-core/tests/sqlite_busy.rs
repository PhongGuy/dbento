//! A statement waiting on another connection's lock still answers a stop.

use std::time::{Duration, Instant};

use crate::support::{Fixture, run, sqlite_fixture, text};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions};

/// A second, plain connection on the session's file that takes a lock and keeps it.
fn holder(fx: &Fixture, lock: &str) -> rusqlite::Connection {
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    c.execute_batch(lock).unwrap();
    c
}

/// A session that has already read the schema, so preparing never waits on the lock.
async fn warm(fx: &Fixture, opts: SessionOptions) -> Session {
    let mut s = fx.session(opts).await;
    run(&mut s, "SELECT count(*) FROM t", Limits::default())
        .await
        .remove(0)
        .unwrap();
    s
}

/// Cancels the session's statement once `after` has passed.
fn cancel_after(s: &Session, after: Duration) {
    let handle = s.cancel_handle();
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        handle.cancel();
    });
}

/// Runs `sql` as one statement and times it.
async fn timed(s: &mut Session, sql: &str) -> (Result<(), ExecuteError>, Duration) {
    let start = Instant::now();
    let ran = run(s, sql, Limits::default()).await.remove(0).map(drop);
    (ran, start.elapsed())
}

#[tokio::test]
async fn a_cancel_ends_a_busy_wait() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER)", "");
    let _lock = holder(&fx, "BEGIN IMMEDIATE");
    let mut s = warm(&fx, SessionOptions::default()).await;
    cancel_after(&s, Duration::from_millis(200));
    let (ran, took) = timed(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(matches!(ran, Err(ExecuteError::Cancelled)), "gave {ran:?}");
    assert!(
        took < Duration::from_secs(1),
        "the cancel landed after {took:?}"
    );
}

#[tokio::test]
async fn a_statement_timeout_ends_a_busy_wait() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER)", "");
    let _lock = holder(&fx, "BEGIN IMMEDIATE");
    let mut opts = SessionOptions::default();
    opts.statement_timeout = Some(Duration::from_millis(300));
    let mut s = warm(&fx, opts).await;
    let (ran, took) = timed(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(matches!(ran, Err(ExecuteError::Timeout)), "gave {ran:?}");
    assert!(
        took < Duration::from_millis(1500),
        "the timeout landed after {took:?}"
    );
}

#[tokio::test]
async fn a_drain_cap_cut_ends_a_busy_wait() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER)", "");
    let lock = holder(&fx, "BEGIN IMMEDIATE");
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_millis(200));
    let mut s = warm(&fx, opts).await;
    let start = Instant::now();
    {
        // The caller gives up on the write while it waits on the lock.
        let mut script = s.script("INSERT INTO t VALUES (1)");
        let pending = script.next().await.unwrap().unwrap();
        let gave_up = tokio::time::timeout(
            Duration::from_millis(300),
            pending.execute(Limits::default()),
        )
        .await;
        assert!(gave_up.is_err(), "the write finished under a held lock");
    }
    let settled = tokio::time::timeout(Duration::from_secs(10), s.settle())
        .await
        .expect("settle outlived its cap");
    let took = start.elapsed();
    // A cut write's fate is the session's to report, exactly as for a cut mid-step.
    assert!(
        matches!(settled, Err(ExecuteError::StoppedAtDrainCap)),
        "settle gave {settled:?}"
    );
    assert!(
        took < Duration::from_secs(2),
        "the cut landed after {took:?}"
    );
    drop(lock);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn a_cancel_ends_a_read_only_busy_wait() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1)", "");
    let mut opts = SessionOptions::default();
    opts.force_read_only = true;
    let mut s = warm(&fx, opts).await;
    // A rollback journal's exclusive lock keeps every reader out.
    let _lock = holder(&fx, "BEGIN EXCLUSIVE; INSERT INTO t VALUES (2)");
    cancel_after(&s, Duration::from_millis(200));
    let (ran, took) = timed(&mut s, "SELECT v FROM t").await;
    assert!(matches!(ran, Err(ExecuteError::Cancelled)), "gave {ran:?}");
    assert!(
        took < Duration::from_secs(1),
        "the cancel landed after {took:?}"
    );
}

#[tokio::test]
async fn a_busy_wait_retries_until_the_lock_frees() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER)", "");
    let lock = holder(&fx, "BEGIN IMMEDIATE");
    let mut s = warm(&fx, SessionOptions::default()).await;
    let released = tokio::task::spawn_blocking(move || {
        std::thread::sleep(Duration::from_millis(300));
        lock.execute_batch("COMMIT").unwrap();
    });
    let (ran, _) = timed(&mut s, "INSERT INTO t VALUES (1)").await;
    ran.expect("the write gave up before the lock freed");
    released.await.unwrap();
    let ran = run(&mut s, "SELECT count(*) FROM t", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(ran.rows, vec![vec![text("1")]]);
}

#[tokio::test]
async fn a_busy_wait_gives_up_at_its_budget() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER)", "");
    let _lock = holder(&fx, "BEGIN IMMEDIATE");
    let mut opts = SessionOptions::default();
    opts.bounds.busy = Some(Duration::from_millis(300));
    let mut s = warm(&fx, opts).await;
    let (ran, took) = timed(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        matches!(&ran, Err(ExecuteError::Database { message, .. }) if message.contains("database is locked")),
        "gave {ran:?}"
    );
    assert!(
        took < Duration::from_millis(1500),
        "the wait ended after {took:?}"
    );
}
