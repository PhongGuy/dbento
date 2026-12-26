//! An approval is bound to the database file it was given for, not only to its path.
use std::path::{Path, PathBuf};

use crate::common::TestServer;
use dbento_core::Decision;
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
}
