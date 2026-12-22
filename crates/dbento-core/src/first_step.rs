//! A statement's first-step answer when its `execute` caller may be gone: a kept failure
//! (a write's, or on SQLite also transaction control's) that nobody is left to read waits in
//! the session's slot for `settle` or `close`, and a read's never does. SQLite and DuckDB share it.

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

/// The worker's answer to `Execute`: the result's columns, or its first step's failure.
pub(crate) type FirstReply = oneshot::Sender<Result<Vec<ColumnInfo>, StepFailed>>;

/// Answers a first step's failure; a kept failure that nobody is left to read is owed.
pub(crate) fn fail_first(reply: FirstReply, failed: StepFailed, unreported: &Unreported) {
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
pub(crate) struct FirstStep {
    wait: oneshot::Receiver<Result<Vec<ColumnInfo>, StepFailed>>,
    unreported: Unreported,
    read: bool,
}

impl FirstStep {
    pub(crate) fn new(
        wait: oneshot::Receiver<Result<Vec<ColumnInfo>, StepFailed>>,
        unreported: &Unreported,
    ) -> Self {
        FirstStep {
            wait,
            unreported: Arc::clone(unreported),
            read: false,
        }
    }

    /// Waits for the first step; once its answer is read the caller owns any failure.
    pub(crate) async fn answer(mut self) -> Result<Vec<ColumnInfo>, ExecuteError> {
        let answer = (&mut self.wait).await;
        self.read = true;
        answer
            .map_err(|_| ExecuteError::SessionClosed)?
            .map_err(|f| f.error)
    }
}

impl Drop for FirstStep {
    fn drop(&mut self) {
        if self.read {
            return;
        }
        self.wait.close();
        if let Ok(Err(StepFailed {
            error,
            keeps_failure: true,
        })) = self.wait.try_recv()
        {
            owe(&self.unreported, error);
        }
    }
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
        let (reply, wait) = oneshot::channel();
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
        let (reply, wait) = oneshot::channel();
        drop(FirstStep::new(wait, &unreported));
        fail_first(reply, write(ExecuteError::Timeout), &unreported);
        assert!(matches!(kept(&unreported), Some(ExecuteError::Timeout)));
    }

    #[test]
    fn a_read_failure_is_never_kept() {
        let unreported = Unreported::default();
        let (reply, wait) = oneshot::channel();
        let guard = FirstStep::new(wait, &unreported);
        fail_first(
            reply,
            StepFailed::read(ExecuteError::Cancelled),
            &unreported,
        );
        drop(guard);
        let (reply, wait) = oneshot::channel();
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
        let (reply, wait) = oneshot::channel();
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
}
