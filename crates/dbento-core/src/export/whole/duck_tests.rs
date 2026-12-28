//! The read-only re-run on writable DuckDB sessions over a file.
use std::time::Duration;

use super::{
    CountError, CountJob, ExportCancel, ExportJob, ExportProgress, count_statement,
    export_statement,
};
use crate::duckdb::CHANGES;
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

/// `v`, `m` and `sm` hide a call that turns logging on; `sv` hides it from DuckDB's plan too.
const HIDING: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1), (2); \
    CREATE VIEW v AS FROM enable_logging(); \
    CREATE SECURE VIEW sv AS FROM enable_logging(); \
    CREATE SECURE VIEW plain_sv AS FROM t; \
    CREATE MACRO m() AS TABLE FROM enable_logging(); \
    CREATE MACRO sm() AS (SELECT count(*) FROM enable_logging())";

/// Every way DuckDB can be asked to explain a statement.
const EXPLAIN_OUTPUTS: [&str; 3] = ["physical_only", "all", "optimized_only"];

async fn settings(s: &mut Session) -> String {
    let sql = "SELECT string_agg(name || '=' || coalesce(value::VARCHAR, 'NULL'), chr(10) \
               ORDER BY name, value::VARCHAR) FROM duckdb_settings()";
    one(s, sql).await
}

async fn count(s: &mut Session, sql: &str) -> Result<u64, CountError> {
    let ran = count_statement(s, CountJob::new(sql), &ExportCancel::new(), &quiet).await;
    ran.map(|c| c.rows)
}

/// The read-only refusals of an export and of a count of `sql`; anything else is an `Err`.
async fn refusals(
    s: &mut Session,
    dir: &tempfile::TempDir,
    sql: &str,
) -> Result<[String; 2], String> {
    let exported = match export(s, dir, sql).await {
        Err(ExportError::Execute(ExecuteError::ReadOnlyViolation { message, .. })) => message,
        other => return Err(format!("export of {sql}: {other:?}")),
    };
    let counted = match count(s, sql).await {
        Err(CountError::Execute(ExecuteError::ReadOnlyViolation { message, .. })) => message,
        other => return Err(format!("count of {sql}: {other:?}")),
    };
    Ok([exported, counted])
}

/// Every text in `texts` that was not refused with `why` in the message, or that changed a
/// setting. The one session is used throughout, so each refusal must leave it usable.
async fn unrefused(
    s: &mut Session,
    dir: &tempfile::TempDir,
    texts: &[(&str, &str)],
) -> Vec<String> {
    let mut wrong = Vec::new();
    for (sql, why) in texts {
        let before = settings(s).await;
        match refusals(s, dir, sql).await {
            Ok(messages) => {
                let other = messages.into_iter().filter(|m| !m.contains(why));
                wrong.extend(other.map(|m| format!("{sql}: {m}")));
            }
            Err(e) => wrong.push(e),
        }
        if settings(s).await != before {
            wrong.push(format!("{sql}: changed the settings"));
        }
    }
    wrong
}

#[tokio::test]
async fn a_re_run_never_calls_a_function_that_changes_the_session() {
    let texts = [
        "SELECT * FROM enable_logging()",
        "FROM \"Enable_Logging\"()",
        "FROM system.main.enable_logging()",
        "FROM enable_logging() AS x(y)",
        "SELECT * FROM t JOIN enable_logging() ON true",
        "WITH c AS (FROM enable_logging()) FROM c",
        "WITH c AS MATERIALIZED (FROM v) SELECT * FROM c, c AS d",
        "SELECT a FROM t WHERE a IN (SELECT 1 FROM enable_logging())",
        "SELECT a FROM t WHERE a IN (SELECT 1 FROM v)",
        "SELECT (SELECT count(*) FROM v)",
        "FROM v",
        "FROM m()",
        "SELECT sm()",
        "FROM query('FROM enable_logging()')",
        "SUMMARIZE v",
        "PIVOT (FROM enable_logging()) ON Success USING count(*)",
        "FROM (FROM enable_logging()) PIVOT (count(*) FOR Success IN (true))",
        "EXPLAIN ANALYZE FROM v",
        "EXPLAIN (FORMAT json, ANALYZE) FROM v",
        "EXPLAIN PIVOT (FROM enable_logging()) ON Success USING count(*)",
    ];
    let mut texts: Vec<_> = texts.map(|sql| (sql, "enable_logging()")).into();
    texts.push(("FROM enable_profiling()", "enable_profiling()"));
    texts.push((
        "FROM query('FROM enable_profiling()')",
        "enable_profiling()",
    ));
    texts.push(("FROM sv", "secure view"));
    texts.push(("SELECT count(*) FROM t, sv", "secure view"));
    let (dir, ws) = duck(HIDING);
    for output in EXPLAIN_OUTPUTS {
        let mut s = session(&ws, SessionOptions::default()).await;
        exec(&mut s, &format!("SET explain_output = '{output}'")).await;
        let wrong = unrefused(&mut s, &dir, &texts).await;
        assert!(wrong.is_empty(), "{output}: {wrong:#?}");
        assert_eq!(count(&mut s, "FROM t").await.unwrap(), 2, "{output}");
    }
}

#[tokio::test]
async fn every_listed_function_is_refused_by_name_and_by_plan() {
    // These need an extension, a resource or a grammar before they can be planned.
    let unplanned = [
        "add_grammar_extension",
        "remove_grammar_extension",
        "register_external_resource_type",
        "create_external_resource",
        "destroy_external_resource",
        "register_external_resource",
        "deregister_external_resource",
        "json_execute_serialized_sql",
    ];
    let planned = CHANGES.iter().filter(|f| !unplanned.contains(f));
    let texts: Vec<(String, String)> = CHANGES
        .iter()
        .map(|f| (format!("FROM {f}()"), format!("{f}()")))
        .chain(planned.map(|f| (format!("FROM query('FROM {f}()')"), format!("{f}()"))))
        .collect();
    let texts: Vec<_> = texts
        .iter()
        .map(|(sql, why)| (sql.as_str(), why.as_str()))
        .collect();
    let (dir, ws) = duck(TABLE);
    let mut s = session(&ws, SessionOptions::default()).await;
    // On, so that turning it off would show.
    exec(&mut s, "CALL enable_logging()").await;
    let wrong = unrefused(&mut s, &dir, &texts).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The rows `sql` gives when it is run as the user runs it.
async fn direct(s: &mut Session, sql: &str) -> u64 {
    let mut script = s.script(sql);
    let pending = script.next().await.expect("one statement").unwrap();
    let mut stream = pending.execute(Limits::default()).await.unwrap();
    while stream.next_batch().await.unwrap().is_some() {}
    stream.outcome().unwrap().rows
}

#[tokio::test]
async fn a_statement_that_only_reads_is_re_run_as_before() {
    let (dir, ws) = duck(HIDING);
    std::fs::write(dir.path().join("in.csv"), "x\n1\n2\n3\n").unwrap();
    let csv = format!("FROM read_csv('{}')", dir.path().join("in.csv").display());
    let attach = format!(
        "ATTACH '{}' AS other",
        dir.path().join("other.duckdb").display()
    );
    let texts = [
        "FROM tt",
        "FROM other.o",
        "SELECT a FROM t WHERE a = getvariable('one')",
        &csv,
        "PIVOT t ON a USING count(*)",
        "FROM t PIVOT (count(*) FOR a IN (1, 2))",
        "UNPIVOT (SELECT 1 AS x, 2 AS y) ON x, y",
        "SHOW TABLES",
        "SHOW threads",
        "DESCRIBE t",
        "DESCRIBE v",
        "SUMMARIZE t",
        "EXPLAIN SELECT 1",
        "EXPLAIN FROM v",
        "EXPLAIN ANALYZE SELECT a FROM t",
        "SELECT 1a",
        "-- a comment\nSELECT a FROM t",
        "\u{feff}SELECT a FROM t",
        "SELECT '\n\"name\": \"ENABLE_LOGGING\",\n\"name\": \"SECURE_VIEW\",\n' AS x",
        "SELECT a AS enable_logging FROM t",
        "SELECT enable_logging.a FROM t AS enable_logging",
        "SELECT a FROM t WHERE a = 1 OR a = 2",
        "FROM plain_v",
    ];
    for output in EXPLAIN_OUTPUTS {
        let mut s = session(&ws, SessionOptions::default()).await;
        exec(&mut s, &format!("SET explain_output = '{output}'")).await;
        exec(&mut s, "CREATE TEMP TABLE tt AS SELECT 7 AS v").await;
        exec(&mut s, "CREATE TEMP VIEW plain_v AS SELECT a FROM main.t").await;
        exec(&mut s, "SET VARIABLE one = 1").await;
        exec(&mut s, &attach).await;
        exec(&mut s, "CREATE OR REPLACE TABLE other.o AS FROM range(4)").await;
        let before = settings(&mut s).await;
        let mut wrong = Vec::new();
        for sql in texts {
            let want = direct(&mut s, sql).await;
            assert!(want > 0, "{sql}");
            let exported = export(&mut s, &dir, sql).await.map(|e| e.rows);
            let counted = count(&mut s, sql).await;
            if !matches!((&exported, &counted), (Ok(e), Ok(c)) if (*e, *c) == (want, want)) {
                wrong.push(format!("{sql:?}: {exported:?} {counted:?}, not {want}"));
            }
        }
        assert!(wrong.is_empty(), "{output}: {wrong:#?}");
        assert_eq!(settings(&mut s).await, before, "{output}");
        exec(&mut s, "DETACH other").await;
    }
}

#[tokio::test]
async fn a_read_only_session_exports_a_secure_view_and_keeps_its_settings() {
    let (dir, ws) = duck(HIDING);
    let read_only = SessionOptions {
        force_read_only: true,
        ..SessionOptions::default()
    };
    let mut s = session(&ws, read_only).await;
    let done = export(&mut s, &dir, "FROM plain_sv").await;
    assert_eq!(done.unwrap().rows, 2);
    assert_eq!(count(&mut s, "FROM plain_sv").await.unwrap(), 2);
    let before = settings(&mut s).await;
    for sql in ["FROM enable_logging()", "FROM v", "FROM sv"] {
        let r = export(&mut s, &dir, sql).await;
        assert!(
            matches!(
                r,
                Err(ExportError::Execute(ExecuteError::ReadOnlyViolation { .. }))
            ),
            "{sql}: {r:?}"
        );
    }
    assert_eq!(settings(&mut s).await, before);
    s.close().await.unwrap();
    // One that shares a writable instance could change the writer's settings, so it is held as
    // a re-run on the writable session is.
    let _writer = session(&ws, SessionOptions::default()).await;
    let sharing = SessionOptions {
        force_read_only: true,
        trusted_sql: true,
        ..SessionOptions::default()
    };
    let mut s = session(&ws, sharing).await;
    let r = export(&mut s, &dir, "FROM plain_sv").await;
    assert!(
        matches!(
            r,
            Err(ExportError::Execute(ExecuteError::ReadOnlyViolation { .. }))
        ),
        "{r:?}"
    );
    assert_eq!(export(&mut s, &dir, "FROM t").await.unwrap().rows, 2);
}

#[tokio::test]
async fn a_failing_statement_reports_its_own_error() {
    let (dir, ws) = duck(TABLE);
    let mut s = session(&ws, SessionOptions::default()).await;
    // The line DuckDB shows is numbered, cut and pointed into by where the error stands.
    let long = format!(
        "PIVOT (SELECT a{}) ON a",
        ", a AS b".repeat(40) + ", nope FROM t"
    );
    let line = |n: usize| "\n".repeat(n - 1) + "(PIVOT nope ON a)";
    let (ninth, tenth) = (format!("FROM{}", line(9)), format!("FROM{}", line(10)));
    let analyzed_ninth = format!("EXPLAIN ANALYZE FROM{}", line(9));
    let texts = [
        "PIVOT nope ON a",
        "PIVOT t ON nope USING count(*)",
        "PIVOT (SELECT a, a AS b, a AS c, a AS d, nope FROM t) ON a",
        "FROM t\n  PIVOT (count(*) FOR nope IN (1))",
        "PIVOT t ON",
        "EXPLAIN ANALYZE PIVOT nope ON a",
        "EXPLAIN /* \u{e9} */ (ANALYZE,\r\nFORMAT json) PIVOT nope ON a",
        "EXPLAIN ANALYZE\nPIVOT nope ON a",
        "EXPLAIN PIVOT nope ON a",
        &long,
        &ninth,
        &tenth,
        &analyzed_ninth,
        "SELECT nope FROM t",
        "SELECT a FROM nope",
        "SELECT a FROM t WHERE",
        "SELECT nope(a) FROM t",
        "SELECT a FROM t WHERE a = $foo",
        "SELECT CAST(a::VARCHAR || 'x' AS INTEGER) FROM t",
        "EXPLAIN ANALYZE SELECT nope FROM t",
    ];
    let mut wrong = Vec::new();
    for sql in texts {
        let own = rows(&mut s, sql).await.unwrap_err().to_string();
        let exported = export(&mut s, &dir, sql).await.unwrap_err();
        let counted = count(&mut s, sql).await.unwrap_err();
        let (ExportError::Execute(exported), CountError::Execute(counted)) = (exported, counted)
        else {
            panic!("{sql}: not the statement's error")
        };
        for told in [exported, counted].map(|e| e.to_string()) {
            if told != own {
                wrong.push(format!("{sql:?}:\n{told}\nnot\n{own}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
    exec(&mut s, "CREATE SEQUENCE s").await;
    let r = export(&mut s, &dir, "SELECT nextval('s')").await;
    assert!(
        matches!(&r, Err(ExportError::Execute(ExecuteError::ReadOnlyViolation { message, .. }))
            if message.contains("read-only mode")),
        "{r:?}"
    );
    assert_eq!(count(&mut s, "FROM t").await.unwrap(), 2);
}

/// Neither ends within any test bound. The PIVOT does its work while it is only explained.
const SPINS: [&str; 2] = [
    "SELECT count(*) FROM range(10000000) a, range(1000000) b",
    "PIVOT (SELECT a.range % 2 AS k FROM range(10000000) a, range(1000000) b) \
     ON k USING count(*)",
];

#[tokio::test]
async fn a_cancel_and_the_timeout_stop_a_re_run_and_the_session_goes_on() {
    let (dir, ws) = duck(TABLE);
    let timed = SessionOptions {
        statement_timeout: Some(Duration::from_millis(300)),
        ..SessionOptions::default()
    };
    let mut s = session(&ws, timed).await;
    for sql in SPINS {
        let r = export(&mut s, &dir, sql).await;
        assert!(
            matches!(r, Err(ExportError::Execute(ExecuteError::Timeout))),
            "{sql}: {r:?}"
        );
        let r = count(&mut s, sql).await;
        assert!(
            matches!(r, Err(CountError::TimedOut { rows: 0 })),
            "{sql}: {r:?}"
        );
        assert_eq!(count(&mut s, "FROM t").await.unwrap(), 2, "{sql}");
    }
    let mut s = session(&ws, SessionOptions::default()).await;
    for sql in SPINS {
        let cancel = ExportCancel::new();
        let later = cancel.clone();
        let fire = async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            later.cancel();
        };
        let counting = count_statement(&mut s, CountJob::new(sql), &cancel, &quiet);
        let (r, ()) = tokio::join!(counting, fire);
        assert!(
            matches!(r, Err(CountError::Cancelled { rows: 0 })),
            "{sql}: {r:?}"
        );
        assert_eq!(count(&mut s, "FROM t").await.unwrap(), 2, "{sql}");
    }
}
