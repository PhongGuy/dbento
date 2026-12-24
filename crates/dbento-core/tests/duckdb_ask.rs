#![cfg(feature = "duckdb")]
//! What DuckDB does with a text, against what the classification says before it runs.
use std::time::Duration;

use crate::support::{Cell, duckdb_fixture, run};
use dbento_core::{Limits, Session, SessionOptions, Unguarded, Writes};

type Row = (&'static str, Writes, &'static [Unguarded], bool, bool);

const ASKED: &[Row] = include!("fixtures/duckdb/asked.rs");

const SETUP: &str = "CREATE TABLE t(a INTEGER, b VARCHAR, c VARCHAR, l INTEGER[]); \
    INSERT INTO t VALUES (1, 'x', 'p', [1]), (2, 'y', 'q', [2]), (3, 'z', 'r', [3]); \
    CREATE TABLE u(a INTEGER); INSERT INTO u VALUES (1)";

/// Texts that may change every row without a missing WHERE being named: a real WHERE that is
/// true, and what no kind of `Unguarded` describes. The latter must still count as a write.
fn excepted(sql: &str) -> bool {
    sql.contains("WHERE true RETURNING 1a")
        || sql == "EXPLAIN\u{a0}ANALYZE DELETE FROM t WHERE true"
        || sql.ends_with("EXECUTE p")
        || sql.contains("MERGE INTO")
        || sql.starts_with("CREATE OR REPLACE TABLE t")
        || sql.starts_with("ALTER TABLE")
}

/// A bound on every wait, far past what one statement on three rows takes.
async fn within<T>(sql: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .unwrap_or_else(|_| panic!("{sql:?} never ended"))
}

/// The rows of `t`, or none when it is gone.
async fn rows(s: &mut Session) -> Vec<Vec<Cell>> {
    let read = "SELECT * FROM t ORDER BY ALL";
    run(s, read, Limits::default())
        .await
        .remove(0)
        .map_or_else(|_| Vec::new(), |r| r.rows)
}

/// What is wrong with the classification of `sql`, judged by the rows it leaves.
async fn misjudged(sql: &str) -> Option<String> {
    let fx = duckdb_fixture(SETUP, "");
    let mut s = within(sql, fx.session(SessionOptions::default())).await;
    if sql.contains("EXECUTE p") {
        let prepare = "PREPARE p AS DELETE FROM t";
        for r in within(sql, run(&mut s, prepare, Limits::default())).await {
            r.unwrap();
        }
    }
    let before = within(sql, rows(&mut s)).await;
    let class = {
        let mut script = s.script(sql);
        let pending = within(sql, script.next()).await.unwrap().unwrap();
        pending.classification().clone()
    };
    // Whether it fails does not matter, only what it leaves.
    within(sql, run(&mut s, sql, Limits::default())).await;
    let after = within(sql, rows(&mut s)).await;
    within(sql, s.close()).await.unwrap();

    let changed = before != after;
    let all = !before.iter().any(|row| after.contains(row));
    let unnamed = all && class.unguarded.is_empty() && !excepted(sql);
    let unseen = changed && class.writes == Writes::No;
    (unnamed || unseen).then(|| format!("{sql:?}: {class:?}, left {after:?}"))
}

#[tokio::test]
async fn a_text_that_changes_every_row_is_never_taken_for_less() {
    let mut wrong = Vec::new();
    for row in ASKED {
        wrong.extend(misjudged(row.0).await);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn the_measured_texts_still_reach_every_row() {
    // Without this the sweep above would pass on texts that no longer run.
    for sql in [
        "\u{feff}DELETE FROM t",
        "WITH x AS (SELECT 1a) DELETE FROM t",
        "UPDATE t SET b = varchar\u{a0}$$ WHERE b = c\u{a0}$$",
        "EXPLAIN WITH d AS (DELETE FROM t RETURNING a, [1] AS k) PIVOT d ON a",
        "WITH d AS (TRUNCATE t) SELECT 1",
        "EXPLAIN\u{a0}ANALYZE DELETE FROM t",
    ] {
        let fx = duckdb_fixture(SETUP, "");
        let mut s = within(sql, fx.session(SessionOptions::default())).await;
        let before = within(sql, rows(&mut s)).await;
        within(sql, run(&mut s, sql, Limits::default())).await;
        let after = within(sql, rows(&mut s)).await;
        assert_eq!(before.len(), 3, "{sql:?}");
        assert!(!before.iter().any(|row| after.contains(row)), "{sql:?}");
        within(sql, s.close()).await.unwrap();
    }
}
