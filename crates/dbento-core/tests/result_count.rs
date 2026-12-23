//! Result count: one statement re-run read-only, its rows counted as they stream past and
//! dropped; the session is settled and its read-only mode undone however the count ends.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::support::{Cell, MANY, my_fixtures, pg_fixture, run, sqlite_fixture};
use dbento_core::export::{
    CountError, CountJob, CountRefusal, CountSummary, ExportCancel, ExportProgress, count_statement,
};
use dbento_core::{Browse, BrowseError, Sort};
use dbento_core::{
    ExecuteError, Limits, ParamName, ParamValue, ParamValues, Session, SessionOptions,
};

/// 2,000,000 rows: still streaming when a test cancels the count.
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000000) SELECT x FROM r";
/// Rows without end, so only a cancel or the statement timeout stops it.
const ENDLESS: &str =
    "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r) SELECT x FROM r";

fn quiet(_: ExportProgress) {}

async fn count(s: &mut Session, job: CountJob) -> Result<CountSummary, CountError> {
    count_statement(s, job, &ExportCancel::new(), &quiet).await
}

/// The refusal `r` carries, if it is one.
fn refusal(r: &Result<CountSummary, CountError>) -> Option<CountRefusal> {
    if let Err(CountError::Refused(why)) = r {
        Some(*why)
    } else {
        None
    }
}

fn values(pairs: &[(&str, &str)]) -> ParamValues {
    let mut v = ParamValues::default();
    for (name, value) in pairs {
        v.set(
            ParamName::Named((*name).into()),
            ParamValue::Text((*value).into()),
        );
    }
    v
}

/// A plain INSERT still runs: the count gave the session its writes back.
async fn writes_again(s: &mut Session) {
    let r = run(s, "INSERT INTO t VALUES (99)", Limits::default()).await;
    assert!(r[0].is_ok(), "{:?}", r[0].as_ref().err());
}

/// The session's own value of a one-value SQLite pragma, read as text.
async fn pragma(s: &mut Session, name: &str) -> String {
    let sql = format!("SELECT CAST({name} AS TEXT) FROM pragma_{name}");
    let mut r = run(s, &sql, Limits::default()).await;
    let ran = r.remove(0).unwrap();
    match &ran.rows[0][0] {
        Cell::Text(t) => t.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{name}: {other:?}"),
    }
}

/// Cancels `cancel` at the first progress line.
fn stop_at_first(cancel: &ExportCancel) -> impl Fn(ExportProgress) + Send + Sync {
    let stop = cancel.clone();
    move |_| stop.cancel()
}

#[tokio::test]
async fn every_row_is_counted_and_the_first_batch_reports_progress() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let seen = AtomicU64::new(0);
    let tick = |p: ExportProgress| {
        seen.fetch_max(p.rows, Ordering::SeqCst);
    };
    let summary = count_statement(&mut s, CountJob::new(MANY), &ExportCancel::new(), &tick)
        .await
        .unwrap();
    assert_eq!((summary.rows, summary.extra_results), (5000, 0));
    assert!(seen.load(Ordering::SeqCst) > 0, "no progress was reported");
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE a = 99"), 1);
}

#[tokio::test]
async fn a_sqlite_count_binds_the_run_s_values_and_fails_unbound_without_them() {
    let fx = sqlite_fixture("CREATE TABLE t(a); INSERT INTO t VALUES (1),(2),(3)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT a FROM t WHERE a >= :lo";
    let bound = CountJob::new(sql).with_params(values(&[(":lo", "2"), (":hi", "9")]));
    assert_eq!(count(&mut s, bound).await.unwrap().rows, 2);
    let r = count(&mut s, CountJob::new(sql)).await;
    assert!(
        matches!(&r, Err(CountError::Execute(ExecuteError::UnboundParameters { names }))
            if names.len() == 1 && names[0] == ":lo"),
        "{r:?}"
    );
    writes_again(&mut s).await;
}

#[tokio::test]
async fn writes_scripts_and_statements_without_rows_are_refused_before_they_run() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    for (sql, want) in [
        ("INSERT INTO t VALUES (1) RETURNING a", CountRefusal::Writes),
        (
            "SELECT 1; INSERT INTO t VALUES (2)",
            CountRefusal::NotOneStatement,
        ),
        ("BEGIN", CountRefusal::NoColumns),
        ("PRAGMA query_only = 0", CountRefusal::NoColumns),
    ] {
        let r = count(&mut s, CountJob::new(sql)).await;
        assert_eq!(refusal(&r), Some(want), "{sql}: {r:?}");
    }
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
    assert_eq!(
        fx.count("SELECT count(*) FROM t WHERE a = 99"),
        1,
        "no transaction was left open"
    );
}

#[tokio::test]
async fn a_cancel_mid_count_reports_the_rows_so_far_and_the_session_runs_again() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let cancel = ExportCancel::new();
    let r = count_statement(
        &mut s,
        CountJob::new(HUGE),
        &cancel,
        &stop_at_first(&cancel),
    )
    .await;
    assert!(
        matches!(r, Err(CountError::Cancelled { rows }) if rows > 0),
        "{r:?}"
    );
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    let one = run(&mut s, "SELECT 1", Limits::default()).await;
    assert!(one[0].is_ok(), "{:?}", one[0].as_ref().err());
    // A cancel fired before the start runs nothing.
    let early = ExportCancel::new();
    early.cancel();
    let r = count_statement(&mut s, CountJob::new(MANY), &early, &quiet).await;
    assert!(matches!(r, Err(CountError::Cancelled { rows: 0 })), "{r:?}");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_failed_count_gives_the_session_its_writes_back() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = count(&mut s, CountJob::new("SELECT * FROM missing")).await;
    assert!(matches!(r, Err(CountError::Execute(_))), "{r:?}");
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn the_statement_timeout_ends_the_count_with_the_rows_so_far() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "statement_timeout = \"300ms\"\n");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        count(&mut s, CountJob::new(ENDLESS)),
    )
    .await
    .expect("the statement timeout ended the count");
    assert!(
        matches!(r, Err(CountError::TimedOut { rows }) if rows > 0),
        "{r:?}"
    );
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_postgres_count_binds_values_never_writes_and_survives_a_cancel() {
    let fx = pg_fixture("").await;
    let setup = "CREATE SEQUENCE s; CREATE TABLE t(a int); \
        INSERT INTO t SELECT g FROM generate_series(1, 2500) g";
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        count(&mut s, CountJob::new("SELECT a FROM t"))
            .await
            .unwrap()
            .rows,
        2500
    );
    let bound =
        CountJob::new("SELECT a FROM t WHERE a > :lo").with_params(values(&[(":lo", "2000")]));
    assert_eq!(count(&mut s, bound).await.unwrap().rows, 500);
    let r = count(&mut s, CountJob::new("SELECT nextval('s')")).await;
    assert!(
        matches!(
            r,
            Err(CountError::Refused(CountRefusal::Writes) | CountError::Execute(_))
        ),
        "{r:?}"
    );
    assert_eq!(
        fx.db
            .scalar("SELECT is_called::text FROM s")
            .await
            .as_deref(),
        Some("false")
    );
    let cte = "WITH d AS (DELETE FROM t RETURNING a) SELECT a FROM d";
    let r = count(&mut s, CountJob::new(cte)).await;
    assert_eq!(refusal(&r), Some(CountRefusal::Writes), "{r:?}");
    let r = count(&mut s, CountJob::new("SELECT 1; SELECT 2")).await;
    assert_eq!(refusal(&r), Some(CountRefusal::NotOneStatement), "{r:?}");
    let r = count(&mut s, CountJob::new("BEGIN")).await;
    assert!(
        matches!(
            r,
            Err(CountError::Execute(ExecuteError::TransactionControl { .. }))
        ),
        "{r:?}"
    );
    assert_eq!(
        fx.db
            .scalar("SELECT count(*)::text FROM t")
            .await
            .as_deref(),
        Some("2500")
    );
    let cancel = ExportCancel::new();
    let sql = "SELECT g FROM generate_series(1, 5000000) g";
    let r = count_statement(&mut s, CountJob::new(sql), &cancel, &stop_at_first(&cancel)).await;
    assert!(
        matches!(r, Err(CountError::Cancelled { rows }) if rows > 0),
        "{r:?}"
    );
    let one = run(&mut s, "SELECT 1", Limits::default()).await;
    assert!(
        one[0].is_ok(),
        "the session runs after a cancel: {:?}",
        one[0].as_ref().err()
    );
    writes_again(&mut s).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_count_matches_the_rows_on_every_matrix_server_and_refuses_a_write() {
    for (label, fx) in my_fixtures("").await {
        fx.exec("CREATE TABLE t (a INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)")
            .await;
        let mut s = fx.session(SessionOptions::default()).await;
        let r = count(&mut s, CountJob::new("SELECT a FROM t")).await;
        assert_eq!(r.as_ref().map(|c| c.rows).ok(), Some(3), "{label}: {r:?}");
        let r = count(&mut s, CountJob::new("INSERT INTO t VALUES (4)")).await;
        assert_eq!(refusal(&r), Some(CountRefusal::Writes), "{label}: {r:?}");
        writes_again(&mut s).await;
        let rows = fx.db.scalar("SELECT CAST(COUNT(*) AS CHAR) FROM t").await;
        assert_eq!(rows.as_deref(), Some("4"), "{label}");
    }
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_writable_duckdb_count_matches_the_rows_and_the_session_writes_again() {
    let fx = crate::support::duckdb_fixture(
        "CREATE TABLE t(a INTEGER); INSERT INTO t SELECT range FROM range(3000)",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        count(&mut s, CountJob::new("SELECT a FROM t"))
            .await
            .unwrap()
            .rows,
        3000
    );
    writes_again(&mut s).await;
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_count_never_runs_a_pragma_behind_an_empty_statement() {
    let fx = crate::support::duckdb_fixture("CREATE TABLE t(a INTEGER)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let r = count(&mut s, CountJob::new("; PRAGMA threads=2")).await;
    assert_eq!(refusal(&r), Some(CountRefusal::NoColumns), "{r:?}");
    let kept = "SELECT 1 WHERE current_setting('threads')::INTEGER = 2";
    let r = count(&mut s, CountJob::new(kept)).await;
    assert_eq!(
        r.unwrap().rows,
        0,
        "the count changed the session's threads"
    );
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn a_redis_session_is_refused_before_its_read_only_setup() {
    // Inside MULTI the read-only setup refuses OpenTransaction, so Engine proves the count
    // stopped before it.
    let fx = crate::support::rd("").await;
    let mut s = fx
        .session(dbento_testkit::RdUser::Writer, SessionOptions::default())
        .await;
    crate::support::read(&mut s, "MULTI").await;
    let r = count(&mut s, CountJob::new("GET str")).await;
    assert_eq!(refusal(&r), Some(CountRefusal::Engine), "{r:?}");
}

#[tokio::test]
async fn a_sqlite_browse_count_is_one_scalar_of_the_filtered_rows() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); \
         WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2500) \
         INSERT INTO t SELECT x, 'n' || x FROM r",
        "",
    );
    let target = fx.target("t").await;
    let browse = Browse::new(
        Some("id > 100 -- trailing".to_owned()),
        Some(Sort::new("name", true)),
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let summary = count(&mut s, CountJob::browse(&target, &browse).unwrap())
        .await
        .unwrap();
    assert_eq!(summary.rows, 2400);
    let hostile = Browse::new(Some("1=1; DELETE FROM t".to_owned()), None);
    assert_eq!(
        CountJob::browse(&target, &hostile).err(),
        Some(BrowseError::MultipleStatements)
    );
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2500);
}

#[tokio::test]
async fn a_postgres_browse_count_of_a_parent_counts_only_its_own_rows() {
    let fx = pg_fixture("").await;
    let setup = "CREATE TABLE par(a int); CREATE TABLE kid() INHERITS (par); \
        INSERT INTO par VALUES (1), (2); INSERT INTO kid VALUES (3)";
    fx.db.admin().await.batch_execute(setup).await.unwrap();
    let par = fx.target("public", "par").await;
    assert!(par.only());
    let mut s = fx.session(SessionOptions::default()).await;
    let all = count(&mut s, CountJob::browse(&par, &Browse::default()).unwrap()).await;
    assert_eq!(all.unwrap().rows, 2);
    let filtered = Browse::new(Some("a > 1".to_owned()), None);
    let some = count(&mut s, CountJob::browse(&par, &filtered).unwrap()).await;
    assert_eq!(some.unwrap().rows, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mysql_browse_count_reads_its_scalar_on_every_matrix_server() {
    for (label, fx) in my_fixtures("").await {
        fx.exec("CREATE TABLE t (a INT PRIMARY KEY); INSERT INTO t VALUES (1), (2), (3)")
            .await;
        let target = fx.target("t").await;
        let mut s = fx.session(SessionOptions::default()).await;
        let browse = Browse::new(Some("`a` > 1".to_owned()), None);
        let r = count(&mut s, CountJob::browse(&target, &browse).unwrap()).await;
        assert_eq!(r.as_ref().map(|c| c.rows).ok(), Some(2), "{label}: {r:?}");
    }
}
