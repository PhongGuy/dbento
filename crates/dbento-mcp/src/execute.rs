//! The `execute` tool: one write or DDL statement, run only after the user approves the call.

use std::path::PathBuf;
use std::time::{Instant, SystemTime};

use dbento_core::{
    ApprovalRequest, ApprovalStore, Classification, Engine, ExecuteError, HistoryEntry,
    HistoryOutcome, HistorySource, Limits, Outcome, ReadOnlyEnforcement, RunOutcome, RunTicket,
    Session, SessionReached, Writes, ends_with_session, makes_only_temporary, statement_count,
};
use rmcp::RoleServer;
use rmcp::service::RequestContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::ApprovedStep;
use crate::claim::{
    Asked, Claimed, Denial, claim_now, filed_target, reached_approved, still_claimed, store_failed,
    with_store,
};
use crate::error::{RunClass, ToolError};
use crate::query::{history_outcome, one_statement};
use crate::server::{DbentoServer, Found};
use crate::session::{record, until_answered, until_cancelled};
use crate::wait::{Notes, Span, wait_for_answer};

/// `execute` input.
#[derive(Deserialize, JsonSchema)]
pub(crate) struct ExecuteArgs {
    /// The connection's name, as `list_connections` gives it.
    pub(crate) connection: String,
    /// Exactly one write or DDL statement in the connection's query language; an approval
    /// covers this exact text only.
    pub(crate) sql: String,
}

/// A claimed grant: the request it answered, whose target is the only one the run may reach, and
/// the ticket its run's outcome is recorded with.
pub(crate) struct Grant {
    pub(crate) id: String,
    pub(crate) ticket: Option<RunTicket>,
    pub(crate) approved: Box<ApprovalRequest>,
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
    let Classified {
        classification,
        read_only_token,
        reached,
    } = classify(server, &found, &args, context).await?;
    // SQLite calls `BEGIN` read-only, so transaction control is refused first.
    if classification.transaction_control {
        return Err(ToolError::new(
            "transaction_control",
            "`execute` runs one statement in its own transaction; transaction control is refused"
                .to_owned(),
        ));
    }
    // Each call has a session of its own, so nobody is asked to approve what ends with it.
    if let Some(keyword) = ends_with_session(found.conn.engine(), &args.sql) {
        return Err(ToolError::new(
            "not_a_write",
            format!(
                "{keyword} is not available through MCP; the user can run it in the Dbento app"
            ),
        ));
    }
    if let Some(what) = makes_only_temporary(found.conn.engine(), &args.sql) {
        return Err(only_temporary(found.conn.engine(), what));
    }
    if classification.writes == Writes::No {
        return Err(not_a_write());
    }
    // Refused before the store is touched: an approved run could never succeed, and an
    // existing grant stays for a token that can write.
    if read_only_token {
        return Err(self::read_only_token(&args.connection));
    }
    let Some(dir) = server.approvals().map(PathBuf::from) else {
        return Err(unavailable("this server has no approvals folder"));
    };
    // The user is asked about what this call's own session reached, not what is there by now.
    let conn = found.conn.clone();
    let target = with_store(&dir, move |store| filed_target(store, &conn, &reached)).await?;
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
    let asked = Asked {
        request,
        engine: found.conn.engine(),
    };
    let wait = server.approval_wait();
    // A call with no answer yet looks for a grant of the same call made while the connection
    // pointed elsewhere, so the AI learns why it must ask again; only that call and one that
    // will not wait file the request here, unflagged, since a waiting call files its own.
    let (first, claimant, ct) = (asked.clone(), server.clone(), context.ct.clone());
    let (claimed, changed) = with_store(&dir, move |store| {
        let claimed = claim_now(&claimant, store, &first, None, || ct.is_cancelled())?;
        let mut changed = None;
        if matches!(claimed, Claimed::Unanswered) {
            changed = store.changed_grant(&first.request);
            if changed.is_some() || wait.is_zero() {
                store
                    .request(&first.request)
                    .map_err(|e| store_failed(&e))?;
            }
        }
        Ok((claimed, changed))
    })
    .await?;
    let name = &args.connection;
    if changed.is_some() {
        server.reset_no_response(&id);
    }
    match (claimed, changed) {
        (Claimed::Run(found, grant), _) => {
            let mut notes = Notes::new(context, arrival, wait, server.approval_progress());
            run_granted(server, &found, &args, context, &mut notes, grant).await
        }
        (Claimed::Denied(denial), _) => Err(denied(&id, denial)),
        (Claimed::Late | Claimed::Cancelled, _) => Err(ToolError::new(
            "cancelled",
            format!(
                "cancelled before any approval of request {id} was used; this call ran nothing"
            ),
        )
        .with_request_id(&id)),
        (Claimed::Unanswered, Some(old)) => Err(connection_changed(name, &old, &display, &id)),
        (Claimed::Unanswered, None) if wait.is_zero() => Err(ToolError::new(
            "approval_required",
            format!(
                "ask the user to approve request {id} for connection {name:?} ({display}) in \
                 the Dbento app, then retry the identical call"
            ),
        )
        .with_request_id(&id)),
        (Claimed::Unanswered, None) => {
            wait_for_answer(server, &args, context, dir, asked, arrival, arrival_wall).await
        }
    }
}

/// The refusal of a statement read as a read. `query` refuses some of these too, so the answer
/// says when to stop instead of sending the client from one tool to the other.
fn not_a_write() -> ToolError {
    ToolError::new(
        "not_a_write",
        "Dbento reads this as a read; run it with `query`. If `query` refuses it too, this server \
         cannot run it."
            .to_owned(),
    )
}

/// The refusal of a statement that makes only `what`, a temporary object, with a way to go on.
/// On libSQL it does not point to the app, since the server refuses most temporary objects itself.
fn only_temporary(engine: Engine, what: &str) -> ToolError {
    let instead = if what.contains(" TABLE") {
        " To use rows in one statement, put them in a CTE (`WITH ...`) or a subquery; to keep them, \
         create a real table with `execute`."
    } else if engine == Engine::Libsql {
        ""
    } else {
        " The user can run it in the Dbento app."
    };
    ToolError::new(
        "not_a_write",
        format!(
            "{what} makes only a temporary object, and each `execute` call has a session of its \
             own, so it would be gone when the call ends. Nobody was asked and nothing \
             ran.{instead}"
        ),
    )
}

/// The `read_only_connection` refusal: `execute` never runs on a read-only connection.
pub(crate) fn read_only_connection(name: &str) -> ToolError {
    ToolError::new(
        "read_only_connection",
        format!("connection {name:?} is read-only; `execute` can never run on it"),
    )
}

/// The refusal of a connection whose own token is read-only, whatever the user approves.
fn read_only_token(name: &str) -> ToolError {
    ToolError::new(
        "read_only_connection",
        format!(
            "the auth token of connection {name:?} is read-only; `execute` can never run with it"
        ),
    )
}

/// Whether the token `session` signed in with refuses every write. Only libSQL's level tells what
/// the token itself allows, also in a session asked to be read-only.
fn token_refuses_writes(session: &Session) -> bool {
    session.engine() == Engine::Libsql
        && session.read_only_enforcement() == Some(ReadOnlyEnforcement::Database)
}

/// Asks the server, in a forced read-only session, whether the token `found` has now may write.
/// Does nothing on engines other than libSQL.
pub(crate) async fn check_token(server: &DbentoServer, found: &Found) -> Result<(), ToolError> {
    if found.conn.engine() != Engine::Libsql {
        return Ok(());
    }
    let opened = server.open(found).await?;
    let refuses = token_refuses_writes(&opened.session);
    // Nothing ran on it, so close has nothing to report.
    let _ = opened.session.close().await;
    if refuses {
        return Err(read_only_token(found.conn.name()));
    }
    Ok(())
}

/// The `connection_changed` answer: request `old` was approved for another target, so the
/// call was refiled as request `id` for the target the connection shows now, `display`.
pub(crate) fn connection_changed(name: &str, old: &str, display: &str, id: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "connection {name:?} changed (target, session or AI settings, or what it points at) \
             after request {old} was approved, so it was not run; it now points at {display}; ask \
             the user to approve request {id} in the Dbento app, then retry the identical call"
        ),
    )
    .with_request_id(id)
}

/// The user's `reason` for a denial, as it follows the words that tell of the denial.
pub(crate) fn reason_text(reason: Option<&str>) -> String {
    reason.map_or(String::new(), |r| format!(": {r}"))
}

/// The `denied` answer for request `id`, with the user's reason when they gave one and the doubt
/// that an approval before the denial leaves.
pub(crate) fn denied(id: &str, denial: Denial) -> ToolError {
    let Denial { reason, maybe_ran } = denial;
    let because = reason_text(reason.as_deref());
    let doubt = if maybe_ran {
        ". This call ran nothing, but an identical call was approved before that denial and may \
         have run the statement: check the data."
    } else {
        ""
    };
    ToolError::new(
        "denied",
        format!("the user denied request {id}{because}; do not retry it unchanged{doubt}"),
    )
    .with_request_id(id)
    .with_reason(reason)
}

/// How a granted run ended: its answer, its history entry, and what its approval records, which
/// is nothing while the fate of the write is unknown.
struct Ended {
    ran: Result<Outcome, ToolError>,
    history: HistoryOutcome,
    recorded: Option<RunOutcome>,
}

/// Settles a run of `sql` on `engine` from what the work answered (`None` when it never did)
/// and what closing the session said.
fn ended(
    engine: Engine,
    sql: &str,
    answered: Option<Result<Outcome, ToolError>>,
    closed: Result<(), ExecuteError>,
) -> Ended {
    let on = |e: &ExecuteError| ToolError::from_write(e, engine, sql);
    let ran = match (answered, closed) {
        (Some(Ok(o)), Ok(())) => Ok(o),
        // A write's failed commit can surface only as close drains it, and then the call failed.
        (Some(Ok(_)) | None, Err(e)) => Err(on(&e)),
        (None, Ok(())) => Err(on(&ExecuteError::WriteUnconfirmed)),
        (Some(Err(run)), Ok(())) => Err(run),
        (Some(Err(run)), Err(e)) => Err(joined(run, on(&e), e.write_unconfirmed())),
    };
    let ran = ran.map_err(ToolError::telling_doubt);
    let history = match &ran {
        // A stop that may have saved the write is no plain cancel.
        Err(e) if e.tells_doubt() => HistoryOutcome::Failed {
            message: e.message().to_owned(),
        },
        _ => history_outcome(ran.as_ref()),
    };
    let recorded = match &ran {
        Ok(_) => Some(RunOutcome::Ran),
        Err(e) => e.run_class().map(|class| match class {
            RunClass::Failed => RunOutcome::Failed,
            RunClass::NotSent => RunOutcome::NotRun,
            RunClass::Ran => RunOutcome::Ran,
        }),
    };
    Ended {
        ran,
        history,
        recorded,
    }
}

/// Settles a run whose statement never left for the database, so nothing ran, whatever stopped it.
/// The client hears `not_run` with the failure's own words, or `cancelled` when it `gave_up`; the
/// history keeps the failure as it was.
fn unsent(answered: Option<Result<Outcome, ToolError>>, gave_up: bool, id: &str) -> Ended {
    let recorded = Some(RunOutcome::NotRun);
    let failure = match answered {
        Some(Err(e)) if !(gave_up && e.stopped()) => Some(e),
        _ => None,
    };
    let (e, history) = match failure {
        Some(e) => {
            let history = history_outcome(Err(&e));
            (e.into_not_run(id), history)
        }
        None => (
            spent(ToolError::not_sent(), id, recorded),
            HistoryOutcome::Cancelled,
        ),
    };
    Ended {
        ran: Err(e),
        history,
        recorded,
    }
}

/// The one answer for a run that failed and a close that failed after it. Close knows better when
/// it cannot tell what became of the write (`unconfirmed`), or saw a write fail that the run only
/// stopped or left unproven; the run's own message then follows, unless it was a stop or told a
/// doubt that close settled.
fn joined(run: ToolError, closed: ToolError, unconfirmed: bool) -> ToolError {
    let failed = closed.run_class() == Some(RunClass::Failed);
    let better = (unconfirmed && !run.tells_doubt())
        || (failed && (run.stopped() || run.run_class().is_none()));
    if run.run_class() == Some(RunClass::NotSent) || !better {
        return run;
    }
    if run.stopped() || run.tells_doubt() {
        return closed;
    }
    closed.with_note(&format!("; {}", run.message()))
}

/// Runs the approved statement in a read-write session, records how the run ended on the
/// grant, and records it as MCP history, with `notes` telling the client that it runs. A failure
/// says whether the grant is spent.
pub(crate) async fn run_granted(
    server: &DbentoServer,
    found: &Found,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    notes: &mut Notes<'_>,
    grant: Grant,
) -> Result<ExecuteResult, ToolError> {
    let text = format!("running the statement approved as request {}", grant.id);
    // Boxed, since the future of a run is large and every layer around it would copy it.
    let run = Box::pin(run_and_record(server, found, args, context, grant));
    notes.during(&text, Span::Run, run).await
}

async fn run_and_record(
    server: &DbentoServer,
    found: &Found,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    grant: Grant,
) -> Result<ExecuteResult, ToolError> {
    let Grant {
        id,
        ticket,
        approved,
    } = grant;
    server.at_step(ApprovedStep::Claimed);
    let mut opened = match server.open_writable(found).await {
        Ok(opened) => opened,
        Err(e) => {
            record_run(server, ticket, RunOutcome::NotRun).await;
            return Err(e.into_not_run(&id));
        }
    };
    // The token is read at each connect, so this session's may differ from the one last checked.
    if token_refuses_writes(&opened.session) {
        let _ = opened.session.close().await;
        record_run(server, ticket, RunOutcome::NotRun).await;
        return Err(read_only_token(&args.connection).into_not_run(&id));
    }
    // Checked before anything is prepared: this very session must be on what the user approved.
    let reached = opened.session.reached();
    if let Err(e) = reached_approved(server, &found.conn, &approved, reached).await {
        let _ = opened.session.close().await;
        record_run(server, ticket, RunOutcome::NotRun).await;
        return Err(e);
    }
    server.at_step(ApprovedStep::Opened);
    let started_at = SystemTime::now();
    let started = Instant::now();
    let engine = opened.session.engine();
    let cancel = opened.session.cancel_handle();
    // Opening the session and preparing the statement took time in which the workspace can have
    // changed, so the connection is checked again as the last step before the send.
    let mut changed = None;
    let check = async {
        changed = still_claimed(server, &approved, engine).await.err();
        changed.is_none()
    };
    let mut sent = false;
    let work = run_once(&mut opened.session, &args.sql, &mut sent, check, || {
        context.ct.is_cancelled()
    });
    // The work borrows the session, so it is over or dropped by the time close runs.
    let answered = until_answered(context, &cancel, work).await;
    if let Some(e) = changed {
        let _ = opened.session.close().await;
        record_run(server, ticket, RunOutcome::NotRun).await;
        return Err(e.into_not_run(&id));
    }
    let elapsed = started.elapsed();
    let gave_up = context.ct.is_cancelled();
    let closed = opened.session.close().await;
    let Ended {
        ran,
        history,
        recorded,
    } = if sent {
        let mut end = ended(engine, &args.sql, answered, closed);
        end.ran = end.ran.map_err(|e| spent(e, &id, end.recorded));
        end
    } else {
        // Close has nothing to add about a statement that never went out.
        unsent(answered, gave_up, &id)
    };
    if let Some(outcome) = recorded {
        record_run(server, ticket, outcome).await;
    }
    if let Some(path) = server.history_file() {
        let entry = HistoryEntry::new(
            started_at,
            &opened.dir,
            opened.conn.name(),
            &args.sql,
            elapsed,
            history,
        )
        .with_source(HistorySource::Mcp);
        record(path, entry).await;
    }
    let ran = ran?;
    Ok(ExecuteResult {
        rows_affected: ran.rows_affected,
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    })
}

/// The answer of a failed run that used up request `id`, whose outcome was `recorded` if known.
fn spent(e: ToolError, id: &str, recorded: Option<RunOutcome>) -> ToolError {
    let warn = recorded.is_none() && !e.tells_doubt();
    e.with_note(&spent_note(id, warn)).with_request_id(id)
}

/// What a failed granted run adds to its answer: the grant is spent either way, and `warn` asks
/// the AI to check what landed, for an unknown outcome whose error does not say so itself.
fn spent_note(id: &str, warn: bool) -> String {
    let spent = format!("; approval request {id} is spent");
    if warn {
        format!("{spent}; the write may or may not have committed, so check before retrying")
    } else {
        spent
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

/// Executes the script's only statement, dropping any rows it returns; `not_sent` when, once the
/// statement was prepared, `may_run` answered false or the request was already `cancelled`. `sent`
/// turns true just before the statement goes out, and can be read once this is over or dropped:
/// while it is false, nothing ran.
async fn run_once(
    session: &mut Session,
    sql: &str,
    sent: &mut bool,
    may_run: impl Future<Output = bool>,
    cancelled: impl Fn() -> bool,
) -> Result<Outcome, ToolError> {
    let engine = session.engine();
    let failed = |e: ExecuteError| ToolError::from_write(&e, engine, sql);
    let mut script = session.script(sql);
    let pending = match script.next().await {
        None => return Err(one_statement("execute")),
        // In the plain words: an engine's own add what a stopped run may have kept.
        Some(p) => p.map_err(|e| ToolError::from_execute(&e))?,
    };
    // SQLite aims a cancel at the latest prepared statement, so one fired during the prepare has
    // missed this one. Nothing may be awaited between this check and the send.
    if !may_run.await || cancelled() {
        pending.skip();
        return Err(ToolError::not_sent());
    }
    *sent = true;
    let mut stream = pending.execute(Limits::default()).await.map_err(failed)?;
    while stream.next_batch().await.map_err(failed)?.is_some() {}
    stream
        .outcome()
        .cloned()
        .ok_or_else(|| ToolError::new("internal", "the result ended without an outcome".to_owned()))
}

/// What `classify` learned without running anything.
struct Classified {
    classification: Classification,
    /// The connection's own token refuses every write, whatever the user approves.
    read_only_token: bool,
    /// What the session that prepared the statement was connected to.
    reached: SessionReached,
}

/// Prepares the statement in a forced read-only session, for its classification and whether the
/// connection's token is itself read-only.
async fn classify(
    server: &DbentoServer,
    found: &Found,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
) -> Result<Classified, ToolError> {
    let mut opened = server.open(found).await?;
    let engine = opened.session.engine();
    let read_only_token = token_refuses_writes(&opened.session);
    let reached = opened.session.reached();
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
    classified.map(|classification| Classified {
        classification,
        read_only_token,
        reached,
    })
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use dbento_core::{MemoryEnvTargets, MemoryStore};

    use super::*;
    use crate::McpOptions;
    use crate::session::{Opened, STOP_WAIT, answered_within};

    /// One run's end, and what must be answered and recorded for it.
    struct Case {
        name: &'static str,
        engine: Engine,
        answered: Option<Result<Outcome, ToolError>>,
        closed: Result<(), ExecuteError>,
        /// The answer's code; `ok` for a success.
        code: &'static str,
        history: History,
        recorded: Option<RunOutcome>,
    }

    enum History {
        Ok,
        Cancelled,
        /// A failure whose message contains the text, and says it is unsure or does not.
        Failed(&'static str, bool),
    }

    const INSERT: &str = "INSERT INTO t VALUES (1)";

    fn check(case: Case) {
        let name = format!("{} on {:?}", case.name, case.engine);
        let end = ended(case.engine, INSERT, case.answered, case.closed);
        let code = end.ran.as_ref().map_or_else(ToolError::code, |_| "ok");
        assert_eq!(code, case.code, "{name}");
        assert_eq!(end.recorded, case.recorded, "{name}");
        match (case.history, end.history) {
            (
                History::Ok,
                HistoryOutcome::Ok {
                    rows_affected: Some(3),
                    ..
                },
            )
            | (History::Cancelled, HistoryOutcome::Cancelled) => {}
            (History::Failed(text, unsure), HistoryOutcome::Failed { message }) => {
                assert!(message.contains(text), "{name}: {message}");
                assert_eq!(
                    message.contains("may or may not"),
                    unsure,
                    "{name}: {message}"
                );
            }
            (_, got) => panic!("{name}: {got:?}"),
        }
    }

    fn three_rows() -> Outcome {
        let mut o = Outcome::complete(0);
        o.rows_affected = Some(3);
        o
    }

    fn duplicate() -> ExecuteError {
        ExecuteError::database("23505", "duplicate key")
    }

    #[test]
    fn a_run_that_answered_is_recorded_as_it_answered() {
        for engine in [Engine::Postgres, Engine::Mysql] {
            let refused = (engine == Engine::Postgres).then_some(RunOutcome::Failed);
            let case = |name, answered, closed, code, history, recorded| Case {
                name,
                engine,
                answered: Some(answered),
                closed,
                code,
                history,
                recorded,
            };
            let on = |e: &ExecuteError| ToolError::from_write(e, engine, INSERT);
            check(case(
                "not sent",
                Err(ToolError::not_sent()),
                Ok(()),
                "cancelled",
                History::Cancelled,
                Some(RunOutcome::NotRun),
            ));
            check(case(
                "ran",
                Ok(three_rows()),
                Ok(()),
                "ok",
                History::Ok,
                Some(RunOutcome::Ran),
            ));
            check(case(
                "ran, then its commit failed",
                Ok(three_rows()),
                Err(duplicate()),
                "database",
                History::Failed("duplicate key", false),
                refused,
            ));
            check(case(
                "refused",
                Err(on(&duplicate())),
                Ok(()),
                "database",
                History::Failed("duplicate key", false),
                refused,
            ));
            check(case(
                "refused, then a lost close",
                Err(on(&duplicate())),
                Err(ExecuteError::SessionClosed),
                "database",
                History::Failed("duplicate key", false),
                refused,
            ));
            check(case(
                "timed out",
                Err(on(&ExecuteError::Timeout)),
                Ok(()),
                "timeout",
                History::Failed("timed out", engine == Engine::Mysql),
                refused,
            ));
        }
    }

    #[test]
    fn a_stop_reads_as_cancelled_only_where_it_saves_nothing() {
        for (engine, sure) in [
            (Engine::Postgres, true),
            (Engine::Sqlite, true),
            (Engine::Duckdb, false),
            (Engine::Mysql, false),
            (Engine::Mssql, false),
            (Engine::Mongodb, false),
            (Engine::Surrealdb, false),
            (Engine::Redis, false),
            (Engine::Dynamodb, false),
            (Engine::S3, false),
            (Engine::Libsql, false),
        ] {
            let stopped = || ToolError::from_write(&ExecuteError::Cancelled, engine, INSERT);
            // A close that adds nothing about the write leaves the stop's own words.
            for closed in [Ok(()), Err(ExecuteError::SessionClosed)] {
                check(Case {
                    name: "stopped",
                    engine,
                    answered: Some(Err(stopped())),
                    closed,
                    code: "cancelled",
                    history: if sure {
                        History::Cancelled
                    } else if engine == Engine::Libsql {
                        // Its own text already says the write may stand.
                        History::Failed("may already have finished", false)
                    } else if engine == Engine::Mssql {
                        History::Failed("may have kept what they wrote", false)
                    } else {
                        History::Failed("cancelled", true)
                    },
                    recorded: sure.then_some(RunOutcome::Failed),
                });
            }
            check(Case {
                name: "stopped, and close cannot confirm",
                engine,
                answered: Some(Err(stopped())),
                closed: Err(ExecuteError::WriteUnconfirmed),
                code: "session_closed",
                history: History::Failed("check the data", true),
                recorded: None,
            });
        }
    }

    #[test]
    fn a_stopped_call_may_have_kept_what_its_procedure_committed() {
        let engine = Engine::Postgres;
        let stopped = || ToolError::from_write(&ExecuteError::Cancelled, engine, "CALL p()");
        for (answered, closed) in [
            (Some(Err(stopped())), Ok(())),
            (None, Err(ExecuteError::Cancelled)),
        ] {
            let end = ended(engine, "CALL p()", answered, closed);
            assert_eq!(end.ran.unwrap_err().code(), "cancelled");
            assert_eq!(end.recorded, None);
            let HistoryOutcome::Failed { message } = end.history else {
                panic!("{:?}", end.history);
            };
            assert!(
                message.contains("may or may not have committed"),
                "{message}"
            );
        }
        // A stop that beat the send still ran nothing.
        let end = ended(engine, "CALL p()", Some(Err(ToolError::not_sent())), Ok(()));
        assert!(matches!(end.history, HistoryOutcome::Cancelled));
        assert_eq!(end.recorded, Some(RunOutcome::NotRun));
    }

    #[test]
    fn a_lost_answer_leaves_the_grant_unknown_and_warns_once() {
        for (open, code) in [(false, "session_closed"), (true, "database")] {
            let lost = || ExecuteError::answer_lost("broken pipe", open);
            for engine in [Engine::Redis, Engine::Surrealdb, Engine::Dynamodb] {
                let on = |e: &ExecuteError| ToolError::from_write(e, engine, INSERT);
                for (name, answered, closed) in [
                    ("lost", Some(Err(on(&lost()))), Ok(())),
                    ("no answer, lost at close", None, Err(lost())),
                    (
                        "stopped, lost at close",
                        Some(Err(on(&ExecuteError::Cancelled))),
                        Err(lost()),
                    ),
                ] {
                    let end = ended(engine, INSERT, answered, closed);
                    let Err(e) = &end.ran else {
                        panic!("{name}: reads as a success");
                    };
                    assert_eq!(e.code(), code, "{name}");
                    assert_eq!(end.recorded, None, "{name}");
                    let HistoryOutcome::Failed { message } = &end.history else {
                        panic!("{name}: {:?}", end.history);
                    };
                    assert!(message.contains("broken pipe"), "{name}: {message}");
                    let warnings = message.matches("may or may not").count();
                    assert_eq!(warnings, 1, "{name}: {message}");
                }
            }
        }
    }

    /// What the client reads of a granted run that failed.
    fn answer(
        engine: Engine,
        sql: &str,
        run: Option<&ExecuteError>,
        closed: Option<ExecuteError>,
    ) -> (String, Option<RunOutcome>) {
        let run = run.map(|e| Err(ToolError::from_write(e, engine, sql)));
        let end = ended(engine, sql, run, closed.map_or(Ok(()), Err));
        let e = spent(end.ran.unwrap_err(), "abc", end.recorded);
        (e.message().to_owned(), end.recorded)
    }

    #[test]
    fn an_answer_of_unknown_outcome_asks_for_a_check_exactly_once() {
        let unconfirmed: [fn() -> ExecuteError; 3] = [
            || ExecuteError::WriteUnconfirmed,
            || ExecuteError::answer_lost("broken pipe", false),
            || ExecuteError::answer_lost("broken pipe", true),
        ];
        for engine in [
            Engine::Postgres,
            Engine::Sqlite,
            Engine::Duckdb,
            Engine::Mysql,
            Engine::Mssql,
            Engine::Mongodb,
            Engine::Surrealdb,
            Engine::Redis,
            Engine::Dynamodb,
            Engine::S3,
            Engine::Libsql,
        ] {
            let once = |name: &str, run: Option<&ExecuteError>, closed| {
                let (text, recorded) = answer(engine, INSERT, run, closed);
                assert!(text.contains("request abc is spent"), "{text}");
                let known = usize::from(recorded.is_none());
                let checks =
                    text.matches("check the data").count() + text.matches("check before").count();
                assert_eq!(checks, known, "{engine:?} {name}: {text}");
                let doubts = text.matches("may or may not").count();
                assert!(doubts <= known, "{engine:?} {name}: {text}");
            };
            for lost in unconfirmed {
                once("lost", Some(&lost()), None);
                once("no answer", None, Some(lost()));
                for run in [
                    ExecuteError::Cancelled,
                    ExecuteError::Timeout,
                    ExecuteError::unreadable("not UTF-8", false),
                    ExecuteError::unreadable("not UTF-8", true),
                    ExecuteError::database("1", "refused"),
                    lost(),
                ] {
                    once("lost at close", Some(&run), Some(lost()));
                }
                once("lost, then refused", Some(&lost()), Some(duplicate()));
            }
            once("no answer and a quiet close", None, None);
            for run in [
                ExecuteError::Cancelled,
                ExecuteError::Timeout,
                ExecuteError::StoppedAtDrainCap,
                ExecuteError::unreadable("not UTF-8", false),
                ExecuteError::unreadable("not UTF-8", true),
                ExecuteError::database("1", "refused"),
                ExecuteError::SessionClosed,
            ] {
                once("failed", Some(&run), None);
            }
        }
    }

    #[test]
    fn an_error_after_a_statement_may_have_committed_proves_no_failure() {
        let raised = || ExecuteError::database("P0001", "stopped half way");
        for (sql, unsure) in [("CALL p()", true), (INSERT, false), ("GRANT a TO b", false)] {
            for (run, closed) in [(Some(raised()), None), (None, Some(raised()))] {
                let (text, recorded) = answer(Engine::Postgres, sql, run.as_ref(), closed);
                assert!(text.starts_with("stopped half way; "), "{text}");
                assert_eq!(
                    text.matches("may or may not").count(),
                    usize::from(unsure),
                    "{text}"
                );
                assert_eq!(recorded, (!unsure).then_some(RunOutcome::Failed), "{sql}");
            }
        }
    }

    #[test]
    fn a_stop_at_the_drain_cap_is_a_failure_only_where_it_undid_the_write() {
        let cap = || ExecuteError::StoppedAtDrainCap;
        for (engine, sql, recorded) in [
            (Engine::Postgres, INSERT, Some(RunOutcome::Failed)),
            (Engine::Sqlite, INSERT, Some(RunOutcome::Failed)),
            (Engine::Postgres, "CALL p()", None),
            (Engine::Duckdb, INSERT, None),
            (Engine::Mysql, INSERT, None),
        ] {
            for (run, closed) in [(Some(cap()), None), (None, Some(cap()))] {
                let (text, got) = answer(engine, sql, run.as_ref(), closed);
                assert_eq!(got, recorded, "{engine:?} {sql}: {text}");
                let checks = text.matches("check before").count();
                assert_eq!(checks, usize::from(recorded.is_none()), "{text}");
                let undone = text.contains("any writes it made were rolled back");
                assert_eq!(undone, recorded.is_some(), "{text}");
            }
        }
    }

    #[test]
    fn a_definite_failure_at_close_beats_the_stop() {
        check(Case {
            name: "stopped, and close was refused",
            engine: Engine::Postgres,
            answered: Some(Err(ToolError::from_write(
                &ExecuteError::Cancelled,
                Engine::Postgres,
                INSERT,
            ))),
            closed: Err(duplicate()),
            code: "database",
            history: History::Failed("duplicate key", false),
            recorded: Some(RunOutcome::Failed),
        });
    }

    #[test]
    fn a_run_that_never_answered_is_recorded_as_its_close_says() {
        for engine in [Engine::Postgres, Engine::Mysql] {
            let case = |closed, code, history, recorded| Case {
                name: "no answer",
                engine,
                answered: None,
                closed,
                code,
                history,
                recorded,
            };
            check(case(
                Ok(()),
                "session_closed",
                History::Failed("check the data", true),
                None,
            ));
            check(case(
                Err(ExecuteError::WriteUnconfirmed),
                "session_closed",
                History::Failed("check the data", true),
                None,
            ));
            check(case(
                Err(duplicate()),
                "database",
                History::Failed("duplicate key", false),
                (engine == Engine::Postgres).then_some(RunOutcome::Failed),
            ));
            // The database's own word that it stopped the write, wherever it was heard.
            let (history, recorded) = match engine {
                Engine::Postgres => (History::Cancelled, Some(RunOutcome::Failed)),
                _ => (History::Failed("cancelled", true), None),
            };
            check(case(
                Err(ExecuteError::Cancelled),
                "cancelled",
                history,
                recorded,
            ));
        }
    }

    #[test]
    fn an_unreadable_value_leaves_the_write_unknown_unless_the_engine_or_close_proves_it() {
        const UNREAD: &str = "cannot read the result: not UTF-8";
        let run = |applied, closed| {
            let engine = Engine::Postgres;
            let e = ExecuteError::unreadable("not UTF-8", applied);
            let answered = Some(Err(ToolError::from_write(&e, engine, INSERT)));
            let end = ended(engine, INSERT, answered, closed);
            let HistoryOutcome::Failed { message } = end.history else {
                panic!("{:?}", end.history);
            };
            let e = end.ran.unwrap_err();
            assert!(e.message().contains(UNREAD), "{}", e.message());
            assert!(message.contains(UNREAD), "{message}");
            assert!(message.matches("may or may not").count() < 2, "{message}");
            let unsure = message.contains("may or may not");
            (e.code().to_owned(), unsure, end.recorded)
        };
        let unread = |unsure, recorded| ("unreadable".to_owned(), unsure, recorded);
        let lost = || Err(ExecuteError::WriteUnconfirmed);
        let unknown = ("session_closed".to_owned(), true, None);
        assert_eq!(run(false, Ok(())), unread(true, None));
        assert_eq!(run(false, lost()), unknown);
        assert_eq!(
            run(false, Err(duplicate())),
            ("database".to_owned(), false, Some(RunOutcome::Failed))
        );
        let ran = unread(false, Some(RunOutcome::Ran));
        assert_eq!(run(true, Ok(())), ran);
        assert_eq!(run(true, lost()), unknown);
        assert_eq!(run(true, Err(duplicate())), ran);
    }

    #[test]
    fn a_refusal_before_the_statement_is_sent_is_a_failure() {
        for engine in [Engine::Duckdb, Engine::Mysql] {
            let e = ExecuteError::Unsupported {
                reason: "several statements".to_owned(),
            };
            check(Case {
                name: "refused",
                engine,
                answered: Some(Err(ToolError::from_write(&e, engine, INSERT))),
                closed: Ok(()),
                code: "unsupported",
                history: History::Failed("several statements", false),
                recorded: Some(RunOutcome::Failed),
            });
        }
    }

    /// A writable session on a new SQLite file made by `setup`; the folder holds the file `app.db`.
    async fn writable(setup: &str) -> (tempfile::TempDir, Opened) {
        let dir = tempfile::tempdir().unwrap();
        rusqlite::Connection::open(dir.path().join("app.db"))
            .unwrap()
            .execute_batch(setup)
            .unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
        )
        .unwrap();
        let options = McpOptions::new(dir.path()).env_targets(Arc::new(MemoryEnvTargets::new()));
        let server = DbentoServer::new(options, Arc::new(MemoryStore::new())).unwrap();
        let found = server.find("lite").await.unwrap();
        let opened = server.open_writable(&found).await.unwrap();
        (dir, opened)
    }

    const ONE_ROW: &str = "CREATE TABLE t(a INTEGER); INSERT INTO t VALUES (1)";

    fn rows_left(dir: &tempfile::TempDir) -> i64 {
        rusqlite::Connection::open(dir.path().join("app.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM t", [], |r| r.get(0))
            .unwrap()
    }

    /// SQLite runs some PRAGMAs while it compiles them. A statement that was only prepared is
    /// recorded as not run, so none of these may change the file that early.
    #[tokio::test]
    async fn a_pragma_that_is_only_prepared_leaves_the_file_as_it_was() {
        let mut changed = Vec::new();
        for setup in ["", "VACUUM", ONE_ROW] {
            for pragma in [
                "PRAGMA auto_vacuum = FULL",
                "PRAGMA auto_vacuum = INCREMENTAL",
                "PRAGMA journal_mode = WAL",
                "PRAGMA journal_mode(PERSIST)",
                "PRAGMA user_version = 7",
                "PRAGMA page_size = 8192",
                "PRAGMA application_id = 5",
            ] {
                let (dir, mut opened) = writable(setup).await;
                let files = || {
                    let mut files: Vec<_> = std::fs::read_dir(dir.path())
                        .unwrap()
                        .map(|f| f.unwrap().path())
                        .map(|f| (std::fs::read(&f).unwrap(), f))
                        .collect();
                    files.sort();
                    files
                };
                let before = files();
                let mut sent = false;
                let refuse = std::future::ready(false);
                let answer =
                    run_once(&mut opened.session, pragma, &mut sent, refuse, || false).await;
                assert_eq!(
                    answer.unwrap_err().run_class(),
                    Some(RunClass::NotSent),
                    "{pragma}"
                );
                assert!(!sent, "{pragma}");
                opened.session.close().await.unwrap();
                if files() != before {
                    changed.push((setup, pragma));
                }
            }
        }
        assert!(changed.is_empty(), "changed the file: {changed:?}");
    }

    /// The last check reads the workspace, which can hang; the call is then given up with the
    /// statement still unsent.
    #[tokio::test]
    async fn a_cancel_during_a_last_check_that_never_ends_is_recorded_as_not_run() {
        let (dir, mut opened) = writable(ONE_ROW).await;
        let cancel = opened.session.cancel_handle();
        let checking = tokio::sync::Notify::new();
        let check = async {
            // From here only the bound on the stop can end the work, so its time is skipped.
            tokio::time::pause();
            checking.notify_one();
            std::future::pending().await
        };
        let mut sent = false;
        let work = run_once(
            &mut opened.session,
            "DELETE FROM t",
            &mut sent,
            check,
            || false,
        );
        let answered =
            answered_within(checking.notified(), || cancel.cancel(), STOP_WAIT, work).await;
        tokio::time::resume();
        opened.session.close().await.unwrap();
        assert!(answered.is_none(), "{answered:?}");
        assert!(!sent);
        assert_eq!(rows_left(&dir), 1);
        let end = unsent(answered, true, "abc");
        let e = end.ran.unwrap_err();
        assert_eq!(e.code(), "cancelled");
        assert!(e.message().contains("nothing ran"), "{}", e.message());
        assert!(
            e.message().contains("request abc is spent"),
            "{}",
            e.message()
        );
        assert_eq!(end.history, HistoryOutcome::Cancelled);
        assert_eq!(end.recorded, Some(RunOutcome::NotRun));
    }

    /// The other side of the send: a cancel heard in the first poll after it can meet a write that
    /// ran, so the run must count as sent and never as not run.
    #[tokio::test]
    async fn a_cancel_right_after_the_send_is_never_recorded_as_not_run() {
        for _ in 0..32 {
            let (dir, mut opened) = writable(ONE_ROW).await;
            let cancel = opened.session.cancel_handle();
            let sending = tokio::sync::Notify::new();
            let mut sent = false;
            let last_look = || {
                sending.notify_one();
                false
            };
            let work = run_once(
                &mut opened.session,
                "DELETE FROM t",
                &mut sent,
                std::future::ready(true),
                last_look,
            );
            let stop = Duration::from_secs(5);
            let answered =
                answered_within(sending.notified(), || cancel.cancel(), stop, work).await;
            assert!(sent, "{answered:?}");
            let closed = opened.session.close().await;
            let end = ended(Engine::Sqlite, "DELETE FROM t", answered, closed);
            let truth = match rows_left(&dir) {
                0 => RunOutcome::Ran,
                _ => RunOutcome::Failed,
            };
            assert_eq!(end.recorded, Some(truth), "{:?}", end.ran);
        }
    }

    #[test]
    fn a_statement_that_was_not_sent_is_answered_as_not_run_whatever_stopped_it() {
        let gone = || ExecuteError::database("42P01", "relation \"t\" does not exist");
        // A client that gave up is told of its cancel, unless the prepare had failed already.
        for (error, gave_up, code, history) in [
            (Some(ExecuteError::Cancelled), true, "cancelled", None),
            (Some(ExecuteError::Timeout), true, "cancelled", None),
            (None, true, "cancelled", None),
            (
                Some(ExecuteError::Timeout),
                false,
                "not_run",
                Some("timed out"),
            ),
            (Some(gone()), false, "not_run", Some("does not exist")),
            (Some(gone()), true, "not_run", Some("does not exist")),
        ] {
            let name = format!("{error:?}, gave up: {gave_up}");
            let answered = error.map(|e| Err(ToolError::from_execute(&e)));
            let end = unsent(answered, gave_up, "abc");
            assert_eq!(end.recorded, Some(RunOutcome::NotRun), "{name}");
            let e = end.ran.unwrap_err();
            assert_eq!(e.code(), code, "{name}");
            let text = e.message();
            assert_eq!(text.matches("nothing ran").count(), 1, "{name}: {text}");
            assert_eq!(text.matches("abc is spent").count(), 1, "{name}: {text}");
            assert!(!text.contains("may "), "{name}: {text}");
            match (history, end.history) {
                (None, HistoryOutcome::Cancelled) => {}
                (Some(what), HistoryOutcome::Failed { message }) => {
                    assert!(message.contains(what), "{name}: {message}");
                    assert!(!message.contains("not sent"), "{name}: {message}");
                    assert!(text.ends_with(&message), "{name}: {text}");
                }
                (_, got) => panic!("{name}: {got:?}"),
            }
        }
    }

    /// SQLite aims a cancel at the latest prepared statement, so one fired while this one is
    /// still being prepared misses it, and only the check before the send stops the write.
    #[tokio::test]
    async fn a_cancel_during_prepare_sends_nothing() {
        let (dir, mut opened) = writable(ONE_ROW).await;
        let cancel = opened.session.cancel_handle();
        // The request is cancelled as the work starts, and heard of only at the next poll.
        let flag = AtomicBool::new(false);
        let cancelled = async {
            flag.store(true, Ordering::SeqCst);
            tokio::task::yield_now().await;
        };
        let may_run = std::future::ready(true);
        let mut sent = false;
        let work = run_once(
            &mut opened.session,
            "DELETE FROM t",
            &mut sent,
            may_run,
            || flag.load(Ordering::SeqCst),
        );
        let answer =
            answered_within(cancelled, || cancel.cancel(), Duration::from_secs(5), work).await;
        opened.session.close().await.unwrap();
        assert_eq!(
            rows_left(&dir),
            1,
            "the write ran after the cancel: {answer:?}"
        );
        assert!(!sent);
        let Some(Err(e)) = answer else {
            panic!("{answer:?}");
        };
        assert_eq!(e.run_class(), Some(RunClass::NotSent));
    }

    #[test]
    fn every_failed_granted_run_says_the_approval_is_spent() {
        assert_eq!(spent_note("abc", false), "; approval request abc is spent");
        let unknown = spent_note("abc", true);
        assert!(
            unknown.starts_with("; approval request abc is spent; "),
            "{unknown}"
        );
        assert!(unknown.contains("check before retrying"), "{unknown}");
    }
}
