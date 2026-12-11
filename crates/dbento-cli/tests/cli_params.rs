//! `--param` and `--param-null` on `dbento query` and `dbento run`.
use crate::common::{dbento, query_json, sqlite_ws, write_tree};
use dbento_testkit::{SECRET_VAR, pg_db};
use serde_json::json;

const OFFLINE: &str = "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db.invalid\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.my]\nengine = \"mysql\"\nhost = \"db.invalid\"\ndatabase = \"d\"\nuser = \"u\"\n";

/// Exit code and stderr of `dbento query <conn> <sql> <extra>` in an offline workspace.
fn offline(conn: &str, sql: &str, extra: &[&str]) -> (Option<i32>, String) {
    let ws = write_tree(&[("dbento.toml", OFFLINE)]);
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", conn, sql])
        .args(extra)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn sqlite_binds_flags_by_name_and_number() {
    let ws = sqlite_ws("");
    let (code, doc) = query_json(
        ws.path(),
        "SELECT :a AS a, ? AS b, :e AS e",
        &["--param", "a=x", "--param-null", "2", "--param", ":e="],
    );
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["statements"][0]["rows"], json!([["x", null, ""]]));
    let (code, doc) = query_json(
        ws.path(),
        "SELECT :a, @b, $c",
        &["--param", ":a=1", "--param", "@b=2", "--param", "$c=3"],
    );
    assert_eq!(code, 0, "{doc}");
    assert_eq!(doc["statements"][0]["rows"], json!([["1", "2", "3"]]));
}

#[test]
fn a_bare_number_never_names_a_named_parameter() {
    let ws = sqlite_ws("");
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "lite", "SELECT $1", "--param", "1=x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("1 match no parameter"));
}

#[test]
fn every_parameter_problem_exits_3_before_connecting() {
    for (conn, sql, extra, says) in [
        ("pg", "SELECT :id", &[][..], "no value for :id"),
        (
            "pg",
            "SELECT :id",
            &["--param", "id=1", "--param", "zz=2"][..],
            "zz match no parameter",
        ),
        (
            "pg",
            "SELECT :id",
            &["--param", "id=1", "--param", ":id=2"][..],
            "parameter :id is given twice",
        ),
        (
            "pg",
            "SELECT :id",
            &["--param", "id"][..],
            "a --param takes NAME=VALUE",
        ),
        (
            "pg",
            "SELECT $1, $3",
            &["--param", "1=a", "--param", "3=b"][..],
            "$3 leaves $2 unnumbered",
        ),
        (
            "my",
            "SELECT ?",
            &["--param", "1=a"][..],
            "parameters are not supported on mysql yet",
        ),
    ] {
        let (code, err) = offline(conn, sql, extra);
        assert_eq!(code, Some(3), "{sql} {extra:?}: {err}");
        assert!(err.contains(says), "{sql} {extra:?}: {err}");
        assert!(!err.contains("db.invalid"), "nothing connected: {err}");
    }
}

#[test]
fn a_malformed_param_never_echoes_its_value() {
    let (code, err) = offline("pg", "SELECT :id", &["--param", "hunter2-secret"]);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("a --param takes NAME=VALUE"), "{err}");
    assert!(!err.contains("hunter2"), "{err}");
}

#[test]
fn a_param_null_with_a_value_never_echoes_it() {
    let (code, err) = offline("pg", "SELECT :pw", &["--param-null", "pw=hunter2-secret"]);
    assert_eq!(code, Some(3), "{err}");
    assert!(err.contains("a --param-null takes NAME only"), "{err}");
    assert!(!err.contains("hunter2"), "{err}");
}

#[cfg(feature = "duckdb")]
#[test]
fn duckdb_refuses_params_before_opening() {
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"missing/app.duckdb\"\n",
    )]);
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "duck", "SELECT ?", "--param", "1=a"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("parameters are not supported on duckdb yet")
    );
}

#[tokio::test]
async fn postgres_binds_flags_on_query_and_run() {
    let db = pg_db().await;
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", ""));
    let ws = write_tree(&[
        ("dbento.toml", toml.as_str()),
        (
            "queries/pg/q.sql",
            "SELECT :id::int + 1 AS n, $1::text AS t",
        ),
    ]);
    for args in [
        vec!["query", "pg", "SELECT :id::int + 1 AS n, $1::text AS t"],
        vec!["run", "queries/pg/q.sql"],
    ] {
        let out = dbento()
            .current_dir(ws.path())
            .env(SECRET_VAR, db.password())
            .args(&args)
            .args(["--param", "id=41", "--param", "1=x", "--format", "json"])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            doc["statements"][0]["rows"],
            json!([["42", "x"]]),
            "{args:?}"
        );
    }
}

#[test]
fn run_takes_params_from_a_file() {
    let ws = sqlite_ws("");
    std::fs::create_dir_all(ws.path().join("queries/lite")).unwrap();
    std::fs::write(
        ws.path().join("queries/lite/q.sql"),
        "SELECT typeof(:n) AS t",
    )
    .unwrap();
    let out = dbento()
        .current_dir(ws.path())
        .args([
            "run",
            "queries/lite/q.sql",
            "--param",
            "n=5",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["statements"][0]["rows"], json!([["integer"]]));
}
