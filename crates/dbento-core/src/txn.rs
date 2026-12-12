//! Manual transaction control: the state a session reports and why `begin`, `commit` or
//! `rollback` did nothing or failed.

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

#[cfg(test)]
mod tests {
    use super::TxnState;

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
}
