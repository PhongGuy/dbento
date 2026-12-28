#![cfg(feature = "duckdb")]
//! A write inside a WITH, which DuckDB saves only when its rows are read to the end: whatever
//! ends the reading early, the write is kept, or the caller hears that it was not.
use std::future::Future;
use std::time::Duration;

use crate::support::{Cell, DuckFixture, duckdb_fixture, run, text};
use dbento_core::{
    Engine, ExecuteError, Limits, OnTruncate, ResultStream, Session, SessionOptions, TruncatedBy,
    TxnError, TxnState,
};

const SETUP: &str = "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(200000); \
     CREATE TABLE u(a BIGINT); CREATE TABLE early(a INTEGER); CREATE SEQUENCE s; \
     CREATE VIEW hidden AS SELECT nextval('s') AS n FROM range(200000)";
const DELETE: &str = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
/// `DELETE` with 10^13 rows after it, so nothing reads it to its end within a test.
const ENDLESS: &str = "WITH d AS (DELETE FROM t RETURNING a) \
     SELECT 1 FROM range(10000000) x, range(1000000) y";
const BEGIN: &str = "BEGIN TRANSACTION; INSERT INTO early VALUES (1)";

/// Fails a test that would otherwise hang on a statement nothing ends.
async fn bounded<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .expect("it ends in time")
}

fn rows(n: u64, on: OnTruncate) -> Limits {
    let mut l = Limits::default();
    l.max_rows = Some(n);
    l.on_truncate = on;
    l
}

async fn exec(s: &mut Session, sql: &str) {
    for r in bounded(run(s, sql, Limits::default())).await {
        r.unwrap();
    }
}

/// A session on `fx`, inside a transaction with an earlier write when `txn`.
async fn session(fx: &DuckFixture, txn: bool) -> Session {
    session_with(fx, txn, SessionOptions::default()).await
}

async fn session_with(fx: &DuckFixture, txn: bool, options: SessionOptions) -> Session {
    let mut s = fx.session(options).await;
    if txn {
        exec(&mut s, BEGIN).await;
    }
    s
}

/// Commits what `txn` opened, which must still be open.
async fn commit(s: &mut Session, txn: bool) {
    if txn {
        assert_eq!(s.transaction_state(), TxnState::Open, "before the commit");
        bounded(s.commit()).await.unwrap();
    }
}

/// The rows of `table`, read by another session.
async fn count(fx: &DuckFixture, table: &str) -> Cell {
    bounded(fx.scalar(&format!("SELECT count(*) FROM {table}"))).await
}

/// Asserts what another session sees of the write and of the transaction's earlier one.
async fn left(fx: &DuckFixture, t: &str, early: bool, what: &str) {
    assert_eq!(count(fx, "t").await, text(t), "{what}");
    let early = if early { "1" } else { "0" };
    assert_eq!(count(fx, "early").await, text(early), "{what}");
}

async fn read(stream: &mut ResultStream<'_>) -> Result<usize, ExecuteError> {
    let mut rows = 0;
    while let Some(batch) = bounded(stream.next_batch()).await? {
        rows += batch.len();
    }
    Ok(rows)
}

/// Makes the last row of a result fail only once the first ones were handed over.
async fn one_row_at_a_time(s: &mut Session) {
    exec(s, "SET threads = 1; SET streaming_buffer_size = '64KB'").await;
}

/// Reads one batch of `sql` and drops its stream.
async fn drop_after_a_batch(s: &mut Session, sql: &str) {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = bounded(p.execute(Limits::default())).await.unwrap();
    let first = bounded(stream.next_batch()).await.unwrap();
    assert!(first.is_some(), "{sql} has rows");
}

/// Runs the one statement `sql`, which must fail.
async fn failure(s: &mut Session, sql: &str, limits: Limits) -> ExecuteError {
    let ran = bounded(run(s, sql, limits)).await.pop().unwrap();
    ran.err().unwrap_or_else(|| panic!("{sql} ran"))
}

/// The limit of a session whose endless statement must time out. It covers the session's short
/// statements too, so it leaves them room on a busy machine; the endless one outlasts any limit.
const STATEMENT_LIMIT: Duration = Duration::from_secs(3);

fn with_timeout() -> SessionOptions {
    let mut o = SessionOptions::default();
    o.statement_timeout = Some(STATEMENT_LIMIT);
    o
}

#[tokio::test]
async fn a_row_cut_keeps_the_write_however_it_is_written() {
    for (sql, t, u) in [
        (DELETE, "0", "0"),
        (
            "WITH d AS (DELETE FROM t RETURNING 1a) SELECT * FROM d",
            "0",
            "0",
        ),
        (
            "WITH d AS (INSERT INTO t FROM range(200000) RETURNING a) SELECT a FROM d",
            "400000",
            "0",
        ),
        (
            "WITH d AS (UPDATE t SET a = NULL RETURNING 1) SELECT * FROM d",
            "200000",
            "0",
        ),
        (
            "(WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d)",
            "0",
            "0",
        ),
        ("WITH d AS (DELETE FROM t RETURNING a) FROM d", "0", "0"),
        (
            "WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM range(200000)",
            "0",
            "0",
        ),
        (
            "WITH d AS (DELETE FROM t RETURNING a), e AS (INSERT INTO u FROM range(5000) \
             RETURNING a) SELECT a FROM d UNION ALL SELECT a FROM e",
            "0",
            "5000",
        ),
        // DuckDB binds the write without a RETURNING first here, so the other one still streams.
        (
            "WITH d AS (DELETE FROM t RETURNING a), e AS (INSERT INTO u FROM range(5000)) \
             SELECT * FROM range(200000)",
            "0",
            "5000",
        ),
        (
            "WITH e AS (INSERT INTO u FROM range(5000)), d AS (DELETE FROM t RETURNING a) \
             SELECT a FROM d",
            "0",
            "5000",
        ),
        (
            "WITH e AS (INSERT INTO u FROM range(5000)) SELECT * FROM range(200000)",
            "200000",
            "5000",
        ),
        (
            "WITH d AS (DELETE FROM t RETURNING a) SELECT a AS pivot FROM d",
            "0",
            "0",
        ),
        (
            "WITH d AS (DELETE FROM t RETURNING a, a % 3 AS k) \
             PIVOT d ON k IN (0, 1, 2) USING count(*) GROUP BY a",
            "0",
            "0",
        ),
        (
            "WITH d AS (DELETE FROM t RETURNING a) PIVOT d USING count(*) GROUP BY a",
            "0",
            "0",
        ),
        (
            "WITH d AS (DELETE FROM t RETURNING a, a % 3 AS k) \
             FROM d PIVOT (count(*) FOR k IN (0, 1, 2) GROUP BY a)",
            "0",
            "0",
        ),
    ] {
        for txn in [false, true] {
            let fx = duckdb_fixture(SETUP, "");
            let mut s = session(&fx, txn).await;
            let r = bounded(run(&mut s, sql, rows(3, OnTruncate::Drain)))
                .await
                .remove(0)
                .unwrap();
            assert_eq!(r.rows.len(), 3, "{sql}");
            assert_eq!(r.outcome.truncated_by, Some(TruncatedBy::Rows), "{sql}");
            commit(&mut s, txn).await;
            left(&fx, t, txn, sql).await;
            assert_eq!(count(&fx, "u").await, text(u), "{sql}");
            if sql.contains("UPDATE") {
                assert_eq!(count(&fx, "t WHERE a IS NULL").await, text("200000"));
            }
            s.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_byte_cut_keeps_the_write_in_every_mode_that_keeps_the_session() {
    for on in [OnTruncate::Drain, OnTruncate::Park] {
        for txn in [false, true] {
            let fx = duckdb_fixture(SETUP, "");
            let mut s = session(&fx, txn).await;
            let mut limits = rows(100, on);
            limits.max_bytes = Some(5);
            let r = bounded(run(&mut s, DELETE, limits))
                .await
                .remove(0)
                .unwrap();
            assert_eq!(r.outcome.truncated_by, Some(TruncatedBy::Bytes));
            commit(&mut s, txn).await;
            left(&fx, "0", txn, &format!("{on:?} {txn}")).await;
            s.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_cut_that_closes_the_session_keeps_the_write_first() {
    for bytes in [None, Some(5)] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, false).await;
        let mut limits = rows(3, OnTruncate::Close);
        limits.max_bytes = bytes;
        let r = bounded(run(&mut s, DELETE, limits))
            .await
            .remove(0)
            .unwrap();
        assert!(r.outcome.truncated);
        let next = failure(&mut s, "SELECT 1", Limits::default()).await;
        assert!(matches!(next, ExecuteError::SessionClosed), "{next:?}");
        left(&fx, "0", false, &format!("{bytes:?}")).await;
    }
}

#[tokio::test]
async fn a_parked_write_goes_on_and_giving_it_up_keeps_it() {
    for read_on in [true, false] {
        for txn in [false, true] {
            let what = format!("read on {read_on}, transaction {txn}");
            let fx = duckdb_fixture(SETUP, "");
            let mut s = session(&fx, txn).await;
            {
                let mut script = s.script(DELETE);
                let p = script.next().await.unwrap().unwrap();
                let mut stream = bounded(p.execute(rows(3, OnTruncate::Park))).await.unwrap();
                assert_eq!(read(&mut stream).await.unwrap(), 3);
                assert_eq!(count(&fx, "t").await, text("200000"), "held: {what}");
                stream.extend(Some(4)).await.unwrap();
                assert_eq!(read(&mut stream).await.unwrap(), 4);
                if read_on {
                    stream.extend(None).await.unwrap();
                    assert_eq!(read(&mut stream).await.unwrap(), 199_993);
                }
            }
            bounded(s.settle()).await.unwrap();
            commit(&mut s, txn).await;
            left(&fx, "0", txn, &what).await;
            s.close().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_result_that_cannot_be_shown_says_that_the_write_was_kept_and_it_was() {
    let sql = "WITH d AS (DELETE FROM t RETURNING a) SELECT a, TIMETZ '12:00:00+02' AS l FROM d";
    for txn in [false, true] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, txn).await;
        let e = failure(&mut s, sql, Limits::default()).await;
        let ExecuteError::Unreadable {
            reason, applied, ..
        } = &e
        else {
            panic!("{e:?}");
        };
        assert!(*applied && reason.contains("were applied"), "{reason}");
        commit(&mut s, txn).await;
        left(&fx, "0", txn, sql).await;
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_failure_after_an_unshown_column_is_the_one_told() {
    let sql = "WITH d AS (DELETE FROM t RETURNING a) SELECT TIMETZ '12:00:00+02' AS l, \
         CASE WHEN a = 199999 THEN error('late') ELSE a END FROM d";
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    let e = failure(&mut s, sql, Limits::default()).await;
    assert!(
        matches!(&e, ExecuteError::Database { message, .. } if message.contains("late")),
        "{e:?}"
    );
    left(&fx, "200000", false, sql).await;
}

#[tokio::test]
async fn a_failure_past_the_row_limit_is_told_after_the_rows() {
    let sql = "WITH d AS (DELETE FROM t RETURNING a) \
         SELECT CASE WHEN a = 199999 THEN error('late') ELSE a END FROM d";
    for txn in [false, true] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, txn).await;
        one_row_at_a_time(&mut s).await;
        {
            let mut script = s.script(sql);
            let p = script.next().await.unwrap().unwrap();
            let mut stream = bounded(p.execute(rows(3, OnTruncate::Drain)))
                .await
                .unwrap();
            let first = bounded(stream.next_batch()).await.unwrap();
            assert_eq!(first.map(|b| b.len()), Some(3), "the rows come first");
            let e = read(&mut stream).await.unwrap_err();
            assert!(
                matches!(&e, ExecuteError::Database { message, .. } if message.contains("late")),
                "{e:?}"
            );
        }
        bounded(s.settle()).await.unwrap();
        let state = if txn {
            TxnState::Failed
        } else {
            TxnState::Idle
        };
        assert_eq!(s.transaction_state(), state);
        left(&fx, "200000", false, sql).await;
    }
}

#[tokio::test]
async fn a_dropped_stream_keeps_the_write() {
    for txn in [false, true] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, txn).await;
        drop_after_a_batch(&mut s, DELETE).await;
        bounded(s.settle()).await.unwrap();
        commit(&mut s, txn).await;
        left(&fx, "0", txn, "dropped").await;
        s.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_dropped_execute_keeps_the_write() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    {
        let mut script = s.script(DELETE);
        let p = script.next().await.unwrap().unwrap();
        // Polled once, so the worker has the statement and its caller is gone.
        let gone = tokio::time::timeout(Duration::ZERO, p.execute(Limits::default())).await;
        drop(gone);
    }
    bounded(s.settle()).await.unwrap();
    left(&fx, "0", false, "dropped execute").await;
}

#[tokio::test]
async fn a_failure_after_the_stream_was_dropped_is_told_by_settle_or_close() {
    let sql = "WITH d AS (DELETE FROM t RETURNING a) \
         SELECT CASE WHEN a = 199999 THEN error('late') ELSE a END FROM d";
    for settles in [true, false] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, false).await;
        one_row_at_a_time(&mut s).await;
        drop_after_a_batch(&mut s, sql).await;
        let told = if settles {
            let told = bounded(s.settle()).await;
            bounded(s.settle()).await.expect("it is told once");
            told
        } else {
            bounded(s.close()).await
        };
        assert!(
            matches!(&told, Err(ExecuteError::Database { message, .. }) if message.contains("late")),
            "settles {settles}: {told:?}"
        );
        left(&fx, "200000", false, sql).await;
    }
}

/// The failure waits in the stream, unread, when the stream goes.
#[tokio::test]
async fn a_failure_left_in_a_dropped_stream_is_told_by_settle_or_close() {
    let sql = "WITH d AS (DELETE FROM t RETURNING a) \
         SELECT CASE WHEN a >= 0 THEN error('first') ELSE a END FROM d";
    for settles in [true, false] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, false).await;
        {
            let mut script = s.script(sql);
            let p = script.next().await.unwrap().unwrap();
            let stream = bounded(p.execute(Limits::default())).await.unwrap();
            // Long enough for the worker to fail and to leave its answer in the channel.
            tokio::time::sleep(Duration::from_millis(500)).await;
            drop(stream);
        }
        let told = if settles {
            bounded(s.settle()).await
        } else {
            bounded(s.close()).await
        };
        assert!(
            matches!(&told, Err(ExecuteError::Database { message, .. }) if message.contains("first")),
            "settles {settles}: {told:?}"
        );
    }
}

#[tokio::test]
async fn a_dropped_read_that_failed_is_told_by_nobody() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    {
        let mut script = s.script("SELECT CASE WHEN a >= 0 THEN error('read') ELSE a END FROM t");
        let p = script.next().await.unwrap().unwrap();
        let stream = bounded(p.execute(Limits::default())).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(stream);
    }
    bounded(s.settle()).await.unwrap();
    s.close().await.unwrap();
}

/// Starts `ENDLESS` and stops it by a cancel, or by the session's own timeout.
async fn stopped(s: &mut Session, cancels: bool) -> ExecuteError {
    let handle = s.cancel_handle();
    let stop = async {
        if cancels {
            tokio::time::sleep(Duration::from_millis(200)).await;
            handle.cancel();
        }
    };
    let ((), e) = tokio::join!(stop, failure(s, ENDLESS, rows(3, OnTruncate::Drain)));
    e
}

#[tokio::test]
async fn a_stop_or_a_timeout_while_the_rest_is_read_loses_the_write_and_says_so() {
    for cancels in [true, false] {
        for txn in [false, true] {
            let what = format!("cancels {cancels}, transaction {txn}");
            let options = if cancels {
                SessionOptions::default()
            } else {
                with_timeout()
            };
            let fx = duckdb_fixture(SETUP, "");
            let mut s = session_with(&fx, txn, options).await;
            let e = stopped(&mut s, cancels).await;
            assert!(
                matches!(
                    (&e, cancels),
                    (ExecuteError::Cancelled, true) | (ExecuteError::Timeout, false)
                ),
                "{what}: {e:?}"
            );
            let state = if txn {
                TxnState::Failed
            } else {
                TxnState::Idle
            };
            assert_eq!(s.transaction_state(), state, "{what}");
            if txn {
                let refused = bounded(s.commit()).await;
                assert!(matches!(refused, Err(TxnError::Failed)), "{refused:?}");
            }
            left(&fx, "200000", false, &what).await;
        }
    }
}

/// DuckDB collects all rows of such a statement before the first one, so a stop comes while the
/// write can still be undone, but nothing here can be sure of that.
#[tokio::test]
async fn a_stopped_write_without_a_returning_stays_in_doubt() {
    let sql = "WITH d AS (DELETE FROM t) SELECT * FROM range(1000000000000000)";
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    exec(&mut s, "SET memory_limit = '500MB'").await;
    let handle = s.cancel_handle();
    let stop = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        handle.cancel();
    };
    let ((), e) = tokio::join!(stop, failure(&mut s, sql, rows(3, OnTruncate::Drain)));
    assert!(matches!(e, ExecuteError::Cancelled), "{e:?}");
    let told = e.unsure_write(Engine::Duckdb, sql).unwrap();
    assert!(told.contains("may or may not"), "{told}");
    left(&fx, "200000", false, sql).await;
}

/// The refusal comes before the first step, so it undoes a write that surely streams.
#[tokio::test]
async fn a_variant_refused_behind_a_write_says_that_nothing_was_saved_only_when_sure() {
    for (sql, sure) in [
        (
            "WITH d AS (DELETE FROM t RETURNING a) SELECT a::VARIANT AS v FROM d",
            true,
        ),
        (
            "WITH e AS (DELETE FROM u), d AS (DELETE FROM t RETURNING a) \
             SELECT a::VARIANT AS v FROM d",
            false,
        ),
    ] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, false).await;
        let e = failure(&mut s, sql, Limits::default()).await;
        assert_eq!(
            e.to_string()
                .contains("nothing the statement changed was saved"),
            sure,
            "{sql}: {e}"
        );
        assert_eq!(e.unsure_write(Engine::Duckdb, sql).is_none(), sure, "{e:?}");
        if sure {
            left(&fx, "200000", false, sql).await;
        }
    }
}

#[tokio::test]
async fn a_stop_of_a_dropped_write_is_told_by_settle() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    drop_after_a_batch(&mut s, ENDLESS).await;
    s.cancel_handle().cancel();
    let told = bounded(s.settle()).await;
    assert!(matches!(told, Err(ExecuteError::Cancelled)), "{told:?}");
    exec(&mut s, "SELECT 1").await;
    left(&fx, "200000", false, "stopped").await;
}

/// The user gave the rows up and then stopped the rest of the reading: that lost the transaction.
#[tokio::test]
async fn a_stop_or_a_timeout_of_a_dropped_result_says_that_it_undid_the_transaction() {
    let nextval = "SELECT nextval('s') FROM range(1000000000000000)";
    for sql in [nextval, ENDLESS] {
        for cancels in [true, false] {
            let what = format!("cancels {cancels}: {sql}");
            let options = if cancels {
                SessionOptions::default()
            } else {
                with_timeout()
            };
            let fx = duckdb_fixture(SETUP, "");
            let mut s = session_with(&fx, true, options).await;
            drop_after_a_batch(&mut s, sql).await;
            if cancels {
                s.cancel_handle().cancel();
            }
            let told = bounded(s.settle()).await.unwrap_err();
            assert!(says_undone(&told), "{what}: {told:?}");
            assert!(told.to_string().contains("stopped"), "{what}: {told}");
            bounded(s.settle()).await.expect("it is told once");
            assert_eq!(s.transaction_state(), TxnState::Failed, "{what}");
            left(&fx, "200000", false, &what).await;
        }
    }
}

#[tokio::test]
async fn a_dropped_write_past_the_drain_cap_is_undone_and_told() {
    for settles in [true, false] {
        let fx = duckdb_fixture(SETUP, "");
        let mut options = SessionOptions::default();
        options.bounds.drain = Some(Duration::from_millis(200));
        let mut s = session_with(&fx, false, options).await;
        drop_after_a_batch(&mut s, ENDLESS).await;
        let told = if settles {
            let told = bounded(s.settle()).await;
            let next = failure(&mut s, "SELECT 1", Limits::default()).await;
            assert!(matches!(next, ExecuteError::SessionClosed), "{next:?}");
            drop(s);
            told
        } else {
            bounded(s.close()).await
        };
        assert!(
            matches!(told, Err(ExecuteError::StoppedAtDrainCap)),
            "settles {settles}: {told:?}"
        );
        left(&fx, "200000", false, "past the cap").await;
    }
}

#[tokio::test]
async fn an_endless_read_that_only_names_a_write_still_stops_at_its_limit() {
    for sql in [
        "SELECT \"delete\" FROM range(1000000000000000) r(\"delete\")",
        "SELECT x AS delete FROM range(1000000000000000) r(x)",
        // Only DuckDB reads these two, so the keywords decide what the classification says.
        "WITH w AS (SELECT 1a, 'delete' AS delete) SELECT * FROM w, range(1000000000000000)",
        "WITH copy AS (SELECT [1] AS copy) SELECT * FROM copy, range(1000000000000000)",
        "SELECT nextval('s') FROM range(1000000000000000)",
    ] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, false).await;
        let r = bounded(run(&mut s, sql, rows(3, OnTruncate::Drain)))
            .await
            .remove(0)
            .unwrap();
        assert!(r.outcome.truncated && r.rows.len() == 3, "{sql}");
        drop_after_a_batch(&mut s, sql).await;
        bounded(s.settle()).await.unwrap();
        bounded(s.close()).await.unwrap();
    }
}

#[tokio::test]
async fn a_nextval_in_the_text_is_read_on_inside_a_transaction() {
    let sql = "SELECT nextval('s') FROM range(200000)";
    for dropped in [false, true] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, true).await;
        if dropped {
            drop_after_a_batch(&mut s, sql).await;
            bounded(s.settle()).await.unwrap();
        } else {
            let r = bounded(run(&mut s, sql, rows(3, OnTruncate::Drain)))
                .await
                .remove(0);
            assert!(r.unwrap().outcome.truncated);
        }
        commit(&mut s, true).await;
        left(&fx, "200000", true, sql).await;
    }
}

fn says_undone(e: &ExecuteError) -> bool {
    matches!(e, ExecuteError::Database { code, message, .. }
        if code == "TransactionContext" && message.contains("nothing since BEGIN was saved"))
}

#[tokio::test]
async fn a_nextval_that_a_view_hides_says_that_its_cut_undid_the_transaction() {
    let sql = "SELECT n FROM hidden";
    for dropped in [false, true] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = session(&fx, true).await;
        let e = if dropped {
            drop_after_a_batch(&mut s, sql).await;
            bounded(s.settle()).await.unwrap_err()
        } else {
            failure(&mut s, sql, rows(3, OnTruncate::Drain)).await
        };
        assert!(says_undone(&e), "dropped {dropped}: {e:?}");
        assert_eq!(s.transaction_state(), TxnState::Failed);
        left(&fx, "200000", false, sql).await;
    }
    // Outside a transaction the cut loses nothing, and a whole read never does.
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, false).await;
    let r = bounded(run(&mut s, sql, rows(3, OnTruncate::Drain))).await;
    assert!(r[0].is_ok());
    exec(&mut s, BEGIN).await;
    exec(&mut s, sql).await;
    commit(&mut s, true).await;
    left(&fx, "200000", true, sql).await;
}

fn says_rolled_back(e: &ExecuteError) -> bool {
    matches!(e, ExecuteError::Database { code, message, .. }
        if code == "TransactionContext" && message.contains("none of its changes were saved"))
}

/// What fails a transaction before its COMMIT.
#[derive(Debug, Clone, Copy)]
enum Broken {
    Cut,
    Stop,
    Timeout,
    Error,
}

async fn broken(s: &mut Session, how: Broken) {
    let e = match how {
        // A session without the probe reports the cut as it always did.
        Broken::Cut => {
            let cut = run(s, "SELECT n FROM hidden", rows(3, OnTruncate::Drain));
            drop(bounded(cut).await);
            return;
        }
        Broken::Stop => stopped(s, true).await,
        Broken::Timeout => stopped(s, false).await,
        Broken::Error => failure(s, "SELECT CAST('x' AS INTEGER)", Limits::default()).await,
    };
    assert!(
        matches!(
            (&e, how),
            (ExecuteError::Cancelled, Broken::Stop)
                | (ExecuteError::Timeout, Broken::Timeout)
                | (ExecuteError::Database { .. }, Broken::Error)
        ),
        "{how:?}: {e:?}"
    );
}

#[tokio::test]
async fn a_typed_commit_of_a_failed_transaction_says_that_nothing_was_saved() {
    for unprobed in [false, true] {
        for how in [Broken::Cut, Broken::Stop, Broken::Timeout, Broken::Error] {
            for end in ["COMMIT", "END TRANSACTION", "; /* c */ commit;"] {
                let what = format!("unprobed {unprobed}, {how:?}, {end}");
                let mut options = match how {
                    Broken::Timeout => with_timeout(),
                    Broken::Cut | Broken::Stop | Broken::Error => SessionOptions::default(),
                };
                options.bounds.no_txn_probe = unprobed;
                let fx = duckdb_fixture(SETUP, "");
                let mut s = session_with(&fx, true, options).await;
                broken(&mut s, how).await;
                let e = failure(&mut s, end, Limits::default()).await;
                assert!(says_rolled_back(&e), "{what}: {e:?}");
                left(&fx, "200000", false, &what).await;
                // The COMMIT was sent, so the session is free for the next transaction.
                assert_eq!(s.transaction_state(), TxnState::Idle, "{what}");
                exec(&mut s, &format!("{BEGIN}; {end}")).await;
                left(&fx, "200000", true, &what).await;
            }
        }
    }
}

#[tokio::test]
async fn a_dropped_commit_of_a_failed_transaction_is_told_by_settle() {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = session(&fx, true).await;
    broken(&mut s, Broken::Error).await;
    {
        let mut script = s.script("COMMIT");
        let p = script.next().await.unwrap().unwrap();
        // Dropped unread, whether or not the worker has answered it by then.
        drop(tokio::time::timeout(Duration::ZERO, p.execute(Limits::default())).await);
    }
    let told = bounded(s.settle()).await.unwrap_err();
    assert!(says_rolled_back(&told), "{told:?}");
}
