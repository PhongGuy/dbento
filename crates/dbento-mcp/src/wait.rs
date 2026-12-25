//! The wait between filing an approval request and the user's answer in the app. The call
//! only peeks, claims and withdraws, so a request is only ever decided in the app.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use dbento_core::{ApprovalError, ApprovalStore, Engine, GrantState, Verdict, WaitGuard, Withdraw};
use rmcp::RoleServer;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::RequestContext;

use crate::claim::{Asked, Claimed, claim_now, recheck, store_failed, with_store};
use crate::error::ToolError;
use crate::execute::{ExecuteArgs, ExecuteResult, Grant, check_token, denied, run_granted};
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

/// One waiting call.
struct Call<'a> {
    server: &'a DbentoServer,
    args: &'a ExecuteArgs,
    context: &'a RequestContext<RoleServer>,
    dir: &'a Path,
    asked: &'a Asked,
}

/// Files `asked` as waited on and waits up to the server's approval wait for the user's
/// answer: a grant runs the call once, a denial answers `denied`, and anything else closes
/// the request and answers `no_response`, or `cancelled` when the client gave up.
pub(crate) async fn wait_for_answer(
    server: &DbentoServer,
    args: &ExecuteArgs,
    context: &RequestContext<RoleServer>,
    dir: PathBuf,
    asked: Asked,
    arrival: Instant,
    arrival_wall: SystemTime,
) -> Result<ExecuteResult, ToolError> {
    let (wait, poll) = (server.approval_wait(), server.approval_poll());
    let deadline = arrival + wait;
    let id = asked.request.id().to_owned();
    let call = Call {
        server,
        args,
        context,
        dir: &dir,
        asked: &asked,
    };
    // The marker goes down before the filing, so the app never sees a flagged request
    // without its waiter.
    let (marked, until) = (id.clone(), arrival_wall + wait);
    let flagged = asked.request.clone().waiting();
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
        match settle(&call, deadline).await {
            Ok(answer) => {
                // The marker goes before the statement runs, so the app stops counting down.
                release(guard).await;
                return respond(&call, answer).await;
            }
            Err(exit) => break exit,
        }
    };
    let late_bound = deadline + 4 * poll;
    leave(&call, guard, filed_at, exit, late_bound).await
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

/// Claims the answer, unless `claim_by` passed or the call was cancelled first; on libSQL the
/// token must still be able to write. A refused answer is an `Exit::Failed`; a claim that finds
/// nothing is `Closed`.
async fn settle(call: &Call<'_>, claim_by: Instant) -> Result<Answer, Exit> {
    let id = call.asked.request.id();
    let checked = call.asked.engine == Engine::Libsql && {
        let (server, asked) = (call.server.clone(), call.asked.clone());
        let found = with_store(call.dir, move |store| recheck(&server, store, &asked))
            .await
            .map_err(Exit::Failed)?;
        usable(call, &found, claim_by).await?
    };
    let (server, asked) = (call.server.clone(), call.asked.clone());
    let ct = call.context.ct.clone();
    let claimed = with_store(call.dir, move |store| {
        claim_now(&server, store, &asked, Some(claim_by), || ct.is_cancelled())
    })
    .await
    .map_err(Exit::Failed)?;
    match claimed {
        // The check used up the wait, and the user did answer.
        Claimed::Late if checked => Err(Exit::Failed(check_timed_out().into_unspent(id))),
        Claimed::Late => Err(Exit::Deadline),
        Claimed::Cancelled => Err(Exit::Cancelled),
        Claimed::Run(found, grant) => Ok(Answer::Run(found, grant)),
        Claimed::Denied(reason) => Ok(Answer::Denied(denied(id, reason))),
        Claimed::Unanswered => Err(Exit::Closed),
    }
}

/// Fails unless the token `found` has now may write, asking no later than `claim_by`; nothing is
/// claimed. False when it did not ask: a denial is told whatever the token is.
async fn usable(call: &Call<'_>, found: &Found, claim_by: Instant) -> Result<bool, Exit> {
    let asked = call.asked.request.clone();
    let verdict = blocking(call.dir, move |store| Ok(store.verdict(&asked)))
        .await
        .map_err(Exit::Failed)?;
    if verdict == Verdict::Denied {
        return Ok(false);
    }
    let check = tokio::time::timeout_at(claim_by.into(), check_token(call.server, found));
    match first_cancel(call.context.ct.cancelled(), check).await {
        None => Err(Exit::Cancelled),
        Some(answer) => answer
            .unwrap_or_else(|_| Err(check_timed_out()))
            .map(|()| true)
            .map_err(|e| Exit::Failed(e.into_unspent(call.asked.request.id()))),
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
async fn respond(call: &Call<'_>, answer: Answer) -> Result<ExecuteResult, ToolError> {
    match answer {
        Answer::Run(found, grant) => {
            run_granted(call.server, &found, call.args, call.context, grant).await
        }
        Answer::Denied(e) => Err(e),
    }
}

/// Closes the request on the way out unless another call still waits on it, then answers
/// for `exit`. Only a deadline or a closed filing may still claim an answer that landed as
/// the wait ended, and only before `late_bound`; an error or a cancel never claims.
async fn leave(
    call: &Call<'_>,
    guard: WaitGuard,
    filed_at: SystemTime,
    exit: Exit,
    late_bound: Instant,
) -> Result<ExecuteResult, ToolError> {
    let (server, dir, id) = (call.server, call.dir, call.asked.request.id());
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
            Peeked::Answered => match settle(call, late_bound).await {
                Ok(answer) => return respond(call, answer).await,
                Err(Exit::Failed(e)) => return Err(e),
                Err(_) => {}
            },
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
    with_store(dir, move |store| f(store).map_err(|e| store_failed(&e))).await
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
