//! A sorted browse paged by key, each page after the last row's sort value and key, reads
//! exactly the rows of one full run on SQLite and Postgres.
use crate::support::paging::page_all;
use crate::support::{pg_fixture, sqlite_fixture};
use dbento_core::{
    Browse, BrowseError, Keyset, SessionOptions, Sort, SortValue, browse_sql, keyset_refusal,
};

const LITE: &str = "CREATE TABLE tt(id INTEGER PRIMARY KEY, i INTEGER, r REAL, t TEXT, \
      tn TEXT COLLATE NOCASE, loose, nn INTEGER NOT NULL, b BLOB); \
    WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 60) \
    INSERT INTO tt SELECT x, \
      CASE WHEN x % 9 = 0 THEN NULL WHEN x = 1 THEN 9223372036854775807 \
        WHEN x = 2 THEN -9223372036854775808 ELSE x % 5 - 2 END, \
      CASE WHEN x % 8 = 0 THEN NULL WHEN x = 3 THEN 1e300 WHEN x = 4 THEN -0.0 \
        ELSE (x % 6) / 4.0 - 0.5 END, \
      CASE WHEN x % 7 = 0 THEN NULL ELSE substr('aAbB''é\\z', x % 8 + 1, 1) || (x % 3) END, \
      CASE WHEN x % 7 = 1 THEN NULL ELSE substr('aAbB', x % 4 + 1, 1) END, \
      CASE x % 5 WHEN 0 THEN x % 3 WHEN 1 THEN (x % 3) + 0.5 WHEN 2 THEN CAST(x % 3 AS TEXT) \
        WHEN 3 THEN 'n' || (x % 2) ELSE NULL END, \
      x % 4, CAST(x % 3 AS BLOB) FROM s; \
    CREATE TABLE pair(a TEXT NOT NULL, b INTEGER NOT NULL, n TEXT, PRIMARY KEY (a, b)); \
    WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 40) \
    INSERT INTO pair SELECT substr('xyz', x % 3 + 1, 1), x, \
      CASE WHEN x % 6 = 0 THEN NULL ELSE 'n' || (x % 4) END FROM s; \
    CREATE TABLE plain(a, b); \
    WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 40) \
    INSERT INTO plain SELECT CASE WHEN x % 5 = 0 THEN NULL ELSE x % 6 END, 'p' FROM s;";

const PG: &str = "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy'); \
    CREATE TABLE tt(id int PRIMARY KEY, i int8, n numeric, f8 float8, f4 float4, t text, \
      tc text COLLATE \"C\", ts timestamptz, d date, iv interval, u uuid, bt bytea, arr int[], \
      bo bool, m mood, nn int NOT NULL); \
    INSERT INTO tt SELECT x, \
      CASE WHEN x % 9 = 0 THEN NULL WHEN x = 1 THEN 9223372036854775807 ELSE x % 5 - 2 END, \
      CASE WHEN x % 8 = 0 THEN NULL ELSE (x % 6) / 4.0 - 0.5 END, \
      CASE WHEN x % 8 = 1 THEN NULL WHEN x = 2 THEN 'NaN'::float8 WHEN x = 3 THEN 'Infinity'::float8 \
        WHEN x = 4 THEN '-Infinity'::float8 WHEN x = 5 THEN 1e300::float8 ELSE (x % 6) * 0.1::float8 END, \
      CASE WHEN x % 7 = 0 THEN NULL ELSE ((x % 6) * 0.1)::float4 END, \
      CASE WHEN x % 7 = 0 THEN NULL ELSE substr(E'aAbB''é\\\\z', x % 8 + 1, 1) || (x % 3) END, \
      CASE WHEN x % 7 = 1 THEN NULL ELSE substr(E'aAbB''é\\\\z', x % 8 + 1, 1) || (x % 3) END, \
      CASE WHEN x % 6 = 0 THEN NULL ELSE timestamptz '2026-03-29 00:30:00+00' + (x % 4) * interval '1 hour' END, \
      CASE WHEN x % 6 = 1 THEN NULL ELSE date '2026-01-01' + x % 3 END, \
      CASE WHEN x % 5 = 0 THEN NULL WHEN x % 5 = 1 THEN interval '1 day' ELSE (x % 3) * interval '12 hours' END, \
      CASE WHEN x % 7 = 2 THEN NULL ELSE md5((x % 4)::text)::uuid END, \
      CASE WHEN x % 7 = 3 THEN NULL ELSE decode(lpad(to_hex(x % 5), 2, '0') || 'ff', 'hex') END, \
      CASE WHEN x % 7 = 4 THEN NULL ELSE ARRAY[x % 3, x % 2] END, \
      CASE WHEN x % 7 = 5 THEN NULL ELSE x % 2 = 0 END, \
      CASE WHEN x % 7 = 6 THEN NULL ELSE (ARRAY['sad', 'ok', 'happy'])[x % 3 + 1]::mood END, \
      x % 4 \
    FROM generate_series(1, 60) x; \
    CREATE TABLE pair(a text NOT NULL, b int NOT NULL, n text, PRIMARY KEY (a, b)); \
    INSERT INTO pair SELECT substr('xyz', x % 3 + 1, 1), x, \
      CASE WHEN x % 6 = 0 THEN NULL ELSE 'n' || (x % 4) END FROM generate_series(1, 40) x; \
    CREATE TABLE heap(a int); INSERT INTO heap VALUES (1), (2);";

#[tokio::test]
async fn sqlite_sorted_pages_join_up_to_one_full_run() {
    let fx = sqlite_fixture(LITE, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let tt = fx.target("tt").await;
    let cols = ["i", "r", "t", "tn", "loose", "nn", "id"];
    let nulls = page_all(&mut s, &tt, &cols, "id % 5 <> 0", 7, "sqlite").await;
    assert!(nulls > 0, "some page ended on a NULL sort value");
    page_all(
        &mut s,
        &fx.target("pair").await,
        &["n", "a", "b"],
        "b % 3 <> 0",
        4,
        "sqlite pair",
    )
    .await;
    page_all(
        &mut s,
        &fx.target("plain").await,
        &["a", "rowid"],
        "b = 'p'",
        4,
        "sqlite plain",
    )
    .await;
}

#[tokio::test]
async fn sqlite_pages_past_blobs_that_hold_utf8() {
    let fx = sqlite_fixture(
        "CREATE TABLE m(id INTEGER PRIMARY KEY, loose); \
         INSERT INTO m(loose) VALUES (X'61'), ('a'), (X''), (5), ('5'), (X'35'), (X'61'), (NULL), \
           (X'c3a9'), (X'00'), (0.5);",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let m = fx.target("m").await;
    page_all(&mut s, &m, &["loose"], "id <> 4", 2, "sqlite blobs").await;
}

#[tokio::test]
async fn sqlite_refuses_blob_sorts_and_values_it_cannot_compare() {
    let fx = sqlite_fixture(LITE, "");
    let tt = fx.target("tt").await;
    assert_eq!(
        keyset_refusal(&tt, "b"),
        Some(BrowseError::Unkeyable { column: "b".into() })
    );
    let after = |v: SortValue| {
        Browse::new(None, Some(Sort::new("loose", false))).with_after(Keyset::sorted(
            v,
            vec![("id".into(), SortValue::Number("1".into()))],
        ))
    };
    for v in [
        SortValue::Bytes(vec![0xff]),
        SortValue::Number("inf".into()),
        SortValue::Number("NaN".into()),
    ] {
        assert_eq!(
            browse_sql(&tt, &after(v.clone())),
            Err(BrowseError::Unkeyable {
                column: "loose".into()
            }),
            "{v:?}"
        );
    }
}

#[tokio::test]
async fn postgres_sorted_pages_join_up_to_one_full_run() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(PG).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let tt = fx.target("public", "tt").await;
    let cols = [
        "i", "n", "f8", "f4", "t", "tc", "ts", "d", "iv", "u", "bt", "arr", "bo", "nn", "id",
    ];
    let nulls = page_all(&mut s, &tt, &cols, "id % 5 <> 0", 7, "postgres").await;
    assert!(nulls > 0, "some page ended on a NULL sort value");
    match keyset_refusal(&tt, "m") {
        None => {
            page_all(&mut s, &tt, &["m"], "id % 5 <> 0", 7, "postgres enum").await;
        }
        Some(e) => assert_eq!(e, BrowseError::Unkeyable { column: "m".into() }),
    }
    let pair = fx.target("public", "pair").await;
    page_all(
        &mut s,
        &pair,
        &["n", "a", "b"],
        "b % 3 <> 0",
        4,
        "postgres pair",
    )
    .await;
    assert_eq!(
        keyset_refusal(&fx.target("public", "heap").await, "a"),
        Some(BrowseError::Keyset)
    );
}
