//! Whether the session still waits for the answer of a write it sent, so that losing the
//! connection leaves the write's fate unknown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// The session's one flag, the signal that keeps an idle loss from raising it, and what an open
/// transaction holds.
#[derive(Debug, Default)]
pub(crate) struct Unanswered {
    open: AtomicBool,
    /// Set once redis-rs has noticed that the connection is gone; see `disconnected`.
    disconnected: Arc<AtomicBool>,
    queue: Mutex<Queue>,
}

impl Unanswered {
    /// The signal for the connection's own driver to set when the connection is gone.
    pub(crate) fn disconnected(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.disconnected)
    }

    /// Notes the command `name`, handed to the connection now; `may_write` is whether it could
    /// change data on its own. A connection already known to be gone sends nothing.
    pub(crate) fn sending(&self, name: &[u8], may_write: bool) {
        if self.disconnected.load(Ordering::SeqCst) {
            return;
        }
        if self.queue().sending(name, may_write) {
            self.open.store(true, Ordering::SeqCst);
        }
    }

    /// A reply came. Replies keep the order of their commands, so every earlier one was answered.
    pub(crate) fn answered(&self) {
        self.open.store(false, Ordering::SeqCst);
    }

    /// The server refused a `MULTI` sent outside a transaction.
    pub(crate) fn multi_refused(&self) {
        self.queue().multi_refused();
    }

    /// Whether a warning is owed; it is told once, so asking spends it.
    pub(crate) fn take(&self) -> bool {
        self.open.swap(false, Ordering::SeqCst)
    }

    /// Whether the connection is gone with a write unanswered, before any call has met the loss.
    pub(crate) fn lost(&self) -> bool {
        self.open.load(Ordering::SeqCst) && self.disconnected.load(Ordering::SeqCst)
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The server's transaction queue, followed as commands are sent: the server runs them in that
/// order, so a command whose caller went away before its reply still counts.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Queue {
    #[default]
    Closed,
    /// Holds nothing that may write; dies with the connection.
    Reads,
    /// Holds a command that may write, which only `EXEC` applies.
    Writes,
}

impl Queue {
    /// Follows `name` and returns whether it could itself save changes.
    fn sending(&mut self, name: &[u8], may_write: bool) -> bool {
        let is = |word: &str| name.eq_ignore_ascii_case(word.as_bytes());
        if is("EXEC") {
            return std::mem::take(self) == Queue::Writes;
        }
        if is("DISCARD") {
            *self = Queue::Closed;
            return false;
        }
        match *self {
            Queue::Closed if is("MULTI") => {
                *self = Queue::Reads;
                false
            }
            Queue::Closed => may_write,
            Queue::Reads | Queue::Writes => {
                if may_write {
                    *self = Queue::Writes;
                }
                false
            }
        }
    }

    /// Nothing was queued if `MULTI` was refused; a queue that holds writes was open before it.
    fn multi_refused(&mut self) {
        if *self == Queue::Reads {
            *self = Queue::Closed;
        }
    }
}

#[cfg(test)]
mod tests;
