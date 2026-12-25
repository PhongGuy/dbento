#![cfg(feature = "duckdb")]
use crate::support;
use crate::support::{Cell, duckdb_fixture, run, text};
use dbento_core::{ConnectError, Engine, ExecuteError, Limits, SessionOptions};

#[tokio::test]
async fn a_script_creates_inserts_and_selects() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(s.engine(), Engine::Duckdb);
    assert!(!s.is_read_only() && s.server().is_none());
    let sql = "CREATE TABLE t(a INTEGER, b VARCHAR); INSERT INTO t VALUES (1, 'x'), (2, NULL); SELECT a, b FROM t ORDER BY a";
    let results: Vec<_> = run(&mut s, sql, Limits::default())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].sql, "CREATE TABLE t(a INTEGER, b VARCHAR);");
    assert!(results[0].columns.is_empty() && results[0].outcome.rows_affected.is_none());
    assert!(results[1].columns.is_empty());
    assert_eq!(results[1].outcome.rows_affected, Some(2));
    assert_eq!(
        results[2].columns,
        [
            ("a".to_owned(), "INTEGER".to_owned()),
            ("b".to_owned(), "VARCHAR".to_owned())
        ]
    );
    assert_eq!(
        results[2].rows,
        [vec![text("1"), text("x")], vec![text("2"), Cell::Null]]
    );
    assert_eq!(
        (results[2].outcome.rows, results[2].outcome.truncated),
        (2, false)
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn status_results_count_rows_and_returning_streams_them() {
    let fx = duckdb_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2), (3)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "UPDATE t SET a = a * 10 WHERE a > 1; DELETE FROM t WHERE a = 1; INSERT INTO t VALUES (7) RETURNING a";
    let r: Vec<_> = run(&mut s, sql, Limits::default())
        .await
        .into_iter()
        .map(Result::unwrap)
        .collect();
    assert_eq!(r[0].outcome.rows_affected, Some(2));
    assert_eq!(r[1].outcome.rows_affected, Some(1));
    assert_eq!(r[2].columns, [("a".to_owned(), "INTEGER".to_owned())]);
    assert_eq!(r[2].rows, [vec![text("7")]]);
    assert_eq!(r[2].outcome.rows_affected, None);
    assert!(!s.settings_changed());
    let r = run(&mut s, "SET threads = 2", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert!(r.columns.is_empty() && r.outcome.rows_affected.is_none());
    assert!(s.settings_changed());
}

#[tokio::test]
async fn a_failing_statement_ends_the_script_with_duckdbs_text() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run(
        &mut s,
        "SELECT 1; SELECT * FROM nope; SELECT 3",
        Limits::default(),
    )
    .await;
    assert_eq!(r.len(), 2);
    match &r[1] {
        Err(ExecuteError::Database { code, message, .. }) => {
            assert_eq!(code, "Catalog");
            assert!(
                message.contains("nope") && !message.starts_with("Catalog Error"),
                "{message}"
            );
        }
        other => panic!("{:?}", other.as_ref().err()),
    }
    assert_eq!(
        run(&mut s, "SELECT 4", Limits::default())
            .await
            .remove(0)
            .unwrap()
            .rows,
        [vec![text("4")]]
    );
}

#[tokio::test]
async fn statements_run_one_at_a_time_so_a_skipped_one_never_runs() {
    let fx = duckdb_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    {
        let mut script = s.script("INSERT INTO t VALUES (1); SELECT count(*) FROM t");
        let mut first = script.next().await.unwrap().unwrap();
        assert_eq!(first.sql(), "INSERT INTO t VALUES (1);");
        assert!(!first.is_last().await);
        first.skip();
        let mut second = script.next().await.unwrap().unwrap();
        assert!(second.is_last().await);
        let ran = support::collect(second, Limits::default()).await.unwrap();
        assert_eq!(ran.rows, [vec![text("0")]]);
        assert!(script.next().await.is_none());
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn an_undecodable_column_fails_before_any_row_and_names_the_cast() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    match run(
        &mut s,
        "SELECT 1 AS n, TIMETZ '12:00:00+02' AS l",
        Limits::default(),
    )
    .await
    .remove(0)
    {
        Err(ExecuteError::Unreadable { reason, .. }) => assert_eq!(
            reason,
            "column `l` has type `TIME WITH TIME ZONE`, which Dbento cannot display yet; select `CAST(l AS VARCHAR)` instead"
        ),
        other => panic!("{:?}", other.err()),
    }
    assert_eq!(
        run(&mut s, "SELECT 42", Limits::default())
            .await
            .remove(0)
            .unwrap()
            .rows,
        [vec![text("42")]]
    );
}

#[tokio::test]
async fn a_write_refused_for_display_runs_to_its_end_and_says_so() {
    let fx = duckdb_fixture("CREATE TABLE t(a BIGINT)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let merge = "MERGE INTO t USING (SELECT 1 AS a) s ON false \
                 WHEN NOT MATCHED THEN INSERT VALUES (s.a) RETURNING 1::VARIANT";
    for sql in [
        "INSERT INTO t SELECT range FROM range(10000) RETURNING a, TIMETZ '12:00:00+02' AS l",
        merge,
    ] {
        match run(&mut s, sql, Limits::default()).await.remove(0) {
            Err(ExecuteError::Unreadable {
                reason, applied, ..
            }) => {
                assert!(applied, "{reason}");
                assert!(
                    reason.contains("the statement's changes were applied"),
                    "{reason}"
                );
            }
            other => panic!("{:?}", other.err()),
        }
    }
    let refused = "INSERT INTO t VALUES (1) RETURNING 1::VARIANT";
    match run(&mut s, refused, Limits::default()).await.remove(0) {
        Err(ExecuteError::Unsupported { reason }) => {
            assert!(!reason.contains("were applied"), "{reason}");
        }
        other => panic!("{:?}", other.err()),
    }
    s.close().await.unwrap();
    assert_eq!(fx.scalar("SELECT count(*) FROM t").await, text("10001"));
}

#[tokio::test]
async fn a_returning_column_named_count_is_data() {
    let fx = duckdb_fixture("CREATE TABLE t(x BIGINT)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = run(
        &mut s,
        "INSERT INTO t VALUES (5) RETURNING x AS \"Count\"",
        Limits::default(),
    )
    .await
    .remove(0)
    .unwrap();
    assert_eq!(r.columns, [("Count".to_owned(), "BIGINT".to_owned())]);
    assert_eq!(r.rows, [vec![text("5")]]);
    assert_eq!(r.outcome.rows_affected, None);
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_refusal_claims_applied_changes_only_for_a_parsed_write() {
    let fx = duckdb_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    for sql in [
        "CALL query('SELECT TIMETZ ''12:00:00+02'' AS l')",
        "(FROM range(1) SELECT TIMETZ '12:00:00+02' AS l)",
        "SELECT TIMETZ '12:00:00+02' AS l",
        "SELECT 1::VARIANT",
        "WITH s AS (SELECT 1) INSERT INTO t SELECT * FROM s RETURNING 1::VARIANT",
    ] {
        match run(&mut s, sql, Limits::default()).await.remove(0) {
            Err(ExecuteError::Unreadable {
                reason, applied, ..
            }) => {
                assert!(!applied && reason.ends_with("instead"), "{sql}: {reason}");
            }
            other => panic!("{sql}: {:?}", other.err()),
        }
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn the_cast_hint_quotes_the_column_name() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    match run(
        &mut s,
        "SELECT TIMETZ '12:00:00+02' AS \"My Col\"",
        Limits::default(),
    )
    .await
    .remove(0)
    {
        Err(ExecuteError::Unreadable { reason, .. }) => {
            assert!(
                reason.contains("select `CAST(\"My Col\" AS VARCHAR)`"),
                "{reason}"
            )
        }
        other => panic!("{:?}", other.err()),
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_missing_file_is_not_found_and_never_created() {
    let fx = duckdb_fixture(
        "",
        "[connections.gone]\nengine = \"duckdb\"\npath = \"data/gone.duckdb\"\n",
    );
    match fx.try_session_of("gone", SessionOptions::default()).await {
        Err(ConnectError::NotFound { .. }) => {}
        other => panic!("{:?}", other.err()),
    }
    assert!(!fx.dir.path().join("data/gone.duckdb").exists());
}

#[tokio::test]
async fn close_releases_the_file_for_the_other_mode() {
    let fx = duckdb_fixture("CREATE TABLE t(a INTEGER)", "");
    let s = fx.session(SessionOptions::default()).await;
    s.close().await.unwrap();
    let mut ro = SessionOptions::default();
    ro.force_read_only = true;
    let r = fx.session(ro).await;
    assert!(r.is_read_only());
    r.close().await.unwrap();
}

#[tokio::test]
async fn a_variant_column_is_refused_by_its_position() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    for sql in [
        "SELECT 1 AS a, 1::VARIANT AS v",
        "SELECT 1 AS a, {'v': 1::VARIANT} AS s",
    ] {
        match run(&mut s, sql, Limits::default()).await.remove(0) {
            Err(ExecuteError::Unreadable { reason, .. }) => assert_eq!(
                reason,
                "column 2 has type `VARIANT`, which Dbento cannot display yet; select it with `CAST(… AS VARCHAR)` instead",
                "{sql}"
            ),
            other => panic!("{sql}: {:?}", other.err()),
        }
    }
    assert_eq!(
        run(&mut s, "SELECT 42", Limits::default())
            .await
            .remove(0)
            .unwrap()
            .rows,
        [vec![text("42")]]
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_use_of_the_attached_database_marks_the_session() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let db = run(&mut s, "SELECT current_database() AS d", Limits::default())
        .await
        .remove(0)
        .unwrap()
        .rows
        .remove(0)
        .remove(0);
    let Cell::Text(db) = db else {
        panic!("current_database() gave {db:?}")
    };
    assert!(!s.settings_changed());
    run(&mut s, &format!("USE \"{db}\""), Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert!(s.settings_changed());
}

#[tokio::test]
async fn a_use_of_an_attached_database_is_the_current_database() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(s.current_database().await, None, "a fresh session");
    run(&mut s, "SET threads = 2", Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(s.current_database().await, None, "a SET");
    let ran = run(
        &mut s,
        "SELECT current_database(); ATTACH ':memory:' AS other; USE other",
        Limits::default(),
    )
    .await;
    assert!(ran.iter().all(Result::is_ok));
    assert_eq!(s.current_database().await.as_deref(), Some("other"));
    let Cell::Text(own) = ran[0].as_ref().unwrap().rows[0][0].clone() else {
        panic!("current_database() gave no text")
    };
    run(&mut s, &format!("USE \"{own}\""), Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(s.current_database().await, None, "back on its own");
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_text_only_duckdb_reads_runs_each_statement_on_its_own() {
    let fx = duckdb_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let threads = "SELECT current_setting('threads')::VARCHAR";
    let before = run(&mut s, "SET threads = 3", Limits::default()).await;
    assert!(before.iter().all(Result::is_ok));
    let sql = "SELECT 1a; PRAGMA threads=2; SELECT 1";
    // Only the first statement runs, so the PRAGMA after it has no effect yet.
    {
        let mut script = s.script(sql);
        let first = script.next().await.unwrap().unwrap();
        assert_eq!(first.sql(), "SELECT 1a;");
        let ran = support::collect(first, Limits::default()).await.unwrap();
        assert_eq!(ran.rows, [vec![text("1")]]);
    }
    let r = run(&mut s, threads, Limits::default()).await.remove(0);
    assert_eq!(r.unwrap().rows, [vec![text("3")]]);
    let all: Vec<_> = run(&mut s, sql, Limits::default())
        .await
        .into_iter()
        .map(|r| r.unwrap().sql)
        .collect();
    assert_eq!(all, ["SELECT 1a;", "PRAGMA threads=2;", "SELECT 1"]);
    let r = run(&mut s, threads, Limits::default()).await.remove(0);
    assert_eq!(r.unwrap().rows, [vec![text("2")]]);
    s.close().await.unwrap();
}

/// The rows affected and the rows of the one statement `sql`, on a fresh `t` of three rows.
async fn answered(sql: &str) -> (Option<u64>, Vec<String>, Vec<Vec<Cell>>) {
    let fx = duckdb_fixture(
        "CREATE TABLE t(a BIGINT); INSERT INTO t VALUES (1), (2), (3); CREATE TABLE u(a BIGINT)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let prepare = "PREPARE p AS SELECT 5::BIGINT AS \"Count\"";
    let ready = run(&mut s, prepare, Limits::default()).await.remove(0);
    assert!(ready.is_ok(), "{:?}", ready.err());
    let mut ran = run(&mut s, sql, Limits::default()).await;
    assert_eq!(ran.len(), 1, "{sql:?}");
    let ran = ran.remove(0).unwrap_or_else(|e| panic!("{sql:?}: {e}"));
    s.close().await.unwrap();
    let columns = ran.columns.into_iter().map(|(name, _)| name).collect();
    (ran.outcome.rows_affected, columns, ran.rows)
}

/// An EXECUTE may hold a query, so the count of a prepared write is shown as the row it is.
#[tokio::test]
async fn an_execute_of_a_prepared_write_shows_its_count_as_a_row_and_saves_it() {
    let fx = duckdb_fixture(
        "CREATE TABLE t(a BIGINT); INSERT INTO t VALUES (1), (2), (3)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "PREPARE p AS DELETE FROM t WHERE a < 3; EXECUTE p";
    let ran = run(&mut s, sql, Limits::default()).await;
    assert_eq!(ran.len(), 2);
    let ran = ran.into_iter().last().unwrap().unwrap();
    assert_eq!(ran.columns, [("Count".to_owned(), "BIGINT".to_owned())]);
    assert_eq!(ran.rows, [vec![text("2")]]);
    assert_eq!(ran.outcome.rows_affected, None);
    s.close().await.unwrap();
    assert_eq!(fx.scalar("SELECT count(*) FROM t").await, text("1"));
}

#[tokio::test]
async fn a_write_says_how_many_rows_it_changed_whatever_stands_before_its_verb() {
    let mut wrong = Vec::new();
    for (sql, want) in [
        ("DELETE FROM t", 3),
        ("\u{feff}DELETE FROM t", 3),
        ("/* a /* b */ c */ DELETE FROM t", 3),
        ("-- c\rDELETE FROM t WHERE a = 1", 1),
        ("WITH d AS (SELECT 1 AS a) DELETE FROM t", 3),
        ("WITH d AS (SELECT 1 AS a) INSERT INTO t FROM d", 1),
        ("WITH d AS (SELECT 1 AS a) UPDATE t SET a = 9", 3),
        (
            "WITH d AS (DELETE FROM t RETURNING a) INSERT INTO u FROM d",
            3,
        ),
        (
            "WITH d AS (SELECT 1 AS a) MERGE INTO t USING d ON t.a = d.a WHEN MATCHED THEN DELETE",
            1,
        ),
    ] {
        let got = answered(sql).await;
        if got != (Some(want), Vec::new(), Vec::new()) {
            wrong.push(format!("{sql:?}: {got:?}, not {want}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_lone_count_column_is_data_unless_a_write_says_how_many_rows_it_changed() {
    let mut wrong = Vec::new();
    for (sql, rows) in [
        ("(SELECT 5::BIGINT AS \"Count\")", 1),
        ("\u{feff}SELECT 5::BIGINT AS \"Count\"", 1),
        ("WITH d AS (SELECT 5::BIGINT AS \"Count\") FROM d", 1),
        ("EXECUTE p", 1),
        ("DELETE FROM t RETURNING 5::BIGINT AS \"Count\"", 3),
    ] {
        let got = answered(sql).await;
        let want = (None, vec!["Count".to_owned()], vec![vec![text("5")]; rows]);
        if got != want {
            wrong.push(format!("{sql:?}: {got:?}"));
        }
    }
    let got = answered("DELETE FROM t RETURNING 5000000000Count").await;
    let rows = vec![vec![text("5000000000")]; 3];
    if got != (None, vec!["Count".to_owned()], rows) {
        wrong.push(format!("RETURNING 5000000000Count: {got:?}"));
    }
    let (affected, columns, rows) = answered("DELETE FROM t RETURNING $\u{e9}$x$\u{e9}$, 1a").await;
    if (affected, columns.len()) != (None, 2) || rows != vec![vec![text("x"), text("1")]; 3] {
        wrong.push(format!("RETURNING with a tag: {affected:?} {rows:?}"));
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
