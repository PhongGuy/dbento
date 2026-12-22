//! A SQLite primary key that may hold NULL: paging never silently drops a NULL-key row. A
//! page either reads every row, or ends on a NULL key and is refused so the grid skips instead.
use crate::support::paging::{paged, typed_rows};
use crate::support::{Fixture, sqlite_fixture};
use dbento_core::{Browse, BrowseError, SessionOptions, Sort, browse_sql};

/// Rowid tables whose keys admit NULL, with NULL runs inside ties of `v` and of the leading key.
fn fixture() -> Fixture {
    sqlite_fixture(
        "CREATE TABLE t(k TEXT PRIMARY KEY, v INTEGER); \
         INSERT INTO t VALUES ('a', 1), ('b', 1), (NULL, 1), (NULL, 1), ('c', 2), ('d', 0), \
           (NULL, 2), ('e', 0); \
         CREATE TABLE c(a INT, b TEXT, v INTEGER, PRIMARY KEY (a, b)); \
         INSERT INTO c VALUES (1, 'x', 1), (1, NULL, 1), (1, NULL, 1), (2, 'y', 1), (2, NULL, 1), \
           (2, 'z', 2), (3, NULL, 2), (3, 'w', 0), (NULL, 'q', 1), (NULL, NULL, 1); \
         CREATE TABLE d(k INTEGER PRIMARY KEY DESC, v INTEGER); \
         INSERT INTO d VALUES (1, 1), (2, 1), (NULL, 1), (NULL, 1), (3, 2), (4, 0), (NULL, 0);",
        "",
    )
}

/// Pages `table` unsorted and sorted on each of `columns` both ways, at every page size: each
/// run reads exactly the full result or is refused, and at least one size reads it in full.
async fn never_drops_a_row(fx: &Fixture, table: &str, columns: &[&str]) {
    let t = fx.target(table).await;
    let mut s = fx.session(SessionOptions::default()).await;
    let mut browses = vec![Browse::default()];
    for column in columns {
        for descending in [false, true] {
            browses.push(Browse::new(None, Some(Sort::new(*column, descending))));
        }
    }
    for browse in &browses {
        let full = typed_rows(&mut s, &browse_sql(&t, browse).unwrap(), None).await;
        let mut whole = 0;
        for cap in 1..=full.len() as u64 {
            match paged(&mut s, &t, browse, cap).await {
                Ok(p) => {
                    assert_eq!(p.rows, full, "{table} {browse:?} by {cap}");
                    whole += 1;
                }
                Err(e) => assert_eq!(e, BrowseError::Keyset, "{table} {browse:?} by {cap}"),
            }
        }
        assert!(whole > 0, "{table} {browse:?}: no page size read every row");
    }
}

#[tokio::test]
async fn a_nullable_single_key_drops_no_row() {
    never_drops_a_row(&fixture(), "t", &["v", "k"]).await;
}

#[tokio::test]
async fn a_composite_key_with_null_parts_drops_no_row() {
    never_drops_a_row(&fixture(), "c", &["v", "a"]).await;
}

#[tokio::test]
async fn an_integer_primary_key_desc_holding_null_drops_no_row() {
    never_drops_a_row(&fixture(), "d", &["v", "k"]).await;
}

#[tokio::test]
async fn keys_that_cannot_be_null_order_without_nulls_first() {
    let fx = sqlite_fixture(
        "CREATE TABLE alias(id INTEGER PRIMARY KEY, v INTEGER); \
         CREATE TABLE wr(k TEXT PRIMARY KEY, v INTEGER) WITHOUT ROWID; \
         CREATE TABLE st(k TEXT PRIMARY KEY, v INTEGER) STRICT; \
         CREATE TABLE nn(k TEXT NOT NULL PRIMARY KEY, v INTEGER); \
         CREATE TABLE plain(a, v);",
        "",
    );
    let sorted = Browse::new(None, Some(Sort::new("v", true)));
    for table in ["alias", "wr", "st", "nn", "plain"] {
        let sql = browse_sql(&fx.target(table).await, &sorted).unwrap();
        assert!(sql.contains(" DESC"), "{table}: {sql}");
        assert!(!sql.contains("NULLS"), "{table}: {sql}");
    }
}

#[tokio::test]
async fn a_without_rowid_key_keeps_its_browse_text() {
    let fx = sqlite_fixture(
        "CREATE TABLE wr(a INT, b TEXT, v INTEGER, PRIMARY KEY (a, b)) WITHOUT ROWID;",
        "",
    );
    let t = fx.target("wr").await;
    assert_eq!(
        browse_sql(&t, &Browse::default()).unwrap(),
        "SELECT *\nFROM main.wr\nORDER BY a ASC, b ASC"
    );
    assert_eq!(
        browse_sql(&t, &Browse::new(None, Some(Sort::new("a", true)))).unwrap(),
        "SELECT *\nFROM main.wr\nORDER BY a DESC, b DESC"
    );
}
