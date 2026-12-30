//! SSH tunnels: how a connection's `ssh` table is resolved before a tunnel opens, and
//! which host keys are trusted.

use crate::{
    ConnectionConfig, Engine, EnvTargets, SecretError, SecretStore, SshSecrets, Workspace,
};

mod agent_target;
mod auth;
pub(crate) use auth::how_to_store;
mod config_read;
mod jump;
mod kbd;
mod known_hosts;
pub(crate) use known_hosts::replace_file;
mod link;
mod openssh;
mod prompt;
#[cfg(unix)]
mod proxy;
pub use prompt::{SshPrompt, SshPromptCancelled, SshPromptField, SshPromptRequest, SshPrompter};
mod resolve;
mod share;
pub use share::SshLinks;
#[cfg(feature = "mongodb")]
pub(crate) mod socks;
mod ssh_g;
pub(crate) mod stream;
pub use known_hosts::{
    ForgetHostKeyError, HostKey, HostKeyProblem, HostKeyStatus, TrustHostKeyError, forget_host_key,
    known_hosts_line_fix, trust_host_key, user_known_hosts_lists,
};
pub(crate) use link::{Dialer, SshLink, SshStream, resolved, tunnel_target};
pub use link::{SshChainCheck, SshEnv, probe_host_key, ssh_channel_check};
pub use resolve::{
    IdentityAgent, MAX_JUMPS, ResolvedSsh, SshHome, SshHop, SshResolveError, resolve_ssh,
    ssh_warnings,
};

/// Stops every running ProxyCommand and its children within about 500 ms, and from then on
/// refuses to start one in this process (permanent: every caller is on its way out). A no-op
/// off Unix.
pub fn stop_proxies() {
    #[cfg(unix)]
    proxy::stop_all();
}

/// Runs `body`, then stops every ProxyCommand and refuses new ones, even if `body` panics;
/// the panic resumes after the stop. Relies on `panic = unwind` (the default): under
/// `panic = abort` nothing unwinds and the stop never runs.
pub fn stopping_proxies<T>(body: impl FnOnce() -> T) -> T {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    stop_proxies();
    match outcome {
        Ok(value) => value,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

/// Whether a connection on `engine` can reach its server through SSH in this build:
/// Postgres, MySQL/MariaDB and SQL Server always; Redis, SurrealDB, MongoDB and DynamoDB with
/// their features.
pub fn ssh_tunnels(engine: Engine) -> bool {
    [Engine::Postgres, Engine::Mssql, Engine::Mysql].contains(&engine)
        || (cfg!(feature = "redis") && engine == Engine::Redis)
        || (cfg!(feature = "surrealdb") && engine == Engine::Surrealdb)
        || (cfg!(feature = "mongodb") && engine == Engine::Mongodb)
        || (cfg!(feature = "dynamodb") && engine == Engine::Dynamodb)
}

/// The SSH secrets of `conn`: none without an `ssh` table or when it does not resolve
/// against `env`'s home (connect then reports why); else [`crate::resolve_ssh_secrets`].
pub fn ssh_secrets_for(
    ws: &Workspace,
    conn: &ConnectionConfig,
    env: &SshEnv,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<SshSecrets, SecretError> {
    if conn.ssh().is_none() {
        return Ok(SshSecrets::default());
    }
    match resolve_ssh(conn, ws.dir(), env.home()) {
        Ok(resolved) => crate::resolve_ssh_secrets(ws, conn, &resolved, store, lookup, targets),
        Err(_) => Ok(SshSecrets::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::ssh_tunnels;
    use crate::Engine;

    #[test]
    fn the_tunnelled_engines_follow_the_build() {
        for e in [Engine::Postgres, Engine::Mysql, Engine::Mssql] {
            assert!(ssh_tunnels(e), "{e:?}");
        }
        assert_eq!(ssh_tunnels(Engine::Redis), cfg!(feature = "redis"));
        assert_eq!(ssh_tunnels(Engine::Surrealdb), cfg!(feature = "surrealdb"));
        assert_eq!(ssh_tunnels(Engine::Mongodb), cfg!(feature = "mongodb"));
        assert_eq!(ssh_tunnels(Engine::Dynamodb), cfg!(feature = "dynamodb"));
        for e in [Engine::Sqlite, Engine::Duckdb, Engine::S3] {
            assert!(!ssh_tunnels(e), "{e:?}");
        }
    }
}
