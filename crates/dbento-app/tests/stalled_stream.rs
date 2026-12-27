//! A link that goes silent mid-result, with its socket open, still lets a Stop, a Close or a
//! new Run end the statement.
use crate::support::{
    fixture, here, init_tokio, my_spec, pg_spec, run_cmd, spec, until_event, wait_real,
};
use async_channel::Receiver;
use dbento_app::runner::{
    Command, CountFailed, Event, QUIET, Runner, RunnerSpec, RunnerTuning, StatementEnd, StopNews,
    StopReason, spawn_tuned,
};
use dbento_app::tab_model::{StopStage, TabModel};
use dbento_core::export::CountJob;
use dbento_core::{Engine, ExplainMode, explain_request};
use gpui_kit::{AppContext as _, TestAppContext};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// How soon a command must end a statement, whatever the link does.
const AT_ONCE: Duration = Duration::from_secs(5);
/// How long a test waits before it calls the runner deaf.
const DEAF: Duration = Duration::from_secs(20);
/// Room for the drain's cap, its cancel and the close behind them.
const SETTLED: Duration = Duration::from_secs(45);

const READ: &str = "SELECT repeat('x', 1000) FROM generate_series(1, 10000)";
const WRITE: &str =
    "INSERT INTO t SELECT repeat('x', 1000) FROM generate_series(1, 10000) RETURNING v";
/// Well inside the ten megabytes that both send.
const SOME: usize = 2_000_000;
/// A few rows of either, which arrive together and so make one batch.
const STEP: usize = 4_096;
/// Longer than the runner's `quiet`, so a queued command has been looked at.
const HEARD: Duration = Duration::from_millis(1_600);

/// What the relay still passes on.
#[derive(Default)]
struct Valve {
    /// The server's bytes left before it stalls; `usize::MAX` is open.
    left: AtomicUsize,
    /// Whether `left` ends with the next write, so that it can't arrive in two pieces.
    one_write: AtomicBool,
    stalled: AtomicBool,
    /// Every byte the server has sent.
    sent: AtomicUsize,
}

impl Valve {
    /// Takes room for `n` bytes and returns how many may pass.
    fn take(&self, n: usize) -> usize {
        let left = self.left.load(Ordering::SeqCst);
        if left == usize::MAX {
            self.sent.fetch_add(n, Ordering::SeqCst);
            return n;
        }
        let pass = n.min(left);
        self.sent.fetch_add(pass, Ordering::SeqCst);
        let one_write = self.one_write.load(Ordering::SeqCst);
        let after = if one_write { 0 } else { left - pass };
        self.left.store(after, Ordering::SeqCst);
        if pass < n {
            self.stalled.store(true, Ordering::SeqCst);
        }
        pass
    }
    fn is_stalled(&self) -> bool {
        self.stalled.load(Ordering::SeqCst)
    }
    async fn opened(&self) {
        while self.is_stalled() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// A TCP relay that can go silent both ways while every socket stays open, and pass everything on
/// again later. While stalled it also accepts and holds new connections, the cancel's among them.
struct Relay {
    port: u16,
    valve: Arc<Valve>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Relay {
    async fn to(host: String, port: u16) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap().port();
        let valve = Arc::new(Valve::default());
        valve.left.store(usize::MAX, Ordering::SeqCst);
        let tasks = Arc::new(Mutex::new(Vec::new()));
        let (v, pipes) = (Arc::clone(&valve), Arc::clone(&tasks));
        let accepting = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (host, v) = (host.clone(), Arc::clone(&v));
                pipes.lock().unwrap().push(tokio::spawn(async move {
                    v.opened().await;
                    let server = TcpStream::connect((host.as_str(), port)).await.unwrap();
                    let (from_client, to_client) = client.into_split();
                    let (from_server, to_server) = server.into_split();
                    tokio::join!(
                        answers(from_server, to_client, &v),
                        asks(from_client, to_server, &v)
                    );
                }));
            }
        });
        tasks.lock().unwrap().push(accepting);
        Relay {
            port: local,
            valve,
            tasks,
        }
    }

    /// Stalls once the server has sent `bytes` more.
    fn stall_after(&self, bytes: usize) {
        self.valve.one_write.store(false, Ordering::SeqCst);
        self.valve.left.store(bytes, Ordering::SeqCst);
    }

    fn stall_now(&self) {
        self.stall_after(0);
        self.valve.stalled.store(true, Ordering::SeqCst);
    }

    /// Passes on what was held and all that follows.
    fn resume(&self) {
        self.pass(usize::MAX);
    }

    /// Passes on `bytes` more at most, in one write, then stalls again.
    fn pass(&self, bytes: usize) {
        self.stall_after(bytes);
        self.valve.one_write.store(true, Ordering::SeqCst);
        self.valve.stalled.store(false, Ordering::SeqCst);
    }

    /// Drops every socket, as a connection that fails at last.
    fn cut(&self) {
        for task in self.tasks.lock().unwrap().drain(..) {
            task.abort();
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.cut();
    }
}

async fn answers(mut server: OwnedReadHalf, mut client: OwnedWriteHalf, valve: &Valve) {
    let mut chunk = [0; 8192];
    while let Ok(n @ 1..) = server.read(&mut chunk).await {
        let mut rest = &chunk[..n];
        while !rest.is_empty() {
            valve.opened().await;
            let (now, later) = rest.split_at(valve.take(rest.len()));
            if client.write_all(now).await.is_err() {
                return;
            }
            rest = later;
        }
    }
}

async fn asks(mut client: OwnedReadHalf, mut server: OwnedWriteHalf, valve: &Valve) {
    let mut chunk = [0; 8192];
    while let Ok(n @ 1..) = client.read(&mut chunk).await {
        valve.opened().await;
        if server.write_all(&chunk[..n]).await.is_err() {
            return;
        }
    }
}

/// A runner on a database with a table `t(v text)`, reached through a [`Relay`].
struct Link {
    db: dbento_testkit::PgDb,
    _dir: tempfile::TempDir,
    relay: Relay,
    r: Option<Runner>,
    ev: Receiver<Event>,
    cancel: dbento_core::CancelHandle,
    session_gen: u64,
}

async fn link(extra: &str, first_rows: u64) -> Link {
    link_that_reads_for(Duration::from_millis(500), extra, first_rows).await
}

/// [`link`] with `stop_reads` as the time a stopped write is read on for.
async fn link_that_reads_for(stop_reads: Duration, extra: &str, first_rows: u64) -> Link {
    let tuning = RunnerTuning {
        first_rows,
        stop_reads,
        ..RunnerTuning::default()
    };
    link_tuned(tuning, extra).await
}

/// A database with a table `t(v text)`, and a spec that reaches it through a [`Relay`].
async fn relayed(extra: &str) -> (dbento_testkit::PgDb, tempfile::TempDir, Relay, RunnerSpec) {
    let (db, dir, mut spec): (_, _, RunnerSpec) = pg_spec("").await;
    let relay = Relay::to(db.host().to_owned(), db.port()).await;
    let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
    let toml = db.connection_toml("pg", extra);
    assert!(toml.contains(&direct), "{toml}");
    let routed = format!("host = \"127.0.0.1\"\nport = {}\n", relay.port);
    let toml = format!("dbento = 1\n{}", toml.replace(&direct, &routed));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    spec.workspace = Arc::new(dbento_core::Workspace::open(dir.path()).unwrap());
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(v text)")
        .await
        .unwrap();
    (db, dir, relay, spec)
}

async fn link_tuned(tuning: RunnerTuning, extra: &str) -> Link {
    let (db, dir, relay, spec) = relayed(extra).await;
    let tuning = RunnerTuning {
        // No pause of these tests may end by itself.
        idle_complete: Duration::from_secs(600),
        ..tuning
    };
    let r = spawn_tuned(&here(), spec, tuning);
    let ev = r.events();
    r.send(run_cmd(0, "SELECT 1", None));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 0 })).await;
    let connected = seen.into_iter().find_map(|e| {
        if let Event::Connected {
            cancel,
            session_gen,
            ..
        } = e
        {
            Some((cancel, session_gen))
        } else {
            None
        }
    });
    let (cancel, session_gen) = connected.expect("a connect");
    Link {
        db,
        _dir: dir,
        relay,
        r: Some(r),
        ev,
        cancel,
        session_gen,
    }
}

/// What a wait saw besides its batches, and how long it took; `at` is None when the time ran out.
struct Waited {
    at: Option<Duration>,
    batches: usize,
    rows: usize,
    seen: Vec<String>,
}

impl Waited {
    fn saw(&self, what: &str) -> usize {
        self.seen.iter().filter(|e| e.contains(what)).count()
    }
}

/// What came before the runner had nothing left to do but wait.
#[derive(Default)]
struct Rest {
    batches: usize,
    rows: usize,
    paused: bool,
}

/// Returns once the runner waits for a batch, or has reported a pause. It refuses a Count at once
/// between batches and at a pause, and only after `QUIET` while it waits. The first may be slow
/// because the runner was busy; a second slow one was sent to a runner that waits. `pulls` sends a
/// Pull for each quick answer, which leads it out of a pause it no longer reports.
async fn waiting(r: &Runner, pulls: bool) -> Rest {
    static ASKED: AtomicU64 = AtomicU64::new(9_000);
    let ev = r.events();
    let mut rest = Rest::default();
    let mut slow = 0;
    let asking = async {
        while slow < 2 {
            let count_id = ASKED.fetch_add(1, Ordering::SeqCst);
            let (from, before) = (Instant::now(), rest.batches);
            r.send(Command::Count {
                count_id,
                session_gen: 0,
                job: CountJob::new("SELECT 1"),
            });
            loop {
                let e = ev.recv().await.expect("the runner lives");
                let ended = matches!(e, Event::RunDone { run_id: 1 });
                assert!(!ended, "the run ended instead of waiting");
                if let Event::Batch { batch, .. } = e {
                    rest.batches += 1;
                    rest.rows += batch.len();
                } else if matches!(e, Event::Paused { .. }) {
                    rest.paused = true;
                    return;
                } else if matches!(e, Event::CountDone { count_id: id, .. } if id == count_id) {
                    break;
                }
            }
            if from.elapsed() >= QUIET && rest.batches == before {
                slow += 1;
                continue;
            }
            slow = 0;
            if pulls {
                r.send(Command::Pull { run_id: 1 });
            }
        }
    };
    let asked = tokio::time::timeout(SETTLED, asking).await;
    asked.expect("the runner never waited for a batch");
    rest
}

/// Reads until the link has stalled inside the rows of run 1 and the runner waits for a batch that
/// never comes; returns the rows seen.
async fn stalled(r: &Runner, valve: &Valve) -> usize {
    let ev = r.events();
    let mut rows = 0;
    let reading = async {
        loop {
            match tokio::time::timeout(Duration::from_millis(500), ev.recv()).await {
                Ok(e) => {
                    let e = e.expect("the runner lives");
                    let ended = matches!(e, Event::StatementDone { .. } if rows > 0);
                    assert!(!ended, "{e:?}");
                    if let Event::Batch { batch, .. } = e {
                        rows += batch.len();
                    }
                }
                Err(_) if rows > 0 && valve.is_stalled() => return,
                Err(_) => {}
            }
        }
    };
    let stalls = tokio::time::timeout(SETTLED, reading).await;
    stalls.expect("the link never stalled");
    rows + waiting(r, false).await.rows
}

/// Reads events until `done` accepts one, or the channel closes when `done` is None.
async fn wait_on(
    ev: &Receiver<Event>,
    limit: Duration,
    done: Option<fn(&Event) -> bool>,
) -> Waited {
    let from = Instant::now();
    let (mut seen, mut batches, mut rows) = (Vec::new(), 0, 0);
    let at = tokio::time::timeout(limit, async {
        while let Ok(e) = ev.recv().await {
            let hit = done.is_some_and(|done| done(&e));
            if let Event::Batch { batch, .. } = &e {
                batches += 1;
                rows += batch.len();
            } else {
                seen.push(format!("{:.1}s {e:?}", from.elapsed().as_secs_f32()));
            }
            if hit {
                return;
            }
        }
    })
    .await;
    Waited {
        at: at.ok().map(|()| from.elapsed()),
        batches,
        rows,
        seen,
    }
}

impl Link {
    fn send(&self, command: Command) {
        self.runner().send(command);
    }
    /// The tab's Stop of an executing statement: the command, then the cancel.
    fn stop(&self) {
        self.send(Command::Stop { run_id: 1 });
        self.cancel.cancel();
    }

    fn runner(&self) -> &Runner {
        self.r.as_ref().expect("the runner")
    }

    /// Starts `sql` and returns once the link has stalled inside its rows and the runner waits for
    /// a batch that never comes.
    async fn stalled_in(&self, sql: &str) {
        self.relay.stall_after(SOME);
        self.send(run_cmd(1, sql, None));
        let rows = stalled(self.runner(), &self.relay.valve).await;
        assert!(rows > 0 && rows < 10_000, "{rows} rows before the stall");
        eprintln!("stalled after {rows} rows");
    }

    /// Starts `sql` and lets a few rows through at a time until `batches` batches are out, so the
    /// runner waits for exactly the next one.
    async fn stalled_behind(&self, batches: usize, sql: &str) {
        self.relay.stall_after(STEP);
        self.send(run_cmd(1, sql, None));
        let mut out = 0;
        let stepping = async {
            loop {
                let rest = waiting(self.runner(), false).await;
                assert!(!rest.paused, "paused after {out} batches");
                out += rest.batches;
                if out >= batches {
                    return;
                }
                self.relay.pass(STEP);
            }
        };
        let stepped = tokio::time::timeout(SETTLED, stepping).await;
        stepped.expect("the batches never came");
        assert_eq!(out, batches, "one batch a step");
    }

    /// Starts `sql`, waits for its first pause and only then stalls the link.
    async fn stalled_at_the_pause_of(&self, sql: &str) {
        self.send(run_cmd(1, sql, None));
        until_event(&self.ev, |e| matches!(e, Event::Paused { .. })).await;
        self.relay.stall_now();
    }

    /// [`wait_on`] this link's events.
    async fn wait(&self, limit: Duration, done: Option<fn(&Event) -> bool>) -> Waited {
        wait_on(&self.ev, limit, done).await
    }

    /// Waits for `done` as [`Self::wait`] does. When it never comes, fails the connection to show
    /// what was held up, then fails the test.
    async fn must_end(&self, what: &str, done: Option<fn(&Event) -> bool>) -> Waited {
        let waited = self.wait(DEAF, done).await;
        eprintln!("{what}: {:?} {:?}", waited.at, waited.seen);
        if waited.at.is_none() {
            self.relay.cut();
            let after = self.wait(SETTLED, done).await;
            eprintln!("{what}, once the connection failed: {:?}", after.seen);
        }
        assert!(
            waited.at.is_some_and(|at| at < AT_ONCE),
            "{what}: not within {AT_ONCE:?}: {:?}",
            waited.seen
        );
        waited
    }
}

fn statement_done(e: &Event) -> bool {
    matches!(e, Event::StatementDone { .. })
}
fn run_done(e: &Event) -> bool {
    matches!(e, Event::RunDone { run_id: 1 })
}
fn overdue(e: &Event) -> bool {
    matches!(
        e,
        Event::AfterStop {
            news: StopNews::Overdue { .. },
            ..
        }
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn two_stops_end_a_stalled_read() {
    let l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.stop();
    tokio::time::sleep(Duration::from_secs(1)).await;
    l.stop();
    l.must_end("read, two Stops", Some(statement_done)).await;
}

/// The write streams when the first Stop comes, so nothing has told the runner of it yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_a_write_stalled_in_its_rows_is_answered() {
    let l = link("", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.stop();
    l.must_end("write stalled in its rows, first Stop", Some(overdue))
        .await;
}

/// The first Stop is read at the pause, so the runner can say that the write takes long.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_stop_ends_a_stalled_write_after_its_overdue_news() {
    let l = link("", 1).await;
    l.stalled_at_the_pause_of(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Stop { run_id: 1 });
    let news = l.wait(DEAF, Some(overdue)).await;
    assert!(news.at.is_some(), "{:?}", news.seen);
    l.stop();
    l.must_end("write, second Stop after the news", Some(statement_done))
        .await;
}

/// The write has not reached its pause, so the tab tells of it as of any executing statement. The
/// first Stop alone promises nothing; the second is warned of before it ends the write.
#[gpui_kit::test]
fn the_tab_warns_before_a_second_stop_ends_a_write_stalled_in_its_rows(cx: &mut TestAppContext) {
    init_tokio(cx);
    let rt = cx.update(|cx| dbento_app::tokio_bridge::handle(cx));
    let _enter = rt.enter();
    let (_db, _dir, relay, spec) = rt.block_on(relayed(""));
    let tuning = RunnerTuning {
        first_rows: u64::MAX,
        stop_reads: Duration::from_millis(500),
        ..RunnerTuning::default()
    };
    let m = cx.new(|_| TabModel::with_tuning(spec, tuning));
    m.update(cx, |m, cx| m.run("SELECT 1".into(), cx));
    wait_real(cx, "the connect", |cx| m.read_with(cx, |m, _| !m.running()));
    relay.stall_after(SOME);
    m.update(cx, |m, cx| {
        m.set_max_rows(None);
        m.run(format!("BEGIN; {WRITE}"), cx);
    });
    wait_real(cx, "the stall", |_| relay.valve.is_stalled());
    m.update(cx, |m, _| {
        assert_eq!(m.paused(), None);
        m.cancel();
        assert_eq!(m.stop_stage(1), None, "nothing is known yet");
    });
    let told = StopStage::Overdue {
        open: true,
        certain: true,
    };
    wait_real(cx, "the warning", |cx| {
        m.read_with(cx, |m, _| m.stop_stage(1) == Some(told))
    });
    m.update(cx, |m, _| {
        assert!(m.running(), "one Stop leaves the write alone");
        assert_eq!(m.stop_stage(0), None, "only the write is told of");
        m.cancel();
    });
    wait_real(cx, "the write's end", |cx| {
        m.read_with(cx, |m, _| m.results()[1].store.end().is_some())
    });
    m.read_with(cx, |m, _| assert_eq!(m.stop_stage(1), None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_ends_a_stalled_read() {
    let l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.cancel.cancel();
    l.send(Command::Close);
    l.must_end("read, Close", None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_runner_ends_a_stalled_read() {
    let mut l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.r = None;
    l.must_end("read, runner dropped", None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_ends_a_stalled_read() {
    let l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.cancel.cancel();
    l.send(run_cmd(2, "SELECT 2", None));
    l.must_end("read, new Run", Some(statement_done)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explain_ends_a_stalled_read() {
    let l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.cancel.cancel();
    l.send(Command::Explain {
        run_id: 2,
        request: explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap(),
        confirm_writes: false,
    });
    l.must_end("read, Explain", Some(statement_done)).await;
}

/// A pause hears its commands, so a cut there shows what settling costs on a silent link.
async fn cut_at_a_pause(
    what: &str,
    extra: &str,
    sql: &str,
    command: Command,
    done: Option<fn(&Event) -> bool>,
) {
    let l = link(extra, 1).await;
    l.stalled_at_the_pause_of(sql).await;
    l.send(command);
    let waited = l.wait(SETTLED, done).await;
    eprintln!("{what}: {:?} {:?}", waited.at, waited.seen);
    assert!(waited.at.is_some(), "{what}: {:?}", waited.seen);
    drop(l.db);
}

#[tokio::test(flavor = "multi_thread")]
async fn settling_a_stopped_read_on_a_silent_link_ends() {
    let stop = Command::Stop { run_id: 1 };
    cut_at_a_pause("settle, read", "", READ, stop, Some(run_done)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn settling_a_stopped_read_only_read_on_a_silent_link_ends() {
    let stop = Command::Stop { run_id: 1 };
    let extra = "read_only = true";
    cut_at_a_pause("settle, read-only", extra, READ, stop, Some(run_done)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn settling_a_cut_write_on_a_silent_link_ends() {
    let sql = format!("BEGIN; {WRITE}");
    let run = run_cmd(2, "SELECT 2", None);
    cut_at_a_pause("settle, write", "", &sql, run, Some(run_done)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_cut_read_on_a_silent_link_ends() {
    cut_at_a_pause("close, read", "", READ, Command::Close, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_a_cut_write_on_a_silent_link_ends() {
    let sql = format!("BEGIN; {WRITE}");
    cut_at_a_pause("close, write", "", &sql, Command::Close, None).await;
}

/// Whether `e` ends run 1's statement as the user's own stop.
fn stopped(e: &Event) -> bool {
    let user = StopReason::User;
    matches!(e, Event::StatementDone { end: StatementEnd::Stopped { reason, .. }, .. } if *reason == user)
}
fn closed(e: &Event) -> bool {
    let closed = StopReason::Closed;
    matches!(e, Event::StatementDone { end: StatementEnd::Stopped { reason, .. }, .. } if *reason == closed)
}

/// An autocommit write has no overdue news, so its age alone lets a further Stop end it. Neither
/// one Stop nor a double click may.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_second_stop_ends_a_stalled_autocommit_write() {
    let l = link_that_reads_for(Duration::from_secs(3), "", u64::MAX).await;
    l.stalled_in(WRITE).await;
    l.stop();
    l.stop();
    let early = l.wait(Duration::from_secs(4), Some(statement_done)).await;
    assert!(early.at.is_none(), "{:?}", early.seen);
    assert_eq!(early.saw("Overdue"), 0, "{:?}", early.seen);
    l.stop();
    l.must_end("autocommit write, late Stop", Some(stopped))
        .await;
}

/// The time counts from the Stop: from when the runner looked at it, `quiet` later, the news would
/// come after 9 s.
#[tokio::test(flavor = "multi_thread")]
async fn the_overdue_news_counts_from_the_stop() {
    let tuning = RunnerTuning {
        first_rows: u64::MAX,
        stop_reads: Duration::from_secs(5),
        quiet: Duration::from_secs(4),
        ..RunnerTuning::default()
    };
    let l = link_tuned(tuning, "").await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.stop();
    let news = l.wait(DEAF, Some(overdue)).await;
    let at = news.at.expect("the news");
    let span = Duration::from_millis(4_900)..Duration::from_millis(8_500);
    assert!(span.contains(&at), "{at:?}");
}

/// The Stops queue behind the Commit, yet the first brings the news and the second ends the
/// write, whose Commit is then refused.
#[tokio::test(flavor = "multi_thread")]
async fn two_stops_behind_a_commit_end_a_stalled_write() {
    let l = link("", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Commit);
    l.stop();
    l.must_end("Commit, first Stop", Some(overdue)).await;
    l.stop();
    l.must_end("Commit, second Stop", Some(stopped)).await;
    let rest = l.wait(SETTLED, Some(run_done)).await;
    assert!(rest.at.is_some(), "{:?}", rest.seen);
    assert_eq!(rest.saw("TransactionFailed"), 1, "{:?}", rest.seen);
}

/// Without an open block no news comes, so the first Stop's age is what counts.
#[tokio::test(flavor = "multi_thread")]
async fn two_stops_behind_a_commit_end_a_stalled_autocommit_write() {
    let l = link("", u64::MAX).await;
    l.stalled_in(WRITE).await;
    l.send(Command::Commit);
    l.stop();
    tokio::time::sleep(HEARD).await;
    l.stop();
    l.must_end("autocommit, Commit, two Stops", Some(stopped))
        .await;
    let rest = l.wait(SETTLED, Some(run_done)).await;
    assert!(rest.at.is_some(), "{:?}", rest.seen);
    assert_eq!(rest.saw("TransactionFailed"), 1, "{:?}", rest.seen);
}

/// The block is unwanted, so a further Stop needs neither the news nor an age.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_stop_behind_a_rollback_ends_a_stalled_write_at_once() {
    let l = link_that_reads_for(Duration::from_secs(60), "", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Rollback);
    l.stop();
    let one = l.wait(Duration::from_secs(3), Some(statement_done)).await;
    assert!(one.at.is_none(), "{:?}", one.seen);
    l.stop();
    l.must_end("Rollback, two Stops", Some(stopped)).await;
}

/// Closing behind a Commit gives the write its reading time in silence before it is given up.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_behind_a_commit_waits_before_it_ends_a_stalled_write() {
    let l = link_that_reads_for(Duration::from_secs(3), "", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Commit);
    l.send(Command::Close);
    let end = l.must_end("Commit, Close", Some(closed)).await;
    assert!(end.at >= Some(Duration::from_millis(2_900)), "{:?}", end.at);
}

/// As a Close does; no view is left to hear of the end, so only the runner's own is seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_runner_behind_a_commit_ends_a_stalled_write() {
    let mut l = link("", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Commit);
    l.r = None;
    let end = l.wait(SETTLED, None).await;
    assert!(end.at.is_some(), "{:?}", end.seen);
}

/// Sends `then` behind a Commit of a stalled write, lets the link go on after the runner has had
/// time to look, and returns what followed once `done` or the runner's end is seen.
async fn commit_through_a_stall(
    then: impl FnOnce(&mut Link),
    done: Option<fn(&Event) -> bool>,
) -> Waited {
    let mut l = link_that_reads_for(Duration::from_secs(6), "", u64::MAX).await;
    l.stalled_in(&format!("BEGIN; {WRITE}")).await;
    l.send(Command::Commit);
    then(&mut l);
    tokio::time::sleep(HEARD).await;
    l.relay.resume();
    let rest = l.wait(SETTLED, done).await;
    assert!(rest.at.is_some(), "{:?}", rest.seen);
    let saved = l.db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(saved.as_deref(), Some("10000"), "{:?}", rest.seen);
    rest
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_behind_a_commit_does_not_discard_it() {
    commit_through_a_stall(|l| l.send(Command::Close), None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_runner_behind_a_commit_does_not_discard_it() {
    commit_through_a_stall(|l| l.r = None, None).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_behind_a_commit_waits_for_a_stalled_write() {
    let run = |l: &mut Link| l.send(run_cmd(2, "SELECT 2", None));
    let second = |e: &Event| matches!(e, Event::RunDone { run_id: 2 });
    let rest = commit_through_a_stall(run, Some(second)).await;
    assert_eq!(rest.saw("Stopped"), 0, "{:?}", rest.seen);
}

/// A block with an update and a read that has paused, on a link that then went silent.
async fn paused_read_in_a_block(stop_reads: Duration) -> Link {
    let l = link_that_reads_for(stop_reads, "", 1).await;
    let admin = l.db.admin().await;
    let one = "CREATE TABLE u(v text); INSERT INTO u VALUES ('old')";
    admin.batch_execute(one).await.unwrap();
    l.relay.stall_after(STEP);
    let sql = format!("BEGIN; UPDATE u SET v = 'new' WHERE v = 'old'; {READ}");
    l.send(run_cmd(1, &sql, None));
    let stepping = async {
        while !waiting(l.runner(), false).await.paused {
            l.relay.pass(STEP);
        }
    };
    let paused = tokio::time::timeout(SETTLED, stepping).await;
    paused.expect("the read never paused");
    l.relay.stall_now();
    l
}

/// [`paused_read_in_a_block`] pulled past its pause, so the runner waits for the next batch.
async fn silent_read_in_a_block(stop_reads: Duration) -> Link {
    let l = paused_read_in_a_block(stop_reads).await;
    // The batch read ahead goes out for a Pull, so the next one is what is waited for.
    let pulled = waiting(l.runner(), true).await;
    assert!(pulled.batches > 0, "the batch read ahead never came");
    l
}

impl Link {
    async fn value(&self) -> Option<String> {
        self.db.scalar("SELECT v FROM u").await
    }
}

fn idle(e: &Event) -> bool {
    matches!(e, Event::Transaction { state, .. } if *state == dbento_core::TxnState::Idle)
}

/// Cutting the read would settle a silent link, and past the drain's ten seconds that costs the
/// block whose work the Commit asks to keep.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_waits_for_a_silent_read_and_saves_its_block() {
    let l = silent_read_in_a_block(Duration::from_secs(10)).await;
    l.send(Command::Commit);
    let silent = l.wait(Duration::from_secs(13), None).await;
    l.relay.resume();
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(
        l.value().await.as_deref(),
        Some("new"),
        "{:?} {:?}",
        silent.seen,
        rest.seen
    );
    assert_eq!(silent.saw("StatementDone"), 0, "{:?}", silent.seen);
    assert_eq!(rest.saw("TransactionFailed"), 0, "{:?}", rest.seen);
}

/// Sent right behind the Pull, the Commit is there when the batch has gone out and nothing tells
/// yet that no other follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_between_the_last_batch_and_the_silence_waits_too() {
    let l = paused_read_in_a_block(Duration::from_secs(10)).await;
    l.send(Command::Pull { run_id: 1 });
    l.send(Command::Commit);
    let silent = l.wait(HEARD, Some(statement_done)).await;
    assert!(silent.at.is_none(), "{:?}", silent.seen);
    assert_eq!(silent.batches, 1, "the pulled one");
    l.relay.resume();
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(l.value().await.as_deref(), Some("new"), "{:?}", rest.seen);
}

/// A Commit right behind a Pull ends a live read at the next pause at the latest.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_between_batches_of_a_live_read_stops_it() {
    let l = paused_read_in_a_block(Duration::from_secs(10)).await;
    l.relay.resume();
    l.send(Command::Pull { run_id: 1 });
    l.send(Command::Commit);
    let end = l.must_end("live read, Commit", Some(stopped)).await;
    assert!(end.batches <= 2, "{} batches", end.batches);
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(l.value().await.as_deref(), Some("new"), "{:?}", rest.seen);
}

/// Nothing pauses this read, so only the Commit can end it short of its 100,000 rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_during_a_long_live_read_takes_effect_at_the_next_batch() {
    let tuning = RunnerTuning {
        first_rows: u64::MAX,
        // Few batches fit between the runner and this test, so those that follow can be counted.
        events_capacity: 1,
        ..RunnerTuning::default()
    };
    let l = link_tuned(tuning, "").await;
    let admin = l.db.admin().await;
    let one = "CREATE TABLE u(v text); INSERT INTO u VALUES ('old')";
    admin.batch_execute(one).await.unwrap();
    let read = "SELECT repeat('x', 100) FROM generate_series(1, 100000)";
    let sql = format!("BEGIN; UPDATE u SET v = 'new' WHERE v = 'old'; {read}");
    l.send(run_cmd(1, &sql, None));
    let batch = |e: &Event| matches!(e, Event::Batch { .. });
    let first = l.wait(DEAF, Some(batch)).await;
    assert!(first.at.is_some(), "{:?}", first.seen);
    l.send(Command::Commit);
    let end = l.must_end("long live read, Commit", Some(stopped)).await;
    assert!(end.batches <= 4, "{} batches", end.batches);
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(l.value().await.as_deref(), Some("new"), "{:?}", rest.seen);
}

/// At a pause nothing is being waited for, so the Commit stops the read without another batch.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_at_a_pause_stops_the_read_at_once() {
    let l = paused_read_in_a_block(Duration::from_secs(10)).await;
    l.relay.resume();
    l.send(Command::Commit);
    let end = l.must_end("paused read, Commit", Some(stopped)).await;
    assert_eq!(end.batches, 0, "the batch read ahead is dropped");
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(l.value().await.as_deref(), Some("new"), "{:?}", rest.seen);
}

/// The Commit is refused with the session that is lost, before anything reads as committed.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_behind_a_commit_ends_a_dead_read_and_refuses_the_commit() {
    let l = silent_read_in_a_block(Duration::from_secs(10)).await;
    l.send(Command::Commit);
    l.send(Command::Stop { run_id: 1 });
    l.must_end("read in a block, Commit, Stop", Some(stopped))
        .await;
    let rest = l.wait(SETTLED, Some(run_done)).await;
    eprintln!("Commit behind a stopped read: {:?}", rest.seen);
    assert!(rest.at.is_some(), "{:?}", rest.seen);
    let at = |what: &str| rest.seen.iter().position(|e| e.contains(what));
    let refused = at("TransactionLost").or(at("TransactionFailed"));
    let told = refused.expect("the loss is told");
    assert!(
        at("state: Idle").is_none_or(|idle| told < idle),
        "{:?}",
        rest.seen
    );
    assert_eq!(l.value().await.as_deref(), Some("old"));
}

/// On a link that comes back the settle keeps the block, and the Commit then runs for real.
#[tokio::test(flavor = "multi_thread")]
async fn a_commit_runs_once_the_read_stopped_behind_it_has_settled() {
    let l = silent_read_in_a_block(Duration::from_secs(10)).await;
    l.send(Command::Commit);
    l.send(Command::Stop { run_id: 1 });
    l.must_end("read in a block, Commit, Stop", Some(stopped))
        .await;
    assert_eq!(l.value().await.as_deref(), Some("old"));
    l.relay.resume();
    let rest = l.wait(SETTLED, Some(idle)).await;
    assert_eq!(l.value().await.as_deref(), Some("new"), "{:?}", rest.seen);
}

/// What is sent behind that Commit keeps its place, and leaving does not discard it.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_overtakes_a_commit_that_waits_for_a_silent_read() {
    let run: fn(&mut Link) = |l| l.send(run_cmd(2, "SELECT 2", None));
    let close: fn(&mut Link) = |l| l.send(Command::Close);
    let gone: fn(&mut Link) = |l| l.r = None;
    for (what, then) in [("Run", run), ("Close", close), ("dropped", gone)] {
        let mut l = silent_read_in_a_block(Duration::from_secs(10)).await;
        l.send(Command::Commit);
        then(&mut l);
        let silent = l.wait(HEARD, Some(statement_done)).await;
        assert!(silent.at.is_none(), "{what}: {:?}", silent.seen);
        l.relay.resume();
        let second = |e: &Event| matches!(e, Event::RunDone { run_id: 2 });
        let done: Option<fn(&Event) -> bool> = if what == "Run" { Some(second) } else { None };
        let rest = l.wait(SETTLED, done).await;
        assert!(rest.at.is_some(), "{what}: {:?}", rest.seen);
        assert_eq!(
            l.value().await.as_deref(),
            Some("new"),
            "{what}: {:?}",
            rest.seen
        );
    }
}

/// Neither asks to keep the block, so both end the read as they do elsewhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_or_a_close_ends_a_silent_read_in_a_block() {
    for command in [Command::Rollback, Command::Close] {
        let l = silent_read_in_a_block(Duration::from_secs(10)).await;
        l.send(command);
        l.must_end("read in a block", Some(statement_done)).await;
    }
}

/// The first two batches go out before a pause, so the third is the one read ahead of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_a_read_stalled_ahead_of_its_pause() {
    let l = link("", 1).await;
    l.stalled_behind(2, READ).await;
    l.stop();
    l.must_end("read ahead, Stop", Some(stopped)).await;
}

/// A Stop noted while reading ahead leaves nothing that would end a pause, so none may follow.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_stopped_ahead_of_its_pause_does_not_pause() {
    let l = link_that_reads_for(Duration::from_secs(30), "", 1).await;
    l.stalled_behind(2, &format!("BEGIN; {WRITE}")).await;
    l.send(Command::Stop { run_id: 1 });
    tokio::time::sleep(HEARD).await;
    l.relay.resume();
    let end = l.must_end("write stopped ahead", Some(run_done)).await;
    assert_eq!(end.saw("Paused"), 0, "{:?}", end.seen);
    assert_eq!(end.saw("Dropped"), 1, "{:?}", end.seen);
}

/// The Pull is looked at while the second batch waits and must still release the third.
#[tokio::test(flavor = "multi_thread")]
async fn a_pull_during_a_slow_batch_keeps_its_credit() {
    let l = link("", 1).await;
    l.stalled_behind(1, READ).await;
    l.send(Command::Pull { run_id: 1 });
    tokio::time::sleep(HEARD).await;
    l.relay.resume();
    let paused = |e: &Event| matches!(e, Event::Paused { .. });
    let rest = l.must_end("Pull while a batch waits", Some(paused)).await;
    assert_eq!(rest.batches, 2, "the second batch and the pulled one");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silence_with_only_a_pull_queued_loses_no_rows() {
    let l = link("", u64::MAX).await;
    l.relay.stall_after(SOME);
    l.send(run_cmd(1, READ, None));
    let before = stalled(l.runner(), &l.relay.valve).await;
    l.send(Command::Pull { run_id: 1 });
    tokio::time::sleep(2 * HEARD).await;
    l.relay.resume();
    let rest = l.must_end("a silence", Some(run_done)).await;
    assert_eq!(before + rest.rows, 10_000);
    assert_eq!(rest.saw("Complete"), 1, "{:?}", rest.seen);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_is_refused_while_a_read_is_stalled() {
    let l = link("", u64::MAX).await;
    l.stalled_in(READ).await;
    l.send(Command::Count {
        count_id: 7,
        session_gen: l.session_gen,
        job: CountJob::new("SELECT 1"),
    });
    let busy = |e: &Event| {
        matches!(
            e,
            Event::CountDone {
                count_id: 7,
                result: Err(CountFailed::Busy)
            }
        )
    };
    l.must_end("Count", Some(busy)).await;
    l.relay.resume();
    let rest = l.must_end("the read goes on", Some(run_done)).await;
    assert_eq!(rest.saw("Complete"), 1, "{:?}", rest.seen);
}

/// Stops run 1 of `r` without a cancel, so only the cut itself ends the wait, then checks that
/// `next` answers `rows` rows on whatever session is left.
async fn cut_then_run(what: &str, r: &Runner, resume: impl FnOnce(), next: &str, rows: usize) {
    let ev = r.events();
    r.send(Command::Stop { run_id: 1 });
    let cut = wait_on(&ev, AT_ONCE, Some(stopped)).await;
    assert!(cut.at.is_some(), "{what}: never cut: {:?}", cut.seen);
    resume();
    let settled = wait_on(&ev, SETTLED, Some(run_done)).await;
    assert!(settled.at.is_some(), "{what}: {:?}", settled.seen);
    r.send(run_cmd(2, next, None));
    let second = |e: &Event| matches!(e, Event::RunDone { run_id: 2 });
    let after = wait_on(&ev, SETTLED, Some(second)).await;
    let session = if after.saw("Connected") + settled.saw("Disconnected") == 0 {
        "kept"
    } else {
        "reopened"
    };
    eprintln!(
        "{what}: cut after {:?}, settled in {:?}, session {session}",
        cut.at, settled.at
    );
    assert_eq!(after.rows, rows, "{what}: {:?}", after.seen);
    assert_eq!(after.saw("Complete"), 1, "{what}: {:?}", after.seen);
    assert_eq!(settled.saw("SettleFailed"), 0, "{what}: {:?}", settled.seen);
}

fn unpaused() -> RunnerTuning {
    RunnerTuning {
        first_rows: u64::MAX,
        ..RunnerTuning::default()
    }
}

/// `spec` with its one connection's `address` replaced by the relay's.
fn rerouted(dir: &tempfile::TempDir, mut spec: RunnerSpec, address: &str, to: &str) -> RunnerSpec {
    let file = dir.path().join("dbento.toml");
    let toml = std::fs::read_to_string(&file).unwrap();
    assert!(toml.contains(address), "{address} in {toml}");
    std::fs::write(&file, toml.replace(address, to)).unwrap();
    spec.workspace = Arc::new(dbento_core::Workspace::open(dir.path()).unwrap());
    spec
}

/// Runs `sql` whole once to learn its size, stalls a second run after `share` hundredths of it,
/// cuts that one mid-wait and runs `sql` whole again.
async fn a_cut_leaves_the_next_run_whole(
    what: &str,
    spec: RunnerSpec,
    relay: Relay,
    sql: &str,
    share: usize,
) {
    let r = spawn_tuned(&here(), spec, unpaused());
    let ev = r.events();
    r.send(Command::Connect);
    let up = |e: &Event| matches!(e, Event::Connected { .. });
    let connected = wait_on(&ev, SETTLED, Some(up)).await;
    assert!(connected.at.is_some(), "{what}: {:?}", connected.seen);
    let before = relay.valve.sent.load(Ordering::SeqCst);
    r.send(run_cmd(3, sql, None));
    let first = |e: &Event| matches!(e, Event::RunDone { run_id: 3 });
    let whole = wait_on(&ev, SETTLED, Some(first)).await;
    assert_eq!(whole.saw("Complete"), 1, "{what}: {:?}", whole.seen);
    let size = relay.valve.sent.load(Ordering::SeqCst) - before;
    relay.stall_after(size / 100 * share);
    r.send(run_cmd(1, sql, None));
    let rows = stalled(&r, &relay.valve).await;
    assert!(rows > 0 && rows < whole.rows, "{what}: {rows} rows");
    cut_then_run(what, &r, || relay.resume(), sql, whole.rows).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_postgres_read_cut_mid_wait_leaves_the_next_run_whole() {
    let (db, dir, spec) = pg_spec("").await;
    let relay = Relay::to(db.host().to_owned(), db.port()).await;
    let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
    let routed = format!("host = \"127.0.0.1\"\nport = {}\n", relay.port);
    let spec = rerouted(&dir, spec, &direct, &routed);
    a_cut_leaves_the_next_run_whole("postgres", spec, relay, READ, 50).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_read_cut_mid_wait_leaves_the_next_run_whole() {
    let sql = "SELECT REPEAT('x', 1000) FROM information_schema.collations a \
               CROSS JOIN information_schema.collations b LIMIT 10000";
    for (label, db) in dbento_testkit::my_matrix().await {
        let (dir, spec) = my_spec(&db, "");
        let relay = Relay::to(db.host().to_owned(), db.port()).await;
        let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
        let routed = format!("host = \"127.0.0.1\"\nport = {}\n", relay.port);
        let spec = rerouted(&dir, spec, &direct, &routed);
        a_cut_leaves_the_next_run_whole(&label, spec, relay, sql, 50).await;
    }
}

/// The host and port of an `http://host:port` address.
#[cfg(any(feature = "libsql", feature = "s3"))]
fn http_address(url: &str) -> (String, u16) {
    let (host, port) = url.trim_start_matches("http://").rsplit_once(':').unwrap();
    (host.to_owned(), port.trim_end_matches('/').parse().unwrap())
}

#[cfg(feature = "libsql")]
#[tokio::test(flavor = "multi_thread")]
async fn a_libsql_read_cut_mid_wait_leaves_the_next_run_whole() {
    let server = dbento_testkit::libsql_server().await;
    let (dir, spec) = crate::support::libsql_spec(&server);
    let (host, port) = http_address(server.url());
    let relay = Relay::to(host, port).await;
    let routed = format!("http://127.0.0.1:{}", relay.port);
    let spec = rerouted(&dir, spec, server.url(), &routed);
    let sql = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5000) \
               SELECT x, printf('%01000d', x) FROM c";
    a_cut_leaves_the_next_run_whole("libsql", spec, relay, sql, 60).await;
}

#[cfg(feature = "surrealdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_surrealdb_read_cut_mid_wait_leaves_the_next_run_whole() {
    let db = dbento_testkit::surreal_db().await;
    db.admin("CREATE |big:5000| SET v = string::repeat('x', 1000) RETURN NONE")
        .await;
    let relay = Relay::to(db.host().to_owned(), db.port()).await;
    let (_dir, spec) = crate::runner_surreal::sr_spec_at(&db, relay.port, ("ro", "root"), "");
    a_cut_leaves_the_next_run_whole("surrealdb", spec, relay, "SELECT * FROM big", 60).await;
}

/// The first page holds more than one batch, so rows are out before the next page stalls.
#[cfg(feature = "mongodb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_mongodb_read_cut_mid_wait_leaves_the_next_run_whole() {
    let db = dbento_testkit::mongo_db().await;
    let docs: Vec<String> = (0..4_000)
        .map(|i| format!("{{ _id: {i}, v: \"{}\" }}", "x".repeat(1_000)))
        .collect();
    let (_seed, spec) = crate::support::mongo_spec(&db, "");
    let seeding = spawn_tuned(&here(), spec, unpaused());
    let insert = format!("db.stalled.insertMany([{}])", docs.join(", "));
    seeding.send(run_cmd(0, &insert, None));
    let seeded = |e: &Event| matches!(e, Event::RunDone { .. });
    let seen = wait_on(&seeding.events(), SETTLED, Some(seeded)).await;
    assert_eq!(seen.saw("Complete"), 1, "{:?}", seen.seen);
    let (dir, spec) = crate::support::mongo_spec(&db, "");
    let relay = Relay::to(db.host().to_owned(), db.port()).await;
    let direct = format!("{}:{}", db.host(), db.port());
    let spec = rerouted(&dir, spec, &direct, &format!("127.0.0.1:{}", relay.port));
    let sql = "db.stalled.find({}).batchSize(1500)";
    a_cut_leaves_the_next_run_whole("mongodb", spec, relay, sql, 60).await;
}

/// Three pages of keys: the stall falls in the last, once the first two filled a batch.
#[cfg(feature = "s3")]
#[tokio::test(flavor = "multi_thread")]
async fn an_s3_listing_cut_mid_wait_leaves_the_next_run_whole() {
    let s3 = dbento_testkit::s3_moto().await;
    s3.seed_paged().await;
    let (dir, spec) = crate::support::s3_spec(&s3, "");
    let (host, port) = http_address(s3.endpoint());
    let relay = Relay::to(host, port).await;
    let routed = format!("http://127.0.0.1:{}", relay.port);
    let spec = rerouted(&dir, spec, s3.endpoint(), &routed);
    let sql = format!("ls -r 's3://{}/many/'", s3.bucket());
    a_cut_leaves_the_next_run_whole("s3", spec, relay, &sql, 90).await;
}

/// Answers DynamoDB's calls: the table `paged` has a first page that fills the driver's buffer
/// and a second that never comes, any other has three items.
#[cfg(feature = "dynamodb")]
async fn silent_second_page() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let page = |items: usize, next: &str| {
        let item = format!("{{\"v\":{{\"S\":\"{}\"}}}}", "x".repeat(5_000));
        format!("{{\"Items\":[{}]{next}}}", vec![item; items].join(","))
    };
    let first = Arc::new(page(2_000, ",\"NextToken\":\"more\""));
    let few = Arc::new(page(3, ""));
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let (first, few) = (Arc::clone(&first), Arc::clone(&few));
            tokio::spawn(async move {
                let mut asked = Vec::new();
                // One request a connection, whole once its body's closing brace is in.
                while !asked.ends_with(b"}") {
                    if tcp.read_buf(&mut asked).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let asked = String::from_utf8_lossy(&asked);
                let body = if asked.contains("\"NextToken\"") {
                    std::future::pending().await
                } else if asked.contains("paged") {
                    first.as_str()
                } else if asked.contains("\"Statement\"") {
                    few.as_str()
                } else {
                    "{}"
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/x-amz-json-1.0\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = tcp.write_all(head.as_bytes()).await;
                let _ = tcp.write_all(body.as_bytes()).await;
                let _ = tcp.shutdown().await;
            });
        }
    });
    port
}

/// Moto answers a statement in one page, so a fake stands in for the server.
#[cfg(feature = "dynamodb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_dynamodb_read_cut_mid_wait_leaves_the_next_run_whole() {
    let db = dbento_testkit::dynamo_db().await;
    let (dir, spec) = crate::support::dynamo_spec(&db, "");
    let endpoint = format!("http://127.0.0.1:{}", silent_second_page().await);
    let spec = rerouted(&dir, spec, db.endpoint(), &endpoint);
    let r = spawn_tuned(&here(), spec, unpaused());
    let sql = "SELECT \"v\" FROM \"paged\"";
    r.send(run_cmd(1, sql, None));
    let rows = rows_until_silent(&r.events()).await;
    assert!(rows < 2_000, "the first page's last rows wait for the next");
    let next = "SELECT \"v\" FROM \"few\"";
    cut_then_run("dynamodb", &r, || {}, next, 3).await;
}

/// The rows of a statement that sends some and then computes for long.
async fn rows_until_silent(ev: &Receiver<Event>) -> usize {
    let mut rows = 0;
    let reading = async {
        while let Ok(e) = tokio::time::timeout(
            if rows == 0 {
                SETTLED
            } else {
                Duration::from_millis(700)
            },
            ev.recv(),
        )
        .await
        {
            let e = e.expect("the runner lives");
            assert!(!matches!(e, Event::StatementDone { .. }), "{e:?}");
            if let Event::Batch { batch, .. } = e {
                rows += batch.len();
            }
        }
    };
    reading.await;
    assert!(rows > 0, "no rows before the silence");
    rows
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sqlite_read_cut_mid_wait_leaves_the_next_run_whole() {
    let fx = fixture("CREATE TABLE t(x);", "");
    let r = spawn_tuned(&here(), spec(&fx, "lite"), unpaused());
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) \
               SELECT x FROM r WHERE x <= 5000";
    r.send(run_cmd(1, sql, None));
    rows_until_silent(&r.events()).await;
    let next = "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3";
    cut_then_run("sqlite", &r, || {}, next, 3).await;
}

#[cfg(feature = "duckdb")]
#[tokio::test(flavor = "multi_thread")]
async fn a_duckdb_read_cut_mid_wait_leaves_the_next_run_whole() {
    let (_dir, spec) = crate::support::duck_spec("CREATE TABLE t(x INT);");
    let r = spawn_tuned(&here(), spec, unpaused());
    // Wide rows, since the engine first fills a buffer of its own.
    let sql = "SELECT i, repeat('x', 1000) FROM range(1000000000000000) r(i) \
               WHERE i % 1000000000007 < 20000";
    r.send(run_cmd(1, sql, None));
    rows_until_silent(&r.events()).await;
    cut_then_run("duckdb", &r, || {}, "SELECT * FROM range(3)", 3).await;
}
