//! Driver behaviour on the wire, against a scripted Hrana server.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{
    BROKE, DROPPED, INTERRUPTED, STATE_UNREAD, TAKEN_BACK, UNCONFIRMED, abandons_at_once,
    ends_transaction,
};
use crate::libsql::fake::{Parts, Routed, at_once, chunked, reply, routed, workspace};
use crate::session::Writes;
use crate::{
    Engine, ExecuteError, Limits, Secret, Session, SessionOptions, TxnState, WriteFate, connect,
    statement_ranges,
};

const BEGIN: &str = r#"{"type":"step_begin","step":0,"cols":[{"name":"x","decltype":null}]}"#;
const BEGIN_NONE: &str = r#"{"type":"step_begin","step":0,"cols":[]}"#;
const ROW: &str = r#"{"type":"row","row":[{"type":"integer","value":"7"}]}"#;
const END: &str = r#"{"type":"step_end","affected_row_count":0,"last_insert_rowid":3}"#;
const FAILED: &str = r#"{"type":"step_error","step":0,"error":{"message":"SQLite error: FOREIGN KEY constraint failed","code":"SQLITE_CONSTRAINT"}}"#;

fn head(baton: &str) -> String {
    format!(r#"{{"baton":"{baton}","base_url":null}}"#)
}

/// An execute that ran.
fn ran() -> Value {
    json!({"type": "ok", "response": {"type": "execute",
        "result": {"cols": [], "rows": [], "affected_row_count": 0}}})
}

/// What sqld describes of `sql`: INSERT, BEGIN IMMEDIATE and a marked DELETE write, `/*unclassed*/`
/// leaves the class out, and each placeholder is a parameter, a bare `?` with no name.
fn describes(sql: &str) -> Value {
    let write = ["INSERT", "BEGIN IMMEDIATE", "\u{feff}DELETE"]
        .iter()
        .any(|w| sql.starts_with(w));
    let params: Vec<Value> = sql
        .split(|c: char| !(c.is_ascii_alphanumeric() || "_?:@$".contains(c)))
        .filter(|word| word.starts_with(['?', ':', '@', '$']))
        .map(|word| json!({"name": (word != "?").then_some(word)}))
        .collect();
    let mut result = json!({"params": params, "cols": [],
        "is_explain": sql.starts_with("EXPLAIN"), "is_readonly": !write});
    if sql.contains("/*unclassed*/") {
        result.as_object_mut().unwrap().remove("is_readonly");
    }
    result
}

/// A scripted sqld. Cursor replies and autocommit answers are used in order, then a one-row read
/// and `true`; a describe answers what `describes` says; a pipeline without `close` gets baton
/// `p<n>`.
/// An execute of `SELECT 1` runs, and any other is refused.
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
                Some("execute") if r["stmt"]["sql"] == "SELECT 1" => ran(),
                Some("execute") => json!({"type": "error", "error":
                    {"message": "table sqlite_master may not be modified", "code": "SQLITE_UNKNOWN"}}),
                Some("describe") if r["sql"].as_str().unwrap_or("").contains("/*unknown*/") => {
                    json!({"type": "error", "error": {"message": "cannot describe", "code": "SQLITE_UNKNOWN"}})
                }
                Some("describe") => {
                    let described = describes(r["sql"].as_str().unwrap_or(""));
                    json!({"type": "ok", "response": {"type": "describe", "result": described}})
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

/// Whether the session ended for `why`. An unknown fate must carry the mark of an unconfirmed
/// write, and any other reason must not.
fn ended_with(e: &Result<(), ExecuteError>, why: &str) -> bool {
    let Err(e) = e else {
        return false;
    };
    let says = matches!(
        e,
        ExecuteError::SessionEnded { reason }
            | ExecuteError::AnswerLost { reason, session_open: false, .. } if reason == why
    );
    says && e.write_unconfirmed() == why.starts_with(UNCONFIRMED)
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
async fn a_cut_read_says_whether_its_columns_came() {
    for held in [false, true] {
        let whole = [&head("c9"), BEGIN];
        let cut = chunked(&whole[..1], false);
        let (_server, mut s) = answering(at_once(cut), held).await;
        let mut script = s.script("SELECT x FROM t");
        let p = script.next().await.unwrap().unwrap();
        let end = p.execute(Limits::default()).await.map(|_| ());
        assert!(
            matches!(
                end,
                Err(ExecuteError::IncompleteResult {
                    rows_delivered: 0,
                    began: false
                })
            ),
            "held {held}, before its columns: {end:?}"
        );

        let cut = chunked(&whole, false);
        let (_server, mut s) = answering(at_once(cut), held).await;
        let mut script = s.script("SELECT x FROM t");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        let end = stream.next_batch().await.map(|_| ());
        assert!(
            matches!(
                end,
                Err(ExecuteError::IncompleteResult {
                    rows_delivered: 0,
                    began: true
                })
            ),
            "held {held}, after its columns: {end:?}"
        );
    }
}

#[tokio::test]
async fn a_write_cut_before_it_began_ends_the_session() {
    let cut = chunked(&[head("c1").as_str()], false);
    let server = routed(hrana(vec![cut], Vec::new())).await;
    let mut s = session(&server).await;
    let (_, end) = read(&mut s, "INSERT INTO t VALUES (1)").await;
    assert!(
        matches!(end, Err(ExecuteError::WriteUnconfirmed)),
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
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

#[tokio::test]
async fn a_cut_commit_with_no_transaction_open_keeps_the_session() {
    for began in [false, true] {
        let c1 = head("c1");
        let lines = [c1.as_str(), BEGIN_NONE];
        let cut = chunked(if began { &lines } else { &lines[..1] }, false);
        let server = routed(hrana(vec![cut], Vec::new())).await;
        let mut s = session(&server).await;
        let (_, end) = read(&mut s, "COMMIT").await;
        assert!(
            matches!(end, Err(ExecuteError::IncompleteResult { .. })),
            "began {began}: {end:?}"
        );
        let (rows, next) = read(&mut s, "SELECT 1").await;
        assert_eq!((rows, next.is_ok()), (1, true), "began {began}: {next:?}");
    }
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

/// A session whose checks answer too late for their caller, after `sql` was run to its check and
/// that call dropped.
async fn dropped_in_the_check(sql: &str) -> Session {
    let inner = hrana(Vec::new(), Vec::new());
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
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        let drained = tokio::time::timeout(Duration::from_millis(300), async {
            while stream.next_batch().await.unwrap().is_some() {}
        })
        .await;
        assert!(drained.is_err(), "the check is still waiting");
    }
    s
}

#[tokio::test]
async fn a_call_dropped_during_the_check_ends_the_session_and_closed_resolves() {
    let mut s = dropped_in_the_check("BEGIN").await;
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, STATE_UNREAD), "{next:?}");
}

/// Described as reads and sent with no baton held, yet each may leave a transaction open or end one.
const READS_THAT_END_THE_SESSION: [(&str, &str); 3] = [
    ("BEGIN", STATE_UNREAD),
    ("SAVEPOINT a", STATE_UNREAD),
    ("\u{feff}COMMIT", UNCONFIRMED),
];

#[tokio::test]
async fn a_described_read_that_ends_the_session_in_its_dropped_check_tells_settle_why() {
    for (sql, why) in READS_THAT_END_THE_SESSION {
        let mut s = dropped_in_the_check(sql).await;
        let settled = s.settle().await;
        assert!(ended_with(&settled, why), "{sql:?}, settle: {settled:?}");
        let again = s.settle().await;
        assert!(again.is_ok(), "{sql:?}, told once: {again:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql:?}, next: {next:?}");
    }
}

#[tokio::test]
async fn a_described_read_that_ends_the_session_in_its_dropped_check_tells_close_why() {
    for (sql, why) in READS_THAT_END_THE_SESSION {
        let closed = dropped_in_the_check(sql).await.close().await;
        assert!(ended_with(&closed, why), "{sql:?}: {closed:?}");
    }
}

#[tokio::test]
async fn an_autocommit_read_dropped_during_the_check_lets_the_session_go_on() {
    let mut s = dropped_in_the_check("SELECT x FROM t").await;
    let settled = s.settle().await;
    assert!(settled.is_ok(), "nothing to tell: {settled:?}");
    let next = s.script("SELECT 1").next().await.unwrap().map(|_| ());
    assert!(next.is_ok(), "{next:?}");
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
        Some(ExecuteError::ReadOnlyViolation { message, .. }) => message,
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

#[test]
fn attach_detach_and_pragma_are_refused_behind_empty_pieces() {
    assert!(refused("; PRAGMA main.table_info(t)").contains("pragma_table_info"));
    assert!(refused(";;/* c */ ATTACH 'x' AS y").contains("ATTACH"));
    assert!(refused("/* c */;;-- d\n ATTACH 'x' AS y").contains("ATTACH"));
    assert!(refused("; DETACH y").contains("DETACH"));
    assert!(keyword_refusal("; SELECT 'PRAGMA'").is_none());
    assert!(keyword_refusal(";").is_none());
}

#[tokio::test]
async fn a_read_only_session_sends_nothing_for_a_pragma_behind_an_empty_piece() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let ws = workspace(&server.url);
    let o = SessionOptions {
        force_read_only: true,
        ..SessionOptions::default()
    };
    let mut s = connect(&ws, ws.declared("t").unwrap(), Some(Secret::new("tok")), o)
        .await
        .unwrap();
    let (_, end) = read(&mut s, "; PRAGMA foreign_keys = 0").await;
    assert!(
        matches!(&end, Err(ExecuteError::ReadOnlyViolation { .. })),
        "{end:?}"
    );
    let seen = server.seen.lock().unwrap();
    assert!(
        !seen
            .iter()
            .any(|(_, body)| body.to_string().contains("PRAGMA foreign_keys")),
        "neither described nor run: {seen:?}"
    );
}

#[tokio::test]
async fn transaction_control_behind_an_empty_piece_is_classified_and_sent_as_written() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session(&server).await;
    for sql in ["; BEGIN", "; COMMIT"] {
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        assert!(p.classification().transaction_control, "{sql}");
        assert_eq!(p.sql(), sql);
        let described = sent(&server, "describe");
        assert_eq!(described.last().unwrap()["requests"][0]["sql"], sql);
    }
}

#[tokio::test]
async fn an_update_behind_an_empty_piece_that_changes_nothing_reports_zero_rows() {
    let none = chunked(&[head("c1").as_str(), BEGIN_NONE, END], true);
    let server = routed(hrana(vec![none], Vec::new())).await;
    let mut s = session(&server).await;
    let sql = "; UPDATE t SET x = 1 WHERE x = 2";
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(Limits::default()).await.unwrap();
    while stream.next_batch().await.unwrap().is_some() {}
    assert_eq!(stream.outcome().unwrap().rows_affected, Some(0));
    let cursors = sent(&server, "cursor");
    assert_eq!(cursors[0]["batch"]["steps"][0]["stmt"]["sql"], sql);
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
    let server = routed(hrana(vec![begin], vec![false, false])).await;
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
    let server = routed(hrana(vec![begin], vec![false, false])).await;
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
    let (open, server) = gated_hrana(cursors, vec![false; 3]).await;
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
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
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

/// A 200 ms drain cap, a transaction open, and `sql` dropped in flight with no head ever coming.
/// The gate must outlive the session, or the server answers.
async fn held_and_unanswered(sql: &str) -> (watch::Sender<bool>, Routed, Session) {
    let (open, server) = gated_hrana(vec![ending_reply("c1")], vec![false]).await;
    open.send_replace(true);
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    open.send_replace(false);
    drop_in_flight(&mut s, &server, sql).await;
    (open, server, s)
}

async fn in_time<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), f)
        .await
        .expect("the call did not end within 5 s")
}

#[tokio::test]
async fn a_held_write_whose_head_never_comes_is_no_unconfirmed_write() {
    let (_open, _server, mut s) = held_and_unanswered(FAILED_WRITE).await;
    let settled = in_time(s.settle()).await;
    assert!(ended_with(&settled, UNANSWERED), "settle: {settled:?}");
    let again = in_time(s.settle()).await;
    assert!(again.is_ok(), "told twice: {again:?}");

    let (_open, _server, s) = held_and_unanswered(FAILED_WRITE).await;
    let closed = in_time(s.close()).await;
    assert!(ended_with(&closed, UNANSWERED), "close: {closed:?}");

    let (_open, server, mut s) = held_and_unanswered(FAILED_WRITE).await;
    let before = sent(&server, "cursor").len();
    let (_, next) = in_time(read(&mut s, "SELECT 1")).await;
    assert!(ended_with(&next, UNANSWERED), "next: {next:?}");
    assert_eq!(sent(&server, "cursor").len(), before, "it was sent");
}

#[tokio::test]
async fn a_commit_whose_head_never_comes_stays_unconfirmed() {
    for sql in ["COMMIT", "END", "RELEASE sp"] {
        let (_open, _server, mut s) = held_and_unanswered(sql).await;
        let settled = in_time(s.settle()).await;
        assert!(
            matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
            "{sql}: {settled:?}"
        );
    }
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
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
        "an autocommit write may have committed, so its fate is unknown: {settled:?}"
    );
    assert!(
        took < Duration::from_millis(1400),
        "one cap, not two: {took:?}"
    );
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
}

#[tokio::test]
async fn a_read_whose_cut_closes_the_session_is_never_an_unconfirmed_write() {
    let rows = chunked(&[head("c1").as_str(), BEGIN, ROW, ROW], true);
    let server = routed(hrana(vec![rows], Vec::new())).await;
    let mut s = session(&server).await;
    {
        let mut script = s.script("SELECT x FROM t");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(1, OnTruncate::Close)).await.unwrap();
        while stream.next_batch().await.unwrap().is_some() {}
        assert!(stream.outcome().unwrap().truncated);
    }
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
}

/// A cursor reply that sends `lines` and then stalls past any drain cap.
fn stalled(lines: &[&str]) -> Parts {
    let mut parts = at_once(chunked(lines, false));
    parts.push((Duration::from_secs(10), b"0\r\n\r\n".to_vec()));
    parts
}

/// `hrana` with `before` as its first cursor replies and `stall` for the one after them.
fn hrana_then(
    before: Vec<Vec<u8>>,
    autocommit: Vec<bool>,
    stall: Parts,
) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    let at = before.len();
    let stall = Mutex::new(Some(stall));
    let cursors = AtomicUsize::new(0);
    let inner = hrana(before, autocommit);
    move |path, body| {
        if path.ends_with("/v3/cursor")
            && cursors.fetch_add(1, Ordering::SeqCst) == at
            && let Some(parts) = stall.lock().unwrap().take()
        {
            return parts;
        }
        inner(path, body)
    }
}

/// A session at a 200 ms drain cap whose next cursor stalls after `lines`; inside a
/// transaction when `held`.
async fn stalling_session(lines: &[&str], held: bool) -> (Routed, Session) {
    let (before, autocommit) = if held {
        (vec![ending_reply("c1")], vec![false])
    } else {
        (Vec::new(), Vec::new())
    };
    let server = routed(hrana_then(before, autocommit, stalled(lines))).await;
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

/// Owes `sql`, whose body stalls after its columns, and settles it past the cap; later calls
/// then answer `SessionClosed` whatever the cap said.
async fn owed_past_the_cap(sql: &str, held: bool) -> Result<(), ExecuteError> {
    let head = head("c9");
    let (_server, mut s) = stalling_session(&[head.as_str(), BEGIN_NONE], held).await;
    owe_write(&mut s, sql).await;
    let settled = s.settle().await;
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
    settled
}

#[tokio::test]
async fn an_owed_autocommit_write_past_the_cap_closes_the_session_its_fate_unknown() {
    let settled = owed_past_the_cap(FAILED_WRITE, false).await;
    assert!(
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
        "{settled:?}"
    );
}

#[tokio::test]
async fn an_owed_write_inside_a_transaction_past_the_cap_is_rolled_back() {
    let settled = owed_past_the_cap(FAILED_WRITE, true).await;
    assert!(
        matches!(settled, Err(ExecuteError::StoppedAtDrainCap)),
        "{settled:?}"
    );
}

#[tokio::test]
async fn a_statement_that_ends_the_transaction_past_the_cap_closes_the_session() {
    for sql in ["/* c */ COMMIT", "end", "RELEASE sp", "; COMMIT"] {
        let settled = owed_past_the_cap(sql, true).await;
        assert!(
            matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
            "{sql}: {settled:?}"
        );
    }
}

#[tokio::test]
async fn a_rollback_past_the_cap_is_rolled_back() {
    let settled = owed_past_the_cap("ROLLBACK", true).await;
    assert!(
        matches!(settled, Err(ExecuteError::StoppedAtDrainCap)),
        "{settled:?}"
    );
}

/// Runs a write with RETURNING under a one-row `Drain` limit, its body stalling after two rows.
async fn truncated_past_the_cap(held: bool) -> Result<(), ExecuteError> {
    let head = head("c9");
    let (_server, mut s) = stalling_session(&[head.as_str(), BEGIN, ROW, ROW], held).await;
    let end = {
        let mut script = s.script("INSERT INTO t VALUES (1) RETURNING x");
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
        loop {
            match stream.next_batch().await {
                Ok(Some(_)) => {}
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        }
    };
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
    end
}

#[tokio::test]
async fn a_truncated_autocommit_write_past_the_cap_closes_the_session_its_fate_unknown() {
    let end = truncated_past_the_cap(false).await;
    assert!(
        matches!(end, Err(ExecuteError::WriteUnconfirmed)),
        "{end:?}"
    );
}

#[tokio::test]
async fn a_truncated_write_inside_a_transaction_past_the_cap_is_rolled_back() {
    let end = truncated_past_the_cap(true).await;
    assert!(
        matches!(end, Err(ExecuteError::StoppedAtDrainCap)),
        "{end:?}"
    );
}

#[test]
fn only_commit_end_and_release_end_the_transaction() {
    for sql in [
        "COMMIT",
        "commit transaction",
        "END",
        "End Transaction",
        "RELEASE",
        "RELEASE SAVEPOINT x",
        "-- note\n/* c */ commit",
        "; COMMIT",
        ";;/* c */ END",
        "; RELEASE sp",
        "-- c\n; COMMIT",
        "/* c */;;-- d\n commit",
        // No keyword can be read, so it may be any of them.
        "\u{feff}COMMIT",
        ";",
        "",
    ] {
        assert!(ends_transaction(sql), "{sql}");
    }
    for sql in [
        "ROLLBACK",
        "BEGIN",
        "SELECT 1",
        "SAVEPOINT x",
        "INSERT INTO t VALUES (1)",
        "; ROLLBACK",
        "; SELECT 1",
    ] {
        assert!(!ends_transaction(sql), "{sql}");
    }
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
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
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
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

// A write stopped by Cancel or the statement timeout after its cursor request went out and
// before its response head waits a short grace for the server's own answer.

use super::UNANSWERED;
use crate::session::Outcome;

/// A drain bound well past the stop grace, so the grace is its full second and the drain
/// cap is never what a test meets.
const ROOMY_DRAIN: Duration = Duration::from_secs(5);

const AFFECTING: &str = r#"{"type":"step_end","affected_row_count":1,"last_insert_rowid":3}"#;

fn affecting_reply(baton: &str) -> Vec<u8> {
    chunked(&[head(baton).as_str(), BEGIN_NONE, AFFECTING], true)
}

/// Runs `sql` to its outcome, stops it by `stop` once its request has reached the server, and
/// runs `after` alongside the rest: the answer, and how long it took from the stop.
async fn stopped_in_flight<F, G>(
    s: &mut Session,
    server: &Routed,
    sql: &str,
    stop: F,
    after: G,
) -> (Result<Outcome, ExecuteError>, Duration)
where
    F: Future<Output = ()>,
    G: Future<Output = ()>,
{
    let before = sent(server, "cursor").len();
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let run = async {
        let mut stream = p.execute(Limits::default()).await?;
        while stream.next_batch().await?.is_some() {}
        Ok::<_, ExecuteError>(stream.outcome().cloned().expect("an outcome once done"))
    };
    let mut run = std::pin::pin!(run);
    tokio::select! {
        answer = &mut run => panic!("answered before its head: {answer:?}"),
        () = cursors_seen(server, before + 1) => {}
    }
    stop.await;
    let started = Instant::now();
    let (answer, ()) = tokio::join!(run, after);
    (answer, started.elapsed())
}

async fn open_after(open: &watch::Sender<bool>, after: Duration) {
    tokio::time::sleep(after).await;
    open.send_replace(true);
}

#[tokio::test]
async fn a_write_cancelled_before_its_head_returns_its_own_answer_within_the_grace() {
    let (open, server) = gated_hrana(vec![affecting_reply("c1")], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let opened = open_after(&open, Duration::from_millis(50));
    let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, opened).await;
    let outcome = answer.expect("the server's answer stands");
    assert_eq!(outcome.rows_affected, Some(1), "{outcome:?}");
    assert!(
        sent(&server, "get_autocommit")
            .iter()
            .any(|b| b["baton"] == "c1"),
        "its answer was checked on its own stream"
    );
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the next statement runs: {end:?}"
    );
}

#[tokio::test]
async fn a_failing_write_cancelled_before_its_head_returns_its_own_error() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let opened = open_after(&open, Duration::from_millis(50));
    let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, opened).await;
    let answer = answer.map(|_| ());
    assert!(constraint(&answer), "{answer:?}");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
}

#[tokio::test]
async fn a_write_timed_out_before_its_head_returns_its_own_answer_within_the_grace() {
    let (open, server) = gated_hrana(vec![affecting_reply("c1")], Vec::new()).await;
    let mut s = timed_session(&server, Duration::from_millis(100)).await;
    let opened = open_after(&open, Duration::from_millis(150));
    let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, async {}, opened).await;
    let outcome = answer.expect("the server's answer stands");
    assert_eq!(outcome.rows_affected, Some(1), "{outcome:?}");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the next statement runs: {end:?}"
    );
}

#[tokio::test]
async fn a_write_whose_head_misses_the_grace_ends_the_session_unanswered() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let (answer, took) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, async {}).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_millis(2500),
        "the call waits out the grace and no more: {took:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), s.closed())
        .await
        .expect("closed() resolves");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

#[tokio::test]
async fn a_held_write_cancelled_before_its_head_keeps_the_transaction_on_the_new_baton() {
    let cursors = vec![ending_reply("c1"), ending_reply("c2")];
    let (open, server) = gated_hrana(cursors, vec![false; 3]).await;
    open.send_replace(true);
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    open.send_replace(false);
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let opened = open_after(&open, Duration::from_millis(50));
    let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, opened).await;
    answer.expect("the server's answer stands");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!((rows, end.is_ok()), (1, true), "{end:?}");
    assert_eq!(
        sent(&server, "cursor")[2]["baton"],
        "p3",
        "the next statement rides the check's baton"
    );
}

#[tokio::test]
async fn a_held_write_whose_body_stalls_past_the_grace_is_stopped_and_its_stream_closed() {
    let (open, gate) = watch::channel(true);
    let inner = hrana(vec![ending_reply("c1")], vec![false]);
    let server = gated(gate, move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") && body["baton"] == "p1" {
            return vec![
                (Duration::ZERO, chunked(&[head("c2").as_str()], false)),
                (Duration::from_secs(10), b"0\r\n\r\n".to_vec()),
            ];
        }
        inner(path, body)
    })
    .await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    open.send_replace(false);
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let opened = open_after(&open, Duration::from_millis(50));
    let (answer, took) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, opened).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(took < Duration::from_millis(2500), "{took:?}");
    assert!(
        eventually(&server, "close", "c2").await,
        "the stalled statement's stream is closed, which rolls its transaction back"
    );
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, DROPPED), "{next:?}");
}

#[tokio::test]
async fn a_second_cancel_gives_up_the_grace_at_once() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let again = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        cancel.cancel();
    };
    let (answer, took) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, again).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(took < Duration::from_millis(750), "{took:?}");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

#[tokio::test]
async fn a_call_dropped_in_its_grace_leaves_the_head_for_settle() {
    let (open, server) = gated_hrana(vec![failing_reply("c1")], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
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
        let early = tokio::time::timeout(Duration::from_millis(50), &mut execute).await;
        assert!(early.is_err(), "the call is still in its grace");
    }
    open.send_replace(true);
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
}

#[tokio::test]
async fn a_read_cancelled_before_its_head_returns_at_once() {
    let (_open, server) = gated_hrana(Vec::new(), Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    let stop = async { cancel.cancel() };
    let (answer, took) =
        stopped_in_flight(&mut s, &server, "SELECT x FROM t", stop, async {}).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(took < Duration::from_millis(600), "{took:?}");
    tokio::time::timeout(Duration::from_secs(1), s.settle())
        .await
        .expect("nothing is left to settle")
        .expect("a read writes nothing");
}

/// A front for `upstream` that takes no connection while `stall` holds `true`. Its accept queue
/// is one deep, so once it is full a new connection hangs in its dial.
async fn stalling_front(upstream: &str, mut stall: watch::Receiver<bool>) -> String {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(1).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        loop {
            if stall.wait_for(|stalled| !*stalled).await.is_err() {
                return;
            }
            let Ok((mut client, _)) = listener.accept().await else {
                return;
            };
            let upstream = upstream.clone();
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::TcpStream::connect(upstream).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
            });
        }
    });
    url
}

#[tokio::test]
async fn a_write_cancelled_before_its_request_left_keeps_the_session() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let (stall, stalled) = watch::channel(false);
    let front = Routed {
        url: stalling_front(&server.url, stalled).await,
        seen: Arc::clone(&server.seen),
    };
    let mut s = drained_session(&front, ROOMY_DRAIN).await;
    let cancel = s.cancel_handle();
    {
        let mut script = s.script(FAILED_WRITE);
        let p = script.next().await.unwrap().unwrap();
        // Fills the front's accept queue, so the statement's own dial cannot complete.
        stall.send_replace(true);
        let addr = front.url.trim_start_matches("http://");
        let mut fillers = Vec::new();
        loop {
            let dial = tokio::net::TcpStream::connect(addr);
            match tokio::time::timeout(Duration::from_millis(200), dial).await {
                Ok(filler) => fillers.push(filler.unwrap()),
                Err(_) => break,
            }
            assert!(fillers.len() < 16, "the front's accept queue never filled");
        }
        let stop = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        };
        let started = Instant::now();
        let (answer, ()) = tokio::join!(p.execute(Limits::default()), stop);
        let answer = answer.map(|_| ()).err();
        assert!(
            matches!(answer, Some(ExecuteError::Cancelled)),
            "{answer:?}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "nothing was sent, so there is no grace: {:?}",
            started.elapsed()
        );
    }
    assert!(
        sent(&server, "cursor").is_empty(),
        "the statement never left"
    );
    stall.send_replace(false);
    let (rows, end) = read(&mut s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
}

// The same grace for a write stopped once its response has started.

/// When a test's late entries follow the ones before them: well after the stop, well inside
/// the grace.
const LATE: Duration = Duration::from_millis(300);
/// How long after the columns a test cancels.
const SOON: Duration = Duration::from_millis(50);
const RETURNING: &str = "INSERT INTO t VALUES (1) RETURNING x";

/// The cases that decide what a statement cut short says of its fate.
const FATES: [(&str, bool, &str); 3] = [
    (RETURNING, false, UNCONFIRMED),
    (RETURNING, true, DROPPED),
    ("COMMIT", true, UNCONFIRMED),
];

/// A cursor reply of `first`, then `LATE` after it `rest`, then `last` after `hold`.
fn late(first: &[&str], rest: &[&str], (hold, last): (Duration, &[u8])) -> Parts {
    let body = chunked(rest, false);
    let at = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    vec![
        (Duration::ZERO, chunked(first, false)),
        (LATE, body[at..].to_vec()),
        (hold, last.to_vec()),
    ]
}

/// A body that ends as it should.
const WHOLE: (Duration, &[u8]) = (Duration::ZERO, b"0\r\n\r\n");
/// A body whose connection closes with no terminating chunk.
const BROKEN: (Duration, &[u8]) = (Duration::ZERO, b"");
/// A body that stalls well past any grace.
const STALLS: (Duration, &[u8]) = (Duration::from_secs(10), b"");

/// A session at a roomy drain bound whose next cursor answers `parts`; inside a transaction,
/// still open after that statement, when `held`.
async fn answering(parts: Parts, held: bool) -> (Routed, Session) {
    let (before, autocommit) = if held {
        (vec![ending_reply("c1")], vec![false, false])
    } else {
        (Vec::new(), Vec::new())
    };
    let server = routed(hrana_then(before, autocommit, parts)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

/// How a statement stopped after its columns ended.
#[derive(Debug)]
struct Stopped {
    rows: usize,
    answer: Result<Outcome, ExecuteError>,
    /// From the columns to the answer.
    took: Duration,
    /// What a later `extend` says.
    extend: Result<(), crate::ExtendError>,
}

/// Runs `sql` under `limits` to its columns, then to its end with `stop` alongside.
async fn stopped_after_columns<F: Future<Output = ()>>(
    s: &mut Session,
    sql: &str,
    limits: Limits,
    stop: F,
) -> Stopped {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limits).await.expect("the columns arrive");
    let started = Instant::now();
    let mut rows = 0;
    let run = async {
        let end = loop {
            match stream.next_batch().await {
                Ok(Some(b)) => rows += b.len(),
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        (end, started.elapsed())
    };
    let ((end, took), ()) = tokio::join!(run, stop);
    let answer = end.map(|()| stream.outcome().cloned().expect("an outcome once done"));
    let extend = stream.extend(None).await;
    Stopped {
        rows,
        answer,
        took,
        extend,
    }
}

/// `stopped_after_columns` with a cancel `SOON` after the columns.
async fn cancelled_after_columns(s: &mut Session, sql: &str, limits: Limits) -> Stopped {
    let handle = s.cancel_handle();
    stopped_after_columns(s, sql, limits, async {
        tokio::time::sleep(SOON).await;
        handle.cancel();
    })
    .await
}

/// The session runs another statement.
async fn goes_on(s: &mut Session) {
    let (rows, end) = read(s, "SELECT 1").await;
    assert_eq!(
        (rows, end.is_ok()),
        (1, true),
        "the session goes on: {end:?}"
    );
}

/// The answer came once the one second grace was over, and not long after it.
fn waited_out_the_grace(took: Duration) {
    assert!(
        took >= Duration::from_millis(900) && took < Duration::from_millis(2500),
        "the call waits out the grace and no more: {took:?}"
    );
}

#[tokio::test]
async fn a_write_cancelled_after_its_head_returns_its_own_answer() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN_NONE], &[AFFECTING], WHOLE);
    let (server, mut s) = answering(parts, false).await;
    let seen = cancelled_after_columns(&mut s, FAILED_WRITE, Limits::default()).await;
    let affected = seen.answer.as_ref().ok().and_then(|o| o.rows_affected);
    assert_eq!(affected, Some(1), "the server's answer stands: {seen:?}");
    assert!(
        sent(&server, "get_autocommit")
            .iter()
            .any(|b| b["baton"] == "c1"),
        "its answer was checked on its own stream"
    );
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_write_timed_out_after_its_head_returns_its_own_answer() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN_NONE], &[AFFECTING], WHOLE);
    let server = routed(hrana_paced(parts)).await;
    let mut s = timed_session(&server, Duration::from_millis(100)).await;
    let seen = stopped_after_columns(&mut s, FAILED_WRITE, Limits::default(), async {}).await;
    let affected = seen.answer.as_ref().ok().and_then(|o| o.rows_affected);
    assert_eq!(affected, Some(1), "the server's answer stands: {seen:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_failing_write_cancelled_after_its_head_returns_its_own_error() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN_NONE], &[FAILED], WHOLE);
    let (_server, mut s) = answering(parts, false).await;
    let seen = cancelled_after_columns(&mut s, FAILED_WRITE, Limits::default()).await;
    assert!(constraint(&seen.answer.map(|_| ())));
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_write_cancelled_between_its_head_and_its_columns_returns_its_own_answer() {
    let c1 = head("c1");
    let parts = late(&[&c1], &[BEGIN_NONE, AFFECTING], WHOLE);
    let (server, mut s) = answering(parts, false).await;
    let cancel = s.cancel_handle();
    // Long enough for the head to be read, so the stop meets the wait for the columns.
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    };
    let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, async {}, stop).await;
    let outcome = answer.expect("the server's answer stands");
    assert_eq!(outcome.rows_affected, Some(1), "{outcome:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_write_whose_end_misses_the_grace_says_whether_it_was_rolled_back() {
    for (sql, held, why) in FATES {
        let c9 = head("c9");
        let (server, mut s) = answering(stalled(&[&c9, BEGIN, ROW]), held).await;
        let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
        assert!(
            matches!(seen.answer, Err(ExecuteError::Cancelled)),
            "{sql}: {seen:?}"
        );
        assert_eq!(seen.rows, 1, "{sql}: the row before the stop is delivered");
        waited_out_the_grace(seen.took);
        assert!(
            eventually(&server, "close", "c9").await,
            "{sql}: the cut stream is closed"
        );
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql}, held {held}: {next:?}");
    }
}

#[tokio::test]
async fn a_commit_described_as_a_read_still_gets_the_grace() {
    let c9 = head("c9");
    let parts = late(&[&c9, BEGIN_NONE], &[END], WHOLE);
    // Open after the BEGIN, and no longer after the COMMIT.
    let server = routed(hrana_then(vec![ending_reply("c1")], vec![false], parts)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let seen = cancelled_after_columns(&mut s, "COMMIT", Limits::default()).await;
    assert!(seen.answer.is_ok(), "{seen:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_statement_of_unknown_class_gets_the_grace() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN_NONE], &[AFFECTING], WHOLE);
    let (_server, mut s) = answering(parts, false).await;
    let sql = "/*unknown*/ INSERT INTO t VALUES (1)";
    let writes = {
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        p.classification().writes
    };
    assert_eq!(writes, Writes::Unknown);
    let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
    let affected = seen.answer.as_ref().ok().and_then(|o| o.rows_affected);
    assert_eq!(affected, Some(1), "the server's answer stands: {seen:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_statement_that_cannot_land_stops_at_once_after_its_head() {
    for (sql, held) in [
        ("SELECT x FROM t", true),
        ("ROLLBACK", true),
        ("SELECT x FROM t", false),
    ] {
        let c9 = head("c9");
        let (_server, mut s) = answering(stalled(&[&c9, BEGIN]), held).await;
        let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
        assert!(
            matches!(seen.answer, Err(ExecuteError::Cancelled)),
            "{sql}: {seen:?}"
        );
        assert!(seen.took < Duration::from_millis(700), "{sql}: {seen:?}");
        if held {
            let (_, next) = read(&mut s, "SELECT 1").await;
            assert!(ended_with(&next, DROPPED), "{sql}: {next:?}");
        } else {
            goes_on(&mut s).await;
        }
    }
}

#[tokio::test]
async fn a_second_cancel_after_the_head_gives_up_the_grace_at_once() {
    let c9 = head("c9");
    let (_server, mut s) = answering(stalled(&[&c9, BEGIN_NONE]), false).await;
    let handle = s.cancel_handle();
    let twice = async {
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            handle.cancel();
        }
    };
    let seen = stopped_after_columns(&mut s, FAILED_WRITE, Limits::default(), twice).await;
    assert!(
        matches!(seen.answer, Err(ExecuteError::Cancelled)),
        "{seen:?}"
    );
    assert!(
        seen.took >= Duration::from_millis(290) && seen.took < Duration::from_millis(900),
        "it waits for the second cancel and no longer: {seen:?}"
    );
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

#[tokio::test]
async fn a_cancel_in_the_grace_of_a_timeout_returns_the_timeout() {
    let c9 = head("c9");
    let server = routed(hrana_paced(stalled(&[&c9, BEGIN_NONE]))).await;
    let mut s = timed_session(&server, Duration::from_millis(100)).await;
    let handle = s.cancel_handle();
    let cancel = async {
        tokio::time::sleep(LATE).await;
        handle.cancel();
    };
    let seen = stopped_after_columns(&mut s, FAILED_WRITE, Limits::default(), cancel).await;
    assert!(
        matches!(seen.answer, Err(ExecuteError::Timeout)),
        "{seen:?}"
    );
    assert!(
        seen.took >= Duration::from_millis(290) && seen.took < Duration::from_millis(900),
        "the cancel cuts the timeout's grace short: {seen:?}"
    );
}

/// Cancels a write whose rows never end, before or after its head: the answer, the rows and how
/// long it took from the stop.
async fn flooded(before_head: bool) -> (Result<Outcome, ExecuteError>, usize, Duration) {
    let endless = chunked(&[head("c1").as_str(), BEGIN, ROW], false);
    let (open, server) = gated_hrana(vec![endless], Vec::new()).await;
    let front = Routed {
        url: flooding_for(&server.url, ROW, ROW, 1, Vec::new()).await,
        seen: Arc::clone(&server.seen),
    };
    open.send_replace(!before_head);
    let mut s = drained_session(&front, ROOMY_DRAIN).await;
    let handle = s.cancel_handle();
    let mut script = s.script(RETURNING);
    let p = script.next().await.unwrap().unwrap();
    let mut rows = 0;
    let run = async {
        let mut stream = p.execute(Limits::default()).await?;
        while let Some(b) = stream.next_batch().await? {
            rows += b.len();
        }
        Ok::<_, ExecuteError>(stream.outcome().cloned().expect("an outcome once done"))
    };
    let stop = async {
        cursors_seen(&server, 1).await;
        tokio::time::sleep(SOON).await;
        handle.cancel();
        let stopped = Instant::now();
        if before_head {
            open_after(&open, SOON).await;
        }
        stopped
    };
    let run = async { (run.await, Instant::now()) };
    let both = async { tokio::join!(run, stop) };
    let ((answer, ended), stopped) = tokio::time::timeout(Duration::from_secs(20), both)
        .await
        .expect("rows without end do not outrun the grace");
    (answer, rows, ended - stopped)
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_rows_do_not_outrun_the_grace_of_a_write_stopped_before_its_head() {
    let (answer, rows, took) = flooded(true).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(rows > 0, "rows are delivered in the grace");
    waited_out_the_grace(took);
}

#[tokio::test(flavor = "multi_thread")]
async fn endless_rows_do_not_outrun_the_grace_of_a_write_stopped_after_its_head() {
    let (answer, rows, took) = flooded(false).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(rows > 0, "rows are delivered in the grace");
    waited_out_the_grace(took);
}

#[tokio::test]
async fn entries_already_received_do_not_outlast_the_grace() {
    // One chunk, so the row and the end wait in the cursor once the columns are read.
    let body = [head("c1").as_str(), BEGIN, ROW, END].join("\n");
    let (open, server) = gated_hrana(vec![chunked(&[&body], true)], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let handle = s.cancel_handle();
    let mut script = s.script(RETURNING);
    let p = script.next().await.unwrap().unwrap();
    let stop = async {
        cursors_seen(&server, 1).await;
        handle.cancel();
        open_after(&open, SOON).await;
    };
    let (stream, ()) = tokio::join!(p.execute(Limits::default()), stop);
    let mut stream = stream.expect("the columns arrive in the grace");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let answer = stream.next_batch().await.map(|b| b.map(|b| b.len()));
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
}

fn not_parked(seen: &Stopped) -> bool {
    matches!(seen.extend, Err(crate::ExtendError::NotParked))
}

#[tokio::test]
async fn a_row_limit_met_in_the_grace_is_truncated_at_the_end_and_never_parked() {
    for on in [OnTruncate::Drain, OnTruncate::Park] {
        let c1 = head("c1");
        let parts = late(&[&c1, BEGIN, ROW], &[ROW, ROW, END], WHOLE);
        let (server, mut s) = answering(parts, false).await;
        let seen = cancelled_after_columns(&mut s, RETURNING, limited(1, on)).await;
        let outcome = seen.answer.as_ref().ok();
        assert_eq!(
            outcome.and_then(|o| o.truncated_by),
            Some(crate::session::TruncatedBy::Rows),
            "{on:?}: {seen:?}"
        );
        assert_eq!(seen.rows, 1, "{on:?}: {seen:?}");
        assert!(not_parked(&seen), "{on:?}: {seen:?}");
        assert!(
            sent(&server, "get_autocommit")
                .iter()
                .any(|b| b["baton"] == "c1"),
            "{on:?}: read to its end and checked"
        );
        goes_on(&mut s).await;
    }
}

#[tokio::test]
async fn a_row_limit_met_in_a_grace_that_runs_out_returns_the_stop() {
    for on in [OnTruncate::Drain, OnTruncate::Park] {
        let c9 = head("c9");
        let parts = late(&[&c9, BEGIN, ROW], &[ROW, ROW], STALLS);
        let (_server, mut s) = answering(parts, false).await;
        let seen = cancelled_after_columns(&mut s, RETURNING, limited(1, on)).await;
        assert!(
            matches!(seen.answer, Err(ExecuteError::Cancelled)),
            "{on:?}: {seen:?}"
        );
        assert_eq!(seen.rows, 1, "{on:?}: {seen:?}");
        waited_out_the_grace(seen.took);
        assert!(not_parked(&seen), "{on:?}: {seen:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, UNCONFIRMED), "{on:?}: {next:?}");
    }
}

/// Limits that `ROW`'s one byte of cell data reaches.
fn one_byte(on: OnTruncate) -> Limits {
    Limits {
        max_bytes: Some(1),
        on_truncate: on,
        ..Limits::default()
    }
}

#[tokio::test]
async fn a_byte_limit_met_in_the_grace_is_truncated_at_the_end() {
    for on in [OnTruncate::Drain, OnTruncate::Park] {
        let c1 = head("c1");
        let parts = late(&[&c1, BEGIN, ROW], &[ROW, ROW, END], WHOLE);
        let (_server, mut s) = answering(parts, false).await;
        let seen = cancelled_after_columns(&mut s, RETURNING, one_byte(on)).await;
        let outcome = seen.answer.as_ref().ok();
        assert_eq!(
            outcome.and_then(|o| o.truncated_by),
            Some(crate::session::TruncatedBy::Bytes),
            "{on:?}: {seen:?}"
        );
        assert_eq!(seen.rows, 1, "{on:?}: {seen:?}");
        goes_on(&mut s).await;
    }
}

#[tokio::test]
async fn a_byte_limit_met_in_a_grace_that_runs_out_returns_the_stop() {
    let c9 = head("c9");
    let parts = late(&[&c9, BEGIN, ROW], &[ROW, ROW], STALLS);
    let (_server, mut s) = answering(parts, false).await;
    let seen = cancelled_after_columns(&mut s, RETURNING, one_byte(OnTruncate::Drain)).await;
    assert!(
        matches!(seen.answer, Err(ExecuteError::Cancelled)),
        "{seen:?}"
    );
    assert_eq!(seen.rows, 1, "{seen:?}");
    waited_out_the_grace(seen.took);
}

#[tokio::test]
async fn a_row_limit_under_close_still_closes_the_session_in_the_grace() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN, ROW], &[ROW, ROW, END], WHOLE);
    let (_server, mut s) = answering(parts, false).await;
    let limits = limited(1, OnTruncate::Close);
    let seen = cancelled_after_columns(&mut s, RETURNING, limits).await;
    assert!(
        seen.answer.as_ref().is_ok_and(|o| o.truncated) && seen.rows == 1,
        "{seen:?}"
    );
    // The write was cut before its end, so the next call says it may have been saved, once.
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(
        matches!(next, Err(ExecuteError::WriteUnconfirmed)),
        "{next:?}"
    );
    let (_, later) = read(&mut s, "SELECT 1").await;
    assert!(
        matches!(later, Err(ExecuteError::SessionClosed)),
        "{later:?}"
    );
}

/// `call`, which must answer within five seconds.
async fn promptly<F: Future>(call: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("answers in time")
}

/// Runs `sql` alone under `limits`, which cut its two rows after the first and close the session.
async fn cut_under_close(s: &mut Session, sql: &str, limits: Limits) {
    let mut script = s.script(sql);
    {
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limits).await.unwrap();
        while stream.next_batch().await.unwrap().is_some() {}
        assert!(stream.outcome().unwrap().truncated);
    }
    assert!(script.next().await.is_none(), "the script ends quietly");
}

/// A session that was closed by a cut of `sql`'s rows. `before` answers what it ran first.
async fn closed_by_a_cut(sql: &str, limits: Limits, before: Before) -> (Routed, Session) {
    let rows = chunked(&[head("c9").as_str(), BEGIN, ROW, ROW], true);
    let (mut replies, autocommit) = match before {
        Before::Nothing => (Vec::new(), Vec::new()),
        Before::OwedFailure => (vec![failing_reply("c1")], Vec::new()),
        Before::OpenTransaction => (vec![ending_reply("c1")], vec![false]),
        Before::OwedFailureInTransaction => (
            vec![ending_reply("c1"), failing_reply("c2")],
            vec![false, false],
        ),
    };
    replies.push(rows);
    let server = routed(hrana(replies, autocommit)).await;
    let mut s = session(&server).await;
    match before {
        Before::Nothing => {}
        // The next statement drains it, and its failure stays untold.
        Before::OwedFailure => promptly(owe_write(&mut s, FAILED_WRITE)).await,
        Before::OpenTransaction => promptly(read(&mut s, "BEGIN")).await.1.unwrap(),
        Before::OwedFailureInTransaction => {
            promptly(read(&mut s, "BEGIN")).await.1.unwrap();
            promptly(owe_write(&mut s, FAILED_WRITE)).await;
        }
    }
    promptly(cut_under_close(&mut s, sql, limits)).await;
    (server, s)
}

/// What a session ran before the statement that is cut.
#[derive(Debug, Clone, Copy)]
enum Before {
    Nothing,
    OwedFailure,
    OpenTransaction,
    OwedFailureInTransaction,
}

fn unsaved(e: &Result<(), ExecuteError>) -> bool {
    matches!(e, Err(ExecuteError::WriteUnconfirmed))
}

#[tokio::test]
async fn settle_says_once_that_a_write_cut_under_close_is_unconfirmed() {
    for sql in [RETURNING, "/*unknown*/ UPDATE t SET x = 1 RETURNING x"] {
        for limits in [limited(1, OnTruncate::Close), one_byte(OnTruncate::Close)] {
            let (_server, mut s) = closed_by_a_cut(sql, limits, Before::Nothing).await;
            let settled = promptly(s.settle()).await;
            assert!(unsaved(&settled), "{sql}: {settled:?}");
            promptly(s.settle()).await.expect("told once");
            promptly(s.close()).await.expect("told once");
        }
    }
}

#[tokio::test]
async fn close_says_that_a_write_cut_under_close_is_unconfirmed() {
    let limits = limited(1, OnTruncate::Close);
    let (_server, s) = closed_by_a_cut(RETURNING, limits, Before::Nothing).await;
    let closed = promptly(s.close()).await;
    assert!(unsaved(&closed), "{closed:?}");
}

#[tokio::test]
async fn an_older_failure_does_not_hide_a_write_cut_under_close() {
    let cut = || {
        let limits = limited(1, OnTruncate::Close);
        closed_by_a_cut(RETURNING, limits, Before::OwedFailure)
    };
    let (_server, mut s) = cut().await;
    let settled = promptly(s.settle()).await;
    assert!(unsaved(&settled), "{settled:?}");
    let settled = promptly(s.settle()).await;
    assert!(constraint(&settled), "{settled:?}");
    let (_server, s) = cut().await;
    tells_both(&promptly(s.close()).await);
}

/// `closed` must tell an earlier write's constraint error and that a later write may or may not
/// have been saved.
fn tells_both(closed: &Result<(), ExecuteError>) {
    let Err(
        e @ ExecuteError::AnswerLost {
            reason,
            session_open: false,
            ..
        },
    ) = closed
    else {
        panic!("{closed:?}");
    };
    assert!(e.write_unconfirmed(), "{e}");
    assert!(
        reason.starts_with("an earlier statement failed: ")
            && reason.contains("FOREIGN KEY constraint failed"),
        "{reason}"
    );
}

/// Whether `closed` gives `why` the session ended and, after it, an earlier write's error. As in
/// `ended_with`, only an unknown fate carries the mark of an unconfirmed write.
fn ended_after_a_failure(closed: &Result<(), ExecuteError>, why: &str) -> bool {
    let Err(e) = closed else {
        return false;
    };
    let earlier = format!("{why}; an earlier statement failed: ");
    let says = matches!(
        e,
        ExecuteError::SessionEnded { reason }
            | ExecuteError::AnswerLost { reason, session_open: false, .. }
            if reason.starts_with(&earlier) && reason.contains("FOREIGN KEY constraint failed")
    );
    says && e.write_unconfirmed() == why.starts_with(UNCONFIRMED)
}

#[tokio::test]
async fn a_cut_write_told_by_the_next_statement_is_only_a_closed_session_later() {
    let limits = limited(1, OnTruncate::Close);
    let (_server, mut s) = closed_by_a_cut(RETURNING, limits, Before::Nothing).await;
    let (_, next) = promptly(read(&mut s, "SELECT 1")).await;
    assert!(unsaved(&next), "{next:?}");
    let closed = promptly(s.close()).await;
    assert!(
        matches!(closed, Err(ExecuteError::SessionClosed)),
        "{closed:?}"
    );
}

#[tokio::test]
async fn a_read_cut_under_close_leaves_nothing_to_tell_settle_or_close() {
    for before in [Before::Nothing, Before::OpenTransaction] {
        let limits = limited(1, OnTruncate::Close);
        let (_server, mut s) = closed_by_a_cut(PLAIN, limits, before).await;
        let settled = promptly(s.settle()).await;
        assert!(settled.is_ok(), "{before:?}: {settled:?}");
        let (_server, s) = closed_by_a_cut(PLAIN, limits, before).await;
        let closed = promptly(s.close()).await;
        assert!(closed.is_ok(), "{before:?}: {closed:?}");
    }
}

/// Limits that cut the rows of `closed_by_a_cut` under `Close`, by rows and by bytes.
fn closing_limits() -> [Limits; 2] {
    [limited(1, OnTruncate::Close), one_byte(OnTruncate::Close)]
}

#[tokio::test]
async fn settle_says_once_that_a_write_cut_in_a_transaction_was_rolled_back() {
    for limits in closing_limits() {
        let (_server, mut s) = closed_by_a_cut(RETURNING, limits, Before::OpenTransaction).await;
        let settled = promptly(s.settle()).await;
        assert!(ended_with(&settled, DROPPED), "{settled:?}");
        promptly(s.settle()).await.expect("told once");
        promptly(s.close()).await.expect("told once");
    }
}

#[tokio::test]
async fn close_says_that_a_write_cut_in_a_transaction_was_rolled_back() {
    for limits in closing_limits() {
        let (_server, s) = closed_by_a_cut(RETURNING, limits, Before::OpenTransaction).await;
        let closed = promptly(s.close()).await;
        assert!(ended_with(&closed, DROPPED), "{closed:?}");
    }
}

#[tokio::test]
async fn the_next_statement_names_the_rollback_of_a_cut_in_a_transaction() {
    for sql in [RETURNING, PLAIN] {
        for limits in closing_limits() {
            let (_server, mut s) = closed_by_a_cut(sql, limits, Before::OpenTransaction).await;
            for _ in 0..2 {
                let (_, next) = promptly(read(&mut s, "SELECT 1")).await;
                assert!(ended_with(&next, DROPPED), "{sql}: {next:?}");
            }
        }
    }
}

/// Its keyword commits, or cannot be read, so the open transaction proves no rollback.
#[tokio::test]
async fn a_cut_of_what_may_commit_the_transaction_is_unconfirmed() {
    for sql in ["COMMIT", "END", "RELEASE s", "\u{feff}COMMIT"] {
        let limits = limited(1, OnTruncate::Close);
        let (_server, mut s) = closed_by_a_cut(sql, limits, Before::OpenTransaction).await;
        let settled = promptly(s.settle()).await;
        assert!(unsaved(&settled), "{sql:?}: {settled:?}");
    }
}

#[tokio::test]
async fn a_write_stopped_before_its_head_is_never_parked() {
    let rows = chunked(&[head("c1").as_str(), BEGIN, ROW, ROW, END], true);
    let (open, server) = gated_hrana(vec![rows], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let handle = s.cancel_handle();
    {
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let stop = async {
            cursors_seen(&server, 1).await;
            handle.cancel();
            open_after(&open, SOON).await;
        };
        let (stream, ()) = tokio::join!(p.execute(limited(1, OnTruncate::Park)), stop);
        let mut stream = stream.expect("the columns arrive in the grace");
        while stream.next_batch().await.unwrap().is_some() {}
        assert!(stream.outcome().unwrap().truncated);
        let extended = stream.extend(None).await;
        assert!(
            matches!(extended, Err(crate::ExtendError::NotParked)),
            "{extended:?}"
        );
    }
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_read_of_the_stream_dropped_and_repeated_keeps_the_grace_deadline() {
    let c9 = head("c9");
    let (_server, mut s) = answering(stalled(&[&c9, BEGIN_NONE]), false).await;
    let handle = s.cancel_handle();
    let mut script = s.script(FAILED_WRITE);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(Limits::default()).await.unwrap();
    handle.cancel();
    let started = Instant::now();
    let mut dropped = 0;
    let answer = loop {
        match tokio::time::timeout(Duration::from_millis(100), stream.next_batch()).await {
            Ok(answer) => break answer.map(|_| ()),
            Err(_) => dropped += 1,
        }
        assert!(dropped < 100, "each repeat restarts the grace");
    };
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(dropped > 0, "the call was dropped in its grace");
    waited_out_the_grace(started.elapsed());
}

#[tokio::test]
async fn a_stream_dropped_in_its_grace_is_settled() {
    let c1 = head("c1");
    let parts = late(&[&c1, BEGIN_NONE], &[FAILED], WHOLE);
    let (_server, mut s) = answering(parts, false).await;
    let handle = s.cancel_handle();
    {
        let mut script = s.script(FAILED_WRITE);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        handle.cancel();
        let early = tokio::time::timeout(SOON, stream.next_batch()).await;
        assert!(early.is_err(), "the call is still in its grace");
    }
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_body_broken_in_the_grace_says_whether_the_write_was_rolled_back() {
    for (sql, held, why) in FATES {
        let c9 = head("c9");
        let parts = late(&[&c9, BEGIN, ROW], &[ROW], BROKEN);
        let (_server, mut s) = answering(parts, held).await;
        let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
        assert!(
            matches!(seen.answer, Err(ExecuteError::WriteUnconfirmed)),
            "{sql}, held {held}: {seen:?}"
        );
        assert_eq!(seen.rows, 2, "{sql}: the rows go first");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql}, held {held}: {next:?}");
    }
}

#[tokio::test]
async fn a_cut_write_or_commit_is_unconfirmed_before_and_after_its_columns() {
    let insert = "INSERT INTO t VALUES (1)";
    for (sql, held) in [(insert, false), ("COMMIT", true)] {
        for began in [false, true] {
            let c9 = head("c9");
            let lines = [c9.as_str(), BEGIN_NONE];
            let cut = chunked(if began { &lines } else { &lines[..1] }, false);
            let (_server, mut s) = answering(at_once(cut), held).await;
            let (_, end) = read(&mut s, sql).await;
            assert!(
                matches!(end, Err(ExecuteError::WriteUnconfirmed)),
                "{sql}, began {began}: {end:?}"
            );
            let (_, next) = read(&mut s, "SELECT 1").await;
            assert!(
                ended_with(&next, UNCONFIRMED),
                "{sql}, began {began}: {next:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_write_cut_while_its_unread_rows_drain_is_unconfirmed() {
    let cut = chunked(&[head("c9").as_str(), BEGIN, ROW, ROW], false);
    let (_server, mut s) = answering(at_once(cut), false).await;
    let mut script = s.script(RETURNING);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
    let end = loop {
        match stream.next_batch().await {
            Ok(Some(_)) => {}
            other => break other.map(|_| ()),
        }
    };
    assert!(
        matches!(end, Err(ExecuteError::WriteUnconfirmed)),
        "{end:?}"
    );
}

#[tokio::test]
async fn an_owed_body_that_breaks_says_whether_the_write_was_rolled_back() {
    for (sql, held, why) in FATES {
        let c9 = head("c9");
        let parts = late(&[&c9, BEGIN], &[ROW], BROKEN);
        let (_server, mut s) = answering(parts, held).await;
        owe_write(&mut s, sql).await;
        let settled = s.settle().await;
        assert!(ended_with(&settled, why), "{sql}, held {held}: {settled:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql}, held {held}: {next:?}");
    }
}

/// A loopback proxy to sqld for `upstream`. While `hold` is set no answer byte reaches the
/// client. A client that closes its socket closes the proxy's sqld socket at once too.
async fn holding_proxy(upstream: &str, hold: Arc<AtomicBool>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = upstream.clone();
            let hold = Arc::clone(&hold);
            tokio::spawn(async move {
                let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let up = tokio::io::copy(&mut client_read, &mut server_write);
                let down = async {
                    let mut buffer = vec![0u8; 64 * 1024];
                    while let Ok(read @ 1..) = server_read.read(&mut buffer).await {
                        while hold.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        if client_write.write_all(&buffer[..read]).await.is_err() {
                            return;
                        }
                    }
                };
                // Either side ending drops all four halves, so sqld sees the client's close.
                tokio::select! {
                    _ = up => {}
                    () = down => {}
                }
            });
        }
    });
    url
}

/// The shared sqld, held by one test at a time. Its database has a single write lock, so a test
/// that holds it stalls any other's write past its grace. Every `sqld_` helper here takes this.
struct SqldTurn {
    server: dbento_testkit::LibsqlServer,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl std::ops::Deref for SqldTurn {
    type Target = dbento_testkit::LibsqlServer;

    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

/// Waits for this test's turn on the shared sqld, then makes a fresh table `table` there.
async fn sqld_turn(table: &str) -> SqldTurn {
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    // The handle comes first, so waiting tests keep the one container alive between turns.
    let server = dbento_testkit::libsql_server().await;
    let turn = TURN.lock().await;
    let create = format!("CREATE TABLE {table}(x)");
    server
        .run(&[&format!("DROP TABLE IF EXISTS {table}"), &create])
        .await;
    SqldTurn {
        server,
        _turn: turn,
    }
}

/// A read-write session on `url`, which reaches `server`'s sqld.
async fn sqld_session(
    server: &SqldTurn,
    url: &str,
    timeout: Option<Duration>,
    drain: Option<Duration>,
) -> Session {
    let ws = workspace(url);
    let o = SessionOptions {
        statement_timeout: timeout,
        bounds: TestBounds {
            drain,
            ..TestBounds::default()
        },
        ..SessionOptions::default()
    };
    let token = Secret::new(server.mint(&json!({})));
    connect(&ws, ws.declared("t").unwrap(), Some(token), o)
        .await
        .unwrap()
}

/// The rows of `table`, read on a fresh session straight to sqld.
async fn sqld_rows(server: &SqldTurn, table: &str) -> usize {
    let mut s = sqld_session(server, server.url(), None, None).await;
    let (rows, end) = read(&mut s, &format!("SELECT x FROM {table}")).await;
    end.unwrap();
    let _ = s.close().await;
    rows
}

/// Whether a fresh autocommit write to `table` gets through within 3 s.
async fn sqld_write_lock_free(server: &SqldTurn, table: &str) -> String {
    let mut s = sqld_session(server, server.url(), None, None).await;
    let sql = format!("INSERT INTO {table} VALUES (99)");
    let answer = tokio::time::timeout(Duration::from_secs(3), read(&mut s, &sql)).await;
    format!("{:?}", answer.map(|(_, end)| end))
}

/// A fresh table `table` on a shared sqld, and a session to it through a holding proxy whose
/// grace is 500 ms.
async fn sqld_behind_proxy(
    table: &str,
    timeout: Option<Duration>,
) -> (SqldTurn, Arc<AtomicBool>, Session) {
    let server = sqld_turn(table).await;
    let hold = Arc::new(AtomicBool::new(false));
    let url = holding_proxy(server.url(), Arc::clone(&hold)).await;
    let drain = Some(Duration::from_millis(500));
    let s = sqld_session(&server, &url, timeout, drain).await;
    (server, hold, s)
}

/// Prepares `sql` (its describe passes the proxy), holds the proxy and runs `sql` to its
/// outcome, stopped `stop_at` after it starts by cancel (or by the session's own timeout); the
/// proxy lets answers through `release` after the stop. Then runs `next`.
async fn sqld_stopped(
    s: &mut Session,
    hold: &AtomicBool,
    sql: &str,
    cancel: bool,
    (stop_at, release): (Duration, Duration),
    next: &str,
) -> (Result<Outcome, ExecuteError>, Result<(), ExecuteError>) {
    let handle = s.cancel_handle();
    let answer = {
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        hold.store(true, Ordering::SeqCst);
        let run = async {
            let mut stream = p.execute(Limits::default()).await?;
            while stream.next_batch().await?.is_some() {}
            Ok::<_, ExecuteError>(stream.outcome().cloned().expect("an outcome once done"))
        };
        let stopper = async {
            tokio::time::sleep(stop_at).await;
            if cancel {
                handle.cancel();
            }
            tokio::time::sleep(release).await;
            hold.store(false, Ordering::SeqCst);
        };
        let (answer, ()) = tokio::join!(run, stopper);
        answer
    };
    hold.store(false, Ordering::SeqCst);
    let (_, next) = read(s, next).await;
    (answer, next)
}

const IN_GRACE: (Duration, Duration) = (Duration::from_millis(300), Duration::from_millis(100));
const PAST_GRACE: (Duration, Duration) = (Duration::from_millis(300), Duration::from_secs(1));

/// One INSERT of ten million counted rows (about a second), still running when its grace ends.
fn slow_insert(table: &str) -> String {
    format!(
        "INSERT INTO {table} SELECT count(*) FROM (WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL \
         SELECT x + 1 FROM r WHERE x < 10000000) SELECT x FROM r)"
    )
}

/// A fast autocommit write stopped before its head, whose answer comes within the grace.
async fn sqld_answered_in_grace(table: &str, cancel: bool) {
    let timeout = (!cancel).then_some(Duration::from_millis(300));
    let (server, hold, mut s) = sqld_behind_proxy(table, timeout).await;
    let sql = format!("INSERT INTO {table} VALUES (1)");
    let (answer, next) = sqld_stopped(&mut s, &hold, &sql, cancel, IN_GRACE, "SELECT 1").await;
    let outcome = answer.expect("the server's answer stands");
    assert_eq!(outcome.rows_affected, Some(1), "{outcome:?}");
    next.expect("the session goes on");
    s.close().await.expect("nothing is left unreported");
    assert_eq!(sqld_rows(&server, table).await, 1);
}

#[tokio::test]
async fn sqld_a_fast_write_cancelled_before_its_head_returns_its_answer() {
    sqld_answered_in_grace("grace_cancel_fast", true).await;
}

#[tokio::test]
async fn sqld_a_fast_write_timed_out_before_its_head_returns_its_answer() {
    sqld_answered_in_grace("grace_timeout_fast", false).await;
}

#[tokio::test]
async fn sqld_a_held_write_cancelled_before_its_head_commits_and_frees_the_lock() {
    let (server, hold, mut s) = sqld_behind_proxy("grace_held", None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let sql = "INSERT INTO grace_held VALUES (1)";
    let (answer, commit) = sqld_stopped(&mut s, &hold, sql, true, IN_GRACE, "COMMIT").await;
    answer.expect("the server's answer stands");
    commit.expect("the transaction was kept, so it commits");
    s.close().await.expect("nothing is left unreported");
    assert_eq!(sqld_rows(&server, "grace_held").await, 1);
    let lock = sqld_write_lock_free(&server, "grace_held").await;
    assert!(lock.starts_with("Ok(Ok"), "the write lock is free: {lock}");
}

#[tokio::test]
async fn sqld_a_write_unanswered_past_the_grace_ends_the_session() {
    let (_server, hold, mut s) = sqld_behind_proxy("grace_unanswered", None).await;
    let sql = "INSERT INTO grace_unanswered VALUES (1)";
    let (answer, next) = sqld_stopped(&mut s, &hold, sql, true, PAST_GRACE, "SELECT 1").await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
}

#[tokio::test]
async fn sqld_a_slow_write_unanswered_past_the_grace_is_stopped_on_the_server() {
    let (server, hold, mut s) = sqld_behind_proxy("grace_slow", None).await;
    let sql = slow_insert("grace_slow");
    let early = (Duration::from_millis(100), PAST_GRACE.1);
    let (answer, next) = sqld_stopped(&mut s, &hold, &sql, true, early, "SELECT 1").await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
    assert!(ended_with(&next, UNCONFIRMED), "{next:?}");
    let _ = s.close().await;
    // Lets a statement that sqld ran on past the socket close reach its end before the count.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(sqld_rows(&server, "grace_slow").await, 0);
}

/// A loopback proxy to sqld for `upstream`. Once `armed`, the next answer carrying a
/// `step_begin` is let through up to that entry and the rest is held until `release` holds
/// `true`, or for good once its sender is gone; the proxy disarms itself.
async fn step_holding_proxy(
    upstream: &str,
    armed: Arc<AtomicBool>,
    release: watch::Receiver<bool>,
) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let upstream = upstream.clone();
            let armed = Arc::clone(&armed);
            let mut release = release.clone();
            tokio::spawn(async move {
                let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let up = tokio::io::copy(&mut client_read, &mut server_write);
                let down = async {
                    let mut buffer = vec![0u8; 64 * 1024];
                    while let Ok(read @ 1..) = server_read.read(&mut buffer).await {
                        let chunk = &buffer[..read];
                        // The entry's chunk ends in its line feed and the chunk's own CRLF.
                        let cut = armed.load(Ordering::SeqCst).then(|| {
                            let text = String::from_utf8_lossy(chunk);
                            let at = text.find("\"step_begin\"")?;
                            text[at..].find("\n\r\n").map(|end| at + end + 3)
                        });
                        if let Some(Some(cut)) = cut {
                            armed.store(false, Ordering::SeqCst);
                            let _ = client_write.write_all(&chunk[..cut]).await;
                            if release.wait_for(|open| *open).await.is_err() {
                                std::future::pending::<()>().await;
                            }
                            if client_write.write_all(&chunk[cut..]).await.is_err() {
                                return;
                            }
                            continue;
                        }
                        if client_write.write_all(chunk).await.is_err() {
                            return;
                        }
                    }
                };
                tokio::select! {
                    _ = up => {}
                    () = down => {}
                }
            });
        }
    });
    url
}

/// A fresh table `table` on a shared sqld, and a session to it at a 300 ms drain cap through a
/// step-holding proxy.
async fn sqld_behind_step_hold(table: &str) -> (SqldTurn, Arc<AtomicBool>, Session) {
    let server = sqld_turn(table).await;
    let armed = Arc::new(AtomicBool::new(false));
    // The sender is dropped at once, so what is held never comes.
    let (_, never) = watch::channel(false);
    let url = step_holding_proxy(server.url(), Arc::clone(&armed), never).await;
    let s = sqld_session(&server, &url, None, Some(Duration::from_millis(300))).await;
    (server, armed, s)
}

/// Executes `sql` with the proxy armed, so its end is held, waits until `table` shows `rows`
/// rows to a fresh session (the statement finished on the server), then drops the stream and
/// settles it past the cap.
async fn sqld_settled_with_its_end_held(
    server: &SqldTurn,
    armed: &AtomicBool,
    s: &mut Session,
    (sql, table, rows): (&str, &str, usize),
) -> Result<(), ExecuteError> {
    {
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        armed.store(true, Ordering::SeqCst);
        let stream = p
            .execute(Limits::default())
            .await
            .expect("the head arrives");
        let finished = tokio::time::timeout(Duration::from_secs(30), async {
            while sqld_rows(server, table).await != rows {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
        assert!(finished.is_ok(), "the statement finishes on the server");
        drop(stream);
    }
    s.settle().await
}

/// The rows of `table` other than the lock probe's own 99.
async fn sqld_rows_but_the_probe(server: &SqldTurn, table: &str) -> usize {
    let mut s = sqld_session(server, server.url(), None, None).await;
    let sql = format!("SELECT x FROM {table} WHERE x <> 99");
    let (rows, end) = read(&mut s, &sql).await;
    end.unwrap();
    let _ = s.close().await;
    rows
}

#[tokio::test]
async fn sqld_an_autocommit_write_that_committed_with_its_end_held_closes_the_session() {
    let (server, armed, mut s) = sqld_behind_step_hold("cap_committed").await;
    let sql = slow_insert("cap_committed");
    let settled =
        sqld_settled_with_its_end_held(&server, &armed, &mut s, (&sql, "cap_committed", 1)).await;
    assert!(
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
        "the write committed, so it was not stopped: {settled:?}"
    );
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
    assert_eq!(sqld_rows(&server, "cap_committed").await, 1);
}

#[tokio::test]
async fn sqld_a_write_inside_a_transaction_past_the_cap_is_rolled_back() {
    let (server, hold, mut s) = sqld_behind_proxy("cap_held", None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let sql = slow_insert("cap_held");
    let settled = {
        let mut script = s.script(&sql);
        let p = script.next().await.unwrap().unwrap();
        let stream = p
            .execute(Limits::default())
            .await
            .expect("the head arrives");
        hold.store(true, Ordering::SeqCst);
        drop(stream);
        s.settle().await
    };
    hold.store(false, Ordering::SeqCst);
    assert!(
        matches!(settled, Err(ExecuteError::StoppedAtDrainCap)),
        "{settled:?}"
    );
    let lock = sqld_write_lock_free(&server, "cap_held").await;
    assert!(lock.starts_with("Ok(Ok"), "the write lock is free: {lock}");
    assert_eq!(sqld_rows_but_the_probe(&server, "cap_held").await, 0);
}

#[tokio::test]
async fn sqld_a_commit_whose_answer_is_held_past_the_cap_closes_the_session() {
    let (server, armed, mut s) = sqld_behind_step_hold("cap_commit").await;
    read(&mut s, "BEGIN").await.1.unwrap();
    read(&mut s, "INSERT INTO cap_commit VALUES (1)")
        .await
        .1
        .unwrap();
    let settled =
        sqld_settled_with_its_end_held(&server, &armed, &mut s, ("COMMIT", "cap_commit", 1)).await;
    assert!(
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
        "the commit went through, so nothing was rolled back: {settled:?}"
    );
    assert_eq!(sqld_rows(&server, "cap_commit").await, 1);
}

/// How long after the stop the held end of a statement is let through, well inside its grace.
const END_AFTER_STOP: Duration = Duration::from_millis(200);

/// What a write stopped after its head left behind.
#[derive(Debug)]
struct StoppedAfterHead {
    /// The rows a fresh session saw before the stop, so whether the write had committed by then.
    before: usize,
    answer: Result<Outcome, ExecuteError>,
    next: Result<(), ExecuteError>,
    closed: Result<(), ExecuteError>,
    after: usize,
}

/// Runs one INSERT into a fresh `table` whose head and columns arrive and whose end is held, and
/// stops it while `next_batch` waits: by the session's own `timeout`, else by a cancel. The end
/// is let through `release_after` later, against a 1 s grace. In a transaction (`held`) the next
/// statement is COMMIT, outside one a read.
async fn sqld_stopped_after_its_head(
    table: &str,
    timeout: Option<Duration>,
    held: bool,
    release_after: Duration,
) -> StoppedAfterHead {
    let server = sqld_turn(table).await;
    let armed = Arc::new(AtomicBool::new(false));
    let (release, released) = watch::channel(false);
    let url = step_holding_proxy(server.url(), Arc::clone(&armed), released).await;
    let mut s = sqld_session(&server, &url, timeout, Some(Duration::from_secs(1))).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    let handle = s.cancel_handle();
    let (before, answer) = {
        let mut script = s.script(&format!("INSERT INTO {table} VALUES (1)"));
        let p = script.next().await.unwrap().unwrap();
        armed.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let mut stream = p
            .execute(Limits::default())
            .await
            .expect("the head arrives");
        assert!(!armed.load(Ordering::SeqCst), "the end is held");
        let run = async {
            while stream.next_batch().await?.is_some() {}
            Ok::<_, ExecuteError>(stream.outcome().cloned().expect("an outcome once done"))
        };
        let stopper = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let before = sqld_rows(&server, table).await;
            match timeout {
                Some(timeout) => {
                    let left = timeout.checked_sub(started.elapsed());
                    tokio::time::sleep(left.expect("the count ends before the timeout")).await;
                }
                None => handle.cancel(),
            }
            tokio::time::sleep(release_after).await;
            release.send_replace(true);
            before
        };
        let (answer, before) = tokio::join!(run, stopper);
        (before, answer)
    };
    let next = if held { "COMMIT" } else { "SELECT 1" };
    let (_, next) = read(&mut s, next).await;
    let closed = s.close().await;
    let after = sqld_rows(&server, table).await;
    StoppedAfterHead {
        before,
        answer,
        next,
        closed,
        after,
    }
}

/// The server's own answer stands, the session goes on and the row is there.
fn assert_answered_after_its_stop(seen: &StoppedAfterHead) {
    let affected = seen.answer.as_ref().ok().and_then(|o| o.rows_affected);
    assert_eq!(affected, Some(1), "the server's answer stands: {seen:?}");
    assert!(seen.next.is_ok(), "the session goes on: {seen:?}");
    assert!(seen.closed.is_ok(), "nothing is left unreported: {seen:?}");
    assert_eq!(seen.after, 1, "the row is there: {seen:?}");
}

#[tokio::test]
async fn sqld_a_committed_write_cancelled_after_its_head_returns_its_answer() {
    let seen = sqld_stopped_after_its_head("head_cancel", None, false, END_AFTER_STOP).await;
    assert_eq!(seen.before, 1, "it committed before the stop: {seen:?}");
    assert_answered_after_its_stop(&seen);
}

#[tokio::test]
async fn sqld_a_committed_write_timed_out_after_its_head_returns_its_answer() {
    // Room for the count before the stop on a loaded machine.
    let timeout = Some(Duration::from_secs(3));
    let seen = sqld_stopped_after_its_head("head_timeout", timeout, false, END_AFTER_STOP).await;
    assert_eq!(seen.before, 1, "it committed before the stop: {seen:?}");
    assert_answered_after_its_stop(&seen);
}

#[tokio::test]
async fn sqld_a_held_write_cancelled_after_its_head_keeps_the_transaction() {
    let seen = sqld_stopped_after_its_head("head_held", None, true, END_AFTER_STOP).await;
    assert_eq!(seen.before, 0, "it is not committed yet: {seen:?}");
    assert_answered_after_its_stop(&seen);
}

#[tokio::test]
async fn sqld_a_committed_write_whose_end_misses_the_grace_is_unconfirmed() {
    let late = Duration::from_secs(2);
    let seen = sqld_stopped_after_its_head("head_late", None, false, late).await;
    assert_eq!(seen.before, 1, "it committed before the stop: {seen:?}");
    assert!(
        matches!(seen.answer, Err(ExecuteError::Cancelled)),
        "{seen:?}"
    );
    assert!(ended_with(&seen.next, UNCONFIRMED), "{seen:?}");
    assert_eq!(seen.after, 1, "the row is there: {seen:?}");
}

// A statement that ends the transaction, sent on its baton, whose own answer never comes: the
// server may have committed it, so no reason may promise a rollback.

/// Every statement that may commit the open transaction.
const ENDS: [&str; 3] = ["COMMIT", "END", "RELEASE s"];

/// What a proxy answers when it gives up on its upstream.
fn gateway_error(status: &str) -> Vec<u8> {
    let page =
        format!("<html><head><title>{status}</title></head><body><h1>{status}</h1></body></html>");
    reply(status, "content-type: text/html\r\n", &page)
}

/// A session inside a transaction whose next statement gets `answer` for its cursor request once
/// the gate, open at first, lets it through; an empty `answer` closes the socket unanswered.
async fn ending_on(answer: Vec<u8>) -> (watch::Sender<bool>, Routed, Session) {
    let (open, gate) = watch::channel(true);
    let inner = hrana(vec![ending_reply("c1")], vec![false]);
    let server = gated(gate, move |path: &str, body: &Value| {
        if path.ends_with("/v3/cursor") && body["baton"] == "p1" {
            return at_once(answer.clone());
        }
        inner(path, body)
    })
    .await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    (open, server, s)
}

/// How a call that sent a transaction's end stopped waiting for its answer.
#[derive(Debug, Clone, Copy)]
enum Caller {
    Waits,
    Cancels,
    Drops,
}

/// Sends each of `statements` under `caller` and answers it with `answer`; the call's error (or
/// its settle's, once dropped) and the next call's must both end the session with `why`.
async fn assert_ends_with(caller: Caller, statements: &[&str], answer: Vec<u8>, why: &str) {
    let mut wrong = Vec::new();
    for sql in statements {
        let (open, server, mut s) = ending_on(answer.clone()).await;
        let end = match caller {
            Caller::Waits => read(&mut s, sql).await.1,
            Caller::Cancels => {
                open.send_replace(false);
                let cancel = s.cancel_handle();
                let stop = async { cancel.cancel() };
                let opened = open_after(&open, Duration::from_millis(50));
                let (answer, _) = stopped_in_flight(&mut s, &server, sql, stop, opened).await;
                answer.map(|_| ())
            }
            Caller::Drops => {
                open.send_replace(false);
                drop_in_flight(&mut s, &server, sql).await;
                open.send_replace(true);
                s.settle().await
            }
        };
        let (_, next) = read(&mut s, "SELECT 1").await;
        if !ended_with(&end, why) || !ended_with(&next, why) {
            wrong.push(format!("{sql}: {end:?}, then {next:?}"));
        }
    }
    assert!(wrong.is_empty(), "{caller:?}:\n{}", wrong.join("\n"));
}

/// `UNCONFIRMED` with the HTTP status that came instead of the server's own answer.
fn unconfirmed(status: u16) -> String {
    format!("{UNCONFIRMED} (HTTP {status})")
}

/// What a refusal inside a transaction says.
fn refused_in_transaction(status: u16) -> String {
    format!(
        "the server refused the request inside an open transaction (HTTP {status}); \
         the transaction was rolled back"
    )
}

#[tokio::test]
async fn a_transaction_end_whose_socket_closes_unanswered_is_unconfirmed() {
    assert_ends_with(Caller::Waits, &ENDS, Vec::new(), UNCONFIRMED).await;
}

#[test]
fn an_unknown_end_says_once_that_the_session_closed_and_to_check() {
    for reason in [UNCONFIRMED.to_owned(), unconfirmed(502)] {
        let text = ExecuteError::answer_lost(reason, false).to_string();
        assert_eq!(text.matches("closed").count(), 1, "{text}");
        assert_eq!(text.matches("check").count(), 1, "{text}");
        assert!(!text.contains("session ended"), "{text}");
    }
}

/// A held write whose answer never came is rolled back, so nothing says it may be saved.
#[test]
fn an_unanswered_statement_in_a_transaction_only_says_it_is_rolled_back() {
    assert!(UNANSWERED.contains("rolled back"), "{UNANSWERED}");
    assert!(!UNANSWERED.contains("unknown"), "{UNANSWERED}");
}

#[tokio::test]
async fn a_transaction_end_cancelled_whose_socket_closes_in_the_grace_is_unconfirmed() {
    assert_ends_with(Caller::Cancels, &ENDS, Vec::new(), UNCONFIRMED).await;
}

#[tokio::test]
async fn a_transaction_end_dropped_before_its_head_whose_socket_closes_is_unconfirmed() {
    assert_ends_with(Caller::Drops, &ENDS, Vec::new(), UNCONFIRMED).await;
}

#[tokio::test]
async fn a_transaction_end_answered_with_a_502_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Waits,
        &ENDS,
        gateway_error("502 Bad Gateway"),
        &unconfirmed(502),
    )
    .await;
}

#[tokio::test]
async fn a_transaction_end_answered_with_a_504_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Waits,
        &ENDS,
        gateway_error("504 Gateway Timeout"),
        &unconfirmed(504),
    )
    .await;
}

#[tokio::test]
async fn a_transaction_end_cancelled_and_answered_with_a_502_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Cancels,
        &ENDS,
        gateway_error("502 Bad Gateway"),
        &unconfirmed(502),
    )
    .await;
}

#[tokio::test]
async fn a_transaction_end_cancelled_and_answered_with_a_504_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Cancels,
        &ENDS,
        gateway_error("504 Gateway Timeout"),
        &unconfirmed(504),
    )
    .await;
}

#[tokio::test]
async fn a_transaction_end_dropped_and_answered_with_a_502_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Drops,
        &ENDS,
        gateway_error("502 Bad Gateway"),
        &unconfirmed(502),
    )
    .await;
}

#[tokio::test]
async fn a_transaction_end_dropped_and_answered_with_a_504_page_is_unconfirmed() {
    assert_ends_with(
        Caller::Drops,
        &ENDS,
        gateway_error("504 Gateway Timeout"),
        &unconfirmed(504),
    )
    .await;
}

#[tokio::test]
async fn a_statement_that_keeps_the_transaction_open_is_rolled_back_when_its_answer_is_lost() {
    let keeps = ["INSERT INTO t VALUES (1)", "ROLLBACK"];
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        assert_ends_with(caller, &keeps, Vec::new(), BROKE).await;
        let page = gateway_error("502 Bad Gateway");
        assert_ends_with(caller, &keeps, page, &refused_in_transaction(502)).await;
    }
}

#[tokio::test]
async fn a_transaction_end_answered_with_a_garbage_head_is_unconfirmed() {
    let garbage = b"garbage\r\n\r\n".to_vec();
    assert_ends_with(Caller::Waits, &ENDS, garbage, UNCONFIRMED).await;
}

#[tokio::test]
async fn a_commit_that_no_connection_took_is_rolled_back() {
    let script = hrana(vec![ending_reply("c1")], vec![false]);
    let pipeline = |requests: Value| script("/v3/pipeline", &json!({"requests": requests}));
    let close = json!({"type": "close"});
    let replies = [
        pipeline(json!([{"type": "execute"}, close])),
        pipeline(json!([{"type": "describe", "sql": "BEGIN"}, close])),
        script("/v3/cursor", &Value::Null),
        pipeline(json!([{"type": "get_autocommit"}])),
        pipeline(json!([{"type": "describe", "sql": "COMMIT"}])),
    ];
    // The listener closes after the last reply, so the COMMIT's own request finds nobody.
    let replies = replies.into_iter().flatten().map(|(_, bytes)| bytes);
    let server = crate::libsql::fake::serve(replies.collect()).await;
    let ws = workspace(&server.url);
    let conn = ws.declared("t").unwrap();
    let mut s = connect(
        &ws,
        conn,
        Some(Secret::new("tok")),
        SessionOptions::default(),
    )
    .await
    .unwrap();
    read(&mut s, "BEGIN").await.1.unwrap();
    let end = {
        let mut commit = s.script("COMMIT");
        let p = commit.next().await.unwrap().unwrap();
        server.seen.await.unwrap();
        p.execute(Limits::default()).await.map(|_| ())
    };
    assert!(ended_with(&end, BROKE), "{end:?}");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, BROKE), "{next:?}");
}

#[tokio::test]
async fn a_statement_whose_head_misses_the_grace_says_whether_it_may_have_committed() {
    let fates = ENDS.map(|sql| (sql, UNCONFIRMED));
    for (sql, why) in fates.into_iter().chain([(FAILED_WRITE, UNANSWERED)]) {
        let (open, server, mut s) = ending_on(Vec::new()).await;
        open.send_replace(false);
        let cancel = s.cancel_handle();
        let stop = async { cancel.cancel() };
        let (answer, _) = stopped_in_flight(&mut s, &server, sql, stop, async {}).await;
        assert!(
            matches!(answer, Err(ExecuteError::Cancelled)),
            "{sql}: {answer:?}"
        );
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql}: {next:?}");
    }
}

#[tokio::test]
async fn a_commit_whose_describe_a_proxy_refuses_is_rolled_back() {
    let inner = hrana(vec![ending_reply("c1")], vec![false]);
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "describe" && body["baton"] == "p0" {
            return at_once(gateway_error("502 Bad Gateway"));
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, "COMMIT").await;
    assert!(ended_with(&end, &refused_in_transaction(502)), "{end:?}");
    assert_eq!(
        sent(&server, "cursor").len(),
        1,
        "the COMMIT never went out"
    );
}

#[tokio::test]
async fn an_explain_a_proxy_refuses_inside_a_transaction_is_rolled_back() {
    for explained in ["SELECT 1", "COMMIT"] {
        let inner = hrana(vec![ending_reply("c1")], vec![false]);
        let server = routed(move |path: &str, body: &Value| {
            if body["requests"][0]["type"] == "execute" && body["baton"] == "p0" {
                return at_once(gateway_error("502 Bad Gateway"));
            }
            inner(path, body)
        })
        .await;
        let mut s = session(&server).await;
        read(&mut s, "BEGIN").await.1.unwrap();
        // The builder refuses to explain a COMMIT, but an edited request still reaches the server.
        let mut request =
            crate::explain_request(Engine::Libsql, "SELECT 1", crate::ExplainMode::Plan).unwrap();
        request.statement = explained.to_owned();
        request.sql = format!("EXPLAIN QUERY PLAN {explained}");
        let end = s.explain(&request).await.map(|_| ());
        let why = refused_in_transaction(502);
        assert!(ended_with(&end, &why), "{explained}: {end:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, &why), "{explained}: {next:?}");
        let asked = sent(&server, "execute")
            .into_iter()
            .any(|b| b["baton"] == "p0" && b["requests"][0]["stmt"]["sql"] == request.sql.as_str());
        assert!(asked, "{explained}: the explain went out on the held baton");
    }
}

#[test]
fn a_failure_on_a_held_baton_promises_the_rollback_only_where_it_is_sure() {
    use super::End::{Ended, Refused, Unconfirmed};
    use super::lost;
    use crate::libsql::client::HttpError;

    let io = |refused: bool, message: &str| HttpError::Io {
        refused,
        message: message.to_owned(),
    };
    let status = |status: u16, body: &str| HttpError::status(status, body.as_bytes(), None, None);
    // Each failure, its end when the statement may have committed, and its end when it cannot
    // have: another statement, or a request no connection took.
    let mut rows = vec![
        (io(true, "refused"), Unconfirmed(None), Ended(BROKE)),
        (io(false, "no such host"), Unconfirmed(None), Ended(BROKE)),
        (io(false, "closed"), Unconfirmed(None), Ended(BROKE)),
        (
            HttpError::Tls("bad certificate".to_owned()),
            Unconfirmed(None),
            Ended(BROKE),
        ),
        (
            HttpError::Protocol("the answer is too long".to_owned()),
            Unconfirmed(None),
            Ended(BROKE),
        ),
        (
            status(400, r#"{"message":"expired","code":"STREAM_EXPIRED"}"#),
            Ended(EXPIRED),
            Ended(EXPIRED),
        ),
        (
            status(400, "Received an invalid baton"),
            Ended(EXPIRED),
            Ended(EXPIRED),
        ),
        (
            status(400, "Received a baton that has already been used"),
            Unconfirmed(Some(400)),
            Ended(EXPIRED),
        ),
    ];
    for code in [400, 401] {
        rows.push((status(code, "no"), Refused(code), Refused(code)));
    }
    for code in [
        302, 403, 404, 405, 408, 413, 418, 429, 499, 500, 502, 503, 504, 520,
    ] {
        rows.push((status(code, "no"), Unconfirmed(Some(code)), Refused(code)));
    }
    for (e, may_commit, cannot) in rows {
        assert_eq!(lost(&e, true), may_commit, "{e:?}, may commit");
        assert_eq!(lost(&e, false), cannot, "{e:?}, cannot commit");
    }
}

/// One whole HTTP answer, by its content length or its last chunk.
async fn read_answer(server: &mut tokio::net::TcpStream) -> Vec<u8> {
    use tokio::io::AsyncReadExt as _;
    let mut bytes = Vec::new();
    let mut buffer = vec![0u8; 64 * 1024];
    while let Ok(read @ 1..) = server.read(&mut buffer).await {
        bytes.extend_from_slice(&buffer[..read]);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok());
        let whole = match length {
            Some(length) => bytes.len() >= end + 4 + length,
            None => bytes.ends_with(b"0\r\n\r\n"),
        };
        if whole {
            break;
        }
    }
    bytes
}

/// A loopback proxy to sqld for `upstream`. Once `armed`, the next request holding `cut` reaches
/// sqld and its whole answer goes to `swallowed`; the client gets `instead` and a closed socket.
/// The proxy disarms itself.
async fn swallowing_proxy(
    upstream: &str,
    armed: Arc<AtomicBool>,
    swallowed: Arc<Mutex<String>>,
    instead: Vec<u8>,
    cut: &'static str,
) -> String {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = tokio::net::TcpStream::connect(&upstream).await.unwrap();
            let (armed, swallowed) = (Arc::clone(&armed), Arc::clone(&swallowed));
            let instead = instead.clone();
            tokio::spawn(async move {
                loop {
                    let request = crate::libsql::fake::read_request(&mut client).await;
                    if request.is_empty() || server.write_all(request.as_bytes()).await.is_err() {
                        return;
                    }
                    let cut = request.contains(cut) && armed.swap(false, Ordering::SeqCst);
                    let answer = read_answer(&mut server).await;
                    if cut {
                        *swallowed.lock().unwrap() = String::from_utf8_lossy(&answer).into_owned();
                        let _ = client.write_all(&instead).await;
                        let _ = client.shutdown().await;
                        return;
                    }
                    if client.write_all(&answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

/// What `swallowing_proxy` finds in a statement's own request.
const CURSOR: &str = "POST /v3/cursor";

/// BEGIN, INSERT and COMMIT against sqld, which answers the COMMIT; the client gets `instead`.
/// The row is there, so the COMMIT's error and the next call's must both say `why`: its fate is
/// unknown.
async fn assert_sqld_commit_unknown(table: &str, instead: Vec<u8>, why: &str) {
    let server = sqld_turn(table).await;
    let armed = Arc::new(AtomicBool::new(false));
    let swallowed = Arc::new(Mutex::new(String::new()));
    let url = swallowing_proxy(
        server.url(),
        Arc::clone(&armed),
        Arc::clone(&swallowed),
        instead,
        CURSOR,
    )
    .await;
    let mut s = sqld_session(&server, &url, None, None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let insert = format!("INSERT INTO {table} VALUES (1)");
    read(&mut s, &insert).await.1.unwrap();
    armed.store(true, Ordering::SeqCst);
    let (_, end) = read(&mut s, "COMMIT").await;
    let (_, next) = read(&mut s, "SELECT 1").await;
    let answer = swallowed.lock().unwrap().clone();
    assert!(answer.contains("step_end"), "sqld ran the COMMIT: {answer}");
    let rows = sqld_rows(&server, table).await;
    assert_eq!(rows, 1, "the COMMIT went through: {end:?}");
    assert!(
        ended_with(&end, why) && ended_with(&next, why),
        "{rows} row committed, yet: {end:?}, then {next:?}"
    );
}

#[tokio::test]
async fn sqld_a_commit_whose_answer_is_lost_with_its_socket_is_unconfirmed() {
    assert_sqld_commit_unknown("lost_socket", Vec::new(), UNCONFIRMED).await;
}

#[tokio::test]
async fn sqld_a_commit_whose_answer_a_proxy_replaces_with_a_504_is_unconfirmed() {
    assert_sqld_commit_unknown(
        "lost_gateway",
        gateway_error("504 Gateway Timeout"),
        &unconfirmed(504),
    )
    .await;
}

// A transaction the server took back while it sat idle: it reports that once, to the next
// statement it runs on the stream, and an explain is such a statement.

/// Explains `sql` in the session.
async fn explained(s: &mut Session, sql: &str) -> Result<(), ExecuteError> {
    let request = crate::explain_request(Engine::Libsql, sql, crate::ExplainMode::Plan).unwrap();
    s.explain(&request).await.map(|_| ())
}

fn says_rolled_back(end: &Result<(), ExecuteError>) -> bool {
    matches!(end, Err(e) if e.to_string().contains("rolled back"))
}

fn timed_out_transaction(end: &Result<(), ExecuteError>) -> bool {
    matches!(end, Err(ExecuteError::Database { code, .. }) if code == "TRANSACTION_TIMEOUT")
}

#[tokio::test]
async fn a_write_after_an_explain_that_lost_the_transaction_is_not_sent_as_held() {
    // The explain fails, and every check after the BEGIN's says no transaction is open.
    let server = routed(hrana(vec![ending_reply("c1")], vec![false])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let plan = explained(&mut s, "SELECT x FROM t").await;
    assert!(plan.is_err(), "{plan:?}");
    let _ = read(&mut s, FAILED_WRITE).await;
    let cursors = sent(&server, "cursor");
    let held: Vec<_> = cursors[1..]
        .iter()
        .filter(|b| !b["baton"].is_null())
        .collect();
    assert!(held.is_empty(), "sent as part of a transaction: {held:?}");
}

#[tokio::test]
async fn an_explain_that_fails_inside_an_open_transaction_keeps_it() {
    let server = routed(hrana(vec![ending_reply("c1")], vec![false; 4])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let plan = explained(&mut s, "SELECT x FROM nope").await;
    assert!(
        matches!(plan, Err(ExecuteError::Database { .. })),
        "{plan:?}"
    );
    read(&mut s, FAILED_WRITE).await.1.unwrap();
    let write = sent(&server, "cursor").pop().unwrap();
    assert!(write["baton"].is_string(), "{write}");
}

/// A session whose open transaction another writer's lock has just made sqld roll back.
async fn sqld_transaction_taken_back(table: &str) -> (SqldTurn, Session) {
    let server = sqld_turn(table).await;
    let mut s = sqld_session(&server, server.url(), None, None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let held = format!("INSERT INTO {table} VALUES (1)");
    read(&mut s, &held).await.1.unwrap();
    let mut other = sqld_session(&server, server.url(), None, None).await;
    let waiting = format!("INSERT INTO {table} VALUES (99)");
    read(&mut other, &waiting).await.1.unwrap();
    assert_eq!(
        sqld_rows(&server, table).await,
        1,
        "only the other writer's"
    );
    (server, s)
}

/// The next INSERT after the session learned its transaction is gone: refused, and not saved.
async fn assert_sqld_write_refused(server: &SqldTurn, s: &mut Session, table: &str) {
    let (_, end) = read(s, &format!("INSERT INTO {table} VALUES (3)")).await;
    let saved = sqld_rows_but_the_probe(server, table).await;
    assert_eq!(saved, 0, "saved outside the transaction: {end:?}");
    assert!(ended_with(&end, TAKEN_BACK), "{end:?}");
}

#[tokio::test]
async fn sqld_a_write_after_an_explain_that_lost_the_transaction_is_refused() {
    let table = "taken_explain";
    let (server, mut s) = sqld_transaction_taken_back(table).await;
    let plan = explained(&mut s, &format!("SELECT x FROM {table}")).await;
    assert!(timed_out_transaction(&plan), "{plan:?}");
    assert_sqld_write_refused(&server, &mut s, table).await;
}

#[tokio::test]
async fn sqld_a_statement_that_learns_the_transaction_was_taken_back_ends_the_session() {
    let table = "taken_statement";
    for sql in [
        &format!("INSERT INTO {table} VALUES (2)"),
        "ROLLBACK TO s",
        "COMMIT",
    ] {
        let (server, mut s) = sqld_transaction_taken_back(table).await;
        // The describe before the statement answers as if nothing had happened; it is refused.
        let prepared = s.script("SELECT 1").next().await.unwrap().map(|_| ());
        assert!(prepared.is_ok(), "{prepared:?}");
        let (_, first) = read(&mut s, sql).await;
        assert!(timed_out_transaction(&first), "{sql}: {first:?}");
        assert_sqld_write_refused(&server, &mut s, table).await;
    }
}

#[tokio::test]
async fn sqld_an_insert_or_rollback_that_conflicts_ends_the_session() {
    let table = "or_rollback";
    let server = sqld_turn(table).await;
    server
        .run(&[&format!("CREATE UNIQUE INDEX {table}_x ON {table}(x)")])
        .await;
    let mut s = sqld_session(&server, server.url(), None, None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let insert = format!("INSERT INTO {table} VALUES (1)");
    read(&mut s, &insert).await.1.unwrap();
    let conflict = format!("INSERT OR ROLLBACK INTO {table} VALUES (1)");
    let (_, own) = read(&mut s, &conflict).await;
    assert!(
        matches!(&own, Err(ExecuteError::Database { message, .. }) if message.contains("UNIQUE")),
        "{own:?}"
    );
    assert_sqld_write_refused(&server, &mut s, table).await;
}

#[tokio::test]
async fn sqld_an_explain_of_an_unknown_table_keeps_the_transaction() {
    let table = "explain_unknown";
    let server = sqld_turn(table).await;
    let mut s = sqld_session(&server, server.url(), None, None).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let plan = explained(&mut s, "SELECT x FROM nope").await;
    assert!(
        matches!(plan, Err(ExecuteError::Database { .. })),
        "{plan:?}"
    );
    let insert = format!("INSERT INTO {table} VALUES (1)");
    read(&mut s, &insert).await.1.unwrap();
    assert_eq!(sqld_rows(&server, table).await, 0, "not saved yet");
    read(&mut s, "COMMIT").await.1.unwrap();
    assert_eq!(sqld_rows(&server, table).await, 1);
}

// A COMMIT the server confirmed, whose check afterwards fails: it is saved.

#[tokio::test]
async fn sqld_a_confirmed_commit_whose_check_fails_is_not_called_rolled_back() {
    let table = "unchecked_commit";
    for instead in [Vec::new(), gateway_error("502 Bad Gateway")] {
        let server = sqld_turn(table).await;
        let armed = Arc::new(AtomicBool::new(false));
        let url = swallowing_proxy(
            server.url(),
            Arc::clone(&armed),
            Arc::default(),
            instead,
            "get_autocommit",
        )
        .await;
        let mut s = sqld_session(&server, &url, None, None).await;
        read(&mut s, "BEGIN").await.1.unwrap();
        let insert = format!("INSERT INTO {table} VALUES (1)");
        read(&mut s, &insert).await.1.unwrap();
        armed.store(true, Ordering::SeqCst);
        let (_, end) = read(&mut s, "COMMIT").await;
        assert_eq!(sqld_rows(&server, table).await, 1, "{end:?}");
        assert!(!says_rolled_back(&end), "the row is saved, yet: {end:?}");
    }
}

// What a finished statement leaves open decides what the check's answer means.

#[test]
fn what_a_statement_leaves_open_follows_its_end_and_its_keyword() {
    use super::End::{Ended, Unconfirmed};
    use super::Leaves::{Nothing, Open, Unsure};
    use super::leaves;

    let unread = Unsure(Ended(STATE_UNREAD));
    let unconfirmed = Unsure(Unconfirmed(None));
    // Each statement that succeeded, what it leaves inside a transaction and outside one.
    let rows = [
        ("COMMIT", Nothing, Nothing),
        ("end transaction", Nothing, Nothing),
        ("; COMMIT", Nothing, Nothing),
        ("-- a\n/* b */ commit", Nothing, Nothing),
        ("RELEASE s", unconfirmed, Nothing),
        ("/* a */ release s", unconfirmed, Nothing),
        ("ROLLBACK", unread, Nothing),
        ("rollback to s", unread, Nothing),
        ("BEGIN", Open, Open),
        ("; BEGIN", Open, Open),
        ("-- a\nbegin immediate", Open, Open),
        ("SAVEPOINT s", Open, Open),
        ("\u{feff}COMMIT", unconfirmed, unconfirmed),
        ("\u{feff}BEGIN", unconfirmed, unconfirmed),
        ("INSERT INTO t VALUES (1)", Open, Nothing),
        ("SELECT 'COMMIT'", Open, Nothing),
        ("EXPLAIN COMMIT", Open, Nothing),
    ];
    for (sql, held, alone) in rows {
        assert_eq!(leaves(sql, true, false), held, "{sql}, held");
        assert_eq!(leaves(sql, false, false), alone, "{sql}, not held");
        assert_eq!(leaves(sql, true, true), Open, "{sql}, failed, held");
        assert_eq!(leaves(sql, false, true), Nothing, "{sql}, failed, not held");
    }
}

/// What a check answers that says nothing of the transaction: a closed socket, a proxy's page,
/// and the server's own error.
fn unreadable_checks() -> [Vec<u8>; 3] {
    let refused = json!({"baton": "after", "base_url": null, "results": [{"type": "error",
        "error": {"message": "no", "code": "INTERNAL"}}]});
    [
        Vec::new(),
        gateway_error("502 Bad Gateway"),
        reply(
            "200 OK",
            "content-type: application/json\r\n",
            &refused.to_string(),
        ),
    ]
}

/// A session, inside a transaction when `held`, whose next statement gets `statement` and whose
/// check after it, on the baton c2, gets `check`.
async fn checked_with(held: bool, statement: Vec<u8>, check: Vec<u8>) -> (Routed, Session) {
    let (mut cursors, open) = if held {
        (vec![ending_reply("c1")], vec![false])
    } else {
        (Vec::new(), Vec::new())
    };
    cursors.push(statement);
    let inner = hrana(cursors, open);
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "get_autocommit" && body["baton"] == "c2" {
            return at_once(check.clone());
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

#[tokio::test]
async fn an_unreadable_check_ends_the_session_only_where_a_transaction_may_be_open() {
    // Each statement that succeeds, whether it is sent inside a transaction, and why the session
    // ends; `None` is a statement that stands, in a session that goes on.
    let rows = [
        ("COMMIT", true, None),
        ("END", true, None),
        ("SELECT 1", false, None),
        (FAILED_WRITE, false, None),
        ("RELEASE s", true, Some(UNCONFIRMED)),
        ("\u{feff}COMMIT", true, Some(UNCONFIRMED)),
        ("\u{feff}INSERT INTO t VALUES (1)", false, Some(UNCONFIRMED)),
        ("ROLLBACK", true, Some(STATE_UNREAD)),
        (FAILED_WRITE, true, Some(STATE_UNREAD)),
        ("SELECT 1", true, Some(STATE_UNREAD)),
        ("BEGIN", false, Some(STATE_UNREAD)),
        ("SAVEPOINT s", false, Some(STATE_UNREAD)),
    ];
    for (sql, held, why) in rows {
        for check in unreadable_checks() {
            let closes = if check.starts_with(b"HTTP/1.1 200") {
                "after"
            } else {
                "c2"
            };
            let (server, mut s) = checked_with(held, ending_reply("c2"), check).await;
            let (_, end) = read(&mut s, sql).await;
            let (_, next) = read(&mut s, "SELECT 1").await;
            match why {
                None => assert!(
                    end.is_ok() && next.is_ok(),
                    "{sql}, held {held}: {end:?}, then {next:?}"
                ),
                Some(why) => assert!(
                    ended_with(&end, why) && ended_with(&next, why),
                    "{sql}, held {held}: {end:?}, then {next:?}"
                ),
            }
            assert!(
                eventually(&server, "close", closes).await,
                "{sql}, held {held}: its stream is closed"
            );
        }
    }
}

#[tokio::test]
async fn a_failed_statement_whose_check_is_unreadable_returns_its_own_error() {
    for held in [false, true] {
        for check in unreadable_checks() {
            let (_server, mut s) = checked_with(held, failing_reply("c2"), check).await;
            let (_, end) = read(&mut s, FAILED_WRITE).await;
            assert!(constraint(&end), "held {held}: {end:?}");
            let (_, next) = read(&mut s, "SELECT 1").await;
            if held {
                assert!(ended_with(&next, STATE_UNREAD), "{next:?}");
            } else {
                assert!(next.is_ok(), "the session goes on: {next:?}");
            }
        }
    }
}

#[tokio::test]
async fn a_statement_that_succeeded_in_a_transaction_the_server_no_longer_has_is_not_ok() {
    let replies = vec![ending_reply("c1"), ending_reply("c2")];
    let server = routed(hrana(replies, vec![false, true])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, FAILED_WRITE).await;
    assert!(ended_with(&end, TAKEN_BACK), "{end:?}");
    let (_, next) = read(&mut s, FAILED_WRITE).await;
    assert!(ended_with(&next, TAKEN_BACK), "{next:?}");
    assert_eq!(
        sent(&server, "cursor").len(),
        2,
        "the next write stays home"
    );
}

/// A session inside a transaction whose explain gets `plan` and `state` as its two results, and
/// `baton` for the next request.
async fn explaining(plan: &Value, state: Option<&Value>, baton: Option<&str>) -> (Routed, Session) {
    let results: Vec<&Value> = std::iter::once(plan).chain(state).collect();
    let answer = json!({"baton": baton, "base_url": null, "results": results}).to_string();
    let inner = hrana(vec![ending_reply("c1")], vec![false; 4]);
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "execute" && body["baton"] == "p0" {
            return at_once(reply(
                "200 OK",
                "content-type: application/json\r\n",
                &answer,
            ));
        }
        inner(path, body)
    })
    .await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    (server, s)
}

#[tokio::test]
async fn an_explain_inside_a_transaction_returns_its_answer_whatever_the_state_says() {
    let integer = |n: &str| json!({"type": "integer", "value": n});
    let row = [
        integer("2"),
        integer("0"),
        integer("0"),
        json!({"type": "text", "value": "SCAN t"}),
    ];
    let plan = json!({"type": "ok", "response": {"type": "execute",
        "result": {"cols": [], "rows": [row], "affected_row_count": 0}}});
    let error = json!({"type": "error", "error": {"message": "no such table", "code": "OWN"}});
    let state = |autocommit: bool| json!({"type": "ok", "response": {"type": "get_autocommit", "is_autocommit": autocommit}});
    let (open, gone) = (state(false), state(true));
    // Each state the explain's request may come back with, and why the session ends.
    let rows = [
        (Some(&open), Some("e1"), None),
        (Some(&gone), Some("e1"), Some(TAKEN_BACK)),
        (Some(&gone), None, Some(TAKEN_BACK)),
        (Some(&error), Some("e1"), Some(STATE_UNREAD)),
        (None, Some("e1"), Some(STATE_UNREAD)),
        (Some(&open), None, Some(STATE_UNREAD)),
    ];
    for (state, baton, why) in rows {
        for result in [&plan, &error] {
            let (server, mut s) = explaining(result, state, baton).await;
            let answer = explained(&mut s, "SELECT x FROM t").await;
            if result == &plan {
                assert!(answer.is_ok(), "{state:?}: {answer:?}");
            } else {
                let own =
                    matches!(&answer, Err(ExecuteError::Database { code, .. }) if code == "OWN");
                assert!(own, "{state:?}: {answer:?}");
            }
            let (_, next) = read(&mut s, "SELECT 1").await;
            let Some(why) = why else {
                assert!(next.is_ok(), "the transaction goes on: {next:?}");
                let describe = sent(&server, "describe").pop().unwrap();
                assert_eq!(describe["baton"], "e1", "on the explain's own baton");
                continue;
            };
            assert!(ended_with(&next, why), "{state:?}: {next:?}");
            if let Some(baton) = baton {
                assert!(eventually(&server, "close", baton).await, "{state:?}");
            }
        }
    }
}

// "Not open" after a ROLLBACK TO or a RELEASE may be its own doing or the server taking the
// transaction back. Only the next statement on the stream tells: a take-back fails it.

/// Statements that may leave the transaction open or not, and why the session ends when that
/// cannot be told.
const UNSURE: [(&str, &str); 4] = [
    ("ROLLBACK TO s", STATE_UNREAD),
    ("ROLLBACK TRANSACTION TO SAVEPOINT s", STATE_UNREAD),
    ("RELEASE s", UNCONFIRMED),
    ("\u{feff}RELEASE s", UNCONFIRMED),
];

/// A check's answer: whether a transaction is `open`, then `probe` for the statement after it.
fn probed_check(open: bool, probe: Option<Value>) -> Vec<u8> {
    let state =
        json!({"type": "ok", "response": {"type": "get_autocommit", "is_autocommit": !open}});
    let results: Vec<Value> = std::iter::once(state).chain(probe).collect();
    let body = json!({"baton": "after", "base_url": null, "results": results});
    reply(
        "200 OK",
        "content-type: application/json\r\n",
        &body.to_string(),
    )
}

#[tokio::test]
async fn a_savepoint_end_whose_stream_cannot_go_on_ends_the_session() {
    let failed = json!({"type": "error", "error": {"message": "no", "code": "ANY"}});
    for (sql, why) in UNSURE {
        for open in [true, false] {
            for probe in [Some(failed.clone()), None] {
                let check = probed_check(open, probe);
                let (server, mut s) = checked_with(true, ending_reply("c2"), check).await;
                let (_, end) = read(&mut s, sql).await;
                let (_, next) = read(&mut s, FAILED_WRITE).await;
                assert!(
                    ended_with(&end, why) && ended_with(&next, why),
                    "{sql}, open {open}: {end:?}, then {next:?}"
                );
                let cursors = sent(&server, "cursor").len();
                assert_eq!(cursors, 2, "{sql}, open {open}: the write stays home");
                assert!(eventually(&server, "close", "after").await, "{sql}");
            }
        }
    }
}

#[tokio::test]
async fn a_savepoint_end_whose_stream_goes_on_leaves_what_the_server_says() {
    for (sql, _) in UNSURE {
        for open in [true, false] {
            let check = probed_check(open, Some(ran()));
            let (server, mut s) = checked_with(true, ending_reply("c2"), check).await;
            let (_, end) = read(&mut s, sql).await;
            assert!(end.is_ok(), "{sql}, open {open}: {end:?}");
            let next = s.script("SELECT 1").next().await.unwrap().map(|_| ());
            assert!(next.is_ok(), "{sql}, open {open}: {next:?}");
            let baton = &sent(&server, "describe").pop().unwrap()["baton"];
            let kept = open.then_some("after");
            assert_eq!(baton.as_str(), kept, "{sql}, open {open}");
        }
    }
}

#[tokio::test]
async fn only_an_unsure_end_runs_a_statement_after_its_check() {
    let state = json!({"type": "get_autocommit"});
    let probe = crate::libsql::catalog::execute("SELECT 1", &[]);
    let alone = json!([state]);
    // In this order: a take-back between the two still fails the statement.
    let probed = json!([state, probe]);
    let rows = [("COMMIT", &alone), (FAILED_WRITE, &alone)]
        .into_iter()
        .chain(UNSURE.map(|(sql, _)| (sql, &probed)));
    for (sql, want) in rows {
        let replies = vec![ending_reply("c1"), ending_reply("c2")];
        let server = routed(hrana(replies, vec![false, false])).await;
        let mut s = session(&server).await;
        read(&mut s, "BEGIN").await.1.unwrap();
        read(&mut s, sql).await.1.unwrap();
        let checks = sent(&server, "get_autocommit");
        assert_eq!(checks[0]["requests"], alone, "BEGIN");
        assert_eq!(&checks[1]["requests"], want, "{sql}");
    }
}

#[tokio::test]
async fn a_commit_behind_a_byte_order_mark_whose_answer_is_lost_is_unconfirmed() {
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        assert_ends_with(caller, &["\u{feff}COMMIT"], Vec::new(), UNCONFIRMED).await;
    }
}

/// A loopback proxy to sqld for `upstream` that holds every check back while `gate` is false.
async fn check_holding_proxy(upstream: &str, gate: watch::Receiver<bool>) -> String {
    use tokio::io::AsyncWriteExt as _;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = tokio::net::TcpStream::connect(&upstream).await.unwrap();
            let mut gate = gate.clone();
            tokio::spawn(async move {
                loop {
                    let request = crate::libsql::fake::read_request(&mut client).await;
                    if request.is_empty() {
                        return;
                    }
                    if request.contains("get_autocommit") {
                        let _ = gate.wait_for(|open| *open).await;
                    }
                    if server.write_all(request.as_bytes()).await.is_err() {
                        return;
                    }
                    let answer = read_answer(&mut server).await;
                    if client.write_all(&answer).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    url
}

#[tokio::test]
async fn sqld_a_transaction_taken_back_behind_a_savepoint_end_ends_the_session() {
    let table = "taken_savepoint";
    for (sql, why) in [("ROLLBACK TO s", STATE_UNREAD), ("RELEASE s", UNCONFIRMED)] {
        let server = sqld_turn(table).await;
        let (open, gate) = watch::channel(true);
        let url = check_holding_proxy(server.url(), gate).await;
        let mut s = sqld_session(&server, &url, None, None).await;
        let insert = format!("INSERT INTO {table} VALUES (1)");
        for before in ["BEGIN", "SAVEPOINT s", &insert] {
            read(&mut s, before).await.1.unwrap();
        }
        // The other writer gets the lock, and so ends the transaction, before the check goes on.
        let mut other = sqld_session(&server, server.url(), None, None).await;
        open.send_replace(false);
        let taking = async {
            let waiting = format!("INSERT INTO {table} VALUES (99)");
            read(&mut other, &waiting).await.1.unwrap();
            open.send_replace(true);
        };
        let ((_, end), ()) = tokio::join!(read(&mut s, sql), taking);
        let (_, next) = read(&mut s, &format!("INSERT INTO {table} VALUES (3)")).await;
        let saved = sqld_rows_but_the_probe(&server, table).await;
        assert_eq!(saved, 0, "{sql}: saved on its own: {end:?}, then {next:?}");
        assert!(
            ended_with(&end, why) && ended_with(&next, why),
            "{sql}: {end:?}, then {next:?}"
        );
    }
}

#[tokio::test]
async fn sqld_a_savepoint_or_transaction_that_ends_as_it_should_lets_the_session_go_on() {
    let table = "savepoint_ends";
    let insert = format!("INSERT INTO {table} VALUES (1)");
    let insert = insert.as_str();
    // Each script, and the rows it saves.
    let scripts: [(&[&str], usize); 4] = [
        (&["SAVEPOINT s", insert, "RELEASE s", insert], 2),
        (&["BEGIN", insert, "ROLLBACK", insert], 1),
        (
            &[
                "BEGIN",
                "SAVEPOINT s",
                insert,
                "RELEASE s",
                insert,
                "COMMIT",
            ],
            2,
        ),
        (
            &[
                "BEGIN",
                "SAVEPOINT s",
                insert,
                "ROLLBACK TO s",
                insert,
                "COMMIT",
            ],
            1,
        ),
    ];
    for (script, saved) in scripts {
        let server = sqld_turn(table).await;
        let mut s = sqld_session(&server, server.url(), None, None).await;
        for sql in script {
            let (_, end) = read(&mut s, sql).await;
            assert!(end.is_ok(), "{script:?}, {sql}: {end:?}");
        }
        assert_eq!(sqld_rows(&server, table).await, saved, "{script:?}");
    }
}

// A write outside a transaction that gets an error status instead of the server's answer.

/// Whether the error says so, which its mark must say as well.
fn says_may_have_committed(end: &Result<(), ExecuteError>) -> bool {
    end.as_ref().is_err_and(|e| {
        let says = e.to_string().contains("may or may not have committed");
        assert_eq!(e.write_unconfirmed(), says, "{e:?}");
        says
    })
}

/// An autocommit write whose cursor request gets `answer`, under `caller`: its error, or its
/// settle's once dropped. The session must go on after it.
async fn autocommit_write_answered(caller: Caller, answer: Vec<u8>) -> Result<(), ExecuteError> {
    let (open, server) = gated_hrana(vec![answer], Vec::new()).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let end = match caller {
        Caller::Waits => {
            open.send_replace(true);
            read(&mut s, FAILED_WRITE).await.1
        }
        Caller::Cancels => {
            let cancel = s.cancel_handle();
            let stop = async { cancel.cancel() };
            let opened = open_after(&open, Duration::from_millis(50));
            let (answer, _) = stopped_in_flight(&mut s, &server, FAILED_WRITE, stop, opened).await;
            answer.map(|_| ())
        }
        Caller::Drops => {
            drop_in_flight(&mut s, &server, FAILED_WRITE).await;
            open.send_replace(true);
            s.settle().await
        }
    };
    goes_on(&mut s).await;
    end
}

/// A write that gets a gateway's 502 or 504, under `caller`, says that it may have committed.
async fn assert_gateway_status_is_unsure(caller: Caller) {
    for status in ["502 Bad Gateway", "504 Gateway Timeout"] {
        let end = autocommit_write_answered(caller, gateway_error(status)).await;
        assert!(says_may_have_committed(&end), "{status}: {end:?}");
    }
}

#[tokio::test]
async fn an_autocommit_write_a_gateway_answers_says_it_may_have_committed() {
    assert_gateway_status_is_unsure(Caller::Waits).await;
}

#[tokio::test]
async fn an_autocommit_write_cancelled_and_answered_by_a_gateway_says_it_may_have_committed() {
    assert_gateway_status_is_unsure(Caller::Cancels).await;
}

#[tokio::test]
async fn an_autocommit_write_dropped_and_answered_by_a_gateway_says_it_may_have_committed() {
    assert_gateway_status_is_unsure(Caller::Drops).await;
}

#[tokio::test]
async fn an_autocommit_write_refused_before_it_ran_does_not_say_it_may_have_committed() {
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        for status in ["400 Bad Request", "401 Unauthorized"] {
            let refusal = reply(status, "", r#"{"error":"no"}"#);
            let end = autocommit_write_answered(caller, refusal).await;
            assert!(
                proves_unsaved(&end) && !says_may_have_committed(&end),
                "{caller:?}, {status}: {end:?}"
            );
        }
    }
}

#[tokio::test]
async fn sqld_a_saved_autocommit_write_a_gateway_answers_says_it_may_have_committed() {
    let table = "gateway_insert";
    for status in ["502 Bad Gateway", "504 Gateway Timeout"] {
        let server = sqld_turn(table).await;
        let url = swallowing_proxy(
            server.url(),
            Arc::new(AtomicBool::new(true)),
            Arc::default(),
            gateway_error(status),
            CURSOR,
        )
        .await;
        let mut s = sqld_session(&server, &url, None, None).await;
        let (_, end) = read(&mut s, &format!("INSERT INTO {table} VALUES (1)")).await;
        assert_eq!(sqld_rows(&server, table).await, 1, "{end:?}");
        assert!(says_may_have_committed(&end), "{status}: {end:?}");
    }
}

#[tokio::test]
async fn sqld_a_write_that_cannot_be_parsed_does_not_say_it_may_have_committed() {
    // sqld answers with its own 500, before it runs anything.
    let table = "unparsed_insert";
    let server = sqld_turn(table).await;
    let mut s = sqld_session(&server, server.url(), None, None).await;
    let (_, end) = read(&mut s, &format!("INSERT INTO {table} VALUES (")).await;
    assert_eq!(sqld_rows(&server, table).await, 0);
    assert!(
        matches!(&end, Err(ExecuteError::Database { code, .. }) if code == "SQL_PARSE_ERROR"),
        "{end:?}"
    );
    assert!(proves_unsaved(&end), "{end:?}");
    assert!(!says_may_have_committed(&end), "{end:?}");
}

/// Whether the error proves that the write saved nothing.
fn proves_unsaved(end: &Result<(), ExecuteError>) -> bool {
    end.as_ref()
        .is_err_and(|e| e.write_fate(Engine::Libsql, FAILED_WRITE) == WriteFate::NotSaved)
}

/// sqld's own 500 answers to a text it cannot parse, as measured.
const UNPARSED: [&str; 2] = [
    "Internal Error: `SQL string could not be parsed: unexpected end of input at (1, 12)`",
    "Internal Error: `SQL string contains more than one statement`",
];

fn json_error(status: &str, error: &str) -> Vec<u8> {
    let body = json!({"error": error}).to_string();
    reply(status, "content-type: application/json\r\n", &body)
}

#[tokio::test]
async fn an_autocommit_write_answered_by_any_status_a_proxy_may_give_says_it_may_have_committed() {
    let mut answers = vec![
        json_error("500 Internal Server Error", "upstream failed"),
        json_error(
            "500 Internal Server Error",
            "Internal Error: `disk is gone`",
        ),
        // The text alone is not enough: sqld gives its parse refusal as a 500.
        json_error("502 Bad Gateway", UNPARSED[0]),
    ];
    let pages = [
        "403 Forbidden",
        "404 Not Found",
        "405 Method Not Allowed",
        "500 Internal Server Error",
        "503 Service Unavailable",
    ];
    answers.extend(pages.map(gateway_error));
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        for answer in &answers {
            let end = autocommit_write_answered(caller, answer.clone()).await;
            assert!(
                says_may_have_committed(&end) && !proves_unsaved(&end),
                "{caller:?}, {}: {end:?}",
                String::from_utf8_lossy(answer)
            );
        }
    }
}

#[tokio::test]
async fn an_autocommit_write_sqld_cannot_parse_keeps_its_plain_message() {
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        for error in UNPARSED {
            let refusal = json_error("500 Internal Server Error", error);
            let end = autocommit_write_answered(caller, refusal).await;
            assert!(
                matches!(&end, Err(ExecuteError::Database { code, message, .. })
                    if code == "SQL_PARSE_ERROR" && message == error),
                "{caller:?}: {end:?}"
            );
            assert!(proves_unsaved(&end), "{caller:?}: {end:?}");
        }
    }
}

/// sqld's own 429 answers to a request it found no database connection for.
const UNOPENED: [&str; 2] = [
    "Timed out while opening database connection",
    "Too many concurrent requests",
];

#[tokio::test]
async fn an_autocommit_write_sqld_has_no_connection_for_is_not_in_doubt() {
    for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
        for error in UNOPENED {
            let refusal = json_error("429 Too Many Requests", error);
            let end = autocommit_write_answered(caller, refusal).await;
            assert!(
                matches!(&end, Err(ExecuteError::Database { code, message, .. })
                    if code == "HTTP 429" && message == error),
                "{caller:?}: {end:?}"
            );
            assert!(!says_may_have_committed(&end), "{caller:?}: {end:?}");
            assert!(proves_unsaved(&end), "{caller:?}: {end:?}");
        }
    }
}

#[tokio::test]
async fn a_read_of_unknown_class_sqld_has_no_connection_for_is_not_in_doubt() {
    let refusal = json_error("429 Too Many Requests", UNOPENED[0]);
    let server = routed(hrana(vec![refusal], Vec::new())).await;
    let mut s = session(&server).await;
    let (_, end) = read(&mut s, "SELECT /*unknown*/ 1").await;
    assert_eq!(sent(&server, "cursor").len(), 1, "the cursor was refused");
    assert!(end.is_err() && !says_may_have_committed(&end), "{end:?}");
}

#[tokio::test]
async fn a_write_a_proxy_answers_with_429_says_it_may_have_committed() {
    for answer in [
        gateway_error("429 Too Many Requests"),
        json_error("429 Too Many Requests", "slow down"),
        // The text alone is not enough: sqld gives it as a 429.
        json_error("503 Service Unavailable", UNOPENED[0]),
    ] {
        let end = autocommit_write_answered(Caller::Waits, answer).await;
        assert!(
            says_may_have_committed(&end) && !proves_unsaved(&end),
            "{end:?}"
        );
    }
}

/// sqld names the columns before it runs a statement, so its own error before that is about one that
/// never ran. No other order, and no other sender, proves anything.
#[tokio::test]
async fn an_error_proves_that_nothing_was_saved_only_as_the_steps_own_before_its_columns() {
    let failed = |kind: &str, code: &str| {
        json!({"type": kind, "step": 0, "error": {"message": "no", "code": code}}).to_string()
    };
    let unprepared = failed("step_error", "SQLITE_UNKNOWN");
    let blocked = failed("step_error", "BLOCKED");
    // A replica passes on what its primary said, and drops what came before it.
    let proxied = failed("step_error", "PROXY_ERROR");
    // The batch's own error may come once the statement was handed on.
    let batch = failed("error", "SQLITE_UNKNOWN");
    let c1 = head("c1");
    let cases: [(&str, bool, &[&str]); 9] = [
        ("unprepared", true, &[&unprepared]),
        ("blocked", true, &[&blocked]),
        ("a constraint before the columns", true, &[FAILED]),
        ("a constraint", false, &[BEGIN_NONE, FAILED]),
        (
            "unprepared after the columns",
            false,
            &[BEGIN_NONE, &unprepared],
        ),
        ("a replica's", false, &[&proxied]),
        (
            "a replica's after the columns",
            false,
            &[BEGIN_NONE, &proxied],
        ),
        ("the batch's", false, &[&batch]),
        (
            "the batch's after the columns",
            false,
            &[BEGIN_NONE, &batch],
        ),
    ];
    for (name, proved, lines) in cases {
        for caller in [Caller::Waits, Caller::Cancels, Caller::Drops] {
            let body = [&[c1.as_str()][..], lines].concat();
            let end = autocommit_write_answered(caller, chunked(&body, true)).await;
            let case = format!("{name}, {caller:?}: {end:?}");
            assert_eq!(proves_unsaved(&end), proved, "{case}");
            let e = end.expect_err(name);
            assert!(matches!(e, ExecuteError::Database { .. }), "{case}");
            let doubt = e.unsure_write(Engine::Libsql, FAILED_WRITE);
            assert_eq!(doubt.is_some(), !proved, "{case}");
        }
    }
}

/// The proof comes from how the request failed. What the statement was read as only decides
/// whether a failure that proves nothing says so.
#[tokio::test]
async fn a_failed_request_proves_that_nothing_was_saved_by_its_kind_alone() {
    use crate::libsql::client::HttpError;

    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let driver = bare_driver(&server, ROOMY_DRAIN).await;
    let io = |refused: bool| HttpError::Io {
        refused,
        message: "no".to_owned(),
    };
    let status = |status: u16, error: &str| {
        let body = json!({"error": error}).to_string();
        HttpError::status(status, body.as_bytes(), None, None)
    };
    let kinds: [(&str, bool, &dyn Fn() -> HttpError); 13] = [
        ("unparsed", true, &|| status(500, UNPARSED[0])),
        ("two statements", true, &|| status(500, UNPARSED[1])),
        ("400", true, &|| status(400, "no")),
        ("401", true, &|| status(401, "no")),
        ("429 at open", true, &|| status(429, UNOPENED[0])),
        ("429 at once", true, &|| status(429, UNOPENED[1])),
        ("refused dial", true, &|| io(true)),
        ("TLS", true, &|| {
            HttpError::Tls("bad certificate".to_owned())
        }),
        ("a proxy's 429", false, &|| status(429, "slow down")),
        ("500", false, &|| status(500, "upstream failed")),
        ("502", false, &|| status(502, "bad gateway")),
        ("a broken socket", false, &|| io(false)),
        ("not HTTP", false, &|| HttpError::Protocol("no".to_owned())),
    ];
    for (name, proved, failure) in kinds {
        for writes in [Writes::No, Writes::Yes, Writes::Unknown] {
            let doubted = !proved && writes != Writes::No;
            let end = Err(driver.shared.failed_request(failure(), writes));
            let case = format!("{name}, {writes:?}: {end:?}");
            assert_eq!(proves_unsaved(&end), proved, "{case}");
            assert_eq!(says_may_have_committed(&end), doubted, "{case}");
        }
    }
}

#[tokio::test]
async fn an_autocommit_write_answered_by_an_empty_error_says_only_that_it_may_have_committed() {
    let end = autocommit_write_answered(Caller::Waits, reply("404 Not Found", "", "")).await;
    assert!(
        matches!(&end, Err(ExecuteError::Database { message, .. })
            if message == "the statement may write, and it may or may not have committed, \
                           so check before running it again"),
        "{end:?}"
    );
}

#[tokio::test]
async fn an_autocommit_read_answered_by_a_proxy_does_not_say_it_may_have_committed() {
    for status in [
        "404 Not Found",
        "500 Internal Server Error",
        "502 Bad Gateway",
    ] {
        let (open, server) = gated_hrana(vec![gateway_error(status)], Vec::new()).await;
        open.send_replace(true);
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        let (_, end) = read(&mut s, "SELECT x FROM t").await;
        assert!(
            end.is_err() && !says_may_have_committed(&end),
            "{status}: {end:?}"
        );
        goes_on(&mut s).await;
    }
}

// The drain cap bounds the check after a drain too, and what a dropped drain had not read or
// not told stays owed to a later call.

use super::{Client, Driver, LibsqlCancel, LibsqlDriver, Shared, State, Stop, probe};
use crate::classify::sqlite_classification;
use crate::libsql::fake::conn;
use crate::session::{StreamItem, TruncatedBy};
use crate::unconfirmed::Unconfirmed;

/// `hrana_then`, except that the check on the baton c9 is never answered.
fn hrana_unchecked(
    held: bool,
    cursor: Parts,
) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    hrana_checked_after(Duration::from_secs(60), held, cursor)
}

/// `hrana_then`, except that the check on the baton c9 is answered `delay` late. Inside a
/// transaction when `held`, which that answer says is still open.
fn hrana_checked_after(
    delay: Duration,
    held: bool,
    cursor: Parts,
) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    let (before, autocommit) = if held {
        (vec![ending_reply("c1")], vec![false, false])
    } else {
        (Vec::new(), Vec::new())
    };
    let inner = hrana_then(before, autocommit, cursor);
    move |path, body| {
        let mut parts = inner(path, body);
        if body["requests"][0]["type"] == "get_autocommit" && body["baton"] == "c9" {
            parts.insert(0, (delay, Vec::new()));
        }
        parts
    }
}

/// Well past a 300 ms drain cap, and well short of the 30 s a request may take.
const PAST_THE_CAP: Duration = Duration::from_secs(3);

/// A session at a 300 ms drain cap whose next statement returns two rows and ends at once, and
/// whose check is then never answered.
async fn unchecked_session(held: bool) -> (Routed, Session) {
    let lines = [head("c9"), BEGIN.into(), ROW.into(), ROW.into(), END.into()];
    let whole = chunked(&lines.each_ref().map(String::as_str), true);
    let server = routed(hrana_unchecked(held, at_once(whole))).await;
    let mut s = drained_session(&server, Duration::from_millis(300)).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

#[tokio::test]
async fn a_settle_whose_check_is_never_answered_keeps_the_drain_cap() {
    for held in [false, true] {
        let (_server, mut s) = unchecked_session(held).await;
        owe_write(&mut s, RETURNING).await;
        let settled = tokio::time::timeout(PAST_THE_CAP, s.settle()).await;
        assert!(settled.is_ok(), "held {held}: settle outlasts its cap");
    }
}

#[tokio::test]
async fn a_truncated_write_whose_check_is_never_answered_keeps_the_drain_cap() {
    for held in [false, true] {
        let (_server, mut s) = unchecked_session(held).await;
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
        let end = tokio::time::timeout(PAST_THE_CAP, async {
            while let Ok(Some(_)) = stream.next_batch().await {}
        })
        .await;
        assert!(end.is_ok(), "held {held}: the drain outlasts its cap");
    }
}

/// How many checks went out on the baton c9.
fn checks_on_c9(server: &Routed) -> usize {
    let checks = sent(server, "get_autocommit");
    checks.iter().filter(|b| b["baton"] == "c9").count()
}

/// Statements that end cleanly, whether they run in a transaction, and why the session has ended
/// when the check after them is not answered; `None` is a statement that stands.
const UNCHECKED: [(&str, bool, Option<&str>); 3] = [
    ("COMMIT", true, None),
    (FAILED_WRITE, false, None),
    (FAILED_WRITE, true, Some(STATE_UNREAD)),
];

/// The confirmed statement stands or its session ended, as `UNCHECKED` says; its check was sent
/// once and its stream closed.
async fn assert_unchecked(
    server: &Routed,
    s: &mut Session,
    end: Result<(), ExecuteError>,
    (sql, held, why): (&str, bool, Option<&str>),
) {
    match why {
        None => {
            assert!(end.is_ok(), "{sql}, held {held}: {end:?}");
            goes_on(s).await;
        }
        Some(why) => {
            let (_, next) = read(s, "SELECT 1").await;
            assert!(
                ended_with(&end, why) && ended_with(&next, why),
                "{sql}, held {held}: {end:?}, then {next:?}"
            );
        }
    }
    assert_eq!(checks_on_c9(server), 1, "{sql}, held {held}: sent once");
    assert!(
        eventually(server, "close", "c9").await,
        "{sql}, held {held}: its stream is closed"
    );
}

/// How long a statement whose check is never answered may take: a 500 ms bound, the second the
/// check always gets, and some room.
const BOUND_AND_FLOOR: Duration = Duration::from_millis(2300);

#[tokio::test]
async fn a_check_never_answered_keeps_the_statement_timeout() {
    for case in UNCHECKED {
        let (sql, held, _) = case;
        let server = routed(hrana_unchecked(held, at_once(ending_reply("c9")))).await;
        let mut s = timed_session(&server, Duration::from_millis(500)).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let ran = tokio::time::timeout(BOUND_AND_FLOOR, read(&mut s, sql)).await;
        let (_, end) = ran.unwrap_or_else(|_| panic!("{sql}, held {held}: outlasts its timeout"));
        assert_unchecked(&server, &mut s, end, case).await;
    }
}

#[tokio::test]
async fn a_cancel_during_a_check_never_answered_leaves_it_one_second() {
    for case in UNCHECKED {
        let (sql, held, _) = case;
        let server = routed(hrana_unchecked(held, at_once(ending_reply("c9")))).await;
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let handle = s.cancel_handle();
        let cancel = async {
            while checks_on_c9(&server) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            handle.cancel();
        };
        let run = async { tokio::join!(read(&mut s, sql), cancel).0 };
        let ran = tokio::time::timeout(BOUND_AND_FLOOR, run).await;
        let (_, end) = ran.unwrap_or_else(|_| panic!("{sql}, held {held}: outlasts its cancel"));
        assert_unchecked(&server, &mut s, end, case).await;
    }
}

#[tokio::test]
async fn a_cancel_during_the_wait_for_the_body_to_close_leaves_the_check_one_second() {
    for case in UNCHECKED {
        let (sql, held, _) = case;
        let c9 = head("c9");
        let server = routed(hrana_unchecked(held, stalled(&[&c9, BEGIN_NONE, END]))).await;
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
        assert!(
            seen.took < Duration::from_millis(1900),
            "{sql}, held {held}: the body and the check are not waited for in turn: {seen:?}"
        );
        assert_unchecked(&server, &mut s, seen.answer.map(|_| ()), case).await;
    }
}

#[tokio::test]
async fn a_check_never_answered_in_a_grace_keeps_the_grace() {
    for case in UNCHECKED {
        let (sql, held, _) = case;
        let c9 = head("c9");
        let parts = late(&[&c9, BEGIN_NONE], &[END], WHOLE);
        let server = routed(hrana_unchecked(held, parts)).await;
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let seen = cancelled_after_columns(&mut s, sql, Limits::default()).await;
        assert!(
            seen.took < SOON + Duration::from_millis(2800),
            "{sql}, held {held}: a second of grace, then one for the check: {seen:?}"
        );
        assert_unchecked(&server, &mut s, seen.answer.map(|_| ()), case).await;
    }
}

#[tokio::test]
async fn a_body_left_open_after_its_end_counts_against_the_drain_cap() {
    for (delay, most) in [
        (Duration::ZERO, Duration::from_millis(1200)),
        (Duration::from_secs(60), Duration::from_millis(1900)),
    ] {
        let c9 = head("c9");
        let open = stalled(&[&c9, BEGIN, ROW, END]);
        let server = routed(hrana_checked_after(delay, false, open)).await;
        let mut s = drained_session(&server, Duration::from_millis(300)).await;
        owe_write(&mut s, RETURNING).await;
        let started = Instant::now();
        s.settle().await.expect("the write is saved");
        let took = started.elapsed();
        assert!(took < most, "check {delay:?} late: {took:?}");
        goes_on(&mut s).await;
    }
}

#[tokio::test]
async fn the_drain_and_the_body_left_open_count_against_the_bound_of_the_check() {
    let c9 = head("c9");
    let begun = [c9.as_str(), BEGIN, ROW];
    let end = format!("{:x}\r\n{END}\n\r\n", END.len() + 1).into_bytes();
    let late_end = vec![
        (Duration::ZERO, chunked(&begun, false)),
        (Duration::from_millis(1500), end),
        (Duration::ZERO, b"0\r\n\r\n".to_vec()),
    ];
    let open = stalled(&[&c9, BEGIN, ROW, END]);
    // Each case spends half its cap or more before the check, which gets the rest and its second.
    let cap = 3;
    for (case, parts) in [("a late end", late_end), ("an open body", open)] {
        let server = routed(hrana_unchecked(false, parts)).await;
        let mut s = drained_session(&server, Duration::from_secs(cap)).await;
        owe_write(&mut s, RETURNING).await;
        let started = Instant::now();
        s.settle().await.expect("the write is saved");
        let took = started.elapsed();
        let most = Duration::from_secs(cap + 1) + Duration::from_millis(900);
        assert!(took < most, "{case}: {took:?}");
    }
}

/// After the 300 ms bound of the tests below, and inside the second the check always gets.
const PAST_THE_BOUND: Duration = Duration::from_millis(800);

/// The write in a transaction whose check came late is `end`, and the transaction goes on.
async fn assert_late_check_read(server: &Routed, s: &mut Session, end: Result<(), ExecuteError>) {
    assert!(end.is_ok(), "the late answer is read: {end:?}");
    assert_eq!(checks_on_c9(server), 1, "the check is not sent again");
    s.script("SELECT 1").next().await.unwrap().unwrap();
    let baton = sent(server, "describe").pop().unwrap()["baton"].clone();
    assert!(baton.is_string(), "the transaction goes on: {baton}");
}

#[tokio::test]
async fn a_check_answered_past_the_drain_cap_but_within_its_second_is_read() {
    let ends = at_once(chunked(&[&head("c9"), BEGIN, ROW, END], true));
    let server = routed(hrana_checked_after(PAST_THE_BOUND, true, ends)).await;
    let mut s = drained_session(&server, Duration::from_millis(300)).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    owe_write(&mut s, RETURNING).await;
    let settled = s.settle().await;
    assert_late_check_read(&server, &mut s, settled).await;
}

#[tokio::test]
async fn a_check_answered_past_the_statement_timeout_but_within_its_second_is_read() {
    let ends = at_once(ending_reply("c9"));
    let server = routed(hrana_checked_after(PAST_THE_BOUND, true, ends)).await;
    let mut s = timed_session(&server, Duration::from_millis(300)).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    let (_, end) = read(&mut s, FAILED_WRITE).await;
    assert_late_check_read(&server, &mut s, end).await;
}

#[tokio::test]
async fn a_check_answered_within_a_second_of_a_cancel_is_read() {
    let ends = at_once(ending_reply("c9"));
    let server = routed(hrana_checked_after(Duration::from_millis(300), true, ends)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    // Every wait of the write but its check is over by the time of the cancel.
    let handle = s.cancel_handle();
    let cancel = async {
        while checks_on_c9(&server) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.cancel();
    };
    let ((_, end), ()) = tokio::join!(read(&mut s, FAILED_WRITE), cancel);
    assert_late_check_read(&server, &mut s, end).await;
}

/// A driver with no session around it, so a test can execute a statement that was prepared
/// before the one ahead of it ended: preparing spends the cancels so far, executing does not.
async fn bare_driver(server: &Routed, drain: Duration) -> LibsqlDriver {
    let client = Client::new(&conn(&server.url), None, None).unwrap();
    let scope = probe(&client).await.unwrap();
    LibsqlDriver {
        shared: Arc::new(Shared {
            client,
            scope,
            read_only: false,
            timeout: None,
            drain,
            cancel: Arc::new(LibsqlCancel::new()),
            cut_write: AtomicBool::new(false),
            state: Mutex::new(State::Idle { baton: None }),
            ended: watch::Sender::new(None),
            unreported: Mutex::default(),
            later_lost: Arc::default(),
        }),
    }
}

/// Prepares a write and a read, executes the write, and cancels while its check is unanswered:
/// at its live end, or when `owed` while the read drains it. Gives what the read's execute says
/// and how many statements were sent.
async fn cancelled_in_the_check_before_a_read(owed: bool) -> (Result<(), ExecuteError>, usize) {
    let ends = at_once(chunked(&[&head("c9"), BEGIN, ROW, END], true));
    let server = routed(hrana_unchecked(false, ends)).await;
    let mut driver = bare_driver(&server, ROOMY_DRAIN).await;
    let mut write = driver.start_script(RETURNING);
    let mut next = driver.start_script("SELECT 1");
    LibsqlDriver::prepare_next(&mut write)
        .await
        .unwrap()
        .unwrap();
    LibsqlDriver::prepare_next(&mut next)
        .await
        .unwrap()
        .unwrap();
    let cancel = async {
        while checks_on_c9(&server) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        driver.shared.cancel.cancel();
    };
    let run = async {
        let (_, mut stream) = LibsqlDriver::execute(&mut write, Limits::default()).await?;
        if !owed {
            while let StreamItem::Batch(_) = LibsqlDriver::next_event(&mut stream).await? {}
        }
        drop(stream);
        LibsqlDriver::execute(&mut next, Limits::default())
            .await
            .map(|_| ())
    };
    let (end, ()) = tokio::join!(run, cancel);
    (end, sent(&server, "cursor").len())
}

#[tokio::test]
async fn a_cancel_spent_on_a_live_check_does_not_stop_the_next_statement() {
    let (end, sent) = cancelled_in_the_check_before_a_read(false).await;
    assert!(end.is_ok() && sent == 2, "{end:?}, {sent} sent");
}

#[tokio::test]
async fn a_cancel_while_an_owed_statement_is_checked_stops_the_next_one() {
    let (end, sent) = cancelled_in_the_check_before_a_read(true).await;
    assert!(
        matches!(end, Err(ExecuteError::Cancelled)) && sent == 1,
        "{end:?}, {sent} sent"
    );
}

/// How long a test lets a drain run before it drops the call.
const DROPPED_AT: Duration = Duration::from_millis(100);

/// Drops `call` while it still waits.
async fn dropped_waiting<F: Future>(call: F) {
    let early = tokio::time::timeout(DROPPED_AT, call).await;
    assert!(early.is_err(), "the call is still waiting");
}

#[tokio::test]
async fn a_settle_dropped_mid_drain_does_not_make_the_next_settle_ok() {
    for (sql, held) in [
        (FAILED_WRITE, false),
        (FAILED_WRITE, true),
        ("COMMIT", true),
    ] {
        let head = head("c9");
        let (_server, mut s) = stalling_session(&[head.as_str(), BEGIN_NONE], held).await;
        owe_write(&mut s, sql).await;
        dropped_waiting(s.settle()).await;
        let settled = s.settle().await;
        assert!(
            settled.is_err(),
            "{sql}, held {held}: its end was never read"
        );
    }
}

#[tokio::test]
async fn a_settle_dropped_mid_drain_does_not_make_close_ok() {
    let head = head("c9");
    let (_server, mut s) = stalling_session(&[head.as_str(), BEGIN_NONE], false).await;
    owe_write(&mut s, FAILED_WRITE).await;
    dropped_waiting(s.settle()).await;
    let closed = s.close().await;
    assert!(closed.is_err(), "its end was never read");
}

#[tokio::test]
async fn a_next_statement_dropped_mid_drain_does_not_make_settle_ok() {
    let head = head("c9");
    let (_server, mut s) = stalling_session(&[head.as_str(), BEGIN_NONE], false).await;
    owe_write(&mut s, FAILED_WRITE).await;
    dropped_waiting(s.script("SELECT 1").next()).await;
    let settled = s.settle().await;
    assert!(settled.is_err(), "its end was never read");
}

#[tokio::test]
async fn a_truncating_drain_dropped_does_not_make_settle_ok() {
    let head = head("c9");
    let lines = [head.as_str(), BEGIN, ROW, ROW];
    let (_server, mut s) = stalling_session(&lines, false).await;
    {
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
        dropped_waiting(stream.next_batch()).await;
    }
    let settled = s.settle().await;
    assert!(settled.is_err(), "its end was never read");
}

#[tokio::test]
async fn a_settle_dropped_in_the_check_keeps_the_statements_own_failure() {
    let whole = chunked(&[head("c9").as_str(), BEGIN, ROW, FAILED], true);
    let server = routed(hrana_unchecked(false, at_once(whole))).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    owe_write(&mut s, RETURNING).await;
    dropped_waiting(s.settle()).await;
    let settled = tokio::time::timeout(ROOMY_DRAIN * 2, s.settle()).await;
    assert!(
        settled.as_ref().is_ok_and(constraint),
        "the failure was read, then lost: {settled:?}"
    );
}

/// Well past `DROPPED_AT`, when the statement of a resumed drain ends.
const AFTER_THE_DROP: Duration = Duration::from_millis(500);

/// A call dropped while it drains what an earlier one left.
#[derive(Debug, Clone, Copy)]
enum Dropper {
    Settle,
    NextStatement,
    Truncating,
}

#[tokio::test]
async fn a_dropped_drain_is_resumed_and_the_statement_told_once() {
    for by in [Dropper::Settle, Dropper::NextStatement, Dropper::Truncating] {
        for fails in [false, true] {
            let c9 = head("c9");
            let end = if fails { FAILED } else { END };
            let mut parts = at_once(chunked(&[&c9, BEGIN, ROW, ROW], false));
            let line = format!("{:x}\r\n{end}\n\r\n0\r\n\r\n", end.len() + 1);
            parts.push((AFTER_THE_DROP, line.into_bytes()));
            let (server, mut s) = answering(parts, false).await;
            match by {
                Dropper::Settle => {
                    owe_write(&mut s, RETURNING).await;
                    dropped_waiting(s.settle()).await;
                }
                Dropper::NextStatement => {
                    owe_write(&mut s, RETURNING).await;
                    dropped_waiting(s.script("SELECT 1").next()).await;
                }
                Dropper::Truncating => {
                    let mut script = s.script(RETURNING);
                    let p = script.next().await.unwrap().unwrap();
                    let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
                    dropped_waiting(stream.next_batch()).await;
                }
            }
            let settled = s.settle().await;
            if fails {
                assert!(constraint(&settled), "{by:?}: {settled:?}");
            } else {
                assert!(settled.is_ok(), "{by:?}: {settled:?}");
            }
            s.settle().await.expect("told once");
            assert_eq!(sent(&server, "cursor").len(), 1, "{by:?}: sent once");
            goes_on(&mut s).await;
        }
    }
}

/// Statements whose end was read, whether they run in a transaction and fail, and why the
/// session has ended when the check after them was dropped; `None` is a session that goes on.
const READ_ENDS: [(&str, bool, bool, Option<&str>); 6] = [
    (RETURNING, false, false, None),
    (RETURNING, false, true, None),
    (RETURNING, true, false, Some(STATE_UNREAD)),
    (RETURNING, true, true, Some(STATE_UNREAD)),
    ("COMMIT", true, false, None),
    ("RELEASE s", true, false, Some(UNCONFIRMED)),
];

/// A session whose next statement ends as `fails` says, and is then held up for longer than any
/// test waits: in its body's end when `tail`, else in its check.
async fn held_up_after_its_end(tail: bool, held: bool, fails: bool) -> (Routed, Session) {
    let c9 = head("c9");
    let lines = [c9.as_str(), BEGIN, ROW, if fails { FAILED } else { END }];
    let parts = if tail {
        stalled(&lines)
    } else {
        at_once(chunked(&lines, true))
    };
    let server = routed(hrana_unchecked(held, parts)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

/// After a call dropped past a statement's end, for each of `READ_ENDS` and each place to wait:
/// settle, close and a next statement each tell what was read. `drop_call` runs the statement
/// and drops the call.
async fn assert_read_ends_are_kept(drop_call: impl AsyncFn(&mut Session, &str)) {
    for tail in [true, false] {
        for (sql, held, fails, why) in READ_ENDS {
            let case = format!("{sql}, tail {tail}, held {held}, fails {fails}");
            // What a settle or close says of it: its own failure first, then the session's end.
            let told = |end: &Result<(), ExecuteError>| match (fails, why) {
                (true, _) => constraint(end),
                (false, Some(why)) => ended_with(end, why),
                (false, None) => end.is_ok(),
            };
            let next_says = |next: &Result<(), ExecuteError>| match why {
                Some(why) => ended_with(next, why),
                None => next.is_ok(),
            };

            let (server, mut s) = held_up_after_its_end(tail, held, fails).await;
            drop_call(&mut s, sql).await;
            let settled = s.settle().await;
            assert!(told(&settled), "{case}, settle: {settled:?}");
            s.settle().await.expect("told once");
            let (_, next) = read(&mut s, "SELECT 1").await;
            assert!(next_says(&next), "{case}, after settle: {next:?}");
            assert!(eventually(&server, "close", "c9").await, "{case}: closed");

            let (_server, mut s) = held_up_after_its_end(tail, held, fails).await;
            drop_call(&mut s, sql).await;
            let closed = s.close().await;
            assert!(told(&closed), "{case}, close: {closed:?}");

            let (_server, mut s) = held_up_after_its_end(tail, held, fails).await;
            drop_call(&mut s, sql).await;
            let (_, next) = read(&mut s, "SELECT 1").await;
            assert!(next_says(&next), "{case}, next: {next:?}");
            let settled = s.settle().await;
            assert!(told(&settled), "{case}, settle after next: {settled:?}");
        }
    }
}

#[tokio::test]
async fn a_settle_dropped_after_the_statements_end_keeps_what_it_read() {
    assert_read_ends_are_kept(async |s: &mut Session, sql: &str| {
        owe_write(s, sql).await;
        dropped_waiting(s.settle()).await;
    })
    .await;
}

#[tokio::test]
async fn a_next_statement_dropped_after_the_owed_ones_end_keeps_what_it_read() {
    assert_read_ends_are_kept(async |s: &mut Session, sql: &str| {
        owe_write(s, sql).await;
        dropped_waiting(s.script("SELECT 1").next()).await;
    })
    .await;
}

#[tokio::test]
async fn a_live_call_dropped_after_the_statements_end_keeps_what_it_read() {
    assert_read_ends_are_kept(async |s: &mut Session, sql: &str| {
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        dropped_waiting(async { while let Ok(Some(_)) = stream.next_batch().await {} }).await;
    })
    .await;
}

#[tokio::test]
async fn an_execute_dropped_in_the_check_after_a_failure_before_its_columns_keeps_it() {
    let whole = chunked(&[&head("c9"), FAILED], true);
    let server = routed(hrana_unchecked(false, at_once(whole))).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    {
        let mut script = s.script(FAILED_WRITE);
        let p = script.next().await.unwrap().unwrap();
        dropped_waiting(p.execute(Limits::default())).await;
    }
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn an_error_returned_to_its_live_caller_is_not_reported_again() {
    // Before the columns, after them, and at the end of a truncating drain.
    let c9 = head("c9");
    let early = [c9.as_str(), FAILED];
    let late = [c9.as_str(), BEGIN, ROW, ROW, FAILED];
    let all = Limits::default;
    let cases = [
        (&early[..], all()),
        (&late[..], all()),
        (&late[..], limited(1, OnTruncate::Drain)),
    ];
    for (lines, limits) in cases {
        let (_server, mut s) = answering(at_once(chunked(lines, true)), true).await;
        let end = {
            let mut script = s.script(RETURNING);
            let p = script.next().await.unwrap().unwrap();
            match p.execute(limits).await {
                Err(e) => Err(e),
                Ok(mut stream) => loop {
                    match stream.next_batch().await {
                        Ok(Some(_)) => {}
                        Ok(None) => break Ok(()),
                        Err(e) => break Err(e),
                    }
                },
            }
        };
        assert!(constraint(&end), "{end:?}");
        s.settle().await.expect("told to its caller already");
        s.close().await.expect("told to its caller already");
    }
}

/// A session owing a write that fails in a transaction the server then no longer has.
async fn owed_failure_taken_back() -> Session {
    let failing = chunked(&[&head("c2"), BEGIN, ROW, FAILED], true);
    let replies = vec![ending_reply("c1"), failing];
    let server = routed(hrana(replies, vec![false, true])).await;
    let mut s = session(&server).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    owe_write(&mut s, RETURNING).await;
    s
}

#[tokio::test]
async fn settle_tells_an_owed_failure_before_the_end_of_its_transaction() {
    let mut s = owed_failure_taken_back().await;
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, TAKEN_BACK), "{next:?}");
}

#[tokio::test]
async fn close_tells_an_owed_failure_before_the_end_of_its_transaction() {
    let closed = owed_failure_taken_back().await.close().await;
    assert!(constraint(&closed), "{closed:?}");
}

#[tokio::test]
async fn a_next_statement_tells_the_end_of_the_transaction_and_leaves_the_failure_to_settle() {
    let mut s = owed_failure_taken_back().await;
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, TAKEN_BACK), "{next:?}");
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

#[tokio::test]
async fn an_earlier_failure_does_not_hide_the_unknown_fate_of_the_owed_write() {
    let (_server, mut s) = failure_then_owed(stalled(&[&head("c9"), BEGIN_NONE])).await;
    let settled = s.settle().await;
    assert!(
        matches!(settled, Err(ExecuteError::WriteUnconfirmed)),
        "{settled:?}"
    );
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

/// A session that owes a write answered by `parts` and keeps the failure of the one before it.
async fn failure_then_owed(parts: Parts) -> (Routed, Session) {
    let server = routed(hrana_then(vec![failing_reply("c1")], Vec::new(), parts)).await;
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
    // The second write's prepare drains the first, whose failure stays unreported.
    owe_write(&mut s, "/*unknown*/ UPDATE t SET x = 1").await;
    owe_write(&mut s, FAILED_WRITE).await;
    (server, s)
}

#[tokio::test]
async fn closing_after_a_failed_and_a_lost_write_tells_both() {
    let (_server, s) = failure_then_owed(stalled(&[&head("c9"), BEGIN_NONE])).await;
    tells_both(&promptly(s.close()).await);

    let cut = at_once(chunked(&[&head("c9"), BEGIN_NONE], false));
    let (_server, s) = failure_then_owed(cut).await;
    let closed = promptly(s.close()).await;
    assert!(ended_after_a_failure(&closed, UNCONFIRMED), "{closed:?}");
}

#[tokio::test]
async fn closing_after_a_failed_write_and_a_lost_commit_tells_both() {
    let before = vec![ending_reply("c1"), failing_reply("c2")];
    let cut = at_once(chunked(&[&head("c9"), BEGIN_NONE], false));
    let server = routed(hrana_then(before, vec![false, false], cut)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    promptly(read(&mut s, "BEGIN")).await.1.unwrap();
    promptly(owe_write(&mut s, FAILED_WRITE)).await;
    promptly(owe_write(&mut s, "COMMIT")).await;
    let closed = promptly(s.close()).await;
    assert!(ended_after_a_failure(&closed, UNCONFIRMED), "{closed:?}");
}

#[tokio::test]
async fn a_cut_write_rolled_back_after_a_failed_one_is_told_with_it_once_each() {
    let cut = || {
        let limits = limited(1, OnTruncate::Close);
        closed_by_a_cut(RETURNING, limits, Before::OwedFailureInTransaction)
    };
    let (_server, s) = cut().await;
    let closed = promptly(s.close()).await;
    assert!(ended_after_a_failure(&closed, DROPPED), "{closed:?}");

    let (_server, mut s) = cut().await;
    let settled = promptly(s.settle()).await;
    assert!(ended_with(&settled, DROPPED), "{settled:?}");
    let settled = promptly(s.settle()).await;
    assert!(constraint(&settled), "{settled:?}");
    promptly(s.close()).await.expect("each told once");
}

#[tokio::test]
async fn closing_after_two_failed_writes_tells_the_older_and_warns_of_neither() {
    let failing = at_once(failing_reply("c9"));
    let (_server, s) = failure_then_owed(failing).await;
    let closed = promptly(s.close()).await;
    assert!(constraint(&closed), "{closed:?}");
}

// The cap rolled the later write back, so the close names both ends and warns of nothing.
#[tokio::test]
async fn closing_at_the_cap_in_a_transaction_tells_an_earlier_failure_too() {
    let before = vec![ending_reply("c1"), failing_reply("c2")];
    let stall = stalled(&[&head("c9"), BEGIN_NONE]);
    let server = routed(hrana_then(before, vec![false, false], stall)).await;
    let mut s = drained_session(&server, Duration::from_millis(200)).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    owe_write(&mut s, FAILED_WRITE).await;
    owe_write(&mut s, FAILED_WRITE).await;
    let closed = promptly(s.close()).await;
    let capped = ExecuteError::StoppedAtDrainCap.to_string();
    assert!(ended_after_a_failure(&closed, &capped), "{closed:?}");
}

#[tokio::test]
async fn an_end_of_unknown_outcome_keeps_its_mark_and_tells_an_earlier_failure() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let driver = bare_driver(&server, ROOMY_DRAIN).await;
    let earlier = ExecuteError::database("SQLITE_CONSTRAINT", "FOREIGN KEY constraint failed");
    let joined = format!("the server went away; an earlier statement failed: {earlier}");
    driver.shared.keep_unreported(earlier);
    let end = ExecuteError::answer_lost("the server went away", false);
    let told = driver.with_earlier(Err(end));
    let later_lost = driver.later_lost().load(Ordering::SeqCst);
    assert!(!later_lost);

    // What a session's close does with the answer, a write still unconfirmed.
    let mut flag = Unconfirmed::new(Engine::Libsql, false);
    flag.commit_sent().store(true, Ordering::SeqCst);
    let told = flag.after_earlier(told, later_lost);
    let told = flag.seen(told).unwrap_err();
    assert!(told.write_unconfirmed() && told.closes_session(), "{told}");
    assert!(
        matches!(&told, ExecuteError::AnswerLost { reason, session_open: false, .. }
            if *reason == joined),
        "{told}"
    );
}

// A stream read again after a call on it was dropped gives what that call had read or would have
// read: the rows first, then the statement's real end.

/// A session whose next cursor answers `parts`; when `held`, inside a transaction that every later
/// check says is still open.
async fn holding(parts: Parts, held: bool) -> (Routed, Session) {
    let (before, autocommit) = if held {
        (vec![ending_reply("c1")], vec![false; 8])
    } else {
        (Vec::new(), Vec::new())
    };
    let server = routed(hrana_then(before, autocommit, parts)).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

/// Two rows at once, then `end` and the body's end `AFTER_THE_DROP`.
fn ends_after_the_drop(end: &str) -> Parts {
    let mut parts = at_once(chunked(&[&head("c9"), BEGIN, ROW, ROW], false));
    let line = format!("{:x}\r\n{end}\n\r\n0\r\n\r\n", end.len() + 1);
    parts.push((AFTER_THE_DROP, line.into_bytes()));
    parts
}

/// What a stream gave once the calls on it before were dropped.
#[derive(Debug)]
struct ReadAgain {
    /// The rows of each batch, in order.
    batches: Vec<usize>,
    end: Result<Outcome, ExecuteError>,
}

/// Runs `sql` under `limits`, drops `drops` reads of its stream while they wait, then reads the
/// same stream to its end.
async fn read_again(s: &mut Session, sql: &str, limits: Limits, drops: usize) -> ReadAgain {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limits).await.unwrap();
    for _ in 0..drops {
        dropped_waiting(stream.next_batch()).await;
    }
    let mut batches = Vec::new();
    let rest = async {
        loop {
            match stream.next_batch().await {
                Ok(Some(b)) => batches.push(b.len()),
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            }
        }
    };
    let end = tokio::time::timeout(PAST_THE_CAP, rest)
        .await
        .expect("the repeated read answers");
    let end = end.map(|()| stream.outcome().cloned().expect("an outcome once done"));
    ReadAgain { batches, end }
}

/// The one row came once and first, then a clean end that counts it, cut short by `cut`.
fn done_after_its_row(again: &ReadAgain, cut: Option<TruncatedBy>) -> bool {
    again.batches == [1]
        && again.end.as_ref().is_ok_and(|o| {
            o.rows == 1
                && o.truncated == cut.is_some()
                && o.truncated_by == cut
                && o.rows_affected.is_none()
        })
}

/// The one row came once and first, then an error `is` accepts.
fn failed_after_its_row(
    again: ReadAgain,
    is: impl FnOnce(&Result<(), ExecuteError>) -> bool,
) -> bool {
    again.batches == [1] && is(&again.end.map(|_| ()))
}

/// Nothing is told twice, and `sql` was sent once: `before` counts the cursors ahead of it.
async fn assert_told_and_sent_once(server: &Routed, s: &mut Session, before: bool, case: &str) {
    let settled = s.settle().await;
    assert!(settled.is_ok(), "{case}, told already: {settled:?}");
    let cursors = sent(server, "cursor").len();
    assert_eq!(cursors, 1 + usize::from(before), "{case}: sent once");
}

#[tokio::test]
async fn a_stream_read_again_after_a_dropped_drain_does_not_say_the_session_closed() {
    for held in [false, true] {
        for fails in [false, true] {
            for drops in [1, 2] {
                let case = format!("held {held}, fails {fails}, {drops} drops");
                let parts = ends_after_the_drop(if fails { FAILED } else { END });
                let (server, mut s) = holding(parts, held).await;
                let limits = limited(1, OnTruncate::Drain);
                let again = read_again(&mut s, RETURNING, limits, drops).await;
                let seen = format!("{case}: {again:?}");
                let right = if fails {
                    failed_after_its_row(again, constraint)
                } else {
                    done_after_its_row(&again, Some(TruncatedBy::Rows))
                };
                assert!(right, "{seen}");
                assert_told_and_sent_once(&server, &mut s, held, &case).await;
                goes_on(&mut s).await;
            }
        }
    }
}

/// Drops a read in the wait after each end of `READ_ENDS` that `fails` or not, live or at the end
/// of a truncating drain, then reads the stream again.
async fn assert_dropped_checks_are_told(fails: bool) {
    for cut in [None, Some(TruncatedBy::Rows)] {
        for tail in [true, false] {
            for (sql, held, _, why) in READ_ENDS.into_iter().filter(|end| end.2 == fails) {
                let case = format!("{sql}, held {held}, tail {tail}, cut {cut:?}");
                let limits = match cut {
                    Some(_) => limited(0, OnTruncate::Drain),
                    None => Limits::default(),
                };
                let (server, mut s) = held_up_after_its_end(tail, held, fails).await;
                // A drain that starts at the first row has none to give.
                let rows = usize::from(cut.is_none());
                let again = read_again(&mut s, sql, limits, 1).await;
                assert_eq!(again.batches, vec![1; rows], "{case}: {again:?}");
                match (fails, why) {
                    (true, _) => {
                        let end = again.end.map(|_| ());
                        assert!(constraint(&end), "{case}: {end:?}");
                    }
                    (false, Some(why)) => {
                        let end = again.end.map(|_| ());
                        assert!(ended_with(&end, why), "{case}: {end:?}");
                    }
                    (false, None) => {
                        let o = again.end.unwrap_or_else(|e| panic!("{case}: {e:?}"));
                        assert_eq!((o.rows, o.truncated_by), (rows as u64, cut), "{case}");
                    }
                }
                assert_told_and_sent_once(&server, &mut s, held, &case).await;
                let (_, next) = read(&mut s, "SELECT 1").await;
                match why {
                    Some(why) => assert!(ended_with(&next, why), "{case}, next: {next:?}"),
                    None => assert!(next.is_ok(), "{case}, next: {next:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn a_stream_read_again_after_a_dropped_check_does_not_say_the_session_closed() {
    assert_dropped_checks_are_told(false).await;
}

#[tokio::test]
async fn a_stream_read_again_after_a_failures_dropped_check_does_not_say_the_session_closed() {
    assert_dropped_checks_are_told(true).await;
}

#[tokio::test]
async fn a_stream_read_again_after_a_dropped_check_keeps_its_count_of_changed_rows() {
    let server = routed(hrana_unchecked(false, at_once(affecting_reply("c9")))).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let again = read_again(&mut s, FAILED_WRITE, Limits::default(), 1).await;
    let affected = again.end.map(|o| o.rows_affected);
    assert!(matches!(affected, Ok(Some(1))), "{affected:?}");
}

#[tokio::test]
async fn a_resumed_drain_past_its_cap_says_what_became_of_the_write() {
    for held in [false, true] {
        let c9 = head("c9");
        let (server, mut s) = stalling_session(&[&c9, BEGIN, ROW, ROW], held).await;
        let limits = limited(1, OnTruncate::Drain);
        let again = read_again(&mut s, RETURNING, limits, 1).await;
        let seen = format!("held {held}: {again:?}");
        let right = failed_after_its_row(again, |end| match end {
            Err(ExecuteError::StoppedAtDrainCap) => held,
            Err(ExecuteError::WriteUnconfirmed) => !held,
            _ => false,
        });
        assert!(right, "{seen}");
        assert_told_and_sent_once(&server, &mut s, held, &seen).await;
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(matches!(next, Err(ExecuteError::SessionClosed)), "{next:?}");
    }
}

#[tokio::test]
async fn a_stream_dropped_between_its_kept_rows_and_its_kept_failure_leaves_it_to_settle() {
    let (_server, mut s) = held_up_after_its_end(false, false, true).await;
    {
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(Limits::default()).await.unwrap();
        dropped_waiting(stream.next_batch()).await;
        let batch = stream.next_batch().await.expect("the rows come first");
        assert_eq!(batch.expect("a batch").len(), 1);
    }
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    s.settle().await.expect("told once");
}

#[tokio::test]
async fn an_execute_dropped_in_a_held_failures_check_tells_the_failure_and_the_end() {
    let whole = chunked(&[&head("c9"), FAILED], true);
    let server = routed(hrana_unchecked(true, at_once(whole))).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    read(&mut s, "BEGIN").await.1.unwrap();
    {
        let mut script = s.script(FAILED_WRITE);
        let p = script.next().await.unwrap().unwrap();
        dropped_waiting(p.execute(Limits::default())).await;
    }
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    let (_, next) = read(&mut s, "SELECT 1").await;
    assert!(ended_with(&next, STATE_UNREAD), "{next:?}");
}

#[tokio::test]
async fn an_execute_dropped_before_its_columns_is_settled_later() {
    let c9 = head("c9");
    let mut parts = at_once(chunked(&[&c9], false));
    let rest = chunked(&[BEGIN, ROW, FAILED], true);
    let at = rest.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    parts.push((AFTER_THE_DROP, rest[at..].to_vec()));
    let (server, mut s) = holding(parts, false).await;
    {
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        dropped_waiting(p.execute(Limits::default())).await;
    }
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    assert_told_and_sent_once(&server, &mut s, false, "before its columns").await;
    goes_on(&mut s).await;
}

// A failure read together with the rows before it waits in the stream for the next call; these
// drop the stream before that call.

/// Reads one batch of `sql` and drops the stream and its script.
async fn dropped_after_a_batch(s: &mut Session, sql: &str) -> usize {
    dropped_after_a_batch_under(s, sql, Limits::default()).await
}

/// `dropped_after_a_batch` under `limits`.
async fn dropped_after_a_batch_under(s: &mut Session, sql: &str, limits: Limits) -> usize {
    let mut script = s.script(sql);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(limits).await.unwrap();
    let batch = stream.next_batch().await.expect("the rows come first");
    batch.expect("a batch").len()
}

/// A statement whose failure came with its one row.
fn fails_after_its_row() -> Parts {
    at_once(chunked(&[&head("c9"), BEGIN, ROW, FAILED], true))
}

async fn assert_settle_tells_a_dropped_failure(held: bool) {
    let (_server, mut s) = holding(fails_after_its_row(), held).await;
    assert_eq!(dropped_after_a_batch(&mut s, RETURNING).await, 1);
    let settled = s.settle().await;
    assert!(constraint(&settled), "held {held}: {settled:?}");
    s.settle().await.expect("told once");
    goes_on(&mut s).await;
}

async fn assert_close_tells_a_dropped_failure(held: bool) {
    let (_server, mut s) = holding(fails_after_its_row(), held).await;
    assert_eq!(dropped_after_a_batch(&mut s, RETURNING).await, 1);
    let closed = s.close().await;
    assert!(constraint(&closed), "held {held}: {closed:?}");
}

#[tokio::test]
async fn settle_tells_the_failure_of_a_write_dropped_after_its_rows() {
    assert_settle_tells_a_dropped_failure(false).await;
}

#[tokio::test]
async fn settle_tells_the_failure_of_a_held_write_dropped_after_its_rows() {
    assert_settle_tells_a_dropped_failure(true).await;
}

#[tokio::test]
async fn close_tells_the_failure_of_a_write_dropped_after_its_rows() {
    assert_close_tells_a_dropped_failure(false).await;
}

#[tokio::test]
async fn close_tells_the_failure_of_a_held_write_dropped_after_its_rows() {
    assert_close_tells_a_dropped_failure(true).await;
}

#[tokio::test]
async fn a_next_statement_leaves_the_failure_of_a_write_dropped_after_its_rows_to_settle() {
    let (_server, mut s) = holding(fails_after_its_row(), false).await;
    dropped_after_a_batch(&mut s, RETURNING).await;
    goes_on(&mut s).await;
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
}

#[tokio::test]
async fn an_autocommit_read_that_fails_after_its_rows_and_is_dropped_stays_quiet() {
    for parts in [
        fails_after_its_row(),
        at_once(chunked(&[&head("c9"), BEGIN, ROW], false)),
    ] {
        let (_server, mut s) = holding(parts, false).await;
        assert_eq!(dropped_after_a_batch(&mut s, "SELECT x FROM t").await, 1);
        s.settle()
            .await
            .expect("a dropped read has nothing to tell");
        goes_on(&mut s).await;
        s.close().await.expect("a dropped read has nothing to tell");
    }
}

/// Rows, then a failure at the fifth.
fn failing_at_row_five(failing: &str) -> String {
    format!(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 9) \
         SELECT CASE WHEN i = 5 THEN {failing} ELSE i END FROM n"
    )
}

/// Tables with an immediate and a deferred foreign key to an empty parent.
async fn sqld_foreign_keys(server: &SqldTurn, table: &str) {
    server
        .run(&[
            &format!("DROP TABLE IF EXISTS {table}_i"),
            &format!("DROP TABLE IF EXISTS {table}_d"),
            &format!("DROP TABLE IF EXISTS {table}_p"),
            &format!("CREATE TABLE {table}_p(id INTEGER PRIMARY KEY)"),
            &format!("CREATE TABLE {table}_i(x REFERENCES {table}_p(id))"),
            &format!(
                "CREATE TABLE {table}_d(x REFERENCES {table}_p(id) DEFERRABLE INITIALLY DEFERRED)"
            ),
        ])
        .await;
}

async fn assert_sqld_settle_tells(sql: &str, table: &str, held: bool, rows: usize) {
    let server = sqld_turn(table).await;
    sqld_foreign_keys(&server, table).await;
    let mut s = sqld_session(&server, server.url(), None, None).await;
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    assert_eq!(dropped_after_a_batch(&mut s, sql).await, rows);
    let settled = s.settle().await;
    assert!(
        matches!(settled, Err(ExecuteError::Database { .. })),
        "{sql}: {settled:?}"
    );
    s.settle().await.expect("told once");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn sqld_settle_tells_a_deferred_foreign_key_failure_after_the_rows_of_a_dropped_write() {
    // Outside a transaction a deferred key is checked as the statement ends, after its rows.
    let sql = "INSERT INTO late_fk_d VALUES (1), (2) RETURNING x";
    assert_sqld_settle_tells(sql, "late_fk", false, 2).await;
}

#[tokio::test]
async fn sqld_settle_tells_the_failure_of_a_held_read_dropped_after_its_rows() {
    let sql = failing_at_row_five("abs(-9223372036854775803 - i)");
    assert_sqld_settle_tells(&sql, "late_read", true, 4).await;
}

/// What a stream stopped with behind its one row, when it was dropped before telling it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Left {
    /// The statement's own error.
    Failed,
    /// The same, in a transaction the server then no longer has.
    FailedTakenBack,
    /// A clean end, in a transaction the server then no longer has.
    TakenBack,
    /// A body that broke off.
    Cut,
    /// A row the client cannot read.
    BadRow,
    /// A truncating drain that ran past its cap.
    Capped,
    Timeout,
    Cancel,
}

/// What a call says of a dropped result.
#[derive(Debug, Clone, Copy)]
enum Says {
    Nothing,
    Constraint,
    Ended(&'static str),
    AtTheCap,
    Unconfirmed,
    Closed,
}

impl Says {
    fn matches(self, end: &Result<(), ExecuteError>) -> bool {
        match self {
            Says::Nothing => end.is_ok(),
            Says::Constraint => constraint(end),
            Says::Ended(why) => ended_with(end, why),
            Says::AtTheCap => matches!(end, Err(ExecuteError::StoppedAtDrainCap)),
            Says::Unconfirmed => matches!(end, Err(ExecuteError::WriteUnconfirmed)),
            Says::Closed => matches!(end, Err(ExecuteError::SessionClosed)),
        }
    }
}

/// What a session says after a stream of it was dropped, by who asks first.
#[derive(Debug, Clone, Copy)]
struct Told {
    /// A settle that comes first, or a close.
    settle: Says,
    /// The statement after that settle.
    then_next: Says,
    /// A statement that comes first.
    next: Says,
    /// The settle after that statement.
    then_settle: Says,
}

impl Told {
    /// The same whoever asks first.
    fn always(settle: Says, next: Says) -> Told {
        Told {
            settle,
            then_next: next,
            next,
            then_settle: settle,
        }
    }
}

/// A row of two values under one column.
const BAD_ROW: &str = r#"{"type":"row","row":[{"type":"null"},{"type":"null"}]}"#;

/// A session just after a stream of `sql` was dropped behind its one row, `left` untold.
async fn dropped_with(left: Left, held: bool, sql: &str) -> (Routed, Session) {
    let c9 = head("c9");
    let parts = match left {
        Left::Failed | Left::FailedTakenBack => fails_after_its_row(),
        Left::TakenBack => at_once(chunked(&[&c9, BEGIN, ROW, END], true)),
        Left::Cut => at_once(chunked(&[&c9, BEGIN, ROW], false)),
        Left::BadRow => at_once(chunked(&[&c9, BEGIN, ROW, BAD_ROW], false)),
        Left::Capped => stalled(&[&c9, BEGIN, ROW, ROW]),
        Left::Timeout | Left::Cancel => stalled(&[&c9, BEGIN, ROW]),
    };
    let taken_back = matches!(left, Left::FailedTakenBack | Left::TakenBack);
    let (before, autocommit) = match (held, taken_back) {
        (false, _) => (Vec::new(), Vec::new()),
        (true, false) => (vec![ending_reply("c1")], vec![false; 8]),
        (true, true) => (vec![ending_reply("c1")], vec![false]),
    };
    let server = routed(hrana_then(before, autocommit, parts)).await;
    let mut s = match left {
        Left::Timeout => timed_session(&server, Duration::from_millis(300)).await,
        Left::Capped => drained_session(&server, Duration::from_millis(300)).await,
        Left::Failed
        | Left::FailedTakenBack
        | Left::TakenBack
        | Left::Cut
        | Left::BadRow
        | Left::Cancel => drained_session(&server, ROOMY_DRAIN).await,
    };
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    let limits = if left == Left::Capped {
        limited(1, OnTruncate::Drain)
    } else {
        Limits::default()
    };
    let handle = s.cancel_handle();
    let stop = async {
        if left == Left::Cancel {
            cursors_seen(&server, usize::from(held) + 1).await;
            tokio::time::sleep(LATE).await;
            handle.cancel();
        }
    };
    let (rows, ()) = tokio::join!(dropped_after_a_batch_under(&mut s, sql, limits), stop);
    assert_eq!(rows, 1, "{left:?}, held {held}, {sql}");
    (server, s)
}

/// Asks a session with `left` untold in each order: settle and then a statement, a statement and
/// then settle, and close. A later settle is always `Ok`.
async fn assert_told(left: Left, held: bool, sql: &str, told: Told) {
    let case = format!("{left:?}, held {held}, {sql}");
    let settle_first = async {
        let (_server, mut s) = dropped_with(left, held, sql).await;
        let settled = s.settle().await;
        assert!(told.settle.matches(&settled), "{case}, settle: {settled:?}");
        let again = s.settle().await;
        assert!(again.is_ok(), "{case}, told once: {again:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(told.then_next.matches(&next), "{case}, then next: {next:?}");
    };
    let next_first = async {
        let (_server, mut s) = dropped_with(left, held, sql).await;
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(told.next.matches(&next), "{case}, next: {next:?}");
        let settled = s.settle().await;
        let right = told.then_settle.matches(&settled);
        assert!(right, "{case}, then settle: {settled:?}");
        let again = s.settle().await;
        assert!(again.is_ok(), "{case}, told once: {again:?}");
    };
    let close_first = async {
        let (_server, s) = dropped_with(left, held, sql).await;
        let closed = s.close().await;
        assert!(told.settle.matches(&closed), "{case}, close: {closed:?}");
    };
    tokio::join!(settle_first, next_first, close_first);
}

/// A plain read, which outside a transaction is abandoned at once.
const PLAIN: &str = "SELECT x FROM t";

/// Statements stopped before their end, whether they run in a transaction, and what became of it.
const STOPPED_FATES: [(&str, bool, &str); 4] = [
    (RETURNING, false, UNCONFIRMED),
    (RETURNING, true, DROPPED),
    ("COMMIT", true, UNCONFIRMED),
    (PLAIN, true, DROPPED),
];

/// A result dropped with `left` untold says why the session ended, never the raw stop.
async fn assert_told_as_the_sessions_end(left: Left) {
    for (sql, held, why) in STOPPED_FATES {
        let told = Told::always(Says::Ended(why), Says::Ended(why));
        assert_told(left, held, sql, told).await;
    }
}

#[tokio::test]
async fn a_held_statement_dropped_before_it_told_its_failure_leaves_it_to_settle() {
    let told = Told::always(Says::Constraint, Says::Nothing);
    for sql in [RETURNING, PLAIN] {
        assert_told(Left::Failed, true, sql, told).await;
    }
}

#[tokio::test]
async fn a_result_dropped_before_it_told_that_its_transaction_was_taken_back_says_so_later() {
    let end = Says::Ended(TAKEN_BACK);
    let failed = Told::always(Says::Constraint, end);
    assert_told(Left::FailedTakenBack, true, RETURNING, failed).await;
    assert_told(Left::TakenBack, true, RETURNING, Told::always(end, end)).await;
}

#[tokio::test]
async fn a_result_dropped_before_it_told_its_cut_says_what_became_of_the_session() {
    assert_told_as_the_sessions_end(Left::Cut).await;
}

#[tokio::test]
async fn a_result_dropped_before_it_told_an_unreadable_row_says_what_became_of_the_session() {
    assert_told_as_the_sessions_end(Left::BadRow).await;
}

#[tokio::test]
async fn a_result_dropped_before_it_told_its_timeout_says_what_became_of_the_session() {
    assert_told_as_the_sessions_end(Left::Timeout).await;
}

#[tokio::test]
async fn a_result_dropped_before_it_told_its_cancel_says_what_became_of_the_session() {
    assert_told_as_the_sessions_end(Left::Cancel).await;
}

#[tokio::test]
async fn a_result_dropped_before_it_told_its_drain_cap_says_what_became_of_the_write() {
    let rolled_back = Told {
        settle: Says::AtTheCap,
        then_next: Says::Closed,
        next: Says::Unconfirmed,
        then_settle: Says::AtTheCap,
    };
    // Whoever asks first hears that the write's fate is unknown.
    let unknown = Told {
        settle: Says::Unconfirmed,
        then_next: Says::Closed,
        next: Says::Unconfirmed,
        then_settle: Says::Closed,
    };
    let a_read = Told::always(Says::AtTheCap, Says::Closed);
    for (sql, held, told) in [
        (RETURNING, true, rolled_back),
        (RETURNING, false, unknown),
        ("COMMIT", true, unknown),
        ("\u{feff}COMMIT", true, unknown),
        (PLAIN, true, a_read),
    ] {
        assert_told(Left::Capped, held, sql, told).await;
    }
}

#[tokio::test]
async fn a_read_stopped_outside_a_transaction_closes_its_stream_on_the_server() {
    for left in [
        Left::Cut,
        Left::BadRow,
        Left::Capped,
        Left::Timeout,
        Left::Cancel,
    ] {
        let (server, _s) = dropped_with(left, false, PLAIN).await;
        assert!(eventually(&server, "close", "c9").await, "{left:?}");
    }
}

/// Executes `PLAIN` on `driver` and drops its result with the server's answer still open.
async fn drop_a_running_read(driver: &mut LibsqlDriver) {
    let mut script = driver.start_script(PLAIN);
    promptly(LibsqlDriver::prepare_next(&mut script))
        .await
        .unwrap()
        .unwrap();
    let ran = promptly(LibsqlDriver::execute(&mut script, Limits::default())).await;
    drop(ran.expect("the columns arrive"));
}

#[tokio::test]
async fn a_read_dropped_outside_a_transaction_closes_its_stream_on_the_server() {
    let server = routed(hrana_then(
        Vec::new(),
        Vec::new(),
        stalled(&[&head("c9"), BEGIN, ROW]),
    ))
    .await;
    let mut driver = bare_driver(&server, ROOMY_DRAIN).await;
    drop_a_running_read(&mut driver).await;
    assert!(eventually(&server, "close", "c9").await);
}

#[tokio::test]
async fn an_unanswered_close_of_a_dropped_read_holds_up_nothing() {
    let inner = hrana_then(Vec::new(), Vec::new(), stalled(&[&head("c9"), BEGIN, ROW]));
    let server = routed(move |path: &str, body: &Value| {
        if body["requests"][0]["type"] == "close" && body["baton"] == "c9" {
            return vec![(Duration::from_secs(60), Vec::new())];
        }
        inner(path, body)
    })
    .await;
    let mut driver = bare_driver(&server, ROOMY_DRAIN).await;
    drop_a_running_read(&mut driver).await;
    assert!(eventually(&server, "close", "c9").await, "the close is out");

    let next = async {
        let mut script = driver.start_script("SELECT 1");
        LibsqlDriver::prepare_next(&mut script).await.unwrap()?;
        LibsqlDriver::execute(&mut script, Limits::default())
            .await
            .map(|_| ())
    };
    let next = tokio::time::timeout(Duration::from_secs(1), next).await;
    assert!(matches!(next, Ok(Ok(()))), "it does not wait: {next:?}");
    assert!(
        sent(&server, "cursor")[1]["baton"].is_null(),
        "a new stream"
    );

    let shared = Arc::downgrade(&driver.shared);
    drop(driver);
    let gone = tokio::time::timeout(Duration::from_secs(3), async {
        while shared.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    gone.await
        .expect("the close gives up and lets go of the session");
}

#[tokio::test]
async fn an_abandoned_read_dropped_before_it_told_its_end_stays_quiet() {
    let quiet = Told::always(Says::Nothing, Says::Nothing);
    for left in [
        Left::Failed,
        Left::Cut,
        Left::BadRow,
        Left::Capped,
        Left::Timeout,
        Left::Cancel,
    ] {
        assert_told(left, false, PLAIN, quiet).await;
    }
}

#[tokio::test]
async fn an_abandoned_read_dropped_in_its_failures_check_stays_quiet() {
    for tail in [true, false] {
        let (_server, mut s) = held_up_after_its_end(tail, false, true).await;
        {
            let mut script = s.script(PLAIN);
            let p = script.next().await.unwrap().unwrap();
            let mut stream = p.execute(Limits::default()).await.unwrap();
            dropped_waiting(stream.next_batch()).await;
        }
        let settled = s.settle().await;
        assert!(settled.is_ok(), "tail {tail}: {settled:?}");
        goes_on(&mut s).await;
    }
}

/// A session whose first write failed, drained unseen by the second, which is cut behind its row
/// and dropped before it told that.
async fn failure_then_untold_cut() -> Session {
    let failing = chunked(&[&head("c1"), BEGIN, ROW, FAILED], true);
    let cut = chunked(&[&head("c9"), BEGIN, ROW], false);
    let server = routed(hrana(vec![failing, cut], Vec::new())).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    owe_write(&mut s, RETURNING).await;
    assert_eq!(dropped_after_a_batch(&mut s, RETURNING).await, 1);
    s
}

#[tokio::test]
async fn an_older_failure_and_a_newer_end_are_both_told_the_end_first() {
    let mut s = failure_then_untold_cut().await;
    let settled = s.settle().await;
    assert!(ended_with(&settled, UNCONFIRMED), "{settled:?}");
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    s.settle().await.expect("each told once");

    let closed = failure_then_untold_cut().await.close().await;
    assert!(ended_after_a_failure(&closed, UNCONFIRMED), "{closed:?}");
}

#[tokio::test]
async fn two_failures_left_untold_are_told_one_per_settle_the_older_first() {
    let older = FAILED.replace("SQLITE_CONSTRAINT", "SQLITE_OLDER");
    let first = chunked(&[&head("c1"), BEGIN, ROW, &older], true);
    let second = chunked(&[&head("c2"), BEGIN, ROW, FAILED], true);
    let server = routed(hrana(vec![first, second], Vec::new())).await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    dropped_after_a_batch(&mut s, RETURNING).await;
    dropped_after_a_batch(&mut s, RETURNING).await;
    let settled = s.settle().await;
    let right =
        matches!(&settled, Err(ExecuteError::Database { code, .. }) if code == "SQLITE_OLDER");
    assert!(right, "{settled:?}");
    let settled = s.settle().await;
    assert!(constraint(&settled), "{settled:?}");
    s.settle().await.expect("each told once");
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_stop_told_to_its_live_caller_is_not_told_again() {
    for (sql, held, why) in STOPPED_FATES {
        let (before, autocommit) = if held {
            (vec![ending_reply("c1")], vec![false; 8])
        } else {
            (Vec::new(), Vec::new())
        };
        let parts = stalled(&[&head("c9"), BEGIN, ROW]);
        let server = routed(hrana_then(before, autocommit, parts)).await;
        let mut s = timed_session(&server, Duration::from_millis(300)).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let (rows, end) = read(&mut s, sql).await;
        let right = rows == 1 && matches!(end, Err(ExecuteError::Timeout));
        assert!(right, "{sql}, held {held}: {rows} rows, {end:?}");
        let settled = s.settle().await;
        assert!(settled.is_ok(), "{sql}, held {held}: {settled:?}");
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, why), "{sql}, held {held}: {next:?}");
    }
}

/// Why a dropped result never leaves a raw stop to settle: the session's flag takes one for a
/// session that goes on, and forgets the unconfirmed write.
#[test]
fn a_raw_stop_from_settle_would_clear_the_unconfirmed_write() {
    let flagged = || {
        let mut flag = Unconfirmed::new(Engine::Libsql, false);
        let class = sqlite_classification(RETURNING, false);
        assert!(flag.sending(RETURNING, &class, TxnState::Unknown));
        flag
    };
    let cut = ExecuteError::IncompleteResult {
        rows_delivered: 1,
        began: true,
    };
    for raw in [cut, ExecuteError::Timeout, ExecuteError::Cancelled] {
        let mut flag = flagged();
        flag.settled(Err(raw)).expect_err("passed on");
        let later = flag.seen::<()>(Err(ExecuteError::SessionClosed));
        assert!(Says::Closed.matches(&later), "{later:?}");
    }
    let settled = flagged().settled(Err(ExecuteError::SessionClosed));
    assert!(Says::Unconfirmed.matches(&settled), "{settled:?}");
}

#[tokio::test]
async fn a_check_dropped_in_a_grace_that_discarded_rows_is_told_as_truncated() {
    for held in [false, true] {
        let c9 = head("c9");
        let parts = late(&[&c9, BEGIN, ROW], &[ROW, ROW, END], WHOLE);
        let server = routed(hrana_unchecked(held, parts)).await;
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        if held {
            read(&mut s, "BEGIN").await.1.unwrap();
        }
        let handle = s.cancel_handle();
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limited(1, OnTruncate::Drain)).await.unwrap();
        handle.cancel();
        let checked = async {
            while checks_on_c9(&server) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            early = stream.next_batch() => panic!("held {held}: not in its check: {early:?}"),
            () = checked => {}
        }
        let batch = stream.next_batch().await.expect("the row comes first");
        assert_eq!(batch.expect("a batch").len(), 1, "held {held}");
        let end = stream.next_batch().await.map(|b| assert!(b.is_none()));
        if held {
            assert!(ended_with(&end, STATE_UNREAD), "{end:?}");
        } else {
            end.expect("the write stands");
            let outcome = stream.outcome().expect("an outcome once done");
            assert_eq!(
                (outcome.rows, outcome.truncated_by),
                (1, Some(TruncatedBy::Rows))
            );
        }
        drop(stream);
        drop(script);
        assert_told_and_sent_once(&server, &mut s, held, &format!("held {held}")).await;
        if !held {
            goes_on(&mut s).await;
        }
    }
}

#[tokio::test]
async fn an_extended_stream_read_again_after_its_byte_bound_drain_was_dropped_ends_truncated() {
    let c9 = head("c9");
    let parts = late(&[&c9, BEGIN, ROW, ROW, ROW], &[END], WHOLE);
    let (server, mut s) = holding(parts, false).await;
    let limits = Limits {
        max_rows: Some(1),
        max_bytes: Some(2),
        on_truncate: OnTruncate::Park,
        ..Limits::default()
    };
    {
        let mut script = s.script(RETURNING);
        let p = script.next().await.unwrap().unwrap();
        let mut stream = p.execute(limits).await.unwrap();
        let mut rows = 0;
        while let Some(b) = stream.next_batch().await.unwrap() {
            rows += b.len();
        }
        assert_eq!(rows, 1, "parked at its row");
        stream.extend(None).await.unwrap();
        // The held row fits, the one after it meets the byte bound, and the drain waits.
        dropped_waiting(stream.next_batch()).await;
        while let Some(b) = stream.next_batch().await.unwrap() {
            rows += b.len();
        }
        let outcome = stream.outcome().expect("an outcome once done");
        assert_eq!(
            (rows, outcome.rows, outcome.truncated_by),
            (2, 2, Some(TruncatedBy::Bytes))
        );
    }
    assert_told_and_sent_once(&server, &mut s, false, "extended").await;
    goes_on(&mut s).await;
}

// Limits against a body that always has more to read. Every flood ends by itself, so a call that
// outruns its limit still returns.

use crate::value::CellRef;

/// How long a flood goes on, well past every limit under test.
const FLOOD: Duration = Duration::from_secs(5);
/// The latest a 300 ms limit may answer, with room for a loaded machine and still far from the
/// flood's end.
const LIMIT_AND_ROOM: Duration = Duration::from_millis(2500);
/// How many lines one chunk of a flood carries: a frame each, or a thousand in one frame.
const CHUNKINGS: [usize; 2] = [1, 1000];

/// A front for `upstream` that follows the first answer holding `after` with `line` for `FLOOD`,
/// as fast as the client takes it, then with `last`.
async fn flooding_for(
    upstream: &str,
    after: &'static str,
    line: &str,
    per_chunk: usize,
    last: Vec<u8>,
) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = upstream.trim_start_matches("http://").to_owned();
    let lines = format!("{line}\n").repeat(per_chunk);
    let chunk = format!("{:x}\r\n{lines}\r\n", lines.len());
    let flood = Arc::new(chunk.repeat((1000 / per_chunk).max(1)));
    let first = Arc::new(AtomicBool::new(true));
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            let (upstream, flood, last) = (upstream.clone(), Arc::clone(&flood), last.clone());
            let first = Arc::clone(&first);
            tokio::spawn(async move {
                let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let up = tokio::io::copy(&mut client_read, &mut server_write);
                let down = async {
                    let mut buffer = vec![0u8; 64 * 1024];
                    while let Ok(read @ 1..) = server_read.read(&mut buffer).await {
                        let chunk = &buffer[..read];
                        if client_write.write_all(chunk).await.is_err() {
                            return;
                        }
                        if String::from_utf8_lossy(chunk).contains(after)
                            && first.swap(false, Ordering::SeqCst)
                        {
                            let started = Instant::now();
                            while started.elapsed() < FLOOD {
                                if client_write.write_all(flood.as_bytes()).await.is_err() {
                                    return;
                                }
                            }
                            let _ = client_write.write_all(&last).await;
                            return;
                        }
                    }
                };
                tokio::select! {
                    _ = up => {}
                    () = down => {}
                }
            });
        }
    });
    url
}

/// The end of a flood of rows: a clean end and the terminating chunk.
fn flood_end() -> Vec<u8> {
    format!("{:x}\r\n{END}\n\r\n0\r\n\r\n", END.len() + 1).into_bytes()
}

/// A server whose first cursor answers `lines` and then floods as `flooding_for` says.
async fn flooded_after(
    lines: &[&str],
    after: &'static str,
    line: &str,
    per_chunk: usize,
    last: Vec<u8>,
) -> Routed {
    let server = routed(hrana(vec![chunked(lines, false)], Vec::new())).await;
    Routed {
        url: flooding_for(&server.url, after, line, per_chunk, last).await,
        seen: server.seen,
    }
}

/// `f` and how long it took, given well past the end of a flood.
async fn measured<F: Future>(f: F) -> (F::Output, Duration) {
    let started = Instant::now();
    let out = tokio::time::timeout(FLOOD * 4, f)
        .await
        .expect("the flood ends");
    (out, started.elapsed())
}

/// A row of a hundred NULLs: cheap to send and slow to read, so the next is always there.
fn wide_row() -> String {
    let cells = [r#"{"type":"null"}"#; 100].join(",");
    format!(r#"{{"type":"row","row":[{cells}]}}"#)
}

/// A line that is no entry, so a read of the cursor goes on past any number of them.
const INDEX: &str = r#"{"type":"replication_index","replication_index":1}"#;

/// Settles an owed write whose rows, or lines that are none, keep coming, under a 300 ms drain cap.
async fn assert_flooded_drain_keeps_its_cap() {
    let mut late = Vec::new();
    for (shape, row) in [
        ("narrow", ROW.to_owned()),
        ("wide", wide_row()),
        ("index", INDEX.to_owned()),
    ] {
        for per_chunk in CHUNKINGS {
            let lines = [&head("c9"), BEGIN, ROW];
            let front = flooded_after(&lines, ROW, &row, per_chunk, flood_end()).await;
            let mut s = drained_session(&front, Duration::from_millis(300)).await;
            owe_write(&mut s, RETURNING).await;
            let (settled, took) = measured(s.settle()).await;
            if took > LIMIT_AND_ROOM || !matches!(settled, Err(ExecuteError::WriteUnconfirmed)) {
                late.push((shape, per_chunk, took, settled));
            }
        }
    }
    assert!(late.is_empty(), "a 300 ms drain cap: {late:?}");
}

#[tokio::test]
async fn rows_without_end_do_not_outrun_the_drain_cap() {
    assert_flooded_drain_keeps_its_cap().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_without_end_do_not_outrun_the_drain_cap_on_many_threads() {
    assert_flooded_drain_keeps_its_cap().await;
}

/// Reads every batch of a read whose rows keep coming, under a 300 ms statement timeout.
async fn assert_flooded_statement_keeps_its_timeout() {
    let mut late = Vec::new();
    for per_chunk in CHUNKINGS {
        let lines = [&head("c9"), BEGIN, ROW];
        let front = flooded_after(&lines, ROW, ROW, per_chunk, flood_end()).await;
        let mut s = timed_session(&front, Duration::from_millis(300)).await;
        let ((rows, end), took) = measured(read(&mut s, "SELECT x FROM t")).await;
        if took > LIMIT_AND_ROOM || !matches!(end, Err(ExecuteError::Timeout)) {
            late.push((per_chunk, took, rows, end));
        }
    }
    assert!(late.is_empty(), "a 300 ms timeout: {late:?}");
}

#[tokio::test]
async fn rows_without_end_do_not_outrun_the_statement_timeout() {
    assert_flooded_statement_keeps_its_timeout().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn rows_without_end_do_not_outrun_the_statement_timeout_on_many_threads() {
    assert_flooded_statement_keeps_its_timeout().await;
}

/// A statement whose body goes on after its end: read live, for the two seconds the tail may
/// take, and owed, under a 300 ms drain cap.
async fn assert_flooded_tail_keeps_its_bound() {
    let mut late = Vec::new();
    let last = b"0\r\n\r\n".to_vec();
    for per_chunk in CHUNKINGS {
        let lines = [&head("c9"), BEGIN, ROW, END];
        let front = flooded_after(&lines, END, ROW, per_chunk, last.clone()).await;
        let mut s = drained_session(&front, ROOMY_DRAIN).await;
        let ((_, end), took) = measured(read(&mut s, RETURNING)).await;
        if took > Duration::from_secs(4) || end.is_err() {
            late.push(("live", per_chunk, took, end));
        }

        let front = flooded_after(&lines, END, ROW, per_chunk, last.clone()).await;
        let mut s = drained_session(&front, Duration::from_millis(300)).await;
        owe_write(&mut s, RETURNING).await;
        let (end, took) = measured(s.settle()).await;
        if took > LIMIT_AND_ROOM || end.is_err() {
            late.push(("owed", per_chunk, took, end));
        }
    }
    assert!(late.is_empty(), "the tail outran its bound: {late:?}");
}

#[tokio::test]
async fn bytes_after_the_end_do_not_outrun_the_tail_bound() {
    assert_flooded_tail_keeps_its_bound().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn bytes_after_the_end_do_not_outrun_the_tail_bound_on_many_threads() {
    assert_flooded_tail_keeps_its_bound().await;
}

/// Cancels a read with no limit of its own, whose rows, or lines that are none, keep coming.
async fn assert_flooded_read_is_cancelled() {
    for (line, per_chunk) in [(ROW, 1), (ROW, 1000), (INDEX, 1000)] {
        let lines = [&head("c9"), BEGIN, ROW];
        let front = flooded_after(&lines, ROW, line, per_chunk, flood_end()).await;
        let mut s = session(&front).await;
        let handle = s.cancel_handle();
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            handle.cancel();
        };
        let run = async { tokio::join!(read(&mut s, PLAIN), cancel) };
        let (((rows, end), ()), took) = measured(run).await;
        assert!(
            took < LIMIT_AND_ROOM && matches!(end, Err(ExecuteError::Cancelled)),
            "{line}, {per_chunk} a chunk: {took:?}, {rows} rows, {end:?}"
        );
    }
}

#[tokio::test]
async fn a_cancel_stops_rows_without_end() {
    assert_flooded_read_is_cancelled().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_stops_rows_without_end_on_many_threads() {
    assert_flooded_read_is_cancelled().await;
}

/// Reads `sql`, whose row and end arrive together with its columns, from when it has no time left,
/// with a cancel already pending when `cancelled`: the rows, the end, and how it was stopped.
async fn read_with_its_time_gone(
    sql: &str,
    cancelled: bool,
) -> (usize, Result<(), ExecuteError>, Option<Stop>) {
    let whole = chunked(&[&head("c9"), &format!("{BEGIN}\n{ROW}\n{END}")], true);
    let server = routed(hrana(vec![whole], Vec::new())).await;
    let mut driver = bare_driver(&server, ROOMY_DRAIN).await;
    let mut script = driver.start_script(sql);
    LibsqlDriver::prepare_next(&mut script)
        .await
        .unwrap()
        .unwrap();
    let (_, mut stream) = LibsqlDriver::execute(&mut script, Limits::default())
        .await
        .unwrap();
    stream.budget = Some(Duration::ZERO);
    if cancelled {
        driver.shared.cancel.cancel();
    }
    let mut rows = 0;
    let end = loop {
        match LibsqlDriver::next_event(&mut stream).await {
            Ok(StreamItem::Batch(b)) => rows += b.len(),
            Ok(StreamItem::Done(_)) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    (rows, end, stream.grace.map(|grace| grace.stop))
}

#[tokio::test]
async fn a_statement_with_no_time_left_is_stopped_though_its_end_is_there() {
    let (rows, end, _) = read_with_its_time_gone(PLAIN, false).await;
    assert!(
        rows == 0 && matches!(end, Err(ExecuteError::Timeout)),
        "{rows} rows, {end:?}"
    );
    // One that may write still gets its grace, and the answer that is there.
    let (rows, end, stop) = read_with_its_time_gone(RETURNING, false).await;
    assert!(
        rows == 1 && end.is_ok() && matches!(stop, Some(Stop::Timeout)),
        "{rows} rows, {end:?}, {stop:?}"
    );
}

#[tokio::test]
async fn a_pending_cancel_wins_over_a_timeout_already_spent_and_gets_its_own_grace() {
    let (rows, end, stop) = read_with_its_time_gone(RETURNING, true).await;
    assert!(
        rows == 1 && end.is_ok() && matches!(stop, Some(Stop::Cancelled)),
        "{rows} rows, {end:?}, {stop:?}"
    );
    let (rows, end, _) = read_with_its_time_gone(PLAIN, true).await;
    assert!(
        rows == 0 && matches!(end, Err(ExecuteError::Cancelled)),
        "{rows} rows, {end:?}"
    );
}

/// Rows come 126 a chunk: with the read of a chunk itself, a turn of 128 ends just as the next
/// chunk is in and before its first row is taken.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_dropped_between_rows_loses_none() {
    const ROWS: usize = 126 * 40;
    let row = |i: usize| format!(r#"{{"type":"row","row":[{{"type":"integer","value":"{i}"}}]}}"#);
    let mut lines = vec![head("c9"), BEGIN.to_owned()];
    let rows: Vec<String> = (0..ROWS).map(row).collect();
    lines.extend(rows.chunks(126).map(|chunk| chunk.join("\n")));
    lines.push(END.to_owned());
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let whole = chunked(&lines, true);
    let server = routed(hrana(vec![whole], Vec::new())).await;
    let mut s = session(&server).await;
    let mut script = s.script(PLAIN);
    let p = script.next().await.unwrap().unwrap();
    let mut stream = p.execute(Limits::default()).await.unwrap();
    let (mut got, mut dropped) = (Vec::new(), 0);
    loop {
        // A fresh turn, then one look: a call that waits is dropped there.
        tokio::task::yield_now().await;
        let looked = tokio::select! {
            biased;
            next = stream.next_batch() => Some(next.unwrap()),
            () = std::future::ready(()) => None,
        };
        match looked {
            None => dropped += 1,
            Some(None) => break,
            Some(Some(b)) => got.extend((0..b.len()).map(|r| {
                let CellRef::Text(i) = b.cell(r, 0) else {
                    panic!("row {r} is no number");
                };
                i.parse::<usize>().unwrap()
            })),
        }
    }
    assert!(dropped > 1, "calls were dropped between rows: {dropped}");
    assert_eq!(got, (0..ROWS).collect::<Vec<_>>());
}

// A describe or an explain the server never answers.

/// Marks the statement whose describe, or whose plan, is never answered.
const MUTE: &str = "SELECT 'mute'";
/// Well past a 300 ms limit, and well short of the 30 s a request may take.
const UNANSWERED_CALL: Duration = Duration::from_secs(3);

/// Where a statement is prepared or explained.
#[derive(Debug, Clone, Copy)]
enum Place {
    Autocommit,
    Transaction,
    ReadOnly,
}

/// A session, with a 300 ms statement timeout when `timed`, whose server never answers `MUTE`.
async fn mute_session(place: Place, timed: bool) -> (Routed, Session) {
    let held = matches!(place, Place::Transaction);
    let (before, autocommit) = if held {
        (vec![ending_reply("c1")], vec![false; 8])
    } else {
        (Vec::new(), Vec::new())
    };
    let inner = hrana(before, autocommit);
    let server = routed(move |path: &str, body: &Value| {
        let mut parts = inner(path, body);
        let first = &body["requests"][0];
        if first.to_string().contains(MUTE) {
            parts.insert(0, (Duration::from_secs(60), Vec::new()));
        }
        parts
    })
    .await;
    let ws = workspace(&server.url);
    let o = SessionOptions {
        statement_timeout: timed.then_some(Duration::from_millis(300)),
        force_read_only: matches!(place, Place::ReadOnly),
        ..SessionOptions::default()
    };
    let mut s = connect(&ws, ws.declared("t").unwrap(), Some(Secret::new("tok")), o)
        .await
        .unwrap();
    if held {
        read(&mut s, "BEGIN").await.1.unwrap();
    }
    (server, s)
}

/// Resolves once the server has seen the request it never answers.
async fn mute_seen(server: &Routed) {
    loop {
        let seen = server
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|(_, b)| b.to_string().contains(MUTE));
        if seen {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Prepares or explains `MUTE`, with a cancel once its request is out unless `timed`; `None` is
/// no answer within `UNANSWERED_CALL`.
async fn unanswered(
    server: &Routed,
    s: &mut Session,
    explain: bool,
    timed: bool,
) -> Option<Result<(), ExecuteError>> {
    let handle = s.cancel_handle();
    let call = async {
        if explain {
            explained(s, MUTE).await
        } else {
            s.script(MUTE).next().await.unwrap().map(|_| ())
        }
    };
    let cancel = async {
        if !timed {
            mute_seen(server).await;
            handle.cancel();
        }
    };
    let both = async { tokio::join!(call, cancel).0 };
    tokio::time::timeout(UNANSWERED_CALL, both).await.ok()
}

/// The stop answers in time and the statement is never sent. Outside a transaction the session
/// goes on; inside one, whose baton the request spent, it has ended and the next call says so.
async fn assert_unanswered_call_stops(place: Place, explain: bool, timed: bool) {
    let (server, mut s) = mute_session(place, timed).await;
    let before = sent(&server, "cursor").len();
    let end = unanswered(&server, &mut s, explain, timed).await;
    let stopped = match &end {
        Some(Err(ExecuteError::Timeout)) => timed,
        Some(Err(ExecuteError::Cancelled)) => !timed,
        Some(_) | None => false,
    };
    assert!(
        stopped,
        "{place:?}, explain {explain}, timed {timed}: {end:?}"
    );
    assert_eq!(
        sent(&server, "cursor").len(),
        before,
        "{place:?}: a stopped statement is not sent"
    );
    let settled = s.settle().await;
    assert!(settled.is_ok(), "{place:?}: {settled:?}");
    if matches!(place, Place::Transaction) {
        let (_, next) = read(&mut s, "SELECT 1").await;
        assert!(ended_with(&next, INTERRUPTED), "{next:?}");
    } else {
        goes_on(&mut s).await;
    }
}

#[tokio::test]
async fn a_describe_never_answered_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::Autocommit, false, true).await;
}

#[tokio::test]
async fn a_describe_never_answered_in_a_transaction_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::Transaction, false, true).await;
}

#[tokio::test]
async fn a_describe_never_answered_in_a_read_only_session_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::ReadOnly, false, true).await;
}

#[tokio::test]
async fn a_cancel_stops_a_describe_never_answered() {
    assert_unanswered_call_stops(Place::Autocommit, false, false).await;
}

#[tokio::test]
async fn a_cancel_stops_a_describe_never_answered_in_a_transaction() {
    assert_unanswered_call_stops(Place::Transaction, false, false).await;
}

#[tokio::test]
async fn a_cancel_stops_a_describe_never_answered_in_a_read_only_session() {
    assert_unanswered_call_stops(Place::ReadOnly, false, false).await;
}

#[tokio::test]
async fn an_explain_never_answered_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::Autocommit, true, true).await;
}

#[tokio::test]
async fn an_explain_never_answered_in_a_transaction_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::Transaction, true, true).await;
}

#[tokio::test]
async fn an_explain_never_answered_in_a_read_only_session_keeps_the_statement_timeout() {
    assert_unanswered_call_stops(Place::ReadOnly, true, true).await;
}

#[tokio::test]
async fn a_cancel_stops_an_explain_never_answered() {
    for place in [Place::Autocommit, Place::Transaction, Place::ReadOnly] {
        assert_unanswered_call_stops(place, true, false).await;
    }
}

/// `hrana` whose describes answer after `describe` and whose cursors answer after `cursor`.
fn slowed(
    describe: Duration,
    cursor: Duration,
    cursors: Vec<Vec<u8>>,
    autocommit: Vec<bool>,
) -> impl Fn(&str, &Value) -> Parts + Send + Sync + 'static {
    let inner = hrana(cursors, autocommit);
    move |path, body| {
        let mut parts = inner(path, body);
        if path.ends_with("/v3/cursor") {
            parts.insert(0, (cursor, Vec::new()));
        } else if body["requests"][0]["type"] == "describe" {
            parts.insert(0, (describe, Vec::new()));
        }
        parts
    }
}

#[tokio::test]
async fn a_slow_describe_leaves_execute_only_the_rest_of_the_timeout() {
    let slow = Duration::from_millis(1200);
    let server = routed(slowed(slow, slow, Vec::new(), Vec::new())).await;
    let mut s = timed_session(&server, Duration::from_secs(2)).await;
    let started = Instant::now();
    // Each wait is well under two seconds, so only one budget for both can fire.
    let (rows, end) = read(&mut s, PLAIN).await;
    let took = started.elapsed();
    assert!(
        rows == 0 && matches!(end, Err(ExecuteError::Timeout)),
        "{rows} rows, {end:?}"
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[tokio::test]
async fn time_the_caller_takes_before_execute_does_not_count() {
    let wait = Duration::from_millis(300);
    let server = routed(slowed(wait, wait, Vec::new(), Vec::new())).await;
    let mut s = timed_session(&server, Duration::from_secs(1)).await;
    let mut script = s.script(PLAIN);
    let p = script.next().await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let mut stream = p.execute(Limits::default()).await.unwrap();
    let batch = stream.next_batch().await.unwrap();
    assert_eq!(batch.map(|b| b.len()), Some(1));
}

#[tokio::test]
async fn a_describe_that_used_the_whole_timeout_leaves_nothing_to_send() {
    for held in [false, true] {
        for sql in [PLAIN, FAILED_WRITE] {
            let server = routed(hrana(vec![ending_reply("c1")], vec![!held; 4])).await;
            let mut driver = bare_driver(&server, ROOMY_DRAIN).await;
            let first = if held { "BEGIN" } else { "SELECT 0" };
            let mut script = driver.start_script(&format!("{first}; {sql}; SELECT 1"));
            LibsqlDriver::prepare_next(&mut script)
                .await
                .unwrap()
                .unwrap();
            let (_, mut stream) = LibsqlDriver::execute(&mut script, Limits::default())
                .await
                .unwrap();
            while let StreamItem::Batch(_) = LibsqlDriver::next_event(&mut stream).await.unwrap() {}
            drop(stream);

            LibsqlDriver::prepare_next(&mut script)
                .await
                .unwrap()
                .unwrap();
            script.current.as_mut().unwrap().budget = Some(Duration::ZERO);
            let end = LibsqlDriver::execute(&mut script, Limits::default())
                .await
                .map(|_| ());
            assert!(
                matches!(end, Err(ExecuteError::Timeout)),
                "{sql}, held {held}: {end:?}"
            );
            assert_eq!(sent(&server, "cursor").len(), 1, "only {first} was sent");

            let next = LibsqlDriver::prepare_next(&mut script).await.unwrap();
            assert!(
                next.is_ok(),
                "{sql}, held {held}: the session goes on: {:?}",
                next.err()
            );
            // The baton the describe before it came back with.
            let baton = &sent(&server, "describe")[2]["baton"];
            assert_eq!(baton.is_string(), held, "{sql}, held {held}: {baton}");
        }
    }
}

// What the text of a stop says it did to the session. A stop while a statement is prepared inside
// a transaction ends it: `a_cancel_stops_a_describe_never_answered_in_a_transaction`.

#[tokio::test]
async fn a_cancel_before_a_statement_is_sent_keeps_the_open_transaction() {
    for sql in [PLAIN, FAILED_WRITE] {
        let server = routed(hrana(vec![ending_reply("c1")], vec![false; 4])).await;
        let mut s = session(&server).await;
        read(&mut s, "BEGIN").await.1.unwrap();
        let cancel = s.cancel_handle();
        {
            let mut script = s.script(sql);
            let p = script.next().await.unwrap().unwrap();
            cancel.cancel();
            let end = p.execute(Limits::default()).await.map(|_| ());
            assert!(
                matches!(end, Err(ExecuteError::Cancelled)),
                "{sql}: {end:?}"
            );
        }
        assert_eq!(sent(&server, "cursor").len(), 1, "{sql} was not sent");
        goes_on(&mut s).await;
        assert_eq!(
            sent(&server, "describe")[2]["baton"],
            "p1",
            "{sql}: the transaction's baton was kept"
        );
    }
}

#[tokio::test]
async fn a_cancel_while_a_write_is_prepared_outside_a_transaction_keeps_the_session() {
    let (server, mut s) = mute_session(Place::Autocommit, false).await;
    let cancel = s.cancel_handle();
    {
        let mut script = s.script("INSERT INTO t SELECT 'mute'");
        let stop = async {
            mute_seen(&server).await;
            cancel.cancel();
        };
        let (next, ()) = tokio::join!(script.next(), stop);
        let end = next.unwrap().map(|_| ());
        assert!(matches!(end, Err(ExecuteError::Cancelled)), "{end:?}");
    }
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_cancel_before_the_statement_is_prepared_does_not_stop_it() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session(&server).await;
    s.cancel_handle().cancel();
    goes_on(&mut s).await;
}

#[tokio::test]
async fn a_describe_that_fails_within_the_timeout_leaves_the_class_unknown() {
    // Its connection closes with no answer, or the server refuses to describe it.
    for sql in ["SELECT 'lost'", "SELECT /*unknown*/ 1"] {
        let inner = hrana(Vec::new(), Vec::new());
        let server = routed(move |path: &str, body: &Value| {
            let first = &body["requests"][0];
            if first["type"] == "describe" && first["sql"] == "SELECT 'lost'" {
                return Vec::new();
            }
            inner(path, body)
        })
        .await;
        let mut s = timed_session(&server, Duration::from_secs(5)).await;
        let mut script = s.script(sql);
        let p = script.next().await.unwrap().unwrap();
        assert_eq!(p.classification().writes, Writes::Unknown, "{sql}");
        let mut stream = p.execute(Limits::default()).await.unwrap();
        let batch = stream.next_batch().await.unwrap();
        assert_eq!(batch.map(|b| b.len()), Some(1), "{sql}");
    }
}

// A read-only session: what preparing says of a statement, and what running it refuses.

use super::{gate, lead, past_explain};
use crate::Unguarded;

/// No fake server here takes this long, so a wait past it is a hang.
const HANG: Duration = Duration::from_secs(10);

async fn soon<F: Future>(call: F) -> F::Output {
    tokio::time::timeout(HANG, call)
        .await
        .expect("an answer in time")
}

async fn session_that(server: &Routed, read_only: bool) -> Session {
    let ws = workspace(&server.url);
    let o = SessionOptions {
        force_read_only: read_only,
        ..SessionOptions::default()
    };
    let secret = Some(Secret::new("tok"));
    soon(connect(&ws, ws.declared("t").unwrap(), secret, o))
        .await
        .unwrap()
}

/// Prepares `sql`, which must prepare, and runs it: its class, and the refusal's message.
async fn refused_when_run(s: &mut Session, sql: &str) -> (Writes, String) {
    let mut script = s.script(sql);
    let p = match soon(script.next()).await.unwrap() {
        Ok(p) => p,
        Err(e) => panic!("{sql} did not prepare: {e:?}"),
    };
    let writes = p.classification().writes;
    match soon(p.execute(Limits::default())).await.map(|_| ()) {
        Err(ExecuteError::ReadOnlyViolation { message, .. }) => (writes, message),
        other => panic!("{sql} was not refused: {other:?}"),
    }
}

const A_WRITE: &str = "the server describes this statement as a write";
const NO_CLASS: &str = "the server did not say whether this statement writes";

#[tokio::test]
async fn a_read_only_session_classifies_a_statement_and_refuses_it_when_it_runs() {
    let cases = [
        ("INSERT INTO t VALUES (1)", Writes::Yes, A_WRITE),
        ("BEGIN IMMEDIATE", Writes::Yes, A_WRITE),
        ("SELECT /*unclassed*/ 1", Writes::Unknown, NO_CLASS),
        ("EXPLAIN PRAGMA user_version", Writes::Unknown, NO_CLASS),
        (
            "PRAGMA user_version = 5",
            Writes::Unknown,
            "PRAGMA may write, so a read-only session refuses it; \
             read it with SELECT * FROM pragma_user_version()",
        ),
        (
            "PRAGMA table_info(t)",
            Writes::No,
            "PRAGMA may write, so a read-only session refuses it; \
             read it with SELECT * FROM pragma_table_info()",
        ),
        (
            "ATTACH 'x' AS y",
            Writes::No,
            "ATTACH changes the attached databases, which a read-only session refuses",
        ),
        (
            "DETACH y",
            Writes::No,
            "DETACH changes the attached databases, which a read-only session refuses",
        ),
    ];
    for (sql, writes, why) in cases {
        let server = routed(hrana(Vec::new(), Vec::new())).await;
        let mut s = session_that(&server, true).await;
        let refused = refused_when_run(&mut s, sql).await;
        assert_eq!(refused, (writes, why.to_owned()), "{sql}");
        assert!(sent(&server, "cursor").is_empty(), "{sql} was sent");
        let (rows, next) = soon(read(&mut s, "SELECT 1")).await;
        assert_eq!((rows, next.is_ok()), (1, true), "after {sql}: {next:?}");
    }
}

#[tokio::test]
async fn a_close_after_a_refused_write_is_not_an_unconfirmed_one() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session_that(&server, true).await;
    refused_when_run(&mut s, FAILED_WRITE).await;
    let closed = soon(s.close()).await;
    assert!(closed.is_ok(), "{closed:?}");
}

#[tokio::test]
async fn a_pragma_is_never_described_in_any_session() {
    let cases = [
        ("PRAGMA user_version", Writes::No),
        ("pragma main.table_info(t)", Writes::No),
        ("; PRAGMA user_version", Writes::No),
        ("/* c */ PRAGMA user_version", Writes::No),
        ("-- c\nPRAGMA user_version", Writes::No),
        ("\u{feff}PRAGMA user_version", Writes::No),
        ("PRAGMA foreign_keys = ON", Writes::Unknown),
        ("/* c */ \x0bPRAGMA user_version", Writes::No),
        ("\u{feff}\x0bPRAGMA user_version", Writes::No),
        ("\u{feff} PRAGMA foreign_keys = ON", Writes::Unknown),
        ("EXPLAIN PRAGMA hard_heap_limit = 1000", Writes::Unknown),
        ("explain query plan pragma user_version", Writes::Unknown),
        (
            "EXPLAIN/* c */QUERY PLAN -- d\n PRAGMA user_version",
            Writes::Unknown,
        ),
    ];
    for read_only in [true, false] {
        for (sql, writes) in cases {
            let server = routed(hrana(Vec::new(), Vec::new())).await;
            let mut s = session_that(&server, read_only).await;
            {
                let mut script = s.script(sql);
                let p = soon(script.next()).await.unwrap().unwrap();
                assert_eq!((p.sql(), p.classification().writes), (sql, writes));
            }
            assert!(
                sent(&server, "describe").is_empty(),
                "read-only {read_only}: {sql:?} was described"
            );
            let (_, end) = soon(read(&mut s, sql)).await;
            assert_eq!(end.is_ok(), !read_only, "{sql:?}: {end:?}");
            assert!(sent(&server, "describe").is_empty(), "{sql:?}");
            let ran = sent(&server, "cursor").len();
            assert_eq!(ran, usize::from(!read_only), "{sql:?}");
        }
    }
}

/// SQLite skips what stands before the keyword, so the statement would change the setting.
#[tokio::test]
async fn a_read_only_session_refuses_a_setting_behind_what_sqlite_skips() {
    for sql in [
        "; \x0bPRAGMA foreign_keys = 1",
        "\u{feff}PRAGMA foreign_keys = 1",
    ] {
        let server = routed(hrana(Vec::new(), Vec::new())).await;
        let mut s = session_that(&server, true).await;
        let (_, end) = soon(read(&mut s, sql)).await;
        assert!(
            matches!(&end, Err(ExecuteError::ReadOnlyViolation { message, .. })
                if message.starts_with("PRAGMA may write")),
            "{sql:?}: {end:?}"
        );
        for kind in ["describe", "cursor"] {
            assert!(sent(&server, kind).is_empty(), "{sql:?}: a {kind} went out");
        }
    }
}

#[tokio::test]
async fn attach_and_detach_are_described_only_in_a_writable_session() {
    for read_only in [true, false] {
        for sql in [
            "ATTACH 'x' AS y",
            "\u{feff}DETACH y",
            "/* c */ \x0bATTACH 'x' AS y",
        ] {
            let server = routed(hrana(Vec::new(), Vec::new())).await;
            let mut s = session_that(&server, read_only).await;
            let mut script = s.script(sql);
            let p = soon(script.next()).await.unwrap().unwrap();
            assert_eq!(p.classification().writes, Writes::No, "{sql:?}");
            let described = sent(&server, "describe").len();
            assert_eq!(described, usize::from(!read_only), "{sql:?}");
        }
    }
}

#[tokio::test]
async fn a_statement_that_is_not_run_leaves_the_open_transaction_as_it_was() {
    // A describe spends the baton p0 and comes back with p1; with none sent, p0 stays.
    let cases = [
        (FAILED_WRITE, true, "p1"),
        ("SELECT /*unclassed*/ 1", true, "p1"),
        ("PRAGMA user_version = 5", true, "p0"),
        ("ATTACH 'x' AS y", true, "p0"),
        ("SELECT ?", true, "p1"),
        ("INSERT INTO t VALUES (?)", false, "p1"),
    ];
    for (sql, read_only, baton) in cases {
        let begin = vec![ending_reply("c1")];
        let server = routed(hrana(begin, vec![false; 4])).await;
        let mut s = session_that(&server, read_only).await;
        soon(read(&mut s, "BEGIN")).await.1.unwrap();
        let (_, end) = soon(read(&mut s, sql)).await;
        assert!(
            matches!(
                end,
                Err(ExecuteError::ReadOnlyViolation { .. } | ExecuteError::UnboundParameters { .. })
            ),
            "{sql}: {end:?}"
        );
        assert_eq!(sent(&server, "cursor").len(), 1, "{sql} was sent");
        let (rows, next) = soon(read(&mut s, "SELECT 1")).await;
        assert_eq!((rows, next.is_ok()), (1, true), "after {sql}: {next:?}");
        let describes = sent(&server, "describe");
        assert_eq!(describes.last().unwrap()["baton"], baton, "after {sql}");
        assert!(sent(&server, "cursor")[1]["baton"].is_string(), "{sql}");
    }
}

#[tokio::test]
async fn an_undescribed_pragma_runs_on_the_baton_of_the_open_transaction() {
    let server = routed(hrana(vec![ending_reply("c1")], vec![false; 4])).await;
    let mut s = session_that(&server, false).await;
    soon(read(&mut s, "BEGIN")).await.1.unwrap();
    let (_, end) = soon(read(&mut s, "PRAGMA user_version = 5")).await;
    assert!(end.is_ok(), "{end:?}");
    assert_eq!(sent(&server, "cursor")[1]["baton"], "p0");
}

#[tokio::test]
async fn a_placeholder_without_a_value_is_refused_by_its_name_while_prepared() {
    for read_only in [true, false] {
        for (sql, want) in [
            ("SELECT :a, @b, $c", vec![":a", "@b", "$c"]),
            ("INSERT INTO t VALUES (?, :x, ?)", vec!["?1", ":x", "?3"]),
            ("SELECT ?1", vec!["?1"]),
        ] {
            let server = routed(hrana(Vec::new(), Vec::new())).await;
            let mut s = session_that(&server, read_only).await;
            let mut script = s.script(sql);
            let end = soon(script.next()).await.unwrap().map(|_| ());
            assert!(
                matches!(&end, Err(ExecuteError::UnboundParameters { names }) if *names == want),
                "read-only {read_only}, {sql}: {end:?}"
            );
        }
    }
}

#[tokio::test]
async fn an_explain_with_a_placeholder_still_prepares() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session_that(&server, true).await;
    let (rows, end) = soon(read(&mut s, "EXPLAIN QUERY PLAN SELECT ?")).await;
    assert_eq!((rows, end.is_ok()), (1, true), "{end:?}");
}

#[tokio::test]
async fn a_skipped_write_sends_only_its_describe_and_holds_no_stream() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session_that(&server, true).await;
    let before = server.seen.lock().unwrap().len();
    {
        let mut script = s.script(FAILED_WRITE);
        let p = soon(script.next()).await.unwrap().unwrap();
        assert_eq!(p.classification().writes, Writes::Yes);
        p.skip();
        assert!(soon(script.next()).await.is_none());
    }
    soon(s.close()).await.unwrap();
    let seen = server.seen.lock().unwrap();
    assert_eq!(seen.len(), before + 1, "{seen:?}");
    let requests = seen[before].1["requests"].as_array().unwrap();
    let kinds: Vec<_> = requests.iter().map(|r| r["type"].as_str()).collect();
    assert_eq!(kinds, [Some("describe"), Some("close")]);
    assert!(seen[before].1["baton"].is_null());
}

#[tokio::test]
async fn a_byte_order_mark_hides_neither_a_missing_where_nor_transaction_control() {
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session_that(&server, true).await;
    for (sql, unguarded, control) in [
        (
            "\u{feff}DELETE FROM t",
            vec![Unguarded::DeleteWithoutWhere],
            false,
        ),
        ("\u{feff}COMMIT", vec![], true),
    ] {
        let mut script = s.script(sql);
        let p = soon(script.next()).await.unwrap().unwrap();
        let class = p.classification();
        assert_eq!(class.unguarded, unguarded, "{sql:?}");
        assert_eq!(class.transaction_control, control, "{sql:?}");
        assert_eq!(p.sql(), sql, "the text itself keeps its mark");
    }
}

#[tokio::test]
async fn whitespace_only_sqlite_takes_does_not_hide_an_unguarded_write() {
    use Unguarded::{DeleteWithoutWhere as D, Drop, UpdateWithoutWhere as U};
    let server = routed(hrana(Vec::new(), Vec::new())).await;
    let mut s = session_that(&server, true).await;
    let cases: &[(&str, &[Unguarded])] = &[
        ("DELETE \x0bFROM t", &[D]),
        ("DELETE \u{feff}FROM t", &[D]),
        ("DELETE FROM t /* open", &[D]),
        ("\u{feff}UPDATE t \u{feff}SET a = 9", &[U]),
        ("DROP \x0bTABLE t", &[Drop]),
        ("DELETE \x0bFROM t WHERE a = 1", &[]),
        ("DELETE FROM t WHERE a = '\x0b\u{feff}/*'", &[]),
    ];
    for (sql, unguarded) in cases {
        let mut script = s.script(sql);
        let p = soon(script.next()).await.unwrap().unwrap();
        assert_eq!(p.classification().unguarded, *unguarded, "{sql:?}");
        assert_eq!(p.sql(), *sql, "the text itself is untouched");
    }
}

#[test]
fn the_lead_of_a_statement_is_past_filler_and_byte_order_marks_in_any_order() {
    for (sql, want) in [
        ("SELECT 1", "SELECT 1"),
        (" ;/* c */-- d\n;SELECT 1", "SELECT 1"),
        ("\u{feff}SELECT 1", "SELECT 1"),
        (
            "\u{feff}\u{feff} ; \u{feff}/* c */\u{feff}SELECT 1",
            "SELECT 1",
        ),
        ("-- c\n\u{feff}-- d\nSELECT 1", "SELECT 1"),
        ("/* c */ \x0bATTACH 'x' AS y", "ATTACH 'x' AS y"),
        ("\u{feff}\x0b\u{feff} \x0b/* c */\x0bSELECT 1", "SELECT 1"),
        ("SELECT '\u{feff}'", "SELECT '\u{feff}'"),
        ("EXPLAIN SELECT 1", "EXPLAIN SELECT 1"),
        ("/* open", ""),
        ("\u{feff}", ""),
        ("", ""),
    ] {
        assert_eq!(lead(sql), want, "{sql:?}");
    }
}

#[test]
fn past_explain_reads_the_statement_an_explain_wraps() {
    for (sql, want) in [
        ("PRAGMA x", "PRAGMA x"),
        ("EXPLAIN PRAGMA x", "PRAGMA x"),
        ("explain query plan pragma x", "pragma x"),
        (
            "\u{feff}EXPLAIN/* c */QUERY\u{feff}PLAN-- d\nPRAGMA x",
            "PRAGMA x",
        ),
        ("EXPLAIN SELECT 'PRAGMA'", "SELECT 'PRAGMA'"),
        ("EXPLAIN \x0bPRAGMA x", "PRAGMA x"),
        ("EXPLAIN \x0bQUERY \x0bPLAN \x0bPRAGMA x", "PRAGMA x"),
        ("explained PRAGMA x", "explained PRAGMA x"),
        ("EXPLAIN", ""),
    ] {
        assert_eq!(past_explain(sql), want, "{sql:?}");
    }
}

#[test]
fn the_gate_refuses_by_the_keyword_whatever_the_class_and_by_the_class_otherwise() {
    let all = [Writes::No, Writes::Yes, Writes::Unknown];
    for sql in [
        "PRAGMA user_version",
        "; pragma user_version",
        "\u{feff}PRAGMA user_version",
        "/* c */\u{feff}ATTACH 'x' AS y",
        "/* c */ \x0bATTACH 'x' AS y",
        "\u{feff}\x0bPRAGMA user_version",
        "DETACH y",
    ] {
        for writes in all {
            let refusal = gate(true, sql, writes);
            assert!(
                matches!(&refusal, Some(ExecuteError::ReadOnlyViolation { .. })),
                "{sql:?} {writes:?}"
            );
            assert!(proves_unsaved(&refusal.map_or(Ok(()), Err)), "{sql:?}");
        }
    }
    let why = |writes| match gate(true, "SELECT 'PRAGMA'", writes) {
        Some(ExecuteError::ReadOnlyViolation {
            message,
            saved_nothing,
            ..
        }) => {
            assert!(saved_nothing, "it was never sent");
            Some(message)
        }
        Some(other) => panic!("{other:?}"),
        None => None,
    };
    assert_eq!(why(Writes::No), None);
    assert_eq!(why(Writes::Yes).as_deref(), Some(A_WRITE));
    assert_eq!(why(Writes::Unknown).as_deref(), Some(NO_CLASS));
    for sql in [
        "PRAGMA user_version = 5",
        "ATTACH 'x' AS y",
        "DELETE FROM t",
    ] {
        for writes in all {
            assert!(
                gate(false, sql, writes).is_none(),
                "a writable session runs {sql}"
            );
        }
    }
}

#[tokio::test]
async fn a_mistyped_pragma_is_refused_unsent_and_the_next_statement_runs_as_if_it_was_not_there() {
    for (held, read_only) in [(true, false), (true, true), (false, false), (false, true)] {
        for sql in [
            "PRAGMA table_info(",
            "/* c */ \x0bPRAGMA user_version = ",
            "EXPLAIN PRAGMA",
            "\u{feff}PRAGMA table_info('t",
            // sqld's own parser takes neither mark between two words, though SQLite does.
            "EXPLAIN \x0bPRAGMA hard_heap_limit = 1000",
            "EXPLAIN \x0bQUERY \x0bPLAN \x0bPRAGMA user_version",
            "\u{feff}EXPLAIN \u{feff}PRAGMA user_version",
        ] {
            let (before, open) = if held {
                (vec![ending_reply("c1")], vec![false; 4])
            } else {
                (Vec::new(), Vec::new())
            };
            let server = routed(hrana(before, open)).await;
            let mut s = session_that(&server, read_only).await;
            if held {
                soon(read(&mut s, "BEGIN")).await.1.unwrap();
            }
            let requests = server.seen.lock().unwrap().len();
            {
                let mut script = s.script(sql);
                let end = soon(script.next()).await.unwrap().map(|_| ());
                assert!(
                    matches!(&end, Err(ExecuteError::Database { code, message, .. })
                        if code == "SQL_INPUT_ERROR" && !message.contains("Pos")),
                    "held {held}, read-only {read_only}, {sql:?}: {end:?}"
                );
            }
            let sent_now = server.seen.lock().unwrap().len();
            assert_eq!(sent_now, requests, "{sql:?}: a request was sent");
            let (rows, next) = soon(read(&mut s, "SELECT 1")).await;
            assert_eq!((rows, next.is_ok()), (1, true), "after {sql:?}: {next:?}");
            let describes = sent(&server, "describe");
            let baton = &describes.last().unwrap()["baton"];
            let want = if held { json!("p0") } else { Value::Null };
            assert_eq!(*baton, want, "after {sql:?}");
        }
    }
}

// A repeated cancel, for a caller that cannot tell whether its first one reached the statement,
// never counts as a second stop of one that is stopping already.

/// A server whose cursor reply waits on the returned gate, then ends 100 ms after its columns.
async fn ending_soon_after_its_head() -> (watch::Sender<bool>, Routed) {
    let (open, gate) = watch::channel(false);
    let body = chunked(&[AFFECTING], true);
    let at = body.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let parts = vec![
        (
            Duration::ZERO,
            chunked(&[head("c1").as_str(), BEGIN_NONE], false),
        ),
        (Duration::from_millis(100), body[at..].to_vec()),
    ];
    let server = gated(gate, hrana_then(Vec::new(), Vec::new(), parts)).await;
    (open, server)
}

/// Cancels `FAILED_WRITE` in flight, calls `again` once its columns are there, and gives its end.
async fn cancelled_again_after_its_head(
    again: impl FnOnce(&crate::CancelHandle),
) -> Result<Outcome, ExecuteError> {
    let (open, server) = ending_soon_after_its_head().await;
    let mut s = drained_session(&server, ROOMY_DRAIN).await;
    let handle = s.cancel_handle();
    let mut script = s.script(FAILED_WRITE);
    let p = promptly(script.next()).await.unwrap().unwrap();
    let stop = async {
        cursors_seen(&server, 1).await;
        handle.cancel();
        open_after(&open, SOON).await;
    };
    let (stream, ()) = promptly(async { tokio::join!(p.execute(Limits::default()), stop) }).await;
    let mut stream = stream.expect("the columns arrive in the grace");
    again(&handle);
    while promptly(stream.next_batch()).await?.is_some() {}
    Ok(stream.outcome().cloned().expect("an outcome once done"))
}

#[tokio::test]
async fn a_repeated_cancel_leaves_a_stopping_write_its_own_answer() {
    let answer = cancelled_again_after_its_head(|h| h.cancel_unless_stopping()).await;
    let affected = answer.as_ref().ok().and_then(|o| o.rows_affected);
    assert_eq!(affected, Some(1), "{answer:?}");
}

#[tokio::test]
async fn a_second_plain_cancel_still_ends_the_grace_of_a_stopping_write() {
    let answer = cancelled_again_after_its_head(|h| h.cancel()).await;
    assert!(matches!(answer, Err(ExecuteError::Cancelled)), "{answer:?}");
}

#[tokio::test]
async fn a_cancel_the_next_statement_spent_is_repeated() {
    for reached_the_one_before in [false, true] {
        let (open, server) = ending_soon_after_its_head().await;
        let mut s = drained_session(&server, ROOMY_DRAIN).await;
        let handle = s.cancel_handle();
        let mut sent_before = 0;
        if reached_the_one_before {
            let stop = async { handle.cancel() };
            let opened = open_after(&open, SOON);
            let (answer, _) = promptly(stopped_in_flight(
                &mut s,
                &server,
                FAILED_WRITE,
                stop,
                opened,
            ))
            .await;
            answer.expect("the server's answer stands");
            sent_before = 1;
        } else {
            handle.cancel();
        }
        let mut script = s.script(FAILED_WRITE);
        let p = promptly(script.next()).await.unwrap().unwrap();
        handle.cancel_unless_stopping();
        let end = promptly(p.execute(Limits::default())).await.map(|_| ());
        assert!(
            matches!(end, Err(ExecuteError::Cancelled)),
            "after one it reached: {reached_the_one_before}: {end:?}"
        );
        assert_eq!(
            sent(&server, "cursor").len(),
            sent_before,
            "nothing is sent"
        );
    }
}

/// Two repeats before the statement hears the first are one stop.
#[tokio::test]
async fn a_repeated_cancel_adds_nothing_to_one_not_yet_heard() {
    let cancel = LibsqlCancel::new();
    cancel.cancel_unless_stopping();
    cancel.cancel_unless_stopping();
    let stopped = promptly(cancel.guard(std::future::ready(()))).await;
    assert!(stopped.is_err(), "the first stops it");
    cancel.cancel_unless_stopping();
    let goes_on = promptly(cancel.guard(std::future::ready(()))).await;
    assert!(goes_on.is_ok(), "a repeat is no second stop");
    cancel.cancel();
    let stopped = promptly(cancel.guard(std::future::ready(()))).await;
    assert!(stopped.is_err(), "a plain cancel is");
}
