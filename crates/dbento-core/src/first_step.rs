//! A statement's first-step answer when its `execute` caller may be gone: a kept failure
//! (a write's, or on SQLite also transaction control's) that nobody is left to read waits in
//! the session's slot for `settle` or `close`, and a read's never does. A manual COMMIT's refusal
//! waits there too. SQLite and DuckDB share it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

use crate::session::ExecuteError;
use crate::value::ColumnInfo;

/// A dropped statement's kept failure that no caller has reported; `settle` or `close` does.
pub(crate) type Unreported = Arc<Mutex<Option<ExecuteError>>>;

/// A first step's failure, marked `keeps_failure` when its statement may write or controls
/// the transaction: such a failure is kept for `settle` once its caller is gone, a read's
/// never is.
pub(crate) struct StepFailed {
    pub(crate) error: ExecuteError,
    pub(crate) keeps_failure: bool,
}

impl StepFailed {
    pub(crate) fn read(error: ExecuteError) -> Self {
        StepFailed {
            error,
            keeps_failure: false,
        }
    }
}

/// The worker's answer to `Execute`: the result's columns, or its first step's failure. A COMMIT
/// answers with `()`.
pub(crate) type FirstReply<T = Vec<ColumnInfo>> = oneshot::Sender<Result<T, StepFailed>>;

/// Answers a first step's failure; a kept failure that nobody is left to read is owed.
pub(crate) fn fail_first<T>(reply: FirstReply<T>, failed: StepFailed, unreported: &Unreported) {
    if let Err(Err(StepFailed {
        error,
        keeps_failure: true,
    })) = reply.send(Err(failed))
    {
        owe(unreported, error);
    }
}

/// The execute side of the first step's answer. Dropped before it is read, it closes the
/// channel first, so the worker's later send fails and keeps the error itself; a kept
/// failure that arrived before the close is owed here.
pub(crate) struct FirstStep<T = Vec<ColumnInfo>> {
    wait: oneshot::Receiver<Result<T, StepFailed>>,
    unreported: Unreported,
    /// The flag of the COMMIT this waits for; `None` for a statement.
    commit: Option<Arc<AtomicBool>>,
    read: bool,
}

impl<T> FirstStep<T> {
    pub(crate) fn new(
        wait: oneshot::Receiver<Result<T, StepFailed>>,
        unreported: &Unreported,
    ) -> Self {
        FirstStep {
            wait,
            unreported: Arc::clone(unreported),
            commit: None,
            read: false,
        }
    }

    /// Waits for the first step; once its answer is read the caller owns any failure.
    pub(crate) async fn answer(mut self) -> Result<T, ExecuteError> {
        let answer = (&mut self.wait).await;
        self.read = true;
        answer
            .map_err(|_| ExecuteError::SessionClosed)?
            .map_err(|f| f.error)
    }
}

impl<T> Drop for FirstStep<T> {
    fn drop(&mut self) {
        if self.read {
            return;
        }
        self.wait.close();
        let Ok(answer) = self.wait.try_recv() else {
            return;
        };
        match (&self.commit, answer) {
            (Some(sent), answer) => {
                commit_unread(
                    answer.map(drop).map_err(|f| f.error),
                    &self.unreported,
                    sent,
                );
            }
            (
                None,
                Err(StepFailed {
                    error,
                    keeps_failure: true,
                }),
            ) => owe(&self.unreported, error),
            (None, _) => {}
        }
    }
}

/// The worker's side of a manual COMMIT's answer.
pub(crate) struct CommitReply {
    reply: FirstReply<()>,
    unreported: Unreported,
    sent: Arc<AtomicBool>,
}

/// Both sides of the answer to a COMMIT about to be sent, with `sent` set for it. The caller that
/// reads the answer clears `sent`; if none is left, whichever side holds the answer last does.
pub(crate) fn commit_answer(
    unreported: &Unreported,
    sent: &Arc<AtomicBool>,
) -> (CommitReply, FirstStep<()>) {
    sent.store(true, Ordering::SeqCst);
    let (reply, wait) = oneshot::channel();
    let reply = CommitReply {
        reply,
        unreported: Arc::clone(unreported),
        sent: Arc::clone(sent),
    };
    let mut step = FirstStep::new(wait, unreported);
    step.commit = Some(Arc::clone(sent));
    (reply, step)
}

impl CommitReply {
    /// Answers the COMMIT, before the worker takes its next request.
    pub(crate) fn tell(self, answer: Result<(), ExecuteError>) {
        let answer = answer.map_err(|error| StepFailed {
            error,
            keeps_failure: true,
        });
        if let Err(unread) = self.reply.send(answer) {
            commit_unread(unread.map_err(|f| f.error), &self.unreported, &self.sent);
        }
    }
}

/// Settles a COMMIT whose answer has no reader. A refusal is owed and ends the doubt. An answer that
/// closes the session is owed as an unknown fate and no rollback, unless the session, which then
/// cleared `sent`, has told that already.
fn commit_unread(answer: Result<(), ExecuteError>, unreported: &Unreported, sent: &AtomicBool) {
    match answer {
        Ok(()) => sent.store(false, Ordering::SeqCst),
        Err(e) if e.closes_session() => {
            let e = if sent.swap(false, Ordering::SeqCst) {
                ExecuteError::WriteUnconfirmed
            } else {
                ExecuteError::SessionClosed
            };
            owe_commit(unreported, e);
        }
        Err(e) => {
            owe_commit(unreported, e);
            sent.store(false, Ordering::SeqCst);
        }
    }
}

/// Keeps a dropped COMMIT's error for the session to report, told as one with the failure already
/// kept. The two close the session if either does.
pub(crate) fn owe_commit(unreported: &Unreported, e: ExecuteError) {
    let mut slot = unreported.lock().unwrap_or_else(PoisonError::into_inner);
    let told = match slot.take() {
        None => e,
        Some(earlier) if e.closes_session() => {
            ExecuteError::answer_lost(format!("an earlier statement failed: {earlier}"), false)
        }
        // `behind` would keep only the refusal's own kind, which leaves the session open.
        Some(earlier) if earlier.closes_session() => {
            let reason = format!("an earlier statement failed: {earlier}; {e}");
            if earlier.write_unconfirmed() || e.write_unconfirmed() {
                ExecuteError::answer_lost(reason, false)
            } else {
                ExecuteError::SessionEnded { reason }
            }
        }
        Some(earlier) => e.behind(&earlier),
    };
    *slot = Some(told);
}

/// Keeps a dropped statement's failure for the session to report, unless an earlier one is kept.
pub(crate) fn owe(unreported: &Unreported, e: ExecuteError) {
    unreported
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_or_insert(e);
}

/// Takes the dropped statement's kept failure no caller has reported yet.
pub(crate) fn take_unreported(unreported: &Unreported) -> Option<ExecuteError> {
    unreported
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(error: ExecuteError) -> StepFailed {
        StepFailed {
            error,
            keeps_failure: true,
        }
    }

    fn kept(unreported: &Unreported) -> Option<ExecuteError> {
        take_unreported(unreported)
    }

    #[test]
    fn a_write_failure_sent_before_the_guard_drops_is_kept() {
        let unreported = Unreported::default();
        let (reply, wait): (FirstReply, _) = oneshot::channel();
        let guard = FirstStep::new(wait, &unreported);
        fail_first(reply, write(ExecuteError::Cancelled), &unreported);
        assert!(
            kept(&unreported).is_none(),
            "nothing is owed while a caller waits"
        );
        drop(guard);
        assert!(matches!(kept(&unreported), Some(ExecuteError::Cancelled)));
    }

    #[test]
    fn a_write_failure_sent_after_the_guard_drops_is_kept_by_the_sender() {
        let unreported = Unreported::default();
        let (reply, wait): (FirstReply, _) = oneshot::channel();
        drop(FirstStep::new(wait, &unreported));
        fail_first(reply, write(ExecuteError::Timeout), &unreported);
        assert!(matches!(kept(&unreported), Some(ExecuteError::Timeout)));
    }

    #[test]
    fn a_read_failure_is_never_kept() {
        let unreported = Unreported::default();
        let (reply, wait): (FirstReply, _) = oneshot::channel();
        let guard = FirstStep::new(wait, &unreported);
        fail_first(
            reply,
            StepFailed::read(ExecuteError::Cancelled),
            &unreported,
        );
        drop(guard);
        let (reply, wait): (FirstReply, _) = oneshot::channel();
        drop(FirstStep::new(wait, &unreported));
        fail_first(
            reply,
            StepFailed::read(ExecuteError::Cancelled),
            &unreported,
        );
        assert!(kept(&unreported).is_none());
    }

    #[tokio::test]
    async fn a_failure_the_caller_read_is_not_kept() {
        let unreported = Unreported::default();
        let (reply, wait): (FirstReply, _) = oneshot::channel();
        fail_first(reply, write(ExecuteError::Cancelled), &unreported);
        let answer = FirstStep::new(wait, &unreported).answer().await;
        assert!(matches!(answer, Err(ExecuteError::Cancelled)));
        assert!(kept(&unreported).is_none());
    }

    #[test]
    fn the_first_kept_failure_wins() {
        let unreported = Unreported::default();
        owe(&unreported, ExecuteError::Cancelled);
        owe(&unreported, ExecuteError::Timeout);
        assert!(matches!(kept(&unreported), Some(ExecuteError::Cancelled)));
        assert!(kept(&unreported).is_none(), "taken once");
    }

    #[test]
    fn a_refused_commit_is_kept_behind_the_failure_before_it() {
        let unreported = Unreported::default();
        owe_commit(&unreported, ExecuteError::database("787", "FOREIGN KEY"));
        let alone = kept(&unreported).unwrap().to_string();
        assert_eq!(alone, "FOREIGN KEY (787)");

        owe(&unreported, ExecuteError::Timeout);
        owe_commit(&unreported, ExecuteError::database("787", "FOREIGN KEY"));
        let both = kept(&unreported).unwrap();
        let want = format!(
            "an earlier statement failed: {}; FOREIGN KEY",
            ExecuteError::Timeout
        );
        assert!(
            matches!(&both, ExecuteError::Database { code, message, .. } if code == "787" && *message == want),
            "{both:?}"
        );
        assert!(kept(&unreported).is_none(), "told twice");
    }

    #[test]
    fn a_refused_commit_without_a_reader_is_kept_whichever_side_drops_first() {
        for sent_first in [true, false] {
            let unreported = Unreported::default();
            let (reply, wait) = oneshot::channel::<Result<(), StepFailed>>();
            let guard = FirstStep::new(wait, &unreported);
            if sent_first {
                fail_first(reply, write(ExecuteError::Cancelled), &unreported);
                drop(guard);
            } else {
                drop(guard);
                fail_first(reply, write(ExecuteError::Cancelled), &unreported);
            }
            assert!(
                matches!(kept(&unreported), Some(ExecuteError::Cancelled)),
                "{sent_first}"
            );
        }
    }

    #[test]
    fn a_dropped_commit_that_went_well_clears_its_flag_whichever_side_drops_first() {
        for sent_first in [true, false] {
            let (unreported, sent) = (Unreported::default(), Arc::default());
            let (reply, guard) = commit_answer(&unreported, &sent);
            assert!(
                sent.load(Ordering::SeqCst),
                "set before the COMMIT goes out"
            );
            if sent_first {
                reply.tell(Ok(()));
                drop(guard);
            } else {
                drop(guard);
                reply.tell(Ok(()));
            }
            assert!(!sent.load(Ordering::SeqCst), "{sent_first}");
            assert!(kept(&unreported).is_none(), "{sent_first}");
        }
    }

    #[test]
    fn a_dropped_commit_cut_at_the_drain_cap_is_lost_and_never_called_rolled_back() {
        for sent_first in [true, false] {
            for earlier in [None, Some(ExecuteError::Timeout)] {
                let (unreported, sent) = (Unreported::default(), Arc::default());
                let had_earlier = earlier.is_some();
                if let Some(e) = earlier {
                    owe(&unreported, e);
                }
                let (reply, guard) = commit_answer(&unreported, &sent);
                if sent_first {
                    reply.tell(Err(ExecuteError::StoppedAtDrainCap));
                    drop(guard);
                } else {
                    drop(guard);
                    reply.tell(Err(ExecuteError::StoppedAtDrainCap));
                }
                assert!(!sent.load(Ordering::SeqCst), "the kept error has the doubt");
                let e = kept(&unreported).unwrap();
                assert!(e.closes_session(), "{e:?}");
                if had_earlier {
                    let want = format!("an earlier statement failed: {}", ExecuteError::Timeout);
                    assert!(
                        matches!(&e, ExecuteError::AnswerLost { reason, .. } if *reason == want),
                        "{e:?}"
                    );
                } else {
                    assert!(matches!(e, ExecuteError::WriteUnconfirmed), "{e:?}");
                }
            }
        }
    }

    #[test]
    fn a_cut_commit_whose_doubt_the_session_told_is_not_doubted_again() {
        let (unreported, sent) = (Unreported::default(), Arc::default());
        let (reply, guard) = commit_answer(&unreported, &sent);
        drop(guard);
        // As a settle does that gave up on the worker.
        sent.store(false, Ordering::SeqCst);
        reply.tell(Err(ExecuteError::StoppedAtDrainCap));
        let e = kept(&unreported);
        assert!(matches!(e, Some(ExecuteError::SessionClosed)), "{e:?}");
    }

    #[test]
    fn a_refused_commit_never_hides_that_the_earlier_error_closed_the_session() {
        for (earlier, doubt) in [
            (ExecuteError::StoppedAtDrainCap, false),
            (ExecuteError::WriteUnconfirmed, true),
        ] {
            let (unreported, said) = (Unreported::default(), earlier.to_string());
            owe(&unreported, earlier);
            owe_commit(&unreported, ExecuteError::database("787", "FOREIGN KEY"));
            let both = kept(&unreported).unwrap();
            assert!(both.closes_session(), "{both:?}");
            assert_eq!(both.write_unconfirmed(), doubt, "{both:?}");
            let text = both.to_string();
            assert!(
                text.contains(&said) && text.contains("FOREIGN KEY (787)"),
                "{text}"
            );
        }
    }
}
