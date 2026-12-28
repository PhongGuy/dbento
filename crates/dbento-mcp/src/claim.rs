//! The one way from a call to its approval. The connection is read again in the hop that uses
//! the approval, so a statement runs only on the connection that was approved.

use std::path::Path;
use std::time::Instant;

use dbento_core::{
    ApprovalError, ApprovalRequest, ApprovalStore, ApprovalTarget, Claim, ConnectionConfig, Engine,
    Fate, SessionReached, TargetMatch,
};

use crate::error::ToolError;
use crate::execute::{Grant, connection_changed, read_only_connection, reason_text, unavailable};
use crate::server::{DbentoServer, Found, reading_failed};
use crate::wait::{became, maybe_used};

/// A classified call: its request and the engine that said what the statement does.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) request: ApprovalRequest,
    pub(crate) engine: Engine,
}

/// What a call is told about the user's denial of it.
#[derive(Default)]
pub(crate) struct Denial {
    /// The reason the user gave.
    pub(crate) reason: Option<String>,
    /// An identical call was approved before the denial and may have run the statement.
    pub(crate) maybe_ran: bool,
}

impl Denial {
    /// The denial of `request`, whichever call took it. `filed` says whether this call filed the
    /// request. Only reads: the denial itself was judged before.
    pub(crate) fn of(store: &ApprovalStore, request: &ApprovalRequest, filed: bool) -> Denial {
        Denial::taken(store.denial_reason(request), store, request, filed)
    }

    /// As `of`, with the `reason` that came with the denial this call took.
    fn taken(
        reason: Option<String>,
        store: &ApprovalStore,
        request: &ApprovalRequest,
        filed: bool,
    ) -> Denial {
        // A waiting call is told only of an approval given since it asked. One that just arrived
        // is newer than any answer and may be a retry, so it is told of every approval on record.
        let maybe_ran = store
            .last_approval(request.id())
            .is_some_and(|at| !filed || at >= request.time());
        Denial { reason, maybe_ran }
    }
}

/// What `claim_now` found.
pub(crate) enum Claimed {
    /// The approval is used; the statement may run once, on this connection.
    Run(Box<Found>, Grant),
    /// The user refused the call.
    Denied(Denial),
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
    let filed = claim_by.is_some();
    let found = unchanged(server, store, asked, filed, found)?;
    let id = asked.request.id();
    let (claim, reason, ticket) = store.claim_run(id).map_err(|e| store_failed(&e))?;
    match claim {
        Claim::Granted => {
            server.reset_no_response(id);
            let grant = Grant {
                id: id.to_owned(),
                ticket,
                approved: Box::new(asked.request.clone()),
            };
            Ok(Claimed::Run(Box::new(found), grant))
        }
        Claim::Denied => {
            server.reset_no_response(id);
            let denial = Denial::taken(reason, store, &asked.request, filed);
            Ok(Claimed::Denied(denial))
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
    // What only a session can tell is left to the run's own session, before anything is sent.
    if same_engine
        && matches!(
            request.target().compare(&target),
            TargetMatch::Same | TargetMatch::NeedsSession
        )
    {
        return Ok(found);
    }
    let display = target.display().to_owned();
    match store.fate(request) {
        // A denial is never turned into a fresh request to approve.
        Fate::Denied => {
            server.reset_no_response(request.id());
            let denial = Denial::of(store, request, filed);
            Err(denied_then_changed(name, request.id(), &display, denial))
        }
        // An approval for the old target asks again for this one. Another engine may read the
        // statement differently, so there the classification must not be shown to the user.
        // A missing file, or a route no session has told yet, cannot be asked about.
        Fate::Unspent if same_engine && target.is_known() => {
            let new = refile(store, request, target)?;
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

/// The target to file a request for: `conn` as this call's own session reached it. Fails when the
/// session could not tell. Blocks.
pub(crate) fn filed_target(
    store: &ApprovalStore,
    conn: &ConnectionConfig,
    reached: &SessionReached,
) -> Result<ApprovalTarget, ToolError> {
    let target = store
        .target_of(conn, reached)
        .map_err(|e| store_failed(&e))?;
    if target.is_known() {
        Ok(target)
    } else {
        Err(unreached(conn))
    }
}

/// Files the call of `old` again, for `target`.
fn refile(
    store: &ApprovalStore,
    old: &ApprovalRequest,
    target: ApprovalTarget,
) -> Result<ApprovalRequest, ToolError> {
    let new = ApprovalRequest::new(
        old.workspace(),
        old.connection(),
        target,
        old.sql(),
        old.writes(),
        old.unguarded().to_vec(),
    );
    store.request(&new).map_err(|e| store_failed(&e))?;
    Ok(new)
}

/// Fails unless the run's own session, which found `reached` on `conn`, is on the target that
/// `approved` was approved for. The approval is spent by now, so another target that can be told
/// is asked about at once.
pub(crate) async fn reached_approved(
    server: &DbentoServer,
    conn: &ConnectionConfig,
    approved: &ApprovalRequest,
    reached: SessionReached,
) -> Result<(), ToolError> {
    let Some(dir) = server.approvals() else {
        return Err(unavailable("this server has no approvals folder").into_not_run(approved.id()));
    };
    let (conn, old) = (conn.clone(), approved.clone());
    let elsewhere = with_store(dir, move |store| {
        let target = store
            .target_of(&conn, &reached)
            .map_err(|e| store_failed(&e))?;
        // Only proof of the approved target lets the statement go on.
        if matches!(old.target().compare(&target), TargetMatch::Same) {
            return Ok(None);
        }
        let display = target.display().to_owned();
        let new = if target.is_known() {
            Some(refile(store, &old, target)?)
        } else {
            None
        };
        let new = new.as_ref().map(ApprovalRequest::id);
        Ok(Some(ran_elsewhere(&old, &display, new)))
    })
    .await
    .map_err(|e| e.into_not_run(approved.id()))?;
    elsewhere.map_or(Ok(()), Err)
}

/// Fails unless the connection of `approved` can still write, on `engine`, and is still the target
/// that was approved: opening a session and preparing the statement take time in which the
/// workspace, or the file it names, can change. Call it only after `reached_approved` passed.
pub(crate) async fn still_claimed(
    server: &DbentoServer,
    approved: &ApprovalRequest,
    engine: Engine,
) -> Result<(), ToolError> {
    let (server, approved) = (server.clone(), approved.clone());
    // Reading the workspace and the file's identity both block.
    tokio::task::spawn_blocking(move || {
        let name = approved.connection();
        let now = server.find_now(name)?.conn;
        if now.read_only() {
            return Err(read_only_connection(name));
        }
        let target = ApprovalTarget::of(&now);
        // `NeedsSession` may pass only because this very session was already found on the approved
        // target.
        if now.engine() == engine
            && matches!(
                approved.target().compare(&target),
                TargetMatch::Same | TargetMatch::NeedsSession
            )
        {
            return Ok(());
        }
        Err(ToolError::new(
            "connection_changed",
            format!(
                "connection {name:?} changed (target, session or AI settings, or what it points \
                 at) before the statement was sent; it now points at {}",
                target.display()
            ),
        ))
    })
    .await
    .map_err(|_| reading_failed())?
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

/// The answer when what `conn` reaches could not be told, so no request was filed.
fn unreached(conn: &ConnectionConfig) -> ToolError {
    let name = conn.name();
    let why = if conn.file_path().is_some() {
        format!(
            "the database file of connection {name:?} changed while it was opened, or its identity \
             cannot be read"
        )
    } else {
        format!("what connection {name:?} reaches could not be told")
    };
    ToolError::new(
        "connection_changed",
        format!("{why}, so no approval was asked for and nothing ran; retry the identical call"),
    )
}

/// The answer when the session of the run approved as `old` reached another target, `display`,
/// which was filed as request `new` when it could be told.
fn ran_elsewhere(old: &ApprovalRequest, display: &str, new: Option<&str>) -> ToolError {
    let next = match new {
        Some(id) => format!(
            "ask the user to approve request {id} in the Dbento app, then retry the identical call"
        ),
        None => "retry the identical call".to_owned(),
    };
    let e = ToolError::new(
        "connection_changed",
        format!(
            "what connection {:?} points at changed after request {} was filed, so the \
             statement was not sent and nothing ran; that approval is spent. It now points at \
             {display}; {next}",
            old.connection(),
            old.id()
        ),
    );
    match new {
        Some(id) => e.with_request_id(id),
        None => e,
    }
}

/// The answer when the user denied request `old` and its connection has since changed.
fn denied_then_changed(name: &str, old: &str, display: &str, denial: Denial) -> ToolError {
    let Denial { reason, maybe_ran } = denial;
    let because = reason_text(reason.as_deref());
    let doubt = if maybe_ran {
        " An identical call was approved before that denial and may have run the statement: check \
         the data."
    } else {
        ""
    };
    ToolError::new(
        "connection_changed",
        format!(
            "the user denied request {old} for connection {name:?}{because}, and the connection \
             has since changed (it now points at {display}); this call ran nothing. Do not retry \
             it unchanged.{doubt}"
        ),
    )
    .with_request_id(old)
    .with_reason(reason)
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

    #[test]
    fn a_file_no_session_could_tell_is_not_asked_about() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("app.db"), "").unwrap();
        let ws = dbento_core::Workspace::open(dir.path()).unwrap();
        let store = ApprovalStore::open(&dir.path().join("approvals")).unwrap();
        let conn = ws.declared("lite").unwrap();
        let e = filed_target(&store, conn, &SessionReached::default()).unwrap_err();
        assert_eq!(e.code(), "connection_changed");
        assert_eq!(
            e.message(),
            "the database file of connection \"lite\" changed while it was opened, or its \
             identity cannot be read, so no approval was asked for and nothing ran; retry the \
             identical call"
        );
    }

    #[test]
    fn a_route_no_session_could_tell_is_not_called_a_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.pg]\nengine = \"postgres\"\nhost = \"db\"\nuser = \"u\"\n\
             database = \"d\"\n[connections.pg.ssh]\nhost = \"bastion\"\n",
        )
        .unwrap();
        let ws = dbento_core::Workspace::open(dir.path()).unwrap();
        let store = ApprovalStore::open(&dir.path().join("approvals")).unwrap();
        let conn = ws.declared("pg").unwrap();
        let e = filed_target(&store, conn, &SessionReached::default()).unwrap_err();
        assert_eq!(e.code(), "connection_changed");
        assert_eq!(
            e.message(),
            "what connection \"pg\" reaches could not be told, so no approval was asked for and \
             nothing ran; retry the identical call"
        );
    }

    /// The approval is spent by then, but a target nobody can name is never put to the user.
    #[tokio::test]
    async fn a_run_whose_session_could_not_tell_its_file_is_refused_and_files_nothing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.lite]\nengine = \"sqlite\"\npath = \"app.db\"\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("app.db"), "").unwrap();
        let approvals = dir.path().join("approvals");
        let options = McpOptions::new(dir.path())
            .approvals_dir(&approvals)
            .env_targets(Arc::new(MemoryEnvTargets::new()));
        let server = DbentoServer::new(options, Arc::new(MemoryStore::new())).unwrap();
        let conn = server.find_now("lite").unwrap().conn;
        let approved = ApprovalRequest::new(
            server.root(),
            "lite",
            ApprovalTarget::of(&conn),
            "DELETE FROM t",
            Writes::Yes,
            vec![],
        );
        let e = reached_approved(&server, &conn, &approved, SessionReached::default())
            .await
            .unwrap_err();
        assert_eq!(e.code(), "connection_changed");
        let message = e.message();
        assert!(message.contains(approved.id()), "{message}");
        assert!(message.contains("that approval is spent"), "{message}");
        assert!(message.ends_with("; retry the identical call"), "{message}");
        let store = ApprovalStore::open(&approvals).unwrap();
        assert!(store.pending().is_empty());
    }
}
