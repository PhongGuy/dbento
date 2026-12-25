use super::{Answer, answer};

/// Asserts that every text answers with `want`.
#[track_caller]
fn all(want: Answer, texts: &[&str]) {
    let wrong: Vec<_> = texts
        .iter()
        .map(|sql| (sql, answer(sql)))
        .filter(|(_, got)| *got != want)
        .collect();
    assert!(wrong.is_empty(), "not {want:?}: {wrong:#?}");
}

#[test]
fn a_write_without_a_returning_of_its_own_answers_with_a_count() {
    all(
        Answer::Count,
        &[
            "DELETE FROM t",
            "insert into t values (1)",
            "UPDATE t SET a = 1",
            "COPY t TO 'f'",
            "MERGE INTO t USING u ON t.a = u.a WHEN MATCHED THEN DELETE",
            "\u{feff}DELETE FROM t",
            "/* a /* b */ c */ DELETE FROM t",
            "-- c\rDELETE FROM t",
            "; ; DELETE FROM t;",
            "WITH d AS (SELECT 1) DELETE FROM t",
            "WITH d(a) AS (SELECT 1), e AS MATERIALIZED (SELECT 2) INSERT INTO t FROM d",
            "WITH d AS (SELECT 1) UPDATE t SET a = 1",
            "WITH d AS (SELECT 1a) MERGE INTO t USING d ON true WHEN MATCHED THEN DELETE",
            "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u FROM d",
            "COPY (DELETE FROM t RETURNING a) TO 'f'",
        ],
    );
}

#[test]
fn a_returning_counts_only_as_the_clause_of_the_statement() {
    all(
        Answer::Rows,
        &[
            "DELETE FROM t RETURNING a",
            "DELETE FROM t RETURNING $\u{e9}$x$\u{e9}$, 1a",
            "INSERT INTO t VALUES (1) RETURNING 5000000000Count",
            "WITH d AS (SELECT 1) UPDATE t SET a = 1 RETURNING(a)",
            "UPDATE t AS returning SET a = 1 RETURNING a",
        ],
    );
    all(
        Answer::Count,
        &[
            "UPDATE t SET a = t.returning",
            "UPDATE t SET a = $returning",
            "UPDATE t SET a = \"returning\"",
            "UPDATE t SET a = `returning`",
            "UPDATE t AS returning SET a = 1",
            "DELETE FROM t WHERE a = 'RETURNING a' -- RETURNING a",
        ],
    );
}

#[test]
fn a_query_and_whatever_may_hold_one_answers_with_rows() {
    all(
        Answer::Rows,
        &[
            "SELECT 1",
            "(SELECT 1)",
            "((SELECT 1))",
            "\u{feff}SELECT 1",
            "WITH d AS (SELECT 1) SELECT * FROM d",
            "WITH d AS (SELECT 1) (SELECT * FROM d)",
            "WITH d AS (DELETE FROM t RETURNING a) FROM d",
            "FROM t",
            "VALUES (1)",
            "DESC t",
            "PIVOT_WIDER t ON a",
            "EXPLAIN DELETE FROM t",
            "EXPLAIN ANALYZE DELETE FROM t",
            "PRAGMA table_info('t')",
            "CALL range(1)",
            "EXECUTE p",
            "",
            "WITH d AS (SELECT 1)",
        ],
    );
}

#[test]
fn every_other_statement_is_only_done() {
    all(
        Answer::Done,
        &[
            "CREATE TABLE u AS SELECT 1 AS returning",
            "SET threads = 2",
            "USE main",
            "DROP TABLE t",
            "TRUNCATE t",
            "BEGIN",
            "PREPARE p AS DELETE FROM t RETURNING a",
            "PREPARE p AS SELECT 1",
        ],
    );
}
