//! The `export` tool on the shared test servers: a Postgres hidden column refused to the AI
//! login, Redis's refused categories, S3 `cat` refused before any request while a listing
//! exports, and SQL Server's best-effort session refused.
use dbento_testkit::{SECRET_VAR, pg_db};
use serde_json::json;

use crate::common::TestServer;
use crate::export::{ExportState, ex};

#[tokio::test]
async fn postgres_exports_as_the_ai_login_and_a_hidden_column_never_reaches_a_file() {
    let db = pg_db().await;
    let login = db.role("ai", "LOGIN").await;
    db.admin()
        .await
        .batch_execute(&format!(
            "CREATE TABLE t(id int, email text); INSERT INTO t VALUES (1, 'alice@x.com');
         GRANT USAGE ON SCHEMA public TO \"{login}\"; GRANT SELECT (id) ON t TO \"{login}\""
        ))
        .await
        .unwrap();
    let extra = format!("[connections.pg.ai]\nuser = \"{login}\"\nhidden = [\"public.t.email\"]");
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", &extra));
    let password = db.password().to_owned();
    let state = ExportState::new();
    let server = TestServer::start_with(&toml, |o| {
        state.options(o.env_lookup(move |v| {
            (v == SECRET_VAR || v == "DBENTO_AI_PASSWORD_PG").then(|| password.clone())
        }))
    })
    .await;
    state.enable(server.root(), json!({}));
    for sql in ["SELECT email FROM t", "SELECT * FROM t"] {
        let e = server.err("export", ex("pg", sql)).await;
        assert!(
            e["message"]
                .as_str()
                .unwrap_or_default()
                .contains("permission denied"),
            "{sql}: {e}"
        );
    }
    assert!(
        state.names(server.root()).is_empty(),
        "{:?}",
        state.names(server.root())
    );
    let r = server
        .ok(
            "export",
            ex("pg", "SELECT id, session_user::text AS who FROM t"),
        )
        .await;
    let body = std::fs::read_to_string(r["path"].as_str().unwrap()).unwrap();
    assert_eq!(body, format!("{{\"id\": 1, \"who\": \"{login}\"}}\n"));
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn redis_refuses_the_categories_query_refuses_and_exports_a_read() {
    use dbento_testkit::{RD_SECRET_VAR, RdUser, redis_db};
    let db = redis_db().await;
    db.cmd(&["SET", "mcpt:export:k", "v"]).await;
    let toml = format!(
        "dbento = 1\n{}",
        db.connection_toml("rd", RdUser::Reader, "read_only = true")
    );
    let password = db.password(RdUser::Reader).map(str::to_owned);
    let state = ExportState::new();
    let server = TestServer::start_with(&toml, |o| {
        state.options(
            o.env_lookup(move |v| (v == RD_SECRET_VAR).then(|| password.clone()).flatten()),
        )
    })
    .await;
    state.enable(server.root(), json!({}));
    let e = server.err("export", ex("rd", "KEYS *")).await;
    assert_eq!(e["code"], "refused_category", "{e}");
    assert!(e["message"].as_str().unwrap().contains("@dangerous"), "{e}");
    assert!(state.names(server.root()).is_empty());
    assert_eq!(
        server.ok("export", ex("rd", "GET mcpt:export:k")).await["row_count"],
        1
    );
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn s3_cat_is_refused_before_any_request_and_a_listing_exports() {
    use std::sync::atomic::Ordering;
    let stub = crate::s3::stub(1).await;
    let toml = crate::s3::stub_toml(&stub.endpoint, "buckets = [\"stall\"]");
    let state = ExportState::new();
    let server = TestServer::s3_toml(&toml, |o| state.options(o)).await;
    state.enable(server.root(), json!({}));
    let e = server.err("export", ex("ob", "cat 's3://stall/k'")).await;
    assert_eq!(e["code"], "not_exportable", "{e}");
    assert_eq!(stub.seen.load(Ordering::SeqCst), 1, "only the connect ping");
    assert!(state.names(server.root()).is_empty());
    let s3 = dbento_testkit::s3_moto().await;
    let toml = format!("dbento = 1\n{}", s3.connection_toml("ob", ""));
    let listed = ExportState::new();
    let server = TestServer::s3_toml(&toml, |o| listed.options(o)).await;
    listed.enable(server.root(), json!({}));
    let r = server
        .ok("export", ex("ob", &format!("ls 's3://{}'", s3.bucket())))
        .await;
    assert!(
        std::path::Path::new(r["path"].as_str().unwrap()).is_file(),
        "{r}"
    );
}

#[tokio::test]
async fn sql_server_without_a_read_only_login_is_refused_as_not_enforced() {
    dbento_testkit::skip_without_mssql!();
    let db = dbento_testkit::mssql_db().await;
    let toml = format!("dbento = 1\n{}", db.connection_toml("ms", "tls = \"off\""));
    let password = db.password().to_owned();
    let state = ExportState::new();
    let server = TestServer::start_with(&toml, |o| {
        state.options(
            o.env_lookup(move |v| (v == dbento_testkit::MS_SECRET_VAR).then(|| password.clone())),
        )
    })
    .await;
    state.enable(server.root(), json!({}));
    let e = server.err("export", ex("ms", "SELECT 1 AS one")).await;
    assert_eq!(e["code"], "not_enforced", "{e}");
    assert!(
        e["message"].as_str().unwrap().contains("read_only_user"),
        "{e}"
    );
    assert!(state.names(server.root()).is_empty());
}
