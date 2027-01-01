//! `dbento mcp`: the real binary over stdio, driven by an rmcp client as an AI host would.
use std::path::Path;
use std::time::Duration;

use crate::common::{LITE_TOML, dbento, sqlite_ws};
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::transport::TokioChildProcess;
use serde_json::{Value, json};

/// Spawn `dbento <args>` in `cwd` with `DBENTO_STATE_DIR=state`, make each call in order and
/// return the results. Bounded to 30 s; the child is killed when dropped.
async fn calls(
    cwd: &Path,
    state: &Path,
    args: &[&str],
    calls: &[(&str, Value)],
) -> Vec<CallToolResult> {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_dbento"));
    cmd.args(args)
        .current_dir(cwd)
        .env("DBENTO_STATE_DIR", state)
        .kill_on_drop(true);
    let exchange = async {
        let client =
            ().serve(TokioChildProcess::new(cmd).expect("spawns"))
                .await
                .expect("handshake");
        let mut out = Vec::new();
        for (tool, args) in calls {
            let Value::Object(args) = args.clone() else {
                panic!("tool arguments must be a JSON object")
            };
            let params = CallToolRequestParams::new(tool.to_string()).with_arguments(args);
            out.push(client.call_tool(params).await.expect("tools/call"));
        }
        client.cancel().await.expect("closes");
        out
    };
    tokio::time::timeout(Duration::from_secs(30), exchange)
        .await
        .expect("the stdio exchange finishes within 30 s")
}

/// The JSON inside a result's single fenced text block.
fn body(r: &CallToolResult) -> Value {
    let [block] = r.content.as_slice() else {
        panic!("one content block: {r:?}")
    };
    let text = block.as_text().expect("a text block");
    dbento_testkit::unfence(&text.text).1
}

#[tokio::test]
async fn serves_a_query_over_stdio_and_records_it_in_the_state_dir() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2);");
    let state = tempfile::TempDir::new().unwrap();
    let r = calls(
        ws.path(),
        state.path(),
        &["mcp"],
        &[
            ("list_connections", json!({})),
            (
                "query",
                json!({"connection": "lite", "sql": "SELECT a FROM t ORDER BY a"}),
            ),
        ],
    )
    .await;
    assert_eq!(body(&r[0])["connections"][0]["name"], "lite");
    assert_eq!(body(&r[1])["rows"], json!([["1"], ["2"]]));
    let history =
        std::fs::read_to_string(state.path().join("history.jsonl")).expect("history written");
    assert_eq!(history.lines().count(), 1, "{history}");
    assert!(history.contains("\"source\":\"mcp\""), "{history}");
}

#[tokio::test]
async fn execute_files_its_request_in_the_state_dirs_approvals_folder() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let r = calls(
        ws.path(),
        state.path(),
        &["mcp", "--approval-wait", "0"],
        &[(
            "execute",
            json!({"connection": "lite", "sql": "INSERT INTO t VALUES (1)"}),
        )],
    )
    .await;
    let body = body(&r[0]);
    let e = &body["error"];
    assert_eq!(e["code"], "approval_required", "{e}");
    let id = e["request_id"].as_str().expect("request_id");
    assert!(
        state
            .path()
            .join("approvals/inbox")
            .join(format!("{id}.json"))
            .is_file(),
        "no request under the state dir"
    );
}

#[tokio::test]
async fn workspace_and_connection_flags_restrict_what_is_served() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("{LITE_TOML}[connections.other]\nengine = \"sqlite\"\npath = \"data/app.db\"\n"),
    )
    .unwrap();
    let elsewhere = tempfile::TempDir::new().unwrap();
    let state = tempfile::TempDir::new().unwrap();
    let dir = ws.path().to_str().unwrap();
    let r = calls(
        elsewhere.path(),
        state.path(),
        &[
            "mcp",
            "--workspace",
            dir,
            "--connection",
            "lite",
            "--timeout",
            "5",
        ],
        &[
            ("list_connections", json!({})),
            ("list_schemas", json!({"connection": "other"})),
        ],
    )
    .await;
    let list = body(&r[0]);
    let names: Vec<&Value> = list["connections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| &c["name"])
        .collect();
    assert_eq!(names, vec![&json!("lite")]);
    assert_eq!(r[1].is_error, Some(true));
    assert_eq!(body(&r[1])["error"]["code"], "no_connection");
}

#[test]
fn a_client_disconnect_after_the_handshake_exits_0() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    // An initialize, its acknowledgement, then end of input: the client hung up.
    let handshake = concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n"
    );
    dbento()
        .arg("mcp")
        .current_dir(ws.path())
        .env("DBENTO_STATE_DIR", state.path())
        .write_stdin(handshake)
        .timeout(Duration::from_secs(30))
        .assert()
        .code(0);
}

#[test]
fn no_workspace_exits_2_with_a_message_on_stderr() {
    let empty = tempfile::TempDir::new().unwrap();
    let assert = dbento()
        .arg("mcp")
        .current_dir(empty.path())
        .timeout(Duration::from_secs(30))
        .assert()
        .code(2)
        .stdout("");
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr).into_owned();
    assert!(stderr.contains("no dbento.toml"), "{stderr}");
}

#[test]
fn mcp_help_lists_its_flags() {
    let out = dbento().args(["mcp", "--help"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.contains("--connection")
            && help.contains("--timeout")
            && help.contains("--approval-wait"),
        "{help}"
    );
}

#[tokio::test]
async fn set_limits_reads_the_policy_and_audits_in_the_state_dir() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let key = std::fs::canonicalize(ws.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    std::fs::write(
        state.path().join("ai_policy.json"),
        json!({"v": 1, "workspaces": {key: {"enabled": true}}}).to_string(),
    )
    .unwrap();
    let r = calls(
        ws.path(),
        state.path(),
        &["mcp"],
        &[
            ("set_limits", json!({"default_rows": 7})),
            ("get_limits", json!({})),
        ],
    )
    .await;
    assert_ne!(r[0].is_error, Some(true), "{:?}", r[0]);
    assert_eq!(body(&r[1])["default_rows"]["value"], 7);
    let audit =
        std::fs::read_to_string(state.path().join("ai_tuning.jsonl")).expect("audit written");
    assert_eq!(audit.lines().count(), 1, "{audit}");
    assert!(audit.contains("\"outcome\":\"applied\""), "{audit}");
}

/// Kills the child when dropped, so a failed assertion never leaves `dbento mcp` running.
struct KillOnDrop(std::process::Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_wire_carries_only_fenced_text_and_no_schemas() {
    use std::io::{BufRead, Read, Write};
    use std::process::Stdio;
    use std::sync::mpsc;

    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let mut child = KillOnDrop(
        std::process::Command::new(env!("CARGO_BIN_EXE_dbento"))
            .arg("mcp")
            .current_dir(ws.path())
            .env("DBENTO_STATE_DIR", state.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawns"),
    );

    // Readers run on threads and feed channels, so every wait below can carry a deadline.
    let (out_tx, out_rx) = mpsc::channel::<String>();
    let stdout = child.0.stdout.take().expect("stdout");
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if out_tx.send(line).is_err() {
                break;
            }
        }
    });
    let (err_tx, err_rx) = mpsc::channel::<String>();
    let mut stderr = child.0.stderr.take().expect("stderr");
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        let _ = err_tx.send(s);
    });

    let mut stdin = child.0.stdin.take().expect("stdin");
    let messages = [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"wire-test","version":"9.9"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"query","arguments":{"connection":"lite","sql":"SELECT 1 AS a"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"query","arguments":{"connection":"nope","sql":"SELECT 1 AS a"}}}),
    ];
    for m in &messages {
        writeln!(stdin, "{m}").expect("writes a request");
    }
    stdin.flush().expect("flushes");

    // Collect the responses to ids 2 to 4, skipping notifications and the initialize reply.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut responses = std::collections::BTreeMap::new();
    while responses.len() < 3 {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let line = out_rx
            .recv_timeout(left)
            .unwrap_or_else(|e| panic!("responses within 30 s ({e}); got {responses:?}"));
        let v: Value = serde_json::from_str(&line).expect("each stdout line is JSON");
        if let Some(id @ 2..=4) = v["id"].as_i64() {
            responses.insert(id, v);
        }
    }

    let tools = responses[&2]["result"]["tools"]
        .as_array()
        .expect("a tools array");
    assert_eq!(tools.len(), 13, "{tools:?}");
    for t in tools {
        assert!(t.get("outputSchema").is_none(), "an output schema: {t}");
    }

    // Each call result is exactly one fenced text block and nothing structured beside it.
    let fenced = |id: i64| {
        let r = &responses[&id]["result"];
        assert!(r.get("structuredContent").is_none(), "structured: {r}");
        let content = r["content"].as_array().expect("a content array");
        assert_eq!(content.len(), 1, "one block: {r}");
        assert_eq!(content[0]["type"], "text", "a text block: {r}");
        dbento_testkit::unfence(content[0]["text"].as_str().expect("text"))
    };
    let (ok_nonce, ok_body) = fenced(3);
    let ok = &responses[&3]["result"];
    assert_ne!(ok.get("isError"), Some(&json!(true)), "{ok}");
    assert_eq!(ok_body["rows"], json!([["1"]]), "{ok_body}");
    let (err_nonce, err_body) = fenced(4);
    assert_eq!(responses[&4]["result"]["isError"], true, "{err_body}");
    assert!(err_body["error"]["code"].is_string(), "{err_body}");
    assert_ne!(ok_nonce, err_nonce, "each result gets a fresh nonce");

    // End of input is a client hang-up: the server exits, closing stderr.
    drop(stdin);
    let stderr = err_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the server exits within 30 s of end of input");
    assert!(
        stderr.contains("dbento mcp: client wire-test 9.9"),
        "{stderr}"
    );
}

#[tokio::test]
async fn export_writes_under_the_state_dirs_export_folder() {
    let ws = sqlite_ws("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1);");
    let state = tempfile::TempDir::new().unwrap();
    let key = std::fs::canonicalize(ws.path())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let policy = json!({"v": 1, "workspaces": {key: {"export": {"enabled": true}}}});
    std::fs::write(state.path().join("ai_policy.json"), policy.to_string()).unwrap();
    let r = calls(
        ws.path(),
        state.path(),
        &["mcp"],
        &[(
            "export",
            json!({"connection": "lite", "sql": "SELECT a FROM t"}),
        )],
    )
    .await;
    let b = body(&r[0]);
    let path = std::path::PathBuf::from(b["path"].as_str().expect("a path"));
    assert_eq!(
        path.parent().and_then(Path::parent),
        Some(state.path().join("mcp-exports").as_path()),
        "{b}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\": 1}\n");
}

/// Whatever the sweep at the start does, the AI host sees and logs nothing of it.
#[cfg(unix)]
#[test]
fn the_start_removes_leftovers_without_a_word_even_about_one_it_cannot_remove() {
    use std::fs::Permissions;
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Stdio;

    let ws = sqlite_ws("CREATE TABLE t(a INTEGER);");
    let state = tempfile::TempDir::new().unwrap();
    let place = tempfile::TempDir::new().unwrap();
    let place = place.path().canonicalize().unwrap();
    let records = state.path().join("temp-files");
    std::fs::create_dir(&records).unwrap();
    for name in ["0000000000000000.rec", "1111111111111111.rec"] {
        std::fs::write(records.join(name), "").unwrap();
    }
    // The sweep takes the records as the folder lists them, so once the last is gone it has tried
    // the first.
    let listed: Vec<_> = std::fs::read_dir(&records)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let leftover = |folder: &str, random: &str, record: &Path| {
        let dir = place.join(folder);
        std::fs::create_dir(&dir).unwrap();
        let left = dir.join(format!(".dbento-export-{random}"));
        std::fs::write(&left, "x").unwrap();
        let text = format!("dbento-temp 1 w\n{}\n", left.to_str().unwrap());
        std::fs::write(record, text).unwrap();
        left
    };
    let stuck = leftover("closed", "0000000000000000", &listed[0]);
    let gone = leftover("open", "1111111111111111", &listed[1]);
    let closed = place.join("closed");
    std::fs::set_permissions(&closed, Permissions::from_mode(0o555)).unwrap();
    // Root may write there all the same, so nothing can be stuck.
    let as_root = std::fs::write(closed.join("probe"), "").is_ok();

    let mut child = KillOnDrop(
        std::process::Command::new(env!("CARGO_BIN_EXE_dbento"))
            .arg("mcp")
            .current_dir(ws.path())
            .env("DBENTO_STATE_DIR", state.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawns"),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while listed[1].exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let hello = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}});
    let done = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let mut stdin = child.0.stdin.take().expect("stdin");
    write!(stdin, "{hello}\n{done}\n").expect("writes the handshake");
    drop(stdin);
    let (mut out, mut err) = (String::new(), String::new());
    let mut stdout = child.0.stdout.take().expect("stdout");
    stdout.read_to_string(&mut out).expect("stdout ends");
    let mut stderr = child.0.stderr.take().expect("stderr");
    stderr.read_to_string(&mut err).expect("stderr ends");
    std::fs::set_permissions(&closed, Permissions::from_mode(0o755)).unwrap();

    assert!(!gone.exists() && !listed[1].exists(), "the leftover stays");
    assert!(as_root || listed[0].exists(), "a later sweep tries again");
    assert!(as_root || stuck.exists());
    assert_eq!(err, "dbento mcp: client t 0\n");
    assert_eq!(out.lines().count(), 1, "only the handshake: {out}");
    for path in [&gone, &stuck] {
        assert!(!out.contains(path.to_str().unwrap()), "{out}");
    }
}
