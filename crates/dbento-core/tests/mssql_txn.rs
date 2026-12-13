//! SQL Server manual transactions: the connection thread publishes the state once a batch's
//! response is read out, from the transaction descriptor or, after an error or a stop, a probe.
//! Server-backed, so CI runs them; locally `CI=1` without SQL Server variables skips them.
use std::time::Duration;

use crate::support::{MsFixture, collect, ms_fixture, ms_off, run};
use TxnState::{Idle, Open};
use dbento_core::{Limits, Session, SessionOptions, TxnState};

const TABLE: &str = "CREATE TABLE dbo.t (id int PRIMARY KEY)";
/// Rows other sessions can see: uncommitted rows are locked and skipped, never waited on.
const VISIBLE: &str = "SELECT COUNT(*) FROM dbo.t WITH (READPAST)";

async fn exec(s: &mut Session, sql: &str) {
    for r in run(s, sql, Limits::default()).await {
        r.unwrap();
    }
}

async fn visible(fx: &MsFixture) -> String {
    fx.db.scalar(VISIBLE).await.unwrap()
}

/// Each item's success and the state its `Pending` read, which is the state after the batches
/// before it; stops after the first failure.
async fn item_outcomes(s: &mut Session, sql: &str) -> Vec<(bool, TxnState)> {
    let mut out = Vec::new();
    let mut script = s.script(sql);
    while let Some(next) = script.next().await {
        let Ok(p) = next else {
            out.push((false, TxnState::Unknown));
            break;
        };
        let state = p.transaction_state();
        let ok = collect(p, Limits::default()).await.is_ok();
        out.push((ok, state));
        if !ok {
            break;
        }
    }
    out
}

/// The state the next batch's `Pending` reads.
async fn next_state(s: &mut Session) -> TxnState {
    item_outcomes(s, "SELECT 1 AS one").await[0].1
}

#[tokio::test]
async fn typed_control_is_reported_at_the_next_batch() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    assert_eq!(
        item_outcomes(
            &mut s,
            "BEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1)\nGO\nCOMMIT\nGO\nSELECT 1 AS one"
        )
        .await,
        vec![(true, Idle), (true, Open), (true, Open), (true, Idle)]
    );
    assert_eq!(visible(&fx).await, "1");
}

#[tokio::test]
async fn a_commit_inside_a_batch_shows_at_the_next_batch_only() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    let mut seen = Vec::new();
    {
        let mut script = s.script(
            "BEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1); COMMIT; INSERT dbo.t VALUES (2)\nGO\nINSERT dbo.t VALUES (3)",
        );
        while let Some(next) = script.next().await {
            let p = next.unwrap();
            seen.push((p.sql().to_owned(), p.transaction_state()));
            collect(p, Limits::default()).await.unwrap();
        }
    }
    let (first, rest) = seen.split_first().unwrap();
    let (last, middle) = rest.split_last().unwrap();
    assert_eq!(first.1, Idle, "{seen:?}");
    assert!(
        middle.iter().all(|(_, st)| *st == Open),
        "the batch runs on reading Open: {seen:?}"
    );
    assert_eq!(
        (last.0.as_str(), last.1),
        ("INSERT dbo.t VALUES (3)", Idle),
        "{seen:?}"
    );
    assert_eq!(visible(&fx).await, "3");
}

#[tokio::test]
async fn a_read_only_session_reports_idle() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_fixture(
        dbento_testkit::mssql_db().await,
        "tls = \"off\"\nread_only = true",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    assert_eq!(
        item_outcomes(&mut s, "SELECT 1 AS one\nGO\nSELECT 2 AS two").await,
        vec![(true, Idle), (true, Idle)]
    );
    assert_eq!(next_state(&mut s).await, Idle);
}

fn cancel_after(cancel: dbento_core::CancelHandle, after: Duration) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        cancel.cancel();
    })
}

#[tokio::test]
async fn an_error_leaves_the_transaction_open_without_xact_abort() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    assert_eq!(
        item_outcomes(
            &mut s,
            "BEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1)\nGO\nINSERT dbo.t VALUES (1)"
        )
        .await,
        vec![(true, Idle), (true, Open), (false, Open)]
    );
    assert_eq!(next_state(&mut s).await, Open);
    exec(&mut s, "COMMIT").await;
    assert_eq!(visible(&fx).await, "1");
}

#[tokio::test]
async fn an_error_under_xact_abort_ends_the_transaction() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    assert_eq!(
        item_outcomes(&mut s, "SET XACT_ABORT ON\nGO\nBEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1)\nGO\nINSERT dbo.t VALUES (1)").await,
        vec![(true, Idle), (true, Idle), (true, Open), (false, Open)]
    );
    assert_eq!(next_state(&mut s).await, Idle);
    assert_eq!(visible(&fx).await, "0");
}

#[tokio::test]
async fn a_doomed_transaction_caught_by_try_reads_open() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(&mut s, "SET XACT_ABORT ON\nGO\nBEGIN TRANSACTION\nGO\nBEGIN TRY INSERT dbo.t VALUES (1); INSERT dbo.t VALUES (1); END TRY BEGIN CATCH SELECT XACT_STATE() AS x; END CATCH").await;
    assert_eq!(next_state(&mut s).await, Open);
    exec(&mut s, "ROLLBACK").await;
    assert_eq!(next_state(&mut s).await, Idle);
    assert_eq!(visible(&fx).await, "0");
}

#[tokio::test]
async fn a_cancel_inside_the_transaction_leaves_it_open() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(&mut s, "BEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1)").await;
    let t = cancel_after(s.cancel_handle(), Duration::from_millis(300));
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run(&mut s, "WAITFOR DELAY '00:00:30'", Limits::default()),
    )
    .await
    .expect("the cancel never arrived");
    t.join().unwrap();
    assert!(r.last().is_some_and(Result::is_err));
    assert_eq!(next_state(&mut s).await, Open);
    exec(&mut s, "COMMIT").await;
    assert_eq!(visible(&fx).await, "1");
}

#[tokio::test]
async fn a_cancel_under_xact_abort_ends_the_transaction() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(
        &mut s,
        "SET XACT_ABORT ON\nGO\nBEGIN TRANSACTION\nGO\nINSERT dbo.t VALUES (1)",
    )
    .await;
    let t = cancel_after(s.cancel_handle(), Duration::from_millis(300));
    let r = tokio::time::timeout(
        Duration::from_secs(20),
        run(&mut s, "WAITFOR DELAY '00:00:30'", Limits::default()),
    )
    .await
    .expect("the cancel never arrived");
    t.join().unwrap();
    assert!(r.last().is_some_and(Result::is_err));
    // The drain may discard the rollback's ENVCHANGE; only the probe can tell.
    assert_eq!(next_state(&mut s).await, Idle);
    assert_eq!(visible(&fx).await, "0");
}
