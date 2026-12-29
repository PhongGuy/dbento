//! Foreign keys in both directions on SQLite, and the filter a reference link browses with.
use crate::support::{Cell, Fixture, sqlite_fixture};
use dbento_core::{
    Browse, Engine, FkDirection, ForeignKey, ReferencingPart, RelationRef, SessionOptions,
    SortValue, browse_sql, key_filter, referencing_filter,
};
use std::collections::BTreeSet;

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
        Some("`AlbumId` = _utf8mb4 X'615c62' AND `b` = X'01ab'")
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
    assert_eq!(
        one(SortValue::Text("a\0b".into())).as_deref(),
        Some("id = ('a' || char(0) || 'b')")
    );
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

fn refs(column: &str, value: SortValue, parent_type: &str) -> ReferencingPart {
    ReferencingPart::new(column, value, parent_type)
}

#[test]
fn a_sqlite_referencing_filter_applies_the_parent_affinity_to_the_child_column() {
    let one = |v: SortValue, ty: &str| referencing_filter(Engine::Sqlite, &[refs("pid", v, ty)]);
    let n = |s: &str| SortValue::Number(s.into());
    let t = |s: &str| SortValue::Text(s.into());
    for ty in ["INTEGER", "int", "BIGINT"] {
        assert_eq!(
            one(n("5"), ty).as_deref(),
            Some("pid = CAST(5 AS NUMERIC)"),
            "{ty}"
        );
    }
    assert_eq!(
        one(n("0.5"), "REAL").as_deref(),
        Some("pid = CAST(0.5 AS NUMERIC)")
    );
    assert_eq!(
        one(n("5.5"), "NUMERIC").as_deref(),
        Some("pid = CAST(5.5 AS NUMERIC)")
    );
    assert_eq!(
        one(t("05"), "TEXT").as_deref(),
        Some(
            "CAST(pid AS TEXT) = '05' COLLATE BINARY AND typeof(pid) IN ('integer', 'real', 'text')"
        )
    );
    assert_eq!(
        one(t("it's"), "VARCHAR NUMBER").as_deref(),
        Some(
            "CAST(pid AS TEXT) = 'it''s' COLLATE BINARY AND typeof(pid) IN ('integer', 'real', 'text')"
        )
    );
    // A parent with no affinity compares stored classes, so the child's own affinity must not
    // turn a '5' into the parent's 5 or back.
    for ty in ["", "BLOB", "ANY", "any"] {
        assert_eq!(
            one(n("5"), ty).as_deref(),
            Some("pid = 5 AND typeof(pid) IN ('integer', 'real')"),
            "{ty}"
        );
        assert_eq!(
            one(t("5"), ty).as_deref(),
            Some("pid = '5' COLLATE BINARY AND typeof(pid) = 'text'"),
            "{ty}"
        );
        assert_eq!(
            one(SortValue::Bytes(vec![0x35]), ty).as_deref(),
            Some("pid = X'35'")
        );
    }
    assert_eq!(
        one(t("abc"), "INTEGER").as_deref(),
        Some("pid = 'abc' COLLATE BINARY")
    );
    assert_eq!(one(n("5"), "TEXT").as_deref(), Some("pid = 5"));
    assert_eq!(
        one(SortValue::Bytes(vec![0x35]), "TEXT").as_deref(),
        Some("pid = X'35'")
    );
    assert_eq!(one(SortValue::Null, "INTEGER"), None);
    assert_eq!(one(n("inf"), "INTEGER"), None);
    assert_eq!(one(n("1 OR 1"), "INTEGER"), None);
    assert_eq!(
        one(t("a\0b"), "BLOB").as_deref(),
        Some("pid = ('a' || char(0) || 'b') COLLATE BINARY AND typeof(pid) = 'text'")
    );
    assert_eq!(referencing_filter(Engine::Sqlite, &[]), None);
    let pair = [refs("pa", n("1"), "INTEGER"), refs("p b", t("x"), "TEXT")];
    assert_eq!(
        referencing_filter(Engine::Sqlite, &pair).as_deref(),
        Some(
            "pa = CAST(1 AS NUMERIC) AND CAST(\"p b\" AS TEXT) = 'x' COLLATE BINARY AND typeof(\"p b\") IN ('integer', 'real', 'text')"
        )
    );
}

#[test]
fn other_engines_refer_exactly_as_key_filter_does() {
    let values = [
        SortValue::Number("5".into()),
        SortValue::Number("0.5".into()),
        SortValue::Text("05".into()),
        SortValue::Text("it's".into()),
        SortValue::Bytes(vec![1, 0xab]),
        SortValue::Null,
    ];
    for engine in [
        Engine::Postgres,
        Engine::Mysql,
        Engine::Mssql,
        Engine::Duckdb,
    ] {
        for ty in ["INTEGER", "TEXT", "REAL", "NUMERIC", "", "BLOB", "ANY"] {
            for value in &values {
                let three = [
                    refs("Pid", value.clone(), ty).with_collation(Some("NOCASE")),
                    refs("b", value.clone(), ty),
                ];
                let two = [
                    ("Pid".to_owned(), value.clone()),
                    ("b".to_owned(), value.clone()),
                ];
                assert_eq!(
                    referencing_filter(engine, &three),
                    key_filter(engine, &two),
                    "{engine:?} {ty} {value:?}"
                );
            }
        }
    }
}

// Each parent holds one key; each child of it holds every candidate, written with foreign keys
// off, so SQLite's own `foreign_key_check` names the rows that do not refer to the parent.
const PARENTS: &[(&str, &str, &str)] = &[
    ("INTEGER", "5", ""),
    ("INT", "'abc'", ""),
    ("REAL", "5.5", ""),
    ("REAL", "5", ""),
    ("NUMERIC", "5", ""),
    ("NUMERIC", "5.5", ""),
    ("TEXT", "'5'", ""),
    ("TEXT", "'05'", ""),
    ("", "5", ""),
    ("", "'5'", ""),
    ("", "X'35'", ""),
    ("BLOB", "5", ""),
    ("BLOB", "'5'", ""),
    ("VARCHAR NUMBER", "'5'", ""),
    ("VARCHAR NUMBER", "'05'", ""),
    ("ANY", "5", " STRICT"),
    ("ANY", "'5'", " STRICT"),
    ("TEXT COLLATE NOCASE", "'abc'", ""),
    ("TEXT COLLATE RTRIM", "'abc'", ""),
    ("TEXT", "'abc'", ""),
    ("INT COLLATE NOCASE", "'abc'", ""),
    ("COLLATE NOCASE", "'abc'", ""),
];
const CHILD_TYPES: &[&str] = &[
    "",
    "INTEGER",
    "TEXT",
    "REAL",
    "NUMERIC",
    "BLOB",
    "TEXT COLLATE NOCASE",
    "TEXT COLLATE RTRIM",
    "COLLATE NOCASE",
];
const CANDIDATES: &[&str] = &[
    "5", "'5'", "'05'", "'5.0'", "' 5'", "5.5", "X'35'", "'abc'", "'ABC'", "'abc  '",
];

fn oracle_setup() -> String {
    let mut sql = String::from("PRAGMA foreign_keys = OFF;\n");
    for (p, (ty, value, strict)) in PARENTS.iter().enumerate() {
        sql += &format!("CREATE TABLE p{p}(id {ty} PRIMARY KEY){strict};\n");
        sql += &format!("INSERT INTO p{p} VALUES ({value});\n");
        for (c, child) in CHILD_TYPES.iter().enumerate() {
            sql += &format!(
                "CREATE TABLE c{p}_{c}(id INTEGER PRIMARY KEY, pid {child} REFERENCES p{p}(id));\n"
            );
            for (i, candidate) in CANDIDATES.iter().enumerate() {
                sql += &format!("INSERT INTO c{p}_{c} VALUES ({i}, {candidate});\n");
            }
        }
    }
    sql
}

/// The ids of `child` rows SQLite's foreign key check accepts.
fn accepted(fx: &Fixture, child: &str) -> BTreeSet<String> {
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    let all = (0..CANDIDATES.len()).map(|i| i.to_string());
    let mut check = c
        .prepare(&format!("PRAGMA foreign_key_check({child})"))
        .unwrap();
    let bad: BTreeSet<String> = check
        .query_map([], |r| r.get::<_, i64>(1))
        .unwrap()
        .map(|r| r.unwrap().to_string())
        .collect();
    all.filter(|i| !bad.contains(i)).collect()
}

/// The parent's one key as the grid reads it: a Number when stored as an integer or real.
async fn parent_value(fx: &Fixture, parent: &str) -> SortValue {
    let row = fx
        .row(&format!("SELECT id, typeof(id) FROM {parent}"))
        .await;
    match (&row[0], &row[1]) {
        (Cell::Text(v), Cell::Text(class)) if class == "integer" || class == "real" => {
            SortValue::Number(v.clone())
        }
        (Cell::Text(v), Cell::Text(_)) => SortValue::Text(v.clone()),
        (Cell::Bytes(b), _) => SortValue::Bytes(b.clone()),
        other => panic!("{parent}: a key, got {other:?}"),
    }
}

#[tokio::test]
async fn a_referencing_filter_finds_exactly_the_rows_sqlite_says_refer_to_the_parent() {
    let fx = sqlite_fixture(&oracle_setup(), "");
    let mut misses = Vec::new();
    for (p, (ty, stored, _)) in PARENTS.iter().enumerate() {
        let value = parent_value(&fx, &format!("p{p}")).await;
        let parent = fx.target(&format!("p{p}")).await;
        let key = parent.column("id").expect("the parent key");
        let part = ReferencingPart::new("pid", value.clone(), key.meta().type_name())
            .with_collation(key.collation());
        for (c, child_ty) in CHILD_TYPES.iter().enumerate() {
            let child = format!("c{p}_{c}");
            let expected = accepted(&fx, &child);
            let target = fx.target(&child).await;
            let filter = referencing_filter(Engine::Sqlite, std::slice::from_ref(&part));
            let sql = browse_sql(&target, &Browse::new(filter, None)).unwrap();
            let id = |row: Vec<Cell>| match row.first() {
                Some(Cell::Text(t)) => t.clone(),
                other => panic!("{child}: an id, got {other:?}"),
            };
            let found: BTreeSet<String> = fx.rows(&sql).await.into_iter().map(id).collect();
            if found != expected {
                misses.push(format!(
                    "parent {ty:?} = {stored}, child {child_ty:?}: found {found:?}, SQLite accepts {expected:?}"
                ));
            }
        }
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
}

#[test]
fn a_sqlite_referencing_filter_compares_text_under_the_parent_collation() {
    let with = |v: SortValue, ty: &str, coll: &str| {
        referencing_filter(
            Engine::Sqlite,
            &[refs("pid", v, ty).with_collation(Some(coll))],
        )
    };
    let t = |s: &str| SortValue::Text(s.into());
    assert_eq!(
        with(t("abc"), "TEXT", "NOCASE").as_deref(),
        Some(
            "CAST(pid AS TEXT) = 'abc' COLLATE NOCASE AND typeof(pid) IN ('integer', 'real', 'text')"
        )
    );
    assert_eq!(
        with(t("abc"), "", "nocase").as_deref(),
        Some("pid = 'abc' COLLATE NOCASE AND typeof(pid) = 'text'")
    );
    assert_eq!(
        with(t("abc"), "INT", "Rtrim").as_deref(),
        Some("pid = 'abc' COLLATE RTRIM")
    );
    assert_eq!(
        with(t("abc"), "INT", "binary").as_deref(),
        Some("pid = 'abc' COLLATE BINARY")
    );
    assert_eq!(
        with(t("abc"), "INT", "my\"coll").as_deref(),
        Some("pid = 'abc' COLLATE \"my\"\"coll\"")
    );
    // Numbers and blobs compare without a collation, so their terms stay as they were.
    assert_eq!(
        with(SortValue::Number("5".into()), "INTEGER", "NOCASE").as_deref(),
        Some("pid = CAST(5 AS NUMERIC)")
    );
    assert_eq!(
        with(SortValue::Bytes(vec![0x35]), "TEXT", "NOCASE").as_deref(),
        Some("pid = X'35'")
    );
}

#[tokio::test]
async fn an_unregistered_parent_collation_fails_the_browse_instead_of_matching_wrongly() {
    let fx = sqlite_fixture(
        "CREATE TABLE c(id INTEGER PRIMARY KEY, pid TEXT); INSERT INTO c VALUES (1, 'abc');",
        "",
    );
    let part = refs("pid", SortValue::Text("abc".into()), "TEXT").with_collation(Some("my_coll"));
    let filter = referencing_filter(Engine::Sqlite, &[part]);
    let target = fx.target("c").await;
    let sql = browse_sql(&target, &Browse::new(filter, None)).unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let ran = crate::support::run(&mut s, &sql, dbento_core::Limits::default()).await;
    s.close().await.unwrap();
    let Some(Err(err)) = ran.into_iter().next() else {
        panic!("the browse ran without its collation");
    };
    assert!(
        err.to_string().contains("no such collation sequence"),
        "{err}"
    );
}

#[tokio::test]
async fn a_sqlite_target_reads_each_columns_declared_collation() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a TEXT, b TEXT COLLATE NOCASE, c COLLATE rtrim, d TEXT COLLATE BINARY, \
         e INTEGER PRIMARY KEY, g TEXT COLLATE NOCASE GENERATED ALWAYS AS (b) VIRTUAL); \
         CREATE VIEW v AS SELECT b FROM t; CREATE VIRTUAL TABLE f USING fts5(x);",
        "",
    );
    let t = fx.target("t").await;
    let coll = |c: &str| t.column(c).unwrap().collation().map(str::to_owned);
    assert_eq!(coll("a"), None);
    assert_eq!(coll("b").as_deref(), Some("NOCASE"));
    assert_eq!(coll("c").as_deref(), Some("rtrim"));
    assert_eq!(coll("d"), None);
    assert_eq!(coll("e"), None);
    assert_eq!(coll("g").as_deref(), Some("NOCASE"));
    let v = fx.target("v").await;
    assert_eq!(v.column("b").unwrap().collation(), None);
    let f = fx.target("f").await;
    assert_eq!(f.column("x").unwrap().collation(), None);
}
