//! The other ways a run ends: which of them leave a crash report, and that none of them hangs.
#[cfg(unix)]
use std::io::Write as _;
use std::time::Duration;

#[cfg(unix)]
use crate::crash_hook::ENDS;
use crate::crash_hook::{ABORTED, installed};
use crate::support::crash_child::{Folders, child, crashing, everything, first_panic, until};
use dbento_app::crash;
#[cfg(unix)]
use dbento_app::crash::hook::HOOK_WAIT;
use dbento_app::crash::writes::InFlight;

/// A panic a task survives, on a thread with a telling name.
fn survived_panic() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("canary-thread")
        .build()
        .unwrap();
    let joined = rt.block_on(async { tokio::spawn(async { panic!("canary-payload") }).await });
    assert!(joined.is_err(), "the task panicked");
}

#[test]
fn child_survived_then_main_panic() {
    let Some((dir, paths)) = child("child_survived_then_main_panic") else {
        return;
    };
    installed(&paths);
    survived_panic();
    crashing(&dir);
    panic!("canary-payload");
}

#[test]
fn a_panic_the_app_survived_is_told_with_the_one_that_ended_it() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_survived_then_main_panic");
    let text = f.report(&ended.out).text();
    let before = "\nShortly before: crates/dbento-app/tests/crash_endings.rs:";
    assert!(text.contains(before), "{text}");
    assert!(text.contains(" (background thread, "), "{text}");
    assert!(text.contains("\nStack of the earlier error:\n"), "{text}");
    let all = everything(&f, &ended.out);
    assert!(!all.contains("canary"), "{all}");
}

#[test]
fn child_survived_then_quit() {
    let Some((_, paths)) = child("child_survived_then_quit") else {
        return;
    };
    installed(&paths);
    survived_panic();
    crash::hook::quit();
}

#[test]
fn a_clean_quit_after_a_survived_panic_leaves_nothing() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_survived_then_quit");
    assert!(ended.status.success(), "{}", ended.out);
    let left = std::fs::read_dir(f.paths().crashes).unwrap().count();
    assert_eq!(left, 0, "no report and no lock");
}

extern "C" fn cannot_unwind() {
    panic!("canary-payload");
}

#[test]
fn child_background_abort() {
    let Some((dir, paths)) = child("child_background_abort") else {
        return;
    };
    installed(&paths);
    crashing(&dir);
    let _ = std::thread::spawn(cannot_unwind).join();
}

// How a background panic ends the app on macOS and Windows, whose job threads cannot unwind.
#[test]
fn a_background_panic_that_cannot_unwind_is_told_with_its_cause() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_background_abort");
    assert!(!ended.status.success(), "{}", ended.out);
    let text = f.report(&ended.out).text();
    assert!(text.contains(" (background thread)\n"), "{text}");
    let cause = "\nShortly before: crates/dbento-app/tests/crash_endings.rs:";
    assert!(text.contains(cause), "{text}");
}

/// Panics when dropped, so an unwinding thread panics again.
struct SecondPanic;
impl Drop for SecondPanic {
    fn drop(&mut self) {
        panic!("canary-second");
    }
}

fn panic_twice() {
    let _second = SecondPanic;
    first_panic();
}

#[test]
fn child_main_panics_while_unwinding() {
    let Some((dir, paths)) = child("child_main_panics_while_unwinding") else {
        return;
    };
    installed(&paths);
    crashing(&dir);
    panic_twice();
}

#[test]
fn a_second_panic_while_unwinding_is_printed_and_the_first_is_reported() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_main_panics_while_unwinding");
    assert!(!ended.status.success(), "{}", ended.out);
    ended.within(ABORTED);
    for payload in ["canary-first", "canary-second"] {
        assert!(ended.out.contains(payload), "{payload}: {}", ended.out);
    }
    let text = f.report(&ended.out).text();
    let place = "\nWhere: crates/dbento-app/tests/support/crash_child.rs:";
    assert!(text.contains(place), "{text}");
    assert!(!text.contains("Shortly before"), "{text}");
}

#[test]
fn child_background_panics_while_unwinding() {
    let Some((_, paths)) = child("child_background_panics_while_unwinding") else {
        return;
    };
    installed(&paths);
    let _ = std::thread::spawn(panic_twice).join();
}

#[test]
fn a_background_panic_while_unwinding_is_told_with_the_one_that_began_it() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_background_panics_while_unwinding");
    assert!(!ended.status.success(), "{}", ended.out);
    let text = f.report(&ended.out).text();
    let cause = "\nShortly before: crates/dbento-app/tests/support/crash_child.rs:";
    assert!(text.contains(cause), "{text}");
}

#[test]
fn child_that_quits_while_a_crash_waits() {
    let Some((dir, paths)) = child("child_that_quits_while_a_crash_waits") else {
        return;
    };
    installed(&paths);
    // Keeps the crashing thread in its hook, as a slow disk does.
    let _write = InFlight::start();
    std::thread::spawn(cannot_unwind);
    until("the report", || {
        let files = std::fs::read_dir(&paths.crashes).unwrap();
        let mut names = files.map(|f| f.unwrap().path());
        names.any(|p| p.extension().is_some_and(|e| e == "json"))
    });
    crash::hook::quit();
    std::fs::write(dir.join("quit"), "").unwrap();
}

#[test]
fn a_quit_while_another_thread_crashes_keeps_the_report() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_that_quits_while_a_crash_waits");
    assert!(f.path().join("quit").exists(), "it quit: {}", ended.out);
    let text = f.report(&ended.out).text();
    assert!(text.contains(" (background thread)\n"), "{text}");
}

#[test]
fn child_that_ends_without_a_panic() {
    let Some((dir, paths)) = child("child_that_ends_without_a_panic") else {
        return;
    };
    installed(&paths);
    if dir.join("abort").exists() {
        std::process::abort();
    }
    std::fs::write(dir.join("ready"), "").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

#[test]
fn an_abort_or_a_kill_is_not_called_a_crash() {
    let f = Folders::new();
    std::fs::write(f.path().join("abort"), "").unwrap();
    let ended = f.run("crash_endings", "child_that_ends_without_a_panic");
    assert!(!ended.status.success(), "{}", ended.out);
    assert!(f.crash_files("json").is_empty());

    let f = Folders::new();
    let mut running = f.spawn("crash_endings", "child_that_ends_without_a_panic");
    until("the child", || f.path().join("ready").exists());
    running.0.kill().unwrap();
    running.end(f.path());
    assert!(f.crash_files("json").is_empty());
}

/// Fills stderr, whose reader never reads, and crashes with a thread stuck in it.
#[cfg(unix)]
#[test]
fn child_with_a_stuck_stderr() {
    let Some((dir, paths)) = child("child_with_a_stuck_stderr") else {
        return;
    };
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

#[cfg(unix)]
#[test]
fn a_stuck_stderr_costs_the_stack_and_never_hangs() {
    let f = Folders::new();
    let ended = f.run("crash_endings", "child_with_a_stuck_stderr");
    ended.within(ABORTED);
    let took = ended.after_crash.unwrap();
    assert!(took >= HOOK_WAIT, "it was not stuck: {took:?}");
    let text = f.report(&ended.out).text();
    assert!(text.contains("crash_endings.rs:"), "{text}");
    assert!(text.contains("\nStack:\n  not available"), "{text}");
}

#[cfg(unix)]
#[test]
fn child_in_a_read_only_folder() {
    let Some((dir, paths)) = child("child_in_a_read_only_folder") else {
        return;
    };
    dbento_app::exit::install_panic_hook(Some(&paths));
    crashing(&dir);
    panic!("canary-payload");
}

#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_written_costs_only_the_report() {
    let f = Folders::new();
    let state = f.path().join("state");
    let mode = |mode| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o500);
    let ended = f.run("crash_endings", "child_in_a_read_only_folder");
    mode(0o700);
    assert!(!ended.status.success(), "{}", ended.out);
    ended.within(ENDS);
    assert!(f.crash_files("json").is_empty(), "{}", ended.out);
}
