//! Column filters on browsed tables, run on real databases: they find the rows a reader of the
//! grid would pick.
use crate::support::paging::{Typed, typed_rows};
use crate::support::{Cell, pg_fixture, sqlite_fixture};
use dbento_core::{
    Browse, ColumnFilter, EditTarget, Session, SessionOptions, Sort, browse_count_sql, browse_sql,
};

/// The ids, comma separated and in order, of the rows that pass `text` on `column`.
async fn ids(s: &mut Session, t: &EditTarget, column: &str, text: &str) -> String {
    let browse = Browse::new(None, Some(Sort::new("id", false)))
        .with_columns(vec![ColumnFilter::new(column, text)]);
    let rows = typed_rows(s, &browse_sql(t, &browse).unwrap(), None).await;
    let count = typed_rows(s, &browse_count_sql(t, &browse).unwrap(), None).await;
    assert_eq!(
        count[0][0].cell,
        Cell::Text(rows.len().to_string()),
        "the count of {column} {text}"
    );
    let id = |row: &Vec<Typed>| {
        let Cell::Text(id) = &row[0].cell else {
            panic!("{column} {text}: the id is {:?}", row[0].cell);
        };
        id.clone()
    };
    rows.iter().map(id).collect::<Vec<_>>().join(",")
}

#[tokio::test]
async fn postgres_null_tests_take_a_composite_as_a_value() {
    let fx = pg_fixture("").await;
    let setup = "CREATE TYPE pair AS (a int, b int); CREATE DOMAIN duo AS pair; \
        CREATE TABLE t(id int PRIMARY KEY, c pair, d duo, j json, p point, l int[]); \
        INSERT INTO t VALUES (1, ROW(NULL, NULL), ROW(NULL, NULL), 'null', '(1,2)', '{NULL}'), \
          (2, ROW(1, NULL), ROW(1, NULL), '1', '(0,0)', '{}'), (3, NULL, NULL, NULL, NULL, NULL);";
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("public", "t").await;
    for column in ["c", "d", "j", "p", "l"] {
        assert_eq!(ids(&mut s, &t, column, "null").await, "3", "{column}");
        assert_eq!(ids(&mut s, &t, column, "!null").await, "1,2", "{column}");
    }
}

#[tokio::test]
async fn sqlite_times_order_alike_after_a_space_and_a_t() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, d DATETIME); INSERT INTO t VALUES \
        (1, '2026-12-28 09:00'), (2, '2026-12-28T09:00'), (3, '2026-12-28 23:00'), \
        (4, '2026-12-28T23:00'), (5, '2026-12-27'), (6, NULL), (7, 2461402.5);";
    let fx = sqlite_fixture(setup, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("t").await;
    for between in ["T", " "] {
        let noon = format!("2026-12-28{between}12:00");
        assert_eq!(
            ids(&mut s, &t, "d", &format!(">{noon}")).await,
            "3,4",
            "{noon}"
        );
        assert_eq!(
            ids(&mut s, &t, "d", &format!("<{noon}")).await,
            "1,2,5,7",
            "{noon}"
        );
    }
    let since = ids(&mut s, &t, "d", ">=2026-12-28").await;
    assert_eq!(since, "1,2,3,4", "a day alone");
}

#[tokio::test]
async fn sqlite_finds_a_number_stored_as_text_the_way_it_was_typed() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, c); INSERT INTO t VALUES \
        (1, '+4512345678'), (2, 4512345678), (3, '4512345678'), (4, '5.'), (5, 5);";
    let fx = sqlite_fixture(setup, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("t").await;
    for (text, want) in [
        ("=+4512345678", "1,2,3"),
        ("!=+4512345678", "4,5"),
        ("=4512345678", "2,3"),
        ("=5.", "4,5"),
    ] {
        assert_eq!(ids(&mut s, &t, "c", text).await, want, "{text}");
    }
}
