//! Cancel off the happy path: a KILL that cannot connect, a cancel during a settle's drain,
//! and a run dropped after its cancel, as MCP's until_cancelled does.
use crate::dropped_first_step::{closed, tells_both};
use crate::support;
use std::time::{Duration, Instant};

use crate::support::{Later, my_fixtures, my_thread_id, run, text};
use dbento_core::{ExecuteError, Limits, OnTruncate, Session, SessionOptions};
use dbento_testkit::NUMS_SQL;
use mysql_async::prelude::*;

#[tokio::test]
async fn a_cancel_whose_kill_cannot_connect_returns_at_once_and_closes_the_session() {
    for (label, fx) in my_fixtures("").await {
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cancel = s.cancel_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.cancel();
        });
        let started = Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(20),
            run(&mut s, "SELECT SLEEP(30)", Limits::default()),
        )
        .await
        .expect("the statement ran on");
        t.join().unwrap();
        assert!(
            matches!(r.last(), Some(Err(ExecuteError::Cancelled))),
            "{label}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{label}: {:?}",
            started.elapsed()
        );
        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{label}");
    }
}

#[tokio::test]
async fn a_cancel_during_a_settle_drain_stops_the_drained_statement() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(NUMS_SQL).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        // Taken while the session is idle: the id names the connection the drain runs on.
        let id = my_thread_id(&mut s).await;
        {
            let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c");
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
        }
        s.cancel_handle().cancel();
        let settled = s.settle().await;
        assert!(
            matches!(settled, Err(ExecuteError::Cancelled)),
            "{label}: {settled:?}"
        );
        assert!(
            fx.quiet_within(&id, Duration::from_secs(10)).await,
            "{label}: the drained statement still runs on the server"
        );
        let after = run(&mut s, "SELECT 7", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(after.rows, vec![vec![text("7")]], "{label}");
    }
}

#[tokio::test]
async fn a_cancelled_and_dropped_run_stops_the_statement_on_the_server() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        let cancel = s.cancel_handle();
        {
            let mut work = std::pin::pin!(run(&mut s, "SELECT SLEEP(30)", Limits::default()));
            let early = tokio::time::timeout(Duration::from_millis(500), &mut work).await;
            assert!(early.is_err(), "{label}");
            cancel.cancel();
        }
        assert!(
            fx.quiet_within(&id, Duration::from_secs(5)).await,
            "{label}: the sleep runs on"
        );
        let next = run(&mut s, "SELECT 7", Limits::default()).await.remove(0);
        assert!(
            matches!(&next, Ok(r) if r.rows == vec![vec![text("7")]])
                || matches!(next, Err(ExecuteError::SessionClosed)),
            "{label}"
        );
    }
}

/// Connection options for `fx`'s database, for a client on a runtime of its own.
fn admin_opts(fx: &support::MyFixture) -> mysql_async::OptsBuilder {
    mysql_async::OptsBuilder::default()
        .ip_or_hostname(fx.db.host())
        .tcp_port(fx.db.port())
        .user(Some(fx.db.user()))
        .pass(Some(fx.db.password()))
        .db_name(Some(fx.db.database()))
}

#[tokio::test(flavor = "current_thread")]
async fn a_cancel_stops_the_statement_while_the_session_runtime_is_blocked() {
    for (label, fx) in my_fixtures("").await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        let cancel = s.cancel_handle();
        let mut work = std::pin::pin!(run(&mut s, "SELECT SLEEP(30)", Limits::default()));
        let early = tokio::time::timeout(Duration::from_millis(500), &mut work).await;
        assert!(early.is_err(), "{label}");
        // The watcher has a thread and runtime of its own; this runtime's thread then sleeps
        // without awaiting, so nothing on it is polled while the KILL must land.
        let admin = admin_opts(&fx);
        let watcher = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let mut conn = mysql_async::Conn::new(admin).await.unwrap();
                let sql = format!(
                    "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                     WHERE ID = {id} AND INFO IS NOT NULL"
                );
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut gone = false;
                while !gone && Instant::now() < deadline {
                    let busy: Option<u64> = conn.query_first(sql.as_str()).await.unwrap();
                    gone = busy == Some(0);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                let _ = conn.disconnect().await;
                gone
            })
        });
        cancel.cancel();
        std::thread::sleep(Duration::from_secs(6));
        assert!(
            watcher.join().unwrap(),
            "{label}: the query outlived the blocked runtime"
        );
        let r = tokio::time::timeout(Duration::from_secs(20), &mut work)
            .await
            .expect("the cancel never arrived");
        assert!(
            matches!(r.last(), Some(Err(ExecuteError::Cancelled))),
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_cancelled_hot_stream_returns_at_once_and_the_session_goes_on() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(NUMS_SQL).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let cancel = s.cancel_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.cancel();
            Instant::now()
        });
        let sql = "SELECT a.n FROM nums a, nums b, nums c";
        let r = tokio::time::timeout(Duration::from_secs(20), run(&mut s, sql, Limits::default()))
            .await
            .expect("the cancel never arrived");
        let returned = Instant::now();
        let asked = t.join().unwrap();
        assert!(
            matches!(r.last(), Some(Err(ExecuteError::Cancelled))),
            "{label}"
        );
        assert!(
            returned.duration_since(asked) < Duration::from_millis(1500),
            "{label}: returned {:?} after the cancel",
            returned.duration_since(asked)
        );
        let after = run(&mut s, "SELECT 7", Limits::default())
            .await
            .remove(0)
            .unwrap();
        assert_eq!(after.rows, vec![vec![text("7")]], "{label}");
    }
}

#[tokio::test]
async fn a_kill_from_elsewhere_after_a_cancel_is_reported_as_the_server_error() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(NUMS_SQL).await.unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        let cancel = s.cancel_handle();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            cancel.cancel();
        });
        let first = run(&mut s, "SELECT SLEEP(30)", Limits::default()).await;
        t.join().unwrap();
        assert!(
            matches!(first.last(), Some(Err(ExecuteError::Cancelled))),
            "{label}"
        );
        {
            let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c");
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
        }
        fx.db
            .admin()
            .await
            .query_drop(format!("KILL QUERY {id}"))
            .await
            .unwrap();
        let settled = s.settle().await;
        assert!(
            matches!(&settled, Err(ExecuteError::Database { code, .. }) if code == "1317"),
            "{label}: {settled:?}"
        );
    }
}

#[tokio::test]
async fn a_stream_cancel_whose_kill_cannot_connect_closes_the_session_at_once() {
    for (label, fx) in my_fixtures("").await {
        fx.db.admin().await.query_drop(NUMS_SQL).await.unwrap();
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let cancel = s.cancel_handle();
        {
            let mut script = s.script("SELECT a.n FROM nums a, nums b, nums c");
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some(), "{label}");
            cancel.cancel();
            let stopped = stream.next_batch().await;
            assert!(matches!(stopped, Err(ExecuteError::Cancelled)), "{label}");
        }
        // The drain the KILL cannot end would run to the 10 s cap; the session is severed instead.
        let started = Instant::now();
        let settled = s.settle().await;
        assert!(
            matches!(settled, Err(ExecuteError::SessionClosed)),
            "{label}: {settled:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{label}: waited {:?}",
            started.elapsed()
        );
    }
}

/// Runs `sql`, cuts it under Drain after its first row and cancels what is left of it.
async fn cut_then_cancel(s: &mut Session, sql: &str, label: &str) {
    let cancel = s.cancel_handle();
    let mut limits = Limits::default();
    limits.max_rows = Some(1);
    limits.on_truncate = OnTruncate::Drain;
    let mut script = s.script(sql);
    let pending = script.next().await.unwrap().unwrap();
    let mut stream = pending.execute(limits).await.unwrap();
    while stream.next_batch().await.unwrap().is_some() {}
    let cut = stream.outcome().is_some_and(|o| o.truncated);
    assert!(cut, "{label}: not cut");
    cancel.cancel();
}

/// `outlive()` returns two rows, sleeps, then saves one.
async fn outliving_call(fx: &support::MyFixture) {
    let mut admin = fx.db.admin().await;
    for sql in [
        NUMS_SQL,
        "CREATE TABLE t_outlive (id INT) ENGINE=InnoDB",
        "CREATE PROCEDURE outlive() BEGIN SELECT n FROM nums ORDER BY n LIMIT 2; \
         DO SLEEP(60); INSERT INTO t_outlive VALUES (1); END",
    ] {
        admin.query_drop(sql).await.unwrap();
    }
}

const HUGE: &str = "SELECT a.n FROM nums a, nums b, nums c";

// The connection is cut under a CALL nobody could stop, so it may still save its row, and the
// first answer after the cancel has to say so.
#[tokio::test]
async fn a_cut_write_whose_kill_cannot_connect_is_unconfirmed_once() {
    for (server, mut fx) in my_fixtures("").await {
        outliving_call(&fx).await;
        for (sql, closes) in [
            ("CALL outlive()", false),
            ("CALL outlive()", true),
            (HUGE, false),
            (HUGE, true),
        ] {
            let label = format!("{server} {sql}, closes {closes}");
            // The proxy lets only its first connection through, so each session gets its own.
            fx = fx.proxied(Later::Refuse).await;
            let mut s = fx.session(SessionOptions::default()).await;
            let id = my_thread_id(&mut s).await;
            cut_then_cancel(&mut s, sql, &label).await;
            let started = Instant::now();
            let first = if closes {
                s.close().await
            } else {
                let first = s.settle().await;
                let again = s.settle().await;
                assert!(
                    matches!(again, Err(ExecuteError::SessionClosed)),
                    "{label}: {again:?}"
                );
                first
            };
            let took = started.elapsed();
            // Nothing else ends the CALL left behind; one that already ended is fine too.
            let mut admin = fx.db.admin().await;
            let _ = admin.query_drop(format!("KILL {id}")).await;
            assert!(took < Duration::from_secs(5), "{label}: {took:?}");
            let told = match first {
                Err(ExecuteError::WriteUnconfirmed) => sql != HUGE,
                Err(ExecuteError::Cancelled) => sql == HUGE,
                _ => false,
            };
            assert!(told, "{label}: {first:?}");
        }
    }
}

// The stop that never arrived hides behind the earlier CALL's error, and so does the CALL it left
// running, so the close tells of both.
#[tokio::test]
async fn closing_on_a_cut_write_whose_kill_cannot_connect_tells_an_earlier_failure_too() {
    for (label, fx) in my_fixtures("").await {
        outliving_call(&fx).await;
        fx.exec("CREATE TABLE t_failed (id INT PRIMARY KEY) ENGINE=InnoDB")
            .await;
        fx.exec(
            "CREATE PROCEDURE fails() BEGIN SELECT n FROM nums ORDER BY n LIMIT 2; \
             INSERT INTO t_failed VALUES (1), (1); END",
        )
        .await;
        let fx = fx.proxied(Later::Refuse).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        let mut limits = Limits::default();
        limits.max_rows = Some(1);
        run(&mut s, "CALL fails()", limits).await.remove(0).unwrap();
        cut_then_cancel(&mut s, "CALL outlive()", &label).await;
        let c = closed(s).await;
        let mut admin = fx.db.admin().await;
        let _ = admin.query_drop(format!("KILL {id}")).await;
        tells_both(&label, &c, "Duplicate entry");
    }
}

// Here the server says that the kill ended the statement, a CALL that may write included, so
// nothing is unconfirmed.
#[tokio::test]
async fn a_cut_statement_whose_kill_arrives_is_cancelled_and_keeps_the_session() {
    for (server, fx) in my_fixtures("").await {
        outliving_call(&fx).await;
        fx.exec(&format!(
            "CREATE PROCEDURE scans() BEGIN SELECT n FROM nums ORDER BY n LIMIT 2; {HUGE}; END"
        ))
        .await;
        for sql in ["CALL scans()", HUGE] {
            let label = format!("{server} {sql}");
            let mut s = fx.session(SessionOptions::default()).await;
            cut_then_cancel(&mut s, sql, &label).await;
            let settled = s.settle().await;
            assert!(
                matches!(settled, Err(ExecuteError::Cancelled)),
                "{label}: {settled:?}"
            );
            let after = run(&mut s, "SELECT 7", Limits::default())
                .await
                .remove(0)
                .unwrap();
            assert_eq!(after.rows, vec![vec![text("7")]], "{label}");
            cut_then_cancel(&mut s, sql, &label).await;
            let closed = s.close().await;
            assert!(
                matches!(closed, Err(ExecuteError::Cancelled)),
                "{label}: {closed:?}"
            );
        }
    }
}
