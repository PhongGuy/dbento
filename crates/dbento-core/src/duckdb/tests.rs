use std::sync::{Arc, Barrier, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::worker::{Event, Failure, tell};
use super::{DuckDriver, DuckStream, Request, Shared};
use crate::TxnState;
use crate::duckdb::cancel::DuckCancel;
use crate::first_step::{StepFailed, Unreported, take_unreported};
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

/// The worker sends a kept failure while its stream is being dropped. Wherever the two meet, the
/// failure must be owed; the drop is moved along the send by a few spins more each round.
#[test]
fn a_failure_sent_while_its_stream_is_dropped_is_never_lost() {
    const ROUNDS: u32 = 300_000;
    let start = Instant::now();
    let (jobs, sends) = std_mpsc::channel::<(mpsc::Sender<Event>, Unreported)>();
    let (sent, done) = std_mpsc::channel();
    let ready = Arc::new(Barrier::new(2));
    let together = Arc::clone(&ready);
    let worker = std::thread::spawn(move || {
        for (events, unreported) in sends {
            let failure = Failure {
                step: StepFailed {
                    error: ExecuteError::Timeout,
                    keeps_failure: true,
                },
                undid: false,
            };
            together.wait();
            tell(&events, false, failure, &unreported);
            sent.send(()).unwrap();
        }
    });
    let (mut rounds, mut lost) = (0u32, 0u32);
    while rounds < ROUNDS && start.elapsed() < Duration::from_secs(30) {
        let (tx, events) = mpsc::channel(1);
        let unreported = Unreported::default();
        let stream = DuckStream {
            events,
            resume: None,
            parked: false,
            unreported: Arc::clone(&unreported),
        };
        jobs.send((tx, Arc::clone(&unreported))).unwrap();
        ready.wait();
        for _ in 0..rounds % 400 {
            std::hint::spin_loop();
        }
        drop(stream);
        done.recv_timeout(Duration::from_secs(10)).unwrap();
        lost += u32::from(take_unreported(&unreported).is_none());
        rounds += 1;
    }
    drop(jobs);
    worker.join().unwrap();
    assert_eq!(lost, 0, "of {rounds} failures");
}
