use crate::common::{count, dbento, sqlite_ws};

fn query(ws: &tempfile::TempDir, args: &[&str]) -> (i32, Vec<u8>, String) {
    let out = dbento()
        .current_dir(ws.path())
        .arg("query")
        .arg("lite")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        out.stdout,
        String::from_utf8(out.stderr).unwrap(),
    )
}

const TABLE: &str = "CREATE TABLE t(id INTEGER, name TEXT); INSERT INTO t VALUES (1, 'it''s');";

#[test]
fn jsonl_writes_one_object_per_row() {
    let ws = sqlite_ws("");
    let (code, out, err) = query(
        &ws,
        &[
            "select 1 as id, 'a' as note union all select 2, null",
            "--format",
            "jsonl",
        ],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "{\"id\": 1, \"note\": \"a\"}\n{\"id\": 2, \"note\": null}\n"
    );
}

#[test]
fn markdown_separates_results_with_a_blank_line() {
    let ws = sqlite_ws("");
    let (code, out, err) = query(
        &ws,
        &["select 1 as a; select 'x|y' as b", "--format", "markdown"],
    );
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "| a |\n| --- |\n| 1 |\n\n| b |\n| --- |\n| x\\|y |\n"
    );
}

#[test]
fn sql_inserts_into_the_named_or_the_single_source_table() {
    let ws = sqlite_ws(TABLE);
    let want = "INSERT INTO main.t (id, name) VALUES (1, 'it''s');\n";
    let (code, out, err) = query(
        &ws,
        &["select id, name from t", "--format", "sql", "--table", "t"],
    );
    assert_eq!(
        (code, String::from_utf8(out).unwrap().as_str()),
        (0, want),
        "{err}"
    );
    let (code, out, err) = query(&ws, &["select id, name from t", "--format", "sql"]);
    assert_eq!(
        (code, String::from_utf8(out).unwrap().as_str()),
        (0, want),
        "{err}"
    );
}

#[test]
fn sql_without_a_table_and_table_without_sql_are_usage_errors() {
    let ws = sqlite_ws(TABLE);
    let (code, out, err) = query(&ws, &["select 1 as a", "--format", "sql"]);
    assert_eq!(code, 3, "{err}");
    assert!(
        out.is_empty() && err.contains("--format sql needs --table"),
        "{err}"
    );
    let (code, _, err) = query(&ws, &["select 1 as a", "--format", "csv", "--table", "t"]);
    assert_eq!(code, 3, "{err}");
    assert!(
        err.contains("--table works only with --format sql"),
        "{err}"
    );
}

#[test]
fn xlsx_writes_one_workbook_and_refuses_a_script_before_running_it() {
    let ws = sqlite_ws(TABLE);
    let (code, out, err) = query(&ws, &["select id, name from t", "--format", "xlsx"]);
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with(b"PK\x03\x04"), "a zip");
    let (code, out, err) = query(
        &ws,
        &[
            "insert into t values (9, 'x'); select 1",
            "--format",
            "xlsx",
        ],
    );
    assert_eq!(code, 3, "{err}");
    assert!(
        out.is_empty() && err.contains("xlsx output holds one statement's result"),
        "{err}"
    );
    assert_eq!(
        count(&ws, "select count(*) from t where id = 9"),
        0,
        "nothing ran"
    );
}

#[test]
fn max_rows_cuts_a_new_format_and_says_so() {
    let ws = sqlite_ws("");
    let sql = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 10) SELECT x FROM r";
    let (code, out, err) = query(&ws, &[sql, "--format", "jsonl", "--max-rows", "3"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(String::from_utf8(out).unwrap().lines().count(), 3);
    assert!(err.contains("statement 1 truncated by --max-rows"), "{err}");
}

#[cfg(feature = "redis")]
#[test]
fn sql_on_an_engine_without_insert_says_so_before_connecting() {
    // Port 1 never answers, so only a check made before connecting can produce the message.
    let ws = crate::common::write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.rd]\nengine = \"redis\"\nhost = \"127.0.0.1\"\nport = 1\n\
         database = \"0\"\nsecret = \"none\"\n",
    )]);
    let out = dbento()
        .current_dir(ws.path())
        .args(["query", "rd", "GET k", "--format", "sql", "--table", "t"])
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        out.stdout.is_empty() && err.contains("redis has no SQL INSERT output"),
        "{err}"
    );
    assert!(!err.contains("needs --table"), "{err}");
}

// A full disk under stdout makes the XLSX writer's close fail after the statement already has.
#[cfg(target_os = "linux")]
#[test]
fn a_statement_error_is_noted_even_when_closing_its_output_fails() {
    let ws = sqlite_ws("");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_dbento"))
        .env(
            "DBENTO_STATE_DIR",
            dbento_testkit::fresh_state_dir(std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))),
        )
        .env_remove("DBENTO_TEST_ASSUME_TTY")
        .current_dir(ws.path())
        .args([
            "query",
            "lite",
            "select 1 as a union all select abs(-9223372036854775807 - 1)",
            "--format",
            "xlsx",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::fs::File::create("/dev/full").unwrap())
        .output()
        .unwrap();
    let err = String::from_utf8(out.stderr).unwrap();
    assert_ne!(out.status.code(), Some(0), "{err}");
    assert!(
        err.contains("error: statement 1: integer overflow"),
        "{err}"
    );
}
