use std::time::Duration;

use crate::support::{MANY, collect, run, sqlite_fixture, text};
use dbento_core::{Limits, Pending, ResultStream, Script, Session, SessionOptions};

/// Yields rows forever, so only a stopped worker lets the session be used again.
const ENDLESS: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT x FROM r";

#[tokio::test]
async fn max_rows_truncates_only_when_more_rows_exist() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1),(2),(3),(4),(5)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let mut limits = Limits::default();
    limits.max_rows = Some(2);
    let ran = run(&mut s, "SELECT a FROM t ORDER BY a", limits)
        .await
        .remove(0)
        .unwrap();
    assert_eq!(ran.rows, vec![vec![text("1")], vec![text("2")]]);
    assert_eq!((ran.outcome.rows, ran.outcome.truncated), (2, true));
    limits.max_rows = Some(5);
    let ran = run(&mut s, "SELECT a FROM t", limits)
        .await
        .remove(0)
        .unwrap();
    assert_eq!((ran.outcome.rows, ran.outcome.truncated), (5, false));
    let ran = run(&mut s, MANY, Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(
        (ran.rows.len(), ran.outcome.rows, ran.outcome.truncated),
        (5000, 5000, false)
    );
}

#[tokio::test]
async fn a_dropped_stream_leaves_the_session_usable_under_drain() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    {
        let mut script = s.script(&format!("{MANY}; SELECT 'after'"));
        let pending = script.next().await.unwrap().unwrap();
        let mut stream = pending.execute(Limits::default()).await.unwrap();
        assert!(stream.next_batch().await.unwrap().is_some());
        drop(stream);
        let next = script.next().await.unwrap().unwrap();
        assert_eq!(
            collect(next, Limits::default()).await.unwrap().rows,
            vec![vec![text("after")]]
        );
    }
    assert_eq!(
        run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .unwrap()
            .rows,
        vec![vec![text("1")]]
    );
}

#[tokio::test]
async fn a_dropped_stream_over_an_endless_query_frees_the_worker() {
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let ran = tokio::time::timeout(Duration::from_secs(10), async {
        {
            let mut script = s.script(ENDLESS);
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(Limits::default()).await.unwrap();
            assert!(stream.next_batch().await.unwrap().is_some());
        }
        run(&mut s, "SELECT 1", Limits::default()).await.remove(0)
    })
    .await
    .expect("the worker kept stepping a dropped stream");
    assert_eq!(ran.unwrap().rows, vec![vec![text("1")]]);
}

/// Its first batch comes from `t` at once; the rest is a recursive scan that yields nothing
/// for minutes, so the worker is mid-step when the stream is dropped.
const SLOW_TAIL: &str = "SELECT v FROM t UNION ALL SELECT x FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 1000000000) SELECT x FROM r) WHERE x < 0";

#[tokio::test]
async fn a_read_dropped_mid_step_lets_go_of_its_lock_and_the_script_goes_on() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(v INTEGER);
         INSERT INTO t WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000) SELECT x FROM r",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let mut script = s.script(&format!("{SLOW_TAIL}; SELECT 'after'"));
    let pending = script.next().await.unwrap().unwrap();
    let mut stream = pending.execute(Limits::default()).await.unwrap();
    assert!(stream.next_batch().await.unwrap().is_some());
    drop(stream);
    // A writer's commit needs every reader's shared lock gone, well before the settle cap.
    let path = fx.db_path();
    let (wrote, took) = tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let c = rusqlite::Connection::open(path).unwrap();
        c.busy_timeout(Duration::from_secs(3)).unwrap();
        let wrote = c.execute_batch("BEGIN IMMEDIATE; UPDATE t SET v = v + 1 WHERE v = 1; COMMIT");
        (wrote, start.elapsed())
    })
    .await
    .unwrap();
    wrote.expect("the dropped read still held its lock");
    assert!(took < Duration::from_secs(3), "the writer waited {took:?}");
    let next = script.next().await.unwrap().unwrap();
    assert_eq!(
        collect(next, Limits::default()).await.unwrap().rows,
        vec![vec![text("after")]]
    );
}

#[tokio::test]
async fn a_dropped_write_still_commits_every_row() {
    let fx = sqlite_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    {
        let mut script = s.script(&format!("INSERT INTO t {MANY} RETURNING a"));
        let pending = script.next().await.unwrap().unwrap();
        let mut stream = pending.execute(Limits::default()).await.unwrap();
        assert!(stream.next_batch().await.unwrap().is_some());
    }
    s.settle().await.unwrap();
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 5000);
}

/// Reads `t`, then counts a recursive scan for minutes before its one row, so the worker is
/// still on the first step, with no stream yet, when its caller gives up.
const SLOW_FIRST_STEP: &str = "SELECT (SELECT count(*) FROM t) + (SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 1000000000) SELECT x FROM r))";

/// Cancels the session's statement when the test ends, so a failing run leaves no busy worker.
struct CancelOnDrop(dbento_core::CancelHandle);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Opens a separate writer on `path` and times one committed update of `t`.
async fn timed_write(path: std::path::PathBuf) -> (rusqlite::Result<()>, Duration) {
    tokio::task::spawn_blocking(move || {
        let start = std::time::Instant::now();
        let c = rusqlite::Connection::open(path).unwrap();
        c.busy_timeout(Duration::from_secs(3)).unwrap();
        let wrote = c.execute_batch("BEGIN IMMEDIATE; UPDATE t SET v = v + 1; COMMIT");
        (wrote, start.elapsed())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_read_abandoned_on_its_first_step_lets_go_of_its_lock() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    let mut script = s.script(SLOW_FIRST_STEP);
    let pending = script.next().await.unwrap().unwrap();
    // The caller gives up while the first step still runs, dropping the execute future.
    let gave_up = tokio::time::timeout(
        Duration::from_millis(300),
        pending.execute(Limits::default()),
    )
    .await;
    assert!(gave_up.is_err(), "the first step finished within 300 ms");
    let (wrote, took) = timed_write(fx.db_path()).await;
    wrote.expect("the abandoned read still held its lock");
    assert!(took < Duration::from_secs(3), "the writer waited {took:?}");
}

#[tokio::test]
async fn a_write_abandoned_on_its_first_step_still_commits() {
    let fx = sqlite_fixture("CREATE TABLE w(n INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    {
        // An aggregate of a second or two before its one inserted row, well under the drain cap.
        let mut script = s.script(
            "INSERT INTO w SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r)",
        );
        let pending = script.next().await.unwrap().unwrap();
        let gave_up = tokio::time::timeout(
            Duration::from_millis(300),
            pending.execute(Limits::default()),
        )
        .await;
        assert!(gave_up.is_err(), "the first step finished within 300 ms");
    }
    s.settle().await.unwrap();
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT n FROM w"), 3_000_000);
}

/// Starts `sql` and gives up on its execute while the first step still runs.
async fn abandon_first_step(s: &mut Session, sql: &str) {
    let mut script = s.script(sql);
    let pending = script.next().await.unwrap().unwrap();
    let gave_up = tokio::time::timeout(
        Duration::from_millis(300),
        pending.execute(Limits::default()),
    )
    .await;
    assert!(gave_up.is_err(), "the first step finished within 300 ms");
}

#[tokio::test]
async fn a_read_abandoned_inside_a_transaction_keeps_the_earlier_write() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    for r in run(&mut s, "BEGIN; INSERT INTO t VALUES (2)", Limits::default()).await {
        r.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        abandon_first_step(&mut s, SLOW_FIRST_STEP).await;
        s.settle().await.unwrap();
    })
    .await
    .expect("the abandoned read kept the worker busy");
    // Stopping the read must not roll back the transaction it ran in.
    assert_eq!(s.transaction_state(), dbento_core::TxnState::Open);
    for r in run(&mut s, "COMMIT", Limits::default()).await {
        r.unwrap();
    }
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test]
async fn the_statement_after_an_abandoned_read_runs_to_its_end() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    // Long enough to pass the progress handler many times, so a stop aimed at the wrong
    // statement would cut it short.
    let ran = tokio::time::timeout(Duration::from_secs(10), async {
        abandon_first_step(&mut s, SLOW_FIRST_STEP).await;
        run(
            &mut s,
            "SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300000) SELECT x FROM r)",
            Limits::default(),
        )
        .await
        .remove(0)
    })
    .await
    .expect("the abandoned read kept the worker busy");
    assert_eq!(ran.unwrap().rows, vec![vec![text("300000")]]);
}

#[tokio::test]
async fn session_types_and_futures_are_send() {
    fn is_send<T: Send>(_: &T) {}
    fn send_type<T: Send>() {}
    send_type::<Session>();
    send_type::<Script<'static>>();
    send_type::<Pending<'static>>();
    send_type::<ResultStream<'static>>();
    let fx = sqlite_fixture("", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let mut script = s.script("SELECT 1");
    let next = script.next();
    is_send(&next);
    let pending = next.await.unwrap().unwrap();
    let exec = pending.execute(Limits::default());
    is_send(&exec);
    let mut stream = exec.await.unwrap();
    let batch = stream.next_batch();
    is_send(&batch);
    assert!(batch.await.unwrap().is_some());
}

/// Inserts one row after counting a recursive scan for minutes, so a drain cap always lands
/// while the write is still on its first step.
const SLOW_WRITE: &str = "INSERT INTO w SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 1000000000) SELECT x FROM r)";

/// A session whose drain cap is short enough for a test to cross on purpose.
async fn capped_session(fx: &crate::support::Fixture) -> Session {
    let mut o = SessionOptions::default();
    o.bounds.drain = Some(Duration::from_millis(200));
    fx.session(o).await
}

#[tokio::test]
async fn a_write_dropped_on_its_first_step_and_cut_at_the_cap_reports_stopped_at_drain_cap() {
    let fx = sqlite_fixture("CREATE TABLE w(n INTEGER)", "");
    let mut s = capped_session(&fx).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    abandon_first_step(&mut s, SLOW_WRITE).await;
    let settled = tokio::time::timeout(Duration::from_secs(10), s.settle())
        .await
        .expect("settle outlived its cap");
    assert!(
        matches!(settled, Err(dbento_core::ExecuteError::StoppedAtDrainCap)),
        "settle gave {settled:?}"
    );
    let next = run(&mut s, "SELECT 1", Limits::default())
        .await
        .remove(0)
        .err();
    assert!(
        matches!(next, Some(dbento_core::ExecuteError::SessionClosed)),
        "the session stayed open: {next:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM w"), 0);
}

#[tokio::test]
async fn a_dropped_write_whose_first_step_fails_reports_it_once() {
    let fx = sqlite_fixture("CREATE TABLE w(n INTEGER NOT NULL)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    // A second or two of counting, then a NULL the column refuses, well under the drain cap.
    abandon_first_step(
        &mut s,
        "INSERT INTO w SELECT CASE WHEN count(*) > 0 THEN NULL END FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r)",
    )
    .await;
    let settled = s.settle().await;
    assert!(
        matches!(settled, Err(dbento_core::ExecuteError::Database { .. })),
        "settle gave {settled:?}"
    );
    s.settle().await.unwrap();
    let ran = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
    assert_eq!(ran.unwrap().rows, vec![vec![text("1")]]);
}

#[tokio::test]
async fn a_dropped_write_inside_begin_cut_at_the_cap_rolls_back_the_transaction() {
    let fx = sqlite_fixture("CREATE TABLE w(n INTEGER)", "");
    let mut s = capped_session(&fx).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    for r in run(
        &mut s,
        "BEGIN; INSERT INTO w VALUES (-1)",
        Limits::default(),
    )
    .await
    {
        r.unwrap();
    }
    abandon_first_step(&mut s, SLOW_WRITE).await;
    let settled = tokio::time::timeout(Duration::from_secs(10), s.settle())
        .await
        .expect("settle outlived its cap");
    assert!(
        matches!(settled, Err(dbento_core::ExecuteError::StoppedAtDrainCap)),
        "settle gave {settled:?}"
    );
    assert_eq!(fx.count("SELECT count(*) FROM w"), 0);
}

#[tokio::test]
async fn a_dropped_write_then_cancelled_reports_cancelled() {
    let fx = sqlite_fixture("CREATE TABLE w(n INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let stop = CancelOnDrop(s.cancel_handle());
    abandon_first_step(&mut s, SLOW_WRITE).await;
    stop.0.cancel();
    let settled = tokio::time::timeout(Duration::from_secs(10), s.settle())
        .await
        .expect("the cancelled write kept the worker busy");
    assert!(
        matches!(settled, Err(dbento_core::ExecuteError::Cancelled)),
        "settle gave {settled:?}"
    );
    let ran = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
    assert_eq!(ran.unwrap().rows, vec![vec![text("1")]]);
}

#[tokio::test]
async fn a_dropped_read_reports_nothing() {
    let fx = sqlite_fixture("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1)", "");
    let mut s = capped_session(&fx).await;
    let _stop = CancelOnDrop(s.cancel_handle());
    abandon_first_step(&mut s, SLOW_FIRST_STEP).await;
    tokio::time::timeout(Duration::from_secs(10), s.settle())
        .await
        .expect("the dropped read kept the worker busy")
        .unwrap();
    let ran = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
    assert_eq!(ran.unwrap().rows, vec![vec![text("1")]]);
}
