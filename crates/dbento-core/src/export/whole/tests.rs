//! The read-only re-run a whole-result export rests on, and which sessions are offered it.
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    ARG_PRAGMAS, Availability, BARE_PRAGMAS, CountError, CountJob, End, ExportCancel, ExportJob,
    ExportProgress, Pumped, Sink, count_statement, export_statement, names_pragma, pragma_admitted,
    result_count, told_first, whole_result_export,
};
use crate::export::{ExportCut, ExportError, ExportFormat, ExportOptions, ExportRefusal};
use crate::session::ReadOnlyMode;
use crate::{
    CellRef, Engine, ExecuteError, Limits, ReadOnlyEnforcement, Script, Secret, Session,
    SessionOptions, Workspace, Writes, connect,
};

#[test]
fn only_a_database_enforced_read_only_statement_is_offered() {
    // A writable session is offered where core wraps the statement: Postgres, SQLite, MySQL,
    // MariaDB and DuckDB.
    use Availability::{NotEnforced, Offered};
    let db = Some(ReadOnlyEnforcement::Database);
    let best = Some(ReadOnlyEnforcement::BestEffort);
    let cases = [
        (Engine::Postgres, None, Writes::No, Offered),
        (Engine::Sqlite, None, Writes::Unknown, Offered),
        (Engine::Postgres, None, Writes::Yes, Availability::Writes),
        (Engine::Mysql, None, Writes::No, Offered),
        (Engine::Duckdb, None, Writes::Unknown, Offered),
        (Engine::Mysql, None, Writes::Yes, Availability::Writes),
        (Engine::Duckdb, None, Writes::Yes, Availability::Writes),
        (Engine::Mysql, best, Writes::No, Offered),
        (Engine::Mysql, best, Writes::Unknown, Offered),
        (Engine::Mysql, best, Writes::Yes, Availability::Writes),
        (Engine::Duckdb, best, Writes::No, NotEnforced),
        (Engine::Libsql, None, Writes::No, NotEnforced),
        (Engine::Mssql, None, Writes::No, NotEnforced),
        (Engine::Mongodb, None, Writes::No, NotEnforced),
        (Engine::Surrealdb, None, Writes::No, NotEnforced),
        (Engine::Mysql, db, Writes::No, Offered),
        (Engine::Duckdb, db, Writes::Unknown, Offered),
        (Engine::Mssql, db, Writes::No, Offered),
        (Engine::Surrealdb, db, Writes::No, Offered),
        (Engine::Mysql, db, Writes::Yes, Availability::Writes),
        (Engine::Mssql, best, Writes::No, NotEnforced),
        (Engine::Mongodb, best, Writes::No, NotEnforced),
    ];
    for (engine, level, writes, want) in cases {
        assert_eq!(
            whole_result_export(engine, level, writes),
            want,
            "{engine:?} {level:?} {writes:?}"
        );
    }
}

#[test]
fn a_gated_engine_offers_a_classified_read_at_every_level() {
    // Redis, DynamoDB and S3 hold the re-run to their own request gate, so the classification
    // alone decides: a read is offered, a write never, and an unknown command never either.
    let levels = [
        None,
        Some(ReadOnlyEnforcement::BestEffort),
        Some(ReadOnlyEnforcement::Database),
    ];
    for engine in [Engine::Redis, Engine::Dynamodb, Engine::S3] {
        for level in levels {
            for (writes, want) in [
                (Writes::No, Availability::Offered),
                (Writes::Yes, Availability::Writes),
                (Writes::Unknown, Availability::NotEnforced),
            ] {
                assert_eq!(
                    whole_result_export(engine, level, writes),
                    want,
                    "{engine:?} {level:?} {writes:?}"
                );
            }
        }
    }
}

/// Every row of the script's one statement; each cell must be text (cast it in the SQL).
async fn drain(mut script: Script<'_>) -> Result<Vec<Vec<String>>, ExecuteError> {
    let pending = script.next().await.expect("one statement")?;
    let mut stream = pending.execute(Limits::default()).await?;
    let mut rows = Vec::new();
    while let Some(batch) = stream.next_batch().await? {
        for r in 0..batch.len() {
            let row = (0..batch.column_count()).map(|c| {
                let CellRef::Text(t) = batch.cell(r, c) else {
                    panic!("a text cell")
                };
                t.to_owned()
            });
            rows.push(row.collect());
        }
    }
    Ok(rows)
}

/// A workspace with SQLite connection `lite` over `app.db`, built by `setup`.
fn lite(setup: &str) -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    rusqlite::Connection::open(dir.path().join("app.db"))
        .unwrap()
        .execute_batch(setup)
        .unwrap();
    let toml = "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n";
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    (dir, ws)
}

async fn lite_session(ws: &Workspace, opts: SessionOptions) -> Session {
    connect(ws, ws.declared("lite").unwrap(), None, opts)
        .await
        .unwrap()
}

fn read_only() -> SessionOptions {
    SessionOptions {
        force_read_only: true,
        ..SessionOptions::default()
    }
}

fn count(dir: &tempfile::TempDir) -> i64 {
    rusqlite::Connection::open(dir.path().join("app.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
        .unwrap()
}

#[tokio::test]
async fn a_writable_sqlite_statement_runs_under_query_only_and_the_session_writes_again() {
    let (dir, ws) = lite("CREATE TABLE t(a); INSERT INTO t VALUES (1)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    let mode = s.begin_read_only().await.unwrap();
    assert!(
        matches!(mode, ReadOnlyMode::SqliteQueryOnly { saved: false }),
        "{mode:?}"
    );
    assert!(
        drain(s.read_only_script(
            "INSERT INTO t VALUES (2)",
            &mode,
            &crate::ParamValues::default()
        ))
        .await
        .is_err()
    );
    let read = drain(s.read_only_script(
        "SELECT CAST(count(*) AS TEXT) FROM t",
        &mode,
        &crate::ParamValues::default(),
    ))
    .await;
    assert_eq!(read.unwrap(), [["1"]]);
    assert!(
        drain(s.read_only_script(
            "SELECT * FROM missing",
            &mode,
            &crate::ParamValues::default()
        ))
        .await
        .is_err()
    );
    s.end_read_only(mode).await.unwrap();
    drain(s.script("INSERT INTO t VALUES (3)")).await.unwrap();
    assert_eq!(count(&dir), 2);
}

#[tokio::test]
async fn a_query_only_the_user_set_stays_on() {
    let (_dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    drain(s.script("PRAGMA query_only = 1")).await.unwrap();
    let mode = s.begin_read_only().await.unwrap();
    assert!(
        matches!(mode, ReadOnlyMode::SqliteQueryOnly { saved: true }),
        "{mode:?}"
    );
    s.end_read_only(mode).await.unwrap();
    assert!(drain(s.script("INSERT INTO t VALUES (4)")).await.is_err());
}

#[tokio::test]
async fn a_read_only_session_needs_no_mode() {
    let (_dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, read_only()).await;
    assert!(matches!(
        s.begin_read_only().await.unwrap(),
        ReadOnlyMode::Enforced
    ));
}

/// A writable Postgres session on a fresh database, with `setup` run as the admin first.
async fn pg(setup: &str) -> (dbento_testkit::PgDb, tempfile::TempDir, Session) {
    let db = dbento_testkit::pg_db().await;
    if !setup.is_empty() {
        db.admin().await.batch_execute(setup).await.unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let secret = Some(Secret::new(db.password()));
    let s = connect(
        &ws,
        ws.declared("pg").unwrap(),
        secret,
        SessionOptions::default(),
    )
    .await
    .unwrap();
    (db, dir, s)
}

#[tokio::test]
async fn a_postgres_wrapper_refuses_nextval() {
    let (db, _dir, mut s) = pg("CREATE SEQUENCE s").await;
    let mode = s.begin_read_only().await.unwrap();
    assert!(matches!(mode, ReadOnlyMode::PgWrapper), "{mode:?}");
    let r = drain(s.read_only_script(
        "SELECT nextval('s')::text",
        &mode,
        &crate::ParamValues::default(),
    ))
    .await;
    assert!(
        matches!(&r, Err(ExecuteError::ReadOnlyViolation { .. })),
        "{r:?}"
    );
    s.settle().await.unwrap();
    s.end_read_only(mode).await.unwrap();
    assert_eq!(
        db.scalar("SELECT is_called::text FROM s").await.as_deref(),
        Some("false")
    );
}

#[tokio::test]
async fn a_postgres_wrapper_sees_the_session_s_temp_tables_and_settings() {
    let (_db, _dir, mut s) = pg("").await;
    drain(s.script("CREATE TEMP TABLE tt AS SELECT 7 AS v"))
        .await
        .unwrap();
    drain(s.script("SET application_name = 'export_probe'"))
        .await
        .unwrap();
    let mode = s.begin_read_only().await.unwrap();
    let sql = "SELECT v::text, current_setting('application_name') FROM tt";
    assert_eq!(
        drain(s.read_only_script(sql, &mode, &crate::ParamValues::default()))
            .await
            .unwrap(),
        [["7", "export_probe"]]
    );
    let flag = drain(s.read_only_script(
        "SHOW transaction_read_only",
        &mode,
        &crate::ParamValues::default(),
    ))
    .await
    .unwrap();
    assert_eq!(flag, [["on"]]);
}

#[tokio::test]
async fn an_open_or_aborted_postgres_block_is_refused() {
    let (_db, _dir, mut s) = pg("").await;
    drain(s.script("BEGIN")).await.unwrap();
    let open = s.begin_read_only().await;
    assert!(
        matches!(
            open,
            Err(ExportError::Refused(ExportRefusal::OpenTransaction))
        ),
        "{open:?}"
    );
    assert!(drain(s.script("SELECT (1/0)::text")).await.is_err());
    let aborted = s.begin_read_only().await;
    assert!(
        matches!(
            aborted,
            Err(ExportError::Refused(ExportRefusal::OpenTransaction))
        ),
        "{aborted:?}"
    );
    drain(s.script("ROLLBACK")).await.unwrap();
    assert!(matches!(
        s.begin_read_only().await.unwrap(),
        ReadOnlyMode::PgWrapper
    ));
}

fn quiet(_: ExportProgress) {}

/// Counts rows past several batches, so the pump is still streaming when the writer stops.
const MANY_ROWS: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 200000) SELECT x FROM r";

/// Files an export left in `dir` besides the database.
fn temps(dir: &tempfile::TempDir) -> Vec<String> {
    std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".dbento-export-"))
        .collect()
}

#[tokio::test]
async fn an_xlsx_export_past_its_last_sheet_stops_the_stream_and_commits_what_fits() {
    let (dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    let out = dir.path().join("full.xlsx");
    let options = ExportOptions::default().with_headers(true);
    // Many batches, so the pump sees the writer's Full and cancels a stream still running.
    let job = ExportJob::new(MANY_ROWS, ExportFormat::Xlsx, &out, options).with_sheet_limits(3, 2);
    let summary = export_statement(&mut s, job, &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(
        (summary.rows, summary.sheets),
        (4, 2),
        "the header takes one of the three rows on each sheet"
    );
    assert!(matches!(summary.truncated, Some(ExportCut::XlsxRowLimit)));
    assert!(std::fs::read(&out).unwrap().starts_with(b"PK"));
    drain(s.script("INSERT INTO t VALUES (1)")).await.unwrap();
    assert_eq!(count(&dir), 1);
}

#[tokio::test]
async fn an_xlsx_save_that_runs_out_of_disk_fails_as_a_write_and_leaves_nothing() {
    let (dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    let out = dir.path().join("disk.xlsx");
    std::fs::write(&out, "old").unwrap();
    let job = ExportJob::new(
        MANY_ROWS,
        ExportFormat::Xlsx,
        &out,
        ExportOptions::default(),
    )
    .with_room(64);
    let r = export_statement(&mut s, job, &ExportCancel::new(), &quiet).await;
    assert!(matches!(r, Err(ExportError::Xlsx { .. })), "{r:?}");
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
    assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
    drain(s.script("INSERT INTO t VALUES (1)")).await.unwrap();
    assert_eq!(count(&dir), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn a_csv_save_that_runs_out_of_disk_halfway_keeps_the_old_file_and_its_mode() {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    let out = dir.path().join("disk.csv");
    std::fs::write(&out, "old").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o640)).unwrap();
    let job = ExportJob::new(MANY_ROWS, ExportFormat::Csv, &out, ExportOptions::default())
        .with_room(100_000);
    let r = export_statement(&mut s, job, &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(&r, Err(ExportError::Io { source }) if source.kind() == std::io::ErrorKind::StorageFull),
        "{r:?}"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
    let mode = std::fs::metadata(&out).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o640);
    assert!(temps(&dir).is_empty(), "{:?}", temps(&dir));
}

#[test]
fn pragma_counts_as_a_whole_word_anywhere() {
    for sql in [
        "PRAGMA x",
        "\n pragma(x)",
        "/* a */PRAGMA x",
        "SELECT 1; Pragma x = 1",
        "EXPLAIN QUERY PLAN PRAGMA x",
        "SELECT 'pragma'",
    ] {
        assert!(names_pragma(sql), "{sql:?}");
    }
    for sql in [
        "SELECT * FROM pragma_table_info('t')",
        "pragmatic",
        "SELECT x_pragma, pragma$1",
    ] {
        assert!(!names_pragma(sql), "{sql:?}");
    }
}

#[test]
fn pragma_admits_only_allowlisted_shapes() {
    for sql in [
        "PRAGMA table_info(t)",
        "pragma main.table_info('t');",
        "  PRAGMA TABLE_XINFO ( \"t\" )  ;  ",
        "PRAGMA index_list(t)",
        "PRAGMA integrity_check(5)",
        "PRAGMA table_list",
        "PRAGMA user_version;",
        "PRAGMA temp.page_count",
    ] {
        assert!(pragma_admitted(sql), "{sql:?}");
    }
    for sql in [
        "PRAGMA journal_mode",
        "PRAGMA journal_mode=WAL",
        "PRAGMA journal_mode(WAL)",
        "PRAGMA user_version = 3",
        "PRAGMA user_version(3)",
        "PRAGMA query_only",
        "PRAGMA optimize",
        "PRAGMA wal_checkpoint",
        "PRAGMA incremental_vacuum",
        "PRAGMA shrink_memory",
        "PRAGMA cache_size(127)",
        "/* x */ PRAGMA table_info(t)",
        "PRAGMA table_info(t) -- x",
        "PRAGMA table_info(t); PRAGMA table_list",
        "PRAGMA table_list; SELECT 1",
        "EXPLAIN PRAGMA table_info(t)",
        "PRAGMA table_info(t, u)",
        "PRAGMA table_info('t'')')",
        "PRAGMA table_info(t",
        "PRAGMA table_info()",
        "PRAGMA a.b.table_info(t)",
        "PRAGMA",
        "SELECT 'pragma'",
    ] {
        assert!(!pragma_admitted(sql), "{sql:?}");
    }
}

#[test]
fn every_admitted_pragma_has_a_table_valued_function() {
    // The bundled SQLite makes a pragma_<name> function only for pragmas that return rows and
    // have no side effects, which is the property the allowlist claims.
    let db = rusqlite::Connection::open_in_memory().unwrap();
    for name in ARG_PRAGMAS.iter().chain(BARE_PRAGMAS) {
        db.prepare(&format!("SELECT * FROM pragma_{name}"))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn a_count_is_offered_where_an_export_is_except_on_document_and_key_value_stores() {
    let levels = [
        None,
        Some(ReadOnlyEnforcement::BestEffort),
        Some(ReadOnlyEnforcement::Database),
    ];
    let engines = [
        Engine::Postgres,
        Engine::Sqlite,
        Engine::Mysql,
        Engine::Duckdb,
        Engine::Mssql,
        Engine::Surrealdb,
        Engine::Libsql,
        Engine::Mongodb,
        Engine::Redis,
        Engine::Dynamodb,
        Engine::S3,
    ];
    for engine in engines {
        for level in levels {
            for writes in [Writes::No, Writes::Yes, Writes::Unknown] {
                let none = matches!(
                    engine,
                    Engine::Mongodb | Engine::Redis | Engine::Dynamodb | Engine::S3
                );
                let want = if none {
                    Availability::NotEnforced
                } else {
                    whole_result_export(engine, level, writes)
                };
                assert_eq!(
                    result_count(engine, level, writes),
                    want,
                    "{engine:?} {level:?} {writes:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_scalar_count_reads_one_whole_number_and_nothing_else() {
    let (_dir, ws) = lite("CREATE TABLE t(a)");
    let mut s = lite_session(&ws, SessionOptions::default()).await;
    let seen = AtomicU64::new(0);
    let tick = |p: ExportProgress| {
        seen.fetch_max(p.rows, Ordering::SeqCst);
    };
    let r = count_statement(
        &mut s,
        CountJob::scalar("SELECT 2400"),
        &ExportCancel::new(),
        &tick,
    )
    .await;
    assert_eq!(r.unwrap().rows, 2400);
    assert_eq!(
        seen.load(Ordering::SeqCst),
        0,
        "a scalar count reports no progress"
    );
    for sql in [
        "SELECT 'x'",
        "SELECT -1",
        "SELECT NULL",
        "SELECT 1, 2",
        "SELECT 5 UNION ALL SELECT 6",
        "SELECT 1 WHERE 0",
    ] {
        let r = count_statement(&mut s, CountJob::scalar(sql), &ExportCancel::new(), &quiet).await;
        assert!(matches!(r, Err(CountError::NotACount)), "{sql}: {r:?}");
    }
}

#[test]
fn an_escape_met_while_reading_outranks_the_closed_session_it_left() {
    let failed = |e| {
        Ok(Pumped {
            sink: Sink::Count,
            rows: 1,
            end: End::Failed(e),
        })
    };
    let closed = || Some(ExecuteError::SessionClosed);
    for met in [
        failed(ExecuteError::ReadOnlyEscaped),
        Err(ExportError::SessionLost(ExecuteError::ReadOnlyEscaped)),
        Err(ExportError::Execute(ExecuteError::ReadOnlyEscaped)),
    ] {
        for lost in [closed(), None] {
            let told = told_first(&met, lost);
            assert!(
                matches!(told, Some(ExecuteError::ReadOnlyEscaped)),
                "{told:?}"
            );
        }
    }
    let other = failed(ExecuteError::Timeout);
    let told = told_first(&other, closed());
    assert!(
        matches!(told, Some(ExecuteError::SessionClosed)),
        "{told:?}"
    );
    assert!(told_first(&other, None).is_none());
}
