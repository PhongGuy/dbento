//! `execute` on libSQL against a test sqld: what files an approval request, what runs once
//! approved and what refuses. Tests share one database, so each names its own tables.
#![cfg(feature = "libsql")]
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::common::{TestServer, text, unfence};
use crate::execute_wait::{Recorder, filed_in, piped, running, until};
use crate::query::assert_dead_end;
use dbento_core::{
    ApprovalStore, Claim, Decision, GrantState, HistoryOutcome, RunOutcome, Unguarded, Writes,
};
use dbento_mcp::McpOptions;
use dbento_testkit::{
    LIBSQL_SECRET_VAR, LibsqlFront, LibsqlServer, blockable_libsql_server, libsql_server,
    private_libsql_server,
};
use rmcp::model::{CallToolRequestParams, CallToolResult, ProgressNotificationParam, ServerResult};
use rmcp::service::RequestHandle;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::watch;

/// Well past what one call takes on the shared sqld.
const HANG: Duration = Duration::from_secs(60);

fn lq(sql: &str) -> Value {
    json!({"connection": "lq", "sql": sql})
}

async fn within<T>(what: &str, work: impl Future<Output = T>) -> T {
    tokio::time::timeout(HANG, work)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish in {HANG:?}"))
}

/// The error `tool` answers `sql` with.
async fn refused(mcp: &TestServer, tool: &str, sql: &str) -> Value {
    within(sql, mcp.err(tool, lq(sql))).await
}

/// The result `tool` answers `sql` with.
async fn answered(mcp: &TestServer, tool: &str, sql: &str) -> Value {
    within(sql, mcp.ok(tool, lq(sql))).await
}

/// Files `sql`, answers the request with `decision` and returns its id.
async fn decided(mcp: &TestServer, sql: &str, decision: Decision) -> String {
    within(sql, mcp.decided("lq", sql, decision)).await
}

/// How many rows `table` holds, read through `query`.
async fn rows(mcp: &TestServer, table: &str) -> String {
    let r = answered(mcp, "query", &format!("SELECT count(*) FROM {table}")).await;
    r["rows"][0][0].as_str().expect("a count").to_owned()
}

/// As `rows`, on a connection of its own, for a test that changed its server's connection.
async fn rows_on(server: &LibsqlServer, table: &str) -> String {
    rows(&TestServer::libsql(server, json!({}), "").await, table).await
}

/// Creates `table` holding the rows 1 and 2.
async fn seed(server: &LibsqlServer, table: &str) {
    server
        .run(&[
            &format!("CREATE TABLE {table}(a INTEGER)"),
            &format!("INSERT INTO {table} VALUES (1), (2)"),
        ])
        .await;
}

/// A server whose connection `lq` reads its token from `token` at each connect.
async fn with_token(
    server: &LibsqlServer,
    token: &Arc<Mutex<String>>,
    configure: impl FnOnce(McpOptions) -> McpOptions,
) -> TestServer {
    serve(&server.connection_toml("lq", ""), token, configure).await
}

/// As `with_token`, reaching `server` through `front`.
async fn through(
    server: &LibsqlServer,
    front: &LibsqlFront,
    token: &Arc<Mutex<String>>,
    configure: impl FnOnce(McpOptions) -> McpOptions,
) -> TestServer {
    serve(&front.connection_toml(server, "lq"), token, configure).await
}

async fn serve(
    connection: &str,
    token: &Arc<Mutex<String>>,
    configure: impl FnOnce(McpOptions) -> McpOptions,
) -> TestServer {
    let token = Arc::clone(token);
    TestServer::start_with(&format!("dbento = 1\n{connection}"), move |o| {
        configure(
            o.env_lookup(move |v| (v == LIBSQL_SECRET_VAR).then(|| token.lock().unwrap().clone())),
        )
    })
    .await
}

fn grant_file(mcp: &TestServer, id: &str) -> std::path::PathBuf {
    mcp.approvals_dir()
        .join("grants")
        .join(format!("{id}.json"))
}

#[tokio::test]
async fn a_write_files_a_request_and_runs_nothing() {
    let server = libsql_server().await;
    server
        .run(&["CREATE TABLE ex_file(id INTEGER PRIMARY KEY)"])
        .await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let e = refused(&mcp, "execute", "INSERT INTO ex_file VALUES (1)").await;
    assert_eq!(e["code"], "approval_required", "{e}");
    assert_eq!(mcp.approvals().pending().len(), 1);
    assert_eq!(rows(&mcp, "ex_file").await, "0", "nothing ran");
}

#[tokio::test]
async fn an_approved_write_runs_once_and_a_repeat_asks_again() {
    let server = libsql_server().await;
    seed(&server, "ex_once").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let sql = "INSERT INTO ex_once VALUES (3)";
    let id = decided(&mcp, sql, Decision::Approve).await;
    let out = answered(&mcp, "execute", sql).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(rows(&mcp, "ex_once").await, "3");
    assert_eq!(mcp.approvals().grant_state(&id), GrantState::Ran);
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "approval_required", "the grant was spent: {e}");
    assert_eq!(rows(&mcp, "ex_once").await, "3");
}

#[tokio::test]
async fn a_grant_for_one_text_does_not_cover_another() {
    let server = libsql_server().await;
    seed(&server, "ex_text").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    decided(&mcp, "DELETE FROM ex_text WHERE a = 1", Decision::Approve).await;
    let e = refused(&mcp, "execute", "DELETE FROM ex_text WHERE a = 2").await;
    assert_eq!(e["code"], "approval_required", "{e}");
    assert_eq!(rows(&mcp, "ex_text").await, "2");
}

#[tokio::test]
async fn a_denial_answers_the_next_call_once_with_its_reason() {
    let server = libsql_server().await;
    seed(&server, "ex_deny").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let sql = "DELETE FROM ex_deny";
    let e = refused(&mcp, "execute", sql).await;
    let id = e["request_id"].as_str().expect("request_id").to_owned();
    mcp.approvals()
        .decide_with_reason(&id, Decision::Deny, Some("archive them instead"))
        .unwrap();
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["request_id"], id.as_str(), "{e}");
    assert_eq!(e["reason"], "archive them instead", "{e}");
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    assert_eq!(rows(&mcp, "ex_deny").await, "2");
}

#[tokio::test]
async fn no_answer_closes_the_request_and_answers_no_response() {
    let server = libsql_server().await;
    seed(&server, "ex_wait").await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = with_token(&server, &token, |o| {
        o.approval_wait(Duration::from_secs(1))
            .approval_poll(Duration::from_millis(20))
    })
    .await;
    let e = refused(&mcp, "execute", "DELETE FROM ex_wait").await;
    assert_eq!(e["code"], "no_response", "{e}");
    let id = e["request_id"].as_str().expect("request_id");
    assert!(mcp.approvals().pending().is_empty(), "the request closed");
    let denial = mcp
        .approvals_dir()
        .join("denied")
        .join(format!("{id}.json"));
    assert!(!denial.exists(), "closing is not a denial");
    assert_eq!(rows(&mcp, "ex_wait").await, "2");
}

#[tokio::test]
async fn a_grant_never_runs_on_a_connection_changed_after_approval() {
    let server = libsql_server().await;
    seed(&server, "ex_moved").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let sql = "DELETE FROM ex_moved WHERE a = 1";
    let old = decided(&mcp, sql, Decision::Approve).await;
    // A new address is already refused for its unpinned secret, so a session setting changes.
    let toml = mcp.root().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    let edited = text.replace(
        "engine = \"libsql\"",
        "engine = \"libsql\"\nstatement_timeout = \"5s\"",
    );
    assert_ne!(edited, text);
    std::fs::write(&toml, edited).unwrap();
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let new = e["request_id"].as_str().expect("request_id");
    assert_ne!(new, old);
    let message = e["message"].as_str().unwrap();
    assert!(message.contains(&old), "{message}");
    let pending = mcp.approvals().pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id(), new);
    assert!(grant_file(&mcp, &old).exists(), "the old grant is unspent");
    assert_eq!(rows(&mcp, "ex_moved").await, "2");
}

#[tokio::test]
async fn a_read_only_connection_refuses_and_files_nothing() {
    let server = libsql_server().await;
    seed(&server, "ex_ro_conn").await;
    let mcp = TestServer::libsql(&server, json!({}), "read_only = true").await;
    let e = refused(&mcp, "execute", "DELETE FROM ex_ro_conn").await;
    assert_eq!(e["code"], "read_only_connection", "{e}");
    assert!(mcp.approvals().pending().is_empty());
    assert_eq!(rows(&mcp, "ex_ro_conn").await, "2");
}

#[tokio::test]
async fn a_read_only_token_refuses_a_write_and_files_nothing() {
    let server = libsql_server().await;
    seed(&server, "ex_ro_tok").await;
    let mcp = TestServer::libsql(&server, json!({"a": "ro"}), "").await;
    for sql in ["DELETE FROM ex_ro_tok", "PRAGMA user_version = 3"] {
        let e = refused(&mcp, "execute", sql).await;
        assert_eq!(e["code"], "read_only_connection", "{sql}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains("auth token")
                && message.contains("is read-only; `execute` can never run"),
            "{message}"
        );
        assert!(e.get("request_id").is_none(), "{sql}: {e}");
    }
    assert!(mcp.approvals().pending().is_empty());
    // What no token could run keeps its own answer.
    for (sql, code) in [
        ("SELECT 1", "not_a_write"),
        ("BEGIN", "transaction_control"),
    ] {
        let e = refused(&mcp, "execute", sql).await;
        assert_eq!(e["code"], code, "{sql}: {e}");
    }
    assert_eq!(rows(&mcp, "ex_ro_tok").await, "2");
}

#[tokio::test]
async fn a_read_only_token_leaves_an_existing_grant_unspent() {
    let server = libsql_server().await;
    seed(&server, "ex_ro_grant").await;
    let writing = server.mint(&json!({}));
    let token = Arc::new(Mutex::new(writing.clone()));
    let mcp = with_token(&server, &token, |o| o).await;
    let sql = "DELETE FROM ex_ro_grant WHERE a = 1";
    let id = decided(&mcp, sql, Decision::Approve).await;
    *token.lock().unwrap() = server.mint(&json!({"a": "ro"}));
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "read_only_connection", "{e}");
    assert!(grant_file(&mcp, &id).exists(), "the grant is unspent");
    assert!(mcp.approvals().pending().is_empty());
    assert_eq!(rows(&mcp, "ex_ro_grant").await, "2");
    // The grant still covers the call once the token can write again.
    *token.lock().unwrap() = writing;
    let out = answered(&mcp, "execute", sql).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(rows(&mcp, "ex_ro_grant").await, "1");
}

#[tokio::test]
async fn unguarded_writes_carry_their_kind_also_behind_a_byte_order_mark() {
    let server = libsql_server().await;
    seed(&server, "ex_bare").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    for (sql, kind) in [
        ("DELETE FROM ex_bare", Unguarded::DeleteWithoutWhere),
        ("UPDATE ex_bare SET a = 9", Unguarded::UpdateWithoutWhere),
        ("DROP TABLE ex_bare", Unguarded::Drop),
    ] {
        for sql in [sql.to_owned(), format!("\u{feff}{sql}")] {
            let e = refused(&mcp, "execute", &sql).await;
            assert_eq!(e["code"], "approval_required", "{sql:?}: {e}");
            let pending = mcp.approvals().pending();
            let request = pending
                .iter()
                .find(|p| Some(p.id()) == e["request_id"].as_str())
                .unwrap_or_else(|| panic!("{sql:?} filed nothing"));
            assert_eq!(request.sql(), sql);
            assert_eq!(request.writes(), Writes::Yes, "{sql:?}");
            assert_eq!(request.unguarded(), [kind], "{sql:?}");
        }
    }
    assert_eq!(rows(&mcp, "ex_bare").await, "2");
}

#[tokio::test]
async fn each_kind_of_statement_answers_as_on_sqlite_and_only_writes_file() {
    let server = libsql_server().await;
    seed(&server, "ex_kinds").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let lite = TestServer::sqlite(
        "CREATE TABLE ex_kinds(a INTEGER); INSERT INTO ex_kinds VALUES (1), (2);",
        "",
    )
    .await;
    let two = "INSERT INTO ex_kinds VALUES (3); INSERT INTO ex_kinds VALUES (4)";
    for (sql, code, says) in [
        ("SELECT a FROM ex_kinds", "not_a_write", ""),
        ("BEGIN", "transaction_control", ""),
        ("BEGIN IMMEDIATE", "transaction_control", ""),
        ("COMMIT", "transaction_control", ""),
        ("SAVEPOINT s", "transaction_control", ""),
        (two, "one_statement", ""),
        ("", "one_statement", ""),
        ("-- c", "one_statement", ""),
        (
            "INSERT INTO ex_nope VALUES (1)",
            "database",
            "no such table",
        ),
        ("DELETE FRM ex_kinds", "database", "syntax error"),
        (
            "INSERT INTO ex_kinds VALUES (?)",
            "unbound_parameters",
            "?1",
        ),
        ("PRAGMA user_version", "not_a_write", ""),
        ("ATTACH ':memory:' AS x", "not_a_write", ""),
        ("PRAGMA user_version = 3", "approval_required", ""),
        ("INSERT INTO ex_kinds VALUES (3)", "approval_required", ""),
    ] {
        let on_lite = json!({"connection": "lite", "sql": sql});
        for (engine, e) in [
            ("libsql", refused(&mcp, "execute", sql).await),
            ("sqlite", within(sql, lite.err("execute", on_lite)).await),
        ] {
            assert_eq!(e["code"], code, "{engine} {sql:?}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(message.contains(says), "{engine} {sql:?}: {message}");
        }
    }
    let mut filed: Vec<(String, Writes)> = mcp
        .approvals()
        .pending()
        .iter()
        .map(|p| (p.sql().to_owned(), p.writes()))
        .collect();
    filed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        filed,
        [
            ("INSERT INTO ex_kinds VALUES (3)".to_owned(), Writes::Yes),
            ("PRAGMA user_version = 3".to_owned(), Writes::Unknown),
        ]
    );
    assert_eq!(rows(&mcp, "ex_kinds").await, "2");
}

#[tokio::test]
async fn query_and_explain_still_refuse_a_write() {
    let server = libsql_server().await;
    seed(&server, "ex_read").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    for (tool, sql, code) in [
        ("query", "DELETE FROM ex_read", "read_only"),
        ("query", "BEGIN IMMEDIATE", "read_only"),
        ("explain", "DELETE FROM ex_read", "read_only"),
        ("explain", "BEGIN IMMEDIATE", "not_explainable"),
    ] {
        let e = refused(&mcp, tool, sql).await;
        assert_eq!(e["code"], code, "{tool} {sql}: {e}");
    }
    assert!(mcp.approvals().pending().is_empty());
    assert_eq!(rows(&mcp, "ex_read").await, "2");
}

#[tokio::test]
async fn classifying_a_write_leaves_no_write_lock() {
    let server = libsql_server().await;
    seed(&server, "ex_lock").await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let e = refused(&mcp, "execute", "DELETE FROM ex_lock").await;
    assert_eq!(e["code"], "approval_required", "{e}");
    // Shorter than sqld keeps an idle stream, so a leaked one still holds its lock here.
    let direct = server.run(&["INSERT INTO ex_lock VALUES (3)"]);
    tokio::time::timeout(Duration::from_secs(3), direct)
        .await
        .expect("a direct write goes through at once");
    assert_eq!(rows(&mcp, "ex_lock").await, "3");
}

/// SQLite applies this pragma while compiling it, which leaves the server without memory for any
/// later request, so the test has a server of its own.
#[tokio::test]
async fn an_explained_pragma_never_reaches_the_server() {
    let server = private_libsql_server().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let sql = "EXPLAIN PRAGMA hard_heap_limit = 1000";
    let e = refused(&mcp, "query", sql).await;
    assert_eq!(e["code"], "read_only", "{e}");
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let r = answered(&mcp, "query", "SELECT 1").await;
    assert_eq!(r["rows"], json!([["1"]]), "{r}");
}

/// sqld cannot parse these, and says so only when asked to run them.
#[tokio::test]
async fn a_statement_the_server_refused_to_run_is_recorded_as_failed() {
    let server = libsql_server().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    for sql in ["VACUUM", "ANALYZE", "PRAGMA journal_mode = WAL"] {
        let id = decided(&mcp, sql, Decision::Approve).await;
        let e = refused(&mcp, "execute", sql).await;
        assert_eq!(e["code"], "database", "{sql}: {e}");
        assert_eq!(e["sqlstate"], "SQL_PARSE_ERROR", "{sql}: {e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("is spent"), "{sql}: {message}");
        assert!(!message.contains("may or may not"), "{sql}: {message}");
        assert_eq!(
            mcp.approvals().grant_state(&id),
            GrantState::Failed,
            "{sql}"
        );
    }
}

/// Runs the approved `sql`, which must fail in the database: the call's message and what became of
/// the grant.
async fn failed_run(mcp: &TestServer, sql: &str) -> (String, GrantState) {
    let id = decided(mcp, sql, Decision::Approve).await;
    let e = refused(mcp, "execute", sql).await;
    assert_eq!(e["code"], "database", "{sql}: {e}");
    let message = e["message"].as_str().unwrap().to_owned();
    (message, mcp.approvals().grant_state(&id))
}

#[tokio::test]
async fn an_approved_write_that_a_fail_rule_cut_short_stays_unknown() {
    let server = libsql_server().await;
    server
        .run(&["CREATE TABLE ex_or_fail(a INTEGER PRIMARY KEY)"])
        .await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let sql = "INSERT OR FAIL INTO ex_or_fail VALUES (1), (2), (1)";
    let (message, state) = failed_run(&mcp, sql).await;
    assert_eq!(state, GrantState::Started, "{message}");
    assert_eq!(message.matches("check before").count(), 1, "{message}");
    assert_eq!(rows(&mcp, "ex_or_fail").await, "2", "two rows stay");
}

/// The server describes the write as usual and refuses it only when asked to run it.
#[tokio::test]
async fn an_approved_write_the_server_blocks_is_recorded_as_failed() {
    let server = blockable_libsql_server().await;
    seed(&server, "ex_blocked").await;
    server.block_writes().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    let (message, state) = failed_run(&mcp, "INSERT INTO ex_blocked VALUES (3)").await;
    assert_eq!(state, GrantState::Failed, "{message}");
    assert!(!message.contains("check before"), "{message}");
    assert_eq!(rows(&mcp, "ex_blocked").await, "2");
}

#[tokio::test]
async fn a_gateway_error_still_leaves_the_write_unknown() {
    let server = libsql_server().await;
    seed(&server, "ex_gate").await;
    let front = LibsqlFront::start(&server, |call| async move {
        if call.runs("INSERT INTO ex_gate") {
            call.bad_gateway().await;
        } else {
            call.pass().await;
        }
    })
    .await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(&server, &front, &token, |o| o).await;
    let sql = "INSERT INTO ex_gate VALUES (3)";
    let id = decided(&mcp, sql, Decision::Approve).await;
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "database", "{e}");
    let message = e["message"].as_str().unwrap();
    assert_eq!(message.matches("may or may not").count(), 1, "{message}");
    assert_eq!(message.matches("check before").count(), 1, "{message}");
    assert_eq!(mcp.approvals().grant_state(&id), GrantState::Started);
}

/// Runs an approved insert whose cursor request gets a 429 with `error`: the call's message and
/// what became of the grant.
async fn throttled(table: &str, error: &str) -> (String, GrantState) {
    let server = libsql_server().await;
    seed(&server, table).await;
    let sql = format!("INSERT INTO {table} VALUES (3)");
    let body = json!({"error": error}).to_string();
    let refusal = format!(
        "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let front = {
        let sql = sql.clone();
        LibsqlFront::start(&server, move |mut call| {
            let refusal = call.runs(&sql).then(|| refusal.clone());
            async move {
                match refusal {
                    Some(refusal) => call.send(refusal.as_bytes()).await,
                    None => call.pass().await,
                }
            }
        })
        .await
    };
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(&server, &front, &token, |o| o).await;
    let id = decided(&mcp, &sql, Decision::Approve).await;
    let e = refused(&mcp, "execute", &sql).await;
    assert_eq!(e["code"], "database", "{e}");
    assert_eq!(e["sqlstate"], "HTTP 429", "{e}");
    assert_eq!(rows_on(&server, table).await, "2", "nothing ran");
    let message = e["message"].as_str().unwrap().to_owned();
    (message, mcp.approvals().grant_state(&id))
}

#[tokio::test]
async fn a_write_the_server_had_no_connection_for_is_recorded_as_failed() {
    for (table, error) in [
        (
            "ex_busy_open",
            "Timed out while opening database connection",
        ),
        ("ex_busy_many", "Too many concurrent requests"),
    ] {
        let (message, state) = throttled(table, error).await;
        assert_eq!(state, GrantState::Failed, "{message}");
        assert!(message.contains(error), "{message}");
        assert!(!message.contains("check before"), "{message}");
    }
}

#[tokio::test]
async fn a_write_a_proxy_throttled_stays_unknown() {
    let (message, state) = throttled("ex_busy_proxy", "slow down").await;
    assert_eq!(state, GrantState::Started, "{message}");
    assert_eq!(message.matches("check before").count(), 1, "{message}");
}

// The token is read at each connect, so one swapped while a call waits is the one its approval
// would run with.

/// Long enough for every step below to finish well before the wait ends.
const LONG_WAIT: Duration = Duration::from_secs(30);

fn waiting(wait: Duration) -> impl FnOnce(McpOptions) -> McpOptions {
    move |o| {
        o.approval_wait(wait)
            .approval_poll(Duration::from_millis(20))
    }
}

/// Starts `execute` of `sql` and gives the id of the request it files and waits on.
async fn filed(mcp: &TestServer, sql: &str) -> (RequestHandle<RoleClient>, String) {
    let call = mcp.start_call("execute", lq(sql)).await;
    let id = within("the filing", async {
        loop {
            if let Some(request) = mcp.approvals().pending().first() {
                return request.id().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    (call, id)
}

/// What a started call answered, which must be an error.
async fn failed(call: RequestHandle<RoleClient>) -> Value {
    let answer = within("the call", call.await_response()).await;
    let Ok(ServerResult::CallToolResult(r)) = answer else {
        panic!("not a tool result: {answer:?}");
    };
    assert_eq!(r.is_error, Some(true), "succeeded: {}", text(&r));
    unfence(&text(&r)).1["error"].clone()
}

/// An unspent approval of `sql`, which deletes one of `table`'s two rows, still runs it once.
async fn runs_exactly_once(mcp: &TestServer, id: &str, table: &str, sql: &str) {
    assert!(grant_file(mcp, id).exists(), "the grant is unspent");
    assert_eq!(rows(mcp, table).await, "2", "nothing ran yet");
    let out = answered(mcp, "execute", sql).await;
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(rows(mcp, table).await, "1", "it ran once");
    let state = mcp.approvals().grant_state(id);
    assert_eq!(state, GrantState::Ran, "that run spent the grant");
}

#[tokio::test]
async fn a_token_that_cannot_write_mid_wait_leaves_the_approval_unspent() {
    let server = libsql_server().await;
    let writing = server.mint(&json!({}));
    for (table, swapped, code) in [
        (
            "ex_mid_ro",
            server.mint(&json!({"a": "ro"})),
            "read_only_connection",
        ),
        ("ex_mid_bad", format!("{writing}x"), "connect"),
    ] {
        seed(&server, table).await;
        let token = Arc::new(Mutex::new(writing.clone()));
        let mcp = with_token(&server, &token, waiting(LONG_WAIT)).await;
        let sql = format!("DELETE FROM {table} WHERE a = 1");
        let (call, id) = filed(&mcp, &sql).await;
        token.lock().unwrap().clone_from(&swapped);
        mcp.approvals().decide(&id, Decision::Approve).unwrap();
        let e = failed(call).await;
        assert_eq!(e["code"], code, "{e}");
        assert_eq!(e["request_id"], id.as_str(), "{e}");
        let message = e["message"].as_str().unwrap();
        assert!(
            message.contains("nothing ran") && message.contains("unspent"),
            "{message}"
        );
        assert!(!message.contains(&swapped), "the token is told");
        token.lock().unwrap().clone_from(&writing);
        runs_exactly_once(&mcp, &id, table, &sql).await;
    }
}

#[tokio::test]
async fn a_denial_is_told_as_one_whatever_the_token_became() {
    let server = libsql_server().await;
    seed(&server, "ex_mid_deny").await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = with_token(&server, &token, waiting(LONG_WAIT)).await;
    let (call, id) = filed(&mcp, "DELETE FROM ex_mid_deny").await;
    *token.lock().unwrap() = server.mint(&json!({"a": "ro"}));
    mcp.approvals()
        .decide_with_reason(&id, Decision::Deny, Some("keep them"))
        .unwrap();
    let e = failed(call).await;
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["reason"], "keep them", "{e}");
}

#[tokio::test]
async fn a_token_made_read_only_after_the_claim_sends_nothing_and_records_it() {
    let server = libsql_server().await;
    seed(&server, "ex_claimed").await;
    let sent = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&sent);
    let front = LibsqlFront::start(&server, move |call| {
        if call.runs("DELETE FROM ex_claimed") {
            seen.store(true, Ordering::SeqCst);
        }
        call.pass()
    })
    .await;
    // Once the grant is approved, its file goes only when the call claims it.
    let grant = Arc::new(Mutex::new(None::<std::path::PathBuf>));
    let (writing, reading) = (server.mint(&json!({})), server.mint(&json!({"a": "ro"})));
    let approved = Arc::clone(&grant);
    let unused = Arc::new(Mutex::new(String::new()));
    let mcp = through(&server, &front, &unused, move |o| {
        waiting(LONG_WAIT)(o).env_lookup(move |v| {
            let grant = approved.lock().unwrap();
            let claimed = grant.as_ref().is_some_and(|file| !file.exists());
            let token = if claimed { &reading } else { &writing };
            (v == LIBSQL_SECRET_VAR).then(|| token.clone())
        })
    })
    .await;
    let (call, id) = filed(&mcp, "DELETE FROM ex_claimed WHERE a = 1").await;
    {
        // Held over the decision, so no connect finds the grant not made yet and calls it claimed.
        let mut grant = grant.lock().unwrap();
        mcp.approvals().decide(&id, Decision::Approve).unwrap();
        *grant = Some(grant_file(&mcp, &id));
    }
    let e = failed(call).await;
    assert_eq!(e["code"], "not_run", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("is spent") && message.contains("is read-only"),
        "{message}"
    );
    assert!(!message.contains("may or may not"), "{message}");
    assert_eq!(mcp.approvals().grant_state(&id), GrantState::NotRun);
    assert!(!sent.load(Ordering::SeqCst), "the statement was sent");
    assert_eq!(rows(&mcp, "ex_claimed").await, "2");
}

#[tokio::test]
async fn a_cancel_while_the_statement_is_described_is_recorded_as_not_run() {
    const SQL: &str = "DELETE FROM ex_described WHERE a = 1";
    let server = libsql_server().await;
    seed(&server, "ex_described").await;
    let (holding, hold) = watch::channel(false);
    let (count, mut held) = watch::channel(0);
    let front = LibsqlFront::start(&server, move |call| {
        let (mut hold, count) = (hold.clone(), count.clone());
        async move {
            if *hold.borrow() && call.describes(SQL) {
                count.send_modify(|n| *n += 1);
                let _ = hold.wait_for(|holding| !holding).await;
            }
            call.pass().await;
        }
    })
    .await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(&server, &front, &token, waiting(LONG_WAIT)).await;
    let (call, id) = filed(&mcp, SQL).await;
    // The classification described it before the filing, so this holds only the run's describe.
    holding.send_replace(true);
    mcp.approvals().decide(&id, Decision::Approve).unwrap();
    within("the describe", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    call.cancel(None).await.expect("cancel sent");
    let outcome = within("the record", mcp.recorded(SQL)).await;
    assert_eq!(outcome, HistoryOutcome::Cancelled);
    assert_eq!(mcp.approvals().grant_state(&id), GrantState::NotRun);
    holding.send_replace(false);
    assert_eq!(rows(&mcp, "ex_described").await, "2", "the write ran");
}

/// A server whose requests are held unanswered while `holding`, each counted in `held`.
async fn holding_front(
    server: &LibsqlServer,
) -> (LibsqlFront, watch::Sender<bool>, watch::Receiver<u32>) {
    let (holding, hold) = watch::channel(false);
    let (count, held) = watch::channel(0);
    let front = LibsqlFront::start(server, move |call| {
        let (mut hold, count) = (hold.clone(), count.clone());
        async move {
            if *hold.borrow() {
                count.send_modify(|n| *n += 1);
                let _ = hold.wait_for(|holding| !holding).await;
            }
            call.pass().await;
        }
    })
    .await;
    (front, holding, held)
}

#[tokio::test]
async fn a_token_check_that_hangs_ends_with_the_wait_and_spends_nothing() {
    let server = libsql_server().await;
    seed(&server, "ex_hang").await;
    let (front, holding, mut held) = holding_front(&server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let wait = Duration::from_secs(4);
    let mcp = through(&server, &front, &token, waiting(wait)).await;
    let sql = "DELETE FROM ex_hang WHERE a = 1";
    let started = Instant::now();
    let (call, id) = filed(&mcp, sql).await;
    holding.send_replace(true);
    mcp.approvals().decide(&id, Decision::Approve).unwrap();
    within("the check", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    let e = failed(call).await;
    // Connecting has 30 s of its own, so an answer well before that is the wait's end.
    assert!(started.elapsed() < Duration::from_secs(15), "{e}");
    assert_eq!(e["code"], "timeout", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.contains("nothing ran") && message.contains("unspent"),
        "{message}"
    );
    assert!(!message.contains("did not answer request"), "{message}");
    holding.send_replace(false);
    runs_exactly_once(&mcp, &id, "ex_hang", sql).await;
}

#[tokio::test]
async fn a_cancel_during_the_token_check_claims_nothing() {
    let server = libsql_server().await;
    seed(&server, "ex_stop").await;
    let (front, holding, mut held) = holding_front(&server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(&server, &front, &token, waiting(LONG_WAIT)).await;
    let sql = "DELETE FROM ex_stop WHERE a = 1";
    let (call, id) = filed(&mcp, sql).await;
    holding.send_replace(true);
    mcp.approvals().decide(&id, Decision::Approve).unwrap();
    within("the check", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    call.cancel(None).await.expect("cancel sent");
    // The call removes its marker as it ends, long before the check could time out.
    let left = async {
        while mcp.approvals().live_waiters(&id) > 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), left)
        .await
        .expect("the cancel ends the check");
    // The state the cancel's text goes by; a client never hears the answer to what it cancelled.
    let state = mcp.approvals().grant_state(&id);
    assert_eq!(state, GrantState::Waiting, "the approval stays");
    holding.send_replace(false);
    runs_exactly_once(&mcp, &id, "ex_stop", sql).await;
}

/// The workspace text `text` with `setting` added to its libSQL connection.
fn with_setting(text: &str, setting: &str) -> String {
    let engine = "engine = \"libsql\"";
    let edited = text.replace(engine, &format!("{engine}\n{setting}"));
    assert_ne!(edited, text, "the setting is added");
    edited
}

fn edit_workspace(mcp: &TestServer, edit: impl FnOnce(&str) -> String) {
    let toml = mcp.root().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(&toml, edit(&text)).unwrap();
}

const READ_ONLY: &str = "read_only = true";
const TIMEOUT: &str = "statement_timeout = \"5s\"";
/// The workspace with `lq` on another engine.
const ON_SQLITE: &str = "dbento = 1\n[connections.lq]\nengine = \"sqlite\"\npath = \"moved.db\"\n";

/// Approves a waiting DELETE of one of `table`'s two rows, edits the workspace while its token
/// check is held, then lets the check answer. Gives the call's error and the request.
async fn changed_during_the_check(
    server: &LibsqlServer,
    table: &str,
    edit: impl FnOnce(&str) -> String,
) -> (TestServer, Value, String) {
    seed(server, table).await;
    let (front, holding, mut held) = holding_front(server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(server, &front, &token, waiting(LONG_WAIT)).await;
    let (call, id) = filed(&mcp, &format!("DELETE FROM {table} WHERE a = 1")).await;
    holding.send_replace(true);
    mcp.approvals().decide(&id, Decision::Approve).unwrap();
    within("the check", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    edit_workspace(&mcp, edit);
    holding.send_replace(false);
    let e = failed(call).await;
    assert_eq!(rows_on(server, table).await, "2", "nothing is written: {e}");
    assert!(grant_file(&mcp, &id).exists(), "the grant is unspent: {e}");
    (mcp, e, id)
}

#[tokio::test]
async fn a_connection_made_read_only_during_the_token_check_runs_nothing() {
    let server = libsql_server().await;
    let (mcp, e, _) =
        changed_during_the_check(&server, "ex_late_ro", |text| with_setting(text, READ_ONLY)).await;
    assert_eq!(e["code"], "read_only_connection", "{e}");
    assert!(mcp.approvals().pending().is_empty(), "nothing is filed");
}

#[tokio::test]
async fn a_target_changed_during_the_token_check_files_a_new_request() {
    let server = libsql_server().await;
    let edit = |text: &str| with_setting(text, TIMEOUT);
    let (mcp, e, old) = changed_during_the_check(&server, "ex_late_target", edit).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let pending = mcp.approvals().pending();
    assert_eq!(pending.len(), 1, "the call is refiled");
    assert_eq!(e["request_id"], pending[0].id(), "{e}");
    assert_ne!(pending[0].id(), old, "for the new target");
}

/// The answer of a call whose connection changed with no approval to carry over: nothing is filed
/// for the new target, since the statement was read for what the connection was before.
fn assert_filed_nothing(mcp: &TestServer, e: &Value, target: &str) {
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert!(e.get("request_id").is_none(), "{e}");
    let message = e["message"].as_str().unwrap();
    for part in [
        "no request was filed for the connection as it is now",
        "ran nothing",
        "\"lq\"",
        target,
    ] {
        assert!(message.contains(part), "{part} missing: {message}");
    }
    assert!(mcp.approvals().pending().is_empty(), "filed: {e}");
}

#[tokio::test]
async fn an_engine_changed_during_the_token_check_files_nothing() {
    let server = libsql_server().await;
    let edit = |_: &str| ON_SQLITE.to_owned();
    let (mcp, e, _) = changed_during_the_check(&server, "ex_late_engine", edit).await;
    assert_filed_nothing(&mcp, &e, "moved.db");
    // This call did file one, for the connection as it was.
    let message = e["message"].as_str().unwrap();
    assert!(!message.contains("filed no request"), "{message}");
}

/// Approves a waiting DELETE and, while its token check is held, uses the approval as an identical
/// call that recorded `outcome`. With an `edit` the workspace changes and the check is let go, else
/// it is held until the `wait` ends. Gives the call's error, which must not call the approval
/// unspent.
async fn used_during_the_check(
    table: &str,
    wait: Duration,
    outcome: Option<RunOutcome>,
    edit: Option<fn(&str) -> String>,
) -> Value {
    let server = libsql_server().await;
    seed(&server, table).await;
    let (front, holding, mut held) = holding_front(&server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(&server, &front, &token, waiting(wait)).await;
    let (call, id) = filed(&mcp, &format!("DELETE FROM {table} WHERE a = 1")).await;
    holding.send_replace(true);
    let store = mcp.approvals();
    store.decide(&id, Decision::Approve).unwrap();
    within("the check", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    let (_, _, ticket) = store.claim_run(&id).unwrap();
    let ticket = ticket.expect("the test used the approval");
    if let Some(outcome) = outcome {
        store.record_run(&ticket, outcome).unwrap();
    }
    if let Some(edit) = edit {
        edit_workspace(&mcp, edit);
        holding.send_replace(false);
    }
    let e = failed(call).await;
    let message = e["message"].as_str().unwrap();
    let used = format!("Another identical call used the approval of request {id}");
    assert!(message.contains(&used), "{message}");
    for wrong in ["unspent", "retry the identical call"] {
        assert!(!message.contains(wrong), "{wrong}: {message}");
    }
    assert!(mcp.approvals().pending().is_empty(), "filed: {e}");
    e
}

const RAN: &str = "and ran the statement. Do not retry";
const UNSURE: &str = "whether its statement ran is not known. Check the data before retrying";

#[tokio::test]
async fn a_check_that_times_out_tells_of_an_approval_used_meanwhile() {
    let wait = Duration::from_secs(4);
    for (table, outcome, says) in [
        ("ex_twin_ran", Some(RunOutcome::Ran), RAN),
        ("ex_twin_unsure", None, UNSURE),
    ] {
        let e = used_during_the_check(table, wait, outcome, None).await;
        assert_eq!(e["code"], "timeout", "{e}");
        assert!(e["message"].as_str().unwrap().contains(says), "{e}");
    }
}

#[tokio::test]
async fn a_changed_connection_tells_of_an_approval_used_meanwhile() {
    for (table, outcome, says) in [
        ("ex_twin_moved", Some(RunOutcome::Ran), RAN),
        ("ex_twin_moved_unsure", None, UNSURE),
    ] {
        let edit: fn(&str) -> String = |text| with_setting(text, TIMEOUT);
        let e = used_during_the_check(table, LONG_WAIT, outcome, Some(edit)).await;
        assert_eq!(e["code"], "connection_changed", "{e}");
        assert!(e["message"].as_str().unwrap().contains(says), "{e}");
    }
}

/// While the token check is held, an identical call uses the approval and the call is denied when
/// asked again. The check then fails, but the user's answer is the denial.
#[tokio::test]
async fn a_failed_check_tells_of_a_denial_given_meanwhile() {
    let server = libsql_server().await;
    for (table, told) in [("ex_twin_denied", false), ("ex_twin_denied_told", true)] {
        seed(&server, table).await;
        let (front, holding, mut held) = holding_front(&server).await;
        let token = Arc::new(Mutex::new(server.mint(&json!({}))));
        let wait = Duration::from_secs(4);
        let mcp = through(&server, &front, &token, waiting(wait)).await;
        let (call, id) = filed(&mcp, &format!("DELETE FROM {table} WHERE a = 1")).await;
        let store = mcp.approvals();
        let request = store.pending().remove(0);
        holding.send_replace(true);
        store.decide(&id, Decision::Approve).unwrap();
        within("the check", held.wait_for(|n| *n > 0))
            .await
            .unwrap();
        let (claim, _) = store.claim_with_reason(&id).unwrap();
        assert_eq!(claim, Claim::Granted, "the test used the approval");
        store
            .request(&request.with_time(SystemTime::now()))
            .unwrap();
        store
            .decide_with_reason(&id, Decision::Deny, Some("keep them"))
            .unwrap();
        if told {
            assert_eq!(store.claim(&id).unwrap(), Claim::Denied);
        }
        let e = failed(call).await;
        assert_eq!(e["code"], "denied", "told {told}: {e}");
        assert_eq!(e["reason"], "keep them", "told {told}: {e}");
        assert_eq!(e["request_id"], id.as_str(), "told {told}: {e}");
        let says = format!(
            "the user denied request {id}: keep them; do not retry it unchanged. This call ran \
             nothing, but an identical call was approved before that denial and may have run the \
             statement: check the data."
        );
        assert_eq!(e["message"], says, "told {told}");
        assert!(store.pending().is_empty(), "filed: {e}");
    }
}

/// The record of a denial can fail to be written. The denial itself is still there, so the token
/// is not asked about first.
#[tokio::test]
async fn a_denial_without_its_record_is_told_with_no_token_check() {
    let server = libsql_server().await;
    seed(&server, "ex_deny_bare").await;
    let (front, holding, held) = holding_front(&server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let wait = Duration::from_secs(4);
    let mcp = through(&server, &front, &token, waiting(wait)).await;
    let (call, id) = filed(&mcp, "DELETE FROM ex_deny_bare").await;
    holding.send_replace(true);
    // A folder in its place makes writing the record fail.
    let record = mcp.approvals_dir().join("decided");
    std::fs::create_dir(record.join(format!("{id}.json"))).unwrap();
    mcp.approvals()
        .decide_with_reason(&id, Decision::Deny, Some("keep them"))
        .unwrap();
    let e = failed(call).await;
    assert_eq!(e["code"], "denied", "{e}");
    assert_eq!(e["reason"], "keep them", "{e}");
    assert_eq!(*held.borrow(), 0, "the server was asked: {e}");
}

/// Calls a DELETE of one of `table`'s two rows, answered with `decision` beforehand, and edits the
/// workspace while the server is asked what the statement does. Gives the call's error and the
/// request answered before, if any.
async fn changed_while_classified(
    server: &LibsqlServer,
    table: &str,
    decision: Option<Decision>,
    edit: impl FnOnce(&str) -> String,
) -> (TestServer, Value, Option<String>) {
    seed(server, table).await;
    let (front, holding, mut held) = holding_front(server).await;
    let token = Arc::new(Mutex::new(server.mint(&json!({}))));
    let mcp = through(server, &front, &token, |o| o).await;
    let sql = format!("DELETE FROM {table} WHERE a = 1");
    let id = match decision {
        Some(decision) => Some(decided(&mcp, &sql, decision).await),
        None => None,
    };
    holding.send_replace(true);
    let call = mcp.start_call("execute", lq(&sql)).await;
    within("the classification", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    edit_workspace(&mcp, edit);
    holding.send_replace(false);
    let e = failed(call).await;
    assert_eq!(rows_on(server, table).await, "2", "nothing is written: {e}");
    if let Some(id) = id.as_ref().filter(|_| decision == Some(Decision::Approve)) {
        assert!(grant_file(&mcp, id).exists(), "the grant is unspent: {e}");
    }
    (mcp, e, id)
}

#[tokio::test]
async fn an_approval_is_not_used_on_a_connection_made_read_only_meanwhile() {
    let server = libsql_server().await;
    let edit = |text: &str| with_setting(text, READ_ONLY);
    let approve = Some(Decision::Approve);
    let (mcp, e, _) = changed_while_classified(&server, "ex_mean_ro", approve, edit).await;
    assert_eq!(e["code"], "read_only_connection", "{e}");
    assert!(mcp.approvals().pending().is_empty(), "nothing is filed");
}

#[tokio::test]
async fn an_approval_is_not_used_on_a_target_changed_meanwhile() {
    let server = libsql_server().await;
    let edit = |text: &str| with_setting(text, TIMEOUT);
    let approve = Some(Decision::Approve);
    let (mcp, e, old) = changed_while_classified(&server, "ex_mean_target", approve, edit).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let pending = mcp.approvals().pending();
    assert_eq!(pending.len(), 1, "the call is refiled");
    assert_eq!(e["request_id"], pending[0].id(), "{e}");
    assert_ne!(Some(pending[0].id()), old.as_deref(), "for the new target");
}

#[tokio::test]
async fn an_approval_is_not_carried_to_an_engine_changed_meanwhile() {
    let server = libsql_server().await;
    let edit = |_: &str| ON_SQLITE.to_owned();
    let approve = Some(Decision::Approve);
    let (mcp, e, _) = changed_while_classified(&server, "ex_mean_engine", approve, edit).await;
    assert_filed_nothing(&mcp, &e, "moved.db");
}

#[tokio::test]
async fn a_call_with_no_approval_files_nothing_for_a_target_changed_meanwhile() {
    let server = libsql_server().await;
    let edit = |text: &str| with_setting(text, TIMEOUT);
    let (mcp, e, _) = changed_while_classified(&server, "ex_mean_none", None, edit).await;
    let host = server.url().trim_start_matches("http://");
    let host = host.split(':').next().unwrap();
    assert_filed_nothing(&mcp, &e, host);
}

#[tokio::test]
async fn a_denial_stays_one_on_a_target_changed_meanwhile() {
    let server = libsql_server().await;
    let edit = |text: &str| with_setting(text, TIMEOUT);
    let deny = Some(Decision::Deny);
    let (mcp, e, id) = changed_while_classified(&server, "ex_mean_deny", deny, edit).await;
    assert_eq!(e["code"], "connection_changed", "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(message.contains("the user denied request"), "{message}");
    assert_eq!(e["request_id"].as_str(), id.as_deref(), "{e}");
    assert!(mcp.approvals().pending().is_empty(), "nothing is filed");
    let answered = mcp.approvals().answered(&id.unwrap()).unwrap();
    assert!(answered, "the denial is still there to be told");
}

/// Approves a waiting DELETE of one of `table`'s two rows and adds `setting` to its connection once
/// the call has claimed the approval, while its session opens.
async fn changed_after_the_claim(table: &str, setting: &'static str) -> String {
    let server = libsql_server().await;
    seed(&server, table).await;
    let sent = Arc::new(AtomicBool::new(false));
    let (seen, delete) = (Arc::clone(&sent), format!("DELETE FROM {table}"));
    let front = LibsqlFront::start(&server, move |call| {
        if call.runs(&delete) {
            seen.store(true, Ordering::SeqCst);
        }
        call.pass()
    })
    .await;
    // The session's token is looked up after the claim, which takes the grant's file away.
    let files = Arc::new(Mutex::new(None::<[std::path::PathBuf; 2]>));
    let (armed, writing) = (Arc::clone(&files), server.mint(&json!({})));
    let unused = Arc::new(Mutex::new(String::new()));
    let mcp = through(&server, &front, &unused, move |o| {
        waiting(LONG_WAIT)(o).env_lookup(move |v| {
            let mut files = armed.lock().unwrap();
            if let Some([_, toml]) = files.take_if(|[grant, _]| !grant.exists()) {
                let text = std::fs::read_to_string(&toml).unwrap();
                std::fs::write(&toml, with_setting(&text, setting)).unwrap();
            }
            (v == LIBSQL_SECRET_VAR).then(|| writing.clone())
        })
    })
    .await;
    let (call, id) = filed(&mcp, &format!("DELETE FROM {table} WHERE a = 1")).await;
    {
        // Held over the decision, so no connect finds the grant not made yet and calls it claimed.
        let mut files = files.lock().unwrap();
        mcp.approvals().decide(&id, Decision::Approve).unwrap();
        *files = Some([grant_file(&mcp, &id), mcp.root().join("dbento.toml")]);
    }
    let e = failed(call).await;
    assert!(files.lock().unwrap().is_none(), "the workspace was edited");
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["request_id"], id.as_str(), "{e}");
    assert_eq!(
        mcp.approvals().grant_state(&id),
        GrantState::NotRun,
        "it is recorded so"
    );
    assert!(!sent.load(Ordering::SeqCst), "the statement was sent");
    assert_eq!(rows_on(&server, table).await, "2", "the write ran");
    let message = e["message"].as_str().unwrap().to_owned();
    assert!(message.contains("is spent"), "{message}");
    message
}

#[tokio::test]
async fn a_connection_made_read_only_after_the_claim_is_sent_nothing() {
    let message = changed_after_the_claim("ex_after_ro", READ_ONLY).await;
    assert!(message.contains("is read-only"), "{message}");
    assert!(!message.contains("retry"), "{message}");
}

#[tokio::test]
async fn a_target_changed_after_the_claim_is_sent_nothing() {
    let message = changed_after_the_claim("ex_after_target", TIMEOUT).await;
    assert!(message.contains("changed"), "{message}");
}

/// Approves a waiting call of `table` whose token check the server then holds, for a client that
/// records progress every 100 ms. Gives the call's result once `release` let the check answer, or
/// once `wait` is over, and the notes about the check.
async fn notes_while_checking(
    table: &str,
    wait: Duration,
    release: bool,
) -> (CallToolResult, Vec<ProgressNotificationParam>) {
    let server = libsql_server().await;
    seed(&server, table).await;
    let (front, holding, mut held) = holding_front(&server).await;
    let (ws, state) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let toml = format!("dbento = 1\n{}", front.connection_toml(&server, "lq"));
    std::fs::write(ws.path().join("dbento.toml"), toml).unwrap();
    let token = server.mint(&json!({}));
    let options = waiting(wait)(McpOptions::new(ws.path()))
        .approvals_dir(state.path().join("approvals"))
        .env_targets(Arc::new(dbento_core::MemoryEnvTargets::new()))
        .env_lookup(move |v| (v == LIBSQL_SECRET_VAR).then(|| token.clone()))
        .approval_progress(Duration::from_millis(100));
    let recorder = Recorder::default();
    let client = recorder.clone().serve(piped(options)).await.unwrap();
    let peer = client.peer().clone();
    let Value::Object(args) = lq(&format!("DELETE FROM {table} WHERE a = 1")) else {
        unreachable!()
    };
    let call = tokio::spawn(async move {
        peer.call_tool(CallToolRequestParams::new("execute".to_owned()).with_arguments(args))
            .await
    });
    let store = ApprovalStore::open(&state.path().join("approvals")).unwrap();
    let id = filed_in(&store).await;
    holding.send_replace(true);
    store.decide(&id, Decision::Approve).unwrap();
    within("the check", held.wait_for(|n| *n > 0))
        .await
        .unwrap();
    let text = format!("checking that the connection can still write, for request {id}");
    let checking = || {
        let notes = recorder.notes();
        notes
            .into_iter()
            .filter(|n| n.message.as_deref() == Some(text.as_str()))
            .collect::<Vec<_>>()
    };
    until("two notes during the check", || checking().len() >= 2).await;
    if release {
        holding.send_replace(false);
    }
    let result = within("the call", call).await.unwrap().expect("tools/call");
    // rmcp hands each note to a task of its own, so the last ones may land after the answer.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let settled = recorder.notes().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    let notes = recorder.notes();
    assert_eq!(notes.len(), settled, "progress after the answer");
    // The delete can last long enough for a note of its own, which counts towards no end.
    let about = running(&id);
    for n in notes
        .iter()
        .filter(|n| n.message.as_deref() != Some(about.as_str()))
    {
        assert_eq!(n.total, Some(wait.as_secs_f64()), "the total is the wait");
        assert!(
            n.progress <= wait.as_secs_f64(),
            "{} of {wait:?}",
            n.progress
        );
    }
    holding.send_replace(false);
    client.cancel().await.unwrap();
    (result, checking())
}

#[tokio::test]
async fn progress_goes_on_while_the_token_is_checked() {
    let (result, notes) = notes_while_checking("ex_note", LONG_WAIT, true).await;
    assert_ne!(result.is_error, Some(true), "{}", text(&result));
    assert!(notes.len() >= 2);
}

#[tokio::test]
async fn progress_during_the_check_never_passes_the_wait() {
    let (result, notes) = notes_while_checking("ex_note_end", Duration::from_secs(3), false).await;
    let e = &unfence(&text(&result)).1["error"];
    assert_eq!(e["code"], "timeout", "{e}");
    assert!(notes.len() >= 2);
}

/// A statement that `query` refuses and `execute` does not take for a write.
#[tokio::test]
async fn what_neither_tool_runs_is_not_sent_in_a_circle() {
    let server = libsql_server().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    for (sql, attaches) in [
        ("ATTACH ':memory:' AS x", true),
        ("DETACH x", true),
        ("PRAGMA user_version", false),
    ] {
        let e = refused(&mcp, "query", sql).await;
        assert_eq!(e["code"], "read_only", "{sql}: {e}");
        assert_dead_end(&e, "query", false);
        let e = refused(&mcp, "execute", sql).await;
        assert_eq!(e["code"], "not_a_write", "{sql}: {e}");
        assert_dead_end(&e, "execute", attaches);
    }
    assert!(mcp.approvals().pending().is_empty());
}

#[tokio::test]
async fn a_temporary_object_is_refused_and_one_that_a_query_fills_is_asked_for() {
    let server = libsql_server().await;
    let mcp = TestServer::libsql(&server, json!({}), "").await;
    for (sql, what) in [
        ("CREATE TEMP TABLE ex_temp(a)", "CREATE TEMP TABLE"),
        ("CREATE TEMP VIEW ex_temp AS SELECT 1", "CREATE TEMP VIEW"),
        ("CREATE VIEW temp.ex_temp AS SELECT 1", "CREATE TEMP VIEW"),
    ] {
        let refused = crate::query::assert_only_temporary(&mcp, "lq", sql, what);
        within(sql, refused).await;
    }
    let sql = "CREATE TEMP TABLE ex_temp AS SELECT 1 AS a";
    let e = refused(&mcp, "execute", sql).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    assert_eq!(mcp.approvals().pending().len(), 1);
}
