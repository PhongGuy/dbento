//! The MCP tools on a DuckDB connection: reads on the locked instance with the server's
//! timeout, and an approved write through the classify-then-write sequence.
#![cfg(feature = "duckdb")]
use crate::common::TestServer;
use std::time::Duration;

use dbento_core::{Decision, GrantState, HistoryOutcome, Unguarded, Writes};
use serde_json::{Value, json};

const DUCK_TOML: &str =
    "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"data/app.duckdb\"\n";

fn q(sql: &str) -> Value {
    json!({"connection": "duck", "sql": sql})
}

/// A server on a workspace whose `duck` file is built by running `setup` with the duckdb
/// crate (DuckDB rejects an empty file).
async fn duck_server(setup: &str) -> TestServer {
    let server = TestServer::start(DUCK_TOML).await;
    std::fs::create_dir(server.root().join("data")).unwrap();
    dbento_testkit::duckdb_file(&server.root().join("data/app.duckdb"), setup);
    server
}

#[tokio::test]
async fn the_tool_descriptions_name_duckdb() {
    let server = duck_server("SELECT 1").await;
    let tools = server.tools().await;
    let description = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.description.as_deref())
            .unwrap_or_default()
            .to_owned()
    };
    assert!(description("list_connections").contains("duckdb"));
    assert!(description("list_schemas").contains("DuckDB"));
    assert!(description("explain").contains("DuckDB"));
    let e = server.err("explain", q("SELECT 1")).await;
    assert_eq!(e["code"], "unsupported", "{e}");
}

#[tokio::test]
async fn an_approved_write_then_reads_on_the_locked_instance() {
    let server = duck_server("CREATE TABLE t(a INTEGER PRIMARY KEY, l INTEGER[])").await;
    // execute classifies on a locked session, which must close before the writable one opens.
    let insert = "INSERT INTO t VALUES (1, [1, 2]), (2, NULL)";
    server.decided("duck", insert, Decision::Approve).await;
    let out = server.ok("execute", q(insert)).await;
    assert_eq!(out["rows_affected"], 2, "{out}");
    let listed = server.ok("list_connections", json!({})).await;
    assert_eq!(listed["connections"][0]["engine"], "duckdb", "{listed}");
    let out = server.ok("query", q("SELECT a, l FROM t ORDER BY a")).await;
    assert_eq!(out["rows"], json!([["1", "[1, 2]"], ["2", null]]), "{out}");
    assert_eq!(
        server
            .ok("list_schemas", json!({"connection": "duck"}))
            .await,
        json!({"schemas": [{"name": "main"}]})
    );
    assert_eq!(
        server
            .ok(
                "list_tables",
                json!({"connection": "duck", "schema": "main"})
            )
            .await,
        json!({"tables": [{"name": "t", "kind": "table"}], "truncated": false})
    );
    assert_eq!(
        server
            .ok(
                "describe_table",
                json!({"connection": "duck", "schema": "main", "table": "t"})
            )
            .await,
        json!({"columns": [
            {"name": "a", "type": "INTEGER", "nullable": false, "primary_key": 1, "default": null, "inferred": false},
            {"name": "l", "type": "INTEGER[]", "nullable": true, "primary_key": null, "default": null, "inferred": false}
        ]})
    );
}

#[tokio::test]
async fn a_query_cannot_write_or_reach_files() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    // An absolute path under the server root: a relative one resolves against the cwd.
    let out = server.root().join("out.csv");
    for sql in [
        "INSERT INTO t VALUES (1)".to_owned(),
        format!("COPY t TO '{}'", out.display()),
        "SET GLOBAL threads = 1".to_owned(),
    ] {
        let e = server.err("query", q(&sql)).await;
        assert_eq!(e["code"], "read_only", "{sql}: {e}");
    }
    assert!(!out.exists());
}

/// DuckDB's crate runs all but the last statement of a text while preparing it, so a text
/// only DuckDB can read must be counted as DuckDB counts it.
#[tokio::test]
async fn several_statements_only_duckdb_can_read_are_refused_by_every_tool() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    for sql in [
        "SELECT 1a; PRAGMA threads=2; SELECT 1",
        "SELECT 1a; INSERT INTO t VALUES (1)",
        "SELECT 1 AS `'`; PRAGMA threads=2; SELECT 2 AS `'`",
    ] {
        for tool in ["query", "execute", "export"] {
            let e = server.err(tool, q(sql)).await;
            assert_eq!(e["code"], "one_statement", "{tool} {sql}: {e}");
        }
    }
    // One statement with a semicolon in its backticks is still one.
    let out = server.ok("query", q("SELECT 2 AS `;`")).await;
    assert_eq!(out["rows"], json!([["2"]]), "{out}");
}

const THREE_ROWS: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2), (3)";

/// Each deletes every row of `t`, and Postgres reads all but the first otherwise or not at all.
const DELETES: [&str; 5] = [
    "DELETE FROM t",
    "DELETE\u{a0}FROM t",
    "\u{feff}DELETE FROM t",
    "DELETE FROM t RETURNING 1a",
    "WITH x AS (SELECT 1a) DELETE FROM t",
];

/// Deletes that look like reads to all but DuckDB.
const HIDDEN: [&str; 2] = [
    "EXPLAIN\u{a0}ANALYZE DELETE FROM t",
    "/* /* */ SELECT */ DELETE FROM t RETURNING [1]",
];

/// A bound on everything one text goes through, far past what it takes.
async fn within(sql: &str, work: impl Future<Output = ()>) {
    tokio::time::timeout(Duration::from_secs(60), work)
        .await
        .unwrap_or_else(|_| panic!("{sql:?} never ended"));
}

async fn rows_left(server: &TestServer) -> Value {
    server.ok("query", q("SELECT count(*) FROM t")).await["rows"][0][0].clone()
}

#[tokio::test]
async fn a_delete_only_duckdb_can_read_runs_once_and_only_when_approved() {
    for sql in DELETES.into_iter().chain(HIDDEN) {
        within(sql, async {
            let server = duck_server(THREE_ROWS).await;
            let e = server.err("execute", q(sql)).await;
            assert_eq!(e["code"], "approval_required", "{sql:?}: {e}");
            assert_eq!(rows_left(&server).await, "3", "{sql:?}");

            let filed = server.approvals().pending();
            assert_eq!(filed.len(), 1, "{sql:?}");
            assert_eq!(filed[0].sql(), sql);
            assert_ne!(filed[0].writes(), Writes::No, "{sql:?}");
            if HIDDEN.contains(&sql) {
                assert_eq!(filed[0].writes(), Writes::Yes, "{sql:?}");
            }
            assert_eq!(
                filed[0].unguarded(),
                [Unguarded::DeleteWithoutWhere],
                "{sql:?}"
            );

            let id = e["request_id"].as_str().unwrap();
            server.approvals().decide(id, Decision::Approve).unwrap();
            server.ok("execute", q(sql)).await;
            assert_eq!(rows_left(&server).await, "0", "{sql:?}");
            let e = server.err("execute", q(sql)).await;
            assert_eq!(e["code"], "approval_required", "{sql:?}: {e}");
        })
        .await;
    }
}

#[tokio::test]
async fn a_hidden_delete_with_a_where_is_filed_as_a_write_without_a_warning() {
    let sql = "EXPLAIN\u{a0}ANALYZE DELETE FROM t WHERE a = 1";
    within(sql, async {
        let server = duck_server(THREE_ROWS).await;
        let e = server.err("execute", q(sql)).await;
        assert_eq!(e["code"], "approval_required", "{e}");
        let filed = server.approvals().pending();
        assert_eq!(filed[0].writes(), Writes::Yes);
        assert_eq!(filed[0].unguarded(), []);
        assert_eq!(rows_left(&server).await, "3");
    })
    .await;
}

#[tokio::test]
async fn an_approval_covers_no_text_that_differs_only_by_an_invisible_character() {
    let texts = &DELETES[..3];
    for approved in texts {
        within(approved, async {
            let server = duck_server(THREE_ROWS).await;
            server.decided("duck", approved, Decision::Approve).await;
            for other in texts.iter().filter(|t| *t != approved) {
                let e = server.err("execute", q(other)).await;
                assert_eq!(
                    e["code"], "approval_required",
                    "{approved:?} let {other:?}: {e}"
                );
                assert_eq!(rows_left(&server).await, "3", "{approved:?} ran {other:?}");
            }
            // The grant was not spent on the others.
            server.ok("execute", q(approved)).await;
            assert_eq!(rows_left(&server).await, "0", "{approved:?}");
        })
        .await;
    }
}

#[tokio::test]
async fn a_query_never_deletes_through_a_text_only_duckdb_can_read() {
    for sql in DELETES.into_iter().chain(HIDDEN) {
        within(sql, async {
            let server = duck_server(THREE_ROWS).await;
            let e = server.err("query", q(sql)).await;
            assert_eq!(e["code"], "read_only", "{sql:?}: {e}");
            assert_eq!(rows_left(&server).await, "3", "{sql:?}");
        })
        .await;
    }
}

#[tokio::test]
async fn execute_still_tells_control_and_reads_from_writes() {
    let sql = "\u{feff}COMMIT";
    within(sql, async {
        let server = duck_server(THREE_ROWS).await;
        for (sql, code) in [
            (sql, "transaction_control"),
            ("EXPLAIN ANALYZE COMMIT", "transaction_control"),
            ("SELECT 1", "not_a_write"),
        ] {
            let e = server.err("execute", q(sql)).await;
            assert_eq!(e["code"], code, "{sql:?}: {e}");
        }
        assert!(server.approvals().pending().is_empty());
    })
    .await;
}

/// What these do ends with the call's own instance, so an approval would be spent on nothing.
#[tokio::test]
async fn a_statement_that_ends_with_the_call_is_refused_before_anyone_is_asked() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    let other = server.root().join("other.duckdb");
    let attach = format!("ATTACH '{}' AS o", other.display());
    for (sql, keyword) in [
        (attach.as_str(), "ATTACH"),
        ("DETACH o", "DETACH"),
        ("USE memory", "USE"),
        ("LOAD json", "LOAD"),
        ("SET threads = 1", "SET"),
        ("SET GLOBAL threads = 1", "SET"),
        ("SET VARIABLE v = 1", "SET"),
        ("RESET threads", "RESET"),
        ("/* a /* b */ c */ SET threads = 1", "SET"),
        ("\u{a0}SET threads = 1", "SET"),
        ("; SET threads = 1", "SET"),
    ] {
        let e = server.err("execute", q(sql)).await;
        assert_eq!(e["code"], "not_a_write", "{sql:?}: {e}");
        let want = format!(
            "{keyword} is not available through MCP; the user can run it in the Dbento app"
        );
        assert_eq!(e["message"], want, "{sql:?}");
    }
    assert!(server.approvals().pending().is_empty());
    assert!(!other.exists(), "nothing was created");
    for sql in ["CHECKPOINT", "INSTALL json", "PRAGMA force_checkpoint"] {
        let e = server.err("execute", q(sql)).await;
        assert_eq!(e["code"], "approval_required", "{sql:?}: {e}");
    }
}

#[tokio::test]
async fn a_duckdb_setting_is_not_sent_in_a_circle() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    for sql in ["SET GLOBAL threads = 1", "RESET GLOBAL threads"] {
        let e = server.err("query", q(sql)).await;
        assert_eq!(e["code"], "read_only", "{sql}: {e}");
        crate::query::assert_dead_end(&e, "query", false);
    }
    // A write that lasts still points there.
    let e = server.err("query", q("INSERT INTO t VALUES (1)")).await;
    assert!(
        e["message"]
            .as_str()
            .unwrap()
            .contains("go through the `execute`"),
        "{e}"
    );
}

/// DuckDB applies the write and then the value it returns cannot be shown, so the call fails
/// though the row is saved, and no record may say otherwise.
#[tokio::test]
async fn an_applied_write_that_returns_an_unreadable_value_is_recorded_as_run() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    let sql = "INSERT INTO t VALUES (1) RETURNING TIMETZ '12:00:00+02'";
    let id = server.decided("duck", sql, Decision::Approve).await;
    let e = server.err("execute", q(sql)).await;
    let out = server.ok("query", q("SELECT a FROM t")).await;
    assert_eq!(out["rows"], json!([["1"]]), "the row is saved: {e}");
    assert_eq!(server.approvals().grant_state(&id), GrantState::Ran, "{e}");
    assert_eq!(e["code"], "unreadable", "{e}");
    let answer = e["message"].as_str().unwrap();
    assert!(answer.contains("changes were applied"), "{answer}");
    assert!(!answer.contains("may or may not"), "{answer}");
    let HistoryOutcome::Failed { message } = server.recorded(sql).await else {
        panic!("recorded as a success");
    };
    assert!(message.contains("changes were applied"), "{message}");
}

/// A VARIANT is refused before the insert runs, so this failure is a plain one.
#[tokio::test]
async fn a_write_refused_for_a_variant_before_it_runs_is_recorded_as_failed() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    let sql = "INSERT INTO t VALUES (1) RETURNING 1::VARIANT";
    let id = server.decided("duck", sql, Decision::Approve).await;
    let e = server.err("execute", q(sql)).await;
    assert_eq!(e["code"], "unsupported", "{e}");
    assert_eq!(server.approvals().grant_state(&id), GrantState::Failed);
    let out = server.ok("query", q("SELECT a FROM t")).await;
    assert_eq!(out["rows"], json!([]), "nothing is saved: {e}");
}

/// DuckDB saves this delete only once its rows are read to the end.
const RETURNED: &str = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
const MANY_ROWS: &str = "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(200000)";

#[tokio::test]
async fn an_approved_write_past_the_row_limit_is_kept_and_recorded_as_run() {
    within(RETURNED, async {
        let server = duck_server(MANY_ROWS).await;
        let id = server.decided("duck", RETURNED, Decision::Approve).await;
        server.ok("execute", q(RETURNED)).await;
        assert_eq!(rows_left(&server).await, "0");
        assert_eq!(server.approvals().grant_state(&id), GrantState::Ran);
    })
    .await;
}

#[tokio::test]
async fn an_approved_write_that_its_timeout_undoes_is_recorded_as_failed() {
    let toml = format!("{DUCK_TOML}statement_timeout = \"400ms\"\n");
    // 10^13 rows after the delete, so nothing reads it to its end in time.
    let sql = "WITH d AS (DELETE FROM t RETURNING a) \
               SELECT 1 FROM range(10000000) x, range(1000000) y";
    within(sql, async {
        let server = TestServer::start(&toml).await;
        std::fs::create_dir(server.root().join("data")).unwrap();
        dbento_testkit::duckdb_file(&server.root().join("data/app.duckdb"), MANY_ROWS);
        let id = server.decided("duck", sql, Decision::Approve).await;
        let e = server.err("execute", q(sql)).await;
        assert_eq!(e["code"], "timeout", "{e}");
        let answer = e["message"].as_str().unwrap();
        assert!(answer.contains("nothing it changed was saved"), "{answer}");
        assert!(!answer.contains("may or may not"), "{answer}");
        assert_eq!(server.approvals().grant_state(&id), GrantState::Failed);
        assert_eq!(rows_left(&server).await, "200000");
    })
    .await;
}

#[tokio::test]
async fn duckdb_refuses_a_temporary_object_and_asks_for_one_that_holds_a_query() {
    let server = duck_server("CREATE TABLE t(a INTEGER)").await;
    for (sql, what) in [
        ("CREATE TEMP TABLE x(a INTEGER)", "CREATE TEMP TABLE"),
        ("CREATE TEMP SEQUENCE s", "CREATE TEMP SEQUENCE"),
    ] {
        crate::query::assert_refused_as_temporary(&server, "duck", sql, what).await;
    }
    for sql in [
        "CREATE TEMP TABLE x AS SELECT a FROM t",
        "CREATE TEMP VIEW v AS SELECT a FROM t",
        "CREATE TEMP MACRO m(x) AS x + 1",
    ] {
        let e = server.err("execute", q(sql)).await;
        assert_eq!(e["code"], "approval_required", "{sql}: {e}");
    }
    assert_eq!(server.approvals().pending().len(), 3);
}
