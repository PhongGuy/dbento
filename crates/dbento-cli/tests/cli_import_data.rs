//! `dbento import-data`: a file into a table in one transaction, committed on `--yes` or a
//! terminal's yes and rolled back otherwise.
use crate::common::{count, dbento, sqlite_ws, write_tree};

const T: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, n INTEGER)";

/// `dbento import-data lite t <file> <extra>` in `ws` after writing `text` to `file`.
fn import(
    ws: &tempfile::TempDir,
    file: &str,
    text: &str,
    extra: &[&str],
    tty: Option<&str>,
) -> std::process::Output {
    std::fs::write(ws.path().join(file), text).unwrap();
    let mut cmd = dbento();
    cmd.current_dir(ws.path())
        .args(["import-data", "lite", "t", file])
        .args(extra);
    if let Some(answer) = tty {
        cmd.env("DBENTO_TEST_ASSUME_TTY", "1").write_stdin(answer);
    }
    cmd.output().unwrap()
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn rows(ws: &tempfile::TempDir) -> String {
    let c = rusqlite::Connection::open(ws.path().join("data/app.db")).unwrap();
    c.query_row(
        "SELECT coalesce(group_concat(id || ':' || coalesce(name, '-') || ':' || coalesce(n, '-'), ' ' ORDER BY id), '') FROM t",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

const CSV: &str = "id,name,n\n1,a,3\n2,b,\n";

#[test]
fn yes_commits_without_asking() {
    let ws = sqlite_ws(T);
    let out = import(&ws, "in.csv", CSV, &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(!stderr(&out).contains("[y/N]"));
    assert!(
        stderr(&out).contains("imported 2 rows into main.t on 'lite'"),
        "{}",
        stderr(&out)
    );
    assert_eq!(rows(&ws), "1:a:3 2:b:-");
}

#[test]
fn a_terminal_yes_commits_and_anything_else_rolls_back() {
    for (answer, code, want) in [("y\n", 0, "1:a:3 2:b:-"), ("n\n", 2, ""), ("", 2, "")] {
        let ws = sqlite_ws(T);
        let out = import(&ws, "in.csv", CSV, &[], Some(answer));
        assert_eq!(
            out.status.code(),
            Some(code),
            "{answer:?}: {}",
            stderr(&out)
        );
        assert!(
            stderr(&out).contains("Imported 2 rows into main.t on 'lite'; commit? [y/N]"),
            "{}",
            stderr(&out)
        );
        assert_eq!(rows(&ws), want, "{answer:?}");
        if code == 2 {
            assert!(stderr(&out).contains("rolled back"), "{}", stderr(&out));
        }
    }
}

#[test]
fn without_a_terminal_or_yes_it_refuses_before_connecting() {
    // The connection points nowhere, so any connect would fail with exit 1, not 2.
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.lite]\nengine = \"postgres\"\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\ndatabase = \"d\"\n",
    )]);
    let out = import(&ws, "in.csv", CSV, &[], None);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(stderr(&out).contains("pass --yes"), "{}", stderr(&out));
}

#[test]
fn a_json_file_maps_its_keys_by_name() {
    let ws = sqlite_ws(T);
    let text = r#"[{"name": "a", "id": 1, "n": 3}, {"id": 2, "name": "b", "n": null}]"#;
    let out = import(&ws, "in.json", text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:3 2:b:-");
}

#[test]
fn a_missing_key_fails_with_the_flag_that_relaxes_it() {
    let ws = sqlite_ws(T);
    let text = "{\"id\": 1, \"name\": \"a\"}\n{\"id\": 2}\n";
    let out = import(&ws, "in.jsonl", text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains(
            "record 2 (line 2): the record has no key \"name\"; pass --missing-keys null to read it as NULL"
        ),
        "{}",
        stderr(&out)
    );
    assert_eq!(count(&ws, "select count(*) from t"), 0);
    let out = import(
        &ws,
        "in.jsonl",
        text,
        &["--yes", "--missing-keys", "null"],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:- 2:-:-");
}

#[test]
fn an_unexpected_key_fails_with_the_flag_that_skips_it() {
    let ws = sqlite_ws(T);
    // Discovery reads the first records, so a key that starts late is still a column; the
    // stray key must come after them to be unexpected.
    let mut text: String = (1..=1500).map(|i| format!("{{\"id\": {i}}}\n")).collect();
    text.push_str("{\"id\": 9999, \"zzz\": 1}\n");
    let out = import(&ws, "in.jsonl", &text, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("; pass --extra-keys ignore to skip it"),
        "{}",
        stderr(&out)
    );
    let out = import(
        &ws,
        "in.jsonl",
        &text,
        &["--yes", "--extra-keys", "ignore"],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(count(&ws, "select count(*) from t"), 1501);
}

#[test]
fn by_position_fills_a_headerless_csv_in_column_order() {
    let ws = sqlite_ws(T);
    let out = import(
        &ws,
        "in.txt",
        "1;a;NULL\n2;'b;c';5\n",
        &[
            "--yes",
            "--format",
            "csv",
            "--no-header",
            "--by-position",
            "--delimiter",
            ";",
            "--quote",
            "'",
            "--null",
            "text:NULL",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(rows(&ws), "1:a:- 2:b;c:5");
}

#[test]
fn a_header_that_matches_no_column_is_named() {
    let ws = sqlite_ws(T);
    let out = import(&ws, "in.csv", "id,label\n1,x\n", &["--yes"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("file column \"label\" matches no column of main.t; it is skipped"),
        "{}",
        stderr(&out)
    );
    assert_eq!(rows(&ws), "1:-:-");
    let out = import(&ws, "in2.csv", "a,b\n1,x\n", &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("no file column matches a column of main.t by name"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_schema_qualified_table_and_a_missing_table() {
    let ws = sqlite_ws(T);
    std::fs::write(ws.path().join("in.csv"), CSV).unwrap();
    let out = dbento()
        .current_dir(ws.path())
        .args(["import-data", "lite", "main.t", "in.csv", "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let out = dbento()
        .current_dir(ws.path())
        .args(["import-data", "lite", "nope", "in.csv", "--yes"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
}

#[cfg(feature = "redis")]
#[test]
fn an_engine_without_row_edits_is_refused() {
    let ws = write_tree(&[(
        "dbento.toml",
        "dbento = 1\n[connections.lite]\nengine = \"redis\"\nhost = \"127.0.0.1\"\nport = 1\n",
    )]);
    let out = import(&ws, "in.csv", CSV, &["--yes"], None);
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("importing data is not available on this engine"),
        "{}",
        stderr(&out)
    );
}
