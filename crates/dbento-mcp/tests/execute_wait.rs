//! `execute` waits for the user's answer: approved runs once, denied answers `denied`, no
//! answer closes the request as `no_response`, a cancel runs nothing.
use std::path::Path;
use std::time::{Duration, Instant};

use crate::common::TestServer;
use crate::common::{text, unfence};
use dbento_core::{ApprovalRequest, Claim, Decision, Verdict};
use rmcp::RoleClient;
use rmcp::model::{CallToolResult, ServerResult};
use rmcp::service::RequestHandle;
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

const APP: &str = "path = \"data/app.db\"";

/// A SQLite server whose `execute` waits up to `wait`, polling every 20 ms, progress every 100 ms.
async fn waiting(wait: Duration) -> TestServer {
    TestServer::sqlite_with(SETUP, "", move |o| {
        o.approval_wait(wait)
            .approval_poll(Duration::from_millis(20))
            .approval_progress(Duration::from_millis(100))
    })
    .await
}

/// Polls `check` every 10 ms for up to 10 s.
async fn until(what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !check() {
        assert!(Instant::now() < deadline, "{what} never happened");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The one pending request, once a waiting call has filed it.
async fn filed(server: &TestServer) -> ApprovalRequest {
    until("the request to be filed", || {
        server.approvals().pending().len() == 1
    })
    .await;
    server.approvals().pending().remove(0)
}

async fn finish(handle: RequestHandle<RoleClient>) -> CallToolResult {
    match handle.await_response().await.expect("a response") {
        ServerResult::CallToolResult(r) => r,
        _ => panic!("not a tool result"),
    }
}

fn error_of(r: &CallToolResult) -> Value {
    assert_eq!(r.is_error, Some(true), "succeeded: {}", text(r));
    unfence(&text(r)).1["error"].clone()
}

fn body_of(r: &CallToolResult) -> Value {
    assert_ne!(r.is_error, Some(true), "failed: {}", text(r));
    unfence(&text(r)).1
}

fn edit_toml(server: &TestServer, from: &str, to: &str) {
    let toml = server.root().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    assert!(text.contains(from), "{text}");
    std::fs::write(&toml, text.replace(from, to)).unwrap();
}

#[tokio::test]
async fn an_approval_mid_wait_runs_the_call_once_and_returns_its_result() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    assert!(request.waits(), "a waiting call flags its request");
    until("the marker", || markers(&server) == 1).await;
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let out = body_of(&finish(handle).await);
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 1);
    assert_eq!(markers(&server), 0, "the marker is gone");
}

#[tokio::test]
async fn a_denial_mid_wait_answers_denied_with_the_reason() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    server
        .approvals()
        .decide_with_reason(request.id(), Decision::Deny, Some("use staging"))
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["reason"], "use staging", "{e}");
    assert_eq!(e["request_id"], request.id(), "{e}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    assert_eq!(markers(&server), 0);
}

#[tokio::test]
async fn no_answer_closes_the_request_and_answers_no_response() {
    let server = waiting(Duration::from_millis(300)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "no_response", "{e}");
    assert_eq!(e["request_id"], request.id(), "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("so it closed. This is not a denial."),
        "{message}"
    );
    let store = server.approvals();
    assert!(store.pending().is_empty(), "the request closed");
    assert_eq!(store.verdict(&request), Verdict::Withdrawn);
    let denial = server
        .approvals_dir()
        .join("denied")
        .join(format!("{}.json", request.id()));
    assert!(!denial.exists(), "closing is not a denial");
    assert_eq!(markers(&server), 0);
    let handle = server.start_call("execute", call(DELETE)).await;
    let again = filed(&server).await;
    assert_eq!(again.id(), request.id());
    assert!(
        again.time() > request.time(),
        "an identical retry files a fresh request"
    );
    assert_eq!(error_of(&finish(handle).await)["code"], "no_response");
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test]
async fn a_target_changed_mid_wait_files_a_new_request_and_runs_nothing() {
    let server = waiting(Duration::from_secs(10)).await;
    rusqlite::Connection::open(server.root().join("data/other.db"))
        .unwrap()
        .execute_batch(SETUP)
        .unwrap();
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    edit_toml(&server, APP, "path = \"data/other.db\"");
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().unwrap().to_owned();
    assert_ne!(new, request.id());
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    let pending = server.approvals().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id(), new);
    assert!(!pending[0].waits(), "the new request is not waited on");
    let old = server
        .approvals_dir()
        .join("grants")
        .join(format!("{}.json", request.id()));
    assert!(old.exists(), "the old grant was not claimed");
}

#[tokio::test]
async fn a_connection_made_read_only_mid_wait_runs_nothing() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    edit_toml(&server, APP, &format!("{APP}\nread_only = true"));
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "read_only_connection", "{e}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    assert_eq!(markers(&server), 0);
}

#[tokio::test]
async fn two_identical_waiting_calls_and_one_approval_write_once() {
    let server = waiting(Duration::from_secs(10)).await;
    let insert = "INSERT INTO t VALUES (9)";
    let first = server.start_call("execute", call(insert)).await;
    let request = filed(&server).await;
    let second = server.start_call("execute", call(insert)).await;
    until("both markers", || markers(&server) == 2).await;
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let (a, b) = tokio::join!(finish(first), finish(second));
    let ran = [&a, &b].iter().filter(|r| r.is_error != Some(true)).count();
    assert_eq!(ran, 1, "a: {} b: {}", text(&a), text(&b));
    let other = if a.is_error == Some(true) { &a } else { &b };
    assert_eq!(error_of(other)["code"], "no_response");
    assert_eq!(server.count("SELECT count(*) FROM t WHERE a = 9"), 1);
    assert_eq!(server.approvals().claim(request.id()).unwrap(), Claim::None);
}

#[tokio::test]
async fn a_denial_on_a_changed_target_says_denied_and_files_nothing() {
    let server = waiting(Duration::from_secs(10)).await;
    rusqlite::Connection::open(server.root().join("data/other.db"))
        .unwrap()
        .execute_batch(SETUP)
        .unwrap();
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    edit_toml(&server, APP, "path = \"data/other.db\"");
    server
        .approvals()
        .decide(request.id(), Decision::Deny)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "connection_changed", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(!message.contains("approved"), "{message}");
    assert!(message.contains("denied"), "{message}");
    assert!(
        server.approvals().pending().is_empty(),
        "no new request was filed"
    );
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    assert_eq!(markers(&server), 0);
}

#[tokio::test]
async fn a_cancel_mid_wait_closes_the_request_and_runs_nothing() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    until("the marker", || markers(&server) == 1).await;
    handle.cancel(None).await.expect("cancel sent");
    until("the request to close", || {
        server.approvals().verdict(&request) == Verdict::Withdrawn
    })
    .await;
    assert_eq!(markers(&server), 0);
    assert!(server.approvals().pending().is_empty());
    assert_eq!(server.approvals().claim(request.id()).unwrap(), Claim::None);
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test]
async fn one_of_two_waiters_cancelling_leaves_the_request_to_the_other() {
    let server = waiting(Duration::from_millis(800)).await;
    let first = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let second = server.start_call("execute", call(DELETE)).await;
    until("both markers", || markers(&server) == 2).await;
    first.cancel(None).await.expect("cancel sent");
    until("the first marker to go", || markers(&server) == 1).await;
    assert_eq!(
        server.approvals().pending().len(),
        1,
        "the other call still waits on it"
    );
    assert_eq!(error_of(&finish(second).await)["code"], "no_response");
    assert!(server.approvals().pending().is_empty());
    assert_eq!(server.approvals().verdict(&request), Verdict::Withdrawn);
}

#[tokio::test]
async fn a_deadline_while_another_call_waits_says_so_and_leaves_it_open() {
    let server = waiting(Duration::from_millis(600)).await;
    let first = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let second = server.start_call("execute", call(DELETE)).await;
    until("both markers", || markers(&server) == 2).await;
    let e = error_of(&finish(first).await);
    assert_eq!(e["code"], "no_response", "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("another call is still waiting on it"),
        "{e}"
    );
    assert_eq!(error_of(&finish(second).await)["code"], "no_response");
    assert!(server.approvals().pending().is_empty());
    assert_eq!(server.approvals().verdict(&request), Verdict::Withdrawn);
}

#[tokio::test]
async fn a_second_no_response_asks_the_ai_to_stop_and_an_answer_resets_the_count() {
    let server = waiting(Duration::from_millis(200)).await;
    let insert = "INSERT INTO t VALUES (9)";
    let handle = server.start_call("execute", call(insert)).await;
    let request = filed(&server).await;
    let first = error_of(&finish(handle).await);
    assert!(
        first["message"].as_str().unwrap().contains("so it closed"),
        "{first}"
    );
    let again = server.err("execute", call(insert)).await;
    assert_eq!(again["code"], "no_response", "{again}");
    assert!(
        again["message"]
            .as_str()
            .unwrap()
            .starts_with("The user did not answer again. Do not retry on your own"),
        "{again}"
    );
    let store = server.approvals();
    store
        .request(&request.clone().with_time(std::time::SystemTime::now()))
        .unwrap();
    store.decide(request.id(), Decision::Approve).unwrap();
    assert_eq!(server.ok("execute", call(insert)).await["rows_affected"], 1);
    let after = server.err("execute", call(insert)).await;
    assert!(
        after["message"].as_str().unwrap().contains("so it closed"),
        "the answer reset the count: {after}"
    );
}
