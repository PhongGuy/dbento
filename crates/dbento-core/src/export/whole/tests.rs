//! The read-only re-run a whole-result export rests on, and which sessions are offered it.
use super::{Availability, whole_result_export};
use crate::export::{ExportError, ExportRefusal};
use crate::session::ReadOnlyMode;
use crate::{
    CellRef, Engine, ExecuteError, Limits, ReadOnlyEnforcement, Script, Secret, Session,
    SessionOptions, Workspace, Writes, connect,
};

#[test]
fn only_a_database_enforced_read_only_statement_is_offered() {
    use Availability::{NotEnforced, Offered};
    let db = Some(ReadOnlyEnforcement::Database);
    let best = Some(ReadOnlyEnforcement::BestEffort);
    let cases = [
        (Engine::Postgres, None, Writes::No, Offered),
        (Engine::Sqlite, None, Writes::Unknown, Offered),
        (Engine::Postgres, None, Writes::Yes, Availability::Writes),
        (Engine::Mysql, None, Writes::No, NotEnforced),
        (Engine::Duckdb, None, Writes::No, NotEnforced),
        (Engine::Mysql, None, Writes::Yes, NotEnforced),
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
        (Engine::Redis, db, Writes::No, NotEnforced),
        (Engine::Dynamodb, best, Writes::No, NotEnforced),
        (Engine::S3, best, Writes::No, NotEnforced),
    ];
    for (engine, level, writes, want) in cases {
        assert_eq!(
            whole_result_export(engine, level, writes),
            want,
            "{engine:?} {level:?} {writes:?}"
        );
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
        drain(s.read_only_script("INSERT INTO t VALUES (2)", &mode))
            .await
            .is_err()
    );
    let read = drain(s.read_only_script("SELECT CAST(count(*) AS TEXT) FROM t", &mode)).await;
    assert_eq!(read.unwrap(), [["1"]]);
    assert!(
        drain(s.read_only_script("SELECT * FROM missing", &mode))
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
    let r = drain(s.read_only_script("SELECT nextval('s')::text", &mode)).await;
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
        drain(s.read_only_script(sql, &mode)).await.unwrap(),
        [["7", "export_probe"]]
    );
    let flag = drain(s.read_only_script("SHOW transaction_read_only", &mode))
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
