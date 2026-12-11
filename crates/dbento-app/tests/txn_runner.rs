//! Manual transactions through the runner: Dbento's own BEGIN, the report after each
//! statement, Commit and Roll back, and a declined prompt that opens nothing.
use crate::support::{fixture, here, manual_cmd, next_event, run_cmd, spec, until_event};
use dbento_app::runner::{Command, Event, spawn_on};
use dbento_core::TxnState;

const T: &str = "CREATE TABLE t(x);";

async fn run_done(ev: &async_channel::Receiver<Event>, id: u64) -> Vec<Event> {
    until_event(
        ev,
        |e| matches!(e, Event::RunDone { run_id } if *run_id == id),
    )
    .await
    .0
}
fn reports(seen: &[Event]) -> Vec<(TxnState, u64)> {
    seen.iter()
        .filter_map(|e| {
            if let Event::Transaction {
                state, statements, ..
            } = e
            {
                Some((*state, *statements))
            } else {
                None
            }
        })
        .collect()
}
/// The next `Transaction` event as (state, statements, has a start), skipping others.
async fn next_report(ev: &async_channel::Receiver<Event>) -> (TxnState, u64, bool) {
    loop {
        if let Event::Transaction {
            state,
            statements,
            since,
        } = next_event(ev).await
        {
            return (state, statements, since.is_some());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_mode_opens_before_the_first_statement_and_reports_after_the_run() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(
        1,
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)",
        false,
    ));
    let seen = run_done(&ev, 1).await;
    let n = seen.len();
    assert!(
        matches!(seen[n - 3], Event::StatementDone { stmt: 1, .. }),
        "{seen:?}"
    );
    assert!(
        matches!(
            seen[n - 2],
            Event::Transaction {
                state: TxnState::Open,
                statements: 2,
                since: Some(_)
            }
        ),
        "{seen:?}"
    );
    assert_eq!(
        reports(&seen),
        [(TxnState::Open, 1), (TxnState::Open, 2)],
        "one report per statement"
    );
    assert_eq!(
        fx.count("SELECT count(*) FROM t"),
        0,
        "nothing is visible before Commit"
    );
    r.send(Command::Commit);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn roll_back_leaves_nothing_and_the_next_manual_run_opens_a_new_transaction() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", false));
    assert_eq!(reports(&run_done(&ev, 1).await), [(TxnState::Open, 1)]);
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
    r.send(manual_cmd(2, "INSERT INTO t VALUES (2)", false));
    assert_eq!(reports(&run_done(&ev, 2).await), [(TxnState::Open, 1)]);
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_mode_reports_a_typed_begin_and_its_commit() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(1, "BEGIN; INSERT INTO t VALUES (1)", Some(1000)));
    assert_eq!(
        reports(&run_done(&ev, 1).await),
        [(TxnState::Open, 1), (TxnState::Open, 2)]
    );
    r.send(run_cmd(2, "COMMIT", Some(1000)));
    assert_eq!(reports(&run_done(&ev, 2).await), [(TxnState::Idle, 0)]);
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_auto_run_on_an_idle_session_reports_nothing() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(run_cmd(
        1,
        "INSERT INTO t VALUES (1); SELECT x FROM t",
        Some(1000),
    ));
    assert!(reports(&run_done(&ev, 1).await).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_declined_prompt_opens_no_transaction() {
    let fx = fixture(T, "color = \"red\"");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(manual_cmd(1, "INSERT INTO t VALUES (1)", true));
    until_event(&ev, |e| {
        matches!(
            e,
            Event::NeedsConfirm {
                run_id: 1,
                stmt: 0,
                ..
            }
        )
    })
    .await;
    r.send(Command::Skip { run_id: 1, stmt: 0 });
    assert!(reports(&run_done(&ev, 1).await).is_empty());
    // Had Dbento's BEGIN survived the skip, this run would leave the session Open and say so.
    r.send(run_cmd(2, "SELECT 1", Some(1000)));
    assert!(reports(&run_done(&ev, 2).await).is_empty());
    assert_eq!(fx.count("SELECT count(*) FROM t"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn commit_with_nothing_open_fails_and_still_reports_idle() {
    let fx = fixture(T, "");
    let r = spawn_on(&here(), spec(&fx, "lite"));
    let ev = r.events();
    r.send(Command::Commit);
    let first = next_event(&ev).await;
    let Event::TransactionFailed {
        message,
        unknown: false,
    } = &first
    else {
        panic!("{first:?}")
    };
    assert!(!message.is_empty(), "the failure says why");
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
    r.send(Command::Rollback);
    assert_eq!(next_report(&ev).await, (TxnState::Idle, 0, false));
}
