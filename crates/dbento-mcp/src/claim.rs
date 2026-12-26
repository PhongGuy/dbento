//! The one way from a call to its approval. The connection is read again in the hop that uses
//! the approval, so a statement runs only on the connection that was approved.

use std::path::Path;
use std::time::Instant;

use dbento_core::{
    ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, Claim, ConnectionConfig, Engine,
    Fate, TargetMatch,
};

use crate::error::ToolError;
use crate::execute::{Grant, connection_changed, read_only_connection, unavailable};
use crate::server::{DbentoServer, Found};
use crate::wait::{became, maybe_used};

/// A classified call: its request and the engine that said what the statement does.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) request: ApprovalRequest,
    pub(crate) engine: Engine,
}

/// What `claim_now` found.
pub(crate) enum Claimed {
    /// The approval is used; the statement may run once, on this connection.
    Run(Box<Found>, Grant),
    /// The user refused the call, with the reason they gave.
    Denied(Option<String>),
    /// No answer to use.
    Unanswered,
    /// `claim_by` had passed, so nothing was looked at.
    Late,
    /// The client had given up, so nothing was looked at.
    Cancelled,
}

/// The connection as the workspace has it now, if it can still write and is still the target
/// `asked` was filed for; nothing is claimed. Blocks.
pub(crate) fn recheck(
    server: &DbentoServer,
    store: &ApprovalStore,
    asked: &Asked,
) -> Result<Found, ToolError> {
    let found = server.find_now(asked.request.connection())?;
    unchanged(server, store, asked, true, found)
}

/// Uses the answer to `asked`, if there is one, unless `claim_by` passed or the call was
/// `cancelled`. A connection that changed is an error and leaves an approval unspent. Blocks.
pub(crate) fn claim_now(
    server: &DbentoServer,
    store: &ApprovalStore,
    asked: &Asked,
    claim_by: Option<Instant>,
    cancelled: impl Fn() -> bool,
) -> Result<Claimed, ToolError> {
    // Reading the workspace is the slow part, so every check comes after it.
    let found = server.find_now(asked.request.connection())?;
    if claim_by.is_some_and(|by| Instant::now() >= by) {
        return Ok(Claimed::Late);
    }
    if cancelled() {
        return Ok(Claimed::Cancelled);
    }
    // Only a call that waits has a bound, and it filed its request before.
    let found = unchanged(server, store, asked, claim_by.is_some(), found)?;
    let id = asked.request.id();
    let (claim, reason, ticket) = store.claim_run(id).map_err(|e| store_failed(&e))?;
    match claim {
        Claim::Granted => {
            server.reset_no_response(id);
            let id = id.to_owned();
            Ok(Claimed::Run(Box::new(found), Grant { id, ticket }))
        }
        Claim::Denied => {
            server.reset_no_response(id);
            Ok(Claimed::Denied(reason))
        }
        Claim::None => Ok(Claimed::Unanswered),
        // A claim this build does not know must not read as "nobody answered".
        _ => Err(unavailable("the approval store answered an unknown claim")),
    }
}

/// `found`, if it can still write and is still what `asked` was made for; `filed` says whether this
/// call filed it.
fn unchanged(
    server: &DbentoServer,
    store: &ApprovalStore,
    asked: &Asked,
    filed: bool,
    found: Found,
) -> Result<Found, ToolError> {
    let request = &asked.request;
    let name = request.connection();
    if found.conn.read_only() {
        return Err(read_only_connection(name));
    }
    let target = ApprovalTarget::of(&found.conn);
    let same_engine = found.conn.engine() == asked.engine;
    if same_engine && matches!(request.target().compare(&target), TargetMatch::Same) {
        return Ok(found);
    }
    let display = target.display().to_owned();
    match store.fate(request) {
        // A denial is never turned into a fresh request to approve.
        Fate::Denied => {
            server.reset_no_response(request.id());
            Err(denied_then_changed(name, request.id(), &display))
        }
        // An approval for the old target asks again for this one. Another engine may read the
        // statement differently, so there the classification must not be shown to the user.
        // A file that is not there cannot be asked about.
        Fate::Unspent if same_engine && target.is_known() => {
            let new = ApprovalRequest::new(
                request.workspace(),
                name,
                target,
                request.sql(),
                request.writes(),
                request.unguarded().to_vec(),
            );
            store.request(&new).map_err(|e| store_failed(&e))?;
            server.reset_no_response(request.id());
            Err(connection_changed(name, request.id(), &display, new.id()))
        }
        // An identical call can have run the statement, so a retry is not advised. A request that
        // was never filed has an unknown fate too, and that tells of no other call.
        fate if maybe_used(fate) && (filed || fate != Fate::Unknown) => {
            let became = became(request.id(), fate, 0);
            Err(changed_unfiled(name, &display, &became))
        }
        _ => {
            let retry = "This call ran nothing, and no request was filed for the connection as it \
                         is now; retry the identical call.";
            Err(changed_unfiled(name, &display, retry))
        }
    }
}

/// Fails unless connection `name` can still write and is still the one the claim used, `claimed`:
/// opening a session and preparing the statement take time in which the workspace can change.
pub(crate) async fn still_claimed(
    server: &DbentoServer,
    name: &str,
    claimed: &ConnectionConfig,
) -> Result<(), ToolError> {
    let now = server.find(name).await?.conn;
    if now.read_only() {
        return Err(read_only_connection(name));
    }
    let target = ApprovalTarget::of(&now);
    if now.engine() == claimed.engine() && target == ApprovalTarget::of(claimed) {
        return Ok(());
    }
    Err(ToolError::new(
        "connection_changed",
        format!(
            "connection {name:?} changed (target, session or AI settings) before the statement was \
             sent; it now points at {}",
            target.display()
        ),
    ))
}

/// Runs `f` on the approval store off the async runtime.
pub(crate) async fn with_store<T: Send + 'static>(
    dir: &Path,
    f: impl FnOnce(&ApprovalStore) -> Result<T, ToolError> + Send + 'static,
) -> Result<T, ToolError> {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(
        move || f(&ApprovalStore::open(&dir).map_err(|e| store_failed(&e))?),
    )
    .await
    .map_err(|_| unavailable("reading the approvals folder failed"))?
}

/// A failure of the approval store, as the client hears it.
pub(crate) fn store_failed(e: &ApprovalError) -> ToolError {
    unavailable(&e.to_string())
}

/// The answer when connection `name`'s database file could not be told, so no request was filed.
pub(crate) fn unreached(name: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "the database file of connection {name:?} changed while it was opened, or its identity \
             cannot be read, so no approval was asked for and nothing ran; retry the identical call"
        ),
    )
}

/// The answer when the user denied request `old` and its connection has since changed.
fn denied_then_changed(name: &str, old: &str, display: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "the user denied request {old} for connection {name:?}, and the connection has \
             since changed (it now points at {display}); this call ran nothing. Do not retry it \
             unchanged."
        ),
    )
    .with_request_id(old)
}

/// The answer when the connection changed with no approval to ask again for; `next` says what that
/// leaves the client.
fn changed_unfiled(name: &str, display: &str, next: &str) -> ToolError {
    ToolError::new(
        "connection_changed",
        format!(
            "connection {name:?} changed while this call was being checked; it now points at \
             {display}. {next}"
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dbento_core::{MemoryEnvTargets, MemoryStore, Writes};

    use super::*;
    use crate::McpOptions;

    #[test]
    fn a_late_or_cancelled_claim_looks_at_no_answer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("app.db"), "").unwrap();
        let options = McpOptions::new(dir.path()).env_targets(Arc::new(MemoryEnvTargets::new()));
        let server = DbentoServer::new(options, Arc::new(MemoryStore::new())).unwrap();
        let store = ApprovalStore::open(&dir.path().join("approvals")).unwrap();
        let conn = server.find_now("lite").unwrap().conn;
        let request = ApprovalRequest::new(
            server.root(),
            "lite",
            ApprovalTarget::of(&conn),
            "DELETE FROM t",
            Writes::Yes,
            vec![],
        );
        let asked = Asked {
            request,
            engine: conn.engine(),
        };
        let claim = |by, cancelled| claim_now(&server, &store, &asked, by, || cancelled).unwrap();
        assert!(matches!(claim(None, false), Claimed::Unanswered));
        assert!(matches!(claim(None, true), Claimed::Cancelled));
        let now = Some(Instant::now());
        assert!(matches!(claim(now, false), Claimed::Late));
    }
}
