//! These run on Linux, macOS and Windows, so they use only what every platform has.
use std::convert::Infallible;
use std::path::{Path, PathBuf};

use dbento_workspace::file_look::EngineHold;
use rusqlite::Connection;

use super::{file_id, opened};
use crate::approval::{ApprovalStore, ApprovalTarget, TargetMatch};
use crate::session::{Session, SessionOptions, connect};
use crate::workspace::Workspace;

/// A workspace whose connection `lite` is a SQLite file with two rows, and that file.
struct Lite {
    dir: tempfile::TempDir,
    ws: Workspace,
    db: PathBuf,
}

impl Lite {
    fn new() -> Lite {
        let dir = tempfile::tempdir().unwrap();
        let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let db = dir.path().join("app.db");
        sql(
            &db,
            "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2)",
        );
        Lite { dir, ws, db }
    }

    async fn session(&self) -> Session {
        let conn = self.ws.declared("lite").unwrap();
        connect(&self.ws, conn, None, SessionOptions::default())
            .await
            .unwrap()
    }
}

/// Runs `text` on its own connection to the file at `path`, closed again.
fn sql(path: &Path, text: &str) {
    Connection::open(path).unwrap().execute_batch(text).unwrap();
}

#[test]
fn an_ordinary_save_keeps_the_identity() {
    let lite = Lite::new();
    let before = file_id(&lite.db).expect("an identity");
    for save in [
        "INSERT INTO t VALUES (3)",
        "VACUUM",
        "PRAGMA journal_mode = WAL; INSERT INTO t VALUES (4); PRAGMA wal_checkpoint(TRUNCATE)",
    ] {
        sql(&lite.db, save);
        assert_eq!(file_id(&lite.db).as_ref(), Some(&before), "{save}");
    }
}

#[test]
fn a_restore_through_the_backup_api_keeps_the_identity() {
    let lite = Lite::new();
    let before = file_id(&lite.db).expect("an identity");
    let backup = lite.dir.path().join("backup.db");
    std::fs::copy(&lite.db, &backup).unwrap();
    sql(&lite.db, "DELETE FROM t");
    let mut target = Connection::open(&lite.db).unwrap();
    let source = Connection::open(&backup).unwrap();
    rusqlite::backup::Backup::new(&source, &mut target)
        .unwrap()
        .run_to_completion(100, std::time::Duration::ZERO, None)
        .unwrap();
    let rows: i64 = target
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 2, "the backup was restored");
    drop(target);
    assert_eq!(file_id(&lite.db), Some(before));
}

#[test]
fn another_file_at_the_path_has_another_identity() {
    let lite = Lite::new();
    let copy = lite.dir.path().join("copy.db");
    let before = file_id(&lite.db).expect("an identity");
    std::fs::copy(&lite.db, &copy).unwrap();
    std::fs::rename(&copy, &lite.db).unwrap();
    let renamed = file_id(&lite.db).expect("an identity");
    assert_ne!(renamed, before, "renamed over");
    std::fs::copy(&lite.db, &copy).unwrap();
    std::fs::remove_file(&lite.db).unwrap();
    std::fs::copy(&copy, &lite.db).unwrap();
    assert_ne!(file_id(&lite.db), Some(renamed), "removed and copied back");
}

#[test]
fn a_file_swapped_around_the_open_or_gone_is_not_told() {
    let hold = EngineHold::new();
    let lite = Lite::new();
    let copy = lite.dir.path().join("copy.db");
    std::fs::copy(&lite.db, &copy).unwrap();
    let ((), steady) = opened(&lite.db, &hold, || Ok::<_, Infallible>(())).unwrap();
    assert_eq!(steady, file_id(&lite.db));
    assert!(steady.is_some());
    let ((), swapped) = opened(&lite.db, &hold, || {
        std::fs::rename(&copy, &lite.db).unwrap();
        Ok::<_, Infallible>(())
    })
    .unwrap();
    assert_eq!(swapped, None);
    let ((), gone) = opened(&copy, &hold, || Ok::<_, Infallible>(())).unwrap();
    assert_eq!(gone, None);
}

#[tokio::test]
async fn a_sqlite_session_reports_the_file_it_opened() {
    let lite = Lite::new();
    let conn = lite.ws.declared("lite").unwrap();
    let store = ApprovalStore::open(&lite.dir.path().join("approvals")).unwrap();
    let before = ApprovalTarget::of(conn);
    let s = lite.session().await;
    let target = store.target_of(conn, &s.reached()).unwrap();
    assert_eq!(before.compare(&target), TargetMatch::Same);
    s.close().await.unwrap();
    let copy = lite.dir.path().join("copy.db");
    std::fs::copy(&lite.db, &copy).unwrap();
    std::fs::remove_file(&lite.db).unwrap();
    std::fs::rename(&copy, &lite.db).unwrap();
    let s = lite.session().await;
    let target = store.target_of(conn, &s.reached()).unwrap();
    assert_eq!(before.compare(&target), TargetMatch::Different);
    assert_eq!(ApprovalTarget::of(conn).compare(&target), TargetMatch::Same);
    assert_eq!(format!("{:?}", s.reached()), "SessionReached { .. }");
    s.close().await.unwrap();
}

/// The open file is the old one, whatever has its name now.
#[cfg(unix)]
#[tokio::test]
async fn an_open_session_keeps_reporting_its_own_file() {
    let lite = Lite::new();
    let conn = lite.ws.declared("lite").unwrap();
    let store = ApprovalStore::open(&lite.dir.path().join("approvals")).unwrap();
    let before = ApprovalTarget::of(conn);
    let s = lite.session().await;
    let copy = lite.dir.path().join("copy.db");
    std::fs::copy(&lite.db, &copy).unwrap();
    std::fs::rename(&copy, &lite.db).unwrap();
    let target = store.target_of(conn, &s.reached()).unwrap();
    assert_eq!(before.compare(&target), TargetMatch::Same);
    assert_eq!(
        before.compare(&ApprovalTarget::of(conn)),
        TargetMatch::Different
    );
    s.close().await.unwrap();
}

/// DuckDB opens its file without sharing it, and the identity must still be readable then.
#[cfg(windows)]
#[test]
fn a_file_another_handle_holds_alone_still_has_an_identity() {
    use std::os::windows::fs::OpenOptionsExt;
    let lite = Lite::new();
    let before = file_id(&lite.db).expect("an identity");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&lite.db)
        .unwrap();
    assert_eq!(file_id(&lite.db), Some(before));
    drop(held);
}
