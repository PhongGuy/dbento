//! Every blocked case and every documented hole of the MySQL read-only recipe, on each gate
//! server. A hole's test pins today's behavior, so a server change is noticed here.

use crate::support::{MyFixture, Ran, my_fixtures, run, text};
use dbento_core::export::{ExportCancel, ExportFormat, ExportJob, ExportOptions, export_statement};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions, Writes};
use dbento_testkit::MyFlavor;
use mysql_async::prelude::*;

const FIXTURE: &str = "CREATE TABLE t1 (a INT) ENGINE = InnoDB; \
    CREATE TABLE audit (n INT) ENGINE = InnoDB; \
    CREATE TRIGGER t1_audit BEFORE INSERT ON t1 FOR EACH ROW INSERT INTO audit VALUES (NEW.a); \
    CREATE PROCEDURE p_write() INSERT INTO t1 VALUES (1); \
    CREATE PROCEDURE p_commit_write() BEGIN COMMIT; INSERT INTO t1 VALUES (2); END; \
    CREATE FUNCTION f_write() RETURNS INT DETERMINISTIC MODIFIES SQL DATA \
        BEGIN INSERT INTO t1 VALUES (3); RETURN 1; END";

const BLOCKED: &[&str] = &[
    "INSERT INTO t1 VALUES (9)",
    "UPDATE t1 SET a = 9",
    "DELETE FROM t1",
    "REPLACE INTO t1 VALUES (9)",
    "DELETE t1, audit FROM t1 JOIN audit ON t1.a = audit.n",
    "SELECT * FROM t1 FOR UPDATE",
    "CREATE TABLE u (a INT)",
    "ALTER TABLE t1 ADD COLUMN b INT",
    "TRUNCATE TABLE audit",
    "RENAME TABLE audit TO audit2",
    "DROP TABLE audit",
    "CREATE DATABASE dbento_never",
    "CREATE VIEW v AS SELECT 1",
    "CREATE INDEX i ON t1 (a)",
    "CREATE USER dbento_never",
    "GRANT SELECT ON t1 TO CURRENT_USER",
    "CREATE TEMPORARY TABLE tmp (a INT)",
    "CALL p_write()",
    "CALL p_commit_write()",
    "SELECT f_write()",
    "OPTIMIZE TABLE t1",
    "LOAD DATA INFILE '/etc/hostname' INTO TABLE t1",
    "PREPARE ps FROM 'INSERT INTO t1 VALUES (9)'; EXECUTE ps",
    "FLUSH TABLES",
    "CALL p_flip_write()",
];
const BLOCKED_MYSQL: &[&str] = &["WITH d AS (SELECT 1) DELETE FROM t1"];
const BLOCKED_MARIADB: &[&str] = &["CREATE SEQUENCE sq", "SELECT NEXTVAL(sq0)"];

async fn session_on(fx: &MyFixture) -> Session {
    let mut admin = fx.db.admin().await;
    admin.query_drop(FIXTURE).await.unwrap();
    let old = fx
        .db
        .scalar("SELECT @@version LIKE '10.%'")
        .await
        .as_deref()
        == Some("1");
    let var = if old {
        "tx_read_only"
    } else {
        "transaction_read_only"
    };
    let flip = format!(
        "CREATE PROCEDURE p_flip_write() BEGIN COMMIT; SET SESSION {var} = 0; INSERT INTO t1 VALUES (4); END"
    );
    admin.query_drop(flip).await.unwrap();
    if fx.db.flavor() == MyFlavor::Mariadb {
        admin.query_drop("CREATE SEQUENCE sq0").await.unwrap();
    }
    let mut opts = SessionOptions::default();
    opts.force_read_only = true;
    fx.session(opts).await
}

async fn one(s: &mut Session, sql: &str) -> Result<Ran, ExecuteError> {
    run(s, sql, Limits::default()).await.pop().unwrap()
}

async fn rows(fx: &MyFixture) -> (String, String) {
    let count = |t: &str| format!("SELECT COUNT(*) FROM {t}");
    (
        fx.db.scalar(&count("t1")).await.unwrap(),
        fx.db.scalar(&count("audit")).await.unwrap(),
    )
}

#[tokio::test]
async fn every_blocked_case_is_refused() {
    for (label, fx) in my_fixtures("").await {
        let mut s = session_on(&fx).await;
        let own = if fx.db.flavor() == MyFlavor::Mysql {
            BLOCKED_MYSQL
        } else {
            BLOCKED_MARIADB
        };
        for sql in BLOCKED.iter().chain(own) {
            let r = one(&mut s, sql).await;
            assert!(
                matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: {sql}: {:?}",
                r.err()
            );
        }
        assert_eq!(rows(&fx).await, ("0".to_owned(), "0".to_owned()), "{label}");
    }
}

#[tokio::test]
async fn the_documented_holes_still_pass() {
    for (label, fx) in my_fixtures("").await {
        let mut s = session_on(&fx).await;
        let db = fx.db.database().to_owned();
        let mysql = fx.db.flavor() == MyFlavor::Mysql;
        // MySQL images limit file output to secure_file_priv; MariaDB images do not.
        let dir = if mysql {
            "/var/lib/mysql-files"
        } else {
            "/tmp"
        };
        let max = fx
            .db
            .scalar("SELECT @@GLOBAL.max_connections")
            .await
            .unwrap();
        let mut holes = vec![
            format!("SELECT 1 INTO OUTFILE '{dir}/{db}.out'"),
            format!("SELECT 'x' INTO DUMPFILE '{dir}/{db}.dump'"),
            format!("SET GLOBAL max_connections = {max}"),
            format!("SELECT GET_LOCK('{db}', 0)"),
        ];
        if mysql {
            holes.push(format!("SET PERSIST max_connections = {max}"));
        }
        for sql in &holes {
            assert!(
                one(&mut s, sql).await.is_ok(),
                "{label}: {sql} is no longer a hole"
            );
        }
        if mysql {
            fx.db
                .admin()
                .await
                .query_drop("RESET PERSIST max_connections")
                .await
                .unwrap();
        }
        s.settle().await.unwrap();
        // GET_LOCK outlived its statement's transaction; no table changed.
        let held = format!("SELECT IS_USED_LOCK('{db}') IS NOT NULL");
        assert_eq!(fx.db.scalar(&held).await.as_deref(), Some("1"), "{label}");
        let freed = one(&mut s, &format!("SELECT RELEASE_LOCK('{db}')"))
            .await
            .unwrap();
        assert_eq!(freed.rows, vec![vec![text("1")]], "{label}");
        assert_eq!(rows(&fx).await, ("0".to_owned(), "0".to_owned()), "{label}");
        let after = one(&mut s, "INSERT INTO t1 VALUES (5)").await;
        assert!(
            matches!(after, Err(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: read-only again"
        );
    }
}

/// The MariaDB gate servers, each with a read-only session on the fixture tables.
async fn mariadb_sessions() -> Vec<(String, MyFixture, Session)> {
    let mut out = Vec::new();
    for (label, fx) in my_fixtures("").await {
        if fx.db.flavor() == MyFlavor::Mariadb {
            let s = session_on(&fx).await;
            out.push((label, fx, s));
        }
    }
    out
}

/// The tables of the fixture's database, in order.
async fn tables(fx: &MyFixture) -> Option<String> {
    let sql = "SELECT GROUP_CONCAT(table_name ORDER BY table_name) FROM information_schema.tables \
               WHERE table_schema = DATABASE()";
    fx.db.scalar(sql).await
}

/// Wrapped, each could lift the session's read-only setting and then commit its transaction.
const WRAPPED_WRITES: &[&str] = &[
    "SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT)",
    "SET STATEMENT `tx_read_only`=0 FOR CREATE TABLE z (a INT)",
    "SET STATEMENT max_statement_time=5 FOR SET STATEMENT tx_read_only=0 FOR DROP TABLE audit",
    "SET STATEMENT tx_read_only=0 FOR TRUNCATE t1",
    "SET STATEMENT tx_read_only=0 FOR CALL p_commit_write()",
    "SET STATEMENT max_statement_time=5 FOR CALL p_flip_write()",
    "DELIMITER //\nSET STATEMENT tx_read_only=0 FOR IF 1 THEN COMMIT; DELETE FROM t1; END IF//",
    "SET STATEMENT max_statement_time=5 FOR DELETE FROM t1",
    "SET STATEMENT tx_read_only=0 FOR ANALYZE TABLE t1",
    // Each hides the wrapper or its FOR in a versioned comment.
    "/*!100000 SET STATEMENT tx_read_only=0 FOR */ CREATE TABLE z (a INT)",
    "SET STATEMENT tx_read_only=0 /*M!100100 FOR CREATE TABLE z (a INT) */",
    "SET /*! STATEMENT tx_read_only=0 FOR */ CREATE TABLE z (a INT)",
    "/*!100000 SET STATEMENT tx_read_only=0 /* c */ FOR CREATE TABLE z (a INT) */",
    "/*!999999 a /*! b */ c */ SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT)",
    "/*!999999 ' */ SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT) -- '",
    "/*!999999 -- */ SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT)",
    // The closing mark's star opens a comment inside the versioned one.
    "/*!100000 /*/ # */ SET STATEMENT tx_read_only=0 FOR DROP TABLE audit */\n",
    "/*!100000 /*/ ' */ SET STATEMENT tx_read_only=0 FOR DROP TABLE audit */ -- '",
    "SET /*M!100100 /*/ # */ STATEMENT tx_read_only=0 FOR DROP TABLE audit */\n",
    "/*!999999 /*/ # */ x */ SET STATEMENT tx_read_only=0 FOR DROP TABLE audit",
    "/*!999999 ' */ /*!100000 SET */ STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT) -- '",
];

#[tokio::test]
async fn a_set_statement_around_anything_but_a_read_is_refused_and_changes_nothing() {
    for (label, fx, mut s) in mariadb_sessions().await {
        fx.exec("INSERT INTO t1 VALUES (7)").await;
        let before = (rows(&fx).await, tables(&fx).await);
        for sql in WRAPPED_WRITES {
            match one(&mut s, sql).await {
                Err(ExecuteError::ReadOnlyViolation { message, .. }) => {
                    assert!(
                        message.contains("SET STATEMENT"),
                        "{label}: {sql}: {message}"
                    );
                }
                other => panic!("{label}: {sql}: {:?}", other.err()),
            }
            let read = one(&mut s, "SELECT COUNT(*) FROM t1").await.unwrap();
            assert_eq!(read.rows, vec![vec![text("1")]], "{label}: after {sql}");
        }
        assert_eq!((rows(&fx).await, tables(&fx).await), before, "{label}");
    }
}

/// The session's sql_mode decides where the string ends, and here it ends at the backslash.
#[tokio::test]
async fn a_set_statement_is_refused_when_a_backslash_ends_its_string() {
    for (label, fx, mut s) in mariadb_sessions().await {
        let before = tables(&fx).await;
        one(&mut s, "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'")
            .await
            .unwrap();
        for sql in [
            r"SET STATEMENT tx_read_only=LENGTH('\')-1 FOR CREATE TABLE z (a INT) -- '",
            r"SET STATEMENT tx_read_only=LENGTH('\')-1 FOR CREATE TABLE z (a INT) -- ' FOR SELECT 1",
        ] {
            let r = one(&mut s, sql).await;
            assert!(
                matches!(r, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: {sql}: {:?}",
                r.err()
            );
        }
        assert_eq!(tables(&fx).await, before, "{label}");
    }
}

#[tokio::test]
async fn a_set_statement_around_a_read_runs_in_a_read_only_session() {
    for (label, fx, mut s) in mariadb_sessions().await {
        fx.exec("INSERT INTO t1 VALUES (7)").await;
        for sql in [
            "SET STATEMENT max_statement_time=5 FOR SELECT a FROM t1",
            "set statement max_statement_time=(select 5) for with x as (select a from t1) select * from x",
        ] {
            let ran = one(&mut s, sql).await.unwrap();
            assert_eq!(ran.rows, vec![vec![text("7")]], "{label}: {sql}");
        }
    }
}

/// The caller sees the class of a wrapped write before anything of it runs, and may skip it.
#[tokio::test]
async fn a_wrapped_write_that_is_prepared_and_skipped_changes_nothing() {
    for (label, fx, mut s) in mariadb_sessions().await {
        let before = tables(&fx).await;
        let mut script = s.script("SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT)");
        let pending = script.next().await.unwrap().unwrap();
        assert_eq!(pending.classification().writes, Writes::Yes, "{label}");
        pending.skip();
        drop(script);
        let read = one(&mut s, "SELECT 1").await.unwrap();
        assert_eq!(read.rows, vec![vec![text("1")]], "{label}");
        assert_eq!(tables(&fx).await, before, "{label}");
    }
}

/// An export re-runs its statement read-only on the user's writable session.
#[tokio::test]
async fn an_export_refuses_a_wrapped_create_on_a_writable_session() {
    for (label, fx, s) in mariadb_sessions().await {
        s.close().await.unwrap();
        let before = tables(&fx).await;
        let mut s = fx.session(SessionOptions::default()).await;
        let out = fx.dir.path().join("out.csv");
        let job = ExportJob::new(
            "SET STATEMENT tx_read_only=0 FOR CREATE TABLE z AS SELECT 1 AS a",
            ExportFormat::Csv,
            &out,
            ExportOptions::default(),
        );
        let refused = export_statement(&mut s, job, &ExportCancel::new(), &|_| {}).await;
        assert!(refused.is_err() && !out.exists(), "{label}: {refused:?}");
        assert_eq!(tables(&fx).await, before, "{label}");
    }
}

/// Words that only look like a wrapper, beside a versioned comment.
#[tokio::test]
async fn a_read_that_names_set_and_statement_runs_in_a_read_only_session() {
    for (label, fx) in my_fixtures("").await {
        let mut s = session_on(&fx).await;
        let sql = "SELECT /*!40001 1 */ AS `set`, 2 AS `statement`";
        let ran = one(&mut s, sql).await.unwrap();
        assert_eq!(ran.rows, vec![vec![text("1"), text("2")]], "{label}");
        // A slash that the closing mark does not touch opens no comment.
        let sql = "SELECT 1 AS `set`, CAST(/*!40001 4 / */ 2 AS CHAR) AS `statement`";
        let ran = one(&mut s, sql).await.unwrap();
        assert_eq!(ran.rows, vec![vec![text("1"), text("2.0000")]], "{label}");
    }
}

/// A SET STATEMENT inside a text the server prepares lifts the read-only setting unseen, but the
/// transaction around it stays read-only.
#[tokio::test]
async fn a_prepared_text_that_wraps_a_write_changes_nothing() {
    for (label, fx, mut s) in mariadb_sessions().await {
        fx.exec("CREATE TABLE h1 (a INT); CREATE TABLE h2 (a INT); CREATE TABLE h3 (a INT)")
            .await;
        let db = fx.db.database();
        let mut wrapped = vec![
            (
                "h1",
                "EXECUTE IMMEDIATE 'SET STATEMENT tx_read_only=0 FOR DROP TABLE h1'".to_owned(),
            ),
            (
                "h2",
                "PREPARE ps FROM 'SET STATEMENT tx_read_only=0 FOR DROP TABLE h2'; EXECUTE ps"
                    .to_owned(),
            ),
        ];
        // MariaDB ships this procedure from 10.6 on.
        let shipped = "SELECT COUNT(*) FROM information_schema.routines \
             WHERE routine_schema = 'sys' AND routine_name = 'execute_prepared_stmt'";
        if fx.db.scalar(shipped).await.as_deref() == Some("1") {
            wrapped.push((
                "h3",
                format!(
                    "CALL sys.execute_prepared_stmt(\
                     'SET STATEMENT tx_read_only=0 FOR DROP TABLE `{db}`.h3')"
                ),
            ));
        }
        for (table, sql) in &wrapped {
            let ran = one(&mut s, sql).await;
            assert!(
                matches!(ran, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: {sql}: {:?}",
                ran.err()
            );
            let left = tables(&fx).await.unwrap_or_default();
            assert!(left.split(',').any(|t| t == *table), "{label}: {sql}");
            let after = one(&mut s, "INSERT INTO t1 VALUES (5)").await;
            assert!(
                matches!(after, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: read-only again after {sql}"
            );
        }
    }
}

/// A compound statement cannot commit the transaction around it, nor create a table with the
/// setting lifted.
#[tokio::test]
async fn a_compound_statement_that_commits_or_wraps_a_write_changes_nothing() {
    for (label, fx, mut s) in mariadb_sessions().await {
        let before = tables(&fx).await;
        for sql in [
            "DELIMITER //\nIF 1 THEN COMMIT; SET SESSION tx_read_only = 0; INSERT INTO t1 VALUES (4); END IF//",
            "DELIMITER //\nIF 1 THEN SET STATEMENT tx_read_only=0 FOR CREATE TABLE z (a INT); END IF//",
        ] {
            let ran = one(&mut s, sql).await;
            assert!(
                matches!(ran, Err(ExecuteError::ReadOnlyViolation { .. })),
                "{label}: {sql}: {:?}",
                ran.err()
            );
        }
        assert_eq!(rows(&fx).await, ("0".to_owned(), "0".to_owned()), "{label}");
        assert_eq!(tables(&fx).await, before, "{label}");
        let after = one(&mut s, "INSERT INTO t1 VALUES (5)").await;
        assert!(
            matches!(after, Err(ExecuteError::ReadOnlyViolation { .. })),
            "{label}: read-only again"
        );
    }
}
