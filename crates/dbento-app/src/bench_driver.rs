//! The bench's frame-by-frame decisions and its report, kept free of GPUI so they test
//! without a window. The `bench` feature's window loop feeds [`Driver`] one frame at a time.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::runner::{StatementEnd, StopReason};

/// How the bench process ends: its exit code, and its last line on stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BenchExit {
    /// The event loop ended before any report or error, as on a window close.
    #[default]
    Unreported,
    /// An error ended the bench and has already been printed.
    Failed,
    /// The report was written.
    Reported,
}

impl BenchExit {
    /// The process exit code: 0 only when the report was written.
    pub fn code(self) -> i32 {
        match self {
            BenchExit::Reported => 0,
            BenchExit::Unreported | BenchExit::Failed => 2,
        }
    }

    /// The reason still to print; only an unreported exit has not said why.
    pub fn message(self) -> Option<&'static str> {
        (self == BenchExit::Unreported).then_some("event loop ended before the report")
    }
}

/// One stderr line for a log record.
pub fn log_line(level: log::Level, target: &str, message: &str) -> String {
    format!("dbento-app bench: {level} {target}: {message}")
}

/// Writes `Warn` and worse to stderr through [`log_line`].
pub struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "{}",
                log_line(record.level(), record.target(), &record.args().to_string())
            );
        }
    }

    fn flush(&self) {}
}

/// The logger the bench installs, so gpui's own errors reach stderr.
pub static STDERR_LOG: StderrLog = StderrLog;

/// What the window loop does this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Ask for one more batch of the parked result.
    Pull,
    /// Nothing to do; rows are on their way.
    Wait,
    /// Write the report and quit.
    Finish,
}

/// Loads every row, stamping the frame that first showed rows, and finishes at the end.
#[derive(Debug, Default)]
pub struct Driver {
    done: bool,
    // The frame that first had rows; the frame after it is when they were on screen.
    paint_armed: bool,
    painted: Option<Instant>,
}

impl Driver {
    /// A driver at the start of a run.
    pub fn new() -> Driver {
        Driver::default()
    }

    /// One frame: `rows` loaded, `has_more` (parked with rows to pull), `ended` (statement
    /// or run done). A result that ends before its first rows were painted waits one frame.
    pub fn on_frame(&mut self, now: Instant, rows: usize, has_more: bool, ended: bool) -> Step {
        if self.done {
            return Step::Finish;
        }
        // Rows handed to the grid this frame are drawn by it, so the next frame stamps them.
        if self.paint_armed && self.painted.is_none() {
            self.painted = Some(now);
        }
        if rows > 0 {
            self.paint_armed = true;
        }
        if !ended {
            return if has_more { Step::Pull } else { Step::Wait };
        }
        if rows == 0 || self.painted.is_some() {
            self.done = true;
            return Step::Finish;
        }
        Step::Wait
    }

    /// Time from `run_start` to the frame that showed the first rows, once stamped.
    pub fn first_paint(&self, run_start: Instant) -> Option<Duration> {
        self.painted.map(|t| t.saturating_duration_since(run_start))
    }
}

/// Frames a fresh window draws before the bench presses Run. A fresh window's first two
/// frames are slow and would otherwise be charged to first paint, as a user never sees.
pub const WARM_FRAMES: usize = 60;

/// Counts a fresh window's frames and fires Run once they are drawn.
#[derive(Debug)]
pub struct Warmup {
    frames: usize,
    seen: usize,
    run: Option<Instant>,
}

impl Warmup {
    /// A warm-up that fires Run on the `frames`-th frame.
    pub fn new(frames: usize) -> Warmup {
        Warmup {
            frames,
            seen: 0,
            run: None,
        }
    }

    /// One frame; true on the frame that should press Run.
    pub fn on_frame(&mut self, now: Instant) -> bool {
        if self.run.is_some() {
            return false;
        }
        self.seen += 1;
        if self.seen < self.frames {
            return false;
        }
        self.run = Some(now);
        true
    }

    /// When Run fired, once it has.
    pub fn run_start(&self) -> Option<Instant> {
        self.run
    }
}

/// What the cancel loop does this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelStep {
    /// Nothing yet.
    Wait,
    /// Cancel the running statement now.
    Cancel,
    /// Done: the cancel's time to the end, or `None` when no cancel reached a running
    /// statement or the end never came.
    Finish(Option<Duration>),
}

/// Waits for the statement to execute, cancels it 500 ms later, and times the end.
#[derive(Debug)]
pub struct CancelDriver {
    run_start: Instant,
    started: Option<Instant>,
    cancelled: Option<Instant>,
}

impl CancelDriver {
    const AFTER: Duration = Duration::from_millis(500);
    const CAP: Duration = Duration::from_secs(10);

    /// A driver for a run started at `run_start`.
    pub fn new(run_start: Instant) -> CancelDriver {
        CancelDriver {
            run_start,
            started: None,
            cancelled: None,
        }
    }

    /// One frame: `executing` (the statement has begun), `ended` (it or the run has ended).
    /// A statement that ends before its cancel was sent finishes with no cancel time, and
    /// one with no end 10 s after the latest of run, start and cancel finishes the same way.
    pub fn on_frame(&mut self, now: Instant, executing: bool, ended: bool) -> CancelStep {
        if ended {
            return CancelStep::Finish(self.cancelled.map(|c| now.saturating_duration_since(c)));
        }
        if executing && self.started.is_none() {
            self.started = Some(now);
        }
        let since = |t: Instant| now.saturating_duration_since(t);
        let latest = self.cancelled.or(self.started).unwrap_or(self.run_start);
        if since(latest) > Self::CAP {
            return CancelStep::Finish(None);
        }
        match (self.started, self.cancelled) {
            (Some(started), None) if since(started) >= Self::AFTER => {
                self.cancelled = Some(now);
                CancelStep::Cancel
            }
            _ => CancelStep::Wait,
        }
    }
}

/// Frames the tabs bench waits after closing tabs, so freed memory is returned before sampling.
pub const SETTLE_FRAMES: usize = 30;

/// What the tabs loop does this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabsStep {
    /// Open one more tab and run the statement in it.
    Open,
    /// Let the open tabs keep loading.
    Pump,
    /// Nothing to do; closed tabs are settling.
    Wait,
    /// Take a memory sample tagged with this phase: "fill", "closed" or "reopen".
    Sample(&'static str),
    /// Close the newest half of the open tabs, as [`closing`] names them.
    CloseHalf,
    /// Write the report and quit.
    Finish,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabsPhase {
    Fill,
    Closed,
}

/// Fills `tabs` tabs one at a time, sampling each once it settles, then closes half and
/// reopens to full `cycles` times, sampling after each close.
#[derive(Debug)]
pub struct TabsDriver {
    tabs: usize,
    cycles: usize,
    phase: TabsPhase,
    sampled: bool,
    finished_cycles: usize,
    settle: usize,
    trim_pending: bool,
    done: bool,
}

impl TabsDriver {
    /// A driver at the start of a run, with no tabs open.
    pub fn new(tabs: usize, cycles: usize) -> TabsDriver {
        TabsDriver {
            tabs,
            cycles,
            phase: TabsPhase::Fill,
            sampled: false,
            finished_cycles: 0,
            settle: 0,
            trim_pending: false,
            done: false,
        }
    }

    /// Whether a release of freed memory is pending or running; the closed sample waits for it.
    pub fn set_trim_pending(&mut self, pending: bool) {
        self.trim_pending = pending;
    }

    /// One frame: `open` tabs are open, and `idle` when none will load more by itself.
    pub fn on_frame(&mut self, open: usize, idle: bool) -> TabsStep {
        if self.done {
            return TabsStep::Finish;
        }
        match self.phase {
            TabsPhase::Closed => {
                self.settle += 1;
                // A pending trim would leave the freed pages in the sample.
                if self.settle < SETTLE_FRAMES || self.trim_pending {
                    return TabsStep::Wait;
                }
                // The cycle counts once its closed sample is taken.
                self.finished_cycles += 1;
                self.sampled = true;
                self.phase = TabsPhase::Fill;
                TabsStep::Sample("closed")
            }
            TabsPhase::Fill if !idle => TabsStep::Pump,
            TabsPhase::Fill if !self.sampled => {
                self.sampled = true;
                TabsStep::Sample(if self.finished_cycles == 0 {
                    "fill"
                } else {
                    "reopen"
                })
            }
            TabsPhase::Fill if open < self.tabs => {
                self.sampled = false;
                TabsStep::Open
            }
            TabsPhase::Fill if self.finished_cycles == self.cycles => {
                self.done = true;
                TabsStep::Finish
            }
            TabsPhase::Fill => {
                self.phase = TabsPhase::Closed;
                self.settle = 0;
                TabsStep::CloseHalf
            }
        }
    }
}

/// The tab indices CloseHalf closes: the newest `open / 2`.
pub fn closing(open: usize) -> std::ops::Range<usize> {
    open - open / 2..open
}

/// One memory sample of the tabs bench.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabsSample {
    /// "fill", "closed" or "reopen".
    pub phase: String,
    /// Tabs open when sampled.
    pub open: usize,
    /// The process's anonymous resident pages, in KiB.
    pub rss_anon_kib: u64,
    /// The result ledger's bytes.
    pub ledger_bytes: u64,
    /// What each open tab holds, in tab order, as [`tab_state`] words it.
    #[serde(default)]
    pub tabs: Vec<String>,
}

/// Why a tab did not load as asked: its session error, or a first result that failed or was
/// stopped. `None` while it loads, waits at a gate or ended well.
pub fn tab_failure(error: Option<&str>, end: Option<&StatementEnd>) -> Option<String> {
    error.map(str::to_owned).or_else(|| {
        end.filter(|e| matches!(e, StatementEnd::Failed(_) | StatementEnd::Stopped { .. }))
            .map(end_label)
    })
}

/// A settled tab's rows and how it ended: "N rows Complete", or "N rows paused" without an end.
pub fn tab_state(rows: u64, end: Option<&StatementEnd>) -> String {
    let end = end.map_or_else(|| "paused".to_owned(), end_label);
    format!("{rows} rows {end}")
}

/// What a bench run measures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BenchMode {
    /// Load a whole result, timing first paint and memory.
    Load,
    /// Start a statement and time its cancel.
    Cancel,
    /// Open, close and reopen tabs, sampling memory against the result ledger.
    Tabs,
}

/// The job `xtask app-bench` hands the app, as JSON at the path in `DBENTO_APP_BENCH`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchConfig {
    /// The case name, copied into the report.
    pub case: String,
    /// What to measure.
    pub mode: BenchMode,
    /// The workspace connection to run on: "pg" or "lite".
    pub connection: String,
    /// The statement to run.
    pub sql: String,
    /// Where to write the [`BenchReport`].
    pub out: PathBuf,
    /// Tabs mode: how many tabs to fill.
    #[serde(default)]
    pub tabs: usize,
    /// Tabs mode: how many close-half and reopen cycles to run.
    #[serde(default)]
    pub cycles: usize,
    /// Tabs mode: the total results cap to set; `None` keeps the app's default cap.
    #[serde(default)]
    pub total_cap_bytes: Option<u64>,
}

/// One case's measurements. Its JSON field names are the contract with `xtask app-bench`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct BenchReport {
    /// The case name from the config.
    pub case: String,
    /// Rows loaded.
    pub rows: u64,
    /// The result store's heap bytes at the end.
    pub heap_bytes: u64,
    /// VmHWM just before the run, in KiB.
    pub hwm_before_kib: u64,
    /// VmHWM once every row was loaded, in KiB.
    pub hwm_loaded_kib: u64,
    /// VmHWM at the end, in KiB.
    pub hwm_end_kib: u64,
    /// Run to the frame that showed the first rows.
    pub first_paint_ms: Option<f64>,
    /// Cancel to the statement's end; `None` when it did not end in time.
    pub cancel_ms: Option<f64>,
    /// How the statement ended, as [`end_label`] reads it.
    pub end: String,
    /// Tabs mode: the memory samples in the order taken.
    #[serde(default)]
    pub samples: Vec<TabsSample>,
    /// How long each release of freed memory took, in ms, in the order run.
    #[serde(default)]
    pub trim_ms: Vec<f64>,
}

/// "Complete", "Truncated", "Skipped", "Planned", "Failed: <error>", or "Stopped: " plus user,
/// new run, closed, lost or memory budget.
pub fn end_label(end: &StatementEnd) -> String {
    match end {
        StatementEnd::Complete(_) => "Complete".into(),
        StatementEnd::Truncated(_) => "Truncated".into(),
        StatementEnd::Skipped => "Skipped".into(),
        StatementEnd::Planned => "Planned".into(),
        StatementEnd::Failed(e) => format!("Failed: {e}"),
        StatementEnd::Stopped { reason, .. } => {
            let why = match reason {
                StopReason::User => "user",
                StopReason::NewRun => "new run",
                StopReason::Closed => "closed",
                StopReason::Lost => "lost",
                StopReason::MemoryBudget => "memory budget",
            };
            format!("Stopped: {why}")
        }
    }
}

/// The connection a bench config names, declared or `parent/database`, or why it cannot run.
pub fn bench_connection(ws: &dbento_core::Workspace, name: &str) -> Result<String, String> {
    match ws.resolve(name) {
        Ok(conn) => Ok(conn.name().to_owned()),
        Err(dbento_core::ResolveError::NotFound { .. }) => Err(format!(
            "no connection {name:?}: is its target variable set?"
        )),
        Err(e) => Err(e.to_string()),
    }
}
