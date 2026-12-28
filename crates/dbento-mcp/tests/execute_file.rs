//! An approval is bound to the database file it was given for, not only to its path.
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use crate::common::TestServer;
use dbento_core::{Decision, GrantState};
use dbento_mcp::ApprovedStep;
use serde_json::{Value, json};

const SETUP: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);";
const DELETE: &str = "DELETE FROM t WHERE a = 1";

fn call(connection: &str) -> Value {
    json!({"connection": connection, "sql": DELETE})
}

fn data(server: &TestServer, name: &str) -> PathBuf {
    server.root().join("data").join(name)
}

/// Calls `execute` after the file behind `connection` was replaced. Nothing may run: the call asks
/// again, `files` keep their bytes, and an approval of the new request then runs once.
async fn asks_again(server: &TestServer, connection: &str, old: &str, files: &[&Path]) {
    let read = || -> Vec<Vec<u8>> { files.iter().map(|f| std::fs::read(f).unwrap()).collect() };
    let before = read();
    let e = server.err("execute", call(connection)).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().expect("a new request").to_owned();
    assert_ne!(new, old, "the old request was named");
    assert_eq!(read(), before, "a file was written");
    let pending = server.approvals().pending();
    let ids: Vec<_> = pending.iter().map(|r| r.id()).collect();
    assert_eq!(ids, [new.as_str()], "only the new request waits");
    server.approvals().decide(&new, Decision::Approve).unwrap();
    let out = server.ok("execute", call(connection)).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
}

#[tokio::test]
async fn a_sqlite_file_renamed_over_asks_again() {
    let server = TestServer::sqlite(SETUP, "").await;
    let (app, kept, new) = (
        data(&server, "app.db"),
        data(&server, "kept.db"),
        data(&server, "new.db"),
    );
    let old = server.decided("lite", DELETE, Decision::Approve).await;
    std::fs::hard_link(&app, &kept).unwrap();
    std::fs::copy(&app, &new).unwrap();
    std::fs::rename(&new, &app).unwrap();
    asks_again(&server, "lite", &old, &[&app, &kept]).await;
}

/// The removed file's inode is often reused at once, so only its creation time tells the two apart.
#[tokio::test]
async fn a_sqlite_file_removed_and_copied_back_asks_again() {
    let server = TestServer::sqlite(SETUP, "").await;
    let (app, backup) = (data(&server, "app.db"), data(&server, "backup.db"));
    std::fs::copy(&app, &backup).unwrap();
    let old = server.decided("lite", DELETE, Decision::Approve).await;
    std::fs::remove_file(&app).unwrap();
    std::fs::copy(&backup, &app).unwrap();
    asks_again(&server, "lite", &old, &[&app, &backup]).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_pointed_at_another_sqlite_file_asks_again() {
    let server = TestServer::sqlite(SETUP, "").await;
    let (app, a, b) = (
        data(&server, "app.db"),
        data(&server, "a.db"),
        data(&server, "b.db"),
    );
    std::fs::rename(&app, &a).unwrap();
    std::fs::copy(&a, &b).unwrap();
    std::os::unix::fs::symlink(&a, &app).unwrap();
    let old = server.decided("lite", DELETE, Decision::Approve).await;
    std::fs::remove_file(&app).unwrap();
    std::os::unix::fs::symlink(&b, &app).unwrap();
    asks_again(&server, "lite", &old, &[&a, &b]).await;
}

const LITE: &str = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n";

/// A server whose database file is replaced, by a rename, when an approved run gets to `step`.
/// data/kept.db is a second name for the approved file.
async fn swapped_at(step: ApprovedStep) -> TestServer {
    let root = Arc::new(OnceLock::<PathBuf>::new());
    let at = Arc::clone(&root);
    let server = TestServer::start_with(LITE, move |o| {
        o.approved_step(move |now| {
            if now == step {
                let data = at.get().expect("the root is set").join("data");
                std::fs::rename(data.join("new.db"), data.join("app.db")).unwrap();
            }
        })
    })
    .await;
    let dir = server.root().join("data");
    std::fs::create_dir(&dir).unwrap();
    rusqlite::Connection::open(dir.join("app.db"))
        .unwrap()
        .execute_batch(SETUP)
        .unwrap();
    std::fs::hard_link(dir.join("app.db"), dir.join("kept.db")).unwrap();
    std::fs::copy(dir.join("app.db"), dir.join("new.db")).unwrap();
    root.set(server.root().to_path_buf()).unwrap();
    server
}

/// Calls `execute` while the file is swapped, and returns its error: neither file was written and
/// the approval `old` is spent without a run.
async fn swapped_error(server: &TestServer, old: &str) -> Value {
    let approved = std::fs::read(data(server, "app.db")).unwrap();
    let e = server.err("execute", call("lite")).await;
    assert!(!data(server, "new.db").exists(), "the swap never ran");
    for file in ["app.db", "kept.db"] {
        assert_eq!(
            std::fs::read(data(server, file)).unwrap(),
            approved,
            "{file}"
        );
    }
    assert_eq!(
        server.approvals().grant_state(old),
        GrantState::NotRun,
        "the approval is spent"
    );
    e
}

#[tokio::test]
async fn a_file_replaced_before_the_run_opens_it_asks_for_the_new_one() {
    let server = swapped_at(ApprovedStep::Claimed).await;
    let old = server.decided("lite", DELETE, Decision::Approve).await;
    let e = swapped_error(&server, &old).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().expect("a new request");
    assert_ne!(new, old);
    let message = e["message"].as_str().unwrap();
    for part in [old.as_str(), new, "is spent", "nothing ran"] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    let pending = server.approvals().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id(), new);
    // The app can say why it asks again, though that approval is spent.
    assert!(server.approvals().approved_elsewhere(&pending[0]));
}

/// The session holds the approved file here, but the path the user approved now names another.
#[tokio::test]
async fn a_file_replaced_after_the_run_opened_it_is_caught_by_the_last_check() {
    let server = swapped_at(ApprovedStep::Opened).await;
    let old = server.decided("lite", DELETE, Decision::Approve).await;
    let e = swapped_error(&server, &old).await;
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["request_id"], old, "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("or what it points at"),
        "{e}"
    );
}

#[cfg(feature = "duckdb")]
mod duck {
    use super::*;

    const DUCK: &str =
        "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n";

    async fn duck_server() -> TestServer {
        let server = TestServer::start(DUCK).await;
        std::fs::create_dir(server.root().join("data")).unwrap();
        dbento_testkit::duckdb_file(&data(&server, "app.duckdb"), SETUP);
        server
    }

    #[tokio::test]
    async fn a_duckdb_file_renamed_over_asks_again() {
        let server = duck_server().await;
        let (app, kept, new) = (
            data(&server, "app.duckdb"),
            data(&server, "kept.duckdb"),
            data(&server, "new.duckdb"),
        );
        let old = server.decided("duck", DELETE, Decision::Approve).await;
        std::fs::hard_link(&app, &kept).unwrap();
        std::fs::copy(&app, &new).unwrap();
        std::fs::rename(&new, &app).unwrap();
        asks_again(&server, "duck", &old, &[&app, &kept]).await;
    }

    #[tokio::test]
    async fn a_duckdb_file_removed_and_copied_back_asks_again() {
        let server = duck_server().await;
        let (app, backup) = (data(&server, "app.duckdb"), data(&server, "backup.duckdb"));
        std::fs::copy(&app, &backup).unwrap();
        let old = server.decided("duck", DELETE, Decision::Approve).await;
        std::fs::remove_file(&app).unwrap();
        std::fs::copy(&backup, &app).unwrap();
        asks_again(&server, "duck", &old, &[&app, &backup]).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlink_pointed_at_another_duckdb_file_asks_again() {
        let server = duck_server().await;
        let (app, a, b) = (
            data(&server, "app.duckdb"),
            data(&server, "a.duckdb"),
            data(&server, "b.duckdb"),
        );
        std::fs::rename(&app, &a).unwrap();
        std::fs::copy(&a, &b).unwrap();
        std::os::unix::fs::symlink(&a, &app).unwrap();
        let old = server.decided("duck", DELETE, Decision::Approve).await;
        std::fs::remove_file(&app).unwrap();
        std::os::unix::fs::symlink(&b, &app).unwrap();
        asks_again(&server, "duck", &old, &[&a, &b]).await;
    }

    /// SQLite itself refuses to write to a file that was moved; DuckDB does not, so here only the
    /// last check stands between the approval and the write.
    #[tokio::test]
    async fn a_duckdb_file_replaced_after_the_run_opened_it_is_caught_by_the_last_check() {
        let root = Arc::new(OnceLock::<PathBuf>::new());
        let at = Arc::clone(&root);
        let server = TestServer::start_with(DUCK, move |o| {
            o.approved_step(move |now| {
                if now == ApprovedStep::Opened {
                    let data = at.get().expect("the root is set").join("data");
                    std::fs::rename(data.join("new.duckdb"), data.join("app.duckdb")).unwrap();
                }
            })
        })
        .await;
        root.set(server.root().to_path_buf()).unwrap();
        std::fs::create_dir(server.root().join("data")).unwrap();
        let (app, kept, new) = (
            data(&server, "app.duckdb"),
            data(&server, "kept.duckdb"),
            data(&server, "new.duckdb"),
        );
        dbento_testkit::duckdb_file(&app, SETUP);
        std::fs::hard_link(&app, &kept).unwrap();
        std::fs::copy(&app, &new).unwrap();
        let old = server.decided("duck", DELETE, Decision::Approve).await;
        let approved = std::fs::read(&app).unwrap();
        let e = server.err("execute", call("duck")).await;
        assert_eq!(e["code"], "not_run", "{e}");
        assert_eq!(e["request_id"], old, "{e}");
        assert!(!new.exists(), "the swap never ran");
        for file in [&app, &kept] {
            assert_eq!(std::fs::read(file).unwrap(), approved, "{file:?}");
        }
        assert_eq!(server.approvals().grant_state(&old), GrantState::NotRun);
    }
}
