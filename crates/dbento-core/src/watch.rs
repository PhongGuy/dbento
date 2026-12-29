//! Watching a workspace folder for outside changes.
//!
//! `dbento.toml` and `.gitignore` are watched through a non-recursive watch on the folder,
//! `queries/` through a recursive one and `snippets/` through a non-recursive one of its own. A
//! debounced batch asks for a reread when it touches any of them; everything else in the folder
//! (temp files, `.git`) is ignored, and a rescan notice always counts. Only `snippets/` may fail to be watched
//! without ending the rest.

use notify_debouncer_full::notify::{
    Error as NotifyError, ErrorKind, EventKind, RecommendedWatcher, RecursiveMode,
};
use notify_debouncer_full::{
    DebounceEventResult, DebouncedEvent, Debouncer, RecommendedCache, new_debouncer,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

/// How long the watcher waits for a burst of file events to settle before reporting it.
pub const WATCH_DEBOUNCE: Duration = Duration::from_millis(250);

/// What the watcher reports about the workspace folder.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WatchEvent {
    /// `dbento.toml`, `.gitignore` or something under `queries/` or in `snippets/` changed; reread
    /// it.
    Changed,
    /// Watching `snippets/` stopped working, or works again; everything else is still watched.
    SnippetsWatch {
        /// Why it is not watched, readable by a person. `None` once it is, or once no real
        /// folder is left there to watch.
        problem: Option<String>,
    },
    /// Watching stopped for good; no further events follow.
    Failed {
        /// Why watching stopped, readable by a person.
        reason: String,
    },
}

/// Why a workspace folder could not be watched.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum WatchError {
    /// The folder, or `queries/` or `snippets/` in it, could not be watched.
    #[error("cannot watch {}: {message}", path.display())]
    Io {
        /// The path that could not be watched.
        path: PathBuf,
        /// The underlying error.
        message: String,
    },
    /// The system's limit on watched files was reached.
    #[error("the system's file watch limit was reached: {message}")]
    Limit {
        /// The underlying error.
        message: String,
    },
}

type FolderDebouncer = Debouncer<RecommendedWatcher, RecommendedCache>;

enum Input {
    Events(DebounceEventResult),
    Stop,
}

/// Watches one workspace folder on a thread of its own until dropped.
#[derive(Debug)]
pub struct WorkspaceWatcher {
    inputs: Sender<Input>,
    stopped: Arc<AtomicBool>,
    #[cfg(test)]
    re_placed: Arc<AtomicUsize>,
}

impl WorkspaceWatcher {
    /// Starts watching `dir`, calling `on_event` from the watcher's thread for every report.
    /// A `snippets/` that cannot be watched is reported there, and is an error from here only
    /// when trying stopped the other watches.
    ///
    /// # Errors
    ///
    /// [`WatchError::Io`] when `dir` (or its `queries/`) cannot be watched, [`WatchError::Limit`]
    /// when the system's watch limit is reached.
    pub fn start(
        dir: &Path,
        on_event: impl Fn(WatchEvent) + Send + 'static,
    ) -> Result<WorkspaceWatcher, WatchError> {
        let root = std::fs::canonicalize(dir).map_err(|e| WatchError::Io {
            path: dir.to_path_buf(),
            message: e.to_string(),
        })?;
        let queries = root.join("queries");
        let (inputs, rx) = channel();
        let events = inputs.clone();
        let mut debouncer = new_debouncer(WATCH_DEBOUNCE, None, move |r: DebounceEventResult| {
            let _ = events.send(Input::Events(r));
        })
        .map_err(|e| start_error(&root, &e))?;
        debouncer
            .watch(&root, RecursiveMode::NonRecursive)
            .map_err(|e| start_error(&root, &e))?;
        let mut placed =
            queries.is_dir() && place(&mut debouncer, &queries, RecursiveMode::Recursive)?;
        let mut snippets = SnippetsWatch::new(&root);
        let problem_at_start = snippets.place(&mut debouncer)?;
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopped);
        // Tests count re-placements to pin that an idle watcher leaves its watch alone.
        #[cfg(test)]
        let re_placed = Arc::new(AtomicUsize::new(0));
        #[cfg(test)]
        let re_placing = Arc::clone(&re_placed);
        let shown = root.clone();
        std::thread::Builder::new()
            .name("workspace-watcher".into())
            .spawn(move || {
                let emit = |e: WatchEvent| {
                    if !flag.load(Ordering::SeqCst) {
                        on_event(e);
                    }
                };
                if let Some(e) = problem_at_start {
                    emit(e);
                }
                // Ends on Stop or a failure; ending drops the debouncer and its watches.
                while let Ok(Input::Events(result)) = rx.recv() {
                    if flag.load(Ordering::SeqCst) {
                        return;
                    }
                    let events = match result {
                        Ok(events) => events,
                        // Only the watch limit is fatal; other stream errors leave watching intact.
                        Err(errors) => match errors
                            .iter()
                            .find(|e| matches!(e.kind, ErrorKind::MaxFilesWatch))
                        {
                            Some(e) => {
                                return emit(WatchEvent::Failed {
                                    reason: e.to_string(),
                                });
                            }
                            None => continue,
                        },
                    };
                    if !root.is_dir() {
                        return emit(WatchEvent::Failed {
                            reason: "the workspace folder was removed or moved".to_owned(),
                        });
                    }
                    // A replaced queries/ leaves a dead watch, so a change naming it, or a folder
                    // that came or went, places the recursive watch afresh.
                    if replaces(&events, &queries) || placed != queries.is_dir() {
                        #[cfg(test)]
                        re_placing.fetch_add(1, Ordering::SeqCst);
                        // The old watch may already be gone with its folder (WatchNotFound).
                        if placed {
                            let _ = debouncer.unwatch(&queries);
                        }
                        placed = queries.is_dir()
                            && match place(&mut debouncer, &queries, RecursiveMode::Recursive) {
                                Ok(p) => p,
                                Err(e) => {
                                    return emit(WatchEvent::Failed {
                                        reason: e.to_string(),
                                    });
                                }
                            };
                    }
                    // Before `Changed`, so the reread sees files written ahead of the new watch.
                    if snippets.is_stale(&events) {
                        #[cfg(test)]
                        re_placing.fetch_add(1, Ordering::SeqCst);
                        match snippets.place(&mut debouncer) {
                            Ok(report) => report.into_iter().for_each(emit),
                            Err(e) => {
                                return emit(WatchEvent::Failed {
                                    reason: e.to_string(),
                                });
                            }
                        }
                    }
                    if batch_counts(&root, &events) {
                        emit(WatchEvent::Changed);
                    }
                }
            })
            .map_err(|e| WatchError::Io {
                path: shown,
                message: e.to_string(),
            })?;
        Ok(WorkspaceWatcher {
            inputs,
            stopped,
            #[cfg(test)]
            re_placed,
        })
    }
}

impl Drop for WorkspaceWatcher {
    fn drop(&mut self) {
        // The flag silences the callback at once and `Stop` wakes the thread so it ends now.
        // The notify handler holds a sender too, so the channel never disconnects on its own.
        // There is no join, so dropping inside the callback cannot deadlock.
        self.stopped.store(true, Ordering::SeqCst);
        let _ = self.inputs.send(Input::Stop);
    }
}

// The watch on snippets/ and why it is missing, if it is.
struct SnippetsWatch {
    path: PathBuf,
    placed: bool,
    problem: Option<String>,
}

impl SnippetsWatch {
    fn new(root: &Path) -> SnippetsWatch {
        SnippetsWatch {
            path: root.join("snippets"),
            placed: false,
            problem: None,
        }
    }

    // A link is no snippets folder: following one could watch any folder on the machine.
    fn is_real_folder(&self) -> bool {
        std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.is_dir())
    }

    // The rule queries/ follows. A folder that could not be watched stays unplaced, so every
    // later batch finds it stale and tries again.
    fn is_stale(&self, events: &[DebouncedEvent]) -> bool {
        replaces(events, &self.path)
            || self.placed != self.is_real_folder()
            || self.problem.is_some()
    }

    // Places the watch afresh; returns a report only when the problem changed, and an error when
    // nothing else is watched any more either.
    fn place(&mut self, d: &mut FolderDebouncer) -> Result<Option<WatchEvent>, WatchError> {
        let mut calls = Vec::new();
        if self.placed {
            calls.push(d.unwatch(&self.path));
        }
        let result = if self.is_real_folder() {
            place(d, &self.path, RecursiveMode::NonRecursive)
        } else {
            Ok(false)
        };
        match result {
            Ok(true) => calls.push(Ok(())),
            Ok(false) => {}
            // Taking the failed watch back starts the stream it may have stopped.
            Err(_) => calls.push(d.unwatch(&self.path)),
        }
        if let Some(e) = rest_stopped(calls) {
            return Err(start_error(&self.path, &e));
        }
        self.placed = matches!(result, Ok(true));
        let problem = result.err().map(|e| e.to_string());
        if problem == self.problem {
            return Ok(None);
        }
        self.problem.clone_from(&problem);
        Ok(Some(WatchEvent::SnippetsWatch { problem }))
    }
}

// Why the other folders are not watched after `calls` to watch or unwatch one, oldest first. On
// macOS all share one stream, which each call stops and starts again, so the last call that did
// anything decides. WatchNotFound did nothing: the watch may have gone with its folder.
fn rest_stopped(calls: impl IntoIterator<Item = Result<(), NotifyError>>) -> Option<NotifyError> {
    calls.into_iter().fold(None, |stopped, call| match call {
        Ok(()) => None,
        Err(e) if matches!(e.kind, ErrorKind::WatchNotFound) => stopped,
        Err(e) => Some(e),
    })
}

// Places a watch on a folder the caller just saw; false means it is gone again, and the next
// batch tries again.
fn place(d: &mut FolderDebouncer, dir: &Path, mode: RecursiveMode) -> Result<bool, WatchError> {
    match d.watch(dir, mode) {
        Ok(()) => Ok(true),
        Err(e) if gone(&e) => Ok(false),
        Err(e) => Err(start_error(dir, &e)),
    }
}

fn gone(e: &NotifyError) -> bool {
    matches!(e.kind, ErrorKind::PathNotFound)
        || matches!(&e.kind, ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
}

fn start_error(path: &Path, e: &NotifyError) -> WatchError {
    if matches!(e.kind, ErrorKind::MaxFilesWatch) {
        WatchError::Limit {
            message: e.to_string(),
        }
    } else {
        WatchError::Io {
            path: path.to_path_buf(),
            message: e.to_string(),
        }
    }
}

// Only a non-access event naming `dir` itself can have replaced it. Reads of the folder,
// including the walk that placing a recursive watch does, must not ask again, or the watch is
// rebuilt forever.
fn replaces(events: &[DebouncedEvent], dir: &Path) -> bool {
    events
        .iter()
        .any(|e| !matches!(e.kind, EventKind::Access(_)) && e.paths.iter().any(|p| p == dir))
}

// A rescan notice, or any non-access event on dbento.toml, on either folder or below one, or on
// .gitignore, which a team's sync goes by.
fn batch_counts(root: &Path, events: &[DebouncedEvent]) -> bool {
    let files = [root.join("dbento.toml"), root.join(".gitignore")];
    let folders = [root.join("queries"), root.join("snippets")];
    let counts = |p: &PathBuf| files.contains(p) || folders.iter().any(|dir| p.starts_with(dir));
    events.iter().any(|e| {
        e.need_rescan() || (!matches!(e.kind, EventKind::Access(_)) && e.paths.iter().any(counts))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify_debouncer_full::notify::event::{
        AccessKind, AccessMode, CreateKind, Event, Flag, ModifyKind, RemoveKind, RenameMode,
    };
    use std::time::Instant;

    fn ev(kind: EventKind, path: &Path) -> DebouncedEvent {
        DebouncedEvent::new(
            Event::new(kind).add_path(path.to_path_buf()),
            Instant::now(),
        )
    }

    #[test]
    fn only_a_change_to_queries_itself_re_places_its_watch() {
        let q = Path::new("/w/queries");
        let re_places = |kinds: &[EventKind]| {
            let events: Vec<DebouncedEvent> = kinds.iter().map(|k| ev(*k, q)).collect();
            replaces(&events, q)
        };
        assert!(
            !re_places(&[
                EventKind::Access(AccessKind::Open(AccessMode::Any)),
                EventKind::Access(AccessKind::Close(AccessMode::Read)),
                EventKind::Access(AccessKind::Read),
            ]),
            "a read_dir of queries"
        );
        assert!(
            re_places(&[EventKind::Create(CreateKind::Folder)]),
            "queries created"
        );
        assert!(
            re_places(&[EventKind::Remove(RemoveKind::Folder)]),
            "queries removed"
        );
        assert!(
            re_places(&[EventKind::Modify(ModifyKind::Name(RenameMode::To))]),
            "queries renamed into place"
        );
        assert!(
            re_places(&[
                EventKind::Access(AccessKind::Open(AccessMode::Any)),
                EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            ]),
            "a rename among reads"
        );
        assert!(
            !replaces(
                &[ev(EventKind::Create(CreateKind::File), &q.join("a.sql"))],
                q
            ),
            "a file below queries"
        );
    }

    #[test]
    fn an_idle_watcher_keeps_its_queries_watch() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("queries/lite")).unwrap();
        std::fs::write(tmp.path().join("queries/lite/a.sql"), "SELECT 1").unwrap();
        let w = WorkspaceWatcher::start(tmp.path(), |_| {}).unwrap();
        std::thread::sleep(WATCH_DEBOUNCE * 6);
        assert_eq!(
            w.re_placed.load(Ordering::SeqCst),
            0,
            "the watcher's own reads of queries/ must not tear its watch down"
        );
    }

    #[test]
    fn which_batches_ask_for_a_reread() {
        let root = Path::new("/w");
        let q = root.join("queries");
        let counts = |e: DebouncedEvent| batch_counts(root, &[e]);
        assert!(
            counts(ev(
                EventKind::Modify(ModifyKind::Any),
                &root.join("dbento.toml")
            )),
            "dbento.toml"
        );
        assert!(
            counts(ev(EventKind::Create(CreateKind::Folder), &q)),
            "queries itself"
        );
        for kind in [
            EventKind::Modify(ModifyKind::Any),
            EventKind::Remove(RemoveKind::File),
        ] {
            assert!(counts(ev(kind, &root.join(".gitignore"))), "the rules");
        }
        assert!(
            counts(ev(EventKind::Create(CreateKind::File), &q.join("a/b.sql"))),
            "deep in queries"
        );
        assert!(
            !counts(ev(
                EventKind::Access(AccessKind::Any),
                &root.join("dbento.toml")
            )),
            "a read"
        );
        assert!(
            !counts(ev(
                EventKind::Create(CreateKind::File),
                &root.join(".dbento.toml.edit.tmp")
            )),
            "temp file"
        );
        assert!(
            !counts(ev(
                EventKind::Create(CreateKind::Folder),
                &root.join(".git")
            )),
            ".git"
        );
        assert!(
            !counts(ev(
                EventKind::Create(CreateKind::Folder),
                &root.join("queries2")
            )),
            "lookalike"
        );
        let rescan = DebouncedEvent::new(
            Event::new(EventKind::Other).set_flag(Flag::Rescan),
            Instant::now(),
        );
        assert!(batch_counts(root, &[rescan]), "a path-less rescan notice");
    }

    #[test]
    fn an_idle_watcher_keeps_its_snippets_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("snippets");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("rec.sql"), "SELECT 1").unwrap();
        let (tx, rx) = channel();
        let w = WorkspaceWatcher::start(tmp.path(), move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        // What a reload does: list the folder and read its files.
        for _ in 0..3 {
            let loaded = crate::snippet::WorkspaceSnippets::load(tmp.path());
            assert!(loaded.problems().is_empty());
            std::thread::sleep(WATCH_DEBOUNCE * 2);
        }
        assert_eq!(
            w.re_placed.load(Ordering::SeqCst),
            0,
            "reads replace nothing"
        );
        assert!(rx.try_recv().is_err(), "and ask for no reload");
    }

    #[test]
    fn a_stream_that_did_not_start_again_stops_the_rest() {
        let ok = || Ok(());
        let missing = || Err(NotifyError::watch_not_found());
        let broken = || Err(NotifyError::new(ErrorKind::WatchStartFailed));
        for (calls, stopped) in [
            (vec![], false),
            (vec![ok()], false),
            (vec![missing()], false),
            (vec![broken()], true),
            (vec![ok(), broken()], true),
            // A later call that found nothing to do started nothing either.
            (vec![broken(), missing()], true),
            (vec![broken(), ok()], false),
        ] {
            let shown = format!("{calls:?}");
            assert_eq!(rest_stopped(calls).is_some(), stopped, "{shown}");
        }
    }

    #[test]
    fn snippets_count_like_queries() {
        let root = Path::new("/w");
        let s = root.join("snippets");
        let counts = |kind, at: &Path| batch_counts(root, &[ev(kind, at)]);
        let made = EventKind::Create(CreateKind::File);
        assert!(counts(EventKind::Create(CreateKind::Folder), &s), "itself");
        assert!(counts(made, &s.join("rec.sql")), "a file in it");
        assert!(
            !counts(EventKind::Access(AccessKind::Any), &s.join("rec.sql")),
            "a read"
        );
        assert!(!counts(made, &root.join("snippets.bak")), "a lookalike");
    }
}

#[cfg(test)]
mod measure {
    use notify_debouncer_full::notify::RecursiveMode;
    use notify_debouncer_full::{DebounceEventResult, new_debouncer};
    use std::path::Path;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    use super::WATCH_DEBOUNCE;

    fn batches(rx: &Receiver<DebounceEventResult>, root: &Path) {
        while let Ok(r) = rx.recv_timeout(Duration::from_millis(800)) {
            match r {
                Ok(events) => {
                    println!("  batch");
                    for e in events {
                        let paths: Vec<String> = e
                            .paths
                            .iter()
                            .map(|p| p.strip_prefix(root).unwrap_or(p).display().to_string())
                            .collect();
                        let rescan = if e.need_rescan() { " rescan" } else { "" };
                        println!("    {:?} {paths:?}{rescan}", e.kind);
                    }
                }
                Err(errors) => println!("  errors {errors:?}"),
            }
        }
    }

    #[test]
    #[ignore = "a measurement: run with --ignored --nocapture and record the output"]
    fn measure_recursive_queries_watch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let queries = root.join("queries");
        std::fs::create_dir_all(queries.join("lite")).unwrap();
        std::fs::write(root.join("dbento.toml"), "dbento = 1\n").unwrap();
        let (tx, rx) = channel();
        let mut d = new_debouncer(WATCH_DEBOUNCE, None, move |r| {
            let _ = tx.send(r);
        })
        .unwrap();
        d.watch(&root, RecursiveMode::NonRecursive).unwrap();
        d.watch(&queries, RecursiveMode::Recursive).unwrap();
        let step = |what: &str| println!("{what}");

        step("new subfolder with a file, written at once");
        std::fs::create_dir_all(queries.join("new/sub")).unwrap();
        std::fs::write(queries.join("new/sub/a.sql"), "SELECT 1").unwrap();
        batches(&rx, &root);
        step("second write in the new subfolder");
        std::fs::write(queries.join("new/sub/a.sql"), "SELECT 2").unwrap();
        batches(&rx, &root);
        step("queries renamed away, a new one made with a file");
        std::fs::rename(&queries, root.join("old-queries")).unwrap();
        std::fs::create_dir_all(queries.join("lite")).unwrap();
        std::fs::write(queries.join("lite/b.sql"), "SELECT 3").unwrap();
        batches(&rx, &root);
        step("write in the new queries before re-placing");
        std::fs::write(queries.join("lite/b.sql"), "SELECT 4").unwrap();
        batches(&rx, &root);
        step("write in the moved-away folder");
        std::fs::write(root.join("old-queries/lite/x.sql"), "SELECT 5").unwrap();
        batches(&rx, &root);
        println!("unwatch {:?}", d.unwatch(&queries));
        println!("watch {:?}", d.watch(&queries, RecursiveMode::Recursive));
        step("write in the new queries after re-placing");
        std::fs::write(queries.join("lite/b.sql"), "SELECT 6").unwrap();
        batches(&rx, &root);
        step("write in the moved-away folder after re-placing");
        std::fs::write(root.join("old-queries/lite/x.sql"), "SELECT 7").unwrap();
        batches(&rx, &root);
        step("queries removed, then recreated with a file");
        std::fs::remove_dir_all(&queries).unwrap();
        batches(&rx, &root);
        std::fs::create_dir_all(queries.join("lite")).unwrap();
        std::fs::write(queries.join("lite/c.sql"), "SELECT 8").unwrap();
        batches(&rx, &root);
        step("dbento.toml saved by rename-over");
        std::fs::write(root.join(".dbento.toml.swp"), "dbento = 1\n# x\n").unwrap();
        std::fs::rename(root.join(".dbento.toml.swp"), root.join("dbento.toml")).unwrap();
        batches(&rx, &root);
        step("siblings: temp file, .git, its HEAD");
        std::fs::write(root.join(".dbento.toml.edit.tmp"), "x").unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref").unwrap();
        batches(&rx, &root);
    }
}
