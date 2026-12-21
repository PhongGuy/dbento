//! Foreign keys in both directions on SQLite, and the filter a reference link browses with.
use crate::support::{Cell, Fixture, sqlite_fixture};
use dbento_core::{
    Browse, Engine, FkDirection, ForeignKey, RelationRef, SessionOptions, SortValue, browse_sql,
    key_filter,
};

const SETUP: &str = "
CREATE TABLE artist(id INTEGER PRIMARY KEY, name TEXT);
CREATE TABLE \"Album\"(\"AlbumId\" INTEGER PRIMARY KEY, title TEXT,
  artist_id INTEGER REFERENCES ARTIST(id));
CREATE TABLE pair(a INTEGER, b TEXT, PRIMARY KEY (a, b));
CREATE TABLE child(id INTEGER PRIMARY KEY, pb TEXT, pa INTEGER,
  parent_id INTEGER REFERENCES child, FOREIGN KEY (pa, pb) REFERENCES pair(a, b));
CREATE TABLE implicit(id INTEGER PRIMARY KEY, art INTEGER REFERENCES artist);
CREATE TABLE dangling(x REFERENCES gone, y REFERENCES gone(id));
CREATE TABLE lonely(x);
INSERT INTO artist VALUES (1, 'a'), (2, 'b');
INSERT INTO \"Album\" VALUES (10, 'x', 1), (11, 'y', 1), (12, 'z', 2);
";

fn rel(name: &str) -> RelationRef {
    RelationRef::new("main", name)
}
fn cols(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}
fn fk(table: &str, c: &[&str], referenced: &str, rc: &[&str], d: FkDirection) -> ForeignKey {
    ForeignKey::new(None, rel(table), cols(c), rel(referenced), cols(rc), d)
}
async fn keys(fx: &Fixture, name: &str) -> Vec<ForeignKey> {
    let mut s = fx.session(SessionOptions::default()).await;
    let k = s.foreign_keys(&rel(name)).await.unwrap();
    s.close().await.unwrap();
    k
}

#[tokio::test]
async fn outgoing_keys_resolve_the_referenced_table_and_its_primary_key() {
    let fx = sqlite_fixture(SETUP, "");
    let album = keys(&fx, "Album").await;
    assert_eq!(
        album,
        vec![fk(
            "Album",
            &["artist_id"],
            "artist",
            &["id"],
            FkDirection::Outgoing
        )]
    );
    assert_eq!(album[0].other(), &rel("artist"));
    assert_eq!(album[0].name(), None);
    assert_eq!(
        keys(&fx, "implicit").await,
        vec![fk(
            "implicit",
            &["art"],
            "artist",
            &["id"],
            FkDirection::Outgoing
        )]
    );
}

#[tokio::test]
async fn incoming_keys_are_found_across_the_schema() {
    let fx = sqlite_fixture(SETUP, "");
    let artist = keys(&fx, "artist").await;
    assert_eq!(
        artist,
        vec![
            fk(
                "Album",
                &["artist_id"],
                "artist",
                &["id"],
                FkDirection::Incoming
            ),
            fk(
                "implicit",
                &["art"],
                "artist",
                &["id"],
                FkDirection::Incoming
            ),
        ]
    );
    assert_eq!(artist[0].other(), &rel("Album"));
}

#[tokio::test]
async fn composite_and_self_references_keep_key_order_and_list_both_ways() {
    let fx = sqlite_fixture(SETUP, "");
    assert_eq!(
        keys(&fx, "child").await,
        vec![
            fk(
                "child",
                &["parent_id"],
                "child",
                &["id"],
                FkDirection::Outgoing
            ),
            fk(
                "child",
                &["pa", "pb"],
                "pair",
                &["a", "b"],
                FkDirection::Outgoing
            ),
            fk(
                "child",
                &["parent_id"],
                "child",
                &["id"],
                FkDirection::Incoming
            ),
        ]
    );
    assert_eq!(
        keys(&fx, "pair").await,
        vec![fk(
            "child",
            &["pa", "pb"],
            "pair",
            &["a", "b"],
            FkDirection::Incoming
        )]
    );
}

#[tokio::test]
async fn a_missing_target_keeps_its_written_name_or_is_dropped_without_columns() {
    let fx = sqlite_fixture(SETUP, "");
    assert_eq!(
        keys(&fx, "dangling").await,
        vec![fk(
            "dangling",
            &["y"],
            "gone",
            &["id"],
            FkDirection::Outgoing
        )]
    );
}

#[tokio::test]
async fn no_keys_for_a_plain_table_or_an_unknown_relation() {
    let fx = sqlite_fixture(SETUP, "");
    assert!(keys(&fx, "lonely").await.is_empty());
    assert!(keys(&fx, "missing").await.is_empty());
    let mut s = fx.session(SessionOptions::default()).await;
    let none = s
        .foreign_keys(&RelationRef::new("nosuch", "artist"))
        .await
        .unwrap();
    assert!(none.is_empty());
    s.close().await.unwrap();
}

#[test]
fn key_filter_quotes_columns_and_writes_untyped_literals() {
    let t = |s: &str| SortValue::Text(s.into());
    let sqlite = vec![
        ("AlbumId".to_owned(), t("it's")),
        ("b".to_owned(), SortValue::Bytes(vec![1, 0xab])),
    ];
    assert_eq!(
        key_filter(Engine::Sqlite, &sqlite).as_deref(),
        Some("AlbumId = 'it''s' AND b = X'01ab'")
    );
    let pg = vec![
        ("AlbumId".to_owned(), t("a\\b")),
        ("n".to_owned(), SortValue::Bytes(vec![1])),
    ];
    assert_eq!(
        key_filter(Engine::Postgres, &pg).as_deref(),
        Some("\"AlbumId\" = E'a\\\\b' AND n = E'\\\\x01'")
    );
    let my = vec![
        ("AlbumId".to_owned(), t("a\\b")),
        ("b".to_owned(), SortValue::Bytes(vec![1, 0xab])),
    ];
    assert_eq!(
        key_filter(Engine::Mysql, &my).as_deref(),
        Some("`AlbumId` = CONVERT(X'615c62' USING utf8mb4) AND `b` = X'01ab'")
    );
    assert_eq!(
        key_filter(Engine::Postgres, &[("id".to_owned(), t("5"))]).as_deref(),
        Some("id = '5'")
    );
    assert_eq!(key_filter(Engine::Sqlite, &[]), None);
    assert_eq!(
        key_filter(Engine::Sqlite, &[("id".to_owned(), SortValue::Null)]),
        None
    );
}

#[tokio::test]
async fn a_key_filter_browses_the_matching_rows() {
    let fx = sqlite_fixture(SETUP, "");
    let target = fx.target("Album").await;
    // A typed column converts a quoted text as it converted the stored value, so both match.
    for value in [SortValue::Number("1".into()), SortValue::Text("1".into())] {
        let filter = key_filter(Engine::Sqlite, &[("artist_id".to_owned(), value.clone())]);
        let sql = browse_sql(&target, &Browse::new(filter, None)).unwrap();
        assert_eq!(fx.rows(&sql).await.len(), 2, "{value:?}");
    }
}

// Parents whose key keeps the class it was stored in: no affinity, BLOB, and STRICT ANY.
const CLASSED: &str = "
CREATE TABLE p_none(id PRIMARY KEY, tag TEXT);
CREATE TABLE p_blob(id BLOB PRIMARY KEY, tag TEXT);
CREATE TABLE p_any(id ANY PRIMARY KEY, tag TEXT) STRICT;
INSERT INTO p_none VALUES (5, 'num'), ('5', 'text'), (0.1, 'real');
INSERT INTO p_blob VALUES (5, 'num'), ('5', 'text');
INSERT INTO p_any VALUES (5, 'num'), ('5', 'text');
";

/// The `tag` of every row a browse of `table` filtered on `id = value` reads.
async fn tags(fx: &Fixture, table: &str, value: SortValue) -> Vec<String> {
    let target = fx.target(table).await;
    let filter = key_filter(Engine::Sqlite, &[("id".to_owned(), value)]);
    assert!(filter.is_some(), "{table}: a filter");
    let sql = browse_sql(&target, &Browse::new(filter, None)).unwrap();
    let tag = |row: Vec<Cell>| match row.last() {
        Some(Cell::Text(t)) => t.clone(),
        other => panic!("{table}: a tag, got {other:?}"),
    };
    fx.rows(&sql).await.into_iter().map(tag).collect()
}

#[tokio::test]
async fn a_number_finds_its_untyped_parent_and_a_text_only_its_text() {
    let fx = sqlite_fixture(CLASSED, "");
    for table in ["p_none", "p_blob", "p_any"] {
        let number = tags(&fx, table, SortValue::Number("5".into())).await;
        assert_eq!(number, ["num"], "{table}: a stored 5");
        let text = tags(&fx, table, SortValue::Text("5".into())).await;
        assert_eq!(text, ["text"], "{table}: a stored '5'");
    }
    let real = tags(&fx, "p_none", SortValue::Number("0.1".into())).await;
    assert_eq!(real, ["real"]);
}

#[test]
fn a_sqlite_key_filter_writes_numbers_bare_and_refuses_what_it_cannot_write() {
    let one = |v: SortValue| key_filter(Engine::Sqlite, &[("id".to_owned(), v)]);
    assert_eq!(
        one(SortValue::Number("5".into())).as_deref(),
        Some("id = 5")
    );
    assert_eq!(
        one(SortValue::Number("-1.5e-7".into())).as_deref(),
        Some("id = -1.5e-7")
    );
    assert_eq!(
        one(SortValue::Text("5".into())).as_deref(),
        Some("id = '5'")
    );
    assert_eq!(one(SortValue::Number("inf".into())), None);
    assert_eq!(one(SortValue::Number("1 OR 1".into())), None);
    assert_eq!(one(SortValue::Number("9".repeat(8193))), None);
    assert_eq!(one(SortValue::Text("a\0b".into())), None);
}

#[test]
fn other_engines_write_a_number_exactly_as_its_text() {
    for engine in [Engine::Postgres, Engine::Mysql, Engine::Mssql] {
        for digits in ["5", "0.1", "inf", "it's"] {
            let with = |v: SortValue| key_filter(engine, &[("id".to_owned(), v)]);
            let number = with(SortValue::Number(digits.into()));
            assert!(number.is_some(), "{engine:?} {digits}");
            assert_eq!(number, with(SortValue::Text(digits.into())), "{engine:?}");
        }
    }
}
