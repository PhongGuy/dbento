//! Two writers of one JSON file, each with a queue of its own, as two processes have.
use crate::support::opened;
use dbento_app::app::{AppPaths, SavedState};
use dbento_app::drafts::Drafts;
use dbento_app::file_lock::try_take;
use dbento_app::persist::{ChangeQueue, load_json, load_shared_json};
use dbento_core::{History, HistoryEntry, HistoryFilter, HistoryOutcome};
use gpui_kit::{AppContext as _, TestAppContext};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

type Names = BTreeMap<String, usize>;

const LONG: Duration = Duration::from_secs(30);

fn add(queue: &ChangeQueue<Names>, name: &str) {
    let name = name.to_owned();
    queue.push(Box::new(move |names| {
        names.insert(name, 1);
    }));
}
fn names(path: &Path) -> Vec<String> {
    load_json::<Names>(path).value.into_keys().collect()
}
fn lock_of(path: &Path) -> PathBuf {
    path.with_file_name("state.json.lock")
}
fn held(path: &Path) -> File {
    try_take(&lock_of(path)).unwrap().expect("a free lock")
}

#[test]
fn a_write_waits_for_the_one_under_way_so_both_changes_survive() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let queue = || ChangeQueue::<Names>::with_wait(path.clone(), LONG);
    let (a, b) = (queue(), queue());
    add(&b, "b");
    let (started, start) = mpsc::channel();
    let (ended, end) = mpsc::channel();
    a.push(Box::new(move |names| {
        started.send(()).unwrap();
        // Time enough for the other write to end, if nothing keeps it waiting.
        let _ = end.recv_timeout(Duration::from_millis(500));
        names.insert("a".into(), 1);
    }));
    std::thread::scope(|s| {
        s.spawn(|| a.write().unwrap());
        start.recv().unwrap();
        b.write().unwrap();
        let _ = ended.send(());
    });
    assert_eq!(names(&path), ["a", "b"]);
}

#[test]
fn a_write_lands_after_its_wait_while_the_lock_stays_held() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let _held = held(&path);
    let queue = ChangeQueue::<Names>::new(path.clone());
    add(&queue, "a");
    let start = Instant::now();
    queue.write().unwrap();
    let took = start.elapsed();
    assert!(took >= Duration::from_millis(250), "it waits: {took:?}");
    assert!(took < Duration::from_secs(2), "not for long: {took:?}");
    assert_eq!(names(&path), ["a"]);
}

#[test]
fn a_write_lands_at_once_where_no_lock_can_be_had() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::create_dir(lock_of(&path)).unwrap();
    // Nobody holds it, so there is nothing to wait for.
    let queue = ChangeQueue::<Names>::with_wait(path.clone(), LONG);
    add(&queue, "a");
    let start = Instant::now();
    queue.write().unwrap();
    assert!(start.elapsed() < LONG / 2, "{:?}", start.elapsed());
    assert_eq!(names(&path), ["a"]);
}

#[test]
fn the_lock_file_stays_empty_and_free_and_only_a_write_makes_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let queue = ChangeQueue::<Names>::new(path.clone());
    queue.write().unwrap();
    assert!(!lock_of(&path).exists(), "nothing to write");
    add(&queue, "a");
    queue.write().unwrap();
    assert_eq!(std::fs::read(lock_of(&path)).unwrap(), b"");
    drop(held(&path));
}

#[test]
fn a_corrupt_file_that_cannot_be_set_aside_is_not_written_over() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(&path, "not json").unwrap();
    std::fs::create_dir(path.with_file_name("state.json.bad")).unwrap();
    let queue = ChangeQueue::<Names>::new(path.clone());
    add(&queue, "a");
    assert!(queue.write().is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"not json");
}

#[test]
fn a_start_moves_no_file_that_another_process_made_good_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(&path, "not json").unwrap();
    let lock = held(&path);
    let loaded = std::thread::scope(|s| {
        let load = s.spawn(|| load_shared_json::<Names>(&path, LONG));
        std::thread::sleep(Duration::from_millis(200));
        // Straight to its place, as a save does, with the lock still held.
        let good = path.with_file_name("good");
        std::fs::write(&good, r#"{"a":1}"#).unwrap();
        std::fs::rename(good, &path).unwrap();
        drop(lock);
        load.join().unwrap()
    });
    assert_eq!(loaded.recovered, None);
    assert_eq!(loaded.value.len(), 1);
    assert!(!path.with_file_name("state.json.bad").exists());
}

#[test]
fn a_start_leaves_a_corrupt_file_while_another_process_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    std::fs::write(&path, "not json").unwrap();
    let lock = held(&path);
    let wait = Duration::from_millis(50);
    let loaded = load_shared_json::<Names>(&path, wait);
    assert!(loaded.recovered.is_some() && loaded.value.is_empty());
    assert_eq!(std::fs::read(&path).unwrap(), b"not json");
    drop(lock);
    let loaded = load_shared_json::<Names>(&path, LONG);
    assert!(loaded.recovered.is_some());
    let bad = path.with_file_name("state.json.bad");
    assert_eq!(std::fs::read(bad).unwrap(), b"not json");
}

#[gpui_kit::test]
fn a_quit_while_another_process_writes_loses_nothing(cx: &mut TestAppContext) {
    let o = opened(cx, "", "", 0);
    cx.run_until_parked();
    let paths = AppPaths::in_dir(o.files.path());
    let _held = held(&paths.state);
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
    // Looks at the state file the moment the history is there.
    let (at, done) = (paths.clone(), Arc::new(AtomicBool::new(false)));
    let stop = Arc::clone(&done);
    let watch = std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let text = std::fs::read_to_string(&at.history).unwrap_or_default();
            if text.contains("'queued'") {
                let state = std::fs::read(&at.state).unwrap();
                return Some(serde_json::from_slice::<SavedState>(&state).unwrap());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    });
    cx.quit();
    done.store(true, Ordering::SeqCst);
    let state = watch.join().unwrap().expect("the history lands first");
    assert_eq!(
        state.window, None,
        "the wait for the lock holds up no history"
    );
    let drafts = Drafts::new(paths.drafts).load(o.fx.ws.dir());
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].sql, "SELECT 42");
    let state = load_json::<SavedState>(&paths.state).value;
    assert!(state.window.is_some(), "the bounds only a quit writes");
    assert_eq!(
        state.session(o.fx.ws.dir()).unwrap().tabs[0].draft,
        drafts[0].id
    );
    let kept = History::open(&paths.history)
        .unwrap()
        .recent(&HistoryFilter::default(), 10);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].sql(), "SELECT 'queued'");
}
