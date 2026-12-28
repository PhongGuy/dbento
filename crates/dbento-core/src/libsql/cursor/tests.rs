use std::pin::pin;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{Cut, Entry, Lines, entry};
use crate::Secret;
use crate::libsql::client::{Client, HttpError};
use crate::libsql::fake::{chunked, conn, gives_way, read_request, reply, serve};
use crate::libsql::value::{Cell, cell};
use crate::session::ExecuteError;

const HEAD: &str = r#"{"baton":"b1","base_url":null}"#;
const BEGIN: &str = r#"{"type":"step_begin","step":0,"cols":[{"name":"x","decltype":"INTEGER"}]}"#;
const ROW: &str = r#"{"type":"row","row":[{"type":"integer","value":"1"}]}"#;
const END: &str = r#"{"type":"step_end","affected_row_count":0,"last_insert_rowid":null}"#;

#[test]
fn lines_split_across_chunks_and_a_long_one_is_refused() {
    let mut lines = Lines::new(16);
    assert_eq!(
        lines.push(b"{\"a\":1}\n{\"b\"").unwrap(),
        [b"{\"a\":1}".to_vec()]
    );
    assert_eq!(
        lines.push(b":2}\n\n").unwrap(),
        [b"{\"b\":2}".to_vec()],
        "the empty line is dropped"
    );
    assert_eq!(lines.push(b"0123456789").unwrap(), Vec::<Vec<u8>>::new());
    assert_eq!(
        lines.push(b"0123456789").err(),
        Some(Cut::TooLong),
        "a buffered line past the cap"
    );
}

#[test]
fn entries_parse_and_an_unknown_one_is_a_cut() {
    assert!(matches!(entry(BEGIN.as_bytes()), Ok(Some(Entry::Begin(c)))
        if c[0].name.as_deref() == Some("x") && c[0].decltype.as_deref() == Some("INTEGER")));
    assert!(
        matches!(entry(ROW.as_bytes()), Ok(Some(Entry::Row(r))) if r.len() == 1 && r[0].kind == "integer")
    );
    assert!(matches!(
        entry(END.as_bytes()),
        Ok(Some(Entry::End { affected: 0 }))
    ));
    let failed = r#"{"type":"step_error","step":0,"error":{"message":"UNIQUE constraint failed: u.x","code":"SQLITE_CONSTRAINT"}}"#;
    assert!(
        matches!(entry(failed.as_bytes()), Ok(Some(Entry::Failed { code, message, .. }))
        if code == "SQLITE_CONSTRAINT" && message.contains("UNIQUE"))
    );
    let top = r#"{"type":"error","error":{"message":"bad","code":"X"}}"#;
    assert!(matches!(entry(top.as_bytes()), Ok(Some(Entry::Failed { code, .. })) if code == "X"));
    assert!(matches!(
        entry(br#"{"type":"replication_index","replication_index":1}"#),
        Ok(None)
    ));
    assert_eq!(
        entry(br#"{"type":"surprise"}"#).err(),
        Some(Cut::Unknown("surprise".into()))
    );
}

#[tokio::test]
async fn a_whole_body_yields_its_entries_then_ends() {
    let replication = r#"{"type":"replication_index","replication_index":1}"#;
    let fake = serve(vec![chunked(
        &[HEAD, BEGIN, ROW, END, replication, r#"{"type":"later"}"#],
        true,
    )])
    .await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok")), None).unwrap();
    let mut c = client.cursor(None, "SELECT x FROM t").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    assert_eq!((c.baton(), c.began()), (Some("b1"), true));
    assert!(matches!(c.next().await, Ok(Some(Entry::Row(_)))));
    assert!(matches!(
        c.next().await,
        Ok(Some(Entry::End { affected: 0 }))
    ));
    assert!(
        matches!(c.next().await, Ok(None)),
        "an unknown entry after the end is ignored"
    );
    let seen = fake.seen.await.unwrap();
    assert!(
        seen[0].starts_with("POST /v3/cursor HTTP/1.1\r\n"),
        "{}",
        seen[0]
    );
    let sent: serde_json::Value =
        serde_json::from_str(&seen[0][seen[0].find("\r\n\r\n").unwrap() + 4..]).unwrap();
    assert_eq!(
        sent,
        json!({"baton": null, "batch": {"steps": [{"stmt": {"sql": "SELECT x FROM t", "want_rows": true}}]}})
    );
}

#[tokio::test]
async fn entries_already_received_wait_for_the_tasks_next_turn_and_none_is_lost() {
    // One chunk, so every line is there once the first is.
    let body = [HEAD, BEGIN, ROW, ROW, END].join("\n");
    let fake = serve(vec![chunked(&[&body], true)]).await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok")), None).unwrap();
    let mut c = client.cursor(None, "SELECT x FROM t").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    // Each call is dropped where it gave way.
    assert!(gives_way(pin!(c.next())), "before a row");
    assert!(matches!(c.next().await, Ok(Some(Entry::Row(_)))));
    assert!(gives_way(pin!(c.next())), "between rows");
    assert!(matches!(c.next().await, Ok(Some(Entry::Row(_)))));
    assert!(matches!(c.next().await, Ok(Some(Entry::End { .. }))));
    // The connection has read the body's end by then.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gives_way(pin!(c.next())), "after the end");
}

#[tokio::test]
async fn a_cut_after_the_columns_and_one_before_them_are_both_broken() {
    let fake = serve(vec![
        chunked(&[HEAD, BEGIN, ROW], false),
        chunked(&[HEAD], false),
    ])
    .await;
    let client = Client::new(&conn(&fake.url), None, None).unwrap();
    let mut c = client.cursor(None, "SELECT x FROM t").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    assert!(matches!(c.next().await, Ok(Some(Entry::Row(_)))));
    assert_eq!(c.next().await.err(), Some(Cut::Broken));
    assert!(c.began(), "the cut came after step_begin");
    let mut c = client
        .cursor(None, "INSERT INTO t VALUES (1)")
        .await
        .unwrap();
    assert_eq!(
        c.next().await.err(),
        Some(Cut::Broken),
        "the read-only-token shape (P2)"
    );
    assert_eq!((c.baton(), c.began()), (Some("b1"), false));
}

#[tokio::test]
async fn a_line_past_the_cap_is_too_long_and_a_failed_status_is_not_a_cursor() {
    let long_row = format!(
        r#"{{"type":"row","row":[{{"type":"text","value":"{}"}}]}}"#,
        "z".repeat(200)
    );
    let fake = serve(vec![
        chunked(&[HEAD, BEGIN, &long_row, END], true),
        reply(
            "400 Bad Request",
            "",
            r#"{"message":"The stream has expired due to inactivity","code":"STREAM_EXPIRED"}"#,
        ),
    ])
    .await;
    let client = Client::new(&conn(&fake.url), None, None)
        .unwrap()
        .with_max_line(128);
    let mut c = client.cursor(None, "SELECT z").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    assert_eq!(c.next().await.err(), Some(Cut::TooLong));
    drop(c);
    let e = client.cursor(Some("old"), "SELECT 1").await.err().unwrap();
    assert!(
        matches!(&e, HttpError::Status { status: 400, code: Some(c), .. } if c == "STREAM_EXPIRED"),
        "{e:?}"
    );
}

#[tokio::test]
async fn dropping_a_cursor_closes_its_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        let _ = read_request(&mut s).await;
        s.write_all(&chunked(&[HEAD, BEGIN], false)).await.unwrap();
        let mut buf = [0u8; 16];
        // The client's drop must close the socket: the read ends in EOF, not at the timeout.
        tokio::time::timeout(Duration::from_secs(2), s.read(&mut buf)).await
    });
    let client = Client::new(&conn(&url), None, None).unwrap();
    let mut c = client.cursor(None, "SELECT 1").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    drop(c);
    assert!(
        matches!(server.await.unwrap(), Ok(Ok(0))),
        "the socket stayed open"
    );
}

#[test]
fn an_incomplete_result_says_whether_the_statement_began() {
    let before = ExecuteError::IncompleteResult {
        rows_delivered: 0,
        began: false,
    }
    .to_string();
    assert!(before.contains("before it started"), "{before}");
    let during = ExecuteError::IncompleteResult {
        rows_delivered: 3,
        began: true,
    }
    .to_string();
    assert!(
        during.contains("part way") && during.contains("CAST(col AS BLOB)"),
        "{during}"
    );
    assert!(
        !ExecuteError::IncompleteResult {
            rows_delivered: 3,
            began: true
        }
        .closes_session()
    );
}

#[tokio::test]
async fn sqld_cuts_a_cursor_at_invalid_utf8_text_after_the_rows_before_it() {
    let server = dbento_testkit::libsql_server().await;
    let token = Secret::new(server.mint(&json!({})));
    let client = Client::new(&conn(server.url()), Some(&token), None).unwrap();
    let sql = "WITH v(x) AS (VALUES (1), (2), (3)) \
               SELECT CASE WHEN x = 2 THEN CAST(x'ff' AS TEXT) ELSE 'ok' END FROM v";
    let mut c = client.cursor(None, sql).await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    // sqld aborts the body at row 2; whether row 1 was flushed first is server timing, so it may
    // or may not arrive, but the body must always end in a cut, never a clean end.
    let mut rows = Vec::new();
    let end = loop {
        match c.next().await {
            Ok(Some(Entry::Row(row))) if rows.len() < 2 => rows.push(row),
            other => break other,
        }
    };
    assert_eq!(end.err(), Some(Cut::Broken), "row 2 cuts the body (P8e)");
    for row in &rows {
        let cells: Vec<_> = row.iter().map(cell).collect();
        assert_eq!(
            cells,
            [Ok(Cell::Text("ok".into()))],
            "only row 1 precedes the cut"
        );
    }
    assert!(rows.len() <= 1, "row 2 never arrives: {rows:?}");
    assert!(c.began(), "after step_begin");
}

#[tokio::test]
async fn a_step_error_quoting_the_token_is_redacted_and_cut_short() {
    let long = format!("tok {}", "x".repeat(300));
    let failed = json!({"type": "step_error", "step": 0,
        "error": {"message": long, "code": "SQLITE_tok"}})
    .to_string();
    let fake = serve(vec![chunked(&[HEAD, BEGIN, failed.as_str()], true)]).await;
    let client = Client::new(&conn(&fake.url), Some(&Secret::new("tok")), None).unwrap();
    let mut c = client.cursor(None, "SELECT x FROM t").await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    let Ok(Some(Entry::Failed { code, message, .. })) = c.next().await else {
        panic!("a failure entry")
    };
    assert_eq!(code, "SQLITE_<token>");
    assert!(message.starts_with("<token> x"), "{message}");
    assert_eq!(message.chars().count(), 200, "cut to 200 characters");
}

/// Runs `sql` on `client` to its end: the error's code, whether `step_begin` came before it, and
/// the rows before it.
async fn sqld_failure(client: &Client, sql: &str) -> (String, bool, usize) {
    let mut c = client.cursor(None, sql).await.unwrap();
    let mut rows = 0;
    loop {
        match c.next().await {
            Ok(Some(Entry::Begin(_))) => {}
            Ok(Some(Entry::Row(_))) => rows += 1,
            Ok(Some(Entry::Failed { code, .. })) => return (code, c.began(), rows),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

/// The one number `sql` reads.
async fn sqld_count(client: &Client, sql: &str) -> Cell {
    let mut c = client.cursor(None, sql).await.unwrap();
    assert!(matches!(c.next().await, Ok(Some(Entry::Begin(_)))));
    match c.next().await {
        Ok(Some(Entry::Row(row))) => cell(&row[0]).unwrap(),
        other => panic!("{sql}: {other:?}"),
    }
}

/// The order of the frames is what proves that a statement never ran.
#[tokio::test]
async fn sqld_refuses_what_it_cannot_prepare_before_any_step_begin() {
    let server = dbento_testkit::libsql_server().await;
    server
        .run(&[
            "DROP TABLE IF EXISTS cur_unprepared",
            "CREATE TABLE cur_unprepared(x)",
        ])
        .await;
    let token = Secret::new(server.mint(&json!({})));
    let client = Client::new(&conn(server.url()), Some(&token), None).unwrap();
    for sql in [
        "INSERT INTO cur_no_such_table VALUES (1)",
        "INSERT INTO cur_unprepared(nope) VALUES (1)",
        "INSERT INTO cur_unprepared SELECT nope FROM cur_unprepared",
    ] {
        let (code, began, _) = sqld_failure(&client, sql).await;
        assert!(!began, "{sql}: {code}");
        assert_ne!(code, "PROXY_ERROR", "{sql}");
    }
    let count = sqld_count(&client, "SELECT count(*) FROM cur_unprepared").await;
    assert_eq!(count, Cell::Number("0".into()));
}

#[tokio::test]
async fn sqld_refuses_a_blocked_write_before_any_step_begin() {
    let server = dbento_testkit::blockable_libsql_server().await;
    server.run(&["CREATE TABLE cur_blocked(x)"]).await;
    server.block_writes().await;
    let token = Secret::new(server.mint(&json!({})));
    let client = Client::new(&conn(server.url()), Some(&token), None).unwrap();
    let sql = "INSERT INTO cur_blocked VALUES (1)";
    let (code, began, _) = sqld_failure(&client, sql).await;
    assert_eq!((code.as_str(), began), ("BLOCKED", false));
    let count = sqld_count(&client, "SELECT count(*) FROM cur_blocked").await;
    assert_eq!(count, Cell::Number("0".into()));
}

/// The code is the one a plain duplicate key gets, so it says nothing of the rows that stay.
#[tokio::test]
async fn sqld_keeps_the_rows_before_a_fail_rule_and_answers_after_step_begin() {
    let server = dbento_testkit::libsql_server().await;
    server
        .run(&[
            "DROP TABLE IF EXISTS cur_fail_key",
            "DROP TABLE IF EXISTS cur_fail_rule",
            "CREATE TABLE cur_fail_key(x INTEGER PRIMARY KEY)",
            "CREATE TABLE cur_fail_rule(x INTEGER)",
            "CREATE TRIGGER cur_fail_tr BEFORE INSERT ON cur_fail_rule WHEN new.x = 3 \
             BEGIN SELECT RAISE(FAIL, 'no such table: t'); END",
        ])
        .await;
    let token = Secret::new(server.mint(&json!({})));
    let client = Client::new(&conn(server.url()), Some(&token), None).unwrap();
    for (sql, table, left) in [
        (
            "INSERT INTO cur_fail_key VALUES (1), (2), (1)",
            "cur_fail_key",
            "0",
        ),
        (
            "INSERT OR FAIL INTO cur_fail_key VALUES (1), (2), (1)",
            "cur_fail_key",
            "2",
        ),
        (
            "INSERT INTO cur_fail_rule VALUES (1), (2), (3)",
            "cur_fail_rule",
            "2",
        ),
    ] {
        let (code, began, _) = sqld_failure(&client, sql).await;
        assert_eq!((code.as_str(), began), ("SQLITE_CONSTRAINT", true), "{sql}");
        let count = sqld_count(&client, &format!("SELECT count(*) FROM {table}")).await;
        assert_eq!(count, Cell::Number(left.into()), "{sql}");
    }
}
