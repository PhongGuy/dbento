//! A SQLite primary key that may hold NULL: paging never silently drops a NULL-key row. A
//! page either reads every row, or ends on a NULL key and is refused so the grid skips instead.
use crate::support::paging::{paged, paged_or_reread, typed_rows};
use crate::support::{Fixture, sqlite_fixture};
use dbento_core::{
    Browse, BrowseError, Keyset, Limits, Session, SessionOptions, Sort, SortValue, browse_sql,
};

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

/// Page sizes for every grid run: each size up to ten, then sizes that cross several runs.
const CAPS: [u64; 13] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 13, 32, 100];

/// Keys holding NULL wherever the order can put them; `v` is distinct in every table.
const GRID: &str = "\
    CREATE TABLE run(k TEXT PRIMARY KEY, v INTEGER); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 130) \
      INSERT INTO run SELECT CASE WHEN x > 25 THEN NULL ELSE printf('k%03d', x) END, x FROM r; \
    CREATE TABLE lead(a INT, b TEXT, v INTEGER, PRIMARY KEY (a, b)); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 60) \
      INSERT INTO lead SELECT 1, CASE WHEN x % 3 = 0 THEN NULL ELSE printf('b%03d', x) END, x FROM r; \
    CREATE TABLE alln(k INT PRIMARY KEY, v INTEGER); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 40) \
      INSERT INTO alln SELECT NULL, x FROM r; \
    CREATE TABLE k3(a INT, b INT, c TEXT, v INTEGER, PRIMARY KEY (a, b, c)); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 120) \
      INSERT INTO k3 SELECT CASE WHEN x % 7 = 0 THEN NULL ELSE x % 3 END, \
        CASE WHEN x % 5 = 0 THEN NULL ELSE x % 4 END, \
        CASE WHEN x % 2 = 0 THEN NULL ELSE 'c' || x END, x FROM r; \
    CREATE TABLE ties(a INT, b TEXT, w INTEGER, v INTEGER, PRIMARY KEY (a, b)); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 80) \
      INSERT INTO ties SELECT CASE WHEN x % 6 = 0 THEN NULL ELSE x % 5 END, \
        CASE WHEN x % 3 = 0 THEN NULL ELSE 'b' || x END, x % 4, x FROM r; \
    CREATE TABLE twin(a INT, b TEXT, w INTEGER, v INTEGER, PRIMARY KEY (a, b)) WITHOUT ROWID; \
    INSERT INTO twin SELECT coalesce(a, -1), coalesce(b, 'n' || v), w, v FROM ties; \
    CREATE TABLE dk(k INTEGER PRIMARY KEY DESC, v INTEGER); \
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 90) \
      INSERT INTO dk SELECT CASE WHEN x % 3 = 0 THEN NULL ELSE x END, x FROM r; \
    CREATE TABLE dd(a INT, b TEXT, v INTEGER, PRIMARY KEY (a DESC, b DESC)); \
    INSERT INTO dd SELECT a, b, v FROM lead;";

/// Unsorted, then sorted both ways on each of `columns`; each bare and filtered by `filter`.
fn grid_browses(columns: &[&str], filter: &str) -> Vec<Browse> {
    let mut sorts = vec![None];
    for column in columns {
        for descending in [false, true] {
            sorts.push(Some(Sort::new(*column, descending)));
        }
    }
    sorts
        .into_iter()
        .flat_map(|sort| {
            [
                Browse::new(None, sort.clone()),
                Browse::new(Some(filter.to_owned()), sort),
            ]
        })
        .collect()
}

/// Which paths a table's grid runs must take: keyset pages after a non-NULL cursor, Skip
/// re-reads after a cursor with a NULL key part, or both.
#[derive(Clone, Copy, PartialEq)]
enum Paths {
    Both,
    KeysetOnly,
    SkipOnly,
}

/// Pages every grid browse of `table` at each size in CAPS as the grid does, a refused cursor
/// re-reading the base, and checks each run reads one full read's rows in its order. Across all
/// runs the table takes exactly the `paths` named, so a gate that refuses every cursor, or none,
/// cannot pass by never paging the way the table needs.
async fn grid_reads_every_row_once(fx: &Fixture, table: &str, columns: &[&str], paths: Paths) {
    let t = fx.target(table).await;
    let mut s = fx.session(SessionOptions::default()).await;
    let (mut continued, mut refused) = (0, 0);
    for browse in grid_browses(columns, "v % 3 <> 1") {
        let full = typed_rows(&mut s, &browse_sql(&t, &browse).unwrap(), None).await;
        for cap in CAPS {
            let read = paged_or_reread(&mut s, &t, &browse, cap).await;
            assert_eq!(read.rows, full, "{table} {browse:?} by {cap}");
            for refusal in &read.refusals {
                assert_eq!(*refusal, BrowseError::Keyset, "{table} {browse:?} by {cap}");
            }
            continued += read.continued;
            refused += read.refusals.len();
        }
    }
    let keyset = paths != Paths::SkipOnly;
    let skip = paths != Paths::KeysetOnly;
    assert_eq!(continued > 0, keyset, "{table}: {continued} keyset pages");
    assert_eq!(refused > 0, skip, "{table}: {refused} Skip re-reads");
}

#[tokio::test]
async fn a_null_run_longer_than_every_page_reads_every_row_once() {
    grid_reads_every_row_once(&sqlite_fixture(GRID, ""), "run", &["k", "v"], Paths::Both).await;
}

#[tokio::test]
async fn rows_sharing_one_leading_value_read_every_row_once() {
    grid_reads_every_row_once(
        &sqlite_fixture(GRID, ""),
        "lead",
        &["a", "b", "v"],
        Paths::Both,
    )
    .await;
}

#[tokio::test]
async fn all_null_keys_read_every_row_once() {
    grid_reads_every_row_once(
        &sqlite_fixture(GRID, ""),
        "alln",
        &["k", "v"],
        Paths::SkipOnly,
    )
    .await;
}

#[tokio::test]
async fn a_three_column_key_with_nulls_at_each_level_reads_every_row_once() {
    grid_reads_every_row_once(
        &sqlite_fixture(GRID, ""),
        "k3",
        &["a", "b", "c", "v"],
        Paths::Both,
    )
    .await;
}

#[tokio::test]
async fn ties_on_the_sort_column_read_every_row_once() {
    grid_reads_every_row_once(
        &sqlite_fixture(GRID, ""),
        "ties",
        &["a", "b", "w", "v"],
        Paths::Both,
    )
    .await;
}

#[tokio::test]
async fn a_without_rowid_twin_reads_every_row_once() {
    grid_reads_every_row_once(
        &sqlite_fixture(GRID, ""),
        "twin",
        &["a", "b", "w", "v"],
        Paths::KeysetOnly,
    )
    .await;
}

#[tokio::test]
async fn descending_declared_keys_read_every_row_once() {
    let fx = sqlite_fixture(GRID, "");
    grid_reads_every_row_once(&fx, "dk", &["k", "v"], Paths::Both).await;
    grid_reads_every_row_once(&fx, "dd", &["a", "b", "v"], Paths::Both).await;
}

#[tokio::test]
async fn the_rowid_tiebreak_follows_the_declared_key_direction() {
    let fx = sqlite_fixture(
        "CREATE TABLE d(k INTEGER PRIMARY KEY DESC, v INTEGER); \
         CREATE TABLE e(a INT, b TEXT, v INTEGER, PRIMARY KEY (a DESC, b DESC)); \
         CREATE TABLE f(a INT, b TEXT, v INTEGER, PRIMARY KEY (a, b)); \
         CREATE TABLE sh(k TEXT PRIMARY KEY, rowid TEXT, v INTEGER);",
        "",
    );
    let order = |sql: String| sql.rsplit_once("ORDER BY ").unwrap().1.to_owned();
    let of = |t: &dbento_core::EditTarget, b: &Browse| order(browse_sql(t, b).unwrap());
    let unsorted = Browse::default();
    let v_desc = Browse::new(None, Some(Sort::new("v", true)));
    let (d, e, f, sh) = (
        fx.target("d").await,
        fx.target("e").await,
        fx.target("f").await,
        fx.target("sh").await,
    );
    assert_eq!(of(&d, &unsorted), "k ASC, rowid DESC");
    assert_eq!(of(&d, &v_desc), "v DESC, k DESC NULLS FIRST, rowid ASC");
    assert_eq!(of(&e, &unsorted), "a ASC, b ASC, rowid DESC");
    assert_eq!(of(&f, &unsorted), "a ASC, b ASC, rowid ASC");
    assert_eq!(
        of(&f, &v_desc),
        "v DESC, a DESC NULLS FIRST, b DESC NULLS FIRST, rowid DESC"
    );
    assert_eq!(of(&sh, &unsorted), "k ASC, _rowid_ ASC");
}

/// The EXPLAIN QUERY PLAN detail lines of `sql`, read through a separate connection.
fn plan(fx: &Fixture, sql: &str) -> Vec<String> {
    let c = rusqlite::Connection::open(fx.db_path()).unwrap();
    let mut st = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    st.query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Tables large enough that the unanalyzed planner walks the key index, as probed on SQLite 3.55.
const PLANNED: &str = "\
    CREATE TABLE f(a INT, b TEXT, v INTEGER, PRIMARY KEY (a, b)); \
    WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 20000) \
      INSERT INTO f SELECT i / 100, CASE WHEN i % 7 = 0 THEN NULL ELSE printf('%06d', i) END, i FROM r; \
    CREATE TABLE s(k TEXT PRIMARY KEY, v INTEGER); \
    WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 20000) \
      INSERT INTO s SELECT CASE WHEN i % 5 = 0 THEN NULL ELSE printf('%06d', i) END, i FROM r; \
    CREATE TABLE k3(a INT, b INT, c TEXT, v INTEGER, PRIMARY KEY (a, b, c)); \
    WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 20000) \
      INSERT INTO k3 SELECT CASE WHEN i % 11 = 0 THEN NULL ELSE i / 1000 END, \
        CASE WHEN i % 13 = 0 THEN NULL ELSE i / 10 END, \
        CASE WHEN i % 3 = 0 THEN NULL ELSE printf('%d', i) END, i FROM r; \
    CREATE TABLE d(k INTEGER PRIMARY KEY DESC, v INTEGER); \
    WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 5000) \
      INSERT INTO d SELECT CASE WHEN i % 5 = 0 THEN NULL ELSE i END, i FROM r; \
    CREATE TABLE e(a INT, b TEXT, v INTEGER, PRIMARY KEY (a DESC, b DESC)); \
    WITH RECURSIVE r(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM r WHERE i < 5000) \
      INSERT INTO e SELECT i / 100, CASE WHEN i % 7 = 0 THEN NULL ELSE printf('%06d', i) END, i FROM r;";

fn n(s: &str) -> SortValue {
    SortValue::Number(s.to_owned())
}
fn t(s: &str) -> SortValue {
    SortValue::Text(s.to_owned())
}
/// A row's key: each key column beside its value.
type Key<'a> = Vec<(&'a str, SortValue)>;

/// The cursor after a row keyed `key`, sorted on its first column.
fn after_key(key: &[(&str, SortValue)]) -> Keyset {
    let key: Vec<(String, SortValue)> = key
        .iter()
        .map(|(c, v)| ((*c).to_owned(), v.clone()))
        .collect();
    Keyset::sorted(key[0].1.clone(), key)
}

#[tokio::test]
async fn the_wrapped_continuation_merges_index_searches_without_a_sort() {
    let fx = sqlite_fixture(PLANNED, "");
    let cases: [(&str, Key, Option<&str>); 6] = [
        ("f", vec![("a", n("50")), ("b", t("005001"))], None),
        ("f", vec![("a", n("50")), ("b", t("005001"))], Some("v > 3")),
        ("s", vec![("k", t("005001"))], None),
        (
            "k3",
            vec![("a", n("5")), ("b", n("500")), ("c", t("5002"))],
            None,
        ),
        ("d", vec![("k", n("501"))], None),
        ("e", vec![("a", n("20")), ("b", t("002050"))], None),
    ];
    for (table, key, filter) in cases {
        let target = fx.target(table).await;
        let first = Browse::new(filter.map(str::to_owned), Some(Sort::new(key[0].0, true)));
        let base = plan(&fx, &browse_sql(&target, &first).unwrap()).join(" | ");
        assert!(!base.contains("TEMP B-TREE"), "{table} base: {base}");
        let next = first.clone().with_after(after_key(&key));
        let lines = plan(&fx, &browse_sql(&target, &next).unwrap());
        let all = lines.join(" | ");
        assert!(all.contains("MERGE (UNION ALL)"), "{table}: {all}");
        assert!(!all.contains("TEMP B-TREE"), "{table}: {all}");
        for line in &lines {
            assert!(
                !line.starts_with("SCAN ") || line.starts_with("SCAN (subquery"),
                "{table}: {all}"
            );
        }
    }
}

#[tokio::test]
async fn ascending_browses_of_a_nullable_key_add_no_sort() {
    let fx = sqlite_fixture(PLANNED, "");
    let cases: [(&str, Key); 3] = [
        ("f", vec![("a", n("50")), ("b", t("005001"))]),
        ("d", vec![("k", n("501"))]),
        ("e", vec![("a", n("20")), ("b", t("002050"))]),
    ];
    for (table, key) in cases {
        let target = fx.target(table).await;
        let owned: Vec<(String, SortValue)> = key
            .iter()
            .map(|(c, v)| ((*c).to_owned(), v.clone()))
            .collect();
        let sorted = Browse::new(None, Some(Sort::new(key[0].0, false)));
        let browses = [
            Browse::default(),
            Browse::default().with_after(Keyset::new(owned)),
            sorted.clone(),
            sorted.with_after(after_key(&key)),
        ];
        for browse in browses {
            let all = plan(&fx, &browse_sql(&target, &browse).unwrap()).join(" | ");
            assert!(!all.contains("TEMP B-TREE"), "{table} {browse:?}: {all}");
            assert!(!all.contains("UNION"), "{table} {browse:?}: {all}");
        }
    }
}

/// The name and type of each column `sql` reports, read through the session.
async fn columns_of(s: &mut Session, sql: &str) -> Vec<(String, String)> {
    let mut script = s.script(sql);
    let pending = script
        .next()
        .await
        .expect("one statement")
        .expect("it prepares");
    let mut stream = pending.execute(Limits::default()).await.expect("it runs");
    let columns = stream
        .columns()
        .iter()
        .map(|c| (c.name().to_owned(), c.type_name().to_owned()))
        .collect();
    while stream.next_batch().await.expect("a batch").is_some() {}
    columns
}

#[tokio::test]
async fn a_wrapped_continuation_returns_the_columns_of_its_first_page() {
    let fx = sqlite_fixture(
        "CREATE TABLE x(a INT, b TEXT, \"odd \"\"name\"\" col\" VARCHAR(10), untyped, n NUMERIC, \
           gv INT GENERATED ALWAYS AS (a * 2) VIRTUAL, \
           gs TEXT GENERATED ALWAYS AS (b || 'x') STORED, PRIMARY KEY (a, b)); \
         INSERT INTO x(a, b, \"odd \"\"name\"\" col\", untyped, n) \
           VALUES (1, 'p', 'o', 1, 1), (1, NULL, 'o', 2, 2), (0, 'q', 'o', 3, 3);",
        "",
    );
    let target = fx.target("x").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let first = Browse::new(None, Some(Sort::new("a", true)));
    let next = first
        .clone()
        .with_after(after_key(&[("a", n("1")), ("b", t("p"))]));
    let sql = browse_sql(&target, &next).unwrap();
    assert!(sql.contains("UNION ALL"), "{sql}");
    let page1 = columns_of(&mut s, &browse_sql(&target, &first).unwrap()).await;
    let pinned: Vec<(&str, &str)> = page1
        .iter()
        .map(|(name, ty)| (name.as_str(), ty.as_str()))
        .collect();
    assert_eq!(
        pinned,
        [
            ("a", "INT"),
            ("b", "TEXT"),
            ("odd \"name\" col", "VARCHAR(10)"),
            ("untyped", ""),
            ("n", "NUMERIC"),
            ("gv", "INT"),
            ("gs", "TEXT"),
        ]
    );
    assert_eq!(columns_of(&mut s, &sql).await, page1);
    let rows = typed_rows(&mut s, &sql, None).await;
    assert_eq!(
        rows.len(),
        2,
        "the NULL b under a = 1, then a = 0: {rows:?}"
    );
}

#[tokio::test]
async fn grid_paging_reads_every_row_once_after_analyze() {
    let fx = sqlite_fixture(&format!("{GRID} ANALYZE;"), "");
    for (table, columns) in [
        ("run", &["k", "v"][..]),
        ("lead", &["a", "b", "v"][..]),
        ("k3", &["a", "b", "c", "v"][..]),
        ("dd", &["a", "b", "v"][..]),
    ] {
        grid_reads_every_row_once(&fx, table, columns, Paths::Both).await;
    }
}
