//! A write whose `execute` is dropped before its first answer: what `settle`, `close` and the
//! next statement report on each engine, and what the database holds once the write has ended.
use std::time::{Duration, Instant};

use crate::support::{run, text};
use dbento_core::{ExecuteError, Limits, Session};

/// Starts `sql` and drops its execute while the server is still on it.
pub(crate) async fn abandon(s: &mut Session, sql: &str) {
    abandon_with(s, sql, Limits::default()).await;
}

/// `abandon` under `limits`.
async fn abandon_with(s: &mut Session, sql: &str, limits: Limits) {
    let mut script = s.script(sql);
    abandon_piece(&mut script, limits).await;
}

/// Takes the script's next statement and drops its execute while the server is still on it;
/// the script stays usable for the pieces after it.
async fn abandon_piece(script: &mut dbento_core::Script<'_>, limits: Limits) {
    let pending = script.next().await.unwrap().unwrap();
    let gave_up = tokio::time::timeout(Duration::from_millis(300), pending.execute(limits)).await;
    if let Ok(answer) = gave_up {
        panic!("the write answered within 300 ms: {:?}", answer.map(|_| ()));
    }
}

/// Fails a test that hangs. Its connections, and so its locks, are gone before the panic.
pub(crate) async fn bounded(test: impl std::future::Future<Output = ()>) {
    let ended = tokio::time::timeout(Duration::from_secs(60), test).await;
    assert!(ended.is_ok(), "the test did not finish within 60 s");
}

/// Settles `s`, failing the test if it never returns.
pub(crate) async fn settled(s: &mut Session) -> Result<(), ExecuteError> {
    tokio::time::timeout(Duration::from_secs(15), s.settle())
        .await
        .expect("settle returns")
}

/// Starts a settle and drops it after `after`, while it still waits.
pub(crate) async fn dropped_settle(s: &mut Session, after: Duration) {
    let r = tokio::time::timeout(after, s.settle()).await;
    assert!(r.is_err(), "the settle ended early: {r:?}");
}

/// Closes `s`, failing the test if it never returns.
pub(crate) async fn closed(s: Session) -> Result<(), ExecuteError> {
    tokio::time::timeout(Duration::from_secs(15), s.close())
        .await
        .expect("close returns")
}

/// Whether `r` is Postgres's unique violation.
pub(crate) fn duplicate_key(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::Database { code, .. }) if code == "23505")
}

/// Whether `r` is Postgres's division by zero.
pub(crate) fn division_by_zero(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::Database { code, .. }) if code == "22012")
}

/// `r` must tell both lost writes: the error `earlier` of the first, and that a later one may or
/// may not have been saved.
pub(crate) fn tells_both(label: &str, r: &Result<(), ExecuteError>, earlier: &str) {
    let Err(
        e @ ExecuteError::AnswerLost {
            reason,
            session_open: false,
            ..
        },
    ) = r
    else {
        panic!("{label}: {r:?}");
    };
    assert!(e.write_unconfirmed(), "{label}: {e}");
    assert!(
        reason.starts_with("an earlier statement failed: ") && reason.contains(earlier),
        "{label}: {reason}"
    );
}

/// Polls `probe` every 100 ms until it holds, for up to 10 s.
pub(crate) async fn until<F, Fut>(mut probe: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if probe().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// The first cell of the first row of `sql`, run on `s`.
async fn first_cell(s: &mut Session, sql: &str) -> crate::support::Cell {
    run(s, sql, Limits::default())
        .await
        .remove(0)
        .unwrap()
        .rows
        .remove(0)
        .remove(0)
}

pub(crate) use postgres::polled_once;

mod postgres {
    use super::*;
    use std::future::Future;

    use crate::pg_failed_commit::rolled_back;
    use crate::support::pg_proxy::{
        Cancels, late_ready_fixture, proxied_fixture, uncancellable_fixture,
    };
    use crate::support::{PgFixture, collect, named, pg_fixture, values as bind};
    use dbento_core::{
        Engine, ExplainMode, IntrospectError, OnTruncate, SessionOptions, TxnError, TxnState,
        explain_request,
    };
    use std::sync::atomic::Ordering;

    /// The holder's open insert of `(1, 'holder')`, which the session's insert of key 1 waits on.
    const HOLD_KEY: &str = "BEGIN; INSERT INTO t VALUES (1, 'holder')";

    /// The holder's advisory lock, which `GATED_READ` waits on. A table lock would block the
    /// read's prepare as well, before its execute could be dropped.
    const HOLD_ADVISORY: &str = "SELECT pg_advisory_lock(42)";
    const GATED_READ: &str = "SELECT pg_advisory_xact_lock_shared(42)";

    /// `GATED_READ` that fails once it has the lock: void's text is empty, so it divides by zero.
    const GATED_FAILURE: &str = "SELECT 1 / length(pg_advisory_xact_lock_shared(42)::text)";

    fn read_only() -> SessionOptions {
        let mut opts = SessionOptions::default();
        opts.force_read_only = true;
        opts
    }

    /// Waits until the backend `pid` is waiting on a lock.
    async fn waiting_on_a_lock(fx: &PgFixture, pid: &str) -> bool {
        let probe = format!(
            "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid} AND wait_event_type = 'Lock'"
        );
        until(|| async { fx.db.scalar(&probe).await.as_deref() == Some("1") }).await
    }

    /// Waits until the backend `pid` sits idle outside any transaction and holds no advisory lock.
    async fn idle_and_unlocked(fx: &PgFixture, pid: &str) -> bool {
        let probe = format!(
            "SELECT (count(*) FILTER (WHERE a.state = 'idle'))::text || ',' || \
             (SELECT count(*) FROM pg_locks l WHERE l.pid = {pid} AND l.locktype = 'advisory')::text \
             FROM pg_stat_activity a WHERE a.pid = {pid}"
        );
        until(|| async { fx.db.scalar(&probe).await.as_deref() == Some("1,0") }).await
    }

    /// A session whose statements on `t` wait on a second connection's open transaction.
    struct Held {
        fx: PgFixture,
        holder: tokio_postgres::Client,
        s: Session,
        pid: String,
    }

    /// Creates `t(k, v)`, runs `lock` on a holder connection and opens a session with `opts`.
    /// Nothing is abandoned and the holder stays open.
    async fn behind_a_holder(opts: SessionOptions, lock: &str) -> Held {
        behind_a_holder_on(pg_fixture("").await, opts, lock).await
    }

    /// `behind_a_holder` with the session on `fx`.
    async fn behind_a_holder_on(fx: PgFixture, opts: SessionOptions, lock: &str) -> Held {
        let holder = fx.db.admin().await;
        holder
            .batch_execute("CREATE TABLE t(k int PRIMARY KEY, v text)")
            .await
            .unwrap();
        holder.batch_execute(lock).await.unwrap();
        let mut s = fx.session(opts).await;
        let pid = match first_cell(&mut s, "SELECT pg_backend_pid()::text").await {
            crate::support::Cell::Text(t) => t,
            other @ (crate::support::Cell::Null | crate::support::Cell::Bytes(_)) => {
                panic!("{other:?}")
            }
        };
        Held { fx, holder, s, pid }
    }

    /// Waits until the backend `pid` is no longer running a statement.
    async fn not_active(fx: &PgFixture, pid: &str) -> bool {
        let busy = format!(
            "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid} AND state = 'active'"
        );
        until(|| async { fx.db.scalar(&busy).await.as_deref() == Some("0") }).await
    }

    /// Every `v` in `t` in key order, comma separated, through a separate connection.
    async fn values(fx: &PgFixture) -> Option<String> {
        fx.db
            .scalar("SELECT string_agg(v, ',' ORDER BY k) FROM t")
            .await
    }

    /// A read-only session's read, dropped while it waits on the holder, which then cancels
    /// it, so the read ends in an error nobody may report.
    async fn dropped_read_that_fails(limits: Limits) -> (PgFixture, Session, String) {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(read_only(), HOLD_ADVISORY).await;
        abandon_with(&mut s, GATED_READ, limits).await;
        assert!(waiting_on_a_lock(&fx, &pid).await, "the read never waited");
        holder
            .batch_execute(&format!(
                "SELECT pg_cancel_backend({pid}); SELECT pg_advisory_unlock(42)"
            ))
            .await
            .unwrap();
        (fx, s, pid)
    }

    #[tokio::test]
    async fn a_dropped_read_on_a_read_only_session_stays_quiet() {
        let (fx, mut s, pid) = dropped_read_that_fails(Limits::default()).await;
        settled(&mut s).await.unwrap();
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        assert!(
            idle_and_unlocked(&fx, &pid).await,
            "the session is not idle"
        );
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_slow_read_is_cancelled() {
        let fx = pg_fixture("").await;
        let mut s = fx.session(read_only()).await;
        abandon(&mut s, "SELECT pg_sleep(30)").await;
        let r = tokio::time::timeout(Duration::from_secs(5), s.settle()).await;
        assert!(matches!(r, Ok(Ok(()))), "{r:?}");
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_read_inside_a_transaction_is_not_cancelled() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_ADVISORY).await;
        s.begin().await.unwrap();
        abandon(&mut s, GATED_READ).await;
        assert!(waiting_on_a_lock(&fx, &pid).await, "the read never waited");
        // The settle starts while the read still waits, so a wrong cancel would fail the block.
        let (r, ()) = tokio::join!(settled(&mut s), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(
                waiting_on_a_lock(&fx, &pid).await,
                "the read stopped waiting before the holder let go"
            );
            holder
                .batch_execute("SELECT pg_advisory_unlock(42)")
                .await
                .unwrap();
        });
        r.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Open);
        s.rollback().await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_read_under_close_keeps_the_session() {
        let mut limits = Limits::default();
        limits.on_truncate = OnTruncate::Close;
        let (_fx, mut s, _pid) = dropped_read_that_fails(limits).await;
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
    }

    /// A session with a 300 ms drain cap whose insert is dropped while it waits on a holder
    /// that keeps its lock, so only the cap can end the wait.
    async fn dropped_past_a_short_cap() -> Held {
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(300));
        let mut held = behind_a_holder(opts, HOLD_KEY).await;
        abandon(&mut held.s, "INSERT INTO t VALUES (1, 'session')").await;
        assert!(
            waiting_on_a_lock(&held.fx, &held.pid).await,
            "the insert never waited"
        );
        held
    }

    /// Rolls the holder back and waits until the session's backend is gone, then checks that
    /// the stopped insert left nothing behind.
    async fn gone_and_empty(fx: &PgFixture, holder: &tokio_postgres::Client, pid: &str) {
        holder.batch_execute("ROLLBACK").await.unwrap();
        let alive = format!("SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid}");
        assert!(
            until(|| async { fx.db.scalar(&alive).await.as_deref() == Some("0") }).await,
            "the session's backend never went away"
        );
        assert_eq!(values(fx).await, None, "the stopped insert left a row");
    }

    #[tokio::test]
    async fn a_dropped_write_past_the_cap_is_stopped() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = dropped_past_a_short_cap().await;
        let r = tokio::time::timeout(Duration::from_secs(5), s.settle()).await;
        assert!(
            matches!(r, Ok(Err(ExecuteError::StoppedAtDrainCap))),
            "{r:?}"
        );
        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert!(
            matches!(next, Err(ExecuteError::SessionClosed)),
            "{:?}",
            next.map(|_| ())
        );
        gone_and_empty(&fx, &holder, &pid).await;
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_past_the_cap_reports_it_stopped() {
        let Held { fx, holder, s, pid } = dropped_past_a_short_cap().await;
        let c = tokio::time::timeout(Duration::from_secs(5), s.close()).await;
        assert!(
            matches!(c, Ok(Err(ExecuteError::StoppedAtDrainCap))),
            "{c:?}"
        );
        gone_and_empty(&fx, &holder, &pid).await;
    }

    #[tokio::test]
    async fn dropping_the_session_after_a_dropped_write_past_the_cap_stops_it() {
        let Held { fx, holder, s, pid } = dropped_past_a_short_cap().await;
        drop(s);
        // The holder keeps its lock, so only the cap can end the backend within 5 s.
        let alive = format!("SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid}");
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            while fx.db.scalar(&alive).await.as_deref() != Some("0") {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "the session's backend outlived the cap");
        gone_and_empty(&fx, &holder, &pid).await;
    }

    /// Runs `scenario` on a runtime and thread of its own, since a drain that spins blocks its
    /// thread and no timer inside that runtime could fire.
    fn on_its_own_thread<F>(scenario: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(scenario);
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(()) => worker.join().unwrap(),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::panic::resume_unwind(worker.join().unwrap_err())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the drain never returned"),
        }
    }

    /// Ends exactly the backend `pid`, which this test opened.
    async fn terminate(holder: &tokio_postgres::Client, pid: &str) {
        holder
            .batch_execute(&format!("SELECT pg_terminate_backend({pid})"))
            .await
            .unwrap();
    }

    async fn dropped_insert_that_waits() -> Held {
        let mut held = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        abandon(&mut held.s, "INSERT INTO t VALUES (1, 'session')").await;
        assert!(
            waiting_on_a_lock(&held.fx, &held.pid).await,
            "the insert never waited"
        );
        held
    }

    #[test]
    fn a_connection_that_ends_while_a_dropped_write_drains_reports_it_unconfirmed() {
        on_its_own_thread(async {
            let Held {
                fx: _fx,
                holder,
                mut s,
                pid,
            } = dropped_insert_that_waits().await;
            let (r, ()) = tokio::join!(s.settle(), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                terminate(&holder, &pid).await;
            });
            assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
        });
    }

    #[test]
    fn a_connection_that_ends_after_its_session_was_dropped_leaves_the_runtime_running() {
        on_its_own_thread(async {
            let Held { fx, holder, s, pid } = dropped_insert_that_waits().await;
            drop(s);
            tokio::time::sleep(Duration::from_millis(300)).await;
            terminate(&holder, &pid).await;
            assert!(not_active(&fx, &pid).await, "the backend never ended");
            tokio::time::sleep(Duration::from_millis(300)).await;
            holder.batch_execute("ROLLBACK").await.unwrap();
        });
    }

    #[tokio::test]
    async fn a_settle_dropped_while_a_write_drains_leaves_its_error_for_the_next() {
        let Held {
            fx, holder, mut s, ..
        } = dropped_insert_that_waits().await;
        dropped_settle(&mut s, Duration::from_millis(200)).await;
        holder.batch_execute("COMMIT").await.unwrap();
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("holder"));
    }

    #[tokio::test]
    async fn settles_dropped_again_and_again_share_one_drain_cap() {
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_secs(1));
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(opts, HOLD_KEY).await;
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        assert!(
            waiting_on_a_lock(&fx, &pid).await,
            "the insert never waited"
        );
        let mut last = None;
        for _ in 0..50 {
            if let Ok(r) = tokio::time::timeout(Duration::from_millis(100), s.settle()).await {
                last = Some(r);
                break;
            }
        }
        assert!(
            matches!(last, Some(Err(ExecuteError::StoppedAtDrainCap))),
            "{last:?}"
        );
        gone_and_empty(&fx, &holder, &pid).await;
    }

    /// Waits until the backend `pid` is gone while the holder keeps its lock, so only the cap
    /// can have ended it.
    async fn stopped_at_the_cap(fx: &PgFixture, pid: &str) -> bool {
        let alive = format!("SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid}");
        until(|| async { fx.db.scalar(&alive).await.as_deref() == Some("0") }).await
    }

    #[tokio::test]
    async fn a_close_dropped_while_a_write_drains_still_stops_it_at_the_cap() {
        let Held { fx, holder, s, pid } = dropped_past_a_short_cap().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), s.close())
                .await
                .is_err()
        );
        assert!(
            stopped_at_the_cap(&fx, &pid).await,
            "the backend outlived the cap"
        );
        gone_and_empty(&fx, &holder, &pid).await;
    }

    #[tokio::test]
    async fn a_session_dropped_after_a_dropped_settle_still_stops_its_write_at_the_cap() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = dropped_past_a_short_cap().await;
        dropped_settle(&mut s, Duration::from_millis(100)).await;
        drop(s);
        assert!(
            stopped_at_the_cap(&fx, &pid).await,
            "the backend outlived the cap"
        );
        gone_and_empty(&fx, &holder, &pid).await;
    }

    #[test]
    fn closing_while_the_connection_ends_mid_drain_reports_the_write_unconfirmed() {
        on_its_own_thread(async {
            let Held {
                fx: _fx,
                holder,
                s,
                pid,
            } = dropped_insert_that_waits().await;
            let (c, ()) = tokio::join!(s.close(), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                terminate(&holder, &pid).await;
            });
            assert!(matches!(c, Err(ExecuteError::WriteUnconfirmed)), "{c:?}");
        });
    }

    /// `stubborn(deadline, fail)` sleeps until `deadline`, swallowing every cancel, then returns
    /// `'session'`; with `fail` a caught cancel raises a unique violation. Postgres may signal
    /// one cancel twice, so the nap and the outer handler catch the second as well.
    const STUBBORN: &str = "CREATE TABLE t(k int PRIMARY KEY, v text); \
        CREATE FUNCTION stubborn(deadline timestamptz, fail bool) RETURNS text \
        LANGUAGE plpgsql VOLATILE AS $$ BEGIN \
          WHILE clock_timestamp() < deadline LOOP \
            BEGIN \
              BEGIN PERFORM pg_sleep(greatest(0, \
                extract(epoch FROM deadline - clock_timestamp())::float8)); \
              EXCEPTION WHEN query_canceled THEN PERFORM pg_sleep(0.2); END; \
            EXCEPTION WHEN query_canceled THEN NULL; END; \
            IF fail AND clock_timestamp() < deadline THEN \
              RAISE EXCEPTION 'gave up' USING ERRCODE = '23505'; END IF; \
          END LOOP; \
          RETURN 'session'; END $$";

    /// A session with a 300 ms drain cap whose insert through `stubborn` is dropped; the
    /// insert ends `after` its start unless `fail` makes the cap's cancel fail it.
    async fn dropped_stubborn(after: Duration, fail: bool) -> (PgFixture, Session) {
        let fx = pg_fixture("").await;
        fx.db.admin().await.batch_execute(STUBBORN).await.unwrap();
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(300));
        let mut s = fx.session(opts).await;
        let sql = format!(
            "INSERT INTO t VALUES (1, stubborn(statement_timestamp() + interval '{} ms', {fail}))",
            after.as_millis()
        );
        abandon(&mut s, &sql).await;
        assert!(stubborn_sleeps(&fx).await, "the insert never slept");
        (fx, s)
    }

    /// Waits until `stubborn` sleeps, or its row is there because it already ended. A cancel
    /// that comes before the sleep is not swallowed: it stops the statement for real.
    async fn stubborn_sleeps(fx: &PgFixture) -> bool {
        let asleep = "SELECT count(*)::text FROM pg_stat_activity \
            WHERE datname = current_database() AND wait_event = 'PgSleep'";
        until(|| async {
            fx.db.scalar(asleep).await.as_deref() == Some("1")
                || values(fx).await.as_deref() == Some("session")
        })
        .await
    }

    /// Waits until the insert that outlived its session has committed its row.
    async fn row_appears(fx: &PgFixture) -> bool {
        until(|| async { values(fx).await.as_deref() == Some("session") }).await
    }

    #[tokio::test]
    async fn a_dropped_write_that_ignores_the_cap_cancel_reports_it_unconfirmed() {
        let (fx, mut s) = dropped_stubborn(Duration::from_secs(6), false).await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert!(
            matches!(next, Err(ExecuteError::SessionClosed)),
            "{:?}",
            next.map(|_| ())
        );
        assert!(row_appears(&fx).await, "the write never committed");
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_that_ignores_the_cap_cancel_reports_it_unconfirmed() {
        let (fx, s) = dropped_stubborn(Duration::from_secs(6), false).await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::WriteUnconfirmed)), "{c:?}");
        assert!(row_appears(&fx).await, "the write never committed");
    }

    /// A deferred trigger on `t` whose COMMIT outlasts every cancel for 6 s, then succeeds.
    const STUBBORN_COMMIT: &str = "CREATE FUNCTION linger() RETURNS trigger LANGUAGE plpgsql AS \
        $$ BEGIN PERFORM stubborn(statement_timestamp() + interval '6 s', false); \
        RETURN NULL; END $$; \
        CREATE CONSTRAINT TRIGGER lingers AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
        FOR EACH ROW EXECUTE FUNCTION linger()";

    #[tokio::test]
    async fn a_dropped_typed_commit_that_ignores_the_cap_cancel_reports_it_unconfirmed() {
        let fx = pg_fixture("").await;
        let admin = fx.db.admin().await;
        admin.batch_execute(STUBBORN).await.unwrap();
        admin.batch_execute(STUBBORN_COMMIT).await.unwrap();
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(300));
        let mut s = fx.session(opts).await;
        let typed = "BEGIN; INSERT INTO t VALUES (1, 'session')";
        for r in run(&mut s, typed, Limits::default()).await {
            r.unwrap();
        }
        assert_eq!(s.transaction_state(), TxnState::Open);
        abandon(&mut s, "COMMIT").await;
        assert!(stubborn_sleeps(&fx).await, "the commit never slept");
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert!(
            matches!(next, Err(ExecuteError::SessionClosed)),
            "{:?}",
            next.map(|_| ())
        );
        assert!(row_appears(&fx).await, "the transaction never committed");
    }

    #[tokio::test]
    async fn a_dropped_write_that_ignores_the_cap_cancel_but_ends_in_time_settles_ok() {
        let (fx, mut s) = dropped_stubborn(Duration::from_millis(1100), false).await;
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        assert_eq!(first_cell(&mut s, "SELECT v FROM t").await, text("session"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("session"));
    }

    // The commit outlasts the cap's cancel, then cancels its own statement, so an error like the
    // cap's own follows the end of a saved write.
    #[tokio::test]
    async fn a_dropped_write_saved_past_the_cap_is_not_called_stopped() {
        bounded(async {
            let fx = pg_fixture("").await;
            let admin = fx.db.admin().await;
            admin.batch_execute(STUBBORN).await.unwrap();
            let cancels = "CREATE FUNCTION linger() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                PERFORM stubborn(statement_timestamp() + interval '2 s', false); \
                RETURN CASE WHEN pg_cancel_backend(pg_backend_pid()) THEN NULL::t END; END $$; \
                CREATE CONSTRAINT TRIGGER lingers AFTER INSERT ON t DEFERRABLE INITIALLY \
                DEFERRED FOR EACH ROW EXECUTE FUNCTION linger()";
            admin.batch_execute(cancels).await.unwrap();
            let mut opts = SessionOptions::default();
            opts.bounds.drain = Some(Duration::from_millis(300));
            let mut s = fx.session(opts).await;
            run_all(&mut s, "SET log_min_duration_statement = 0", "log").await;
            abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
            assert!(stubborn_sleeps(&fx).await, "the commit never slept");
            settled(&mut s).await.unwrap();
            assert_eq!(first_cell(&mut s, "SELECT v FROM t").await, text("session"));
            closed(s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_on_the_cap_cancel_reports_its_error_once() {
        let (fx, mut s) = dropped_stubborn(Duration::from_secs(6), true).await;
        let r = settled(&mut s).await;
        assert!(
            matches!(&r, Err(ExecuteError::Database { code, .. }) if code == "23505"),
            "{r:?}"
        );
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_that_fails_on_the_cap_cancel_reports_its_error() {
        let (fx, s) = dropped_stubborn(Duration::from_secs(6), true).await;
        let c = closed(s).await;
        assert!(
            matches!(&c, Err(ExecuteError::Database { code, .. }) if code == "23505"),
            "{c:?}"
        );
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    /// A second connection holds an uncommitted `(1, 'holder')`, so the session's insert of
    /// the same key waits on it until the holder ends with `end`.
    async fn dropped_behind_a_holder(end: &str) -> (PgFixture, Session) {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.batch_execute(end).await.unwrap();
        assert!(
            not_active(&fx, &pid).await,
            "the session's insert never ended"
        );
        (fx, s)
    }

    /// `dropped_behind_a_holder` with the session's value bound as `:v`, so it runs on the
    /// extended protocol.
    async fn dropped_bound_behind_a_holder(end: &str) -> (PgFixture, Session) {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        {
            let v = bind(&[(named(":v"), Some("session"))]);
            let mut script = s.script_with("INSERT INTO t VALUES (1, :v)", &v).unwrap();
            abandon_piece(&mut script, Limits::default()).await;
        }
        holder.batch_execute(end).await.unwrap();
        assert!(
            not_active(&fx, &pid).await,
            "the session's insert never ended"
        );
        (fx, s)
    }

    #[tokio::test]
    async fn a_dropped_bound_write_that_fails_reports_its_error_once() {
        let (fx, mut s) = dropped_bound_behind_a_holder("COMMIT").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("holder"));
    }

    #[tokio::test]
    async fn a_dropped_bound_write_that_succeeds_keeps_its_row() {
        let (fx, mut s) = dropped_bound_behind_a_holder("ROLLBACK").await;
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT v FROM t").await, text("session"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("session"));
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_that_fails_reports_its_error() {
        let (fx, s) = dropped_behind_a_holder("COMMIT").await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::Database { .. })), "{c:?}");
        assert_eq!(values(&fx).await.as_deref(), Some("holder"));
    }

    /// A deferred trigger on `t` that waits on the holder's advisory lock at COMMIT, then fails.
    const DEFERRED_FAILURE: &str = "CREATE FUNCTION gate() RETURNS trigger LANGUAGE plpgsql AS \
        $$ BEGIN PERFORM pg_advisory_xact_lock_shared(42); RAISE EXCEPTION 'deferred'; END $$; \
        CREATE CONSTRAINT TRIGGER gated AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
        FOR EACH ROW EXECUTE FUNCTION gate(); SELECT pg_advisory_lock(42)";

    #[tokio::test]
    async fn a_dropped_commit_that_fails_reports_its_error_once() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), DEFERRED_FAILURE).await;
        s.begin().await.unwrap();
        run(
            &mut s,
            "INSERT INTO t VALUES (1, 'session')",
            Limits::default(),
        )
        .await
        .remove(0)
        .unwrap();
        abandon(&mut s, "COMMIT").await;
        assert!(
            waiting_on_a_lock(&fx, &pid).await,
            "the commit never waited"
        );
        holder
            .batch_execute("SELECT pg_advisory_unlock(42)")
            .await
            .unwrap();
        assert!(not_active(&fx, &pid).await, "the commit never ended");
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Idle);
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await, None, "the failed commit kept a row");
    }

    /// A session whose open transaction inserted the keys of `keys`, checked only at COMMIT, and
    /// whose commit is sent and dropped before its answer.
    async fn dropped_session_commit(keys: &str) -> (PgFixture, Session) {
        let (fx, mut s) = plain_session().await;
        fx.db
            .admin()
            .await
            .batch_execute("CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
            .await
            .unwrap();
        s.begin().await.unwrap();
        run_all(&mut s, &format!("INSERT INTO d VALUES {keys}"), "insert").await;
        let sent = polled_once(s.commit()).await;
        assert!(sent.is_pending(), "the commit answered on its first poll");
        (fx, s)
    }

    #[tokio::test]
    async fn a_dropped_session_commit_that_fails_reports_its_error_once() {
        bounded(async {
            let (_fx, mut s) = dropped_session_commit("(1), (1)").await;
            let r = settled(&mut s).await;
            assert!(duplicate_key(&r), "{r:?}");
            settled(&mut s).await.unwrap();
            assert_eq!(s.transaction_state(), TxnState::Idle);
            closed(s).await.unwrap();

            let (_fx, s) = dropped_session_commit("(1), (1)").await;
            let c = closed(s).await;
            assert!(duplicate_key(&c), "{c:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_session_commit_that_succeeds_stays_quiet_and_keeps_its_row() {
        bounded(async {
            let (fx, mut s) = dropped_session_commit("(1)").await;
            settled(&mut s).await.unwrap();
            assert_eq!(s.transaction_state(), TxnState::Idle);
            closed(s).await.unwrap();
            let saved = fx.db.scalar("SELECT count(*)::text FROM d").await;
            assert_eq!(saved.as_deref(), Some("1"));
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_write_inside_a_transaction_leaves_it_failed_and_reports_once() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        s.begin().await.unwrap();
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.batch_execute("COMMIT").await.unwrap();
        assert!(
            not_active(&fx, &pid).await,
            "the session's insert never ended"
        );
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        assert_eq!(s.transaction_state(), TxnState::Failed);
        settled(&mut s).await.unwrap();
        let c = s.commit().await;
        assert!(matches!(c, Err(TxnError::Failed)), "{c:?}");
        s.rollback().await.unwrap();
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("holder"));
    }

    #[tokio::test]
    async fn a_dropped_first_piece_lets_the_next_run_and_reports_once() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        {
            let mut script =
                s.script("INSERT INTO t VALUES (1, 'session'); INSERT INTO t VALUES (2, 'next')");
            abandon_piece(&mut script, Limits::default()).await;
            holder.batch_execute("COMMIT").await.unwrap();
            assert!(
                not_active(&fx, &pid).await,
                "the session's insert never ended"
            );
            let next = script.next().await.expect("a second piece").unwrap();
            collect(next, Limits::default()).await.unwrap();
        }
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await.as_deref(), Some("holder,next"));
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_reports_its_error_once() {
        let (fx, mut s) = dropped_behind_a_holder("COMMIT").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT v FROM t").await, text("holder"));
        closed(s).await.unwrap();
        assert_eq!(
            fx.db.scalar("SELECT v FROM t").await.as_deref(),
            Some("holder")
        );
    }

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_settles_ok_and_its_row_is_kept() {
        let (fx, mut s) = dropped_behind_a_holder("ROLLBACK").await;
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT v FROM t").await, text("session"));
        closed(s).await.unwrap();
        assert_eq!(
            fx.db.scalar("SELECT v FROM t").await.as_deref(),
            Some("session")
        );
    }

    /// `put(g)` inserts `g` into `t` and fails for `g = 2`. An `INSERT ... RETURNING` would
    /// hold every row until it ends, so the write goes through a select that streams.
    const PUT: &str = "CREATE FUNCTION put(g int) RETURNS text LANGUAGE plpgsql VOLATILE AS \
        $$ BEGIN INSERT INTO t VALUES (g, g::text); RETURN (1 / (2 - g))::text; END $$";

    /// A write returning rows whose second row fails, so its first row and its error arrive
    /// in one chunk after the first answer.
    const FAILS_AFTER_A_ROW: &str = "SELECT put(g) FROM generate_series(1, 2) g";

    /// Starts `FAILS_AFTER_A_ROW` on a read-write session (inside a transaction with `begin`),
    /// polls its first batch read exactly once after the server's whole answer is in, and
    /// drops it while it still waits.
    async fn dropped_batch_read_of_a_failing_write(begin: bool) -> (PgFixture, Session) {
        let Held { fx, mut s, pid, .. } = behind_a_holder(SessionOptions::default(), PUT).await;
        let done = if begin {
            s.begin().await.unwrap();
            "idle in transaction (aborted)"
        } else {
            "idle"
        };
        {
            let mut script = s.script(FAILS_AFTER_A_ROW);
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            // The backend has sent its whole answer once it is idle; the short sleep lets the
            // connection task hand those messages on before the single poll.
            let probe = format!("SELECT state FROM pg_stat_activity WHERE pid = {pid}");
            assert!(
                until(|| async { fx.db.scalar(&probe).await.as_deref() == Some(done) }).await,
                "the write never ended"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop_a_batch_read_after_one_poll(&mut stream).await;
        }
        (fx, s)
    }

    /// Polls the next batch read exactly once and drops it while it waits. With an error already
    /// in, that is the wait that follows reading it.
    async fn drop_a_batch_read_after_one_poll(stream: &mut dbento_core::ResultStream<'_>) {
        let mut read = std::pin::pin!(stream.next_batch());
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(read.as_mut(), cx))
        })
        .await;
        assert!(
            polled.is_pending(),
            "the batch read answered on its first poll: {:?}",
            polled.map(|r| r.map(|b| b.map(|b| b.len())))
        );
    }

    #[tokio::test]
    async fn a_dropped_batch_read_of_a_write_that_fails_reports_its_error_once() {
        let (fx, mut s) = dropped_batch_read_of_a_failing_write(false).await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    #[tokio::test]
    async fn a_dropped_batch_read_that_fails_in_a_transaction_leaves_it_failed() {
        // An abort would lose nothing here, but the error is the only word on why the block failed.
        let (fx, mut s) = dropped_batch_read_of_a_failing_write(true).await;
        let r = settled(&mut s).await;
        assert!(division_by_zero(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Failed);
        let c = s.commit().await;
        assert!(matches!(c, Err(TxnError::Failed)), "{c:?}");
        s.rollback().await.unwrap();
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    #[tokio::test]
    async fn closing_after_a_dropped_batch_read_that_fails_in_a_transaction_reports_its_error() {
        let (fx, s) = dropped_batch_read_of_a_failing_write(true).await;
        let c = closed(s).await;
        assert!(division_by_zero(&c), "{c:?}");
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    #[tokio::test]
    async fn a_dropped_select_that_fails_in_a_transaction_reports_its_error_once() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_ADVISORY).await;
        s.begin().await.unwrap();
        abandon(&mut s, GATED_FAILURE).await;
        assert!(waiting_on_a_lock(&fx, &pid).await, "the read never waited");
        holder
            .batch_execute("SELECT pg_advisory_unlock(42)")
            .await
            .unwrap();
        let r = settled(&mut s).await;
        assert!(division_by_zero(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Failed);
        s.rollback().await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_failure_in_a_transaction_does_not_hide_behind_the_next_piece() {
        let Held {
            fx,
            holder,
            mut s,
            pid,
        } = behind_a_holder(SessionOptions::default(), HOLD_ADVISORY).await;
        s.begin().await.unwrap();
        {
            let mut script = s.script(&format!("{GATED_FAILURE}; SELECT 1"));
            abandon_piece(&mut script, Limits::default()).await;
            assert!(waiting_on_a_lock(&fx, &pid).await, "the read never waited");
            holder
                .batch_execute("SELECT pg_advisory_unlock(42)")
                .await
                .unwrap();
            let next = script.next().await.expect("a second piece").map(|_| ());
            assert!(
                matches!(&next, Err(ExecuteError::Database { code, .. }) if code == "25P02"),
                "{next:?}"
            );
        }
        let r = settled(&mut s).await;
        assert!(division_by_zero(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        s.rollback().await.unwrap();
        closed(s).await.unwrap();
    }

    /// A session with `opts` and an open transaction.
    async fn in_a_transaction(opts: SessionOptions) -> (PgFixture, Session) {
        let fx = pg_fixture("").await;
        let mut s = fx.session(opts).await;
        s.begin().await.unwrap();
        (fx, s)
    }

    /// Sends its first row at once, since it outgrows the server's send buffer, then sleeps.
    const SLEEPS_AFTER_A_ROW: &str = "SELECT repeat('x', 20000), \
        CASE WHEN g > 2 THEN pg_sleep(30)::text END FROM generate_series(1, 3) g";

    #[tokio::test]
    async fn stopping_a_cut_select_in_a_transaction_leaves_nothing_to_report() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let stop = s.cancel_handle();
        {
            let mut script = s.script(&format!("{SLEEPS_AFTER_A_ROW}; SELECT 1"));
            let first = collect(script.next().await.unwrap().unwrap(), one_row())
                .await
                .unwrap();
            assert!(first.outcome.truncated);
            // The next prepare drains the cut rows; the cancel stops that drain.
            let (next, ()) = tokio::join!(script.next(), async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                stop.cancel();
            });
            let next = next.expect("a second piece").map(|_| ());
            assert!(
                matches!(&next, Err(ExecuteError::Database { code, .. }) if code == "25P02"),
                "{next:?}"
            );
        }
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_a_dropped_select_in_a_transaction_leaves_nothing_to_report() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let stop = s.cancel_handle();
        abandon(&mut s, "SELECT pg_sleep(30)").await;
        let (r, ()) = tokio::join!(settled(&mut s), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop.cancel();
        });
        assert!(r.is_ok(), "{r:?}");
        let again = settled(&mut s).await;
        assert!(again.is_ok(), "{again:?}");
        assert_eq!(s.transaction_state(), TxnState::Failed);
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_stopped_batch_read_dropped_in_a_transaction_leaves_nothing_to_report() {
        let (fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let pid = match first_cell(&mut s, "SELECT pg_backend_pid()::text").await {
            crate::support::Cell::Text(t) => t,
            other @ (crate::support::Cell::Null | crate::support::Cell::Bytes(_)) => {
                panic!("{other:?}")
            }
        };
        let stop = s.cancel_handle();
        {
            let mut script = s.script(SLEEPS_AFTER_A_ROW);
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            // Every row that is out is read first, so the one poll below meets the error.
            while let Ok(batch) =
                tokio::time::timeout(Duration::from_millis(300), stream.next_batch()).await
            {
                assert!(batch.unwrap().is_some(), "the read ended before the cancel");
            }
            stop.cancel();
            let probe = format!("SELECT state FROM pg_stat_activity WHERE pid = {pid}");
            assert!(
                until(|| async {
                    fx.db.scalar(&probe).await.as_deref() == Some("idle in transaction (aborted)")
                })
                .await,
                "the cancel never landed"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop_a_batch_read_after_one_poll(&mut stream).await;
        }
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_select_that_times_out_in_a_transaction_reports_it_once() {
        let mut opts = SessionOptions::default();
        opts.statement_timeout = Some(Duration::from_secs(1));
        let (_fx, mut s) = in_a_transaction(opts).await;
        abandon(&mut s, "SELECT pg_sleep(30)").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Timeout)), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(s.transaction_state(), TxnState::Failed);
        closed(s).await.unwrap();
    }

    /// Under `one_row` it is cut after its first row and divides by zero while it is drained.
    const FAILS_ONCE_CUT: &str =
        "SELECT repeat('x', 20000), 1 / (4 - g) FROM generate_series(1, 4) g";

    fn one_row() -> Limits {
        let mut limits = Limits::default();
        limits.max_rows = Some(1);
        limits
    }

    /// Runs every statement of `sql`, each cut after one row; none may fail.
    async fn run_cut(s: &mut Session, sql: &str) {
        for (i, ran) in run(s, sql, one_row()).await.into_iter().enumerate() {
            assert!(ran.is_ok(), "statement {i} of {sql}: {:?}", ran.err());
        }
    }

    async fn plain_session() -> (PgFixture, Session) {
        let fx = pg_fixture("").await;
        let s = fx.session(SessionOptions::default()).await;
        (fx, s)
    }

    /// The division by zero is reported by the next settle, and only by that one.
    async fn reported_once(label: &str, s: &mut Session) {
        let r = settled(s).await;
        assert!(division_by_zero(&r), "{label}: {r:?}");
        let again = settled(s).await;
        assert!(again.is_ok(), "{label}: {again:?}");
    }

    #[tokio::test]
    async fn a_typed_rollback_discards_a_read_error_of_its_transaction() {
        for end in ["ROLLBACK", "ABORT", "ROLLBACK AND CHAIN"] {
            let script = format!("BEGIN; {FAILS_ONCE_CUT}; {end}; SELECT 1");
            let (_fx, mut s) = plain_session().await;
            run_cut(&mut s, &script).await;
            let r = settled(&mut s).await;
            assert!(r.is_ok(), "{end}, settle: {r:?}");
            run_cut(&mut s, &format!("ROLLBACK; {script}")).await;
            let c = closed(s).await;
            assert!(c.is_ok(), "{end}, close: {c:?}");
        }
    }

    #[tokio::test]
    async fn a_session_rollback_discards_a_read_error_of_its_transaction() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        s.rollback().await.unwrap();
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        closed(s).await.unwrap();
    }

    /// A failed read in a transaction, then a ROLLBACK that was sent and dropped before its answer.
    async fn dropped_rollback_after_a_failed_read() -> (PgFixture, Session) {
        let (fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        {
            let mut script = s.script("ROLLBACK");
            let pending = script.next().await.unwrap().unwrap();
            let mut execute = Box::pin(pending.execute(Limits::default()));
            let polled = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(Future::poll(execute.as_mut(), cx).is_pending())
            })
            .await;
            assert!(polled, "the ROLLBACK answered on its first poll");
        }
        (fx, s)
    }

    #[tokio::test]
    async fn a_dropped_rollback_discards_a_read_error_once_it_is_settled() {
        let (_fx, mut s) = dropped_rollback_after_a_failed_read().await;
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(s.transaction_state(), TxnState::Idle);
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_after_a_dropped_rollback_discards_a_read_error() {
        let (_fx, s) = dropped_rollback_after_a_failed_read().await;
        let c = closed(s).await;
        assert!(c.is_ok(), "{c:?}");
    }

    #[tokio::test]
    async fn a_refused_commit_keeps_the_read_error_past_the_rollback() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        let c = s.commit().await;
        assert!(matches!(c, Err(TxnError::Failed)), "{c:?}");
        s.rollback().await.unwrap();
        reported_once("refused commit", &mut s).await;
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_statement_refused_by_the_failed_block_keeps_the_read_error_past_the_rollback() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let mut ran = run(&mut s, &format!("{FAILS_ONCE_CUT}; SELECT 1"), one_row()).await;
        let refused = ran.pop().unwrap().map(|_| ());
        assert!(
            matches!(&refused, Err(ExecuteError::Database { code, .. }) if code == "25P02"),
            "{refused:?}"
        );
        run_cut(&mut s, "ROLLBACK").await;
        reported_once("refused statement", &mut s).await;
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn an_explain_refused_by_the_failed_block_keeps_the_read_error_past_the_rollback() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        let plan = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
        let refused = s.explain(&plan).await.map(|_| ());
        assert!(
            matches!(&refused, Err(ExecuteError::Database { code, .. }) if code == "25P02"),
            "{refused:?}"
        );
        s.rollback().await.unwrap();
        reported_once("refused explain", &mut s).await;
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_lookup_refused_by_the_failed_block_keeps_the_read_error_past_the_rollback() {
        let t = dbento_core::RelationRef::new("public", "t");
        for pinned in [false, true] {
            let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
            run_cut(&mut s, FAILS_ONCE_CUT).await;
            let refused = if pinned {
                s.relation_objects(&t).await.map(|_| ())
            } else {
                s.schemas().await.map(|_| ())
            };
            assert!(
                matches!(&refused, Err(IntrospectError::Execute(ExecuteError::Database { code, .. }))
                    if code == "25P02"),
                "pinned {pinned}: {refused:?}"
            );
            s.rollback().await.unwrap();
            reported_once(&format!("refused lookup, pinned {pinned}"), &mut s).await;
            closed(s).await.unwrap();
        }
    }

    // It hides its own refusal, so the user has been told nothing.
    #[tokio::test]
    async fn asking_for_the_current_schema_in_a_failed_block_leaves_the_error_to_the_rollback() {
        let (_fx, mut s) = plain_session().await;
        run_cut(
            &mut s,
            &format!("SET search_path = pg_catalog; BEGIN; {FAILS_ONCE_CUT}"),
        )
        .await;
        assert_eq!(s.current_database().await, None);
        s.rollback().await.unwrap();
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(s.current_database().await.as_deref(), Some("pg_catalog"));
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_commit_past_a_savepoint_that_undid_the_read_has_nothing_to_report() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(
            &mut s,
            &format!("SAVEPOINT a; {FAILS_ONCE_CUT}; ROLLBACK TO a"),
        )
        .await;
        s.commit().await.unwrap();
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_a_cut_select_while_it_settles_answers_cancelled_once() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let stop = s.cancel_handle();
        run_cut(&mut s, SLEEPS_AFTER_A_ROW).await;
        let (r, ()) = tokio::join!(settled(&mut s), async {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stop.cancel();
        });
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    /// Runs `BEGIN`, a cut read that fails and `end`, whose answer says that the transaction was
    /// rolled back.
    async fn end_after_a_failed_read(s: &mut Session, end: &str) {
        run_cut(s, &format!("BEGIN; {FAILS_ONCE_CUT}")).await;
        let r = run(s, end, one_row()).await.remove(0).map(|_| ());
        assert!(rolled_back(&r), "{end}: {r:?}");
    }

    #[tokio::test]
    async fn a_typed_commit_of_a_failed_transaction_still_reports_the_read_error() {
        for (end, then) in [
            ("COMMIT", ""),
            ("END", ""),
            ("PREPARE TRANSACTION 'never_prepared'", ""),
            ("COMMIT AND CHAIN", "ROLLBACK"),
            ("COMMIT", "BEGIN; ROLLBACK"),
        ] {
            let (_fx, mut s) = plain_session().await;
            end_after_a_failed_read(&mut s, end).await;
            run_cut(&mut s, then).await;
            reported_once(end, &mut s).await;
            assert_eq!(s.transaction_state(), TxnState::Idle, "{end}");
            closed(s).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_rollback_to_a_savepoint_discards_a_read_error() {
        let (_fx, mut s) = plain_session().await;
        run_cut(
            &mut s,
            &format!("BEGIN; SAVEPOINT a; {FAILS_ONCE_CUT}; ROLLBACK TO a"),
        )
        .await;
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(s.transaction_state(), TxnState::Open);
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_statement_refused_before_a_rollback_to_a_savepoint_keeps_the_read_error() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        let sql = format!("SAVEPOINT a; {FAILS_ONCE_CUT}; SELECT 1");
        let refused = run(&mut s, &sql, one_row())
            .await
            .pop()
            .unwrap()
            .map(|_| ());
        assert!(
            matches!(&refused, Err(ExecuteError::Database { code, .. }) if code == "25P02"),
            "{refused:?}"
        );
        run_cut(&mut s, "ROLLBACK TO a").await;
        reported_once("refused before rollback to", &mut s).await;
        closed(s).await.unwrap();
    }

    /// Prepares `sql` and cancels before its execute, so it is never sent.
    async fn cancelled_unsent(s: &mut Session, sql: &str) {
        let stop = s.cancel_handle();
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        stop.cancel();
        let r = pending.execute(Limits::default()).await.map(|_| ());
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{sql}: {r:?}");
    }

    #[tokio::test]
    async fn a_rollback_cancelled_before_it_is_sent_still_reports_the_read_error() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        cancelled_unsent(&mut s, "ROLLBACK").await;
        reported_once("unsent rollback", &mut s).await;
        assert_eq!(s.transaction_state(), TxnState::Failed);
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_commit_cancelled_before_it_is_sent_leaves_the_error_to_the_rollback() {
        let (_fx, mut s) = in_a_transaction(SessionOptions::default()).await;
        run_cut(&mut s, FAILS_ONCE_CUT).await;
        cancelled_unsent(&mut s, "COMMIT").await;
        run_cut(&mut s, "ROLLBACK").await;
        let r = settled(&mut s).await;
        assert!(r.is_ok(), "{r:?}");
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_later_rollback_keeps_an_earlier_autocommit_writes_error() {
        let (_fx, mut s) = dropped_behind_a_holder("COMMIT").await;
        run_cut(&mut s, "BEGIN; ROLLBACK").await;
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_rollback_keeps_the_error_of_a_write_in_its_transaction() {
        let Held {
            fx: _fx,
            holder,
            mut s,
            ..
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        s.begin().await.unwrap();
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.batch_execute("COMMIT").await.unwrap();
        s.rollback().await.unwrap();
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_writes_error_replaces_an_earlier_reads_and_outlives_the_rollback() {
        let Held {
            fx: _fx,
            holder,
            mut s,
            ..
        } = behind_a_holder(SessionOptions::default(), HOLD_KEY).await;
        s.begin().await.unwrap();
        run_cut(
            &mut s,
            &format!("SAVEPOINT a; {FAILS_ONCE_CUT}; ROLLBACK TO a"),
        )
        .await;
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.batch_execute("COMMIT").await.unwrap();
        s.rollback().await.unwrap();
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    /// A session that owes the report of a read's failure, whose COMMIT was answered, and
    /// whose dropped insert now waits on the holder's open insert of its key.
    async fn read_error_then_waiting_insert(opts: SessionOptions) -> Held {
        let mut held = behind_a_holder(opts, HOLD_KEY).await;
        end_after_a_failed_read(&mut held.s, "COMMIT").await;
        abandon(&mut held.s, "INSERT INTO t VALUES (1, 'session')").await;
        assert!(
            waiting_on_a_lock(&held.fx, &held.pid).await,
            "the insert never waited"
        );
        held
    }

    fn short_drain_cap() -> SessionOptions {
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_secs(1));
        opts
    }

    #[tokio::test]
    async fn a_write_stopped_at_the_cap_outranks_an_earlier_read_error() {
        let mut held = read_error_then_waiting_insert(short_drain_cap()).await;
        let r = settled(&mut held.s).await;
        assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
        let c = closed(held.s).await;
        assert!(!division_by_zero(&c), "{c:?}");
    }

    #[tokio::test]
    async fn closing_reports_a_write_stopped_at_the_cap_over_an_earlier_read_error() {
        let held = read_error_then_waiting_insert(short_drain_cap()).await;
        let c = closed(held.s).await;
        assert!(matches!(c, Err(ExecuteError::StoppedAtDrainCap)), "{c:?}");
    }

    #[test]
    fn a_write_whose_connection_ends_outranks_an_earlier_read_error() {
        on_its_own_thread(async {
            let mut held = read_error_then_waiting_insert(SessionOptions::default()).await;
            let (r, ()) = tokio::join!(held.s.settle(), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                terminate(&held.holder, &held.pid).await;
            });
            assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
            let c = closed(held.s).await;
            assert!(!division_by_zero(&c), "{c:?}");
        });
    }

    #[test]
    fn closing_reports_a_write_whose_connection_ends_over_an_earlier_read_error() {
        on_its_own_thread(async {
            let held = read_error_then_waiting_insert(SessionOptions::default()).await;
            let (c, ()) = tokio::join!(held.s.close(), async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                terminate(&held.holder, &held.pid).await;
            });
            assert!(matches!(c, Err(ExecuteError::WriteUnconfirmed)), "{c:?}");
        });
    }

    #[tokio::test]
    async fn a_writes_own_error_outranks_an_earlier_read_error() {
        let mut held = read_error_then_waiting_insert(SessionOptions::default()).await;
        held.holder.batch_execute("COMMIT").await.unwrap();
        let r = settled(&mut held.s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut held.s).await.unwrap();
        closed(held.s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_reports_a_writes_own_error_over_an_earlier_read_error() {
        let held = read_error_then_waiting_insert(SessionOptions::default()).await;
        held.holder.batch_execute("COMMIT").await.unwrap();
        let c = closed(held.s).await;
        assert!(duplicate_key(&c), "{c:?}");
    }

    #[tokio::test]
    async fn a_later_write_that_succeeds_leaves_the_read_error_to_report() {
        let mut held = read_error_then_waiting_insert(SessionOptions::default()).await;
        held.holder.batch_execute("ROLLBACK").await.unwrap();
        reported_once("settle", &mut held.s).await;
        closed(held.s).await.unwrap();
        assert_eq!(values(&held.fx).await.as_deref(), Some("session"));

        let held = read_error_then_waiting_insert(SessionOptions::default()).await;
        held.holder.batch_execute("ROLLBACK").await.unwrap();
        let c = closed(held.s).await;
        assert!(division_by_zero(&c), "{c:?}");
        assert_eq!(values(&held.fx).await.as_deref(), Some("session"));
    }

    #[tokio::test]
    async fn closing_after_a_dropped_batch_read_of_a_write_that_fails_reports_its_error() {
        let (fx, s) = dropped_batch_read_of_a_failing_write(false).await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::Database { .. })), "{c:?}");
        assert_eq!(values(&fx).await, None, "the failed write kept a row");
    }

    #[tokio::test]
    async fn a_dropped_autocommit_read_is_cancelled() {
        let fx = pg_fixture("").await;
        let mut s = fx.session(SessionOptions::default()).await;
        // Immutable work only, so the session can prove the read cannot write; drained
        // instead of cancelled, it would run for minutes.
        abandon(
            &mut s,
            "SELECT count(*) FROM generate_series(1, 100000) a, generate_series(1, 100000) b",
        )
        .await;
        let r = tokio::time::timeout(Duration::from_secs(5), s.settle()).await;
        assert!(matches!(r, Ok(Ok(()))), "{r:?}");
        assert_eq!(first_cell(&mut s, "SELECT 1::text").await, text("1"));
        closed(s).await.unwrap();
    }

    /// Holds up a lookup of a schema's objects, which reads `pg_depend`, and one of a table's
    /// columns, which reads `pg_attrdef`. A backend that starts may open any catalog that has a
    /// system cache. These two have none, so the tests' own probes can still connect.
    const HOLD_CATALOGS: &str =
        "BEGIN; LOCK TABLE pg_catalog.pg_depend, pg_catalog.pg_attrdef IN ACCESS EXCLUSIVE MODE";

    /// How far a lookup of objects gets before its future is dropped.
    #[derive(Debug, Clone, Copy)]
    enum LookupDrop {
        /// Its query waits on the holder's lock, which goes once the lookup is dropped.
        Querying,
        /// As `Querying`, but the holder keeps its lock.
        Blocked,
        /// Its open is sent and no answer to it is read.
        Opening,
    }

    /// Drops a lookup of objects at `at`.
    async fn drop_a_lookup(held: &mut Held, at: LookupDrop) {
        let t = dbento_core::RelationRef::new("public", "t");
        match at {
            LookupDrop::Querying | LookupDrop::Blocked => {
                held.holder.batch_execute(HOLD_CATALOGS).await.unwrap();
                let lookup = held.s.schema_objects("public");
                let r = tokio::time::timeout(Duration::from_millis(500), lookup).await;
                assert!(r.is_err(), "the lookup answered: {r:?}");
                assert!(
                    waiting_on_a_lock(&held.fx, &held.pid).await,
                    "the lookup never waited"
                );
                if matches!(at, LookupDrop::Querying) {
                    held.holder.batch_execute("ROLLBACK").await.unwrap();
                }
            }
            LookupDrop::Opening => {
                {
                    let mut lookup = std::pin::pin!(held.s.relation_objects(&t));
                    let first =
                        std::future::poll_fn(|cx| std::task::Poll::Ready(lookup.as_mut().poll(cx)))
                            .await;
                    assert!(first.is_pending(), "the lookup answered on its first poll");
                }
                let opened = format!(
                    "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {} \
                     AND state LIKE 'idle in transaction%' AND query LIKE '%pg_catalog%'",
                    held.pid
                );
                assert!(
                    until(|| async { held.fx.db.scalar(&opened).await.as_deref() == Some("1") })
                        .await,
                    "the open never reached the server"
                );
            }
        }
    }

    /// Runs `sql`, none of whose statements may fail or wait for long.
    async fn run_all(s: &mut Session, sql: &str, label: &str) {
        let ran = run(s, sql, Limits::default());
        let ran = tokio::time::timeout(Duration::from_secs(15), ran).await;
        for r in ran.unwrap_or_else(|_| panic!("{label}: {sql} still waits")) {
            assert!(r.is_ok(), "{label}: {sql}: {:?}", r.err());
        }
    }

    async fn a_write_after_a_dropped_lookup_is_committed(at: LookupDrop) {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_lookup(&mut held, at).await;
            let state = held.s.transaction_state();
            assert_eq!(
                state,
                TxnState::Idle,
                "the lookup's block reads as the user's"
            );
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'after')", "outside").await;
            let saved = values(&held.fx).await;
            assert_eq!(saved.as_deref(), Some("after"), "the write was not saved");
            let state = held.s.transaction_state();
            assert_eq!(state, TxnState::Idle, "a transaction was left open");
            assert!(
                idle_and_unlocked(&held.fx, &held.pid).await,
                "the session is not idle"
            );
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_while_it_waits_leaves_no_transaction_open() {
        a_write_after_a_dropped_lookup_is_committed(LookupDrop::Querying).await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_while_it_opens_leaves_no_transaction_open() {
        a_write_after_a_dropped_lookup_is_committed(LookupDrop::Opening).await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_behind_a_held_lock_does_not_hold_up_the_next_write() {
        a_write_after_a_dropped_lookup_is_committed(LookupDrop::Blocked).await;
    }

    async fn a_dropped_lookup_keeps_the_users_transaction(at: LookupDrop) {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "CREATE SCHEMA mine").await;
            let begin = "BEGIN; SET LOCAL search_path = mine, public; \
                     INSERT INTO t VALUES (1, 'before')";
            run_all(&mut held.s, begin, "begin").await;
            drop_a_lookup(&mut held, at).await;
            let shown = first_cell(&mut held.s, "SHOW search_path");
            let shown = tokio::time::timeout(Duration::from_secs(15), shown).await;
            let path = shown.expect("SHOW still waits behind the dropped lookup");
            assert_eq!(path, text("mine, public"), "the user's path changed");
            let state = held.s.transaction_state();
            assert_eq!(state, TxnState::Open, "the user's block is not open");
            run_all(&mut held.s, "INSERT INTO t VALUES (2, 'after')", "inside").await;
            assert_eq!(values(&held.fx).await, None, "the block had ended");
            held.s.commit().await.unwrap();
            let saved = values(&held.fx).await;
            assert_eq!(saved.as_deref(), Some("before,after"), "a write was lost");
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_while_it_waits_keeps_the_users_transaction() {
        a_dropped_lookup_keeps_the_users_transaction(LookupDrop::Querying).await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_while_it_opens_keeps_the_users_transaction() {
        a_dropped_lookup_keeps_the_users_transaction(LookupDrop::Opening).await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_behind_a_held_lock_keeps_the_users_transaction() {
        a_dropped_lookup_keeps_the_users_transaction(LookupDrop::Blocked).await;
    }

    #[tokio::test]
    async fn closing_after_a_dropped_lookup_does_not_wait_for_its_lock() {
        bounded(async {
            for begin in [false, true] {
                let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
                if begin {
                    held.s.begin().await.unwrap();
                }
                drop_a_lookup(&mut held, LookupDrop::Blocked).await;
                closed(held.s).await.unwrap();
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_on_a_read_only_session_does_not_hold_up_the_next_read() {
        bounded(async {
            let mut held = behind_a_holder(read_only(), "SELECT 1").await;
            drop_a_lookup(&mut held, LookupDrop::Blocked).await;
            run_all(&mut held.s, "SELECT 1", "read-only").await;
            let refused = run(
                &mut held.s,
                "INSERT INTO t VALUES (1, 'x')",
                Limits::default(),
            )
            .await
            .remove(0)
            .map(|_| ());
            assert!(
                matches!(refused, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{refused:?}"
            );
            assert!(
                idle_and_unlocked(&held.fx, &held.pid).await,
                "the session is not idle"
            );
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_settle_dropped_while_it_cancels_a_dropped_lookup_still_owes_the_close() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_lookup(&mut held, LookupDrop::Blocked).await;
            {
                // Polled once, which sends the cancel. It is dropped once that has landed, so it
                // never gets to the close.
                let mut settle = std::pin::pin!(held.s.settle());
                let first =
                    std::future::poll_fn(|cx| std::task::Poll::Ready(settle.as_mut().poll(cx)))
                        .await;
                assert!(first.is_pending(), "the settle had nothing to cancel");
                assert!(
                    not_active(&held.fx, &held.pid).await,
                    "the cancel never landed"
                );
            }
            settled(&mut held.s).await.unwrap();
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'after')", "later").await;
            assert_eq!(values(&held.fx).await.as_deref(), Some("after"));
            assert_eq!(held.s.transaction_state(), TxnState::Idle);
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lookup_dropped_in_a_failed_transaction_leaves_it_to_roll_back() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            held.s.begin().await.unwrap();
            let failed = run(&mut held.s, "SELECT 1 / 0", Limits::default()).await;
            assert!(failed[0].is_err(), "the statement did not fail");
            drop_a_lookup(&mut held, LookupDrop::Opening).await;
            settled(&mut held.s).await.unwrap();
            assert_eq!(held.s.transaction_state(), TxnState::Failed);
            held.s.rollback().await.unwrap();
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'after')", "later").await;
            assert_eq!(values(&held.fx).await.as_deref(), Some("after"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    /// Drops a lookup of `t`'s columns while it waits on the holder, who keeps its lock.
    async fn drop_a_bare_lookup(held: &mut Held) {
        held.holder.batch_execute(HOLD_CATALOGS).await.unwrap();
        let t = dbento_core::RelationRef::new("public", "t");
        let r = tokio::time::timeout(Duration::from_millis(500), held.s.columns(&t)).await;
        assert!(r.is_err(), "the lookup answered: {r:?}");
        assert!(
            waiting_on_a_lock(&held.fx, &held.pid).await,
            "the lookup never waited"
        );
    }

    #[tokio::test]
    async fn a_bare_lookup_dropped_on_a_read_only_session_does_not_hold_up_the_next_read() {
        bounded(async {
            let mut held = behind_a_holder(read_only(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            run_all(&mut held.s, "SELECT 1", "read-only").await;
            assert!(
                idle_and_unlocked(&held.fx, &held.pid).await,
                "the session is not idle"
            );
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn closing_a_read_only_session_does_not_wait_for_a_dropped_bare_lookup() {
        bounded(async {
            let mut held = behind_a_holder(read_only(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            closed(held.s).await.unwrap();
        })
        .await;
    }

    // It has no savepoint of its own, so cancelling it would fail the user's block.
    #[tokio::test]
    async fn a_bare_lookup_dropped_in_the_users_transaction_is_waited_out() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            let begin = "BEGIN; INSERT INTO t VALUES (1, 'before')";
            run_all(&mut held.s, begin, "begin").await;
            drop_a_bare_lookup(&mut held).await;
            {
                let mut script = held.s.script("INSERT INTO t VALUES (2, 'after')");
                let next = tokio::time::timeout(Duration::from_millis(500), script.next()).await;
                assert!(next.is_err(), "the next statement did not wait");
            }
            assert!(
                waiting_on_a_lock(&held.fx, &held.pid).await,
                "the lookup was cancelled"
            );
            held.holder.batch_execute("ROLLBACK").await.unwrap();
            run_all(&mut held.s, "INSERT INTO t VALUES (2, 'after')", "inside").await;
            tokio::time::timeout(Duration::from_secs(15), held.s.commit())
                .await
                .expect("commit returns")
                .unwrap();
            assert_eq!(values(&held.fx).await.as_deref(), Some("before,after"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_bare_lookup_does_not_hold_up_the_next_write() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'after')", "outside").await;
            assert_eq!(values(&held.fx).await.as_deref(), Some("after"));
            assert_eq!(held.s.transaction_state(), TxnState::Idle);
            closed(held.s).await.unwrap();
        })
        .await;
    }

    // Under the drain cap, so it is the cancel and not the cap that ends the wait.
    #[tokio::test]
    async fn closing_a_writable_session_does_not_wait_for_a_dropped_bare_lookup() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            let r = tokio::time::timeout(Duration::from_secs(5), held.s.close()).await;
            assert!(matches!(r, Ok(Ok(()))), "{r:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn a_settle_dropped_while_it_cancels_a_bare_lookup_leaves_the_session_usable() {
        bounded(async {
            let fx = proxied_fixture().await;
            let mut held = behind_a_holder_on(fx, SessionOptions::default(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            dropped_settle(&mut held.s, Duration::from_millis(20)).await;
            settled(&mut held.s).await.unwrap();
            let sql = "BEGIN; INSERT INTO t VALUES (1, 'after'); SELECT pg_sleep(0.5); COMMIT";
            run_all(&mut held.s, sql, "later").await;
            assert_eq!(values(&held.fx).await.as_deref(), Some("after"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    // Where the cancel went is unknown, so it could still land on whatever ran next.
    #[tokio::test]
    async fn a_bare_lookups_cancel_that_is_never_answered_ends_the_session() {
        bounded(async {
            let fx = uncancellable_fixture(Cancels::Swallowed).await;
            let mut held = behind_a_holder_on(fx, SessionOptions::default(), "SELECT 1").await;
            drop_a_bare_lookup(&mut held).await;
            // Dropped midway first, so the outcome has to outlive the settle that asked for it.
            dropped_settle(&mut held.s, Duration::from_millis(100)).await;
            let r = tokio::time::timeout(Duration::from_secs(5), held.s.settle()).await;
            assert!(matches!(r, Ok(Err(ExecuteError::SessionClosed))), "{r:?}");
            assert_eq!(held.s.transaction_state(), TxnState::Unknown);
            let again = settled(&mut held.s).await;
            assert!(
                matches!(again, Err(ExecuteError::SessionClosed)),
                "{again:?}"
            );
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_bare_lookups_cancel_that_was_never_sent_keeps_the_session() {
        bounded(async {
            let fx = uncancellable_fixture(Cancels::Refused).await;
            let mut held = behind_a_holder_on(fx, SessionOptions::default(), "SELECT 1").await;
            run_all(&mut held.s, "CREATE TEMP TABLE mine(k int)", "before").await;
            drop_a_bare_lookup(&mut held).await;
            let r = tokio::time::timeout(Duration::from_secs(5), held.s.settle()).await;
            assert!(matches!(r, Ok(Ok(()))), "{r:?}");
            held.holder.batch_execute("ROLLBACK").await.unwrap();
            run_all(&mut held.s, "INSERT INTO mine VALUES (1)", "after").await;
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_bare_lookups_late_cancel_never_reaches_the_users_transaction() {
        bounded(async {
            let fx = proxied_fixture().await;
            let mut held = behind_a_holder_on(fx, SessionOptions::default(), "SELECT 1").await;
            for round in 0..10 {
                drop_a_bare_lookup(&mut held).await;
                held.holder.batch_execute("ROLLBACK").await.unwrap();
                let sql = format!(
                    "BEGIN; INSERT INTO t VALUES ({round}, 'x'); SELECT pg_sleep(0.5); COMMIT"
                );
                run_all(&mut held.s, &sql, &format!("round {round}")).await;
            }
            let saved = held.fx.db.scalar("SELECT count(*)::text FROM t").await;
            assert_eq!(saved.as_deref(), Some("10"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    // The dropped BEGIN opens the user's block after the client last heard that none was open.
    #[tokio::test]
    async fn a_bare_lookup_behind_a_dropped_begin_does_not_fail_the_transaction() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            held.holder.batch_execute(HOLD_CATALOGS).await.unwrap();
            let t = dbento_core::RelationRef::new("public", "t");
            let begun = polled_once(held.s.begin()).await;
            assert!(begun.is_pending(), "the BEGIN answered on its first poll");
            // Nothing is awaited in between, so the lookup is sent before the BEGIN is answered.
            let r = tokio::time::timeout(Duration::from_millis(500), held.s.columns(&t)).await;
            assert!(r.is_err(), "the lookup answered: {r:?}");
            let (r, ()) = tokio::join!(settled(&mut held.s), async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                held.holder.batch_execute("ROLLBACK").await.unwrap();
            });
            r.unwrap();
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'mine')", "inside").await;
            assert_eq!(held.s.transaction_state(), TxnState::Open);
            held.s.commit().await.unwrap();
            assert_eq!(values(&held.fx).await.as_deref(), Some("mine"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    // The network parts the BEGIN's answer from the state it left, and the lookup starts between.
    #[tokio::test]
    async fn a_bare_lookup_right_after_a_scripted_begin_does_not_fail_the_transaction() {
        bounded(async {
            let (fx, held_back) = late_ready_fixture().await;
            let mut held = behind_a_holder_on(fx, SessionOptions::default(), "SELECT 1").await;
            held.holder.batch_execute(HOLD_CATALOGS).await.unwrap();
            run_all(&mut held.s, "BEGIN", "begin").await;
            assert!(held_back.load(Ordering::SeqCst), "nothing was held back");
            let t = dbento_core::RelationRef::new("public", "t");
            let r = tokio::time::timeout(Duration::from_millis(500), held.s.columns(&t)).await;
            assert!(r.is_err(), "the lookup answered: {r:?}");
            let (r, ()) = tokio::join!(settled(&mut held.s), async {
                tokio::time::sleep(Duration::from_millis(500)).await;
                held.holder.batch_execute("ROLLBACK").await.unwrap();
            });
            r.unwrap();
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'mine')", "inside").await;
            held.s.commit().await.unwrap();
            assert_eq!(values(&held.fx).await.as_deref(), Some("mine"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    /// Runs `sql` with `:v` bound to `v`, outside a transaction, on a table whose unique key is
    /// checked at the commit, which comes after the statement's own answer.
    async fn bound_write_refused_at_its_commit(sql: &str) -> Result<(), ExecuteError> {
        let fx = pg_fixture("").await;
        let admin = fx.db.admin().await;
        admin
            .batch_execute("CREATE TABLE d(k text UNIQUE DEFERRABLE INITIALLY DEFERRED)")
            .await
            .unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let v = bind(&[(named(":v"), Some("one"))]);
        let r = {
            let mut script = s.script_with(sql, &v).unwrap();
            let pending = script.next().await.unwrap().unwrap();
            collect(pending, Limits::default()).await
        };
        let saved = fx.db.scalar("SELECT count(*)::text FROM d").await;
        assert_eq!(saved.as_deref(), Some("0"), "{sql}: the write was saved");
        r.map(|_| ())
    }

    #[tokio::test]
    async fn a_bound_write_refused_at_its_commit_is_an_error() {
        let r = bound_write_refused_at_its_commit("INSERT INTO d VALUES (:v), (:v)").await;
        assert!(duplicate_key(&r), "{r:?}");
    }

    #[tokio::test]
    async fn a_bound_write_with_rows_refused_at_its_commit_is_an_error() {
        let sql = "INSERT INTO d VALUES (:v), (:v) RETURNING k";
        let r = bound_write_refused_at_its_commit(sql).await;
        assert!(duplicate_key(&r), "{r:?}");
    }

    /// Polls `f` once and drops it, returning what it answered.
    pub(crate) async fn polled_once<F: Future>(f: F) -> std::task::Poll<F::Output> {
        let mut f = std::pin::pin!(f);
        std::future::poll_fn(|cx| std::task::Poll::Ready(f.as_mut().poll(cx))).await
    }

    /// Drops a lookup once its block is open, then a settle that has sent the block's close. The
    /// single-threaded runtime reads no answer to it before the caller's next await.
    async fn drop_a_lookups_close(held: &mut Held) {
        drop_a_lookup(held, LookupDrop::Opening).await;
        let r = polled_once(held.s.settle()).await;
        assert!(r.is_pending(), "the settle had nothing to close: {r:?}");
    }

    #[tokio::test]
    async fn a_transaction_begins_while_a_dropped_lookups_close_is_in_flight() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_lookups_close(&mut held).await;
            let state = held.s.transaction_state();
            assert_eq!(
                state,
                TxnState::Idle,
                "the lookup's block reads as the user's"
            );
            held.s.begin().await.unwrap();
            assert_eq!(held.s.transaction_state(), TxnState::Open);
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'mine')", "inside").await;
            held.s.commit().await.unwrap();
            assert_eq!(values(&held.fx).await.as_deref(), Some("mine"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_lookup_or_explain_runs_while_a_dropped_lookups_close_is_in_flight() {
        bounded(async {
            let plan = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
            let t = dbento_core::RelationRef::new("public", "t");
            for explain in [false, true] {
                let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
                drop_a_lookups_close(&mut held).await;
                if explain {
                    held.s.explain(&plan).await.unwrap();
                } else {
                    held.s.relation_objects(&t).await.unwrap();
                }
                run_all(&mut held.s, "INSERT INTO t VALUES (1, 'after')", "later").await;
                assert_eq!(held.s.transaction_state(), TxnState::Idle);
                closed(held.s).await.unwrap();
            }
        })
        .await;
    }

    #[tokio::test]
    async fn a_dropped_lookups_close_in_flight_keeps_the_users_transaction() {
        bounded(async {
            let t = dbento_core::RelationRef::new("public", "t");
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            let begin = "BEGIN; INSERT INTO t VALUES (1, 'before')";
            run_all(&mut held.s, begin, "begin").await;
            drop_a_lookups_close(&mut held).await;
            assert_eq!(held.s.transaction_state(), TxnState::Open);
            held.s.relation_objects(&t).await.unwrap();
            assert_eq!(held.s.transaction_state(), TxnState::Open);
            run_all(&mut held.s, "INSERT INTO t VALUES (2, 'after')", "inside").await;
            held.s.commit().await.unwrap();
            assert_eq!(values(&held.fx).await.as_deref(), Some("before,after"));
            closed(held.s).await.unwrap();
        })
        .await;
    }

    /// Runs `sql`, whose result is far larger than the socket buffers, and cuts it under Close
    /// after one row. The script's end must answer at once if `at_end`.
    async fn cut_under_close(s: &mut Session, sql: &str, at_end: bool) {
        let mut limits = Limits::default();
        limits.max_rows = Some(1);
        limits.on_truncate = OnTruncate::Close;
        let mut script = s.script(sql);
        let cut = collect(script.next().await.unwrap().unwrap(), limits).await;
        assert!(cut.unwrap().outcome.truncated, "{sql} was not cut");
        if at_end {
            let end = polled_once(script.next()).await.map(|r| r.map(|r| r.err()));
            assert!(matches!(end, std::task::Poll::Ready(None)), "{end:?}");
        }
    }

    // One poll sends nothing and waits for nothing, so the answer cannot depend on the server.
    #[tokio::test]
    async fn a_cut_after_a_dropped_lookups_close_answers_without_waiting() {
        bounded(async {
            let mut held = behind_a_holder(SessionOptions::default(), "SELECT 1").await;
            drop_a_lookups_close(&mut held).await;
            let write = "INSERT INTO t SELECT g, repeat('x', 1000) \
                         FROM generate_series(1, 20000) g RETURNING *";
            cut_under_close(&mut held.s, write, false).await;
            let r = polled_once(held.s.settle()).await;
            assert!(
                matches!(
                    r,
                    std::task::Poll::Ready(Err(ExecuteError::WriteUnconfirmed))
                ),
                "{r:?}"
            );
            closed(held.s).await.unwrap();

            let mut held = behind_a_holder(read_only(), "SELECT 1").await;
            drop_a_lookups_close(&mut held).await;
            let read = "SELECT repeat('x', 1000) FROM generate_series(1, 20000)";
            cut_under_close(&mut held.s, read, true).await;
            closed(held.s).await.unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn dropping_the_session_after_a_dropped_lookup_stops_it() {
        bounded(async {
            for (bare, opts) in [
                (false, SessionOptions::default()),
                (true, read_only()),
                (true, SessionOptions::default()),
            ] {
                let mut held = behind_a_holder(opts, "SELECT 1").await;
                if bare {
                    drop_a_bare_lookup(&mut held).await;
                } else {
                    drop_a_lookup(&mut held, LookupDrop::Blocked).await;
                }
                let Held {
                    fx, holder, s, pid, ..
                } = held;
                drop(s);
                let gone = format!("SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid}");
                let gone = until(|| async { fx.db.scalar(&gone).await.as_deref() == Some("0") });
                let gone = tokio::time::timeout(Duration::from_secs(5), gone).await;
                assert!(
                    matches!(gone, Ok(true)),
                    "bare {bare}: the backend outlived its session"
                );
                drop(holder);
            }
        })
        .await;
    }
}

mod mysql {
    use super::*;
    use crate::support::{MyFixture, collect, my_fixtures, my_thread_id};
    use dbento_core::SessionOptions;
    use mysql_async::prelude::Queryable;

    /// As on Postgres: a second connection's uncommitted `(1, 'holder')` keeps the session's
    /// insert waiting until the holder ends with `end`, and the test waits for that insert.
    async fn dropped_behind_a_holder(label: &str, fx: &MyFixture, end: &str) -> Session {
        fx.exec("CREATE TABLE t(k int PRIMARY KEY, v varchar(10)) ENGINE = InnoDB")
            .await;
        let mut holder = fx.db.admin().await;
        holder.query_drop("START TRANSACTION").await.unwrap();
        holder
            .query_drop("INSERT INTO t VALUES (1, 'holder')")
            .await
            .unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.query_drop(end).await.unwrap();
        holder.disconnect().await.unwrap();
        assert!(
            fx.quiet_within(&id, Duration::from_secs(10)).await,
            "{label}: the session's insert never ended"
        );
        s
    }

    /// The severed connection leaves the write's fate unknown: the first call says so, and every
    /// later one says `SessionClosed`.
    async fn closed_everywhere(label: &str, mut s: Session) {
        let r = settled(&mut s).await;
        assert!(
            matches!(r, Err(ExecuteError::WriteUnconfirmed)),
            "{label}: {r:?}"
        );
        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert!(
            matches!(next, Err(ExecuteError::SessionClosed)),
            "{label}: {:?}",
            next.err()
        );
        let c = closed(s).await;
        assert!(
            matches!(c, Err(ExecuteError::SessionClosed)),
            "{label}: {c:?}"
        );
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_reports_it_unconfirmed_and_leaves_no_row() {
        for (label, fx) in my_fixtures("").await {
            let s = dropped_behind_a_holder(&label, &fx, "COMMIT").await;
            closed_everywhere(&label, s).await;
            assert_eq!(
                fx.db.scalar("SELECT v FROM t").await.as_deref(),
                Some("holder"),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_without_a_settle_reports_it_unconfirmed() {
        for (label, fx) in my_fixtures("").await {
            let s = dropped_behind_a_holder(&label, &fx, "ROLLBACK").await;
            let c = closed(s).await;
            assert!(
                matches!(c, Err(ExecuteError::WriteUnconfirmed)),
                "{label}: {c:?}"
            );
            assert_eq!(
                fx.db.scalar("SELECT v FROM t").await.as_deref(),
                Some("session"),
                "{label}"
            );
        }
    }

    /// A second connection that holds key 1 of `t` uncommitted, and a session, with its thread id,
    /// whose CALL was cut after its first row and then fails on a duplicate key.
    async fn after_a_failed_call(
        label: &str,
        fx: &MyFixture,
    ) -> (mysql_async::Conn, String, Session) {
        let mut holder = fx.db.admin().await;
        for sql in [
            "CREATE TABLE t(k int PRIMARY KEY, v varchar(10)) ENGINE = InnoDB",
            "INSERT INTO t VALUES (0, 'old')",
            "CREATE PROCEDURE fails() BEGIN SELECT 1 AS a UNION ALL SELECT 2; \
             INSERT INTO t VALUES (0, 'again'); END",
            "START TRANSACTION",
            "INSERT INTO t VALUES (1, 'holder')",
        ] {
            holder.query_drop(sql).await.unwrap();
        }
        let mut s = fx.session(SessionOptions::default()).await;
        let id = my_thread_id(&mut s).await;
        let mut one_row = Limits::default();
        one_row.max_rows = Some(1);
        {
            // The script is not asked for more, so nothing has read the failure yet.
            let mut script = s.script("CALL fails()");
            let cut = collect(script.next().await.unwrap().unwrap(), one_row).await;
            assert!(cut.unwrap().outcome.truncated, "{label}");
        }
        (holder, id, s)
    }

    fn duplicate_entry(r: &Result<(), ExecuteError>) -> bool {
        matches!(r, Err(ExecuteError::Database { code, .. }) if code == "1062")
    }

    // Dropping the insert severs its connection, so its answer never comes.
    #[tokio::test]
    async fn closing_after_a_failed_and_a_lost_write_tells_both() {
        for (label, fx) in my_fixtures("").await {
            let (_holder, _, mut s) = after_a_failed_call(&label, &fx).await;
            abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
            tells_both(&label, &closed(s).await, "Duplicate entry");
        }
    }

    #[tokio::test]
    async fn closing_after_a_failed_write_and_a_lost_read_tells_only_the_failure() {
        for (label, fx) in my_fixtures("").await {
            let (_holder, _, mut s) = after_a_failed_call(&label, &fx).await;
            abandon(&mut s, "SELECT SLEEP(5)").await;
            let c = closed(s).await;
            assert!(duplicate_entry(&c), "{label}: {c:?}");
        }
    }

    // The lookup read the failed write's answer, so the connection it then loses took no write.
    #[tokio::test]
    async fn closing_after_a_failed_write_and_a_lost_lookup_tells_only_the_failure() {
        for (label, fx) in my_fixtures("").await {
            let (mut holder, id, mut s) = after_a_failed_call(&label, &fx).await;
            s.schemas().await.unwrap();
            holder
                .query_drop(format!("KILL CONNECTION {id}"))
                .await
                .unwrap();
            assert!(
                s.schemas().await.is_err(),
                "{label}: the lookup answered on a killed connection"
            );
            let c = closed(s).await;
            assert!(duplicate_entry(&c), "{label}: {c:?}");
        }
    }

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_reports_it_unconfirmed_and_keeps_its_row() {
        for (label, fx) in my_fixtures("").await {
            let s = dropped_behind_a_holder(&label, &fx, "ROLLBACK").await;
            closed_everywhere(&label, s).await;
            assert_eq!(
                fx.db.scalar("SELECT v FROM t").await.as_deref(),
                Some("session"),
                "{label}"
            );
        }
    }
}

mod sqlserver {
    use super::*;
    use crate::support::{MsFixture, ms_off, ms_spid, ms_until};
    use dbento_core::SessionOptions;

    type MsClient = tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>;

    async fn batch(c: &mut MsClient, sql: &str) {
        c.simple_query(sql)
            .await
            .unwrap()
            .into_results()
            .await
            .unwrap();
    }

    /// A second connection's open transaction holds `(1, 'holder')`, so the session's insert
    /// of the same key waits until the holder ends with `end`; then the test waits it out.
    async fn dropped_behind_a_holder(end: &str) -> (MsFixture, Session) {
        let fx = ms_off().await;
        let mut holder = fx.db.client().await;
        batch(
            &mut holder,
            "CREATE TABLE dbo.t (k int PRIMARY KEY, v nvarchar(10))",
        )
        .await;
        batch(
            &mut holder,
            "BEGIN TRAN; INSERT INTO dbo.t VALUES (1, N'holder')",
        )
        .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let spid = ms_spid(&mut s).await;
        abandon(&mut s, "INSERT INTO dbo.t VALUES (1, N'session')").await;
        batch(&mut holder, end).await;
        let busy = format!("SELECT COUNT(*) FROM sys.dm_exec_requests WHERE session_id = {spid}");
        assert!(
            ms_until(&fx.db, &busy, "0").await,
            "the session's insert never ended"
        );
        (fx, s)
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_reports_its_error_once() {
        dbento_testkit::skip_without_mssql!();
        let (fx, mut s) = dropped_behind_a_holder("COMMIT").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "SELECT v FROM dbo.t").await,
            text("holder")
        );
        closed(s).await.unwrap();
        assert_eq!(
            fx.db.scalar("SELECT v FROM dbo.t").await.as_deref(),
            Some("holder")
        );
    }

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_settles_ok_and_its_row_is_kept() {
        dbento_testkit::skip_without_mssql!();
        let (fx, mut s) = dropped_behind_a_holder("ROLLBACK").await;
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "SELECT v FROM dbo.t").await,
            text("session")
        );
        closed(s).await.unwrap();
        assert_eq!(
            fx.db.scalar("SELECT v FROM dbo.t").await.as_deref(),
            Some("session")
        );
    }
}

#[cfg(feature = "surrealdb")]
mod surrealdb {
    use super::*;
    use crate::support::sr_root;
    use dbento_core::SessionOptions;
    use dbento_testkit::surreal_db;

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_settles_ok_and_its_record_is_kept() {
        let db = surreal_db().await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; CREATE t:1 SET v = 'session'; }").await;
        settled(&mut s).await.unwrap();
        // The next statement queues behind the dropped one, so it sees that write's end.
        assert_eq!(
            first_cell(&mut s, "SELECT VALUE v FROM t:1").await,
            text("session")
        );
        closed(s).await.unwrap();
        assert_eq!(db.count("t").await, 1);
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_reports_its_error_once() {
        let db = surreal_db().await;
        db.admin("CREATE t:1 SET v = 'holder'").await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; CREATE t:1 SET v = 'session'; }").await;
        let r = settled(&mut s).await;
        let next = first_cell(&mut s, "SELECT VALUE v FROM t:1").await;
        let again = settled(&mut s).await;
        eprintln!("settle {r:?}, next {next:?}, settle again {again:?}");
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        assert!(again.is_ok(), "{again:?}");
        assert_eq!(next, text("holder"));
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_that_fails_reports_its_error() {
        let db = surreal_db().await;
        db.admin("CREATE t:1 SET v = 'holder'").await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; CREATE t:1 SET v = 'session'; }").await;
        let r = closed(s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
    }

    #[tokio::test]
    async fn a_dropped_read_that_fails_settles_ok() {
        let db = surreal_db().await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; THROW 'nobody reads this'; }").await;
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_read_is_stopped_at_once() {
        let db = surreal_db().await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; SELECT * FROM t; }").await;
        let dropped = Instant::now();
        settled(&mut s).await.unwrap();
        let took = dropped.elapsed();
        assert!(took < Duration::from_secs(1), "settle took {took:?}");
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_write_past_the_drain_cap_ends_the_session_and_its_write() {
        let db = surreal_db().await;
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_secs(1));
        let mut s = sr_root(&db, "", opts).await;
        abandon(&mut s, "{ SLEEP 3s; CREATE t:2 SET v = 1; }").await;
        let dropped = Instant::now();
        let r = settled(&mut s).await;
        let took = dropped.elapsed();
        assert!(
            matches!(
                r,
                Err(ExecuteError::AnswerLost {
                    session_open: false,
                    ..
                })
            ),
            "{r:?}"
        );
        assert!(took < Duration::from_secs(2), "settle took {took:?}");
        let next: Vec<_> = run(&mut s, "RETURN 1", Limits::default())
            .await
            .into_iter()
            .map(|r| r.err())
            .collect();
        assert!(
            matches!(next.as_slice(), [Some(ExecuteError::SessionClosed)]),
            "{next:?}"
        );
        // Past the block's sleep, the record shows whether closing the socket stopped the write.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(db.count("t").await, 0);
    }

    #[tokio::test]
    async fn a_dropped_write_that_is_cancelled_reports_cancelled_once() {
        let db = surreal_db().await;
        let mut s = sr_root(&db, "", SessionOptions::default()).await;
        abandon(&mut s, "{ SLEEP 3s; CREATE t:3 SET v = 1; }").await;
        s.cancel_handle().cancel();
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        let again = settled(&mut s).await;
        assert!(again.is_ok(), "{again:?}");
        closed(s).await.unwrap();
    }
}

#[cfg(feature = "mongodb")]
mod mongodb {
    use super::*;
    use crate::support::{MgFixture, code_of, mg};
    use bson::doc;
    use dbento_core::{SessionOptions, Writes};
    use dbento_testkit::MgUser::Writer;

    /// Updates both documents of `w`, sleeping `ms` on each before it matches.
    fn slow_update(ms: u32) -> String {
        format!("db.w.updateMany({{$where: 'sleep({ms}) || true'}}, {{$set: {{k: 9}}}})")
    }

    /// `w` holds `{_id: 1, k: 1}` and `{_id: 2, k: 2}`; with `unique` its index on `k` makes a
    /// second `k: 9` fail E11000 after the first document is updated.
    async fn two_docs(unique: bool) -> MgFixture {
        let fx = mg("").await;
        fx.db
            .run(doc! { "insert": "w", "documents": [{ "_id": 1, "k": 1 }, { "_id": 2, "k": 2 }] })
            .await;
        if unique {
            fx.db
                .run(doc! {
                    "createIndexes": "w",
                    "indexes": [{ "key": { "k": 1 }, "name": "k_1", "unique": true }],
                })
                .await;
        }
        fx
    }

    fn duplicate_key(r: Result<(), ExecuteError>) {
        match r {
            Err(e @ ExecuteError::Database { .. }) => {
                assert_eq!(code_of(e), "11000", "the duplicate key on k");
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_dropped_write_that_fails_reports_its_error_once() {
        let fx = two_docs(true).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(500)).await;
        duplicate_key(settled(&mut s).await);
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "db.w.countDocuments({k: 9})").await,
            text("1")
        );
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_that_fails_reports_its_error() {
        let fx = two_docs(true).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(500)).await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::Database { .. })), "{c:?}");
    }

    #[tokio::test]
    async fn a_dropped_read_settles_ok() {
        let fx = two_docs(false).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        let find = "db.w.find({$where: 'sleep(1000) || true'})";
        {
            let mut script = s.script(find);
            let pending = script.next().await.unwrap().unwrap();
            assert_eq!(pending.classification().writes, Writes::No);
        }
        abandon(&mut s, find).await;
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_settles_ok_and_its_documents_are_kept() {
        let fx = two_docs(false).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(500)).await;
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "db.w.countDocuments({k: 9})").await,
            text("2")
        );
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_dropped_write_past_the_drain_cap_closes_the_session() {
        let fx = two_docs(false).await;
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(200));
        let mut s = fx.session(Writer, opts).await;
        abandon(&mut s, &slow_update(2000)).await;
        let dropped = Instant::now();
        let r = settled(&mut s).await;
        let took = dropped.elapsed();
        assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
        assert!(took < Duration::from_secs(2), "settle took {took:?}");
        let next = run(&mut s, "db.w.find()", Limits::default())
            .await
            .remove(0);
        assert!(
            matches!(next, Err(ExecuteError::SessionClosed)),
            "{:?}",
            next.err()
        );
        // Settle already reported the unknown fate, so close has nothing left to report.
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_after_a_dropped_write_past_the_drain_cap_reports_it_unconfirmed() {
        let fx = two_docs(false).await;
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(200));
        let mut s = fx.session(Writer, opts).await;
        abandon(&mut s, &slow_update(2000)).await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::WriteUnconfirmed)), "{c:?}");
    }

    #[tokio::test]
    async fn a_cancelled_write_that_fails_reports_its_error_at_settle() {
        let fx = two_docs(true).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        let handle = s.cancel_handle();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            handle.cancel();
        });
        let r = run(&mut s, &slow_update(500), Limits::default())
            .await
            .remove(0);
        assert!(
            matches!(r, Err(ExecuteError::Cancelled)),
            "{:?}",
            r.map(|ran| ran.outcome)
        );
        stop.await.unwrap();
        duplicate_key(settled(&mut s).await);
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    /// Runs `sql` on `s` while a spawned task cancels after 300 ms; the answer and how long
    /// the statement took.
    async fn cancelled_after_300ms(
        s: &mut Session,
        sql: &str,
    ) -> (Result<(), ExecuteError>, Duration) {
        let handle = s.cancel_handle();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            handle.cancel();
        });
        let started = Instant::now();
        let r = run(s, sql, Limits::default()).await.remove(0).map(|_| ());
        let took = started.elapsed();
        stop.await.unwrap();
        (r, took)
    }

    #[tokio::test]
    async fn cancelling_while_a_dropped_write_drains_answers_cancelled_promptly() {
        let fx = two_docs(false).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(2000)).await;
        let (r, took) = cancelled_after_300ms(&mut s, "db.w.countDocuments({})").await;
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        assert!(took < Duration::from_secs(1), "the statement took {took:?}");
        // The write stayed parked, so the next statement waits for it and then sees its effect.
        assert_eq!(
            first_cell(&mut s, "db.w.countDocuments({k: 9})").await,
            text("2")
        );
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_write_still_draining_when_cancelled_reports_its_failure_once() {
        let fx = two_docs(true).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(2000)).await;
        let (r, took) = cancelled_after_300ms(&mut s, "db.w.countDocuments({})").await;
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        assert!(took < Duration::from_secs(1), "the statement took {took:?}");
        duplicate_key(settled(&mut s).await);
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn a_cancel_sent_before_the_next_statement_answers_without_waiting_on_the_drain() {
        let fx = two_docs(true).await;
        let mut s = fx.session(Writer, SessionOptions::default()).await;
        abandon(&mut s, &slow_update(2000)).await;
        let cancel = s.cancel_handle();
        let started = Instant::now();
        let r = {
            let mut script = s.script("db.w.countDocuments({})");
            let pending = script.next().await.unwrap().unwrap();
            cancel.cancel();
            pending.execute(Limits::default()).await.map(|_| ())
        };
        let took = started.elapsed();
        assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        assert!(took < Duration::from_secs(1), "the statement took {took:?}");
        duplicate_key(settled(&mut s).await);
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    }
}

#[cfg(feature = "libsql")]
mod libsql {
    use super::*;
    use crate::support::{LqFixture, lq};
    use dbento_core::SessionOptions;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

    /// What the proxy lets through from sqld to the session.
    const PASS: u8 = 0;
    const HOLD_BODY: u8 = 1;
    const HOLD_ALL: u8 = 2;

    /// One inserted row holding a count of three million.
    fn slow_insert(table: &str) -> String {
        format!(
            "INSERT INTO {table} SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL \
             SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r)"
        )
    }

    /// A loopback proxy to sqld: requests always pass. Under `HOLD_BODY` the next response
    /// head passes and what follows it waits until the mode is back to `PASS`; any other mode
    /// holds every answer byte.
    async fn proxy(server: &str, mode: Arc<AtomicU8>) -> u16 {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = server.trim_start_matches("http://").to_owned();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let upstream = upstream.clone();
                let mode = Arc::clone(&mode);
                tokio::spawn(async move {
                    let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                    let (mut client_read, mut client_write) = client.into_split();
                    let (mut server_read, mut server_write) = server.into_split();
                    let up = tokio::io::copy(&mut client_read, &mut server_write);
                    let down = async move {
                        let mut buffer = vec![0u8; 64 * 1024];
                        // The bytes since HOLD_BODY began, until the head's end is found in them.
                        let mut head: Option<Vec<u8>> = Some(Vec::new());
                        while let Ok(read @ 1..) = server_read.read(&mut buffer).await {
                            let mut chunk = &buffer[..read];
                            if mode.load(Relaxed) == HOLD_BODY
                                && let Some(seen) = head.as_mut()
                            {
                                let before = seen.len();
                                seen.extend_from_slice(chunk);
                                let end = seen.windows(4).position(|w| w == b"\r\n\r\n");
                                let passes = end.map_or(chunk.len(), |at| at + 4 - before);
                                if client_write.write_all(&chunk[..passes]).await.is_err() {
                                    return;
                                }
                                if end.is_none() {
                                    continue;
                                }
                                head = None;
                                chunk = &chunk[passes..];
                            }
                            while mode.load(Relaxed) != PASS {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            if client_write.write_all(chunk).await.is_err() {
                                return;
                            }
                        }
                    };
                    let _ = tokio::join!(up, down);
                });
            }
        });
        port
    }

    /// A read-write session on `fx`'s sqld through a fresh `proxy`.
    async fn proxied(fx: &LqFixture, mode: &Arc<AtomicU8>) -> (tempfile::TempDir, Session) {
        let port = proxy(fx.server.url(), Arc::clone(mode)).await;
        let dir = tempfile::tempdir().unwrap();
        let toml = fx
            .server
            .connection_toml("px", "")
            .replace(fx.server.url(), &format!("http://127.0.0.1:{port}"));
        std::fs::write(
            dir.path().join("dbento.toml"),
            format!("dbento = 1\n{toml}"),
        )
        .unwrap();
        let ws = dbento_core::Workspace::open(dir.path()).unwrap();
        let token = dbento_core::Secret::new(fx.server.mint(&serde_json::json!({})));
        let s = dbento_core::connect(
            &ws,
            ws.declared("px").unwrap(),
            Some(token),
            SessionOptions::default(),
        )
        .await
        .unwrap();
        (dir, s)
    }

    /// Drops `table`'s slow insert after its response head and before its first entry, then
    /// lets the rest of the answer through.
    async fn dropped_after_the_head(fx: &LqFixture, table: &str) -> Session {
        let mode = Arc::new(AtomicU8::new(PASS));
        let (_dir, mut s) = proxied(fx, &mode).await;
        mode.store(HOLD_BODY, Relaxed);
        abandon(&mut s, &slow_insert(table)).await;
        mode.store(PASS, Relaxed);
        s
    }

    #[tokio::test]
    async fn a_write_dropped_after_its_head_that_fails_reports_its_error_once() {
        let fx = lq("").await;
        fx.exec("DROP TABLE IF EXISTS dropped_fails; CREATE TABLE dropped_fails(n INTEGER CHECK (n < 0))")
            .await;
        let mut s = dropped_after_the_head(&fx, "dropped_fails").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "SELECT count(*) FROM dropped_fails").await,
            text("0")
        );
        closed(s).await.unwrap();
    }

    #[tokio::test]
    async fn closing_after_a_write_dropped_after_its_head_that_fails_reports_its_error() {
        let fx = lq("").await;
        fx.exec("DROP TABLE IF EXISTS dropped_closes; CREATE TABLE dropped_closes(n INTEGER CHECK (n < 0))")
            .await;
        let s = dropped_after_the_head(&fx, "dropped_closes").await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::Database { .. })), "{c:?}");
        assert_eq!(fx.text("SELECT count(*) FROM dropped_closes").await, "0");
    }

    #[tokio::test]
    async fn a_write_dropped_after_its_head_that_succeeds_settles_ok_and_its_row_is_kept() {
        let fx = lq("").await;
        fx.exec("DROP TABLE IF EXISTS dropped_succeeds; CREATE TABLE dropped_succeeds(n INTEGER)")
            .await;
        let mut s = dropped_after_the_head(&fx, "dropped_succeeds").await;
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "SELECT n FROM dropped_succeeds").await,
            text("3000000")
        );
        closed(s).await.unwrap();
        assert_eq!(fx.text("SELECT n FROM dropped_succeeds").await, "3000000");
    }

    #[tokio::test]
    async fn a_write_dropped_before_its_response_head_that_fails_reports_its_error() {
        let fx = lq("").await;
        fx.exec("DROP TABLE IF EXISTS dropped_headless_fails; CREATE TABLE dropped_headless_fails(n INTEGER CHECK (n < 0))")
            .await;
        let (_dir, mut s) = dropped_before_the_head(&fx, "dropped_headless_fails").await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::Database { .. })), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
        assert_eq!(
            fx.text("SELECT count(*) FROM dropped_headless_fails").await,
            "0"
        );
    }

    #[tokio::test]
    async fn a_write_dropped_before_its_response_head_that_succeeds_settles_ok_and_its_row_is_kept()
    {
        let fx = lq("").await;
        fx.exec("DROP TABLE IF EXISTS dropped_headless; CREATE TABLE dropped_headless(n INTEGER)")
            .await;
        let (_dir, mut s) = dropped_before_the_head(&fx, "dropped_headless").await;
        settled(&mut s).await.unwrap();
        assert_eq!(
            first_cell(&mut s, "SELECT n FROM dropped_headless").await,
            text("3000000")
        );
        closed(s).await.unwrap();
        assert_eq!(fx.text("SELECT n FROM dropped_headless").await, "3000000");
    }

    /// Describes `table`'s slow insert, then drops its execute while the proxy holds every byte
    /// of the answer, then lets the answer through.
    async fn dropped_before_the_head(fx: &LqFixture, table: &str) -> (tempfile::TempDir, Session) {
        let mode = Arc::new(AtomicU8::new(PASS));
        let (dir, mut s) = proxied(fx, &mode).await;
        {
            let mut script = s.script(&slow_insert(table));
            let pending = script.next().await.unwrap().unwrap();
            mode.store(HOLD_ALL, Relaxed);
            let gave_up = tokio::time::timeout(
                Duration::from_millis(300),
                pending.execute(Limits::default()),
            )
            .await;
            assert!(gave_up.is_err(), "the write answered through a held proxy");
        }
        mode.store(PASS, Relaxed);
        (dir, s)
    }
}
