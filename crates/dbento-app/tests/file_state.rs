//! Recent database files in the app state: newest first, capped, each carrying its unlock,
//! with a file's tab session leaving alongside it.
use std::path::{Path, PathBuf};

use dbento_app::app::{
    AppPaths, MAX_RECENT_FILES, MAX_SESSIONS, RecentFile, SavedState, WorkspaceSession,
};
use dbento_core::{FileKind, file_session_dir};

const FILES: &str = "/state/files";

fn file(n: usize, writable: bool) -> RecentFile {
    RecentFile::new(
        PathBuf::from(format!("/data/f{n}.db")),
        FileKind::Sqlite,
        writable,
    )
}
fn session_of(path: &Path) -> WorkspaceSession {
    WorkspaceSession {
        workspace: file_session_dir(Path::new(FILES), path),
        ..WorkspaceSession::default()
    }
}
fn listed(s: &SavedState) -> Vec<PathBuf> {
    s.recent_files.iter().map(|f| f.path.clone()).collect()
}

#[test]
fn the_files_folder_sits_beside_the_drafts() {
    assert_eq!(
        AppPaths::in_dir(Path::new("/x")).files,
        Path::new("/x/files")
    );
    if let Some(p) = AppPaths::platform() {
        assert_eq!(p.files, p.drafts.with_file_name("files"));
    }
}

#[test]
fn remembering_puts_a_file_first_once() {
    let mut s = SavedState::default();
    for n in [1, 2, 1] {
        s.remember_file(file(n, false), Path::new(FILES));
    }
    assert_eq!(listed(&s), [file(1, false).path, file(2, false).path]);
}

#[test]
fn remembering_again_replaces_the_unlock() {
    let mut s = SavedState::default();
    s.remember_file(file(1, true), Path::new(FILES));
    s.remember_file(file(1, false), Path::new(FILES));
    assert_eq!(
        s.recent_file(&file(1, false).path).map(|f| f.writable),
        Some(false)
    );
}

#[test]
fn the_oldest_file_leaves_with_its_unlock_and_session() {
    let mut s = SavedState::default();
    let oldest = file(0, true);
    s.remember_file(oldest.clone(), Path::new(FILES));
    s.put_file_session(session_of(&oldest.path));
    let incoming: Vec<RecentFile> = (1..=MAX_RECENT_FILES).map(|n| file(n, false)).collect();
    for (i, f) in incoming.iter().enumerate() {
        let want: Vec<PathBuf> = match i + 1 == MAX_RECENT_FILES {
            true => vec![oldest.path.clone()],
            false => Vec::new(),
        };
        assert_eq!(s.evicted_by(&f.path), want, "before file {i}");
        s.remember_file(f.clone(), Path::new(FILES));
    }
    assert!(
        s.evicted_by(&incoming[3].path).is_empty(),
        "a listed file evicts nothing"
    );
    assert_eq!(s.recent_files.len(), MAX_RECENT_FILES);
    assert!(
        s.recent_file(&oldest.path).is_none(),
        "its unlock is forgotten"
    );
    let dir = file_session_dir(Path::new(FILES), &oldest.path);
    assert!(s.session(&dir).is_none(), "its tabs are dropped");
}

#[test]
fn forgetting_drops_the_entry_and_its_session() {
    let mut s = SavedState::default();
    let f = file(1, true);
    s.remember_file(f.clone(), Path::new(FILES));
    s.remember_file(file(2, false), Path::new(FILES));
    s.put_file_session(session_of(&f.path));
    s.forget_file(&f.path, Path::new(FILES));
    assert_eq!(listed(&s), [file(2, false).path]);
    assert!(
        s.session(&file_session_dir(Path::new(FILES), &f.path))
            .is_none()
    );
}

#[test]
fn the_unlock_flag_changes_only_its_own_file() {
    let mut s = SavedState::default();
    s.remember_file(file(1, false), Path::new(FILES));
    s.remember_file(file(2, false), Path::new(FILES));
    s.set_file_writable(&file(1, false).path, true);
    let flags: Vec<bool> = s.recent_files.iter().map(|f| f.writable).collect();
    assert_eq!(flags, [false, true], "file 2 is first and stays locked");
}

#[test]
fn file_sessions_never_push_out_workspace_sessions() {
    let mut s = SavedState::default();
    for n in 0..MAX_SESSIONS {
        s.put_session(WorkspaceSession {
            workspace: PathBuf::from(format!("/ws/{n}")),
            ..WorkspaceSession::default()
        });
    }
    for n in 0..MAX_RECENT_FILES + 3 {
        s.put_file_session(session_of(&file(n, false).path));
    }
    assert_eq!(s.sessions.len(), MAX_SESSIONS);
    assert_eq!(s.file_sessions.len(), MAX_RECENT_FILES);
    assert!(
        s.session(Path::new("/ws/0")).is_some(),
        "the oldest workspace session stays"
    );
    let newest = file_session_dir(Path::new(FILES), &file(MAX_RECENT_FILES + 2, false).path);
    assert!(s.session(&newest).is_some(), "file sessions are found too");
}

#[test]
fn recent_files_survive_the_state_file_and_an_old_file_reads_none() {
    let mut s = SavedState::default();
    s.remember_file(file(1, true), Path::new(FILES));
    s.put_file_session(session_of(&file(1, true).path));
    let json = serde_json::to_string(&s).unwrap();
    assert!(json.contains("\"kind\":\"sqlite\""), "{json}");
    assert_eq!(serde_json::from_str::<SavedState>(&json).unwrap(), s);
    let old: SavedState = serde_json::from_str("{\"recent_workspaces\":[\"/w\"]}").unwrap();
    assert!(
        old.recent_files.is_empty() && old.file_sessions.is_empty(),
        "{old:?}"
    );
}
