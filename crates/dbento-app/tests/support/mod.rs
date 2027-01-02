//! Fixtures shared by the app's integration tests.
#![allow(dead_code)]
pub mod arrange;
pub mod crash_child;
pub mod filter;
pub mod loaded_filter;
pub mod rail;
pub mod team;
use dbento_app::app::{AppPaths, Services};
use dbento_app::explorer::connection_id;
use dbento_app::launch::Target;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, MouseMoveEvent, ScrollDelta, ScrollEvent,
    TestAppContext, size,
};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// gpui-kit with the Dbento theme and reduced motion; every test window starts here.
pub fn init(cx: &mut TestAppContext) {
    init_then(cx, |_| {});
}
/// [`init`], then `then` in the same update, for tests of what happens before any effect runs.
pub fn init_then(cx: &mut TestAppContext, then: impl FnOnce(&mut gpui_kit::App)) {
    cx.update(|cx| {
        dbento_app::theme::init_kit(cx);
        dbento_app::theme::install(cx);
        cx.set_reduce_motion(true);
        then(cx);
    });
}
/// gpui-kit alone, without the theme or the keymap table, for tests of what runs before
/// `keymap::bind`; such a test opens no window.
pub fn init_kit_only(cx: &mut TestAppContext) {
    cx.update(dbento_app::theme::init_kit);
}
/// The tokio bridge, for tests whose runners touch real databases.
pub fn init_tokio(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    cx.update(dbento_app::tokio_bridge::init);
}
/// Services over files in `dir`, an empty in-memory keychain and no environment.
pub fn services(dir: &Path) -> Services {
    // SSH reads a temp home under `dir` with no agent, never the real ones.
    let state = dbento_core::StatePaths::in_dir(dir);
    let home = dbento_core::SshHome::new(dir.join("ssh-home"), "tester");
    let env = dbento_core::SshEnv::new(home, state.ssh_known_hosts.clone());
    Services {
        paths: AppPaths::in_dir(dir),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|_| None),
        secrets_in_memory: false,
        ssh: dbento_app::ssh::SshContext::new(Some(env), Some(state)),
        release_memory: None,
    }
}
/// Runs `f` in an update, parks the executor, and returns the task's output.
pub fn resolve<T: 'static>(
    cx: &mut TestAppContext,
    f: impl FnOnce(&mut gpui_kit::App) -> gpui_kit::Task<T>,
) -> T {
    use futures_util::FutureExt as _;
    let task = cx.update(f);
    cx.run_until_parked();
    task.now_or_never()
        .expect("the task finished once the executor parked")
}
/// The app's main window over `services`, opened, then resolved once the executor parks.
pub fn start(
    cx: &mut TestAppContext,
    services: Services,
    target: Option<Target>,
) -> gpui_kit::Result<(AnyWindowHandle, gpui_kit::Entity<dbento_app::shell::Shell>)> {
    resolve(cx, |cx| dbento_app::app::start(services, target, cx))
}
/// `gpui_kit::open_window`, opened, then resolved once the executor parks.
pub fn open_window<V: gpui_kit::Render>(
    cx: &mut TestAppContext,
    options: gpui_kit::WindowOptions,
    build: impl FnOnce(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::Entity<V> + 'static,
) -> gpui_kit::Result<(AnyWindowHandle, gpui_kit::Entity<V>)> {
    resolve(cx, |cx| gpui_kit::open_window(options, cx, build))
}
/// Points the window's first save dialog at `dir`, so no test reads a user folder.
pub fn quiet_downloads(
    cx: &mut TestAppContext,
    shell: &gpui_kit::Entity<dbento_app::shell::Shell>,
    dir: &Path,
) {
    shell.update(cx, |sh, _| sh.set_download_folder(dir.to_path_buf()));
}
pub fn present(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) -> bool {
    let id = id.into();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).is_some()
    })
    .unwrap()
}
pub fn label_of(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<String> {
    let id = id.into();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).and_then(|e| e.label().map(str::to_owned))
    })
    .unwrap()
}
/// The accessibility expanded state of `id` as last painted; `None` when absent or unset.
pub fn expanded_of(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<bool> {
    let id = id.into();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id).and_then(|e| e.expanded())
    })
    .unwrap()
}
/// The labels of the palette's rendered rows, in order.
pub fn palette_rows(cx: &mut TestAppContext, win: AnyWindowHandle) -> Vec<String> {
    (0usize..)
        .map_while(|n| label_of(cx, win, ("palette-row", n)))
        .collect()
}
/// Waits for the palette row labelled `label` and clicks it.
pub fn palette_pick(cx: &mut TestAppContext, win: AnyWindowHandle, label: &str) {
    wait_real(cx, label, |cx| {
        palette_rows(cx, win).iter().any(|r| r == label)
    });
    let n = palette_rows(cx, win)
        .iter()
        .position(|r| r == label)
        .unwrap();
    click_id(cx, win, ("palette-row", n));
}
/// Polls against a wall-clock deadline: real databases answer on tokio threads.
pub fn wait_real(
    cx: &mut TestAppContext,
    what: &str,
    done: impl FnMut(&mut TestAppContext) -> bool,
) {
    wait_real_or(cx, done, |_| what.to_owned());
}
/// `wait_real` whose failure message is what `what` says once the time is up.
pub fn wait_real_or(
    cx: &mut TestAppContext,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
    what: impl Fn(&mut TestAppContext) -> String,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {}",
            what(cx)
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

use dbento_app::runner::RunnerSpec;
use dbento_core::Workspace;
pub struct Fx {
    pub dir: tempfile::TempDir,
    pub ws: Arc<Workspace>,
}
/// `lite`: SQLite over `data/app.db`, built by `setup`, with `extra` lines in its table.
/// `nopg`: Postgres on the closed port 127.0.0.1:9 with a keychain secret.
pub fn fixture(setup: &str, extra: &str) -> Fx {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("data")).unwrap();
    rusqlite::Connection::open(dir.path().join("data/app.db"))
        .unwrap()
        .execute_batch(setup)
        .unwrap();
    std::fs::write(dir.path().join("dbento.toml"), format!(
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n{extra}\n[connections.nopg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n")).unwrap();
    let ws = Arc::new(Workspace::open(dir.path()).unwrap());
    Fx { dir, ws }
}
impl Fx {
    pub fn count(&self, sql: &str) -> i64 {
        rusqlite::Connection::open(self.dir.path().join("data/app.db"))
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}
pub fn spec(fx: &Fx, conn: &str) -> RunnerSpec {
    RunnerSpec {
        workspace: Arc::clone(&fx.ws),
        connection: conn.into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|_| None),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    }
}
pub const MANY: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";
pub const LONG: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r";

/// The columns and batches of `sql` on a fresh SQLite fixture, straight from core.
pub fn batches(
    sql: &str,
) -> (
    Arc<[dbento_core::ColumnInfo]>,
    Vec<dbento_core::ResultBatch>,
) {
    batches_of("", sql)
}

/// [`batches`] on a fixture that `init` filled.
pub fn batches_of(
    init: &str,
    sql: &str,
) -> (
    Arc<[dbento_core::ColumnInfo]>,
    Vec<dbento_core::ResultBatch>,
) {
    let fx = fixture(init, "");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let conn = fx.ws.declared("lite").unwrap();
        let mut s = dbento_core::connect(&fx.ws, conn, None, Default::default())
            .await
            .unwrap();
        let mut script = s.script(sql);
        let mut stream = script
            .next()
            .await
            .unwrap()
            .unwrap()
            .execute(Default::default())
            .await
            .unwrap();
        let columns: Arc<[dbento_core::ColumnInfo]> = stream.columns().into();
        let mut out = Vec::new();
        while let Some(b) = stream.next_batch().await.unwrap() {
            out.push(b);
        }
        drop(stream);
        drop(script);
        s.close().await.unwrap();
        (columns, out)
    })
}

/// `main.<table>` of the fixture's `lite` connection described for editing, straight from core.
pub fn edit_target(fx: &Fx, table: &str) -> dbento_core::EditTarget {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let conn = fx.ws.declared("lite").unwrap();
        let mut s = dbento_core::connect(&fx.ws, conn, None, Default::default())
            .await
            .unwrap();
        let t = s
            .edit_target(&dbento_core::RelationRef::new("main", table))
            .await
            .unwrap();
        s.close().await.unwrap();
        t
    })
}

pub struct Opened {
    pub fx: Fx,
    pub files: tempfile::TempDir,
    pub win: AnyWindowHandle,
    pub shell: gpui_kit::Entity<dbento_app::shell::Shell>,
}
/// Selects connection `name`'s explorer row and presses Enter, which opens or activates its tab.
pub fn open_connection_row(cx: &mut TestAppContext, win: AnyWindowHandle, name: &str) {
    cx.update_window(win, |_, w, cx| w.click(connection_id(name), cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(win, |_, w, cx| w.press("enter", cx))
        .unwrap();
    cx.run_until_parked();
}
/// The app on a fixture workspace with connection `ix` opened from its explorer row.
pub fn opened(cx: &mut TestAppContext, setup: &str, extra: &str, ix: usize) -> Opened {
    opened_with(cx, setup, extra, ix, |_| {})
}
/// As `opened`, with `adjust` applied to the services first.
pub fn opened_with(
    cx: &mut TestAppContext,
    setup: &str,
    extra: &str,
    ix: usize,
    adjust: impl FnOnce(&mut Services),
) -> Opened {
    init(cx);
    init_tokio(cx);
    let (fx, files) = (fixture(setup, extra), tempfile::tempdir().unwrap());
    let mut services = services(files.path());
    adjust(&mut services);
    let (win, shell) = start(cx, services, Some(Target::Workspace(fx.dir.path().into()))).unwrap();
    present(cx, win, "connection-list");
    quiet_downloads(cx, &shell, files.path());
    let name = fx.ws.connections()[ix].name().to_owned();
    open_connection_row(cx, win, &name);
    Opened {
        fx,
        files,
        win,
        shell,
    }
}
impl Opened {
    pub fn model(
        &self,
        cx: &mut TestAppContext,
    ) -> gpui_kit::Entity<dbento_app::tab_model::TabModel> {
        self.shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone())
    }
    pub fn run(&self, cx: &mut TestAppContext, sql: &str) {
        let tab = self.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        cx.update_window(self.win, |_, window, cx| {
            tab.update(cx, |t, cx| t.set_sql(sql, window, cx))
        })
        .unwrap();
        cx.update_window(self.win, |_, w, cx| w.click("run-all", cx))
            .unwrap();
        cx.run_until_parked();
    }
    pub fn idle(&self, cx: &mut TestAppContext) {
        let m = self.model(cx);
        wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    }
}

/// The app on `fixture(setup, extra)` with nothing opened.
pub fn launched(cx: &mut TestAppContext, setup: &str, extra: &str) -> Opened {
    init(cx);
    init_tokio(cx);
    let (fx, files) = (fixture(setup, extra), tempfile::tempdir().unwrap());
    let (win, shell) = start(
        cx,
        services(files.path()),
        Some(Target::Workspace(fx.dir.path().into())),
    )
    .unwrap();
    present(cx, win, "connection-list");
    quiet_downloads(cx, &shell, files.path());
    Opened {
        fx,
        files,
        win,
        shell,
    }
}
impl Opened {
    /// Opens `main.<name>` of connection 0 as the explorer's double click does.
    pub fn open_relation(
        &self,
        cx: &mut TestAppContext,
        name: &str,
        kind: dbento_core::RelationKind,
    ) {
        let shell = self.shell.clone();
        let rel = dbento_core::RelationRef::new("main", name);
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_relation(0, &rel, kind, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
    /// The active tab's first ended result's SQL, its editor text and its browse SQL.
    pub fn browse_shown(
        &self,
        cx: &mut TestAppContext,
    ) -> Option<(String, String, Option<String>)> {
        self.shell.read_with(cx, |s, cx| {
            let tab = s.tab()?.read(cx);
            let m = tab.model().read(cx);
            let r = m.results().first()?;
            r.store.end()?;
            Some((
                r.sql.clone(),
                tab.sql(cx),
                m.browse().map(|b| b.sql().to_owned()),
            ))
        })
    }
    /// Waits until the active tab ran `sql`, shows it in the editor and browses with it.
    pub fn wait_browse(&self, cx: &mut TestAppContext, sql: &str) {
        let want = Some((sql.to_owned(), sql.to_owned(), Some(sql.to_owned())));
        wait_real(cx, sql, |cx| self.browse_shown(cx) == want);
    }
}

/// A folder tree: `lite` two levels down in blue `team/sub`, `top` at the top level.
pub const TREE: &str = "dbento = 1\n[folders.team]\ncolor = \"blue\"\n\n[connections.lite]\nengine = \"sqlite\"\npath = \"l.db\"\nfolder = \"team/sub\"\n\n[connections.top]\nengine = \"sqlite\"\npath = \"t.db\"\n";
pub struct Started {
    pub dir: tempfile::TempDir,
    pub files: tempfile::TempDir,
    pub win: AnyWindowHandle,
    pub shell: gpui_kit::Entity<dbento_app::shell::Shell>,
}
/// The app on a workspace whose dbento.toml is `toml`, nothing opened.
pub fn started(cx: &mut TestAppContext, toml: &str) -> Started {
    started_with(cx, toml, Arc::new(dbento_core::MemoryStore::new()))
}
/// As `started`, with `store` as the keychain.
pub fn started_with(
    cx: &mut TestAppContext,
    toml: &str,
    store: Arc<dyn dbento_core::SecretStore>,
) -> Started {
    started_custom(cx, toml, |s| s.store = store)
}
/// As `started`, with `adjust` applied to the services first.
pub fn started_custom(
    cx: &mut TestAppContext,
    toml: &str,
    adjust: impl FnOnce(&mut Services),
) -> Started {
    init(cx);
    init_tokio(cx);
    let (dir, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let mut services = services(files.path());
    adjust(&mut services);
    let (win, shell) = start(cx, services, Some(Target::Workspace(dir.path().into()))).unwrap();
    present(cx, win, "connection-list");
    quiet_downloads(cx, &shell, files.path());
    Started {
        dir,
        files,
        win,
        shell,
    }
}
impl Started {
    pub fn toml(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("dbento.toml")).unwrap()
    }
    pub fn sidebar(
        &self,
        cx: &mut TestAppContext,
    ) -> gpui_kit::Entity<dbento_app::sidebar::Sidebar> {
        self.shell
            .read_with(cx, |s, _| s.sidebar().cloned().unwrap())
    }
}

use async_channel::Receiver;
use dbento_app::runner::{AppLimits, Command, Event};
/// The next runner event, failing after 20 s.
pub async fn next_event(rx: &Receiver<Event>) -> Event {
    tokio::time::timeout(std::time::Duration::from_secs(20), rx.recv())
        .await
        .expect("an event within 20 s")
        .expect("the runner is alive")
}
/// Whether no event arrives for 300 ms. A fast negative check that can pass falsely under
/// load: every caller must follow it with a positive check that a stray event would break.
pub async fn quiet(rx: &Receiver<Event>) -> bool {
    tokio::time::timeout(std::time::Duration::from_millis(300), rx.recv())
        .await
        .is_err()
}
/// Events up to and including the first `stop` accepts, and the rows their batches held.
pub async fn until_event(
    rx: &Receiver<Event>,
    stop: impl Fn(&Event) -> bool,
) -> (Vec<Event>, usize) {
    let (mut seen, mut rows) = (Vec::new(), 0);
    loop {
        let e = next_event(rx).await;
        if let Event::Batch { batch, .. } = &e {
            rows += batch.len();
        }
        let done = stop(&e);
        seen.push(e);
        if done {
            return (seen, rows);
        }
    }
}
pub fn run_cmd(run_id: u64, sql: &str, max_rows: Option<u64>) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits {
            max_rows,
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: false,
        printed_like: None,
    }
}
/// A `Run` on a connection that confirms writes, as the tab sends for a production one.
pub fn prod_cmd(run_id: u64, sql: &str) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits::default(),
        confirm_writes: true,
        params: dbento_core::ParamValues::default(),
        manual: false,
        printed_like: None,
    }
}
/// A `Run` from a tab in Manual mode, with the default limits.
pub fn manual_cmd(run_id: u64, sql: &str, confirm_writes: bool) -> Command {
    Command::Run {
        run_id,
        sql: sql.into(),
        limits: AppLimits::default(),
        confirm_writes,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    }
}
pub fn here() -> tokio::runtime::Handle {
    tokio::runtime::Handle::current()
}
/// A runner spec on a fresh Postgres database; `extra` joins the connection's table.
pub async fn pg_spec(extra: &str) -> (dbento_testkit::PgDb, tempfile::TempDir, RunnerSpec) {
    let db = dbento_testkit::pg_db().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("pg", extra)),
    )
    .unwrap();
    let password = db.password().to_owned();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "pg".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == dbento_testkit::SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (db, dir, spec)
}

/// A TCP relay on a free local port whose live connections a test can cut without the server
/// answering anything. Connections made after a cut pass as before.
pub struct Relay {
    port: u16,
    live: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    accepting: tokio::task::JoinHandle<()>,
    /// Some once new connections are kept unanswered, with how many there are.
    swallowed: tokio::sync::watch::Sender<Option<usize>>,
}
impl Relay {
    /// Relays to `host:port`.
    pub async fn to(host: String, port: u16) -> Relay {
        Relay::slow(host, port, std::time::Duration::ZERO).await
    }

    /// Relays to `host:port`, with everything sent arriving `delay` later in either direction.
    pub async fn slow(host: String, port: u16, delay: std::time::Duration) -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = listener.local_addr().unwrap().port();
        let live = Arc::new(std::sync::Mutex::new(Vec::new()));
        let pipes = Arc::clone(&live);
        let swallowed = tokio::sync::watch::Sender::new(None);
        let swallows = swallowed.clone();
        let accepting = tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((mut client, _)) = listener.accept().await {
                if swallows.borrow().is_some() {
                    kept.push(client);
                    swallows.send_replace(Some(kept.len()));
                    continue;
                }
                let host = host.clone();
                let pipe = tokio::spawn(async move {
                    let server = tokio::net::TcpStream::connect((host.as_str(), port)).await;
                    let Ok(mut server) = server else { return };
                    if delay.is_zero() {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                        return;
                    }
                    let _ = (client.set_nodelay(true), server.set_nodelay(true));
                    let (from_client, to_client) = client.into_split();
                    let (from_server, to_server) = server.into_split();
                    tokio::join!(
                        late(from_client, to_server, delay),
                        late(from_server, to_client, delay)
                    );
                });
                pipes.lock().unwrap().push(pipe);
            }
        });
        Relay {
            port: local,
            live,
            accepting,
            swallowed,
        }
    }

    /// From here on keeps every new connection open and passes nothing of it on.
    pub fn swallow(&self) {
        self.swallowed.send_replace(Some(0));
    }

    /// Waits until a connection was swallowed.
    pub async fn swallowed(&self) {
        let mut seen = self.swallowed.subscribe();
        let one = seen.wait_for(|n| n.is_some_and(|n| n > 0));
        let one = tokio::time::timeout(std::time::Duration::from_secs(20), one).await;
        assert!(one.is_ok_and(|r| r.is_ok()), "nothing was swallowed");
    }

    /// Passes new connections on again; the swallowed ones stay as they are.
    pub fn stop_swallowing(&self) {
        self.swallowed.send_replace(None);
    }

    /// The local port it listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Drops both ends of every live connection.
    pub fn cut(&self) {
        for pipe in self.live.lock().unwrap().drain(..) {
            pipe.abort();
        }
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.accepting.abort();
        self.cut();
    }
}
/// Copies `from` to `to`, each piece `delay` after it came. Pieces on their way do not hold up
/// the reading, so this adds latency and no limit on throughput.
async fn late(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: std::time::Duration,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (pass, mut passed) = tokio::sync::mpsc::unbounded_channel();
    let read = async move {
        let mut piece = vec![0; 65536];
        while let Ok(n @ 1..) = from.read(&mut piece).await {
            let due = tokio::time::Instant::now() + delay;
            if pass.send((due, piece[..n].to_vec())).is_err() {
                return;
            }
        }
    };
    let write = async move {
        while let Some((due, piece)) = passed.recv().await {
            tokio::time::sleep_until(due).await;
            if to.write_all(&piece).await.is_err() {
                return;
            }
        }
    };
    tokio::join!(read, write);
}

/// `pg_spec` with the connection routed through a `Relay`; `PgDb::admin` stays direct.
pub async fn relayed_pg_spec() -> (dbento_testkit::PgDb, tempfile::TempDir, RunnerSpec, Relay) {
    slow_pg_spec(std::time::Duration::ZERO).await
}
/// `relayed_pg_spec` over a link where everything arrives `delay` later in either direction.
pub async fn slow_pg_spec(
    delay: std::time::Duration,
) -> (dbento_testkit::PgDb, tempfile::TempDir, RunnerSpec, Relay) {
    let (db, dir, mut spec) = pg_spec("").await;
    let relay = Relay::slow(db.host().to_owned(), db.port(), delay).await;
    let toml = db.connection_toml("pg", "");
    spec.workspace = routed(&dir, &toml, (db.host(), db.port()), &relay);
    (db, dir, spec, relay)
}
/// `my_spec` over such a link.
pub async fn slow_my_spec(
    db: &dbento_testkit::MyDb,
    delay: std::time::Duration,
) -> (tempfile::TempDir, RunnerSpec, Relay) {
    let (dir, mut spec) = my_spec(db, "");
    let relay = Relay::slow(db.host().to_owned(), db.port(), delay).await;
    let toml = db.connection_toml("my", "");
    spec.workspace = routed(&dir, &toml, (db.host(), db.port()), &relay);
    (dir, spec, relay)
}
/// The workspace in `dir` with the connection `toml` sent through `relay` instead of `direct`.
fn routed(
    dir: &tempfile::TempDir,
    toml: &str,
    direct: (&str, u16),
    relay: &Relay,
) -> Arc<Workspace> {
    let direct = format!("host = \"{}\"\nport = {}\n", direct.0, direct.1);
    assert!(toml.contains(&direct), "{toml}");
    let routed = format!("host = \"127.0.0.1\"\nport = {}\n", relay.port);
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", toml.replace(&direct, &routed)),
    )
    .unwrap();
    Arc::new(Workspace::open(dir.path()).unwrap())
}

/// A runner spec on `db` as connection `my` with `extra` TOML lines; the env closure answers
/// the fixture's secret variable, as the app's environment would.
pub fn my_spec(db: &dbento_testkit::MyDb, extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("my", extra)),
    )
    .unwrap();
    let password = db.password().to_owned();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "my".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == dbento_testkit::MY_SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on the shared libSQL `server` as connection `lq`, with a read-write token.
pub fn libsql_spec(server: &dbento_testkit::LibsqlServer) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", server.connection_toml("lq", "")),
    )
    .unwrap();
    let token = server.mint(&serde_json::json!({}));
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "lq".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == dbento_testkit::LIBSQL_SECRET_VAR).then(|| token.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on `db` as connection `ms` with `extra` TOML lines; the env closure answers
/// the fixture's secret variable, as the app's environment would.
pub fn ms_spec(db: &dbento_testkit::MsDb, extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{}", db.connection_toml("ms", extra)),
    )
    .unwrap();
    let password = db.password().to_owned();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "ms".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == dbento_testkit::MS_SECRET_VAR).then(|| password.clone())),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on a fresh DuckDB file that `setup` built, as connection `duck`.
#[cfg(feature = "duckdb")]
pub fn duck_spec(setup: &str) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("data")).unwrap();
    dbento_testkit::duckdb_file(&dir.path().join("data/app.duckdb"), setup);
    std::fs::write(
        dir.path().join("dbento.toml"),
        "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n",
    )
    .unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "duck".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|_| None),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on connection `rd` from `conn_toml`, its secret the reader's password.
#[cfg(feature = "redis")]
pub fn redis_spec(
    db: &dbento_testkit::RedisDb,
    conn_toml: String,
) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("dbento.toml"),
        format!("dbento = 1\n{conn_toml}"),
    )
    .unwrap();
    let password = db
        .password(dbento_testkit::RdUser::Reader)
        .map(str::to_owned);
    let var = dbento_testkit::RD_SECRET_VAR;
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "rd".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == var).then(|| password.clone()).flatten()),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on `db` as connection `mg` with `extra` keys, logged in as the writer.
#[cfg(feature = "mongodb")]
pub fn mongo_spec(db: &dbento_testkit::MgDb, extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    let user = dbento_testkit::MgUser::Writer;
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("mg", user, extra));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let password = db.password(user).map(str::to_owned);
    let var = dbento_testkit::MG_SECRET_VAR;
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "mg".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(move |v| (v == var).then(|| password.clone()).flatten()),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// A runner spec on `db`'s region on Moto as connection `dy` with `extra` keys.
#[cfg(feature = "dynamodb")]
pub fn dynamo_spec(db: &dbento_testkit::DynamoDb, extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("dy", extra));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "dy".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|v| {
            (v == dbento_testkit::DY_SECRET_VAR).then(|| dbento_testkit::DY_SECRET.to_owned())
        }),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// Runs each line of `text` as the admin, split on spaces; a server error fails the test.
#[cfg(feature = "redis")]
pub async fn redis_seed(db: &dbento_testkit::RedisDb, text: &str) {
    for line in text.lines() {
        let v = db.cmd(&line.split(' ').collect::<Vec<_>>()).await;
        assert!(!format!("{v:?}").contains("ServerError"), "{line}: {v:?}");
    }
}

/// Rewrites the fixture's dbento.toml: `lite` with `lite_extra`, then `nopg`, then `more`.
pub fn rewrite(fx: &Fx, lite_extra: &str, more: &str) {
    std::fs::write(
        fx.dir.path().join("dbento.toml"),
        format!("dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n{lite_extra}\n[connections.nopg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 9\ndatabase = \"x\"\nuser = \"x\"\n{more}"),
    )
    .unwrap();
}
/// Reloads dbento.toml through the empty-space menu's `menu-reload`.
pub fn reload(cx: &mut TestAppContext, win: AnyWindowHandle) {
    right_click_empty_in(cx, win);
    click_id(cx, win, "menu-reload");
}
/// Runs the shell's reload path as a watcher event would, and lets it finish.
pub fn files_changed(cx: &mut TestAppContext, o: &Opened) {
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.workspace_files_changed(w, cx))
    })
    .unwrap();
    settle_reload(cx, &o.shell);
}
/// Lets a running reload finish, stepping the clock past its retry wait.
pub fn settle_reload(cx: &mut TestAppContext, shell: &gpui_kit::Entity<dbento_app::shell::Shell>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if !shell.read_with(cx, |s, _| s.reloading()) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the reload never finished"
        );
        cx.executor()
            .advance_clock(dbento_app::workspace_reload::TOML_RETRY);
    }
}
/// Moves the pointer onto `id` and lets the app settle.
pub fn hover(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| w.hover(id, cx)).unwrap();
    cx.run_until_parked();
}
/// Makes the window `w` px wide and lets its bars settle on a level.
pub fn resize(cx: &mut TestAppContext, o: &Opened, w: f32) {
    cx.simulate_window_resize(o.win, size(px(w), px(800.)));
    for _ in 0..3 {
        cx.update_window(o.win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}
/// Whether hovering `id` raises a tooltip.
pub fn has_tip(cx: &mut TestAppContext, o: &Opened, id: impl Into<ElementId>) -> bool {
    hover(cx, o.win, id);
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    present(cx, o.win, "tooltip")
}
/// Hovers connection `name`'s row, then clicks its gear.
pub fn gear(cx: &mut TestAppContext, win: AnyWindowHandle, name: &str) {
    hover(cx, win, connection_id(name));
    click_id(
        cx,
        win,
        dbento_app::explorer::part_id("edit-connection", name),
    );
}

/// The open connection dialog's form, once it shows.
pub fn form(
    cx: &mut TestAppContext,
    o: &Opened,
) -> gpui_kit::Entity<dbento_app::connection_dialog::ConnectionForm> {
    wait_real(cx, "the connection dialog", |cx| {
        present(cx, o.win, "conn-name")
    });
    o.shell
        .read_with(cx, |s, _| s.connection_form().cloned().unwrap())
}
/// Sets one text field of the open form.
pub fn fill(
    cx: &mut TestAppContext,
    o: &Opened,
    field: dbento_app::connection_dialog::Field,
    text: &str,
) {
    let state = form(cx, o).read_with(cx, |f, _| f.input(field).clone());
    cx.update_window(o.win, |_, w, cx| {
        state.update(cx, |s, cx| s.set_value(text.to_owned(), w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
/// Waits until the approval dialog takes answers, then clicks `id`. All of it stays inside one
/// poll: first the entrance animation ends, then the hold that its last move started.
pub fn answer_id(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) {
    for step in [
        std::time::Duration::from_millis(300),
        dbento_app::approvals::ANSWER_HOLD,
    ] {
        cx.update_window(win, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.executor().advance_clock(step);
        cx.run_until_parked();
    }
    click_id(cx, win, id);
}

/// Clicks `id` in the window and lets the app settle.
pub fn click_id(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| w.click(id, cx)).unwrap();
    cx.run_until_parked();
}

use gpui_kit::{InputEvent as _, MouseButton, MouseDownEvent, MouseUpEvent, point, px};
/// Right-clicks the element `id` and lets the deferred menu build.
pub fn right_click(cx: &mut TestAppContext, s: &Started, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(s.win, |_, w, cx| w.right_click(id, cx))
        .unwrap();
    cx.run_until_parked();
}
/// Presses and releases the middle button over the element `id`; the kit has no middle click.
pub fn middle_click(cx: &mut TestAppContext, win: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let at = w.find(id).bounds().center();
        let down = MouseDownEvent {
            button: MouseButton::Middle,
            position: at,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Middle,
            position: at,
            modifiers: Default::default(),
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}
/// Right-clicks the empty list space below the last explorer row.
pub fn right_click_empty(cx: &mut TestAppContext, s: &Started) {
    right_click_empty_in(cx, s.win);
}
/// Right-clicks the empty list space below the last explorer row of `win`.
pub fn right_click_empty_in(cx: &mut TestAppContext, win: AnyWindowHandle) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let body = w.find("explorer-body").bounds();
        let at = point(body.origin.x + px(40.), body.bottom() - px(8.));
        let down = MouseDownEvent {
            button: MouseButton::Right,
            position: at,
            modifiers: Default::default(),
            click_count: 1,
            first_mouse: false,
        };
        w.dispatch_event(down.to_platform_input(), cx);
        let up = MouseUpEvent {
            button: MouseButton::Right,
            position: at,
            modifiers: Default::default(),
            click_count: 1,
        };
        w.dispatch_event(up.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}
/// Writes `rel` under the workspace and returns it as the workspace lists it.
pub fn saved_query(
    cx: &mut TestAppContext,
    s: &Started,
    rel: &str,
    text: &str,
) -> dbento_core::SavedQuery {
    let path = s.dir.path().join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    let ws = s
        .shell
        .read_with(cx, |sh, _| sh.workspace().cloned().unwrap());
    ws.saved_queries()
        .unwrap()
        .queries
        .into_iter()
        .find(|q| q.path() == Path::new(rel))
        .unwrap()
}

/// Types `text` into the open name dialog and presses its OK button.
pub fn name(cx: &mut TestAppContext, s: &Started, text: &str) {
    wait_real(cx, "the name dialog", |cx| present(cx, s.win, "save-name"));
    cx.update_window(s.win, |_, w, cx| {
        w.press("ctrl-a", cx);
        w.input(text, cx);
    })
    .unwrap();
    click_id(cx, s.win, "save-ok");
}

/// The fixture's SQLite file.
pub fn db(fx: &Fx) -> std::path::PathBuf {
    fx.dir.path().join("data/app.db")
}
/// A tab model on `lite` browsing `main.<table>` that runs every browse SQL it asks for;
/// `before_run` is executed against the database just before each browse run.
pub fn browsing(
    cx: &mut TestAppContext,
    fx: &Fx,
    table: &str,
    tuning: dbento_app::runner::RunnerTuning,
    before_run: &'static str,
) -> gpui_kit::Entity<dbento_app::tab_model::TabModel> {
    init_tokio(cx);
    let m = cx.new(|_| dbento_app::tab_model::TabModel::with_tuning(spec(fx, "lite"), tuning));
    let path = db(fx);
    cx.update(|cx| {
        cx.subscribe(&m, move |m, e: &dbento_app::browse::BrowseEvent, cx| {
            if let dbento_app::browse::BrowseEvent::Run(sql) = e {
                if !before_run.is_empty() {
                    rusqlite::Connection::open(&path)
                        .unwrap()
                        .execute_batch(before_run)
                        .unwrap();
                }
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(dbento_core::RelationRef::new("main", table), cx)
    });
    m
}
/// `browsing` with the default tuning, once the result is editable and the run has ended.
pub fn ready(
    cx: &mut TestAppContext,
    fx: &Fx,
    table: &str,
) -> gpui_kit::Entity<dbento_app::tab_model::TabModel> {
    let m = browsing(cx, fx, table, Default::default(), "");
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    m
}
/// An editable browse of `public.<table>` on a fresh Postgres database built by `setup`.
/// The caller holds `rt.enter()` for the whole test, since a container's drop needs one.
pub fn pg_ready(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Handle,
    setup: &str,
    table: &str,
) -> (
    dbento_testkit::PgDb,
    tempfile::TempDir,
    gpui_kit::Entity<dbento_app::tab_model::TabModel>,
) {
    let (db, dir, spec) = rt.block_on(pg_spec(""));
    rt.block_on(async { db.admin().await.batch_execute(setup).await.unwrap() });
    let m = cx.new(|_| dbento_app::tab_model::TabModel::new(spec));
    cx.update(|cx| {
        cx.subscribe(&m, |m, e: &dbento_app::browse::BrowseEvent, cx| {
            if let dbento_app::browse::BrowseEvent::Run(sql) = e {
                let sql = sql.clone();
                m.update(cx, |m, cx| m.run(sql, cx));
            }
        })
        .detach();
    });
    m.update(cx, |m, cx| {
        m.load_target(dbento_core::RelationRef::new("public", table), cx)
    });
    wait_real(cx, "an editable browse", |cx| {
        m.read_with(cx, |m, _| m.editable() && !m.running())
    });
    (db, dir, m)
}

/// Runs `sql` on the fixture's SQLite file from a separate connection.
pub fn exec(fx: &Fx, sql: &str) {
    rusqlite::Connection::open(db(fx))
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}
/// Column `col` of the row of `table` whose `id` is `id`, as text.
pub fn value_of(fx: &Fx, table: &str, col: &str, id: i64) -> String {
    rusqlite::Connection::open(db(fx))
        .unwrap()
        .query_row(
            &format!("SELECT {col} FROM {table} WHERE id = ?1"),
            [id],
            |r| r.get(0),
        )
        .unwrap()
}
pub fn wait_prompt(cx: &mut TestAppContext, m: &gpui_kit::Entity<dbento_app::tab_model::TabModel>) {
    wait_real(cx, "the apply prompt", |cx| {
        m.read_with(cx, |m, _| m.apply_prompt().is_some())
    });
}
pub fn wait_idle(cx: &mut TestAppContext, m: &gpui_kit::Entity<dbento_app::tab_model::TabModel>) {
    wait_real(cx, "the save to settle", |cx| {
        m.read_with(cx, |m, _| {
            m.save_state() == dbento_app::tab_model::SaveState::Idle
        })
    });
}
/// Polls until a write to `t` succeeds without waiting on a lock.
pub fn wait_unlocked(cx: &mut TestAppContext, fx: &Fx) {
    let path = db(fx);
    wait_real(cx, "the write lock to go", |_| {
        let c = rusqlite::Connection::open(&path).unwrap();
        c.busy_timeout(std::time::Duration::ZERO).unwrap();
        c.execute_batch("UPDATE t SET name = name WHERE id = 2")
            .is_ok()
    });
}

impl Opened {
    /// Whether edit-strip button `id` is shown and the pane's `strip_actions` enables it.
    pub fn strip_enabled(&self, cx: &mut TestAppContext, id: &'static str) -> bool {
        let pane = self
            .shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).results_pane().clone());
        present(cx, self.win, id)
            && pane.read_with(cx, |p, cx| p.strip_actions(cx).enabled(id)) == Some(true)
    }
    /// Asserts strip button `id` is shown, disabled by `strip_actions`, and that a click on
    /// it changes no staged edit, history step or save state. GPUI 0.3.0 writes no
    /// accesskit disabled flag, so the click stands in for `ElementSnapshot::disabled()`.
    pub fn assert_inert(&self, cx: &mut TestAppContext, id: &'static str) {
        assert!(present(cx, self.win, id), "{id} is shown");
        assert!(!self.strip_enabled(cx, id), "{id} is disabled");
        let m = self.model(cx);
        let state = |cx: &mut TestAppContext| {
            m.read_with(cx, |m, _| {
                (
                    m.edits().clone(),
                    m.can_undo(),
                    m.can_redo(),
                    m.save_state(),
                )
            })
        };
        let before = state(cx);
        click_id(cx, self.win, id);
        assert_eq!(state(cx), before, "a click on {id} changed nothing");
        assert!(
            !present(cx, self.win, "confirm-dialog"),
            "{id} asked nothing"
        );
    }
}
/// Writes `queries/<conn>/a.sql` holding `text`, opens it from the palette in a new tab and
/// returns its path.
pub fn open_saved(
    cx: &mut TestAppContext,
    o: &Opened,
    conn: &str,
    text: &str,
) -> std::path::PathBuf {
    let file = o.fx.dir.path().join(format!("queries/{conn}/a.sql"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, text).unwrap();
    let e = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).editor().clone());
    cx.update_window(o.win, |_, w, cx| {
        e.update(cx, |e, cx| e.focus(w, cx));
        w.press("ctrl-o", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let row = format!("{conn}/a.sql");
    wait_real(cx, "the list", |cx| {
        palette_rows(cx, o.win).iter().any(|r| r.contains(&row))
    });
    palette_pick(cx, o.win, &row);
    assert_eq!(tab_sql(cx, o), text, "the saved query opened");
    file
}
/// The active tab's editor text.
pub fn tab_sql(cx: &mut TestAppContext, o: &Opened) -> String {
    o.shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx))
}

/// The approval target of `conn` as `ws` resolves it now, or a fixed stand-in for a name
/// it cannot resolve.
pub fn approval_target(ws: &Path, conn: &str) -> dbento_core::ApprovalTarget {
    let resolved = dbento_core::Workspace::open(ws)
        .ok()
        .and_then(|w| w.connection(conn).map(std::borrow::Cow::into_owned));
    let config = resolved.unwrap_or_else(|| {
        dbento_core::Workspace::from_text(
            std::path::PathBuf::from("/nowhere"),
            Path::new("/nowhere/dbento.toml"),
            "dbento = 1\n[connections.x]\nengine = \"postgres\"\nhost = \"nowhere\"\nuser = \"u\"\ndatabase = \"x\"\n",
        )
        .unwrap()
        .declared("x")
        .unwrap()
        .clone()
    });
    // Only a file that exists can be approved, so a missing one is made empty.
    if let Some(file) = config.file_path().filter(|f| !f.exists()) {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, "").unwrap();
    }
    dbento_core::ApprovalTarget::of(&config)
}

/// A runner spec on connection `s3`: `s3`'s bucket on Moto with `extra` keys, its secret
/// from the environment the spec carries.
#[cfg(feature = "s3")]
pub fn s3_spec(s3: &dbento_testkit::S3Moto, extra: &str) -> (tempfile::TempDir, RunnerSpec) {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", s3.connection_toml("s3", extra));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let spec = RunnerSpec {
        workspace: Arc::new(Workspace::open(dir.path()).unwrap()),
        connection: "s3".into(),
        store: Arc::new(dbento_core::MemoryStore::new()),
        env: Arc::new(|v| {
            (v == dbento_testkit::S3_SECRET_VAR).then(|| dbento_testkit::S3_SECRET.to_owned())
        }),
        ssh: dbento_app::ssh::SshContext::none(),
        untrusted_file: false,
    };
    (dir, spec)
}

/// The pin of connection `name` as the dbento.toml at `dir` declares it now.
pub fn pin_of(dir: &std::path::Path, name: &str) -> dbento_core::SecretPin {
    let ws = Workspace::open(dir).unwrap();
    ws.declared(name)
        .unwrap_or_else(|| panic!("{name} is not declared in {}", dir.display()))
        .secret_pin()
}

/// The app opened on the welcome view, then on database file `path` as a file session.
pub struct FileOpened {
    pub files: tempfile::TempDir,
    pub win: AnyWindowHandle,
    pub shell: gpui_kit::Entity<dbento_app::shell::Shell>,
}
pub fn file_opened(cx: &mut TestAppContext, path: &Path) -> FileOpened {
    file_opened_in(cx, tempfile::tempdir().unwrap(), path)
}
/// [`file_opened`] over the state folder `files`, which the test may have seeded.
pub fn file_opened_in(
    cx: &mut TestAppContext,
    files: tempfile::TempDir,
    path: &Path,
) -> FileOpened {
    init(cx);
    init_tokio(cx);
    let (win, shell) = start(cx, services(files.path()), None).unwrap();
    let o = FileOpened { files, win, shell };
    o.open(cx, path);
    o
}
impl FileOpened {
    pub fn open(&self, cx: &mut TestAppContext, path: &Path) {
        let (shell, path) = (self.shell.clone(), path.to_path_buf());
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.open_file(path, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
    }
    pub fn paths(&self) -> AppPaths {
        AppPaths::in_dir(self.files.path())
    }
    /// The state file as written so far.
    pub fn saved(&self) -> dbento_app::app::SavedState {
        dbento_app::persist::load_json(&self.paths().state).value
    }
    /// Opens a tab on connection `name` from its explorer row.
    pub fn tab_on(&self, cx: &mut TestAppContext, name: &str) {
        present(cx, self.win, "connection-list");
        open_connection_row(cx, self.win, name);
    }
    pub fn run(&self, cx: &mut TestAppContext, sql: &str) {
        let tab = self.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        cx.update_window(self.win, |_, window, cx| {
            tab.update(cx, |t, cx| t.set_sql(sql, window, cx))
        })
        .unwrap();
        cx.update_window(self.win, |_, w, cx| w.click("run-all", cx))
            .unwrap();
        cx.run_until_parked();
    }
    pub fn idle(&self, cx: &mut TestAppContext) {
        let m = self
            .shell
            .read_with(cx, |s, cx| s.tab().unwrap().read(cx).model().clone());
        wait_real(cx, "the run", |cx| m.read_with(cx, |m, _| !m.running()));
    }
    /// Types `sql` into a new tab on connection `name` and waits for its draft on disk.
    pub fn draft_on(&self, cx: &mut TestAppContext, name: &str, sql: &str) {
        self.tab_on(cx, name);
        let tab = self.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
        cx.update_window(self.win, |_, w, cx| {
            tab.update(cx, |t, cx| t.set_sql(sql, w, cx))
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor()
            .advance_clock(dbento_app::drafts::DRAFT_DEBOUNCE);
        let dir = (self.shell).read_with(cx, |s, _| s.workspace().unwrap().dir().to_path_buf());
        let drafts = dbento_app::drafts::Drafts::new(self.paths().drafts);
        wait_real(cx, "the draft", |_| {
            drafts.load(&dir).iter().any(|d| d.sql == sql)
        });
    }
    /// The SQL of every open tab, in strip order.
    pub fn sqls(&self, cx: &mut TestAppContext) -> Vec<String> {
        (self.shell).read_with(cx, |s, cx| {
            s.tabs().iter().map(|t| t.read(cx).sql(cx)).collect()
        })
    }
    pub fn close_workspace(&self, cx: &mut TestAppContext) {
        let shell = self.shell.clone();
        cx.update_window(self.win, |_, w, cx| {
            shell.update(cx, |s, cx| s.close_workspace(w, cx))
        })
        .unwrap();
        wait_real(cx, "the sessions to close", |cx| {
            self.shell.read_with(cx, |s, _| s.pending_closings() == 0)
        });
    }
}

/// The app on `fixture("", "")` whose state holds one `lite` tab bound to the outside script
/// `script`: as session tab `d0` when `in_session`, and as draft `d0` holding `draft` when given.
pub fn restored_outside(
    cx: &mut TestAppContext,
    script: &Path,
    draft: Option<&str>,
    in_session: bool,
) -> Opened {
    init(cx);
    init_tokio(cx);
    let (fx, files) = (fixture("", ""), tempfile::tempdir().unwrap());
    let paths = AppPaths::in_dir(files.path());
    let mut state = dbento_app::app::SavedState::default();
    if in_session {
        state.put_session(dbento_app::app::WorkspaceSession {
            workspace: fx.ws.dir().to_path_buf(),
            tabs: vec![dbento_app::app::TabState {
                connection: "lite".into(),
                draft: "d0".into(),
                outside_file: Some(script.to_path_buf()),
                ..Default::default()
            }],
            active: Some(0),
            ..Default::default()
        });
    }
    dbento_app::persist::save_json(&paths.state, &state).unwrap();
    if let Some(sql) = draft {
        let d = dbento_app::drafts::Draft::new("d0", fx.ws.dir(), "lite", None, sql)
            .with_outside_file(Some(script));
        dbento_app::drafts::Drafts::new(paths.drafts.clone())
            .write(&d)
            .unwrap();
    }
    let target = Some(Target::Workspace(fx.dir.path().into()));
    let (win, shell) = start(cx, services(files.path()), target).unwrap();
    present(cx, win, "connection-list");
    Opened {
        fx,
        files,
        win,
        shell,
    }
}

/// Writes a state file into `dir` with these recent workspaces and files (newest first) and sessions.
pub fn seed_state(
    dir: &Path,
    workspaces: &[&Path],
    files: &[dbento_app::app::RecentFile],
    sessions: &[dbento_app::app::WorkspaceSession],
) {
    let paths = AppPaths::in_dir(dir);
    let mut s = dbento_app::app::SavedState::default();
    for w in workspaces.iter().rev() {
        s.remember_workspace(w);
    }
    for f in files.iter().rev() {
        s.remember_file(f.clone(), &paths.files);
    }
    for x in sessions {
        s.put_session(x.clone());
    }
    dbento_app::persist::save_json(&paths.state, &s).unwrap();
}
/// The app started on `target` over a state folder seeded by [`seed_state`].
pub struct ScriptLaunch {
    pub files: tempfile::TempDir,
    pub win: AnyWindowHandle,
    pub shell: gpui_kit::Entity<dbento_app::shell::Shell>,
}
pub fn script_launch(
    cx: &mut TestAppContext,
    target: Option<Target>,
    workspaces: &[&Path],
    recent: &[dbento_app::app::RecentFile],
    sessions: &[dbento_app::app::WorkspaceSession],
) -> ScriptLaunch {
    init(cx);
    init_tokio(cx);
    let files = tempfile::tempdir().unwrap();
    seed_state(files.path(), workspaces, recent, sessions);
    let (win, shell) = start(cx, services(files.path()), target).unwrap();
    ScriptLaunch { files, win, shell }
}
/// Writes `text` to `dir/name`, creating `dir`, and returns the file's canonical path.
pub fn script_file(dir: &Path, name: &str, text: &[u8]) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
    std::fs::canonicalize(dir.join(name)).unwrap()
}
/// A SQLite database `app.sqlite` in `dir` holding table `t`, by its canonical path.
pub fn app_sqlite(dir: &Path) -> std::path::PathBuf {
    let p = dir.join("app.sqlite");
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    std::fs::canonicalize(&p).unwrap()
}
pub fn wait_picker(cx: &mut TestAppContext, win: AnyWindowHandle) {
    wait_real(cx, "the target picker", |cx| {
        present(cx, win, "target-dialog")
    });
}
/// The active tab's outside binding, saved-query binding, title and text.
pub type Binding = (
    Option<std::path::PathBuf>,
    Option<std::path::PathBuf>,
    String,
    String,
);
pub fn active_binding(
    cx: &mut TestAppContext,
    shell: &gpui_kit::Entity<dbento_app::shell::Shell>,
) -> Option<Binding> {
    shell.read_with(cx, |s, cx| {
        let t = s.tab()?.read(cx);
        let path = |p: Option<&Path>| p.map(Path::to_path_buf);
        Some((path(t.outside_file()), path(t.file()), t.title(), t.sql(cx)))
    })
}

/// Scrolls the connection dialog's body until `id` is visible: gpui-kit's `click` asserts its
/// target is visible, and the body clips rows under its fold.
pub fn into_view(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    for _ in 0..40 {
        let (seen, above) = cx
            .update_window(win, |_, w, cx| {
                w.render_frame(cx);
                let el = w
                    .try_find(id)
                    .unwrap_or_else(|| panic!("no {id} in the window"));
                let Some(body) = w.try_find("conn-body") else {
                    return (el.visible(), false);
                };
                (el.visible(), el.bounds().origin.y < body.bounds().origin.y)
            })
            .unwrap();
        if seen {
            return;
        }
        // Negative scrolls the content up, bringing lower rows in, as connection_ssh.rs does.
        let dy = if above { px(120.) } else { px(-120.) };
        cx.update_window(win, |_, w, cx| {
            w.scroll("conn-body", ScrollDelta::Pixels(point(px(0.), dy)), cx)
        })
        .unwrap();
        cx.run_until_parked();
    }
    panic!("{id} never scrolled into view");
}
/// A `w` by `h` PNG of one flat colour.
pub fn png(w: u32, h: u32) -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(w, h, image::Rgba([10, 20, 30, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

/// The WCAG contrast ratio between two colours, from 1.0 (identical) to 21.0.
pub fn contrast(a: gpui_kit::Hsla, b: gpui_kit::Hsla) -> f32 {
    let lum = |c: gpui_kit::Hsla| {
        let c = c.to_rgb();
        let ch = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(c.r) + 0.7152 * ch(c.g) + 0.0722 * ch(c.b)
    };
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// The active tab's result grid.
pub fn grid_table(
    cx: &mut TestAppContext,
    o: &Opened,
) -> gpui_kit::Entity<gpui_kit::component::table::TableState<dbento_app::grid::ResultsDelegate>> {
    o.shell.read_with(cx, |s, cx| {
        s.tab()
            .unwrap()
            .read(cx)
            .results_pane()
            .read(cx)
            .table()
            .clone()
    })
}
/// The grid's vertical offset as last laid out; 0.0 at the top.
pub fn grid_offset(cx: &mut TestAppContext, o: &Opened) -> f32 {
    let t = grid_table(cx, o);
    t.read_with(cx, |t, _| {
        f32::from(t.vertical_scroll_handle.0.borrow().base_handle.offset().y)
    })
}

/// Checks banner `row` in a window `width` wide: it has the same space above and below what it
/// holds, and each of `buttons` is level with the middle of the text it stands beside. `texts` is
/// one text, or lines on top of each other. Returns the row's height.
#[track_caller]
pub fn centred_banner(
    cx: &mut TestAppContext,
    win: AnyWindowHandle,
    width: f32,
    row: impl Into<ElementId>,
    texts: &[ElementId],
    buttons: &[ElementId],
) -> f32 {
    cx.simulate_window_resize(win, size(px(width), px(800.)));
    cx.run_until_parked();
    let mut span = |id: ElementId| {
        let b = cx
            .update_window(win, |_, w, cx| {
                w.render_frame(cx);
                w.find(id).bounds()
            })
            .unwrap();
        (f32::from(b.top()), f32::from(b.bottom()))
    };
    let around = |spans: &[(f32, f32)]| {
        let top = spans.iter().map(|s| s.0).fold(f32::MAX, f32::min);
        (top, spans.iter().map(|s| s.1).fold(f32::MIN, f32::max))
    };
    let row = span(row.into());
    let texts: Vec<_> = texts.iter().cloned().map(&mut span).collect();
    let text = around(&texts);
    let buttons: Vec<_> = buttons.iter().cloned().map(&mut span).collect();
    let all = around(&[&[text], &buttons[..]].concat());
    // The row's last pixel is its border.
    let (above, below) = (all.0 - row.0, row.1 - 1. - all.1);
    let seen = format!("at {width} px: row {row:?}, text {text:?}, buttons {buttons:?}");
    assert!(
        (above - below).abs() <= 1.,
        "{above} above, {below} below {seen}"
    );
    for b in &buttons {
        if b.0 < text.1 && text.0 < b.1 {
            let off = (b.0 + b.1 - text.0 - text.1) / 2.;
            assert!(off.abs() <= 1., "a button is {off} off the text {seen}");
        }
    }
    row.1 - row.0
}

/// A folder nobody may open, opened again when dropped so the test's files can be deleted.
#[cfg(unix)]
pub struct Shut(std::path::PathBuf);

#[cfg(unix)]
impl Shut {
    /// Shuts `folder`; None when permissions do not hold this user back, as for root.
    pub fn new(folder: std::path::PathBuf) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let shut = Self(folder);
        if std::fs::read_dir(&shut.0).is_ok() {
            eprintln!("skipped: folder permissions do not hold this user back");
            return None;
        }
        Some(shut)
    }
}

#[cfg(unix)]
impl Drop for Shut {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

/// One wheel notch of three lines down over the centre of `id`. The clock moves on before the
/// frame that follows, as it does between an event and its frame in a real window.
pub fn notch_over(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    let clock = cx.executor();
    cx.update_window(win, |_, w, cx| {
        let at = w.find(id).bounds().center();
        w.dispatch_event(mouse_move(at), cx);
        w.dispatch_event(
            ScrollEvent {
                position: at,
                delta: ScrollDelta::Lines(point(0., -3.)),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        clock.advance_clock(Duration::from_millis(7));
    })
    .unwrap();
}

/// Presses the vertical scrollbar's track three quarters down `id`. Only a bar that shows takes
/// the press, so whether the content jumps says whether the bar was there.
pub fn press_track(cx: &mut TestAppContext, win: AnyWindowHandle, id: &'static str) {
    cx.update_window(win, |_, w, cx| {
        w.render_frame(cx);
        let area = w.find(id).bounds();
        let at = point(area.right() - px(6.), area.top() + area.size.height * 0.75);
        w.dispatch_event(mouse_move(at), cx);
        w.dispatch_event(
            MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        w.dispatch_event(
            MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                click_count: 1,
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        w.render_frame(cx);
    })
    .unwrap();
}

fn mouse_move(position: gpui_kit::Point<gpui_kit::Pixels>) -> gpui_kit::PlatformInput {
    MouseMoveEvent {
        position,
        pressed_button: None,
        modifiers: Default::default(),
    }
    .to_platform_input()
}
