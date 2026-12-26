//! An ordinary save between the approval and the run asks nobody again.
use crate::common::TestServer;
use dbento_core::Decision;
use serde_json::json;

const SETUP: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);";
const DELETE: &str = "DELETE FROM t WHERE a = 1";

#[tokio::test]
async fn an_ordinary_sqlite_save_keeps_the_approval() {
    for save in [
        "INSERT INTO t VALUES (3)",
        "VACUUM",
        "PRAGMA journal_mode = WAL; INSERT INTO t VALUES (3); PRAGMA wal_checkpoint(TRUNCATE)",
    ] {
        let server = TestServer::sqlite(SETUP, "").await;
        server.decided("lite", DELETE, Decision::Approve).await;
        rusqlite::Connection::open(server.root().join("data/app.db"))
            .unwrap()
            .execute_batch(save)
            .unwrap();
        let out = server
            .ok("execute", json!({"connection": "lite", "sql": DELETE}))
            .await;
        assert_eq!(out["rows_affected"], 1, "{save}: {out}");
    }
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn an_ordinary_duckdb_save_keeps_the_approval() {
    let server = TestServer::start(
        "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n",
    )
    .await;
    std::fs::create_dir(server.root().join("data")).unwrap();
    let app = server.root().join("data/app.duckdb");
    dbento_testkit::duckdb_file(&app, SETUP);
    server.decided("duck", DELETE, Decision::Approve).await;
    dbento_testkit::duckdb_file(&app, "INSERT INTO t VALUES (3); CHECKPOINT;");
    let out = server
        .ok("execute", json!({"connection": "duck", "sql": DELETE}))
        .await;
    assert_eq!(out["rows_affected"], 1, "{out}");
}
