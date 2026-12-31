//! Secret values that refuse to print themselves.

use crate::ca::{CaPem, bind_ca, bind_key_from_disk, read_ca};
use crate::env_targets::{EnvTarget, EnvTargets, admit_env_value};
use crate::session::AiLogin;
use crate::ssh::ResolvedSsh;
use crate::workspace::{
    ConnectionConfig, Engine, SecretSource, TlsMode, Workspace, is_env_secret_name,
};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use zeroize::Zeroizing;

/// A secret such as a database password. `Debug` and `Display` print `<redacted>`, and its
/// memory is wiped when it drops. A password released for a `tls_ca` remembers that CA's digest.
#[derive(Clone)]
pub struct Secret {
    value: Zeroizing<String>,
    ca: Option<[u8; 32]>,
}

impl Secret {
    /// Wraps a secret value.
    pub fn new(value: impl Into<String>) -> Self {
        Secret {
            value: Zeroizing::new(value.into()),
            ca: None,
        }
    }

    /// The secret itself; the only way to read it.
    pub fn expose(&self) -> &str {
        &self.value
    }

    /// The SHA-256 of the `tls_ca` bytes this secret was released under; `None` for a secret
    /// that was not released for a CA, such as a typed one.
    #[doc(hidden)]
    pub fn ca_digest(&self) -> Option<[u8; 32]> {
        self.ca
    }

    // Marks a released secret with the CA it was released under, so connect can refuse others.
    fn released_for(mut self, ca: Option<&CaPem>) -> Self {
        self.ca = ca.map(CaPem::digest);
        self
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

pub use dbento_workspace::SecretKey;
use dbento_workspace::{BoundId, CaUnbound};

/// Why a secret could not be read or stored.
#[non_exhaustive]
#[derive(Debug, Clone, thiserror::Error)]
pub enum SecretError {
    /// The named environment variable is not set.
    #[error("the environment variable {variable} is not set")]
    Missing {
        /// The variable name.
        variable: String,
    },
    /// The keychain cannot be reached (absent, locked or not answering).
    #[error("the keychain is unavailable: {message}")]
    Unavailable {
        /// What went wrong.
        message: String,
    },
    /// The keychain answered with a failure.
    #[error("the keychain failed: {message}")]
    Failed {
        /// What went wrong.
        message: String,
    },
    /// `secret = { env }` names a variable outside `DBENTO_SECRET_*`; the name is not kept.
    #[error(
        "connection {connection:?}: secret = {{ env }} only reads variables named DBENTO_SECRET_*; export the password as {suggested} and write secret = {{ env = \"{suggested}\" }}"
    )]
    EnvNameRefused {
        /// The connection whose secret was refused.
        connection: String,
        /// The variable to use instead, named after the secret's owner.
        suggested: String,
    },
    /// An environment secret would go to a target it was never sent to on this machine.
    #[error(
        "refusing to send {variable} to the connection '{connection}' now points at ({target}): on this machine it was only sent to other servers"
    )]
    EnvTargetChanged {
        /// The environment variable holding the secret.
        variable: String,
        /// The connection that would send it.
        connection: String,
        /// The connection the secret belongs to, which `dbento secret pin` names.
        owner: String,
        /// The new target, readable.
        target: String,
    },
    /// The record of where environment secrets were sent cannot be read.
    #[error("cannot read {}: {message}", path.display())]
    EnvTargetsUnreadable {
        /// The record file.
        path: PathBuf,
        /// What went wrong.
        message: String,
    },
    /// The record of where environment secrets were sent cannot be written.
    #[error(
        "cannot record which server {variable} is sent to: {message}; set DBENTO_STATE_DIR to a writable folder"
    )]
    EnvTargetsUnwritable {
        /// The environment variable whose target was being recorded.
        variable: String,
        /// What went wrong.
        message: String,
    },
    /// A key tied to a `tls_ca` file reached a store before the file was read and bound.
    #[error(
        "connection '{connection}': its tls_ca file was not read before its password was looked up"
    )]
    CaUnbound {
        /// The connection the key belongs to.
        connection: String,
    },
    /// A connection's `tls_ca` file could not be read.
    #[error("connection '{connection}': cannot read its tls_ca file {}: {reason}", path.display())]
    TlsCaUnreadable {
        /// The connection naming the file.
        connection: String,
        /// The resolved `tls_ca` path.
        path: PathBuf,
        /// What went wrong.
        reason: String,
    },
}

impl From<CaUnbound> for SecretError {
    fn from(e: CaUnbound) -> Self {
        SecretError::CaUnbound {
            connection: e.connection,
        }
    }
}

/// Somewhere secrets are kept, keyed by [`SecretKey`]. Deleting an absent entry succeeds.
pub trait SecretStore: Send + Sync {
    /// The stored secret, or `None` when there is no entry.
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError>;
    /// Stores or replaces the secret.
    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError>;
    /// Removes the entry, if any.
    fn delete(&self, key: &SecretKey) -> Result<(), SecretError>;
}

/// A [`SecretStore`] in process memory, for tests and callers without a keychain. Like every
/// store it reaches an entry only through a key's bound identity.
#[derive(Debug, Default)]
pub struct MemoryStore {
    entries: Mutex<HashMap<BoundId, String>>,
}

impl MemoryStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<BoundId, String>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SecretStore for MemoryStore {
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        let id = key.bound_id()?;
        Ok(self.entries().get(&id).map(|v| Secret::new(v.clone())))
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        let id = key.bound_id()?;
        self.entries().insert(id, secret.expose().to_owned());
        Ok(())
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        let id = key.bound_id()?;
        self.entries().remove(&id);
        Ok(())
    }
}

/// Wraps a store so a call that never returns becomes `Unavailable` instead of a hang.
///
/// While a call that timed out is still running, later ones fail at once without spawning a
/// thread, so what it writes when it answers after all never replaces anything newer.
pub struct TimedStore<S> {
    inner: Arc<S>,
    timeout: Duration,
    hung: Hung,
}

impl<S: SecretStore + 'static> TimedStore<S> {
    /// Wraps `inner` with a 10 second timeout.
    pub fn new(inner: S) -> Self {
        Self::with_timeout(inner, Duration::from_secs(10))
    }

    /// Wraps `inner` with the given timeout.
    pub fn with_timeout(inner: S, timeout: Duration) -> Self {
        TimedStore {
            inner: Arc::new(inner),
            timeout,
            hung: Hung::default(),
        }
    }

    fn timed<T: Send + 'static>(
        &self,
        call: impl FnOnce(&S) -> Result<T, SecretError> + Send + 'static,
    ) -> Result<T, SecretError> {
        timed_call(&self.inner, self.timeout, &self.hung, call)
    }
}

/// How many calls of one store timed out and are still running.
#[derive(Debug, Clone, Default)]
pub(crate) struct Hung(Arc<AtomicUsize>);

/// One call's side of [`Hung`], shared by the caller and its worker. Whichever comes second
/// knows about the other: the caller giving up, or the worker being done.
struct Running {
    hung: Hung,
    settled: Arc<AtomicBool>,
}

impl Running {
    /// Marks the caller as gone; false when the worker was done already.
    fn give_up(&self) -> bool {
        // Counted before the mark, so the worker never takes off a call not yet counted.
        self.hung.0.fetch_add(1, Ordering::SeqCst);
        let first = !self.settled.swap(true, Ordering::SeqCst);
        if !first {
            self.hung.0.fetch_sub(1, Ordering::SeqCst);
        }
        first
    }
}

/// The worker's end of [`Running`]: dropped once the call returned, or panicked.
struct Done(Running);

impl Drop for Done {
    fn drop(&mut self) {
        if self.0.settled.swap(true, Ordering::SeqCst) {
            self.0.hung.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Runs `call` on its own thread so a blocked keychain cannot block the caller. A call that times
/// out counts as `hung` until it returns, and while any does, calls fail at once without a thread.
pub(crate) fn timed_call<S: ?Sized + Send + Sync + 'static, T: Send + 'static>(
    inner: &Arc<S>,
    timeout: Duration,
    hung: &Hung,
    call: impl FnOnce(&S) -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    let timed_out = || SecretError::Unavailable {
        message: format!(
            "the keychain did not answer within {}",
            crate::workspace::format_duration(timeout)
        ),
    };
    let stopped = |_| SecretError::Failed {
        message: "the keychain worker stopped".to_owned(),
    };
    if hung.0.load(Ordering::SeqCst) > 0 {
        return Err(timed_out());
    }
    let (tx, rx) = mpsc::channel();
    let inner = Arc::clone(inner);
    let settled = Arc::new(AtomicBool::new(false));
    let running = || Running {
        hung: hung.clone(),
        settled: Arc::clone(&settled),
    };
    let done = Done(running());
    std::thread::spawn(move || {
        let _done = done;
        let _ = tx.send(call(&inner));
    });
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) if running().give_up() => Err(timed_out()),
        // It was done just as the time ran out, so its answer is here or it panicked.
        Err(mpsc::RecvTimeoutError::Timeout) => rx.recv().map_err(stopped)?,
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(stopped(mpsc::RecvError)),
    }
}

impl<S: SecretStore + 'static> SecretStore for TimedStore<S> {
    // An unbound key is refused here, before a worker thread is spawned for it.
    fn get(&self, key: &SecretKey) -> Result<Option<Secret>, SecretError> {
        key.bound_id()?;
        let key = key.clone();
        self.timed(move |s| s.get(&key))
    }

    fn set(&self, key: &SecretKey, secret: &Secret) -> Result<(), SecretError> {
        key.bound_id()?;
        let (key, secret) = (key.clone(), secret.clone());
        self.timed(move |s| s.set(&key, &secret))
    }

    fn delete(&self, key: &SecretKey) -> Result<(), SecretError> {
        key.bound_id()?;
        let key = key.clone();
        self.timed(move |s| s.delete(&key))
    }
}

/// The environment fallback for a keychain connection: `DBENTO_SECRET_<NAME>`, uppercased,
/// `-` as `_`.
pub fn secret_env_var(connection: &str) -> String {
    format!(
        "DBENTO_SECRET_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The environment fallback for a `tls_key` passphrase: `DBENTO_KEY_PASSPHRASE_<NAME>`,
/// uppercased, `-` as `_`.
pub fn key_passphrase_env_var(connection: &str) -> String {
    format!(
        "DBENTO_KEY_PASSPHRASE_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The environment fallback for an SSH password: `DBENTO_SSH_PASSWORD_<NAME>`, uppercased, `-`
/// as `_`.
pub fn ssh_password_env_var(connection: &str) -> String {
    format!(
        "DBENTO_SSH_PASSWORD_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The environment fallback for a jump host's password: `DBENTO_SSH_JUMP_PASSWORD_<HOP>`,
/// `<HOP>` being the hop alias upper-cased, every character outside `[A-Z0-9]` written `_`.
pub fn jump_password_env_var(alias: &str) -> String {
    format!("DBENTO_SSH_JUMP_PASSWORD_{}", hop_suffix(alias))
}

/// The environment fallback for a jump host's key passphrase:
/// `DBENTO_SSH_JUMP_KEY_PASSPHRASE_<HOP>`, `<HOP>` mapped as for [`jump_password_env_var`].
pub fn jump_key_passphrase_env_var(alias: &str) -> String {
    format!("DBENTO_SSH_JUMP_KEY_PASSPHRASE_{}", hop_suffix(alias))
}

/// A hop alias as a variable suffix: upper-cased, every character outside `[A-Z0-9]` as `_`.
fn hop_suffix(alias: &str) -> String {
    // An alias may be a hostname or an IPv6 literal, so every punctuation mark is mapped, not
    // only `-`; the `JUMP_` infix keeps these apart from any connection's SSH variables.
    alias
        .to_ascii_uppercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// The environment fallback for an SSH `identity_file` passphrase:
/// `DBENTO_SSH_KEY_PASSPHRASE_<NAME>`, uppercased, `-` as `_`.
pub fn ssh_key_passphrase_env_var(connection: &str) -> String {
    format!(
        "DBENTO_SSH_KEY_PASSPHRASE_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The environment fallback for a proxy password: `DBENTO_PROXY_PASSWORD_<NAME>`, uppercased,
/// `-` as `_`.
pub fn proxy_password_env_var(connection: &str) -> String {
    format!(
        "DBENTO_PROXY_PASSWORD_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The proxy password for `conn`: its owner's keychain entry pinned to the proxy login, then
/// the owner's env variable, refused (`EnvTargetChanged`) for a proxy `targets` has not seen it
/// sent to. `Ok(None)` without a proxy or `proxy.user`, the store untouched.
/// A keychain that is unavailable falls through to the env; any other store error is returned.
pub fn proxy_secret_for(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<Option<Secret>, SecretError> {
    // A child database names no proxy entry of its own, so the key is built from the owner.
    let (Some(login), Some(target)) =
        (conn.proxy().and_then(|p| p.login()), EnvTarget::proxy(conn))
    else {
        return Ok(None);
    };
    let key = SecretKey::proxy_password(ws.dir(), conn.secret_owner(), login);
    match store.get(&key) {
        Ok(Some(secret)) => return Ok(Some(secret)),
        Ok(None) | Err(SecretError::Unavailable { .. }) => {}
        Err(e) => return Err(e),
    }
    let variable = proxy_password_env_var(conn.secret_owner());
    admit_env_value(targets, &variable, conn, &target, None, lookup(&variable))
}

/// The environment fallback for the AI login's password: `DBENTO_AI_PASSWORD_<NAME>`,
/// uppercased, `-` as `_`.
pub fn ai_password_env_var(connection: &str) -> String {
    format!(
        "DBENTO_AI_PASSWORD_{}",
        connection.to_ascii_uppercase().replace('-', "_")
    )
}

/// The AI login's password for `conn`: its owner's keychain entry pinned to the AI login, then
/// the owner's env variable, refused (`EnvTargetChanged`) for a login `targets` has not seen it
/// sent to. `Ok(None)` without `ai.user` or with `secret = "none"`, the store untouched.
/// Neither source holding it is `Missing`, so an AI session never falls back to another login.
/// A keychain that is unavailable falls through to the env; any other store error is returned.
/// With a `tls_ca`, both sources are keyed by `ca` (read from it, else `CaUnbound`), and the
/// secret released carries its digest.
pub fn ai_secret_for(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<Option<Secret>, SecretError> {
    if matches!(conn.secret_source(), SecretSource::None) {
        return Ok(None);
    }
    let (Some(key), Some(target)) = (
        SecretKey::ai_password_for(ws, conn),
        EnvTarget::ai(conn, ca)?,
    ) else {
        return Ok(None);
    };
    let key = bind_ca(&key, ca)?;
    let v1 = SecretKey::ai_password_v1_for(ws, conn);
    if let Some(secret) = stored_or_carried(store, conn, &key, v1)? {
        return Ok(Some(secret.released_for(ca)));
    }
    let variable = ai_password_env_var(conn.secret_owner());
    let earlier = EnvTarget::ai_carried(conn);
    admit_env_value(
        targets,
        &variable,
        conn,
        &target,
        earlier.as_ref(),
        lookup(&variable),
    )?
    .map(|s| Some(s.released_for(ca)))
    .ok_or(SecretError::Missing { variable })
}

/// What an AI session on a connection logs in with.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct AiSecrets {
    /// The main secret; `None` with an `ai.user` outside SQL Server, whose session never reads it.
    pub main: Option<Secret>,
    /// The AI identity, carrying the AI login's password when `ai.user` needs one.
    pub login: AiLogin,
    /// The `tls_ca` bytes both secrets were released under, for the connect that sends them.
    pub ca: Option<CaPem>,
}

/// With `ai.user` outside SQL Server: that login's password ([`ai_secret_for`], failing closed)
/// and `main: None`, the main secret never read. Without, and on SQL Server, whose main login
/// impersonates `ai.user`: [`resolve_secret`]'s main secret and a login with no secret. The
/// `tls_ca` file is read first, once, so an unreadable one fails before any store or env access.
pub fn ai_session_secrets(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    lookup: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<AiSecrets, SecretError> {
    let ca = read_ca(conn)?;
    // SQL Server's AI session logs in as the main login and then impersonates `ai.user`.
    if conn.ai().and_then(|ai| ai.user()).is_some() && conn.engine() != Engine::Mssql {
        let ai = ai_secret_for(ws, conn, ca.as_ref(), store, lookup, targets)?;
        return Ok(AiSecrets {
            main: None,
            login: AiLogin::new(ai),
            ca,
        });
    }
    Ok(AiSecrets {
        main: resolve_secret(ws, conn, ca.as_ref(), store, lookup, targets)?,
        login: AiLogin::new(None),
        ca,
    })
}

/// A connection's password and the `tls_ca` bytes it was released under, read once.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct Released {
    /// The password, as [`resolve_secret`] finds it.
    pub secret: Option<Secret>,
    /// The CA bytes the password is bound to; the connect that sends it must carry these.
    pub ca: Option<CaPem>,
}

/// Reads `conn`'s `tls_ca` once, then [`resolve_secret`] with those bytes, so a shell takes
/// the password and the CA it is bound to from one call. An unreadable CA fails first.
pub fn release_secret(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<Released, SecretError> {
    let ca = read_ca(conn)?;
    let secret = resolve_secret(ws, conn, ca.as_ref(), store, env, targets)?;
    Ok(Released { secret, ca })
}

/// [`Workspace::secret_target`] bound to the CA its `tls_ca` path holds now; `Ok(None)` exactly
/// where that is `None`. For store sites that do not connect (set, delete, rename, import).
pub fn bound_secret_target(ws: &Workspace, name: &str) -> Result<Option<SecretKey>, SecretError> {
    ws.secret_target(name)
        .map(|key| bind_key_from_disk(&key))
        .transpose()
}

/// As [`bound_secret_target`], for the AI login's password.
pub fn bound_ai_password_target(
    ws: &Workspace,
    name: &str,
) -> Result<Option<SecretKey>, SecretError> {
    ws.ai_password_target(name)
        .map(|key| bind_key_from_disk(&key))
        .transpose()
}

/// Moves the stored secret; `Ok(false)` when `from` holds none. Deletes `from` only after
/// `to` is set, so a failure never loses the secret.
pub fn move_secret(
    store: &dyn SecretStore,
    from: &SecretKey,
    to: &SecretKey,
) -> Result<bool, SecretError> {
    // Deleting `from` after setting it to itself would lose the secret.
    if from == to {
        return Ok(store.get(from)?.is_some());
    }
    let Some(secret) = store.get(from)? else {
        return Ok(false);
    };
    store.set(to, &secret)?;
    store.delete(from)?;
    Ok(true)
}

/// The secret for a connection, keyed by its `secret_owner`: keychain first, then
/// `DBENTO_SECRET_<OWNER>`, or only the variable a connection names with `secret = { env = ... }`.
///
/// SQLite and `secret = "none"` connections resolve to `None` without touching the store. Only
/// an absent or `Unavailable` keychain falls through to the environment; a failing one is an error.
/// A value from the environment goes only to a target `targets` has seen it sent to, or is
/// recorded there on its first use. With a `tls_ca`, both sources are keyed by `ca` (read from
/// it, else `CaUnbound`), and the secret released carries its digest.
pub fn resolve_secret(
    ws: &Workspace,
    conn: &ConnectionConfig,
    ca: Option<&CaPem>,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<Option<Secret>, SecretError> {
    if conn.engine() == Engine::Sqlite {
        return Ok(None);
    }
    match conn.secret_source() {
        SecretSource::None => Ok(None),
        // A synced file must not choose an arbitrary variable to send as a password, so a name
        // outside the reserved prefix fails before the environment is read.
        SecretSource::Env(variable) if !is_env_secret_name(variable) => {
            Err(SecretError::EnvNameRefused {
                connection: conn.name().to_owned(),
                suggested: secret_env_var(conn.secret_owner()),
            })
        }
        SecretSource::Env(variable) => {
            let target = EnvTarget::database(conn, ca)?;
            let earlier = EnvTarget::database_carried(conn);
            admit_env_value(
                targets,
                variable,
                conn,
                &target,
                earlier.as_ref(),
                env(variable),
            )?
            .map(|s| Some(s.released_for(ca)))
            .ok_or_else(|| SecretError::Missing {
                variable: variable.clone(),
            })
        }
        SecretSource::Keychain => {
            // Both are bound before the store is asked, so a missing CA never reaches it.
            let key = bind_ca(&SecretKey::for_connection(ws, conn), ca)?;
            let target = EnvTarget::database(conn, ca)?;
            let v1 = SecretKey::password_v1_for(ws, conn);
            if let Some(secret) = stored_or_carried(store, conn, &key, v1)? {
                return Ok(Some(secret.released_for(ca)));
            }
            let variable = secret_env_var(conn.secret_owner());
            let earlier = EnvTarget::database_carried(conn);
            Ok(admit_env_value(
                targets,
                &variable,
                conn,
                &target,
                earlier.as_ref(),
                env(&variable),
            )?
            .map(|s| s.released_for(ca)))
        }
    }
}

/// The secret under the bound v2 `key`, else one saved under the `v1` key, moved to `key` only
/// where `conn` lets a v1 pin migrate. `Ok(None)` when neither holds one or the keychain is
/// unavailable. The v1 entry is deleted only after `key` is set, so a failed set keeps it.
fn stored_or_carried(
    store: &dyn SecretStore,
    conn: &ConnectionConfig,
    key: &SecretKey,
    v1: Option<SecretKey>,
) -> Result<Option<Secret>, SecretError> {
    match store.get(key) {
        Ok(Some(secret)) => return Ok(Some(secret)),
        Ok(None) => {}
        Err(SecretError::Unavailable { .. }) => return Ok(None),
        Err(e) => return Err(e),
    }
    // `v1` is `None` for an engine whose pin never moved, so those pay no second read.
    let Some(v1) = v1.filter(|_| conn.pin_migrates_from_v1()) else {
        return Ok(None);
    };
    let Some(secret) = (match store.get(&v1) {
        Ok(found) => found,
        Err(SecretError::Unavailable { .. }) => None,
        Err(e) => return Err(e),
    }) else {
        return Ok(None);
    };
    store.set(key, &secret)?;
    // The secret already sits under its current key, so a stale old entry is only untidy:
    // say so on stderr and release the secret rather than fail the connect.
    if let Err(e) = store.delete(&v1) {
        eprintln!(
            "dbento: cannot remove the older keychain entry for '{}': {e}",
            conn.secret_owner()
        );
    }
    Ok(Some(secret))
}

/// The variable `resolve_secret` reads `conn`'s database secret from: the name `secret = { env }`
/// gives, else the owner's `DBENTO_SECRET_*` fallback. None for SQLite, `secret = "none"` and a
/// refused name.
pub fn database_env_var(conn: &ConnectionConfig) -> Option<String> {
    if conn.engine() == Engine::Sqlite {
        return None;
    }
    match conn.secret_source() {
        SecretSource::Keychain => Some(secret_env_var(conn.secret_owner())),
        SecretSource::Env(variable) if is_env_secret_name(variable) => Some(variable.clone()),
        SecretSource::Env(_) | SecretSource::None => None,
    }
}

/// Who reads a missing-secret hint, which decides how the hint says to supply the password.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintAudience {
    /// A terminal user, pointed at `dbento secret` commands.
    Cli,
    /// A desktop app user, pointed at the connection form.
    App,
    /// The AI over MCP: the CLI wording, but never a file path.
    Ai,
}

/// [`secret_hint_for`] worded for the CLI.
pub fn secret_hint(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
) -> Option<String> {
    secret_hint_for(ws, conn, store, HintAudience::Cli)
}

/// For a keychain connection with a password, where a missing secret can be supplied, worded
/// for `audience`, plus the keychain's reason when it is unavailable; `None` for
/// `secret = "none"`, `{ env }`, SQLite and a host that holds a login. An unreadable `tls_ca`, or a password saved before
/// pinning, before TLS was pinned or for the other TLS mode, changes the text.
pub fn secret_hint_for(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    audience: HintAudience,
) -> Option<String> {
    if !conn.engine().capabilities().password
        || !matches!(conn.secret_source(), SecretSource::Keychain)
        // A password stored now would be bound to the host that is about to be corrected.
        || (conn.login_fields().iter())
            .any(|field| matches!(field.key(), "host" | "proxy.host" | "ssh.host"))
    {
        return None;
    }
    let name = conn.secret_owner();
    let variable = secret_env_var(name);
    // A hint is not a connect, so it reads the CA itself; until the file reads, no key can be
    // bound and no entry is looked up. The AI hears the reason without the path.
    let ca = match read_ca(conn) {
        Ok(ca) => ca,
        Err(e) => {
            let lead = match audience {
                HintAudience::Cli | HintAudience::App => e.to_string(),
                HintAudience::Ai => format!(
                    "connection '{}': its tls_ca file cannot be read",
                    conn.name()
                ),
            };
            return Some(format!(
                "{lead}; the saved password for '{name}' is looked up only once that file can be read"
            ));
        }
    };
    let current = bind_ca(&SecretKey::for_connection(ws, conn), ca.as_ref()).ok()?;
    // An unavailable keychain cannot answer for older entries either, so only a readable one
    // is asked whether a password is waiting for confirmation.
    let unavailable = match store.get(&current) {
        Err(e @ SecretError::Unavailable { .. }) => Some(e),
        Ok(_)
        | Err(
            SecretError::Missing { .. }
            | SecretError::Failed { .. }
            | SecretError::EnvNameRefused { .. }
            | SecretError::EnvTargetChanged { .. }
            | SecretError::EnvTargetsUnreadable { .. }
            | SecretError::EnvTargetsUnwritable { .. }
            | SecretError::CaUnbound { .. }
            | SecretError::TlsCaUnreadable { .. },
        ) => None,
    };
    let held = |key: &SecretKey| matches!(store.get(key), Ok(Some(_)));
    // The probes mirror what `dbento secret pin` adopts: the other TLS mode bound to the CA on
    // disk now, the pre-TLS entry, and the bare-name entry.
    let waiting = unavailable.is_none().then(|| {
        let other = conn.tls().and_then(|now| {
            let old = match now {
                TlsMode::Verify => TlsMode::Off,
                TlsMode::Off => TlsMode::Verify,
            };
            let key = SecretKey::password_with_tls_for(ws, conn, old)?;
            let key = bind_ca(&key, ca.as_ref()).ok()?;
            held(&key).then_some(Waiting::OtherTls { old, now })
        });
        other
            .or_else(|| {
                SecretKey::password_v1_for(ws, conn)
                    .filter(|key| held(key))
                    .map(|_| Waiting::BeforeTls)
            })
            .or_else(|| {
                held(&SecretKey::legacy_password(ws.dir(), name)).then_some(Waiting::Legacy)
            })
    });
    let waiting = waiting.flatten();
    let cli = matches!(audience, HintAudience::Cli | HintAudience::Ai);
    let saved = format!("the saved password for '{name}'");
    let confirm = format!("run `dbento secret pin {name}`");
    let mut hint = match (cli, waiting) {
        (true, None) => format!(
            "no secret was found for '{name}': run `dbento secret set {name}` or set {variable}"
        ),
        (false, None) => format!(
            "no password is saved for '{name}': edit the connection to enter it, or set {variable}"
        ),
        (true, Some(Waiting::Legacy)) => format!(
            "{saved} was stored before passwords were tied to their server; {confirm} to \
             confirm this server, or `dbento secret set {name}`"
        ),
        (false, Some(Waiting::Legacy)) => format!(
            "{saved} is not sent until you confirm this server: edit the connection to enter it"
        ),
        (true, Some(Waiting::BeforeTls)) => format!(
            "{saved} was saved before its TLS settings were tied to it; {confirm} to confirm \
             them, or `dbento secret set {name}`"
        ),
        (false, Some(Waiting::BeforeTls)) => format!(
            "{saved} was saved before its TLS settings were tied to it and is not sent until \
             you confirm them: edit the connection to enter it"
        ),
        (true, Some(Waiting::OtherTls { old, now })) => format!(
            "{saved} was saved for tls = {}; dbento.toml now says {}; {confirm} to confirm, \
             or `dbento secret set {name}`",
            tls_word(old),
            tls_word(now)
        ),
        (false, Some(Waiting::OtherTls { old, now })) => format!(
            "{saved} was saved for tls = {}; dbento.toml now says {}, so it is not sent until \
             you confirm: edit the connection to enter it",
            tls_word(old),
            tls_word(now)
        ),
    };
    match unavailable {
        Some(e) => hint.push_str(&format!("; {e}")),
        // A password is bound to the CA bytes it was saved with, so new bytes find nothing.
        None if ca.is_some() && waiting.is_none() => {
            hint.push_str("; a changed tls_ca file asks for the password again");
        }
        None => {}
    }
    Some(hint)
}

/// Why a password that exists is not released, as `secret_hint_for` explains it.
#[derive(Clone, Copy)]
enum Waiting {
    /// Saved under the bare connection name, before pinning.
    Legacy,
    /// Saved under the pin from before TLS settings were part of it.
    BeforeTls,
    /// Saved for TLS mode `old`; the connection now says `now`.
    OtherTls { old: TlsMode, now: TlsMode },
}

// The word `dbento.toml` uses for a TLS mode.
fn tls_word(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Verify => "verify",
        TlsMode::Off => "off",
    }
}

/// The passphrase for a connection's encrypted `tls_key`: keychain first, then
/// `DBENTO_KEY_PASSPHRASE_<OWNER>`.
///
/// Neither is consulted unless the key file is an encrypted PKCS#8 PEM, so a plain key never
/// prompts a keychain; an unreadable key resolves to `None` and fails at connect, naming the
/// file. Only an absent or `Unavailable` keychain falls through to the environment.
pub fn resolve_key_passphrase(
    ws: &Workspace,
    conn: &ConnectionConfig,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Secret>, SecretError> {
    if !tls_key_is_encrypted(conn) {
        return Ok(None);
    }
    match store.get(&SecretKey::key_passphrase_for(ws, conn)) {
        Ok(Some(secret)) => return Ok(Some(secret)),
        Ok(None) | Err(SecretError::Unavailable { .. }) => {}
        Err(e) => return Err(e),
    }
    Ok(env(&key_passphrase_env_var(conn.secret_owner())).map(Secret::new))
}

/// The SSH secrets a tunnelled connection may need; either is `None` when nothing supplies it.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct SshSecrets {
    /// The SSH password, read from the entry pinned to the resolved `user@host:port`.
    pub password: Option<Secret>,
    /// The passphrase of the SSH `identity_file`.
    pub key_passphrase: Option<Secret>,
    /// The login the password was read for; `None` means no pin.
    pub(crate) pinned_login: Option<String>,
    /// Each jump host's stored secrets, keyed by the login it is dialled as.
    pub(crate) hops: HashMap<String, HopSecrets>,
    /// The password of the proxy the first SSH server is reached through.
    pub(crate) proxy_password: Option<Secret>,
}

/// One jump host's stored secrets.
#[derive(Debug, Clone, Default)]
pub(crate) struct HopSecrets {
    pub(crate) password: Option<Secret>,
    pub(crate) passphrase: Option<Secret>,
}

impl SshSecrets {
    /// The password, unless it was read for a different login than `resolved.login()`.
    pub fn password_for(&self, resolved: &ResolvedSsh) -> Option<&Secret> {
        match &self.pinned_login {
            Some(pinned) if *pinned != resolved.login() => None,
            Some(_) | None => self.password.as_ref(),
        }
    }

    /// The login a stored password is pinned to, when `password_for` withholds it.
    pub(crate) fn withheld_from(&self, resolved: &ResolvedSsh) -> Option<&str> {
        match (&self.password, self.password_for(resolved)) {
            (Some(_), None) => self.pinned_login.as_deref(),
            (Some(_) | None, Some(_)) | (None, None) => None,
        }
    }

    /// Sets `login`'s entry, replacing only the values given as `Some`.
    pub fn with_hop(
        mut self,
        login: &str,
        password: Option<Secret>,
        passphrase: Option<Secret>,
    ) -> SshSecrets {
        let entry = self.hops.entry(login.to_owned()).or_default();
        if password.is_some() {
            entry.password = password;
        }
        if passphrase.is_some() {
            entry.passphrase = passphrase;
        }
        self
    }

    /// Sets the proxy password used to reach the first SSH server; `None` clears it.
    pub fn with_proxy_password(mut self, password: Option<Secret>) -> SshSecrets {
        self.proxy_password = password;
        self
    }

    /// The password and key passphrase stored for jump host `login`.
    #[doc(hidden)]
    pub fn hop_secrets(&self, login: &str) -> (Option<&Secret>, Option<&Secret>) {
        self.hops.get(login).map_or((None, None), |hop| {
            (hop.password.as_ref(), hop.passphrase.as_ref())
        })
    }
}

/// The SSH password and key passphrase for a connection with an `ssh` table: each from the
/// keychain first, then `DBENTO_SSH_PASSWORD_<OWNER>` or `DBENTO_SSH_KEY_PASSPHRASE_<OWNER>`.
///
/// The password's entry is pinned to `resolved.login()`, so a repointed host misses it, and
/// its env value goes only to a server `targets` has seen it sent to. Each jump host's
/// password comes from the keychain under its own login, then `DBENTO_SSH_JUMP_PASSWORD_<HOP>`
/// pinned to that login; its passphrase from the keychain, then its own unpinned
/// `DBENTO_SSH_JUMP_KEY_PASSPHRASE_<HOP>`. A connection without `ssh` resolves
/// to nothing without touching the store. Only an absent or `Unavailable` keychain falls
/// through to the environment; a failing one is an error.
pub fn resolve_ssh_secrets(
    ws: &Workspace,
    conn: &ConnectionConfig,
    resolved: &ResolvedSsh,
    store: &dyn SecretStore,
    env: &dyn Fn(&str) -> Option<String>,
    targets: &dyn EnvTargets,
) -> Result<SshSecrets, SecretError> {
    if conn.ssh().is_none() {
        return Ok(SshSecrets::default());
    }
    let owner = conn.secret_owner();
    // Each slot reads the keychain, then the environment. The password's value only goes to
    // the SSH server it was first sent to; the passphrase unlocks a local key, so has no pin.
    let server = EnvTarget::ssh(conn, resolved);
    let slot = |key: SecretKey, variable: String, pin: Option<&EnvTarget>| match store.get(&key) {
        Ok(Some(secret)) => Ok(Some(secret)),
        Ok(None) | Err(SecretError::Unavailable { .. }) => match pin {
            Some(target) => admit_env_value(targets, &variable, conn, target, None, env(&variable)),
            None => Ok(env(&variable).map(Secret::new)),
        },
        Err(e) => Err(e),
    };
    let login = resolved.login();
    let mut secrets = SshSecrets {
        password: slot(
            SecretKey::ssh_password_for(ws, conn, &login),
            ssh_password_env_var(owner),
            Some(&server),
        )?,
        key_passphrase: slot(
            SecretKey::ssh_key_passphrase_for(ws, conn),
            ssh_key_passphrase_env_var(owner),
            None,
        )?,
        pinned_login: Some(login),
        hops: HashMap::new(),
        proxy_password: None,
    };
    // A jump host's password falls back to its own alias variable, pinned to the login it is
    // dialled as; its passphrase to its own unpinned variable. The target's never reach a hop.
    for hop in &resolved.jumps {
        let hop_login = hop.login();
        let password = slot(
            SecretKey::ssh_jump_password_for(ws, conn, &hop_login),
            jump_password_env_var(&hop.alias),
            Some(&EnvTarget::jump(conn, hop)),
        )?;
        let passphrase = slot(
            SecretKey::ssh_jump_key_passphrase_for(ws, conn, &hop_login),
            jump_key_passphrase_env_var(&hop.alias),
            None,
        )?;
        secrets = secrets.with_hop(&hop_login, password, passphrase);
    }
    Ok(secrets)
}

/// Whether the connection's `tls_key` file reads as an encrypted PKCS#8 PEM, so it needs a
/// passphrase; false without a key or when the file cannot be read.
pub fn tls_key_is_encrypted(conn: &ConnectionConfig) -> bool {
    conn.tls_key()
        .is_some_and(|path| std::fs::read(path).is_ok_and(|pem| is_encrypted_pem(&pem)))
}

/// Whether `pem` holds an encrypted PKCS#8 private key.
pub(crate) fn is_encrypted_pem(pem: &[u8]) -> bool {
    const LABEL: &[u8] = b"-----BEGIN ENCRYPTED PRIVATE KEY-----";
    pem.windows(LABEL.len()).any(|w| w == LABEL)
}
