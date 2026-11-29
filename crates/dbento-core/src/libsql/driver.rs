//! The libsql session: one `Shared` holds the client, the token's scope and the server-side
//! state, which keeps a baton only while the server has a transaction open.
// The lib tests reach none of the statement path that reads these yet.
#![cfg_attr(test, allow(dead_code))]

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::json;
use tokio::sync::watch;

use super::client::Client;
use super::probe::{Scope, probe};
use crate::introspect::{ColumnMeta, IntrospectError, RelationList, RelationRef, SchemaInfo};
use crate::session::{
    CancelHandle, ConnectError, ConnectParams, Driver, ExecuteError, ExtendError, Limits, Prepared,
    ReadOnlyEnforcement, StreamItem,
};
use crate::value::ColumnInfo;

/// Why a session whose transaction state cannot be known has ended.
pub(crate) const STATE_UNREAD: &str =
    "the transaction state could not be read; any open transaction is rolled back";

/// How long a best-effort `close` of a held stream may take.
const CLOSE_BOUND: Duration = Duration::from_secs(2);

const NOT_YET: &str = "libSQL statements are not available in this build yet";

/// How a session ended: later calls answer `SessionClosed`, or `SessionEnded { reason }`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Closed,
    Ended(&'static str),
}

impl End {
    pub(crate) fn error(self) -> ExecuteError {
        match self {
            End::Closed => ExecuteError::SessionClosed,
            End::Ended(reason) => ExecuteError::SessionEnded {
                reason: reason.to_owned(),
            },
        }
    }
}

/// The session's server-side state. A baton is held only while the server has a transaction open.
#[derive(Debug)]
pub(crate) enum State {
    /// No statement running; `baton` is `Some` only inside a server transaction.
    Idle {
        baton: Option<String>,
    },
    /// A `LibsqlStream` owns the cursor and the baton it was sent on.
    Streaming,
    Ended(End),
}

pub(crate) struct Shared {
    pub(crate) client: Client,
    pub(crate) scope: Scope,
    /// Requested (config or caller) or forced by a ReadOnly token scope.
    pub(crate) read_only: bool,
    pub(crate) timeout: Option<Duration>,
    pub(crate) cancel: Arc<LibsqlCancel>,
    /// A `std::sync::Mutex`, never held across an `.await`: take, work, put back.
    pub(crate) state: Mutex<State>,
    /// Mirrors `State::Ended` for `closed()`; written only by `end`.
    pub(crate) ended: watch::Sender<Option<End>>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The one way into `Ended`; a second call keeps the first end.
    pub(crate) fn end(&self, end: End) {
        // The state decides which end stands, and the watch publishes that one.
        let first = {
            let mut state = self.state();
            match *state {
                State::Ended(first) => first,
                State::Idle { .. } | State::Streaming => {
                    *state = State::Ended(end);
                    end
                }
            }
        };
        self.ended.send_if_modified(|slot| {
            let unset = slot.is_none();
            if unset {
                *slot = Some(first);
            }
            unset
        });
    }

    /// Takes the idle baton, leaving `Streaming`; an ended session gives its `End::error`.
    pub(crate) fn take_idle(&self) -> Result<Option<String>, ExecuteError> {
        let mut state = self.state();
        match std::mem::replace(&mut *state, State::Streaming) {
            State::Idle { baton } => Ok(baton),
            State::Ended(end) => {
                *state = State::Ended(end);
                Err(end.error())
            }
            // Only a lost stream or call leaves `Streaming` with no owner, so its baton is gone.
            State::Streaming => {
                drop(state);
                let end = End::Ended(STATE_UNREAD);
                self.end(end);
                Err(end.error())
            }
        }
    }

    /// Leaves `Streaming` for `Idle { baton }`; no effect once ended.
    pub(crate) fn put_idle(&self, baton: Option<String>) {
        let mut state = self.state();
        match *state {
            State::Idle { .. } | State::Streaming => *state = State::Idle { baton },
            State::Ended(_) => {}
        }
    }
}

pub(crate) struct LibsqlDriver {
    pub(crate) shared: Arc<Shared>,
}

pub(crate) struct LibsqlScript;

pub(crate) struct LibsqlStream;

/// Cancels by generation: `cancel` bumps it, `settle` spends it.
#[derive(Debug)]
pub(crate) struct LibsqlCancel {
    generation: watch::Sender<u64>,
    spent: AtomicU64,
}

impl LibsqlCancel {
    pub(crate) fn new() -> Self {
        LibsqlCancel {
            generation: watch::Sender::new(0),
            spent: AtomicU64::new(0),
        }
    }

    pub(crate) fn cancel(&self) {
        // `send_modify` counts the cancel even with no statement listening.
        self.generation.send_modify(|g| *g += 1);
    }

    pub(crate) fn spend(&self) {
        let generation = *self.generation.borrow();
        self.spent.store(generation, Ordering::Relaxed);
    }

    /// `Err(Cancelled)` at once for an unspent cancel, or when one arrives while `f` runs, which
    /// drops `f`.
    pub(crate) async fn guard<F: Future>(&self, f: F) -> Result<F::Output, ExecuteError> {
        let mut generation = self.generation.subscribe();
        // Discards `wait_for`'s reply here: it holds the channel's lock, which `spend` needs.
        let cancelled = async {
            let unspent = |g: &u64| *g != self.spent.load(Ordering::Relaxed);
            let _ = generation.wait_for(unspent).await;
        };
        // Biased so an unspent cancel wins before `f` is first polled, and nothing is sent.
        tokio::select! {
            biased;
            () = cancelled => {
                self.spend();
                Err(ExecuteError::Cancelled)
            }
            out = f => Ok(out),
        }
    }
}

impl LibsqlDriver {
    /// Resolves once the session has ended; cancel-safe.
    pub(crate) async fn closed(&self) {
        let mut ended = self.shared.ended.subscribe();
        let _ = ended.wait_for(Option::is_some).await;
    }
}

impl Driver for LibsqlDriver {
    type Script = LibsqlScript;
    type Stream = LibsqlStream;

    async fn connect(params: ConnectParams<'_>) -> Result<Self, ConnectError> {
        let client = Client::new(params.conn, params.secret)?;
        let scope = probe(&client).await?;
        Ok(LibsqlDriver {
            shared: Arc::new(Shared {
                client,
                scope,
                read_only: params.read_only || scope == Scope::ReadOnly,
                timeout: params.timeout,
                cancel: Arc::new(LibsqlCancel::new()),
                state: Mutex::new(State::Idle { baton: None }),
                ended: watch::Sender::new(None),
            }),
        })
    }

    fn start_script(&mut self, _sql: &str) -> LibsqlScript {
        LibsqlScript
    }

    async fn prepare_next(_script: &mut LibsqlScript) -> Option<Result<Prepared, ExecuteError>> {
        Some(Err(ExecuteError::Unsupported {
            reason: NOT_YET.to_owned(),
        }))
    }

    async fn is_last(_script: &mut LibsqlScript) -> bool {
        true
    }

    async fn execute(
        _script: &mut LibsqlScript,
        _limits: Limits,
    ) -> Result<(Vec<ColumnInfo>, LibsqlStream), ExecuteError> {
        Err(ExecuteError::Unsupported {
            reason: NOT_YET.to_owned(),
        })
    }

    async fn next_event(_stream: &mut LibsqlStream) -> Result<StreamItem, ExecuteError> {
        Err(ExecuteError::SessionClosed)
    }

    fn extend(_stream: &mut LibsqlStream, _more: Option<u64>) -> Result<(), ExtendError> {
        Err(ExtendError::NotParked)
    }

    fn cancel_handle(&self) -> CancelHandle {
        CancelHandle::libsql(Arc::clone(&self.shared.cancel))
    }

    async fn settle(&mut self) -> Result<(), ExecuteError> {
        Ok(())
    }

    async fn close(self) -> Result<(), ExecuteError> {
        // A held baton names an open transaction: closing its stream rolls it back at once.
        let baton = match &mut *self.shared.state() {
            State::Idle { baton } => baton.take(),
            State::Streaming | State::Ended(_) => None,
        };
        if let Some(baton) = baton {
            let close = [json!({"type": "close"})];
            let call = self.shared.client.pipeline(Some(baton.as_str()), &close);
            let _ = tokio::time::timeout(CLOSE_BOUND, call).await;
        }
        self.shared.end(End::Closed);
        Ok(())
    }

    async fn schemas(&mut self) -> Result<Vec<SchemaInfo>, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL schemas",
        })
    }

    async fn relations(&mut self, _schema: &str) -> Result<RelationList, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL tables",
        })
    }

    async fn columns(&mut self, _rel: &RelationRef) -> Result<Vec<ColumnMeta>, IntrospectError> {
        Err(IntrospectError::Unsupported {
            what: "libSQL columns",
        })
    }

    fn read_only_level(&self, requested: bool) -> Option<ReadOnlyEnforcement> {
        if self.shared.scope == Scope::ReadOnly {
            Some(ReadOnlyEnforcement::Database)
        } else {
            requested.then_some(ReadOnlyEnforcement::BestEffort)
        }
    }
}
