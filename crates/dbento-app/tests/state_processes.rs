//! Changes to the state file from real processes, each a child of this test binary.
use crate::draft_processes::wait_for;
use crate::exit_stop::{child_dir, finish, spawn_child_of, wait_ready};
use crate::quit_history::entries;
use crate::support::opened;
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::drafts::Drafts;
use dbento_app::persist::{ChangeQueue, load_json};
use dbento_core::{HistoryEntry, HistoryOutcome};
use gpui_kit::{AppContext as _, TestAppContext};
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

type Names = BTreeMap<String, usize>;

const CHANGES: usize = 50;

/// Writes its changes one by one, each under a name of its own, once told to start.
#[test]
fn child_that_changes_the_state() {
    let Some(dir) = child_dir("child_that_changes_the_state") else {
        return;
    };
    let pid = std::process::id();
    std::fs::write(dir.join(format!("up-{pid}")), "").unwrap();
    wait_for("the start", || dir.join("go").exists());
    let wait = Duration::from_secs(60);
    let queue = ChangeQueue::<Names>::with_wait(dir.join("state.json"), wait);
    for n in 0..CHANGES {
        queue.push(Box::new(move |s| {
            s.insert(format!("{pid}-{n}"), n);
        }));
        queue.write().unwrap();
    }
}

#[test]
fn two_processes_that_write_at_once_keep_all_changes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/run")).unwrap();
    let child = || {
        spawn_child_of(
            "state_processes",
            "child_that_changes_the_state",
            dir.path(),
        )
    };
    let mut children = [child(), child()];
    wait_for("the children", || {
        let up = |id: u32| dir.path().join(format!("up-{id}")).exists();
        children.iter().all(|c| up(c.0.id()))
    });
    std::fs::write(dir.path().join("go"), "").unwrap();
    for child in &mut children {
        let (status, out) = finish(child, Duration::from_secs(100));
        assert!(status.success() && out.contains("1 passed"), "{out}");
    }
    let saved = load_json::<Names>(&dir.path().join("state.json")).value;
    assert_eq!(saved.len(), 2 * CHANGES, "{saved:?}");
}

#[test]
fn child_that_holds_the_history() {
    let Some(dir) = child_dir("child_that_holds_the_history") else {
        return;
    };
    let file = std::fs::File::create(AppPaths::in_dir(&dir).history).unwrap();
    file.lock().unwrap();
    std::fs::write(dir.join("ready"), "").unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

#[gpui_kit::test]
fn a_quit_writes_the_state_while_another_process_holds_the_history(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.run_until_parked();
    let dir = o.files.path();
    std::fs::create_dir_all(dir.join("home/run")).unwrap();
    let _child = spawn_child_of("state_processes", "child_that_holds_the_history", dir);
    wait_ready(dir);
    let tab = o.shell.read_with(cx, |s, _| s.tab().unwrap().clone());
    cx.update_window(o.win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql("SELECT 42", w, cx))
    })
    .unwrap();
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
    let paths = AppPaths::in_dir(dir);
    let state = load_json::<SavedState>(&paths.state).value;
    assert!(state.window.is_some(), "the bounds only a quit writes");
    let drafts = Drafts::new(paths.drafts).load(o.fx.ws.dir());
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].sql, "SELECT 42");
    assert!(entries(dir).is_empty(), "skipped, not written unlocked");
}
