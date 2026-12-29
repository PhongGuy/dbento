//! A cancel that is still on its way to the server: it holds back the next command, so it never
//! hits a later statement or the user's transaction, and nothing is lost to prevent that.
use std::future::Future;
use std::time::Duration;

use dbento_core::{
    CancelHandle, Engine, ExecuteError, ExplainMode, ExplainRequest, IntrospectError, Limits,
    Session, SessionOptions, TxnError, TxnState, WriteFate, explain_request,
};

use crate::dropped_first_step::{bounded, closed, polled_once, settled, until};
use crate::support::pg_proxy::{HeldCancels, held_cancels_fixture};
use crate::support::{Cell, PgFixture, run, text};

/// Waits on the holder's advisory lock.
const GATED: &str = "SELECT pg_advisory_xact_lock_shared(42)";

/// Sleeps long enough for a cancel to arrive while it runs.
const SLOW: &str = "SELECT pg_sleep(3)";

struct Held {
    fx: PgFixture,
    proxy: HeldCancels,
    holder: tokio_postgres::Client,
    s: Session,
    pid: String,
    cancel: CancelHandle,
}

/// Waits long enough for a busy machine, and still far below the 60 s of a whole test.
fn patient() -> SessionOptions {
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_secs(3));
    opts.bounds.cancel = Some(Duration::from_millis(500));
    opts
}

/// `patient`, giving up on a cancel's hang-up after half a second, as after a lost route.
fn soon_unknown() -> SessionOptions {
    let mut opts = patient();
    opts.bounds.cancel_watch = Some(Duration::from_millis(500));
    opts
}

/// A session behind a proxy that holds its cancels, beside a holder of the lock of `GATED`.
async fn held_with(opts: SessionOptions) -> Held {
    let (fx, proxy) = held_cancels_fixture().await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute("CREATE TABLE t(k int PRIMARY KEY, v text); SELECT pg_advisory_lock(42)")
        .await
        .unwrap();
    let mut s = fx.session(opts).await;
    let cancel = s.cancel_handle();
    let pid = one_cell(&mut s, "SELECT pg_backend_pid()::text").await;
    Held {
        fx,
        proxy,
        holder,
        s,
        pid,
        cancel,
    }
}

async fn one_cell(s: &mut Session, sql: &str) -> String {
    let ran = run(s, sql, Limits::default()).await.remove(0).unwrap();
    match &ran.rows[0][0] {
        Cell::Text(t) => t.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{other:?}"),
    }
}

/// Runs `sql`, none of whose statements may fail.
async fn run_all(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        assert!(r.is_ok(), "{sql}: {:?}", r.err());
    }
}

/// The result of the only statement of `sql`.
async fn only(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let mut all = run(s, sql, Limits::default()).await;
    assert_eq!(all.len(), 1, "{sql}");
    all.remove(0).map(|_| ())
}

fn analyze(sql: &str) -> ExplainRequest {
    explain_request(Engine::Postgres, sql, ExplainMode::Analyze).unwrap()
}

impl Held {
    async fn unlock(&self) {
        self.holder
            .batch_execute("SELECT pg_advisory_unlock(42)")
            .await
            .unwrap();
    }

    /// Every `v` in `t` in key order, read by another connection.
    async fn saved(&self) -> Option<String> {
        self.fx
            .db
            .scalar("SELECT string_agg(v, ',' ORDER BY k) FROM t")
            .await
    }

    /// Opens a transaction with one insert in it.
    async fn begin_with_a_row(&mut self) {
        self.s.begin().await.unwrap();
        run_all(&mut self.s, "INSERT INTO t VALUES (1, 'mine')").await;
    }

    /// Runs `GATED` as `how`, stops it while it waits, and lets it finish before the stop has
    /// arrived.
    async fn stop_too_late(&mut self, how: Gated) {
        let Held {
            fx,
            proxy,
            holder,
            s,
            pid,
            cancel,
        } = self;
        let gated = async {
            match how {
                Gated::Statement => only(s, GATED).await,
                Gated::Explained => s.explain(&analyze(GATED)).await.map(|_| ()),
            }
        };
        let stop = async {
            assert!(
                backend(fx, pid, "wait_event_type = 'Lock'").await,
                "the statement never waited"
            );
            cancel.cancel();
            proxy.held(1).await;
            holder
                .batch_execute("SELECT pg_advisory_unlock(42)")
                .await
                .unwrap();
        };
        let (ran, ()) = tokio::join!(gated, stop);
        ran.unwrap_or_else(|e| panic!("{how:?} finished before its stop arrived, yet: {e}"));
    }

    /// Drops a lookup that runs in a block of its own or in the user's, under its savepoint, while
    /// it waits on the holder, and lets the lock go once its cancel is held.
    async fn drop_a_lookup(&mut self) {
        self.holder
            .batch_execute(
                "BEGIN; LOCK TABLE pg_catalog.pg_depend, pg_catalog.pg_attrdef \
                 IN ACCESS EXCLUSIVE MODE",
            )
            .await
            .unwrap();
        {
            let lookup = self.s.schema_objects("public");
            tokio::select! {
                r = lookup => panic!("the lookup answered: {r:?}"),
                waits = backend(&self.fx, &self.pid, "wait_event_type = 'Lock'") => {
                    assert!(waits, "the lookup never waited");
                }
            }
        }
        // The cancel leaves on the first poll of whatever settles next.
        let r = polled_once(self.s.settle()).await;
        assert!(r.is_pending(), "the settle had nothing to cancel: {r:?}");
        self.proxy.held(1).await;
        if self.proxy.delivers() {
            let ended = "wait_event_type IS DISTINCT FROM 'Lock'";
            assert!(
                backend(&self.fx, &self.pid, ended).await,
                "the stop never ended the lookup"
            );
        }
        self.holder.batch_execute("ROLLBACK").await.unwrap();
    }

    /// Runs `SLOW` as the next statement and, if it ever reaches the server, lets the held cancel
    /// through while it runs.
    async fn next_statement(&mut self) -> Result<(), ExecuteError> {
        let (fx, proxy, pid) = (&self.fx, &self.proxy, &self.pid);
        let late = async {
            if backend(fx, pid, "wait_event = 'PgSleep'").await {
                proxy.release();
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            r = only(&mut self.s, SLOW) => r,
            () = late => unreachable!("it never ends"),
        }
    }

    /// The next statement is refused while the cancel is held, and the session goes on.
    async fn refuses_the_next_statement(&mut self, label: &str) {
        let r = self.next_statement().await;
        assert!(
            refused(&r),
            "{label}: {r:?}, transaction {:?}",
            self.s.transaction_state()
        );
    }

    /// Lets the cancel arrive while the session runs nothing.
    async fn let_it_land(&self) {
        self.proxy.release();
        self.proxy.landed(1).await;
    }
}

#[derive(Debug, Clone, Copy)]
enum Gated {
    Statement,
    Explained,
}

/// Waits until `condition` holds for the backend `pid` in pg_stat_activity.
async fn backend(fx: &PgFixture, pid: &str, condition: &str) -> bool {
    let probe =
        format!("SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid} AND ({condition})");
    until(|| async { fx.db.scalar(&probe).await.as_deref() == Some("1") }).await
}

const REFUSED: &str = "an earlier stop may still reach the server, so this was not sent; try \
                       again in a moment (an open transaction can still be rolled back)";
const STRANDED: &str = "an earlier stop may still reach the server, so this was not sent; commit \
                        or roll back this transaction";

const ENDED: &str = "the session is closed: an earlier stop could still arrive and hit what is \
                     sent next, so this was not sent and the session was ended; try again";

/// Whether the session ended for a stop that nobody can place, and no transaction was lost with it.
fn ended_for_the_stop(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(e @ ExecuteError::SessionEnded { .. }) if e.to_string() == ENDED)
}

fn refused<T>(r: &Result<T, ExecuteError>) -> bool {
    matches!(r, Err(e) if e.to_string() == REFUSED)
}

fn stranded<T>(r: &Result<T, ExecuteError>) -> bool {
    matches!(r, Err(e) if e.to_string() == STRANDED)
}

/// How long a call may take that the bounds of `patient` limit.
async fn within<T>(what: &str, call: impl Future<Output = T>) -> T {
    let r = tokio::time::timeout(Duration::from_secs(25), call).await;
    r.unwrap_or_else(|_| panic!("{what} waited without a limit"))
}

async fn a_held_cancel_spares_the_transaction(how: Gated) {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        held.stop_too_late(how).await;
        held.refuses_the_next_statement("next").await;
        let state = held.s.transaction_state();
        assert_eq!(state, TxnState::Open, "the refusal cost the transaction");
        let refused_commit = held.s.commit().await;
        assert!(
            matches!(&refused_commit, Err(TxnError::Session(e)) if e.to_string() == REFUSED),
            "{refused_commit:?}"
        );
        held.let_it_land().await;
        run_all(&mut held.s, "INSERT INTO t VALUES (2, 'later')").await;
        held.s.commit().await.unwrap();
        let saved = held.saved().await;
        assert_eq!(saved.as_deref(), Some("mine,later"), "a row was lost");
        closed(held.s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn an_explains_held_cancel_never_hits_the_users_transaction() {
    a_held_cancel_spares_the_transaction(Gated::Explained).await;
}

#[tokio::test]
async fn a_statements_held_cancel_never_hits_the_users_transaction() {
    a_held_cancel_spares_the_transaction(Gated::Statement).await;
}

#[tokio::test]
async fn a_dropped_lookups_held_cancel_never_hits_a_later_statement() {
    bounded(async {
        for in_block in [true, false] {
            let mut held = held_with(patient()).await;
            if in_block {
                held.begin_with_a_row().await;
            }
            held.drop_a_lookup().await;
            held.refuses_the_next_statement(&format!("in_block {in_block}"))
                .await;
            let looked = held.s.schema_objects("public").await;
            assert!(
                matches!(&looked, Err(IntrospectError::Execute(e)) if e.to_string() == REFUSED),
                "in_block {in_block}: {looked:?}"
            );
            held.let_it_land().await;
            run_all(&mut held.s, "INSERT INTO t VALUES (2, 'later')").await;
            if in_block {
                held.s.commit().await.unwrap();
            }
            let saved = held.saved().await;
            let want = if in_block { "mine,later" } else { "later" };
            assert_eq!(saved.as_deref(), Some(want), "in_block {in_block}");
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_write_that_finished_while_its_cancel_is_held_is_a_success() {
    bounded(async {
        let mut held = held_with(patient()).await;
        let Held {
            fx,
            proxy,
            holder,
            s,
            pid,
            cancel,
        } = &mut held;
        let insert = "INSERT INTO t SELECT 1, 'mine' \
                      FROM (SELECT pg_advisory_xact_lock_shared(42)) AS gate";
        let (ran, ()) = tokio::join!(only(s, insert), async {
            assert!(backend(fx, pid, "wait_event_type = 'Lock'").await);
            cancel.cancel();
            proxy.held(1).await;
            holder
                .batch_execute("SELECT pg_advisory_unlock(42)")
                .await
                .unwrap();
        });
        ran.unwrap();
        settled(&mut held.s).await.unwrap();
        assert_eq!(held.saved().await.as_deref(), Some("mine"));
        closed(held.s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_rollback_goes_through_while_a_cancel_is_held() {
    bounded(async {
        for typed in [false, true] {
            let mut held = held_with(patient()).await;
            held.begin_with_a_row().await;
            held.stop_too_late(Gated::Explained).await;
            // A cancel that did hit the ROLLBACK leaves the transaction open, so it goes again.
            if !typed {
                held.proxy.refuse_rollbacks(1);
                held.s.rollback().await.unwrap();
                assert_eq!(held.proxy.rollbacks_to_refuse(), 0);
                assert_eq!(held.s.transaction_state(), TxnState::Idle);
            } else {
                // It can be tried again in a moment, so nothing is risked for it.
                let r = only(&mut held.s, "ROLLBACK").await;
                assert!(refused(&r), "{r:?}");
                assert_eq!(held.s.transaction_state(), TxnState::Open);
            }
            held.refuses_the_next_statement(&format!("typed {typed}"))
                .await;
            held.let_it_land().await;
            if typed {
                run_all(&mut held.s, "ROLLBACK").await;
            }
            run_all(&mut held.s, "INSERT INTO t VALUES (1, 'later')").await;
            assert_eq!(held.saved().await.as_deref(), Some("later"));
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_rollback_is_repeated_only_once_for_each_cancel() {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        held.stop_too_late(Gated::Explained).await;
        held.proxy.refuse_rollbacks(2);
        let r = held.s.rollback().await;
        assert!(
            matches!(r, Err(TxnError::Session(ExecuteError::Cancelled))),
            "{r:?}"
        );
        assert_eq!(held.proxy.rollbacks_to_refuse(), 0);
        held.s.rollback().await.unwrap();
        assert_eq!(held.saved().await, None);
        closed(held.s).await.unwrap();
    })
    .await;
}

/// Ends the transaction in one way.
async fn end(s: &mut Session, how: &str) -> Result<(), ExecuteError> {
    let txn = match how {
        "commit()" => s.commit().await,
        "rollback()" => s.rollback().await,
        sql => return only(s, sql).await,
    };
    match txn {
        Ok(()) => Ok(()),
        Err(TxnError::Session(e)) => Err(e),
        Err(e) => panic!("{how}: {e}"),
    }
}

#[tokio::test]
async fn a_cancel_whose_end_is_unknown_leaves_the_transaction_to_be_ended() {
    bounded(async {
        for (how, saved) in [
            ("commit()", true),
            ("COMMIT", true),
            ("END", true),
            ("rollback()", false),
            ("ROLLBACK", false),
            ("ABORT", false),
        ] {
            let mut held = held_with(soon_unknown()).await;
            held.begin_with_a_row().await;
            run_all(&mut held.s, "SAVEPOINT mine").await;
            held.stop_too_late(Gated::Explained).await;
            for sql in [
                "SELECT 1",
                "ROLLBACK TO SAVEPOINT mine",
                "PREPARE TRANSACTION 'held'",
            ] {
                let r = only(&mut held.s, sql).await;
                assert!(stranded(&r), "{how}: {sql}: {r:?}");
            }
            assert_eq!(held.s.transaction_state(), TxnState::Open, "{how}");
            let ended = end(&mut held.s, how).await;
            assert!(ended.is_ok(), "{how}: {ended:?}");
            let row = held.saved().await;
            assert_eq!(row.is_some(), saved, "{how}: {row:?}");
            // Nothing is left to keep, so the doubt goes with the session.
            let r = only(&mut held.s, "SELECT 1").await;
            assert!(ended_for_the_stop(&r), "{how}: {r:?}");
            assert_eq!(held.s.transaction_state(), TxnState::Unknown, "{how}");
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_commit_that_an_unknown_cancel_hit_says_so() {
    for how in ["commit()", "COMMIT", "END", "COMMIT AND CHAIN"] {
        bounded(a_commit_hit_by_an_unknown_cancel(how)).await;
    }
}

/// `how` commits a row whose deferred trigger sleeps, and the cancel arrives in that sleep.
async fn a_commit_hit_by_an_unknown_cancel(how: &str) {
    let mut held = held_with(soon_unknown()).await;
    held.holder
        .batch_execute(
            "CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED); \
                 CREATE FUNCTION wait_there() RETURNS trigger LANGUAGE plpgsql AS \
                 $$BEGIN PERFORM pg_sleep(30); RETURN NULL; END$$; \
                 CREATE CONSTRAINT TRIGGER slow AFTER INSERT ON d DEFERRABLE INITIALLY DEFERRED \
                 FOR EACH ROW EXECUTE FUNCTION wait_there()",
        )
        .await
        .unwrap();
    held.s.begin().await.unwrap();
    run_all(&mut held.s, "INSERT INTO d VALUES (1)").await;
    held.stop_too_late(Gated::Statement).await;
    let r = only(&mut held.s, "SELECT 1").await;
    assert!(stranded(&r), "{r:?}");
    let (fx, proxy, pid) = (&held.fx, &held.proxy, &held.pid);
    let (r, ()) = tokio::join!(end(&mut held.s, how), async {
        assert!(
            backend(fx, pid, "wait_event = 'PgSleep'").await,
            "{how} never ran its trigger"
        );
        proxy.release();
    });
    let e = r.expect_err(how);
    assert!(matches!(e, ExecuteError::Cancelled), "{how}: {e:?}");
    let saved = held.fx.db.scalar("SELECT count(*)::text FROM d").await;
    assert_eq!(saved.as_deref(), Some("0"), "{how}");
    if how != "commit()" {
        let fate = e.write_fate(Engine::Postgres, how);
        assert_eq!(fate, WriteFate::NotSaved, "{how}");
    }
    closed(held.s).await.unwrap();
}

#[tokio::test]
async fn a_cancel_whose_end_is_unknown_ends_a_session_with_no_transaction() {
    bounded(async {
        for how in [Gated::Statement, Gated::Explained] {
            let mut held = held_with(soon_unknown()).await;
            held.stop_too_late(how).await;
            let r = match how {
                Gated::Statement => only(&mut held.s, "SELECT 1").await,
                Gated::Explained => match held.s.begin().await {
                    Err(TxnError::Session(e)) => Err(e),
                    other => panic!("{other:?}"),
                },
            };
            assert!(ended_for_the_stop(&r), "{how:?}: {r:?}");
            assert_eq!(held.s.transaction_state(), TxnState::Unknown, "{how:?}");
            // Whatever asks next hears the same reason.
            let r = held.s.settle().await;
            assert!(ended_for_the_stop(&r), "{how:?}: {r:?}");
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_stopped_explain_leaves_the_transaction_open_while_its_cancel_is_unanswered() {
    bounded(async {
        for unknown in [false, true] {
            let opts = if unknown { soon_unknown() } else { patient() };
            let mut held = held_with(opts).await;
            held.begin_with_a_row().await;
            held.proxy.deliver();
            let request = analyze("INSERT INTO t SELECT 2, 'explained' FROM pg_sleep(30)");
            let (fx, pid, cancel) = (&held.fx, &held.pid, &held.cancel);
            let (ran, ()) = tokio::join!(held.s.explain(&request), async {
                assert!(backend(fx, pid, "wait_event = 'PgSleep'").await);
                cancel.cancel();
            });
            assert!(matches!(ran, Err(ExecuteError::Cancelled)), "{ran:?}");
            let state = held.s.transaction_state();
            assert_eq!(
                state,
                TxnState::Open,
                "unknown {unknown}: no commit is offered"
            );
            if !unknown {
                let r = held.s.commit().await;
                assert!(
                    matches!(&r, Err(TxnError::Session(e)) if e.to_string() == REFUSED),
                    "{r:?}"
                );
                assert_eq!(held.s.transaction_state(), TxnState::Open);
                held.let_it_land().await;
            }
            let r = held.s.commit().await;
            assert!(r.is_ok(), "unknown {unknown}: {r:?}");
            let saved = held.saved().await;
            assert_eq!(saved.as_deref(), Some("mine"), "unknown {unknown}");
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_stopped_lookup_leaves_the_transaction_open_while_its_cancel_is_unanswered() {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        held.proxy.deliver();
        held.drop_a_lookup().await;
        held.proxy.landed(1).await;
        settled(&mut held.s).await.unwrap();
        assert_eq!(held.s.transaction_state(), TxnState::Open);
        held.proxy.release();
        held.s.commit().await.unwrap();
        assert_eq!(held.saved().await.as_deref(), Some("mine"));
        closed(held.s).await.unwrap();
    })
    .await;
}

// On this runtime nothing answers the ROLLBACK before the next call reads the state.
#[tokio::test]
async fn a_dropped_rollback_is_waited_out_before_a_commit() {
    bounded(async {
        for how in ["commit()", "COMMIT", "rollback()", "begin()"] {
            for explained in [false, true] {
                let label = format!("{how}, explained {explained}");
                let mut held = held_with(patient()).await;
                held.begin_with_a_row().await;
                if explained {
                    held.stop_too_late(Gated::Explained).await;
                }
                let dropped = if explained {
                    // The settle before it waits for the held cancel first.
                    held.proxy.hold_answers(true);
                    let sent =
                        tokio::time::timeout(Duration::from_secs(1), held.s.rollback()).await;
                    held.proxy.hold_answers(false);
                    held.proxy.release();
                    sent.is_err()
                } else {
                    polled_once(held.s.rollback()).await.is_pending()
                };
                assert!(dropped, "{label}: the rollback was answered at once");
                let state = held.s.transaction_state();
                match how {
                    "commit()" => {
                        let r = held.s.commit().await;
                        assert!(matches!(r, Err(TxnError::NotOpen)), "{label}: {r:?}");
                    }
                    "rollback()" => {
                        let r = held.s.rollback().await;
                        assert!(
                            matches!(r, Ok(()) | Err(TxnError::NotOpen)),
                            "{label}: {r:?}"
                        );
                    }
                    "begin()" => {
                        held.s.begin().await.unwrap();
                        held.s.rollback().await.unwrap();
                    }
                    sql => drop(only(&mut held.s, sql).await),
                }
                assert_ne!(
                    state,
                    TxnState::Open,
                    "{label}: it offers what is being undone"
                );
                assert_eq!(held.s.transaction_state(), TxnState::Idle, "{label}");
                assert_eq!(held.saved().await, None, "{label}");
                run_all(&mut held.s, "INSERT INTO t VALUES (1, 'later')").await;
                let saved = held.saved().await;
                assert_eq!(saved.as_deref(), Some("later"), "{label}");
                closed(held.s).await.unwrap();
            }
        }
    })
    .await;
}

#[tokio::test]
async fn a_write_dropped_behind_a_held_cancel_still_warns_when_the_connection_is_lost() {
    bounded(async {
        let mut held = held_with(patient()).await;
        {
            let mut script = held
                .s
                .script("INSERT INTO t SELECT 1, 'x' FROM (SELECT pg_advisory_xact_lock(42)) AS g");
            let insert = script.next().await.unwrap().unwrap();
            tokio::select! {
                r = insert.execute(Limits::default()) => panic!("answered: {:?}", r.err()),
                waits = backend(&held.fx, &held.pid, "wait_event_type = 'Lock'") => assert!(waits),
            }
        }
        held.cancel.cancel();
        held.proxy.held(1).await;
        {
            let mut script = held.s.script("SELECT 1");
            assert!(polled_once(script.next()).await.is_pending());
        }
        held.proxy.cut();
        let c = closed(held.s).await;
        assert!(matches!(c, Err(ExecuteError::WriteUnconfirmed)), "{c:?}");
    })
    .await;
}

#[tokio::test]
async fn a_script_that_ends_while_a_cancel_is_held_ends_as_it_would_without_one() {
    bounded(async {
        for read_only in [false, true] {
            let mut opts = patient();
            opts.force_read_only = read_only;
            let mut held = held_with(opts).await;
            // `only` also checks that no later answer follows the statement's.
            held.stop_too_late(Gated::Statement).await;
            settled(&mut held.s).await.unwrap();
            assert_eq!(held.s.transaction_state(), TxnState::Idle, "{read_only}");
            held.refuses_the_next_statement(&format!("read_only {read_only}"))
                .await;
            held.let_it_land().await;
            let r = run(&mut held.s, "SELECT 1::text", Limits::default()).await;
            assert_eq!(r[0].as_ref().unwrap().rows, vec![vec![text("1")]]);
            closed(held.s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_rollback_behind_a_blocked_explain_returns() {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        {
            let request = analyze(GATED);
            tokio::select! {
                r = held.s.explain(&request) => panic!("answered: {r:?}"),
                waits = backend(&held.fx, &held.pid, "wait_event_type = 'Lock'") => assert!(waits),
            }
        }
        let r = within("the rollback", held.s.rollback()).await;
        assert!(
            matches!(r, Err(TxnError::Session(ExecuteError::SessionClosed))),
            "{r:?}"
        );
        assert_eq!(held.s.transaction_state(), TxnState::Unknown);
        held.unlock().await;
        assert_eq!(held.saved().await, None);
        closed(held.s).await.unwrap();
    })
    .await;
}

// The failed block refuses the savepoint, and the cancel comes while that is on its way.
#[tokio::test]
async fn an_explain_that_could_not_open_leaves_its_close_owed_while_a_cancel_is_held() {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        let failed = only(&mut held.s, "SELECT 1 / 0").await;
        assert!(failed.is_err());
        let request = analyze("SELECT 1");
        {
            let pending = held.s.prepare_explain(&request).await.unwrap();
            let mut ran = std::pin::pin!(pending.run());
            let first = std::future::poll_fn(|cx| std::task::Poll::Ready(ran.as_mut().poll(cx)));
            assert!(first.await.is_pending(), "the open answered at once");
            held.cancel.cancel();
            let r = within("the explain", ran).await;
            assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        }
        assert_eq!(held.s.transaction_state(), TxnState::Failed);
        held.let_it_land().await;
        let r = held.s.commit().await;
        assert!(matches!(r, Err(TxnError::Failed)), "{r:?}");
        held.s.rollback().await.unwrap();
        run_all(&mut held.s, "INSERT INTO t VALUES (1, 'later')").await;
        assert_eq!(held.saved().await.as_deref(), Some("later"));
        closed(held.s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_stop_between_a_prepare_and_its_execute_still_answers_cancelled() {
    bounded(async {
        let mut held = held_with(patient()).await;
        held.begin_with_a_row().await;
        {
            let mut script = held.s.script("INSERT INTO t VALUES (2, 'never')");
            let pending = script.next().await.unwrap().unwrap();
            held.cancel.cancel();
            held.proxy.held(1).await;
            let r = pending.execute(Limits::default()).await.map(|_| ());
            assert!(matches!(r, Err(ExecuteError::Cancelled)), "{r:?}");
        }
        assert_eq!(held.s.transaction_state(), TxnState::Open);
        held.let_it_land().await;
        held.s.commit().await.unwrap();
        assert_eq!(held.saved().await.as_deref(), Some("mine"));
        closed(held.s).await.unwrap();
    })
    .await;
}
