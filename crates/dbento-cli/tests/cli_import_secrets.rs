//! `dbento import` on sources whose fields hold a login: no output and no file shows it.
use crate::common::{dbento, write_tree};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Output;
use tempfile::TempDir;

/// Stands for the password in every field below.
const MARK: &str = "zq9marker7";
const NOTE: &str = "may_hold_secret: the field may hold a password, so the connection was not imported. Correct it in the other client and import again.";

fn import(source: &str, dir: &Path, ws: &Path, extra: &[&str]) -> Output {
    let jetbrains = TempDir::new().unwrap();
    let mut cmd = dbento();
    cmd.env("DBENTO_TEST_NO_KEYCHAIN", "1")
        .arg("--workspace")
        .arg(ws)
        .args(["import", source])
        .arg(dir)
        .args(extra);
    // Never the machine's own JetBrains folder.
    if source == "datagrip" {
        cmd.arg("--jetbrains-config").arg(jetbrains.path());
    }
    cmd.output().unwrap()
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            out.extend(files(&path));
        }
        out.push(path);
    }
    out
}

/// Runs the import as a table, as JSON and as a dry run of each, and searches all it leaves.
fn assert_no_login_shows(source: &str, dir: &Path) {
    for extra in [
        &[][..],
        &["--format", "json"],
        &["--dry-run"],
        &["--dry-run", "--format", "json"],
    ] {
        let ws = TempDir::new().unwrap();
        let out = import(source, dir, ws.path(), extra);
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout).to_lowercase(),
            String::from_utf8_lossy(&out.stderr).to_lowercase(),
        );
        assert!(out.status.success(), "{source} {extra:?}: {stderr}");
        assert!(!stdout.contains(MARK), "{source} {extra:?}: {stdout}");
        assert!(!stderr.contains(MARK), "{source} {extra:?}: {stderr}");
        for path in files(ws.path()) {
            let shown = path.display().to_string().to_lowercase();
            assert!(!shown.contains(MARK), "{source} {extra:?}: {shown}");
            if path.ends_with("dbento.toml") {
                let text = std::fs::read_to_string(&path).unwrap().to_lowercase();
                assert!(!text.contains(MARK), "{source} {extra:?}: {text}");
            }
        }
    }
}

/// A DBeaver connection called `name` with one part of it replaced.
fn dbeaver_connection(name: &str, at: &str, text: &str) -> Value {
    let mut c = json!({"provider": "postgresql", "driver": "postgres-jdbc", "name": name,
        "folder": "Prod", "configuration": {"host": "db.example", "database": "shop",
        "auth-model": "native", "color": "0,0,255",
        "properties": {"user": "clerk", "currentSchema": "app"}}});
    *c.pointer_mut(at).unwrap() = json!(text);
    c
}

fn dbeaver_project() -> TempDir {
    let fields = [
        ("/driver", "u:zq9marker7@h"),
        ("/name", "u:zq9marker7@h"),
        ("/folder", "u:zq9marker7@h"),
        ("/configuration/host", "zq9marker7@h"),
        ("/configuration/database", "x?password=zq9marker7"),
        ("/configuration/auth-model", "u:zq9marker7@h"),
        ("/configuration/color", "u:zq9marker7@h"),
        ("/configuration/properties/user", "u%3Azq9marker7%40h"),
        (
            "/configuration/properties/currentSchema",
            "h;password=zq9marker7",
        ),
    ];
    let mut connections = json!({});
    for (i, (at, text)) in fields.iter().enumerate() {
        connections[format!("c{i}")] = dbeaver_connection(&format!("Shop {i}"), at, text);
    }
    let sources = json!({"connections": connections}).to_string();
    write_tree(&[
        (".dbeaver/data-sources.json", &sources),
        ("Scripts/x;password=zq9marker7.sql", "select 1;\n"),
    ])
}

fn datagrip_project() -> TempDir {
    let source = |uuid: &str, name: &str, group: &str, url: &str| {
        format!(
            r#"<data-source name="{name}" uuid="{uuid}" group="{group}"><driver-ref>mysql.8</driver-ref><jdbc-url>{url}</jdbc-url></data-source>"#
        )
    };
    let sources = [
        source("a", "u:zq9marker7@h", "Prod", "jdbc:mysql://c@h/d"),
        source("b", "B", "u:zq9marker7@h", "jdbc:mysql://c@h/d"),
        source("c", "C", "Prod", "jdbc:mysql://u:12/zq9marker7@h"),
        source(
            "d",
            "D",
            "Prod",
            "jdbc:mysql://c@h/d?password=a&amp;zq9marker7",
        ),
        source(
            "e",
            "E",
            "Prod",
            "jdbc:mysql://c@h/d%3Fpassword%3Dzq9marker7",
        ),
    ];
    let xml = format!(
        r#"<project version="4"><component name="DataSourceManagerImpl">{}</component></project>"#,
        sources.concat()
    );
    write_tree(&[
        (".idea/dataSources.xml", &xml),
        ("queries/x;password=zq9marker7.sql", "select 1;\n"),
    ])
}

fn beekeeper_folder() -> TempDir {
    let dir = TempDir::new().unwrap();
    let db = rusqlite::Connection::open(dir.path().join("app.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE saved_connection (id integer PRIMARY KEY, name varchar, connectionType varchar,
           host varchar, username varchar, defaultDatabase varchar, labelColor varchar);
         CREATE TABLE favorite_query (id integer PRIMARY KEY, title varchar, text text);
         INSERT INTO favorite_query VALUES (1, 'u:zq9marker7@h', 'select 1');
         INSERT INTO saved_connection VALUES
           (1, 'u:zq9marker7@h', 'postgresql', 'h', 'c', 'd', 'red'),
           (2, 'B', 'u:zq9marker7@h', 'h', 'c', 'd', 'red'),
           (3, 'C', 'postgresql', 'zq9marker7@h', 'c', 'd', 'red'),
           (4, 'D', 'mysql', 'h', 'u:zq9marker7', 'd', 'red'),
           (5, 'E', 'mysql', 'h', 'c', 'h;password=zq9marker7', 'red'),
           (6, 'F', 'sqlite', '', '', 'x?password=zq9marker7', 'red'),
           (7, 'G', 'mysql', 'h', 'c', 'd', 'u:zq9marker7@h');",
    )
    .unwrap();
    dir
}

#[test]
fn a_login_in_a_dbeaver_field_never_shows() {
    assert_no_login_shows("dbeaver", dbeaver_project().path());
}

#[test]
fn a_login_in_a_datagrip_field_never_shows() {
    assert_no_login_shows("datagrip", datagrip_project().path());
}

#[test]
fn a_login_in_a_beekeeper_column_never_shows() {
    assert_no_login_shows("beekeeper", beekeeper_folder().path());
}

fn one_bad_host() -> TempDir {
    let bad = dbeaver_connection("Shop", "/configuration/host", "u:zq9marker7@h");
    let sources = json!({"connections": {"c": bad}}).to_string();
    write_tree(&[(".dbeaver/data-sources.json", &sources)])
}

#[test]
fn the_table_names_the_field_and_says_what_to_do_once() {
    let (dir, ws) = (one_bad_host(), TempDir::new().unwrap());
    let out = import("dbeaver", dir.path(), ws.path(), &[]);
    let text = String::from_utf8(out.stdout).unwrap();
    let cells: Vec<Vec<&str>> = text
        .lines()
        .map(|line| line.split_whitespace().filter(|c| *c != "|").collect())
        .collect();
    let row = vec!["data_source", "Shop", "may_hold_secret", "host"];
    assert!(cells.contains(&row), "{text}");
    assert_eq!(text.lines().filter(|l| *l == NOTE).count(), 1, "{text}");
    assert!(!ws.path().join("dbento.toml").exists());
}

#[test]
fn the_json_report_carries_the_code_and_the_field_alone() {
    let (dir, ws) = (one_bad_host(), TempDir::new().unwrap());
    let out = import("dbeaver", dir.path(), ws.path(), &["--format", "json"]);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        doc["skipped"],
        json!([{"kind": "data_source", "from": "Shop", "reason": "may_hold_secret", "detail": "host"}])
    );
    assert_eq!(doc["connections"], json!([]));
    assert_eq!(doc["next_steps"], json!([]));
}

#[test]
fn a_withheld_name_says_which_connection_of_the_file_it_was() {
    let good = dbeaver_connection("Shop", "/configuration/database", "shop");
    let bad = dbeaver_connection("u:zq9marker7@h", "/configuration/host", "zq9marker7@h");
    // Read by id, the second connection comes first; it is counted as the file lists it.
    let sources = format!(r#"{{"connections":{{"z":{good},"a":{bad}}}}}"#);
    let dir = write_tree(&[(".dbeaver/data-sources.json", &sources)]);
    let ws = TempDir::new().unwrap();
    let out = import("dbeaver", dir.path(), ws.path(), &[]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("(name withheld #2) | may_hold_secret | host"),
        "{text}"
    );
    let note = "(name withheld #N): the connection's name may hold a password. N is its place in the source file, counted from 1.";
    assert_eq!(text.lines().filter(|l| *l == note).count(), 1, "{text}");
    assert!(ws.path().join("dbento.toml").exists(), "Shop still imports");
}

#[test]
fn a_skipped_script_gets_its_own_note() {
    let dir = write_tree(&[
        (".dbeaver/data-sources.json", r#"{"connections":{}}"#),
        ("Scripts/x;password=zq9marker7.sql", "select 1;\n"),
    ]);
    let ws = TempDir::new().unwrap();
    let out = import("dbeaver", dir.path(), ws.path(), &[]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("query_name"), "{text}");
    assert!(!text.contains(NOTE), "no connection was skipped: {text}");
    let note = "may_hold_secret: the file or folder name may hold a password, so the query was not imported. Rename it and import again.";
    assert_eq!(text.lines().filter(|l| *l == note).count(), 1, "{text}");
}
