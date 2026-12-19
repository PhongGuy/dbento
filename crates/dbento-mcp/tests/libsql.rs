//! libSQL through the MCP tools against a test sqld: the listing's level, rows and refusals on
//! a writing token, and a read-only token that is enforced and still introspects and explains.
#![cfg(feature = "libsql")]
use crate::common::TestServer;
use dbento_testkit::libsql_server;
use serde_json::{Value, json};

fn lq(sql: &str) -> Value {
    json!({"connection": "lq", "sql": sql})
}

#[tokio::test]
async fn the_listing_says_the_level_follows_the_token() {
    let server = libsql_server().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let list = mcp.ok("list_connections", json!({})).await;
    let c = &list["connections"][0];
    assert_eq!(
        (&c["engine"], &c["language"], &c["read_only_enforcement"]),
        (&json!("libsql"), &json!("SQL"), &json!("unknown"))
    );
    let text = c["session"].as_str().unwrap();
    assert!(
        text.contains("turso db tokens create --read-only"),
        "{text}"
    );
}

#[tokio::test]
async fn a_writing_token_queries_best_effort_and_its_write_is_refused() {
    let server = libsql_server().await;
    server
        .run(&[
            "CREATE TABLE mcp_rw(id INTEGER PRIMARY KEY, note TEXT)",
            "INSERT INTO mcp_rw VALUES (1, 'a')",
        ])
        .await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let r = mcp.ok("query", lq("SELECT id, note FROM mcp_rw")).await;
    assert_eq!(r["rows"], json!([["1", "a"]]), "{r}");
    assert_eq!(r["read_only_enforcement"], "best_effort");
    let e = mcp
        .err("query", lq("INSERT INTO mcp_rw VALUES (2, 'b')"))
        .await;
    assert_eq!(e["code"], "read_only", "{e}");
    let e = mcp.err("query", lq("PRAGMA user_version = 1")).await;
    assert_eq!(e["code"], "read_only", "{e}");
    let r = mcp.ok("query", lq("SELECT count(*) FROM mcp_rw")).await;
    assert_eq!(r["rows"], json!([["1"]]), "nothing was written: {r}");
}

#[tokio::test]
async fn a_read_only_token_is_enforced_by_the_database_and_still_introspects() {
    let server = libsql_server().await;
    server
        .run(&["CREATE TABLE mcp_ro(id INTEGER PRIMARY KEY, note TEXT)"])
        .await;
    let mcp = TestServer::libsql(&server, json!({"a": "ro"}), "").await;
    let r = mcp.ok("query", lq("SELECT count(*) FROM mcp_ro")).await;
    assert_eq!(r["read_only_enforcement"], "database", "{r}");
    let schemas = mcp.ok("list_schemas", json!({"connection": "lq"})).await;
    assert!(
        schemas["schemas"]
            .as_array()
            .unwrap()
            .contains(&json!({"name": "main"})),
        "{schemas}"
    );
    let tables = mcp
        .ok("list_tables", json!({"connection": "lq", "schema": "main"}))
        .await;
    assert!(
        tables["tables"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "mcp_ro"),
        "{tables}"
    );
    let cols = mcp
        .ok(
            "describe_table",
            json!({"connection": "lq", "schema": "main", "table": "mcp_ro"}),
        )
        .await;
    assert_eq!(cols["columns"][0]["name"], "id", "{cols}");
    assert_eq!(cols["columns"][0]["nullable"], false, "{cols}");
    let plan = mcp.ok("explain", lq("SELECT * FROM mcp_ro")).await;
    let text: String = plan["rows"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap().iter())
        .filter_map(Value::as_str)
        .collect();
    assert!(text.contains("SCAN"), "{plan}");
}
