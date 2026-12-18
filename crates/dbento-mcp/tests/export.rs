//! The `export` tool on SQLite, without a container.
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use dbento_mcp::McpOptions;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::TestServer;

/// The state folder a test's servers read their AI policy from and export into.
pub(crate) struct ExportState {
    dir: TempDir,
}

impl ExportState {
    pub(crate) fn new() -> ExportState {
        ExportState {
            dir: TempDir::new().expect("tempdir"),
        }
    }
    pub(crate) fn policy_path(&self) -> PathBuf {
        self.dir.path().join("ai_policy.json")
    }
    pub(crate) fn exports(&self) -> PathBuf {
        self.dir.path().join("mcp-exports")
    }
    pub(crate) fn options(&self, o: McpOptions) -> McpOptions {
        o.ai_policy(self.policy_path()).export_dir(self.exports())
    }
    /// Sets `root`'s workspace entry to `entry`, keeping other workspaces' entries.
    pub(crate) fn policy(&self, root: &Path, entry: Value) {
        let mut file = std::fs::read(self.policy_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_else(|| json!({"v": 1, "workspaces": {}}));
        let key = canonical(root).to_str().expect("a UTF-8 path").to_owned();
        file["workspaces"][key] = entry;
        std::fs::write(self.policy_path(), file.to_string()).expect("write the policy");
    }
    /// Turns export on for `root`, with `export`'s fields over `{"enabled": true}`.
    pub(crate) fn enable(&self, root: &Path, export: Value) {
        let mut section = json!({"enabled": true});
        if let (Some(s), Value::Object(extra)) = (section.as_object_mut(), export) {
            s.extend(extra);
        }
        self.policy(root, json!({"export": section}));
    }
    pub(crate) fn folder(&self, root: &Path) -> PathBuf {
        self.exports()
            .join(dbento_core::paths::mcp_export_key(&canonical(root)))
    }
    /// File names in `root`'s default folder, sorted; empty when it does not exist.
    pub(crate) fn names(&self, root: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.folder(root)) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).expect("canonical")
}

pub(crate) fn ex(connection: &str, sql: &str) -> Value {
    json!({"connection": connection, "sql": sql})
}

fn now_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

fn read(r: &Value) -> String {
    std::fs::read_to_string(r["path"].as_str().expect("a path")).expect("the file")
}

async fn serve(state: &ExportState, setup: &str, extra: &str) -> TestServer {
    TestServer::sqlite_with(setup, extra, |o| state.options(o)).await
}

#[tokio::test]
async fn an_export_writes_a_private_file_and_answers_without_rows() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.enable(server.root(), json!({}));
    let started = now_ms();
    let sql = "SELECT 1 AS a, 'x' AS b";
    let r = server.ok("export", ex("lite", sql)).await;
    let q = server.ok("query", ex("lite", sql)).await;
    let path = PathBuf::from(r["path"].as_str().unwrap());
    assert_eq!(path.parent(), Some(state.folder(server.root()).as_path()));
    assert_eq!(
        state.names(server.root()).len(),
        1,
        "one file, no temp left"
    );
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(
        name.ends_with(".jsonl") && name.contains("-lite-") && !name.contains("truncated"),
        "{name}"
    );
    assert_eq!(read(&r), "{\"a\": 1, \"b\": \"x\"}\n");
    assert_eq!(
        (&r["format"], &r["columns"]),
        (&json!("jsonl"), &q["columns"])
    );
    assert_eq!(
        (&r["row_count"], &r["truncated"], &r["truncated_by"]),
        (&json!(1), &json!(false), &Value::Null)
    );
    assert_eq!(r["bytes"], json!(std::fs::metadata(&path).unwrap().len()));
    assert_eq!(
        (&r["extra_results"], &r["read_only_enforcement"]),
        (&json!(0), &q["read_only_enforcement"])
    );
    for absent in ["rows", "hidden_char_cells", "formulas_escaped"] {
        assert!(r.get(absent).is_none(), "{absent}: {r}");
    }
    let day = 24 * 3600 * 1000;
    let after = r["delete_after"].as_u64().unwrap();
    assert!(
        after + 5000 >= started + day && after <= now_ms() + day + 5000,
        "{after}"
    );
    assert!(r["duration_ms"].is_u64() && r["note"].as_str().unwrap().contains("untrusted"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (
                mode(&path),
                mode(&state.folder(server.root())),
                mode(&state.exports())
            ),
            (0o600, 0o700, 0o700)
        );
    }
}

#[tokio::test]
async fn csv_guards_formulas_and_counts_hidden_cells_while_jsonl_escapes_them() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.enable(server.root(), json!({}));
    let sql = "SELECT '=1+1' AS f, char(8238) || 'x' AS h, 'a' || char(9) || 'b' AS t";
    let r = server
        .ok(
            "export",
            json!({"connection": "lite", "sql": sql, "format": "csv"}),
        )
        .await;
    assert!(r["path"].as_str().unwrap().ends_with(".csv"));
    assert_eq!(read(&r), "f,h,t\n'=1+1,\u{202e}x,a\tb\n");
    assert_eq!(
        (
            &r["format"],
            &r["hidden_char_cells"],
            &r["formulas_escaped"]
        ),
        (&json!("csv"), &json!(1), &json!(true))
    );
    let r = server.ok("export", ex("lite", sql)).await;
    let line = read(&r);
    assert!(
        line.contains("\\u202e") && !line.contains('\u{202e}'),
        "{line}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["h"],
        "\u{202e}x"
    );
}
