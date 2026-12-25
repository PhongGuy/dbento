//! The wait between filing an approval request and the user's answer in the app. The call
//! only peeks, claims and withdraws, so a request is only ever decided in the app.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use dbento_core::{
    ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, Claim, Engine, GrantState,
    RunTicket, Verdict, WaitGuard, Withdraw,
};
use rmcp::RoleServer;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::RequestContext;

use crate::error::ToolError;
use crate::execute::{
    ExecuteArgs, ExecuteResult, Grant, check_token, connection_changed, denied,
    read_only_connection, run_granted, unavailable,
};
use crate::server::{DbentoServer, Found};
use crate::session::first_cancel;

/// Why a wait ended without an answer it could use.
enum Exit {
    Deadline,
    Closed,
    Cancelled,
    Failed(ToolError),
}

/// A usable answer, claimed: run the statement, or tell the AI it was denied.
enum Answer {
    Run(Box<Found>, Grant),
    Denied(ToolError),
}

/// What a vanished filing turned out to be.
enum Peeked {
    Answered,
    Back(SystemTime),
    Nothing,
}

/// What the claim hop found, checked right before it would claim.
enum Taken {
    Late,
    Cancelled,
    Claimed(Claim, Option<String>, Option<RunTicket>),
}

/// Files `request` as waited on and waits up to the server's approval wait for the user's
/// answer: a grant runs the call once, a denial answers `denied`, and anything else closes
/// the request and answers `no_response`, or `cancelled` when the client gave up.
pub(crate) async fn wait_for_answer(
    server: &DbentoServer,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    dir: PathBuf,
    request: ApprovalRequest,
    arrival: Instant,
    arrival_wall: SystemTime,
) -> Result<ExecuteResult, ToolError> {
    let (wait, poll) = (server.approval_wait(), server.approval_poll());
    let deadline = arrival + wait;
    let id = request.id().to_owned();
    // The marker goes down before the filing, so the app never sees a flagged request
    // without its waiter.
    let (marked, until, flagged) = (id.clone(), arrival_wall + wait, request.clone().waiting());
    let (guard, mut filed_at) = blocking(&dir, move |store| {
        let guard = store.wait_start(&marked, until)?;
        let at = store.file_request(&flagged)?;
        Ok((guard, at))
    })
    .await?;
    // Progress goes only to a client that sent a token, and only from this loop, so nothing
    // is reported once the wait has ended.
    let token = context.meta.get_progress_token();
    let every = server.approval_progress();
    let mut next_note = arrival + every;
    let exit = loop {
        let now = Instant::now();
        if now >= deadline {
            break Exit::Deadline;
        }
        let nap = tokio::time::sleep(poll.min(deadline - now));
        if first_cancel(context.ct.cancelled(), nap).await.is_none() {
            break Exit::Cancelled;
        }
        let now = Instant::now();
        if let Some(token) = token.as_ref().filter(|_| now >= next_note) {
            note_progress(context, token.clone(), arrival, wait, &id).await;
            // A late wake keeps the cadence rather than sending a burst to catch up.
            next_note += every;
            if next_note <= now {
                next_note = now + every;
            }
        }
        let (answered, filed) = match look(&dir, &id).await {
            Ok(seen) => seen,
            Err(e) => break Exit::Failed(e),
        };
        if !answered {
            match filed {
                Some(at) => {
                    filed_at = at;
                    continue;
                }
                // The filing is gone with no answer: only now peek, since a decide renames
                // the request away a moment before its answer lands.
                None => match peek(&dir, &id, poll).await {
                    Ok(Peeked::Back(at)) => {
                        filed_at = at;
                        continue;
                    }
                    Ok(Peeked::Nothing) => break Exit::Closed,
                    Ok(Peeked::Answered) => {}
                    Err(e) => break Exit::Failed(e),
                },
            }
        }
        match settle(server, args, context, &dir, &request, deadline).await {
            Ok(answer) => {
                // The marker goes before the statement runs, so the app stops counting down.
                release(guard).await;
                return respond(server, args, context, answer).await;
            }
            Err(exit) => break exit,
        }
    };
    let late_bound = deadline + 4 * poll;
    leave(
        server, args, context, &dir, &request, guard, filed_at, exit, late_bound,
    )
    .await
}

/// Tells the client how long the call has waited so far, out of `wait`; a failed send is
/// ignored, since progress is only a courtesy.
async fn note_progress(
    context: &RequestContext<RoleServer>,
    token: ProgressToken,
    arrival: Instant,
    wait: Duration,
    id: &str,
) {
    let note = ProgressNotificationParam::new(token, arrival.elapsed().as_secs_f64())
        .with_total(wait.as_secs_f64())
        .with_message(format!(
            "waiting for approval of request {id} in the Dbento app"
        ));
    let _ = context.peer.notify_progress(note).await;
}

/// Reads whether `id` has an answer and when its live filing was made; claims nothing.
async fn look(dir: &Path, id: &str) -> Result<(bool, Option<SystemTime>), ToolError> {
    let id = id.to_owned();
    blocking(dir, move |store| {
        Ok((store.answered(&id)?, store.filed_at(&id)))
    })
    .await
}

/// Watches a vanished filing for `4 × poll`, every `poll`: an answer, a re-filing, or nothing.
async fn peek(dir: &Path, id: &str, poll: Duration) -> Result<Peeked, ToolError> {
    let until = Instant::now() + 4 * poll;
    loop {
        match look(dir, id).await? {
            (true, _) => return Ok(Peeked::Answered),
            (false, Some(at)) => return Ok(Peeked::Back(at)),
            (false, None) if Instant::now() >= until => return Ok(Peeked::Nothing),
            (false, None) => tokio::time::sleep(poll).await,
        }
    }
}

/// Checks the connection still matches and its token can still write, then claims, unless
/// `claim_by` passed or the call was cancelled first. A refused answer is an `Exit::Failed`; a
/// claim that finds nothing is `Closed`.
async fn settle(
    server: &DbentoServer,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    dir: &Path,
    request: &ApprovalRequest,
    claim_by: Instant,
) -> Result<Answer, Exit> {
    let mut found = unchanged(server, args, dir, request).await?;
    let checked = found.conn.engine() == Engine::Libsql
        && usable(server, context, dir, request, &found, claim_by).await?;
    // The check may have taken most of the wait, so the run gets the connection as it is now.
    if checked {
        found = unchanged(server, args, dir, request).await?;
    }
    // The bound and the cancel are checked in the same hop as the claim, as late as they
    // can be, so nothing is claimed after either.
    let (id, ct) = (request.id().to_owned(), context.ct.clone());
    let taken = blocking(dir, move |store| {
        if Instant::now() >= claim_by {
            return Ok(Taken::Late);
        }
        if ct.is_cancelled() {
            return Ok(Taken::Cancelled);
        }
        let (claim, reason, ticket) = store.claim_run(&id)?;
        Ok(Taken::Claimed(claim, reason, ticket))
    })
    .await
    .map_err(Exit::Failed)?;
    match taken {
        // The check used up the wait, and the user did answer.
        Taken::Late if checked => Err(Exit::Failed(check_timed_out().into_unspent(request.id()))),
        Taken::Late => Err(Exit::Deadline),
        Taken::Cancelled => Err(Exit::Cancelled),
        Taken::Claimed(Claim::Granted, _, ticket) => {
            server.reset_no_response(request.id());
            let id = request.id().to_owned();
            Ok(Answer::Run(Box::new(found), Grant { id, ticket }))
        }
        Taken::Claimed(Claim::Denied, reason, _) => {
            server.reset_no_response(request.id());
            Ok(Answer::Denied(denied(request.id(), reason)))
        }
        Taken::Claimed(Claim::None, ..) => Err(Exit::Closed),
        // A claim this build does not know must not read as "nobody answered".
        Taken::Claimed(..) => Err(Exit::Failed(unavailable(
            "the approval store answered an unknown claim",
        ))),
    }
}

/// The connection as the workspace has it now, if it can still write and is still the target
/// `request` was filed for. An approval given for another target is refiled for this one, and
/// nothing is claimed.
async fn unchanged(
    server: &DbentoServer,
    args: &ExecuteArgs,
    dir: &Path,
    request: &ApprovalRequest,
) -> Result<Found, Exit> {
    let name = &args.connection;
    let found = server.find(name).await.map_err(Exit::Failed)?;
    if found.conn.read_only() {
        return Err(Exit::Failed(read_only_connection(name)));
    }
    // An answer given for another target is never claimed, and a request refiled for the
    // target the connection shows now is not waited on.
    let target = ApprovalTarget::of(&found.conn);
    if target != *request.target() {
        let display = target.display().to_owned();
        let new = ApprovalRequest::new(
            server.root(),
            name,
            target,
            &args.sql,
            request.writes(),
            request.unguarded().to_vec(),
        );
        let new_id = new.id().to_owned();
        // A denial is never turned into a fresh request to approve: only an approval given
        // for the old target is refiled. The verdict is read, so nothing is claimed.
        let asked = request.clone();
        let refused = blocking(dir, move |store| {
            if store.verdict(&asked) == Verdict::Denied {
                return Ok(true);
            }
            store.request(&new).map(|()| false)
        })
        .await
        .map_err(Exit::Failed)?;
        server.reset_no_response(request.id());
        let answer = if refused {
            denied_then_changed(name, request.id(), &display)
        } else {
            connection_changed(name, request.id(), &display, &new_id)
        };
        return Err(Exit::Failed(answer));
    }
    Ok(found)
}

/// Fails unless the token `found` has now may write, asking no later than `claim_by`; nothing is
/// claimed. False when it did not ask: a denial is told whatever the token is.
async fn usable(
    server: &DbentoServer,
    context: &RequestContext<RoleServer>,
    dir: &Path,
    request: &ApprovalRequest,
    found: &Found,
    claim_by: Instant,
) -> Result<bool, Exit> {
    let asked = request.clone();
    let verdict = blocking(dir, move |store| Ok(store.verdict(&asked)))
        .await
        .map_err(Exit::Failed)?;
    if verdict == Verdict::Denied {
        return Ok(false);
    }
    let check = tokio::time::timeout_at(claim_by.into(), check_token(server, found));
    match first_cancel(context.ct.cancelled(), check).await {
        None => Err(Exit::Cancelled),
        Some(answer) => answer
            .unwrap_or_else(|_| Err(check_timed_out()))
            .map(|()| true)
            .map_err(|e| Exit::Failed(e.into_unspent(request.id()))),
    }
}

/// The failure when the server did not say in time whether the token may write.
fn check_timed_out() -> ToolError {
    ToolError::new(
        "timeout",
        "the server did not confirm in time that the connection's auth token can still write"
            .to_owned(),
    )
}

/// Answers a claimed answer: runs a granted statement once, or reports the denial.
async fn respond(
    server: &DbentoServer,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    answer: Answer,
) -> Result<ExecuteResult, ToolError> {
    match answer {
        Answer::Run(found, grant) => run_granted(server, &found, args, context, grant).await,
        Answer::Denied(e) => Err(e),
    }
}

/// Closes the request on the way out unless another call still waits on it, then answers
/// for `exit`. Only a deadline or a closed filing may still claim an answer that landed as
/// the wait ended, and only before `late_bound`; an error or a cancel never claims.
#[expect(
    clippy::too_many_arguments,
    reason = "one exit path shared by every wait"
)]
async fn leave(
    server: &DbentoServer,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    dir: &Path,
    request: &ApprovalRequest,
    guard: WaitGuard,
    filed_at: SystemTime,
    exit: Exit,
    late_bound: Instant,
) -> Result<ExecuteResult, ToolError> {
    let id = request.id();
    release(guard).await;
    // The request is left open while another call still waits on it; that call closes it.
    let others = {
        let id = id.to_owned();
        blocking(dir, move |store| Ok(store.live_waiters(&id))).await
    };
    let others = match (others, exit) {
        (Ok(n), exit) => (n, exit),
        (Err(_), Exit::Failed(e)) | (Err(e), _) => return Err(e),
    };
    let withdrawn = match others {
        (0, Exit::Cancelled) => {
            let _ = withdraw(dir, id, filed_at).await;
            let asked = id.to_owned();
            let state = blocking(dir, move |store| Ok(store.grant_state(&asked))).await;
            return Err(cancelled(id, state.unwrap_or(GrantState::Expired)));
        }
        (_, Exit::Cancelled) => return Err(cancelled_while_waiting(id)),
        (0, Exit::Failed(e)) => {
            let _ = withdraw(dir, id, filed_at).await;
            return Err(e);
        }
        (_, Exit::Failed(e)) => return Err(e),
        (0, Exit::Deadline | Exit::Closed) => withdraw(dir, id, filed_at).await?,
        (_, Exit::Deadline) => {
            server.count_no_response(id);
            return Err(no_response_while_another_waits(id, server.approval_wait()));
        }
        // The filing already closed, and the call still waiting will see that itself.
        (_, Exit::Closed) => {
            let nth = server.count_no_response(id);
            return Err(no_response(id, server.approval_wait(), nth));
        }
    };
    if withdrawn == Withdraw::Lost {
        match peek(dir, id, server.approval_poll()).await? {
            Peeked::Answered => {
                match settle(server, args, context, dir, request, late_bound).await {
                    Ok(answer) => return respond(server, args, context, answer).await,
                    Err(Exit::Failed(e)) => return Err(e),
                    Err(_) => {}
                }
            }
            Peeked::Back(at) => {
                withdraw(dir, id, at).await?;
            }
            Peeked::Nothing => {}
        }
    }
    let nth = server.count_no_response(id);
    Err(no_response(id, server.approval_wait(), nth))
}

/// Closes the filing of `id` made at `filed_at`, if it is still unanswered.
async fn withdraw(dir: &Path, id: &str, filed_at: SystemTime) -> Result<Withdraw, ToolError> {
    let id = id.to_owned();
    blocking(dir, move |store| store.withdraw(&id, filed_at)).await
}

/// Removes this call's marker off the async runtime.
async fn release(guard: WaitGuard) {
    // A failed join has dropped the guard, which removes the marker all the same.
    let _ = tokio::task::spawn_blocking(move || guard.release()).await;
}

/// Runs `f` on the approval store off the async runtime; any failure is `approvals_unavailable`.
async fn blocking<T: Send + 'static>(
    dir: &Path,
    f: impl FnOnce(&ApprovalStore) -> Result<T, ApprovalError> + Send + 'static,
) -> Result<T, ToolError> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || f(&ApprovalStore::open(&dir)?))
        .await
        .map_err(|_| unavailable("reading the approvals folder failed"))?
        .map_err(|e| unavailable(&e.to_string()))
}

/// The answer when the wait ended unanswered; `nth` counts this call's misses in a row.
fn no_response(id: &str, wait: Duration, nth: u32) -> ToolError {
    let message = if nth <= 1 {
        format!(
            "The user did not answer request {id} in the Dbento app within {} s, so it closed. \
             This is not a denial. Tell the user once to watch for it in the app, then retry \
             the identical call: that opens a new request and waits again.",
            wait.as_secs()
        )
    } else {
        "The user did not answer again. Do not retry on your own: tell the user, and retry \
         the identical call only when they say they are ready to answer it in the app."
            .to_owned()
    };
    ToolError::new("no_response", message).with_request_id(id)
}

/// The answer when the wait ended unanswered while another call still waits on `id`.
fn no_response_while_another_waits(id: &str, wait: Duration) -> ToolError {
    ToolError::new(
        "no_response",
        format!(
            "The user did not answer request {id} within {} s; another call is still waiting \
             on it. This is not a denial.",
            wait.as_secs()
        ),
    )
    .with_request_id(id)
}

/// The answer when the user denied request `old` and its connection has since changed.
fn denied_then_changed(name: &str, old: &str, display: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "the user denied request {old} for connection {name:?}, and the connection has \
             since changed (it now points at {display}); nothing ran. Do not retry it unchanged."
        ),
    )
    .with_request_id(old)
}

/// The answer when the client cancelled the last call waiting on `id`, whose grant is now in
/// `state`: an approval that call had yet to use stays, and an identical call would run it.
fn cancelled(id: &str, state: GrantState) -> ToolError {
    if state != GrantState::Waiting {
        return cancelled_while_waiting(id);
    }
    ToolError::new(
        "cancelled",
        format!(
            "cancelled before the approval of request {id} was used; nothing ran, and the \
             approval stays: an identical call runs the statement without asking the user again"
        ),
    )
    .with_request_id(id)
}

/// The answer when the client cancelled the call while it waited.
fn cancelled_while_waiting(id: &str) -> ToolError {
    ToolError::new(
        "cancelled",
        format!("cancelled while waiting for approval of request {id}; nothing ran, and the request closes unless another call still waits on it"),
    )
    .with_request_id(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "0000000000000000000000000000000000000000000000000000000000000abc";

    #[test]
    fn the_first_no_response_tells_the_ai_to_tell_the_user_and_retry() {
        let e = no_response(ID, Duration::from_secs(40), 1);
        assert_eq!(e.code(), "no_response");
        assert_eq!(
            e.message(),
            format!(
                "The user did not answer request {ID} in the Dbento app within 40 s, so it closed. This is not a denial. Tell the user once to watch for it in the app, then retry the identical call: that opens a new request and waits again."
            )
        );
    }

    #[test]
    fn a_repeat_no_response_tells_the_ai_to_stop_retrying() {
        let e = no_response(ID, Duration::from_secs(40), 2);
        assert_eq!(
            e.message(),
            "The user did not answer again. Do not retry on your own: tell the user, and retry the identical call only when they say they are ready to answer it in the app."
        );
    }

    #[test]
    fn a_no_response_beside_another_waiter_says_so() {
        let e = no_response_while_another_waits(ID, Duration::from_secs(40));
        assert_eq!(e.code(), "no_response");
        assert_eq!(
            e.message(),
            format!(
                "The user did not answer request {ID} within 40 s; another call is still waiting on it. This is not a denial."
            )
        );
    }

    #[test]
    fn a_cancel_says_that_an_unused_approval_stays() {
        let e = cancelled(ID, GrantState::Waiting);
        assert_eq!(e.code(), "cancelled");
        assert_eq!(
            e.message(),
            format!(
                "cancelled before the approval of request {ID} was used; nothing ran, and the approval stays: an identical call runs the statement without asking the user again"
            )
        );
        // With no approval left to use, the request is what closes.
        for state in [GrantState::Expired, GrantState::Started, GrantState::Ran] {
            let e = cancelled(ID, state);
            assert_eq!(e.message(), cancelled_while_waiting(ID).message());
        }
    }

    #[test]
    fn a_cancel_while_waiting_says_nothing_ran() {
        let e = cancelled_while_waiting(ID);
        assert_eq!(e.code(), "cancelled");
        assert_eq!(
            e.message(),
            format!(
                "cancelled while waiting for approval of request {ID}; nothing ran, and the request closes unless another call still waits on it"
            )
        );
    }
}
