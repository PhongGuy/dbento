//! Starting on a file: it opens as a file session and never falls back to the last workspace.
use std::path::{Path, PathBuf};

use crate::support;
use dbento_app::app::{AppPaths, SavedState, start};
use dbento_app::launch::Target;
use dbento_app::persist::save_json;
use gpui_kit::TestAppContext;

// A state folder whose last workspace is a working fixture folder.
fn with_last_workspace() -> (support::Fx, tempfile::TempDir) {
    let (fx, files) = (support::fixture("", ""), tempfile::tempdir().unwrap());
    let saved = SavedState {
        last_workspace: Some(fx.dir.path().into()),
        ..SavedState::default()
    };
    save_json(&AppPaths::in_dir(files.path()).state, &saved).unwrap();
    (fx, files)
}
fn sqlite(dir: &Path) -> PathBuf {
    let p = dir.join("app.sqlite");
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    std::fs::canonicalize(&p).unwrap()
}

#[gpui_kit::test]
fn a_file_target_opens_the_file_not_the_last_workspace(cx: &mut TestAppContext) {
    support::init(cx);
    support::init_tokio(cx);
    let (_fx, files) = with_last_workspace();
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    let (_, shell) = cx
        .update(|cx| {
            start(
                support::services(files.path()),
                Some(Target::File(p.clone())),
                cx,
            )
        })
        .unwrap();
    assert_eq!(
        shell.read_with(cx, |s, _| s.file().map(|f| f.path.clone())),
        Some(p)
    );
}

#[gpui_kit::test]
fn a_bad_file_target_shows_its_error_and_opens_nothing(cx: &mut TestAppContext) {
    support::init(cx);
    let (_fx, files) = with_last_workspace();
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("notes.txt");
    std::fs::write(&p, "not a database").unwrap();
    let (win, shell) = cx
        .update(|cx| start(support::services(files.path()), Some(Target::File(p)), cx))
        .unwrap();
    assert!(
        shell.read_with(cx, |s, _| s.workspace().is_none()),
        "no fallback"
    );
    let error = support::label_of(cx, win, "welcome-error").expect("the error shows");
    assert!(
        error.contains("is not a SQLite or DuckDB database"),
        "{error}"
    );
}
