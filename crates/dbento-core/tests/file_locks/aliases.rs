//! A DuckDB file reached by a second name, or replaced, while a session here has it open: the
//! open is refused, and the first session keeps its lock and its rows.
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Db, Sniff, all_ok, first};
use crate::support::text;
use dbento_core::{
    FileKind, Session, SessionOptions, connect, file_session_dir, file_workspace, probe_writable,
};

const DUCK: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)";
const DUCK_INSERT: &str = "duck:INSERT INTO t VALUES (99)";
const COUNT: &str = "SELECT count(*) FROM t";

/// Every way a file is opened by its path.
#[derive(Debug, Clone, Copy)]
enum Open {
    Probe,
    ReadOnly,
    Writable,
}

impl Open {
    const ALL: [Open; 3] = [Open::Probe, Open::ReadOnly, Open::Writable];

    /// Opens `file`, which must be refused with `why`.
    async fn is_refused(self, db: &Db, file: &Path, why: &str) {
        let said = match self {
            Open::Probe => probe_writable(file, FileKind::Duckdb).map_err(|e| e.to_string()),
            Open::ReadOnly => session(db, file, true).await.map(drop),
            Open::Writable => session(db, file, false).await.map(drop),
        };
        let said = said.expect_err("the open is refused");
        assert!(said.contains(why), "{self:?}: {said}");
    }
}

async fn session(db: &Db, file: &Path, read_only: bool) -> Result<Session, String> {
    let state = file_session_dir(&db.dir.path().join("files"), file);
    let ws = file_workspace(file, FileKind::Duckdb, read_only, state).unwrap();
    connect(&ws, &ws.connections()[0], None, SessionOptions::default())
        .await
        .map_err(|e| e.to_string())
}

/// The database under a second name in the same folder.
fn link(db: &Db) -> PathBuf {
    let link = db.file.with_file_name("b.duckdb");
    std::fs::hard_link(&db.file, &link).unwrap();
    link
}

fn locked(db: &Db) {
    let other = db.child(DUCK_INSERT);
    assert!(
        other.starts_with("refused"),
        "another program got in: {other}"
    );
}

#[tokio::test]
async fn a_hard_link_of_an_open_file_is_refused_and_costs_no_lock() {
    let why = "`b.duckdb` is the same file as `app.duckdb`, which is already open here. \
               Use that connection, or close it first.";
    for read_only in [false, true] {
        for open in Open::ALL {
            let db = Db::duck(DUCK);
            let link = link(&db);
            let mut s = db.session(read_only).await;
            assert_eq!(first(&mut s, COUNT).await, text("1"));
            locked(&db);
            open.is_refused(&db, &link, why).await;
            locked(&db);
            assert_eq!(first(&mut s, COUNT).await, text("1"));
            s.close().await.unwrap();
        }
    }
}

/// The other name is as good as the first once nothing here has the file open.
#[tokio::test]
async fn a_hard_link_opens_with_every_row_once_the_file_is_closed() {
    let db = Db::duck(DUCK);
    let link = link(&db);
    let mut a = db.session(false).await;
    let mut b = db.session(false).await;
    all_ok(&mut a, "INSERT INTO t VALUES (2)").await;
    let why = "is the same file as";
    Open::Writable.is_refused(&db, &link, why).await;
    all_ok(&mut b, "INSERT INTO t VALUES (3)").await;
    a.close().await.unwrap();
    Open::Writable.is_refused(&db, &link, why).await;
    b.close().await.unwrap();
    let mut c = session(&db, &link, false).await.unwrap();
    assert_eq!(first(&mut c, COUNT).await, text("3"));
    c.close().await.unwrap();
}

#[tokio::test]
async fn a_renamed_open_file_is_refused_under_its_new_name() {
    let why = "`moved.duckdb` is the same file as `app.duckdb`, which is already open here.";
    let db = Db::duck(DUCK);
    let mut s = db.session(false).await;
    all_ok(&mut s, "INSERT INTO t VALUES (2)").await;
    let moved = db.file.with_file_name("moved.duckdb");
    std::fs::rename(&db.file, &moved).unwrap();
    for open in Open::ALL {
        open.is_refused(&db, &moved, why).await;
    }
    all_ok(&mut s, "INSERT INTO t VALUES (3)").await;
    s.close().await.unwrap();
    let mut s = session(&db, &moved, false).await.unwrap();
    assert_eq!(first(&mut s, COUNT).await, text("3"));
    s.close().await.unwrap();
}

/// A session on a path must be on the file that is there, not on one that was.
#[tokio::test]
async fn a_new_file_at_an_open_path_is_refused_until_the_old_one_is_closed() {
    let why = "`app.duckdb` was replaced by another file while it was open here. \
               Close every session on it, then open it again.";
    let db = Db::duck(DUCK);
    let mut s = db.session(false).await;
    assert_eq!(first(&mut s, COUNT).await, text("1"));
    let new = Db::duck("CREATE TABLE t(a INTEGER); INSERT INTO t SELECT range FROM range(7)");
    // Made in the same folder first, since a rename does not cross file systems.
    let beside = db.file.with_file_name("new.duckdb");
    std::fs::copy(&new.file, &beside).unwrap();
    std::fs::rename(&beside, &db.file).unwrap();
    for open in Open::ALL {
        open.is_refused(&db, &db.file, why).await;
    }
    assert_eq!(first(&mut s, COUNT).await, text("1"), "still the old file");
    s.close().await.unwrap();
    let mut s = db.session(false).await;
    assert_eq!(first(&mut s, COUNT).await, text("7"));
    s.close().await.unwrap();
}

/// New times on the file, earlier ones too, leave it the same file.
#[tokio::test]
async fn a_touched_file_is_still_shared() {
    let db = Db::duck(DUCK);
    let mut a = db.session(false).await;
    all_ok(&mut a, "INSERT INTO t VALUES (2)").await;
    for time in ["200001010000", "203001010000"] {
        // A process of its own: opening the file here would drop the lock.
        let mut touch = Command::new("touch");
        assert!(
            touch
                .args(["-t", time])
                .arg(&db.file)
                .status()
                .unwrap()
                .success()
        );
        let mut b = db.session(false).await;
        assert_eq!(first(&mut b, COUNT).await, text("2"));
        b.close().await.unwrap();
        locked(&db);
    }
    a.close().await.unwrap();
}

#[tokio::test]
async fn two_different_files_open_side_by_side() {
    let db = Db::duck(DUCK);
    let copy = db.file.with_file_name("copy.duckdb");
    std::fs::copy(&db.file, &copy).unwrap();
    for (one, two) in [(false, false), (false, true), (true, false), (true, true)] {
        let mut a = db.session(one).await;
        let mut b = session(&db, &copy, two).await.unwrap();
        assert_eq!(first(&mut a, COUNT).await, text("1"));
        assert_eq!(first(&mut b, COUNT).await, text("1"));
        assert_eq!(probe_writable(&copy, FileKind::Duckdb).is_ok(), !two);
        a.close().await.unwrap();
        b.close().await.unwrap();
    }
}

#[tokio::test]
async fn a_look_through_a_hard_link_keeps_the_duckdb_lock() {
    let db = Db::duck(DUCK);
    let link = link(&db);
    let mut s = db.session(false).await;
    assert_eq!(first(&mut s, COUNT).await, text("1"));
    Sniff.at(&link, db.kind);
    locked(&db);
    s.close().await.unwrap();
}
