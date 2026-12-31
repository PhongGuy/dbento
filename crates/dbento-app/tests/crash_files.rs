//! The folder of crash reports: which files a start removes, and who may show one.
use std::fs::File;
use std::path::Path;
use std::time::{Duration, SystemTime};

use dbento_app::crash::files::{claim, lock_path, new_run, prune, report_path};
use dbento_app::file_lock::try_take;
use dbento_core::crash::{Place, Report, ThreadKind, valid_run, write};

/// The name of the `n`th run, as a run makes it.
fn run(n: u32) -> String {
    format!("18d5a0b1c2d3e4f5-1f-{n:x}")
}
/// A report of a run that ended `age` seconds ago, told apart by its line.
fn seed(dir: &Path, run: &str, line: u32, age: u64) {
    let place = Place::new("crates/a.rs", line, 1);
    write(dir, run, &Report::new(ThreadKind::Main, place)).unwrap();
    File::create(lock_path(dir, run)).unwrap();
    for path in [report_path(dir, run), lock_path(dir, run)] {
        aged(&path, age);
    }
}
fn aged(path: &Path, secs: u64) {
    let file = File::options().write(true).open(path).unwrap();
    let then = SystemTime::now() - Duration::from_secs(secs);
    file.set_modified(then).unwrap();
}
fn names(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let mut names: Vec<_> = entries
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn every_run_has_a_name_of_its_own() {
    let (a, b) = (new_run(), new_run());
    assert_ne!(a, b);
    assert!(valid_run(&a) && valid_run(&b), "{a} {b}");
}

#[test]
fn a_start_keeps_the_newest_three_reports() {
    let dir = tempfile::tempdir().unwrap();
    for n in 1..=5u32 {
        seed(dir.path(), &run(n), n, u64::from(n) * 100);
    }
    std::fs::write(dir.path().join(format!("{}.tmp", run(4))), "half a report").unwrap();
    prune(dir.path(), SystemTime::now());
    let kept: Vec<_> = (1..=3)
        .flat_map(|n| ["json", "lock"].map(|kind| format!("{}.{kind}", run(n))))
        .collect();
    assert_eq!(names(dir.path()), kept);
}

#[test]
fn a_start_removes_only_old_locks_no_one_holds() {
    let dir = tempfile::tempdir().unwrap();
    let live = try_take(&lock_path(dir.path(), &run(1))).unwrap().unwrap();
    aged(&lock_path(dir.path(), &run(1)), 3600);
    for (n, age) in [(2, 61), (3, 30)] {
        File::create(lock_path(dir.path(), &run(n))).unwrap();
        aged(&lock_path(dir.path(), &run(n)), age);
    }
    std::fs::write(dir.path().join("Not ours.lock"), "").unwrap();
    aged(&dir.path().join("Not ours.lock"), 3600);
    prune(dir.path(), SystemTime::now());
    let (live_lock, new) = (format!("{}.lock", run(1)), format!("{}.lock", run(3)));
    assert_eq!(names(dir.path()), [live_lock, new, "Not ours.lock".into()]);
    drop(live);
}

#[test]
fn a_live_runs_report_is_neither_pruned_nor_claimed() {
    let dir = tempfile::tempdir().unwrap();
    for n in 1..=4u32 {
        seed(dir.path(), &run(n), n, u64::from(n) * 100);
    }
    let live = try_take(&lock_path(dir.path(), &run(4))).unwrap().unwrap();
    prune(dir.path(), SystemTime::now());
    assert!(report_path(dir.path(), &run(4)).exists());
    assert_eq!(claim(dir.path()).len(), 3);
    drop(live);
}

#[test]
fn a_claim_gives_the_newest_first_and_no_one_else_gets_them() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), &run(1), 1, 50);
    seed(dir.path(), &run(2), 2, 5);
    let first = claim(dir.path());
    let lines: Vec<_> = first.iter().map(|c| c.report().text()).collect();
    assert!(lines[0].contains("a.rs:2:1") && lines[1].contains("a.rs:1:1"));
    assert!(claim(dir.path()).is_empty(), "another window");
    drop(first);
    let again = claim(dir.path());
    assert_eq!(again.len(), 2, "a window that quit leaves them");
    again.into_iter().for_each(|c| c.remove());
    assert!(names(dir.path()).is_empty());
}

#[test]
fn a_claim_waits_for_a_run_that_is_still_ending() {
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), &run(1), 1, 0);
    let ending = try_take(&lock_path(dir.path(), &run(1))).unwrap().unwrap();
    std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(ending);
        });
        assert_eq!(claim(dir.path()).len(), 1);
    });
}

#[test]
fn a_file_that_is_no_report_is_removed_and_no_folder_is_no_report() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(report_path(dir.path(), &run(1)), "{}").unwrap();
    assert!(claim(dir.path()).is_empty());
    assert!(names(dir.path()).is_empty());
    assert!(claim(&dir.path().join("none")).is_empty());
    assert!(!dir.path().join("none").exists());
}

#[cfg(unix)]
#[test]
fn a_report_that_cannot_be_read_now_waits_for_a_later_start() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    seed(dir.path(), &run(1), 1, 3600);
    let at = report_path(dir.path(), &run(1));
    let mode = |mode| std::fs::set_permissions(&at, std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o000);
    assert!(claim(dir.path()).is_empty());
    prune(dir.path(), SystemTime::now());
    assert!(at.exists(), "an error says nothing about the report");
    mode(0o600);
    assert_eq!(claim(dir.path()).len(), 1);
}

#[cfg(unix)]
#[test]
fn a_stale_lock_beside_a_link_to_nothing_leaves_the_link() {
    let dir = tempfile::tempdir().unwrap();
    File::create(lock_path(dir.path(), &run(1))).unwrap();
    aged(&lock_path(dir.path(), &run(1)), 3600);
    let link = report_path(dir.path(), &run(1));
    std::os::unix::fs::symlink("nowhere", &link).unwrap();
    prune(dir.path(), SystemTime::now());
    assert!(claim(dir.path()).is_empty());
    assert!(link.is_symlink(), "it was never read");
}

#[test]
fn only_reports_take_the_places_a_start_keeps() {
    let dir = tempfile::tempdir().unwrap();
    for n in 1..=4u32 {
        seed(dir.path(), &run(n), n, u64::from(n) * 100);
    }
    // All newer than the reports.
    std::fs::write(report_path(dir.path(), &run(5)), "{").unwrap();
    std::fs::create_dir(report_path(dir.path(), &run(6))).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("nowhere", report_path(dir.path(), &run(7))).unwrap();
    prune(dir.path(), SystemTime::now());
    let kept = |n| report_path(dir.path(), &run(n)).exists();
    assert!(kept(1) && kept(2) && kept(3));
    assert!(!kept(4), "the oldest of four");
}

// The folder may be a link to one that other programs use.
#[test]
fn files_that_no_run_made_are_neither_read_nor_removed() {
    let dir = tempfile::tempdir().unwrap();
    let place = Place::new("crates/a.rs", 1, 1);
    let report = Report::new(ThreadKind::Main, place);
    write(dir.path(), &run(1), &report).unwrap();
    let foreign = ["2026-12-31.json", "package.json", "tsconfig.json"];
    // One even reads as a report, so only its name can say that it is not ours.
    std::fs::rename(
        report_path(dir.path(), &run(1)),
        dir.path().join(foreign[0]),
    )
    .unwrap();
    std::fs::write(dir.path().join(foreign[1]), "{}").unwrap();
    std::fs::write(dir.path().join(foreign[2]), "{").unwrap();
    std::fs::write(dir.path().join("yarn.lock"), "").unwrap();
    aged(&dir.path().join("yarn.lock"), 3600);
    prune(dir.path(), SystemTime::now());
    assert!(claim(dir.path()).is_empty());
    let [date, package, config] = foreign;
    assert_eq!(names(dir.path()), [date, package, config, "yarn.lock"]);
}
