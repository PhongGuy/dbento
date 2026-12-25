//! `dbento query` against a DuckDB workspace, and what a second process sees while one
//! process holds the file.
#![cfg(feature = "duckdb")]
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::common::{dbento, write_tree};
use serde_json::{Value, json};
use tempfile::TempDir;

const DUCK_TOML: &str =
    "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n";

/// Cannot finish within any test bound: 10^13 rows through a cross join.
const SPIN: &str = "SELECT count(*) FROM range(10000000) a, range(1000000) b";

/// A workspace whose `duck` connection is `data/app.duckdb`, built by running `setup` with
/// the duckdb crate (DuckDB rejects an empty file, so the file must be a real database).
fn duck_ws(setup: &str) -> TempDir {
    let ws = write_tree(&[("dbento.toml", DUCK_TOML)]);
    std::fs::create_dir(ws.path().join("data")).unwrap();
    dbento_testkit::duckdb_file(&ws.path().join("data/app.duckdb"), setup);
    ws
}

/// `dbento query duck <sql> --format json <extra>`: exit code and the parsed document.
fn query_json(ws: &TempDir, sql: &str, extra: &[&str]) -> (Option<i32>, Value) {
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "duck", sql, "--format", "json"])
        .args(extra)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    let doc = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    (out.status.code(), doc)
}

/// A second `dbento` that holds the file while it runs SPIN; killed when dropped.
struct Holder(Child);

impl Holder {
    /// Returns only once the holder has opened the file: the JSON sink writes its first
    /// line after connect, so waiting for that line removes any race with the test's open.
    fn start(ws: &TempDir, extra: &[&str]) -> Holder {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dbento"))
            .env(
                "DBENTO_STATE_DIR",
                dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
            )
            .current_dir(ws.path())
            .args(["query", "duck", SPIN, "--format", "json"])
            .args(extra)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut first = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut first)
            .unwrap();
        assert!(
            first.starts_with("{\"dbento\":1"),
            "holder never opened: {first:?}"
        );
        Holder(child)
    }
}

impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs `dbento query` once against a file the holder already has open; it must be refused
/// with exit 3, and its stderr is returned.
fn refused_by_the_holder(ws: &TempDir, extra: &[&str]) -> String {
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "duck", "SELECT 1"])
        .args(extra)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("in another process"), "{stderr}");
    stderr
}

#[test]
fn query_prints_a_duckdb_result_with_nested_values() {
    let ws = duck_ws(
        "CREATE TABLE t(a INTEGER, l INTEGER[], s STRUCT(k VARCHAR)); \
         INSERT INTO t VALUES (1, [1, 2], {'k': 'x y'}), (2, NULL, NULL)",
    );
    let (code, doc) = query_json(&ws, "SELECT a, l, s FROM t ORDER BY a", &[]);
    assert_eq!(code, Some(0), "{doc}");
    let s = &doc["statements"][0];
    assert_eq!(
        s["columns"],
        json!([
            {"name": "a", "type": "INTEGER"},
            {"name": "l", "type": "INTEGER[]"},
            {"name": "s", "type": "STRUCT(k VARCHAR)"}
        ])
    );
    assert_eq!(
        s["rows"],
        json!([["1", "[1, 2]", "{'k': x y}"], ["2", null, null]])
    );
}

#[test]
fn the_timeout_flag_stops_a_duckdb_statement() {
    let ws = duck_ws("SELECT 1");
    let started = Instant::now();
    let (code, doc) = query_json(&ws, SPIN, &["--timeout", "200ms"]);
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(code, Some(1), "{doc}");
    assert_eq!(doc["statements"][0]["error"]["code"], "timeout");
}

#[test]
fn a_file_held_read_write_by_another_process_is_refused_with_dbentos_message() {
    let ws = duck_ws("SELECT 1");
    let _holder = Holder::start(&ws, &[]);
    let stderr = refused_by_the_holder(&ws, &["--read-only"]);
    assert!(
        stderr.contains("is open read-write in another process (for example the Dbento app)"),
        "{stderr}"
    );
}

#[test]
fn a_file_held_read_only_by_another_process_refuses_a_writer() {
    let ws = duck_ws("SELECT 1");
    let _holder = Holder::start(&ws, &["--read-only"]);
    let stderr = refused_by_the_holder(&ws, &[]);
    assert!(
        stderr.contains("is open read-only in another process"),
        "{stderr}"
    );
}

#[test]
fn a_missing_duckdb_file_is_exit_3_and_stays_missing() {
    let ws = write_tree(&[("dbento.toml", DUCK_TOML)]);
    let (code, doc) = query_json(&ws, "SELECT 1", &[]);
    assert_eq!((code, doc), (Some(3), Value::Null));
    assert!(!ws.path().join("data/app.duckdb").exists());
}

/// Runs `sql` on `duck` in the text format: exit code and stderr.
fn query_text(ws: &TempDir, sql: &str, extra: &[&str]) -> (Option<i32>, String) {
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "duck", sql])
        .args(extra)
        .timeout(Duration::from_secs(60))
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn a_delete_of_all_rows_is_refused_without_yes_however_it_is_written() {
    for sql in [
        "DELETE FROM t",
        "DELETE\u{a0}FROM t",
        "\u{feff}DELETE FROM t",
        "DELETE FROM t RETURNING 1a",
        "WITH x AS (SELECT 1a) DELETE FROM t",
        "EXPLAIN\u{a0}ANALYZE DELETE FROM t",
    ] {
        let ws = duck_ws("CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2), (3)");
        let left = || {
            let (code, doc) = query_json(&ws, "SELECT count(*) FROM t", &[]);
            assert_eq!(code, Some(0), "{sql:?}: {doc}");
            doc["statements"][0]["rows"][0][0].clone()
        };
        let (code, stderr) = query_text(&ws, sql, &[]);
        assert_eq!(code, Some(2), "{sql:?}: {stderr}");
        assert!(
            stderr.contains("refused: statement 1: DELETE without WHERE; pass --yes to run it"),
            "{sql:?}: {stderr}"
        );
        assert_eq!(left(), "3", "{sql:?}");
        let (code, stderr) = query_text(&ws, sql, &["--yes"]);
        assert_eq!(code, Some(0), "{sql:?}: {stderr}");
        assert_eq!(left(), "0", "{sql:?}");
    }
}

#[test]
fn a_timed_out_write_is_marked_unconfirmed_unless_a_transaction_undoes_it() {
    let ws = duck_ws("CREATE TABLE t(a BIGINT)");
    let write = format!("INSERT INTO t {SPIN}");
    for (label, sql, marked) in [
        ("a write", write.clone(), true),
        ("a read", SPIN.to_owned(), false),
        ("a write in a transaction", format!("BEGIN; {write}"), false),
    ] {
        let (code, doc) = query_json(&ws, &sql, &["--timeout", "500ms"]);
        assert_eq!(code, Some(1), "{label}: {doc}");
        let error = &doc["statements"].as_array().unwrap().last().unwrap()["error"];
        assert_eq!(error["code"], "timeout", "{label}: {doc}");
        let mark = marked.then_some(&json!(true));
        assert_eq!(error.get("write_unconfirmed"), mark, "{label}: {doc}");
        let message = error["message"].as_str().unwrap();
        assert_eq!(
            message.contains("may or may not"),
            marked,
            "{label}: {message}"
        );
    }
}

#[test]
fn a_merge_that_nothing_limits_is_refused_without_yes_and_says_why() {
    let setup = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2); \
                 CREATE TABLE u(a INTEGER); INSERT INTO u VALUES (1)";
    let ws = duck_ws(setup);
    let sql = "MERGE INTO t USING u ON true WHEN MATCHED THEN DELETE";
    let left =
        || query_json(&ws, "SELECT count(*) FROM t", &[]).1["statements"][0]["rows"][0][0].clone();
    let (code, doc) = query_json(&ws, sql, &[]);
    assert_eq!(code, Some(2), "{doc}");
    assert_eq!(doc["statements"][0]["status"], "refused");
    assert_eq!(doc["statements"][0]["reason"], "merge_without_condition");
    let (code, stderr) = query_text(&ws, sql, &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("refused: statement 1: MERGE without a condition; pass --yes to run it"),
        "{stderr}"
    );
    assert_eq!(left(), "2");
    let keyed = "MERGE INTO t USING u ON t.a = u.a WHEN MATCHED THEN DELETE";
    assert_eq!(query_text(&ws, keyed, &[]).0, Some(0));
    assert_eq!(left(), "1");
    let (code, stderr) = query_text(&ws, sql, &["--yes"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(left(), "0");
}

const MANY_ROWS: &str = "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(200000); \
     CREATE TABLE early(a INTEGER); INSERT INTO early VALUES (1); CREATE SEQUENCE s; \
     CREATE VIEW hidden AS SELECT nextval('s') AS n FROM range(200000)";
/// DuckDB saves this delete only once its rows are read to the end.
const RETURNED: &str = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";

/// How many rows `t` and `early` hold.
fn held(ws: &TempDir) -> Value {
    let sql = "SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM early)";
    query_json(ws, sql, &[]).1["statements"][0]["rows"][0].clone()
}

#[test]
fn a_write_in_a_with_is_kept_past_the_default_row_limit() {
    let ws = duck_ws(MANY_ROWS);
    let (code, stderr) = query_text(&ws, RETURNED, &["--yes"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(held(&ws), json!(["0", "1"]), "{stderr}");
    let ws = duck_ws(MANY_ROWS);
    let sql = format!("BEGIN; DELETE FROM early WHERE a = 1; {RETURNED}; COMMIT");
    let (code, stderr) = query_text(&ws, &sql, &["--yes"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(held(&ws), json!(["0", "0"]), "{stderr}");
}

#[test]
fn a_timed_out_write_in_a_with_says_that_nothing_was_saved() {
    let ws = duck_ws(MANY_ROWS);
    let sql = "WITH d AS (DELETE FROM t RETURNING a) \
               SELECT 1 FROM range(10000000) x, range(1000000) y";
    let limits = ["--yes", "--timeout", "500ms", "--max-rows", "3"];
    let (code, doc) = query_json(&ws, sql, &limits);
    assert_eq!(code, Some(1), "{doc}");
    let error = &doc["statements"][0]["error"];
    assert_eq!(error["code"], "timeout", "{error}");
    assert!(error.get("write_unconfirmed").is_none(), "{error}");
    let said = "nothing it changed was saved";
    assert!(error["message"].as_str().unwrap().contains(said), "{error}");
    let (code, stderr) = query_text(&ws, sql, &limits);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains(said), "{stderr}");
    assert_eq!(held(&ws), json!(["200000", "1"]));
    // A read has nothing to undo.
    let (_, stderr) = query_text(&ws, SPIN, &["--timeout", "200ms"]);
    assert!(!stderr.contains(said), "{stderr}");
}

#[test]
fn a_cut_read_that_undid_the_transaction_fails_the_run() {
    let ws = duck_ws(MANY_ROWS);
    let sql = "BEGIN; DELETE FROM early WHERE a = 1; SELECT n FROM hidden; COMMIT";
    let (code, stderr) = query_text(&ws, sql, &["--yes"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("nothing since BEGIN was saved"), "{stderr}");
    assert_eq!(held(&ws), json!(["200000", "1"]));
}
