//! The `export` tool on SQLite, without a container.
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use dbento_core::{KeptWhy, TempRecords};
use dbento_mcp::McpOptions;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::common::{TestServer, text};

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
    fn temp_records(&self) -> PathBuf {
        self.dir.path().join("temp-files")
    }
    /// How many temporary files are on record.
    fn on_record(&self) -> usize {
        std::fs::read_dir(self.temp_records()).map_or(0, Iterator::count)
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

/// Five thousand one-column rows.
const MANY: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r";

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

/// Sets `path`'s mtime `hours` ago.
pub(crate) fn age(path: &Path, hours: u64) {
    let f = std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open");
    f.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600))
        .expect("mtime");
}

#[tokio::test]
async fn the_checks_before_the_session_come_in_order_and_write_nothing() {
    let state = ExportState::new();
    let prod = "[connections.prod]\nengine = \"sqlite\"\npath = \"data/app.db\"\ncolor = \"red\"";
    let server = serve(&state, "", prod).await;
    let root = server.root().to_path_buf();
    let code = |e: &Value| e["code"].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        code(&server.err("export", ex("nope", "SELECT 1")).await),
        "no_connection"
    );
    assert_eq!(
        code(&server.err("export", ex("lite", "SELECT 1; SELECT 2")).await),
        "one_statement"
    );
    let off = server.err("export", ex("lite", "SELECT 1")).await;
    assert_eq!(code(&off), "export_off");
    assert!(
        off["message"].as_str().unwrap().contains("ai_policy.json"),
        "{off}"
    );
    assert!(
        !state.exports().exists(),
        "no folder before the policy allows an export"
    );
    state.enable(&root, json!({}));
    assert_eq!(
        code(&server.err("export", ex("prod", "SELECT 1")).await),
        "export_production"
    );
    let raw = server
        .call_raw(
            "export",
            json!({"connection": "lite", "sql": "SELECT 1", "path": "/tmp/x"}),
        )
        .await
        .expect("a result");
    assert_eq!(raw.is_error, Some(true));
    assert!(
        text(&raw).starts_with("failed to deserialize parameters"),
        "{raw:?}"
    );
    assert!(state.names(&root).is_empty(), "{:?}", state.names(&root));
    state.enable(&root, json!({"production": true}));
    server.ok("export", ex("prod", "SELECT 1 AS a")).await;
    let bare = ExportState::new();
    let unset = TestServer::sqlite_with("", "", |o| o.ai_policy(bare.policy_path())).await;
    bare.enable(unset.root(), json!({}));
    assert_eq!(
        code(&unset.err("export", ex("lite", "SELECT 1")).await),
        "export_unavailable"
    );
}

#[tokio::test]
async fn no_call_changes_the_policy_and_a_malformed_section_only_turns_export_off() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.policy(
        server.root(),
        json!({"enabled": true, "export": {"enabled": "yes"}}),
    );
    assert_eq!(
        server.err("export", ex("lite", "SELECT 1")).await["code"],
        "export_off"
    );
    assert_eq!(
        server.ok("get_limits", json!({})).await["enabled"],
        true,
        "tuning still reads"
    );
    let raw = server
        .call_raw("set_limits", json!({"export": {"enabled": true}}))
        .await
        .expect("a result");
    assert!(
        text(&raw).starts_with("failed to deserialize parameters"),
        "{raw:?}"
    );
    state.enable(server.root(), json!({}));
    let snapshot = || {
        let p = state.policy_path();
        (
            std::fs::read(&p).unwrap(),
            std::fs::metadata(&p).unwrap().modified().unwrap(),
        )
    };
    let before = snapshot();
    tokio::time::sleep(Duration::from_millis(20)).await;
    server.ok("export", ex("lite", "SELECT 1 AS a")).await;
    server.err("export", ex("lite", "SELECT 1; SELECT 2")).await;
    assert_eq!(snapshot(), before, "bytes and mtime unchanged");
}

#[tokio::test]
async fn a_write_or_a_statement_without_columns_is_refused_before_any_file() {
    let state = ExportState::new();
    let server = serve(&state, "CREATE TABLE t(a)", "").await;
    state.enable(server.root(), json!({}));
    let w = server
        .err("export", ex("lite", "INSERT INTO t VALUES (1)"))
        .await;
    assert_eq!(w["code"], "read_only", "{w}");
    assert!(w["message"].as_str().unwrap().contains("execute"), "{w}");
    assert_eq!(
        server.err("export", ex("lite", "BEGIN")).await["code"],
        "not_exportable"
    );
    assert_eq!(server.count("SELECT count(*) FROM t"), 0);
    assert!(
        state.names(server.root()).is_empty(),
        "{:?}",
        state.names(server.root())
    );
}

#[tokio::test]
async fn a_hidden_column_stays_hidden_from_an_export() {
    let state = ExportState::new();
    let setup = "CREATE TABLE t(id INT, email TEXT); INSERT INTO t VALUES (1, 'a@x.com');";
    let server = serve(
        &state,
        setup,
        "[connections.lite.ai]\nhidden = [\"t.email\"]",
    )
    .await;
    state.enable(server.root(), json!({}));
    let e = server
        .err("export", ex("lite", "SELECT email FROM t"))
        .await;
    assert!(
        e["message"]
            .as_str()
            .unwrap_or_default()
            .contains("prohibited"),
        "{e}"
    );
    assert!(
        state.names(server.root()).is_empty(),
        "{:?}",
        state.names(server.root())
    );
    assert_eq!(
        read(&server.ok("export", ex("lite", "SELECT id FROM t")).await),
        "{\"id\": 1}\n"
    );
}

#[tokio::test]
async fn a_cut_file_says_so_in_its_name_and_the_answer() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.enable(server.root(), json!({"max_rows": 3}));
    for (asked, want) in [(None, 3), (Some(2), 2), (Some(10), 3)] {
        let mut args = ex("lite", MANY);
        if let Some(n) = asked {
            args["max_rows"] = json!(n);
        }
        let r = server.ok("export", args).await;
        assert_eq!(
            (&r["row_count"], &r["truncated"], &r["truncated_by"]),
            (&json!(want), &json!(true), &json!("rows")),
            "{asked:?}"
        );
        assert!(
            r["path"].as_str().unwrap().ends_with("-truncated.jsonl"),
            "{r}"
        );
        assert_eq!(read(&r).lines().count(), want);
    }
    state.enable(server.root(), json!({"max_bytes": 1048576}));
    let wide = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x, printf('%0500d', x) AS pad FROM r";
    let r = server
        .ok(
            "export",
            json!({"connection": "lite", "sql": wide, "format": "csv"}),
        )
        .await;
    assert_eq!(
        (&r["truncated"], &r["truncated_by"]),
        (&json!(true), &json!("bytes"))
    );
    let body = read(&r);
    assert!(body.len() <= 1 << 20 && r["bytes"] == json!(body.len()) && body.ends_with('\n'));
    assert_eq!(
        body.lines().count() as u64,
        r["row_count"].as_u64().unwrap() + 1,
        "header and whole rows"
    );
}

#[tokio::test]
async fn a_user_folder_must_be_absolute_and_exist_and_is_never_swept() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    let missing = state.exports().join("missing");
    for dir in [json!("exports"), json!(missing.to_str().unwrap())] {
        state.enable(server.root(), json!({"dir": dir}));
        assert_eq!(
            server.err("export", ex("lite", "SELECT 1")).await["code"],
            "export_unavailable",
            "{dir}"
        );
    }
    let mine = TempDir::new().unwrap();
    // A user folder passes the same mode check as the default, and a temp dir may be 0755.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(mine.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let old = mine
        .path()
        .join("20250101T000000Z-lite-0123456789abcdef.jsonl");
    std::fs::write(&old, "{}\n").unwrap();
    age(&old, 24 * 30);
    state.enable(server.root(), json!({"dir": mine.path().to_str().unwrap()}));
    let r = server.ok("export", ex("lite", "SELECT 1 AS a")).await;
    assert_eq!(
        Path::new(r["path"].as_str().unwrap()).parent(),
        Some(mine.path())
    );
    assert_eq!(r["delete_after"], Value::Null);
    assert!(old.exists(), "a user folder is never swept");
}

#[tokio::test]
async fn the_sweep_and_the_quota_see_only_their_own_workspace() {
    let state = ExportState::new();
    let (a, b) = (serve(&state, "", "").await, serve(&state, "", "").await);
    let caps = json!({"max_bytes": 1048576, "quota_bytes": 1048576});
    state.enable(a.root(), caps.clone());
    state.enable(b.root(), caps);
    a.ok("export", ex("lite", "SELECT 1 AS a")).await;
    b.ok("export", ex("lite", "SELECT 1 AS a")).await;
    let fa = state.folder(a.root());
    assert_ne!(fa, state.folder(b.root()));
    let big = fa.join("20250101T000000Z-lite-0123456789abcdef.csv");
    std::fs::File::create(&big)
        .unwrap()
        .set_len(1 << 20)
        .unwrap();
    assert_eq!(
        a.err("export", ex("lite", "SELECT 1")).await["code"],
        "export_quota"
    );
    b.ok("export", ex("lite", "SELECT 1 AS a")).await;
    age(&big, 48);
    let stale = fa.join(".dbento-export-stale");
    std::fs::write(&stale, "x").unwrap();
    age(&stale, 48);
    let fresh = fa.join(".dbento-export-fresh");
    std::fs::write(&fresh, "x").unwrap();
    let notes = fa.join("notes.txt");
    std::fs::write(&notes, "keep").unwrap();
    age(&notes, 48);
    a.ok("export", ex("lite", "SELECT 1 AS a")).await;
    assert!(
        !big.exists() && !stale.exists(),
        "{:?}",
        state.names(a.root())
    );
    assert!(fresh.exists() && notes.exists());
    assert_eq!(state.names(b.root()).len(), 2, "b's files are its own");
}

/// Rows until a cancel, the timeout or the row cap: about a minute of streaming in debug.
const LONG: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 1000000000) SELECT x FROM r";

fn roomy() -> Value {
    json!({"max_rows": 10_000_000, "max_bytes": 1_073_741_824u64, "quota_bytes": 10_737_418_240u64})
}

fn temp_count(state: &ExportState, root: &Path) -> usize {
    state
        .names(root)
        .iter()
        .filter(|n| n.starts_with(".dbento-export-"))
        .count()
}

async fn until(secs: u64, check: impl Fn() -> bool) -> bool {
    for _ in 0..secs * 10 {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn one_export_runs_at_a_time_and_a_cancel_frees_the_slot_once_its_file_is_gone() {
    use dbento_core::{History, HistoryFilter, HistoryOutcome};
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    let root = server.root().to_path_buf();
    state.enable(&root, roomy());
    let handle = server.start_call("export", ex("lite", LONG)).await;
    assert!(
        until(10, || temp_count(&state, &root) == 1).await,
        "the export never started writing"
    );
    assert_eq!(
        server.err("export", ex("lite", "SELECT 1 AS a")).await["code"],
        "export_busy"
    );
    handle.cancel(None).await.expect("cancel sent");
    let mut accepted = false;
    for _ in 0..100 {
        let r = server.call("export", ex("lite", "SELECT 1 AS a")).await;
        if r.is_error != Some(true) {
            accepted = true;
            break;
        }
        assert_eq!(
            crate::common::unfence(&text(&r)).1["error"]["code"],
            "export_busy",
            "{}",
            text(&r)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(accepted, "the slot never came free");
    assert_eq!(temp_count(&state, &root), 0, "{:?}", state.names(&root));
    let files: Vec<String> = state
        .names(&root)
        .into_iter()
        .filter(|n| !n.starts_with('.'))
        .collect();
    assert_eq!(files.len(), 1, "only the accepted export's file: {files:?}");
    let entries = History::open(&server.history_file())
        .unwrap()
        .recent(&HistoryFilter::default(), 10);
    assert!(
        entries
            .iter()
            .any(|e| e.sql() == LONG && *e.outcome() == HistoryOutcome::Cancelled),
        "no Cancelled entry"
    );
}

#[tokio::test]
async fn the_timeout_discards_the_export_and_frees_the_slot() {
    let state = ExportState::new();
    let server =
        TestServer::sqlite_with("", "", |o| state.options(o).timeout(Duration::from_secs(1))).await;
    state.enable(server.root(), roomy());
    let started = std::time::Instant::now();
    let e = server.err("export", ex("lite", LONG)).await;
    assert_eq!(e["code"], "timeout", "{e}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(
        state.names(server.root()).is_empty(),
        "{:?}",
        state.names(server.root())
    );
    server.ok("export", ex("lite", "SELECT 1 AS a")).await;
}

#[tokio::test]
async fn an_export_that_opened_a_session_is_in_the_history() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    server.err("export", ex("lite", "SELECT 1 AS off")).await;
    state.enable(server.root(), json!({}));
    server.ok("export", ex("lite", "SELECT 2 AS a")).await;
    let history = std::fs::read_to_string(server.history_file()).unwrap();
    assert!(!history.contains("SELECT 1 AS off"), "{history}");
    assert!(
        history.contains("SELECT 2 AS a") && history.contains("\"source\":\"mcp\""),
        "{history}"
    );
}

#[tokio::test]
async fn the_server_sweeps_old_exports_when_it_starts() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.enable(server.root(), json!({}));
    server.ok("export", ex("lite", "SELECT 1 AS a")).await;
    let old = state
        .folder(server.root())
        .join("20250101T000000Z-lite-0123456789abcdef.jsonl");
    std::fs::write(&old, "{}\n").unwrap();
    age(&old, 48);
    let again = dbento_mcp::DbentoServer::new(
        state.options(McpOptions::new(server.root())),
        std::sync::Arc::new(dbento_core::MemoryStore::new()),
    );
    assert!(again.is_ok());
    assert!(!old.exists(), "swept at start");
}

#[tokio::test]
async fn get_limits_shows_the_export_settings_but_not_the_users_folder() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    let v = server.ok("get_limits", json!({})).await;
    let e = &v["export"];
    assert_eq!(
        (
            &e["enabled"],
            &e["production"],
            &e["max_rows"],
            &e["max_bytes"],
            &e["quota_bytes"],
            &e["keep_hours"],
            &e["user_folder"]
        ),
        (
            &json!(false),
            &json!(false),
            &json!(1_000_000),
            &json!(268_435_456),
            &json!(1_073_741_824u64),
            &json!(24),
            &json!(false)
        )
    );
    assert!(e["note"].as_str().unwrap().contains("timeout"), "{e}");
    state.enable(
        server.root(),
        json!({"max_rows": 5, "dir": "/nowhere-dbento-test"}),
    );
    let v = server.ok("get_limits", json!({"connection": "lite"})).await;
    assert_eq!(
        (
            &v["export"]["enabled"],
            &v["export"]["max_rows"],
            &v["export"]["user_folder"]
        ),
        (&json!(true), &json!(5), &json!(true))
    );
    assert!(!v.to_string().contains("nowhere-dbento-test"), "{v}");
}

#[tokio::test]
async fn the_instructions_say_export_is_the_users_switch_and_the_file_is_unfenced() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    let says = server.instructions().expect("instructions");
    for word in [
        "`export`",
        "ai_policy.json",
        "untrusted-data tags",
        "timeout",
        "export_off",
    ] {
        assert!(says.contains(word), "{word}: {says}");
    }
}

#[tokio::test]
async fn the_answer_names_the_row_bound_and_max_rows_zero_is_refused() {
    let state = ExportState::new();
    let server = serve(&state, "", "").await;
    state.enable(server.root(), json!({"max_rows": 3}));
    for (asked, want) in [
        (None, (json!(3), json!(false))),
        (Some(2), (json!(2), json!(false))),
        (Some(3), (json!(3), json!(false))),
        (Some(10), (json!(3), json!(true))),
    ] {
        let mut args = ex("lite", MANY);
        if let Some(n) = asked {
            args["max_rows"] = json!(n);
        }
        let r = server.ok("export", args).await;
        assert_eq!(
            (r["row_limit"].clone(), r["max_rows_capped"].clone()),
            want,
            "{asked:?}: {r}"
        );
    }
    let before = state.names(server.root());
    let mut args = ex("lite", MANY);
    args["max_rows"] = json!(0);
    let e = server.err("export", args).await;
    assert_eq!(e["code"], "invalid_value", "{e}");
    assert_eq!(state.names(server.root()), before, "nothing written");
}

#[tokio::test]
async fn an_export_is_on_record_only_while_it_runs_in_either_folder() {
    let state = ExportState::new();
    let server = TestServer::sqlite_with("", "", |o| {
        state
            .options(o)
            .temp_records(TempRecords::new(state.temp_records()))
    })
    .await;
    let mine = TempDir::new().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(mine.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let mut own = roomy();
    own["dir"] = json!(mine.path().to_str().unwrap());
    for (section, folder) in [
        (roomy(), state.folder(server.root())),
        (own, mine.path().to_path_buf()),
    ] {
        state.enable(server.root(), section);
        let temps = || {
            let entries = std::fs::read_dir(&folder).into_iter().flatten().flatten();
            entries
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with(".dbento-export-")
                })
                .count()
        };
        let handle = server.start_call("export", ex("lite", LONG)).await;
        assert!(until(10, || temps() == 1).await, "no file in {folder:?}");
        assert_eq!(state.on_record(), 1, "{folder:?}");
        handle.cancel(None).await.expect("cancel sent");
        assert!(
            until(10, || temps() == 0 && state.on_record() == 0).await,
            "left behind in {folder:?}"
        );
    }
}

#[tokio::test]
async fn the_server_removes_what_a_cut_off_export_left_when_it_starts() {
    let state = ExportState::new();
    let elsewhere = TempDir::new().unwrap();
    let left = canonical(elsewhere.path()).join(".dbento-export-0123456789abcdef");
    std::fs::write(&left, "{}\n").unwrap();
    std::fs::create_dir(state.temp_records()).unwrap();
    std::fs::write(
        state.temp_records().join("0123456789abcdef.rec"),
        format!("dbento-temp 1 w\n{}\n", left.to_str().unwrap()),
    )
    .unwrap();
    let _server = TestServer::sqlite_with("", "", |o| {
        o.temp_records(TempRecords::new(state.temp_records()))
    })
    .await;
    assert!(
        until(10, || !left.exists() && state.on_record() == 0).await,
        "the leftover stays"
    );
}

#[tokio::test]
async fn a_finished_leftover_is_still_there_to_tell_of_after_a_start() {
    let state = ExportState::new();
    let server = exported_once(&state).await;
    state.enable(server.root(), json!({"keep_hours": 168}));
    let dir = state.temp_records();
    std::fs::create_dir(&dir).unwrap();
    for name in ["0000000000000000.rec", "1111111111111111.rec"] {
        std::fs::write(dir.join(name), "").unwrap();
    }
    // The sweep takes the records as the folder lists them, so once the last is gone it has seen
    // the first.
    let listed: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    let folder = canonical(&state.folder(server.root()));
    let leftover = |random: &str, mark: char, record: &Path| {
        let left = folder.join(format!(".dbento-export-{random}"));
        std::fs::write(&left, "{}\n").unwrap();
        let text = format!("dbento-temp 1 {mark}\n{}\n", left.to_str().unwrap());
        std::fs::write(record, text).unwrap();
        left
    };
    let finished = leftover("aaaaaaaaaaaaaaaa", 'f', &listed[0]);
    let cut_off = leftover("bbbbbbbbbbbbbbbb", 'w', &listed[1]);
    age(&finished, 30);
    let again = dbento_mcp::DbentoServer::new(
        state
            .options(McpOptions::new(server.root()))
            .temp_records(TempRecords::new(&dir)),
        std::sync::Arc::new(dbento_core::MemoryStore::new()),
    );
    assert!(again.is_ok(), "the server starts");
    assert!(
        until(10, || !cut_off.exists() && !listed[1].exists()).await,
        "the sweep never came to the last record"
    );
    // What the app or the CLI finds on its next sweep.
    let kept = TempRecords::new(&dir).sweep().kept;
    let [left] = &kept[..] else {
        panic!("one leftover to tell of: {kept:?}");
    };
    assert_eq!(left.path, finished);
    assert!(matches!(left.why, KeptWhy::Finished), "{left:?}");
    assert!(finished.exists());
}

/// Starts another server on `server`'s workspace with an export file 30 hours old in its folder.
/// Whether the file is still there.
fn survives_a_start(state: &ExportState, server: &TestServer) -> bool {
    let folder = state.folder(server.root());
    let old = folder.join("20250101T000000Z-lite-0123456789abcdef.jsonl");
    std::fs::write(&old, "{}\n").unwrap();
    age(&old, 30);
    let again = dbento_mcp::DbentoServer::new(
        state.options(McpOptions::new(server.root())),
        std::sync::Arc::new(dbento_core::MemoryStore::new()),
    );
    assert!(again.is_ok(), "the server starts");
    old.exists()
}

/// A server whose default export folder is there, and no policy file.
async fn exported_once(state: &ExportState) -> TestServer {
    let server = serve(state, "", "").await;
    state.enable(server.root(), json!({}));
    server.ok("export", ex("lite", "SELECT 1 AS a")).await;
    std::fs::remove_file(state.policy_path()).unwrap();
    server
}

/// Policy files that say nothing certain about `root`.
fn broken_policies(root: &Path) -> Vec<String> {
    let entry = |v: u64, export: Value| {
        let key = canonical(root).to_str().unwrap().to_owned();
        json!({"v": v, "workspaces": {key: {"export": export}}}).to_string()
    };
    let on = json!({"enabled": true, "keep_hours": 168});
    let whole = entry(1, on.clone());
    vec![
        whole[..whole.len() - 1].to_owned(),
        String::new(),
        entry(2, on),
        entry(1, json!({"enabled": true, "keep_hours": "168"})),
        entry(1, json!({"enabled": true, "keep_hours": -1})),
        entry(1, json!([true])),
    ]
}

#[tokio::test]
async fn the_start_sweep_waits_when_the_policy_cannot_be_read() {
    let state = ExportState::new();
    let server = exported_once(&state).await;
    for text in broken_policies(server.root()) {
        std::fs::write(state.policy_path(), &text).unwrap();
        assert!(survives_a_start(&state, &server), "{text}");
    }
    std::fs::remove_file(state.policy_path()).unwrap();
    std::fs::create_dir(state.policy_path()).unwrap();
    assert!(survives_a_start(&state, &server), "a folder");
}

#[cfg(unix)]
#[tokio::test]
async fn the_start_sweep_waits_when_a_link_to_the_policy_leads_nowhere() {
    use std::os::unix::fs::symlink;
    let state = ExportState::new();
    let server = exported_once(&state).await;
    let target = state.exports().with_file_name("dotfiles.json");
    symlink(&target, state.policy_path()).unwrap();
    assert!(survives_a_start(&state, &server), "the file is a link");
    // Once the target is there the sweep goes by what it says.
    std::fs::write(&target, "{\"v\": 1}").unwrap();
    assert!(!survives_a_start(&state, &server));
}

#[tokio::test]
async fn the_start_sweep_goes_by_the_defaults_when_the_policy_is_silent() {
    let state = ExportState::new();
    let server = exported_once(&state).await;
    assert!(!survives_a_start(&state, &server), "no file");
    std::fs::write(state.policy_path(), "{\"v\": 1, \"workspaces\": {}}").unwrap();
    assert!(!survives_a_start(&state, &server), "no workspace");
    for export in [Value::Null, json!({}), json!({"keep_hours": null})] {
        state.policy(server.root(), json!({"export": export}));
        assert!(!survives_a_start(&state, &server), "{export}");
    }
    state.enable(server.root(), json!({"keep_hours": 48}));
    assert!(survives_a_start(&state, &server), "the user's own hours");
}

#[tokio::test]
async fn a_policy_that_cannot_be_read_answers_the_ai_as_no_policy_does_and_deletes_nothing() {
    let state = ExportState::new();
    let server = exported_once(&state).await;
    let folder = state.folder(server.root());
    let old = folder.join("20250101T000000Z-lite-0123456789abcdef.jsonl");
    std::fs::write(&old, "{}\n").unwrap();
    age(&old, 24 * 30);
    let limits = server.ok("get_limits", json!({})).await;
    let refused = server.err("export", ex("lite", "SELECT 1 AS a")).await;
    assert_eq!(refused["code"], "export_off");
    assert_eq!(limits["export"]["keep_hours"], 24);
    for text in broken_policies(server.root()) {
        std::fs::write(state.policy_path(), &text).unwrap();
        assert_eq!(server.ok("get_limits", json!({})).await, limits, "{text}");
        let e = server.err("export", ex("lite", "SELECT 1 AS a")).await;
        assert_eq!(e, refused, "{text}");
        assert!(old.exists(), "{text}");
    }
}
