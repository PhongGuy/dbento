//! A SQLite primary key that may hold NULL: paging never silently drops a NULL-key row. A
//! page either reads every row, or ends on a NULL key and is refused so the grid skips instead.
use crate::support::paging::{paged, paged_or_reread, typed_rows};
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
