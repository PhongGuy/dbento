//! libSQL through `dbento query`, `dbento run` and the secret lookup against a test sqld:
//! rows and runs, the token's scope deciding read-only, and a token that never prints.
#![cfg(feature = "libsql")]
use crate::common::{dbento, write_tree};
use dbento_testkit::{LIBSQL_SECRET_VAR, LibsqlServer, libsql_server};
use serde_json::{Value, json};

/// The variable the read-only token connection reads.
const RO_VAR: &str = "DBENTO_SECRET_TEST_LIBSQL_RO";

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
