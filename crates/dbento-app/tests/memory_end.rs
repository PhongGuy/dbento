//! While the ledger is full, a result that would read on by itself ends there for memory.
use crate::support::{MANY, fixture, here, run_cmd, spec, until_event};
use dbento_app::results::ResultLedger;
use dbento_app::runner::{
    AppLimits, Command, Event, ParkEnd, RunnerTuning, StatementEnd, spawn_gated,
};
use dbento_core::TruncatedBy;
use std::time::Duration;

fn tuned(idle_ms: u64, events_capacity: usize) -> RunnerTuning {
    RunnerTuning {
        first_rows: 200,
        idle_complete: Duration::from_millis(idle_ms),
        events_capacity,
        park_at_cap: Duration::from_secs(30),
    }
}
/// A ledger that counts as full though it holds nothing.
fn full() -> ResultLedger {
    let ledger = ResultLedger::new();
    ledger.set_cap(Some(0));
    ledger
}
fn run_life(sql: &str, max_rows: Option<u64>, life: Duration) -> Command {
    Command::Run {
        run_id: 1,
        sql: sql.into(),
        limits: AppLimits {
            max_rows,
            stream_life: Some(life),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: false,
    }
}
fn paused(e: &Event) -> bool {
    matches!(e, Event::Paused { run_id: 1, .. })
}
fn capped(e: &Event) -> bool {
    matches!(e, Event::ParkedAtCap { run_id: 1, .. })
}
fn run_done(e: &Event) -> bool {
    matches!(e, Event::RunDone { run_id: 1 })
}

fn completed(seen: &[Event], rows: u64) -> bool {
    seen.iter().any(|e| {
        matches!(e, Event::StatementDone { end: StatementEnd::Complete(o), .. } if o.rows == rows)
    })
}
/// Asserts `seen` holds one memory end at `rows`, its three events in order, and that no
/// statement is reported after it.
#[track_caller]
fn ended_for_memory(seen: &[Event], rows: u64) {
    let at = (seen.iter().position(capped)).unwrap_or_else(|| panic!("no memory end: {seen:?}"));
    assert!(
        matches!(&seen[at], Event::ParkedAtCap { outcome: o, .. }
            if o.rows == rows && o.truncated && o.truncated_by == Some(TruncatedBy::Bytes)),
        "{seen:?}"
    );
    assert!(
        matches!(
            seen[at + 1],
            Event::ParkExpired {
                run_id: 1,
                by: ParkEnd::Memory
            }
        ),
        "{seen:?}"
    );
    assert!(
        matches!(&seen[at + 2], Event::StatementDone { stmt: 0, end: StatementEnd::Truncated(o), .. }
            if o.rows == rows && o.truncated_by == Some(TruncatedBy::Bytes)),
        "{seen:?}"
    );
    assert!(
        !seen[at + 3..].iter().any(|e| matches!(
            e,
            Event::Batch { .. } | Event::Executing { .. } | Event::StatementDone { .. }
        )),
        "the run ended with it: {seen:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_at_a_full_ledger_ends_the_result_with_no_batch_sent() {
    let fx = fixture("", "");
    for limit in [Some(10_000), None] {
        let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(200, 64), full());
        let ev = r.events();
        r.send(run_cmd(1, MANY, limit));
        let (_, rows) = until_event(&ev, paused).await;
        assert_eq!(rows, 2048, "the first rows are sent whatever is held");
        let (seen, rows) = until_event(&ev, run_done).await;
        assert_eq!(rows, 0, "limit {limit:?}: the batch read ahead is dropped");
        ended_for_memory(&seen, 2048);
        // A writable session drains what is unread and takes the next run.
        r.send(run_cmd(2, "SELECT 1", limit));
        let (seen, rows) = until_event(&ev, |e| matches!(e, Event::RunDone { run_id: 2 })).await;
        assert_eq!(rows, 1);
        assert!(completed(&seen, 1), "{seen:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spent_lifetime_at_a_full_ledger_reports_memory() {
    let fx = fixture("", "");
    let r = spawn_gated(&here(), spec(&fx, "lite"), tuned(60_000, 64), full());
    let ev = r.events();
    r.send(run_life(MANY, Some(10_000), Duration::from_millis(200)));
    until_event(&ev, paused).await;
    let (seen, _) = until_event(&ev, run_done).await;
    ended_for_memory(&seen, 2048);
}
