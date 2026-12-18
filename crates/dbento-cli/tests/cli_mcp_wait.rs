//! `dbento mcp --approval-wait`: its bounds, and what a server killed mid-wait leaves behind.
use std::io::Write;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::common::{dbento, sqlite_ws};
use dbento_core::{APPROVAL_WAIT_GRACE, ApprovalRequest, ApprovalStore, Decision, Verdict};
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

const HANDSHAKE: &str = concat!(
    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    "\n",
    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    "\n"
);

/// Kills the child when dropped, so a failed assertion never leaves `dbento mcp` running.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `dbento mcp <extra>` in `ws`; stdout stays open and unread so the server never hits EPIPE.
fn spawn_mcp(ws: &Path, state: &Path, extra: &[&str]) -> (KillOnDrop, ChildStdin, ChildStdout) {
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_dbento"))
        .arg("mcp")
        .args(extra)
        .current_dir(ws)
        .env("DBENTO_STATE_DIR", state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawns");
    let stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    (KillOnDrop(child), stdin, stdout)
}

/// The handshake and one `execute` of `sql` on `lite`, without reading the answer.
fn start_execute(stdin: &mut ChildStdin, sql: &str) {
    let call = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"execute","arguments":{"connection":"lite","sql":sql}}});
    writeln!(stdin, "{HANDSHAKE}{call}").expect("writes");
    stdin.flush().expect("flushes");
}

/// The first request filed under `state`, within 30 s.
fn filed(state: &Path) -> ApprovalRequest {
    let store = ApprovalStore::open(&state.join("approvals")).expect("approvals folder");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(r) = store.pending().into_iter().next() {
            return r;
        }
        assert!(Instant::now() < deadline, "no request filed within 30 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn kill(child: &mut KillOnDrop) {
    child.0.kill().expect("kills its own child");
    child.0.wait().expect("reaped");
}

#[tokio::test]
async fn an_approval_given_after_the_server_died_runs_once_on_the_next_call() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let (mut child, mut stdin, _stdout) =
        spawn_mcp(ws.path(), state.path(), &["--approval-wait", "30"]);
    start_execute(&mut stdin, "INSERT INTO t VALUES (1)");
    let request = filed(state.path());
    assert!(request.waits(), "the call was waiting");
    kill(&mut child);
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    store
        .decide(request.id(), Decision::Approve)
        .expect("the request is still open");
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_dbento"));
    cmd.args(["mcp", "--approval-wait", "0"])
        .current_dir(ws.path())
        .env("DBENTO_STATE_DIR", state.path())
        .kill_on_drop(true);
    let exchange = async {
        let client =
            ().serve(TokioChildProcess::new(cmd).expect("spawns"))
                .await
                .expect("handshake");
        let mut out = Vec::new();
        for _ in 0..2 {
            let Value::Object(args) =
                json!({"connection": "lite", "sql": "INSERT INTO t VALUES (1)"})
            else {
                unreachable!()
            };
            let params = CallToolRequestParams::new("execute".to_owned()).with_arguments(args);
            let r = client.call_tool(params).await.expect("tools/call");
            let text = r.content[0].as_text().expect("text").text.clone();
            out.push(dbento_testkit::unfence(&text).1);
        }
        client.cancel().await.expect("closes");
        out
    };
    let out = tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .expect("within 30 s");
    assert_eq!(out[0]["rows_affected"], 1, "{}", out[0]);
    assert_eq!(
        out[1]["error"]["code"], "approval_required",
        "the grant ran once: {}",
        out[1]
    );
}

#[test]
fn a_call_killed_mid_wait_is_withdrawn_once_its_marker_passes() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let (mut child, mut stdin, _stdout) =
        spawn_mcp(ws.path(), state.path(), &["--approval-wait", "1"]);
    start_execute(&mut stdin, "INSERT INTO t VALUES (2)");
    let request = filed(state.path());
    kill(&mut child);
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    let later =
        SystemTime::now() + Duration::from_secs(1) + APPROVAL_WAIT_GRACE + Duration::from_secs(1);
    let left = store.pending_at(later);
    assert!(left.iter().all(|r| r.id() != request.id()), "{left:?}");
    assert_eq!(store.verdict(&request), Verdict::Withdrawn);
    let markers = std::fs::read_dir(state.path().join("approvals/waiting"))
        .unwrap()
        .count();
    assert_eq!(markers, 0, "the dead call's marker is pruned");
}

#[test]
fn approval_wait_takes_0_to_600_seconds() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    for secs in ["0", "600"] {
        dbento()
            .args(["mcp", "--approval-wait", secs])
            .current_dir(ws.path())
            .env("DBENTO_STATE_DIR", state.path())
            .write_stdin(HANDSHAKE)
            .timeout(Duration::from_secs(30))
            .assert()
            .code(0);
    }
    let out = dbento()
        .args(["mcp", "--approval-wait", "601"])
        .current_dir(ws.path())
        .env("DBENTO_STATE_DIR", state.path())
        .timeout(Duration::from_secs(30))
        .output()
        .unwrap();
    // A value clap refuses is a usage error, which this CLI exits with 3.
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("601") && stderr.contains("--approval-wait"),
        "{stderr}"
    );
}
