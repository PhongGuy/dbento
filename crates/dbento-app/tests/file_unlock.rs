//! The badge of a file session and its one-click unlock.
use std::path::{Path, PathBuf};

use crate::support::{FileOpened, LONG, click_id, file_opened, label_of, present, wait_real};
use gpui_kit::TestAppContext;

pub(crate) fn sqlite(dir: &Path) -> PathBuf {
    let p = dir.join("app.sqlite");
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
fn badge(cx: &mut TestAppContext, o: &FileOpened) -> Option<String> {
    label_of(cx, o.win, "file-mode")
}
fn wait_badge(cx: &mut TestAppContext, o: &FileOpened, want: &str) {
    wait_real(cx, want, |cx| badge(cx, o).as_deref() == Some(want));
}
fn wait_notice(cx: &mut TestAppContext, o: &FileOpened, part: &str) {
    wait_real(cx, part, |cx| {
        label_of(cx, o.win, "notice").is_some_and(|n| n.contains(part))
    });
}

#[gpui_kit::test]
fn unlocking_lets_writes_through_and_is_remembered(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    let o = file_opened(cx, &p);
    o.tab_on(cx, "app");
    assert_eq!(badge(cx, &o).as_deref(), Some("Read-only"));
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    o.idle(cx);
    assert_eq!(count(&p), 1, "locked first");
    click_id(cx, o.win, "unlock-file");
    wait_badge(cx, &o, "Writable");
    assert!(!present(cx, o.win, "unlock-file"), "nothing left to unlock");
    o.run(cx, "INSERT INTO t VALUES (2, 'b')");
    o.idle(cx);
    assert_eq!(count(&p), 2, "the write went through");
    wait_real(cx, "the remembered unlock", |_| {
        o.saved()
            .recent_files
            .first()
            .is_some_and(|f| f.path == p && f.writable)
    });
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_write_protected_file_stays_read_only(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let d = tempfile::tempdir().unwrap();
    let p = sqlite(d.path());
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o444)).unwrap();
    let o = file_opened(cx, &p);
    click_id(cx, o.win, "unlock-file");
    wait_notice(cx, &o, "write-protected");
    assert_eq!(badge(cx, &o).as_deref(), Some("Read-only"));
    assert_eq!(
        o.shell.read_with(cx, |s, _| s.file().map(|f| f.writable)),
        Some(false)
    );
    assert!(
        o.saved().recent_files.iter().all(|f| !f.writable),
        "nothing remembered writable"
    );
}

#[gpui_kit::test]
fn keep_on_a_running_statement_leaves_the_file_locked(cx: &mut TestAppContext) {
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &sqlite(d.path()));
    o.tab_on(cx, "app");
    o.run(cx, LONG);
    click_id(cx, o.win, "unlock-file");
    assert!(
        present(cx, o.win, "confirm-dialog"),
        "the unlock asks first"
    );
    let button = label_of(cx, o.win, "discard-close");
    assert_eq!(button.as_deref(), Some("Unlock"));
    click_id(cx, o.win, "discard-keep");
    assert_eq!(badge(cx, &o).as_deref(), Some("Read-only"));
    let running = o.shell.read_with(cx, |s, cx| {
        s.tab().unwrap().read(cx).model().read(cx).running()
    });
    assert!(running, "Keep leaves the statement running");
}

#[cfg(feature = "duckdb")]
fn duck(dir: &Path) -> PathBuf {
    let p = dir.join("app.duckdb");
    dbento_testkit::duckdb_file(
        &p,
        "CREATE TABLE t(id INTEGER); INSERT INTO t VALUES (1), (2);",
    );
    std::fs::canonicalize(&p).unwrap()
}

#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn a_duckdb_unlock_is_refused_while_another_session_holds_the_file(cx: &mut TestAppContext) {
    use dbento_core::{FileKind, SessionOptions, connect, file_workspace};
    let d = tempfile::tempdir().unwrap();
    let p = duck(d.path());
    let o = file_opened(cx, &p);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ws = file_workspace(&p, FileKind::Duckdb, true, d.path().join("held")).unwrap();
    let held = rt
        .block_on(connect(
            &ws,
            &ws.connections()[0],
            None,
            SessionOptions::default(),
        ))
        .unwrap();
    click_id(cx, o.win, "unlock-file");
    wait_notice(cx, &o, "already open read-only in this process");
    assert_eq!(badge(cx, &o).as_deref(), Some("Read-only"));
    rt.block_on(held.close()).unwrap();
    click_id(cx, o.win, "unlock-file");
    wait_badge(cx, &o, "Writable");
}

// Repeats core's close-then-open Unknown through the app's own disconnect path.
#[cfg(feature = "duckdb")]
#[gpui_kit::test]
fn unlock_closes_the_tab_and_explorer_sessions_first(cx: &mut TestAppContext) {
    use dbento_app::explorer::part_id;
    let d = tempfile::tempdir().unwrap();
    let o = file_opened(cx, &duck(d.path()));
    o.tab_on(cx, "app");
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    click_id(cx, o.win, part_id("connection-toggle", "app"));
    wait_real(cx, "the catalog", |cx| {
        label_of(cx, o.win, ("tree-row", 0usize)).is_some()
    });
    click_id(cx, o.win, "unlock-file");
    wait_badge(cx, &o, "Writable");
    o.run(cx, "INSERT INTO t VALUES (3)");
    o.idle(cx);
    o.run(cx, "SELECT * FROM t");
    o.idle(cx);
    wait_real(cx, "three rows", |cx| {
        label_of(cx, o.win, "footer-rows").as_deref() == Some("3 rows")
    });
}
