use crate::support::{collect, run, sqlite_fixture};
use dbento_core::{AiLogin, Limits, Session, SessionOptions, Unguarded, Writes};

#[tokio::test]
async fn statements_are_classified_before_they_run() {
    use Unguarded::{DeleteWithoutWhere as D, UpdateWithoutWhere as U};
    let cases: &[(&str, Writes, &[Unguarded])] = &[
        ("SELECT 1", Writes::No, &[]),
        ("PRAGMA table_info(t)", Writes::No, &[]),
        ("PRAGMA query_only = 0", Writes::No, &[]),
        ("BEGIN", Writes::No, &[]),
        ("INSERT INTO t(a) VALUES (1)", Writes::Yes, &[]),
        (
            "INSERT INTO t(a) VALUES (1) ON CONFLICT(a) DO UPDATE SET a = excluded.a",
            Writes::Yes,
            &[],
        ),
        ("PRAGMA journal_mode = WAL", Writes::Yes, &[]),
        ("DELETE FROM t", Writes::Yes, &[D]),
        ("DELETE FROM t WHERE a = 1", Writes::Yes, &[]),
        ("WITH x AS (SELECT 1) DELETE FROM t", Writes::Yes, &[D]),
        ("UPDATE t SET a = 1", Writes::Yes, &[U]),
        ("UPDATE t SET a = s.b FROM s", Writes::Yes, &[U]),
        (
            "UPDATE t SET a = s.b FROM s WHERE t.a = s.b",
            Writes::Yes,
            &[],
        ),
        ("UPDATE OR IGNORE t SET a = 1", Writes::Yes, &[U]),
        ("EXPLAIN DELETE FROM t", Writes::Yes, &[D]),
        (
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM u; END",
            Writes::Yes,
            &[],
        ),
    ];
    let fx = sqlite_fixture(
        "CREATE TABLE t(a INTEGER UNIQUE); CREATE TABLE s(b INTEGER); CREATE TABLE u(c INTEGER)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    for (sql, writes, unguarded) in cases {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let c = pending.classification();
        assert_eq!(&c.writes, writes, "{sql}");
        assert_eq!(c.unguarded.as_slice(), *unguarded, "{sql}");
        pending.skip();
    }
}

#[tokio::test]
async fn classification_never_blocks_execution() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1),(2)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run(&mut s, "DELETE FROM t", Limits::default()).await;
    let Ok(ran) = &r[0] else {
        panic!("an unguarded DELETE still runs when executed")
    };
    assert_eq!(ran.outcome.rows_affected, Some(2));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test]
async fn transaction_control_is_flagged_on_the_pending_statement() {
    let fx = sqlite_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut read_only = SessionOptions::default();
    read_only.force_read_only = true;
    for opts in [SessionOptions::default(), read_only] {
        let mut s = fx.session(opts).await;
        for (sql, tc) in [
            ("BEGIN", true),
            ("SAVEPOINT a", true),
            ("COMMIT", true),
            ("INSERT INTO t VALUES (1)", false),
            ("SELECT 1", false),
        ] {
            let mut script = s.script(sql);
            let pending = script.next().await.unwrap().unwrap();
            assert_eq!(pending.classification().transaction_control, tc, "{sql}");
            pending.skip();
        }
    }
}

#[tokio::test]
async fn every_sqlite_drop_form_is_classified_on_the_pending_statement() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a); CREATE INDEX i ON t(a); CREATE VIEW v AS SELECT a FROM t; \
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    for sql in [
        "DROP TABLE t",
        "DROP TABLE IF EXISTS main.t",
        "drop index i",
        "DROP INDEX IF EXISTS i",
        "DROP VIEW v",
        "DROP TRIGGER tr",
        "-- c\nDROP TRIGGER IF EXISTS tr",
    ] {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let c = pending.classification();
        assert_eq!(c.writes, Writes::Yes, "{sql}");
        assert_eq!(c.unguarded.as_slice(), [Unguarded::Drop], "{sql}");
        pending.skip();
    }
}

#[test]
fn every_unguarded_kind_has_one_label_for_every_shell() {
    assert_eq!(
        Unguarded::UpdateWithoutWhere.label(),
        "UPDATE without WHERE"
    );
    assert_eq!(
        Unguarded::DeleteWithoutWhere.label(),
        "DELETE without WHERE"
    );
    assert_eq!(Unguarded::Drop.label(), "DROP");
    assert_eq!(Unguarded::Truncate.label(), "TRUNCATE");
}

/// Each statement's unguarded kinds, read before it runs, and the rows it then changed.
async fn warned_then_ran(sql: &str) -> (Vec<Unguarded>, Option<u64>) {
    let fx = sqlite_fixture("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let warned = {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let c = pending.classification().clone();
        assert_eq!(c.writes, Writes::Yes, "{sql:?}");
        pending.skip();
        c.unguarded
    };
    let ran = run(&mut s, sql, Limits::default()).await.remove(0);
    let ran = ran.unwrap_or_else(|e| panic!("SQLite runs {sql:?}: {e}"));
    (warned, ran.outcome.rows_affected)
}

#[tokio::test]
async fn a_leading_byte_order_mark_hides_neither_the_warning_nor_the_row_count() {
    use Unguarded::{DeleteWithoutWhere as D, Drop, UpdateWithoutWhere as U};
    let cases: &[(&str, &[Unguarded], Option<u64>)] = &[
        ("\u{feff}DELETE FROM t", &[D], Some(2)),
        ("\u{feff}\u{feff}DELETE FROM t", &[D], Some(2)),
        ("/* c */\u{feff}DELETE FROM t", &[D], Some(2)),
        ("; \u{feff}DELETE FROM t", &[D], Some(2)),
        ("\u{feff}-- c\n \x0bUPDATE t SET a = 9", &[U], Some(2)),
        ("\u{feff}DROP TABLE t", &[Drop], None),
        ("\u{feff}DELETE FROM t WHERE a = 1", &[], Some(1)),
        ("\u{feff}DELETE FROM t WHERE a = 9", &[], Some(0)),
    ];
    for (sql, unguarded, rows) in cases {
        assert_eq!(
            warned_then_ran(sql).await,
            (unguarded.to_vec(), *rows),
            "{sql:?}"
        );
    }
}

#[tokio::test]
async fn a_statement_behind_a_byte_order_mark_keeps_its_text_and_its_transaction_control() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    for sql in ["\u{feff}BEGIN", "\u{feff}COMMIT"] {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        assert!(pending.classification().transaction_control, "{sql:?}");
        assert_eq!(pending.sql(), sql, "the text itself keeps its mark");
        pending.skip();
    }
}

/// The parser takes none of these spellings, and SQLite runs them all.
#[tokio::test]
async fn whitespace_only_sqlite_takes_does_not_hide_an_unguarded_write() {
    use Unguarded::{DeleteWithoutWhere as D, Drop, UpdateWithoutWhere as U};
    let cases: &[(&str, &[Unguarded], Option<u64>)] = &[
        ("DELETE \x0bFROM t", &[D], Some(2)),
        ("DELETE FROM t\n\x0b\x0b;", &[D], Some(2)),
        ("DELETE \u{feff}FROM t", &[D], Some(2)),
        ("DELETE \u{feff}\u{feff}FROM t", &[D], Some(2)),
        ("DELETE/**/\u{feff}FROM t", &[D], Some(2)),
        ("DELETE FROM \"t\"\u{feff}", &[D], Some(2)),
        ("DELETE FROM t /* open", &[D], Some(2)),
        ("DELETE FROM t /*/", &[D], Some(2)),
        ("\u{feff}DELETE \x0bFROM\n\u{feff}t /* open", &[D], Some(2)),
        ("WITH x AS (SELECT 1) \u{feff}DELETE FROM t", &[D], Some(2)),
        ("EXPLAIN \x0bDELETE FROM t", &[D], None),
        ("UPDATE t \u{feff}SET a = 9", &[U], Some(2)),
        ("UPDATE t SET a = 9 /* open", &[U], Some(2)),
        ("DROP \x0bTABLE t", &[Drop], None),
        ("DROP TABLE t /* open", &[Drop], None),
    ];
    for (sql, unguarded, rows) in cases {
        assert_eq!(
            warned_then_ran(sql).await,
            (unguarded.to_vec(), *rows),
            "{sql:?}"
        );
    }
}

#[tokio::test]
async fn odd_whitespace_warns_of_nothing_when_there_is_a_where_or_it_is_quoted() {
    for (sql, rows) in [
        ("DELETE \x0bFROM t WHERE a = 1", 1),
        ("DELETE \u{feff}FROM t \u{feff}WHERE a = 1 /* open", 1),
        ("DELETE FROM t WHERE a = '\x0b\u{feff}/*'", 0),
        ("DELETE FROM t /* \x0b\u{feff} */ WHERE a = 1", 1),
        ("UPDATE t SET a = 9 -- /* \x0b\n WHERE a = 1", 1),
    ] {
        assert_eq!(
            warned_then_ran(sql).await,
            (Vec::new(), Some(rows)),
            "{sql:?}"
        );
    }
}

/// Enough rows under an index for `pragma_optimize(-2)` to write statistics.
const ANALYZABLE: &str = "CREATE TABLE t(a INTEGER, email TEXT); CREATE INDEX i ON t(a);
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 500)
    INSERT INTO t SELECT x, 'e' || x FROM r;
    CREATE VIEW v AS SELECT * FROM pragma_optimize(-2);";

/// What the last statement of `sql` is classified as; the ones before it run.
async fn last_writes(s: &mut Session, sql: &str) -> Writes {
    let mut script = s.script(sql);
    let mut writes = None;
    while let Some(next) = script.next().await {
        let mut pending = next.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
        writes = Some(pending.classification().writes);
        if pending.is_last().await {
            pending.skip();
        } else {
            collect(pending, Limits::default()).await.unwrap();
        }
    }
    writes.unwrap()
}

/// SQLite calls these read-only, since the function runs its ANALYZE behind the statement.
#[tokio::test]
async fn a_query_that_calls_pragma_optimize_may_write() {
    let fx = sqlite_fixture(ANALYZABLE, "");
    let mut s = fx.session(SessionOptions::default()).await;
    for sql in [
        "SELECT * FROM pragma_optimize(-2)",
        "SELECT * FROM pragma_optimize",
        "SELECT * FROM \"Pragma_Optimize\"(-2)",
        "SELECT * FROM [PRAGMA_OPTIMIZE](-2) AS o",
        "SELECT count(*) FROM pragma_optimize(-2)",
        "SELECT 1 FROM t, main.pragma_optimize(-2)",
        "WITH c AS (SELECT * FROM pragma_optimize(-2)) SELECT * FROM c",
        "SELECT (SELECT count(*) FROM pragma_optimize(-2))",
        "SELECT 1 WHERE EXISTS (SELECT 1 FROM pragma_optimize(-2))",
        "\u{feff}/* c */ SELECT * FROM pragma_optimize(-2)",
        "PRAGMA optimize(-2)",
        "PRAGMA optimize",
        "PRAGMA main.Optimize = -2",
        "CREATE TEMP VIEW w AS SELECT * FROM pragma_optimize(-2); SELECT * FROM w",
        "SELECT 'pragma'; SELECT * FROM v",
    ] {
        assert_eq!(last_writes(&mut s, sql).await, Writes::Yes, "{sql:?}");
    }
    for sql in [
        "SELECT 'pragma_optimize'",
        "SELECT 1 -- pragma_optimize(-2)",
        "EXPLAIN SELECT * FROM pragma_optimize(-2)",
        "EXPLAIN QUERY PLAN SELECT * FROM pragma_optimize(-2)",
        "EXPLAIN PRAGMA optimize(-2)",
        "SELECT name FROM pragma_table_info('t')",
        "SELECT 1 AS pragma_optimize",
        "PRAGMA cache_size = 7",
    ] {
        assert_eq!(last_writes(&mut s, sql).await, Writes::No, "{sql:?}");
    }
    let stats = "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'sqlite_stat%'";
    assert_eq!(fx.count(stats), 0, "nothing was run yet");
}

/// One statement's answer must not colour the next, in either direction.
#[tokio::test]
async fn only_the_statement_that_calls_pragma_optimize_counts_as_a_write() {
    let fx = sqlite_fixture(ANALYZABLE, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let mut script = s.script("SELECT 1; SELECT * FROM pragma_optimize(-2); SELECT 2");
    let mut seen = Vec::new();
    while let Some(next) = script.next().await {
        let mut pending = next.unwrap();
        seen.push(pending.classification().writes);
        // Looking ahead compiles the statement after this one.
        pending.is_last().await;
        pending.skip();
    }
    assert_eq!(seen, [Writes::No, Writes::Yes, Writes::No]);
}

/// Hidden columns keep the guard on, so a view of the file is seen through as well.
#[tokio::test]
async fn a_view_over_pragma_optimize_may_write_beside_hidden_columns() {
    let fx = sqlite_fixture(
        ANALYZABLE,
        "[connections.lite.ai]\nhidden = [\"t.email\"]\n",
    );
    let mut o = SessionOptions::default();
    o.ai = Some(AiLogin::new(None));
    let mut s = fx.session(o).await;
    assert_eq!(last_writes(&mut s, "SELECT * FROM v").await, Writes::Yes);
    assert_eq!(last_writes(&mut s, "SELECT a FROM t").await, Writes::No);
}
