//! The `query` tool: one statement in a read-only session, bounded by rows and bytes.

use std::time::{Instant, SystemTime};

use dbento_core::{
    CapacityUnits, CellRef, Classification, ColumnInfo, Engine, ExecuteError, HistoryEntry,
    HistoryOutcome, HistorySource, Limits, OnTruncate, Outcome, Pending, ReadOnlyEnforcement,
    Script, TruncatedBy, Writes, ends_with_session, makes_only_temporary, statement_count,
};
use rmcp::RoleServer;
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::ToolError;
use crate::server::{DbentoServer, Found};
use crate::session::{enforcement_name, first_cancel, record};
use crate::tuning::resolve;

/// `query` input.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct QueryArgs {
    /// The connection's name, as `list_connections` gives it.
    connection: String,
    /// Exactly one statement in the connection's query language (`language` in
    /// list_connections); it runs in a read-only session.
    sql: String,
    /// Rows to return; defaults to the `default_rows` limit and is capped at `max_rows`;
    /// `get_limits` shows both.
    max_rows: Option<u64>,
}

/// `query` output: the columns, the rows as cells, and how the result ended.
#[derive(Serialize)]
pub(crate) struct QueryResult {
    columns: Vec<ResultColumn>,
    /// Each cell is a string, null, `{"hex"}` for bytes, or `{"text"|"hex", "cut": true}`
    /// when it was longer than the cell cut (`get_limits`). An S3 `cat`'s text content is
    /// whole up to the byte budget.
    rows: Vec<Vec<Value>>,
    /// Each returned row's stored document as text, cut like a cell: relaxed Extended JSON on
    /// MongoDB, plain JSON on DynamoDB; absent on engines whose rows carry none.
    #[serde(skip_serializing_if = "Option::is_none")]
    documents: Option<Vec<Value>>,
    row_count: u64,
    /// More rows existed than were returned.
    truncated: bool,
    /// The bound that cut the result, or null when it is whole.
    truncated_by: Option<Bound>,
    /// The row bound this call ran under; `truncated_by: "rows"` means it was reached.
    row_limit: u64,
    /// The asked `max_rows` was above the maximum and was lowered to `row_limit`.
    max_rows_capped: bool,
    /// Results after the first that ran to their end and are not returned; 0 after a cut, which
    /// stops the batch.
    extra_results: u32,
    /// The statement's changes did not persist: SurrealDB ran it in a transaction it cancelled.
    rolled_back: bool,
    /// Who enforced this read-only session: "database", "best_effort" or "unknown".
    read_only_enforcement: &'static str,
    /// Capacity units the statement consumed; DynamoDB only.
    #[serde(skip_serializing_if = "Option::is_none")]
    consumed_capacity: Option<f64>,
    duration_ms: u64,
}

/// One result column.
#[derive(Serialize)]
struct ResultColumn {
    name: String,
    /// The type as the engine names it; empty when the engine reports none, as for a SQLite
    /// expression.
    #[serde(rename = "type")]
    type_name: String,
}

/// The bound that cut a result short.
#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Bound {
    /// `max_rows` was reached.
    Rows,
    /// The byte budget (`get_limits`) was reached.
    Bytes,
}

/// Runs `args.sql` as one read-only statement and collects its bounded result.
pub(crate) async fn run(
    server: &DbentoServer,
    args: QueryArgs,
    context: &RequestContext<RoleServer>,
) -> Result<QueryResult, ToolError> {
    // The engine decides the split, so the lookup comes first; neither one connects.
    let found = server.find(&args.connection).await?;
    if statement_count(found.conn.engine(), &args.sql) != 1 {
        return Err(one_statement("query"));
    }
    let sql = &args.sql;
    run_read(server, &found, sql, args.max_rows, Tool::Query, context).await
}

/// The tool a read runs for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Query,
    /// Its statement is the client's behind an EXPLAIN, so what `execute` takes is another one.
    Explain,
}

/// Runs `sql`, already checked to be one statement, in a forced read-only session on
/// `found`, records it as MCP history and collects its bounded result.
pub(crate) async fn run_read(
    server: &DbentoServer,
    found: &Found,
    sql: &str,
    max_rows: Option<u64>,
    tool: Tool,
    context: &RequestContext<RoleServer>,
) -> Result<QueryResult, ToolError> {
    // Resolved once per call from the policy as it is now; the guard drops with the statement.
    let policy = server.policy().await;
    let resolved = resolve(
        &policy,
        &server.tuned(),
        Some(found.conn.name()),
        found.conn.is_production(),
    );
    let row_limit = resolved.rows(max_rows);
    let max_rows_capped = max_rows.is_some_and(|asked| asked > resolved.max_rows);
    let mut opened = server.open(found).await?;
    let limits = {
        let mut l = Limits::default();
        l.max_rows = Some(row_limit);
        l.max_bytes = Some(resolved.byte_budget);
        l.on_truncate = OnTruncate::Close;
        l
    };
    let cuts = Cuts {
        cell: usize::try_from(resolved.cell_cut).unwrap_or(usize::MAX),
        budget: usize::try_from(resolved.byte_budget).unwrap_or(usize::MAX),
    };
    let started_at = SystemTime::now();
    let started = Instant::now();
    let engine = opened.session.engine();
    let cancel = opened.session.cancel_handle();
    let mut class = Class::default();
    let work = collect(&mut opened.session, sql, limits, cuts, &mut class);
    // rmcp keeps the handler running after a client cancel, so the statement is stopped in the
    // database here.
    let collected = match first_cancel(context.ct.cancelled(), work).await {
        Some(collected) => collected,
        None => {
            cancel.cancel();
            Err(class.failure(&ExecuteError::Cancelled, engine, sql))
        }
    };
    let elapsed = started.elapsed();
    let enforcement = opened.session.read_only_enforcement();
    let cut = collected.as_ref().is_ok_and(|(_, _, _, o)| o.truncated);
    // A cut stops the batch, so what it did is known only as the session closes. A refused or
    // escaped write outranks even the statement's own failure.
    let collected = match (opened.session.close().await, collected) {
        (Err(e @ (ExecuteError::ReadOnlyViolation { .. } | ExecuteError::ReadOnlyEscaped)), _) => {
            Err(class.failure(&e, engine, sql))
        }
        (Err(e), Ok(_)) if close_fails(&e, engine, enforcement, cut) => {
            Err(class.failure(&e, engine, sql))
        }
        (_, collected) => collected,
    };
    // `execute` refuses what is classified as a read and what ends with the call, so it must not
    // be named as the way out. Only a failed call pays for the check.
    let collected = collected.map_err(|e| {
        if tool != Tool::Query {
            e
        } else if makes_only_temporary(engine, sql).is_some() {
            e.temporary_for_execute(engine)
        } else if class.writes == Writes::No || ends_with_session(engine, sql).is_some() {
            e.not_for_execute()
        } else {
            e
        }
    });
    // Once a session opened, the statement is recorded however it ended.
    if let Some(path) = server.history_file() {
        let entry = HistoryEntry::new(
            started_at,
            &opened.dir,
            opened.conn.name(),
            sql,
            elapsed,
            history_outcome(collected.as_ref().map(|(_, _, _, o)| o)),
        )
        .with_source(HistorySource::Mcp);
        record(path, entry).await;
    }
    let (columns, rows, documents, outcome) = collected?;
    let truncated_by = match outcome.truncated_by {
        None => None,
        Some(TruncatedBy::Rows) => Some(Bound::Rows),
        Some(TruncatedBy::Bytes) => Some(Bound::Bytes),
        Some(_) => {
            return Err(ToolError::new(
                "internal",
                "an unknown truncation bound".to_owned(),
            ));
        }
    };
    Ok(QueryResult {
        columns: columns
            .iter()
            .map(|c| ResultColumn {
                name: c.name().to_owned(),
                type_name: c.type_name().to_owned(),
            })
            .collect(),
        rows,
        documents,
        row_count: outcome.rows,
        truncated: outcome.truncated,
        truncated_by,
        row_limit,
        max_rows_capped,
        extra_results: outcome.extra_results,
        rolled_back: outcome.rolled_back,
        read_only_enforcement: enforcement.map_or("unknown", enforcement_name),
        consumed_capacity: capacity_json(outcome.consumed_capacity),
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    })
}

/// Whether `e`, met as the session closed, fails a call that already has its result. `cut` is
/// whether the result stopped at the row or size limit, which severs a MySQL connection by design.
fn close_fails(
    e: &ExecuteError,
    engine: Engine,
    level: Option<ReadOnlyEnforcement>,
    cut: bool,
) -> bool {
    if matches!(
        e,
        ExecuteError::ReadOnlyViolation { .. } | ExecuteError::ReadOnlyEscaped
    ) {
        return true;
    }
    let by_design = cut && engine == Engine::Mysql && matches!(e, ExecuteError::SessionClosed);
    // Where the database cannot refuse writes, any other error means the batch did not finish
    // cleanly, so what it wrote is unknown and success would claim otherwise.
    level == Some(ReadOnlyEnforcement::BestEffort) && !by_design
}

// Server categories `query` refuses even in a read-only session: they scan the whole keyspace,
// read server state, run scripts or hold the connection open waiting.
pub(crate) const REFUSED_CATEGORIES: [&str; 4] =
    ["@dangerous", "@blocking", "@scripting", "@pubsub"];

/// A statement's first word upper-cased, the command a refusal names.
pub(crate) fn command_word(sql: &str) -> String {
    sql.split_whitespace()
        .next()
        .unwrap_or_default()
        .to_uppercase()
}

/// The first of the refused categories the statement's command belongs to, if any.
pub(crate) fn refused_category(c: &Classification) -> Option<&'static str> {
    REFUSED_CATEGORIES
        .into_iter()
        .find(|refused| c.categories.iter().any(|have| have == refused))
}

/// What is known of a call's statement before it is sent.
struct Class {
    writes: Writes,
    /// Whether it may leave changes behind although the session is read-only.
    can_persist: bool,
}

impl Default for Class {
    fn default() -> Self {
        Class {
            writes: Writes::Unknown,
            can_persist: false,
        }
    }
}

impl Class {
    /// The answer for `e`, met by the statement `sql` or after it, with the doubt it leaves when
    /// `sql` may have written.
    fn failure(&self, e: &ExecuteError, engine: Engine, sql: &str) -> ToolError {
        if self.can_persist {
            ToolError::from_write(e, engine, sql).telling_doubt()
        } else {
            ToolError::from_execute_on(e, engine)
        }
    }
}

/// Executes the script's only statement, whose class it stores in `class`, walks every batch into
/// JSON rows (and the rows' documents, when the first row carries one) and, unless a cut stopped
/// it, reads the rest of the script to its end.
async fn collect(
    session: &mut dbento_core::Session,
    sql: &str,
    limits: Limits,
    cuts: Cuts,
    class: &mut Class,
) -> Result<Collected, ToolError> {
    let engine = session.engine();
    let enforcement = session.read_only_enforcement();
    let mut script = session.script(sql);
    let pending = match script.next().await {
        None => return Err(one_statement("query")),
        Some(p) => p.map_err(|e| ToolError::from_execute_on(&e, engine))?,
    };
    class.writes = pending.classification().writes;
    class.can_persist = pending.can_persist();
    if let Some(category) = refused_category(pending.classification()) {
        let command = command_word(pending.sql());
        pending.skip();
        return Err(ToolError::new(
            "refused_category",
            format!(
                "`{command}` is in the server's {category} category, which `query` refuses; \
                 walk keys with `SCAN 0 MATCH <pattern> COUNT 100` and `TYPE <key>`"
            ),
        ));
    }
    let failed = |e: ExecuteError| class.failure(&e, engine, sql);
    let mut stream = pending.execute(limits).await.map_err(failed)?;
    let names: Vec<&str> = stream.columns().iter().map(ColumnInfo::name).collect();
    let cat = is_s3_cat(engine, &names);
    let mut rows = Vec::new();
    let mut documents: Option<Vec<Value>> = None;
    while let Some(batch) = stream.next_batch().await.map_err(failed)? {
        for r in 0..batch.len() {
            // Whether rows carry documents is the engine's, so the first row decides for all.
            let document = batch
                .document(r)
                .map(|d| cell(CellRef::Text(&d.to_extended_json(false)), cuts.cell))
                .transpose()?;
            match (&mut documents, document) {
                (Some(docs), Some(d)) => docs.push(d),
                (None, Some(d)) if rows.is_empty() => documents = Some(vec![d]),
                _ => {}
            }
            rows.push(
                (0..batch.column_count())
                    .map(|c| match c {
                        0 if cat => whole_cell(batch.cell(r, c), cuts.budget, cuts.cell),
                        _ => cell(batch.cell(r, c), cuts.cell),
                    })
                    .collect::<Result<_, _>>()?,
            );
        }
    }
    let mut outcome = stream.outcome().cloned().ok_or_else(|| {
        ToolError::new("internal", "the result ended without an outcome".to_owned())
    })?;
    let columns = stream.columns().to_vec();
    drop(stream);
    // A cut under Close ended the session, so nothing is left to read.
    if !outcome.truncated {
        let extra = discard(&mut script, enforcement).await.map_err(failed)?;
        outcome.extra_results = outcome.extra_results.saturating_add(extra);
    }
    Ok((columns, rows, documents, outcome))
}

/// Where one call cuts its cells: `cell` for any cell, `budget` for an S3 `cat`'s text.
#[derive(Clone, Copy)]
struct Cuts {
    cell: usize,
    budget: usize,
}

/// A collected result: its columns, rows, documents (on engines with them) and outcome.
type Collected = (
    Vec<ColumnInfo>,
    Vec<Vec<Value>>,
    Option<Vec<Value>>,
    Outcome,
);

/// Reads the script's later results to their end, keeping no rows, and counts those with
/// columns. An error fails the call on a best-effort session, or as a read-only violation or
/// escape, where what the batch wrote is unknown or refused; otherwise the database refused every
/// write, so counting stops and the first result stands.
async fn discard(
    script: &mut Script<'_>,
    enforcement: Option<ReadOnlyEnforcement>,
) -> Result<u32, ExecuteError> {
    let mut extra = 0_u32;
    while let Some(next) = script.next().await {
        let read = match next {
            Ok(pending) => read_to_end(pending).await,
            Err(e) => Err(e),
        };
        match read {
            Ok(counted) => extra = extra.saturating_add(counted),
            Err(e)
                if enforcement == Some(ReadOnlyEnforcement::BestEffort)
                    || matches!(
                        e,
                        ExecuteError::ReadOnlyViolation { .. } | ExecuteError::ReadOnlyEscaped
                    ) =>
            {
                return Err(e);
            }
            Err(_) => break,
        }
    }
    Ok(extra)
}

/// Runs one later statement to its end and answers how many results it counts for. No row is
/// kept and Drain sends no Attention, so the statement finishes as written.
async fn read_to_end(pending: Pending<'_>) -> Result<u32, ExecuteError> {
    let limits = {
        let mut l = Limits::default();
        l.max_rows = Some(0);
        l.on_truncate = OnTruncate::Drain;
        l
    };
    let mut stream = pending.execute(limits).await?;
    while stream.next_batch().await?.is_some() {}
    let has_columns = !stream.columns().is_empty();
    let inner = stream.outcome().map_or(0, |o| o.extra_results);
    Ok(u32::from(has_columns).saturating_add(inner))
}

/// How a finished (or failed) statement reads in the history.
pub(crate) fn history_outcome(ended: Result<&Outcome, &ToolError>) -> HistoryOutcome {
    match ended {
        Ok(o) => HistoryOutcome::Ok {
            rows: o.rows,
            truncated: o.truncated,
            rows_affected: o.rows_affected,
        },
        // A stop that may have saved a write is no plain cancel.
        Err(e) if e.code() == "cancelled" && !e.tells_doubt() => HistoryOutcome::Cancelled,
        Err(e) => HistoryOutcome::Failed {
            message: e.message().to_owned(),
        },
    }
}

/// The refusal of a script that is not exactly one statement, naming the `tool` called.
pub(crate) fn one_statement(tool: &str) -> ToolError {
    ToolError::new(
        "one_statement",
        format!("`{tool}` runs exactly one statement; send each statement in its own call"),
    )
}

/// The consumed capacity as the plain number a client reads, or none when core reported none.
pub(crate) fn capacity_json(c: Option<CapacityUnits>) -> Option<f64> {
    c.map(CapacityUnits::as_f64)
}

/// Whether a result is an S3 `cat`, whose content cell is the point of the call.
pub(crate) fn is_s3_cat(engine: Engine, names: &[&str]) -> bool {
    engine == Engine::S3 && names == ["content", "size", "truncated"]
}

/// A string, null, {"hex"}, or {"text"|"hex", "cut": true} past `cut` bytes of text or
/// characters of hex.
pub(crate) fn cell(c: CellRef<'_>, cut: usize) -> Result<Value, ToolError> {
    cut_cell(c, cut, cut)
}

/// As `cell`, but text stays whole up to `budget` bytes; bytes are cut at `cut` as any cell.
pub(crate) fn whole_cell(c: CellRef<'_>, budget: usize, cut: usize) -> Result<Value, ToolError> {
    cut_cell(c, budget, cut)
}

/// A cell with text cut at `text_cut` bytes on a char boundary and bytes at `hex_cut` hex.
fn cut_cell(c: CellRef<'_>, text_cut: usize, hex_cut: usize) -> Result<Value, ToolError> {
    Ok(match c {
        CellRef::Null => Value::Null,
        CellRef::Text(t) if t.len() <= text_cut => json!(t),
        CellRef::Text(t) => json!({"text": &t[..t.floor_char_boundary(text_cut)], "cut": true}),
        // Two hex characters per byte, so only the bytes that fit are encoded.
        CellRef::Bytes(b) if b.len() * 2 <= hex_cut => json!({"hex": hex(b)}),
        CellRef::Bytes(b) => json!({"hex": hex(&b[..hex_cut / 2]), "cut": true}),
        // Never null for a kind this server does not know; the call fails and still closes.
        _ => {
            return Err(ToolError::new(
                "internal",
                "a cell kind this server does not know".to_owned(),
            ));
        }
    })
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::ai_policy::{BYTE_BUDGET, CELL_CUT};
    use serde_json::json;

    fn cut() -> usize {
        usize::try_from(CELL_CUT).unwrap()
    }

    #[test]
    fn the_cut_follows_the_resolved_cell_cut_for_text_and_hex() {
        assert_eq!(
            cell(CellRef::Text(&"a".repeat(300)), 256).unwrap(),
            json!({"text": "a".repeat(256), "cut": true})
        );
        assert_eq!(
            cell(CellRef::Bytes(&[0xab; 200]), 256).unwrap(),
            json!({"hex": "ab".repeat(128), "cut": true})
        );
        assert_eq!(
            whole_cell(CellRef::Text(&"b".repeat(2000)), 1024, 256).unwrap(),
            json!({"text": "b".repeat(1024), "cut": true})
        );
        assert_eq!(
            whole_cell(CellRef::Bytes(&[1; 200]), 1024, 256).unwrap(),
            cell(CellRef::Bytes(&[1; 200]), 256).unwrap(),
            "bytes cut as any cell"
        );
    }

    #[test]
    fn a_whole_cell_keeps_text_to_the_byte_budget_but_cuts_bytes_like_any_cell() {
        let budget = usize::try_from(BYTE_BUDGET).unwrap();
        let long = "a".repeat(cut() * 4);
        assert_eq!(
            whole_cell(CellRef::Text(&long), budget, cut()).unwrap(),
            json!(long),
            "whole"
        );
        let over = "b".repeat(budget + 10);
        assert_eq!(
            whole_cell(CellRef::Text(&over), budget, cut()).unwrap(),
            json!({"text": "b".repeat(budget), "cut": true}),
            "cut at the budget"
        );
        let blob = vec![0xab; cut()];
        assert_eq!(
            whole_cell(CellRef::Bytes(&blob), budget, cut()).unwrap(),
            cell(CellRef::Bytes(&blob), cut()).unwrap(),
            "bytes cut as any cell"
        );
        assert_eq!(
            whole_cell(CellRef::Null, budget, cut()).unwrap(),
            json!(null),
            "null"
        );
    }

    #[test]
    fn only_an_s3_cat_result_keeps_its_content_whole() {
        let cat = ["content", "size", "truncated"];
        assert!(is_s3_cat(dbento_core::Engine::S3, &cat), "an S3 cat");
        assert!(
            !is_s3_cat(dbento_core::Engine::Sqlite, &cat),
            "another engine"
        );
        assert!(
            !is_s3_cat(dbento_core::Engine::S3, &cat[..2]),
            "another shape"
        );
        assert!(
            !is_s3_cat(dbento_core::Engine::S3, &["kind", "key", "size"]),
            "an ls"
        );
    }

    #[test]
    fn cells_are_strings_null_hex_or_cut_on_a_char_boundary() {
        assert_eq!(cell(CellRef::Null, cut()).unwrap(), json!(null));
        assert_eq!(cell(CellRef::Text("a"), cut()).unwrap(), json!("a"));
        assert_eq!(
            cell(CellRef::Bytes(&[0, 255]), cut()).unwrap(),
            json!({"hex": "00ff"})
        );
        let exact = "z".repeat(cut());
        assert_eq!(cell(CellRef::Text(&exact), cut()).unwrap(), json!(exact));
        let straddling = format!("{}é", "a".repeat(cut() - 1));
        assert_eq!(
            cell(CellRef::Text(&straddling), cut()).unwrap(),
            json!({"text": "a".repeat(cut() - 1), "cut": true})
        );
        let blob = vec![0xab; cut()];
        assert_eq!(
            cell(CellRef::Bytes(&blob), cut()).unwrap(),
            json!({"hex": "ab".repeat(cut() / 2), "cut": true})
        );
    }

    #[test]
    fn capacity_is_a_plain_number_or_absent() {
        use dbento_core::CapacityUnits;
        assert_eq!(
            capacity_json(Some(CapacityUnits::from_thousandths(2_500))),
            Some(2.5)
        );
        assert_eq!(capacity_json(None), None);
    }

    /// The fence's close-out can fail after the batch committed, and `execute` would run it again.
    #[test]
    fn a_refusal_that_leaves_a_doubt_tells_it_and_names_no_way_to_run_it_again() {
        let sql = "EXEC('INSERT dbo.t VALUES (1)')";
        let class = Class {
            writes: Writes::Unknown,
            can_persist: true,
        };
        let e = class.failure(&ExecuteError::read_only("no answer"), Engine::Mssql, sql);
        assert_eq!(e.code(), "read_only");
        assert!(
            e.message().contains("may have been saved"),
            "{}",
            e.message()
        );
        assert!(!e.message().contains("`execute` tool"), "{}", e.message());
        let fenced = Class {
            can_persist: false,
            ..class
        };
        let e = fenced.failure(&ExecuteError::read_only("no answer"), Engine::Mssql, sql);
        assert!(e.message().contains("`execute` tool"), "{}", e.message());
    }

    #[test]
    fn a_late_error_fails_a_good_result_only_where_it_leaves_doubt() {
        let refused = ExecuteError::read_only("no");
        let database = Some(ReadOnlyEnforcement::Database);
        let best = Some(ReadOnlyEnforcement::BestEffort);
        for engine in [Engine::Mysql, Engine::Mssql] {
            for level in [database, best] {
                for cut in [false, true] {
                    assert!(close_fails(&refused, engine, level, cut));
                    assert!(close_fails(
                        &ExecuteError::ReadOnlyEscaped,
                        engine,
                        level,
                        cut
                    ));
                }
            }
            assert!(!close_fails(
                &ExecuteError::SessionClosed,
                engine,
                database,
                false
            ));
            assert!(close_fails(
                &ExecuteError::SessionClosed,
                engine,
                best,
                false
            ));
        }
        // A cut severs the MySQL connection by design, so only its plain end is no news.
        assert!(!close_fails(
            &ExecuteError::SessionClosed,
            Engine::Mysql,
            best,
            true
        ));
        assert!(close_fails(
            &ExecuteError::WriteUnconfirmed,
            Engine::Mysql,
            best,
            true
        ));
        assert!(close_fails(
            &ExecuteError::SessionClosed,
            Engine::Mssql,
            best,
            true
        ));
    }
}
