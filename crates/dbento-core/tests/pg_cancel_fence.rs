//! A cancel reaches only the statement it was aimed at, and a cancel during a drain never
//! turns a later timeout into a cancel.
use std::time::Duration;

use crate::support::pg_proxy::proxied_fixture;
use crate::support::{collect, run};
use dbento_core::{ExecuteError, Limits, SessionOptions};

/// About 30 s of 10 kB rows, one every 100 ms.
const SLOW: &str = "SELECT repeat('x', 10000), pg_sleep(0.1) FROM generate_series(1, 300)";

#[tokio::test]
async fn a_late_cancel_never_hits_the_next_statement() {
    let fx = proxied_fixture().await;
    let mut s = fx.session(SessionOptions::default()).await;
    let cancel = s.cancel_handle();
    for round in 0..20 {
        let first = run(&mut s, "SELECT 1", Limits::default()).await;
        assert!(
            first[0].is_ok(),
            "round {round}: {:?}",
            first[0].as_ref().err()
        );
        cancel.cancel(); // aimed at a statement that has already finished
        let next = run(&mut s, "SELECT pg_sleep(0.5)", Limits::default()).await;
        assert!(
            next[0].is_ok(),
            "round {round}: {:?}",
            next[0].as_ref().err()
        );
    }
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_cancel_during_a_drain_leaves_a_later_timeout_a_timeout() {
    let fx = proxied_fixture().await;
    let mut opts = SessionOptions::default();
    opts.statement_timeout = Some(Duration::from_secs(2));
    let mut s = fx.session(opts).await;
    let cancel = s.cancel_handle();
    let mut limits = Limits::default();
    limits.max_rows = Some(1);
    {
        let mut script = s.script(&format!("{SLOW}; SELECT pg_sleep(5)"));
        let first = collect(script.next().await.unwrap().unwrap(), limits)
            .await
            .unwrap();
        assert!(first.outcome.truncated);
        // The next prepare drains SLOW's rest; this cancel stops that drain.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        });
        let second = collect(script.next().await.unwrap().unwrap(), Limits::default()).await;
        assert!(
            matches!(second, Err(ExecuteError::Timeout)),
            "{:?}",
            second.err()
        );
    }
    // SLOW may have written through a function, so close reports that its drain was cancelled.
    let closed = s.close().await;
    assert!(matches!(closed, Err(ExecuteError::Cancelled)), "{closed:?}");
}
