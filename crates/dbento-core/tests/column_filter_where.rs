//! WHERE texts on MySQL and MariaDB that try to let rows, or a statement of their own, past the
//! column conditions Dbento writes after them, in every mode a session may read them in.
use crate::support::column_filter::{Raw, answer, my_modes, set};
use crate::support::{Cell, my_fixtures, run};
use dbento_core::{
    Browse, BrowseError, ColumnFilter, Keyset, Limits, SessionOptions, Sort, SortValue,
    browse_count_sql, browse_sql,
};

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
            set(&mut s, &format!("SET SESSION sql_mode = '{mode}'")).await;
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
                set(&mut s, &format!("SET SESSION sql_mode = '{mode}'")).await;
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
            set(&mut s, "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'").await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_where_text_that_ends_the_statement_in_some_session_is_refused() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(20), v VARCHAR(9)); \
            INSERT INTO t VALUES (1, 'it''s :)', 'a'), (2, 'b', 'b')";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        for mode in ["", "NO_BACKSLASH_ESCAPES"] {
            let mut s = fx.session(SessionOptions::default()).await;
            set(&mut s, &format!("SET SESSION sql_mode = '{mode}'")).await;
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
                let got = Raw::my(&fx, mode).await.send(&raw).await.rows.len();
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

/// Where a refused text, sent all the same, lets rows past the condition after it in some mode.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Past {
    Everywhere,
    MariaDb,
    /// On no server asked: another version may read it so.
    Nowhere,
}

/// Texts a browse refuses.
const REFUSED: [(&str, Past); 21] = [
    (r"a = 'x\\') OR (b = 'y'", Past::Everywhere),
    (r"a = 'x\') OR (b = 'y'", Past::Everywhere),
    (r"`a\` = 'it\'s') OR (b", Past::Everywhere),
    (r#""a\" = 'it\'s') OR (b"#, Past::Everywhere),
    (r#"a = "x\" ) OR (b = "y""#, Past::Everywhere),
    ("a = 1) OR (\ndelimiter = 2", Past::Everywhere),
    ("[(] = 1) OR (b", Past::MariaDb),
    ("[a]](] = 1) OR (b", Past::MariaDb),
    ("a /*!50000 ) OR (b */", Past::Everywhere),
    ("a /* plain */ /*M! ) OR (b */", Past::MariaDb),
    ("a /*!99999 ( */ ) OR (b", Past::Everywhere),
    ("(a /*!99999 ) */", Past::Nowhere),
    ("a /*! -- */ ( \n */ ) OR (b", Past::Everywhere),
    ("a /*! # */ ( \n */ ) OR (b", Past::Everywhere),
    ("a /*! = '*/ ( /*' */ ) OR (b", Past::Everywhere),
    ("a /*! /* b */ c */", Past::Nowhere),
    ("a /*!99999 '/*' */ ( /* */ ) OR (b", Past::Nowhere),
    ("a /*! + 1 /*/ ( /* */ ) OR (b */", Past::Everywhere),
    (
        "a IN (SELECT /*+ \"*/ ( \" */ 1) ) OR (b /* \" */",
        Past::Nowhere,
    ),
    (
        "a /*! + 'x\\'' */ + ' */ ) OR (b = \"\\'\" /* ' */",
        Past::Everywhere,
    ),
    ("a /* ( */ ) OR (b", Past::Everywhere),
];

/// Texts a browse takes, each of which some server runs in some mode.
const TAKEN: [&str; 14] = [
    r"a = 'it\'s (x)'",
    r"`a\` = 'it\'s'",
    "a = 1 OR\ndelimiter = 2",
    "a /*! AND (b) */",
    "a /*!50000 AND b = ')' */",
    "a /*M!100100 AND (b) */",
    "a /*!*/",
    "a /*! # note\n AND (b) */",
    "a IN (SELECT /*+ BKA(t) */ b FROM t)",
    "a /* it's ( */",
    r"a <> 'it\'s :)'",
    r"a <> '\'(a); '",
    r"a <> '\'; ) '",
    r"a <> '\')/*M!100100 ; '",
];

#[tokio::test(flavor = "multi_thread")]
async fn no_where_text_lets_a_row_past_the_column_condition_after_it() {
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, a VARCHAR(20), b VARCHAR(20), \
              delimiter INT, `a\\` VARCHAR(20), `(` INT, `a](` INT, v VARCHAR(20)); \
            INSERT INTO t VALUES (1, '1', '1', 2, '1', 1, 1, 'x'), (2, 'y', 'y', 2, 'y', 1, 1, 'x'), \
              (3, 'it''s', '1', 2, 'it''s', 1, 1, 'x'), (4, 'x\\\\', 'y', 2, 'x', 1, 1, 'x'), \
              (5, '*/ ( /*', '1', 2, 'x', 1, 1, 'x'), (6, 'it''s (x)', '1', 2, 'x', 1, 1, 'x'), \
              (7, '1', ')', 2, 'x', 1, 1, 'x')";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        let mut servers = Vec::new();
        for mode in my_modes(&label) {
            servers.push((mode, Raw::my(&fx, mode).await));
        }
        for (filter, past) in REFUSED {
            let browse = Browse::new(Some(filter.to_owned()), None)
                .with_columns(vec![ColumnFilter::new("v", "=none")]);
            let built = browse_sql(&t, &browse);
            let refused = [Err(BrowseError::Unbalanced), Err(BrowseError::Unterminated)];
            assert!(refused.contains(&built), "{label} {filter}: {built:?}");
            let sent = format!("SELECT id FROM t\nWHERE (\n{filter}\n)\nAND `v` = 'none'");
            let mut modes = Vec::new();
            for (mode, server) in &mut servers {
                if !server.send(&sent).await.rows.is_empty() {
                    modes.push(*mode);
                }
            }
            let want = match past {
                Past::Everywhere => true,
                Past::MariaDb => label.starts_with("mariadb"),
                Past::Nowhere => false,
            };
            assert_eq!(!modes.is_empty(), want, "{label} {filter}: {modes:?}");
        }
        for filter in TAKEN {
            let browse = Browse::new(Some(filter.to_owned()), None);
            let whole = browse_sql(&t, &browse).unwrap();
            let none = browse.with_columns(vec![ColumnFilter::new("v", "=none")]);
            let none = browse_sql(&t, &none).unwrap();
            let mut ran = 0;
            for (mode, server) in &mut servers {
                ran += server.send(&whole).await.rows.len();
                let sent = server.send(&none).await;
                assert!(sent.rows.is_empty(), "{label} [{mode}] {filter}: {sent:?}");
            }
            assert!(ran > 0, "{label} {filter} runs somewhere");
        }
    }
}

/// Numbers that look random and are the same in every run.
struct Dice(u64);

impl Dice {
    /// One of `of`.
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        self.0 = (self.0.wrapping_mul(6_364_136_223_846_793_005))
            .wrapping_add(1_442_695_040_888_963_407);
        let at = usize::try_from(self.0 >> 33).unwrap() % of.len();
        of[at]
    }

    /// A WHERE text of strings, names and comments that hold each other's marks, true for every row
    /// if it reads as it seems to.
    fn filter(&mut self) -> String {
        const MARKS: [&str; 22] = [
            "'", "''", "\\", "\\'", "\\\"", "\"", "\"\"", "`", "(", ")", ") OR (1", ";", "/*",
            "*/", "/*!", "/*M!", "/*+", "#", "-- ", "\n", "[", "]",
        ];
        const GLUE: [&str; 12] = [
            " OR id > ",
            " OR v <> ",
            " OR ",
            " AND 1 OR ",
            ") OR (1 OR ",
            " /* ' */ OR ",
            " /*! OR */ ",
            " -- '\n OR ",
            " # \"\n OR ",
            " OR `v` <> ",
            " ",
            "\n",
        ];
        let mut text = String::from("1");
        for _ in 0..self.pick(&[1, 2, 2, 3]) {
            text.push_str(self.pick(&GLUE));
            let quote = self.pick(&["'", "'", "'", "\"", "\"", "`", ""]);
            text.push_str(quote);
            for _ in 0..self.pick(&[1, 1, 2, 3, 4]) {
                text.push_str(self.pick(&MARKS));
            }
            text.push_str(quote);
        }
        text
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn no_made_up_where_text_lets_a_row_or_a_statement_past() {
    // No row holds one of these, so whatever the WHERE text says no row passes.
    let typed = [
        "') OR 1=1 -- ",
        "' OR 1=1) -- ",
        "\" OR 1=1) -- ",
        "`v` OR 1=1) -- ",
        "*/ OR 1=1) -- ",
        "\n OR 1=1) -- ",
        "] OR 1=1) -- ",
        ") OR (1=1",
        " OR 1=1); DELETE FROM victim; -- ",
        "'); DELETE FROM victim; -- ",
    ];
    const TEXTS: usize = 400;
    for (label, fx) in my_fixtures("").await {
        let setup = "CREATE TABLE t(id INT PRIMARY KEY, v VARCHAR(20) COLLATE utf8mb4_bin); \
            INSERT INTO t VALUES (1, 'a'), (2, 'b'); \
            CREATE TABLE victim(a INT); INSERT INTO victim VALUES (1), (2)";
        fx.exec(setup).await;
        let t = fx.target("t").await;
        let mut servers = Vec::new();
        for mode in my_modes(&label) {
            servers.push((mode, Raw::my(&fx, mode).await));
        }
        let mut dice = Dice(7);
        let (mut ran, mut leaked) = (0, 0);
        for _ in 0..TEXTS {
            let (filter, text) = (dice.filter(), dice.pick(&typed));
            let browse = Browse::new(Some(filter.clone()), Some(Sort::new("v", false)));
            let columns = vec![ColumnFilter::new(
                "v",
                dice.pick(&["=", ""]).to_owned() + "\"" + text + "\"",
            )];
            // Past every row there is.
            let last = SortValue::Text(format!("\u{10ffff}{text}"));
            let after = Keyset::sorted(last, vec![("id".into(), SortValue::Number("9".into()))]);
            let built = [
                browse_sql(&t, &browse.clone().with_columns(columns)),
                browse_sql(&t, &browse.clone().with_after(after)),
            ];
            for (mode, server) in &mut servers {
                for sql in built.iter().flatten() {
                    let sent = server.send(sql).await;
                    assert!(sent.rows.is_empty(), "{label} [{mode}]\n{sql}\n{sent:?}");
                    ran += usize::from(sent.error.is_none());
                }
                if built[0].is_err() {
                    let sql = format!("SELECT id FROM t\nWHERE (\n{filter}\n)\nAND `v` = 'none'");
                    leaked += usize::from(!server.send(&sql).await.rows.is_empty());
                }
            }
        }
        // The texts are worth asking about: servers run many, and many refused ones do harm.
        assert!(ran > TEXTS / 10, "{label}: {ran}");
        assert!(leaked > TEXTS / 50, "{label}: {leaked}");
        let left = fx.row("SELECT count(*) FROM victim").await;
        assert_eq!(left, [Cell::Text("2".into())], "{label}");
    }
}
