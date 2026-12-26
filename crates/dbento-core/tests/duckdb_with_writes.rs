//! When DuckDB keeps a write inside a WITH, pinned at the duckdb crate itself: the driver reads
//! the ones that stream to their end and takes the others as saved when they started. A failure
//! here after a crate bump means those premises moved: re-plan, do not patch.
#![cfg(feature = "duckdb")]

use std::time::{Duration, Instant};

use duckdb::arrow::array::Array;
use duckdb::{Config, Connection};

fn fresh() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::default().enable_autoload_extension(false).unwrap();
    let conn = Connection::open_with_flags(dir.path().join("a.duckdb"), config).unwrap();
    (dir, conn)
}

fn count(c: &Connection, table: &str) -> i64 {
    c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// How the reading of a statement's rows ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    /// Dropped after its first chunk.
    Cut,
    /// Interrupted after its first chunk, then read on.
    Interrupted,
    Whole,
}

/// The rows left in `t` and `u`, and whether the transaction's earlier write was kept.
type Left = (i64, i64, bool);

/// Runs `sql` on 5000 rows of `t` and 7 of `u`, inside a transaction with an earlier write when
/// `txn`, reads it as `how` says and commits; returns what another connection then sees.
fn left_by(sql: &str, how: Read, txn: bool) -> Left {
    let (dir, c) = fresh();
    c.execute_batch(
        "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(5000); \
         CREATE TABLE u(a BIGINT); INSERT INTO u FROM range(7); \
         CREATE TABLE k(x INTEGER); INSERT INTO k FROM range(2); CREATE TABLE early(a INTEGER); \
         CREATE SEQUENCE s; CREATE VIEW v AS SELECT nextval('s') FROM range(5000); \
         CREATE MACRO n() AS nextval('s'); \
         CREATE MACRO m() AS TABLE SELECT nextval('s') FROM range(5000); \
         PREPARE p AS WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
    )
    .unwrap();
    if txn {
        c.execute_batch("BEGIN TRANSACTION; INSERT INTO early VALUES (1)")
            .unwrap();
    }
    let file = dir.path().join("o.csv").display().to_string();
    let sql = sql.replace("@file@", &file);
    let mut st = c.prepare(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    drop(st.stream_arrow([]).unwrap());
    if how != Read::Whole {
        // A result that fits one chunk would be over by now, and its cut would prove nothing.
        let chunk = st.step().unwrap().map_or(0, |chunk| chunk.len());
        assert!((1..5000).contains(&chunk), "{sql}: {chunk} rows");
    }
    match how {
        Read::Cut => {}
        Read::Interrupted => {
            c.interrupt_handle().interrupt();
            while matches!(st.step(), Ok(Some(_))) {}
        }
        Read::Whole => while st.step().unwrap().is_some() {},
    }
    drop(st);
    if txn {
        // DuckDB turns the COMMIT of an aborted transaction into a rollback, and answers Ok.
        c.execute_batch("COMMIT").unwrap();
    }
    let other = c.try_clone().unwrap();
    let early = count(&other, "early") == 1;
    (count(&other, "t"), count(&other, "u"), early)
}

/// Asserts that no early end of `sql` keeps anything, and that a whole read leaves `whole`.
#[track_caller]
fn streams(sql: &str, whole: (i64, i64)) {
    for txn in [false, true] {
        for how in [Read::Cut, Read::Interrupted] {
            let left = left_by(sql, how, txn);
            assert_eq!(left, (5000, 7, false), "{how:?}, transaction {txn}: {sql}");
        }
        let left = left_by(sql, Read::Whole, txn);
        assert_eq!(left, (whole.0, whole.1, txn), "transaction {txn}: {sql}");
    }
}

/// Asserts that `sql` leaves `kept` and the transaction open, however its reading ends.
#[track_caller]
fn finished_first(sql: &str, kept: (i64, i64)) {
    for txn in [false, true] {
        for how in [Read::Cut, Read::Interrupted, Read::Whole] {
            let left = left_by(sql, how, txn);
            let want = (kept.0, kept.1, txn);
            assert_eq!(left, want, "{how:?}, transaction {txn}: {sql}");
        }
    }
}

#[test]
fn a_query_over_a_write_that_returns_rows_saves_it_with_its_last_step() {
    let delete = "WITH d AS (DELETE FROM t RETURNING a)";
    streams(&format!("{delete} SELECT a FROM d"), (0, 7));
    streams(&format!("({delete} SELECT a FROM d)"), (0, 7));
    streams(&format!("{delete} SELECT * FROM range(5000)"), (0, 7));
    streams(&format!("{delete} SELECT a AS pivot FROM d"), (0, 7));
    streams(
        "WITH d AS (UPDATE t SET a = 1 RETURNING a) SELECT a FROM d",
        (5000, 7),
    );
    streams(
        "WITH d AS (INSERT INTO u FROM range(5000) RETURNING a) SELECT a FROM d",
        (5000, 5007),
    );
    streams(
        "WITH e AS (DELETE FROM u RETURNING a), d AS (DELETE FROM t RETURNING a) SELECT a FROM d",
        (0, 0),
    );
}

/// A write that returns nothing makes DuckDB finish the whole statement, unless it binds one
/// that returns rows after it: a CTE that the query reads is bound first, the others in order.
#[test]
fn a_write_without_a_returning_finishes_the_statement_only_when_bound_last() {
    let (d, e) = ("d AS (DELETE FROM t RETURNING a)", "e AS (DELETE FROM u)");
    finished_first(&format!("WITH {e} SELECT * FROM range(5000)"), (5000, 0));
    finished_first(
        "WITH e AS (TRUNCATE u) SELECT * FROM range(5000)",
        (5000, 0),
    );
    finished_first(&format!("WITH {e}, {d} SELECT * FROM d"), (0, 0));
    finished_first(&format!("WITH {d}, {e} SELECT * FROM d"), (0, 0));
    finished_first(&format!("WITH {d}, {e} SELECT d.* FROM d, e"), (0, 0));
    streams(&format!("WITH {d}, {e} SELECT d.* FROM e, d"), (0, 0));
}

#[test]
fn the_order_of_two_unread_writes_decides_too() {
    let (d, e) = ("d AS (DELETE FROM t RETURNING a)", "e AS (DELETE FROM u)");
    finished_first(&format!("WITH {e}, {d} SELECT * FROM range(5000)"), (0, 0));
    streams(&format!("WITH {d}, {e} SELECT * FROM range(5000)"), (0, 0));
}

#[test]
fn a_copy_in_a_with_streams_only_when_it_returns_its_files() {
    finished_first(
        "WITH c AS (COPY u TO '@file@'), d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
        (0, 7),
    );
    streams(
        "WITH c AS (COPY u TO '@file@' (RETURN_FILES)), d AS (DELETE FROM t RETURNING a) \
         SELECT d.a FROM d, c",
        (0, 7),
    );
}

/// Only a PIVOT that must first look for its columns is finished before its first row. DuckDB
/// then runs the WITH once for the columns and once more for the rows.
#[test]
fn a_pivot_streams_unless_it_looks_for_its_columns() {
    let delete = "WITH d AS (DELETE FROM t RETURNING a, a % 3 AS k)";
    for pivot in [
        "PIVOT d ON k IN (0, 1, 2) USING count(*) GROUP BY a",
        "PIVOT d USING count(*) GROUP BY a",
        "FROM d PIVOT (count(*) FOR k IN (0, 1, 2) GROUP BY a)",
        "SELECT a FROM d, (PIVOT k ON x IN (0, 1) USING count(*))",
    ] {
        streams(&format!("{delete} {pivot}"), (0, 7));
    }
    let insert = "WITH d AS (INSERT INTO u FROM range(5000) RETURNING a, a % 3 AS k)";
    for pivot in [
        "PIVOT d ON k USING count(*) GROUP BY a",
        "SELECT a FROM d, (PIVOT k ON x USING count(*))",
    ] {
        finished_first(&format!("{insert} {pivot}"), (5000, 10007));
    }
}

#[test]
fn an_analyzed_an_executed_and_a_called_write_are_finished_first() {
    finished_first("EXECUTE p", (0, 7));
    finished_first("CALL m()", (5000, 7));
    // Its one row holds the plan, so the reading is already over after it.
    let (_dir, c) = fresh();
    c.execute_batch(
        "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(5000); CREATE TABLE early(a INTEGER)",
    )
    .unwrap();
    for txn in [false, true] {
        c.execute_batch("DELETE FROM t; INSERT INTO t FROM range(5000)")
            .unwrap();
        if txn {
            c.execute_batch("BEGIN TRANSACTION; INSERT INTO early VALUES (1)")
                .unwrap();
        }
        let sql = "EXPLAIN ANALYZE WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
        let mut st = c.prepare(sql).unwrap();
        drop(st.stream_arrow([]).unwrap());
        assert!(st.step().unwrap().is_some());
        drop(st);
        if txn {
            c.execute_batch("COMMIT").unwrap();
        }
        assert_eq!(count(&c, "t"), 0, "transaction {txn}");
    }
    assert_eq!(count(&c, "early"), 1);
}

/// So the text always shows such a write.
#[test]
fn duckdb_refuses_a_with_write_anywhere_but_at_the_top() {
    let write = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
    let (_dir, c) = fresh();
    c.execute_batch("CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(3)")
        .unwrap();
    for sql in [
        format!("CREATE VIEW w AS {write}"),
        format!("CREATE MACRO w() AS TABLE {write}"),
        format!("SELECT * FROM ({write})"),
        format!("SELECT * FROM query('{write}')"),
    ] {
        let refused = c.execute_batch(&sql).unwrap_err().to_string();
        assert!(!refused.is_empty(), "{sql}");
        println!("{sql}: {refused}");
    }
    assert_eq!(count(&c, "t"), 3);
}

/// DuckDB counts a moved sequence as a change, wherever the text hides the call.
#[test]
fn a_cut_read_that_moves_a_sequence_aborts_the_transaction() {
    for sql in [
        "SELECT nextval('s') FROM range(5000)",
        "SELECT 's'.nextval() FROM range(5000)",
        "SELECT setval('s', 5) FROM range(5000)",
        "SELECT * FROM v",
        "SELECT n() FROM range(5000)",
        "SELECT * FROM m()",
        "SELECT * FROM query('SELECT nextval(''s'') FROM range(5000)')",
    ] {
        assert_eq!(left_by(sql, Read::Cut, true), (5000, 7, false), "{sql}");
        assert_eq!(left_by(sql, Read::Whole, true), (5000, 7, true), "{sql}");
    }
    let read = left_by("SELECT a FROM t", Read::Cut, true);
    assert_eq!(read, (5000, 7, true), "a read that changes nothing");
}

/// The crate refuses a VARIANT before the first step, so the write behind the WITH is undone.
#[test]
fn a_variant_refused_behind_a_with_undoes_the_write_and_the_transaction() {
    let (_dir, c) = fresh();
    c.execute_batch("CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(3)")
        .unwrap();
    for txn in [false, true] {
        if txn {
            c.execute_batch("BEGIN TRANSACTION; INSERT INTO t VALUES (9)")
                .unwrap();
        }
        let mut st = c
            .prepare("WITH d AS (DELETE FROM t RETURNING a) SELECT a::VARIANT FROM d")
            .unwrap();
        assert!(st.stream_arrow([]).is_err());
        drop(st);
        if txn {
            let e = c.execute_batch("SELECT 1").unwrap_err().to_string();
            assert!(e.contains("Current transaction is aborted"), "{e}");
            c.execute_batch("ROLLBACK").unwrap();
        }
        assert_eq!(count(&c, "t"), 3, "transaction {txn}");
    }
}

/// Wherever an interrupt lands, an error means that nothing was saved and an end that all was.
#[test]
fn a_racing_interrupt_never_leaves_the_end_of_a_write_in_doubt() {
    let (_dir, c) = fresh();
    let mut whole = Duration::ZERO;
    for run in 0..200u32 {
        c.execute_batch("CREATE OR REPLACE TABLE t AS SELECT range AS a FROM range(50000)")
            .unwrap();
        let mut st = c
            .prepare("WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d")
            .unwrap();
        drop(st.stream_arrow([]).unwrap());
        // The first run times the whole; the others are stopped at every hundredth of it.
        let delay = whole.mul_f64(f64::from(run % 100) / 90.0);
        let (handle, start) = (c.interrupt_handle(), Instant::now());
        let firing = std::thread::spawn(move || {
            if run > 0 {
                std::thread::sleep(delay);
                handle.interrupt();
            }
        });
        let ended = loop {
            match st.step() {
                Ok(Some(_)) => {}
                Ok(None) => break true,
                Err(_) => break false,
            }
        };
        if run == 0 {
            whole = start.elapsed();
        }
        firing.join().unwrap();
        drop(st);
        let want = if ended { 0 } else { 50000 };
        assert_eq!(count(&c, "t"), want, "run {run}: ended {ended}");
    }
}

/// DuckDB collects every row of a statement it finishes first, so an endless one never gets past
/// its start, and a stop there undoes it.
#[test]
fn a_stop_undoes_a_finished_first_write_that_is_still_collecting_rows() {
    let (_dir, c) = fresh();
    c.execute_batch(
        "SET memory_limit = '500MB'; CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(5000)",
    )
    .unwrap();
    let mut st = c
        .prepare("WITH d AS (DELETE FROM t) SELECT * FROM range(1000000000000000)")
        .unwrap();
    let handle = c.interrupt_handle();
    let firing = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        handle.interrupt();
    });
    let ran = st.stream_arrow([]).map(drop);
    firing.join().unwrap();
    let e = ran.unwrap_err().to_string();
    assert!(e.contains("Interrupted"), "{e}");
    drop(st);
    assert_eq!(count(&c, "t"), 5000);
}
