//! The approval inbox: one-shot grants for a write the MCP server may not run on its own.
//!
//! The server files `inbox/<id>.json`, the app answers with `grants/<id>.json` or
//! `denied/<id>.json`, and the server claims the answer by renaming it away, so each answer
//! is used once; a claimed grant leaves a `used/<id>.json` marker. The first answer wins and
//! leaves `decided/<id>.json`, so a window that lost the race can show what won. The id is a
//! SHA-256 over workspace, connection, exact SQL and the fingerprint of what the connection
//! resolves to, so an answer covers only the call that was shown, against the database it
//! was shown for. Every write is a temp file renamed into place.

use dbento_workspace::{FieldKind, WITHHELD, shown};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::hash::BuildHasher;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(feature = "dynamodb")]
use crate::reached::AwsWho;
use crate::reached::{FileId, SessionReached, SshRoute, file_id};
use crate::session::{Unguarded, Writes};
use crate::{AiConfig, ConnectionConfig, Engine};

mod key;

/// The file format every store file carries; a file at any other version reads as absent.
const VERSION: u32 = 2;
/// The version of the id's hashed encoding, kept apart from the file format's.
const ID_VERSION: u32 = 2;
/// A grant or denial, and any stray file, is discarded after this long.
const DECISION_TTL: Duration = Duration::from_secs(3600);
/// An unanswered request is discarded after this long.
const REQUEST_TTL: Duration = Duration::from_secs(24 * 3600);
/// The longest deny reason kept, in characters; a longer one is cut.
pub const MAX_DENY_REASON_CHARS: usize = 500;
/// How far ahead of this clock a file's time may lie before it reads as expired, so a skewed
/// or hand-edited time cannot keep a grant or request alive forever.
const MAX_CLOCK_SKEW: Duration = Duration::from_secs(5 * 60);

const INBOX: &str = "inbox";
const GRANTS: &str = "grants";
const DENIED: &str = "denied";
/// Markers of grants a call has claimed, so the app can tell "ran" from "expired".
const USED: &str = "used";
/// The winning answer to each request, kept after the claim for any window that lost.
const DECIDED: &str = "decided";
/// Markers of calls waiting on an answer, one file per waiter, for the app's countdown.
const WAITING: &str = "waiting";

/// How long a request an AI call waits on survives with no live waiter marker, so a waiter
/// that files and then writes its marker is never expired in between.
pub const APPROVAL_WAIT_GRACE: Duration = Duration::from_secs(5);
/// The longest a call may wait on an answer; a marker further out is shown clamped to it.
pub const MAX_APPROVAL_WAIT: Duration = Duration::from_secs(600);

/// Lowercase hex SHA-256 of the compact JSON
/// `{"v":2,"workspace":..,"connection":..,"sql":..,"target":<fingerprint>}`.
pub fn approval_id(
    workspace: &Path,
    connection: &str,
    sql: &str,
    target: &ApprovalTarget,
) -> String {
    // A struct, not a map, so the key order is fixed by declaration.
    #[derive(Serialize)]
    struct Binding<'a> {
        v: u32,
        workspace: &'a str,
        connection: &'a str,
        sql: &'a str,
        target: &'a str,
    }
    let workspace = workspace.to_string_lossy();
    #[allow(clippy::expect_used)] // a struct of strings has no unserializable value
    let json = serde_json::to_string(&Binding {
        v: ID_VERSION,
        workspace: &workspace,
        connection,
        sql,
        target: &target.fingerprint,
    })
    .expect("a struct of strings serializes");
    sha256_hex(json.as_bytes())
}

/// Lowercase hex SHA-256 of `{"v":2,"workspace":..,"connection":..,"sql":..}`: the call a
/// grant answered with its target left out, so a grant for another target can be found.
fn call_id(request: &ApprovalRequest) -> String {
    #[derive(Serialize)]
    struct Call<'a> {
        v: u32,
        workspace: &'a str,
        connection: &'a str,
        sql: &'a str,
    }
    let workspace = request.workspace.to_string_lossy();
    #[allow(clippy::expect_used)] // a struct of strings has no unserializable value
    let json = serde_json::to_string(&Call {
        v: ID_VERSION,
        workspace: &workspace,
        connection: &request.connection,
        sql: &request.sql,
    })
    .expect("a struct of strings serializes");
    sha256_hex(json.as_bytes())
}

/// The compact JSON `{"user":..,"hidden":[[database,schema,table,column],..]}` of `ai`, with the
/// columns sorted, since their order hides nothing more or less.
fn ai_binding(ai: &AiConfig) -> String {
    #[derive(Serialize)]
    struct Binding<'a> {
        user: Option<&'a str>,
        hidden: Vec<(Option<&'a str>, Option<&'a str>, &'a str, &'a str)>,
    }
    let mut hidden: Vec<_> = ai
        .hidden()
        .iter()
        .map(|h| (h.database(), h.schema(), h.table(), h.column()))
        .collect();
    hidden.sort_unstable();
    #[allow(clippy::expect_used)] // a struct of strings has no unserializable value
    serde_json::to_string(&Binding {
        user: ai.user(),
        hidden,
    })
    .expect("a struct of strings serializes")
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Which fields the shown target of `conn` withholds, and where to read them; `None` when it shows
/// them all. `routed` says whether its SSH route is part of the target.
fn withheld_note(conn: &ConnectionConfig, routed: bool) -> Option<String> {
    let keys: Vec<String> = conn
        .login_fields()
        .iter()
        .map(|field| field.key())
        .filter(|key| match *key {
            "host" | "user" | "ai.user" | "uri" | "database" | "namespace" | "profile"
            | "region" | "path" => true,
            "ssh.host" | "ssh.user" | "ssh.jump" => routed,
            _ => false,
        })
        .map(|key| format!("`{key}`"))
        .collect();
    (!keys.is_empty()).then(|| {
        format!(
            " (withheld: {} of `{}` in dbento.toml)",
            keys.join(", "),
            conn.name()
        )
    })
}

/// What stands behind a connection's configuration, as far as it was looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reached {
    /// The configuration says it all, as for a plain server.
    Nothing,
    /// A hash of what the connection reaches.
    Seen(String),
    /// A tunnel or a DynamoDB connection, whose way or signer only a session can tell.
    Unseen,
    /// A database file that is not there or cannot be identified.
    Missing,
}

impl Reached {
    /// The state of a file engine whose database file is `file`.
    fn file(file: Option<&FileId>) -> Reached {
        match file {
            Some(file) => Reached::Seen(sha256_hex(format!("file\n{}", file.as_str()).as_bytes())),
            None => Reached::Missing,
        }
    }
}

/// What a connection resolves to when a call is filed: its configuration, the database file, SSH
/// route or AWS account behind it, and the target as the user reads it. Holds no secret.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalTarget {
    config: String,
    reached: Reached,
    fingerprint: String,
    display: String,
}

impl ApprovalTarget {
    /// The target of `conn` as it resolves now, its `ai` table included, since that decides which
    /// login a call runs as and what it may read. A tunnel's and DynamoDB's are not known, since
    /// only a session can tell the way or who signs. Blocks on a stat for SQLite and DuckDB.
    pub fn of(conn: &ConnectionConfig) -> ApprovalTarget {
        let reached = match conn.file_path() {
            Some(path) => Reached::file(file_id(path).as_ref()),
            None if conn.ssh().is_some() || conn.engine() == Engine::Dynamodb => Reached::Unseen,
            None => Reached::Nothing,
        };
        ApprovalTarget::reaching(conn, reached, &SessionReached::default())
    }

    /// The target of `conn` when it reaches `reached`, shown with the region and route in `facts`.
    fn reaching(
        conn: &ConnectionConfig,
        reached: Reached,
        facts: &SessionReached,
    ) -> ApprovalTarget {
        let (mut binding, mut display) = (conn.session_binding(), conn.display_target());
        // Without a region of its own the target starts with a note in parentheses in its place.
        if conn.region().is_none()
            && let Some(region) = facts.region()
            && let Some((_, rest)) = display.split_once(')')
        {
            display = format!("{region}{rest}");
        }
        if let Some(route) = &facts.route {
            display.push_str(&format!(" through {}", route.shown(conn)));
        }
        if let Some(ai) = conn.ai() {
            binding.push('\n');
            binding.push_str(&ai_binding(ai));
            if let Some(user) = ai.user() {
                display.push_str(&format!(" (AI runs as {})", shown(FieldKind::User, user)));
            }
        }
        if let Some(note) = withheld_note(conn, facts.route.is_some()) {
            display.push_str(&note);
        }
        ApprovalTarget::compose(sha256_hex(binding.as_bytes()), reached, display)
    }

    /// The target of these parts. A plain server's fingerprint is its configuration hash itself,
    /// so requests that older versions filed for one stay valid.
    fn compose(config: String, reached: Reached, display: String) -> ApprovalTarget {
        let fingerprint = match &reached {
            Reached::Nothing => config.clone(),
            Reached::Seen(h) => sha256_hex(format!("{config}\nreached\n{h}").as_bytes()),
            Reached::Unseen => sha256_hex(format!("{config}\nunseen").as_bytes()),
            Reached::Missing => sha256_hex(format!("{config}\nmissing").as_bytes()),
        };
        ApprovalTarget {
            config,
            reached,
            fingerprint,
            display,
        }
    }

    /// Compares this approved target with `now`, the display left out. A missing database file
    /// matches nothing, not even itself, and neither does an approved target that was not known.
    pub fn compare(&self, now: &ApprovalTarget) -> TargetMatch {
        if self.config != now.config {
            return TargetMatch::Different;
        }
        match (&self.reached, &now.reached) {
            (Reached::Nothing, Reached::Nothing) => TargetMatch::Same,
            (Reached::Seen(approved), Reached::Seen(now)) if approved == now => TargetMatch::Same,
            (Reached::Seen(_), Reached::Unseen) => TargetMatch::NeedsSession,
            _ => TargetMatch::Different,
        }
    }

    /// Whether what the connection reaches is known, so a request for it may be filed.
    pub fn is_known(&self) -> bool {
        match self.reached {
            Reached::Nothing | Reached::Seen(_) => true,
            Reached::Unseen | Reached::Missing => false,
        }
    }

    /// Lowercase hex SHA-256 of the connection's session binding, its `ai` table when it has one,
    /// and what stands behind it: its database file's identity, or its SSH route, AWS region and
    /// signer under a local key.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// The host, database or file the connection reaches and any SSH route to it, as the user
    /// reads it.
    pub fn display(&self) -> &str {
        &self.display
    }
}

/// How an approved target compares with the target of now.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMatch {
    /// The connection reaches what was approved.
    Same,
    /// It may reach something else, so the approval does not cover it.
    Different,
    /// The configuration is the approved one, and only a session can tell what it reaches now.
    NeedsSession,
}

/// A write the MCP server asks the user to approve.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    id: String,
    at: SystemTime,
    workspace: PathBuf,
    connection: String,
    target: ApprovalTarget,
    sql: String,
    writes: Writes,
    unguarded: Vec<Unguarded>,
    waits: bool,
}

impl ApprovalRequest {
    /// A request filed now; `id` is `approval_id(workspace, connection, sql, &target)`.
    pub fn new(
        workspace: &Path,
        connection: &str,
        target: ApprovalTarget,
        sql: &str,
        writes: Writes,
        unguarded: Vec<Unguarded>,
    ) -> Self {
        ApprovalRequest {
            id: approval_id(workspace, connection, sql, &target),
            at: to_time(millis(SystemTime::now())),
            workspace: workspace.to_path_buf(),
            connection: connection.to_owned(),
            target,
            sql: sql.to_owned(),
            writes,
            unguarded,
            waits: false,
        }
    }

    /// This request as it may be shown while its connection reads `conn`: an older version stored
    /// the target as written, so with a flagged field its text gives way to the one of now, or to
    /// `(withheld)` when the connection has another target by now. The call itself stays the same.
    #[doc(hidden)]
    #[must_use]
    pub fn shown_for(mut self, conn: &ConnectionConfig) -> Self {
        // The note at the end of a target says it was masked when it was filed.
        let masked = format!(" of `{}` in dbento.toml)", conn.name());
        if withheld_note(conn, true).is_some() && !self.target.display.ends_with(&masked) {
            let now = ApprovalTarget::of(conn);
            self.target.display = match self.target.compare(&now) {
                TargetMatch::Different => WITHHELD.to_owned(),
                TargetMatch::Same | TargetMatch::NeedsSession => now.display,
            };
        }
        self
    }

    /// The same request filed at `at` (millisecond precision).
    pub fn with_time(mut self, at: SystemTime) -> Self {
        self.at = to_time(millis(at));
        self
    }

    /// The same request marked as one an AI call waits on; the id is unchanged.
    pub fn waiting(mut self) -> Self {
        self.waits = true;
        self
    }

    /// Whether an AI call waits on this request's answer.
    pub fn waits(&self) -> bool {
        self.waits
    }

    /// The id binding workspace, connection, SQL and target.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// When the request was filed.
    pub fn time(&self) -> SystemTime {
        self.at
    }

    /// The workspace folder the call came from.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The connection's name in that workspace.
    pub fn connection(&self) -> &str {
        &self.connection
    }

    /// What the connection resolved to when the call was filed.
    pub fn target(&self) -> &ApprovalTarget {
        &self.target
    }

    /// The exact statement a grant would run.
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Whether the statement writes, as classified.
    pub fn writes(&self) -> Writes {
        self.writes
    }

    /// The data changes that touch every row of their table.
    pub fn unguarded(&self) -> &[Unguarded] {
        &self.unguarded
    }
}

/// The user's answer to a request.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Run the call once.
    Approve,
    /// Refuse the call once.
    Deny,
}

/// What `claim` found for an id.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// The user approved the call; it may run once.
    Granted,
    /// The user refused the call.
    Denied,
    /// No answer yet.
    None,
}

/// What became of an approval grant, as the app reports it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantState {
    /// The grant is live and waits for the AI's call to pick it up.
    Waiting,
    /// The call claimed the grant and has not reported how the run ended.
    Started,
    /// The call claimed the grant and the statement ran.
    Ran,
    /// The call claimed the grant and the statement failed.
    Failed,
    /// The call claimed the grant but stopped before running the statement.
    NotRun,
    /// No live grant or claim marker: denied, stale, unknown or never approved.
    Expired,
}

/// How an approved call's run ended, as `record_run` stores it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The statement ran.
    Ran,
    /// The statement was sent and failed.
    Failed,
    /// The call stopped before sending the statement.
    NotRun,
}

impl RunOutcome {
    fn as_str(self) -> &'static str {
        match self {
            RunOutcome::Ran => "ran",
            RunOutcome::Failed => "failed",
            RunOutcome::NotRun => "not_run",
        }
    }
}

/// Proof of one claim of a grant, handed to `record_run`; a later claim of the same call
/// gets a new ticket, so an older one cannot record over it.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RunTicket {
    id: String,
    nonce: String,
}

/// The stored answer to a request, as `verdict` reads it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Someone approved the call.
    Approved,
    /// Someone refused the call.
    Denied,
    /// The waiting call gave up and closed the request unanswered.
    Withdrawn,
    /// No answer to this request can be read: undecided, expired, or not yet written.
    Unknown,
}

/// What became of a request, as a call that did not use its answer can tell.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fate {
    /// A filing of the call waits for an answer.
    Open,
    /// The call is approved and no call has used the approval.
    Unspent,
    /// A call used the approval; the state says how its run ended, or `Started` when unknown.
    Used(GrantState),
    /// The user refused the call.
    Denied,
    /// The request closed unanswered.
    Closed,
    /// It cannot be told, so an identical call may have run the statement.
    Unknown,
}

/// What `withdraw` found for a filing.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdraw {
    /// The named filing was closed unanswered.
    Withdrawn,
    /// No filing was left to take: it was answered, withdrawn or never filed.
    Lost,
    /// A newer filing of the same call is live; it was left in place.
    Gone,
}

/// A failure of the approval store.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    /// The request's target is not known, so nobody could say what an approval would cover.
    #[error("what request {id} would reach is not known, so it cannot be filed")]
    UnknownTarget {
        /// The request that was not filed.
        id: String,
    },
    /// The folder or a file in it could not be created, written or renamed.
    #[error("approvals folder {}: {message}", path.display())]
    Unavailable {
        /// The folder or file that failed.
        path: PathBuf,
        /// The operating system's message.
        message: String,
    },
    /// No request with this id waits for a decision.
    #[error("no pending approval request {id}")]
    NotPending {
        /// The id asked for.
        id: String,
    },
    /// The id is not 64 lowercase hex chars.
    #[error("not an approval id: {id:?}")]
    InvalidId {
        /// The text given as an id.
        id: String,
    },
}

/// A waiting call's marker; dropping or releasing it removes the file.
#[must_use]
#[derive(Debug)]
pub struct WaitGuard {
    path: PathBuf,
}

impl WaitGuard {
    /// Removes the marker now.
    pub fn release(self) {}
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        // The marker may already be pruned; its absence is the goal either way.
        remove_quietly(&self.path);
    }
}

/// The approvals folder shared by the MCP server and the app.
#[derive(Debug, Clone)]
pub struct ApprovalStore {
    dir: PathBuf,
}

impl ApprovalStore {
    /// Creates `dir`, `inbox/`, `grants/`, `denied/`, `used/`, `decided/`, `waiting/` as
    /// needed and sets each to 0700.
    pub fn open(dir: &Path) -> Result<ApprovalStore, ApprovalError> {
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| unavailable(parent, e))?;
        }
        for folder in [
            dir.to_path_buf(),
            dir.join(INBOX),
            dir.join(GRANTS),
            dir.join(DENIED),
            dir.join(USED),
            dir.join(DECIDED),
            dir.join(WAITING),
        ] {
            private_dir(&folder).map_err(|e| unavailable(&folder, e))?;
        }
        Ok(ApprovalStore {
            dir: dir.to_path_buf(),
        })
    }

    /// The approvals folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The target of `conn` as the session behind `reached` found it, not known when that session
    /// could not tell. Fails only when the folder's key, which a tunnel or DynamoDB needs, cannot
    /// be read or made. Blocks.
    pub fn target_of(
        &self,
        conn: &ConnectionConfig,
        reached: &SessionReached,
    ) -> Result<ApprovalTarget, ApprovalError> {
        #[derive(Serialize)]
        struct Facts<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            ssh: Option<&'a SshRoute>,
            #[cfg(feature = "dynamodb")]
            #[serde(skip_serializing_if = "Option::is_none")]
            aws: Option<&'a (String, AwsWho)>,
        }
        if conn.file_path().is_some() {
            let file = Reached::file(reached.file.as_ref());
            return Ok(ApprovalTarget::reaching(conn, file, reached));
        }
        let (tunnel, dynamo) = (conn.ssh().is_some(), conn.engine() == Engine::Dynamodb);
        // Half of the facts proves nothing, so both must be there where both are needed.
        let untold = (tunnel && reached.route.is_none()) || (dynamo && reached.region().is_none());
        if untold || !(tunnel || dynamo) {
            return Ok(ApprovalTarget::of(conn));
        }
        #[allow(clippy::expect_used)] // a struct of strings has no unserializable value
        let facts = serde_json::to_string(&Facts {
            ssh: reached.route.as_ref(),
            #[cfg(feature = "dynamodb")]
            aws: reached.aws.as_ref(),
        })
        .expect("a struct of strings serializes");
        let seen = Reached::Seen(key::keyed(&self.dir, &facts)?);
        Ok(ApprovalTarget::reaching(conn, seen, reached))
    }

    /// Writes `inbox/<id>.json` atomically. A live request for the id is kept as is; an
    /// expired or unreadable one is replaced, so a retry is never pruned for its old time.
    pub fn request(&self, request: &ApprovalRequest) -> Result<(), ApprovalError> {
        self.file_request(request).map(|_| ())
    }

    /// As `request`, returning the filing time of the live request: the kept one's, or
    /// `request`'s own when it was written.
    pub fn file_request(&self, request: &ApprovalRequest) -> Result<SystemTime, ApprovalError> {
        if !request.target.is_known() {
            return Err(ApprovalError::UnknownTarget {
                id: request.id.clone(),
            });
        }
        let raw = RawRequest::from(request);
        let target = self.file(INBOX, &request.id);
        match self.write(INBOX, &raw, &target, false) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                let live = read_request(&target, &request.id)
                    .filter(|r| !expired(SystemTime::now(), r.at, REQUEST_TTL));
                if let Some(live) = live {
                    return Ok(live.at);
                }
                self.write(INBOX, &raw, &target, true)
                    .map(|()| request.at)
                    .map_err(|e| unavailable(&target, e))
            }
            r => r.map(|()| request.at).map_err(|e| unavailable(&target, e)),
        }
    }

    /// The filing time of the live request for `id`, else None. Read-only and never fails.
    pub fn filed_at(&self, id: &str) -> Option<SystemTime> {
        self.filed_at_at(id, SystemTime::now())
    }

    fn filed_at_at(&self, id: &str, now: SystemTime) -> Option<SystemTime> {
        if !valid_id(id) {
            return None;
        }
        read_request(&self.file(INBOX, id), id)
            .filter(|r| !expired(now, r.at, REQUEST_TTL))
            .map(|r| r.at)
    }

    /// Writes a private marker saying a call waits on `id` until `until`, one file per
    /// waiter, so two waiters on one call never share or remove each other's marker.
    pub fn wait_start(&self, id: &str, until: SystemTime) -> Result<WaitGuard, ApprovalError> {
        check_id(id)?;
        let raw = RawMarker {
            v: VERSION,
            id: id.to_owned(),
            until_ms: millis(until),
        };
        let folder = self.dir.join(WAITING);
        let mut tmp = self
            .staged(WAITING, &raw)
            .map_err(|e| unavailable(&folder, e))?;
        // A nonce collision is next to impossible; a few fresh tries settle it anyway.
        let mut last = None;
        for _ in 0..3 {
            let path = folder.join(format!("{id}.{}.json", marker_nonce()));
            match tmp.persist_noclobber(&path) {
                Ok(_) => return Ok(WaitGuard { path }),
                Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                    tmp = e.file;
                    last = Some(e.error);
                }
                Err(e) => return Err(unavailable(&path, e.error)),
            }
        }
        Err(unavailable(
            &folder,
            last.map_or_else(|| "no free marker name".to_owned(), |e| e.to_string()),
        ))
    }

    /// When the last live waiter on the pending request `id` gives up, else None.
    pub fn waiting_until(&self, id: &str) -> Option<SystemTime> {
        self.waiting_until_at(id, SystemTime::now())
    }

    /// How many live waiter markers name `id`.
    pub fn live_waiters(&self, id: &str) -> usize {
        self.live_waiters_at(id, SystemTime::now())
    }

    /// As `waiting_until`, read at `now`; the answer is clamped to the longest wait plus
    /// the grace, so a far or hand-edited marker cannot show an endless countdown.
    #[doc(hidden)]
    pub fn waiting_until_at(&self, id: &str, now: SystemTime) -> Option<SystemTime> {
        self.filed_at_at(id, now)?;
        let latest = self.live_markers(id, now).into_iter().max()?;
        Some(latest.min(now + MAX_APPROVAL_WAIT + APPROVAL_WAIT_GRACE))
    }

    /// As `live_waiters`, read at `now`.
    #[doc(hidden)]
    pub fn live_waiters_at(&self, id: &str, now: SystemTime) -> usize {
        self.live_markers(id, now).len()
    }

    /// The `until` of each well-formed marker for `id` that has not yet passed at `now`.
    fn live_markers(&self, id: &str, now: SystemTime) -> Vec<SystemTime> {
        if !valid_id(id) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(self.dir.join(WAITING)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let named = marker_id(name.to_str()?)?;
                (named == id).then(|| read_marker(&entry.path(), named))?
            })
            .filter(|until| *until > now)
            .collect()
    }

    /// Whether a live grant or denial for `id` waits to be claimed. Only reads: nothing is
    /// taken or pruned, so a later `claim` still finds it.
    pub fn answered(&self, id: &str) -> Result<bool, ApprovalError> {
        check_id(id)?;
        let now = SystemTime::now();
        for sub in [GRANTS, DENIED] {
            let path = self.file(sub, id);
            // A missing file is no answer; any other read failure means the store is unusable.
            if let Err(e) = std::fs::metadata(&path) {
                if e.kind() == ErrorKind::NotFound {
                    continue;
                }
                return Err(unavailable(&path, e));
            }
            let live = read_raw_decision(&path, id)
                .is_some_and(|raw| !expired(now, to_time(raw.at_ms), DECISION_TTL));
            if live {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Closes the filing of `id` made at `filed_at` unanswered and records a Withdrawn
    /// verdict. An answered or missing request gives Lost; a newer filing is left live and
    /// gives Gone. Grants, denials and used markers are never touched.
    pub fn withdraw(&self, id: &str, filed_at: SystemTime) -> Result<Withdraw, ApprovalError> {
        self.withdraw_at(id, filed_at, SystemTime::now())
    }

    fn withdraw_at(
        &self,
        id: &str,
        filed_at: SystemTime,
        now: SystemTime,
    ) -> Result<Withdraw, ApprovalError> {
        check_id(id)?;
        // Renaming the request away is the same race `decide` runs, so exactly one of a
        // withdraw and a decide takes any one filing.
        let request = self.file(INBOX, id);
        let taken = self.unique(INBOX, id, "withdraw");
        match std::fs::rename(&request, &taken) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Withdraw::Lost),
            Err(e) => return Err(unavailable(&request, e)),
        }
        let Some(took) = read_request(&taken, id) else {
            remove_quietly(&taken);
            return Ok(Withdraw::Lost);
        };
        if millis(took.at) != millis(filed_at) {
            self.put_back(&taken, &request)?;
            return Ok(Withdraw::Gone);
        }
        let raw = RawVerdict {
            v: VERSION,
            id: id.to_owned(),
            at_ms: millis(now),
            verdict: RawVerdictKind::Withdrawn,
            approved_ms: self.latest_approval(id),
            reason: None,
        };
        // Bookkeeping only: the request is closed whether or not the app can read why.
        let _ = self.write(DECIDED, &raw, &self.file(DECIDED, id), true);
        remove_quietly(&taken);
        Ok(Withdraw::Withdrawn)
    }

    /// Returns a taken filing that was not the one asked for. A hard link never replaces a
    /// filing made meanwhile, which is newer and wins.
    fn put_back(&self, taken: &Path, request: &Path) -> Result<(), ApprovalError> {
        match std::fs::hard_link(taken, request) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(unavailable(request, e)),
        }
        remove_quietly(taken);
        Ok(())
    }

    /// Takes a denial, else a grant, by renaming it away; expired ones are deleted, not used.
    pub fn claim(&self, id: &str) -> Result<Claim, ApprovalError> {
        self.claim_with_reason(id).map(|(claim, _)| claim)
    }

    /// As `claim`, with the reason the user gave for a denial, if any.
    pub fn claim_with_reason(&self, id: &str) -> Result<(Claim, Option<String>), ApprovalError> {
        self.claim_run(id).map(|(claim, reason, _)| (claim, reason))
    }

    /// As `claim_with_reason`, plus a ticket on a grant for reporting the run to `record_run`.
    pub fn claim_run(
        &self,
        id: &str,
    ) -> Result<(Claim, Option<String>, Option<RunTicket>), ApprovalError> {
        check_id(id)?;
        if let Some(denial) = self.take(DENIED, id)? {
            // A denial wins durably: a grant racing beside it must not serve a later call.
            remove_quietly(&self.file(GRANTS, id));
            return Ok((Claim::Denied, denial.reason, None));
        }
        if let Some(grant) = self.take(GRANTS, id)? {
            let ticket = RunTicket {
                id: id.to_owned(),
                nonce: marker_nonce(),
            };
            let mut marker = RawDecision::now(id);
            marker.claim = Some(ticket.nonce.clone());
            marker.call = grant.call;
            // Bookkeeping only: a failed marker must never block a write the user approved.
            let _ = self.write(USED, &marker, &self.file(USED, id), true);
            return Ok((Claim::Granted, None, Some(ticket)));
        }
        Ok((Claim::None, None, None))
    }

    /// Stores how the run of `ticket`'s claim ended on its live `used/<id>.json`. Writes
    /// nothing when the marker is gone, expired or belongs to a later claim; fails only
    /// when the rewrite itself fails.
    pub fn record_run(&self, ticket: &RunTicket, outcome: RunOutcome) -> Result<(), ApprovalError> {
        let path = self.file(USED, &ticket.id);
        // A decide or newer claim landing between this read and the rename can be overwritten;
        // both writers only keep books, so the race is accepted rather than locked.
        let Some(mut marker) = read_raw_decision(&path, &ticket.id) else {
            return Ok(());
        };
        let live = !expired(SystemTime::now(), to_time(marker.at_ms), DECISION_TTL);
        if !live || marker.claim.as_deref() != Some(ticket.nonce.as_str()) {
            return Ok(());
        }
        // The marker keeps its claim time, so recording never extends how long it lives.
        marker.outcome = Some(outcome.as_str().to_owned());
        self.write(USED, &marker, &path, true)
            .map_err(|e| unavailable(&path, e))
    }

    /// Waiting for a live `grants/<id>.json`; for a live `used/<id>.json`, the recorded
    /// outcome (Ran, Failed or NotRun) or Started when none is readable; else Expired.
    /// A malformed id reads Expired without touching the disk. Never fails.
    pub fn grant_state(&self, id: &str) -> GrantState {
        if !valid_id(id) {
            return GrantState::Expired;
        }
        let now = SystemTime::now();
        if self.live(GRANTS, id, now).is_some() {
            return GrantState::Waiting;
        }
        self.live(USED, id, now)
            .map_or(GrantState::Expired, |marker| marker.run_state())
    }

    /// The valid `sub/<id>.json` younger than an hour at `now`.
    fn live(&self, sub: &str, id: &str, now: SystemTime) -> Option<RawDecision> {
        read_raw_decision(&self.file(sub, id), id)
            .filter(|raw| !expired(now, to_time(raw.at_ms), DECISION_TTL))
    }

    /// Pending requests, oldest first (ties by id). Prunes expired and invalid requests,
    /// expired decisions, and stray files older than an hour; it never fails.
    pub fn pending(&self) -> Vec<ApprovalRequest> {
        self.pending_at(SystemTime::now())
    }

    /// As `pending`, read at `now`. Also prunes malformed, passed and hour-old waiter
    /// markers, and withdraws each waited-on request no live waiter holds past the grace.
    #[doc(hidden)]
    pub fn pending_at(&self, now: SystemTime) -> Vec<ApprovalRequest> {
        self.prune_markers(now);
        for sub in [GRANTS, DENIED, USED] {
            self.prune(sub, now, |path, id| {
                read_decision(path, id).is_some_and(|at| !expired(now, at, DECISION_TTL))
            });
        }
        self.prune(DECIDED, now, |path, id| {
            read_verdict(path, id).is_some_and(|(at, _)| !expired(now, at, DECISION_TTL))
        });
        let mut out = Vec::new();
        let mut abandoned = Vec::new();
        self.prune(INBOX, now, |path, id| match read_request(path, id) {
            Some(r) if !expired(now, r.at, REQUEST_TTL) => {
                // An abandoned request is kept here and withdrawn after the pass, so it
                // leaves a Withdrawn verdict instead of vanishing unexplained.
                let past_grace = now
                    .duration_since(r.at)
                    .is_ok_and(|age| age > APPROVAL_WAIT_GRACE);
                if r.waits && past_grace && self.live_waiters_at(id, now) == 0 {
                    abandoned.push(r);
                } else {
                    out.push(r);
                }
                true
            }
            _ => false,
        });
        for r in abandoned {
            // A failed withdraw leaves the request for the next pass; it is not shown.
            let _ = self.withdraw_at(&r.id, r.at, now);
        }
        out.sort_by(|a, b| a.at.cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// Writes `grants/<id>.json` or `denied/<id>.json` and records the verdict. Of several
    /// decides on one request only the first succeeds; the rest fail with `NotPending`.
    pub fn decide(&self, id: &str, decision: Decision) -> Result<(), ApprovalError> {
        self.decide_with_reason(id, decision, None)
    }

    /// As `decide`; a denial also keeps `reason`, trimmed and cut to MAX_DENY_REASON_CHARS,
    /// for the claim to hand back. A blank reason, or any reason on an approval, is dropped.
    pub fn decide_with_reason(
        &self,
        id: &str,
        decision: Decision,
        reason: Option<&str>,
    ) -> Result<(), ApprovalError> {
        self.decide_filing(id, None, decision, reason)
    }

    /// As `decide_with_reason`, answering only the filing `shown` was read from: a newer
    /// filing of the same call is left pending and the answer fails with `NotPending`.
    pub fn decide_request(
        &self,
        shown: &ApprovalRequest,
        decision: Decision,
        reason: Option<&str>,
    ) -> Result<(), ApprovalError> {
        self.decide_filing(&shown.id, Some(millis(shown.at)), decision, reason)
    }

    /// The decide body; `shown_ms`, when given, is the filing time the answer is bound to.
    fn decide_filing(
        &self,
        id: &str,
        shown_ms: Option<u64>,
        decision: Decision,
        reason: Option<&str>,
    ) -> Result<(), ApprovalError> {
        check_id(id)?;
        let (sub, opposite, kind) = match decision {
            Decision::Approve => (GRANTS, DENIED, RawVerdictKind::Approved),
            Decision::Deny => (DENIED, GRANTS, RawVerdictKind::Denied),
        };
        let target = self.file(sub, id);
        let record = self.file(DECIDED, id);
        let request = self.file(INBOX, id);
        // A grant records its call, so the request is peeked before staging; the check after
        // the rename below still decides which file was actually taken.
        let Some(peeked) = read_request(&request, id) else {
            return Err(ApprovalError::NotPending { id: id.to_owned() });
        };
        // Both files are staged before the race so the winner publishes them right after
        // winning; renaming the request away is the race, and exactly one renamer wins it.
        let mut raw_answer = RawDecision::now(id);
        if decision == Decision::Approve {
            raw_answer.call = Some(call_id(&peeked));
        } else {
            raw_answer.reason = reason
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(|r| r.chars().take(MAX_DENY_REASON_CHARS).collect());
        }
        let answer = self
            .staged(sub, &raw_answer)
            .map_err(|e| unavailable(&target, e))?;
        let raw = RawVerdict {
            v: VERSION,
            id: id.to_owned(),
            at_ms: millis(SystemTime::now()),
            approved_ms: match kind {
                RawVerdictKind::Denied => self.latest_approval(id),
                RawVerdictKind::Approved | RawVerdictKind::Withdrawn => None,
            },
            reason: raw_answer.reason.clone(),
            verdict: kind,
        };
        let verdict = self
            .staged(DECIDED, &raw)
            .map_err(|e| unavailable(&record, e))?;
        let taken = self.unique(INBOX, id, "decide");
        match std::fs::rename(&request, &taken) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Err(ApprovalError::NotPending { id: id.to_owned() });
            }
            Err(e) => return Err(unavailable(&request, e)),
        }
        // Only a file that reads as this id's request is one the user can have been shown.
        let Some(took) = read_request(&taken, id) else {
            remove_quietly(&taken);
            return Err(ApprovalError::NotPending { id: id.to_owned() });
        };
        if shown_ms.is_some_and(|ms| ms != millis(took.at)) {
            self.put_back(&taken, &request)?;
            return Err(ApprovalError::NotPending { id: id.to_owned() });
        }
        // Bookkeeping only: without it a losing window says "answered" without saying how.
        let recorded = verdict.persist(&record).is_ok();
        // A fresh answer for a call that ran before must not read as the old Ran. The old
        // marker goes first so a retry claiming a new grant keeps its own fresh marker.
        remove_quietly(&self.file(USED, id));
        if let Err(e) = answer.persist(&target) {
            // Nothing was answered: the request goes back and the verdict must not claim one.
            if recorded {
                remove_quietly(&record);
            }
            let _ = std::fs::rename(&taken, &request);
            return Err(unavailable(&target, e.error));
        }
        remove_quietly(&taken);
        remove_quietly(&self.file(opposite, id));
        Ok(())
    }

    /// The winning answer to `request`: a verdict recorded no earlier than the request was
    /// filed and younger than an hour, else Unknown. Never fails.
    pub fn verdict(&self, request: &ApprovalRequest) -> Verdict {
        let now = SystemTime::now();
        match read_verdict(&self.file(DECIDED, &request.id), &request.id) {
            Some((at, v))
                if millis(at) >= millis(request.at) && !expired(now, at, DECISION_TTL) =>
            {
                v
            }
            _ => Verdict::Unknown,
        }
    }

    /// What became of `request`. Read-only and never fails: whatever cannot be read is
    /// `Unknown`, never a claim that nothing ran.
    pub fn fate(&self, request: &ApprovalRequest) -> Fate {
        let id = request.id();
        let now = SystemTime::now();
        let live = |sub| self.live(sub, id, now);
        // A marker older than the answer it is read for is left from an earlier approval.
        let used_since = |at| {
            live(USED)
                .filter(|marker| marker.at_ms >= millis(at))
                .map(|marker| Fate::Used(marker.run_state()))
        };
        // An answer still to be claimed serves the next identical call, whenever it was given;
        // a claim takes a denial first.
        if live(DENIED).is_some() {
            return Fate::Denied;
        }
        if live(GRANTS).is_some() {
            return Fate::Unspent;
        }
        let Some(raw) = self.answer_to(request, now) else {
            let open = self.filed_at_at(id, now).is_some();
            return if open { Fate::Open } else { Fate::Unknown };
        };
        match raw.verdict {
            RawVerdictKind::Denied => Fate::Denied,
            RawVerdictKind::Approved => used_since(to_time(raw.at_ms)).unwrap_or(Fate::Unknown),
            RawVerdictKind::Withdrawn if self.filed_at_at(id, now).is_some() => Fate::Open,
            // What closed may be a later filing, after a call used the approval of this one.
            // Without that call's marker, the approval alone says that it may have.
            RawVerdictKind::Withdrawn => used_since(request.at).unwrap_or_else(|| {
                if raw.approved_ms.is_some_and(|ms| ms >= millis(request.at)) {
                    Fate::Unknown
                } else {
                    Fate::Closed
                }
            }),
        }
    }

    /// The stored verdict that answered `request`: recorded no earlier than the request was
    /// filed, and live at `now`.
    fn answer_to(&self, request: &ApprovalRequest, now: SystemTime) -> Option<RawVerdict> {
        read_raw_verdict(&self.file(DECIDED, &request.id), &request.id).filter(|raw| {
            raw.at_ms >= millis(request.at) && !expired(now, to_time(raw.at_ms), DECISION_TTL)
        })
    }

    /// When the call `id` was last approved, if that is under an hour ago; a denial or withdrawal
    /// since then does not hide it. Read-only and never fails.
    pub fn last_approval(&self, id: &str) -> Option<SystemTime> {
        if !valid_id(id) {
            return None;
        }
        self.latest_approval(id)
            .map(to_time)
            .filter(|at| !expired(SystemTime::now(), *at, DECISION_TTL))
    }

    /// The reason of the denial that answered `request`, claimed by a call or not. Read-only and
    /// never fails.
    pub fn denial_reason(&self, request: &ApprovalRequest) -> Option<String> {
        let now = SystemTime::now();
        // A live denial is the answer even without a reason; an older one's is not its own.
        if let Some(live) = self.live(DENIED, &request.id, now) {
            return live.reason;
        }
        self.answer_to(request, now)
            .filter(|raw| matches!(raw.verdict, RawVerdictKind::Denied))
            .and_then(|raw| raw.reason)
    }

    /// When the call `id` was last approved, as its stored verdict tells, for the verdict that
    /// replaces it.
    fn latest_approval(&self, id: &str) -> Option<u64> {
        let raw = read_raw_verdict(&self.file(DECIDED, id), id)?;
        match raw.verdict {
            RawVerdictKind::Approved => Some(raw.at_ms),
            RawVerdictKind::Denied | RawVerdictKind::Withdrawn => raw.approved_ms,
        }
    }

    /// The id of a live grant for the same workspace, connection and SQL as `request` but
    /// another target, else None. Read-only and never fails.
    pub fn changed_grant(&self, request: &ApprovalRequest) -> Option<String> {
        // Newest grant wins; equal times fall back to the smallest id so the answer is stable.
        self.for_other_targets(GRANTS, request)
            .into_iter()
            .min_by(|(at_a, id_a), (at_b, id_b)| at_b.cmp(at_a).then_with(|| id_a.cmp(id_b)))
            .map(|(_, id)| id)
    }

    /// Whether the call of `request` was approved for another target, with that approval given or
    /// used within the hour. Read-only and never fails.
    pub fn approved_elsewhere(&self, request: &ApprovalRequest) -> bool {
        [GRANTS, USED]
            .into_iter()
            .any(|sub| !self.for_other_targets(sub, request).is_empty())
    }

    /// The time and id of each live file in `sub`, grants or used markers, that records the call
    /// of `request` with another target.
    fn for_other_targets(&self, sub: &str, request: &ApprovalRequest) -> Vec<(u64, String)> {
        let call = call_id(request);
        let now = SystemTime::now();
        let Ok(entries) = std::fs::read_dir(self.dir.join(sub)) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let id = name.to_str()?.strip_suffix(".json")?;
                if !valid_id(id) || id == request.id {
                    return None;
                }
                let raw = read_raw_decision(&entry.path(), id)?;
                let live = !expired(now, to_time(raw.at_ms), DECISION_TTL);
                (live && raw.call.as_deref() == Some(call.as_str()))
                    .then(|| (raw.at_ms, id.to_owned()))
            })
            .collect()
    }

    /// Deletes waiter markers that are malformed, passed at `now` or older than an hour. A
    /// file not named like a marker, such as a marker still being staged, waits the hour.
    fn prune_markers(&self, now: SystemTime) {
        let Ok(entries) = std::fs::read_dir(self.dir.join(WAITING)) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|m| expired(now, m, DECISION_TTL));
            let drop = match name.to_str().and_then(marker_id) {
                Some(id) => stale || read_marker(&path, id).is_none_or(|until| until <= now),
                None => stale,
            };
            if drop {
                remove_quietly(&path);
            }
        }
    }

    fn file(&self, sub: &str, id: &str) -> PathBuf {
        self.dir.join(sub).join(format!("{id}.json"))
    }

    /// Writes `value` to a temp file in `sub` and renames it to `target`. Without `replace`,
    /// an existing target fails with `AlreadyExists`. Temp files are created 0600.
    fn write(
        &self,
        sub: &str,
        value: &impl Serialize,
        target: &Path,
        replace: bool,
    ) -> std::io::Result<()> {
        let tmp = self.staged(sub, value)?;
        if replace {
            tmp.persist(target).map_err(|e| e.error)?;
        } else {
            tmp.persist_noclobber(target).map_err(|e| e.error)?;
        }
        Ok(())
    }

    /// `value` written and synced to a 0600 temp file in `sub`, ready to rename into place.
    fn staged(
        &self,
        sub: &str,
        value: &impl Serialize,
    ) -> std::io::Result<tempfile::NamedTempFile> {
        let mut tmp = tempfile::NamedTempFile::new_in(self.dir.join(sub))?;
        serde_json::to_writer(&mut tmp, value)?;
        tmp.flush()?;
        tmp.as_file().sync_all()?;
        Ok(tmp)
    }

    /// A name in `sub` unique to this call, for taking `<id>.json` by renaming it there.
    fn unique(&self, sub: &str, id: &str, what: &str) -> PathBuf {
        static TAKES: AtomicU64 = AtomicU64::new(0);
        let n = TAKES.fetch_add(1, Ordering::Relaxed);
        self.dir
            .join(sub)
            .join(format!("{id}.json.{}.{n}.{what}", std::process::id()))
    }

    /// Renames `sub/<id>.json` to a name unique to this call, then reads and deletes it.
    /// Some only for a valid decision younger than an hour; the rename makes the take atomic.
    fn take(&self, sub: &str, id: &str) -> Result<Option<RawDecision>, ApprovalError> {
        let from = self.file(sub, id);
        let to = self.unique(sub, id, "claim");
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unavailable(&from, e)),
        }
        let raw = read_raw_decision(&to, id);
        remove_quietly(&to);
        Ok(raw.filter(|r| !expired(SystemTime::now(), to_time(r.at_ms), DECISION_TTL)))
    }

    /// Visits each `<id>.json` in `sub`, deleting it unless `keep` says otherwise; any other
    /// file is deleted once its mtime is older than an hour.
    fn prune(&self, sub: &str, now: SystemTime, mut keep: impl FnMut(&Path, &str) -> bool) {
        let Ok(entries) = std::fs::read_dir(self.dir.join(sub)) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let id = name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .filter(|id| valid_id(id));
            let drop = match id {
                Some(id) => !keep(&path, id),
                None => entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|m| expired(now, m, DECISION_TTL)),
            };
            if drop {
                remove_quietly(&path);
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RawRequest {
    v: u32,
    id: String,
    at_ms: u64,
    workspace: String,
    connection: String,
    sql: String,
    writes: RawWrites,
    unguarded: Vec<RawUnguarded>,
    target: String,
    target_display: String,
    /// The two parts `target` is composed of; both absent when it is the configuration alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reached: Option<String>,
    /// Set only when an AI call waits on the answer; absent otherwise.
    #[serde(default, skip_serializing_if = "is_false")]
    waits: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize)]
struct RawDecision {
    v: u32,
    id: String,
    at_ms: u64,
    /// Why the user denied the call; absent on grants and on files from before reasons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// The call an approval answered, target left out, also on the marker of its use; absent on
    /// denials and on older markers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    call: Option<String>,
    /// The nonce of the claim a used marker records; absent elsewhere and on older markers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claim: Option<String>,
    /// How the claimed run ended (`ran`, `failed`, `not_run`); absent until it reports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
}

impl RawDecision {
    fn now(id: &str) -> RawDecision {
        RawDecision {
            v: VERSION,
            id: id.to_owned(),
            at_ms: millis(SystemTime::now()),
            reason: None,
            call: None,
            claim: None,
            outcome: None,
        }
    }

    /// How the run a used marker stands for ended; Started when it did not say.
    fn run_state(&self) -> GrantState {
        match self.outcome.as_deref() {
            Some("ran") => GrantState::Ran,
            Some("failed") => GrantState::Failed,
            Some("not_run") => GrantState::NotRun,
            _ => GrantState::Started,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct RawMarker {
    v: u32,
    id: String,
    until_ms: u64,
}

/// The id a marker file name `<id>.<16 lowercase hex>.json` names, else None.
fn marker_id(name: &str) -> Option<&str> {
    let (id, nonce) = name.strip_suffix(".json")?.split_once('.')?;
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (valid_id(id) && nonce.len() == 16 && hex(nonce)).then_some(id)
}

/// The `until` of a valid marker for `id`; a marker whose `id` field differs is invalid.
fn read_marker(path: &Path, id: &str) -> Option<SystemTime> {
    let raw: RawMarker = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (raw.v == VERSION && raw.id == id).then(|| to_time(raw.until_ms))
}

/// 16 lowercase hex chars unique enough to tell waiters on one call apart; std's randomly
/// keyed hasher over process, counter and time stands in for a random source.
fn marker_nonce() -> String {
    static NONCES: AtomicU64 = AtomicU64::new(0);
    let n = NONCES.fetch_add(1, Ordering::Relaxed);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let hash = std::hash::RandomState::new().hash_one((std::process::id(), n, now));
    format!("{hash:016x}")
}

#[derive(Serialize, Deserialize)]
struct RawVerdict {
    v: u32,
    id: String,
    at_ms: u64,
    verdict: RawVerdictKind,
    /// The time of the latest approval that a denial or withdrawal replaced; absent when there
    /// was none, and on files from before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approved_ms: Option<u64>,
    /// Why the user denied the call, for a call that did not take the denial itself; absent on
    /// other verdicts and on files from before this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawVerdictKind {
    Approved,
    Denied,
    Withdrawn,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawWrites {
    Yes,
    No,
    Unknown,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawUnguarded {
    UpdateWithoutWhere,
    DeleteWithoutWhere,
    Drop,
    Truncate,
    UpdateAllDocuments,
    DeleteAllDocuments,
    FlushKeys,
    MergeWithoutCondition,
    /// A kind written by a newer version; skipped on read so the file still loads.
    #[serde(other)]
    Unknown,
}

impl From<&ApprovalRequest> for RawRequest {
    fn from(r: &ApprovalRequest) -> RawRequest {
        let (config, reached) = match &r.target.reached {
            Reached::Seen(h) => (Some(r.target.config.clone()), Some(h.clone())),
            Reached::Nothing | Reached::Unseen | Reached::Missing => (None, None),
        };
        RawRequest {
            v: VERSION,
            id: r.id.clone(),
            at_ms: millis(r.at),
            workspace: r.workspace.to_string_lossy().into_owned(),
            connection: r.connection.clone(),
            sql: r.sql.clone(),
            target: r.target.fingerprint.clone(),
            target_display: r.target.display.clone(),
            config,
            reached,
            waits: r.waits,
            writes: match r.writes {
                Writes::Yes => RawWrites::Yes,
                Writes::No => RawWrites::No,
                Writes::Unknown => RawWrites::Unknown,
            },
            unguarded: r
                .unguarded
                .iter()
                .map(|u| match u {
                    Unguarded::UpdateWithoutWhere => RawUnguarded::UpdateWithoutWhere,
                    Unguarded::DeleteWithoutWhere => RawUnguarded::DeleteWithoutWhere,
                    Unguarded::Drop => RawUnguarded::Drop,
                    Unguarded::Truncate => RawUnguarded::Truncate,
                    Unguarded::UpdateAllDocuments => RawUnguarded::UpdateAllDocuments,
                    Unguarded::DeleteAllDocuments => RawUnguarded::DeleteAllDocuments,
                    Unguarded::FlushKeys => RawUnguarded::FlushKeys,
                    Unguarded::MergeWithoutCondition => RawUnguarded::MergeWithoutCondition,
                })
                .collect(),
        }
    }
}

/// Reads a request file, accepting it only when its name, its `id` field and the id
/// recomputed from its content agree, so what is shown is exactly what a grant covers.
fn read_request(path: &Path, id: &str) -> Option<ApprovalRequest> {
    let raw: RawRequest = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let workspace = PathBuf::from(raw.workspace);
    // Older versions stored no parts, so without them the target is the configuration's own hash.
    let (config, reached) = match (raw.config, raw.reached) {
        (None, None) => (raw.target.clone(), Reached::Nothing),
        (Some(config), Some(h)) if valid_id(&config) && valid_id(&h) => (config, Reached::Seen(h)),
        _ => return None,
    };
    let target = ApprovalTarget::compose(config, reached, raw.target_display);
    if raw.v != VERSION
        || raw.id != id
        || !valid_id(&raw.target)
        || target.fingerprint != raw.target
        || approval_id(&workspace, &raw.connection, &raw.sql, &target) != id
    {
        return None;
    }
    Some(ApprovalRequest {
        id: raw.id,
        at: to_time(raw.at_ms),
        workspace,
        connection: raw.connection,
        target,
        sql: raw.sql,
        writes: match raw.writes {
            RawWrites::Yes => Writes::Yes,
            RawWrites::No => Writes::No,
            RawWrites::Unknown => Writes::Unknown,
        },
        unguarded: raw
            .unguarded
            .into_iter()
            .filter_map(|u| match u {
                RawUnguarded::UpdateWithoutWhere => Some(Unguarded::UpdateWithoutWhere),
                RawUnguarded::DeleteWithoutWhere => Some(Unguarded::DeleteWithoutWhere),
                RawUnguarded::Drop => Some(Unguarded::Drop),
                RawUnguarded::Truncate => Some(Unguarded::Truncate),
                RawUnguarded::UpdateAllDocuments => Some(Unguarded::UpdateAllDocuments),
                RawUnguarded::DeleteAllDocuments => Some(Unguarded::DeleteAllDocuments),
                RawUnguarded::FlushKeys => Some(Unguarded::FlushKeys),
                RawUnguarded::MergeWithoutCondition => Some(Unguarded::MergeWithoutCondition),
                RawUnguarded::Unknown => None,
            })
            .collect(),
        waits: raw.waits,
    })
}

/// The time of a valid grant or denial file for `id`.
fn read_decision(path: &Path, id: &str) -> Option<SystemTime> {
    read_raw_decision(path, id).map(|raw| to_time(raw.at_ms))
}

/// A valid grant or denial file for `id`, with any reason it carries.
fn read_raw_decision(path: &Path, id: &str) -> Option<RawDecision> {
    let raw: RawDecision = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (raw.v == VERSION && raw.id == id).then_some(raw)
}

/// The time and answer of a valid `decided/<id>.json`.
fn read_verdict(path: &Path, id: &str) -> Option<(SystemTime, Verdict)> {
    let raw = read_raw_verdict(path, id)?;
    let verdict = match raw.verdict {
        RawVerdictKind::Approved => Verdict::Approved,
        RawVerdictKind::Denied => Verdict::Denied,
        RawVerdictKind::Withdrawn => Verdict::Withdrawn,
    };
    Some((to_time(raw.at_ms), verdict))
}

/// A valid `decided/<id>.json`, with the earlier approval it may name.
fn read_raw_verdict(path: &Path, id: &str) -> Option<RawVerdict> {
    let raw: RawVerdict = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (raw.v == VERSION && raw.id == id).then_some(raw)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Refuses anything but 64 lowercase hex chars, so no id can name another path.
fn check_id(id: &str) -> Result<(), ApprovalError> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(ApprovalError::InvalidId { id: id.to_owned() })
    }
}

/// True when `at` lies more than `ttl` before `now`, or more than MAX_CLOCK_SKEW after it.
fn expired(now: SystemTime, at: SystemTime, ttl: Duration) -> bool {
    match now.duration_since(at) {
        Ok(age) => age > ttl,
        Err(ahead) => ahead.duration() > MAX_CLOCK_SKEW,
    }
}

fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn to_time(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

fn remove_quietly(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn unavailable(path: &Path, e: impl std::fmt::Display) -> ApprovalError {
    ApprovalError::Unavailable {
        path: path.to_path_buf(),
        message: e.to_string(),
    }
}

/// Creates `dir` if missing and sets it to 0700 even when it already existed looser.
#[cfg(unix)]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests;
