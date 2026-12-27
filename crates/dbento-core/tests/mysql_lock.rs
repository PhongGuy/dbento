//! Read-only MySQL and MariaDB statements run under a lock they cannot end: nothing they do
//! changes a table, reads answer as before, and nothing stays open on the server.
use std::time::Duration;

use crate::support::{MyFixture, Ran, my_fixture, my_fixtures, my_thread_id, run, text};
use dbento_core::export::{
    ExportCancel, ExportError, ExportFormat, ExportJob, ExportOptions, ExportRefusal,
    export_statement,
};
use dbento_core::{ExecuteError, Limits, OnTruncate, READ_ONLY_STOPPED, Session, SessionOptions};
use dbento_testkit::{
    KNOWN_LOCK, MyFlavor, MyProxy, NUMS_SQL, mariadb_db, prepare_ways, untouched, ways_through,
};
use mysql_async::prelude::Queryable;

fn forced() -> SessionOptions {
    let mut o = SessionOptions::default();
    o.force_read_only = true;
    o
}

async fn within<F: Future>(label: &str, f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(60), f)
        .await
        .unwrap_or_else(|_| panic!("{label}: hung"))
}

async fn one(s: &mut Session, sql: &str) -> Result<Ran, ExecuteError> {
    within(sql, run(s, sql, Limits::default()))
        .await
        .pop()
        .unwrap()
}

async fn open(fx: &MyFixture, opts: SessionOptions) -> Session {
    within("connect", fx.session(opts)).await
}

async fn thread_id(s: &mut Session) -> String {
    within("thread id", my_thread_id(s)).await
}

/// Waits until connection `id` runs a SLEEP, so what a test does next meets it there.
async fn asleep(fx: &MyFixture, id: &str) {
    let sql = format!(
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
         WHERE ID = {id} AND STATE = 'User sleep'"
    );
    within("the statement's sleep", async {
        while fx.db.scalar(&sql).await.as_deref() != Some("1") {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
}

/// The session answers, and its connection holds no transaction, open or prepared.
async fn at_rest(fx: &MyFixture, s: &mut Session, id: &str, label: &str) {
    let ran = one(s, "SELECT 7")
        .await
        .unwrap_or_else(|e| panic!("{label}: {e}"));
    assert_eq!(ran.rows, vec![vec![text("7")]], "{label}");
    within(label, s.settle()).await.unwrap();
    left_nothing(fx, id, label).await;
}

async fn left_nothing(fx: &MyFixture, id: &str, label: &str) {
    let open = format!(
        "SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = {id}"
    );
    // InnoDB refreshes this view only once nobody has read it for 100 ms.
    within(&format!("{label}: a transaction is still open"), async {
        while fx.db.scalar(&open).await.as_deref() != Some("0") {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await;
    let prepared = within(label, fx.db.scalar("XA RECOVER")).await;
    assert_eq!(prepared, None, "{label}: prepared");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_known_way_through_changes_a_table() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let mut s = open(&fx, forced()).await;
        for sql in ways_through(&fx.db) {
            let r = one(&mut s, &sql).await;
            let same = within("untouched", untouched(&fx.db)).await;
            let e = r.err();
            assert!(same, "{label}: {sql}: {e:?}");
            // Any other error would mean the way failed on its own, which proves nothing. The
            // procedure that swallows every error runs to its end.
            let held = if sql == "CALL p_stubborn()" {
                e.is_none()
            } else {
                matches!(e, Some(ExecuteError::ReadOnlyViolation { .. }))
            };
            assert!(held, "{label}: {sql}: {e:?}");
        }
        let id = thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
        assert!(within("untouched", untouched(&fx.db)).await, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_server_keeps_out_of_a_lock_is_a_read_only_violation() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let mut s = open(&fx, forced()).await;
        for sql in ["CHECK TABLE t", "ANALYZE TABLE t", "FLUSH TABLES"] {
            let e = one(&mut s, sql).await.err();
            assert!(
                matches!(e, Some(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: {sql}: {e:?}"
            );
            let said = e.map(|e| e.to_string()).unwrap_or_default();
            assert!(
                said.starts_with("read-only session: this statement is refused here")
                    && !said.contains("XA"),
                "{label}: {sql}: {said}"
            );
        }
        let id = thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
        // A writable session takes no lock.
        let mut w = open(&fx, SessionOptions::default()).await;
        assert!(one(&mut w, "ANALYZE TABLE t").await.is_ok(), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_lock_mid_session_refuses_the_statement_and_quotes_no_id() {
    for (label, fx) in my_fixtures("").await {
        let proxy = within("proxy", MyProxy::start(&fx.db)).await;
        let fx = fx.through(proxy.port());
        let mut s = open(&fx, forced()).await;
        assert!(one(&mut s, "SELECT 1").await.is_ok(), "{label}");
        proxy.refuse_locks(true);
        let e = one(&mut s, "SELECT 1").await.err();
        let Some(ExecuteError::Unsupported { reason }) = &e else {
            panic!("{label}: {e:?}");
        };
        assert!(reason.contains("reconnect"), "{label}: {reason}");
        let longest = reason
            .split(|c: char| !c.is_ascii_hexdigit())
            .map(str::len)
            .max();
        assert!(longest < Some(16), "{label}: {reason}");
        proxy.refuse_locks(false);
        assert!(
            one(&mut s, "SELECT 1").await.is_ok(),
            "{label}: usable again"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_the_lock_a_session_still_refuses_plain_writes() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let proxy = within("proxy", MyProxy::start(&fx.db)).await;
        proxy.refuse_locks(true);
        let fx = fx.through(proxy.port());
        let mut s = open(&fx, forced()).await;
        // The fence is fixed at connect, so a lock offered later changes nothing.
        proxy.refuse_locks(false);
        // Flushing every table would hold back the other tests on this server.
        for sql in ["CHECK TABLE t", "FLUSH TABLES t"] {
            let e = one(&mut s, sql).await.err();
            assert!(e.is_none(), "{label}: {sql}: {e:?}");
        }
        assert!(one(&mut s, "SELECT a FROM t").await.is_ok(), "{label}");
        let r = one(&mut s, "DELETE FROM t").await;
        assert!(
            matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: {:?}",
            r.err()
        );
        assert!(within("untouched", untouched(&fx.db)).await, "{label}");
    }
}

// Only MariaDB runs dynamic SQL that could name the lock, and no statement can learn the id. The
// proxy hands it over here, to show what Dbento does if one ever did.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_told_its_id_escapes_and_the_session_says_so() {
    let fx = my_fixture(mariadb_db().await, "");
    within("prepare", prepare_ways(&fx.db)).await;
    let proxy = within("proxy", MyProxy::start(&fx.db)).await;
    let fx = fx.through(proxy.port());
    let mut s = open(&fx, forced()).await;
    let sql = format!(
        "DELIMITER $$\nIF 1 THEN EXECUTE IMMEDIATE 'XA END ''{KNOWN_LOCK}'''; \
         EXECUTE IMMEDIATE 'XA ROLLBACK ''{KNOWN_LOCK}'''; \
         SET SESSION tx_read_only = 0; DELETE FROM t; SELECT 1 AS fine; END IF$$"
    );
    let r = one(&mut s, &sql).await;
    assert!(
        matches!(r, Err(ExecuteError::ReadOnlyEscaped)),
        "{:?}",
        r.err()
    );
    assert!(
        !within("untouched", untouched(&fx.db)).await,
        "it did not get out, so this test proves nothing"
    );
    let next = one(&mut s, "SELECT 1").await;
    assert!(
        matches!(next, Err(ExecuteError::SessionClosed)),
        "{:?}",
        next.err()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_autocommit_back_on_inside_a_statement_is_refused() {
    for (label, fx) in my_fixtures("").await {
        within(
            &label,
            fx.exec("CREATE PROCEDURE p_again() BEGIN SET autocommit = 0; SET autocommit = 1; END"),
        )
        .await;
        let mut s = open(&fx, forced()).await;
        let e = one(&mut s, "CALL p_again()").await.err();
        assert!(
            matches!(e, Some(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: {e:?}"
        );
        // Each statement starts with autocommit on, so one that only turns it on changes nothing.
        for sql in ["SET autocommit = 0", "SET autocommit = 1"] {
            let e = one(&mut s, sql).await.err();
            assert!(e.is_none(), "{label}: {sql}: {e:?}");
        }
        let id = thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_reads_answer_as_before() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let mut s = open(&fx, forced()).await;
        for sql in [
            "SHOW TABLES",
            "SHOW CREATE TABLE t",
            "SHOW WARNINGS",
            "EXPLAIN SELECT a FROM t",
            "SELECT TABLE_NAME FROM information_schema.TABLES LIMIT 1",
            "SET @x = 5",
        ] {
            let r = one(&mut s, sql).await;
            assert!(r.is_ok(), "{label}: {sql}: {:?}", r.err());
        }
        for sql in [
            "SELECT a FROM t ORDER BY a",
            "WITH x AS (SELECT a FROM t) SELECT * FROM x ORDER BY a",
        ] {
            let ran = one(&mut s, sql).await.unwrap();
            assert_eq!(
                ran.rows,
                vec![vec![text("1")], vec![text("2")]],
                "{label}: {sql}"
            );
        }
        let kept = one(&mut s, "SELECT @x").await.unwrap();
        assert_eq!(kept.rows, vec![vec![text("5")]], "{label}");
        let ran = one(&mut s, "CALL p_read()").await.unwrap();
        assert_eq!(ran.rows, vec![vec![text("1")], vec![text("2")]], "{label}");
        assert_eq!(ran.outcome.extra_results, 1, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_setting_one_statement_changed_does_not_reach_the_next() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let mut s = open(&fx, forced()).await;
        one(&mut s, "SET autocommit = 0").await.unwrap();
        // This read opens a transaction, since autocommit is off, and no statement ends it.
        let columns = within(&label, s.columns(&fx.rel("t"))).await.unwrap();
        assert_eq!(columns.len(), 1, "{label}");
        let ran = one(&mut s, "SELECT @@autocommit").await.unwrap();
        assert_eq!(ran.rows, vec![vec![text("1")]], "{label}");
        let var = match fx.db.flavor() {
            MyFlavor::Mysql => "transaction_read_only",
            MyFlavor::Mariadb => "tx_read_only",
        };
        let lifted = one(&mut s, &format!("SET SESSION {var} = 0")).await;
        assert!(lifted.is_ok(), "{label}: {:?}", lifted.err());
        let r = one(&mut s, "DELETE FROM t").await;
        assert!(
            matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: {:?}",
            r.err()
        );
        assert!(within("untouched", untouched(&fx.db)).await, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deadlock_keeps_its_own_error_and_the_session() {
    for (label, fx) in my_fixtures("").await {
        within(
            &label,
            fx.exec(
                "CREATE TABLE t (a INT PRIMARY KEY, b INT) ENGINE = InnoDB; \
             INSERT INTO t VALUES (1, 0), (2, 0); \
             CREATE TABLE big (x INT) ENGINE = InnoDB; INSERT INTO big VALUES (1), (2), (3), (4); \
             CREATE PROCEDURE p_share() BEGIN \
             SELECT a FROM t WHERE a = 2 LOCK IN SHARE MODE; DO SLEEP(10); \
             SELECT a FROM t WHERE a = 1 LOCK IN SHARE MODE; END",
            ),
        )
        .await;
        let mut s = open(&fx, forced()).await;
        let id = thread_id(&mut s).await;
        // The writer has changed more rows, so the server picks the reader as the victim.
        let mut writer = within(&label, fx.db.admin()).await;
        for sql in [
            "BEGIN",
            "INSERT INTO big SELECT * FROM big",
            "INSERT INTO big SELECT * FROM big",
            "UPDATE t SET b = 1 WHERE a = 1",
        ] {
            within(sql, writer.query_drop(sql)).await.unwrap();
        }
        let blocked = async {
            // Asleep, the reader holds row 2 and has yet to ask for row 1.
            asleep(&fx, &id).await;
            writer.query_drop("UPDATE t SET b = 1 WHERE a = 2").await
        };
        let (r, wrote) = tokio::join!(one(&mut s, "CALL p_share()"), within(&label, blocked));
        assert!(wrote.is_ok(), "{label}: {wrote:?}");
        assert!(
            matches!(&r, Err(ExecuteError::Database { code, .. }) if code == "1213"),
            "{label}: {:?}",
            r.err()
        );
        within(&label, writer.query_drop("ROLLBACK")).await.unwrap();
        at_rest(&fx, &mut s, &id, &label).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_statement_leaves_no_lock_behind() {
    for (label, fx) in my_fixtures("").await {
        within(
            &label,
            fx.exec("CREATE PROCEDURE p_sleep() BEGIN SELECT 1; DO SLEEP(30); END"),
        )
        .await;
        for sql in ["SELECT SLEEP(30)", "CALL p_sleep()"] {
            let mut opts = forced();
            opts.statement_timeout = Some(Duration::from_secs(1));
            let mut s = open(&fx, opts).await;
            let id = thread_id(&mut s).await;
            let r = one(&mut s, sql).await;
            assert!(
                matches!(r, Err(ExecuteError::Timeout)),
                "{label}: {sql}: {:?}",
                r.err()
            );
            at_rest(&fx, &mut s, &id, &format!("{label}: timeout of {sql}")).await;

            let mut s = open(&fx, forced()).await;
            let id = thread_id(&mut s).await;
            let cancel = s.cancel_handle();
            let stop = async {
                asleep(&fx, &id).await;
                cancel.cancel();
            };
            let (r, ()) = tokio::join!(one(&mut s, sql), stop);
            assert!(
                matches!(r, Err(ExecuteError::Cancelled)),
                "{label}: {sql}: {:?}",
                r.err()
            );
            at_rest(&fx, &mut s, &id, &format!("{label}: cancel of {sql}")).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_or_capped_result_leaves_no_lock_behind() {
    for (label, fx) in my_fixtures("").await {
        within(&label, fx.exec(NUMS_SQL)).await;
        for (rows, capped) in [("nums a", false), ("nums a, nums b, nums c", true)] {
            let mut s = open(&fx, forced()).await;
            let id = thread_id(&mut s).await;
            {
                let sql = format!("SELECT a.n FROM {rows}");
                let mut script = s.script(&sql);
                let pending = within(&label, script.next()).await.unwrap().unwrap();
                let mut limits = Limits::default();
                limits.max_rows = Some(1);
                limits.on_truncate = OnTruncate::Drain;
                let mut stream = within(&label, pending.execute(limits)).await.unwrap();
                let batch = within(&label, stream.next_batch()).await.unwrap();
                assert!(batch.is_some(), "{label}");
            }
            if capped {
                // No drain ends within the cap, so the session is closed with the statement.
                let settled = within(&label, s.settle()).await;
                assert!(settled.is_err_and(|e| e.closes_session()), "{label}");
                left_nothing(&fx, &id, &label).await;
            } else {
                at_rest(&fx, &mut s, &id, &label).await;
            }
        }
    }
}

// Neither text can be prepared. A writable session refuses MySQL's for that; a locked one runs it.
// Dynamic SQL counts as a write, so MariaDB's is read in the session but never exported.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_session_exports_the_unpreparable_unless_it_may_write() {
    for (label, fx) in my_fixtures("").await {
        within("prepare", prepare_ways(&fx.db)).await;
        let mut s = open(&fx, forced()).await;
        let id = thread_id(&mut s).await;
        let out = fx.dir.path().join("out.csv");
        let sql = match fx.db.flavor() {
            MyFlavor::Mysql => "SHOW WARNINGS",
            MyFlavor::Mariadb => "EXECUTE IMMEDIATE 'SELECT a FROM t ORDER BY a'",
        };
        let options = ExportOptions::default()
            .with_headers(true)
            .with_trailing_newline(true);
        let job = ExportJob::new(sql, ExportFormat::Csv, &out, options);
        let cancel = ExportCancel::new();
        let r = within(&label, export_statement(&mut s, job, &cancel, &|_| {})).await;
        match fx.db.flavor() {
            MyFlavor::Mysql => {
                assert!(r.is_ok(), "{label}: {r:?}");
                let wrote = std::fs::read_to_string(&out).unwrap();
                assert_eq!(wrote, "Level,Code,Message\n", "{label}");
            }
            MyFlavor::Mariadb => {
                assert!(
                    matches!(r, Err(ExportError::Refused(ExportRefusal::Writes))),
                    "{label}: {r:?}"
                );
                assert!(!out.exists(), "{label}");
                let ran = one(&mut s, sql).await.unwrap();
                assert_eq!(ran.rows, vec![vec![text("1")], vec![text("2")]], "{label}");
            }
        }
        at_rest(&fx, &mut s, &id, &label).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_call_is_in_doubt_only_where_the_server_offers_no_lock() {
    for (label, fx) in my_fixtures("").await {
        within(&label, fx.exec("CREATE PROCEDURE p_slow() DO SLEEP(10)")).await;
        let proxy = within("proxy", MyProxy::start(&fx.db)).await;
        let fx = fx.through(proxy.port());
        for (refuse, sql, doubt) in [
            (true, "CALL p_slow()", true),
            (true, "SELECT SLEEP(10)", false),
            (false, "CALL p_slow()", false),
        ] {
            proxy.refuse_locks(refuse);
            let mut s = open(&fx, forced()).await;
            let id = thread_id(&mut s).await;
            let cut = async {
                asleep(&fx, &id).await;
                proxy.cut();
            };
            let (r, ()) = tokio::join!(one(&mut s, sql), cut);
            let e = r.err();
            let told = match &e {
                Some(ExecuteError::WriteUnconfirmed) => true,
                Some(ExecuteError::SessionClosed) => false,
                other => panic!("{label}: {sql}: {other:?}"),
            };
            assert_eq!(told, doubt, "{label}: {sql}, lock refused: {refuse}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_statement_stopped_at_the_cap_says_nothing_was_written() {
    for (label, fx) in my_fixtures("").await {
        within(&label, fx.exec(NUMS_SQL)).await;
        let mut s = open(&fx, forced()).await;
        let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c; SELECT 2");
        {
            let pending = within(&label, script.next()).await.unwrap().unwrap();
            let mut limits = Limits::default();
            limits.max_rows = Some(1);
            limits.on_truncate = OnTruncate::Drain;
            let mut stream = within(&label, pending.execute(limits)).await.unwrap();
            assert!(within(&label, stream.next_batch()).await.unwrap().is_some());
        }
        let e = within(&label, script.next()).await.expect("an error").err();
        assert!(
            matches!(&e, Some(ExecuteError::SessionEnded { reason }) if reason == READ_ONLY_STOPPED),
            "{label}: {e:?}"
        );
        assert!(
            script.failed_settling(),
            "{label}: the second statement never ran"
        );
    }
}
