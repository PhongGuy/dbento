//! SQL Server manual transactions: the connection thread publishes the state once a batch's
//! response is read out, from the transaction descriptor or, after an error or a stop, a probe.
//! Server-backed, so CI runs them; locally `CI=1` without SQL Server variables skips them.
use std::time::Duration;

use crate::support::{MsFixture, collect, ms_fixture, ms_off, run};
use TxnState::{Idle, Open};
use dbento_core::{ExecuteError, Limits, Session, SessionOptions, TxnError, TxnState};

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

/// The errors a script's items failed with.
async fn failures(s: &mut Session, sql: &str) -> Vec<ExecuteError> {
    let ran = run(s, sql, Limits::default()).await;
    ran.into_iter().filter_map(Result::err).collect()
}

/// Exactly one error, 3998: the batch ended with an uncommittable transaction, rolled back.
fn is_3998(errors: &[ExecuteError]) -> bool {
    matches!(errors, [ExecuteError::Database { code, .. }] if code == "3998")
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

/// A transaction doomed inside TRY...CATCH is rolled back when its batch ends, with error 3998.
#[tokio::test]
async fn a_doomed_transaction_is_rolled_back_when_its_batch_ends() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(&mut s, "SET XACT_ABORT ON\nGO\nBEGIN TRANSACTION").await;
    let errors = failures(&mut s, "BEGIN TRY INSERT dbo.t VALUES (1); INSERT dbo.t VALUES (1); END TRY BEGIN CATCH SELECT XACT_STATE() AS x; END CATCH").await;
    assert!(is_3998(&errors), "{errors:?}");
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

#[tokio::test]
async fn commit_shows_the_rows_to_another_session_and_rollback_leaves_none() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    assert_eq!(s.transaction_state(), Idle);
    s.begin().await.unwrap();
    assert_eq!(s.transaction_state(), Open);
    exec(&mut s, "INSERT dbo.t VALUES (1)").await;
    assert_eq!(visible(&fx).await, "0");
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(visible(&fx).await, "1");
    s.begin().await.unwrap();
    exec(&mut s, "INSERT dbo.t VALUES (2)").await;
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(visible(&fx).await, "1");
}

#[tokio::test]
async fn a_nested_begin_tran_stays_open_after_its_commit_and_commit_collapses_it() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    s.begin().await.unwrap();
    assert_eq!(
        item_outcomes(
            &mut s,
            "BEGIN TRAN\nGO\nINSERT dbo.t VALUES (1)\nGO\nCOMMIT\nGO\nSELECT 1 AS one"
        )
        .await,
        vec![(true, Open), (true, Open), (true, Open), (true, Open)]
    );
    assert_eq!(visible(&fx).await, "0");
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(visible(&fx).await, "1");
}

/// SQL Server rolls a doomed transaction back when its batch ends, so commit's probe never
/// reads one; the session is Idle and commit finds nothing to commit.
#[tokio::test]
async fn a_batch_that_dooms_the_transaction_leaves_nothing_to_commit() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(&mut s, "SET XACT_ABORT ON").await;
    s.begin().await.unwrap();
    let errors = failures(&mut s, "BEGIN TRY INSERT dbo.t VALUES (1); INSERT dbo.t VALUES (1); END TRY BEGIN CATCH SELECT XACT_STATE() AS x; END CATCH").await;
    assert!(is_3998(&errors), "{errors:?}");
    assert_eq!(next_state(&mut s).await, Idle);
    assert!(matches!(s.commit().await, Err(TxnError::NotOpen)));
    assert_eq!(visible(&fx).await, "0");
}

#[tokio::test]
async fn commands_are_gated_on_the_state() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.commit().await, Err(TxnError::NotOpen)));
    assert!(matches!(s.rollback().await, Err(TxnError::NotOpen)));
    s.begin().await.unwrap();
    assert!(matches!(s.begin().await, Err(TxnError::AlreadyOpen)));
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
}

#[tokio::test]
async fn begin_is_refused_on_a_read_only_session() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_fixture(
        dbento_testkit::mssql_db().await,
        "tls = \"off\"\nread_only = true",
    );
    let mut s = fx.session(SessionOptions::default()).await;
    assert!(matches!(s.begin().await, Err(TxnError::ReadOnly)));
    assert_eq!(s.transaction_state(), Idle);
}

/// Probe 6: whether an implicit transaction announces itself. Not a stop: `commit` probes, so
/// it commits either way; the reading goes to the real stderr for the CI log.
#[tokio::test]
async fn probe_6_an_implicit_transaction_commits_through_the_probe() {
    dbento_testkit::skip_without_mssql!();
    let fx = ms_off().await;
    let mut s = fx.session(SessionOptions::default()).await;
    exec(&mut s, TABLE).await;
    exec(&mut s, "SET IMPLICIT_TRANSACTIONS ON").await;
    exec(&mut s, "INSERT dbo.t VALUES (1)").await;
    let implicit = next_state(&mut s).await;
    let line = format!("probe 6: an implicit transaction reads {implicit:?}\n");
    let _ = std::io::Write::write_all(&mut std::io::stderr(), line.as_bytes());
    s.commit().await.unwrap();
    assert_eq!(visible(&fx).await, "1");
}
