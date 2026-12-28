//! A socket lost at an exact frame, which a real server cannot be made to do: a scripted server
//! answers the first unit frame by frame and hangs up.

use futures_util::{SinkExt as _, StreamExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, accept_async, client_async};

use super::*;
use crate::session::WriteFate;
use crate::ssh::stream::DbStream;
use crate::surreal::rpc::encoded;
use crate::workspace::Engine;

type Requests = mpsc::UnboundedSender<Request>;
type Ran = Vec<Result<Outcome, ExecuteError>>;

const LET_THEN_WRITE: &str = "LET $x = 1; CREATE a; RETURN 1";

/// One frame of the first unit, whose stream id is 1 on a fresh socket.
fn frame(kind: &'static str, mut fields: Vec<(&'static str, Param<'static>)>) -> Vec<u8> {
    fields.push(("stream", Param::Text(kind)));
    let reply = vec![("id", Param::Int(1)), ("result", Param::Object(fields))];
    encoded(&Param::Object(reply))
}

fn begin(statements: i64) -> Vec<u8> {
    frame("begin", vec![("statements", Param::Int(statements))])
}

fn value(index: i64) -> Vec<u8> {
    let fields = vec![("index", Param::Int(index)), ("value", Param::Int(7))];
    frame("value", fields)
}

fn finished(index: i64) -> Vec<u8> {
    frame("finished", vec![("index", Param::Int(index))])
}

fn failed(index: i64) -> Vec<u8> {
    let error = vec![
        ("code", Param::Int(-32000)),
        ("message", Param::Text("early")),
    ];
    finished_with(index, error)
}

/// The end of a statement that found the login's session over.
fn expired(index: i64) -> Vec<u8> {
    let kind = |name| ("kind", Param::Text(name));
    let detail = Param::Object(vec![kind("SessionExpired")]);
    let error = vec![
        ("code", Param::Int(-32000)),
        ("message", Param::Text("over")),
        kind("NotAllowed"),
        (
            "details",
            Param::Object(vec![kind("Auth"), ("details", detail)]),
        ),
    ];
    finished_with(index, error)
}

fn finished_with(index: i64, error: Vec<(&'static str, Param<'static>)>) -> Vec<u8> {
    let fields = vec![
        ("index", Param::Int(index)),
        ("error", Param::Object(error)),
    ];
    frame("finished", fields)
}

fn end() -> Vec<u8> {
    frame("end", Vec::new())
}

/// The end of a unit that a cancel stopped, as a real server words it.
fn stopped_end() -> Vec<u8> {
    let message = "The streaming query was stopped before it completed";
    let error = vec![
        ("code", Param::Int(-32000)),
        ("kind", Param::Text("Internal")),
        ("message", Param::Text(message)),
    ];
    frame("end", vec![("error", Param::Object(error))])
}

async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(10), f)
        .await
        .expect("the test did not end within 10 s")
}

/// What the server does once its frames are sent.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    HangUp,
    /// Hangs up once the client has had time to read every frame.
    HangUpLater,
    Silent,
    /// Ends the unit as stopped once the client cancels it, and then falls silent.
    StoppedByCancel,
}

/// A session whose server answers the first request with `frames`, and `then` ends or stalls.
async fn session(frames: Vec<Vec<u8>>, then: Then) -> Requests {
    session_within(frames, then, Duration::from_secs(5)).await
}

/// [`session`] with `bound` as its drain bound.
async fn session_within(frames: Vec<Vec<u8>>, then: Then, bound: Duration) -> Requests {
    stoppable(frames, then, bound).await.0
}

/// [`session_within`] and the handle that cancels its unit.
async fn stoppable(
    frames: Vec<Vec<u8>>,
    then: Then,
    bound: Duration,
) -> (Requests, Arc<SurrealCancel>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(tcp).await.unwrap();
        socket.next().await.unwrap().unwrap();
        for frame in frames {
            socket.send(Message::binary(frame)).await.unwrap();
        }
        match then {
            Then::HangUp => {}
            Then::HangUpLater => tokio::time::sleep(Duration::from_millis(250)).await,
            // Reads on without a word until the client closes.
            Then::Silent => while let Some(Ok(_)) = socket.next().await {},
            Then::StoppedByCancel => {
                while let Some(Ok(asked)) = socket.next().await {
                    let call = asked.into_data();
                    if String::from_utf8_lossy(&call).contains("query_cancel") {
                        socket.send(Message::binary(stopped_end())).await.unwrap();
                    }
                }
            }
        }
    });
    let tcp = TcpStream::connect(address).await.unwrap();
    let stream = MaybeTlsStream::Plain(DbStream::Tcp(tcp));
    let (socket, _) = client_async("ws://localhost/rpc", stream).await.unwrap();
    let rpc = Rpc::start(socket, Duration::from_millis(300));
    let rules = Rules {
        drain_bound: bound,
        timeout: None,
        read_only: None,
        viewer: false,
        park_bound: PARK_BOUND,
    };
    let place = Place {
        level: None,
        namespace: "n".to_owned(),
        database: "d".to_owned(),
    };
    let cancel = Arc::new(SurrealCancel::new(rpc.clone(), bound));
    let (requests, rx) = mpsc::unbounded_channel();
    tokio::spawn(serve(
        rpc,
        rules,
        Arc::clone(&cancel),
        place,
        Arc::default(),
        Debts::default(),
        rx,
    ));
    (requests, cancel)
}

/// Runs `sql` as the driver does, up to its first failure.
async fn run(requests: &Requests, sql: &str, limits: Limits) -> Ran {
    let (ctl, rx) = mpsc::unbounded_channel();
    let text = sql.to_owned();
    assert!(requests.send(Request::Script { text, ctl: rx }).is_ok());
    let mut ran = Vec::new();
    loop {
        let (reply, wait) = oneshot::channel();
        assert!(ctl.send(Ctl::Next { reply }).is_ok());
        match wait.await.unwrap() {
            None => return ran,
            Some(Err(e)) => {
                ran.push(Err(e));
                return ran;
            }
            Some(Ok(_)) => {}
        }
        let r = execute(&ctl, limits).await;
        let failed = r.is_err();
        ran.push(r);
        if failed {
            return ran;
        }
    }
}

async fn execute(
    ctl: &mpsc::UnboundedSender<Ctl>,
    limits: Limits,
) -> Result<Outcome, ExecuteError> {
    let (reply, wait) = oneshot::channel();
    let (events, mut rx) = mpsc::channel(1);
    let asked = ctl.send(Ctl::Execute {
        uncounted: Arc::default(),
        reply,
        events,
        limits,
        resume: None,
    });
    assert!(asked.is_ok());
    wait.await.unwrap().map_err(|f| f.error)?;
    loop {
        match rx.recv().await.expect("the result has an end") {
            Event::Batch(_) => {}
            Event::Done(outcome) | Event::Parked(outcome) => return Ok(outcome),
            Event::Failed(f) => return Err(f.error),
        }
    }
}

async fn settle(requests: &Requests) -> Result<(), ExecuteError> {
    let (done, wait) = oneshot::channel();
    assert!(requests.send(Request::Settle { done }).is_ok());
    wait.await.unwrap()
}

/// Runs `sql` against `frames` and a lost socket; what it gave, and what two settles say after.
async fn lost(sql: &str, frames: Vec<Vec<u8>>) -> (Ran, [Result<(), ExecuteError>; 2]) {
    within(async {
        let requests = session(frames, Then::HangUpLater).await;
        let ran = run(&requests, sql, Limits::default()).await;
        let settled = [settle(&requests).await, settle(&requests).await];
        (ran, settled)
    })
    .await
}

fn warns<T>(r: &Result<T, ExecuteError>, reason: &str) -> bool {
    matches!(r, Err(ExecuteError::AnswerLost { reason: why, session_open: false, .. })
        if why.contains(reason))
}

fn quiet_end<T>(r: &Result<T, ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::SessionEnded { reason }) if reason.contains("lost"))
}

#[tokio::test]
async fn a_transaction_whose_end_is_lost_is_not_a_success() {
    let frames = vec![begin(3), finished(0), finished(1), finished(2)];
    let (ran, after) = lost("BEGIN; CREATE a; COMMIT", frames).await;
    assert_eq!(ran.len(), 3, "{ran:?}");
    assert!(warns(&ran[2], "lost"), "{ran:?}");
    assert!(matches!(after, [Ok(()), Ok(())]), "told twice: {after:?}");
}

#[tokio::test]
async fn a_write_answered_before_the_loss_stays_a_success() {
    let (ran, after) = lost("CREATE a", vec![begin(1), finished(0)]).await;
    assert!(ran[0].is_ok(), "{ran:?}");
    assert!(ran.get(1).is_none_or(quiet_end), "{ran:?}");
    assert!(matches!(after, [Ok(()), Ok(())]), "{after:?}");
}

#[tokio::test]
async fn a_loss_after_the_last_write_of_a_unit_does_not_warn() {
    let frames = vec![begin(3), finished(0), finished(1)];
    let (ran, _) = lost(LET_THEN_WRITE, frames).await;
    assert!(ran.last().is_some_and(quiet_end), "{ran:?}");
}

/// A script on `requests` whose caller asks for one result at a time.
fn script(requests: &Requests, sql: &str) -> mpsc::UnboundedSender<Ctl> {
    let (ctl, rx) = mpsc::unbounded_channel();
    let text = sql.to_owned();
    assert!(requests.send(Request::Script { text, ctl: rx }).is_ok());
    ctl
}

/// Asks for the next result; `None` at the end of the script.
async fn next(ctl: &mpsc::UnboundedSender<Ctl>) -> Option<Result<(), ExecuteError>> {
    let (reply, wait) = oneshot::channel();
    assert!(ctl.send(Ctl::Next { reply }).is_ok());
    wait.await.unwrap().map(|r| r.map(|_| ()))
}

/// Reads the LET of `LET_THEN_WRITE`, whose CREATE is answered with `create`, and waits until
/// the socket is lost with that answer unread.
async fn unread_at_the_loss(create: Vec<u8>) -> (Requests, mpsc::UnboundedSender<Ctl>) {
    let frames = vec![begin(3), finished(0), create];
    let requests = session(frames, Then::HangUp).await;
    let ctl = script(&requests, LET_THEN_WRITE);
    assert!(matches!(next(&ctl).await, Some(Ok(()))));
    assert!(execute(&ctl, Limits::default()).await.is_ok());
    tokio::time::sleep(Duration::from_millis(250)).await;
    (requests, ctl)
}

#[tokio::test]
async fn a_saved_write_unread_at_the_loss_is_told_before_the_end() {
    within(async {
        let (requests, ctl) = unread_at_the_loss(finished(1)).await;
        assert!(matches!(next(&ctl).await, Some(Ok(()))), "the CREATE");
        let created = execute(&ctl, Limits::default()).await;
        assert!(created.is_ok(), "{created:?}");
        // The RETURN has no answer, so it ends the script without a warning.
        let end = match next(&ctl).await {
            Some(Ok(())) => execute(&ctl, Limits::default()).await.map(|_| ()),
            other => other.expect("the end of the session"),
        };
        assert!(quiet_end(&end), "{end:?}");
        drop(ctl);
        assert!(settle(&requests).await.is_ok());
    })
    .await;
}

#[tokio::test]
async fn a_failed_write_unread_at_the_loss_is_told_before_the_end() {
    within(async {
        let (requests, ctl) = unread_at_the_loss(failed(1)).await;
        assert!(matches!(next(&ctl).await, Some(Ok(()))), "the CREATE");
        let created = execute(&ctl, Limits::default()).await;
        assert!(
            matches!(&created, Err(ExecuteError::Database { message, .. })
                if message.starts_with("early")),
            "{created:?}"
        );
        drop(ctl);
        assert!(settle(&requests).await.is_ok());
        let ran = run(&requests, "RETURN 1", Limits::default()).await;
        assert!(quiet_end(&ran[0]), "{ran:?}");
    })
    .await;
}

#[tokio::test]
async fn a_failed_write_nobody_asked_for_after_the_loss_is_told_by_the_settle() {
    within(async {
        let (requests, ctl) = unread_at_the_loss(failed(1)).await;
        drop(ctl);
        let settled = settle(&requests).await;
        assert!(
            matches!(&settled, Err(ExecuteError::Database { message, .. })
                if message.starts_with("early")),
            "{settled:?}"
        );
    })
    .await;
}

/// Cuts the SELECT of LET, SELECT, CREATE at its row limit, with the socket already lost and the
/// CREATE's answer, `create`, unread behind it.
async fn cut_at_the_loss(create: Vec<u8>) -> (Requests, mpsc::UnboundedSender<Ctl>) {
    let frames = vec![begin(3), finished(0), value(1), finished(1), create];
    let requests = session(frames, Then::HangUp).await;
    let ctl = script(&requests, "LET $x = 1; SELECT * FROM big; CREATE a");
    assert!(matches!(next(&ctl).await, Some(Ok(()))));
    assert!(execute(&ctl, Limits::default()).await.is_ok());
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(matches!(next(&ctl).await, Some(Ok(()))), "the SELECT");
    let limits = Limits {
        max_rows: Some(0),
        ..Limits::default()
    };
    let cut = execute(&ctl, limits).await;
    assert!(cut.as_ref().is_ok_and(|o| o.truncated), "{cut:?}");
    (requests, ctl)
}

#[tokio::test]
async fn a_saved_write_behind_a_row_limit_is_told_before_the_end() {
    within(async {
        let (requests, ctl) = cut_at_the_loss(finished(2)).await;
        let created = next(&ctl).await;
        assert!(matches!(created, Some(Ok(()))), "the CREATE: {created:?}");
        let created = execute(&ctl, Limits::default()).await;
        assert!(created.is_ok(), "{created:?}");
        let end = next(&ctl).await.expect("the end of the session");
        assert!(quiet_end(&end), "{end:?}");
        drop(ctl);
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

#[tokio::test]
async fn a_failed_write_behind_a_row_limit_is_told_before_the_end() {
    within(async {
        let (requests, ctl) = cut_at_the_loss(failed(2)).await;
        let created = next(&ctl).await;
        assert!(matches!(created, Some(Ok(()))), "the CREATE: {created:?}");
        let created = execute(&ctl, Limits::default()).await;
        assert!(early(&created), "{created:?}");
        let end = next(&ctl).await.expect("the end of the session");
        assert!(quiet_end(&end), "{end:?}");
        drop(ctl);
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

/// A caller content with the cut rows never asks for the CREATE, so its settle or close tells
/// how that ended: its own error, or a plain end, since nothing is in doubt.
#[tokio::test]
async fn a_caller_who_stops_at_a_row_limit_hears_one_answer() {
    within(async {
        for closes in [false, true] {
            let (requests, ctl) = cut_at_the_loss(failed(2)).await;
            drop(ctl);
            let told = settle_or_close(&requests, closes).await;
            assert!(early(&told), "closes {closes}: {told:?}");
            let (requests, ctl) = cut_at_the_loss(finished(2)).await;
            drop(ctl);
            let told = settle_or_close(&requests, closes).await;
            assert!(quiet_end(&told), "closes {closes}: {told:?}");
            if !closes {
                assert!(settle(&requests).await.is_ok(), "told twice");
            }
        }
    })
    .await;
}

async fn settle_or_close(requests: &Requests, closes: bool) -> Result<(), ExecuteError> {
    if !closes {
        return settle(requests).await;
    }
    let (done, wait) = oneshot::channel();
    assert!(requests.send(Request::Close { done }).is_ok());
    wait.await.unwrap()
}

/// `r` is the error that [`failed`] scripts.
fn early<T>(r: &Result<T, ExecuteError>) -> bool {
    matches!(r, Err(ExecuteError::Database { message, .. }) if message.starts_with("early"))
}

/// The caller skips the CREATE and gives up its `next`, and the socket goes while it drains.
#[tokio::test]
async fn a_warning_whose_next_was_dropped_is_told_by_the_settle() {
    within(async {
        let frames = vec![begin(3), finished(0)];
        let requests = session(frames, Then::HangUpLater).await;
        let ctl = script(&requests, LET_THEN_WRITE);
        assert!(matches!(next(&ctl).await, Some(Ok(()))));
        assert!(execute(&ctl, Limits::default()).await.is_ok());
        assert!(matches!(next(&ctl).await, Some(Ok(()))), "the CREATE");
        let gave_up = tokio::time::timeout(Duration::from_millis(50), next(&ctl)).await;
        assert!(gave_up.is_err(), "answered before the loss: {gave_up:?}");
        drop(ctl);
        let settled = settle(&requests).await;
        assert!(warns(&settled, "lost"), "{settled:?}");
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

/// The login's end is told by the statement that met it, and the write behind it by the settle.
#[tokio::test]
async fn a_write_behind_an_expired_login_is_told_by_the_settle() {
    let frames = vec![begin(3), expired(0)];
    let (ran, after) = lost(LET_THEN_WRITE, frames).await;
    assert!(
        matches!(&ran[0], Err(ExecuteError::SessionEnded { reason }) if reason.contains("expired")),
        "{ran:?}"
    );
    assert!(warns(&after[0], "expired"), "{after:?}");
    assert!(after[1].is_ok(), "told twice: {after:?}");
}

#[tokio::test]
async fn a_unit_the_server_counts_otherwise_warns_until_its_end() {
    let frames = vec![begin(4), finished(0), finished(1)];
    let (ran, _) = lost(LET_THEN_WRITE, frames).await;
    assert!(ran.last().is_some_and(|r| warns(r, "lost")), "{ran:?}");
}

#[tokio::test]
async fn a_transaction_that_cannot_commit_does_not_warn() {
    for sql in ["BEGIN; CREATE a", "BEGIN; CREATE a; CANCEL"] {
        let (ran, after) = lost(sql, Vec::new()).await;
        assert!(quiet_end(&ran[0]), "{sql}: {ran:?}");
        assert!(matches!(after, [Ok(()), Ok(())]), "{sql}: {after:?}");
    }
}

#[tokio::test]
async fn a_write_lost_behind_its_row_limit_is_told_by_the_settle() {
    within(async {
        let requests = session(vec![begin(1), value(0)], Then::HangUpLater).await;
        let limits = Limits {
            max_rows: Some(0),
            ..Limits::default()
        };
        let (ctl, rx) = mpsc::unbounded_channel();
        let text = "CREATE a".to_owned();
        assert!(requests.send(Request::Script { text, ctl: rx }).is_ok());
        let (reply, wait) = oneshot::channel();
        assert!(ctl.send(Ctl::Next { reply }).is_ok());
        assert!(matches!(wait.await, Ok(Some(Ok(_)))));
        let ran = execute(&ctl, limits).await;
        assert!(ran.as_ref().is_ok_and(|o| o.truncated), "{ran:?}");
        drop(ctl);
        let settled = settle(&requests).await;
        assert!(warns(&settled, "lost"), "{settled:?}");
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

#[tokio::test]
async fn a_write_lost_behind_a_failed_statement_is_told_by_the_settle() {
    let sql = "LET $x = 1; RETURN 1; CREATE a";
    let frames = vec![begin(3), finished(0), failed(1)];
    let (ran, after) = lost(sql, frames).await;
    assert!(
        matches!(ran.last(), Some(Err(ExecuteError::Database { message, .. }))
            if message.starts_with("early")),
        "{ran:?}"
    );
    assert!(warns(&after[0], "lost"), "{after:?}");
    assert!(after[1].is_ok(), "told twice: {after:?}");
}

#[tokio::test]
async fn a_write_the_server_never_answers_warns_and_names_the_call() {
    within(async {
        let requests = session(Vec::new(), Then::Silent).await;
        let ran = run(&requests, "CREATE a", Limits::default()).await;
        assert!(warns(&ran[0], "query_stream"), "{ran:?}");
        let requests = session(Vec::new(), Then::Silent).await;
        let ran = run(&requests, "RETURN 1", Limits::default()).await;
        assert!(
            matches!(&ran[0], Err(ExecuteError::SessionEnded { .. })),
            "{ran:?}"
        );
    })
    .await;
}

#[tokio::test]
async fn a_unit_read_to_its_end_leaves_nothing_to_warn_about() {
    let frames = vec![begin(3), finished(0), finished(1), finished(2), end()];
    let (ran, after) = lost("BEGIN; CREATE a; COMMIT", frames).await;
    assert!(ran[..3].iter().all(Result::is_ok), "{ran:?}");
    assert!(ran.get(3).is_none_or(quiet_end), "{ran:?}");
    assert!(matches!(after, [Ok(()), Ok(())]), "{after:?}");
}

/// Reads every result of `sql`, `count` of them, from a server that sends `frames` and never the
/// unit's end, then settles twice.
async fn end_never_comes(
    sql: &str,
    count: usize,
    frames: Vec<Vec<u8>>,
) -> (Ran, [Result<(), ExecuteError>; 2]) {
    within(async {
        let bound = Duration::from_millis(200);
        let requests = session_within(frames, Then::Silent, bound).await;
        let ctl = script(&requests, sql);
        let mut ran = Vec::new();
        for _ in 0..count {
            assert!(matches!(next(&ctl).await, Some(Ok(()))), "{sql}: {ran:?}");
            ran.push(execute(&ctl, Limits::default()).await);
        }
        drop(ctl);
        let settled = [settle(&requests).await, settle(&requests).await];
        (ran, settled)
    })
    .await
}

#[tokio::test]
async fn a_transaction_whose_end_misses_the_drain_bound_is_in_doubt() {
    let frames = vec![begin(3), finished(0), finished(1), finished(2)];
    let (ran, after) = end_never_comes("BEGIN; CREATE a; COMMIT", 3, frames).await;
    assert!(ran[..2].iter().all(Result::is_ok), "{ran:?}");
    assert!(warns(&ran[2], "drain bound"), "{ran:?}");
    assert!(matches!(after, [Ok(()), Ok(())]), "told twice: {after:?}");
}

/// A write whose own result came is proved, read or not, and a transaction that only reads saves
/// nothing.
#[tokio::test]
async fn a_unit_with_nothing_in_doubt_past_the_drain_bound_is_only_stopped() {
    let read = vec![begin(3), finished(0), finished(1), finished(2)];
    for (sql, count, frames) in [
        ("CREATE a", 1, vec![begin(1), finished(0)]),
        ("BEGIN; SELECT * FROM a; COMMIT", 3, read),
        (
            "LET $x = 1; CREATE a; SLEEP 30s",
            1,
            vec![begin(3), finished(0), finished(1)],
        ),
    ] {
        let (ran, after) = end_never_comes(sql, count, frames).await;
        assert!(ran.iter().all(Result::is_ok), "{sql}: {ran:?}");
        assert!(
            matches!(after, [Err(ExecuteError::StoppedAtDrainCap), Ok(())]),
            "{sql}: {after:?}"
        );
    }
}

/// The rest of a write's rows never come, so nothing says whether it was saved.
#[tokio::test]
async fn a_write_cut_at_its_row_limit_past_the_drain_bound_is_in_doubt() {
    within(async {
        let bound = Duration::from_millis(200);
        let frames = vec![begin(1), value(0)];
        let requests = session_within(frames, Then::Silent, bound).await;
        let ctl = script(&requests, "CREATE a");
        assert!(matches!(next(&ctl).await, Some(Ok(()))));
        let limits = Limits {
            max_rows: Some(0),
            ..Limits::default()
        };
        let ran = execute(&ctl, limits).await;
        assert!(ran.as_ref().is_ok_and(|o| o.truncated), "{ran:?}");
        drop(ctl);
        let settled = settle(&requests).await;
        assert!(warns(&settled, "drain bound"), "{settled:?}");
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

#[tokio::test]
async fn a_dropped_write_unanswered_past_the_drain_bound_is_in_doubt() {
    within(async {
        let bound = Duration::from_millis(200);
        let requests = session_within(vec![begin(1)], Then::Silent, bound).await;
        let ctl = script(&requests, "CREATE a");
        assert!(matches!(next(&ctl).await, Some(Ok(()))));
        let execute = execute(&ctl, Limits::default());
        let gave_up = tokio::time::timeout(Duration::from_millis(100), execute).await;
        assert!(gave_up.is_err(), "answered before the drop: {gave_up:?}");
        drop(ctl);
        let settled = settle(&requests).await;
        assert!(warns(&settled, "drain bound"), "{settled:?}");
        assert!(settle(&requests).await.is_ok(), "told twice");
    })
    .await;
}

/// Reads results of `sql` up to the first the zero-row limit cuts, cancels the unit while the
/// rest of it is unread, and settles twice.
async fn cancelled_behind_its_row_limit(
    sql: &str,
    frames: Vec<Vec<u8>>,
) -> [Result<(), ExecuteError>; 2] {
    within(async {
        let bound = Duration::from_secs(5);
        let (requests, cancel) = stoppable(frames, Then::StoppedByCancel, bound).await;
        let ctl = script(&requests, sql);
        let limits = Limits {
            max_rows: Some(0),
            ..Limits::default()
        };
        loop {
            assert!(matches!(next(&ctl).await, Some(Ok(()))), "{sql}");
            let ran = execute(&ctl, limits).await;
            if ran.expect("no result fails before the cancel").truncated {
                break;
            }
        }
        cancel.cancel();
        drop(ctl);
        [settle(&requests).await, settle(&requests).await]
    })
    .await
}

#[tokio::test]
async fn a_write_cancelled_behind_its_row_limit_is_in_doubt() {
    for (sql, frames) in [
        ("CREATE a", vec![begin(1), value(0)]),
        // A v3.3.5 server sends these rows only after the COMMIT; a v4 beta sent some before it
        // had answered the BEGIN.
        (
            "BEGIN; CREATE a; COMMIT",
            vec![begin(3), finished(0), value(1), finished(1)],
        ),
    ] {
        let [settled, again] = cancelled_behind_its_row_limit(sql, frames).await;
        assert!(
            matches!(&settled, Err(ExecuteError::AnswerLost { reason, session_open: true, .. })
                if reason.contains("cancelled")),
            "{sql}: {settled:?}"
        );
        assert!(again.is_ok(), "{sql}, told twice: {again:?}");
    }
}

/// The capped write finished before the cancel, which stopped only the one after it.
#[tokio::test]
async fn a_cancel_behind_a_saved_write_stays_a_plain_cancel() {
    let sql = "LET $x = 1; CREATE a; CREATE b";
    let frames = vec![begin(3), finished(0), value(1), finished(1)];
    let [settled, again] = cancelled_behind_its_row_limit(sql, frames).await;
    assert!(
        matches!(settled, Err(ExecuteError::Cancelled)),
        "{settled:?}"
    );
    assert!(again.is_ok(), "told twice: {again:?}");
}

/// The whole call refused with `code` and `message`, in place of any further frame.
fn refused(code: i64, message: &'static str) -> Vec<u8> {
    let error = vec![
        ("code", Param::Int(code)),
        ("message", Param::Text(message)),
    ];
    let reply = vec![("id", Param::Int(1)), ("error", Param::Object(error))];
    encoded(&Param::Object(reply))
}

/// What the error of `CREATE a`, answered with `frames`, says of the write.
async fn fate_after(frames: Vec<Vec<u8>>) -> WriteFate {
    let (ran, _) = lost("CREATE a", frames).await;
    let Some(Err(e)) = ran.first() else {
        panic!("{ran:?}")
    };
    assert!(matches!(e, ExecuteError::Database { .. }), "{e:?}");
    e.write_fate(Engine::Surrealdb, "CREATE a")
}

#[tokio::test]
async fn a_call_refused_before_its_first_frame_saved_nothing() {
    let fate = fate_after(vec![refused(-32000, "Parse error")]).await;
    assert_eq!(fate, WriteFate::NotSaved);
}

#[tokio::test]
async fn no_other_failure_proves_that_nothing_was_saved() {
    let stopped = "The streaming query was stopped before it completed";
    for (what, frames) in [
        ("an unencodable reply", vec![refused(-32700, "no CBOR")]),
        ("a stop", vec![refused(-32000, stopped)]),
        ("an unreadable frame", vec![frame("nonsense", Vec::new())]),
        ("begin", vec![begin(1), refused(-32000, "late")]),
        ("a result", vec![finished(0), refused(-32000, "late")]),
        ("a failed statement", vec![begin(1), failed(0), end()]),
    ] {
        assert_eq!(fate_after(frames).await, WriteFate::Unknown, "{what}");
    }
}
