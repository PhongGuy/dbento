//! What the result body shows for the run's subject statement, and the failed body's parts.

use std::time::Duration;

use dbento_core::{Engine, ExecuteError, leading_keyword};

use crate::keymap::plus_keys;
use crate::results::ResultStore;
use crate::results_pane::{displayed, format_rows, loaded_rows, rest_unsearched};
use crate::run_target::body_start;
use crate::runner::{StatementEnd, StopReason};
use crate::tab_model::{Aftermath, HELD_WRITE, StatementResult};

/// What fills the area under the statement tabs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultBody {
    /// The result grid.
    Grid,
    /// The subject statement failed: its error in place of the grid.
    Failed,
    /// The subject completed without columns: what it changed, as `dml_text` words it.
    Dml(String),
    /// The subject never ran: its run stopped at its confirmation.
    Skipped,
    /// The subject was stopped before it reported any columns: what that left, in words.
    Stopped(String),
}

/// The statement the body and footer describe: the selected one when valid, else the last
/// with columns, else the last. A closed result is none of them.
pub fn body_subject(results: &[StatementResult], selected: Option<usize>) -> Option<usize> {
    displayed(results, selected).or_else(|| results.iter().rposition(|r| !r.closed))
}

/// The body for `body_subject`; Grid without one.
pub fn result_body(results: &[StatementResult], selected: Option<usize>) -> ResultBody {
    let Some(r) = body_subject(results, selected).map(|ix| &results[ix]) else {
        return ResultBody::Grid;
    };
    match r.store.end() {
        Some(StatementEnd::Failed(_)) => ResultBody::Failed,
        Some(StatementEnd::Skipped) => ResultBody::Skipped,
        Some(StatementEnd::Stopped { reason, .. })
            if r.store.columns().is_empty()
                && (cut_on_purpose(*reason) || r.after != Aftermath::Plain) =>
        {
            ResultBody::Stopped(match r.after {
                Aftermath::Plain | Aftermath::Dropped { .. } => "Stopped".to_owned(),
                Aftermath::Held => format!("Stopped: {HELD_WRITE}."),
                Aftermath::NotSaved => "Stopped. Nothing was saved.".to_owned(),
                Aftermath::Unsure(_) => {
                    "Stopped. The write may or may not have been saved.".to_owned()
                }
                Aftermath::Failed(_) => failed_late("Stopped", r),
            })
        }
        Some(StatementEnd::Complete(o)) if r.store.columns().is_empty() => {
            let text = dml_text(r.engine, &r.sql, o.rows_affected);
            ResultBody::Dml(match r.after {
                Aftermath::Failed(_) => failed_late(&text, r),
                Aftermath::Plain
                | Aftermath::NotSaved
                | Aftermath::Dropped { .. }
                | Aftermath::Held
                | Aftermath::Unsure(_) => text,
            })
        }
        _ => ResultBody::Grid,
    }
}

/// The body of `r`, which reported `text` and then failed, with any doubt about its write.
fn failed_late(text: &str, r: &StatementResult) -> String {
    match r.unsure() {
        true => format!("{text}, then failed. The write may or may not have been saved."),
        false => format!("{text}, then failed"),
    }
}

/// Whether `reason` is a stop someone asked for, by Stop, a new run or a close.
fn cut_on_purpose(reason: StopReason) -> bool {
    matches!(
        reason,
        StopReason::User | StopReason::NewRun | StopReason::Closed
    )
}

/// "N row(s) updated|inserted|deleted" by `leading_keyword`; another statement:
/// "N row(s) affected" when N > 0, else "Statement completed".
pub fn dml_text(engine: Option<Engine>, sql: &str, rows_affected: Option<u64>) -> String {
    match (dml_verb(engine, sql), rows_affected) {
        (Some(_), Some(n)) => changed_rows(engine, sql, n),
        (None, Some(n)) if n > 0 => changed_rows(engine, sql, n),
        _ => "Statement completed".to_owned(),
    }
}

/// "N row(s) updated|inserted|deleted" by `leading_keyword`, else "N row(s) affected"; the
/// tab, its tooltip and the footer all word a count this way so they agree.
pub fn changed_rows(engine: Option<Engine>, sql: &str, n: u64) -> String {
    let verb = dml_verb(engine, sql).unwrap_or("affected");
    format!("{} {verb}", format_rows(n))
}

/// The past tense of the DML keyword `sql` opens with, past the comments as `engine` ends them; an
/// unknown engine ends them at a line feed only.
fn dml_verb(engine: Option<Engine>, sql: &str) -> Option<&'static str> {
    // DuckDB runs a text that opens with a byte order mark, which is no whitespace to Rust.
    let sql = sql.trim_start_matches('\u{feff}');
    let engine = engine.unwrap_or(Engine::Sqlite);
    let body = body_start(engine, sql, &(0..sql.len()));
    let keyword = leading_keyword(engine, &sql[body..]);
    [
        ("UPDATE", "updated"),
        ("INSERT", "inserted"),
        ("DELETE", "deleted"),
    ]
    .into_iter()
    .find_map(|(k, verb)| k.eq_ignore_ascii_case(keyword).then_some(verb))
}

/// Why a table tab has no result yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unloaded {
    /// It is no table tab waiting to load.
    No,
    /// A restored table, loaded by the next run.
    Waiting,
    /// The load was refused or cut short; `filter_error` says why.
    Refused,
}

/// No open results and not `busy` (a running or loading table tab stays quiet): "Run a statement
/// with <run_keys>", "Run to load rows with <run_keys>" for a table waiting for Run (without
/// " with ..." when unbound), or "Table not loaded" for a refused one; an ended result with
/// columns and no rows "No rows", "No rows match <filter> and the column filters" with what is
/// set of the two, or that it failed late, was stopped before any arrived or had
/// its rows freed by a close. Loaded rows of which none shows under their column filters say so,
/// ended or not, and how many wait to be searched and whether more exist; else None.
pub fn empty_text(
    results: &[StatementResult],
    selected: Option<usize>,
    busy: bool,
    unloaded: Unloaded,
    filter: Option<&str>,
    column_filters: usize,
    run_keys: Option<&str>,
) -> Option<String> {
    if results.iter().all(|r| r.closed) {
        let (prompt, keys) = match unloaded {
            Unloaded::No => ("Run a statement", run_keys),
            Unloaded::Waiting => ("Run to load rows", run_keys),
            Unloaded::Refused => ("Table not loaded", None),
        };
        return (!busy).then(|| match keys {
            Some(k) => format!("{prompt} with {}", plus_keys(k)),
            None => prompt.to_owned(),
        });
    }
    let r = &results[body_subject(results, selected)?];
    if none_match(&r.store) {
        let (searched, left) = (r.store.searched(), r.store.unsearched());
        let mut sentences = Vec::new();
        match searched {
            0 => {}
            1 => sentences.push("The 1 loaded row does not match the column filters".to_owned()),
            n => sentences.push(format!(
                "None of the {} match the column filters",
                loaded_rows(n)
            )),
        }
        if left > 0 {
            let be = if left == 1 { "is" } else { "are" };
            sentences.push(format!("{} {be} not searched yet", loaded_rows(left)));
        }
        if rest_unsearched(r.store.end()) {
            sentences.push("More rows are not loaded".to_owned());
        }
        let end = if sentences.len() > 1 || left > 0 {
            "."
        } else {
            ""
        };
        return Some(sentences.join(". ") + end);
    }
    let empty = r.store.end().is_some() && !r.store.columns().is_empty() && r.store.rows() == 0;
    let stopped = matches!(r.store.end(), Some(StatementEnd::Stopped { reason, .. })
        if cut_on_purpose(*reason));
    let late = matches!(r.after, Aftermath::Failed(_));
    let freed = r.store.received();
    empty.then(|| match filter.filter(|f| !f.is_empty()) {
        // It had rows until it was closed, and opened again for what came after.
        _ if freed > 0 && late => failed_late(&format_rows(freed), r),
        _ if freed > 0 => "Its rows were freed when it was closed".to_owned(),
        _ if late => failed_late(if stopped { "Stopped" } else { "0 rows" }, r),
        _ if stopped => "Stopped before any rows arrived".to_owned(),
        Some(f) if column_filters > 0 => format!("No rows match {f} and the column filters"),
        Some(f) => format!("No rows match {f}"),
        None if column_filters > 0 => "No rows match the column filters".to_owned(),
        None => "No rows".to_owned(),
    })
}

/// Whether loaded rows are there and none shows, hidden by the column filters or not searched yet.
pub fn none_match(store: &ResultStore) -> bool {
    store.is_filtered() && store.rows() > 0 && store.shown() == 0
}

/// A failed statement's error as the body shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorView {
    /// The database's message, or the error's text when it is not a database error.
    pub message: String,
    /// The database's code (SQLSTATE on Postgres, the extended result code on SQLite, the
    /// error number on MySQL).
    pub code: Option<String>,
    /// The SQLSTATE beside a code that is not one (MySQL's).
    pub sqlstate: Option<String>,
    /// The server's detail line.
    pub detail: Option<String>,
    /// The server's hint.
    pub hint: Option<String>,
    /// Byte offset of the error into `sql`.
    pub position: Option<usize>,
    /// The statement's text.
    pub sql: String,
}

/// The error of a failed statement; None for any other end.
pub fn error_view(r: &StatementResult) -> Option<ErrorView> {
    error_view_timed(r, None)
}

/// [`error_view`], whose timeout message names `timeout`, the connection's
/// `statement_timeout`, when one is set.
pub fn error_view_timed(r: &StatementResult, timeout: Option<Duration>) -> Option<ErrorView> {
    let Some(StatementEnd::Failed(e)) = r.store.end() else {
        return None;
    };
    let mut v = ErrorView {
        message: r
            .engine
            .map_or_else(|| e.to_string(), |engine| e.message_for(engine)),
        code: None,
        sqlstate: None,
        detail: None,
        hint: None,
        position: None,
        sql: r.sql.clone(),
    };
    if let ExecuteError::Database {
        code,
        message,
        detail,
        hint,
        position,
        sqlstate,
        ..
    } = e
    {
        v.message = message.clone();
        // An empty code (DuckDB text without a class) is no code, so no label or copy line.
        v.code = (!code.is_empty()).then(|| code.clone());
        v.sqlstate = sqlstate.clone();
        v.detail = detail.clone();
        v.hint = hint.clone();
        v.position = *position;
    }
    // What became of the write takes the message's place; the code and the other parts stay
    // beside it.
    match (&r.after, r.engine) {
        (Aftermath::Unsure(text), _) => v.message = text.clone(),
        (Aftermath::NotSaved, Some(engine)) => v.message = e.undone_text(engine),
        (
            Aftermath::Plain
            | Aftermath::NotSaved
            | Aftermath::Dropped { .. }
            | Aftermath::Held
            | Aftermath::Failed(_),
            _,
        ) => {}
    }
    // The same loss of a read is a transport failure, and the session goes on after both.
    if let ExecuteError::AnswerLost {
        session_open: true, ..
    } = e
    {
        v.code = Some("transport".to_owned());
    }
    // Keep any engine-specific tail after the core's own wording of a timeout.
    if let (ExecuteError::Timeout, Some(limit)) = (e, timeout) {
        let base = ExecuteError::Timeout.to_string();
        let tail = v.message.strip_prefix(base.as_str()).unwrap_or_default();
        v.message = format!(
            "The statement timed out after {}, the connection's statement_timeout{tail}.",
            limit_text(limit)
        );
    }
    Some(v)
}

/// A configured limit as written: "500 ms", "30 s", or "1500 ms" when not whole seconds.
fn limit_text(d: Duration) -> String {
    match d.subsec_nanos() == 0 {
        true => format!("{} s", d.as_secs()),
        false => format!("{} ms", d.as_millis()),
    }
}

/// The code as the body labels it for `engine`: `SQLSTATE c` on Postgres, `error c` with
/// any SQLSTATE after a dot on MySQL, the class as `c Error` on DuckDB, the AWS code alone on
/// DynamoDB, `code c` otherwise;
/// None without a code.
pub fn code_label(engine: Option<Engine>, v: &ErrorView) -> Option<String> {
    let code = v.code.as_deref()?;
    Some(match (engine, &v.sqlstate) {
        (Some(Engine::Postgres), _) => format!("SQLSTATE {code}"),
        (Some(Engine::Mysql), Some(s)) => format!("error {code} \u{b7} SQLSTATE {s}"),
        (Some(Engine::Mysql), None) | (Some(Engine::Mssql), _) => format!("error {code}"),
        (Some(Engine::Duckdb), _) => format!("{code} Error"),
        // A statement-level SurrealDB error carries code 0, which names nothing.
        (Some(Engine::Surrealdb), _) if code == "0" => return None,
        (Some(Engine::Surrealdb), _) => format!("error {code}"),
        (Some(Engine::Dynamodb), _) => code.to_owned(),
        _ => format!("code {code}"),
    })
}

/// The message, then "Code: ", "SQLSTATE: ", "Detail: " and "Hint: " lines when present, a
/// blank line, and the SQL.
pub fn error_copy_text(v: &ErrorView) -> String {
    let mut out = v.message.clone();
    let lines = [
        ("Code", &v.code),
        ("SQLSTATE", &v.sqlstate),
        ("Detail", &v.detail),
        ("Hint", &v.hint),
    ];
    for (name, value) in lines {
        if let Some(value) = value {
            out.push_str(&format!("\n{name}: {value}"));
        }
    }
    out.push_str("\n\n");
    out.push_str(&v.sql);
    out
}

/// The editor offset of `r`'s error, `source.start + position` clamped to the source; None
/// without both, or once `editor_text` no longer holds `r.sql` at `source`.
pub fn jump_target(editor_text: &str, r: &StatementResult) -> Option<usize> {
    let position = error_view(r)?.position?;
    let source = r.source.clone()?;
    (editor_text.get(source.clone()) == Some(r.sql.as_str()))
        .then(|| (source.start + position).min(source.end))
}
