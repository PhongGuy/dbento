//! The self-driving bench window behind the `bench` feature: the real shell at 1280 x 800,
//! driven one frame at a time by [`Driver`], writing a [`BenchReport`] for `xtask app-bench`.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dbento_bench::cases::{PgUrl, Targets};
use dbento_bench::measure::{rss_anon_kib, vm_hwm_kib};
use dbento_core::MemoryStore;
use gpui_kit::{App, AppContext as _, Bounds, Entity, Task, Window, WindowBounds, px, size};

use crate::app::{AppPaths, Services, window_options};
use crate::bench_driver::{
    BenchConfig, BenchExit, BenchMode, BenchReport, CancelDriver, CancelStep, Driver, STDERR_LOG,
    Step, TabsDriver, TabsSample, TabsStep, WARM_FRAMES, Warmup, bench_connection, closing,
    end_label, tab_failure, tab_state,
};
use crate::query_tab::QueryTab;
use crate::results_pane::shown;
use crate::runner::StatementEnd;
use crate::shell::Shell;
use crate::tab_model::TabModel;
use crate::theme::{self, Appearance};

/// Runs the bench described by the JSON file at `config`, releasing freed memory through
/// `release_memory` as the app would. Exits 0 after writing the report, 2 on any error.
pub fn main(config: PathBuf, release_memory: Option<Arc<dyn Fn() + Send + Sync>>) -> ! {
    let _ = log::set_logger(&STDERR_LOG).map(|()| log::set_max_level(log::LevelFilter::Warn));
    let fail = |e: String| -> ! {
        eprintln!("dbento-app bench: {e}");
        std::process::exit(2)
    };
    let config: BenchConfig = std::fs::read(&config)
        .map_err(|e| e.to_string())
        .and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .unwrap_or_else(|e| fail(format!("cannot read {}: {e}", config.display())));
    let pg = match std::env::var("DBENTO_PG_17_STRESS_URL") {
        Ok(url) => Some(PgUrl::parse(&url).unwrap_or_else(|e| fail(e.to_string()))),
        Err(_) => None,
    };
    let password = pg.as_ref().map(|p| p.password.clone());
    let sqlite = std::env::var_os("DBENTO_STRESS_SQLITE").map(PathBuf::from);
    let targets = Targets::new(pg, sqlite).unwrap_or_else(|e| fail(e.to_string()));
    let state_dir = tempfile::tempdir().unwrap_or_else(|e| fail(e.to_string()));
    let trims = Arc::new(Mutex::new(Vec::new()));
    let services = Services {
        paths: AppPaths::in_dir(state_dir.path()),
        store: Arc::new(MemoryStore::new()),
        env: Arc::new(move |v| {
            (v == "DBENTO_SECRET_BENCH_PG")
                .then(|| password.clone())
                .flatten()
        }),
        secrets_in_memory: false,
        ssh: crate::ssh::SshContext::none(),
        release_memory: release_memory.map(|release| timed(release, Arc::clone(&trims))),
    };
    let ws_dir = targets.dir().to_path_buf();
    // Stays Unreported unless the report is written or an error is printed, so a window
    // closed early still fails and says so.
    let code = Rc::new(Cell::new(BenchExit::Unreported));
    let exit = Rc::clone(&code);
    gpui_kit::application()
        .with_assets(crate::ui::AppAssets)
        .run(move |cx| {
            theme::init_kit(cx);
            theme::install(cx);
            crate::tokio_bridge::init(cx);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let opening = open(
                config,
                services,
                ws_dir,
                Rc::clone(&code),
                Arc::clone(&trims),
                cx,
            );
            let failed = Rc::clone(&code);
            cx.spawn(async move |cx| {
                if let Err(e) = opening.await {
                    eprintln!("dbento-app bench: {e}");
                    failed.set(BenchExit::Failed);
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
        });
    drop(targets);
    drop(state_dir);
    let end = exit.get();
    if let Some(why) = end.message() {
        eprintln!("dbento-app bench: {why}");
    }
    std::process::exit(end.code())
}

// The loop's state, shared by each frame's re-armed callback.
struct Bench {
    config: BenchConfig,
    // The resolved workspace connection; the tabs mode opens each of its tabs on it.
    conn: String,
    tabs: TabsDriver,
    shell: Entity<Shell>,
    driver: Driver,
    report: BenchReport,
    run_start: Instant,
    cancel: CancelDriver,
    warmup: Warmup,
    code: Rc<Cell<BenchExit>>,
    // Each memory release's duration in ms, written from the thread that ran it.
    trims: Arc<Mutex<Vec<f64>>>,
}

fn open(
    config: BenchConfig,
    services: Services,
    dir: PathBuf,
    code: Rc<Cell<BenchExit>>,
    trims: Arc<Mutex<Vec<f64>>>,
    cx: &mut App,
) -> Task<Result<(), String>> {
    let options = gpui_kit::WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1280.0), px(800.0)),
            cx,
        ))),
        ..window_options()
    };
    let opening = gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| {
            let saved = crate::persist::load_json(&services.paths.state).value;
            Shell::new(
                services,
                saved,
                Some(crate::launch::Target::Workspace(dir)),
                Appearance::Dark,
                false,
                window,
                cx,
            )
        })
    });
    // The bench is built once the window exists; the clock that counts resets when the
    // warmup ends, so neither the open nor the warm frames are measured.
    cx.spawn(async move |cx| {
        let (handle, shell) = opening.await.map_err(|e| e.to_string())?;
        cx.update(|cx| {
            let bench = Rc::new(RefCell::new(Bench {
                conn: String::new(),
                tabs: TabsDriver::new(config.tabs, config.cycles),
                driver: Driver::new(),
                report: BenchReport {
                    case: config.case.clone(),
                    ..BenchReport::default()
                },
                config,
                shell: shell.clone(),
                run_start: Instant::now(),
                cancel: CancelDriver::new(Instant::now()),
                warmup: Warmup::new(WARM_FRAMES),
                code,
                trims,
            }));
            handle
                .update(cx, |_, window, cx| {
                    let name = bench.borrow().config.connection.clone();
                    let conn = match shell.read(cx).workspace() {
                        Some(ws) => bench_connection(ws, &name)?,
                        None => return Err(format!("no workspace to open {name:?} in")),
                    };
                    // The tabs mode opens every tab itself, so its baseline has none open.
                    if bench.borrow().config.mode != BenchMode::Tabs {
                        shell.update(cx, |s, cx| s.open_connection_named(&conn, window, cx));
                        let tab = tab(&shell, cx);
                        let sql = bench.borrow().config.sql.clone();
                        tab.update(cx, |t, cx| t.set_sql(&sql, window, cx));
                        model(&tab, cx).update(cx, |m, _| m.set_max_rows(None));
                    }
                    bench.borrow_mut().conn = conn;
                    arm(window, Rc::clone(&bench));
                    cx.activate(true);
                    Ok(())
                })
                .map_err(|e| e.to_string())?
        })
    })
}

#[allow(clippy::expect_used)] // the bench opens its connection before driving any frame
fn tab(shell: &Entity<Shell>, cx: &App) -> Entity<QueryTab> {
    shell.read(cx).tab().expect("a connection is open").clone()
}

fn model(tab: &Entity<QueryTab>, cx: &App) -> Entity<TabModel> {
    tab.read(cx).model().clone()
}

fn hwm() -> Result<u64, String> {
    vm_hwm_kib().map_err(|e| e.to_string())
}

// Each frame re-arms the next one and refreshes, so frames keep coming at the display rate.
fn arm(window: &mut Window, bench: Rc<RefCell<Bench>>) {
    window.on_next_frame(move |window, cx| {
        let now = Instant::now();
        let done = {
            let mut b = bench.borrow_mut();
            match b.config.mode {
                BenchMode::Tabs => tabs_frame(&mut b, now, window, cx),
                _ if b.warmup.run_start().is_none() => warm_frame(&mut b, now, cx),
                BenchMode::Load => load_frame(&mut b, now, cx),
                BenchMode::Cancel => cancel_frame(&mut b, now, cx),
            }
        };
        match done {
            Ok(false) => {
                window.refresh();
                arm(window, bench);
            }
            Ok(true) => finish(&bench.borrow(), cx),
            Err(e) => {
                eprintln!("dbento-app bench: {e}");
                bench.borrow().code.set(BenchExit::Failed);
                cx.quit();
            }
        }
    });
}

// Presses Run once the window has drawn its warm frames, as a user would in a window
// already up; first paint and the cancel cap both count from here.
fn warm_frame(b: &mut Bench, now: Instant, cx: &mut App) -> Result<bool, String> {
    if b.warmup.on_frame(now) {
        b.report.hwm_before_kib = hwm()?;
        b.run_start = now;
        b.cancel = CancelDriver::new(now);
        tab(&b.shell, cx).update(cx, |t, cx| t.run_all(cx));
    }
    Ok(false)
}

fn load_frame(b: &mut Bench, now: Instant, cx: &mut App) -> Result<bool, String> {
    let tab = tab(&b.shell, cx);
    let model = model(&tab, cx);
    let m = model.read(cx);
    // The shown result is the grid's; without one, the last result (or the run's error) ends it.
    let result = shown(m.results())
        .or_else(|| m.results().len().checked_sub(1))
        .map(|i| &m.results()[i]);
    let rows = result.map_or(0, |r| r.store.rows());
    let ended = result.map_or(m.error().is_some(), |r| r.store.end().is_some());
    let end = match result.and_then(|r| r.store.end()) {
        Some(e) => end_label(e),
        None => m.error().unwrap_or("no result").to_owned(),
    };
    let heap = result.map_or(0, |r| r.store.heap_bytes());
    let has_more = m.has_more();
    if ended && b.report.hwm_loaded_kib == 0 {
        b.report.hwm_loaded_kib = hwm()?;
    }
    let step = b.driver.on_frame(now, rows as usize, has_more, ended);
    match step {
        Step::Pull => model.update(cx, |m, _| m.pull()),
        Step::Wait => {}
        Step::Finish => {
            b.report.rows = rows;
            b.report.heap_bytes = heap as u64;
            b.report.end = end;
            b.report.hwm_end_kib = hwm()?;
            b.report.first_paint_ms = b.driver.first_paint(b.run_start).map(ms);
            return Ok(true);
        }
    }
    Ok(false)
}

// Feeds the cancel driver from the first result; a cancel is timed only when it reached
// a statement still running.
fn cancel_frame(b: &mut Bench, now: Instant, cx: &mut App) -> Result<bool, String> {
    let tab = tab(&b.shell, cx);
    let model = model(&tab, cx);
    let m = model.read(cx);
    let executing = !m.results().is_empty();
    let end = m
        .results()
        .first()
        .and_then(|r| r.store.end())
        .map(end_label);
    let error = m.error().map(str::to_owned);
    let ended = end.is_some() || (!executing && error.is_some());
    match b.cancel.on_frame(now, executing, ended) {
        CancelStep::Wait => Ok(false),
        CancelStep::Cancel => {
            tab.update(cx, |t, cx| t.cancel(cx));
            Ok(false)
        }
        CancelStep::Finish(cancel) => {
            b.report.cancel_ms = cancel.map(ms);
            b.report.end = match (end, error) {
                (Some(end), _) => end,
                (None, Some(e)) => e,
                (None, None) if executing => "no end after cancel".into(),
                (None, None) => "never started".into(),
            };
            b.report.hwm_end_kib = hwm()?;
            Ok(true)
        }
    }
}

// The tabs mode: open tabs one by one, load each through the auto-load gate to where it stops by
// itself, and sample RssAnon and the ledger as the driver asks.
fn tabs_frame(
    b: &mut Bench,
    now: Instant,
    window: &mut Window,
    cx: &mut App,
) -> Result<bool, String> {
    // The window draws its warm frames before the baseline sample, as other modes do before Run.
    if b.warmup.run_start().is_none() {
        b.warmup.on_frame(now);
        return Ok(false);
    }
    let shell = b.shell.clone();
    let tabs: Vec<Entity<QueryTab>> = shell.read(cx).tabs().to_vec();
    let models: Vec<Entity<TabModel>> = tabs.iter().map(|t| model(t, cx)).collect();
    // A tab that failed holds too little, so its samples would mislead; the case ends here.
    for (t, m) in tabs.iter().zip(&models) {
        let m = m.read(cx);
        if let Some(why) = tab_failure(m.error(), first_end(m)) {
            return Err(format!("tab {:?}: {why}", t.read(cx).title()));
        }
    }
    let idle = models.iter().all(|m| tab_idle(m.read(cx)));
    b.tabs.set_trim_pending(!shell.read(cx).memory_trim_idle());
    match b.tabs.on_frame(tabs.len(), idle) {
        TabsStep::Wait => {}
        TabsStep::Pump => {
            for m in &models {
                m.update(cx, |m, cx| m.load_on_scroll(0, cx));
            }
        }
        TabsStep::Sample(phase) => {
            let ledger_bytes = shell.read(cx).result_ledger().total();
            let rss_anon_kib = rss_anon_kib().map_err(|e| e.to_string())?;
            b.report.samples.push(TabsSample {
                phase: phase.to_owned(),
                open: tabs.len(),
                rss_anon_kib,
                ledger_bytes,
                tabs: models
                    .iter()
                    .map(|m| {
                        let m = m.read(cx);
                        let rows = m.results().first().map_or(0, |r| r.store.rows());
                        tab_state(rows, first_end(m))
                    })
                    .collect(),
            });
        }
        TabsStep::Open => {
            let (conn, sql, cap) = (
                b.conn.clone(),
                b.config.sql.clone(),
                b.config.total_cap_bytes,
            );
            shell.update(cx, |s, cx| s.open_connection_named(&conn, window, cx));
            let tab = tab(&shell, cx);
            tab.update(cx, |t, cx| {
                t.set_sql(&sql, window, cx);
                // An edited untitled tab asks before closing; the bench's text counts as saved.
                t.mark_saved(cx);
            });
            model(&tab, cx).update(cx, |m, _| {
                m.set_max_rows(None);
                if cap.is_some() {
                    m.set_total_cap(cap);
                }
            });
            tab.update(cx, |t, cx| t.run_all(cx));
        }
        TabsStep::CloseHalf => {
            // Newest first, so each index still names the tab it did before the closes.
            for ix in closing(tabs.len()).rev() {
                shell.update(cx, |s, cx| s.close_tab_at(ix, window, cx));
            }
        }
        TabsStep::Finish => {
            b.report.end = "Complete".into();
            b.report.trim_ms = b.trims.lock().map(|t| t.clone()).unwrap_or_default();
            return Ok(true);
        }
    }
    Ok(false)
}

fn first_end(m: &TabModel) -> Option<&StatementEnd> {
    m.results().first()?.store.end()
}

// Nothing more loads by itself: the first result ended or a gate paused it. A result ends before
// its session settles, and closing a tab still running would ask, so the run must be over too.
fn tab_idle(m: &TabModel) -> bool {
    !m.running() && (first_end(m).is_some() || m.auto_load_paused(0).is_some())
}

// Wraps `release` to log how long each call takes and record it in `trims`.
fn timed(
    release: Arc<dyn Fn() + Send + Sync>,
    trims: Arc<Mutex<Vec<f64>>>,
) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        let start = Instant::now();
        release();
        let took = ms(start.elapsed());
        eprintln!("dbento-app bench: memory release took {took:.1} ms");
        if let Ok(mut t) = trims.lock() {
            t.push(took);
        }
    })
}

fn ms(d: Duration) -> f64 {
    d.as_micros() as f64 / 1000.0
}

fn finish(b: &Bench, cx: &mut App) {
    match write_report(&b.config.out, &b.report) {
        Ok(()) => b.code.set(BenchExit::Reported),
        Err(e) => {
            eprintln!("dbento-app bench: cannot write the report: {e}");
            b.code.set(BenchExit::Failed);
        }
    }
    cx.quit();
}

fn write_report(out: &Path, report: &BenchReport) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(report).map_err(|e| e.to_string())?;
    std::fs::write(out, json).map_err(|e| e.to_string())
}
