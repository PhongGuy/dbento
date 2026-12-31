//! A panic on the main thread ends the app inside the hook, and what the exit skips loses
//! nothing. libtest also ends a failed run with 101, so a child notes that its own exit ran.
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::crash_hook::{ABORTED, ENDS, installed};
use crate::support::crash_child::{Folders, child, crashing};
use dbento_app::crash::hook::{HOOK_LIMIT, HOOK_WAIT};
use dbento_app::crash::writes::InFlight;
use dbento_app::{crash, exit, quit_save};

/// Where [`leave`] notes that it ran.
static LEFT: OnceLock<PathBuf> = OnceLock::new();

/// Ends the process as `main` has it, once it has noted that it was asked to.
fn leave() -> ! {
    if let Some(left) = LEFT.get() {
        let _ = std::fs::write(left, "");
    }
    // SAFETY: _exit takes only a code and has no preconditions.
    unsafe { libc::_exit(101) }
}

/// Has a main-thread panic end this child through [`leave`].
pub(crate) fn leaves(dir: &Path) {
    LEFT.set(dir.join("left")).unwrap();
    exit::end_after_main_panic(leave);
}

pub(crate) fn left(dir: &Path) -> bool {
    dir.join("left").exists()
}

#[test]
fn child_that_leaves() {
    let Some((dir, paths)) = child("child_that_leaves") else {
        return;
    };
    leaves(&dir);
    installed(&paths);
    // A write on a disk that never answers.
    let _write = dir.join("hang").exists().then(InFlight::start);
    crashing(&dir);
    panic!("canary-payload");
}

#[test]
fn a_main_panic_ends_the_app_with_101_once_the_report_is_whole() {
    let f = Folders::new();
    let ended = f.run("crash_exit", "child_that_leaves");
    assert!(left(f.path()), "the hook ended it: {}", ended.out);
    assert_eq!(ended.status.code(), Some(101), "{}", ended.out);
    ended.within(ENDS);
    assert!(ended.out.contains("canary-payload"), "{}", ended.out);
    let text = f.report(&ended.out).text();
    assert!(text.contains("tests/crash_exit.rs:"), "{text}");
    let named = text.contains("crash_exit::child_that_leaves");
    assert!(named || cfg!(windows), "the stack is there too: {text}");
}

#[test]
fn a_write_that_never_ends_costs_the_wait_and_the_app_still_ends_with_101() {
    let f = Folders::new();
    std::fs::write(f.path().join("hang"), "").unwrap();
    let ended = f.run("crash_exit", "child_that_leaves");
    assert!(left(f.path()), "the hook ended it: {}", ended.out);
    assert_eq!(ended.status.code(), Some(101), "{}", ended.out);
    ended.within(ENDS);
    let took = ended.after_crash.unwrap();
    assert!(took >= HOOK_WAIT, "it waited for the write: {took:?}");
    let text = f.report(&ended.out).text();
    let named = text.contains("crash_exit::child_that_leaves");
    assert!(named || cfg!(windows), "the report is whole: {text}");
}

#[test]
fn child_whose_panics_are_caught() {
    let Some((dir, paths)) = child("child_whose_panics_are_caught") else {
        return;
    };
    leaves(&dir);
    installed(&paths);
    let after = std::sync::Arc::new(AtomicBool::new(false));
    let ran = std::sync::Arc::clone(&after);
    let jobs: Vec<quit_save::Job> = vec![
        Box::new(|| panic!("canary-job")),
        Box::new(move || ran.store(true, Ordering::SeqCst)),
    ];
    assert!(!quit_save::run_bounded(jobs, Duration::from_secs(10)));
    assert!(after.load(Ordering::SeqCst), "the next job ran");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let joined = rt.block_on(async { tokio::spawn(async { panic!("canary-task") }).await });
    assert!(joined.is_err(), "the task panicked");
    crash::hook::quit();
}

#[test]
fn a_panic_that_is_caught_off_the_main_thread_ends_nothing() {
    let f = Folders::new();
    let ended = f.run("crash_exit", "child_whose_panics_are_caught");
    assert!(ended.status.success(), "{}", ended.out);
    for payload in ["canary-job", "canary-task"] {
        assert!(ended.out.contains(payload), "{payload}: {}", ended.out);
    }
    assert!(!left(f.path()), "{}", ended.out);
    assert!(f.crash_files("json").is_empty(), "{}", ended.out);
}

#[test]
fn child_that_crashes_after_a_background_crash() {
    let Some((dir, paths)) = child("child_that_crashes_after_a_background_crash") else {
        return;
    };
    leaves(&dir);
    installed(&paths);
    // Fatal by its text, as std has it for one that cannot unwind, but this thread lives on, so
    // the two endings do not race.
    let crash = || panic!("panic in a function that cannot unwind");
    assert!(std::thread::spawn(crash).join().is_err());
    crashing(&dir);
    panic!("canary-second");
}

#[test]
fn a_main_panic_after_a_background_crash_still_ends_with_101_and_leaves_its_report() {
    let f = Folders::new();
    let ended = f.run("crash_exit", "child_that_crashes_after_a_background_crash");
    assert!(left(f.path()), "the hook ended it: {}", ended.out);
    assert_eq!(ended.status.code(), Some(101), "{}", ended.out);
    ended.within(ENDS);
    assert!(ended.out.contains("canary-second"), "{}", ended.out);
    let text = f.report(&ended.out).text();
    assert!(text.contains(" (background thread)\n"), "{text}");
}

fn never() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

#[test]
fn child_whose_exit_hangs() {
    let Some((dir, paths)) = child("child_whose_exit_hangs") else {
        return;
    };
    exit::end_after_main_panic(never);
    installed(&paths);
    crashing(&dir);
    panic!("canary-payload");
}

#[test]
fn an_exit_that_hangs_is_ended_by_the_watchdog() {
    let f = Folders::new();
    let ended = f.run("crash_exit", "child_whose_exit_hangs");
    let took = ended.after_crash.unwrap();
    assert!(took >= HOOK_LIMIT, "the exit was reached: {took:?}");
    aborted(&ended.status, &ended.out);
    ended.within(ABORTED);
    f.report(&ended.out);
}

#[test]
fn child_whose_hook_panics() {
    let Some((dir, paths)) = child("child_whose_hook_panics") else {
        return;
    };
    leaves(&dir);
    std::panic::set_hook(Box::new(|_| panic!("canary-hook")));
    installed(&paths);
    crashing(&dir);
    panic!("canary-payload");
}

#[test]
fn a_panic_inside_the_hook_aborts() {
    let f = Folders::new();
    let ended = f.run("crash_exit", "child_whose_hook_panics");
    aborted(&ended.status, &ended.out);
    ended.within(ABORTED);
    assert!(!left(f.path()), "{}", ended.out);
}

/// Fails unless `status` is that of an abort: no success, and not the 101 of a failed libtest run.
pub(crate) fn aborted(status: &std::process::ExitStatus, out: &str) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(status.signal(), Some(libc::SIGABRT), "{out}");
    }
    #[cfg(not(unix))]
    assert!(
        !status.success() && status.code() != Some(101),
        "{status}: {out}"
    );
}

#[cfg(unix)]
mod on_unix {
    use std::io::Write as _;
    use std::time::Duration;

    use super::{ABORTED, HOOK_WAIT, aborted, leaves, left};
    use crate::crash_hook::installed;
    use crate::exit_stop::{
        KillOnDrop, child_dir, finish, gone_within, pid_file, pid_within, prepared, spawn_child_of,
        start_proxy, wait_ready,
    };
    use crate::support::crash_child::{Folders, child, crashing, until};
    use dbento_app::app::{AppPaths, SavedState};
    use dbento_app::crash::writes::InFlight;
    use dbento_app::drafts::claim::Claim;
    use dbento_app::drafts::{Draft, Drafts};
    use dbento_app::persist::{ChangeQueue, load_json};

    /// Fills stderr, whose reader never reads, and crashes with a thread stuck in it.
    #[test]
    fn child_with_a_full_stderr() {
        let Some((dir, paths)) = child("child_with_a_full_stderr") else {
            return;
        };
        leaves(&dir);
        installed(&paths);
        std::thread::spawn(|| {
            loop {
                let _ = std::io::stderr().write_all(&[b'x'; 4096]);
            }
        });
        std::thread::sleep(Duration::from_millis(500));
        crashing(&dir);
        panic!("canary-payload");
    }

    #[test]
    fn a_hook_stuck_in_stderr_is_ended_by_the_watchdog_and_the_places_are_kept() {
        let f = Folders::new();
        let ended = f.run("crash_exit::on_unix", "child_with_a_full_stderr");
        aborted(&ended.status, "stderr was full");
        ended.within(ABORTED);
        let took = ended.after_crash.unwrap();
        assert!(took >= HOOK_WAIT, "it was not stuck: {took:?}");
        assert!(!left(f.path()), "the hook never came to its end");
        let text = f.report("").text();
        assert!(text.contains("tests/crash_exit.rs:"), "{text}");
        assert!(text.contains("\nStack:\n  not available"), "{text}");
    }

    const DRAFT: &str = "abc-1";

    #[test]
    fn child_with_work_under_way() {
        let Some(dir) = child_dir("child_with_work_under_way") else {
            return;
        };
        let paths = AppPaths::in_dir(&dir.join("state"));
        leaves(&dir);
        installed(&paths);
        start_proxy(&dir);
        let drafts = Drafts::new(paths.drafts.clone());
        let Claim::Held(_claim) = drafts.claim(DRAFT) else {
            panic!("the draft is free");
        };
        let sql = "SELECT 'typed'";
        let draft = Draft::new(DRAFT, &dir.join("ws"), "pg", None, sql);
        drafts.write(&draft).unwrap();
        std::fs::write(dir.join("ready"), "").unwrap();
        until("the parent", || dir.join("go").exists());
        let state = ChangeQueue::<SavedState>::new(paths.state.clone());
        state.push(Box::new(|s| s.history_open = true));
        let write = InFlight::start();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            state.write().unwrap();
            drop(write);
        });
        panic!("a crash with work under way");
    }

    #[test]
    fn the_exit_leaves_no_proxy_no_lock_and_no_write_undone() {
        let Some(dir) = prepared() else { return };
        let _kill = KillOnDrop(pid_file(dir.path()));
        let mut child = spawn_child_of(
            "crash_exit::on_unix",
            "child_with_work_under_way",
            dir.path(),
        );
        wait_ready(dir.path());
        let paths = AppPaths::in_dir(&dir.path().join("state"));
        let drafts = Drafts::new(paths.drafts.clone());
        let claim = drafts.claim(DRAFT);
        assert!(matches!(claim, Claim::Busy), "the child has it: {claim:?}");
        std::fs::write(dir.path().join("go"), "").unwrap();
        let (status, out) = finish(&mut child, Duration::from_secs(30));
        assert!(left(dir.path()), "the hook ended it: {out}");
        assert_eq!(status.code(), Some(101), "{out}");

        let pid = pid_within(&pid_file(dir.path()), Duration::ZERO).expect("the proxy ran");
        gone_within(pid, Duration::from_millis(500), "the proxy is left running");
        let state = load_json::<SavedState>(&paths.state);
        assert!(state.value.history_open, "the write under way ended: {out}");
        let claim = drafts.claim(DRAFT);
        assert!(matches!(claim, Claim::Held(_)), "{claim:?}");
        let kept = drafts.load(&dir.path().join("ws"));
        let texts: Vec<_> = kept.iter().map(|d| d.sql.as_str()).collect();
        assert_eq!(texts, ["SELECT 'typed'"]);
    }
}
