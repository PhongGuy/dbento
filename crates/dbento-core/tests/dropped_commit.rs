//! A manual COMMIT whose caller stopped waiting: a refusal is told once by the next settle or
//! close, whatever runs in between, and a commit that went well stays quiet and keeps its rows.
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::task::{Context, Poll};
use std::time::Duration;

use crate::dropped_first_step::{bounded, closed, settled};
use crate::support::{run, sqlite_fixture};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions, TxnState};

async fn exec(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

/// Polls `f` once with room for `ready` answers in tokio's cooperative budget. Past them a channel
/// reads as pending even when its answer is there, so a fast worker cannot answer the poll that sends.
async fn polled_with<F: Future + Unpin>(f: &mut F, ready: usize) -> Poll<F::Output> {
    let spend = |cx: &mut Context<'_>| pin!(tokio::task::consume_budget()).poll(cx).is_ready();
    // The budget is fresh after a yield, so one round measures it and the next leaves `ready`.
    tokio::task::yield_now().await;
    let budget = poll_fn(|cx| Poll::Ready((0..10_000).take_while(|_| spend(cx)).count())).await;
    assert!(budget < 10_000, "this task has no budget");
    tokio::task::yield_now().await;
    poll_fn(|cx| {
        for _ in ready..budget {
            assert!(spend(cx), "the budget was not fresh");
        }
        Poll::Ready(Pin::new(&mut *f).poll(cx))
    })
    .await
}

/// Polls a commit up to `polls` times and drops it there, at once or, with `answered`, after its
/// answer had time to arrive unread. False when the commit returned to its caller first. Each poll
/// after the first reads one answer, so the settle's end and the COMMIT's fall in different polls.
async fn commit_dropped(s: &mut Session, polls: usize, answered: bool) -> bool {
    let mut commit = pin!(s.commit());
    for n in 1..=polls {
        let now = polled_with(&mut commit, usize::from(n > 1)).await;
        if now.is_ready() {
            return false;
        }
        if n < polls || answered {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    true
}

/// What happens between the dropped commit and the settle that tells its refusal.
#[derive(Debug, Clone, Copy)]
enum Then {
    Settle,
    Begin,
    Commit,
    Rollback,
    Close,
}

/// Drops the commit of a session from `open`, whose commit is always refused, at every poll before
/// it answers. `K` keeps the database alive.
async fn a_refusal_is_told_once<K, F>(open: impl Fn() -> F, refused: impl Fn(&ExecuteError) -> bool)
where
    F: Future<Output = (K, Session)>,
{
    for then in [
        Then::Settle,
        Then::Begin,
        Then::Commit,
        Then::Rollback,
        Then::Close,
    ] {
        for answered in [false, true] {
            let mut told = 0;
            let mut polls = 1;
            // The early polls only settle, so nothing is refused there. A commit that answers its
            // caller on poll n had sent COMMIT by poll n - 1, however many the engine needs.
            for _ in 0..40 {
                let label = format!("{then:?}, answered {answered}, {polls} polls");
                let (_keep, mut s) = open().await;
                if !commit_dropped(&mut s, polls, answered).await {
                    settled(&mut s)
                        .await
                        .unwrap_or_else(|e| panic!("{label}: told twice: {e}"));
                    if told > 0 {
                        break;
                    }
                    // A slower worker had not come that far when the poll before was the last.
                    polls = (polls - 1).max(1);
                    continue;
                }
                polls += 1;
                match then {
                    Then::Settle | Then::Close => {}
                    // Each may be refused for the state it finds; only the kept error matters.
                    Then::Begin => drop(s.begin().await),
                    Then::Rollback => drop(s.rollback().await),
                    // Sent again it is refused again, which its own caller reads.
                    Then::Commit => drop(s.commit().await),
                }
                if matches!(then, Then::Close) {
                    let r = closed(s).await;
                    told += usize::from(r.is_err());
                    assert!(r.as_ref().err().is_none_or(&refused), "{label}: {r:?}");
                    continue;
                }
                let r = settled(&mut s).await;
                told += usize::from(r.is_err());
                assert!(r.as_ref().err().is_none_or(&refused), "{label}: {r:?}");
                settled(&mut s)
                    .await
                    .unwrap_or_else(|e| panic!("{label}: told twice: {e}"));
                closed(s)
                    .await
                    .unwrap_or_else(|e| panic!("{label}: told at the close: {e}"));
            }
            assert!(
                told > 0,
                "{then:?}, answered {answered}: the refusal was never told"
            );
        }
    }
}

/// `t` refers to `p`, which holds only 1; the reference is checked at COMMIT.
const DEFERRED: &str = "CREATE TABLE p(a INTEGER PRIMARY KEY); INSERT INTO p VALUES (1); \
    CREATE TABLE t(a INTEGER REFERENCES p DEFERRABLE INITIALLY DEFERRED)";

/// A SQLite session in a transaction that inserted `value` into `t`; only 1 has a parent.
async fn sqlite_with(value: u8) -> (crate::support::Fixture, Session) {
    let fx = sqlite_fixture(DEFERRED, "");
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, "PRAGMA foreign_keys = ON").await;
    s.begin().await.unwrap();
    exec(&mut s, &format!("INSERT INTO t VALUES ({value})")).await;
    (fx, s)
}

fn deferred_key(e: &ExecuteError) -> bool {
    matches!(e, ExecuteError::Database { code, .. } if code == "787")
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_tells_a_dropped_commits_refusal_once() {
    bounded(a_refusal_is_told_once(|| sqlite_with(9), deferred_key)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_keeps_the_transaction_a_dropped_commit_could_not_end() {
    bounded(async {
        let (fx, mut s) = sqlite_with(9).await;
        for polls in 1..=4 {
            if commit_dropped(&mut s, polls, true).await && settled(&mut s).await.is_err() {
                assert_eq!(s.transaction_state(), TxnState::Open);
                s.rollback().await.unwrap();
                closed(s).await.unwrap();
                assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
                return;
            }
        }
        panic!("the refusal was never told");
    })
    .await;
}

/// A reader blocks the COMMIT until the busy wait of 5 s ends, so the refusal comes long after the
/// call was dropped.
#[tokio::test(flavor = "multi_thread")]
async fn sqlite_tells_a_dropped_busy_commit_once_and_can_retry_it() {
    let busy = |e: &ExecuteError| matches!(e, ExecuteError::Database { code, .. } if code == "5");
    bounded(async {
        for retry in [true, false] {
            let (fx, mut s) = sqlite_with(1).await;
            let reader = rusqlite::Connection::open(fx.db_path()).unwrap();
            reader
                .execute_batch("BEGIN; SELECT count(*) FROM t")
                .unwrap();
            let mut told = None;
            for polls in 1..=4 {
                assert!(commit_dropped(&mut s, polls, false).await, "not blocked");
                if let Err(e) = settled(&mut s).await {
                    told = Some(e);
                    break;
                }
            }
            assert!(told.as_ref().is_some_and(busy), "{told:?}");
            settled(&mut s).await.unwrap();
            assert_eq!(s.transaction_state(), TxnState::Open);
            reader.execute_batch("ROLLBACK").unwrap();
            if retry {
                s.commit().await.unwrap();
            } else {
                s.rollback().await.unwrap();
            }
            closed(s).await.unwrap();
            assert_eq!(fx.count("SELECT count(*) FROM t"), i64::from(retry));
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_says_nothing_of_a_dropped_commit_that_saved_its_row() {
    bounded(async {
        let mut saved = 0;
        for polls in 1..=4 {
            let (fx, mut s) = sqlite_with(1).await;
            commit_dropped(&mut s, polls, false).await;
            settled(&mut s).await.unwrap();
            closed(s).await.unwrap();
            saved += fx.count("SELECT count(*) FROM t");
        }
        assert!(saved > 0, "no commit was ever sent");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn sqlite_tells_a_dropped_writes_error_and_the_refused_commit_as_one() {
    bounded(async {
        for polls in 1..=4 {
            let (_fx, mut s) = sqlite_with(9).await;
            {
                let mut script = s.script("INSERT INTO p VALUES (1)");
                let pending = script.next().await.unwrap().unwrap();
                let mut execute = pin!(pending.execute(Limits::default()));
                let cut = polled_with(&mut execute, 0).await.is_pending();
                assert!(cut, "the write answered on its first poll");
            }
            if !commit_dropped(&mut s, polls, true).await {
                continue;
            }
            let r = settled(&mut s).await;
            settled(&mut s).await.unwrap();
            let text = r.unwrap_err().to_string();
            if text.contains("FOREIGN KEY") {
                assert!(
                    text.starts_with("an earlier statement failed: UNIQUE"),
                    "{text}"
                );
                return;
            }
            assert!(text.contains("UNIQUE"), "{text}");
        }
        panic!("the refusal was never told");
    })
    .await;
}

#[cfg(feature = "duckdb")]
mod duckdb {
    use super::*;
    use crate::support::{DuckFixture, duckdb_fixture, text};

    /// A DuckDB session whose open insert has the key another session committed meanwhile.
    async fn conflicted() -> ((DuckFixture, Session), Session) {
        let fx = duckdb_fixture("CREATE TABLE w(id INTEGER PRIMARY KEY)", "");
        let mut a = fx.session(SessionOptions::default()).await;
        let mut b = fx.session(SessionOptions::default()).await;
        for s in [&mut a, &mut b] {
            s.begin().await.unwrap();
            exec(s, "INSERT INTO w VALUES (1)").await;
        }
        a.commit().await.unwrap();
        ((fx, a), b)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duckdb_tells_a_dropped_commits_refusal_once() {
        let refused = |e: &ExecuteError| matches!(e, ExecuteError::Database { message, .. } if message.contains("onstraint"));
        bounded(a_refusal_is_told_once(conflicted, refused)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn duckdb_says_nothing_of_a_dropped_commit_that_saved_its_row() {
        bounded(async {
            let mut saved = 0;
            for polls in 1..=4 {
                let fx = duckdb_fixture("CREATE TABLE w(id INTEGER PRIMARY KEY)", "");
                let mut s = fx.session(SessionOptions::default()).await;
                s.begin().await.unwrap();
                exec(&mut s, "INSERT INTO w VALUES (1)").await;
                commit_dropped(&mut s, polls, false).await;
                settled(&mut s).await.unwrap();
                closed(s).await.unwrap();
                saved += usize::from(fx.scalar("SELECT count(*) FROM w").await == text("1"));
            }
            assert!(saved > 0, "no commit was ever sent");
        })
        .await;
    }
}

/// Each server is its own, since the global read lock that blocks a COMMIT stops all its writes.
mod mysql {
    use super::*;
    use crate::support::{MyFixture, my_fixture, my_thread_id};
    use dbento_testkit::{MyFlavor, MyProxy, my_throwaway};
    use mysql_async::prelude::Queryable;

    const COMMITTING: &str = "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                              WHERE INFO = 'COMMIT' AND ID = ";

    async fn within<F: Future>(f: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(240), f)
            .await
            .expect("the test hung")
    }

    async fn server(flavor: MyFlavor) -> MyFixture {
        let fx = my_fixture(my_throwaway(flavor).await, "");
        fx.exec("CREATE TABLE t (id INT PRIMARY KEY) ENGINE=InnoDB")
            .await;
        fx
    }

    /// A session with row `id` in its open transaction, whose COMMIT waits at most `limit` s.
    async fn writer(fx: &MyFixture, id: u32, limit: u32) -> (Session, String) {
        let mut s = fx.session(SessionOptions::default()).await;
        let thread = my_thread_id(&mut s).await;
        exec(&mut s, &format!("SET SESSION lock_wait_timeout = {limit}")).await;
        s.begin().await.unwrap();
        exec(&mut s, &format!("INSERT INTO t VALUES ({id})")).await;
        (s, thread)
    }

    /// Drops the COMMIT of session `thread` once the server waits in it, after `wait` more.
    async fn drop_blocked(fx: &MyFixture, s: &mut Session, thread: &str, wait: Duration) {
        let mut commit = pin!(s.commit());
        let mut waiting = false;
        for _ in 0..50 {
            let now = poll_fn(|cx| Poll::Ready(commit.as_mut().poll(cx))).await;
            assert!(now.is_pending(), "the COMMIT was not blocked: {now:?}");
            let count = fx.db.scalar(&format!("{COMMITTING}{thread}")).await;
            waiting = count.as_deref() == Some("1");
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(waiting, "the COMMIT never reached the server");
        tokio::time::sleep(wait).await;
    }

    fn timed_out(e: &ExecuteError) -> bool {
        matches!(e, ExecuteError::Database { code, .. } if code == "1205")
    }

    fn interrupted(e: &ExecuteError) -> bool {
        matches!(
            e,
            ExecuteError::AnswerLost {
                session_open: true,
                ..
            }
        ) && e.write_unconfirmed()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mysql_tells_a_dropped_commits_refusal_once() {
        within(async {
            for flavor in [MyFlavor::Mysql, MyFlavor::Mariadb] {
                let fx = server(flavor).await;
                let mut admin = fx.db.admin().await;
                let (before, after) = (Duration::ZERO, Duration::from_millis(2500));
                let mut id = 0;
                for (then, wait, kill) in [
                    (Then::Settle, before, false),
                    (Then::Settle, after, false),
                    (Then::Close, before, false),
                    (Then::Close, after, false),
                    (Then::Begin, before, false),
                    (Then::Commit, before, false),
                    (Then::Rollback, before, false),
                    (Then::Settle, before, true),
                    (Then::Close, before, true),
                    (Then::Begin, before, true),
                ] {
                    id += 1;
                    let label = format!("{flavor:?} {then:?} {wait:?} killed: {kill}");
                    let (mut s, thread) = writer(&fx, id, if kill { 60 } else { 2 }).await;
                    admin
                        .query_drop("FLUSH TABLES WITH READ LOCK")
                        .await
                        .unwrap();
                    drop_blocked(&fx, &mut s, &thread, wait).await;
                    if kill {
                        admin
                            .query_drop(format!("KILL QUERY {thread}"))
                            .await
                            .unwrap();
                    }
                    match then {
                        Then::Settle | Then::Close => {}
                        Then::Begin => s.begin().await.unwrap(),
                        // The refusal ended the transaction, so there is none left to end.
                        Then::Commit => assert!(s.commit().await.is_err(), "{label}"),
                        Then::Rollback => assert!(s.rollback().await.is_err(), "{label}"),
                    }
                    let refused = if kill { interrupted } else { timed_out };
                    if matches!(then, Then::Close) {
                        let r = closed(s).await;
                        assert!(r.as_ref().is_err_and(refused), "{label}: {r:?}");
                    } else {
                        let r = settled(&mut s).await;
                        assert!(r.as_ref().is_err_and(refused), "{label}: {r:?}");
                        let r = settled(&mut s).await;
                        assert!(r.is_ok(), "{label}: told twice: {r:?}");
                        closed(s).await.unwrap();
                    }
                    admin.query_drop("UNLOCK TABLES").await.unwrap();
                }
                assert_eq!(
                    fx.db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
                    Some("0")
                );
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mysql_saves_what_a_dropped_commit_sent_and_says_nothing() {
        within(async {
            for flavor in [MyFlavor::Mysql, MyFlavor::Mariadb] {
                let fx = server(flavor).await;
                let mut admin = fx.db.admin().await;
                let (mut s, thread) = writer(&fx, 1, 60).await;
                admin
                    .query_drop("FLUSH TABLES WITH READ LOCK")
                    .await
                    .unwrap();
                drop_blocked(&fx, &mut s, &thread, Duration::ZERO).await;
                // Time for a KILL that must not come.
                tokio::time::sleep(Duration::from_millis(500)).await;
                admin.query_drop("UNLOCK TABLES").await.unwrap();
                settled(&mut s).await.unwrap();
                closed(s).await.unwrap();
                let rows = fx.db.scalar("SELECT COUNT(*) FROM t").await;
                assert_eq!(rows.as_deref(), Some("1"), "{flavor:?}");
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn mysql_never_calls_a_commit_past_the_drain_limit_rolled_back() {
        within(async {
            for flavor in [MyFlavor::Mysql, MyFlavor::Mariadb] {
                let fx = server(flavor).await;
                let mut admin = fx.db.admin().await;
                let (mut s, thread) = writer(&fx, 1, 120).await;
                admin
                    .query_drop("FLUSH TABLES WITH READ LOCK")
                    .await
                    .unwrap();
                drop_blocked(&fx, &mut s, &thread, Duration::ZERO).await;
                // The drain limit is 10 s, so the usual 15 s of `settled` could be too short.
                let r = tokio::time::timeout(Duration::from_secs(40), s.settle())
                    .await
                    .unwrap();
                assert!(
                    matches!(r, Err(ExecuteError::WriteUnconfirmed)),
                    "{flavor:?}: {r:?}"
                );
                let r = settled(&mut s).await;
                assert!(
                    matches!(r, Err(ExecuteError::SessionClosed)),
                    "{flavor:?}: {r:?}"
                );
                admin.query_drop("UNLOCK TABLES").await.unwrap();
            }
        })
        .await;
    }

    /// An unread error of the statement before the COMMIT, then the COMMIT's answer is lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn mysql_tells_an_earlier_error_and_a_lost_commit() {
        within(async {
            for flavor in [MyFlavor::Mysql, MyFlavor::Mariadb] {
                let fx = server(flavor).await;
                let proxy = MyProxy::start(&fx.db).await;
                let fx = fx.through(proxy.port());
                let mut admin = fx.db.admin().await;
                let (mut s, thread) = writer(&fx, 1, 60).await;
                {
                    let mut script = s.script("DELIMITER $$\nSELECT 1; garbage$$");
                    let pending = script.next().await.unwrap().unwrap();
                    drop(pending.execute(Limits::default()).await.unwrap());
                }
                admin
                    .query_drop("FLUSH TABLES WITH READ LOCK")
                    .await
                    .unwrap();
                drop_blocked(&fx, &mut s, &thread, Duration::ZERO).await;
                proxy.cut();
                let told = [settled(&mut s).await, closed(s).await];
                admin.query_drop("UNLOCK TABLES").await.unwrap();
                let errors: Vec<_> = told.iter().filter_map(|r| r.as_ref().err()).collect();
                let doubts = errors.iter().filter(|e| e.write_unconfirmed()).count();
                assert_eq!(doubts, 1, "{flavor:?}: {errors:?}");
                let named = errors
                    .iter()
                    .filter(|e| e.to_string().contains("garbage"))
                    .count();
                assert_eq!(named, 1, "{flavor:?}: {errors:?}");
            }
        })
        .await;
    }
}

/// `SET NOEXEC ON` leaves the probe before COMMIT without an answer, so COMMIT is refused.
#[tokio::test(flavor = "multi_thread")]
async fn sql_server_tells_a_dropped_commits_refusal_once() {
    dbento_testkit::skip_without_mssql!();
    let open = || async {
        let fx = crate::support::ms_off().await;
        let mut s = fx.session(SessionOptions::default()).await;
        exec(&mut s, "CREATE TABLE dbo.t (id int PRIMARY KEY)").await;
        s.begin().await.unwrap();
        exec(&mut s, "INSERT dbo.t VALUES (1)").await;
        exec(&mut s, "SET NOEXEC ON").await;
        (fx, s)
    };
    let refused =
        |e: &ExecuteError| matches!(e, ExecuteError::Database { code, .. } if code == "probe");
    tokio::time::timeout(
        Duration::from_secs(300),
        a_refusal_is_told_once(open, refused),
    )
    .await
    .expect("the test hung");
}
