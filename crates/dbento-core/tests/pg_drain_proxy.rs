//! A settle or close dropped while it drains, where only a proxy can fix the moment: what the
//! next one still reads, and what a cancel in flight may reach.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dbento_core::{
    Engine, ExecuteError, ExplainMode, IntrospectError, Limits, OnTruncate, RelationRef, Script,
    Session, SessionOptions, TxnError, TxnState, explain_request,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy, copy_bidirectional};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::dropped_first_step::{
    abandon, bounded, closed, division_by_zero, dropped_settle, duplicate_key, settled, tells_both,
    until,
};
use crate::pg_failed_commit::{ROLLED_BACK, rolled_back};
use crate::support::pg_proxy::{proxied_fixture, route_through};
use crate::support::{PgFixture, named, pg_fixture, run, values};

/// What the proxy does with the session's server bytes; it always keeps reading them.
#[derive(Clone, Copy)]
enum Flow {
    Open,
    Hold,
    /// Closes the session's connection with what is held.
    Cut,
    /// Passes everything up to and including the next error message, then acts as `Hold`, or
    /// with `end` closes the session's connection. Set it only while the server is silent.
    UpToError {
        end: bool,
    },
    /// `UpToError` for the next CommandComplete.
    UpToComplete {
        end: bool,
    },
    /// Passes everything up to and including the next row, then acts as `Hold`.
    UpToRow,
    /// Passes whole messages up to the next error, already `seen` if there is none to wait for,
    /// and `ready` ReadyForQuery messages past it, then acts as `Hold`.
    PastError {
        seen: bool,
        ready: usize,
    },
    /// Passes what is held in `count` parts, one each `every`, then acts as `Open`.
    Slices {
        every: Duration,
        count: usize,
    },
}

/// A proxy whose first connection is the session's; every later one is a cancel request.
struct Proxy {
    port: u16,
    flow: watch::Sender<Flow>,
    /// Holds the session's server bytes from just before a cancel reaches the server.
    hold_on_cancel: Arc<AtomicBool>,
    cancels: Arc<AtomicUsize>,
}

impl Proxy {
    async fn start(host: String, port: u16) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy {
            port: listener.local_addr().unwrap().port(),
            flow: watch::Sender::new(Flow::Open),
            hold_on_cancel: Arc::default(),
            cancels: Arc::default(),
        };
        let (flow, hold, cancels) = (
            proxy.flow.clone(),
            Arc::clone(&proxy.hold_on_cancel),
            Arc::clone(&proxy.cancels),
        );
        tokio::spawn(async move {
            let mut first = true;
            while let Ok((mut client, _)) = listener.accept().await {
                let session = std::mem::take(&mut first);
                if !session {
                    cancels.fetch_add(1, Ordering::SeqCst);
                    if hold.load(Ordering::SeqCst) {
                        flow.send_replace(Flow::Hold);
                    }
                }
                let mut server = TcpStream::connect((host.as_str(), port)).await.unwrap();
                if session {
                    let (from_client, to_client) = client.into_split();
                    let (from_server, to_server) = server.into_split();
                    tokio::spawn(async move {
                        let (mut from, mut to) = (from_client, to_server);
                        let _ = copy(&mut from, &mut to).await;
                    });
                    tokio::spawn(relay(from_server, to_client, flow.clone()));
                } else {
                    tokio::spawn(async move {
                        let _ = copy_bidirectional(&mut client, &mut server).await;
                    });
                }
            }
        });
        proxy
    }
}

/// Carries the session's server bytes to the client as `flow` says.
async fn relay(mut server: OwnedReadHalf, mut client: OwnedWriteHalf, flow: watch::Sender<Flow>) {
    let mut changes = flow.subscribe();
    let (mut held, mut chunk, mut over) = (Vec::new(), [0; 8192], false);
    loop {
        let slice_every = if let Flow::Slices { every, .. } = *changes.borrow() {
            Some(every)
        } else {
            None
        };
        let mut slice_due = false;
        tokio::select! {
            read = server.read(&mut chunk), if !over => match read {
                Ok(n) if n > 0 => held.extend_from_slice(&chunk[..n]),
                _ => over = true,
            },
            _ = changes.changed() => {}
            () = tokio::time::sleep(slice_every.unwrap_or_default()), if slice_every.is_some() => {
                slice_due = true;
            }
        }
        let now = *changes.borrow_and_update();
        let (pass, end) = match now {
            Flow::Open => (held.len(), over),
            Flow::Hold => (0, false),
            Flow::Cut => (0, true),
            Flow::UpToError { end } => up_to(b'E', end, &held, &flow),
            Flow::UpToComplete { end } => up_to(b'C', end, &held, &flow),
            Flow::UpToRow => up_to(b'D', false, &held, &flow),
            Flow::PastError { seen, ready } => {
                let (pass, next) = past_error(&held, seen, ready);
                flow.send_replace(next);
                (pass, false)
            }
            Flow::Slices { every, count } if slice_due => {
                flow.send_replace(match count {
                    0 | 1 => Flow::Open,
                    _ => Flow::Slices {
                        every,
                        count: count - 1,
                    },
                });
                (held.len() / count.max(1), false)
            }
            Flow::Slices { .. } => (0, false),
        };
        let ready: Vec<u8> = held.drain(..pass).collect();
        if client.write_all(&ready).await.is_err() || end {
            return;
        }
    }
}

/// How much of `held` ends with the first message tagged `wanted`, after which `flow` holds, and
/// whether the connection then closes, as `end` says.
fn up_to(wanted: u8, end: bool, held: &[u8], flow: &watch::Sender<Flow>) -> (usize, bool) {
    let Some(pass) = end_of(wanted, held) else {
        return (0, false);
    };
    flow.send_replace(Flow::Hold);
    (pass, end)
}

/// The tag of the message at `at` in `bytes` and where it ends, once it is there in full.
fn message_at(bytes: &[u8], at: usize) -> Option<(u8, usize)> {
    // A tag byte, then a length that counts itself but not the tag.
    let head = bytes.get(at..at + 5)?;
    let len = u32::from_be_bytes(head[1..].try_into().unwrap());
    let next = at + 1 + usize::try_from(len).unwrap();
    (next <= bytes.len()).then_some((head[0], next))
}

/// Where the first message tagged `wanted` in `bytes`, whole messages from the first byte on, ends.
fn end_of(wanted: u8, bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    loop {
        let (tag, next) = message_at(bytes, at)?;
        if tag == wanted {
            return Some(next);
        }
        at = next;
    }
}

/// How much of `bytes` `Flow::PastError` passes, and the flow that follows it.
fn past_error(bytes: &[u8], mut seen: bool, mut ready: usize) -> (usize, Flow) {
    let mut at = 0;
    while let Some((tag, next)) = message_at(bytes, at) {
        at = next;
        if seen && tag == b'Z' {
            ready -= 1;
        }
        seen |= tag == b'E';
        if seen && ready == 0 {
            return (at, Flow::Hold);
        }
    }
    (at, Flow::PastError { seen, ready })
}

/// A Postgres fixture whose connection `pg` goes through a `Proxy`.
async fn through_a_proxy() -> (PgFixture, Proxy) {
    let mut fx = pg_fixture("").await;
    let proxy = Proxy::start(fx.db.host().to_owned(), fx.db.port()).await;
    route_through(&mut fx, proxy.port);
    (fx, proxy)
}

#[tokio::test]
async fn a_settle_dropped_after_the_caps_cancel_still_reports_the_stop() {
    let (fx, proxy) = through_a_proxy().await;
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_millis(300));
    let mut s = fx.session(opts).await;
    proxy.hold_on_cancel.store(true, Ordering::SeqCst);
    // A volatile function, so the statement may write and is stopped rather than aborted.
    abandon(&mut s, "SELECT pg_sleep(60)").await;
    dropped_settle(&mut s, Duration::from_millis(800)).await;
    proxy.flow.send_replace(Flow::Open);
    let r = settled(&mut s).await;
    assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
    assert_eq!(proxy.cancels.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_settle_dropped_while_a_cancel_is_in_flight_shields_the_next_statement() {
    let fx = proxied_fixture().await;
    let mut s = fx.session(SessionOptions::default()).await;
    let cancel = s.cancel_handle();
    for round in 0..20 {
        run(&mut s, "SELECT 1", Limits::default())
            .await
            .remove(0)
            .unwrap();
        cancel.cancel(); // aimed at a statement that has already finished
        dropped_settle(&mut s, Duration::from_millis(20)).await;
        let next = run(&mut s, "SELECT pg_sleep(0.5)", Limits::default())
            .await
            .remove(0);
        assert!(next.is_ok(), "round {round}: {:?}", next.err());
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_settle_dropped_while_it_cancels_a_dropped_read_leaves_the_session_usable() {
    let fx = proxied_fixture().await;
    let mut opts = SessionOptions::default();
    opts.force_read_only = true;
    let mut s = fx.session(opts).await;
    abandon(&mut s, "SELECT pg_sleep(30)").await;
    dropped_settle(&mut s, Duration::from_millis(20)).await;
    let r = tokio::time::timeout(Duration::from_secs(5), s.settle()).await;
    assert!(matches!(r, Ok(Ok(()))), "{r:?}");
    let next = run(&mut s, "SELECT pg_sleep(0.5)", Limits::default())
        .await
        .remove(0);
    assert!(next.is_ok(), "{:?}", next.err());
    closed(s).await.unwrap();
}

/// A session through a proxy whose dropped insert waits on the holder's open insert of its key.
async fn dropped_insert_behind_a_proxy() -> (PgFixture, Proxy, tokio_postgres::Client, Session) {
    dropped_insert_with(SessionOptions::default()).await
}

/// `dropped_insert_behind_a_proxy` for a session with `opts`.
async fn dropped_insert_with(
    opts: SessionOptions,
) -> (PgFixture, Proxy, tokio_postgres::Client, Session) {
    let (fx, proxy) = through_a_proxy().await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute("CREATE TABLE t(k int PRIMARY KEY, v text)")
        .await
        .unwrap();
    holder
        .batch_execute("BEGIN; INSERT INTO t VALUES (1, 'holder')")
        .await
        .unwrap();
    let mut s = fx.session(opts).await;
    abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
    (fx, proxy, holder, s)
}

/// Looks a schema list up on `s` and cuts the connection while the lookup waits for the dropped
/// insert.
async fn cut_under_a_lookup(proxy: &Proxy, s: &mut Session) {
    let (looked, ()) = tokio::join!(s.schemas(), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        proxy.flow.send_replace(Flow::Cut);
    });
    assert!(looked.is_err(), "the lookup answered through the cut");
}

#[tokio::test]
async fn a_write_lost_under_a_lookup_is_told_by_the_close() {
    bounded(async {
        let (_fx, proxy, _holder, mut s) = dropped_insert_behind_a_proxy().await;
        cut_under_a_lookup(&proxy, &mut s).await;
        let c = closed(s).await;
        assert!(unconfirmed(&c), "{c:?}");
    })
    .await;
}

#[tokio::test]
async fn a_write_lost_under_a_lookup_is_told_once_by_the_settle() {
    bounded(async {
        let (_fx, proxy, _holder, mut s) = dropped_insert_behind_a_proxy().await;
        cut_under_a_lookup(&proxy, &mut s).await;
        let r = settled(&mut s).await;
        assert!(unconfirmed(&r), "{r:?}");
        let again = settled(&mut s).await;
        assert!(
            matches!(again, Err(ExecuteError::SessionClosed)),
            "{again:?}"
        );
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_write_stopped_at_the_cap_under_a_lookup_is_told_once() {
    bounded(async {
        for by_close in [true, false] {
            let (_fx, _proxy, _holder, mut s) = dropped_insert_with(short_drain()).await;
            assert!(s.schemas().await.is_err(), "the lookup outlived the stop");
            if !by_close {
                let r = settled(&mut s).await;
                assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
                let again = settled(&mut s).await;
                assert!(
                    matches!(again, Err(ExecuteError::SessionClosed)),
                    "{again:?}"
                );
            }
            let c = closed(s).await;
            let told = matches!(c, Err(ExecuteError::StoppedAtDrainCap));
            assert!(told == by_close && (told || c.is_ok()), "{by_close}: {c:?}");
        }
    })
    .await;
}

#[tokio::test]
async fn a_dropped_write_that_a_lookup_saw_saved_gives_no_warning() {
    bounded(async {
        for by_close in [true, false] {
            let (fx, proxy, holder, mut s) = dropped_insert_behind_a_proxy().await;
            holder.batch_execute("ROLLBACK").await.unwrap();
            s.schemas().await.unwrap();
            let saved = fx.db.scalar("SELECT v FROM t").await;
            assert_eq!(saved.as_deref(), Some("session"));
            cut(&proxy, &s).await;
            if !by_close {
                let r = settled(&mut s).await;
                assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
            }
            closed(s).await.unwrap();
        }
    })
    .await;
}

/// Whether `r` says that the session closed and warns of nothing.
fn plainly_closed(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::SessionClosed))
}

#[tokio::test]
async fn a_dropped_write_cut_off_right_after_its_end_gives_no_warning() {
    bounded(async {
        for by_close in [true, false] {
            let (_fx, proxy, holder, mut s) = dropped_insert_behind_a_proxy().await;
            proxy.flow.send_replace(Flow::UpToComplete { end: true });
            holder.batch_execute("ROLLBACK").await.unwrap();
            if !by_close {
                let r = settled(&mut s).await;
                assert!(plainly_closed(&r), "{r:?}");
            }
            closed(s).await.unwrap();
        }
    })
    .await;
}

// The execute itself had read that the insert was done. With values that proves nothing.
#[tokio::test]
async fn a_write_dropped_after_its_end_was_read_is_unconfirmed_only_with_values() {
    bounded(async {
        for bound in [false, true] {
            let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
            {
                let v = values(&[(named(":v"), Some("1"))]);
                let mut script = if bound {
                    s.script_with("INSERT INTO t VALUES (:v)", &v).unwrap()
                } else {
                    s.script("INSERT INTO t VALUES (1)")
                };
                let pending = script.next().await.unwrap().unwrap();
                proxy.flow.send_replace(Flow::UpToComplete { end: false });
                let execute = pending.execute(Limits::default());
                let r = tokio::time::timeout(Duration::from_millis(500), execute).await;
                assert!(r.is_err(), "the insert answered through the hold");
            }
            cut(&proxy, &s).await;
            let r = settled(&mut s).await;
            assert!(
                if bound {
                    unconfirmed(&r)
                } else {
                    plainly_closed(&r)
                },
                "bound {bound}: {r:?}"
            );
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn an_error_a_dropped_settle_had_read_is_reported_by_the_next() {
    let (_fx, proxy, holder, mut s) = dropped_insert_behind_a_proxy().await;
    proxy.flow.send_replace(Flow::UpToError { end: false });
    holder.batch_execute("COMMIT").await.unwrap();
    // The error arrives but the end of the result does not, so the settle holds the error.
    dropped_settle(&mut s, Duration::from_millis(500)).await;
    proxy.flow.send_replace(Flow::Open);
    let r = settled(&mut s).await;
    assert!(duplicate_key(&r), "{r:?}");
    settled(&mut s).await.unwrap();
    closed(s).await.unwrap();
}

#[tokio::test]
async fn closing_reports_an_error_a_dropped_settle_had_read_in_a_transaction() {
    let (fx, proxy) = through_a_proxy().await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute("SELECT pg_advisory_lock(42)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    // Void's text is empty, so this divides by zero once it has the lock.
    abandon(
        &mut s,
        "SELECT 1 / length(pg_advisory_xact_lock_shared(42)::text)",
    )
    .await;
    proxy.flow.send_replace(Flow::UpToError { end: false });
    holder
        .batch_execute("SELECT pg_advisory_unlock(42)")
        .await
        .unwrap();
    // The proxy holds again once it has let the error through, so the settle finds it.
    let mut flow = proxy.flow.subscribe();
    tokio::time::timeout(
        Duration::from_secs(10),
        flow.wait_for(|f| matches!(f, Flow::Hold)),
    )
    .await
    .expect("the error never reached the proxy")
    .unwrap();
    dropped_settle(&mut s, Duration::from_millis(500)).await;
    let c = closed(s).await;
    assert!(division_by_zero(&c), "{c:?}");
}

#[tokio::test]
async fn a_rollback_lost_with_the_connection_leaves_the_read_error_for_close() {
    let (fx, proxy) = through_a_proxy().await;
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    run(&mut s, FAILS_ONCE_CUT, one_row())
        .await
        .remove(0)
        .unwrap();
    drop_a_statement(&proxy, &mut s, "ROLLBACK").await;
    proxy.flow.send_replace(Flow::Cut);
    let r = settled(&mut s).await;
    assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
    let c = closed(s).await;
    assert!(division_by_zero(&c), "{c:?}");
}

#[tokio::test]
async fn an_error_read_before_the_connection_is_lost_stays_for_close() {
    let (_fx, proxy, holder, mut s) = dropped_insert_behind_a_proxy().await;
    proxy.flow.send_replace(Flow::UpToError { end: true });
    holder.batch_execute("COMMIT").await.unwrap();
    // The refusal was read, so nothing about the insert is unknown.
    let r = settled(&mut s).await;
    assert!(plainly_closed(&r), "{r:?}");
    let c = closed(s).await;
    assert!(duplicate_key(&c), "{c:?}");
}

#[tokio::test]
async fn a_commit_refused_before_the_connection_is_lost_is_told_once() {
    bounded(async {
        let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        let admin = fx.db.admin().await;
        admin
            .batch_execute("CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
            .await
            .unwrap();
        s.begin().await.unwrap();
        run(&mut s, "INSERT INTO d VALUES (1), (1)", Limits::default())
            .await
            .remove(0)
            .unwrap();
        drop_a_commit(&proxy, &mut s).await;
        proxy.flow.send_replace(Flow::UpToError { end: true });
        let r = settled(&mut s).await;
        assert!(plainly_closed(&r), "{r:?}");
        let c = closed(s).await;
        assert!(duplicate_key(&c), "{c:?}");
    })
    .await;
}

/// A read that fails on its fourth row, long after `one_row` has cut it.
const FAILS_ONCE_CUT: &str = "SELECT repeat('x', 20000), 1 / (4 - g) FROM generate_series(1, 4) g";

fn one_row() -> Limits {
    let mut limits = Limits::default();
    limits.max_rows = Some(1);
    limits
}

/// Drops the execute of `sql` once it is sent, its answer held by the proxy.
async fn drop_a_statement(proxy: &Proxy, s: &mut Session, sql: &str) {
    let mut script = s.script(sql);
    let pending = script.next().await.unwrap().unwrap();
    proxy.flow.send_replace(Flow::Hold);
    let execute = pending.execute(Limits::default());
    let r = tokio::time::timeout(Duration::from_millis(300), execute).await;
    assert!(r.is_err(), "{sql} answered through the hold");
}

#[tokio::test]
async fn a_dropped_commit_of_a_failed_transaction_tells_both_errors_once() {
    bounded(async {
        for by_close in [false, true] {
            let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
            s.begin().await.unwrap();
            run(&mut s, FAILS_ONCE_CUT, one_row())
                .await
                .remove(0)
                .unwrap();
            drop_a_statement(&proxy, &mut s, "COMMIT").await;
            proxy.flow.send_replace(Flow::Open);
            let r = if by_close {
                closed(s).await
            } else {
                let r = settled(&mut s).await;
                settled(&mut s).await.unwrap();
                assert_eq!(s.transaction_state(), TxnState::Idle);
                closed(s).await.unwrap();
                r
            };
            let Err(ExecuteError::Database { code, message, .. }) = &r else {
                panic!("by close {by_close}: {r:?}");
            };
            assert_eq!(code, "25P02");
            assert!(
                message.starts_with("an earlier statement failed: division by zero")
                    && message.ends_with(ROLLED_BACK),
                "{message}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn a_dropped_commit_of_a_transaction_known_to_have_failed_is_an_error_once() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        s.begin().await.unwrap();
        let bad = run(&mut s, "SELECT 1 / 0", Limits::default())
            .await
            .remove(0);
        assert!(bad.is_err());
        drop_a_statement(&proxy, &mut s, "COMMIT").await;
        proxy.flow.send_replace(Flow::Open);
        let r = settled(&mut s).await;
        assert!(rolled_back(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    })
    .await;
}

/// An insert that divides by zero once it has slept, since void's text is empty.
const FAILS: &str = "INSERT INTO t(k) SELECT 1 / length(pg_sleep(1)::text)";

/// `dropped_insert_behind_a_proxy` for a session that still keeps the error of a write dropped
/// before that insert.
async fn a_failed_and_a_waiting_write() -> (PgFixture, Proxy, tokio_postgres::Client, Session) {
    a_failed_and_a_waiting_write_with(SessionOptions::default()).await
}

/// `a_failed_and_a_waiting_write` for a session with `opts`.
async fn a_failed_and_a_waiting_write_with(
    opts: SessionOptions,
) -> (PgFixture, Proxy, tokio_postgres::Client, Session) {
    let (fx, proxy) = through_a_proxy().await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute("CREATE TABLE t(k int PRIMARY KEY, v text)")
        .await
        .unwrap();
    holder
        .batch_execute("BEGIN; INSERT INTO t VALUES (1, 'holder')")
        .await
        .unwrap();
    let mut s = fx.session(opts).await;
    abandon(&mut s, FAILS).await;
    abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
    (fx, proxy, holder, s)
}

#[tokio::test]
async fn closing_after_a_failed_and_a_lost_write_tells_both() {
    bounded(async {
        let (_fx, proxy, _holder, s) = a_failed_and_a_waiting_write().await;
        cut(&proxy, &s).await;
        tells_both("postgres", &closed(s).await, "division by zero");
    })
    .await;
}

// The server confirmed the stop, so both fates are known.
#[tokio::test]
async fn closing_after_a_failed_and_a_stopped_write_tells_both_without_a_doubt() {
    bounded(async {
        // Long enough for the first write to fail on its own.
        let mut opts = SessionOptions::default();
        opts.bounds.drain = Some(Duration::from_secs(2));
        let (_fx, _proxy, _holder, s) = a_failed_and_a_waiting_write_with(opts).await;
        let c = closed(s).await;
        let Err(e @ ExecuteError::SessionEnded { reason }) = &c else {
            panic!("{c:?}");
        };
        let stop = ExecuteError::StoppedAtDrainCap.to_string();
        assert!(
            reason.starts_with("an earlier statement failed: division by zero")
                && reason.ends_with(&stop),
            "{reason}"
        );
        assert!(!e.write_unconfirmed(), "{e}");
    })
    .await;
}

/// A session behind a proxy with a drain cap of 2 s and the procedure `boom`, which commits after a
/// second and then fails, beside a holder whose open insert keeps key 1 of `t`.
async fn with_a_failing_call() -> (PgFixture, Proxy, tokio_postgres::Client, Session) {
    let (fx, proxy) = through_a_proxy().await;
    let holder = fx.db.admin().await;
    holder
        .batch_execute(
            "CREATE TABLE t(k int PRIMARY KEY, v text); \
             CREATE PROCEDURE boom() LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_sleep(1); COMMIT; \
             RAISE EXCEPTION 'boom'; END $$",
        )
        .await
        .unwrap();
    holder
        .batch_execute("BEGIN; INSERT INTO t VALUES (1, 'holder')")
        .await
        .unwrap();
    let s = fx.session(two_second_drain()).await;
    (fx, proxy, holder, s)
}

/// What a close must say of the failed `boom`, after which the session ended.
const CALL_IN_DOUBT: &str = "the session is closed: an earlier statement failed: boom; the write \
     may or may not have committed, so check before running it again (P0001)";

// A write in the user's transaction is rolled back with it, so there only the CALL is in doubt.
#[tokio::test]
async fn closing_after_a_failed_call_and_a_lost_write_keeps_the_calls_doubt() {
    bounded(async {
        for in_block in [false, true] {
            let (_fx, proxy, _holder, mut s) = with_a_failing_call().await;
            abandon(&mut s, "CALL boom()").await;
            if in_block {
                s.begin().await.unwrap();
            }
            abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
            cut(&proxy, &s).await;
            let e = closed(s).await.expect_err("the close tells the failure");
            let last = if in_block {
                ""
            } else {
                "; the database never confirmed the last write, so it may or may not have been \
                 saved; check the data before running it again"
            };
            assert_eq!(e.to_string(), format!("{CALL_IN_DOUBT}{last}"));
            assert!(e.write_unconfirmed() && e.closes_session(), "{e:?}");
        }
    })
    .await;
}

// The execute holds the error while it waits for the end of the CALL's answer.
#[tokio::test]
async fn a_call_dropped_after_it_read_its_error_stays_in_doubt_beside_a_stop() {
    bounded(async {
        let (_fx, proxy, _holder, mut s) = with_a_failing_call().await;
        {
            let mut script = s.script("CALL boom()");
            let pending = script.next().await.unwrap().unwrap();
            proxy.flow.send_replace(Flow::UpToError { end: false });
            let execute = pending.execute(Limits::default());
            let r = tokio::time::timeout(Duration::from_secs(2), execute).await;
            assert!(r.is_err(), "the call answered through the hold");
        }
        assert!(matches!(*proxy.flow.borrow(), Flow::Hold), "no error came");
        proxy.flow.send_replace(Flow::Open);
        abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
        let e = closed(s).await.expect_err("the close tells the failure");
        let stop = ExecuteError::StoppedAtDrainCap;
        assert_eq!(e.to_string(), format!("{CALL_IN_DOUBT}; {stop}"));
        assert!(e.write_unconfirmed(), "{e:?}");
    })
    .await;
}

// The second write's error came before the connection was lost, so nothing is unknown.
#[tokio::test]
async fn closing_after_two_failed_writes_and_a_lost_connection_warns_of_neither() {
    bounded(async {
        let (_fx, proxy, holder, s) = a_failed_and_a_waiting_write().await;
        proxy.flow.send_replace(Flow::UpToError { end: true });
        holder.batch_execute("COMMIT").await.unwrap();
        let c = closed(s).await;
        assert!(division_by_zero(&c), "{c:?}");
    })
    .await;
}

#[tokio::test]
async fn closing_after_a_failed_write_and_a_lost_read_tells_only_the_failure() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        abandon(&mut s, FAILS).await;
        abandon(&mut s, "SELECT pg_sleep(30)").await;
        cut(&proxy, &s).await;
        let c = closed(s).await;
        assert!(division_by_zero(&c), "{c:?}");
    })
    .await;
}

/// A session with a 300 ms drain cap whose dropped statement has sent 400 rows, all held by the
/// proxy, and now sleeps.
async fn dropped_behind_held_rows() -> (PgFixture, Proxy, Session) {
    let (fx, proxy) = through_a_proxy().await;
    fx.db
        .admin()
        .await
        .batch_execute(
            "CREATE FUNCTION slow(g int) RETURNS text LANGUAGE plpgsql VOLATILE AS $$ BEGIN \
             IF g > 400 THEN PERFORM pg_sleep(60); END IF; RETURN repeat('x', 1000); END $$",
        )
        .await
        .unwrap();
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_millis(300));
    let mut s = fx.session(opts).await;
    let mut script = s.script("SELECT slow(g) FROM generate_series(1, 401) g");
    let pending = script.next().await.unwrap().unwrap();
    // Held only from here on, since the prepare needs its answer.
    proxy.flow.send_replace(Flow::Hold);
    let execute = pending.execute(Limits::default());
    let r = tokio::time::timeout(Duration::from_millis(300), execute).await;
    assert!(r.is_err(), "the statement answered through the hold");
    drop(script);
    (fx, proxy, s)
}

/// `SessionOptions` with a 300 ms drain cap.
fn short_drain() -> SessionOptions {
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_millis(300));
    opts
}

// Dropping a finished statement asks the server to free it, and that answer never comes.
#[tokio::test]
async fn closing_on_a_server_that_stopped_answering_returns() {
    bounded(async {
        let (fx, proxy, mut s) = beside_a_table(short_drain()).await;
        {
            let mut script = s.script("INSERT INTO t VALUES (1)");
            let pending = script.next().await.unwrap().unwrap();
            let stream = pending.execute(Limits::default()).await.unwrap();
            proxy.flow.send_replace(Flow::Hold);
            drop(stream);
        }
        closed(s).await.unwrap();
        let saved = fx.db.scalar("SELECT count(*)::text FROM t").await;
        assert_eq!(saved.as_deref(), Some("1"), "the answered insert was lost");
    })
    .await;
}

#[tokio::test]
async fn closing_after_a_dropped_commit_the_server_never_answered_is_an_error() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(short_drain()).await;
        s.begin().await.unwrap();
        run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .unwrap();
        drop_a_commit(&proxy, &mut s).await;
        let c = closed(s).await;
        assert!(unconfirmed(&c), "{c:?}");
    })
    .await;
}

/// Drops the commit of `s` once it is sent, its answer held by the proxy.
async fn drop_a_commit(proxy: &Proxy, s: &mut Session) {
    proxy.flow.send_replace(Flow::Hold);
    let commit = tokio::time::timeout(Duration::from_millis(300), s.commit()).await;
    assert!(commit.is_err(), "the commit answered through the hold");
}

/// Whether `r` warns that the last write may not have been saved.
fn unconfirmed(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::WriteUnconfirmed))
}

/// Cuts the session's connection and waits until the session has noticed.
async fn cut(proxy: &Proxy, s: &Session) {
    proxy.flow.send_replace(Flow::Cut);
    tokio::time::timeout(Duration::from_secs(10), s.closed())
        .await
        .expect("the session notices the cut");
}

#[tokio::test]
async fn a_dropped_commit_lost_with_the_connection_is_unconfirmed_once() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        s.begin().await.unwrap();
        run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .unwrap();
        drop_a_commit(&proxy, &mut s).await;
        cut(&proxy, &s).await;
        let r = settled(&mut s).await;
        assert!(unconfirmed(&r), "{r:?}");
        let again = settled(&mut s).await;
        assert!(
            matches!(again, Err(ExecuteError::SessionClosed)),
            "{again:?}"
        );
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_refused_commit_before_a_lost_connection_gives_no_warning() {
    bounded(async {
        for failed in [true, false] {
            let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
            if failed {
                s.begin().await.unwrap();
                let bad = run(&mut s, "SELECT 1 / 0", Limits::default())
                    .await
                    .remove(0);
                assert!(bad.is_err());
            }
            let refused = s.commit().await;
            assert!(
                matches!(refused, Err(TxnError::Failed | TxnError::NotOpen)),
                "{refused:?}"
            );
            cut(&proxy, &s).await;
            let r = settled(&mut s).await;
            assert!(
                matches!(r, Err(ExecuteError::SessionClosed)),
                "failed {failed}: {r:?}"
            );
        }
    })
    .await;
}

// The rollback is refused only once the commit has answered, so nothing is left to warn of.
#[tokio::test]
async fn a_dropped_commit_that_a_refused_rollback_saw_end_gives_no_warning() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        s.begin().await.unwrap();
        run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0)
            .unwrap();
        drop_a_commit(&proxy, &mut s).await;
        proxy.flow.send_replace(Flow::Open);
        let refused = s.rollback().await;
        assert!(matches!(refused, Err(TxnError::NotOpen)), "{refused:?}");
        cut(&proxy, &s).await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
    })
    .await;
}

// The error arrives but the end of the commit does not, so the dropped commit holds the error.
#[tokio::test]
async fn a_commit_dropped_after_it_read_its_error_reports_it_once() {
    bounded(async {
        let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        let admin = fx.db.admin().await;
        admin
            .batch_execute("CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
            .await
            .unwrap();
        s.begin().await.unwrap();
        run(&mut s, "INSERT INTO d VALUES (1), (1)", Limits::default())
            .await
            .remove(0)
            .unwrap();
        proxy.flow.send_replace(Flow::UpToError { end: false });
        let commit = tokio::time::timeout(Duration::from_millis(500), s.commit()).await;
        assert!(commit.is_err(), "the commit answered through the hold");
        proxy.flow.send_replace(Flow::Open);
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    })
    .await;
}

// Without values the row is saved before the statement's answer is sent. With values it is only
// saved after that, so there the answer proves nothing once the connection is gone.
#[tokio::test]
async fn a_write_cut_off_right_after_its_answer_is_unconfirmed_only_with_values() {
    bounded(async {
        for bound in [false, true] {
            let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
            let v = values(&[(named(":v"), Some("1"))]);
            let mut script = if bound {
                s.script_with("INSERT INTO t VALUES (:v)", &v).unwrap()
            } else {
                s.script("INSERT INTO t VALUES (1)")
            };
            let pending = script.next().await.unwrap().unwrap();
            proxy.flow.send_replace(Flow::UpToComplete { end: true });
            let r = pending.execute(Limits::default()).await.map(|_| ());
            if bound {
                assert!(unconfirmed(&r), "{r:?}");
            } else {
                assert!(r.is_ok(), "{r:?}");
            }
        }
    })
    .await;
}

/// Drops a commit under `flow`, lets a lookup read how it ended and cuts the connection. The
/// commit fails on a deferred unique key if `refused`.
async fn a_dropped_commit_a_lookup_saw_end(refused: bool, flow: Flow) -> Session {
    let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
    let admin = fx.db.admin().await;
    admin
        .batch_execute("CREATE TABLE d(k int UNIQUE DEFERRABLE INITIALLY DEFERRED)")
        .await
        .unwrap();
    s.begin().await.unwrap();
    let sql = if refused {
        "INSERT INTO d VALUES (1), (1)"
    } else {
        "INSERT INTO d VALUES (1)"
    };
    run(&mut s, sql, Limits::default()).await.remove(0).unwrap();
    proxy.flow.send_replace(flow);
    let commit = tokio::time::timeout(Duration::from_millis(500), s.commit()).await;
    assert!(commit.is_err(), "the commit answered through the hold");
    proxy.flow.send_replace(Flow::Open);
    s.schemas().await.unwrap();
    let saved = fx.db.scalar("SELECT count(*)::text FROM d").await;
    let expected = if refused { "0" } else { "1" };
    assert_eq!(
        saved.as_deref(),
        Some(expected),
        "rows after a dropped commit, refused {refused}"
    );
    cut(&proxy, &s).await;
    s
}

#[tokio::test]
async fn a_dropped_commit_that_a_lookup_saw_saved_gives_no_warning() {
    bounded(async {
        let mut s = a_dropped_commit_a_lookup_saw_end(false, Flow::Hold).await;
        let r = settled(&mut s).await;
        assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_dropped_commit_that_a_lookup_saw_refused_is_told_once() {
    bounded(async {
        // Dropped before any answer, and once it had read the error but not the end.
        for flow in [Flow::Hold, Flow::UpToError { end: false }] {
            let mut s = a_dropped_commit_a_lookup_saw_end(true, flow).await;
            let r = settled(&mut s).await;
            assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
            let c = closed(s).await;
            assert!(duplicate_key(&c), "{c:?}");
        }
    })
    .await;
}

/// Waits until the cap's cancel has reached the proxy.
async fn cancel_sent(proxy: &Proxy) {
    let sent = until(|| async { proxy.cancels.load(Ordering::SeqCst) == 1 }).await;
    assert!(sent, "the cap sent no cancel");
}

#[tokio::test]
async fn a_stop_behind_rows_that_still_arrive_is_reported() {
    let (_fx, proxy, mut s) = dropped_behind_held_rows().await;
    let (r, ()) = tokio::join!(settled(&mut s), async {
        cancel_sent(&proxy).await;
        proxy.flow.send_replace(Flow::Slices {
            every: Duration::from_millis(200),
            count: 15,
        });
    });
    assert!(matches!(r, Err(ExecuteError::StoppedAtDrainCap)), "{r:?}");
    assert_eq!(proxy.cancels.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_stop_the_server_never_confirms_is_reported_as_closed() {
    let (_fx, proxy, mut s) = dropped_behind_held_rows().await;
    let ((r, ended), sent) =
        tokio::join!(async { (settled(&mut s).await, Instant::now()) }, async {
            cancel_sent(&proxy).await;
            Instant::now()
        });
    assert!(matches!(r, Err(ExecuteError::SessionClosed)), "{r:?}");
    // The probe that notes the cancel can lag behind it, so the 2 s wait may look shorter.
    let waited = ended - sent;
    assert!(
        waited >= Duration::from_millis(1500) && waited < Duration::from_secs(6),
        "gave up {waited:?} after the cancel"
    );
}

/// Whether `r` is Postgres's undefined column.
fn undefined_column(r: &Result<(), ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::Database { code, .. }) if code == "42703")
}

/// A read that fails to prepare on the table `t`.
const BAD_READ: &str = "SELECT nope FROM t";

/// `drop_a_failed_next` for a script of `sql`.
async fn drop_a_failed_prepare(proxy: &Proxy, s: &mut Session, sql: &str, ready: usize) {
    drop_a_failed_next(proxy, s.script(sql), ready).await;
}

/// Drops `Script::next` once it has read why its statement failed to prepare and waits for what
/// the proxy holds from `ready` ReadyForQuery messages past that error on.
async fn drop_a_failed_next(proxy: &Proxy, mut script: Script<'_>, ready: usize) {
    proxy
        .flow
        .send_replace(Flow::PastError { seen: false, ready });
    let next = tokio::time::timeout(Duration::from_millis(500), script.next()).await;
    assert!(next.is_err(), "the prepare answered through the hold");
    drop(next);
    drop(script);
    assert!(
        matches!(*proxy.flow.borrow(), Flow::Hold),
        "the error never reached the proxy"
    );
    proxy.flow.send_replace(Flow::Open);
}

/// A session through a proxy on a database with an empty table `t`.
async fn beside_a_table(opts: SessionOptions) -> (PgFixture, Proxy, Session) {
    let (fx, proxy) = through_a_proxy().await;
    let admin = fx.db.admin().await;
    admin.batch_execute("CREATE TABLE t(k int)").await.unwrap();
    let s = fx.session(opts).await;
    (fx, proxy, s)
}

/// A session whose open transaction the dropped prepare of `sql` has failed.
async fn failed_by_a_dropped_prepare(sql: &str) -> (PgFixture, Session) {
    let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
    s.begin().await.unwrap();
    drop_a_failed_prepare(&proxy, &mut s, sql, 0).await;
    (fx, s)
}

#[tokio::test]
async fn a_dropped_prepare_that_fails_in_a_transaction_reports_its_error_once() {
    bounded(async {
        let (_fx, mut s) = failed_by_a_dropped_prepare(BAD_READ).await;
        let r = settled(&mut s).await;
        assert!(undefined_column(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        s.rollback().await.unwrap();
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn closing_after_a_dropped_prepare_that_fails_in_a_transaction_reports_its_error() {
    bounded(async {
        let (_fx, s) = failed_by_a_dropped_prepare(BAD_READ).await;
        let c = closed(s).await;
        assert!(undefined_column(&c), "{c:?}");
    })
    .await;
}

/// An INSERT that fails to prepare, so it wrote nothing.
const BAD_WRITE: &str = "INSERT INTO t(nope) VALUES (1)";

#[tokio::test]
async fn a_dropped_write_that_fails_to_prepare_in_a_transaction_reports_its_error_once() {
    bounded(async {
        let (_fx, mut s) = failed_by_a_dropped_prepare(BAD_WRITE).await;
        let r = settled(&mut s).await;
        assert!(undefined_column(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_rollback_discards_the_error_of_a_dropped_prepare() {
    bounded(async {
        for sql in [BAD_READ, BAD_WRITE] {
            let (_fx, mut s) = failed_by_a_dropped_prepare(sql).await;
            s.rollback().await.unwrap();
            let r = settled(&mut s).await;
            assert!(r.is_ok(), "{sql}: {r:?}");
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_dropped_bound_prepare_reports_its_position_in_the_users_text() {
    bounded(async {
        let (_fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        s.begin().await.unwrap();
        // The name is longer than the `$1` sent for it, so the server counts another position.
        let sql = "SELECT :a_long_name::text, nope FROM t";
        let v = values(&[(named(":a_long_name"), Some("x"))]);
        drop_a_failed_next(&proxy, s.script_with(sql, &v).unwrap(), 0).await;
        let r = settled(&mut s).await;
        assert!(undefined_column(&r), "{r:?}");
        let Err(ExecuteError::Database { position, .. }) = r else {
            panic!("{r:?}");
        };
        assert_eq!(position, sql.find("nope"));
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn an_earlier_dropped_writes_error_comes_before_a_dropped_prepares() {
    bounded(async {
        let (_fx, proxy, holder, mut s) = dropped_insert_behind_a_proxy().await;
        holder.batch_execute("COMMIT").await.unwrap();
        s.begin().await.unwrap();
        drop_a_failed_prepare(&proxy, &mut s, BAD_READ, 0).await;
        let r = settled(&mut s).await;
        assert!(duplicate_key(&r), "{r:?}");
        settled(&mut s).await.unwrap();
        closed(s).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn a_dropped_prepare_that_fails_outside_a_transaction_stays_quiet() {
    bounded(async {
        let mut read_only = SessionOptions::default();
        read_only.force_read_only = true;
        // Outside a transaction a read's prepare waits for the volatility check's two answers as well,
        // so its own and those pass before the hold.
        for (label, opts, sql, ready) in [
            ("read-only", read_only, BAD_READ, 0),
            ("read-write", SessionOptions::default(), BAD_READ, 3),
            ("a write", SessionOptions::default(), BAD_WRITE, 0),
        ] {
            let (_fx, proxy, mut s) = beside_a_table(opts).await;
            drop_a_failed_prepare(&proxy, &mut s, sql, ready).await;
            let r = settled(&mut s).await;
            assert!(r.is_ok(), "{label}: {r:?}");
            let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
            assert!(next.is_ok(), "{label}: {:?}", next.err());
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_lookup_dropped_while_its_own_close_is_in_flight_lets_the_next_one_run() {
    bounded(async {
        let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        let t = RelationRef::new("public", "t");
        // The first lookup's open, prepare and query answer; the answer to its close is held.
        proxy.flow.send_replace(Flow::PastError {
            seen: true,
            ready: 3,
        });
        let lookup = tokio::time::timeout(Duration::from_millis(500), s.relation_objects(&t)).await;
        assert!(lookup.is_err(), "the lookup answered through the hold");
        let closed_block = "SELECT count(*)::text FROM pg_stat_activity \
             WHERE datname = current_database() AND state = 'idle' AND query = 'ROLLBACK'";
        assert!(
            until(|| async { fx.db.scalar(closed_block).await.as_deref() == Some("1") }).await,
            "the lookup was not dropped at its close"
        );
        proxy.flow.send_replace(Flow::Open);
        s.relation_objects(&t).await.unwrap();
        let next = run(&mut s, "INSERT INTO t VALUES (1)", Limits::default())
            .await
            .remove(0);
        assert!(next.is_ok(), "{:?}", next.err());
        closed(s).await.unwrap();
    })
    .await;
}

/// How long a call may take that a drain cap of at most 2 s limits.
async fn within<T>(what: &str, call: impl Future<Output = T>) -> T {
    let r = tokio::time::timeout(Duration::from_secs(8), call).await;
    r.unwrap_or_else(|_| panic!("{what} waited without a limit"))
}

/// `SessionOptions` with a 2 s drain cap, long enough to drop a call before it.
fn two_second_drain() -> SessionOptions {
    let mut opts = SessionOptions::default();
    opts.bounds.drain = Some(Duration::from_secs(2));
    opts
}

/// Lets `ready` answers through and holds every later one.
fn hold_after(proxy: &Proxy, ready: usize) {
    proxy
        .flow
        .send_replace(Flow::PastError { seen: true, ready });
}

/// The answers to a lookup's open, prepare and query. The next one is to its close.
const LOOKUP_ANSWERS: usize = 3;

#[tokio::test]
async fn a_lookup_whose_own_close_is_never_answered_ends_the_session() {
    bounded(async {
        let mut read_only = short_drain();
        read_only.force_read_only = true;
        let t = RelationRef::new("public", "t");
        for (label, opts, in_block) in [
            ("its own block", short_drain(), false),
            ("a savepoint", short_drain(), true),
            ("the read-only wrapper", read_only, false),
        ] {
            let (_fx, proxy, mut s) = beside_a_table(opts).await;
            if in_block {
                s.begin().await.unwrap();
            }
            hold_after(&proxy, LOOKUP_ANSWERS);
            let r = within(label, s.relation_objects(&t)).await;
            assert!(
                matches!(
                    r,
                    Err(IntrospectError::Execute(ExecuteError::SessionClosed))
                ),
                "{label}: {r:?}"
            );
            assert_eq!(s.transaction_state(), TxnState::Unknown, "{label}");
            let r = settled(&mut s).await;
            assert!(plainly_closed(&r), "{label}: {r:?}");
            assert_eq!(s.transaction_state(), TxnState::Unknown, "{label}");
            closed(s).await.unwrap();
        }
    })
    .await;
}

/// Drops a lookup that has sent its close, whose answer the proxy holds from then on.
async fn drop_a_lookup_at_its_close(fx: &PgFixture, proxy: &Proxy, s: &mut Session) {
    let t = RelationRef::new("public", "t");
    let closing = "SELECT count(*)::text FROM pg_stat_activity \
         WHERE datname = current_database() AND state = 'idle' AND query = 'ROLLBACK'";
    hold_after(proxy, LOOKUP_ANSWERS);
    tokio::select! {
        r = s.relation_objects(&t) => panic!("the lookup answered through the hold: {r:?}"),
        sent = until(|| async { fx.db.scalar(closing).await.as_deref() == Some("1") }) => {
            assert!(sent, "the lookup never sent its close");
        }
    }
}

#[tokio::test]
async fn a_dropped_lookups_close_that_is_never_answered_ends_the_session() {
    bounded(async {
        for next in [true, false] {
            let (fx, proxy, mut s) = beside_a_table(two_second_drain()).await;
            drop_a_lookup_at_its_close(&fx, &proxy, &mut s).await;
            let r = if next {
                let mut script = s.script("SELECT 1");
                within("the next statement", script.next())
                    .await
                    .unwrap()
                    .map(|_| ())
            } else {
                within("the settle", s.settle()).await
            };
            assert!(plainly_closed(&r), "next {next}: {r:?}");
            assert_eq!(s.transaction_state(), TxnState::Unknown, "next {next}");
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn an_explain_whose_own_close_is_never_answered_ends_the_session() {
    bounded(async {
        let plan = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
        for in_block in [false, true] {
            let (_fx, proxy, mut s) = beside_a_table(short_drain()).await;
            if in_block {
                s.begin().await.unwrap();
            }
            // Its open and the EXPLAIN itself answer.
            hold_after(&proxy, 2);
            let r = within("the explain", s.explain(&plan)).await.map(|_| ());
            assert!(plainly_closed(&r), "in_block {in_block}: {r:?}");
            assert_eq!(s.transaction_state(), TxnState::Unknown, "{in_block}");
            closed(s).await.unwrap();
        }
    })
    .await;
}

// A failed block refuses the explain's savepoint, and the explain then closes it by itself.
#[tokio::test]
async fn an_explain_whose_refused_savepoint_is_never_closed_ends_the_session() {
    bounded(async {
        let plan = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
        let (_fx, proxy, mut s) = beside_a_table(short_drain()).await;
        s.begin().await.unwrap();
        let failed = run(&mut s, BAD_READ, Limits::default()).await.remove(0);
        assert!(failed.is_err(), "the read did not fail the block");
        assert_eq!(s.transaction_state(), TxnState::Failed);
        proxy.flow.send_replace(Flow::PastError {
            seen: false,
            ready: 1,
        });
        let r = within("the explain", s.explain(&plan)).await.map(|_| ());
        assert!(plainly_closed(&r), "{r:?}");
        assert_eq!(s.transaction_state(), TxnState::Unknown);
        closed(s).await.unwrap();
    })
    .await;
}

// No await comes between an answer and the state, so the aborted connection task has had no turn
// to end, and only the driver can know that the transaction is gone.
#[tokio::test]
async fn a_transaction_reads_as_gone_as_soon_as_a_drain_has_ended_the_session() {
    bounded(async {
        // A read is aborted at the cap, a ROLLBACK cancelled and then given up.
        for sql in ["SELECT pg_sleep(30)", "ROLLBACK"] {
            let (_fx, proxy, mut s) = beside_a_table(short_drain()).await;
            s.begin().await.unwrap();
            drop_a_statement(&proxy, &mut s, sql).await;
            let r = settled(&mut s).await;
            assert!(plainly_closed(&r), "{sql}: {r:?}");
            assert_eq!(s.transaction_state(), TxnState::Unknown, "{sql}");
            closed(s).await.unwrap();
        }
    })
    .await;
}

#[tokio::test]
async fn a_transaction_reads_as_gone_as_soon_as_a_cut_read_has_closed_the_session() {
    bounded(async {
        let (_fx, _proxy, mut s) = beside_a_table(SessionOptions::default()).await;
        s.begin().await.unwrap();
        let mut limits = one_row();
        limits.on_truncate = OnTruncate::Close;
        {
            let mut script = s.script("SELECT repeat('x', 1000) FROM generate_series(1, 100000)");
            let pending = script.next().await.unwrap().unwrap();
            let mut stream = pending.execute(limits).await.unwrap();
            while stream.next_batch().await.unwrap().is_some() {}
            assert!(stream.outcome().unwrap().truncated);
        }
        assert_eq!(s.transaction_state(), TxnState::Unknown);
        closed(s).await.unwrap();
    })
    .await;
}

/// Drops the result of a one-row `INSERT ... RETURNING` on `t`, with a value if `bound`, that ends
/// the session when cut, while its next batch waits for what the proxy holds under `flow`.
async fn close_a_returning_insert(proxy: &Proxy, s: &mut Session, bound: bool, flow: Flow) {
    let v = values(&[(named(":v"), Some("1"))]);
    let mut script = if bound {
        s.script_with("INSERT INTO t VALUES (:v) RETURNING k", &v)
            .unwrap()
    } else {
        s.script("INSERT INTO t VALUES (1) RETURNING k")
    };
    let pending = script.next().await.unwrap().unwrap();
    proxy.flow.send_replace(flow);
    let mut limits = Limits::default();
    limits.on_truncate = OnTruncate::Close;
    let mut stream = pending.execute(limits).await.unwrap();
    let row = stream.next_batch().await.unwrap();
    assert!(row.is_some(), "the insert returned no row");
    let end = tokio::time::timeout(Duration::from_millis(500), stream.next_batch()).await;
    assert!(end.is_err(), "the insert ended through the hold");
}

/// Who hears of a session that ended under a write.
#[derive(Debug, Clone, Copy)]
enum ToldBy {
    Next,
    Settle,
    Close,
}

// Without values the "done" comes after the commit, so once it is read the row is saved.
#[tokio::test]
async fn a_returning_write_closed_after_its_end_was_read_is_in_doubt_only_with_values() {
    bounded(async {
        let complete = Flow::UpToComplete { end: false };
        for (label, bound, flow, doubted) in [
            ("done", false, complete, false),
            ("done with values", true, complete, true),
            ("not done", false, Flow::UpToRow, true),
        ] {
            for told in [ToldBy::Next, ToldBy::Settle, ToldBy::Close] {
                let (fx, proxy, mut s) = beside_a_table(SessionOptions::default()).await;
                close_a_returning_insert(&proxy, &mut s, bound, flow).await;
                assert_eq!(s.transaction_state(), TxnState::Unknown, "{label} {told:?}");
                let r = match told {
                    ToldBy::Next => {
                        let next = run(&mut s, "SELECT 1", Limits::default()).await.remove(0);
                        assert!(next.is_err(), "{label}: ran on a closed session");
                        next.map(|_| ())
                    }
                    ToldBy::Settle => settled(&mut s).await,
                    ToldBy::Close => closed(s).await,
                };
                if doubted {
                    assert!(unconfirmed(&r), "{label} {told:?}: {r:?}");
                } else {
                    assert!(r.is_ok() || plainly_closed(&r), "{label} {told:?}: {r:?}");
                    let saved = fx.db.scalar("SELECT count(*)::text FROM t").await;
                    assert_eq!(saved.as_deref(), Some("1"), "{label} {told:?}");
                }
            }
        }
    })
    .await;
}

// The write's end was read before the close was sent, so its fate is known either way.
#[tokio::test]
async fn a_dropped_write_that_ended_before_a_close_was_held_leaves_no_doubt() {
    bounded(async {
        let t = RelationRef::new("public", "t");
        for (end, saved) in [("ROLLBACK", true), ("COMMIT", false)] {
            for by_close in [true, false] {
                let label = format!("{end} {by_close}");
                let (fx, proxy, holder, mut s) = dropped_insert_with(two_second_drain()).await;
                // The insert and the freeing of its statement answer before the lookup does.
                hold_after(&proxy, 2 + LOOKUP_ANSWERS);
                holder.batch_execute(end).await.unwrap();
                let r = within(&label, s.relation_objects(&t)).await;
                assert!(
                    matches!(
                        r,
                        Err(IntrospectError::Execute(ExecuteError::SessionClosed))
                    ),
                    "{label}: {r:?}"
                );
                let v = fx.db.scalar("SELECT v FROM t").await;
                let kept = if saved { "session" } else { "holder" };
                assert_eq!(v.as_deref(), Some(kept), "{label}");
                if !by_close {
                    let r = settled(&mut s).await;
                    assert!(plainly_closed(&r), "{label}: {r:?}");
                }
                let c = closed(s).await;
                assert!(
                    if saved { c.is_ok() } else { duplicate_key(&c) },
                    "{label}: {c:?}"
                );
            }
        }
    })
    .await;
}
