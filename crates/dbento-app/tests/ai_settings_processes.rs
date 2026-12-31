//! Edits of the AI policy from real processes, each a child of this test binary.
use crate::draft_processes::wait_for;
use crate::exit_stop::{child_dir, finish, spawn_child_of};
use dbento_app::ai_settings::{AiEditError, edit_stamped};
use dbento_app::app::AppPaths;
use dbento_core::{AiTuningPolicy, Limit, PolicyEdit, WorkspacePolicy};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const EDITS: usize = 50;

fn workspace(n: usize) -> PathBuf {
    Path::new("/work").join(n.to_string())
}

/// As the child test `name`, locks `limit` in every workspace, one edit each, once told to start.
fn lock_everywhere(name: &str, limit: Limit) {
    let Some(dir) = child_dir(name) else {
        return;
    };
    std::fs::write(dir.join(format!("up-{name}")), "").unwrap();
    wait_for("the start", || dir.join("go").exists());
    let paths = AppPaths::in_dir(&dir);
    for n in 0..EDITS {
        let start = Instant::now();
        loop {
            let edit = PolicyEdit::Locked(limit, true);
            match edit_stamped(&paths, &workspace(n), &WorkspacePolicy::default(), edit).result {
                Ok(_) => break,
                // The other child may take the lock back every time before this one asks, and a
                // loaded machine may not answer in time.
                Err(e @ (AiEditError::Busy | AiEditError::LockUnavailable { .. })) => assert!(
                    start.elapsed() < Duration::from_secs(60),
                    "never got the lock: {e}"
                ),
                Err(e) => panic!("{e:?}"),
            }
        }
    }
}

#[test]
fn child_that_locks_max_rows() {
    lock_everywhere("child_that_locks_max_rows", Limit::MaxRows);
}

#[test]
fn child_that_locks_cell_cut() {
    lock_everywhere("child_that_locks_cell_cut", Limit::CellCut);
}

#[test]
fn two_processes_that_lock_different_limits_keep_every_lock() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("home/run")).unwrap();
    let names = ["child_that_locks_max_rows", "child_that_locks_cell_cut"];
    let mut children = names.map(|n| spawn_child_of("ai_settings_processes", n, dir.path()));
    wait_for("the children", || {
        (names.iter()).all(|n| dir.path().join(format!("up-{n}")).exists())
    });
    std::fs::write(dir.path().join("go"), "").unwrap();
    for child in &mut children {
        let (status, out) = finish(child, Duration::from_secs(100));
        assert!(status.success() && out.contains("1 passed"), "{out}");
    }
    let saved = AiTuningPolicy::read(&AppPaths::in_dir(dir.path()).ai_policy).unwrap();
    for n in 0..EDITS {
        let entry = saved.workspace(&workspace(n));
        assert!(
            entry.locked(Limit::MaxRows) && entry.locked(Limit::CellCut),
            "workspace {n} lost a lock: {entry:?}"
        );
    }
}
