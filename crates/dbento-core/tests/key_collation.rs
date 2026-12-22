//! A key column whose collation is looser than its primary key: two keys the column calls equal
//! are still two rows, so paging shows both.
use crate::support::paging::{assert_pages_match, typed_rows};
use crate::support::{Cell, Fixture, pairs, rejected, row_key, run, sqlite_fixture, val};
use dbento_core::{
    Browse, Change, ChangeOutcome, EditTarget, Limits, RelationRef, Session, SessionOptions, Sort,
    SortValue, browse_sql,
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

/// The EXPLAIN QUERY PLAN detail lines of `sql`, read through a separate connection.
fn plan(fx: &Fixture, sql: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map([], |r| r.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

// A COLLATE on the column side of a row value keeps SQLite from searching the index with it.
#[tokio::test]
async fn a_composite_flagged_continuation_searches_the_key_index() {
    let fx = sqlite_fixture(
        "CREATE TABLE nc(a TEXT COLLATE NOCASE, b INTEGER, v INTEGER, \
           PRIMARY KEY (a COLLATE BINARY, b)); \
         WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 20000) \
           INSERT INTO nc SELECT (CASE WHEN i % 2 = 0 THEN 'A' ELSE 'a' END) \
             || printf('%03d', i / 100), CASE WHEN i % 7 = 0 THEN NULL ELSE i END, i FROM r;",
        "",
    );
    let t = fx.target("nc").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let rows = typed_rows(
        &mut s,
        &browse_sql(&t, &Browse::default()).unwrap(),
        Some(10_001),
    )
    .await;
    let after = crate::support::paging::cursor(&t, rows.last().unwrap(), None).unwrap();
    let sql = browse_sql(&t, &Browse::default().with_after(after)).unwrap();
    for analyzed in [false, true] {
        if analyzed {
            rusqlite::Connection::open(fx.db_path())
                .unwrap()
                .execute_batch("ANALYZE")
                .unwrap();
        }
        let lines = plan(&fx, &sql);
        assert_eq!(lines.len(), 1, "analyzed {analyzed}: {lines:?}");
        assert!(
            lines[0].starts_with("SEARCH main.nc USING INDEX"),
            "analyzed {analyzed}: {lines:?}"
        );
    }
}

#[tokio::test]
async fn numbers_in_a_flagged_composite_key_are_paged() {
    let fx = sqlite_fixture(
        "CREATE TABLE n(a COLLATE NOCASE, b INTEGER, v INTEGER, PRIMARY KEY (a COLLATE BINARY, b)); \
         INSERT INTO n VALUES (-5, 1, 1), (-5, -2, 1), ('A', 1, 1), ('a', 1, 2), (-0.5, 3, 1), \
           (X'41', 1, 1), (7, 4, 1), ('b', -9, 2), (-12, 0, 0);",
        "",
    );
    page_every_way(&fx, "n", &["a", "b", "v"]).await;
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
            "SELECT *\nFROM main.t\nORDER BY k ASC, rowid ASC",
            "{column:?} {key:?}"
        );
    }
}

const LEFT: &str = "SELECT group_concat(k || v, ' ' ORDER BY k COLLATE BINARY) FROM t";

/// An update of `v` to 9 and a delete, each of the row keyed 'a' and loaded with v = 1.
fn edits(guarded: bool) -> [Change; 2] {
    let expected = || {
        if guarded {
            vec![("v".to_owned(), SortValue::Number("1".to_owned()))]
        } else {
            vec![]
        }
    };
    let key = || row_key(&[("k", val("a"))]);
    [
        Change::Update {
            key: key(),
            set: pairs(&[("v", val("9"))]),
            expected: expected(),
        },
        Change::Delete {
            key: key(),
            expected: expected(),
        },
    ]
}

fn two_cases(ty: &str, rows: &str) -> Fixture {
    sqlite_fixture(
        &format!(
            "CREATE TABLE t(k {ty} COLLATE NOCASE, v INTEGER, PRIMARY KEY (k COLLATE BINARY)); \
             INSERT INTO t VALUES {rows};"
        ),
        "",
    )
}

#[tokio::test]
async fn an_edit_reaches_only_the_row_with_that_exact_key() {
    for ty in ["TEXT", ""] {
        for guarded in [false, true] {
            for (change, left) in edits(guarded).into_iter().zip(["A1 a9", "A1"]) {
                let fx = two_cases(ty, "('a', 1), ('A', 1)");
                let t = fx.target("t").await;
                let applied = fx.apply_changes(&t, vec![change]).await.unwrap();
                applied.commit().await.unwrap();
                assert_eq!(fx.text(LEFT), left, "{ty:?} guarded {guarded}");
            }
        }
    }
}

#[tokio::test]
async fn an_edit_of_a_deleted_row_never_lands_on_its_other_case() {
    for ty in ["TEXT", ""] {
        for guarded in [false, true] {
            for change in edits(guarded) {
                let fx = two_cases(ty, "('A', 1)");
                let t = fx.target("t").await;
                let got = rejected(fx.apply_changes(&t, vec![change]).await);
                assert_eq!(got, [ChangeOutcome::Conflict], "{ty:?} guarded {guarded}");
                assert_eq!(fx.text(LEFT), "A1");
            }
        }
    }
}
