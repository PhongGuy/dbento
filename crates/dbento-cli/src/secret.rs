//! The keychain store and `dbento secret set|delete|pin`. The secret never comes from argv.

use std::io::BufRead;
use std::sync::OnceLock;

use anyhow::{Context, bail};
use dbento_core::{
    Adopted, CaPem, ConnectError, ConnectionConfig, Engine, EnvTarget, EnvTargets, EnvUse,
    FileEnvTargets, HintAudience, KeychainStore, Secret, SecretError, SecretKey, SecretSource,
    SecretStore, SshHome, SshResolveError, StatePaths, TimedStore, Workspace, ai_password_env_var,
    database_env_var, env_target_fix, is_env_secret_name, jump_password_env_var, login_shown,
    pin_env_target, pinned_env_uses, proxy_password_env_var, refuse_login_host, resolve_ssh,
    ssh_password_env_var,
};

/// The platform keychain, opened on first use so a SQLite run never touches it.
/// If it cannot be opened, every call fails with that error.
#[derive(Default)]
pub(crate) struct LazyKeychain {
    store: OnceLock<Result<KeychainStore, SecretError>>,
}

impl LazyKeychain {
    fn store(&self) -> Result<&KeychainStore, SecretError> {
        // Debug-only seams so a subprocess test can see an unavailable or failing keychain
        // without the platform store being called.
        if cfg!(debug_assertions) && std::env::var_os("DBENTO_TEST_KEYCHAIN_FAILS").is_some() {
            return Err(SecretError::Failed {
                message: "failed by DBENTO_TEST_KEYCHAIN_FAILS".into(),
            });
        }
        if cfg!(debug_assertions) && std::env::var_os("DBENTO_TEST_NO_KEYCHAIN").is_some() {
            return Err(SecretError::Unavailable {
                message: "disabled by DBENTO_TEST_NO_KEYCHAIN".into(),
            });
        }
        self.store
            .get_or_init(KeychainStore::new)
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl SecretStore for LazyKeychain {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        self.store()?.get(key)
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        self.store()?.set(key, secret)
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        self.store()?.delete(key)
    }
}

/// The home whose `~/.ssh` resolves tunnels. Debug builds take `DBENTO_TEST_SSH_HOME` (user
/// "tester") instead, so a subprocess test never reads the real `~/.ssh`; beside it,
/// `DBENTO_TEST_SSH_OPENSSH` names the ssh that resolves that home's `.ssh/config`.
pub(crate) fn ssh_home() -> Option<SshHome> {
    if cfg!(debug_assertions)
        && let Some(dir) = std::env::var_os("DBENTO_TEST_SSH_HOME")
    {
        let home = SshHome::new(&dir, "tester");
        return Some(match std::env::var_os("DBENTO_TEST_SSH_OPENSSH") {
            Some(ssh) => {
                let config = std::path::Path::new(&dir).join(".ssh").join("config");
                home.with_openssh(ssh, Some(config))
            }
            None => home,
        });
    }
    SshHome::from_env()
}

/// The keychain with a time limit, so a locked keychain cannot hang the command.
pub(crate) fn store() -> TimedStore<LazyKeychain> {
    TimedStore::new(LazyKeychain::default())
}

/// Where this machine's environment secrets were sent before, under the state folder.
pub(crate) fn env_targets() -> FileEnvTargets {
    FileEnvTargets::from_state(StatePaths::from_env().as_ref())
}

/// Refuses a connection whose host holds a login, as a connect does: a secret stored or a variable
/// pinned now would stay bound to that host. An unknown name is left to the caller's own check.
pub(crate) fn refuse_bad_host(
    ws: &Workspace,
    name: &str,
    home: Option<&SshHome>,
) -> anyhow::Result<()> {
    let Some(conn) = ws.connection(name) else {
        return Ok(());
    };
    refuse_login_host(&conn)?;
    let ssh_host = conn.login_fields().iter().any(|f| f.key() == "ssh.host");
    // Only a resolve tells whether `ssh` would refuse the host; its other failures are not ours.
    if let (true, Some(home)) = (ssh_host, home)
        && let Err(e @ SshResolveError::LoginInField { .. }) = resolve_ssh(&conn, ws.dir(), home)
    {
        return Err(e.into());
    }
    Ok(())
}

/// The connection `name` when it keeps its secret in the keychain; otherwise an error that
/// says why not. Checked before any input is read, so a refused `set` never prompts.
pub(crate) fn keychain_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<&'w ConnectionConfig> {
    // The name is not echoed: the user may have typed the secret in its place.
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    if !conn.engine().capabilities().password {
        let engine = conn.engine().name();
        bail!("connection {name:?} has no secret: a {engine} connection opens without one");
    }
    match conn.secret_source() {
        SecretSource::Keychain => Ok(conn),
        // A refused name may be a pasted password, so only an accepted one is echoed.
        SecretSource::Env(variable) if is_env_secret_name(variable) => {
            bail!("connection {name:?} reads its secret from ${variable}, not the keychain")
        }
        SecretSource::Env(_) => {
            bail!(
                "connection {name:?} reads its secret from an environment variable, not the keychain"
            )
        }
        _ => bail!("connection {name:?} has secret = \"none\""),
    }
}

/// The connection `name` when it has a `tls_key`, whose passphrase can then be stored.
pub(crate) fn key_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<&'w ConnectionConfig> {
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    if conn.tls_key().is_none() {
        bail!("connection {name:?} has no tls_key, so there is no key passphrase");
    }
    Ok(conn)
}

/// Stores `secret` as the `tls_key` passphrase of connection `name`.
pub(crate) fn set_key_passphrase(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    store.set(&key_passphrase_target(ws, name)?, secret)?;
    Ok(())
}

/// Removes the stored `tls_key` passphrase of connection `name`.
pub(crate) fn delete_key_passphrase(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
) -> anyhow::Result<()> {
    store.delete(&key_passphrase_target(ws, name)?)?;
    Ok(())
}

/// The connection `name` when it has an `ssh` table, whose secrets can then be stored.
pub(crate) fn ssh_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<&'w ConnectionConfig> {
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    if conn.ssh().is_none() {
        bail!("connection {name:?} has no ssh table, so there is no SSH secret");
    }
    Ok(conn)
}

/// The `user@host:port` the SSH password of `name` is pinned to, resolved through `home`'s
/// `~/.ssh/config`; a construct dbento cannot honour refuses, so nothing is stored blind.
pub(crate) fn ssh_login(ws: &Workspace, name: &str, home: &SshHome) -> anyhow::Result<String> {
    Ok(resolve_ssh(ssh_connection(ws, name)?, ws.dir(), home)?.login())
}

/// Stores `secret` as the SSH password of connection `name`, pinned to its resolved login.
pub(crate) fn set_ssh_password(
    ws: &Workspace,
    name: &str,
    home: &SshHome,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    let login = ssh_login(ws, name, home)?;
    store.set(&ssh_password_target(ws, name, &login)?, secret)?;
    Ok(())
}

/// Removes the SSH password of connection `name`. When `~/.ssh/config` cannot be resolved, a
/// dbento.toml that writes both `user` and `port` still names the login; otherwise nothing is
/// touched and the error names the entry's account shape so it can be removed by hand.
pub(crate) fn delete_ssh_password(
    ws: &Workspace,
    name: &str,
    home: &SshHome,
    store: &dyn SecretStore,
) -> anyhow::Result<()> {
    let conn = ssh_connection(ws, name)?;
    let login = match resolve_ssh(conn, ws.dir(), home) {
        Ok(resolved) => resolved.login(),
        Err(e) => {
            let ssh = conn.ssh().context("the connection has no ssh table")?;
            match (ssh.user(), ssh.port()) {
                (Some(user), Some(port)) => format!("{user}@{}:{port}", ssh.host()),
                _ => bail!(
                    "cannot locate the SSH password of {name:?}: {e}\nIts keychain entry is service `dbento`, account [{:?}, {:?}, \"ssh_password\", \"<user>@<host>:<port>\"]; set user and port in the connection's ssh table so dbento can find it",
                    ws.dir().display().to_string(),
                    conn.secret_owner()
                ),
            }
        }
    };
    store.delete(&ssh_password_target(ws, name, &login)?)?;
    Ok(())
}

/// Stores `secret` as the passphrase of the SSH `identity_file` of connection `name`.
pub(crate) fn set_ssh_key_passphrase(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    store.set(&ssh_key_passphrase_target(ws, name)?, secret)?;
    Ok(())
}

/// Removes the stored SSH `identity_file` passphrase of connection `name`.
pub(crate) fn delete_ssh_key_passphrase(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
) -> anyhow::Result<()> {
    store.delete(&ssh_key_passphrase_target(ws, name)?)?;
    Ok(())
}

/// The connection `name` with a `proxy` table and `proxy.user`, plus the proxy login its
/// password is pinned to. A proxy without a user offers no auth, so it has no password slot.
pub(crate) fn proxy_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<(&'w ConnectionConfig, String)> {
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    let Some(proxy) = conn.proxy() else {
        bail!("connection {name:?} has no proxy table, so there is no proxy password");
    };
    let Some(login) = proxy.login() else {
        bail!("connection {name:?} has no proxy.user, so its proxy takes no password");
    };
    Ok((conn, login))
}

/// The proxy password key of connection `name`, refused without a proxy user.
fn proxy_password_target(ws: &Workspace, name: &str) -> anyhow::Result<SecretKey> {
    proxy_connection(ws, name)?;
    ws.proxy_password_target(name)
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// Stores `secret` as the proxy password of connection `name`, pinned to its proxy login.
pub(crate) fn set_proxy_password(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    store.set(&proxy_password_target(ws, name)?, secret)?;
    Ok(())
}

/// Removes the stored proxy password of connection `name`.
pub(crate) fn delete_proxy_password(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
) -> anyhow::Result<()> {
    store.delete(&proxy_password_target(ws, name)?)?;
    Ok(())
}

/// The connection `name` with an `ai.user`, the login whose password the AI slot holds.
pub(crate) fn ai_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<&'w ConnectionConfig> {
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    if conn.ai().and_then(|ai| ai.user()).is_none() {
        bail!("connection {name:?} has no ai.user, so there is no AI password");
    }
    if conn.engine() == Engine::Mssql {
        bail!(
            "connection {name:?} is SQL Server, whose AI sessions log in with the main password and impersonate ai.user, so there is no AI password"
        );
    }
    Ok(conn)
}

/// As `ai_connection`, also refusing `secret = "none"`, whose AI login takes no password; checked
/// before any prompt so a refused connection never asks for a secret.
pub(crate) fn ai_storable_connection<'w>(
    ws: &'w Workspace,
    name: &str,
) -> anyhow::Result<&'w ConnectionConfig> {
    let conn = ai_connection(ws, name)?;
    if matches!(conn.secret_source(), SecretSource::None) {
        bail!("connection {name:?} uses secret = \"none\", so its AI login takes no password");
    }
    Ok(conn)
}

/// The AI password key of connection `name`, from the connection `ai_connection` admitted.
/// Bound to the CA its `tls_ca` holds now, so the entry is the one a connect releases.
fn ai_password_target(ws: &Workspace, conn: &ConnectionConfig) -> anyhow::Result<SecretKey> {
    dbento_core::bound_ai_password_target(ws, conn.name())?
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// Stores `secret` as the AI login password of connection `name`, pinned to its AI login.
pub(crate) fn set_ai_password(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    let conn = ai_storable_connection(ws, name)?;
    store.set(&ai_password_target(ws, conn)?, secret)?;
    Ok(())
}

/// Removes the stored AI login password of connection `name`; allowed on `secret = "none"`, so a
/// stale entry can still be removed.
pub(crate) fn delete_ai_password(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
) -> anyhow::Result<()> {
    let conn = ai_connection(ws, name)?;
    store.delete(&ai_password_target(ws, conn)?)?;
    Ok(())
}

/// Which of a jump host's own secrets a command acts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JumpSecret {
    Password,
    KeyPassphrase,
}

impl JumpSecret {
    /// "password" or "key passphrase", as prompts and messages name it.
    pub(crate) fn noun(self) -> &'static str {
        match self {
            JumpSecret::Password => "password",
            JumpSecret::KeyPassphrase => "key passphrase",
        }
    }
}

/// A jump host picked from a connection's route: its 1-based place, the route's length and
/// the login its secrets are pinned to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PickedHop {
    pub(crate) n: usize,
    pub(crate) of: usize,
    pub(crate) login: String,
    /// The login as it may be printed.
    pub(crate) shown: String,
}

/// What a jump secret delete found, carrying the login acted on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JumpDeleted {
    Deleted(String),
    Absent(String),
}

/// Whether `selector` is written as `user@host:port`.
fn is_login_form(selector: &str) -> bool {
    selector.contains('@')
        && selector
            .rsplit_once(':')
            .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the login-form `selector` names `hop`: user and port exactly, host in any case.
fn names_hop(selector: &str, hop: &dbento_core::SshHop) -> bool {
    let Some((front, port)) = selector.rsplit_once(':') else {
        return false;
    };
    port.parse::<u16>() == Ok(hop.port)
        && front
            .strip_prefix(hop.user.as_str())
            .and_then(|rest| rest.strip_prefix('@'))
            .is_some_and(|host| host.eq_ignore_ascii_case(&hop.host_name))
}

/// The hop of `name`'s current route that `selector` names, by 1-based place, `user@host:port`
/// or alias. A refusal lists the hops but never quotes the selector, which may be a secret
/// typed in the wrong place.
pub(crate) fn pick_hop(
    ws: &Workspace,
    name: &str,
    home: &SshHome,
    selector: &str,
) -> anyhow::Result<PickedHop> {
    let conn = ssh_connection(ws, name)?;
    let jumps = resolve_ssh(conn, ws.dir(), home)?.jumps;
    if jumps.is_empty() {
        bail!("connection {name:?} has no jump host");
    }
    let matches: Vec<usize> =
        if !selector.is_empty() && selector.bytes().all(|b| b.is_ascii_digit()) {
            selector
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=jumps.len()).contains(n))
                .map(|n| n - 1)
                .into_iter()
                .collect()
        } else if is_login_form(selector) {
            (0..jumps.len())
                .filter(|&i| names_hop(selector, &jumps[i]))
                .collect()
        } else {
            (0..jumps.len())
                .filter(|&i| jumps[i].alias == selector)
                .collect()
        };
    let listed = listed(conn, &jumps);
    match matches.as_slice() {
        [i] => Ok(PickedHop {
            n: i + 1,
            of: jumps.len(),
            login: jumps[*i].login(),
            shown: login_shown(conn, &jumps[*i].login()).into_owned(),
        }),
        [] => bail!(
            "the --jump value names no jump host of {name:?}; pick one by place, alias or user@host:port: {listed}"
        ),
        _ => bail!(
            "the --jump value names more than one jump host of {name:?}; pick one by place or user@host:port: {listed}"
        ),
    }
}

/// The hops of a route as "1 user@host:port, 2 ...", the way refusals list them.
fn listed(conn: &ConnectionConfig, jumps: &[dbento_core::SshHop]) -> String {
    jumps
        .iter()
        .enumerate()
        .map(|(i, hop)| format!("{} {}", i + 1, login_shown(conn, &hop.login())))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The prompt for a jump host's secret, naming the hop by place and login.
pub(crate) fn jump_prompt(which: JumpSecret, conn: &str, hop: &PickedHop) -> String {
    format!(
        "SSH {} for jump host {} of {} of '{conn}' ({}): ",
        which.noun(),
        hop.n,
        hop.of,
        hop.shown
    )
}

/// The keychain key of `name`'s jump secret `which` for the hop logging in as `login`.
fn jump_target(
    ws: &Workspace,
    name: &str,
    which: JumpSecret,
    login: &str,
) -> anyhow::Result<SecretKey> {
    ssh_connection(ws, name)?;
    let key = match which {
        JumpSecret::Password => ws.ssh_jump_password_target(name, login),
        JumpSecret::KeyPassphrase => ws.ssh_jump_key_passphrase_target(name, login),
    };
    key.context("no such connection in dbento.toml; see `dbento connections`")
}

/// Stores `secret` under the picked hop's login in the jump slot `which`.
pub(crate) fn set_jump_secret(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    which: JumpSecret,
    hop: &PickedHop,
    secret: &Secret,
) -> anyhow::Result<()> {
    store.set(&jump_target(ws, name, which, &hop.login)?, secret)?;
    Ok(())
}

/// Removes a jump secret. A `user@host:port` selector needs no route: when the route resolves
/// and a hop matches, that hop's stored-form login is used, else the text as given. A place or
/// alias resolves like `pick_hop`. The key is read first, since the keychain's delete cannot
/// tell a missing entry.
pub(crate) fn delete_jump_secret(
    ws: &Workspace,
    name: &str,
    home: &SshHome,
    store: &dyn SecretStore,
    which: JumpSecret,
    selector: &str,
) -> anyhow::Result<JumpDeleted> {
    let login = if is_login_form(selector) {
        let conn = ssh_connection(ws, name)?;
        resolve_ssh(conn, ws.dir(), home)
            .ok()
            .and_then(|r| r.jumps.into_iter().find(|hop| names_hop(selector, hop)))
            .map_or_else(|| selector.to_owned(), |hop| hop.login())
    } else {
        pick_hop(ws, name, home, selector)?.login
    };
    let key = jump_target(ws, name, which, &login)?;
    if store.get(&key)?.is_none() {
        return Ok(JumpDeleted::Absent(login));
    }
    store.delete(&key)?;
    Ok(JumpDeleted::Deleted(login))
}

/// What `dbento secret delete --jump` reports. An absent login that names no current hop may be
/// a secret typed in the wrong place, so it is never printed; the current hops are listed instead.
pub(crate) fn jump_deleted_report(
    ws: &Workspace,
    name: &str,
    home: &SshHome,
    which: JumpSecret,
    deleted: &JumpDeleted,
) -> String {
    let noun = which.noun();
    let conn = ssh_connection(ws, name).ok();
    let shown = |login: &str| match conn {
        Some(conn) => login_shown(conn, login).into_owned(),
        None => login.to_owned(),
    };
    let login = match deleted {
        JumpDeleted::Deleted(login) => {
            return format!(
                "deleted the SSH {noun} for jump host {} of '{name}'",
                shown(login)
            );
        }
        JumpDeleted::Absent(login) => login,
    };
    let jumps = conn
        .and_then(|conn| resolve_ssh(conn, ws.dir(), home).ok())
        .map(|resolved| resolved.jumps)
        .unwrap_or_default();
    if jumps.iter().any(|hop| hop.login() == *login) {
        return format!(
            "no SSH {noun} stored for jump host {} of '{name}'; nothing deleted",
            shown(login)
        );
    }
    let mut report =
        format!("no SSH {noun} stored for that jump host login of '{name}'; nothing deleted");
    if let Some(conn) = conn.filter(|_| !jumps.is_empty()) {
        report.push_str("; its jump hosts are ");
        report.push_str(&listed(conn, &jumps));
    }
    report
}

/// The SSH password key of connection `name` logging in as `login`.
fn ssh_password_target(ws: &Workspace, name: &str, login: &str) -> anyhow::Result<SecretKey> {
    ws.ssh_password_target(name, login)
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// The SSH key passphrase key of connection `name`, refused without an `ssh` table.
fn ssh_key_passphrase_target(ws: &Workspace, name: &str) -> anyhow::Result<SecretKey> {
    ssh_connection(ws, name)?;
    ws.ssh_key_passphrase_target(name)
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// The password key of keychain connection `name`, from the declared-only target, bound to the
/// CA its `tls_ca` holds now.
fn secret_target(ws: &Workspace, name: &str) -> anyhow::Result<SecretKey> {
    keychain_connection(ws, name)?;
    dbento_core::bound_secret_target(ws, name)?
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// The `tls_key` passphrase key of connection `name`, from the declared-only target.
fn key_passphrase_target(ws: &Workspace, name: &str) -> anyhow::Result<SecretKey> {
    key_connection(ws, name)?;
    ws.key_passphrase_target(name)
        .context("no such connection in dbento.toml; see `dbento connections`")
}

/// Where a missing secret can be supplied; see `dbento_core::secret_hint`.
pub(crate) fn connect_hint(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
) -> Option<String> {
    dbento_core::secret_hint(ws, conn, store)
}

/// The connect error alone, or `"{e}\nhint: {hint}"`.
pub(crate) fn with_hint(e: ConnectError, hint: Option<String>) -> anyhow::Error {
    match hint {
        Some(h) => anyhow::anyhow!("{e}\nhint: {h}"),
        None => anyhow::Error::new(e),
    }
}

/// `e` as a CLI error; an environment secret refused for a new target says how to confirm it.
pub(crate) fn explain(e: SecretError) -> anyhow::Error {
    match env_target_fix(&e, HintAudience::Cli, false) {
        Some(fix) => anyhow::anyhow!("{e}. {fix}"),
        None => anyhow::Error::new(e),
    }
}

/// The first line of `input` without its line ending; an empty secret is refused.
pub(crate) fn read_secret(input: &mut dyn BufRead) -> anyhow::Result<Secret> {
    let mut line = String::new();
    input
        .read_line(&mut line)
        .context("cannot read the secret")?;
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        bail!("the secret is empty");
    }
    Ok(Secret::new(line))
}

/// Stores `secret` for the keychain connection `name`, pinned to its current target, then
/// drops any entry saved under the bare name so it can never be sent elsewhere.
pub(crate) fn set(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    secret: &Secret,
) -> anyhow::Result<()> {
    store.set(&secret_target(ws, name)?, secret)?;
    store.delete(&SecretKey::legacy_password(ws.dir(), name))?;
    Ok(())
}

/// Removes the stored secret of the keychain connection `name` for its current target and
/// under the bare name. Both deletes are tried; the first failure is the error.
pub(crate) fn delete(ws: &Workspace, name: &str, store: &dyn SecretStore) -> anyhow::Result<()> {
    let pinned = store.delete(&secret_target(ws, name)?);
    let legacy = store.delete(&SecretKey::legacy_password(ws.dir(), name));
    pinned?;
    legacy?;
    Ok(())
}

/// What `secret pin` shows, whether a person must still answer, and what it will pin: the
/// legacy keychain password (`keychain`) and each set environment variable's current target.
/// `ca` is the one read of `tls_ca` the target shows, and the bytes `pin` binds.
#[derive(Debug)]
pub(crate) struct PinPlan {
    pub(crate) target: String,
    pub(crate) ca: Option<CaPem>,
    pub(crate) ask: bool,
    pub(crate) keychain: bool,
    pub(crate) env: Vec<EnvUse>,
}

impl PinPlan {
    /// The question a terminal answers before `name`'s planned secrets are pinned.
    pub(crate) fn question(&self, name: &str) -> String {
        let saved = self
            .keychain
            .then(|| format!("the saved password of '{name}'"));
        let names: Vec<_> = saved
            .into_iter()
            .chain(self.env.iter().map(|u| u.variable.clone()))
            .collect();
        format!("send {} to this server?", names.join(" and "))
    }
}

/// Refuses an undeclared name, nothing to pin (no legacy keychain entry and no set variable),
/// and any confirmation without `yes` or `terminal`; never writes. A `secret = { env }`
/// connection never asks the store; an Unavailable keychain counts as no keychain work. The SSH
/// table is resolved against `home` only when its password variable is set or, per `jump_set`,
/// some jump host password variable may be.
#[allow(clippy::too_many_arguments)] // the pin inputs plus the jump variable switch
pub(crate) fn plan_pin(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
    home: Option<&SshHome>,
    jump_set: bool,
    yes: bool,
    terminal: bool,
) -> anyhow::Result<PinPlan> {
    // The name is not echoed: the user may have typed the secret in its place.
    let conn = ws.declared(name).ok_or_else(|| {
        anyhow::anyhow!("no such connection in dbento.toml; see `dbento connections`")
    })?;
    // An unreadable tls_ca leaves nothing pinnable: the keychain key cannot be bound and the
    // database and AI variables have no target, so say so instead of "nothing to pin".
    let ca = dbento_core::read_ca(conn)?;
    // The person approves the TLS mode and CA fingerprint the password will be bound to.
    let target = EnvTarget::database(conn, ca.as_ref())?
        .readable()
        .to_owned();
    let keychain_source = keychain_connection(ws, name).is_ok();
    let keychain = keychain_source && adoptable(ws, conn, store, ca.as_ref())?;
    // Resolving the tunnel may run `ssh -G`, so it waits until its password or some jump host
    // password is known to be set. A failed resolution keeps its reason for the refusal below.
    let ssh_variable = conn
        .ssh()
        .map(|_| ssh_password_env_var(conn.secret_owner()));
    let ssh_set = ssh_variable.as_deref().is_some_and(|v| env(v).is_some());
    let route = ssh_variable
        .as_ref()
        .filter(|_| ssh_set || jump_set)
        .map(|_| match home {
            None => Err("no home folder to read the SSH config from".to_owned()),
            Some(home) => resolve_ssh(conn, ws.dir(), home).map_err(|e| e.to_string()),
        });
    let resolved = route.as_ref().and_then(|r| r.as_ref().ok());
    let uses = pinned_env_uses(conn, resolved, env);
    if !keychain && uses.is_empty() {
        // Hops sharing an alias read one variable, so the refusal names it once.
        let mut hops: Vec<String> = Vec::new();
        for hop in resolved.into_iter().flat_map(|r| &r.jumps) {
            let variable = jump_password_env_var(&hop.alias);
            if !hops.contains(&variable) {
                hops.push(variable);
            }
        }
        let reason = route.and_then(Result::err);
        bail!(nothing_to_pin(
            name,
            conn,
            keychain_source,
            ssh_variable,
            hops,
            reason.clone().filter(|_| ssh_set),
            reason.filter(|_| jump_set),
        ));
    }
    if !yes && !terminal {
        let saved =
            keychain.then(|| format!("the saved password of {name:?} may be sent to {target}"));
        let what = saved
            .into_iter()
            .chain(
                uses.iter()
                    .map(|u| format!("{} may be sent to {}", u.variable, u.target.readable())),
            )
            .collect::<Vec<_>>()
            .join(" and ");
        bail!("no terminal to confirm that {what}; check the target, then pass --yes");
    }
    Ok(PinPlan {
        target,
        ca,
        ask: !yes,
        keychain,
        env: uses,
    })
}

/// Why `secret pin name` has nothing to do, naming each variable it checked but never a value.
/// `hops` are the jump host variables of a resolved route; `unpinnable` is why a set SSH
/// password, and `jumps_unpinnable` why a set jump host variable, could not be tied to a server.
fn nothing_to_pin(
    name: &str,
    conn: &ConnectionConfig,
    keychain_source: bool,
    ssh_variable: Option<String>,
    hops: Vec<String>,
    unpinnable: Option<String>,
    jumps_unpinnable: Option<String>,
) -> String {
    let proxy = EnvTarget::proxy(conn).map(|_| proxy_password_env_var(conn.secret_owner()));
    // An AI login variable exists wherever the AI login has a pin and a user; naming it needs
    // no CA read.
    let ai = (conn.ai_secret_pin().is_some()
        && conn.ai().and_then(|ai| ai.user()).is_some()
        && !matches!(conn.secret_source(), SecretSource::None))
    .then(|| ai_password_env_var(conn.secret_owner()));
    let (ssh_unset, ssh_set) = match unpinnable {
        Some(reason) => (None, ssh_variable.map(|v| (v, reason))),
        None => (ssh_variable, None),
    };
    let unset: Vec<_> = [database_env_var(conn), ai, ssh_unset]
        .into_iter()
        .flatten()
        .chain(hops)
        .chain(proxy)
        .map(|v| format!("${v}"))
        .collect();
    let mut causes = Vec::new();
    if keychain_source {
        causes.push(format!("'{name}' has no password saved before pinning"));
    }
    match unset.as_slice() {
        [] => {}
        [one] => causes.push(format!("{one} is not set")),
        [rest @ .., last] => causes.push(format!("{} and {last} are not set", rest.join(", "))),
    }
    if let Some((variable, reason)) = ssh_set {
        causes.push(format!("${variable} is set but cannot be pinned: {reason}"));
    }
    if let Some(reason) = jumps_unpinnable {
        causes.push(format!(
            "a ${}* variable is set but the jump hosts of '{name}' cannot be resolved to pin it: \
             {reason}",
            jump_password_env_var("")
        ));
    }
    if causes.is_empty() {
        return format!("nothing to pin: '{name}' sends no secret");
    }
    format!("nothing to pin: {}", causes.join(" and "))
}

/// Whether any name starts with `DBENTO_SSH_JUMP_PASSWORD_`, ASCII case-insensitive. It sees
/// names only, so `secret pin` can tell whether resolving the route may be worth it.
pub(crate) fn jump_password_var_set(names: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
    let prefix = jump_password_env_var("");
    names.into_iter().any(|name| {
        name.as_encoded_bytes()
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
    })
}

/// Adds each planned variable's target; returns the variable names.
pub(crate) fn pin_env(plan: &PinPlan, targets: &dyn EnvTargets) -> anyhow::Result<Vec<String>> {
    plan.env
        .iter()
        .map(|u| {
            pin_env_target(targets, &u.variable, &u.target)?;
            Ok(u.variable.clone())
        })
        .collect()
}

/// Whether any entry `secret pin` may adopt (legacy, v1 or other TLS mode) holds a password; an
/// Unavailable keychain counts as none.
fn adoptable(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    ca: Option<&CaPem>,
) -> anyhow::Result<bool> {
    for key in dbento_core::adoption_sources(ws, conn, ca)? {
        match store.get(&key) {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {}
            Err(SecretError::Unavailable { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}

/// Moves the legacy, v1 or other-TLS-mode password of `name` to the key of its current target,
/// bound to `ca`, the plan's read of `tls_ca` that the person confirmed.
pub(crate) fn pin(
    ws: &Workspace,
    name: &str,
    store: &dyn SecretStore,
    ca: Option<&CaPem>,
) -> anyhow::Result<Adopted> {
    keychain_connection(ws, name)?;
    Ok(dbento_core::adopt_legacy_password(store, ws, name, ca)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbento_core::Adopted;
    use dbento_core::{ConnectReason, MemoryStore, SecretKey};

    const TOML: &str = "dbento = 1\n[connections.kc]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.none]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.lite]\nengine = \"sqlite\"\npath = \"x.db\"\n";

    fn ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), TOML).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn set_and_delete_use_the_connection_key() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        let secret = read_secret(&mut "s3cret\r\nignored\n".as_bytes()).unwrap();
        set(&ws, "kc", &store, &secret).unwrap();
        let key = SecretKey::for_connection(&ws, ws.declared("kc").unwrap());
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "s3cret");
        delete(&ws, "kc", &store).unwrap();
        assert!(store.get(&key).unwrap().is_none());
    }

    #[test]
    fn the_key_passphrase_has_its_own_slot_and_needs_a_tls_key() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "{TOML}[connections.cert]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\ntls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\n"
        );
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        let secret = read_secret(&mut "pp\n".as_bytes()).unwrap();
        set_key_passphrase(&ws, "cert", &store, &secret).unwrap();
        let conn = ws.declared("cert").unwrap();
        let key = SecretKey::key_passphrase_for(&ws, conn);
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pp");
        assert!(
            store
                .get(&SecretKey::for_connection(&ws, conn))
                .unwrap()
                .is_none()
        );
        delete_key_passphrase(&ws, "cert", &store).unwrap();
        assert!(store.get(&key).unwrap().is_none());
        for name in ["kc", "lite", "missing"] {
            assert!(key_connection(&ws, name).is_err(), "{name}");
        }
    }

    #[test]
    fn empty_input_and_non_keychain_connections_are_refused() {
        let (_d, ws) = ws();
        assert!(read_secret(&mut "\n".as_bytes()).is_err());
        assert!(read_secret(&mut "".as_bytes()).is_err());
        for name in ["none", "lite", "missing"] {
            assert!(keychain_connection(&ws, name).is_err(), "{name}");
        }
    }

    struct Locked;
    impl SecretStore for Locked {
        fn get(&self, _: &SecretKey) -> Result<Option<Secret>, SecretError> {
            Err(SecretError::Unavailable {
                message: "locked".into(),
            })
        }
        fn set(&self, _: &SecretKey, _: &Secret) -> Result<(), SecretError> {
            unreachable!()
        }
        fn delete(&self, _: &SecretKey) -> Result<(), SecretError> {
            unreachable!()
        }
    }

    #[test]
    fn a_keychain_connection_hints_at_both_secret_places() {
        let (_d, ws) = ws();
        let hint =
            connect_hint(&ws, ws.declared("kc").unwrap(), &MemoryStore::new()).expect("a hint");
        assert!(hint.contains("dbento secret set kc"), "{hint}");
        assert!(hint.contains("DBENTO_SECRET_KC"), "{hint}");
        for name in ["none", "lite"] {
            assert!(
                connect_hint(&ws, ws.declared(name).unwrap(), &MemoryStore::new()).is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn with_hint_appends_the_hint_on_its_own_line() {
        let e = || dbento_core::ConnectError::Open {
            message: "refused".into(),
            cause: ConnectReason::Other,
        };
        assert_eq!(
            with_hint(e(), Some("set it".into())).to_string(),
            "cannot open the database: refused\nhint: set it"
        );
        assert_eq!(
            with_hint(e(), None).to_string(),
            "cannot open the database: refused"
        );
    }

    #[test]
    fn the_hint_says_why_the_keychain_was_unavailable() {
        let (_d, ws) = ws();
        let hint = connect_hint(&ws, ws.declared("kc").unwrap(), &Locked).unwrap();
        assert!(
            hint.contains("the keychain is unavailable: locked"),
            "{hint}"
        );
    }

    #[test]
    fn only_an_engine_that_connects_with_a_password_keeps_a_keychain_secret() {
        let dir = tempfile::tempdir().unwrap();
        let toml =
            format!("{TOML}[connections.my]\nengine = \"mysql\"\nhost = \"h\"\nuser = \"u\"\n");
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        let secret = read_secret(&mut "pw\n".as_bytes()).unwrap();
        set(&ws, "my", &store, &secret).unwrap();
        let key = SecretKey::for_connection(&ws, ws.declared("my").unwrap());
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pw");
        assert_eq!(
            keychain_connection(&ws, "lite").unwrap_err().to_string(),
            "connection \"lite\" has no secret: a sqlite connection opens without one"
        );
    }

    const PARENT: &str = "dbento = 1\n[connections.kc]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\ntls = \"verify\"\ntls_cert = \"c.crt\"\ntls_key = \"c.key\"\ndatabases = [\"app\"]\n";

    #[test]
    fn a_child_never_reaches_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), PARENT).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let secret = read_secret(&mut "pw\n".as_bytes()).unwrap();
        // `Locked` panics on set and delete, so a refusal here provably never touched the store.
        for name in ["kc/app", "kc/other"] {
            assert!(keychain_connection(&ws, name).is_err(), "{name}");
            assert!(key_connection(&ws, name).is_err(), "{name}");
            assert!(set(&ws, name, &Locked, &secret).is_err(), "{name}");
            assert!(delete(&ws, name, &Locked).is_err(), "{name}");
            assert!(
                set_key_passphrase(&ws, name, &Locked, &secret).is_err(),
                "{name}"
            );
            assert!(delete_key_passphrase(&ws, name, &Locked).is_err(), "{name}");
        }
        assert!(keychain_connection(&ws, "kc").is_ok());
        assert!(key_connection(&ws, "kc").is_ok());
    }

    const TUN: &str = "[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.tun.ssh]\nhost = \"bastion\"\nuser = \"ops\"\n";

    #[test]
    fn ssh_secrets_have_their_own_slots_and_need_an_ssh_table() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{TUN}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        let store = MemoryStore::new();
        let pw = read_secret(&mut "sshpw\n".as_bytes()).unwrap();
        let pp = read_secret(&mut "sshpp\n".as_bytes()).unwrap();
        set_ssh_password(&ws, "tun", &home, &store, &pw).unwrap();
        set_ssh_key_passphrase(&ws, "tun", &store, &pp).unwrap();
        let conn = ws.declared("tun").unwrap();
        let pw_key = SecretKey::ssh_password_for(&ws, conn, "ops@bastion:22");
        let pp_key = SecretKey::ssh_key_passphrase_for(&ws, conn);
        assert_eq!(store.get(&pw_key).unwrap().unwrap().expose(), "sshpw");
        assert_eq!(store.get(&pp_key).unwrap().unwrap().expose(), "sshpp");
        assert!(
            store
                .get(&SecretKey::for_connection(&ws, conn))
                .unwrap()
                .is_none()
        );
        delete_ssh_password(&ws, "tun", &home, &store).unwrap();
        delete_ssh_key_passphrase(&ws, "tun", &store).unwrap();
        assert!(store.get(&pw_key).unwrap().is_none());
        assert!(store.get(&pp_key).unwrap().is_none());
        // `Locked` panics on set and delete, so each refusal provably never touched the store.
        for name in ["kc", "lite", "missing"] {
            assert!(ssh_connection(&ws, name).is_err(), "{name}");
            assert!(
                set_ssh_password(&ws, name, &home, &Locked, &pw).is_err(),
                "{name}"
            );
            assert!(
                set_ssh_key_passphrase(&ws, name, &Locked, &pp).is_err(),
                "{name}"
            );
            assert!(
                delete_ssh_password(&ws, name, &home, &Locked).is_err(),
                "{name}"
            );
            assert!(
                delete_ssh_key_passphrase(&ws, name, &Locked).is_err(),
                "{name}"
            );
        }
        assert_eq!(
            ssh_connection(&ws, "kc").unwrap_err().to_string(),
            "connection \"kc\" has no ssh table, so there is no SSH secret"
        );
        assert_eq!(
            ssh_connection(&ws, "missing").unwrap_err().to_string(),
            "no such connection in dbento.toml; see `dbento connections`"
        );
    }

    /// A workspace holding `TOML` plus `tun_ssh` as tun's ssh table, and a home whose
    /// `.ssh/config` sends `bastion` through a ProxyCommand, so resolution always fails.
    fn unresolvable(
        tun_ssh: &str,
    ) -> (
        tempfile::TempDir,
        Workspace,
        tempfile::TempDir,
        dbento_core::SshHome,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let tun = format!(
            "[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\n{tun_ssh}"
        );
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{tun}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home_dir.path().join(".ssh")).unwrap();
        std::fs::write(
            home_dir.path().join(".ssh/config"),
            "Host bastion\n  ProxyCommand ssh -W %h:%p hop\n",
        )
        .unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        (dir, ws, home_dir, home)
    }

    #[test]
    fn delete_falls_back_to_a_complete_dbento_toml_login() {
        let (_d, ws, _h, home) = unresolvable("host = \"bastion\"\nport = 2222\nuser = \"ops\"\n");
        let store = MemoryStore::new();
        let conn = ws.declared("tun").unwrap();
        let key = SecretKey::ssh_password_for(&ws, conn, "ops@bastion:2222");
        store.set(&key, &Secret::new("pw")).unwrap();
        delete_ssh_password(&ws, "tun", &home, &store).unwrap();
        assert!(store.get(&key).unwrap().is_none());
    }

    #[test]
    fn delete_without_a_complete_login_names_the_entry_it_cannot_find() {
        let (_d, ws, _h, home) = unresolvable("host = \"bastion\"\n");
        let e = delete_ssh_password(&ws, "tun", &home, &Locked)
            .unwrap_err()
            .to_string();
        assert!(e.contains("ProxyCommand"), "{e}");
        assert!(
            e.contains("\"ssh_password\""),
            "the account shape is named: {e}"
        );
    }

    #[test]
    fn an_ssh_config_refusal_stops_the_password_before_the_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{TUN}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home_dir.path().join(".ssh")).unwrap();
        std::fs::write(
            home_dir.path().join(".ssh/config"),
            "Host bastion\n  ProxyCommand ssh -W %h:%p hop\n",
        )
        .unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        let pw = read_secret(&mut "sshpw\n".as_bytes()).unwrap();
        let e = set_ssh_password(&ws, "tun", &home, &Locked, &pw).unwrap_err();
        assert!(e.to_string().contains("ProxyCommand"), "{e}");
    }

    fn legacy(ws: &Workspace, name: &str) -> SecretKey {
        SecretKey::legacy_password(ws.dir(), name)
    }

    fn pinned(ws: &Workspace, name: &str) -> SecretKey {
        SecretKey::for_connection(ws, ws.declared(name).unwrap())
    }

    #[test]
    fn set_replaces_the_legacy_entry_and_delete_removes_both() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        set(&ws, "kc", &store, &Secret::new("x")).unwrap();
        assert_eq!(
            store.get(&pinned(&ws, "kc")).unwrap().unwrap().expose(),
            "x"
        );
        assert!(
            store.get(&legacy(&ws, "kc")).unwrap().is_none(),
            "set drops the legacy entry"
        );
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        delete(&ws, "kc", &store).unwrap();
        assert!(
            store.get(&pinned(&ws, "kc")).unwrap().is_none(),
            "the pinned entry is gone"
        );
        assert!(
            store.get(&legacy(&ws, "kc")).unwrap().is_none(),
            "the legacy entry is gone"
        );
    }

    #[test]
    fn pin_without_a_terminal_or_yes_refuses_and_writes_nothing() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        let e = plan_pin(&ws, "kc", &store, &|_| None, None, false, false, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("--yes"), "{e}");
        assert!(
            e.contains("postgres u@h:5432/d"),
            "the refusal names the target: {e}"
        );
        assert!(
            store.get(&legacy(&ws, "kc")).unwrap().is_some(),
            "the legacy entry stays"
        );
        assert!(
            store.get(&pinned(&ws, "kc")).unwrap().is_none(),
            "nothing was pinned"
        );
    }

    #[test]
    fn pin_asks_at_a_terminal_and_not_with_yes() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        let asked = plan_pin(&ws, "kc", &store, &|_| None, None, false, false, true).unwrap();
        assert!(asked.ask, "a terminal is asked");
        assert_eq!(asked.target, "postgres u@h:5432/d [tls verify]");
        assert!(
            !plan_pin(&ws, "kc", &store, &|_| None, None, false, true, false)
                .unwrap()
                .ask,
            "--yes answers"
        );
    }

    #[test]
    fn pin_moves_the_legacy_entry_to_the_current_target() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        assert_eq!(pin(&ws, "kc", &store, None).unwrap(), Adopted::Moved);
        assert_eq!(
            store.get(&pinned(&ws, "kc")).unwrap().unwrap().expose(),
            "x"
        );
        assert!(store.get(&legacy(&ws, "kc")).unwrap().is_none());
    }

    #[test]
    fn pin_without_a_legacy_entry_says_so() {
        let (_d, ws) = ws();
        let e = plan_pin(
            &ws,
            "kc",
            &MemoryStore::new(),
            &|_| None,
            None,
            false,
            true,
            true,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("nothing to pin"), "{e}");
    }

    #[test]
    fn pin_refuses_connections_without_a_keychain_password() {
        let (_d, ws) = ws();
        // `Locked` cannot set or delete, so each refusal provably wrote nothing.
        for name in ["none", "lite", "missing"] {
            assert!(
                plan_pin(&ws, name, &Locked, &|_| None, None, false, true, true).is_err(),
                "{name}"
            );
        }
    }

    #[test]
    fn the_pin_target_names_the_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let toml = "dbento = 1\n[connections.tun]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.tun.ssh]\nhost = \"bastion\"\nport = 2222\n";
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "tun"), &Secret::new("x")).unwrap();
        let plan = plan_pin(&ws, "tun", &store, &|_| None, None, false, true, false).unwrap();
        assert_eq!(
            plan.target,
            "postgres u@db:5432/d via bastion:2222 [tls verify]"
        );
    }

    #[test]
    fn pin_plans_the_variable_of_an_env_connection_and_records_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.e]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = { env = \"DBENTO_SECRET_E\" }\n",
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let set = |v: &str| (v == "DBENTO_SECRET_E").then(|| "x".to_owned());
        let plan = plan_pin(&ws, "e", &Locked, &set, None, false, true, false).unwrap();
        assert!(!plan.keychain);
        let names: Vec<_> = plan.env.iter().map(|u| u.variable.as_str()).collect();
        assert_eq!(names, ["DBENTO_SECRET_E"]);
        let targets = dbento_core::MemoryEnvTargets::new();
        assert_eq!(pin_env(&plan, &targets).unwrap(), ["DBENTO_SECRET_E"]);
        assert_eq!(
            dbento_core::EnvTargets::trusted(&targets, "DBENTO_SECRET_E").unwrap(),
            vec![plan.env[0].target.digest()]
        );
        let e = plan_pin(&ws, "e", &Locked, &|_| None, None, false, true, false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("nothing to pin"), "{e}");
    }

    #[test]
    fn a_locked_keychain_still_pins_the_fallback_variable() {
        let (_d, ws) = ws();
        let set = |v: &str| (v == "DBENTO_SECRET_KC").then(|| "x".to_owned());
        let plan = plan_pin(&ws, "kc", &Locked, &set, None, false, true, false).unwrap();
        assert!(
            !plan.keychain,
            "a locked keychain has no legacy entry to move"
        );
        assert_eq!(plan.env.len(), 1);
        assert_eq!(plan.env[0].variable, "DBENTO_SECRET_KC");
    }

    #[test]
    fn the_ssh_password_counts_only_with_a_home_and_the_order_is_db_ssh_proxy() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            "dbento = 1\n[connections.t]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.t.ssh]\nhost = \"bastion\"\nuser = \"ops\"\n[connections.t.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n",
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let home = tempfile::tempdir().unwrap();
        let home = dbento_core::SshHome::new(home.path(), "tester");
        let all = |v: &str| {
            [
                "DBENTO_SECRET_T",
                "DBENTO_SSH_PASSWORD_T",
                "DBENTO_PROXY_PASSWORD_T",
            ]
            .contains(&v)
            .then(|| "x".to_owned())
        };
        let names = |plan: &PinPlan| {
            plan.env
                .iter()
                .map(|u| u.variable.clone())
                .collect::<Vec<_>>()
        };
        let without = plan_pin(
            &ws,
            "t",
            &MemoryStore::new(),
            &all,
            None,
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(
            names(&without),
            ["DBENTO_SECRET_T", "DBENTO_PROXY_PASSWORD_T"]
        );
        let with = plan_pin(
            &ws,
            "t",
            &MemoryStore::new(),
            &all,
            Some(&home),
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(
            names(&with),
            [
                "DBENTO_SECRET_T",
                "DBENTO_SSH_PASSWORD_T",
                "DBENTO_PROXY_PASSWORD_T"
            ]
        );
        assert!(
            with.env[1].target.readable().contains("ops@bastion:22"),
            "{}",
            with.env[1].target.readable()
        );
    }

    #[test]
    fn nothing_to_pin_names_the_variables_it_checked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            format!(
                "{TOML}[connections.e]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = {{ env = \"DBENTO_SECRET_E\" }}\n[connections.t]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.t.ssh]\nhost = \"bastion\"\n[connections.t.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n"
            ),
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let refusal = |name: &str| {
            plan_pin(
                &ws,
                name,
                &MemoryStore::new(),
                &|_| None,
                None,
                false,
                true,
                true,
            )
            .unwrap_err()
            .to_string()
        };
        assert_eq!(
            refusal("kc"),
            "nothing to pin: 'kc' has no password saved before pinning and $DBENTO_SECRET_KC is not set"
        );
        assert_eq!(refusal("e"), "nothing to pin: $DBENTO_SECRET_E is not set");
        assert_eq!(
            refusal("t"),
            "nothing to pin: 't' has no password saved before pinning and $DBENTO_SECRET_T, $DBENTO_SSH_PASSWORD_T and $DBENTO_PROXY_PASSWORD_T are not set"
        );
        for name in ["none", "lite"] {
            assert_eq!(
                refusal(name),
                format!("nothing to pin: '{name}' sends no secret")
            );
        }
    }

    #[test]
    fn a_set_ssh_password_that_cannot_be_pinned_says_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{TUN}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let set = |v: &str| (v == "DBENTO_SSH_PASSWORD_TUN").then(|| "x".to_owned());
        let homeless = plan_pin(&ws, "tun", &Locked, &set, None, false, true, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            homeless,
            "nothing to pin: $DBENTO_SSH_PASSWORD_TUN is set but cannot be pinned: no home folder to read the SSH config from"
        );
        let home_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home_dir.path().join(".ssh")).unwrap();
        std::fs::write(
            home_dir.path().join(".ssh/config"),
            "Host bastion\n  ProxyCommand ssh -W %h:%p hop\n",
        )
        .unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        let unresolved = plan_pin(&ws, "tun", &Locked, &set, Some(&home), false, true, false)
            .unwrap_err()
            .to_string();
        assert!(
            unresolved.starts_with(
                "nothing to pin: $DBENTO_SSH_PASSWORD_TUN is set but cannot be pinned: "
            ) && unresolved.contains("ProxyCommand"),
            "{unresolved}"
        );
    }

    #[test]
    fn a_legacy_password_and_a_variable_are_confirmed_together() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        let set = |v: &str| (v == "DBENTO_SECRET_KC").then(|| "x".to_owned());
        let e = plan_pin(&ws, "kc", &store, &set, None, false, false, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "no terminal to confirm that the saved password of \"kc\" may be sent to postgres u@h:5432/d [tls verify] and DBENTO_SECRET_KC may be sent to postgres u@h:5432/d [tls verify]; check the target, then pass --yes"
        );
        assert!(
            store.get(&pinned(&ws, "kc")).unwrap().is_none(),
            "nothing was pinned"
        );
        let plan = plan_pin(&ws, "kc", &store, &set, None, false, false, true).unwrap();
        assert_eq!(
            plan.question("kc"),
            "send the saved password of 'kc' and DBENTO_SECRET_KC to this server?"
        );
    }

    const JUMPED: &str = "[connections.hops]\nengine = \"postgres\"\nhost = \"db\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.hops.ssh]\nhost = \"target\"\nuser = \"app\"\njump = [\"ops@bastion\", \"admin@inner:2222\", \"ops@bastion:2200\"]\n";

    fn jumped() -> (
        tempfile::TempDir,
        Workspace,
        tempfile::TempDir,
        dbento_core::SshHome,
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            format!("{TOML}{TUN}{JUMPED}"),
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let home_dir = tempfile::tempdir().unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        (dir, ws, home_dir, home)
    }

    fn picked(n: usize, login: &str) -> PickedHop {
        PickedHop {
            n,
            of: 3,
            login: login.to_owned(),
            shown: login.to_owned(),
        }
    }

    #[test]
    fn a_jump_selector_picks_by_number_alias_or_login() {
        let (_d, ws, _h, home) = jumped();
        assert_eq!(
            pick_hop(&ws, "hops", &home, "1").unwrap(),
            picked(1, "ops@bastion:22")
        );
        assert_eq!(
            pick_hop(&ws, "hops", &home, "3").unwrap(),
            picked(3, "ops@bastion:2200")
        );
        assert_eq!(
            pick_hop(&ws, "hops", &home, "inner").unwrap(),
            picked(2, "admin@inner:2222")
        );
        assert_eq!(
            pick_hop(&ws, "hops", &home, "admin@INNER:2222").unwrap(),
            picked(2, "admin@inner:2222"),
            "the host matches in any case and the stored form is kept"
        );
    }

    #[test]
    fn an_unmatched_or_ambiguous_selector_lists_the_hops_without_echoing_it() {
        let (_d, ws, _h, home) = jumped();
        for selector in [
            "hunter2",
            "bastion",
            "0",
            "4",
            "ops@bastion",
            "ops@bastion:9",
            "Admin@inner:2222",
        ] {
            let e = pick_hop(&ws, "hops", &home, selector)
                .unwrap_err()
                .to_string();
            for line in [
                "1 ops@bastion:22",
                "2 admin@inner:2222",
                "3 ops@bastion:2200",
            ] {
                assert!(e.contains(line), "{selector}: {e}");
            }
            assert!(!e.contains("hunter2"), "never echoed: {e}");
        }
        // Without a port, a login-shaped selector is an alias, so delete resolves and refuses it too.
        let e = delete_jump_secret(
            &ws,
            "hops",
            &home,
            &MemoryStore::new(),
            JumpSecret::Password,
            "ops@bastion",
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("1 ops@bastion:22") && e.contains("3 ops@bastion:2200"),
            "{e}"
        );
        let e = pick_hop(&ws, "tun", &home, "1").unwrap_err().to_string();
        assert!(e.contains("no jump host"), "{e}");
        assert!(
            pick_hop(&ws, "kc", &home, "1")
                .unwrap_err()
                .to_string()
                .contains("has no ssh table")
        );
    }

    #[test]
    fn a_jump_secret_is_stored_under_the_hops_login_only() {
        let (_d, ws, _h, home) = jumped();
        let store = MemoryStore::new();
        let conn = ws.declared("hops").unwrap();
        let hop = pick_hop(&ws, "hops", &home, "admin@INNER:2222").unwrap();
        let pw = read_secret(&mut "hop-pw\n".as_bytes()).unwrap();
        let pp = read_secret(&mut "hop-pp\n".as_bytes()).unwrap();
        set_jump_secret(&ws, "hops", &store, JumpSecret::Password, &hop, &pw).unwrap();
        set_jump_secret(&ws, "hops", &store, JumpSecret::KeyPassphrase, &hop, &pp).unwrap();
        let jp = SecretKey::ssh_jump_password_for(&ws, conn, "admin@inner:2222");
        let jk = SecretKey::ssh_jump_key_passphrase_for(&ws, conn, "admin@inner:2222");
        assert_eq!(store.get(&jp).unwrap().unwrap().expose(), "hop-pw");
        assert_eq!(store.get(&jk).unwrap().unwrap().expose(), "hop-pp");
        for untouched in [
            SecretKey::ssh_password_for(&ws, conn, "admin@inner:2222"),
            SecretKey::ssh_password_for(&ws, conn, "app@target:22"),
            SecretKey::ssh_key_passphrase_for(&ws, conn),
        ] {
            assert!(store.get(&untouched).unwrap().is_none(), "{untouched:?}");
        }
    }

    #[test]
    fn the_prompt_names_the_hop_by_place_and_login() {
        let hop = PickedHop {
            n: 1,
            of: 2,
            login: "ops@bastion:22".to_owned(),
            shown: "ops@bastion:22".to_owned(),
        };
        assert_eq!(
            jump_prompt(JumpSecret::Password, "db", &hop),
            "SSH password for jump host 1 of 2 of 'db' (ops@bastion:22): "
        );
        assert_eq!(
            jump_prompt(JumpSecret::KeyPassphrase, "db", &hop),
            "SSH key passphrase for jump host 1 of 2 of 'db' (ops@bastion:22): "
        );
    }

    #[test]
    fn a_flagged_jump_host_keeps_its_login_and_prints_none() {
        let text = "dbento = 1\n[connections.c]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nssh = { host = \"t\", jump = [\"ops:hunter2@bastion\"] }\n";
        let ws = Workspace::from_text("/w".into(), std::path::Path::new("/w/dbento.toml"), text);
        let (ws, home) = (ws.unwrap(), tempfile::tempdir().unwrap());
        let home = SshHome::new(home.path(), "tester");
        let hop = pick_hop(&ws, "c", &home, "1").unwrap();
        assert_eq!(hop.login, "ops:hunter2@bastion:22", "the key stays real");
        assert_eq!(
            jump_prompt(JumpSecret::Password, "c", &hop),
            "SSH password for jump host 1 of 1 of 'c' ((withheld)@bastion:22): "
        );
        for deleted in [
            JumpDeleted::Deleted(hop.login.clone()),
            JumpDeleted::Absent(hop.login.clone()),
            JumpDeleted::Absent("x@y:1".to_owned()),
        ] {
            let said = jump_deleted_report(&ws, "c", &home, JumpSecret::Password, &deleted);
            assert!(said.contains("(withheld)@bastion:22"), "{said}");
            assert!(!said.contains("hunter2"), "{said}");
        }
    }

    #[test]
    fn delete_by_login_uses_the_stored_form_and_says_when_nothing_was_there() {
        let (_d, ws, _h, home) = jumped();
        let store = MemoryStore::new();
        let conn = ws.declared("hops").unwrap();
        let key = SecretKey::ssh_jump_password_for(&ws, conn, "ops@bastion:22");
        store.set(&key, &Secret::new("pw")).unwrap();
        assert_eq!(
            delete_jump_secret(
                &ws,
                "hops",
                &home,
                &store,
                JumpSecret::Password,
                "ops@BASTION:22"
            )
            .unwrap(),
            JumpDeleted::Deleted("ops@bastion:22".to_owned())
        );
        assert!(store.get(&key).unwrap().is_none(), "the real entry is gone");
        assert_eq!(
            delete_jump_secret(
                &ws,
                "hops",
                &home,
                &store,
                JumpSecret::Password,
                "ops@bastion:22"
            )
            .unwrap(),
            JumpDeleted::Absent("ops@bastion:22".to_owned())
        );
        assert_eq!(
            delete_jump_secret(
                &ws,
                "hops",
                &home,
                &store,
                JumpSecret::Password,
                "Ops@bastion:22"
            )
            .unwrap(),
            JumpDeleted::Absent("Ops@bastion:22".to_owned()),
            "a user that matches no hop is taken as given and reported absent"
        );
        let pp = SecretKey::ssh_jump_key_passphrase_for(&ws, conn, "admin@inner:2222");
        store.set(&pp, &Secret::new("pp")).unwrap();
        assert_eq!(
            delete_jump_secret(&ws, "hops", &home, &store, JumpSecret::KeyPassphrase, "2").unwrap(),
            JumpDeleted::Deleted("admin@inner:2222".to_owned())
        );
        assert!(store.get(&pp).unwrap().is_none());
    }

    #[test]
    fn a_delete_report_echoes_only_a_login_that_names_a_current_hop() {
        let (_d, ws, _h, home) = jumped();
        let which = JumpSecret::Password;
        let absent = |login: &str| JumpDeleted::Absent(login.to_owned());
        assert_eq!(
            jump_deleted_report(&ws, "hops", &home, which, &absent("ops@bastion:22")),
            "no SSH password stored for jump host ops@bastion:22 of 'hops'; nothing deleted"
        );
        assert_eq!(
            jump_deleted_report(
                &ws,
                "hops",
                &home,
                JumpSecret::KeyPassphrase,
                &JumpDeleted::Deleted("admin@inner:2222".to_owned())
            ),
            "deleted the SSH key passphrase for jump host admin@inner:2222 of 'hops'"
        );
        // A pasted secret shaped like a login matches no hop, so it is never printed.
        let report = jump_deleted_report(&ws, "hops", &home, which, &absent("x@hunter2:123"));
        assert!(!report.contains("hunter2"), "{report}");
        assert!(report.contains("nothing deleted"), "{report}");
        for line in [
            "1 ops@bastion:22",
            "2 admin@inner:2222",
            "3 ops@bastion:2200",
        ] {
            assert!(report.contains(line), "{report}");
        }
        // Without a resolvable route nothing is listed, and still nothing is echoed.
        let (_d, ws, _h, home) =
            unresolvable("host = \"bastion\"\nuser = \"app\"\njump = [\"ops@hop1\"]\n");
        let report = jump_deleted_report(&ws, "tun", &home, which, &absent("x@hunter2:123"));
        assert!(!report.contains("hunter2"), "{report}");
        assert!(report.contains("nothing deleted"), "{report}");
    }

    const PROXIED: &str = "[connections.px]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.px.proxy]\ntype = \"http\"\nhost = \"proxy.corp\"\nport = 3128\nuser = \"alice\"\n[connections.anon]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\n[connections.anon.proxy]\ntype = \"socks5\"\nhost = \"p\"\nport = 1080\n";

    fn proxied_ws() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{PROXIED}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn the_proxy_password_has_its_own_pinned_slot() {
        let (_d, ws) = proxied_ws();
        let store = MemoryStore::new();
        set_proxy_password(&ws, "px", &store, &Secret::new("pp")).unwrap();
        let key = ws.proxy_password_target("px").unwrap();
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "pp");
        assert!(
            store
                .get(&SecretKey::for_connection(&ws, ws.declared("px").unwrap()))
                .unwrap()
                .is_none()
        );
        delete_proxy_password(&ws, "px", &store).unwrap();
        assert!(store.get(&key).unwrap().is_none());
    }

    #[test]
    fn the_ai_password_has_its_own_slot_and_needs_an_ai_user() {
        let dir = tempfile::tempdir().unwrap();
        let toml = format!(
            "{TOML}[connections.kc.ai]\nuser = \"dbento_ai\"\n[connections.trust]\nengine = \"postgres\"\nhost = \"h\"\ndatabase = \"d\"\nuser = \"u\"\nsecret = \"none\"\n[connections.trust.ai]\nuser = \"dbento_ai\"\n"
        );
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        let secret = read_secret(&mut "ai-pw\n".as_bytes()).unwrap();
        set_ai_password(&ws, "kc", &store, &secret).unwrap();
        let key = ws.ai_password_target("kc").unwrap();
        assert_eq!(store.get(&key).unwrap().unwrap().expose(), "ai-pw");
        let main = SecretKey::for_connection(&ws, ws.declared("kc").unwrap());
        assert!(store.get(&main).unwrap().is_none());
        delete_ai_password(&ws, "kc", &store).unwrap();
        assert!(store.get(&key).unwrap().is_none());
        for (name, why) in [
            ("lite", "no ai.user"),
            ("none", "no ai.user"),
            ("missing", "no such connection"),
        ] {
            let err = ai_connection(&ws, name).unwrap_err().to_string();
            assert!(err.contains(why), "{name}: {err}");
        }
        // secret = "none": storing is refused, but a stale AI password can still be deleted.
        let err = set_ai_password(&ws, "trust", &store, &secret)
            .unwrap_err()
            .to_string();
        assert!(err.contains("secret = \"none\""), "trust: {err}");
        let stale = ws.ai_password_target("trust").unwrap();
        store.set(&stale, &secret).unwrap();
        delete_ai_password(&ws, "trust", &store).unwrap();
        assert!(store.get(&stale).unwrap().is_none());
    }

    #[test]
    fn a_proxy_password_needs_a_proxy_table_and_a_user() {
        let (_d, ws) = proxied_ws();
        let store = MemoryStore::new();
        let e = set_proxy_password(&ws, "kc", &store, &Secret::new("pp"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "connection \"kc\" has no proxy table, so there is no proxy password"
        );
        let e = set_proxy_password(&ws, "anon", &store, &Secret::new("pp"))
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "connection \"anon\" has no proxy.user, so its proxy takes no password"
        );
        assert!(delete_proxy_password(&ws, "anon", &store).is_err());
    }

    #[test]
    fn delete_by_login_needs_no_route_and_by_number_does() {
        let (_d, ws, _h, home) =
            unresolvable("host = \"bastion\"\nuser = \"app\"\njump = [\"ops@hop1\"]\n");
        let store = MemoryStore::new();
        let conn = ws.declared("tun").unwrap();
        let gone = SecretKey::ssh_jump_password_for(&ws, conn, "ops@gone:22");
        store.set(&gone, &Secret::new("pw")).unwrap();
        assert_eq!(
            delete_jump_secret(
                &ws,
                "tun",
                &home,
                &store,
                JumpSecret::Password,
                "ops@gone:22"
            )
            .unwrap(),
            JumpDeleted::Deleted("ops@gone:22".to_owned())
        );
        assert!(store.get(&gone).unwrap().is_none());
        for selector in ["1", "hop1"] {
            let e = delete_jump_secret(&ws, "tun", &home, &store, JumpSecret::Password, selector)
                .unwrap_err()
                .to_string();
            assert!(e.contains("ProxyCommand"), "{selector}: {e}");
        }
        assert!(
            pick_hop(&ws, "tun", &home, "1")
                .unwrap_err()
                .to_string()
                .contains("ProxyCommand")
        );
    }

    #[test]
    fn the_jump_flag_matches_the_prefix_in_any_case_by_name_only() {
        let set =
            |names: &[&str]| jump_password_var_set(names.iter().map(std::ffi::OsString::from));
        assert!(set(&["PATH", "DBENTO_SSH_JUMP_PASSWORD_BASTION"]));
        assert!(set(&["dbento_ssh_jump_password_x"]));
        assert!(!set(&[
            "DBENTO_SSH_PASSWORD_HOPS",
            "DBENTO_SSH_JUMP_PASSWORD",
            "X_DBENTO_SSH_JUMP_PASSWORD_A",
        ]));
        assert!(!set(&[]));
    }

    #[test]
    fn a_set_hop_variable_alone_resolves_the_route_and_plans_that_hop() {
        let (_d, ws, _h, home) = jumped();
        let set = |v: &str| (v == "DBENTO_SSH_JUMP_PASSWORD_INNER").then(|| "x".to_owned());
        let plan = plan_pin(&ws, "hops", &Locked, &set, Some(&home), true, true, false).unwrap();
        assert!(!plan.keychain);
        let planned: Vec<_> = plan
            .env
            .iter()
            .map(|u| (u.variable.as_str(), u.target.readable()))
            .collect();
        assert_eq!(
            planned,
            [(
                "DBENTO_SSH_JUMP_PASSWORD_INNER",
                "ssh jump admin@inner:2222"
            )]
        );
        let targets = dbento_core::MemoryEnvTargets::new();
        assert_eq!(
            pin_env(&plan, &targets).unwrap(),
            ["DBENTO_SSH_JUMP_PASSWORD_INNER"]
        );
    }

    #[test]
    fn without_the_flag_or_the_ssh_variable_the_route_is_never_resolved() {
        let (_d, ws, _h, home) = jumped();
        let set = |v: &str| (v == "DBENTO_SSH_JUMP_PASSWORD_INNER").then(|| "x".to_owned());
        let e = plan_pin(&ws, "hops", &Locked, &set, Some(&home), false, true, false)
            .unwrap_err()
            .to_string();
        assert_eq!(e, "nothing to pin: $DBENTO_SSH_PASSWORD_HOPS is not set");
    }

    #[test]
    fn nothing_to_pin_lists_each_hop_variable_once_only_from_a_resolved_route() {
        let (_d, ws, _h, home) = jumped();
        let e = plan_pin(
            &ws,
            "hops",
            &Locked,
            &|_| None,
            Some(&home),
            true,
            true,
            false,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            e,
            "nothing to pin: $DBENTO_SSH_PASSWORD_HOPS, $DBENTO_SSH_JUMP_PASSWORD_BASTION and $DBENTO_SSH_JUMP_PASSWORD_INNER are not set"
        );
        let kc = plan_pin(
            &ws,
            "kc",
            &MemoryStore::new(),
            &|_| None,
            Some(&home),
            true,
            true,
            true,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            kc,
            "nothing to pin: 'kc' has no password saved before pinning and $DBENTO_SECRET_KC is not set",
            "a connection without ssh never resolves, whatever the flag"
        );
    }

    #[test]
    fn a_flag_whose_route_cannot_be_resolved_says_why_without_claiming_the_ssh_variable() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("dbento.toml"), format!("{TOML}{TUN}")).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let flag_cause = "a $DBENTO_SSH_JUMP_PASSWORD_* variable is set but the jump hosts of 'tun' cannot be resolved to pin it: ";
        let no_home = "no home folder to read the SSH config from";
        let homeless = plan_pin(&ws, "tun", &Locked, &|_| None, None, true, true, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            homeless,
            format!(
                "nothing to pin: $DBENTO_SSH_PASSWORD_TUN is not set and {flag_cause}{no_home}"
            )
        );
        let ssh_set = |v: &str| (v == "DBENTO_SSH_PASSWORD_TUN").then(|| "x".to_owned());
        let both = plan_pin(&ws, "tun", &Locked, &ssh_set, None, true, true, false)
            .unwrap_err()
            .to_string();
        assert_eq!(
            both,
            format!(
                "nothing to pin: $DBENTO_SSH_PASSWORD_TUN is set but cannot be pinned: {no_home} and {flag_cause}{no_home}"
            )
        );
        let home_dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home_dir.path().join(".ssh")).unwrap();
        std::fs::write(
            home_dir.path().join(".ssh/config"),
            "Host bastion\n  ProxyCommand ssh -W %h:%p hop\n",
        )
        .unwrap();
        let home = dbento_core::SshHome::new(home_dir.path(), "tester");
        let unresolved = plan_pin(
            &ws,
            "tun",
            &Locked,
            &|_| None,
            Some(&home),
            true,
            true,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            unresolved.starts_with(&format!(
                "nothing to pin: $DBENTO_SSH_PASSWORD_TUN is not set and {flag_cause}"
            )) && unresolved.contains("ProxyCommand"),
            "{unresolved}"
        );
        assert!(
            !unresolved.contains("DBENTO_SSH_PASSWORD_TUN is set"),
            "{unresolved}"
        );
    }

    #[test]
    fn sql_server_has_no_ai_password_to_set_or_delete() {
        let dir = tempfile::tempdir().unwrap();
        let toml = "dbento = 1\n[connections.ms]\nengine = \"mssql\"\nhost = \"h\"\nuser = \"u\"\n[connections.ms.ai]\nuser = \"dbento_ai\"\n";
        std::fs::write(dir.path().join("dbento.toml"), toml).unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        let secret = read_secret(&mut "ai-pw\n".as_bytes()).unwrap();
        let err = set_ai_password(&ws, "ms", &store, &secret)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SQL Server") && err.contains("main password"),
            "{err}"
        );
        let err = delete_ai_password(&ws, "ms", &store)
            .unwrap_err()
            .to_string();
        assert!(err.contains("SQL Server"), "{err}");
    }

    #[test]
    fn set_with_tls_ca_writes_the_entry_release_finds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            TOML.replace(
                "user = \"u\"\n[connections.none]",
                "user = \"u\"\ntls_ca = \"ca.pem\"\n[connections.none]",
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        set(&ws, "kc", &store, &Secret::new("x")).unwrap();
        let got = dbento_core::release_secret(
            &ws,
            ws.declared("kc").unwrap(),
            &store,
            &|_| None,
            &dbento_core::MemoryEnvTargets::new(),
        )
        .unwrap();
        assert_eq!(got.secret.unwrap().expose(), "x");
        delete(&ws, "kc", &store).unwrap();
    }

    #[test]
    fn pin_plans_and_moves_a_v1_entry() {
        let (_d, ws) = ws();
        let store = MemoryStore::new();
        let v1 = SecretKey::password_v1_for(&ws, ws.declared("kc").unwrap()).unwrap();
        store.set(&v1, &Secret::new("x")).unwrap();
        assert!(
            plan_pin(&ws, "kc", &store, &|_| None, None, false, true, false)
                .unwrap()
                .keychain,
            "a v1 entry is keychain work"
        );
        assert_eq!(pin(&ws, "kc", &store, None).unwrap(), Adopted::Moved);
        assert!(store.get(&v1).unwrap().is_none(), "the v1 entry moved");
    }

    #[test]
    fn pin_binds_an_other_mode_entry_to_the_ca() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            TOML.replace(
                "user = \"u\"\n[connections.none]",
                "user = \"u\"\ntls = \"off\"\ntls_ca = \"ca.pem\"\n[connections.none]",
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let conn = ws.declared("kc").unwrap();
        let ca = dbento_core::read_ca(conn).unwrap();
        let verify =
            SecretKey::password_with_tls_for(&ws, conn, dbento_core::TlsMode::Verify).unwrap();
        let verify = dbento_core::bind_ca(&verify, ca.as_ref()).unwrap();
        let store = MemoryStore::new();
        store.set(&verify, &Secret::new("x")).unwrap();
        assert!(
            plan_pin(&ws, "kc", &store, &|_| None, None, false, true, false)
                .unwrap()
                .keychain,
            "an other-mode entry is keychain work"
        );
        assert_eq!(pin(&ws, "kc", &store, ca.as_ref()).unwrap(), Adopted::Moved);
        let now = dbento_core::bound_secret_target(&ws, "kc")
            .unwrap()
            .unwrap();
        assert_eq!(store.get(&now).unwrap().unwrap().expose(), "x");
    }

    #[test]
    fn pin_says_when_the_tls_ca_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            TOML.replace(
                "user = \"u\"\n[connections.none]",
                "user = \"u\"\ntls_ca = \"ca.pem\"\n[connections.none]",
            ),
        )
        .unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let set = |v: &str| (v == "DBENTO_SECRET_KC").then(|| "x".to_owned());
        let e = plan_pin(
            &ws,
            "kc",
            &MemoryStore::new(),
            &set,
            None,
            false,
            true,
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("tls_ca"), "{e}");
        assert!(e.contains("ca.pem"), "the CLI names the file: {e}");
    }

    #[test]
    fn the_pin_target_shows_the_tls_mode_and_the_ca_it_binds() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("dbento.toml"),
            TOML.replace(
                "user = \"u\"\n[connections.none]",
                "user = \"u\"\ntls = \"off\"\ntls_ca = \"ca.pem\"\n[connections.none]",
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("ca.pem"), "A").unwrap();
        let ws = Workspace::open(dir.path()).unwrap();
        let store = MemoryStore::new();
        store.set(&legacy(&ws, "kc"), &Secret::new("x")).unwrap();
        let plan = plan_pin(&ws, "kc", &store, &|_| None, None, false, true, false).unwrap();
        let ca = plan.ca.clone().unwrap();
        assert_eq!(
            plan.target,
            format!("postgres u@h:5432/d [tls off, ca {}]", ca.fingerprint())
        );
        // The bytes shown are the bytes bound, even if the file changes after the prompt.
        std::fs::write(dir.path().join("ca.pem"), "B").unwrap();
        assert_eq!(
            pin(&ws, "kc", &store, plan.ca.as_ref()).unwrap(),
            Adopted::Moved
        );
        let shown = dbento_core::bind_ca(&ws.secret_target("kc").unwrap(), Some(&ca)).unwrap();
        assert_eq!(store.get(&shown).unwrap().unwrap().expose(), "x");
    }
}
