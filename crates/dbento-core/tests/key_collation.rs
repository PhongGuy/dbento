//! A key column whose collation is looser than its primary key: two keys the column calls equal
//! are still two rows, so paging shows both.
use crate::support::paging::{assert_pages_match, typed_rows};
use crate::support::{Cell, Fixture, run, sqlite_fixture};
use dbento_core::{
    Browse, EditTarget, Limits, RelationRef, Session, SessionOptions, Sort, browse_sql,
};

/// Keys NOCASE or RTRIM would merge, in an order neither key nor rowid gives.
const KEYS: &str = "('b', 1), ('a ', 1), ('A', 1), ('B', 2), ('a', 1), ('A ', 2), ('c', 2)";

/// `(k <column>, v, PRIMARY KEY (k <key>))`, holding the keys the primary key accepts.
fn keyed(column: &str, key: &str, options: &str) -> Fixture {
    sqlite_fixture(
        &format!(
            "CREATE TABLE t(k TEXT {column}, v INTEGER, PRIMARY KEY (k {key})) {options}; \
             INSERT OR IGNORE INTO t VALUES {KEYS};"
        ),
        "",
    )
}

/// Pages `table` of `main` as [`page_target`] does, in a session of its own.
async fn page_every_way(fx: &Fixture, table: &str, columns: &[&str]) {
    let t = fx.target(table).await;
    let mut s = fx.session(SessionOptions::default()).await;
    page_target(&mut s, &t, columns).await;
}

/// Pages `t` by one and by two rows, unsorted and sorted on each of `columns` both ways.
async fn page_target(s: &mut Session, t: &EditTarget, columns: &[&str]) {
    let mut browses = vec![Browse::default()];
    for column in columns {
        for descending in [false, true] {
            browses.push(Browse::new(None, Some(Sort::new(*column, descending))));
        }
    }
    for browse in &browses {
        for cap in [1, 2] {
            assert_pages_match(s, t, browse, cap).await;
        }
    }
}

#[tokio::test]
async fn keys_the_column_calls_equal_are_all_paged() {
    for (column, key) in [
        ("COLLATE NOCASE", "COLLATE BINARY"),
        ("COLLATE RTRIM", "COLLATE BINARY"),
        ("COLLATE NOCASE", "COLLATE RTRIM"),
        ("COLLATE RTRIM", "COLLATE NOCASE"),
        ("COLLATE NOCASE", "COLLATE NOCASE"),
        ("", "COLLATE NOCASE"),
        ("COLLATE NOCASE", ""),
    ] {
        for options in ["", "WITHOUT ROWID"] {
            let fx = keyed(column, key, options);
            page_every_way(&fx, "t", &["k", "v"]).await;
        }
    }
}

#[tokio::test]
async fn one_looser_part_of_a_composite_key_is_paged() {
    let fx = sqlite_fixture(
        "CREATE TABLE pair(a TEXT COLLATE NOCASE, b TEXT COLLATE NOCASE, v INTEGER, \
           PRIMARY KEY (b COLLATE BINARY, a)); \
         INSERT INTO pair VALUES ('x', 'a', 1), ('x', 'A', 1), ('y', 'a', 1), ('Y', 'A', 2), ('z', 'b', 2); \
         CREATE TABLE twice(k TEXT COLLATE NOCASE, v INTEGER, PRIMARY KEY (k, k COLLATE BINARY)); \
         INSERT INTO twice VALUES ('a', 1), ('A', 1), ('b', 1), ('B', 2);",
        "",
    );
    page_every_way(&fx, "pair", &["a", "b", "v"]).await;
    page_every_way(&fx, "twice", &["k", "v"]).await;
}

#[tokio::test]
async fn names_that_need_quotes_are_paged() {
    let fx = sqlite_fixture(
        "CREATE TABLE \"My \"\"t\"(\"a key\" TEXT COLLATE NOCASE, v INTEGER, \
           PRIMARY KEY (\"a key\" COLLATE binary)); \
         INSERT INTO \"My \"\"t\" VALUES ('a', 1), ('A', 1), ('b', 1);",
        "",
    );
    page_every_way(&fx, "My \"t", &["a key", "v"]).await;
}

/// `main` holds a table of the same name whose column and key collations are the other way
/// round, so reading either from the wrong schema would leave the key unflagged and lose rows.
#[tokio::test]
async fn a_looser_key_in_an_attached_schema_is_paged() {
    let fx = keyed("", "COLLATE NOCASE", "");
    let aux = fx.dir.path().join("data/aux.db");
    rusqlite::Connection::open(&aux)
        .unwrap()
        .execute_batch(&format!(
            "CREATE TABLE t(k TEXT COLLATE NOCASE, v INTEGER, PRIMARY KEY (k COLLATE BINARY)); \
             INSERT INTO t VALUES {KEYS};"
        ))
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let attach = format!("ATTACH '{}' AS \"aux \"\"schema\"", aux.display());
    for r in run(&mut s, &attach, Limits::default()).await {
        r.unwrap();
    }
    let t = s
        .edit_target(&RelationRef::new("aux \"schema", "t"))
        .await
        .unwrap();
    page_target(&mut s, &t, &["k", "v"]).await;
}

#[tokio::test]
async fn a_key_collation_the_connection_lacks_still_pages() {
    let fx = sqlite_fixture("SELECT 1;", "");
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    c.create_collation("custom", |a: &str, b: &str| a.cmp(b))
        .unwrap();
    c.execute_batch(
        "CREATE TABLE t(k TEXT COLLATE NOCASE, v INTEGER, PRIMARY KEY (k COLLATE custom)); \
         INSERT INTO t VALUES ('a', 1), ('A', 1), ('b', 1); \
         CREATE TABLE own(k TEXT COLLATE custom, v INTEGER, PRIMARY KEY (k COLLATE BINARY)); \
         INSERT INTO own VALUES ('a', 1), ('A', 1), ('b', 1);",
    )
    .unwrap();
    drop(c);
    page_every_way(&fx, "t", &["k", "v"]).await;
    page_every_way(&fx, "own", &["v"]).await;
}

#[tokio::test]
async fn sorting_by_the_key_keeps_the_columns_own_order() {
    let fx = keyed("COLLATE NOCASE", "COLLATE BINARY", "");
    let t = fx.target("t").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = browse_sql(&t, &Browse::new(None, Some(Sort::new("k", false)))).unwrap();
    let keys: Vec<Cell> = typed_rows(&mut s, &sql, None)
        .await
        .into_iter()
        .map(|row| row[0].cell.clone())
        .collect();
    let want = ["A", "a", "A ", "a ", "B", "b", "c"].map(|k| Cell::Text(k.to_owned()));
    assert_eq!(keys, want);
}

#[tokio::test]
async fn a_flagged_continuation_still_searches_the_key_index() {
    let fx = keyed("COLLATE NOCASE", "COLLATE BINARY", "");
    let t = fx.target("t").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let first = typed_rows(
        &mut s,
        &browse_sql(&t, &Browse::default()).unwrap(),
        Some(1),
    )
    .await;
    let after = crate::support::paging::cursor(&t, &first[0], None).unwrap();
    let sql = browse_sql(&t, &Browse::default().with_after(after)).unwrap();
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    let plan: Vec<String> = c
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |r| r.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(plan.len(), 1, "{plan:?}");
    assert!(plan[0].starts_with("SEARCH main.t USING INDEX"), "{plan:?}");
}

#[tokio::test]
async fn a_key_no_looser_than_its_index_keeps_its_sql() {
    for (column, key) in [
        ("COLLATE NOCASE", ""),
        ("COLLATE NOCASE", "COLLATE nocase"),
        ("", "COLLATE NOCASE"),
        ("", ""),
    ] {
        let t = keyed(column, key, "").target("t").await;
        assert_eq!(
            browse_sql(&t, &Browse::default()).unwrap(),
            "SELECT *\nFROM main.t\nORDER BY k ASC",
            "{column:?} {key:?}"
        );
    }
}
