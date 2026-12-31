//! What a fatal panic leaves behind. Each scenario runs in a child of this test binary, since a
//! panic hook is the whole process's.
use std::time::Duration;

use crate::support::crash_child::{Folders, child, crashing, everything, first_panic, until};
use dbento_app::app::AppPaths;
use dbento_app::{crash, exit};

/// Longer than the hook may run, with room for a slow machine to start and reap the process.
pub(crate) const ENDS: Duration = Duration::from_millis(3500);

/// As `ENDS`, for a child that aborts: macOS lets its crash reporter look at the process first, and
/// Windows its Error Reporting, which gets every abort of std's.
pub(crate) const ABORTED: Duration = if cfg!(any(target_os = "macos", windows)) {
    Duration::from_secs(10)
} else {
    ENDS
};

/// Installs the hook as `main` does and waits until the helper holds its lock.
pub(crate) fn installed(paths: &AppPaths) {
    exit::install_panic_hook(Some(paths));
    until("the run's lock", || {
        std::fs::read_dir(&paths.crashes).is_ok_and(|d| d.count() > 0)
    });
}

#[test]
fn child_main_panic() {
    let Some((dir, paths)) = child("child_main_panic") else {
        return;
    };
    installed(&paths);
    if dir.join("off").exists() {
        crash::set_enabled(false);
    }
    crashing(&dir);
    panic!("canary-payload {}", dir.display());
}

#[test]
fn a_main_panic_leaves_a_report_with_its_place() {
    let f = Folders::new();
    let ended = f.run("crash_hook", "child_main_panic");
    assert!(!ended.status.success(), "{}", ended.out);
    ended.within(ENDS);
    let text = f.report(&ended.out).text();
    // Also what CI checks on Windows, where the compiler writes the path with backslashes.
    let place = "\nWhere: crates/dbento-app/tests/crash_hook.rs:";
    assert!(text.contains(place), "{text}");
    assert!(text.contains(" (main thread)\n"), "{text}");
    assert!(!text.contains("Shortly before"), "{text}");
    let all = everything(&f, &ended.out);
    assert!(!all.contains("canary"), "{all}");
}

#[test]
fn child_that_outlives_its_crash() {
    let Some((dir, paths)) = child("child_that_outlives_its_crash") else {
        return;
    };
    installed(&paths);
    let caught = std::panic::catch_unwind(|| panic!("canary-payload"));
    assert!(caught.is_err(), "it panicked");
    // The names may take longer than a hook waits, so this process lives until it is told.
    until("the parent", || dir.join("seen").exists());
    crash::hook::quit();
}

#[cfg(not(windows))]
#[test]
fn a_build_with_names_gives_the_stack_and_a_later_quit_removes_the_report() {
    let f = Folders::new();
    let running = f.spawn("crash_hook", "child_that_outlives_its_crash");
    let name = "\n  integration::crash_hook::child_that_outlives_its_crash";
    until("the stack", || {
        let files = f.crash_files("json");
        let report = files.first().and_then(|p| dbento_core::crash::read(p));
        report.is_some_and(|r| r.text().contains(name))
    });
    let text = f.report("").text();
    let first = text.split_once("\nStack:\n  ").unwrap().1;
    assert!(first.starts_with("integration::crash_hook::"), "{text}");
    std::fs::write(f.path().join("seen"), "").unwrap();
    let ended = running.end(f.path());
    assert!(ended.status.success(), "{}", ended.out);
    let left = std::fs::read_dir(f.paths().crashes).unwrap().count();
    assert_eq!(left, 0, "the run survived its panic: {}", ended.out);
}

#[test]
fn child_that_crashes_twice() {
    let Some((dir, paths)) = child("child_that_crashes_twice") else {
        return;
    };
    installed(&paths);
    assert!(std::panic::catch_unwind(first_panic).is_err());
    crashing(&dir);
    panic!("canary-second");
}

#[test]
fn a_second_main_panic_is_printed_and_the_first_keeps_the_report() {
    let f = Folders::new();
    let ended = f.run("crash_hook", "child_that_crashes_twice");
    assert!(!ended.status.success(), "{}", ended.out);
    ended.within(ENDS);
    for payload in ["canary-first", "canary-second"] {
        assert!(ended.out.contains(payload), "{payload}: {}", ended.out);
    }
    let text = f.report(&ended.out).text();
    let place = "\nWhere: crates/dbento-app/tests/support/crash_child.rs:";
    assert!(text.contains(place), "{text}");
    let whole = text.contains("first_panic\n");
    assert!(whole || cfg!(windows), "the first one's stack: {text}");
    let all = everything(&f, &ended.out);
    assert!(!all.contains("canary"), "{all}");
}

#[test]
fn no_report_is_written_while_they_are_off() {
    // Off here, off in the file as another window saved it, and a file that cannot be read.
    let off: [(&str, &str); 3] = [
        ("off", ""),
        ("state/settings.json", r#"{"crash_reports":false}"#),
        ("state/settings.json", "{"),
    ];
    for (file, text) in off {
        let f = Folders::new();
        std::fs::write(f.path().join(file), text).unwrap();
        let ended = f.run("crash_hook", "child_main_panic");
        assert!(!ended.status.success(), "{file} {text}: {}", ended.out);
        assert!(f.crash_files("json").is_empty(), "{file} {text}");
        assert!(f.crash_files("lock").is_empty(), "{file} {text}");
    }
    // A file that does not say is a yes.
    let f = Folders::new();
    std::fs::write(f.path().join("state/settings.json"), "{}").unwrap();
    let ended = f.run("crash_hook", "child_main_panic");
    f.report(&ended.out);
}
