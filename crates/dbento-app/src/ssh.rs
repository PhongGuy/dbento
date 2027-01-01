//! The SSH context every connect carries: core's SSH environment, the state folder a trusted
//! host key is written through, and the app's one host-key gate.

use std::sync::Arc;

use dbento_core::{
    ConnectError, ConnectionConfig, EnvTargets, EnvUse, FileEnvTargets, HostKey, HostKeyProblem,
    MemoryEnvTargets, ResolvedSsh, Secret, SecretError, SecretKey, SecretStore, SessionOptions,
    SshEnv, SshHome, SshHop, SshLinks, SshSecrets, StatePaths, WITHHELD, Workspace,
    known_hosts_line_fix, move_secret, refused_env_uses, resolve_ssh, ssh_secrets_for,
};

use crate::host_keys::{HostKeyAnswer, HostKeyGate, HostKeyPrompt};
use crate::link::{ConnectFailure, secret_failure};
use crate::ssh_prompt::SshPromptGate;

/// What a connect needs to reach a database through SSH. Without an env or state folder, SSH
/// connections are refused rather than handed to core, which would read the real home.
#[derive(Clone)]
pub struct SshContext {
    /// Core's SSH home, known_hosts and agent; None refuses SSH.
    pub env: Option<SshEnv>,
    /// What `trust_host_key` writes through and where [`RunnerSpec`](crate::runner::RunnerSpec)
    /// notes temporary files; None refuses SSH.
    pub state: Option<StatePaths>,
    /// The app's one gate for unknown host keys.
    pub gate: Arc<HostKeyGate<HostKey>>,
    /// The app's one queue of questions an SSH server asks at sign-in.
    pub prompts: Arc<SshPromptGate>,
    /// Signed-in SSH links shared by the sessions of one connection; clones of the context share it.
    pub links: SshLinks,
    /// Where environment secrets were sent before; every secret lookup checks it.
    pub env_targets: Arc<dyn EnvTargets>,
}

impl SshContext {
    /// A context over `env` and `state` with a fresh gate that has no prompt handler yet. The
    /// environment-secret record is the file under `state`; without one, its first use fails.
    pub fn new(env: Option<SshEnv>, state: Option<StatePaths>) -> SshContext {
        let env_targets = Arc::new(FileEnvTargets::from_state(state.as_ref()));
        SshContext {
            env,
            state,
            gate: HostKeyGate::new(),
            prompts: SshPromptGate::new(),
            links: SshLinks::default(),
            env_targets,
        }
    }

    /// No env, no state: SSH connections are refused. Its gate has no handler, so nothing is
    /// asked, and environment secrets are recorded in memory only.
    pub fn none() -> SshContext {
        SshContext {
            env_targets: Arc::new(MemoryEnvTargets::new()),
            ..SshContext::new(None, None)
        }
    }

    /// The SSH home resolution reads, when there is an env.
    pub fn home(&self) -> Option<&SshHome> {
        self.env.as_ref().map(SshEnv::home)
    }

    /// Moves `secrets`, a clone of the env and the prompt queue's prompter into `options`, and
    /// clears any link pool there: the session signs in on its own SSH connection.
    pub fn apply(&self, options: &mut SessionOptions, secrets: SshSecrets) {
        options.ssh_secrets = secrets;
        options.ssh_env.clone_from(&self.env);
        options.ssh_prompter = Some(self.prompts.prompter());
        options.ssh_links = None;
    }

    /// As `apply`, then hands core this context's link pool, so the session rides a signed-in
    /// SSH link that another session of the same connection already holds.
    pub fn apply_shared(&self, options: &mut SessionOptions, secrets: SshSecrets) {
        self.apply(options, secrets);
        options.ssh_links = Some(self.links.clone());
    }
}

/// The same words core's SshUnsupported uses for a missing home.
pub const NO_HOME: &str = "no home directory to read SSH settings from";

/// The fix for an SSH server that cannot be reached.
pub const CONNECT_HINT: &str =
    "Check that the SSH server is running and reachable at the SSH host and port.";

/// The fix for an SSH login that every method failed.
pub const AUTH_HINT: &str = "Store the SSH password or key passphrase from Edit connection, or check that your SSH agent holds the key.";

/// The fix for a jump host's failed sign-in; `{conn}` is the connection. It never names a bare
/// target flag, which would overwrite the target's own secret.
pub const JUMP_AUTH_HINT: &str = "A jump host signs in with your SSH agent, its own IdentityFile in ~/.ssh/config, or a password stored in Edit connection, Jump hosts (or `dbento secret set --ssh-password --jump N {conn}`).";

/// The fix for a tunnel the SSH server would not open to the database.
pub const TUNNEL_HINT: &str = "The SSH server could not reach the database. Check the database host as the SSH server sees it (localhost means the SSH server itself) and that the server allows TCP forwarding.";

/// The fix for an unknown host key nobody could be asked about; `{conn}` is the connection.
pub const UNKNOWN_KEY_HINT: &str = "Dbento has not seen this SSH server's host key. Run `dbento ssh trust {conn}` to check its fingerprint and trust it, then connect again.";

/// The fix for a server that asks questions where nobody can answer them.
pub const PROMPT_HINT: &str =
    "This SSH server asks questions at sign-in; open the connection in a query tab to answer them.";

/// The fix for answers the server stopped waiting for.
pub const PROMPT_TIMEOUT_HINT: &str = "The SSH server stopped waiting for the answers. Connect again and answer within its time limit.";

/// `conn`'s SSH secrets through core's `ssh_secrets_for`: a connection without an ssh table
/// never touches `store`; a tunnelled one is refused with NO_HOME when `ctx.env` is None.
pub fn ssh_secrets(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ctx: &SshContext,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<SshSecrets, ConnectFailure> {
    ssh_secrets_or(ws, conn, ctx, store, lookup, &|e| secret_failure(&e, conn))
}

/// As `ssh_secrets`, with a failed lookup described by `failure`: a query tab passes
/// `failure_for`, so a refused password offers its new target where the tab has the button.
pub fn ssh_secrets_or(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ctx: &SshContext,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    failure: &dyn Fn(SecretError) -> ConnectFailure,
) -> Result<SshSecrets, ConnectFailure> {
    if conn.ssh().is_none() {
        return Ok(SshSecrets::default());
    }
    let Some(env) = ctx.env.as_ref() else {
        return Err(ConnectFailure::new(NO_HOME.to_owned(), None));
    };
    ssh_secrets_for(ws, conn, env, store, lookup, &*ctx.env_targets).map_err(failure)
}

/// The lead of a refused environment secret's fix when the tab offers its Allow button.
pub const RETARGET_HINT: &str = "Choose Allow new target if you made this change. ";

/// The uses `conn` would refuse now; empty when the record cannot be read.
pub fn env_retarget(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ctx: &SshContext,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Vec<EnvUse> {
    // The SSH and jump hops are listed only when the route resolves, as core's resolvers see it.
    let resolved = match (conn.ssh(), ctx.env.as_ref()) {
        (Some(_), Some(env)) => resolve_ssh(conn, ws.dir(), env.home()).ok(),
        _ => None,
    };
    refused_env_uses(conn, resolved.as_ref(), lookup, &*ctx.env_targets).unwrap_or_default()
}

/// `secret_failure`, and for an EnvTargetChanged also the uses it refused; when there are
/// any, the fix leads with RETARGET_HINT, since the tab then shows the button it names.
pub fn failure_for(
    e: &SecretError,
    ws: &Workspace,
    conn: &ConnectionConfig,
    ctx: &SshContext,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> ConnectFailure {
    let f = secret_failure(e, conn);
    if !matches!(e, SecretError::EnvTargetChanged { .. }) {
        return f;
    }
    let uses = env_retarget(ws, conn, ctx, lookup);
    if uses.is_empty() {
        return f;
    }
    let fix = f.fix.as_ref().map(|fix| format!("{RETARGET_HINT}{fix}"));
    ConnectFailure { fix, ..f }.with_retarget(uses)
}

/// The prompt an SshHostKeyUnknown carries, for `with_trust`.
pub fn unknown_key(conn: &str, e: &ConnectError) -> Option<HostKeyPrompt<HostKey>> {
    let ConnectError::SshHostKeyUnknown { host, port, key } = e else {
        return None;
    };
    Some(HostKeyPrompt {
        connection: conn.to_owned(),
        host: host.clone(),
        port: *port,
        fingerprint: key.fingerprint(),
        key: key.clone(),
        via: key.via().to_vec(),
        proxy_command: key.proxy_command().map(str::to_owned),
    })
}

/// The fix for an SSH failure, or None when `e` is not one or its message says it all. A
/// changed key points at the command that clears it from the file that holds it; a revoked or
/// unreadable one never does, since forgetting would hide the problem.
pub fn ssh_hint(conn: &str, e: &ConnectError, ctx: &SshContext) -> Option<String> {
    if let ConnectError::SshConnect { .. } = e {
        Some(CONNECT_HINT.to_owned())
    } else if let ConnectError::SshAuth { hop, .. } = e {
        Some(if hop.is_some() {
            JUMP_AUTH_HINT.replace("{conn}", conn)
        } else {
            AUTH_HINT.to_owned()
        })
    } else if let ConnectError::SshTunnel { .. } = e {
        Some(TUNNEL_HINT.to_owned())
    } else if let ConnectError::SshPromptUnavailable { .. } = e {
        Some(PROMPT_HINT.to_owned())
    } else if let ConnectError::SshPromptTimedOut { .. } = e {
        Some(PROMPT_TIMEOUT_HINT.to_owned())
    } else if let ConnectError::SshHostKeyUnknown { .. } = e {
        Some(UNKNOWN_KEY_HINT.replace("{conn}", conn))
    } else if let ConnectError::SshHostKeyChanged {
        host,
        port,
        file,
        line,
        problem,
        ..
    } = e
    {
        changed_hint(conn, host, *port, file, *line, *problem, ctx)
    } else {
        None
    }
}

/// The fix for a refused known_hosts entry, by what is wrong with it.
fn changed_hint(
    conn: &str,
    host: &str,
    port: u16,
    file: &std::path::Path,
    line: usize,
    problem: HostKeyProblem,
    ctx: &SshContext,
) -> Option<String> {
    let path = file.display();
    if problem == HostKeyProblem::Changed {
        // The command is pasted into a POSIX shell: single quotes, each `'` closed and escaped.
        let quoted = format!("'{}'", path.to_string().replace('\'', r"'\''"));
        let ours = ctx.state.as_ref().map(|s| s.ssh_known_hosts.as_path()) == Some(file);
        // ssh-keygen names a non-default port in OpenSSH's bracketed form, quoted for the shell.
        let ident = if port == 22 {
            host.to_owned()
        } else {
            format!("'[{host}]:{port}'")
        };
        Some(if host == WITHHELD && !ours {
            // `ssh-keygen` would need the name, which holds a login.
            let fix = known_hosts_line_fix(file, line);
            format!(
                "The SSH server's host key changed. If it was rotated on purpose, {fix}, then connect again."
            )
        } else if ours {
            format!(
                "The SSH server's host key changed. If it was rotated on purpose, run `dbento ssh forget {conn}`, then connect again to check the new fingerprint."
            )
        } else {
            format!(
                "The SSH server's host key changed in {path}. If it was rotated on purpose, remove the old entry with `ssh-keygen -R {ident} -f {quoted}`, then connect again."
            )
        })
    } else if problem == HostKeyProblem::Revoked {
        Some(format!(
            "The SSH server's host key is revoked in {path}. Do not connect until the server's administrator replaces it."
        ))
    } else if problem == HostKeyProblem::Unreadable {
        Some(format!(
            "Line {line} of {path} cannot be read. Fix or remove that line, then connect again."
        ))
    } else if problem == HostKeyProblem::RevokedCa {
        Some(format!(
            "The SSH server's host certificate is signed by a CA revoked in {path}. Do not connect until the server's administrator replaces it."
        ))
    } else if [
        HostKeyProblem::CertExpired,
        HostKeyProblem::CertNotYetValid,
        HostKeyProblem::CertWrongPrincipal,
        HostKeyProblem::CertNotHost,
        HostKeyProblem::CertUnknownOption,
        HostKeyProblem::CertUntrustedCa,
        HostKeyProblem::CertSha1Signature,
    ]
    .contains(&problem)
    {
        Some("The SSH server's host certificate was refused. Ask the server's administrator to fix it; Dbento never offers to trust a server whose certificate fails.".to_owned())
    } else {
        None
    }
}

/// The failure a declined or conflicting question leaves (Trusted and Unasked never reach it;
/// they read as Declined).
pub fn not_trusted(conn: &str, host: &str, port: u16, answer: HostKeyAnswer) -> ConnectFailure {
    match answer {
        HostKeyAnswer::Conflicting => ConnectFailure::new(
            format!("the SSH server {host}:{port} showed two different host keys while Dbento was asking, so nothing was trusted"),
            Some("This can mean someone is intercepting the connection. Check with the server's administrator before connecting again.".to_owned()),
        ),
        HostKeyAnswer::Declined | HostKeyAnswer::Trusted | HostKeyAnswer::Unasked => {
            ConnectFailure::new(
                format!("the SSH host key of {host}:{port} was not trusted"),
                Some(format!(
                    "Connect again to check the fingerprint, or run `dbento ssh trust {conn}`."
                )),
            )
        }
    }
}

/// `e`'s text, with `ssh_hint`'s fix as a `\nhint: ` line when there is one; for the paths that
/// show a message without a separate fix (Test connection, a save's banner).
pub fn connect_message(conn: &str, e: &ConnectError, ctx: &SshContext) -> String {
    match ssh_hint(conn, e, ctx) {
        Some(h) => format!("{e}\nhint: {h}"),
        None => e.to_string(),
    }
}

/// Whether `e` is an SSH failure (every Ssh* variant, SshUnsupported included).
pub fn is_ssh_failure(e: &ConnectError) -> bool {
    matches!(
        e,
        ConnectError::SshConnect { .. }
            | ConnectError::SshAuth { .. }
            | ConnectError::SshUnsupported { .. }
            | ConnectError::SshHostKeyUnknown { .. }
            | ConnectError::SshHostKeyChanged { .. }
            | ConnectError::SshTunnel { .. }
            | ConnectError::SshPromptUnavailable { .. }
            | ConnectError::SshPromptCancelled { .. }
            | ConnectError::SshPromptTimedOut { .. }
    )
}

/// A connect failure as one message: an SSH failure is `connect_message` (its fix, never the
/// database-secret `db_hint`); any other keeps `db_hint` as a `\nhint: ` line.
pub fn failure_text(
    conn: &str,
    e: &ConnectError,
    db_hint: Option<&str>,
    ctx: &SshContext,
) -> String {
    match db_hint {
        Some(h) if !is_ssh_failure(e) => format!("{e}\nhint: {h}"),
        Some(_) | None => connect_message(conn, e, ctx),
    }
}

/// `not_trusted`'s message and fix as one text: "{message}\nhint: {fix}".
pub fn not_trusted_text(conn: &str, host: &str, port: u16, answer: HostKeyAnswer) -> String {
    let f = not_trusted(conn, host, port, answer);
    match f.fix {
        Some(fix) => format!("{}\nhint: {fix}", f.message),
        None => f.message,
    }
}

/// What a written connection edit does to the SSH keychain entries, in order: moves, drops,
/// then the typed secrets land at `password_to` / `passphrase_to`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SshFollow {
    /// Entries carried to the saved connection: the password pair first, then the passphrase.
    pub moves: Vec<(SecretKey, SecretKey)>,
    /// Entries nothing reads any more: the password first, then the passphrase.
    pub drops: Vec<SecretKey>,
    /// The saved connection's pinned password entry.
    pub password_to: Option<SecretKey>,
    /// The saved connection's passphrase entry.
    pub passphrase_to: Option<SecretKey>,
    /// Why the saved connection has no password entry.
    pub problem: Option<String>,
    /// The saved route's hop logins, outermost first; empty when direct, gone or unresolved.
    pub hop_logins: Vec<String>,
    /// Parallel to `hop_logins`: each hop's (password entry, passphrase entry) under the saved
    /// name.
    pub hop_keys: Vec<(SecretKey, SecretKey)>,
}

/// `conn` merged with `~/.ssh/config`, or why it cannot be.
fn resolve(
    ws: &Workspace,
    conn: &ConnectionConfig,
    home: Option<&SshHome>,
) -> Result<ResolvedSsh, String> {
    let home = home.ok_or_else(|| NO_HOME.to_owned())?;
    resolve_ssh(conn, ws.dir(), home).map_err(|e| {
        format!(
            "the SSH settings of {} cannot be resolved: {e}",
            conn.name()
        )
    })
}

fn hop_logins(r: &ResolvedSsh) -> Vec<String> {
    r.jumps.iter().map(SshHop::login).collect()
}

/// What Edit connection shows of a saved route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SshRoute {
    /// Each jump host's login, outermost first.
    pub hops: Vec<String>,
    /// The ProxyCommand that dials the first server, expanded.
    pub proxy_command: Option<String>,
}

/// The resolved route of `name`: empty without an ssh table; Err(NO_HOME) or why it did not
/// resolve. Reads `~/.ssh/config` and may run `ssh -G`: off the UI thread.
pub fn ssh_route(ws: &Workspace, name: &str, home: Option<&SshHome>) -> Result<SshRoute, String> {
    let Some(conn) = ws.declared(name).filter(|c| c.ssh().is_some()) else {
        return Ok(SshRoute::default());
    };
    let r = resolve(ws, conn, home)?;
    // Only the first server dialled carries a command: the outermost hop, else the target.
    let proxy_command = match r.jumps.first() {
        Some(hop) => hop.proxy_command.clone(),
        None => r.proxy_command.clone(),
    };
    Ok(SshRoute {
        hops: hop_logins(&r),
        proxy_command,
    })
}

/// The hop logins of `name` in `ws`, outermost first, as `ssh_route` resolves them.
pub fn jump_logins(
    ws: &Workspace,
    name: &str,
    home: Option<&SshHome>,
) -> Result<Vec<String>, String> {
    ssh_route(ws, name, home).map(|r| r.hops)
}

/// `old_name` in `base` became `name` in `now` (equal for an edit, absent in `base` for a new
/// one). Same login on a rename moves; a gone table drops both; another login drops the old
/// password; unresolvable `now` keeps the old entry. Reads `~/.ssh/config`: off the UI thread.
pub fn ssh_follow(
    base: &Workspace,
    old_name: &str,
    now: &Workspace,
    name: &str,
    home: Option<&SshHome>,
) -> SshFollow {
    let mut follow = SshFollow::default();
    let was = base.declared(old_name).filter(|c| c.ssh().is_some());
    let is = now.declared(name).filter(|c| c.ssh().is_some());
    // The old password and hop entries are only reachable through the logins they were
    // pinned to; an unresolvable old side moves and drops none of them.
    let old = was.and_then(|c| resolve(base, c, home).ok());
    let old_login = old.as_ref().map(ResolvedSsh::login);
    let old_hops = old.as_ref().map(hop_logins).unwrap_or_default();
    let old_hop_keys = |login: &str| {
        [
            base.ssh_jump_password_target(old_name, login),
            base.ssh_jump_key_passphrase_target(old_name, login),
        ]
    };
    let old_password = old_login
        .as_deref()
        .and_then(|l| base.ssh_password_target(old_name, l));
    let old_passphrase = was.and_then(|_| base.ssh_key_passphrase_target(old_name));
    let Some(is) = is else {
        follow.drops.extend(old_password);
        follow.drops.extend(old_passphrase);
        for login in &old_hops {
            follow
                .drops
                .extend(old_hop_keys(login).into_iter().flatten());
        }
        return follow;
    };
    let new = match resolve(now, is, home) {
        Ok(r) => Some(r),
        Err(problem) => {
            follow.problem = Some(problem);
            None
        }
    };
    let new_login = new.as_ref().map(ResolvedSsh::login);
    follow.password_to = new_login
        .as_deref()
        .and_then(|l| now.ssh_password_target(name, l));
    follow.passphrase_to = now.ssh_key_passphrase_target(name);
    // Another login drops the old pinned password; the same one moves it on a rename. An
    // unresolvable new login leaves the old entry where it is.
    if let (Some(from), Some(to)) = (old_password, follow.password_to.clone()) {
        if old_login != new_login {
            follow.drops.push(from);
        } else if from != to {
            follow.moves.push((from, to));
        }
    }
    if let (Some(from), Some(to)) = (old_passphrase, follow.passphrase_to.clone())
        && from != to
    {
        follow.moves.push((from, to));
    }
    // A hop still on the route keeps its entries (moved on a rename); a hop gone from it drops
    // them. Without a new route to check against, every hop entry stays where it is.
    let Some(new) = new else {
        return follow;
    };
    follow.hop_logins = hop_logins(&new);
    follow.hop_keys = follow
        .hop_logins
        .iter()
        .filter_map(|l| {
            now.ssh_jump_password_target(name, l)
                .zip(now.ssh_jump_key_passphrase_target(name, l))
        })
        .collect();
    for login in &old_hops {
        let [password, passphrase] = old_hop_keys(login);
        if !follow.hop_logins.contains(login) {
            follow.drops.extend(password.into_iter().chain(passphrase));
            continue;
        }
        let to = [
            now.ssh_jump_password_target(name, login),
            now.ssh_jump_key_passphrase_target(name, login),
        ];
        for (from, to) in [password, passphrase].into_iter().zip(to) {
            if let (Some(from), Some(to)) = (from, to)
                && from != to
            {
                follow.moves.push((from, to));
            }
        }
    }
    follow
}

/// A hop's shown login and what was typed for it: (login, password, key passphrase).
pub type TypedHop = (String, Option<Secret>, Option<Secret>);

/// Carries out `follow` on `store`: moves, drops, then stores the typed `password` and
/// `passphrase` at their entries (a typed secret without an entry is not stored). Each typed
/// hop lands only when the saved route still has its shown login at that place; otherwise
/// one line per refused hop says why, naming logins only.
pub fn apply_follow(
    store: &dyn SecretStore,
    follow: &SshFollow,
    password: Option<&Secret>,
    passphrase: Option<&Secret>,
    typed_hops: Vec<TypedHop>,
) -> Result<Vec<String>, SecretError> {
    for (from, to) in &follow.moves {
        move_secret(store, from, to)?;
    }
    for key in &follow.drops {
        store.delete(key)?;
    }
    for (key, secret) in [
        (&follow.password_to, password),
        (&follow.passphrase_to, passphrase),
    ] {
        if let (Some(key), Some(secret)) = (key, secret) {
            store.set(key, secret)?;
        }
    }
    // A secret typed against one login must never land under another: an unresolved route
    // or a hop that changed under the dialog refuses it rather than guess.
    let mut problems = Vec::new();
    for (n, (shown, password, passphrase)) in (1..).zip(typed_hops) {
        if password.is_none() && passphrase.is_none() {
            continue;
        }
        let at = n - 1;
        if follow.problem.is_some() {
            problems.push(format!(
                "jump host {n} cannot be checked: the route does not resolve"
            ));
            continue;
        }
        match (follow.hop_logins.get(at), follow.hop_keys.get(at)) {
            (Some(login), Some((password_to, passphrase_to))) if *login == shown => {
                for (key, secret) in [(password_to, password), (passphrase_to, passphrase)] {
                    if let Some(secret) = secret {
                        store.set(key, &secret)?;
                    }
                }
            }
            (Some(login), _) => problems.push(format!("jump host {n} is now {login}")),
            (None, _) => problems.push(format!("jump host {n} is no longer on the route")),
        }
    }
    Ok(problems)
}
