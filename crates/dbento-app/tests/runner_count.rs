//! Result count on the tab's runner: progress, Cancel, a Run, an export or a Close that
//! cancels it, the session generation it checks, and the parked result it cuts.
use crate::support::{MANY, fixture, here, next_event, pg_spec, run_cmd, spec, until_event};
use std::path::Path;
use std::time::Duration;

use dbento_app::runner::{Command, CountFailed, Event, Runner, StatementEnd, spawn_on};
use dbento_core::ParamValues;
use dbento_core::export::{CountError, CountJob, CountSummary, ExportFormat, ExportOptions};

/// 3,000,000 rows: a count of it is still streaming when a test cancels it.
const HUGE: &str = "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < 3000000) SELECT x FROM r";

fn count(count_id: u64, session_gen: u64, sql: &str) -> Command {
    Command::Count {
        count_id,
        session_gen,
        job: CountJob::new(sql),
    }
}

fn export(export_id: u64, session_gen: u64, sql: &str, path: &Path) -> Command {
    Command::Export {
        export_id,
        session_gen,
        sql: sql.into(),
        format: Box::new(ExportFormat::Csv),
        path: path.to_path_buf(),
        options: ExportOptions::default(),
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

fn done_with(seen: &[Event], count_id: u64) -> Option<&Result<CountSummary, CountFailed>> {
    seen.iter().find_map(|e| {
        if let Event::CountDone {
            count_id: id,
            result,
        } = e
        {
            (*id == count_id).then_some(result)
        } else {
            None
        }
    })
}

fn cancelled(r: Option<&Result<CountSummary, CountFailed>>) -> bool {
    matches!(r, Some(Err(CountFailed::Count(CountError::Cancelled { rows }))) if *rows > 0)
}

async fn progressed(r: &Runner, count_id: u64) {
    until_event(
        &r.events(),
        |e| matches!(e, Event::CountProgress { count_id: id, .. } if *id == count_id),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_streams_every_row_with_progress() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let session_gen = connect(&r).await;
    r.send(count(7, session_gen, MANY));
    let (seen, _) = until_event(&r.events(), |e| {
        matches!(e, Event::CountDone { count_id: 7, .. })
    })
    .await;
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::CountProgress { count_id: 7, rows } if *rows > 0)),
        "{seen:?}"
    );
    assert_eq!(
        done_with(&seen, 7)
            .and_then(|r| r.as_ref().ok())
            .map(|s| s.rows),
        Some(5000),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_never_connects_and_refuses_another_session_s_result() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    r.send(count(1, 1, "SELECT 1"));
    let first = next_event(&r.events()).await;
    assert!(
        matches!(
            first,
            Event::CountDone {
                count_id: 1,
                result: Err(CountFailed::SessionReopened)
            }
        ),
        "{first:?}"
    );
    let session_gen = connect(&r).await;
    r.send(count(2, session_gen + 1, "SELECT 1"));
    let second = next_event(&r.events()).await;
    assert!(
        matches!(
            second,
            Event::CountDone {
                count_id: 2,
                result: Err(CountFailed::SessionReopened)
            }
        ),
        "{second:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cancel_count_ends_it_and_keeps_the_session() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    r.send(count(3, session_gen, HUGE));
    progressed(&r, 3).await;
    r.send(Command::CancelCount { count_id: 3 });
    let (seen, _) = until_event(&ev, |e| matches!(e, Event::CountDone { count_id: 3, .. })).await;
    assert!(cancelled(done_with(&seen, 3)), "{seen:?}");
    assert!(
        !seen.iter().any(|e| matches!(e, Event::Disconnected { .. })),
        "{seen:?}"
    );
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
async fn a_run_cancels_the_count_then_runs() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let session_gen = connect(&r).await;
    r.send(count(5, session_gen, HUGE));
    progressed(&r, 5).await;
    r.send(run_cmd(6, "SELECT 1", None));
    let (seen, _) = until_event(&r.events(), |e| matches!(e, Event::RunDone { run_id: 6 })).await;
    let done = seen
        .iter()
        .position(|e| matches!(e, Event::CountDone { count_id: 5, .. }))
        .expect("CountDone");
    let ran = seen
        .iter()
        .position(|e| matches!(e, Event::Executing { run_id: 6, .. }))
        .expect("the run");
    assert!(done < ran, "{seen:?}");
    assert!(cancelled(done_with(&seen, 5)), "{seen:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_cancels_the_count_then_exports() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let session_gen = connect(&r).await;
    r.send(count(1, session_gen, HUGE));
    progressed(&r, 1).await;
    let out = fx.dir.path().join("all.csv");
    r.send(export(2, session_gen, MANY, &out));
    let (seen, _) = until_event(&r.events(), |e| {
        matches!(e, Event::ExportDone { export_id: 2, .. })
    })
    .await;
    assert!(cancelled(done_with(&seen, 1)), "{seen:?}");
    assert!(
        seen.iter().any(
            |e| matches!(e, Event::ExportDone { export_id: 2, result: Ok(s) } if s.rows == 5000)
        ),
        "{seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_close_cancels_the_count_answers_it_and_ends_the_runner() {
    let fx = fixture("", "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    let session_gen = connect(&r).await;
    r.send(count(1, session_gen, HUGE));
    progressed(&r, 1).await;
    r.send(Command::Close);
    let mut seen = Vec::new();
    while let Ok(Ok(e)) = tokio::time::timeout(Duration::from_secs(20), ev.recv()).await {
        seen.push(e);
    }
    assert!(ev.is_closed(), "the runner ended within 20 s: {seen:?}");
    assert!(cancelled(done_with(&seen, 1)), "{seen:?}");
}

/// Parks `sql` at a 100-row cap, then counts `count_sql`: the parked result ends truncated
/// with its rows, and the session stays open for the count.
async fn count_cuts_the_park(r: Runner, sql: &str, count_sql: &str, rows: u64) {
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
    r.send(count(1, session_gen, count_sql));
    let (rest, _) = tokio::time::timeout(
        Duration::from_secs(15),
        until_event(&ev, |e| matches!(e, Event::CountDone { count_id: 1, .. })),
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
async fn a_count_cuts_a_parked_read_only_sqlite_result_without_closing_the_session() {
    let fx = fixture("", "read_only = true");
    count_cuts_the_park(spawn_on(&here(), spec(&fx, "lite")), MANY, MANY, 5000).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_count_cuts_a_parked_read_only_postgres_result_without_closing_the_session() {
    let (_db, _dir, spec) = pg_spec("read_only = true").await;
    let big = "SELECT g, repeat('x', 100) FROM generate_series(1, 5000000) g";
    count_cuts_the_park(spawn_on(&here(), spec), big, "SELECT 1", 1).await;
}
