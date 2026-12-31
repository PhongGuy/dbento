//! The row that offers a crash report at the next start, and what each of its buttons does.
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::crash_hook::installed;
use crate::support::crash_child::{Folders, child, until};
use crate::support::rail::bounds;
use crate::support::{self, centred_banner, click_id, label_of, present};
use crate::update_arm::{IMAGE, prepare, rig_with};
use dbento_app::app::AppPaths;
use dbento_app::crash::files::{claim, report_path};
use dbento_app::launch::Target;
use dbento_app::theme::Appearance;
use dbento_app::updates::{self, CheckResult, Launcher, Offer, UpdateHooks};
use dbento_app::{crash, quit_save, settings_store};
use dbento_core::crash::{Place, Report, ThreadKind, write};
use dbento_core::update::Relaunch;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, TestAppContext};

/// Names as runs have them.
pub(crate) const RUN: &str = "18d5a0b1c2d3e4f5-1f-0";
const OTHER: &str = "18d5a0b1c2d3e4f5-1f-1";

pub(crate) fn report(line: u32) -> Report {
    Report::new(ThreadKind::Main, Place::new("crates/a.rs", line, 1))
}
/// Leaves `report` in the state folder `files`, as a crashed run `run` would.
pub(crate) fn seed(files: &Path, run: &str, report: &Report) {
    write(&AppPaths::in_dir(files).crashes, run, report).unwrap();
}
pub(crate) fn left(files: &Path) -> usize {
    std::fs::read_dir(AppPaths::in_dir(files).crashes).map_or(0, |d| d.count())
}
/// The app's window over the state folder `files`.
pub(crate) fn window(cx: &mut TestAppContext, files: &Path) -> AnyWindowHandle {
    support::init(cx);
    support::start(cx, support::services(files), None)
        .unwrap()
        .0
}
fn copied(cx: &TestAppContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|c| c.text())
}
fn setting(files: &Path) -> Option<bool> {
    let text = std::fs::read_to_string(AppPaths::in_dir(files).settings).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json["crash_reports"].as_bool()
}

#[gpui_kit::test]
fn a_start_without_a_report_says_nothing(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    let win = window(cx, files.path());
    assert!(!present(cx, win, "crash-banner"));
}

#[gpui_kit::test]
fn a_report_is_offered_until_it_is_dismissed(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let win = window(cx, files.path());
    let says = "Dbento crashed earlier. A report is ready.";
    assert_eq!(label_of(cx, win, "crash-banner").as_deref(), Some(says));
    for (id, name) in [
        ("crash-banner-text", says),
        ("crash-report", "Report on GitHub"),
        ("crash-copy", "Copy details"),
        ("crash-dismiss", "Dismiss"),
        ("crash-never", "Don't show again"),
    ] {
        assert_eq!(label_of(cx, win, id).as_deref(), Some(name));
        let focused = cx.update_window(win, |_, w, _| w.find(id).focused());
        assert_ne!(focused.unwrap(), Some(true), "{id} took the focus");
    }
    assert!(claim(&AppPaths::in_dir(files.path()).crashes).is_empty());
    click_id(cx, win, "crash-dismiss");
    assert!(!present(cx, win, "crash-banner"));
    assert_eq!(left(files.path()), 0);
    assert_eq!(setting(files.path()), None, "nothing else changed");
}

#[gpui_kit::test]
fn copying_takes_the_files_and_leaves_the_row(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(7));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-copy");
    assert_eq!(copied(cx), Some(report(7).text()));
    assert!(
        present(cx, win, "crash-banner"),
        "the paste may have failed"
    );
    assert_eq!(left(files.path()), 0);
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(String::new()));
    click_id(cx, win, "crash-copy");
    assert_eq!(copied(cx), Some(report(7).text()), "from memory");
    click_id(cx, win, "crash-dismiss");
    assert!(!present(cx, win, "crash-banner"));
}

#[gpui_kit::test]
fn a_quit_right_after_an_answer_still_removes_the_reports(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    seed(files.path(), OTHER, &report(2));
    let win = window(cx, files.path());
    // No job runs between the click and the quit.
    cx.update_window(win, |_, w, cx| w.click("crash-dismiss", cx))
        .unwrap();
    assert_eq!(left(files.path()), 4, "the removal has not run");
    cx.quit();
    assert_eq!(left(files.path()), 0);
}

#[gpui_kit::test]
fn a_quit_without_an_answer_keeps_the_report(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let win = window(cx, files.path());
    assert!(present(cx, win, "crash-banner"));
    cx.quit();
    assert!(report_path(&AppPaths::in_dir(files.path()).crashes, RUN).exists());
}

#[gpui_kit::test]
fn dont_show_again_turns_the_setting_off_and_saves_it(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    seed(files.path(), OTHER, &report(2));
    let win = window(cx, files.path());
    assert!(present(cx, win, "crash-banner"));
    click_id(cx, win, "crash-never");
    // The clock stands still, so only a save that the click itself started can land.
    until("the save of the click", || {
        cx.run_until_parked();
        setting(files.path()) == Some(false)
    });
    assert!(!present(cx, win, "crash-banner"));
    assert!(!present(cx, win, "notice"), "nothing went wrong");
    assert_eq!(left(files.path()), 0, "every claimed report goes");
}

#[gpui_kit::test]
fn dont_show_again_says_when_it_cannot_be_saved(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    support::init(cx);
    cx.update(|cx| settings_store::ensure(Appearance::System, cx));
    let win = window(cx, files.path());
    click_id(cx, win, "crash-never");
    assert!(!present(cx, win, "crash-banner"));
    assert_eq!(left(files.path()), 0);
    let says = "Crash reports are off, but this is not saved: no config folder";
    assert_eq!(label_of(cx, win, "notice").as_deref(), Some(says));
}

#[gpui_kit::test]
fn the_switch_in_settings_does_the_same(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let win = window(cx, files.path());
    assert!(present(cx, win, "crash-banner"));
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    store.update(cx, |s, cx| s.change(cx, |v| v.crash_reports = false));
    assert!(!present(cx, win, "crash-banner"));
    assert_eq!(left(files.path()), 0);
}

#[gpui_kit::test]
fn a_report_found_while_they_are_off_is_removed_unseen(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let settings = AppPaths::in_dir(files.path()).settings;
    std::fs::write(settings, r#"{"crash_reports":false}"#).unwrap();
    let win = window(cx, files.path());
    assert!(!present(cx, win, "crash-banner"));
    assert_eq!(left(files.path()), 0);
}

#[gpui_kit::test]
fn a_second_window_shows_nothing_while_the_first_has_the_reports(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    // The first window is another process: here, the locks a claim holds.
    let first = claim(&AppPaths::in_dir(files.path()).crashes);
    assert_eq!(first.len(), 1);
    let win = window(cx, files.path());
    assert!(!present(cx, win, "crash-banner"));
    // It quit without an answer, so the report waits for the next start.
    drop(first);
    assert!(report_path(&AppPaths::in_dir(files.path()).crashes, RUN).exists());
}

#[gpui_kit::test]
fn the_update_row_waits_for_the_crash_row(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    support::init(cx);
    let offer = Offer {
        version: "99.0.0".into(),
        download_page: "https://example.com/download".into(),
    };
    let checker = Rc::new(move |_: &mut gpui_kit::App| {
        gpui_kit::Task::ready(Ok(CheckResult::Available(offer.clone())))
    });
    cx.update(|cx| updates::install(None, UpdateHooks::checking(checker), cx));
    let win = window(cx, files.path());
    let updates = cx.update(|cx| updates::global(cx)).unwrap();
    updates.update(cx, |u, cx| u.check_now(cx));
    assert!(present(cx, win, "crash-banner"));
    assert!(!present(cx, win, "update-banner"));
    click_id(cx, win, "crash-dismiss");
    assert!(present(cx, win, "update-banner"));
}

// Above the side bar and the workspace, where one row takes the other's place.
#[gpui_kit::test]
fn a_failed_update_waits_for_the_crash_row_over_the_side_bar(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let ws = files.path().join("ws");
    std::fs::create_dir(&ws).unwrap();
    std::fs::write(ws.join("dbento.toml"), "dbento = 1\n").unwrap();
    let updates = files.path().join("update-state.json");
    let failed = r#"{"failed":{"version":"99.0.0","install":"/apps/a","at":"1-a"}}"#;
    std::fs::write(&updates, failed).unwrap();
    support::init(cx);
    let hooks = UpdateHooks::none().with_install("/apps/a".into());
    cx.update(|cx| updates::install(Some(updates), hooks, cx));
    let target = Some(Target::Workspace(ws));
    let (win, _) = support::start(cx, support::services(files.path()), target).unwrap();
    let crashed = bounds(cx, win, "crash-banner");
    assert!(!present(cx, win, "update-failure-banner"));
    assert!(bounds(cx, win, "rail").top() >= crashed.bottom());
    click_id(cx, win, "crash-dismiss");
    let failed = bounds(cx, win, "update-failure-banner");
    assert_eq!(failed.top(), crashed.top());
    assert!(bounds(cx, win, "rail").top() >= failed.bottom());
}

/// Notes the kinds of the files in the crash folder when the new release is started.
struct Starts {
    crashes: PathBuf,
    kinds: Rc<RefCell<Vec<OsString>>>,
}
impl Launcher for Starts {
    fn restart(&self, _: &Path) -> std::io::Result<()> {
        let files = std::fs::read_dir(&self.crashes)?;
        let kinds = files.map(|f| f.unwrap().path().extension().unwrap().to_owned());
        self.kinds.borrow_mut().extend(kinds);
        Ok(())
    }
    fn start_installer(&self, _: &Path, _: &[OsString]) -> std::io::Result<()> {
        panic!("it restarts")
    }
    fn start_again(&self) -> std::io::Result<()> {
        panic!("the install worked")
    }
}

#[gpui_kit::test]
fn child_that_restarts_for_an_update(cx: &mut TestAppContext) {
    let Some((dir, paths)) = child("child_that_restarts_for_an_update") else {
        return;
    };
    let state = dir.join("state");
    seed(&state, RUN, &report(1));
    installed(&paths);
    support::init(cx);
    // In the order of `main`.
    cx.update(quit_save::install);
    let kinds = Rc::default();
    let launcher = Rc::new(Starts {
        crashes: paths.crashes.clone(),
        kinds: Rc::clone(&kinds),
    });
    let then = Relaunch::Restart(IMAGE.into());
    let r = rig_with(cx, then, None, false, |h| h.with_launcher(launcher));
    let win = window(cx, &state);
    assert!(present(cx, win, "crash-banner"));
    prepare(cx, &r);
    r.updates.update(cx, |u, cx| u.arm(cx));
    // No job runs between the click and the quit, which restarts only once no window is open.
    cx.update_window(win, |_, w, cx| {
        w.click("crash-dismiss", cx);
        w.remove_window();
    })
    .unwrap();
    cx.quit();
    assert_eq!(
        *kinds.borrow(),
        ["lock"],
        "only this run's, which still lives"
    );
    assert_eq!(left(&state), 0, "a run that ended well leaves nothing");
}

// In a process of its own, since the hook that holds the run's lock is the whole process's.
#[test]
fn an_update_restart_leaves_no_crash_report_to_the_new_release() {
    let f = Folders::new();
    let ended = f.run("crash_notice", "child_that_restarts_for_an_update");
    assert!(ended.status.success(), "{}", ended.out);
}

#[gpui_kit::test]
fn child_that_never_wants_them(cx: &mut TestAppContext) {
    let Some((dir, _)) = child("child_that_never_wants_them") else {
        return;
    };
    let state = dir.join("state");
    seed(&state, RUN, &report(1));
    let win = window(cx, &state);
    assert!(present(cx, win, "crash-banner"));
    assert!(crash::enabled());
    cx.update_window(win, |_, w, cx| {
        w.click("crash-never", cx);
        // The settings are applied only after this update, and a crash may come before.
        assert!(!crash::enabled(), "the click itself tells the hook");
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!crash::enabled(), "it holds for this run");
}

// In a process of its own, since what the hook is told is the whole process's.
#[test]
fn dont_show_again_also_stops_new_reports() {
    let f = Folders::new();
    let ended = f.run("crash_notice", "child_that_never_wants_them");
    assert!(ended.status.success(), "{}", ended.out);
}

#[cfg(unix)]
#[gpui_kit::test]
fn child_that_changes_their_mind(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let Some((dir, _)) = child("child_that_changes_their_mind") else {
        return;
    };
    let state = dir.join("state");
    let mode = |mode| {
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&state, mode).unwrap();
    };
    let says = |cx: &mut TestAppContext, win, text: &str| {
        until(text, || {
            label_of(cx, win, "notice").is_some_and(|n| n.starts_with(text))
        });
    };
    seed(&state, RUN, &report(1));
    let win = window(cx, &state);
    let store = cx.update(|cx| settings_store::store(cx)).unwrap();
    // No file can be made here, so each save fails as it writes; the first one uses up the
    // notice that any failed save gives once.
    mode(0o500);
    store.update(cx, |s, cx| {
        s.change(cx, |v| v.ui_font.size = 15);
        s.flush(cx);
    });
    says(cx, win, "settings.json could not be saved (");
    click_id(cx, win, "crash-never");
    says(cx, win, "Crash reports are off, but this is not saved (");
    assert!(!present(cx, win, "crash-banner"));
    assert!(!crash::enabled(), "it holds for this run");
    assert_eq!(setting(&state), None);
    store.update(cx, |s, cx| s.set_crash_reports(true, cx));
    assert!(crash::enabled());
    says(cx, win, "Crash reports are on, but this is not saved (");
    mode(0o700);
    store.update(cx, |s, cx| s.set_crash_reports(false, cx));
    until("the save", || {
        cx.run_until_parked();
        setting(&state) == Some(false)
    });
    store.update(cx, |s, cx| s.set_crash_reports(true, cx));
    until("the save", || {
        cx.run_until_parked();
        setting(&state) == Some(true)
    });
    assert!(crash::enabled());
}

#[cfg(unix)]
#[test]
fn a_choice_that_cannot_be_saved_is_told_each_time_and_holds() {
    let f = Folders::new();
    let ended = f.run("crash_notice", "child_that_changes_their_mind");
    assert!(ended.status.success(), "{}", ended.out);
}

#[gpui_kit::test]
fn a_narrow_window_wraps_the_row(cx: &mut TestAppContext) {
    let files = tempfile::tempdir().unwrap();
    seed(files.path(), RUN, &report(1));
    let win = window(cx, files.path());
    let text = ["crash-banner-text"].map(ElementId::from);
    let buttons =
        ["crash-report", "crash-copy", "crash-dismiss", "crash-never"].map(ElementId::from);
    let wide = centred_banner(cx, win, 1280., "crash-banner", &text, &buttons);
    assert_eq!(wide, 32., "one line");
    let narrow = centred_banner(cx, win, 480., "crash-banner", &text, &buttons);
    assert!(narrow > wide, "it wraps: {narrow}");
}
