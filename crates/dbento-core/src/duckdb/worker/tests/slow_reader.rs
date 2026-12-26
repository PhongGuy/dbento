//! A reader that takes a write's returned rows slowly, inside an open transaction. DuckDB runs
//! the write to its end before the first row, so no stop may take the rows or the write away.

use std::sync::Arc;
use std::time::{Duration, Instant};

use ::duckdb::Connection;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::super::{Event, Failure, Hold, Shared, StatementJob, run_statement};
use super::count;
use crate::TxnState;
use crate::duckdb::cancel::{DuckCancel, Stop};
use crate::first_step::StepFailed;
use crate::session::{ExecuteError, Limits};

const LIMIT: Duration = Duration::from_secs(30);
const ROWS: u64 = 200_000;
const RETURNING: &str = "INSERT INTO t SELECT range FROM range(200000) RETURNING a";

/// What happens to the statement once its columns and one batch are taken.
enum Then {
    Cancel,
    /// Waits, unread, until the statement's own timeout has stopped it.
    TimesOut(Duration),
    /// Cancels, then drops the receiver.
    CancelAndDrop,
}

/// What a slow read left.
struct Left {
    columns: Vec<String>,
    /// The rows that arrived, and the last event; None when the receiver was dropped.
    rows: u64,
    end: Option<Event>,
    state: TxnState,
    /// The rows of `t` after a COMMIT.
    kept: i64,
}

async fn slow_read(sql: &'static str, then: Then) -> Left {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a BIGINT); BEGIN TRANSACTION")
        .unwrap();
    let shared = Arc::new(Shared::new(false, true, true));
    let cancel = DuckCancel::start(Duration::from_millis(10)).unwrap();
    let (reply, answered) = oneshot::channel();
    let (events, mut rx) = mpsc::channel(1);
    let (ended, end_of_run) = oneshot::channel();
    let (on_thread, stops) = (Arc::clone(&shared), Arc::clone(&cancel));
    let limit = match then {
        Then::TimesOut(after) => Some(after),
        Then::Cancel | Then::CancelAndDrop => None,
    };
    let worker = std::thread::spawn(move || {
        let job = StatementJob {
            text: sql,
            generation: stops.next_generation(),
            timeout: limit,
            limits: Limits::default(),
            resume: None,
        };
        let hold = Hold::of(&on_thread, false);
        let closes = run_statement(&conn, &on_thread, hold, &stops, job, reply, &events);
        drop(events);
        let _ = ended.send((conn, closes));
    });

    let columns = timeout(LIMIT, answered).await.expect("the columns in time");
    let columns = columns.unwrap().map_err(|f| f.error).unwrap();
    let columns = columns.iter().map(|c| c.name().to_owned()).collect();
    let first = timeout(LIMIT, rx.recv()).await.expect("a batch in time");
    let Some(Event::Batch(first)) = first else {
        panic!("no batch came first")
    };
    let mut rows = first.len() as u64;
    let want = match then {
        Then::Cancel | Then::CancelAndDrop => {
            cancel.cancel();
            Stop::Cancelled
        }
        Then::TimesOut(_) => Stop::Timeout,
    };
    let started = Instant::now();
    while cancel.stopped().is_none() && started.elapsed() < LIMIT {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(cancel.stopped(), Some(want), "the stop reached the read");

    let mut end = None;
    if matches!(then, Then::CancelAndDrop) {
        drop(rx);
    } else {
        while let Some(event) = timeout(LIMIT, rx.recv()).await.expect("an event in time") {
            match event {
                Event::Batch(b) => rows += b.len() as u64,
                Event::Done(_) | Event::Parked(_) | Event::Failed(_) => end = Some(event),
            }
        }
    }
    let ran = timeout(LIMIT, end_of_run).await.expect("the end in time");
    let (conn, closes) = ran.unwrap();
    worker.join().unwrap();
    cancel.shut();
    assert!(!closes, "the session stays open");
    let state = shared.txn.get();
    let _ = conn.execute_batch("COMMIT");
    Left {
        columns,
        rows,
        end,
        state,
        kept: count(&conn, "t"),
    }
}

#[track_caller]
fn whole(left: &Left) {
    assert!(
        matches!(&left.end, Some(Event::Done(o)) if o.rows == ROWS && !o.truncated),
        "the read ends done, with every row"
    );
    assert_eq!(left.rows, ROWS);
    assert_eq!(left.state, TxnState::Open);
    assert_eq!(left.kept, ROWS.cast_signed());
}

#[tokio::test]
async fn a_cancel_while_returned_rows_are_read_keeps_them_and_the_transaction() {
    let left = slow_read(RETURNING, Then::Cancel).await;
    assert_eq!(left.columns, ["a"]);
    whole(&left);
}

#[tokio::test]
async fn a_timeout_while_returned_rows_are_read_keeps_them_and_the_transaction() {
    let left = slow_read(RETURNING, Then::TimesOut(Duration::from_secs(4))).await;
    assert_eq!(left.columns, ["a"]);
    whole(&left);
}

#[tokio::test]
async fn a_reader_that_leaves_after_a_cancel_keeps_the_write_and_the_transaction() {
    let left = slow_read(RETURNING, Then::CancelAndDrop).await;
    assert!(left.end.is_none() && left.rows < ROWS);
    assert_eq!(left.state, TxnState::Open);
    assert_eq!(left.kept, ROWS.cast_signed());
}

/// Its one column has the name and type of DuckDB's own count, and only DuckDB reads the text.
#[tokio::test]
async fn a_cancel_keeps_the_rows_of_a_returning_only_duckdb_reads() {
    let sql = "INSERT INTO t SELECT range FROM range(200000) RETURNING 5000000000Count";
    let left = slow_read(sql, Then::Cancel).await;
    assert_eq!(left.columns, ["Count"]);
    whole(&left);
}

/// The control: a query does its work while it is read, so the same stop ends it.
#[tokio::test]
async fn a_cancel_while_a_query_is_read_ends_it() {
    let left = slow_read("SELECT range FROM range(100000000)", Then::Cancel).await;
    assert!(
        matches!(
            left.end,
            Some(Event::Failed(Failure {
                step: StepFailed {
                    error: ExecuteError::Cancelled,
                    ..
                },
                ..
            }))
        ),
        "a query ends cancelled"
    );
}
