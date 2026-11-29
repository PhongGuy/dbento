//! Driver behaviour on the wire, against a scripted Hrana server.
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{BROKE, DROPPED, INTERRUPTED, STATE_UNREAD, abandons_at_once};
use crate::libsql::fake::{Parts, Routed, at_once, chunked, reply, routed, workspace};
use crate::session::Writes;
use crate::{
    Engine, ExecuteError, Limits, Secret, Session, SessionOptions, connect, statement_ranges,
};

const BEGIN: &str = r#"{"type":"step_begin","step":0,"cols":[{"name":"x","decltype":null}]}"#;
const BEGIN_NONE: &str = r#"{"type":"step_begin","step":0,"cols":[]}"#;
const ROW: &str = r#"{"type":"row","row":[{"type":"integer","value":"7"}]}"#;
const END: &str = r#"{"type":"step_end","affected_row_count":0,"last_insert_rowid":3}"#;
const FAILED: &str = r#"{"type":"step_error","step":0,"error":{"message":"SQLite error: FOREIGN KEY constraint failed","code":"SQLITE_CONSTRAINT"}}"#;

fn head(baton: &str) -> String {
    format!(r#"{{"baton":"{baton}","base_url":null}}"#)
}

/// A scripted sqld. Cursor replies and autocommit answers are used in order, then a one-row read
/// and `true`; a describe of `INSERT ...` is a write; a pipeline without `close` gets baton `p<n>`.
fn hrana(
    cursors: Vec<Vec<u8>>,
    autocommit: Vec<bool>,
) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    let cursors = Mutex::new(VecDeque::from(cursors));
    let autocommit = Mutex::new(VecDeque::from(autocommit));
    let n = AtomicUsize::new(0);
    move |path, body| {
        if path.ends_with("/v3/cursor") {
            let next = cursors.lock().unwrap().pop_front();
            return at_once(
                next.unwrap_or_else(|| chunked(&[head("cx").as_str(), BEGIN, ROW, END], true)),
            );
        }
        let requests = body["requests"].as_array().cloned().unwrap_or_default();
        let results: Vec<Value> = requests
            .iter()
            .map(|r| match r["type"].as_str() {
                Some("execute") => json!({"type": "error", "error":
                    {"message": "table sqlite_master may not be modified", "code": "SQLITE_UNKNOWN"}}),
                Some("describe") => {
                    let write = r["sql"].as_str().unwrap_or("").starts_with("INSERT");
                    json!({"type": "ok", "response": {"type": "describe", "result":
                        {"params": [], "cols": [], "is_explain": false, "is_readonly": !write}}})
                }
                Some("get_autocommit") => {
                    let a = autocommit.lock().unwrap().pop_front().unwrap_or(true);
                    json!({"type": "ok", "response": {"type": "get_autocommit", "is_autocommit": a}})
                }
                _ => json!({"type": "ok", "response": {"type": "close"}}),
            })
            .collect();
        let closes = requests.iter().any(|r| r["type"] == "close");
        let baton = (!closes).then(|| format!("p{}", n.fetch_add(1, Ordering::SeqCst)));
        let body = json!({"baton": baton, "base_url": null, "results": results}).to_string();
        at_once(reply("200 OK", "content-type: application/json\r\n", &body))
    }
}

async fn session(server: &Routed) -> Session {
    let ws = workspace(&server.url);
    connect(
        &ws,
        ws.declared("t").unwrap(),
        Some(Secret::new("tok")),
        SessionOptions::default(),
    )
    .await
    .unwrap()
}

/// Bodies sent so far: cursor requests for `"cursor"`, else pipelines whose first request is `kind`.
fn sent(server: &Routed, kind: &str) -> Vec<Value> {
    let seen = server.seen.lock().unwrap();
    seen.iter()
        .filter(|(path, body)| match kind {
            "cursor" => path.ends_with("/v3/cursor"),
            _ => body["requests"][0]["type"] == kind,
        })
        .map(|(_, body)| body.clone())
        .collect()
}

/// Whether a `kind` request on `baton` arrives within a second (background closes).
async fn eventually(server: &Routed, kind: &str, baton: &str) -> bool {
    for _ in 0..50 {
        if sent(server, kind).iter().any(|b| b["baton"] == baton) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Runs the one statement `sql`: the rows received and how it ended.
async fn read(s: &mut Session, sql: &str) -> (usize, Result<(), ExecuteError>) {
    let mut script = s.script(sql);
    let p = match script.next().await.unwrap() {
        Ok(p) => p,
        Err(e) => return (0, Err(e)),
    };
    let mut stream = match p.execute(Limits::default()).await {
        Ok(stream) => stream,
        Err(e) => return (0, Err(e)),
    };
    let mut rows = 0;
    loop {
        match stream.next_batch().await {
            Ok(Some(b)) => rows += b.len(),
            Ok(None) => return (rows, Ok(())),
            Err(e) => return (rows, Err(e)),
        }
    }
}

fn ended_with(e: &Result<(), ExecuteError>, why: &str) -> bool {
    matches!(e, Err(ExecuteError::SessionEnded { reason }) if reason == why)
}

#[test]
fn only_a_described_read_with_no_baton_held_is_abandoned_at_once() {
    assert!(
        abandons_at_once(Writes::No, false),
        "the routine browse cut"
    );
    assert!(!abandons_at_once(Writes::No, true), "inside a transaction");
    assert!(!abandons_at_once(Writes::Yes, false), "a write");
    assert!(
        !abandons_at_once(Writes::Unknown, false),
        "an unknown class"
    );
}

#[tokio::test]
async fn statements_reach_the_wire_as_written_and_autocommit_holds_no_baton() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session(&server).await;
    let text = "select 1 as one ;\n  -- two\n  SELECT 'a;b' AS two";
    for sql in statement_ranges(Engine::Libsql, text)
        .into_iter()
        .map(|r| text[r].trim().to_owned())
    {
        let (rows, end) = read(&mut s, &sql).await;
        assert_eq!((rows, end.is_ok()), (1, true), "{sql}");
    }
    let want: Vec<String> = statement_ranges(Engine::Libsql, text)
        .into_iter()
        .map(|r| text[r].trim().to_owned())
        .collect();
    let cursors = sent(&server, "cursor");
    let on_wire: Vec<&str> = cursors
        .iter()
        .map(|b| b["batch"]["steps"][0]["stmt"]["sql"].as_str().unwrap())
        .collect();
    assert_eq!(on_wire, want);
    assert!(
        cursors.iter().all(|b| b["baton"].is_null()),
        "no baton outside a transaction"
    );
    let checks = sent(&server, "get_autocommit");
    assert!(
        checks.len() == 2 && checks.iter().all(|b| b["baton"] == "cx"),
        "{checks:?}"
    );
    // D18: each `true` answer's fresh baton is closed in the background.
    assert!(
        eventually(&server, "close", "p0").await && eventually(&server, "close", "p1").await,
        "both check batons are closed"
    );
}

#[tokio::test]
async fn a_cut_read_outside_a_transaction_reports_its_rows_and_keeps_the_session() {
    let cut = chunked(&[head("c1").as_str(), BEGIN, ROW, ROW], false);
    let server = routed(hrana(vec![cut], Vec::new())).await;
    let mut s = session(&server).await;
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!(rows, 2, "the rows before the cut are delivered");
    assert!(
        matches!(
            end,
            Err(ExecuteError::IncompleteResult {
                rows_delivered: 2,
                began: true
            })
        ),
        "{end:?}"
    );
    assert!(
        sent(&server, "get_autocommit").is_empty(),
        "no check after a cut"
    );
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!((rows, end.is_ok()), (1, true), "the session goes on");
}

#[tokio::test]
async fn a_write_cut_before_it_began_ends_the_session() {
    let cut = chunked(&[head("c1").as_str()], false);
    let server = routed(hrana(vec![cut], Vec::new())).await;
    let mut s = session(&server).await;
    let (_, end) = read(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        matches!(
            end,
            Err(ExecuteError::IncompleteResult {
                rows_delivered: 0,
                began: false
            })
        ),
        "{end:?}"
    );
    assert!(
        eventually(&server, "close", "c1").await,
        "a best-effort close of the cut stream"
    );
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, DROPPED), "{next:?}");
}

#[tokio::test]
async fn a_cut_inside_a_transaction_ends_the_session_and_every_call_uses_the_newest_baton() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let cut = chunked(&[head("c2").as_str(), BEGIN, ROW], false);
    let server = routed(hrana(vec![begin, cut], vec![false])).await;
    let mut s = session(&server).await;
    let (_, begun) = read(&mut s, "BEGIN").await;
    begun.unwrap();
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!(rows, 1, "the row before the cut is delivered");
    assert!(
        matches!(
            end,
            Err(ExecuteError::IncompleteResult {
                rows_delivered: 1,
                began: true
            })
        ),
        "{end:?}"
    );
    assert_eq!(
        sent(&server, "describe")[1]["baton"],
        "p0",
        "describe rides the check's baton"
    );
    assert_eq!(
        sent(&server, "cursor")[1]["baton"],
        "p1",
        "the cursor rides the describe's newer baton"
    );
    assert!(
        eventually(&server, "close", "c2").await,
        "a best-effort close of the cut stream"
    );
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, DROPPED), "{next:?}");
}

#[tokio::test]
async fn the_check_follows_a_failed_statement_and_its_answer_is_kept() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let commit = chunked(&[head("c2").as_str(), BEGIN_NONE, FAILED], true);
    let server = routed(hrana(vec![begin, commit], vec![false, false])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, failed) = read(&mut s, "COMMIT").await;
    assert!(
        matches!(&failed, Err(ExecuteError::Database { code, .. }) if code == "SQLITE_CONSTRAINT"),
        "{failed:?}"
    );
    assert_eq!(
        sent(&server, "get_autocommit")[1]["baton"],
        "c2",
        "the check ran after the failure"
    );
    read(&mut s, "ROLLBACK").await.1.unwrap();
    assert_eq!(
        sent(&server, "describe")[2]["baton"],
        "p2",
        "the open transaction's baton was kept"
    );
}

#[tokio::test]
async fn close_sends_close_on_the_held_baton_and_gives_up_after_its_bound() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let inner = hrana(vec![begin], vec![false]);
    // The close of the open transaction's stream is never answered.
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "close" && body["baton"] == "p0" {
            return vec![(Duration::from_secs(10), Vec::new())];
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let started = Instant::now();
    s.close().await.unwrap();
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(1900) && took < Duration::from_secs(3),
        "close waits out its 2 s bound: {took:?}"
    );
    assert!(
        sent(&server, "close").iter().any(|b| b["baton"] == "p0"),
        "close names the held baton"
    );
}

#[tokio::test]
async fn a_socket_failure_inside_a_transaction_ends_the_session_as_broken() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let inner = hrana(vec![begin], vec![false]);
    // The cursor's connection closes with no answer, as a stale keep-alive socket does.
    let server = routed(move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") && body["baton"] == "p1" {
            return Vec::new();
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&end, BROKE), "{end:?}");
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
}

#[tokio::test]
async fn a_socket_failure_outside_a_transaction_is_an_error_and_the_session_goes_on() {
    let inner = hrana(Vec::new(), Vec::new());
    let server = routed(move |path: &str, body: &Value| {
        if body["batch"]["steps"][0]["stmt"]["sql"] == "SELECT 'lost'" {
            return Vec::new();
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    let (_, end) = read(&mut s, "SELECT 'lost'").await;
    assert!(
        matches!(&end, Err(ExecuteError::Database { code, .. }) if code.is_empty()),
        "{end:?}"
    );
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!((rows, end.is_ok()), (1, true), "the session goes on");
}

#[tokio::test]
async fn a_call_dropped_while_a_transaction_is_held_ends_the_session() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let inner = hrana(vec![begin], vec![false]);
    // The describe on the open transaction's baton answers too late for its caller.
    let server = routed(move |path: &str, body: &Value| {
        let mut parts = inner(path, body);
        if body["requests"][0]["type"] == "describe" && body["baton"] == "p0" {
            parts.insert(0, (Duration::from_secs(5), Vec::new()));
        }
        parts
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    {
        let mut script = s.script("SELECT 1");
        let next = tokio::time::timeout(Duration::from_millis(300), script.next()).await;
        assert!(next.is_err(), "the describe is still waiting");
    }
    let (_, end) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&end, INTERRUPTED), "{end:?}");
}

#[tokio::test]
async fn a_describe_answer_without_a_baton_inside_a_transaction_ends_the_session() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let inner = hrana(vec![begin], vec![false]);
    // The held stream comes back closed, so its transaction is gone.
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "describe" && body["baton"] == "p0" {
            let ok = json!({"baton": null, "base_url": null, "results": [{"type": "ok",
                "response": {"type": "describe", "result": {"params": [], "cols": [],
                "is_explain": false, "is_readonly": true}}}]});
            return at_once(reply(
                "200 OK",
                "content-type: application/json\r\n",
                &ok.to_string(),
            ));
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&end, STATE_UNREAD), "{end:?}");
    assert!(
        sent(&server, "cursor").len() == 1,
        "the statement is not sent"
    );
}

#[tokio::test]
async fn a_cursor_header_without_a_baton_inside_a_transaction_ends_the_session() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let closed = r#"{"baton":null,"base_url":null}"#;
    let read_on_closed = chunked(&[closed, BEGIN, ROW, END], true);
    let server = routed(hrana(vec![begin, read_on_closed], vec![false])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!(rows, 1, "the row is still delivered");
    assert!(ended_with(&end, STATE_UNREAD), "{end:?}");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, STATE_UNREAD), "{next:?}");
}

#[tokio::test]
async fn a_socket_failure_on_an_autocommit_write_says_it_may_have_committed() {
    let inner = hrana(Vec::new(), Vec::new());
    let server = routed(move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") {
            return Vec::new();
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    let (_, write) = read(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        matches!(&write, Err(ExecuteError::Database { code, message, .. })
            if code.is_empty() && message.contains("may or may not have committed")),
        "{write:?}"
    );
    let (_, read_only) = read(&mut s, "SELECT 1").await;
    assert!(
        matches!(&read_only, Err(ExecuteError::Database { message, .. })
            if !message.contains("committed")),
        "a read claims nothing: {read_only:?}"
    );
}
