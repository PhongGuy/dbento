use std::fmt::Write as _;
use std::time::{Duration, Instant};

use super::{Reading, reading};
use crate::session::Unguarded::{
    DeleteWithoutWhere, Drop, MergeWithoutCondition, Truncate, UpdateWithoutWhere,
};
use crate::session::{Unguarded, Writes};

/// Asserts the writes and unguarded kinds of every text, and that none controls a transaction.
#[track_caller]
fn check(table: &[(&str, Writes, &[Unguarded])]) {
    let wrong: Vec<String> = table
        .iter()
        .filter_map(|&(sql, writes, unguarded)| {
            let want = Reading {
                writes,
                unguarded: unguarded.to_vec(),
                transaction_control: false,
            };
            let got = reading(sql);
            (got != want).then(|| format!("{sql:?}: {got:?}"))
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

const YES: Writes = Writes::Yes;
const NO: Writes = Writes::No;
const UNKNOWN: Writes = Writes::Unknown;
const DELETE: &[Unguarded] = &[DeleteWithoutWhere];
const UPDATE: &[Unguarded] = &[UpdateWithoutWhere];

#[test]
fn the_first_token_decides_what_a_statement_does() {
    check(&[
        ("DELETE FROM t", YES, DELETE),
        ("; ;\u{feff}update\u{a0}t SET a = 9", YES, UPDATE),
        ("TRUNCATE t", YES, &[Truncate]),
        ("DROP TABLE t", YES, &[Drop]),
        ("INSERT INTO t VALUES (1)", YES, &[]),
        ("COPY t TO 'f'", YES, &[]),
        (
            "MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE",
            YES,
            &[MergeWithoutCondition],
        ),
        ("SELECT 1; DELETE FROM t", YES, DELETE),
        ("FROM t", NO, &[]),
        ("", NO, &[]),
        ("; -- DELETE FROM t", NO, &[]),
        ("CREATE TABLE z(a INT)", UNKNOWN, &[]),
        ("SET threads = 2", UNKNOWN, &[]),
        ("EXECUTE p", UNKNOWN, &[]),
        ("\"DELETE\" FROM t", UNKNOWN, &[]),
    ]);
}

#[test]
fn a_verb_elsewhere_is_a_name() {
    check(&[
        ("SELECT count(*) delete FROM t", NO, &[]),
        ("SELECT a AS delete, (drop) FROM update", NO, &[]),
        ("SELECT 'DELETE', `DELETE` FROM t -- DELETE", NO, &[]),
        ("WITH delete AS (SELECT 1) FROM delete", NO, &[]),
        (
            "WITH x(delete) AS (SELECT f(1) delete) SELECT f(1) delete FROM x",
            NO,
            &[],
        ),
        ("SELECT s.as (delete)", NO, &[]),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1",
            YES,
            &[],
        ),
    ]);
}

#[test]
fn only_a_where_of_the_verb_itself_guards_it() {
    check(&[
        ("DELETE FROM t WHERE a = 1", YES, &[]),
        ("DELETE FROM t WHERE a = 1 RETURNING 1a", YES, &[]),
        ("UPDATE t SET a = 1.WHERE true", YES, &[]),
        ("UPDATE t SET a = $as WHERE true", YES, &[]),
        ("DELETE FROM s.as WHERE true", YES, &[]),
        ("DELETE FROM t USING u, (SELECT 1) q WHERE true", YES, &[]),
        ("DELETE FROM t USING (SELECT 1 WHERE true) q", YES, DELETE),
        ("UPDATE t SET a = (SELECT 9 WHERE true)", YES, UPDATE),
        ("UPDATE t SET l = [x FOR x IN l IF (x) WHERE]", YES, UPDATE),
        ("UPDATE t SET s = {where: 1}", YES, UPDATE),
        ("DELETE FROM t RETURNING a AS where", YES, DELETE),
        ("DELETE FROM t RETURNING a where", YES, DELETE),
        ("DELETE FROM t AS where", YES, DELETE),
        ("UPDATE t SET a = t.where", YES, UPDATE),
        ("UPDATE t SET a = $where", YES, UPDATE),
        ("UPDATE t SET a = t.returning WHERE true", YES, &[]),
        ("UPDATE t SET a = $returning WHERE true", YES, &[]),
        ("DELETE FROM t AS returning WHERE true", YES, &[]),
        ("DELETE FROM t AS `where`", YES, DELETE),
        (
            "DELETE FROM t RETURNING ` where `, \"where\", ' where '",
            YES,
            DELETE,
        ),
        ("DELETE FROM t AS \u{1680}where", YES, DELETE),
        ("DELETE FROM t /* /* */ where */", YES, DELETE),
        ("DELETE FROM t -- where\r", YES, DELETE),
        ("DELETE FROM t; SELECT 1 WHERE true", YES, DELETE),
    ]);
}

#[test]
fn a_cte_body_and_the_statement_after_with_run() {
    check(&[
        ("WITH d AS (DELETE FROM t RETURNING 1a) FROM d", YES, DELETE),
        (
            "WITH d AS (DELETE FROM t WHERE a = 1 RETURNING a) FROM d",
            YES,
            &[],
        ),
        (
            "WITH d AS NOT MATERIALIZED (TRUNCATE t) SELECT 1",
            YES,
            &[Truncate],
        ),
        (
            "WITH d AS MATERIALIZED (DROP TABLE t) SELECT 1",
            YES,
            &[Drop],
        ),
        (
            "SELECT (FROM (WITH d AS (DELETE FROM t) FROM d))",
            YES,
            DELETE,
        ),
        ("WITH x AS (SELECT 1a) DELETE FROM t", YES, DELETE),
        (
            "WITH x AS (SELECT 1a WHERE true) DELETE FROM t",
            YES,
            DELETE,
        ),
        ("WITH x AS (SELECT 1a) DELETE FROM t WHERE a = 1", YES, &[]),
        (
            "WITH x(a) AS (SELECT 1), y AS (SELECT 2) UPDATE t SET a = 9",
            YES,
            UPDATE,
        ),
        (
            "WITH RECURSIVE x(a) USING KEY (a) AS (SELECT 1) DELETE FROM t",
            YES,
            DELETE,
        ),
        ("WITH x AS (SELECT 1) INSERT INTO t FROM x", YES, &[]),
        (
            "WITH x AS (SELECT 1) MERGE INTO t USING x ON true WHEN MATCHED THEN DELETE",
            YES,
            &[MergeWithoutCondition],
        ),
        (
            "WITH x AS (WITH y AS (SELECT 1) DELETE FROM t RETURNING a) FROM x",
            YES,
            DELETE,
        ),
        (
            "WITH x AS (UPDATE t SET a = 9 RETURNING a) DELETE FROM u",
            YES,
            &[UpdateWithoutWhere, DeleteWithoutWhere],
        ),
        (
            "WITH x AS (DELETE FROM t), y AS (DELETE FROM u) SELECT 1",
            YES,
            DELETE,
        ),
        ("WITH x AS (SELECT 1) (SELECT 2)", NO, &[]),
    ]);
}

#[test]
fn an_explain_runs_its_statement_only_with_analyze_or_a_pivot() {
    check(&[
        ("EXPLAIN DELETE FROM t", NO, &[]),
        ("EXPLAIN WITH d AS (DELETE FROM t) FROM d", NO, &[]),
        ("EXPLAIN (FORMAT json) DELETE FROM t", NO, &[]),
        ("EXPLAIN\u{a0}ANALYZE DELETE FROM t", YES, DELETE),
        ("EXPLAIN ANALYZE DELETE FROM t WHERE true", YES, &[]),
        (
            "EXPLAIN (FORMAT json, ANALYZE) UPDATE t SET a = 9",
            YES,
            UPDATE,
        ),
        (
            "EXPLAIN ANALYZE (FORMAT json) WITH x AS (SELECT 1) DELETE FROM t",
            YES,
            DELETE,
        ),
        ("EXPLAIN ANALYZE FROM t", NO, &[]),
        ("EXPLAIN ANALYZE EXECUTE p", UNKNOWN, &[]),
        ("EXPLAIN ANALYZE CREATE TABLE z AS SELECT 1", UNKNOWN, &[]),
        (
            "EXPLAIN WITH d AS (DELETE FROM t RETURNING a) PIVOT d ON a",
            YES,
            DELETE,
        ),
        (
            "EXPLAIN PIVOT_WIDER (WITH d AS (DELETE FROM t) FROM d) ON a",
            YES,
            DELETE,
        ),
        (
            "EXPLAIN WITH d AS (WITH x AS (SELECT 1) DELETE FROM t) PIVOT d ON a",
            YES,
            DELETE,
        ),
        (
            "EXPLAIN PREPARE p AS WITH d AS (DELETE FROM t) PIVOT d ON a",
            YES,
            DELETE,
        ),
        ("EXPLAIN DELETE FROM t USING (PIVOT u ON a)", NO, &[]),
        (
            "EXPLAIN WITH d AS (DELETE FROM t) FROM d; PIVOT t ON a",
            NO,
            &[],
        ),
        ("EXPLAIN WITH d AS (DELETE FROM t) UNPIVOT d ON a", NO, &[]),
    ]);
}

#[test]
fn a_prepared_statement_counts_as_if_it_ran() {
    check(&[
        ("PREPARE p AS DELETE FROM t RETURNING 1a", YES, DELETE),
        ("PREPARE p(INTEGER) AS UPDATE t SET a = $1", YES, UPDATE),
        ("PREPARE p AS DELETE FROM t WHERE a = 1", YES, &[]),
        (
            "PREPARE p AS WITH x AS (SELECT 1) DELETE FROM t",
            YES,
            DELETE,
        ),
        ("PREPARE p AS SELECT 1 AS delete", UNKNOWN, &[]),
        ("PREPARE delete AS SELECT 1", UNKNOWN, &[]),
        ("EXPLAIN PREPARE p AS DELETE FROM t", NO, &[]),
    ]);
}

#[test]
fn brackets_that_do_not_match_hide_nothing() {
    check(&[
        ("DELETE FROM t)", YES, DELETE),
        ("DELETE FROM t ) ] } WHERE true", YES, &[]),
        ("DELETE FROM t USING (SELECT 1 WHERE true", YES, DELETE),
        (
            "DELETE FROM t USING (SELECT 1 WHERE true; SELECT 1",
            YES,
            DELETE,
        ),
        ("DELETE FROM t USING ([{ SELECT 1 WHERE true", YES, DELETE),
        ("WITH d AS (DELETE FROM t", YES, DELETE),
        ("; ) DELETE FROM t", UNKNOWN, &[]),
        ("SELECT 1); DELETE FROM t", YES, DELETE),
    ]);
}

#[test]
fn only_the_outer_verb_that_runs_controls_the_transaction() {
    let controls = |sql: &str| reading(sql).transaction_control;
    for sql in [
        "\u{feff}COMMIT",
        "BEGIN\u{a0}TRANSACTION",
        "start transaction",
        "END",
        "ROLLBACK",
        "ABORT",
        "EXPLAIN ANALYZE COMMIT",
        "SELECT 1; COMMIT",
    ] {
        assert!(controls(sql), "{sql:?}");
        let r = reading(sql);
        assert_ne!(r.writes, Writes::Yes, "{sql:?}");
        assert!(r.unguarded.is_empty(), "{sql:?}");
    }
    for sql in [
        "EXPLAIN COMMIT",
        "SELECT 1 AS commit",
        "\"COMMIT\"",
        "-- COMMIT",
        "PREPARE p AS COMMIT",
        "WITH x AS (COMMIT) SELECT 1",
    ] {
        assert!(!controls(sql), "{sql:?}");
    }
}

#[test]
fn deep_nesting_is_read_once_and_without_recursion() {
    let mut deep = String::from("WITH x ");
    for _ in 0..100_000 {
        let _ = write!(deep, "AS (WITH x ");
    }
    let analyzed = format!("EXPLAIN {deep} AS (DELETE FROM t");
    let started = Instant::now();
    assert_eq!(reading(&deep).writes, Writes::No);
    assert_eq!(reading(&analyzed).writes, Writes::No);
    let pivot = reading(&format!("{analyzed} PIVOT"));
    assert_eq!(pivot.unguarded, DELETE);
    let brackets = "(".repeat(100_000);
    let where_inside = format!("DELETE FROM t USING {brackets} WHERE");
    assert_eq!(reading(&where_inside).unguarded, DELETE);
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{took:?}");
}
