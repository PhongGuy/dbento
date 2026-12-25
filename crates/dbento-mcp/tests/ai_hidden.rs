//! MCP on a connection with hidden columns: every tool runs as the AI identity, the engine
//! refuses each read, and a failed check serves nothing.
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::common::{TestServer, text, unfence};
use crate::execute_wait::until;
use dbento_core::{
    Decision, GrantState, MemoryEnvTargets, Workspace, pin_env_target, pinned_env_uses,
};
use dbento_testkit::{
    MY_SECRET_VAR, MyDb, MyFlavor, PgDb, SECRET_VAR, mariadb_db, mysql_db, pg_db,
};
use rmcp::model::ServerResult;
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
    TestServer::start_with(&ai_toml(db, login), move |o| {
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

/// A workspace with `db` as `pg`, hiding `public.t.email` behind `login`.
fn ai_toml(db: &PgDb, login: &str) -> String {
    let extra = format!("[connections.pg.ai]\nuser = \"{login}\"\nhidden = [\"public.t.email\"]");
    format!("dbento = 1\n{}", db.connection_toml("pg", &extra))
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

/// The AI fixture of `flavor` (core `AiMy`'s grants), served as `my` hiding `<db>.t.email`.
async fn hidden_my(flavor: MyFlavor) -> (MyDb, String) {
    let db = match flavor {
        MyFlavor::Mysql => mysql_db().await,
        MyFlavor::Mariadb => mariadb_db().await,
    };
    let login = db.login("ai").await;
    let ai = format!("'{login}'@'%'");
    let grant = match flavor {
        MyFlavor::Mysql => format!("GRANT SELECT (id, name), REFERENCES (email) ON t TO {ai}"),
        MyFlavor::Mariadb => format!("GRANT REFERENCES (email) ON t TO {ai}"),
    };
    for sql in [
        "CREATE TABLE t(id INT PRIMARY KEY, name VARCHAR(20), email VARCHAR(50))",
        "INSERT INTO t VALUES (1, 'n1', 'alice@x.com')",
        &grant,
    ] {
        db.scalar(sql).await;
    }
    (db, login)
}

async fn serve_my(db: &MyDb, login: &str, ai: Option<String>) -> TestServer {
    let extra = format!(
        "[connections.my.ai]\nuser = \"{login}\"\nhidden = [\"{}.t.email\"]",
        db.database()
    );
    let toml = format!("dbento = 1\n{}", db.connection_toml("my", &extra));
    let main = db.password().to_owned();
    TestServer::start_with(&toml, move |o| {
        o.env_lookup(move |v| {
            if v == MY_SECRET_VAR {
                Some(main.clone())
            } else if v == "DBENTO_AI_PASSWORD_MY" {
                ai.clone()
            } else {
                None
            }
        })
    })
    .await
}

fn mq(sql: &str) -> Value {
    json!({"connection": "my", "sql": sql})
}

#[tokio::test]
async fn mysql_refuses_every_read_of_a_hidden_column_and_serves_the_rest() {
    let (db, login) = hidden_my(MyFlavor::Mysql).await;
    let server = serve_my(&db, &login, Some(db.login_password())).await;
    for sql in [
        "SELECT email FROM t",
        "SELECT * FROM t",
        "TABLE t",
        "SELECT id FROM t WHERE email LIKE 'a%'",
        "SELECT id FROM t ORDER BY email",
        "SELECT count(email) FROM t",
        "WITH c AS (SELECT email FROM t) SELECT count(*) FROM c WHERE email LIKE 'a%'",
        "SELECT upper(email) FROM t",
    ] {
        for tool in ["query", "explain"] {
            let e = server.err(tool, mq(sql)).await;
            assert!(!e.to_string().contains("alice"), "{tool} {sql}: {e}");
        }
        if sql != "TABLE t" {
            let e = server.err("query", mq(sql)).await;
            assert!(message(&e).contains("denied"), "{sql}: {e}");
        }
    }
    assert_eq!(
        server.ok("query", mq("SELECT count(*) FROM t")).await["rows"],
        json!([["1"]])
    );
    // MySQL prunes a CTE column the outer query never reads before checking privileges, so
    // this runs, yet it returns only what `count(*)` already does.
    let unread = "WITH c AS (SELECT email FROM t) SELECT count(*) FROM c";
    assert_eq!(server.ok("query", mq(unread)).await["rows"], json!([["1"]]));
    assert_eq!(
        server.ok("query", mq("SELECT id, name FROM t")).await["rows"],
        json!([["1", "n1"]])
    );
    assert_eq!(
        server.ok("query", mq("SELECT CURRENT_USER()")).await["rows"],
        json!([[format!("{login}@%")]])
    );
    // MySQL checks privileges when the write is prepared for classification, so the AI login
    // is refused before any approval is filed.
    let e = server
        .err("execute", mq("UPDATE t SET name = 'x' WHERE id = 1"))
        .await;
    let m = message(&e);
    assert!(m.contains("denied") && m.contains(&login), "{e}");
    assert_eq!(db.scalar("SELECT name FROM t").await.as_deref(), Some("n1"));
}

#[tokio::test]
async fn mysql_over_granted_or_without_the_ai_password_serves_nothing() {
    let (db, login) = hidden_my(MyFlavor::Mysql).await;
    let e = serve_my(&db, &login, None)
        .await
        .err("query", mq("SELECT 1"))
        .await;
    assert_eq!(e["code"], "secret", "{e}");
    assert!(message(&e).contains("DBENTO_AI_PASSWORD_MY"), "{e}");
    db.scalar(&format!("GRANT SELECT ON t TO '{login}'@'%'"))
        .await;
    let server = serve_my(&db, &login, Some(db.login_password())).await;
    for (tool, args) in [
        ("query", mq("SELECT 1")),
        ("list_schemas", json!({"connection": "my"})),
    ] {
        let e = server.err(tool, args).await;
        assert_eq!(e["code"], "ai_access", "{tool}: {e}");
        let m = message(&e);
        assert!(
            m.contains(&format!("{}.t.email", db.database())) && m.contains("REVOKE SELECT ON"),
            "{tool}: {m}"
        );
    }
}

#[tokio::test]
async fn mariadb_hides_the_whole_table_and_refuses_handler() {
    let (db, login) = hidden_my(MyFlavor::Mariadb).await;
    let server = serve_my(&db, &login, Some(db.login_password())).await;
    for sql in ["SELECT email FROM t", "SELECT id FROM t", "HANDLER t OPEN"] {
        let e = server.err("query", mq(sql)).await;
        assert!(!e.to_string().contains("alice"), "{sql}: {e}");
    }
    db.scalar(&format!("GRANT SELECT (id) ON t TO '{login}'@'%'"))
        .await;
    let e = server.err("query", mq("SELECT 1")).await;
    assert_eq!(e["code"], "ai_access", "{e}");
    assert!(message(&e).contains("HANDLER"), "{e}");
}

#[tokio::test]
async fn sql_server_mcp_runs_as_ai_user_and_the_server_refuses_the_column() {
    dbento_testkit::skip_without_mssql!();
    // The check scans every database on the server, so it gets a server of its own.
    let db = dbento_testkit::mssql_fresh().await;
    for sql in [
        "CREATE TABLE dbo.t (id int PRIMARY KEY, name nvarchar(20), email nvarchar(50))",
        "INSERT dbo.t VALUES (1, N'n1', N'alice@x.com')",
        "CREATE USER dbento_ai WITHOUT LOGIN",
        "GRANT SELECT ON dbo.t (id, name) TO dbento_ai",
        "DENY SELECT ON dbo.t (email) TO dbento_ai",
    ] {
        db.scalar(sql).await;
    }
    let extra =
        "tls = \"off\"\n[connections.ms.ai]\nuser = \"dbento_ai\"\nhidden = [\"dbo.t.email\"]";
    let server = TestServer::mssql(&db, extra).await;
    let ok = server
        .ok(
            "query",
            json!({"connection": "ms", "sql": "SELECT USER_NAME() AS u, name FROM dbo.t"}),
        )
        .await;
    assert!(ok.to_string().contains("dbento_ai"), "{ok}");
    let e = server
        .err(
            "query",
            json!({"connection": "ms", "sql": "SELECT email FROM dbo.t"}),
        )
        .await;
    assert!(!message(&e).is_empty(), "{e}");
    assert!(!e.to_string().contains("alice@x.com"), "{e}");
}

/// A write that stores the login it ran as.
const SIGNED: &str = "INSERT INTO log SELECT session_user::text";

/// As `hidden_pg`, with a second login `<db>_ai2` granted the same, and a table `log` that both
/// may only write to.
async fn two_logins() -> (PgDb, [String; 2]) {
    let (db, login) = hidden_pg().await;
    let other = db.role("ai2", "LOGIN").await;
    db.admin()
        .await
        .batch_execute(&format!(
            "CREATE TABLE log(who text); GRANT INSERT ON log TO \"{login}\", \"{other}\";
             GRANT USAGE ON SCHEMA public TO \"{other}\"; GRANT SELECT (id, name) ON t TO \"{other}\""
        ))
        .await
        .unwrap();
    (db, [login, other])
}

/// The logins that `SIGNED` ran as, or None when it never ran.
async fn signed(db: &PgDb) -> Option<String> {
    db.scalar("SELECT string_agg(who, ',') FROM log").await
}

/// The workspace text without the `ai` table, which closes it.
fn without_ai(text: &str) -> String {
    let at = text.find("[connections.pg.ai]").expect("an ai table");
    text[..at].to_owned()
}

fn edit_toml(server: &TestServer, edit: impl FnOnce(&str) -> String) {
    let toml = server.root().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    let edited = edit(&text);
    assert_ne!(edited, text, "the workspace is edited");
    std::fs::write(&toml, edited).unwrap();
}

fn grant(server: &TestServer, id: &str) -> PathBuf {
    server
        .approvals_dir()
        .join("grants")
        .join(format!("{id}.json"))
}

/// Requires `e` to say that the connection changed, with approval `id` still unspent.
fn assert_asks_again(server: &TestServer, e: &Value, id: &str) {
    assert_eq!(e["code"], "connection_changed", "{e}");
    assert!(message(e).contains("AI settings"), "{e}");
    assert_ne!(e["request_id"], id, "{e}");
    assert_eq!(server.approvals().pending().len(), 1, "it asks again");
    assert!(grant(server, id).exists(), "the grant is unspent: {e}");
}

/// Approves `SIGNED` for the first login, edits the workspace and calls it.
async fn approved_then(edit: impl FnOnce(&str, &[String; 2]) -> String) {
    let (db, logins) = two_logins().await;
    let password = db.password().to_owned();
    let env = move |v: &str| {
        [SECRET_VAR, "DBENTO_AI_PASSWORD_PG"]
            .contains(&v)
            .then(|| password.clone())
    };
    let targets = Arc::new(MemoryEnvTargets::new());
    let (lookup, record) = (env.clone(), Arc::clone(&targets));
    let server = TestServer::start_with(&ai_toml(&db, &logins[0]), move |o| {
        o.env_lookup(lookup).env_targets(record)
    })
    .await;
    let id = server.decided("pg", SIGNED, Decision::Approve).await;
    edit_toml(&server, |text| edit(text, &logins));
    // The user also confirms where the passwords go now, as `dbento secret pin` would, so only
    // the approval stands between the changed login and the write.
    let now = Workspace::open(server.root()).unwrap();
    for u in pinned_env_uses(now.declared("pg").unwrap(), None, &env) {
        pin_env_target(&*targets, &u.variable, &u.target).unwrap();
    }
    let answer = server.call("execute", q(SIGNED)).await;
    let ran_as = signed(&db).await;
    let approved = &logins[0];
    assert_eq!(ran_as, None, "approved to run as {approved}, ran as this");
    assert_asks_again(&server, &unfence(&text(&answer)).1["error"], &id);
}

#[tokio::test]
async fn postgres_an_approval_is_not_used_once_the_ai_login_is_removed() {
    approved_then(|text, _| without_ai(text)).await;
}

#[tokio::test]
async fn postgres_an_approval_is_not_used_by_another_ai_login() {
    approved_then(|text, [login, other]| {
        text.replace(&format!("\"{login}\""), &format!("\"{other}\""))
    })
    .await;
}

#[tokio::test]
async fn an_approval_is_not_used_once_fewer_columns_are_hidden() {
    let hidden = "hidden = [\"t.email\", \"t.name\"]";
    for fewer in ["hidden = [\"t.email\"]", "hidden = []"] {
        let server = TestServer::sqlite(LITE, &format!("[connections.lite.ai]\n{hidden}")).await;
        let sql = "INSERT INTO t(id) VALUES (2)";
        let id = server.decided("lite", sql, Decision::Approve).await;
        edit_toml(&server, |text| text.replace(hidden, fewer));
        let answer = server.call("execute", lq(sql)).await;
        let rows = server.count("SELECT count(*) FROM t");
        assert_eq!(rows, 1, "it ran with only {fewer}");
        assert_asks_again(&server, &unfence(&text(&answer)).1["error"], &id);
    }
}

#[tokio::test]
async fn postgres_an_ai_login_removed_after_the_claim_is_sent_nothing() {
    let (db, [login, _]) = two_logins().await;
    // The password is looked up after the claim, which takes the grant's file away.
    let files = Arc::new(Mutex::new(None::<[PathBuf; 2]>));
    let (armed, password) = (Arc::clone(&files), db.password().to_owned());
    let server = TestServer::start_with(&ai_toml(&db, &login), move |o| {
        o.approval_wait(Duration::from_secs(30))
            .approval_poll(Duration::from_millis(20))
            .env_lookup(move |v| {
                let mut files = armed.lock().unwrap();
                if let Some([_, toml]) = files.take_if(|[grant, _]| !grant.exists()) {
                    let text = std::fs::read_to_string(&toml).unwrap();
                    std::fs::write(&toml, without_ai(&text)).unwrap();
                }
                [SECRET_VAR, "DBENTO_AI_PASSWORD_PG"]
                    .contains(&v)
                    .then(|| password.clone())
            })
    })
    .await;
    let call = server.start_call("execute", q(SIGNED)).await;
    let store = server.approvals();
    until("the filing", || store.pending().len() == 1).await;
    let id = store.pending()[0].id().to_owned();
    {
        // Held over the decision, so no connect finds the grant not made yet and calls it claimed.
        let mut files = files.lock().unwrap();
        store.decide(&id, Decision::Approve).unwrap();
        *files = Some([grant(&server, &id), server.root().join("dbento.toml")]);
    }
    let answer = tokio::time::timeout(Duration::from_secs(60), call.await_response())
        .await
        .expect("an answer");
    let Ok(ServerResult::CallToolResult(r)) = answer else {
        panic!("not a tool result: {answer:?}");
    };
    assert!(files.lock().unwrap().is_none(), "the workspace was edited");
    assert_eq!(signed(&db).await, None, "it ran");
    let e = unfence(&text(&r)).1["error"].clone();
    assert_eq!(e["code"], "not_run", "{e}");
    assert!(message(&e).contains("is spent"), "{e}");
    assert_eq!(store.grant_state(&id), GrantState::NotRun);
}
