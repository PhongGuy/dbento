//! Column filters on browsed tables, run on real databases: they find the rows a reader of the
//! grid would pick.
use crate::support::paging::{Typed, assert_pages_match, page_all, typed_rows};
use crate::support::{Cell, MyFixture, my_fixtures, pg_fixture, run, sqlite_fixture};
use dbento_core::{
    Browse, BrowseError, ColumnFilter, EditTarget, FilterTextError, Limits, Session,
    SessionOptions, Sort, browse_count_sql, browse_sql,
};

/// The ids, comma separated and in order, of the rows that pass `text` on `column`.
async fn ids(s: &mut Session, t: &EditTarget, column: &str, text: &str) -> String {
    ids_after(s, t, None, column, text).await
}

/// The same behind the WHERE text `filter`.
async fn ids_after(
    s: &mut Session,
    t: &EditTarget,
    filter: Option<&str>,
    column: &str,
    text: &str,
) -> String {
    let browse = Browse::new(filter.map(str::to_owned), Some(Sort::new("id", false)))
        .with_columns(vec![ColumnFilter::new(column, text)]);
    let rows = typed_rows(s, &browse_sql(t, &browse).unwrap(), None).await;
    let count = typed_rows(s, &browse_count_sql(t, &browse).unwrap(), None).await;
    assert_eq!(
        count[0][0].cell,
        Cell::Text(rows.len().to_string()),
        "the count of {column} {text}"
    );
    let id = |row: &Vec<Typed>| {
        let Cell::Text(id) = &row[0].cell else {
            panic!("{column} {text}: the id is {:?}", row[0].cell);
        };
        id.clone()
    };
    rows.iter().map(id).collect::<Vec<_>>().join(",")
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

#[tokio::test(flavor = "multi_thread")]
async fn mysql_compares_a_long_plain_number_by_its_value() {
    let zeros = |n: usize| "0".repeat(n);
    for (label, fx) in my_fixtures("").await {
        let nines = "9".repeat(65);
        let setup = format!(
            "CREATE TABLE t(id INT PRIMARY KEY, d DOUBLE, n DECIMAL(65,0), m DECIMAL(65,30), i INT); \
             INSERT INTO t VALUES (1, 1e100, {nines}, 0.5, 5), (2, 1e-90, 1, 2, 6), \
               (3, 0, 0, 0, 0), (4, -1e100, -{nines}, -0.5, -5)"
        );
        fx.exec(&setup).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let t = fx.target("t").await;
        for (column, text, want) in [
            ("d", format!("=1{}", zeros(100)), "1"),
            ("d", format!("1{}", zeros(100)), "1"),
            ("d", format!("<1{}", zeros(100)), "2,3,4"),
            ("d", format!("<=-1{}", zeros(100)), "4"),
            ("d", format!("=0.{}1", zeros(89)), "2"),
            ("n", format!("={nines}"), "1"),
            ("n", format!("<=-{nines}"), "4"),
            ("n", format!("<1{}", zeros(64)), "2,3,4"),
            ("m", format!("=0.5{}", zeros(63)), "1"),
            ("m", format!("=0.5{}1", zeros(62)), ""),
            ("i", format!("={}5", zeros(100)), "1"),
        ] {
            let got = ids(&mut s, &t, column, &text).await;
            assert_eq!(got, want, "{label} {column} {text}");
        }
        for (column, text) in [
            ("n", format!("=1{}", zeros(90))),
            ("n", format!("<1{}", zeros(65))),
            ("m", format!("=0.5{}1", zeros(90))),
        ] {
            let refused = t.check_column_filter(&ColumnFilter::new(column, &text));
            let reason = FilterTextError::OutOfRange;
            let column = column.to_owned();
            assert_eq!(
                refused,
                Err(BrowseError::ColumnFilter { column, reason }),
                "{label} {text}"
            );
        }
        s.close().await.unwrap();
    }
}

/// True for every row by default, and a string left open where a backslash is plain text, so each
/// text after it is written in hex.
const OPEN: &str = r"id > 0 OR 'it\'s' = 'x'";

#[tokio::test(flavor = "multi_thread")]
async fn mysql_compares_a_hex_value_as_it_compares_the_quoted_one() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, d DATE, t TIME(2), y YEAR, dt DATETIME(6), \
              ts TIMESTAMP NULL, e ENUM('b','a','c d'), s SET('x','y','z'), v VARCHAR(20), \
              l VARCHAR(20) CHARACTER SET latin1, j JSON, f FLOAT, n DECIMAL(9,2)); \
            INSERT INTO t VALUES \
            (1, '2026-01-02', '-10:00', 2001, '2026-01-02 03:04:05.25', '2026-01-02 03:04:05', \
              'b', 'x', 'a', 'a', '1', 0.1, 1.5), \
            (2, '2026-12-28', '09:30:00.5', 2026, '2026-12-28 09:30', '2026-12-28 09:30', \
              'a', 'x,z', 'B', '\u{e9}', '[\"a\"]', 0.25, 9), \
            (3, '2027-02-03', '100:00', 2155, '2027-02-03 00:00', '2027-02-03 00:00', \
              'c d', '', 'c', 'Z', '\"b\"', -0.1, 10), \
            (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);";
        fx.exec(setup).await;
        let mut cases = vec![
            ("d", "2026-12-28", "2"),
            ("t", "09:30:00.5", "2"),
            ("t", "-10:00", "1"),
            ("y", "2026", "2"),
            ("dt", "2026-12-28 09:30", "2"),
            ("dt", "2026-01-02T03:04:05.25", "1"),
            ("ts", "2026-12-28 09:30:00", "2"),
            ("e", "a", "2"),
            ("e", "C D", "3"),
            ("s", "z,x", "2"),
            ("s", "\"\"", "3"),
            ("v", "b", "2"),
            ("l", "\u{e9}", "2"),
            ("f", "0.1", "1"),
            ("f", "-0.1", "3"),
            ("n", "9", "2"),
        ];
        let maria = label.starts_with("mariadb");
        if maria {
            let add = "ALTER TABLE t ADD u UUID, ADD i4 INET4, ADD i6 INET6; \
                UPDATE t SET u = '00000000-0000-1000-8000-000000000001', i4 = '9.0.0.1', \
                  i6 = '::1' WHERE id = 1; \
                UPDATE t SET u = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', i4 = '10.0.0.1', \
                  i6 = '::ffff:10.0.0.1' WHERE id = 2; \
                UPDATE t SET u = 'ffffffff-0000-4000-8000-000000000001', i4 = '200.0.0.1', \
                  i6 = 'fe80::1' WHERE id = 3;";
            fx.exec(add).await;
            cases.extend([
                ("u", "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11", "2"),
                ("i4", "10.0.0.1", "2"),
                ("i6", "fe80::1", "3"),
                ("i6", "::ffff:10.0.0.1", "2"),
                ("i6", "10.0.0.1", "2"),
            ]);
        }
        let mut s = fx.session(SessionOptions::default()).await;
        let t = fx.target("t").await;
        for (column, value, want) in cases {
            let ops: &[&str] = match column {
                "e" | "s" => &["=", "!="],
                _ => &["=", "!=", ">", ">=", "<", "<="],
            };
            for op in ops {
                let text = format!("{op}{value}");
                let quoted = ids(&mut s, &t, column, &text).await;
                let hex = ids_after(&mut s, &t, Some(OPEN), column, &text).await;
                assert_eq!(hex, quoted, "{label} {column} {text}");
                if *op == "=" {
                    assert_eq!(quoted, want, "{label} {column} {text}");
                }
            }
        }
        let mut searches = vec![
            ("d", "2026-", "1,2"),
            ("t", "00:00", "1,3"),
            ("y", "20", "1,2"),
            ("dt", "09:3", "2"),
            ("e", "D", "3"),
            ("s", "z", "2"),
            ("v", "b", "2"),
            ("l", "\u{e9}", "2"),
            ("j", "a", "2"),
            ("f", "0.1", "1,3"),
        ];
        if maria {
            searches.extend([
                ("u", "bb6d", "2"),
                ("i4", "0.0.1", "1,2,3"),
                ("i6", "fe8", "3"),
            ]);
        }
        for (column, text, want) in searches {
            for filter in [None, Some(OPEN)] {
                let got = ids_after(&mut s, &t, filter, column, text).await;
                assert_eq!(
                    got, want,
                    "{label} {column} contains {text} after {filter:?}"
                );
            }
        }
        // The cursor's values are hex behind such a text too.
        let mut sorts = vec!["d", "t", "y", "dt", "ts", "v", "l", "n"];
        if maria {
            sorts.extend(["u", "i4", "i6"]);
        }
        page_all(&mut s, &t, &sorts, OPEN, 1, &label).await;
        s.close().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_keys_of_every_type_page_behind_an_open_where_text() {
    for (label, fx) in my_fixtures("").await {
        let mut keys = vec![
            ("DATE", ["2026-01-02", "2026-12-28", "2027-02-03"]),
            ("TIME", ["-10:00:00", "09:30:00", "100:00:00"]),
            ("YEAR", ["2001", "2026", "2155"]),
            (
                "DATETIME",
                [
                    "2026-01-02 03:04:05",
                    "2026-12-28 09:30:00",
                    "2027-02-03 00:00:00",
                ],
            ),
            ("DOUBLE", ["-2.5", "9", "10"]),
            ("VARCHAR(9)", ["a", "B", "it''s"]),
        ];
        if label.starts_with("mariadb") {
            keys.push(("INET6", ["::1", "::ffff:10.0.0.1", "fe80::1"]));
        }
        let mut s = fx.session(SessionOptions::default()).await;
        for (n, (ty, [a, b, c])) in keys.into_iter().enumerate() {
            let setup = format!(
                "CREATE TABLE k{n}(k {ty} PRIMARY KEY, id INT); \
                 INSERT INTO k{n} VALUES ('{a}', 1), ('{b}', 2), ('{c}', 3)"
            );
            fx.exec(&setup).await;
            let t = fx.target(&format!("k{n}")).await;
            for filter in [None, Some(OPEN.to_owned())] {
                assert_pages_match(&mut s, &t, &Browse::new(filter, None), 1).await;
            }
        }
        s.close().await.unwrap();
    }
}

/// The first cell of each row `sql` returns, or the message the server refuses it with.
async fn answer(s: &mut Session, sql: &str) -> Result<String, String> {
    let ran = run(s, sql, Limits::default()).await.remove(0);
    let ran = ran.map_err(|e| e.to_string())?;
    let first = |row: &Vec<Cell>| match &row[0] {
        Cell::Text(id) => id.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("the id is {other:?}"),
    };
    Ok(ran.rows.iter().map(first).collect::<Vec<_>>().join(","))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_typed_text_stays_text_behind_a_where_text_the_session_reads_as_open() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(20), v VARCHAR(40)); \
            INSERT INTO t VALUES (1, 'it''s', 'x OR 1=1 -- y'), (2, 'it''s', 'x'') OR 1=1 -- y'), \
              (3, 'it''s', 'z'), (4, 'other', 'x OR 1=1 -- y'), (5, '''', ' OR 1=1) -- ')";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        // Written the usual way a value can run as SQL, which shows what the hex prevents.
        let leaks =
            "SELECT id FROM t\nWHERE (\nname = '\\''\n)\nAND v = ' OR 1=1) -- '\nORDER BY id";
        for (mode, escapes) in [("", true), ("NO_BACKSLASH_ESCAPES", false)] {
            let mut s = fx.session(SessionOptions::default()).await;
            let set = format!("SET SESSION sql_mode = '{mode}'");
            run(&mut s, &set, Limits::default())
                .await
                .remove(0)
                .unwrap();
            for (filter, text, want) in [
                (r"name = 'it\'s'", "\" OR 1=1 -- \"", "1,2"),
                (r"name = 'it\'s'", "\"') OR 1=1 -- \"", "2"),
                (r"name = '\''", "=\" OR 1=1) -- \"", "5"),
            ] {
                let browse = Browse::new(Some(filter.to_owned()), Some(Sort::new("id", false)))
                    .with_columns(vec![ColumnFilter::new("v", text)]);
                let rows = answer(&mut s, &browse_sql(&t, &browse).unwrap()).await;
                let count = answer(&mut s, &browse_count_sql(&t, &browse).unwrap()).await;
                if escapes {
                    assert_eq!(rows.as_deref(), Ok(want), "{label} {text}");
                    let counted = want.split(',').count().to_string();
                    assert_eq!(count, Ok(counted), "{label} {text}");
                } else {
                    for refused in [rows, count] {
                        let e = refused.expect_err("the string is open");
                        assert!(e.contains("syntax"), "{label} {text}: {e}");
                    }
                }
            }
            let want = if escapes { "5" } else { "1,2,3,4,5" };
            assert_eq!(
                answer(&mut s, leaks).await.as_deref(),
                Ok(want),
                "{label} [{mode}]"
            );
            s.close().await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whatever_a_where_text_leaves_open_the_server_refuses_the_browse() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(20), v VARCHAR(40)); \
            INSERT INTO t VALUES (1, 'a', 'x OR 1=1 -- y'), (2, 'a', 'z')";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        // Each text and the mode that reads it as left open: by a quote, a backtick, a comment.
        let mut cases = vec![
            (r#"name <> "it\"s""#, "ANSI_QUOTES"),
            (r#"name <> "it\"s""#, "NO_BACKSLASH_ESCAPES"),
            (r"name <> '\'`'", "NO_BACKSLASH_ESCAPES"),
            (r"name <> '\'/*'", "NO_BACKSLASH_ESCAPES"),
        ];
        if label.starts_with("mariadb") {
            cases.push((r#"name <> "\"[""#, "MSSQL"));
        }
        for (filter, open_in) in cases {
            let browse = Browse::new(Some(filter.to_owned()), None)
                .with_columns(vec![ColumnFilter::new("v", "\" OR 1=1 -- \"")]);
            let sql = browse_sql(&t, &browse).unwrap();
            for mode in ["", open_in] {
                let mut s = fx.session(SessionOptions::default()).await;
                let set = format!("SET SESSION sql_mode = '{mode}'");
                run(&mut s, &set, Limits::default())
                    .await
                    .remove(0)
                    .unwrap();
                let got = answer(&mut s, &sql).await;
                if mode.is_empty() {
                    assert_eq!(got.as_deref(), Ok("1"), "{label} {filter}");
                } else {
                    let e = got.expect_err("the text is open");
                    assert!(e.contains("syntax"), "{label} [{mode}] {filter}: {e}");
                }
                s.close().await.unwrap();
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_column_name_never_runs_as_a_statement_of_its_own() {
    // In this session each text ends inside a backtick, which the name's own would close.
    let pairs = [
        (r"'\'' <> '+(SELECT 1 `'", ")); DELETE FROM victim;x"),
        (r"id = '\' OR @`'", ") ; DELETE FROM victim;"),
    ];
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE victim(a INT); INSERT INTO victim VALUES (1), (2)";
        fx.exec(setup).await;
        for (n, (filter, name)) in pairs.into_iter().enumerate() {
            let setup = format!(
                "CREATE TABLE t{n}(id INT PRIMARY KEY, `{name}` INT); INSERT INTO t{n} VALUES (1, 1)"
            );
            fx.exec(&setup).await;
            let t = fx.target(&format!("t{n}")).await;
            let mut s = fx.session(SessionOptions::default()).await;
            let set = "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'";
            run(&mut s, set, Limits::default()).await.remove(0).unwrap();
            let browse = Browse::new(Some(filter.into()), None)
                .with_columns(vec![ColumnFilter::new(name, "=1")]);
            let built = browse_sql(&t, &browse);
            if let Ok(sql) = &built {
                run(&mut s, sql, Limits::default()).await;
            }
            s.close().await.unwrap();
            let left = fx.row("SELECT count(*) FROM victim").await;
            assert_eq!(left, [Cell::Text("2".into())], "{label}: {built:?}");
            assert_eq!(built, Err(BrowseError::Unterminated), "{label}");
        }
    }
}

/// How many rows the server sends for `sql` in a session with `mode`, before an error if one ends
/// it. Asked past Dbento, which shows only the error.
async fn rows_sent(fx: &MyFixture, mode: &str, sql: &str) -> usize {
    use mysql_async::prelude::Queryable;
    let mut conn = fx.db.admin().await;
    let set = format!("SET SESSION sql_mode = '{mode}'");
    conn.query_drop(set).await.unwrap();
    let mut rows = 0;
    if let Ok(mut result) = conn.query_iter(sql).await {
        while let Ok(Some(_)) = result.next().await {
            rows += 1;
        }
    }
    rows
}

#[tokio::test(flavor = "multi_thread")]
async fn a_where_text_that_ends_the_statement_in_some_session_is_refused() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(20), v VARCHAR(9)); \
            INSERT INTO t VALUES (1, 'it''s :)', 'a'), (2, 'b', 'b')";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        for mode in ["", "NO_BACKSLASH_ESCAPES"] {
            let mut s = fx.session(SessionOptions::default()).await;
            let set = format!("SET SESSION sql_mode = '{mode}'");
            run(&mut s, &set, Limits::default())
                .await
                .remove(0)
                .unwrap();
            // Sent all the same, the first text runs without the condition after it. An open
            // comment keeps the server from ending the statement, even one it runs.
            for (filter, ends) in [
                (r"name <> '\'); '", true),
                (r"name <> '\'/*!) ; '", false),
                (r"name <> '\') /*! ; '", false),
                (r"name <> '\') /*! ; */ '", false),
            ] {
                let raw = format!("SELECT id FROM t\nWHERE (\n{filter}\n)\nAND v = 'none'");
                let want = if ends && !mode.is_empty() { 2 } else { 0 };
                let got = rows_sent(&fx, mode, &raw).await;
                assert_eq!(got, want, "{label} [{mode}] {filter}");
                let browse = Browse::new(Some(filter.to_owned()), None)
                    .with_columns(vec![ColumnFilter::new("v", "=none")]);
                let built = browse_sql(&t, &browse);
                if ends {
                    assert_eq!(built, Err(BrowseError::Unbalanced), "{label} {filter}");
                } else {
                    let got = answer(&mut s, &built.unwrap()).await;
                    assert_eq!(got.is_ok(), mode.is_empty(), "{label} {filter}: {got:?}");
                }
            }
            let smile = Browse::new(Some(r"name = 'it\'s :)'".into()), None)
                .with_columns(vec![ColumnFilter::new("v", "=a")]);
            let got = answer(&mut s, &browse_sql(&t, &smile).unwrap()).await;
            if mode.is_empty() {
                assert_eq!(got.as_deref(), Ok("1"), "{label}");
            } else {
                assert!(got.is_err(), "{label}: {got:?}");
            }
            s.close().await.unwrap();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mysql_finds_an_invalid_enum_value_by_the_empty_text_it_shows() {
    for (label, fx) in my_fixtures("").await {
        let setup = "SET SESSION sql_mode = ''; \
            CREATE TABLE t(id INT PRIMARY KEY, e ENUM('a','b')); \
            INSERT INTO t VALUES (1, 'a'), (2, 'nope'), (3, NULL)";
        fx.exec(setup).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let t = fx.target("t").await;
        assert_eq!(ids(&mut s, &t, "e", "=\"\"").await, "2", "{label}");
        assert_eq!(ids(&mut s, &t, "e", "!=\"\"").await, "1", "{label}");
        s.close().await.unwrap();
    }
}
