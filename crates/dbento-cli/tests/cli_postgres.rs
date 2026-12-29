//! The CLI end to end on Postgres, one container per test.
use crate::common::{dbento, write_tree};
use dbento_testkit::{PgDb, SECRET_VAR, pg_db};

fn workspace(db: &PgDb, files: &[(&str, &str)]) -> tempfile::TempDir {
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", ""));
    let mut all = vec![("dbento.toml", toml.as_str())];
    all.extend_from_slice(files);
    write_tree(&all)
}

fn dbento_pg(db: &PgDb, ws: &tempfile::TempDir, args: &[&str]) -> std::process::Output {
    dbento()
        .current_dir(ws.path())
        .env(SECRET_VAR, db.password())
        .args(args)
        .output()
        .unwrap()
}

async fn table_t(db: &PgDb) {
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE t(id int8, note text); INSERT INTO t VALUES (1, 'hello'), (2, NULL)",
        )
        .await
        .unwrap();
}

fn json(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

#[tokio::test]
async fn query_streams_postgres_json() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "query",
            "pg",
            "select id, note from t order by id; insert into t values (3, 'x')",
            "--format",
            "json",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = &json(&out)["statements"];
    assert_eq!(s[0]["sql"], "select id, note from t order by id;");
    assert_eq!(
        s[0]["columns"],
        serde_json::json!([{"name": "id", "type": "int8"}, {"name": "note", "type": "text"}])
    );
    assert_eq!(
        s[0]["rows"],
        serde_json::json!([["1", "hello"], ["2", null]])
    );
    assert_eq!(
        (s[1]["rows_affected"].clone(), s[1]["status"].clone()),
        (serde_json::json!(1), serde_json::json!("ok"))
    );
}

#[tokio::test]
async fn a_rolled_back_read_error_leaves_the_script_clean() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    // --max-rows cuts the SELECT, which divides by zero while the ROLLBACK's prepare drains it.
    let sql = "BEGIN; SELECT repeat('x', 20000), 1 / (4 - g) FROM generate_series(1, 4) g; \
               ROLLBACK; SELECT 1";
    let args = ["query", "pg", sql, "--format", "json", "--max-rows", "1"];
    let out = dbento_pg(&db, &ws, &args);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(!err.contains("error:"), "{err}");
    let shown = &json(&out)["statements"];
    assert_eq!(shown[1]["truncated"], true, "{shown}");
    assert_eq!(shown[3]["status"], "ok", "{shown}");
}

/// A read that fails on a row long past the first, so `--max-rows 1` cuts it before the error.
const FAILS_LATE: &str = "SELECT 1 / (x - 3000) FROM generate_series(1, 5000) x";

/// Like [`FAILS_LATE`], but its volatile function may write, so its error is told outside a
/// transaction too, and close drains it instead of cancelling it.
const FAILS_LATE_MAY_WRITE: &str =
    "SELECT 1 / (x - 3000), pg_sleep(0) FROM generate_series(1, 5000) x";

const OTHERS_RAN: &str = "note: other statements ran; check what was saved";

const ROLLED_BACK: &str = "the transaction had already failed, so Postgres rolled it back; none \
                           of its changes were saved";

#[tokio::test]
async fn a_commit_after_a_cut_read_that_fails_is_marked_failed_in_json() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let sql = format!("BEGIN; INSERT INTO t VALUES (3, 'x'); {FAILS_LATE}; COMMIT");
    let args = ["query", "pg", &sql, "--max-rows", "1", "--format", "json"];
    let out = dbento_pg(&db, &ws, &args);
    assert_eq!(out.status.code(), Some(1));
    let doc = json(&out);
    let commit = &doc["statements"][3];
    assert_eq!(commit["error"]["code"], "25P02", "{doc}");
    assert_eq!(commit["error"]["message"], ROLLED_BACK, "{doc}");
    assert!(commit["error"].get("write_unconfirmed").is_none(), "{doc}");
    let saved = db.scalar("SELECT count(*) FROM t WHERE id = 3").await;
    assert_eq!(saved.as_deref(), Some("0"));
}

/// Runs `sql` with `--max-rows 1`, and returns its exit code and stderr.
fn cut_at_one_row(db: &PgDb, sql: &str) -> (Option<i32>, String) {
    let ws = workspace(db, &[]);
    let out = dbento_pg(db, &ws, &["query", "pg", sql, "--max-rows", "1"]);
    let err = String::from_utf8(out.stderr).unwrap();
    (out.status.code(), err)
}

#[tokio::test]
async fn a_late_error_undone_by_a_savepoint_rollback_leaves_the_script_clean() {
    let db = pg_db().await;
    table_t(&db).await;
    let sql = format!(
        "BEGIN; SAVEPOINT a; {FAILS_LATE}; ROLLBACK TO a; INSERT INTO t VALUES (3, 'x'); COMMIT"
    );
    let (code, err) = cut_at_one_row(&db, &sql);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("error:"), "{err}");
    let saved = db.scalar("SELECT count(*) FROM t WHERE id = 3").await;
    assert_eq!(saved.as_deref(), Some("1"));
}

#[tokio::test]
async fn a_late_error_that_undid_the_commit_names_the_cut_statement() {
    let db = pg_db().await;
    let (code, err) = cut_at_one_row(&db, &format!("BEGIN; {FAILS_LATE}; COMMIT; SELECT 1"));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains(ROLLED_BACK), "{err}");
    assert!(
        err.contains("error: after statement 2: division by zero (22012)\n"),
        "{err}"
    );
    assert!(!err.contains(OTHERS_RAN), "{err}");
}

/// How many rows of `t` have an id in the thousands, which only the scripts below insert.
async fn saved_by_script(db: &PgDb) -> Option<String> {
    db.scalar("SELECT count(*) FROM t WHERE id >= 1000").await
}

#[tokio::test]
async fn a_script_rolled_back_whole_is_not_asked_to_be_checked() {
    let db = pg_db().await;
    table_t(&db).await;
    let insert = "INSERT INTO t VALUES (1000, 'x')";
    for sql in [
        format!("BEGIN; {insert}; {FAILS_LATE}; COMMIT"),
        format!("START TRANSACTION; DO $$ BEGIN {insert}; END $$; {FAILS_LATE}; END"),
    ] {
        let (code, err) = cut_at_one_row(&db, &sql);
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains(ROLLED_BACK), "{err}");
        assert!(
            err.contains("error: after statement 3: division by zero (22012)\n"),
            "{err}"
        );
        assert!(!err.contains("other statements"), "{sql}: {err}");
        assert_eq!(saved_by_script(&db).await.as_deref(), Some("0"), "{sql}");
    }
}

#[tokio::test]
async fn a_script_that_saved_something_before_the_rollback_is_asked_to_be_checked() {
    let db = pg_db().await;
    table_t(&db).await;
    let (kept, lost) = (
        "INSERT INTO t VALUES (1000, 'x')",
        "INSERT INTO t VALUES (1001, 'x')",
    );
    for (nth, before) in [
        format!("{kept}; BEGIN"),
        format!("BEGIN; {kept}; COMMIT; BEGIN"),
        format!("BEGIN; {kept}; COMMIT AND CHAIN"),
        format!("DO $$ BEGIN {kept}; END $$; BEGIN"),
    ]
    .iter()
    .enumerate()
    {
        let sql = format!("{before}; {lost}; {FAILS_LATE}; COMMIT");
        let (code, err) = cut_at_one_row(&db, &sql);
        assert_eq!(code, Some(1), "{err}");
        assert!(err.contains(ROLLED_BACK), "{err}");
        assert!(err.contains(OTHERS_RAN), "{sql}: {err}");
        let saved = saved_by_script(&db).await;
        assert_eq!(saved, Some((nth + 1).to_string()), "{sql}");
    }
}

/// Postgres refuses a COMMIT inside a DO or a CALL of an open transaction, so neither can save
/// part of a script that is then rolled back.
#[tokio::test]
async fn a_block_of_code_cannot_commit_the_transaction_it_runs_in() {
    let db = pg_db().await;
    table_t(&db).await;
    let sql = "BEGIN; DO $$ BEGIN INSERT INTO t VALUES (1000, 'x'); COMMIT; END $$";
    let (code, err) = cut_at_one_row(&db, sql);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("2D000"), "{err}");
    assert_eq!(saved_by_script(&db).await.as_deref(), Some("0"));
}

#[tokio::test]
async fn a_late_error_after_two_cut_statements_names_neither() {
    let db = pg_db().await;
    let sql = format!("{FAILS_LATE_MAY_WRITE}; SELECT generate_series(1, 5); SELECT 1");
    let (code, err) = cut_at_one_row(&db, &sql);
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("error: after the script: division by zero (22012)\n"),
        "{err}"
    );
    assert!(err.contains(OTHERS_RAN), "{err}");
}

#[tokio::test]
async fn a_late_error_of_the_last_statement_names_it_without_a_note() {
    let db = pg_db().await;
    let (code, err) = cut_at_one_row(&db, &format!("SELECT 1; {FAILS_LATE_MAY_WRITE}"));
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("error: after statement 2: division by zero (22012)\n"),
        "{err}"
    );
    assert!(!err.contains("other statements"), "{err}");
}

#[tokio::test]
async fn a_late_error_of_the_only_statement_names_it_without_a_note() {
    let db = pg_db().await;
    let (code, err) = cut_at_one_row(&db, FAILS_LATE_MAY_WRITE);
    assert_eq!(code, Some(1), "{err}");
    assert!(
        err.contains("error: after statement 1: division by zero (22012)\n"),
        "{err}"
    );
    assert!(!err.contains("other statements"), "{err}");
}

#[tokio::test]
async fn table_output_and_a_copy_refusal() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let out = dbento_pg(
        &db,
        &ws,
        &["query", "pg", "select id, note from t order by id"],
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id | note\n---+------\n1  | hello\n2  |\n"
    );
    let out = dbento_pg(
        &db,
        &ws,
        &["query", "pg", "copy t from stdin", "--format", "json"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json(&out)["statements"][0]["error"]["code"], "unsupported");
}

#[tokio::test]
async fn run_refuses_an_unguarded_delete_without_a_tty() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[("queries/pg/purge.sql", "DELETE FROM t;\n")]);
    let out = dbento_pg(
        &db,
        &ws,
        &["run", "queries/pg/purge.sql", "--format", "json"],
    );
    assert_eq!(out.status.code(), Some(2));
    let st = &json(&out)["statements"][0];
    assert_eq!(
        (st["status"].as_str(), st["reason"].as_str()),
        (Some("refused"), Some("delete_without_where"))
    );
    assert_eq!(
        db.scalar("SELECT count(*) FROM t").await.as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn a_wrong_secret_is_a_connect_error() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    let out = dbento()
        .current_dir(ws.path())
        .env(SECRET_VAR, "wrong-secret")
        .args(["query", "pg", "select 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("password authentication failed") && !err.contains("wrong-secret"),
        "{err}"
    );
    assert!(out.stdout.is_empty());
}

#[test]
fn a_failed_connect_without_a_secret_prints_the_hint() {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let toml = format!(
        "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = {port}\ndatabase = \"d\"\nuser = \"u\"\n"
    );
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let out = dbento()
        .current_dir(ws.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env_remove("DBENTO_SECRET_PG")
        .args(["query", "pg", "select 1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    for part in [
        "hint:",
        "dbento secret set pg",
        "DBENTO_SECRET_PG",
        "disabled by DBENTO_TEST_NO_KEYCHAIN",
    ] {
        assert!(err.contains(part), "{part}: {err}");
    }
}

#[tokio::test]
async fn query_writes_postgres_csv() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "query",
            "pg",
            "select id, note from t order by id",
            "--format",
            "csv",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "id,note\n1,hello\n2,\n"
    );
}

#[tokio::test]
async fn run_executes_a_saved_postgres_query() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(
        &db,
        &[(
            "queries/pg/add.sql",
            "INSERT INTO t VALUES (3, 'three');\nSELECT count(*) AS n FROM t;\n",
        )],
    );
    let out = dbento_pg(&db, &ws, &["run", "queries/pg/add.sql", "--format", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = &json(&out)["statements"];
    assert_eq!(s[0]["rows_affected"], 1);
    assert_eq!(s[1]["rows"], serde_json::json!([["3"]]));
    assert_eq!(
        db.scalar("SELECT note FROM t WHERE id = 3")
            .await
            .as_deref(),
        Some("three")
    );
}

#[cfg(unix)]
#[test]
fn ctrl_c_during_a_slow_connect_exits_1() {
    use std::time::{Duration, Instant};
    // 10.255.255.1 drops SYNs, so the connect hangs until the press.
    let toml = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"10.255.255.1\"\n\
                database = \"d\"\nuser = \"u\"\n";
    let ws = write_tree(&[("dbento.toml", toml)]);
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .current_dir(ws.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env("DBENTO_SECRET_PG", "p")
        .args(["query", "pg", "select 1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none(), "connect ended early");
    let pid = child.id().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let started = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if started.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            panic!("dbento did not exit after Ctrl-C during connect");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert_eq!(status.code(), Some(1), "{status:?}: {err}");
    assert!(err.contains("interrupted"), "{err}");
}

#[test]
fn a_zero_timeout_flag_is_a_connect_error() {
    let toml = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"10.255.255.1\"\n\
                database = \"d\"\nuser = \"u\"\n";
    let ws = write_tree(&[("dbento.toml", toml)]);
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("dbento"))
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .current_dir(ws.path())
        .env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .env("DBENTO_SECRET_PG", "p")
        .args(["query", "pg", "select 1", "--timeout", "0s"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Bounded: a check that misses lets the connect hang on the blackholed host.
    let started = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if started.elapsed() > std::time::Duration::from_secs(10) {
            let _ = child.kill();
            panic!("dbento tried to connect with a zero timeout");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert_eq!(status.code(), Some(3), "{err}");
    assert!(err.contains("statement timeout"), "{err}");
}

#[tokio::test]
async fn a_read_only_postgres_query_refuses_writes_and_transaction_control() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let args = [
        "query",
        "pg",
        "select count(*) from t; delete from t where id = 1",
        "--read-only",
        "--format",
        "json",
    ];
    let out = dbento_pg(&db, &ws, &args);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let s = &json(&out)["statements"];
    assert_eq!(s[0]["rows"], serde_json::json!([["2"]]));
    assert_eq!(s[1]["error"]["code"], "read_only");
    let out = dbento_pg(
        &db,
        &ws,
        &["query", "pg", "commit", "--read-only", "--format", "json"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json(&out)["statements"][0]["error"]["code"], "unsupported");
    assert_eq!(
        db.scalar("select count(*) from t").await.as_deref(),
        Some("2")
    );
}

#[tokio::test]
async fn a_truncated_last_read_only_statement_ends_the_script_promptly() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    // About 30 s of slow rows: draining them would hit the cap and close the session.
    let slow = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300)";
    {
        let extra = "--read-only";
        let args = [
            "query",
            "pg",
            slow,
            "--max-rows",
            "1",
            "--format",
            "json",
            extra,
        ];
        let started = std::time::Instant::now();
        let out = dbento_pg(&db, &ws, &args);
        let waited = started.elapsed();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{extra:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let s = json(&out)["statements"].clone();
        assert_eq!(s.as_array().unwrap().len(), 1, "{extra:?}: {s}");
        assert_eq!(s[0]["truncated"], true, "{extra:?}: {s}");
        assert!(
            waited < std::time::Duration::from_secs(5),
            "{extra:?}: {waited:?}"
        );
    }
}

#[tokio::test]
async fn a_truncated_last_read_write_statement_past_the_cap_reports_the_session_closed() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    // It may write through a function, so it is drained, and 30 s of rows outlast the cap.
    let slow = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300)";
    let args = ["query", "pg", slow, "--max-rows", "1", "--format", "json"];
    let started = std::time::Instant::now();
    let out = dbento_pg(&db, &ws, &args);
    let waited = started.elapsed();
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = json(&out);
    let s = doc["statements"].clone();
    assert_eq!(s.as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(s[0]["truncated"], true, "{s}");
    // The stop is known only once the script ends, so it is the run's error, not a statement 2.
    // The code stays the contract's; the message says why the session closed.
    assert_eq!(doc["error"]["code"], "session_closed", "{doc}");
    assert_eq!(doc["error"]["message"], STOPPED_AT_CAP, "{doc}");
    assert!(
        waited >= std::time::Duration::from_millis(9500),
        "{waited:?}"
    );
}

/// What the CLI says when a cut-short statement that may write outlasts the drain cap.
const STOPPED_AT_CAP: &str = "the statement was still running when the row limit was hit, \
    so it was stopped and any writes it made were rolled back; \
    use --read-only for plain reads";

#[tokio::test]
async fn a_truncated_read_write_statement_past_the_cap_says_why_on_stderr() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    let slow = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300)";
    let out = dbento_pg(&db, &ws, &["query", "pg", slow, "--max-rows", "1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("error: after statement 1: {STOPPED_AT_CAP}")),
        "{stderr}"
    );
    assert!(!stderr.contains("statement 2"), "{stderr}");
    assert!(!stderr.contains("the session is closed"), "{stderr}");
}

#[tokio::test]
async fn a_truncated_read_write_statement_past_the_cap_mid_script_is_not_the_next_ones_error() {
    let db = pg_db().await;
    let ws = workspace(&db, &[]);
    let script = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300); SELECT 1";
    let args = ["query", "pg", script, "--max-rows", "1", "--format", "json"];
    let out = dbento_pg(&db, &ws, &args);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    // Draining the first statement hit the cap; the second never ran, so it reports nothing.
    let doc = json(&out);
    assert_eq!(doc["statements"].as_array().unwrap().len(), 1, "{doc}");
    assert_eq!(doc["error"]["code"], "session_closed", "{doc}");
    assert_eq!(doc["error"]["message"], STOPPED_AT_CAP, "{doc}");
    assert!(
        stderr.contains(&format!("error: after statement 1: {STOPPED_AT_CAP}")),
        "{stderr}"
    );
    assert!(!stderr.contains("statement 2"), "{stderr}");
}

#[tokio::test]
async fn truncate_and_drop_are_refused_without_a_terminal_and_run_with_yes() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    for (sql, reason) in [("truncate t", "truncate"), ("drop table t", "drop")] {
        let out = dbento_pg(&db, &ws, &["query", "pg", sql, "--format", "json"]);
        assert_eq!(out.status.code(), Some(2), "{sql}");
        assert_eq!(json(&out)["statements"][0]["reason"], reason, "{sql}");
    }
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "query",
            "pg",
            "truncate t; drop table t",
            "--format",
            "json",
            "--yes",
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let gone: bool = db
        .admin()
        .await
        .query_one("SELECT to_regclass('public.t') IS NULL", &[])
        .await
        .unwrap()
        .get(0);
    assert!(gone);
}

#[tokio::test]
async fn a_truncated_write_whose_commit_fails_exits_non_zero() {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE p(a int PRIMARY KEY);
             CREATE TABLE c(a int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        )
        .await
        .unwrap();
    let ws = workspace(&db, &[]);
    // No parent row exists, so the commit after the cut-short result fails its deferred check.
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "query",
            "pg",
            "INSERT INTO c SELECT generate_series(1, 100) RETURNING a",
            "--max-rows",
            "1",
            "--format",
            "json",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("23503"), "{stderr}");
    // The statement's own object was already streamed as ok, so the run carries the error.
    let doc = json(&out);
    assert_eq!(doc["statements"][0]["truncated"], true);
    assert_eq!(doc["error"]["code"], "23503", "{doc}");
    assert!(doc["error"]["message"].is_string(), "{doc}");
}

#[tokio::test]
async fn a_truncated_write_whose_commit_fails_mid_script_marks_the_json_run_failed() {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE p(a int PRIMARY KEY);
             CREATE TABLE c(a int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
        )
        .await
        .unwrap();
    let ws = workspace(
        &db,
        &[(
            "queries/w.sql",
            "INSERT INTO c SELECT generate_series(1, 100) RETURNING a;\nSELECT 1;\n",
        )],
    );
    // The failed commit stays unreported past the next statement, until the session closes.
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "run",
            "queries/w.sql",
            "--conn",
            "pg",
            "--max-rows",
            "1",
            "--format",
            "json",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let doc = json(&out);
    assert_eq!(doc["error"]["code"], "23503", "{doc}");
}

#[tokio::test]
async fn a_clean_json_run_has_no_run_error() {
    let db = pg_db().await;
    table_t(&db).await;
    let ws = workspace(&db, &[]);
    let out = dbento_pg(
        &db,
        &ws,
        &[
            "query",
            "pg",
            "insert into t values (3, 'x')",
            "--max-rows",
            "1",
            "--format",
            "json",
        ],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(json(&out).get("error").is_none());
}

const UNCONFIRMED: &str = "the connection closed before the database confirmed the last write, \
                           so it may or may not have been saved; check the data before running \
                           it again";

/// Runs an insert whose rows are cut by the row limit while its commit still runs: the deferred
/// trigger swallows the drain cap's cancel, so the session closes before the write is confirmed. It
/// sleeps in one go, since a cancel between two sleeps would stop the write.
async fn cut_insert(then: &str, format: &str) -> std::process::Output {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute(
            "CREATE TABLE t(v text); \
             CREATE FUNCTION linger() RETURNS trigger LANGUAGE plpgsql AS $$ \
             DECLARE until timestamptz := clock_timestamp() + interval '16 s'; BEGIN \
               WHILE clock_timestamp() < until LOOP \
                 BEGIN PERFORM pg_sleep(greatest(0, \
                   extract(epoch FROM until - clock_timestamp())::float8)); \
                 EXCEPTION WHEN query_canceled THEN NULL; END; \
               END LOOP; \
               RETURN NULL; END $$; \
             CREATE CONSTRAINT TRIGGER lingers AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED \
             FOR EACH ROW WHEN (NEW.v LIKE 'last%') EXECUTE FUNCTION linger()",
        )
        .await
        .unwrap();
    let ws = workspace(&db, &[]);
    // The rows are wide, so they never all fit in the buffers and the cut meets a live commit.
    let sql = format!(
        "INSERT INTO t SELECT CASE WHEN i = 5 THEN 'last' ELSE '' END || repeat('x', 10000) \
         FROM generate_series(1, 5) i RETURNING v{then}"
    );
    let args = ["query", "pg", &sql, "--max-rows", "1", "--format", format];
    dbento_pg(&db, &ws, &args)
}

#[tokio::test]
async fn a_cut_write_that_outlives_the_drain_cap_is_marked_unconfirmed_in_json() {
    let out = cut_insert("", "json").await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let doc = json(&out);
    assert_eq!(
        doc["error"],
        serde_json::json!({
            "code": "session_closed",
            "message": UNCONFIRMED,
            "write_unconfirmed": true,
        })
    );
    let statements = doc["statements"].as_array().unwrap();
    assert_eq!(statements.len(), 1, "no statement past the end is blamed");
    assert_eq!(statements[0]["status"], "ok");
    assert!(stderr.contains(UNCONFIRMED), "{stderr}");
}

#[tokio::test]
async fn a_cut_write_is_blamed_on_its_own_statement_when_another_follows() {
    let out = cut_insert("; SELECT 2", "table").await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let want = format!("error: after statement 1: {UNCONFIRMED}\n");
    assert!(stderr.ends_with(&want), "{stderr}");
    assert!(!stderr.contains("statement 2"), "{stderr}");
}

/// A TCP relay on a free local port whose live connections a test can cut without the server
/// answering anything. The copying threads end with their sockets, the accepting one with the
/// test process.
struct Relay {
    port: u16,
    live: std::sync::Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
}

impl Relay {
    fn to(host: &str, port: u16) -> Relay {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let local = listener.local_addr().unwrap().port();
        let live = std::sync::Arc::<std::sync::Mutex<Vec<_>>>::default();
        let (host, sockets) = (host.to_owned(), std::sync::Arc::clone(&live));
        std::thread::spawn(move || {
            while let Ok((client, _)) = listener.accept() {
                let server = std::net::TcpStream::connect((host.as_str(), port)).unwrap();
                for (from, to) in [(&client, &server), (&server, &client)] {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    std::thread::spawn(move || {
                        let _ = std::io::copy(&mut from, &mut to);
                        let _ = to.shutdown(std::net::Shutdown::Write);
                    });
                }
                sockets.lock().unwrap().extend([client, server]);
            }
        });
        Relay { port: local, live }
    }

    /// Closes both ends of every live connection.
    fn cut(&self) {
        for socket in self.live.lock().unwrap().drain(..) {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[tokio::test]
async fn a_read_whose_connection_is_cut_is_not_called_an_unconfirmed_write() {
    let db = pg_db().await;
    let relay = Relay::to(db.host(), db.port());
    let direct = format!("host = \"{}\"\nport = {}\n", db.host(), db.port());
    let toml = db.connection_toml("pg", "");
    assert!(toml.contains(&direct), "{toml}");
    let routed = format!("host = \"127.0.0.1\"\nport = {}\n", relay.port);
    let toml = format!("dbento = 1\n{}", toml.replace(&direct, &routed));
    let ws = write_tree(&[("dbento.toml", toml.as_str())]);
    let mut cmd = dbento();
    cmd.current_dir(ws.path())
        .env(SECRET_VAR, db.password())
        .args(["query", "pg", "SELECT pg_sleep(30)", "--format", "json"]);
    let run = tokio::task::spawn_blocking(move || cmd.output().unwrap());
    // Cut only once the server is running the read, so the loss is met mid-statement.
    let running = "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' \
                   AND datname = current_database() AND query LIKE 'SELECT pg_sleep(30)%'";
    let started = std::time::Instant::now();
    while db.scalar(running).await.as_deref() != Some("1") {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the read never started"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    relay.cut();
    let out = run.await.unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let doc = json(&out);
    let error = &doc["statements"][0]["error"];
    assert_eq!(error["code"], "session_closed", "{doc}");
    assert!(error.get("write_unconfirmed").is_none(), "{doc}");
    for text in [doc.to_string(), stderr.into_owned()] {
        assert!(!text.contains("may not have been saved"), "{text}");
    }
}

/// What a procedure committed before it raised stays, unless a transaction of the script undoes it.
#[tokio::test]
async fn an_error_after_a_procedure_committed_is_marked_unconfirmed() {
    let db = pg_db().await;
    let setup = "CREATE TABLE t(a int PRIMARY KEY); \
                 CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN \
                 INSERT INTO t VALUES (1); COMMIT; RAISE EXCEPTION 'stopped half way'; END $$; \
                 CREATE PROCEDURE q() LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'stopped half way'; END $$";
    db.admin().await.batch_execute(setup).await.unwrap();
    let ws = workspace(&db, &[]);
    for (sql, index, code, marked) in [
        ("CALL p()", 0, "P0001", true),
        ("BEGIN; CALL q()", 1, "P0001", false),
        ("INSERT INTO t VALUES (1)", 0, "23505", false),
        ("CALL missing()", 0, "42883", false),
    ] {
        let out = dbento_pg(&db, &ws, &["query", "pg", sql, "--format", "json"]);
        assert_eq!(out.status.code(), Some(1), "{sql}");
        let doc = json(&out);
        let error = &doc["statements"][index]["error"];
        assert_eq!(error["code"], code, "{sql}: {doc}");
        assert_eq!(error["write_unconfirmed"] == true, marked, "{sql}: {doc}");
        let message = error["message"].as_str().unwrap();
        assert_eq!(message.contains("may or may not"), marked, "{message}");
        assert!(
            !message.contains(code),
            "the code has its own key: {message}"
        );
    }
    assert_eq!(
        db.scalar("SELECT count(*) FROM t").await.as_deref(),
        Some("1")
    );
}
