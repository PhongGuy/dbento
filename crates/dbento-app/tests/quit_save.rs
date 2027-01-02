//! Whatever ends the app, the SQL typed a moment before is on disk, and nothing is asked.
use crate::support::{self, LONG, Opened, opened, present, wait_real};
use crate::update_arm::{IMAGE, prepare, rig_with};
use dbento_app::app::{AppPaths, SavedState, WindowState};
use dbento_app::drafts::{DRAFT_DEBOUNCE, Draft, Drafts};
use dbento_app::persist::load_json;
use dbento_app::quit_save::{self, Job, run_bounded, run_lanes};
use dbento_app::updates::Launcher;
use dbento_core::update::Relaunch;
use dbento_core::{History, HistoryEntry, HistoryFilter, HistoryOutcome};
use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext};
use std::cell::RefCell;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

fn drafts(o: &Opened) -> Vec<Draft> {
    Drafts::new(AppPaths::in_dir(o.files.path()).drafts).load(o.fx.ws.dir())
}
fn texts(o: &Opened) -> Vec<String> {
    drafts(o).into_iter().map(|d| d.sql).collect()
}
// Sets the active tab's text without letting any task run, so no pause can have passed.
fn set(cx: &mut TestAppContext, o: &Opened, sql: &str) {
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx))
    })
    .unwrap();
}
fn saved(o: &Opened) -> SavedState {
    load_json(&AppPaths::in_dir(o.files.path()).state).value
}

#[gpui_kit::test]
fn a_quit_right_after_typing_keeps_the_draft_the_session_and_the_bounds(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    set(cx, &o, "SELECT 42");
    assert!(texts(&o).is_empty(), "the pause has not passed");
    assert_eq!(saved(&o).window, None, "no bounds were saved yet");
    let bounds = cx
        .update_window(o.win, |_, w, _| WindowState::from_bounds(w.window_bounds()))
        .unwrap();
    cx.quit();
    let kept = drafts(&o);
    assert_eq!(texts(&o), ["SELECT 42"]);
    let state = saved(&o);
    let session = state.session(o.fx.ws.dir()).expect("a session");
    assert_eq!(session.tabs.len(), 1);
    assert_eq!(session.tabs[0].draft, kept[0].id, "the tab finds its text");
    assert_eq!(state.window, Some(bounds));
}

#[gpui_kit::test]
fn a_quit_keeps_the_text_of_every_tab(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    set(cx, &o, "SELECT 1");
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.open_connection(0, w, cx))
    })
    .unwrap();
    set(cx, &o, "SELECT 2");
    cx.quit();
    let mut kept = texts(&o);
    kept.sort();
    assert_eq!(kept, ["SELECT 1", "SELECT 2"]);
}

#[gpui_kit::test]
fn a_quit_under_an_open_close_question_keeps_what_was_typed_since(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let m = o.model(cx);
    o.run(cx, LONG);
    wait_real(cx, "the running row", |cx| {
        m.read_with(cx, |m, _| !m.results().is_empty() && m.running())
    });
    let mut v = VisualTestContext::from_window(o.win, cx);
    assert!(!v.simulate_close(), "the close asks");
    wait_real(cx, "the question", |cx| {
        present(cx, o.win, "confirm-dialog")
    });
    set(cx, &o, "SELECT 43");
    cx.quit();
    assert_eq!(texts(&o), ["SELECT 43"]);
}

#[gpui_kit::test]
fn a_quit_writes_the_history_still_queued(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let log = o.shell.read_with(cx, |s, _| s.history_log().clone());
    let entry = HistoryEntry::new(
        SystemTime::now(),
        o.fx.ws.dir(),
        "lite",
        "SELECT 'queued'",
        Duration::from_millis(1),
        HistoryOutcome::Cancelled,
    );
    log.update(cx, |l, cx| l.append(vec![entry], cx));
    cx.quit();
    let kept: Vec<String> = History::open(&AppPaths::in_dir(o.files.path()).history)
        .unwrap()
        .recent(&HistoryFilter::default(), 10)
        .iter()
        .map(|e| e.sql().to_owned())
        .collect();
    assert_eq!(kept, ["SELECT 'queued'"]);
}

#[gpui_kit::test]
fn typing_while_the_sessions_close_is_kept_when_the_window_goes(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    let mut v = VisualTestContext::from_window(o.win, cx);
    let shell = o.shell.clone();
    // Nothing runs between the two closes, so the sessions are still closing at the second.
    let closes = v
        .update_window(o.win, |_, w, cx| {
            shell.update(cx, |s, cx| {
                assert!(!s.request_close(w, cx), "the open tab holds the window");
                let tab = s.tab().unwrap().clone();
                tab.update(cx, |t, cx| t.set_sql("SELECT 44", w, cx));
                s.request_close(w, cx)
            })
        })
        .unwrap();
    assert!(closes, "a second close does not wait");
    assert_eq!(texts(&o), ["SELECT 44"]);
}

#[test]
fn a_blocked_job_costs_only_the_limit_and_the_jobs_before_it_ran() {
    let (ran, seen) = mpsc::channel();
    let (_hold, held) = mpsc::channel::<()>();
    let jobs: Vec<Job> = vec![
        Box::new(move || ran.send(()).unwrap()),
        Box::new(move || {
            let _ = held.recv_timeout(Duration::from_secs(5));
        }),
    ];
    let started = Instant::now();
    assert!(!run_bounded(jobs, Duration::from_millis(200)));
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(200), "gave up after {took:?}");
    assert!(took < Duration::from_secs(2), "waited {took:?}");
    assert!(seen.try_recv().is_ok(), "the job before it ran");
}

#[test]
fn a_stuck_lane_costs_only_itself_and_the_lanes_share_one_limit() {
    let (_hold, held) = mpsc::channel::<()>();
    let held = Arc::new(Mutex::new(held));
    let stuck = || -> Vec<Job> {
        let held = Arc::clone(&held);
        vec![Box::new(move || {
            let held = held.lock().unwrap();
            let _ = held.recv_timeout(Duration::from_secs(30));
        })]
    };
    let (ran, seen) = mpsc::channel();
    let last: Vec<Job> = vec![Box::new(move || ran.send(()).unwrap())];
    let limit = Duration::from_secs(2);
    let started = Instant::now();
    let ended = run_lanes(vec![stuck(), stuck(), stuck(), last], limit);
    let took = started.elapsed();
    assert_eq!(ended, [false, false, false, true]);
    assert!(seen.try_recv().is_ok(), "the lane beside them ran");
    assert!(took >= limit && took < limit * 2, "waited {took:?}");
}

#[test]
fn a_job_that_panics_costs_only_itself() {
    let (ran, seen) = mpsc::channel();
    let jobs: Vec<Job> = vec![
        Box::new(|| panic!("a job that breaks")),
        Box::new(move || ran.send(()).unwrap()),
    ];
    assert!(!run_bounded(jobs, Duration::from_secs(20)), "one failed");
    assert!(seen.try_recv().is_ok(), "the job after it ran");
}

#[gpui_kit::test]
fn a_quit_writes_only_the_drafts_that_changed(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    set(cx, &o, "SELECT 1");
    cx.executor().advance_clock(DRAFT_DEBOUNCE);
    wait_real(cx, "the draft", |_| texts(&o) == ["SELECT 1"]);
    let resting = drafts(&o).remove(0);
    cx.update_window(o.win, |_, w, cx| {
        o.shell.update(cx, |s, cx| s.open_connection(0, w, cx))
    })
    .unwrap();
    set(cx, &o, "SELECT 2");
    // The stamp tells a second write from the first.
    std::thread::sleep(Duration::from_millis(5));
    cx.quit();
    let kept = drafts(&o);
    assert_eq!(kept.len(), 2);
    assert!(kept.contains(&resting), "written again: {kept:?}");
    assert!(kept.iter().any(|d| d.sql == "SELECT 2"));
}

#[test]
fn jobs_run_in_order_and_the_wait_ends_with_the_last() {
    let (tx, rx) = mpsc::channel();
    let jobs = (0..5)
        .map(|n| {
            let tx = tx.clone();
            Box::new(move || tx.send(n).unwrap()) as Job
        })
        .collect();
    drop(tx);
    let started = Instant::now();
    assert!(run_bounded(jobs, Duration::from_secs(20)));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(rx.iter().collect::<Vec<i32>>(), [0, 1, 2, 3, 4]);
}

/// Notes which drafts were on disk each time a release was launched.
struct DraftsAtLaunch {
    drafts: PathBuf,
    workspace: PathBuf,
    seen: RefCell<Vec<Vec<String>>>,
}
impl DraftsAtLaunch {
    fn note(&self) {
        let kept = Drafts::new(self.drafts.clone()).load(&self.workspace);
        let texts = kept.into_iter().map(|d| d.sql).collect();
        self.seen.borrow_mut().push(texts);
    }
}
impl Launcher for DraftsAtLaunch {
    fn restart(&self, _: &Path) -> std::io::Result<()> {
        self.note();
        Ok(())
    }
    fn start_installer(&self, _: &Path, _: &[OsString]) -> std::io::Result<()> {
        self.note();
        Ok(())
    }
    fn start_again(&self) -> std::io::Result<()> {
        self.note();
        Ok(())
    }
}

#[gpui_kit::test]
fn the_drafts_are_on_disk_before_an_armed_release_starts(cx: &mut TestAppContext) {
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let launcher = Rc::new(DraftsAtLaunch {
        drafts: AppPaths::in_dir(files.path()).drafts,
        workspace: fx.ws.dir().to_path_buf(),
        seen: RefCell::default(),
    });
    // The app's own order: the save is installed first, so it also runs first.
    cx.update(quit_save::install);
    let l = Rc::clone(&launcher);
    let r = rig_with(cx, Relaunch::Restart(IMAGE.into()), None, false, move |h| {
        h.with_launcher(l as Rc<dyn Launcher>)
    });
    prepare(cx, &r);
    support::init_tokio(cx);
    let target = Some(dbento_app::launch::Target::Workspace(fx.dir.path().into()));
    let (win, shell) = support::start(cx, support::services(files.path()), target).unwrap();
    support::open_connection_row(cx, win, "lite");
    let o = Opened {
        fx,
        files,
        win,
        shell,
    };
    set(cx, &o, "SELECT 45");
    r.updates.update(cx, |u, cx| u.arm(cx));
    // Only a quit whose window was closed starts the release.
    let shell = o.shell.clone();
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.close_unasked(w, cx))
    })
    .unwrap();
    drop(shell);
    wait_real(cx, "the window to close", |cx| {
        cx.update(|cx| cx.windows().is_empty())
    });
    cx.quit();
    assert_eq!(*launcher.seen.borrow(), [["SELECT 45".to_owned()]]);
}
