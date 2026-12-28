//! The wait between filing an approval request and the user's answer in the app. The call
//! only peeks, claims and withdraws, so a request is only ever decided in the app.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::time::{Duration, Instant, SystemTime};

use dbento_core::{ApprovalError, ApprovalStore, Engine, Fate, GrantState, WaitGuard, Withdraw};
use rmcp::RoleServer;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::RequestContext;

use crate::claim::{Asked, Claimed, Denial, claim_now, recheck, store_failed, with_store};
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
    let mut notes = Notes::new(context, arrival, wait, server.approval_progress());
    let waiting = format!("waiting for approval of request {id} in the Dbento app");
    let watch = async {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Exit::Deadline);
            }
            let nap = tokio::time::sleep(poll.min(deadline - now));
            if first_cancel(context.ct.cancelled(), nap).await.is_none() {
                return Err(Exit::Cancelled);
            }
            let (answered, filed) = look(&dir, &id).await.map_err(Exit::Failed)?;
            if answered {
                return Ok(());
            }
            if let Some(at) = filed {
                filed_at = at;
                continue;
            }
            // The filing is gone with no answer: only now peek, since a decide renames the
            // request away a moment before its answer lands.
            match peek(&dir, &id, poll).await.map_err(Exit::Failed)? {
                Peeked::Back(at) => filed_at = at,
                Peeked::Nothing => return Err(Exit::Closed),
                Peeked::Answered => return Ok(()),
            }
        }
    };
    let seen = notes.during(&waiting, Span::Wait, watch).await;
    let settled = match seen {
        Ok(()) => settle(&call, &mut notes, deadline).await,
        Err(exit) => Err(exit),
    };
    match settled {
        Ok(answer) => {
            // The marker goes before the statement runs, so the app stops counting down.
            release(guard).await;
            respond(&call, &mut notes, answer).await
        }
        Err(exit) => {
            let late_bound = deadline + 4 * poll;
            leave(&call, &mut notes, guard, filed_at, exit, late_bound).await
        }
    }
}

/// What the notes of a part of a call count towards.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Span {
    /// The wait for an answer: its length is the total, and no note tells of more time.
    Wait,
    /// The run of the statement, whose length nobody knows: no total and no last note.
    Run,
}

/// The progress notes of one call, sent only to a client that asked for them. Each tells the
/// seconds since the call arrived, so the value rises from the wait into the run.
pub(crate) struct Notes<'a> {
    context: &'a RequestContext<RoleServer>,
    token: Option<ProgressToken>,
    arrival: Instant,
    wait: Duration,
    every: Duration,
    next: Instant,
    /// The note on its way. It outlives the part of the call it told of, so a client that stopped
    /// reading has one note stuck and no more.
    sending: Option<Pin<Box<dyn Future<Output = ()> + Send + 'a>>>,
}

impl<'a> Notes<'a> {
    pub(crate) fn new(
        context: &'a RequestContext<RoleServer>,
        arrival: Instant,
        wait: Duration,
        every: Duration,
    ) -> Notes<'a> {
        Notes {
            context,
            token: context.meta.get_progress_token(),
            arrival,
            wait,
            every,
            next: arrival + every,
            sending: None,
        }
    }

    /// `work`'s output, with `text` sent on each note's time until then. The work is polled
    /// first, so a stuck send delays nothing and no note is started after the work is over.
    pub(crate) async fn during<T>(
        &mut self,
        text: &str,
        span: Span,
        work: impl Future<Output = T>,
    ) -> T {
        tokio::select! {
            biased;
            done = work => done,
            never = self.keep_telling(text, span) => match never {},
        }
    }

    /// Sends `text` on each note's time, one note after the other, until `span` or the client's
    /// interest ends; then only waits to be dropped.
    async fn keep_telling(&mut self, text: &str, span: Span) -> Infallible {
        while let Some(token) = self.token.clone() {
            if let Some(sending) = &mut self.sending {
                sending.await;
                self.sending = None;
            }
            if span == Span::Wait && self.next >= self.arrival + self.wait {
                break;
            }
            tokio::time::sleep_until(self.next.into()).await;
            if self.context.ct.is_cancelled() {
                break;
            }
            self.start(token, text, span);
        }
        std::future::pending().await
    }

    /// Makes the next note, for `keep_telling` to send. A note that comes too late for the wait is
    /// left out.
    fn start(&mut self, token: ProgressToken, text: &str, span: Span) {
        let now = Instant::now();
        // A late note keeps the cadence rather than sending a burst to catch up.
        self.next += self.every;
        if self.next <= now {
            self.next = now + self.every;
        }
        let since = now.duration_since(self.arrival);
        let mut note =
            ProgressNotificationParam::new(token, since.as_secs_f64()).with_message(text);
        if span == Span::Wait {
            if since >= self.wait {
                return;
            }
            note = note.with_total(self.wait.as_secs_f64());
        }
        let peer = &self.context.peer;
        self.sending = Some(Box::pin(async move {
            // Progress is only a courtesy, so a failed send is ignored.
            let _ = peer.notify_progress(note).await;
        }));
    }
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
async fn settle(call: &Call<'_>, notes: &mut Notes<'_>, claim_by: Instant) -> Result<Answer, Exit> {
    let id = call.asked.request.id();
    let checked = call.asked.engine == Engine::Libsql && {
        let (server, asked) = (call.server.clone(), call.asked.clone());
        let found = with_store(call.dir, move |store| recheck(&server, store, &asked))
            .await
            .map_err(Exit::Failed)?;
        usable(call, notes, &found, claim_by).await?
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
        Claimed::Late if checked => Err(Exit::Failed(unspent(call, check_timed_out()).await)),
        Claimed::Late => Err(Exit::Deadline),
        Claimed::Cancelled => Err(Exit::Cancelled),
        Claimed::Run(found, grant) => Ok(Answer::Run(found, grant)),
        Claimed::Denied(denial) => Ok(Answer::Denied(denied(id, denial))),
        Claimed::Unanswered => Err(Exit::Closed),
    }
}

/// Fails unless the token `found` has now may write, asking no later than `claim_by`; nothing is
/// claimed. False when it did not ask: a denial is told whatever the token is.
async fn usable(
    call: &Call<'_>,
    notes: &mut Notes<'_>,
    found: &Found,
    claim_by: Instant,
) -> Result<bool, Exit> {
    let asked = call.asked.request.clone();
    // The fate knows a live denial even when its verdict could not be stored.
    let fate = blocking(call.dir, move |store| Ok(store.fate(&asked)))
        .await
        .map_err(Exit::Failed)?;
    if fate == Fate::Denied {
        return Ok(false);
    }
    let id = call.asked.request.id();
    let text = format!("checking that the connection can still write, for request {id}");
    // Boxed, since the future of a connect is large and every layer around it would copy it.
    let check = Box::pin(check_token(call.server, found));
    let check = tokio::time::timeout_at(claim_by.into(), check);
    let check = notes.during(&text, Span::Wait, check);
    match first_cancel(call.context.ct.cancelled(), check).await {
        None => Err(Exit::Cancelled),
        Some(Ok(Ok(()))) => Ok(true),
        Some(Ok(Err(e))) => Err(Exit::Failed(unspent(call, e).await)),
        Some(Err(_)) => Err(Exit::Failed(unspent(call, check_timed_out()).await)),
    }
}

/// `e`, met before `call` used its approval, as its answer. An identical call can have used the
/// approval meanwhile, and then the answer tells that instead of advising a retry. A denial given
/// meanwhile is the answer itself.
async fn unspent(call: &Call<'_>, e: ToolError) -> ToolError {
    let id = call.asked.request.id();
    let asked = call.asked.request.clone();
    let (fate, denial) = blocking(call.dir, move |store| {
        Ok((store.fate(&asked), Denial::of(store, &asked, true)))
    })
    .await
    .unwrap_or((Fate::Unknown, Denial::default()));
    if fate == Fate::Denied {
        call.server.reset_no_response(id);
        denied(id, denial)
    } else if maybe_used(fate) {
        e.after(&became(id, fate, 0)).with_request_id(id)
    } else {
        e.into_unspent(id)
    }
}

/// Whether another call used the approval, or may have.
pub(crate) fn maybe_used(fate: Fate) -> bool {
    matches!(fate, Fate::Used(_) | Fate::Unknown)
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
    call: &Call<'_>,
    notes: &mut Notes<'_>,
    answer: Answer,
) -> Result<ExecuteResult, ToolError> {
    match answer {
        Answer::Run(found, grant) => {
            run_granted(call.server, &found, call.args, call.context, notes, grant).await
        }
        Answer::Denied(e) => Err(e),
    }
}

/// Closes the request on the way out unless another call still waits on it, then answers
/// for `exit`. Only a deadline or a closed filing may still claim an answer that landed as
/// the wait ended, and only before `late_bound`; an error or a cancel never claims.
async fn leave(
    call: &Call<'_>,
    notes: &mut Notes<'_>,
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
    let (others, exit) = match (others, exit) {
        (Ok(n), exit) => (n, exit),
        (Err(_), Exit::Failed(e)) | (Err(e), _) => return Err(e),
    };
    let gave_up = match exit {
        Exit::Failed(e) => {
            if others == 0 {
                let _ = withdraw(dir, id, filed_at).await;
            }
            return Err(e);
        }
        Exit::Cancelled => {
            if others == 0 {
                let _ = withdraw(dir, id, filed_at).await;
            }
            true
        }
        Exit::Deadline | Exit::Closed => {
            if others == 0 && withdraw(dir, id, filed_at).await? == Withdraw::Lost {
                match peek(dir, id, server.approval_poll()).await? {
                    Peeked::Answered => match settle(call, notes, late_bound).await {
                        Ok(answer) => return respond(call, notes, answer).await,
                        Err(Exit::Failed(e)) => return Err(e),
                        Err(_) => {}
                    },
                    Peeked::Back(at) => {
                        withdraw(dir, id, at).await?;
                    }
                    Peeked::Nothing => {}
                }
            }
            false
        }
    };
    // Read last, so the answer tells what became of the approval and not only of this call.
    let asked = call.asked.request.clone();
    let (fate, others, denial) = blocking(dir, move |store| {
        let fate = store.fate(&asked);
        let denial = Denial::of(store, &asked, true);
        Ok((fate, store.live_waiters(asked.id()), denial))
    })
    .await
    .unwrap_or((Fate::Unknown, 0, Denial::default()));
    Err(unused(server, id, gave_up, fate, others, denial))
}

/// The answer of a call that used no approval of request `id`, whose `fate` it tells: `cancelled`
/// when the client `gave_up`, else `no_response`, and `denied`, as `denial` tells it, when the user
/// refused the call.
fn unused(
    server: &DbentoServer,
    id: &str,
    gave_up: bool,
    fate: Fate,
    others: usize,
    denial: Denial,
) -> ToolError {
    let unanswered = matches!(fate, Fate::Open | Fate::Closed);
    if !unanswered && fate != Fate::Unknown {
        server.reset_no_response(id);
    }
    if fate == Fate::Denied {
        return denied(id, denial);
    }
    if gave_up {
        return ToolError::new("cancelled", became(id, fate, others)).with_request_id(id);
    }
    let nth = if unanswered {
        server.count_no_response(id)
    } else {
        0
    };
    let wait = server.approval_wait();
    match fate {
        Fate::Closed => no_response(id, wait, nth),
        Fate::Open => ToolError::new("no_response", became(id, fate, others))
            .with_note(&format!(
                " The user did not answer within {} s; this is not a denial.",
                wait.as_secs()
            ))
            .with_request_id(id),
        _ => ToolError::new("no_response", became(id, fate, others)).with_request_id(id),
    }
}

/// What became of request `id`, for a call that ran nothing itself while `others` still wait.
pub(crate) fn became(id: &str, fate: Fate, others: usize) -> String {
    let used = format!("Another identical call used the approval of request {id}");
    let what = match fate {
        Fate::Used(GrantState::Ran) => {
            format!("{used} and ran the statement. Do not retry: that asks to run it again.")
        }
        Fate::Used(GrantState::Failed) => format!("{used} and its statement failed."),
        Fate::Used(GrantState::NotRun) => {
            format!("{used} but stopped before sending the statement.")
        }
        Fate::Used(_) => format!(
            "{used}; whether its statement ran is not known. Check the data before retrying."
        ),
        Fate::Unspent => format!(
            "Request {id} is approved and unused: an identical call runs the statement without \
             asking the user again."
        ),
        Fate::Open if others > 0 => {
            format!("Request {id} stays open; another identical call still waits and may run it.")
        }
        Fate::Open => format!("Request {id} is open again in the Dbento app."),
        Fate::Closed => format!("Request {id} closed unanswered."),
        _ => "Dbento cannot tell whether another identical call ran the statement. Check the data \
              before retrying."
            .to_owned(),
    };
    format!("This call ran nothing. {what}")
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

    /// What a call that used no approval is told, for each fate of its request.
    #[test]
    fn a_call_that_ran_nothing_says_what_became_of_the_approval() {
        let used = format!("Another identical call used the approval of request {ID}");
        for (fate, others, what) in [
            (
                Fate::Used(GrantState::Ran),
                0,
                format!("{used} and ran the statement. Do not retry: that asks to run it again."),
            ),
            (
                Fate::Used(GrantState::Failed),
                0,
                format!("{used} and its statement failed."),
            ),
            (
                Fate::Used(GrantState::NotRun),
                0,
                format!("{used} but stopped before sending the statement."),
            ),
            (
                Fate::Used(GrantState::Started),
                0,
                format!(
                    "{used}; whether its statement ran is not known. Check the data before retrying."
                ),
            ),
            (
                Fate::Unspent,
                0,
                format!(
                    "Request {ID} is approved and unused: an identical call runs the statement without asking the user again."
                ),
            ),
            (
                Fate::Unknown,
                0,
                "Dbento cannot tell whether another identical call ran the statement. Check the data before retrying.".to_owned(),
            ),
            (
                Fate::Open,
                1,
                format!("Request {ID} stays open; another identical call still waits and may run it."),
            ),
            (
                Fate::Open,
                0,
                format!("Request {ID} is open again in the Dbento app."),
            ),
            (Fate::Closed, 0, format!("Request {ID} closed unanswered.")),
        ] {
            let e = unused(&server(), ID, true, fate, others, Denial::default());
            assert_eq!(e.code(), "cancelled", "{fate:?}");
            assert_eq!(e.message(), format!("This call ran nothing. {what}"));
        }
    }

    #[test]
    fn a_call_whose_twin_was_told_of_a_denial_is_denied_too() {
        let plain = format!("the user denied request {ID}: not now; do not retry it unchanged");
        let doubt = ". This call ran nothing, but an identical call was approved before that \
                     denial and may have run the statement: check the data.";
        for gave_up in [false, true] {
            for (maybe_ran, says) in [(false, plain.clone()), (true, format!("{plain}{doubt}"))] {
                let denial = Denial {
                    reason: Some("not now".to_owned()),
                    maybe_ran,
                };
                let e = unused(&server(), ID, gave_up, Fate::Denied, 0, denial);
                assert_eq!(e.code(), "denied");
                assert_eq!(e.message(), says);
            }
        }
    }

    #[test]
    fn only_a_request_left_unanswered_counts_as_no_response() {
        let server = server();
        let miss = |fate| unused(&server, ID, false, fate, 1, Denial::default());
        let open = miss(Fate::Open);
        assert_eq!(open.code(), "no_response");
        assert!(
            open.message().ends_with("this is not a denial."),
            "{}",
            open.message()
        );
        // An unknown fate neither counts nor forgets.
        assert_eq!(miss(Fate::Unknown).code(), "no_response");
        let again = miss(Fate::Closed);
        assert!(
            again.message().contains("did not answer again"),
            "{}",
            again.message()
        );
        miss(Fate::Used(GrantState::Ran));
        let first = miss(Fate::Closed);
        assert!(
            first.message().contains("so it closed"),
            "{}",
            first.message()
        );
    }

    fn server() -> DbentoServer {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), "dbento = 1\n").unwrap();
        let store = std::sync::Arc::new(dbento_core::MemoryStore::new());
        DbentoServer::new(crate::McpOptions::new(dir.path()), store).unwrap()
    }
}
