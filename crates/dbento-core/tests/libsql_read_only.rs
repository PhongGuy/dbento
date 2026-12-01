//! Read-only libsql sessions: the token's refusal, the keyword layer and the describe gate.
#![cfg(feature = "libsql")]
use crate::support::{failure, lq, one, text};
use dbento_core::{ExecuteError, Limits, ReadOnlyEnforcement, SessionOptions, Writes};
use serde_json::json;

#[tokio::test]
async fn a_read_only_token_makes_a_read_write_config_read_only_and_refuses_writes_unsent() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_ro_tok(x); INSERT INTO lq_ro_tok VALUES (1)")
        .await;
    let mut s = fx
        .session("rw", json!({"a": "ro"}), SessionOptions::default())
        .await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::Database)
    );
    for sql in [
        "INSERT INTO lq_ro_tok VALUES (2)",
        "WITH a AS (SELECT 1) DELETE FROM lq_ro_tok",
        "DROP TABLE lq_ro_tok",
        "PRAGMA user_version = 5",
    ] {
        let e = failure(&mut s, sql).await;
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{sql}: {e:?}"
        );
    }
    assert_eq!(
        one(&mut s, "SELECT count(*) FROM lq_ro_tok", Limits::default())
            .await
            .rows,
        [vec![text("1")]]
    );
    for sql in ["BEGIN", "SAVEPOINT s1", "RELEASE s1", "ROLLBACK"] {
        one(&mut s, sql, Limits::default()).await;
    }
    assert_eq!(fx.text("SELECT count(*) FROM lq_ro_tok").await, "1");
}

#[tokio::test]
async fn a_read_only_config_on_a_writing_token_refuses_by_keyword_and_by_describe() {
    let fx = lq("").await;
    fx.exec("CREATE TABLE lq_ro_cfg(x); INSERT INTO lq_ro_cfg VALUES (1)")
        .await;
    let mut s = fx.session("ro", json!({}), SessionOptions::default()).await;
    assert_eq!(
        s.read_only_enforcement(),
        Some(ReadOnlyEnforcement::BestEffort)
    );
    let e = failure(&mut s, "PRAGMA user_version = 5").await;
    let ExecuteError::ReadOnlyViolation { message } = e else {
        panic!("{e:?}")
    };
    assert!(message.contains("pragma_user_version"), "{message}");
    for sql in [
        "ATTACH 'x' AS y",
        "DETACH y",
        "WITH a AS (SELECT 1) DELETE FROM lq_ro_cfg",
        "UPDATE lq_ro_cfg SET x = 2",
    ] {
        let e = failure(&mut s, sql).await;
        assert!(
            matches!(e, ExecuteError::ReadOnlyViolation { .. }),
            "{sql}: {e:?}"
        );
    }
    let e = failure(&mut s, "SELEC 1").await;
    let ExecuteError::Database { code, .. } = e else {
        panic!("{e:?}")
    };
    assert_eq!(code, "SQL_INPUT_ERROR", "the describe's error");
    for sql in ["BEGIN", "SAVEPOINT s1", "RELEASE s1", "COMMIT"] {
        one(&mut s, sql, Limits::default()).await;
    }
    let e = failure(&mut s, "BEGIN IMMEDIATE").await;
    assert!(
        matches!(e, ExecuteError::ReadOnlyViolation { .. }),
        "BEGIN IMMEDIATE takes the write lock: {e:?}"
    );
    let cols = one(
        &mut s,
        "SELECT name FROM pragma_table_xinfo('lq_ro_cfg')",
        Limits::default(),
    )
    .await;
    assert_eq!(cols.rows, [vec![text("x")]]);
    assert_eq!(fx.text("SELECT max(x) FROM lq_ro_cfg").await, "1");
}

#[tokio::test]
async fn a_read_write_session_runs_what_describe_cannot_classify() {
    let fx = lq("").await;
    let mut s = fx.session("rw", json!({}), SessionOptions::default()).await;
    let mut script = s.script("SELEC 1");
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(p.classification().writes, Writes::Unknown);
    match crate::support::collect(p, Limits::default()).await {
        // sqld's own parser refuses it on the cursor as an HTTP 500, not a step error.
        Err(ExecuteError::Database { code, message, .. }) => {
            assert_eq!(code, "HTTP 500", "{message}");
            assert!(
                message.contains("SQL string could not be parsed"),
                "sqld's parser: {message}"
            );
        }
        Err(other) => panic!("{other:?}"),
        Ok(ran) => panic!("{:?}", ran.outcome),
    }
}
