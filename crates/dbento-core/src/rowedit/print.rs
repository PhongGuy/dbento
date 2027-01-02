//! The settings a session prints keys under, and the looks a script takes at them: one before its
//! statement runs and one behind the statement's last row.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::task::JoinHandle;

/// How long `PrintCheck::alike` waits for an answer that follows rows already read.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The session settings that shape the text of keys and values.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrintSettings {
    pub(crate) values: Vec<(String, String)>,
}

impl PrintSettings {
    /// Whether there is nothing to compare, as on an engine that is not looked at.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Whether a script prints its rows under the settings expected of it; see `Session::check_print`.
#[derive(Debug)]
pub struct PrintCheck {
    like: PrintSettings,
    looks: PrintLooks,
}

/// What the script noted, shared with its driver.
pub(crate) type PrintLooks = Arc<Mutex<Looks>>;

#[derive(Debug, Default)]
pub(crate) struct Looks {
    /// What was found just ahead of the statement; None while it has sent no rows, or when it
    /// runs in an open block, whose rows never take a save.
    pub(crate) before: Option<Option<PrintSettings>>,
    /// The answer behind the last row; None when the server gave none.
    pub(crate) after: Option<JoinHandle<Option<PrintSettings>>>,
    /// Nothing the statement names could change a setting as it runs.
    pub(crate) steady: bool,
    /// The statement ran to its end. One that failed or was cancelled takes its changes to the
    /// settings back, so the look behind it does not tell how its rows were printed.
    pub(crate) completed: bool,
    /// Dbento itself closed the connection on the unread rest.
    pub(crate) let_go: bool,
    /// Steady, on an engine where that alone answers for the rows however their statement ends.
    pub(crate) sure: bool,
}

impl PrintCheck {
    pub(crate) fn new(like: PrintSettings, looks: PrintLooks) -> Self {
        Self { like, looks }
    }

    /// Whether the settings are known to differ, or not to be known, once the rows begin.
    pub fn differs(&self) -> bool {
        self.differs_in(&lock(&self.looks))
    }

    /// Whether every row is known to print as expected once the rows begin.
    pub fn steady(&self) -> bool {
        let looks = lock(&self.looks);
        looks.steady && looks.before.as_ref().is_some_and(|s| self.fits(s.as_ref()))
    }

    /// Whether the rows printed as expected; asked once the result has ended. Without a second
    /// look they did only when Dbento itself closed the connection on a steady statement.
    pub async fn alike(self) -> bool {
        let steady = self.steady();
        let (after, let_go) = {
            let mut looks = lock(&self.looks);
            if looks.before.is_none() {
                return true;
            }
            if looks.sure {
                return steady;
            }
            (looks.after.take(), looks.let_go)
        };
        let Some(after) = after.filter(|_| !let_go) else {
            return steady && let_go;
        };
        let found = tokio::time::timeout(ANSWER_WAIT, after).await;
        let completed = lock(&self.looks).completed;
        matches!(found, Ok(Ok(found)) if self.fits(found.as_ref()))
            && !self.differs()
            && (completed || steady)
    }

    /// Whether only a second look can still tell, and none was sent.
    pub(crate) fn wants_look(&self) -> bool {
        let looks = lock(&self.looks);
        looks.before.is_some() && !looks.sure && looks.after.is_none() && !self.differs_in(&looks)
    }

    /// As `alike`, for a second look that `found` this.
    pub(crate) fn alike_as(&self, found: Option<&PrintSettings>) -> bool {
        self.fits(found) && !self.differs()
    }

    fn differs_in(&self, looks: &Looks) -> bool {
        (looks.before.as_ref()).is_some_and(|s| !self.fits(s.as_ref()))
    }

    fn fits(&self, found: Option<&PrintSettings>) -> bool {
        found == Some(&self.like)
    }
}

pub(crate) fn lock(looks: &PrintLooks) -> MutexGuard<'_, Looks> {
    looks.lock().unwrap_or_else(PoisonError::into_inner)
}
