//! MySQL and MariaDB manual transactions: the state the driver publishes, then
//! `Session::begin`, `commit` and `rollback`.
use crate::support::{Cell, my_fixtures, my_thread_id, pending_states, run, states};
use TxnState::{Idle, Open};
use dbento_core::{Limits, Session, SessionOptions, TxnState};
use dbento_testkit::MyFlavor;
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
        let mut admin = fx.db.admin().await;
        admin.query_drop(SETUP).await.unwrap();
        admin
            .query_drop("INSERT INTO t VALUES (1, 0), (2, 0)")
            .await
            .unwrap();
        let mut a = fx.session(SessionOptions::default()).await;
        let mut b = fx.session(SessionOptions::default()).await;
        exec(&mut a, "START TRANSACTION; UPDATE t SET v = 1 WHERE id = 1").await;
        exec(&mut b, "START TRANSACTION; UPDATE t SET v = 1 WHERE id = 2").await;
        let a_id = my_thread_id(&mut a).await;
        // `a` waits on b's row; once it waits, b closes the cycle and InnoDB picks a victim.
        let waiting = tokio::spawn(async move {
            let seen = states(&mut a, "UPDATE t SET v = 2 WHERE id = 2").await;
            (a, seen)
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        // Only a's own row: the shared test server runs other tests' transactions too.
        let waits = format!(
            "SELECT COUNT(*) FROM information_schema.innodb_trx WHERE trx_state = 'LOCK WAIT' AND trx_mysql_thread_id = {a_id}"
        );
        while fx.db.scalar(&waits).await.as_deref() != Some("1") {
            assert!(Instant::now() < deadline, "{label}: a never waited");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let seen_b = states(&mut b, "UPDATE t SET v = 2 WHERE id = 1").await;
        let (_a, seen_a) = waiting.await.unwrap();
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
