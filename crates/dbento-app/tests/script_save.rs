//! Saving a tab to a script outside any workspace: Save as file in a file session, its guards,
//! and the conflict check on later saves.
use std::path::{Path, PathBuf};

#[cfg(unix)]
use crate::file_locks::{FULL, fill_the_table, in_a_child, is_child};
use crate::support::{
    FileOpened, click_id, file_opened, label_of, present, restored_outside, wait_real,
};
use dbento_app::shell::Shell;
use dbento_core::file_session_dir;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

fn sqlite(dir: &Path) -> PathBuf {
    let p = dir.join("app.sqlite");
    rusqlite::Connection::open(&p)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    std::fs::canonicalize(&p).unwrap()
}
fn type_sql(cx: &mut TestAppContext, win: AnyWindowHandle, shell: &Entity<Shell>, sql: &str) {
    let tab = shell
        .read_with(cx, |s, _| s.tab().cloned())
        .expect("a tab is open");
    cx.update_window(win, |_, w, cx| {
        tab.update(cx, |t, cx| t.set_sql(sql, w, cx))
    })
    .unwrap();
}
fn save(cx: &mut TestAppContext, win: AnyWindowHandle, shell: &Entity<Shell>) {
    let shell = shell.clone();
    cx.update_window(win, |_, w, cx| {
        shell.update(cx, |s, cx| s.save_active(w, cx))
    })
    .unwrap();
    cx.run_until_parked();
}
fn outside(cx: &mut TestAppContext, shell: &Entity<Shell>) -> Option<PathBuf> {
    shell.read_with(cx, |s, cx| {
        s.tab()?.read(cx).outside_file().map(Path::to_path_buf)
    })
}
// A file session on app.sqlite in `dir` (canonical) with a tab holding `sql`.
fn session(cx: &mut TestAppContext, dir: &Path, sql: &str) -> FileOpened {
    let o = file_opened(cx, &sqlite(dir));
    o.tab_on(cx, "app");
    type_sql(cx, o.win, &o.shell, sql);
    o
}
// Saves through the save dialog, which must open in `dir`, answering `picked`.
fn save_as(cx: &mut TestAppContext, o: &FileOpened, dir: &Path, picked: PathBuf) {
    save(cx, o.win, &o.shell);
    let dir = dir.to_path_buf();
    cx.simulate_new_path_selection(move |at| {
        assert_eq!(
            at,
            dir.as_path(),
            "the dialog opens in the database's folder"
        );
        Some(picked)
    });
    cx.run_until_parked();
}
fn canonical_tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = std::fs::canonicalize(d.path()).unwrap();
    (d, p)
}

#[gpui_kit::test]
fn save_as_file_writes_the_script_and_binds_the_tab(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    let out = dir.join("out.sql");
    save_as(cx, &o, &dir, out.clone());
    wait_real(cx, "the script", |_| out.exists());
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "SELECT 1");
    assert_eq!(outside(cx, &o.shell), Some(out.clone()));
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("Saved out.sql")
    );
    let title = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).title());
    assert_eq!(title, "out.sql");
    let state_dir = file_session_dir(&o.paths().files, &dir.join("app.sqlite"));
    assert!(
        !state_dir.exists(),
        "a save writes nothing under the files folder"
    );
    type_sql(cx, o.win, &o.shell, "SELECT 2");
    save(cx, o.win, &o.shell);
    wait_real(cx, "the second save", |_| {
        std::fs::read_to_string(&out).unwrap() == "SELECT 2"
    });
}

#[gpui_kit::test]
fn save_as_refuses_the_database_its_sidecars_and_other_databases(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    rusqlite::Connection::open(dir.join("other.sql"))
        .unwrap()
        .execute_batch("CREATE TABLE u(a)")
        .unwrap();
    let before = std::fs::read(dir.join("app.sqlite")).unwrap();
    for (name, says) in [
        ("app.sqlite", "app.sqlite is the open database"),
        ("app.sqlite-wal", "app.sqlite-wal belongs to a database"),
        ("app.wal", "app.wal belongs to a database"),
        ("APP.SQLITE-WAL", "APP.SQLITE-WAL belongs to a database"),
        (
            "other.sql",
            "other.sql is a database file; choose another name, or delete it first",
        ),
    ] {
        save_as(cx, &o, &dir, dir.join(name));
        assert_eq!(label_of(cx, o.win, "notice").as_deref(), Some(says));
        assert_eq!(outside(cx, &o.shell), None, "{name} is not bound");
    }
    assert_eq!(std::fs::read(dir.join("app.sqlite")).unwrap(), before);
    assert!(!dir.join("app.sqlite-wal").exists() && !dir.join("app.wal").exists());
    assert!(
        !dir.join("APP.SQLITE-WAL").exists(),
        "an upper-case sidecar is not written"
    );
}

// A script replaced on disk by a database is not overwritten, even when the user answers
// Overwrite to the changed-on-disk question.
#[gpui_kit::test]
fn overwrite_refuses_a_script_replaced_by_a_database(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "mine");
    let out = dir.join("out.sql");
    save_as(cx, &o, &dir, out.clone());
    wait_real(cx, "the script", |_| out.exists());
    // A SQLite header followed by text, so the file still reads as text and reaches the question.
    let db = b"SQLite format 3\0 the rest of a database".to_vec();
    std::fs::write(&out, &db).unwrap();
    type_sql(cx, o.win, &o.shell, "mine 2");
    save(cx, o.win, &o.shell);
    click_id(cx, o.win, "save-conflict-overwrite");
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("out.sql is a database file; choose another name, or delete it first")
    );
    assert_eq!(
        std::fs::read(&out).unwrap(),
        db,
        "the database is untouched"
    );
}

#[cfg(unix)]
#[test]
fn a_save_says_what_to_do_when_too_many_databases_are_in_use() {
    in_a_child(
        "script_save::child_saves_at_the_cap",
        Path::new("at the cap"),
    );
}

#[cfg(unix)]
#[gpui_kit::test]
fn child_saves_at_the_cap(cx: &mut TestAppContext) {
    if !is_child() {
        return;
    }
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    std::fs::write(dir.join("out.sql"), "theirs").unwrap();
    let _hold = fill_the_table(&dir);
    save_as(cx, &o, &dir, dir.join("out.sql"));
    assert_eq!(
        label_of(cx, o.win, "notice"),
        Some(format!(
            "out.sql could not be checked for a database, so nothing was written to it: {FULL}"
        ))
    );
    assert_eq!(outside(cx, &o.shell), None, "not bound");
    let kept = std::fs::read_to_string(dir.join("out.sql")).unwrap();
    assert_eq!(kept, "theirs", "not replaced");
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_link_binds_its_target(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    std::fs::write(dir.join("real.sql"), "old").unwrap();
    std::os::unix::fs::symlink(dir.join("real.sql"), dir.join("link.sql")).unwrap();
    save_as(cx, &o, &dir, dir.join("link.sql"));
    wait_real(cx, "the write", |_| {
        std::fs::read_to_string(dir.join("real.sql")).unwrap() == "SELECT 1"
    });
    assert_eq!(outside(cx, &o.shell), Some(dir.join("real.sql")));
    assert!(
        std::fs::symlink_metadata(dir.join("link.sql"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

// Neither the header nor the name gives these away: a link to nothing, and an empty file whose
// journal says a database is being made in it.
#[cfg(unix)]
#[gpui_kit::test]
fn save_as_refuses_a_broken_link_and_a_database_under_creation(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    std::os::unix::fs::symlink(dir.join("gone.sql"), dir.join("link.sql")).unwrap();
    std::fs::write(dir.join("new.sql"), "").unwrap();
    std::fs::write(dir.join("new.sql-journal"), "pages").unwrap();
    for (name, says) in [
        (
            "link.sql",
            "link.sql is a link to a file that does not exist; choose another name, or delete \
             the link first",
        ),
        (
            "new.sql",
            "new.sql has a database's working file beside it (new.sql-journal) and may be in \
             use; choose another name",
        ),
    ] {
        save_as(cx, &o, &dir, dir.join(name));
        assert_eq!(label_of(cx, o.win, "notice").as_deref(), Some(says));
        assert_eq!(outside(cx, &o.shell), None, "{name} is not bound");
    }
    assert!(!dir.join("gone.sql").exists());
    assert_eq!(std::fs::read(dir.join("new.sql")).unwrap(), b"");
}

#[gpui_kit::test]
fn a_later_save_asks_when_the_script_changed_on_disk(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "mine");
    let out = dir.join("out.sql");
    save_as(cx, &o, &dir, out.clone());
    wait_real(cx, "the script", |_| out.exists());
    std::fs::write(&out, "theirs").unwrap();
    type_sql(cx, o.win, &o.shell, "mine 2");
    save(cx, o.win, &o.shell);
    assert!(present(cx, o.win, "save-conflict-reload"));
    click_id(cx, o.win, "save-conflict-reload");
    let sql = o
        .shell
        .read_with(cx, |s, cx| s.tab().unwrap().read(cx).sql(cx));
    assert_eq!(sql, "theirs");
    std::fs::write(&out, "theirs 2").unwrap();
    type_sql(cx, o.win, &o.shell, "mine 3");
    save(cx, o.win, &o.shell);
    click_id(cx, o.win, "save-conflict-overwrite");
    wait_real(cx, "the overwrite", |_| {
        std::fs::read_to_string(&out).unwrap() == "mine 3"
    });
}

#[cfg(unix)]
#[gpui_kit::test]
fn a_read_only_script_is_not_replaced(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    let out = dir.join("out.sql");
    save_as(cx, &o, &dir, out.clone());
    wait_real(cx, "the script", |_| out.exists());
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o444)).unwrap();
    type_sql(cx, o.win, &o.shell, "SELECT 2");
    save(cx, o.win, &o.shell);
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("out.sql is read-only")
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "SELECT 1");
}

#[cfg(unix)]
#[gpui_kit::test]
fn save_as_refuses_a_read_only_target(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    let out = dir.join("locked.sql");
    std::fs::write(&out, "theirs").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o444)).unwrap();
    save_as(cx, &o, &dir, out.clone());
    assert_eq!(
        label_of(cx, o.win, "notice").as_deref(),
        Some("locked.sql is read-only")
    );
    assert_eq!(
        outside(cx, &o.shell),
        None,
        "a read-only target is not bound"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "theirs");
}

// A FIFO never answers a header read, so the guard must refuse it before opening it.
#[cfg(unix)]
#[test]
fn save_target_refuses_a_fifo_without_reading_it() {
    let (_d, dir) = canonical_tmp();
    let fifo = dir.join("pipe.sql");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(made.success(), "mkfifo makes the pipe");
    let (tx, rx) = std::sync::mpsc::channel();
    let (picked, database) = (fifo.clone(), dir.join("app.sqlite"));
    std::thread::spawn(move || {
        let _ = tx.send(dbento_app::query_files::save_target(&picked, &database));
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(
        got.ok(),
        Some(Err(
            "pipe.sql is not a regular file; choose another name".to_owned()
        )),
        "refused at once"
    );
}

#[gpui_kit::test]
fn a_script_whose_folder_is_gone_fails_to_save(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let o = session(cx, &dir, "SELECT 1");
    std::fs::create_dir(dir.join("sub")).unwrap();
    let out = dir.join("sub/out.sql");
    save_as(cx, &o, &dir, out.clone());
    wait_real(cx, "the script", |_| out.exists());
    std::fs::remove_dir_all(dir.join("sub")).unwrap();
    type_sql(cx, o.win, &o.shell, "SELECT 2");
    save(cx, o.win, &o.shell);
    assert!(present(cx, o.win, "save-error-ok"), "Cannot save shows");
    assert!(!dir.join("sub").exists(), "the folder is not recreated");
}

#[gpui_kit::test]
fn a_deleted_script_is_recreated_by_save(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let q = dir.join("q.sql");
    let o = restored_outside(cx, &q, Some("SELECT 4"), true);
    save(cx, o.win, &o.shell);
    wait_real(cx, "the script", |_| q.exists());
    assert_eq!(std::fs::read_to_string(&q).unwrap(), "SELECT 4");
    assert_eq!(outside(cx, &o.shell), Some(q));
}

#[gpui_kit::test]
fn a_workspace_tab_bound_to_a_script_saves_to_it(cx: &mut TestAppContext) {
    let (_d, dir) = canonical_tmp();
    let q = dir.join("q.sql");
    std::fs::write(&q, "SELECT 1").unwrap();
    let o = restored_outside(cx, &q, None, true);
    type_sql(cx, o.win, &o.shell, "SELECT 5");
    save(cx, o.win, &o.shell);
    assert!(!present(cx, o.win, "save-name"), "no name is asked");
    wait_real(cx, "the save", |_| {
        std::fs::read_to_string(&q).unwrap() == "SELECT 5"
    });
}

// A script unreadable at restore binds with no disk text, so a later save cannot know it is
// unchanged: it asks instead of overwriting.
#[cfg(unix)]
#[gpui_kit::test]
fn a_script_unreadable_at_restore_asks_before_its_first_save(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (_d, dir) = canonical_tmp();
    let q = dir.join("q.sql");
    std::fs::write(&q, "theirs").unwrap();
    std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o000)).unwrap();
    let o = restored_outside(cx, &q, Some("mine"), true);
    std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o644)).unwrap();
    save(cx, o.win, &o.shell);
    assert!(present(cx, o.win, "save-conflict-reload"), "the save asks");
    assert_eq!(std::fs::read_to_string(&q).unwrap(), "theirs");
}
