//! AI self-tuning of query limits: policy, get_limits, set_limits, audit.
use std::path::PathBuf;
use std::time::Duration;

use dbento_mcp::McpOptions;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{TestServer, text};

/// One row whose `note` is 2,000 characters: 1,999 zeros and a 7.
const SETUP: &str = "CREATE TABLE t(note TEXT); INSERT INTO t VALUES (printf('%02000d', 7));";
/// 5,000 rows of small integers.
const MANY: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";

/// A SQLite server whose policy and audit files live in `state`, outside the workspace.
struct Tuning {
    server: TestServer,
    state: TempDir,
}

impl Tuning {
    /// The policy path is always set; `configure` adds anything else, given the state folder.
    async fn start_with(
        extra_toml: &str,
        configure: impl FnOnce(McpOptions, PathBuf) -> McpOptions,
    ) -> Tuning {
        let state = TempDir::new().expect("tempdir");
        let folder = state.path().to_path_buf();
        let server = TestServer::sqlite_with(SETUP, extra_toml, move |o| {
            configure(o.ai_policy(folder.join("ai_policy.json")), folder)
        })
        .await;
        Tuning { server, state }
    }

    async fn start(extra_toml: &str) -> Tuning {
        Tuning::start_with(extra_toml, |o, state| {
            o.ai_tuning_log(state.join("ai_tuning.jsonl"))
        })
        .await
    }

    fn policy_path(&self) -> PathBuf {
        self.state.path().join("ai_policy.json")
    }

    /// The workspace key: its canonical folder, as the server and the app spell it.
    fn workspace_key(&self) -> String {
        let dir = std::fs::canonicalize(self.server.root()).expect("canonical workspace");
        dir.to_str().expect("a UTF-8 path").to_owned()
    }

    /// Writes a v1 policy whose only workspace entry is this one's.
    fn policy(&self, entry: Value) {
        let text = json!({"v": 1, "workspaces": {self.workspace_key(): entry}}).to_string();
        std::fs::write(self.policy_path(), text).expect("write the policy");
    }
}

fn q(sql: &str) -> Value {
    json!({"connection": "lite", "sql": sql})
}

#[tokio::test]
async fn an_enabled_policy_with_nothing_tuned_keeps_todays_limits() {
    let t = Tuning::start("").await;
    t.policy(json!({"enabled": true, "limits": {"max_rows": {"ceiling": 2000}}}));
    assert_eq!(t.server.ok("query", q(MANY)).await["row_count"], 100);
    let r = t
        .server
        .ok(
            "query",
            json!({"connection": "lite", "sql": MANY, "max_rows": 5000}),
        )
        .await;
    assert_eq!(r["row_count"], 1000);
    let r = t.server.ok("query", q("SELECT note FROM t")).await;
    assert_eq!(
        r["rows"][0][0],
        json!(format!("{}7", "0".repeat(1999))),
        "under 4 KiB, whole"
    );
}

#[tokio::test]
async fn a_broken_policy_file_never_fails_a_query() {
    let t = Tuning::start("").await;
    for text in ["{", "{\"v\":2,\"workspaces\":{}}", "", "[]"] {
        std::fs::write(t.policy_path(), text).expect("write");
        assert_eq!(
            t.server.ok("query", q(MANY)).await["row_count"],
            100,
            "{text:?}"
        );
    }
}

#[tokio::test]
async fn the_query_docs_point_at_get_limits_instead_of_fixed_numbers() {
    let t = Tuning::start("").await;
    let tools = t.server.tools().await;
    let query = tools
        .iter()
        .find(|tool| tool.name == "query")
        .expect("query is listed");
    let input = Value::Object(query.input_schema.as_ref().clone()).to_string();
    let output = Value::Object(
        query
            .output_schema
            .as_deref()
            .expect("output schema")
            .clone(),
    )
    .to_string();
    let description = query
        .description
        .as_deref()
        .expect("description")
        .to_owned();
    for (name, text) in [
        ("input", &input),
        ("output", &output),
        ("description", &description),
    ] {
        assert!(text.contains("get_limits"), "{name}: {text}");
        for fixed in ["KiB", "at most 1000", "default 100"] {
            assert!(
                !text.contains(fixed),
                "{name} still names {fixed:?}: {text}"
            );
        }
    }
}

#[tokio::test]
async fn get_limits_is_always_listed() {
    let t = Tuning::start("").await;
    let tools = t.server.tools().await;
    assert!(
        tools.iter().any(|tool| tool.name == "get_limits"),
        "get_limits is listed"
    );
}

#[tokio::test]
async fn get_limits_answers_with_tuning_off() {
    let t = Tuning::start("").await;
    let v = t.server.ok("get_limits", json!({})).await;
    assert_eq!(v["enabled"], false);
    assert!(v.get("production").is_none(), "{v}");
    assert_eq!(
        v["max_rows"],
        json!({"value": 1000, "default": 1000, "ceiling": 1000, "locked": false, "tuned": false})
    );
    assert_eq!(
        (
            v["default_rows"]["value"].clone(),
            v["byte_budget"]["value"].clone(),
            v["cell_cut"]["value"].clone()
        ),
        (json!(100), json!(65_536), json!(4096))
    );
    assert_eq!(
        v["timeout_ms"],
        json!({"value": 30_000, "locked": false, "tuned": false})
    );
    assert_eq!(
        t.server
            .ok("get_limits", json!({"connection": "lite"}))
            .await["production"],
        false
    );
    assert_eq!(
        t.server
            .err("get_limits", json!({"connection": "nope"}))
            .await["code"],
        "no_connection"
    );
}

#[tokio::test]
async fn get_limits_shows_the_policys_ceilings_and_locks() {
    let t = Tuning::start("").await;
    t.policy(json!({"enabled": true, "limits": {
        "max_rows": {"ceiling": 2000, "locked": true}, "timeout": {"locked": true}}}));
    let v = t
        .server
        .ok("get_limits", json!({"connection": "lite"}))
        .await;
    assert_eq!(v["enabled"], true);
    assert_eq!(
        v["max_rows"],
        json!({"value": 1000, "default": 1000, "ceiling": 2000, "locked": true, "tuned": false})
    );
    assert_eq!(
        v["timeout_ms"],
        json!({"value": 30_000, "locked": true, "tuned": false})
    );
}

impl Tuning {
    fn enabled(&self) {
        self.policy(json!({"enabled": true}));
    }
}

const SUFFIX: &str = "do not retry; ask the user to change it in Dbento's AI settings.";

fn message(e: &Value) -> &str {
    e["message"].as_str().expect("a message")
}

/// A second, production connection on the same file; `lite` gets a 5 s statement timeout.
const WITH_PROD: &str = "statement_timeout = \"5s\"\n[connections.prod]\nengine = \"sqlite\"\npath = \"data/app.db\"\ncolor = \"red\"";

#[tokio::test]
async fn set_limits_is_always_listed() {
    let t = Tuning::start("").await;
    let tools = t.server.tools().await;
    assert!(
        tools.iter().any(|tool| tool.name == "set_limits"),
        "set_limits is listed"
    );
}

#[tokio::test]
async fn set_limits_is_refused_while_tuning_is_off() {
    let t = Tuning::start("").await;
    let e = t.server.err("set_limits", json!({"max_rows": 10})).await;
    assert_eq!(e["code"], "tuning_off", "{e}");
    assert!(message(&e).ends_with(SUFFIX), "{e}");
    t.policy(json!({"enabled": false}));
    assert_eq!(
        t.server.err("set_limits", json!({"max_rows": 10})).await["code"],
        "tuning_off"
    );
}

#[tokio::test]
async fn tuned_rows_and_cell_cut_shape_the_next_query() {
    let t = Tuning::start("").await;
    t.policy(json!({"enabled": true, "limits": {"max_rows": {"ceiling": 2000}}}));
    let v = t
        .server
        .ok("set_limits", json!({"default_rows": 3, "cell_cut": 256}))
        .await;
    assert_eq!(
        (
            v["default_rows"]["value"].clone(),
            v["default_rows"]["tuned"].clone()
        ),
        (json!(3), json!(true))
    );
    assert_eq!(v["cell_cut"]["value"], 256);
    let r = t.server.ok("query", q(MANY)).await;
    assert_eq!(
        (r["row_count"].clone(), r["truncated_by"].clone()),
        (json!(3), json!("rows"))
    );
    let r = t.server.ok("query", q("SELECT note FROM t")).await;
    assert_eq!(
        r["rows"][0][0],
        json!({"text": "0".repeat(256), "cut": true})
    );
    t.server
        .ok(
            "set_limits",
            json!({"connection": "lite", "max_rows": 1500}),
        )
        .await;
    let r = t
        .server
        .ok(
            "query",
            json!({"connection": "lite", "sql": MANY, "max_rows": 5000}),
        )
        .await;
    assert_eq!(r["row_count"], 1500);
}

#[tokio::test]
async fn a_tuned_timeout_stops_a_long_statement() {
    let t = Tuning::start("").await;
    t.enabled();
    t.server.ok("set_limits", json!({"timeout_ms": 200})).await;
    let v = t
        .server
        .ok("get_limits", json!({"connection": "lite"}))
        .await;
    assert_eq!(
        v["timeout_ms"],
        json!({"value": 200, "locked": false, "tuned": true})
    );
    let endless =
        "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT count(*) FROM r";
    let e = tokio::time::timeout(Duration::from_secs(10), t.server.err("query", q(endless)))
        .await
        .expect("stopped long before the 30 s default");
    assert_eq!(e["code"], "timeout", "{e}");
}

#[tokio::test]
async fn each_refusal_has_its_code_and_tells_the_ai_not_to_retry() {
    let t = Tuning::start(WITH_PROD).await;
    t.policy(json!({"enabled": true, "limits": {
        "max_rows": {"ceiling": 2000}, "byte_budget": {"locked": true}}}));
    let cases = [
        (json!({"byte_budget": 2048}), "locked"),
        (json!({"max_rows": 2001}), "above_ceiling"),
        (
            json!({"connection": "prod", "max_rows": 1001}),
            "loosen_on_production",
        ),
        (json!({"timeout_ms": 30_001}), "timeout_tighten_only"),
        (
            json!({"connection": "lite", "timeout_ms": 5001}),
            "timeout_tighten_only",
        ),
    ];
    for (args, code) in &cases {
        let e = t.server.err("set_limits", args.clone()).await;
        assert_eq!(e["code"], *code, "{args}: {e}");
        assert!(message(&e).ends_with(SUFFIX), "{args}: {e}");
    }
    let e = t.server.err("set_limits", json!({"max_rows": 2001})).await;
    assert!(e["ceiling"] == 2000 && message(&e).contains("2000"), "{e}");
    assert!(
        message(
            &t.server
                .err("set_limits", json!({"byte_budget": 2048}))
                .await
        )
        .contains("byte_budget")
    );
    // A session-wide loosening holds on lite and stops at today's value on production.
    t.server.ok("set_limits", json!({"max_rows": 1500})).await;
    let many = |c: &str| json!({"connection": c, "sql": MANY, "max_rows": 5000});
    assert_eq!(t.server.ok("query", many("lite")).await["row_count"], 1500);
    assert_eq!(t.server.ok("query", many("prod")).await["row_count"], 1000);
    let v = t
        .server
        .ok("get_limits", json!({"connection": "prod"}))
        .await;
    assert_eq!(
        (v["production"].clone(), v["max_rows"]["value"].clone()),
        (json!(true), json!(1000))
    );
    // Tightening production is allowed.
    t.server
        .ok("set_limits", json!({"connection": "prod", "max_rows": 10}))
        .await;
    assert_eq!(t.server.ok("query", many("prod")).await["row_count"], 10);
}

#[tokio::test]
async fn checks_run_in_order_and_refuse_the_whole_call() {
    let t = Tuning::start("").await;
    let e = t
        .server
        .err("set_limits", json!({"connection": "nope", "max_rows": 0}))
        .await;
    assert_eq!(e["code"], "no_connection", "{e}");
    for args in [
        json!({}),
        json!({"connection": "lite"}),
        json!({"max_rows": 0}),
        json!({"default_rows": 0}),
        json!({"byte_budget": 1023}),
        json!({"cell_cut": 255}),
        json!({"timeout_ms": 99}),
    ] {
        let e = t.server.err("set_limits", args.clone()).await;
        assert_eq!(e["code"], "invalid_value", "{args}: {e}");
        assert!(!message(&e).contains("do not retry"), "{args}: {e}");
    }
    t.policy(json!({"enabled": true, "limits": {
        "max_rows": {"ceiling": 2000}, "cell_cut": {"locked": true}}}));
    let e = t
        .server
        .err(
            "set_limits",
            json!({"default_rows": 5, "max_rows": 3000, "cell_cut": 512}),
        )
        .await;
    assert_eq!(e["code"], "locked", "{e}");
    let e = t
        .server
        .err("set_limits", json!({"default_rows": 5, "max_rows": 3000}))
        .await;
    assert_eq!(e["code"], "above_ceiling", "{e}");
    let v = t.server.ok("get_limits", json!({})).await;
    assert_eq!(
        (
            v["default_rows"]["value"].clone(),
            v["default_rows"]["tuned"].clone()
        ),
        (json!(100), json!(false)),
        "nothing of a refused call applies: {v}"
    );
}

impl Tuning {
    fn audit_path(&self) -> PathBuf {
        self.state.path().join("ai_tuning.jsonl")
    }

    /// The audit log's lines as JSON; empty when the file does not exist.
    fn audit_lines(&self) -> Vec<Value> {
        std::fs::read_to_string(self.audit_path())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).expect("an audit line is JSON"))
            .collect()
    }
}

#[tokio::test]
async fn every_attempt_is_audited_and_an_applied_one_before_it_takes_effect() {
    let t = Tuning::start("").await;
    t.server.err("set_limits", json!({"max_rows": 10})).await;
    t.policy(json!({"enabled": true, "limits": {"max_rows": {"ceiling": 2000}, "cell_cut": {"locked": true}}}));
    t.server.err("set_limits", json!({"cell_cut": 512})).await;
    t.server
        .ok(
            "set_limits",
            json!({"connection": "lite", "max_rows": 1500, "timeout_ms": 2000}),
        )
        .await;
    let lines = t.audit_lines();
    assert_eq!(lines.len(), 3, "{lines:?}");
    for line in &lines {
        assert!(line["at"].is_u64(), "{line}");
        assert_eq!(line["workspace"], t.workspace_key(), "{line}");
    }
    assert_eq!(
        lines[0],
        json!({"at": lines[0]["at"], "workspace": t.workspace_key(), "connection": null,
               "requested": {"max_rows": 10}, "outcome": "refused", "code": "tuning_off"})
    );
    assert_eq!(
        (lines[1]["outcome"].clone(), lines[1]["code"].clone()),
        (json!("refused"), json!("locked"))
    );
    assert_eq!(
        (
            lines[2]["outcome"].clone(),
            lines[2]["connection"].clone(),
            lines[2]["requested"].clone(),
            lines[2]["code"].clone()
        ),
        (
            json!("applied"),
            json!("lite"),
            json!({"max_rows": 1500, "timeout_ms": 2000}),
            Value::Null
        )
    );
}

#[tokio::test]
async fn safety_settings_and_unknown_fields_never_reach_the_tool() {
    let t = Tuning::start("").await;
    t.enabled();
    for args in [
        json!({"read_only": false}),
        json!({"hidden": []}),
        json!({"user": "admin"}),
        json!({"max_rows": 10, "approve": true}),
        json!({"max_rows": -1}),
        json!({"max_rows": "10"}),
    ] {
        // rmcp answers an argument that fails to deserialize with an isError result of its
        // own, before the tool runs; a refusal from the tool always carries an `error` object.
        let result = t
            .server
            .call_raw("set_limits", args.clone())
            .await
            .unwrap_or_else(|e| panic!("{args}: {e}"));
        assert_eq!(result.is_error, Some(true), "{args}: {result:?}");
        assert!(result.structured_content.is_none(), "{args}: {result:?}");
        assert!(
            text(&result).starts_with("failed to deserialize parameters"),
            "{args}: {result:?}"
        );
    }
    assert!(
        t.audit_lines().is_empty(),
        "a call that never reached the tool is not audited"
    );
    assert_eq!(
        t.server.ok("get_limits", json!({})).await["max_rows"]["tuned"],
        false
    );
}

#[tokio::test]
async fn without_a_writable_audit_log_nothing_is_applied() {
    let unlogged = Tuning::start_with("", |o, _| o).await;
    unlogged.enabled();
    let e = unlogged
        .server
        .err("set_limits", json!({"default_rows": 3}))
        .await;
    assert_eq!(e["code"], "audit_unavailable", "{e}");
    assert!(message(&e).ends_with(SUFFIX), "{e}");
    assert_eq!(unlogged.server.ok("query", q(MANY)).await["row_count"], 100);
    let blocked = Tuning::start("").await;
    blocked.enabled();
    std::fs::create_dir(blocked.audit_path()).expect("a folder where the log goes");
    let e = blocked
        .server
        .err("set_limits", json!({"default_rows": 3}))
        .await;
    assert_eq!(e["code"], "audit_unavailable", "{e}");
    assert_eq!(blocked.server.ok("query", q(MANY)).await["row_count"], 100);
    assert_eq!(
        blocked.server.ok("get_limits", json!({})).await["default_rows"]["tuned"],
        false
    );
}

#[tokio::test]
async fn the_server_never_writes_the_policy_file() {
    let t = Tuning::start("").await;
    t.server.ok("get_limits", json!({})).await;
    t.server.err("set_limits", json!({"max_rows": 10})).await;
    t.server.ok("query", q("SELECT 1")).await;
    assert!(
        !t.policy_path().exists(),
        "a missing policy file is not created"
    );
    t.enabled();
    let read = || {
        let path = t.policy_path();
        (
            std::fs::read(&path).unwrap(),
            std::fs::metadata(&path).unwrap().modified().unwrap(),
        )
    };
    let before = read();
    tokio::time::sleep(Duration::from_millis(20)).await;
    t.server.ok("set_limits", json!({"max_rows": 10})).await;
    t.server
        .ok("get_limits", json!({"connection": "lite"}))
        .await;
    t.server.ok("query", q("SELECT 1")).await;
    assert_eq!(read(), before, "bytes and mtime unchanged");
}

#[tokio::test]
async fn the_instructions_name_both_tools_and_the_users_bounds() {
    let t = Tuning::start("").await;
    let text = t.server.instructions().expect("instructions");
    for word in ["get_limits", "set_limits", "opt", "ceiling"] {
        assert!(text.contains(word), "{word}: {text}");
    }
}
