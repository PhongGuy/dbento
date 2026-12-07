//! connect with an AI login: Postgres logs in as ai.user and SQLite installs the authorizer,
//! then the check runs; the user's own sessions are untouched.
use crate::support::ai_pg::AiPg;
use crate::support::{Cell, run, sqlite_fixture};
use dbento_core::{
    AiAccessError, AiLogin, ConnectError, Limits, Secret, Session, SessionOptions, connect,
};

fn ai_options(secret: Option<Secret>) -> SessionOptions {
    let mut o = SessionOptions::default();
    o.ai = Some(AiLogin::new(secret));
    o
}

async fn text(s: &mut Session, sql: &str) -> String {
    let ran = run(s, sql, Limits::default())
        .await
        .remove(0)
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    match &ran.rows[0][0] {
        Cell::Text(t) => t.clone(),
        other @ (Cell::Null | Cell::Bytes(_)) => panic!("{sql}: {other:?}"),
    }
}

async fn refused(s: &mut Session, sql: &str) -> String {
    match run(s, sql, Limits::default()).await.remove(0) {
        Ok(_) => panic!("allowed: {sql}"),
        Err(e) => e.to_string(),
    }
}

#[tokio::test]
async fn an_ai_session_on_postgres_logs_in_as_the_ai_user_and_the_users_own_does_not() {
    let fx = AiPg::new().await;
    let ws = fx.workspace(fx.db.user(), &["public.t.email"]);
    let conn = ws.declared("pg").unwrap();
    let mut s = connect(&ws, conn, Some(fx.secret()), ai_options(Some(fx.secret())))
        .await
        .unwrap();
    assert_eq!(text(&mut s, "SELECT session_user::text").await, fx.login);
    let e = refused(&mut s, "SELECT email FROM t").await;
    assert!(e.contains("permission denied"), "{e}");
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM t").await, "1");
    s.close().await.unwrap();
    let mut own = connect(&ws, conn, Some(fx.secret()), SessionOptions::default())
        .await
        .unwrap();
    assert_eq!(
        text(&mut own, "SELECT session_user::text").await,
        fx.db.user()
    );
    assert_eq!(text(&mut own, "SELECT email FROM t").await, "alice@x.com");
    own.close().await.unwrap();
}

#[tokio::test]
async fn a_failing_check_refuses_the_postgres_session() {
    let fx = AiPg::new().await;
    fx.admin("GRANT SELECT ON t TO {ai}").await;
    let ws = fx.workspace(fx.db.user(), &["public.t.email"]);
    let err = connect(
        &ws,
        ws.declared("pg").unwrap(),
        Some(fx.secret()),
        ai_options(Some(fx.secret())),
    )
    .await
    .err()
    .expect("refused");
    assert!(
        matches!(
            &err,
            ConnectError::AiAccess {
                error: AiAccessError::ColumnPrivilege { .. }
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("public.t.email"), "{err}");
}

#[tokio::test]
async fn an_ai_login_without_hidden_columns_is_used_unchecked() {
    let fx = AiPg::new().await;
    fx.admin("GRANT SELECT ON t TO {ai}").await;
    let ws = fx.workspace(fx.db.user(), &[]);
    let mut s = connect(
        &ws,
        ws.declared("pg").unwrap(),
        Some(fx.secret()),
        ai_options(Some(fx.secret())),
    )
    .await
    .unwrap();
    assert_eq!(text(&mut s, "SELECT session_user::text").await, fx.login);
    s.close().await.unwrap();
}

const T: &str = "CREATE TABLE t(id INTEGER, name TEXT, email TEXT); INSERT INTO t VALUES (1, 'n1', 'alice@x.com');";
const HIDE: &str = "[connections.lite.ai]\nhidden = [\"t.email\"]\n";

#[tokio::test]
async fn an_ai_session_on_sqlite_refuses_hidden_reads_and_alter_and_the_users_own_does_not() {
    let fx = sqlite_fixture(T, HIDE);
    let conn = fx.ws.declared("lite").unwrap();
    let mut s = connect(&fx.ws, conn, None, ai_options(None)).await.unwrap();
    for sql in [
        "SELECT email FROM t",
        "SELECT id FROM t WHERE email LIKE 'a%'",
        "ALTER TABLE t RENAME TO u",
        "ATTACH ':memory:' AS aux",
    ] {
        refused(&mut s, sql).await;
    }
    assert_eq!(
        text(&mut s, "SELECT CAST(count(*) AS TEXT) FROM t").await,
        "1"
    );
    s.close().await.unwrap();
    assert_eq!(fx.count("SELECT count(*) FROM t"), 1, "t was not renamed");
    let mut own = fx.session(SessionOptions::default()).await;
    assert_eq!(text(&mut own, "SELECT email FROM t").await, "alice@x.com");
    own.close().await.unwrap();
}

#[tokio::test]
async fn a_generated_column_over_a_hidden_one_refuses_the_sqlite_session() {
    let fx = sqlite_fixture(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]\n",
    );
    let err = connect(
        &fx.ws,
        fx.ws.declared("lite").unwrap(),
        None,
        ai_options(None),
    )
    .await
    .err()
    .expect("refused");
    assert!(
        matches!(
            &err,
            ConnectError::AiAccess {
                error: AiAccessError::GeneratedColumn { .. }
            }
        ),
        "{err}"
    );
}
