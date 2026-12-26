//! The read-only re-run on writable MySQL and MariaDB sessions, on every matrix server.
use mysql_async::prelude::Queryable;

use super::{ExportCancel, ExportJob, ExportProgress, export_statement};
use crate::export::{ExportError, ExportFormat, ExportOptions, ExportRefusal, ExportSummary};
use crate::{ExecuteError, Limits, Secret, Session, SessionOptions, Workspace, connect};

/// A writable session on `db`, beside a folder for the export's file.
async fn open(db: &dbento_testkit::MyDb) -> (tempfile::TempDir, Session) {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("my", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let secret = Some(Secret::new(db.password()));
    let s = connect(
        &ws,
        ws.declared("my").unwrap(),
        secret,
        SessionOptions::default(),
    )
    .await
    .unwrap();
    (dir, s)
}

async fn setup(db: &dbento_testkit::MyDb, sql: &str) {
    let mut c = db.admin().await;
    c.query_drop(sql).await.unwrap();
    c.disconnect().await.unwrap();
}

/// Runs every statement of `sql` on the session to its end.
async fn exec(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let mut script = s.script(sql);
    while let Some(pending) = script.next().await {
        let mut stream = pending?.execute(Limits::default()).await?;
        while stream.next_batch().await?.is_some() {}
    }
    Ok(())
}

fn quiet(_: ExportProgress) {}

/// Exports `sql` as CSV into `dir`.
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

async fn count(db: &dbento_testkit::MyDb, table: &str) -> String {
    db.scalar(&format!("SELECT CAST(COUNT(*) AS CHAR) FROM {table}"))
        .await
        .unwrap()
}

/// Sets the session's read-only variable, under either of its names.
async fn set_read_only(s: &mut Session, on: u8) {
    let set = format!("SET SESSION transaction_read_only = {on}");
    if exec(s, &set).await.is_err() {
        exec(s, &format!("SET SESSION tx_read_only = {on}"))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_writable_export_reads_then_the_session_writes_again() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (2)").await;
        let (dir, mut s) = open(&db).await;
        let summary = export(&mut s, &dir, "SELECT a FROM t ORDER BY a").await;
        assert_eq!(summary.unwrap().rows, 2, "{label}");
        exec(&mut s, "INSERT INTO t VALUES (3)").await.unwrap();
        assert_eq!(count(&db, "t").await, "3", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_function_that_inserts_fails_and_its_table_is_unchanged() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(
            &db,
            "CREATE TABLE log (a INT); CREATE FUNCTION f() RETURNS INT DETERMINISTIC \
             MODIFIES SQL DATA BEGIN INSERT INTO log VALUES (1); RETURN 1; END",
        )
        .await;
        let (dir, mut s) = open(&db).await;
        let r = export(&mut s, &dir, "SELECT f()").await;
        assert!(r.is_err(), "{label}: {r:?}");
        assert_eq!(count(&db, "log").await, "0", "{label}");
        exec(&mut s, "SELECT f()").await.unwrap();
        assert_eq!(count(&db, "log").await, "1", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_transaction_is_refused_and_its_row_survives() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "START TRANSACTION").await.unwrap();
        exec(&mut s, "INSERT INTO t VALUES (9)").await.unwrap();
        let r = export(&mut s, &dir, "SELECT a FROM t").await;
        assert!(
            matches!(r, Err(ExportError::Refused(ExportRefusal::OpenTransaction))),
            "{label}: {r:?}"
        );
        exec(&mut s, "COMMIT").await.unwrap();
        assert_eq!(count(&db, "t").await, "1", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn locked_tables_are_refused_and_stay_locked() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT); CREATE TABLE u (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "LOCK TABLES t WRITE").await.unwrap();
        let r = export(&mut s, &dir, "SELECT a FROM t").await;
        assert!(
            matches!(r, Err(ExportError::Refused(ExportRefusal::TablesLocked))),
            "{label}: {r:?}"
        );
        // Under LOCK TABLES the session may read only the tables it locked.
        let unlocked = exec(&mut s, "SELECT a FROM u").await;
        assert!(
            matches!(&unlocked, Err(ExecuteError::Database { code, .. }) if code == "1100"),
            "{label}: {unlocked:?}"
        );
        exec(&mut s, "UNLOCK TABLES").await.unwrap();
        assert_eq!(
            export(&mut s, &dir, "SELECT a FROM t").await.unwrap().rows,
            0,
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_the_user_set_stays_on() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT)").await;
        let (dir, mut s) = open(&db).await;
        set_read_only(&mut s, 1).await;
        assert_eq!(
            export(&mut s, &dir, "SELECT a FROM t").await.unwrap().rows,
            0,
            "{label}"
        );
        assert!(
            exec(&mut s, "INSERT INTO t VALUES (1)").await.is_err(),
            "{label}"
        );
        set_read_only(&mut s, 0).await;
        exec(&mut s, "INSERT INTO t VALUES (1)").await.unwrap();
        assert_eq!(count(&db, "t").await, "1", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_mid_stream_leaves_the_session_writable() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(
            &db,
            "CREATE TABLE t (a INT); CREATE TABLE n (x INT); INSERT INTO n SELECT x FROM \
             (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 500) \
             SELECT x FROM r) AS d",
        )
        .await;
        let (dir, mut s) = open(&db).await;
        let cancel = ExportCancel::new();
        let stop = cancel.clone();
        let job = ExportJob::new(
            "SELECT a.x, b.x, c.x FROM n a, n b, n c",
            ExportFormat::Csv,
            dir.path().join("out.csv"),
            ExportOptions::default(),
        );
        let r = export_statement(&mut s, job, &cancel, &move |_| stop.cancel()).await;
        assert!(
            matches!(r, Err(ExportError::Cancelled { .. })),
            "{label}: {r:?}"
        );
        exec(&mut s, "INSERT INTO t VALUES (1)").await.unwrap();
        assert_eq!(count(&db, "t").await, "1", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn select_into_outfile_is_refused_before_it_runs() {
    for (label, db) in dbento_testkit::my_matrix().await {
        let (dir, mut s) = open(&db).await;
        // NULL turns file export off; empty allows any folder.
        let folder = db.scalar("SELECT @@secure_file_priv").await;
        let file = format!(
            "{}{}_{label}.txt",
            folder
                .as_deref()
                .filter(|f| !f.is_empty())
                .unwrap_or("/tmp/"),
            db.database()
        );
        let sql = format!("SELECT 1 INTO OUTFILE '{file}'");
        let r = export(&mut s, &dir, &sql).await;
        assert!(
            matches!(r, Err(ExportError::Refused(ExportRefusal::NoColumns))),
            "{label}: {r:?}"
        );
        // The file is new to the server only if the export never ran the statement.
        if folder.is_some() {
            exec(&mut s, &sql).await.unwrap();
        }
    }
}

/// Whether an export of `t` on `s` is refused with `want`.
async fn refused(s: &mut Session, dir: &tempfile::TempDir, want: ExportRefusal) -> bool {
    let r = export(s, dir, "SELECT a FROM t").await;
    matches!(r, Err(ExportError::Refused(got)) if got == want)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_counts_until_an_unlock_succeeds() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT); CREATE TABLE u (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "/* c */ LOCK TABLES t WRITE").await.unwrap();
        assert!(
            refused(&mut s, &dir, ExportRefusal::TablesLocked).await,
            "{label}"
        );
        assert!(exec(&mut s, "UNLOCK TABLES t").await.is_err(), "{label}");
        assert!(
            refused(&mut s, &dir, ExportRefusal::TablesLocked).await,
            "{label}"
        );
        assert!(
            exec(&mut s, "SELECT a FROM u").await.is_err(),
            "{label}: still locked"
        );
        exec(&mut s, "LOCK TABLES t WRITE; UNLOCK TABLES")
            .await
            .unwrap();
        assert!(
            export(&mut s, &dir, "SELECT a FROM t").await.is_ok(),
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_a_transaction_released_still_refuses() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "LOCK TABLES t WRITE; START TRANSACTION; COMMIT")
            .await
            .unwrap();
        assert!(
            refused(&mut s, &dir, ExportRefusal::TablesLocked).await,
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_under_autocommit_off_is_an_open_transaction() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "SET autocommit = 0; SELECT a FROM t")
            .await
            .unwrap();
        assert!(
            refused(&mut s, &dir, ExportRefusal::OpenTransaction).await,
            "{label}"
        );
        exec(&mut s, "COMMIT; SET autocommit = 1").await.unwrap();
        assert!(
            export(&mut s, &dir, "SELECT a FROM t").await.is_ok(),
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn next_transaction_characteristics_are_refused_and_kept() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT)").await;
        let (dir, mut s) = open(&db).await;
        exec(&mut s, "SET TRANSACTION READ ONLY").await.unwrap();
        assert!(
            refused(&mut s, &dir, ExportRefusal::OpenTransaction).await,
            "{label}"
        );
        // The user's next transaction still gets the characteristics they set.
        exec(&mut s, "START TRANSACTION").await.unwrap();
        assert!(
            exec(&mut s, "INSERT INTO t VALUES (1)").await.is_err(),
            "{label}"
        );
        exec(&mut s, "ROLLBACK").await.unwrap();
        assert!(
            export(&mut s, &dir, "SELECT a FROM t").await.is_ok(),
            "{label}"
        );
        exec(
            &mut s,
            "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED",
        )
        .await
        .unwrap();
        assert!(
            export(&mut s, &dir, "SELECT a FROM t").await.is_ok(),
            "{label}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_the_server_cannot_prepare_is_neither_exported_nor_counted() {
    use super::{CountError, CountJob, count_statement};
    use dbento_testkit::MyFlavor;
    const WHY: &str = "before it runs";
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT); INSERT INTO t VALUES (1), (2)").await;
        let (dir, mut s) = open(&db).await;
        let texts: &[&str] = match db.flavor() {
            MyFlavor::Mysql => &["SHOW WARNINGS", "HELP 'SELECT'"],
            MyFlavor::Mariadb => &["EXECUTE IMMEDIATE 'SELECT a FROM t'"],
        };
        for sql in texts {
            let r = export(&mut s, &dir, sql).await;
            assert!(
                matches!(
                    &r,
                    Err(ExportError::Execute(ExecuteError::Unsupported { reason }))
                        if reason.contains(WHY)
                ),
                "{label}: {sql}: {r:?}"
            );
            let job = CountJob::new(*sql);
            let r = count_statement(&mut s, job, &ExportCancel::new(), &quiet).await;
            assert!(
                matches!(
                    &r,
                    Err(CountError::Execute(ExecuteError::Unsupported { reason }))
                        if reason.contains(WHY)
                ),
                "{label}: {sql}: {r:?}"
            );
            // The session itself still runs it, and still writes.
            exec(&mut s, sql).await.unwrap();
        }
        exec(&mut s, "INSERT INTO t VALUES (3)").await.unwrap();
        assert_eq!(count(&db, "t").await, "3", "{label}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_the_server_refuses_as_a_write_keeps_its_read_only_answer() {
    for (label, db) in dbento_testkit::my_matrix().await {
        setup(&db, "CREATE TABLE t (a INT) ENGINE = InnoDB").await;
        let (dir, mut s) = open(&db).await;
        let r = export(&mut s, &dir, "SELECT a FROM t FOR UPDATE").await;
        assert!(
            matches!(
                r,
                Err(ExportError::Execute(ExecuteError::ReadOnlyViolation { .. }))
            ),
            "{label}: {r:?}"
        );
    }
}
