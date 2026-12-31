//! The app's update check: the daily schedule, the manual check, skip and later, the state
//! file and the Settings default.
use crate::support;
use dbento_app::app::AppPaths;
use dbento_app::settings::{self, Settings};
use dbento_app::theme::Appearance;
use dbento_app::updates::{
    self, CHECK_INTERVAL, CheckResult, Checker, Offer, Prepared, Progress, Report, Stager, Sweeper,
    UpdateHooks, Updates, UpdatesEvent, check_result, report_text,
};
use dbento_core::update::{CheckError, Relaunch};
use gpui_kit::{AppContext as _, Entity, Task, TestAppContext};
use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const T0: u64 = 1_800_000_000;
const DAY: u64 = 24 * 60 * 60;

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}
fn offer(version: &str) -> Offer {
    Offer {
        version: version.into(),
        download_page: "https://example.com/download".into(),
    }
}
/// A checker that answers `answer` every time and counts its calls.
fn checker(answer: Result<CheckResult, String>) -> (Checker, Rc<Cell<usize>>) {
    let calls = Rc::new(Cell::new(0));
    let seen = Rc::clone(&calls);
    let c: Checker = Rc::new(move |_| {
        seen.set(seen.get() + 1);
        Task::ready(answer.clone())
    });
    (c, calls)
}
fn state_path(dir: &Path) -> PathBuf {
    AppPaths::in_dir(dir).update_state
}
fn model(cx: &mut TestAppContext, dir: &Path, hooks: UpdateHooks) -> Entity<Updates> {
    let path = state_path(dir);
    cx.new(|_| Updates::new(Some(path), hooks))
}
fn reports(cx: &mut TestAppContext, u: &Entity<Updates>) -> Rc<RefCell<Vec<Report>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);
    cx.update(|cx| {
        cx.subscribe(u, move |_, e: &UpdatesEvent, _| {
            let UpdatesEvent::Reported(r) = e;
            sink.borrow_mut().push(r.clone());
        })
        .detach()
    });
    seen
}
fn due(cx: &mut TestAppContext, u: &Entity<Updates>, enabled: bool, now: u64) {
    u.update(cx, |u, cx| u.check_if_due(enabled, at(now), cx));
    cx.run_until_parked();
}
fn offered(cx: &mut TestAppContext, u: &Entity<Updates>) -> Option<String> {
    u.read_with(cx, |u, _| u.offer().map(|o| o.version.clone()))
}
fn saved(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(state_path(dir)).unwrap()).unwrap()
}

#[test]
fn check_for_updates_defaults_on_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = AppPaths::in_dir(dir.path()).settings;
    std::fs::write(&path, r#"{"density":"compact"}"#).unwrap();
    assert!(
        settings::load(&path, Appearance::System)
            .settings
            .check_for_updates
    );
    std::fs::write(&path, r#"{"check_for_updates":false}"#).unwrap();
    let off = settings::load(&path, Appearance::System).settings;
    assert!(!off.check_for_updates);
    let json = serde_json::to_value(&off).unwrap();
    assert_eq!(json["check_for_updates"], serde_json::json!(false));
    assert!(Settings::default().check_for_updates);
}

#[test]
fn the_state_file_sits_beside_the_app_state() {
    let p = AppPaths::in_dir(Path::new("/s"));
    assert_eq!(p.update_state, PathBuf::from("/s/update-state.json"));
}

#[gpui_kit::test]
fn an_automatic_check_runs_at_most_once_a_day(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    assert_eq!(CHECK_INTERVAL, Duration::from_secs(DAY));
    for (now, expected) in [(T0, 1), (T0 + 3600, 1), (T0 + DAY, 1), (T0 + DAY + 1, 2)] {
        due(cx, &u, true, now);
        assert_eq!(calls.get(), expected, "at +{} s", now - T0);
    }
}

#[gpui_kit::test]
fn the_setting_off_or_a_build_without_a_checker_never_checks(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    due(cx, &u, false, T0);
    assert_eq!(calls.get(), 0);
    let none = model(cx, dir.path(), UpdateHooks::none());
    due(cx, &none, true, T0);
    assert!(
        !state_path(dir.path()).exists(),
        "a build without a checker recorded a check"
    );
}

#[gpui_kit::test]
fn a_last_check_in_the_future_does_not_block_one_now(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        state_path(dir.path()),
        format!(r#"{{"last_check":{}}}"#, T0 + 10 * DAY),
    )
    .unwrap();
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    due(cx, &u, true, T0);
    assert_eq!(calls.get(), 1);
}

#[gpui_kit::test]
fn the_last_check_is_saved_and_read_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = checker(Ok(CheckResult::UpToDate));
    let first = model(cx, dir.path(), UpdateHooks::checking(c));
    due(cx, &first, true, T0);
    assert_eq!(saved(dir.path())["last_check"], serde_json::json!(T0));
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let second = model(cx, dir.path(), UpdateHooks::checking(c));
    due(cx, &second, true, T0 + 3600);
    assert_eq!(calls.get(), 0, "the saved check was not honoured");
}

#[gpui_kit::test]
fn a_skipped_release_stays_hidden_until_a_manual_check(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = checker(Ok(CheckResult::Available(offer("99.0.0"))));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    let seen = reports(cx, &u);
    due(cx, &u, true, T0);
    assert_eq!(offered(cx, &u).as_deref(), Some("99.0.0"));
    assert!(seen.borrow().is_empty(), "an automatic check reported");
    u.update(cx, |u, cx| u.skip(cx));
    cx.run_until_parked();
    assert_eq!(offered(cx, &u), None);
    assert_eq!(
        saved(dir.path())["skipped_version"],
        serde_json::json!("99.0.0")
    );
    due(cx, &u, true, T0 + DAY + 1);
    assert_eq!(offered(cx, &u), None, "a skipped release came back");
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert_eq!(offered(cx, &u).as_deref(), Some("99.0.0"));
    assert_eq!(*seen.borrow(), [Report::Available("99.0.0".into())]);
}

#[gpui_kit::test]
fn later_hides_the_offer_for_this_run_only(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = checker(Ok(CheckResult::Available(offer("99.0.0"))));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    u.update(cx, |u, cx| u.later(cx));
    assert_eq!(offered(cx, &u), None);
    assert!(
        saved(dir.path())["skipped_version"].is_null(),
        "later recorded a skip"
    );
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert_eq!(offered(cx, &u).as_deref(), Some("99.0.0"));
}

#[gpui_kit::test]
fn automatic_errors_stay_quiet_and_manual_ones_are_reported(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = checker(Err("offline".into()));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    let seen = reports(cx, &u);
    due(cx, &u, true, T0);
    assert!(seen.borrow().is_empty() && offered(cx, &u).is_none());
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert_eq!(*seen.borrow(), [Report::Failed("offline".into())]);
    let last = u.read_with(cx, |u, _| u.last_report().cloned());
    assert_eq!(last, Some(Report::Failed("offline".into())));
}

#[gpui_kit::test]
fn a_manual_check_without_a_checker_says_so(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let u = model(cx, dir.path(), UpdateHooks::none());
    let seen = reports(cx, &u);
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert_eq!(*seen.borrow(), [Report::Disabled]);
}

#[test]
fn reports_read_as_sentences() {
    let v = env!("CARGO_PKG_VERSION");
    assert_eq!(
        report_text(&Report::UpToDate),
        format!("Dbento {v} is up to date.")
    );
    assert_eq!(
        report_text(&Report::Available("9.0.0".into())),
        "Dbento 9.0.0 is available."
    );
    assert_eq!(
        report_text(&Report::Failed("offline".into())),
        "Update check failed: offline"
    );
    assert_eq!(
        report_text(&Report::Disabled),
        "Update checks are not configured for this build."
    );
}

#[test]
fn a_release_without_a_manifest_is_up_to_date() {
    let page = "https://example.com/download";
    assert_eq!(
        check_result(Err(CheckError::Http(404)), page),
        Ok(CheckResult::UpToDate)
    );
    assert_eq!(check_result(Ok(None), page), Ok(CheckResult::UpToDate));
    assert_eq!(
        check_result(Err(CheckError::Http(503)), page),
        Err("the update server answered HTTP 503".to_string())
    );
}

#[gpui_kit::test]
fn install_waits_for_the_settings_and_follows_them(cx: &mut TestAppContext) {
    support::init(cx);
    let dir = tempfile::tempdir().unwrap();
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let path = state_path(dir.path());
    let u = cx.update(|cx| updates::install(Some(path), UpdateHooks::checking(c), cx));
    cx.run_until_parked();
    assert_eq!(calls.get(), 0, "checked before the user's setting was read");
    let store = cx.update(|cx| dbento_app::settings_store::install(None, Appearance::System, cx));
    store.update(cx, |s, cx| s.change(cx, |v| v.check_for_updates = false));
    cx.executor().advance_clock(updates::POLL_INTERVAL);
    cx.run_until_parked();
    assert_eq!(calls.get(), 0, "checked with the setting off");
    store.update(cx, |s, cx| s.change(cx, |v| v.check_for_updates = true));
    cx.executor().advance_clock(updates::POLL_INTERVAL);
    cx.run_until_parked();
    assert_eq!(calls.get(), 1, "the schedule never checked");
    let global = cx.update(|cx| updates::global(cx).map(|g| g.entity_id()));
    assert_eq!(global, Some(u.entity_id()));
}

#[gpui_kit::test]
fn a_manual_check_during_an_automatic_one_reports_its_result(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (go, gate) = tokio::sync::oneshot::channel::<()>();
    let gate = RefCell::new(Some(gate));
    let c: Checker = Rc::new(move |cx| {
        let wait = gate.borrow_mut().take();
        cx.background_spawn(async move {
            if let Some(rx) = wait {
                let _ = rx.await;
            }
            Ok(CheckResult::Available(offer("99.0.0")))
        })
    });
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    let seen = reports(cx, &u);
    due(cx, &u, true, T0);
    u.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert!(
        seen.borrow().is_empty(),
        "reported before the check finished"
    );
    go.send(()).unwrap();
    cx.run_until_parked();
    assert_eq!(*seen.borrow(), [Report::Available("99.0.0".into())]);
}

#[test]
fn a_failed_check_toasts_as_a_warning_and_the_rest_as_information() {
    use dbento_app::ui::NoticeKind;
    let kind = |r: Report| updates::report_notice(&r).kind;
    assert_eq!(kind(Report::Failed("offline".into())), NoticeKind::Warning);
    assert_eq!(kind(Report::UpToDate), NoticeKind::Info);
    assert_eq!(kind(Report::Available("99.0.0".into())), NoticeKind::Info);
    assert_eq!(kind(Report::Disabled), NoticeKind::Info);
    let text = updates::report_notice(&Report::UpToDate).text;
    assert_eq!(text, updates::report_text(&Report::UpToDate));
}

/// A sweep that ends when told to with whether it kept something, and how often one began.
struct Sweeps {
    hook: Sweeper,
    begun: Rc<Cell<usize>>,
    end: async_channel::Sender<bool>,
}

fn sweeps() -> Sweeps {
    let (end, kept) = async_channel::unbounded();
    let begun = Rc::new(Cell::new(0));
    let seen = Rc::clone(&begun);
    let hook: Sweeper = Rc::new(move |cx| {
        seen.set(seen.get() + 1);
        let kept = kept.clone();
        cx.background_spawn(async move { kept.recv().await.unwrap_or(true) })
    });
    Sweeps { hook, begun, end }
}

/// A stager whose download reports its first bytes at the first message and ends at the second.
fn stepped() -> (Stager, async_channel::Sender<()>) {
    let (go, step) = async_channel::unbounded::<()>();
    let s: Stager = Rc::new(move |cx, version, mut progress: Progress| {
        let step = step.clone();
        cx.background_spawn(async move {
            let _ = step.recv().await;
            progress(5, 10);
            let _ = step.recv().await;
            Ok(Prepared::relaunch_only(version, Relaunch::Nothing))
        })
    });
    (s, go)
}

/// A copy over `dir` that is offered 99.0.0 and has begun to prepare it.
fn preparing(cx: &mut TestAppContext, dir: &Path) -> (Entity<Updates>, async_channel::Sender<()>) {
    let (s, go) = stepped();
    let (c, _) = checker(Ok(CheckResult::Available(offer("99.0.0"))));
    // A copy that installs updates always has a sweeper too; this one is not started.
    let hooks = UpdateHooks::checking(c)
        .with_stager(s)
        .with_sweeper(sweeps().hook);
    let u = model(cx, dir, hooks);
    due(cx, &u, true, T0);
    u.update(cx, |u, cx| u.prepare(|_, _| {}, cx));
    cx.run_until_parked();
    (u, go)
}

/// The next start over `dir`: its model, its sweeps and how often it checked.
fn next_start(cx: &mut TestAppContext, dir: &Path) -> (Entity<Updates>, Sweeps, Rc<Cell<usize>>) {
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let s = sweeps();
    let hooks = UpdateHooks::checking(c).with_sweeper(Rc::clone(&s.hook));
    let u = model(cx, dir, hooks);
    u.update(cx, |u, cx| u.sweep_unfinished(cx));
    cx.run_until_parked();
    (u, s, calls)
}

fn sweep_ends(cx: &mut TestAppContext, s: &Sweeps, kept: bool) {
    s.end.try_send(kept).unwrap();
    cx.run_until_parked();
}

fn unfinished(dir: &Path) -> bool {
    !saved(dir)["unfinished"].is_null()
}

#[gpui_kit::test]
fn an_unfinished_update_brings_one_sweep_and_one_early_check(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (first, _go) = preparing(cx, dir.path());
    assert!(
        unfinished(dir.path()),
        "it is not noted before the download"
    );
    drop(first);
    let (u, s, calls) = next_start(cx, dir.path());
    assert_eq!(s.begun.get(), 1);
    due(cx, &u, true, T0 + 60);
    assert_eq!(calls.get(), 1, "the first check waits for its day");
    due(cx, &u, true, T0 + 120);
    assert_eq!(calls.get(), 1, "the second check does not");
    assert!(unfinished(dir.path()), "forgotten before the sweep ended");
    sweep_ends(cx, &s, false);
    assert!(!unfinished(dir.path()), "remembered after a clean sweep");
    let (u, s, calls) = next_start(cx, dir.path());
    due(cx, &u, true, T0 + 180);
    assert_eq!((s.begun.get(), calls.get()), (0, 0));
}

#[gpui_kit::test]
fn what_a_sweep_had_to_keep_is_swept_at_the_start_after(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let (u, s, _) = next_start(cx, dir.path());
    sweep_ends(cx, &s, true);
    assert!(unfinished(dir.path()), "the kept files are forgotten");
    drop(u);
    let (_u, s, _) = next_start(cx, dir.path());
    assert_eq!(s.begun.get(), 1);
}

#[gpui_kit::test]
fn the_early_check_follows_the_setting_and_the_sweep_does_not(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let (u, s, calls) = next_start(cx, dir.path());
    due(cx, &u, false, T0 + 60);
    assert_eq!((s.begun.get(), calls.get()), (1, 0));
}

#[gpui_kit::test]
fn a_build_that_does_not_install_leaves_the_mark_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let u = model(cx, dir.path(), UpdateHooks::none());
    u.update(cx, |u, cx| u.sweep_unfinished(cx));
    cx.run_until_parked();
    assert!(unfinished(dir.path()), "nothing was swept");
}

// Nothing would ever clear the mark there, so every start would check.
#[gpui_kit::test]
fn a_build_that_does_not_install_checks_once_a_day_whatever_the_mark(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let (c, calls) = checker(Ok(CheckResult::UpToDate));
    let u = model(cx, dir.path(), UpdateHooks::checking(c));
    due(cx, &u, true, T0 + 60);
    assert_eq!(calls.get(), 0);
    due(cx, &u, true, T0 + DAY + 1);
    assert_eq!(calls.get(), 1);
}

// Both copies share the state file; the one that sweeps must not forget the other's update.
#[gpui_kit::test]
fn a_sweep_keeps_the_mark_of_a_copy_that_starts_preparing_meanwhile(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let (_sweeping, s, _) = next_start(cx, dir.path());
    let (_other, _go) = preparing(cx, dir.path());
    sweep_ends(cx, &s, false);
    assert!(
        unfinished(dir.path()),
        "the other copy's update is forgotten"
    );
}

// Before its first bytes the other copy has no file yet that would tell the sweep of it.
#[gpui_kit::test]
fn a_copy_that_a_sweep_overlooked_marks_its_download_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (_other, go) = preparing(cx, dir.path());
    let (_sweeping, s, _) = next_start(cx, dir.path());
    sweep_ends(cx, &s, false);
    go.try_send(()).unwrap();
    cx.run_until_parked();
    assert!(unfinished(dir.path()), "the running download is forgotten");
}

#[gpui_kit::test]
fn a_copy_that_saves_keeps_what_another_one_wrote(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (older, _, _) = next_start(cx, dir.path());
    let (other, _go) = preparing(cx, dir.path());
    other.update(cx, |u, cx| u.skip(cx));
    older.update(cx, |u, cx| u.check_now(cx));
    cx.run_until_parked();
    assert!(unfinished(dir.path()), "the other copy's mark is gone");
    assert_eq!(saved(dir.path())["skipped_version"], "99.0.0");
}

#[gpui_kit::test]
fn a_start_sweeps_an_unfinished_update_by_itself(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    drop(preparing(cx, dir.path()));
    let (c, _) = checker(Ok(CheckResult::UpToDate));
    let s = sweeps();
    let hooks = UpdateHooks::checking(c).with_sweeper(Rc::clone(&s.hook));
    let path = state_path(dir.path());
    cx.update(|cx| updates::install(Some(path), hooks, cx));
    cx.run_until_parked();
    assert_eq!(s.begun.get(), 1);
}

const HERE: &str = "/apps/Dbento.AppImage";
const ELSEWHERE: &str = "/other/Dbento.AppImage";
const RUNNING: &str = env!("CARGO_PKG_VERSION");

/// The record of an update that failed, as the state file holds it.
fn record(version: &str, install: &str, reason: Option<&str>) -> serde_json::Value {
    serde_json::json!({"version": version, "install": install, "reason": reason, "at": "1-a"})
}

fn write_record(dir: &Path, record: &serde_json::Value) {
    let state = serde_json::json!({"last_check": T0, "failed": record});
    std::fs::write(state_path(dir), state.to_string()).unwrap();
}

/// The next start of the app at HERE, which checks for nothing.
fn start_here(cx: &mut TestAppContext, dir: &Path) -> Entity<Updates> {
    model(cx, dir, UpdateHooks::none().with_install(HERE.into()))
}

fn shown(cx: &mut TestAppContext, u: &Entity<Updates>) -> Option<(String, Option<String>)> {
    u.read_with(cx, |u, _| {
        u.failure().map(|f| (f.version.clone(), f.reason.clone()))
    })
}

#[gpui_kit::test]
fn a_failed_update_is_told_at_each_start_until_dismissed(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_record(
        dir.path(),
        &record("99.0.0", HERE, Some("the disk is full")),
    );
    for _ in 0..2 {
        let u = start_here(cx, dir.path());
        let told = Some(("99.0.0".into(), Some("the disk is full".into())));
        assert_eq!(shown(cx, &u), told);
    }
    let u = start_here(cx, dir.path());
    u.update(cx, |u, cx| u.dismiss_failure(cx));
    assert_eq!(shown(cx, &u), None);
    assert!(saved(dir.path())["failed"].is_null(), "it comes back");
    assert_eq!(saved(dir.path())["last_check"], T0, "the rest is lost");
    let next = start_here(cx, dir.path());
    assert_eq!(shown(cx, &next), None);
}

#[gpui_kit::test]
fn a_failed_update_is_forgotten_once_its_version_or_a_newer_one_runs(cx: &mut TestAppContext) {
    for version in [RUNNING, "0.0.1"] {
        let dir = tempfile::tempdir().unwrap();
        write_record(dir.path(), &record(version, HERE, Some("the disk is full")));
        let u = start_here(cx, dir.path());
        assert_eq!(shown(cx, &u), None, "{version}");
        assert!(saved(dir.path())["failed"].is_null(), "{version}");
    }
}

#[gpui_kit::test]
fn another_installs_failure_is_neither_told_nor_forgotten(cx: &mut TestAppContext) {
    let why = Some("the disk is full");
    // The last one is an update this version has reached, which says nothing of the other.
    for (version, reason) in [("99.0.0", why), ("99.0.0", None), (RUNNING, why)] {
        let dir = tempfile::tempdir().unwrap();
        let theirs = record(version, ELSEWHERE, reason);
        write_record(dir.path(), &theirs);
        let u = start_here(cx, dir.path());
        assert_eq!(shown(cx, &u), None);
        u.update(cx, |u, cx| {
            u.dismiss_failure(cx);
            u.later(cx);
        });
        assert_eq!(saved(dir.path())["failed"], theirs, "{version} {reason:?}");
    }
}

// An installer may put the new version in another folder than the one it was started from. An
// AppImage or a `.app` is replaced where it is, so there the other install's update is still open.
#[gpui_kit::test]
fn an_unreported_update_elsewhere_is_forgotten_only_after_an_installer(cx: &mut TestAppContext) {
    let theirs = record(RUNNING, ELSEWHERE, None);
    for by_installer in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        write_record(dir.path(), &theirs);
        let mut hooks = UpdateHooks::none().with_install(HERE.into());
        if by_installer {
            hooks = hooks.with_installer();
        }
        let u = model(cx, dir.path(), hooks);
        assert_eq!(shown(cx, &u), None);
        let kept = saved(dir.path())["failed"] == theirs;
        assert_eq!(kept, !by_installer, "by an installer: {by_installer}");
    }
}

#[gpui_kit::test]
fn a_record_that_names_no_version_is_dropped(cx: &mut TestAppContext) {
    let unnamed = serde_json::json!({});
    for bad in [
        record("soon", HERE, None),
        record("", ELSEWHERE, None),
        unnamed,
    ] {
        let dir = tempfile::tempdir().unwrap();
        write_record(dir.path(), &bad);
        let u = start_here(cx, dir.path());
        assert_eq!(shown(cx, &u), None, "{bad}");
        assert!(saved(dir.path())["failed"].is_null(), "{bad}");
        assert_eq!(saved(dir.path())["last_check"], T0, "{bad}");
    }
}

#[gpui_kit::test]
fn a_build_that_does_not_install_leaves_a_failure_alone(cx: &mut TestAppContext) {
    for version in ["99.0.0", RUNNING, "soon"] {
        let dir = tempfile::tempdir().unwrap();
        let kept = record(version, HERE, None);
        write_record(dir.path(), &kept);
        let u = model(cx, dir.path(), UpdateHooks::none());
        assert_eq!(shown(cx, &u), None, "{version}");
        assert_eq!(saved(dir.path())["failed"], kept, "{version}");
    }
}

// Two copies share the file: what one shows may no longer be what the file holds.
#[gpui_kit::test]
fn dismissing_a_failure_keeps_a_newer_one(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_record(
        dir.path(),
        &record("99.0.0", HERE, Some("the disk is full")),
    );
    let u = start_here(cx, dir.path());
    let mut newer = record("99.0.0", HERE, Some("the disk is full"));
    newer["at"] = "2-b".into();
    write_record(dir.path(), &newer);
    u.update(cx, |u, cx| u.dismiss_failure(cx));
    assert_eq!(shown(cx, &u), None);
    assert_eq!(saved(dir.path())["failed"], newer);
}

#[gpui_kit::test]
fn answering_the_offer_answers_the_failure_too(cx: &mut TestAppContext) {
    type Answer = fn(&mut Updates, &mut gpui_kit::Context<Updates>);
    let answers: [(&str, Answer); 3] = [
        ("Later", Updates::later),
        ("Skip", Updates::skip),
        ("Download and restart", |u, cx| u.prepare(|_, _| {}, cx)),
    ];
    for (name, answer) in answers {
        let dir = tempfile::tempdir().unwrap();
        write_record(
            dir.path(),
            &record("99.0.0", HERE, Some("the disk is full")),
        );
        let (c, _) = checker(Ok(CheckResult::Available(offer("99.0.0"))));
        let (s, _go) = stepped();
        let hooks = UpdateHooks::checking(c)
            .with_stager(s)
            .with_install(HERE.into());
        let u = model(cx, dir.path(), hooks);
        due(cx, &u, true, T0 + DAY + 1);
        assert!(offered(cx, &u).is_some());
        assert!(shown(cx, &u).is_some(), "the offer hides the failure");
        u.update(cx, answer);
        assert_eq!(shown(cx, &u), None, "{name}");
        assert!(saved(dir.path())["failed"].is_null(), "{name}");
    }
}
