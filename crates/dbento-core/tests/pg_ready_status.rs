//! The vendored tokio-postgres's `Client::transaction_status`: the last ReadyForQuery's byte.
use crate::dropped_first_step::bounded;
use dbento_testkit::pg_db;
use futures_util::StreamExt as _;
use futures_util::future::join;

#[tokio::test]
async fn the_status_follows_each_ready_for_query() {
    let db = pg_db().await;
    let c = db.admin().await;
    assert_eq!(c.transaction_status(), b'I', "startup ends idle");
    c.batch_execute("BEGIN").await.unwrap();
    assert_eq!(c.transaction_status(), b'T');
    assert!(c.batch_execute("SELECT 1/0").await.is_err());
    // The error returns before its ReadyForQuery is read; an empty query waits for it.
    c.batch_execute("").await.unwrap();
    assert_eq!(c.transaction_status(), b'E');
    c.batch_execute("ROLLBACK").await.unwrap();
    assert_eq!(c.transaction_status(), b'I');
}

// batch_execute and simple_query send on their first poll, and join polls left first, so each
// pair is in flight together in this order; the status is the later request's.
#[tokio::test]
async fn pipelined_requests_leave_the_status_of_the_last_one() {
    let db = pg_db().await;
    let c = db.admin().await;
    let (a, b) = join(c.simple_query("SELECT 1"), c.batch_execute("BEGIN")).await;
    a.unwrap();
    b.unwrap();
    assert_eq!(c.transaction_status(), b'T');
    let (a, b) = join(c.simple_query("SELECT 1"), c.batch_execute("SELECT 1/0")).await;
    a.unwrap();
    assert!(b.is_err());
    c.batch_execute("").await.unwrap();
    assert_eq!(c.transaction_status(), b'E');
    let (a, b) = join(c.batch_execute("ROLLBACK"), c.simple_query("SELECT 1")).await;
    a.unwrap();
    b.unwrap();
    assert_eq!(c.transaction_status(), b'I');
}

#[tokio::test]
async fn a_dropped_stream_still_moves_the_status() {
    let db = pg_db().await;
    let c = db.admin().await;
    let mut rows = Box::pin(
        c.simple_query_raw("BEGIN; SELECT generate_series(1, 100000)")
            .await
            .unwrap(),
    );
    assert!(rows.next().await.is_some());
    drop(rows);
    // The connection pages through the abandoned rest; the next request finds the block open.
    c.batch_execute("SELECT 1").await.unwrap();
    assert_eq!(c.transaction_status(), b'T');
}

// Closing a savepoint that was never set has to be told from a close that failed for real.
#[tokio::test]
async fn a_failed_block_answers_a_missing_savepoint_with_its_own_code() {
    bounded(async {
        let db = pg_db().await;
        let c = db.admin().await;
        c.batch_execute("BEGIN").await.unwrap();
        assert!(c.batch_execute("SELECT 1/0").await.is_err());
        let open = c.batch_execute("SAVEPOINT missing").await.unwrap_err();
        assert_eq!(open.code().map(|c| c.code()), Some("25P02"));
        let close = "ROLLBACK TO SAVEPOINT missing; RELEASE SAVEPOINT missing";
        let e = c.batch_execute(close).await.unwrap_err();
        assert_eq!(e.code().map(|c| c.code()), Some("3B001"));
        c.batch_execute("").await.unwrap();
        assert_eq!(
            c.transaction_status(),
            b'E',
            "the block is still the user's"
        );
        c.batch_execute("ROLLBACK").await.unwrap();
        assert_eq!(c.transaction_status(), b'I');
    })
    .await;
}
