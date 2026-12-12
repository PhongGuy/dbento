//! Whole-result export on the tab's runner: progress, Cancel, a Run that cancels it, the
//! session generation it checks, and the parked result it cuts without closing the session.
use crate::support::{MANY, fixture, here, next_event, pg_spec, run_cmd, spec, until_event};
use std::path::Path;
use std::time::Duration;

use dbento_app::runner::{Command, Event, ExportFailed, Runner, StatementEnd, spawn_on};
use dbento_core::export::{ExportError, ExportFormat, ExportOptions};
use dbento_core::{ExecuteError, ParamName, ParamValue, ParamValues, Writes};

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
        format: Box::new(ExportFormat::Csv),
        path: path.to_path_buf(),
        options,
        expect_columns: Vec::new(),
        params: ParamValues::default(),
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

/// The names in `dir`, so a test can tell no temp file was left behind.
fn names(dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    names
}

/// Every event until the runner ends and its event channel closes.
async fn until_closed(ev: &async_channel::Receiver<Event>) -> Vec<Event> {
    let mut seen = Vec::new();
    while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_secs(20), ev.recv()).await {
        seen.push(e);
    }
    assert!(ev.is_closed(), "the runner ended within 20 s: {seen:?}");
    seen
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_cancels_the_export_answers_it_and_ends_the_runner() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let before = names(fx.dir.path());
    let out = fx.dir.path().join("huge.csv");
    r.send(export(1, session_gen, HUGE, &out));
    until_event(&ev, |e| {
        matches!(e, Event::ExportProgress { export_id: 1, .. })
    })
    .await;
    r.send(Command::Close);
    let seen = until_closed(&ev).await;
    assert!(
        matches!(
            done_with(&seen, 1),
            Some(Err(ExportFailed::Export(ExportError::Cancelled { .. })))
        ),
        "{seen:?}"
    );
    assert_eq!(
        names(fx.dir.path()),
        before,
        "no file and no temp file is left"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_export_cancels_the_first_then_runs() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let before = names(fx.dir.path());
    let (huge, all) = (
        fx.dir.path().join("huge.csv"),
        fx.dir.path().join("all.csv"),
    );
    r.send(export(1, session_gen, HUGE, &huge));
    until_event(&ev, |e| {
        matches!(e, Event::ExportProgress { export_id: 1, .. })
    })
    .await;
    r.send(export(2, session_gen, MANY, &all));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 2, .. })).await;
    let first = seen
        .iter()
        .position(|e| matches!(e, Event::ExportDone { export_id: 1, .. }))
        .expect("ExportDone 1");
    assert!(first < seen.len() - 1, "{seen:?}");
    assert!(
        matches!(
            done_with(&seen, 1),
            Some(Err(ExportFailed::Export(ExportError::Cancelled { .. })))
        ),
        "{seen:?}"
    );
    assert_eq!(
        done_with(&seen, 2)
            .and_then(|r| r.as_ref().ok())
            .map(|s| s.rows),
        Some(5000),
        "{seen:?}"
    );
    let mut want = before;
    want.push("all.csv".into());
    want.sort();
    assert_eq!(
        names(fx.dir.path()),
        want,
        "only the second export's file appears"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hang_up_cancels_the_export_answers_it_and_ends_the_runner() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let before = names(fx.dir.path());
    let out = fx.dir.path().join("huge.csv");
    r.send(export(1, session_gen, HUGE, &out));
    until_event(&ev, |e| {
        matches!(e, Event::ExportProgress { export_id: 1, .. })
    })
    .await;
    // Dropping the view's end closes the runner's inbox.
    drop(r);
    let seen = until_closed(&ev).await;
    assert!(
        matches!(
            done_with(&seen, 1),
            Some(Err(ExportFailed::Export(ExportError::Cancelled { .. })))
        ),
        "{seen:?}"
    );
    assert_eq!(
        names(fx.dir.path()),
        before,
        "no file and no temp file is left"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_binds_the_values_it_carries_and_fails_unbound_without_them() {
    let fx = fixture("CREATE TABLE t(a); INSERT INTO t VALUES (1),(2),(3)", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    let sql = "SELECT a FROM t WHERE a >= :lo ORDER BY a";
    let out = fx.dir.path().join("bound.csv");
    let mut values = ParamValues::default();
    values.set(ParamName::Named(":lo".into()), ParamValue::Text("2".into()));
    let mut bound = export(1, session_gen, sql, &out);
    if let Command::Export { params, .. } = &mut bound {
        *params = values;
    }
    r.send(bound);
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 1, .. })).await;
    assert!(
        matches!(done_with(&seen, 1), Some(Ok(s)) if s.rows == 2),
        "{seen:?}"
    );
    assert_eq!(std::fs::read_to_string(&out).unwrap(), "a\n2\n3\n");
    let missing = fx.dir.path().join("unbound.csv");
    r.send(export(2, session_gen, sql, &missing));
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::ExportDone { export_id: 2, .. })).await;
    assert!(
        matches!(
            done_with(&seen, 2),
            Some(Err(ExportFailed::Export(ExportError::Execute(
                ExecuteError::UnboundParameters { .. }
            ))))
        ),
        "{seen:?}"
    );
    assert!(!missing.exists(), "the file was written");
}
