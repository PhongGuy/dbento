use std::sync::Arc;
use std::time::Duration;

use ::duckdb::Connection;
use tokio::sync::{mpsc, oneshot};

mod slow_reader;

use super::txn_probe;
use super::{Ctl, Job, Reply, Request, serve, serve_script};
use super::{
    Event, FirstAnswer, Hold, PROBE, Renderer, Rows, Shared, StatementJob, execute, run_statement,
    stream_rows,
};
use crate::TxnState;
use crate::duckdb::cancel::DuckCancel;
use crate::duckdb::registry::{self, Mode};
use crate::first_step::take_unreported;
use crate::parse_stack::{UNCHECKED, fail_next_reads};
use crate::session::{ExecuteError, Limits, OnTruncate, WriteFate};
use crate::workspace::Engine;

/// Runs `sql` through `execute` with a cancel that reached it after `begin` and whose every
/// fire was cleared by DuckDB, as when prepare and execution start swallow them all.
fn execute_after_a_swallowed_cancel(sql: &str, wrap: bool) -> Option<Result<usize, ExecuteError>> {
    let conn = Connection::open_in_memory().unwrap();
    let shared = Shared::new(false, true, true);
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    cancel.begin(generation, None, Arc::new(|| {})).unwrap();
    cancel.cancel();
    let (tx, mut rx) = oneshot::channel();
    let (events, _keep) = mpsc::channel(16);
    let job = StatementJob {
        text: sql,
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let mut answer = FirstAnswer::new(tx);
    let ran = execute(
        &conn,
        &shared,
        Hold::of(&shared, wrap),
        &cancel,
        job,
        &mut answer,
        &events,
    );
    cancel.end();
    cancel.shut();
    match (ran, answer.reply) {
        (Err(e), Some(_)) => Some(Err(e)),
        _ => rx
            .try_recv()
            .ok()
            .map(|r| r.map(|c| c.len()).map_err(|f| f.error)),
    }
}

#[test]
fn a_cancel_before_the_columns_fails_a_select_at_execute() {
    let answer = execute_after_a_swallowed_cancel("SELECT 1", false);
    assert!(
        matches!(answer, Some(Err(ExecuteError::Cancelled))),
        "{answer:?}"
    );
}

#[test]
fn a_cancel_before_the_columns_keeps_an_applied_write_reported() {
    let answer = execute_after_a_swallowed_cancel("CREATE TABLE t AS SELECT 1 AS a", false);
    assert!(matches!(answer, Some(Ok(_))), "{answer:?}");
}

#[test]
fn a_cancel_during_a_re_runs_check_stops_the_statement_before_it_runs() {
    let answer = execute_after_a_swallowed_cancel("CREATE TABLE t AS SELECT 1 AS a", true);
    assert!(
        matches!(answer, Some(Err(ExecuteError::Cancelled))),
        "{answer:?}"
    );
}

#[test]
fn the_probe_reads_idle_open_and_failed() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY)")
        .unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle, "autocommit");
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Open, "begun");
    c.execute_batch("INSERT INTO t VALUES (1)").unwrap();
    assert!(c.execute_batch("INSERT INTO t VALUES (1)").is_err());
    assert_eq!(txn_probe(&c, PROBE), TxnState::Failed, "after an error");
    c.execute_batch("ROLLBACK").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle, "rolled back");
}

#[test]
fn the_probe_works_while_a_consumed_statement_is_alive() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    let mut st = c.prepare("SELECT range FROM range(5000)").unwrap();
    st.stream_arrow([]).map(drop).unwrap();
    while st.step().unwrap().is_some() {}
    assert_eq!(
        txn_probe(&c, PROBE),
        TxnState::Open,
        "with the statement alive"
    );
    drop(st);
    c.execute_batch("COMMIT").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle);
}

#[test]
fn a_user_macro_cannot_forge_the_probe() {
    let c = Connection::open_in_memory().unwrap();
    // DuckDB may refuse either macro; if it accepts one, the probe must not call it.
    let _ = c.execute_batch("CREATE TEMP MACRO current_transaction_id() AS 42");
    let _ = c.execute_batch("CREATE MACRO current_transaction_id() AS 42");
    assert_eq!(txn_probe(&c, PROBE), TxnState::Idle);
    c.execute_batch("BEGIN TRANSACTION").unwrap();
    assert_eq!(txn_probe(&c, PROBE), TxnState::Open);
    c.execute_batch("ROLLBACK").unwrap();
}

#[test]
fn a_probe_that_fails_for_another_reason_publishes_unknown_and_closes() {
    let conn = Connection::open_in_memory().unwrap();
    let mut shared = Shared::new(false, true, true);
    shared.probe = "SELECT system.main.no_such_function()";
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    let (reply, mut columns) = oneshot::channel();
    let (events, mut rx) = mpsc::channel(16);
    let job = StatementJob {
        text: "SELECT 1",
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let closes = run_statement(
        &conn,
        &shared,
        Hold::of(&shared, false),
        &cancel,
        job,
        reply,
        &events,
    );
    cancel.shut();
    assert!(closes, "the session closes");
    assert_eq!(shared.txn.get(), TxnState::Unknown);
    assert!(
        columns.try_recv().unwrap().is_ok(),
        "the statement itself ran"
    );
    let mut last = None;
    while let Ok(e) = rx.try_recv() {
        last = Some(e);
    }
    assert!(matches!(last, Some(Event::Done(_))), "and is reported done");
}

/// A worker serving a fresh writable file on its own thread, as a session's thread does.
struct Worker {
    _dir: tempfile::TempDir,
    shared: Arc<Shared>,
    requests: std::sync::mpsc::Sender<Request>,
    thread: std::thread::JoinHandle<()>,
}

fn worker(read_only: bool) -> Worker {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.duckdb");
    Connection::open(&path)
        .unwrap()
        .execute_batch("CREATE TABLE t(id INTEGER)")
        .unwrap();
    let lease = registry::open(&path, Mode::ReadWrite).unwrap();
    let shared = Arc::new(Shared::new(read_only, true, !read_only));
    let owned = Arc::clone(&shared);
    let (requests, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
        serve(lease, &owned, &cancel, rx);
        cancel.shut();
    });
    Worker {
        _dir: dir,
        shared,
        requests,
        thread,
    }
}

/// A job running `sql` whose reply reports whether it ran and the state published before it.
fn job(
    shared: &Arc<Shared>,
    sql: &'static str,
) -> (Request, std::sync::mpsc::Receiver<(bool, TxnState)>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let shared = Arc::clone(shared);
    let job: Job = Box::new(move |c: Option<&Connection>| {
        let ok = c.is_some_and(|c| c.execute_batch(sql).is_ok());
        let reply: Reply = Box::new(move || {
            let _ = tx.send((ok, shared.txn.get()));
        });
        reply
    });
    (Request::Introspect(job), rx)
}

#[test]
fn every_job_publishes_before_it_answers() {
    let w = worker(false);
    for (sql, want) in [
        ("BEGIN TRANSACTION", (true, TxnState::Open)),
        ("INSERT INTO t VALUES (1)", (true, TxnState::Open)),
        ("SELECT * FROM missing", (false, TxnState::Failed)),
        ("ROLLBACK", (true, TxnState::Idle)),
    ] {
        let (request, answer) = job(&w.shared, sql);
        w.requests.send(request).unwrap();
        assert_eq!(answer.recv().unwrap(), want, "{sql}");
    }
    let (done, closed) = tokio::sync::oneshot::channel();
    w.requests.send(Request::Close { done }).unwrap();
    closed.blocking_recv().unwrap();
    assert_eq!(w.shared.txn.get(), TxnState::Unknown, "closed");
    drop(w.requests);
    w.thread.join().unwrap();
}

#[test]
fn a_read_only_worker_never_publishes() {
    let w = worker(true);
    let (request, answer) = job(&w.shared, "BEGIN TRANSACTION");
    w.requests.send(request).unwrap();
    assert_eq!(answer.recv().unwrap(), (true, TxnState::Idle));
    let (done, closed) = tokio::sync::oneshot::channel();
    w.requests.send(Request::Close { done }).unwrap();
    closed.blocking_recv().unwrap();
    assert_eq!(
        w.shared.txn.get(),
        TxnState::Idle,
        "a read-only cell stays Idle when closed"
    );
    drop(w.requests);
    w.thread.join().unwrap();
}

/// Runs `sql` through `run_statement` on `conn` under `limits`, with a probe of `probe`;
/// returns whether the session closes, the cell's state and the last event.
fn statement_on(
    conn: &Connection,
    probe: &'static str,
    sql: &str,
    limits: Limits,
) -> (bool, TxnState, Option<Event>) {
    let mut shared = Shared::new(false, true, true);
    shared.probe = probe;
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    let (reply, _columns) = oneshot::channel();
    let (events, mut rx) = mpsc::channel(16);
    let job = StatementJob {
        text: sql,
        generation,
        timeout: None,
        limits,
        resume: None,
    };
    let closes = run_statement(
        conn,
        &shared,
        Hold::of(&shared, false),
        &cancel,
        job,
        reply,
        &events,
    );
    cancel.shut();
    let mut last = None;
    while let Ok(e) = rx.try_recv() {
        last = Some(e);
    }
    (closes, shared.txn.get(), last)
}

#[test]
fn a_probe_that_fails_inside_a_transaction_publishes_unknown_and_closes() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("BEGIN TRANSACTION").unwrap();
    let (closes, state, last) = statement_on(
        &conn,
        "SELECT system.main.no_such_function()",
        "SELECT 1",
        Limits::default(),
    );
    assert!(closes, "the session closes");
    assert_eq!(state, TxnState::Unknown, "never the open state");
    assert!(matches!(last, Some(Event::Done(_))), "and is reported done");
}

#[test]
fn a_cut_that_closes_the_session_closes_the_cell_before_it_ends() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("BEGIN TRANSACTION").unwrap();
    let limits = Limits {
        max_rows: Some(1),
        on_truncate: OnTruncate::Close,
        ..Limits::default()
    };
    let (closes, state, last) = statement_on(&conn, PROBE, "SELECT range FROM range(100)", limits);
    assert!(closes, "a cut under Close closes the session");
    assert_eq!(state, TxnState::Unknown, "not the Open the probe found");
    assert!(matches!(last, Some(Event::Done(_))), "and is reported done");
}

#[test]
fn a_statement_that_could_not_be_checked_never_runs_and_ends_the_script() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    // The read-only wrap would refuse BEGIN only if its tree were read.
    for (wrapped, sql) in [
        (false, "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)"),
        (false, "EXPLAIN ANALYZE DELETE FROM t; SELECT 1"),
        (true, "BEGIN; SELECT 1"),
    ] {
        let shared = Shared::new(wrapped, true, false);
        let (ctl, requests) = std::sync::mpsc::channel();
        let (first, mut refused) = oneshot::channel();
        let (run, mut ran) = oneshot::channel();
        let (second, mut after) = oneshot::channel();
        let (events, _keep) = mpsc::channel(16);
        ctl.send(Ctl::Next { reply: first }).unwrap();
        ctl.send(Ctl::Execute {
            reply: run,
            events,
            limits: Limits::default(),
            resume: None,
            generation: cancel.next_generation(),
            timeout: None,
        })
        .unwrap();
        ctl.send(Ctl::Next { reply: second }).unwrap();
        drop(ctl);

        fail_next_reads(1);
        serve_script(
            &conn,
            &shared,
            Hold::of(&shared, false),
            &cancel,
            sql,
            &requests,
        );
        fail_next_reads(0);

        let refused = refused.try_recv().unwrap();
        assert!(
            matches!(&refused, Some(Err(ExecuteError::Unsupported { reason })) if reason == UNCHECKED),
            "{sql}: {:?}",
            refused.map(|r| r.map(|p| p.sql))
        );
        assert!(ran.try_recv().unwrap().is_err(), "{sql}");
        assert!(after.try_recv().unwrap().is_none(), "{sql}");
    }
    cancel.shut();
    let rows: i64 = conn
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0);
}

/// Runs `sql` under `generation` with its execute caller already gone, as a dropped execute
/// leaves it, on a hold of `read_only`; returns the failure kept for the session to report.
fn dropped_on(
    conn: &Connection,
    cancel: &DuckCancel,
    generation: u64,
    read_only: bool,
    sql: &str,
) -> Option<ExecuteError> {
    let shared = Shared::new(read_only, true, false);
    let (reply, columns) = oneshot::channel();
    drop(columns);
    let (events, stream) = mpsc::channel(16);
    drop(stream);
    let job = StatementJob {
        text: sql,
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let hold = Hold::of(&shared, false);
    run_statement(conn, &shared, hold, cancel, job, reply, &events);
    take_unreported(&shared.unreported)
}

fn count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn a_dropped_write_that_fails_before_it_applies_is_kept() {
    let conn = Connection::open_in_memory().unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let owed = dropped_on(
        &conn,
        &cancel,
        cancel.next_generation(),
        false,
        "INSERT INTO missing VALUES (1)",
    );
    cancel.shut();
    assert!(
        matches!(owed, Some(ExecuteError::Database { .. })),
        "{owed:?}"
    );
}

#[test]
fn a_dropped_read_that_fails_is_not_kept() {
    let conn = Connection::open_in_memory().unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let owed = dropped_on(
        &conn,
        &cancel,
        cancel.next_generation(),
        false,
        "SELECT * FROM missing",
    );
    cancel.shut();
    assert!(owed.is_none(), "{owed:?}");
}

#[test]
fn a_dropped_write_cancelled_before_it_began_is_kept_as_cancelled() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    cancel.cancel();
    let owed = dropped_on(
        &conn,
        &cancel,
        generation,
        false,
        "INSERT INTO t VALUES (1)",
    );
    cancel.shut();
    assert!(matches!(owed, Some(ExecuteError::Cancelled)), "{owed:?}");
    assert_eq!(count(&conn, "t"), 0);
}

#[test]
fn a_dropped_write_refused_on_a_read_only_hold_is_not_kept() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let owed = dropped_on(
        &conn,
        &cancel,
        cancel.next_generation(),
        true,
        "INSERT INTO t VALUES (1)",
    );
    cancel.shut();
    assert!(owed.is_none(), "{owed:?}");
    assert_eq!(count(&conn, "t"), 0);
}

#[test]
fn a_dropped_write_refused_for_display_lands_and_is_not_kept() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a BIGINT)").unwrap();
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let owed = dropped_on(
        &conn,
        &cancel,
        cancel.next_generation(),
        false,
        "INSERT INTO t VALUES (1) RETURNING a, TIMETZ '12:00:00+02' AS l",
    );
    cancel.shut();
    // DuckDB applies a RETURNING write at execute, before the renderer refuses the column.
    assert_eq!(count(&conn, "t"), 1);
    assert!(owed.is_none(), "{owed:?}");
}

#[test]
fn a_text_of_several_statements_is_refused_before_duckdb_prepares_it() {
    let conn = Connection::open_in_memory().unwrap();
    let shared = Shared::new(false, true, true);
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let (tx, _rx) = oneshot::channel();
    let (events, _keep) = mpsc::channel(16);
    let job = StatementJob {
        text: "CREATE TABLE t(a INTEGER); SELECT 1a",
        generation: cancel.next_generation(),
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let mut answer = FirstAnswer::new(tx);
    let ran = execute(
        &conn,
        &shared,
        Hold::of(&shared, false),
        &cancel,
        job,
        &mut answer,
        &events,
    );
    cancel.shut();
    assert!(matches!(ran, Err(ExecuteError::Unsupported { .. })));
    assert!(!answer.applied && answer.reply.is_some());
    let tables: i64 = conn
        .query_row("SELECT count(*) FROM duckdb_tables()", [], |r| r.get(0))
        .unwrap();
    assert_eq!(tables, 0, "the first statement ran");
}

/// Streams an applied write's returned blob as a BIT, whose bytes then break that type's layout.
/// One that a query reads from its WITH is kept only because the rest is read all the same.
#[test]
fn a_malformed_value_an_applied_write_returned_is_unreadable() {
    malformed("INSERT INTO t VALUES (1) RETURNING ''::BLOB", false);
    malformed(
        "WITH d AS (INSERT INTO t VALUES (1) RETURNING a) SELECT ''::BLOB FROM d",
        true,
    );
}

fn malformed(sql: &str, finishes: bool) {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    let mut bits = conn.prepare("SELECT '101'::BIT").unwrap();
    drop(bits.stream_arrow([]).unwrap());
    let field = bits.schema().field(0).data_type().clone();
    let renderer = Renderer::for_column(&bits.column_logical_type(0), &field)
        .unwrap_or_else(|u| panic!("{}", u.type_text));
    drop(bits);
    let mut st = conn.prepare(sql).unwrap();
    drop(st.stream_arrow([]).unwrap());
    let (events, _keep) = mpsc::channel(16);
    let fail = |e: ::duckdb::Error| ExecuteError::database("", e.to_string());
    let rows = Rows {
        stmt: &st,
        renderers: &[renderer],
        fail: &fail,
        applied: true,
        finishes,
    };
    let (end, _) = stream_rows(&rows, Limits::default(), &events, None);
    let Err(e) = end.result else {
        panic!("the malformed value was shown");
    };
    let ExecuteError::Unreadable { reason, applied } = &e else {
        panic!("{e:?}");
    };
    assert!(*applied && reason.contains("malformed `BIT`"), "{reason}");
    drop(st);
    let kept: i64 = conn
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1, "{sql}");
}

/// Panics when the answer it waits for arrives, so the worker panics as it sends the columns.
struct PanicsOnWake;

impl std::task::Wake for PanicsOnWake {
    fn wake(self: Arc<Self>) {
        panic!("the caller broke");
    }
}

/// The error that `sql` ends in when the worker panics as it answers.
fn panicked_on(conn: &Connection, sql: &str) -> ExecuteError {
    let shared = Shared::new(false, true, true);
    shared.txn.publish(txn_probe(conn, PROBE));
    let cancel = DuckCancel::start(Duration::from_secs(3600)).unwrap();
    let generation = cancel.next_generation();
    let (reply, mut columns) = oneshot::channel();
    let waker = std::task::Waker::from(Arc::new(PanicsOnWake));
    let mut cx = std::task::Context::from_waker(&waker);
    assert!(std::pin::Pin::new(&mut columns).poll(&mut cx).is_pending());
    let (events, mut rx) = mpsc::channel(16);
    let job = StatementJob {
        text: sql,
        generation,
        timeout: None,
        limits: Limits::default(),
        resume: None,
    };
    let hold = Hold::of(&shared, false);
    run_statement(conn, &shared, hold, &cancel, job, reply, &events);
    cancel.shut();
    let Ok(Event::Failed(failure)) = rx.try_recv() else {
        panic!("{sql}: no failure was told");
    };
    failure.step.error
}

#[test]
fn a_panic_puts_only_a_write_that_may_be_saved_in_doubt() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a INTEGER)").unwrap();
    let insert = "INSERT INTO t VALUES (1)";
    let e = panicked_on(&conn, insert);
    assert_eq!(count(&conn, "t"), 1, "the row was saved before the panic");
    assert_eq!(e.write_fate(Engine::Duckdb, insert), WriteFate::Unknown);
    assert_eq!(
        e.to_string(),
        "the caller broke; it may have been saved; check before running it again (panic)"
    );
    let e = panicked_on(&conn, "SELECT a FROM t");
    assert_eq!(e.to_string(), "the caller broke (panic)");
    // In an open transaction nothing is saved until its COMMIT.
    conn.execute_batch("BEGIN TRANSACTION").unwrap();
    let e = panicked_on(&conn, insert);
    assert!(!e.write_unconfirmed(), "{e:?}");
    let e = panicked_on(&conn, "COMMIT");
    assert!(e.write_unconfirmed(), "{e:?}");
    assert_eq!(count(&conn, "t"), 2);
}
