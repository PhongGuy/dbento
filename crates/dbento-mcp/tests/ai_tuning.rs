//! AI self-tuning of query limits: policy, get_limits, set_limits, audit.
use std::path::PathBuf;

use dbento_mcp::McpOptions;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::TestServer;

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
        Tuning::start_with(extra_toml, |o, _| o).await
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
