//! A connection's link state, as the explorer and the status bar show it.

use std::sync::atomic::{AtomicU64, Ordering};

use dbento_core::{
    ConnectError, ConnectionConfig, EnvTargets, EnvUse, HintAudience, SecretError, SecretSource,
    env_target_fix, pin_env_target, proxy_password_env_var,
};

/// Whether `conn` shows as read-only, given what its session reported once connected: the
/// config's rule alone before a session, and a session can raise it, as a VIEWER login does.
pub fn shows_read_only(conn: &ConnectionConfig, session: Option<bool>) -> bool {
    conn.read_only() || session == Some(true)
}

/// Whether a connection has a live session: one per catalog or tab, merged per connection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum LinkState {
    /// No session is open or opening.
    #[default]
    Idle,
    /// A session is opening.
    Connecting,
    /// A session is open.
    Connected,
    /// A session failed, with its error.
    Failed(String),
}

impl LinkState {
    /// The stronger of the two: Failed, then Connecting, then Connected, then Idle; of two
    /// failures the first.
    pub fn merge(self, other: LinkState) -> LinkState {
        if other.rank() > self.rank() {
            other
        } else {
            self
        }
    }

    /// "not connected", "connecting", "connected" or "failed".
    pub fn word(&self) -> &'static str {
        match self {
            LinkState::Idle => "not connected",
            LinkState::Connecting => "connecting",
            LinkState::Connected => "connected",
            LinkState::Failed(_) => "failed",
        }
    }

    fn rank(&self) -> u8 {
        match self {
            LinkState::Idle => 0,
            LinkState::Connected => 1,
            LinkState::Connecting => 2,
            LinkState::Failed(_) => 3,
        }
    }
}

static CLOCK: AtomicU64 = AtomicU64::new(1);

/// The next stamp, from 1 up: later news anywhere in the process gets a higher one.
pub(crate) fn stamp() -> u64 {
    CLOCK.fetch_add(1, Ordering::Relaxed)
}

/// One session's link with when it last connected and last failed, so that news from different
/// sessions can be put in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct LinkNews {
    /// The session's link.
    pub state: LinkState,
    /// The stamp of its last successful connect.
    pub connected_at: Option<u64>,
    /// The stamp of its last failure.
    pub failed_at: Option<u64>,
}

impl LinkNews {
    /// News of `state` with its two stamps.
    pub fn new(state: LinkState, connected_at: Option<u64>, failed_at: Option<u64>) -> Self {
        LinkNews {
            state,
            connected_at,
            failed_at,
        }
    }
}

/// The merged link of one connection's sessions, `good` being the stamp of its last successful
/// connect, 0 for none. A failure older than `good` counts as Idle.
pub fn merged(news: impl IntoIterator<Item = LinkNews>, good: u64) -> LinkState {
    news.into_iter().fold(LinkState::Idle, |link, n| {
        let retired =
            matches!(n.state, LinkState::Failed(_)) && n.failed_at.is_some_and(|at| at < good);
        link.merge(if retired { LinkState::Idle } else { n.state })
    })
}

/// A failed connect as core typed it: the secret lookup or the connect itself.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum ConnectCause<'a> {
    /// The secret could not be read.
    Secret(&'a SecretError),
    /// The engine could not open a session.
    Connect(&'a ConnectError),
}

/// One sentence on how to fix `cause`, when the failure says what is wrong: a missing
/// variable to set, or a server that refused the connection.
pub fn fix_hint(cause: ConnectCause<'_>) -> Option<String> {
    match cause {
        ConnectCause::Secret(SecretError::Missing { variable }) => Some(format!(
            "Set {variable} or store the secret in the keychain from Edit connection."
        )),
        ConnectCause::Connect(ConnectError::Refused { address, .. }) => {
            Some(format!("Check that the server is running at {address}."))
        }
        ConnectCause::Secret(_) | ConnectCause::Connect(_) => None,
    }
}

/// The fix for a proxy that refused `owner`'s login: where its proxy password goes. None for
/// any other failure, an unreachable proxy included, since its error already names the address.
pub fn proxy_hint(owner: &str, e: &ConnectError) -> Option<String> {
    matches!(e, ConnectError::ProxyAuth { .. }).then(|| {
        format!(
            "Store the proxy password with `dbento secret set {owner} --proxy-password` or set {}.",
            proxy_password_env_var(owner)
        )
    })
}

/// Whether `e` failed at the connection's proxy, before the database was reached.
pub fn is_proxy_failure(e: &ConnectError) -> bool {
    matches!(
        e,
        ConnectError::ProxyConnect { .. } | ConnectError::ProxyAuth { .. }
    )
}

/// A session that could not open: the error as the tab shows it and, when known, its fix.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectFailure {
    /// The error text.
    pub message: String,
    /// What `fix_hint` says about it.
    pub fix: Option<String>,
    /// The environment secrets refused for a new target, which the user may allow; never values.
    pub retarget: Vec<EnvUse>,
}

impl ConnectFailure {
    /// A failure with `message` and an optional `fix`, and nothing to allow.
    pub fn new(message: String, fix: Option<String>) -> Self {
        ConnectFailure {
            message,
            fix,
            retarget: Vec::new(),
        }
    }

    /// The same failure offering `retarget` to be allowed.
    pub fn with_retarget(self, retarget: Vec<EnvUse>) -> Self {
        ConnectFailure { retarget, ..self }
    }
}

/// Pins each use in order (pin_env_target); the first failure stops it and says how many of
/// the targets were already allowed, since those stay pinned.
pub fn pin_retarget(targets: &dyn EnvTargets, uses: &[EnvUse]) -> Result<(), String> {
    for (done, u) in uses.iter().enumerate() {
        pin_env_target(targets, &u.variable, &u.target)
            .map_err(|e| format!("allowed {done} of {} targets, then: {e}", uses.len()))?;
    }
    Ok(())
}

/// A failed secret lookup for `conn`: an EnvTargetChanged carries env_target_fix's app wording
/// (Keychain wording when the variable is the one `secret = { env }` names), anything else fix_hint's.
pub fn secret_failure(e: &SecretError, conn: &ConnectionConfig) -> ConnectFailure {
    let fix = if let SecretError::EnvTargetChanged { variable, .. } = e {
        let named_by_file = matches!(conn.secret_source(), SecretSource::Env(v) if v == variable);
        env_target_fix(e, HintAudience::App, named_by_file)
    } else {
        fix_hint(ConnectCause::Secret(e))
    };
    ConnectFailure::new(e.to_string(), fix)
}
