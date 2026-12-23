//! A write whose `execute` is dropped before its first answer: what `settle`, `close` and the
//! next statement report on each engine, and what the database holds once the write has ended.
use std::time::{Duration, Instant};

use crate::support::{run, text};
use dbento_core::{ExecuteError, Limits, Session};

/// Starts `sql` and drops its execute while the server is still on it.
async fn abandon(s: &mut Session, sql: &str) {
    let mut script = s.script(sql);
    let pending = script.next().await.unwrap().unwrap();
    let gave_up = tokio::time::timeout(
        Duration::from_millis(300),
        pending.execute(Limits::default()),
    )
    .await;
    if let Ok(answer) = gave_up {
        panic!("the write answered within 300 ms: {:?}", answer.map(|_| ()));
    }
}

/// Settles `s`, failing the test if it never returns.
async fn settled(s: &mut Session) -> Result<(), ExecuteError> {
    tokio::time::timeout(Duration::from_secs(15), s.settle())
        .await
        .expect("settle returns")
}

/// Closes `s`, failing the test if it never returns.
async fn closed(s: Session) -> Result<(), ExecuteError> {
    tokio::time::timeout(Duration::from_secs(15), s.close())
        .await
        .expect("close returns")
}

/// Polls `probe` every 100 ms until it holds, for up to 10 s.
async fn until<F, Fut>(mut probe: F) -> bool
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

mod postgres {
    use super::*;
    use crate::support::pg_fixture;
    use dbento_core::SessionOptions;

    /// A second connection holds an uncommitted `(1, 'holder')`, so the session's insert of
    /// the same key waits on it until the holder ends with `end`.
    async fn dropped_behind_a_holder(end: &str) -> (crate::support::PgFixture, Session) {
        let fx = pg_fixture("").await;
        let holder = fx.db.admin().await;
        holder
            .batch_execute("CREATE TABLE t(k int PRIMARY KEY, v text)")
            .await
            .unwrap();
        holder
            .batch_execute("BEGIN; INSERT INTO t VALUES (1, 'holder')")
            .await
            .unwrap();
        let mut s = fx.session(SessionOptions::default()).await;
        let pid = match first_cell(&mut s, "SELECT pg_backend_pid()::text").await {
            crate::support::Cell::Text(t) => t,
            other @ (crate::support::Cell::Null | crate::support::Cell::Bytes(_)) => {
                panic!("{other:?}")
            }
        };
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        holder.batch_execute(end).await.unwrap();
        let busy = format!(
            "SELECT count(*)::text FROM pg_stat_activity WHERE pid = {pid} AND state = 'active'"
        );
        assert!(
            until(|| async { fx.db.scalar(&busy).await.as_deref() == Some("0") }).await,
            "the session's insert never ended"
        );
        (fx, s)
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
}

mod mysql {
    use super::*;
    use crate::support::{MyFixture, my_fixtures, my_thread_id};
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

    /// The severed connection leaves the write's fate unknown, so every later call says
    /// `SessionClosed`.
    async fn closed_everywhere(label: &str, mut s: Session) {
        let r = settled(&mut s).await;
        assert!(
            matches!(r, Err(ExecuteError::SessionClosed)),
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
    async fn a_dropped_write_that_fails_reports_session_closed_and_leaves_no_row() {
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
    async fn closing_after_a_dropped_write_without_a_settle_reports_session_closed() {
        for (label, fx) in my_fixtures("").await {
            let s = dropped_behind_a_holder(&label, &fx, "ROLLBACK").await;
            let c = closed(s).await;
            assert!(
                matches!(c, Err(ExecuteError::SessionClosed)),
                "{label}: {c:?}"
            );
            assert_eq!(
                fx.db.scalar("SELECT v FROM t").await.as_deref(),
                Some("session"),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn a_dropped_write_that_succeeds_reports_session_closed_and_keeps_its_row() {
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
        assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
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
        assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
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
    async fn closing_after_a_dropped_write_past_the_drain_cap_reports_session_closed() {
        let fx = two_docs(false).await;
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_millis(200));
        let mut s = fx.session(Writer, opts).await;
        abandon(&mut s, &slow_update(2000)).await;
        let c = closed(s).await;
        assert!(matches!(c, Err(ExecuteError::SessionClosed)), "{c:?}");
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
        s.cancel_handle().cancel();
        let started = Instant::now();
        let r = run(&mut s, "db.w.countDocuments({})", Limits::default())
            .await
            .remove(0)
            .map(|_| ());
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

    /// One inserted row holding a count of three million.
    fn slow_insert(table: &str) -> String {
        format!(
            "INSERT INTO {table} SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL \
             SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r)"
        )
    }

    /// A loopback proxy to sqld: requests always pass. Under `HOLD_BODY` the next response
    /// head passes and what follows it waits until the mode is back to `PASS`.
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
}
