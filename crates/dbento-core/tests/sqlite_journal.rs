//! What a stopped SQLite write says of its changes: with the rollback journal off nothing can undo
//! them, with any other journal SQLite does.
use std::time::Duration;

use crate::support::{Fixture, run, sqlite_fixture, text};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions};

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b INTEGER);
    INSERT INTO t WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 20001)
    SELECT x, 0 FROM r";
/// Changes 20,000 rows, then never ends on the last one.
const STUCK: &str = "SET b = CASE WHEN a <= 20000 THEN 1 ELSE (WITH RECURSIVE r(x) AS \
    (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r WHERE x < t.a) END";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    Cancel,
    Timeout,
    /// Given up, then cut at the drain cap.
    Cap,
}

async fn bounded<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .expect("it ends in time")
}

async fn all(s: &mut Session, sql: &str) {
    for r in bounded(run(s, sql, Limits::default())).await {
        r.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// A session whose small cache sends changed pages to the file before the statement ends.
async fn session(fx: &Fixture, stop: Stop, setup: &str) -> Session {
    let mut o = SessionOptions::default();
    match stop {
        Stop::Cancel => {}
        Stop::Timeout => o.statement_timeout = Some(Duration::from_millis(500)),
        Stop::Cap => o.bounds.drain = Some(Duration::from_millis(500)),
    }
    let mut s = fx.session(o).await;
    all(&mut s, "PRAGMA cache_size = 10").await;
    all(&mut s, setup).await;
    s
}

/// The error that stopping `sql` gives.
async fn stopped(s: &mut Session, stop: Stop, sql: &str) -> ExecuteError {
    if stop == Stop::Cap {
        let mut script = s.script(sql);
        let pending = script.next().await.unwrap().unwrap();
        let wait = Duration::from_millis(100);
        let gave_up = tokio::time::timeout(wait, pending.execute(Limits::default())).await;
        assert!(gave_up.is_err(), "it never ends");
        drop(script);
        return bounded(s.settle()).await.unwrap_err();
    }
    let handle = s.cancel_handle();
    let cancels = async {
        if stop == Stop::Cancel {
            tokio::time::sleep(Duration::from_millis(500)).await;
            handle.cancel();
        }
    };
    let (mut ran, ()) =
        bounded(async { tokio::join!(run(s, sql, Limits::default()), cancels) }).await;
    ran.pop().unwrap().err().expect("it was stopped")
}

fn assert_doubts(e: &ExecuteError, stop: Stop, what: &str) {
    let said = e.to_string();
    assert!(e.write_unconfirmed(), "{what}: {e:?}");
    assert!(!e.closes_session(), "{what}: {e:?}");
    let how = match stop {
        Stop::Cancel => "was cancelled",
        Stop::Timeout => "timed out",
        Stop::Cap => unreachable!("the cap closes the session"),
    };
    for part in [how, "rollback journal off", "may have been saved", "check"] {
        assert!(said.contains(part), "{what}: {said}");
    }
    assert!(!said.contains("nothing"), "{what}: {said}");
}

#[tokio::test]
async fn a_write_stopped_with_the_journal_off_says_that_part_may_have_been_saved() {
    for stop in [Stop::Cancel, Stop::Timeout] {
        for block in [false, true] {
            let what = format!("{stop:?}, in a transaction {block}");
            let fx = sqlite_fixture(SETUP, "");
            let mut s = session(&fx, stop, "PRAGMA journal_mode = OFF").await;
            if block {
                all(&mut s, "BEGIN").await;
            }
            let e = stopped(&mut s, stop, &format!("UPDATE t {STUCK}")).await;
            assert_doubts(&e, stop, &what);
            let after = bounded(run(&mut s, "SELECT 1", Limits::default()))
                .await
                .remove(0);
            assert_eq!(after.unwrap().rows, vec![vec![text("1")]], "{what}");
            bounded(s.settle()).await.expect("it is told once");
            drop(bounded(s.close()).await);
            let kept = fx.count("SELECT count(*) FROM t WHERE b = 1");
            assert!(kept > 0, "{what}: the doubt is real");
        }
    }
}

#[tokio::test]
async fn an_attached_database_with_the_journal_off_leaves_the_same_doubt() {
    for stop in [Stop::Cancel, Stop::Timeout] {
        let fx = sqlite_fixture(SETUP, "");
        let other = fx.db_path().with_file_name("other.db");
        let c = rusqlite::Connection::open(&other).unwrap();
        c.execute_batch(SETUP).unwrap();
        let attach = format!(
            "ATTACH '{}' AS \"o \"\"x\"; PRAGMA \"o \"\"x\".journal_mode = OFF",
            other.display()
        );
        let mut s = session(&fx, stop, &attach).await;
        let e = stopped(&mut s, stop, &format!("UPDATE \"o \"\"x\".t {STUCK}")).await;
        assert_doubts(&e, stop, "attached");
    }
}

#[tokio::test]
async fn a_write_stopped_under_any_other_journal_is_undone_as_before() {
    for mode in ["WAL", "DELETE", "MEMORY"] {
        for stop in [Stop::Cancel, Stop::Timeout, Stop::Cap] {
            let what = format!("{mode} {stop:?}");
            let fx = sqlite_fixture(SETUP, "");
            let mut s = session(&fx, stop, &format!("PRAGMA journal_mode = {mode}")).await;
            let e = stopped(&mut s, stop, &format!("UPDATE t {STUCK}")).await;
            let same = match stop {
                Stop::Cancel => matches!(e, ExecuteError::Cancelled),
                Stop::Timeout => matches!(e, ExecuteError::Timeout),
                Stop::Cap => matches!(e, ExecuteError::StoppedAtDrainCap),
            };
            assert!(same, "{what}: {e:?}");
            drop(bounded(s.close()).await);
            let kept = fx.count("SELECT count(*) FROM t WHERE b = 1");
            assert_eq!(kept, 0, "{what}");
        }
    }
}

/// The cap's own text says that the writes were rolled back.
#[tokio::test]
async fn a_write_cut_at_the_drain_cap_with_the_journal_off_closes_the_session_in_doubt() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = session(&fx, Stop::Cap, "PRAGMA journal_mode = OFF").await;
    let e = stopped(&mut s, Stop::Cap, &format!("UPDATE t {STUCK}")).await;
    assert!(matches!(e, ExecuteError::WriteUnconfirmed), "{e:?}");
    let next = bounded(run(&mut s, "SELECT 1", Limits::default()))
        .await
        .remove(0)
        .err();
    assert!(
        matches!(next, Some(ExecuteError::SessionClosed)),
        "{next:?}"
    );
}

#[tokio::test]
async fn a_read_stopped_with_the_journal_off_leaves_no_doubt() {
    let fx = sqlite_fixture(SETUP, "");
    let mut s = session(&fx, Stop::Timeout, "PRAGMA journal_mode = OFF").await;
    let endless = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
                   SELECT count(*) FROM r";
    let e = stopped(&mut s, Stop::Timeout, endless).await;
    assert!(matches!(e, ExecuteError::Timeout), "{e:?}");
}
