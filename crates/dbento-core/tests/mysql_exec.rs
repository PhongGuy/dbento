//! The MySQL driver on both flavors: connect, refusals, errors and a streamed result.

use crate::support::{my_fixtures, run, text};
use dbento_core::{
    ConnectError, Engine, ExecuteError, Flavor, IntrospectError, Limits, RelationRef, Secret,
    SessionOptions, connect,
};
use dbento_testkit::MyFlavor;

#[tokio::test]
async fn a_session_reports_its_flavor_and_a_wrong_password_its_number() {
    for (label, fx) in my_fixtures("").await {
        let s = fx.session(SessionOptions::default()).await;
        assert_eq!(s.engine(), Engine::Mysql, "{label}");
        let server = s.server().unwrap();
        let want = match fx.db.flavor() {
            MyFlavor::Mysql => Flavor::Mysql,
            MyFlavor::Mariadb => Flavor::Mariadb,
        };
        assert_eq!(server.flavor, want, "{label}");
        assert!(server.version.0 >= 8, "{label}: {:?}", server.version);
        assert!(
            s.capabilities().schemas && !s.capabilities().file,
            "{label}"
        );
        s.close().await.unwrap();
        let wrong = connect(
            &fx.ws,
            fx.conn(),
            Some(Secret::new("not-the-password")),
            SessionOptions::default(),
        );
        match wrong.await {
            Err(ConnectError::Open { message, .. }) => assert!(
                message.contains("1045") && message.contains(&fx.conn().display_target()),
                "{label}: {message}"
            ),
            Err(other) => panic!("{label}: {other:?}"),
            Ok(_) => panic!("{label}: connected"),
        }
    }
}

#[tokio::test]
async fn a_server_error_carries_the_error_number_and_sqlstate() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        match run(&mut s, "SELECT * FROM missing_t", Limits::default())
            .await
            .remove(0)
        {
            Err(ExecuteError::Database {
                code,
                sqlstate,
                message,
                ..
            }) => {
                assert_eq!(
                    (code.as_str(), sqlstate.as_deref()),
                    ("1146", Some("42S02")),
                    "{label}"
                );
                assert!(message.contains("missing_t"), "{label}: {message}");
            }
            other => panic!("{label}: {:?}", other.err()),
        }
        let ran = run(&mut s, "SELECT 7", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(ran.rows, vec![vec![text("7")]], "{label}");
    }
}

#[tokio::test]
async fn a_missing_edit_target_leaves_the_mysql_session_usable() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let rel = RelationRef::new(fx.db.database(), "t");
        assert!(
            matches!(
                s.edit_target(&rel).await,
                Err(IntrospectError::Missing { .. })
            ),
            "{label}"
        );
        assert_eq!(
            run(&mut s, "SELECT 1", Limits::default())
                .await
                .remove(0)
                .unwrap()
                .rows,
            vec![vec![text("1")]]
        );
    }
}

/// A table without transactions keeps the rows before the error, so the error must say so,
/// whether the statement met it itself or its trigger did.
#[tokio::test]
async fn a_failed_write_that_kept_a_row_says_it_may_have() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE m (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE f (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE audit (id INT)",
            "CREATE TRIGGER f_ai AFTER INSERT ON f FOR EACH ROW INSERT INTO audit VALUES (NEW.id)",
            "DROP TABLE audit",
        ] {
            fx.db.scalar(setup).await;
        }
        let mut s = fx.session(SessionOptions::default()).await;
        for (sql, number, count) in [
            (
                "INSERT INTO m VALUES (1), (1), (2)",
                "1062",
                "SELECT COUNT(*) FROM m",
            ),
            (
                "INSERT INTO f VALUES (1), (2)",
                "1146",
                "SELECT COUNT(*) FROM f",
            ),
        ] {
            let ran = run(&mut s, sql, Limits::default()).await.remove(0);
            let Err(e) = ran else {
                panic!("{label}: {sql} ran");
            };
            let ExecuteError::Database { code, message, .. } = &e else {
                panic!("{label}: {sql}: {e:?}");
            };
            assert_eq!(code, number, "{label}: {sql}");
            assert_eq!(
                fx.db.scalar(count).await.as_deref(),
                Some("1"),
                "{label}: {sql}"
            );
            let want = format!(
                "{message}; the server may have kept part of it, for example in a table without \
                 transactions, so check before running it again"
            );
            assert_eq!(
                e.unsure_write(Engine::Mysql, sql),
                Some(want),
                "{label}: {sql}"
            );
        }
        let typo = run(&mut s, "INSERT INTO m VALUS (3)", Limits::default()).await;
        let e = typo.into_iter().next().unwrap().err().unwrap();
        assert!(
            matches!(&e, ExecuteError::Database { code, .. } if code == "1064"),
            "{label}: {e:?}"
        );
        assert_eq!(
            e.unsure_write(Engine::Mysql, "INSERT INTO m VALUS (3)"),
            None,
            "{label}"
        );
    }
}

/// A procedure keeps its row and then prepares a text that does not parse. The server finds the
/// CALL where one plain reading of the text does not, so the syntax error must still be doubted.
#[tokio::test]
async fn a_syntax_error_from_a_hidden_call_that_kept_a_row_is_doubted() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE m (a INT) ENGINE=MyISAM",
            "CREATE PROCEDURE p() BEGIN INSERT INTO m VALUES (1); PREPARE s FROM 'SELEC'; END",
        ] {
            fx.db.scalar(setup).await;
        }
        let mut cases = vec![("", "/*!999999 SELECT */ /*!50003 CALL p() */")];
        if fx.db.flavor() == MyFlavor::Mariadb {
            cases.push((
                "NO_BACKSLASH_ESCAPES",
                "SET STATEMENT default_master_connection='\\' FOR CALL p() -- '",
            ));
        }
        for (rows, (mode, sql)) in (1..).zip(cases) {
            let mut s = fx.session(SessionOptions::default()).await;
            let set = format!("SET sql_mode = '{mode}'");
            run(&mut s, &set, Limits::default())
                .await
                .remove(0)
                .unwrap();
            let ran = run(&mut s, sql, Limits::default()).await.remove(0);
            let e = ran.err().unwrap_or_else(|| panic!("{label}: {sql} ran"));
            assert!(
                matches!(&e, ExecuteError::Database { code, .. } if code == "1064"),
                "{label}: {sql}: {e:?}"
            );
            let kept = fx.db.scalar("SELECT COUNT(*) FROM m").await;
            assert_eq!(kept, Some(rows.to_string()), "{label}: {sql}");
            let said = e.unsure_write(Engine::Mysql, sql).unwrap_or_default();
            assert!(said.contains("may have kept part"), "{label}: {sql}: {e}");
        }
    }
}

/// A procedure can commit and then meet a read-only transaction of its own, so the refusal in
/// a writable session does not say that nothing was saved.
#[tokio::test]
async fn a_read_only_refusal_after_a_procedures_commit_is_in_doubt() {
    for (label, fx) in my_fixtures("").await {
        fx.exec("CREATE TABLE t (a INT) ENGINE=InnoDB").await;
        fx.exec(
            "CREATE PROCEDURE p() BEGIN INSERT INTO t VALUES (1); COMMIT; \
             START TRANSACTION READ ONLY; INSERT INTO t VALUES (2); END",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let ran = within(&label, run(&mut s, "CALL p()", Limits::default())).await;
        let e = ran.into_iter().find_map(Result::err);
        let e = e.unwrap_or_else(|| panic!("{label}: the call ran"));
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{label}: {e:?}"
        );
        let kept = fx.db.scalar("SELECT GROUP_CONCAT(a) FROM t").await;
        assert_eq!(kept.as_deref(), Some("1"), "{label}: the first row stays");
        let fate = e.write_fate(Engine::Mysql, "CALL p()");
        assert_eq!(fate, dbento_core::WriteFate::Unknown, "{label}");
        let told = e
            .unsure_write(Engine::Mysql, "CALL p()")
            .unwrap_or_default();
        assert!(told.contains("may have kept part"), "{label}: {told}");
    }
}

/// Fails a test that hangs.
async fn within<F: Future>(label: &str, f: F) -> F::Output {
    tokio::time::timeout(std::time::Duration::from_secs(60), f)
        .await
        .unwrap_or_else(|_| panic!("{label}: hung"))
}

/// The error of the last statement of `script`, and the doubt it leaves.
async fn doubt_of(s: &mut dbento_core::Session, script: &str) -> (String, Option<String>) {
    let ran = within(script, run(s, script, Limits::default()))
        .await
        .pop();
    let Some(Err(e)) = ran else {
        panic!("{script} ran");
    };
    let ExecuteError::Database { code, .. } = &e else {
        panic!("{script}: {e:?}");
    };
    (code.clone(), e.unsure_write(Engine::Mysql, script))
}

#[tokio::test]
async fn a_missing_table_and_a_typo_leave_no_doubt() {
    for (label, fx) in my_fixtures("").await {
        within(&label, fx.exec("CREATE TABLE my (a INT) ENGINE=MyISAM")).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let qualified = format!("INSERT INTO `{}`.nope VALUES (1)", fx.db.database());
        for (sql, number) in [
            ("INSERT INTO nope VALUES (1)", "1146"),
            ("REPLACE INTO `no``pe` VALUES (1)", "1146"),
            ("UPDATE nope SET a = 1", "1146"),
            ("DELETE FROM nope WHERE a = 1", "1146"),
            (qualified.as_str(), "1146"),
            ("UPDAT my SET a = 1", "1064"),
            ("INSERT INTO my VALUS (3)", "1064"),
            ("UPDAT my SET a = 1 -- why", "1064"),
            // The delimiter leaves the statement its own semicolon.
            ("DELIMITER $$\nUPDAT my SET a = 1;$$", "1064"),
        ] {
            assert_eq!(
                doubt_of(&mut s, sql).await,
                (number.to_owned(), None),
                "{label}: {sql}"
            );
        }
        let after = within(&label, run(&mut s, "SELECT 1", Limits::default()))
            .await
            .remove(0);
        assert_eq!(
            after.unwrap().rows,
            vec![vec![text("1")]],
            "{label}: still usable"
        );
    }
}

#[tokio::test]
async fn a_text_that_may_have_run_in_part_keeps_its_doubt() {
    for (label, fx) in my_fixtures("").await {
        for setup in [
            "CREATE TABLE my (a INT) ENGINE=MyISAM",
            "CREATE TABLE t (a INT) ENGINE=InnoDB",
            "CREATE TABLE ft (id INT PRIMARY KEY, body TEXT, FULLTEXT(body)) ENGINE=InnoDB",
            "INSERT INTO ft VALUES (1, 'hello')",
            "CREATE TRIGGER t_bi BEFORE INSERT ON t FOR EACH ROW BEGIN INSERT INTO my VALUES (1); \
             SET @n = (SELECT COUNT(*) FROM ft WHERE MATCH(body) AGAINST('+-(' IN BOOLEAN MODE)); \
             END",
        ] {
            within(setup, fx.exec(setup)).await;
        }
        let mut s = fx.session(SessionOptions::default()).await;
        for (sql, rows) in [
            // The trigger kept its row, then its own search failed to parse.
            ("INSERT INTO t VALUES (7)", "1"),
            // The first of two statements in one text.
            ("DELIMITER $$\nINSERT INTO my VALUES (1); garbage$$", "2"),
            // An error at the very end of the text is not told apart.
            ("INSERT INTO my VALUES (1", "2"),
        ] {
            let (number, doubt) = doubt_of(&mut s, sql).await;
            assert_eq!(number, "1064", "{label}: {sql}");
            assert!(
                doubt.is_some_and(|d| d.contains("may have kept part")),
                "{label}: {sql}"
            );
            let kept = fx.db.scalar("SELECT COUNT(*) FROM my").await;
            assert_eq!(kept.as_deref(), Some(rows), "{label}: {sql}");
        }
        // Both servers take an empty second statement without an error, so no doubt arises.
        let twice = "DELIMITER $$\nINSERT INTO my VALUES (1);;$$";
        within(&label, run(&mut s, twice, Limits::default()))
            .await
            .remove(0)
            .unwrap();
        let kept = fx.db.scalar("SELECT COUNT(*) FROM my").await;
        assert_eq!(kept.as_deref(), Some("3"), "{label}");
    }
}

/// MySQL answers the forged number differently, so only MariaDB can be fooled this way.
#[tokio::test]
async fn a_view_that_forges_a_missing_table_keeps_the_doubt() {
    let fx = crate::support::my_fixture(dbento_testkit::mariadb_db().await, "");
    let forged = format!("Table ''{}.w'' doesn''t exist", fx.db.database());
    for setup in [
        "CREATE TABLE my (a INT) ENGINE=MyISAM".to_owned(),
        "CREATE TABLE t (a INT) ENGINE=InnoDB".to_owned(),
        format!(
            "CREATE FUNCTION g(n INT) RETURNS INT DETERMINISTIC MODIFIES SQL DATA BEGIN \
             IF @bad THEN INSERT INTO my VALUES (1); SIGNAL SQLSTATE '42S02' \
             SET MYSQL_ERRNO = 1146, MESSAGE_TEXT = '{forged}'; END IF; RETURN n; END"
        ),
        "CREATE VIEW w AS SELECT a FROM t WHERE a > g(0) WITH CHECK OPTION".to_owned(),
    ] {
        within(&setup, fx.exec(&setup)).await;
    }
    let mut s = fx.session(SessionOptions::default()).await;
    within("SET", run(&mut s, "SET @bad = 1", Limits::default()))
        .await
        .remove(0)
        .unwrap();
    let (number, doubt) = doubt_of(&mut s, "INSERT INTO w (a) VALUES (1)").await;
    assert_eq!(number, "1146");
    assert!(doubt.is_some(), "the view's function kept a row");
    assert_eq!(
        fx.db.scalar("SELECT COUNT(*) FROM my").await.as_deref(),
        Some("1")
    );
}

/// On MariaDB a SHOW of these views runs their function, so the driver must not send one, whatever
/// the session's settings hide from its look. The trigger notes how often the function had run
/// when the statement failed.
#[tokio::test]
async fn the_question_about_a_mariadb_view_never_runs_its_function() {
    let fx = crate::support::my_fixture(dbento_testkit::mariadb_db().await, "");
    let latin1 = format!("ALTER DATABASE `{}` CHARACTER SET latin1", fx.db.database());
    let view =
        |name| format!("CREATE VIEW `{name}` AS SELECT a, SUBSTRING('abc', g(1)) AS x FROM t");
    for setup in [
        latin1.as_str(),
        "CREATE TABLE t (a INT) ENGINE=InnoDB",
        "CREATE FUNCTION g(n INT) RETURNS INT DETERMINISTIC NO SQL BEGIN \
         SET @runs = COALESCE(@runs, 0) + 1; RETURN n; END",
        &view("w"),
        &view("水"),
        &view("aÄ"),
        "CREATE TRIGGER t_bi BEFORE INSERT ON t FOR EACH ROW BEGIN \
         SET @seen = COALESCE(@runs, 0); INSERT INTO absent VALUES (1); END",
    ] {
        within(setup, fx.exec(setup)).await;
    }
    let mut ran = Vec::new();
    for (set, target) in [
        ("DO 0", "w"),
        ("SET sql_select_limit = 0", "w"),
        ("SET sql_big_selects = 0, max_join_size = 1", "w"),
        ("SET sql_mode = 'ORACLE,NO_BACKSLASH_ESCAPES'", "w"),
        ("SET NAMES binary", "w"),
        // The connection's character set is then latin1, which has no such letter.
        ("SET CHARACTER SET utf8mb4", "水"),
        // In swe7 the byte of `[` is the letter Ä.
        ("SET NAMES swe7", "a["),
    ] {
        let mut s = fx.session(SessionOptions::default()).await;
        within(set, run(&mut s, set, Limits::default()))
            .await
            .remove(0)
            .unwrap();
        let sql = format!("INSERT INTO `{target}` (a) VALUES (1)");
        let (number, doubt) = doubt_of(&mut s, &sql).await;
        assert_eq!(number, "1146", "{set}");
        assert!(doubt.is_some(), "{set}: the trigger had begun");
        let count = "SET sql_select_limit = DEFAULT; SELECT COALESCE(@runs, 0) - @seen";
        let after = within(count, run(&mut s, count, Limits::default()))
            .await
            .pop()
            .unwrap();
        if after.unwrap().rows != vec![vec![text("0")]] {
            ran.push(set);
        }
    }
    assert_eq!(ran, Vec::<&str>::new(), "the question ran the function");
}

#[tokio::test]
async fn a_missing_table_leaves_no_doubt_whatever_the_row_limit() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let set = "SET sql_select_limit = 0";
        within(set, run(&mut s, set, Limits::default()))
            .await
            .remove(0)
            .unwrap();
        assert_eq!(
            doubt_of(&mut s, "INSERT INTO nope VALUES (1)").await,
            ("1146".to_owned(), None),
            "{label}"
        );
    }
}

/// Polls the processlist on one connection until a thread matches `filter`; false once `limit`
/// passed without one.
async fn seen(admin: &mut mysql_async::Conn, filter: &str, limit: std::time::Duration) -> bool {
    use mysql_async::prelude::Queryable;
    let started = std::time::Instant::now();
    let sql = format!("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE {filter}");
    while started.elapsed() < limit {
        let count: Option<u32> = admin.query_first(&sql).await.unwrap();
        if count != Some(0) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    false
}

/// The question waits for the table's lock, which DDL took the moment the statement failed. Only
/// MySQL is asked about a table that exists; MariaDB's look needs no such lock.
#[tokio::test]
async fn a_cancel_during_the_question_keeps_the_doubt_and_the_session() {
    use mysql_async::prelude::Queryable;
    use std::time::{Duration, Instant};
    let fx = crate::support::my_fixture(dbento_testkit::mysql_db().await, "");
    for setup in [
        "CREATE TABLE t (a INT)",
        "CREATE TABLE u (a INT)",
        "CREATE TRIGGER t_bi BEFORE INSERT ON t FOR EACH ROW BEGIN \
         DO GET_LOCK(CONCAT(DATABASE(), '.gate'), 30); \
         DO RELEASE_LOCK(CONCAT(DATABASE(), '.gate')); INSERT INTO absent VALUES (1); END",
    ] {
        within(setup, fx.exec(setup)).await;
    }
    let mut admin = fx.db.admin().await;
    let mut s = fx.session(SessionOptions::default()).await;
    let me = crate::support::my_thread_id(&mut s).await;
    // Without a cancel the question ends after 2 s, so only a faster end is the cancel's. A try
    // whose steps this test does not see in time proves nothing, and the next one starts.
    let mut stopped = false;
    for _ in 0..5 {
        let mut holder = fx.db.admin().await;
        holder.query_drop("START TRANSACTION").await.unwrap();
        holder.query_drop("SELECT a FROM u").await.unwrap();
        let gate = "DO GET_LOCK(CONCAT(DATABASE(), '.gate'), 0)";
        admin.query_drop(gate).await.unwrap();
        let mut ddl = fx.db.admin().await;
        ddl.query_drop("SET SESSION lock_wait_timeout = 60")
            .await
            .unwrap();
        let cancel = s.cancel_handle();
        let stop = async {
            let (step, short) = (Duration::from_secs(10), Duration::from_secs(4));
            let gated = format!("ID = {me} AND STATE = 'User lock'");
            let gated = seen(&mut admin, &gated, step).await;
            // It gets `t` once the insert lets go, and keeps it while it waits for `u`. Never sent
            // before the insert holds `t`, which would then wait for it.
            let rename = async move {
                ddl.query_drop("RENAME TABLE t TO t2, u TO u2")
                    .await
                    .unwrap();
                ddl.query_drop("RENAME TABLE t2 TO t, u2 TO u")
                    .await
                    .unwrap();
            };
            let ddl = gated.then(|| tokio::spawn(rename));
            let waits = "STATE = 'Waiting for table metadata lock'";
            let db = fx.db.database();
            let queued = format!("DB = '{db}' AND INFO LIKE 'RENAME TABLE t TO%' AND {waits}");
            let queued = gated && seen(&mut admin, &queued, step).await;
            let opened = Instant::now();
            let open = "DO RELEASE_LOCK(CONCAT(DATABASE(), '.gate'))";
            admin.query_drop(open).await.unwrap();
            let asked = format!("ID = {me} AND INFO LIKE 'SHOW CREATE TABLE t%' AND {waits}");
            let asked = queued && seen(&mut admin, &asked, short).await;
            if asked {
                cancel.cancel();
            }
            (ddl, opened, asked)
        };
        let failed = async {
            let failed = doubt_of(&mut s, "INSERT INTO t VALUES (1)").await;
            (failed, Instant::now())
        };
        let work = futures_util::future::join(failed, stop);
        let (((number, doubt), ended), (ddl, opened, asked)) = within("the question", work).await;
        assert_eq!(number, "1146");
        assert!(doubt.is_some_and(|d| d.contains("may have kept part")));
        let after = within("after", run(&mut s, "SELECT 7", Limits::default()));
        assert_eq!(after.await.remove(0).unwrap().rows, vec![vec![text("7")]]);
        holder.query_drop("ROLLBACK").await.unwrap();
        if let Some(ddl) = ddl {
            within("the rename", ddl).await.unwrap();
        }
        stopped = asked && ended.duration_since(opened) < Duration::from_secs(2);
        if stopped {
            break;
        }
    }
    assert!(stopped, "the cancel never ended the question");
    within("close", s.close()).await.unwrap();
}
