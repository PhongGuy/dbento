//! A write whose returned rows are cut at the row limit is kept whole on the engines that save it
//! apart from its rows, and a failure that only its end can tell is told.
use crate::support::{my_fixture, pg_fixture, run, sqlite_fixture, text};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions};
use std::time::Duration;

/// Runs `sql` cut after three rows and settles what it left, all within a time limit.
async fn cut_at_three(s: &mut Session, sql: &str) {
    let mut limits = Limits::default();
    limits.max_rows = Some(3);
    let work = async {
        let ran = run(s, sql, limits).await.remove(0).unwrap();
        assert_eq!((ran.rows.len(), ran.outcome.truncated), (3, true), "{sql}");
        s.settle().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(30), work)
        .await
        .unwrap_or_else(|_| panic!("{sql} never ended"));
}

#[tokio::test]
async fn sqlite_keeps_a_cut_delete() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t WITH RECURSIVE r(x) AS \
         (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 5000) SELECT x FROM r",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    cut_at_three(&mut s, "DELETE FROM t RETURNING a").await;
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

/// Text that is not UTF-8 is still shown, so it cannot end the write before its commit.
#[tokio::test]
async fn sqlite_tells_a_failed_deferred_check_behind_text_that_is_not_utf8() {
    let fx = sqlite_fixture(
        "CREATE TABLE p(id INTEGER PRIMARY KEY); \
         CREATE TABLE c(p INTEGER REFERENCES p(id) DEFERRABLE INITIALLY DEFERRED)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "PRAGMA foreign_keys = ON; INSERT INTO c VALUES (9) RETURNING CAST(x'ff' AS TEXT)";
    let ran = run(&mut s, sql, Limits::default()).await.pop().unwrap();
    let e = ran.err().expect("the commit fails");
    assert!(
        matches!(&e, ExecuteError::Database { message, .. } if message.contains("FOREIGN KEY")),
        "{e:?}"
    );
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM c"), 0);
}

#[tokio::test]
async fn postgres_keeps_a_cut_write_that_a_query_reads_from_its_with() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let setup = "CREATE TABLE t AS SELECT g AS a FROM generate_series(1, 50000) g";
    run(&mut s, setup, Limits::default())
        .await
        .remove(0)
        .unwrap();
    let sql = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
    cut_at_three(&mut s, sql).await;
    s.close().await.unwrap();
    let left = fx.db.scalar("SELECT count(*) FROM t").await;
    assert_eq!(left.as_deref(), Some("0"));
}

#[tokio::test]
async fn mariadb_keeps_a_cut_delete() {
    let fx = my_fixture(dbento_testkit::mariadb_db().await, "");
    let mut s = fx.session(SessionOptions::default()).await;
    for setup in [
        "CREATE TABLE t(a INT)",
        "INSERT INTO t SELECT seq FROM seq_1_to_50000",
    ] {
        run(&mut s, setup, Limits::default())
            .await
            .remove(0)
            .unwrap();
    }
    cut_at_three(&mut s, "DELETE FROM t RETURNING a").await;
    let left = run(&mut s, "SELECT count(*) FROM t", Limits::default()).await;
    assert_eq!(left[0].as_ref().unwrap().rows, [vec![text("0")]]);
    s.close().await.unwrap();
}

#[cfg(feature = "surrealdb")]
#[tokio::test]
async fn surrealdb_keeps_a_cut_delete() {
    let db = dbento_testkit::surreal_db().await;
    db.admin("CREATE |big:1..=2000| SET name = 'row'").await;
    let mut s = crate::support::sr_root(&db, "", SessionOptions::default()).await;
    cut_at_three(&mut s, "DELETE big RETURN BEFORE").await;
    let left = run(&mut s, "RETURN count(SELECT * FROM big)", Limits::default()).await;
    assert_eq!(left[0].as_ref().unwrap().rows, [vec![text("0")]]);
    s.close().await.unwrap();
}
