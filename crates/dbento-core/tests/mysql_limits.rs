//! Row and byte cuts on MySQL: Drain keeps the session, Close kills, Park waits for extend.
use std::time::{Duration, Instant};

use crate::support::{Cell, MyFixture, my_fixtures, run, text};
use dbento_core::{
    CellRef, ExecuteError, ExtendError, Limits, OnTruncate, ResultStream, Session, SessionOptions,
    TruncatedBy,
};
use dbento_testkit::NUMS_SQL;
use mysql_async::prelude::*;

/// 1,000,000 rows, and 1,000,000,000 rows, which no drain finishes within the cap.
const BIG: &str = "SELECT a.n * 1000 + b.n AS x FROM nums a, nums b";
const HUGE: &str = "SELECT a.n FROM nums a, nums b, nums c";

fn limits(rows: Option<u64>, bytes: Option<u64>, on: OnTruncate) -> Limits {
    let mut l = Limits::default();
    l.max_rows = rows;
    l.max_bytes = bytes;
    l.on_truncate = on;
    l
}

async fn values(stream: &mut ResultStream<'_>) -> Vec<i64> {
    let mut out = Vec::new();
    while let Some(b) = stream.next_batch().await.unwrap() {
        for r in 0..b.len() {
            match b.cell(r, 0) {
                CellRef::Text(t) => out.push(t.parse().unwrap()),
                other @ (CellRef::Null | CellRef::Bytes(_) | _) => {
                    panic!("unexpected cell {other:?}")
                }
            }
        }
    }
    out
}

async fn fixtures() -> Vec<(String, MyFixture)> {
    let fxs = my_fixtures("").await;
    for (_, fx) in &fxs {
        fx.db.admin().await.query_drop(NUMS_SQL).await.unwrap();
    }
    fxs
}

async fn connection_id(s: &mut Session) -> String {
    match &run(s, "SELECT CONNECTION_ID()", Limits::default())
        .await
        .remove(0)
        .unwrap()
        .rows[0][0]
    {
        Cell::Text(t) => t.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{other:?}"),
    }
}

/// True once the server runs nothing on connection `id`, polled for up to 5 s.
async fn stops_running(fx: &MyFixture, id: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    let sql = format!(
        "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = {id} AND INFO IS NOT NULL"
    );
    while Instant::now() < deadline {
        if fx.db.scalar(&sql).await.as_deref() == Some("0") {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn a_drain_cut_keeps_the_session_for_the_next_statement() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let mut script = s.script(BIG);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(10), None, OnTruncate::Drain))
            .await
            .unwrap();
        assert_eq!(values(&mut stream).await.len(), 10, "{label}");
        let o = stream.outcome().cloned().unwrap();
        assert_eq!(
            (o.rows, o.truncated, o.truncated_by),
            (10, true, Some(TruncatedBy::Rows)),
            "{label}"
        );
        assert!(
            matches!(stream.extend(None).await, Err(ExtendError::NotParked)),
            "{label}"
        );
        drop(stream);
        drop(script);
        let started = Instant::now();
        assert_eq!(
            run(&mut s, "SELECT 7", Limits::default())
                .await
                .remove(0)
                .unwrap()
                .rows,
            vec![vec![text("7")]]
        );
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{label}: the drain hit the cap"
        );
    }
}

#[tokio::test]
async fn a_close_cut_kills_the_statement_and_closes_the_session() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = connection_id(&mut s).await;
        let mut script = s.script(HUGE);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(10), None, OnTruncate::Close))
            .await
            .unwrap();
        assert_eq!(values(&mut stream).await.len(), 10, "{label}");
        assert_eq!(
            stream.outcome().unwrap().truncated_by,
            Some(TruncatedBy::Rows),
            "{label}"
        );
        drop(stream);
        drop(script);
        let err = run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .err()
            .unwrap();
        assert!(
            matches!(err, ExecuteError::SessionClosed),
            "{label}: {err:?}"
        );
        assert!(
            stops_running(&fx, &id).await,
            "{label}: the statement kept running"
        );
    }
}

#[tokio::test]
async fn park_then_extend_delivers_the_rest_in_order() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let mut script = s.script("SELECT n FROM nums ORDER BY n");
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(300), None, OnTruncate::Park))
            .await
            .unwrap();
        assert_eq!(
            values(&mut stream).await,
            (0..300).collect::<Vec<i64>>(),
            "{label}"
        );
        assert_eq!(
            stream.outcome().unwrap().truncated_by,
            Some(TruncatedBy::Rows),
            "{label}"
        );
        stream.extend(Some(300)).await.unwrap();
        assert_eq!(
            values(&mut stream).await,
            (300..600).collect::<Vec<i64>>(),
            "{label}"
        );
        stream.extend(None).await.unwrap();
        assert_eq!(
            values(&mut stream).await,
            (600..1000).collect::<Vec<i64>>(),
            "{label}"
        );
        let o = stream.outcome().cloned().unwrap();
        assert_eq!((o.rows, o.truncated), (1000, false), "{label}");
        assert!(
            matches!(stream.extend(None).await, Err(ExtendError::NotParked)),
            "{label}"
        );
        drop(stream);
        drop(script);
        let ran = run(
            &mut s,
            "SELECT @@SESSION.net_write_timeout",
            Limits::default(),
        )
        .await
        .remove(0)
        .unwrap();
        assert_eq!(ran.rows, vec![vec![text("3600")]], "{label}");
        let mut fresh = fx.session(SessionOptions::default()).await;
        let ran = run(
            &mut fresh,
            "SELECT @@SESSION.net_write_timeout",
            Limits::default(),
        )
        .await
        .remove(0)
        .unwrap();
        assert_ne!(
            ran.rows,
            vec![vec![text("3600")]],
            "{label}: only a parking statement raises it"
        );
    }
}

#[tokio::test]
async fn a_byte_cut_drains_even_under_park() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let mut script = s.script(BIG);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(None, Some(64), OnTruncate::Park))
            .await
            .unwrap();
        values(&mut stream).await;
        assert_eq!(
            stream.outcome().unwrap().truncated_by,
            Some(TruncatedBy::Bytes),
            "{label}"
        );
        assert!(
            matches!(stream.extend(None).await, Err(ExtendError::NotParked)),
            "{label}"
        );
        drop(stream);
        drop(script);
        assert_eq!(
            run(&mut s, "SELECT 7", Limits::default())
                .await
                .remove(0)
                .unwrap()
                .rows,
            vec![vec![text("7")]]
        );
    }
}

#[tokio::test]
async fn close_after_a_cut_result_drains_it_under_the_cap() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let mut script = s.script(BIG);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(10), None, OnTruncate::Drain))
            .await
            .unwrap();
        assert_eq!(values(&mut stream).await.len(), 10, "{label}");
        drop(stream);
        drop(script);
        let started = Instant::now();
        s.close().await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(10), "{label}");
    }
}

#[tokio::test]
async fn a_cut_call_drains_its_other_result_sets() {
    for (label, fx) in fixtures().await {
        fx.db
            .admin()
            .await
            .query_drop("CREATE PROCEDURE big() BEGIN SELECT n FROM nums; SELECT 2 AS b; END")
            .await
            .unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let ran = run(
            &mut s,
            "CALL big()",
            limits(Some(5), None, OnTruncate::Drain),
        )
        .await
        .remove(0)
        .unwrap();
        assert!(ran.outcome.truncated, "{label}");
        assert_eq!(
            run(&mut s, "SELECT 7", Limits::default())
                .await
                .remove(0)
                .unwrap()
                .rows,
            vec![vec![text("7")]]
        );
    }
}

#[tokio::test]
async fn a_drain_past_the_cap_kills_the_statement_and_closes_the_session() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = connection_id(&mut s).await;
        let mut script = s.script(HUGE);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(1), None, OnTruncate::Drain))
            .await
            .unwrap();
        assert_eq!(values(&mut stream).await.len(), 1, "{label}");
        drop(stream);
        drop(script);
        let started = Instant::now();
        let err = run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .err()
            .unwrap();
        assert!(
            matches!(err, ExecuteError::StoppedAtDrainCap),
            "{label}: {err:?}"
        );
        let took = started.elapsed();
        assert!(
            took >= Duration::from_secs(10) && took < Duration::from_secs(20),
            "{label}: {took:?}"
        );
        let again = run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .err()
            .unwrap();
        assert!(
            matches!(again, ExecuteError::SessionClosed),
            "{label}: {again:?}"
        );
        assert!(
            stops_running(&fx, &id).await,
            "{label}: the statement kept running"
        );
    }
}

#[tokio::test]
async fn a_parked_result_the_server_drops_ends_the_session() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = connection_id(&mut s).await;
        let mut script = s.script(HUGE);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(limits(Some(10), None, OnTruncate::Park))
            .await
            .unwrap();
        assert_eq!(values(&mut stream).await.len(), 10, "{label}");
        fx.db
            .admin()
            .await
            .query_drop(format!("KILL {id}"))
            .await
            .unwrap();
        stream.extend(None).await.unwrap();
        let failed = loop {
            match stream.next_batch().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("{label}: the killed result ended cleanly"),
                Err(e) => break e,
            }
        };
        drop(stream);
        drop(script);
        let after = run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .err()
            .unwrap();
        assert!(
            matches!(after, ExecuteError::SessionClosed),
            "{label}: {failed:?} then {after:?}"
        );
    }
}

// The cap's kill may arrive after the statement already ended; sent to an idle session, it
// must not carry over and interrupt the next statement.
#[tokio::test]
async fn a_kill_query_to_an_idle_session_spares_the_next_statement() {
    for (label, fx) in fixtures().await {
        let mut s = fx.session(SessionOptions::default()).await;
        let id = connection_id(&mut s).await;
        fx.db
            .admin()
            .await
            .query_drop(format!("KILL QUERY {id}"))
            .await
            .unwrap();
        let after = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
        assert_eq!(
            after.map(|r| r.rows).map_err(|e| format!("{e:?}")),
            Ok(vec![vec![text("1")]]),
            "{label}"
        );
    }
}

/// The first result set of the sleeping procedures.
const TWO_ROWS: &str = "SELECT n FROM nums ORDER BY n LIMIT 2";

/// Fails the test, rather than wedging the suite, when a cap path hangs.
async fn within<F: std::future::Future>(label: &str, f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(90), f)
        .await
        .unwrap_or_else(|_| panic!("{label}: hung"))
}

/// Creates `table` and a procedure `name` that runs `sets`, sleeps 14 s, then runs `then`.
async fn sleeping_call(fx: &MyFixture, name: &str, sets: &str, table: &str, then: &str) {
    let mut admin = fx.db.admin().await;
    admin
        .query_drop(format!("CREATE TABLE {table} (id INT) ENGINE=InnoDB"))
        .await
        .unwrap();
    admin
        .query_drop(format!(
            "CREATE PROCEDURE {name}() BEGIN {sets}; DO SLEEP(14); {then}; END"
        ))
        .await
        .unwrap();
}

/// The session's connection still serves a statement.
async fn answers(s: &mut Session, label: &str) {
    let after = run(s, "SELECT 1", Limits::default()).await.remove(0);
    assert_eq!(
        after.map(|r| r.rows).map_err(|e| format!("{e:?}")),
        Ok(vec![vec![text("1")]]),
        "{label}"
    );
}

// The cap's kill only cuts the SLEEP short, and the INSERT after it commits: the settle
// reports what the server reports, success, and keeps the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_outlives_the_cap_kill_answers_ok() {
    for (label, fx) in fixtures().await {
        within(&label, async {
            let then = "INSERT INTO t_outlive VALUES (1)";
            sleeping_call(&fx, "outlive", TWO_ROWS, "t_outlive", then).await;
            let mut s = fx.session(SessionOptions::default()).await;
            let mut script = s.script("CALL outlive()");
            let mut stream = script
                .next()
                .await
                .unwrap()
                .unwrap()
                .execute(limits(Some(1), None, OnTruncate::Drain))
                .await
                .unwrap();
            assert_eq!(values(&mut stream).await.len(), 1, "{label}");
            drop(stream);
            drop(script);
            let started = Instant::now();
            let settled = s.settle().await;
            let took = started.elapsed();
            assert!(settled.is_ok(), "{label}: {settled:?}");
            assert!(
                took >= Duration::from_secs(10) && took < Duration::from_secs(14),
                "{label}: {took:?}"
            );
            assert_eq!(
                fx.db
                    .scalar("SELECT COUNT(*) FROM t_outlive")
                    .await
                    .as_deref(),
                Some("1"),
                "{label}"
            );
            answers(&mut s, &label).await;
        })
        .await;
    }
}

// The same call read to its end: the stream's own drain hits the cap and ends done.
#[tokio::test(flavor = "multi_thread")]
async fn a_streamed_call_that_outlives_the_cap_kill_ends_done() {
    for (label, fx) in fixtures().await {
        within(&label, async {
            // Reading the first set's end waits for the next set's header, so a quick second set
            // puts the sleep in the stream's drain rather than in its last row read.
            let sets = format!("{TWO_ROWS}; SELECT 2 AS b");
            let then = "INSERT INTO t_outstream VALUES (1)";
            sleeping_call(&fx, "outstream", &sets, "t_outstream", then).await;
            let mut s = fx.session(SessionOptions::default()).await;
            let mut script = s.script("CALL outstream()");
            let mut stream = script
                .next()
                .await
                .unwrap()
                .unwrap()
                .execute(Limits::default())
                .await
                .unwrap();
            let started = Instant::now();
            let mut rows = 0;
            let ended = loop {
                match stream.next_batch().await {
                    Ok(Some(b)) => rows += b.len(),
                    Ok(None) => break Ok(()),
                    Err(e) => break Err(e),
                }
            };
            let took = started.elapsed();
            assert!(ended.is_ok(), "{label}: {ended:?}");
            assert_eq!(rows, 2, "{label}");
            assert!(stream.outcome().is_some(), "{label}");
            assert!(
                took >= Duration::from_secs(10) && took < Duration::from_secs(14),
                "{label}: {took:?}"
            );
            drop(stream);
            drop(script);
            assert_eq!(
                fx.db
                    .scalar("SELECT COUNT(*) FROM t_outstream")
                    .await
                    .as_deref(),
                Some("1"),
                "{label}"
            );
            answers(&mut s, &label).await;
        })
        .await;
    }
}

// The kill spends itself on the first SLEEP and the second runs on past the kill's wait, so
// the statement's end is never seen: the session closes, and the CALL, which may have written,
// is reported as unconfirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_that_outlasts_the_kill_wait_closes_the_session() {
    for (label, fx) in fixtures().await {
        within(&label, async {
            sleeping_call(&fx, "outlast", TWO_ROWS, "t_outlast", "DO SLEEP(30)").await;
            let mut s = fx.session(SessionOptions::default()).await;
            let id = connection_id(&mut s).await;
            let mut script = s.script("CALL outlast()");
            let mut stream = script
                .next()
                .await
                .unwrap()
                .unwrap()
                .execute(limits(Some(1), None, OnTruncate::Drain))
                .await
                .unwrap();
            assert_eq!(values(&mut stream).await.len(), 1, "{label}");
            drop(stream);
            drop(script);
            let started = Instant::now();
            let settled = s.settle().await;
            let took = started.elapsed();
            assert!(
                matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
                "{label}: {settled:?}"
            );
            assert!(took < Duration::from_secs(16), "{label}: {took:?}");
            let next = run(&mut s, "SELECT 1", Limits::default())
                .await
                .remove(0)
                .err();
            assert!(
                matches!(next, Some(ExecuteError::SessionClosed)),
                "{label}: {next:?}"
            );
            // The severed connection's procedure may still sleep on the server.
            let _ = fx.db.admin().await.query_drop(format!("KILL {id}")).await;
        })
        .await;
    }
}

/// Who asks first after a cut under Close.
#[derive(Debug, Clone, Copy)]
enum Asks {
    Next,
    Settle,
    Close,
}

/// Runs `sql` cut after one row under Close, which must not wait the statement out, and returns
/// what `asks` hears first; the call after it always hears that the session is closed.
async fn first_answer_after_a_close_cut(
    fx: &MyFixture,
    opts: SessionOptions,
    sql: &str,
    asks: Asks,
    label: &str,
) -> Option<ExecuteError> {
    let mut s = fx.session(opts).await;
    let mut script = s.script(sql);
    let mut stream = script
        .next()
        .await
        .unwrap()
        .unwrap()
        .execute(limits(Some(1), None, OnTruncate::Close))
        .await
        .unwrap();
    let started = Instant::now();
    assert_eq!(values(&mut stream).await.len(), 1, "{label}");
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "{label}: {took:?}");
    assert_eq!(
        stream.outcome().unwrap().truncated_by,
        Some(TruncatedBy::Rows),
        "{label}"
    );
    drop(stream);
    let first = match asks {
        Asks::Next => script.next().await.and_then(Result::err),
        Asks::Settle => {
            drop(script);
            s.settle().await.err()
        }
        Asks::Close => {
            drop(script);
            return s.close().await.err();
        }
    };
    let again = s.settle().await;
    assert!(
        matches!(again, Err(ExecuteError::SessionClosed)),
        "{label}: {again:?}"
    );
    first
}

/// Creates `t_held` and `hold(id)`, which returns two rows, sleeps in its handler, then saves
/// `id`. The kill only cuts the SLEEP short.
async fn holding_call(fx: &MyFixture) {
    let mut admin = fx.db.admin().await;
    for sql in [
        "CREATE TABLE t_held (id INT) ENGINE=InnoDB".to_owned(),
        format!(
            "CREATE PROCEDURE hold(IN saved INT) BEGIN \
             DECLARE EXIT HANDLER FOR SQLSTATE '45000' \
             BEGIN DO SLEEP(10); INSERT INTO t_held VALUES (saved); END; \
             {TWO_ROWS}; SIGNAL SQLSTATE '45000'; END"
        ),
    ] {
        admin.query_drop(sql).await.unwrap();
    }
}

/// True once `t_held` has `id`, polled for up to 20 s.
async fn saves(fx: &MyFixture, id: usize) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    let sql = format!("SELECT COUNT(*) FROM t_held WHERE id = {id}");
    while Instant::now() < deadline {
        if fx.db.scalar(&sql).await.as_deref() == Some("1") {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

// The cut closes at once, but the CALL survives its kill and still commits, so whoever asks
// first is told that the write is unconfirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_cut_under_close_is_unconfirmed_once_and_may_still_commit() {
    for (server, fx) in fixtures().await {
        holding_call(&fx).await;
        for (id, asks) in [Asks::Next, Asks::Settle, Asks::Close]
            .into_iter()
            .enumerate()
        {
            let label = format!("{server} {asks:?}");
            within(&label, async {
                let sql = format!("CALL hold({id})");
                let opts = SessionOptions::default();
                let first = first_answer_after_a_close_cut(&fx, opts, &sql, asks, &label).await;
                assert!(
                    matches!(first, Some(ExecuteError::WriteUnconfirmed)),
                    "{label}: {first:?}"
                );
                assert!(saves(&fx, id).await, "{label}: the CALL never committed");
            })
            .await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_under_close_that_can_save_nothing_answers_session_closed() {
    for (server, fx) in fixtures().await {
        for asks in [Asks::Next, Asks::Settle, Asks::Close] {
            let label = format!("{server} {asks:?}");
            within(&label, async {
                let opts = SessionOptions::default();
                let first = first_answer_after_a_close_cut(&fx, opts, HUGE, asks, &label).await;
                assert!(
                    matches!(first, Some(ExecuteError::SessionClosed)),
                    "{label}: {first:?}"
                );
            })
            .await;
        }
    }
}

// A best-effort session cannot rule out that the CALL saved something, so it says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_call_cut_under_close_is_told_as_the_level_allows() {
    for (server, fx) in fixtures().await {
        holding_call(&fx).await;
        for asks in [Asks::Next, Asks::Settle, Asks::Close] {
            let label = format!("{server} {asks:?}");
            within(&label, async {
                let mut opts = SessionOptions::default();
                opts.force_read_only = true;
                let first =
                    first_answer_after_a_close_cut(&fx, opts, "CALL hold(1)", asks, &label).await;
                assert!(
                    matches!(first, Some(ExecuteError::WriteUnconfirmed)),
                    "{label}: {first:?}"
                );
            })
            .await;
        }
    }
}
