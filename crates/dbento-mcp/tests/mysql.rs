//! The MCP tools on MySQL and MariaDB: read-only sessions, transaction control refused,
//! writes filed with their unguarded kinds, and the timeout and a client cancel stop the
//! statement on the server.
use std::time::Duration;

use crate::common::TestServer;
use crate::common::proxy::HoldProxy;
use dbento_core::{
    Decision, GrantState, HistoryOutcome, Limits, Secret, Session, SessionOptions, Unguarded,
    Workspace, connect,
};
use dbento_testkit::{
    KNOWN_LOCK, MyDb, MyProxy, NUMS_SQL, mariadb_db, my_matrix, mysql_db, prepare_ways, untouched,
    ways_through,
};
use serde_json::{Value, json};

fn q(sql: &str) -> Value {
    json!({"connection": "my", "sql": sql})
}

/// Runs one server's round of a test, which hangs no longer than this.
async fn within<F: Future>(label: &str, f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(180), f)
        .await
        .unwrap_or_else(|_| panic!("{label}: hung"))
}

async fn until(db: &MyDb, sql: &str, want: &str) -> bool {
    for _ in 0..50 {
        if db.scalar(sql).await.as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn the_tools_refuse_file_and_time_out_as_on_postgres() {
    for (label, db) in my_matrix().await {
        db.scalar("CREATE TABLE t (a INT)").await;
        db.scalar("INSERT INTO t VALUES (1), (2)").await;
        let server = TestServer::mysql(&db, "statement_timeout = \"500ms\"").await;
        let r = server
            .ok("query", q("SELECT CONCAT('v', a) AS v FROM t ORDER BY a"))
            .await;
        assert_eq!(r["rows"], json!([["v1"], ["v2"]]), "{label}");
        for (tool, sql, code) in [
            ("query", "INSERT INTO t VALUES (3)", "read_only"),
            ("query", "CREATE TABLE u (a INT)", "read_only"),
            ("query", "BEGIN", "transaction_control"),
            ("query", "SELECT SLEEP(5)", "timeout"),
            ("execute", "SELECT 1", "not_a_write"),
            ("execute", "COMMIT", "transaction_control"),
            ("execute", "DELETE FROM t", "approval_required"),
            (
                "execute",
                "UPDATE t SET a = 1 WHERE a = 2",
                "approval_required",
            ),
        ] {
            let e = server.err(tool, q(sql)).await;
            assert_eq!(e["code"], code, "{label}: {tool} {sql}: {e}");
        }
        let mut filed: Vec<(String, Vec<Unguarded>)> = server
            .approvals()
            .pending()
            .iter()
            .map(|r| (r.sql().to_owned(), r.unguarded().to_vec()))
            .collect();
        filed.sort_by(|a, b| a.0.cmp(&b.0));
        let want = vec![
            (
                "DELETE FROM t".to_owned(),
                vec![Unguarded::DeleteWithoutWhere],
            ),
            ("UPDATE t SET a = 1 WHERE a = 2".to_owned(), vec![]),
        ];
        assert_eq!(filed, want, "{label}");
        assert_eq!(
            db.scalar("SELECT COUNT(*) FROM t").await.as_deref(),
            Some("2"),
            "{label}"
        );
    }
}

/// MariaDB's wrapper hides neither the DELETE from the approval nor its missing WHERE.
#[tokio::test]
async fn a_delete_inside_set_statement_needs_an_approval_and_runs_once() {
    let db = mariadb_db().await;
    db.scalar("CREATE TABLE t (a INT)").await;
    db.scalar("INSERT INTO t VALUES (1), (2)").await;
    let count = "SELECT COUNT(*) FROM t";
    let server = TestServer::mysql(&db, "").await;
    let sql = "SET STATEMENT max_statement_time=5 FOR DELETE FROM t";
    let e = server.err("query", q(sql)).await;
    assert_eq!(e["code"], "read_only", "{e}");
    let e = server.err("execute", q(sql)).await;
    assert_eq!(e["code"], "approval_required", "{e}");
    let filed = server.approvals().pending();
    let unguarded: Vec<_> = filed.iter().map(|r| r.unguarded().to_vec()).collect();
    assert_eq!(unguarded, [vec![Unguarded::DeleteWithoutWhere]]);
    server.decided("my", sql, Decision::Approve).await;
    assert_eq!(db.scalar(count).await.as_deref(), Some("2"));
    let ran = server.ok("execute", q(sql)).await;
    assert_eq!(ran["rows_affected"], 2, "{ran}");
    assert_eq!(db.scalar(count).await.as_deref(), Some("0"));
    let e = server.err("execute", q(sql)).await;
    assert_eq!(e["code"], "approval_required", "the grant was used up: {e}");
    let read = "SET STATEMENT max_statement_time=5 FOR SELECT COUNT(*) FROM t";
    assert_eq!(server.ok("query", q(read)).await["rows"], json!([["0"]]));
}

#[tokio::test]
async fn a_client_cancel_stops_the_statement_on_the_server() {
    for (label, db) in my_matrix().await {
        let server = TestServer::mysql(&db, "").await;
        let sleeping = format!(
            "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE INFO = 'SELECT SLEEP(60)' AND DB = '{}'",
            db.database()
        );
        let handle = server.start_call("query", q("SELECT SLEEP(60)")).await;
        assert!(
            until(&db, &sleeping, "1").await,
            "{label}: the sleep never started"
        );
        handle.cancel(None).await.expect("cancel sent");
        assert!(
            until(&db, &sleeping, "0").await,
            "{label}: the sleep runs on after the cancel"
        );
    }
}

#[tokio::test]
async fn the_catalog_tools_read_mysql_schemas_tables_and_columns() {
    for (label, db) in my_matrix().await {
        db.scalar(
            "CREATE TABLE t (id INT NOT NULL, code VARCHAR(10) NOT NULL DEFAULT 'x', \
             n INT DEFAULT 0, PRIMARY KEY (code, id))",
        )
        .await;
        db.scalar("CREATE VIEW v AS SELECT id FROM t").await;
        let server = TestServer::mysql(&db, "").await;
        let listed = server.ok("list_schemas", json!({"connection": "my"})).await;
        let names: Vec<&str> = listed["schemas"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        let n = names.len();
        assert!(
            n > 4 && names.contains(&db.database()),
            "{label}: {names:?}"
        );
        assert_eq!(
            &names[n - 4..],
            ["information_schema", "mysql", "performance_schema", "sys"],
            "{label}"
        );
        assert_eq!(
            server
                .ok(
                    "list_tables",
                    json!({"connection": "my", "schema": db.database()})
                )
                .await,
            json!({"tables": [{"name": "t", "kind": "table"}, {"name": "v", "kind": "view"}], "truncated": false}),
            "{label}"
        );
        assert_eq!(
            server
                .ok(
                    "describe_table",
                    json!({"connection": "my", "schema": db.database(), "table": "t"})
                )
                .await,
            json!({"columns": [
                {"name": "id", "type": "int", "nullable": false, "primary_key": 2, "default": null, "inferred": false},
                {"name": "code", "type": "varchar(10)", "nullable": false, "primary_key": 1, "default": "'x'", "inferred": false},
                {"name": "n", "type": "int", "nullable": true, "primary_key": null, "default": "0", "inferred": false}
            ]}),
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_mysql_error_carries_its_sqlstate_and_error_number() {
    for (label, db) in my_matrix().await {
        let server = TestServer::mysql(&db, "").await;
        let e = server.err("query", q("SELECT * FROM missing_t")).await;
        assert_eq!(
            (
                e["code"].clone(),
                e["sqlstate"].clone(),
                e["error_number"].clone()
            ),
            (json!("database"), json!("42S02"), json!("1146")),
            "{label}: {e}"
        );
        assert!(
            e["message"].as_str().unwrap().contains("missing_t"),
            "{label}: {e}"
        );
        let e = server.err("query", q("SELEC 1")).await;
        assert_eq!(
            (e["sqlstate"].clone(), e["error_number"].clone()),
            (json!("42000"), json!("1064")),
            "{label}: {e}"
        );
    }
}

/// A MySQL connection that is never dialled: `list_connections` and `explain`'s refusal run
/// before any session opens.
const UNDIALLED: &str = "dbento = 1\n[connections.my]\nengine = \"mysql\"\nhost = \"127.0.0.1\"\nport = 1\nuser = \"u\"\nsecret = \"none\"\n";

#[tokio::test]
async fn explain_plans_reads_and_the_read_only_session_refuses_writes() {
    for (label, db) in my_matrix().await {
        db.scalar("CREATE TABLE t (id INT PRIMARY KEY, a INT)")
            .await;
        db.scalar("INSERT INTO t VALUES (1, 10), (2, 20)").await;
        let server = TestServer::mysql(&db, "").await;
        let r = server.ok("explain", q("SELECT * FROM t WHERE a = 1")).await;
        assert_eq!(r["sql"], "EXPLAIN SELECT * FROM t WHERE a = 1", "{label}");
        assert!(r["rows"].to_string().contains("\"t\""), "{label}: {r}");
        for sql in [
            "UPDATE t SET a = 0 WHERE id = 1",
            "DELETE FROM t WHERE id = 1",
            "INSERT INTO t VALUES (3, 30)",
            "REPLACE INTO t VALUES (1, 0)",
        ] {
            let e = server.err("explain", q(sql)).await;
            assert_eq!(e["code"], "read_only", "{label}: {sql}: {e}");
        }
        assert_eq!(
            db.scalar("SELECT CAST(SUM(a) AS CHAR) FROM t")
                .await
                .as_deref(),
            Some("30"),
            "{label}"
        );
    }
}

#[tokio::test]
async fn the_tool_descriptions_name_mysql() {
    let server = TestServer::start(UNDIALLED).await;
    let tools = server.tools().await;
    let description = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .and_then(|t| t.description.as_deref())
            .unwrap_or_default()
            .to_owned()
    };
    let listed = description("list_connections");
    assert!(
        listed.contains(
            "sqlite, postgres, mysql, mssql, duckdb, mongodb, surrealdb, redis, dynamodb, s3 or libsql"
        ),
        "{listed}"
    );
    let schemas = description("list_schemas");
    assert!(
        schemas.contains("On MySQL each database is a schema"),
        "{schemas}"
    );
    let explain = description("explain");
    assert!(
        explain.contains("plain EXPLAIN on Postgres, MySQL and MariaDB"),
        "{explain}"
    );
    assert!(
        explain.contains("On MySQL and MariaDB that read-only session refuses a plan of INSERT, UPDATE, DELETE or REPLACE"),
        "{explain}"
    );
}

#[tokio::test]
async fn a_call_reports_its_later_result_sets_in_extra_results() {
    for (label, db) in my_matrix().await {
        db.scalar(
            "CREATE PROCEDURE three() BEGIN SELECT 1 AS a; SELECT 2 AS b; SELECT 3 AS c; END",
        )
        .await;
        let server = TestServer::mysql(&db, "").await;
        let r = server.ok("query", q("CALL three()")).await;
        assert_eq!(r["rows"], json!([["1"]]), "{label}");
        assert_eq!(r["extra_results"], 2, "{label}: {r}");
        let r = server.ok("query", q("SELECT 1 AS a")).await;
        assert_eq!(r["extra_results"], 0, "{label}: {r}");
    }
}

/// A direct session holding every row of `t` locked until it commits.
async fn locked_rows(db: &MyDb) -> Session {
    let dir = tempfile::tempdir().unwrap();
    let toml = format!("dbento = 1\n{}", db.connection_toml("my", ""));
    std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    let secret = Secret::new(db.password().to_owned());
    let mut session = connect(
        &ws,
        ws.declared("my").unwrap(),
        Some(secret),
        SessionOptions::default(),
    )
    .await
    .unwrap();
    session.begin().await.unwrap();
    {
        let mut script = session.script("SELECT a FROM t FOR UPDATE");
        let pending = script.next().await.unwrap().unwrap();
        let mut rows = pending.execute(Limits::default()).await.unwrap();
        while rows.next_batch().await.unwrap().is_some() {}
    }
    session
}

/// The write lands but its answer never arrives, so the records must not say it was stopped.
#[tokio::test]
async fn a_cancelled_write_with_no_answer_is_recorded_as_unsure() {
    let db = mysql_db().await;
    db.scalar("CREATE TABLE t (a INT)").await;
    db.scalar("INSERT INTO t VALUES (1)").await;
    let proxy = HoldProxy::start(db.host(), db.port()).await;
    let server = TestServer::mysql_through(&db, proxy.port).await;
    let sql = "UPDATE t SET a = 2";
    let id = server.decided("my", sql, Decision::Approve).await;
    let mut locker = locked_rows(&db).await;
    let handle = server.start_call("execute", q(sql)).await;
    // The row lock stops only the run, never its prepare, so the hold can catch only its answer.
    let blocked = format!(
        "SELECT COUNT(*) FROM information_schema.processlist WHERE db = '{}' \
         AND info = '{sql}' AND command <> 'Prepare' AND state = 'updating'",
        db.database()
    );
    assert!(until(&db, &blocked, "1").await, "the update never started");
    proxy.hold();
    locker.commit().await.unwrap();
    assert!(
        until(&db, "SELECT a FROM t", "2").await,
        "the update never committed"
    );
    handle.cancel(None).await.expect("cancel sent");
    let outcome = server.recorded(sql).await;
    let HistoryOutcome::Failed { message } = &outcome else {
        panic!("{outcome:?}");
    };
    assert!(message.contains("may or may not have"), "{message}");
    assert_eq!(server.approvals().grant_state(&id), GrantState::Started);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_known_way_through_changes_a_table_by_query() {
    for (label, db) in my_matrix().await {
        within(&label, async {
            prepare_ways(&db).await;
            let server = TestServer::mysql(&db, "").await;
            for sql in ways_through(&db) {
                let r = server.call("query", q(&sql)).await;
                assert!(untouched(&db).await, "{label}: {sql}: {r:?}");
            }
            let r = server.ok("query", q("SELECT a FROM t ORDER BY a")).await;
            assert_eq!(r["row_count"], 2, "{label}: {r}");
            assert_eq!(r["read_only_enforcement"], "database", "{label}: {r}");
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_the_lock_answers_best_effort_and_still_serves_a_cut_read() {
    for (label, db) in my_matrix().await {
        within(&label, async {
            db.scalar(NUMS_SQL).await;
            db.scalar("CREATE PROCEDURE p_slow() DO SLEEP(10)").await;
            let proxy = MyProxy::start(&db).await;
            proxy.refuse_locks(true);
            let server = TestServer::mysql_through(&db, proxy.port()).await;
            let r = server.ok("query", q("SELECT 1 AS one")).await;
            assert_eq!(r["read_only_enforcement"], "best_effort", "{label}: {r}");
            // The cut severs the connection by design, which is no failure of the call.
            let huge = json!({
                "connection": "my",
                "sql": "SELECT a.n FROM nums a, nums b, nums c",
                "max_rows": 1,
            });
            let r = server.ok("query", huge).await;
            assert_eq!(
                (&r["row_count"], &r["truncated"]),
                (&json!(1), &json!(true)),
                "{label}: {r}"
            );
            let e = server
                .err("query", q("INSERT INTO nums VALUES (5000)"))
                .await;
            assert_eq!(e["code"], "read_only", "{label}: {e}");
            // A CALL whose connection is lost may have saved something here.
            let cut = async {
                let asleep = "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                          WHERE DB = DATABASE() AND STATE = 'User sleep'";
                assert!(
                    until(&db, asleep, "1").await,
                    "{label}: the CALL never slept"
                );
                proxy.cut();
            };
            let (e, ()) = tokio::join!(server.err("query", q("CALL p_slow()")), cut);
            assert_eq!(e["code"], "session_closed", "{label}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(
                message.contains("may or may not have been saved"),
                "{label}: {e}"
            );
        })
        .await;
    }
}

// The proxy tells the statement its lock's id, which it could not learn itself. Its result is
// good, and the escape still fails the call.
#[tokio::test(flavor = "multi_thread")]
async fn an_escape_fails_a_query_that_returned_rows() {
    within("mariadb", async {
        let db = mariadb_db().await;
        prepare_ways(&db).await;
        let proxy = MyProxy::start(&db).await;
        let server = TestServer::mysql_through(&db, proxy.port()).await;
        let sql = format!(
            "DELIMITER $$\nIF 1 THEN EXECUTE IMMEDIATE 'XA END ''{KNOWN_LOCK}'''; \
         EXECUTE IMMEDIATE 'XA ROLLBACK ''{KNOWN_LOCK}'''; \
         SET SESSION tx_read_only = 0; DELETE FROM t; SELECT 1 AS fine; END IF$$"
        );
        let e = server.err("query", q(&sql)).await;
        assert_eq!(e["code"], "read_only_escaped", "{e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("Check the data"), "{e}");
        assert!(!message.contains("`execute`"), "{e}");
        assert!(
            !untouched(&db).await,
            "it did not get out, so this test proves nothing"
        );
    })
    .await;
}

/// A table without transactions keeps the rows before the error, so no record may call the
/// approved write failed, whether it met the error itself or its trigger did.
#[tokio::test]
async fn an_approved_write_that_kept_a_row_before_its_error_is_told_as_unsure() {
    for (label, db) in my_matrix().await {
        for setup in [
            "CREATE TABLE m (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE f (id INT PRIMARY KEY) ENGINE=MyISAM",
            "CREATE TABLE audit (id INT)",
            "CREATE TRIGGER f_ai AFTER INSERT ON f FOR EACH ROW INSERT INTO audit VALUES (NEW.id)",
            "DROP TABLE audit",
        ] {
            db.scalar(setup).await;
        }
        let server = TestServer::mysql(&db, "").await;
        for (sql, number, count) in [
            (
                "INSERT INTO m VALUES (1), (1)",
                "1062",
                "SELECT COUNT(*) FROM m",
            ),
            (
                "INSERT INTO f VALUES (1), (2)",
                "1146",
                "SELECT COUNT(*) FROM f",
            ),
        ] {
            let id = server.decided("my", sql, Decision::Approve).await;
            let e = server.err("execute", q(sql)).await;
            assert_eq!(db.scalar(count).await.as_deref(), Some("1"), "{label}: {e}");
            assert_eq!(e["error_number"], number, "{label}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(
                message.contains("the server may have kept part of it"),
                "{label}: {message}"
            );
            assert_eq!(
                message.matches("check before").count(),
                1,
                "{label}: {message}"
            );
            assert_eq!(
                server.approvals().grant_state(&id),
                GrantState::Started,
                "{label}: {sql}"
            );
            let HistoryOutcome::Failed { message } = server.recorded(sql).await else {
                panic!("{label}: recorded as a success");
            };
            assert!(message.contains("may have kept"), "{label}: {message}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_may_have_written_tells_its_doubt() {
    for (label, db) in my_matrix().await {
        within(&label, async {
            let var = match db.flavor() {
                dbento_testkit::MyFlavor::Mysql => "transaction_read_only",
                dbento_testkit::MyFlavor::Mariadb => "tx_read_only",
            };
            db.scalar("CREATE TABLE kept (a INT) ENGINE=MyISAM").await;
            for (name, last) in [
                (
                    "p_fails",
                    "SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'too late'",
                ),
                ("p_waits", "DO SLEEP(60)"),
            ] {
                db.scalar(&format!(
                    "CREATE PROCEDURE {name}() BEGIN COMMIT; SET SESSION {var} = 0; \
                     INSERT INTO kept VALUES (1); {last}; END"
                ))
                .await;
            }
            let proxy = MyProxy::start(&db).await;
            proxy.refuse_locks(true);
            let server = TestServer::mysql_through(&db, proxy.port()).await;

            let e = server.err("query", q("CALL p_fails()")).await;
            assert_eq!(e["code"], "database", "{label}: {e}");
            let message = e["message"].as_str().unwrap();
            assert!(message.starts_with("too late"), "{label}: {e}");
            assert!(
                message.contains("check before running it again"),
                "{label}: {e}"
            );
            let kept = db.scalar("SELECT COUNT(*) FROM kept").await;
            assert_eq!(kept.as_deref(), Some("1"), "{label}: it wrote nothing");

            let asleep = "SELECT COUNT(*) FROM information_schema.PROCESSLIST \
                          WHERE DB = DATABASE() AND STATE = 'User sleep'";
            for (sql, doubted) in [("CALL p_waits()", true), ("SELECT SLEEP(60)", false)] {
                assert!(
                    until(&db, asleep, "0").await,
                    "{label}: {sql}: one still sleeps"
                );
                let handle = server.start_call("query", q(sql)).await;
                assert!(until(&db, asleep, "1").await, "{label}: {sql} never slept");
                handle.cancel(None).await.expect("cancel sent");
                match server.recorded(sql).await {
                    HistoryOutcome::Failed { message } if doubted => {
                        assert!(
                            message.contains("check before running it again"),
                            "{message}"
                        );
                    }
                    HistoryOutcome::Cancelled if !doubted => {}
                    other => panic!("{label}: {sql}: {other:?}"),
                }
            }
            // A read that fails wrote nothing, so nothing is added.
            let e = server.err("query", q("SELECT nope")).await;
            let message = e["message"].as_str().unwrap();
            assert!(!message.contains("check before"), "{label}: {e}");
        })
        .await;
    }
}

#[tokio::test]
async fn a_temporary_table_is_refused_and_one_that_a_query_fills_is_asked_for() {
    for (label, db) in my_matrix().await {
        within(&label, async {
            let server = TestServer::mysql(&db, "").await;
            let (sql, what) = ("CREATE TEMPORARY TABLE x (a INT)", "CREATE TEMPORARY TABLE");
            crate::query::assert_refused_as_temporary(&server, "my", sql, what).await;
            let sql = "CREATE TEMPORARY TABLE x AS SELECT 1 AS a";
            let e = server.err("execute", q(sql)).await;
            assert_eq!(e["code"], "approval_required", "{label}: {e}");
            assert_eq!(server.approvals().pending().len(), 1, "{label}");
        })
        .await;
    }
}
