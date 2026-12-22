//! Postgres prepares a bound statement from its sent text and shows the user's.
use crate::support::{named, pg_fixture, run_with, values};
use dbento_core::{
    Engine, ExecuteError, ExplainMode, Limits, ParamError, ParamValues, SessionOptions, Unguarded,
    Writes, explain_request,
};

#[tokio::test]
async fn classification_reads_the_sent_text() {
    let fx = pg_fixture("").await;
    fx.db
        .admin()
        .await
        .batch_execute("CREATE TABLE t(id int, a int)")
        .await
        .unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":a"), Some("1"))]);
    let mut script = s
        .script_with(
            "UPDATE t SET a = :a::int; WITH d AS (DELETE FROM t WHERE id = :a::int RETURNING *) SELECT * FROM d",
            &v,
        )
        .unwrap();
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(
        p.sql(),
        "UPDATE t SET a = :a::int;",
        "the user's trimmed piece, terminator included"
    );
    assert_eq!(
        p.classification().unguarded,
        vec![Unguarded::UpdateWithoutWhere]
    );
    p.skip();
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(p.classification().writes, Writes::Yes);
}

#[tokio::test]
async fn a_prepare_error_points_into_the_users_text() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let sql = "SELECT :customer::int + nosuchcol";
    let r = run_with(
        &mut s,
        sql,
        &values(&[(named(":customer"), Some("1"))]),
        Limits::default(),
    )
    .await;
    match &r[0] {
        Err(ExecuteError::Database { position, .. }) => {
            assert_eq!(*position, sql.find("nosuchcol"))
        }
        other => panic!("{:?}", other.as_ref().err()),
    }
}

#[tokio::test]
async fn script_with_checks_values_before_anything_runs() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    match s.script_with("SELECT :a", &values(&[(named(":b"), Some("1"))])) {
        Err(e) => assert_eq!(
            e,
            ParamError::Missing {
                names: vec![":a".into()]
            }
        ),
        Ok(_) => panic!("ran with a missing value"),
    }
    let ok = {
        let mut script = s.script_with("SELECT 1", &ParamValues::default()).unwrap();
        script.next().await.unwrap().is_ok()
    };
    assert!(ok, "empty values behave as script");
}

#[tokio::test]
async fn explain_with_a_placeholder_says_why() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let req = explain_request(Engine::Postgres, "SELECT :a::int", ExplainMode::Plan).unwrap();
    match s.explain(&req).await {
        Err(ExecuteError::Unsupported { reason }) => assert_eq!(
            reason,
            "Explain does not take parameters yet; run the statement instead"
        ),
        other => panic!("{:?}", other.err()),
    }
}

#[tokio::test]
async fn a_bind_error_comes_back_from_execute() {
    let fx = pg_fixture("").await;
    let mut s = fx.session(SessionOptions::default()).await;
    let v = values(&[(named(":v"), Some("x"))]);
    {
        let mut script = s.script_with("SELECT :v::int", &v).unwrap();
        let p = script.next().await.unwrap().unwrap();
        let r = p.execute(Limits::default()).await;
        assert!(
            matches!(r, Err(ExecuteError::Database { .. })),
            "{:?}",
            r.map(|_| ())
        );
    }
    let next = crate::support::run(&mut s, "SELECT 1", Limits::default())
        .await
        .remove(0);
    assert!(next.is_ok(), "{:?}", next.map(|_| ()));
}
