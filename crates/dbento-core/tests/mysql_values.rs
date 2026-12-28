//! What goes to a MySQL server and what comes back: scripts, literals, values and counts.
use crate::support::paging::{assert_pages_match, typed_rows};
use crate::support::{Cell, my_fixtures, run, text};
use dbento_core::{
    Browse, CellRef, ColumnSource, Engine, Limits, SessionOptions, Sort, SortValue, browse_sql,
    key_filter, quote_literal,
};
use mysql_async::prelude::*;

#[test]
fn mysql_literals_quote_for_either_backslash_mode() {
    assert_eq!(quote_literal(Engine::Mysql, "it's"), "'it''s'");
    assert_eq!(quote_literal(Engine::Mysql, "a\\b"), "_utf8mb4 X'615c62'");
    assert_eq!(quote_literal(Engine::Mysql, "a\0b"), "_utf8mb4 X'610062'");
}

#[tokio::test]
async fn quoted_literals_read_back_under_both_backslash_modes() {
    for (label, fx) in my_fixtures("").await {
        for mode in ["", "NO_BACKSLASH_ESCAPES"] {
            let mut s = fx.session(SessionOptions::default()).await;
            run(
                &mut s,
                &format!("SET SESSION sql_mode = '{mode}'"),
                Limits::default(),
            )
            .await
            .remove(0)
            .unwrap();
            for value in ["it's", "a\\b", "é\\\n'"] {
                let sql = format!("SELECT {} AS v", quote_literal(Engine::Mysql, value));
                let ran = run(&mut s, &sql, Limits::default())
                    .await
                    .remove(0)
                    .unwrap();
                assert_eq!(ran.rows, vec![vec![text(value)]], "{label} {mode:?}: {sql}");
            }
        }
    }
}

// A backslash text takes the column's collation, as a plain quoted text does.
#[tokio::test(flavor = "multi_thread")]
async fn a_backslash_compares_in_every_collation() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE TABLE bs (g VARCHAR(9) CHARACTER SET utf8mb4 COLLATE utf8mb4_general_ci, \
             u VARCHAR(9) CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci, \
             b VARCHAR(9) CHARACTER SET utf8mb4 COLLATE utf8mb4_bin, \
             l VARCHAR(9) CHARACTER SET latin1)",
        )
        .await;
        let text = quote_literal(Engine::Mysql, "a\\b");
        fx.exec(&format!(
            "INSERT INTO bs VALUES ({text}, {text}, {text}, {text})"
        ))
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        for column in ["g", "u", "b", "l"] {
            for op in ["=", "LIKE"] {
                let escape = if op == "LIKE" { " ESCAPE '!'" } else { "" };
                let sql = format!("SELECT {column} FROM bs WHERE {column} {op} {text}{escape}");
                let rows = typed_rows(&mut s, &sql, None).await;
                assert_eq!(rows.len(), 1, "{label}: {sql}");
            }
        }
    }
}

// A filter may hold no NUL, so a text with one is written as hex: the row is found by its key, as a
// re-read or a foreign key hop asks for it, and a sorted browse pages past it.
#[tokio::test(flavor = "multi_thread")]
async fn a_text_with_a_nul_finds_its_row_and_pages() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE TABLE nul (k VARCHAR(9) COLLATE utf8mb4_bin PRIMARY KEY, \
             v VARCHAR(9) COLLATE utf8mb4_bin, g VARCHAR(9)); \
             INSERT INTO nul VALUES (X'610062', X'610062', X'610062'), \
             (X'61005c62', X'61005c62', X'780061'), ('ac', X'6100', 'y'), ('b', X'610063', 'z')",
        )
        .await;
        let t = fx.target("nul").await;
        let mut s = fx.session(SessionOptions::default()).await;
        for (column, value) in [("k", "a\0b"), ("k", "a\0\\b"), ("g", "a\0b")] {
            let key = [(column.to_owned(), SortValue::Text(value.to_owned()))];
            let browse = Browse::new(key_filter(Engine::Mysql, &key), None);
            let rows = typed_rows(&mut s, &browse_sql(&t, &browse).unwrap(), None).await;
            let found = rows[0].iter().any(|c| c.cell == text(value));
            assert_eq!(
                (rows.len(), found),
                (1, true),
                "{label}: {column} {value:?}"
            );
        }
        assert_pages_match(&mut s, &t, &Browse::default(), 1).await;
        // A sorted cursor still refuses a backslash, so its row stays out of this one.
        let sort = |descending| Some(Sort::new("v", descending));
        for descending in [false, true] {
            let browse = Browse::new(
                Some("k <> _utf8mb4 X'61005c62'".to_owned()),
                sort(descending),
            );
            assert_pages_match(&mut s, &t, &browse, 1).await;
        }
    }
}

#[tokio::test]
async fn a_delimiter_script_creates_and_calls_a_procedure() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let sql = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1 AS a; SELECT 2 AS b; END //\nDELIMITER ;\nCALL p();\nSELECT 3 AS c";
        let ran: Vec<_> = run(&mut s, sql, Limits::default())
            .await
            .into_iter()
            .map(|r| r.unwrap())
            .collect();
        let sent: Vec<&str> = ran.iter().map(|r| r.sql.as_str()).collect();
        assert_eq!(
            sent,
            [
                "CREATE PROCEDURE p() BEGIN SELECT 1 AS a; SELECT 2 AS b; END",
                "CALL p()",
                "SELECT 3 AS c"
            ],
            "{label}"
        );
        assert_eq!(ran[1].rows, vec![vec![text("1")]], "{label}");
        assert_eq!(ran[2].rows, vec![vec![text("3")]], "{label}");
    }
}

#[tokio::test]
async fn values_arrive_as_the_servers_text_or_bytes_with_their_types() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await
            .query_drop("CREATE TABLE v_t (id INT PRIMARY KEY, u BIGINT UNSIGNED, b VARBINARY(4), t VARCHAR(5)); \
                         INSERT INTO v_t VALUES (1, 18446744073709551615, X'616263', 'é'), (2, NULL, X'00FF', NULL)")
            .await
            .unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let sql = "SELECT id, u, b, t, 'lit' AS x FROM v_t ORDER BY id";
        let ran = run(&mut s, sql, Limits::default()).await.remove(0).unwrap();
        let types: Vec<(&str, &str)> = ran
            .columns
            .iter()
            .map(|(n, t)| (n.as_str(), t.as_str()))
            .collect();
        assert_eq!(
            types,
            [
                ("id", "INT"),
                ("u", "BIGINT UNSIGNED"),
                ("b", "VARBINARY"),
                ("t", "VARCHAR"),
                ("x", "VARCHAR")
            ],
            "{label}"
        );
        assert_eq!(
            ran.rows,
            vec![
                vec![
                    text("1"),
                    text("18446744073709551615"),
                    Cell::Bytes(b"abc".to_vec()),
                    text("é"),
                    text("lit")
                ],
                vec![
                    text("2"),
                    Cell::Null,
                    Cell::Bytes(vec![0, 255]),
                    Cell::Null,
                    text("lit")
                ],
            ],
            "{label}"
        );
        // Sources and the number bit, from one batch; the unread rest is drained later.
        let mut script = s.script(sql);
        let stream = &mut script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(Limits::default())
            .await
            .unwrap();
        let cols = stream.columns().to_vec();
        assert!(
            matches!(cols[0].source(), Some(ColumnSource::Mysql { schema, table, column, .. })
                if schema == fx.db.database() && table == "v_t" && column == "id"),
            "{label}: {:?}",
            cols[0].source()
        );
        assert_eq!(cols[4].source(), None, "{label}");
        let batch = stream.next_batch().await.unwrap().unwrap();
        assert_eq!(batch.cell(0, 0), CellRef::Text("1"));
        assert!(
            batch.is_number(0, 0) && batch.is_number(0, 1) && !batch.is_number(0, 3),
            "{label}"
        );
    }
}

#[tokio::test]
async fn bytes_that_are_not_utf8_arrive_as_bytes_never_null_or_lossy() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        // With no result conversion the server sends the latin1 column's raw bytes, C3 28.
        let sql = "SET character_set_results = NULL; SELECT CAST(X'C328' AS CHAR CHARACTER SET latin1) AS l1";
        let ran = run(&mut s, sql, Limits::default()).await.remove(1).unwrap();
        assert_eq!(
            ran.rows,
            vec![vec![Cell::Bytes(vec![0xc3, 0x28])]],
            "{label}"
        );
    }
}

#[tokio::test]
async fn statements_without_rows_report_what_they_changed() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let sql = "CREATE TABLE r_t (a INT); INSERT INTO r_t VALUES (1), (2), (3); UPDATE r_t SET a = a; \
                   # none match\nDELETE FROM r_t WHERE a > 9";
        let affected: Vec<Option<u64>> = run(&mut s, sql, Limits::default())
            .await
            .into_iter()
            .map(|r| r.unwrap().outcome.rows_affected)
            .collect();
        assert_eq!(affected, [None, Some(3), Some(3), Some(0)], "{label}");
        assert!(!s.settings_changed(), "{label}");
        run(&mut s, "-- a variable\nSET @x = 1", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert!(s.settings_changed(), "{label}");
        let mut v = fx.session(SessionOptions::default()).await;
        run(&mut v, "/*!40101 SET NAMES utf8mb4 */", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert!(v.settings_changed(), "{label}: a versioned SET");
    }
}

#[tokio::test]
async fn a_use_marks_the_session_bare_or_versioned() {
    for (label, fx) in my_fixtures("").await {
        // Switch to the fixture's own database so the test holds whatever it is named.
        let mut s = fx.session(SessionOptions::default()).await;
        let db = run(&mut s, "SELECT DATABASE() AS d", Limits::default())
            .await
            .remove(0)
            .unwrap()
            .rows
            .remove(0)
            .remove(0);
        let Cell::Text(db) = db else {
            panic!("{label}: DATABASE() gave {db:?}")
        };
        run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert!(!s.settings_changed(), "{label}: a plain SELECT");
        run(&mut s, &format!("USE `{db}`"), Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert!(s.settings_changed(), "{label}: USE");
        assert_eq!(s.current_database().await, None, "{label}: USE of its own");
        run(&mut s, "USE information_schema", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(
            s.current_database().await.as_deref(),
            Some("information_schema"),
            "{label}: USE of another"
        );
        let mut v = fx.session(SessionOptions::default()).await;
        run(
            &mut v,
            &format!("/*!40101 USE `{db}` */"),
            Limits::default(),
        )
        .await
        .remove(0)
        .unwrap();
        assert!(v.settings_changed(), "{label}: a versioned USE");
    }
}
