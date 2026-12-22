use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use super::{DuckDriver, Request, Shared};
use crate::TxnState;
use crate::duckdb::cancel::DuckCancel;
use crate::session::ExecuteError;
use crate::txn::TxnError;

/// A driver on an open transaction whose worker settles, then dies with the next job in hand.
fn driver_whose_worker_dies_mid_job() -> DuckDriver {
    let shared = Arc::new(Shared::new(false, true, true));
    shared.txn.publish(TxnState::Open);
    let (requests, rx) = std_mpsc::channel();
    std::thread::spawn(move || {
        while let Ok(request) = rx.recv() {
            match request {
                Request::Settle { done } | Request::Close { done } => drop(done.send(())),
                Request::Introspect(job) => {
                    drop(job);
                    return;
                }
                Request::Script { .. } => {}
            }
        }
    });
    DuckDriver {
        requests,
        shared,
        cancel: DuckCancel::start(Duration::from_secs(3600)).unwrap(),
        timeout: None,
        drain: crate::session::DRAIN_CAP,
        opened_on: None,
    }
}

#[tokio::test]
async fn a_commit_whose_worker_is_lost_is_commit_unknown() {
    let mut d = driver_whose_worker_dies_mid_job();
    assert!(
        matches!(
            d.commit().await,
            Err(TxnError::CommitUnknown(ExecuteError::SessionClosed))
        ),
        "the COMMIT may have landed"
    );
}

#[tokio::test]
async fn a_rollback_whose_worker_is_lost_is_a_session_error() {
    let mut d = driver_whose_worker_dies_mid_job();
    assert!(
        matches!(
            d.rollback().await,
            Err(TxnError::Session(ExecuteError::SessionClosed))
        ),
        "a lost rollback leaves nothing committed"
    );
}
