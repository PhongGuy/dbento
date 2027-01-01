//! Whole-result export: one statement re-run read-only and streamed to a file that appears
//! only once every row is written; any other end leaves the destination as it was.
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::support::{Cell, MANY, pg_fixture, run, sqlite_fixture};
use dbento_core::export::{
    ExportCancel, ExportError, ExportFormat, ExportJob, ExportOptions, ExportProgress,
    ExportRefusal, export_statement,
};
use dbento_core::{
    ExecuteError, LandError, Limits, ParamName, ParamValue, ParamValues, Session, SessionOptions,
    TempRecords,
};

/// 2,000,000 rows: still streaming when a test cancels or drops the export.
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 2000000) SELECT x FROM r";

fn options() -> ExportOptions {
    ExportOptions::default()
        .with_headers(true)
        .with_trailing_newline(true)
}

fn csv(sql: &str, path: &Path) -> ExportJob {
    ExportJob::new(sql, ExportFormat::Csv, path, options())
}

fn quiet(_: ExportProgress) {}

/// Values by name, as a parameterized run gave them.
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

/// Exports `sql` bound with `params` and expects the file to hold `want`; a value only another
/// statement of the run used rides along and is ignored.
async fn exports_bound(s: &mut Session, dir: &Path, sql: &str, params: ParamValues, want: &str) {
    let out = dir.join("bound.csv");
    let job = csv(sql, &out).with_params(params);
    let summary = export_statement(s, job, &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(std::fs::read_to_string(&out).unwrap(), want, "{sql}");
    assert_eq!(summary.rows, want.lines().count() as u64 - 1, "{sql}");
}

/// Exports `sql` without values: the export fails as unbound and writes nothing.
async fn refuses_unbound(s: &mut Session, dir: &Path, sql: &str, label: &str) {
    let out = dir.join("unbound.csv");
    let r = export_statement(s, csv(sql, &out), &ExportCancel::new(), &quiet).await;
    match r {
        Err(ExportError::Execute(ExecuteError::UnboundParameters { names })) => {
            assert_eq!(names, vec![label.to_owned()], "{sql}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!out.exists(), "the file was written");
    assert!(temps(dir).is_empty(), "a temp file was left");
}

/// Temp files an export left in `dir`.
fn temps(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".dbento-export-"))
        .collect()
}

/// A plain INSERT still runs: the export gave the session its writes back.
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

#[tokio::test]
async fn every_row_lands_in_the_file_and_the_first_batch_reports_progress() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("all.csv");
    let seen = AtomicU64::new(0);
    let tick = |p: ExportProgress| {
        seen.fetch_max(p.rows, Ordering::SeqCst);
    };
    let summary = export_statement(&mut s, csv(MANY, &out), &ExportCancel::new(), &tick)
        .await
        .unwrap();
    assert_eq!((summary.rows, summary.extra_results), (5000, 0));
    assert!(seen.load(Ordering::SeqCst) > 0, "no progress was reported");
    let text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(text.lines().count(), 5001);
    assert!(
        text.starts_with("x\n1\n2\n") && text.ends_with("5000\n"),
        "{}",
        &text[..20]
    );
    assert!(temps(fx.dir.path()).is_empty(), "a temp file was left");
    writes_again(&mut s).await;
    assert_eq!(fx.count("SELECT count(*) FROM t WHERE a = 99"), 1);
}

#[tokio::test]
async fn the_temp_file_is_on_record_only_while_the_export_runs() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("temp-files");
    let on_record = || std::fs::read_dir(&dir).map_or(0, Iterator::count);
    let during = AtomicUsize::new(0);
    let tick = |_: ExportProgress| {
        during.fetch_max(on_record(), Ordering::SeqCst);
    };
    let out = fx.dir.path().join("all.csv");
    let job = csv(MANY, &out).with_temp_records(TempRecords::new(&dir));
    export_statement(&mut s, job, &ExportCancel::new(), &tick)
        .await
        .unwrap();
    assert_eq!(during.load(Ordering::SeqCst), 1);
    assert_eq!(on_record(), 0);
    assert!(out.exists());
}

#[tokio::test]
async fn a_cancel_mid_stream_leaves_the_old_file_whole() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("old.csv");
    std::fs::write(&out, "old\n").unwrap();
    let cancel = ExportCancel::new();
    let stop = cancel.clone();
    let tick = move |_: ExportProgress| stop.cancel();
    let r = export_statement(&mut s, csv(HUGE, &out), &cancel, &tick).await;
    assert!(
        matches!(r, Err(ExportError::Cancelled { rows }) if rows > 0),
        "{r:?}"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "old\n");
    assert!(temps(fx.dir.path()).is_empty(), "a temp file was left");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_cancel_before_the_start_runs_nothing() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("none.csv");
    let cancel = ExportCancel::new();
    cancel.cancel();
    let r = export_statement(&mut s, csv(MANY, &out), &cancel, &quiet).await;
    assert!(
        matches!(r, Err(ExportError::Cancelled { rows: 0 })),
        "{r:?}"
    );
    assert!(!out.exists(), "the file was written");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_writer_that_cannot_create_its_file_fails_and_keeps_the_session() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("missing").join("out.csv");
    let r = export_statement(&mut s, csv(MANY, &out), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(
            &r,
            Err(ExportError::Destination(LandError::NoFolder { .. }))
        ),
        "{r:?}"
    );
    assert!(!out.exists(), "the file was written");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_dropped_export_removes_its_temp_file() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("dropped.csv");
    let cancel = ExportCancel::new();
    let mut export = Box::pin(export_statement(&mut s, csv(HUGE, &out), &cancel, &quiet));
    // Dropped only once its writer has made the temp file, so the cleanup is real.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while temps(fx.dir.path()).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "no temp file appeared"
        );
        tokio::select! {
            r = &mut export => panic!("the export ended before it was dropped: {r:?}"),
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
    }
    drop(export);
    while !temps(fx.dir.path()).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "{:?}",
            temps(fx.dir.path())
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!out.exists(), "the file was written");
}

#[tokio::test]
async fn writes_scripts_and_statements_without_rows_are_refused_before_they_run() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("refused.csv");
    for (sql, want) in [
        (
            "INSERT INTO t VALUES (1) RETURNING a",
            ExportRefusal::Writes,
        ),
        (
            "SELECT 1; INSERT INTO t VALUES (2)",
            ExportRefusal::NotOneStatement,
        ),
        ("BEGIN", ExportRefusal::NoColumns),
    ] {
        let r = export_statement(&mut s, csv(sql, &out), &ExportCancel::new(), &quiet).await;
        assert!(
            matches!(&r, Err(ExportError::Refused(got)) if *got == want),
            "{sql}: {r:?}"
        );
    }
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
    assert!(!out.exists(), "the file was written");
    writes_again(&mut s).await;
    assert_eq!(
        fx.count("SELECT count(*) FROM t WHERE a = 99"),
        1,
        "no transaction was left open"
    );
}

#[tokio::test]
async fn a_pragma_that_would_lift_query_only_is_refused_and_query_only_is_unchanged() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("pragma.csv");
    let lift = || csv("PRAGMA query_only = 0", &out);
    let r = export_statement(&mut s, lift(), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(r, Err(ExportError::Refused(ExportRefusal::NoColumns))),
        "{r:?}"
    );
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
    // A query_only the user set stays on: the refused PRAGMA did not lift it either.
    run(&mut s, "PRAGMA query_only = 1", Limits::default()).await;
    let r = export_statement(&mut s, lift(), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(r, Err(ExportError::Refused(ExportRefusal::NoColumns))),
        "{r:?}"
    );
    assert_eq!(pragma(&mut s, "query_only").await, "1");
    assert!(!out.exists(), "the file was written");
}

#[tokio::test]
async fn a_sqlite_pragma_is_refused_before_it_is_prepared() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("pragma.csv");
    let cache = pragma(&mut s, "cache_size").await;
    // SQLite applies some pragmas while preparing; cache_size is never restored, so an
    // unchanged value proves the statement was never even prepared.
    for sql in [
        "PRAGMA cache_size = 123",
        "  pragma cache_size = 124",
        "/* x */ PRAGMA cache_size = 125",
        "-- x\nPRAGMA cache_size = 126",
        "/* a */ -- b\n /* c */ Pragma cache_size(127)",
        "SELECT 1; PRAGMA cache_size = 77",
        "EXPLAIN PRAGMA cache_size = 78",
        "EXPLAIN QUERY PLAN PRAGMA cache_size = 79",
    ] {
        let r = export_statement(&mut s, csv(sql, &out), &ExportCancel::new(), &quiet).await;
        assert!(
            matches!(r, Err(ExportError::Refused(ExportRefusal::NoColumns))),
            "{sql}: {r:?}"
        );
        assert_eq!(pragma(&mut s, "cache_size").await, cache, "{sql}");
    }
    assert!(!out.exists(), "the file was written");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_pragma_table_valued_function_still_exports() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("columns.csv");
    let sql = "SELECT name FROM pragma_table_info('t')";
    let summary = export_statement(&mut s, csv(sql, &out), &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(summary.rows, 1);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "name\na\n");
}

#[tokio::test]
async fn a_row_returning_pragma_exports_its_rows_as_written() {
    let fx = sqlite_fixture(
        "CREATE TABLE t(a); CREATE TABLE u(a INTEGER, b TEXT); PRAGMA user_version = 7",
        "",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("info.csv");
    let sql = "PRAGMA table_info(u)";
    let summary = export_statement(&mut s, csv(sql, &out), &ExportCancel::new(), &quiet)
        .await
        .unwrap();
    assert_eq!(summary.rows, 2);
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "cid,name,type,notnull,dflt_value,pk\n0,a,INTEGER,0,,0\n1,b,TEXT,0,,0\n"
    );
    let bare = export_statement(
        &mut s,
        csv("PRAGMA user_version;", &out),
        &ExportCancel::new(),
        &quiet,
    )
    .await
    .unwrap();
    assert_eq!(bare.rows, 1);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "user_version\n7\n");
    assert_eq!(pragma(&mut s, "query_only").await, "0");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn an_attach_never_runs() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("attach.csv");
    let other = fx.dir.path().join("other.db");
    let sql = format!("ATTACH '{}' AS other", other.display());
    let r = export_statement(&mut s, csv(&sql, &out), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(r, Err(ExportError::Refused(ExportRefusal::NoColumns))),
        "{r:?}"
    );
    assert!(!other.exists(), "ATTACH created its file");
    let attached = run(
        &mut s,
        "SELECT name FROM pragma_database_list",
        Limits::default(),
    )
    .await;
    let names = &attached[0].as_ref().unwrap().rows;
    assert_eq!(names.len(), 1, "{names:?}");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_failed_statement_gives_the_session_its_writes_back() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("failed.csv");
    let r = export_statement(
        &mut s,
        csv("SELECT * FROM missing", &out),
        &ExportCancel::new(),
        &quiet,
    )
    .await;
    assert!(matches!(r, Err(ExportError::Execute(_))), "{r:?}");
    assert!(!out.exists(), "the file was written");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_postgres_export_cannot_advance_a_sequence() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE SEQUENCE s; CREATE TABLE t(a int)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("seq.csv");
    let r = export_statement(
        &mut s,
        csv("SELECT nextval('s')", &out),
        &ExportCancel::new(),
        &quiet,
    )
    .await;
    assert!(
        matches!(
            r,
            Err(ExportError::Refused(ExportRefusal::Writes)) | Err(ExportError::Execute(_))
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
    let r = export_statement(&mut s, csv("BEGIN", &out), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(
            r,
            Err(ExportError::Execute(
                ExecuteError::TransactionControl { .. }
            ))
        ),
        "{r:?}"
    );
    assert!(!out.exists(), "the file was written");
    // A successful export leaves its wrapper rolled back: the session writes again.
    let summary = export_statement(
        &mut s,
        csv("SELECT 1 AS one", &out),
        &ExportCancel::new(),
        &quiet,
    )
    .await
    .unwrap();
    assert_eq!(summary.rows, 1);
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "one\n1\n");
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_sqlite_export_binds_the_run_s_values_and_refuses_without_them() {
    let fx = sqlite_fixture("CREATE TABLE t(a); INSERT INTO t VALUES (1),(2),(3)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT a FROM t WHERE a >= :lo ORDER BY a";
    let params = values(&[(":lo", "2"), (":hi", "9")]);
    exports_bound(&mut s, fx.dir.path(), sql, params, "a\n2\n3\n").await;
    refuses_unbound(&mut s, fx.dir.path(), sql, ":lo").await;
    writes_again(&mut s).await;
}

#[tokio::test]
async fn a_postgres_export_binds_the_run_s_values_and_refuses_without_them() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1),(2),(3)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT a FROM t WHERE a >= :lo ORDER BY a";
    let params = values(&[(":lo", "2"), (":hi", "9")]);
    exports_bound(&mut s, fx.dir.path(), sql, params, "a\n2\n3\n").await;
    refuses_unbound(&mut s, fx.dir.path(), sql, ":lo").await;
    writes_again(&mut s).await;
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn values_on_an_engine_that_cannot_bind_them_are_refused() {
    let fx = crate::support::duckdb_fixture("CREATE TABLE t(a INTEGER)", "read_only = true\n");
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("duck.csv");
    let job = csv("SELECT a FROM t", &out).with_params(values(&[(":lo", "2")]));
    let r = export_statement(&mut s, job, &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(
            r,
            Err(ExportError::Refused(ExportRefusal::ParamsUnsupported))
        ),
        "{r:?}"
    );
    assert!(!out.exists(), "the file was written");
}

/// A DuckDB file with a table `t` of one row and a second schema to `USE`.
#[cfg(feature = "duckdb")]
fn duck() -> crate::support::DuckFixture {
    let setup = "CREATE SCHEMA other; CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)";
    crate::support::duckdb_fixture(setup, "")
}

/// The settings a re-run could leave changed on the user's session.
#[cfg(feature = "duckdb")]
async fn duck_settings(s: &mut Session) -> String {
    let sql = "SELECT current_setting('threads')::VARCHAR || ' ' || current_schema()";
    let ran = run(s, sql, Limits::default()).await.remove(0).unwrap();
    match &ran.rows[0][0] {
        Cell::Text(t) => t.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{other:?}"),
    }
}

/// Exports each text on a writable session of its own and lists every way one was not refused
/// as `want`, wrote a file or changed the session. `LEAK` in a text is a path nothing may write.
#[cfg(feature = "duckdb")]
async fn duck_unrefused(want: ExportRefusal, texts: &[&str]) -> Vec<String> {
    let mut wrong = Vec::new();
    for text in texts {
        let fx = duck();
        let mut s = fx.session(SessionOptions::default()).await;
        let before = duck_settings(&mut s).await;
        let (out, leak) = (fx.dir.path().join("o.csv"), fx.dir.path().join("leak.csv"));
        let sql = text.replace("LEAK", leak.to_str().unwrap());
        let r = export_statement(&mut s, csv(&sql, &out), &ExportCancel::new(), &quiet).await;
        if !matches!(&r, Err(ExportError::Refused(why)) if *why == want) {
            wrong.push(format!("{text:?}: {r:?}"));
        }
        let after = duck_settings(&mut s).await;
        if before != after {
            wrong.push(format!("{text:?}: session went from {before} to {after}"));
        }
        if leak.exists() {
            wrong.push(format!("{text:?}: the statement wrote its file"));
        }
        if out.exists() || !temps(fx.dir.path()).is_empty() {
            wrong.push(format!("{text:?}: the export wrote a file"));
        }
    }
    wrong
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_statement_that_changes_the_session_is_never_re_run() {
    let texts = [
        "PRAGMA threads=2",
        "USE other",
        "; PRAGMA threads=2",
        "; USE other",
        "; SET threads=2",
        "/* /* */ */ PRAGMA threads=2",
        "\u{a0}PRAGMA threads=2",
        "\u{2003}PRAGMA threads=2",
        "\u{feff}PRAGMA threads=2",
        "\u{b}PRAGMA threads=2",
        "\u{a0}USE other",
        "\u{2003}USE other",
        "\u{feff}USE other",
        "\u{b}USE other",
        "EXPLAIN ANALYZE SET threads=2",
        "EXPLAIN ANALYZE PRAGMA threads=2",
        "EXPLAIN (ANALYZE) SET threads=2",
        "EXPLAIN (FORMAT json, ANALYZE) SET threads=2",
        "EXPLAIN (\"analyze\") SET threads=2",
    ];
    let wrong = duck_unrefused(ExportRefusal::NoColumns, &texts).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// The Postgres lexer reads none of these as several statements, and DuckDB's crate runs all
/// but the last while preparing, so the split must be DuckDB's own.
#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_text_of_several_statements_never_runs_its_first_ones() {
    let texts = [
        "SELECT 1a; PRAGMA threads=2; SELECT 1",
        "SELECT 1 AS `'`; PRAGMA threads=2; SELECT 2 AS `'`",
        // The script drops the blank first piece, and with it the quote that kept the Unicode
        // spaces: only the text left over holds three statements.
        "/* ' */; SELECT 1 AS `'`, 2 AS a\u{a0}$$; PRAGMA threads=2; SELECT 2 AS b\u{a0}$$, 3 AS `'`",
        "/* ' */; SELECT 1 AS `'`, 2 AS a\u{a0}$$; COPY t TO 'LEAK'; SELECT 2 AS b\u{a0}$$, 3 AS `'`",
    ];
    let wrong = duck_unrefused(ExportRefusal::NotOneStatement, &texts).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_copy_the_parser_cannot_read_writes_no_file() {
    let texts = [
        "COPY (SELECT 1a) TO 'LEAK'",
        "\u{feff}COPY t TO 'LEAK'",
        "EXPLAIN ANALYZE COPY t TO 'LEAK'",
        "WITH c AS (COPY (SELECT 1a) TO 'LEAK') SELECT * FROM c",
        "WITH c AS NOT MATERIALIZED (COPY (SELECT 1a) TO 'LEAK') SELECT * FROM c",
        "WITH b AS (SELECT 1), c AS MATERIALIZED (COPY (SELECT 1a) TO 'LEAK') SELECT * FROM c",
        "EXPLAIN ANALYZE WITH c AS (COPY t TO 'LEAK') SELECT * FROM c",
        "SELECT * FROM (WITH c AS (COPY (SELECT 1a) TO 'LEAK') SELECT * FROM c)",
    ];
    let wrong = duck_unrefused(ExportRefusal::NoColumns, &texts).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Only explained, but the PIVOT runs its CTEs all the same, so the COPY counts as a write.
    let run_by_a_pivot = [
        "EXPLAIN WITH c AS (COPY t TO 'LEAK') PIVOT t ON a USING count(*)",
        "EXPLAIN WITH c AS (COPY t TO 'LEAK') PIVOT_WIDER t ON a USING count(*)",
        "EXPLAIN WITH c AS (COPY t TO 'LEAK') FROM t PIVOT (count(*) FOR a IN (1))",
    ];
    let wrong = duck_unrefused(ExportRefusal::Writes, &run_by_a_pivot).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_write_and_a_begin_keep_their_own_refusals() {
    let wrong = duck_unrefused(ExportRefusal::Writes, &["INSERT INTO t VALUES (2)"]).await;
    assert!(wrong.is_empty(), "{wrong:#?}");
    let fx = duck();
    let mut s = fx.session(SessionOptions::default()).await;
    let out = fx.dir.path().join("o.csv");
    let r = export_statement(&mut s, csv("BEGIN", &out), &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(
            r,
            Err(ExportError::Execute(
                ExecuteError::TransactionControl { .. }
            ))
        ),
        "{r:?}"
    );
    assert!(!out.exists(), "the file was written");
}

#[cfg(feature = "duckdb")]
#[tokio::test]
async fn a_duckdb_query_still_exports_however_it_is_written() {
    let texts = [
        "; SELECT 1",
        "SELECT 1a",
        "SELECT ';'",
        "DESC t",
        "((FROM t))",
        "PIVOT t ON a USING count(*)",
        "PIVOT_WIDER t ON a USING count(*)",
        "UNPIVOT t ON a INTO NAME k VALUE v",
        "PIVOT_LONGER t ON a INTO NAME k VALUE v",
        "SELECT \u{a0}1",
        "SELECT 1; -- end",
        "EXPLAIN (SELECT 1)",
        "EXPLAIN ANALYZE (SELECT 1)",
        "EXPLAIN (FORMAT json) SELECT 1",
        "EXPLAIN ANALYZE WITH c AS (SELECT 1) SELECT * FROM c",
        "EXPLAIN SET threads=2",
        "SELECT copy, (copy + 1) AS x FROM (SELECT 1 AS copy)",
        "WITH c AS (SELECT a AS copy FROM t) SELECT copy FROM c",
        "EXPLAIN WITH c AS (COPY t TO 'LEAK') SELECT * FROM c",
        "EXPLAIN PIVOT t ON a USING count(*)",
    ];
    let fx = duck();
    let mut s = fx.session(SessionOptions::default()).await;
    let before = duck_settings(&mut s).await;
    let leak = fx.dir.path().join("leak.csv");
    let mut wrong = Vec::new();
    for (i, text) in texts.iter().enumerate() {
        let out = fx.dir.path().join(format!("{i}.csv"));
        let sql = text.replace("LEAK", leak.to_str().unwrap());
        let r = export_statement(&mut s, csv(&sql, &out), &ExportCancel::new(), &quiet).await;
        if !matches!(&r, Ok(done) if done.rows == 1) || !out.exists() {
            wrong.push(format!("{text:?}: {r:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(duck_settings(&mut s).await, before);
    assert!(!leak.exists(), "an explained COPY wrote its file");
}

/// Fails at its first row, so an export refused for its file proves it never ran.
const FAILS: &str = "SELECT abs(-9223372036854775807 - 1) AS a";

#[tokio::test]
async fn a_file_that_may_not_be_replaced_is_refused_before_the_statement_runs() {
    let fx = sqlite_fixture("CREATE TABLE t(a)", "");
    let mut s = fx.session(SessionOptions::default()).await;
    let database = fx.dir.path().join("other.db");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("CREATE TABLE t(a)")
        .unwrap();
    let before = std::fs::read(&database).unwrap();
    let r = export_statement(&mut s, csv(FAILS, &database), &ExportCancel::new(), &quiet).await;
    assert_eq!(
        r.unwrap_err().to_string(),
        "other.db is a database file; choose another name"
    );
    // A cut result lands under another name, which is checked before it is replaced.
    let job = csv(MANY, &fx.dir.path().join("whole.csv"))
        .with_caps(10, u64::MAX)
        .cut_to(&database);
    let r = export_statement(&mut s, job, &ExportCancel::new(), &quiet).await;
    assert!(
        matches!(
            &r,
            Err(ExportError::Destination(LandError::Database { .. }))
        ),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
    let r = export_statement(
        &mut s,
        csv(FAILS, &fx.dir.path().join("new.csv/")),
        &ExportCancel::new(),
        &quiet,
    )
    .await;
    assert!(
        matches!(
            &r,
            Err(ExportError::Destination(LandError::FolderName { .. }))
        ),
        "{r:?}"
    );
    assert!(temps(fx.dir.path()).is_empty(), "a temp file was left");
    writes_again(&mut s).await;
}

/// Two exports to `out` that both have their temp file before either one ends; how each ended.
fn both(out: &Path, no_clobber: bool) -> [Result<(), ExportError>; 2] {
    let barrier = std::sync::Barrier::new(2);
    let run_one = |sql: &'static str| {
        let fx = sqlite_fixture("CREATE TABLE t(a)", "");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // The first batch arrives after the temp file is made and before the file is complete.
        let met = std::sync::Once::new();
        let meet = |_: ExportProgress| {
            met.call_once(|| {
                barrier.wait();
            });
        };
        rt.block_on(async {
            let mut s = fx.session(SessionOptions::default()).await;
            let mut job = csv(sql, out);
            if no_clobber {
                job = job.no_clobber();
            }
            export_statement(&mut s, job, &ExportCancel::new(), &meet)
                .await
                .map(drop)
        })
    };
    std::thread::scope(|s| {
        ["SELECT 'a' AS x", "SELECT 'b' AS x"]
            .map(|sql| s.spawn(move || run_one(sql)))
            .map(|t| t.join().unwrap())
    })
}

#[test]
fn two_exports_to_one_path_at_once_leave_one_whole_file() {
    for _ in 0..20 {
        let dir = tempfile::tempdir().unwrap();
        let (over, new) = (dir.path().join("over.csv"), dir.path().join("new.csv"));
        std::fs::write(&over, "old").unwrap();
        // Windows may deny the rename while the other export has the file open.
        let denied = |e: &ExportError| {
            cfg!(windows)
                && matches!(e, ExportError::Destination(LandError::Io { source, .. })
                    if source.kind() == std::io::ErrorKind::PermissionDenied)
        };
        let ended = both(&over, false);
        assert!(ended.iter().any(Result::is_ok), "{ended:?}");
        for lost in ended.iter().filter_map(|r| r.as_ref().err()) {
            assert!(denied(lost), "{lost:?}");
        }
        let ended = both(&new, true);
        assert_eq!(ended.iter().filter(|r| r.is_ok()).count(), 1, "{ended:?}");
        let lost = ended.into_iter().find_map(Result::err).unwrap();
        assert!(
            matches!(&lost, ExportError::Destination(LandError::Exists { .. })) || denied(&lost),
            "{lost:?}"
        );
        for file in [over, new] {
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(["x\na\n", "x\nb\n"].contains(&text.as_str()), "{text:?}");
        }
        assert!(temps(dir.path()).is_empty(), "a temp file was left");
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[tokio::test]
    async fn an_export_through_a_link_writes_the_file_behind_it() {
        let fx = sqlite_fixture("CREATE TABLE t(a)", "");
        let mut s = fx.session(SessionOptions::default()).await;
        let at = |n: &str| fx.dir.path().join(n);
        std::fs::create_dir(at("real")).unwrap();
        std::fs::write(at("real/out.csv"), "old").unwrap();
        symlink("real/out.csv", at("link.csv")).unwrap();
        let job = csv("SELECT 1 AS a", &at("link.csv"));
        export_statement(&mut s, job, &ExportCancel::new(), &quiet)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_link(at("link.csv")).unwrap(),
            Path::new("real/out.csv")
        );
        assert_eq!(std::fs::read(at("real/out.csv")).unwrap(), b"a\n1\n");
    }

    #[tokio::test]
    async fn an_export_keeps_the_old_file_s_mode_and_a_new_one_follows_the_umask() {
        let fx = sqlite_fixture("CREATE TABLE t(a)", "");
        let mut s = fx.session(SessionOptions::default()).await;
        let plain = fx.dir.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let out = fx.dir.path().join("out.csv");
        for old in [None, Some(0o640), Some(0o600)] {
            if let Some(old) = old {
                chmod(&out, old);
            }
            let job = csv("SELECT 1 AS a", &out);
            export_statement(&mut s, job, &ExportCancel::new(), &quiet)
                .await
                .unwrap();
            assert_eq!(mode(&out), old.unwrap_or(mode(&plain)), "{old:?}");
        }
    }

    #[tokio::test]
    async fn a_folder_that_takes_no_file_is_named_before_the_statement_runs() {
        let fx = sqlite_fixture("CREATE TABLE t(a)", "");
        let mut s = fx.session(SessionOptions::default()).await;
        let shut = fx.dir.path().join("shut");
        let out = shut.join("out.csv");
        std::fs::create_dir(&shut).unwrap();
        std::fs::write(&out, "old").unwrap();
        chmod(&shut, 0o555);
        let probe = std::fs::write(shut.join("probe"), "");
        let r = export_statement(&mut s, csv(FAILS, &out), &ExportCancel::new(), &quiet).await;
        chmod(&shut, 0o755);
        assert!(probe.is_err(), "run this as a user, not root");
        assert_eq!(
            r.unwrap_err().to_string(),
            format!(
                "no file can be created in {}, so choose another folder: permission denied",
                shut.display()
            )
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&shut).unwrap().count(), 1);
    }
}
