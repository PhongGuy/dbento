//! A settle or close dropped while it drains, where only a proxy can fix the moment: what the
//! next one still reads, and what a cancel in flight may reach.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use dbento_core::{ExecuteError, Limits, Session, SessionOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy, copy_bidirectional};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::dropped_first_step::{
    abandon, closed, division_by_zero, dropped_settle, duplicate_key, settled, until,
};
use crate::support::pg_proxy::{proxied_fixture, route_through};
use crate::support::{PgFixture, pg_fixture, run};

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
            Flow::UpToError { end } => match end_of_error(&held) {
                Some(pass) => {
                    flow.send_replace(Flow::Hold);
                    (pass, end)
                }
                None => (0, false),
            },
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

/// Where the first ErrorResponse in `bytes`, whole messages from the first byte on, ends.
fn end_of_error(bytes: &[u8]) -> Option<usize> {
    let mut at = 0;
    loop {
        // A tag byte, then a length that counts itself but not the tag.
        let head = bytes.get(at..at + 5)?;
        let len = u32::from_be_bytes(head[1..].try_into().unwrap());
        let next = at + 1 + usize::try_from(len).unwrap();
        if next > bytes.len() {
            return None;
        }
        if head[0] == b'E' {
            return Some(next);
        }
        at = next;
    }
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
    let mut s = fx.session(SessionOptions::default()).await;
    abandon(&mut s, "INSERT INTO t VALUES (1, 'session')").await;
    (fx, proxy, holder, s)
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
    let mut one_row = Limits::default();
    one_row.max_rows = Some(1);
    let cut = "SELECT repeat('x', 20000), 1 / (4 - g) FROM generate_series(1, 4) g";
    run(&mut s, cut, one_row).await.remove(0).unwrap();
    {
        let mut script = s.script("ROLLBACK");
        let pending = script.next().await.unwrap().unwrap();
        // Held from here on, so the ROLLBACK's answer never arrives.
        proxy.flow.send_replace(Flow::Hold);
        let execute = pending.execute(Limits::default());
        let r = tokio::time::timeout(Duration::from_millis(300), execute).await;
        assert!(r.is_err(), "the ROLLBACK answered through the hold");
    }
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
    let r = settled(&mut s).await;
    assert!(matches!(r, Err(ExecuteError::WriteUnconfirmed)), "{r:?}");
    let c = closed(s).await;
    assert!(duplicate_key(&c), "{c:?}");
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
