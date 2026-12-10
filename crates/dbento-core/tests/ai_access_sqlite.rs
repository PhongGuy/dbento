//! verify_ai_access on a SQLite session runs the connect-time check.
use crate::support::sqlite_fixture;
use dbento_core::{AiAccessError, SessionOptions, verify_ai_access};

#[tokio::test]
async fn verify_runs_the_sqlite_check_on_a_session() {
    let fx = sqlite_fixture(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(err, AiAccessError::GeneratedColumn { .. }),
        "{err}"
    );
    s.close().await.unwrap();
}

#[tokio::test]
async fn a_failed_check_carries_its_remedy_apart_from_the_text() {
    let fx = sqlite_fixture(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert_eq!(err.remedy(), Some("add `gt.gv` to `ai.hidden`"));
    assert!(
        err.to_string().ends_with("add `gt.gv` to `ai.hidden`"),
        "{err}"
    );
    let fx = sqlite_fixture(
        "CREATE TABLE t(id INT);",
        "[connections.lite.ai]\nhidden = [\"t.nope\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s2 = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s2, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert_eq!(
        err.remedy(),
        None,
        "a missing column has no statement to run"
    );
    s.close().await.unwrap();
    s2.close().await.unwrap();
}

#[tokio::test]
async fn verify_refuses_an_fts5_table_as_a_hidden_target() {
    let fx = sqlite_fixture(
        "CREATE VIRTUAL TABLE docs USING fts5(title, body);",
        "[connections.lite.ai]\nhidden = [\"docs.body\"]\n",
    );
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = fx.session(SessionOptions::default()).await;
    let err = verify_ai_access(&mut s, conn.ai().unwrap())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, AiAccessError::NotATable { object, .. } if object == "docs"),
        "{err}"
    );
    s.close().await.unwrap();
}
