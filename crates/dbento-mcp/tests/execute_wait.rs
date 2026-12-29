//! `execute` waits for the user's answer: approved runs once, denied answers `denied`, no
//! answer closes the request as `no_response`, a cancel runs nothing.
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::common::TestServer;
use crate::common::{text, unfence};
use dbento_core::{
    ApprovalRequest, ApprovalStore, Claim, Decision, GrantState, MemoryStore, RunOutcome, Verdict,
};
use dbento_mcp::{DbentoServer, McpOptions};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest,
    ProgressNotificationParam, ServerResult,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RequestHandle, RunningService};
use rmcp::{ClientHandler, RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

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
    // Walk every folder under src/ so a source in a submodule is checked too.
    let mut pending = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("src")];
    let mut files = 0;
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            files += 1;
            let text = std::fs::read_to_string(&path).unwrap();
            for call in [".decide(", "decide_with_reason", "decide_request"] {
                assert!(!text.contains(call), "{} calls {call}", path.display());
            }
            // Only the store's own calls may touch the grants folder.
            assert!(
                !text.contains("\"grants\""),
                "{} names the grants folder",
                path.display()
            );
        }
    }
    assert!(files > 0, "found no MCP sources");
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
pub(crate) async fn until(what: &str, mut check: impl FnMut() -> bool) {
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

/// The file keeps its identity, so the approval is claimed and only the run's connect fails.
#[cfg(unix)]
#[tokio::test]
async fn an_approval_that_cannot_connect_reads_not_run_and_says_it_is_spent() {
    use std::os::unix::fs::PermissionsExt;
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let app = server.root().join("data/app.db");
    std::fs::set_permissions(&app, PermissionsExt::from_mode(0o000)).unwrap();
    if std::fs::File::open(&app).is_ok() {
        panic!("this test cannot run as root, who may open any file");
    }
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["request_id"], request.id(), "{e}");
    let message = e["message"].as_str().unwrap_or_default();
    assert!(message.contains("is spent"), "{e}");
    assert!(
        message.contains("unable to open database file"),
        "the open error's own words stay: {e}"
    );
    assert_eq!(
        server.approvals().grant_state(request.id()),
        GrantState::NotRun
    );
}

/// There is no file to approve instead, so nothing is filed and the approval stays unspent.
#[tokio::test]
async fn a_file_gone_while_the_call_waits_leaves_the_approval_unspent() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let app = server.root().join("data/app.db");
    let away = server.root().join("data/away.db");
    std::fs::rename(&app, &away).unwrap();
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert_eq!(e["request_id"], Value::Null, "{e}");
    let message = e["message"].as_str().unwrap_or_default();
    assert!(message.contains("retry the identical call"), "{e}");
    assert!(server.approvals().pending().is_empty());
    assert_eq!(
        server.approvals().grant_state(request.id()),
        GrantState::Waiting
    );
    // The very file comes back, and so does its approval.
    std::fs::rename(&away, &app).unwrap();
    let out = body_of(&finish(server.start_call("execute", call(DELETE)).await).await);
    assert_eq!(out["rows_affected"], 1, "{out}");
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
    // Long enough that `filed` sees the request before the deadline closes it on a loaded runner.
    let server = waiting(Duration::from_secs(2)).await;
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
async fn a_connection_removed_mid_wait_runs_nothing_and_keeps_the_approval() {
    let server = waiting(Duration::from_secs(10)).await;
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let toml = server.root().join("dbento.toml");
    std::fs::write(&toml, "dbento = 1\n").unwrap();
    server
        .approvals()
        .decide(request.id(), Decision::Approve)
        .unwrap();
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "no_connection", "{e}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    assert_eq!(
        server.approvals().grant_state(request.id()),
        GrantState::Waiting
    );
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
    let e = error_of(other);
    assert_eq!(e["code"], "no_response", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.starts_with("This call ran nothing. Another identical call used the approval"),
        "{message}"
    );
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
    // Both calls wait far longer than the test runs, so only the cancel and the denial end them.
    let server = waiting(Duration::from_secs(10)).await;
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
    server
        .approvals()
        .decide_with_reason(request.id(), Decision::Deny, Some("not now"))
        .unwrap();
    let e = error_of(&finish(second).await);
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["reason"], "not now", "{e}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    assert_eq!(markers(&server), 0);
}

#[tokio::test]
async fn a_deadline_while_another_call_waits_says_so_and_leaves_it_open() {
    // The long waiter files first; the short call joins from a second server on the same
    // workspace, so its deadline is the only one that can pass during the test.
    let server = waiting(Duration::from_secs(10)).await;
    let other = beside(&server, Duration::from_millis(300)).await;
    let long = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    until("the long waiter's marker", || markers(&server) == 1).await;
    let short = start_on(&other, call(DELETE)).await;
    let e = error_of(&finish(short).await);
    assert_eq!(e["code"], "no_response", "{e}");
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("stays open; another identical call still waits and may run it"),
        "{e}"
    );
    let store = server.approvals();
    assert_eq!(store.pending().len(), 1, "the request stays open");
    assert_ne!(store.verdict(&request), Verdict::Withdrawn);
    assert_eq!(markers(&server), 1, "the long waiter's marker remains");
    // The request left open is still answerable: approving it runs the long call once.
    store.decide(request.id(), Decision::Approve).unwrap();
    let out = body_of(&finish(long).await);
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(server.count("SELECT count(*) FROM t"), 1);
    assert_eq!(markers(&server), 0);
}

/// A second server on `server`'s workspace and approvals folder, as a second MCP process on
/// one workspace would be, whose `execute` waits up to `wait`; returns its connected client.
async fn beside(server: &TestServer, wait: Duration) -> RunningService<RoleClient, ()> {
    let options = McpOptions::new(server.root())
        .history_file(server.history_file())
        .approvals_dir(server.approvals_dir())
        .env_targets(Arc::new(dbento_core::MemoryEnvTargets::new()))
        .approval_wait(wait)
        .approval_poll(Duration::from_millis(20))
        .approval_progress(Duration::from_millis(100));
    let second = DbentoServer::new(options, Arc::new(MemoryStore::new())).unwrap();
    let (server_io, client_io) = tokio::io::duplex(1 << 20);
    tokio::spawn(async move {
        if let Ok(running) = second.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    ().serve(client_io).await.expect("client connects")
}

/// Starts an `execute` call with `args` on `client` without waiting for its result.
async fn start_on(
    client: &RunningService<RoleClient, ()>,
    args: Value,
) -> RequestHandle<RoleClient> {
    let Value::Object(args) = args else {
        unreachable!()
    };
    let params = CallToolRequestParams::new("execute".to_owned()).with_arguments(args);
    client
        .send_request_with_option(
            ClientRequest::CallToolRequest(CallToolRequest::new(params)),
            PeerRequestOptions::no_options(),
        )
        .await
        .expect("request sent")
}

#[tokio::test]
async fn a_second_no_response_asks_the_ai_to_stop_and_an_answer_resets_the_count() {
    // Long enough that `filed` sees the request before the deadline closes it on a loaded runner.
    let server = waiting(Duration::from_secs(2)).await;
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

/// Records every progress notification the server sends.
#[derive(Clone, Default)]
pub(crate) struct Recorder(Arc<Mutex<Vec<ProgressNotificationParam>>>);

impl Recorder {
    #[cfg(feature = "libsql")]
    pub(crate) fn notes(&self) -> Vec<ProgressNotificationParam> {
        self.0.lock().unwrap().clone()
    }
}

impl ClientHandler for Recorder {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.0.lock().unwrap().push(params);
    }
}

/// A server on a fresh `lite` workspace waiting up to `wait`, polling every 20 ms with progress
/// every 50 ms, over a pipe that holds `room` bytes each way; returns the workspace, the state
/// folder and the client's end of the pipe.
async fn served(wait: Duration, room: usize) -> (TempDir, TempDir, DuplexStream) {
    let ws = TempDir::new().unwrap();
    std::fs::create_dir(ws.path().join("data")).unwrap();
    rusqlite::Connection::open(ws.path().join("data/app.db"))
        .unwrap()
        .execute_batch(SETUP)
        .unwrap();
    std::fs::write(
        ws.path().join("dbento.toml"),
        "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"data/app.db\"\n",
    )
    .unwrap();
    let state = TempDir::new().unwrap();
    let options = McpOptions::new(ws.path())
        .approvals_dir(state.path().join("approvals"))
        .env_targets(Arc::new(dbento_core::MemoryEnvTargets::new()))
        .approval_wait(wait)
        .approval_poll(Duration::from_millis(20))
        .approval_progress(Duration::from_millis(50));
    let client_io = piped_through(options, room);
    (ws, state, client_io)
}

/// Serves `options` over a pipe and gives the client's end of it.
#[cfg(feature = "libsql")]
pub(crate) fn piped(options: McpOptions) -> DuplexStream {
    piped_through(options, ROOMY)
}

/// More bytes than any test leaves unread.
const ROOMY: usize = 1 << 20;

fn piped_through(options: McpOptions, room: usize) -> DuplexStream {
    let server = DbentoServer::new(options, Arc::new(MemoryStore::new())).unwrap();
    let (server_io, client_io) = tokio::io::duplex(room);
    tokio::spawn(async move {
        if let Ok(running) = server.serve(server_io).await {
            let _ = running.waiting().await;
        }
    });
    client_io
}

pub(crate) async fn filed_in(store: &ApprovalStore) -> String {
    until("the request to be filed", || store.pending().len() == 1).await;
    store.pending()[0].id().to_owned()
}

#[tokio::test]
async fn progress_reports_the_wait_to_a_client_that_asked_and_stops_at_the_answer() {
    let (_ws, state, io) = served(Duration::from_secs(10), ROOMY).await;
    let recorder = Recorder::default();
    let client = recorder.clone().serve(io).await.expect("client connects");
    let peer = client.peer().clone();
    let Value::Object(args) = call("INSERT INTO t VALUES (9)") else {
        unreachable!()
    };
    let pending = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("execute".to_owned()).with_arguments(args))
            .await
    });
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    let id = filed_in(&store).await;
    until("three progress notes", || {
        recorder.0.lock().unwrap().len() >= 3
    })
    .await;
    store.decide(&id, Decision::Approve).unwrap();
    let result = pending.await.unwrap().expect("tools/call");
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let settled = recorder.0.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut notes = recorder.0.lock().unwrap().clone();
    assert_eq!(notes.len(), settled, "progress after the answer");
    // rmcp runs each notification handler in its own task, so arrival order is not send order.
    notes.sort_by(|a, b| a.progress.total_cmp(&b.progress));
    let message = format!("waiting for approval of request {id} in the Dbento app");
    for pair in notes.windows(2) {
        assert!(
            pair[1].progress > pair[0].progress,
            "{} then {}",
            pair[0].progress,
            pair[1].progress
        );
    }
    for n in &notes {
        assert_eq!(
            n.progress_token, notes[0].progress_token,
            "one call, one token"
        );
        // The insert can last long enough for a note of its own, which counts towards no end.
        if n.message.as_deref() == Some(running(&id).as_str()) {
            assert_eq!(n.total, None);
            continue;
        }
        assert_eq!(n.total, Some(10.0), "total is the wait in seconds");
        assert_eq!(n.message.as_deref(), Some(message.as_str()));
    }
    client.cancel().await.unwrap();
}

/// What a note says while the statement approved as request `id` runs.
pub(crate) fn running(id: &str) -> String {
    format!("running the statement approved as request {id}")
}

/// The write lock of the `lite` database in `ws`, which an insert waits for until it is dropped.
fn write_lock(ws: &TempDir) -> rusqlite::Connection {
    let locker = rusqlite::Connection::open(ws.path().join("data/app.db")).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    locker
}

/// Runs an approved insert that stays blocked until two notes told of it, on a server that waits
/// up to `wait` for the approval. Gives every note, by rising value, and the request's id.
async fn notes_of_a_slow_write(wait: Duration) -> (Vec<ProgressNotificationParam>, String) {
    let (ws, state, io) = served(wait, ROOMY).await;
    let recorder = Recorder::default();
    let client = recorder.clone().serve(io).await.expect("client connects");
    let start = || {
        let peer = client.peer().clone();
        let Value::Object(args) = call("INSERT INTO t VALUES (9)") else {
            unreachable!()
        };
        let params = CallToolRequestParams::new("execute".to_owned()).with_arguments(args);
        tokio::spawn(async move { peer.call_tool(params).await })
    };
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    let mut pending = start();
    let id = filed_in(&store).await;
    let noted = || recorder.0.lock().unwrap().clone();
    if wait.is_zero() {
        // This call has answered `approval_required`, and the next finds the approval there.
        let asked = tokio::time::timeout(Duration::from_secs(10), &mut pending).await;
        let asked = asked.expect("the call ends").unwrap().expect("tools/call");
        assert_eq!(
            error_of(&asked)["code"],
            "approval_required",
            "it asks first"
        );
    } else {
        until("a note of the wait", || !noted().is_empty()).await;
    }
    let locker = write_lock(&ws);
    store.decide(&id, Decision::Approve).unwrap();
    if wait.is_zero() {
        pending = start();
    }
    let about = running(&id);
    until("two notes of the run", || {
        let notes = noted();
        let of_run = |n: &&ProgressNotificationParam| n.message.as_deref() == Some(about.as_str());
        notes.iter().filter(of_run).count() >= 2
    })
    .await;
    drop(locker);
    let result = tokio::time::timeout(Duration::from_secs(10), pending)
        .await
        .expect("the call ends")
        .unwrap()
        .expect("tools/call");
    assert_eq!(body_of(&result)["rows_affected"], 1, "the insert ran");
    // rmcp runs each notification handler in its own task, so the last may land after the answer.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let settled = noted().len();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut notes = noted();
    assert_eq!(notes.len(), settled, "progress after the answer");
    notes.sort_by(|a, b| a.progress.total_cmp(&b.progress));
    client.cancel().await.unwrap();
    (notes, id)
}

/// Checks that `notes` rise, and that those of the run of request `id` come last with no total.
fn assert_rising_into_the_run(notes: &[ProgressNotificationParam], id: &str) {
    for pair in notes.windows(2) {
        assert!(pair[1].progress > pair[0].progress, "{notes:?}");
    }
    let about = running(id);
    let of_run = |n: &ProgressNotificationParam| n.message.as_deref() == Some(about.as_str());
    let first = notes.iter().position(of_run).expect("a note of the run");
    for n in &notes[first..] {
        assert!(of_run(n), "the wait is told of after the run: {notes:?}");
        assert_eq!(n.total, None, "nobody knows how long a run takes");
    }
}

#[tokio::test]
async fn progress_goes_on_while_the_approved_statement_runs() {
    let (notes, id) = notes_of_a_slow_write(Duration::from_secs(10)).await;
    assert_eq!(notes[0].total, Some(10.0), "the wait is told of first");
    assert_rising_into_the_run(&notes, &id);
}

#[tokio::test]
async fn progress_tells_of_a_run_whose_approval_was_already_there() {
    let (notes, id) = notes_of_a_slow_write(Duration::ZERO).await;
    assert_rising_into_the_run(&notes, &id);
}

/// A client that asked for progress and stopped reading once its `execute` of an insert was on
/// the way, over a pipe too small for even one note.
struct Deaf {
    ws: TempDir,
    store: ApprovalStore,
    request: ApprovalRequest,
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
    _state: TempDir,
}

impl Deaf {
    async fn start(wait: Duration) -> Deaf {
        let (ws, state, io) = served(wait, 64).await;
        let (read, write) = tokio::io::split(io);
        let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
        let mut lines = BufReader::new(read).lines();
        let mut write = write;
        let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
        tell(&mut write, &hello).await;
        let greeted = next_line(&mut lines).await;
        assert_eq!(greeted["id"], 1, "the handshake is answered: {greeted}");
        tell(
            &mut write,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await;
        let execute = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute","arguments":{"connection":"lite","sql":"INSERT INTO t VALUES (9)"},"_meta":{"progressToken":7}}});
        tell(&mut write, &execute).await;
        let mut request = None;
        until("the request to be filed", || {
            request = store.pending().pop();
            request.is_some()
        })
        .await;
        Deaf {
            ws,
            store,
            request: request.unwrap(),
            lines,
            write,
            _state: state,
        }
    }

    /// Reads on, to the answer of the `execute`, and gives it with the notes that came first.
    async fn listen(&mut self) -> (Value, Vec<Value>) {
        let mut notes = Vec::new();
        loop {
            let v = next_line(&mut self.lines).await;
            if v["method"] == "notifications/progress" {
                notes.push(v["params"].clone());
            } else if v["id"] == 2 {
                return (v["result"].clone(), notes);
            }
        }
    }

    fn rows(&self) -> i64 {
        rusqlite::Connection::open(self.ws.path().join("data/app.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM t WHERE a = 9", [], |r| r.get(0))
            .unwrap()
    }
}

async fn tell(write: &mut WriteHalf<DuplexStream>, message: &Value) {
    let line = format!("{message}\n");
    tokio::time::timeout(Duration::from_secs(10), write.write_all(line.as_bytes()))
        .await
        .expect("the server reads on")
        .unwrap();
}

async fn next_line(lines: &mut tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>) -> Value {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
        .await
        .expect("a line within 10 s")
        .unwrap()
        .expect("the pipe stays open");
    serde_json::from_str(&line).unwrap()
}

/// Long enough for several notes to come due, so the first is stuck in the pipe.
async fn let_a_note_get_stuck() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn a_client_that_reads_nothing_does_not_hold_up_the_deadline() {
    let mut deaf = Deaf::start(Duration::from_secs(2)).await;
    until("the request to close", || {
        deaf.store.verdict(&deaf.request) == Verdict::Withdrawn
    })
    .await;
    let (answer, notes) = deaf.listen().await;
    assert_eq!(notes.len(), 1, "one note was on its way: {notes:?}");
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert_eq!(unfence(text).1["error"]["code"], "no_response", "{text}");
    assert_eq!(deaf.rows(), 0);
}

#[tokio::test]
async fn a_client_that_reads_nothing_does_not_hold_up_its_cancel() {
    let mut deaf = Deaf::start(Duration::from_secs(60)).await;
    let_a_note_get_stuck().await;
    tell(
        &mut deaf.write,
        &json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
    )
    .await;
    until("the request to close", || {
        deaf.store.verdict(&deaf.request) == Verdict::Withdrawn
    })
    .await;
    assert_eq!(deaf.rows(), 0);
}

#[tokio::test]
async fn a_client_that_reads_nothing_does_not_hold_up_an_approved_run() {
    let mut deaf = Deaf::start(Duration::from_secs(60)).await;
    let_a_note_get_stuck().await;
    let id = deaf.request.id().to_owned();
    let locker = write_lock(&deaf.ws);
    deaf.store.decide(&id, Decision::Approve).unwrap();
    until("the claim", || {
        deaf.store.grant_state(&id) == GrantState::Started
    })
    .await;
    // Notes of the run come due as well, and must not join the one that is stuck.
    let_a_note_get_stuck().await;
    drop(locker);
    until("the record", || {
        deaf.store.grant_state(&id) == GrantState::Ran
    })
    .await;
    assert_eq!(deaf.rows(), 1);
    let (answer, notes) = deaf.listen().await;
    assert_ne!(answer["isError"], true, "{answer}");
    assert_eq!(notes.len(), 1, "one note was on its way: {notes:?}");
}

#[tokio::test]
async fn no_progress_is_sent_without_a_token() {
    let (_ws, state, io) = served(Duration::from_secs(10), ROOMY).await;
    let (read, mut write) = tokio::io::split(io);
    let mut lines = BufReader::new(read).lines();
    let messages = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute","arguments":{"connection":"lite","sql":"INSERT INTO t VALUES (9)"}}}),
    ];
    for m in &messages {
        write.write_all(format!("{m}\n").as_bytes()).await.unwrap();
    }
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    let id = filed_in(&store).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    store.decide(&id, Decision::Approve).unwrap();
    let mut progress = 0;
    loop {
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
            .await
            .expect("a line within 10 s")
            .unwrap()
            .expect("the pipe stays open");
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["method"] == "notifications/progress" {
            progress += 1;
        }
        if v["id"] == 2 {
            assert_ne!(v["result"]["isError"], true, "{v}");
            break;
        }
    }
    assert_eq!(progress, 0, "progress without a token");
}

#[tokio::test]
async fn the_tool_and_the_instructions_say_execute_waits() {
    let server = TestServer::sqlite(SETUP, "").await;
    let tools = server.tools().await;
    let about = tools
        .iter()
        .find(|t| t.name == "execute")
        .and_then(|t| t.description.as_deref())
        .expect("execute's description")
        .to_owned();
    let says = server.instructions().expect("instructions");
    for text in [&about, &says] {
        for word in [
            "--approval-wait",
            "`no_response`",
            "not a denial",
            "`approval_required`",
            "`denied`",
            "`connection_changed`",
            "runs nothing",
            "another identical call",
            "without a `request_id`",
        ] {
            assert!(text.contains(word), "{word}: {text}");
        }
    }
    assert!(
        about.contains(
            "A cancelled call gets no answer, and its write may have taken effect: check the \
             data before asking to run it again."
        ),
        "{about}"
    );
    assert!(about.contains("`not_a_write`"), "{about}");
}

/// A server that looks for an answer only every 500 ms, so a test can answer a request and use
/// that answer, as an identical call would, before the waiting call looks.
async fn slow_to_look(wait: Duration) -> TestServer {
    TestServer::sqlite_with(SETUP, "", move |o| {
        o.approval_wait(wait)
            .approval_poll(Duration::from_millis(500))
    })
    .await
}

/// Answers the waiting call's request with `decision`, uses the answer as an identical call that
/// recorded `outcome`, and gives the waiting call's error and the request.
async fn used_by_a_twin(
    server: &TestServer,
    decision: Decision,
    outcome: Option<RunOutcome>,
) -> (Value, String) {
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(server).await;
    let store = server.approvals();
    store.decide(request.id(), decision).unwrap();
    let (claim, _, ticket) = store.claim_run(request.id()).unwrap();
    assert_ne!(claim, Claim::None, "the test used the answer");
    if let Some(outcome) = outcome {
        store.record_run(&ticket.unwrap(), outcome).unwrap();
    }
    let e = error_of(&finish(handle).await);
    assert_eq!(e["request_id"], request.id(), "{e}");
    (e, request.id().to_owned())
}

#[tokio::test]
async fn a_waiter_is_told_what_an_identical_call_did_with_the_approval() {
    let case = async |outcome, says: &str| {
        let server = slow_to_look(Duration::from_secs(20)).await;
        let (e, id) = used_by_a_twin(&server, Decision::Approve, outcome).await;
        assert_eq!(e["code"], "no_response", "{e}");
        let used = format!(
            "This call ran nothing. Another identical call used the approval of request {id}{says}"
        );
        assert_eq!(e["message"], used.as_str());
    };
    tokio::join!(
        case(
            Some(RunOutcome::Ran),
            " and ran the statement. Do not retry: that asks to run it again."
        ),
        case(Some(RunOutcome::Failed), " and its statement failed."),
        case(
            Some(RunOutcome::NotRun),
            " but stopped before sending the statement."
        ),
        case(
            None,
            "; whether its statement ran is not known. Check the data before retrying."
        ),
    );
}

#[tokio::test]
async fn a_waiter_whose_twin_was_told_of_the_denial_answers_denied() {
    let server = slow_to_look(Duration::from_secs(20)).await;
    let (e, _) = used_by_a_twin(&server, Decision::Deny, None).await;
    assert_eq!(e["code"], "denied", "{e}");
}

#[tokio::test]
async fn a_used_approval_does_not_count_as_no_answer() {
    let server = slow_to_look(Duration::from_secs(5)).await;
    used_by_a_twin(&server, Decision::Approve, Some(RunOutcome::Ran)).await;
    let e = server.err("execute", call(DELETE)).await;
    assert_eq!(e["code"], "no_response", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("so it closed"),
        "the first miss: {message}"
    );
}

/// What a `denied` answer about request `id` says, with the reason `use staging`.
fn denied_text(id: &str, maybe_ran: bool) -> String {
    let plain = format!("the user denied request {id}: use staging; do not retry it unchanged");
    if maybe_ran {
        format!(
            "{plain}. This call ran nothing, but an identical call was approved before that \
             denial and may have run the statement: check the data."
        )
    } else {
        plain
    }
}

/// Uses an approval of the waiting `request` as an identical call would, then files the call again
/// and denies it. With `told`, that identical call takes the denial too.
fn used_then_denied(server: &TestServer, request: &ApprovalRequest, told: bool) {
    let store = server.approvals();
    let id = request.id();
    store.decide(id, Decision::Approve).unwrap();
    let (claim, _, ticket) = store.claim_run(id).unwrap();
    assert_eq!(claim, Claim::Granted, "the test used the approval");
    store.record_run(&ticket.unwrap(), RunOutcome::Ran).unwrap();
    let again = request.clone().with_time(std::time::SystemTime::now());
    store.request(&again).unwrap();
    store
        .decide_with_reason(id, Decision::Deny, Some("use staging"))
        .unwrap();
    if told {
        let claim = store.claim(id).unwrap();
        assert_eq!(claim, Claim::Denied, "the test took the denial");
    }
}

/// The denial is final for the waiting call, and it must not read as if nothing had run.
#[tokio::test]
async fn a_waiter_denied_after_a_twin_used_an_approval_hears_that_it_may_have_run() {
    let case = async |told: bool| {
        let server = slow_to_look(Duration::from_secs(20)).await;
        let handle = server.start_call("execute", call(DELETE)).await;
        let request = filed(&server).await;
        used_then_denied(&server, &request, told);
        let e = error_of(&finish(handle).await);
        assert_eq!(e["code"], "denied", "told {told}: {e}");
        assert_eq!(e["reason"], "use staging", "told {told}: {e}");
        assert_eq!(e["request_id"], request.id(), "told {told}: {e}");
        assert_eq!(e["message"], denied_text(request.id(), true), "told {told}");
        assert_eq!(server.count("SELECT count(*) FROM t"), 2);
    };
    tokio::join!(case(true), case(false));
}

/// The run before this call was no answer to it, so its denial leaves no doubt.
#[tokio::test]
async fn a_call_made_after_a_finished_run_hears_a_plain_denial() {
    let server = waiting(Duration::from_secs(10)).await;
    let first = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    let store = server.approvals();
    store.decide(request.id(), Decision::Approve).unwrap();
    body_of(&finish(first).await);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let second = server.start_call("execute", call(DELETE)).await;
    let again = filed(&server).await;
    assert_eq!(again.id(), request.id());
    store
        .decide_with_reason(again.id(), Decision::Deny, Some("use staging"))
        .unwrap();
    let e = error_of(&finish(second).await);
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["message"], denied_text(request.id(), false), "{e}");
}

/// A retry is newer than any answer, so it is told whenever an approval is on record.
#[tokio::test]
async fn a_retry_that_never_waits_hears_that_the_denied_call_may_have_run() {
    let server = TestServer::sqlite(SETUP, "").await;
    server.decided("lite", DELETE, Decision::Approve).await;
    server.ok("execute", call(DELETE)).await;
    let e = server.err("execute", call(DELETE)).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let id = e["request_id"].as_str().unwrap();
    server
        .approvals()
        .decide_with_reason(id, Decision::Deny, Some("use staging"))
        .unwrap();
    let e = server.err("execute", call(DELETE)).await;
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["reason"], "use staging", "{e}");
    assert_eq!(e["message"], denied_text(id, true), "{e}");
}

#[tokio::test]
async fn a_denial_on_a_changed_target_tells_its_reason_and_the_approval_before_it() {
    let server = slow_to_look(Duration::from_secs(20)).await;
    rusqlite::Connection::open(server.root().join("data/other.db"))
        .unwrap()
        .execute_batch(SETUP)
        .unwrap();
    let handle = server.start_call("execute", call(DELETE)).await;
    let request = filed(&server).await;
    edit_toml(&server, APP, "path = \"data/other.db\"");
    used_then_denied(&server, &request, false);
    let e = error_of(&finish(handle).await);
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert_eq!(e["reason"], "use staging", "{e}");
    assert_eq!(e["request_id"], request.id(), "{e}");
    let message = e["message"].as_str().unwrap();
    let start = format!(
        "the user denied request {} for connection \"lite\": use staging, and the connection has \
         since changed (it now points at ",
        request.id()
    );
    assert!(message.starts_with(&start), "{message}");
    let end = "; this call ran nothing. Do not retry it unchanged. An identical call was approved \
               before that denial and may have run the statement: check the data.";
    assert!(message.ends_with(end), "{message}");
    assert!(server.approvals().pending().is_empty(), "filed: {e}");
}
