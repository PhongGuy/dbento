//! MCP on a connection with hidden columns: every tool runs as the AI identity, the engine
//! refuses each read, and a failed check serves nothing.
use crate::common::TestServer;
use dbento_core::Decision;
use dbento_testkit::{PgDb, SECRET_VAR, pg_db};
use serde_json::{Value, json};

/// Table `t(id, name, email)` with one row, and login `<db>_ai` that may read `id` and `name`.
async fn hidden_pg() -> (PgDb, String) {
    let db = pg_db().await;
    let login = db.role("ai", "LOGIN").await;
    db.admin()
        .await
        .batch_execute(&format!(
            "CREATE TABLE t(id int, name text, email text); INSERT INTO t VALUES (1, 'n1', 'alice@x.com');
             GRANT USAGE ON SCHEMA public TO \"{login}\"; GRANT SELECT (id, name) ON t TO \"{login}\""
        ))
        .await
        .unwrap();
    (db, login)
}

/// Serves `db` as `pg` hiding `public.t.email` behind `login`; the lookup answers the main
/// variable with `main` and DBENTO_AI_PASSWORD_PG with `ai`.
async fn serve_pg(db: &PgDb, login: &str, main: Option<String>, ai: Option<String>) -> TestServer {
    let extra = format!("[connections.pg.ai]\nuser = \"{login}\"\nhidden = [\"public.t.email\"]");
    let toml = format!("dbento = 1\n{}", db.connection_toml("pg", &extra));
    TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| {
            if v == SECRET_VAR {
                main.clone()
            } else if v == "DBENTO_AI_PASSWORD_PG" {
                ai.clone()
            } else {
                None
            }
        })
    })
    .await
}

fn q(sql: &str) -> Value {
    json!({"connection": "pg", "sql": sql})
}

fn lq(sql: &str) -> Value {
    json!({"connection": "lite", "sql": sql})
}

fn message(e: &Value) -> String {
    e["message"].as_str().unwrap_or_default().to_owned()
}

const PROBES: [&str; 7] = [
    "SELECT * FROM t",
    "SELECT email FROM t",
    "SELECT upper(email) FROM t",
    "SELECT id FROM t WHERE email LIKE 'a%'",
    "SELECT row_to_json(t) FROM t",
    "WITH c AS (SELECT email FROM t) SELECT count(*) FROM c",
    "SELECT count(email) FROM t",
];

#[tokio::test]
async fn postgres_refuses_every_read_of_a_hidden_column_through_query_and_explain() {
    let (db, login) = hidden_pg().await;
    let pw = Some(db.password().to_owned());
    let server = serve_pg(&db, &login, pw.clone(), pw).await;
    for sql in PROBES {
        let e = server.err("query", q(sql)).await;
        assert!(message(&e).contains("permission denied"), "{sql}: {e}");
        let e = server.err("explain", q(sql)).await;
        assert!(
            message(&e).contains("permission denied"),
            "explain {sql}: {e}"
        );
    }
    assert_eq!(
        server.ok("query", q("SELECT count(*) FROM t")).await["rows"],
        json!([["1"]])
    );
    assert_eq!(
        server.ok("query", q("SELECT id, name FROM t")).await["rows"],
        json!([["1", "n1"]])
    );
    assert_eq!(
        server.ok("query", q("SELECT session_user::text")).await["rows"],
        json!([[login]])
    );
    // Names and types stay visible: hiding covers data, not existence.
    let cols = server
        .ok(
            "describe_table",
            json!({"connection": "pg", "schema": "public", "table": "t"}),
        )
        .await;
    assert!(cols.to_string().contains("\"email\""), "{cols}");
}

#[tokio::test]
async fn postgres_never_needs_the_main_password_for_an_ai_session() {
    let (db, login) = hidden_pg().await;
    let server = serve_pg(&db, &login, None, Some(db.password().to_owned())).await;
    assert_eq!(
        server.ok("query", q("SELECT 1")).await["rows"],
        json!([["1"]])
    );
}

#[tokio::test]
async fn postgres_logs_in_with_the_ai_password_when_the_main_secret_is_wrong() {
    let (db, login) = hidden_pg().await;
    let server = serve_pg(
        &db,
        &login,
        Some("x".to_owned()),
        Some(db.password().to_owned()),
    )
    .await;
    assert_eq!(
        server.ok("query", q("SELECT session_user::text")).await["rows"],
        json!([[login]])
    );
}

#[tokio::test]
async fn postgres_approved_writes_run_as_the_ai_login() {
    let (db, login) = hidden_pg().await;
    let pw = Some(db.password().to_owned());
    let server = serve_pg(&db, &login, pw.clone(), pw).await;
    let sql = "UPDATE t SET name = 'x' WHERE id = 1";
    server.decided("pg", sql, Decision::Approve).await;
    let e = server.err("execute", q(sql)).await;
    assert!(message(&e).contains("permission denied"), "{e}");
    assert_eq!(db.scalar("SELECT name FROM t").await.as_deref(), Some("n1"));
}

#[tokio::test]
async fn postgres_without_the_ai_password_fails_closed() {
    // The main secret is right and the AI login shares its password, so any fallback to it
    // would connect; the call must fail on the missing AI password instead.
    let (db, login) = hidden_pg().await;
    let server = serve_pg(&db, &login, Some(db.password().to_owned()), None).await;
    for (tool, args) in [
        ("query", q("SELECT 1")),
        ("list_schemas", json!({"connection": "pg"})),
    ] {
        let e = server.err(tool, args).await;
        assert_eq!(e["code"], "secret", "{tool}: {e}");
        assert!(message(&e).contains("DBENTO_AI_PASSWORD_PG"), "{tool}: {e}");
        assert!(
            !e.to_string().contains(db.password()),
            "{tool}: a secret leaked"
        );
    }
}

#[tokio::test]
async fn postgres_with_an_over_granted_login_serves_nothing_and_says_why() {
    let (db, login) = hidden_pg().await;
    db.admin()
        .await
        .batch_execute(&format!("GRANT SELECT ON t TO \"{login}\""))
        .await
        .unwrap();
    let pw = Some(db.password().to_owned());
    let server = serve_pg(&db, &login, pw.clone(), pw).await;
    for (tool, args) in [
        ("query", q("SELECT 1")),
        ("list_schemas", json!({"connection": "pg"})),
        (
            "list_tables",
            json!({"connection": "pg", "schema": "public"}),
        ),
        ("explain", q("SELECT 1")),
    ] {
        let e = server.err(tool, args).await;
        assert_eq!(e["code"], "ai_access", "{tool}: {e}");
        let m = message(&e);
        assert!(
            m.contains("public.t.email") && m.contains("REVOKE SELECT ON t FROM"),
            "{tool}: {m}"
        );
    }
}

const LITE: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, email TEXT);
    INSERT INTO t VALUES (1, 'n1', 'alice@x.com'); CREATE VIEW v AS SELECT id, email FROM t;";

#[tokio::test]
async fn sqlite_refuses_every_read_of_a_hidden_column() {
    let server = TestServer::sqlite(LITE, "[connections.lite.ai]\nhidden = [\"t.email\"]").await;
    let probes = PROBES
        .iter()
        .copied()
        .filter(|s| !s.contains("row_to_json"))
        .chain([
            "SELECT email FROM v",
            "SELECT json_object('e', email) FROM t",
        ]);
    for sql in probes {
        let e = server.err("query", lq(sql)).await;
        assert!(message(&e).contains("prohibited"), "{sql}: {e}");
        let e = server.err("explain", lq(sql)).await;
        assert!(message(&e).contains("prohibited"), "explain {sql}: {e}");
    }
    assert_eq!(
        server.ok("query", lq("SELECT count(*) FROM t")).await["rows"],
        json!([["1"]])
    );
    assert_eq!(
        server.ok("query", lq("SELECT id, name FROM t")).await["rows"],
        json!([["1", "n1"]])
    );
}

#[tokio::test]
async fn sqlite_with_an_unhidden_generated_column_serves_nothing() {
    let server = TestServer::sqlite(
        "CREATE TABLE gt(id INT, email TEXT, gv TEXT GENERATED ALWAYS AS (upper(email)) VIRTUAL);",
        "[connections.lite.ai]\nhidden = [\"gt.email\"]",
    )
    .await;
    let e = server.err("query", lq("SELECT id FROM gt")).await;
    assert_eq!(e["code"], "ai_access", "{e}");
    assert!(message(&e).contains("gt.gv"), "{e}");
}
