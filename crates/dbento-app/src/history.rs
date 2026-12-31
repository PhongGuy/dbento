//! The app's query history: entries queued on the main thread and written in order off it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use dbento_core::{
    Engine, ExecuteError, History, HistoryEntry, HistoryError, HistoryFilter, HistoryOutcome,
};
use gpui_kit::{App, AppContext as _, Context, Task};

use crate::file_lock::{Locked, Locker, POLL, try_share};
use crate::quit_save::{Job, report};
use crate::runner::{StatementEnd, StopReason};
use crate::tab_model::Aftermath;

// How long a quit waits for the history's locks: the state is written after it, and a quit has a
// second for all of it.
const QUIT_WAIT: Duration = Duration::from_millis(250);

/// The history file as the app uses it, opened lazily on the first write or read.
pub struct HistoryLog {
    path: PathBuf,
    history: Arc<Mutex<Option<History>>>,
    queue: Arc<Mutex<Vec<HistoryEntry>>>,
    written: u64,
}

impl HistoryLog {
    /// A log over the history file at `path`; nothing is opened yet.
    pub fn new(path: PathBuf) -> HistoryLog {
        HistoryLog {
            path,
            history: Arc::new(Mutex::new(None)),
            queue: Arc::new(Mutex::new(Vec::new())),
            written: 0,
        }
    }

    /// Queues `entries` and writes the queue in order off the main thread; notifies once
    /// something was written.
    pub fn append(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) {
        self.write(entries, cx).detach();
    }

    /// `append`, as a task that ends once `entries` are written. Dropping it stops the write,
    /// which leaves them to the next one.
    pub(crate) fn write(&mut self, entries: Vec<HistoryEntry>, cx: &mut Context<Self>) -> Task<()> {
        if entries.is_empty() {
            return Task::ready(());
        }
        lock(&self.queue).extend(entries);
        let (path, history, queue) = (
            self.path.clone(),
            Arc::clone(&self.history),
            Arc::clone(&self.queue),
        );
        cx.spawn(async move |this, cx| {
            let written = cx
                .background_spawn(async move { write_queue(&path, &history, &queue) })
                .await;
            let _ = this.update(cx, |log, cx| {
                if written > 0 {
                    log.written += written;
                    cx.notify();
                }
            });
        })
    }

    /// Writes whatever is queued when it runs, after any write already under way. For a quit: what
    /// another process or that write keeps it from for `QUIT_WAIT` is skipped and logged.
    pub(crate) fn flush_job(&self) -> Job {
        let (path, history, queue) = (
            self.path.clone(),
            Arc::clone(&self.history),
            Arc::clone(&self.queue),
        );
        Box::new(move || flush(&path, &history, &queue))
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
) -> u64 {
    let mut slot = lock(history);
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

// Writes `queue` as `write_queue` does, but gives up on its locks after `QUIT_WAIT`. Nothing is
// written without the lock, since a compaction under way would drop it.
fn flush(path: &Path, history: &Mutex<Option<History>>, queue: &Mutex<Vec<HistoryEntry>>) {
    let start = Instant::now();
    let left = || QUIT_WAIT.saturating_sub(start.elapsed());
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
        let flush = log.flush_job();
        let start = Instant::now();
        std::thread::spawn(move || {
            flush();
            let _ = done.send(());
        });
        ended
            .recv_timeout(Duration::from_secs(5))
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
            log.flush_job()();
        });
        assert_eq!(kept(&path), 1);
    }
}
