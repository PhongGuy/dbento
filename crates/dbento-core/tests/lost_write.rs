//! A connection cut while a write waits for its answer: the error keeps the reason the
//! connection ended and says the write may or may not have been saved. A read, an idle loss and
//! a write that cannot have been saved never say so.
#![cfg(any(feature = "redis", feature = "surrealdb", feature = "dynamodb"))]

#[cfg(feature = "dynamodb")]
mod dynamo;
#[cfg(feature = "redis")]
mod redis;
#[cfg(feature = "surrealdb")]
mod surreal;

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dbento_core::{Engine, ExecuteError, Limits, Session};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::support::{Ran, run};

/// The part of the warning every engine must say.
const WARNING: &str = "may or may not have been saved";
/// The longest any single wait may take before its test fails.
const BOUND: Duration = Duration::from_secs(20);
/// How long the server must stay silent before its answer counts as complete.
const QUIET: Duration = Duration::from_millis(300);

/// `f`, failing the test if it does not end within `BOUND`.
async fn within<F: Future>(what: &str, f: F) -> F::Output {
    tokio::time::timeout(BOUND, f)
        .await
        .unwrap_or_else(|_| panic!("{what} did not end within {BOUND:?}"))
}

/// What the proxy does with the request it is armed for.
#[derive(Debug, Clone, Copy)]
enum Cut {
    /// Forwards nothing and cuts: the server never sees the request.
    BeforeServer,
    /// Forwards it and, once this long has passed, swallows the answer and cuts after it.
    AfterAnswer(Duration),
    /// Forwards it, passes answers on, and cuts this long after the request.
    After(Duration),
    /// Forwards it and swallows every answer until the test cuts.
    Stall,
}

const ANSWERED: Cut = Cut::AfterAnswer(Duration::ZERO);

/// The next client bytes that hold `needle`, up to `times` of them, get `cut`.
struct Arm {
    needle: Vec<u8>,
    cut: Cut,
    times: usize,
}

/// One read from a client: its connection, its place on that connection, and its bytes.
struct Seen {
    connection: usize,
    place: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Wire {
    arm: Option<Arm>,
    seen: Vec<Seen>,
}

struct Shared {
    wire: Mutex<Wire>,
    /// Bumped to cut every open connection.
    cuts: watch::Sender<u64>,
    open: watch::Sender<usize>,
    /// Answers swallowed so far.
    swallowed: watch::Sender<usize>,
}

/// A TCP proxy to one server that can lose a connection at a chosen moment.
struct Cutter {
    port: u16,
    shared: Arc<Shared>,
    accepting: tokio::task::JoinHandle<()>,
}

impl Drop for Cutter {
    fn drop(&mut self) {
        self.accepting.abort();
        self.shared.cuts.send_modify(|n| *n += 1);
    }
}

/// Counts one open connection for as long as it lives.
struct OpenOne(Arc<Shared>);

impl OpenOne {
    fn new(shared: &Arc<Shared>) -> Self {
        shared.open.send_modify(|n| *n += 1);
        OpenOne(Arc::clone(shared))
    }
}

impl Drop for OpenOne {
    fn drop(&mut self) {
        self.0.open.send_modify(|n| *n -= 1);
    }
}

fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || bytes.windows(needle.len()).any(|w| w == needle)
}

impl Cutter {
    async fn start(host: &str, port: u16) -> Cutter {
        Self::serve(host, port, false).await
    }

    /// `start`, and under `keep_alive` for an HTTP server that closes after each answer, which
    /// the client must not see: it is told to keep its connection, as a real endpoint would.
    async fn serve(host: &str, port: u16, keep_alive: bool) -> Cutter {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            wire: Mutex::default(),
            cuts: watch::Sender::new(0),
            open: watch::Sender::new(0),
            swallowed: watch::Sender::new(0),
        });
        let (host, serving) = (host.to_owned(), Arc::clone(&shared));
        let accepting = tokio::spawn(async move {
            let mut connection = 0;
            while let Ok((client, _)) = listener.accept().await {
                let open = OpenOne::new(&serving);
                let (host, shared) = (host.clone(), Arc::clone(&serving));
                tokio::spawn(async move {
                    let _open = open;
                    relay(client, (&host, port), connection, keep_alive, &shared).await;
                });
                connection += 1;
            }
        });
        Cutter {
            port: local,
            shared,
            accepting,
        }
    }

    /// Arms `cut` for the next request holding `needle`; an empty needle takes any request.
    fn arm(&self, needle: &str, cut: Cut) {
        self.arm_times(needle, cut, 1);
    }

    fn arm_times(&self, needle: &str, cut: Cut, times: usize) {
        self.shared.wire.lock().unwrap().arm = Some(Arm {
            needle: needle.as_bytes().to_vec(),
            cut,
            times,
        });
    }

    /// Cuts every open connection and gives the client a moment to notice.
    async fn cut(&self) {
        self.shared.cuts.send_modify(|n| *n += 1);
        let mut open = self.shared.open.subscribe();
        within("the cut", open.wait_for(|n| *n == 0)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Waits until a stalled request was answered in full.
    async fn stalled_answer(&self) {
        let mut swallowed = self.shared.swallowed.subscribe();
        within("the stalled answer", swallowed.wait_for(|n| *n > 0))
            .await
            .unwrap();
        tokio::time::sleep(QUIET).await;
    }

    /// The connection and the place on it of every client read that holds `needle`.
    fn sent(&self, needle: &str) -> Vec<(usize, usize)> {
        let wire = self.shared.wire.lock().unwrap();
        wire.seen
            .iter()
            .filter(|s| holds(&s.bytes, needle.as_bytes()))
            .map(|s| (s.connection, s.place))
            .collect()
    }

    /// `toml` with its `host` and `port` lines pointing here.
    fn reroute(&self, toml: &str, host: &str, port: u16) -> String {
        let direct = format!("host = \"{host}\"\nport = {port}\n");
        assert!(toml.contains(&direct), "{toml}");
        let here = format!("host = \"127.0.0.1\"\nport = {}\n", self.port);
        toml.replace(&direct, &here)
    }
}

/// Relays one connection until either side ends it or its cut comes; returning drops both.
/// Under `keep_alive` each answer is held until the server closes, then passed on without the
/// close, and the next request dials the server again.
async fn relay(
    mut client: TcpStream,
    address: (&str, u16),
    connection: usize,
    keep_alive: bool,
    shared: &Shared,
) {
    let mut cuts = shared.cuts.subscribe();
    let mut server = None;
    if !keep_alive {
        let Ok(dialled) = TcpStream::connect(address).await else {
            return;
        };
        server = Some(dialled);
    }
    let (mut asked, mut answered) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    let mut held = Vec::new();
    let mut place = 0;
    let mut armed: Option<(Cut, Instant)> = None;
    // Set once an answer was swallowed that ends in a cut after `QUIET`.
    let mut last_swallowed: Option<Instant> = None;
    loop {
        let cut_at = match armed {
            Some((Cut::After(wait), at)) => Some(at + wait),
            Some((Cut::AfterAnswer(_), _)) => last_swallowed.map(|at| at + QUIET),
            Some((Cut::BeforeServer | Cut::Stall, _)) | None => None,
        };
        tokio::select! {
            _ = cuts.changed() => return,
            () = tokio::time::sleep_until(cut_at.unwrap_or_else(Instant::now)),
                if cut_at.is_some() => return,
            read = client.read(&mut asked) => {
                let Ok(read @ 1..) = read else { return };
                let bytes = &asked[..read];
                if let Some(cut) = note(shared, connection, place, bytes) {
                    armed = Some((cut, Instant::now()));
                }
                place += 1;
                if matches!(armed, Some((Cut::BeforeServer, _))) {
                    return;
                }
                if server.is_none() {
                    server = TcpStream::connect(address).await.ok();
                }
                let Some(server) = server.as_mut() else { return };
                if server.write_all(bytes).await.is_err() {
                    return;
                }
            }
            read = answer(server.as_mut(), &mut answered) => {
                let swallow = match armed {
                    Some((Cut::AfterAnswer(pass), at)) => at.elapsed() >= pass,
                    Some((Cut::Stall, _)) => true,
                    Some((Cut::BeforeServer | Cut::After(_), _)) | None => false,
                };
                let ended = read == 0;
                if ended {
                    if !keep_alive && !swallow {
                        return;
                    }
                    server = None;
                }
                if swallow {
                    if !ended {
                        last_swallowed = Some(Instant::now());
                        shared.swallowed.send_modify(|n| *n += 1);
                    }
                    continue;
                }
                held.extend_from_slice(&answered[..read]);
                if keep_alive && !ended {
                    continue;
                }
                let mut whole = std::mem::take(&mut held);
                if keep_alive {
                    whole = without_close(&whole);
                }
                if client.write_all(&whole).await.is_err() {
                    return;
                }
            }
        }
    }
}

/// The bytes read from `server`, 0 at its end; never resolves without one.
async fn answer(server: Option<&mut TcpStream>, into: &mut [u8]) -> usize {
    match server {
        Some(server) => server.read(into).await.unwrap_or(0),
        None => std::future::pending().await,
    }
}

/// An HTTP response as HTTP/1.1 without its `Connection: close`, so the client keeps the socket.
fn without_close(response: &[u8]) -> Vec<u8> {
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a whole response head");
    let head = std::str::from_utf8(&response[..end]).unwrap();
    assert!(
        head.to_ascii_lowercase().contains("content-length:"),
        "{head}"
    );
    let kept: Vec<String> = head
        .split("\r\n")
        .filter(|line| !line.to_ascii_lowercase().starts_with("connection:"))
        .map(|line| line.replacen("HTTP/1.0 ", "HTTP/1.1 ", 1))
        .collect();
    let mut out = kept.join("\r\n").into_bytes();
    out.extend_from_slice(&response[end..]);
    out
}

/// Logs one client read and takes the arm it triggers.
fn note(shared: &Shared, connection: usize, place: usize, bytes: &[u8]) -> Option<Cut> {
    let mut wire = shared.wire.lock().unwrap();
    wire.seen.push(Seen {
        connection,
        place,
        bytes: bytes.to_vec(),
    });
    let arm = wire.arm.as_mut().filter(|arm| holds(bytes, &arm.needle))?;
    let cut = arm.cut;
    arm.times -= 1;
    if arm.times == 0 {
        wire.arm = None;
    }
    Some(cut)
}

fn shown<T>(engine: Engine, r: &Result<T, ExecuteError>) -> String {
    match r {
        Ok(_) => "Ok".to_owned(),
        Err(e) => format!("{e:?} => {}", e.message_for(engine)),
    }
}

fn warns<T>(r: &Result<T, ExecuteError>) -> bool {
    matches!(r, Err(e) if e.write_unconfirmed())
}

/// Runs `text` and returns its last result; `run` stops at the first failure.
async fn last(s: &mut Session, text: &str) -> Result<Ran, ExecuteError> {
    let mut ran = within(text, run(s, text, Limits::default())).await;
    ran.pop().expect("the script has a statement")
}

/// Runs `text`'s first statement and drops its execute after 300 ms, unanswered.
async fn abandon(s: &mut Session, text: &str) {
    let mut script = s.script(text);
    let pending = within("next", script.next()).await.unwrap().unwrap();
    let ran = tokio::time::timeout(
        Duration::from_millis(300),
        pending.execute(Limits::default()),
    )
    .await;
    if let Ok(answer) = ran {
        panic!("{text} was answered: {:?}", answer.map(|_| ()));
    }
}

/// What the session says after the cut, in order: a settle, `next` as a new statement, a close.
async fn aftermath(engine: Engine, mut s: Session, next: &str) -> [Result<(), ExecuteError>; 3] {
    let settled = within("settle", s.settle()).await;
    let ran = last(&mut s, next).await.map(|_| ());
    let closed = within("close", s.close()).await;
    let after = [settled, ran, closed];
    for (step, r) in ["settle", "next", "close"].iter().zip(&after) {
        println!("  {step}: {}", shown(engine, r));
    }
    after
}

/// Prints one case, for a failed test's output.
fn record<T>(engine: Engine, case: &str, landed: bool, r: &Result<T, ExecuteError>) {
    println!(
        "{engine:?} | {case} | landed: {landed} | {}",
        shown(engine, r)
    );
}

/// `r` must be `AnswerLost` for `reason`, its text must warn, and nothing in `after` may warn
/// again. The warning is checked last, so a failure names whatever else is wrong first.
fn must_warn<T>(
    engine: Engine,
    r: &Result<T, ExecuteError>,
    reason: &str,
    open: bool,
    after: &[Result<(), ExecuteError>],
) {
    let Err(e) = r else {
        panic!("the cut write reported success");
    };
    let text = e.message_for(engine);
    assert!(text.contains(reason), "the reason is lost: {text}");
    for later in after {
        assert!(!warns(later), "told twice: {later:?}");
    }
    let ExecuteError::AnswerLost {
        reason: why,
        session_open,
        ..
    } = e
    else {
        panic!("MISSING WARNING: {e:?}");
    };
    assert!(why.contains(reason), "{why}");
    assert_eq!(*session_open, open, "whether the session is open");
    assert!(text.contains(WARNING), "{text}");
}

fn must_not_warn(results: &[&Result<(), ExecuteError>]) {
    for r in results {
        assert!(!warns(r), "a false warning: {r:?}");
    }
}

/// Exactly one of `after` must carry the warning, for a write whose caller had gone.
fn warned_once(after: &[Result<(), ExecuteError>]) {
    let warned = after.iter().filter(|r| warns(r)).count();
    assert_eq!(warned, 1, "MISSING WARNING, or told twice: {after:?}");
}
