//! The app's query history: entries queued on the main thread and written in order off it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError, Weak};
use std::time::{Duration, Instant};

use dbento_core::{
    Engine, ExecuteError, History, HistoryEntry, HistoryError, HistoryFilter, HistoryOutcome,
};
use futures_util::FutureExt as _;
use futures_util::future::Shared;
use gpui_kit::{App, AppContext as _, Context, Entity, Global, Task};

use crate::crash::writes::InFlight;
use crate::file_lock::{Locked, Locker, POLL, try_share};
use crate::quit_save::{Job, report};
use crate::runner::{StatementEnd, StopReason};
use crate::tab_model::Aftermath;

// How long a quit waits for the history's locks at a signal or the end of a session, which
// leaves little time.
const QUIT_WAIT: Duration = Duration::from_millis(250);

/// How long a quit waits for them once the user has closed the window.
pub const CLOSED_WAIT: Duration = Duration::from_secs(4);

/// The history file as the app uses it, opened lazily on the first write or read.
pub struct HistoryLog {
    path: PathBuf,
    history: Arc<Mutex<Option<History>>>,
    queue: Arc<Mutex<Vec<HistoryEntry>>>,
    // Whether the newest job has yet to take the queue, so entries added now are its to write.
    waiting: Arc<AtomicBool>,
    newest: Option<Shared<Task<u64>>>,
    written: u64,
}

impl HistoryLog {
    /// A log over the history file at `path`; nothing is opened yet.
    pub fn new(path: PathBuf) -> HistoryLog {
        HistoryLog {
            path,
            history: Arc::new(Mutex::new(None)),
            queue: Arc::new(Mutex::new(Vec::new())),
            waiting: Arc::default(),
            newest: None,
            written: 0,
        }
    }

    /// Queues `entries` and writes the queue in order off the main thread; notifies once
    /// something was written.
    pub fn append(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) {
        self.write(entries, cx).detach();
    }

    /// `append`, as a task that ends once `entries` are written. The write starts in this turn,
    /// so a crash in it still waits for them, and goes on when the task is dropped.
    pub(crate) fn write(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) -> Task<()> {
        if entries.is_empty() {
            return Task::ready(());
        }
        lock(&self.queue).extend(entries);
        let joins = self.waiting.swap(true, Ordering::SeqCst);
        let job = match &self.newest {
            Some(job) if joins => job.clone(),
            _ => self.start_job(cx),
        };
        cx.spawn(async move |_, _| {
            job.await;
        })
    }

    // Starts a job that writes the queue, and counts what it wrote whoever waits for it.
    fn start_job(&mut self, cx: &mut Context<Self>) -> Shared<Task<u64>> {
        let (path, history, queue, waiting) = (
            self.path.clone(),
            Arc::clone(&self.history),
            Arc::clone(&self.queue),
            Arc::clone(&self.waiting),
        );
        let in_flight = InFlight::start();
        let job = cx.background_spawn(async move {
            let _in_flight = in_flight;
            write_queue(&path, &history, &queue, &waiting)
        });
        let job = job.shared();
        self.newest = Some(job.clone());
        let ended = job.clone();
        cx.spawn(async move |this, cx| {
            let written = ended.await;
            let _ = this.update(cx, |log, cx| {
                if written > 0 {
                    log.written += written;
                    cx.notify();
                }
            });
        })
        .detach();
        job
    }

    /// Up to `limit` entries matching `filter`, newest first, read off the main thread; none
    /// when the file cannot be opened.
    pub fn recent(&self, filter: HistoryFilter, limit: usize, cx: &App) -> Task<Vec<HistoryEntry>> {
        let (path, history) = (self.path.clone(), Arc::clone(&self.history));
        cx.background_executor().spawn(async move {
            let mut slot = lock(&history);
            opened(&path, &mut slot).map_or_else(Vec::new, |h| h.recent(&filter, limit))
        })
    }

    /// How many entries this log has written so far.
    pub fn written(&self) -> u64 {
        self.written
    }
}

// What a quit needs of one log. Weak, since a write under way owns the queue until it ends: a
// closed window's log is found here only while something of it is unwritten.
struct Known {
    path: PathBuf,
    history: Weak<Mutex<Option<History>>>,
    queue: Weak<Mutex<Vec<HistoryEntry>>>,
}

#[derive(Default)]
struct Logs(Vec<Known>);
impl Global for Logs {}

/// Has a quit write what is left of `log`, its window closed or not.
pub(crate) fn finish_at_quit(log: &Entity<HistoryLog>, cx: &mut App) {
    let log = log.read(cx);
    let known = Known {
        path: log.path.clone(),
        history: Arc::downgrade(&log.history),
        queue: Arc::downgrade(&log.queue),
    };
    let logs = &mut cx.default_global::<Logs>().0;
    logs.retain(|known| known.queue.strong_count() > 0);
    logs.push(known);
}

/// One job per log that is open or has a write left. Each writes what is queued when it runs,
/// after any write under way, and waits longer once the user has `closed` the last window; what
/// it cannot write by then is skipped and logged.
pub(crate) fn quit_jobs(closed: bool, cx: &App) -> Vec<Job> {
    let Some(logs) = cx.try_global::<Logs>() else {
        return Vec::new();
    };
    let wait = if closed { CLOSED_WAIT } else { QUIT_WAIT };
    let live = (logs.0.iter())
        .filter_map(|k| Some((k.path.clone(), k.history.upgrade()?, k.queue.upgrade()?)));
    live.map(|(path, history, queue)| -> Job {
        Box::new(move || flush(&path, &history, &queue, wait))
    })
    .collect()
}

/// How a statement's end reads in the history: `raw` as the runner reported it on `engine`, and
/// `after`, the [`Aftermath::of`] that end. A stopped write that may have been saved is recorded
/// as failed with that doubt, never as cancelled.
pub fn history_outcome(
    raw: &StatementEnd,
    engine: Option<Engine>,
    after: &Aftermath,
) -> HistoryOutcome {
    let unsure = match after {
        Aftermath::Unsure(text) => Some(text),
        Aftermath::Plain
        | Aftermath::NotSaved
        | Aftermath::Dropped { .. }
        | Aftermath::Held
        | Aftermath::Failed(_) => None,
    };
    let cancelled = || match unsure {
        Some(text) => HistoryOutcome::Failed {
            message: text.clone(),
        },
        None => HistoryOutcome::Cancelled,
    };
    match raw {
        // It ran to its end; which rows the tab kept is not the statement's story.
        StatementEnd::Complete(o) | StatementEnd::Truncated(o)
            if let Aftermath::Dropped {
                returned: Some(rows),
                ..
            } = after =>
        {
            HistoryOutcome::Ok {
                rows: *rows,
                truncated: false,
                rows_affected: o.rows_affected,
            }
        }
        StatementEnd::Complete(o) | StatementEnd::Truncated(o) => HistoryOutcome::Ok {
            rows: o.rows,
            truncated: o.truncated,
            rows_affected: o.rows_affected,
        },
        // Plan results are never recorded, so `Planned` does not reach here in practice.
        StatementEnd::Skipped | StatementEnd::Planned => HistoryOutcome::Skipped,
        StatementEnd::Stopped { rows, reason } => match reason {
            StopReason::User | StopReason::NewRun | StopReason::Closed => cancelled(),
            StopReason::MemoryBudget => HistoryOutcome::Ok {
                rows: *rows,
                truncated: true,
                rows_affected: None,
            },
            StopReason::Lost => HistoryOutcome::Failed {
                message: match unsure {
                    Some(text) => format!("session stopped; {text}"),
                    None => "session stopped".into(),
                },
            },
        },
        StatementEnd::Failed(ExecuteError::Cancelled) => cancelled(),
        StatementEnd::Failed(e) => HistoryOutcome::Failed {
            message: after.failure_text(e, engine),
        },
    }
}

// Takes the whole queue while holding the history lock, so concurrent writers keep append
// order; returns how many entries were written. Entries that cannot be written are dropped.
fn write_queue(
    path: &std::path::Path,
    history: &Mutex<Option<History>>,
    queue: &Mutex<Vec<HistoryEntry>>,
    waiting: &AtomicBool,
) -> u64 {
    let mut slot = lock(history);
    // Before the queue is taken, so an entry this job misses starts the next one; after the lock,
    // so a disk that hangs holds one waiting job and no more.
    waiting.store(false, Ordering::SeqCst);
    let entries = std::mem::take(&mut *lock(queue));
    // Nothing queued opens no file, which opening would create.
    if entries.is_empty() {
        return 0;
    }
    let Some(h) = opened(path, &mut slot) else {
        return 0;
    };
    let mut written = 0;
    let mut warned = false;
    for entry in &entries {
        match h.append(entry) {
            Ok(()) => written += 1,
            Err(e) if !warned => {
                warned = true;
                report(&format!("cannot write the query history: {e}"));
            }
            Err(_) => {}
        }
    }
    written
}

// Writes `queue` as `write_queue` does, but gives up on its locks after `wait`. Nothing is
// written without the lock, since a compaction under way would drop it.
fn flush(
    path: &Path,
    history: &Mutex<Option<History>>,
    queue: &Mutex<Vec<HistoryEntry>>,
    wait: Duration,
) {
    let start = Instant::now();
    let left = || wait.saturating_sub(start.elapsed());
    let skipped = |why: &str| report(&format!("the last query history was not kept: {why}"));
    let mut slot = loop {
        match history.try_lock() {
            Ok(slot) => break slot,
            Err(TryLockError::Poisoned(slot)) => break slot.into_inner(),
            Err(TryLockError::WouldBlock) if left().is_zero() => {
                return skipped("an earlier write has not ended");
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(POLL),
        }
    };
    let entries = std::mem::take(&mut *lock(queue));
    if entries.is_empty() {
        return;
    }
    let Some(h) = opened(path, &mut slot) else {
        return;
    };
    // Even asking can hang on a network disk, so a helper thread asks first. Its own handle is
    // closed again, since on Windows it could keep this one from writing.
    let locker = Locker::with_try(try_share);
    match locker.lock_within(path, left(), left()) {
        Locked::Held(_) => {}
        Locked::Busy => return skipped("another process holds the file"),
        Locked::NoAnswer => return skipped("the disk did not answer"),
        Locked::Unavailable(e) => return skipped(&e.to_string()),
    }
    for entry in &entries {
        loop {
            match h.try_append(entry) {
                Ok(()) => break,
                Err(HistoryError::Locked { .. }) if !left().is_zero() => std::thread::sleep(POLL),
                Err(e) => return skipped(&e.to_string()),
            }
        }
    }
}

// The open history in `slot`, opening it first when needed; an open failure is logged.
fn opened<'a>(path: &std::path::Path, slot: &'a mut Option<History>) -> Option<&'a mut History> {
    if slot.is_none() {
        match History::open(path) {
            Ok(h) => *slot = Some(h),
            Err(e) => report(&format!("cannot write the query history: {e}")),
        }
    }
    slot.as_mut()
}

// A poisoned lock still guards plain data, so a panicked writer does not stop the log.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    fn queued(path: &Path) -> HistoryLog {
        let log = HistoryLog::new(path.to_path_buf());
        lock(&log.queue).push(HistoryEntry::new(
            SystemTime::now(),
            Path::new("/ws"),
            "lite",
            "SELECT 1",
            Duration::ZERO,
            HistoryOutcome::Cancelled,
        ));
        log
    }
    fn entry() -> HistoryEntry {
        lock(&queued(Path::new("unused")).queue).remove(0)
    }
    /// An open log over `path` that a quit knows of.
    fn registered(path: &Path, cx: &mut gpui_kit::TestAppContext) -> Entity<HistoryLog> {
        let log = cx.new(|_| HistoryLog::new(path.to_path_buf()));
        cx.update(|cx| finish_at_quit(&log, cx));
        log
    }
    fn jobs(closed: bool, cx: &mut gpui_kit::TestAppContext) -> Vec<Job> {
        cx.update(|cx| quit_jobs(closed, cx))
    }
    fn kept(path: &Path) -> usize {
        let history = History::open(path).unwrap();
        history.recent(&HistoryFilter::default(), 10).len()
    }

    #[test]
    fn a_flush_does_not_wait_long_for_a_write_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let log = queued(&dir.path().join("history.jsonl"));
        let writing = Arc::clone(&log.history);
        let busy = lock(&writing);
        let (done, ended) = std::sync::mpsc::channel();
        let start = Instant::now();
        std::thread::spawn(move || {
            flush(&log.path, &log.history, &log.queue, QUIT_WAIT);
            let _ = done.send(());
        });
        ended
            .recv_timeout(CLOSED_WAIT - Duration::from_secs(1))
            .expect("the flush gives up");
        assert!(start.elapsed() >= Duration::from_millis(250), "it waits");
        drop(busy);
    }

    #[test]
    fn a_flush_lands_once_a_compaction_ends_within_its_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let log = queued(&path);
        let other = std::fs::File::create(&path).unwrap();
        other.lock().unwrap();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                other.unlock().unwrap();
            });
            flush(&log.path, &log.history, &log.queue, QUIT_WAIT);
        });
        assert_eq!(kept(&path), 1);
    }

    #[test]
    fn a_closed_window_has_time_left_after_the_wait_for_its_history() {
        assert!(QUIT_WAIT < CLOSED_WAIT);
        assert!(CLOSED_WAIT < crate::quit_save::CLOSED_LIMIT);
    }

    #[gpui_kit::test]
    fn a_closed_log_has_a_job_only_while_a_write_is_left(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let log = registered(&path, cx);
        assert_eq!(jobs(true, cx).len(), 1, "an open log may get entries yet");
        // No task runs until parked, so this write is one that has not begun.
        log.update(cx, |log, cx| log.append(vec![entry()], cx));
        cx.update(|_| drop(log));
        let left = jobs(true, cx);
        assert_eq!(left.len(), 1, "its write is left");
        left.into_iter().for_each(|job| job());
        assert_eq!(kept(&path), 1);
        cx.run_until_parked();
        assert_eq!(kept(&path), 1, "written once");
        assert!(jobs(true, cx).is_empty(), "nothing is left");
    }

    #[gpui_kit::test]
    fn a_new_log_prunes_the_dead_ones(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        for _ in 0..3 {
            let log = registered(&path, cx);
            cx.update(|_| drop(log));
        }
        let _open = registered(&path, cx);
        cx.update(|cx| assert_eq!(cx.global::<Logs>().0.len(), 1));
    }

    // The earlier write ends after a second of a close, but not before a session's end gave up.
    #[gpui_kit::test]
    fn only_a_close_waits_a_second_for_an_earlier_write(cx: &mut gpui_kit::TestAppContext) {
        for (closed, expected) in [(false, 0), (true, 1)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("history.jsonl");
            let log = registered(&path, cx);
            let history = log.update(cx, |log, _| {
                lock(&log.queue).push(entry());
                Arc::clone(&log.history)
            });
            let (holds, held) = std::sync::mpsc::channel();
            let (end, ends) = std::sync::mpsc::channel::<()>();
            let longest = Duration::from_secs(if closed { 1 } else { 30 });
            let earlier = std::thread::spawn(move || {
                let _busy = lock(&history);
                holds.send(()).unwrap();
                let _ = ends.recv_timeout(longest);
            });
            held.recv().unwrap();
            let left = jobs(closed, cx);
            assert_eq!(left.len(), 1);
            let start = Instant::now();
            left.into_iter().for_each(|job| job());
            let took = start.elapsed();
            assert_eq!(kept(&path), expected, "closed: {closed}");
            assert!(took < CLOSED_WAIT, "closed: {closed}: {took:?}");
            drop(end);
            earlier.join().unwrap();
            cx.update(|_| drop(log));
        }
    }

    #[gpui_kit::test]
    fn entries_share_the_job_that_waits_and_are_counted_once(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let entry = || lock(&queued(&path).queue).remove(0);
        let log = cx.new(|_| HistoryLog::new(path.clone()));
        let (first, second) = log.update(cx, |log, cx| {
            let first = log.write(vec![entry()], cx);
            assert!(log.waiting.load(Ordering::SeqCst), "its job waits");
            (first, log.write(vec![entry(), entry()], cx))
        });
        cx.run_until_parked();
        assert!(first.is_ready() && second.is_ready(), "both are told");
        assert_eq!(log.read_with(cx, |log, _| log.written()), 3);
        assert_eq!(kept(&path), 3);
        // Nothing waits now, so the next entry has a job of its own.
        let third = log.update(cx, |log, cx| log.write(vec![entry()], cx));
        cx.run_until_parked();
        assert!(third.is_ready());
        assert_eq!(kept(&path), 4);
    }

    #[gpui_kit::test]
    fn a_write_is_counted_when_nobody_waits_for_it(cx: &mut gpui_kit::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let entry = || lock(&queued(&path).queue).remove(0);
        let log = cx.new(|_| HistoryLog::new(path.clone()));
        // The one that starts the job and the one that joins it, both dropped at once.
        log.update(cx, |log, cx| {
            drop(log.write(vec![entry()], cx));
            drop(log.write(vec![entry()], cx));
        });
        cx.run_until_parked();
        assert_eq!(log.read_with(cx, |log, _| log.written()), 2);
        assert_eq!(kept(&path), 2);
    }
}
