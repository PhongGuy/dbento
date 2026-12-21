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
