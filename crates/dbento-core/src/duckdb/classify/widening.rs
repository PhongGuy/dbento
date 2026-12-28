//! The DuckDB reading may only add to the Postgres one.

use proptest::prelude::*;

use super::{duckdb_classification, duckdb_sets_session, postgres_reading};
use crate::Engine;
use crate::session::{Classification, Unguarded, Writes};
use crate::write_check::write_question;

type Row = (&'static str, Writes, &'static [Unguarded], bool, bool);

const ASKED: &[Row] = include!("../../../tests/fixtures/duckdb/asked.rs");

fn unguarded(sql: &str) -> Vec<Unguarded> {
    duckdb_classification(sql).unwrap().unguarded
}

fn asks(sql: &str, class: &Classification) -> bool {
    write_question(Engine::Duckdb, sql, class).is_some()
}

/// What `sql` lost by being read as DuckDB too, if anything.
fn lost(sql: &str) -> Option<String> {
    let (old, new) = match (postgres_reading(sql), duckdb_classification(sql)) {
        (Ok(old), Ok(new)) => (old, new),
        (Err(_), Err(_)) => return None,
        (old, new) => return Some(format!("{sql:?}: {old:?} became {new:?}")),
    };
    let kept = (new.writes == old.writes || old.writes == Writes::No)
        && new.unguarded.starts_with(&old.unguarded)
        && (new.transaction_control || !old.transaction_control)
        && (old.session_only || !new.session_only)
        && (asks(sql, &new) || !asks(sql, &old));
    (!kept).then(|| format!("{sql:?}: {old:?} became {new:?}"))
}

#[test]
fn a_delete_of_all_rows_is_unguarded() {
    assert_eq!(unguarded("DELETE FROM t"), [Unguarded::DeleteWithoutWhere]);
}

#[test]
fn a_delete_with_a_no_break_space_is_unguarded() {
    assert_eq!(
        unguarded("DELETE\u{a0}FROM t"),
        [Unguarded::DeleteWithoutWhere]
    );
}

#[test]
fn a_delete_after_a_byte_order_mark_is_unguarded() {
    assert_eq!(
        unguarded("\u{feff}DELETE FROM t"),
        [Unguarded::DeleteWithoutWhere]
    );
}

#[test]
fn a_delete_returning_what_postgres_cannot_lex_is_unguarded() {
    assert_eq!(
        unguarded("DELETE FROM t RETURNING 1a"),
        [Unguarded::DeleteWithoutWhere]
    );
}

#[test]
fn a_delete_after_a_cte_postgres_cannot_lex_is_unguarded() {
    assert_eq!(
        unguarded("WITH x AS (SELECT 1a) DELETE FROM t"),
        [Unguarded::DeleteWithoutWhere]
    );
}

#[test]
fn a_commit_after_a_byte_order_mark_controls_the_transaction() {
    let class = duckdb_classification("\u{feff}COMMIT").unwrap();
    assert!(class.transaction_control && !class.session_only);
}

/// The keyword is in a comment, but the leading-keyword scan ends that comment too early.
#[test]
fn control_that_only_the_postgres_reading_sees_is_kept() {
    let sql = "/* /* */ COMMIT */ SELECT 1";
    let class = duckdb_classification(sql).unwrap();
    assert_eq!(class.writes, Writes::No);
    assert!(class.unguarded.is_empty() && !class.session_only);
    assert!(class.transaction_control);
    assert!(!crate::duckdb::lex::reading(sql).transaction_control);
}

#[test]
fn a_write_the_postgres_reading_takes_for_a_read_counts() {
    let writes = |sql: &str| duckdb_classification(sql).unwrap().writes;
    for sql in [
        "/* /* */ SELECT */ MERGE INTO t USING (SELECT [1] AS x) q ON true WHEN MATCHED THEN DELETE",
        "EXPLAIN\u{a0}ANALYZE DELETE FROM t WHERE true",
        "WITH d AS (TRUNCATE t) SELECT 1",
        // Each way to end the comment finds another first word, and a write behind it.
        "-- c\rWITH x AS (FROM t)\nINSERT INTO u FROM x",
    ] {
        assert_eq!(writes(sql), Writes::Yes, "{sql:?}");
    }
    for sql in [
        "EXPLAIN ANALYZE EXECUTE p",
        "EXPLAIN ANALYZE CREATE TABLE z AS SELECT 1",
    ] {
        assert_eq!(writes(sql), Writes::Unknown, "{sql:?}");
    }
    // An unreadable text stays unreadable, whatever verb DuckDB finds.
    assert_eq!(writes("DELETE FROM t RETURNING 1a"), Writes::Unknown);
}

/// Pins the reading that everything else is measured against, so that an edit of it shows.
#[test]
fn the_postgres_reading_has_not_moved() {
    let wrong: Vec<String> = ASKED
        .iter()
        .filter_map(
            |&(sql, writes, unguarded, transaction_control, session_only)| {
                // A session trims a statement before it is judged.
                let got = postgres_reading(sql.trim()).unwrap();
                let same = got.writes == writes
                    && got.unguarded == unguarded
                    && got.transaction_control == transaction_control
                    && got.session_only == session_only;
                (!same).then(|| format!("{sql:?}: {got:?}"))
            },
        )
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn no_measured_text_loses_a_question() {
    let wrong: Vec<String> = ASKED
        .iter()
        .flat_map(|row| [lost(row.0), lost(row.0.trim())])
        .flatten()
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The measured texts that the Postgres reading alone takes for a read, though they are not.
const NO_LONGER_READS: &[(&str, Writes)] = &[
    (
        "/* /* */ SELECT */ DELETE FROM t RETURNING [1]",
        Writes::Yes,
    ),
    ("EXPLAIN\u{a0}ANALYZE DELETE FROM t", Writes::Yes),
    (
        "EXPLAIN WITH d AS (DELETE FROM t RETURNING a, [1] AS k) PIVOT d ON a",
        Writes::Yes,
    ),
    ("WITH d AS (TRUNCATE t) SELECT 1", Writes::Yes),
    (
        "/* /* */ SELECT */ MERGE INTO t USING (SELECT [1] AS x) q ON true WHEN MATCHED THEN DELETE",
        Writes::Yes,
    ),
    ("EXPLAIN\u{a0}ANALYZE DELETE FROM t WHERE true", Writes::Yes),
    ("EXPLAIN ANALYZE EXECUTE p", Writes::Unknown),
    (
        "EXPLAIN ANALYZE CREATE TABLE z AS SELECT 1",
        Writes::Unknown,
    ),
    (
        "EXPLAIN FROM (WITH d AS (DELETE FROM t RETURNING a, [1] AS k) PIVOT d ON a)",
        Writes::Yes,
    ),
    (
        "EXPLAIN PIVOT (WITH d AS (DELETE FROM t RETURNING a, [1] AS k) FROM d) ON a",
        Writes::Yes,
    ),
    (
        "EXPLAIN WITH o AS (WITH d AS (DELETE FROM t RETURNING a, [1] AS k) PIVOT d ON a) FROM o",
        Writes::Yes,
    ),
    (
        "EXPLAIN PREPARE p AS WITH d AS (DELETE FROM t RETURNING a, [1] AS k) PIVOT d ON a",
        Writes::Yes,
    ),
];

#[test]
fn only_the_named_reads_become_writes() {
    let changed: Vec<(&str, Writes)> = ASKED
        .iter()
        .filter_map(|&(sql, ..)| {
            let old = postgres_reading(sql.trim()).unwrap().writes;
            let new = duckdb_classification(sql.trim()).unwrap().writes;
            (old != new).then_some((sql, new))
        })
        .collect();
    assert_eq!(changed, NO_LONGER_READS);
}

#[test]
fn ordinary_reads_and_guarded_writes_read_the_same_both_ways() {
    for sql in [
        "SELECT 1",
        "SELECT * FROM t WHERE a = 1 ORDER BY b",
        "SELECT count(*) delete FROM t",
        "(SELECT 1) UNION ALL (SELECT 2)",
        "FROM t",
        "FROM t SELECT a WHERE a > 1",
        "SELECT * EXCLUDE (a) FROM t",
        "WITH a AS (SELECT [1] AS x) FROM a",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT * FROM r",
        "PIVOT t ON a USING sum(b)",
        "UNPIVOT t ON a, b INTO NAME k VALUE v",
        "DESCRIBE t",
        "SUMMARIZE t",
        "SHOW TABLES",
        "VALUES (1), (2)",
        "TABLE t",
        "EXPLAIN SELECT 1",
        "EXPLAIN FROM t",
        "EXPLAIN ANALYZE SELECT * FROM t",
        "UPDATE t SET a = 9 WHERE a = 1",
        "UPDATE t SET l = [1] FROM u WHERE t.a = u.a RETURNING *",
        "UPDATE t SET a = $as WHERE a = 1",
        "DELETE FROM t WHERE a = 1",
        "DELETE FROM t USING (SELECT 1 AS a) q WHERE t.a = q.a RETURNING t.a",
        "WITH x AS (SELECT 1 AS a) DELETE FROM t USING x WHERE t.a = x.a",
        "WITH d AS (DELETE FROM t WHERE a = 1 RETURNING a) SELECT * FROM d",
        "EXPLAIN ANALYZE DELETE FROM t WHERE a = 1",
        "PREPARE p AS UPDATE t SET a = $1 WHERE a = $2",
        "INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 2",
        "INSERT INTO t BY NAME SELECT 1 AS a",
        "MERGE INTO t USING u ON t.a = u.a WHEN MATCHED THEN DELETE",
        "COPY t TO 'f.csv'",
        "CREATE TABLE z AS SELECT 1",
        "BEGIN TRANSACTION",
        "COMMIT",
        "SET threads = 2",
        "RESET threads",
    ] {
        let old = postgres_reading(sql).unwrap();
        assert_eq!(duckdb_classification(sql).unwrap(), old, "{sql:?}");
    }
}

/// What the two lexers read apart, then what makes a statement write, run or stop asking.
const FRAGMENTS: &[&str] = &[
    "'",
    "\"",
    "`",
    "$$",
    "$a$",
    "$é$",
    "$",
    "E'",
    "\\",
    "\u{a0}",
    "\u{feff}",
    "\u{1680}",
    "\u{85}",
    "/*",
    "*/",
    "--",
    "\r",
    "\n",
    " ",
    ";",
    "1a",
    "é",
    "/* ' */",
    "/* /* */ COMMIT */",
    "/* /* */ BEGIN */",
    "-",
    ".",
    ",",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    " INSERT INTO t ",
    " UPDATE t SET a = 9 ",
    " DELETE FROM t ",
    " MERGE INTO t ",
    " COPY t ",
    " TRUNCATE t ",
    " DROP TABLE t ",
    " WHERE a = 1 ",
    " WHERE ",
    " RETURNING a ",
    " AS ",
    " AS (",
    " WITH x ",
    " WITH x AS (SELECT 1) ",
    " EXPLAIN ",
    " ANALYZE ",
    " (ANALYZE) ",
    " PREPARE p AS ",
    " PIVOT t ON a ",
    " SELECT 1 ",
    " FROM t ",
    " BEGIN ",
    " COMMIT ",
    " SET a = 1 ",
    " a ",
    " t ",
    " [1] ",
];

fn text() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(FRAGMENTS), 0..12).prop_map(|f| f.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32_768))]

    #[test]
    fn no_text_loses_a_question(sql in text()) {
        prop_assert_eq!(lost(&sql), None);
    }
}

#[test]
fn a_setting_is_seen_by_duckdbs_first_word_too() {
    for sql in [
        "\u{feff}SET threads = 2",
        "\u{a0}USE memory",
        "/* /* */ x */ RESET threads",
    ] {
        assert!(duckdb_sets_session(sql), "{sql:?}");
    }
    for sql in [
        "\u{feff}PRAGMA threads=2",
        "\u{feff}CALL f()",
        "\"SET\" x",
        "SELECT 1; SET x = 1",
    ] {
        assert!(!duckdb_sets_session(sql), "{sql:?}");
    }
}
