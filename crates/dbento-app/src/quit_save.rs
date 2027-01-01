//! What a quit writes before the process ends, however the quit was asked for: typed SQL as
//! drafts, the history still queued, the window's layout and state, the AI limits and the
//! settings. It also removes the crash reports that were dealt with. Nothing is asked.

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

/// How long a quit waits for its writes; it ends before [`exit::SECOND_GRACE`] does.
pub const KEEP_LIMIT: Duration = Duration::from_secs(1);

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
    // After what was typed, since they may wait for another process. A lost limit is worse than
    // a lost look, so the settings come last.
    jobs.extend(ai_settings::quit_jobs(cx));
    jobs.extend(settings_store::quit_job(cx));
    if !run_bounded(jobs, KEEP_LIMIT) {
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
