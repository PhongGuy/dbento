//! The opt-ins an MCP export asks of the whole-result pump: no-clobber, owner-only files, row
//! and byte caps with a cut destination, and the refusals of Redis categories and S3 reads.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use super::{
    ExportCancel, ExportJob, ExportProgress, export_statement, names_object_read, refused_category,
};
use crate::export::{ExportCut, ExportError, ExportFormat, ExportOptions};
use crate::{Classification, Session, SessionOptions, Workspace, Writes, connect};

fn quiet(_: ExportProgress) {}

const MANY_ROWS: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 200000) SELECT x FROM r";

fn lite() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    rusqlite::Connection::open(dir.path().join("app.db"))
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

async fn session(ws: &Workspace) -> Session {
    connect(
        ws,
        ws.declared("lite").unwrap(),
        None,
        SessionOptions::default(),
    )
    .await
    .unwrap()
}

fn jsonl(sql: &str, out: &std::path::Path) -> ExportJob {
    ExportJob::new(sql, ExportFormat::JsonLines, out, ExportOptions::default())
}

fn temps(dir: &tempfile::TempDir) -> Vec<String> {
    std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".dbento-export-"))
        .collect()
}

#[tokio::test]
async fn no_clobber_never_replaces_a_file_and_leaves_no_temp() {
    let (dir, ws) = lite();
    let mut s = session(&ws).await;
    let out = dir.path().join("taken.jsonl");
    std::fs::write(&out, "old").unwrap();
    let r = export_statement(
        &mut s,
        jsonl("SELECT 1 AS a", &out).no_clobber(),
        &ExportCancel::new(),
        &quiet,
    )
    .await;
    assert!(
        matches!(
            &r,
            Err(ExportError::Destination(crate::LandError::Exists { .. }))
        ),
        "{r:?}"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
    assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
}

#[cfg(unix)]
#[tokio::test]
async fn a_private_export_is_owner_only() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, ws) = lite();
    let mut s = session(&ws).await;
    let out = dir.path().join("mine.jsonl");
    export_statement(
        &mut s,
        jsonl("SELECT 1 AS a", &out).private().no_clobber(),
        &ExportCancel::new(),
        &quiet,
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::metadata(&out).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[tokio::test]
async fn a_row_cap_commits_to_the_cut_path_and_the_session_runs_on() {
    let (dir, ws) = lite();
    let mut s = session(&ws).await;
    let (out, cut) = (dir.path().join("whole.jsonl"), dir.path().join("cut.jsonl"));
    let job = jsonl(MANY_ROWS, &out)
        .with_caps(10, u64::MAX)
        .cut_to(&cut)
        .no_clobber();
    let summary = export_statement(&mut s, job, &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(
        (summary.rows, summary.truncated),
        (10, Some(ExportCut::Rows))
    );
    assert_eq!(
        summary.columns.iter().map(|c| c.name()).collect::<Vec<_>>(),
        ["x"]
    );
    assert!(!out.exists());
    let text = std::fs::read_to_string(&cut).unwrap();
    assert_eq!(
        (text.lines().count(), text.lines().next()),
        (10, Some("{\"x\": 1}"))
    );
    assert!(temps(&dir).is_empty());
    let again = dir.path().join("again.jsonl");
    export_statement(
        &mut s,
        jsonl("SELECT 2 AS b", &again),
        &ExportCancel::new(),
        &quiet,
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&again).unwrap(), "{\"b\": 2}\n");
}

#[tokio::test]
async fn a_byte_cap_keeps_the_file_within_it_and_whole_lines() {
    let (dir, ws) = lite();
    let mut s = session(&ws).await;
    let (out, cut) = (dir.path().join("whole.jsonl"), dir.path().join("cut.jsonl"));
    let job = jsonl(MANY_ROWS, &out).with_caps(u64::MAX, 100).cut_to(&cut);
    let summary = export_statement(&mut s, job, &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(summary.truncated, Some(ExportCut::Bytes));
    let text = std::fs::read_to_string(&cut).unwrap();
    assert!(text.len() <= 100 && text.ends_with('\n'), "{text:?}");
    for line in text.lines() {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
    assert!(summary.rows >= 5 && summary.rows == text.lines().count() as u64);
}

#[tokio::test]
async fn a_whole_result_goes_to_the_first_path() {
    let (dir, ws) = lite();
    let mut s = session(&ws).await;
    let (out, cut) = (dir.path().join("whole.jsonl"), dir.path().join("cut.jsonl"));
    let job = jsonl("SELECT 'cat' AS c", &out)
        .with_caps(10, 1000)
        .cut_to(&cut)
        .refuse_categories(&["@dangerous"])
        .refuse_object_reads();
    let summary = export_statement(&mut s, job, &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!((summary.rows, summary.truncated), (1, None));
    assert!(out.exists() && !cut.exists());
}

#[test]
fn an_s3_object_read_is_told_from_the_words_the_driver_parses() {
    for sql in [
        "cat 's3://b/k'",
        "  cat s3://b/k",
        "CAT 's3://b/k'",
        "'cat' 's3://b/k'",
        "ls; cat 's3://b/k'",
        "# note\ncat 's3://b/k'",
    ] {
        assert!(names_object_read(sql), "{sql}");
    }
    for sql in [
        "ls",
        "ls -r 's3://b/'",
        "stat 's3://b/k'",
        "ls 's3://b/cat'",
        "",
        "'unterminated",
    ] {
        assert!(!names_object_read(sql), "{sql}");
    }
}

#[test]
fn a_refused_category_is_the_first_of_the_refused_list_the_command_carries() {
    let class = |cats: &[&str]| Classification {
        writes: Writes::No,
        unguarded: Vec::new(),
        transaction_control: false,
        categories: cats.iter().map(|c| (*c).to_owned()).collect(),
        implicit_commit: false,
        session_only: false,
    };
    let refused: &[&'static str] = &["@dangerous", "@blocking"];
    assert_eq!(
        refused_category(&class(&["@read", "@keyspace", "@dangerous"]), refused),
        Some("@dangerous")
    );
    assert_eq!(
        refused_category(&class(&["@blocking", "@dangerous"]), refused),
        Some("@dangerous")
    );
    assert_eq!(refused_category(&class(&["@read", "@fast"]), refused), None);
    assert_eq!(refused_category(&class(&["@dangerous"]), &[]), None);
}
