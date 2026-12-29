//! Column filters on browsed tables, run on real databases: each type's conditions find the rows a
//! reader of the grid would pick, hostile text included, and a filtered browse pages like one full
//! run.
use crate::support::column_filter::{
    HOSTILE, LONG_NUMBER, check, check_hostile, hex, hostile_rows, ids,
};
use crate::support::paging::{assert_pages_match, paged_or_reread, typed_rows};
use crate::support::{my_fixtures, pg_fixture, sqlite_fixture};
use dbento_core::{
    Browse, BrowseError, ColumnFilter, EditTarget, Session, SessionOptions, Sort, browse_sql,
};

const PG: &str = "CREATE TYPE mood AS ENUM ('sad', 'ok', 'it''s'); CREATE DOMAIN gemyt AS mood; \
    CREATE TYPE public.int4 AS (a text, b int); \
    CREATE TABLE tt(id int PRIMARY KEY, i int2, n numeric, f4 float4, bo bool, t text, c char(4), \
      d date, ts timestamp, tz timestamptz, tm time, u uuid, m mood, g gemyt, ms mood[], ip inet, \
      net cidr, j jsonb, bt bytea, own public.int4); \
    INSERT INTO tt VALUES \
      (1, 5, 0.5, 0.1, true, 'Abc', 'ab', '2026-12-28', '2026-12-28 00:00', '2026-12-28 12:00+00', \
        '14:30', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'sad', 'ok', '{sad}', '10.0.0.1', \
        '10.0.0.0/8', '{\"a\": 1}', '\\x01', ROW('Abc', 7)), \
      (2, 12, 12.50, 'NaN', false, 'abd', 'cd', '2025-01-01', '2026-12-28 14:30:05.25', \
        '2026-12-28 12:00:01+00', '00:00', '00000000-0000-0000-0000-000000000000', 'it''s', 'sad', \
        '{ok}', '10.0.0.2', '10.1.0.0/16', '[2]', '\\x02', ROW('d', 8)), \
      (3, NULL, 'NaN', 'Infinity', NULL, NULL, NULL, 'infinity', NULL, NULL, NULL, NULL, NULL, \
        NULL, NULL, '::1/64', NULL, NULL, NULL, NULL); \
    CREATE TABLE hostile(id int PRIMARY KEY, t text);";

#[tokio::test]
async fn postgres_answers_each_types_filters() {
    let fx = pg_fixture("").await;
    let c = fx.db.admin().await;
    c.batch_execute(PG).await.unwrap();
    let hostile = hostile_rows(|h| format!("convert_from('\\x{h}', 'UTF8')"));
    c.batch_execute(&hostile).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let t = fx.target("public", "tt").await;
    let cases = [
        ("i", "5", "1"),
        ("i", "!=5", "2"),
        ("i", ">=5", "1,2"),
        ("i", "null", "3"),
        ("i", "!null", "1,2"),
        ("i", "70000", "refused"),
        ("n", ".50", "1"),
        ("n", "12.5", "2"),
        ("n", "nan", "3"),
        ("f4", "0.1", "1"),
        ("f4", "infinity", "3"),
        ("bo", "yes", "1"),
        ("bo", "!=t", "2"),
        ("t", "aB", "1,2"),
        ("t", "=abc", ""),
        ("t", "=Abc", "1"),
        ("c", "=ab", "1"),
        ("c", "D", "2"),
        ("d", "2026-12", "1"),
        ("d", "=2026-12-28", "1"),
        ("d", ">2026-12-28", "3"),
        ("d", "inf", "3"),
        ("d", "=infinity", "3"),
        ("ts", "=2026-12-28", "1"),
        ("ts", "2026-12-28", "1,2"),
        ("ts", "=2026-12-28T14:30:05.25", "2"),
        ("tz", "=2026-12-28 13:00+01", "1"),
        ("tz", ">2026-12-28 12:00Z", "2"),
        ("tm", "=14:30", "1"),
        ("u", "=A0EEBC999C0B4EF8BB6D6BB9BD380A11", "1"),
        ("u", "a0ee", "1"),
        ("m", "=it's", "2"),
        ("m", ">sad", "2"),
        ("m", "=nope", "refused"),
        ("g", "=ok", "1"),
        ("g", "=nope", "refused"),
        ("ms", "sa", "1"),
        ("ms", "={sad}", "refused"),
        ("ip", "2", "2"),
        ("ip", "=10.0.0.1", "1"),
        ("ip", "=::1/64", "3"),
        ("net", "=10.0.0.0/8", "1"),
        ("j", "\"a\"", "1"),
        ("j", "=1", "refused"),
        ("bt", "1", "refused"),
        ("bt", "!null", "1,2"),
        // A type of the user's own named like a built-in one is searched, never compared.
        ("own", "aB", "1"),
        ("own", "=7", "refused"),
        ("i", LONG_NUMBER, "refused"),
        ("t", "a\0b", "refused"),
    ];
    check(&mut s, &t, "pg", &cases).await;
    check_hostile(&mut s, &fx.target("public", "hostile").await, "pg").await;
}

#[tokio::test]
async fn sqlite_answers_each_affinitys_filters() {
    let hostile = hostile_rows(|h| format!("CAST(X'{h}' AS TEXT)"));
    let setup = format!(
        "CREATE TABLE tt(id INTEGER PRIMARY KEY, i INTEGER, r REAL, t TEXT, loose, d DATE, bo BOOLEAN); \
         INSERT INTO tt VALUES (1, 5, 0.1, '5', 5, '2026-12-28', 1), (2, 'abc', 5, 'Abc', '5', \
           '2025-01-01', 0), (3, NULL, NULL, NULL, NULL, NULL, NULL); \
         CREATE TABLE hostile(id INTEGER PRIMARY KEY, t TEXT); {hostile};"
    );
    let fx = sqlite_fixture(&setup, "");
    let mut s = fx.session(SessionOptions::default()).await;
    let cases = [
        ("i", "5", "1"),
        ("i", "5.0", "1"),
        ("i", "abc", "refused"),
        ("i", "=abc", "2"),
        ("i", ">4", "1,2"),
        ("i", "<=abc", "refused"),
        ("i", "!=abc", "1"),
        ("r", "0.1", "1"),
        ("t", "=5", "1"),
        ("t", "aB", "2"),
        ("loose", "=5", "1,2"),
        ("loose", "!=5", ""),
        ("loose", ">4", "1,2"),
        ("loose", "5", "1,2"),
        ("d", ">2026", "refused"),
        ("d", ">2026-01", "1"),
        ("d", "12-28", "1"),
        ("d", ">2026-12-28 12:00Z", "refused"),
        ("loose", "=+5", "1,2"),
        ("i", LONG_NUMBER, ""),
        ("t", "a\0b", "refused"),
        ("bo", "=1", "1"),
        ("bo", "null", "3"),
    ];
    check(&mut s, &fx.target("tt").await, "sqlite", &cases).await;
    check_hostile(&mut s, &fx.target("hostile").await, "sqlite").await;
}

/// Pages `hostile` a row at a time, so that every text stands in a cursor once: in the sort value on
/// `hostile`, in the key on `keyed`. `reread` texts are ones a sort cannot continue after.
async fn check_hostile_cursors(
    s: &mut Session,
    [sorted, keyed]: [&EditTarget; 2],
    reread: usize,
    label: &str,
) {
    for descending in [false, true] {
        let browse = Browse::new(None, Some(Sort::new("t", descending)))
            .with_columns(vec![ColumnFilter::new("id", ">=0")]);
        let full = typed_rows(s, &browse_sql(sorted, &browse).unwrap(), None).await;
        assert_eq!(full.len(), HOSTILE.len(), "{label}");
        let read = paged_or_reread(s, sorted, &browse, 1).await;
        assert_eq!(read.rows, full, "{label} descending {descending}");
        let column = "t".to_owned();
        let refusals = vec![BrowseError::Unkeyable { column }; reread];
        assert_eq!(read.refusals, refusals, "{label}");
    }
    let browse = Browse::new(None, None).with_columns(vec![ColumnFilter::new("id", ">=0")]);
    assert_pages_match(s, keyed, &browse, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browse_continues_after_every_hostile_text() {
    let slashed = HOSTILE.iter().filter(|t| t.contains('\\')).count();
    let copy = "INSERT INTO keyed SELECT t, id FROM hostile";

    let rows = hostile_rows(|h| format!("CAST(X'{h}' AS TEXT)"));
    let nul = hex("a\0') OR 1=1 -- ");
    let fx = sqlite_fixture(
        &format!(
            "CREATE TABLE hostile(id INTEGER PRIMARY KEY, t TEXT); {rows}; \
             CREATE TABLE keyed(t TEXT PRIMARY KEY, id INTEGER); {copy}; \
             INSERT INTO keyed VALUES (CAST(X'{nul}' AS TEXT), 99);"
        ),
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let targets = [&fx.target("hostile").await, &fx.target("keyed").await];
    check_hostile_cursors(&mut s, targets, 0, "sqlite").await;

    let fx = pg_fixture("").await;
    let rows = hostile_rows(|h| format!("convert_from('\\x{h}', 'UTF8')"));
    let setup = format!(
        "CREATE TABLE hostile(id int PRIMARY KEY, t text); {rows}; \
         CREATE TABLE keyed(t text PRIMARY KEY, id int); {copy};"
    );
    fx.db.admin().await.batch_execute(&setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let (sorted, keyed) = (fx.target("public", "hostile"), fx.target("public", "keyed"));
    check_hostile_cursors(&mut s, [&sorted.await, &keyed.await], 0, "pg").await;

    for (label, fx) in my_fixtures("").await {
        let rows = hostile_rows(|h| format!("CONVERT(X'{h}' USING utf8mb4)"));
        let setup = format!(
            "CREATE TABLE hostile(id INT PRIMARY KEY, t VARCHAR(40) COLLATE utf8mb4_bin); {rows}; \
             CREATE TABLE keyed(t VARCHAR(40) COLLATE utf8mb4_bin PRIMARY KEY, id INT); {copy};"
        );
        fx.exec(&setup).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let targets = [&fx.target("hostile").await, &fx.target("keyed").await];
        check_hostile_cursors(&mut s, targets, slashed, &label).await;
    }
}

// Sorted and unsorted, up and down, with and without a WHERE text: the pages of a filtered
// browse are the rows of one full run.
async fn check_pages(s: &mut Session, t: &EditTarget, label: &str) {
    for filter in [None, Some("id % 3 <> 0 OR id < 9 -- why".to_owned())] {
        for sort in [
            None,
            Some(("v", false)),
            Some(("v", true)),
            Some(("id", true)),
        ] {
            let browse = Browse::new(filter.clone(), sort.map(|(c, d)| Sort::new(c, d)))
                .with_columns(vec![
                    ColumnFilter::new("k", "1"),
                    ColumnFilter::new("w", "a"),
                ]);
            let full = typed_rows(s, &browse_sql(t, &browse).unwrap(), None).await;
            assert!(
                (8..60).contains(&full.len()),
                "{label}: {} rows",
                full.len()
            );
            assert_pages_match(s, t, &browse, 4).await;
        }
    }
}

const PAGED: &str = "SELECT x, x % 2, CASE WHEN x % 5 = 0 THEN NULL ELSE x % 7 END, \
    CASE WHEN x % 4 = 1 THEN 'b' ELSE 'xAz' END";

#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_browse_pages_like_one_full_run() {
    let series = "WITH RECURSIVE s(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM s WHERE x < 120)";
    let fx = sqlite_fixture(
        &format!(
            "CREATE TABLE p(id INTEGER PRIMARY KEY, k INTEGER, v INTEGER, w TEXT); \
             CREATE INDEX p_v ON p(v); {series} INSERT INTO p {PAGED} FROM s; \
             CREATE TABLE q(id INTEGER PRIMARY KEY DESC, k INTEGER, v INTEGER, w TEXT); \
             INSERT INTO q SELECT * FROM p;"
        ),
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    check_pages(&mut s, &fx.target("p").await, "sqlite").await;
    check_pages(&mut s, &fx.target("q").await, "sqlite union").await;

    let fx = pg_fixture("").await;
    let setup = format!(
        "CREATE TABLE p(id int PRIMARY KEY, k int, v int, w text); \
         INSERT INTO p {PAGED} FROM generate_series(1, 120) x;"
    );
    fx.db.admin().await.batch_execute(&setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    check_pages(&mut s, &fx.target("public", "p").await, "pg").await;

    for (label, fx) in my_fixtures("").await {
        fx.exec("CREATE TABLE p(id INT PRIMARY KEY, k INT, v INT, w VARCHAR(9)) ENGINE=InnoDB")
            .await;
        fx.exec(&format!("INSERT INTO p {series} {PAGED} FROM s"))
            .await;
        let mut s = fx.session(SessionOptions::default()).await;
        check_pages(&mut s, &fx.target("p").await, &label).await;
    }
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

/// Asserts that every spelling in `held` compares by the instant it names. The spellings of one
/// instant share a number, later instants have higher ones, and each row's id is its place here.
async fn check_instants(s: &mut Session, t: &EditTarget, held: &[(u8, &str)]) {
    for (at, value) in held.iter().filter(|(_, value)| value.contains([':', '-'])) {
        for (op, passes) in [
            ("<", (|n, at| n < at) as fn(u8, u8) -> bool),
            ("<=", |n, at| n <= at),
            (">", |n, at| n > at),
            (">=", |n, at| n >= at),
        ] {
            let rows = held
                .iter()
                .enumerate()
                .filter(|(_, (n, _))| passes(*n, *at));
            let want: Vec<String> = rows.map(|(id, _)| id.to_string()).collect();
            let got = ids(s, t, "c", &format!("{op}{value}")).await;
            assert_eq!(got, want.join(","), "{op}{value}");
        }
    }
}

#[tokio::test]
async fn sqlite_compares_the_spellings_of_one_time_alike() {
    // SQLite orders the stored number before every text.
    let dates = [
        (0, "5"),
        (1, "2026-12-27T23:59:59.999999"),
        (2, "2026-12-28"),
        (2, "2026-12-28 00:00"),
        (2, "2026-12-28T00:00:00"),
        (2, "2026-12-28 00:00:00.000"),
        (3, "2026-12-28 00:00:00.5"),
        (3, "2026-12-28T00:00:00.500"),
        (4, "2026-12-28 09:29:59.999"),
        (5, "2026-12-28 09:30"),
        (5, "2026-12-28T09:30"),
        (5, "2026-12-28 09:30:00"),
        (5, "2026-12-28T09:30:00"),
        (5, "2026-12-28 09:30:00.0"),
        (5, "2026-12-28T09:30:00.000"),
        (6, "2026-12-28 09:30:00.001"),
        (7, "2026-12-28T09:30:10"),
        (7, "2026-12-28 09:30:10.0"),
        (8, "2026-12-28 10:00"),
        (8, "2026-12-28T10:00:00"),
        (9, "2026-12-29"),
        (9, "2026-12-29T00:00"),
    ];
    let times = [
        (0, "5"),
        (1, "00:00"),
        (1, "00:00:00"),
        (2, "09:29:59.999"),
        (3, "09:30"),
        (3, "09:30:00"),
        (3, "09:30:00.0"),
        (3, "09:30:00.000"),
        (4, "09:30:00.001"),
        (5, "09:30:20"),
        (5, "09:30:20.0"),
        (6, "20:00"),
        (6, "20:00:00"),
    ];
    for (ty, held) in [
        ("DATETIME", &dates[..]),
        ("DATE", &dates[..]),
        ("TIME", &times[..]),
    ] {
        // The column's affinity makes the one text without a mark a number.
        let rows = held
            .iter()
            .enumerate()
            .map(|(id, (_, v))| format!("({id}, '{v}')"));
        let setup = format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, c {ty}); INSERT INTO t VALUES {}, (99, NULL);",
            rows.collect::<Vec<_>>().join(", ")
        );
        let fx = sqlite_fixture(&setup, "");
        assert_eq!(fx.text("SELECT typeof(c) FROM t WHERE id = 0"), "integer");
        let mut s = fx.session(SessionOptions::default()).await;
        check_instants(&mut s, &fx.target("t").await, held).await;
    }
}
