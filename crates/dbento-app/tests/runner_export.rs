//! Whole-result export on the tab's runner: progress, Cancel, a Run that cancels it, the
//! session generation it checks, and the parked result it cuts without closing the session.
use crate::support::{MANY, fixture, here, next_event, pg_spec, run_cmd, spec, until_event};
use std::path::Path;
use std::time::Duration;

use dbento_app::runner::{Command, Event, ExportFailed, Runner, StatementEnd, spawn_on};
use dbento_core::Writes;
use dbento_core::export::{ExportError, ExportFormat, ExportOptions};

/// 3,000,000 rows: an export of it is still streaming when a test cancels it.
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r";

fn export(export_id: u64, session_gen: u64, sql: &str, path: &Path) -> Command {
    let options = ExportOptions::default()
        .with_headers(true)
        .with_trailing_newline(true);
    Command::Export {
        export_id,
        session_gen,
        sql: sql.into(),
        format: ExportFormat::Csv,
        path: path.to_path_buf(),
        options,
        expect_columns: Vec::new(),
    }
}

/// Opens the session and returns the generation `Connected` reports.
async fn connect(r: &Runner) -> u64 {
    r.send(Command::Connect);
    let Event::Connected { session_gen, .. } = next_event(&r.events()).await else {
        panic!("the runner did not connect first");
    };
    session_gen
}

fn done_with(
    seen: &[Event],
    export_id: u64,
) -> Option<&Result<dbento_core::export::ExportSummary, ExportFailed>> {
    seen.iter().find_map(|e| {
        if let Event::ExportDone {
            export_id: id,
            result,
        } = e
        {
            (*id == export_id).then_some(result)
        } else {
            None
        }
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_streams_every_row_with_progress() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let out = fx.dir.path().join("all.csv");
    r.send(export(7, session_gen, MANY, &out));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 7, .. })).await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::ExportProgress { export_id: 7, rows } if *rows > 0)),
        "{seen:?}"
    );
    assert_eq!(
        done_with(&seen, 7)
            .and_then(|r| r.as_ref().ok())
            .map(|s| s.rows),
        Some(5000),
        "{seen:?}"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 5001);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_never_connects_and_refuses_another_session_s_result() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let out = fx.dir.path().join("x.csv");
    r.send(export(1, 1, "SELECT 1", &out));
    let first = next_event(&ev).await;
    assert!(
        matches!(
            first,
            Event::ExportDone {
                export_id: 1,
                result: Err(ExportFailed::SessionReopened)
            }
        ),
        "{first:?}"
    );
    let session_gen = connect(&r).await;
    r.send(export(2, session_gen + 1, "SELECT 1", &out));
    let second = next_event(&ev).await;
    assert!(
        matches!(
            second,
            Event::ExportDone {
                export_id: 2,
                result: Err(ExportFailed::SessionReopened)
            }
        ),
        "{second:?}"
    );
    assert!(!out.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_runner_never_repeats_a_session_generation() {
    let fx = fixture("", "");
    let first = spawn_on(&here(), spec(&fx, "lite"));
    let a = connect(&first).await;
    // A reconnect retires the runner and starts another on the same tab.
    let second = spawn_on(&here(), spec(&fx, "lite"));
    let b = connect(&second).await;
    assert_ne!(a, b);
    let out = fx.dir.path().join("stale.csv");
    second.send(export(1, a, "SELECT 1", &out));
    let e = next_event(&second.events()).await;
    assert!(
        matches!(
            e,
            Event::ExportDone {
                export_id: 1,
                result: Err(ExportFailed::SessionReopened)
            }
        ),
        "{e:?}"
    );
    assert!(!out.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_export_ends_it_and_keeps_the_session() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let out = fx.dir.path().join("huge.csv");
    r.send(export(3, session_gen, HUGE, &out));
    until_event(&ev, |e| {
        matches!(e, Event::ExportProgress { export_id: 3, .. })
    })
    .await;
    r.send(Command::CancelExport { export_id: 3 });
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 3, .. })).await;
    assert!(
        matches!(
            done_with(&seen, 3),
            Some(Err(ExportFailed::Export(ExportError::Cancelled { .. })))
        ),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(|e| matches!(e, Event::Disconnected { .. })),
        "{seen:?}"
    );
    assert!(!out.exists());
    r.send(run_cmd(4, "SELECT 1", None));
    let (after, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 4 })).await;
    assert!(
        after.iter().any(|e| matches!(
            e,
            Event::StatementDone {
                run_id: 4,
                end: StatementEnd::Complete(_),
                ..
            }
        )),
        "{after:?}"
    );
    assert!(
        !after.iter().any(|e| matches!(e, Event::Connected { .. })),
        "the same session ran it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_cancels_the_export_then_runs() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let out = fx.dir.path().join("huge.csv");
    r.send(export(5, session_gen, HUGE, &out));
    until_event(&ev, |e| {
        matches!(e, Event::ExportProgress { export_id: 5, .. })
    })
    .await;
    r.send(run_cmd(6, "SELECT 1", None));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 6 })).await;
    let done = seen
        .iter()
        .position(|e| matches!(e, Event::ExportDone { export_id: 5, .. }))
        .expect("ExportDone");
    let ran = seen
        .iter()
        .position(|e| matches!(e, Event::Executing { run_id: 6, .. }))
        .expect("the run");
    assert!(done < ran, "{seen:?}");
    assert!(
        matches!(
            done_with(&seen, 5),
            Some(Err(ExportFailed::Export(ExportError::Cancelled { .. })))
        ),
        "{seen:?}"
    );
    assert!(!out.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn statements_report_whether_they_write() {
    let fx = fixture("CREATE TABLE t(a)", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(
        1,
        "SELECT 1; INSERT INTO t VALUES (1) RETURNING a",
        None,
    ));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 1 })).await;
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::StatementStarted {
                stmt: 0,
                writes: Writes::No,
                ..
            }
        )),
        "{seen:?}"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::StatementStarted {
                stmt: 1,
                writes: Writes::Yes,
                ..
            }
        )),
        "{seen:?}"
    );
}

/// Parks `sql` at a 100-row cap, then exports `export_sql`: the parked result ends truncated
/// with its rows, and the read-only session stays open for the export.
async fn cut_keeps_the_session(r: Runner, sql: &str, export_sql: &str, dir: &Path, rows: u64) {
    let ev = r.events();
    r.send(run_cmd(1, sql, Some(100)));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ParkedAtCap { run_id: 1, .. })).await;
    let session_gen = seen
        .iter()
        .find_map(|e| {
            if let Event::Connected { session_gen, .. } = e {
                Some(*session_gen)
            } else {
                None
            }
        })
        .expect("Connected");
    let out = dir.join("cut.csv");
    r.send(export(1, session_gen, export_sql, &out));
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(15),
        until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 1, .. })),
    )
    .await
    .expect("the cut settled within the drain cap");
    assert!(
        rest.iter().any(|e| matches!(
            e,
            Event::StatementDone {
                run_id: 1,
                end: StatementEnd::Truncated(_),
                ..
            }
        )),
        "{rest:?}"
    );
    assert!(
        !rest
            .iter()
            .any(|e| matches!(e, Event::Disconnected { .. } | Event::Connected { .. })),
        "{rest:?}"
    );
    assert_eq!(
        done_with(&rest, 1)
            .and_then(|r| r.as_ref().ok())
            .map(|s| s.rows),
        Some(rows),
        "{rest:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_cuts_a_parked_read_only_sqlite_result_without_closing_the_session() {
    let fx = fixture("", "read_only = true");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    cut_keeps_the_session(r, MANY, MANY, fx.dir.path(), 5000).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_cuts_a_parked_read_only_postgres_result_without_closing_the_session() {
    let (_db, dir, spec) = pg_spec("read_only = true").await;
    let r = spawn_on(&here(), spec);
    let big = "SELECT g, repeat('x', 100) FROM generate_series(1, 5000000) g";
    cut_keeps_the_session(r, big, "SELECT 1", dir.path(), 1).await;
}
