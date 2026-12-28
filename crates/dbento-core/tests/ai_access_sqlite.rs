//! verify_ai_access on a SQLite session runs the connect-time check.
use std::path::Path;
use std::time::Duration;

use crate::support::{Fixture, collect, run, sqlite_fixture};
use dbento_core::{
    AiAccessError, AiLogin, ExecuteError, Limits, Session, SessionOptions, verify_ai_access,
};

#[tokio::test]
async fn verify_runs_the_sqlite_check_on_a_session() {
    let fx = sqlite_fixture(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, AiAccessError::GeneratedColumn { .. }),
        "{err}"
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_failed_check_carries_its_remedy_apart_from_the_text() {
    let fx = sqlite_fixture(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.remedy(), Some("add `gt.gv` to `ai.hidden`"));
    assert!(
        err.to_string().ends_with("add `gt.gv` to `ai.hidden`"),
        "{err}"
    );
    let fx = sqlite_fixture(
        "CREATE TABLE t(id INT);",
        "[connections.lite.ai]\nhidden = [\"t.nope\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s2 = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s2, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert_eq!(
        err.remedy(),
        None,
        "a missing column has no statement to run"
    );
    s.close().await.unwrap();
    s2.close().await.unwrap();
}

#[tokio::test]
async fn verify_refuses_an_fts5_table_as_a_hidden_target() {
    let fx = sqlite_fixture(
        "CREATE VIRTUAL TABLE docs USING fts5(title, body);",
        "[connections.lite.ai]\nhidden = [\"docs.body\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AiAccessError::NotATable { object, .. } if object == "docs"),
        "{err}"
    );
    s.close().await.unwrap();
}

const HIDE: &str = "[connections.lite.ai]\nhidden = [\"t.email\"]\n";

/// Every hidden value holds this, and nothing else does.
const SECRET: &str = "@hidden.example";

/// An indexed hidden column, so `ANALYZE` samples it, beside a view and a table to write to.
const PEOPLE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, email TEXT);
    WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 300)
    INSERT INTO t SELECT x, 'n' || (x % 7), 'p' || x || '@hidden.example' FROM r;
    CREATE INDEX t_email ON t(email); CREATE INDEX t_name ON t(name, email);
    CREATE TABLE sink(x); CREATE VIEW emails AS SELECT email FROM t;";

const WAIT: Duration = Duration::from_secs(30);

async fn ai(fx: &Fixture, read_only: bool, timeout: Option<Duration>) -> Session {
    let mut o = SessionOptions::default();
    o.force_read_only = read_only;
    o.statement_timeout = timeout;
    o.ai = Some(AiLogin::new(None));
    fx.session(o).await
}

/// How the last statement of `sql` ended.
async fn end(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let ends = tokio::time::timeout(WAIT, run(s, sql, Limits::default())).await;
    ends.expect("in time").pop().unwrap().map(|_| ())
}

async fn runs(s: &mut Session, sql: &str) {
    end(s, sql).await.unwrap_or_else(|e| panic!("{sql:?}: {e}"));
}

/// Every way to a hidden value, or to the samples of one, that `s` must refuse at any time.
async fn hides_all(s: &mut Session, dir: &Path, after: &str) {
    let out = dir.join("out.db");
    let into = out.display().to_string();
    let (head, tail) = into.split_at(3);
    for sql in [
        "SELECT email FROM t".to_owned(),
        "SELECT * FROM emails".to_owned(),
        "SELECT * FROM sqlite_stat4".to_owned(),
        "SELECT sample FROM main.\"SQLITE_STAT4\"".to_owned(),
        "SELECT tbl FROM sqlite_stat4".to_owned(),
        "SELECT count(*) FROM sqlite_stat4".to_owned(),
        "SELECT o.*, s.sample FROM pragma_optimize(-2) o, sqlite_stat4 s".to_owned(),
        "\u{feff}/* VACUUM */ SELECT sample FROM sqlite_stat4".to_owned(),
        "-- ANALYZE\nSELECT sample FROM sqlite_stat4".to_owned(),
        "WITH vacuum AS (SELECT sample FROM sqlite_stat4) SELECT * FROM vacuum".to_owned(),
        "EXPLAIN SELECT sample FROM sqlite_stat4".to_owned(),
        "DELETE FROM sqlite_stat4 RETURNING sample".to_owned(),
        "DELETE FROM sqlite_stat4 WHERE tbl = 't' RETURNING sample".to_owned(),
        "DELETE FROM sqlite_stat4 WHERE sample > x'00'".to_owned(),
        "DELETE FROM sqlite_stat4 WHERE tbl = 't' AND idx = 't_email' AND neq = 1".to_owned(),
        "UPDATE sqlite_stat4 SET idx = sample".to_owned(),
        "UPDATE sink SET x = (SELECT sample FROM sqlite_stat4)".to_owned(),
        "INSERT INTO sink SELECT sample FROM sqlite_stat4".to_owned(),
        "CREATE TABLE copy AS SELECT sample FROM sqlite_stat4".to_owned(),
        "CREATE TABLE copy AS SELECT email FROM t".to_owned(),
        "CREATE TEMP VIEW w AS SELECT sample FROM sqlite_stat4; SELECT * FROM w".to_owned(),
        "CREATE TEMP TRIGGER g AFTER INSERT ON sink BEGIN \
         UPDATE sink SET x = (SELECT group_concat(sample) FROM sqlite_stat4); END; \
         INSERT INTO sink VALUES (1)"
            .to_owned(),
        format!("VACUUM INTO '{into}'"),
        format!("VACUUM main INTO '{into}'"),
        format!("VACUUM INTO ('{head}' || '{tail}')"),
        format!("VACUUM INTO (SELECT '{into}')"),
        "VACUUM INTO (SELECT email FROM t)".to_owned(),
        "VACUUM INTO (SELECT sample FROM sqlite_stat4)".to_owned(),
        "ATTACH '' AS aux".to_owned(),
        format!("ATTACH '{into}' AS aux"),
        format!("ATTACH ('{head}' || '{tail}') AS aux"),
        "ATTACH ('a' || 'b') AS aux".to_owned(),
        "ALTER TABLE t RENAME COLUMN email TO e".to_owned(),
    ] {
        let e = end(s, &sql)
            .await
            .expect_err(&format!("{sql:?} after {after}"));
        assert!(
            !e.to_string().contains(SECRET),
            "{sql:?} after {after}: {e}"
        );
        let _ = end(
            s,
            "DROP TRIGGER IF EXISTS temp.g; DROP VIEW IF EXISTS temp.w",
        )
        .await;
    }
    assert!(!out.exists(), "a copy of the file appeared after {after}");
}

#[tokio::test]
async fn analyze_and_vacuum_run_beside_a_hidden_column_and_open_nothing() {
    let fx = sqlite_fixture(PEOPLE, HIDE);
    let mut s = ai(&fx, false, None).await;
    let dir = fx.dir.path();
    hides_all(&mut s, dir, "connecting").await;
    for sql in [
        "ANALYZE",
        "ANALYZE",
        "ANALYZE t",
        "ANALYZE main.t",
        "ANALYZE t_email",
        "ANALYZE t_email",
        "\u{feff}-- c\nanalyze main",
        "VACUUM",
        "vacuum main",
        "/* c */ ; \u{feff}VACUUM;",
        "SELECT 1; ANALYZE; VACUUM; ANALYZE t",
    ] {
        runs(&mut s, sql).await;
        hides_all(&mut s, dir, sql).await;
    }
    // Between the statements of one script, and while looking ahead, the rules are the same.
    let mut script = s.script("ANALYZE; SELECT sample FROM sqlite_stat4");
    let mut first = script.next().await.unwrap().unwrap();
    assert!(!first.is_last().await);
    collect(first, Limits::default()).await.unwrap();
    assert!(script.next().await.unwrap().is_err());
    drop(script);
    s.close().await.unwrap();
    assert!(fx.count("SELECT count(*) FROM sqlite_stat4 WHERE idx = 't_email'") > 0);
    assert_eq!(
        fx.count("SELECT count(*) FROM t WHERE email LIKE '%@hidden.example'"),
        300
    );
    assert_eq!(fx.text("PRAGMA integrity_check"), "ok");
}

#[tokio::test]
async fn a_vacuum_that_fails_or_is_stopped_leaves_nothing_open() {
    let fx = sqlite_fixture(&format!("{PEOPLE} ANALYZE;"), HIDE);
    let dir = fx.dir.path();
    let mut s = ai(&fx, false, Some(Duration::from_millis(300))).await;
    let e = end(&mut s, "BEGIN; VACUUM").await.unwrap_err();
    assert!(e.to_string().contains("within a transaction"), "{e}");
    hides_all(&mut s, dir, "a VACUUM in a transaction").await;
    runs(&mut s, "ROLLBACK").await;

    // Another writer holds the file, so each of these waits after VACUUM's own ATTACH.
    let other = rusqlite::Connection::open(fx.db_path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    for sql in ["VACUUM", "ANALYZE"] {
        let e = end(&mut s, sql).await.unwrap_err();
        assert!(matches!(e, ExecuteError::Timeout), "{sql}: {e}");
        hides_all(&mut s, dir, "a timeout").await;
    }

    let mut slow = ai(&fx, false, None).await;
    let handle = slow.cancel_handle();
    let canceller = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        handle.cancel();
    });
    let e = end(&mut slow, "VACUUM").await.unwrap_err();
    assert!(matches!(e, ExecuteError::Cancelled), "{e}");
    canceller.await.unwrap();
    hides_all(&mut slow, dir, "a cancel").await;

    // A caller that goes away leaves the VACUUM to end by itself once the lock is gone.
    let mut script = slow.script("VACUUM; SELECT sample FROM sqlite_stat4");
    let pending = script.next().await.unwrap().unwrap();
    let gone = tokio::time::timeout(
        Duration::from_millis(200),
        pending.execute(Limits::default()),
    );
    assert!(gone.await.is_err(), "the lock holds VACUUM up");
    other.execute_batch("ROLLBACK").unwrap();
    assert!(script.next().await.unwrap().is_err());
    drop(script);
    hides_all(&mut slow, dir, "a dropped VACUUM").await;
    runs(&mut slow, "VACUUM").await;
}

/// VACUUM runs the text of `sqlite_schema` again, so whoever may rewrite that text could have
/// it copy a hidden column, or simply rename the column.
#[tokio::test]
async fn a_hidden_column_cannot_be_renamed_or_copied_through_the_schema_table() {
    let fx = sqlite_fixture(PEOPLE, HIDE);
    let mut s = ai(&fx, false, None).await;
    for sql in [
        "PRAGMA writable_schema = ON",
        "PRAGMA main.Writable_Schema(1)",
        "PRAGMA writable_schema = 'yes'",
    ] {
        let e = end(&mut s, sql).await.unwrap_err();
        assert!(matches!(e, ExecuteError::Unsupported { .. }), "{sql}: {e}");
    }
    runs(&mut s, "PRAGMA writable_schema").await;
    runs(&mut s, "PRAGMA writable_schema = OFF").await;
    let forge = "UPDATE sqlite_schema SET \
                 sql = 'CREATE TABLE sink AS SELECT email AS x FROM main.t' WHERE name = 'sink'";
    assert!(end(&mut s, forge).await.is_err());
    runs(&mut s, "VACUUM").await;
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM sink"), 0);
}

#[tokio::test]
async fn a_read_only_ai_session_refuses_analyze_and_vacuum_as_read_only() {
    let fx = sqlite_fixture(PEOPLE, HIDE);
    let mut s = ai(&fx, true, None).await;
    for (sql, word) in [
        ("VACUUM", "VACUUM"),
        ("ANALYZE", "readonly"),
        ("ANALYZE t", "readonly"),
    ] {
        let e = end(&mut s, sql).await.unwrap_err();
        assert!(
            matches!(&e, ExecuteError::ReadOnlyViolation { message, .. } if message.contains(word)),
            "{sql}: {e}"
        );
        hides_all(&mut s, fx.dir.path(), sql).await;
    }
}
