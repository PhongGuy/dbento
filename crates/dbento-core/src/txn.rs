//! Manual transaction control: the state a session reports and why `begin`, `commit` or
//! `rollback` did nothing or failed.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::ExecuteError;

/// Whether the session is inside a transaction block, as the engine last reported it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnState {
    /// No transaction block is open; every statement commits on its own.
    Idle,
    /// A transaction block is open and healthy.
    Open,
    /// A transaction block is open but a statement in it failed; only a rollback ends it.
    Failed,
    /// The engine gives no signal, or the session is closed.
    Unknown,
}

impl TxnState {
    /// Maps a Postgres ReadyForQuery status byte; anything else, including the `0` seen
    /// before the first ReadyForQuery, is `Unknown`.
    pub(crate) fn from_ready_status(byte: u8) -> TxnState {
        match byte {
            b'I' => TxnState::Idle,
            b'T' => TxnState::Open,
            b'E' => TxnState::Failed,
            _ => TxnState::Unknown,
        }
    }
}

/// One session's transaction state, published by its driver before anything tells a
/// caller that a statement, stream or job ended, and read without I/O.
// The state is kept as its Postgres ready-status byte so one decoder serves every engine.
#[derive(Debug, Clone)]
pub(crate) struct TxnCell(Arc<AtomicU8>);

impl TxnCell {
    pub(crate) fn new(state: TxnState) -> TxnCell {
        TxnCell(Arc::new(AtomicU8::new(ready_status(state))))
    }

    pub(crate) fn publish(&self, state: TxnState) {
        self.0.store(ready_status(state), Ordering::Release);
    }

    pub(crate) fn get(&self) -> TxnState {
        TxnState::from_ready_status(self.0.load(Ordering::Acquire))
    }

    /// Marks the session closed, so the state reads `Unknown` from now on.
    pub(crate) fn close(&self) {
        self.publish(TxnState::Unknown);
    }
}

/// The inverse of `TxnState::from_ready_status`; `Unknown` is the unset `0`.
fn ready_status(state: TxnState) -> u8 {
    match state {
        TxnState::Idle => b'I',
        TxnState::Open => b'T',
        TxnState::Failed => b'E',
        TxnState::Unknown => 0,
    }
}

/// Why `begin`, `commit` or `rollback` did nothing or failed.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum TxnError {
    /// The session is read-only or the AI's, so it may not open a transaction.
    #[error("a read-only session cannot open a transaction")]
    ReadOnly,
    /// The engine has no manual transaction control in Dbento.
    #[error("this engine does not support manual transactions")]
    Unsupported,
    /// `begin` found a transaction already open.
    #[error("a transaction is already open")]
    AlreadyOpen,
    /// `commit` or `rollback` found no transaction open.
    #[error("no transaction is open")]
    NotOpen,
    /// `commit` found the transaction failed and sent nothing.
    #[error("the transaction failed; roll it back")]
    Failed,
    /// The COMMIT was sent but the session ended before its answer arrived.
    #[error("the connection broke during COMMIT, so whether it committed is unknown")]
    CommitUnknown(#[source] ExecuteError),
    /// The session failed while settling or running the transaction command.
    #[error(transparent)]
    Session(#[from] ExecuteError),
}

/// What a settle before a transaction command means for that command. An earlier statement's
/// drain error is that statement's; only a lost session or a refused send counts, and a capped drain,
/// an escape from the read-only transaction or an end for an earlier stop keeps its own reason.
pub(crate) fn settled_for_txn(settled: Result<(), ExecuteError>) -> Result<(), TxnError> {
    match settled {
        Err(e @ (ExecuteError::StoppedAtDrainCap | ExecuteError::ReadOnlyEscaped)) => Err(e.into()),
        Err(e) if e.is_stop_pending() || e.is_ended_for_stop() => Err(e.into()),
        Err(e) if e.closes_session() => Err(ExecuteError::SessionClosed.into()),
        Ok(()) | Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{TxnCell, TxnState};

    #[test]
    fn a_settle_that_met_an_escape_tells_it_to_the_transaction_command() {
        use crate::{ExecuteError, TxnError};
        let told = super::settled_for_txn(Err(ExecuteError::ReadOnlyEscaped));
        assert!(
            matches!(told, Err(TxnError::Session(ExecuteError::ReadOnlyEscaped))),
            "{told:?}"
        );
    }

    #[test]
    fn a_settle_that_met_a_stop_on_its_way_refuses_the_transaction_command() {
        use crate::{ExecuteError, TxnError};
        for stranded in [false, true] {
            let told = super::settled_for_txn(Err(ExecuteError::StopPending { stranded }));
            assert!(
                matches!(told, Err(TxnError::Session(ExecuteError::StopPending { stranded: s }))
                    if s == stranded),
                "{told:?}"
            );
        }
    }

    #[test]
    fn ready_status_bytes_map_to_states() {
        assert_eq!(TxnState::from_ready_status(b'I'), TxnState::Idle, "idle");
        assert_eq!(TxnState::from_ready_status(b'T'), TxnState::Open, "open");
        assert_eq!(
            TxnState::from_ready_status(b'E'),
            TxnState::Failed,
            "failed"
        );
        assert_eq!(TxnState::from_ready_status(0), TxnState::Unknown, "unset");
    }

    #[test]
    fn a_cell_reads_what_was_published_and_unknown_once_closed() {
        let cell = TxnCell::new(TxnState::Idle);
        let seen = cell.clone();
        assert_eq!(seen.get(), TxnState::Idle);
        for state in [
            TxnState::Open,
            TxnState::Failed,
            TxnState::Idle,
            TxnState::Open,
        ] {
            cell.publish(state);
            assert_eq!(seen.get(), state, "{state:?}");
        }
        cell.close();
        assert_eq!(seen.get(), TxnState::Unknown);
    }
}
