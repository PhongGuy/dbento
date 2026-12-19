//! The `execute` tool: one write or DDL statement, run only after the user approves the call.

use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use dbento_core::{
    ApprovalRequest, ApprovalStore, ApprovalTarget, Claim, Classification, ExecuteError,
    HistoryEntry, HistorySource, Limits, Outcome, RunOutcome, RunTicket, Session, Writes,
    statement_count,
};
use rmcp::RoleServer;
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{RunClass, ToolError};
use crate::query::{history_outcome, one_statement};
use crate::server::{DbentoServer, Found};
use crate::session::{record, until_cancelled};
use crate::wait::wait_for_answer;

/// `execute` input.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExecuteArgs {
    /// The connection's name, as `list_connections` gives it.
    pub(crate) connection: String,
    /// Exactly one write or DDL statement in the connection's query language; an approval
    /// covers this exact text only.
    pub(crate) sql: String,
}

/// A claimed grant: the request it answered and the ticket its run's outcome is recorded with.
pub(crate) struct Grant {
    pub(crate) id: String,
    pub(crate) ticket: Option<RunTicket>,
}

/// `execute` output.
#[derive(Serialize)]
pub(crate) struct ExecuteResult {
    /// Rows the statement changed, or null when the engine does not say.
    rows_affected: Option<u64>,
    duration_ms: u64,
}

/// Refuses what can never be approved, then runs a granted call once, answers a denial once,
/// or files an approval request for the exact call and waits for the user's answer.
pub(crate) async fn run(
    server: &DbentoServer,
    args: ExecuteArgs,
    context: &RequestContext<RoleServer>,
) -> Result<ExecuteResult, ToolError> {
    let (arrival, arrival_wall) = (Instant::now(), SystemTime::now());
    let found = server.find(&args.connection).await?;
    if found.conn.read_only() {
        return Err(read_only_connection(&args.connection));
    }
    if statement_count(found.conn.engine(), &args.sql) != 1 {
        return Err(one_statement("execute"));
    }
    let classification = classify(server, &found, &args, context).await?;
    // SQLite calls `BEGIN` read-only, so transaction control is refused first.
    if classification.transaction_control {
        return Err(ToolError::new(
            "transaction_control",
            "`execute` runs one statement in its own transaction; transaction control is refused"
                .to_owned(),
        ));
    }
    if classification.writes == Writes::No {
        return Err(ToolError::new(
            "not_a_write",
            "the statement only reads; run it with the `query` tool".to_owned(),
        ));
    }
    let Some(dir) = server.approvals().map(PathBuf::from) else {
        return Err(unavailable("this server has no approvals folder"));
    };
    let target = ApprovalTarget::of(&found.conn);
    let display = target.display().to_owned();
    let request = ApprovalRequest::new(
        server.root(),
        &args.connection,
        target,
        &args.sql,
        classification.writes,
        classification.unguarded,
    );
    let id = request.id().to_owned();
    let wait = server.approval_wait();
    // The store's file operations block, so they run off the async runtime. A call with no
    // answer yet looks for a grant of the same call made while the connection pointed
    // elsewhere, so the AI learns why it must ask again; only that call and one that will
    // not wait file the request here, unflagged, since a waiting call files its own.
    let (first, folder) = (request.clone(), dir.clone());
    let ((claim, reason, ticket), changed) = tokio::task::spawn_blocking(move || {
        let store = ApprovalStore::open(&folder)?;
        let claimed = store.claim_run(first.id())?;
        let mut changed = None;
        if claimed.0 == Claim::None {
            changed = store.changed_grant(&first);
            if changed.is_some() || wait.is_zero() {
                store.request(&first)?;
            }
        }
        Ok::<_, dbento_core::ApprovalError>((claimed, changed))
    })
    .await
    .map_err(|_| unavailable("reading the approvals folder failed"))?
    .map_err(|e| unavailable(&e.to_string()))?;
    let name = &args.connection;
    if claim != Claim::None || changed.is_some() {
        server.reset_no_response(&id);
    }
    match (claim, changed) {
        (Claim::Granted, _) => {
            let grant = Grant { id, ticket };
            run_granted(server, &found, &args, context, grant).await
        }
        (Claim::Denied, _) => Err(denied(&id, reason)),
        (Claim::None, Some(old)) => Err(connection_changed(name, &old, &display, &id)),
        (Claim::None, None) if wait.is_zero() => Err(ToolError::new(
            "approval_required",
            format!(
                "ask the user to approve request {id} for connection {name:?} ({display}) in \
                 the Dbento app, then retry the identical call"
            ),
        )
        .with_request_id(&id)),
        (Claim::None, None) => {
            wait_for_answer(server, &args, context, dir, request, arrival, arrival_wall).await
        }
        // A claim this build does not know must not read as "ask again".
        _ => Err(unavailable("the approval store answered an unknown claim")),
    }
}

/// The `read_only_connection` refusal: `execute` never runs on a read-only connection.
pub(crate) fn read_only_connection(name: &str) -> ToolError {
    ToolError::new(
        "read_only_connection",
        format!("connection {name:?} is read-only; `execute` can never run on it"),
    )
}

/// The `connection_changed` answer: request `old` was approved for another target, so the
/// call was refiled as request `id` for the target the connection shows now, `display`.
pub(crate) fn connection_changed(name: &str, old: &str, display: &str, id: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "connection {name:?} changed (target or session settings) after request {old} was \
             approved, so it was not run; it now points at {display}; ask the user to approve \
             request {id} in the Dbento app, then retry the identical call"
        ),
    )
    .with_request_id(id)
}

/// The `denied` answer for request `id`, with the user's reason when they gave one.
pub(crate) fn denied(id: &str, reason: Option<String>) -> ToolError {
    let because = reason.as_ref().map_or(String::new(), |r| format!(": {r}"));
    ToolError::new(
        "denied",
        format!("the user denied request {id}{because}; do not retry it unchanged"),
    )
    .with_request_id(id)
    .with_reason(reason)
}

/// Runs the approved statement in a read-write session, records how the run ended on the
/// grant, and records it as MCP history. A failure says whether the grant is spent.
pub(crate) async fn run_granted(
    server: &DbentoServer,
    found: &Found,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    grant: Grant,
) -> Result<ExecuteResult, ToolError> {
    let Grant { id, ticket } = grant;
    let mut opened = match server.open_writable(found).await {
        Ok(opened) => opened,
        Err(e) => {
            record_run(server, ticket, RunOutcome::NotRun).await;
            return Err(e.into_not_run(&id));
        }
    };
    let started_at = SystemTime::now();
    let started = Instant::now();
    let engine = opened.session.engine();
    let cancel = opened.session.cancel_handle();
    let work = run_once(&mut opened.session, &args.sql);
    let ran = until_cancelled(context, &cancel, engine, work).await;
    let elapsed = started.elapsed();
    // A write's failed commit can surface only as close drains it, and then the call failed.
    let closed = opened.session.close().await;
    let ran = match (ran, closed) {
        (Ok(_), Err(e)) => Err(ToolError::from_execute_on(&e, engine)),
        (ran, _) => ran,
    };
    // A stop or a lost session may have committed, so only a definite end is recorded.
    let outcome = match &ran {
        Ok(_) => Some(RunOutcome::Ran),
        Err(e) if e.run_class() == Some(RunClass::Failed) => Some(RunOutcome::Failed),
        Err(_) => None,
    };
    if let Some(outcome) = outcome {
        record_run(server, ticket, outcome).await;
    }
    if let Some(path) = server.history_file() {
        let entry = HistoryEntry::new(
            started_at,
            &opened.dir,
            opened.conn.name(),
            &args.sql,
            elapsed,
            history_outcome(ran.as_ref()),
        )
        .with_source(HistorySource::Mcp);
        record(path, entry).await;
    }
    let ran = ran.map_err(|e| {
        e.with_note(&spent_note(&id, outcome.is_some()))
            .with_request_id(&id)
    })?;
    Ok(ExecuteResult {
        rows_affected: ran.rows_affected,
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    })
}

/// What a failed granted run adds to its answer: the grant is spent either way, and an
/// unknown outcome also asks the AI to check what landed before retrying.
fn spent_note(id: &str, known: bool) -> String {
    let spent = format!("; approval request {id} is spent");
    if known {
        spent
    } else {
        format!("{spent}; the write may or may not have committed, so check before retrying")
    }
}

/// Stores how a granted run ended, off the async runtime. Bookkeeping only: a failure goes
/// to stderr and never changes the answer.
async fn record_run(server: &DbentoServer, ticket: Option<RunTicket>, outcome: RunOutcome) {
    let (Some(ticket), Some(dir)) = (ticket, server.approvals().map(PathBuf::from)) else {
        return;
    };
    let recorded = tokio::task::spawn_blocking(move || {
        ApprovalStore::open(&dir)?.record_run(&ticket, outcome)
    })
    .await;
    match recorded {
        Ok(Ok(())) => {}
        Ok(Err(e)) => eprintln!("dbento mcp: recording an approved call's outcome failed: {e}"),
        Err(_) => eprintln!("dbento mcp: recording an approved call's outcome failed"),
    }
}

/// Executes the script's only statement, dropping any rows it returns.
async fn run_once(session: &mut Session, sql: &str) -> Result<Outcome, ToolError> {
    let engine = session.engine();
    let failed = |e: ExecuteError| ToolError::from_execute_on(&e, engine);
    let mut script = session.script(sql);
    let pending = match script.next().await {
        None => return Err(one_statement("execute")),
        Some(p) => p.map_err(failed)?,
    };
    let mut stream = pending.execute(Limits::default()).await.map_err(failed)?;
    while stream.next_batch().await.map_err(failed)?.is_some() {}
    stream
        .outcome()
        .cloned()
        .ok_or_else(|| ToolError::new("internal", "the result ended without an outcome".to_owned()))
}

/// Prepares the statement in a forced read-only session for its classification only.
async fn classify(
    server: &DbentoServer,
    found: &Found,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
) -> Result<Classification, ToolError> {
    let mut opened = server.open(found).await?;
    let engine = opened.session.engine();
    let cancel = opened.session.cancel_handle();
    let work = async {
        let mut script = opened.session.script(&args.sql);
        match script.next().await {
            None => Err(one_statement("execute")),
            Some(Err(e)) => Err(ToolError::from_execute(&e)),
            Some(Ok(pending)) => {
                let classification = pending.classification().clone();
                pending.skip();
                Ok(classification)
            }
        }
    };
    let classified = until_cancelled(context, &cancel, engine, work).await;
    // A skipped statement leaves nothing for close to report.
    let _ = opened.session.close().await;
    classified
}

/// The `approvals_unavailable` answer. Its message is fixed, so no local path reaches the
/// client; `detail` goes to stderr for the user.
pub(crate) fn unavailable(detail: &str) -> ToolError {
    eprintln!("dbento mcp: approvals are unavailable: {detail}");
    ToolError::new(
        "approvals_unavailable",
        "approvals are unavailable; the Dbento state folder cannot be used".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::spent_note;

    #[test]
    fn every_failed_granted_run_says_the_approval_is_spent() {
        assert_eq!(spent_note("abc", true), "; approval request abc is spent");
        let unknown = spent_note("abc", false);
        assert!(
            unknown.starts_with("; approval request abc is spent; "),
            "{unknown}"
        );
        assert!(unknown.contains("check before retrying"), "{unknown}");
    }
}
