//! `execute` waits for the user's answer: approved runs once, denied answers `denied`, no
//! answer closes the request as `no_response`, a cancel runs nothing.
use std::path::Path;

use crate::common::TestServer;
use serde_json::{Value, json};

const SETUP: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);";
const DELETE: &str = "DELETE FROM t WHERE a = 1";

fn call(sql: &str) -> Value {
    json!({"connection": "lite", "sql": sql})
}

fn markers(server: &TestServer) -> usize {
    std::fs::read_dir(server.approvals_dir().join("waiting")).map_or(0, |d| d.flatten().count())
}

#[test]
fn the_mcp_sources_never_answer_a_request() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for entry in std::fs::read_dir(&src).unwrap().flatten() {
        let text = std::fs::read_to_string(entry.path()).unwrap();
        for call in [".decide(", "decide_with_reason", "decide_request"] {
            assert!(
                !text.contains(call),
                "{} calls {call}",
                entry.path().display()
            );
        }
    }
}

#[tokio::test]
async fn no_tool_takes_an_approval_wait() {
    let server = TestServer::sqlite(SETUP, "").await;
    for tool in server.tools().await {
        let props = tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object);
        for name in props.into_iter().flat_map(|p| p.keys()) {
            assert!(
                !name.to_lowercase().contains("wait"),
                "{} takes {name}",
                tool.name
            );
        }
    }
}

#[tokio::test]
async fn wait_zero_answers_at_once_and_leaves_no_marker_or_flag() {
    let server = TestServer::sqlite(SETUP, "").await;
    let e = server.err("execute", call(DELETE)).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let id = e["request_id"].as_str().unwrap();
    let path = server
        .approvals_dir()
        .join("inbox")
        .join(format!("{id}.json"));
    let raw: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(raw.get("waits").is_none(), "{raw}");
    assert_eq!(markers(&server), 0);
}
