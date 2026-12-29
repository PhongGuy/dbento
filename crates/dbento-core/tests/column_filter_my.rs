//! Column filters on browsed MySQL and MariaDB tables: each type's conditions find the rows a reader
//! of the grid would pick, written in quotes or in hex.
use crate::support::column_filter::{
    LONG_NUMBER, check, check_hostile, hostile_rows, ids, ids_after,
};
use crate::support::my_fixtures;
use crate::support::paging::{assert_pages_match, page_all};
use dbento_core::{Browse, BrowseError, ColumnFilter, FilterTextError, SessionOptions};

const MY: &str = "CREATE TABLE tt (id INT PRIMARY KEY, i TINYINT NULL, u BIGINT UNSIGNED NULL,
  n DECIMAL(20,6) NULL, f FLOAT NULL, d DOUBLE NULL, t VARCHAR(20) COLLATE utf8mb4_bin NULL,
  tg VARCHAR(20) COLLATE utf8mb4_general_ci NULL, tu VARCHAR(20) COLLATE utf8mb4_unicode_ci NULL,
  da DATE NULL, dt DATETIME(2) NULL, tm TIME NULL, y YEAR NULL,
  e ENUM('Sad','it''s','a,b','b\\\\s') NULL, st SET('x','y','z') NULL, j JSON NULL, b BIT(4) NULL,
  vb VARBINARY(4) NULL, bo BOOL NULL) ENGINE=InnoDB;
INSERT INTO tt VALUES
  (1, 5, 18446744073709551615, 0.5, 0.1, 0.1, 'Abc', 'a\\\\b', 'a\\\\b', '2026-12-28',
    '2026-12-28 00:00:00', '-01:30:00', 2026, 'Sad', 'x,z', '{\"a\": 1}', b'0101', X'01', 1),
  (2, 12, 1, 12.5, 16777216, 1e300, 'abd', 'cd', 'cd', '2025-01-01', '2026-12-28 14:30:05.25',
    '14:30:00', 1999, 'it''s', 'y', '[2]', b'0001', X'02', 0),
  (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 'b\\\\s', '', NULL,
    NULL, NULL, NULL);
CREATE TABLE hostile (id INT PRIMARY KEY, t VARCHAR(40) COLLATE utf8mb4_bin NOT NULL) ENGINE=InnoDB;";

#[tokio::test(flavor = "multi_thread")]
async fn mysql_and_mariadb_answer_each_types_filters() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(MY).await;
        fx.exec(&hostile_rows(|h| format!("CONVERT(X'{h}' USING utf8mb4)")))
            .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cases = [
            ("i", "5", "1"),
            ("i", ">=5", "1,2"),
            ("i", "abc", "refused"),
            ("i", "128", "refused"),
            ("u", "18446744073709551615", "1"),
            ("n", ".50", "1"),
            ("f", "0.1", "1"),
            ("f", "=0.1", "1"),
            ("f", "=16777216", "2"),
            ("f", "16777200", "2"),
            ("f", "!=0.1", "2"),
            ("d", "0.1", "1"),
            ("d", "1e300", "2"),
            ("t", "Ab", "1"),
            ("t", "=abc", ""),
            ("tg", "=A\\B", "1"),
            ("tg", "\\", "1"),
            ("tu", "=A\\B", "1"),
            ("tu", "\\", "1"),
            ("da", "2026-12", "1"),
            ("da", ">=2025-1-1", "1,2"),
            ("da", ">=abc", "refused"),
            ("dt", "=2026-12-28", "1"),
            ("dt", ">2026-12-28 14:30", "2"),
            ("tm", "=-1:30", "1"),
            ("tm", "14:3", "2"),
            ("y", "=2026", "1"),
            ("e", "=sad", "1"),
            ("e", "=it's", "2"),
            ("e", "=b\\s", "3"),
            ("e", "!=Sad", "2,3"),
            ("e", "=nope", "refused"),
            ("st", "=z,x", "1"),
            ("st", "=\"\"", "3"),
            ("st", "z", "1"),
            ("j", "\"a\"", "1"),
            // MariaDB's JSON is a longtext, which compares as text.
            (
                "j",
                "=1",
                if label.contains("maria") {
                    ""
                } else {
                    "refused"
                },
            ),
            ("b", "5", "refused"),
            ("b", "null", "3"),
            ("vb", "!null", "1,2"),
            ("bo", "1", "1"),
            ("bo", "true", "refused"),
            ("i", LONG_NUMBER, "refused"),
            ("t", "a\0b", "refused"),
        ];
        check(&mut s, &fx.target("tt").await, &label, &cases).await;
        check_hostile(&mut s, &fx.target("hostile").await, &label).await;
    }
}

const MARIADB: &str = "CREATE TABLE ad (id INT PRIMARY KEY, i4 INET4 NULL, i6 INET6 NULL, u UUID NULL) \
  ENGINE=InnoDB;
INSERT INTO ad VALUES
  (1, '10.0.0.1', '::1', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'),
  (2, '10.0.0.2', '::ffff:10.0.0.1', '00000000-0000-0000-0000-000000000000'), (3, NULL, '::', NULL);";

#[tokio::test(flavor = "multi_thread")]
async fn mariadb_answers_its_own_types_filters() {
    let mut ran = false;
    for (label, fx) in my_fixtures("").await {
        if !label.contains("maria") {
            continue;
        }
        ran = true;
        fx.exec(MARIADB).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cases = [
            ("i4", "=10.0.0.1", "1"),
            ("i4", "0.2", "2"),
            ("i4", "=::1", "refused"),
            ("i6", "=::1", "1"),
            ("i6", "=10.0.0.1", "2"),
            ("i6", "=abc", "refused"),
            ("u", "=A0EEBC999C0B4EF8BB6D6BB9BD380A11", "1"),
            ("u", "a0ee", "1"),
            ("u", "=abc", "refused"),
        ];
        check(&mut s, &fx.target("ad").await, &label, &cases).await;
    }
    assert!(ran, "the matrix has a MariaDB");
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
