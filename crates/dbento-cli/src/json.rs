//! The streamed JSON document: one line per statement opening, one per row, one per close.
//! A failure the session reports only on close, after every statement was streamed, ends the
//! document as a top-level `"error"` beside `"statements"`.

use std::io::{self, Write};
use std::time::Duration;

use dbento_core::{ColumnInfo, Engine, ExecuteError, Outcome, ResultBatch};

use crate::cell::cell_text;
use crate::confirm::Refusal;
use crate::exec::{Sink, WriteFate};

/// Writes `{"dbento":1,...}` to `out` as events arrive, flushing after every batch and statement.
pub(crate) struct JsonSink<W: Write> {
    out: W,
    engine: Engine,
    read_only: bool,
    wrote_statement: bool,
    /// Rows written for the statement in progress; `None` before `started` or after its close.
    open_rows: Option<u64>,
}

impl<W: Write> JsonSink<W> {
    /// `read_only` is whether the session is, so no error advises to make it so.
    pub(crate) fn new(out: W, engine: Engine, read_only: bool) -> Self {
        Self {
            out,
            engine,
            read_only,
            wrote_statement: false,
            open_rows: None,
        }
    }

    /// Separates this statement from the previous one.
    fn next_statement(&mut self) -> io::Result<()> {
        if self.wrote_statement {
            self.out.write_all(b",\n")?;
        }
        self.wrote_statement = true;
        Ok(())
    }

    /// Closes the open `rows` array and writes the counters every row statement carries.
    fn close_rows(
        &mut self,
        rows: u64,
        truncated: bool,
        affected: Option<u64>,
        elapsed: Duration,
    ) -> io::Result<()> {
        let written = self.open_rows.take().unwrap_or(0);
        if written > 0 {
            self.out.write_all(b"\n")?;
        }
        let affected = affected.map_or_else(|| "null".to_owned(), |n| n.to_string());
        write!(
            self.out,
            "],\"row_count\":{rows},\"truncated\":{truncated},\"rows_affected\":{affected},\"duration_ms\":{}",
            elapsed.as_millis()
        )
    }
}

#[allow(clippy::expect_used)] // a str has no unserializable value
fn quote(s: &str) -> String {
    serde_json::to_string(s).expect("a str always serializes")
}

/// Writes the `"error"` object; an error with its own SQLSTATE (MySQL) also carries it, with
/// the native code repeated as `error_number`, so Postgres and SQLite output stays unchanged.
/// A write that may have been saved, whole or in part, carries `write_unconfirmed`, else absent,
/// and so do the rows that a lost transaction kept in tables without transactions;
/// `fate` is the error's text when it says what a stop or an unreadable value left of the write.
fn write_error(
    out: &mut impl Write,
    e: &ExecuteError,
    fate: Option<&WriteFate>,
    engine: Engine,
    read_only: bool,
) -> io::Result<()> {
    let (code, message) = error_code(e, engine);
    let message = fate.map_or(message, |fate| fate.text().to_owned());
    let message = hinted(e, message, read_only);
    write!(
        out,
        "{{\"code\":{},\"message\":{}",
        quote(&code),
        quote(&message)
    )?;
    if let Some(sqlstate) = error_sqlstate(e) {
        write!(
            out,
            ",\"sqlstate\":{},\"error_number\":{}",
            quote(sqlstate),
            quote(&code)
        )?;
    }
    // Other failures share its codes, so the mark is how a script tells this one apart.
    let unsure = matches!(fate, Some(WriteFate::Unsure(_)));
    if unsure || e.write_unconfirmed() || e.may_keep_writes() {
        out.write_all(b",\"write_unconfirmed\":true")?;
    }
    out.write_all(b"}")
}

/// `text`, which tells `e`; a statement stopped at the drain cap also names the flag that avoids
/// the drain, unless the session is `read_only` as it is.
pub(crate) fn hinted(e: &ExecuteError, text: String, read_only: bool) -> String {
    match e {
        ExecuteError::StoppedAtDrainCap if !read_only => {
            format!("{text}; use --read-only for plain reads")
        }
        _ => text,
    }
}

/// The SQLSTATE of a database error that carries one (MySQL); None otherwise.
pub(crate) fn error_sqlstate(e: &ExecuteError) -> Option<&str> {
    match e {
        ExecuteError::Database { sqlstate, .. } => sqlstate.as_deref(),
        _ => None,
    }
}

/// The `(code, message)` pair reported for a failed statement, worded for `engine`.
pub(crate) fn error_code(e: &ExecuteError, engine: Engine) -> (String, String) {
    match e {
        ExecuteError::Database { code, message, .. } => (code.clone(), message.clone()),
        ExecuteError::Timeout => ("timeout".to_owned(), e.message_for(engine)),
        ExecuteError::Cancelled => ("cancelled".to_owned(), e.message_for(engine)),
        ExecuteError::ReadOnlyViolation { message, .. } => {
            ("read_only".to_owned(), message.clone())
        }
        ExecuteError::ReadOnlyEscaped => ("read_only_escaped".to_owned(), e.message_for(engine)),
        ExecuteError::Unsupported { reason } => ("unsupported".to_owned(), reason.clone()),
        // The CLI's JSON contract predates both splits, so an unreadable value and transaction
        // control stay "unsupported".
        ExecuteError::Unreadable { .. } => ("unsupported".to_owned(), e.message_for(engine)),
        ExecuteError::TransactionControl { reason } => ("unsupported".to_owned(), reason.clone()),
        ExecuteError::Syntax { .. } => ("syntax".to_owned(), e.message_for(engine)),
        ExecuteError::UnboundParameters { .. } => {
            ("unbound_parameters".to_owned(), e.message_for(engine))
        }
        // Never sent, and the session goes on, so a caller can tell it from a closed one.
        ExecuteError::StopPending { .. } => ("stop_pending".to_owned(), e.message_for(engine)),
        ExecuteError::SessionClosed
        | ExecuteError::WriteUnconfirmed
        | ExecuteError::SessionEnded { .. }
        | ExecuteError::AnswerLost {
            session_open: false,
            ..
        } => ("session_closed".to_owned(), e.message_for(engine)),
        // Over HTTP the session goes on, so this keeps the code of any other transport failure.
        ExecuteError::AnswerLost { .. } => ("transport".to_owned(), e.message_for(engine)),
        // The session is gone either way, so the code stays; the message says why.
        ExecuteError::StoppedAtDrainCap => ("session_closed".to_owned(), e.message_for(engine)),
        _ => ("error".to_owned(), e.message_for(engine)),
    }
}

/// The JSON text for a document's relaxed Extended JSON: as is when it is an object, else
/// quoted as a string (an undecodable document renders as a comment).
fn json_document_text(ext_json: &str) -> String {
    if ext_json.starts_with('{') {
        ext_json.to_owned()
    } else {
        quote(ext_json)
    }
}

impl<W: Write> Sink for JsonSink<W> {
    fn begin(&mut self, connection: &str) -> io::Result<()> {
        writeln!(
            self.out,
            "{{\"dbento\":1,\"connection\":{},\"statements\":[",
            quote(connection)
        )?;
        self.out.flush()
    }

    fn started(&mut self, index: usize, sql: &str, columns: &[ColumnInfo]) -> io::Result<()> {
        self.next_statement()?;
        let columns: Vec<String> = columns
            .iter()
            .map(|c| {
                format!(
                    "{{\"name\":{},\"type\":{}}}",
                    quote(c.name()),
                    quote(c.type_name())
                )
            })
            .collect();
        write!(
            self.out,
            "{{\"index\":{index},\"sql\":{},\"columns\":[{}],\"rows\":[",
            quote(sql),
            columns.join(",")
        )?;
        self.open_rows = Some(0);
        self.out.flush()
    }

    fn batch(&mut self, batch: &ResultBatch) -> io::Result<()> {
        let mut written = self.open_rows.unwrap_or(0);
        let mut line = String::new();
        for row in 0..batch.len() {
            line.clear();
            line.push_str(if written == 0 { "\n" } else { ",\n" });
            // A row with a document wraps its cells in an object that carries the document too.
            let document = batch.document(row);
            if document.is_some() {
                line.push_str("{\"cells\":");
            }
            line.push('[');
            for col in 0..batch.column_count() {
                if col > 0 {
                    line.push(',');
                }
                match cell_text(batch.cell(row, col))? {
                    Some(text) => line.push_str(&quote(&text)),
                    None => line.push_str("null"),
                }
            }
            line.push(']');
            if let Some(document) = document {
                line.push_str(",\"document\":");
                line.push_str(&json_document_text(&document.to_extended_json(false)));
                line.push('}');
            }
            self.out.write_all(line.as_bytes())?;
            written += 1;
        }
        self.open_rows = Some(written);
        self.out.flush()
    }

    fn finished(&mut self, outcome: &Outcome, elapsed: Duration) -> io::Result<()> {
        self.close_rows(
            outcome.rows,
            outcome.truncated,
            outcome.rows_affected,
            elapsed,
        )?;
        // Written only when there were any, so a single-result statement reads as before.
        if outcome.extra_results > 0 {
            write!(self.out, ",\"extra_results\":{}", outcome.extra_results)?;
        }
        if outcome.rolled_back {
            self.out.write_all(b",\"rolled_back\":true")?;
        }
        if let Some(units) = outcome.consumed_capacity {
            write!(self.out, ",\"consumed_capacity\":{units}")?;
        }
        self.out.write_all(b",\"status\":\"ok\"}")?;
        self.out.flush()
    }

    fn failed(
        &mut self,
        index: usize,
        sql: Option<&str>,
        error: &ExecuteError,
        fate: Option<&WriteFate>,
        elapsed: Duration,
    ) -> io::Result<()> {
        // A failure mid-stream keeps the rows already written and closes them off first.
        if let Some(rows) = self.open_rows {
            self.close_rows(rows, false, None, elapsed)?;
        } else {
            self.next_statement()?;
            let sql = sql.map_or_else(|| "null".to_owned(), quote);
            write!(self.out, "{{\"index\":{index},\"sql\":{sql}")?;
        }
        self.out.write_all(b",\"status\":\"error\",\"error\":")?;
        write_error(&mut self.out, error, fate, self.engine, self.read_only)?;
        self.out.write_all(b"}")?;
        self.out.flush()
    }

    fn refused(&mut self, index: usize, sql: &str, refusal: &Refusal) -> io::Result<()> {
        self.next_statement()?;
        write!(
            self.out,
            "{{\"index\":{index},\"sql\":{},\"status\":\"refused\",\"reason\":{}",
            quote(sql),
            quote(refusal.reason())
        )?;
        if let Some(production) = refusal.production() {
            write!(self.out, ",\"production\":{production}")?;
        }
        self.out.write_all(b"}")?;
        self.out.flush()
    }

    fn end(&mut self, closing: Option<&ExecuteError>, unsure: Option<&str>) -> io::Result<()> {
        if self.wrote_statement {
            self.out.write_all(b"\n")?;
        }
        self.out.write_all(b"]")?;
        // The statements were streamed before the close, so its failure is a run-level field.
        if let Some(e) = closing {
            self.out.write_all(b",\"error\":")?;
            let fate = unsure.map(|text| WriteFate::Unsure(text.to_owned()));
            write_error(&mut self.out, e, fate.as_ref(), self.engine, self.read_only)?;
        }
        self.out.write_all(b"}\n")?;
        self.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_that_will_not_decode_is_quoted() {
        assert_eq!(json_document_text("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(
            json_document_text("/* undecodable document: x */"),
            "\"/* undecodable document: x */\""
        );
    }

    #[test]
    fn a_session_that_ended_keeps_the_code_and_says_why() {
        let e = ExecuteError::SessionEnded {
            reason: "the server went away".into(),
        };
        let (code, message) = error_code(&e, Engine::Surrealdb);
        assert_eq!(code, "session_closed");
        assert!(message.contains("the server went away"), "{message}");
    }

    #[test]
    fn an_unconfirmed_write_keeps_the_session_closed_code_and_says_to_check() {
        let (code, message) = error_code(&ExecuteError::WriteUnconfirmed, Engine::Postgres);
        assert_eq!(code, "session_closed");
        assert!(message.contains("check the data"), "{message}");
    }

    #[test]
    fn a_statement_held_back_for_a_stop_has_its_own_code() {
        for stranded in [false, true] {
            let e = ExecuteError::StopPending { stranded };
            let (code, message) = error_code(&e, Engine::Postgres);
            assert_eq!(code, "stop_pending");
            assert_eq!(message, e.to_string());
        }
    }

    #[test]
    fn unbound_parameters_have_their_own_code_and_name_the_placeholders() {
        let e = ExecuteError::UnboundParameters {
            names: vec![":a".into()],
        };
        let (code, message) = error_code(&e, Engine::Sqlite);
        assert_eq!(code, "unbound_parameters", "{message}");
        assert!(message.contains(":a"), "{message}");
    }

    #[test]
    fn transaction_control_keeps_reporting_as_unsupported() {
        let e = ExecuteError::TransactionControl {
            reason: "not in a read-only session".into(),
        };
        assert_eq!(
            error_code(&e, Engine::Postgres),
            (
                "unsupported".to_owned(),
                "not in a read-only session".to_owned()
            )
        );
    }

    #[test]
    fn a_write_stopped_at_the_cap_is_the_run_level_error() {
        let mut out = Vec::new();
        let mut sink = JsonSink::new(&mut out, Engine::Postgres, false);
        sink.begin("pg").unwrap();
        sink.end(Some(&ExecuteError::StoppedAtDrainCap), None)
            .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(doc["error"]["code"], "session_closed");
        assert_eq!(
            doc["error"]["message"],
            "the statement was still running when the row limit was hit, so it was stopped \
             and any writes it made were rolled back; use --read-only for plain reads"
        );
    }

    #[test]
    fn a_mysql_write_stopped_at_the_cap_says_a_non_transactional_write_may_stay() {
        let mut out = Vec::new();
        let mut sink = JsonSink::new(&mut out, Engine::Mysql, false);
        sink.begin("my").unwrap();
        sink.end(Some(&ExecuteError::StoppedAtDrainCap), None)
            .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(doc["error"]["code"], "session_closed");
        assert_eq!(
            doc["error"]["message"],
            "the statement was still running when the row limit was hit, so it was stopped; \
             a transactional write was rolled back, but a non-transactional one may have kept \
             part of its changes; use --read-only for plain reads"
        );
    }

    /// The JSON document of a run whose only error is `e`, met at the close or by a statement.
    fn failed_json(e: &ExecuteError, at_close: bool) -> serde_json::Value {
        unsure_json(e, None, at_close)
    }

    /// `failed_json` of an error whose text is `unsure` because it leaves a write in doubt.
    fn unsure_json(e: &ExecuteError, unsure: Option<&str>, at_close: bool) -> serde_json::Value {
        let mut out = Vec::new();
        let mut sink = JsonSink::new(&mut out, Engine::Postgres, false);
        sink.begin("pg").unwrap();
        if at_close {
            sink.end(Some(e), unsure).unwrap();
        } else {
            sink.failed(
                0,
                Some("insert into t values (1)"),
                e,
                unsure
                    .map(|text| WriteFate::Unsure(text.to_owned()))
                    .as_ref(),
                Duration::ZERO,
            )
            .unwrap();
            sink.end(None, None).unwrap();
        }
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn the_read_only_hint_follows_every_stop_at_the_cap_and_nothing_else() {
        let hint = "; use --read-only for plain reads";
        for at_close in [true, false] {
            for (e, hinted) in [
                (ExecuteError::StoppedAtDrainCap, true),
                (ExecuteError::Timeout, false),
                (
                    ExecuteError::SessionEnded {
                        reason: dbento_core::READ_ONLY_STOPPED.to_owned(),
                    },
                    false,
                ),
            ] {
                for unsure in [None, Some("it may stand")] {
                    let doc = unsure_json(&e, unsure, at_close);
                    let error = if at_close {
                        &doc["error"]
                    } else {
                        &doc["statements"][0]["error"]
                    };
                    let said = error["message"].as_str().unwrap();
                    assert_eq!(said.matches(hint).count(), usize::from(hinted), "{said}");
                    assert!(said.starts_with(unsure.unwrap_or_default()), "{said}");
                    let marked = error.get("write_unconfirmed").is_some();
                    assert_eq!(marked, unsure.is_some(), "{doc}");
                }
            }
        }
    }

    #[test]
    fn a_read_only_session_is_not_told_to_be_read_only() {
        for (read_only, hinted) in [(false, true), (true, false)] {
            let mut out = Vec::new();
            let mut sink = JsonSink::new(&mut out, Engine::Mysql, read_only);
            sink.begin("my").unwrap();
            let cap = ExecuteError::StoppedAtDrainCap;
            sink.failed(0, Some("SELECT 1"), &cap, None, Duration::ZERO)
                .unwrap();
            sink.end(Some(&cap), Some("it may stand")).unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&out).unwrap();
            for error in [&doc["error"], &doc["statements"][0]["error"]] {
                let said = error["message"].as_str().unwrap();
                assert_eq!(said.contains("--read-only"), hinted, "{said}");
            }
        }
    }

    #[test]
    fn an_unconfirmed_write_is_marked_at_the_close_and_on_a_statement() {
        let want = serde_json::json!({
            "code": "session_closed",
            "message": ExecuteError::WriteUnconfirmed.to_string(),
            "write_unconfirmed": true,
        });
        let e = &ExecuteError::WriteUnconfirmed;
        assert_eq!(failed_json(e, true)["error"], want);
        assert_eq!(failed_json(e, false)["statements"][0]["error"], want);
    }

    #[test]
    fn an_error_that_leaves_a_write_in_doubt_is_marked_and_says_so() {
        for (e, code) in [
            (ExecuteError::Timeout, "timeout"),
            (ExecuteError::Cancelled, "cancelled"),
            (ExecuteError::unreadable("not UTF-8", false), "unsupported"),
        ] {
            let unsure = "it may or may not have been saved";
            let want = serde_json::json!({
                "code": code,
                "message": unsure,
                "write_unconfirmed": true,
            });
            let doc = unsure_json(&e, Some(unsure), true);
            assert_eq!(doc["error"], want);
            let doc = unsure_json(&e, Some(unsure), false);
            assert_eq!(doc["statements"][0]["error"], want);
            let plain = serde_json::json!({"code": code, "message": e.to_string()});
            assert_eq!(failed_json(&e, true)["error"], plain);
        }
    }

    #[test]
    fn rows_a_lost_block_kept_are_marked_at_the_close_and_on_a_statement() {
        let e = &ExecuteError::SessionEnded {
            reason: dbento_core::KEPT_WITHOUT_TRANSACTIONS.to_owned(),
        };
        let want = serde_json::json!({
            "code": "session_closed",
            "message": e.to_string(),
            "write_unconfirmed": true,
        });
        assert_eq!(failed_json(e, true)["error"], want);
        assert_eq!(failed_json(e, false)["statements"][0]["error"], want);
    }

    #[test]
    fn a_lost_answer_is_marked_and_coded_by_whether_the_session_is_open() {
        let two = "an earlier statement failed: duplicate key";
        for (reason, open, code) in [
            ("the network went away", false, "session_closed"),
            ("the network went away", true, "transport"),
            (two, false, "session_closed"),
        ] {
            let e = &ExecuteError::answer_lost(reason, open);
            let want = serde_json::json!({
                "code": code,
                "message": e.to_string(),
                "write_unconfirmed": true,
            });
            assert_eq!(failed_json(e, true)["error"], want);
            assert_eq!(failed_json(e, false)["statements"][0]["error"], want);
        }
    }

    #[test]
    fn a_session_that_ended_in_doubt_is_marked_with_its_own_words() {
        let mut e = ExecuteError::answer_lost("an earlier statement failed: it may stand", false);
        if let ExecuteError::AnswerLost { doubt_told, .. } = &mut e {
            *doubt_told = true;
        }
        let want = serde_json::json!({
            "code": "session_closed",
            "message": "the session is closed: an earlier statement failed: it may stand",
            "write_unconfirmed": true,
        });
        assert_eq!(failed_json(&e, true)["error"], want);
    }

    #[test]
    fn an_escape_has_its_own_code_and_is_marked_unconfirmed() {
        let e = &ExecuteError::ReadOnlyEscaped;
        let want = serde_json::json!({
            "code": "read_only_escaped",
            "message": e.to_string(),
            "write_unconfirmed": true,
        });
        assert_eq!(failed_json(e, true)["error"], want);
        assert_eq!(failed_json(e, false)["statements"][0]["error"], want);
    }

    #[test]
    fn other_closed_sessions_carry_no_unconfirmed_mark() {
        for e in [ExecuteError::SessionClosed, ExecuteError::StoppedAtDrainCap] {
            let doc = failed_json(&e, true);
            assert_eq!(doc["error"]["code"], "session_closed", "{doc}");
            assert!(doc["error"].get("write_unconfirmed").is_none(), "{doc}");
            let doc = failed_json(&e, false);
            let error = &doc["statements"][0]["error"];
            assert_eq!(error["code"], "session_closed", "{doc}");
            assert!(error.get("write_unconfirmed").is_none(), "{doc}");
        }
    }

    #[test]
    fn an_error_without_a_sqlstate_writes_code_and_message_only() {
        let mut out = Vec::new();
        let mut sink = JsonSink::new(&mut out, Engine::Postgres, false);
        sink.begin("pg").unwrap();
        let e = ExecuteError::database("42P01", "relation \"x\" does not exist");
        sink.failed(
            0,
            Some("select * from x"),
            &e,
            None,
            Duration::from_millis(3),
        )
        .unwrap();
        sink.end(None, None).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            concat!(
                r#"{"dbento":1,"connection":"pg","statements":["#,
                "\n",
                r#"{"index":0,"sql":"select * from x","status":"error","error":{"code":"42P01","message":"relation \"x\" does not exist"}}"#,
                "\n]}\n"
            )
        );
    }

    fn finished_json(outcome: &Outcome) -> serde_json::Value {
        let mut out = Vec::new();
        let mut sink = JsonSink::new(&mut out, Engine::Dynamodb, false);
        sink.begin("dy").unwrap();
        sink.started(0, "SELECT * FROM \"t\"", &[]).unwrap();
        sink.finished(outcome, Duration::from_millis(3)).unwrap();
        sink.end(None, None).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn consumed_capacity_is_a_number_and_absent_when_unreported() {
        let mut o = Outcome::complete(1);
        o.consumed_capacity = Some(dbento_core::CapacityUnits::from_thousandths(1_500));
        assert_eq!(finished_json(&o)["statements"][0]["consumed_capacity"], 1.5);
        let none = finished_json(&Outcome::complete(1));
        assert!(
            none["statements"][0].get("consumed_capacity").is_none(),
            "{none}"
        );
    }
}
