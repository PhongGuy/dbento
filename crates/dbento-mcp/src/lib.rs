//! MCP server for Dbento: serves a workspace's databases to an AI client, read-only except
//! for `execute`, which runs one write only after the user approves that exact call in the app.
//! Every tool calls `dbento-core`, so the client sees what the CLI and app see.

#![forbid(unsafe_code)]
#![deny(missing_docs)]
// `execute` waits through deeply nested async functions, and proving them `Send` takes more than the
// default 128 steps. Newer compilers refuse to go past the limit.
#![recursion_limit = "256"]

mod claim;
mod client_log;
mod error;
mod execute;
mod explain;
mod export;
mod fence;
mod query;
mod saved;
mod server;
mod session;
mod tuning;
mod wait;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dbento_core::{EnvTargets, SshEnv, TempRecords};
use rmcp::ServiceExt;

pub use server::DbentoServer;

/// The default `--approval-wait`, in seconds; the CLI's default is this constant.
pub const DEFAULT_APPROVAL_WAIT_SECS: u64 = 40;

/// Looks up an environment variable by name; tests answer it without touching the process.
type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How far the run of an approved write has come; tests change the world between two steps.
#[doc(hidden)]
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovedStep {
    /// The approval is used and no session is open yet.
    Claimed,
    /// The session is open and reached what was approved; the last check is still to come.
    Opened,
}

/// Told about each step of an approved run, on the async runtime.
type StepHook = Arc<dyn Fn(ApprovedStep) + Send + Sync>;

/// The workspace to serve and the bounds every tool call runs under.
#[derive(Clone)]
pub struct McpOptions {
    workspace: PathBuf,
    expose: Option<BTreeSet<String>>,
    timeout: Duration,
    history_file: Option<PathBuf>,
    approvals_dir: Option<PathBuf>,
    env_lookup: EnvLookup,
    ssh_env: Option<SshEnv>,
    env_targets: Option<Arc<dyn EnvTargets>>,
    ai_policy: Option<PathBuf>,
    ai_tuning_log: Option<PathBuf>,
    approval_wait: Duration,
    approval_poll: Duration,
    approval_progress: Duration,
    approved_step: Option<StepHook>,
    export_dir: Option<PathBuf>,
    temp_records: Option<TempRecords>,
}

impl McpOptions {
    /// Serve every connection of the workspace at `workspace`, with a 30 second statement
    /// timeout, no history, and secrets' environment variables read from the process.
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        McpOptions {
            workspace: workspace.into(),
            expose: None,
            timeout: Duration::from_secs(30),
            history_file: None,
            approvals_dir: None,
            env_lookup: Arc::new(|name| std::env::var(name).ok()),
            ssh_env: None,
            env_targets: None,
            ai_policy: None,
            ai_tuning_log: None,
            approval_wait: Duration::from_secs(DEFAULT_APPROVAL_WAIT_SECS),
            approval_poll: Duration::from_millis(500),
            approval_progress: Duration::from_secs(10),
            approved_step: None,
            export_dir: None,
            temp_records: None,
        }
    }

    /// Expose only the connections named in `names`; the rest look nonexistent.
    pub fn expose(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.expose = Some(names.into_iter().map(Into::into).collect());
        self
    }

    /// The statement timeout for every query.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Append every query to the history file at `path`.
    pub fn history_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.history_file = Some(path.into());
        self
    }

    /// File approval requests and claim grants under `dir`; without it `execute` answers
    /// `approvals_unavailable`.
    pub fn approvals_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.approvals_dir = Some(dir.into());
        self
    }

    /// Answer secrets' environment variables with `lookup` instead of the process environment.
    pub fn env_lookup(
        mut self,
        lookup: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        self.env_lookup = Arc::new(lookup);
        self
    }

    /// The SSH home, known_hosts and agent for tunnelled connections; unset, the
    /// environment's (`SshEnv::from_env` of `StatePaths::from_env`).
    pub fn ssh_env(mut self, env: SshEnv) -> Self {
        self.ssh_env = Some(env);
        self
    }

    /// Record where environment secrets were sent in `targets`; unset, the file under
    /// `StatePaths::from_env()`.
    pub fn env_targets(mut self, targets: Arc<dyn EnvTargets>) -> Self {
        self.env_targets = Some(targets);
        self
    }

    /// Read the user's AI tuning policy from `path` on every call; unset, tuning is off.
    pub fn ai_policy(mut self, path: impl Into<PathBuf>) -> Self {
        self.ai_policy = Some(path.into());
        self
    }

    /// Append every `set_limits` attempt to the audit log at `path`; unset, `set_limits`
    /// answers `audit_unavailable` and changes nothing.
    pub fn ai_tuning_log(mut self, path: impl Into<PathBuf>) -> Self {
        self.ai_tuning_log = Some(path.into());
        self
    }

    /// How long `execute` waits for the user's answer to an approval request before it
    /// answers; zero answers `approval_required` at once. Default 40 seconds.
    pub fn approval_wait(mut self, wait: Duration) -> Self {
        self.approval_wait = wait;
        self
    }

    /// How often a waiting `execute` looks for the answer; default 500 ms.
    #[doc(hidden)]
    pub fn approval_poll(mut self, every: Duration) -> Self {
        self.approval_poll = every;
        self
    }

    /// How often an `execute` that waits or runs its statement reports progress; default 10 seconds.
    #[doc(hidden)]
    pub fn approval_progress(mut self, every: Duration) -> Self {
        self.approval_progress = every;
        self
    }

    /// Call `f` at each step of an approved run; unset, nothing is called.
    #[doc(hidden)]
    pub fn approved_step(mut self, f: impl Fn(ApprovedStep) + Send + Sync + 'static) -> Self {
        self.approved_step = Some(Arc::new(f));
        self
    }

    /// Write `export` files under `<dir>/<workspace key>`; unset, `export` answers
    /// `export_unavailable`.
    pub fn export_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.export_dir = Some(dir.into());
        self
    }

    /// Note the temporary file of every `export` in `records`, and remove what cut-off runs left
    /// when the server starts; unset, neither happens.
    pub fn temp_records(mut self, records: TempRecords) -> Self {
        self.temp_records = Some(records);
        self
    }
}

/// Why the server could not open its workspace or keep its transport running.
#[non_exhaustive]
#[derive(Debug, thiserror::Error)]
pub enum McpError {
    /// The workspace failed to open.
    #[error(transparent)]
    Open(#[from] dbento_core::OpenError),
    /// The stdio transport failed to start or broke while serving.
    #[error("MCP transport: {0}")]
    Transport(String),
}

/// Serves `server` over stdin and stdout until the client disconnects.
pub async fn serve_stdio(server: DbentoServer) -> Result<(), McpError> {
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| McpError::Transport(e.to_string()))?;
    // Name the client on stderr only; stdout carries the protocol.
    if let Some(info) = running.peer().peer_info() {
        eprintln!(
            "{}",
            client_log::client_line(&info.client_info.name, &info.client_info.version)
        );
    }
    running
        .waiting()
        .await
        .map_err(|e| McpError::Transport(e.to_string()))?;
    Ok(())
}
