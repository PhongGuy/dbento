//! A database file opened without a workspace: a session of its own, read-only first, nothing
//! written beside it, and none of a workspace's extras.
use std::path::{Path, PathBuf};

use crate::support::{file_opened, file_opened_in, label_of, wait_real};
use dbento_app::app::{AppPaths, MAX_RECENT_FILES, RecentFile, SavedState};
use dbento_app::drafts::{Draft, Drafts};
use dbento_app::persist::save_json;
use dbento_core::{FileKind, file_session_dir};
use gpui_kit::{AppContext as _, TestAppContext};

fn sqlite(dir: &Path, name: &str) -> PathBuf {
    let p = dir.join(name);
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a');",
        )
        .unwrap();
    std::fs::canonicalize(&p).unwrap()
}
fn count(p: &Path) -> i64 {
    rusqlite::Connection::open_with_flags(p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap()
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}
// Every entry of `dir` with its bytes, sorted, so any file made or changed shows.
fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut all: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap_or_default(),
            )
        })
        .collect();
    all.sort();
    all
}
fn seed(files: &Path, list: &[RecentFile]) {
    let paths = AppPaths::in_dir(files);
    let mut s = SavedState::default();
    for f in list.iter().rev() {
        s.remember_file(f.clone(), &paths.files);
    }
    save_json(&paths.state, &s).unwrap();
}

#[gpui_kit::test]
fn a_sqlite_file_opens_read_only_in_a_session_of_its_own(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    let o = file_opened(cx, &p);
    let (file, dir) = o.shell.read_with(cx, |s, _| {
        (
            s.file().cloned(),
            s.workspace().map(|w| w.dir().to_path_buf()),
        )
    });
    let file = file.expect("a file session");
    assert_eq!(
        (file.path.as_path(), file.kind, file.writable),
        (p.as_path(), FileKind::Sqlite, false)
    );
    let vdir = file_session_dir(&o.paths().files, &p);
    assert_eq!(dir, Some(vdir.clone()));
    assert_eq!(
        label_of(cx, o.win, "title-workspace").as_deref(),
        Some("app.sqlite")
    );
    o.tab_on(cx, "app");
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    o.idle(cx);
    assert_eq!(count(&p), 1, "the engine refused the write");
    assert!(!vdir.exists(), "nothing is written under the session dir");
    wait_real(cx, "the state write", |_| {
        !o.saved().recent_files.is_empty()
    });
    let saved = o.saved();
    assert_eq!(saved.recent_files[0].path, p);
    assert!(!saved.recent_files[0].writable, "remembered locked");
    assert_eq!(
        saved.last_workspace, None,
        "a file is never the next start's workspace"
    );
    assert!(saved.recent_workspaces.is_empty(), "nor a recent workspace");
    assert!(
        o.shell.read_with(cx, |s, _| s.team().is_none()),
        "no team sync"
    );
}

#[gpui_kit::test]
fn the_files_folder_is_byte_identical_after_a_session(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.db");
    let before = snapshot(d.path());
    let o = file_opened(cx, &p);
    o.tab_on(cx, "app");
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    o.close_workspace(cx);
    assert_eq!(snapshot(d.path()), before);
}

#[gpui_kit::test]
fn a_file_that_is_no_database_is_refused_in_the_welcome_view(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("notes.txt");
    std::fs::write(&p, "just some notes, not a database").unwrap();
    let o = file_opened(cx, &p);
    assert!(
        o.shell
            .read_with(cx, |s, _| s.workspace().is_none() && s.file().is_none())
    );
    let error = label_of(cx, o.win, "welcome-error").expect("the error shows");
    assert!(
        error.contains("is not a SQLite or DuckDB database"),
        "{error}"
    );
    assert!(o.saved().recent_files.is_empty(), "nothing is remembered");
}

#[gpui_kit::test]
fn a_file_remembered_writable_reopens_writable(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    let files = tempfile::tempdir().unwrap();
    seed(
        files.path(),
        &[RecentFile::new(p.clone(), FileKind::Sqlite, true)],
    );
    let o = file_opened_in(cx, files, &p);
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.file().map(|f| f.writable)),
        Some(true)
    );
    o.tab_on(cx, "app");
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    o.idle(cx);
    assert_eq!(count(&p), 2, "the write went through");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_remembered_file_write_protected_since_opens_read_only(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    let files = tempfile::tempdir().unwrap();
    seed(
        files.path(),
        &[RecentFile::new(p.clone(), FileKind::Sqlite, true)],
    );
    let o = file_opened_in(cx, files, &p);
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.file().map(|f| f.writable)),
        Some(false)
    );
    let notice = label_of(cx, o.win, "notice").expect("a notice says why");
    assert!(notice.contains("opened read-only"), "{notice}");
    wait_real(cx, "the state write", |_| {
        !o.saved().recent_files.is_empty()
    });
    assert!(
        o.saved().recent_files[0].writable,
        "the remembered unlock is kept"
    );
}

#[gpui_kit::test]
fn a_folder_opened_after_a_file_leaves_file_mode(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    let o = file_opened(cx, &p);
    let fx = crate::support::fixture("", "");
    let (shell, dir) = (o.shell.clone(), fx.dir.path().to_path_buf());
    cx.update_window(o.win, |_, w, cx| {
        shell.update(cx, |s, cx| s.open_workspace(dir, w, cx))
    })
    .unwrap();
    cx.run_until_parked();
    assert!(
        o.shell.read_with(cx, |s, _| s.file().is_none()),
        "file mode ends"
    );
    wait_real(cx, "the folder is remembered", |_| {
        o.saved().last_workspace.is_some()
    });
}

#[gpui_kit::test]
fn opening_one_file_too_many_keeps_the_oldest_files_drafts(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    let files = tempfile::tempdir().unwrap();
    let paths = AppPaths::in_dir(files.path());
    let old: Vec<RecentFile> = (0..MAX_RECENT_FILES)
        .map(|i| RecentFile::new(d.path().join(format!("gone{i}.db")), FileKind::Sqlite, true))
        .collect();
    seed(files.path(), &old);
    let oldest = old[MAX_RECENT_FILES - 1].path.clone();
    let oldest_dir = file_session_dir(&paths.files, &oldest);
    let drafts = Drafts::new(paths.drafts.clone());
    drafts
        .write(&Draft::new(
            &Drafts::new_id(),
            &oldest_dir,
            "gone",
            None,
            "SELECT 1",
        ))
        .unwrap();
    let o = file_opened_in(cx, files, &p);
    wait_real(cx, "the state write", |_| {
        let r = o.saved().recent_files;
        r.len() == MAX_RECENT_FILES && r[0].path == p && !r.iter().any(|f| f.path == oldest)
    });
    // Anything the open left running in the background has its chance to delete first.
    cx.run_until_parked();
    let kept: Vec<String> = drafts
        .load(&oldest_dir)
        .into_iter()
        .map(|d| d.sql)
        .collect();
    assert_eq!(kept, ["SELECT 1"]);
}

#[gpui_kit::test]
fn a_file_pushed_off_the_list_gets_its_text_back_when_opened_again(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let first = sqlite(d.path(), "first.sqlite");
    let o = file_opened(cx, &first);
    o.draft_on(cx, "first", "SELECT 'unsaved'");
    for i in 0..MAX_RECENT_FILES {
        o.open(cx, &sqlite(d.path(), &format!("next{i}.sqlite")));
    }
    wait_real(cx, "the first file to leave the list", |_| {
        let r = o.saved().recent_files;
        r.len() == MAX_RECENT_FILES && !r.iter().any(|f| f.path == first)
    });
    cx.run_until_parked();
    o.open(cx, &first);
    assert_eq!(o.sqls(cx), ["SELECT 'unsaved'"]);
}

#[gpui_kit::test]
fn a_file_reopened_gets_its_tabs_back(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path(), "app.sqlite");
    let o = file_opened(cx, &p);
    o.tab_on(cx, "app");
    o.close_workspace(cx);
    o.open(cx, &p);
    assert_eq!(o.shell.read_with(cx, |s, _| s.tabs().len()), 1);
    wait_real(cx, "the file session", |_| {
        let s = o.saved();
        s.sessions.is_empty() && s.file_sessions.len() == 1
    });
}

#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn a_duckdb_file_opens_read_only_too(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("app.duckdb");
    dbento_testkit::duckdb_file(
        &p,
        "CREATE TABLE t(id INTEGER); INSERT INTO t VALUES (1), (2);",
    );
    let p = std::fs::canonicalize(&p).unwrap();
    let o = file_opened(cx, &p);
    let file = o
        .shell
        .read_with(cx, |s, _| s.file().cloned())
        .expect("a file session");
    assert_eq!((file.kind, file.writable), (FileKind::Duckdb, false));
    o.tab_on(cx, "app");
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    wait_real(cx, "two rows", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("2 rows")
    });
}

/// One file under two names is one database: the second name says so, and keeps its unlock for
/// when the first is closed.
#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn a_second_name_of_an_open_duckdb_file_says_so_and_keeps_its_unlock(cx: &mut TestAppContext) {
    use dbento_core::{SessionOptions, connect, file_workspace};
    let d = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(d.path()).unwrap();
    let (p, link) = (dir.join("a.duckdb"), dir.join("b.duckdb"));
    dbento_testkit::duckdb_file(&p, "CREATE TABLE t(id INTEGER);");
    std::fs::hard_link(&p, &link).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ws = file_workspace(&p, FileKind::Duckdb, false, dir.join("held")).unwrap();
    let conn = &ws.connections()[0];
    let held = rt
        .block_on(connect(&ws, conn, None, SessionOptions::default()))
        .unwrap();
    let files = tempfile::tempdir().unwrap();
    seed(
        files.path(),
        &[RecentFile::new(link.clone(), FileKind::Duckdb, true)],
    );
    let o = file_opened_in(cx, files, &link);
    let writable =
        |cx: &mut TestAppContext| (o.shell).read_with(cx, |s, _| s.file().map(|f| f.writable));
    assert_eq!(writable(cx), Some(false));
    let notice = label_of(cx, o.win, "notice").expect("a notice says why");
    let why = "`b.duckdb` is the same file as `a.duckdb`, which is already open here.";
    assert!(notice.contains(why), "{notice}");
    rt.block_on(held.close()).unwrap();
    o.open(cx, &link);
    assert_eq!(writable(cx), Some(true), "the unlock was remembered");
}
