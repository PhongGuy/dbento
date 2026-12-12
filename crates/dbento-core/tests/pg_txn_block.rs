//! Inside a block from `Session::begin`, Dbento's own lookups keep the user's work, and the
//! state is exact after every statement while the read check is pipelined.
use crate::support::{MANY, pg_fixture, run, states, text};
use TxnState::{Failed, Idle, Open};
use dbento_core::{
    Engine, ExplainMode, Limits, RelationRef, SessionOptions, TxnState, explain_request,
};

const SETUP: &str =
    "CREATE TABLE t(id serial PRIMARY KEY, a int); INSERT INTO t(a) VALUES (1), (2);";
const COUNT: &str = "SELECT count(*)::text FROM t";

#[tokio::test]
async fn a_begun_transaction_survives_explain_and_catalog_lookups() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    run(&mut s, "INSERT INTO t(a) VALUES (3)", Limits::default())
        .await
        .remove(0)
        .unwrap();
    let req = explain_request(Engine::Postgres, "DELETE FROM t", ExplainMode::Analyze).unwrap();
    s.explain(&req).await.unwrap();
    s.columns(&RelationRef::new("public", "t")).await.unwrap();
    s.relations("public").await.unwrap();
    assert_eq!(s.transaction_state(), Open);
    let inside = run(&mut s, COUNT, Limits::default())
        .await
        .remove(0)
        .unwrap();
    assert_eq!(inside.rows, vec![vec![text("3")]]);
    assert_eq!(fx.db.scalar(COUNT).await.as_deref(), Some("2"));
    s.commit().await.unwrap();
    assert_eq!(fx.db.scalar(COUNT).await.as_deref(), Some("3"));
}

#[tokio::test]
async fn in_a_failed_block_explain_errs_and_rollback_still_ends_it() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    assert!(
        run(&mut s, "SELECT 1/0", Limits::default())
            .await
            .remove(0)
            .is_err()
    );
    let req = explain_request(Engine::Postgres, "SELECT 1", ExplainMode::Plan).unwrap();
    assert!(s.explain(&req).await.is_err());
    assert_eq!(
        s.transaction_state(),
        Failed,
        "explain must not end the user's block"
    );
    s.rollback().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
}

#[tokio::test]
async fn the_state_is_exact_after_every_statement_while_the_read_check_is_pipelined() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    // Idle reads send the volatility check alongside their prepare.
    assert_eq!(
        states(
            &mut s,
            "SELECT count(*) FROM t; SELECT a FROM t WHERE a > 0"
        )
        .await,
        vec![(true, Idle), (true, Idle)]
    );
    assert_eq!(
        states(
            &mut s,
            "BEGIN; SELECT count(*) FROM t; INSERT INTO t(a) VALUES (5); SELECT a FROM t; SELECT 1/0"
        )
        .await,
        vec![(true, Open), (true, Open), (true, Open), (true, Open), (false, Failed)]
    );
    assert_eq!(
        states(&mut s, "ROLLBACK; SELECT count(*) FROM t").await,
        vec![(true, Idle), (true, Idle)]
    );
    assert_eq!(fx.db.scalar(COUNT).await.as_deref(), Some("2"));
}

#[tokio::test]
async fn the_script_state_is_exact_once_each_stream_has_ended() {
    let fx = pg_fixture("").await;
    fx.db.admin().await.batch_execute(SETUP).await.unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    // A write, a read with rows, then COMMIT: each state is read before the next statement.
    assert_eq!(
        states(
            &mut s,
            "INSERT INTO t(a) VALUES (9); SELECT a FROM t ORDER BY a; COMMIT"
        )
        .await,
        vec![(true, Open), (true, Open), (true, Idle)]
    );
    assert_eq!(s.transaction_state(), Idle);
    assert_eq!(fx.db.scalar(COUNT).await.as_deref(), Some("3"));
}

#[tokio::test]
async fn a_truncated_read_in_a_block_reports_open_once_settled() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    s.begin().await.unwrap();
    let mut limits = Limits::default();
    limits.max_rows = Some(10);
    let ran = run(&mut s, MANY, limits).await.remove(0).unwrap();
    assert!(ran.outcome.truncated);
    s.settle().await.unwrap();
    assert_eq!(s.transaction_state(), Open);
    s.commit().await.unwrap();
    assert_eq!(s.transaction_state(), Idle);
}
