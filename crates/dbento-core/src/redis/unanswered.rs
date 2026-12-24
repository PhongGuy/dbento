//! Whether the session still waits for the answer of a write it sent, so that losing the
//! connection leaves the write's fate unknown.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the session owes a warning for, the signal that keeps an idle loss from raising it, and what an open
/// transaction holds.
#[derive(Debug, Default)]
pub(crate) struct Unanswered {
    /// The statement under way may have saved something, and no reply has come.
    own: AtomicBool,
    /// A statement before it, whose caller went away, may have.
    earlier: AtomicBool,
    /// Set once redis-rs has noticed that the connection is gone; see `disconnected`.
    disconnected: Arc<AtomicBool>,
    queue: Mutex<Queue>,
}

impl Unanswered {
    /// The signal for the connection's own driver to set when the connection is gone.
    pub(crate) fn disconnected(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.disconnected)
    }

    /// A statement starts, so what the one before it left unanswered is an earlier debt.
    pub(crate) fn starting(&self) {
        if self.own.swap(false, Ordering::SeqCst) {
            self.earlier.store(true, Ordering::SeqCst);
        }
    }

    /// Notes the command `name`, handed to the connection now; `may_write` is whether it could
    /// change data on its own. A connection already known to be gone sends nothing.
    pub(crate) fn sending(&self, name: &[u8], may_write: bool) {
        if self.disconnected.load(Ordering::SeqCst) {
            return;
        }
        if self.queue().sending(name, may_write) {
            self.own.store(true, Ordering::SeqCst);
        }
    }

    /// A reply came. Replies keep the order of their commands, so every earlier one was answered.
    pub(crate) fn answered(&self) {
        self.own.store(false, Ordering::SeqCst);
        self.earlier.store(false, Ordering::SeqCst);
    }

    /// The statement under way was stopped, which has its own words for its fate; an earlier
    /// debt stays.
    pub(crate) fn stopped(&self) {
        self.own.store(false, Ordering::SeqCst);
    }

    /// The server answered `MULTI` with `OK`, so a new transaction is open.
    pub(crate) fn multi_opened(&self) {
        *self.queue() = Queue::Reads;
    }

    /// The server refused a `MULTI` sent outside a transaction.
    pub(crate) fn multi_refused(&self) {
        self.queue().multi_refused();
    }

    /// The server answered a command with `QUEUED`, which only an open transaction does.
    pub(crate) fn queued(&self, may_write: bool) {
        self.queue().queued(may_write);
    }

    /// The server refused a command it would have queued, so the transaction can only abort.
    pub(crate) fn refused(&self) {
        self.queue().refused();
    }

    /// Whether a warning is owed; it is told once, so asking spends it.
    pub(crate) fn take(&self) -> bool {
        let own = self.own.swap(false, Ordering::SeqCst);
        self.earlier.swap(false, Ordering::SeqCst) || own
    }

    /// Whether the connection is gone with a write unanswered, before any call has met the loss.
    pub(crate) fn lost(&self) -> bool {
        let owed = self.own.load(Ordering::SeqCst) || self.earlier.load(Ordering::SeqCst);
        owed && self.disconnected.load(Ordering::SeqCst)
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
    /// Holds a refused command, so `EXEC` applies nothing.
    Aborted,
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
            Queue::Aborted => false,
        }
    }

    fn queued(&mut self, may_write: bool) {
        match *self {
            Queue::Closed | Queue::Reads if may_write => *self = Queue::Writes,
            Queue::Closed => *self = Queue::Reads,
            Queue::Reads | Queue::Writes | Queue::Aborted => {}
        }
    }

    fn refused(&mut self) {
        if *self != Queue::Closed {
            *self = Queue::Aborted;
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
