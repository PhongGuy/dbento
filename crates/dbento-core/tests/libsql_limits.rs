//! Limits, park, cancel, timeout and settle on sqld.
#![cfg(feature = "libsql")]
use std::time::{Duration, Instant};

use crate::support::{failure, lq, one, text};
use dbento_core::{
    Engine, ExecuteError, ExplainMode, Limits, OnTruncate, Session, SessionOptions, TruncatedBy,
    explain_request,
};
use serde_json::json;

/// About 300 million rows: never read to its end inside a test.
const MANY: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 300000000) SELECT x FROM c";
/// About 56 s of server work with one row at the end (P6).
const SLOW: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 300000000) SELECT sum(x) FROM c";

fn rw() -> serde_json::Value {
    json!({})
}

fn limited(rows: u64, on: OnTruncate) -> Limits {
    let mut l = Limits::default();
    l.max_rows = Some(rows);
    l.on_truncate = on;
    l
}

/// Executes `sql` and reads until the stream yields `None`; the row count and the outcome.
async fn read_parked(s: &mut Session, sql: &str, limits: Limits) -> (usize, dbento_core::Outcome) {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limits).await.unwrap();
    let mut rows = 0;
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    (rows, stream.outcome().unwrap().clone())
}

#[tokio::test]
async fn a_byte_limit_cuts_a_read() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let mut l = Limits::default();
    l.max_bytes = Some(100);
    let ran = one(&mut s, MANY, l).await;
    assert!(ran.rows.len() < 100, "{}", ran.rows.len());
    assert_eq!(ran.outcome.truncated_by, Some(TruncatedBy::Bytes));
}

#[tokio::test]
async fn a_row_limit_never_rewrites_the_statement_and_a_cut_read_keeps_the_session() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let started = Instant::now();
    let ran = one(&mut s, MANY, limited(5, OnTruncate::Drain)).await;
    assert_eq!((ran.sql.as_str(), ran.rows.len()), (MANY, 5));
    assert_eq!(ran.outcome.truncated_by, Some(TruncatedBy::Rows));
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the read was dropped, not drained"
    );
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn a_parked_read_extends_then_settles_at_once_and_the_session_goes_on() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    {
        let mut script = s.script(MANY);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(10, OnTruncate::Park)).await.unwrap();
        let mut rows = 0;
        while let Some(b) = stream.next_batch().await.unwrap() {
            rows += b.len();
        }
        stream.extend(Some(5)).await.unwrap();
        while let Some(b) = stream.next_batch().await.unwrap() {
            rows += b.len();
        }
        assert_eq!(rows, 15);
        assert!(stream.outcome().unwrap().truncated);
    }
    let started = Instant::now();
    s.settle().await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn a_parked_write_inside_a_transaction_drains_and_commit_keeps_its_rows() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_park_ins(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    let insert = "INSERT INTO lq_park_ins WITH RECURSIVE c(x) AS \
                  (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 500) SELECT x FROM c RETURNING x";
    let (rows, outcome) = read_parked(&mut s, insert, limited(10, OnTruncate::Park)).await;
    assert_eq!((rows, outcome.truncated), (10, true));
    s.settle().await.unwrap();
    one(&mut s, "COMMIT", Limits::default()).await;
    assert_eq!(fx.text("SELECT count(*) FROM lq_park_ins").await, "500");
}

#[tokio::test]
async fn a_parked_read_inside_a_transaction_drains_and_the_transaction_survives() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_park_read(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    one(
        &mut s,
        "INSERT INTO lq_park_read VALUES (1)",
        Limits::default(),
    )
    .await;
    let read = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 20000) SELECT x FROM c";
    let (rows, _) = read_parked(&mut s, read, limited(10, OnTruncate::Park)).await;
    assert_eq!(rows, 10);
    s.settle().await.unwrap();
    one(&mut s, "COMMIT", Limits::default()).await;
    assert_eq!(fx.text("SELECT count(*) FROM lq_park_read").await, "1");
}

#[tokio::test]
async fn a_truncated_write_drains_to_its_end_in_autocommit() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_drain_ins(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let insert = "INSERT INTO lq_drain_ins WITH RECURSIVE c(x) AS \
                  (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5000) SELECT x FROM c RETURNING x";
    let ran = one(&mut s, insert, limited(5, OnTruncate::Drain)).await;
    assert_eq!(ran.rows.len(), 5);
    assert_eq!(fx.text("SELECT count(*) FROM lq_drain_ins").await, "5000");
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn a_write_dropped_after_its_first_batch_is_drained_before_the_next_statement() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_drop_ins(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    {
        let insert = "INSERT INTO lq_drop_ins WITH RECURSIVE c(x) AS \
                      (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5000) SELECT x FROM c RETURNING x";
        let mut script = s.script(insert);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        assert!(
            stream.next_batch().await.unwrap().is_some(),
            "one batch, then the drop"
        );
    }
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
    assert_eq!(fx.text("SELECT count(*) FROM lq_drop_ins").await, "5000");
}

#[tokio::test]
async fn a_drain_past_its_bound_stops_the_statement_and_closes_the_session() {
    let fx = lq("").await;
    let mut o = SessionOptions::default();
    o.bounds.drain = Some(Duration::from_secs(2));
    let mut s = fx.session("rw", rw(), o).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    let (rows, _) = read_parked(&mut s, MANY, limited(10, OnTruncate::Park)).await;
    assert_eq!(rows, 10);
    let started = Instant::now();
    assert!(matches!(
        s.settle().await,
        Err(ExecuteError::StoppedAtDrainCap)
    ));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert!(matches!(
        failure(&mut s, "SELECT 1").await,
        ExecuteError::SessionClosed
    ));
}

#[tokio::test]
async fn close_on_truncate_closes_the_session() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    assert_eq!(
        one(&mut s, MANY, limited(5, OnTruncate::Close))
            .await
            .rows
            .len(),
        5
    );
    assert!(matches!(
        failure(&mut s, "SELECT 1").await,
        ExecuteError::SessionClosed
    ));
}

#[tokio::test]
async fn a_write_cut_under_close_is_unconfirmed_at_settle_and_close() {
    const BOUND: Duration = Duration::from_secs(20);
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_close_ins(x)").await;
    let insert = "INSERT INTO lq_close_ins WITH RECURSIVE c(x) AS \
                  (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5000) SELECT x FROM c RETURNING x";
    for settles in [true, false] {
        let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
        let cut = read_parked(&mut s, insert, limited(5, OnTruncate::Close));
        let (rows, outcome) = tokio::time::timeout(BOUND, cut).await.unwrap();
        assert_eq!((rows, outcome.truncated), (5, true));
        let end = async move {
            if settles {
                s.settle().await
            } else {
                s.close().await
            }
        };
        let end = tokio::time::timeout(BOUND, end).await.unwrap();
        assert!(
            matches!(end, Err(ExecuteError::WriteUnconfirmed)),
            "settles {settles}: {end:?}"
        );
    }
}

#[tokio::test]
async fn a_write_cut_inside_a_transaction_says_it_was_rolled_back_and_it_was() {
    const BOUND: Duration = Duration::from_secs(20);
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_close_txn(x)").await;
    let insert = "INSERT INTO lq_close_txn WITH RECURSIVE c(x) AS \
                  (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5000) SELECT x FROM c RETURNING x";
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    let cut = read_parked(&mut s, insert, limited(5, OnTruncate::Close));
    let (rows, outcome) = tokio::time::timeout(BOUND, cut).await.unwrap();
    assert_eq!((rows, outcome.truncated), (5, true));
    let settled = tokio::time::timeout(BOUND, s.settle()).await.unwrap();
    assert!(
        matches!(&settled, Err(e @ ExecuteError::SessionEnded { reason })
            if reason.contains("rolled back") && !e.write_unconfirmed()),
        "{settled:?}"
    );
    assert_eq!(fx.text("SELECT count(*) FROM lq_close_txn").await, "0");
}

/// Cancels `s`'s running statement after 300 ms, while `sql` runs.
async fn cancelled(s: &mut Session, sql: &str) -> ExecuteError {
    let cancel = s.cancel_handle();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let e = failure(s, sql).await;
    canceller.await.unwrap();
    e
}

#[tokio::test]
async fn a_cancelled_read_outside_a_transaction_keeps_the_session() {
    let fx = lq("").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    let started = Instant::now();
    assert!(matches!(
        cancelled(&mut s, SLOW).await,
        ExecuteError::Cancelled
    ));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn a_cancel_inside_a_transaction_ends_the_session_and_rolls_it_back() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_cancel_txn(x)").await;
    let mut s = fx.session("rw", rw(), SessionOptions::default()).await;
    one(&mut s, "BEGIN", Limits::default()).await;
    one(
        &mut s,
        "INSERT INTO lq_cancel_txn VALUES (1)",
        Limits::default(),
    )
    .await;
    assert!(matches!(
        cancelled(&mut s, SLOW).await,
        ExecuteError::Cancelled
    ));
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    assert!(failure(&mut s, "SELECT 1").await.closes_session());
    // A transaction still open would hold the write lock, so a prompt autocommit write proves
    // it was rolled back rather than merely uncommitted.
    tokio::time::timeout(
        Duration::from_secs(3),
        fx.exec("INSERT INTO lq_cancel_txn VALUES (2)"),
    )
    .await
    .expect("the write lock is free");
    assert_eq!(
        fx.text("SELECT group_concat(x) FROM lq_cancel_txn").await,
        "2"
    );
}

#[tokio::test]
async fn a_timed_out_read_keeps_the_session() {
    let fx = lq("").await;
    let mut o = SessionOptions::default();
    o.statement_timeout = Some(Duration::from_secs(1));
    let mut s = fx.session("rw", rw(), o).await;
    let started = Instant::now();
    assert!(matches!(failure(&mut s, SLOW).await, ExecuteError::Timeout));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        one(&mut s, "SELECT 1", Limits::default()).await.rows,
        [vec![text("1")]]
    );
}

#[tokio::test]
async fn a_statement_and_its_plan_run_under_a_timeout_in_and_out_of_a_transaction() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_timed(x); INSERT INTO lq_timed VALUES (1)")
        .await;
    let mut o = SessionOptions::default();
    o.statement_timeout = Some(Duration::from_secs(10));
    let mut s = fx.session("rw", rw(), o).await;
    let sql = "SELECT x FROM lq_timed";
    let plan = explain_request(Engine::Libsql, sql, ExplainMode::Plan).unwrap();
    for held in [false, true] {
        if held {
            one(&mut s, "BEGIN", Limits::default()).await;
        }
        let raw = s.explain(&plan).await.unwrap().raw;
        assert!(raw.contains("SCAN lq_timed"), "held {held}: {raw}");
        assert_eq!(
            one(&mut s, sql, Limits::default()).await.rows,
            [vec![text("1")]],
            "held {held}"
        );
    }
    one(&mut s, "COMMIT", Limits::default()).await;
    s.close().await.unwrap();
}
