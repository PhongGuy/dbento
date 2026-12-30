//! Changes to the state file from real processes, each a child of this test binary.
use crate::draft_processes::wait_for;
use crate::exit_stop::{child_dir, finish, spawn_child_of};
use dbento_app::persist::{ChangeQueue, load_json};
use std::collections::BTreeMap;
use std::time::Duration;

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
