//! Confirmed writes: asked on a terminal, answered by --yes, refused otherwise.
use crate::common::{LITE_TOML, count, dbento, query_json, sqlite_ws};
use tempfile::TempDir;

const T: &str =
    "CREATE TABLE t(id INTEGER, note TEXT); INSERT INTO t VALUES (1, 'hello'), (2, NULL)";

/// `sqlite_ws(T)` with connection `lite` also written `extra`.
fn ws(extra: &str) -> TempDir {
    let ws = sqlite_ws(T);
    std::fs::write(
        ws.path().join("dbento.toml"),
        format!("{LITE_TOML}{extra}\n"),
    )
    .unwrap();
    ws
}

fn tty_query(ws: &TempDir, sql: &str, answer: &str) -> std::process::Output {
    dbento()
        .current_dir(ws.path())
        .env("DBENTO_TEST_ASSUME_TTY", "1")
        .args(["query", "lite", sql, "--format", "json"])
        .write_stdin(answer)
        .output()
        .unwrap()
}

#[test]
fn a_production_write_is_refused_without_a_terminal() {
    let ws = ws("color = \"red\"");
    let (code, doc) = query_json(
        ws.path(),
        "select id from t; update t set note = 'x' where id = 1",
        &[],
    );
    assert_eq!(code, 2, "{doc}");
    let refused = &doc["statements"][1];
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["reason"], "confirm_write");
    assert_eq!(refused["production"], true);
    assert_eq!(count(&ws, "select count(*) from t where note = 'x'"), 0);
}

#[test]
fn a_confirmed_write_off_production_says_production_false() {
    let ws = ws("confirm_writes = true");
    let (code, doc) = query_json(ws.path(), "update t set note = 'x' where id = 1", &[]);
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["statements"][0]["reason"], "confirm_write");
    assert_eq!(doc["statements"][0]["production"], false);
    let out = tty_query(&ws, "update t set note = 'x' where id = 1", "n\n");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("UPDATE may change data on 'lite'; run it? [y/N]")
    );
}

#[test]
fn reads_on_production_and_writes_elsewhere_run_unasked() {
    let red = ws("color = \"red\"");
    let (code, doc) = query_json(red.path(), "select id from t", &[]);
    assert_eq!(code, 0, "{doc}");
    for extra in ["", "color = \"red\"\nconfirm_writes = false"] {
        let w = ws(extra);
        let (code, doc) = query_json(w.path(), "update t set note = 'x' where id = 1", &[]);
        assert_eq!(code, 0, "{extra}: {doc}");
        assert_eq!(
            count(&w, "select count(*) from t where note = 'x'"),
            1,
            "{extra}"
        );
    }
}

#[test]
fn transaction_control_on_production_runs_unasked() {
    let ws = ws("color = \"red\"");
    let (code, doc) = query_json(
        ws.path(),
        "begin; savepoint s; release savepoint s; commit",
        &[],
    );
    assert_eq!(code, 0, "{doc}");
}

#[test]
fn yes_runs_a_confirmed_write() {
    let ws = ws("color = \"red\"");
    let (code, doc) = query_json(
        ws.path(),
        "update t set note = 'x' where id = 1",
        &["--yes"],
    );
    assert_eq!(code, 0, "{doc}");
    assert_eq!(count(&ws, "select count(*) from t where note = 'x'"), 1);
}

#[test]
fn a_terminal_answer_decides_on_production() {
    for (answer, code, changed) in [("y\n", 0, 1), ("n\n", 2, 0), ("", 2, 0)] {
        let ws = ws("color = \"red\"");
        let out = tty_query(&ws, "update t set note = 'x' where id = 1", answer);
        assert_eq!(out.status.code(), Some(code), "{answer:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("UPDATE may change data on production 'lite'; run it? [y/N]"),
            "{answer:?}"
        );
        assert_eq!(
            count(&ws, "select count(*) from t where note = 'x'"),
            changed,
            "{answer:?}"
        );
    }
}

#[test]
fn an_unguarded_write_on_production_asks_once_and_says_production() {
    let ws = ws("color = \"red\"");
    let out = tty_query(&ws, "delete from t", "n\n");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.matches("[y/N]").count(), 1, "{stderr}");
    assert!(
        stderr.contains("DELETE without WHERE on production 'lite'; run it? [y/N]"),
        "{stderr}"
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["statements"][0]["reason"], "delete_without_where");
    assert_eq!(doc["statements"][0]["production"], true);
}

#[test]
fn the_table_notes_name_production() {
    let ws = ws("color = \"red\"");
    for (sql, note) in [
        (
            "insert into t values (3, 'z')",
            "refused: statement 1: INSERT may change data on production 'lite'; pass --yes to run it",
        ),
        (
            "delete from t",
            "refused: statement 1: DELETE without WHERE on production 'lite'; pass --yes to run it",
        ),
    ] {
        let out = dbento()
            .current_dir(ws.path())
            .args(["query", "lite", sql])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{sql}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(note), "{sql}: {stderr}");
    }
    assert_eq!(count(&ws, "select count(*) from t"), 2);
}

#[test]
fn run_refuses_a_production_write_from_a_file() {
    let ws = ws("color = \"red\"");
    std::fs::write(
        ws.path().join("fix.sql"),
        "update t set note = 'x' where id = 1\n",
    )
    .unwrap();
    let out = dbento()
        .current_dir(ws.path())
        .args(["run", "fix.sql", "--conn", "lite", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["statements"][0]["reason"], "confirm_write");
    assert_eq!(count(&ws, "select count(*) from t where note = 'x'"), 0);
}

#[test]
fn a_query_that_calls_pragma_optimize_is_asked_about() {
    let ws = ws("confirm_writes = true");
    let (code, doc) = query_json(ws.path(), "SELECT * FROM pragma_optimize(-2)", &[]);
    assert_eq!(code, 2, "{doc}");
    assert_eq!(doc["statements"][0]["reason"], "confirm_write");
}
