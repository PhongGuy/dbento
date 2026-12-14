//! The read-only re-run on writable DuckDB sessions over a file.
use super::{ExportCancel, ExportJob, ExportProgress, export_statement};
use crate::export::{ExportError, ExportFormat, ExportOptions, ExportRefusal, ExportSummary};
use crate::session::TestBounds;
use crate::{CellRef, ExecuteError, Limits, Session, SessionOptions, Workspace, connect};

/// A workspace with DuckDB connection `duck` over a file `setup` built.
fn duck(setup: &str) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = ::duckdb::Config::default()
        .enable_autoload_extension(false)
        .unwrap()
        .with("home_directory", dir.path().join("home").to_str().unwrap())
        .unwrap();
    ::duckdb::Connection::open_with_flags(dir.path().join("app.duckdb"), cfg)
        .unwrap()
        .execute_batch(setup)
        .unwrap();
    let toml = "dbento = 1\n[connections.duck]\nengine = \"duckdb\"\npath = \"app.duckdb\"\n";
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

async fn session(ws: &Workspace, opts: SessionOptions) -> Session {
    connect(ws, ws.declared("duck").unwrap(), None, opts)
        .await
        .unwrap()
}

/// Every row of `sql`'s one statement; each cell must be text (cast it in the SQL).
async fn rows(s: &mut Session, sql: &str) -> Result<Vec<Vec<String>>, ExecuteError> {
    let mut script = s.script(sql);
    let pending = script.next().await.expect("one statement")?;
    let mut stream = pending.execute(Limits::default()).await?;
    let mut out = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        for r in 0..batch.len() {
            let row = (0..batch.column_count()).map(|c| {
                let CellRef::Text(t) = batch.cell(r, c) else {
                    panic!("a text cell")
                };
                t.to_owned()
            });
            out.push(row.collect());
        }
    }
    Ok(out)
}

async fn exec(s: &mut Session, sql: &str) {
    rows(s, sql).await.unwrap();
}

async fn one(s: &mut Session, sql: &str) -> String {
    rows(s, sql).await.unwrap().remove(0).remove(0)
}

fn quiet(_: ExportProgress) {}

async fn export(
    s: &mut Session,
    dir: &tempfile::TempDir,
    sql: &str,
) -> Result<ExportSummary, ExportError> {
    let job = ExportJob::new(
        sql,
        ExportFormat::Csv,
        dir.path().join("out.csv"),
        ExportOptions::default(),
    );
    export_statement(s, job, &ExportCancel::new(), &quiet).await
}

const TABLE: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2)";

#[tokio::test]
async fn a_writable_export_reads_then_the_session_writes_again() {
    let (dir, ws) = duck(TABLE);
    let mut s = session(&ws, SessionOptions::default()).await;
    assert_eq!(
        export(&mut s, &dir, "SELECT a FROM t").await.unwrap().rows,
        2
    );
    exec(&mut s, "INSERT INTO t VALUES (3)").await;
    assert_eq!(one(&mut s, "SELECT count(*)::VARCHAR FROM t").await, "3");
}

#[tokio::test]
async fn nextval_fails_and_the_sequence_is_unchanged() {
    let (dir, ws) = duck("CREATE SEQUENCE s");
    let mut s = session(&ws, SessionOptions::default()).await;
    let r = export(&mut s, &dir, "SELECT nextval('s')").await;
    assert!(r.is_err(), "{r:?}");
    assert_eq!(one(&mut s, "SELECT nextval('s')::VARCHAR").await, "1");
}

#[tokio::test]
async fn an_open_transaction_is_refused_and_its_row_survives() {
    let (dir, ws) = duck(TABLE);
    let mut s = session(&ws, SessionOptions::default()).await;
    exec(&mut s, "BEGIN TRANSACTION").await;
    exec(&mut s, "INSERT INTO t VALUES (9)").await;
    let r = export(&mut s, &dir, "SELECT a FROM t").await;
    assert!(
        matches!(r, Err(ExportError::Refused(ExportRefusal::OpenTransaction))),
        "{r:?}"
    );
    exec(&mut s, "COMMIT").await;
    assert_eq!(one(&mut s, "SELECT count(*)::VARCHAR FROM t").await, "3");
}

#[tokio::test]
async fn a_session_whose_transactions_are_not_probed_is_refused() {
    let (dir, ws) = duck(TABLE);
    let opts = SessionOptions {
        bounds: TestBounds {
            no_txn_probe: true,
            ..TestBounds::default()
        },
        ..SessionOptions::default()
    };
    let mut s = session(&ws, opts).await;
    let r = export(&mut s, &dir, "SELECT a FROM t").await;
    assert!(
        matches!(r, Err(ExportError::Refused(ExportRefusal::OpenTransaction))),
        "{r:?}"
    );
}

#[tokio::test]
async fn set_and_pragma_are_refused_before_they_run() {
    let (dir, ws) = duck(TABLE);
    let mut s = session(&ws, SessionOptions::default()).await;
    let threads = "SELECT current_setting('threads')::VARCHAR";
    let before = one(&mut s, threads).await;
    let other = if before == "1" { 2 } else { 1 };
    for sql in [
        format!("SET threads = {other}"),
        format!("RESET threads; SET threads = {other}"),
        format!("PRAGMA threads = {other}"),
        format!("/* a */ pragma threads = {other}"),
        format!("CALL pragma_threads({other})"),
    ] {
        let r = export(&mut s, &dir, &sql).await;
        assert!(
            matches!(
                r,
                Err(ExportError::Refused(
                    ExportRefusal::NoColumns | ExportRefusal::NotOneStatement
                ))
            ),
            "{sql}: {r:?}"
        );
        assert_eq!(one(&mut s, threads).await, before, "{sql}");
    }
}

#[tokio::test]
async fn a_second_session_on_the_file_is_unaffected() {
    let (dir, ws) = duck(TABLE);
    let mut a = session(&ws, SessionOptions::default()).await;
    let mut b = session(&ws, SessionOptions::default()).await;
    exec(&mut b, "BEGIN TRANSACTION").await;
    exec(&mut b, "INSERT INTO t VALUES (3)").await;
    assert_eq!(
        export(&mut a, &dir, "SELECT a FROM t").await.unwrap().rows,
        2
    );
    exec(&mut b, "INSERT INTO t VALUES (4)").await;
    exec(&mut b, "COMMIT").await;
    exec(&mut a, "INSERT INTO t VALUES (5)").await;
    assert_eq!(one(&mut a, "SELECT count(*)::VARCHAR FROM t").await, "5");
}

#[tokio::test]
async fn the_re_run_reads_a_temp_table_the_session_made() {
    let (dir, ws) = duck("");
    let mut s = session(&ws, SessionOptions::default()).await;
    exec(&mut s, "CREATE TEMP TABLE tt AS SELECT 7 AS v").await;
    assert_eq!(
        export(&mut s, &dir, "SELECT v FROM tt").await.unwrap().rows,
        1
    );
    let csv = std::fs::read_to_string(dir.path().join("out.csv")).unwrap();
    assert_eq!(csv.lines().collect::<Vec<_>>(), ["v", "7"]);
}
