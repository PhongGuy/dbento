//! `dbento mcp`: open the workspace as the other subcommands do and serve it over stdio.
//! Stdout carries the protocol, so every message here goes to stderr.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dbento_core::TempRecords;
use dbento_mcp::{DbentoServer, McpOptions};

use crate::{Exit, open_workspace, secret};

#[derive(clap::Args)]
pub(crate) struct McpArgs {
    /// Expose only this connection; repeat for several. A parent with `databases` also exposes
    /// every database it defines: adding `databases = "all"` widens this to every database its
    /// login can reach, and their results are untrusted input. Without it every connection is
    /// served.
    #[arg(long = "connection", value_name = "NAME")]
    pub connections: Vec<String>,
    /// The statement timeout for every call, in seconds; a connection's shorter timeout wins.
    #[arg(long, value_name = "SECS", default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: u64,
    /// How long `execute` waits for the user's answer in the app, in seconds (0 answers at once).
    #[arg(long, value_name = "SECS", default_value_t = dbento_mcp::DEFAULT_APPROVAL_WAIT_SECS,
          value_parser = clap::value_parser!(u64).range(0..=600))]
    pub approval_wait: u64,
}

/// Exit 0 when the client disconnects, 2 when no workspace opens (message on stderr), 1 on a
/// transport failure, and on Unix 129, 130 or 143 when SIGHUP, SIGINT or SIGTERM stops it.
/// Nothing but the protocol is written to stdout.
pub(crate) async fn serve(workspace: Option<&Path>, args: &McpArgs) -> anyhow::Result<Exit> {
    let server = match server(workspace, args) {
        Ok(server) => server,
        Err(e) => {
            eprintln!("error: {e:#}");
            return Ok(Exit::Refused);
        }
    };
    // Watch before serving so a signal during startup is not lost; a signal drops the serve
    // future and returns, and main stops the ProxyCommands once the runtime is gone.
    let signalled = signalled();
    tokio::select! {
        served = dbento_mcp::serve_stdio(server) => match served {
            Ok(()) => Ok(Exit::Ok),
            Err(e) => {
                eprintln!("error: {e}");
                Ok(Exit::Failed)
            }
        },
        exit = signalled => Ok(exit),
    }
}

/// The exit for the first SIGTERM, SIGHUP or SIGINT; pending if they cannot be watched.
#[cfg(unix)]
fn signalled() -> impl std::future::Future<Output = Exit> {
    use tokio::signal::unix::{SignalKind, signal};
    let registered = (|| {
        Ok::<_, std::io::Error>((
            signal(SignalKind::terminate())?,
            signal(SignalKind::hangup())?,
            signal(SignalKind::interrupt())?,
        ))
    })();
    async move {
        let (mut term, mut hup, mut int) = match registered {
            Ok(signals) => signals,
            Err(e) => {
                eprintln!("warning: cannot watch for signals: {e}");
                return std::future::pending().await;
            }
        };
        tokio::select! {
            _ = term.recv() => Exit::Terminated,
            _ = hup.recv() => Exit::Hangup,
            _ = int.recv() => Exit::Interrupted,
        }
    }
}

/// Off Unix nothing is watched: the client's disconnect is the only way out.
#[cfg(not(unix))]
fn signalled() -> impl std::future::Future<Output = Exit> {
    std::future::pending()
}

/// The server for the resolved workspace, with history and approvals shared with the app's
/// state directory.
fn server(workspace: Option<&Path>, args: &McpArgs) -> anyhow::Result<DbentoServer> {
    let ws = open_workspace(workspace)?;
    let mut options = McpOptions::new(ws.dir())
        .timeout(Duration::from_secs(args.timeout))
        .approval_wait(Duration::from_secs(args.approval_wait));
    // Without the flag nothing is filtered; an empty expose set would hide every connection.
    if !args.connections.is_empty() {
        options = options.expose(args.connections.iter().cloned());
    }
    if let Some(path) = dbento_core::paths::history_file() {
        options = options.history_file(path);
    }
    if let Some(path) = dbento_core::paths::approvals_dir() {
        options = options.approvals_dir(path);
    }
    // The policy is the user's, written by the app; the audit log sits beside the history and
    // exports go to the per-user cache folder.
    if let Some(paths) = dbento_core::StatePaths::from_env() {
        options = options
            .ai_policy(paths.ai_policy)
            .ai_tuning_log(paths.ai_tuning)
            .export_dir(paths.mcp_exports)
            .temp_records(TempRecords::new(paths.temp_records));
    }
    if let Some(env) = crate::ssh::ssh_env() {
        options = options.ssh_env(env);
    }
    Ok(DbentoServer::new(options, Arc::new(secret::store()))?)
}
