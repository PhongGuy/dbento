//! What a `MERGE` leaves behind on a real server, against whether it asks first.
use std::time::Duration;

use crate::support::{Cell, pg_fixture, run};
use dbento_core::{Limits, Session, SessionOptions, Unguarded};

/// Texts that reach all three rows of `t`, and that both engines take.
const ALL_ROWS: &[&str] = &[
    "MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING u ON 1 = 1 WHEN MATCHED THEN UPDATE SET a = 9",
    "MERGE INTO t USING u ON u.k = 1 WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING u ON a > 0 WHEN MATCHED THEN DELETE",
    "MERGE INTO t AS x USING u AS t ON t.k = 1 WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING u ON EXISTS (SELECT 1 FROM t WHERE t.a = 1) WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING u ON CASE WHEN t.a = u.k THEN true ELSE true END WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING (SELECT 7 AS k) q ON t.a = q.k WHEN NOT MATCHED BY SOURCE THEN DELETE",
    "MERGE INTO t USING u ON t.a = u.k WHEN MATCHED THEN UPDATE SET a = 9 \
     WHEN NOT MATCHED BY SOURCE THEN DELETE",
    "MERGE INTO t USING u ON true WHEN MATCHED AND t.a = 1 THEN UPDATE SET a = 9 \
     WHEN MATCHED THEN DELETE",
    "WITH c AS (SELECT 1 AS k) MERGE INTO t USING c ON c.k = 1 WHEN MATCHED THEN DELETE",
    "MERGE INTO t USING u JOIN u AS v ON u.k = v.k ON v.k = 1 WHEN MATCHED THEN DELETE",
];

/// Texts that leave a row of `t` as it was and do not ask.
const SOME_ROWS: &[&str] = &[
    "MERGE INTO t USING u ON t.a = u.k WHEN MATCHED THEN DELETE",
    "MERGE INTO t AS x USING u AS y ON y.k = x.a WHEN MATCHED THEN UPDATE SET a = 9",
    "MERGE INTO t USING u ON true WHEN MATCHED AND t.a = 1 THEN DELETE",
    "MERGE INTO t USING u ON t.a = u.k WHEN NOT MATCHED BY SOURCE AND t.a = 2 THEN DELETE",
    "MERGE INTO t USING u ON true WHEN MATCHED THEN DO NOTHING",
    "MERGE INTO t USING u ON false WHEN NOT MATCHED THEN INSERT (a) VALUES (u.k)",
    "MERGE INTO t USING u ON t.a = u.k WHEN MATCHED THEN UPDATE SET a = CASE WHEN u.k = 1 THEN 8 \
     ELSE 9 END WHEN NOT MATCHED THEN INSERT (a) VALUES (u.k)",
    "MERGE INTO t USING u JOIN u AS v ON u.k = v.k ON t.a = v.k WHEN MATCHED THEN DELETE",
];

const RESET: &str = "DROP TABLE IF EXISTS t; DROP TABLE IF EXISTS u; CREATE TABLE t(a INTEGER); \
    INSERT INTO t VALUES (1), (2), (3); CREATE TABLE u(k INTEGER); INSERT INTO u VALUES (1)";

/// Runs `sql` within a bound far past what three rows take, and fails if any statement does.
async fn all(s: &mut Session, sql: &str) -> Vec<Vec<Cell>> {
    let ran = tokio::time::timeout(Duration::from_secs(30), run(s, sql, Limits::default()))
        .await
        .unwrap_or_else(|_| panic!("{sql:?} never ended"));
    let mut rows = Vec::new();
    for result in ran {
        rows = result.unwrap_or_else(|e| panic!("{sql:?}: {e:?}")).rows;
    }
    rows
}

/// Whether `sql` asks as an unguarded MERGE, and whether it left no row of `t` as it was.
async fn judged(s: &mut Session, sql: &str) -> (bool, bool) {
    all(s, RESET).await;
    let read = "SELECT a FROM t ORDER BY a";
    let before = all(s, read).await;
    let asks = {
        let mut script = s.script(sql);
        let pending = tokio::time::timeout(Duration::from_secs(30), script.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let kinds = &pending.classification().unguarded;
        kinds.contains(&Unguarded::MergeWithoutCondition)
    };
    all(s, sql).await;
    let after = all(s, read).await;
    (asks, !before.iter().any(|row| after.contains(row)))
}

async fn check(s: &mut Session, only_here: &[&str]) {
    let mut wrong = Vec::new();
    for sql in ALL_ROWS.iter().chain(only_here) {
        if judged(s, sql).await != (true, true) {
            wrong.push(format!("reaches every row and asks: {sql}"));
        }
    }
    for sql in SOME_ROWS {
        if judged(s, sql).await != (false, false) {
            wrong.push(format!("leaves a row and does not ask: {sql}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_merge_that_reaches_every_row_asks_on_postgres() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let cte = "WITH m AS (MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE RETURNING t.a) \
               SELECT * FROM m";
    check(&mut s, &[cte]).await;
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_merge_that_reaches_every_row_asks_on_duckdb() {
    let fx = crate::support::duckdb_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let lambda = "MERGE INTO t USING (SELECT 1 AS k, [1] AS l) u \
                  ON len(list_filter(u.l, lambda t: t = 1)) = 1 WHEN MATCHED THEN DELETE";
    check(&mut s, &[lambda]).await;
    // USING names a column both sides have, so it is a key.
    let keyed = "MERGE INTO t USING (SELECT 1 AS a) u USING (a) WHEN MATCHED THEN DELETE";
    assert_eq!(judged(&mut s, keyed).await, (false, false));
    let rest =
        "MERGE INTO t USING (SELECT 7 AS a) u USING (a) WHEN NOT MATCHED BY SOURCE THEN DELETE";
    assert_eq!(judged(&mut s, rest).await, (true, true));
}
