//! An unsorted SQLite browse paged by key reads exactly the rows of one full run, whatever
//! storage classes its key columns hold, and refuses a key it cannot write exactly.
use crate::support::paging::{assert_pages_match, paged};
use crate::support::{Fixture, sqlite_fixture};
use dbento_core::{Browse, BrowseError, SessionOptions};

/// Every storage class and the neighbours a rounded or quoted literal would confuse, out of
/// key order. A column's affinity may make two of them equal, so inserts ignore repeats.
const VALUES: &str = "('abc'), (5), ('5'), (X'6162'), (-3), (0.30000000000000004), (0.3), \
    (1e300), (-1e300), (9007199254740993), (9007199254740992), (9223372036854775807), \
    (-9223372036854775808), ('1e3'), (1000), (''), ('it''s'), (0), (2.5), (X''), (X'35'), \
    ('10'), ('9'), (10), (9), ('\u{e9}\\z'), \
    ('a' || char(0) || 'b'), ('a' || char(0)), (char(0)), ('a')";

/// The declared key types: no affinity, then each affinity, `STRING` being NUMERIC.
const TYPES: [&str; 7] = ["", "BLOB", "NUMERIC", "REAL", "INTEGER", "TEXT", "STRING"];

/// `single` and `pair` keyed by `ty`, created with the table options `options`.
fn keyed(ty: &str, options: &str) -> Fixture {
    // Only a column-level DESC keeps an INTEGER key from becoming the rowid alias.
    sqlite_fixture(
        &format!(
            "CREATE TABLE single(k {ty} PRIMARY KEY DESC, v INTEGER) {options}; \
             CREATE TABLE pair(a {ty}, b {ty}, v INTEGER, PRIMARY KEY (a, b)) {options}; \
             CREATE TEMP TABLE vals(x); INSERT INTO vals VALUES {VALUES}; \
             INSERT OR IGNORE INTO single SELECT x, rowid FROM vals; \
             INSERT OR IGNORE INTO pair SELECT p.x, q.x, p.rowid FROM vals p, vals q \
               WHERE q.rowid % 3 = p.rowid % 3;"
        ),
        "",
    )
}

/// Pages both tables of every key type two rows at a time; describes each that failed.
async fn mismatches(types: &[&str], options: &str) -> Vec<String> {
    let mut failed = Vec::new();
    for ty in types {
        let fx = keyed(ty, options);
        for table in ["single", "pair"] {
            let target = fx.target(table).await;
            assert!(target.locators().is_empty(), "{ty} {table} has a key");
            let mut s = fx.session(SessionOptions::default()).await;
            let task = tokio::spawn(async move {
                assert_pages_match(&mut s, &target, &Browse::default(), 2).await
            });
            if let Err(e) = task.await {
                let panic = e.into_panic();
                let why = panic.downcast_ref::<String>().cloned().unwrap_or_default();
                let why: String = why.chars().take(160).collect();
                failed.push(format!("{ty:?} {table} {options}: {why}"));
            }
        }
    }
    failed
}

#[tokio::test]
async fn untyped_number_keys_page_to_the_end() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(k PRIMARY KEY, v); \
         INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e');",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("t").await;
    assert_pages_match(&mut s, &t, &Browse::default(), 2).await;
}

#[tokio::test]
async fn rowid_table_keys_of_every_type_page_to_the_end() {
    let failed = mismatches(&TYPES, "").await;
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn without_rowid_keys_of_every_type_page_to_the_end() {
    let failed = mismatches(&TYPES, "WITHOUT ROWID").await;
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn strict_any_keys_page_to_the_end() {
    let mut failed = mismatches(&["ANY"], "STRICT").await;
    failed.extend(mismatches(&["ANY"], "STRICT, WITHOUT ROWID").await);
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[tokio::test]
async fn a_keyless_table_pages_by_rowid() {
    let fx = sqlite_fixture(
        &format!(
            "CREATE TABLE t(x); INSERT INTO t VALUES {VALUES}; INSERT INTO t(rowid, x) VALUES (-7, 0);"
        ),
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("t").await;
    assert_eq!(t.identity(), ["rowid"]);
    assert_pages_match(&mut s, &t, &Browse::default(), 2).await;
}

#[tokio::test]
async fn a_key_that_cannot_be_written_exactly_is_refused() {
    let unkeyable = || BrowseError::Unkeyable { column: "k".into() };
    let cases = [
        ("X'ff01'", unkeyable()),
        ("CAST(X'ff01' AS TEXT)", unkeyable()),
        ("9e999", unkeyable()),
        ("-9e999", unkeyable()),
        // More NULs than an SQLite expression may join.
        ("replace(hex(zeroblob(150)), '0', char(0))", unkeyable()),
        ("NULL", BrowseError::Keyset),
    ];
    let mut wrong = Vec::new();
    for (value, want) in cases {
        let fx = sqlite_fixture(
            &format!("CREATE TABLE t(k PRIMARY KEY, v); INSERT INTO t VALUES ({value}, 1);"),
            "",
        );
        let mut s = fx.session(SessionOptions::default()).await;
        let t = fx.target("t").await;
        // The one row fills the page, so paging needs a cursor after it.
        let got = paged(&mut s, &t, &Browse::default(), 1)
            .await
            .map(|p| p.rows.len());
        if got != Err(want) {
            wrong.push(format!("{value}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn sqlite_stops_reading_a_statement_at_a_raw_nul() {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    let read = c.query_row("SELECT 'a\0b'", [], |r| r.get::<_, String>(0));
    assert!(read.is_err(), "{read:?}");
}

#[test]
fn doubles_written_as_cursor_literals_read_back_exactly() {
    let c = rusqlite::Connection::open_in_memory().unwrap();
    let mut seed = 0x0815_u64;
    // SplitMix64, so the doubles are the same on every run.
    let mut next = || {
        seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = seed;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut doubles = vec![0.1 + 0.2, 1e300, f64::MAX, f64::MIN_POSITIVE, 5e-324];
    while doubles.len() < 6000 {
        // Raw bits reach every exponent; the quotients are the everyday magnitudes.
        let bits = f64::from_bits(next());
        let everyday = (next() as i64 >> 11) as f64 / 1e6;
        doubles.extend([bits, everyday].into_iter().filter(|d| d.is_finite()));
    }
    let mut wrong = Vec::new();
    for d in doubles {
        let read: f64 = c
            .query_row(&format!("SELECT {d:?}"), [], |r| r.get(0))
            .unwrap();
        if read != d {
            wrong.push(format!("{d:?} read back as {read:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "{} wrong: {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(8)]
    );
}
