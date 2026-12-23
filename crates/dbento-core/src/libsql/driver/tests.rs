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
                Some("describe") if r["sql"].as_str().unwrap_or("").contains("/*unknown*/") => {
                    json!({"type": "error", "error": {"message": "cannot describe", "code": "SQLITE_UNKNOWN"}})
                }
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

use crate::OnTruncate;
use crate::libsql::fake::paced;

/// `hrana`, except that the first cursor reply is `first`, written in parts.
fn hrana_paced(first: Parts) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    let first = Mutex::new(Some(first));
    let rest = hrana(Vec::new(), Vec::new());
    move |path, body| {
        if path.ends_with("/v3/cursor")
            && let Some(parts) = first.lock().unwrap().take()
        {
            return parts;
        }
        rest(path, body)
    }
}

async fn timed_session(server: &Routed, timeout: Duration) -> Session {
    let ws = workspace(&server.url);
    let o = SessionOptions {
        statement_timeout: Some(timeout),
        ..SessionOptions::default()
    };
    connect(&ws, ws.declared("t").unwrap(), Some(Secret::new("tok")), o)
        .await
        .unwrap()
}

fn limited(rows: u64, on: OnTruncate) -> Limits {
    Limits {
        max_rows: Some(rows),
        on_truncate: on,
        ..Limits::default()
    }
}

#[tokio::test]
async fn the_timeout_counts_server_waits_across_reads() {
    let head = head("c1");
    let mut lines = vec![head.as_str(), BEGIN];
    lines.extend([ROW; 8]);
    lines.push(END);
    let server = routed(hrana_paced(paced(&lines, Duration::from_millis(300)))).await;
    let mut s = timed_session(&server, Duration::from_secs(1)).await;
    let started = Instant::now();
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    // Each wait is under a second, so only a budget across the reads can fire.
    assert!(matches!(end, Err(ExecuteError::Timeout)), "{end:?}");
    assert!(
        rows <= 4 && started.elapsed() < Duration::from_secs(2),
        "{rows} rows, {:?}",
        started.elapsed()
    );
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "a read outside a transaction keeps the session"
    );
}

#[tokio::test]
async fn time_parked_or_held_by_the_caller_does_not_count() {
    let three = chunked(&[head("c1").as_str(), BEGIN, ROW, ROW, ROW, END], true);
    let server = routed(hrana(vec![three], Vec::new())).await;
    let mut s = timed_session(&server, Duration::from_secs(1)).await;
    let mut script = s.script("SELECT x FROM t");
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limited(1, OnTruncate::Park)).await.unwrap();
    let mut rows = 0;
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    assert_eq!(rows, 1);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    stream.extend(None).await.unwrap();
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    assert_eq!(
        rows, 3,
        "the parked second and a half was not the statement's time"
    );
}

#[tokio::test]
async fn an_unknown_class_drains_to_its_end_under_drain() {
    let three = chunked(&[head("c1").as_str(), BEGIN, ROW, ROW, ROW, END], true);
    let server = routed(hrana(vec![three], Vec::new())).await;
    let mut s = session(&server).await;
    let mut script = s.script("/*unknown*/ SELECT x FROM t");
    let p = script.next().await.unwrap().unwrap();
    assert_eq!(p.classification().writes, Writes::Unknown);
    let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
    let mut rows = 0;
    while let Some(b) = stream.next_batch().await.unwrap() {
        rows += b.len();
    }
    assert_eq!(rows, 1);
    assert!(stream.outcome().unwrap().truncated);
    let checks = sent(&server, "get_autocommit");
    assert!(
        checks.iter().any(|b| b["baton"] == "c1"),
        "drained to its end and checked: {checks:?}"
    );
}

#[tokio::test]
async fn a_call_dropped_during_the_check_ends_the_session_and_closed_resolves() {
    let inner = hrana(Vec::new(), Vec::new());
    // The check answers too late for its caller.
    let server = routed(move |path: &str, body: &Value| {
        let mut parts = inner(path, body);
        if body["requests"][0]["type"] == "get_autocommit" {
            parts.insert(0, (Duration::from_secs(5), Vec::new()));
        }
        parts
    })
    .await;
    let mut s = session(&server).await;
    {
        let mut script = s.script("SELECT x FROM t");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        let drained = tokio::time::timeout(Duration::from_millis(300), async {
            while stream.next_batch().await.unwrap().is_some() {}
        })
        .await;
        assert!(drained.is_err(), "the check is still waiting");
    }
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, STATE_UNREAD), "{next:?}");
}

#[tokio::test]
async fn a_body_left_open_after_its_last_entry_does_not_hold_the_statement() {
    let mut open = at_once(chunked(&[head("c1").as_str(), BEGIN, ROW, END], false));
    open.push((Duration::from_secs(60), b"0\r\n\r\n".to_vec()));
    let server = routed(hrana_paced(open)).await;
    let mut s = session(&server).await;
    let started = Instant::now();
    let (rows, end) = read(&mut s, "SELECT x FROM t").await;
    assert_eq!((rows, end.is_ok()), (1, true), "{end:?}");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}

use super::keyword_refusal;

fn refused(sql: &str) -> String {
    match keyword_refusal(sql) {
        Some(ExecuteError::ReadOnlyViolation { message }) => message,
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn attach_detach_and_pragma_are_refused_by_their_leading_keyword() {
    assert!(refused("PRAGMA user_version = 5").contains("SELECT * FROM pragma_user_version()"));
    assert!(refused("pragma main.Table_Info(t)").contains("pragma_table_info"));
    assert!(refused("/* note */ PRAGMA").contains("pragma_<name>"));
    assert!(refused("-- c\nATTACH 'x' AS y").contains("ATTACH"));
    assert!(refused("detach y").contains("DETACH"));
    assert!(
        keyword_refusal("SELECT * FROM pragma_table_info('t')").is_none(),
        "a pragma function reads"
    );
    assert!(keyword_refusal("SELECT 'PRAGMA'").is_none());
    assert!(
        keyword_refusal("SELEC 1").is_none(),
        "unparsable text is left to describe"
    );
}

/// Executes the write `sql` and drops its stream after the columns, leaving its cursor owed.
async fn owe_write(s: &mut Session, sql: &str) {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    drop(p.execute(Limits::default()).await.unwrap());
}

fn constraint(e: &Result<(), ExecuteError>) -> bool {
    matches!(e, Err(ExecuteError::Database { code, .. }) if code == "SQLITE_CONSTRAINT")
}

#[tokio::test]
async fn settle_reports_an_owed_write_that_failed_at_its_end() {
    let failing = chunked(&[head("c1").as_str(), BEGIN, ROW, FAILED], true);
    let server = routed(hrana(vec![failing], Vec::new())).await;
    let mut s = session(&server).await;
    owe_write(&mut s, "INSERT INTO t VALUES (1) RETURNING x").await;
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    s.settle().await.expect("reported once");
}

#[tokio::test]
async fn a_quiet_drain_keeps_an_owed_failure_for_the_next_settle() {
    let failing = chunked(&[head("c1").as_str(), BEGIN, ROW, FAILED], true);
    let server = routed(hrana(vec![failing], Vec::new())).await;
    let mut s = session(&server).await;
    owe_write(&mut s, "INSERT INTO t VALUES (1) RETURNING x").await;
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the next statement runs: {end:?}"
    );
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

#[tokio::test]
async fn close_reports_an_owed_write_that_failed_at_its_end() {
    let failing = chunked(&[head("c1").as_str(), BEGIN, ROW, FAILED], true);
    let server = routed(hrana(vec![failing], Vec::new())).await;
    let mut s = session(&server).await;
    owe_write(&mut s, "INSERT INTO t VALUES (1) RETURNING x").await;
    let closed = s.close().await;
    assert!(constraint(&closed), "{closed:?}");
}

#[tokio::test]
async fn a_cancel_before_execute_sends_nothing_and_keeps_the_held_baton() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let server = routed(hrana(vec![begin], vec![false])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let cancel = s.cancel_handle();
    {
        let mut script = s.script("SELECT 1");
        let p = script.next().await.unwrap().unwrap();
        cancel.cancel();
        let refused = p.execute(Limits::default()).await.err();
        assert!(
            matches!(refused, Some(ExecuteError::Cancelled)),
            "{refused:?}"
        );
    }
    assert_eq!(
        sent(&server, "cursor").len(),
        1,
        "the statement is not sent"
    );
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
    assert_eq!(
        sent(&server, "describe")[2]["baton"],
        "p1",
        "the describe's baton was put back"
    );
}

#[tokio::test]
async fn a_describe_error_inside_a_transaction_is_the_statement_error_and_keeps_the_baton() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let server = routed(hrana(vec![begin], vec![false])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, failed) = read(&mut s, "/*unknown*/ SELEC 1").await;
    assert!(
        matches!(&failed, Err(ExecuteError::Database { code, message, .. })
            if code == "SQLITE_UNKNOWN" && message == "cannot describe"),
        "{failed:?}"
    );
    assert_eq!(
        sent(&server, "cursor").len(),
        1,
        "the statement is not sent"
    );
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
    assert_eq!(
        sent(&server, "describe")[2]["baton"],
        "p1",
        "the describe's baton was put back"
    );
}

#[tokio::test]
async fn an_http_status_inside_a_transaction_is_a_refusal_not_a_broken_connection() {
    let begin = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let inner = hrana(vec![begin], vec![false]);
    // sqld answers a statement its own parser refuses with a 500 and no baton.
    let server = routed(move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") && body["baton"] == "p1" {
            let refusal = r#"{"error":"Internal Error: unsupported statement"}"#;
            return at_once(reply(
                "500 Internal Server Error",
                "content-type: application/json\r\n",
                refusal,
            ));
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, "VACUUM").await;
    assert!(
        ended_with(
            &end,
            "the server refused the request inside an open transaction (HTTP 500); \
             the transaction was rolled back"
        ),
        "{end:?}"
    );
}

use super::EXPIRED;
use crate::libsql::fake::gated;
use crate::session::TestBounds;
use tokio::sync::watch;

const FAILED_WRITE: &str = "INSERT INTO t VALUES (1)";

/// A cursor reply whose statement fails, and one whose statement ends cleanly.
fn failing_reply(baton: &str) -> Vec<u8> {
    chunked(&[head(baton).as_str(), BEGIN_NONE, FAILED], true)
}

fn ending_reply(baton: &str) -> Vec<u8> {
    chunked(&[head(baton).as_str(), BEGIN_NONE, END], true)
}

/// A server whose cursor replies wait on the returned gate, closed at first.
async fn gated_hrana(
    cursors: Vec<Vec<u8>>,
    autocommit: Vec<bool>,
) -> (watch::Sender<bool>, Routed) {
    let (open, gate) = watch::channel(false);
    (open, gated(gate, hrana(cursors, autocommit)).await)
}

async fn drained_session(server: &Routed, drain: Duration) -> Session {
    let ws = workspace(&server.url);
    let o = SessionOptions {
        bounds: TestBounds {
            drain: Some(drain),
            ..TestBounds::default()
        },
        ..SessionOptions::default()
    };
    connect(&ws, ws.declared("t").unwrap(), Some(Secret::new("tok")), o)
        .await
        .unwrap()
}

/// Resolves once the server has seen `n` cursor requests.
async fn cursors_seen(server: &Routed, n: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while sent(server, "cursor").len() < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the cursor request reaches the server");
}

/// Executes `sql` and drops the call once its cursor request has reached the server, which has
/// not answered it.
async fn drop_in_flight(s: &mut Session, server: &Routed, sql: &str) {
    let before = sent(server, "cursor").len();
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let execute = p.execute(Limits::default());
    tokio::select! {
        answer = execute => panic!("answered before its head: {:?}", answer.map(|_| ())),
        () = cursors_seen(server, before + 1) => {}
    }
}

#[tokio::test]
async fn a_write_dropped_before_its_head_that_fails_is_reported_once() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    open.send_replace(true);
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    s.settle().await.expect("reported once");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
}

#[tokio::test]
async fn a_write_dropped_before_its_head_that_succeeds_settles_ok_without_a_resend() {
    let (open, server) = gated_hrana(vec![ending_reply("c1")], Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    open.send_replace(true);
    s.settle().await.expect("the write ended cleanly");
    assert_eq!(
        sent(&server, "cursor").len(),
        1,
        "the request is never sent again"
    );
    assert!(
        sent(&server, "get_autocommit")
            .iter()
            .any(|b| b["baton"] == "c1"),
        "its answer was drained and checked"
    );
}

#[tokio::test]
async fn close_reports_a_write_dropped_before_its_head_that_failed() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    open.send_replace(true);
    let closed = s.close().await;
    assert!(constraint(&closed), "{closed:?}");
}

#[tokio::test]
async fn the_next_statement_waits_for_a_write_dropped_before_its_head() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    let opener = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let early = sent(&server, "cursor").len();
        open.send_replace(true);
        early
    };
    let ((rows, end), early) = tokio::join!(read(&mut s, "SELECT 1"), opener);
    assert_eq!(
        early, 1,
        "no cursor goes out while the dropped one is unanswered"
    );
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the next statement runs: {end:?}"
    );
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

#[tokio::test]
async fn a_held_write_dropped_before_its_head_keeps_the_transaction() {
    let cursors = vec![ending_reply("c1"), ending_reply("c2")];
    let (open, server) = gated_hrana(cursors, vec![false, false]).await;
    open.send_replace(true);
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    open.send_replace(false);
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    open.send_replace(true);
    s.settle().await.expect("the transaction goes on");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!((rows, end.is_ok()), (1, true), "{end:?}");
    assert_eq!(
        sent(&server, "cursor")[2]["baton"],
        "p3",
        "the next statement rides the dropped answer's baton"
    );
}

#[tokio::test]
async fn a_held_write_whose_late_head_is_stream_expired_ends_the_session() {
    let (open, gate) = watch::channel(true);
    let inner = hrana(vec![ending_reply("c1")], vec![false]);
    let server = gated(gate, move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") && body["baton"] == "p1" {
            let expired = r#"{"error":"stream expired","code":"STREAM_EXPIRED"}"#;
            return at_once(reply(
                "400 Bad Request",
                "content-type: application/json\r\n",
                expired,
            ));
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    open.send_replace(false);
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    open.send_replace(true);
    let settled = s.settle().await;
    assert!(ended_with(&settled, EXPIRED), "{settled:?}");
}

#[tokio::test]
async fn a_read_dropped_before_its_head_settles_at_once() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, "SELECT x FROM t").await;
    tokio::time::timeout(Duration::from_secs(1), s.settle())
        .await
        .expect("settle does not wait on an abandoned read")
        .expect("a read writes nothing");
}

#[tokio::test]
async fn a_head_that_never_comes_closes_the_session_at_the_drain_cap() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    let started = Instant::now();
    let settled = s.settle().await;
    assert!(
        matches!(settled, Err(ExecuteError::SessionClosed)),
        "{settled:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
}

#[tokio::test]
async fn a_late_head_and_a_stalled_body_share_one_drain_cap() {
    let mut late = vec![(
        Duration::from_millis(600),
        chunked(&[head("c1").as_str()], false),
    )];
    late.push((Duration::from_secs(10), b"0\r\n\r\n".to_vec()));
    let server = routed(hrana_paced(late)).await;
    let mut s = drained_session(&server, Duration::from_secs(1)).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    let started = Instant::now();
    let settled = s.settle().await;
    let took = started.elapsed();
    assert!(
        matches!(settled, Err(ExecuteError::StoppedAtDrainCap)),
        "the body never ended: {settled:?}"
    );
    assert!(
        took < Duration::from_millis(1400),
        "one cap, not two: {took:?}"
    );
}

#[tokio::test]
async fn a_settle_dropped_while_waiting_on_the_head_leaves_it_for_the_next() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = session(&server).await;
    drop_in_flight(&mut s, &server, FAILED_WRITE).await;
    let early = tokio::time::timeout(Duration::from_millis(100), s.settle()).await;
    assert!(early.is_err(), "the head is still unanswered");
    open.send_replace(true);
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

#[test]
fn a_write_dropped_outside_the_runtime_is_settled_later() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (open, server) = rt.block_on(gated_hrana(vec![failing_reply("c1")], Vec::new()));
    let mut s = rt.block_on(session(&server));
    {
        let mut script = s.script(FAILED_WRITE);
        let p = rt.block_on(script.next()).unwrap().unwrap();
        let mut execute = Box::pin(p.execute(Limits::default()));
        rt.block_on(async {
            tokio::select! {
                answer = &mut execute => panic!("answered: {:?}", answer.map(|_| ())),
                () = cursors_seen(&server, 1) => {}
            }
        });
        drop(execute);
    }
    open.send_replace(true);
    let settled = rt.block_on(s.settle());
    assert!(constraint(&settled), "{settled:?}");
}

#[tokio::test]
async fn a_write_cancelled_before_its_head_still_ends_the_session() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = session(&server).await;
    let cancel = s.cancel_handle();
    {
        let mut script = s.script(FAILED_WRITE);
        let p = script.next().await.unwrap().unwrap();
        let mut execute = Box::pin(p.execute(Limits::default()));
        tokio::select! {
            answer = &mut execute => panic!("answered: {:?}", answer.map(|_| ())),
            () = cursors_seen(&server, 1) => {}
        }
        cancel.cancel();
        let stopped = execute.await.err();
        assert!(
            matches!(stopped, Some(ExecuteError::Cancelled)),
            "{stopped:?}"
        );
    }
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, DROPPED), "{next:?}");
}
