//! What a quit writes before the process ends: for each window still open the typed SQL as
//! drafts, the history still queued, the layout and the state, then the settings and the AI
//! limits. A closed window wrote its drafts and state before it went; its history is not waited
//! for. It also removes the crash reports that were dealt with. Nothing is asked.

use std::io::Write as _;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, Global, Subscription, WeakEntity};

use crate::ai_settings;
use crate::crash;
use crate::exit;
use crate::settings_store;
use crate::shell::Shell;

/// One write a quit still owes, run off the main thread.
pub type Job = Box<dyn FnOnce() + Send>;

/// How long a quit waits for its writes once the user has closed the window: nobody sees it wait.
pub const CLOSED_LIMIT: Duration = Duration::from_secs(5);

/// How long it waits at a signal or the end of a session. The rest of the quit must still fit in
/// [`exit::BACKSTOP`]; a second signal cuts the writes off at [`exit::SECOND_GRACE`].
pub const SESSION_LIMIT: Duration = Duration::from_millis(1800);

/// Whether this quit comes from a closed window, not from a signal or around an open one, as at
/// the end of a session.
pub(crate) fn after_close(cx: &App) -> bool {
    cx.windows().is_empty() && exit::signalled().is_none()
}

fn keep_limit(closed: bool) -> Duration {
    if closed { CLOSED_LIMIT } else { SESSION_LIMIT }
}

// Every main window opened, and the hook that saves them.
struct QuitSave {
    shells: Vec<(AnyWindowHandle, WeakEntity<Shell>)>,
    _quit: Subscription,
}
impl Global for QuitSave {}

/// Registers the save that runs when the app quits; a second call changes nothing. Quit hooks
/// run in the order they were registered, so this comes before the one that starts an update.
pub fn install(cx: &mut App) {
    if cx.has_global::<QuitSave>() {
        return;
    }
    // GPUI waits at most 200 ms for a quit hook's future, so the work is done in the body.
    let quit = cx.on_app_quit(|cx| {
        save(cx);
        async {}
    });
    cx.set_global(QuitSave {
        shells: Vec::new(),
        _quit: quit,
    });
}

/// Adds the window of `shell` to what a quit saves, installing the save if nothing has.
pub fn register(window: AnyWindowHandle, shell: WeakEntity<Shell>, cx: &mut App) {
    install(cx);
    cx.global_mut::<QuitSave>().shells.push((window, shell));
}

fn save(cx: &mut App) {
    let shells = cx.global::<QuitSave>().shells.clone();
    let mut jobs = Vec::new();
    for (window, shell) in shells {
        let through_window = window.update(cx, |_, window, cx| {
            shell.update(cx, |s, cx| s.quit_jobs(Some(window), cx))
        });
        // A window that cannot be reached costs its bounds, never the text typed in it.
        jobs.extend(match through_window {
            Ok(Ok(jobs)) => jobs,
            _ => shell
                .update(cx, |s, cx| s.quit_jobs(None, cx))
                .unwrap_or_default(),
        });
    }
    // Removing files waits for nobody, so it goes before the saves that may.
    jobs.extend(crash::notice::quit_job(cx));
    // After what was typed, since they may wait for another process. An AI edit can wait longer
    // for one than a session's end lasts, so it goes last and costs nothing else its time.
    jobs.extend(settings_store::quit_job(cx));
    jobs.extend(ai_settings::quit_jobs(cx));
    if !run_bounded(jobs, keep_limit(after_close(cx))) {
        report("the last changes were not all written before the app quit");
    }
    exit::work_kept();
}

/// Runs `jobs` in order on a helper thread and waits at most `limit`; whether all of them
/// ended without a panic, which costs only its own job. False as well when the thread cannot
/// start.
pub fn run_bounded(jobs: Vec<Job>, limit: Duration) -> bool {
    let (done, ended) = mpsc::channel();
    let helper = thread::Builder::new()
        .name("dbento-quit-save".into())
        .spawn(move || {
            // Each job owns what it writes, so one that breaks leaves nothing half done for the rest.
            let ran = |job: Job| panic::catch_unwind(AssertUnwindSafe(job)).is_ok();
            let failed = jobs.into_iter().filter_map(|job| (!ran(job)).then_some(()));
            let _ = done.send(failed.count() == 0);
        });
    helper.is_ok() && ended.recv_timeout(limit) == Ok(true)
}

/// Says `what` on stderr, which may be gone after a hangup: a failed print must not panic here.
pub(crate) fn report(what: &str) {
    let _ = writeln!(std::io::stderr(), "dbento: {what}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_window_leaves_the_saves_more_time_than_a_session_that_ends() {
        assert_eq!(keep_limit(true), CLOSED_LIMIT);
        assert_eq!(keep_limit(false), SESSION_LIMIT);
        assert!(SESSION_LIMIT < CLOSED_LIMIT);
    }

    // Stopping the proxies takes up to 500 ms, the crash hook and GPUI 200 ms each.
    #[test]
    fn a_session_that_ends_leaves_the_rest_of_the_quit_its_time() {
        assert!(SESSION_LIMIT + Duration::from_millis(900) < exit::BACKSTOP);
    }
}
