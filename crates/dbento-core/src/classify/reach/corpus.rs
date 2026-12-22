//! Every statement here must reach the same names, in the same order, under both walks.

use std::collections::BTreeSet;

use super::{assert_same_reach, pg_reach};
use crate::parse_stack::{NEST_DEPTH, NEST_SHAPES, PG_SHAPES, deepest_accepted, nesting::nest};

/// The Postgres statements of the classify tests, gathered from their sources in order.
const CLASSIFY: &[&str] = &[
    "SELECT 1",
    "VALUES (1)",
    "TABLE t",
    "SHOW search_path",
    "EXPLAIN SELECT * FROM t",
    "WITH x AS (SELECT 1) SELECT * FROM x",
    "-- c\nSELECT 2;",
    "CREATE TABLE x(a int)",
    "SELECT 1 FOR UPDATE",
    "SELECT * INTO t2 FROM t",
    "INSERT INTO t VALUES (1)",
    "MERGE INTO t USING u ON t.id = u.id WHEN MATCHED THEN DELETE",
    "SET work_mem = '8MB'",
    "DO $$ BEGIN END $$",
    "VACUUM",
    "UPDATE t SET a = 1",
    "DELETE FROM t",
    "UPDATE t SET a = 1 WHERE id = 2",
    "DELETE FROM t WHERE true",
    "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d",
    "EXPLAIN ANALYZE DELETE FROM t",
    "WITH u AS (UPDATE t SET a = 1 RETURNING *) DELETE FROM t",
    "PREPARE p AS DELETE FROM t",
    "PREPARE p AS UPDATE t SET a = 1 WHERE id = $1",
    "SELEC x",
    "CREATE TABLE v AS SELECT a FROM t GROUP BY ALL",
    "CREATE TABLE v (a int GENERATED ALWAYS AS (1) VIRTUAL)",
    "CREATE TABLE v (a int GENERATED ALWAYS AS (1) STORED)",
    "ALTER TABLE t ADD COLUMN b int GENERATED ALWAYS AS (1) VIRTUAL",
    "BEGIN",
    "START TRANSACTION READ WRITE",
    "COMMIT",
    "END",
    "ROLLBACK",
    "SAVEPOINT a",
    "RELEASE a",
    "ROLLBACK TO a",
    "PREPARE TRANSACTION 'x'",
    "COMMIT PREPARED 'x'",
    "COMMIT AND CHAIN",
    "SET TRANSACTION READ WRITE",
    "SET LOCAL TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
    "SET transaction_read_only = off",
    "SELECT set_config('transaction_read_only', 'off', true)",
    "RESET ALL",
    "SET search_path = app",
    "COPY t FROM STDIN",
    "COPY t TO STDOUT",
    "COPY (SELECT 1) TO STDOUT",
    "SET NAMES 'LATIN1'",
    "SET client_encoding = 'LATIN1'",
    "SET LOCAL CLIENT_ENCODING TO latin1",
    "COPY t TO '/tmp/x'",
    "COPY t FROM PROGRAM 'cat'",
    "RESET client_encoding",
    "SET client_encoding TO DEFAULT",
    "SELECT set_config('client_encoding', 'LATIN1', false)",
    "SET DateStyle = 'SQL, DMY'",
    "SET LOCAL extra_float_digits = 0",
    "RESET IntervalStyle",
    "SET TIME ZONE 'UTC'",
    "SET ROLE NONE",
    "SHOW DateStyle",
    "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
    "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
    "SELECT set_config('DateStyle', 'SQL', false)",
    "CREATE FUNCTION f() RETURNS int LANGUAGE sql SET search_path = public AS 'SELECT 1'",
    "ALTER ROLE CURRENT_USER SET work_mem = '64MB'",
    "ALTER DATABASE postgres SET DateStyle = 'SQL'",
    "not sql at all",
    "DROP TABLE t",
    "DROP TABLE IF EXISTS a, b CASCADE",
    "DROP DATABASE d",
    "DROP ROLE r",
    "DROP USER u",
    "DROP GROUP g",
    "DROP OWNED BY r",
    "DROP TABLESPACE s",
    "DROP SUBSCRIPTION s",
    "DROP USER MAPPING FOR u SERVER s",
    "DROP SCHEMA s CASCADE",
    "DROP EXTENSION e",
    "DROP SERVER s",
    "DROP POLICY p ON t",
    "DROP TRIGGER tr ON t",
    "DROP RULE r ON t",
    "DROP CAST (int AS text)",
    "DROP PUBLICATION p",
    "DROP EVENT TRIGGER e",
    "DROP TRANSFORM FOR int LANGUAGE sql",
    "DROP INDEX CONCURRENTLY i",
    "DROP MATERIALIZED VIEW m",
    "DROP FUNCTION f()",
    "DROP PROCEDURE p()",
    "DROP ROUTINE r()",
    "DROP AGGREGATE a(int)",
    "DROP OPERATOR + (int, int)",
    "DROP OPERATOR CLASS c USING btree",
    "DROP OPERATOR FAMILY f USING btree",
    "DROP DOMAIN d",
    "DROP TYPE ty",
    "DROP SEQUENCE s",
    "DROP VIEW v",
    "DROP FOREIGN TABLE f",
    "DROP FOREIGN DATA WRAPPER w",
    "DROP ACCESS METHOD a",
    "DROP STATISTICS s",
    "DROP TEXT SEARCH CONFIGURATION c",
    "DROP LANGUAGE l",
    "DROP COLLATION c",
    "DROP CONVERSION c",
    "-- note\ndrop table t",
    "TRUNCATE t",
    "truncate table only a, b restart identity cascade",
    "ALTER TABLE t DROP COLUMN c",
    "CREATE RULE r AS ON DELETE TO t DO INSTEAD NOTHING",
    "WITH w AS (SELECT 1) SELECT s.f(a)::my_t, count(*) FROM w, public.t \
         WHERE a BETWEEN 1 AND 2 AND b = ANY (SELECT c FROM u)",
    "SELECT ARRAY[g(1)], t.a, (t).h, CASE t.a WHEN 1 THEN 2 END FROM t JOIN u USING (a) \
         WHERE a IN (SELECT b FROM u) ORDER BY a USING <",
    "(WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d)",
    "SELECT * FROM t",
    "SELECT $1",
];

#[test]
fn classify_statements_reach_the_same_under_both_walks() {
    let mut read = 0;
    for sql in CLASSIFY {
        read += usize::from(assert_same_reach(sql).is_some());
    }
    assert!(read >= 100, "only {read} statements were read");
}

#[test]
fn nested_shapes_reach_the_same_at_small_and_deepest_depths() {
    for shape in PG_SHAPES {
        for depth in [1, 16, 47] {
            assert!(
                assert_same_reach(&nest(shape, depth)).is_some(),
                "{} x{depth}",
                shape.1
            );
        }
        let deepest = deepest_accepted(shape);
        assert!(
            assert_same_reach(&nest(shape, deepest)).is_some(),
            "{} x{deepest}",
            shape.1
        );
    }
    for shape in NEST_SHAPES {
        for depth in [16, NEST_DEPTH] {
            assert_same_reach(&nest(shape, depth));
        }
    }
}

/// Three reads that repeat one name two thousand times.
fn wide_statements() -> [String; 3] {
    let wide = |head: &str, tail: &str| format!("{head}{}", tail.repeat(1999));
    [
        wide("SELECT 1 FROM t WHERE a = 1", " AND a = 1"),
        wide("SELECT a", ", a"),
        wide("SELECT 1 FROM t", ", t"),
    ]
}

/// The torture fixture script and the ranges of its non-blank statements.
fn torture_script() -> (String, Vec<std::ops::Range<usize>>) {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../dbento-cli/tests/fixtures/pg_torture.sql"
    );
    let script = std::fs::read_to_string(path).expect("read the torture fixture");
    let pieces = crate::split::split(&script)
        .into_iter()
        .filter(|p| !p.blank)
        .map(|p| p.range)
        .collect();
    (script, pieces)
}

#[test]
fn wide_statements_reach_the_same_under_both_walks() {
    for sql in wide_statements() {
        assert!(assert_same_reach(&sql).is_some());
    }
}

#[test]
fn torture_fixture_statements_reach_the_same_under_both_walks() {
    let (script, pieces) = torture_script();
    assert!(assert_same_reach(&script).is_some(), "the whole script");
    assert!(pieces.len() >= 20, "only {} statements", pieces.len());
    for range in pieces {
        assert!(
            assert_same_reach(&script[range.clone()]).is_some(),
            "{range:?}"
        );
    }
}

#[test]
fn pg_reach_keeps_every_distinct_name_once() {
    // The volatility check's verdict depends only on which names appear, so the returned
    // lists must hold the raw walk's distinct names, each exactly once.
    fn once<T: Ord + Clone + std::fmt::Debug>(got: &[T], raw: &[T], what: &str, sql: &str) {
        let distinct: BTreeSet<T> = raw.iter().cloned().collect();
        let got_set: BTreeSet<T> = got.iter().cloned().collect();
        assert_eq!(got_set, distinct, "{what}: {}", super::start_of(sql));
        assert_eq!(
            got.len(),
            distinct.len(),
            "{what} repeats: {}",
            super::start_of(sql)
        );
    }
    let (script, pieces) = torture_script();
    let mut sqls: Vec<String> = CLASSIFY.iter().map(|s| (*s).to_owned()).collect();
    sqls.extend(wide_statements());
    sqls.extend(pieces.into_iter().map(|r| script[r].to_owned()));
    for sql in &sqls {
        let Some(raw) = assert_same_reach(sql) else {
            continue;
        };
        let d = pg_reach(sql).expect("a read the raw walk reaches");
        once(&d.funcs, &raw.funcs, "funcs", sql);
        once(&d.ops, &raw.ops, "ops", sql);
        once(&d.rels, &raw.rels, "rels", sql);
        once(&d.types, &raw.types, "types", sql);
        once(&d.attrs, &raw.attrs, "attrs", sql);
    }
}
