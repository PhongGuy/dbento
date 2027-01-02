//! What the runner tells when a paused DuckDB result is given up: a write inside a WITH is read
//! to its end and kept, and a read whose cut undid the open transaction says so.
#![cfg(feature = "duckdb")]
use crate::support::{duck_spec, here, run_cmd, until_event};
use async_channel::Receiver;
use dbento_app::runner::{AppLimits, Command, Event, Runner, StatementEnd, spawn_on};
use dbento_core::{CellRef, Limits, SessionOptions, TxnState, Workspace, connect};
use std::sync::Arc;

const SETUP: &str = "CREATE TABLE t(a BIGINT); INSERT INTO t FROM range(200000); \
     CREATE TABLE early(a INTEGER); CREATE SEQUENCE s; \
     CREATE VIEW hidden AS SELECT nextval('s') AS n FROM range(200000);";
const EARLY: &str = "INSERT INTO early VALUES (1)";
/// Its WHERE keeps the runner from asking first.
const DELETE: &str = "WITH d AS (DELETE FROM t WHERE a >= 0 RETURNING a) SELECT a FROM d";
const HIDDEN: &str = "SELECT n FROM hidden";

/// How the user gives a paused result up.
#[derive(Debug, Clone, Copy)]
enum GiveUp {
    NewRun,
    Stop,
}

/// Gives run 1 up and returns what the runner told until it was ready again.
async fn give_up(r: &Runner, ev: &Receiver<Event>, how: GiveUp) -> Vec<Event> {
    match how {
        GiveUp::NewRun => {
            r.send(run_cmd(2, "SELECT 1", None));
            done(ev, 2).await
        }
        GiveUp::Stop => {
            r.send(Command::Stop { run_id: 1 });
            done(ev, 1).await
        }
    }
}

async fn done(ev: &Receiver<Event>, id: u64) -> Vec<Event> {
    let over = |e: &Event| matches!(e, Event::RunDone { run_id } if *run_id == id);
    until_event(ev, over).await.0
}

/// Runs an insert and then `sql` in one transaction as run 1, until the result pauses, or parks
/// at a cap of 3 rows with `at_cap`.
async fn paused(r: &Runner, sql: &str, at_cap: bool) -> Receiver<Event> {
    let (ev, seen) = run_until_quiet(r, sql, at_cap).await;
    let ran_on = matches!(seen.last(), Some(Event::RunDone { .. }));
    assert!(!ran_on, "it never paused");
    ev
}

/// As [`paused`], but also returns when the run is over; with everything the runner told.
async fn run_until_quiet(r: &Runner, sql: &str, at_cap: bool) -> (Receiver<Event>, Vec<Event>) {
    let ev = r.events();
    r.send(Command::Run {
        run_id: 1,
        sql: format!("{EARLY}; {sql}"),
        limits: AppLimits {
            max_rows: at_cap.then_some(3),
            ..AppLimits::default()
        },
        confirm_writes: false,
        params: dbento_core::ParamValues::default(),
        manual: true,
        printed_like: None,
    });
    let (seen, _) = until_event(&ev, |e| {
        matches!(
            e,
            Event::Paused { .. } | Event::ParkedAtCap { .. } | Event::RunDone { .. }
        )
    })
    .await;
    (ev, seen)
}

/// Presses Commit; whether the runner reports it as done.
async fn commits(r: &Runner, ev: &Receiver<Event>) -> bool {
    r.send(Command::Commit);
    let (seen, _) = until_event(ev, |e| {
        matches!(
            e,
            Event::TransactionFailed { .. }
                | Event::Transaction {
                    state: TxnState::Idle,
                    ..
                }
        )
    })
    .await;
    matches!(seen.last(), Some(Event::Transaction { .. }))
}

/// The rows of `t` and `early`, as another session on the file sees them.
async fn left(ws: &Workspace) -> [String; 2] {
    let conn = ws.declared("duck").unwrap();
    let options = SessionOptions::default();
    let mut s = connect(ws, conn, None, options).await.unwrap();
    let mut held = [String::new(), String::new()];
    for (table, held) in ["t", "early"].into_iter().zip(&mut held) {
        let mut script = s.script(&format!("SELECT count(*) FROM {table}"));
        let pending = script.next().await.unwrap().unwrap();
        let mut rows = pending.execute(Limits::default()).await.unwrap();
        let batch = rows.next_batch().await.unwrap().unwrap();
        let CellRef::Text(n) = batch.cell(0, 0) else {
            panic!("no count of {table}");
        };
        n.clone_into(held);
    }
    held
}

/// How often `seen` tells an error that holds `text`.
fn tells(seen: &[Event], text: &str) -> usize {
    let told = |e: &&Event| {
        if let Event::SettleFailed { message, .. } = e {
            message.contains(text)
        } else if let Event::StatementDone {
            end: StatementEnd::Failed(e),
            ..
        } = e
        {
            e.to_string().contains(text)
        } else {
            false
        }
    };
    seen.iter().filter(told).count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_write_that_is_given_up_is_kept() {
    for how in [GiveUp::NewRun, GiveUp::Stop] {
        let (_dir, spec) = duck_spec(SETUP);
        let ws = Arc::clone(&spec.workspace);
        let r = spawn_on(&here(), spec);
        let ev = paused(&r, DELETE, false).await;
        give_up(&r, &ev, how).await;
        assert!(commits(&r, &ev).await, "{how:?}");
        assert_eq!(left(&ws).await, ["0", "1"], "{how:?}");
    }
}

/// A write does not wait at its row cap for more to be fetched.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_past_its_row_cap_is_kept() {
    let (_dir, spec) = duck_spec(SETUP);
    let ws = Arc::clone(&spec.workspace);
    let r = spawn_on(&here(), spec);
    let (ev, seen) = run_until_quiet(&r, DELETE, true).await;
    let cut = |e: &Event| matches!(e, Event::StatementDone { stmt: 1, end: StatementEnd::Truncated(o), .. } if o.rows == 3);
    assert!(seen.iter().any(cut), "{seen:?}");
    assert!(commits(&r, &ev).await);
    assert_eq!(left(&ws).await, ["0", "1"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_given_up_read_that_undid_the_transaction_says_so_and_no_commit_succeeds() {
    for how in [GiveUp::NewRun, GiveUp::Stop] {
        for at_cap in [false, true] {
            for typed in [false, true] {
                let label = format!("{how:?}, at the cap {at_cap}, typed {typed}");
                let (_dir, spec) = duck_spec(SETUP);
                let ws = Arc::clone(&spec.workspace);
                let r = spawn_on(&here(), spec);
                let ev = paused(&r, HIDDEN, at_cap).await;
                let seen = give_up(&r, &ev, how).await;
                let told = tells(&seen, "nothing since BEGIN was saved");
                assert_eq!(told, 1, "{label}: {seen:?}");
                if typed {
                    r.send(run_cmd(3, "COMMIT", None));
                    let seen = done(&ev, 3).await;
                    let told = tells(&seen, "none of its changes were saved");
                    assert_eq!(told, 1, "{label}: {seen:?}");
                } else {
                    assert!(!commits(&r, &ev).await, "{label}");
                }
                assert_eq!(left(&ws).await, ["200000", "0"], "{label}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_on_a_paused_read_that_hides_a_sequence_never_reports_success() {
    for at_cap in [false, true] {
        let (_dir, spec) = duck_spec(SETUP);
        let ws = Arc::clone(&spec.workspace);
        let r = spawn_on(&here(), spec);
        let ev = paused(&r, HIDDEN, at_cap).await;
        let done = commits(&r, &ev).await;
        let kept = left(&ws).await[1] == "1";
        assert_eq!(done, kept, "at the cap {at_cap}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_of_a_given_up_result_says_that_it_undid_the_transaction() {
    let sql = "SELECT nextval('s') FROM range(1000000000000000)";
    for how in [GiveUp::NewRun, GiveUp::Stop] {
        let (_dir, spec) = duck_spec(SETUP);
        let ws = Arc::clone(&spec.workspace);
        let r = spawn_on(&here(), spec);
        let (ev, seen) = run_until_quiet(&r, sql, false).await;
        let cancel = seen.iter().find_map(|e| {
            if let Event::Connected { cancel, .. } = e {
                Some(cancel.clone())
            } else {
                None
            }
        });
        let last = match how {
            GiveUp::NewRun => {
                r.send(run_cmd(2, "SELECT 1", None));
                2
            }
            GiveUp::Stop => {
                r.send(Command::Stop { run_id: 1 });
                1
            }
        };
        until_event(&ev, |e| matches!(e, Event::Settling { run_id: 1 })).await;
        cancel.expect("it connected").cancel();
        let seen = done(&ev, last).await;
        let told = tells(&seen, "nothing since BEGIN was saved");
        assert_eq!(told, 1, "{how:?}: {seen:?}");
        assert!(!commits(&r, &ev).await, "{how:?}");
        assert_eq!(left(&ws).await, ["200000", "0"], "{how:?}");
    }
}
