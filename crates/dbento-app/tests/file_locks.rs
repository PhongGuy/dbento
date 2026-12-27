//! Reading a file that a session of this process has open must not cost the session its locks.
//!
//! A lock never conflicts inside its own process, so each check is made from a child process,
//! and so is each test that fills the process's table of kept files.
use std::path::{Path, PathBuf};
use std::process::Command;

use dbento_app::value_view::{REPLACE_FILE_CAP, read_capped};
use dbento_core::file_look::{EngineHold, header};

pub(crate) const FULL: &str =
    "too many database files are in use; close all file connections, then try again";
/// The database the child writes to, or what it is to do; unset, a child's test does nothing.
const CHILD: &str = "DBENTO_TEST_APP_LOCKS_CHILD";

/// Whether this is the process [`in_a_child`] started.
pub(crate) fn is_child() -> bool {
    std::env::var_os(CHILD).is_some()
}

/// Runs the test `name` in a process of its own, where [`is_child`] is true, and fails with it.
pub(crate) fn in_a_child(name: &str, told: &Path) {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([name, "--exact", "--nocapture"])
        .env(CHILD, told)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{name}: {child:?}");
}

/// The path [`in_a_child_with_small_files`] told this process of, when it is such a child.
#[cfg(unix)]
pub(crate) fn told() -> Option<PathBuf> {
    std::env::var_os(CHILD).map(PathBuf::from)
}

/// As [`in_a_child`], in a process that can write no file past a few dozen kilobytes: a longer
/// write fails partway, as on a full disk.
#[cfg(unix)]
pub(crate) fn in_a_child_with_small_files(name: &str, told: &Path) {
    let child = Command::new("sh")
        .arg("-c")
        .arg("trap '' XFSZ; ulimit -f 64 && exec \"$0\" \"$1\" --exact --nocapture")
        .arg(std::env::current_exe().unwrap())
        .arg(name)
        .env(CHILD, told)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(said.contains("1 passed"), "{name}: {child:?}");
}

/// A database with an open write transaction, as a session has it.
pub(crate) struct Locked {
    pub(crate) file: PathBuf,
    // Dropped before the hold, as a session's connection is.
    _conn: rusqlite::Connection,
    _hold: EngineHold,
}

impl Locked {
    pub(crate) fn at(file: &Path) -> Self {
        let hold = EngineHold::new();
        let conn = rusqlite::Connection::open(file).unwrap();
        conn.execute_batch("CREATE TABLE t(a); BEGIN IMMEDIATE; INSERT INTO t VALUES (1)")
            .unwrap();
        let locked = Self {
            file: file.to_owned(),
            _conn: conn,
            _hold: hold,
        };
        locked.keeps_others_out();
        locked
    }

    /// Fails unless another program's write is refused.
    pub(crate) fn keeps_others_out(&self) {
        in_a_child("file_locks::child_is_refused", &self.file);
    }
}

#[test]
fn child_is_refused() {
    let Some(file) = std::env::var_os(CHILD) else {
        return;
    };
    let conn = rusqlite::Connection::open(file).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let wrote = conn.execute_batch("INSERT INTO t VALUES (99)");
    assert_eq!(wrote.unwrap_err().to_string(), "database is locked");
}

/// Keeps as many database files in `dir` as can be kept until the hold is dropped.
pub(crate) fn fill_the_table(dir: &Path) -> EngineHold {
    let hold = EngineHold::new();
    for n in 0..64 {
        let file = dir.join(format!("kept-{n}.db"));
        std::fs::write(&file, b"SQLite format 3\0 and the rest").unwrap();
        assert!(
            header(&file).unwrap().is_some(),
            "{n} is looked at and kept"
        );
    }
    hold
}

#[test]
fn replacing_a_value_from_a_database_in_use_keeps_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let db = Locked::at(&dir.path().join("app.db"));
    let bytes = read_capped(&db.file, REPLACE_FILE_CAP).unwrap();
    assert!(bytes.starts_with(b"SQLite format 3\0"));
    db.keeps_others_out();
}
