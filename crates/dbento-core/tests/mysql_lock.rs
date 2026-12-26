//! Read-only MySQL and MariaDB statements run under a lock they cannot end: nothing they do
//! changes a table, reads answer as before, and nothing stays open on the server.
use std::time::Duration;

use crate::support::{MyFixture, Ran, my_fixture, my_fixtures, my_thread_id, run, text};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions};
use dbento_testkit::{KNOWN_LOCK, MyProxy, mariadb_db, prepare_ways, untouched, ways_through};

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

/// The session answers, and its connection holds no transaction, open or prepared.
async fn at_rest(fx: &MyFixture, s: &mut Session, id: &str, label: &str) {
    let ran = one(s, "SELECT 7")
        .await
        .unwrap_or_else(|e| panic!("{label}: {e}"));
    assert_eq!(ran.rows, vec![vec![text("7")]], "{label}");
    s.settle().await.unwrap();
    left_nothing(fx, id, label).await;
}

async fn left_nothing(fx: &MyFixture, id: &str, label: &str) {
    let open = format!(
        "SELECT COUNT(*) FROM information_schema.INNODB_TRX WHERE trx_mysql_thread_id = {id}"
    );
    for tries in 0.. {
        if fx.db.scalar(&open).await.as_deref() == Some("0") {
            break;
        }
        assert!(tries < 100, "{label}: a transaction is still open");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(fx.db.scalar("XA RECOVER").await, None, "{label}: prepared");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_known_way_through_changes_a_table() {
    for (label, fx) in my_fixtures("").await {
        prepare_ways(&fx.db).await;
        let mut s = fx.session(forced()).await;
        for sql in ways_through(&fx.db) {
            let r = one(&mut s, &sql).await;
            let same = untouched(&fx.db).await;
            assert!(same, "{label}: {sql}: {:?}", r.err());
            assert!(
                !r.is_err_and(|e| e.closes_session()),
                "{label}: {sql}: closed"
            );
        }
        let id = my_thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
        assert!(untouched(&fx.db).await, "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_server_keeps_out_of_a_lock_is_a_read_only_violation() {
    for (label, fx) in my_fixtures("").await {
        prepare_ways(&fx.db).await;
        let mut s = fx.session(forced()).await;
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
        let id = my_thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
        // A writable session takes no lock.
        let mut w = fx.session(SessionOptions::default()).await;
        assert!(one(&mut w, "ANALYZE TABLE t").await.is_ok(), "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn losing_the_lock_mid_session_refuses_the_statement_and_quotes_no_id() {
    for (label, fx) in my_fixtures("").await {
        let proxy = MyProxy::start(&fx.db).await;
        let fx = fx.through(proxy.port());
        let mut s = fx.session(forced()).await;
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
        prepare_ways(&fx.db).await;
        let proxy = MyProxy::start(&fx.db).await;
        proxy.refuse_locks(true);
        let fx = fx.through(proxy.port());
        let mut s = fx.session(forced()).await;
        // The fence is fixed at connect, so a lock offered later changes nothing.
        proxy.refuse_locks(false);
        assert!(one(&mut s, "CHECK TABLE t").await.is_ok(), "{label}");
        assert!(one(&mut s, "SELECT a FROM t").await.is_ok(), "{label}");
        let r = one(&mut s, "DELETE FROM t").await;
        assert!(
            matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: {:?}",
            r.err()
        );
        assert!(untouched(&fx.db).await, "{label}");
    }
}

// Only MariaDB runs dynamic SQL that could name the lock, and no statement can learn the id. The
// proxy hands it over here, to show what Dbento does if one ever did.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_told_its_id_escapes_and_the_session_says_so() {
    let fx = my_fixture(mariadb_db().await, "");
    prepare_ways(&fx.db).await;
    let proxy = MyProxy::start(&fx.db).await;
    let fx = fx.through(proxy.port());
    let mut s = fx.session(forced()).await;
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
        !untouched(&fx.db).await,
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
        fx.exec("CREATE PROCEDURE p_again() BEGIN SET autocommit = 0; SET autocommit = 1; END")
            .await;
        let mut s = fx.session(forced()).await;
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
        let id = my_thread_id(&mut s).await;
        at_rest(&fx, &mut s, &id, &label).await;
    }
}
