use super::{commits, moves_sequence, stop_undoes, writes_as_read};

/// Every text that `told` answers otherwise than `want`.
#[track_caller]
fn all(told: fn(&str) -> bool, want: bool, texts: &[&str]) {
    let wrong: Vec<_> = texts.iter().filter(|sql| told(sql) != want).collect();
    assert!(wrong.is_empty(), "not {want}: {wrong:#?}");
}

/// Each streams, and a stop surely undoes every write in it.
const HANDS_ON: &[&str] = &[
    "WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "with d as (insert into t values (1) returning a) select 1",
    "WITH d AS (UPDATE t SET a = 1 RETURNING a) FROM d",
    "WITH d AS (DELETE FROM t RETURNING 1a) TABLE d",
    "WITH d AS (DELETE FROM t RETURNING a) VALUES (1)",
    "(WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d)",
    "WITH d AS (DELETE FROM t RETURNING a) (SELECT * FROM d)",
    "WITH d AS NOT MATERIALIZED (DELETE FROM t RETURNING a) SELECT * FROM d",
    "WITH d AS (WITH x AS (SELECT 1) DELETE FROM t RETURNING a) SELECT * FROM d",
    "WITH x AS (SELECT 1), d AS (DELETE FROM t RETURNING a) SELECT * FROM x",
    "WITH d AS (DELETE FROM t RETURNING a), e AS (DELETE FROM u RETURNING a) FROM d, e",
    "\u{feff}; WITH d AS (DELETE FROM t RETURNING(a)) SELECT * FROM d;",
    "WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d UNPIVOT (v FOR n IN (a))",
];

/// Each may stream, but what a stop leaves of it is not sure.
const IN_DOUBT: &[&str] = &[
    "WITH e AS (DELETE FROM u), d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "WITH d AS (DELETE FROM t RETURNING a), e AS (DELETE FROM u) SELECT * FROM d",
    "WITH c AS (COPY t TO 'f' (RETURN_FILES)) SELECT * FROM c",
    "WITH c AS (COPY t TO 'f' (FORMAT csv, return_stats true)) SELECT * FROM c",
    "WITH c AS (COPY t TO 'f'), d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "WITH d AS (DELETE FROM t RETURNING a) PIVOT d ON a USING count(*)",
    "WITH d AS (DELETE FROM t RETURNING a) FROM d PIVOT (count(*) FOR a IN (1, 2))",
    "WITH d AS (DELETE FROM t RETURNING a) SELECT a AS pivot FROM d",
];

/// Reading any of these on would help nothing, and some would never end.
const NEITHER: &[&str] = &[
    "SELECT * FROM t",
    "SELECT \"delete\" FROM t",
    "SELECT a AS delete FROM t",
    "SELECT nextval('s')",
    "WITH delete AS (SELECT 1a) SELECT * FROM delete",
    "WITH w AS (SELECT 'DELETE FROM t RETURNING a') FROM w",
    "WITH d AS (DELETE FROM t) SELECT * FROM range(9)",
    "WITH d AS (TRUNCATE t) SELECT 1",
    "WITH d AS (DELETE FROM t AS x WHERE x.returning) SELECT 1",
    "WITH c AS (COPY t TO 'f') SELECT 1",
    "DELETE FROM t RETURNING a",
    "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u FROM d",
    "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u FROM d RETURNING a",
    "EXPLAIN WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "EXPLAIN ANALYZE WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "EXPLAIN (ANALYZE) (WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d)",
    "PREPARE p AS WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "EXECUTE p",
    "CALL f()",
    "CREATE TABLE z AS WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
    "",
];

#[test]
fn a_query_over_a_write_that_returns_rows_is_read_to_its_end() {
    all(writes_as_read, true, HANDS_ON);
    all(writes_as_read, true, IN_DOUBT);
    all(writes_as_read, false, NEITHER);
    let upsert = "WITH d AS (INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1 \
                  RETURNING a) SELECT * FROM d";
    assert!(writes_as_read(upsert));
}

#[test]
fn a_stop_surely_undoes_only_writes_that_all_return_rows() {
    all(stop_undoes, true, HANDS_ON);
    all(stop_undoes, false, IN_DOUBT);
    all(stop_undoes, false, NEITHER);
}

#[test]
fn a_sequence_moves_where_its_function_is_called() {
    all(
        moves_sequence,
        true,
        &[
            "SELECT nextval('s')",
            "SELECT NEXTVAL /* c */ ('s') FROM t",
            "SELECT \"nextval\"('s')",
            "SELECT main.setval('s', 5)",
            "SELECT 's'.nextval()",
            "SELECT a FROM t WHERE a > (SELECT nextval('s'))",
        ],
    );
    all(
        moves_sequence,
        false,
        &[
            "SELECT nextval FROM t",
            "SELECT currval('s')",
            "SELECT 'nextval(''s'')'",
            "SELECT 1 -- nextval('s')",
            "SELECT nextval, (a) FROM t",
            "SELECT n FROM hidden",
        ],
    );
}

#[test]
fn a_commit_is_told_by_its_first_token() {
    all(
        commits,
        true,
        &[
            "COMMIT",
            "commit transaction",
            "END",
            "; /* c */ End;",
            "\u{feff}COMMIT",
        ],
    );
    all(
        commits,
        false,
        &[
            "ROLLBACK",
            "ABORT",
            "BEGIN",
            "\"commit\"",
            "SELECT 1 AS commit",
            "EXPLAIN COMMIT",
            "",
        ],
    );
}
