//! libSQL through `dbento query`, `dbento run` and the secret lookup against a test sqld:
//! rows and runs, the token's scope deciding read-only, and a token that never prints.
#![cfg(feature = "libsql")]
use crate::common::{dbento, write_tree};
use dbento_testkit::{
    LIBSQL_SECRET_VAR, LibsqlFront, LibsqlServer, libsql_server, private_libsql_server,
};
use serde_json::{Value, json};

/// The variable the read-only token connection reads.
const RO_VAR: &str = "DBENTO_SECRET_TEST_LIBSQL_RO";

/// How long any one step of a test may take.
const STEP: std::time::Duration = std::time::Duration::from_secs(30);

/// A state folder of its own for a `dbento` not started by `dbento()`.
fn state_dir() -> std::path::PathBuf {
    dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")))
}

/// `rw` on a writing token, `ro` on a read-only token, `guarded` read-only on a writing token.
fn workspace(server: &LibsqlServer) -> tempfile::TempDir {
    let toml = format!(
        "dbento = 1\n{}{}[connections.ro]\nengine = \"libsql\"\nurl = \"{}\"\n\
         secret = {{ env = \"{RO_VAR}\" }}\n",
        server.connection_toml("rw", ""),
        server.connection_toml("guarded", "read_only = true"),
        server.url()
    );
    write_tree(&[("dbento.toml", toml.as_str())])
}

/// Runs dbento in `ws` with fresh tokens; asserts neither token reached stdout or stderr.
fn dbento_in(
    server: &LibsqlServer,
    ws: &tempfile::TempDir,
    args: &[&str],
) -> (i32, String, String) {
    let (rw, ro) = (server.mint(&json!({})), server.mint(&json!({"a": "ro"})));
    let out = dbento()
        .current_dir(ws.path())
        .args(args)
        .env(LIBSQL_SECRET_VAR, &rw)
        .env(RO_VAR, &ro)
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    for token in [&rw, &ro] {
        assert!(
            !stdout.contains(token.as_str()) && !stderr.contains(token.as_str()),
            "a token printed"
        );
    }
    (out.status.code().unwrap(), stdout, stderr)
}

fn statement(out: &str) -> Value {
    let doc: Value = serde_json::from_str(out).unwrap_or_else(|e| panic!("{e}: {out}"));
    doc["statements"][0].clone()
}

#[tokio::test]
async fn query_prints_rows_run_takes_the_folder_and_errors_carry_hrana_codes() {
    let server = libsql_server().await;
    server
        .run(&[
            "CREATE TABLE cli_rows(id INTEGER PRIMARY KEY, note TEXT)",
            "INSERT INTO cli_rows VALUES (1, 'a'), (2, NULL)",
        ])
        .await;
    let ws = workspace(&server);
    let sql = "SELECT id, note FROM cli_rows ORDER BY id";
    let (code, out, err) = dbento_in(&server, &ws, &["query", "rw", sql, "--format", "json"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        statement(&out)["rows"],
        json!([["1", "a"], ["2", null]]),
        "{out}"
    );
    let file = ws.path().join("queries/rw/count.sql");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "SELECT count(*) FROM cli_rows").unwrap();
    let (code, out, err) = dbento_in(
        &server,
        &ws,
        &["run", "queries/rw/count.sql", "--format", "json"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(statement(&out)["rows"], json!([["2"]]), "{out}");
    let dup = "INSERT INTO cli_rows VALUES (1, 'again')";
    let (code, out, _) = dbento_in(&server, &ws, &["query", "rw", dup, "--format", "json"]);
    assert_eq!(code, 1, "{out}");
    let error = &statement(&out)["error"];
    assert!(
        error["code"]
            .as_str()
            .is_some_and(|c| c.starts_with("SQLITE_CONSTRAINT")),
        "{out}"
    );
}

#[tokio::test]
async fn the_token_scope_sets_the_level_and_a_write_is_refused_either_way() {
    let server = libsql_server().await;
    server
        .run(&[
            "CREATE TABLE cli_scope(x)",
            "INSERT INTO cli_scope VALUES (1)",
        ])
        .await;
    let ws = workspace(&server);
    let write = "INSERT INTO cli_scope VALUES (2)";
    let (code, out, err) = dbento_in(&server, &ws, &["query", "ro", write, "--format", "json"]);
    assert_eq!(code, 1, "{err}");
    assert_eq!(statement(&out)["error"]["code"], "read_only", "{out}");
    assert!(
        !err.contains("best effort"),
        "the read-only token is enforced: {err}"
    );
    let (code, out, err) = dbento_in(
        &server,
        &ws,
        &["query", "guarded", write, "--format", "json"],
    );
    assert_eq!(code, 1, "{err}");
    assert_eq!(statement(&out)["error"]["code"], "read_only", "{out}");
    assert!(
        err.contains("best effort") && err.contains("turso db tokens create --read-only"),
        "{err}"
    );
    let count = "SELECT count(*) FROM cli_scope";
    let (code, out, err) = dbento_in(&server, &ws, &["query", "rw", count, "--format", "json"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        statement(&out)["rows"],
        json!([["1"]]),
        "nothing was written: {out}"
    );
}

#[tokio::test]
async fn a_keychain_connection_falls_back_to_its_variable_and_hints_without_one() {
    let server = libsql_server().await;
    let toml = format!(
        "dbento = 1\n[connections.edge]\nengine = \"libsql\"\nurl = \"{}\"\n",
        server.url()
    );
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let token = server.mint(&json!({}));
    let out = dbento()
        .current_dir(ws.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env("DBENTO_SECRET_EDGE", &token)
        .args(["query", "edge", "SELECT 1", "--format", "json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(statement(&stdout)["rows"], json!([["1"]]), "{stdout}");
    let out = dbento()
        .current_dir(ws.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env_remove("DBENTO_SECRET_EDGE")
        .args(["query", "edge", "SELECT 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    for part in ["hint:", "dbento secret set edge", "DBENTO_SECRET_EDGE"] {
        assert!(err.contains(part), "{part}: {err}");
    }
}

#[tokio::test]
async fn a_refused_token_exits_3_and_is_never_printed() {
    let server = libsql_server().await;
    let toml = format!("dbento = 1\n{}", server.connection_toml("bad", ""));
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let forged = format!("{}x", server.mint(&json!({})));
    let out = dbento()
        .current_dir(ws.path())
        .env(LIBSQL_SECRET_VAR, &forged)
        .args(["query", "bad", "SELECT 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let all = String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned();
    assert!(all.contains("invalid"), "the server's reason: {all}");
    assert!(!all.contains(&forged), "{all}");
}

/// A gateway answers for one statement, so the CLI never hears the server. The server keeps an
/// open transaction and its write lock until it expires, so it is a private one.
#[tokio::test]
async fn only_what_a_gateway_may_have_let_commit_is_marked_unconfirmed() {
    let alone = "INSERT INTO cli_held VALUES (1)";
    let block = "BEGIN; INSERT INTO cli_held VALUES (1); COMMIT";
    for (sql, cut, index, unconfirmed, code) in [
        (alone, "INSERT", 0, true, "HTTP 502"),
        (block, "INSERT", 1, false, "session_closed"),
        (block, "COMMIT", 2, true, "session_closed"),
    ] {
        let server = private_libsql_server().await;
        server.run(&["CREATE TABLE cli_held(a)"]).await;
        let front = LibsqlFront::start(&server, move |call| async move {
            if call.runs(cut) {
                call.bad_gateway().await;
            } else {
                call.pass().await;
            }
        })
        .await;
        let toml = format!("dbento = 1\n{}", front.connection_toml(&server, "rw"));
        let ws = write_tree(&[("dbento.toml", toml.as_str())]);
        let token = server.mint(&json!({}));
        let run = tokio::process::Command::new(assert_cmd::cargo::cargo_bin("dbento"))
            .current_dir(ws.path())
            .args(["query", "rw", sql, "--format", "json"])
            .env("DBENTO_STATE_DIR", state_dir())
            .env(LIBSQL_SECRET_VAR, &token)
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(STEP, run)
            .await
            .expect("the script ends")
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{cut}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let statements = doc["statements"].as_array().unwrap();
        assert_eq!(statements.len(), index + 1, "{doc}");
        let error = &statements[index]["error"];
        assert_eq!(error["code"], code, "{doc}");
        let mark = error.get("write_unconfirmed");
        assert_eq!(mark, unconfirmed.then_some(&json!(true)), "{doc}");
        let message = error["message"].as_str().unwrap();
        assert_eq!(message.contains("rolled back"), !unconfirmed, "{message}");
        assert_eq!(message.contains("may or may not"), unconfirmed, "{message}");
        assert!(error.to_string().contains("HTTP 502"), "{error}");
    }
}

/// One Ctrl-C while the server still runs a write, whose columns then arrive before its end.
#[cfg(unix)]
#[tokio::test]
async fn one_ctrl_c_leaves_a_stopping_write_its_own_late_answer() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
    use tokio::sync::watch;

    let server = libsql_server().await;
    server.run(&["CREATE TABLE cli_late(a)"]).await;
    let (sent, mut arrived) = watch::channel(false);
    let (open, gate) = watch::channel(false);
    let front = LibsqlFront::start(&server, move |mut call| {
        let (sent, mut gate) = (sent.clone(), gate.clone());
        async move {
            if !call.runs("INSERT INTO cli_late") {
                return call.pass().await;
            }
            let answer = call.fetch().await;
            sent.send_replace(true);
            let _ = gate.wait_for(|open| *open).await;
            let end = b"{\"type\":\"step_end\"";
            let at = answer.windows(end.len()).position(|w| w == end).unwrap();
            call.send(&answer[..at]).await;
            // Long enough for a second cancel to be heard before the end arrives.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            call.send(&answer[at..]).await;
        }
    })
    .await;
    let toml = format!("dbento = 1\n{}", front.connection_toml(&server, "rw"));
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let sql = "INSERT INTO cli_late VALUES (1); INSERT INTO cli_late VALUES (2)";
    let mut child = tokio::process::Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .current_dir(ws.path())
        .args(["query", "rw", sql, "--format", "json"])
        .env("DBENTO_STATE_DIR", state_dir())
        .env(LIBSQL_SECRET_VAR, server.mint(&json!({})))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(STEP, arrived.wait_for(|sent| *sent))
        .await
        .expect("the write reaches the server")
        .unwrap();
    let pid = child.id().unwrap().to_string();
    let killed = tokio::process::Command::new("kill")
        .args(["-INT", &pid])
        .status()
        .await
        .unwrap();
    assert!(killed.success(), "kill delivers SIGINT");
    // Printed once the press has cancelled, so the answer below comes after it.
    let mut stderr = BufReader::new(child.stderr.take().unwrap()).lines();
    let stopping = async {
        while let Some(line) = stderr.next_line().await.unwrap() {
            if line.starts_with("stopping;") {
                return;
            }
        }
        panic!("stderr closed before the press was heard");
    };
    tokio::time::timeout(STEP, stopping).await.expect("a press");
    open.send_replace(true);
    let mut out = String::new();
    let mut stdout = child.stdout.take().unwrap();
    let ended = async {
        stdout.read_to_string(&mut out).await.unwrap();
        child.wait().await.unwrap()
    };
    let status = tokio::time::timeout(STEP, ended).await.expect("an exit");
    assert_eq!(status.code(), Some(1), "the script was interrupted: {out}");
    let doc: Value = serde_json::from_str(&out).unwrap();
    let statements = doc["statements"].as_array().unwrap();
    assert_eq!(statements.len(), 1, "the next one never starts: {out}");
    assert!(statements[0].get("error").is_none(), "{out}");
    assert_eq!(statements[0]["rows_affected"], 1, "{out}");
}
