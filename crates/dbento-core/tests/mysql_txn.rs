//! MySQL and MariaDB manual transactions: the state the driver publishes, then
//! `Session::begin`, `commit` and `rollback`.
use crate::support::{
    Cell, Later, my_fixture, my_fixtures, my_thread_id, pending_states, run, states,
};
use TxnState::{Idle, Open};
use dbento_core::{
    AiLogin, ExecuteError, KEPT_WITHOUT_TRANSACTIONS, Limits, OnTruncate, Session, SessionOptions,
    TxnError, TxnState,
};
use dbento_testkit::{MyFlavor, MyProxy, NUMS_SQL, my_throwaway};
use mysql_async::consts::StatusFlags;
use mysql_async::prelude::Queryable;
use std::time::{Duration, Instant};

const SETUP: &str = "CREATE TABLE t(id INT PRIMARY KEY, v INT) ENGINE=InnoDB";

/// Pins the measured fact the driver relies on: START TRANSACTION's own OK packet carries
/// SERVER_STATUS_IN_TRANS, and COMMIT's and a DDL's do not.
#[tokio::test(flavor = "multi_thread")]
async fn the_server_flags_follow_the_transaction() {
    for (label, fx) in my_fixtures("").await {
        let mut c = fx.db.admin().await;
        let in_trans = |c: &mysql_async::Conn| {
            c.last_ok_packet().map(|ok| {
                ok.status_flags()
                    .contains(StatusFlags::SERVER_STATUS_IN_TRANS)
            })
        };
        c.query_drop(SETUP).await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: idle");
        c.query_drop("START TRANSACTION").await.unwrap();
        assert_eq!(in_trans(&c), Some(true), "{label}: START TRANSACTION");
        let ids: Vec<i64> = c.query("SELECT id FROM t").await.unwrap();
        assert!(ids.is_empty());
        assert_eq!(
            in_trans(&c),
            Some(true),
            "{label}: a result set's terminator"
        );
        c.query_drop("COMMIT").await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: COMMIT");
        c.query_drop("BEGIN").await.unwrap();
        c.query_drop("CREATE TABLE u(x INT)").await.unwrap();
        assert_eq!(in_trans(&c), Some(false), "{label}: DDL commits");
        let _ = c.disconnect().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_control_is_reported_after_each_statement() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); SELECT id FROM t; COMMIT; SELECT 1"
            )
            .await,
            [
                (true, Open),
                (true, Open),
                (true, Open),
                (true, Idle),
                (true, Idle)
            ],
            "{label}"
        );
        assert_eq!(
            states(
                &mut s,
                "BEGIN; INSERT INTO t VALUES (2, 0); CREATE TABLE u(x INT)"
            )
            .await,
            [(true, Open), (true, Open), (true, Idle)],
            "{label}: DDL commits"
        );
    }
}

/// MariaDB runs the statement after FOR, so a wrapped BEGIN or COMMIT moves the state too.
#[tokio::test(flavor = "multi_thread")]
async fn control_inside_set_statement_is_reported_as_if_it_stood_alone() {
    for (label, fx) in my_fixtures("").await {
        if fx.db.flavor() != MyFlavor::Mariadb {
            continue;
        }
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            states(
                &mut s,
                "SET STATEMENT max_statement_time=5 FOR BEGIN; INSERT INTO t VALUES (1, 0); \
                 SET STATEMENT max_statement_time=5 FOR COMMIT; SELECT 1"
            )
            .await,
            [(true, Open), (true, Open), (true, Idle), (true, Idle)],
            "{label}"
        );
        assert_eq!(
            fx.db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
            Some("1"),
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn each_prepared_statement_sees_the_state_the_last_one_left() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            pending_states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); COMMIT; INSERT INTO t VALUES (2, 0)"
            )
            .await,
            [Idle, Open, Open, Idle],
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn read_only_sessions_report_idle() {
    for (label, fx) in my_fixtures("read_only = true").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(
            states(&mut s, "SELECT id FROM t; SELECT 1").await,
            [(true, Idle), (true, Idle)],
            "{label}"
        );
    }
}

/// An AI session may be writable, yet it gets no manual transactions: its state stays `Idle`
/// through a typed transaction and an error inside it, and it never sends a probe.
#[tokio::test(flavor = "multi_thread")]
async fn a_writable_ai_session_reports_idle_and_never_probes() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut opts = SessionOptions::default();
        opts.ai = Some(AiLogin::new(None));
        let mut s = fx.session(opts).await;
        let before = do_count(&mut s).await;
        assert_eq!(
            states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); INSERT INTO t VALUES (1, 0)"
            )
            .await,
            [(true, Idle), (true, Idle), (false, Idle)],
            "{label}"
        );
        assert_eq!(do_count(&mut s).await, before, "{label}: no probe");
    }
}

async fn exec(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

/// How many `DO` statements this session has sent, as the server counts them.
async fn do_count(s: &mut Session) -> i64 {
    let mut ran = run(s, "SHOW SESSION STATUS LIKE 'Com_do'", Limits::default()).await;
    match &ran.remove(0).unwrap().rows[0][1] {
        Cell::Text(n) => n.parse().unwrap(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_inside_a_transaction_probes_and_keeps_it_open() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let before = do_count(&mut s).await;
        assert_eq!(
            states(
                &mut s,
                "START TRANSACTION; INSERT INTO t VALUES (1, 0); INSERT INTO t VALUES (1, 0)"
            )
            .await,
            [(true, Open), (true, Open), (false, Open)],
            "{label}"
        );
        assert_eq!(do_count(&mut s).await, before + 1, "{label}: one probe");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_under_autocommit_outside_a_transaction_is_idle_without_a_probe() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let before = do_count(&mut s).await;
        assert_eq!(
            states(
                &mut s,
                "INSERT INTO t VALUES (2, 0); INSERT INTO t VALUES (2, 0)"
            )
            .await,
            [(true, Idle), (false, Idle)],
            "{label}"
        );
        assert_eq!(do_count(&mut s).await, before, "{label}: no probe");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_error_under_autocommit_off_probes() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        exec(&mut s, "SET autocommit = 0").await;
        let before = do_count(&mut s).await;
        let seen = states(&mut s, "SELECT * FROM no_such_table").await;
        assert_eq!(seen.len(), 1, "{label}");
        assert!(!seen[0].0, "{label}");
        assert!(matches!(seen[0].1, Idle | Open), "{label}: {seen:?}");
        assert_eq!(do_count(&mut s).await, before + 1, "{label}: one probe");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_deadlock_victim_reads_idle() {
    for (label, fx) in my_fixtures("").await {
        for sql in [
            SETUP,
            "CREATE TABLE u(id INT PRIMARY KEY, v INT) ENGINE=InnoDB",
            "INSERT INTO t VALUES (1, 0)",
            "INSERT INTO u VALUES (1, 0)",
        ] {
            fx.exec(sql).await;
        }
        let mut a = fx.session(SessionOptions::default()).await;
        let mut b = fx.session(SessionOptions::default()).await;
        exec(&mut a, "START TRANSACTION; UPDATE u SET v = 1 WHERE id = 1").await;
        exec(&mut b, "START TRANSACTION; UPDATE t SET v = 1 WHERE id = 1").await;
        let a_id = my_thread_id(&mut a).await;
        // `a` waits on b's row in `t`; once it waits, b closes the cycle on `u` and InnoDB picks
        // a victim. Two tables, since a flush between two updates of one hides the deadlock.
        let waiting = tokio::spawn(async move {
            let seen = states(&mut a, "UPDATE t SET v = 2 WHERE id = 1").await;
            (a, seen)
        });
        // Generous: under the full suite, other tests' FLUSH TABLES and open transactions on
        // the shared server can hold a's UPDATE back for seconds before it reaches the row lock.
        let deadline = Instant::now() + Duration::from_secs(60);
        // Only a's own row: the shared test server runs other tests' transactions too.
        let waits = format!(
            "SELECT COUNT(*) FROM information_schema.innodb_trx WHERE trx_state = 'LOCK WAIT' AND trx_mysql_thread_id = {a_id}"
        );
        while fx.db.scalar(&waits).await.as_deref() != Some("1") {
            assert!(Instant::now() < deadline, "{label}: a never waited");
            // InnoDB refreshes innodb_trx's snapshot only once nobody has read it for 100 ms, so
            // a faster poll keeps rereading the snapshot taken before `a` began to wait.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let limit = Duration::from_secs(120);
        let closing = states(&mut b, "UPDATE u SET v = 2 WHERE id = 1");
        let seen_b = tokio::time::timeout(limit, closing).await.expect("b ends");
        let (_a, seen_a) = tokio::time::timeout(limit, waiting)
            .await
            .expect("a ends")
            .unwrap();
        let mut both = [seen_a[0], seen_b[0]];
        both.sort_by_key(|(ok, _)| *ok);
        assert_eq!(both, [(false, Idle), (true, Open)], "{label}");
    }
}

/// Records, per flavor, what `DO 0` does to the failed statement's diagnostics; the
/// FORMAT.md residue rests on it. Each flavor is measured before anything is asserted.
#[tokio::test(flavor = "multi_thread")]
async fn do_0_clears_diagnostics_on_mysql_and_keeps_them_on_mariadb() {
    let mut measured = Vec::new();
    for (label, fx) in my_fixtures("").await {
        let mut c = fx.db.admin().await;
        c.query_drop(SETUP).await.unwrap();
        c.query_drop("INSERT INTO t VALUES (1, 0)").await.unwrap();
        // Set before the failures: a SET clears the diagnostics area itself.
        c.query_drop("SET @errno = NULL").await.unwrap();
        c.query_drop("START TRANSACTION").await.unwrap();
        let _ = c.query_drop("INSERT INTO t VALUES (1, 0)").await;
        c.query_drop("DO 0").await.unwrap();
        let warnings: Vec<(String, u32, String)> = c.query("SHOW WARNINGS").await.unwrap();
        let kept_warnings = warnings.iter().any(|(_, code, _)| *code == 1062);
        let _ = c.query_drop("INSERT INTO t VALUES (1, 0)").await;
        c.query_drop("DO 0").await.unwrap();
        let _ = c
            .query_drop("GET DIAGNOSTICS CONDITION 1 @errno = MYSQL_ERRNO")
            .await;
        let errno: Option<Option<u32>> = c.query_first("SELECT @errno").await.unwrap();
        let kept_errno = errno.flatten() == Some(1062);
        let _ = c.disconnect().await;
        measured.push((label, fx.db.flavor(), kept_warnings, kept_errno));
    }
    for (label, flavor, kept_warnings, kept_errno) in &measured {
        let keeps = *flavor == MyFlavor::Mariadb;
        assert_eq!(
            (*kept_warnings, *kept_errno),
            (keeps, keeps),
            "{label}: {measured:?}"
        );
    }
}

fn count(fx: &crate::support::MyFixture) -> impl std::future::Future<Output = Option<String>> + '_ {
    fx.db.scalar("SELECT COUNT(*) FROM t")
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_makes_the_work_visible_to_another_session() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        assert_eq!(s.transaction_state(), Idle, "{label}");
        s.begin().await.unwrap();
        assert_eq!(s.transaction_state(), Open, "{label}");
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        assert_eq!(count(&fx).await.as_deref(), Some("0"), "{label}");
        s.commit().await.unwrap();
        assert_eq!(s.transaction_state(), Idle, "{label}");
        assert_eq!(count(&fx).await.as_deref(), Some("1"), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rollback_and_a_dropped_session_leave_nothing() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        s.rollback().await.unwrap();
        assert_eq!(s.transaction_state(), Idle, "{label}");
        assert_eq!(count(&fx).await.as_deref(), Some("0"), "{label}");
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        let id = my_thread_id(&mut s).await;
        drop(s);
        // The server rolls back once the dropped connection closes, which frees the row.
        // Timing-dependent: the drop severs the socket in the background, and the server rolls
        // back only once it sees the close. Wait, bounded, for the row lock to go.
        let deadline = Instant::now() + Duration::from_secs(10);
        let gone = format!("SELECT COUNT(*) FROM information_schema.processlist WHERE id = {id}");
        while fx.db.scalar(&gone).await.as_deref() != Some("0") {
            assert!(
                Instant::now() < deadline,
                "{label}: the dropped session's transaction never ended"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut admin = fx.db.admin().await;
        admin
            .query_drop("INSERT INTO t VALUES (1, 0)")
            .await
            .unwrap();
        assert_eq!(count(&fx).await.as_deref(), Some("1"), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn typed_control_and_the_commands_agree() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        exec(&mut s, "BEGIN").await;
        assert_eq!(s.transaction_state(), Open, "{label}");
        assert!(
            matches!(s.begin().await, Err(TxnError::AlreadyOpen)),
            "{label}"
        );
        exec(&mut s, "COMMIT").await;
        assert!(
            matches!(s.commit().await, Err(TxnError::NotOpen)),
            "{label}"
        );
        assert!(
            matches!(s.rollback().await, Err(TxnError::NotOpen)),
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn begin_is_refused_on_a_read_only_session() {
    for (label, fx) in my_fixtures("read_only = true").await {
        let mut s = fx.session(SessionOptions::default()).await;
        assert!(
            matches!(s.begin().await, Err(TxnError::ReadOnly)),
            "{label}"
        );
        assert_eq!(s.transaction_state(), Idle, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_drains_a_parked_select_first() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)").await;
        {
            let mut script = s.script("SELECT id FROM t ORDER BY id");
            let pending = script.next().await.unwrap().unwrap();
            let mut limits = Limits::default();
            limits.max_rows = Some(1);
            limits.on_truncate = OnTruncate::Park;
            let mut stream = pending.execute(limits).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
        }
        s.commit().await.unwrap();
        assert_eq!(s.transaction_state(), Idle, "{label}");
        assert_eq!(count(&fx).await.as_deref(), Some("3"), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_killed_before_commit_is_commit_unknown() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        let id = my_thread_id(&mut s).await;
        fx.db
            .admin()
            .await
            .query_drop(format!("KILL {id}"))
            .await
            .unwrap();
        assert!(
            matches!(s.commit().await, Err(TxnError::CommitUnknown(_))),
            "{label}"
        );
        assert_eq!(s.transaction_state(), TxnState::Unknown, "{label}");
        assert_eq!(count(&fx).await.as_deref(), Some("0"), "{label}");
    }
}

/// A cancel whose KILL cannot reach the server severs a COMMIT the server may still finish,
/// so its outcome is unknown rather than a plain cancel.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_that_severs_a_blocked_commit_is_commit_unknown() {
    // The global read lock stops every write on its server, so each flavor gets its own.
    for (label, flavor) in [("mysql", MyFlavor::Mysql), ("mariadb", MyFlavor::Mariadb)] {
        let fx = my_fixture(my_throwaway(flavor).await, "");
        fx.db.admin().await.query_drop(SETUP).await.unwrap();
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        // A global read lock holds the COMMIT at the commit lock until it is released.
        let mut held = fx.db.admin().await;
        held.query_drop("FLUSH TABLES WITH READ LOCK")
            .await
            .unwrap();
        let cancel = s.cancel_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            cancel.cancel();
        });
        let committed = tokio::time::timeout(Duration::from_secs(20), s.commit())
            .await
            .expect("the cancel never ended the COMMIT");
        t.join().unwrap();
        held.query_drop("UNLOCK TABLES").await.unwrap();
        assert!(
            matches!(committed, Err(TxnError::CommitUnknown(_))),
            "{label}: {committed:?}"
        );
        assert_eq!(s.transaction_state(), TxnState::Unknown, "{label}");
    }
}

/// A settle that severs the connection, because a cancel's KILL cannot reach the server,
/// leaves no stale open state behind, so no COMMIT is claimed as sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_settle_that_severs_the_connection_reads_unknown() {
    for (label, fx) in my_fixtures("").await {
        let mut admin = fx.db.admin().await;
        admin.query_drop(SETUP).await.unwrap();
        admin.query_drop(NUMS_SQL).await.unwrap();
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (1, 0)").await;
        {
            let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c");
            let pending = script.next().await.unwrap().unwrap();
            let mut limits = Limits::default();
            limits.max_rows = Some(1);
            limits.on_truncate = OnTruncate::Park;
            let mut stream = pending.execute(limits).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
        }
        // The commit's settle drains the parked rest; the cancel lands during that drain.
        let cancel = s.cancel_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            cancel.cancel();
        });
        let committed = tokio::time::timeout(Duration::from_secs(20), s.commit())
            .await
            .expect("the settle never ended");
        t.join().unwrap();
        assert!(
            matches!(committed, Err(TxnError::Session(_))),
            "{label}: {committed:?}"
        );
        assert_eq!(s.transaction_state(), TxnState::Unknown, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_lost_in_a_block_says_what_was_kept() {
    let both = "INSERT INTO my VALUES (1); INSERT INTO t VALUES (1, 0)";
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        fx.exec("CREATE TABLE my (a INT) ENGINE=MyISAM").await;
        let proxy = MyProxy::start(&fx.db).await;
        let fx = fx.through(proxy.port());
        for (sql, commit, kept) in [
            (both, false, true),
            ("SELECT COUNT(*) FROM t", false, false),
            ("INSERT INTO t VALUES (2, 0)", true, false),
        ] {
            let mut s = fx.session(SessionOptions::default()).await;
            s.begin().await.unwrap();
            exec(&mut s, sql).await;
            assert_eq!(
                s.lost_block().is_some(),
                sql != "SELECT COUNT(*) FROM t",
                "{label}: {sql}"
            );
            if commit {
                s.commit().await.unwrap();
            }
            proxy.cut();
            let lost = tokio::time::timeout(
                Duration::from_secs(20),
                run(&mut s, "SELECT 1", Limits::default()),
            )
            .await
            .expect("the loss is noticed")
            .remove(0)
            .err()
            .expect("the loss is told");
            assert!(lost.closes_session(), "{label}: {sql}: {lost:?}");
            assert_eq!(lost.may_keep_writes(), kept, "{label}: {sql}: {lost:?}");
            let named = lost.to_string().contains(KEPT_WITHOUT_TRANSACTIONS);
            assert_eq!(named, kept, "{label}: {lost}");
        }
        assert_eq!(
            fx.db.scalar("SELECT COUNT(*) FROM my").await.as_deref(),
            Some("1")
        );
        let open = "SELECT COUNT(*) FROM t WHERE id = 1";
        assert_eq!(fx.db.scalar(open).await.as_deref(), Some("0"), "{label}");
    }
}

/// The KILL cannot reach the server, so the settle before the next statement meets the cancel.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_during_the_settle_is_not_the_next_statements() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(NUMS_SQL).await;
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cancel = s.cancel_handle();
        let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c; SELECT 2");
        {
            let pending = script.next().await.unwrap().unwrap();
            let mut limits = Limits::default();
            limits.max_rows = Some(1);
            limits.on_truncate = OnTruncate::Drain;
            let mut stream = pending.execute(limits).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
        }
        assert!(!script.failed_settling(), "{label}");
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            cancel.cancel();
        });
        let next = tokio::time::timeout(Duration::from_secs(30), script.next())
            .await
            .expect("the settle ends");
        t.join().unwrap();
        let e = next.expect("an error").err();
        assert!(matches!(e, Some(ExecuteError::Cancelled)), "{label}: {e:?}");
        assert!(script.failed_settling(), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capped_calls_own_late_error_waits_for_the_settle() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(
            "CREATE PROCEDURE p() BEGIN SELECT 1 AS n UNION ALL SELECT 2; \
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'too late'; END",
        )
        .await;
        let limit = Duration::from_secs(20);
        let mut s = fx.session(SessionOptions::default()).await;
        {
            let mut script = s.script("CALL p(); SELECT 2");
            {
                let pending = script.next().await.unwrap().unwrap();
                let mut limits = Limits::default();
                limits.max_rows = Some(1);
                limits.on_truncate = OnTruncate::Drain;
                let mut stream = pending.execute(limits).await.unwrap();
                assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
            }
            let next = tokio::time::timeout(limit, script.next()).await.unwrap();
            let next = next.expect("a second statement");
            assert_eq!(
                next.map(|p| p.sql().to_owned()).ok().as_deref(),
                Some("SELECT 2")
            );
            assert!(!script.failed_settling(), "{label}");
        }
        let late = tokio::time::timeout(limit, s.settle()).await.unwrap();
        assert!(
            matches!(&late, Err(ExecuteError::Database { message, .. }) if message == "too late"),
            "{label}: {late:?}"
        );
        assert!(s.settle().await.is_ok(), "{label}: told twice");
    }
}

/// The connection is cut once the script has run, so the state at rest is what decides.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_block_tells_only_of_writes_that_block_still_held() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        fx.exec("CREATE TABLE my (a INT) ENGINE=MyISAM").await;
        let proxy = MyProxy::start(&fx.db).await;
        let fx = fx.through(proxy.port());
        for (sql, kept) in [
            // Measured: MariaDB opens no block for a table without transactions alone. The write
            // was confirmed and stands, and nothing else was pending, so there is no more to tell.
            (
                "SET autocommit = 0; INSERT INTO my VALUES (1)",
                fx.db.flavor() == MyFlavor::Mysql,
            ),
            // A write after it does open one, and that one is lost.
            (
                "SET autocommit = 0; INSERT INTO my VALUES (1); INSERT INTO t VALUES (3, 0)",
                true,
            ),
            (
                "SET autocommit = 0; INSERT INTO my SELECT COUNT(*) FROM t",
                true,
            ),
            ("INSERT INTO my VALUES (1)", false),
            ("BEGIN; INSERT INTO t VALUES (1, 0); BEGIN", false),
            (
                "BEGIN; INSERT INTO t VALUES (2, 0); COMMIT AND CHAIN",
                false,
            ),
            ("BEGIN; INSERT INTO my VALUES (1); ROLLBACK AND CHAIN", true),
            (
                "START TRANSACTION WITH CONSISTENT SNAPSHOT; SELECT COUNT(*) FROM t",
                false,
            ),
        ] {
            let mut s = fx.session(SessionOptions::default()).await;
            exec(&mut s, sql).await;
            proxy.cut();
            let next = run(&mut s, "SELECT 1", Limits::default());
            let lost = tokio::time::timeout(Duration::from_secs(20), next)
                .await
                .expect("the loss is noticed")
                .remove(0)
                .err()
                .expect("the loss is told");
            assert!(lost.closes_session(), "{label}: {sql}: {lost:?}");
            assert_eq!(lost.may_keep_writes(), kept, "{label}: {sql}: {lost:?}");
        }
        let saved = fx.db.scalar("SELECT COUNT(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("2"), "{label}: both were committed");
    }
}

/// The procedure's row was committed on its own, so nothing may claim that it was rolled back.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_at_the_cap_outside_a_block_claims_no_rollback_at_the_close() {
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        fx.exec(
            "CREATE PROCEDURE p_slow() BEGIN INSERT INTO t VALUES (1, 0); \
             WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300) \
             SELECT REPEAT('x', 20000), SLEEP(0.1) FROM r; END",
        )
        .await;
        let limit = Duration::from_secs(30);
        let mut s = fx.session(SessionOptions::default()).await;
        let mut limits = Limits::default();
        limits.max_rows = Some(1);
        limits.on_truncate = OnTruncate::Drain;
        let mut ran = tokio::time::timeout(limit, run(&mut s, "CALL p_slow(); SELECT 2", limits))
            .await
            .expect("the cap ends it");
        let capped = ran.pop().and_then(Result::err);
        assert!(
            matches!(capped, Some(ExecuteError::StoppedAtDrainCap)),
            "{label}: {capped:?}"
        );
        let closed = tokio::time::timeout(limit, s.close()).await.unwrap();
        assert!(
            matches!(closed, Ok(()) | Err(ExecuteError::SessionClosed)),
            "{label}: {closed:?}"
        );
        let saved = fx.db.scalar("SELECT COUNT(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("1"), "{label}");
    }
}

/// Each case commits a row and opens a new block, so the server still reports one open.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_block_whose_call_committed_is_not_called_rolled_back() {
    lost_after_a_split("SELECT 1", "CALL p_split(); SELECT 1").await;
    // EXECUTE hides what it runs.
    lost_after_a_split("PREPARE s FROM 'CALL p_split()'", "EXECUTE s").await;
}

/// Runs `sql`, which commits through `p_split`, in a block, cuts the connection and checks what
/// is told.
async fn lost_after_a_split(before: &str, sql: &str) {
    for (label, fx) in my_fixtures("").await {
        fx.exec(SETUP).await;
        fx.exec(
            "CREATE PROCEDURE p_split() BEGIN INSERT INTO t VALUES (1, 0); COMMIT; \
             START TRANSACTION; INSERT INTO t VALUES (2, 0); END",
        )
        .await;
        let proxy = MyProxy::start(&fx.db).await;
        let fx = fx.through(proxy.port());
        let mut s = fx.session(SessionOptions::default()).await;
        exec(&mut s, before).await;
        s.begin().await.unwrap();
        exec(&mut s, sql).await;
        assert_eq!(s.transaction_state(), Open, "{label}: {sql}");
        proxy.cut();
        let next = run(&mut s, "SELECT 1", Limits::default());
        let lost = tokio::time::timeout(Duration::from_secs(20), next)
            .await
            .expect("the loss is noticed")
            .remove(0)
            .err()
            .expect("the loss is told");
        let told = lost.to_string();
        assert!(lost.may_keep_writes(), "{label}: {sql}: {told}");
        assert!(
            told.contains("not known what was saved") && !told.contains("rolled back"),
            "{label}: {sql}: {told}"
        );
        let saved = fx.db.scalar("SELECT COUNT(*) FROM t").await;
        assert_eq!(saved.as_deref(), Some("1"), "{label}: {sql}");
    }
}
