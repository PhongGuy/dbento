//! `execute` on Postgres: classification in a read-only session, then approval.
use std::time::Duration;

use crate::common::proxy::HoldProxy;
use crate::common::{TestServer, text, unfence};
use dbento_core::{Decision, GrantState, History, HistoryFilter, HistoryOutcome};
use dbento_testkit::{PgClient, PgDb, pg_db};
use rmcp::RoleClient;
use rmcp::model::ServerResult;
use rmcp::service::RequestHandle;
use serde_json::{Value, json};

#[tokio::test]
async fn postgres_refuses_transaction_control_and_reads_and_files_writes() {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(a int)")
        .await
        .unwrap();
    let server = TestServer::postgres(&db, "").await;
    for (sql, code) in [
        ("BEGIN", "transaction_control"),
        ("SET TRANSACTION READ WRITE", "transaction_control"),
        ("SELECT 1", "not_a_write"),
        ("INSERT INTO nope VALUES (1)", "database"),
        ("CREATE TABLE u(a int)", "approval_required"),
        (
            "WITH d AS (DELETE FROM t RETURNING a) SELECT * FROM d",
            "approval_required",
        ),
    ] {
        let e = server
            .err("execute", json!({"connection": "pg", "sql": sql}))
            .await;
        assert_eq!(e["code"], code, "{sql}: {e}");
    }
    assert_eq!(server.approvals().pending().len(), 2);
    assert_eq!(
        db.scalar("SELECT count(*) FROM pg_tables WHERE tablename = 'u'")
            .await
            .as_deref(),
        Some("0")
    );
}

/// Polls `sql` on `db` until it answers `want`, for up to 5 s.
async fn until(db: &PgDb, sql: &str, want: &str) -> bool {
    for _ in 0..50 {
        if db.scalar(sql).await.as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn postgres_runs_an_approved_update_outside_any_read_only_transaction() {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1), (2)")
        .await
        .unwrap();
    let server = TestServer::postgres(&db, "").await;
    let sql = "UPDATE t SET a = a + 10 WHERE a = 1";
    server.decided("pg", sql, Decision::Approve).await;
    let out = server
        .ok("execute", json!({"connection": "pg", "sql": sql}))
        .await;
    assert_eq!(out["rows_affected"], 1, "{out}");
    assert_eq!(
        db.scalar("SELECT count(*) FROM t WHERE a = 11")
            .await
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn a_client_cancel_stops_an_approved_statement_in_the_database() {
    let db = pg_db().await;
    db.admin()
        .await
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let server = TestServer::postgres(&db, "").await;
    let sql = "UPDATE t SET a = (SELECT 2 FROM pg_sleep(60))";
    let id = server.decided("pg", sql, Decision::Approve).await;
    let backends = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE query = '{}' AND datname = '{}'",
        sql.replace('\'', "''"),
        db.database()
    );
    // Only the run sleeps: the classification's Parse also shows the text as active, and a
    // cancel there ends the call before anything runs. A lock holds that Parse visible.
    let active = format!("{backends} AND state = 'active' AND wait_event = 'PgSleep'");
    let locker = db.admin().await;
    locker
        .batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let handle = server
        .start_call("execute", json!({"connection": "pg", "sql": sql}))
        .await;
    let blocked = format!("{backends} AND wait_event_type = 'Lock'");
    assert!(
        until(&db, &blocked, "1").await,
        "the classification never waited"
    );
    let early = db.scalar(&active).await;
    locker.batch_execute("COMMIT").await.unwrap();
    assert_eq!(early.as_deref(), Some("0"), "a parse read as the run");
    assert!(until(&db, &active, "1").await, "the update never started");
    handle.cancel(None).await.expect("cancel sent");
    assert!(
        until(&db, &active, "0").await,
        "the update still runs after the cancel"
    );
    assert_eq!(db.scalar("SELECT a FROM t").await.as_deref(), Some("1"));
    let mut recorded = false;
    for _ in 0..50 {
        let entries = History::open(&server.history_file())
            .unwrap()
            .recent(&HistoryFilter::default(), 10);
        if entries
            .iter()
            .any(|e| e.sql() == sql && *e.outcome() == HistoryOutcome::Cancelled)
        {
            recorded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(recorded, "no Cancelled history entry");
    // Postgres undoes a cancelled update whole, so the record says that it failed.
    assert_eq!(server.approvals().grant_state(&id), GrantState::Failed);
}

/// The value cannot be decoded, but the server goes on and commits the row it belongs to.
#[tokio::test]
async fn a_write_that_returns_undecodable_text_leaves_its_grant_unknown() {
    let db = pg_db().await;
    let setup = "CREATE TABLE t(a int)";
    db.admin().await.batch_execute(setup).await.unwrap();
    let server = TestServer::postgres(&db, "").await;
    let sql = "INSERT INTO t VALUES (1) \
               RETURNING set_config('client_encoding', 'LATIN1', false), chr(230)";
    let id = server.decided("pg", sql, Decision::Approve).await;
    let e = server
        .err("execute", json!({"connection": "pg", "sql": sql}))
        .await;
    assert!(until(&db, "SELECT count(*) FROM t", "1").await, "{e}");
    assert_eq!(server.approvals().grant_state(&id), GrantState::Started);
    assert_eq!(e["code"], "unreadable", "{e}");
    let answer = e["message"].as_str().unwrap();
    assert_eq!(answer.matches("may or may not").count(), 1, "{answer}");
    let HistoryOutcome::Failed { message } = server.recorded(sql).await else {
        panic!("recorded as a success");
    };
    assert_eq!(message.matches("may or may not").count(), 1, "{message}");
}

/// The commit is in the database and its answer on the way when the client cancels, so the
/// records must say the write ran, and running it again takes a new approval.
#[tokio::test]
async fn a_cancel_after_the_commit_records_the_write_as_ran() {
    let db = pg_db().await;
    let locker = db.admin().await;
    locker
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    locker
        .batch_execute("BEGIN; SELECT a FROM t FOR UPDATE")
        .await
        .unwrap();
    let proxy = HoldProxy::start(db.host(), db.port()).await;
    let server = TestServer::postgres_through(&db, proxy.port).await;
    let sql = "UPDATE t SET a = 2 WHERE a = 1";
    let id = server.decided("pg", sql, Decision::Approve).await;
    let handle = server
        .start_call("execute", json!({"connection": "pg", "sql": sql}))
        .await;
    // The row lock stops only the run, so its answer is the first thing the hold can catch.
    let blocked = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE query = '{sql}' AND datname = '{}' \
         AND wait_event_type = 'Lock'",
        db.database()
    );
    assert!(until(&db, &blocked, "1").await, "the update never started");
    proxy.hold();
    locker.batch_execute("COMMIT").await.unwrap();
    assert!(
        until(&db, "SELECT a FROM t", "2").await,
        "the update never committed"
    );
    handle.cancel(None).await.expect("cancel sent");
    proxy.cancel_passed().await;
    proxy.release();
    assert_eq!(
        server.recorded(sql).await,
        HistoryOutcome::Ok {
            rows: 0,
            truncated: false,
            rows_affected: Some(1)
        }
    );
    assert_eq!(server.approvals().grant_state(&id), GrantState::Ran);
    let e = server
        .err("execute", json!({"connection": "pg", "sql": sql}))
        .await;
    assert_eq!(e["code"], "approval_required", "the grant was used up: {e}");
}

/// The procedure keeps the row it committed before it raised, so the error does not undo the call.
#[tokio::test]
async fn an_error_after_a_procedure_committed_leaves_the_grant_unknown() {
    let db = pg_db().await;
    let setup = "CREATE TABLE t(a int PRIMARY KEY); \
                 CREATE PROCEDURE p() LANGUAGE plpgsql AS $$ BEGIN \
                 INSERT INTO t VALUES (1); COMMIT; RAISE EXCEPTION 'stopped half way'; END $$";
    db.admin().await.batch_execute(setup).await.unwrap();
    let server = TestServer::postgres(&db, "").await;
    let failed = async |sql: &str| {
        let id = server.decided("pg", sql, Decision::Approve).await;
        let e = server
            .err("execute", json!({"connection": "pg", "sql": sql}))
            .await;
        assert_eq!(e["code"], "database", "{e}");
        let HistoryOutcome::Failed { message } = server.recorded(sql).await else {
            panic!("{sql} is recorded as a success");
        };
        let answer = e["message"].as_str().unwrap().to_owned();
        (server.approvals().grant_state(&id), answer, message)
    };

    let (state, answer, recorded) = failed("CALL p()").await;
    assert_eq!(
        db.scalar("SELECT count(*) FROM t").await.as_deref(),
        Some("1")
    );
    assert_eq!(state, GrantState::Started);
    for text in [answer, recorded] {
        assert!(text.contains("stopped half way"), "{text}");
        assert_eq!(text.matches("may or may not").count(), 1, "{text}");
        assert_eq!(text.matches("so check before").count(), 1, "{text}");
    }

    // These run in one transaction, which their error undoes.
    for sql in [
        "INSERT INTO t VALUES (2), (1)",
        "GRANT SELECT ON t TO nobody_here",
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT missing'",
    ] {
        let (state, answer, recorded) = failed(sql).await;
        assert_eq!(state, GrantState::Failed, "{sql}: {answer}");
        assert!(!answer.contains("may or may not"), "{sql}: {answer}");
        assert!(!recorded.contains("may or may not"), "{sql}: {recorded}");
    }
}

const HELD: &str = "UPDATE t SET a = 2 WHERE a = 1";

/// An approved run of `HELD` whose prepare waits on a lock of the table `t`, which holds 1.
struct HeldPrepare {
    db: PgDb,
    /// Holds the lock in an open transaction.
    locker: PgClient,
    server: TestServer,
    call: RequestHandle<RoleClient>,
    /// The approved request.
    id: String,
}

async fn hold_prepare() -> HeldPrepare {
    let db = pg_db().await;
    let locker = db.admin().await;
    locker
        .batch_execute("CREATE TABLE t(a int); INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    let server = TestServer::postgres_with(&db, "", |o| {
        o.approval_wait(Duration::from_secs(30))
            .approval_poll(Duration::from_millis(20))
    })
    .await;
    let call = server
        .start_call("execute", json!({"connection": "pg", "sql": HELD}))
        .await;
    let filed = async {
        while server.approvals().pending().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        server.approvals().pending()[0].id().to_owned()
    };
    let id = tokio::time::timeout(Duration::from_secs(20), filed)
        .await
        .expect("the call files a request");
    // The classification is over once the request is filed, so only the run's prepare meets this.
    locker
        .batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    server.approvals().decide(&id, Decision::Approve).unwrap();
    let blocked = format!(
        "SELECT count(*) FROM pg_stat_activity WHERE query = '{HELD}' AND datname = '{}' \
         AND wait_event_type = 'Lock'",
        db.database()
    );
    assert!(until(&db, &blocked, "1").await, "the prepare never waited");
    HeldPrepare {
        db,
        locker,
        server,
        call,
        id,
    }
}

/// How the history says each run of `HELD` ended.
fn runs_recorded(server: &TestServer) -> Vec<HistoryOutcome> {
    History::open(&server.history_file())
        .unwrap()
        .recent(&HistoryFilter::default(), 10)
        .iter()
        .filter(|e| e.sql() == HELD)
        .map(|e| e.outcome().clone())
        .collect()
}

/// Rewrites dbento.toml with `edit` while the prepare is held, then lets it finish. Gives the
/// call's message.
async fn changed_while_prepared(edit: impl FnOnce(String) -> String) -> String {
    let HeldPrepare {
        db,
        locker,
        server,
        call,
        id,
    } = hold_prepare().await;
    let toml = server.root().join("dbento.toml");
    let text = std::fs::read_to_string(&toml).unwrap();
    std::fs::write(&toml, edit(text)).unwrap();
    locker.batch_execute("COMMIT").await.unwrap();
    let e = finish(call).await;
    assert_eq!(
        db.scalar("SELECT a FROM t").await.as_deref(),
        Some("1"),
        "the write ran"
    );
    let e = e.expect_err("the write is refused");
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["request_id"], id.as_str(), "{e}");
    assert_eq!(
        server.approvals().grant_state(&id),
        GrantState::NotRun,
        "it is recorded so"
    );
    let message = e["message"].as_str().unwrap().to_owned();
    assert!(message.contains("is spent"), "{message}");
    message
}

#[tokio::test]
async fn a_cancel_while_the_statement_is_prepared_is_recorded_as_not_run() {
    let held = hold_prepare().await;
    held.call.cancel(None).await.expect("cancel sent");
    let outcome = held.server.recorded(HELD).await;
    assert_eq!(outcome, HistoryOutcome::Cancelled);
    assert_eq!(
        held.server.approvals().grant_state(&held.id),
        GrantState::NotRun
    );
    held.locker.batch_execute("COMMIT").await.unwrap();
    let left = held.db.scalar("SELECT a FROM t").await;
    assert_eq!(left.as_deref(), Some("1"), "the write ran");
    assert_eq!(runs_recorded(&held.server).len(), 1);
}

#[tokio::test]
async fn a_table_dropped_while_the_statement_is_prepared_leaves_it_not_run() {
    let held = hold_prepare().await;
    held.locker
        .batch_execute("DROP TABLE t; COMMIT")
        .await
        .unwrap();
    let e = finish(held.call).await.expect_err("the table is gone");
    assert_eq!(e["code"], "not_run", "{e}");
    assert_eq!(e["sqlstate"], "42P01", "{e}");
    assert_eq!(e["request_id"], held.id.as_str(), "{e}");
    let message = e["message"].as_str().unwrap();
    assert!(
        message.starts_with("the statement was not sent, so nothing ran, and approval request "),
        "{message}"
    );
    assert!(!message.contains("retry"), "{message}");
    assert_eq!(
        held.server.approvals().grant_state(&held.id),
        GrantState::NotRun
    );
    let [HistoryOutcome::Failed { message: recorded }] = &runs_recorded(&held.server)[..] else {
        panic!("{:?}", runs_recorded(&held.server));
    };
    assert_eq!(recorded, "relation \"t\" does not exist");
    assert!(message.ends_with(recorded.as_str()), "{message}");
    // The same text no longer prepares, so the user is not asked about it again.
    let again = held
        .server
        .err("execute", json!({"connection": "pg", "sql": HELD}))
        .await;
    assert_eq!(again["code"], "database", "{again}");
    assert!(held.server.approvals().pending().is_empty());
}

/// What a started call answered: its result, or its error.
async fn finish(call: RequestHandle<RoleClient>) -> Result<Value, Value> {
    let answer = tokio::time::timeout(Duration::from_secs(60), call.await_response())
        .await
        .expect("the call ends");
    let Ok(ServerResult::CallToolResult(r)) = answer else {
        panic!("not a tool result: {answer:?}");
    };
    let body = unfence(&text(&r)).1;
    if r.is_error == Some(true) {
        Err(body["error"].clone())
    } else {
        Ok(body)
    }
}

#[tokio::test]
async fn a_connection_made_read_only_while_the_statement_is_prepared_is_sent_nothing() {
    let message = changed_while_prepared(|t| format!("{t}\nread_only = true\n")).await;
    assert!(message.contains("is read-only"), "{message}");
    assert!(!message.contains("retry"), "{message}");
}

#[tokio::test]
async fn a_target_changed_while_the_statement_is_prepared_is_sent_nothing() {
    let message = changed_while_prepared(|t| format!("{t}\nstatement_timeout = \"25s\"\n")).await;
    assert!(message.contains("changed"), "{message}");
}

#[tokio::test]
async fn a_connection_removed_while_the_statement_is_prepared_advises_no_retry() {
    let message = changed_while_prepared(|_| "dbento = 1\n".to_owned()).await;
    assert!(
        message.starts_with("the statement was not sent, so nothing ran, and approval request "),
        "{message}"
    );
    assert!(message.contains("no connection named"), "{message}");
    assert!(message.contains("call list_connections"), "{message}");
    assert!(!message.contains("retry"), "{message}");
}

#[tokio::test]
async fn postgres_refuses_a_temporary_object_and_asks_for_one_that_a_query_fills() {
    let db = pg_db().await;
    let server = TestServer::postgres(&db, "").await;
    for (sql, what) in [
        ("CREATE TEMP TABLE x(a int)", "CREATE TEMP TABLE"),
        ("CREATE TEMP VIEW v AS SELECT 1 AS a", "CREATE TEMP VIEW"),
        ("CREATE TEMP SEQUENCE s", "CREATE TEMP SEQUENCE"),
    ] {
        crate::query::assert_only_temporary(&server, "pg", sql, what).await;
    }
    for sql in [
        "CREATE TEMP TABLE x AS SELECT 1 AS a",
        "SELECT 1 AS a INTO TEMP x",
    ] {
        let e = server
            .err("execute", json!({"connection": "pg", "sql": sql}))
            .await;
        assert_eq!(e["code"], "approval_required", "{sql}: {e}");
    }
    assert_eq!(server.approvals().pending().len(), 2);
}
