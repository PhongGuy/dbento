//! A derived table names its columns as the result does, and what MySQL's lexer makes of text
//! that the wrap refuses.
use super::*;
use crate::support::column_filter::answer;

/// Asserts that the result of each query keeps its names inside a derived table, where a filter
/// looks for them, and that a wrap by each name finds the one row.
async fn same_names(s: &mut Session, engine: Engine, label: &str, cases: &[&str]) {
    let names =
        |w: &Whole| -> Vec<String> { w.columns.iter().map(|c| c.name().to_owned()).collect() };
    for sql in cases {
        let w = whole(s, sql).await;
        let inside = whole(s, &format!("SELECT * FROM ({sql}) AS q")).await;
        assert_eq!(names(&inside), names(&w), "{label}: {sql}");
        assert_eq!(w.rows.len(), 1, "{label}: {sql}");
        for col in 0..w.columns.len() {
            let text = wrapped_text(engine, sql, &w, col, "!null");
            assert_eq!(typed_rows(s, &text, None).await, w.rows, "{label}: {text}");
        }
    }
}

const LONG: &str =
    "1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1";

#[tokio::test]
async fn postgres_names_a_derived_column_as_the_result_does() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(PG).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let long = format!("SELECT {LONG}");
    let alias = format!("SELECT 1 AS \"{}\"", "x".repeat(80));
    same_names(
        &mut s,
        Engine::Postgres,
        "pg",
        &[
            "SELECT 1",
            "SELECT 'abc', 2 AS b",
            "SELECT true, 1 AS column1",
            "SELECT 1 AS \"true\", 2 AS \"_rowid\"",
            "SELECT 1 AS \" a\", 2 AS \"a \", 3 AS \"a b\"",
            "SELECT 1 AS \"select\", 2 AS \"a\"\"b\", 3 AS A, 4 AS \"A\"",
            "SELECT upper(name), a + b, CASE WHEN ok THEN 1 END FROM t WHERE id = 1",
            "SELECT CAST(id AS text), name COLLATE \"C\" FROM t WHERE id = 1",
            "SELECT * FROM t WHERE id = 1",
            &long,
            &alias,
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_name_a_derived_column_as_the_result_does() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let long = format!("SELECT {LONG}, 2 AS b");
        let alias = format!("SELECT 1 AS `{}`", "x".repeat(200));
        same_names(&mut s, Engine::Mysql, &label, &[
            "SELECT 1",
            "SELECT 'abc', 2 AS b, 1.50",
            "SELECT true, 1 AS column1",
            "SELECT 1 AS `true`, 2 AS `_rowid`",
            "SELECT 1 AS ` a`, 2 AS `b `, 3 AS `a b`",
            "SELECT 1 AS 'a  c', 2 AS 'select', 3 AS `a``b`",
            "SELECT upper(name), a + b, ( a  +  b ), name COLLATE utf8mb4_bin FROM t WHERE id = 1",
            "SELECT CASE WHEN a = 1 THEN 'x' ELSE 'y' END, count(*) OVER (ORDER BY id) FROM t WHERE id = 1",
            "SELECT * FROM t WHERE id = 1 AND u IS NOT NULL",
            "SELECT _rowid FROM big WHERE id = 1",
            "SELECT _rowid, id FROM big WHERE id = 1",
            &long,
            &alias,
        ]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_lock_past_a_vertical_tab_that_is_refused() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        let mut s = fx.session(SessionOptions::default()).await;
        for sql in [
            "SELECT id FROM t FOR\u{b}UPDATE",
            "SELECT id FROM t FOR \u{b} UPDATE",
        ] {
            // The servers take it for a space, so it locks.
            let w = whole(&mut s, sql).await;
            for writes in [w.writes, Writes::No] {
                let got = add_to_query(Engine::Mysql, sql, writes, &w.columns, &[(0, "1")]);
                assert!(
                    matches!(
                        got,
                        Err(AddToQueryError::Unreadable | AddToQueryError::MayWrite)
                    ),
                    "{label}: {got:?}"
                );
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_reads_past_an_exponent_without_digits_that_is_refused() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        for sql in ["SELECT 1.5e-- 3", "SELECT 1.e-- 3"] {
            let got = answer(&mut s, sql).await;
            if label.starts_with("mariadb") {
                assert!(got.is_err(), "{label} {sql}: {got:?}");
            } else {
                // No comment opens here, though every other reading of `-- ` says so.
                assert_eq!(got.as_deref(), Ok("-3"), "{label} {sql}");
            }
            let columns = whole(&mut s, "SELECT 1 AS x").await.columns;
            let got = add_to_query(Engine::Mysql, sql, Writes::No, &columns, &[(0, "1")]);
            assert_eq!(got, Err(AddToQueryError::Unreadable), "{label} {sql}");
        }
    }
}
