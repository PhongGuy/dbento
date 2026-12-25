//! What a statement held to read-only on a writable instance may not do: call a table function
//! whose effect a rolled-back transaction leaves behind.

use ::duckdb::{Connection, Statement};

use super::cancel::DuckCancel;
use super::lex::{Planned, pivots, planned};
use super::worker::{map_message, stopped_or};
use crate::duck_lex::{Token, Tokens, strip_unicode_spaces};
use crate::session::ExecuteError;

#[cfg(test)]
mod tests;

/// The table functions of the pinned DuckDB and its own extensions that change something a
/// rollback leaves. A test sorts every function DuckDB lists into this half or a reading one.
pub(crate) const CHANGES: &[&str] = &[
    "enable_logging",
    "disable_logging",
    "truncate_duckdb_logs",
    "enable_profiling",
    "disable_profiling",
    "add_grammar_extension",
    "remove_grammar_extension",
    "register_external_resource_type",
    "create_external_resource",
    "destroy_external_resource",
    "register_external_resource",
    "deregister_external_resource",
    "checkpoint",
    "force_checkpoint",
    // Runs its query on a connection of its own, outside the read-only transaction.
    "json_execute_serialized_sql",
];

fn listed(name: &[u8]) -> Option<&'static str> {
    CHANGES
        .iter()
        .copied()
        .find(|c| c.as_bytes().eq_ignore_ascii_case(name))
}

/// The listed function `sql` names right before a parenthesis, quoted or not.
fn changing_call(sql: &str) -> Option<&'static str> {
    let text = strip_unicode_spaces(sql);
    let mut tokens = Tokens::new(&text).peekable();
    while let Some(token) = tokens.next() {
        if let Token::Word(name) | Token::Quoted(name) = token
            && tokens.peek() == Some(&Token::Symbol(b'('))
            && let Some(name) = listed(name)
        {
            return Some(name);
        }
    }
    None
}

/// Refuses a `plan` that calls a listed function, hides what it runs or names no operator.
// The plan is pretty printed with one operator name to a line, and it escapes the quotes and
// newlines of the user's own text, so nothing in a statement can pass for such a line.
fn judge(plan: &str) -> Result<(), ExecuteError> {
    let mut named = false;
    for line in plan.lines() {
        let Some(name) = line.trim_start().strip_prefix("\"name\":") else {
            continue;
        };
        named = true;
        // A scan can print more after its function's name.
        let name = name.trim_start_matches([' ', '"']);
        let name = name
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or_default();
        if name.eq_ignore_ascii_case("SECURE_VIEW") {
            return Err(refused(
                "DuckDB hides what a secure view runs, so the statement is refused here; \
                 a read-only connection can run it",
            ));
        }
        if let Some(name) = listed(name.as_bytes()) {
            return Err(changes(name));
        }
    }
    if named { Ok(()) } else { Err(unseen()) }
}

/// Refuses `text`, one statement about to run in the open read-only transaction, when it
/// would change the session. Nothing of it runs here but a PIVOT's source.
pub(super) fn check(
    conn: &Connection,
    cancel: &DuckCancel,
    text: &str,
) -> Result<(), ExecuteError> {
    // Before any EXPLAIN, because explaining a PIVOT already runs its source.
    if let Some(name) = changing_call(text) {
        return Err(changes(name));
    }
    let start = match planned(text) {
        Planned::From(start) => start,
        Planned::Nothing => return Ok(()),
        Planned::Unclear => return Err(unseen()),
    };
    let (head, statement) = text.split_at(start);
    let failed = |e: &::duckdb::Error| {
        cancel.stopped().map_or_else(
            || map_message(as_written(&e.to_string(), head), true),
            ExecuteError::from,
        )
    };
    // On a line of its own and with blanks for the `head`, so that an error's line is cut and
    // pointed into as in the user's text.
    let blank = head.replace(|c| !matches!(c, '\n' | '\r'), " ");
    let explain = format!("EXPLAIN (FORMAT json)\n{blank}{statement}");
    let mut explain = match conn.prepare(&explain) {
        Ok(st) => st,
        Err(e) => return Err(own_error(conn, cancel, text).unwrap_or_else(|| failed(&e))),
    };
    // One that was planned and still fails to start, as a write or a missing parameter does,
    // fails for the statement's own reason.
    let plan = plan(&mut explain).map_err(|e| failed(&e))?;
    if let Some(stop) = cancel.stopped() {
        return Err(stop.into());
    }
    judge(&plan)
}

/// Every plan `explain` shows, one after the other.
fn plan(explain: &mut Statement<'_>) -> ::duckdb::Result<String> {
    let mut rows = explain.query([])?;
    let mut plan = String::new();
    while let Some(row) = rows.next()? {
        plan.push_str(&row.get::<_, String>(1)?);
        plan.push('\n');
    }
    Ok(plan)
}

/// The error of `text` itself, whose EXPLAIN could not be prepared: `text` is prepared to read
/// it and never executed, and is refused when it prepares well. `None` leaves the EXPLAIN's own.
fn own_error(conn: &Connection, cancel: &DuckCancel, text: &str) -> Option<ExecuteError> {
    // Preparing a PIVOT would run its source again, and a stop needs no other error.
    if pivots(text) || cancel.stopped().is_some() {
        return None;
    }
    // The failed EXPLAIN left the transaction aborted.
    let _ = conn.execute_batch("ROLLBACK");
    conn.execute_batch("BEGIN TRANSACTION READ ONLY").ok()?;
    Some(match conn.prepare(text) {
        Err(e) => stopped_or(cancel, &e, true),
        Ok(_) => cancel.stopped().map_or_else(unseen, ExecuteError::from),
    })
}

/// The `error` of a text explained on the line below its EXPLAIN, as the user's text gives it:
/// `LINE 3: ...` is their line 2, and starts with the last line of `head` where that stood.
fn as_written(error: &str, head: &str) -> String {
    let written = || {
        let (message, shown) = error.rsplit_once("\n\nLINE ")?;
        let (number, shown) = shown.split_once(": ")?;
        let line = number.parse::<usize>().ok()?.checked_sub(1)?;
        let own = line.to_string();
        // The caret stands under the text, which a shorter number moves to the left.
        let shown = if own.len() < number.len() {
            shown.replacen("\n ", "\n", 1)
        } else {
            shown.to_owned()
        };
        let head = head.replace("\r\n", "\n").replace('\r', "\n");
        let last = head.rsplit('\n').next()?;
        let shown = match shown.strip_prefix(&" ".repeat(last.chars().count())) {
            Some(rest) if line == head.split('\n').count() => format!("{last}{rest}"),
            Some(_) | None => shown,
        };
        (line > 0).then(|| format!("{message}\n\nLINE {own}: {shown}"))
    };
    written().unwrap_or_else(|| error.to_owned())
}

fn changes(name: &str) -> ExecuteError {
    refused(&format!(
        "{name}() changes the session, which this read-only run may not do"
    ))
}

fn unseen() -> ExecuteError {
    refused(
        "DuckDB does not show what the statement would do, so it is refused in this read-only run",
    )
}

fn refused(message: &str) -> ExecuteError {
    ExecuteError::ReadOnlyViolation {
        message: message.to_owned(),
    }
}
